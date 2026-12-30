//! Z-Wave: devices through a Z-Wave USB stick, with enbygg's own Z-Wave implementation
//! ([`enbygg_zwave`]); no Z-Wave JS, no Node.js.
//!
//! ```toml
//! [[plugin]]
//! use = "zwave"
//! serial = "/dev/serial/by-id/usb-0658_0200-if00"   # the stick
//! # host = "192.168.1.5"   # or a stick behind a serial-to-TCP bridge (ser2net), and its port
//! # port = 4001
//! ```
//!
//! The stick is the network's controller. On start the plugin reads its home ID and the nodes
//! it knows, then learns each node: its device class and command classes (the node information
//! frame), its manufacturer, its endpoints, and puts the controller in its lifeline so it
//! reports changes. What it learned is saved, so a restart does not have to wait for sleeping
//! devices to wake up. Sleeping (battery) devices are learned and polled when they wake up;
//! commands for them wait until then.
//!
//! Entities appear with the first value a device reports: switches, dimmers (lights), sensors
//! (temperature, humidity, light, power, …), meters (energy, power, voltage, current, gas,
//! water), batteries and binary sensors (motion, door, water, smoke, tamper). A node that stops
//! answering is unavailable until it answers again.
//!
//! Devices are added and removed with the stick's "Z-Wave pairing" select: "add a device" or
//! "remove a device" listens for 60 s for a device's pairing button. While it listens, nothing
//! else is sent. An added device is read at once, a sleeping one too (it stays awake a while
//! after), and its wake-ups are sent to the stick.
//!
//! Not yet: security (S0, S2: devices included securely are not readable), configuration
//! parameters, thermostats, covers and locks.
//!
//! The link to the stick: one request at a time; each frame is acknowledged; a NAK, a CAN (the
//! stick was sending) or no ACK within 1.6 s sends it again, up to 3 times. A command to a node
//! is done when the stick reports the transmission's result.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use enbygg_plugin::entity::{self, Command, DeviceDesc, EntityDesc, EntityState, StateClass};
use enbygg_plugin::{Ctx, Event, Manifest, NetError, Plugin, config_str};
use enbygg_zwave::api::{self, Step, TxStatus, Unsolicited, func};
use enbygg_zwave::cc::{self, Report, id};
use enbygg_zwave::frame::{self, Frame, Kind, Parsed, Parser};
use serde_json::{Value, json};

const CONN: u32 = 1;
const T_ACK: u32 = 1;
const T_REPLY: u32 = 2;
const T_RECONNECT: u32 = 3;
const T_RETRY: u32 = 4;
const T_PAIRING: u32 = 5;
/// A frame from the stick began but its rest hasn't come.
const T_RX: u32 = 6;
/// How long the stick listens for a device to add or remove.
const PAIRING_MS: u64 = 60_000;
/// The entity that adds and removes devices, and its options.
const PAIRING: &str = "pairing";
const OFF: &str = "off";
const ADD: &str = "add a device";
const REMOVE: &str = "remove a device";
const ACK_MS: u64 = 1_600;
const RESPONSE_MS: u64 = 10_000;
/// SendData to a node that is gone: the stick tries routes for a while before it gives up.
const CALLBACK_MS: u64 = 65_000;
const NODE_INFO_MS: u64 = 10_000;
/// After a Get: how long to wait for the node's report before the next command. A node busy
/// answering loses what it is sent meanwhile.
const REPORT_MS: u64 = 3_000;
const ATTEMPTS: u8 = 3;
/// Manufacturer Specific Gets without an answer before a node's entities stop waiting for its
/// name.
const MANUFACTURER_TRIES: u8 = 2;
const BAUD: u32 = 115_200;
const MAX_BACKOFF_MS: u64 = 60_000;
/// Commands kept for a sleeping node until it wakes up.
const MAX_PENDING: usize = 32;

/// Something to ask the stick.
#[derive(Debug, Clone, PartialEq)]
enum Job {
    Version,
    HomeId,
    Nodes,
    ProtocolInfo(u8),
    /// RequestNodeInfo: the answer comes as a node information frame.
    NodeInfo(u8),
    /// SendData: a command to a node.
    Send {
        node: u8,
        cmd: Vec<u8>,
    },
    /// AddNodeToNetwork (`adding`) or RemoveNodeFromNetwork, in `mode`; its steps carry a
    /// callback ID if `callback`. The stick does not answer it, only reports the steps.
    Pairing {
        adding: bool,
        mode: u8,
        callback: bool,
    },
}

impl Job {
    fn func(&self) -> u8 {
        match self {
            Job::Version => func::GET_VERSION,
            Job::HomeId => func::MEMORY_GET_ID,
            Job::Nodes => func::GET_INIT_DATA,
            Job::ProtocolInfo(_) => func::GET_NODE_PROTOCOL_INFO,
            Job::NodeInfo(_) => func::REQUEST_NODE_INFO,
            Job::Send { .. } => func::SEND_DATA,
            Job::Pairing { adding: true, .. } => func::ADD_NODE_TO_NETWORK,
            Job::Pairing { adding: false, .. } => func::REMOVE_NODE_FROM_NETWORK,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    Ack,
    Response,
    /// SendData: waiting for the transmission result with this callback ID.
    Callback(u8),
    /// RequestNodeInfo: waiting for the node information frame.
    NodeInfo,
    /// A Get was delivered: waiting for the node's report.
    Report(u8),
}

#[derive(Debug, Clone)]
struct InFlight {
    job: Job,
    bytes: Vec<u8>,
    attempts: u8,
    stage: Stage,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Endpoint {
    generic: u8,
    specific: u8,
    ccs: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
struct Node {
    listening: bool,
    generic: u8,
    specific: u8,
    /// Supported command classes, from the node information frame.
    ccs: Vec<u8>,
    /// The node information frame was read.
    known: bool,
    /// The controller is in its lifeline: the node confirmed the Association Set.
    lifeline: bool,
    manufacturer: Option<(u16, u16, u16)>,
    /// Manufacturer Specific Gets that went unanswered.
    manufacturer_tries: u8,
    /// Multi Channel endpoints; `None` until the device said how many it has.
    endpoints: Option<BTreeMap<u8, Endpoint>>,
    /// A sleeping node that is awake now (it sent a Wake Up Notification).
    awake: bool,
    /// Commands (already addressed to their endpoint) for when a sleeping node wakes up.
    pending: Vec<Vec<u8>>,
    /// The last command to it failed: its entities are unavailable.
    failed: bool,
}

impl Node {
    fn has(&self, cc: u8) -> bool {
        self.ccs.contains(&cc)
    }

    fn endpoint_ccs(&self, ep: u8) -> &[u8] {
        if ep == 0 {
            return &self.ccs;
        }
        self.endpoints
            .as_ref()
            .and_then(|e| e.get(&ep))
            .map_or(&[], |e| e.ccs.as_slice())
    }
}

#[derive(Debug, Default, PartialEq)]
enum Link {
    #[default]
    Down,
    Up,
    Stopped,
}

#[derive(Default)]
pub struct Zwave {
    serial: Option<String>,
    tcp: Option<(String, u16)>,
    link: Link,
    parser: Parser,
    queue: VecDeque<Job>,
    in_flight: Option<InFlight>,
    callback: u8,
    home: Option<u32>,
    /// The stick's own node ID.
    own: u8,
    nodes: BTreeMap<u8, Node>,
    /// Entities added, by key.
    added: BTreeSet<String>,
    backoff_ms: u64,
    lost: bool,
    /// The saved node data, until the home ID confirms it is this network's.
    cached: Option<Value>,
    /// The stick is adding (`Some(true)`) or removing a device.
    pairing: Option<bool>,
    /// The node being added or removed, once the stick names it.
    pairing_node: u8,
    /// Nodes just added, with the node information that came with them: they are read at once,
    /// awake or not.
    fresh: BTreeMap<u8, (u8, u8, Vec<u8>)>,
}

impl Plugin for Zwave {
    fn manifest() -> Manifest {
        Manifest::new("zwave", "Z-Wave", env!("CARGO_PKG_VERSION"))
            .description("Z-Wave devices through a Z-Wave USB stick, without Z-Wave JS")
            .serial("{serial}")
            .network("{host}:{port=4001}")
            .domains(&["switch", "light", "sensor", "binary_sensor", "select"])
            .config(
                "serial",
                false,
                "the Z-Wave stick's serial port, e.g. /dev/serial/by-id/usb-0658_0200-if00",
            )
            .config(
                "host",
                false,
                "instead of `serial`: a serial-to-TCP bridge (ser2net) the stick is behind",
            )
            .config("port", false, "the bridge's TCP port (default 4001)")
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        if self.link == Link::Stopped {
            return;
        }
        match event {
            Event::Start { config, stored } => self.start(&config, stored, ctx),
            Event::Connected { conn: CONN, .. } => self.connected(ctx),
            Event::Received { conn: CONN, data } => self.received(&data, ctx),
            Event::Closed { conn: CONN, error } => self.closed(error, ctx),
            Event::Timer { id: T_RECONNECT } => self.connect(ctx),
            Event::Timer { id: T_ACK } => self.no_ack(ctx),
            Event::Timer { id: T_RETRY } => self.resend(ctx),
            Event::Timer { id: T_REPLY } => self.no_reply(ctx),
            Event::Timer { id: T_RX } => {
                let parsed = self.parser.timed_out();
                ctx.debug("Z-Wave: dropped a frame from the stick that never ended");
                self.parsed(parsed, ctx);
            }
            Event::Timer { id: T_PAIRING } => {
                if self.pairing.is_some() {
                    ctx.info("Z-Wave: no device was found; stopped listening");
                    self.stop_pairing(ctx);
                }
            }
            Event::Command { entity, command } => self.command(&entity, &command, ctx),
            _ => {}
        }
    }
}

impl Zwave {
    // Starting and the connection.

    fn start(&mut self, config: &Value, stored: Option<Value>, ctx: &mut Ctx) {
        self.serial = config_str(config, "serial")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if self.serial.is_none()
            && let Some(host) = config_str(config, "host").filter(|h| !h.trim().is_empty())
        {
            let port = config_str(config, "port").and_then(|p| p.trim().parse().ok());
            self.tcp = Some((host.trim().to_string(), port.unwrap_or(4001)));
        }
        if self.serial.is_none() && self.tcp.is_none() {
            self.link = Link::Stopped;
            ctx.fail(
                "set `serial` to the Z-Wave stick's serial port (`ls /dev/serial/by-id/` lists \
                 them), or `host` to a serial-to-TCP bridge it is behind",
            );
            return;
        }
        self.cached = stored;
        self.backoff_ms = 1_000;
        self.connect(ctx);
    }

    fn connect(&mut self, ctx: &mut Ctx) {
        self.parser.clear();
        if let Some(path) = &self.serial {
            ctx.serial(CONN, path, BAUD);
        } else if let Some((host, port)) = &self.tcp {
            ctx.connect(CONN, host, *port, None);
        }
    }

    fn where_(&self) -> String {
        match (&self.serial, &self.tcp) {
            (Some(p), _) => p.clone(),
            (None, Some((h, p))) => format!("{h}:{p}"),
            _ => String::new(),
        }
    }

    fn connected(&mut self, ctx: &mut Ctx) {
        self.link = Link::Up;
        self.backoff_ms = 1_000;
        if self.lost {
            self.lost = false;
            ctx.info(format!(
                "in contact with the Z-Wave stick at {} again",
                self.where_()
            ));
        }
        // A NAK first: the stick drops whatever half frame it thinks it was receiving.
        ctx.send(CONN, vec![frame::NAK]);
        self.in_flight = None;
        self.queue.clear();
        for job in [Job::Version, Job::HomeId, Job::Nodes] {
            self.queue.push_back(job);
        }
        self.pump(ctx);
    }

    fn closed(&mut self, error: Option<NetError>, ctx: &mut Ctx) {
        self.link = Link::Down;
        self.in_flight = None;
        self.queue.clear();
        ctx.cancel_timer(T_ACK);
        ctx.cancel_timer(T_REPLY);
        ctx.cancel_timer(T_RETRY);
        ctx.cancel_timer(T_PAIRING);
        ctx.cancel_timer(T_RX);
        self.pairing = None;
        // What was queued for them is gone; they are awake again at their next Wake Up.
        for n in self.nodes.values_mut() {
            n.awake = false;
        }
        if !self.lost {
            self.lost = true;
            let why = error.map_or_else(|| "it closed".to_string(), |e| e.message);
            ctx.warn(format!(
                "lost the Z-Wave stick at {}: {why}; retrying",
                self.where_()
            ));
            // A sleeping node keeps its last values: it is out of touch most of the time anyway,
            // and isn't asked again until it wakes up. Everything else waits for the stick.
            for key in &self.added {
                let node = key.split('-').next().and_then(|n| n.parse::<u8>().ok());
                if !node.is_some_and(|n| self.nodes.get(&n).is_some_and(|n| !n.listening)) {
                    ctx.unavailable(key);
                }
            }
        }
        ctx.timer(T_RECONNECT, self.backoff_ms);
        self.backoff_ms = (self.backoff_ms * 2).min(MAX_BACKOFF_MS);
    }

    // The link: one request at a time.

    fn pump(&mut self, ctx: &mut Ctx) {
        if self.link != Link::Up || self.in_flight.is_some() {
            return;
        }
        self.sleep_idle();
        // While the stick listens for a device it only takes the steps of that.
        let next = if self.pairing.is_some() {
            self.queue
                .iter()
                .position(|j| matches!(j, Job::Pairing { .. }))
        } else {
            (!self.queue.is_empty()).then_some(0)
        };
        let Some(job) = next.and_then(|i| self.queue.remove(i)) else {
            return;
        };
        let payload = match &job {
            Job::ProtocolInfo(n) | Job::NodeInfo(n) => vec![*n],
            Job::Pairing { mode, callback, .. } => {
                let id = if *callback {
                    self.callback = self.callback.wrapping_add(1).max(1);
                    self.callback
                } else {
                    0
                };
                api::pairing(*mode, id)
            }
            Job::Send { node, cmd } => {
                self.callback = self.callback.wrapping_add(1).max(1);
                api::send_data(*node, cmd, self.callback)
            }
            _ => Vec::new(),
        };
        let bytes = frame::request(job.func(), &payload);
        ctx.send(CONN, bytes.clone());
        ctx.timer(T_ACK, ACK_MS);
        self.in_flight = Some(InFlight {
            job,
            bytes,
            attempts: 1,
            stage: Stage::Ack,
        });
    }

    fn done(&mut self, ctx: &mut Ctx) {
        self.in_flight = None;
        ctx.cancel_timer(T_ACK);
        ctx.cancel_timer(T_REPLY);
        // A retry still due was for this job, not the next.
        ctx.cancel_timer(T_RETRY);
        self.pump(ctx);
    }

    /// NAK, CAN, or no ACK in time: send the same frame again, a little later each time.
    fn no_ack(&mut self, ctx: &mut Ctx) {
        let Some(f) = &mut self.in_flight else {
            return;
        };
        if f.stage != Stage::Ack {
            return;
        }
        ctx.cancel_timer(T_ACK);
        if f.attempts >= ATTEMPTS {
            let job = f.job.clone();
            ctx.warn(format!(
                "the Z-Wave stick did not accept {job:?} after {ATTEMPTS} tries"
            ));
            self.failed(&job, ctx);
            self.done(ctx);
            return;
        }
        f.attempts += 1;
        ctx.timer(T_RETRY, 100 + 1_000 * u64::from(f.attempts - 1));
    }

    fn resend(&mut self, ctx: &mut Ctx) {
        if self.link != Link::Up {
            return;
        }
        if let Some(f) = &self.in_flight
            && f.stage == Stage::Ack
        {
            ctx.send(CONN, f.bytes.clone());
            ctx.timer(T_ACK, ACK_MS);
        }
    }

    /// No response, transmission result or node information in time.
    fn no_reply(&mut self, ctx: &mut Ctx) {
        let Some(f) = self.in_flight.clone() else {
            return;
        };
        match f.stage {
            Stage::Ack => return,
            Stage::Callback(_) => self.failed(&f.job, ctx),
            Stage::NodeInfo => self.node_info_failed(&f.job, ctx),
            Stage::Response => ctx.debug(format!("no response to {:?}", f.job)),
            Stage::Report(node) => {
                ctx.debug(format!("Z-Wave node {node} did not report"));
                if let Job::Send { cmd, .. } = &f.job
                    && *cmd == cc::manufacturer_specific_get()
                {
                    self.no_manufacturer(node, ctx);
                }
            }
        }
        self.done(ctx);
    }

    fn received(&mut self, data: &[u8], ctx: &mut Ctx) {
        let parsed = self.parser.push(data);
        self.parsed(parsed, ctx);
    }

    fn parsed(&mut self, parsed: Vec<Parsed>, ctx: &mut Ctx) {
        for p in parsed {
            match p {
                Parsed::Corrupt => ctx.send(CONN, vec![frame::NAK]),
                Parsed::Frame(Frame::Ack) => self.acked(ctx),
                Parsed::Frame(Frame::Nak | Frame::Can) => self.no_ack(ctx),
                Parsed::Frame(Frame::Data {
                    kind,
                    func,
                    payload,
                }) => {
                    ctx.send(CONN, vec![frame::ACK]);
                    match kind {
                        Kind::Response => self.response(func, &payload, ctx),
                        Kind::Request => self.request(func, &payload, ctx),
                    }
                }
            }
        }
        // A frame that began now has the Serial API's receive time-out to end.
        if !self.parser.waiting() {
            ctx.cancel_timer(T_RX);
        } else if self.parser.started() {
            ctx.timer(T_RX, frame::RX_TIMEOUT_MS);
        }
        // What the frames queued.
        self.pump(ctx);
    }

    fn acked(&mut self, ctx: &mut Ctx) {
        let Some(f) = &mut self.in_flight else {
            return;
        };
        if f.stage == Stage::Ack {
            ctx.cancel_timer(T_ACK);
            ctx.cancel_timer(T_RETRY);
            if matches!(f.job, Job::Pairing { .. }) {
                // No response: its steps come as requests.
                self.done(ctx);
                return;
            }
            f.stage = Stage::Response;
            ctx.timer(T_REPLY, RESPONSE_MS);
        }
    }

    fn response(&mut self, func: u8, p: &[u8], ctx: &mut Ctx) {
        let Some(f) = self.in_flight.clone() else {
            return;
        };
        // A response can overtake a lost ACK.
        if !matches!(f.stage, Stage::Ack | Stage::Response) || func != f.job.func() {
            return;
        }
        ctx.cancel_timer(T_ACK);
        ctx.cancel_timer(T_RETRY);
        match &f.job {
            Job::Send { .. } => {
                if p.first().copied().unwrap_or(0) == 0 {
                    ctx.debug("the stick refused a command: its queue is full");
                    self.failed(&f.job, ctx);
                } else if let Some(fl) = &mut self.in_flight {
                    fl.stage = Stage::Callback(self.callback);
                    ctx.timer(T_REPLY, CALLBACK_MS);
                    return;
                }
            }
            Job::NodeInfo(_) => {
                if p.first().copied().unwrap_or(0) != 0
                    && let Some(fl) = &mut self.in_flight
                {
                    fl.stage = Stage::NodeInfo;
                    ctx.timer(T_REPLY, NODE_INFO_MS);
                    return;
                }
                self.node_info_failed(&f.job, ctx);
            }
            Job::Version => {
                if let Some(v) = api::parse_version(p) {
                    ctx.info(format!("Z-Wave stick at {}: {}", self.where_(), v.library));
                }
            }
            Job::HomeId => {
                if let Some((home, own)) = api::parse_memory_id(p) {
                    self.home_id(home, own, ctx);
                }
            }
            Job::Nodes => {
                if let Some(list) = api::parse_init_data(p) {
                    self.node_list(&list, ctx);
                }
            }
            Job::ProtocolInfo(node) => {
                if let Some(info) = api::parse_protocol_info(p) {
                    self.protocol_info(*node, info, ctx);
                }
            }
            // Never answered with a response: done at its ACK.
            Job::Pairing { .. } => {}
        }
        self.done(ctx);
    }

    fn request(&mut self, func: u8, p: &[u8], ctx: &mut Ctx) {
        match api::parse_request(func, p) {
            Unsolicited::Command { node, cmd } => self.node_said(node, &cmd, ctx),
            Unsolicited::NodeInfo {
                node,
                generic,
                specific,
                ccs,
                ..
            } => {
                self.node_info(node, generic, specific, ccs, ctx);
                if let Some(f) = &self.in_flight
                    && f.stage == Stage::NodeInfo
                    && f.job == Job::NodeInfo(node)
                {
                    self.done(ctx);
                }
            }
            Unsolicited::NodeInfoFailed => {
                if let Some(f) = self.in_flight.clone()
                    && f.stage == Stage::NodeInfo
                {
                    self.node_info_failed(&f.job, ctx);
                    self.done(ctx);
                }
            }
            Unsolicited::Transmitted { callback, status } => {
                if let Some(f) = self.in_flight.clone()
                    && f.stage == Stage::Callback(callback)
                {
                    if status == TxStatus::Ok {
                        self.delivered(&f.job, ctx);
                        if let Job::Send { node, cmd } = &f.job
                            && expects_report(cmd)
                            && let Some(fl) = &mut self.in_flight
                        {
                            fl.stage = Stage::Report(*node);
                            ctx.timer(T_REPLY, REPORT_MS);
                            return;
                        }
                    } else {
                        self.failed(&f.job, ctx);
                    }
                    self.done(ctx);
                }
            }
            Unsolicited::Pairing {
                adding,
                step,
                node,
                generic,
                specific,
                ccs,
            } => self.pairing_step(adding, step, node, (generic, specific, ccs), ctx),
            Unsolicited::Other { .. } => {}
        }
    }

    // The network.

    fn home_id(&mut self, home: u32, own: u8, ctx: &mut Ctx) {
        self.own = own;
        self.home = Some(home);
        // Saved nodes are only good for the same network.
        if let Some(saved) = self.cached.take() {
            let same = saved.get("home").and_then(Value::as_str) == Some(&format!("{home:08x}"));
            if same {
                self.restore(&saved);
            } else if saved.get("home").is_some() {
                ctx.info("the Z-Wave stick has a different network than before: learning it anew");
            }
        }
    }

    fn node_list(&mut self, list: &[u8], ctx: &mut Ctx) {
        let others: Vec<u8> = list.iter().copied().filter(|n| *n != self.own).collect();
        ctx.info(format!(
            "Z-Wave network {:08x}: {} node(s) besides the stick: {}",
            self.home.unwrap_or(0),
            others.len(),
            others
                .iter()
                .map(u8::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ));
        if self.added.insert(PAIRING.into()) {
            ctx.add_entity(
                entity::select(PAIRING, "Z-Wave pairing", &[OFF, ADD, REMOVE])
                    .icon("mdi:z-wave")
                    .device(self.stick()),
            );
        }
        ctx.set_text(PAIRING, Some(OFF.into()));
        // Nodes gone from the network are forgotten.
        self.nodes.retain(|id, _| others.contains(id));
        for n in others {
            self.nodes.entry(n).or_default();
            self.queue.push_back(Job::ProtocolInfo(n));
        }
    }

    fn protocol_info(&mut self, node: u8, info: api::ProtocolInfo, ctx: &mut Ctx) {
        let Some(n) = self.nodes.get_mut(&node) else {
            return;
        };
        n.listening = info.listening || info.flirs;
        if !n.known {
            n.generic = info.generic;
            n.specific = info.specific;
        }
        let (known, listening) = (n.known, n.listening);
        if let Some((generic, specific, ccs)) = self.fresh.remove(&node) {
            // Just added: a sleeping device stays awake a while after, so it is read now.
            if let Some(n) = self.nodes.get_mut(&node) {
                n.awake = !listening;
            }
            if ccs.is_empty() {
                self.queue.push_back(Job::NodeInfo(node));
            } else {
                self.node_info(node, generic, specific, ccs, ctx);
            }
            return;
        }
        if known {
            if listening {
                self.query(node, ctx);
            }
        } else if listening {
            self.queue.push_back(Job::NodeInfo(node));
        } else {
            ctx.info(format!(
                "Z-Wave node {node} sleeps: it is read when it next wakes up (or wake it with \
                 its button)"
            ));
        }
    }

    fn node_info(&mut self, node: u8, generic: u8, specific: u8, ccs: Vec<u8>, ctx: &mut Ctx) {
        let n = self.nodes.entry(node).or_default();
        let first = !n.known;
        n.generic = generic;
        n.specific = specific;
        n.ccs = ccs;
        n.known = true;
        if first {
            ctx.info(format!(
                "Z-Wave node {node}: {}; command classes {}",
                device_class(generic, specific),
                n.ccs
                    .iter()
                    .map(|c| format!("{c:02x}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
            if n.has(id::SECURITY) || n.has(id::SECURITY_2) {
                ctx.warn(format!(
                    "Z-Wave node {node} supports security (S0/S2), which enbygg cannot do yet: \
                     what it sends securely is not read"
                ));
            }
        }
        // A sleeping node that woke up for this sleeps again once it has answered (`sleep_idle`).
        self.interview(node, ctx);
        self.save(ctx);
    }

    fn node_info_failed(&mut self, job: &Job, ctx: &mut Ctx) {
        if let Job::NodeInfo(node) = job {
            // A sleeping node that woke up for it sleeps again (`sleep_idle`).
            ctx.debug(format!(
                "Z-Wave node {node} did not send its node information"
            ));
        }
    }

    /// Learn what a node is and set it up to report to us; then ask for its values.
    fn interview(&mut self, node: u8, ctx: &mut Ctx) {
        let Some(n) = self.nodes.get(&node) else {
            return;
        };
        // Its manufacturer and lifeline are asked for first, by `query`.
        let mut cmds = Vec::new();
        if n.has(id::MULTI_CHANNEL) && n.endpoints.is_none() {
            cmds.push(cc::end_point_get());
        }
        // A sleeping device tells one node when it wakes up: that must be us.
        if !n.listening && n.has(id::WAKE_UP) {
            cmds.push(cc::wake_up_interval_get());
        }
        for c in cmds {
            self.send(node, 0, c, ctx);
        }
        self.query(node, ctx);
    }

    /// Ask a node for its current values, endpoint by endpoint; first for what it hasn't
    /// confirmed yet: its manufacturer, and the controller in its lifeline.
    fn query(&mut self, node: u8, ctx: &mut Ctx) {
        self.setup(node, ctx);
        let Some(n) = self.nodes.get(&node) else {
            return;
        };
        let mut eps: Vec<(u8, Vec<u8>)> = Vec::new();
        match &n.endpoints {
            Some(e) if !e.is_empty() => {
                // The endpoints carry the functions; the root may mirror endpoint 1, so it is
                // only asked for what belongs to the whole device.
                for (ep, info) in e {
                    eps.push((*ep, info.ccs.clone()));
                }
                eps.push((
                    0,
                    n.ccs
                        .iter()
                        .copied()
                        .filter(|c| *c == id::BATTERY)
                        .collect(),
                ));
            }
            // Endpoints not known yet: they are asked for when the device says how many.
            None if n.has(id::MULTI_CHANNEL) => {
                eps.push((
                    0,
                    n.ccs
                        .iter()
                        .copied()
                        .filter(|c| *c == id::BATTERY)
                        .collect(),
                ));
            }
            _ => eps.push((0, n.ccs.clone())),
        }
        for (ep, ccs) in eps {
            for cmd in gets(&ccs) {
                self.send(node, ep, cmd, ctx);
            }
        }
    }

    /// What a node is asked until it answers: what names its device, and the lifeline that makes
    /// it report changes. A saved node that never answered them is asked again.
    fn setup(&mut self, node: u8, ctx: &mut Ctx) {
        let own = self.own;
        let Some(n) = self.nodes.get(&node) else {
            return;
        };
        let mut cmds = Vec::new();
        if n.has(id::MANUFACTURER_SPECIFIC)
            && n.manufacturer.is_none()
            && n.manufacturer_tries < MANUFACTURER_TRIES
        {
            cmds.push(cc::manufacturer_specific_get());
        }
        if !n.lifeline {
            if n.has(id::MULTI_CHANNEL_ASSOCIATION) {
                cmds.push(cc::lifeline(own, true));
            } else if n.has(id::ASSOCIATION) {
                cmds.push(cc::lifeline(own, false));
            }
        }
        // One of each at a time.
        let in_flight = |cmd: &Vec<u8>| {
            self.in_flight.as_ref().is_some_and(
                |f| matches!(&f.job, Job::Send { node: m, cmd: c } if *m == node && c == cmd),
            )
        };
        cmds.retain(|cmd| {
            !n.pending.contains(cmd)
                && !in_flight(cmd)
                && !self
                    .queue
                    .iter()
                    .any(|j| matches!(j, Job::Send { node: m, cmd: c } if *m == node && c == cmd))
        });
        for cmd in cmds {
            self.send(node, 0, cmd, ctx);
        }
    }

    /// A node didn't answer its Manufacturer Specific Get: asked once more, then its entities
    /// stop waiting for it.
    fn no_manufacturer(&mut self, node: u8, ctx: &mut Ctx) {
        let Some(n) = self.nodes.get(&node) else {
            return;
        };
        if n.manufacturer.is_some() {
            return;
        }
        if n.manufacturer_tries < MANUFACTURER_TRIES {
            self.setup(node, ctx);
        } else {
            ctx.debug(format!(
                "Z-Wave node {node} does not say who made it: its entities are added without"
            ));
            // Its values were dropped while they waited for it: asked again.
            self.query(node, ctx);
        }
    }

    /// Send a command to a node's endpoint, now, or when a sleeping node wakes up.
    fn send(&mut self, node: u8, ep: u8, cmd: Vec<u8>, _ctx: &mut Ctx) {
        let cmd = cc::to_endpoint(ep, &cmd);
        let Some(n) = self.nodes.get_mut(&node) else {
            return;
        };
        if n.listening || n.awake {
            self.queue.push_back(Job::Send { node, cmd });
        } else if !n.pending.contains(&cmd) && n.pending.len() < MAX_PENDING {
            n.pending.push(cmd);
        }
    }

    /// Tell each awake sleeping node with nothing more queued for it that it may sleep again.
    /// Called with nothing in flight, so whatever its answers lead to (supported sensors and
    /// meters, endpoints) is asked while it is still awake.
    fn sleep_idle(&mut self) {
        let queue = &self.queue;
        let done: Vec<u8> = self
            .nodes
            .iter_mut()
            .filter(|(id, n)| {
                n.awake
                    && !n.listening
                    && !queue.iter().any(|j| match j {
                        Job::Send { node, .. } | Job::NodeInfo(node) => node == *id,
                        _ => false,
                    })
            })
            .map(|(id, n)| {
                n.awake = false;
                *id
            })
            .collect();
        for node in done {
            self.queue.push_back(Job::Send {
                node,
                cmd: cc::wake_up_no_more_information(),
            });
        }
    }

    fn woke_up(&mut self, node: u8, ctx: &mut Ctx) {
        let Some(n) = self.nodes.get_mut(&node) else {
            return;
        };
        if n.listening {
            return;
        }
        n.awake = true;
        ctx.debug(format!("Z-Wave node {node} woke up"));
        if !n.known {
            // The answer interviews it; then it may sleep again.
            self.queue.push_back(Job::NodeInfo(node));
            return;
        }
        let pending = std::mem::take(&mut n.pending);
        for cmd in pending {
            self.queue.push_back(Job::Send { node, cmd });
        }
        // It sleeps again once all of it is done (`sleep_idle`).
        self.query(node, ctx);
    }

    fn delivered(&mut self, job: &Job, ctx: &mut Ctx) {
        let Job::Send { node, cmd } = job else {
            return;
        };
        let own = self.own;
        let Some(n) = self.nodes.get_mut(node) else {
            return;
        };
        if *cmd == cc::manufacturer_specific_get() {
            n.manufacturer_tries = n.manufacturer_tries.saturating_add(1);
        }
        if !n.lifeline && (*cmd == cc::lifeline(own, true) || *cmd == cc::lifeline(own, false)) {
            n.lifeline = true;
            self.save(ctx);
        }
        let Some(n) = self.nodes.get_mut(node) else {
            return;
        };
        if n.failed {
            n.failed = false;
            ctx.info(format!("Z-Wave node {node} answers again"));
            self.query(*node, ctx);
        }
    }

    fn failed(&mut self, job: &Job, ctx: &mut Ctx) {
        let Job::Send { node, .. } = job else {
            return;
        };
        let Some(n) = self.nodes.get_mut(node) else {
            return;
        };
        // A sleeping node not answering is normal.
        if !n.listening || n.failed {
            return;
        }
        n.failed = true;
        ctx.warn(format!(
            "Z-Wave node {node} does not answer (unplugged, or out of range?)"
        ));
        let prefix = format!("{node}-");
        for key in self.added.iter().filter(|k| k.starts_with(&prefix)) {
            ctx.unavailable(key);
        }
    }

    // What nodes say.

    fn node_said(&mut self, node: u8, cmd: &[u8], ctx: &mut Ctx) {
        // Before the network is read the node is not known to be in it, nor is the home ID that
        // names its device.
        if self.home.is_none() || !self.nodes.contains_key(&node) {
            return;
        }
        for m in cc::unwrap(cmd) {
            if let Some(session) = m.supervision {
                let reply = cc::to_endpoint(m.endpoint, &cc::supervision_report(session));
                self.queue.push_front(Job::Send { node, cmd: reply });
            }
            if let Some(r) = cc::parse(&m.cmd) {
                self.report(node, m.endpoint, r, ctx);
            }
        }
        if let Some(n) = self.nodes.get_mut(&node)
            && n.failed
        {
            n.failed = false;
            ctx.info(format!("Z-Wave node {node} answers again"));
        }
        if self
            .in_flight
            .as_ref()
            .is_some_and(|f| f.stage == Stage::Report(node))
        {
            self.done(ctx);
        }
        self.pump(ctx);
    }

    fn report(&mut self, node: u8, ep: u8, r: Report, ctx: &mut Ctx) {
        match r {
            Report::SwitchBinary { on } => {
                let Some(key) = self.ensure(node, ep, Thing::Switch, ctx) else {
                    return;
                };
                ctx.set_on(&key, on);
            }
            Report::SwitchMultilevel { level } => {
                let Some(key) = self.ensure(node, ep, Thing::Light, ctx) else {
                    return;
                };
                ctx.update(
                    &key,
                    EntityState::Light {
                        on: level.map(|l| l > 0),
                        brightness: level.map(brightness),
                        color_temp_kelvin: None,
                    },
                );
            }
            Report::Basic { value } => self.basic(node, ep, value, ctx),
            Report::SensorBinary { on, kind } => {
                // Without a type (version 1), it is the endpoint's sensor already known.
                let prefix = format!("{node}-{ep}-binary-");
                let kind = kind.or_else(|| {
                    self.added
                        .iter()
                        .find_map(|k| k.strip_prefix(&prefix)?.parse().ok())
                });
                let Some(key) = self.ensure(node, ep, Thing::Binary(kind.unwrap_or(0)), ctx) else {
                    return;
                };
                ctx.set_on(&key, Some(on));
            }
            Report::SensorMultilevel { kind, scale, value } => {
                // Fahrenheit and the like become the unit enbygg shows, so the history stays one
                // series.
                let value = match (kind, scale) {
                    (1 | 11 | 64 | 65, 1) => (value - 32.0) * 5.0 / 9.0,
                    _ => value,
                };
                let Some(key) = self.ensure(node, ep, Thing::Sensor(kind, scale), ctx) else {
                    return;
                };
                ctx.set_number(&key, Some(value));
            }
            Report::SensorMultilevelSupported { kinds } => {
                for k in kinds {
                    self.send(node, ep, cc::sensor_multilevel_get(Some(k)), ctx);
                }
            }
            Report::Meter { kind, scale, value } => {
                if meter(kind, scale).is_some() {
                    let Some(key) = self.ensure(node, ep, Thing::Meter(kind, scale), ctx) else {
                        return;
                    };
                    ctx.set_number(&key, Some(value));
                }
            }
            Report::MeterSupported { kind, scales } => {
                for s in scales.into_iter().filter(|s| meter(kind, *s).is_some()) {
                    self.send(node, ep, cc::meter_get(Some(s)), ctx);
                }
            }
            Report::Battery { level, .. } => {
                let Some(key) = self.ensure(node, 0, Thing::Battery, ctx) else {
                    return;
                };
                ctx.set_number(&key, level.map(f64::from));
            }
            Report::Notification { kind, event, param } => {
                // Idle for every event of the type: only the sensors it already has. A motion
                // sensor's idle report is no sign it also has an intrusion sensor.
                let all =
                    event == 0 && param.is_none_or(|p| notification(kind, p, None).is_empty());
                for (name, on) in notification(kind, event, param) {
                    let key = format!("{node}-{ep}-{}", Thing::Notification(name).key());
                    if all && !self.added.contains(&key) {
                        continue;
                    }
                    let Some(key) = self.ensure(node, ep, Thing::Notification(name), ctx) else {
                        return;
                    };
                    ctx.set_on(&key, Some(on));
                }
            }
            Report::WakeUp => self.woke_up(node, ctx),
            Report::WakeUpInterval { seconds, node: to } => {
                if to != self.own {
                    // At once, before it is told to sleep again.
                    let cmd = cc::wake_up_interval_set(seconds, self.own);
                    self.queue.push_front(Job::Send { node, cmd });
                }
            }
            Report::ManufacturerSpecific {
                manufacturer,
                product_type,
                product,
            } => {
                if let Some(n) = self.nodes.get_mut(&node) {
                    n.manufacturer = Some((manufacturer, product_type, product));
                    self.save(ctx);
                }
            }
            Report::EndPoints { count } => {
                if let Some(n) = self.nodes.get_mut(&node) {
                    n.endpoints = Some(BTreeMap::new());
                }
                if count == 0 {
                    self.query(node, ctx);
                }
                for e in 1..=count.min(127) {
                    self.send(node, 0, cc::capability_get(e), ctx);
                }
            }
            Report::Capability {
                endpoint,
                generic,
                specific,
                ccs,
            } => {
                if endpoint == 0 {
                    return;
                }
                let info = Endpoint {
                    generic,
                    specific,
                    ccs: ccs.clone(),
                };
                if let Some(n) = self.nodes.get_mut(&node) {
                    n.endpoints
                        .get_or_insert_with(BTreeMap::new)
                        .insert(endpoint, info);
                }
                self.save(ctx);
                for cmd in gets(&ccs) {
                    self.send(node, endpoint, cmd, ctx);
                }
            }
            Report::Other { .. } => {}
        }
    }

    /// Basic: a switch's or dimmer's state, or what a simple sensor sends its lifeline.
    fn basic(&mut self, node: u8, ep: u8, value: u8, ctx: &mut Ctx) {
        let switch = format!("{node}-{ep}-switch");
        let light = format!("{node}-{ep}-light");
        if self.added.contains(&light) {
            let level = (value <= 99).then_some(value);
            ctx.update(
                &light,
                EntityState::Light {
                    on: Some(value > 0),
                    brightness: level.map(brightness),
                    color_temp_kelvin: None,
                },
            );
        } else if self.added.contains(&switch) {
            ctx.set_on(&switch, Some(value > 0));
        } else {
            let ccs = self
                .nodes
                .get(&node)
                .map(|n| n.endpoint_ccs(ep).to_vec())
                .unwrap_or_default();
            // An actuator answering Basic Get before its own class's report: wait for that.
            if ccs.contains(&id::SWITCH_BINARY) || ccs.contains(&id::SWITCH_MULTILEVEL) {
                return;
            }
            let Some(key) = self.ensure(node, ep, Thing::Basic, ctx) else {
                return;
            };
            ctx.set_on(&key, Some(value > 0));
        }
    }

    // Entities.

    /// The entity for `thing` of a node's endpoint, added if it is new; returns its key.
    fn ensure(&mut self, node: u8, ep: u8, thing: Thing, ctx: &mut Ctx) -> Option<String> {
        let key = format!("{node}-{ep}-{}", thing.key());
        if !self.added.contains(&key) {
            if !self.described(node) {
                // Its manufacturer's report was lost, or never asked for: asked (again).
                self.setup(node, ctx);
                return None;
            }
            let device = self.device(node);
            let mut parts = vec![device.name.clone(), thing.name()];
            if ep > 0 {
                parts.push(ep.to_string());
            }
            parts.retain(|p| !p.is_empty());
            let name = parts.join(" ");
            let desc = thing.entity(&key, &name).device(device);
            self.added.insert(key.clone());
            ctx.add_entity(desc);
        }
        Some(key)
    }

    /// Whether what names the node's device is known: a listening node is asked for its
    /// manufacturer first, and for its values after; a sleeping node's report is not held back.
    fn described(&self, node: u8) -> bool {
        self.nodes.get(&node).is_none_or(|n| {
            !n.listening
                || (n.known
                    && (n.manufacturer.is_some()
                        || !n.has(id::MANUFACTURER_SPECIFIC)
                        || n.manufacturer_tries >= MANUFACTURER_TRIES))
        })
    }

    fn device(&self, node: u8) -> DeviceDesc {
        let name = format!("Z-Wave node {node}");
        let mut d = DeviceDesc::new(
            &format!("zwave-{:08x}-{node}", self.home.unwrap_or(0)),
            &name,
        );
        if let Some(n) = self.nodes.get(&node) {
            if let Some((m, t, p)) = n.manufacturer {
                d = d
                    .manufacturer(&manufacturer(m))
                    .model(&format!("product {t:04x}:{p:04x}"));
            } else if n.generic != 0 {
                d = d.model(device_class(n.generic, n.specific));
            }
        }
        d.serial_number(&format!("node {node}"))
    }

    // Commands from enbygg.

    fn command(&mut self, key: &str, command: &Command, ctx: &mut Ctx) {
        if key == PAIRING {
            if let Command::SelectOption { option } = command {
                match option.as_str() {
                    ADD => self.start_pairing(true, ctx),
                    REMOVE => self.start_pairing(false, ctx),
                    _ => {
                        if self.pairing.is_some() {
                            ctx.info("Z-Wave: stopped listening for a device");
                            self.stop_pairing(ctx);
                        }
                    }
                }
            }
            return;
        }
        let mut parts = key.splitn(3, '-');
        let (Some(node), Some(ep), Some(what)) = (
            parts.next().and_then(|n| n.parse::<u8>().ok()),
            parts.next().and_then(|e| e.parse::<u8>().ok()),
            parts.next(),
        ) else {
            return;
        };
        let ccs = self
            .nodes
            .get(&node)
            .map(|n| n.endpoint_ccs(ep).to_vec())
            .unwrap_or_default();
        let (set, get) = match (what, command) {
            ("light", Command::TurnOn { brightness: b, .. }) => (
                cc::switch_multilevel_set(b.map_or(0xFF, level)),
                cc::switch_multilevel_get(),
            ),
            ("light", Command::TurnOff { .. }) => {
                (cc::switch_multilevel_set(0), cc::switch_multilevel_get())
            }
            ("switch", Command::TurnOn { .. } | Command::TurnOff { .. }) => {
                let on = matches!(command, Command::TurnOn { .. });
                if ccs.contains(&id::SWITCH_BINARY) || ccs.is_empty() {
                    (cc::switch_binary_set(on), cc::switch_binary_get())
                } else {
                    (cc::basic_set(if on { 0xFF } else { 0x00 }), cc::basic_get())
                }
            }
            _ => return,
        };
        self.send(node, ep, set, ctx);
        // The device may not report by itself: ask.
        self.send(node, ep, get, ctx);
        self.pump(ctx);
    }

    // Adding and removing devices.

    fn start_pairing(&mut self, adding: bool, ctx: &mut Ctx) {
        if self.link != Link::Up {
            ctx.warn("Z-Wave: the stick is not connected; cannot add or remove a device now");
            ctx.set_text(PAIRING, Some(OFF.into()));
            return;
        }
        if let Some(was) = self.pairing {
            if was == adding {
                return;
            }
            // From adding to removing, or back: stop the one first.
            self.queue.push_front(Job::Pairing {
                adding: was,
                mode: api::pairing::STOP,
                callback: false,
            });
        }
        self.pairing = Some(adding);
        self.pairing_node = 0;
        self.queue.push_back(Job::Pairing {
            adding,
            mode: api::pairing::START,
            callback: true,
        });
        ctx.timer(T_PAIRING, PAIRING_MS);
        ctx.set_text(PAIRING, Some(if adding { ADD } else { REMOVE }.into()));
        self.pump(ctx);
    }

    fn stop_pairing(&mut self, ctx: &mut Ctx) {
        if let Some(adding) = self.pairing.take() {
            self.queue.push_front(Job::Pairing {
                adding,
                mode: api::pairing::STOP,
                callback: false,
            });
        }
        ctx.cancel_timer(T_PAIRING);
        ctx.set_text(PAIRING, Some(OFF.into()));
        self.pump(ctx);
    }

    fn pairing_step(
        &mut self,
        adding: bool,
        step: Step,
        node: u8,
        info: (u8, u8, Vec<u8>),
        ctx: &mut Ctx,
    ) {
        if self.pairing != Some(adding) {
            return;
        }
        let (what, verb) = if adding {
            ("add", "added")
        } else {
            ("remove", "removed")
        };
        match step {
            Step::Ready => ctx.info(format!(
                "Z-Wave: ready to {what} a device for {} s: press its pairing button (often \
                 once, or three times quickly; see its manual)",
                PAIRING_MS / 1000
            )),
            Step::Found | Step::Busy { .. } => {
                if node != 0 {
                    self.pairing_node = node;
                    if adding && !info.2.is_empty() {
                        self.fresh.insert(node, info);
                    }
                }
                // Busy: it must not be cut off now.
                ctx.timer(T_PAIRING, PAIRING_MS);
            }
            Step::ProtocolDone => {
                // Added: the stick waits for us to stop, then says it is done.
                self.queue.push_front(Job::Pairing {
                    adding,
                    mode: api::pairing::STOP,
                    callback: true,
                });
            }
            Step::Done => {
                let node = if node != 0 { node } else { self.pairing_node };
                // The last stop, without a callback, returns the stick to normal.
                self.stop_pairing(ctx);
                if adding && node != 0 {
                    ctx.info(format!("Z-Wave: {verb} node {node}; reading it"));
                    self.nodes.entry(node).or_default();
                    self.queue.push_back(Job::ProtocolInfo(node));
                } else if !adding {
                    self.forget(node, ctx);
                }
            }
            Step::Failed => {
                ctx.warn(format!(
                    "Z-Wave: could not {what} the device; move it closer to the stick and try \
                     again"
                ));
                self.stop_pairing(ctx);
            }
            Step::Other(_) => {}
        }
        self.pump(ctx);
    }

    /// A node removed from the network: its entities go too.
    fn forget(&mut self, node: u8, ctx: &mut Ctx) {
        if node == 0 || !self.nodes.contains_key(&node) {
            ctx.info("Z-Wave: removed a device that was not in this network; it can be added now");
            return;
        }
        ctx.info(format!("Z-Wave: removed node {node}"));
        self.nodes.remove(&node);
        self.fresh.remove(&node);
        let prefix = format!("{node}-");
        let gone: Vec<String> = self
            .added
            .iter()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for key in gone {
            self.added.remove(&key);
            ctx.remove_entity(&key);
        }
        self.queue
            .retain(|j| !matches!(j, Job::Send { node: n, .. } | Job::ProtocolInfo(n) | Job::NodeInfo(n) if *n == node));
        self.save(ctx);
    }

    /// The stick itself, as the device the pairing control belongs to.
    fn stick(&self) -> DeviceDesc {
        DeviceDesc::new(
            &format!("zwave-{:08x}-{}", self.home.unwrap_or(0), self.own),
            "Z-Wave stick",
        )
        .model("Z-Wave controller")
    }

    // Saved data.

    fn save(&self, ctx: &mut Ctx) {
        let Some(home) = self.home else {
            return;
        };
        let nodes: serde_json::Map<String, Value> = self
            .nodes
            .iter()
            .filter(|(_, n)| n.known)
            .map(|(id, n)| {
                let mut v = json!({
                    "generic": n.generic,
                    "specific": n.specific,
                    "ccs": n.ccs,
                    "lifeline": n.lifeline,
                });
                if let Some((m, t, p)) = n.manufacturer {
                    v["manufacturer"] = json!([m, t, p]);
                }
                if let Some(eps) = &n.endpoints {
                    v["endpoints"] = eps
                        .iter()
                        .map(|(e, i)| {
                            json!({"id": e, "generic": i.generic, "specific": i.specific, "ccs": i.ccs})
                        })
                        .collect();
                }
                (id.to_string(), v)
            })
            .collect();
        ctx.store(json!({"home": format!("{home:08x}"), "nodes": nodes}));
    }

    fn restore(&mut self, saved: &Value) {
        let Some(nodes) = saved.get("nodes").and_then(Value::as_object) else {
            return;
        };
        let bytes = |v: Option<&Value>| -> Vec<u8> {
            v.and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_u64)
                        .filter_map(|b| u8::try_from(b).ok())
                        .collect()
                })
                .unwrap_or_default()
        };
        let byte = |v: &Value, k: &str| {
            v.get(k)
                .and_then(Value::as_u64)
                .and_then(|b| u8::try_from(b).ok())
                .unwrap_or(0)
        };
        for (id, v) in nodes {
            let Ok(id) = id.parse::<u8>() else {
                continue;
            };
            let manufacturer = v
                .get("manufacturer")
                .and_then(Value::as_array)
                .and_then(|a| {
                    let w = |i: usize| a.get(i)?.as_u64().and_then(|x| u16::try_from(x).ok());
                    Some((w(0)?, w(1)?, w(2)?))
                });
            let endpoints = v.get("endpoints").and_then(Value::as_array).map(|eps| {
                eps.iter()
                    .filter_map(|e| {
                        let id = u8::try_from(e.get("id")?.as_u64()?).ok()?;
                        Some((
                            id,
                            Endpoint {
                                generic: byte(e, "generic"),
                                specific: byte(e, "specific"),
                                ccs: bytes(e.get("ccs")),
                            },
                        ))
                    })
                    .collect()
            });
            self.nodes.insert(
                id,
                Node {
                    generic: byte(v, "generic"),
                    specific: byte(v, "specific"),
                    ccs: bytes(v.get("ccs")),
                    known: true,
                    lifeline: v.get("lifeline").and_then(Value::as_bool).unwrap_or(false),
                    manufacturer,
                    endpoints,
                    ..Node::default()
                },
            );
        }
    }
}

/// Whether a command is a Get the node answers with a report.
fn expects_report(cmd: &[u8]) -> bool {
    match cmd {
        // Multi Channel encapsulation: what it carries.
        [0x60, 0x0D, _, _, inner @ ..] => expects_report(inner),
        [cc, c, ..] => matches!(
            (*cc, *c),
            (
                id::BASIC | id::SWITCH_BINARY | id::SWITCH_MULTILEVEL | id::SENSOR_BINARY,
                0x02
            ) | (id::SENSOR_MULTILEVEL, 0x01 | 0x04)
                | (id::METER, 0x01 | 0x03)
                | (id::BATTERY, 0x02)
                | (id::MANUFACTURER_SPECIFIC, 0x04)
                | (id::MULTI_CHANNEL, 0x07 | 0x09)
        ),
        _ => false,
    }
}

/// The Get commands for an endpoint's values, from its command classes.
fn gets(ccs: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if ccs.contains(&id::SWITCH_MULTILEVEL) {
        out.push(cc::switch_multilevel_get());
    } else if ccs.contains(&id::SWITCH_BINARY) {
        out.push(cc::switch_binary_get());
    }
    if ccs.contains(&id::SENSOR_BINARY) {
        out.push(cc::sensor_binary_get());
    }
    if ccs.contains(&id::SENSOR_MULTILEVEL) {
        out.push(cc::sensor_multilevel_supported_get());
        out.push(cc::sensor_multilevel_get(None));
    }
    if ccs.contains(&id::METER) {
        out.push(cc::meter_supported_get());
        out.push(cc::meter_get(None));
    }
    if ccs.contains(&id::BATTERY) {
        out.push(cc::battery_get());
    }
    out
}

/// A Z-Wave level (0–99) as HA brightness (0–255).
fn brightness(level: u8) -> u8 {
    u8::try_from((u16::from(level.min(99)) * 255 + 49) / 99).unwrap_or(u8::MAX)
}

/// HA brightness as a Z-Wave level: 1–99 (0 would be off).
fn level(brightness: u8) -> u8 {
    u8::try_from((u16::from(brightness) * 99 + 127) / 255)
        .unwrap_or(99)
        .clamp(1, 99)
}

/// What an entity of a node shows.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Thing {
    Switch,
    Light,
    Basic,
    Binary(u8),
    Sensor(u8, u8),
    Meter(u8, u8),
    Battery,
    Notification(&'static str),
}

impl Thing {
    fn key(&self) -> String {
        match self {
            Thing::Switch => "switch".into(),
            Thing::Light => "light".into(),
            Thing::Basic => "basic".into(),
            Thing::Binary(k) => format!("binary-{k}"),
            // The scale is part of the key only where scales are different quantities.
            Thing::Sensor(k, s) => match k {
                1 | 11 | 64 | 65 => format!("sensor-{k}"),
                _ => format!("sensor-{k}-{s}"),
            },
            Thing::Meter(k, s) => format!("meter-{k}-{s}"),
            Thing::Battery => "battery".into(),
            Thing::Notification(n) => format!("notification-{n}"),
        }
    }

    fn name(&self) -> String {
        match self {
            Thing::Switch | Thing::Light => String::new(),
            Thing::Basic => "state".into(),
            Thing::Binary(k) => binary_kind(*k).0.into(),
            Thing::Sensor(k, s) => sensor(*k, *s).0.into(),
            Thing::Meter(k, s) => meter(*k, *s).map_or("meter", |m| m.0).into(),
            Thing::Battery => "battery".into(),
            Thing::Notification(n) => (*n).into(),
        }
    }

    fn entity(&self, key: &str, name: &str) -> EntityDesc {
        match self {
            Thing::Switch => entity::switch(key, name),
            Thing::Light => entity::light(key, name, true, None),
            Thing::Basic => entity::binary_sensor(key, name, None),
            Thing::Binary(k) => entity::binary_sensor(key, name, binary_kind(*k).1),
            Thing::Notification(n) => entity::binary_sensor(key, name, notification_class(n)),
            Thing::Battery => entity::sensor(key, name)
                .device_class("battery")
                .unit("%")
                .state_class(StateClass::Measurement)
                .precision(0)
                .diagnostic(),
            Thing::Sensor(k, s) => {
                let (_, unit, class, precision) = sensor(*k, *s);
                let mut e = entity::sensor(key, name).state_class(StateClass::Measurement);
                if let Some(u) = unit {
                    e = e.unit(u);
                }
                if let Some(c) = class {
                    e = e.device_class(c);
                }
                e.precision(precision)
            }
            Thing::Meter(k, s) => {
                let Some((_, unit, class, total)) = meter(*k, *s) else {
                    return entity::sensor(key, name);
                };
                let mut e = entity::sensor(key, name).unit(unit);
                if let Some(c) = class {
                    e = e.device_class(c);
                }
                e.state_class(if total {
                    StateClass::TotalIncreasing
                } else {
                    StateClass::Measurement
                })
            }
        }
    }
}

/// Sensor Binary types: name and device class.
fn binary_kind(kind: u8) -> (&'static str, Option<&'static str>) {
    match kind {
        2 => ("smoke", Some("smoke")),
        3 => ("carbon monoxide", Some("carbon_monoxide")),
        4 => ("carbon dioxide", Some("gas")),
        5 => ("heat", Some("heat")),
        6 => ("water", Some("moisture")),
        7 => ("freeze", Some("cold")),
        8 => ("tamper", Some("tamper")),
        10 => ("door", Some("door")),
        11 => ("tilt", Some("opening")),
        12 => ("motion", Some("motion")),
        13 => ("glass break", Some("safety")),
        _ => ("sensor", None),
    }
}

/// Sensor Multilevel types and scales: name, unit, device class and decimals. Temperatures in
/// °F are converted to °C before they are shown.
fn sensor(kind: u8, scale: u8) -> (&'static str, Option<&'static str>, Option<&'static str>, u8) {
    match (kind, scale) {
        (1, _) => ("temperature", Some("°C"), Some("temperature"), 1),
        (2, 0) => ("general", Some("%"), None, 0),
        (2, _) => ("general", None, None, 1),
        (3, 0) => ("light", Some("%"), None, 0),
        (3, _) => ("illuminance", Some("lx"), Some("illuminance"), 0),
        (4, 0) => ("power", Some("W"), Some("power"), 1),
        (5, 0) => ("humidity", Some("%"), Some("humidity"), 0),
        (5, _) => ("absolute humidity", Some("g/m³"), None, 1),
        (6, 0) => ("wind speed", Some("m/s"), Some("wind_speed"), 1),
        (7, _) => ("direction", Some("°"), None, 0),
        (8 | 9, 0) => ("pressure", Some("kPa"), Some("pressure"), 1),
        (10, _) => ("solar radiation", Some("W/m²"), Some("irradiance"), 0),
        (11, _) => ("dew point", Some("°C"), Some("temperature"), 1),
        (12, _) => (
            "rain rate",
            Some("mm/h"),
            Some("precipitation_intensity"),
            1,
        ),
        (15, 0) => ("voltage", Some("V"), Some("voltage"), 1),
        (15, _) => ("voltage", Some("mV"), Some("voltage"), 0),
        (16, 0) => ("current", Some("A"), Some("current"), 2),
        (16, _) => ("current", Some("mA"), Some("current"), 0),
        (17, _) => ("carbon dioxide", Some("ppm"), Some("carbon_dioxide"), 0),
        (27, _) => ("ultraviolet", Some("UV index"), None, 0),
        (31, _) => ("moisture", Some("%"), Some("moisture"), 0),
        (64, _) => ("water temperature", Some("°C"), Some("temperature"), 1),
        (65, _) => ("soil temperature", Some("°C"), Some("temperature"), 1),
        _ => ("sensor", None, None, 2),
    }
}

/// Meter types and scales enbygg shows: name, unit, device class and whether it only grows.
fn meter(kind: u8, scale: u8) -> Option<(&'static str, &'static str, Option<&'static str>, bool)> {
    Some(match (kind, scale) {
        (1, 0) => ("energy", "kWh", Some("energy"), true),
        (1, 2) => ("power", "W", Some("power"), false),
        (1, 4) => ("voltage", "V", Some("voltage"), false),
        (1, 5) => ("current", "A", Some("current"), false),
        (1, 6) => ("power factor", "", Some("power_factor"), false),
        (2, 0) => ("gas", "m³", Some("gas"), true),
        (3, 0) => ("water", "m³", Some("water"), true),
        (3, 2) => ("water", "gal", Some("water"), true),
        (4 | 5, 0) => ("heat", "kWh", Some("energy"), true),
        _ => return None,
    })
}

/// Notification (v2+) events as binary sensors: which ones, and on or off. Event 0 is idle: it
/// ends the event in `param`, or all of the type's events.
fn notification(kind: u8, event: u8, param: Option<u8>) -> Vec<(&'static str, bool)> {
    let of = |e: u8| -> Option<&'static str> {
        match (kind, e) {
            (0x01, 0x01 | 0x02) => Some("smoke"),
            (0x02, 0x01 | 0x02) => Some("carbon monoxide"),
            (0x04, 0x01 | 0x02) => Some("overheat"),
            (0x05, 0x01 | 0x02) => Some("water leak"),
            (0x06, 0x16 | 0x17) => Some("door"),
            (0x07, 0x01 | 0x02) => Some("intrusion"),
            (0x07, 0x03 | 0x04) => Some("tamper"),
            (0x07, 0x07 | 0x08) => Some("motion"),
            _ => None,
        }
    };
    match (kind, event) {
        // Access control: open and closed are events of their own.
        (0x06, 0x16) => vec![("door", true)],
        (0x06, 0x17) => vec![("door", false)],
        (_, 0x00) => match param.and_then(of) {
            Some(n) => vec![(n, false)],
            None => {
                let mut all: Vec<&'static str> = (1..=0x17).filter_map(of).collect();
                all.dedup();
                all.retain(|n| *n != "door");
                all.into_iter().map(|n| (n, false)).collect()
            }
        },
        (_, e) => of(e).map(|n| vec![(n, true)]).unwrap_or_default(),
    }
}

fn notification_class(name: &str) -> Option<&'static str> {
    Some(match name {
        "smoke" => "smoke",
        "carbon monoxide" => "carbon_monoxide",
        "overheat" => "heat",
        "water leak" => "moisture",
        "door" => "door",
        "intrusion" => "safety",
        "tamper" => "tamper",
        "motion" => "motion",
        _ => return None,
    })
}

/// A readable name for a device class (generic, specific).
fn device_class(generic: u8, specific: u8) -> &'static str {
    match (generic, specific) {
        (0x01, _) => "remote controller",
        (0x02, _) => "static controller",
        (0x07, _) => "notification sensor",
        (0x08, _) => "thermostat",
        (0x09, _) => "window covering",
        (0x10, _) => "binary switch",
        (0x11, 0x05..=0x07) => "motor control",
        (0x11, _) => "multilevel switch",
        (0x12, _) => "remote switch",
        (0x18, _) => "wall controller",
        (0x20, _) => "binary sensor",
        (0x21, _) => "multilevel sensor",
        (0x31, _) => "meter",
        (0x40, _) => "entry control",
        (0xA1, _) => "alarm sensor",
        _ => "Z-Wave device",
    }
}

/// Manufacturers enbygg names; others as their ID.
fn manufacturer(id: u16) -> String {
    let name = match id {
        0x0086 => "Aeotec",
        0x010F => "Fibaro",
        0x027A => "Zooz",
        0x0159 => "Qubino",
        0x0154 => "Popp",
        0x0060 => "Everspring",
        0x013C => "Philio",
        0x0258 => "Neo Coolcam",
        0x0002 => "Danfoss",
        0x0148 => "Eurotronic",
        0x0099 => "GreenWave",
        0x0063 => "Jasco",
        0x0039 => "Honeywell",
        0x001E => "Express Controls",
        0x0371 => "Aeotec",
        0x0000 => "Silicon Labs",
        0x0115 => "Z-Wave.Me",
        0x0165 => "NodOn",
        0x011A => "Enerwave",
        0x0175 => "Devolo",
        0x0109 => "Vision Security",
        _ => return format!("manufacturer {id:04x}"),
    };
    name.to_string()
}

enbygg_plugin::export!(Zwave);

#[cfg(test)]
mod tests;
