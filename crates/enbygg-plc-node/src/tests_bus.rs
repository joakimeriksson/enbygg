//! The node's RS-485 bus, against a simulated Systemair VTC 700 (profile D24810).

use std::collections::BTreeMap;

use enbygg_modbus::profile::{self, Resolved};
use enbygg_modbus::{ServerRequest, pdu, rtu};
use serde_json::{Value as Json, json};

use crate::protocol::seal;
use crate::{Clock, Input, Node, NodeConfig, Output, Stored};
use enbygg_rules::WallClock;

const ID: &str = "a0b1c2d3e4f5";
const KEY: &[u8] = b"0123456789abcdef0123456789abcdef";

/// The ventilation unit: holding registers by protocol address (the manual's number - 1).
struct Unit {
    address: u8,
    holding: BTreeMap<u16, u16>,
    silent: bool,
    requests: usize,
}

impl Unit {
    fn vtc700() -> Self {
        let mut holding = BTreeMap::new();
        holding.insert(100, 2); // 101 fan level: Normal
        holding.insert(110, 1450); // 111 supply fan rpm
        holding.insert(213, 185); // 214 supply air 18.5 °C
        holding.insert(217, (-35i16) as u16); // 218 outdoor -3.5 °C
        holding.insert(500, 5); // 501 model: VTC 700
        holding.insert(501, 1);
        holding.insert(502, 2);
        holding.insert(503, 3);
        holding.insert(800, 0b10); // 801 alarms: fan alarm
        Unit {
            address: 1,
            holding,
            silent: false,
            requests: 0,
        }
    }

    /// The answer to a frame, as the wire would carry it: empty for silence.
    fn answer(&mut self, frame: &[u8]) -> Vec<u8> {
        self.requests += 1;
        let Ok((unit, body)) = rtu::parse(frame) else {
            return Vec::new();
        };
        if self.silent || unit != self.address {
            return Vec::new();
        }
        let f = pdu::request_function(body);
        let mut out = [0u8; 256];
        let n = match pdu::parse_request(body) {
            Ok(ServerRequest::Read { address, count, .. }) => pdu::encode_registers(
                f,
                (address..address + count).map(|a| *self.holding.get(&a).unwrap_or(&0)),
                &mut out,
            ),
            Ok(ServerRequest::WriteRegister { address, value }) => {
                self.holding.insert(address, value);
                pdu::encode_write_ack(f, address, value, &mut out)
            }
            Ok(_) => pdu::encode_exception(f, enbygg_modbus::Exception(1), &mut out),
            Err(e) => pdu::encode_exception(f, e, &mut out),
        }
        .unwrap();
        let mut frame = [0u8; 260];
        let len = rtu::encode(unit, &out[..n], &mut frame).unwrap();
        frame[..len].to_vec()
    }
}

fn clock(s: f64) -> Clock {
    Clock {
        mono_us: (s * 1e6) as i64,
        wall: WallClock {
            tod: 12 * 3_600_000_000,
            weekday: 3,
        },
    }
}

fn config(bus: bool) -> NodeConfig {
    NodeConfig {
        id: ID.into(),
        name: "StamPLC".into(),
        board: "m5stack-stamplc".into(),
        firmware: "test".into(),
        io: vec![],
        key: Some(KEY.to_vec()),
        bus: bus.then(|| "PWR-485".into()),
    }
}

/// The `bus` message enbygg sends for one VTC 700 at unit 1.
fn bus_message() -> Json {
    let p = profile::parse(profile::builtin("systemair-residential").unwrap()).unwrap();
    let r = Resolved::new(Some(&p), vec![], None, false).unwrap();
    json!({
        "baud": 9600,
        "parity": "none",
        "hash": "h1",
        "devices": [{
            "key": "ventilation",
            "unit": 1,
            "poll_ms": 10000,
            "registers": r,
            "entities": {
                "fan_level": "select.ventilation_fan_level",
                "outdoor_temperature": "sensor.ventilation_outdoor_temperature",
            },
        }],
    })
}

struct T {
    node: Node,
    unit: Unit,
    out: Vec<Output>,
    now: f64,
    counter: u64,
}

impl T {
    fn new(bus: bool, stored: Stored, connect: bool) -> Self {
        let (node, out) = Node::new(config(bus), stored, &[], clock(0.0));
        let mut t = T {
            node,
            unit: Unit::vtc700(),
            out: Vec::new(),
            now: 0.0,
            counter: 1000,
        };
        t.take(out);
        if connect {
            t.handle(Input::Connected);
        }
        t
    }

    /// Keep outputs, and answer every frame sent on the bus 20 ms later (or its timeout).
    fn take(&mut self, out: Vec<Output>) {
        let mut queue = out;
        while !queue.is_empty() {
            let mut next = Vec::new();
            for o in queue {
                if let Output::BusSend {
                    frame, timeout_ms, ..
                } = &o
                {
                    let reply = self.unit.answer(frame);
                    let wait = if reply.is_empty() {
                        f64::from(*timeout_ms) / 1e3
                    } else {
                        0.02
                    };
                    self.now += wait;
                    next.extend(
                        self.node
                            .handle(Input::BusReply { frame: reply }, clock(self.now)),
                    );
                }
                self.out.push(o);
            }
            queue = next;
        }
    }

    fn handle(&mut self, input: Input) {
        let out = self.node.handle(input, clock(self.now));
        self.take(out);
    }

    /// Run until `s` seconds, delivering every tick on time.
    fn at(&mut self, s: f64) {
        let target = clock(s).mono_us;
        for _ in 0..100_000 {
            let d = self.node.next_deadline();
            if d > target {
                break;
            }
            self.now = self.now.max(d as f64 / 1e6);
            self.handle(Input::Tick);
        }
        self.now = self.now.max(s);
    }

    fn signed(&mut self, leaf: &str, msg: &Json) {
        self.counter += 1;
        let payload = seal(Some(KEY), self.counter, msg);
        self.handle(Input::Message {
            topic: format!("enbygg/plc/{ID}/{leaf}"),
            payload,
        });
    }

    fn values(&self) -> Vec<Json> {
        self.out
            .iter()
            .filter_map(|o| match o {
                Output::Publish { topic, payload, .. } if topic.ends_with("/values") => {
                    serde_json::from_slice(payload).ok()
                }
                _ => None,
            })
            .collect()
    }

    fn last(&self) -> Json {
        self.values().last().cloned().unwrap_or(Json::Null)["devices"]["ventilation"].clone()
    }

    fn logs(&self) -> String {
        self.out
            .iter()
            .filter_map(|o| match o {
                Output::Log { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[test]
fn the_node_polls_the_ventilation_and_sends_its_values() {
    let mut t = T::new(true, Stored::default(), true);
    t.signed("bus", &bus_message());
    assert!(
        t.out.iter().any(|o| matches!(
            o,
            Output::BusOpen {
                baud: 9600,
                stop_bits: 1,
                ..
            }
        )),
        "the port is opened first"
    );
    let v = t.last();
    assert_eq!(v["online"], true);
    assert_eq!(v["values"]["fan_level"], 2, "raw, for the server to name");
    assert_eq!(v["values"]["supply_temperature"], 18.5);
    assert_eq!(v["values"]["outdoor_temperature"], -3.5);
    assert_eq!(v["values"]["supply_fan_speed"], 1450.0);
    assert_eq!(v["values"]["fan_alarm"], true, "bit 1 of register 801");
    assert_eq!(v["values"]["filter_alarm"], false);
    assert_eq!(v["values"]["_model"], 5.0);
    let reads = t.unit.requests;
    assert!(reads <= 12, "few reads for the whole unit: {reads}");
    // Nothing changes: the next round sends no values.
    let sent = t.values().len();
    t.at(10.5);
    assert!(t.unit.requests > reads, "polled again after 10 s");
    assert_eq!(t.values().len(), sent);
    // The unit changes: the next round says so.
    t.unit.holding.insert(213, 191);
    t.at(21.0);
    assert_eq!(t.last()["values"]["supply_temperature"], 19.1);
}

#[test]
fn a_write_sets_the_fan_level_and_reads_it_back() {
    let mut t = T::new(true, Stored::default(), true);
    t.signed("bus", &bus_message());
    t.signed(
        "cmd",
        &json!({"cmd": "bus_write", "device": "ventilation", "key": "fan_level", "value": 3}),
    );
    assert_eq!(t.unit.holding[&100], 3);
    assert_eq!(t.last()["values"]["fan_level"], 3, "read back at once");
    // Read-only registers and unknown values are refused, and nothing is written.
    let before = t.unit.holding.clone();
    t.signed(
        "cmd",
        &json!({"cmd": "bus_write", "device": "ventilation", "key": "supply_temperature", "value": 1}),
    );
    t.signed(
        "cmd",
        &json!({"cmd": "bus_write", "device": "ventilation", "key": "fan_level", "value": 9}),
    );
    assert_eq!(t.unit.holding, before);
    let logs = t.logs();
    assert!(logs.contains("supply_temperature is read-only"), "{logs}");
    assert!(
        logs.contains("9 is not one of fan_level's values"),
        "{logs}"
    );
}

#[test]
fn the_nodes_program_reads_and_commands_the_ventilation_without_the_server() {
    // Below -3 °C outside, the fan goes to Low; read and written on the node itself.
    let source = r#"PROGRAM Frost
VAR_INPUT outdoor : REAL; {entity 'sensor.ventilation_outdoor_temperature'} END_VAR
VAR cold : R_TRIG; END_VAR
cold(CLK := outdoor < -3.0);
IF cold.Q THEN
  CALL_SERVICE('select.select_option', 'select.ventilation_fan_level', '{"option":"Low"}');
END_IF
END_PROGRAM
"#;
    let mut t = T::new(true, Stored::default(), true);
    t.signed("bus", &bus_message());
    let hash = crate::protocol::sha256_hex(source.as_bytes());
    t.signed(
        "program",
        &json!({"name": "frost", "source": source, "hash": hash}),
    );
    t.at(1.0);
    assert_eq!(
        t.unit.holding[&100], 1,
        "fan level Low, written by the program"
    );
    let subscribed: Vec<&String> = t
        .out
        .iter()
        .filter_map(|o| match o {
            Output::Subscribe(s) => Some(s),
            _ => None,
        })
        .collect();
    assert!(
        !subscribed.iter().any(|s| s.contains("ventilation")),
        "the bus's entities come from the bus, not the server: {subscribed:?}"
    );
    assert!(
        !t.out
            .iter()
            .any(|o| matches!(o, Output::Publish { topic, .. } if topic.ends_with("/call"))),
        "no call to the server"
    );
}

#[test]
fn a_silent_unit_goes_offline_with_advice_and_comes_back() {
    let mut t = T::new(true, Stored::default(), true);
    t.unit.silent = true;
    t.signed("bus", &bus_message());
    t.at(25.0);
    let v = t.last();
    assert_eq!(v["online"], false);
    assert_eq!(v["values"]["supply_temperature"], Json::Null);
    let logs = t.logs();
    assert!(
        logs.contains("does not answer at 9600 baud; check the wiring"),
        "{logs}"
    );
    t.unit.silent = false;
    t.at(35.0);
    assert_eq!(t.last()["online"], true);
    assert_eq!(t.last()["values"]["supply_temperature"], 18.5);
}

#[test]
fn the_saved_bus_polls_after_a_power_cycle_without_network() {
    let mut t = T::new(true, Stored::default(), true);
    t.signed("bus", &bus_message());
    let saved = t
        .out
        .iter()
        .find_map(|o| match o {
            Output::Save { key: "bus", data } => Some(data.clone()),
            _ => None,
        })
        .expect("the bus settings are saved");
    let stored = Stored {
        bus: Some(saved),
        ..Default::default()
    };
    let mut t = T::new(true, stored, false);
    t.at(1.0);
    assert!(t.unit.requests > 0, "polling started without the server");
    assert!(t.out.iter().any(|o| matches!(o, Output::BusOpen { .. })));
}

#[test]
fn the_bus_message_fits_in_flash_with_a_program() {
    // The node keeps it in NVS (24 KiB by default), next to its program.
    let n = bus_message().to_string().len();
    eprintln!("bus message for a VTC 700: {n} bytes");
    assert!(n < 6_000, "{n} bytes");
}

#[test]
fn a_node_without_a_port_refuses_bus_settings() {
    let mut t = T::new(false, Stored::default(), true);
    t.signed("bus", &bus_message());
    assert!(
        !t.out
            .iter()
            .any(|o| matches!(o, Output::BusOpen { .. } | Output::BusSend { .. }))
    );
    let status = t
        .out
        .iter()
        .rev()
        .find_map(|o| match o {
            Output::Publish { topic, payload, .. } if topic.ends_with("/status") => {
                serde_json::from_slice::<Json>(payload).ok()
            }
            _ => None,
        })
        .unwrap();
    assert!(status.get("bus").is_none(), "no port, no bus in status");
    assert!(t.logs().contains("this node has no RS-485 port"));
}
