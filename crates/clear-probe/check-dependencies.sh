#!/usr/bin/env bash
set -euo pipefail

tree=$(cargo tree --locked -p threejsc-clear-probe -e normal,build --target "${1:-all}" --prefix none --format '{p}' --color never)
if printf '%s\n' "$tree" | grep -Ei '^(threejsc-(host|gpu|audio)|sdl[0-9][^ ]*|wgpu[^ ]*|dwrote|dwrite[^ ]*|wio|harfrust|skrifa|vello[^ ]*|wuff|font[^ ]*|cpal|web-audio-api) '; then
    echo "Desktop dependencies found in the clear probe" >&2
    exit 1
fi
echo "Clear probe dependency graph excludes desktop packages."
