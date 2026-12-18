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
   HA version (see §9).
2. **Small and fast.** Budgets are enforced in CI (§10).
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
| `enbygg-rules`, `enbygg-rules-dsl` | Rules engine with IEC 61131-3 Structured Text, and the rules DSL (§7) | M1 (done) |
| `enbygg-rules-ha` | HA `automations.yaml` import (§7) | M2 |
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
   ESPHome, Matter (via Matter Server), Hue, IKEA DIRIGERA. They implement the domain traits
   directly.

   **IKEA DIRIGERA (`enbygg-dirigera`, done).** It uses the hub's local API, which is unofficial;
   this follows the community libraries and has not yet been checked against a real hub. Behaviour:
   - **Pairing:** PKCE plus a press of the hub's action button, either on start or with
     `enbygg pair-dirigera HOST`.
   - **TLS:** rustls with *ring*, so no C toolchain is needed. The hub's self-signed certificate is
     pinned on first use, and a changed certificate is refused with a request to pair again.
   - **Devices:** lights (on/off, brightness, colour temperature), plugs (plus power and energy),
     motion, open/close, water-leak, environment and light sensors, and the battery level of
     everything. Blinds and speakers are not supported yet.
   - **Events:** live over the hub's WebSocket. Disconnects mark entities `unavailable`, and enbygg
     reconnects with backoff.
   - **Cost:** adds about 1.1 MB to the release binary.

   It is tested against a mock hub that speaks the same API.
2. **WASM plugins (M2)** for the long tail, and safe to install:
   - Runtime: [wasmi](https://github.com/wasmi-labs/wasmi), an interpreter, not wasmtime. Integration
     code mostly waits on I/O, so interpreter speed is fine. A much smaller binary is the point, and
     it must be measured (§10).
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
 UI builder / plain English / HA YAML ────┘   (typed,          (per program   (event-driven,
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
live values, timer elapsed times, scan count, overruns and status. The planned rule view in the
frontend shows the same as a PLC IDE's online view: the program with true/false and remaining times
inline, so "why didn't it fire?" is answered by reading the screen. Each rule is an `automation.*`
entity (state `on`, `off`, or `unavailable` with the error), so the HA frontend can switch rules on
and off and trigger them.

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
5. **HA `automations.yaml` import:** for migration. Triggers, conditions and actions translate to
   ST. Templates are supported where the template subset can be compiled; anything else is
   reported, never silently dropped.

Rules are exposed as `automation.*` entities, so the HA frontend can switch them on and off and
trigger them. Saving a rule file recompiles and swaps that program live. Its function blocks keep
their state when the variable still exists with the same type, as a PLC online change does.

### Crates

| Crate | Purpose |
|---|---|
| `enbygg-rules` | ST parser and compiler, bytecode VM, standard function blocks, engine and IEC tasks, runner (files, live reload, `automation.*` entities, RETAIN) |
| `enbygg-rules-dsl` | The rules DSL: parser, name resolution, translation to ST |
| `enbygg-rules-ha` | HA `automations.yaml` import (M2) |

## 8. Ease of use

- **One static binary.** Default config is written on first start; no YAML is needed to see the UI.
- **Nothing needs a restart.** Config, automations and integrations reload live (M1+).
- **Safe mode:** `--safe-mode` starts with no integrations.
- **Errors name the file, line and key**, and appear in the UI as repairs.
- **Import from HA (M3):** `.storage` registries; `automations.yaml` through the rules engine (§7).
- **Upgrades can be rolled back:** the previous binary is kept next to the current one.

## 9. Compatibility and testing

- Pinned versions: HA **2026.11.2**, frontend **20261028.6**. Upgrading is a deliberate change with
  its own PR.
- **Differential tests from day one.** Recorded real-HA sessions (lean-home's fixtures and hars's
  test vectors, both Apache-2.0, credited in `NOTICE`) are replayed against enbygg, and the
  normalised messages are diffed in CI.
- Unit tests in each crate. End-to-end tests drive the WebSocket API with a real client.

## 10. Budgets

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

## 11. Milestones

| | Scope | Done when |
|---|---|---|
| **M0** | Kernel, HA API, auth, demo integration | The official frontend logs in, shows demo entities and toggles them; unit tests pass |
| **M1** | Persistence, rules engine with Structured Text and the rules DSL (done), live monitoring, MQTT discovery and Zigbee2MQTT, differential test harness | A real Zigbee2MQTT home runs on a Pi with DSL rules; replay tests in CI |
| **M2** | HA YAML import, UI rule builder and online-monitoring view; WASM plugin host (wasmi), capability manifest, process plugins | An unmodified ST program and an imported HA automation run; a sandboxed WASM integration controls a real device |
| **M3** | ESPHome, Matter, recorder and history, HA import, plain-English rules | Daily driver for a typical home |

## 12. Open questions

- Should we persist registries in HA's exact `.storage` formats, for a side-by-side migration path,
  or in our own? Current plan: HA's format.
- How should WASM plugins handle config flows (UI setup)? Likely declarative schemas in the manifest
  plus a `config_flow_step` export.
- Rules DSL details: the exact grammar, units (`60%`, `5 min`, `warm`) and how names resolve
  (entity name, then area, then fuzzy match with confirmation).
- How ST programs and DSL rules share named signals (global variables vs entities).
- Should enbygg ship translations? The frontend shows raw state strings without backend
  translations; M1 will extract them from the pinned HA version.
