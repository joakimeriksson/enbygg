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
   HA version (see §10).
2. **Small and fast.** Budgets are enforced in CI (§11).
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
│ (features)   │ (wasmi, capabilities)│ (JSON lines, planned)    │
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
| `enbygg-rules`, `enbygg-rules-dsl` | Rules engine with IEC 61131-3 Structured Text, and the rules DSL (§7) | M1 (done) |
| `plugins/zigbee2mqtt`, `enbygg-mqtt`, `enbygg-mqtt-broker` | Zigbee2MQTT as a plugin (its own device list, no templates), the MQTT protocol without I/O, and a built-in broker | M1 (done) |
| `enbygg-plugin` | Plugin SDK: events, actions, typed entities, test harness, WebAssembly export (§6) | done |
| `enbygg-plugin-host` | Runs plugins natively or in wasmi; manifest-checked network, pinned TLS, supervision (§6) | done |
| `plugins/p1`, `plugins/dirigera`, `plugins/hue`, `plugins/shelly`, `plugins/mqtt`, `plugins/ntfy` | Plugins: P1/HAN meters, IKEA DIRIGERA, Philips Hue, Shelly, MQTT discovery devices, ntfy notifications (§6) | done |
| `plugins/zwave`, `enbygg-zwave` | Z-Wave through a USB stick: our own Serial API and command classes, without Z-Wave JS; the protocol crate has no I/O (§6) | done (no security yet) |
| `plugins/modbus`, `enbygg-modbus` | Modbus devices from profiles, and the Modbus protocol without I/O or `std` (also for ESP32 firmware) (§6) | done |
| `enbygg-ids` | Entity ids and slugs, shared by the kernel and the rules languages (so the languages build without the kernel) | done |
| `enbygg-rules-wasm` | The rules engine for the browser (the docs site's playground) | done |
| process runtime | Plugins as separate processes, same events and actions as JSON lines | M2 |
| `enbygg-history` | History: a compressed time-series store with downsampling and a size budget; HA's history, statistics and energy commands; graphs (§8) | done |
| `enbygg-esphome`, `enbygg-matter` | Native integrations | M3 |

Every optional crate sits behind a Cargo feature on the `enbygg` binary, so an embedded build
compiles only what it uses. Which crate may depend on which is fixed in CONTRIBUTING.md and checked
by `scripts/check-architecture.py` in CI.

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
- **Registries (done).** The entity registry maps `(platform, unique_id)` to a stable `entity_id`
  and holds user overrides (name, icon, device class, area, hidden, disabled). Device and area
  registries sit beside it: an integration describes a device with its entities, and a device's
  suggested room becomes an area. All three are saved in HA's `.storage` format and versions
  (`core.entity_registry`, `core.device_registry`, `core.area_registry`), written a second after
  changes settle and on shutdown, so HA could read them too. Registered entities nobody provides
  yet show as `unavailable` with `restored: true`, as in HA. Service calls expand `area_id` and
  `device_id` targets; rules resolve names with area words. They feed `config/entity_registry/*`,
  `config/device_registry/*` and `config/area_registry/*`.
- **Renaming an entity id (done).** `Hass::rename_entity` moves the registry entry and the state
  while the server runs. Every `EntityHandle` reads its id when it writes, and the kernel keeps
  a weak list of live handles, so the integration that owns the entity needs no code for it.
  Code that keeps entity ids in its own maps registers `Hass::on_entity_renamed`: the light,
  switch, select and notify components (notify also moves its `notify.<name>` service), the rules
  engine's `automation.*` entities, and PLC nodes, which send the node the new id. History
  follows the `entity_registry_updated` event with `old_entity_id` and moves the entity's
  series. Rules and dashboards that name the old id are not rewritten; the rules engine logs a
  warning when a program still uses it.
- **Extensions.** A type-keyed map, so optional components keep their own state without the kernel
  knowing about them. This avoids lean-home's one big `App` object.

### Typed domains

Each entity domain (light, switch, sensor, binary_sensor, select; climate and cover later) has:

- a typed **state** (`LightState { is_on, brightness, color_mode, color_temp_kelvin, … }`),
- a typed **command** (`TurnOn { brightness, color_temp_kelvin, transition }`), parsed and validated
  once from service data,
- an async **trait** the integration implements (`Light::turn_on`, `Light::turn_off`),
- a **handle** the integration uses to publish state (`LightHandle::update(&LightState)`).

The domain component registers the HA services (`light.turn_on`, `light.toggle`, …), resolves targets,
and calls the trait. Integrations never build HA attribute JSON by hand: the domain converts typed
state to HA's state string and attributes in one place, so every integration gets that right.

### Robustness rules

- No `unwrap()` outside tests: Clippy's `unwrap_used` is denied for the whole workspace.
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

## 6. Integrations: plugins

### Coverage: most devices need no plugin of their own

HA grew one integration per vendor (over 2,000). enbygg aims for the same coverage with few
integrations, in four layers:

1. **Device types in the core, typed** (§4): light, switch, sensor, binary_sensor and select
   now; cover, climate, lock, fan, button, number and event next. Every plugin maps onto these, so
   rules, the UI and the API work for every device unchanged.
2. **Generic bridges for self-describing protocols**, no per-device code:
   - **Zigbee2MQTT's own device list** (done): typed descriptions of every device, so no HA
     discovery and no Jinja templates. Tasmota gets a native plugin the same way, through its
     own descriptions.
   - **HA MQTT discovery, read as data** (done, `plugins/mqtt`): for bridges and firmwares that
     only announce themselves that way (a ThermIQ heat pump bridge, OpenMQTTGateway, home-made
     scripts). There is still no template engine: a `value_template` that only points at a field
     (`{{ value_json.a.b }}`, optionally `| float`, `| int`, `| round(n)`) is read directly, and
     anything more is skipped and named in the log. Sensors and binary sensors only; nothing is
     written to the devices.
   - **ESPHome** (devices list their own entities), **Matter** (standard device types).
   - One plugin per ecosystem, not per device: Z-Wave, Shelly, Hue, DIRIGERA.
   - **Z-Wave without Z-Wave JS** (done, `plugins/zwave`): Z-Wave JS would bring Node.js, too big
     for a BeagleBone-sized box. Z-Wave devices describe themselves (command classes in the node
     information frame), so a Rust implementation of the stick's Serial API and the common
     command classes (`enbygg-zwave`, no I/O) is enough for switches, dimmers, meters and
     sensors. Devices are added and removed from enbygg through a select entity on the stick
     (off, add a device, remove a device), without security. Security (S0, S2) and
     configuration come later.
3. **Devices described as config, not code**: Modbus profiles (done, below): "these registers,
   this scaling, these names", shareable as files. Next: the same for HTTP JSON and MQTT topics.
4. **Plugins with code** for vendor APIs, cloud services and anything needing logic.

### The plugin model (done)

A plugin is a **state machine that never does I/O** (`enbygg-plugin`, the SDK):

- **Events in:** `start` (its config section and its saved data), `timer`, `command` (for one of
  its entities), `connected`, `received` (TCP bytes), `message` (WebSocket text), `closed`,
  `response` (HTTP).
- **Actions out:** `add_entity`, `update`, `unavailable`, `connect` (TCP, optionally TLS),
  `send`, `web_socket`, `ws_send`, `close`, `http`, `timer`, `cancel_timer`, `store`, `log`,
  `notify` (something the user must do, also fired as an `enbygg_plugin_notice` event), `fail`
  (stop for good, e.g. bad config).
- **Entities are typed** (`Kind::Light { brightness, color_temp_kelvin }`, `Kind::Sensor {
  device_class, unit, state_class, precision }`, …) and keyed by the plugin's own stable key.
  The host registers them as `(plugin id, "instance:key")`, so `entity_id`s and user settings
  survive restarts.

Because the plugin only exchanges events and actions, the same code runs three ways:

| Runtime | How | Used for |
|---|---|---|
| **Native** | compiled into the binary behind a feature | the protocol bridges in layer 2 |
| **WebAssembly** | `.wasm` run in [wasmi](https://github.com/wasmi-labs/wasmi) | community and long-tail plugins |
| **Test** | `testing::Harness`: feed events, inspect actions, move a fake clock | every plugin's unit tests |

A process runtime (events and actions as JSON lines over stdin/stdout, for Python or Node) fits
the same contract and is planned; it replaces the earlier idea of adopting hars's protocol.

The host (`enbygg-plugin-host`) owns everything with side effects:

- **Network on a leash.** Each connection or request is checked against the manifest's
  `host:port` patterns, with `{key}` filled from the instance config (`"{host}:{port}"`,
  `"{host}:23"`). Anything else is refused with `not_permitted`, and logged.
- **Serial ports the same way.** `ctx.serial(conn, path, baud)` opens a serial port (raw, 8N1)
  as a connection: the same `Connected`, `Received` and `Closed` events as TCP. Only paths the
  manifest's `serial` patterns name are allowed (`"{serial}"`: the one in the instance's config).
  Unix only; a plugin offers TCP too, for a stick behind ser2net.
- **TLS pinned on first use.** LAN devices have self-signed certificates. A plugin passes the
  SHA-256 it pinned, or none to accept once and be told the fingerprint. A mismatch is a
  `certificate_mismatch` error, never a silent accept. Public CAs are not supported yet.
- **Limits.** 15 s timeouts; 4 MiB per HTTP body or WebSocket message; idle WebSockets are pinged
  after 90 s and closed if silent 30 s more. A bounded 256-event queue per instance makes a chatty
  device slow itself down, not the house.
- **Supervision.** A panic (native), trap, exhausted fuel (200 M instructions per event) or memory
  limit (32 MiB, WebAssembly) restarts the instance on a 5 s → 10 min backoff, with its
  entities `unavailable`. Events from the crashed generation's connections and timers are
  dropped. `fail` stops the instance and logs where its saved data is.
- **Saved data.** One JSON document per instance in `.storage/enbygg.plugin.<id>`, mode 0600,
  written atomically.

**WebAssembly ABI.** Core modules, not the component model (wasmi does not run it). The module
exports `enbygg_abi`, `enbygg_alloc`, `enbygg_free`, `enbygg_manifest` and
`enbygg_handle(ptr, len) -> ptr<<32|len`, with events and actions as JSON. Its only import is
`enbygg.random`. `enbygg_plugin::export!(MyPlugin)` generates all of it; the glue is the
SDK's only `unsafe`. Plugins build with `--profile wasm` (panic = abort: a panic traps and
the host restarts it).

**Configuration.** Each `[[plugin]]` section in `enbygg.toml` is one instance: `use = "<id>"`
for a built-in plugin, or `wasm = "<file>"`; the rest of the section is the plugin's config.
The instance id is `id`, else `<plugin>-<host>`. `enbygg plugins` lists the built-in plugins
and their settings.

### Example plugins (done)

**P1/HAN electricity meters (`plugins/p1`).** DSMR telegrams re-sent on TCP by a P1 reader
(ser2net, ESP dongles, "telnet" gateways):
- Framing from `/` to `!`, CRC-16/ARC checked (DSMR 2.2's missing CRC accepted), resync after a
  telegram cut short, 16 KiB cap.
- 38 OBIS codes: energy import/export (total and per tariff), active and reactive power (total
  and per phase), voltage, current, power failures, sags and swells; net power (import − export,
  negative when exporting); tariff; gas, water or heat from M-Bus channels 1–4 by device type.
  Units in HA's spelling (`m³`, `kvar`), energy as `total_increasing`.
- Reconnects with 1 s → 60 s backoff; a reader silent for a minute is closed and reopened.

**IKEA DIRIGERA (`plugins/dirigera`).** The hub's local API is unofficial; this follows the
community libraries:
- **Pairing:** PKCE (`/oauth/authorize`, then `/oauth/token` polled each second until the action
  button is pressed, in 5-minute windows). The certificate seen at pairing is pinned.
- **Devices:** lights (on/off, brightness, colour temperature), plugs (power, energy), motion,
  open/close, water-leak, environment and light sensors, battery levels as diagnostics. Blinds
  and speakers are not supported yet.
- **Events** live over `wss://hub:8443/v1`. Commands are sent one attribute per request, in
  order, one request in flight per device.
- **Failures:** disconnects back off 1 s → 60 s; a refused token starts pairing again with the
  same pin; a changed certificate stops the plugin with instructions.

**Modbus (`plugins/modbus`, `enbygg-modbus`).** Devices described by profiles, not code:
- **`enbygg-modbus`** is the protocol only: PDUs for both client and server, Modbus TCP (MBAP)
  and Modbus RTU (CRC-16, frame lengths, the 3.5-character gap). No dependencies, `no_std`, no
  allocator: the same code builds for the plugin (also as WebAssembly), the simulators, and
  ESP32 firmware (checked against `riscv32imac-unknown-none-elf`, the C3/C6 target).
- **Profiles** (`crates/enbygg-modbus/profiles/*.toml`): registers with type (u16, i16, u32, i32, f32,
  word order), scale and offset, unit and device class, named values, single bits, and which
  are writable. `offset` maps the manual's numbering to protocol addresses, since manuals count
  from 0 or 1. An `[identify]` register names the model before polling starts.
- **Entities:** numbers become sensors, named values text sensors, or selects when writable;
  bits become binary sensors, writable coils switches. Names get the device's name in front.
- **Polling:** registers are grouped into as few reads as `max_block` and `max_gap` allow,
  sent one at a time (an RS-485 bus has one master). A failing read makes only its own entities
  unavailable; an unreachable unit is logged once; three silent requests reconnect. Writes go
  before the next read and are read back.
- **Safety:** read-only unless the profile marks a register writable; `read_only = true` stops
  all writes; registers whose writes go to EEPROM (`persistent`) are refused unless
  `allow_persistent_writes = true`, because rules could wear the memory out.
- **First profile:** Systemair residential units (D24810 manual: VR, VTC, VTR, VSR with the CD
  panel). A simulator (`examples/sim_systemair.rs`) implements the same map, including the
  manual's "unlisted registers read 0" and the gateway's "no answer from that unit".

**ESP32 as RS-485 node (planned).** The board polls RTU devices itself and talks to enbygg over
MQTT (enbygg's broker), in one enbygg format: the board describes itself and its typed values,
sends changes, takes commands, and later runs PLC programs (§7). It gets its profiles from
enbygg, so the same profile file works through a cheap Modbus TCP gateway or on the board.

**Tests.** Both plugins are unit-tested with the harness (20 tests) and end to end through the
host: P1 against a TCP meter that drops the connection, DIRIGERA against a mock hub over real TLS
(pairing with the button, control, live events, a different certificate refused before any
request). Each end-to-end test runs twice, natively and as WebAssembly. The host tests also cover
a blocked connection and a crashing plugin being restarted. Neither plugin has met real hardware
yet.

### Measured (MacBook, release build)

| | Native | WebAssembly (wasmi) |
|---|---|---|
| P1: one 550-byte telegram → 21 state updates | 63 µs | 1.4 ms |
| Load and compile the plugin | – | 13 ms |
| New instance | – | 0.13 ms |
| Plugin file | – | P1 275 KB, DIRIGERA 306 KB |

At one telegram per second the sandbox costs about 0.14 % of a core here. Most of its time goes to
JSON (and base64 for bytes) on both sides of the boundary; a binary encoding is the first thing
to try if a chatty plugin needs it.

- The release binary is 6.3 MB with both plugins and the WebAssembly runtime, 4.8 MB without the
  runtime, and 4.7 MB with no plugins. The host's network stack (hyper, rustls, tungstenite) is
  always compiled in for now; gating it is part of the tiny-device budget work.
- Two P1 instances (one native, one sandboxed) reading a meter: 9.1 MiB resident for the whole
  server.

## 7. Automations: one engine, many languages

**Requirement: automations must be much easier than in HA.** HA mixes YAML and Jinja, refers to
opaque device ids, needs pairs of automations plus timer helpers for everyday cases, splits one
idea across automations, scripts, scenes, helpers and blueprints, and makes "why didn't it fire?"
hard to answer.

enbygg separates **how a rule is written** from **how it runs**. The engine runs IEC 61131-3
programs; every other way of writing rules is translated to Structured Text first and compiled by
the same compiler. So a DSL rule has exactly a PLC's timer and edge semantics, and any rule can
be shown as the ST program it runs.

```
 rules DSL (.rules) ──► translated to ST ─┐
 IEC 61131-3 ST (.st) ────────────────────┼──► ST compiler ──► bytecode ──► engine
 UI builder / plain English ──────────────┘   (typed,          (per program   (event-driven,
   (later: all emit ST or DSL)                 checked)         instance)      IEC tasks)
```

### The program model is IEC 61131-3

Home automation logic is mostly what PLCs do well. "On while motion, off 5 min after" is an
off-delay timer (TOF). "Once per press" is a rising-edge detector (R_TRIG). "Alarm until reset" is
a set/reset latch (SR). So rather than invent an IR, enbygg uses the standard's model:

- **Variables** are typed slots in a flat array per program instance. Variables bound to entities
  with pragmas (`{entity 'light.hallway'}`, `{entity 'sun.sun' is 'above_horizon'}`,
  `{entity 'sensor.x' attribute 'battery'}`) form the process image.
- **Code** is compiled to stack bytecode once, when the file is loaded: no parsing or allocation
  of strings at run time, and no Jinja.
- **Function blocks with state:** the standard set (TON, TOF, TP, R_TRIG, F_TRIG, SR, RS, CTU, CTD,
  CTUD) plus user-written FUNCTION_BLOCKs and FUNCTIONs. Home-specific blocks (`debounce`,
  `hysteresis`, `presence`) are planned as ordinary function blocks.
- **Outputs:** a BOOL bound to an entity is a *level* output: it is written as `turn_on`/`turn_off`
  (or `open_cover`, `lock`, …) only when its value changes. Numbers go to `brightness_pct`,
  `set_value` or `set_temperature` by domain. *Edge* actions are explicit calls:
  `CALL_SERVICE('notify.phone', '', '{"message": "..."}')` and `NOTIFY('phone', 'text')`.

### Execution: IEC tasks, event-driven when possible

Each program instance runs under a task, as in IEC 61131-3:

- `CYCLIC` tasks (`TASK fast (INTERVAL := T#100ms, PRIORITY := 1)`) scan at their interval, as
  on a PLC;
- `SINGLE` event tasks scan once on each rising edge of a BOOL global;
- enbygg adds an **on-change** task (`{task 'on_change'}`, the default for DSL rules): the program
  scans when an entity it reads changes, when one of its own timers expires, or at a time of day it
  compares `NOW_TOD()` with. Otherwise it costs nothing.

The engine indexes which programs read each entity, keeps every pending deadline (cyclic tasks,
timers, times of day) in one ordered set, and sleeps until the earliest. Idle CPU is zero and the
cost of a state change does not grow with the number of rules: measured at 0.9–1.4 µs from state
change to output command with 1, 100 or 10,000 rules loaded (Apple M-series, release build;
`cargo run --release -p enbygg-rules --example bench`). To get there:

- entities get numbers when rules load, so a change hashes the entity id once;
- inputs are read straight from the state text, without copying it;
- attributes are shared with the state machine rather than copied;
- the run loop reuses its buffers;
- changes to entities that no rule uses never reach the engine.

About a third of the remaining time is the bytecode interpreter. The Pi 4 target is under 2 µs;
it still has to be measured on a Pi.

Other queue structures were considered. A ladder or calendar queue makes the deadline queue O(1),
but it holds at most one entry per program, so the ordered set's O(log n) costs tens of
nanoseconds even at 10,000 rules. A hierarchical timing wheel (O(1) add and cancel, fixed
memory) is the candidate for tiny devices, because rules cancel timers constantly: every motion
restarts an off-delay.

The engine runs in one task on the kernel's *lossless* bus feed, so no change is skipped; changes
that arrive together are handled as one batch. Service calls go to one executor in order, each
with a context whose parent is the triggering change.

### Cyclic PLC programs run event-driven, with identical results

A program on a cyclic task usually does nothing on almost every scan: a 100 ms task scans 864,000
times a day, and a home program acts maybe a few hundred times. enbygg skips the scans that would
change nothing, without changing what the program does. This is on by default
(`[rules] events = "exact"` in `enbygg.toml`; per program `{events 'exact'}`, `{events 'fast'}` or
`{events 'off'}`).

**Why a scan can be skipped.** A scan is a function of the program's variables, its inputs and the
time. If the last scan changed none of the program's variables (nor any global, nor called a
service), running it again with the same inputs changes nothing either: the program is *at rest*.
The time only matters through:

- timers: a running TON, TOF or TP reports the instant its output will change, and the engine
  wakes the program then;
- `NOW_TOD()` compared with fixed times of day, which the compiler collects; the engine wakes the
  program at each.

So a program at rest sleeps until an input it reads changes, one of its timers falls due, or a time
of day it watches arrives. A scan that changed something is followed by another on the next tick,
exactly as the cyclic task would (an `R_TRIG` needs that second scan to clear its output).

**Exact mode** wakes the program only on the task's own ticks (`phase + k × interval`), so every
scan it does happen at a tick where the cyclic task would also scan, sees the same inputs, and
writes the same outputs. The scans it leaves out are exactly the ones that would have changed
nothing. Details that keep it exact:

- an input change is seen on the next tick, as a cyclic task samples it;
- a program scans at most once per tick;
- when one program changes a global, programs that run later in the cycle see it on the same tick,
  and programs that run earlier on the next one, as in a cyclic task;
- a timer's elapsed time `ET` moves between deadlines without being scanned; it is left out of the
  rest check, and programs that *read* `ET` keep scanning every cycle;
- a late tick counts its missed cycles as overruns, as a cyclic task does.

**Fast mode** scans as soon as an input changes or a timer falls due, then follows with ticks one
interval apart while the program is still changing. It reacts faster than the cycle and sees input
pulses shorter than it, which a cyclic task can miss; otherwise the same calls in the same order.

**Programs that are not converted** are recognised and keep scanning every cycle, with the reason
on the PLC page:

- at compile time: reading a timer's `ET`, or comparing `NOW_TOD()` with something other than a
  fixed time (`line 12: reads a timer's elapsed time (ET), which changes on every scan`);
- at run time: a program that never comes to rest, such as `n := n + 1` on every scan or a blinker
  built from its own feedback. The engine notices that every scan changes something and names the
  variable (`` `n` changes on every scan ``). Such a program simply scans on every tick, so it is
  still exact.

**Proof by testing.** `crates/enbygg-rules/tests/events.rs` runs each program both ways over the
same inputs, driven as the runner drives the engine, and requires identical service calls (same
calls, same microseconds) and identical variables (except `ET`): timers with retriggering, edges,
counters and pulses, `NOW_TOD()` across 22:00 and 06:00, two programs talking through a global in
both orders, and 40 random input sequences for each. Breaking either of the two subtle rules above
(sampling on ticks, globals reaching earlier programs a tick later) makes these tests fail.

**Measured**: one simulated day of three home programs (hallway light, front door with chime and
counter, bathroom fan with hysteresis) on a 100 ms task with 1,800 input changes
(`cargo run --release -p enbygg-rules --example event_bench`):

| | scans | CPU |
|---|---:|---:|
| every cycle (IEC cyclic task) | 2,592,000 | about 13 s |
| event-driven, exact | 2,044 | about 6 ms |

The same 32 calls at the same microseconds, with 99.92 % fewer scans. On a battery-powered ESP32
this is the difference between staying awake and sleeping between events. IEC 61499 takes the
event-driven route by making the programmer wire events; here ordinary 61131-3 programs are
converted automatically, and checked against the cyclic semantics.

### IEC 61131-3 conformance

The engine follows IEC 61131-3 (3rd edition) wherever the standard defines behaviour. Where it
leaves a choice to the implementation, enbygg's choice is listed here.

| Area | What enbygg does |
|---|---|
| Scan cycle | Each scan of an instance: read the input image (all bound inputs, at once) → execute → write the output image. Values cannot change during a scan. |
| Timers (TON, TOF, TP) | Standard timing. All timers in one scan see the same time: the start of that scan. ET stops at PT. PT changed while running applies to the running timing. A timer only advances when its instance is called, as the standard requires. |
| Edges (R_TRIG, F_TRIG) | Standard: R_TRIG's memory starts FALSE, so an input that is TRUE at start fires once; F_TRIG fires on its first call when CLK is FALSE. enbygg adds `RISING`/`FALLING`, which never fire on the first execution: the DSL uses them so a restart does not re-run "when door opens". |
| Bistables, counters | SR (set dominant), RS (reset dominant); CTU, CTD, CTUD with PV and CV as INT. |
| Task scheduling | Lower PRIORITY number runs first; equal priorities run in declaration order. Event tasks fire on the trigger's rising edge. A cyclic task that misses cycles skips them (counted as overruns) instead of running them back to back. Scans are not preempted. |
| Programs without a task | Run cyclically every 100 ms at the lowest priority (the standard leaves this to the implementation). |
| TIME | Resolution 1 µs, range ±292,000 years. Conversions between TIME and integers use milliseconds. TOD is µs since midnight in the configured time zone. |
| Integers | Computed in 64 bits, wrapped to the variable's width (SINT…LINT, USINT…ULINT, BYTE…LWORD) on assignment. REAL is stored rounded to 32-bit float precision. |
| Errors | Division by zero, array index out of range, or an endless loop (a budget of 5,000,000 instructions per scan, as a watchdog) stop that instance only, with the source line; the others keep running. Integer `MOD 0` is 0. |
| Variable classes | VAR, VAR_INPUT, VAR_OUTPUT, VAR_IN_OUT (copy in, copy out), VAR_TEMP (treated as VAR), VAR_GLOBAL, CONSTANT, RETAIN. RETAIN values survive restarts (saved to `.storage/enbygg.rules.retain`). |
| Warm start and online change | Loading a changed file keeps the values of variables with the same path and type, including timer and edge state, as a PLC's online change. Other variables take their initial values. |
| Outputs at start | After a start or reload, only outputs that are TRUE (or non-zero) and differ from the entity's state are written: a restart never switches things off. |
| Entity values | A BOOL input is TRUE for `on`, `open`, `home`, `above_horizon`, `detected` and similar states. `unavailable` or `unknown` keep the previous value. |
| Pragmas | `{entity ...}`, `{task ...}` and `{title ...}` are interpreted; other pragmas are ignored, as the standard requires. |
| Not yet supported | STRUCT and enumerated types, multi-dimensional arrays, pointers and references, SFC, IL, LD and FBD (planned through PLCopen XML), OOP extensions (methods, interfaces). |

### Actuator ownership and manual override

HA gives no help when two automations fight over one light, or when a person switches off a light
an automation turned on. enbygg handles both:

- **Owner (done within a file):** each level output has one owner. In the DSL, a second `while` rule
  driving the same light is an error when the file is saved. Across files this is still to do.
- **Override (to do):** a manual change (one whose context did not come from the engine) suspends
  the owning rule for that output until the rule's condition next turns false and then true again.
  Configurable per rule (`override: until next trigger | for 30 min | never`).

### Explainability, like PLC online monitoring

Every variable has a current value. The `rules.monitor` service returns, for every file, its
compile error if any and the generated Structured Text, and for every instance its variables with
live values, timer elapsed times, scan count, overruns and status, plus a log of recent actions,
saves, writes and errors.

**The PLC manager (done)** is a sidebar page (`/enbygg/plc`, admins only) built on that:

- every file and program, with status (running, stopped, faulted) and when it last fired;
- an online view per program: what it reads and controls (with entity names and current states),
  timers as progress bars that count between scans, and the program's logic with each value shown
  inline, as a PLC IDE does. Easy rules show their own words first; the Structured Text they become
  is one click away;
- online write: click a variable's value to write it, typed by its declaration (`T#5m`, `16#FF`,
  `07:30`). Variables tied to an entity are refused, since the next scan would undo the write;
- start, stop and run-once per program;
- a source editor that checks as you type (errors point at the line, with the suggested fix), and
  saves with an online change: the file runs at once, and a file with an error is saved but the
  previous version keeps running;
- creating and deleting files.

It talks to the engine through `rules.read`, `rules.check`, `rules.save`, `rules.delete`,
`rules.write`, `rules.enable` and `rules.trigger`, which only admins may call. Each rule is also an
`automation.*` entity (state `on`, `off`, or `unavailable` with the error), so the HA frontend can
switch rules on and off and trigger them.

### Editing and simulation

The PLC page's editor highlights both languages and explains the word under the cursor (every
keyword, standard block, pragma and rule word has a short description and an example that can be
inserted). New files start from templates filled in with the home's own devices.

**Try it** simulates a file without touching anything (`enbygg_rules::sim`): the real engine,
scheduling included, runs on a clock of its own against simulated entities. Bound entities start in
their current real states; the user flips inputs at simulated times; services the program calls act
on the simulated entities (a light turned on reads `on` afterwards, so programs that read their own
outputs behave). Each request re-simulates from the start, which is cheap because the engine only
scans when something happens. The simulator is pure Rust with no I/O, so the same engine also runs
in the browser: `enbygg-rules` builds without its `server` feature (the runner and tokio), and
`crates/enbygg-rules-wasm` exports it to a web page as a 657 KB WebAssembly module with no imports
and no JavaScript glue library. The [rules playground](https://joakimeriksson.github.io/enbygg/play/) on the docs site uses it;
`scripts/build-playground.sh` rebuilds it into `docs/play/`.

### PLC programs on ESP32 nodes

A program can run on an ESP32 instead of the server: a **PLC node** with its own inputs and
outputs (GPIO, relays, RS-485), that keeps running when the server or the network is down. It is
edited, deployed and monitored from the same PLC page, and shows up in enbygg as a device whose
state, scan time and faults work on dashboards and in rules.

**One engine everywhere.** ESP-IDF gives Rust the full standard library on the ESP32, so the node
runs the same compiler and engine as the server (`enbygg-rules` without `server`). A deploy sends
the Structured Text itself, with its SHA-256, not bytecode: there is no second program format to
keep in step, and the node can show and report exactly what it runs. The server compiles first,
so the editor reports errors before anything is sent; a `.rules` file deploys as its translation
to Structured Text.

**Three parts, same split as the plugins.**

| Part | What it does | I/O |
|---|---|---|
| `enbygg-plc-node` | The node's logic: protocol, program store, engine, I/O map, watchdog. Messages and pin changes in, actions out (publish, set output, save, timer) | none |
| `firmware/plc-node` | The ESP32 shell (Rust on ESP-IDF): Wi-Fi, MQTT, GPIO, NVS, clock, status LED; C components (LVGL, drivers) through bindings | all |
| `enbygg-plc-nodes` | The server side: finds nodes, makes them devices and entities, deploys, forwards states and calls, serves monitoring to the PLC page | MQTT client |

The node logic also runs on a Mac as a simulated node (`cargo run --example sim_node`), with
pretend pins, against a real enbygg, so everything but the shell is tested without hardware; the
shell is tested on the ESP32-S3 in esp32sim, then on boards.

**Physical I/O is IEC direct addressing.** `VAR door AT %IX0.3 : BOOL; heater AT %QX0.1 : BOOL;
level AT %IW2 : INT; END_VAR`. The node's config maps addresses to pins (`%IX0.3 = GPIO 4, pull-up,
inverted`, `%IW2 = ADC 1`, `%QX0.1 = GPIO 12`) and reports the map, so the editor knows which
addresses exist and the help shows their pins. A program may also read and command enbygg
entities as on the server; the node gets their states and sends its commands over MQTT. A program
with direct addresses can only be deployed to a node that has them.

**MQTT topics** (`enbygg/plc/<node>/…`; the node's id is its MAC):

| Topic | From | Retained | Payload |
|---|---|---|---|
| `hello` | node | yes | name, board, firmware and engine versions, I/O map |
| `status` | node | yes (last will: `offline`) | running, stopped, faulted or no program; program name and hash; scans, scan time average and max; last fault |
| `program` | server | yes | name, source, hash, signature: a rebooted node gets its program back |
| `ack` | node | no | hash, and an error if the node refused it |
| `cmd` | server | no | run, stop, trigger, watch (variables, for a minute), write a variable, force an I/O, signed |
| `monitor` | node | no | watched variables and I/O, about once a second while watched |
| `call` | node | no | a service call for an entity the program declared |
| `enbygg/state/<entity_id>` | server | yes | the states of entities some node's program reads |

**Safety, as a PLC is expected to behave.**

- The program and RETAIN variables are kept in flash; the node starts its program at power-on
  without the server.
- On a fault, a stop or a watchdog timeout every output goes to its safe value from the I/O map
  (off unless configured). Losing the server does not stop the program; an entity input it was
  reading becomes `unknown`, which the program can test (`{known}` bindings).
- A new program is swapped in between two scans; RETAIN values with the same name and type carry
  over, as on the server.
- Forcing an I/O shows as forced in status and monitoring until it is released, and is released on
  reboot.

**Security.** A node controls real outputs, so it only accepts programs and commands signed with
its key (HMAC-SHA256 over the payload and a counter, so a recorded message cannot be replayed).
The key is written with the Wi-Fi settings when the node is flashed, or adopted from the first
server that deploys after the node's button is held at power-on. Calls from a node are only
carried out for entities its current program declared. This holds on an MQTT broker anyone on
the network can write to.

**Steps.** 1: direct addresses in the compiler, and the node logic with the simulated node
(done). 2: the server side, with deploy and monitoring on the PLC page (done; see
[plc-nodes.md](plc-nodes.md)). 3: the ESP32-S3 firmware, in esp32sim (done: deploys, pins,
and a power cycle without network), with an M5Stack StamPLC profile (relays, buttons, screen),
and on a real StamPLC (done). 4: RS-485 (done on the StamPLC; tested against a
simulated unit): Modbus devices from profiles, polled by the node, as entities in enbygg and as
local entities for the node's program (`[[plc_nodes.modbus]]`, see plc-nodes.md). Next: the
classic ESP32.

A program saved before its node has connected waits in enbygg and is sent when the node says
hello. The node's own counter for signed messages is saved in blocks of 1000, so it keeps
growing across reboots without writing flash on every message.

### Ways to write rules

1. **The rules DSL (`.rules`, done):** the native, readable format. One rule per idea, entities by
   name, resolved and checked when saved, and errors that suggest fixes ("nothing matches `hallway
   lite`; did you mean `hallway light`?"). Each rule is translated to one ST program.
   Rules start with `when` (an event or a condition becoming true), `while` (a state: outputs
   follow it), `at` (times, `sunrise`, `sunset`, days) or `every`. Conditions include `is`,
   `opens`/`closes`, `turns on/off`, `goes above/below`, `has been … for`, `motion in`,
   `nobody home`, `sun is up/down`, `between 22:00 and 06:00`, `on weekdays`; actions include
   `X on at 60%, warm`, `X on for 20 min`, `X off`, `toggle`, `notify`, `set X to V`, `call`,
   `wait`, `keep … after`, `only if`, `unless`.

   ```text
   while motion in hallway and sun is down
     hallway light on at 60%
     keep 5 min after

   when front door opens and nobody home
     notify phone "Front door opened!"

   at 07:00 on weekdays
     kitchen ceiling on at 30%, warm
     coffee maker on for 20 min
   ```

2. **IEC 61131-3 Structured Text (`.st`, done):** classic PLC programs loaded as they are. Variables are bound
   to entities with pragmas. The first
   DSL rule above is exactly this program:

   ```iecst
   PROGRAM HallwayLight
   VAR_INPUT
     motion   : BOOL; {entity 'binary_sensor.hallway_motion'}
     sun_down : BOOL; {entity 'sun.sun' is 'below_horizon'}
   END_VAR
   VAR_OUTPUT
     lamp : BOOL; {entity 'light.hallway' brightness_pct := 60}
   END_VAR
   VAR
     off_delay : TOF;
   END_VAR
   off_delay(IN := motion AND sun_down, PT := T#5m);
   lamp := off_delay.Q;
   END_PROGRAM
   ```

   Scope: ST programs, function blocks and functions, the elementary types, standard FBs, and
   `TASK` configuration. Instruction List (IL), which IEC 61131-3 edition 3 deprecated, can come
   later as a translation to ST. The graphical languages (LD, FBD, SFC) can come through PLCopen
   XML import.
3. **UI rule builder:** a panel in the HA frontend that edits DSL rules. It renders
   back to DSL text, so UI and text edits round-trip.
4. **Plain English, optional:** *"turn on the hallway light when there's motion after sunset, off 5
   minutes later"* becomes DSL text through a language model, local or via an API. It is shown for
   review before saving, and is off by default.

**Later, not now: an HA converter.** The two languages are the DSL, for everyone, and Structured
Text, as the alternative for PLC-style programs. enbygg does not run HA's `automations.yaml`.
A converter can come later that turns HA automations into DSL text, for people moving a home over;
the result is ordinary `.rules` files to read and edit, not a second rules format.

Rules are exposed as `automation.*` entities, so the HA frontend can switch them on and off and
trigger them. Saving a rule file recompiles and swaps that program live. Its function blocks keep
their state when the variable still exists with the same type, as a PLC online change does.

### Crates

| Crate | Purpose |
|---|---|
| `enbygg-rules` | ST parser and compiler, bytecode VM, standard function blocks, engine and IEC tasks, runner (files, live reload, `automation.*` entities, RETAIN) |
| `enbygg-rules-dsl` | The rules DSL: parser, name resolution, translation to ST |

## 8. History and graphs (`enbygg-history`)

**Requirement:** long history without a growing, slowing database, on an SD card or a router as
well as on a server, and graphs that stay fast over a year.

### What goes wrong in HA

- Every state change is a SQLite row with its attributes as JSON plus indexes: a few hundred
  bytes per reading. Busy homes write gigabytes and wear out SD cards.
- Raw history is kept 10 days by default; keeping more makes the database bigger and slower.
  Only "long-term statistics" (hourly) survive, and only for sensors with a `state_class`.
- The server sends every raw point and the browser thins them.
- Nightly purges, migrations on upgrade, and databases corrupted by a power cut.

### The store

One engine, no SQL. Files in `config/history/`:

| Tier | File | Holds | Kept (default) |
|---|---|---|---|
| raw | `raw/2026-12-18.seg`, a UTC day | every state change, and attribute changes | `keep_raw = "30d"` |
| 5m | `5m/2026-12.seg`, a UTC month | 5-minute mean, min, max (meters: state, sum) | `keep_5min = "1y"` |
| 1h | `1h/2026.seg`, a UTC year | the same per hour | `keep_hourly = "forever"` |

- **Blocks.** Each flush (every minute by default) appends one checksummed block per file holding
  every entity's new data. A closed file is *sealed*: rewritten with one block per entity, so a
  query reads one block per entity and file. Files are replaced by rename, never edited; a torn
  tail after a power cut is cut off at start. A power cut loses at most one flush interval.
- **Compression.** Times as differences of differences (about a byte for regular readings).
  Values as scaled integer differences when the numbers have few decimals (most sensors), else
  Gorilla XOR; text states point into a string table per entry. Measured: **1.8 bytes a
  reading** sealed, 0.8 MB a day for 50 sensors every 10 s (HA: roughly 100 MB).
- **Statistics as readings arrive**, never read back from raw data: time-weighted mean (each
  value counts for as long as it held), min and max; for meters (`total`, `total_increasing`)
  HA's `state` and `sum`, counting across meter resets (a drop of more than 10%) and ignoring
  small glitches. Statistics exist for every numeric entity, not only those with a
  `state_class`. After a restart this hour's statistics are rebuilt from today's raw file.
- **Downsampling instead of deleting.** Old data gets coarser: raw for 30 days, 5-minute for a
  year, hourly forever. No purge job; files simply age out.
- **A size budget comes first** (`budget_mb = 1024`). When history outgrows it, the oldest raw
  days go first, then the oldest 5-minute months, then hours. A 4 MB budget on a tiny device
  still holds years of hourly statistics for a typical home.

### Configurable downsampling

```toml
[history]
budget_mb = 1024
flush = "1m"            # longer is kinder to flash; a power cut loses at most this much
keep_raw = "30d"
keep_5min = "1y"
keep_hourly = "forever"
max_points = 2000       # points per graph line
downsample = "lttb"     # or "minmax" (every extreme survives) or "none"
exclude = ["sensor.*_linkquality"]

[history.entity."sensor.electricity_price"]
keep_raw = "forever"

[history.entity."sensor.*_power"]
min_interval = "30s"    # at most a reading every 30 s on disk; statistics still see them all
```

Rules match by entity id or a `*` pattern; exact ids win, then longer patterns. `record = false`
leaves an entity out.

### Queries and graphs

- **Graph lines** (`/api/enbygg/history/graph`) are thinned on the server to the screen width:
  raw readings while 5-minute statistics would be sparser than the screen allows (with
  `max_points = 2000`, up to about a week), thinned with LTTB (keeps peaks and dips) or min/max;
  otherwise the finest statistics, merged until they fit. A point that stands for a period
  carries its min and max, drawn as a band. Where raw readings are gone, statistics fill in;
  each line says which stretch has which resolution.
- **The graph page** (`/enbygg/history`, the "Graphs" panel in the sidebar): lines grouped by
  unit, on/off timelines, drag to zoom, a shared crosshair with values, a strip showing where
  each line is every reading or averages, CSV download, and storage use against the budget.
- **HA's protocol:** `history/history_during_period`, `history/stream` (the past, then live
  changes), `/api/history/period`, `recorder/statistics_during_period` (5 minutes to years, days
  and weeks in the home's time zone, with `change` for meters and unit conversion for energy,
  power and volume), `recorder/list_statistic_ids`, `recorder/get_statistics_metadata`, and the
  Energy dashboard's `energy/*` settings in `.storage/energy`. So HA's history panel,
  more-info graphs, statistics cards and Energy dashboard read enbygg's history.
- **CSV export** of readings or statistics: `/api/enbygg/history/export.csv`.

Still to come: rules that ask history (`average over 1 hour`, `stays above … for 10 min`),
forwarding a tiny device's history to a bigger enbygg, and InfluxDB/Prometheus export.

## 9. Ease of use

- **One static binary.** Default config is written on first start; no YAML is needed to see the UI.
- **Nothing needs a restart.** Config, automations and integrations reload live. See below.
- **Safe mode:** `--safe-mode` starts with no integrations.
- **Errors name the file, line and key**, and appear in the UI as repairs.
- **Import from HA (M3):** `.storage` registries (entities, devices, areas). Automations later, through a converter to DSL text (§7).
- **Upgrades can be rolled back:** the previous binary is kept next to the current one.

### Reconfiguring without restarts

Restarting Home Assistant to apply a YAML change is one of its worst habits: every integration
reconnects, automations lose their timers, and a typo can leave the house without a server. In
enbygg, changing a setting changes only what it is about.

**Today** (`crates/enbygg/src/live.rs`), `enbygg.toml` is watched, and these change live:
automations (`.rules` and `.st` files), every `[[plugin]]` instance (started, restarted with its
new section, or stopped; a rebuilt `.wasm` file counts as a change), the `[[plc_nodes.modbus]]`
devices (only the changed ones move), and turning `[plc_nodes]` on. The other sections (`[core]`,
`[http]`, `[mqtt]`, `[history]`, `[rules]`, `[demo]`, and `[plc_nodes]`' broker) still apply at
the next start, and the log says so when one changes. They are the gaps left in this section.

**How it works:**

1. **One watcher** follows `enbygg.toml` (and files it names). A change is parsed and checked as a
   whole first; if anything is wrong, nothing changes, and the error (file, line, key) is logged
   and shown as a repair. The running config stays in force.
2. **Diff by section and by item.** Each section is compared with the running one, and items in
   lists (`[[plugin]]`, `[[plc_nodes.modbus]]`, `[[dirigera]]`) by their identity (instance id,
   node + device name), not by position. Unchanged items are left alone.
3. **Each component owns its reload.** A component's `start` returns a handle with
   `reconfigure(new) -> Result<(), String>` and `stop()`. The handle applies the difference:
   - **Plugin instances:** a new one starts, a removed one stops (its entities turn unavailable,
     then go once the user removes them), a changed one restarts with the new config and keeps its
     storage, entity ids and history.
   - **PLC nodes and their Modbus devices:** a changed device gets a new `bus` message (the node
     reopens the port with the new speed or parity); its entities are kept unless its registers
     changed. Nodes stay connected.
   - **MQTT client and broker:** users and retained settings change in place; a changed address or
     port reconnects (client) or rebinds (broker), and clients reconnect on their own.
   - **History:** retention and downsampling change in place; nothing recorded is lost.
   - **HTTP and API:** users and the frontend path change in place; a new bind address or port
     opens the new listener before closing the old one.
   - **Core (`[core]`: name, location, units, time zone):** updated in place, with
     `core_config_updated` fired as HA does.
4. **Triggers:** saving the file (looked at every 2 s), and `homeassistant.reload_all` (the
   frontend's Developer tools → YAML → "All YAML configuration"), which answers with what changed
   or what is wrong.
5. **Settings pages write the same file.** Changing a setting in the UI rewrites `enbygg.toml`,
   keeping comments and order, and goes through the same path. The file stays the one source.

**Restarts that remain:** a new version of the binary (the rollback rule above covers it), and
`--safe-mode`. Restarting from the UI is possible but never required to apply a setting.

**Tests:** each component has a test that changes its section while it runs and checks that only
the changed part restarted (other entities keep their state, other connections stay up).

## 10. Compatibility and testing

- Pinned versions: HA **2026.11.2**, frontend **20261028.6**. Upgrading is a deliberate change with
  its own PR.
- **Differential tests from day one.** Recorded real-HA sessions (lean-home's fixtures and hars's
  test vectors, both Apache-2.0, credited in `NOTICE`) are replayed against enbygg, and the
  normalised messages are diffed in CI.
- Unit tests in each crate. End-to-end tests drive the WebSocket API with a real client.

## 11. Budgets

These are proposed targets, checked in CI from M1:

| Target | Binary | Idle memory | Startup to `/api/` |
|---|---|---|---|
| Tiny (MQTT, 100 entities) | ≤ 8 MiB | ≤ 10 MiB | ≤ 200 ms |
| Pi (5 integrations, 1,000 entities) | ≤ 15 MiB | ≤ 30 MiB | ≤ 500 ms |

The runtime is a single-threaded tokio runtime by default, which is enough for a home and uses less
memory. A multi-threaded runtime is a build option.

**WASM measurements:** wasmi is in, with first numbers in §6 (+1.5 MB binary, 1.4 ms per P1
telegram). Still to record against wasmtime:

- binary size added;
- idle memory with 0, 1 and 10 plugins loaded;
- per-call overhead of a host call;
- plugin cold-start time.

Pick wasmi unless it misses the tiny budget by more than 2 MiB or its call overhead exceeds 50 µs.

## 12. Milestones

| | Scope | Done when |
|---|---|---|
| **M0** | Kernel, HA API, auth, demo integration | The official frontend logs in, shows demo entities and toggles them; unit tests pass |
| **M1** | Persistence of registries (done), rules engine with Structured Text and the rules DSL (done), live monitoring, Zigbee2MQTT (done: plugin on its own device list, and a built-in broker), live reload of `enbygg.toml` (§9), differential test harness | A real Zigbee2MQTT home runs on a Pi with DSL rules; editing any setting in `enbygg.toml` applies without a restart; replay tests in CI |
| **M2** | UI rule builder and online-monitoring view (done: the PLC manager); plugin SDK, WASM plugin host (wasmi) and capability manifest (done), process plugins | An unmodified ST program runs; a DSL rule written in the UI builder runs; a sandboxed WASM integration controls a real device |
| **M3** | ESPHome, Matter, history (done), HA import, plain-English rules | Daily driver for a typical home |

## 13. Open questions

- Should we persist registries in HA's exact `.storage` formats, for a side-by-side migration path,
  or in our own? Current plan: HA's format.
- How should WASM plugins handle config flows (UI setup)? Likely declarative schemas in the manifest
  plus a `config_flow_step` export.
- Rules DSL details: the exact grammar, units (`60%`, `5 min`, `warm`) and how names resolve
  (entity name, then area, then fuzzy match with confirmation).
- How ST programs and DSL rules share named signals (global variables vs entities).
- Should enbygg ship translations? The frontend shows raw state strings without backend
  translations; M1 will extract them from the pinned HA version.
