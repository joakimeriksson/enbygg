//! Philips Hue: lights and sensors through a Hue Bridge's local API (v2).
//!
//! ```toml
//! [[plugin]]
//! use = "hue"
//! host = "192.168.1.30"
//! ```
//!
//! On first start the plugin asks for the bridge's link button to be pressed, then keeps its
//! application key and the bridge's certificate in the instance's saved data. Other apps paired
//! with the bridge (the Hue app, Home Assistant) are not affected: each has its own key.
//!
//! - `POST /api` with `{"devicetype": …}` returns a key once the button was pressed
//!   (error 101 until then).
//! - `GET /clip/v2/resource` lists every resource: devices, rooms, lights, sensors.
//! - `GET /eventstream/clip/v2` streams changes as server-sent events.
//! - `PUT /clip/v2/resource/light/{id}` controls a light.
//!
//! Lights (on/off, brightness, colour temperature), motion, temperature, light level, contact
//! sensors, batteries and button presses become entities, named as in the Hue app and in their
//! Hue room. A device the bridge can't reach is unavailable.

pub mod model;
pub mod sse;

use std::collections::{BTreeMap, HashMap};

use enbygg_plugin::entity::EntityDesc;
use enbygg_plugin::{
    Command, Ctx, ErrorKind, Event, HttpRequest, Manifest, NetError, Plugin, Response, Tls,
    config_str,
};
use serde_json::{Value, json};

use model::Bridge;

const T_RECONNECT: u32 = 1;
const T_PAIR: u32 = 2;
const T_HEALTH: u32 = 3;
const PAIR_WINDOW_MS: i64 = 5 * 60_000;
const HEALTH_EVERY_MS: u64 = 60_000;
const MAX_BACKOFF_MS: u64 = 60_000;

#[derive(Debug, Default, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Pairing {
        until_ms: i64,
        asked: bool,
    },
    Connecting,
    Running,
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
enum Pending {
    Pair,
    Resources,
    Health,
    Put { light: String },
}

#[derive(Default)]
pub struct Hue {
    host: String,
    port: u16,
    key: Option<String>,
    client_key: Option<String>,
    pin: Option<String>,
    phase: Phase,
    conn: u32,
    stream: sse::Stream,
    next_request: u32,
    pending: HashMap<u32, Pending>,
    bridge: Option<Bridge>,
    descs: BTreeMap<String, EntityDesc>,
    backoff_ms: u64,
    announced: bool,
}

impl Plugin for Hue {
    fn manifest() -> Manifest {
        Manifest::new("hue", "Philips Hue", env!("CARGO_PKG_VERSION"))
            .description("Philips Hue lights and sensors through a Hue Bridge's local API")
            .network("{host}:{port=443}")
            .domains(&["light", "sensor", "binary_sensor"])
            .config("host", true, "the Hue Bridge's address")
            .config("port", false, "the bridge's HTTPS port (default 443)")
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        if self.phase == Phase::Stopped {
            return;
        }
        match event {
            Event::Start { config, stored } => self.start(&config, stored.as_ref(), ctx),
            Event::Response { request, result } => {
                if let Some(p) = self.pending.remove(&request) {
                    self.response(p, result, ctx);
                }
            }
            Event::Connected { conn, certificate } if conn == self.conn => {
                if self.pin.is_none() && certificate.is_some() {
                    self.pin = certificate;
                    self.save(ctx);
                    ctx.info("pinned the bridge's certificate");
                }
                let key = self.key.clone().unwrap_or_default();
                let req = format!(
                    "GET /eventstream/clip/v2 HTTP/1.1\r\nHost: {}\r\nhue-application-key: {key}\r\n\
                     Accept: text/event-stream\r\nConnection: keep-alive\r\n\r\n",
                    self.host
                );
                ctx.send(conn, req.into_bytes());
            }
            Event::Received { conn, data } if conn == self.conn => self.received(&data, ctx),
            Event::Closed { conn, error } if conn == self.conn => self.closed(error, ctx),
            Event::Timer { id: T_RECONNECT } => self.connect(ctx),
            Event::Timer { id: T_PAIR } => self.request_key(ctx),
            Event::Timer { id: T_HEALTH } => {
                if self.phase == Phase::Running {
                    self.request(
                        ctx,
                        Pending::Health,
                        "GET",
                        "/clip/v2/resource/bridge",
                        None,
                    );
                }
            }
            Event::Command { entity, command } => self.command(&entity, &command, ctx),
            _ => {}
        }
    }
}

impl Hue {
    fn start(&mut self, config: &Value, stored: Option<&Value>, ctx: &mut Ctx) {
        let Some(host) = config_str(config, "host").filter(|h| !h.trim().is_empty()) else {
            self.stop(ctx, "set `host` to the Hue Bridge's address");
            return;
        };
        self.host = host.trim().to_string();
        self.port = config_str(config, "port")
            .and_then(|p| p.parse().ok())
            .unwrap_or(443);
        self.backoff_ms = 1_000;
        let text = |k: &str| {
            stored
                .and_then(|s| s.get(k))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        self.pin = text("certificate");
        self.key = text("key");
        self.client_key = text("client_key");
        if self.key.is_some() {
            self.connect(ctx);
        } else {
            self.pair(ctx);
        }
    }

    fn save(&self, ctx: &mut Ctx) {
        ctx.store(json!({"key": self.key, "client_key": self.client_key, "certificate": self.pin}));
    }

    fn stop(&mut self, ctx: &mut Ctx, message: impl Into<String>) {
        self.phase = Phase::Stopped;
        ctx.close(self.conn);
        ctx.all_unavailable();
        ctx.fail(message);
    }

    fn base(&self) -> String {
        if self.port == 443 {
            format!("https://{}", self.host)
        } else {
            format!("https://{}:{}", self.host, self.port)
        }
    }

    fn request(
        &mut self,
        ctx: &mut Ctx,
        p: Pending,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) {
        self.next_request = self.next_request.wrapping_add(1);
        let id = self.next_request;
        self.pending.insert(id, p);
        let mut req = HttpRequest::new(method, format!("{}{path}", self.base()))
            .tls(Tls::pinned(self.pin.as_deref()));
        if let Some(k) = &self.key {
            req = req.header("hue-application-key", k.clone());
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        ctx.http(id, req);
    }

    // Pairing.

    fn pair(&mut self, ctx: &mut Ctx) {
        self.phase = Phase::Pairing {
            until_ms: ctx.now_ms() + PAIR_WINDOW_MS,
            asked: false,
        };
        self.request_key(ctx);
    }

    fn request_key(&mut self, ctx: &mut Ctx) {
        if !matches!(self.phase, Phase::Pairing { .. }) {
            return;
        }
        let body = json!({"devicetype": "enbygg#enbygg", "generateclientkey": true});
        self.request(ctx, Pending::Pair, "POST", "/api", Some(body));
    }

    fn pair_reply(&mut self, result: Result<Response, NetError>, ctx: &mut Ctx) {
        let Phase::Pairing { until_ms, asked } = self.phase else {
            return;
        };
        let r = match result {
            Ok(r) => r,
            Err(e) if e.kind == ErrorKind::CertificateMismatch => {
                self.certificate_changed(ctx);
                return;
            }
            Err(e) => {
                ctx.warn(format!("{e}; retrying pairing in 30 s"));
                ctx.timer(T_PAIR, 30_000);
                return;
            }
        };
        // Trust on first use: the certificate the bridge shows while the user pairs it.
        if self.pin.is_none() {
            self.pin = r.certificate.clone();
        }
        let first = r
            .json()
            .and_then(|v| v.get(0).cloned())
            .unwrap_or(Value::Null);
        if let Some(ok) = first.get("success") {
            self.key = ok
                .get("username")
                .and_then(Value::as_str)
                .map(str::to_string);
            self.client_key = ok
                .get("clientkey")
                .and_then(Value::as_str)
                .map(str::to_string);
            if self.key.is_some() {
                self.save(ctx);
                ctx.info("paired with the Hue Bridge");
                self.connect(ctx);
                return;
            }
        }
        let code = first.pointer("/error/type").and_then(Value::as_u64);
        if code == Some(101) {
            if !asked {
                ctx.notify(format!(
                    "press the round link button on the Hue Bridge at {} to pair it with enbygg",
                    self.host
                ));
                self.phase = Phase::Pairing {
                    until_ms,
                    asked: true,
                };
            }
            if ctx.now_ms() < until_ms {
                ctx.timer(T_PAIR, 2_000);
            } else {
                ctx.warn("the link button was not pressed in time; asking again");
                self.phase = Phase::Pairing {
                    until_ms: ctx.now_ms() + PAIR_WINDOW_MS,
                    asked: false,
                };
                ctx.timer(T_PAIR, 2_000);
            }
            return;
        }
        ctx.warn(format!(
            "unexpected pairing reply (HTTP {}): {}; retrying in 30 s",
            r.status,
            r.body.chars().take(200).collect::<String>()
        ));
        ctx.timer(T_PAIR, 30_000);
    }

    fn unauthorized(&mut self, ctx: &mut Ctx) {
        ctx.warn("the Hue Bridge refused enbygg's key; pairing again");
        self.key = None;
        self.client_key = None;
        self.save(ctx);
        ctx.close(self.conn);
        ctx.cancel_timer(T_HEALTH);
        ctx.all_unavailable();
        self.pair(ctx);
    }

    fn certificate_changed(&mut self, ctx: &mut Ctx) {
        let message = format!(
            "the Hue Bridge at {} shows a different certificate than when it was paired \
             (certificate changed), so enbygg stopped talking to it. If you reset or replaced \
             the bridge, delete the saved data named below and restart to pair again",
            self.host
        );
        self.stop(ctx, message);
    }

    // The event stream.

    fn connect(&mut self, ctx: &mut Ctx) {
        self.phase = Phase::Connecting;
        self.conn = self.conn.wrapping_add(1).max(1);
        self.stream = sse::Stream::new();
        ctx.connect(
            self.conn,
            &self.host,
            self.port,
            Some(Tls::pinned(self.pin.as_deref())),
        );
    }

    fn received(&mut self, data: &[u8], ctx: &mut Ctx) {
        let out = match self.stream.push(data) {
            Ok(out) => out,
            Err(why) => {
                ctx.close(self.conn);
                self.closed(Some(NetError::new(ErrorKind::Io, why)), ctx);
                return;
            }
        };
        for o in out {
            match o {
                sse::Out::Status(200) => {
                    self.request(ctx, Pending::Resources, "GET", "/clip/v2/resource", None)
                }
                sse::Out::Status(401 | 403) => {
                    self.unauthorized(ctx);
                    return;
                }
                sse::Out::Status(s) => {
                    ctx.close(self.conn);
                    self.closed(
                        Some(NetError::new(
                            ErrorKind::Io,
                            format!("the event stream answered HTTP {s}"),
                        )),
                        ctx,
                    );
                    return;
                }
                sse::Out::Event(text) => self.events(&text, ctx),
            }
        }
    }

    fn closed(&mut self, error: Option<NetError>, ctx: &mut Ctx) {
        if matches!(self.phase, Phase::Pairing { .. } | Phase::Stopped) {
            return;
        }
        if let Some(e) = &error
            && e.kind == ErrorKind::CertificateMismatch
        {
            self.certificate_changed(ctx);
            return;
        }
        let why = error.map_or("the event stream ended".to_string(), |e| e.message);
        if self.phase == Phase::Running || self.backoff_ms == 1_000 {
            ctx.warn(format!("{why}; reconnecting"));
        }
        self.phase = Phase::Connecting;
        self.pending.retain(|_, p| matches!(p, Pending::Put { .. }));
        ctx.cancel_timer(T_HEALTH);
        ctx.all_unavailable();
        ctx.timer(T_RECONNECT, self.backoff_ms);
        self.backoff_ms = (self.backoff_ms * 2).min(MAX_BACKOFF_MS);
    }

    fn events(&mut self, text: &str, ctx: &mut Ctx) {
        let Ok(Value::Array(list)) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let Some(bridge) = self.bridge.as_mut() else {
            return;
        };
        let mut refetch = false;
        let mut touched = Vec::new();
        for ev in &list {
            let items = ev
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            match ev.get("type").and_then(Value::as_str) {
                Some("update") => {
                    for item in items {
                        let Some(id) = item.get("id").and_then(Value::as_str) else {
                            continue;
                        };
                        if let Some(r) = bridge.res.get_mut(id) {
                            model::merge(r, &item);
                            touched.push(id.to_string());
                        }
                        // A renamed device or room changes entity names.
                        if matches!(
                            item.get("type").and_then(Value::as_str),
                            Some("device" | "room")
                        ) {
                            refetch = true;
                        }
                    }
                }
                Some("add" | "delete") => refetch = true,
                _ => {}
            }
        }
        let keys: Vec<String> = touched.iter().flat_map(|id| bridge.affected(id)).collect();
        for k in keys {
            self.publish(&k, ctx);
        }
        if refetch {
            self.request(ctx, Pending::Resources, "GET", "/clip/v2/resource", None);
        }
    }

    fn response(&mut self, p: Pending, result: Result<Response, NetError>, ctx: &mut Ctx) {
        if p != Pending::Pair
            && let Ok(r) = &result
            && matches!(r.status, 401 | 403)
        {
            self.unauthorized(ctx);
            return;
        }
        if let Err(e) = &result
            && e.kind == ErrorKind::CertificateMismatch
        {
            self.certificate_changed(ctx);
            return;
        }
        match p {
            Pending::Pair => self.pair_reply(result, ctx),
            Pending::Resources => match result {
                Ok(r) if r.ok() => {
                    let list = r
                        .json()
                        .and_then(|v| v.get("data").and_then(Value::as_array).cloned())
                        .unwrap_or_default();
                    self.loaded(&list, ctx);
                }
                Ok(r) => {
                    ctx.warn(format!(
                        "listing the bridge's devices failed (HTTP {}); reconnecting",
                        r.status
                    ));
                    ctx.close(self.conn);
                    self.closed(None, ctx);
                }
                Err(e) => {
                    ctx.close(self.conn);
                    self.closed(Some(e), ctx);
                }
            },
            Pending::Health => match result {
                Ok(_) => ctx.timer(T_HEALTH, HEALTH_EVERY_MS),
                Err(e) => {
                    ctx.close(self.conn);
                    self.closed(Some(e), ctx);
                }
            },
            Pending::Put { light } => {
                // Hue reports a partial failure as 207 with an `errors` list.
                let errors = |r: &Response| {
                    r.json()
                        .and_then(|v| v.get("errors").and_then(Value::as_array).cloned())
                        .filter(|e| !e.is_empty())
                        .map(|e| {
                            e.iter()
                                .filter_map(|x| x.get("description").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                };
                let failure = match &result {
                    Ok(r) if r.ok() => errors(r),
                    Ok(r) => Some(format!(
                        "HTTP {}: {}",
                        r.status,
                        r.body.chars().take(200).collect::<String>()
                    )),
                    Err(e) => Some(e.message.clone()),
                };
                if let Some(f) = failure {
                    let name = self
                        .descs
                        .get(&light)
                        .map_or(light.clone(), |d| d.name.clone());
                    ctx.warn(format!("{name}: the bridge did not take a command: {f}"));
                }
            }
        }
    }

    /// A full resource list: create, rename and remove entities, then show every state.
    fn loaded(&mut self, list: &[Value], ctx: &mut Ctx) {
        let bridge = Bridge::load(list);
        let new = bridge.entities();
        for (k, d) in &new {
            if self.descs.get(k) != Some(d) {
                ctx.add_entity(d.clone());
            }
        }
        for k in self.descs.keys() {
            if !new.contains_key(k) {
                ctx.remove_entity(k);
            }
        }
        self.descs = new;
        self.bridge = Some(bridge);
        let was_connecting = self.phase == Phase::Connecting;
        self.phase = Phase::Running;
        self.backoff_ms = 1_000;
        if was_connecting {
            if !self.announced {
                ctx.info(format!("connected, {} entities", self.descs.len()));
                self.announced = true;
            } else {
                ctx.info("connected again");
            }
            ctx.timer(T_HEALTH, HEALTH_EVERY_MS);
        }
        let keys: Vec<String> = self.descs.keys().cloned().collect();
        for k in keys {
            self.publish(&k, ctx);
        }
    }

    fn publish(&self, key: &str, ctx: &mut Ctx) {
        if !self.descs.contains_key(key) || self.phase != Phase::Running {
            return;
        }
        let Some(b) = &self.bridge else { return };
        if !b.reachable(key) {
            ctx.unavailable(key);
            return;
        }
        if let Some(s) = b.state(key) {
            ctx.update(key, s);
        }
    }

    fn command(&mut self, entity: &str, command: &Command, ctx: &mut Ctx) {
        let Some(light) = self
            .bridge
            .as_ref()
            .and_then(|b| b.res.get(entity))
            .filter(|r| r.get("type").and_then(Value::as_str) == Some("light"))
            .cloned()
        else {
            return;
        };
        if self.phase != Phase::Running {
            let name = self.descs.get(entity).map_or(entity, |d| d.name.as_str());
            ctx.warn(format!(
                "{name}: not connected to the bridge; command dropped"
            ));
            return;
        }
        let body = model::light_command(&light, command);
        self.request(
            ctx,
            Pending::Put {
                light: entity.to_string(),
            },
            "PUT",
            &format!("/clip/v2/resource/light/{entity}"),
            Some(body),
        );
    }
}

enbygg_plugin::export!(Hue);

#[cfg(test)]
mod tests;
