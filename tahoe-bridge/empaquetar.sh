#!/bin/bash
# Compila tahoe-bridge y coloca el binario Mach-O en tahoe-bridge/salida/limac-bridge
# (inyectado automaticamente en /usr/local/bin/limac-bridge por tools/macos-shell.sh via TAHOE_OVERLAYS).
# Uso: tahoe-bridge/empaquetar.sh [salida]
set -e
cd "$(dirname "$(readlink -f "$0")")"
OUT="${1:-salida}"
cargo build --release --bin limac-bridge
mkdir -p "$OUT"
cp target/x86_64-apple-darwin/release/limac-bridge "$OUT/limac-bridge"
chmod +x "$OUT/limac-bridge"
echo "listo: $(readlink -f "$OUT")/limac-bridge"
