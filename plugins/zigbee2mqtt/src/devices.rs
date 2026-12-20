//! Zigbee2MQTT's device list (`bridge/devices`) as enbygg entities.
//!
//! Zigbee2MQTT describes every device with typed "exposes": a light with a state, brightness
//! and colour temperature range; a numeric temperature in °C; a binary contact. That is all
//! enbygg needs, so no templates or per-device configuration are involved.

use std::collections::BTreeMap;

use enbygg_plugin::entity::{self, Command, DeviceDesc, EntityDesc, EntityState, Kind, StateClass};
use serde_json::{Map, Value as Json, json};

/// `access` bits: the value is published, can be set, can be read with `/get`.
const PUBLISHED: u64 = 1;
const SETTABLE: u64 = 2;
const GETTABLE: u64 = 4;

#[derive(Debug, Clone, PartialEq)]
pub struct Device {
    pub ieee: String,
    /// The friendly name: the device's topic is `<base>/<friendly name>`.
    pub topic: String,
    pub entities: Vec<Ent>,
    /// Whether a `/get` can read its state (mains-powered lights and plugs).
    pub gettable: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Ent {
    pub key: String,
    pub desc: EntityDesc,
    pub what: What,
}

/// How an entity's value sits in the device's state message.
#[derive(Debug, Clone, PartialEq)]
pub enum What {
    Light {
        state: OnOff,
        /// Property and its maximum (usually 254).
        brightness: Option<(String, f64)>,
        /// Property and range in mireds.
        color_temp: Option<(String, f64, f64)>,
    },
    Switch(OnOff),
    Binary(OnOff),
    Number(String),
    Text(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OnOff {
    pub prop: String,
    pub on: Json,
    pub off: Json,
}

impl OnOff {
    fn from(e: &Json) -> Option<Self> {
        Some(Self {
            prop: e.get("property")?.as_str()?.to_string(),
            on: e.get("value_on").cloned().unwrap_or(Json::Bool(true)),
            off: e.get("value_off").cloned().unwrap_or(Json::Bool(false)),
        })
    }

    fn read(&self, m: &Map<String, Json>) -> Option<Option<bool>> {
        let v = m.get(&self.prop)?;
        Some(if same(v, &self.on) {
            Some(true)
        } else if same(v, &self.off) {
            Some(false)
        } else {
            None
        })
    }
}

/// `"ON"` and `"on"` are the same; so are `true` and `"true"`.
fn same(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::String(x), Json::String(y)) => x.eq_ignore_ascii_case(y),
        (Json::Bool(x), Json::String(y)) | (Json::String(y), Json::Bool(x)) => {
            y.eq_ignore_ascii_case(if *x { "true" } else { "false" })
        }
        _ => a == b,
    }
}

/// What a device list held that enbygg can't show yet, for one log line per kind.
#[derive(Debug, Default)]
pub struct Skipped {
    /// Kind ("climate", "cover", …) → device names.
    pub kinds: BTreeMap<String, Vec<String>>,
    /// Devices Zigbee2MQTT hasn't finished interviewing or doesn't support.
    pub not_ready: Vec<String>,
}

/// Parse `bridge/devices`.
pub fn parse(list: &Json, skipped: &mut Skipped) -> Vec<Device> {
    let Some(items) = list.as_array() else {
        return Vec::new();
    };
    items.iter().filter_map(|d| device(d, skipped)).collect()
}

fn device(d: &Json, skipped: &mut Skipped) -> Option<Device> {
    let str_of = |k: &str| d.get(k).and_then(Json::as_str);
    if str_of("type") == Some("Coordinator") || d.get("disabled") == Some(&Json::Bool(true)) {
        return None;
    }
    let ieee = str_of("ieee_address")?.to_string();
    let topic = str_of("friendly_name").unwrap_or(&ieee).to_string();
    let Some(def) = d.get("definition").filter(|v| v.is_object()) else {
        skipped.not_ready.push(topic);
        return None;
    };
    // "Kök/Taklampa": the room, then the name, as Zigbee2MQTT users often name devices.
    let (room, name) = match topic.rsplit_once('/') {
        Some((room, name)) if !room.is_empty() && !name.is_empty() => {
            (Some(room.replace('/', " ")), name.to_string())
        }
        _ => (None, topic.clone()),
    };
    let mut dev = DeviceDesc::new(&ieee, &name);
    if let Some(v) = def.get("vendor").and_then(Json::as_str) {
        dev = dev.manufacturer(v);
    }
    let model = match (
        def.get("model").and_then(Json::as_str),
        def.get("description").and_then(Json::as_str),
    ) {
        (Some(m), Some(desc)) => Some(format!("{desc} ({m})")),
        (Some(m), None) => Some(m.to_string()),
        (None, Some(desc)) => Some(desc.to_string()),
        (None, None) => None,
    };
    if let Some(m) = &model {
        dev = dev.model(m);
    }
    if let Some(v) = str_of("software_build_id") {
        dev = dev.sw_version(v);
    }
    dev = dev.serial_number(&ieee);
    if let Some(r) = &room {
        dev = dev.room(r);
    }

    let mut out = Device {
        ieee: ieee.clone(),
        topic: topic.clone(),
        entities: Vec::new(),
        gettable: Vec::new(),
    };
    let exposes = def
        .get("exposes")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default();
    for e in &exposes {
        let ty = e.get("type").and_then(Json::as_str).unwrap_or_default();
        match ty {
            "light" | "switch" => composite(&mut out, ty, e, &name, &dev),
            "cover" | "lock" | "climate" | "fan" => skipped
                .kinds
                .entry(ty.to_string())
                .or_default()
                .push(topic.clone()),
            _ => generic(&mut out, e, &name, &dev),
        }
    }
    Some(out)
}

fn features(e: &Json) -> Vec<Json> {
    e.get("features")
        .and_then(Json::as_array)
        .cloned()
        .unwrap_or_default()
}

fn access(e: &Json) -> u64 {
    e.get("access").and_then(Json::as_u64).unwrap_or(PUBLISHED)
}

/// A light or switch: its features name the properties to read and set.
fn composite(out: &mut Device, ty: &str, e: &Json, name: &str, dev: &DeviceDesc) {
    let fs = features(e);
    let find = |n: &str| {
        fs.iter()
            .find(|f| f.get("name").and_then(Json::as_str) == Some(n))
    };
    let Some(state) = find("state").and_then(OnOff::from) else {
        return;
    };
    let endpoint = e.get("endpoint").and_then(Json::as_str);
    let label = match endpoint {
        Some(ep) => format!("{name} {ep}"),
        None => name.to_string(),
    };
    let key = format!(
        "{}/{ty}{}",
        out.ieee,
        endpoint.map(|e| format!("_{e}")).unwrap_or_default()
    );
    if find("state").is_some_and(|f| access(f) & GETTABLE != 0) {
        out.gettable.push(state.prop.clone());
    }
    let (desc, what) = if ty == "light" {
        let brightness = find("brightness").and_then(|f| {
            Some((
                f.get("property")?.as_str()?.to_string(),
                f.get("value_max").and_then(Json::as_f64).unwrap_or(254.0),
            ))
        });
        let color_temp = find("color_temp").and_then(|f| {
            Some((
                f.get("property")?.as_str()?.to_string(),
                f.get("value_min").and_then(Json::as_f64).unwrap_or(153.0),
                f.get("value_max").and_then(Json::as_f64).unwrap_or(500.0),
            ))
        });
        let kelvin = color_temp
            .as_ref()
            .map(|(_, lo, hi)| (mired_to_kelvin(*hi), mired_to_kelvin(*lo)));
        (
            entity::light(&key, &label, brightness.is_some(), kelvin),
            What::Light {
                state,
                brightness,
                color_temp,
            },
        )
    } else {
        (entity::switch(&key, &label), What::Switch(state))
    };
    out.entities.push(Ent {
        key,
        desc: desc.device(dev.clone()),
        what,
    });
}

/// A plain value: a sensor reading, a contact, a remote's button presses.
fn generic(out: &mut Device, e: &Json, name: &str, dev: &DeviceDesc) {
    let a = access(e);
    let category = e.get("category").and_then(Json::as_str);
    // Settings (writable values, `config`) are not sensors.
    if a & PUBLISHED == 0 || a & SETTABLE != 0 || category == Some("config") {
        return;
    }
    let Some(prop) = e.get("property").and_then(Json::as_str).map(str::to_string) else {
        return;
    };
    let n = e
        .get("name")
        .and_then(Json::as_str)
        .unwrap_or(&prop)
        .to_string();
    let label = e
        .get("label")
        .and_then(Json::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| humanize(&n));
    let key = format!("{}/{prop}", out.ieee);
    let full = format!("{name} {label}");
    let diagnostic = category == Some("diagnostic") || n == "linkquality";
    let ty = e.get("type").and_then(Json::as_str).unwrap_or_default();
    let (mut desc, what) = match ty {
        "numeric" => {
            let unit = e.get("unit").and_then(Json::as_str);
            let mut d = entity::sensor(&key, &full).state_class(if n == "energy" {
                StateClass::TotalIncreasing
            } else {
                StateClass::Measurement
            });
            if let Some(c) = sensor_class(&n) {
                d = d.device_class(c);
            }
            if let Some(u) = unit.map(fix_unit) {
                d = d.unit(u);
            }
            (d, What::Number(prop))
        }
        "binary" => {
            let Some(v) = OnOff::from(e) else { return };
            // Zigbee2MQTT's own `value_on` says which value is "on": for a contact sensor
            // that is `false`, open. A contact on a window is a window.
            let class = if n == "contact" && looks_like_window(name) {
                Some("window")
            } else {
                binary_class(&n)
            };
            (entity::binary_sensor(&key, &full, class), What::Binary(v))
        }
        "enum" | "text" => {
            let mut d = entity::sensor(&key, &full);
            if n == "action" {
                d = d.icon("mdi:gesture-tap-button");
            }
            (d, What::Text(prop))
        }
        _ => return,
    };
    if diagnostic {
        desc = desc.diagnostic();
    }
    out.entities.push(Ent {
        key,
        desc: desc.device(dev.clone()),
        what,
    });
}

fn humanize(name: &str) -> String {
    let s = name.replace('_', " ");
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => s,
    }
}

fn looks_like_window(name: &str) -> bool {
    let n = name.to_lowercase();
    n.contains("window") || n.contains("fönster") || n.contains("fonster")
}

fn sensor_class(name: &str) -> Option<&'static str> {
    Some(match name {
        "temperature" | "device_temperature" | "local_temperature" => "temperature",
        "humidity" => "humidity",
        "pressure" => "pressure",
        "illuminance" | "illuminance_lux" => "illuminance",
        "power" => "power",
        "energy" => "energy",
        "voltage" => "voltage",
        "current" => "current",
        "battery" => "battery",
        "co2" => "carbon_dioxide",
        "pm25" => "pm25",
        "pm10" => "pm10",
        "soil_moisture" => "moisture",
        _ => return None,
    })
}

fn binary_class(name: &str) -> Option<&'static str> {
    Some(match name {
        "occupancy" => "occupancy",
        "presence" => "presence",
        "contact" => "door",
        "water_leak" => "moisture",
        "smoke" => "smoke",
        "gas" => "gas",
        "carbon_monoxide" => "carbon_monoxide",
        "tamper" => "tamper",
        "battery_low" => "battery",
        "vibration" => "vibration",
        _ => return None,
    })
}

/// Zigbee2MQTT writes some units its own way.
fn fix_unit(u: &str) -> &str {
    match u {
        "lqi" => "",
        "µg/m³" | "ug/m3" => "µg/m³",
        other => other,
    }
}

pub fn mired_to_kelvin(m: f64) -> u32 {
    if m <= 0.0 {
        return 0;
    }
    (1_000_000.0 / m).round() as u32
}

impl Ent {
    /// The entity's state from the device's state message, given the previous one.
    pub fn read(&self, m: &Map<String, Json>, last: Option<&EntityState>) -> Option<EntityState> {
        match &self.what {
            What::Light {
                state,
                brightness,
                color_temp,
            } => {
                let (mut on, mut b, mut k) = match last {
                    Some(EntityState::Light {
                        on,
                        brightness,
                        color_temp_kelvin,
                    }) => (*on, *brightness, *color_temp_kelvin),
                    _ => (None, None, None),
                };
                let mut seen = false;
                if let Some(v) = state.read(m) {
                    on = v;
                    seen = true;
                }
                if let Some((p, max)) = brightness
                    && let Some(v) = m.get(p).and_then(Json::as_f64)
                {
                    b = Some((v / max * 255.0).round().clamp(0.0, 255.0) as u8);
                    seen = true;
                }
                if let Some((p, ..)) = color_temp
                    && let Some(v) = m.get(p).and_then(Json::as_f64)
                {
                    k = Some(mired_to_kelvin(v));
                    seen = true;
                }
                seen.then_some(EntityState::Light {
                    on,
                    brightness: b,
                    color_temp_kelvin: k,
                })
            }
            What::Switch(v) => v.read(m).map(|on| EntityState::On { on }),
            What::Binary(v) => v.read(m).map(|on| EntityState::On { on }),
            What::Number(p) => {
                let v = m.get(p)?;
                Some(EntityState::Number {
                    value: match v {
                        Json::Number(n) => n.as_f64(),
                        Json::String(s) => s.trim().parse().ok(),
                        _ => None,
                    },
                })
            }
            What::Text(p) => {
                let v = m.get(p)?;
                let text = match v {
                    // A remote's `action` is cleared to "" after a press; keep the press.
                    Json::String(s) if s.is_empty() => return None,
                    Json::String(s) => s.clone(),
                    Json::Null => return None,
                    other => other.to_string(),
                };
                Some(EntityState::Text { value: Some(text) })
            }
        }
    }

    /// The `/set` payload for a command.
    pub fn command(&self, c: &Command) -> Result<Json, String> {
        let (state, brightness, color_temp) = match &self.what {
            What::Light {
                state,
                brightness,
                color_temp,
            } => (state, brightness.as_ref(), color_temp.as_ref()),
            What::Switch(state) => (state, None, None),
            _ => return Err("this entity can't be commanded".into()),
        };
        let mut m = Map::new();
        match c {
            Command::TurnOn {
                brightness: b,
                color_temp_kelvin: k,
                transition,
            } => {
                m.insert(state.prop.clone(), state.on.clone());
                if let (Some(b), Some((p, max))) = (b, brightness) {
                    m.insert(
                        p.clone(),
                        json!((f64::from(*b) / 255.0 * max).round() as i64),
                    );
                }
                if let (Some(k), Some((p, lo, hi))) = (k, color_temp)
                    && *k > 0
                {
                    let mired = (1_000_000.0 / f64::from(*k)).round().clamp(*lo, *hi);
                    m.insert(p.clone(), json!(mired as i64));
                }
                if let Some(t) = transition {
                    m.insert("transition".into(), json!(t));
                }
            }
            Command::TurnOff { transition } => {
                m.insert(state.prop.clone(), state.off.clone());
                if let Some(t) = transition {
                    m.insert("transition".into(), json!(t));
                }
            }
            Command::SelectOption { .. } | Command::SendMessage { .. } => {
                return Err("this entity can't be commanded".into());
            }
        }
        Ok(Json::Object(m))
    }

    pub fn unknown(&self) -> EntityState {
        match &self.desc.kind {
            Kind::Light { .. } => EntityState::Light {
                on: None,
                brightness: None,
                color_temp_kelvin: None,
            },
            Kind::Switch | Kind::BinarySensor { .. } => EntityState::On { on: None },
            Kind::Sensor { .. } => match self.what {
                What::Text(_) => EntityState::Text { value: None },
                _ => EntityState::Number { value: None },
            },
            Kind::Select { .. } | Kind::Notify => EntityState::Text { value: None },
        }
    }
}
