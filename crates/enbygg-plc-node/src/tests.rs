#![allow(clippy::unwrap_used)]

use enbygg_rules::WallClock;
use serde_json::{Value as Json, json};

use crate::protocol::{open, seal, sha256_hex};
use crate::{Clock, Input, IoPoint, Node, NodeConfig, Output, Stored};

const KEY: &[u8] = b"node key for tests";
const ID: &str = "a0b1c2d3e4f5";

const PUMP: &str = "PROGRAM Pump
VAR
  stop AT %IX0.1 : BOOL;
  level AT %IW0 : INT;
  pump AT %QX0.0 : BOOL;
END_VAR
VAR_INPUT dark : BOOL; {entity 'binary_sensor.dark'} END_VAR
VAR_OUTPUT lamp : BOOL; {entity 'light.hall'} END_VAR
VAR RETAIN starts : INT; END_VAR
VAR edge : R_TRIG; END_VAR
pump := level < 40 AND NOT stop;
edge(CLK := pump);
IF edge.Q THEN starts := starts + 1; END_IF;
lamp := dark;
END_PROGRAM";

fn clock(s: f64) -> Clock {
    Clock {
        mono_us: (s * 1e6) as i64,
        wall: WallClock {
            tod: 12 * 3_600_000_000,
            weekday: 3,
        },
    }
}

fn config(key: Option<&[u8]>) -> NodeConfig {
    NodeConfig {
        id: ID.into(),
        name: "Pump house".into(),
        board: "esp32s3".into(),
        firmware: "test".into(),
        io: vec![
            IoPoint::new("%IX0.1", "stop button", "GPIO 4"),
            IoPoint::new("%IW0", "tank level", "ADC 1"),
            IoPoint::new("%QX0.0", "pump", "GPIO 12"),
            IoPoint::new("%QX0.1", "valve", "GPIO 13").safe(1.0),
        ],
        key: key.map(<[u8]>::to_vec),
        bus: Some("RS-485 on GPIO 0/39/46".into()),
    }
}

struct T {
    node: Node,
    out: Vec<Output>,
    now: f64,
    counter: u64,
}

impl T {
    fn new() -> Self {
        Self::boot(config(Some(KEY)), Stored::default())
    }

    fn boot(config: NodeConfig, stored: Stored) -> Self {
        let mut t = Self::offline(config, stored, &[]);
        t.send(Input::Connected);
        t
    }

    /// Power on without a server: no Connected.
    fn offline(config: NodeConfig, stored: Stored, inputs: &[(&str, f64)]) -> Self {
        let (node, out) = Node::new(config, stored, inputs, clock(0.0));
        T {
            node,
            out,
            now: 0.0,
            counter: 1000,
        }
    }

    /// Deliver an input, then let 0.2 s pass (two cycles of the default 100 ms task); returns
    /// everything the node did meanwhile.
    fn send(&mut self, input: Input) -> Vec<Output> {
        let from = self.out.len();
        let out = self.node.handle(input, clock(self.now));
        self.out.extend(out);
        self.at(self.now + 0.2);
        self.out[from..].to_vec()
    }

    /// Run until `s` seconds, delivering every tick on time.
    fn at(&mut self, s: f64) {
        let target = clock(s).mono_us;
        for _ in 0..1_000_000 {
            let d = self.node.next_deadline();
            if d > target {
                break;
            }
            self.now = d as f64 / 1e6;
            let out = self.node.handle(Input::Tick, clock(self.now));
            self.out.extend(out);
        }
        self.now = s;
    }

    fn signed(&mut self, msg: &Json) -> Vec<u8> {
        self.counter += 1;
        seal(Some(KEY), self.counter, msg)
    }

    fn deploy(&mut self, source: &str) -> Vec<Output> {
        let msg = json!({"name": "pump", "source": source, "hash": sha256_hex(source.as_bytes())});
        let payload = self.signed(&msg);
        self.send(Input::Message {
            topic: format!("enbygg/plc/{ID}/program"),
            payload,
        })
    }

    fn cmd(&mut self, msg: Json) -> Vec<Output> {
        let payload = self.signed(&msg);
        self.send(Input::Message {
            topic: format!("enbygg/plc/{ID}/cmd"),
            payload,
        })
    }

    fn pin(&mut self, addr: &str, value: f64) -> Vec<Output> {
        self.send(Input::Pin {
            addr: addr.into(),
            value,
        })
    }

    fn state(&mut self, entity: &str, state: &str) -> Vec<Output> {
        self.send(Input::Message {
            topic: format!("enbygg/state/{entity}"),
            payload: json!({"state": state}).to_string().into_bytes(),
        })
    }
}

fn pins(out: &[Output]) -> Vec<(String, f64)> {
    out.iter()
        .filter_map(|o| match o {
            Output::SetPin { addr, value } => Some((addr.clone(), *value)),
            _ => None,
        })
        .collect()
}

fn published(out: &[Output], leaf: &str) -> Vec<Json> {
    let topic = format!("enbygg/plc/{ID}/{leaf}");
    out.iter()
        .filter_map(|o| match o {
            Output::Publish {
                topic: t, payload, ..
            } if *t == topic => serde_json::from_slice(payload).ok(),
            _ => None,
        })
        .collect()
}

fn last_status(out: &[Output]) -> Json {
    published(out, "status").pop().unwrap()
}

fn saved<'a>(out: &'a [Output], key: &str) -> Option<&'a Json> {
    out.iter().rev().find_map(|o| match o {
        Output::Save { key: k, data } if *k == key => Some(data),
        _ => None,
    })
}

#[test]
fn starts_with_outputs_safe_and_says_hello() {
    let t = T::new();
    assert_eq!(
        pins(&t.out),
        [("%QX0.0".into(), 0.0), ("%QX0.1".into(), 1.0)]
    );
    let hello = &published(&t.out, "hello")[0];
    assert_eq!(hello["board"], "esp32s3");
    assert_eq!(hello["io"].as_array().unwrap().len(), 4);
    assert_eq!(last_status(&t.out)["state"], "no_program");
    assert!(
        t.out
            .contains(&Output::Subscribe(format!("enbygg/plc/{ID}/program")))
    );
    let (will, payload) = t.node.last_will();
    assert_eq!(will, format!("enbygg/plc/{ID}/status"));
    assert_eq!(
        serde_json::from_slice::<Json>(&payload).unwrap()["state"],
        "offline"
    );
}

#[test]
fn a_deployed_program_drives_the_outputs() {
    let mut t = T::new();
    t.pin("%IX0.1", 0.0);
    t.pin("%IW0", 20.0);
    let out = t.deploy(PUMP);
    let ack = &published(&out, "ack")[0];
    assert_eq!(ack["ok"], true, "{ack}");
    assert_eq!(pins(&out), [("%QX0.0".into(), 1.0)]);
    assert!(out.contains(&Output::Subscribe("enbygg/state/binary_sensor.dark".into())));
    assert_eq!(saved(&out, "program").unwrap()["name"], "pump");
    let status = last_status(&out);
    assert_eq!(status["state"], "running");
    assert_eq!(status["program"]["hash"], sha256_hex(PUMP.as_bytes()));

    // The stop button stops the pump; the tank filling up too.
    assert_eq!(pins(&t.pin("%IX0.1", 1.0)), [("%QX0.0".into(), 0.0)]);
    assert_eq!(pins(&t.pin("%IX0.1", 0.0)), [("%QX0.0".into(), 1.0)]);
    assert_eq!(pins(&t.pin("%IW0", 55.0)), [("%QX0.0".into(), 0.0)]);
}

#[test]
fn calls_go_to_enbygg_signed_and_only_for_declared_entities() {
    let mut t = T::new();
    t.deploy(PUMP);
    let out = t.state("binary_sensor.dark", "on");
    let call = out
        .iter()
        .find_map(|o| match o {
            Output::Publish { topic, payload, .. } if topic.ends_with("/call") => Some(payload),
            _ => None,
        })
        .unwrap();
    let (_, call) = open(Some(KEY), 0, call).unwrap();
    assert_eq!(call["service"], "turn_on");
    assert_eq!(call["entity_id"], "light.hall");
    // States of entities the program does not read are ignored.
    assert!(
        t.state("light.other", "on")
            .iter()
            .all(|o| !matches!(o, Output::Publish { topic, .. } if topic.ends_with("/call")))
    );
}

#[test]
fn refuses_unsigned_forged_and_replayed_messages() {
    let mut t = T::new();
    let msg = json!({"name": "x", "source": PUMP, "hash": sha256_hex(PUMP.as_bytes())});
    for payload in [
        seal(None, 1, &msg),
        seal(Some(b"another key"), 2, &msg),
        b"not json".to_vec(),
    ] {
        let out = t.send(Input::Message {
            topic: format!("enbygg/plc/{ID}/program"),
            payload,
        });
        assert_eq!(published(&out, "ack")[0]["ok"], false);
        assert!(pins(&out).is_empty());
    }
    let replay = seal(Some(KEY), 5, &msg);
    let topic = format!("enbygg/plc/{ID}/program");
    let first = t.send(Input::Message {
        topic: topic.clone(),
        payload: replay.clone(),
    });
    assert_eq!(published(&first, "ack")[0]["ok"], true);
    // The broker hands the retained program back at every reconnect: ignored quietly.
    let again = t.send(Input::Message {
        topic: topic.clone(),
        payload: replay,
    });
    assert!(published(&again, "ack").is_empty());
    // An old command, recorded and sent again, is refused.
    let stop = seal(Some(KEY), 3, &json!({"cmd": "stop"}));
    let out = t.send(Input::Message {
        topic: format!("enbygg/plc/{ID}/cmd"),
        payload: stop,
    });
    assert!(out.iter().any(
        |o| matches!(o, Output::Log { warn: true, text } if text.contains("old or repeated"))
    ));
    assert_eq!(t.node.handle(Input::Tick, clock(0.0)).len(), 0);
}

#[test]
fn a_node_without_a_key_accepts_unsigned_messages_and_says_so() {
    let mut t = T::boot(config(None), Stored::default());
    assert_eq!(last_status(&t.out)["secured"], false);
    let msg = json!({"name": "pump", "source": PUMP, "hash": sha256_hex(PUMP.as_bytes())});
    let out = t.send(Input::Message {
        topic: format!("enbygg/plc/{ID}/program"),
        payload: seal(None, 1, &msg),
    });
    assert_eq!(published(&out, "ack")[0]["ok"], true);
}

#[test]
fn refuses_programs_for_io_the_node_does_not_have() {
    let mut t = T::new();
    let out = t.deploy("PROGRAM P VAR x AT %QX5.0 : BOOL; END_VAR x := TRUE; END_PROGRAM");
    let ack = &published(&out, "ack")[0];
    assert!(
        ack["error"].as_str().unwrap().contains("no %QX5.0"),
        "{ack}"
    );
    let out = t.deploy("PROGRAM P VAR x AT %IX0.1 : BOOL; END_VAR x := TRUE; END_PROGRAM");
    let ack = &published(&out, "ack")[0];
    assert!(
        ack["error"].as_str().unwrap().contains("is an input"),
        "{ack}"
    );
    let out = t.deploy("PROGRAM P x := ; END_PROGRAM");
    assert_eq!(published(&out, "ack")[0]["ok"], false);
    let bad_hash = json!({"name": "p", "source": PUMP, "hash": "00"});
    let payload = t.signed(&bad_hash);
    let out = t.send(Input::Message {
        topic: format!("enbygg/plc/{ID}/program"),
        payload,
    });
    assert!(
        published(&out, "ack")[0]["error"]
            .as_str()
            .unwrap()
            .contains("hash")
    );
}

#[test]
fn stop_sets_safe_outputs_and_run_resumes() {
    let mut t = T::new();
    t.pin("%IW0", 10.0);
    t.deploy(PUMP);
    let out = t.cmd(json!({"cmd": "stop"}));
    assert_eq!(pins(&out), [("%QX0.0".into(), 0.0)]);
    assert_eq!(last_status(&out)["state"], "stopped");
    // Inputs change while stopped: nothing moves.
    assert!(pins(&t.pin("%IW0", 5.0)).is_empty());
    // Running again writes the whole output image: the pump comes back on.
    let out = t.cmd(json!({"cmd": "run"}));
    assert_eq!(
        published(&out, "status").last().unwrap()["state"],
        "running"
    );
    assert_eq!(pins(&out), [("%QX0.0".into(), 1.0)]);
}

#[test]
fn a_fault_stops_the_program_with_safe_outputs() {
    let mut t = T::new();
    t.pin("%IW0", 10.0);
    let src = "PROGRAM Ratio VAR level AT %IW0 : INT; pump AT %QX0.0 : BOOL; valve AT %QX0.1 : BOOL; r : INT; END_VAR
               r := 100 / level; pump := r > 5; valve := FALSE; END_PROGRAM";
    let out = t.deploy(src);
    assert!(pins(&out).contains(&("%QX0.0".into(), 1.0)));
    let out = t.pin("%IW0", 0.0);
    assert_eq!(pins(&out), [("%QX0.0".into(), 0.0), ("%QX0.1".into(), 1.0)]);
    let status = last_status(&out);
    assert_eq!(status["state"], "faulted");
    assert!(
        status["error"].as_str().unwrap().contains("Ratio"),
        "{status}"
    );
    // Run starts it again from the deployed source: r = 5, so the pump stays off, and the
    // valve leaves its safe value.
    t.pin("%IW0", 20.0);
    let out = t.cmd(json!({"cmd": "run"}));
    assert_eq!(
        published(&out, "status").last().unwrap()["state"],
        "running"
    );
    assert_eq!(pins(&out), [("%QX0.1".into(), 0.0)]);
}

#[test]
fn boots_its_saved_program_without_the_server() {
    let mut t = T::new();
    t.pin("%IW0", 10.0);
    t.deploy(PUMP);
    let program = saved(&t.out, "program").cloned();
    // Power cycle: no Connected, no server. The tank is full, so the pump stays off from the
    // first scan; it starts when the level drops.
    let stored = Stored {
        program,
        retained: None,
        counter: 1,
        out_base: 0,
        bus: None,
    };
    let mut t = T::offline(
        config(Some(KEY)),
        stored,
        &[("%IW0", 80.0), ("%IX0.1", 0.0)],
    );
    assert!(
        !t.out
            .iter()
            .any(|o| matches!(o, Output::Log { warn: true, .. })),
        "{:?}",
        t.out
    );
    t.at(0.5);
    assert_eq!(
        pins(&t.out),
        [("%QX0.0".into(), 0.0), ("%QX0.1".into(), 1.0)]
    );
    assert_eq!(pins(&t.pin("%IW0", 12.0)), [("%QX0.0".into(), 1.0)]);
}

#[test]
fn retain_values_are_saved_and_restored() {
    let mut t = T::new();
    t.pin("%IW0", 50.0);
    t.deploy(PUMP);
    for level in [10.0, 50.0, 10.0, 50.0, 10.0] {
        t.pin("%IW0", level);
    }
    t.at(61.0); // the minute's status saves RETAIN values that changed
    assert_eq!(
        saved(&t.out, "retained").unwrap()["pump/Pump/starts"],
        json!(3)
    );
    let stored = Stored {
        program: saved(&t.out, "program").cloned(),
        retained: saved(&t.out, "retained").cloned(),
        counter: 10,
        out_base: 0,
        bus: None,
    };
    // After a power cycle the count goes on from 3.
    let mut t = T::offline(
        config(Some(KEY)),
        stored,
        &[("%IW0", 50.0), ("%IX0.1", 0.0)],
    );
    t.pin("%IW0", 10.0);
    t.at(61.0);
    assert_eq!(
        saved(&t.out, "retained").unwrap()["pump/Pump/starts"],
        json!(4)
    );
}

#[test]
fn forcing_overrides_pins_until_released() {
    let mut t = T::new();
    t.pin("%IW0", 10.0);
    t.deploy(PUMP);
    // Force the stop button on: the pump stops although the real button is not pressed.
    let out = t.cmd(json!({"cmd": "force", "addr": "%IX0.1", "value": true}));
    assert_eq!(pins(&out), [("%QX0.0".into(), 0.0)]);
    assert_eq!(last_status(&out)["forced"], json!(["%IX0.1"]));
    assert!(
        pins(&t.pin("%IX0.1", 0.0)).is_empty(),
        "the real reading does not get through"
    );
    let out = t.cmd(json!({"cmd": "release", "addr": "%IX0.1"}));
    assert_eq!(pins(&out), [("%QX0.0".into(), 1.0)]);
    // A forced output keeps its value whatever the program writes.
    t.cmd(json!({"cmd": "force", "addr": "%QX0.0", "value": 0}));
    assert!(pins(&t.pin("%IW0", 11.0)).is_empty());
}

#[test]
fn watching_sends_live_values_for_a_minute() {
    let mut t = T::new();
    t.pin("%IW0", 33.0);
    t.deploy(PUMP);
    let out = t.cmd(json!({"cmd": "watch"}));
    let m = &published(&out, "monitor")[0];
    assert_eq!(m["io"]["%IW0"]["value"], 33.0);
    assert_eq!(m["io"]["%QX0.0"]["value"], 1.0);
    t.out.clear();
    t.at(5.0);
    assert!(published(&t.out, "monitor").len() >= 4);
    t.at(70.0);
    t.out.clear();
    t.at(75.0);
    assert!(published(&t.out, "monitor").is_empty());
}

#[test]
fn the_nodes_own_counter_keeps_growing_across_reboots() {
    let mut t = T::new();
    t.deploy(PUMP);
    let base = saved(&t.out, "out_base").cloned().unwrap();
    assert_eq!(base, json!(1000));
    let first_call = |t: &T| {
        t.out.iter().rev().find_map(|o| match o {
            Output::Publish { topic, payload, .. } if topic.ends_with("/call") => {
                serde_json::from_slice::<Json>(payload).ok()?["c"].as_u64()
            }
            _ => None,
        })
    };
    t.state("binary_sensor.dark", "on");
    assert_eq!(first_call(&t), Some(1));
    // After a reboot the node starts where it saved, above everything it may have sent.
    let stored = Stored {
        program: saved(&t.out, "program").cloned(),
        out_base: 1000,
        ..Default::default()
    };
    let mut t = T::offline(
        config(Some(KEY)),
        stored,
        &[("%IW0", 50.0), ("%IX0.1", 0.0)],
    );
    assert_eq!(saved(&t.out, "out_base"), Some(&json!(2000)));
    t.send(Input::Connected);
    t.state("binary_sensor.dark", "on");
    assert_eq!(first_call(&t), Some(1001));
}

#[test]
fn node_keys_derive_from_the_master_key() {
    use crate::protocol::{from_hex, node_key, to_hex};
    let a = node_key(b"master", "a0b1c2d3e4f5");
    assert_ne!(a, node_key(b"master", "a0b1c2d3e4f6"));
    assert_eq!(from_hex(&to_hex(&a)).unwrap(), a);
    assert_eq!(from_hex("0aFF").unwrap(), [10, 255]);
    assert!(from_hex("abc").is_none() && from_hex("zz").is_none());
}
