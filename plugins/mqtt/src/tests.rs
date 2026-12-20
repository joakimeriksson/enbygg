#![allow(clippy::unwrap_used)]

use enbygg_mqtt::{ConnectCode, Decoder, Packet, Publish};
use enbygg_plugin::entity::{EntityState, Kind};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, Event};
use serde_json::{Value, json};

use crate::Mqtt;

type H = Harness<Mqtt>;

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

fn subscriptions(h: &H, from: &mut usize) -> Vec<String> {
    sent(h, from)
        .into_iter()
        .flat_map(|p| match p {
            Packet::Subscribe { filters, .. } => filters.into_iter().map(|f| f.0).collect(),
            _ => Vec::new(),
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

/// Let time pass, answering the plugin's pings like a broker would.
fn wait(h: &mut H, ms: i64) {
    let mut left = ms;
    while left > 0 {
        let step = left.min(10_000);
        h.advance(step);
        left -= step;
        let conn = h.plugin.conn;
        h.send(Event::Received {
            conn,
            data: Packet::PingResp.to_bytes(),
        });
    }
}

fn connected(config: Value) -> (H, usize) {
    let mut h = H::new();
    h.start(config);
    let conn = h.plugin.conn;
    h.send(Event::Connected {
        conn,
        certificate: None,
    });
    h.send(Event::Received {
        conn,
        data: Packet::ConnAck {
            session_present: false,
            code: ConnectCode::Accepted,
        }
        .to_bytes(),
    });
    let mut seen = 0;
    let subs = subscriptions(&h, &mut seen);
    assert_eq!(subs.len(), 1);
    assert!(subs[0].ends_with("/#"), "{subs:?}");
    (h, seen)
}

/// What the ThermIQ bridge on the old NUC really announces (two of its values).
fn thermiq_config(key: &str, name: &str, unit: Option<&str>, class: &str) -> String {
    let mut c = json!({
        "state_topic": "thermiq_usb/thermia/state",
        "availability_topic": "thermiq_usb/thermia/availability",
        "expire_after": 300,
        "device": {"identifiers": ["thermiq_usb_thermia"], "name": "Thermia",
                   "manufacturer": "Thermia", "model": "read through ThermIQ-USB"},
        "name": name,
        "unique_id": format!("thermiq_usb_thermia_{key}"),
        "value_template": format!("{{{{ value_json.{key} }}}}"),
        "device_class": class,
    });
    if let Some(u) = unit {
        c["unit_of_measurement"] = json!(u);
        c["state_class"] = json!("measurement");
    }
    c.to_string()
}

const THERMIQ_STATE: &str = r#"{"outdoor_temp": 2, "supply_temp": 37, "hot_water_temp": 63,
  "brine_out_temp": -1, "compressor": "ON", "alarm": "OFF", "indoor_temp": 20.0}"#;

#[test]
fn a_thermia_heat_pump_through_the_thermiq_bridge() {
    let (mut h, mut seen) = connected(json!({"host": "192.168.101.59"}));
    publish(
        &mut h,
        "homeassistant/sensor/thermiq_usb_thermia/outdoor_temp/config",
        &thermiq_config(
            "outdoor_temp",
            "Outdoor temperature",
            Some("°C"),
            "temperature",
        ),
    );
    publish(
        &mut h,
        "homeassistant/binary_sensor/thermiq_usb_thermia/compressor/config",
        &thermiq_config("compressor", "Compressor", None, "running"),
    );
    let subs = subscriptions(&h, &mut seen);
    assert!(
        subs.contains(&"thermiq_usb/thermia/state".to_string()),
        "{subs:?}"
    );
    assert!(subs.contains(&"thermiq_usb/thermia/availability".to_string()));

    let t = &h.entities["thermiq_usb_thermia_outdoor_temp"];
    assert_eq!(t.name, "Thermia Outdoor temperature");
    let dev = t.device.as_ref().unwrap();
    assert_eq!(
        (dev.key.as_str(), dev.name.as_str()),
        ("thermiq_usb_thermia", "Thermia")
    );
    assert!(matches!(&t.kind, Kind::Sensor { unit: Some(u), .. } if u == "°C"));
    assert!(matches!(
        &h.entities["thermiq_usb_thermia_compressor"].kind,
        Kind::BinarySensor { device_class: Some(c) } if c == "running"
    ));

    // Nothing is shown as available until the bridge says it is online.
    assert_eq!(h.state("thermiq_usb_thermia_outdoor_temp"), None);
    publish(&mut h, "thermiq_usb/thermia/availability", "online");
    publish(&mut h, "thermiq_usb/thermia/state", THERMIQ_STATE);
    assert_eq!(h.number("thermiq_usb_thermia_outdoor_temp"), Some(2.0));
    assert_eq!(
        h.state("thermiq_usb_thermia_compressor"),
        Some(&EntityState::On { on: Some(true) })
    );

    // The bridge stops publishing: after five minutes the values are unavailable, not frozen.
    wait(&mut h, 299_000);
    assert_eq!(h.number("thermiq_usb_thermia_outdoor_temp"), Some(2.0));
    wait(&mut h, 10_000);
    assert_eq!(h.state("thermiq_usb_thermia_outdoor_temp"), None);
    publish(
        &mut h,
        "thermiq_usb/thermia/state",
        &THERMIQ_STATE.replace("\"outdoor_temp\": 2", "\"outdoor_temp\": 1"),
    );
    assert_eq!(h.number("thermiq_usb_thermia_outdoor_temp"), Some(1.0));

    // The bridge's last will.
    publish(&mut h, "thermiq_usb/thermia/availability", "offline");
    assert_eq!(h.state("thermiq_usb_thermia_compressor"), None);
}

#[test]
fn short_keys_and_the_topic_base_are_expanded() {
    let (mut h, mut seen) = connected(json!({}));
    let cfg = json!({
        "name": "Power", "~": "tasmota/plug1", "stat_t": "~/SENSOR",
        "avty_t": "~/LWT", "pl_avail": "Online", "pl_not_avail": "Offline",
        "uniq_id": "plug1_power", "unit_of_meas": "W", "dev_cla": "power", "stat_cla": "measurement",
        "val_tpl": "{{value_json['ENERGY']['Power']}}",
        "dev": {"ids": ["A1B2C3"], "name": "Plug 1", "mf": "Tasmota", "mdl": "Sonoff S31", "sa": "Kök"}
    });
    publish(
        &mut h,
        "homeassistant/sensor/A1B2C3/plug1_power/config",
        &cfg.to_string(),
    );
    let subs = subscriptions(&h, &mut seen);
    assert!(
        subs.contains(&"tasmota/plug1/SENSOR".to_string()),
        "{subs:?}"
    );
    assert!(subs.contains(&"tasmota/plug1/LWT".to_string()));
    let e = &h.entities["plug1_power"];
    assert_eq!(e.name, "Plug 1 Power");
    assert_eq!(e.device.as_ref().unwrap().room.as_deref(), Some("Kök"));
    publish(&mut h, "tasmota/plug1/LWT", "Online");
    publish(
        &mut h,
        "tasmota/plug1/SENSOR",
        r#"{"ENERGY":{"Power":42,"Today":1.2}}"#,
    );
    assert_eq!(h.number("plug1_power"), Some(42.0));
}

#[test]
fn templates_and_components_it_cannot_read_are_named_in_the_log() {
    let (mut h, _) = connected(json!({}));
    let cfg = json!({"name": "Fahrenheit", "stat_t": "x/state", "uniq_id": "f",
                     "val_tpl": "{{ value_json.t * 1.8 + 32 }}"});
    publish(&mut h, "homeassistant/sensor/x/f/config", &cfg.to_string());
    publish(
        &mut h,
        "homeassistant/climate/x/heat/config",
        r#"{"name": "Heating"}"#,
    );
    assert!(!h.entities.contains_key("f"));
    let log = h.messages().join("\n");
    assert!(log.contains("homeassistant/sensor/x/f/config"), "{log}");
    assert!(log.contains("value_json.t * 1.8 + 32"), "{log}");
    assert!(
        log.contains("climate entities are not read yet; skipping Heating"),
        "{log}"
    );
}

#[test]
fn an_empty_announcement_removes_the_entity_and_plain_values_work() {
    let (mut h, _) = connected(json!({"discovery_prefix": "ha/"}));
    // A different prefix: the default subscription was checked in `connected`; resubscribe here.
    let cfg = json!({"name": "Door", "state_topic": "door/state", "payload_on": "1", "payload_off": "0",
                     "device_class": "door"});
    publish(&mut h, "ha/binary_sensor/door/config", &cfg.to_string());
    publish(&mut h, "door/state", "1");
    assert_eq!(
        h.state("binary_sensor/door"),
        Some(&EntityState::On { on: Some(true) })
    );
    assert_eq!(h.entities["binary_sensor/door"].name, "Door");
    publish(&mut h, "door/state", "0");
    assert_eq!(
        h.state("binary_sensor/door"),
        Some(&EntityState::On { on: Some(false) })
    );
    publish(&mut h, "ha/binary_sensor/door/config", "");
    assert!(!h.entities.contains_key("binary_sensor/door"));
}
