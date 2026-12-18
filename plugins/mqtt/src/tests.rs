#![allow(clippy::unwrap_used)]

use enbygg_mqtt::{Decoder, Packet, Publish, QoS};
use enbygg_plugin::entity::{Command, EntityState, Kind};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, Event};
use serde_json::json;

use crate::Mqtt;

/// Everything the plugin sent since the last call, decoded.
fn sent(h: &Harness<Mqtt>, from: &mut usize) -> Vec<Packet> {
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

fn publish(h: &mut Harness<Mqtt>, topic: &str, payload: &str) {
    let conn = h.plugin.conn;
    let p = Packet::Publish(Publish::new(topic, payload.as_bytes().to_vec()).retain(true));
    h.send(Event::Received {
        conn,
        data: p.to_bytes(),
    });
}

fn connected() -> (Harness<Mqtt>, usize) {
    let mut h = Harness::<Mqtt>::new();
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
    assert_eq!(c.will.as_ref().unwrap().topic, "homeassistant/status");
    assert!(c.client_id.starts_with("enbygg-"));
    h.send(Event::Received {
        conn,
        data: Packet::ConnAck {
            session_present: false,
            code: enbygg_mqtt::ConnectCode::Accepted,
        }
        .to_bytes(),
    });
    let after = sent(&h, &mut seen);
    let Packet::Subscribe { filters, .. } = &after[0] else {
        panic!("no SUBSCRIBE: {after:?}")
    };
    assert_eq!(
        filters.iter().map(|(f, _)| f.as_str()).collect::<Vec<_>>(),
        ["homeassistant/+/+/config", "homeassistant/+/+/+/config"]
    );
    let Packet::Publish(birth) = &after[1] else {
        panic!("no birth message")
    };
    assert_eq!(
        (birth.topic.as_str(), birth.payload.as_slice()),
        ("homeassistant/status", &b"online"[..])
    );
    (h, seen)
}

fn z2m_device(name: &str) -> serde_json::Value {
    json!({"identifiers": [format!("zigbee2mqtt_{name}")], "name": name, "manufacturer": "IKEA", "model": "TRADFRI bulb E27 WS 806 lm", "sw_version": "1.0.012"})
}

fn z2m_avail() -> serde_json::Value {
    json!([{"topic": "zigbee2mqtt/bridge/state", "value_template": "{{ value_json.state }}"}])
}

#[test]
fn zigbee2mqtt_light_end_to_end() {
    let (mut h, mut seen) = connected();
    let cfg = json!({
        "availability": z2m_avail(),
        "brightness": true,
        "brightness_scale": 254,
        "command_topic": "zigbee2mqtt/Kitchen bulb/set",
        "device": z2m_device("Kitchen bulb"),
        "max_mireds": 454,
        "min_mireds": 250,
        "name": null,
        "schema": "json",
        "state_topic": "zigbee2mqtt/Kitchen bulb",
        "supported_color_modes": ["color_temp"],
        "unique_id": "0x000b57fffec6a5b2_light_zigbee2mqtt",
        "object_id": "kitchen_bulb",
        "origin": {"name": "Zigbee2MQTT", "sw": "2.1.0"}
    });
    publish(
        &mut h,
        "homeassistant/light/0x000b57fffec6a5b2/light/config",
        &cfg.to_string(),
    );
    let key = "light.0x000b57fffec6a5b2_light_zigbee2mqtt";
    let e = &h.entities[key];
    assert_eq!(e.name, "Kitchen bulb");
    assert_eq!(
        e.kind,
        Kind::Light {
            brightness: true,
            color_temp_kelvin: Some((2203, 4000))
        }
    );
    let dev = e.device.as_ref().unwrap();
    assert_eq!(
        (dev.name.as_str(), dev.manufacturer.as_deref()),
        ("Kitchen bulb", Some("IKEA"))
    );
    // Unavailable until the bridge says it is online.
    assert_eq!(h.states[key], None);
    let subs: Vec<String> = sent(&h, &mut seen)
        .into_iter()
        .flat_map(|p| match p {
            Packet::Subscribe { filters, .. } => filters.into_iter().map(|f| f.0).collect(),
            _ => vec![],
        })
        .collect();
    assert_eq!(
        subs,
        ["zigbee2mqtt/Kitchen bulb", "zigbee2mqtt/bridge/state"]
    );

    publish(&mut h, "zigbee2mqtt/bridge/state", r#"{"state":"online"}"#);
    assert_eq!(
        h.states[key],
        Some(EntityState::Light {
            on: None,
            brightness: None,
            color_temp_kelvin: None
        })
    );
    publish(
        &mut h,
        "zigbee2mqtt/Kitchen bulb",
        r#"{"state":"ON","brightness":254,"color_temp":370,"color_mode":"color_temp","linkquality":120}"#,
    );
    assert_eq!(
        h.states[key],
        Some(EntityState::Light {
            on: Some(true),
            brightness: Some(255),
            color_temp_kelvin: Some(2703)
        })
    );

    h.send(Event::Command {
        entity: key.into(),
        command: Command::TurnOn {
            brightness: Some(128),
            color_temp_kelvin: Some(2700),
            transition: Some(1.0),
        },
    });
    let out = sent(&h, &mut seen);
    let Packet::Publish(p) = &out[0] else {
        panic!("{out:?}")
    };
    assert_eq!(p.topic, "zigbee2mqtt/Kitchen bulb/set");
    let body: serde_json::Value = serde_json::from_slice(&p.payload).unwrap();
    assert_eq!(
        body,
        json!({"state": "ON", "brightness": 127, "color_temp": 370, "transition": 1.0})
    );
    // Not optimistic: the state waits for the device.
    assert_eq!(
        h.states[key],
        Some(EntityState::Light {
            on: Some(true),
            brightness: Some(255),
            color_temp_kelvin: Some(2703)
        })
    );

    // The bridge goes away: unavailable.
    publish(&mut h, "zigbee2mqtt/bridge/state", r#"{"state":"offline"}"#);
    assert_eq!(h.states[key], None);

    // The device is deleted from Zigbee2MQTT.
    publish(
        &mut h,
        "homeassistant/light/0x000b57fffec6a5b2/light/config",
        "",
    );
    assert!(!h.entities.contains_key(key));
    assert!(
        h.actions
            .iter()
            .any(|a| matches!(a, Action::RemoveEntity { entity } if entity == key))
    );
    let out = sent(&h, &mut seen);
    assert!(
        out.iter().any(|p| matches!(p, Packet::Unsubscribe { filters, .. } if filters.contains(&"zigbee2mqtt/Kitchen bulb".to_string()))),
        "{out:?}"
    );
}

#[test]
fn zigbee2mqtt_sensors_and_binary_sensors_share_a_topic() {
    let (mut h, _) = connected();
    let dev = json!({"identifiers": ["zigbee2mqtt_0x00158d0001"], "name": "Hall motion", "manufacturer": "Aqara", "model": "RTCGQ11LM"});
    publish(
        &mut h,
        "homeassistant/binary_sensor/0x00158d0001/occupancy/config",
        &json!({
            "device": dev, "device_class": "motion", "name": "Occupancy",
            "payload_on": true, "payload_off": false,
            "state_topic": "zigbee2mqtt/Hall motion", "unique_id": "0x00158d0001_occupancy_zigbee2mqtt",
            "value_template": "{{ value_json.occupancy }}"
        })
        .to_string(),
    );
    publish(
        &mut h,
        "homeassistant/sensor/0x00158d0001/illuminance/config",
        &json!({
            "device": dev, "device_class": "illuminance", "state_class": "measurement",
            "unit_of_measurement": "lx", "state_topic": "zigbee2mqtt/Hall motion",
            "unique_id": "0x00158d0001_illuminance_zigbee2mqtt",
            "value_template": "{{ value_json.illuminance }}"
        })
        .to_string(),
    );
    publish(
        &mut h,
        "homeassistant/sensor/0x00158d0001/battery/config",
        &json!({
            "device": dev, "device_class": "battery", "entity_category": "diagnostic",
            "unit_of_measurement": "%", "state_topic": "zigbee2mqtt/Hall motion",
            "unique_id": "0x00158d0001_battery_zigbee2mqtt", "value_template": "{{ value_json.battery }}"
        })
        .to_string(),
    );
    publish(
        &mut h,
        "homeassistant/sensor/0x00158d0001/linkquality/config",
        &json!({"device": dev, "enabled_by_default": false, "state_topic": "zigbee2mqtt/Hall motion", "unique_id": "lq"})
            .to_string(),
    );
    let occ = "binary_sensor.0x00158d0001_occupancy_zigbee2mqtt";
    let lux = "sensor.0x00158d0001_illuminance_zigbee2mqtt";
    let bat = "sensor.0x00158d0001_battery_zigbee2mqtt";
    assert_eq!(h.entities[occ].name, "Hall motion Occupancy");
    // No name: the device class names it.
    assert_eq!(h.entities[lux].name, "Hall motion Illuminance");
    assert!(h.entities[bat].diagnostic);
    assert!(
        !h.entities.contains_key("sensor.lq"),
        "disabled by default: skipped"
    );

    publish(
        &mut h,
        "zigbee2mqtt/Hall motion",
        r#"{"occupancy":true,"illuminance":31,"battery":97,"linkquality":60}"#,
    );
    assert_eq!(h.states[occ], Some(EntityState::On { on: Some(true) }));
    assert_eq!(
        h.states[lux],
        Some(EntityState::Number { value: Some(31.0) })
    );
    assert_eq!(
        h.states[bat],
        Some(EntityState::Number { value: Some(97.0) })
    );
    publish(
        &mut h,
        "zigbee2mqtt/Hall motion",
        r#"{"occupancy":false,"illuminance":30}"#,
    );
    assert_eq!(h.states[occ], Some(EntityState::On { on: Some(false) }));
    // A message without battery leaves the battery alone.
    assert_eq!(
        h.states[bat],
        Some(EntityState::Number { value: Some(97.0) })
    );
}

#[test]
fn tasmota_basic_light_with_base_topic_and_abbreviations() {
    let (mut h, mut seen) = connected();
    publish(
        &mut h,
        "homeassistant/light/A1B2C3_LI_1/config",
        &json!({
            "~": "tasmota_A1B2C3/",
            "name": "Desk lamp",
            "uniq_id": "A1B2C3_LI_1",
            "cmd_t": "~cmnd/POWER",
            "stat_t": "~tele/STATE",
            "stat_val_tpl": "{{value_json.POWER}}",
            "pl_off": "OFF", "pl_on": "ON",
            "avty_t": "~tele/LWT", "pl_avail": "Online", "pl_not_avail": "Offline",
            "bri_cmd_t": "~cmnd/Dimmer", "bri_stat_t": "~tele/STATE", "bri_scl": 100,
            "on_cmd_type": "brightness",
            "bri_val_tpl": "{{value_json.Dimmer}}",
            "dev": {"ids": ["A1B2C3"], "name": "Desk", "mdl": "Sonoff Basic", "sw": "13.1.0", "mf": "Tasmota"}
        })
        .to_string(),
    );
    let key = "light.A1B2C3_LI_1";
    assert_eq!(h.entities[key].name, "Desk lamp");
    publish(&mut h, "tasmota_A1B2C3/tele/LWT", "Online");
    publish(
        &mut h,
        "tasmota_A1B2C3/tele/STATE",
        r#"{"POWER":"ON","Dimmer":50}"#,
    );
    assert_eq!(
        h.states[key],
        Some(EntityState::Light {
            on: Some(true),
            brightness: Some(128),
            color_temp_kelvin: None
        })
    );
    sent(&h, &mut seen);
    h.send(Event::Command {
        entity: key.into(),
        command: Command::TurnOn {
            brightness: Some(255),
            color_temp_kelvin: None,
            transition: None,
        },
    });
    let out: Vec<(String, String)> = sent(&h, &mut seen)
        .into_iter()
        .filter_map(|p| match p {
            Packet::Publish(p) => Some((p.topic, String::from_utf8(p.payload).unwrap())),
            _ => None,
        })
        .collect();
    // "brightness" lights are turned on by their dimmer alone.
    assert_eq!(
        out,
        [("tasmota_A1B2C3/cmnd/Dimmer".to_string(), "100".to_string())]
    );
    h.send(Event::Command {
        entity: key.into(),
        command: Command::TurnOff { transition: None },
    });
    let Packet::Publish(p) = &sent(&h, &mut seen)[0] else {
        panic!()
    };
    assert_eq!(
        (p.topic.as_str(), p.payload.as_slice()),
        ("tasmota_A1B2C3/cmnd/POWER", &b"OFF"[..])
    );
}

#[test]
fn device_discovery_with_components() {
    let (mut h, _) = connected();
    let cfg = json!({
        "dev": {"ids": "ea334450945afc", "name": "Kitchen plug", "mf": "Bla electronics", "mdl": "xya"},
        "o": {"name": "bla2mqtt", "sw": "2.1"},
        "cmps": {
            "relay": {"p": "switch", "uniq_id": "plug_relay", "cmd_t": "plug/set", "val_tpl": "{{ value_json.state }}"},
            "power": {"p": "sensor", "uniq_id": "plug_power", "dev_cla": "power", "unit_of_meas": "W", "val_tpl": "{{ value_json.power }}"},
            "button": {"p": "button", "uniq_id": "plug_identify"}
        },
        "stat_t": "plug/state",
        "qos": 1
    });
    publish(
        &mut h,
        "homeassistant/device/plug1/config",
        &cfg.to_string(),
    );
    assert_eq!(h.entities["switch.plug_relay"].name, "Kitchen plug");
    assert_eq!(h.entities["sensor.plug_power"].name, "Kitchen plug Power");
    publish(&mut h, "plug/state", r#"{"state":"ON","power":12.5}"#);
    assert_eq!(
        h.states["switch.plug_relay"],
        Some(EntityState::On { on: Some(true) })
    );
    assert_eq!(
        h.states["sensor.plug_power"],
        Some(EntityState::Number { value: Some(12.5) })
    );
    assert_eq!(h.plugin.unsupported["button"], 1);

    // Re-announced without the power sensor (`{"p": "sensor"}` alone removes it).
    let mut cfg2 = cfg.clone();
    cfg2["cmps"]["power"] = json!({"p": "sensor"});
    publish(
        &mut h,
        "homeassistant/device/plug1/config",
        &cfg2.to_string(),
    );
    assert!(!h.entities.contains_key("sensor.plug_power"));
    assert!(h.entities.contains_key("switch.plug_relay"));
    assert_eq!(
        h.states["switch.plug_relay"],
        Some(EntityState::On { on: Some(true) }),
        "state kept"
    );
}

#[test]
fn optimistic_switch_and_off_delay() {
    let (mut h, _) = connected();
    publish(
        &mut h,
        "homeassistant/switch/fan/config",
        &json!({"name": "Fan", "unique_id": "fan", "command_topic": "fan/set", "payload_on": 1, "payload_off": 0})
            .to_string(),
    );
    h.send(Event::Command {
        entity: "switch.fan".into(),
        command: Command::TurnOn {
            brightness: None,
            color_temp_kelvin: None,
            transition: None,
        },
    });
    assert_eq!(
        h.states["switch.fan"],
        Some(EntityState::On { on: Some(true) })
    );

    publish(
        &mut h,
        "homeassistant/binary_sensor/rf/doorbell/config",
        &json!({"name": "Doorbell", "unique_id": "bell", "state_topic": "rf/bell", "off_delay": 5})
            .to_string(),
    );
    publish(&mut h, "rf/bell", "ON");
    assert_eq!(
        h.states["binary_sensor.bell"],
        Some(EntityState::On { on: Some(true) })
    );
    let (&id, _) = h
        .timers
        .iter()
        .find(|(id, _)| **id >= crate::ENTITY_TIMERS)
        .unwrap();
    h.send(Event::Timer { id });
    assert_eq!(
        h.states["binary_sensor.bell"],
        Some(EntityState::On { on: Some(false) })
    );
}

#[test]
fn reconnects_and_resubscribes() {
    let (mut h, mut seen) = connected();
    publish(
        &mut h,
        "homeassistant/sensor/t/config",
        &json!({"name": "Outdoor", "unique_id": "t", "state_topic": "weather/t", "unit_of_measurement": "°C"})
            .to_string(),
    );
    publish(&mut h, "weather/t", "-3.5");
    assert_eq!(
        h.states["sensor.t"],
        Some(EntityState::Number { value: Some(-3.5) })
    );
    let conn = h.plugin.conn;
    h.send(Event::Closed { conn, error: None });
    assert_eq!(h.states["sensor.t"], None);
    assert!(h.timers.contains_key(&crate::RECONNECT));
    h.send(Event::Timer {
        id: crate::RECONNECT,
    });
    let conn = h.plugin.conn;
    h.send(Event::Connected {
        conn,
        certificate: None,
    });
    h.send(Event::Received {
        conn,
        data: Packet::ConnAck {
            session_present: false,
            code: enbygg_mqtt::ConnectCode::Accepted,
        }
        .to_bytes(),
    });
    let filters: Vec<String> = sent(&h, &mut seen)
        .into_iter()
        .flat_map(|p| match p {
            Packet::Subscribe { filters, .. } => filters.into_iter().map(|f| f.0).collect(),
            _ => vec![],
        })
        .collect();
    assert!(filters.contains(&"weather/t".to_string()), "{filters:?}");
    // Back with its last value until the retained message refreshes it.
    assert_eq!(
        h.states["sensor.t"],
        Some(EntityState::Number { value: Some(-3.5) })
    );
    // A QoS 1 message is acknowledged.
    h.send(Event::Received {
        conn,
        data: Packet::Publish(Publish::new("weather/t", b"-4".to_vec()).qos(QoS::AtLeastOnce, 77))
            .to_bytes(),
    });
    assert!(sent(&h, &mut seen).contains(&Packet::PubAck(77)));
    assert_eq!(
        h.states["sensor.t"],
        Some(EntityState::Number { value: Some(-4.0) })
    );
}

#[test]
fn bad_login_waits_long() {
    let mut h = Harness::<Mqtt>::new();
    h.start(json!({"host": "broker.lan", "port": 1884}));
    let conn = h.plugin.conn;
    h.send(Event::Connected {
        conn,
        certificate: None,
    });
    h.send(Event::Received {
        conn,
        data: Packet::ConnAck {
            session_present: false,
            code: enbygg_mqtt::ConnectCode::BadCredentials,
        }
        .to_bytes(),
    });
    assert!(h.actions.iter().any(|a| matches!(a, Action::Log { message, .. } if message.contains("wrong username or password"))));
    assert_eq!(h.timers[&crate::RECONNECT] - h.now_ms, 60_000);
}
