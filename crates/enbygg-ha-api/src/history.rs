//! HA's history, recorder and energy commands, answered from `enbygg-history`, and enbygg's own
//! graph and export endpoints.
//!
//! - `history/history_during_period`, `history/stream` and `/api/history/period`: readings in
//!   HA's compressed (`{"s", "a", "lu"}`) or full form.
//! - `recorder/statistics_during_period`, `recorder/list_statistic_ids`,
//!   `recorder/get_statistics_metadata`: 5-minute, hourly and longer statistics, with HA's
//!   `change` for meters. This is what the Energy dashboard and statistics graphs read.
//! - `energy/*`: the Energy dashboard's settings, kept in `.storage/energy`.
//! - `/api/enbygg/history/*`: graph lines thinned to the screen, entity list, storage use, CSV.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use enbygg_core::Timestamp;
use enbygg_core::storage::Store;
use enbygg_history::query::StatRow;
use enbygg_history::{EntityHistory, History, Ms, Period, Val};
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::http::Authed;

/// HA's `NEED_ATTRIBUTE_DOMAINS`: their rows always carry attributes.
const NEED_ATTRIBUTES: [&str; 5] = [
    "climate",
    "humidifier",
    "input_datetime",
    "thermostat",
    "water_heater",
];
/// HA's `SIGNIFICANT_DOMAINS`: attribute-only changes count as changes.
pub const SIGNIFICANT: [&str; 5] = [
    "climate",
    "device_tracker",
    "humidifier",
    "thermostat",
    "water_heater",
];

pub type Reply = Result<Value, (&'static str, String)>;

fn domain(entity_id: &str) -> &str {
    entity_id.split_once('.').map_or(entity_id, |(d, _)| d)
}

fn secs(ms: Ms) -> f64 {
    ms as f64 / 1000.0
}

/// HA's `parse_datetime`: ISO 8601 with an offset (or `Z`), a bare date as UTC midnight, or
/// milliseconds since the epoch.
pub fn parse_time(s: &str) -> Option<Ms> {
    let s = s.trim();
    if let Ok(ms) = s.parse::<i64>() {
        return Some(ms);
    }
    if let Some(t) = Timestamp::parse_iso(s) {
        return Some(t.as_millis());
    }
    if let Ok(t) = s.parse::<jiff::Timestamp>() {
        return Some(t.as_millisecond());
    }
    let d = s.parse::<jiff::civil::Date>().ok()?;
    Some(
        d.to_zoned(jiff::tz::TimeZone::UTC)
            .ok()?
            .timestamp()
            .as_millisecond(),
    )
}

fn now() -> Ms {
    Timestamp::now().as_millis()
}

fn bool_field(msg: &Map<String, Value>, k: &str, default: bool) -> bool {
    msg.get(k).and_then(Value::as_bool).unwrap_or(default)
}

fn str_list(msg: &Map<String, Value>, k: &str) -> Vec<String> {
    msg.get(k)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// A history request's arguments.
#[derive(Debug, Clone)]
pub struct HistoryArgs {
    pub entity_ids: Vec<String>,
    pub start: Ms,
    pub end: Option<Ms>,
    pub include_start: bool,
    pub significant_only: bool,
    pub minimal: bool,
    pub no_attributes: bool,
}

impl HistoryArgs {
    pub fn parse(msg: &Map<String, Value>) -> Result<Self, (&'static str, String)> {
        let start = msg
            .get("start_time")
            .and_then(Value::as_str)
            .and_then(parse_time)
            .ok_or(("invalid_start_time", "Invalid start_time".to_string()))?;
        let end = match msg
            .get("end_time")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(e) => {
                Some(parse_time(e).ok_or(("invalid_end_time", "Invalid end_time".to_string()))?)
            }
            None => None,
        };
        Ok(Self {
            entity_ids: str_list(msg, "entity_ids"),
            start,
            end,
            include_start: bool_field(msg, "include_start_time_state", true),
            significant_only: bool_field(msg, "significant_changes_only", true),
            minimal: bool_field(msg, "minimal_response", false),
            no_attributes: bool_field(msg, "no_attributes", false),
        })
    }
}

fn parse_attrs(json: &str) -> Value {
    serde_json::from_str(json).unwrap_or_else(|_| json!({}))
}

/// The attributes in force at `ts`, given changes in time order.
fn attrs_at(attrs: &[enbygg_history::Attrs], ts: Ms) -> Option<&str> {
    attrs.iter().rev().find(|a| a.ts <= ts).map(|a| &*a.json)
}

/// Rows of one entity in HA's compressed form.
fn compressed(h: &EntityHistory, a: &HistoryArgs, current: Option<&Value>) -> Vec<Value> {
    let need = NEED_ATTRIBUTES.contains(&domain(&h.entity_id));
    let minimal = a.minimal && !need;
    // Readings, plus attribute-only changes when every change is wanted.
    let mut rows: Vec<(Ms, &Val)> = h.samples.iter().map(|s| (s.ts, &s.val)).collect();
    if !a.significant_only && !minimal && !h.samples.is_empty() {
        for at in &h.attrs {
            if rows.iter().any(|(t, _)| *t == at.ts) {
                continue;
            }
            if let Some(v) = h
                .samples
                .iter()
                .rev()
                .find(|s| s.ts <= at.ts)
                .map(|s| &s.val)
            {
                rows.push((at.ts, v));
            }
        }
        rows.sort_by_key(|(t, _)| *t);
    }
    let attrs_of = |ts: Ms| -> Value {
        match attrs_at(&h.attrs, ts) {
            Some(j) => parse_attrs(j),
            None => current.cloned().unwrap_or_else(|| json!({})),
        }
    };
    let mut out = Vec::with_capacity(rows.len());
    for (i, (ts, v)) in rows.iter().enumerate() {
        let mut m = Map::new();
        m.insert("s".into(), v.to_state().into());
        let with_attrs = if minimal {
            i == 0 && !a.no_attributes
        } else {
            true
        };
        if with_attrs {
            m.insert(
                "a".into(),
                if a.no_attributes && !need {
                    json!({})
                } else {
                    attrs_of(*ts)
                },
            );
        }
        m.insert("lu".into(), secs(*ts).into());
        out.push(Value::Object(m));
    }
    out
}

/// `{entity_id: [rows]}`, entities in the order asked, those without rows left out.
pub fn history_json(app: &AppState, h: &History, a: &HistoryArgs) -> Value {
    let end = a.end.unwrap_or_else(|| now() + 1);
    let want_attrs = !a.no_attributes
        || a.entity_ids
            .iter()
            .any(|e| NEED_ATTRIBUTES.contains(&domain(e)));
    let found = h.history(&a.entity_ids, a.start, end, a.include_start, want_attrs);
    let mut out = Map::new();
    for e in &found {
        if e.samples.is_empty() {
            continue;
        }
        let current = app
            .hass
            .states()
            .get(&e.entity_id)
            .map(|s| Value::Object((*s.attributes).clone()));
        out.insert(
            e.entity_id.clone(),
            Value::Array(compressed(e, a, current.as_ref())),
        );
    }
    Value::Object(out)
}

/// The newest `lu` in a history answer, for the stream's `end_time`.
pub fn last_lu(v: &Value) -> Option<f64> {
    v.as_object()?
        .values()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|r| r.get("lu").and_then(Value::as_f64))
        .reduce(f64::max)
}

/// One live state for a `history/stream` subscriber.
pub fn live_row(s: &enbygg_core::State, no_attributes: bool) -> Value {
    let mut m = Map::new();
    m.insert("s".into(), s.state.clone().into());
    if !no_attributes || NEED_ATTRIBUTES.contains(&s.domain()) {
        m.insert("a".into(), Value::Object((*s.attributes).clone()));
    }
    m.insert("lu".into(), s.last_updated.as_secs_f64().into());
    if s.last_changed != s.last_updated {
        m.insert("lc".into(), s.last_changed.as_secs_f64().into());
    }
    Value::Object(m)
}

// Statistics.

/// HA's `unit_class` for a unit.
fn unit_class(unit: Option<&str>) -> Value {
    let unit = unit.unwrap_or_default();
    if let Some((kind, _)) = convertible(unit) {
        return kind.into();
    }
    let class = match unit {
        "°C" | "°F" | "K" => "temperature",
        "Pa" | "hPa" | "kPa" | "bar" | "mbar" | "psi" | "mmHg" | "inHg" => "pressure",
        "V" | "mV" => "voltage",
        "A" | "mA" => "current",
        "m" | "cm" | "mm" | "km" | "in" | "ft" | "mi" => "distance",
        "m/s" | "km/h" | "mph" | "kn" => "speed",
        _ => return Value::Null,
    };
    class.into()
}

/// Units enbygg converts between: (unit, kind, size in the kind's base unit: Wh, W, L).
/// One table for the Energy dashboard's unit pickers, `unit_class` and the conversion itself.
const CONVERTIBLE: &[(&str, &str, f64)] = &[
    ("mWh", "energy", 1e-3),
    ("Wh", "energy", 1.0),
    ("kWh", "energy", 1e3),
    ("MWh", "energy", 1e6),
    ("GWh", "energy", 1e9),
    ("TWh", "energy", 1e12),
    ("J", "energy", 1.0 / 3600.0),
    ("kJ", "energy", 1e3 / 3600.0),
    ("MJ", "energy", 1e6 / 3600.0),
    ("GJ", "energy", 1e9 / 3600.0),
    ("cal", "energy", 4.184 / 3600.0),
    ("kcal", "energy", 4.184e3 / 3600.0),
    ("Mcal", "energy", 4.184e6 / 3600.0),
    ("Gcal", "energy", 4.184e9 / 3600.0),
    ("mW", "power", 1e-3),
    ("W", "power", 1.0),
    ("kW", "power", 1e3),
    ("MW", "power", 1e6),
    ("GW", "power", 1e9),
    ("TW", "power", 1e12),
    ("BTU/h", "power", 0.293_071_070_172_222),
    ("mL", "volume", 1e-3),
    ("L", "volume", 1.0),
    ("m³", "volume", 1e3),
    ("ft³", "volume", 28.316_846_592),
    ("gal", "volume", 3.785_411_784),
    ("CCF", "volume", 2_831.684_659_2),
];

fn convertible(unit: &str) -> Option<(&'static str, f64)> {
    CONVERTIBLE
        .iter()
        .find(|(u, _, _)| *u == unit)
        .map(|(_, k, f)| (*k, *f))
}

/// Factor to turn a value in `from` into `to`.
fn factor(from: &str, to: &str) -> Option<f64> {
    let (a, fa) = convertible(from)?;
    let (b, fb) = convertible(to)?;
    (a == b).then_some(fa / fb)
}

/// `sensor/device_class_convertible_units`: the units a device class can be shown in. The
/// Energy settings ask this before showing their sensor pickers.
fn device_class_units(msg: &Map<String, Value>) -> Value {
    let kind = match msg
        .get("device_class")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "energy" | "energy_storage" => "energy",
        "power" => "power",
        "gas" | "water" | "volume" | "volume_storage" => "volume",
        _ => "",
    };
    let mut units: Vec<&str> = CONVERTIBLE
        .iter()
        .filter(|(_, k, _)| *k == kind)
        .map(|(u, _, _)| *u)
        .collect();
    units.sort_by_key(|u| u.to_lowercase());
    json!({ "units": units })
}

fn meta_item(m: &enbygg_history::Meta) -> Value {
    let meter = m.class().is_meter();
    json!({
        "statistic_id": m.entity_id,
        "display_unit_of_measurement": m.unit,
        "statistics_unit_of_measurement": m.unit,
        "has_mean": !meter,
        "mean_type": if meter { 0 } else { 1 },
        "has_sum": meter,
        "name": null,
        "source": "recorder",
        "unit_class": unit_class(m.unit.as_deref()),
    })
}

pub fn list_statistic_ids(h: &History, msg: &Map<String, Value>) -> Value {
    let want = msg.get("statistic_type").and_then(Value::as_str);
    Value::Array(
        h.entities()
            .iter()
            .filter(|m| m.numeric)
            .filter(|m| match want {
                Some("sum") => m.class().is_meter(),
                Some("mean") => !m.class().is_meter(),
                _ => true,
            })
            .map(meta_item)
            .collect(),
    )
}

pub fn statistics_metadata(h: &History, msg: &Map<String, Value>) -> Value {
    let ids: Option<HashSet<String>> = msg
        .contains_key("statistic_ids")
        .then(|| str_list(msg, "statistic_ids").into_iter().collect());
    Value::Array(
        h.entities()
            .iter()
            .filter(|m| m.numeric && ids.as_ref().is_none_or(|i| i.contains(&m.entity_id)))
            .map(meta_item)
            .collect(),
    )
}

const ALL_TYPES: [&str; 7] = ["change", "last_reset", "max", "mean", "min", "state", "sum"];

pub fn statistics_during_period(app: &AppState, h: &History, msg: &Map<String, Value>) -> Reply {
    let start = msg
        .get("start_time")
        .and_then(Value::as_str)
        .and_then(parse_time)
        .ok_or(("invalid_start_time", "Invalid start_time".to_string()))?;
    let end = match msg
        .get("end_time")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(e) => parse_time(e).ok_or(("invalid_end_time", "Invalid end_time".to_string()))?,
        None => now() + 1,
    };
    let period = msg
        .get("period")
        .and_then(Value::as_str)
        .and_then(Period::parse)
        .ok_or((
            "invalid_format",
            "not a valid value for dictionary value @ data['period']".to_string(),
        ))?;
    let ids = str_list(msg, "statistic_ids");
    let types: Vec<String> = match msg.get("types").and_then(Value::as_array) {
        Some(t) => t
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        None => ALL_TYPES.iter().map(|s| s.to_string()).collect(),
    };
    let units = msg.get("units").and_then(Value::as_object);
    let tz = app.hass.config().time_zone;
    let mut out = Map::new();
    for (entity, rows) in h.statistics(&ids, start, end, period, &tz) {
        let meta = h.meta(&entity);
        let unit = meta
            .as_ref()
            .and_then(|m| m.unit.clone())
            .unwrap_or_default();
        // The unit the caller wants for this kind of unit, when it differs.
        let f = units
            .and_then(|u| {
                let class = unit_class(Some(&unit));
                u.get(class.as_str()?)?.as_str().map(str::to_string)
            })
            .and_then(|to| factor(&unit, &to))
            .unwrap_or(1.0);
        let mut prev_sum = if types.iter().any(|t| t == "change") {
            h.stat_before(&entity, period, start).and_then(|s| s.sum)
        } else {
            None
        };
        let list: Vec<Value> = rows
            .iter()
            .map(|r| stat_json(r, &types, f, &mut prev_sum))
            .collect();
        out.insert(entity, Value::Array(list));
    }
    Ok(Value::Object(out))
}

fn stat_json(r: &StatRow, types: &[String], f: f64, prev_sum: &mut Option<f64>) -> Value {
    let s = r.stat;
    let mut m = Map::new();
    m.insert("start".into(), r.start.into());
    m.insert("end".into(), r.end.into());
    let num = |v: Option<f64>| {
        v.map_or(Value::Null, |v| {
            json!(enbygg_history::model::tidy(v * f, 6))
        })
    };
    for t in types {
        let v = match t.as_str() {
            "mean" => num(s.mean),
            "min" => num(s.min),
            "max" => num(s.max),
            "state" => num(s.state),
            "sum" => num(s.sum),
            "last_reset" => Value::Null,
            "change" => match s.sum {
                Some(sum) => {
                    let c = sum - prev_sum.unwrap_or(0.0);
                    num(Some(c))
                }
                None => Value::Null,
            },
            _ => continue,
        };
        m.insert(t.clone(), v);
    }
    if s.sum.is_some() {
        *prev_sum = s.sum;
    }
    Value::Object(m)
}

// Energy settings.

pub struct Energy {
    store: Store,
    prefs: Mutex<Option<Value>>,
}

const ENERGY_KEYS: [&str; 3] = [
    "energy_sources",
    "device_consumption",
    "device_consumption_water",
];

impl Energy {
    pub fn load(store: Store) -> Self {
        let prefs = store.load("energy");
        Self {
            store,
            prefs: Mutex::new(prefs),
        }
    }

    pub fn get(&self) -> Option<Value> {
        self.prefs.lock().clone()
    }

    pub fn save(&self, msg: &Map<String, Value>) -> std::io::Result<Value> {
        let mut prefs = self.prefs.lock();
        let mut p = prefs.clone().unwrap_or_else(|| {
            json!({"energy_sources": [], "device_consumption": [], "device_consumption_water": []})
        });
        for k in ENERGY_KEYS {
            if let Some(v) = msg.get(k) {
                p[k] = v.clone();
            }
        }
        self.store.save_versioned("energy", 1, 1, &p)?;
        *prefs = Some(p.clone());
        Ok(p)
    }

    /// `energy/validate`: no problems found, one empty list per source and device.
    pub fn validate(&self) -> Value {
        let p = self.get().unwrap_or(Value::Null);
        let empty = |k: &str| {
            let n = p.get(k).and_then(Value::as_array).map_or(0, Vec::len);
            Value::Array(vec![json!([]); n])
        };
        json!({
            "energy_sources": empty("energy_sources"),
            "device_consumption": empty("device_consumption"),
            "device_consumption_water": empty("device_consumption_water"),
        })
    }
}

/// How a WebSocket command is answered.
pub enum Answer {
    Now(Reply),
    /// Read files off the runtime; the closure's reply is sent when done.
    Blocking(Box<dyn FnOnce() -> Reply + Send>),
}

pub fn command(app: &AppState, kind: &str, msg: &Map<String, Value>) -> Option<Answer> {
    let h = app.history.clone();
    let not_recording = || Answer::Now(Ok(json!({})));
    Some(match kind {
        "recorder/info" => Answer::Now(Ok(json!({
            "backlog": 0, "max_backlog": 65000, "migration_in_progress": false,
            "migration_is_live": false, "recording": h.is_some(), "thread_running": h.is_some(),
            "db_in_default_location": true,
        }))),
        "recorder/list_statistic_ids" => match h {
            Some(h) => Answer::Now(Ok(list_statistic_ids(&h, msg))),
            None => Answer::Now(Ok(json!([]))),
        },
        "recorder/get_statistics_metadata" => match h {
            Some(h) => Answer::Now(Ok(statistics_metadata(&h, msg))),
            None => Answer::Now(Ok(json!([]))),
        },
        "recorder/statistics_during_period" => match h {
            Some(h) => {
                let (app, msg) = (app.clone(), msg.clone());
                Answer::Blocking(Box::new(move || statistics_during_period(&app, &h, &msg)))
            }
            None => not_recording(),
        },
        "history/history_during_period" => {
            let a = match HistoryArgs::parse(msg) {
                Ok(a) => a,
                Err(e) => return Some(Answer::Now(Err(e))),
            };
            match h {
                Some(h) if !a.entity_ids.is_empty() && a.start <= now() => {
                    let app = app.clone();
                    Answer::Blocking(Box::new(move || Ok(history_json(&app, &h, &a))))
                }
                _ => not_recording(),
            }
        }
        "energy/get_prefs" => Answer::Now(
            app.energy
                .get()
                .ok_or(("not_found", "No prefs".to_string())),
        ),
        "energy/save_prefs" => Answer::Now(
            app.energy
                .save(msg)
                .map_err(|e| ("unknown_error", e.to_string())),
        ),
        "energy/info" => Answer::Now(Ok(
            json!({"cost_sensors": {}, "solar_forecast_domains": []}),
        )),
        "sensor/device_class_convertible_units" => Answer::Now(Ok(device_class_units(msg))),
        "energy/validate" => Answer::Now(Ok(app.energy.validate())),
        "energy/solar_forecast" | "energy/fossil_energy_consumption" => Answer::Now(Ok(json!({}))),
        _ => return None,
    })
}

// REST.

/// `/enbygg/history`: the graph page. It signs in with the HA frontend's tokens (same origin),
/// so it needs no login of its own; the data it reads needs one.
pub async fn page() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        include_str!("history.html"),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct PeriodQuery {
    filter_entity_id: Option<String>,
    end_time: Option<String>,
    minimal_response: Option<String>,
    no_attributes: Option<String>,
    significant_changes_only: Option<String>,
}

/// `GET /api/history/period[/{start}]`: lists of full states per entity.
pub async fn api_history_period(
    _: Authed,
    State(app): State<AppState>,
    start: Option<Path<String>>,
    Query(q): Query<PeriodQuery>,
) -> Response {
    let Some(h) = app.history.clone() else {
        return Json(json!([])).into_response();
    };
    let start = match start {
        Some(Path(s)) => match parse_time(&s) {
            Some(t) => t,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"message": "Invalid datetime"})),
                )
                    .into_response();
            }
        },
        None => now() - 86_400_000,
    };
    let end = q
        .end_time
        .as_deref()
        .and_then(parse_time)
        .unwrap_or_else(|| start + 86_400_000);
    let Some(ids) = q.filter_entity_id.map(|s| {
        s.split(',')
            .map(|e| e.trim().to_string())
            .collect::<Vec<_>>()
    }) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"message": "filter_entity_id is missing"})),
        )
            .into_response();
    };
    let flag = |v: &Option<String>| v.as_ref().is_some_and(|s| s != "0" && s != "false");
    let minimal = q.minimal_response.is_some();
    let no_attributes = flag(&q.no_attributes) || q.no_attributes.as_deref() == Some("");
    let _ = flag(&q.significant_changes_only);
    let answer =
        tokio::task::spawn_blocking(move || h.history(&ids, start, end, true, !no_attributes))
            .await
            .unwrap_or_default();
    let out: Vec<Value> = answer
        .into_iter()
        .filter(|e| !e.samples.is_empty())
        .map(|e| {
            let n = e.samples.len();
            Value::Array(
                e.samples
                    .iter()
                    .enumerate()
                    .map(|(i, s)| {
                        let t = Timestamp::from_micros(s.ts * 1000).to_iso();
                        if minimal && i > 0 && i + 1 < n {
                            return json!({"state": s.val.to_state(), "last_changed": t});
                        }
                        let attrs = if no_attributes {
                            json!({})
                        } else {
                            attrs_at(&e.attrs, s.ts).map_or_else(|| json!({}), parse_attrs)
                        };
                        json!({
                            "entity_id": e.entity_id, "state": s.val.to_state(), "attributes": attrs,
                            "last_changed": t, "last_updated": t,
                        })
                    })
                    .collect(),
            )
        })
        .collect();
    Json(Value::Array(out)).into_response()
}

#[derive(Debug, Deserialize)]
pub struct GraphQuery {
    entity_id: String,
    start: Option<String>,
    end: Option<String>,
    points: Option<usize>,
}

/// `GET /api/enbygg/history/graph?entity_id=a,b&start=…&end=…&points=800`: one thinned line per
/// entity.
pub async fn api_graph(
    _: Authed,
    State(app): State<AppState>,
    Query(q): Query<GraphQuery>,
) -> Response {
    let Some(h) = app.history.clone() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"message": "history is off"})),
        )
            .into_response();
    };
    let end = q.end.as_deref().and_then(parse_time).unwrap_or_else(now);
    let start = q
        .start
        .as_deref()
        .and_then(parse_time)
        .unwrap_or(end - 86_400_000);
    let ids: Vec<String> = q
        .entity_id
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let points = q.points;
    // Only entities that still exist hold their newest value up to now.
    let live: Vec<bool> = ids
        .iter()
        .map(|e| app.hass.states().get(e).is_some())
        .collect();
    let hold_to = end.min(now());
    let lines = tokio::task::spawn_blocking(move || {
        ids.iter()
            .zip(live)
            .filter_map(|(e, live)| h.graph(e, start, end, points, live.then_some(hold_to)))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    Json(json!({"start": start, "end": end, "lines": lines})).into_response()
}

/// `GET /api/enbygg/history/entities`: everything recorded, with names, units and areas, and how
/// much room history takes.
pub async fn api_entities(_: Authed, State(app): State<AppState>) -> Response {
    let Some(h) = app.history.clone() else {
        return Json(json!({"enabled": false, "entities": []})).into_response();
    };
    let areas: HashMap<String, String> = app
        .hass
        .areas()
        .list()
        .into_iter()
        .map(|a| (a.area_id.clone(), a.name.clone()))
        .collect();
    let entities: Vec<Value> = h
        .entities()
        .into_iter()
        .map(|m| {
            let state = app.hass.states().get(&m.entity_id);
            let area = app
                .hass
                .entities()
                .get(&m.entity_id)
                .and_then(|e| app.hass.area_of(&e))
                .and_then(|a| areas.get(&a).cloned());
            json!({
                "entity_id": m.entity_id,
                "name": state.as_ref().and_then(|s| s.attributes.get("friendly_name").cloned()).or(m.name.clone().map(Value::from)),
                "unit": m.unit, "numeric": m.numeric, "device_class": m.device_class,
                "state_class": m.state_class, "area": area,
                "removed": state.is_none(),
                "state": state.map(|s| s.state.clone()),
            })
        })
        .collect();
    let c = h.config();
    Json(json!({
        "enabled": true,
        "entities": entities,
        "usage": h.usage(),
        "config": {
            "keep_raw": c.keep_raw, "keep_5min": c.keep_5min, "keep_hourly": c.keep_hourly,
            "budget_mb": c.budget_mb, "max_points": c.max_points, "downsample": c.downsample,
            "flush": c.flush,
        },
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct ExportQuery {
    entity_id: String,
    start: Option<String>,
    end: Option<String>,
    /// `raw` (default), `5minute`, `hour`, `day`, `week` or `month`.
    resolution: Option<String>,
}

/// `GET /api/enbygg/history/export.csv`: readings or statistics as CSV.
pub async fn api_export(
    _: Authed,
    State(app): State<AppState>,
    Query(q): Query<ExportQuery>,
) -> Response {
    let Some(h) = app.history.clone() else {
        return (StatusCode::NOT_FOUND, "history is off").into_response();
    };
    let end = q.end.as_deref().and_then(parse_time).unwrap_or_else(now);
    let start = q
        .start
        .as_deref()
        .and_then(parse_time)
        .unwrap_or(end - 86_400_000);
    let ids: Vec<String> = q
        .entity_id
        .split(',')
        .map(|s| s.trim().to_string())
        .collect();
    let res = q.resolution.unwrap_or_else(|| "raw".into());
    let tz = app.hass.config().time_zone;
    let body = tokio::task::spawn_blocking(move || -> String {
        let mut out = String::new();
        let iso = |ms: Ms| Timestamp::from_micros(ms * 1000).to_iso();
        match Period::parse(&res) {
            None => {
                out.push_str("entity_id,time,state\n");
                for e in h.history(&ids, start - 1, end, false, false) {
                    for s in &e.samples {
                        out.push_str(&format!(
                            "{},{},{}\n",
                            e.entity_id,
                            iso(s.ts),
                            csv(&s.val.to_state())
                        ));
                    }
                }
            }
            Some(p) => {
                out.push_str("entity_id,start,end,mean,min,max,state,sum\n");
                let f = |v: Option<f64>| v.map(|v| v.to_string()).unwrap_or_default();
                for (e, rows) in h.statistics(&ids, start, end, p, &tz) {
                    for r in rows {
                        let s = r.stat;
                        out.push_str(&format!(
                            "{e},{},{},{},{},{},{},{}\n",
                            iso(r.start),
                            iso(r.end),
                            f(s.mean),
                            f(s.min),
                            f(s.max),
                            f(s.state),
                            f(s.sum)
                        ));
                    }
                }
            }
        }
        out
    })
    .await
    .unwrap_or_default();
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"enbygg-history.csv\"",
            ),
        ],
        body,
    )
        .into_response()
}

fn csv(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}
