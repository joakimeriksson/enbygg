//! The node's RS-485 bus: it polls Modbus RTU devices itself, with registers enbygg sends.
//!
//! enbygg sends a signed `bus` message: the serial settings and, for each device, its unit
//! address, how often to poll, and its registers resolved from a profile (the same profiles as
//! the Modbus plugin, [`enbygg_modbus::profile`]). The node reads them one request at a time (an
//! RS-485 bus has one master), sends the values that changed on `values`, writes a register when
//! enbygg or the node's own program asks, and keeps polling when the network is down.
//!
//! The firmware does the serial I/O: it opens the port as [`Output::BusOpen`] says, sends each
//! [`Output::BusSend`] frame and hands back what came back as [`Input::BusReply`] (empty when
//! nothing did before the timeout).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use enbygg_modbus::profile::{self, Block, Reading, RegisterDef, Resolved, Shape};
use enbygg_modbus::{Error as MbError, Request, Table, pdu, rtu};
use serde::Deserialize;
use serde_json::{Map, Value as Json, json};

/// Unanswered requests in a row before a device counts as offline.
const MAX_SILENT: u32 = 3;
const DEFAULT_POLL_MS: u64 = 10_000;
const DEFAULT_TIMEOUT_MS: u32 = 500;

/// The serial line's parity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Parity {
    #[default]
    None,
    Even,
    Odd,
}

/// The `bus` message from enbygg.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BusConfig {
    #[serde(default = "default_baud")]
    pub baud: u32,
    #[serde(default)]
    pub parity: Parity,
    #[serde(default = "default_stop_bits")]
    pub stop_bits: u8,
    /// How long to wait for an answer.
    #[serde(default = "default_timeout")]
    pub timeout_ms: u32,
    #[serde(default)]
    pub devices: Vec<DeviceConfig>,
    /// The SHA-256 of the message's other fields, as enbygg computed it.
    #[serde(default)]
    pub hash: String,
}

fn default_baud() -> u32 {
    9_600
}

fn default_stop_bits() -> u8 {
    1
}

fn default_timeout() -> u32 {
    DEFAULT_TIMEOUT_MS
}

/// One device on the bus.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceConfig {
    /// enbygg's name for it, in `values` and writes: `ventilation`.
    pub key: String,
    /// The Modbus unit address.
    pub unit: u8,
    #[serde(default = "default_poll")]
    pub poll_ms: u64,
    pub registers: Resolved,
    /// Register key → the enbygg entity it is, so the node's program can read and command it
    /// without the server: `fan_level` → `select.ventilation_fan_level`.
    #[serde(default)]
    pub entities: BTreeMap<String, String>,
}

fn default_poll() -> u64 {
    DEFAULT_POLL_MS
}

/// The keys of the identify registers, read with the others.
pub const MODEL_KEY: &str = "_model";
pub const VERSION_KEY: &str = "_version";

/// The domain an entity for `def` has in enbygg.
pub fn domain(def: &RegisterDef) -> &'static str {
    match def.shape() {
        Shape::Number | Shape::Text => "sensor",
        Shape::Binary => "binary_sensor",
        Shape::Select => "select",
        Shape::Switch => "switch",
    }
}

/// The entity state for a value from `values`: `on`/`off`, the number, or the named value. The
/// server and the node's program see the same text.
pub fn entity_state(def: &RegisterDef, value: &Json) -> Option<String> {
    Some(match (def.shape(), value) {
        (_, Json::Null) => return None,
        (Shape::Binary | Shape::Switch, v) => if v.as_bool()? { "on" } else { "off" }.to_string(),
        (Shape::Text | Shape::Select, v) => {
            let raw = v.as_i64()?.to_string();
            def.values.get(&raw).cloned().unwrap_or(raw)
        }
        (Shape::Number, v) => {
            let n = v.as_f64()?;
            if n.fract() == 0.0 && n.abs() < 1e15 {
                format!("{}", n as i64)
            } else {
                n.to_string()
            }
        }
    })
}

/// What to write for a command on a register's entity: a select's option or a switch's on/off.
/// `Err` says why not.
pub fn command_value(
    def: &RegisterDef,
    service: &str,
    data: &Map<String, Json>,
) -> Result<Json, String> {
    if !def.writable {
        return Err(format!("{} is read-only", def.key));
    }
    match (def.shape(), service) {
        (Shape::Select, "select_option") => {
            let option = data
                .get("option")
                .and_then(Json::as_str)
                .unwrap_or_default();
            def.options()
                .into_iter()
                .find(|(_, o)| o == option)
                .map(|(v, _)| json!(v))
                .ok_or_else(|| format!("`{option}` is not one of {}'s options", def.key))
        }
        (Shape::Switch, "turn_on") => Ok(json!(true)),
        (Shape::Switch, "turn_off") => Ok(json!(false)),
        (Shape::Switch, "toggle") => {
            Err("toggle needs the current state; use turn_on or turn_off".into())
        }
        _ => Err(format!("{service} does not fit {}", def.key)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Read {
        dev: usize,
        block: usize,
    },
    Write {
        dev: usize,
        reg: usize,
        raw: u16,
        on: bool,
    },
}

struct Device {
    cfg: DeviceConfig,
    /// The profile's registers, then the identify registers.
    regs: Vec<RegisterDef>,
    blocks: Vec<Block>,
    values: Vec<Json>,
    /// Blocks whose last read failed, so each failure is logged once.
    failing: BTreeSet<usize>,
    due_us: i64,
    silent: u32,
    online: Option<bool>,
}

pub(crate) struct Bus {
    pub config: BusConfig,
    devices: Vec<Device>,
    queue: VecDeque<Job>,
    pending: Option<Job>,
    /// Values changed since they were last sent.
    changed: bool,
}

/// What the bus asks of the node after a step.
#[derive(Default)]
pub(crate) struct Step {
    /// A frame for the firmware, and the length of a normal reply.
    pub send: Option<(Vec<u8>, usize)>,
    pub logs: Vec<(bool, String)>,
    /// Entity → new state, for the program.
    pub entities: Vec<(String, Option<String>)>,
}

impl Bus {
    pub fn new(config: BusConfig, now_us: i64) -> Result<Self, String> {
        if !matches!(config.baud, 1_200..=115_200) {
            return Err(format!(
                "{} baud is not a serial speed this node supports",
                config.baud
            ));
        }
        if !matches!(config.stop_bits, 1 | 2) {
            return Err("stop_bits must be 1 or 2".into());
        }
        let mut keys = BTreeSet::new();
        let mut devices = Vec::new();
        for cfg in &config.devices {
            if !keys.insert(cfg.key.clone()) {
                return Err(format!("the device `{}` is listed twice", cfg.key));
            }
            if !(1..=247).contains(&cfg.unit) {
                return Err(format!(
                    "{}: unit address {} is not 1–247",
                    cfg.key, cfg.unit
                ));
            }
            let r = &cfg.registers;
            profile::validate(&r.registers, r.offset).map_err(|e| format!("{}: {e}", cfg.key))?;
            let mut regs = r.registers.clone();
            if let Some(id) = &r.identify {
                regs.push(plain(MODEL_KEY, id.register, id.table));
                for (i, v) in id.version.iter().enumerate() {
                    regs.push(plain(&format!("{VERSION_KEY}{i}"), *v, id.table));
                }
            }
            let blocks = profile::plan(&regs, r.offset, r.max_block, r.max_gap);
            devices.push(Device {
                values: vec![Json::Null; regs.len()],
                regs,
                blocks,
                failing: BTreeSet::new(),
                due_us: now_us,
                silent: 0,
                online: None,
                cfg: cfg.clone(),
            });
        }
        Ok(Self {
            config,
            devices,
            queue: VecDeque::new(),
            pending: None,
            changed: true,
        })
    }

    /// When the bus next has work, if it is idle.
    pub fn next_deadline(&self) -> Option<i64> {
        if self.pending.is_some() || !self.queue.is_empty() {
            return None;
        }
        self.devices.iter().map(|d| d.due_us).min()
    }

    /// Start the next request, if the bus is free and one is due.
    pub fn pump(&mut self, now_us: i64, step: &mut Step) {
        if self.pending.is_some() {
            return;
        }
        if self.queue.is_empty() {
            for (i, d) in self.devices.iter_mut().enumerate() {
                if d.due_us <= now_us {
                    d.due_us = now_us + d.cfg.poll_ms.max(100) as i64 * 1_000;
                    for b in 0..d.blocks.len() {
                        self.queue.push_back(Job::Read { dev: i, block: b });
                    }
                }
            }
        }
        while let Some(job) = self.queue.pop_front() {
            match self.frame(job) {
                Ok(frame) => {
                    self.pending = Some(job);
                    step.send = Some(frame);
                    return;
                }
                Err(e) => step.logs.push((true, e)),
            }
        }
    }

    fn request(&self, job: Job) -> Option<(u8, Request<'static>)> {
        Some(match job {
            Job::Read { dev, block } => {
                let d = self.devices.get(dev)?;
                let b = d.blocks.get(block)?;
                (
                    d.cfg.unit,
                    Request::Read {
                        table: b.table,
                        address: b.address,
                        count: b.count,
                    },
                )
            }
            Job::Write { dev, reg, raw, on } => {
                let d = self.devices.get(dev)?;
                let def = d.regs.get(reg)?;
                let address = d.cfg.registers.address(def.register)?;
                let req = if def.table.table().is_bits() {
                    Request::WriteCoil { address, on }
                } else {
                    Request::WriteRegister {
                        address,
                        value: raw,
                    }
                };
                (d.cfg.unit, req)
            }
        })
    }

    fn frame(&self, job: Job) -> Result<(Vec<u8>, usize), String> {
        let (unit, req) = self.request(job).ok_or("the bus changed under a request")?;
        let mut buf = [0u8; rtu::MAX_FRAME];
        let n = rtu::encode_request(unit, &req, &mut buf).map_err(|e| e.to_string())?;
        Ok((buf[..n].to_vec(), 1 + req.response_len() + 2))
    }

    /// The answer to the pending request: the frame read, empty if none came.
    pub fn reply(&mut self, frame: &[u8], now_us: i64, step: &mut Step) {
        let Some(job) = self.pending.take() else {
            return;
        };
        let Some((unit, req)) = self.request(job) else {
            return;
        };
        let dev = match job {
            Job::Read { dev, .. } | Job::Write { dev, .. } => dev,
        };
        let result = if frame.is_empty() {
            Err(None)
        } else {
            rtu::parse(frame)
                .and_then(|(u, p)| {
                    if u == unit {
                        pdu::parse_response(&req, p)
                    } else {
                        Err(MbError::Mismatch)
                    }
                })
                .map_err(Some)
        };
        // Silence means the device is not there; anything else means it is.
        self.answered(
            dev,
            result.is_ok() || matches!(result, Err(Some(MbError::Exception(_)))),
            step,
        );
        match (job, result) {
            (Job::Read { dev, block }, Ok(r)) => {
                let Some(d) = self.devices.get_mut(dev) else {
                    return;
                };
                let Some(b) = d.blocks.get(block).cloned() else {
                    return;
                };
                if d.failing.remove(&block) {
                    step.logs.push((
                        false,
                        format!("{}: {} reads again", d.cfg.key, describe(&b)),
                    ));
                }
                for &m in &b.members {
                    let Some(def) = d.regs.get(m) else { continue };
                    let Some(address) = d.cfg.registers.address(def.register) else {
                        continue;
                    };
                    let v = match profile::reading(def, address, &b, &r) {
                        Some(Reading::On(on)) => json!(on),
                        Some(Reading::Number(n)) => json!(n),
                        Some(Reading::Raw(n)) => json!(n),
                        None => Json::Null,
                    };
                    set(d, m, v, &mut self.changed, step);
                }
            }
            (Job::Read { dev, block }, Err(e)) => {
                let Some(d) = self.devices.get_mut(dev) else {
                    return;
                };
                let Some(b) = d.blocks.get(block).cloned() else {
                    return;
                };
                if e.is_some() && d.failing.insert(block) {
                    let why = e.map(|e| e.to_string()).unwrap_or_default();
                    step.logs.push((
                        true,
                        format!("{}: reading {} failed: {why}", d.cfg.key, describe(&b)),
                    ));
                }
                if e.is_some() || d.online == Some(false) {
                    for &m in &b.members {
                        set(d, m, Json::Null, &mut self.changed, step);
                    }
                }
            }
            (Job::Write { dev, reg, .. }, Ok(_)) => {
                // Read it back at once.
                if let Some(d) = self.devices.get(dev)
                    && let Some(block) = d.blocks.iter().position(|b| b.members.contains(&reg))
                {
                    self.queue.push_front(Job::Read { dev, block });
                }
            }
            (Job::Write { dev, reg, .. }, Err(e)) => {
                if let Some(d) = self.devices.get(dev) {
                    let key = d.regs.get(reg).map(|r| r.key.as_str()).unwrap_or("?");
                    let why = e.map_or("no answer".to_string(), |e| e.to_string());
                    step.logs
                        .push((true, format!("{}: writing {key} failed: {why}", d.cfg.key)));
                }
            }
        }
        self.pump(now_us, step);
    }

    fn answered(&mut self, dev: usize, ok: bool, step: &mut Step) {
        let Some(d) = self.devices.get_mut(dev) else {
            return;
        };
        if ok {
            d.silent = 0;
            if d.online != Some(true) {
                d.online = Some(true);
                self.changed = true;
                step.logs
                    .push((false, format!("{}: unit {} answers", d.cfg.key, d.cfg.unit)));
            }
        } else {
            d.silent += 1;
            if d.silent >= MAX_SILENT && d.online != Some(false) {
                d.online = Some(false);
                self.changed = true;
                step.logs.push((
                    true,
                    format!(
                        "{}: unit {} does not answer at {} baud; check the wiring (A to A, B to \
                         B), the unit address and the speed",
                        d.cfg.key, d.cfg.unit, self.config.baud
                    ),
                ));
                for m in 0..d.values.len() {
                    set(d, m, Json::Null, &mut self.changed, step);
                }
            }
        }
    }

    /// Write a register: `value` is a select's raw value or a switch's `true`/`false`.
    pub fn write(
        &mut self,
        device: &str,
        key: &str,
        value: &Json,
        now_us: i64,
        step: &mut Step,
    ) -> Result<(), String> {
        let (dev, d) = self
            .devices
            .iter()
            .enumerate()
            .find(|(_, d)| d.cfg.key == device)
            .ok_or_else(|| format!("no device `{device}` on the bus"))?;
        let (reg, def) = d
            .regs
            .iter()
            .enumerate()
            .find(|(_, r)| r.key == key)
            .ok_or_else(|| format!("{device} has no register `{key}`"))?;
        if !def.writable {
            return Err(format!("{device}: {key} is read-only"));
        }
        let job = match def.shape() {
            Shape::Switch => {
                let on = value.as_bool().ok_or("a switch takes true or false")?;
                Job::Write {
                    dev,
                    reg,
                    raw: 0,
                    on: on != def.invert,
                }
            }
            Shape::Select => {
                let v = value.as_i64().ok_or("a select takes its raw value")?;
                if !def.options().iter().any(|(o, _)| *o == v) {
                    return Err(format!("{device}: {v} is not one of {key}'s values"));
                }
                let raw = u16::try_from(v)
                    .or_else(|_| i16::try_from(v).map(|v| v as u16))
                    .map_err(|_| format!("{v} does not fit a 16-bit register"))?;
                Job::Write {
                    dev,
                    reg,
                    raw,
                    on: false,
                }
            }
            _ => return Err(format!("{device}: {key} cannot be written")),
        };
        // A newer write to the same register replaces one still waiting.
        self.queue.retain(
            |j| !matches!(j, Job::Write { dev: d2, reg: r2, .. } if *d2 == dev && *r2 == reg),
        );
        self.queue.push_front(job);
        self.pump(now_us, step);
        Ok(())
    }

    /// A command from the program on an entity of the bus: `Some` if the entity is one.
    pub fn command(
        &mut self,
        entity: &str,
        service: &str,
        data: &Map<String, Json>,
        now_us: i64,
        step: &mut Step,
    ) -> Option<Result<(), String>> {
        let (device, key, def) = self.devices.iter().find_map(|d| {
            let key = d.cfg.entities.iter().find(|(_, e)| *e == entity)?.0;
            let def = d.regs.iter().find(|r| &r.key == key)?;
            Some((d.cfg.key.clone(), key.clone(), def.clone()))
        })?;
        Some(
            command_value(&def, service, data)
                .and_then(|v| self.write(&device, &key, &v, now_us, step)),
        )
    }

    /// Whether `entity` is one of the bus's.
    pub fn has_entity(&self, entity: &str) -> bool {
        self.devices
            .iter()
            .any(|d| d.cfg.entities.values().any(|e| e == entity))
    }

    /// The current state of every entity of the bus, for a newly loaded program.
    pub fn entity_states(&self) -> Vec<(String, Option<String>)> {
        let mut out = Vec::new();
        for d in &self.devices {
            for (m, def) in d.regs.iter().enumerate() {
                if let Some(e) = d.cfg.entities.get(&def.key) {
                    out.push((
                        e.clone(),
                        d.values.get(m).and_then(|v| entity_state(def, v)),
                    ));
                }
            }
        }
        out
    }

    /// The `values` message, if anything changed since the last one.
    pub fn take_values(&mut self) -> Option<Json> {
        if !std::mem::take(&mut self.changed) {
            return None;
        }
        Some(self.values())
    }

    pub fn values(&self) -> Json {
        let devices: Map<String, Json> = self
            .devices
            .iter()
            .map(|d| {
                let values: Map<String, Json> = d
                    .regs
                    .iter()
                    .zip(&d.values)
                    .map(|(r, v)| (r.key.clone(), v.clone()))
                    .collect();
                (
                    d.cfg.key.clone(),
                    json!({"online": d.online, "values": values}),
                )
            })
            .collect();
        json!({"hash": self.config.hash, "devices": devices})
    }
}

fn set(d: &mut Device, m: usize, v: Json, changed: &mut bool, step: &mut Step) {
    let Some(slot) = d.values.get_mut(m) else {
        return;
    };
    if *slot == v {
        return;
    }
    *slot = v;
    *changed = true;
    if let Some(def) = d.regs.get(m)
        && let Some(e) = d.cfg.entities.get(&def.key)
    {
        step.entities.push((e.clone(), entity_state(def, slot)));
    }
}

/// A plain 16-bit register, for the identify registers.
fn plain(key: &str, register: u16, table: profile::TableName) -> RegisterDef {
    RegisterDef {
        key: key.into(),
        name: key.into(),
        register,
        table,
        ty: profile::ValueType::U16,
        swap_words: false,
        scale: None,
        add: None,
        unit: None,
        device_class: None,
        state_class: None,
        precision: None,
        icon: None,
        values: BTreeMap::new(),
        bit: None,
        invert: false,
        writable: false,
        persistent: false,
        diagnostic: true,
    }
}

fn describe(b: &Block) -> String {
    let table = match b.table {
        Table::Coils => "coils",
        Table::DiscreteInputs => "discrete inputs",
        Table::Holding => "holding registers",
        Table::Input => "input registers",
    };
    let last = u32::from(b.address) + u32::from(b.count) - 1;
    format!("{table} {}–{last}", b.address)
}
