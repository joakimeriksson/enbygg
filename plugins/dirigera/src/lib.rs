//! IKEA DIRIGERA hub: lights, plugs and sensors over the hub's local API.
//!
//! ```toml
//! [[plugin]]
//! use = "dirigera"
//! host = "192.168.1.40"
//! ```
//!
//! On first start the plugin asks for the hub's action button to be pressed, then keeps the
//! token and the hub's certificate in the instance's saved data. Later connections accept only
//! that certificate. Devices appear as typed entities named as in the IKEA app, and changes
//! arrive live over the hub's event WebSocket. If the hub goes away, its entities become
//! `unavailable` and the plugin reconnects with backoff. A refused token starts pairing again;
//! a changed certificate stops the plugin and says so.
//!
//! The hub's API is unofficial; this follows the community libraries:
//!
//! - Pairing: `GET /v1/oauth/authorize` with a PKCE challenge returns a code; after the button
//!   press, `POST /v1/oauth/token` with the code and verifier returns a long-lived token.
//! - `GET /v1/devices` lists devices; `PATCH /v1/devices/{id}` with
//!   `[{"attributes": {...}}]` sets one attribute per request.
//! - `wss://hub:8443/v1` streams `deviceStateChanged`, `deviceAdded`, … events.

pub mod model;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use base64::Engine as _;
use enbygg_plugin::entity::{self, EntityDesc, StateClass};
use enbygg_plugin::{
    Command, Ctx, ErrorKind, Event, HttpRequest, Manifest, NetError, Plugin, Response, Tls,
    config_str,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use model::Kind;

const WS: u32 = 1;
const T_RECONNECT: u32 = 1;
const T_POLL_TOKEN: u32 = 2;
const T_PAIR_AGAIN: u32 = 3;
/// How long one pairing attempt waits for the button.
const PAIR_WINDOW_MS: i64 = 5 * 60_000;
const MAX_BACKOFF_MS: u64 = 60_000;
pub const DEFAULT_PORT: u16 = 8443;
const CLIENT_NAME: &str = "enbygg";

#[derive(Debug, Default, PartialEq)]
enum Phase {
    #[default]
    Idle,
    Pairing {
        verifier: String,
        code: Option<String>,
        until_ms: i64,
    },
    Connecting,
    Running,
    Stopped,
}

#[derive(Debug, Clone, PartialEq)]
enum Pending {
    Authorize,
    Token,
    Devices,
    Patch { device: String },
}

struct Device {
    json: Value,
    ents: Vec<(String, Kind)>,
}

#[derive(Default)]
pub struct Dirigera {
    host: String,
    port: u16,
    token: Option<String>,
    pin: Option<String>,
    phase: Phase,
    next_request: u32,
    pending: HashMap<u32, Pending>,
    devices: BTreeMap<String, Device>,
    /// Attribute changes waiting per device: the hub takes one per request, in order.
    queues: HashMap<String, VecDeque<Value>>,
    busy: HashSet<String>,
    warned: HashSet<String>,
    backoff_ms: u64,
    ever_connected: bool,
}

impl Plugin for Dirigera {
    fn manifest() -> Manifest {
        Manifest::new("dirigera", "IKEA DIRIGERA", env!("CARGO_PKG_VERSION"))
            .description("Lights, plugs and sensors on an IKEA DIRIGERA hub, over its local API")
            .network("{host}:{port}")
            .network("{host}:8443")
            .domains(&["light", "switch", "sensor", "binary_sensor"])
            .config("host", true, "the hub's address")
            .config("port", false, "the hub's API port (default 8443)")
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        if self.phase == Phase::Stopped {
            return;
        }
        match event {
            Event::Start { config, stored } => self.start(&config, stored.as_ref(), ctx),
            Event::Response { request, result } => {
                if let Some(p) = self.pending.remove(&request) {
                    self.response(p, result, ctx);
                }
            }
            Event::Connected {
                conn: WS,
                certificate,
            } => {
                // A token from elsewhere (no pairing here): trust on first use now.
                if self.pin.is_none() && certificate.is_some() {
                    self.pin = certificate;
                    ctx.store(json!({"token": self.token, "certificate": self.pin}));
                    ctx.info("pinned the hub's certificate");
                }
                self.request(
                    ctx,
                    Pending::Devices,
                    HttpRequest::new("GET", self.url("/devices")),
                );
            }
            Event::Message { conn: WS, text } => self.hub_event(&text, ctx),
            Event::Closed { conn: WS, error } => self.closed(error, ctx),
            Event::Timer { id: T_RECONNECT } => self.connect(ctx),
            Event::Timer { id: T_POLL_TOKEN } => self.request_token(ctx),
            Event::Timer { id: T_PAIR_AGAIN } => self.pair(ctx),
            Event::Command { entity, command } => self.command(&entity, command, ctx),
            _ => {}
        }
    }
}

impl Dirigera {
    fn start(&mut self, config: &Value, stored: Option<&Value>, ctx: &mut Ctx) {
        let Some(host) = config_str(config, "host").filter(|h| !h.trim().is_empty()) else {
            self.stop(ctx, "set `host` to the hub's address");
            return;
        };
        self.host = host.trim().to_string();
        self.port = config
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or(DEFAULT_PORT);
        self.backoff_ms = 1_000;
        let text = |k: &str| {
            stored
                .and_then(|s| s.get(k))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        self.pin = text("certificate");
        self.token = text("token");
        if self.token.is_some() {
            self.connect(ctx);
        } else {
            self.pair(ctx);
        }
    }

    fn stop(&mut self, ctx: &mut Ctx, message: impl Into<String>) {
        self.phase = Phase::Stopped;
        ctx.all_unavailable();
        ctx.fail(message);
    }

    fn url(&self, path: &str) -> String {
        format!("https://{}:{}/v1{path}", self.host, self.port)
    }

    fn tls(&self) -> Tls {
        Tls::pinned(self.pin.as_deref())
    }

    fn request(&mut self, ctx: &mut Ctx, purpose: Pending, req: HttpRequest) {
        self.next_request = self.next_request.wrapping_add(1);
        let id = self.next_request;
        self.pending.insert(id, purpose);
        let mut req = req.tls(self.tls());
        if let Some(t) = &self.token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        ctx.http(id, req);
    }

    // Pairing.

    fn pair(&mut self, ctx: &mut Ctx) {
        let verifier = verifier(ctx);
        let url = self.url(&format!(
            "/oauth/authorize?audience=homesmart.local&response_type=code&code_challenge={}&code_challenge_method=S256",
            challenge(&verifier)
        ));
        self.phase = Phase::Pairing {
            verifier,
            code: None,
            until_ms: ctx.now_ms() + PAIR_WINDOW_MS,
        };
        self.request(ctx, Pending::Authorize, HttpRequest::new("GET", url));
    }

    fn request_token(&mut self, ctx: &mut Ctx) {
        let (code, verifier) = match &self.phase {
            Phase::Pairing {
                verifier,
                code: Some(code),
                ..
            } => (code.clone(), verifier.clone()),
            _ => return,
        };
        let req = HttpRequest::new("POST", self.url("/oauth/token")).form(&[
            ("code", &code),
            ("name", CLIENT_NAME),
            ("grant_type", "authorization_code"),
            ("code_verifier", &verifier),
        ]);
        self.request(ctx, Pending::Token, req);
    }

    fn authorized(&mut self, r: Response, ctx: &mut Ctx) {
        let code = r
            .json()
            .and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_string));
        let Some(code) = code else {
            ctx.warn(format!(
                "unexpected pairing reply (HTTP {}); retrying in 30 s",
                r.status
            ));
            ctx.timer(T_PAIR_AGAIN, 30_000);
            return;
        };
        // Trust on first use: pin the certificate the hub showed while the user is pairing.
        if self.pin.is_none() {
            self.pin = r.certificate.clone();
        }
        if let Phase::Pairing { code: c, .. } = &mut self.phase {
            *c = Some(code);
        }
        ctx.notify(format!(
            "press the action button on the bottom of the DIRIGERA hub at {} to pair it with enbygg",
            self.host
        ));
        self.request_token(ctx);
    }

    fn token_reply(&mut self, result: Result<Response, NetError>, ctx: &mut Ctx) {
        let until = match &self.phase {
            Phase::Pairing { until_ms, .. } => *until_ms,
            _ => return,
        };
        let token = match &result {
            Ok(r) if r.ok() => r.json().and_then(|v| {
                v.get("access_token")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            }),
            _ => None,
        };
        if let Some(token) = token {
            self.token = Some(token.clone());
            ctx.store(json!({"token": token, "certificate": self.pin}));
            ctx.info("paired");
            self.connect(ctx);
            return;
        }
        if let Err(e) = &result
            && e.kind == ErrorKind::CertificateMismatch
        {
            self.certificate_changed(ctx);
            return;
        }
        // Until the button is pressed the hub answers with an error status.
        if ctx.now_ms() < until {
            ctx.timer(T_POLL_TOKEN, 1_000);
        } else {
            ctx.warn("the button was not pressed in time; asking again");
            ctx.timer(T_PAIR_AGAIN, 1_000);
        }
    }

    fn unauthorized(&mut self, ctx: &mut Ctx) {
        ctx.warn("the hub refused the token; pairing again");
        self.token = None;
        ctx.store(json!({"certificate": self.pin}));
        ctx.close(WS);
        ctx.all_unavailable();
        self.pair(ctx);
    }

    fn certificate_changed(&mut self, ctx: &mut Ctx) {
        let message = format!(
            "the hub at {} shows a different certificate than when it was paired (certificate changed), so enbygg stopped talking to it. \
             If you reset or replaced the hub, delete the saved data named below and restart to pair again",
            self.host
        );
        self.stop(ctx, message);
    }

    // The connection.

    fn connect(&mut self, ctx: &mut Ctx) {
        self.phase = Phase::Connecting;
        let headers = match &self.token {
            Some(t) => vec![("authorization".to_string(), format!("Bearer {t}"))],
            None => Vec::new(),
        };
        let url = format!("wss://{}:{}/v1", self.host, self.port);
        ctx.websocket(WS, &url, headers, Some(self.tls()));
    }

    fn closed(&mut self, error: Option<NetError>, ctx: &mut Ctx) {
        if matches!(self.phase, Phase::Pairing { .. }) {
            return;
        }
        if let Some(e) = &error {
            if e.kind == ErrorKind::CertificateMismatch {
                self.certificate_changed(ctx);
                return;
            }
            if matches!(e.status, Some(401 | 403)) {
                self.unauthorized(ctx);
                return;
            }
        }
        let why = error.map_or("the event stream ended".to_string(), |e| e.message);
        if self.phase == Phase::Running || !self.ever_connected || self.backoff_ms == 1_000 {
            ctx.warn(format!("{why}; reconnecting"));
        }
        self.phase = Phase::Connecting;
        self.pending
            .retain(|_, p| matches!(p, Pending::Patch { .. }));
        ctx.all_unavailable();
        ctx.timer(T_RECONNECT, self.backoff_ms);
        self.backoff_ms = (self.backoff_ms * 2).min(MAX_BACKOFF_MS);
    }

    fn response(&mut self, p: Pending, result: Result<Response, NetError>, ctx: &mut Ctx) {
        if let Ok(r) = &result
            && matches!(r.status, 401 | 403)
            && !matches!(p, Pending::Authorize | Pending::Token)
        {
            self.unauthorized(ctx);
            return;
        }
        match p {
            Pending::Authorize => match result {
                Ok(r) if r.ok() => self.authorized(r, ctx),
                Ok(r) => {
                    ctx.warn(format!(
                        "pairing refused (HTTP {}); retrying in 30 s",
                        r.status
                    ));
                    ctx.timer(T_PAIR_AGAIN, 30_000);
                }
                Err(e) if e.kind == ErrorKind::CertificateMismatch => self.certificate_changed(ctx),
                Err(e) => {
                    ctx.warn(format!("{e}; retrying pairing in 30 s"));
                    ctx.timer(T_PAIR_AGAIN, 30_000);
                }
            },
            Pending::Token => self.token_reply(result, ctx),
            Pending::Devices => match result {
                Ok(r) if r.ok() => match r.json() {
                    Some(Value::Array(list)) => {
                        let n = self.reconcile(list, ctx);
                        if self.phase == Phase::Connecting {
                            self.phase = Phase::Running;
                            self.backoff_ms = 1_000;
                            self.ever_connected = true;
                            ctx.info(format!("connected, {n} entities"));
                        }
                    }
                    _ => ctx.warn("expected a device list from the hub"),
                },
                Ok(r) => {
                    ctx.warn(format!(
                        "listing devices failed (HTTP {}); reconnecting",
                        r.status
                    ));
                    ctx.close(WS);
                    self.closed(None, ctx);
                }
                Err(e) => {
                    ctx.close(WS);
                    self.closed(Some(e), ctx);
                }
            },
            Pending::Patch { device } => {
                self.busy.remove(&device);
                let failure = match &result {
                    Ok(r) if r.ok() => None,
                    Ok(r) => Some(format!("HTTP {}: {}", r.status, truncate(&r.body))),
                    Err(e) => Some(e.message.clone()),
                };
                if let Some(f) = failure {
                    let name = self
                        .devices
                        .get(&device)
                        .map_or(device.clone(), |d| model::name(&d.json));
                    ctx.warn(format!("{name}: the hub did not take a command: {f}"));
                }
                self.pump(&device, ctx);
            }
        }
    }

    fn hub_event(&mut self, text: &str, ctx: &mut Ctx) {
        let Ok(ev) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let data = ev.get("data").cloned().unwrap_or(Value::Null);
        match ev.get("type").and_then(Value::as_str).unwrap_or_default() {
            "deviceStateChanged" => {
                if let Some(d) = model::id(&data).and_then(|id| self.devices.get_mut(id)) {
                    model::merge(&mut d.json, &data);
                    publish(d, ctx);
                }
            }
            "deviceAdded" | "deviceConfigurationChanged" => {
                self.request(
                    ctx,
                    Pending::Devices,
                    HttpRequest::new("GET", self.url("/devices")),
                );
            }
            "deviceRemoved" => {
                if let Some(d) = model::id(&data).and_then(|id| self.devices.get(id)) {
                    for (key, _) in &d.ents {
                        ctx.unavailable(key);
                    }
                }
            }
            _ => {}
        }
    }

    /// Create entities for new devices and publish every device's state. Returns the number
    /// of entities.
    fn reconcile(&mut self, list: Vec<Value>, ctx: &mut Ctx) -> usize {
        for dev in list {
            let Some(id) = model::id(&dev).map(str::to_string) else {
                continue;
            };
            if let Some(t) = model::unsupported(&dev)
                && self.warned.insert(t.to_string())
            {
                ctx.info(format!("{t} devices are not supported yet"));
            }
            let d = self.devices.entry(id.clone()).or_insert_with(|| Device {
                ents: create(&id, &dev, ctx),
                json: Value::Null,
            });
            d.json = dev;
            publish(d, ctx);
        }
        self.devices.values().map(|d| d.ents.len()).sum()
    }

    // Commands.

    fn command(&mut self, entity: &str, command: Command, ctx: &mut Ctx) {
        // Lights and plugs are keyed by their device id.
        let Some(dev) = self.devices.get(entity) else {
            return;
        };
        if self.phase != Phase::Running {
            ctx.warn(format!(
                "{}: not connected to the hub; command dropped",
                model::name(&dev.json)
            ));
            return;
        }
        let attrs: Vec<Value> = match command {
            Command::TurnOff { .. } => vec![json!({"isOn": false})],
            Command::TurnOn {
                brightness,
                color_temp_kelvin,
                ..
            } => {
                // On first, so level changes are visible.
                let mut v = vec![json!({"isOn": true})];
                if let Some(b) = brightness {
                    v.push(json!({"lightLevel": model::level_from_brightness(b)}));
                }
                if let Some(k) = color_temp_kelvin {
                    v.push(json!({"colorTemperature": k}));
                }
                v
            }
            // The hub's devices are lights and outlets: it never adds a select or a notifier.
            Command::SelectOption { .. } | Command::SendMessage { .. } => return,
        };
        self.queues
            .entry(entity.to_string())
            .or_default()
            .extend(attrs);
        self.pump(entity, ctx);
    }

    fn pump(&mut self, device: &str, ctx: &mut Ctx) {
        if self.busy.contains(device) {
            return;
        }
        let Some(attrs) = self.queues.get_mut(device).and_then(VecDeque::pop_front) else {
            return;
        };
        self.busy.insert(device.to_string());
        let req = HttpRequest::new("PATCH", self.url(&format!("/devices/{device}")))
            .json(&json!([{ "attributes": attrs }]));
        self.request(
            ctx,
            Pending::Patch {
                device: device.to_string(),
            },
            req,
        );
    }
}

fn create(id: &str, dev: &Value, ctx: &mut Ctx) -> Vec<(String, Kind)> {
    let name = model::name(dev);
    let device = model::device(id, dev);
    let mut out = Vec::new();
    for (key, kind) in model::entities(dev) {
        let key = if key.is_empty() {
            id.to_string()
        } else {
            format!("{id}:{key}")
        };
        let desc: EntityDesc = match &kind {
            Kind::Light(f) => entity::light(&key, &name, f.brightness, f.color_temp),
            Kind::Switch => entity::switch(&key, &name),
            Kind::Binary { class, .. } => entity::binary_sensor(&key, &name, Some(class)),
            Kind::Sensor(def) => {
                let mut d = entity::sensor(&key, &format!("{name} {}", def.suffix)).state_class(
                    if def.attribute == "totalEnergyConsumed" {
                        StateClass::TotalIncreasing
                    } else {
                        StateClass::Measurement
                    },
                );
                if let Some(c) = def.device_class {
                    d = d.device_class(c);
                }
                if let Some(u) = def.unit {
                    d = d.unit(u);
                }
                if let Some(p) = def.precision {
                    d = d.precision(u8::try_from(p).unwrap_or(2));
                }
                if def.attribute == "batteryPercentage" {
                    d = d.diagnostic();
                }
                d
            }
        };
        ctx.add_entity(desc.device(device.clone()));
        out.push((key, kind));
    }
    out
}

fn publish(d: &Device, ctx: &mut Ctx) {
    let dev = &d.json;
    for (key, kind) in &d.ents {
        if !model::reachable(dev) {
            ctx.unavailable(key);
            continue;
        }
        match kind {
            Kind::Light(f) => ctx.update(key, model::light_state(dev, f)),
            Kind::Switch => ctx.set_on(key, model::bool_attr(dev, "isOn")),
            Kind::Binary { attribute, .. } => ctx.set_on(key, model::bool_attr(dev, attribute)),
            Kind::Sensor(def) => ctx.set_number(key, model::num_attr(dev, def.attribute)),
        }
    }
}

fn truncate(s: &str) -> String {
    s.chars().take(200).collect()
}

/// PKCE verifier: 128 characters from the unreserved set.
fn verifier(ctx: &Ctx) -> String {
    const SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-._~";
    let mut bytes = [0u8; 128];
    ctx.random(&mut bytes);
    bytes
        .iter()
        .map(|b| char::from(SET[usize::from(*b) % SET.len()]))
        .collect()
}

/// PKCE S256 challenge (RFC 7636).
pub fn challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

enbygg_plugin::export!(Dirigera);

#[cfg(test)]
mod tests;
