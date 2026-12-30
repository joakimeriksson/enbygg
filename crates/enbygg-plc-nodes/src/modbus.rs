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
use enbygg_core::entity::{EntityHandle, EntityInfo};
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

impl ModbusDevice {
    /// What the node needs to talk to it, apart from its registers.
    fn bus_settings(&self) -> (u8, u64, u32, &str, u8, bool) {
        (
            self.unit,
            self.poll_ms,
            self.baud,
            self.parity.as_str(),
            self.stop_bits,
            self.read_only,
        )
    }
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
        // A device with neither is there to be scanned (`plc_nodes.modbus_scan`): the node polls
        // nothing from it until it has registers.
        let registers = if p.is_none() && extra.is_empty() {
            Resolved {
                registers: Vec::new(),
                offset: offset.unwrap_or(0),
                max_block: 1,
                max_gap: 0,
                identify: None,
            }
        } else {
            Resolved::new(p.as_ref(), extra, offset, flag("allow_persistent_writes"))
                .map_err(|e| format!("{at}: {e}"))?
        };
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
    device: DeviceInfo,
    shared: Weak<Mutex<Inner>>,
    entities: BTreeMap<String, Ent>,
    /// Register key → entity id, for the node's program. A register only some models have is
    /// in it once the model is known, or from the start when an earlier run made its entity,
    /// so the message the node keeps doesn't change at each start.
    pub entity_ids: BTreeMap<String, String>,
    /// The model in use: the first named reading, or a new one two readings in a row agreed
    /// on.
    model: Option<String>,
    /// Two readings in a row agreed on `model`. Until then other models' entries are only
    /// set aside, not deleted, so a wrong first reading loses nothing.
    model_sure: bool,
    /// The last model reading, waiting for a second one to agree.
    model_seen: Option<String>,
    /// A model value the profile doesn't name was logged.
    model_odd: bool,
    /// The node's last report for this device (`online` and `values`), shown again when the
    /// device is made again with new settings.
    last: Json,
}

/// Make every device's entities, unavailable until values come. Registers that only some
/// models have wait for the device to say what it is.
pub(crate) fn add_entities(
    hass: &Hass,
    shared: &Weak<Mutex<Inner>>,
    list: Vec<ModbusDevice>,
) -> Vec<BusDevice> {
    list.into_iter()
        .map(|cfg| BusDevice::new(hass, shared, cfg))
        .collect()
}

/// A new `[[plc_nodes.modbus]]` list, while running. A device whose entities would be the same
/// (same name, room, maker, model and registers) is kept as it is, with only its bus settings
/// changed: the node gets a new `bus` message and nothing else moves. A device whose entities
/// change is made again (entities keep their ids; those of registers it no longer has are
/// removed), and a device no longer listed loses its entities.
pub(crate) fn reconfigure(
    hass: &Hass,
    shared: &Weak<Mutex<Inner>>,
    old: Vec<BusDevice>,
    list: Vec<ModbusDevice>,
) -> Vec<BusDevice> {
    let mut old: Vec<Option<BusDevice>> = old.into_iter().map(Some).collect();
    let mut out = Vec::new();
    for cfg in list {
        let found = old
            .iter_mut()
            .find(|d| d.as_ref().is_some_and(|d| d.same_device(&cfg)))
            .and_then(Option::take);
        match found {
            Some(mut d) if d.same_entities(&cfg) => {
                if d.cfg.bus_settings() != cfg.bus_settings() {
                    tracing::info!("plc nodes: {}: new bus settings", cfg.name);
                }
                d.cfg = cfg;
                out.push(d);
            }
            Some(mut d) => {
                tracing::info!("plc nodes: {}: its registers changed", cfg.name);
                // Gone, or made in another domain (a sensor that became a select): the old one
                // goes (unless the user changed it), or it would stay with its last value. First,
                // so a new register with the same name takes its entity id.
                let model = d.model.clone();
                let gone: Vec<String> = d
                    .entities
                    .iter()
                    .filter(|(key, e)| {
                        !cfg.registers.registers.iter().any(|r| {
                            r.key == **key && r.fits(model.as_deref()) && same_kind(r.shape(), e)
                        })
                    })
                    .map(|(key, _)| key.clone())
                    .collect();
                for key in gone {
                    d.remove_entity(hass, &key);
                }
                let mut new = BusDevice::new(hass, shared, cfg);
                // The unit is still the same model: its registers stay, with their ids and the
                // user's changes, rather than going until it says its model again.
                if let Some(m) = model {
                    new.model = Some(m.clone());
                    new.model_seen = d.model_seen.clone();
                    new.model_sure = d.model_sure;
                    new.model_known(hass, &m, d.model_sure);
                }
                // The values the node last sent, so the entities don't wait for one to change.
                new.last = std::mem::take(&mut d.last);
                new.show();
                out.push(new);
            }
            None => {
                tracing::info!("plc nodes: {}: added", cfg.name);
                out.push(BusDevice::new(hass, shared, cfg));
            }
        }
    }
    for mut d in old.into_iter().flatten() {
        tracing::info!("plc nodes: {}: removed", d.cfg.name);
        let keys: Vec<String> = d.entities.keys().cloned().collect();
        for key in keys {
            d.remove_entity(hass, &key);
        }
    }
    out
}

/// Whether a register of this shape makes the same kind of entity as `e`.
fn same_kind(shape: Shape, e: &Ent) -> bool {
    matches!(
        (shape, e),
        (Shape::Number | Shape::Text, Ent::Sensor(_))
            | (Shape::Binary, Ent::Binary(_))
            | (Shape::Select, Ent::Select(_))
            | (Shape::Switch, Ent::Switch(_))
    )
}

impl BusDevice {
    fn new(hass: &Hass, shared: &Weak<Mutex<Inner>>, cfg: ModbusDevice) -> Self {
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
        // Read before any entity registers the device with the profile's model.
        let last = last_model(hass, &cfg, &device);
        if let Some(m) = &last {
            device = device.model(m);
        }
        let mut d = BusDevice {
            cfg,
            device,
            shared: shared.clone(),
            entities: BTreeMap::new(),
            entity_ids: BTreeMap::new(),
            model: None,
            model_seen: None,
            model_sure: false,
            model_odd: false,
            last: Json::Null,
        };
        let defs: Vec<RegisterDef> = d
            .cfg
            .registers
            .registers
            .iter()
            .filter(|r| r.models.is_empty())
            .cloned()
            .collect();
        for def in &defs {
            if let Some(id) = d.add(hass, def) {
                d.entity_ids.insert(def.key.clone(), id);
            }
        }
        // Registers only some models have: an entry an earlier run made says this unit has it,
        // if it fits the model the last run found (stored on the device). Entries the user
        // changed are kept for every model, so without that they'd say nothing.
        for def in d
            .cfg
            .registers
            .registers
            .iter()
            .filter(|r| !r.models.is_empty() && last.as_deref().is_none_or(|m| r.fits(Some(m))))
        {
            let uid = d.unique_id(def);
            if let Some(e) = hass
                .entities()
                .filter(|e| e.platform == crate::PLATFORM && e.unique_id == uid)
                .first()
            {
                d.entity_ids
                    .insert(def.key.clone(), e.entity_id.as_str().to_string());
            }
        }
        tracing::info!(
            "plc nodes: {} on {}'s RS-485 bus: {} entities, read every {} s",
            d.cfg.name,
            d.cfg.node,
            d.entities.len(),
            d.cfg.poll_ms / 1_000
        );
        d
    }

    /// The same device in a new config: same node, same key.
    fn same_device(&self, cfg: &ModbusDevice) -> bool {
        self.cfg.node.eq_ignore_ascii_case(&cfg.node) && self.cfg.key == cfg.key
    }

    /// Whether a new config of this device would make the same entities.
    fn same_entities(&self, cfg: &ModbusDevice) -> bool {
        let regs = |c: &ModbusDevice| serde_json::to_value(&c.registers).ok();
        self.cfg.name == cfg.name
            && self.cfg.room == cfg.room
            && self.cfg.manufacturer == cfg.manufacturer
            && self.cfg.model == cfg.model
            && regs(&self.cfg) == regs(cfg)
    }

    /// Drop one entity for good: its state and its registry entry.
    /// The entity of register `key` is no longer used: deleted, unless the user changed it.
    /// Then it leaves its domain (no more commands) and stays, unavailable, for them to delete.
    fn remove_entity(&mut self, hass: &Hass, key: &str) {
        let Some(ent) = self.entities.remove(key) else {
            return;
        };
        self.entity_ids.remove(key);
        let id = handle(&ent).entity_id().to_string();
        if hass.entities().get(&id).is_some_and(|e| e.customised()) {
            leave_domain(hass, &ent);
            hass.release_entity(&id);
            kept_log(&id);
        } else {
            drop_entity(hass, &ent);
        }
    }

    fn unique_id(&self, def: &RegisterDef) -> String {
        format!(
            "{}:{}:{}",
            self.cfg.node.to_lowercase(),
            self.cfg.key,
            def.key
        )
    }

    /// Make the entity of one register, unavailable until a value comes; its entity id.
    fn add(&mut self, hass: &Hass, def: &RegisterDef) -> Option<String> {
        let cfg = &self.cfg;
        let mut info = EntityInfo::new(crate::PLATFORM, &self.unique_id(def))
            .name(&format!("{} {}", cfg.name, lower_first(&def.name)))
            .device(self.device.clone());
        if let Some(i) = &def.icon {
            info = info.icon(i);
        }
        if def.diagnostic {
            info = info.category(EntityCategory::Diagnostic);
        }
        let target = || {
            Arc::new(Target {
                node: cfg.node.clone(),
                device: cfg.key.clone(),
                key: def.key.clone(),
                shared: self.shared.clone(),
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
                let id = h.entity_id().to_string();
                self.entities.insert(def.key.clone(), e);
                Some(id)
            }
            Err(e) => {
                tracing::warn!("plc nodes: {}: cannot make {}: {e}", cfg.name, def.key);
                None
            }
        }
    }

    /// The device said what model it is: make the entities only it has, and drop old ones of
    /// registers it doesn't have (from before profiles said which models have them).
    /// One reading of the model register. The first named reading is used at once: a node
    /// sends its values (with the model) only when one changes, so a second can be long in
    /// coming. Other models' entries are deleted only once two readings in a row agree, and
    /// a model that two readings agreed on changes only when two agree on another. A value the
    /// profile doesn't name changes nothing. Returns whether the entity ids the node's program
    /// uses changed, so its `bus` message is sent again.
    fn model_reading(&mut self, hass: &Hass, raw: &str) -> bool {
        let named = self
            .cfg
            .registers
            .identify
            .as_ref()
            .and_then(|i| i.values.get(raw).cloned());
        let Some(named) = named else {
            if !self.model_odd {
                self.model_odd = true;
                tracing::warn!(
                    "plc nodes: {} on {} says model {raw}, which its profile doesn't name: \
                     registers only some models have stay out",
                    self.cfg.name,
                    self.cfg.node
                );
            }
            self.model_seen = None;
            return false;
        };
        let agreed = self.model_seen.as_deref() == Some(named.as_str());
        self.model_seen = Some(named.clone());
        if self.model.as_deref() == Some(named.as_str()) {
            if agreed && !self.model_sure {
                self.model_sure = true;
                self.model_confirmed(hass, &named);
                return self.model_known(hass, &named, true);
            }
            return false;
        }
        if self.model_sure && !agreed {
            return false;
        }
        tracing::info!(
            "plc nodes: {} answers on {}: {named}",
            self.cfg.name,
            self.cfg.node
        );
        self.model = Some(named.clone());
        self.model_sure = agreed;
        if agreed {
            self.model_confirmed(hass, &named);
        }
        self.model_known(hass, &named, agreed)
    }

    /// Two readings agreed: the device page shows the model, and the next start knows it (see
    /// `add_entities`).
    fn model_confirmed(&mut self, hass: &Hass, model: &str) {
        self.device = std::mem::take(&mut self.device).model(model);
        hass.register_device(&self.device);
    }

    /// The model is known: set other models' entities aside, add this model's, and point the
    /// node's program at them. Once the model is `sure`, other models' entries are deleted,
    /// apart from those the user changed. Returns whether the program's entity ids changed.
    fn model_known(&mut self, hass: &Hass, model: &str, sure: bool) -> bool {
        let model = Some(model);
        let before = self.entity_ids.clone();
        let defs: Vec<RegisterDef> = self
            .cfg
            .registers
            .registers
            .iter()
            .filter(|r| !r.models.is_empty())
            .cloned()
            .collect();
        // Removed first, so an entity of this model can take the id another one had.
        for def in defs.iter().filter(|d| !d.fits(model)) {
            self.entity_ids.remove(&def.key);
            // A model read earlier (a wrong reading, now corrected) may have added it.
            if let Some(ent) = self.entities.remove(&def.key) {
                let id = handle(&ent).entity_id().to_string();
                let changed = hass.entities().get(&id).is_some_and(|e| e.customised());
                if sure && !changed {
                    drop_entity(hass, &ent);
                } else {
                    // Out of its domain, so it takes no commands, and deletable by the user.
                    // Its entry stays: the user changed it, or the model may yet read
                    // otherwise.
                    leave_domain(hass, &ent);
                    hass.release_entity(&id);
                    if changed {
                        kept_log(&id);
                    }
                }
                continue;
            }
            // Entries an earlier run (or an unconfirmed reading) left: deleted once sure.
            if !sure {
                continue;
            }
            let uid = self.unique_id(def);
            for e in hass
                .entities()
                .filter(|e| e.platform == crate::PLATFORM && e.unique_id == uid)
            {
                if e.customised() {
                    kept_log(e.entity_id.as_str());
                } else if hass.remove_entity(e.entity_id.as_str()).is_ok() {
                    tracing::info!(
                        "plc nodes: removed {}: {} doesn't have it",
                        e.entity_id,
                        self.cfg.name
                    );
                }
            }
        }
        for def in defs.iter().filter(|d| d.fits(model)) {
            // An entry kept from before takes the same entity id again.
            if !self.entities.contains_key(&def.key) {
                self.add(hass, def);
            }
            if let Some(ent) = self.entities.get(&def.key) {
                let id = handle(ent).entity_id().to_string();
                self.entity_ids.insert(def.key.clone(), id);
            }
        }
        self.entity_ids != before
    }
}

/// The model an earlier run confirmed for this device, which it wrote on the device's registry
/// entry; `None` when it isn't one the profile names.
fn last_model(hass: &Hass, cfg: &ModbusDevice, device: &DeviceInfo) -> Option<String> {
    let identify = cfg.registers.identify.as_ref()?;
    let id = device.identifiers.first()?;
    let model = hass
        .devices()
        .list()
        .into_iter()
        .find(|x| x.identifiers.contains(id))?
        .model?;
    identify
        .values
        .values()
        .any(|v| *v == model)
        .then_some(model)
}

fn handle(ent: &Ent) -> &EntityHandle {
    match ent {
        Ent::Sensor(h) => h.entity(),
        Ent::Binary(h) => h.entity(),
        Ent::Select(h) => h.entity(),
        Ent::Switch(h) => h.entity(),
    }
}

fn kept_log(id: &str) {
    tracing::info!(
        "plc nodes: {id} is no longer used, but you changed it, so it stays (unavailable) until \
         you delete it"
    );
}

/// Take the entity out of its domain, so service calls no longer reach it.
fn leave_domain(hass: &Hass, ent: &Ent) {
    let id = handle(ent).entity_id().to_string();
    match ent {
        Ent::Select(_) => {
            select::remove(hass, &id);
        }
        Ent::Switch(_) => {
            switch::remove(hass, &id);
        }
        Ent::Sensor(_) | Ent::Binary(_) => {}
    }
}

fn drop_entity(hass: &Hass, ent: &Ent) {
    let entity = handle(ent);
    let id = entity.entity_id().to_string();
    leave_domain(hass, ent);
    entity.remove();
    tracing::info!("plc nodes: removed {id}");
}

/// Whether device `d` is on the node with this id and hello.
pub(crate) fn on_node(d: &BusDevice, id: &str, hello: &Json) -> bool {
    d.cfg.node.eq_ignore_ascii_case(id)
        || hello["name"]
            .as_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(&d.cfg.node))
}

/// The `bus` message for a node's devices, with its hash.
/// An entity of a device was renamed: the node's message names it by its new id. Returns
/// whether any device had it.
pub(crate) fn renamed(buses: &mut [BusDevice], old: &str, new: &str) -> bool {
    let mut changed = false;
    for d in buses {
        for id in d.entity_ids.values_mut() {
            if id == old {
                *id = new.to_string();
                changed = true;
            }
        }
    }
    changed
}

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
            "registers": d.cfg.registers.for_node(),
            "entities": d.entity_ids,
        })).collect::<Vec<_>>(),
    });
    let hash = sha256_hex(msg.to_string().as_bytes());
    msg["hash"] = json!(hash);
    msg
}

/// The node's `values`: states for the entities. Returns whether the node's `bus` message
/// changed (the model became known), so it is sent again.
pub(crate) fn apply_values(
    hass: &Hass,
    devices: &mut [BusDevice],
    id: &str,
    hello: &Json,
    values: &Json,
) -> bool {
    let mut bus_changed = false;
    for d in devices.iter_mut().filter(|d| on_node(d, id, hello)) {
        let v = &values["devices"][d.cfg.key.as_str()];
        let online = v["online"] == true;
        if online && let Some(model) = v["values"][MODEL_KEY].as_f64() {
            bus_changed |= d.model_reading(hass, &(model as i64).to_string());
        }
        d.last = v.clone();
        d.show();
    }
    bus_changed
}

impl BusDevice {
    /// Set every entity from the node's last report.
    fn show(&self) {
        let v = &self.last;
        if v.is_null() {
            return;
        }
        let online = v["online"] == true;
        for def in &self.cfg.registers.registers {
            let Some(e) = self.entities.get(&def.key) else {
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
    /// The device, by node and key: its place in the list changes when the config does.
    node: String,
    device: String,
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
            .iter()
            .find(|d| d.cfg.node.eq_ignore_ascii_case(&self.node) && d.cfg.key == self.device)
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use enbygg_core::CoreConfig;

    fn list(items: &[Json]) -> Vec<ModbusDevice> {
        devices(items).unwrap()
    }

    fn ours(hass: &Hass) -> usize {
        hass.entities()
            .filter(|e| e.platform == crate::PLATFORM)
            .len()
    }

    #[test]
    fn a_changed_device_keeps_the_entities_of_its_model() {
        let hass = Hass::new(CoreConfig::default());
        enbygg_core::domains::setup(&hass);
        let shared = Weak::new();
        let vent =
            json!({"node": "StamPLC", "name": "Ventilation", "profile": "systemair-residential"});
        let mut buses = add_entities(&hass, &shared, list(std::slice::from_ref(&vent)));
        buses[0].model_reading(&hass, "5"); // VTC 700
        let id = |hass: &Hass| {
            hass.entities()
                .filter(|e| e.unique_id == "stamplc:ventilation:defrost_state")
                .first()
                .map(|e| e.entity_id.to_string())
        };
        let before = id(&hass).unwrap();
        // A register is added: the device is made again, the VTC's defrosting stays as it was.
        let mut more = vent.clone();
        more["register"] = json!([{"key": "extra", "name": "Extra", "register": 900}]);
        let buses = reconfigure(&hass, &shared, buses, list(&[more]));
        assert_eq!(id(&hass).as_deref(), Some(before.as_str()));
        assert!(hass.states().get(&before).is_some());
        assert!(buses[0].entities.contains_key("defrost_state"));
        assert!(buses[0].entities.contains_key("extra"));
    }

    #[test]
    fn a_register_that_changes_kind_leaves_no_old_entity() {
        let hass = Hass::new(CoreConfig::default());
        enbygg_core::domains::setup(&hass);
        let shared = Weak::new();
        let sensor = json!({"node": "Garage", "name": "Pump", "unit": 2,
            "register": [{"key": "mode", "name": "Mode", "register": 10,
                "values": {"0": "Off", "1": "On"}}]});
        let buses = add_entities(&hass, &shared, list(std::slice::from_ref(&sensor)));
        assert!(hass.states().get("sensor.pump_mode").is_some());
        // Now writable: a select, and the sensor goes with its last value.
        let mut select = sensor.clone();
        select["register"][0]["writable"] = json!(true);
        let buses = reconfigure(&hass, &shared, buses, list(&[select]));
        assert!(hass.states().get("select.pump_mode").is_some());
        assert!(hass.states().get("sensor.pump_mode").is_none());
        assert!(
            hass.entities()
                .filter(|e| e.entity_id.as_str() == "sensor.pump_mode")
                .is_empty()
        );
        assert_eq!(ours(&hass), 1);
        drop(buses);
    }

    #[test]
    fn a_rebuilt_device_keeps_its_ids_values_and_the_users_changes() {
        let hass = Hass::new(CoreConfig::default());
        enbygg_core::domains::setup(&hass);
        let shared = Weak::new();
        let meter = json!({"node": "Garage", "name": "Meter", "unit": 2,
        "register": [
            {"key": "power", "name": "Power", "register": 10, "unit": "W"},
            {"key": "volts", "name": "Voltage", "register": 11, "unit": "V"},
        ]});
        let mut buses = add_entities(&hass, &shared, list(std::slice::from_ref(&meter)));
        let report = json!({"devices": {"meter": {"online": true,
            "values": {"power": 450.0, "volts": 231.0}}}});
        apply_values(&hass, &mut buses, "garage", &json!({}), &report);
        assert_eq!(
            hass.states().get("sensor.meter_power").unwrap().state,
            "450"
        );
        // The user puts the voltage in a room.
        let patch = enbygg_core::registry::EntityPatch {
            area_id: Some(Some("garage".into())),
            ..Default::default()
        };
        hass.entities()
            .update("sensor.meter_voltage", patch)
            .unwrap();

        // A room for the device: rebuilt, but the values stay, not unavailable until one
        // changes.
        let mut roomed = meter.clone();
        roomed["room"] = json!("Garage");
        let buses = reconfigure(&hass, &shared, buses, list(std::slice::from_ref(&roomed)));
        assert_eq!(
            hass.states().get("sensor.meter_power").unwrap().state,
            "450"
        );
        // The power register gets a new key with the same name: the same entity id, not _2.
        let mut renamed = roomed.clone();
        renamed["register"][0]["key"] = json!("active_power");
        let buses = reconfigure(&hass, &shared, buses, list(std::slice::from_ref(&renamed)));
        assert!(hass.states().get("sensor.meter_power").is_some());
        assert!(hass.states().get("sensor.meter_power_2").is_none());
        // The voltage register goes: its entry stays, as the user changed it, and they can
        // delete it.
        let mut fewer = renamed.clone();
        fewer["register"] = json!([fewer["register"][0].clone()]);
        let buses = reconfigure(&hass, &shared, buses, list(std::slice::from_ref(&fewer)));
        let kept = hass.entities().get("sensor.meter_voltage").unwrap();
        assert_eq!(kept.area_id.as_deref(), Some("garage"));
        assert!(hass.remove_entity("sensor.meter_voltage").is_ok());
        // And a device taken out of the list keeps a changed entity too.
        hass.entities()
            .update(
                "sensor.meter_power",
                enbygg_core::registry::EntityPatch {
                    name: Some(Some("Main meter".into())),
                    ..Default::default()
                },
            )
            .unwrap();
        let buses = reconfigure(&hass, &shared, buses, Vec::new());
        assert!(buses.is_empty());
        assert_eq!(
            hass.entities()
                .get("sensor.meter_power")
                .and_then(|e| e.name),
            Some("Main meter".into())
        );
    }

    #[test]
    fn a_new_device_list_touches_only_the_devices_that_changed() {
        let hass = Hass::new(CoreConfig::default());
        enbygg_core::domains::setup(&hass);
        let shared = Weak::new();
        let vent =
            json!({"node": "StamPLC", "name": "Ventilation", "profile": "systemair-residential"});
        let meter = json!({"node": "Garage", "name": "Meter", "unit": 2,
            "register": [{"key": "power", "name": "Power", "register": 10, "unit": "W"}]});
        let mut buses = add_entities(&hass, &shared, list(&[vent.clone(), meter.clone()]));
        let total = ours(&hass);
        let vent_entities = buses[0].entities.len();
        assert_eq!(total, vent_entities + 1);
        // Mark both, to see which ones are kept rather than made again.
        for d in &mut buses {
            d.model_odd = true;
        }

        // Only the ventilation's parity changes: both kept, the node gets a new message.
        let before = bus_message(&buses.iter().collect::<Vec<_>>());
        let mut even = vent.clone();
        even["parity"] = json!("even");
        let buses = reconfigure(&hass, &shared, buses, list(&[meter.clone(), even.clone()]));
        assert!(buses.iter().all(|d| d.model_odd));
        assert_eq!(buses[1].cfg.parity, "even");
        let after = bus_message(&buses.iter().collect::<Vec<_>>());
        assert_ne!(before["hash"], after["hash"]);
        assert_eq!(ours(&hass), total);
        // Writes find their device by name, not by its place in the list.
        assert!(buses.iter().any(|d| d.cfg.key == "ventilation"));

        // The meter's registers change: it is made again, and its old entity goes.
        let mut meter2 = meter.clone();
        meter2["register"] = json!([{"key": "energy", "name": "Energy", "register": 20}]);
        let buses = reconfigure(&hass, &shared, buses, list(&[meter2, even.clone()]));
        assert!(!buses[0].model_odd);
        assert!(buses[1].model_odd);
        assert_eq!(ours(&hass), total);
        assert!(hass.states().get("sensor.meter_power").is_none());
        assert!(hass.states().get("sensor.meter_energy").is_some());

        // The meter leaves the config: its entities go, the ventilation's stay.
        let buses = reconfigure(&hass, &shared, buses, list(&[even]));
        assert_eq!(buses.len(), 1);
        assert_eq!(ours(&hass), vent_entities);
        assert!(hass.states().get("sensor.meter_energy").is_none());
    }
}
