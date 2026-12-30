//! The enbygg plugin SDK.
//!
//! A plugin is a state machine: the host hands it an [`Event`] (started, bytes arrived, an HTTP
//! reply, a timer fired, a user command, a service call), and the plugin answers by queueing
//! [`Action`]s on the [`Ctx`] (add an entity, publish a state, open a connection, send bytes, set
//! a timer, reply to a call). The plugin never does I/O itself. That one design choice buys three
//! things:
//!
//! - **The same code runs everywhere.** Compiled into enbygg, compiled to WebAssembly and run
//!   sandboxed, or driven by a test, with no changes.
//! - **The host stays in control.** Every connection is checked against the plugin's
//!   [`Manifest`], and the host owns sockets, TLS, timeouts and reconnect hygiene.
//! - **Plugins are easy to test.** Feed events, look at actions: no network, no clock, no
//!   async runtime ([`testing::Harness`]).
//!
//! ```
//! use enbygg_plugin::{Ctx, Event, Manifest, Plugin, entity};
//!
//! #[derive(Default)]
//! struct Hello;
//!
//! impl Plugin for Hello {
//!     fn manifest() -> Manifest {
//!         Manifest::new("hello", "Hello", "0.1.0")
//!     }
//!
//!     fn handle(&mut self, event: Event, ctx: &mut Ctx) {
//!         if let Event::Start { .. } = event {
//!             ctx.add_entity(entity::sensor("answer", "The answer"));
//!             ctx.set_number("answer", Some(42.0));
//!         }
//!     }
//! }
//! // For WebAssembly, also: enbygg_plugin::export!(Hello);
//! ```

pub mod entity;
pub mod testing;
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub mod wasm;

use serde::{Deserialize, Serialize};
pub use serde_json::Value as Json;

pub use entity::{Command, EntityDesc, EntityState, Kind, StateClass};

/// Bumped when the host/plugin contract changes incompatibly.
pub const ABI_VERSION: u32 = 1;

/// What a plugin is and what it may do. The host enforces it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// Short machine name, e.g. `p1` or `dirigera`. Entities get it as their platform.
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    /// Where the plugin may connect, as `host:port` patterns. `{key}` is replaced by that key of
    /// the instance's config (`{key=default}` when it may be left out), and `*` matches
    /// anything: `"{host}:8443"`, `"{host}:{port=1883}"`.
    #[serde(default)]
    pub network: Vec<String>,
    /// Serial ports it may open, as patterns filled from the config like `network`: `"{serial}"`
    /// allows exactly the device the user put in `serial`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub serial: Vec<String>,
    /// Entity domains it may create (`light`, `sensor`, …). Empty means none.
    #[serde(default)]
    pub domains: Vec<String>,
    /// The instance config keys it understands, for documentation and error messages.
    #[serde(default)]
    pub config: Vec<ConfigKey>,
    /// Services it offers, called as `<id>.<name>` (`modbus.scan`). A call arrives as
    /// [`Event::Call`] and is answered with [`Ctx::reply`].
    #[serde(default)]
    pub services: Vec<ServiceDesc>,
}

impl Manifest {
    pub fn new(id: &str, name: &str, version: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version: version.into(),
            description: String::new(),
            network: Vec::new(),
            serial: Vec::new(),
            domains: Vec::new(),
            config: Vec::new(),
            services: Vec::new(),
        }
    }

    pub fn description(mut self, text: &str) -> Self {
        self.description = text.into();
        self
    }

    pub fn network(mut self, pattern: &str) -> Self {
        self.network.push(pattern.into());
        self
    }

    /// A serial port the plugin may open with [`Ctx::serial`], e.g. `"{serial}"`.
    pub fn serial(mut self, pattern: &str) -> Self {
        self.serial.push(pattern.into());
        self
    }

    pub fn domains(mut self, domains: &[&str]) -> Self {
        self.domains = domains.iter().map(|d| d.to_string()).collect();
        self
    }

    pub fn config(mut self, key: &str, required: bool, help: &str) -> Self {
        self.config.push(ConfigKey {
            key: key.into(),
            required,
            help: help.into(),
        });
        self
    }

    /// Offer a service, `<id>.<name>`. `fields` are `(name, required, help)`. The host adds an
    /// `instance` field for choosing among several instances of the plugin.
    pub fn service(mut self, name: &str, description: &str, fields: &[(&str, bool, &str)]) -> Self {
        self.services.push(ServiceDesc {
            name: name.into(),
            description: description.into(),
            fields: fields
                .iter()
                .map(|(key, required, help)| ConfigKey {
                    key: (*key).into(),
                    required: *required,
                    help: (*help).into(),
                })
                .collect(),
        });
        self
    }
}

/// A service a plugin offers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceDesc {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub fields: Vec<ConfigKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigKey {
    pub key: String,
    pub required: bool,
    pub help: String,
}

/// A plugin. `Default` builds a fresh, not yet started instance.
pub trait Plugin: Default + 'static {
    fn manifest() -> Manifest;
    fn handle(&mut self, event: Event, ctx: &mut Ctx);
}

/// Something that happened, delivered to [`Plugin::handle`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The first event. `config` is the instance's section of `enbygg.toml`; `stored` is what
    /// the plugin last saved with [`Ctx::store`] (tokens, pairing), if anything.
    Start { config: Json, stored: Option<Json> },
    /// A timer set with [`Ctx::timer`] fired.
    Timer { id: u32 },
    /// The user (or a rule) commanded one of the plugin's entities.
    Command { entity: String, command: Command },
    /// A connection opened by [`Ctx::connect`], [`Ctx::serial`] or [`Ctx::websocket`] is up. `certificate` is the
    /// SHA-256 of the server's TLS certificate, hex, when TLS is used.
    Connected {
        conn: u32,
        certificate: Option<String>,
    },
    /// Bytes arrived on a TCP connection or a serial port.
    Received {
        conn: u32,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    /// A text message arrived on a WebSocket.
    Message { conn: u32, text: String },
    /// A connection closed. `error` is `None` when the peer closed it cleanly.
    Closed { conn: u32, error: Option<NetError> },
    /// The reply to [`Ctx::http`].
    Response {
        request: u32,
        result: Result<Response, NetError>,
    },
    /// Someone called one of the plugin's [`Manifest::services`]. Answer it with
    /// [`Ctx::reply`] and the same `call`, now or after later events; a call left unanswered
    /// times out for the caller.
    Call {
        call: u32,
        service: String,
        data: Json,
    },
}

/// An HTTP reply.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub status: u16,
    pub body: String,
    /// SHA-256 of the server's TLS certificate, hex, when TLS is used.
    pub certificate: Option<String>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn json(&self) -> Option<Json> {
        serde_json::from_str(&self.body).ok()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetError {
    pub kind: ErrorKind,
    pub message: String,
    /// The HTTP status, when a WebSocket handshake was refused.
    #[serde(default)]
    pub status: Option<u16>,
}

impl NetError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            status: None,
        }
    }
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The manifest does not allow this destination.
    NotPermitted,
    /// The server's certificate is not the pinned one.
    CertificateMismatch,
    Timeout,
    /// Anything else on the network: refused, reset, DNS, TLS.
    Io,
}

/// TLS settings. Devices on the LAN use self-signed certificates, which are pinned on first
/// use; public servers (ntfy.sh) are checked against the public certificate authorities.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Tls {
    /// SHA-256 of the certificate to accept, hex. `None` accepts any certificate once and
    /// reports it (in [`Event::Connected`] / [`Response::certificate`]) so the plugin can pin
    /// it from then on. Ignored when `public` is set.
    pub pin: Option<String>,
    /// Check the certificate the way a browser does: issued by a public certificate authority
    /// (Mozilla's list) for the host name.
    #[serde(default)]
    pub public: bool,
}

impl Tls {
    pub fn pinned(pin: Option<&str>) -> Self {
        Self {
            pin: pin.map(str::to_string),
            public: false,
        }
    }

    /// A public server, checked against the public certificate authorities.
    pub fn public() -> Self {
        Self {
            pin: None,
            public: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HttpRequest {
    pub method: String,
    /// `http://` or `https://`.
    pub url: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: Option<String>,
    /// Required for `https://`.
    #[serde(default)]
    pub tls: Option<Tls>,
}

impl HttpRequest {
    pub fn new(method: &str, url: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            url: url.into(),
            headers: Vec::new(),
            body: None,
            tls: None,
        }
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn json(self, body: &Json) -> Self {
        let mut r = self.header("content-type", "application/json");
        r.body = Some(body.to_string());
        r
    }

    pub fn form(self, pairs: &[(&str, &str)]) -> Self {
        let mut r = self.header("content-type", "application/x-www-form-urlencoded");
        r.body = Some(form_encode(pairs));
        r
    }

    pub fn tls(mut self, tls: Tls) -> Self {
        self.tls = Some(tls);
        self
    }
}

/// `application/x-www-form-urlencoded`.
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    let enc = |s: &str| {
        let mut out = String::new();
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(char::from(b))
                }
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    };
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

/// What a plugin asks the host to do. Queued with the [`Ctx`] methods.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Action {
    AddEntity {
        entity: EntityDesc,
    },
    Update {
        entity: String,
        state: EntityState,
    },
    /// Mark one entity, or with `None` every entity of the plugin, unavailable. Publishing a
    /// state makes it available again.
    Unavailable {
        entity: Option<String>,
    },
    /// Remove an entity for good: its state and its registry entry go too. (To change an
    /// entity's kind, remove it and add it again.)
    RemoveEntity {
        entity: String,
    },
    /// Every entity this run has is added: the host removes those an earlier run (before a
    /// config change) added and this one didn't. Plugins that find entities over time, and
    /// can't know they have them all, don't send it.
    EntitiesDone,
    Connect {
        conn: u32,
        host: String,
        port: u16,
        tls: Option<Tls>,
    },
    /// Open a serial port: 8 data bits, no parity, 1 stop bit, no flow control. Bytes flow as on
    /// a TCP connection (`Send`, `Received`, `Closed`).
    Serial {
        conn: u32,
        path: String,
        baud: u32,
    },
    Send {
        conn: u32,
        #[serde(with = "b64")]
        data: Vec<u8>,
    },
    WebSocket {
        conn: u32,
        url: String,
        headers: Vec<(String, String)>,
        tls: Option<Tls>,
    },
    WsSend {
        conn: u32,
        text: String,
    },
    Close {
        conn: u32,
    },
    Http {
        request: u32,
        http: HttpRequest,
    },
    Timer {
        id: u32,
        after_ms: u64,
    },
    CancelTimer {
        id: u32,
    },
    /// Persist this document for the instance; it comes back in [`Event::Start`].
    Store {
        data: Json,
    },
    Log {
        level: Level,
        message: String,
    },
    /// Something the user must do (press a button, fix the config).
    Notify {
        message: String,
    },
    /// The instance cannot run (bad config, certificate changed). The host stops it instead of
    /// restarting it.
    Fail {
        message: String,
    },
    /// The answer to [`Event::Call`]: data for the caller, or what went wrong.
    Reply {
        call: u32,
        result: Result<Json, String>,
    },
}

/// What the plugin gets in each [`Plugin::handle`] call: the time, and where to queue actions.
#[derive(Debug, Default)]
pub struct Ctx {
    now_ms: i64,
    actions: Vec<Action>,
}

impl Ctx {
    pub fn new(now_ms: i64) -> Self {
        Self {
            now_ms,
            actions: Vec::new(),
        }
    }

    /// Milliseconds since the Unix epoch, as the host saw it when delivering the event.
    pub fn now_ms(&self) -> i64 {
        self.now_ms
    }

    /// Fill `buf` with cryptographically secure random bytes from the host.
    pub fn random(&self, buf: &mut [u8]) {
        #[cfg(target_arch = "wasm32")]
        wasm::fill_random(buf);
        #[cfg(not(target_arch = "wasm32"))]
        if getrandom::fill(buf).is_err() {
            // No OS randomness is not survivable for pairing secrets: make it loud.
            panic!("no system randomness available");
        }
    }

    pub fn take_actions(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.actions)
    }

    pub fn actions(&self) -> &[Action] {
        &self.actions
    }

    pub fn push(&mut self, action: Action) {
        self.actions.push(action);
    }

    // Entities.

    pub fn add_entity(&mut self, entity: EntityDesc) {
        self.push(Action::AddEntity { entity });
    }

    pub fn update(&mut self, entity: &str, state: EntityState) {
        self.push(Action::Update {
            entity: entity.into(),
            state,
        });
    }

    /// Publish a sensor's number; `None` is `unknown`.
    pub fn set_number(&mut self, entity: &str, value: Option<f64>) {
        self.update(entity, EntityState::Number { value });
    }

    /// Publish a switch's or binary sensor's state; `None` is `unknown`.
    pub fn set_on(&mut self, entity: &str, on: Option<bool>) {
        self.update(entity, EntityState::On { on });
    }

    pub fn set_text(&mut self, entity: &str, value: Option<String>) {
        self.update(entity, EntityState::Text { value });
    }

    pub fn unavailable(&mut self, entity: &str) {
        self.push(Action::Unavailable {
            entity: Some(entity.into()),
        });
    }

    /// Remove an entity for good (the device was deleted), with its saved settings.
    /// Say every entity of this run is added; see [`Action::EntitiesDone`].
    pub fn entities_done(&mut self) {
        self.push(Action::EntitiesDone);
    }

    pub fn remove_entity(&mut self, entity: &str) {
        self.push(Action::RemoveEntity {
            entity: entity.into(),
        });
    }

    pub fn all_unavailable(&mut self) {
        self.push(Action::Unavailable { entity: None });
    }

    // Network. Connection and request ids are chosen by the plugin.

    pub fn connect(&mut self, conn: u32, host: &str, port: u16, tls: Option<Tls>) {
        self.push(Action::Connect {
            conn,
            host: host.into(),
            port,
            tls,
        });
    }

    /// Open a serial port (8N1, no flow control), allowed by the manifest's `serial` patterns. It
    /// then works like a TCP connection: [`Event::Connected`], [`Ctx::send`],
    /// [`Event::Received`], [`Event::Closed`].
    pub fn serial(&mut self, conn: u32, path: &str, baud: u32) {
        self.push(Action::Serial {
            conn,
            path: path.into(),
            baud,
        });
    }

    pub fn send(&mut self, conn: u32, data: impl Into<Vec<u8>>) {
        self.push(Action::Send {
            conn,
            data: data.into(),
        });
    }

    pub fn websocket(
        &mut self,
        conn: u32,
        url: &str,
        headers: Vec<(String, String)>,
        tls: Option<Tls>,
    ) {
        self.push(Action::WebSocket {
            conn,
            url: url.into(),
            headers,
            tls,
        });
    }

    pub fn ws_send(&mut self, conn: u32, text: impl Into<String>) {
        self.push(Action::WsSend {
            conn,
            text: text.into(),
        });
    }

    /// Close a connection. No [`Event::Closed`] follows for it.
    pub fn close(&mut self, conn: u32) {
        self.push(Action::Close { conn });
    }

    pub fn http(&mut self, request: u32, http: HttpRequest) {
        self.push(Action::Http { request, http });
    }

    // Time and storage.

    /// Fire [`Event::Timer`] with `id` after `after_ms`. Setting a timer with an id that is
    /// already pending replaces it.
    pub fn timer(&mut self, id: u32, after_ms: u64) {
        self.push(Action::Timer { id, after_ms });
    }

    pub fn cancel_timer(&mut self, id: u32) {
        self.push(Action::CancelTimer { id });
    }

    pub fn store(&mut self, data: Json) {
        self.push(Action::Store { data });
    }

    // Talking to people.

    pub fn log(&mut self, level: Level, message: impl Into<String>) {
        self.push(Action::Log {
            level,
            message: message.into(),
        });
    }

    pub fn debug(&mut self, message: impl Into<String>) {
        self.log(Level::Debug, message);
    }

    pub fn info(&mut self, message: impl Into<String>) {
        self.log(Level::Info, message);
    }

    pub fn warn(&mut self, message: impl Into<String>) {
        self.log(Level::Warn, message);
    }

    pub fn error(&mut self, message: impl Into<String>) {
        self.log(Level::Error, message);
    }

    pub fn notify(&mut self, message: impl Into<String>) {
        self.push(Action::Notify {
            message: message.into(),
        });
    }

    pub fn fail(&mut self, message: impl Into<String>) {
        self.push(Action::Fail {
            message: message.into(),
        });
    }

    /// Answer a service call.
    pub fn reply(&mut self, call: u32, result: Result<Json, String>) {
        self.push(Action::Reply { call, result });
    }
}

/// What the host sends to a WebAssembly plugin per call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub now_ms: i64,
    pub event: Event,
}

/// Run one event through a plugin: the whole host contract in one function.
pub fn dispatch<P: Plugin>(plugin: &mut P, now_ms: i64, event: Event) -> Vec<Action> {
    let mut ctx = Ctx::new(now_ms);
    plugin.handle(event, &mut ctx);
    ctx.take_actions()
}

/// A config value as a string (strings as is, numbers printed), for `{key}` substitution.
pub fn config_str(config: &Json, key: &str) -> Option<String> {
    match config.get(key)? {
        Json::String(s) => Some(s.clone()),
        Json::Number(n) => Some(n.to_string()),
        Json::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Export a [`Plugin`] from a WebAssembly module. Put it at the root of the plugin crate,
/// which needs `crate-type = ["cdylib", "rlib"]`. It does nothing on other targets.
#[macro_export]
macro_rules! export {
    ($plugin:ty) => {
        #[cfg(target_arch = "wasm32")]
        #[doc(hidden)]
        #[allow(unsafe_code)]
        pub mod __enbygg_export {
            use super::*;

            ::std::thread_local! {
                static PLUGIN: ::core::cell::RefCell<::core::option::Option<$plugin>> =
                    const { ::core::cell::RefCell::new(::core::option::Option::None) };
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn enbygg_abi() -> u32 {
                $crate::ABI_VERSION
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn enbygg_alloc(len: u32) -> u32 {
                $crate::wasm::alloc(len)
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn enbygg_free(ptr: u32, len: u32) {
                // SAFETY: the host frees each buffer it got once.
                unsafe { $crate::wasm::free(ptr, len) }
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn enbygg_manifest() -> u64 {
                $crate::wasm::manifest::<$plugin>()
            }

            #[unsafe(no_mangle)]
            pub extern "C" fn enbygg_handle(ptr: u32, len: u32) -> u64 {
                // SAFETY: the host passes a buffer it got from `enbygg_alloc` and filled.
                PLUGIN.with(|p| unsafe { $crate::wasm::handle::<$plugin>(p, ptr, len) })
            }
        }
    };
}

/// Bytes as base64 in JSON.
mod b64 {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_format_is_stable_json() {
        let ev = Event::Received {
            conn: 1,
            data: b"hi\r\n".to_vec(),
        };
        let text = serde_json::to_string(&ev).unwrap_or_default();
        assert_eq!(text, r#"{"type":"received","conn":1,"data":"aGkNCg=="}"#);
        assert_eq!(serde_json::from_str::<Event>(&text).ok(), Some(ev));

        let a = Action::Update {
            entity: "power".into(),
            state: EntityState::Number { value: Some(1.5) },
        };
        assert_eq!(
            serde_json::to_value(&a).unwrap_or_default(),
            json!({"type": "update", "entity": "power", "state": {"type": "number", "value": 1.5}})
        );
        let r = Event::Response {
            request: 7,
            result: Err(NetError::new(ErrorKind::Timeout, "slow")),
        };
        let back: Event =
            serde_json::from_value(serde_json::to_value(&r).unwrap_or_default()).unwrap();
        assert_eq!(back, r);
    }

    #[test]
    fn service_calls_and_replies_are_json() {
        let m = Manifest::new("modbus", "Modbus", "1").service(
            "scan",
            "Read a range",
            &[("first", false, "first address")],
        );
        let back: Manifest =
            serde_json::from_value(serde_json::to_value(&m).unwrap_or_default()).unwrap();
        assert_eq!(back.services[0].fields[0].key, "first");
        // Manifests from before services still read.
        let old: Manifest =
            serde_json::from_value(json!({"id": "p1", "name": "P1", "version": "1"})).unwrap();
        assert!(old.services.is_empty());

        let call = Event::Call {
            call: 3,
            service: "scan".into(),
            data: json!({"first": 0}),
        };
        assert_eq!(
            serde_json::to_value(&call).unwrap_or_default(),
            json!({"type": "call", "call": 3, "service": "scan", "data": {"first": 0}})
        );
        let reply = Action::Reply {
            call: 3,
            result: Err("busy".into()),
        };
        assert_eq!(
            serde_json::to_value(&reply).unwrap_or_default(),
            json!({"type": "reply", "call": 3, "result": {"Err": "busy"}})
        );
    }

    #[test]
    fn forms_encode() {
        assert_eq!(
            form_encode(&[("a b", "x&y"), ("k", "~ok")]),
            "a+b=x%26y&k=~ok"
        );
    }
}
