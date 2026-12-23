//! Modbus devices on a PLC node's RS-485 bus, as enbygg entities.
//!
//! ```toml
//! [[plc_nodes.modbus]]
//! node = "StamPLC"                    # the PLC node whose RS-485 port the device is on
//! name = "Ventilation"
//! profile = "systemair-residential"   # the Modbus plugin's profiles
//! # unit = 1                          # the device's Modbus address
//! # baud = 9600                       # parity = "none" | "even" | "odd", stop_bits = 1
//! # poll = 10                         # seconds between reads
//! # room = "Pannrum"
//! # read_only = true                  # never write, whatever the profile allows
//! ```
//!
//! The entities exist from the start, unavailable until the node reports values. enbygg sends
//! the node the resolved registers in a signed `bus` message; the node polls the bus itself and
//! sends `values`; writes from enbygg go to the node as signed `bus_write` commands.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use enbygg_core::domains::select::{self, Select, SelectHandle};
use enbygg_core::domains::sensor::{
    self, BinarySensorHandle, SensorHandle, SensorSpec, SensorValue, StateClass,
};
use enbygg_core::domains::switch::{self, Switch, SwitchHandle};
use enbygg_core::entity::EntityInfo;
use enbygg_core::registry::EntityCategory;
use enbygg_core::{DeviceInfo, Hass, ServiceError, async_trait};
use enbygg_modbus::profile::{self, RegisterDef, Resolved, Shape};
use enbygg_plc_node::bus::{self as nbus, MODEL_KEY};
use enbygg_plc_node::protocol::sha256_hex;
use parking_lot::Mutex;
use serde_json::{Map, Value as Json, json};

use crate::Inner;

const DEFAULT_POLL_S: u64 = 10;

/// One `[[plc_nodes.modbus]]` device, checked.
#[derive(Clone, Debug)]
pub struct ModbusDevice {
    /// The node it is on: its name or id.
    pub node: String,
    /// Its key on the bus: the name, lowercase with `_`.
    pub key: String,
    pub name: String,
    pub room: Option<String>,
    pub unit: u8,
    pub poll_ms: u64,
    pub baud: u32,
    pub parity: String,
    pub stop_bits: u8,
    pub read_only: bool,
    pub registers: Resolved,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
}

/// Read the `[[plc_nodes.modbus]]` list.
pub fn devices(list: &[Json]) -> Result<Vec<ModbusDevice>, String> {
    let mut out: Vec<ModbusDevice> = Vec::new();
    for (i, c) in list.iter().enumerate() {
        let at = format!("[[plc_nodes.modbus]] number {}", i + 1);
        let text = |k: &str| {
            c.get(k)
                .and_then(Json::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };
        let num = |k: &str, min: u64, max: u64| -> Result<Option<u64>, String> {
            match c.get(k) {
                None => Ok(None),
                Some(v) => v
                    .as_u64()
                    .filter(|n| (min..=max).contains(n))
                    .map(Some)
                    .ok_or_else(|| {
                        format!("{at}: `{k}` must be a whole number {min}–{max}, not {v}")
                    }),
            }
        };
        let known = [
            "node",
            "name",
            "profile",
            "unit",
            "baud",
            "parity",
            "stop_bits",
            "poll",
            "room",
            "read_only",
            "register",
            "offset",
            "allow_persistent_writes",
        ];
        if let Some(k) = c
            .as_object()
            .and_then(|o| o.keys().find(|k| !known.contains(&k.as_str())))
        {
            return Err(format!(
                "{at}: unknown setting `{k}`; the settings are {}",
                known.join(", ")
            ));
        }
        let node = text("node").ok_or(format!("{at}: set `node` to the PLC node's name"))?;
        let p = match text("profile") {
            Some(name) => {
                let t = profile::builtin(name).ok_or_else(|| {
                    format!(
                        "{at}: no profile `{name}`; the profiles are {}",
                        profile::builtin_names()
                    )
                })?;
                Some(profile::parse(t).map_err(|e| format!("{at}: profile `{name}`: {e}"))?)
            }
            None => None,
        };
        let extra: Vec<RegisterDef> = match c.get("register") {
            Some(v) => {
                serde_json::from_value(v.clone()).map_err(|e| format!("{at}: `register`: {e}"))?
            }
            None => Vec::new(),
        };
        let offset = match c.get("offset") {
            Some(o) => Some(
                o.as_i64()
                    .and_then(|o| i32::try_from(o).ok())
                    .filter(|o| (-1_000..=1_000).contains(o))
                    .ok_or(format!("{at}: `offset` must be a small whole number"))?,
            ),
            None => None,
        };
        let flag = |k: &str| c.get(k).and_then(Json::as_bool).unwrap_or(false);
        let registers = Resolved::new(p.as_ref(), extra, offset, flag("allow_persistent_writes"))
            .map_err(|e| format!("{at}: {e}"))?;
        let name = text("name")
            .map(str::to_string)
            .or_else(|| p.as_ref().and_then(|p| p.model.clone()))
            .unwrap_or_else(|| {
                format!(
                    "Modbus unit {}",
                    num("unit", 1, 247).ok().flatten().unwrap_or(1)
                )
            });
        let key = slug(&name);
        if out
            .iter()
            .any(|d| d.key == key && d.node.eq_ignore_ascii_case(node))
        {
            return Err(format!("{at}: {node} already has a device called {name}"));
        }
        let parity = text("parity").unwrap_or("none").to_lowercase();
        if !matches!(parity.as_str(), "none" | "even" | "odd") {
            return Err(format!(
                "{at}: `parity` is none, even or odd, not `{parity}`"
            ));
        }
        out.push(ModbusDevice {
            node: node.to_string(),
            key,
            name,
            room: text("room").map(str::to_string),
            unit: num("unit", 1, 247)?.unwrap_or(1) as u8,
            poll_ms: num("poll", 1, 86_400)?.unwrap_or(DEFAULT_POLL_S) * 1_000,
            baud: num("baud", 1_200, 115_200)?.unwrap_or(9_600) as u32,
            parity,
            stop_bits: num("stop_bits", 1, 2)?.unwrap_or(1) as u8,
            read_only: flag("read_only"),
            registers,
            manufacturer: p.as_ref().and_then(|p| p.manufacturer.clone()),
            model: p.as_ref().and_then(|p| p.model.clone()),
        });
    }
    // One bus per node: its devices share the serial settings.
    for d in &out {
        if let Some(o) = out.iter().find(|o| {
            o.node.eq_ignore_ascii_case(&d.node)
                && (o.baud, &o.parity, o.stop_bits) != (d.baud, &d.parity, d.stop_bits)
        }) {
            return Err(format!(
                "{} and {} are on the same RS-485 bus ({}) but have different serial settings",
                d.name, o.name, d.node
            ));
        }
    }
    Ok(out)
}

/// "Ventilation unit" → "ventilation_unit".
fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

/// "Fan level" → "fan level", but "CO2 level" stays as it is.
fn lower_first(s: &str) -> String {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(a), Some(b)) if a.is_uppercase() && !b.is_uppercase() && !b.is_ascii_digit() => {
            a.to_lowercase().chain(s.chars().skip(1)).collect()
        }
        _ => s.to_string(),
    }
}

enum Ent {
    Sensor(SensorHandle),
    Binary(BinarySensorHandle),
    Select(SelectHandle),
    Switch(SwitchHandle),
}

/// A device and its entities.
pub(crate) struct BusDevice {
    pub cfg: ModbusDevice,
    entities: BTreeMap<String, Ent>,
    /// Register key → entity id, for the node's program.
    pub entity_ids: BTreeMap<String, String>,
    model_said: bool,
}

/// Make every device's entities, unavailable until values come.
pub(crate) fn add_entities(
    hass: &Hass,
    shared: &Weak<Mutex<Inner>>,
    list: Vec<ModbusDevice>,
) -> Vec<BusDevice> {
    let mut out = Vec::new();
    for (dev, cfg) in list.into_iter().enumerate() {
        let mut device = DeviceInfo::new(
            crate::PLATFORM,
            &format!("{}:{}", cfg.node.to_lowercase(), cfg.key),
        )
        .name(&cfg.name);
        if let Some(m) = &cfg.manufacturer {
            device = device.manufacturer(m);
        }
        if let Some(m) = &cfg.model {
            device = device.model(m);
        }
        if let Some(r) = &cfg.room {
            device = device.suggested_area(r);
        }
        let mut entities = BTreeMap::new();
        let mut entity_ids = BTreeMap::new();
        for def in &cfg.registers.registers {
            let mut info = EntityInfo::new(
                crate::PLATFORM,
                &format!("{}:{}:{}", cfg.node.to_lowercase(), cfg.key, def.key),
            )
            .name(&format!("{} {}", cfg.name, lower_first(&def.name)))
            .device(device.clone());
            if let Some(i) = &def.icon {
                info = info.icon(i);
            }
            if def.diagnostic {
                info = info.category(EntityCategory::Diagnostic);
            }
            let target = || {
                Arc::new(Target {
                    dev,
                    key: def.key.clone(),
                    shared: shared.clone(),
                })
            };
            let made = match def.shape() {
                Shape::Number | Shape::Text => {
                    if let Some(c) = &def.device_class {
                        info = info.device_class(c);
                    }
                    let spec = if def.shape() == Shape::Number {
                        SensorSpec {
                            unit_of_measurement: def.unit.clone(),
                            state_class: Some(match def.state_class.as_deref() {
                                Some("total") => StateClass::Total,
                                Some("total_increasing") => StateClass::TotalIncreasing,
                                _ => StateClass::Measurement,
                            }),
                            precision: def.precision.map(usize::from),
                        }
                    } else {
                        SensorSpec::default()
                    };
                    sensor::add(hass, info, spec)
                        .map(Ent::Sensor)
                        .map_err(|e| e.to_string())
                }
                Shape::Binary => {
                    if let Some(c) = &def.device_class {
                        info = info.device_class(c);
                    }
                    sensor::add_binary(hass, info)
                        .map(Ent::Binary)
                        .map_err(|e| e.to_string())
                }
                Shape::Select => {
                    let options = def.options().into_iter().map(|(_, o)| o).collect();
                    let mut handle = None;
                    match select::add(hass, info, options, |h| {
                        handle = Some(h);
                        target()
                    }) {
                        Ok(_) => handle
                            .map(Ent::Select)
                            .ok_or_else(|| "no handle".to_string()),
                        Err(e) => Err(e.to_string()),
                    }
                }
                Shape::Switch => {
                    let mut handle = None;
                    match switch::add(hass, info, |h| {
                        handle = Some(h);
                        target()
                    }) {
                        Ok(_) => handle
                            .map(Ent::Switch)
                            .ok_or_else(|| "no handle".to_string()),
                        Err(e) => Err(e.to_string()),
                    }
                }
            };
            match made {
                Ok(e) => {
                    let h = match &e {
                        Ent::Sensor(h) => h.entity(),
                        Ent::Binary(h) => h.entity(),
                        Ent::Select(h) => h.entity(),
                        Ent::Switch(h) => h.entity(),
                    };
                    h.set_unavailable();
                    entity_ids.insert(def.key.clone(), h.entity_id().to_string());
                    entities.insert(def.key.clone(), e);
                }
                Err(e) => tracing::warn!("plc nodes: {}: cannot make {}: {e}", cfg.name, def.key),
            }
        }
        tracing::info!(
            "plc nodes: {} on {}'s RS-485 bus: {} entities, read every {} s",
            cfg.name,
            cfg.node,
            entities.len(),
            cfg.poll_ms / 1_000
        );
        out.push(BusDevice {
            cfg,
            entities,
            entity_ids,
            model_said: false,
        });
    }
    out
}

/// Whether device `d` is on the node with this id and hello.
pub(crate) fn on_node(d: &BusDevice, id: &str, hello: &Json) -> bool {
    d.cfg.node.eq_ignore_ascii_case(id)
        || hello["name"]
            .as_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(&d.cfg.node))
}

/// The `bus` message for a node's devices, with its hash.
pub(crate) fn bus_message(devices: &[&BusDevice]) -> Json {
    let first = devices.first().map(|d| &d.cfg);
    let mut msg = json!({
        "baud": first.map_or(9_600, |c| c.baud),
        "parity": first.map_or("none", |c| c.parity.as_str()),
        "stop_bits": first.map_or(1, |c| c.stop_bits),
        "devices": devices.iter().map(|d| json!({
            "key": d.cfg.key,
            "unit": d.cfg.unit,
            "poll_ms": d.cfg.poll_ms,
            "registers": d.cfg.registers,
            "entities": d.entity_ids,
        })).collect::<Vec<_>>(),
    });
    let hash = sha256_hex(msg.to_string().as_bytes());
    msg["hash"] = json!(hash);
    msg
}

/// The node's `values`: states for the entities.
pub(crate) fn apply_values(devices: &mut [BusDevice], id: &str, hello: &Json, values: &Json) {
    for d in devices.iter_mut().filter(|d| on_node(d, id, hello)) {
        let v = &values["devices"][d.cfg.key.as_str()];
        let online = v["online"] == true;
        if online
            && !d.model_said
            && let Some(model) = v["values"][MODEL_KEY].as_f64()
        {
            d.model_said = true;
            let raw = (model as i64).to_string();
            let named = d
                .cfg
                .registers
                .identify
                .as_ref()
                .and_then(|i| i.values.get(&raw).cloned())
                .unwrap_or_else(|| format!("model {raw}"));
            tracing::info!(
                "plc nodes: {} answers on {}: {named}",
                d.cfg.name,
                d.cfg.node
            );
        }
        for def in &d.cfg.registers.registers {
            let Some(e) = d.entities.get(&def.key) else {
                continue;
            };
            let value = &v["values"][def.key.as_str()];
            if !online || value.is_null() {
                match e {
                    Ent::Sensor(h) => h.set(SensorValue::Unavailable),
                    Ent::Binary(h) => h.entity().set_unavailable(),
                    Ent::Select(h) => h.entity().set_unavailable(),
                    Ent::Switch(h) => h.entity().set_unavailable(),
                }
                continue;
            }
            match e {
                Ent::Sensor(h) => match def.shape() {
                    Shape::Number => match value.as_f64() {
                        Some(n) => h.set(SensorValue::Number(n)),
                        None => h.set(SensorValue::Unknown),
                    },
                    _ => match nbus::entity_state(def, value) {
                        Some(t) => h.set(SensorValue::Text(t)),
                        None => h.set(SensorValue::Unknown),
                    },
                },
                Ent::Binary(h) => h.set(value.as_bool()),
                Ent::Switch(h) => h.update(value.as_bool()),
                Ent::Select(h) => h.update(nbus::entity_state(def, value).as_deref()),
            }
        }
    }
}

/// A select or switch of a bus device: its commands become `bus_write`s to the node.
struct Target {
    dev: usize,
    key: String,
    shared: Weak<Mutex<Inner>>,
}

impl Target {
    fn write(&self, service: &str, data: Map<String, Json>) -> Result<(), ServiceError> {
        let shared = self
            .shared
            .upgrade()
            .ok_or_else(|| ServiceError::Failed("PLC nodes stopped".into()))?;
        let mut g = shared.lock();
        let d = g
            .buses
            .get(self.dev)
            .ok_or_else(|| ServiceError::Failed("no such device".into()))?;
        let name = d.cfg.name.clone();
        if d.cfg.read_only {
            return Err(ServiceError::Failed(format!(
                "{name} is read-only (`read_only = true`)"
            )));
        }
        let def = d
            .cfg
            .registers
            .registers
            .iter()
            .find(|r| r.key == self.key)
            .ok_or_else(|| ServiceError::Failed("no such register".into()))?;
        let value = nbus::command_value(def, service, &data).map_err(ServiceError::Failed)?;
        let (node, key) = (d.cfg.node.clone(), d.cfg.key.clone());
        let id = g
            .find(&node)
            .map_err(|e| ServiceError::Failed(format!("{name}: {e}")))?;
        g.command(
            &id,
            json!({"cmd": "bus_write", "device": key, "key": self.key, "value": value}),
        )
        .map_err(ServiceError::Failed)
    }
}

#[async_trait]
impl Select for Target {
    async fn select_option(&self, option: &str) -> Result<(), ServiceError> {
        let mut data = Map::new();
        data.insert("option".into(), json!(option));
        self.write("select_option", data)
    }
}

#[async_trait]
impl Switch for Target {
    async fn turn_on(&self) -> Result<(), ServiceError> {
        self.write("turn_on", Map::new())
    }

    async fn turn_off(&self) -> Result<(), ServiceError> {
        self.write("turn_off", Map::new())
    }
}
