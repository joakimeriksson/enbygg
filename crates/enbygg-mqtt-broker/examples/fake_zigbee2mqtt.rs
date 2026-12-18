//! A pretend Zigbee2MQTT, for trying enbygg's MQTT support without Zigbee hardware.
//!
//! ```text
//! cargo run -p enbygg-mqtt-broker --example fake_zigbee2mqtt -- 127.0.0.1:1883 [user password]
//! ```
//!
//! It announces a bulb, a plug with a power meter, a motion sensor, a climate sensor and a
//! door contact the way Zigbee2MQTT does (HA discovery, retained), answers `…/set` commands,
//! and sends sensor readings every few seconds.

#![allow(clippy::unwrap_used)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use enbygg_mqtt::{Connect, Decoder, Packet, Publish, QoS};
use serde_json::{Value, json};

struct Z2m {
    s: TcpStream,
    d: Decoder,
}

impl Z2m {
    fn send(&mut self, p: Packet) {
        self.s.write_all(&p.to_bytes()).unwrap();
    }

    fn publish(&mut self, topic: &str, payload: &Value, retain: bool) {
        let p = Publish::new(topic, payload.to_string().into_bytes()).retain(retain);
        self.send(Packet::Publish(p));
    }

    fn poll(&mut self) -> Vec<Publish> {
        let mut buf = [0u8; 8192];
        let mut out = Vec::new();
        match self.s.read(&mut buf) {
            Ok(0) => panic!("the broker closed the connection"),
            Ok(n) => self.d.push(&buf[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => panic!("{e}"),
        }
        while let Some(p) = self.d.next_packet().unwrap() {
            if let Packet::Publish(p) = p {
                out.push(p);
            }
        }
        out
    }
}

fn device(id: &str, name: &str, vendor: &str, model: &str) -> Value {
    json!({"identifiers": [format!("zigbee2mqtt_{id}")], "name": name, "manufacturer": vendor,
           "model": model, "sw_version": "1.2.3", "via_device": "zigbee2mqtt_bridge"})
}

fn availability() -> Value {
    json!([{"topic": "zigbee2mqtt/bridge/state", "value_template": "{{ value_json.state }}"}])
}

/// (discovery topic, config) for every entity, Zigbee2MQTT style.
fn discovery() -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let mut add = |component: &str,
                   id: &str,
                   object: &str,
                   dev: &Value,
                   name: &str,
                   mut cfg: Value| {
        let base = json!({
            "availability": availability(),
            "device": dev,
            "name": if object == component { Value::Null } else { Value::from(name) },
            "unique_id": format!("{id}_{object}_zigbee2mqtt"),
            "origin": {"name": "Zigbee2MQTT", "sw": "2.1.0", "url": "https://www.zigbee2mqtt.io"},
        });
        for (k, v) in base.as_object().unwrap() {
            cfg[k] = v.clone();
        }
        out.push((
            format!("homeassistant/{component}/{id}/{object}/config"),
            cfg,
        ));
    };

    let bulb = device(
        "0x000b57fffec6a5b2",
        "Living room bulb",
        "IKEA",
        "TRADFRI bulb E27 WS 806 lm",
    );
    add(
        "light",
        "0x000b57fffec6a5b2",
        "light",
        &bulb,
        "",
        json!({
        "schema": "json", "brightness": true, "brightness_scale": 254,
        "supported_color_modes": ["color_temp"], "min_mireds": 250, "max_mireds": 454,
        "command_topic": "zigbee2mqtt/Living room bulb/set", "state_topic": "zigbee2mqtt/Living room bulb"}),
    );
    add(
        "select",
        "0x000b57fffec6a5b2",
        "power_on_behavior",
        &bulb,
        "Power-on behavior",
        json!({
        "entity_category": "config", "options": ["off", "on", "toggle", "previous"],
        "command_topic": "zigbee2mqtt/Living room bulb/set/power_on_behavior",
        "state_topic": "zigbee2mqtt/Living room bulb", "value_template": "{{ value_json.power_on_behavior }}"}),
    );

    let plug = device(
        "0x7cb03eaa0a0b3c4d",
        "Coffee machine plug",
        "IKEA",
        "TRETAKT smart plug",
    );
    add(
        "switch",
        "0x7cb03eaa0a0b3c4d",
        "switch",
        &plug,
        "",
        json!({
        "command_topic": "zigbee2mqtt/Coffee machine plug/set", "state_topic": "zigbee2mqtt/Coffee machine plug",
        "payload_on": "ON", "payload_off": "OFF", "value_template": "{{ value_json.state }}"}),
    );
    add(
        "sensor",
        "0x7cb03eaa0a0b3c4d",
        "power",
        &plug,
        "Power",
        json!({
        "device_class": "power", "unit_of_measurement": "W", "state_class": "measurement",
        "state_topic": "zigbee2mqtt/Coffee machine plug", "value_template": "{{ value_json.power }}"}),
    );
    add(
        "sensor",
        "0x7cb03eaa0a0b3c4d",
        "energy",
        &plug,
        "Energy",
        json!({
        "device_class": "energy", "unit_of_measurement": "kWh", "state_class": "total_increasing",
        "state_topic": "zigbee2mqtt/Coffee machine plug", "value_template": "{{ value_json.energy }}"}),
    );

    let motion = device("0x00158d0001a2b3c4", "Hallway motion", "Aqara", "RTCGQ11LM");
    add(
        "binary_sensor",
        "0x00158d0001a2b3c4",
        "occupancy",
        &motion,
        "Occupancy",
        json!({
        "device_class": "motion", "payload_on": true, "payload_off": false,
        "state_topic": "zigbee2mqtt/Hallway motion", "value_template": "{{ value_json.occupancy }}"}),
    );
    add(
        "sensor",
        "0x00158d0001a2b3c4",
        "illuminance",
        &motion,
        "Illuminance",
        json!({
        "device_class": "illuminance", "unit_of_measurement": "lx", "state_class": "measurement",
        "state_topic": "zigbee2mqtt/Hallway motion", "value_template": "{{ value_json.illuminance }}"}),
    );
    add(
        "sensor",
        "0x00158d0001a2b3c4",
        "battery",
        &motion,
        "Battery",
        json!({
        "device_class": "battery", "unit_of_measurement": "%", "state_class": "measurement",
        "entity_category": "diagnostic",
        "state_topic": "zigbee2mqtt/Hallway motion", "value_template": "{{ value_json.battery }}"}),
    );

    let climate = device(
        "0x00158d0002c3d4e5",
        "Bedroom climate",
        "Aqara",
        "WSDCGQ11LM",
    );
    for (object, name, class, unit) in [
        ("temperature", "Temperature", "temperature", "°C"),
        ("humidity", "Humidity", "humidity", "%"),
        ("pressure", "Pressure", "atmospheric_pressure", "hPa"),
    ] {
        add(
            "sensor",
            "0x00158d0002c3d4e5",
            object,
            &climate,
            name,
            json!({
            "device_class": class, "unit_of_measurement": unit, "state_class": "measurement",
            "state_topic": "zigbee2mqtt/Bedroom climate",
            "value_template": format!("{{{{ value_json.{object} }}}}")}),
        );
    }

    let door = device("0x00158d0003e4f5a6", "Front door", "Aqara", "MCCGQ11LM");
    add(
        "binary_sensor",
        "0x00158d0003e4f5a6",
        "contact",
        &door,
        "Door",
        json!({
        "device_class": "door", "payload_on": false, "payload_off": true,
        "state_topic": "zigbee2mqtt/Front door", "value_template": "{{ value_json.contact }}"}),
    );
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let addr = args
        .first()
        .cloned()
        .unwrap_or_else(|| "127.0.0.1:1883".into());
    let s = TcpStream::connect(&addr).unwrap_or_else(|e| panic!("{addr}: {e}"));
    s.set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut z = Z2m {
        s,
        d: Decoder::new(1 << 24),
    };
    z.send(Packet::Connect(Connect {
        username: args.get(1).cloned(),
        password: args.get(2).map(|p| p.as_bytes().to_vec()),
        will: Some(enbygg_mqtt::Will {
            topic: "zigbee2mqtt/bridge/state".into(),
            payload: br#"{"state":"offline"}"#.to_vec(),
            qos: QoS::AtMostOnce,
            retain: true,
        }),
        ..Connect::new("fake-zigbee2mqtt")
    }));
    z.send(Packet::Subscribe {
        packet_id: 1,
        filters: vec![
            ("zigbee2mqtt/+/set".into(), QoS::AtMostOnce),
            ("homeassistant/status".into(), QoS::AtMostOnce),
        ],
    });

    let mut bulb = json!({"state": "OFF", "brightness": 180, "color_temp": 370, "color_mode": "color_temp", "power_on_behavior": "previous", "linkquality": 120});
    let mut plug = json!({"state": "OFF", "power": 0.0, "energy": 12.41, "linkquality": 96});
    let mut motion =
        json!({"occupancy": false, "illuminance": 42, "battery": 87, "linkquality": 60});
    let mut climate =
        json!({"temperature": 20.4, "humidity": 41.2, "pressure": 1013.1, "battery": 93});
    let mut door = json!({"contact": true, "battery": 100});

    let announce = |z: &mut Z2m| {
        for (topic, cfg) in discovery() {
            z.publish(&topic, &cfg, true);
        }
    };
    announce(&mut z);
    z.publish(
        "zigbee2mqtt/bridge/state",
        &json!({"state": "online"}),
        true,
    );
    let states = |z: &mut Z2m, b: &Value, p: &Value, m: &Value, c: &Value, d: &Value| {
        z.publish("zigbee2mqtt/Living room bulb", b, true);
        z.publish("zigbee2mqtt/Coffee machine plug", p, true);
        z.publish("zigbee2mqtt/Hallway motion", m, true);
        z.publish("zigbee2mqtt/Bedroom climate", c, true);
        z.publish("zigbee2mqtt/Front door", d, true);
    };
    states(&mut z, &bulb, &plug, &motion, &climate, &door);
    println!(
        "fake Zigbee2MQTT: announced {} entities on {addr}",
        discovery().len()
    );

    let started = Instant::now();
    let mut tick = 0u64;
    let mut last = Instant::now();
    loop {
        for p in z.poll() {
            let text = String::from_utf8_lossy(&p.payload).to_string();
            if p.topic == "homeassistant/status" {
                if text == "online" {
                    println!("enbygg came online: announcing again");
                    announce(&mut z);
                    states(&mut z, &bulb, &plug, &motion, &climate, &door);
                }
                continue;
            }
            let Some(name) = p
                .topic
                .strip_prefix("zigbee2mqtt/")
                .and_then(|t| t.strip_suffix("/set"))
            else {
                continue;
            };
            // Like Zigbee2MQTT, a payload that is not JSON is the new state ("ON").
            let cmd: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({"state": text}));
            println!("command for {name}: {text}");
            let target = match name {
                "Living room bulb" => &mut bulb,
                "Coffee machine plug" => &mut plug,
                _ => continue,
            };
            for (k, v) in cmd.as_object().into_iter().flatten() {
                if k != "transition" {
                    target[k] = v.clone();
                }
            }
            if name == "Coffee machine plug" {
                plug["power"] = json!(if plug["state"] == "ON" { 1180.0 } else { 0.0 });
            }
            let topic = format!("zigbee2mqtt/{name}");
            let state = if name == "Living room bulb" {
                bulb.clone()
            } else {
                plug.clone()
            };
            z.publish(&topic, &state, true);
        }
        if last.elapsed() >= Duration::from_secs(5) {
            last = Instant::now();
            tick += 1;
            let t = started.elapsed().as_secs_f64();
            climate["temperature"] = json!(((20.4 + (t / 300.0).sin()) * 10.0).round() / 10.0);
            climate["humidity"] = json!(((41.0 + 3.0 * (t / 500.0).cos()) * 10.0).round() / 10.0);
            z.publish("zigbee2mqtt/Bedroom climate", &climate, true);
            motion["occupancy"] = json!(tick % 4 == 1);
            motion["illuminance"] = json!(40 + (tick % 7) * 3);
            z.publish("zigbee2mqtt/Hallway motion", &motion, true);
            if tick % 6 == 3 {
                door["contact"] = json!(!door["contact"].as_bool().unwrap_or(true));
                z.publish("zigbee2mqtt/Front door", &door, true);
            }
            if plug["state"] == "ON" {
                let e = plug["energy"].as_f64().unwrap_or(0.0) + 0.0016;
                plug["energy"] = json!((e * 1000.0).round() / 1000.0);
                z.publish("zigbee2mqtt/Coffee machine plug", &plug, true);
            }
            z.send(Packet::PingReq);
        }
    }
}
