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
| `enbygg-rules`, `enbygg-rules-dsl` | Rules engine (IR + VM) and the rules DSL (§7) | M1 |
| `enbygg-rules-st`, `enbygg-rules-ha` | IEC 61131-3 Structured Text and HA YAML front ends (§7) | M2 |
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

enbygg separates **how a rule is written** from **how it runs**. Every way of writing rules compiles
to one intermediate representation (IR), and one engine runs it.

```
 rules DSL ─┐
 IEC 61131-3 ST ─┤
 UI rule builder ─┼──► compiler ──► Rule IR ──► engine (in enbygg-core's event loop)
 plain English (LLM) ─┤          (typed,                 │
 HA automations.yaml ─┘           checked)               └─► service calls, desired states
```

### The IR is a PLC-style dataflow program

Home automation logic is mostly what PLCs do well. "On while motion, off 5 min after" is an
off-delay timer (TOF). "Once per press" is a rising-edge detector (R_TRIG). "Alarm until reset" is
a set/reset latch (SR). So the IR is a small typed dataflow language:

- **Signals:** typed slots (`BOOL`, `NUM`, `TEXT`, `TIME`, `DURATION`) in a flat array per program.
  *Input* signals are bound to entity states or attributes (`binary_sensor.hallway_motion` → `BOOL`,
  `sensor.outdoor_temperature` → `NUM`), to time (`sun is down`, `07:00..22:00`, weekday) or to events.
- **Expressions** are compiled to straight-line bytecode over slots: no allocation, no parsing at
  run time, no Jinja.
- **Function blocks with state:** IEC 61131-3's standard set (TON, TOF, TP, R_TRIG, F_TRIG, SR, RS,
  CTU, CTD) plus home ones: `debounce`, `hysteresis`, `schedule`, `presence`.
- **Outputs:**
  - *level* outputs: "this light should be on at 60%". The engine writes a level output only when it
    changes, and owns that light while the condition holds.
  - *edge* actions: "on rising edge, notify phone".

### Execution: event-driven, PLC-equivalent

A PLC scans its whole program every few milliseconds. That wastes CPU in a home, where nothing
happens most of the time. The enbygg engine:

- keeps an index from each entity to the programs that read it. A state change marks only those
  programs dirty;
- re-runs a dirty program's compiled code until its outputs are stable (a fixpoint). For programs
  without side effects inside a scan, that gives the same results as a cyclic scan;
- keeps timers in one min-heap. The engine sleeps until the next deadline, so idle CPU is zero;
- offers optional cyclic tasks (`TASK fast (INTERVAL := T#100ms)`) for imported PLC code that
  expects them;
- runs in one task on the kernel's *lossless* bus feed, so no change is ever skipped. Changes that
  arrive together are evaluated as one batch.

Targets: under 2 µs to evaluate a typical rule after a state change on a Pi 4; 10,000 rules within
the Pi budget; zero allocations on the evaluation path.

### Actuator ownership and manual override

HA gives no help when two automations fight over one light, or when a person switches off a light
an automation turned on. enbygg handles both:

- **Owner:** each level output has one owner (a rule). A second rule driving the same output is a
  compile-time error unless priorities are declared.
- **Override:** a manual change (one whose context did not come from the engine) suspends the
  owning rule for that output until the rule's condition next turns false and then true again.
  This is configurable per rule (`override: until next trigger | for 30 min | never`).

### Explainability, like PLC online monitoring

The IR is a dataflow graph, so every node has a current value. The rule view shows the program
with live values: green for true and red for false, each timer's remaining time, and the last
evaluation of each condition. "Why didn't it fire?" is answered by reading the screen. Every
service call carries a context whose parent is the triggering change, so the logbook can say
*"Hallway light on: rule hallway-motion, because Hallway motion detected at 21:03"*.

### Ways to write rules

1. **The rules DSL:** the native, readable format. One rule per idea, entities by name or area,
   resolved and checked when saved, and errors that suggest fixes.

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

2. **IEC 61131-3 Structured Text (ST):** classic PLC programs loaded as they are. Variables are bound
   to entities with pragmas, and standard function blocks map one-to-one onto the IR. The first
   DSL rule above is exactly this program:

   ```iecst
   PROGRAM HallwayLight
   VAR_INPUT
     motion   : BOOL; {entity 'binary_sensor.hallway_motion'}
     sun_down : BOOL; {expr 'sun is down'}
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
3. **UI rule builder:** a panel in the HA frontend that edits rules through the same IR. It renders
   back to DSL text, so UI and text edits round-trip.
4. **Plain English, optional:** *"turn on the hallway light when there's motion after sunset, off 5
   minutes later"* becomes DSL text through a language model, local or via an API. It is shown for
   review before saving, and is off by default.
5. **HA `automations.yaml` import:** for migration. Triggers, conditions and actions translate to
   the IR. Templates are supported where the template subset can be compiled; anything else is
   reported, never silently dropped.

Rules are exposed as `automation.*` entities, so the HA frontend can switch them on and off and
trigger them. Saving a rule file recompiles and swaps that program live. Its function blocks keep
their state when the variable still exists with the same type, as a PLC online change does.

### Crates

| Crate | Purpose |
|---|---|
| `enbygg-rules` | IR, bytecode VM, function blocks, engine, scheduler, ownership |
| `enbygg-rules-dsl` | The rules DSL: parser, name resolution, compiler, pretty-printer |
| `enbygg-rules-st` | IEC 61131-3 Structured Text front end |
| `enbygg-rules-ha` | HA `automations.yaml` import |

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
| **M1** | Persistence, rules engine and rules DSL with live monitoring, MQTT discovery and Zigbee2MQTT, differential test harness | A real Zigbee2MQTT home runs on a Pi with DSL rules; replay tests in CI |
| **M2** | Structured Text and HA YAML front ends, UI rule builder; WASM plugin host (wasmi), capability manifest, process plugins | An unmodified ST program and an imported HA automation run; a sandboxed WASM integration controls a real device |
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
