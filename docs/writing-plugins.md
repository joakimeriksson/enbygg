# Writing a plugin

A plugin connects enbygg to one kind of device or service. This guide builds a complete one, for
a made-up ACME smart plug, and covers everything a plugin in this repo needs. The code below is
tested: it compiles, its tests pass, and it builds to a 380 KB WebAssembly file.

Before writing one, check whether you need it:

- **Zigbee devices** already work through `zigbee2mqtt`.
- **Devices that announce themselves over MQTT** (Tasmota, ESPHome with MQTT, many bridges) work
  through `mqtt`.
- **Modbus devices** need a profile for `modbus`, not a plugin of their own.

## How a plugin works

A plugin is a **state machine that does no I/O**. enbygg hands it events, and it answers with
actions:

```
            events: Start, Timer, Command, Connected, Received, Message, Closed, Response
  host  ───────────────────────────────────────────────────────────────▶  plugin
        ◀───────────────────────────────────────────────────────────────
            actions: add_entity, update, http, connect, websocket, timer, store, log, fail …
```

The host (`enbygg-plugin-host`) does all the work with side effects: the network, timers, saving
data, registering entities, restarting a plugin that crashes. That has three consequences:

- **The same code runs three ways:** built into the binary, sandboxed as WebAssembly, and in
  tests with a fake clock and no network.
- **A plugin can only reach what its manifest declares.** A request to any other host is refused
  with `not_permitted`.
- **A plugin never builds Home Assistant JSON.** It describes typed entities (a switch, a
  sensor with a unit); the kernel turns them into HA's states and attributes.

So a plugin must not use `std::net`, `std::fs`, threads, `tokio` or the system clock. Use
`ctx.now_ms()` for the time and `ctx.random()` for random bytes. `scripts/check-architecture.py`
fails if a plugin's dependencies include an async runtime or a network stack.

## 1. The crate

A plugin lives in `plugins/<name>/` and is named `enbygg-plugin-<name>`:

```toml
# plugins/acme/Cargo.toml
[package]
name = "enbygg-plugin-acme"
description = "enbygg plugin: ACME smart plugs over their local HTTP API"
version.workspace = true
edition.workspace = true
license.workspace = true
rust-version.workspace = true

[lib]
crate-type = ["rlib", "cdylib"]   # rlib: built in; cdylib: WebAssembly

[dependencies]
enbygg-plugin.workspace = true
serde_json.workspace = true

# The WebAssembly export glue needs `unsafe`, so "deny" rather than the workspace's "forbid".
[lints.rust]
unsafe_code = "deny"

[lints.clippy]
unwrap_used = "deny"
```

A plugin may also use the protocol crates `enbygg-mqtt` and `enbygg-modbus`, which do no I/O
either. It may not depend on `enbygg-core` or any other enbygg crate.

## 2. The plugin

```rust
//! ACME smart plugs over their local HTTP API.
//!
//! ```toml
//! [[plugin]]
//! use = "acme"
//! host = "192.168.1.40"
//! # poll = 10          # seconds between readings
//! ```

#[cfg(test)]
mod tests;

use enbygg_plugin::entity::{self, Command, DeviceDesc, StateClass};
use enbygg_plugin::{Ctx, Event, HttpRequest, Manifest, Plugin, config_str};

const POLL: u32 = 1; // timer id
const READ: u32 = 1; // request ids
const SWITCH: u32 = 2;

#[derive(Default)]
pub struct Acme {
    base: String,
    poll_ms: u64,
    added: bool,
    online: bool,
}

impl Plugin for Acme {
    fn manifest() -> Manifest {
        Manifest::new("acme", "ACME plugs", env!("CARGO_PKG_VERSION"))
            .description("ACME smart plugs over their local HTTP API")
            .network("{host}:80")
            .domains(&["switch", "sensor"])
            .config("host", true, "the plug's address")
            .config("poll", false, "seconds between readings (default 10)")
    }

    fn handle(&mut self, event: Event, ctx: &mut Ctx) {
        match event {
            Event::Start { config, .. } => {
                let Some(host) = config_str(&config, "host") else {
                    return ctx.fail("set `host` to the plug's address");
                };
                self.base = format!("http://{host}");
                let secs = config_str(&config, "poll").and_then(|s| s.parse().ok()).unwrap_or(10);
                self.poll_ms = 1000 * u64::max(secs, 1);
                self.read(ctx);
            }
            Event::Timer { id: POLL } => self.read(ctx),
            Event::Command { entity, command } if entity == "relay" => {
                let on = matches!(command, Command::TurnOn { .. });
                let url = format!("{}/set?on={on}", self.base);
                ctx.http(SWITCH, HttpRequest::new("GET", url));
            }
            Event::Response { request, result } => {
                let status = result.ok().filter(|r| r.ok()).and_then(|r| r.json());
                match status {
                    Some(s) => self.show(&s, ctx),
                    None if self.online => {
                        self.online = false;
                        ctx.all_unavailable();
                        ctx.warn("lost contact with the plug; trying again");
                    }
                    None => {}
                }
                if request == READ {
                    ctx.timer(POLL, self.poll_ms);
                }
            }
            _ => {}
        }
    }
}

impl Acme {
    fn read(&mut self, ctx: &mut Ctx) {
        ctx.http(READ, HttpRequest::new("GET", format!("{}/status", self.base)));
    }

    /// `{"on": true, "power": 12.5}`, from /status and from /set.
    fn show(&mut self, s: &serde_json::Value, ctx: &mut Ctx) {
        if !self.added {
            let device = DeviceDesc::new("plug", "ACME plug").manufacturer("ACME");
            ctx.add_entity(entity::switch("relay", "ACME plug").device(device.clone()));
            ctx.add_entity(
                entity::sensor("power", "ACME plug power")
                    .device_class("power")
                    .unit("W")
                    .state_class(StateClass::Measurement)
                    .device(device),
            );
            self.added = true;
        }
        if !self.online {
            self.online = true;
            ctx.info("in contact with the plug");
        }
        ctx.set_on("relay", s["on"].as_bool());
        ctx.set_number("power", s["power"].as_f64());
    }
}

enbygg_plugin::export!(Acme);
```

What to notice:

- **Entities are keyed by the plugin's own stable key** (`relay`, `power`). The host registers
  them as `(plugin, "<instance>:<key>")`, so entity ids, names and rooms the user gives them
  survive restarts. Never use something that changes, like an IP address, as a key.
- **Typed entities:** `entity::switch`, `sensor`, `binary_sensor`, `light`, `select`. Give
  sensors a `device_class`, a `unit` and a `state_class`; energy meters use
  `StateClass::TotalIncreasing` and `kWh`, so they work in the Energy dashboard.
- **Group entities by device** with `DeviceDesc`. The device's suggested room becomes an area.
- **Lost contact is normal.** Mark entities unavailable once, log one warning, keep retrying,
  and log when contact is back. Don't log every failed attempt.
- **Bad configuration is `ctx.fail`** with a message that says what to change. The host stops the
  instance and logs it.
- **Pairing tokens and certificates** go in `ctx.store(json)`; they come back in
  `Event::Start { stored, .. }`. The host saves them with mode 0600.
- **Self-signed TLS** (most hubs): pass `Tls::pinned(saved_fingerprint)`. With no fingerprint yet,
  the host accepts once and reports it in `Connected { certificate }` or `Response`; store it.
  A changed certificate is an error, never a silent accept.
- **Something the user must do** (press the button on the bridge) is `ctx.notify(..)`: it shows in
  the log and as an `enbygg_plugin_notice` event.

## 3. Tests

Every plugin tests itself with `testing::Harness`: feed it events, look at the actions and the
resulting entity states, move a fake clock. Use replies **recorded from a real device** where you
can, so the tests check the real format.

```rust
#![allow(clippy::unwrap_used)]

use enbygg_plugin::entity::{Command, EntityState};
use enbygg_plugin::testing::Harness;
use enbygg_plugin::{Action, ErrorKind, Event, NetError, Response};
use serde_json::json;

use crate::Acme;

fn reply(h: &mut Harness<Acme>, request: u32, body: &str) {
    h.send(Event::Response {
        request,
        result: Ok(Response { status: 200, body: body.into(), certificate: None }),
    });
}

#[test]
fn reads_the_plug_and_polls_again() {
    let mut h = Harness::<Acme>::new();
    h.start(json!({"host": "192.168.1.40"}));
    reply(&mut h, 1, r#"{"on": true, "power": 12.5}"#);
    assert_eq!(h.state("relay"), Some(&EntityState::On { on: Some(true) }));
    assert_eq!(h.number("power"), Some(12.5));
    assert!(h.actions.iter().any(|a| matches!(a, Action::Timer { id: 1, after_ms: 10_000 })));
}

#[test]
fn lost_contact_marks_everything_unavailable() {
    let mut h = Harness::<Acme>::new();
    h.start(json!({"host": "192.168.1.40"}));
    reply(&mut h, 1, r#"{"on": false, "power": 0}"#);
    h.send(Event::Response {
        request: 1,
        result: Err(NetError { kind: ErrorKind::Timeout, message: "timed out".into(), status: None }),
    });
    assert_eq!(h.state("power"), None);
    assert!(h.messages().iter().any(|m| m.contains("lost contact")));
}
```

Cover at least: the first reading, a command, losing and regaining contact, and a bad or missing
setting. If the device has a login or pairing step, test that too.

## 4. Register it

A plugin is found automatically by the workspace (`plugins/*`), by `scripts/build-plugins.sh`
and by the architecture check. To build it into the binary:

1. **Workspace dependency** in the root `Cargo.toml`:
   `enbygg-plugin-acme = { path = "plugins/acme" }`.
2. **A feature** in `crates/enbygg/Cargo.toml`: `acme = ["dep:enbygg-plugin-acme"]`, an optional
   dependency `enbygg-plugin-acme = { workspace = true, optional = true }`, and `"acme"` in
   `default` if most users want it.
3. **One line** in `builtin_plugins()` in `crates/enbygg/src/main.rs`:
   ```rust
   #[cfg(feature = "acme")]
   out.push(enbygg_plugin_host::native::<enbygg_plugin_acme::Acme>());
   ```
4. **A README section** under Plugins: what it supports, its settings, and anything the user
   must do on the device first.

`python3 scripts/check-architecture.py` tells you if step 2 is missing.

## 5. Run it sandboxed

```sh
scripts/build-plugins.sh            # every plugin, into dist/plugins/<name>.wasm
```

```toml
[[plugin]]
wasm = "dist/plugins/acme.wasm"
host = "192.168.1.40"
```

In the sandbox a plugin gets 32 MiB of memory and 200 million instructions per event. A panic, a
trap or running out of either restarts it on a 5 s to 10 min backoff, with its entities
unavailable meanwhile. The host's tests also run the built `.wasm` files when they exist.

## Checklist

- [ ] No I/O, no clock, no threads: everything goes through `Ctx`.
- [ ] The manifest lists every `host:port` the plugin uses, and every config key with help text.
- [ ] Stable entity keys; typed entities with device class, unit and state class.
- [ ] Lost contact: unavailable once, one warning, retries, "in contact again".
- [ ] Configuration mistakes fail with a message that says what to change.
- [ ] Secrets only in `ctx.store`, never in logs.
- [ ] Tests with recorded device replies; `cargo clippy -- -D warnings` clean, also for
      `--target wasm32-unknown-unknown`.
- [ ] Registered in the binary, and a README section.
