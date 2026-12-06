# tahoe-bridge: SDK de puentes Linux ↔ macOS y CLI invitado (`limac-bridge`)

Infraestructura reutilizable para construir puentes entre el userland real de macOS 26 y el anfitrión Linux **sin Xcode, sin SDK de Apple y sin volver a compilar `tahoe-run`**.

## Piezas

1. **Overlays genéricos en `tahoe-run` (`TAHOE_OVERLAYS`):**
   - Sintaxis: `TAHOE_OVERLAYS="/ruta/guest=/ruta/host:/otra/guest=/otra/host"`.
   - Redirige archivos o carpetas del anfitrión dentro de macOS sin modificar la imagen de macOS, inyectando entradas sintéticas en `readdir` (`getdirentries64`) y `getattrlistbulk`.
2. **SDK invitado `no_std` + CLI Mach-O (`tahoe-bridge/`):**
   - `tahoe_bridge` (biblioteca `no_std` en `src/lib.rs`): cliente `BridgeClient` sobre socket Unix enmarcado (`[u32 LE len][JSON]` → `[u32 LE status][u32 LE len][payload]`) y `JsonWriter` sin asignaciones dinámicas.
   - `limac-bridge` (binario Mach-O `x86_64`, ~20 KB): compilado en Linux en ~0,25 s con `tahoe-bridge/empaquetar.sh` e inyectado automáticamente en `/usr/local/bin/limac-bridge` por `tools/macos-shell.sh`.
3. **Servidor de puentes Linux (`tools/tahoe_bridge_srv.py`):**
   - Arranca automáticamente junto a `tools/macos-shell.sh` (desactivable con `--sin-puente` o `TAHOE_BRIDGE=0`).
   - Puentes integrados:
     - `ping` / `info`: diagnóstico y capacidades del anfitrión Linux.
     - `clip get` / `clip set`: portapapeles Linux (`wl-paste`/`wl-copy` Wayland → `xclip`/`xsel` X11 → memoria en headless), combinable con `pbcopy`/`pbpaste` nativos de macOS.
     - `open <url|ruta>`: abre URLs o archivos con `xdg-open`, traduciendo `/Volumes/Linux/...` y rutas del invitado.
     - `notify <título> [cuerpo]`: notificaciones nativas de escritorio vía `notify-send`.
     - `call <plugin> [json]`: ejecuta plugins Python de usuario cargados desde `~/.config/limac/bridges/*.py` (o `--plugins-dir`).
4. **Generador de puentes (`tools/nuevo-puente.py` / `limac bridge new`):**
   - Crea en segundos una plantilla lista para compilar (`--tipo cli`, `--tipo plugin`, `--tipo hal` o `--tipo bundle`) con el proyecto Mach-O Rust y/o el handler Python en Linux.

## Compilar y usar

```bash
# 1. Compilar el binario Mach-O invitado (sin Xcode)
tahoe-bridge/empaquetar.sh

# 2. Usarlo desde la shell de macOS (inyectado en /usr/local/bin/limac-bridge)
tools/macos-shell.sh --launchd -c '
  limac-bridge ping
  limac-bridge info
  printf "Hola desde macOS 26" | pbcopy && pbpaste | limac-bridge clip set
  limac-bridge clip get | pbcopy && pbpaste
  limac-bridge notify "LiMac" "Compilación terminada"
  limac-bridge open https://github.com/ediwiuwj/limac
'

# 3. Crear tu propio puente en 1 comando
python3 tools/nuevo-puente.py mi-puente --tipo cli
```
