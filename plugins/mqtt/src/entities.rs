//! Discovered entities: how each platform reads its state topics and turns commands into
//! publishes, following Home Assistant's MQTT platforms and their defaults.

use enbygg_plugin::entity::{self, Command, DeviceDesc, EntityDesc, EntityState, StateClass};
use serde_json::{Map, Value as Json};

use crate::template::Templates;

/// What a subscribed topic means to an entity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    State,
    Brightness,
    ColorTemp,
    Availability(usize),
}

/// A message to send.
#[derive(Debug, Clone, PartialEq)]
pub struct Out {
    pub topic: String,
    pub payload: String,
    pub qos: u8,
    pub retain: bool,
}

#[derive(Debug, Clone)]
struct Avail {
    topic: String,
    on: String,
    off: String,
    template: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AvailMode {
    Latest,
    Any,
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnType {
    Last,
    First,
    Brightness,
}

#[derive(Debug, Clone)]
enum Model {
    Sensor {
        state_topic: Option<String>,
        template: Option<String>,
    },
    Binary {
        state_topic: Option<String>,
        template: Option<String>,
        on: String,
        off: String,
    },
    Switch {
        state_topic: Option<String>,
        command_topic: Option<String>,
        template: Option<String>,
        payload_on: String,
        payload_off: String,
        state_on: String,
        state_off: String,
    },
    JsonLight {
        state_topic: Option<String>,
        command_topic: Option<String>,
        scale: f64,
        kelvin: bool,
    },
    BasicLight {
        state_topic: Option<String>,
        command_topic: Option<String>,
        state_template: Option<String>,
        payload_on: String,
        payload_off: String,
        brightness_state: Option<String>,
        brightness_command: Option<String>,
        brightness_template: Option<String>,
        brightness_command_template: Option<String>,
        scale: f64,
        ct_state: Option<String>,
        ct_command: Option<String>,
        ct_template: Option<String>,
        ct_command_template: Option<String>,
        kelvin: bool,
        on_type: OnType,
    },
}

#[derive(Debug, Clone)]
pub struct Entity {
    pub key: String,
    pub desc: EntityDesc,
    /// The discovery topic that made it (removal arrives there).
    pub source: String,
    model: Model,
    avail: Vec<Avail>,
    avail_mode: AvailMode,
    avail_seen: Vec<Option<bool>>,
    latest: Option<bool>,
    qos: u8,
    retain: bool,
    optimistic: bool,
    /// Last known state, merged as partial updates arrive.
    pub last: Option<EntityState>,
    /// Binary sensors: turn off this long after turning on (for devices that only send "on").
    pub off_delay_ms: Option<u64>,
    /// Sensors: become unavailable this long after the last value.
    pub expire_after_ms: Option<u64>,
}

/// HA's string form of a config value: `true` → `True`, numbers as written.
fn py_str(v: &Json) -> Option<String> {
    match v {
        Json::String(s) => Some(s.clone()),
        Json::Bool(b) => Some(if *b { "True" } else { "False" }.into()),
        Json::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn s(cfg: &Map<String, Json>, key: &str) -> Option<String> {
    cfg.get(key).and_then(py_str).filter(|v| !v.is_empty())
}

fn s_or(cfg: &Map<String, Json>, key: &str, default: &str) -> String {
    cfg.get(key)
        .and_then(py_str)
        .unwrap_or_else(|| default.into())
}

fn f(cfg: &Map<String, Json>, key: &str) -> Option<f64> {
    match cfg.get(key)? {
        Json::Number(n) => n.as_f64(),
        Json::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn b(cfg: &Map<String, Json>, key: &str) -> Option<bool> {
    match cfg.get(key)? {
        Json::Bool(b) => Some(*b),
        Json::String(s) => Some(matches!(
            s.to_lowercase().as_str(),
            "true" | "on" | "yes" | "1"
        )),
        _ => None,
    }
}

fn humanize(id: &str) -> String {
    let t = id.replace(['_', '-'], " ");
    let mut c = t.chars();
    match c.next() {
        Some(first) => first.to_uppercase().chain(c).collect(),
        None => t,
    }
}

/// The device of a discovery payload.
pub fn device(cfg: &Map<String, Json>) -> Option<DeviceDesc> {
    let d = cfg.get("device")?.as_object()?;
    let key = match d.get("identifiers") {
        Some(Json::Array(ids)) => ids.first().and_then(py_str),
        Some(v) => py_str(v),
        None => None,
    }
    .or_else(|| {
        // Connections only: `[["mac", "aa:bb:…"]]`.
        let c = d.get("connections")?.as_array()?.first()?.as_array()?;
        Some(format!("{}:{}", py_str(c.first()?)?, py_str(c.get(1)?)?))
    })?;
    let name = s(d, "name").unwrap_or_else(|| key.clone());
    let mut dev = DeviceDesc::new(&key, &name);
    dev.manufacturer = s(d, "manufacturer");
    dev.model = s(d, "model").or_else(|| s(d, "model_id"));
    dev.sw_version = s(d, "sw_version");
    dev.serial_number = s(d, "serial_number");
    dev.room = s(d, "suggested_area");
    Some(dev)
}

/// The supported platforms.
pub const PLATFORMS: &[&str] = &["sensor", "binary_sensor", "switch", "light"];

impl Entity {
    /// Build an entity from an expanded discovery payload. `object_id` is the discovery
    /// topic's object id (used when the payload has no name).
    pub fn parse(
        platform: &str,
        key: String,
        source: String,
        cfg: &Map<String, Json>,
        object_id: &str,
    ) -> Result<Entity, String> {
        let device = device(cfg);
        let device_class = s(cfg, "device_class");
        // HA (2023.8+): `name: null` means "just the device"; a missing name falls back to
        // the device class, then the object id.
        let own_name = match cfg.get("name") {
            Some(Json::Null) => None,
            Some(v) => py_str(v),
            None => device_class.as_deref().map(humanize).or_else(|| {
                if device.is_none() {
                    Some(humanize(object_id))
                } else {
                    None
                }
            }),
        };
        let name = match (&device, own_name) {
            // HA drops a repeated device name ("Desk" + "Desk lamp" → "Desk lamp").
            (Some(d), Some(n)) if n != d.name && !n.starts_with(&format!("{} ", d.name)) => {
                format!("{} {n}", d.name)
            }
            (_, Some(n)) => n,
            (Some(d), None) => d.name.clone(),
            (None, None) => humanize(object_id),
        };

        let state_topic = s(cfg, "state_topic");
        let command_topic = s(cfg, "command_topic");
        let template = s(cfg, "value_template");
        let optimistic = b(cfg, "optimistic").unwrap_or(state_topic.is_none());
        let (desc, model) = match platform {
            "sensor" => {
                let mut d = entity::sensor(&key, &name);
                if let Some(c) = &device_class {
                    d = d.device_class(c);
                }
                if let Some(u) = s(cfg, "unit_of_measurement") {
                    d = d.unit(&u);
                }
                match s(cfg, "state_class").as_deref() {
                    Some("measurement") => d = d.state_class(StateClass::Measurement),
                    Some("total") => d = d.state_class(StateClass::Total),
                    Some("total_increasing") => d = d.state_class(StateClass::TotalIncreasing),
                    _ => {}
                }
                if let Some(p) = f(cfg, "suggested_display_precision") {
                    d = d.precision(p.clamp(0.0, 15.0) as u8);
                }
                (
                    d,
                    Model::Sensor {
                        state_topic,
                        template,
                    },
                )
            }
            "binary_sensor" => (
                entity::binary_sensor(&key, &name, device_class.as_deref()),
                Model::Binary {
                    state_topic,
                    template,
                    on: s_or(cfg, "payload_on", "ON"),
                    off: s_or(cfg, "payload_off", "OFF"),
                },
            ),
            "switch" => {
                let payload_on = s_or(cfg, "payload_on", "ON");
                let payload_off = s_or(cfg, "payload_off", "OFF");
                (
                    entity::switch(&key, &name),
                    Model::Switch {
                        state_topic,
                        command_topic,
                        template,
                        state_on: s(cfg, "state_on").unwrap_or_else(|| payload_on.clone()),
                        state_off: s(cfg, "state_off").unwrap_or_else(|| payload_off.clone()),
                        payload_on,
                        payload_off,
                    },
                )
            }
            "light" => {
                let kelvin = b(cfg, "color_temp_kelvin").unwrap_or(false);
                let range = match (f(cfg, "min_kelvin"), f(cfg, "max_kelvin")) {
                    (Some(lo), Some(hi)) => (lo as u32, hi as u32),
                    _ => {
                        let min_m = f(cfg, "min_mireds").unwrap_or(153.0).max(1.0);
                        let max_m = f(cfg, "max_mireds").unwrap_or(500.0).max(1.0);
                        ((1e6 / max_m).round() as u32, (1e6 / min_m).round() as u32)
                    }
                };
                let schema = s_or(cfg, "schema", "basic");
                match schema.as_str() {
                    "json" => {
                        let modes: Vec<String> = cfg
                            .get("supported_color_modes")
                            .and_then(Json::as_array)
                            .map(|a| a.iter().filter_map(py_str).collect())
                            .unwrap_or_default();
                        let (brightness, ct) = if modes.is_empty() {
                            (
                                b(cfg, "brightness").unwrap_or(false),
                                b(cfg, "color_temp").unwrap_or(false),
                            )
                        } else {
                            (
                                modes.iter().any(|m| m != "onoff"),
                                modes.iter().any(|m| m == "color_temp"),
                            )
                        };
                        (
                            entity::light(&key, &name, brightness, ct.then_some(range)),
                            Model::JsonLight {
                                state_topic,
                                command_topic,
                                scale: f(cfg, "brightness_scale").unwrap_or(255.0).max(1.0),
                                kelvin,
                            },
                        )
                    }
                    "basic" | "default" => {
                        let brightness_command = s(cfg, "brightness_command_topic");
                        let ct_command = s(cfg, "color_temp_command_topic");
                        (
                            entity::light(
                                &key,
                                &name,
                                brightness_command.is_some(),
                                ct_command.is_some().then_some(range),
                            ),
                            Model::BasicLight {
                                state_topic,
                                command_topic,
                                state_template: s(cfg, "state_value_template"),
                                payload_on: s_or(cfg, "payload_on", "ON"),
                                payload_off: s_or(cfg, "payload_off", "OFF"),
                                brightness_state: s(cfg, "brightness_state_topic"),
                                brightness_command,
                                brightness_template: s(cfg, "brightness_value_template"),
                                brightness_command_template: s(cfg, "brightness_command_template"),
                                scale: f(cfg, "brightness_scale").unwrap_or(255.0).max(1.0),
                                ct_state: s(cfg, "color_temp_state_topic"),
                                ct_command,
                                ct_template: s(cfg, "color_temp_value_template"),
                                ct_command_template: s(cfg, "color_temp_command_template"),
                                kelvin,
                                on_type: match s(cfg, "on_command_type").as_deref() {
                                    Some("first") => OnType::First,
                                    Some("brightness") => OnType::Brightness,
                                    _ => OnType::Last,
                                },
                            },
                        )
                    }
                    other => return Err(format!("light schema \"{other}\" is not supported yet")),
                }
            }
            other => return Err(format!("{other} entities are not supported yet")),
        };
        let mut desc = desc;
        if let Some(i) = s(cfg, "icon") {
            desc = desc.icon(&i);
        }
        if matches!(
            s(cfg, "entity_category").as_deref(),
            Some("diagnostic" | "config")
        ) {
            desc = desc.diagnostic();
        }
        if let Some(d) = device {
            desc = desc.device(d);
        }

        // Availability: a list, or the single-topic form.
        let top_on = s_or(cfg, "payload_available", "online");
        let top_off = s_or(cfg, "payload_not_available", "offline");
        let mut avail = Vec::new();
        if let Some(t) = s(cfg, "availability_topic") {
            avail.push(Avail {
                topic: t,
                on: top_on.clone(),
                off: top_off.clone(),
                template: s(cfg, "availability_template"),
            });
        }
        if let Some(list) = cfg.get("availability").and_then(Json::as_array) {
            for a in list.iter().filter_map(Json::as_object) {
                if let Some(t) = s(a, "topic") {
                    avail.push(Avail {
                        topic: t,
                        on: s_or(a, "payload_available", "online"),
                        off: s_or(a, "payload_not_available", "offline"),
                        template: s(a, "value_template"),
                    });
                }
            }
        }
        let avail_mode = match s(cfg, "availability_mode").as_deref() {
            Some("any") => AvailMode::Any,
            Some("all") => AvailMode::All,
            _ => AvailMode::Latest,
        };
        let secs = |k: &str| f(cfg, k).filter(|v| *v > 0.0).map(|v| (v * 1000.0) as u64);
        Ok(Entity {
            key,
            desc,
            source,
            avail_seen: vec![None; avail.len()],
            avail,
            avail_mode,
            latest: None,
            qos: f(cfg, "qos").map_or(0, |q| q.clamp(0.0, 1.0) as u8),
            retain: b(cfg, "retain").unwrap_or(false),
            optimistic,
            model,
            last: None,
            off_delay_ms: if platform == "binary_sensor" {
                secs("off_delay")
            } else {
                None
            },
            expire_after_ms: if platform == "sensor" {
                secs("expire_after")
            } else {
                None
            },
        })
    }

    /// The topics it listens to.
    pub fn topics(&self) -> Vec<(String, Role)> {
        let mut out = Vec::new();
        let mut add = |t: &Option<String>, r: Role| {
            if let Some(t) = t {
                out.push((t.clone(), r));
            }
        };
        match &self.model {
            Model::Sensor { state_topic, .. }
            | Model::Binary { state_topic, .. }
            | Model::Switch { state_topic, .. }
            | Model::JsonLight { state_topic, .. } => add(state_topic, Role::State),
            Model::BasicLight {
                state_topic,
                brightness_state,
                ct_state,
                ..
            } => {
                add(state_topic, Role::State);
                add(brightness_state, Role::Brightness);
                add(ct_state, Role::ColorTemp);
            }
        }
        for (i, a) in self.avail.iter().enumerate() {
            out.push((a.topic.clone(), Role::Availability(i)));
        }
        out
    }

    /// Whether the entity is available as far as its availability topics say.
    pub fn available(&self) -> bool {
        if self.avail.is_empty() {
            return true;
        }
        match self.avail_mode {
            AvailMode::Latest => self.latest == Some(true),
            AvailMode::Any => self.avail_seen.contains(&Some(true)),
            AvailMode::All => self.avail_seen.iter().all(|s| *s == Some(true)),
        }
    }

    /// Whether this entity only learns its state from what it sends (no state topic).
    pub fn optimistic(&self) -> bool {
        self.optimistic
    }

    /// A message arrived on one of its topics. Returns `Ok(true)` if its state or availability
    /// changed, `Err` with a message for the log if the payload made no sense.
    pub fn on_message(
        &mut self,
        role: Role,
        payload: &str,
        t: &mut Templates,
    ) -> Result<bool, String> {
        if let Role::Availability(i) = role {
            let Some(a) = self.avail.get(i) else {
                return Ok(false);
            };
            let v = match &a.template {
                Some(src) => t.render(src, payload)?,
                None => payload.trim().to_string(),
            };
            let now = if v == a.on {
                Some(true)
            } else if v == a.off {
                Some(false)
            } else {
                return Ok(false);
            };
            let before = self.available();
            self.avail_seen[i] = now;
            self.latest = now;
            return Ok(before != self.available());
        }
        let render = |src: &Option<String>, t: &mut Templates| match src {
            Some(src) => t.render(src, payload),
            None => Ok(payload.trim().to_string()),
        };
        let next = match &self.model {
            Model::Sensor { template, .. } => {
                let v = render(template, t)?;
                if v.is_empty() {
                    return Ok(false);
                }
                match v.as_str() {
                    "None" | "unknown" => EntityState::Number { value: None },
                    _ => match v.parse::<f64>() {
                        Ok(n) if n.is_finite() => EntityState::Number { value: Some(n) },
                        _ => EntityState::Text { value: Some(v) },
                    },
                }
            }
            Model::Binary {
                template, on, off, ..
            } => {
                let v = render(template, t)?;
                if v.is_empty() {
                    return Ok(false);
                }
                let state = if v == *on {
                    Some(true)
                } else if v == *off {
                    Some(false)
                } else if v == "None" {
                    None
                } else {
                    return Err(format!("{v:?} is neither {on:?} nor {off:?}"));
                };
                EntityState::On { on: state }
            }
            Model::Switch {
                template,
                state_on,
                state_off,
                ..
            } => {
                let v = render(template, t)?;
                if v.is_empty() {
                    return Ok(false);
                }
                let state = if v == *state_on {
                    Some(true)
                } else if v == *state_off {
                    Some(false)
                } else if v == "None" {
                    None
                } else {
                    return Err(format!("{v:?} is neither {state_on:?} nor {state_off:?}"));
                };
                EntityState::On { on: state }
            }
            Model::JsonLight { scale, kelvin, .. } => {
                let j: Json = serde_json::from_str(payload)
                    .map_err(|e| format!("light state is not JSON: {e}"))?;
                let (mut on, mut bri, mut ct) = self.light_parts();
                match j.get("state") {
                    Some(Json::String(s)) if s == "ON" => on = Some(true),
                    Some(Json::String(s)) if s == "OFF" => on = Some(false),
                    Some(Json::Null) => on = None,
                    _ => {}
                }
                if let Some(v) = j.get("brightness").and_then(Json::as_f64) {
                    bri = Some(to_ha_brightness(v, *scale));
                }
                if let Some(v) = j.get("color_temp").and_then(Json::as_f64) {
                    ct = to_kelvin(v, *kelvin);
                }
                EntityState::Light {
                    on,
                    brightness: bri,
                    color_temp_kelvin: ct,
                }
            }
            Model::BasicLight {
                state_template,
                payload_on,
                payload_off,
                brightness_template,
                scale,
                ct_template,
                kelvin,
                ..
            } => {
                let (mut on, mut bri, mut ct) = self.light_parts();
                match role {
                    Role::State => {
                        let v = render(state_template, t)?;
                        if v == *payload_on {
                            on = Some(true);
                        } else if v == *payload_off {
                            on = Some(false);
                        } else if v == "None" {
                            on = None;
                        } else {
                            return Ok(false);
                        }
                    }
                    Role::Brightness => {
                        let v = render(brightness_template, t)?;
                        let n: f64 = v.parse().map_err(|_| format!("brightness {v:?}"))?;
                        bri = Some(to_ha_brightness(n, *scale));
                    }
                    Role::ColorTemp => {
                        let v = render(ct_template, t)?;
                        let n: f64 = v.parse().map_err(|_| format!("color temperature {v:?}"))?;
                        ct = to_kelvin(n, *kelvin);
                    }
                    Role::Availability(_) => return Ok(false),
                }
                EntityState::Light {
                    on,
                    brightness: bri,
                    color_temp_kelvin: ct,
                }
            }
        };
        let changed = self.last.as_ref() != Some(&next);
        self.last = Some(next);
        Ok(changed)
    }

    fn light_parts(&self) -> (Option<bool>, Option<u8>, Option<u32>) {
        match &self.last {
            Some(EntityState::Light {
                on,
                brightness,
                color_temp_kelvin,
            }) => (*on, *brightness, *color_temp_kelvin),
            _ => (None, None, None),
        }
    }

    /// The publishes for a command, and whether the state was updated optimistically.
    pub fn command(
        &mut self,
        cmd: &Command,
        t: &mut Templates,
    ) -> Result<(Vec<Out>, bool), String> {
        let (qos, retain) = (self.qos, self.retain);
        let msg = |topic: &str, payload: String| Out {
            topic: topic.to_string(),
            payload,
            qos,
            retain,
        };
        let (on_req, bri_req, ct_req, transition) = match cmd {
            Command::TurnOn {
                brightness,
                color_temp_kelvin,
                transition,
            } => (true, *brightness, *color_temp_kelvin, *transition),
            Command::TurnOff { transition } => (false, None, None, *transition),
        };
        let mut out = Vec::new();
        let optimistic_state = match &self.model {
            Model::Sensor { .. } | Model::Binary { .. } => {
                return Err("this entity cannot be commanded".into());
            }
            Model::Switch {
                command_topic,
                payload_on,
                payload_off,
                ..
            } => {
                let topic = command_topic
                    .as_deref()
                    .ok_or("the switch has no command topic")?;
                out.push(msg(
                    topic,
                    if on_req {
                        payload_on.clone()
                    } else {
                        payload_off.clone()
                    },
                ));
                EntityState::On { on: Some(on_req) }
            }
            Model::JsonLight {
                command_topic,
                scale,
                kelvin,
                ..
            } => {
                let topic = command_topic
                    .as_deref()
                    .ok_or("the light has no command topic")?;
                let mut j = serde_json::json!({"state": if on_req { "ON" } else { "OFF" }});
                if let Some(b) = bri_req {
                    j["brightness"] = Json::from(from_ha_brightness(b, *scale));
                }
                if let Some(k) = ct_req {
                    j["color_temp"] = Json::from(from_kelvin(k, *kelvin));
                }
                if let Some(tr) = transition {
                    j["transition"] = Json::from(f64::from(tr));
                }
                out.push(msg(topic, j.to_string()));
                let (_, bri, ct) = self.light_parts();
                EntityState::Light {
                    on: Some(on_req),
                    brightness: bri_req.or(bri),
                    color_temp_kelvin: ct_req.or(ct),
                }
            }
            Model::BasicLight {
                command_topic,
                payload_on,
                payload_off,
                brightness_command,
                brightness_command_template,
                scale,
                ct_command,
                ct_command_template,
                kelvin,
                on_type,
                ..
            } => {
                let render = |tpl: &Option<String>, v: i64, t: &mut Templates| match tpl {
                    Some(src) => t.render_with(src, &[("value", minijinja::Value::from(v))]),
                    None => Ok(v.to_string()),
                };
                let mut extras = Vec::new();
                let bri_cmd = match (bri_req, *on_type) {
                    (Some(b), _) => Some(b),
                    // "brightness" lights turn on by being given a brightness.
                    (None, OnType::Brightness) if on_req => Some(255),
                    _ => None,
                };
                if on_req && let (Some(b), Some(topic)) = (bri_cmd, brightness_command) {
                    let v = from_ha_brightness(b, *scale);
                    extras.push(msg(topic, render(brightness_command_template, v, t)?));
                }
                if on_req && let (Some(k), Some(topic)) = (ct_req, ct_command) {
                    let v = from_kelvin(k, *kelvin);
                    extras.push(msg(topic, render(ct_command_template, v, t)?));
                }
                let power = command_topic.as_deref().map(|topic| {
                    msg(
                        topic,
                        if on_req {
                            payload_on.clone()
                        } else {
                            payload_off.clone()
                        },
                    )
                });
                match (on_req, *on_type) {
                    (false, _) => out.extend(power),
                    (true, OnType::First) => {
                        out.extend(power);
                        out.extend(extras);
                    }
                    (true, OnType::Last) => {
                        out.extend(extras);
                        out.extend(power);
                    }
                    (true, OnType::Brightness) => {
                        if extras.is_empty() {
                            out.extend(power);
                        }
                        out.extend(extras);
                    }
                }
                if out.is_empty() {
                    return Err("the light has no command topic".into());
                }
                let (_, bri, ct) = self.light_parts();
                EntityState::Light {
                    on: Some(on_req),
                    brightness: bri_req.or(bri),
                    color_temp_kelvin: ct_req.or(ct),
                }
            }
        };
        if self.optimistic {
            let changed = self.last.as_ref() != Some(&optimistic_state);
            self.last = Some(optimistic_state);
            return Ok((out, changed));
        }
        Ok((out, false))
    }

    /// For `off_delay`: the binary sensor went off by itself.
    pub fn force_off(&mut self) -> bool {
        let next = EntityState::On { on: Some(false) };
        let changed = self.last.as_ref() != Some(&next);
        self.last = Some(next);
        changed
    }

    /// Whether the last state is "on" (binary sensors).
    pub fn is_on(&self) -> bool {
        matches!(self.last, Some(EntityState::On { on: Some(true) }))
    }
}

fn to_ha_brightness(v: f64, scale: f64) -> u8 {
    (v * 255.0 / scale).round().clamp(0.0, 255.0) as u8
}

fn from_ha_brightness(b: u8, scale: f64) -> i64 {
    (f64::from(b) * scale / 255.0).round() as i64
}

fn to_kelvin(v: f64, kelvin: bool) -> Option<u32> {
    if v <= 0.0 {
        return None;
    }
    Some(if kelvin { v } else { 1e6 / v }.round() as u32)
}

fn from_kelvin(k: u32, kelvin: bool) -> i64 {
    if kelvin {
        i64::from(k)
    } else {
        (1e6 / f64::from(k.max(1))).round() as i64
    }
}
