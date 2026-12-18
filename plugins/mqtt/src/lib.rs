//! MQTT devices for enbygg, found through Home Assistant's MQTT discovery.
//!
//! Zigbee2MQTT, ESPHome, Tasmota (with `SetOption19 1`), Shelly, Valetudo, OpenMQTTGateway,
//! Z-Wave JS UI and many DIY devices announce their entities on `homeassistant/…/config`.
//! This plugin connects to a broker (enbygg's own, or any other), listens for those
//! announcements, and turns them into enbygg entities:
//!
//! - **Both discovery forms:** one config per entity (`homeassistant/sensor/x/config`) and one
//!   per device with its `components` (`homeassistant/device/x/config`), with HA's key
//!   abbreviations and `~` base topics.
//! - **Platforms:** sensor, binary sensor (with `off_delay`), switch, and light in the
//!   `json` and basic schemas (brightness, colour temperature). Others are counted and
//!   logged, so it is clear what a home is missing.
//! - **Value templates** in HA's Jinja dialect, and availability topics in all three modes.
//! - **Birth and will** on `homeassistant/status`, so devices re-announce themselves when
//!   enbygg (re)connects, as they do for Home Assistant.
//!
//! Like every enbygg plugin it never touches the network itself, so the same code runs built
//! in or as a sandboxed WebAssembly plugin.

pub mod abbrev;
pub mod entities;
pub mod template;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use enbygg_mqtt::{Connect, ConnectCode, Decoder, Packet, Publish, QoS, Will};
use enbygg_plugin::entity::{EntityState, Kind};
use enbygg_plugin::{Ctx, Event, Json, Manifest, Plugin, config_str};

use crate::entities::{Entity, Out, PLATFORMS, Role};
use crate::template::Templates;

const PING: u32 = 1;
const RECONNECT: u32 = 2;
/// Entity timers (`off_delay`, `expire_after`) start here.
const ENTITY_TIMERS: u32 = 1000;
const KEEP_ALIVE_S: u16 = 60;
const PING_EVERY_MS: u64 = 30_000;
const BACKOFF_MIN_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 60_000;
const MAX_PACKET: usize = 4 << 20;

#[derive(Debug, Clone, Default)]
struct Settings {
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
    client_id: String,
    prefix: String,
    status_topic: String,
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
    templates: Templates,
    entities: BTreeMap<String, Entity>,
    /// The raw discovery payload each entity came from, to skip unchanged re-announcements.
    raw: HashMap<String, String>,
    /// Discovery topic → the entity keys it created.
    sources: HashMap<String, Vec<String>>,
    /// State and availability topic → who listens.
    routes: HashMap<String, Vec<(String, Role)>>,
    subscribed: BTreeSet<String>,
    to_subscribe: Vec<(String, QoS)>,
    timers: HashMap<u32, String>,
    timer_of: HashMap<String, u32>,
    next_timer: u32,
    unsupported: BTreeMap<String, usize>,
    warned: BTreeSet<String>,
}

impl Plugin for Mqtt {
    fn manifest() -> Manifest {
        Manifest::new("mqtt", "MQTT", env!("CARGO_PKG_VERSION"))
            .description(
                "MQTT devices that announce themselves with Home Assistant discovery: \
                 Zigbee2MQTT, ESPHome, Tasmota, Shelly and more",
            )
            .network("{host=127.0.0.1}:{port=1883}")
            .domains(PLATFORMS)
            .config(
                "host",
                false,
                "The broker's address (default: this machine, 127.0.0.1)",
            )
            .config("port", false, "The broker's port (default 1883)")
            .config("username", false, "Login for the broker, if it needs one")
            .config("password", false, "Password for the broker")
            .config(
                "discovery_prefix",
                false,
                "Topic prefix devices announce themselves under (default homeassistant)",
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
            Event::Timer { id } => self.entity_timer(id, ctx),
            Event::Command { entity, command } => {
                let Some(e) = self.entities.get_mut(&entity) else {
                    return;
                };
                match e.command(&command, &mut self.templates) {
                    Ok((outs, changed)) => {
                        if !self.connected {
                            ctx.warn(format!(
                                "not connected to the broker; {entity} was not commanded"
                            ));
                            return;
                        }
                        for o in outs {
                            self.publish(o, ctx);
                        }
                        if changed {
                            self.show(&entity, ctx);
                        }
                    }
                    Err(e) => ctx.warn(format!("{entity}: {e}")),
                }
            }
            _ => {}
        }
        self.flush_subscriptions(ctx);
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
        let prefix =
            config_str(config, "discovery_prefix").unwrap_or_else(|| "homeassistant".into());
        self.s = Settings {
            host: config_str(config, "host").unwrap_or_else(|| "127.0.0.1".into()),
            port,
            username: config_str(config, "username"),
            password: config_str(config, "password"),
            client_id,
            status_topic: format!("{prefix}/status"),
            prefix,
        };
        self.next_timer = ENTITY_TIMERS;
        self.backoff_ms = BACKOFF_MIN_MS;
        self.connect(ctx);
    }

    fn connect(&mut self, ctx: &mut Ctx) {
        self.conn = self.conn.wrapping_add(1).max(1);
        self.decoder = Some(Decoder::new(MAX_PACKET));
        self.connected = false;
        self.ping_pending = false;
        ctx.connect(self.conn, &self.s.host, self.s.port, None);
    }

    fn on_connected(&mut self, ctx: &mut Ctx) {
        let c = Connect {
            client_id: self.s.client_id.clone(),
            keep_alive: KEEP_ALIVE_S,
            clean_session: true,
            username: self.s.username.clone(),
            password: self.s.password.as_ref().map(|p| p.as_bytes().to_vec()),
            will: Some(Will {
                topic: self.s.status_topic.clone(),
                payload: b"offline".to_vec(),
                qos: QoS::AtMostOnce,
                retain: false,
            }),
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
        self.subscribed.clear();
        self.to_subscribe.clear();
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
                let prefix = self.s.prefix.clone();
                for f in [
                    format!("{prefix}/+/+/config"),
                    format!("{prefix}/+/+/+/config"),
                ] {
                    self.to_subscribe.push((f, QoS::AtLeastOnce));
                }
                let topics: Vec<String> = self.routes.keys().cloned().collect();
                for t in topics {
                    self.want(&t);
                }
                self.flush_subscriptions(ctx);
                // The birth message: devices re-announce themselves when they see it.
                self.publish(
                    Out {
                        topic: self.s.status_topic.clone(),
                        payload: "online".into(),
                        qos: 0,
                        retain: false,
                    },
                    ctx,
                );
                ctx.timer(PING, PING_EVERY_MS);
                let keys: Vec<String> = self.entities.keys().cloned().collect();
                for k in keys {
                    self.show(&k, ctx);
                }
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
                let payload = String::from_utf8_lossy(&p.payload).into_owned();
                self.on_message(&p.topic, &payload, ctx);
            }
            Packet::PubRel(id) => ctx.send(self.conn, Packet::PubComp(id).to_bytes()),
            Packet::PingResp => self.ping_pending = false,
            Packet::SubAck { codes, .. } if codes.contains(&enbygg_mqtt::SUBACK_FAILURE) => {
                ctx.warn("the broker refused a subscription (check its access rules)");
            }
            _ => {}
        }
    }

    fn publish(&mut self, o: Out, ctx: &mut Ctx) {
        let qos = if o.qos >= 1 {
            QoS::AtLeastOnce
        } else {
            QoS::AtMostOnce
        };
        let id = if qos == QoS::AtMostOnce {
            0
        } else {
            self.next_id()
        };
        let p = Publish::new(&o.topic, o.payload.into_bytes())
            .retain(o.retain)
            .qos(qos, id);
        ctx.send(self.conn, Packet::Publish(p).to_bytes());
    }

    fn want(&mut self, topic: &str) {
        if self.connected && self.subscribed.insert(topic.to_string()) {
            self.to_subscribe.push((topic.to_string(), QoS::AtMostOnce));
        }
    }

    fn flush_subscriptions(&mut self, ctx: &mut Ctx) {
        if !self.connected || self.to_subscribe.is_empty() {
            self.to_subscribe.clear();
            return;
        }
        let all = std::mem::take(&mut self.to_subscribe);
        for chunk in all.chunks(64) {
            let packet_id = self.next_id();
            ctx.send(
                self.conn,
                Packet::Subscribe {
                    packet_id,
                    filters: chunk.to_vec(),
                }
                .to_bytes(),
            );
        }
    }

    fn unsubscribe_unused(&mut self, topics: Vec<String>, ctx: &mut Ctx) {
        let gone: Vec<String> = topics
            .into_iter()
            .filter(|t| !self.routes.contains_key(t) && self.subscribed.remove(t))
            .collect();
        if self.connected && !gone.is_empty() {
            let packet_id = self.next_id();
            ctx.send(
                self.conn,
                Packet::Unsubscribe {
                    packet_id,
                    filters: gone,
                }
                .to_bytes(),
            );
        }
    }

    fn warn_once(&mut self, key: String, msg: String, ctx: &mut Ctx) {
        if self.warned.insert(key) {
            ctx.warn(msg);
        }
    }

    // Messages ---------------------------------------------------------------------------------

    fn on_message(&mut self, topic: &str, payload: &str, ctx: &mut Ctx) {
        if let Some(rest) = topic
            .strip_prefix(&self.s.prefix)
            .and_then(|r| r.strip_prefix('/'))
            .and_then(|r| r.strip_suffix("/config"))
        {
            self.discovery(topic, rest, payload, ctx);
            return;
        }
        let Some(listeners) = self.routes.get(topic).cloned() else {
            return;
        };
        for (key, role) in listeners {
            let Some(e) = self.entities.get_mut(&key) else {
                continue;
            };
            match e.on_message(role, payload, &mut self.templates) {
                Ok(changed) => {
                    let (off_delay, expire, on) = (e.off_delay_ms, e.expire_after_ms, e.is_on());
                    if changed {
                        self.show(&key, ctx);
                    }
                    if role == Role::State {
                        if let Some(ms) = off_delay
                            && on
                        {
                            self.arm(&key, ms, ctx);
                        }
                        if let Some(ms) = expire {
                            self.arm(&key, ms, ctx);
                        }
                    }
                }
                Err(why) => {
                    ctx.debug(format!("{key}: ignored a message on {topic}: {why}"));
                    self.warn_once(
                        format!("bad:{key}"),
                        format!("{key}: could not read a message on {topic}: {why}"),
                        ctx,
                    );
                }
            }
        }
    }

    /// Publish an entity's state, or unavailable.
    fn show(&mut self, key: &str, ctx: &mut Ctx) {
        let Some(e) = self.entities.get(key) else {
            return;
        };
        if !self.connected || !e.available() {
            ctx.unavailable(key);
            return;
        }
        let state = e.last.clone().unwrap_or_else(|| unknown(&e.desc.kind));
        ctx.update(key, state);
    }

    fn arm(&mut self, key: &str, ms: u64, ctx: &mut Ctx) {
        let id = match self.timer_of.get(key) {
            Some(id) => *id,
            None => {
                let id = self.next_timer;
                self.next_timer = self.next_timer.wrapping_add(1).max(ENTITY_TIMERS);
                self.timer_of.insert(key.to_string(), id);
                self.timers.insert(id, key.to_string());
                id
            }
        };
        ctx.timer(id, ms);
    }

    fn entity_timer(&mut self, id: u32, ctx: &mut Ctx) {
        let Some(key) = self.timers.get(&id).cloned() else {
            return;
        };
        let Some(e) = self.entities.get_mut(&key) else {
            return;
        };
        if e.off_delay_ms.is_some() {
            if e.force_off() {
                self.show(&key, ctx);
            }
        } else if e.expire_after_ms.is_some() {
            e.last = None;
            ctx.unavailable(&key);
        }
    }

    // Discovery --------------------------------------------------------------------------------

    fn discovery(&mut self, topic: &str, path: &str, payload: &str, ctx: &mut Ctx) {
        let parts: Vec<&str> = path.split('/').collect();
        let (component, object_id) = match parts.as_slice() {
            [c, o] | [c, _, o] => (*c, *o),
            _ => return,
        };
        let node_object = parts[1..].join("_");
        if payload.trim().is_empty() {
            self.remove_source(topic, &[], ctx);
            return;
        }
        let mut cfg = match serde_json::from_str::<Json>(payload) {
            Ok(Json::Object(m)) => m,
            _ => {
                self.warn_once(
                    format!("json:{topic}"),
                    format!("ignored {topic}: the config is not a JSON object"),
                    ctx,
                );
                return;
            }
        };
        abbrev::expand(&mut cfg);
        let base = cfg.remove("~").and_then(|b| b.as_str().map(str::to_string));
        if let Some(b) = &base {
            abbrev::apply_base(&mut cfg, b);
        }

        let mut found: Vec<(String, String, serde_json::Map<String, Json>)> = Vec::new();
        if component == "device" {
            let Some(Json::Object(cmps)) = cfg.remove("components") else {
                return;
            };
            for (cid, c) in cmps {
                let Json::Object(mut c) = c else { continue };
                if let Some(b) = &base {
                    abbrev::apply_base(&mut c, b);
                }
                let Some(platform) = c.get("platform").and_then(Json::as_str).map(str::to_string)
                else {
                    continue;
                };
                // Shared options first, the component's own win.
                let mut merged = cfg.clone();
                merged.extend(c);
                // A component with nothing but its platform is being removed.
                let only_platform = merged
                    .keys()
                    .all(|k| matches!(k.as_str(), "platform" | "device" | "origin" | "unique_id"))
                    || merged.len() == 1;
                if only_platform {
                    continue;
                }
                let id = format!("{object_id}_{cid}");
                found.push((platform, id, merged));
            }
        } else {
            found.push((component.to_string(), node_object.clone(), cfg));
        }

        let mut keys = Vec::new();
        for (platform, fallback, c) in found {
            if !PLATFORMS.contains(&platform.as_str()) {
                *self.unsupported.entry(platform.clone()).or_default() += 1;
                let n = self.unsupported[&platform];
                if n == 1 {
                    ctx.info(format!(
                        "{platform} entities are not supported yet; skipping them (first: {topic})"
                    ));
                }
                continue;
            }
            if c.get("enabled_by_default") == Some(&Json::Bool(false)) {
                continue;
            }
            let uid = c
                .get("unique_id")
                .and_then(|u| match u {
                    Json::String(s) => Some(s.clone()),
                    Json::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .unwrap_or(fallback);
            let key = format!("{platform}.{uid}");
            let raw = serde_json::to_string(&c).unwrap_or_default();
            keys.push(key.clone());
            if self.raw.get(&key) == Some(&raw) {
                continue;
            }
            match Entity::parse(&platform, key.clone(), topic.to_string(), &c, object_id) {
                Ok(e) => {
                    self.raw.insert(key.clone(), raw);
                    self.install(e, ctx);
                }
                Err(why) => self.warn_once(
                    format!("parse:{key}"),
                    format!("ignored {topic}: {why}"),
                    ctx,
                ),
            }
        }
        self.remove_source(topic, &keys, ctx);
        self.sources.insert(topic.to_string(), keys);
    }

    /// Remove the entities `topic` made that are not in `keep`.
    fn remove_source(&mut self, topic: &str, keep: &[String], ctx: &mut Ctx) {
        let Some(old) = self.sources.get(topic).cloned() else {
            return;
        };
        let gone: Vec<String> = old.into_iter().filter(|k| !keep.contains(k)).collect();
        for key in gone {
            self.uninstall(&key, true, ctx);
        }
        if keep.is_empty() {
            self.sources.remove(topic);
        }
    }

    fn install(&mut self, mut e: Entity, ctx: &mut Ctx) {
        let key = e.key.clone();
        if let Some(old) = self.entities.get(&key) {
            if old.desc.kind != e.desc.kind {
                // A different kind of entity under the same id: replace it.
                self.uninstall(&key, true, ctx);
            } else {
                // Same entity re-announced with other settings: keep its state.
                e.last = old.last.clone();
                self.uninstall(&key, false, ctx);
            }
        }
        let topics = e.topics();
        ctx.debug(format!("discovered {key} ({})", e.desc.name));
        ctx.add_entity(e.desc.clone());
        for (t, role) in topics {
            self.routes
                .entry(t.clone())
                .or_default()
                .push((key.clone(), role));
            self.want(&t);
        }
        self.entities.insert(key.clone(), e);
        self.show(&key, ctx);
    }

    /// Stop routing to an entity; with `remove`, delete it from enbygg too.
    fn uninstall(&mut self, key: &str, remove: bool, ctx: &mut Ctx) {
        let Some(e) = self.entities.remove(key) else {
            return;
        };
        let topics: Vec<String> = e.topics().into_iter().map(|(t, _)| t).collect();
        for t in &topics {
            if let Some(list) = self.routes.get_mut(t) {
                list.retain(|(k, _)| k != key);
                if list.is_empty() {
                    self.routes.remove(t);
                }
            }
        }
        self.unsubscribe_unused(topics, ctx);
        if let Some(id) = self.timer_of.remove(key) {
            self.timers.remove(&id);
            ctx.cancel_timer(id);
        }
        if remove {
            self.raw.remove(key);
            ctx.remove_entity(key);
            ctx.info(format!("{key} was removed by its device"));
        }
    }
}

fn unknown(kind: &Kind) -> EntityState {
    match kind {
        Kind::Light { .. } => EntityState::Light {
            on: None,
            brightness: None,
            color_temp_kelvin: None,
        },
        Kind::Switch | Kind::BinarySensor { .. } => EntityState::On { on: None },
        Kind::Sensor { .. } => EntityState::Number { value: None },
    }
}

enbygg_plugin::export!(Mqtt);

#[cfg(test)]
mod tests;
