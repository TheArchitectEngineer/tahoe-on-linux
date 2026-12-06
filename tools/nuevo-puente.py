#!/usr/bin/env python3
"""Generador de puentes Linux <-> macOS para LiMac.

Crea en segundos una plantilla lista para compilar sin Xcode ni SDK de Apple:
  - plugin : handler Python para tools/tahoe_bridge_srv.py (~/.config/limac/bridges/<nombre>.py)
  - cli    : binario Mach-O Rust no_std usando tahoe-bridge + handler Python en Linux
  - hal    : CoreAudio AudioServerPlugIn Mach-O Rust no_std (.driver) inyectable con TAHOE_OVERLAYS
  - bundle : bundle Mach-O Rust no_std generico (.bundle) inyectable con TAHOE_OVERLAYS
"""
import argparse
import os
from pathlib import Path
import re
import sys

REPO = Path(__file__).resolve().parent.parent


def to_pascal(slug: str) -> str:
    return "".join(p.capitalize() for p in re.split(r"[-_]+", slug) if p)


def to_snake(slug: str) -> str:
    return slug.replace("-", "_")


def write_text(path: Path, content: str, executable: bool = False) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    if executable:
        path.chmod(0o755)


def make_plugin(slug: str, dest_dir: Path) -> Path:
    plugin_path = dest_dir / f"{slug}.py"
    write_text(
        plugin_path,
        f'''"""Plugin de puente LiMac `{slug}` para tools/tahoe_bridge_srv.py."""
import platform


def handle(payload: dict) -> dict:
    """Recibe un objeto JSON desde macOS (`limac-bridge call {slug} '{{...}}'`) y responde desde Linux."""
    return {{
        "plugin": "{slug}",
        "ok": True,
        "host_kernel": platform.release(),
        "echo": payload,
    }}
''',
    )
    return plugin_path


def make_cli(slug: str, dest: Path, plugin_dir: Path, guest_path: str) -> None:
    snake = to_snake(slug)
    sdk_rel = os.path.relpath(REPO / "tahoe-bridge", dest)
    write_text(
        dest / ".cargo/config.toml",
        """[build]
target = "x86_64-apple-darwin"

[target.x86_64-apple-darwin]
linker = "rust-lld"
rustflags = [
    "-C", "linker-flavor=ld64.lld",
    "-C", "link-arg=-platform_version", "-C", "link-arg=macos", "-C", "link-arg=11.0", "-C", "link-arg=26.0",
    "-C", "link-arg=-arch", "-C", "link-arg=x86_64",
    "-C", "link-arg=-e", "-C", "link-arg=_main",
]
""",
    )
    write_text(dest / ".gitignore", "target/\nsalida/\n")
    write_text(
        dest / "Cargo.toml",
        f'''[package]
name = "{slug}"
version = "0.1.0"
edition = "2021"
publish = false

[[bin]]
name = "{slug}"
path = "src/main.rs"

[dependencies]
tahoe-bridge = {{ path = "{sdk_rel}" }}

[profile.release]
opt-level = "z"
lto = true
codegen-units = 1
panic = "abort"
strip = "symbols"
''',
    )
    write_text(
        dest / "build.rs",
        f'''fn main() {{
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg={{dir}}/{sdk_rel}/libSystem.tbd");
}}
''',
    )
    write_text(
        dest / "src/main.rs",
        f'''//! Cliente invitado Mach-O `{slug}` creado con tools/nuevo-puente.py.
#![no_std]
#![no_main]

use core::ffi::{{c_char, c_int}};
use core::panic::PanicInfo;
use tahoe_bridge::{{BridgeClient, JsonWriter, cstr_slice, exit_process, write_stderr, write_stdout}};

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {{
    exit_process(101)
}}

#[no_mangle]
pub unsafe extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {{
    let msg = if argc >= 2 && !argv.is_null() {{
        cstr_slice(*argv.offset(1))
    }} else {{
        b"hola desde macOS 26"
    }};
    let mut req = [0u8; 4096];
    let mut jw = JsonWriter::new(&mut req);
    jw.kv_str(b"op", b"call");
    jw.kv_str(b"plugin", b"{slug}");
    let mut inner = [0u8; 2048];
    let mut iw = JsonWriter::new(&mut inner);
    iw.kv_str(b"msg", msg);
    let Some(payload) = iw.finish() else {{ return 2; }};
    jw.kv_raw_json(b"payload", payload);
    let Some(body) = jw.finish() else {{ return 2; }};

    let Some(cli) = BridgeClient::connect_default() else {{
        write_stderr(b"{slug}: sin conexion con TAHOE_BRIDGE_SOCK\\n");
        return 2;
    }};
    let mut resp = [0u8; 16384];
    let Some((status, n)) = cli.call(body, &mut resp) else {{
        write_stderr(b"{slug}: error IPC\\n");
        return 3;
    }};
    if status == 0 {{
        write_stdout(&resp[..n]);
        write_stdout(b"\\n");
        0
    }} else {{
        write_stderr(&resp[..n]);
        write_stderr(b"\\n");
        1
    }}
}}
''',
    )
    write_text(
        dest / "empaquetar.sh",
        f'''#!/bin/bash
set -e
cd "$(dirname "$(readlink -f "$0")")"
OUT="${{1:-salida}}"
cargo build --release
mkdir -p "$OUT"
cp target/x86_64-apple-darwin/release/{slug} "$OUT/{slug}"
chmod +x "$OUT/{slug}"
echo "listo: $(readlink -f "$OUT")/{slug}"
''',
        executable=True,
    )
    plugin_path = make_plugin(slug, plugin_dir)
    print(f"Puente CLI creado en: {dest}")
    print(f"Plugin Linux creado en: {plugin_path}")
    print(f"1) Compilar:  {dest}/empaquetar.sh")
    print(f"2) Probar:    TAHOE_OVERLAYS='{guest_path}={dest}/salida/{slug}' TAHOE_BRIDGE_PLUGINS='{plugin_dir}' tools/macos-shell.sh --launchd -c '{guest_path} \"hola\"'")
    _ = snake


def make_bundle(slug: str, dest: Path, kind: str, guest_path: str) -> None:
    pascal = to_pascal(slug)
    snake = to_snake(slug)
    ext = "driver" if kind == "hal" else "bundle"
    sdk_rel = os.path.relpath(REPO / "tahoe-bridge", dest)
    install_name = f"{guest_path}/Contents/MacOS/{pascal}"
    write_text(
        dest / ".cargo/config.toml",
        f'''[build]
target = "x86_64-apple-darwin"

[target.x86_64-apple-darwin]
linker = "rust-lld"
rustflags = [
    "-C", "linker-flavor=ld64.lld",
    "-C", "link-arg=-platform_version", "-C", "link-arg=macos", "-C", "link-arg=11.0", "-C", "link-arg=26.0",
    "-C", "link-arg=-arch", "-C", "link-arg=x86_64",
    "-C", "link-arg=-install_name", "-C", "link-arg={install_name}",
]
''',
    )
    write_text(dest / ".gitignore", "target/\nsalida/\n")
    write_text(
        dest / "Cargo.toml",
        f'''[package]
name = "{slug}"
version = "0.1.0"
edition = "2021"
publish = false

[lib]
name = "{snake}"
crate-type = ["cdylib"]

[dependencies]
tahoe-bridge = {{ path = "{sdk_rel}" }}

[profile.release]
opt-level = "z"
lto = true
codegen-units = 1
panic = "abort"
strip = "symbols"
''',
    )
    write_text(
        dest / "build.rs",
        f'''fn main() {{
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg={{dir}}/{sdk_rel}/libSystem.tbd");
}}
''',
    )
    write_text(
        dest / "bundle/Info.plist",
        f'''<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleExecutable</key><string>{pascal}</string>
    <key>CFBundleIdentifier</key><string>org.tahoe-on-linux.{pascal}</string>
    <key>CFBundleName</key><string>{pascal}</string>
    <key>CFBundlePackageType</key><string>BNDL</string>
    <key>CFBundleShortVersionString</key><string>1.0</string>
    <key>CFBundleVersion</key><string>1</string>
</dict>
</plist>
''',
    )
    write_text(
        dest / "src/lib.rs",
        f'''//! Plantilla Mach-O `{kind}` ({pascal}.{ext}) creada con tools/nuevo-puente.py.
#![no_std]

use core::ffi::c_void;
use core::panic::PanicInfo;
pub use tahoe_bridge::BridgeClient;

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {{
    loop {{
        core::hint::spin_loop();
    }}
}}

#[no_mangle]
pub unsafe extern "C" fn {pascal}_Create(_alloc: *const c_void, _type_uuid: *const c_void) -> *mut c_void {{
    core::ptr::null_mut()
}}
''',
    )
    write_text(
        dest / "empaquetar.sh",
        f'''#!/bin/bash
set -e
cd "$(dirname "$(readlink -f "$0")")"
OUT="${{1:-salida}}"
cargo build --release
B="$OUT/{pascal}.{ext}/Contents"
mkdir -p "$B/MacOS"
cp bundle/Info.plist "$B/Info.plist"
cp target/x86_64-apple-darwin/release/lib{snake}.dylib "$B/MacOS/{pascal}"
echo "listo: $(readlink -f "$OUT")/{pascal}.{ext}"
''',
        executable=True,
    )
    print(f"Plantilla {kind} creada en: {dest}")
    print(f"1) Compilar:  {dest}/empaquetar.sh")
    print(f"2) Inyectar:  TAHOE_OVERLAYS='{guest_path}={dest}/salida/{pascal}.{ext}' tools/macos-shell.sh --launchd")


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Genera un nuevo puente Linux <-> macOS listo para compilar sin Xcode."
    )
    ap.add_argument("nombre", help="Identificador corto (ej. mi-puente, camara-linux)")
    ap.add_argument(
        "--tipo",
        choices=("cli", "plugin", "hal", "bundle"),
        default="cli",
        help="Tipo de puente: cli (Mach-O + plugin), plugin (solo Python Linux), hal (.driver), bundle (.bundle)",
    )
    ap.add_argument("--destino", type=Path, default=None, help="Directorio de salida del proyecto/plugin")
    ap.add_argument(
        "--plugins-dir",
        type=Path,
        default=Path.home() / ".config/limac/bridges",
        help="Carpeta donde crear el handler Python en --tipo cli/plugin",
    )
    ap.add_argument("--ruta-invitado", default=None, help="Ruta virtual dentro de macOS para TAHOE_OVERLAYS")
    args = ap.parse_args()

    slug = args.nombre.strip().lower()
    if not re.fullmatch(r"[a-z][a-z0-9_-]{1,31}", slug):
        print("Error: nombre debe empezar por letra y usar 2..32 caracteres [a-z0-9_-]", file=sys.stderr)
        return 2

    pascal = to_pascal(slug)
    if args.tipo == "plugin":
        pdir = args.destino or args.plugins_dir
        path = make_plugin(slug, pdir)
        print(f"Plugin Linux creado en: {path}")
        print(f"Probar desde macOS: limac-bridge call {slug} '{{\"hola\":\"mundo\"}}'")
        return 0

    dest = (args.destino or (REPO / "bridges" / slug)).resolve()
    if dest.exists() and any(dest.iterdir()):
        print(f"Error: el directorio destino ya existe y no esta vacio: {dest}", file=sys.stderr)
        return 2

    if args.tipo == "cli":
        guest = args.ruta_invitado or f"/usr/local/bin/{slug}"
        make_cli(slug, dest, args.plugins_dir.resolve(), guest)
    elif args.tipo == "hal":
        guest = args.ruta_invitado or f"/Library/Audio/Plug-Ins/HAL/{pascal}.driver"
        make_bundle(slug, dest, "hal", guest)
    else:
        guest = args.ruta_invitado or f"/Library/Bundles/{pascal}.bundle"
        make_bundle(slug, dest, "bundle", guest)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
