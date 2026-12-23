//! A PLC node: runs an enbygg PLC program on an ESP32 (or anything else), deployed and watched
//! over MQTT. See docs/design.md, "PLC programs on ESP32 nodes".
//!
//! This crate is the node's logic and does no I/O, like an enbygg plugin. The firmware feeds it
//! [`Input`]s (MQTT messages, pin changes, ticks) with the time, and carries out the
//! [`Output`]s it returns (publish, subscribe, set a pin, save to flash). It runs the same
//! compiler and engine as the server, so a program behaves the same on both.
//!
//! What a node guarantees, as a PLC should:
//! - its program and RETAIN values are saved, and it starts its program at power-on without the
//!   server;
//! - on a stop or a fault every output goes to its safe value;
//! - it only accepts programs and commands signed with its key, and only sends calls for
//!   entities its program declared.

pub mod bus;
pub mod protocol;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_bus;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use enbygg_rules::value::Value;
use enbygg_rules::{EntityValue, Options, Status, WallClock, compile_st};
use serde_json::{Map, Value as Json, json};

use bus::{Bus, BusConfig, Parity};
use protocol::{Refused, open, seal, sha256_hex, state_topic, topic};

/// How long a watch lasts unless renewed.
const WATCH_US: i64 = 60_000_000;
/// How often live values are sent while watched.
const MONITOR_US: i64 = 1_000_000;
/// How often status (scan counts) is sent, and RETAIN values are saved if they changed.
const STATUS_US: i64 = 60_000_000;
/// The largest program a node accepts.
const MAX_SOURCE: usize = 64 * 1024;

/// One physical input or output, as the firmware maps it.
#[derive(Clone, Debug, PartialEq)]
pub struct IoPoint {
    /// The direct address programs use: `%IX0.3`, `%QX0.1`, `%IW2`.
    pub addr: String,
    /// What it is, for people: "door contact".
    pub name: String,
    /// Where it is on the board, for people: "GPIO 4".
    pub pin: String,
    /// The value an output takes when the program stops or faults. Ignored for inputs.
    pub safe: f64,
}

impl IoPoint {
    pub fn new(addr: &str, name: &str, pin: &str) -> Self {
        Self {
            addr: addr.to_ascii_uppercase(),
            name: name.into(),
            pin: pin.into(),
            safe: 0.0,
        }
    }

    /// The safe value for an output.
    pub fn safe(mut self, value: f64) -> Self {
        self.safe = value;
        self
    }

    fn is_output(&self) -> bool {
        self.addr.starts_with("%Q")
    }

    fn is_bit(&self) -> bool {
        !self.addr.get(2..3).is_some_and(|c| c == "W")
    }

    /// The engine entity for this point, e.g. `io.ix0_3`.
    fn entity(&self) -> Option<String> {
        let ty =
            enbygg_rules::ast::TypeRef::Named(if self.is_bit() { "BOOL" } else { "INT" }.into());
        enbygg_rules::st::direct_entity(&self.addr, &ty).ok()
    }
}

/// What the firmware tells the node about itself.
#[derive(Clone, Debug)]
pub struct NodeConfig {
    /// A stable id, the MAC address in hex: `a0b1c2d3e4f5`.
    pub id: String,
    pub name: String,
    pub board: String,
    pub firmware: String,
    pub io: Vec<IoPoint>,
    /// The key programs and commands must be signed with. Without one the node accepts unsigned
    /// messages and says so in its status: for development only.
    pub key: Option<Vec<u8>>,
    /// The node's RS-485 port, for people ("PWR-485, GPIO 0/39/46"), if it has one: then
    /// enbygg may send it Modbus devices to poll ([`bus`]).
    pub bus: Option<String>,
}

/// What the node saved earlier (see [`Output::Save`]).
#[derive(Clone, Debug, Default)]
pub struct Stored {
    /// The `program` message last accepted.
    pub program: Option<Json>,
    /// RETAIN variables.
    pub retained: Option<Json>,
    /// The last counter accepted from the server.
    pub counter: u64,
    /// Where the node's own counter (for its calls) may start after a reboot.
    pub out_base: u64,
    /// The `bus` message last accepted.
    pub bus: Option<Json>,
}

/// How far the node's own counter may run before the next value is saved: the counter must
/// keep growing across reboots, or the server would take a rebooted node's calls for replays.
const OUT_BLOCK: u64 = 1000;

/// The time, as the firmware's clocks give it.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    /// A monotonic clock in microseconds (time since boot is fine).
    pub mono_us: i64,
    /// The local wall clock, for TOD and weekday comparisons. Midnight on a Monday until the
    /// node has the time.
    pub wall: WallClock,
}

/// Something that happened.
#[derive(Clone, Debug)]
pub enum Input {
    /// Connected to the MQTT broker (also after a reconnect).
    Connected,
    /// A message on a subscribed topic.
    Message { topic: String, payload: Vec<u8> },
    /// An input pin changed, or its first reading: 0 or 1 for bits, the reading for words.
    Pin { addr: String, value: f64 },
    /// The deadline from [`Node::next_deadline`] passed.
    Tick,
    /// What came back on the bus after a [`Output::BusSend`]: empty if nothing came before its
    /// timeout.
    BusReply { frame: Vec<u8> },
}

/// Something for the firmware to do.
#[derive(Clone, Debug, PartialEq)]
pub enum Output {
    Publish {
        topic: String,
        payload: Vec<u8>,
        retain: bool,
    },
    Subscribe(String),
    Unsubscribe(String),
    /// Drive an output: 0 or 1 for bits, the value for words.
    SetPin {
        addr: String,
        value: f64,
    },
    /// Keep `data` under `key` (`program`, `retained` or `counter`) in flash, for [`Stored`].
    Save {
        key: &'static str,
        data: Json,
    },
    Log {
        warn: bool,
        text: String,
    },
    /// Open (or reopen) the RS-485 port with these settings, 8 data bits.
    BusOpen {
        baud: u32,
        parity: Parity,
        stop_bits: u8,
    },
    /// Send `frame` on the bus, then read the answer: `reply_len` bytes for a normal reply, 5 for
    /// an exception (when the second byte has its top bit set), or what came by `timeout_ms`.
    /// Hand it back as [`Input::BusReply`] before sending anything else on the bus.
    BusSend {
        frame: Vec<u8>,
        reply_len: usize,
        timeout_ms: u32,
    },
}

/// The node's program, as deployed.
struct Deployed {
    name: String,
    hash: String,
    /// The entities it reads that enbygg provides (not `io.*`).
    reads: Vec<String>,
    /// Those it may command.
    writes: BTreeSet<String>,
    /// The message it came in, to start it again after a fault.
    message: Json,
}

pub struct Node {
    config: NodeConfig,
    engine: enbygg_rules::Engine,
    program: Option<Deployed>,
    /// Why the last program was refused or stopped, for status.
    error: Option<String>,
    running: bool,
    counter: u64,
    out_counter: u64,
    out_limit: u64,
    io: BTreeMap<String, IoPoint>,
    /// Current value of every output, so forcing and safe values only send changes.
    outputs: BTreeMap<String, f64>,
    /// Real input readings, kept while an input is forced.
    readings: BTreeMap<String, f64>,
    forced: BTreeMap<String, f64>,
    watch_until: i64,
    next_monitor: i64,
    next_status: i64,
    saved_retain: HashMap<String, Value>,
    started_us: i64,
    bus: Option<Bus>,
    /// Why the last `bus` message was refused, for status.
    bus_error: Option<String>,
    out: Vec<Output>,
}

impl Node {
    /// Start a node: outputs to their safe values, then the saved program, if any. `inputs` are
    /// the first readings of the input pins, `(address, value)`: as on any PLC, the program's
    /// first scan sees real inputs, so read them all before starting the node.
    pub fn new(
        config: NodeConfig,
        stored: Stored,
        inputs: &[(&str, f64)],
        clock: Clock,
    ) -> (Self, Vec<Output>) {
        let io = config
            .io
            .iter()
            .map(|p| (p.addr.clone(), p.clone()))
            .collect();
        let mut engine = enbygg_rules::Engine::new();
        engine.set_full_output_image(true);
        let mut node = Node {
            engine,
            program: None,
            error: None,
            running: false,
            counter: stored.counter,
            out_counter: stored.out_base,
            out_limit: stored.out_base,
            io,
            outputs: BTreeMap::new(),
            readings: BTreeMap::new(),
            forced: BTreeMap::new(),
            watch_until: 0,
            next_monitor: 0,
            next_status: clock.mono_us + STATUS_US,
            saved_retain: HashMap::new(),
            started_us: clock.mono_us,
            bus: None,
            bus_error: None,
            out: Vec::new(),
            config,
        };
        node.reserve_counters();
        node.safe_outputs();
        for (addr, value) in inputs {
            node.readings.insert(addr.to_ascii_uppercase(), *value);
        }
        let retained = stored
            .retained
            .as_ref()
            .map(retained_from_json)
            .unwrap_or_default();
        node.saved_retain = retained.clone();
        node.engine.set_retained(retained);
        if let Some(b) = stored.bus
            && let Err(e) = node.install_bus(&b, clock)
        {
            node.log(true, format!("the saved bus settings do not work: {e}"));
            node.bus_error = Some(e);
        }
        if let Some(p) = stored.program
            && let Err(e) = node.install(&p, clock, false)
        {
            node.log(true, format!("the saved program does not start: {e}"));
            node.error = Some(e);
        }
        node.scan(clock);
        let out = std::mem::take(&mut node.out);
        (node, out)
    }

    /// The last will to register with the broker: status `offline`, retained.
    pub fn last_will(&self) -> (String, Vec<u8>) {
        (
            topic(&self.config.id, "status"),
            json!({"state": "offline"}).to_string().into_bytes(),
        )
    }

    /// When to deliver the next [`Input::Tick`], on the monotonic clock.
    pub fn next_deadline(&self) -> i64 {
        let mut t = self.next_status;
        if let Some(d) = self.engine.next_deadline().filter(|_| self.running) {
            t = t.min(d);
        }
        if self.watch_until > 0 {
            t = t.min(self.next_monitor);
        }
        if let Some(d) = self.bus.as_ref().and_then(Bus::next_deadline) {
            t = t.min(d);
        }
        t
    }

    pub fn handle(&mut self, input: Input, clock: Clock) -> Vec<Output> {
        match input {
            Input::Connected => self.connected(),
            Input::Message { topic, payload } => self.message(&topic, &payload, clock),
            Input::Pin { addr, value } => {
                let addr = addr.to_ascii_uppercase();
                self.readings.insert(addr.clone(), value);
                if !self.forced.contains_key(&addr) {
                    self.feed_input(&addr, value);
                }
            }
            Input::Tick => {}
            Input::BusReply { frame } => {
                if let Some(bus) = self.bus.as_mut() {
                    let mut step = bus::Step::default();
                    bus.reply(&frame, clock.mono_us, &mut step);
                    self.bus_step(step);
                }
            }
        }
        if let Some(bus) = self.bus.as_mut() {
            let mut step = bus::Step::default();
            bus.pump(clock.mono_us, &mut step);
            self.bus_step(step);
        }
        self.scan(clock);
        self.periodic(clock);
        std::mem::take(&mut self.out)
    }

    fn connected(&mut self) {
        let id = self.config.id.clone();
        let hello = json!({
            "protocol": protocol::VERSION,
            "name": self.config.name,
            "board": self.config.board,
            "firmware": self.config.firmware,
            "engine": env!("CARGO_PKG_VERSION"),
            "secured": self.config.key.is_some(),
            "bus": self.config.bus,
            "io": self.config.io.iter().map(|p| json!({
                "addr": p.addr, "name": p.name, "pin": p.pin,
                "output": p.is_output(), "safe": p.safe,
            })).collect::<Vec<_>>(),
        });
        self.publish(&topic(&id, "hello"), hello.to_string().into_bytes(), true);
        self.out.push(Output::Subscribe(topic(&id, "program")));
        self.out.push(Output::Subscribe(topic(&id, "cmd")));
        if self.config.bus.is_some() {
            self.out.push(Output::Subscribe(topic(&id, "bus")));
        }
        if let Some(values) = self.bus.as_ref().map(Bus::values) {
            self.publish(&topic(&id, "values"), values.to_string().into_bytes(), true);
        }
        let reads: Vec<String> = self.remote_reads();
        for e in reads {
            self.out.push(Output::Subscribe(state_topic(&e)));
        }
        self.publish_status();
    }

    fn message(&mut self, t: &str, payload: &[u8], clock: Clock) {
        let id = self.config.id.clone();
        if let Some(entity) = t
            .strip_prefix(protocol::STATE_PREFIX)
            .and_then(|r| r.strip_prefix('/'))
        {
            if self
                .program
                .as_ref()
                .is_some_and(|p| p.reads.iter().any(|e| e == entity))
                && !self.bus.as_ref().is_some_and(|b| b.has_entity(entity))
            {
                let value = serde_json::from_slice::<Json>(payload).ok().and_then(|s| {
                    Some(EntityValue {
                        state: s["state"].as_str()?.to_string(),
                        attributes: Arc::new(
                            s["attributes"].as_object().cloned().unwrap_or_default(),
                        ),
                    })
                });
                self.engine.set_entity(entity, value);
            }
            return;
        }
        let program = t == topic(&id, "program");
        let bus = t == topic(&id, "bus");
        if !program && !bus && t != topic(&id, "cmd") {
            return;
        }
        if payload.is_empty() {
            return; // a cleared retained program
        }
        let msg = match open(self.config.key.as_deref(), self.counter, payload) {
            Ok((counter, msg)) => {
                self.counter = counter;
                self.out.push(Output::Save {
                    key: "counter",
                    data: json!(counter),
                });
                msg
            }
            // A node that kept its program sees the retained message again at every reconnect.
            Err(Refused::Replayed) if program && self.is_current(payload) => return,
            Err(Refused::Replayed) if bus && self.is_current_bus(payload) => return,
            Err(e) => {
                self.log(true, format!("refused a message on {t}: {e}"));
                if program {
                    self.ack(None, Some(e.to_string()));
                }
                return;
            }
        };
        if bus {
            match self.install_bus(&msg, clock) {
                Ok(()) => {
                    self.bus_error = None;
                    self.out.push(Output::Save {
                        key: "bus",
                        data: msg,
                    });
                }
                Err(e) => {
                    self.log(true, format!("refused the bus settings: {e}"));
                    self.bus_error = Some(e);
                }
            }
            self.publish_status();
        } else if program {
            let hash = msg["hash"].as_str().map(str::to_string);
            match self.install(&msg, clock, true) {
                Ok(()) => {
                    self.out.push(Output::Save {
                        key: "program",
                        data: msg,
                    });
                    self.ack(hash, None);
                }
                Err(e) => {
                    self.log(true, format!("refused a program: {e}"));
                    self.ack(hash, Some(e));
                }
            }
            self.publish_status();
        } else {
            self.command(&msg, clock);
        }
    }

    /// Whether a retained program message is the one already running.
    fn is_current(&self, payload: &[u8]) -> bool {
        let Ok(env) = serde_json::from_slice::<Json>(payload) else {
            return false;
        };
        let hash = env["m"]
            .as_str()
            .and_then(|m| serde_json::from_str::<Json>(m).ok())
            .and_then(|m| m["hash"].as_str().map(str::to_string));
        hash.is_some() && hash.as_deref() == self.program.as_ref().map(|p| p.hash.as_str())
    }

    /// Whether a retained `bus` message is the one in use.
    fn is_current_bus(&self, payload: &[u8]) -> bool {
        let Ok(env) = serde_json::from_slice::<Json>(payload) else {
            return false;
        };
        let hash = env["m"]
            .as_str()
            .and_then(|m| serde_json::from_str::<Json>(m).ok())
            .and_then(|m| m["hash"].as_str().map(str::to_string));
        hash.is_some() && hash.as_deref() == self.bus.as_ref().map(|b| b.config.hash.as_str())
    }

    /// Start polling the devices of a `bus` message. One without devices stops the bus.
    fn install_bus(&mut self, msg: &Json, clock: Clock) -> Result<(), String> {
        if self.config.bus.is_none() {
            return Err("this node has no RS-485 port".into());
        }
        let config: BusConfig = serde_json::from_value(msg.clone()).map_err(|e| e.to_string())?;
        let old_entities: Vec<String> = self
            .bus
            .as_ref()
            .map(|b| b.entity_states().into_iter().map(|(e, _)| e).collect())
            .unwrap_or_default();
        if config.devices.is_empty() {
            self.bus = None;
            self.log(false, "the bus is off: no devices".into());
        } else {
            let bus = Bus::new(config.clone(), clock.mono_us)?;
            self.out.push(Output::BusOpen {
                baud: config.baud,
                parity: config.parity,
                stop_bits: config.stop_bits,
            });
            let names: Vec<String> = config
                .devices
                .iter()
                .map(|d| format!("{} (unit {})", d.key, d.unit))
                .collect();
            self.log(
                false,
                format!("polling {} at {} baud", names.join(", "), config.baud),
            );
            self.bus = Some(bus);
        }
        // Entities that moved between the bus and the server: subscribe or not, feed locally.
        let reads = self
            .program
            .as_ref()
            .map(|p| p.reads.clone())
            .unwrap_or_default();
        for e in &reads {
            let local = self.bus.as_ref().is_some_and(|b| b.has_entity(e));
            let was = old_entities.contains(e);
            if local && !was {
                self.out.push(Output::Unsubscribe(state_topic(e)));
            } else if !local && was {
                self.out.push(Output::Subscribe(state_topic(e)));
            }
        }
        self.feed_bus_entities();
        Ok(())
    }

    /// The entities the program reads that come from the server, not from the bus.
    fn remote_reads(&self) -> Vec<String> {
        self.program
            .iter()
            .flat_map(|p| p.reads.clone())
            .filter(|e| !self.bus.as_ref().is_some_and(|b| b.has_entity(e)))
            .collect()
    }

    /// Give the program the bus's current values.
    fn feed_bus_entities(&mut self) {
        let states = self
            .bus
            .as_ref()
            .map(Bus::entity_states)
            .unwrap_or_default();
        self.feed_entities(states);
    }

    fn feed_entities(&mut self, states: Vec<(String, Option<String>)>) {
        for (e, state) in states {
            if self.program.as_ref().is_some_and(|p| p.reads.contains(&e)) {
                self.engine.set_entity(
                    &e,
                    state.map(|state| EntityValue {
                        state,
                        ..Default::default()
                    }),
                );
            }
        }
    }

    /// Carry out what the bus asked for.
    fn bus_step(&mut self, step: bus::Step) {
        for (warn, text) in step.logs {
            self.log(warn, format!("bus: {text}"));
        }
        if let Some((frame, reply_len)) = step.send {
            let timeout_ms = self.bus.as_ref().map_or(500, |b| b.config.timeout_ms);
            self.out.push(Output::BusSend {
                frame,
                reply_len,
                timeout_ms,
            });
        }
        self.feed_entities(step.entities);
        // Values go out when a round of reads is done, not after every read.
        let idle = self
            .bus
            .as_ref()
            .is_some_and(|b| b.next_deadline().is_some());
        if idle && let Some(values) = self.bus.as_mut().and_then(Bus::take_values) {
            let t = topic(&self.config.id, "values");
            self.publish(&t, values.to_string().into_bytes(), true);
        }
    }

    /// Compile and start a program message: `{name, source, hash}`.
    fn install(&mut self, msg: &Json, clock: Clock, swap: bool) -> Result<(), String> {
        let name = msg["name"].as_str().unwrap_or("program").to_string();
        let source = msg["source"].as_str().ok_or("the program has no source")?;
        if source.len() > MAX_SOURCE {
            return Err(format!(
                "the program is larger than {} KiB",
                MAX_SOURCE / 1024
            ));
        }
        let hash = sha256_hex(source.as_bytes());
        if msg["hash"].as_str() != Some(hash.as_str()) {
            return Err("the program's hash does not match its source".into());
        }
        let unit = compile_st(source, &Options::default()).map_err(|e| e.to_string())?;
        let (inputs, outputs) = unit.entities();
        for e in inputs.iter().chain(&outputs) {
            if let Some(io) = e.strip_prefix("io.") {
                let point = self.io.values().find(|p| p.entity().as_deref() == Some(e));
                let wants_output = outputs.contains(e);
                match point {
                    None => return Err(format!("this node has no {}", address(io))),
                    Some(p) if wants_output && !p.is_output() => {
                        return Err(format!("{} is an input: a program cannot write it", p.addr));
                    }
                    _ => {}
                }
            }
        }
        if swap {
            self.save_retained(true);
        }
        let old_reads = self
            .program
            .as_ref()
            .map(|p| p.reads.clone())
            .unwrap_or_default();
        // The same name is an online change (timers keep running); another replaces the
        // program, and RETAIN values with the same names carry over.
        let retained = self.engine.retained();
        for old in self.engine.unit_names().into_iter().filter(|n| *n != name) {
            self.engine.remove(&old);
        }
        self.engine.set_retained(retained);
        self.engine.load(&name, unit, clock.mono_us);
        let reads: Vec<String> = inputs
            .into_iter()
            .filter(|e| !e.starts_with("io."))
            .collect();
        let local = |e: &String| self.bus.as_ref().is_some_and(|b| b.has_entity(e));
        let mut subs = Vec::new();
        for e in old_reads.iter().filter(|e| !reads.contains(e) && !local(e)) {
            subs.push(Output::Unsubscribe(state_topic(e)));
        }
        for e in reads.iter().filter(|e| !old_reads.contains(e) && !local(e)) {
            subs.push(Output::Subscribe(state_topic(e)));
        }
        self.out.extend(subs);
        // The engine learns the inputs' current readings again.
        let points: Vec<(String, f64)> = self
            .io
            .values()
            .filter(|p| !p.is_output())
            .filter_map(|p| {
                let v = self.forced.get(&p.addr).or(self.readings.get(&p.addr))?;
                Some((p.addr.clone(), *v))
            })
            .collect();
        for (addr, v) in points {
            self.feed_input(&addr, v);
        }
        self.program = Some(Deployed {
            name,
            hash,
            reads,
            writes: outputs.into_iter().collect(),
            message: msg.clone(),
        });
        self.error = None;
        self.running = true;
        self.feed_bus_entities();
        self.log(false, format!("running {}", self.describe_program()));
        Ok(())
    }

    fn command(&mut self, msg: &Json, clock: Clock) {
        match msg["cmd"].as_str().unwrap_or_default() {
            "stop" => {
                if self.running {
                    self.running = false;
                    self.safe_outputs();
                    self.save_retained(true);
                    self.log(false, "stopped".into());
                }
            }
            "run" => {
                if !self.running && self.program.is_some() {
                    // Faulted programs restart when their unit is loaded again.
                    let faulted = self
                        .engine
                        .instances()
                        .iter()
                        .any(|i| matches!(i.status, Status::Faulted(_)));
                    if faulted
                        && let Some(p) = self.program.as_ref().map(|p| p.message.clone())
                        && let Err(e) = self.install(&p, clock, false)
                    {
                        self.log(true, format!("cannot start the program again: {e}"));
                        return;
                    }
                    self.running = true;
                    self.error = None;
                    // The outputs went to their safe values meanwhile: write them all again.
                    self.engine.rewrite_outputs(clock.mono_us);
                    self.log(false, "running again".into());
                }
            }
            "trigger" => {
                for i in self.engine.instances() {
                    self.engine.trigger(&i.key);
                }
            }
            "watch" => {
                self.watch_until = clock.mono_us + WATCH_US;
                self.next_monitor = clock.mono_us;
            }
            "unwatch" => self.watch_until = 0,
            "write" => {
                let path = msg["var"].as_str().unwrap_or_default();
                if let Err(e) = self.engine.write_var(path, &msg["value"]) {
                    self.log(true, format!("cannot write {path}: {e}"));
                }
            }
            "force" => {
                let addr = msg["addr"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                let Some(value) = msg["value"]
                    .as_f64()
                    .or(msg["value"].as_bool().map(f64::from))
                else {
                    return;
                };
                let Some(point) = self.io.get(&addr).cloned() else {
                    self.log(
                        true,
                        format!("cannot force {addr}: this node has no such address"),
                    );
                    return;
                };
                self.forced.insert(addr.clone(), value);
                if point.is_output() {
                    self.set_pin(&addr, value);
                } else {
                    self.feed_input(&addr, value);
                }
                self.log(true, format!("{addr} forced to {value}"));
            }
            "release" => {
                let addr = msg["addr"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                if self.forced.remove(&addr).is_some() {
                    if let Some(v) = self.readings.get(&addr).copied() {
                        self.feed_input(&addr, v);
                    }
                    self.log(false, format!("{addr} released"));
                }
            }
            "bus_write" => {
                let (device, key) = (
                    msg["device"].as_str().unwrap_or_default(),
                    msg["key"].as_str().unwrap_or_default(),
                );
                let mut step = bus::Step::default();
                let result = match self.bus.as_mut() {
                    Some(bus) => bus.write(device, key, &msg["value"], clock.mono_us, &mut step),
                    None => Err("this node polls no bus".into()),
                };
                self.bus_step(step);
                match result {
                    Ok(()) => self.log(
                        false,
                        format!("bus: writing {device} {key} = {}", msg["value"]),
                    ),
                    Err(e) => self.log(true, format!("bus: {e}")),
                }
                return;
            }
            other => self.log(true, format!("unknown command `{other}`")),
        }
        self.publish_status();
    }

    /// Run the engine if anything is due, and carry out its commands.
    fn scan(&mut self, clock: Clock) {
        if !self.running {
            return;
        }
        let due = self.engine.has_pending()
            || self
                .engine
                .next_deadline()
                .is_some_and(|d| d <= clock.mono_us);
        if !due {
            return;
        }
        let commands = self.engine.run(clock.mono_us, clock.wall, clock.mono_us);
        for c in commands {
            let r = c.request;
            let entity = r.entity_id.clone().unwrap_or_default();
            if r.domain == "io" {
                let Some(point) = self
                    .io
                    .values()
                    .find(|p| p.entity().as_deref() == Some(&entity))
                    .cloned()
                else {
                    continue;
                };
                let value = match r.service.as_str() {
                    "turn_on" => 1.0,
                    "turn_off" => 0.0,
                    _ => r.data.get("value").and_then(Json::as_f64).unwrap_or(0.0),
                };
                if !self.forced.contains_key(&point.addr) {
                    self.set_pin(&point.addr, value);
                }
                // A program that reads its own output sees what it wrote.
                self.engine
                    .set_entity(&entity, Some(io_value(&point, value)));
            } else if let Some(bus) = self.bus.as_mut()
                && bus.has_entity(&entity)
            {
                let mut step = bus::Step::default();
                let data = r.data.clone();
                if let Some(Err(e)) =
                    bus.command(&entity, &r.service, &data, clock.mono_us, &mut step)
                {
                    self.log(true, format!("bus: {entity}: {e}"));
                }
                self.bus_step(step);
            } else if self
                .program
                .as_ref()
                .is_some_and(|p| p.writes.contains(&entity))
            {
                let call = json!({
                    "domain": r.domain, "service": r.service,
                    "entity_id": r.entity_id, "data": r.data,
                });
                self.out_counter += 1;
                if self.out_counter >= self.out_limit {
                    self.reserve_counters();
                }
                let payload = seal(self.config.key.as_deref(), self.out_counter, &call);
                self.publish(&topic(&self.config.id.clone(), "call"), payload, false);
            }
        }
        let faulted = self
            .engine
            .instances()
            .into_iter()
            .find_map(|i| match i.status {
                Status::Faulted(f) => Some(format!("{}: {f}", i.name)),
                _ => None,
            });
        if let Some(fault) = faulted {
            self.running = false;
            self.safe_outputs();
            self.log(true, format!("stopped by a fault: {fault}"));
            self.error = Some(fault);
            self.publish_status();
        }
    }

    fn periodic(&mut self, clock: Clock) {
        if self.watch_until > 0 {
            if clock.mono_us >= self.watch_until {
                self.watch_until = 0;
            } else if clock.mono_us >= self.next_monitor {
                self.next_monitor = clock.mono_us + MONITOR_US;
                let monitor = json!({
                    "program": self.engine.monitor_at(clock.mono_us),
                    "io": self.io.values().map(|p| {
                        let v = if p.is_output() { self.outputs.get(&p.addr) } else {
                            self.forced.get(&p.addr).or(self.readings.get(&p.addr))
                        };
                        (p.addr.clone(), json!({"value": v, "forced": self.forced.contains_key(&p.addr)}))
                    }).collect::<Map<_, _>>(),
                });
                self.publish(
                    &topic(&self.config.id.clone(), "monitor"),
                    monitor.to_string().into_bytes(),
                    false,
                );
            }
        }
        if clock.mono_us >= self.next_status {
            self.next_status = clock.mono_us + STATUS_US;
            self.save_retained(false);
            self.publish_status_at(clock);
        }
    }

    fn publish_status(&mut self) {
        self.publish_status_inner(None);
    }

    fn publish_status_at(&mut self, clock: Clock) {
        self.publish_status_inner(Some((clock.mono_us - self.started_us) / 1_000_000));
    }

    fn publish_status_inner(&mut self, uptime_s: Option<i64>) {
        let instances = self.engine.instances();
        let state = match (&self.program, self.running) {
            (None, _) => "no_program",
            (Some(_), true) => "running",
            (Some(_), false) if self.error.is_some() => "faulted",
            (Some(_), false) => "stopped",
        };
        let mut status = json!({
            "state": state,
            "program": self.program.as_ref().map(|p| json!({"name": p.name, "hash": p.hash})),
            "scans": instances.iter().map(|i| i.scans).sum::<u64>(),
            "overruns": instances.iter().map(|i| i.overruns).sum::<u64>(),
            "error": self.error,
            "forced": self.forced.keys().collect::<Vec<_>>(),
            "secured": self.config.key.is_some(),
        });
        if self.config.bus.is_some() {
            status["bus"] = json!({
                "hash": self.bus.as_ref().map(|b| b.config.hash.clone()),
                "error": self.bus_error,
            });
        }
        if let Some(up) = uptime_s {
            status["uptime_s"] = json!(up);
        }
        self.publish(
            &topic(&self.config.id.clone(), "status"),
            status.to_string().into_bytes(),
            true,
        );
    }

    fn ack(&mut self, hash: Option<String>, error: Option<String>) {
        let ack = json!({"hash": hash, "ok": error.is_none(), "error": error});
        self.publish(
            &topic(&self.config.id.clone(), "ack"),
            ack.to_string().into_bytes(),
            false,
        );
    }

    /// Save where the counter may start next time, before using the values up to it.
    fn reserve_counters(&mut self) {
        self.out_limit = self.out_counter.max(self.out_limit) + OUT_BLOCK;
        self.out.push(Output::Save {
            key: "out_base",
            data: json!(self.out_limit),
        });
    }

    fn feed_input(&mut self, addr: &str, value: f64) {
        let Some(point) = self.io.get(addr).cloned() else {
            return;
        };
        if point.is_output() {
            return;
        }
        if let Some(entity) = point.entity() {
            self.engine
                .set_entity(&entity, Some(io_value(&point, value)));
        }
    }

    fn set_pin(&mut self, addr: &str, value: f64) {
        if self.outputs.get(addr) != Some(&value) {
            self.outputs.insert(addr.to_string(), value);
            self.out.push(Output::SetPin {
                addr: addr.to_string(),
                value,
            });
        }
    }

    /// Every output to its safe value, except forced ones.
    fn safe_outputs(&mut self) {
        let outs: Vec<(String, f64)> = self
            .io
            .values()
            .filter(|p| p.is_output() && !self.forced.contains_key(&p.addr))
            .map(|p| (p.addr.clone(), p.safe))
            .collect();
        for (addr, v) in outs {
            self.set_pin(&addr, v);
            if let Some(p) = self.io.get(&addr).cloned()
                && let Some(e) = p.entity()
            {
                self.engine.set_entity(&e, Some(io_value(&p, v)));
            }
        }
    }

    fn save_retained(&mut self, force: bool) {
        let now = self.engine.retained();
        if now == self.saved_retain && !force {
            return;
        }
        if now != self.saved_retain {
            let data: Map<String, Json> =
                now.iter().map(|(k, v)| (k.clone(), v.to_json())).collect();
            self.out.push(Output::Save {
                key: "retained",
                data: Json::Object(data),
            });
            self.saved_retain = now;
        }
    }

    fn publish(&mut self, topic: &str, payload: Vec<u8>, retain: bool) {
        self.out.push(Output::Publish {
            topic: topic.to_string(),
            payload,
            retain,
        });
    }

    fn log(&mut self, warn: bool, text: String) {
        self.out.push(Output::Log { warn, text });
    }

    fn describe_program(&self) -> String {
        match &self.program {
            Some(p) => format!("{} ({})", p.name, &p.hash[..p.hash.len().min(8)]),
            None => "no program".into(),
        }
    }
}

/// An input or output value as the engine reads it: `on`/`off` for bits, the number for words.
fn io_value(point: &IoPoint, value: f64) -> EntityValue {
    let state = if point.is_bit() {
        if value != 0.0 { "on" } else { "off" }.to_string()
    } else if value.fract() == 0.0 {
        format!("{}", value as i64)
    } else {
        value.to_string()
    };
    EntityValue {
        state,
        ..Default::default()
    }
}

/// `ix0_3` back to `%IX0.3`, for messages.
fn address(io: &str) -> String {
    format!("%{}", io.to_ascii_uppercase().replace('_', "."))
}

fn retained_from_json(data: &Json) -> HashMap<String, Value> {
    let Some(map) = data.as_object() else {
        return HashMap::new();
    };
    map.iter()
        .filter_map(|(k, v)| {
            let value = match v {
                Json::Bool(b) => Value::Bool(*b),
                Json::Number(n) if n.is_i64() => Value::Int(n.as_i64()?),
                Json::Number(n) => Value::Real(n.as_f64()?),
                Json::String(s) => Value::Str(Arc::from(s.as_str())),
                _ => return None,
            };
            Some((k.clone(), value))
        })
        .collect()
}
