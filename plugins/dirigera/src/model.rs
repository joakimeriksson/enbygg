//! What a DIRIGERA device becomes in enbygg. Pure functions over the hub's JSON, so they can be
//! tested against captured device lists.
//!
//! A device looks like:
//!
//! ```json
//! {"id": "…", "deviceType": "light", "isReachable": true,
//!  "attributes": {"customName": "Hallway", "isOn": true, "lightLevel": 60,
//!                 "colorTemperature": 2700, "colorTemperatureMin": 4000, "colorTemperatureMax": 2202},
//!  "capabilities": {"canReceive": ["isOn", "lightLevel", "colorTemperature"]},
//!  "room": {"name": "Hall"}}
//! ```

use enbygg_plugin::EntityState;
use enbygg_plugin::entity::DeviceDesc;
use serde_json::{Map, Value};

/// What a light can do: dimmable, and the colour temperature range in kelvin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LightFeatures {
    pub brightness: bool,
    pub color_temp: Option<(u32, u32)>,
}

/// One entity to create for a device.
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Light(LightFeatures),
    Switch,
    /// `binary_sensor` with this device class, reading this boolean attribute.
    Binary {
        class: &'static str,
        attribute: &'static str,
    },
    /// `sensor` reading a numeric attribute.
    Sensor(&'static SensorDef),
}

#[derive(Debug, PartialEq)]
pub struct SensorDef {
    pub attribute: &'static str,
    /// Appended to the device name: "Hallway Temperature".
    pub suffix: &'static str,
    pub device_class: Option<&'static str>,
    pub unit: Option<&'static str>,
    pub precision: Option<usize>,
}

const SENSORS: &[SensorDef] = &[
    SensorDef {
        attribute: "currentTemperature",
        suffix: "Temperature",
        device_class: Some("temperature"),
        unit: Some("°C"),
        precision: Some(1),
    },
    SensorDef {
        attribute: "currentRH",
        suffix: "Humidity",
        device_class: Some("humidity"),
        unit: Some("%"),
        precision: Some(0),
    },
    SensorDef {
        attribute: "currentPM25",
        suffix: "PM2.5",
        device_class: Some("pm25"),
        unit: Some("µg/m³"),
        precision: Some(0),
    },
    SensorDef {
        attribute: "currentCO2",
        suffix: "CO2",
        device_class: Some("carbon_dioxide"),
        unit: Some("ppm"),
        precision: Some(0),
    },
    SensorDef {
        attribute: "vocIndex",
        suffix: "VOC index",
        device_class: None,
        unit: None,
        precision: Some(0),
    },
    SensorDef {
        attribute: "illuminance",
        suffix: "Illuminance",
        device_class: Some("illuminance"),
        unit: Some("lx"),
        precision: Some(0),
    },
    SensorDef {
        attribute: "currentActivePower",
        suffix: "Power",
        device_class: Some("power"),
        unit: Some("W"),
        precision: Some(1),
    },
    SensorDef {
        attribute: "totalEnergyConsumed",
        suffix: "Energy",
        device_class: Some("energy"),
        unit: Some("kWh"),
        precision: Some(2),
    },
    SensorDef {
        attribute: "batteryPercentage",
        suffix: "Battery",
        device_class: Some("battery"),
        unit: Some("%"),
        precision: Some(0),
    },
];

pub fn id(device: &Value) -> Option<&str> {
    device.get("id")?.as_str()
}

pub fn device_type(device: &Value) -> &str {
    device
        .get("deviceType")
        .or_else(|| device.get("type"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

pub fn attrs(device: &Value) -> Option<&Map<String, Value>> {
    device.get("attributes")?.as_object()
}

fn attr<'a>(device: &'a Value, key: &str) -> Option<&'a Value> {
    attrs(device)?.get(key)
}

pub fn reachable(device: &Value) -> bool {
    device
        .get("isReachable")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// The name the user gave the device in the IKEA app, else its model.
pub fn name(device: &Value) -> String {
    for key in ["customName", "model"] {
        if let Some(n) = attr(device, key).and_then(Value::as_str)
            && !n.trim().is_empty()
        {
            return n.trim().to_string();
        }
    }
    format!("DIRIGERA {}", device_type(device))
}

pub fn room(device: &Value) -> Option<&str> {
    device.get("room")?.get("name")?.as_str()
}

/// The device for enbygg's device registry: name, IKEA's model and firmware, and its room.
pub fn device(id: &str, device: &Value) -> DeviceDesc {
    let text = |key: &str| {
        attr(device, key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let mut d = DeviceDesc::new(id, &name(device));
    d.manufacturer = Some(text("manufacturer").unwrap_or("IKEA of Sweden").to_string());
    d.model = text("model").map(str::to_string);
    d.sw_version = text("firmwareVersion").map(str::to_string);
    d.serial_number = text("serialNumber").map(str::to_string);
    d.room = room(device).map(str::to_string);
    d
}

fn can_receive(device: &Value, cap: &str) -> bool {
    device
        .get("capabilities")
        .and_then(|c| c.get("canReceive"))
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(cap)))
}

/// The entities a device becomes, each with a key unique within the device ("" for the main
/// one). Unknown device types give only their sensors (battery, temperature, …).
pub fn entities(device: &Value) -> Vec<(String, Kind)> {
    let mut out = Vec::new();
    match device_type(device) {
        "light" => out.push((String::new(), Kind::Light(light_features(device)))),
        "outlet" => out.push((String::new(), Kind::Switch)),
        "motionSensor" | "occupancySensor" => out.push((
            String::new(),
            Kind::Binary {
                class: "motion",
                attribute: "isDetected",
            },
        )),
        "openCloseSensor" => out.push((
            String::new(),
            Kind::Binary {
                class: "opening",
                attribute: "isOpen",
            },
        )),
        "waterSensor" => out.push((
            String::new(),
            Kind::Binary {
                class: "moisture",
                attribute: "waterLeakDetected",
            },
        )),
        _ => {}
    }
    for s in SENSORS {
        if attr(device, s.attribute).is_some_and(Value::is_number) {
            out.push((s.attribute.to_string(), Kind::Sensor(s)));
        }
    }
    out
}

/// Device types enbygg knows it does not support yet (so it can say so once).
pub fn unsupported(device: &Value) -> Option<&str> {
    match device_type(device) {
        t @ ("blinds" | "speaker" | "airPurifier" | "repeater") => Some(t),
        _ => None,
    }
}

fn light_features(device: &Value) -> LightFeatures {
    let num = |k: &str| attr(device, k).and_then(Value::as_f64);
    let dimmable = can_receive(device, "lightLevel") || num("lightLevel").is_some();
    let temp = can_receive(device, "colorTemperature") || num("colorTemperature").is_some();
    let color_temp = temp.then(|| {
        // The hub reports min/max in mireds order (min is the *higher* kelvin): sort them.
        let a = num("colorTemperatureMin").unwrap_or(2202.0);
        let b = num("colorTemperatureMax").unwrap_or(4000.0);
        (a.min(b).round() as u32, a.max(b).round() as u32)
    });
    LightFeatures {
        brightness: dimmable || temp,
        color_temp,
    }
}

/// HA brightness 0–255 from the hub's 1–100.
pub fn brightness_from_level(level: f64) -> u8 {
    (level.clamp(0.0, 100.0) * 255.0 / 100.0).round() as u8
}

/// The hub's 1–100 from HA brightness.
pub fn level_from_brightness(b: u8) -> u8 {
    ((f64::from(b) * 100.0 / 255.0).round() as u8).max(1)
}

pub fn light_state(device: &Value, f: &LightFeatures) -> EntityState {
    EntityState::Light {
        on: attr(device, "isOn").and_then(Value::as_bool),
        brightness: f
            .brightness
            .then(|| attr(device, "lightLevel").and_then(Value::as_f64))
            .flatten()
            .map(brightness_from_level),
        color_temp_kelvin: f
            .color_temp
            .and(attr(device, "colorTemperature").and_then(Value::as_f64))
            .map(|k| k.round() as u32),
    }
}

pub fn bool_attr(device: &Value, key: &str) -> Option<bool> {
    attr(device, key).and_then(Value::as_bool)
}

pub fn num_attr(device: &Value, key: &str) -> Option<f64> {
    attr(device, key).and_then(Value::as_f64)
}

/// Merge a `deviceStateChanged` event's data into a stored device.
pub fn merge(device: &mut Value, change: &Value) {
    let Some(obj) = device.as_object_mut() else {
        return;
    };
    if let Some(r) = change.get("isReachable") {
        obj.insert("isReachable".into(), r.clone());
    }
    if let Some(Value::Object(new)) = change.get("attributes") {
        let entry = obj
            .entry("attributes")
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(a) = entry.as_object_mut() {
            for (k, v) in new {
                a.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(room) = change.get("room") {
        obj.insert("room".into(), room.clone());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn light() -> Value {
        json!({"id": "l1", "type": "light", "deviceType": "light", "isReachable": true,
               "attributes": {"customName": "Hallway", "model": "TRADFRI bulb", "isOn": true,
                              "lightLevel": 60, "colorTemperature": 2700,
                              "colorTemperatureMin": 4000, "colorTemperatureMax": 2202},
               "capabilities": {"canSend": [], "canReceive": ["customName", "isOn", "lightLevel", "colorTemperature"]},
               "room": {"id": "r1", "name": "Hall"}})
    }

    #[test]
    fn maps_devices() {
        let l = light();
        let ents = entities(&l);
        assert_eq!(ents.len(), 1);
        let Kind::Light(f) = &ents[0].1 else { panic!() };
        assert_eq!(f.color_temp, Some((2202, 4000)));
        assert_eq!(
            light_state(&l, f),
            EntityState::Light {
                on: Some(true),
                brightness: Some(153),
                color_temp_kelvin: Some(2700)
            }
        );
        assert_eq!(name(&l), "Hallway");
        assert_eq!(room(&l), Some("Hall"));

        let env = json!({"id": "e1", "deviceType": "environmentSensor",
                         "attributes": {"customName": "Bedroom air", "currentTemperature": 21.5,
                                        "currentRH": 40, "currentPM25": 3, "vocIndex": 100}});
        let keys: Vec<String> = entities(&env).into_iter().map(|e| e.0).collect();
        assert_eq!(
            keys,
            ["currentTemperature", "currentRH", "currentPM25", "vocIndex"]
        );

        let motion = json!({"id": "m1", "deviceType": "motionSensor",
                            "attributes": {"customName": "Hall motion", "isDetected": false, "batteryPercentage": 87}});
        let e = entities(&motion);
        assert_eq!(
            e[0].1,
            Kind::Binary {
                class: "motion",
                attribute: "isDetected"
            }
        );
        assert_eq!(e[1].0, "batteryPercentage");

        let blinds =
            json!({"id": "b1", "deviceType": "blinds", "attributes": {"batteryPercentage": 50}});
        assert_eq!(unsupported(&blinds), Some("blinds"));
        assert_eq!(entities(&blinds).len(), 1, "battery still shown");
    }

    #[test]
    fn brightness_round_trips() {
        for level in 1..=100u8 {
            assert_eq!(
                level_from_brightness(brightness_from_level(f64::from(level))),
                level
            );
        }
        assert_eq!(level_from_brightness(0), 1);
        assert_eq!(level_from_brightness(255), 100);
    }

    #[test]
    fn merges_events() {
        let mut l = light();
        merge(
            &mut l,
            &json!({"id": "l1", "attributes": {"isOn": false}, "isReachable": false}),
        );
        assert_eq!(bool_attr(&l, "isOn"), Some(false));
        assert_eq!(num_attr(&l, "lightLevel"), Some(60.0));
        assert!(!reachable(&l));
    }
}
