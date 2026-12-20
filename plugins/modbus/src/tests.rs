#![allow(clippy::unwrap_used)]

use std::collections::BTreeMap;

use enbygg_modbus::pdu::{self, ServerRequest};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, EntityState, Event, Kind};
use serde_json::json;

use super::*;

/// A Systemair VTC 700 as the D24810 manual describes it: registers numbered from 1, so
/// register N lives at protocol address N − 1. Unlisted registers read 0.
struct FakeUnit {
    holding: BTreeMap<u16, u16>,
    unit: u8,
    writes: Vec<(u16, u16)>,
    /// Log lines the plugin wrote while the fake answered.
    log: Vec<String>,
    /// Answer nothing (a dead bus behind the gateway).
    mute: bool,
}

impl FakeUnit {
    fn vtc700() -> Self {
        let mut h = BTreeMap::new();
        let mut set = |reg: u16, v: i32| {
            h.insert(reg - 1, v as u16);
        };
        set(501, 5); // VTC 700
        set(502, 1);
        set(503, 22);
        set(504, 3);
        set(101, 2); // Normal
        set(111, 1890);
        set(112, 1845);
        set(214, 182);
        set(215, 219);
        set(216, 41);
        set(218, -53);
        set(602, 87);
        set(751, 0b10); // reheater on
        set(801, 0b1); // filter alarm
        set(802, 1);
        FakeUnit {
            holding: h,
            unit: 1,
            writes: Vec::new(),
            log: Vec::new(),
            mute: false,
        }
    }

    /// Answer every request the plugin sent since the last call.
    fn answer(&mut self, h: &mut Harness<Modbus>) {
        loop {
            let mut sent = Vec::new();
            for a in h.take() {
                match a {
                    Action::Send { data, .. } => sent.push(data),
                    Action::Log { message, .. } | Action::Fail { message } => {
                        self.log.push(message)
                    }
                    _ => {}
                }
            }
            if sent.is_empty() || self.mute {
                return;
            }
            for frame in sent {
                let reply = self.reply(&frame);
                h.send(Event::Received {
                    conn: CONN,
                    data: reply,
                });
            }
        }
    }

    fn reply(&mut self, frame: &[u8]) -> Vec<u8> {
        let f = tcp::parse(frame).unwrap();
        let func = pdu::request_function(f.pdu);
        let mut out = [0u8; pdu::MAX_PDU];
        let n = if f.unit != self.unit {
            pdu::encode_exception(func, Exception::GATEWAY_TARGET_FAILED, &mut out).unwrap()
        } else {
            match pdu::parse_request(f.pdu) {
                Ok(ServerRequest::Read { address, count, .. }) => pdu::encode_registers(
                    func,
                    (address..address + count).map(|a| *self.holding.get(&a).unwrap_or(&0)),
                    &mut out,
                )
                .unwrap(),
                Ok(ServerRequest::WriteRegister { address, value }) => {
                    self.writes.push((address, value));
                    self.holding.insert(address, value);
                    pdu::encode_write_ack(func, address, value, &mut out).unwrap()
                }
                Ok(_) => {
                    pdu::encode_exception(func, Exception::ILLEGAL_FUNCTION, &mut out).unwrap()
                }
                Err(e) => pdu::encode_exception(func, e, &mut out).unwrap(),
            }
        };
        let mut frame_out = [0u8; tcp::MAX_FRAME];
        let m = tcp::encode(f.transaction, f.unit, &out[..n], &mut frame_out).unwrap();
        frame_out[..m].to_vec()
    }
}

fn started(config: serde_json::Value) -> Harness<Modbus> {
    let mut h = Harness::<Modbus>::new();
    let actions = h.start(config).to_vec();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Connect { port: 502, .. })),
        "{actions:?}"
    );
    h.send(Event::Connected {
        conn: CONN,
        certificate: None,
    });
    h
}

fn text(h: &Harness<Modbus>, key: &str) -> Option<String> {
    match h.state(key) {
        Some(EntityState::Text { value }) => value.clone(),
        _ => None,
    }
}

fn on(h: &Harness<Modbus>, key: &str) -> Option<bool> {
    match h.state(key) {
        Some(EntityState::On { on }) => *on,
        _ => None,
    }
}

#[test]
fn the_systemair_profile_parses_and_plans_few_reads() {
    let p = profile::parse(profile::builtin("systemair-residential").unwrap()).unwrap();
    profile::validate(&p.registers, p.offset).unwrap();
    let blocks = profile::plan(&p.registers, p.offset, p.max_block, p.max_gap);
    assert!(blocks.len() <= 10, "{blocks:#?}");
    assert!(blocks.iter().all(|b| b.count <= p.max_block));
    // Every register is read by exactly one block.
    let mut seen: Vec<usize> = blocks.iter().flat_map(|b| b.members.clone()).collect();
    seen.sort();
    assert_eq!(seen, (0..p.registers.len()).collect::<Vec<_>>());
    // Only the fan level may be written.
    let writable: Vec<&str> = p
        .registers
        .iter()
        .filter(|r| r.writable)
        .map(|r| r.key.as_str())
        .collect();
    assert_eq!(writable, ["fan_level"]);
}

#[test]
fn a_vtc_700_becomes_entities() {
    let mut unit = FakeUnit::vtc700();
    let mut h =
        started(json!({"host": "10.0.0.7", "profile": "systemair-residential", "room": "Pannrum"}));
    unit.answer(&mut h);

    let fan = &h.entities["fan_level"];
    assert_eq!(
        fan.kind,
        Kind::Select {
            options: ["Off", "Low", "Normal", "High", "Auto"]
                .map(String::from)
                .into()
        }
    );
    let device = fan.device.as_ref().unwrap();
    assert_eq!(device.name, "Systemair VTC 700");
    assert_eq!(device.model.as_deref(), Some("VTC 700"));
    assert_eq!(device.sw_version.as_deref(), Some("1.22.3"));
    assert_eq!(device.room.as_deref(), Some("Pannrum"));

    assert_eq!(text(&h, "fan_level").as_deref(), Some("Normal"));
    assert_eq!(h.number("supply_temperature"), Some(18.2));
    assert_eq!(h.number("outdoor_temperature"), Some(-5.3));
    assert_eq!(h.number("supply_fan_speed"), Some(1890.0));
    assert_eq!(h.number("filter_days"), Some(87.0));
    assert_eq!(on(&h, "reheater_on"), Some(true));
    assert_eq!(on(&h, "preheater_on"), Some(false));
    assert_eq!(on(&h, "filter_alarm"), Some(true));
    assert_eq!(on(&h, "fan_alarm"), Some(false));
    assert_eq!(text(&h, "defrost_state").as_deref(), Some("Not defrosting"));
    assert!(h.entities["supply_fan_output"].diagnostic);
    assert_eq!(h.entities["fan_level"].name, "Systemair VTC 700 fan level");
    assert_eq!(lower_first("CO2 level"), "CO2 level");
    // Polls again later, and picks up changes.
    assert!(h.timers.contains_key(&T_POLL));
    unit.holding.insert(213, 191);
    h.advance(10_000);
    unit.answer(&mut h);
    assert_eq!(h.number("supply_temperature"), Some(19.1));
}

#[test]
fn choosing_a_fan_level_writes_register_101_and_reads_it_back() {
    let mut unit = FakeUnit::vtc700();
    let mut h = started(json!({"host": "10.0.0.7", "profile": "systemair-residential"}));
    unit.answer(&mut h);
    h.send(Event::Command {
        entity: "fan_level".into(),
        command: Command::SelectOption {
            option: "High".into(),
        },
    });
    unit.answer(&mut h);
    // Register 101 is protocol address 100; nothing else was written (no EEPROM store).
    assert_eq!(unit.writes, [(100, 3)]);
    assert_eq!(text(&h, "fan_level").as_deref(), Some("High"));
}

#[test]
fn read_only_and_unknown_options_write_nothing() {
    let mut unit = FakeUnit::vtc700();
    let mut h =
        started(json!({"host": "10.0.0.7", "profile": "systemair-residential", "read_only": true}));
    unit.answer(&mut h);
    h.send(Event::Command {
        entity: "fan_level".into(),
        command: Command::SelectOption {
            option: "High".into(),
        },
    });
    unit.answer(&mut h);
    assert!(unit.writes.is_empty());
    assert!(
        unit.log.iter().any(|m| m.contains("read_only")),
        "{:?}",
        unit.log
    );
}

#[test]
fn a_wrong_unit_address_explains_itself_and_keeps_trying() {
    let mut unit = FakeUnit::vtc700();
    unit.unit = 2;
    let mut h = started(json!({"host": "10.0.0.7", "profile": "systemair-residential"}));
    unit.answer(&mut h);
    let msgs = unit.log.join("\n");
    assert!(msgs.contains("no answer from that unit"), "{msgs}");
    // One line for the whole unit, not one per read.
    assert_eq!(msgs.matches("does not answer").count(), 1, "{msgs}");
    // Entities still appear (unavailable), and a later poll recovers once fixed.
    assert!(h.entities.contains_key("fan_level"));
    assert_eq!(h.state("fan_level"), None);
    unit.unit = 1;
    h.advance(10_000);
    unit.answer(&mut h);
    assert_eq!(text(&h, "fan_level").as_deref(), Some("Normal"));
    assert!(
        unit.log.iter().any(|m| m == "unit 1 answers again"),
        "{:?}",
        unit.log
    );
}

#[test]
fn silence_times_out_and_reconnects() {
    let mut unit = FakeUnit::vtc700();
    let mut h = started(json!({"host": "10.0.0.7", "profile": "systemair-residential"}));
    unit.answer(&mut h);
    unit.mute = true;
    h.advance(10_000);
    h.take();
    // Three unanswered requests in a row: give up on the connection.
    h.advance(3 * 2_000);
    let actions = h.take();
    assert!(
        actions.contains(&Action::Close { conn: CONN }),
        "{actions:?}"
    );
    assert_eq!(h.state("supply_temperature"), None);
    h.advance(1_000);
    assert!(h.take().iter().any(|a| matches!(a, Action::Connect { .. })));
}

#[test]
fn inline_registers_work_without_a_profile() {
    let mut unit = FakeUnit::vtc700();
    unit.holding.insert(40007, 0xFFE7); // -25 → -2.5 °C
    unit.holding.insert(40010, 0x0001);
    unit.holding.insert(40011, 0x86A0); // 100 000 as u32
    let mut h = started(json!({
        "host": "10.0.0.7",
        "name": "Heat pump",
        "register": [
            {"key": "flow", "name": "Flow temperature", "register": 40007, "type": "i16",
             "scale": 0.1, "unit": "°C", "device_class": "temperature"},
            {"key": "energy", "name": "Energy", "register": 40010, "type": "u32",
             "scale": 0.01, "unit": "kWh", "device_class": "energy",
             "state_class": "total_increasing"}
        ]
    }));
    unit.answer(&mut h);
    assert_eq!(h.number("flow"), Some(-2.5));
    assert_eq!(h.number("energy"), Some(1000.0));
    assert_eq!(
        h.entities["flow"].device.as_ref().unwrap().name,
        "Heat pump"
    );
}

#[test]
fn mistakes_in_the_config_are_explained() {
    let fails = |config: serde_json::Value| {
        let mut h = Harness::<Modbus>::new();
        h.start(config);
        h.messages().join("\n")
    };
    let m = fails(json!({"host": "x", "profile": "nibe"}));
    assert!(m.contains("systemair-residential"), "{m}");
    let m = fails(json!({"host": "x"}));
    assert!(m.contains("nothing to read"), "{m}");
    let m = fails(json!({"host": "x", "unit": 300, "profile": "systemair-residential"}));
    assert!(m.contains("`unit`"), "{m}");
    let writable_number = fails(json!({"host": "x", "register": [
        {"key": "sp", "name": "Setpoint", "register": 1, "writable": true}]}));
    assert!(
        writable_number.contains("only registers with `values`"),
        "{writable_number}"
    );
    let eeprom = fails(json!({"host": "x", "register": [
        {"key": "mode", "name": "Mode", "register": 1, "writable": true, "persistent": true,
         "values": {"0": "A", "1": "B"}}]}));
    assert!(eeprom.contains("allow_persistent_writes"), "{eeprom}");
    let dup = fails(json!({"host": "x", "register": [
        {"key": "a", "name": "A", "register": 1}, {"key": "a", "name": "B", "register": 2}]}));
    assert!(dup.contains("used twice"), "{dup}");
}
