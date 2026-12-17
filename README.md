# enbygg

A minimal Home Assistant core in Rust. It speaks Home Assistant's WebSocket and REST APIs, so the
official HA frontend and Companion apps work unchanged, and it is built to run on a Raspberry Pi or
a small embedded board.

Status: **M0**. The kernel, HA API, auth and a demo integration work: the official HA frontend logs
in, shows the demo entities and toggles them. 2.7 MB release binary, about 6 MiB of memory. See [docs/design.md](docs/design.md)
for the design, comparison with other projects and the roadmap.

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

## Layout

| Crate | What it is |
|---|---|
| `crates/enbygg-core` | Kernel: event bus, state machine, services, entity registry, typed domains |
| `crates/enbygg-ha-api` | HA WebSocket and REST APIs, auth, frontend serving |
| `crates/enbygg-demo` | Demo lights, switch and sensors; the reference integration |
| `crates/enbygg` | The binary |

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
```

End-to-end checks against a running server are in [tests/e2e](tests/e2e).

## License

Apache-2.0. Not affiliated with or endorsed by Home Assistant.
