# Contributing to enbygg

Thanks for helping. enbygg is a small, fast home automation server in Rust that speaks Home
Assistant's API. This page covers how to build and test it, where code goes, and the rules that
keep the design intact. The reasons behind the design are in [docs/design.md](docs/design.md);
[docs/architecture.md](docs/architecture.md) has the picture.

## Setting up

You need Rust 1.88 or newer, and the WebAssembly target for the plugins and the playground:

```sh
rustup target add wasm32-unknown-unknown
scripts/fetch-frontend.sh          # the official HA frontend, into .cache/ (once)
cargo run --release                # http://localhost:8123; the first start prints the login
```

Your server's settings, rules and history live in `config/`, which is never committed.

## Before you push

CI runs exactly these, and a pull request must pass all of them:

```sh
cargo fmt --all
python3 scripts/check-architecture.py
cargo clippy --workspace --all-targets -- -D warnings
scripts/build-plugins.sh           # also lets the host tests run the plugins sandboxed
cargo test --workspace
cargo check -p enbygg --no-default-features
```

If you change the PLC page's editor, run `scripts/build-playground.sh` too, so the playground on
the docs site gets the same highlighting and help.

## Where code goes

The crates form layers. A crate may only depend on the crates below it in this table; the
architecture check enforces it.

| Layer | Crates | May depend on |
|---|---|---|
| Binary | `enbygg` | everything; nothing depends on it |
| Edge | `enbygg-ha-api` | core, history |
| Services | `enbygg-history`, `enbygg-rules` (its `server` feature), `enbygg-plugin-host`, `enbygg-demo`, `enbygg-plc-nodes` | core; the host also the plugin SDK; plc-nodes also rules, `enbygg-mqtt` and `enbygg-plc-node` |
| Kernel | `enbygg-core` | `enbygg-ids` |
| Languages | `enbygg-rules` (without `server`), `enbygg-rules-dsl`, `enbygg-rules-wasm`, `enbygg-plc-node` | each other, `enbygg-ids` |
| Plugins | `plugins/*` | `enbygg-plugin`, `enbygg-mqtt`, `enbygg-modbus`, `enbygg-zwave` |
| Pure | `enbygg-plugin`, `enbygg-mqtt`, `enbygg-modbus`, `enbygg-zwave`, `enbygg-ids` | nothing in enbygg |
| Network | `enbygg-mqtt-broker` | `enbygg-mqtt` |

Where to put something:

- **Support for a device or service:** a plugin. Read [docs/writing-plugins.md](docs/writing-plugins.md).
- **A new kind of entity** (climate, cover): a typed domain in `enbygg-core/src/domains/`, and an
  entity kind in the plugin SDK so plugins can use it.
- **Something the rules languages can say:** `enbygg-rules-dsl` for `.rules`, `enbygg-rules` for
  Structured Text. Both compile to the same program, so engine features work for both.
- **What a PLC node (ESP32) does:** `enbygg-plc-node`, which has no I/O; the firmware
  (`firmware/plc-node`, outside the workspace, built with Espressif's toolchain) only carries out
  its outputs. **How enbygg talks to nodes** (discovery, deploy, calls, monitoring):
  `enbygg-plc-nodes`.
- **A Home Assistant API command** the frontend or apps need: `enbygg-ha-api`.
- **enbygg's own pages** (Graphs, PLC, heat pump) and their `/api/enbygg/…` endpoints: for now
  also `enbygg-ha-api`, but they may only use the kernel's public API and services, never HA
  internals of the edge.
- **A new crate:** add it to `ALLOWED` in `scripts/check-architecture.py`, and say in the pull
  request which layer it is in and why.

## Rules the design depends on

- **Plugins and the pure crates do no I/O.** No `std::net`, `std::fs`, threads, `tokio` or the
  system clock. They react to events and return actions; the host does the I/O. This is what lets
  the same plugin run built in, sandboxed and in tests, and the protocol crates run on an ESP32.
- **Parts talk through the kernel.** The event bus, the state machine and services are the only
  paths between components. The web pages reach the rules engine through its `rules.*` services,
  for example, not through its types.
- **Home Assistant JSON only at the edge.** Integrations describe typed state; the typed domains in
  the kernel build HA's state strings and attributes, and `enbygg-ha-api` serialises them.
- **Internal consumers never lose events.** The rules engine and history subscribe losslessly; API
  clients subscribe lossy and resync if they fall behind.
- **Everything optional is a feature** on the `enbygg` binary, so a small build only compiles what
  it uses. `--no-default-features` must always build.
- **No `unwrap()` outside tests,** and no `unsafe` except the WebAssembly glue in the plugin SDK and
  `enbygg-rules-wasm`. Data from the network or a device is never trusted: bound its size, handle
  every error.
- **Rules behave like a PLC.** Structured Text follows IEC 61131-3, including timer and edge
  semantics. The event-driven engine must give the same results as scanning every cycle; the
  equivalence tests in `enbygg-rules` check that, so add to them when you change the engine.
- **Changing the config never needs a restart.** A component takes a new config section while it
  runs and applies only the difference: a changed Modbus device reconnects that device, a new
  plugin instance starts, a removed one stops, and the rest keep running. A section that fails to
  parse or check is refused with the file, line and key, and the old config stays in force. When
  you add a component or a setting, add a test that changes it live. If something truly can't
  change live yet, say so in its docs and in the log ("`http.port` applies at the next start"),
  and treat that as a gap, not as how it works.
- **Entity ids can change while the server runs.** The user can rename any entity. Ask the
  handle for its id (`EntityHandle::entity_id()`) when you need it instead of keeping a copy.
  If you must keep ids in a map, update it from `Hass::on_entity_renamed`, and add a test that
  renames one.
- **Don't copy Home Assistant's bad parts.** Speak its API so its frontend and apps work, but
  leave out what makes it hard to use (Jinja templates, YAML automations). Build what its users ask
  for and never get.

## Tests

- **Plugins:** `enbygg_plugin::testing::Harness`, with replies recorded from a real device.
- **Rules:** a test for each language feature in its crate; an engine change also needs an
  equivalence test (event-driven versus cyclic).
- **History:** in `enbygg-history`, with explicit timestamps rather than the real clock.
- **API:** in `enbygg-ha-api`; the end-to-end checks against the real HA frontend are in
  [tests/e2e](tests/e2e).

Tests never need the internet or real devices. A test that needs a port binds to port 0.

## Writing for users

Log messages, errors and UI text are read by people who are not developers:

- Say what happened and what to do: "set `host` to the plug's address", not "missing field".
- Name things the way the user sees them: the device's name, the setting in `enbygg.toml`.
- One warning when something breaks and one line when it works again, not a message per retry.
- Never log passwords, tokens or keys.

A new plugin or setting is documented in the user guide, [docs/guide](docs/guide/index.md): a
plugin gets its own page under `docs/guide/plugins/`, a setting goes in
[configuration.md](docs/guide/configuration.md), saying whether it applies live. A new page is
listed in `NAV` in `crates/enbygg-docs/src/lib.rs`; the docs crate's tests check that every page
is listed and every link leads somewhere. A change to a rules language also updates
[docs/tutorial.md](docs/tutorial.md).

The guide is for people who run enbygg, not for developers: say what to do and what happens, in
plain words, and never send readers to Home Assistant's documentation for help with enbygg.

## Commits and pull requests

- One change per pull request, with tests and docs in the same one.
- Commit messages: a short summary of what changed for the user ("Shelly plugin: plugs, relays
  and meters over their local API"), then why, if that isn't obvious.
- Larger changes to the design: open an issue first, and update `docs/design.md` in the pull
  request.

## Security

Never commit `config/`, tokens, passwords or addresses from your own network; tests use made-up
values. Report a security problem privately, through the repository's Security tab ("Report a
vulnerability"), not in a public issue.

## License

enbygg is Apache-2.0. By contributing you agree that your contribution is licensed the same way.
