//! Zigbee devices for enbygg, through Zigbee2MQTT.
//!
//! Zigbee2MQTT publishes a typed list of every paired device and what it can do on
//! `<base>/bridge/devices`, each device's state as JSON on `<base>/<friendly name>`, and takes
//! commands on `<base>/<friendly name>/set`. This plugin reads that list directly: no Home
//! Assistant discovery, no templates, nothing to configure per device.
//!
//! - **Lights** (on/off, brightness, colour temperature), **switches and plugs**, **sensors**
//!   (temperature, humidity, power, energy, battery, …), **binary sensors** (motion, contact,
//!   water leak, smoke, …) and the **button presses** of remotes. Covers, locks, climate and fans
//!   are listed in the log until enbygg supports them.
//! - A friendly name like `Kök/Taklampa` puts the device "Taklampa" in the room Kök.
//! - Devices that Zigbee2MQTT reports offline, or all of them when the bridge is down, are
//!   unavailable. Renaming or removing a device in Zigbee2MQTT follows through.
//!
//! Like every enbygg plugin it never touches the network itself, so the same code runs built
//! in or as a sandboxed WebAssembly plugin.

pub mod devices;

use std::collections::{BTreeMap, BTreeSet, HashMap};

use enbygg_mqtt::{Connect, ConnectCode, Decoder, Packet, Publish, QoS};
use enbygg_plugin::entity::EntityState;
use enbygg_plugin::{Ctx, Event, Json, Manifest, Plugin, config_str};

use crate::devices::{Device, Skipped};

const PING: u32 = 1;
const RECONNECT: u32 = 2;
const KEEP_ALIVE_S: u16 = 60;
const PING_EVERY_MS: u64 = 30_000;
const BACKOFF_MIN_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 60_000;
const MAX_PACKET: usize = 4 << 20;
/// State messages kept for devices not in the device list yet (retained messages can arrive in
/// any order).
const EARLY_STATES: usize = 512;

#[derive(Debug, Clone, Default)]
struct Settings {
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
    client_id: String,
    base: String,
}

#[derive(Default)]
pub struct Zigbee2Mqtt {
    s: Settings,
    conn: u32,
    decoder: Option<Decoder>,
    connected: bool,
    ping_pending: bool,
    backoff_ms: u64,
    packet_id: u16,
    /// `bridge/state`; `None` until it is seen (older bridges don't publish it).
    bridge_online: Option<bool>,
    /// IEEE address → device.
    devices: BTreeMap<String, Device>,
    /// Friendly name → IEEE address.
    by_topic: HashMap<String, String>,
    /// Per device: Zigbee2MQTT's availability, if it reports one.
    online: HashMap<String, bool>,
    /// Entity key → last state.
    last: HashMap<String, EntityState>,
    /// State messages for friendly names not in the device list yet.
    early: HashMap<String, serde_json::Map<String, Json>>,
    /// The last device list, to skip unchanged repeats.
    devices_raw: String,
    warned: BTreeSet<String>,
}

impl Plugin for Zigbee2Mqtt {
    fn manifest() -> Manifest {
        Manifest::new("zigbee2mqtt", "Zigbee2MQTT", env!("CARGO_PKG_VERSION"))
            .description(
                "Zigbee lights, plugs, sensors and remotes through Zigbee2MQTT, read from its \
                 own device list",
            )
            .network("{host=127.0.0.1}:{port=1883}")
            .domains(&["light", "switch", "sensor", "binary_sensor"])
            .config(
                "host",
                false,
                "The MQTT broker Zigbee2MQTT uses (default: this machine, 127.0.0.1)",
            )
            .config("port", false, "The broker's port (default 1883)")
            .config("username", false, "Login for the broker, if it needs one")
            .config("password", false, "Password for the broker")
            .config(
                "base_topic",
                false,
                "Zigbee2MQTT's base topic (default zigbee2mqtt)",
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
            Event::Command { entity, command } => self.command(&entity, &command, ctx),
            _ => {}
        }
    }
}

impl Zigbee2Mqtt {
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
        let base = config_str(config, "base_topic")
            .map(|b| b.trim_end_matches('/').to_string())
            .unwrap_or_else(|| "zigbee2mqtt".into());
        self.s = Settings {
            host: config_str(config, "host").unwrap_or_else(|| "127.0.0.1".into()),
            port,
            username: config_str(config, "username"),
            password: config_str(config, "password"),
            client_id,
            base,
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
                let packet_id = self.next_id();
                ctx.send(
                    self.conn,
                    Packet::Subscribe {
                        packet_id,
                        filters: vec![(format!("{}/#", self.s.base), QoS::AtMostOnce)],
                    }
                    .to_bytes(),
                );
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
                ctx.error(format!(
                    "the broker refused the subscription to {}/# (check its access rules)",
                    self.s.base
                ));
            }
            _ => {}
        }
    }

    fn publish(&mut self, topic: &str, payload: &Json, ctx: &mut Ctx) {
        let p = Publish::new(topic, payload.to_string().into_bytes());
        ctx.send(self.conn, Packet::Publish(p).to_bytes());
    }

    fn warn_once(&mut self, key: String, msg: String, ctx: &mut Ctx) {
        if self.warned.insert(key) {
            ctx.warn(msg);
        }
    }

    // Messages ---------------------------------------------------------------------------------

    fn on_message(&mut self, topic: &str, payload: &[u8], ctx: &mut Ctx) {
        let Some(rest) = topic
            .strip_prefix(self.s.base.as_str())
            .and_then(|r| r.strip_prefix('/'))
        else {
            return;
        };
        let text = String::from_utf8_lossy(payload);
        match rest {
            "bridge/state" => {
                let online = is_online(&text);
                if self.bridge_online != Some(online) {
                    self.bridge_online = Some(online);
                    if !online {
                        ctx.warn("Zigbee2MQTT is offline: its devices are unavailable");
                    }
                    self.show_all(ctx);
                }
            }
            "bridge/devices" => self.on_devices(&text, ctx),
            r if r.starts_with("bridge/") => {}
            r => {
                if let Some(name) = r.strip_suffix("/availability") {
                    let online = is_online(&text);
                    if let Some(ieee) = self.by_topic.get(name).cloned()
                        && self.online.insert(ieee.clone(), online) != Some(online)
                    {
                        self.show_device(&ieee, ctx);
                    }
                    return;
                }
                // Our own commands, and other clients' requests.
                if r.ends_with("/set") || r.ends_with("/get") || r.contains("/set/") {
                    return;
                }
                let Ok(Json::Object(m)) = serde_json::from_str::<Json>(&text) else {
                    return;
                };
                match self.by_topic.get(r).cloned() {
                    Some(ieee) => self.on_state(&ieee, &m, ctx),
                    None if self.early.len() < EARLY_STATES || self.early.contains_key(r) => {
                        self.early.insert(r.to_string(), m);
                    }
                    None => {}
                }
            }
        }
    }

    fn on_state(&mut self, ieee: &str, m: &serde_json::Map<String, Json>, ctx: &mut Ctx) {
        let Some(dev) = self.devices.get(ieee) else {
            return;
        };
        let mut changed = Vec::new();
        for e in &dev.entities {
            if let Some(s) = e.read(m, self.last.get(&e.key))
                && self.last.get(&e.key) != Some(&s)
            {
                changed.push((e.key.clone(), s));
            }
        }
        for (key, s) in changed {
            self.last.insert(key.clone(), s);
            self.show(ieee, &key, ctx);
        }
    }

    fn on_devices(&mut self, text: &str, ctx: &mut Ctx) {
        if text == self.devices_raw {
            return;
        }
        let Ok(list) = serde_json::from_str::<Json>(text) else {
            self.warn_once(
                "devices-json".into(),
                "ignored Zigbee2MQTT's device list: it is not JSON".into(),
                ctx,
            );
            return;
        };
        self.devices_raw = text.to_string();
        let mut skipped = Skipped::default();
        let new: BTreeMap<String, Device> = devices::parse(&list, &mut skipped)
            .into_iter()
            .map(|d| (d.ieee.clone(), d))
            .collect();

        // Entities that are gone: removed devices, or values a re-paired device lost.
        let keep: BTreeSet<&str> = new
            .values()
            .flat_map(|d| d.entities.iter().map(|e| e.key.as_str()))
            .collect();
        let gone: Vec<String> = self
            .devices
            .values()
            .flat_map(|d| d.entities.iter().map(|e| e.key.clone()))
            .filter(|k| !keep.contains(k.as_str()))
            .collect();
        for key in gone {
            self.last.remove(&key);
            ctx.remove_entity(&key);
        }
        for ieee in self.devices.keys() {
            if !new.contains_key(ieee) {
                self.online.remove(ieee);
            }
        }

        // New and changed entities.
        let mut requests = Vec::new();
        for (ieee, d) in &new {
            let old = self.devices.get(ieee);
            for e in &d.entities {
                let same = old
                    .and_then(|o| o.entities.iter().find(|x| x.key == e.key))
                    .is_some_and(|x| x.desc == e.desc);
                if !same {
                    ctx.add_entity(e.desc.clone());
                }
            }
            let renamed = old.is_some_and(|o| o.topic != d.topic);
            if (old.is_none() || renamed) && !d.gettable.is_empty() {
                requests.push(d.clone());
            }
        }
        self.by_topic = new
            .values()
            .map(|d| (d.topic.clone(), d.ieee.clone()))
            .collect();
        let entities: usize = new.values().map(|d| d.entities.len()).sum();
        let first = self.devices.is_empty();
        self.devices = new;
        if first {
            ctx.info(format!(
                "found {} Zigbee devices with {entities} entities",
                self.devices.len()
            ));
        }
        for (kind, names) in &skipped.kinds {
            self.warn_once(
                format!("kind:{kind}:{}", names.join(",")),
                format!(
                    "{kind} devices are not supported yet; skipping {}",
                    names.join(", ")
                ),
                ctx,
            );
        }
        if !skipped.not_ready.is_empty() {
            self.warn_once(
                format!("not-ready:{}", skipped.not_ready.join(",")),
                format!(
                    "Zigbee2MQTT has no description of {} yet (still pairing, or not supported)",
                    skipped.not_ready.join(", ")
                ),
                ctx,
            );
        }

        // State that arrived before the list; then ask lights and plugs for theirs.
        let early: Vec<(String, serde_json::Map<String, Json>)> = self.early.drain().collect();
        for (name, m) in early {
            if let Some(ieee) = self.by_topic.get(&name).cloned() {
                self.on_state(&ieee, &m, ctx);
            }
        }
        self.show_all(ctx);
        if self.connected {
            for d in requests {
                let ask: serde_json::Map<String, Json> = d
                    .gettable
                    .iter()
                    .map(|p| (p.clone(), Json::String(String::new())))
                    .collect();
                let topic = format!("{}/{}/get", self.s.base, d.topic);
                self.publish(&topic, &Json::Object(ask), ctx);
            }
        }
    }

    fn command(&mut self, key: &str, command: &enbygg_plugin::entity::Command, ctx: &mut Ctx) {
        let Some((dev, e)) = self
            .devices
            .values()
            .find_map(|d| d.entities.iter().find(|e| e.key == key).map(|e| (d, e)))
        else {
            return;
        };
        if !self.connected {
            ctx.warn(format!(
                "not connected to the broker; {} was not commanded",
                e.desc.name
            ));
            return;
        }
        match e.command(command) {
            Ok(payload) => {
                let topic = format!("{}/{}/set", self.s.base, dev.topic);
                self.publish(&topic, &payload, ctx);
            }
            Err(why) => ctx.warn(format!("{}: {why}", e.desc.name)),
        }
    }

    // Showing state ----------------------------------------------------------------------------

    fn available(&self, ieee: &str) -> bool {
        self.connected && self.bridge_online != Some(false) && self.online.get(ieee) != Some(&false)
    }

    fn show(&self, ieee: &str, key: &str, ctx: &mut Ctx) {
        let Some(e) = self
            .devices
            .get(ieee)
            .and_then(|d| d.entities.iter().find(|e| e.key == key))
        else {
            return;
        };
        if !self.available(ieee) {
            ctx.unavailable(key);
            return;
        }
        let state = self.last.get(key).cloned().unwrap_or_else(|| e.unknown());
        ctx.update(key, state);
    }

    fn show_device(&self, ieee: &str, ctx: &mut Ctx) {
        if let Some(d) = self.devices.get(ieee) {
            for e in &d.entities {
                self.show(ieee, &e.key, ctx);
            }
        }
    }

    fn show_all(&self, ctx: &mut Ctx) {
        for ieee in self.devices.keys() {
            self.show_device(ieee, ctx);
        }
    }
}

/// `{"state":"online"}`, or the older plain `online`.
fn is_online(text: &str) -> bool {
    let t = text.trim();
    let state = match serde_json::from_str::<Json>(t) {
        Ok(Json::Object(m)) => m
            .get("state")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => t.trim_matches('"').to_string(),
    };
    state.eq_ignore_ascii_case("online")
}

enbygg_plugin::export!(Zigbee2Mqtt);

#[cfg(test)]
mod tests;
