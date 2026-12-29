//! Ngenic Tune: smart thermostats (and Ngenic Track meters) through Ngenic's cloud API.
//!
//! ```toml
//! [[plugin]]
//! use = "ngenic"
//! token = "…"          # personal access token from https://developer.ngenic.se
//! # tunes = ["…"]      # Tune systems to use (UUIDs); default: every one on the account
//! # nodes = ["…"]      # nodes to read; default: every node of those Tunes
//! # interval = 300     # seconds between polls; nodes report every 5 minutes
//! ```
//!
//! An account can reach any number of Tune systems. `enbygg list ngenic` prints them as a tree
//! (Tune, gateway, controller, sensors, Track, with their UUIDs and what each measures), marks
//! what this configuration uses, and suggests `tunes` and `nodes` lines to copy. A UUID may be
//! shortened to its first 8 characters, as the tree and the log show them.
//!
//! The API (`https://app.ngenic.se/api/v3`, a bearer token; checked against Ngenic's OpenAPI
//! description v3.0.0):
//!
//! - `GET /tunes?page=&pageSize=` lists the account's Tune systems, a page at a time.
//! - `GET /tunes/{tune}` has a Tune's name and whether its gateway is online.
//! - `GET /tunes/{tune}/rooms` lists rooms: name, the sensor node in it, the setpoint.
//! - `GET /tunes/{tune}/gateway/nodes` is the node tree: gateway, controller, sensors, Track.
//! - `GET /tunes/{tune}/measurements/{node}/types` lists what a node measures
//!   (`temperature_C`, `humidity_relative_percent`, …).
//! - `GET /tunes/{tune}/measurements/{node}/latest?type=…` is the latest value.
//! - `GET /tunes/{tune}/nodestatus` has battery, radio signal and connectivity per node.
//!
//! On start, and every 6 hours, the plugin discovers the chosen Tunes' nodes and what they
//! measure, logs the tree, and asks once for the latest value of every type of every chosen
//! node. Each type that has a value becomes a sensor and is polled from then on; a node lists
//! many types it has no data for (a Track lists all 13, whatever it is connected to).
//!
//! `latest` refuses energy (`energy_kWH`: HTTP 400), so energy comes from
//! `GET /tunes/{tune}/measurements/{node}?type=…&from=…&to=…&period=PT1H`, energy per hour. The
//! plugin adds the hours up into a counter that only grows (`total_increasing`, for HA's Energy
//! dashboard) and keeps it with [`Ctx::store`].
//!
//! Ngenic allows 40 requests a minute per user, shared with the Ngenic app. Requests go one at
//! a time, at most one every 2 s; a 429 pauses the round for a minute and then continues it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use enbygg_plugin::entity::{self, DeviceDesc, EntityDesc, StateClass};
use enbygg_plugin::{
    Ctx, Event, HttpRequest, Manifest, NetError, Plugin, Response, Tls, config_str,
};
use serde_json::{Value, json};

pub const API: &str = "https://app.ngenic.se/api/v3";
const T_POLL: u32 = 1;
/// The next request, after the spacing below or a rate-limit pause.
const T_NEXT: u32 = 2;
const DEFAULT_INTERVAL_S: u64 = 300;
const MIN_INTERVAL_S: u64 = 60;
const REDISCOVER_MS: i64 = 6 * 3_600_000;
/// Ngenic allows 40 requests a minute per user (`X-RateLimit-Limit`, December 2026), shared
/// with the Ngenic app: one every 2 s is 30 a minute.
const SPACING_MS: i64 = 2_000;
/// After a 429 the window resets within a minute.
const RATE_LIMITED_MS: u64 = 60_000;
const FIRST_BACKOFF_MS: u64 = 30_000;
/// Tunes per page when listing the account.
const PAGE_SIZE: usize = 100;
/// The most pages read when listing the account: 10 000 Tunes.
const MAX_PAGES: usize = 100;
/// The shortest UUID prefix accepted in `tunes` and `nodes`.
const MIN_PREFIX: usize = 8;
const HOUR_MS: i64 = 3_600_000;
/// Energy is read as hourly history. Hours older than this are taken as final and added to the
/// counter; data that arrives later for them (a Track that was offline) is not counted.
const SETTLED_MS: i64 = 3 * HOUR_MS;
/// After a long break, energy is read back at most this far.
const BACKLOG_MS: i64 = 7 * 24 * HOUR_MS;

/// What a request in the queue is for.
#[derive(Debug, Clone, PartialEq)]
enum Pending {
    Tunes {
        page: usize,
    },
    Tune {
        tune: String,
    },
    Rooms {
        tune: String,
    },
    Nodes {
        tune: String,
    },
    Types {
        tune: String,
        node: String,
    },
    Latest {
        node: String,
        kind: String,
    },
    /// Hourly energy from `from` (ms, an hour boundary) until now.
    Energy {
        node: String,
        kind: String,
        from: i64,
    },
    Status {
        tune: String,
    },
}

/// An energy meter built from hourly history: `latest` does not serve energy, and Ngenic has no
/// meter reading, only energy per period.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Counter {
    /// kWh in the hours before `settled`, since the counter began.
    total: f64,
    /// The hour boundary up to which energy is in `total`.
    settled: i64,
    /// The last state published, which never goes down.
    shown: f64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Discovering,
    Polling,
    /// A round was dropped ([`Ngenic::retry`]): nothing is sent until the next one.
    Waiting,
    Stopped,
}

#[derive(Debug, Clone, Default)]
struct Tune {
    name: Option<String>,
    online: Option<bool>,
    /// Chosen by `tunes` (or every Tune, when it is not set).
    used: bool,
    /// Its rooms and nodes have been read.
    explored: bool,
}

#[derive(Debug, Clone, Default)]
struct Room {
    tune: String,
    name: String,
    node: Option<String>,
    setpoint: Option<f64>,
}

#[derive(Debug, Clone, Default)]
struct Node {
    tune: String,
    parent: Option<String>,
    /// 0 sensor, 1 controller, 2 gateway, 3 internal device on a gateway.
    node_type: i64,
    /// The physical device's type: 9 and 11 are Ngenic Track.
    device_type: Option<i64>,
    /// For a Track: 1 electricity, 2 heat.
    track_mode: Option<i64>,
    /// Measurement types, once known.
    kinds: Vec<String>,
    /// Types that have had a value: these are sensors, and are polled.
    live: BTreeSet<String>,
    /// Types the API refuses (HTTP 400) and that never had a value: not asked again until the
    /// next discovery.
    dead: BTreeSet<String>,
}

#[derive(Default)]
pub struct Ngenic {
    token: String,
    /// `tunes` and `nodes`: full UUIDs or prefixes, lowercase. Empty means all.
    want_tunes: Vec<String>,
    want_nodes: Vec<String>,
    /// `enbygg list ngenic`: read every Tune, print the tree, and stop.
    list: bool,
    interval_ms: u64,
    phase: Phase,
    /// Every Tune on the account, in the order the API lists them.
    tunes: BTreeMap<String, Tune>,
    tune_order: Vec<String>,
    rooms: BTreeMap<String, Room>,
    nodes: BTreeMap<String, Node>,
    node_order: Vec<String>,
    /// Entities added so far, by key.
    added: BTreeSet<String>,
    /// Energy counters by entity key (`{node}:energy_kWH`), kept with [`Ctx::store`].
    counters: BTreeMap<String, Counter>,
    queue: VecDeque<(Pending, String)>,
    in_flight: Option<(u32, Pending, String)>,
    next_request: u32,
    /// When the last request went out, for the spacing.
    last_sent: Option<i64>,
    /// The next poll asks for every type, not only the live ones: after each discovery.
    probe: bool,
    /// Paused by a 429.
    limited: bool,
    discovered_at: Option<i64>,
    backoff_ms: u64,
    failing: bool,
}

impl Plugin for Ngenic {
    fn manifest() -> Manifest {
        Manifest::new("ngenic", "Ngenic Tune", env!("CARGO_PKG_VERSION"))
            .description("Ngenic Tune thermostats and Track meters through Ngenic's cloud API")
            .network("app.ngenic.se:443")
            .domains(&["sensor", "binary_sensor"])
            .config(
                "token",
                true,
                "personal access token, created at https://developer.ngenic.se",
            )
            .config(
                "tunes",
                false,
                "Tune systems to use, by UUID (default: all); `enbygg list ngenic` shows them",
            )
            .config(
                "nodes",
                false,
                "nodes to read, by UUID (default: every node of those Tunes)",
            )
            .config(
                "interval",
                false,
                "seconds between polls (default 300, at least 60)",
            )
            .config(
                "list",
                false,
                "set by `enbygg list ngenic`: print the account's Tunes and nodes, then stop",
            )
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        if self.phase == Phase::Stopped {
            return;
        }
        match event {
            Event::Start { config, stored } => {
                self.restore(stored.as_ref());
                self.start(&config, ctx);
            }
            Event::Response { request, result } => {
                if let Some((id, p, path)) = self.in_flight.take() {
                    if id == request {
                        self.response(p, path, result, ctx);
                    } else {
                        self.in_flight = Some((id, p, path));
                    }
                }
            }
            Event::Timer { id: T_POLL } => self.round(ctx),
            Event::Timer { id: T_NEXT } => self.pump(ctx),
            _ => {}
        }
    }
}

impl Ngenic {
    fn start(&mut self, config: &Value, ctx: &mut Ctx) {
        let Some(token) = config_str(config, "token").filter(|t| !t.trim().is_empty()) else {
            self.stop(
                ctx,
                "set `token` to a personal access token from https://developer.ngenic.se",
            );
            return;
        };
        self.token = token.trim().to_string();
        self.want_tunes = ids(config, "tunes", ctx);
        // `tune = "…"`, one Tune, as in the first version.
        self.want_tunes.extend(ids(config, "tune", ctx));
        self.want_nodes = ids(config, "nodes", ctx);
        self.list = matches!(config.get("list"), Some(Value::Bool(true)))
            || config_str(config, "list").as_deref() == Some("true");
        let interval = config_str(config, "interval")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(DEFAULT_INTERVAL_S)
            .max(MIN_INTERVAL_S);
        self.interval_ms = interval * 1000;
        self.backoff_ms = FIRST_BACKOFF_MS;
        self.round(ctx);
    }

    fn restore(&mut self, stored: Option<&Value>) {
        let Some(energy) = stored
            .and_then(|s| s.get("energy"))
            .and_then(Value::as_object)
        else {
            return;
        };
        for (key, c) in energy {
            let total = c.get("total").and_then(Value::as_f64);
            let settled = c.get("settled").and_then(Value::as_i64);
            if let (Some(total), Some(settled)) = (total, settled)
                && total.is_finite()
                && total >= 0.0
            {
                // What was published, recent hours included: the state must not go down after
                // a restart, or HA takes it for a meter reset.
                let shown = c
                    .get("shown")
                    .and_then(Value::as_f64)
                    .filter(|s| s.is_finite())
                    .unwrap_or(total)
                    .max(total);
                self.counters.insert(
                    key.clone(),
                    Counter {
                        total,
                        settled,
                        shown,
                    },
                );
            }
        }
    }

    fn save(&self, ctx: &mut Ctx) {
        let energy: serde_json::Map<String, Value> = self
            .counters
            .iter()
            .map(|(k, c)| {
                (
                    k.clone(),
                    json!({"total": c.total, "settled": c.settled, "shown": c.shown}),
                )
            })
            .collect();
        ctx.store(json!({ "energy": energy }));
    }

    fn stop(&mut self, ctx: &mut Ctx, message: &str) {
        self.phase = Phase::Stopped;
        self.queue.clear();
        ctx.cancel_timer(T_NEXT);
        ctx.all_unavailable();
        ctx.fail(message);
    }

    // Choosing.

    fn tune_used(&self, tune: &str) -> bool {
        self.tunes.get(tune).is_some_and(|t| t.used)
    }

    fn node_used(&self, node: &str) -> bool {
        self.nodes
            .get(node)
            .is_some_and(|n| self.tune_used(&n.tune))
            && (self.want_nodes.is_empty() || chosen(&self.want_nodes, node))
    }

    // Rounds and the request queue.

    /// Start a round: discovery when due, else a poll.
    fn round(&mut self, ctx: &mut Ctx) {
        if self.in_flight.is_some() {
            return;
        }
        self.queue.clear();
        let due = self
            .discovered_at
            .is_none_or(|t| ctx.now_ms() - t >= REDISCOVER_MS);
        if due {
            self.phase = Phase::Discovering;
            self.enqueue(Pending::Tunes { page: 0 }, tunes_path(0));
        } else {
            self.phase = Phase::Polling;
            let probe = std::mem::take(&mut self.probe);
            let tunes: Vec<String> = self
                .tune_order
                .iter()
                .filter(|t| self.tune_used(t))
                .cloned()
                .collect();
            for t in &tunes {
                self.enqueue(Pending::Tune { tune: t.clone() }, format!("/tunes/{t}"));
                self.enqueue(
                    Pending::Rooms { tune: t.clone() },
                    format!("/tunes/{t}/rooms"),
                );
                self.enqueue(
                    Pending::Status { tune: t.clone() },
                    format!("/tunes/{t}/nodestatus"),
                );
            }
            let reads: Vec<(String, String, String)> = self
                .node_order
                .iter()
                .filter(|id| self.node_used(id))
                .filter_map(|id| self.nodes.get(id).map(|n| (id, n)))
                .flat_map(|(id, n)| {
                    // After discovery every type is tried once; then only those with values.
                    n.kinds
                        .iter()
                        .filter(move |k| {
                            if probe {
                                !n.dead.contains(*k)
                            } else {
                                n.live.contains(*k)
                            }
                        })
                        .map(move |k| (n.tune.clone(), id.clone(), k.clone()))
                })
                .collect();
            let now = ctx.now_ms();
            for (tune, node, kind) in reads {
                if !is_energy(&kind) {
                    let path = format!("/tunes/{tune}/measurements/{node}/latest?type={kind}");
                    self.enqueue(Pending::Latest { node, kind }, path);
                    continue;
                }
                // Energy since the counter's last settled hour, by the hour.
                let start = hour(now) - SETTLED_MS;
                let from = self
                    .counters
                    .get(&format!("{node}:{kind}"))
                    .map_or(start, |c| c.settled.min(start))
                    .max(hour(now) - BACKLOG_MS);
                let path = format!(
                    "/tunes/{tune}/measurements/{node}?type={kind}&from={}&to={}&period=PT1H",
                    iso(from),
                    iso(now)
                );
                self.enqueue(Pending::Energy { node, kind, from }, path);
            }
        }
        self.pump(ctx);
    }

    fn enqueue(&mut self, p: Pending, path: String) {
        self.queue.push_back((p, path));
    }

    /// Send the next queued request, at most one per [`SPACING_MS`], or finish the round when
    /// there is none.
    fn pump(&mut self, ctx: &mut Ctx) {
        if self.in_flight.is_some() || self.phase == Phase::Waiting {
            return;
        }
        if self.queue.is_empty() {
            self.round_done(ctx);
            return;
        }
        if let Some(last) = self.last_sent {
            let wait = last + SPACING_MS - ctx.now_ms();
            if wait > 0 {
                ctx.timer(T_NEXT, u64::try_from(wait).unwrap_or(0));
                return;
            }
        }
        let Some((p, path)) = self.queue.pop_front() else {
            return;
        };
        self.last_sent = Some(ctx.now_ms());
        self.next_request = self.next_request.wrapping_add(1);
        let id = self.next_request;
        let req = HttpRequest::new("GET", format!("{API}{path}"))
            .header("authorization", format!("Bearer {}", self.token))
            .header("accept", "application/json")
            .tls(Tls::public());
        self.in_flight = Some((id, p, path));
        ctx.http(id, req);
    }

    fn round_done(&mut self, ctx: &mut Ctx) {
        if self.phase == Phase::Discovering {
            self.discovered_at = Some(ctx.now_ms());
            self.warn_unknown_nodes(ctx);
            ctx.info(self.tree());
            if self.list {
                ctx.info(self.suggestion());
                self.phase = Phase::Stopped;
                return;
            }
            // Entities and values straight away, not one interval later.
            self.probe = true;
            self.round(ctx);
            return;
        }
        if self.failing {
            ctx.info("Ngenic API reachable again");
        }
        self.failing = false;
        self.backoff_ms = FIRST_BACKOFF_MS;
        ctx.timer(T_POLL, self.interval_ms);
    }

    /// Something went wrong: drop the round and try again later (or, when listing, stop).
    fn retry(&mut self, ctx: &mut Ctx, message: String, after_ms: u64) {
        self.queue.clear();
        ctx.cancel_timer(T_NEXT);
        if self.list {
            self.stop(ctx, &message);
            return;
        }
        if !self.failing {
            ctx.warn(format!("{message}; retrying in {} s", after_ms / 1000));
            ctx.all_unavailable();
        }
        self.failing = true;
        // The round is over: no reply may finish it (and so count as success) now.
        self.phase = Phase::Waiting;
        ctx.timer(T_POLL, after_ms);
    }

    fn backoff(&mut self) -> u64 {
        let b = self.backoff_ms;
        self.backoff_ms = (self.backoff_ms * 2).min(self.interval_ms.max(FIRST_BACKOFF_MS));
        b
    }

    fn response(
        &mut self,
        p: Pending,
        path: String,
        result: Result<Response, NetError>,
        ctx: &mut Ctx,
    ) {
        let r = match result {
            Ok(r) => r,
            Err(e) => {
                let after = self.backoff();
                self.retry(ctx, format!("Ngenic API: {e}"), after);
                return;
            }
        };
        match r.status {
            401 => {
                self.stop(
                    ctx,
                    "Ngenic refused the token (401): create a new personal access token at \
                     https://developer.ngenic.se and put it in `token`",
                );
                return;
            }
            // Over the limit (the Ngenic app shares it): wait, then carry on with the round.
            429 => {
                if !self.limited {
                    ctx.warn(format!(
                        "Ngenic API rate limit reached (429); pausing {} s",
                        RATE_LIMITED_MS / 1000
                    ));
                }
                self.limited = true;
                self.queue.push_front((p, path));
                ctx.timer(T_NEXT, RATE_LIMITED_MS);
                return;
            }
            _ => {}
        }
        self.limited = false;
        // A node with nothing to say (no data yet, internal node, a type `latest` does not
        // serve) is not an error.
        let optional = match p {
            Pending::Types { .. } => matches!(r.status, 403 | 404),
            Pending::Latest { .. } | Pending::Energy { .. } => {
                matches!(r.status, 400 | 403 | 404)
            }
            _ => false,
        };
        if !r.ok() && !optional {
            let after = self.backoff();
            self.retry(
                ctx,
                format!("Ngenic API: HTTP {} for {p:?}", r.status),
                after,
            );
            return;
        }
        let body = if r.status == 204 || !r.ok() {
            Value::Null
        } else {
            r.json().unwrap_or(Value::Null)
        };
        match p {
            Pending::Tunes { page } => self.tunes_reply(page, &body, ctx),
            Pending::Tune { tune } => self.tune_reply(&tune, &body, ctx),
            Pending::Rooms { tune } => self.rooms_reply(&tune, &body, ctx),
            Pending::Nodes { tune } => self.nodes_reply(&tune, &body),
            Pending::Types { node, .. } => self.types_reply(&node, r.ok(), &body),
            Pending::Latest { node, kind } => self.latest_reply(&node, &kind, r.status, &body, ctx),
            Pending::Energy { node, kind, from } => {
                self.energy_reply(&node, &kind, from, r.status, &body, ctx);
            }
            Pending::Status { .. } => self.status_reply(&body, ctx),
        }
        self.pump(ctx);
    }

    // Discovery.

    fn tunes_reply(&mut self, page: usize, body: &Value, ctx: &mut Ctx) {
        if page == 0 {
            self.tune_order.clear();
        }
        let list = body.as_array().map(Vec::as_slice).unwrap_or_default();
        let before = self.tune_order.len();
        for t in list {
            let Some(id) = t.get("tuneUuid").and_then(Value::as_str).and_then(uuid) else {
                continue;
            };
            if self.tune_order.contains(&id) {
                continue;
            }
            // Older API versions name the Tune here; v3.0.0 documents only its UUID.
            let name = t
                .get("tuneName")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .map(str::to_string);
            let entry = self.tunes.entry(id.clone()).or_default();
            if name.is_some() {
                entry.name = name;
            }
            if let Some(online) = t.get("isNetworkConnected").and_then(Value::as_bool) {
                entry.online = Some(online);
            }
            self.tune_order.push(id);
        }
        // A full page may have a next one; one that adds nothing new means the API ignores
        // `page`.
        let new = self.tune_order.len() > before;
        if list.len() >= PAGE_SIZE && new && page + 1 < MAX_PAGES {
            self.enqueue(Pending::Tunes { page: page + 1 }, tunes_path(page + 1));
            return;
        }
        self.tunes_known(ctx);
    }

    /// Every page is in: choose, and explore the chosen Tunes (every Tune, when listing).
    fn tunes_known(&mut self, ctx: &mut Ctx) {
        let gone: Vec<String> = self
            .tunes
            .keys()
            .filter(|id| !self.tune_order.contains(id))
            .cloned()
            .collect();
        for id in gone {
            self.tunes.remove(&id);
        }
        for w in &self.want_tunes {
            if !self
                .tune_order
                .iter()
                .any(|id| chosen(std::slice::from_ref(w), id))
            {
                ctx.warn(format!(
                    "`tunes`: no Tune system {w} on this Ngenic account; `enbygg list ngenic` lists them"
                ));
            }
        }
        let order = self.tune_order.clone();
        for id in &order {
            let used = self.want_tunes.is_empty() || chosen(&self.want_tunes, id);
            if let Some(t) = self.tunes.get_mut(id) {
                t.used = used;
            }
        }
        if !order.iter().any(|id| self.tune_used(id)) && !self.list {
            let message = if order.is_empty() {
                "no Tune systems on this Ngenic account".to_string()
            } else {
                "none of the Tune systems in `tunes` is on this Ngenic account".to_string()
            };
            self.retry(ctx, message, self.interval_ms);
            return;
        }
        for id in &order {
            if !(self.list || self.tune_used(id)) {
                continue;
            }
            self.enqueue(Pending::Tune { tune: id.clone() }, format!("/tunes/{id}"));
            self.enqueue(
                Pending::Rooms { tune: id.clone() },
                format!("/tunes/{id}/rooms"),
            );
            self.enqueue(
                Pending::Nodes { tune: id.clone() },
                format!("/tunes/{id}/gateway/nodes"),
            );
        }
    }

    fn tune_reply(&mut self, tune: &str, body: &Value, ctx: &mut Ctx) {
        let Some(t) = self.tunes.get_mut(tune) else {
            return;
        };
        if let Some(name) = body
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
        {
            t.name = Some(name.to_string());
        }
        t.online = body.get("isNetworkConnected").and_then(Value::as_bool);
        t.explored = true;
        // While discovering, the gateway's device is not known yet: wait for the poll.
        if self.phase == Phase::Polling && !self.list {
            self.publish_online(tune, ctx);
        }
    }

    fn rooms_reply(&mut self, tune: &str, body: &Value, ctx: &mut Ctx) {
        for r in body.as_array().map(Vec::as_slice).unwrap_or_default() {
            let Some(id) = r.get("uuid").and_then(Value::as_str).and_then(uuid) else {
                continue;
            };
            let name = r
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .unwrap_or("Room")
                .to_string();
            let node = r.get("nodeUuid").and_then(Value::as_str).and_then(uuid);
            let setpoint = r.get("targetTemperature").and_then(Value::as_f64);
            self.rooms.insert(
                id.clone(),
                Room {
                    tune: tune.to_string(),
                    name,
                    node,
                    setpoint,
                },
            );
            // Rooms come before nodes in discovery; the entities follow in the first poll,
            // when the sensor's device is known. Only rooms whose sensor is read get one.
            let used = self.rooms[&id]
                .node
                .as_deref()
                .map_or(self.want_nodes.is_empty(), |n| self.node_used(n));
            if self.phase == Phase::Discovering || self.list || !used {
                continue;
            }
            let key = format!("room:{id}:setpoint");
            if !self.added.contains(&key) {
                let room = &self.rooms[&id];
                let device = match &room.node {
                    Some(n) => self.device(n),
                    None => DeviceDesc::new(&format!("room:{id}"), &self.named(tune, &room.name))
                        .manufacturer("Ngenic")
                        .room(&room.name),
                };
                let name = format!("{} setpoint", device.name);
                self.add(
                    ctx,
                    temperature(&key, &name)
                        .icon("mdi:thermostat")
                        .device(device),
                );
            }
            ctx.set_number(&key, setpoint);
        }
    }

    fn nodes_reply(&mut self, tune: &str, body: &Value) {
        let mut flat = Vec::new();
        for n in body.as_array().map(Vec::as_slice).unwrap_or_default() {
            flatten(n, None, &mut flat);
        }
        let mut seen = BTreeSet::new();
        for (n, parent) in flat {
            let Some(id) = n.get("uuid").and_then(Value::as_str).and_then(uuid) else {
                continue;
            };
            // A node listed twice keeps its first place in the tree.
            if !seen.insert(id.clone()) {
                continue;
            }
            let parent = parent.filter(|p| *p != id);
            let device = n.get("device");
            let int = |v: Option<&Value>, k: &str| v.and_then(|d| d.get(k)).and_then(Value::as_i64);
            // On rediscovery, keep what is known until the new lists arrive.
            let old = self.nodes.remove(&id).unwrap_or_default();
            self.nodes.insert(
                id.clone(),
                Node {
                    tune: tune.to_string(),
                    parent,
                    node_type: int(Some(n), "type").unwrap_or(-1),
                    device_type: int(device, "type"),
                    track_mode: int(device, "typeSpecificMode"),
                    kinds: old.kinds,
                    live: old.live,
                    // Asked again: a type refused once may be served now.
                    dead: BTreeSet::new(),
                },
            );
            if !self.node_order.contains(&id) {
                self.node_order.push(id.clone());
            }
            self.enqueue(
                Pending::Types {
                    tune: tune.to_string(),
                    node: id.clone(),
                },
                format!("/tunes/{tune}/measurements/{id}/types"),
            );
        }
    }

    fn types_reply(&mut self, node: &str, ok: bool, body: &Value) {
        // A 403 or 404 now and then is not "no types": keep what is known.
        let Some(list) = body.as_array().filter(|_| ok) else {
            return;
        };
        let kinds: Vec<String> = list
            .iter()
            .filter_map(Value::as_str)
            // Goes into a URL: only the plain names Ngenic uses.
            .filter(|k| !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
            .map(str::to_string)
            .collect();
        // Sensors follow from the first values: many types (a Track lists 13) never have one.
        if let Some(n) = self.nodes.get_mut(node) {
            n.kinds = kinds;
        }
    }

    fn latest_reply(&mut self, node: &str, kind: &str, status: u16, m: &Value, ctx: &mut Ctx) {
        let key = format!("{node}:{kind}");
        if status == 400 {
            self.refused(node, kind, &key, ctx);
            return;
        }
        let value = (m.get("hasValue").and_then(Value::as_bool) == Some(true))
            .then(|| m.get("value").and_then(Value::as_f64))
            .flatten();
        if value.is_some() && !self.added.contains(&key) {
            let Some(n) = self.nodes.get(node) else {
                return;
            };
            let device = self.device(node);
            let desc = measurement(
                &key,
                kind,
                &device.name,
                n.node_type == 1,
                self.prefix(&n.tune),
            );
            self.add(ctx, desc.device(device));
        }
        if value.is_some()
            && let Some(n) = self.nodes.get_mut(node)
        {
            n.live.insert(kind.to_string());
        }
        if self.added.contains(&key) {
            ctx.set_number(&key, value);
        }
    }

    /// Hourly energy since `from`: settled hours go into the counter, the recent ones are added
    /// on top of it for the state.
    fn energy_reply(
        &mut self,
        node: &str,
        kind: &str,
        from: i64,
        status: u16,
        body: &Value,
        ctx: &mut Ctx,
    ) {
        let key = format!("{node}:{kind}");
        if status == 400 {
            self.refused(node, kind, &key, ctx);
            return;
        }
        // (hour start, kWh); `time` is the period's start, in UTC as `from` was.
        let hours: Vec<(i64, f64)> = body
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .zip(0..)
            .filter(|(m, _)| m.get("hasValue").and_then(Value::as_bool) == Some(true))
            .filter_map(|(m, i)| {
                let at = m
                    .get("time")
                    .and_then(Value::as_str)
                    .and_then(parse_utc)
                    .unwrap_or(from + i * HOUR_MS);
                let v = m.get("value").and_then(Value::as_f64)?;
                (v.is_finite() && v >= 0.0).then_some((at, v))
            })
            .collect();
        let known = self.counters.contains_key(&key);
        if hours.is_empty() && !known {
            // Nothing measured (yet): no sensor.
            return;
        }
        let limit = hour(ctx.now_ms()) - SETTLED_MS;
        let c = self.counters.entry(key.clone()).or_insert(Counter {
            total: 0.0,
            settled: from,
            shown: 0.0,
        });
        let before = *c;
        // A gap longer than the backlog is skipped.
        c.settled = c.settled.max(from);
        let mut recent = 0.0;
        for (at, v) in hours {
            if at < c.settled {
                continue;
            }
            if at < limit {
                c.total += v;
            } else {
                recent += v;
            }
        }
        if status == 200 {
            c.settled = c.settled.max(limit);
        }
        c.shown = c.shown.max(c.total + recent);
        let shown = c.shown;
        let changed = *c != before;
        if changed && !self.list {
            self.save(ctx);
        }
        if !self.added.contains(&key) {
            if !self.nodes.contains_key(node) {
                return;
            }
            let device = self.device(node);
            self.add(ctx, energy(&key, kind, &device.name).device(device));
        }
        if let Some(n) = self.nodes.get_mut(node) {
            n.live.insert(kind.to_string());
        }
        ctx.set_number(&key, Some(shown));
    }

    /// HTTP 400 for a type. One that never had a value is one the API does not serve this way
    /// ("Type energy_kWH is not supported for latest"): not asked again until the next
    /// discovery. One that had values is kept, and unavailable until it answers again.
    fn refused(&mut self, node: &str, kind: &str, key: &str, ctx: &mut Ctx) {
        let Some(n) = self.nodes.get_mut(node) else {
            return;
        };
        if n.live.contains(kind) {
            if self.added.contains(key) {
                ctx.unavailable(key);
            }
        } else {
            n.dead.insert(kind.to_string());
        }
    }

    fn warn_unknown_nodes(&self, ctx: &mut Ctx) {
        for w in &self.want_nodes {
            if !self
                .nodes
                .keys()
                .any(|id| chosen(std::slice::from_ref(w), id))
            {
                ctx.warn(format!(
                    "`nodes`: no node {w} in the chosen Tune systems; `enbygg list ngenic` lists them"
                ));
            }
        }
    }

    /// The account as a tree: every Tune, and for each explored one its nodes with what they
    /// measure. `[x]` marks what this configuration uses.
    fn tree(&self) -> String {
        let mark = |used: bool| if used { "[x]" } else { "[ ]" };
        let used_tunes = self.tune_order.iter().filter(|t| self.tune_used(t)).count();
        let mut out = format!(
            "Ngenic account: {} Tune system{}, {used_tunes} used ([x])",
            self.tune_order.len(),
            if self.tune_order.len() == 1 { "" } else { "s" }
        );
        for tid in &self.tune_order {
            let Some(t) = self.tunes.get(tid) else {
                continue;
            };
            let online = match t.online {
                Some(true) => "  online",
                Some(false) => "  offline",
                None => "",
            };
            out.push_str(&format!(
                "\n{} {}  {tid}{online}",
                mark(t.used),
                self.tune_name(tid)
            ));
            if !t.explored {
                out.push_str("  (not read; `enbygg list ngenic` shows its nodes)");
                continue;
            }
            let roots = self
                .node_order
                .iter()
                .filter(|id| self.nodes.get(*id).is_some_and(|n| n.tune == *tid))
                .filter(|id| {
                    self.nodes[*id]
                        .parent
                        .as_ref()
                        .is_none_or(|p| !self.nodes.contains_key(p))
                });
            for id in roots {
                self.tree_node(id, 1, &mut out);
            }
            for r in self
                .rooms
                .values()
                .filter(|r| r.tune == *tid && r.node.is_none())
            {
                out.push_str(&format!("\n    room {} has no sensor", r.name));
            }
        }
        out
    }

    fn tree_node(&self, id: &str, depth: usize, out: &mut String) {
        // Real trees are 3 deep; this stops a loop in odd data.
        const MAX_DEPTH: usize = 8;
        let Some(n) = self.nodes.get(id).filter(|_| depth <= MAX_DEPTH) else {
            return;
        };
        let what = if n.kinds.is_empty() {
            "no measurements".to_string()
        } else {
            n.kinds.join(", ")
        };
        let room = self
            .rooms
            .values()
            .find(|r| r.node.as_deref() == Some(id))
            .map(|r| match r.setpoint {
                Some(s) => format!("  (room {}, setpoint {s} °C)", r.name),
                None => format!("  (room {})", r.name),
            })
            .unwrap_or_default();
        out.push_str(&format!(
            "\n{}{} {}  {id}  {what}{room}",
            "    ".repeat(depth),
            if self.node_used(id) { "[x]" } else { "[ ]" },
            self.device_name(id),
        ));
        for child in self
            .node_order
            .iter()
            .filter(|c| self.nodes.get(*c).and_then(|n| n.parent.as_deref()) == Some(id))
        {
            self.tree_node(child, depth + 1, out);
        }
    }

    /// For `enbygg list ngenic`: `tunes` and `nodes` lines naming everything, to trim.
    fn suggestion(&self) -> String {
        let quoted = |ids: Vec<&String>| {
            ids.iter()
                .map(|i| format!("\"{i}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let tunes: Vec<&String> = self.tune_order.iter().collect();
        let nodes: Vec<&String> = self
            .node_order
            .iter()
            .filter(|id| self.nodes.get(*id).is_some_and(|n| !n.kinds.is_empty()))
            .collect();
        format!(
            "\nTo choose, put these in the [[plugin]] section with use = \"ngenic\" in enbygg.toml \
             and remove what you do not want (leave a line out to use everything):\n\
             tunes = [{}]\nnodes = [{}]",
            quoted(tunes),
            quoted(nodes)
        )
    }

    // Polling.

    fn publish_online(&mut self, tune: &str, ctx: &mut Ctx) {
        let Some(t) = self.tunes.get(tune) else {
            return;
        };
        let key = format!("tune:{tune}:online");
        let online = t.online;
        if !self.added.contains(&key) {
            let gateway = self
                .node_order
                .iter()
                .find(|id| {
                    self.nodes
                        .get(*id)
                        .is_some_and(|n| n.tune == tune && n.node_type == 2)
                })
                .cloned();
            let device = match gateway {
                Some(g) => self.device(&g),
                None => DeviceDesc::new(&format!("tune:{tune}"), &self.tune_name(tune))
                    .manufacturer("Ngenic"),
            };
            let name = format!("{} online", self.named(tune, "Ngenic gateway"));
            self.add(
                ctx,
                entity::binary_sensor(&key, &name, Some("connectivity"))
                    .diagnostic()
                    .device(device),
            );
        }
        ctx.set_on(&key, online);
    }

    fn status_reply(&mut self, body: &Value, ctx: &mut Ctx) {
        for s in body.as_array().map(Vec::as_slice).unwrap_or_default() {
            let Some(node) = s.get("nodeUuid").and_then(Value::as_str).and_then(uuid) else {
                continue;
            };
            if !self.node_used(&node) {
                continue;
            }
            let device = self.device(&node);
            let num = |k: &str| s.get(k).and_then(Value::as_f64);
            let steps = |v: Option<f64>, max: Option<f64>| match (v, max) {
                (Some(v), Some(m)) if m > 0.0 => Some((v / m * 100.0).round()),
                _ => None,
            };

            let key = format!("{node}:connected");
            if !self.added.contains(&key) {
                let name = format!("{} connected", device.name);
                self.add(
                    ctx,
                    entity::binary_sensor(&key, &name, Some("connectivity"))
                        .diagnostic()
                        .device(device.clone()),
                );
            }
            ctx.set_on(&key, s.get("isConnected").and_then(Value::as_bool));

            // Mains-powered nodes report a maximum of 0: no battery entity for them.
            if num("maxBattery").is_some_and(|m| m > 0.0) {
                let key = format!("{node}:battery");
                if !self.added.contains(&key) {
                    let name = format!("{} battery", device.name);
                    self.add(
                        ctx,
                        entity::sensor(&key, &name)
                            .device_class("battery")
                            .unit("%")
                            .state_class(StateClass::Measurement)
                            .precision(0)
                            .diagnostic()
                            .device(device.clone()),
                    );
                }
                ctx.set_number(&key, steps(num("battery"), num("maxBattery")));
            }

            if num("maxRadioStatus").is_some_and(|m| m > 0.0) {
                let key = format!("{node}:signal");
                if !self.added.contains(&key) {
                    let name = format!("{} signal", device.name);
                    self.add(
                        ctx,
                        entity::sensor(&key, &name)
                            .unit("%")
                            .state_class(StateClass::Measurement)
                            .precision(0)
                            .icon("mdi:signal")
                            .diagnostic()
                            .device(device.clone()),
                    );
                }
                ctx.set_number(&key, steps(num("radioStatus"), num("maxRadioStatus")));
            }
        }
    }

    // Names and devices.

    fn add(&mut self, ctx: &mut Ctx, desc: EntityDesc) {
        self.added.insert(desc.key.clone());
        ctx.add_entity(desc);
    }

    fn tune_name(&self, tune: &str) -> String {
        self.tunes
            .get(tune)
            .and_then(|t| t.name.clone())
            .unwrap_or_else(|| format!("Tune {}", short(tune)))
    }

    /// The Tune's name before a device name, when more than one Tune is used.
    fn prefix(&self, tune: &str) -> Option<String> {
        let used = self.tunes.values().filter(|t| t.used).count();
        (used > 1).then(|| self.tune_name(tune))
    }

    fn named(&self, tune: &str, name: &str) -> String {
        match self.prefix(tune) {
            Some(p) => format!("{p} {name}"),
            None => name.to_string(),
        }
    }

    /// A node's name without the Tune's: "Vardagsrum sensor", "Ngenic controller",
    /// "Ngenic Track heat". When two nodes of a Tune would share a name, both get their UUID's
    /// first 8 characters after it.
    fn device_name(&self, node: &str) -> String {
        let Some(n) = self.nodes.get(node) else {
            return format!("Ngenic {}", short(node));
        };
        let base = self.base_name(node);
        let shared = self
            .nodes
            .iter()
            .any(|(id, o)| id != node && o.tune == n.tune && self.base_name(id) == base);
        if shared {
            format!("{base} {}", short(node))
        } else {
            base
        }
    }

    fn base_name(&self, node: &str) -> String {
        let Some(n) = self.nodes.get(node) else {
            return "Ngenic".to_string();
        };
        let room = || {
            self.rooms
                .values()
                .find(|r| r.node.as_deref() == Some(node))
                .map(|r| format!("{} sensor", r.name))
        };
        match (n.device_type, n.track_mode, n.node_type) {
            // A Track on a district heating meter reads heat; one on a HAN port, electricity.
            (Some(9 | 11), Some(2), _) => "Ngenic Track heat".to_string(),
            (Some(11), _, _) | (Some(9), Some(1), _) => "Ngenic Track electricity".to_string(),
            (Some(9), _, _) => "Ngenic Track".to_string(),
            (_, _, 0) => room().unwrap_or_else(|| {
                if matches!(n.device_type, None | Some(0 | 4)) {
                    "Ngenic sensor".to_string()
                } else {
                    // A device type the API description does not list (23, …).
                    "Ngenic device".to_string()
                }
            }),
            (_, _, 1) => "Ngenic controller".to_string(),
            (_, _, 2) => "Ngenic gateway".to_string(),
            _ => "Ngenic internal node".to_string(),
        }
    }

    fn device(&self, node: &str) -> DeviceDesc {
        let Some(n) = self.nodes.get(node) else {
            return DeviceDesc::new(&format!("node:{node}"), &self.device_name(node))
                .manufacturer("Ngenic");
        };
        let model = match (n.device_type, n.track_mode, n.node_type) {
            (Some(9), Some(2), _) => "Track (optical, heat)".to_string(),
            (Some(9), Some(1), _) => "Track (optical, electricity)".to_string(),
            (Some(9), _, _) => "Track (optical)".to_string(),
            (Some(11), _, _) => "Track (HAN)".to_string(),
            (None | Some(0 | 4), _, 0) => "Tune sensor".to_string(),
            (Some(t), _, 0) => format!("Ngenic device type {t}"),
            (_, _, 1) => "Tune controller".to_string(),
            (_, _, 2) => "Tune gateway".to_string(),
            _ => "Tune gateway (internal)".to_string(),
        };
        let mut d = DeviceDesc::new(
            &format!("node:{node}"),
            &self.named(&n.tune, &self.device_name(node)),
        )
        .manufacturer("Ngenic")
        .model(&model)
        .serial_number(node);
        if let Some(r) = self
            .rooms
            .values()
            .find(|r| r.node.as_deref() == Some(node))
        {
            d = d.room(&r.name);
        }
        d
    }
}

fn tunes_path(page: usize) -> String {
    format!("/tunes?page={page}&pageSize={PAGE_SIZE}")
}

/// A node and its children, depth first, each with its parent's UUID.
fn flatten<'a>(n: &'a Value, parent: Option<String>, out: &mut Vec<(&'a Value, Option<String>)>) {
    let id = n.get("uuid").and_then(Value::as_str).and_then(uuid);
    let parent = n
        .get("parentUuid")
        .and_then(Value::as_str)
        .and_then(uuid)
        .or(parent);
    out.push((n, parent));
    for c in n
        .get("children")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        flatten(c, id.clone(), out);
    }
}

/// A UUID as Ngenic writes it, lowercased; anything else is refused (it goes into URLs).
fn uuid(s: &str) -> Option<String> {
    let ok =
        !s.is_empty() && s.len() <= 40 && s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    ok.then(|| s.to_ascii_lowercase())
}

/// `tunes` / `nodes` from the config: a list, or one string with commas or spaces between
/// UUIDs (as `enbygg list ngenic tunes=a,b` gives it). Each is a UUID or a prefix of one.
fn ids(config: &Value, key: &str, ctx: &mut Ctx) -> Vec<String> {
    let raw: Vec<String> = match config.get(key) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        Some(Value::String(s)) => s.split([',', ' ']).map(str::to_string).collect(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for r in raw.iter().map(|r| r.trim()).filter(|r| !r.is_empty()) {
        match uuid(r) {
            Some(id) if id.len() >= MIN_PREFIX => out.push(id),
            _ => ctx.warn(format!(
                "`{key}`: {r} is not a UUID (or its first {MIN_PREFIX} characters); ignored"
            )),
        }
    }
    out
}

/// Whether `id` is one of `wanted`: the same UUID, or one starting with a wanted prefix.
fn chosen(wanted: &[String], id: &str) -> bool {
    wanted.iter().any(|w| id == w || id.starts_with(w.as_str()))
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn temperature(key: &str, name: &str) -> EntityDesc {
    entity::sensor(key, name)
        .device_class("temperature")
        .unit("°C")
        .state_class(StateClass::Measurement)
        .precision(1)
}

/// A sensor for one of Ngenic's measurement types. Known ones get a proper name and class;
/// others are named after the type, with the unit its suffix says.
fn measurement(
    key: &str,
    kind: &str,
    device: &str,
    controller: bool,
    tune_prefix: Option<String>,
) -> EntityDesc {
    let named = |q: &str| format!("{device} {q}");
    match kind {
        // The controller measures the outdoor temperature.
        "temperature_C" if controller => {
            let name = match tune_prefix {
                Some(p) => format!("{p} outdoor temperature"),
                None => "Outdoor temperature".to_string(),
            };
            temperature(key, &name)
        }
        "temperature_C" => temperature(key, &named("temperature")),
        "target_temperature_C" => {
            temperature(key, &named("target temperature")).icon("mdi:thermostat")
        }
        "control_value_C" => temperature(key, &named("control value")).icon("mdi:tune-vertical"),
        "humidity_relative_percent" => entity::sensor(key, &named("humidity"))
            .device_class("humidity")
            .unit("%")
            .state_class(StateClass::Measurement)
            .precision(0),
        "power_kW" => entity::sensor(key, &named("power"))
            .device_class("power")
            .unit("kW")
            .state_class(StateClass::Measurement)
            .precision(3),
        _ if is_energy(kind) => energy(key, kind, device),
        _ => generic(key, kind, device),
    }
}

/// Energy types, read as history: `latest` does not serve them.
fn is_energy(kind: &str) -> bool {
    kind.ends_with("_kWH") || kind.ends_with("_kWh")
}

/// A counter that only grows, for HA's Energy dashboard: "Ngenic Track electricity energy",
/// "… produced energy".
fn energy(key: &str, kind: &str, device: &str) -> EntityDesc {
    let base = kind
        .trim_end_matches("_kWH")
        .trim_end_matches("_kWh")
        .replace('_', " ");
    entity::sensor(key, &format!("{device} {base}"))
        .device_class("energy")
        .unit("kWh")
        .state_class(StateClass::TotalIncreasing)
        .precision(2)
}

/// The start of the UTC hour.
fn hour(ms: i64) -> i64 {
    ms.div_euclid(HOUR_MS) * HOUR_MS
}

/// `2026-12-21T18:00:00Z`.
fn iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The inverse of [`iso`]; `None` for anything else (a time with a zone name, say).
fn parse_utc(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[19] != b'Z' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, m, d) = (n(0..4)?, n(5..7)?, n(8..10)?);
    let (hh, mm, ss) = (n(11..13)?, n(14..16)?, n(17..19)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400) + hh * 3600 + mm * 60 + ss) * 1000)
}

fn generic(key: &str, kind: &str, device: &str) -> EntityDesc {
    // Suffix, unit, device class, decimals. Longer suffixes first (`_kWh` before `_Wh`).
    const UNITS: &[(&str, &str, Option<&str>, u8)] = &[
        ("_litre_per_hour", "L/h", Some("volume_flow_rate"), 0),
        ("_percent", "%", None, 0),
        ("_kWH", "kWh", Some("energy"), 3),
        ("_kWh", "kWh", Some("energy"), 3),
        ("_Wh", "Wh", Some("energy"), 0),
        ("_kW", "kW", Some("power"), 3),
        ("_W", "W", Some("power"), 0),
        ("_C", "°C", Some("temperature"), 1),
        ("_A", "A", Some("current"), 1),
        ("_V", "V", Some("voltage"), 1),
    ];
    let found = UNITS.iter().find(|(suffix, ..)| kind.ends_with(suffix));
    let base = found.map_or(kind, |(suffix, ..)| &kind[..kind.len() - suffix.len()]);
    let mut e = entity::sensor(key, &format!("{device} {}", base.replace('_', " ")));
    match found {
        Some((_, unit, class, decimals)) => {
            e = e.unit(unit).precision(*decimals);
            if let Some(c) = class {
                e = e.device_class(c);
            }
            if !matches!(class, Some("energy")) {
                e = e.state_class(StateClass::Measurement);
            }
        }
        // Readings arrive as 32-bit floats (0.4000000059604645): two decimals are honest.
        None => e = e.precision(2),
    }
    e
}

enbygg_plugin::export!(Ngenic);

#[cfg(test)]
mod tests;
