#!/bin/sh
# Build the rules engine for the browser, into docs/play/ (the playground on the docs site).
#   rustup target add wasm32-unknown-unknown   (once)
set -eu
cd "$(dirname "$0")/.."
cargo build --profile wasm --target wasm32-unknown-unknown -p enbygg-rules-wasm
mkdir -p docs/play
cp target/wasm32-unknown-unknown/wasm/enbygg_rules_wasm.wasm docs/play/enbygg-rules.wasm
ls -l docs/play/enbygg-rules.wasm
# The editor's highlighting and help come from the PLC page, so both stay the same.
awk '/shared-editor:begin/{on=1} on{print} /shared-editor:end/{on=0}' crates/enbygg-ha-api/src/plc.html > docs/play/editor.js
ls -l docs/play/editor.js
