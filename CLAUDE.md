# Notes for coding agents

Read [CONTRIBUTING.md](CONTRIBUTING.md) before changing code: it has the build and test commands,
the crate layers, and the rules the design depends on. To add a device, follow
[docs/writing-plugins.md](docs/writing-plugins.md). The reasons behind the design are in
[docs/design.md](docs/design.md).

The short version:

- Run `cargo fmt --all`, `python3 scripts/check-architecture.py`,
  `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` before
  you finish. CI runs the same.
- Plugins (`plugins/*`) and the pure crates (`enbygg-plugin`, `enbygg-mqtt`, `enbygg-modbus`,
  `enbygg-zwave`, `enbygg-ids`, the rules languages, `enbygg-plc-node`) do no I/O: no sockets,
  files, threads, `tokio` or system clock.
- Components talk through the kernel's bus, states and services; don't reach into another crate's
  internals.
- No `unwrap()` outside tests; no new `unsafe`.
- Don't add Home Assistant features just because HA has them (no Jinja templates, no YAML
  automations). Speak its API; build what its users want.
- Never commit `config/`, and never print or commit tokens, passwords or keys.
