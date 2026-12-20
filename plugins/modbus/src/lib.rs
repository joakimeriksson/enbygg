//! Modbus TCP devices, described by profiles.
//!
//! Reads a device's registers on a schedule and turns them into entities: numbers become
//! sensors, registers with named values become text sensors (or selects, when writable), bits
//! become binary sensors and writable coils become switches. RS-485 (Modbus RTU) devices are
//! reached through a Modbus TCP gateway: a cheap serial-to-Ethernet adapter, or an ESP32.
//!
//! ```toml
//! [[plugin]]
//! use = "modbus"
//! host = "192.168.1.70"       # the device, or the RS-485 gateway
//! # port = 502
//! # unit = 1                  # the Modbus unit address behind the gateway
//! profile = "systemair-residential"
//! # name = "Ventilation"      # device name (default: the profile's model)
//! # room = "Pannrum"
//! # poll = 10                 # seconds between reads
//! # read_only = true          # never write, whatever the profile allows
//! # offset = 0                # override how the manual numbers registers
//!
//! # Without a profile, or on top of one: the same fields as a profile's registers.
//! # [[plugin.register]]
//! # key = "flow_temperature"
//! # name = "Flow temperature"
//! # register = 40008
//! # type = "i16"
//! # scale = 0.1
//! # unit = "°C"
//! ```
//!
//! Reads are sent one at a time (an RS-485 bus has one master, and gateways mix up parallel
//! requests). A failing read makes only its own entities unavailable, with one log line; three
//! unanswered requests in a row reconnect. Writes go before the next read and are read back.

pub mod profile;

use std::collections::{BTreeSet, VecDeque};

use enbygg_modbus::{Error as MbError, Exception, Request, Response, Table, tcp};
use enbygg_plugin::entity::{self, DeviceDesc, EntityDesc, StateClass};
use enbygg_plugin::{Command, Ctx, Event, Manifest, Plugin, config_str};
use serde_json::Value as Json;

use profile::{Block, Profile, RegisterDef, Shape};

const CONN: u32 = 1;
const T_POLL: u32 = 1;
const T_TIMEOUT: u32 = 2;
const T_RECONNECT: u32 = 3;
const DEFAULT_POLL_MS: u64 = 10_000;
const DEFAULT_TIMEOUT_MS: u64 = 2_000;
const MAX_BACKOFF_MS: u64 = 60_000;
/// Unanswered requests in a row before the connection is assumed dead.
const MAX_SILENT: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Req {
    Read {
        table: Table,
        address: u16,
        count: u16,
    },
    WriteRegister {
        address: u16,
        value: u16,
    },
    WriteCoil {
        address: u16,
        on: bool,
    },
}

impl Req {
    fn request(self) -> Request<'static> {
        match self {
            Req::Read {
                table,
                address,
                count,
            } => Request::Read {
                table,
                address,
                count,
            },
            Req::WriteRegister { address, value } => Request::WriteRegister { address, value },
            Req::WriteCoil { address, on } => Request::WriteCoil { address, on },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Job {
    Identify,
    Version(usize),
    Block(usize),
    Write { key: String, req: Req, shown: Json },
}

struct Pending {
    transaction: u16,
    job: Job,
    req: Req,
}

#[derive(Default)]
pub struct Modbus {
    host: String,
    port: u16,
    unit: u8,
    poll_ms: u64,
    timeout_ms: u64,
    read_only: bool,
    allow_persistent: bool,
    offset: i32,
    profile: Option<Profile>,
    registers: Vec<RegisterDef>,
    blocks: Vec<Block>,
    device_name: Option<String>,
    room: Option<String>,
    model: Option<String>,
    version: Vec<u16>,
    added: bool,
    connected: bool,
    stopped: bool,
    buf: Vec<u8>,
    transaction: u16,
    pending: Option<Pending>,
    queue: VecDeque<Job>,
    /// Blocks whose last read failed, so each failure is logged once.
    failing: BTreeSet<usize>,
    /// Registers that showed a value their profile doesn't name (logged once).
    odd_values: BTreeSet<usize>,
    silent: u32,
    /// The unit behind the gateway doesn't answer at all (logged once, not per read).
    unit_down: bool,
    backoff_ms: u64,
    cycles: u64,
}

impl Plugin for Modbus {
    fn manifest() -> Manifest {
        Manifest::new("modbus", "Modbus", env!("CARGO_PKG_VERSION"))
            .description("Modbus TCP devices and RS-485 devices behind a Modbus TCP gateway")
            .network("{host}:{port}")
            .network("{host}:502")
            .domains(&["sensor", "binary_sensor", "select", "switch"])
            .config("host", true, "the device's or gateway's address")
            .config("port", false, "its TCP port (default 502)")
            .config("unit", false, "the Modbus unit address (default 1)")
            .config(
                "profile",
                false,
                "a built-in device profile, e.g. systemair-residential",
            )
            .config("register", false, "registers to read, like a profile's")
            .config("name", false, "the device's name")
            .config("room", false, "the room it is in")
            .config("poll", false, "seconds between reads (default 10)")
            .config(
                "timeout_ms",
                false,
                "how long to wait for an answer (default 2000)",
            )
            .config("offset", false, "protocol address = register + offset")
            .config("read_only", false, "never write to the device")
            .config(
                "allow_persistent_writes",
                false,
                "allow writes the device saves to its EEPROM",
            )
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        if self.stopped {
            return;
        }
        match event {
            Event::Start { config, .. } => {
                if let Err(e) = self.configure(&config) {
                    self.stopped = true;
                    ctx.fail(e);
                    return;
                }
                self.backoff_ms = 1_000;
                ctx.connect(CONN, &self.host, self.port, None);
            }
            Event::Connected { .. } => {
                self.connected = true;
                self.silent = 0;
                self.buf.clear();
                self.pending = None;
                self.queue.clear();
                ctx.info(format!(
                    "connected to {}:{}, unit {}",
                    self.host, self.port, self.unit
                ));
                if self.added {
                    self.queue_cycle();
                } else if self.identify().is_some() {
                    self.queue.push_back(Job::Identify);
                } else {
                    self.add_entities(ctx);
                    self.queue_cycle();
                }
                self.pump(ctx);
            }
            Event::Received { data, .. } => {
                self.buf.extend_from_slice(&data);
                self.drain(ctx);
            }
            Event::Closed { error, .. } => {
                let why = error.map_or("closed by the device".to_string(), |e| e.message);
                self.lost(ctx, &why);
            }
            Event::Timer { id: T_RECONNECT } => {
                ctx.connect(CONN, &self.host, self.port, None);
            }
            Event::Timer { id: T_POLL } => {
                if self.connected {
                    self.queue_cycle();
                    self.pump(ctx);
                }
            }
            Event::Timer { id: T_TIMEOUT } => self.timed_out(ctx),
            Event::Command { entity, command } => self.command(&entity, &command, ctx),
            _ => {}
        }
    }
}

impl Modbus {
    fn configure(&mut self, config: &Json) -> Result<(), String> {
        let host = config_str(config, "host")
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
            .ok_or("set `host` to the address of the device or its Modbus TCP gateway")?;
        self.host = host;
        self.port =
            number(config, "port", 1, 65_535)?.unwrap_or(u64::from(tcp::DEFAULT_PORT)) as u16;
        self.unit = number(config, "unit", 0, 255)?.unwrap_or(1) as u8;
        self.poll_ms = number(config, "poll", 1, 86_400)?.map_or(DEFAULT_POLL_MS, |s| s * 1_000);
        self.timeout_ms = number(config, "timeout_ms", 100, 60_000)?.unwrap_or(DEFAULT_TIMEOUT_MS);
        self.read_only = flag(config, "read_only")?;
        self.allow_persistent = flag(config, "allow_persistent_writes")?;
        self.device_name = config_str(config, "name").filter(|s| !s.trim().is_empty());
        self.room = config_str(config, "room").filter(|s| !s.trim().is_empty());

        let mut registers = Vec::new();
        let (mut max_block, mut max_gap) = (32, 4);
        if let Some(name) = config_str(config, "profile") {
            let text = profile::builtin(&name).ok_or_else(|| {
                format!(
                    "no built-in profile `{name}`; the profiles are: {}",
                    profile::builtin_names()
                )
            })?;
            let p = profile::parse(text).map_err(|e| format!("profile `{name}`: {e}"))?;
            self.offset = p.offset;
            max_block = p.max_block;
            max_gap = p.max_gap;
            registers = p.registers.clone();
            self.profile = Some(p);
        }
        if let Some(extra) = config.get("register") {
            let extra: Vec<RegisterDef> =
                serde_json::from_value(extra.clone()).map_err(|e| format!("`register`: {e}"))?;
            // A register with a profile's key replaces the profile's; duplicates within the
            // config are left for `validate` to report.
            let keys: std::collections::BTreeSet<String> =
                extra.iter().map(|r| r.key.clone()).collect();
            registers.retain(|p: &RegisterDef| !keys.contains(&p.key));
            registers.extend(extra);
        }
        if let Some(o) = config.get("offset") {
            self.offset = o
                .as_i64()
                .and_then(|o| i32::try_from(o).ok())
                .filter(|o| (-1_000..=1_000).contains(o))
                .ok_or(format!("`offset` must be a small whole number, not {o}"))?;
        }
        if registers.is_empty() {
            return Err(format!(
                "nothing to read: set `profile` (one of: {}) or list `[[plugin.register]]`s",
                profile::builtin_names()
            ));
        }
        profile::validate(&registers, self.offset)?;
        if !self.allow_persistent
            && let Some(r) = registers.iter().find(|r| r.writable && r.persistent)
        {
            return Err(format!(
                "`{}` is writable, but the device saves every write to its EEPROM, which wears \
                 out; set `allow_persistent_writes = true` to allow it, or drop `writable`",
                r.key
            ));
        }
        self.blocks = profile::plan(&registers, self.offset, max_block, max_gap);
        self.registers = registers;
        Ok(())
    }

    fn identify(&self) -> Option<&profile::Identify> {
        self.profile.as_ref()?.identify.as_ref()
    }

    fn address(&self, register: u16) -> Option<u16> {
        u16::try_from(i64::from(register) + i64::from(self.offset)).ok()
    }

    fn queue_cycle(&mut self) {
        for i in 0..self.blocks.len() {
            if !self.queue.contains(&Job::Block(i)) {
                self.queue.push_back(Job::Block(i));
            }
        }
    }

    /// Send the next job if nothing is waiting for an answer.
    fn pump(&mut self, ctx: &mut Ctx) {
        while self.pending.is_none() && self.connected {
            let Some(job) = self.queue.pop_front() else {
                if self.added {
                    self.cycles += 1;
                    ctx.timer(T_POLL, self.poll_ms);
                }
                return;
            };
            let req = match &job {
                Job::Identify => {
                    let Some((id, address)) = self
                        .identify()
                        .map(|i| (i.table, i.register))
                        .and_then(|(t, r)| Some((t, self.address(r)?)))
                    else {
                        continue;
                    };
                    Req::Read {
                        table: id.table(),
                        address,
                        count: 1,
                    }
                }
                Job::Version(i) => {
                    let Some(address) = self
                        .identify()
                        .and_then(|id| id.version.get(*i).copied())
                        .and_then(|r| self.address(r))
                    else {
                        continue;
                    };
                    Req::Read {
                        table: Table::Holding,
                        address,
                        count: 1,
                    }
                }
                Job::Block(i) => {
                    let Some(b) = self.blocks.get(*i) else {
                        continue;
                    };
                    Req::Read {
                        table: b.table,
                        address: b.address,
                        count: b.count,
                    }
                }
                Job::Write { req, .. } => *req,
            };
            self.send(job, req, ctx);
        }
    }

    fn send(&mut self, job: Job, req: Req, ctx: &mut Ctx) {
        self.transaction = self.transaction.wrapping_add(1);
        let mut frame = [0u8; tcp::MAX_FRAME];
        match tcp::encode_request(self.transaction, self.unit, &req.request(), &mut frame) {
            Ok(n) => {
                ctx.send(CONN, frame[..n].to_vec());
                ctx.timer(T_TIMEOUT, self.timeout_ms);
                self.pending = Some(Pending {
                    transaction: self.transaction,
                    job,
                    req,
                });
            }
            Err(e) => ctx.warn(format!("could not encode a request: {e}")),
        }
    }

    fn drain(&mut self, ctx: &mut Ctx) {
        loop {
            let n = match tcp::frame_len(&self.buf) {
                None => return,
                Some(Err(e)) => {
                    ctx.warn(format!(
                        "the device sent something that isn't Modbus TCP ({e})"
                    ));
                    ctx.close(CONN);
                    self.lost(ctx, "not Modbus TCP");
                    return;
                }
                Some(Ok(n)) if self.buf.len() < n => return,
                Some(Ok(n)) => n,
            };
            let frame: Vec<u8> = self.buf.drain(..n).collect();
            let Ok(f) = tcp::parse(&frame) else { continue };
            let Some(p) = self.pending.take_if(|p| p.transaction == f.transaction) else {
                // A late answer to a request that already timed out.
                continue;
            };
            ctx.cancel_timer(T_TIMEOUT);
            self.silent = 0;
            let result = enbygg_modbus::pdu::parse_response(&p.req.request(), f.pdu);
            self.answered(p.job, result, ctx);
            self.pump(ctx);
        }
    }

    fn answered(&mut self, job: Job, result: Result<Response<'_>, MbError>, ctx: &mut Ctx) {
        match job {
            Job::Identify => {
                let id = self.identify().cloned();
                let mut versions = false;
                match (result, id) {
                    (Ok(Response::Registers(w)), Some(id)) => {
                        let v = w.get(0).unwrap_or(0);
                        match id.values.get(&v.to_string()) {
                            Some(model) => {
                                self.model = Some(model.clone());
                                ctx.info(format!("the device says it is a {model}"));
                            }
                            None if !id.values.is_empty() => ctx.warn(format!(
                                "the model register says {v}, which the profile doesn't know: \
                                 is this the right profile, and the right `offset`?"
                            )),
                            None => {}
                        }
                        for i in 0..id.version.len() {
                            self.queue.push_back(Job::Version(i));
                            versions = true;
                        }
                    }
                    (Err(e), _) if unit_silent(&e) => self.unit_silent(&e, ctx),
                    (Err(e), _) => ctx.warn(format!(
                        "could not read the model register: {}",
                        explain(&e)
                    )),
                    _ => {}
                }
                if !versions {
                    self.add_entities(ctx);
                    self.queue_cycle();
                }
            }
            Job::Version(i) => {
                if let Ok(Response::Registers(w)) = result {
                    self.version.push(w.get(0).unwrap_or(0));
                }
                let last = self.identify().map_or(0, |id| id.version.len());
                if i + 1 >= last {
                    self.add_entities(ctx);
                    self.queue_cycle();
                }
            }
            Job::Block(i) => match result {
                Ok(r) => {
                    if self.unit_down {
                        self.unit_down = false;
                        ctx.info(format!("unit {} answers again", self.unit));
                    }
                    if self.failing.remove(&i) {
                        ctx.info(format!("{} reads again", self.describe_block(i)));
                    }
                    self.publish_block(i, &r, ctx);
                }
                Err(e) => {
                    if unit_silent(&e) {
                        self.unit_silent(&e, ctx);
                        self.failing.insert(i);
                    } else if self.failing.insert(i) {
                        ctx.warn(format!("{}: {}", self.describe_block(i), explain(&e)));
                    }
                    let members = self
                        .blocks
                        .get(i)
                        .map(|b| b.members.clone())
                        .unwrap_or_default();
                    for m in members {
                        if let Some(r) = self.registers.get(m) {
                            ctx.unavailable(&r.key);
                        }
                    }
                }
            },
            Job::Write { key, shown, .. } => match result {
                Ok(_) => {
                    ctx.info(format!("wrote {key} = {shown}"));
                    // Read it back first, so the entity shows what the device took.
                    if let Some(b) = self.block_of(&key)
                        && !self.queue.contains(&Job::Block(b))
                    {
                        self.queue.push_front(Job::Block(b));
                    }
                }
                Err(e) => ctx.warn(format!("could not write {key} = {shown}: {}", explain(&e))),
            },
        }
    }

    fn describe_block(&self, i: usize) -> String {
        let Some(b) = self.blocks.get(i) else {
            return "a read".into();
        };
        let names: Vec<&str> = b
            .members
            .iter()
            .filter_map(|m| self.registers.get(*m).map(|r| r.key.as_str()))
            .take(3)
            .collect();
        let more = if b.members.len() > 3 { ", …" } else { "" };
        format!(
            "reading {} {}–{} ({}{more})",
            table_name(b.table),
            b.address,
            u32::from(b.address) + u32::from(b.count) - 1,
            names.join(", ")
        )
    }

    fn block_of(&self, key: &str) -> Option<usize> {
        let idx = self.registers.iter().position(|r| r.key == key)?;
        self.blocks.iter().position(|b| b.members.contains(&idx))
    }

    fn publish_block(&mut self, i: usize, r: &Response<'_>, ctx: &mut Ctx) {
        let Some(b) = self.blocks.get(i).cloned() else {
            return;
        };
        for m in b.members {
            let Some(def) = self.registers.get(m) else {
                continue;
            };
            let Some(at) = self
                .address(def.register)
                .and_then(|a| a.checked_sub(b.address).map(usize::from))
            else {
                continue;
            };
            match r {
                Response::Bits(bits) => {
                    if let Some(on) = bits.get(at) {
                        ctx.set_on(&def.key, Some(on != def.invert));
                    }
                }
                Response::Registers(words) => {
                    let w: Vec<u16> = (at..at + usize::from(def.ty.words()))
                        .filter_map(|j| words.get(j))
                        .collect();
                    if let Some(bit) = def.bit {
                        if let Some(v) = w.first() {
                            ctx.set_on(&def.key, Some(((v >> bit) & 1 == 1) != def.invert));
                        }
                        continue;
                    }
                    let Some(raw) = def.raw(&w) else { continue };
                    match def.shape() {
                        Shape::Text | Shape::Select => {
                            let key = (raw as i64).to_string();
                            let text = match def.values.get(&key) {
                                Some(t) => t.clone(),
                                None => {
                                    if self.odd_values.insert(m) {
                                        ctx.warn(format!(
                                            "{} is {key}, which the profile doesn't name",
                                            def.key
                                        ));
                                    }
                                    key
                                }
                            };
                            ctx.set_text(&def.key, Some(text));
                        }
                        _ => ctx.set_number(&def.key, Some(def.scaled(raw))),
                    }
                }
                Response::Written => {}
            }
        }
    }

    fn add_entities(&mut self, ctx: &mut Ctx) {
        if self.added {
            return;
        }
        self.added = true;
        let p = self.profile.as_ref();
        let name = self
            .device_name
            .clone()
            .or_else(|| {
                let maker = p.and_then(|p| p.manufacturer.clone());
                let model = self
                    .model
                    .clone()
                    .or_else(|| p.and_then(|p| p.model.clone()));
                match (maker, model) {
                    (Some(a), Some(b)) => Some(format!("{a} {b}")),
                    (a, b) => a.or(b),
                }
            })
            .unwrap_or_else(|| format!("Modbus {}", self.host));
        let mut device = DeviceDesc::new(&format!("unit-{}", self.unit), &name);
        if let Some(m) = p.and_then(|p| p.manufacturer.as_deref()) {
            device = device.manufacturer(m);
        }
        if let Some(m) = self.model.as_deref().or(p.and_then(|p| p.model.as_deref())) {
            device = device.model(m);
        }
        if !self.version.is_empty() {
            let v: Vec<String> = self.version.iter().map(u16::to_string).collect();
            device = device.sw_version(&v.join("."));
        }
        if let Some(r) = &self.room {
            device = device.room(r);
        }
        for def in &self.registers {
            // "Ventilation" + "Fan level" → "Ventilation fan level": ids and rules stay clear
            // with several devices.
            let mut def = def.clone();
            def.name = format!("{name} {}", lower_first(&def.name));
            ctx.add_entity(entity_for(&def, &device));
        }
        ctx.info(format!(
            "{name}: {} entities in {} reads every {} s",
            self.registers.len(),
            self.blocks.len(),
            self.poll_ms / 1_000
        ));
    }

    fn command(&mut self, key: &str, command: &Command, ctx: &mut Ctx) {
        let Some(def) = self.registers.iter().find(|r| r.key == key).cloned() else {
            return;
        };
        if self.read_only {
            ctx.warn(format!("{key}: not written, the plugin is `read_only`"));
            return;
        }
        if !def.writable {
            ctx.warn(format!("{key}: the profile does not allow writing it"));
            return;
        }
        let Some(address) = self.address(def.register) else {
            return;
        };
        let (req, shown) = match (def.shape(), command) {
            (Shape::Select, Command::SelectOption { option }) => {
                let Some((value, _)) = def.options().into_iter().find(|(_, o)| o == option) else {
                    ctx.warn(format!("{key}: `{option}` is not one of its options"));
                    return;
                };
                let Ok(value) =
                    u16::try_from(value).or_else(|_| i16::try_from(value).map(|v| v as u16))
                else {
                    ctx.warn(format!("{key}: {value} does not fit a 16-bit register"));
                    return;
                };
                (
                    Req::WriteRegister { address, value },
                    Json::String(option.clone()),
                )
            }
            (Shape::Switch, Command::TurnOn { .. }) => (
                Req::WriteCoil {
                    address,
                    on: !def.invert,
                },
                Json::Bool(true),
            ),
            (Shape::Switch, Command::TurnOff { .. }) => (
                Req::WriteCoil {
                    address,
                    on: def.invert,
                },
                Json::Bool(false),
            ),
            _ => {
                ctx.warn(format!("{key}: that command doesn't fit this entity"));
                return;
            }
        };
        if !self.connected {
            ctx.warn(format!("{key}: not connected to the device; not written"));
            return;
        }
        self.queue
            .retain(|j| !matches!(j, Job::Write { key: k, .. } if k == key));
        self.queue.push_front(Job::Write {
            key: key.to_string(),
            req,
            shown,
        });
        self.pump(ctx);
    }

    fn timed_out(&mut self, ctx: &mut Ctx) {
        let Some(p) = self.pending.take() else {
            return;
        };
        self.silent += 1;
        self.answered(p.job, Err(MbError::Exception(Exception(NO_ANSWER))), ctx);
        if self.silent >= MAX_SILENT {
            ctx.warn(format!(
                "{} requests in a row went unanswered; reconnecting",
                self.silent
            ));
            ctx.close(CONN);
            self.lost(ctx, "no answers");
            return;
        }
        self.pump(ctx);
    }

    fn unit_silent(&mut self, e: &MbError, ctx: &mut Ctx) {
        if !self.unit_down {
            self.unit_down = true;
            let why = match e {
                MbError::Exception(Exception(NO_ANSWER)) => format!(
                    "no answer within {} ms (check the unit address, and the gateway's baud \
                     rate and parity)",
                    self.timeout_ms
                ),
                other => explain(other),
            };
            ctx.warn(format!("unit {} does not answer: {why}", self.unit));
        }
    }

    fn lost(&mut self, ctx: &mut Ctx, why: &str) {
        let was = self.connected;
        self.connected = false;
        self.unit_down = false;
        self.pending = None;
        self.queue.clear();
        ctx.cancel_timer(T_TIMEOUT);
        ctx.cancel_timer(T_POLL);
        if self.added {
            ctx.all_unavailable();
        }
        if was {
            ctx.warn(format!("lost {}:{} ({why})", self.host, self.port));
            self.backoff_ms = 1_000;
        } else {
            ctx.debug(format!(
                "could not reach {}:{} ({why})",
                self.host, self.port
            ));
        }
        ctx.timer(T_RECONNECT, self.backoff_ms);
        self.backoff_ms = (self.backoff_ms * 2).min(MAX_BACKOFF_MS);
    }
}

fn entity_for(def: &RegisterDef, device: &DeviceDesc) -> EntityDesc {
    let mut e = match def.shape() {
        Shape::Switch => entity::switch(&def.key, &def.name),
        Shape::Binary => entity::binary_sensor(&def.key, &def.name, def.device_class.as_deref()),
        Shape::Select => {
            let options = def.options();
            let names: Vec<&str> = options.iter().map(|(_, o)| o.as_str()).collect();
            entity::select(&def.key, &def.name, &names)
        }
        Shape::Text => entity::sensor(&def.key, &def.name),
        Shape::Number => {
            let mut s =
                entity::sensor(&def.key, &def.name).state_class(match def.state_class.as_deref() {
                    Some("total") => StateClass::Total,
                    Some("total_increasing") => StateClass::TotalIncreasing,
                    _ => StateClass::Measurement,
                });
            if let Some(u) = &def.unit {
                s = s.unit(u);
            }
            if let Some(c) = &def.device_class {
                s = s.device_class(c);
            }
            if let Some(p) = def.precision {
                s = s.precision(p);
            }
            s
        }
    };
    e = e.device(device.clone());
    if let Some(i) = &def.icon {
        e = e.icon(i);
    }
    if def.diagnostic {
        e = e.diagnostic();
    }
    e
}

/// "Fan level" → "fan level", but "CO2 level" and "PM2.5" stay as they are.
fn lower_first(s: &str) -> String {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(a), Some(b)) if a.is_uppercase() && !b.is_uppercase() && !b.is_ascii_digit() => {
            a.to_lowercase().chain(s.chars().skip(1)).collect()
        }
        _ => s.to_string(),
    }
}

/// Not a real exception code: marks a request that timed out.
const NO_ANSWER: u8 = 0xFF;

/// Errors that mean the unit itself is unreachable, not that one read is wrong.
fn unit_silent(e: &MbError) -> bool {
    matches!(
        e,
        MbError::Exception(x) if *x == Exception::GATEWAY_TARGET_FAILED
            || *x == Exception::GATEWAY_PATH_UNAVAILABLE
            || x.0 == NO_ANSWER
    )
}

fn table_name(t: Table) -> &'static str {
    match t {
        Table::Coils => "coils",
        Table::DiscreteInputs => "discrete inputs",
        Table::Holding => "holding registers",
        Table::Input => "input registers",
    }
}

fn explain(e: &MbError) -> String {
    match e {
        MbError::Exception(Exception(NO_ANSWER)) => "no answer".into(),
        MbError::Exception(x) if *x == Exception::ILLEGAL_DATA_ADDRESS => format!(
            "{} — is this the right profile, and the right `offset`?",
            x.describe()
        ),
        MbError::Exception(x) => x.describe().into(),
        other => other.to_string(),
    }
}

fn number(config: &Json, key: &str, min: u64, max: u64) -> Result<Option<u64>, String> {
    match config.get(key) {
        None => Ok(None),
        Some(v) => match v.as_u64() {
            Some(n) if (min..=max).contains(&n) => Ok(Some(n)),
            _ => Err(format!(
                "`{key}` must be a whole number from {min} to {max}, not {v}"
            )),
        },
    }
}

fn flag(config: &Json, key: &str) -> Result<bool, String> {
    match config.get(key) {
        None => Ok(false),
        Some(Json::Bool(b)) => Ok(*b),
        Some(v) => Err(format!("`{key}` must be true or false, not {v}")),
    }
}

enbygg_plugin::export!(Modbus);

#[cfg(test)]
mod tests;
