#!/bin/sh
# Build the example plugins for WebAssembly, into dist/plugins/.
#   rustup target add wasm32-unknown-unknown   (once)
set -eu
cd "$(dirname "$0")/.."
cargo build --profile wasm --target wasm32-unknown-unknown -p enbygg-plugin-p1 -p enbygg-plugin-dirigera
mkdir -p dist/plugins
for p in p1 dirigera; do
  cp "target/wasm32-unknown-unknown/wasm/enbygg_plugin_$p.wasm" "dist/plugins/$p.wasm"
done
ls -l dist/plugins
