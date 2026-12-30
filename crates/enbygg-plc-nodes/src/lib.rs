//! enbygg's side of its PLC nodes (docs/design.md, "PLC programs on ESP32 nodes").
//!
//! Connects to an MQTT broker, and for every node that says hello:
//! - makes it a device with entities: its state (running, stopped, faulted, offline), a switch
//!   that runs or stops its program, and a problem sensor;
//! - deploys programs to it (`plc_nodes.deploy`), signed with its key, and waits for its answer;
//! - sends it the states of the entities its program reads, and carries out the calls it makes,
//!   but only for entities that program declared;
//! - serves its live values to the PLC page (`plc_nodes.monitor`).
//!
//! Each node's key is derived from one master key, kept in `.storage/enbygg.plc_nodes`;
//! `enbygg plc-key <node>` prints the key to flash into a node.

pub mod client;
pub mod drive;
mod find;
pub mod firmware;
pub mod modbus;
mod scan;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use enbygg_core::bus::{EVENT_STATE_CHANGED, EventData};
use enbygg_core::domains::switch::{self, Switch, SwitchHandle};
use enbygg_core::entity::{EntityHandle, EntityInfo};
use enbygg_core::service::{SupportsResponse, handler};
use enbygg_core::{Context, DeviceInfo, Hass, ServiceError, async_trait};
use enbygg_mqtt::Publish;
use enbygg_plc_node::protocol::{self, from_hex, node_key, open, seal, sha256_hex, to_hex};
use parking_lot::Mutex;
use serde_json::{Map, Value as Json, json};
use tokio::sync::{mpsc, oneshot};

pub use client::BrokerConfig;

const PLATFORM: &str = "plc_nodes";
/// Fired when a node answers a program: `{node, name, program, ok, error}`.
pub const EVENT_PROGRAM: &str = "plc_node_program";
/// How long a deploy waits for the node's answer.
const ACK_TIMEOUT: Duration = Duration::from_secs(15);
/// Watches last a minute on the node; renew a little before.
const WATCH_RENEW: Duration = Duration::from_secs(45);

pub struct PlcNodesConfig {
    pub broker: BrokerConfig,
    /// `.storage/enbygg.plc_nodes`: the master key.
    pub storage: PathBuf,
    /// Modbus devices on the nodes' RS-485 buses (`[[plc_nodes.modbus]]`).
    pub modbus: Vec<modbus::ModbusDevice>,
    /// Where firmware images for `plc_nodes.update_firmware` are: `firmware/` next to
    /// `enbygg.toml`.
    pub firmware_dir: PathBuf,
    /// The port they are served on to the nodes ([`firmware::DEFAULT_PORT`]); 0 turns that off.
    pub firmware_port: u16,
}

/// The master key, created on first use.
pub fn master_key(storage: &Path) -> Result<Vec<u8>, String> {
    if let Ok(text) = std::fs::read_to_string(storage) {
        let v: Json =
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", storage.display()))?;
        return v["data"]["key"]
            .as_str()
            .and_then(from_hex)
            .filter(|k| k.len() == 32)
            .ok_or_else(|| format!("{} has no valid key", storage.display()));
    }
    let key = from_hex(&enbygg_core::ids::random_hex(32)).ok_or("cannot make a key")?;
    let body = json!({"version": 1, "key": "enbygg.plc_nodes", "data": {"key": to_hex(&key)}});
    if let Some(dir) = storage.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    write_private(storage, body.to_string().as_bytes()).map_err(|e| e.to_string())?;
    Ok(key)
}

/// The key for node `node`, as hex: what `enbygg plc-key` prints.
pub fn node_key_hex(storage: &Path, node: &str) -> Result<String, String> {
    Ok(to_hex(&node_key(&master_key(storage)?, node)))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

/// A node as enbygg knows it.
#[derive(Default)]
struct NodeState {
    hello: Json,
    status: Json,
    online: bool,
    /// The program it was last sent, compiled here: what it reads and may command.
    reads: BTreeSet<String>,
    writes: BTreeSet<String>,
    program: Option<(String, String)>,
    last_call: u64,
    monitor: Option<Json>,
    watched: Option<Instant>,
    pending: Option<(String, oneshot::Sender<Result<Json, String>>)>,
    /// How the last program sent to it went: sending, deployed or failed.
    deploy: Json,
    entities: Option<NodeEntities>,
    /// The hash of the `bus` message last sent to it.
    bus_sent: Option<String>,
}

/// A program for a node that has not said hello yet, sent when it does.
struct Wanted {
    name: String,
    source: String,
}

struct NodeEntities {
    state: EntityHandle,
    problem: EntityHandle,
    run: SwitchHandle,
}

struct Inner {
    hass: Hass,
    master: Vec<u8>,
    nodes: BTreeMap<String, NodeState>,
    connected: bool,
    counter: u64,
    out: mpsc::UnboundedSender<Publish>,
    /// Entity → the state last sent to nodes, so unchanged states are not sent again.
    forwarded: BTreeMap<String, String>,
    /// Node (id or name, lowercase) → the program it should run.
    wanted: BTreeMap<String, Wanted>,
    /// Modbus devices on the nodes' buses.
    buses: Vec<modbus::BusDevice>,
    /// Register scans in progress, and the last result of each.
    scans: scan::Scans,
    /// Firmware images offered to nodes.
    images: firmware::Images,
}

type Shared = Arc<Mutex<Inner>>;

/// The running PLC node service, for changing its config live.
#[derive(Clone)]
pub struct PlcNodes {
    inner: Shared,
}

impl PlcNodes {
    /// A new `[[plc_nodes.modbus]]` list: only the devices that changed are touched, and the
    /// nodes they are on get their new device list.
    pub fn reconfigure_modbus(&self, list: Vec<modbus::ModbusDevice>) {
        // Built under the lock, so a node's hello, values or a command in the meantime never
        // finds an empty list. Making entities takes no lock of ours (values do it already,
        // when a model becomes known), and events go out through channels.
        let mut g = self.inner.lock();
        let hass = g.hass.clone();
        let old = std::mem::take(&mut g.buses);
        g.buses = modbus::reconfigure(&hass, &Arc::downgrade(&self.inner), old, list);
        let online: Vec<String> = g
            .nodes
            .iter()
            .filter(|(_, n)| n.online)
            .map(|(id, _)| id.clone())
            .collect();
        for id in online {
            g.send_bus(&id);
        }
    }
}

/// Start talking to PLC nodes. Returns an error if the master key cannot be read or created.
pub fn start(hass: &Hass, config: PlcNodesConfig) -> Result<PlcNodes, String> {
    let master = master_key(&config.storage)?;
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let (in_tx, mut in_rx) = mpsc::unbounded_channel();
    let inner: Shared = Arc::new(Mutex::new(Inner {
        hass: hass.clone(),
        master,
        nodes: BTreeMap::new(),
        connected: false,
        counter: 0,
        out: out_tx,
        forwarded: BTreeMap::new(),
        wanted: BTreeMap::new(),
        buses: Vec::new(),
        scans: scan::Scans::default(),
        images: firmware::Images::default(),
    }));
    let buses = modbus::add_entities(hass, &Arc::downgrade(&inner), config.modbus);
    inner.lock().buses = buses;
    let filters = [
        "hello", "status", "ack", "monitor", "call", "program", "values", "bus_read",
    ]
    .iter()
    .map(|leaf| format!("{}/+/{leaf}", protocol::PREFIX))
    .collect();
    tokio::spawn(client::run(config.broker, filters, in_tx, out_rx));
    register_services(hass, &inner);
    // Nodes are told the entity id of each register they poll; a renamed one is sent again.
    let weak = Arc::downgrade(&inner);
    hass.on_entity_renamed(move |old, new| {
        let Some(shared) = weak.upgrade() else {
            return;
        };
        let mut g = shared.lock();
        if modbus::renamed(&mut g.buses, old, new.as_str()) {
            let ids: Vec<String> = g.nodes.keys().cloned().collect();
            for id in ids {
                g.send_bus(&id);
            }
        }
    });
    scan::register(hass, &inner);
    find::register(hass, &inner);
    firmware::register_settings(hass, &inner);
    if config.firmware_port != 0 {
        firmware::register(hass, &inner, config.firmware_dir, config.firmware_port);
        tokio::spawn(firmware::serve(inner.clone(), config.firmware_port));
    }

    let mut bus = hass.bus().subscribe_lossless();
    let shared = inner.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                msg = in_rx.recv() => {
                    let Some(msg) = msg else { return };
                    on_incoming(&shared, msg);
                }
                ev = bus.recv() => {
                    let Some(ev) = ev else { return };
                    if &*ev.event_type == EVENT_STATE_CHANGED
                        && let EventData::StateChanged { entity_id, new_state, .. } = &ev.data
                    {
                        let mut g = shared.lock();
                        if g.nodes.values().any(|n| n.reads.contains(entity_id.as_str())) {
                            g.forward(entity_id.as_str(), new_state.as_deref());
                        }
                    }
                }
            }
        }
    });
    Ok(PlcNodes { inner })
}

fn on_incoming(shared: &Shared, msg: client::Incoming) {
    let mut g = shared.lock();
    match msg {
        client::Incoming::Connected => {
            g.connected = true;
            g.forwarded.clear();
            let known: Vec<String> = g.nodes.keys().cloned().collect();
            for id in known {
                g.send_wanted(&id);
            }
            let reads: BTreeSet<String> = g.nodes.values().flat_map(|n| n.reads.clone()).collect();
            for e in reads {
                let state = g.hass.states().get(&e);
                g.forward(&e, state.as_deref());
            }
        }
        client::Incoming::Disconnected => g.connected = false,
        client::Incoming::Message(p) => {
            let mut parts = p.topic.split('/');
            let (Some(_), Some(_), Some(id), Some(leaf)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                return;
            };
            let (id, leaf) = (id.to_string(), leaf.to_string());
            g.message(shared, &id, &leaf, &p.payload);
        }
    }
}

impl Inner {
    fn key(&self, id: &str) -> [u8; 32] {
        node_key(&self.master, id)
    }

    /// A counter that grows across restarts: microseconds since 1970, or one more than last.
    fn next_counter(&mut self) -> u64 {
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or_default();
        self.counter = now.max(self.counter + 1);
        self.counter
    }

    fn publish(&self, topic: String, payload: Vec<u8>, retain: bool) {
        let _ = self.out.send(Publish::new(&topic, payload).retain(retain));
    }

    fn forward(&mut self, entity: &str, state: Option<&enbygg_core::State>) {
        let body = match state {
            Some(s) => json!({"state": s.state, "attributes": &*s.attributes}),
            None => json!({"state": "unavailable"}),
        };
        let text = body.to_string();
        if self.forwarded.get(entity) == Some(&text) {
            return;
        }
        self.forwarded.insert(entity.to_string(), text.clone());
        self.publish(protocol::state_topic(entity), text.into_bytes(), true);
    }

    fn message(&mut self, shared: &Shared, id: &str, leaf: &str, payload: &[u8]) {
        match leaf {
            "hello" => {
                let Ok(hello) = serde_json::from_slice::<Json>(payload) else {
                    return;
                };
                let node = self.nodes.entry(id.to_string()).or_default();
                let first = node.hello.is_null();
                node.hello = hello;
                if first {
                    tracing::info!(
                        "plc nodes: found {} ({id}, {})",
                        node.hello["name"].as_str().unwrap_or(id),
                        node.hello["board"].as_str().unwrap_or("unknown board")
                    );
                }
                self.ensure_entities(shared, id);
                self.update_entities(id);
                if first {
                    self.send_wanted(id);
                }
            }
            "status" => {
                let Ok(status) = serde_json::from_slice::<Json>(payload) else {
                    return;
                };
                let node = self.nodes.entry(id.to_string()).or_default();
                node.online = status["state"] != "offline";
                if node.online && node.status["state"] != status["state"] {
                    tracing::info!(
                        "plc nodes: {id} is {}",
                        status["state"].as_str().unwrap_or("?")
                    );
                }
                node.status = status;
                self.update_entities(id);
                self.send_bus(id);
            }
            "bus_read" => {
                if let Ok(answer) = serde_json::from_slice::<Json>(payload) {
                    self.scans.answer(id, answer);
                }
            }
            "values" => {
                let (Some(node), Ok(v)) =
                    (self.nodes.get(id), serde_json::from_slice::<Json>(payload))
                else {
                    return;
                };
                let hello = node.hello.clone();
                if modbus::apply_values(&self.hass, &mut self.buses, id, &hello, &v) {
                    self.send_bus(id);
                }
            }
            "ack" => {
                let Ok(ack) = serde_json::from_slice::<Json>(payload) else {
                    return;
                };
                let Some(node) = self.nodes.get_mut(id) else {
                    return;
                };
                let at = now_ms();
                let mut event = Map::new();
                event.insert("node".into(), json!(id));
                event.insert("name".into(), node.hello["name"].clone());
                event.insert(
                    "program".into(),
                    json!(node.program.as_ref().map(|p| p.0.clone())),
                );
                event.insert("ok".into(), json!(ack["ok"] == true));
                event.insert("error".into(), ack["error"].clone());
                self.hass
                    .bus()
                    .fire_json(EVENT_PROGRAM, Json::Object(event), Context::default());
                let Some(node) = self.nodes.get_mut(id) else {
                    return;
                };
                node.deploy = if ack["ok"] == true {
                    json!({"state": "deployed", "hash": ack["hash"], "at": at})
                } else {
                    let why = ack["error"].as_str().unwrap_or("no reason given");
                    tracing::warn!("plc nodes: {id} refused its program: {why}");
                    json!({"state": "failed", "error": format!("the node refused it: {why}"), "at": at})
                };
                let Some((hash, _)) = &node.pending else {
                    return;
                };
                if ack["hash"].as_str().is_some_and(|h| h != hash) {
                    return;
                }
                if let Some((hash, reply)) = node.pending.take() {
                    let _ = reply.send(if ack["ok"] == true {
                        Ok(json!({"hash": hash}))
                    } else {
                        Err(format!(
                            "the node refused it: {}",
                            ack["error"].as_str().unwrap_or("no reason given")
                        ))
                    });
                }
            }
            "monitor" => {
                if let (Some(node), Ok(m)) = (
                    self.nodes.get_mut(id),
                    serde_json::from_slice::<Json>(payload),
                ) {
                    node.monitor = Some(m);
                }
            }
            // Our own retained program, back after a restart of enbygg: learn what it reads and
            // writes again, so forwarding and calls keep working.
            "program" => {
                if payload.is_empty() || self.nodes.get(id).is_some_and(|n| n.program.is_some()) {
                    return;
                }
                let key = self.key(id);
                if let Ok((_, msg)) = open(Some(&key), 0, payload) {
                    let (name, source) = (
                        msg["name"].as_str().unwrap_or_default(),
                        msg["source"].as_str().unwrap_or_default(),
                    );
                    if let Ok(unit) =
                        enbygg_rules::compile_st(source, &enbygg_rules::Options::default())
                    {
                        self.learn(id, name, source, &unit);
                    }
                }
            }
            "call" => self.call(id, payload),
            _ => {}
        }
    }

    /// Send a node the Modbus devices on its bus, if it does not have them yet.
    fn send_bus(&mut self, id: &str) {
        let Some(node) = self.nodes.get(id) else {
            return;
        };
        if !node.online {
            return;
        }
        let devices: Vec<&modbus::BusDevice> = self
            .buses
            .iter()
            .filter(|d| modbus::on_node(d, id, &node.hello))
            .collect();
        // A node whose devices were all taken out of the config gets an empty list, so it stops
        // polling them; one that never had any is left alone.
        let had = node.status["bus"]["hash"].is_string()
            || node.bus_sent.as_deref().is_some_and(|h| !h.is_empty());
        if devices.is_empty() && !had {
            return;
        }
        let name = node.hello["name"].as_str().unwrap_or(id).to_string();
        if node.hello["bus"].is_null() {
            if node.bus_sent.as_deref() != Some("") {
                tracing::warn!(
                    "plc nodes: {name} has no RS-485 port, so it cannot poll {}",
                    devices
                        .iter()
                        .map(|d| d.cfg.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                if let Some(n) = self.nodes.get_mut(id) {
                    n.bus_sent = Some(String::new());
                }
            }
            return;
        }
        let msg = modbus::bus_message(&devices);
        let hash = msg["hash"].as_str().unwrap_or_default().to_string();
        if node.status["bus"]["hash"].as_str() == Some(hash.as_str())
            || node.bus_sent.as_deref() == Some(hash.as_str())
        {
            return;
        }
        if devices.is_empty() {
            tracing::info!("plc nodes: telling {name} it has no RS-485 devices any more");
        } else {
            tracing::info!(
                "plc nodes: sending {name} its RS-485 devices: {}",
                devices
                    .iter()
                    .map(|d| d.cfg.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        let key = self.key(id);
        let counter = self.next_counter();
        self.publish(
            protocol::topic(id, "bus"),
            seal(Some(&key), counter, &msg),
            true,
        );
        if let Some(n) = self.nodes.get_mut(id) {
            n.bus_sent = Some(hash);
        }
    }

    /// Send the program waiting for this node, if there is one.
    fn send_wanted(&mut self, id: &str) {
        let name = self
            .nodes
            .get(id)
            .and_then(|n| n.hello["name"].as_str())
            .unwrap_or(id)
            .to_lowercase();
        let Some(w) = self
            .wanted
            .get(&id.to_lowercase())
            .or_else(|| self.wanted.get(&name))
        else {
            return;
        };
        let (pname, source) = (w.name.clone(), w.source.clone());
        if let Ok(unit) = enbygg_rules::compile_st(&source, &enbygg_rules::Options::default()) {
            tracing::info!("plc nodes: sending {pname} to {id}");
            self.send_program(id, &pname, &source, &unit);
        }
    }

    /// Publish a program to a node, signed and retained. Returns its hash.
    fn send_program(
        &mut self,
        id: &str,
        name: &str,
        source: &str,
        unit: &enbygg_rules::code::CompiledUnit,
    ) -> String {
        let hash = sha256_hex(source.as_bytes());
        let key = self.key(id);
        let counter = self.next_counter();
        let msg = json!({"name": name, "source": source, "hash": hash});
        self.publish(
            protocol::topic(id, "program"),
            seal(Some(&key), counter, &msg),
            true,
        );
        self.learn(id, name, source, unit);
        if let Some(n) = self.nodes.get_mut(id) {
            n.deploy = json!({"state": "sending", "hash": hash, "at": now_ms()});
        }
        hash
    }

    fn learn(
        &mut self,
        id: &str,
        name: &str,
        source: &str,
        unit: &enbygg_rules::code::CompiledUnit,
    ) {
        let (inputs, outputs) = unit.entities();
        let node = self.nodes.entry(id.to_string()).or_default();
        node.reads = inputs
            .into_iter()
            .filter(|e| !e.starts_with("io."))
            .collect();
        node.writes = outputs
            .into_iter()
            .filter(|e| !e.starts_with("io."))
            .collect();
        node.program = Some((name.to_string(), sha256_hex(source.as_bytes())));
        let reads: Vec<String> = node.reads.iter().cloned().collect();
        for e in reads {
            let state = self.hass.states().get(&e);
            self.forward(&e, state.as_deref());
        }
    }

    /// A service call from a node: checked, then carried out.
    fn call(&mut self, id: &str, payload: &[u8]) {
        let key = self.key(id);
        let Some(node) = self.nodes.get_mut(id) else {
            return;
        };
        let call = match open(Some(&key), node.last_call, payload) {
            Ok((counter, call)) => {
                node.last_call = counter;
                call
            }
            Err(e) => {
                tracing::warn!("plc nodes: refused a call from {id}: {e}");
                return;
            }
        };
        let entity = call["entity_id"].as_str().unwrap_or_default().to_string();
        if !node.writes.contains(&entity) {
            tracing::warn!(
                "plc nodes: {id} asked to control {entity}, which its program does not declare"
            );
            return;
        }
        let (Some(domain), Some(service)) = (call["domain"].as_str(), call["service"].as_str())
        else {
            return;
        };
        let (domain, service) = (domain.to_string(), service.to_string());
        let mut data: Map<String, Json> = call["data"].as_object().cloned().unwrap_or_default();
        data.insert("entity_id".into(), json!(entity));
        let hass = self.hass.clone();
        let name = node.hello["name"].as_str().unwrap_or(id).to_string();
        tokio::spawn(async move {
            if let Err(e) = hass
                .call_service(&domain, &service, data, Context::default(), false)
                .await
            {
                tracing::warn!("plc nodes: {name}: {domain}.{service} for {entity} failed: {e}");
            }
        });
    }

    fn ensure_entities(&mut self, shared: &Shared, id: &str) {
        let Some(node) = self.nodes.get(id) else {
            return;
        };
        if node.entities.is_some() {
            return;
        }
        let name = node.hello["name"].as_str().unwrap_or(id).to_string();
        let device = DeviceInfo::new(PLATFORM, id)
            .name(&name)
            .manufacturer("enbygg")
            .model(&format!(
                "PLC node ({})",
                node.hello["board"].as_str().unwrap_or("ESP32")
            ))
            .sw_version(node.hello["firmware"].as_str().unwrap_or(""));
        let info = |key: &str, label: &str| {
            EntityInfo::new(PLATFORM, &format!("{id}:{key}"))
                .name(&format!("{name} {label}"))
                .device(device.clone())
        };
        let state = EntityHandle::register(&self.hass, "sensor", info("state", "PLC"));
        let problem = EntityHandle::register(
            &self.hass,
            "binary_sensor",
            info("problem", "problem").device_class("problem"),
        );
        let target = Arc::new(RunSwitch {
            node: id.to_string(),
            shared: Arc::downgrade(shared),
            handle: Mutex::new(None),
        });
        let t2 = target.clone();
        let run = switch::add(&self.hass, info("run", "program running"), move |h| {
            *t2.handle.lock() = Some(h);
            t2
        });
        match (state, problem, run) {
            (Ok(state), Ok(problem), Ok(run)) => {
                let Some(handle) = run.handle.lock().clone() else {
                    return;
                };
                if let Some(node) = self.nodes.get_mut(id) {
                    node.entities = Some(NodeEntities {
                        state,
                        problem,
                        run: handle,
                    });
                }
            }
            _ => tracing::warn!("plc nodes: cannot make entities for {id}"),
        }
    }

    fn update_entities(&self, id: &str) {
        let Some(node) = self.nodes.get(id) else {
            return;
        };
        let Some(e) = &node.entities else { return };
        let state = node.status["state"].as_str().unwrap_or(if node.online {
            "unknown"
        } else {
            "offline"
        });
        let mut attrs = Map::new();
        for k in [
            "program",
            "scans",
            "overruns",
            "error",
            "forced",
            "secured",
            "uptime_s",
            "rssi",
            "reset_reason",
            "slot",
            "warnings",
            "update",
        ] {
            if !node.status[k].is_null() {
                attrs.insert(k.into(), node.status[k].clone());
            }
        }
        for k in ["board", "firmware", "engine", "io"] {
            attrs.insert(k.into(), node.hello[k].clone());
        }
        // The firmware it runs now, also before it says hello again after an update.
        if node.status["firmware"].is_string() {
            attrs.insert("firmware".into(), node.status["firmware"].clone());
        }
        attrs.insert("node".into(), json!(id));
        attrs.insert("icon".into(), json!("mdi:chip"));
        e.state.write(state, attrs);
        let problem = matches!(state, "faulted" | "offline")
            || node.status["forced"]
                .as_array()
                .is_some_and(|f| !f.is_empty())
            || node.status["secured"] == false;
        e.problem
            .write(if problem { "on" } else { "off" }, Map::new());
        if state == "offline" {
            e.run.update(None);
        } else {
            e.run.update(Some(state == "running"));
        }
    }

    /// Find a node by id or name.
    fn find(&self, node: &str) -> Result<String, String> {
        if self.nodes.contains_key(node) {
            return Ok(node.to_string());
        }
        self.nodes
            .iter()
            .find(|(_, n)| {
                n.hello["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(node))
            })
            .map(|(id, _)| id.clone())
            .ok_or_else(|| {
                let known: Vec<String> = self
                    .nodes
                    .iter()
                    .map(|(id, n)| n.hello["name"].as_str().unwrap_or(id).to_string())
                    .collect();
                if known.is_empty() {
                    format!("no PLC node called `{node}` has said hello yet")
                } else {
                    format!(
                        "no PLC node called `{node}`; the nodes are {}",
                        known.join(", ")
                    )
                }
            })
    }

    fn command(&mut self, id: &str, cmd: Json) -> Result<(), String> {
        if !self.connected {
            return Err("not connected to the MQTT broker".into());
        }
        let key = self.key(id);
        let counter = self.next_counter();
        self.publish(
            protocol::topic(id, "cmd"),
            seal(Some(&key), counter, &cmd),
            false,
        );
        Ok(())
    }

    fn list(&self) -> Json {
        Json::Array(
            self.nodes
                .iter()
                .map(|(id, n)| {
                    json!({
                        "id": id,
                        "name": n.hello["name"].as_str().unwrap_or(id),
                        "board": n.hello["board"],
                        "firmware": n.hello["firmware"],
                        "io": n.hello["io"],
                        "online": n.online,
                        "state": n.status["state"],
                        "program": n.status["program"],
                        "error": n.status["error"],
                        "forced": n.status["forced"],
                        "secured": n.status["secured"],
                        "deploy": n.deploy,
                    })
                })
                .collect(),
        )
    }
}

/// The node's "Program running" switch.
struct RunSwitch {
    node: String,
    shared: std::sync::Weak<Mutex<Inner>>,
    handle: Mutex<Option<SwitchHandle>>,
}

impl RunSwitch {
    fn send(&self, cmd: &str) -> Result<(), ServiceError> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| ServiceError::Failed("PLC nodes stopped".into()))?;
        let mut g = shared.lock();
        g.command(&self.node, json!({"cmd": cmd}))
            .map_err(ServiceError::Failed)
    }
}

#[async_trait]
impl Switch for RunSwitch {
    async fn turn_on(&self) -> Result<(), ServiceError> {
        self.send("run")
    }

    async fn turn_off(&self) -> Result<(), ServiceError> {
        self.send("stop")
    }
}

fn text(data: &enbygg_core::ServiceData, key: &str) -> Result<String, ServiceError> {
    data.get(key)
        .and_then(Json::as_str)
        .map(str::to_string)
        .ok_or_else(|| ServiceError::Failed(format!("{key} is required")))
}

fn register_services(hass: &Hass, shared: &Shared) {
    let desc = |name: &str, what: &str| json!({"name": name, "description": what, "fields": {}});
    let s = shared.clone();
    hass.register_service(
        PLATFORM,
        "list",
        desc("List", "The PLC nodes enbygg knows."),
        SupportsResponse::Only,
        handler(move |_| {
            let s = s.clone();
            async move { Ok(Some(s.lock().list())) }
        }),
    );

    let s = shared.clone();
    hass.register_service(
        PLATFORM,
        "deploy",
        desc("Deploy", "Send a Structured Text program to a node."),
        SupportsResponse::Optional,
        handler(move |call| {
            let s = s.clone();
            async move {
                let node = text(&call.data, "node")?;
                let source = text(&call.data, "source")?;
                let name = text(&call.data, "name").unwrap_or_else(|_| "program".into());
                let unit = enbygg_rules::compile_st(&source, &enbygg_rules::Options::default())
                    .map_err(|e| ServiceError::Failed(e.to_string()))?;
                let rx = {
                    let mut g = s.lock();
                    g.wanted.insert(
                        node.to_lowercase(),
                        Wanted { name: name.clone(), source: source.clone() },
                    );
                    let found = g.find(&node);
                    let id = match found {
                        Ok(id) if g.connected => id,
                        Ok(_) => {
                            return Ok(Some(json!({"waiting": "not connected to the MQTT broker yet; the program is sent when it is"})));
                        }
                        Err(_) => {
                            return Ok(Some(json!({"waiting": format!("{node} has not connected yet; it gets the program when it does")})));
                        }
                    };
                    let hash = g.send_program(&id, &name, &source, &unit);
                    let (tx, rx) = oneshot::channel();
                    if let Some(n) = g.nodes.get_mut(&id) {
                        n.pending = Some((hash, tx));
                    }
                    rx
                };
                match tokio::time::timeout(ACK_TIMEOUT, rx).await {
                    Ok(Ok(Ok(v))) => Ok(Some(v)),
                    Ok(Ok(Err(e))) => Err(ServiceError::Failed(e)),
                    _ => Err(ServiceError::Failed(format!(
                        "{node} did not answer within {} s; it gets the program when it connects",
                        ACK_TIMEOUT.as_secs()
                    ))),
                }
            }
        }),
    );

    let s = shared.clone();
    hass.register_service(
        PLATFORM,
        "command",
        desc(
            "Command",
            "run, stop, trigger, write, force, release or reboot on a node.",
        ),
        SupportsResponse::None,
        handler(move |call| {
            let s = s.clone();
            async move {
                let node = text(&call.data, "node")?;
                let cmd = text(&call.data, "cmd")?;
                if ![
                    "run", "stop", "trigger", "write", "force", "release", "reboot",
                ]
                .contains(&cmd.as_str())
                {
                    return Err(ServiceError::Failed(format!("unknown command `{cmd}`")));
                }
                let mut msg = json!({"cmd": cmd});
                for k in ["addr", "value", "var"] {
                    if let Some(v) = call.data.get(k) {
                        msg[k] = v.clone();
                    }
                }
                let mut g = s.lock();
                let id = g.find(&node).map_err(ServiceError::Failed)?;
                g.command(&id, msg).map_err(ServiceError::Failed)?;
                Ok(None)
            }
        }),
    );

    let s = shared.clone();
    hass.register_service(
        PLATFORM,
        "monitor",
        desc(
            "Monitor",
            "A node's live values; keeps them coming while asked about once a second.",
        ),
        SupportsResponse::Only,
        handler(move |call| {
            let s = s.clone();
            async move {
                let node = text(&call.data, "node")?;
                let mut g = s.lock();
                let id = g.find(&node).map_err(ServiceError::Failed)?;
                let renew = g
                    .nodes
                    .get(&id)
                    .is_none_or(|n| n.watched.is_none_or(|t| t.elapsed() > WATCH_RENEW));
                if renew
                    && g.command(&id, json!({"cmd": "watch"})).is_ok()
                    && let Some(n) = g.nodes.get_mut(&id)
                {
                    n.watched = Some(Instant::now());
                }
                let n = g.nodes.get(&id);
                Ok(Some(json!({
                    "node": id,
                    "status": n.map(|n| n.status.clone()),
                    "monitor": n.and_then(|n| n.monitor.clone()),
                })))
            }
        }),
    );
}
