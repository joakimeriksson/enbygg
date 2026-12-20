//! Phone notifications through [ntfy](https://ntfy.sh): a free app for Android and iPhone, and a
//! server you can use as it is (ntfy.sh) or run yourself.
//!
//! ```toml
//! [[plugin]]
//! use = "ntfy"
//! # name = "phone"            # the notifier: notify.phone, `notify phone "…"` in rules
//! # topic = "…"               # made up for you on first start if left out
//! # host = "ntfy.sh"          # your own server instead
//! # port = 443
//! # http = true               # plain http, for a server on your own network
//! # token = "tk_…"            # an access token, if your server needs one
//! ```
//!
//! Without a `topic`, the plugin makes up a long random one on first start, keeps it, and logs
//! the address to subscribe to in the ntfy app. Anyone who knows a topic on ntfy.sh can read it,
//! which is why it is long and random; set `topic` yourself to share one between servers.
//!
//! Each message is sent as JSON. In `data`: `priority` (`min`, `low`, `default`, `high`,
//! `urgent`, or 1 to 5; urgent rings even when the phone is silenced), `tags` (emoji names, a
//! list or comma-separated), `click` (a link to open). A message that cannot be delivered
//! (no network, the server busy) is tried again after 5 s, 30 s, 2 min and 10 min.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use enbygg_plugin::entity::{Command, EntityDesc, Kind};
use enbygg_plugin::{Ctx, Event, HttpRequest, Json, Manifest, Plugin, Tls, config_str};
use serde_json::json;

/// Waits before each retry of a message that could not be delivered.
const RETRY_MS: [u64; 4] = [5_000, 30_000, 120_000, 600_000];
const KEY: &str = "notify";

#[derive(Default)]
pub struct Ntfy {
    url: String,
    secure: bool,
    topic: String,
    token: Option<String>,
    /// Messages on their way, by request id (also their retry timer id).
    pending: BTreeMap<u32, Pending>,
    next: u32,
}

struct Pending {
    body: Json,
    attempt: usize,
}

impl Plugin for Ntfy {
    fn manifest() -> Manifest {
        Manifest::new("ntfy", "ntfy notifications", env!("CARGO_PKG_VERSION"))
            .description("Phone notifications through ntfy.sh or your own ntfy server")
            .network("{host=ntfy.sh}:{port=443}")
            .network("{host=ntfy.sh}:80")
            .domains(&["notify"])
            .config(
                "name",
                false,
                "the notifier's name (default phone: notify.phone)",
            )
            .config(
                "topic",
                false,
                "the ntfy topic (made up on first start if left out)",
            )
            .config("host", false, "the ntfy server (default ntfy.sh)")
            .config("port", false, "its port (default 443, or 80 with http)")
            .config(
                "http",
                false,
                "true for plain http, for a server on your own network",
            )
            .config("token", false, "an access token, if the server needs one")
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        match event {
            Event::Start { config, stored } => self.start(&config, stored.as_ref(), ctx),
            Event::Command {
                command:
                    Command::SendMessage {
                        message,
                        title,
                        data,
                    },
                ..
            } => {
                let body = self.body(&message, title.as_deref(), &data);
                self.next = self.next.wrapping_add(1).max(1);
                let id = self.next;
                self.pending.insert(id, Pending { body, attempt: 0 });
                self.send(id, ctx);
            }
            Event::Command { command, .. } => {
                ctx.warn(format!(
                    "a notifier can only send messages, not {command:?}"
                ));
            }
            Event::Response { request, result } => {
                let Some(p) = self.pending.get(&request) else {
                    return;
                };
                let failure = match result {
                    Ok(r) if r.ok() => None,
                    // Wrong topic or token: trying again will not help.
                    Ok(r) if (400..500).contains(&r.status) && r.status != 429 => {
                        let why = r
                            .json()
                            .and_then(|j| j["error"].as_str().map(str::to_string));
                        ctx.warn(format!(
                            "ntfy refused a message ({}{}); check the topic and token",
                            r.status,
                            why.map(|w| format!(": {w}")).unwrap_or_default()
                        ));
                        self.pending.remove(&request);
                        return;
                    }
                    Ok(r) => Some(format!("the server answered {}", r.status)),
                    Err(e) => Some(e.message),
                };
                match failure {
                    None => {
                        self.pending.remove(&request);
                    }
                    Some(why) => match RETRY_MS.get(p.attempt) {
                        Some(&wait) => {
                            ctx.warn(format!(
                                "could not deliver a message ({why}); trying again in {} s",
                                wait / 1000
                            ));
                            ctx.timer(request, wait);
                        }
                        None => {
                            ctx.warn(format!(
                                "gave up on a message after {} tries: {why}",
                                p.attempt + 1
                            ));
                            self.pending.remove(&request);
                        }
                    },
                }
            }
            Event::Timer { id } => {
                if let Some(p) = self.pending.get_mut(&id) {
                    p.attempt += 1;
                    self.send(id, ctx);
                }
            }
            _ => {}
        }
    }
}

impl Ntfy {
    fn start(&mut self, config: &Json, stored: Option<&Json>, ctx: &mut Ctx) {
        self.secure = !matches!(config.get("http"), Some(Json::Bool(true)))
            && config_str(config, "http").as_deref() != Some("true");
        let host = config_str(config, "host").unwrap_or_else(|| "ntfy.sh".into());
        let port = config_str(config, "port")
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(if self.secure { 443 } else { 80 });
        let default_port = if self.secure { 443 } else { 80 };
        self.url = format!(
            "{}://{host}{}/",
            if self.secure { "https" } else { "http" },
            if port == default_port {
                String::new()
            } else {
                format!(":{port}")
            }
        );
        self.token = config_str(config, "token");
        let made_up = stored.and_then(|s| s["topic"].as_str()).map(str::to_string);
        self.topic = match config_str(config, "topic") {
            Some(t) => t,
            None => match made_up {
                Some(t) => t,
                None => {
                    let t = random_topic(ctx);
                    ctx.store(json!({ "topic": t }));
                    t
                }
            },
        };
        let name = config_str(config, "name").unwrap_or_else(|| "phone".into());
        ctx.add_entity(EntityDesc::new(KEY, &name, Kind::Notify).icon("mdi:cellphone-message"));
        ctx.info(format!(
            "sending to {}{}: subscribe to it in the ntfy app to get the messages",
            self.url, self.topic
        ));
    }

    fn body(&self, message: &str, title: Option<&str>, data: &Json) -> Json {
        let mut b = json!({ "topic": self.topic, "message": message });
        if let Some(t) = title {
            b["title"] = json!(t);
        }
        if let Some(p) = data.get("priority").and_then(priority) {
            b["priority"] = json!(p);
        }
        let tags: Vec<String> = match data.get("tags") {
            Some(Json::Array(a)) => a
                .iter()
                .filter_map(|t| t.as_str().map(str::to_string))
                .collect(),
            Some(Json::String(s)) => s
                .split(',')
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        if !tags.is_empty() {
            b["tags"] = json!(tags);
        }
        if let Some(c) = data.get("click").and_then(Json::as_str) {
            b["click"] = json!(c);
        }
        b
    }

    fn send(&mut self, id: u32, ctx: &mut Ctx) {
        let Some(p) = self.pending.get(&id) else {
            return;
        };
        let mut req = HttpRequest::new("POST", &self.url).json(&p.body);
        if let Some(t) = &self.token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        if self.secure {
            req = req.tls(Tls::public());
        }
        ctx.http(id, req);
    }
}

/// ntfy's priority, 1 to 5, from a word or a number.
fn priority(v: &Json) -> Option<u8> {
    match v {
        Json::Number(n) => n.as_u64().filter(|p| (1..=5).contains(p)).map(|p| p as u8),
        Json::String(s) => match s.to_ascii_lowercase().as_str() {
            "min" | "1" => Some(1),
            "low" | "2" => Some(2),
            "default" | "normal" | "3" => Some(3),
            "high" | "4" => Some(4),
            "urgent" | "max" | "5" => Some(5),
            _ => None,
        },
        _ => None,
    }
}

/// A topic nobody will guess: `enbygg-` and 22 random letters and digits (about 113 bits).
fn random_topic(ctx: &Ctx) -> String {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut buf = [0u8; 22];
    ctx.random(&mut buf);
    let s: String = buf
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(*b) % ALPHABET.len()]))
        .collect();
    format!("enbygg-{s}")
}

enbygg_plugin::export!(Ntfy);
