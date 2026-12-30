# enbygg server architecture

One Rust binary that speaks Home Assistant's API. The official frontend sits on top, a small kernel
in the middle, and the rules engine and plugins hang off its event bus.

![enbygg architecture: clients on top talk to one enbygg binary over HA's WebSocket and REST API. Inside, the API edge calls the kernel; the kernel's event bus connects the state machine, services, registries and typed domains to the rules engine and the plugin host. Plugins talk to a P1 meter and an IKEA DIRIGERA hub; registries are saved to config/.storage. ESPHome and Matter are next.](architecture.svg)

Everything inside the rust outline is one process. The event bus is the only path between the
parts: the frontend, the rules engine and the plugins all see the same state changes, in the same
order. The dashed box is the next milestone. The design behind it, and the reasons for each choice,
are in [design.md](design.md).

## The parts

- **API edge** (`enbygg-ha-api`): HA's login flow and tokens, the WebSocket and REST APIs (state
  changes go out as compressed diffs), the official frontend's files with enbygg's logo and rust
  theme, and the Settings pages' commands for entities, devices and areas. HA's Jinja templates are
  left out on purpose.
- **Kernel** (`enbygg-core`):
  - **State machine.** Each write swaps a pointer, so readers never copy a state. HA's rules are
    kept: an unchanged value only bumps `last_reported`.
  - **Services.** Each call runs in its own task, so a bug in an integration becomes an error for
    that call instead of a crash. Area and device targets expand to their entities.
  - **Registries.** Entities, devices and areas, with the names and rooms you give them, saved in
    HA's own `.storage` format a second after a change.
  - **Typed domains.** Light, switch, sensor, binary_sensor, select, notify and sun check their
    inputs and build HA's attributes, so integrations never write HA JSON by hand.
  - **Event bus.** Lossy, bounded channels for API clients (one that falls behind resyncs);
    lossless, ordered channels for the rules engine.
- **Rules** (`enbygg-rules`, `enbygg-rules-dsl`): `.rules` files and IEC 61131-3 Structured Text
  (`.st`) compile to one program format. The engine keeps the standard's timer and edge semantics,
  but runs a program only when something it reads changes, with all timers in one queue. Rules
  show up as `automation.*` entities.
- **History** (`enbygg-history`): records every change in a compressed store with a size budget,
  keeps raw readings for 30 days, then 5-minute and hourly averages. It answers HA's history,
  statistics and energy commands, and draws enbygg's Graphs page with configurable downsampling.
- **Plugin host** (`enbygg-plugin-host`): runs plugins built in (native Rust) or sandboxed
  (WebAssembly, from the same source). A plugin only reacts to events and asks for actions; the
  host does all network I/O, allows only the hosts the plugin declares, caps a sandboxed plugin at
  32 MiB and a step limit, and restarts one that crashes.

## Small enough for a Raspberry Pi

| | |
|---|---|
| **7.2 MB** | release binary, with eight plugins, history and the WebAssembly runtime |
| **9 MiB** | memory while serving the frontend and reading two meters (M1 build) |
| **~1 µs** | from a state change to a rule's command, with 1 to 10,000 rules |
| **63 µs / 1.4 ms** | per P1 telegram, built in / sandboxed |
| **232** | tests, plus end-to-end runs against the real HA frontend |

Measured on a MacBook with release builds; Raspberry Pi numbers are still to come. Home Assistant
itself used about 200 to 320 MiB in the other projects' tests.

## Two journeys through the server

**A meter reading reaches your dashboard**

1. **P1 meter** sends a telegram over TCP; the plugin host receives the bytes.
2. **P1 plugin** checks the checksum, parses up to 38 kinds of value and asks for sensor updates.
3. **State machine** swaps in the new state, keeping HA's rules for unchanged values.
4. **Event bus** hands the same change to every subscriber, in order.
5. **Rules engine** runs only the programs that read that sensor.
6. **API edge** pushes a compressed diff, and the frontend redraws the card.

**You tap a lamp in the frontend**

1. **Frontend** sends `light.turn_on` for an area or an entity.
2. **Services** expand the area to its lights and run the call in its own task.
3. **Light domain** checks brightness and colour, then calls the lamp's owner.
4. **Plugin host** passes the command to the DIRIGERA plugin, which answers with requests.
5. **Host network** sends them to the hub over pinned TLS, one attribute at a time.
6. **Hub event** confirms the change, and the new state flows back over the bus.

## The crates

| Crate | What it does | Status |
|---|---|---|
| `enbygg` | The binary: config, command line, starts everything, saves on shutdown | done |
| `enbygg-core` | Kernel: event bus, state machine, services, registries, typed domains | done |
| `enbygg-ha-api` | HA's WebSocket and REST APIs, login, frontend files, Settings pages; enbygg's own pages | done |
| `enbygg-history` | History store, downsampling, statistics, energy, graphs | done |
| `enbygg-rules` | Rules engine with IEC 61131-3 Structured Text and standard timers | done |
| `enbygg-rules-dsl` | The readable `.rules` language, compiled to the same programs | done |
| `enbygg-rules-wasm` | The same engine in the browser, for the playground | done |
| `enbygg-plugin` | Plugin SDK: events in, requests out, no I/O of its own | done |
| `enbygg-plugin-host` | Runs plugins natively or in WebAssembly, does their networking | done |
| `plugins/*` | P1 meters, DIRIGERA, Hue, Zigbee2MQTT, MQTT devices, Modbus, Shelly, Z-Wave, ntfy | done |
| `enbygg-mqtt`, `enbygg-mqtt-broker` | MQTT packets without I/O, and a built-in broker | done |
| `enbygg-modbus` | Modbus frames without I/O or `std`; also builds for ESP32 firmware | done |
| `enbygg-zwave` | Z-Wave Serial API frames and command classes without I/O | done |
| process plugins | Plugins as separate programs (Python, Node), same events and actions | planned |
| ESPHome, Matter | Native protocol support | planned |

The rules for which crate may use which, and where new code goes, are in
[CONTRIBUTING.md](https://github.com/joakimeriksson/enbygg/blob/main/CONTRIBUTING.md).

Figures are from December 2026. The diagram above predates the history store and the newer plugins.
