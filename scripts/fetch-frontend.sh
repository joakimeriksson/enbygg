#!/bin/sh
# Download the official Home Assistant frontend matching the HA version enbygg speaks
# (FRONTEND_VERSION in crates/enbygg-ha-api/src/lib.rs) into .cache/frontend/hass_frontend.
set -eu

VERSION="${1:-20261028.6}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DEST="$ROOT/.cache/frontend"
WHEEL_DIR="$DEST/wheel"
mkdir -p "$WHEEL_DIR"

URL="$(curl -fsSL "https://pypi.org/pypi/home-assistant-frontend/$VERSION/json" |
  python3 -I -c 'import json,sys; print(next(u["url"] for u in json.load(sys.stdin)["urls"] if u["filename"].endswith(".whl")))')"
WHEEL="$WHEEL_DIR/$(basename "$URL")"
if [ ! -f "$WHEEL" ]; then
  echo "downloading $URL"
  curl -fL --progress-bar -o "$WHEEL.part" "$URL"
  mv "$WHEEL.part" "$WHEEL"
fi

rm -rf "$DEST/hass_frontend"
unzip -q -o "$WHEEL" 'hass_frontend/*' -d "$DEST"
echo "frontend $VERSION in $DEST/hass_frontend"
