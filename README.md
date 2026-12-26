# enbygg

A minimal Home Assistant core in Rust. It speaks Home Assistant's WebSocket and REST APIs, so the
official HA frontend and Companion apps work unchanged, and it is built to run on a Raspberry Pi or
a small embedded board.

Status: **M0 done, M1 in progress.** The kernel, HA API, auth, a demo integration, the rules
engine and plugins (built in or WebAssembly) work: the official HA frontend logs in, shows the
entities by area and toggles them, and rules run as `automation.*` entities. Entities, devices and
areas, and the names and rooms you give them, are kept across restarts in HA's own `.storage`
format. Zigbee devices appear through Zigbee2MQTT, read from its own device list, and enbygg can
be its MQTT broker. History is recorded in a small compressed store (about 2 bytes a reading),
so HA's history panel and Energy dashboard work, and enbygg's own Graphs page shows any sensor
over a day or a year. See [docs/design.md](docs/design.md)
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

when bathroom humidity goes above 70
  set ventilation to high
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
suggest fixes. In a `.rules` file, a rule with a problem is left out and the others run; it starts
by itself when the device it names appears. A Structured Text file with an error leaves its
previous version running. When two files drive the same device continuously (`while` rules,
bound outputs), the editor and the log say so before they fight over it. The first start writes
examples that use the demo's entities.

The **PLC** page in the sidebar manages them: every program's live values inline in its logic,
timers counting down, online writes, start/stop/run once, and an editor with syntax highlighting
that checks as you type, explains the word under the cursor, and runs the file as soon as you save
it. New files start from templates filled in with your own devices. The **Try it** tab runs a file
against simulated devices on a clock of its own (1×, 10×, 60×), so you can flip inputs and watch
what the program would do without touching anything real.

**New to this? Start with the [tutorial](docs/tutorial.md)**: from a first rule to a PLC program
with timers, edges and counters. The **[rules playground](https://joakimeriksson.github.io/enbygg/play/)** runs the same engine in
your browser (compiled to WebAssembly) against a simulated house, so you can try rules without
installing anything.
To run a program on an ESP32 instead, see [PLC nodes](docs/plc-nodes.md).

**Cyclic PLC programs run event-driven.** A program on a 100 ms task would scan 864,000 times a
day; enbygg skips the scans that would change nothing and wakes the program only when an input
changes, a timer falls due or a watched time of day arrives, always on the task's own ticks. The
calls it makes are identical to scanning every cycle, which the tests check against the cyclic
semantics; in a simulated day the scans drop by 99.92 %
([how and why](docs/design.md#cyclic-plc-programs-run-event-driven-with-identical-results)).
Programs that can't be converted (they read a timer's `ET`, or never come to rest) keep scanning
every cycle, and the PLC page says why.

## History and graphs

enbygg records every state change in `config/history/`, compressed to about 2 bytes a reading,
and keeps averages as data gets older: every reading for 30 days, 5-minute averages for a year,
hourly averages forever. A size budget (1 GB by default) caps it all; when history outgrows it,
the oldest readings go first. Nothing to purge, no database to repair.

- **Graphs** in the sidebar: pick sensors by name or room, choose a range or drag across a graph
  to zoom, hover for values. Long ranges show averages with the lowest and highest values as a
  band; a strip under each graph shows where it is every reading and where averages. CSV
  download, and how much the history takes.
- **Energy** and **History** in the sidebar are Home Assistant's own pages, fed from the same
  store. The Energy page walks you through its setup the first time (later changes:
  `/config/energy`): a P1 meter's "Energy import" and "Energy export" are the grid connection; plugs with
  energy sensors are individual devices.

All of it is configurable:

```toml
[history]
budget_mb = 1024
keep_raw = "30d"          # every reading
keep_5min = "1y"          # 5-minute averages
keep_hourly = "forever"   # hourly averages
flush = "1m"              # how often to write; longer is kinder to SD cards
downsample = "lttb"       # how graphs thin readings: "lttb", "minmax" or "none"
exclude = ["sensor.*_linkquality"]

[history.entity."sensor.*_power"]
min_interval = "30s"      # store at most one reading every 30 s (averages still see them all)
```

To try the graphs with a week of made-up data:
`cargo run --release -p enbygg-history --example seed_demo -- /tmp/try/config`, then
`enbygg --config /tmp/try/config`.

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
enbygg list ngenic # what a plugin can reach: here, an Ngenic account's Tune systems and nodes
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
checks every connection against the plugin's manifest, pins TLS certificates of devices on your
network (or checks a public server's certificate the way a browser does), and restarts a
crashed plugin with its entities `unavailable` meanwhile. See [docs/design.md](docs/design.md) §6.

These plugins are included:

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

### Philips Hue

```toml
[[plugin]]
use = "hue"
host = "192.168.1.30"   # the Hue Bridge
```

On first start, press the round link button on the bridge when the log asks. enbygg gets its own
key, so the Hue app and other systems paired with the bridge keep working. Lights (on/off,
brightness, colour temperature), motion, temperature, light level and contact sensors, batteries
and dimmer buttons appear with their Hue names and rooms, and change live over the bridge's event
stream. Tested against recorded API responses, not yet against a real bridge.

### Ngenic Tune (`use = "ngenic"`)

[Ngenic Tune](https://ngenic.se) smart thermostats, and Ngenic Track meters, through Ngenic's
cloud API. Create a personal access token at [developer.ngenic.se](https://developer.ngenic.se):

```toml
[[plugin]]
use = "ngenic"
token = "…"          # personal access token
# tunes = ["…"]      # Tune systems to use (UUIDs); default: every one on the account
# nodes = ["…"]      # nodes to read (UUIDs); default: every node of those Tune systems
# interval = 300     # seconds between polls (at least 60); nodes report every 5 minutes
```

An account can reach any number of Tune systems. To choose, list what the token can see:

```text
$ enbygg list ngenic                  # uses the token in enbygg.toml; or add token=…
Ngenic account: 2 Tune systems, 2 used ([x])
[x] Villa Rosebud  f453152b-98d9-e611-80c3-0123456789ab  online
    [x] Ngenic gateway  f253152b-…  no measurements
        [x] Ngenic controller  c253152b-…  temperature_C, control_value_C
        [x] Vardagsrum sensor  78668e1c-…  temperature_C, humidity_relative_percent  (room Vardagsrum, setpoint 21.5 °C)
[x] Sommarstuga  a453152b-98d9-e611-80c3-0123456789ab  offline
    …
To choose, put these in the [[plugin]] section with use = "ngenic" in enbygg.toml …
tunes = ["f453152b-…", "a453152b-…"]
nodes = ["c253152b-…", "78668e1c-…", …]
```

Copy the `tunes` and `nodes` lines into the `[[plugin]]` section, remove what you do not want,
and restart enbygg. A UUID may be shortened to its first 8 characters. `[x]` marks what the
current settings use, so running the command again checks a choice. Give it the same
`--config DIR` as the server when that is not `./config`. The running plugin logs the same tree
when it starts, and every 6 hours.

Each measurement of a chosen node that has data becomes a sensor: room temperature, humidity
and target temperature, the outdoor temperature and control values (from the controller), and
from a Track power and, depending on what it is connected to, current and voltage per phase
(electricity) or flow and supply and return temperature (heat). A Track lists all 13 types
whatever it measures, so after each discovery every type is asked for once and only those with
a value become sensors and are polled. Room sensors land in their Ngenic room; Tracks are named
"Ngenic Track electricity" or "Ngenic Track heat", with the UUID's first 8 characters added
when two would share a name. The setpoint of each room whose sensor is chosen, the battery,
radio signal and connectivity of each chosen node, and whether each chosen Tune's gateway is
online are sensors too. When more than one Tune is used, names start with the Tune's name.

Both kinds of Track, optical (on an electricity or district heating meter) and HAN (on an
electricity meter's HAN port), also get energy counters: "… energy" and, where the meter
reports any, "… produced energy", in kWh. They are `total_increasing`, so they can be chosen in
the Energy dashboard: an electricity Track as grid consumption (and return to grid), a heat
Track as gas, where HA puts district heating in kWh. Ngenic has no meter reading, only energy
per hour, so a counter starts at 0 when the plugin first sees it and adds the hours from then
on; it is saved with the plugin's state and carries on after a restart, including the hours
enbygg was down (up to a week). An hour is final once it is 3 hours old; data that a Track
delivers later than that, after being offline, is not counted.

Ngenic allows 40 requests a minute per user, shared with the Ngenic app, so the plugin sends
at most one every 2 seconds; on an HTTP 429 it pauses a minute and carries on. A poll of an
account with three Tune systems and 22 nodes takes about two minutes; choosing fewer nodes
makes it quicker.

- **Read-only for now.** Setting a room's target temperature (`PUT /rooms/{room}`) needs a
  number entity, which plugins cannot create yet.
- Entities of a Tune or node you stop using stay, `unavailable`; delete them under
  **Settings → Entities**.
- A refused token stops the plugin and says so.
- Requests are verified against public certificate authorities, unlike the LAN plugins, which
  pin their device's certificate. Written against Ngenic's OpenAPI description v3.0.0, tested
  against a fake API, and run against a real account with three Tune systems, Tracks on
  electricity and heat, and 22 nodes.

### Zigbee devices through Zigbee2MQTT

[Zigbee2MQTT](https://www.zigbee2mqtt.io) runs a Zigbee USB stick and publishes every paired
device, with what it can do, on MQTT. enbygg reads that device list directly
(`zigbee2mqtt/bridge/devices`): lights, plugs and sensors appear with their names, units and
availability, with no templates and nothing to set up per device. A friendly name like
`Kök/Taklampa` puts the device "Taklampa" in the room Kök.

Turn on enbygg's built-in broker and point Zigbee2MQTT at this machine; no separate Mosquitto
needed:

```toml
[mqtt]
broker = true          # listens on port 1883
[mqtt.users]           # optional, but without logins anyone on the network may connect
zigbee2mqtt = "pick-a-password"
```

In Zigbee2MQTT's `configuration.yaml`, set `mqtt.server: mqtt://<enbygg's address>:1883` with that
user and password. Its Home Assistant integration (`homeassistant:`) is not needed. Retained
messages are kept in `.storage/mqtt.retained`, so devices are back at once after a restart.

Already have a broker? Use it instead:

```toml
[[plugin]]
use = "zigbee2mqtt"
host = "192.168.1.10"  # default 127.0.0.1
port = 1883
username = "enbygg"
password = "…"
# base_topic = "zigbee2mqtt"
```

- **Supported:** lights (on/off, brightness, colour temperature), switches and plugs, sensors
  (temperature, humidity, pressure, illuminance, power, energy, battery, CO₂, …), binary sensors
  (motion, presence, contact, water leak, smoke, gas, …) and remotes' button presses (`action`).
  Device and bridge availability, renames and removals in Zigbee2MQTT follow through.
- **Not yet:** covers, locks, climate and fans (listed in the log: "climate devices are not
  supported yet; skipping Radiator"), and colour (lights are offered with brightness and colour
  temperature).

### Shelly (`use = "shelly"`)

Shelly plugs, relays and energy meters, over their local API: no cloud, no MQTT.

```toml
[[plugin]]
use = "shelly"
host = "192.168.1.40"
# name = "Dishwasher"   # else the name set in the Shelly app, else the model
# password = "…"        # if the Shelly asks for a login (Gen 1 for now)
# poll = 5              # seconds between readings, for Gen 1 devices
```

Each relay becomes a switch, its meter gives power and energy (kWh, ready for the Energy
dashboard), plus voltage and current where the device measures them, and the device's
temperature, Wi-Fi signal and whether a firmware update is waiting. First-generation devices
(Plug S, 1PM, 2.5, EM, 3EM) are read every few seconds; Gen 2 and later (Plus, Pro, Gen 3 and 4)
send each change at once over a WebSocket. Add one `[[plugin]]` per Shelly.

### Other MQTT devices (`use = "mqtt"`)

Many bridges and firmwares announce their values with Home Assistant's MQTT discovery
(`homeassistant/…/config`): Tasmota, OpenMQTTGateway, a ThermIQ heat-pump bridge, home-made
scripts. This plugin reads those announcements as plain data, so the sensors appear by themselves
with their names, units and device:

```toml
[[plugin]]
use = "mqtt"
host = "192.168.1.20"        # the broker the devices publish to
# username = "enbygg"
# password = "…"
# discovery_prefix = "homeassistant"
```

- **No templates.** A `value_template` that only points at a field
  (`{{ value_json.temperature }}`, optionally with `| float`, `| int` or `| round(1)`) is read
  directly; anything more is skipped, and the log names the announcement and the template.
- **Supported:** sensors (numbers and text) and binary sensors, short key names (`stat_t`, `dev`, …)
  and the `~` topic base, availability topics, and `expire_after`: a bridge that stops publishing
  makes its values unavailable instead of frozen.
- **Read-only.** Switches, climate and the rest are listed in the log, and nothing is ever sent to
  the devices.

### The heat pump page

With a heat pump among the sensors, a **Heat pump** page appears in the sidebar: a schematic of
the ground loop, compressor, heating circuit, house and hot-water tank with every value in place.
Pipes take the colour of their real temperature, pumps spin and stripes flow while they run, and
the temperature drops across the ground loop and the radiators are worked out. Below it: what runs
now and for how long, the last 24 hours with the compressor's running time, and every value.
Click any value for its graph.

Sensor names differ a lot between makes ("Brine in", NIBE's "BT10", "köldbärare in"), so the
page's first guess comes from names in English and Swedish. **Choose sensors** corrects it, and
the choice is saved on the server for everyone.

### Modbus devices (`use = "modbus"`)

Ventilation units, heat pumps, inverters and meters with Modbus. Devices on RS-485 (Modbus RTU)
are reached through a Modbus TCP gateway: a cheap serial-to-Ethernet adapter or an ESP32.

```toml
[[plugin]]
use = "modbus"
host = "192.168.1.70"            # the device, or the RS-485 gateway
unit = 1                         # the Modbus address behind the gateway (default 1)
profile = "systemair-residential"
name = "Ventilation"
room = "Pannrum"
# poll = 10                      # seconds between reads
# read_only = true               # never write
```

A **profile** says which registers a device has and what they mean
(`crates/enbygg-modbus/profiles/*.toml`). The first one is for Systemair residential units with the
older control board (VR, VTC, VTR, VSR; the "Modbus for Residential units" manual): fan level as a
select (Off, Low, Normal, High, Auto), fan speeds, the five temperatures, heaters, defrosting,
filter days and alarms. The plugin reads the model register first ("the device says it is a VTC
700"). Only the fan level is writable, and the profile never writes the register that saves
settings to the unit's EEPROM.

No profile yet? List registers in the config, with the same fields:

```toml
[[plugin.register]]
key = "flow_temperature"
name = "Flow temperature"
register = 40008
type = "i16"          # u16 (default), i16, u32, i32, f32
scale = 0.1
unit = "°C"
device_class = "temperature"
```

Reads are grouped into as few requests as the device allows and sent one at a time. A unit that
doesn't answer is logged once ("unit 7 does not answer: the gateway got no answer from that
unit"), and its entities turn unavailable until it does. Try it without hardware:
`cargo run -p enbygg-plugin-modbus --example sim_systemair` simulates a VTC 700 on port 5020.
- Tested against a fake Zigbee2MQTT
  (`cargo run -p enbygg-mqtt-broker --example fake_zigbee2mqtt -- 127.0.0.1:1883 user pass`),
  not yet against real hardware.

### Phone notifications through ntfy (`use = "ntfy"`)

[ntfy](https://ntfy.sh) is a free app for Android and iPhone. With this plugin, `notify phone
"…"` in a rule (or the `notify.phone` service) reaches your phone:

```toml
[[plugin]]
use = "ntfy"
# name = "phone"       # the notifier: notify.phone
# topic = "…"          # made up for you on first start if left out
# host = "ntfy.sh"     # or your own ntfy server (with port, http = true, token)
```

On first start the plugin makes up a long random topic and logs the address to subscribe to in
the ntfy app (*Subscribe to topic*, then paste it). Anyone who knows a topic on ntfy.sh can read
it, so keep it to yourself, or run your own ntfy server.

```
rule "Water alarm"
when water in bathroom
  notify phone urgent "Water in the bathroom!"
```

`urgent` rings even when the phone is on silent; `high`, `low` and `quietly` also work. From
the service, `data` takes `priority`, `tags` (emoji names, such as `warning`) and `click` (a
link to open). Messages that can't be delivered are tried again after 5 s, 30 s, 2 min and
10 min.

### Building the WebAssembly versions

```sh
rustup target add wasm32-unknown-unknown   # once
scripts/build-plugins.sh                    # dist/plugins/*.wasm
```

## Layout

| Crate | What it is |
|---|---|
| `crates/enbygg` | The binary: config, command line, wiring; every optional part is a feature |
| `crates/enbygg-core` | Kernel: event bus, state machine, services, registries, typed domains |
| `crates/enbygg-ids` | Entity ids and slugs, shared by the kernel and the rules languages |
| `crates/enbygg-ha-api` | HA WebSocket and REST APIs, login, frontend files; enbygg's Graphs, PLC and heat-pump pages |
| `crates/enbygg-history` | History: compressed time-series store, downsampling, size budget, statistics, graph queries |
| `crates/enbygg-rules` | Rules engine: Structured Text compiler, bytecode VM, IEC function blocks and tasks, runner |
| `crates/enbygg-rules-dsl` | The `.rules` language, translated to Structured Text |
| `crates/enbygg-plc-node` | A PLC node's logic (ESP32): deployed programs, direct I/O, safe outputs, signed MQTT; no I/O of its own |
| `crates/enbygg-plc-nodes` | enbygg's side of its PLC nodes: finds them over MQTT, deploys, forwards states and calls; a simulated node to try it |
| `crates/enbygg-rules-wasm` | The rules engine for the browser: the docs site's playground |
| `crates/enbygg-plugin` | Plugin SDK: events, actions, entity types, test harness, WebAssembly export |
| `crates/enbygg-plugin-host` | Runs plugins natively or in wasmi; network with manifest checks and pinned TLS; supervision |
| `crates/enbygg-mqtt` | MQTT 3.1.1 packets and topic filters, no I/O (shared by broker and plugins) |
| `crates/enbygg-mqtt-broker` | The built-in MQTT broker |
| `crates/enbygg-modbus` | Modbus RTU and TCP frames, no I/O or `std` (also for ESP32 firmware) |
| `crates/enbygg-demo` | Demo lights, switch, sensors, person and `notify.phone`; the reference integration |
| `plugins/p1` | P1/HAN electricity meters (DSMR telegrams over TCP) |
| `plugins/dirigera` | IKEA DIRIGERA hub: pairing, devices, live events |
| `plugins/hue` | Philips Hue Bridge (API v2): pairing, lights and sensors, live event stream |
| `plugins/ngenic` | Ngenic Tune thermostats and Track meters through Ngenic's cloud API |
| `plugins/zigbee2mqtt` | Zigbee devices through Zigbee2MQTT's own device list |
| `plugins/mqtt` | Devices that announce themselves over MQTT (HA discovery) |
| `plugins/modbus` | Modbus devices described by profiles (Systemair SAVE included) |
| `plugins/shelly` | Shelly plugs, relays and meters over their local API, all generations |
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

End-to-end checks against a running server are in [tests/e2e](tests/e2e).

## License

Apache-2.0. Not affiliated with or endorsed by Home Assistant.
