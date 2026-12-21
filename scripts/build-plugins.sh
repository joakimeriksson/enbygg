#!/bin/sh
# Build every plugin in plugins/ for WebAssembly, into dist/plugins/<name>.wasm.
#   rustup target add wasm32-unknown-unknown   (once)
# A plugin in plugins/<name> is the package enbygg-plugin-<name>; nothing here needs editing
# when one is added.
set -eu
cd "$(dirname "$0")/.."
names=$(for d in plugins/*/Cargo.toml; do basename "$(dirname "$d")"; done)
pkgs=$(for n in $names; do printf -- '-p enbygg-plugin-%s ' "$n"; done)
# shellcheck disable=SC2086
cargo build --profile wasm --target wasm32-unknown-unknown $pkgs
mkdir -p dist/plugins
for n in $names; do
  cp "target/wasm32-unknown-unknown/wasm/enbygg_plugin_$(echo "$n" | tr - _).wasm" "dist/plugins/$n.wasm"
done
ls -l dist/plugins
