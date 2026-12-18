# enbygg

A minimal Home Assistant core in Rust. It speaks Home Assistant's WebSocket and REST APIs, so the
official HA frontend and Companion apps work unchanged, and it is built to run on a Raspberry Pi or
a small embedded board.

Status: **M0 done, M1 in progress.** The kernel, HA API, auth, a demo integration, the rules
engine and plugins (built in or WebAssembly) work: the official HA frontend logs in, shows the
entities by area and toggles them, and rules run as `automation.*` entities. Entities, devices and
areas, and the names and rooms you give them, are kept across restarts in HA's own `.storage`
format. See [docs/design.md](docs/design.md)
for the design, comparison with other projects and the roadmap, and
[docs/architecture.md](docs/architecture.md) for a tour of the server.

[![enbygg architecture: the HA frontend and apps talk to one enbygg binary; inside, an API edge, a kernel with an event bus, a rules engine and a plugin host; plugins talk to a P1 meter and an IKEA DIRIGERA hub](docs/architecture.svg)](docs/architecture.md)

## Rules

Automations live in `config/rules/` and reload a few seconds after you save; there is nothing to
restart. Two languages, one engine:

**`.rules` files**, written the way you would say it:

```text
rule "Hallway light at night"
while motion in hallway and sun is down
  hallway light on
  keep 2 min after

when front door opens and nobody home
  notify phone "Front door opened while nobody is home!"

at 07:00 on weekdays
  kitchen ceiling on at 40%, warm
  coffee maker on for 20 min
```

**`.st` files**: IEC 61131-3 Structured Text, as on a PLC, with variables bound to entities:

```iecst
PROGRAM LivingRoom
VAR_INPUT  dark : BOOL; {entity 'sun.sun' is 'below_horizon'} END_VAR
VAR_OUTPUT lamp : BOOL; {entity 'light.living_room_lamp' brightness_pct := 50} END_VAR
VAR        hold : TOF; END_VAR
hold(IN := dark AND NOW_TOD() >= TOD#17:00:00, PT := T#10m);
lamp := hold.Q;
END_PROGRAM
```

Each `.rules` rule is translated to Structured Text, so both follow IEC 61131-3 timing and scan
semantics ([conformance table](docs/design.md#iec-61131-3-conformance)). Errors name the line and
suggest fixes; a broken file leaves the previous version running. The first start writes examples
that use the demo's entities. The `rules.monitor` action returns live values of every rule and the
Structured Text generated from `.rules` files.

## Quick start

```sh
scripts/fetch-frontend.sh          # the official HA frontend, pinned version (needs curl, python3, unzip)
cargo run --release                # serves http://localhost:8123
```

The first start writes `config/enbygg.toml` and creates the owner account `admin`, printing its
password in the log (set `ENBYGG_ADMIN_PASSWORD` to choose it). Change it under **Profile**.

```text
enbygg [--config DIR] [--frontend DIR] [--port N] [--safe-mode] [--verbose]
enbygg plugins     # list the built-in plugins and their settings
```

## Areas and devices

Integrations and plugins put their entities on devices, and a device that knows its room (an IKEA
hub's, the demo's) lands in that area. Change names, icons and areas under **Settings → Areas** and
**Devices & entities**; changes are saved in `config/.storage/core.*_registry` and apply at once.
Service calls can target an area or a device, and rules can name things by area: `while motion in
attic` / `attic light on` finds the motion sensor and the light in the Attic, whatever they are
called. An entity whose integration is gone, or not started yet, shows as `unavailable` instead of
disappearing.

## Plugins

Devices come in through plugins. Each `[[plugin]]` section in `enbygg.toml` starts one instance:

```toml
[[plugin]]
use = "p1"              # a plugin built into enbygg (`enbygg plugins` lists them)
host = "192.168.1.60"

[[plugin]]
wasm = "plugins/my-device.wasm"   # or a WebAssembly plugin, run sandboxed
host = "192.168.1.70"
```

A plugin is a state machine written against the [`enbygg-plugin`](crates/enbygg-plugin) SDK:
events go in (bytes arrived, HTTP reply, timer, a command for one of its entities) and actions
come out (add an entity, publish a state, connect, send, set a timer). It never does I/O itself,
so the same code runs compiled in, sandboxed as `.wasm`, or in a test with no network. The host
checks every connection against the plugin's manifest, pins TLS certificates, and restarts a
crashed plugin with its entities `unavailable` meanwhile. See [docs/design.md](docs/design.md) §6.

Two plugins are included as examples:

### P1 / HAN electricity meter (`use = "p1"`)

For meters with a P1 or HAN port whose DSMR telegrams are re-sent on TCP by a reader (ser2net,
ESP-based P1 dongles, "telnet" P1 gateways):

```toml
[[plugin]]
use = "p1"
host = "192.168.1.60"
port = 23            # default
# name = "Meter"     # optional prefix for the sensor names
```

Sensors appear on the first telegram: energy import and export (total and per tariff), power
import, export and net (`sensor.power` goes negative when exporting), per-phase power, voltage
and current, reactive power and energy, gas or water from M-Bus sub-meters, tariff and
power-failure counts. Energy sensors are `total_increasing`, so they work in the energy
dashboard. Telegrams that fail their CRC are dropped; a reader that goes quiet for a minute is
reconnected.

### IKEA DIRIGERA (`use = "dirigera"`)

```toml
[[plugin]]
use = "dirigera"
host = "192.168.1.40"
```

On first start the log (and an `enbygg_plugin_notice` event) asks you to press the action
button on the bottom of the hub. The token and the hub's certificate are then saved in
`config/.storage/enbygg.plugin.dirigera-<host>` (readable by you only), and later connections
accept only that certificate. A refused token starts pairing again; a changed certificate stops
the plugin and says which file to delete to pair afresh.

- **Devices:** lights (on/off, brightness, colour temperature), plugs with power and energy,
  motion, door/window, water-leak, environment and light sensors, and battery levels, named as
  in the IKEA app, so rules can say `sofa lamp on`. Each hub device is a device in enbygg, and
  its IKEA room becomes an area the first time it is seen, so `living room lights` works too. Blinds and speakers are not supported yet.
- **Live updates** over the hub's event stream; commands go to the hub one attribute at a time,
  in order.
- The hub's API is unofficial; the plugin follows the community libraries and is tested against
  a mock hub over real TLS, not yet against a real hub.

The older `[[dirigera]] host = "…"` form still works.

### Building the WebAssembly versions

```sh
rustup target add wasm32-unknown-unknown   # once
scripts/build-plugins.sh                    # dist/plugins/p1.wasm, dist/plugins/dirigera.wasm
```

## Layout

| Crate | What it is |
|---|---|
| `crates/enbygg-core` | Kernel: event bus, state machine, services, entity registry, typed domains |
| `crates/enbygg-ha-api` | HA WebSocket and REST APIs, auth, frontend serving |
| `crates/enbygg-rules` | Rules engine: Structured Text compiler, bytecode VM, IEC function blocks and tasks, runner |
| `crates/enbygg-rules-dsl` | The `.rules` language, translated to Structured Text |
| `crates/enbygg-plugin` | Plugin SDK: events, actions, entity types, test harness, WebAssembly export |
| `crates/enbygg-plugin-host` | Runs plugins natively or in wasmi; network with manifest checks and pinned TLS; supervision |
| `plugins/p1` | P1/HAN electricity meters (DSMR telegrams over TCP) |
| `plugins/dirigera` | IKEA DIRIGERA hub: pairing, devices, live events |
| `crates/enbygg-demo` | Demo lights, switch, sensors, person and `notify.phone`; the reference integration |
| `crates/enbygg` | The binary |

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo run --release -p enbygg-rules --example bench   # rules engine timing
scripts/build-plugins.sh   # WebAssembly plugins; the host tests then also run them sandboxed
```

End-to-end checks against a running server are in [tests/e2e](tests/e2e).

## License

Apache-2.0. Not affiliated with or endorsed by Home Assistant.
