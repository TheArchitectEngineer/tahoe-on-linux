#!/bin/bash
# Compila tahoe-audio y arma la carpeta para TAHOE_AUDIO:
#   <salida>/TahoeAudio.driver/Contents/{Info.plist,MacOS/TahoeAudio}
# Uso: tahoe-audio/empaquetar.sh [salida]   (por omision tahoe-audio/salida)
set -e
cd "$(dirname "$(readlink -f "$0")")"
OUT="${1:-salida}"
cargo build --release
B="$OUT/TahoeAudio.driver/Contents"
mkdir -p "$B/MacOS"
cp bundle/Info.plist "$B/Info.plist"
cp target/x86_64-apple-darwin/release/libtahoe_audio.dylib "$B/MacOS/TahoeAudio"
echo "listo: $(readlink -f "$OUT")"
