# enbygg

A minimal Home Assistant core in Rust. It speaks Home Assistant's WebSocket and REST APIs, so the
official HA frontend and Companion apps work unchanged, and it is built to run on a Raspberry Pi or
a small embedded board.

Status: **M0 done, M1 in progress.** The kernel, HA API, auth, a demo integration and the rules
engine work: the official HA frontend logs in, shows the demo entities and toggles them, and rules
run as `automation.*` entities. 3.6 MB release binary. See [docs/design.md](docs/design.md)
for the design, comparison with other projects and the roadmap.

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
```

## IKEA DIRIGERA

```sh
enbygg pair-dirigera 192.168.1.40   # then press the action button on the bottom of the hub
```

This saves a token in `config/.storage/enbygg.dirigera` and adds the hub to `enbygg.toml`:

```toml
[[dirigera]]
host = "192.168.1.40"
```

You can also just add those two lines and start enbygg: it asks for the button press in the log.

- **Devices:** lights, plugs, motion, door/window, water-leak, environment and light sensors appear
  named as in the IKEA app, so rules can say `sofa lamp on`.
- **Live updates:** changes arrive over the hub's event stream. Remotes and switches show their
  battery level.
- **Security:** the hub's certificate is pinned at pairing, and a different certificate is
  refused.

## Layout

| Crate | What it is |
|---|---|
| `crates/enbygg-core` | Kernel: event bus, state machine, services, entity registry, typed domains |
| `crates/enbygg-ha-api` | HA WebSocket and REST APIs, auth, frontend serving |
| `crates/enbygg-rules` | Rules engine: Structured Text compiler, bytecode VM, IEC function blocks and tasks, runner |
| `crates/enbygg-rules-dsl` | The `.rules` language, translated to Structured Text |
| `crates/enbygg-dirigera` | IKEA DIRIGERA hub: pairing, pinned TLS, devices, live events |
| `crates/enbygg-demo` | Demo lights, switch, sensors, person and `notify.phone`; the reference integration |
| `crates/enbygg` | The binary |

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
cargo run --release -p enbygg-rules --example bench   # rules engine timing
```

End-to-end checks against a running server are in [tests/e2e](tests/e2e).

## License

Apache-2.0. Not affiliated with or endorsed by Home Assistant.
