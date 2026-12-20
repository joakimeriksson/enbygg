//! MQTT devices for enbygg: anything that announces itself with Home Assistant's MQTT discovery.
//!
//! Many bridges and firmwares (Tasmota, ESPHome, OpenMQTTGateway, home-made bridges like a
//! ThermIQ heat pump reader) publish a description of each value on
//! `homeassistant/<component>/…/config`. This plugin reads those descriptions as data: the
//! state topic, unit, device class and the device. It has **no template engine**: a
//! `value_template` that only points at a field (`{{ value_json.temperature }}`, optionally
//! `| float`, `| int`, `| round(1)`) is read directly, and anything more is listed in the log
//! as not supported, so nothing is guessed.
//!
//! - **Sensors** (numbers and text) and **binary sensors**. Other components (switches,
//!   climate, …) are listed in the log until enbygg reads them; nothing is ever written to the
//!   devices.
//! - Availability topics (`online`/`offline`, all three availability modes) and `expire_after`:
//!   a bridge that stops publishing makes its values unavailable instead of frozen.
//! - Removing an announcement (an empty retained message) removes the entity.
//!
//! Like every enbygg plugin it never touches the network itself, so the same code runs built
//! in or as a sandboxed WebAssembly plugin.

pub mod discovery;
pub mod value;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use enbygg_mqtt::{Connect, ConnectCode, Decoder, Packet, QoS};
use enbygg_plugin::entity::{EntityState, Kind};
use enbygg_plugin::{Ctx, Event, Json, Manifest, Plugin, config_str};

use crate::discovery::{Ent, Mode, Skip};
use crate::value::Got;

const PING: u32 = 1;
const RECONNECT: u32 = 2;
const EXPIRY: u32 = 3;
const KEEP_ALIVE_S: u16 = 60;
const PING_EVERY_MS: u64 = 30_000;
const EXPIRY_CHECK_MS: u64 = 5_000;
const BACKOFF_MIN_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 60_000;
const MAX_PACKET: usize = 1 << 20;

#[derive(Debug, Clone, Default)]
struct Settings {
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
    client_id: String,
    prefix: String,
}

#[derive(Default)]
pub struct Mqtt {
    s: Settings,
    conn: u32,
    decoder: Option<Decoder>,
    connected: bool,
    ping_pending: bool,
    backoff_ms: u64,
    packet_id: u16,
    /// Entity key → what was announced.
    ents: BTreeMap<String, Ent>,
    /// Announcement topic → entity key.
    by_config: HashMap<String, String>,
    /// The last raw announcement per topic, to skip unchanged repeats.
    config_raw: HashMap<String, String>,
    /// Entity key → last state.
    last: HashMap<String, EntityState>,
    /// Entity key → when its state last arrived (for `expire_after`).
    seen_at: HashMap<String, i64>,
    expired: HashSet<String>,
    /// Availability topic → (online, arrival order).
    avail: HashMap<String, (bool, u64)>,
    avail_seq: u64,
    subscribed: BTreeSet<String>,
    /// Component → announced names, for one log line per component.
    skipped: BTreeMap<String, BTreeSet<String>>,
    warned: BTreeSet<String>,
    announced: usize,
}

impl Plugin for Mqtt {
    fn manifest() -> Manifest {
        Manifest::new("mqtt", "MQTT devices", env!("CARGO_PKG_VERSION"))
            .description(
                "Sensors from any MQTT device or bridge that announces itself with Home \
                 Assistant discovery (Tasmota, ESPHome, home-made bridges), read without templates",
            )
            .network("{host=127.0.0.1}:{port=1883}")
            .domains(&["sensor", "binary_sensor"])
            .config(
                "host",
                false,
                "The MQTT broker (default: this machine, 127.0.0.1)",
            )
            .config("port", false, "The broker's port (default 1883)")
            .config("username", false, "Login for the broker, if it needs one")
            .config("password", false, "Password for the broker")
            .config(
                "discovery_prefix",
                false,
                "Where devices announce themselves (default homeassistant)",
            )
            .config(
                "client_id",
                false,
                "MQTT client id (default: enbygg-<random>)",
            )
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        match event {
            Event::Start { config, stored } => self.start(&config, stored.as_ref(), ctx),
            Event::Connected { conn, .. } if conn == self.conn => self.on_connected(ctx),
            Event::Received { conn, data } if conn == self.conn => self.on_bytes(&data, ctx),
            Event::Closed { conn, error } if conn == self.conn => {
                let why = error.map_or("the broker closed the connection".into(), |e| e.message);
                self.lost(&why, ctx);
            }
            Event::Timer { id: PING } => self.ping(ctx),
            Event::Timer { id: RECONNECT } => self.connect(ctx),
            Event::Timer { id: EXPIRY } => self.check_expiry(ctx),
            Event::Command { entity, .. } => {
                ctx.warn(format!(
                    "{entity} is read-only: this plugin never writes to devices"
                ));
            }
            _ => {}
        }
    }
}

impl Mqtt {
    fn start(&mut self, config: &Json, stored: Option<&Json>, ctx: &mut Ctx) {
        let port = match config_str(config, "port").map(|p| p.parse::<u16>()) {
            None => 1883,
            Some(Ok(p)) => p,
            Some(Err(_)) => {
                ctx.fail("`port` must be a number from 1 to 65535");
                return;
            }
        };
        let client_id = config_str(config, "client_id")
            .or_else(|| stored.and_then(|s| config_str(s, "client_id")))
            .unwrap_or_else(|| {
                let mut r = [0u8; 4];
                ctx.random(&mut r);
                let id = format!(
                    "enbygg-{}",
                    r.iter().map(|b| format!("{b:02x}")).collect::<String>()
                );
                ctx.store(serde_json::json!({"client_id": id}));
                id
            });
        let prefix = config_str(config, "discovery_prefix")
            .map(|b| b.trim_end_matches('/').to_string())
            .unwrap_or_else(|| "homeassistant".into());
        self.s = Settings {
            host: config_str(config, "host").unwrap_or_else(|| "127.0.0.1".into()),
            port,
            username: config_str(config, "username"),
            password: config_str(config, "password"),
            client_id,
            prefix,
        };
        self.backoff_ms = BACKOFF_MIN_MS;
        self.connect(ctx);
    }

    // Connection -------------------------------------------------------------------------------

    fn connect(&mut self, ctx: &mut Ctx) {
        self.conn = self.conn.wrapping_add(1).max(1);
        self.decoder = Some(Decoder::new(MAX_PACKET));
        self.connected = false;
        self.ping_pending = false;
        self.subscribed.clear();
        ctx.connect(self.conn, &self.s.host, self.s.port, None);
    }

    fn on_connected(&mut self, ctx: &mut Ctx) {
        let c = Connect {
            client_id: self.s.client_id.clone(),
            keep_alive: KEEP_ALIVE_S,
            clean_session: true,
            username: self.s.username.clone(),
            password: self.s.password.as_ref().map(|p| p.as_bytes().to_vec()),
            will: None,
            level: 4,
        };
        ctx.send(self.conn, Packet::Connect(c).to_bytes());
    }

    fn lost(&mut self, why: &str, ctx: &mut Ctx) {
        if self.connected {
            ctx.warn(format!(
                "lost the broker at {}:{}: {why}",
                self.s.host, self.s.port
            ));
        } else {
            ctx.warn(format!(
                "could not reach the MQTT broker at {}:{}: {why} (retrying in {} s)",
                self.s.host,
                self.s.port,
                self.backoff_ms / 1000
            ));
        }
        self.connected = false;
        ctx.cancel_timer(PING);
        ctx.close(self.conn);
        ctx.all_unavailable();
        ctx.timer(RECONNECT, self.backoff_ms);
        self.backoff_ms = (self.backoff_ms * 2).min(BACKOFF_MAX_MS);
    }

    fn ping(&mut self, ctx: &mut Ctx) {
        if !self.connected {
            return;
        }
        if self.ping_pending {
            self.lost("the broker stopped answering pings", ctx);
            return;
        }
        self.ping_pending = true;
        ctx.send(self.conn, Packet::PingReq.to_bytes());
        ctx.timer(PING, PING_EVERY_MS);
    }

    fn next_id(&mut self) -> u16 {
        self.packet_id = self.packet_id.wrapping_add(1).max(1);
        self.packet_id
    }

    fn subscribe(&mut self, topics: Vec<String>, ctx: &mut Ctx) {
        let new: Vec<String> = topics
            .into_iter()
            .filter(|t| !self.subscribed.contains(t))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if new.is_empty() || !self.connected {
            return;
        }
        self.subscribed.extend(new.iter().cloned());
        let packet_id = self.next_id();
        ctx.send(
            self.conn,
            Packet::Subscribe {
                packet_id,
                filters: new.into_iter().map(|t| (t, QoS::AtMostOnce)).collect(),
            }
            .to_bytes(),
        );
    }

    fn on_bytes(&mut self, data: &[u8], ctx: &mut Ctx) {
        let Some(d) = self.decoder.as_mut() else {
            return;
        };
        d.push(data);
        let mut packets = Vec::new();
        loop {
            match d.next_packet() {
                Ok(Some(p)) => packets.push(p),
                Ok(None) => break,
                Err(e) => {
                    for p in packets {
                        self.on_packet(p, ctx);
                    }
                    self.lost(&e.to_string(), ctx);
                    return;
                }
            }
        }
        for p in packets {
            self.on_packet(p, ctx);
        }
    }

    fn on_packet(&mut self, p: Packet, ctx: &mut Ctx) {
        match p {
            Packet::ConnAck { code, .. } => {
                if code != ConnectCode::Accepted {
                    ctx.error(format!(
                        "the broker at {}:{} refused the login: {}",
                        self.s.host,
                        self.s.port,
                        code.describe()
                    ));
                    if code == ConnectCode::BadCredentials || code == ConnectCode::NotAuthorized {
                        self.backoff_ms = BACKOFF_MAX_MS;
                    }
                    self.lost("refused", ctx);
                    return;
                }
                ctx.info(format!(
                    "connected to the MQTT broker at {}:{}",
                    self.s.host, self.s.port
                ));
                self.connected = true;
                self.backoff_ms = BACKOFF_MIN_MS;
                let mut topics = vec![format!("{}/#", self.s.prefix)];
                topics.extend(self.data_topics());
                self.subscribe(topics, ctx);
                ctx.timer(PING, PING_EVERY_MS);
                self.show_all(ctx);
            }
            Packet::Publish(p) => {
                match (p.qos, p.packet_id) {
                    (QoS::AtLeastOnce, Some(id)) => {
                        ctx.send(self.conn, Packet::PubAck(id).to_bytes())
                    }
                    (QoS::ExactlyOnce, Some(id)) => {
                        ctx.send(self.conn, Packet::PubRec(id).to_bytes())
                    }
                    _ => {}
                }
                self.on_message(&p.topic, &p.payload, ctx);
            }
            Packet::PubRel(id) => ctx.send(self.conn, Packet::PubComp(id).to_bytes()),
            Packet::PingResp => self.ping_pending = false,
            Packet::SubAck { codes, .. } if codes.contains(&enbygg_mqtt::SUBACK_FAILURE) => {
                self.warn_once(
                    "suback".into(),
                    "the broker refused a subscription (check its access rules)".into(),
                    ctx,
                );
            }
            _ => {}
        }
    }

    fn warn_once(&mut self, key: String, msg: String, ctx: &mut Ctx) {
        if self.warned.insert(key) {
            ctx.warn(msg);
        }
    }

    /// Every state and availability topic the announced entities use.
    fn data_topics(&self) -> Vec<String> {
        self.ents
            .values()
            .flat_map(|e| {
                std::iter::once(e.state_topic.clone())
                    .chain(e.availability.iter().map(|a| a.topic.clone()))
            })
            .collect()
    }

    // Messages ---------------------------------------------------------------------------------

    fn on_message(&mut self, topic: &str, payload: &[u8], ctx: &mut Ctx) {
        let text = String::from_utf8_lossy(payload);
        if let Some(rest) = topic
            .strip_prefix(self.s.prefix.as_str())
            .and_then(|r| r.strip_prefix('/'))
            .and_then(|r| r.strip_suffix("/config"))
        {
            self.on_announcement(topic, rest, &text, ctx);
            return;
        }
        let mut avail_changed = false;
        for a_topic in self
            .ents
            .values()
            .flat_map(|e| e.availability.iter())
            .filter(|a| a.topic == topic)
            .cloned()
            .collect::<Vec<_>>()
        {
            let v = match a_topic.value.read(&text) {
                Got::Text(t) => t,
                Got::Number(n) => n.to_string(),
                Got::Missing => continue,
            };
            let online = if v.eq_ignore_ascii_case(&a_topic.online) {
                true
            } else if v.eq_ignore_ascii_case(&a_topic.offline) {
                false
            } else {
                continue;
            };
            self.avail_seq += 1;
            if self.avail.get(topic).map(|x| x.0) != Some(online) {
                avail_changed = true;
            }
            self.avail
                .insert(topic.to_string(), (online, self.avail_seq));
            break;
        }
        let now = ctx.now_ms();
        let keys: Vec<String> = self
            .ents
            .values()
            .filter(|e| e.state_topic == topic)
            .map(|e| e.key.clone())
            .collect();
        for key in &keys {
            let Some(e) = self.ents.get(key) else {
                continue;
            };
            self.seen_at.insert(key.clone(), now);
            let was_expired = self.expired.remove(key);
            let state = read(e, &text);
            let changed = state.is_some() && state.as_ref() != self.last.get(key);
            if let Some(s) = state {
                self.last.insert(key.clone(), s);
            }
            if changed || was_expired {
                self.show(key, ctx);
            }
        }
        if avail_changed {
            let affected: Vec<String> = self
                .ents
                .values()
                .filter(|e| e.availability.iter().any(|a| a.topic == topic))
                .map(|e| e.key.clone())
                .collect();
            for k in affected {
                self.show(&k, ctx);
            }
        }
    }

    fn on_announcement(&mut self, topic: &str, rest: &str, text: &str, ctx: &mut Ctx) {
        let Some((component, path)) = rest.split_once('/') else {
            return;
        };
        if self.config_raw.get(topic).map(String::as_str) == Some(text) {
            return;
        }
        // An empty message withdraws the announcement.
        if text.trim().is_empty() {
            self.config_raw.remove(topic);
            if let Some(key) = self.by_config.remove(topic) {
                self.forget(&key, ctx);
            }
            return;
        }
        self.config_raw.insert(topic.to_string(), text.to_string());
        let parsed = match serde_json::from_str::<Json>(text) {
            Ok(j) => discovery::parse(component, path, &j),
            Err(_) => Err(Skip::Problem("the announcement is not JSON".into())),
        };
        let ent = match parsed {
            Ok(e) => e,
            Err(Skip::Component(c)) => {
                let name = serde_json::from_str::<Json>(text)
                    .ok()
                    .and_then(|j| j.get("name").and_then(Json::as_str).map(str::to_string))
                    .unwrap_or_else(|| path.to_string());
                if self.skipped.entry(c.clone()).or_default().insert(name) {
                    let names: Vec<&str> = self.skipped[&c].iter().map(String::as_str).collect();
                    let msg = format!(
                        "MQTT {c} entities are not read yet; skipping {}",
                        names.join(", ")
                    );
                    if names.len() == 1 || names.len().is_multiple_of(10) {
                        ctx.info(msg);
                    }
                }
                return;
            }
            Err(Skip::Problem(why)) => {
                self.warn_once(
                    format!("problem:{topic}"),
                    format!("skipping the MQTT announcement {topic}: {why}"),
                    ctx,
                );
                return;
            }
        };
        if let Some(old) = self.by_config.get(topic).cloned()
            && old != ent.key
        {
            self.forget(&old, ctx);
        }
        let key = ent.key.clone();
        let changed_desc = self.ents.get(&key).is_none_or(|o| o.desc != ent.desc);
        let topics: Vec<String> = std::iter::once(ent.state_topic.clone())
            .chain(ent.availability.iter().map(|a| a.topic.clone()))
            .collect();
        let has_expiry = ent.expire_after_ms.is_some();
        let new = !self.ents.contains_key(&key);
        self.by_config.insert(topic.to_string(), key.clone());
        if changed_desc {
            ctx.add_entity(ent.desc.clone());
        }
        self.ents.insert(key.clone(), ent);
        if new {
            self.announced += 1;
            if self.announced == 1 {
                ctx.info("found MQTT devices announcing themselves".to_string());
            }
            // Until a value arrives, `expire_after` counts from now.
            self.seen_at.insert(key.clone(), ctx.now_ms());
        }
        self.subscribe(topics, ctx);
        if has_expiry {
            ctx.timer(EXPIRY, EXPIRY_CHECK_MS);
        }
        self.show(&key, ctx);
    }

    fn forget(&mut self, key: &str, ctx: &mut Ctx) {
        self.ents.remove(key);
        self.last.remove(key);
        self.seen_at.remove(key);
        self.expired.remove(key);
        ctx.remove_entity(key);
    }

    fn check_expiry(&mut self, ctx: &mut Ctx) {
        let now = ctx.now_ms();
        let mut any = false;
        let mut newly = Vec::new();
        for e in self.ents.values() {
            let Some(after) = e.expire_after_ms else {
                continue;
            };
            any = true;
            let seen = self.seen_at.get(&e.key).copied().unwrap_or(now);
            if now - seen >= after && !self.expired.contains(&e.key) {
                newly.push(e.key.clone());
            }
        }
        for k in newly {
            self.expired.insert(k.clone());
            self.show(&k, ctx);
        }
        if any {
            ctx.timer(EXPIRY, EXPIRY_CHECK_MS);
        }
    }

    // Showing state ----------------------------------------------------------------------------

    fn available(&self, e: &Ent) -> bool {
        if !self.connected || self.expired.contains(&e.key) {
            return false;
        }
        if e.availability.is_empty() {
            return true;
        }
        let known: Vec<(bool, u64)> = e
            .availability
            .iter()
            .filter_map(|a| self.avail.get(&a.topic).copied())
            .collect();
        match e.mode {
            Mode::Latest => known.iter().max_by_key(|x| x.1).is_some_and(|x| x.0),
            Mode::Any => known.iter().any(|x| x.0),
            Mode::All => known.len() == e.availability.len() && known.iter().all(|x| x.0),
        }
    }

    fn show(&self, key: &str, ctx: &mut Ctx) {
        let Some(e) = self.ents.get(key) else { return };
        if !self.available(e) {
            ctx.unavailable(key);
            return;
        }
        let state = self.last.get(key).cloned().unwrap_or_else(|| unknown(e));
        ctx.update(key, state);
    }

    fn show_all(&self, ctx: &mut Ctx) {
        for k in self.ents.keys() {
            self.show(k, ctx);
        }
    }
}

fn unknown(e: &Ent) -> EntityState {
    match (&e.binary, &e.desc.kind) {
        (Some(_), _) => EntityState::On { on: None },
        (None, Kind::Sensor { .. }) if !e.numeric => EntityState::Text { value: None },
        _ => EntityState::Number { value: None },
    }
}

/// The entity's state from one message; `None` keeps the last one (the field is missing).
fn read(e: &Ent, payload: &str) -> Option<EntityState> {
    let got = e.value.read(payload);
    if let Some((on, off)) = &e.binary {
        let v = match got {
            Got::Text(t) => t,
            Got::Number(n) => trim_number(n),
            Got::Missing => return None,
        };
        let on = if v.eq_ignore_ascii_case(on) {
            Some(true)
        } else if v.eq_ignore_ascii_case(off) {
            Some(false)
        } else {
            None
        };
        return Some(EntityState::On { on });
    }
    Some(match got {
        Got::Number(n) => EntityState::Number { value: Some(n) },
        Got::Text(t) => match t.trim().parse::<f64>() {
            Ok(n) if n.is_finite() => EntityState::Number { value: Some(n) },
            _ if e.numeric => EntityState::Number { value: None },
            _ if t.is_empty() || t == "unknown" || t == "None" => EntityState::Text { value: None },
            _ => EntityState::Text { value: Some(t) },
        },
        Got::Missing => return None,
    })
}

/// `1.0` → `"1"`, so `pl_on: 1` matches a numeric payload.
fn trim_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

enbygg_plugin::export!(Mqtt);

#[cfg(test)]
mod tests;
