//! Home Assistant MQTT discovery messages, read as data.
//!
//! A device announces each value on `<prefix>/<component>/[<node>/]<object>/config` with a JSON
//! description: where the value arrives, its unit and class, and the device it belongs to.
//! Short key names (`stat_t`, `dev`, `uniq_id`, …) and the `~` topic base are expanded first.

use enbygg_plugin::entity::{self, DeviceDesc, EntityDesc, StateClass};
use serde_json::{Map, Value as Json};

use crate::value::ValuePath;

/// One announced value.
#[derive(Debug, Clone, PartialEq)]
pub struct Ent {
    pub key: String,
    pub desc: EntityDesc,
    pub state_topic: String,
    pub value: ValuePath,
    pub binary: Option<(String, String)>,
    /// A unit or state class says it is a number: text is then `unknown`.
    pub numeric: bool,
    pub availability: Vec<Availability>,
    pub mode: Mode,
    pub expire_after_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Availability {
    pub topic: String,
    pub online: String,
    pub offline: String,
    pub value: ValuePath,
}

/// HA's `availability_mode`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Latest,
    Any,
    All,
}

/// Why an announcement wasn't turned into an entity.
#[derive(Debug, Clone, PartialEq)]
pub enum Skip {
    /// A component enbygg doesn't read yet (`climate`, `switch`, …).
    Component(String),
    /// Not usable: no state topic, a template enbygg doesn't run, …
    Problem(String),
}

const ABBREVIATIONS: &[(&str, &str)] = &[
    ("avty", "availability"),
    ("avty_mode", "availability_mode"),
    ("avty_t", "availability_topic"),
    ("avty_tpl", "availability_template"),
    ("dev", "device"),
    ("dev_cla", "device_class"),
    ("ent_cat", "entity_category"),
    ("exp_aft", "expire_after"),
    ("ic", "icon"),
    ("obj_id", "object_id"),
    ("pl_avail", "payload_available"),
    ("pl_not_avail", "payload_not_available"),
    ("pl_off", "payload_off"),
    ("pl_on", "payload_on"),
    ("stat_cla", "state_class"),
    ("stat_t", "state_topic"),
    ("sug_dsp_prc", "suggested_display_precision"),
    ("t", "topic"),
    ("uniq_id", "unique_id"),
    ("unit_of_meas", "unit_of_measurement"),
    ("val_tpl", "value_template"),
];

const DEVICE_ABBREVIATIONS: &[(&str, &str)] = &[
    ("ids", "identifiers"),
    ("mf", "manufacturer"),
    ("mdl", "model"),
    ("sa", "suggested_area"),
    ("sn", "serial_number"),
    ("sw", "sw_version"),
];

fn expand(m: &Map<String, Json>, table: &[(&str, &str)]) -> Map<String, Json> {
    m.iter()
        .map(|(k, v)| {
            let k = table
                .iter()
                .find(|(short, _)| short == k)
                .map_or(k.as_str(), |(_, long)| long);
            (k.to_string(), v.clone())
        })
        .collect()
}

/// `~/state` with `"~": "tasmota/plug"` is `tasmota/plug/state`.
fn topic(m: &Map<String, Json>, key: &str) -> Option<String> {
    let t = m.get(key)?.as_str()?;
    let base = m.get("~").and_then(Json::as_str).unwrap_or_default();
    Some(if let Some(rest) = t.strip_prefix('~') {
        format!("{base}{rest}")
    } else if let Some(rest) = t.strip_suffix('~') {
        format!("{rest}{base}")
    } else {
        t.to_string()
    })
}

fn s<'a>(m: &'a Map<String, Json>, key: &str) -> Option<&'a str> {
    m.get(key).and_then(Json::as_str).filter(|v| !v.is_empty())
}

/// `value` for a payload key, which may be a string or a number (`"pl_on": 1`).
fn payload(m: &Map<String, Json>, key: &str, default: &str) -> String {
    match m.get(key) {
        Some(Json::String(v)) => v.clone(),
        Some(Json::Null) | None => default.to_string(),
        Some(other) => other.to_string(),
    }
}

/// Parse one announcement. `component` and `path` come from its topic
/// (`sensor`, `thermiq_usb_thermia/outdoor_temp`).
pub fn parse(component: &str, path: &str, config: &Json) -> Result<Ent, Skip> {
    if !matches!(component, "sensor" | "binary_sensor") {
        return Err(Skip::Component(component.to_string()));
    }
    let Some(raw) = config.as_object() else {
        return Err(Skip::Problem(
            "the announcement is not a JSON object".into(),
        ));
    };
    let m = expand(raw, ABBREVIATIONS);
    let state_topic =
        topic(&m, "state_topic").ok_or_else(|| Skip::Problem("it has no state topic".into()))?;
    let value = ValuePath::parse(s(&m, "value_template")).map_err(Skip::Problem)?;

    let device = m
        .get("device")
        .and_then(Json::as_object)
        .map(|d| expand(d, DEVICE_ABBREVIATIONS));
    let dev_name = device
        .as_ref()
        .and_then(|d| s(d, "name"))
        .map(str::to_string);
    let own = s(&m, "name");
    let name = match (own, &dev_name) {
        (Some(n), Some(d)) if !n.to_lowercase().starts_with(&d.to_lowercase()) => {
            format!("{d} {n}")
        }
        (Some(n), _) => n.to_string(),
        (None, Some(d)) => d.clone(),
        (None, None) => path.rsplit('/').next().unwrap_or(path).replace('_', " "),
    };
    let key = s(&m, "unique_id")
        .map(str::to_string)
        .unwrap_or_else(|| format!("{component}/{path}"));

    let device_class = s(&m, "device_class");
    let mut desc = if component == "binary_sensor" {
        entity::binary_sensor(&key, &name, device_class)
    } else {
        let mut d = entity::sensor(&key, &name);
        if let Some(c) = device_class {
            d = d.device_class(c);
        }
        if let Some(u) = s(&m, "unit_of_measurement") {
            d = d.unit(u);
        }
        let class = match s(&m, "state_class") {
            Some("measurement") => Some(StateClass::Measurement),
            Some("total") => Some(StateClass::Total),
            Some("total_increasing") => Some(StateClass::TotalIncreasing),
            _ => None,
        };
        if let Some(c) = class {
            d = d.state_class(c);
        }
        if let Some(p) = m.get("suggested_display_precision").and_then(Json::as_u64) {
            d = d.precision(p.min(10) as u8);
        }
        d
    };
    if let Some(i) = s(&m, "icon") {
        desc = desc.icon(i);
    }
    if s(&m, "entity_category") == Some("diagnostic") {
        desc = desc.diagnostic();
    }
    if let Some(d) = &device {
        let id = match d.get("identifiers") {
            Some(Json::Array(a)) => a.first().and_then(Json::as_str).map(str::to_string),
            Some(Json::String(v)) => Some(v.clone()),
            _ => None,
        };
        if let Some(id) = id {
            let mut dd = DeviceDesc::new(&id, dev_name.as_deref().unwrap_or(&id));
            if let Some(v) = s(d, "manufacturer") {
                dd = dd.manufacturer(v);
            }
            if let Some(v) = s(d, "model") {
                dd = dd.model(v);
            }
            if let Some(v) = s(d, "sw_version") {
                dd = dd.sw_version(v);
            }
            if let Some(v) = s(d, "serial_number") {
                dd = dd.serial_number(v);
            }
            if let Some(v) = s(d, "suggested_area") {
                dd = dd.room(v);
            }
            desc = desc.device(dd);
        }
    }

    let mut availability = Vec::new();
    if let Some(t) = topic(&m, "availability_topic") {
        availability.push(Availability {
            topic: t,
            online: payload(&m, "payload_available", "online"),
            offline: payload(&m, "payload_not_available", "offline"),
            value: ValuePath::parse(s(&m, "availability_template")).map_err(Skip::Problem)?,
        });
    }
    if let Some(list) = m.get("availability").and_then(Json::as_array) {
        for a in list.iter().filter_map(Json::as_object) {
            let mut a = expand(a, ABBREVIATIONS);
            if let Some(base) = m.get("~") {
                a.insert("~".into(), base.clone());
            }
            let Some(t) = topic(&a, "topic") else {
                continue;
            };
            availability.push(Availability {
                topic: t,
                online: payload(&a, "payload_available", "online"),
                offline: payload(&a, "payload_not_available", "offline"),
                value: ValuePath::parse(s(&a, "value_template")).map_err(Skip::Problem)?,
            });
        }
    }
    let mode = match s(&m, "availability_mode") {
        Some("any") => Mode::Any,
        Some("all") => Mode::All,
        _ => Mode::Latest,
    };
    let numeric = component == "sensor"
        && (m.contains_key("unit_of_measurement") || m.contains_key("state_class"));
    let binary = (component == "binary_sensor").then(|| {
        (
            payload(&m, "payload_on", "ON"),
            payload(&m, "payload_off", "OFF"),
        )
    });
    let expire_after_ms = m
        .get("expire_after")
        .and_then(Json::as_f64)
        .filter(|s| *s > 0.0)
        .map(|s| (s * 1000.0) as i64);

    Ok(Ent {
        key,
        desc,
        state_topic,
        value,
        binary,
        numeric,
        availability,
        mode,
        expire_after_ms,
    })
}
