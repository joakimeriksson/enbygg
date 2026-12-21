//! [Shelly](https://www.shelly.com) plugs, relays and energy meters, over their local API: no
//! cloud, no MQTT.
//!
//! ```toml
//! [[plugin]]
//! use = "shelly"
//! host = "192.168.1.40"
//! # name = "Dishwasher"       # else the name set in the Shelly app, else the model
//! # password = "…"           # if the Shelly asks for a login (Gen 1 only, for now)
//! # poll = 5                 # seconds between readings, for Gen 1 devices
//! ```
//!
//! Each relay becomes a switch; its meter gives power (W) and energy (kWh, ready for the
//! Energy dashboard), plus voltage and current where the device measures them. Also the
//! device's own temperature, Wi-Fi signal and whether a firmware update is waiting.
//!
//! Both API generations work. First-generation devices (Plug S, 1PM, 2.5, EM, …) are read every
//! `poll` seconds. Gen 2 and later (Plus, Pro, Gen 3 and 4) send every change at once over a
//! WebSocket, and are read once a minute as well, in case that drops.

#[cfg(test)]
mod tests;

pub mod model;

use std::collections::{BTreeMap, BTreeSet};

use enbygg_plugin::entity::{
    Command, DeviceDesc, EntityDesc, StateClass, binary_sensor, sensor, switch,
};
use enbygg_plugin::{Ctx, Event, HttpRequest, Json, Manifest, Plugin, config_str};
use serde_json::json;

use model::{Reading, Val, What};

const WS: u32 = 1;
const T_POLL: u32 = 1;
const T_WS: u32 = 2;
const T_START: u32 = 3;
/// Gen 2: read everything this often too, besides the WebSocket.
const GEN2_POLL_MS: u64 = 60_000;
/// Waits after losing contact, growing to the last.
const RETRY_MS: [u64; 4] = [5_000, 15_000, 30_000, 60_000];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gen {
    One,
    Two,
}

#[derive(Debug, Clone)]
enum Req {
    Info,
    Settings,
    Config,
    Status,
    Set { key: String, on: bool },
}

#[derive(Default)]
pub struct Shelly {
    host: String,
    name: Option<String>,
    password: Option<String>,
    poll_ms: u64,
    generation: Option<Gen>,
    device: Option<DeviceDesc>,
    /// Channel names from the device's settings, by component (`switch:0`).
    channel_names: BTreeMap<String, String>,
    /// How many channels of each kind the device has: names get a number only when there are
    /// several.
    channels: BTreeMap<&'static str, BTreeSet<u32>>,
    known: BTreeSet<String>,
    pending: BTreeMap<u32, Req>,
    next: u32,
    available: bool,
    failures: usize,
    ws_open: bool,
    src: String,
}

impl Plugin for Shelly {
    fn manifest() -> Manifest {
        Manifest::new("shelly", "Shelly", env!("CARGO_PKG_VERSION"))
            .description("Shelly plugs, relays and energy meters over their local API")
            .network("{host}:80")
            .domains(&["switch", "sensor", "binary_sensor"])
            .config("host", true, "the Shelly's address")
            .config(
                "name",
                false,
                "a name (else the one set in the Shelly app, else the model)",
            )
            .config(
                "password",
                false,
                "the login password, if the Shelly asks for one",
            )
            .config(
                "poll",
                false,
                "seconds between readings for Gen 1 devices (default 5)",
            )
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        match event {
            Event::Start { config, .. } => self.start(&config, ctx),
            Event::Timer { id: T_START } => self.request(Req::Info, "/shelly", ctx),
            Event::Timer { id: T_POLL } => self.poll(ctx),
            Event::Timer { id: T_WS } => self.open_ws(ctx),
            Event::Response { request, result } => {
                let Some(req) = self.pending.remove(&request) else {
                    return;
                };
                match result {
                    Ok(r) if r.status == 401 => self.locked(ctx),
                    Ok(r) if r.ok() => match r.json() {
                        Some(j) => self.answer(req, &j, ctx),
                        None => self.lost(&req, "the answer was not JSON", ctx),
                    },
                    Ok(r) => self.lost(&req, &format!("it answered {}", r.status), ctx),
                    Err(e) => self.lost(&req, &e.message, ctx),
                }
            }
            Event::Connected { conn: WS, .. } => {
                self.ws_open = true;
                // Asking anything with our `src` makes the device send its changes to it.
                ctx.ws_send(
                    WS,
                    json!({"id": 1, "src": self.src, "method": "Shelly.GetStatus"}).to_string(),
                );
            }
            Event::Message { conn: WS, text } => self.ws_message(&text, ctx),
            Event::Closed { conn: WS, .. } => {
                if self.ws_open {
                    ctx.info("lost the live connection; reading every minute until it is back");
                }
                self.ws_open = false;
                ctx.timer(T_WS, 30_000);
            }
            Event::Command { entity, command } => self.command(&entity, command, ctx),
            _ => {}
        }
    }
}

impl Shelly {
    fn start(&mut self, config: &Json, ctx: &mut Ctx) {
        let Some(host) = config_str(config, "host") else {
            ctx.fail("set `host` to the Shelly's address");
            return;
        };
        self.host = host;
        self.name = config_str(config, "name");
        self.password = config_str(config, "password");
        let poll = config["poll"]
            .as_f64()
            .or_else(|| config_str(config, "poll").and_then(|s| s.parse().ok()))
            .unwrap_or(5.0);
        self.poll_ms = (poll.max(1.0) * 1000.0) as u64;
        let mut r = [0u8; 4];
        ctx.random(&mut r);
        self.src = format!("enbygg-{:02x}{:02x}{:02x}{:02x}", r[0], r[1], r[2], r[3]);
        self.request(Req::Info, "/shelly", ctx);
    }

    fn request(&mut self, req: Req, path: &str, ctx: &mut Ctx) {
        self.next = self.next.wrapping_add(1).max(1);
        let id = self.next;
        let mut http = HttpRequest::new("GET", format!("http://{}{}", self.host, path));
        if let Some(pw) = &self.password {
            http = http.header(
                "Authorization",
                format!("Basic {}", base64(format!("admin:{pw}").as_bytes())),
            );
        }
        self.pending.insert(id, req);
        ctx.http(id, http);
    }

    fn poll(&mut self, ctx: &mut Ctx) {
        match self.generation {
            Some(Gen::One) => self.request(Req::Status, "/status", ctx),
            Some(Gen::Two) => self.request(Req::Status, "/rpc/Shelly.GetStatus", ctx),
            None => self.request(Req::Info, "/shelly", ctx),
        }
    }

    fn next_poll(&self, ctx: &mut Ctx) {
        let ms = match self.generation {
            Some(Gen::Two) => GEN2_POLL_MS,
            _ => self.poll_ms,
        };
        ctx.timer(T_POLL, ms);
    }

    fn answer(&mut self, req: Req, j: &Json, ctx: &mut Ctx) {
        match req {
            Req::Info => self.info(j, ctx),
            Req::Settings => {
                // Gen 1: the name set in the app, and each relay's.
                if self.name.is_none()
                    && let Some(n) = j["name"].as_str().filter(|n| !n.is_empty())
                {
                    self.rename(n);
                }
                for (i, r) in j["relays"].as_array().into_iter().flatten().enumerate() {
                    if let Some(n) = r["name"].as_str().filter(|n| !n.is_empty()) {
                        self.channel_names.insert(format!("switch:{i}"), n.into());
                    }
                }
                self.request(Req::Status, "/status", ctx);
            }
            Req::Config => {
                // Gen 2: names live in each component's config.
                if let Some(obj) = j.as_object() {
                    for (c, v) in obj {
                        if let Some(n) = v["name"].as_str().filter(|n| !n.is_empty()) {
                            if c == "sys" {
                                continue;
                            }
                            self.channel_names.insert(c.clone(), n.into());
                        }
                    }
                }
                if self.name.is_none()
                    && let Some(n) = j["sys"]["device"]["name"]
                        .as_str()
                        .filter(|n| !n.is_empty())
                {
                    self.rename(n);
                }
                self.request(Req::Status, "/rpc/Shelly.GetStatus", ctx);
            }
            Req::Status => {
                if !self.available {
                    if self.failures > 0 {
                        ctx.info("in contact again");
                    }
                    self.available = true;
                }
                self.failures = 0;
                let readings = match self.generation {
                    Some(Gen::Two) => model::gen2(j),
                    _ => model::gen1(j),
                };
                self.publish(&readings, ctx);
                self.next_poll(ctx);
                if self.generation == Some(Gen::Two) && !self.ws_open {
                    self.open_ws(ctx);
                }
            }
            Req::Set { key, on } => {
                // Gen 1 answers with the relay's state; Gen 2 with what it was.
                let now = j["ison"].as_bool().unwrap_or(on);
                ctx.set_on(&key, Some(now));
            }
        }
    }

    fn info(&mut self, j: &Json, ctx: &mut Ctx) {
        let gen2 = j["gen"].as_u64().is_some_and(|g| g >= 2);
        let model = model::model_name(
            j["type"].as_str().filter(|_| !gen2),
            j["app"].as_str().or(j["model"].as_str()),
        );
        let id = j["id"]
            .as_str()
            .map(str::to_string)
            .or_else(|| {
                j["mac"]
                    .as_str()
                    .map(|m| format!("shelly-{}", m.to_lowercase()))
            })
            .unwrap_or_else(|| self.host.clone());
        let fw = j["fw"].as_str().or(j["ver"].as_str()).unwrap_or_default();
        let mut d = DeviceDesc::new(&id, self.name.as_deref().unwrap_or(&model))
            .manufacturer("Shelly")
            .model(&model);
        if !fw.is_empty() {
            d = d.sw_version(fw);
        }
        if let Some(mac) = j["mac"].as_str() {
            d = d.serial_number(mac);
        }
        if self.device.is_none() {
            ctx.info(format!(
                "found a {model} ({}), firmware {fw}",
                if gen2 { "Gen 2 or later" } else { "Gen 1" }
            ));
        }
        self.device = Some(d);
        if gen2 {
            self.generation = Some(Gen::Two);
            if j["auth_en"].as_bool() == Some(true) {
                ctx.fail(
                    "this Shelly has a login password, which isn't supported for Gen 2 and later \
                     devices yet; turn the login off in the Shelly app to use it",
                );
                return;
            }
            if j["name"].as_str().is_some_and(|n| !n.is_empty()) && self.name.is_none() {
                self.rename(j["name"].as_str().unwrap_or_default());
            }
            self.request(Req::Config, "/rpc/Shelly.GetConfig", ctx);
        } else {
            self.generation = Some(Gen::One);
            if j["auth"].as_bool() == Some(true) && self.password.is_none() {
                self.locked(ctx);
                return;
            }
            self.request(Req::Settings, "/settings", ctx);
        }
    }

    fn rename(&mut self, name: &str) {
        if let Some(d) = &mut self.device {
            d.name = name.to_string();
        }
    }

    fn locked(&mut self, ctx: &mut Ctx) {
        ctx.fail(if self.password.is_some() {
            "the Shelly refused the password; check `password`"
        } else {
            "the Shelly asks for a login: set `password` to its password"
        });
    }

    fn lost(&mut self, req: &Req, why: &str, ctx: &mut Ctx) {
        if let Req::Set { key, .. } = req {
            ctx.warn(format!("could not switch {key}: {why}"));
            return;
        }
        if self.available || self.failures == 0 {
            ctx.warn(format!("lost contact with {}: {why}", self.host));
        }
        if self.available {
            ctx.all_unavailable();
            self.available = false;
        }
        let wait = RETRY_MS[self.failures.min(RETRY_MS.len() - 1)];
        self.failures += 1;
        match req {
            Req::Info | Req::Settings | Req::Config => ctx.timer(T_START, wait),
            _ => ctx.timer(T_POLL, wait),
        }
    }

    fn open_ws(&mut self, ctx: &mut Ctx) {
        if self.generation == Some(Gen::Two) && !self.ws_open {
            ctx.websocket(WS, &format!("ws://{}/rpc", self.host), Vec::new(), None);
        }
    }

    fn ws_message(&mut self, text: &str, ctx: &mut Ctx) {
        let Ok(j) = serde_json::from_str::<Json>(text) else {
            return;
        };
        let status = match j["method"].as_str() {
            Some("NotifyStatus" | "NotifyFullStatus") => &j["params"],
            // The answer to our Shelly.GetStatus.
            None if j["id"] == 1 => &j["result"],
            _ => return,
        };
        self.publish(&model::gen2(status), ctx);
    }

    fn publish(&mut self, readings: &[Reading], ctx: &mut Ctx) {
        for r in readings {
            if let Some(ch) = r.channel {
                self.channels.entry(kind_of(r.what)).or_default().insert(ch);
            }
        }
        for r in readings {
            if !self.known.contains(&r.key) {
                let desc = self.describe(r);
                ctx.add_entity(desc);
                self.known.insert(r.key.clone());
            }
            match &r.value {
                Val::On(on) => ctx.set_on(&r.key, Some(*on)),
                Val::Num(n) => ctx.set_number(&r.key, Some(*n)),
            }
        }
    }

    fn describe(&self, r: &Reading) -> EntityDesc {
        let base = self
            .device
            .as_ref()
            .map_or_else(|| "Shelly".to_string(), |d| d.name.clone());
        // The channel's own name, else a number when there are several, else the device's.
        let component = r.key.split(':').take(2).collect::<Vec<_>>().join(":");
        let several = self
            .channels
            .get(kind_of(r.what))
            .is_some_and(|s| s.len() > 1);
        let owner = match (self.channel_names.get(&component), r.channel) {
            (Some(n), _) => n.clone(),
            (None, Some(ch)) if several => format!("{base} {}", ch + 1),
            _ => base,
        };
        let named = |what: &str| format!("{owner} {what}");
        let mut e = match r.what {
            What::Relay => switch(&r.key, &owner),
            What::Power => sensor(&r.key, &named("power"))
                .device_class("power")
                .unit("W")
                .state_class(StateClass::Measurement)
                .precision(1),
            What::Energy => sensor(&r.key, &named("energy"))
                .device_class("energy")
                .unit("kWh")
                .state_class(StateClass::TotalIncreasing)
                .precision(3),
            What::Voltage => sensor(&r.key, &named("voltage"))
                .device_class("voltage")
                .unit("V")
                .state_class(StateClass::Measurement)
                .precision(1),
            What::Current => sensor(&r.key, &named("current"))
                .device_class("current")
                .unit("A")
                .state_class(StateClass::Measurement)
                .precision(2),
            What::DeviceTemperature => sensor(&r.key, &named("device temperature"))
                .device_class("temperature")
                .unit("°C")
                .state_class(StateClass::Measurement)
                .precision(1)
                .diagnostic(),
            What::Temperature => sensor(&r.key, &named("temperature"))
                .device_class("temperature")
                .unit("°C")
                .state_class(StateClass::Measurement)
                .precision(1),
            What::Humidity => sensor(&r.key, &named("humidity"))
                .device_class("humidity")
                .unit("%")
                .state_class(StateClass::Measurement)
                .precision(0),
            What::Input => binary_sensor(&r.key, &named("input"), None),
            What::Update => {
                binary_sensor(&r.key, &named("firmware update"), Some("update")).diagnostic()
            }
            What::Signal => sensor(&r.key, &named("Wi-Fi signal"))
                .device_class("signal_strength")
                .unit("dBm")
                .state_class(StateClass::Measurement)
                .precision(0)
                .diagnostic(),
        };
        if let Some(d) = &self.device {
            e = e.device(d.clone());
        }
        e
    }

    fn command(&mut self, entity: &str, command: Command, ctx: &mut Ctx) {
        let on = match command {
            Command::TurnOn { .. } => true,
            Command::TurnOff { .. } => false,
            other => {
                ctx.warn(format!(
                    "{entity} can only be turned on or off, not {other:?}"
                ));
                return;
            }
        };
        let Some(ch) = entity
            .strip_prefix("switch:")
            .and_then(|n| n.parse::<u32>().ok())
        else {
            ctx.warn(format!("{entity} cannot be switched"));
            return;
        };
        let path = match self.generation {
            Some(Gen::Two) => format!("/rpc/Switch.Set?id={ch}&on={on}"),
            _ => format!("/relay/{ch}?turn={}", if on { "on" } else { "off" }),
        };
        self.request(
            Req::Set {
                key: entity.to_string(),
                on,
            },
            &path,
            ctx,
        );
    }
}

/// Which channels share a numbering: a relay and its meter are one channel.
fn kind_of(w: What) -> &'static str {
    match w {
        What::Relay | What::Power | What::Energy | What::Voltage | What::Current => "out",
        What::Input => "input",
        What::Temperature => "temperature",
        What::Humidity => "humidity",
        What::DeviceTemperature | What::Update | What::Signal => "device",
    }
}

fn base64(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

enbygg_plugin::export!(Shelly);
