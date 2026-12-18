//! A pretend Zigbee2MQTT, for trying enbygg's MQTT support without Zigbee hardware.
//!
//! ```text
//! cargo run -p enbygg-mqtt-broker --example fake_zigbee2mqtt -- 127.0.0.1:1883 [user password]
//! ```
//!
//! It publishes a device list the way Zigbee2MQTT does (`zigbee2mqtt/bridge/devices`,
//! retained): a bulb, a plug with a power meter, a motion sensor, a climate sensor, a door
//! contact, a water leak sensor and a radiator valve. It answers `…/set` and `…/get`, and sends
//! sensor readings every few seconds.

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

fn numeric(name: &str, unit: &str) -> Value {
    json!({"type": "numeric", "name": name, "property": name, "access": 1, "unit": unit})
}

fn binary(name: &str, on: Value, off: Value) -> Value {
    json!({"type": "binary", "name": name, "property": name, "access": 1,
           "value_on": on, "value_off": off})
}

fn on_off() -> Value {
    json!({"type": "binary", "name": "state", "property": "state", "access": 7,
           "value_on": "ON", "value_off": "OFF", "value_toggle": "TOGGLE"})
}

fn dev(
    ieee: &str,
    name: &str,
    kind: &str,
    vendor: &str,
    model: &str,
    what: &str,
    exposes: Value,
) -> Value {
    json!({"ieee_address": ieee, "type": kind, "friendly_name": name, "interview_completed": true,
           "supported": true, "disabled": false, "software_build_id": "1.2.3",
           "definition": {"vendor": vendor, "model": model, "description": what, "exposes": exposes}})
}

/// `zigbee2mqtt/bridge/devices`, as Zigbee2MQTT 2.x publishes it.
fn device_list() -> Value {
    let lqi = json!({"type": "numeric", "name": "linkquality", "property": "linkquality",
                     "access": 1, "unit": "lqi", "category": "diagnostic"});
    json!([
        {"ieee_address": "0x00124b0000000000", "type": "Coordinator", "friendly_name": "Coordinator", "definition": null},
        dev("0x000b57fffec6a5b2", "Living room bulb", "Router", "IKEA", "LED1836G9",
            "TRADFRI bulb E27 WS 806 lm", json!([
                {"type": "light", "features": [on_off(),
                    {"type": "numeric", "name": "brightness", "property": "brightness", "access": 7, "value_min": 0, "value_max": 254},
                    {"type": "numeric", "name": "color_temp", "property": "color_temp", "access": 7, "unit": "mired", "value_min": 250, "value_max": 454}]},
                lqi])),
        dev("0x0017880102030405", "Coffee machine plug", "Router", "IKEA", "E1603", "TRADFRI control outlet",
            json!([{"type": "switch", "features": [on_off()]}, numeric("power", "W"), numeric("energy", "kWh"), lqi])),
        dev("0x00158d0001a2b3c4", "Hallway motion", "EndDevice", "Aqara", "RTCGQ11LM", "Motion sensor",
            json!([binary("occupancy", json!(true), json!(false)), numeric("illuminance", "lx"), numeric("battery", "%"), lqi])),
        dev("0x00158d0001a2b3c5", "Bedroom climate", "EndDevice", "Aqara", "WSDCGQ11LM", "Temperature and humidity sensor",
            json!([numeric("temperature", "°C"), numeric("humidity", "%"), numeric("pressure", "hPa"), numeric("battery", "%")])),
        dev("0x00158d0001a2b3c6", "Hall/Front door", "EndDevice", "Aqara", "MCCGQ11LM", "Door and window sensor",
            json!([binary("contact", json!(false), json!(true)), numeric("battery", "%")])),
        dev("0x00158d0001a2b3c7", "Badrum/Leak sensor", "EndDevice", "Aqara", "SJCGQ11LM", "Water leak sensor",
            json!([binary("water_leak", json!(true), json!(false)), numeric("battery", "%")])),
        dev("0x00158d0001a2b3c8", "Radiator", "EndDevice", "Tuya", "TS0601", "Radiator valve",
            json!([{"type": "climate", "features": []}, numeric("battery", "%")])),
    ])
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
        filters: vec![("zigbee2mqtt/#".into(), QoS::AtMostOnce)],
    });

    let mut bulb = json!({"state": "OFF", "brightness": 180, "color_temp": 370, "color_mode": "color_temp", "power_on_behavior": "previous", "linkquality": 120});
    let mut plug = json!({"state": "OFF", "power": 0.0, "energy": 12.41, "linkquality": 96});
    let mut motion =
        json!({"occupancy": false, "illuminance": 42, "battery": 87, "linkquality": 60});
    let mut climate =
        json!({"temperature": 20.4, "humidity": 41.2, "pressure": 1013.1, "battery": 93});
    let mut door = json!({"contact": true, "battery": 100});
    let leak = json!({"water_leak": false, "battery": 98});

    z.publish("zigbee2mqtt/bridge/devices", &device_list(), true);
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
        z.publish("zigbee2mqtt/Hall/Front door", d, true);
    };
    states(&mut z, &bulb, &plug, &motion, &climate, &door);
    z.publish("zigbee2mqtt/Badrum/Leak sensor", &leak, true);
    println!(
        "fake Zigbee2MQTT: {} devices on {addr}",
        device_list().as_array().map_or(0, |d| d.len() - 1)
    );

    let started = Instant::now();
    let mut tick = 0u64;
    let mut last = Instant::now();
    loop {
        for p in z.poll() {
            let text = String::from_utf8_lossy(&p.payload).to_string();
            let Some(rest) = p.topic.strip_prefix("zigbee2mqtt/") else {
                continue;
            };
            if let Some(name) = rest.strip_suffix("/get") {
                println!("state asked for {name}");
                match name {
                    "Living room bulb" => z.publish(&p.topic.replace("/get", ""), &bulb, true),
                    "Coffee machine plug" => z.publish(&p.topic.replace("/get", ""), &plug, true),
                    _ => {}
                }
                continue;
            }
            let Some(name) = rest.strip_suffix("/set") else {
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
                z.publish("zigbee2mqtt/Hall/Front door", &door, true);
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
