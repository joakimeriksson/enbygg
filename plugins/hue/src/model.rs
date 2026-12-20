//! Hue API v2 resources as enbygg entities.
//!
//! `GET /clip/v2/resource` returns every resource on the bridge: devices, rooms, lights,
//! sensors' services, each device's Zigbee connectivity. Entities come from the services;
//! the device gives the name, maker and model, its room the area.

use std::collections::BTreeMap;

use enbygg_plugin::entity::{self, Command, DeviceDesc, EntityDesc, EntityState, StateClass};
use serde_json::{Map, Value as Json, json};

/// Resource types that become entities.
pub const ENTITY_TYPES: &[&str] = &[
    "light",
    "motion",
    "temperature",
    "light_level",
    "contact",
    "device_power",
    "button",
];

#[derive(Debug, Default, Clone)]
pub struct Bridge {
    /// Resource id → resource.
    pub res: BTreeMap<String, Json>,
}

fn s<'a>(v: &'a Json, path: &[&str]) -> Option<&'a Json> {
    path.iter().try_fold(v, |v, k| v.get(*k))
}

fn text(v: &Json, path: &[&str]) -> Option<String> {
    s(v, path).and_then(Json::as_str).map(str::to_string)
}

fn num(v: &Json, path: &[&str]) -> Option<f64> {
    s(v, path).and_then(Json::as_f64)
}

/// Merge an update into a resource: objects field by field, everything else replaced.
pub fn merge(into: &mut Json, update: &Json) {
    match (into, update) {
        (Json::Object(a), Json::Object(b)) => {
            for (k, v) in b {
                match a.get_mut(k) {
                    Some(existing) => merge(existing, v),
                    None => {
                        a.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (into, update) => *into = update.clone(),
    }
}

pub fn mirek_to_kelvin(m: f64) -> u32 {
    if m <= 0.0 {
        0
    } else {
        (1_000_000.0 / m).round() as u32
    }
}

impl Bridge {
    pub fn load(list: &[Json]) -> Self {
        let res = list
            .iter()
            .filter_map(|r| Some((r.get("id")?.as_str()?.to_string(), r.clone())))
            .collect();
        Self { res }
    }

    pub fn rtype(&self, id: &str) -> Option<&str> {
        self.res
            .get(id)
            .and_then(|r| r.get("type"))
            .and_then(Json::as_str)
    }

    /// The device that owns a service.
    pub fn owner(&self, id: &str) -> Option<&str> {
        self.res
            .get(id)
            .and_then(|r| s(r, &["owner", "rid"]))
            .and_then(Json::as_str)
    }

    fn device_name(&self, device: &str) -> String {
        self.res
            .get(device)
            .and_then(|d| text(d, &["metadata", "name"]))
            .unwrap_or_else(|| "Hue device".into())
    }

    fn room_of(&self, device: &str) -> Option<String> {
        self.res.values().find_map(|r| {
            if r.get("type").and_then(Json::as_str) != Some("room") {
                return None;
            }
            let has = r
                .get("children")?
                .as_array()?
                .iter()
                .any(|c| c.get("rid").and_then(Json::as_str) == Some(device));
            has.then(|| text(r, &["metadata", "name"])).flatten()
        })
    }

    fn device_desc(&self, device: &str) -> DeviceDesc {
        let mut d = DeviceDesc::new(device, &self.device_name(device));
        if let Some(dev) = self.res.get(device) {
            if let Some(v) = text(dev, &["product_data", "manufacturer_name"]) {
                d = d.manufacturer(&v);
            }
            let model = match (
                text(dev, &["product_data", "product_name"]),
                text(dev, &["product_data", "model_id"]),
            ) {
                (Some(p), Some(m)) => Some(format!("{p} ({m})")),
                (p, m) => p.or(m),
            };
            if let Some(m) = model {
                d = d.model(&m);
            }
            if let Some(v) = text(dev, &["product_data", "software_version"]) {
                d = d.sw_version(&v);
            }
        }
        if let Some(room) = self.room_of(device) {
            d = d.room(&room);
        }
        d
    }

    /// The entity for a service, if it is one enbygg shows.
    pub fn entity(&self, id: &str) -> Option<EntityDesc> {
        let r = self.res.get(id)?;
        let rtype = r.get("type")?.as_str()?;
        let device = self.owner(id)?.to_string();
        // The bridge's own services (its "device") are not entities.
        if self.res.get(&device).is_some_and(|d| {
            d.get("services")
                .and_then(Json::as_array)
                .is_some_and(|svc| {
                    svc.iter()
                        .any(|x| x.get("rtype").and_then(Json::as_str) == Some("bridge"))
                })
        }) {
            return None;
        }
        let dev_name = self.device_name(&device);
        let desc = match rtype {
            "light" => {
                let name = text(r, &["metadata", "name"]).unwrap_or(dev_name);
                let ct = match (
                    num(r, &["color_temperature", "mirek_schema", "mirek_minimum"]),
                    num(r, &["color_temperature", "mirek_schema", "mirek_maximum"]),
                ) {
                    (Some(lo), Some(hi)) => Some((mirek_to_kelvin(hi), mirek_to_kelvin(lo))),
                    _ => None,
                };
                entity::light(id, &name, r.get("dimming").is_some(), ct)
            }
            "motion" => entity::binary_sensor(id, &format!("{dev_name} Motion"), Some("motion")),
            "contact" => entity::binary_sensor(id, &format!("{dev_name} Contact"), Some("door")),
            "temperature" => entity::sensor(id, &format!("{dev_name} Temperature"))
                .device_class("temperature")
                .unit("°C")
                .state_class(StateClass::Measurement)
                .precision(1),
            "light_level" => entity::sensor(id, &format!("{dev_name} Illuminance"))
                .device_class("illuminance")
                .unit("lx")
                .state_class(StateClass::Measurement)
                .precision(0),
            "device_power" => {
                // Mains-powered devices have a device_power without a battery.
                s(r, &["power_state", "battery_level"])?;
                entity::sensor(id, &format!("{dev_name} Battery"))
                    .device_class("battery")
                    .unit("%")
                    .state_class(StateClass::Measurement)
                    .diagnostic()
            }
            "button" => {
                let n = num(r, &["metadata", "control_id"]).unwrap_or(0.0);
                entity::sensor(id, &format!("{dev_name} Button {n}")).icon("mdi:gesture-tap-button")
            }
            _ => return None,
        };
        Some(desc.device(self.device_desc(&device)))
    }

    /// Every entity, by key (the service's resource id).
    pub fn entities(&self) -> BTreeMap<String, EntityDesc> {
        self.res
            .keys()
            .filter(|id| self.rtype(id).is_some_and(|t| ENTITY_TYPES.contains(&t)))
            .filter_map(|id| Some((id.clone(), self.entity(id)?)))
            .collect()
    }

    /// Whether the device a service belongs to is reachable over Zigbee.
    pub fn reachable(&self, id: &str) -> bool {
        let Some(device) = self.owner(id) else {
            return true;
        };
        let conn = self.res.values().find(|r| {
            r.get("type").and_then(Json::as_str) == Some("zigbee_connectivity")
                && s(r, &["owner", "rid"]).and_then(Json::as_str) == Some(device)
        });
        match conn.and_then(|c| text(c, &["status"])) {
            Some(st) => st == "connected",
            None => true,
        }
    }

    /// The services whose availability follows this resource (itself, or a device's services
    /// when its connectivity changes).
    pub fn affected(&self, id: &str) -> Vec<String> {
        match self.rtype(id) {
            Some("zigbee_connectivity") => {
                let Some(device) = self.owner(id) else {
                    return Vec::new();
                };
                self.res
                    .keys()
                    .filter(|k| self.owner(k) == Some(device))
                    .cloned()
                    .collect()
            }
            _ => vec![id.to_string()],
        }
    }

    pub fn state(&self, id: &str) -> Option<EntityState> {
        let r = self.res.get(id)?;
        Some(match r.get("type")?.as_str()? {
            "light" => {
                let on = s(r, &["on", "on"]).and_then(Json::as_bool);
                let brightness = num(r, &["dimming", "brightness"])
                    .map(|p| (p / 100.0 * 255.0).round().clamp(0.0, 255.0) as u8);
                let valid = s(r, &["color_temperature", "mirek_valid"])
                    .and_then(Json::as_bool)
                    .unwrap_or(true);
                let color_temp_kelvin = num(r, &["color_temperature", "mirek"])
                    .filter(|_| valid)
                    .map(mirek_to_kelvin);
                EntityState::Light {
                    on,
                    brightness,
                    color_temp_kelvin,
                }
            }
            "motion" => EntityState::On {
                on: s(r, &["motion", "motion_report", "motion"])
                    .or_else(|| s(r, &["motion", "motion"]))
                    .and_then(Json::as_bool),
            },
            "contact" => EntityState::On {
                on: text(r, &["contact_report", "state"]).map(|st| st == "no_contact"),
            },
            "temperature" => EntityState::Number {
                value: num(r, &["temperature", "temperature_report", "temperature"])
                    .or_else(|| num(r, &["temperature", "temperature"])),
            },
            "light_level" => EntityState::Number {
                value: num(r, &["light", "light_level_report", "light_level"])
                    .or_else(|| num(r, &["light", "light_level"]))
                    // Hue reports 10000 × log10(lux) + 1.
                    .map(|v| (10f64.powf((v - 1.0) / 10_000.0) * 10.0).round() / 10.0),
            },
            "device_power" => EntityState::Number {
                value: num(r, &["power_state", "battery_level"]),
            },
            "button" => EntityState::Text {
                value: text(r, &["button", "button_report", "event"])
                    .or_else(|| text(r, &["button", "last_event"])),
            },
            _ => return None,
        })
    }
}

/// The `PUT /clip/v2/resource/light/{id}` body for a command.
pub fn light_command(light: &Json, c: &Command) -> Json {
    let mut m = Map::new();
    let duration = |t: &Option<f32>| t.map(|t| json!({"duration": (t * 1000.0).round() as i64}));
    match c {
        Command::TurnOn {
            brightness,
            color_temp_kelvin,
            transition,
        } => {
            m.insert("on".into(), json!({"on": true}));
            if let Some(b) = brightness {
                let pct = (f64::from(*b) / 255.0 * 100.0 * 100.0).round() / 100.0;
                m.insert("dimming".into(), json!({"brightness": pct.max(0.0)}));
            }
            if let Some(k) = color_temp_kelvin
                && *k > 0
            {
                let lo = num(
                    light,
                    &["color_temperature", "mirek_schema", "mirek_minimum"],
                )
                .unwrap_or(153.0);
                let hi = num(
                    light,
                    &["color_temperature", "mirek_schema", "mirek_maximum"],
                )
                .unwrap_or(500.0);
                let mirek = (1_000_000.0 / f64::from(*k)).round().clamp(lo, hi) as i64;
                m.insert("color_temperature".into(), json!({"mirek": mirek}));
            }
            if let Some(d) = duration(transition) {
                m.insert("dynamics".into(), d);
            }
        }
        Command::TurnOff { transition } => {
            m.insert("on".into(), json!({"on": false}));
            if let Some(d) = duration(transition) {
                m.insert("dynamics".into(), d);
            }
        }
        // Hue lights have no selects; an empty body changes nothing.
        Command::SelectOption { .. } | Command::SendMessage { .. } => {}
    }
    Json::Object(m)
}
