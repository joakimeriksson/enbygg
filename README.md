# enbygg

A small, fast home automation core in Rust. It speaks Home Assistant's WebSocket and REST APIs,
so Home Assistant's web interface and phone app work with it, and it is built to run on a
Raspberry Pi or a small Proxmox container, in about 30 MB of memory.

**[Read the guide](docs/guide/index.md)**: install, configuration, devices, automations, history,
backups and troubleshooting. The same guide is built into enbygg, under **Docs** in the sidebar.

[![enbygg architecture: the HA frontend and apps talk to one enbygg binary; inside, an API edge, a kernel with an event bus, a rules engine and a plugin host; plugins talk to hubs, meters and devices](docs/architecture.svg)](docs/architecture.md)

## What it does

- **Automations that read like what you mean**, in `.rules` files, or IEC 61131-3 Structured
  Text when you want full control. One engine, with a PLC page that shows live values, an editor
  that checks as you type and a simulator. [Automations](docs/guide/automations.md),
  [tutorial](docs/tutorial.md), [playground](https://joakimeriksson.github.io/enbygg/play/).

  ```text
  rule "Hallway light at night"
  while motion in hallway and sun is down
    hallway light on
    keep 2 min after
  ```

- **No restarts.** Edit `enbygg.toml`, a rule or a program, and only what changed restarts, within
  seconds. A mistake is refused with what's wrong, and the running setup stays.
- **Devices** through plugins, built in or sandboxed as WebAssembly: IKEA DIRIGERA, Philips Hue,
  Zigbee2MQTT (with enbygg as the MQTT broker), Z-Wave (its own implementation, no Z-Wave JS),
  Shelly, MQTT discovery, P1/HAN meters, Modbus, ntfy notifications. [Devices and plugins](docs/guide/plugins/index.md).
- **History** in a compressed store (about 2 bytes a reading) with averages as it ages and a
  size budget; Home Assistant's history and Energy pages work, and enbygg's Graphs page shows any
  sensor over a day or a year. [History and graphs](docs/guide/history.md).
- **PLC nodes**: Structured Text running on ESP32 boards with relays and RS-485, deployed and
  watched from enbygg, and running on when the network is down. [PLC nodes](docs/plc-nodes.md).

Status: **M0 done, M1 in progress.** See [docs/design.md](docs/design.md) for the design, the
comparison with other projects and the roadmap, and [docs/architecture.md](docs/architecture.md)
for a tour of the server.

## Quick start

```sh
scripts/fetch-frontend.sh          # Home Assistant's web interface, pinned version
cargo run --release                # serves http://localhost:8123
```

The first start writes `config/enbygg.toml` and creates the owner account `admin`, printing its
password in the log (set `ENBYGG_ADMIN_PASSWORD` to choose it). Then follow
[Install and first start](docs/guide/install.md).

## Layout

| Crate | What it is |
|---|---|
| `crates/enbygg` | The binary: config, command line, wiring; every optional part is a feature |
| `crates/enbygg-core` | Kernel: event bus, state machine, services, registries, typed domains |
| `crates/enbygg-ids` | Entity ids and slugs, shared by the kernel and the rules languages |
| `crates/enbygg-ha-api` | HA WebSocket and REST APIs, login, frontend files (with Home Assistant's links taken out); enbygg's Graphs, PLC, heat-pump and docs pages |
| `crates/enbygg-docs` | The user guide (`docs/`), built into the binary and served at `/docs` |
| `crates/enbygg-history` | History: compressed time-series store, downsampling, size budget, statistics, graph queries |
| `crates/enbygg-rules` | Rules engine: Structured Text compiler, bytecode VM, IEC function blocks and tasks, runner |
| `crates/enbygg-rules-dsl` | The `.rules` language, translated to Structured Text |
| `crates/enbygg-plc-node` | A PLC node's logic (ESP32): deployed programs, direct I/O, safe outputs, signed MQTT; no I/O of its own |
| `crates/enbygg-plc-nodes` | enbygg's side of its PLC nodes: finds them over MQTT, deploys, forwards states and calls; a simulated node to try it |
| `crates/enbygg-rules-wasm` | The rules engine for the browser: the docs site's playground |
| `crates/enbygg-plugin` | Plugin SDK: events, actions, entity types, test harness, WebAssembly export |
| `crates/enbygg-plugin-host` | Runs plugins natively or in wasmi; network and serial ports with manifest checks, pinned TLS; supervision |
| `crates/enbygg-mqtt` | MQTT 3.1.1 packets and topic filters, no I/O (shared by broker and plugins) |
| `crates/enbygg-mqtt-broker` | The built-in MQTT broker |
| `crates/enbygg-modbus` | Modbus RTU and TCP frames, no I/O or `std` (also for ESP32 firmware) |
| `crates/enbygg-zwave` | Z-Wave Serial API frames and command classes, no I/O |
| `crates/enbygg-demo` | Demo lights, switch, sensors, person and `notify.phone`; the reference integration |
| `plugins/p1` | P1/HAN electricity meters (DSMR telegrams over TCP) |
| `plugins/dirigera` | IKEA DIRIGERA hub: pairing, devices, live events |
| `plugins/hue` | Philips Hue Bridge (API v2): pairing, lights and sensors, live event stream |
| `plugins/zigbee2mqtt` | Zigbee devices through Zigbee2MQTT's own device list |
| `plugins/mqtt` | Devices that announce themselves over MQTT (HA discovery) |
| `plugins/modbus` | Modbus devices described by profiles (Systemair SAVE included) |
| `plugins/shelly` | Shelly plugs, relays and meters over their local API, all generations |
| `plugins/zwave` | Z-Wave devices through a USB stick: interview, lifeline, sleeping devices, pairing |
| `plugins/ntfy` | Phone notifications through ntfy |

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md) for the full checklist and where code goes, and
[docs/writing-plugins.md](docs/writing-plugins.md) to add a device.

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
python3 scripts/check-architecture.py   # the crate layers, I/O-free crates, plugin naming
scripts/build-plugins.sh                # WebAssembly plugins; the host tests then also run them sandboxed
cargo run --release -p enbygg-rules --example bench   # rules engine timing
```

End-to-end checks against a running server are in [tests/e2e](tests/e2e). The user guide is in
[docs/guide](docs/guide/index.md); see CONTRIBUTING.md for keeping it up to date.

## License

Apache-2.0. Not affiliated with or endorsed by Home Assistant.
