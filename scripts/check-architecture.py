#!/usr/bin/env python3
"""Check that the crates still follow the layering in CONTRIBUTING.md.

  python3 scripts/check-architecture.py

Fails (exit 1) when:
- a crate depends on an enbygg crate it is not allowed to (normal dependencies; tests may use more);
- a crate that must stay free of I/O pulls in an async runtime or a network stack;
- a plugin in plugins/ is not named enbygg-plugin-<folder> or has no feature on the binary;
- a crate sets its own lints but does not deny `unwrap_used`, or does not use the workspace's.

A new crate must be added to ALLOWED below. That is on purpose: where it sits in the layers is a
decision for its pull request, not something that happens by accident.
"""

import json
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent

# Which enbygg crates each crate may depend on. Arrows point down the layers only.
PROTOCOLS = {"enbygg-mqtt", "enbygg-modbus", "enbygg-zwave"}
ALLOWED = {
    "enbygg-ids": set(),
    "enbygg-docs": set(),
    "enbygg-plugin": set(),
    "enbygg-mqtt": set(),
    "enbygg-modbus": set(),
    "enbygg-zwave": set(),
    "enbygg-core": {"enbygg-ids"},
    "enbygg-history": {"enbygg-core"},
    "enbygg-ha-api": {"enbygg-core", "enbygg-history", "enbygg-docs"},
    "enbygg-rules": {"enbygg-core", "enbygg-ids"},
    "enbygg-rules-dsl": {"enbygg-rules", "enbygg-ids"},
    "enbygg-rules-wasm": {"enbygg-rules", "enbygg-rules-dsl"},
    "enbygg-plugin-host": {"enbygg-core", "enbygg-plugin"},
    "enbygg-mqtt-broker": {"enbygg-mqtt"},
    "enbygg-demo": {"enbygg-core"},
    "enbygg-plc-node": {"enbygg-rules", "enbygg-modbus"},
    "enbygg-plc-nodes": {
        "enbygg-core", "enbygg-rules", "enbygg-mqtt", "enbygg-modbus", "enbygg-plc-node",
    },
    # The binary wires everything together; nothing may depend on it.
    "enbygg": None,
}
PLUGIN_DEPS = {"enbygg-plugin"} | PROTOCOLS

# Crates that never do I/O themselves, so they run in tests, in WebAssembly and on an ESP32.
# (package, cargo tree arguments)
PURE = [
    ("enbygg-ids", []),
    ("enbygg-plugin", []),
    ("enbygg-mqtt", []),
    ("enbygg-modbus", []),
    ("enbygg-zwave", []),
    ("enbygg-rules", ["--no-default-features"]),
    ("enbygg-rules-dsl", []),
    ("enbygg-rules-wasm", []),
    ("enbygg-plc-node", []),
    ("enbygg-docs", []),
]
IO_CRATES = {"tokio", "mio", "socket2", "hyper", "axum", "reqwest", "rustls", "tokio-tungstenite"}


def cargo(*args):
    return subprocess.run(["cargo", *args], cwd=ROOT, check=True, capture_output=True, text=True).stdout


def main():
    meta = json.loads(cargo("metadata", "--format-version", "1", "--no-deps"))
    packages = {p["name"]: p for p in meta["packages"]}
    plugins = sorted(n for n, p in packages.items() if "/plugins/" in p["manifest_path"])
    errors = []

    for name, pkg in sorted(packages.items()):
        internal = {
            d["name"] for d in pkg["dependencies"] if d["name"] in packages and d.get("kind") is None
        }
        if name in plugins:
            allowed = PLUGIN_DEPS
        elif name in ALLOWED:
            allowed = ALLOWED[name]
        else:
            errors.append(f"{name}: new crate; add it to ALLOWED in scripts/check-architecture.py")
            continue
        if allowed is None:
            continue
        for dep in sorted(internal - allowed):
            errors.append(f"{name} must not depend on {dep}")

    for name in plugins:
        folder = pathlib.Path(packages[name]["manifest_path"]).parent.name
        if name != f"enbygg-plugin-{folder}":
            errors.append(f"plugins/{folder}: the package must be named enbygg-plugin-{folder}")
        PURE.append((name, []))

    binary = (ROOT / "crates/enbygg/Cargo.toml").read_text()
    for name in plugins:
        if f'"dep:{name}"' not in binary:
            errors.append(f"{name}: add a feature for it in crates/enbygg/Cargo.toml")

    for name, pkg in sorted(packages.items()):
        manifest = pathlib.Path(pkg["manifest_path"]).read_text()
        lints = manifest.split("[lints", 1)[1] if "[lints" in manifest else ""
        if not lints:
            errors.append(f"{name}: add [lints] workspace = true to its Cargo.toml")
        elif "workspace = true" not in lints.split("\n[", 1)[0] and 'unwrap_used = "deny"' not in lints:
            errors.append(f'{name}: its own [lints.clippy] must set unwrap_used = "deny"')

    for name, extra in PURE:
        tree = cargo("tree", "-p", name, "-e", "normal", "--prefix", "none", "--format", "{p}", *extra)
        found = sorted({line.split()[0] for line in tree.splitlines() if line} & IO_CRATES)
        if found:
            errors.append(f"{name} must stay free of I/O but depends on {', '.join(found)}")

    if errors:
        print("Architecture check failed:")
        for e in errors:
            print(f"  - {e}")
        print("See CONTRIBUTING.md, \"Where code goes\".")
        return 1
    print(f"Architecture check passed: {len(packages)} crates, {len(plugins)} plugins.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
