#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use enbygg_plugin::entity::{Command, EntityState, Kind, StateClass};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, ErrorKind, Event, NetError};
use enbygg_zwave::frame::{self, Frame, Kind as FrameKind, Parsed, Parser};
use serde_json::json;

use crate::{CONN, T_ACK, T_REPLY, T_RETRY, Zwave};

type H = Harness<Zwave>;

const SERIAL: &str = "/dev/ttyACM0";
/// A made-up home ID.
const HOME: [u8; 4] = [0xC0, 0xFF, 0xEE, 0x01];

/// A Z-Wave stick and its network, answering as an Aeotec Z-Stick Gen5 with SDK 4.54 does:
/// node 4 a metering plug, 6 a dimmer, 8 a sleeping door sensor, 9 a two-channel relay.
struct Stick {
    parser: Parser,
    plug: bool,
    dimmer: u8,
    relays: [bool; 2],
    /// Node 8 is awake (after its Wake Up Notification).
    awake: bool,
    /// Nodes that do not answer.
    gone: Vec<u8>,
    /// Answer the next N frames with CAN instead of an ACK.
    can: u8,
    /// Every command sent to a node: (node, command).
    sent: Vec<(u8, Vec<u8>)>,
    /// Functions requested, in order.
    funcs: Vec<u8>,
    /// How many of the plugin's actions it has read.
    seen: usize,
    /// Listening for a device to add (`Some(true)`) or remove, with the callback ID.
    pairing: Option<(bool, u8)>,
    /// Nodes whose Manufacturer Specific Report is lost.
    no_manufacturer: Vec<u8>,
    /// Functions the stick ignores (no ACK, nothing).
    deaf: Vec<u8>,
}

impl Default for Stick {
    fn default() -> Self {
        Self {
            parser: Parser::default(),
            plug: true,
            dimmer: 30,
            relays: [false, true],
            awake: false,
            gone: Vec::new(),
            can: 0,
            sent: Vec::new(),
            funcs: Vec::new(),
            seen: 0,
            pairing: None,
            no_manufacturer: Vec::new(),
            deaf: Vec::new(),
        }
    }
}

fn response(func: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = frame::request(func, payload);
    f[2] = 0x01;
    let n = f.len();
    f[n - 1] = frame::checksum(&f[1..n - 1]);
    f
}

fn from_node(node: u8, cmd: &[u8]) -> Vec<u8> {
    let mut p = vec![0x00, node, u8::try_from(cmd.len()).unwrap()];
    p.extend_from_slice(cmd);
    frame::request(0x04, &p)
}

fn node_info(node: u8, generic: u8, ccs: &[u8]) -> Vec<u8> {
    let mut p = vec![
        0x84,
        node,
        u8::try_from(ccs.len() + 3).unwrap(),
        0x04,
        generic,
        0x01,
    ];
    p.extend_from_slice(ccs);
    frame::request(0x49, &p)
}

impl Stick {
    /// The stick's answer to the bytes the plugin wrote.
    fn answer(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for p in self.parser.push(bytes) {
            let Parsed::Frame(Frame::Data {
                kind: FrameKind::Request,
                func,
                payload,
            }) = p
            else {
                continue;
            };
            if self.deaf.contains(&func) {
                continue;
            }
            if self.can > 0 {
                self.can -= 1;
                out.push(frame::CAN);
                continue;
            }
            out.push(frame::ACK);
            self.funcs.push(func);
            match func {
                0x15 => out.extend(response(0x15, b"Z-Wave 4.54\0\x01")),
                0x20 => {
                    let mut id = HOME.to_vec();
                    id.push(1);
                    out.extend(response(0x20, &id));
                }
                0x02 => {
                    let mut p = vec![0x05, 0x08, 29, 0b1010_1001, 0b0000_0001];
                    p.extend([0; 27]);
                    p.extend([0x05, 0x00]);
                    out.extend(response(0x02, &p));
                }
                0x4A | 0x4B => {
                    let adding = func == 0x4A;
                    match (payload[0], payload[1]) {
                        (0xC1, cb) => {
                            self.pairing = Some((adding, cb));
                            out.extend(frame::request(func, &[cb, 0x01, 0, 0]));
                        }
                        // The stop after "protocol done": done.
                        (0x05, cb) if cb != 0 => {
                            out.extend(frame::request(func, &[cb, 0x06, 10, 0]));
                        }
                        _ => self.pairing = None,
                    }
                }
                0x41 => {
                    let info: &[u8] = match payload[0] {
                        4 => &[0xD3, 0x9C, 0x01, 0x04, 0x10, 0x01],
                        6 => &[0xD3, 0x9C, 0x01, 0x04, 0x11, 0x01],
                        8 => &[0x52, 0x9C, 0x01, 0x04, 0x20, 0x01],
                        9 => &[0xD3, 0x9C, 0x01, 0x04, 0x10, 0x01],
                        10 => &[0x52, 0x9C, 0x01, 0x04, 0x21, 0x01],
                        _ => &[0; 6],
                    };
                    out.extend(response(0x41, info));
                }
                0x60 => {
                    let node = payload[0];
                    out.extend(response(0x60, &[0x01]));
                    match node {
                        4 => out.extend(node_info(4, 0x10, &[0x5E, 0x25, 0x32, 0x72, 0x85, 0x86])),
                        6 => out.extend(node_info(6, 0x11, &[0x26, 0x72, 0x85])),
                        8 if self.awake => {
                            out.extend(node_info(8, 0x20, &[0x30, 0x80, 0x84, 0x85, 0x71, 0x6C]));
                        }
                        9 => out.extend(node_info(9, 0x10, &[0x60, 0x8E, 0x72, 0x25])),
                        _ => out.extend(frame::request(0x49, &[0x81, 0x00, 0x00])),
                    }
                }
                0x13 => {
                    let node = payload[0];
                    let len = usize::from(payload[1]);
                    let cmd = payload[2..2 + len].to_vec();
                    let callback = payload[3 + len];
                    out.extend(response(0x13, &[0x01]));
                    self.sent.push((node, cmd.clone()));
                    let reachable = !self.gone.contains(&node) && (node != 8 || self.awake);
                    out.extend(frame::request(
                        0x13,
                        &[callback, if reachable { 0x00 } else { 0x01 }],
                    ));
                    if reachable {
                        for reply in self.device(node, &cmd) {
                            out.extend(from_node(node, &reply));
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    /// What a node answers to a command.
    fn device(&mut self, node: u8, cmd: &[u8]) -> Vec<Vec<u8>> {
        match (node, cmd) {
            (n, [0x72, 0x04]) if self.no_manufacturer.contains(&n) => vec![],
            (_, [0x72, 0x04]) => vec![vec![0x72, 0x05, 0x00, 0x86, 0x00, 0x03, 0x00, 0x60]],
            (4, [0x25, 0x02]) => vec![vec![0x25, 0x03, if self.plug { 0xFF } else { 0x00 }]],
            (4, [0x25, 0x01, v]) => {
                self.plug = *v != 0;
                vec![]
            }
            (4, [0x32, 0x03]) => vec![vec![0x32, 0x04, 0x01, 0b0000_0101]],
            // kWh: 12.345; W: 1.093 (as node 4 of a real network reports it).
            (4, [0x32, 0x01, 0x00]) => vec![vec![0x32, 0x02, 0x21, 0x64, 0x00, 0x00, 0x30, 0x39]],
            (4, [0x32, 0x01, ..]) => vec![vec![0x32, 0x02, 0x21, 0x74, 0x00, 0x00, 0x04, 0x45]],
            (6, [0x26, 0x02]) => vec![vec![0x26, 0x03, self.dimmer]],
            (6, [0x26, 0x01, v]) => {
                self.dimmer = if *v == 0xFF { 99 } else { *v };
                vec![]
            }
            (8, [0x30, 0x02]) => vec![vec![0x30, 0x03, 0x00, 0x0A]],
            (8, [0x80, 0x02]) => vec![vec![0x80, 0x03, 0x5A]],
            // Node 10, a sleeping multisensor that was just added.
            (10, [0x31, 0x01]) => vec![vec![0x31, 0x02, 0x01]],
            (10, [0x31, 0x04, ..]) => vec![vec![0x31, 0x05, 0x01, 0x22, 0x00, 0xD7]],
            (10, [0x80, 0x02]) => vec![vec![0x80, 0x03, 0x64]],
            (10, [0x84, 0x05]) => vec![vec![0x84, 0x06, 0x00, 0x0E, 0x10, 0x00]],
            (9, [0x60, 0x07]) => vec![vec![0x60, 0x08, 0x00, 0x02]],
            (9, [0x60, 0x09, e]) => vec![vec![0x60, 0x0A, *e, 0x10, 0x01, 0x25, 0x32]],
            (9, [0x60, 0x0D, 0x00, e, 0x25, 0x02]) => {
                let on = self.relays[usize::from(*e - 1)];
                vec![vec![
                    0x60,
                    0x0D,
                    *e,
                    0x00,
                    0x25,
                    0x03,
                    if on { 0xFF } else { 0x00 },
                ]]
            }
            (9, [0x60, 0x0D, 0x00, e, 0x25, 0x01, v]) => {
                self.relays[usize::from(*e - 1)] = *v != 0;
                vec![]
            }
            _ => vec![],
        }
    }
}

impl Stick {
    /// A device's pairing button is pressed: the steps the stick reports.
    fn press(&self, node: u8) -> Vec<u8> {
        let Some((adding, cb)) = self.pairing else {
            return Vec::new();
        };
        let func = if adding { 0x4A } else { 0x4B };
        let mut out = frame::request(func, &[cb, 0x02, 0, 0]);
        if adding {
            out.extend(frame::request(
                func,
                &[
                    cb, 0x03, node, 8, 0x04, 0x21, 0x01, 0x31, 0x80, 0x84, 0x72, 0x85,
                ],
            ));
            out.extend(frame::request(func, &[cb, 0x05, node, 0]));
        } else {
            out.extend(frame::request(func, &[cb, 0x03, node, 0]));
            out.extend(frame::request(func, &[cb, 0x06, node, 0]));
        }
        out
    }
}

fn pick(h: &mut H, option: &str) {
    h.send(Event::Command {
        entity: "pairing".into(),
        command: Command::SelectOption {
            option: option.into(),
        },
    });
}

fn text(h: &H, key: &str) -> Option<String> {
    match h.state(key) {
        Some(EntityState::Text { value }) => value.clone(),
        _ => None,
    }
}

/// Let the plugin and the stick talk until neither has anything to say; timers for retries
/// run.
fn run(h: &mut H, stick: &mut Stick) {
    for _ in 0..1_000 {
        let out: Vec<u8> = h.actions[stick.seen..]
            .iter()
            .filter_map(|a| match a {
                Action::Send { conn: CONN, data } => Some(data.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        stick.seen = h.actions.len();
        let reply = stick.answer(&out);
        if !reply.is_empty() {
            h.send(Event::Received {
                conn: CONN,
                data: reply,
            });
            continue;
        }
        // Nothing to answer: time passes until the plugin's next retry or time-out.
        let next = [T_ACK, T_REPLY, T_RETRY]
            .iter()
            .filter_map(|t| h.timers.get(t).copied())
            .min();
        match next {
            Some(due) => h.advance(due - h.now_ms),
            None => return,
        }
    }
    panic!("the plugin and the stick never went quiet");
}

fn started(stick: &mut Stick) -> H {
    let mut h = H::new();
    h.start(json!({"serial": SERIAL}));
    assert!(matches!(
        h.actions.last(),
        Some(Action::Serial { conn: CONN, path, baud: 115_200 }) if path == SERIAL
    ));
    h.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    run(&mut h, stick);
    h
}

fn on(h: &H, key: &str) -> Option<bool> {
    match h.state(key) {
        Some(EntityState::On { on }) => *on,
        Some(EntityState::Light { on, .. }) => *on,
        _ => None,
    }
}

fn name(h: &H, key: &str) -> String {
    h.entities[key].name.clone()
}

#[test]
fn the_network_is_read_and_its_devices_become_entities() {
    let mut stick = Stick::default();
    let h = started(&mut stick);
    let msgs = h.messages().join("\n");
    assert!(msgs.contains("Z-Wave 4.54"), "{msgs}");
    assert!(
        msgs.contains("c0ffee01: 4 node(s) besides the stick: 4, 6, 8, 9"),
        "{msgs}"
    );

    // The plug: switch, energy and power, under its manufacturer.
    assert_eq!(on(&h, "4-0-switch"), Some(true));
    assert_eq!(name(&h, "4-0-switch"), "Z-Wave node 4");
    let device = h.entities["4-0-switch"].device.clone().unwrap();
    assert_eq!(device.manufacturer.as_deref(), Some("Aeotec"));
    assert_eq!(h.number("4-0-meter-1-0"), Some(12.345));
    assert_eq!(h.number("4-0-meter-1-2"), Some(1.093));
    assert!(matches!(
        &h.entities["4-0-meter-1-0"].kind,
        Kind::Sensor { unit: Some(u), state_class: Some(StateClass::TotalIncreasing), .. } if u == "kWh"
    ));
    assert_eq!(name(&h, "4-0-meter-1-2"), "Z-Wave node 4 power");

    // The dimmer: a light at 30 % of 99.
    assert!(matches!(
        h.state("6-0-light"),
        Some(EntityState::Light {
            on: Some(true),
            brightness: Some(77),
            ..
        })
    ));
    // The relay's two channels, not its root.
    assert_eq!(on(&h, "9-1-switch"), Some(false));
    assert_eq!(on(&h, "9-2-switch"), Some(true));
    assert_eq!(name(&h, "9-2-switch"), "Z-Wave node 9 2");
    assert!(!h.entities.contains_key("9-0-switch"));

    // Each listening node got the controller in its lifeline.
    assert!(stick.sent.contains(&(4, vec![0x85, 0x01, 0x01, 0x01])));
    assert!(
        stick
            .sent
            .contains(&(9, vec![0x8E, 0x01, 0x01, 0x00, 0x01, 0x00]))
    );
    // The sleeping one was not disturbed.
    assert!(!stick.sent.iter().any(|(n, _)| *n == 8));
    assert!(!h.entities.keys().any(|k| k.starts_with("8-")));
    assert!(msgs.contains("node 8 sleeps"), "{msgs}");
}

#[test]
fn switches_and_dimmers_are_commanded() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    h.send(Event::Command {
        entity: "4-0-switch".into(),
        command: Command::TurnOff { transition: None },
    });
    run(&mut h, &mut stick);
    assert!(!stick.plug);
    assert_eq!(on(&h, "4-0-switch"), Some(false));

    h.send(Event::Command {
        entity: "6-0-light".into(),
        command: Command::TurnOn {
            brightness: Some(128),
            color_temp_kelvin: None,
            transition: None,
        },
    });
    run(&mut h, &mut stick);
    assert_eq!(stick.dimmer, 50);
    assert!(matches!(
        h.state("6-0-light"),
        Some(EntityState::Light {
            on: Some(true),
            brightness: Some(129),
            ..
        })
    ));
    h.send(Event::Command {
        entity: "6-0-light".into(),
        command: Command::TurnOff { transition: None },
    });
    run(&mut h, &mut stick);
    assert_eq!(on(&h, "6-0-light"), Some(false));

    // A channel of the relay, through Multi Channel.
    h.send(Event::Command {
        entity: "9-1-switch".into(),
        command: Command::TurnOn {
            brightness: None,
            color_temp_kelvin: None,
            transition: None,
        },
    });
    run(&mut h, &mut stick);
    assert_eq!(stick.relays, [true, true]);
    assert_eq!(on(&h, "9-1-switch"), Some(true));
}

#[test]
fn a_sleeping_device_is_learned_when_it_wakes_up() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    stick.awake = true;
    h.send(Event::Received {
        conn: CONN,
        data: from_node(8, &[0x84, 0x07]),
    });
    run(&mut h, &mut stick);
    assert_eq!(on(&h, "8-0-binary-10"), Some(false));
    assert_eq!(name(&h, "8-0-binary-10"), "Z-Wave node 8 door");
    assert_eq!(h.number("8-0-battery"), Some(90.0));
    // Told to sleep again, last.
    assert_eq!(stick.sent.last(), Some(&(8, vec![0x84, 0x08])));
    stick.awake = false;

    // A door opening, under Supervision: reported, and the device gets its Supervision Report.
    h.send(Event::Received {
        conn: CONN,
        data: from_node(8, &[0x6C, 0x01, 0x07, 0x03, 0x30, 0x03, 0xFF]),
    });
    stick.awake = true;
    run(&mut h, &mut stick);
    assert_eq!(on(&h, "8-0-binary-10"), Some(true));
    assert!(
        stick
            .sent
            .contains(&(8, vec![0x6C, 0x02, 0x07, 0xFF, 0x00]))
    );

    // Motion, as a notification.
    h.send(Event::Received {
        conn: CONN,
        data: from_node(8, &[0x71, 0x05, 0, 0, 0, 0xFF, 0x07, 0x08, 0x00]),
    });
    assert_eq!(on(&h, "8-0-notification-motion"), Some(true));
    h.send(Event::Received {
        conn: CONN,
        data: from_node(8, &[0x71, 0x05, 0, 0, 0, 0xFF, 0x07, 0x00, 0x01, 0x08]),
    });
    assert_eq!(on(&h, "8-0-notification-motion"), Some(false));
}

#[test]
fn what_was_learned_is_kept_across_a_restart() {
    let mut stick = Stick::default();
    let h = started(&mut stick);
    let stored = h.stored.clone().unwrap();
    assert_eq!(stored["home"], "c0ffee01");
    assert_eq!(
        stored["nodes"]["9"]["endpoints"].as_array().unwrap().len(),
        2
    );

    let mut stick = Stick::default();
    let mut again = H::new();
    again.stored = Some(stored);
    again.start(json!({"serial": SERIAL}));
    again.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    run(&mut again, &mut stick);
    // No node information asked for, no lifeline set again: just the values.
    assert!(!stick.funcs.contains(&0x60), "{:x?}", stick.funcs);
    assert!(!stick.sent.iter().any(|(_, c)| c[0] == 0x85 || c[0] == 0x8E));
    assert_eq!(on(&again, "9-2-switch"), Some(true));
    assert_eq!(again.number("4-0-meter-1-2"), Some(1.093));
}

#[test]
fn a_stick_from_another_network_is_learned_anew() {
    let mut stick = Stick::default();
    let mut h = H::new();
    h.stored = Some(json!({"home": "12345678", "nodes": {"4": {"generic": 16, "ccs": [37]}}}));
    h.start(json!({"serial": SERIAL}));
    h.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    run(&mut h, &mut stick);
    assert!(h.messages().iter().any(|m| m.contains("different network")));
    assert!(stick.funcs.contains(&0x60));
}

#[test]
fn a_can_sends_the_frame_again() {
    let mut stick = Stick {
        can: 2,
        ..Stick::default()
    };
    let h = started(&mut stick);
    // The first two GetVersion frames were cancelled; the third went through, and all the rest.
    assert_eq!(stick.funcs.first(), Some(&0x15));
    assert!(h.messages().iter().any(|m| m.contains("Z-Wave 4.54")));
    assert_eq!(on(&h, "4-0-switch"), Some(true));
}

#[test]
fn a_node_that_stops_answering_is_unavailable_until_it_answers() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    stick.gone.push(4);
    h.send(Event::Command {
        entity: "4-0-switch".into(),
        command: Command::TurnOff { transition: None },
    });
    run(&mut h, &mut stick);
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("node 4 does not answer"))
    );
    assert_eq!(h.state("4-0-switch"), None);
    assert_eq!(h.state("4-0-meter-1-2"), None);
    assert!(
        h.state("6-0-light").is_some(),
        "other nodes are not affected"
    );

    stick.gone.clear();
    h.send(Event::Command {
        entity: "4-0-switch".into(),
        command: Command::TurnOff { transition: None },
    });
    run(&mut h, &mut stick);
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("node 4 answers again"))
    );
    assert_eq!(on(&h, "4-0-switch"), Some(false));
    assert_eq!(h.number("4-0-meter-1-2"), Some(1.093));
}

#[test]
fn reports_are_acknowledged_and_corrupt_frames_refused() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    let from = h.actions.len();
    let mut bad = from_node(4, &[0x25, 0x03, 0x00]);
    *bad.last_mut().unwrap() ^= 0xFF;
    h.send(Event::Received {
        conn: CONN,
        data: bad,
    });
    h.send(Event::Received {
        conn: CONN,
        data: from_node(4, &[0x25, 0x03, 0x00]),
    });
    let written: Vec<Vec<u8>> = h.actions[from..]
        .iter()
        .filter_map(|a| match a {
            Action::Send { data, .. } => Some(data.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(written, [vec![frame::NAK], vec![frame::ACK]]);
    assert_eq!(on(&h, "4-0-switch"), Some(false));
}

#[test]
fn a_lost_stick_makes_everything_unavailable_and_is_reopened() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    h.send(Event::Closed {
        conn: CONN,
        error: Some(NetError::new(ErrorKind::Io, "unplugged")),
    });
    assert!(h.states.values().all(Option::is_none));
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("lost the Z-Wave stick at /dev/ttyACM0"))
    );
    let due = h.timers[&crate::T_RECONNECT];
    h.advance(due - h.now_ms);
    assert!(matches!(h.actions.last(), Some(Action::Serial { .. })));
    let mut stick = Stick {
        seen: h.actions.len(),
        ..Stick::default()
    };
    h.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    run(&mut h, &mut stick);
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("in contact with the Z-Wave stick"))
    );
    assert_eq!(on(&h, "4-0-switch"), Some(true));
}

#[test]
fn a_bridge_over_tcp_works_like_the_port() {
    let mut h = H::new();
    h.start(json!({"host": "192.168.1.5"}));
    assert!(matches!(
        h.actions.last(),
        Some(Action::Connect { conn: CONN, host, port: 4001, tls: None }) if host == "192.168.1.5"
    ));
}

#[test]
fn without_a_port_it_says_what_to_set() {
    let mut h = H::new();
    h.start(json!({}));
    let fail = h.actions.iter().find_map(|a| match a {
        Action::Fail { message } => Some(message.clone()),
        _ => None,
    });
    assert!(fail.unwrap().contains("set `serial`"));
}

#[test]
fn levels_and_brightness_convert_both_ways() {
    assert_eq!(crate::brightness(99), 255);
    assert_eq!(crate::brightness(0), 0);
    assert_eq!(crate::level(255), 99);
    assert_eq!(crate::level(1), 1, "dim, but not off");
    let all: BTreeMap<u8, u8> = (1..=99)
        .map(|l| (l, crate::level(crate::brightness(l))))
        .collect();
    assert!(all.iter().all(|(l, back)| l == back));
}

#[test]
fn reports_before_the_network_is_read_wait_for_the_device_to_be_known() {
    let mut stick = Stick::default();
    let mut h = H::new();
    h.start(json!({"serial": SERIAL}));
    h.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    // The plug reports its power on its own, before the stick has said which network it is.
    h.send(Event::Received {
        conn: CONN,
        data: from_node(4, &[0x32, 0x02, 0x21, 0x74, 0x00, 0x00, 0x04, 0x45]),
    });
    assert!(h.entities.is_empty());
    run(&mut h, &mut stick);
    let devices: Vec<_> = h
        .entities
        .values()
        .filter(|e| e.key.starts_with("4-"))
        .map(|e| e.device.clone().unwrap())
        .collect();
    assert!(devices.iter().all(|d| d.key == "zwave-c0ffee01-4"));
    assert!(
        devices
            .iter()
            .all(|d| d.manufacturer.as_deref() == Some("Aeotec"))
    );
}

#[test]
fn a_device_is_added_from_enbygg_and_read_at_once() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    assert_eq!(text(&h, "pairing").as_deref(), Some("off"));
    pick(&mut h, "add a device");
    run(&mut h, &mut stick);
    assert_eq!(text(&h, "pairing").as_deref(), Some("add a device"));
    assert!(stick.pairing.is_some());
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("ready to add a device"))
    );

    let steps = stick.press(10);
    h.send(Event::Received {
        conn: CONN,
        data: steps,
    });
    run(&mut h, &mut stick);
    assert!(stick.pairing.is_none(), "the stick is back to normal");
    assert_eq!(text(&h, "pairing").as_deref(), Some("off"));
    assert!(h.messages().iter().any(|m| m.contains("added node 10")));
    // Asleep by nature, but awake after being added: read now, its wake-ups sent to us, then
    // told to sleep.
    assert_eq!(h.number("10-0-sensor-1"), Some(21.5));
    assert_eq!(h.number("10-0-battery"), Some(100.0));
    assert!(
        stick
            .sent
            .contains(&(10, vec![0x84, 0x04, 0x00, 0x0E, 0x10, 0x01]))
    );
    assert!(stick.sent.contains(&(10, vec![0x85, 0x01, 0x01, 0x01])));
    assert_eq!(stick.sent.last(), Some(&(10, vec![0x84, 0x08])));
    assert!(h.stored.as_ref().unwrap()["nodes"]["10"].is_object());
}

#[test]
fn a_device_is_removed_with_its_entities() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    pick(&mut h, "remove a device");
    run(&mut h, &mut stick);
    let steps = stick.press(4);
    h.send(Event::Received {
        conn: CONN,
        data: steps,
    });
    run(&mut h, &mut stick);
    assert!(h.messages().iter().any(|m| m.contains("removed node 4")));
    assert!(!h.entities.keys().any(|k| k.starts_with("4-")));
    assert!(h.entities.contains_key("6-0-light"));
    assert!(h.stored.as_ref().unwrap()["nodes"].get("4").is_none());
    assert!(stick.pairing.is_none());
    assert_eq!(text(&h, "pairing").as_deref(), Some("off"));
}

#[test]
fn listening_for_a_device_stops_by_itself_or_when_told() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    pick(&mut h, "add a device");
    run(&mut h, &mut stick);
    // Commands wait while the stick listens.
    h.send(Event::Command {
        entity: "4-0-switch".into(),
        command: Command::TurnOff { transition: None },
    });
    run(&mut h, &mut stick);
    assert!(stick.plug);
    h.advance(60_000);
    run(&mut h, &mut stick);
    assert!(stick.pairing.is_none());
    assert!(
        h.messages()
            .iter()
            .any(|m| m.contains("no device was found"))
    );
    assert_eq!(text(&h, "pairing").as_deref(), Some("off"));
    assert!(!stick.plug, "and are sent after");

    pick(&mut h, "remove a device");
    run(&mut h, &mut stick);
    assert!(stick.pairing.is_some());
    pick(&mut h, "off");
    run(&mut h, &mut stick);
    assert!(stick.pairing.is_none());
}

/// Started, with node 8 (the sleeping door sensor) woken up and read.
fn with_8_read(stick: &mut Stick) -> H {
    let mut h = started(stick);
    stick.awake = true;
    h.send(Event::Received {
        conn: CONN,
        data: from_node(8, &[0x84, 0x07]),
    });
    run(&mut h, stick);
    stick.awake = false;
    assert_eq!(h.number("8-0-battery"), Some(90.0));
    h
}

/// The SendData frames the plugin wrote since action `from`, by command.
fn written(h: &H, from: usize) -> Vec<Vec<u8>> {
    h.actions[from..]
        .iter()
        .filter_map(|a| match a {
            Action::Send { conn: CONN, data } if data.len() > 6 && data[3] == 0x13 => {
                let len = usize::from(data[5]);
                Some(data[6..6 + len].to_vec())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn a_late_ack_leaves_no_retry_for_the_next_frame() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    let from = h.actions.len();
    stick.seen = from;
    // Switch Set, then Get. The stick's ACK for the Set comes after the ACK time-out, so a
    // retry is due when the Set is answered and the Get goes out.
    h.send(Event::Command {
        entity: "4-0-switch".into(),
        command: Command::TurnOff { transition: None },
    });
    let due = h.timers[&T_ACK];
    h.advance(due - h.now_ms);
    assert!(h.timers.contains_key(&T_RETRY));
    let out: Vec<u8> = h.actions[stick.seen..]
        .iter()
        .filter_map(|a| match a {
            Action::Send { conn: CONN, data } => Some(data.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    stick.seen = h.actions.len();
    let reply = stick.answer(&out);
    h.send(Event::Received {
        conn: CONN,
        data: reply,
    });
    assert_eq!(written(&h, from).last(), Some(&vec![0x25, 0x02]));
    assert!(!h.timers.contains_key(&T_RETRY));
    // Before the Get's own ACK time-out, it went out once.
    h.advance(1_500);
    let gets = written(&h, from)
        .iter()
        .filter(|c| **c == [0x25, 0x02])
        .count();
    assert_eq!(gets, 1);
}

#[test]
fn a_saved_node_without_its_manufacturer_is_asked_again() {
    let mut stick = Stick::default();
    let h = started(&mut stick);
    let mut stored = h.stored.clone().unwrap();
    stored["nodes"]["4"]
        .as_object_mut()
        .unwrap()
        .remove("manufacturer");

    // Asked again after the restart, and its entities come.
    let mut stick = Stick::default();
    let mut again = H::new();
    again.stored = Some(stored.clone());
    again.start(json!({"serial": SERIAL}));
    again.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    run(&mut again, &mut stick);
    assert!(stick.sent.contains(&(4, vec![0x72, 0x04])));
    assert_eq!(on(&again, "4-0-switch"), Some(true));
    let device = again.entities["4-0-switch"].device.clone().unwrap();
    assert!(device.manufacturer.is_some(), "{device:?}");

    // A node that never answers is asked twice; then its entities come without it.
    let mut stick = Stick {
        no_manufacturer: vec![4],
        ..Stick::default()
    };
    let mut again = H::new();
    again.stored = Some(stored);
    again.start(json!({"serial": SERIAL}));
    again.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    run(&mut again, &mut stick);
    let asked = stick
        .sent
        .iter()
        .filter(|s| **s == (4, vec![0x72, 0x04]))
        .count();
    assert_eq!(asked, 2);
    assert_eq!(on(&again, "4-0-switch"), Some(true));
    assert_eq!(again.number("4-0-meter-1-2"), Some(1.093));
}

#[test]
fn a_lifeline_that_was_not_delivered_is_set_later() {
    let mut stick = Stick {
        gone: vec![4],
        ..Stick::default()
    };
    let mut h = started(&mut stick);
    assert_eq!(h.stored.as_ref().unwrap()["nodes"]["4"]["lifeline"], false);
    assert!(!h.entities.contains_key("4-0-switch"));
    // It is back, and reports: it is asked again for what it didn't get.
    stick.gone.clear();
    h.send(Event::Received {
        conn: CONN,
        data: from_node(4, &[0x25, 0x03, 0xFF]),
    });
    run(&mut h, &mut stick);
    let lifelines = stick
        .sent
        .iter()
        .filter(|s| **s == (4, vec![0x85, 0x01, 0x01, 0x01]))
        .count();
    // Once while it was gone, once now.
    assert_eq!(lifelines, 2);
    assert_eq!(h.stored.as_ref().unwrap()["nodes"]["4"]["lifeline"], true);
    // Its report waited for its name; its next one makes the entity.
    h.send(Event::Received {
        conn: CONN,
        data: from_node(4, &[0x25, 0x03, 0xFF]),
    });
    assert_eq!(on(&h, "4-0-switch"), Some(true));
}

#[test]
fn a_sleeping_device_stays_awake_for_what_its_answers_lead_to() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    pick(&mut h, "add a device");
    run(&mut h, &mut stick);
    let steps = stick.press(10);
    h.send(Event::Received {
        conn: CONN,
        data: steps,
    });
    run(&mut h, &mut stick);
    // The Get for the sensor type it said it has went out before it was told to sleep.
    let to_10: Vec<&Vec<u8>> = stick
        .sent
        .iter()
        .filter(|(n, _)| *n == 10)
        .map(|(_, c)| c)
        .collect();
    let get = to_10.iter().position(|c| **c == [0x31, 0x04, 0x01, 0x00]);
    let sleep = to_10.iter().position(|c| **c == [0x84, 0x08]);
    assert!(get.is_some() && get < sleep, "{to_10:x?}");
    assert_eq!(sleep, Some(to_10.len() - 1));
}

#[test]
fn a_sleeping_device_is_sent_back_to_sleep_when_its_node_information_never_comes() {
    let mut stick = Stick {
        deaf: vec![0x60],
        ..Stick::default()
    };
    let mut h = started(&mut stick);
    stick.awake = true;
    h.send(Event::Received {
        conn: CONN,
        data: from_node(8, &[0x84, 0x07]),
    });
    run(&mut h, &mut stick);
    assert_eq!(stick.sent.last(), Some(&(8, vec![0x84, 0x08])));
    // Asleep again: a command waits for its next wake-up instead of being sent now.
    let before = stick.sent.len();
    h.send(Event::Received {
        conn: CONN,
        data: from_node(8, &[0x71, 0x05, 0, 0, 0, 0xFF, 0x07, 0x08, 0x00]),
    });
    run(&mut h, &mut stick);
    assert_eq!(stick.sent.len(), before);
}

#[test]
fn sleeping_devices_keep_their_values_when_the_stick_is_lost() {
    let mut stick = Stick::default();
    let mut h = with_8_read(&mut stick);
    h.send(Event::Closed {
        conn: CONN,
        error: Some(NetError::new(ErrorKind::Io, "unplugged")),
    });
    assert_eq!(h.state("4-0-switch"), None);
    assert_eq!(h.number("8-0-battery"), Some(90.0));
    assert_eq!(on(&h, "8-0-binary-10"), Some(false));
    let due = h.timers[&crate::T_RECONNECT];
    h.advance(due - h.now_ms);
    let mut stick = Stick {
        seen: h.actions.len(),
        ..Stick::default()
    };
    h.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    run(&mut h, &mut stick);
    assert_eq!(on(&h, "4-0-switch"), Some(true));
    assert_eq!(h.number("8-0-battery"), Some(90.0));
}

#[test]
fn an_idle_notification_adds_no_sensors_the_device_does_not_have() {
    let mut stick = Stick::default();
    let mut h = with_8_read(&mut stick);
    h.send(Event::Received {
        conn: CONN,
        data: from_node(8, &[0x71, 0x05, 0, 0, 0, 0xFF, 0x07, 0x08, 0x00]),
    });
    assert_eq!(on(&h, "8-0-notification-motion"), Some(true));
    // Home Security idle, no event named: motion off, and no intrusion or tamper sensors.
    h.send(Event::Received {
        conn: CONN,
        data: from_node(8, &[0x71, 0x05, 0, 0, 0, 0xFF, 0x07, 0x00, 0x00]),
    });
    assert_eq!(on(&h, "8-0-notification-motion"), Some(false));
    let notifications: Vec<&String> = h
        .entities
        .keys()
        .filter(|k| k.contains("notification"))
        .collect();
    assert_eq!(notifications, ["8-0-notification-motion"]);
}

#[test]
fn a_stray_byte_from_the_stick_is_dropped_after_the_receive_time_out() {
    let mut stick = Stick::default();
    let mut h = started(&mut stick);
    // A SOF from noise, then a real report: it waits for the noise frame's "rest".
    let mut data = vec![0x01, 0xF0];
    data.extend(from_node(4, &[0x25, 0x03, 0x00]));
    h.send(Event::Received { conn: CONN, data });
    assert_eq!(on(&h, "4-0-switch"), Some(true));
    let due = h.timers[&crate::T_RX];
    h.advance(due - h.now_ms);
    assert_eq!(on(&h, "4-0-switch"), Some(false));
}
