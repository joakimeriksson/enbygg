#![allow(clippy::unwrap_used)]

use enbygg_mqtt::{Decoder, Packet, Publish};
use enbygg_plugin::entity::{Command, EntityState, Kind};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, Event};
use serde_json::{Value, json};

use crate::Zigbee2Mqtt;

type H = Harness<Zigbee2Mqtt>;

/// Everything the plugin sent since the last call, decoded.
fn sent(h: &H, from: &mut usize) -> Vec<Packet> {
    let mut d = Decoder::new(1 << 24);
    for a in &h.actions[*from..] {
        if let Action::Send { data, .. } = a {
            d.push(data);
        }
    }
    *from = h.actions.len();
    let mut out = Vec::new();
    while let Some(p) = d.next_packet().unwrap() {
        out.push(p);
    }
    out
}

/// What the plugin published since the last call: (topic, JSON payload).
fn published(h: &H, from: &mut usize) -> Vec<(String, Value)> {
    sent(h, from)
        .into_iter()
        .filter_map(|p| match p {
            Packet::Publish(p) => Some((p.topic, serde_json::from_slice(&p.payload).unwrap())),
            _ => None,
        })
        .collect()
}

fn publish(h: &mut H, topic: &str, payload: &str) {
    let conn = h.plugin.conn;
    let p = Packet::Publish(Publish::new(topic, payload.as_bytes().to_vec()).retain(true));
    h.send(Event::Received {
        conn,
        data: p.to_bytes(),
    });
}

fn connack(h: &mut H, code: enbygg_mqtt::ConnectCode) {
    let conn = h.plugin.conn;
    h.send(Event::Received {
        conn,
        data: Packet::ConnAck {
            session_present: false,
            code,
        }
        .to_bytes(),
    });
}

fn connected() -> (H, usize) {
    let mut h = H::new();
    h.start(json!({"username": "enbygg", "password": "pw"}));
    let Some(Action::Connect { host, port, .. }) = h
        .actions
        .iter()
        .find(|a| matches!(a, Action::Connect { .. }))
    else {
        panic!("no connect")
    };
    assert_eq!((host.as_str(), *port), ("127.0.0.1", 1883));
    let conn = h.plugin.conn;
    let mut seen = 0;
    h.send(Event::Connected {
        conn,
        certificate: None,
    });
    let Packet::Connect(c) = &sent(&h, &mut seen)[0] else {
        panic!("no CONNECT")
    };
    assert_eq!(c.username.as_deref(), Some("enbygg"));
    assert!(c.client_id.starts_with("enbygg-"));
    connack(&mut h, enbygg_mqtt::ConnectCode::Accepted);
    let after = sent(&h, &mut seen);
    let Packet::Subscribe { filters, .. } = &after[0] else {
        panic!("no SUBSCRIBE: {after:?}")
    };
    assert_eq!(filters[0].0, "zigbee2mqtt/#");
    (h, seen)
}

fn numeric(name: &str, unit: &str) -> Value {
    json!({"type": "numeric", "name": name, "property": name, "access": 1, "unit": unit,
           "label": name[..1].to_uppercase() + &name[1..]})
}

fn linkquality() -> Value {
    json!({"type": "numeric", "name": "linkquality", "property": "linkquality", "access": 1,
           "unit": "lqi", "category": "diagnostic", "label": "Linkquality"})
}

/// A device list as Zigbee2MQTT 2.x publishes it.
fn devices(bulb_name: &str) -> Value {
    json!([
        {"ieee_address": "0x00124b0000000000", "type": "Coordinator", "friendly_name": "Coordinator",
         "definition": null},
        {"ieee_address": "0x000b57fffec6a5b2", "type": "Router", "friendly_name": bulb_name,
         "interview_completed": true, "supported": true, "disabled": false,
         "software_build_id": "1.0.012",
         "definition": {"model": "LED1836G9", "vendor": "IKEA", "description": "TRADFRI bulb E27 WS 806 lm",
            "exposes": [
                {"type": "light", "features": [
                    {"type": "binary", "name": "state", "property": "state", "access": 7,
                     "value_on": "ON", "value_off": "OFF", "value_toggle": "TOGGLE"},
                    {"type": "numeric", "name": "brightness", "property": "brightness", "access": 7,
                     "value_min": 0, "value_max": 254},
                    {"type": "numeric", "name": "color_temp", "property": "color_temp", "access": 7,
                     "unit": "mired", "value_min": 250, "value_max": 454}]},
                {"type": "enum", "name": "power_on_behavior", "property": "power_on_behavior",
                 "access": 7, "values": ["off", "on", "toggle", "previous"], "category": "config"},
                linkquality()]}},
        {"ieee_address": "0x00158d0001a2b3c4", "type": "EndDevice", "friendly_name": "Hallway motion",
         "interview_completed": true, "supported": true,
         "definition": {"model": "RTCGQ11LM", "vendor": "Aqara", "description": "Motion sensor",
            "exposes": [
                {"type": "binary", "name": "occupancy", "property": "occupancy", "access": 1,
                 "value_on": true, "value_off": false, "label": "Occupancy"},
                numeric("illuminance", "lx"),
                numeric("battery", "%"),
                {"type": "numeric", "name": "occupancy_timeout", "property": "occupancy_timeout",
                 "access": 2, "unit": "s"},
                linkquality()]}},
        {"ieee_address": "0x00158d0002000001", "type": "EndDevice", "friendly_name": "Hall/Front door",
         "interview_completed": true, "supported": true,
         "definition": {"model": "MCCGQ11LM", "vendor": "Aqara", "description": "Door and window sensor",
            "exposes": [
                {"type": "binary", "name": "contact", "property": "contact", "access": 1,
                 "value_on": false, "value_off": true, "label": "Contact"}]}},
        {"ieee_address": "0x00158d0003000002", "type": "EndDevice", "friendly_name": "Remote",
         "interview_completed": true, "supported": true,
         "definition": {"model": "E1524/E1810", "vendor": "IKEA", "description": "TRADFRI remote control",
            "exposes": [
                {"type": "enum", "name": "action", "property": "action", "access": 1,
                 "values": ["toggle", "brightness_up_click"], "label": "Action"},
                numeric("battery", "%")]}},
        {"ieee_address": "0x00158d0004000003", "type": "EndDevice", "friendly_name": "Radiator",
         "interview_completed": true, "supported": true,
         "definition": {"model": "TS0601", "vendor": "Tuya", "description": "Radiator valve",
            "exposes": [{"type": "climate", "features": []}, numeric("battery", "%")]}},
        {"ieee_address": "0x00158d0005000004", "type": "EndDevice", "friendly_name": "New sensor",
         "interview_completed": false, "supported": false, "definition": null}
    ])
}

const BULB: &str = "0x000b57fffec6a5b2/light";

#[test]
fn reads_the_device_list_and_drives_a_light() {
    let (mut h, mut seen) = connected();
    publish(&mut h, "zigbee2mqtt/bridge/state", r#"{"state":"online"}"#);
    publish(
        &mut h,
        "zigbee2mqtt/bridge/devices",
        &devices("Kitchen bulb").to_string(),
    );

    // Entities, typed from the exposes; settings, the coordinator and unready devices are not.
    let keys: Vec<&str> = h.entities.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "0x000b57fffec6a5b2/light",
            "0x000b57fffec6a5b2/linkquality",
            "0x00158d0001a2b3c4/battery",
            "0x00158d0001a2b3c4/illuminance",
            "0x00158d0001a2b3c4/linkquality",
            "0x00158d0001a2b3c4/occupancy",
            "0x00158d0002000001/contact",
            "0x00158d0003000002/action",
            "0x00158d0003000002/battery",
            "0x00158d0004000003/battery",
        ]
    );
    let bulb = &h.entities[BULB];
    assert_eq!(bulb.name, "Kitchen bulb");
    assert_eq!(
        bulb.kind,
        Kind::Light {
            brightness: true,
            color_temp_kelvin: Some((2203, 4000))
        }
    );
    let dev = bulb.device.as_ref().unwrap();
    assert_eq!(
        (
            dev.manufacturer.as_deref(),
            dev.model.as_deref(),
            dev.sw_version.as_deref()
        ),
        (
            Some("IKEA"),
            Some("TRADFRI bulb E27 WS 806 lm (LED1836G9)"),
            Some("1.0.012")
        )
    );
    assert!(h.entities["0x000b57fffec6a5b2/linkquality"].diagnostic);
    let lux = &h.entities["0x00158d0001a2b3c4/illuminance"];
    assert_eq!(lux.name, "Hallway motion Illuminance");
    assert!(
        matches!(&lux.kind, Kind::Sensor { device_class: Some(c), unit: Some(u), .. }
        if c == "illuminance" && u == "lx")
    );
    // "Hall/Front door": the device Front door in the room Hall; a contact is a door.
    let door = &h.entities["0x00158d0002000001/contact"];
    assert_eq!(door.name, "Front door Contact");
    assert_eq!(door.device.as_ref().unwrap().room.as_deref(), Some("Hall"));
    assert_eq!(
        door.kind,
        Kind::BinarySensor {
            device_class: Some("door".into())
        }
    );
    let log = h.messages().join("\n");
    assert!(log.contains("found 5 Zigbee devices"), "{log}");
    assert!(
        log.contains("climate devices are not supported yet; skipping Radiator"),
        "{log}"
    );
    assert!(log.contains("no description of New sensor"), "{log}");

    // Lights and plugs are asked for their state; sleepy sensors are not.
    assert_eq!(
        published(&h, &mut seen),
        [(
            "zigbee2mqtt/Kitchen bulb/get".to_string(),
            json!({"state": ""})
        )]
    );
    assert_eq!(
        h.state(BULB),
        Some(&EntityState::Light {
            on: None,
            brightness: None,
            color_temp_kelvin: None
        })
    );

    // State messages.
    publish(
        &mut h,
        "zigbee2mqtt/Kitchen bulb",
        r#"{"state":"ON","brightness":127,"color_temp":370,"linkquality":120}"#,
    );
    assert_eq!(
        h.state(BULB),
        Some(&EntityState::Light {
            on: Some(true),
            brightness: Some(128),
            color_temp_kelvin: Some(2703)
        })
    );
    assert_eq!(h.number("0x000b57fffec6a5b2/linkquality"), Some(120.0));
    publish(
        &mut h,
        "zigbee2mqtt/Hall/Front door",
        r#"{"contact":false,"battery":91}"#,
    );
    assert_eq!(
        h.state("0x00158d0002000001/contact"),
        Some(&EntityState::On { on: Some(true) }),
        "contact false = open"
    );
    publish(
        &mut h,
        "zigbee2mqtt/Remote",
        r#"{"action":"toggle","battery":80}"#,
    );
    publish(
        &mut h,
        "zigbee2mqtt/Remote",
        r#"{"action":"","battery":80}"#,
    );
    assert_eq!(
        h.state("0x00158d0003000002/action"),
        Some(&EntityState::Text {
            value: Some("toggle".into())
        })
    );

    // Commands go to `/set` in Zigbee2MQTT's own terms.
    h.send(Event::Command {
        entity: BULB.into(),
        command: Command::TurnOn {
            brightness: Some(255),
            color_temp_kelvin: Some(3000),
            transition: Some(1.0),
        },
    });
    h.send(Event::Command {
        entity: BULB.into(),
        command: Command::TurnOff { transition: None },
    });
    assert_eq!(
        published(&h, &mut seen),
        [
            (
                "zigbee2mqtt/Kitchen bulb/set".to_string(),
                json!({"state": "ON", "brightness": 254, "color_temp": 333, "transition": 1.0})
            ),
            (
                "zigbee2mqtt/Kitchen bulb/set".to_string(),
                json!({"state": "OFF"})
            ),
        ]
    );
}

#[test]
fn availability_follows_the_device_and_the_bridge() {
    let (mut h, _) = connected();
    publish(
        &mut h,
        "zigbee2mqtt/bridge/devices",
        &devices("Kitchen bulb").to_string(),
    );
    publish(&mut h, "zigbee2mqtt/Kitchen bulb", r#"{"state":"OFF"}"#);
    assert!(
        h.state(BULB).is_some(),
        "no bridge/state yet counts as online"
    );

    publish(
        &mut h,
        "zigbee2mqtt/Kitchen bulb/availability",
        r#"{"state":"offline"}"#,
    );
    assert_eq!(h.state(BULB), None);
    assert!(
        h.state("0x00158d0001a2b3c4/battery").is_some(),
        "only that device"
    );
    publish(&mut h, "zigbee2mqtt/Kitchen bulb/availability", "online");
    assert!(h.state(BULB).is_some(), "the older plain payload");

    publish(&mut h, "zigbee2mqtt/bridge/state", r#"{"state":"offline"}"#);
    assert!(
        h.states.values().all(Option::is_none),
        "bridge down: all unavailable"
    );
    publish(&mut h, "zigbee2mqtt/bridge/state", r#"{"state":"online"}"#);
    assert_eq!(
        h.state(BULB),
        Some(&EntityState::Light {
            on: Some(false),
            brightness: None,
            color_temp_kelvin: None
        }),
        "state kept while offline"
    );
}

#[test]
fn renames_and_removals_follow_through() {
    let (mut h, mut seen) = connected();
    // State can arrive before the device list.
    publish(
        &mut h,
        "zigbee2mqtt/Kitchen bulb",
        r#"{"state":"ON","brightness":254}"#,
    );
    publish(
        &mut h,
        "zigbee2mqtt/bridge/devices",
        &devices("Kitchen bulb").to_string(),
    );
    assert!(matches!(
        h.state(BULB),
        Some(EntityState::Light {
            on: Some(true),
            brightness: Some(255),
            ..
        })
    ));
    published(&h, &mut seen);

    // Renamed in Zigbee2MQTT: same entity, new topic.
    publish(
        &mut h,
        "zigbee2mqtt/bridge/devices",
        &devices("Kök/Taklampa").to_string(),
    );
    let bulb = &h.entities[BULB];
    assert_eq!(bulb.name, "Taklampa");
    assert_eq!(bulb.device.as_ref().unwrap().room.as_deref(), Some("Kök"));
    assert!(matches!(
        h.state(BULB),
        Some(EntityState::Light { on: Some(true), .. })
    ));
    assert_eq!(
        published(&h, &mut seen),
        [(
            "zigbee2mqtt/Kök/Taklampa/get".to_string(),
            json!({"state": ""})
        )]
    );
    publish(&mut h, "zigbee2mqtt/Kök/Taklampa", r#"{"state":"OFF"}"#);
    assert!(matches!(
        h.state(BULB),
        Some(EntityState::Light {
            on: Some(false),
            ..
        })
    ));
    publish(&mut h, "zigbee2mqtt/Kitchen bulb", r#"{"state":"ON"}"#);
    assert!(
        matches!(
            h.state(BULB),
            Some(EntityState::Light {
                on: Some(false),
                ..
            })
        ),
        "the old name is not the device any more"
    );

    // Removed from Zigbee2MQTT: its entities go.
    let mut list = devices("Kök/Taklampa");
    list.as_array_mut().unwrap().remove(1);
    publish(&mut h, "zigbee2mqtt/bridge/devices", &list.to_string());
    assert!(!h.entities.contains_key(BULB));
    assert!(h.entities.contains_key("0x00158d0001a2b3c4/occupancy"));
}

#[test]
fn reconnects_and_waits_after_a_refused_login() {
    let (mut h, _) = connected();
    publish(
        &mut h,
        "zigbee2mqtt/bridge/devices",
        &devices("Kitchen bulb").to_string(),
    );
    let conn = h.plugin.conn;
    h.send(Event::Closed { conn, error: None });
    assert!(h.states.values().all(Option::is_none));
    assert!(h.timers.contains_key(&crate::RECONNECT));
    h.advance(1_000);
    assert_ne!(h.plugin.conn, conn, "a new connection");
    let conn = h.plugin.conn;
    h.send(Event::Connected {
        conn,
        certificate: None,
    });
    connack(&mut h, enbygg_mqtt::ConnectCode::BadCredentials);
    assert!(h.messages().iter().any(|m| m.contains("refused the login")));
    let due = h.timers[&crate::RECONNECT] - h.now_ms;
    assert_eq!(due, 60_000, "a bad password is not retried every second");
}
