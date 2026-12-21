## What this changes

<!-- For the user, in a sentence or two. -->

## Checklist

- [ ] `cargo fmt --all`, `python3 scripts/check-architecture.py`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass
- [ ] Tests for the change (plugins: recorded device replies; rules engine: an equivalence test)
- [ ] Plugins and pure crates still do no I/O; no new `unwrap()` or `unsafe`
- [ ] README, tutorial or design doc updated where users or contributors would look
- [ ] No tokens, passwords or addresses from a real network
