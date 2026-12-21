//! What a Shelly's status says, for both API generations, as one list of readings.
//!
//! Gen 1 (`/status`) and Gen 2 and later (`Shelly.GetStatus`, `NotifyStatus`) name things
//! differently; both become readings keyed by component, such as `switch:0` (a relay),
//! `switch:0:power` (its meter) or `temperature` (the device's own). Gen 2 notifications carry
//! only what changed, so a reading is made only for a field that is there.

use enbygg_plugin::Json;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    Relay,
    /// W.
    Power,
    /// kWh.
    Energy,
    /// V.
    Voltage,
    /// A.
    Current,
    /// °C, the device's own.
    DeviceTemperature,
    /// °C, a sensor's (an add-on or a Shelly H&T).
    Temperature,
    /// %.
    Humidity,
    Input,
    /// A firmware update is available.
    Update,
    /// dBm.
    Signal,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Val {
    On(bool),
    Num(f64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// The entity key, e.g. `switch:0:power`.
    pub key: String,
    pub what: What,
    /// The channel, for a device with several relays, inputs or meters.
    pub channel: Option<u32>,
    pub value: Val,
}

fn reading(key: String, what: What, channel: Option<u32>, value: Val) -> Reading {
    Reading {
        key,
        what,
        channel,
        value,
    }
}

fn num(v: &Json) -> Option<f64> {
    v.as_f64().filter(|f| f.is_finite())
}

/// Gen 1: `GET /status`.
pub fn gen1(s: &Json) -> Vec<Reading> {
    let mut out = Vec::new();
    for (i, r) in s["relays"].as_array().into_iter().flatten().enumerate() {
        let ch = i as u32;
        if let Some(on) = r["ison"].as_bool() {
            out.push(reading(
                format!("switch:{ch}"),
                What::Relay,
                Some(ch),
                Val::On(on),
            ));
        }
    }
    // A plug's or relay's meter belongs to the relay with its number.
    for (i, m) in s["meters"].as_array().into_iter().flatten().enumerate() {
        if m["is_valid"].as_bool() == Some(false) {
            continue;
        }
        let ch = i as u32;
        if let Some(p) = num(&m["power"]) {
            out.push(reading(
                format!("switch:{ch}:power"),
                What::Power,
                Some(ch),
                Val::Num(p),
            ));
        }
        // Watt-minutes.
        if let Some(t) = num(&m["total"]) {
            out.push(reading(
                format!("switch:{ch}:energy"),
                What::Energy,
                Some(ch),
                Val::Num(t / 60_000.0),
            ));
        }
    }
    // Energy meters (Shelly EM, 3EM): total in Wh.
    for (i, m) in s["emeters"].as_array().into_iter().flatten().enumerate() {
        if m["is_valid"].as_bool() == Some(false) {
            continue;
        }
        let ch = i as u32;
        let c = format!("em:{ch}");
        meter(&mut out, &c, ch, &m["power"], &m["voltage"], &m["current"]);
        if let Some(t) = num(&m["total"]) {
            out.push(reading(
                format!("{c}:energy"),
                What::Energy,
                Some(ch),
                Val::Num(t / 1000.0),
            ));
        }
    }
    for (i, inp) in s["inputs"].as_array().into_iter().flatten().enumerate() {
        let ch = i as u32;
        if let Some(v) = inp["input"].as_i64() {
            out.push(reading(
                format!("input:{ch}"),
                What::Input,
                Some(ch),
                Val::On(v != 0),
            ));
        }
    }
    // The Plug S has `temperature`; relays like the 1PM and 2.5 have `tmp.tC`.
    if let Some(t) = num(&s["temperature"]).or_else(|| num(&s["tmp"]["tC"])) {
        out.push(reading(
            "temperature".into(),
            What::DeviceTemperature,
            None,
            Val::Num(t),
        ));
    }
    if let Some(u) = s["update"]["has_update"]
        .as_bool()
        .or(s["has_update"].as_bool())
    {
        out.push(reading("update".into(), What::Update, None, Val::On(u)));
    }
    if let Some(r) = num(&s["wifi_sta"]["rssi"]) {
        out.push(reading("signal".into(), What::Signal, None, Val::Num(r)));
    }
    out
}

fn meter(out: &mut Vec<Reading>, c: &str, ch: u32, power: &Json, volt: &Json, amp: &Json) {
    if let Some(p) = num(power) {
        out.push(reading(
            format!("{c}:power"),
            What::Power,
            Some(ch),
            Val::Num(p),
        ));
    }
    if let Some(v) = num(volt) {
        out.push(reading(
            format!("{c}:voltage"),
            What::Voltage,
            Some(ch),
            Val::Num(v),
        ));
    }
    if let Some(a) = num(amp) {
        out.push(reading(
            format!("{c}:current"),
            What::Current,
            Some(ch),
            Val::Num(a),
        ));
    }
}

/// Gen 2 and later: `Shelly.GetStatus`'s result, or the `params` of a `NotifyStatus` (only the
/// fields that changed).
pub fn gen2(s: &Json) -> Vec<Reading> {
    let mut out = Vec::new();
    let Some(obj) = s.as_object() else {
        return out;
    };
    for (c, v) in obj {
        let (kind, ch) = match c.split_once(':') {
            Some((k, n)) => (k, n.parse::<u32>().ok()),
            None => (c.as_str(), None),
        };
        match (kind, ch) {
            ("switch" | "pm1", Some(ch)) => {
                if kind == "switch"
                    && let Some(on) = v["output"].as_bool()
                {
                    out.push(reading(c.clone(), What::Relay, Some(ch), Val::On(on)));
                }
                meter(&mut out, c, ch, &v["apower"], &v["voltage"], &v["current"]);
                if let Some(t) = num(&v["aenergy"]["total"]) {
                    out.push(reading(
                        format!("{c}:energy"),
                        What::Energy,
                        Some(ch),
                        Val::Num(t / 1000.0),
                    ));
                }
                if let Some(t) = num(&v["temperature"]["tC"]) {
                    out.push(reading(
                        format!("{c}:temperature"),
                        What::DeviceTemperature,
                        Some(ch),
                        Val::Num(t),
                    ));
                }
            }
            ("em1", Some(ch)) => meter(
                &mut out,
                c,
                ch,
                &v["act_power"],
                &v["voltage"],
                &v["current"],
            ),
            ("em1data", Some(ch)) => {
                if let Some(t) = num(&v["total_act_energy"]) {
                    out.push(reading(
                        format!("em1:{ch}:energy"),
                        What::Energy,
                        Some(ch),
                        Val::Num(t / 1000.0),
                    ));
                }
            }
            ("input", Some(ch)) => {
                if let Some(on) = v["state"].as_bool() {
                    out.push(reading(c.clone(), What::Input, Some(ch), Val::On(on)));
                }
            }
            ("temperature", Some(ch)) => {
                if let Some(t) = num(&v["tC"]) {
                    out.push(reading(c.clone(), What::Temperature, Some(ch), Val::Num(t)));
                }
            }
            ("humidity", Some(ch)) => {
                if let Some(h) = num(&v["rh"]) {
                    out.push(reading(c.clone(), What::Humidity, Some(ch), Val::Num(h)));
                }
            }
            ("sys", None) => {
                if let Some(u) = v["available_updates"].as_object() {
                    out.push(reading(
                        "update".into(),
                        What::Update,
                        None,
                        Val::On(!u.is_empty()),
                    ));
                }
            }
            ("wifi", None) => {
                if let Some(r) = num(&v["rssi"]) {
                    out.push(reading("signal".into(), What::Signal, None, Val::Num(r)));
                }
            }
            _ => {}
        }
    }
    out
}

/// A readable name for a model, from Gen 1's `type` or Gen 2's `app`.
pub fn model_name(gen1_type: Option<&str>, gen2_app: Option<&str>) -> String {
    if let Some(t) = gen1_type {
        let known = match t {
            "SHPLG-S" => "Plug S",
            "SHPLG-1" | "SHPLG2-1" => "Plug",
            "SHPLG-U1" => "Plug US",
            "SHSW-1" => "1",
            "SHSW-PM" => "1PM",
            "SHSW-L" => "1L",
            "SHSW-21" => "2",
            "SHSW-25" => "2.5",
            "SHSW-44" => "4Pro",
            "SHEM" => "EM",
            "SHEM-3" => "3EM",
            "SHDM-1" | "SHDM-2" => "Dimmer",
            "SHUNI-1" => "UNI",
            "SHIX3-1" => "i3",
            _ => return format!("Shelly {t}"),
        };
        return format!("Shelly {known}");
    }
    // Gen 2: "PlusPlugS" → "Plus Plug S", "Pro4PM" → "Pro 4PM".
    let app = gen2_app.unwrap_or("device");
    let mut s = String::new();
    let chars: Vec<char> = app.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).map(|p| chars[p]);
        let boundary = match prev {
            None => false,
            Some(p) => {
                (c.is_uppercase() && p.is_lowercase()) || (c.is_ascii_digit() && p.is_alphabetic())
            }
        };
        if boundary {
            s.push(' ');
        }
        s.push(c);
    }
    format!("Shelly {s}")
}
