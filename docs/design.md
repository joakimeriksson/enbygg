# enbygg design

enbygg is a minimal Home Assistant core written in Rust. It speaks Home Assistant's WebSocket and REST
APIs, so the official HA frontend and the Companion apps work unchanged. It targets Raspberry Pi
class hardware (1–4 GB RAM) and small embedded boards (under 256 MB RAM).

**What makes it different:** a small kernel, integrations that are sandboxed and permission-scoped, and
nothing that needs a restart.

Status: **M0 done** (2026-12-17). The official HA frontend (20261028.6) logs in through its own
login page, shows the demo entities and toggles them. Release binary 2.7 MB; 6.1 MiB RSS while
serving the frontend (macOS, arm64). 40 unit tests plus end-to-end checks in `tests/e2e`.

Findings from M0 that HA clients rely on:

- The login page posts JSON as `text/plain`, and the token request as `multipart/form-data`;
  both must be accepted.
- Template booleans render as `True`/`False` (Python style), which minijinja already does.
- On load the 2026.11 frontend also asks for `recorder/info`, `http/config` and
  `frontend/get_icons`; `unknown_command` is tolerated for all three.

## 1. Prior art

| | Home Assistant | lean-home | hars |
|---|---|---|---|
| Language and size | Python (asyncio) | 25k lines of Rust, 1 crate | 155k lines of Rust, 10 crates |
| Idle memory | 200–320 MiB (measured by both projects) | ~1 MiB, MQTT only (self-reported) | 4–5 MiB bare, 11 MiB real home (self-reported) |
| Official frontend | Yes | Yes (needs stock HA for first-time setup) | Yes, plus import of an HA install |
| Integrations | Thousands, in-process, no isolation | MQTT only | ~10 built in |
| Plugins | Python in the same process | Python process planned | JSON-RPC processes (stdio or Unix socket) |
| Core design | Bus, state machine, service registry | One `App` object, string-matched routing | Mirrors HA's core, typed trait per domain |

Notes from reading the code:

- [lean-home](https://github.com/emerconn/lean-home) has an excellent test approach: it replays
  recorded real-HA sessions and diffs the messages. Its internals are a prototype: service calls are
  routed by a hard-coded `match`, and every feature is a field of one `App` object.
- [hars](https://github.com/adamt94/hars) is the bar to beat. It is well structured and has measured
  numbers. Its ADR 0011 rejected embedded WebAssembly because wasmtime adds 10–25 MiB to the
  binary and makes local-network I/O (UDP broadcast, mDNS, self-signed TLS) awkward.
- Both are weeks old and mostly written by one person with AI help. Both abort the whole process on a
  panic.
- HA's core *concepts* are right: event bus, state machine, service registry, entity and device
  registries. Its costs are Python's memory use, integrations running unisolated in one process, and
  restarts.

## 2. Goals and non-goals

Goals, in priority order:

1. **Wire compatibility.** The official frontend and Companion apps work unchanged against one pinned
   HA version (see §8).
2. **Small and fast.** Budgets are enforced in CI (§9).
3. **Robust.** A misbehaving integration or a malformed payload never takes the house down.
4. **Easy to use.** One binary, no restarts, clear errors, safe mode.
5. **Safe extensibility.** Third-party integrations run sandboxed, with only the permissions they
   declare.

Non-goals: the Supervisor and add-ons (use your container platform), HA Cloud, and running HA's
Python integrations in-process.

## 3. Architecture

```
       official HA frontend · Companion apps · HA API clients
                      │ WebSocket + REST (HA wire format)
┌─────────────────────▼──────────────────────────────────────────┐
│ enbygg-ha-api   auth · WS commands · REST · frontend files     │
│                 typed state → HA JSON, only here at the edge   │
├────────────────────────────────────────────────────────────────┤
│ enbygg-core     Hass: event bus · state machine · services ·   │
│                 entity registry · domain components (light, …) │
├──────────────┬──────────────────────┬──────────────────────────┤
│ native crates│ WASM plugin host     │ process plugin host      │
│ (features)   │ (wasmi, capabilities)│ (JSON-RPC, hars-compat)  │
│ demo, mqtt,  │ long tail, sandboxed │ Python/Node/heavy code   │
│ esphome, …   │                      │                          │
└──────────────┴──────────────────────┴──────────────────────────┘
```

### Crates

| Crate | Purpose | Milestone |
|---|---|---|
| `enbygg-core` | Kernel: `Hass`, bus, states, services, registries, domain components | M0 |
| `enbygg-ha-api` | HA WebSocket and REST APIs, auth, frontend serving | M0 |
| `enbygg-demo` | Demo entities (lights, switch, sensors) | M0 |
| `enbygg` | The binary: config, CLI, wiring | M0 |
| `enbygg-automation` | YAML-compatible automations, scripts, templates (minijinja) | M1 |
| `enbygg-mqtt` | MQTT discovery, Zigbee2MQTT | M1 |
| `enbygg-wasm` | WASM plugin host | M2 |
| `enbygg-plugin-proc` | Process plugins, hars plugin protocol | M2 |
| `enbygg-recorder` | History: SQLite on a Pi, ring buffer on tiny devices | M3 |
| `enbygg-esphome`, `enbygg-matter` | Native integrations | M3 |

Every optional crate sits behind a Cargo feature on the `enbygg` binary, so an embedded build
compiles only what it uses.

## 4. Kernel (`enbygg-core`)

`Hass` is a cheap-to-clone handle (`Arc` inside). It holds:

- **Event bus.** Events are `Arc<Event>`. `state_changed` events carry `Arc<State>` pointers, not
  JSON, and are serialised only at the API edge. There are two kinds of subscription (an idea from hars):
  - *lossy*: a bounded broadcast channel for API clients. A client that falls behind is disconnected and
    resyncs on reconnect.
  - *lossless*: an unbounded ordered channel for internal consumers (automations, recorder).
- **State machine.** `HashMap<EntityId, Arc<State>>` behind a `RwLock`. A write swaps the pointer, and
  readers never copy states. Events are fired while the write lock is held, so every subscriber sees
  changes in apply order. HA's rules are kept exactly:
  - an unchanged write only bumps `last_reported` and fires no `state_changed`;
  - an attribute-only change keeps `last_changed`.
- **Service registry.** `domain → service → handler`. Handlers are async closures registered at
  runtime by any component or plugin, with a JSON description for `get_services`. A call fires
  `call_service`, then runs the handler **in its own task**, so a panic becomes a service error instead
  of a crash (release builds use `panic = "unwind"`).
- **Entity registry.** Maps `(platform, unique_id)` to a stable `entity_id`, and holds user overrides
  (name, icon, area). It feeds `config/entity_registry/*`. It is in memory in M0 and persisted in HA's
  `.storage` format in M1.
- **Extensions.** A type-keyed map, so optional components keep their own state without the kernel
  knowing about them. This avoids lean-home's one big `App` object.

### Typed domains

Each entity domain (light, switch, sensor, binary_sensor; climate and cover later) has:

- a typed **state** (`LightState { is_on, brightness, color_mode, color_temp_kelvin, … }`),
- a typed **command** (`TurnOn { brightness, color_temp_kelvin, transition }`), parsed and validated
  once from service data,
- an async **trait** the integration implements (`Light::turn_on`, `Light::turn_off`),
- a **handle** the integration uses to publish state (`LightHandle::update(&LightState)`).

The domain component registers the HA services (`light.turn_on`, `light.toggle`, …), resolves targets,
and calls the trait. Integrations never build HA attribute JSON by hand: the domain converts typed
state to HA's state string and attributes in one place, so every integration gets that right.

### Robustness rules

- No `unwrap()` on data from the network or devices. Clippy's `unwrap_used` is a warning now and
  becomes an error in M1.
- Each integration runs as supervised tasks. On failure its entities become `unavailable` and it is
  restarted on HA's backoff ladder (5 s doubling to 600 s).
- Bounded buffers everywhere data crosses a trust boundary: WebSocket frames, plugin messages, the
  bus for API clients.

## 5. API layer (`enbygg-ha-api`)

- **Auth:** HA's OAuth2-style flow: `/auth/providers`, `/auth/login_flow`, `/auth/token` with PKCE,
  refresh and revoke. Passwords are bcrypt-hashed in `<config>/.storage/enbygg.auth`. Access tokens
  are opaque and expire after 30 minutes. The first start creates an owner account and prints its
  password, so there is no onboarding step to fail.
- **WebSocket:** the commands the frontend needs to load, render and control. Key commands:
  - `subscribe_entities`, with HA's compressed format and diffs;
  - `subscribe_events`, `call_service`, `get_states`, `get_config`, `get_services`, `get_panels`;
  - the registries, user data and lovelace.

  Commands we don't support answer `unknown_command`, as HA does.
  Results are coalesced into arrays when the client asks for `coalesce_messages`.
- **REST:** `/api/`, `/api/config`, `/api/states[/{id}]`, `/api/services[/{domain}/{service}]`,
  `/api/events/{type}`.
- **Frontend:** files come from the `home-assistant-frontend` package matching the pinned HA version
  (`scripts/fetch-frontend.sh`). `index.html` is rendered once at start. Static files are served
  precompressed.

## 6. Integrations: three ways in

1. **Native crates.** For common protocols, compiled in behind features: MQTT and Zigbee2MQTT,
   ESPHome, Matter (via Matter Server), Hue. They implement the domain traits directly.
2. **WASM plugins (M2)** for the long tail, and safe to install:
   - Runtime: [wasmi](https://github.com/wasmi-labs/wasmi), an interpreter, not wasmtime. Integration
     code mostly waits on I/O, so interpreter speed is fine. A much smaller binary is the point, and
     it must be measured (§9).
   - **The host provides the networking.** Plugins call host functions for mDNS, UDP, TCP, HTTP, TLS
     and MQTT. They get no raw sockets.
   - **Each plugin is scoped by a manifest.** It declares which hosts, ports, service types and entity
     domains it may use, and the host enforces that.
   - Fuel and memory limits are per plugin. A trap marks its entities unavailable, and the plugin
     restarts.
   - The interface is defined in WIT, but implemented on core WASM modules, because wasmi does not run the
     component model. That keeps the guest side simple to write in Rust, Go, Zig or AssemblyScript.

   This turns hars's reasons for rejecting WASM (binary size, LAN I/O) into the feature that sets us
   apart: integrations that cannot crash the core or reach beyond what they declared.
3. **Process plugins (M2)** for Python, Node or heavy code: hars's newline-delimited JSON-RPC protocol
   (ADR 0011), unchanged, so plugins work in both projects.

## 7. Ease of use

- **One static binary.** Default config is written on first start; no YAML is needed to see the UI.
- **Nothing needs a restart.** Config, automations and integrations reload live (M1+).
- **Safe mode:** `--safe-mode` starts with no integrations.
- **Errors name the file, line and key**, and appear in the UI as repairs.
- **Import from HA (M3):** `.storage` registries and `automations.yaml`.
- **Upgrades can be rolled back:** the previous binary is kept next to the current one.

## 8. Compatibility and testing

- Pinned versions: HA **2026.11.2**, frontend **20261028.6**. Upgrading is a deliberate change with
  its own PR.
- **Differential tests from day one.** Recorded real-HA sessions (lean-home's fixtures and hars's
  test vectors, both Apache-2.0, credited in `NOTICE`) are replayed against enbygg, and the
  normalised messages are diffed in CI.
- Unit tests in each crate. End-to-end tests drive the WebSocket API with a real client.

## 9. Budgets

These are proposed targets, checked in CI from M1:

| Target | Binary | Idle memory | Startup to `/api/` |
|---|---|---|---|
| Tiny (MQTT, 100 entities) | ≤ 8 MiB | ≤ 10 MiB | ≤ 200 ms |
| Pi (5 integrations, 1,000 entities) | ≤ 15 MiB | ≤ 30 MiB | ≤ 500 ms |

The runtime is a single-threaded tokio runtime by default, which is enough for a home and uses less
memory. A multi-threaded runtime is a build option.

**WASM measurement plan (start of M2):** build the same "hello light" plugin host with wasmi and with
wasmtime, then record:

- binary size added;
- idle memory with 0, 1 and 10 plugins loaded;
- per-call overhead of a host call;
- plugin cold-start time.

Pick wasmi unless it misses the tiny budget by more than 2 MiB or its call overhead exceeds 50 µs.

## 10. Milestones

| | Scope | Done when |
|---|---|---|
| **M0** | Kernel, HA API, auth, demo integration | The official frontend logs in, shows demo entities and toggles them; unit tests pass |
| **M1** | Persistence, automations and templates, MQTT discovery and Zigbee2MQTT, differential test harness | A real Zigbee2MQTT home runs on a Pi; replay tests in CI |
| **M2** | WASM plugin host (wasmi), capability manifest, process plugins | A sandboxed WASM integration controls a real device |
| **M3** | ESPHome, Matter, recorder and history, HA import | Daily driver for a typical home |

## 11. Open questions

- Should we persist registries in HA's exact `.storage` formats, for a side-by-side migration path,
  or in our own? Current plan: HA's format.
- How should WASM plugins handle config flows (UI setup)? Likely declarative schemas in the manifest
  plus a `config_flow_step` export.
- Should enbygg ship translations? The frontend shows raw state strings without backend
  translations; M1 will extract them from the pinned HA version.
