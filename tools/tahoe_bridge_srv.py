#!/usr/bin/env python3
"""Servidor de puentes Linux <-> macOS para LiMac (tahoe-run / limac-bridge).

Escucha en un socket Unix (por omision /dev/shm/tahoe-bridge-<uid>.sock) y atiende solicitudes
enmarcadas enviadas por `limac-bridge` o cualquier cliente compilado con el SDK `tahoe-bridge`:

  Solicitud: [u32 LE longitud][JSON UTF-8]
  Respuesta: [u32 LE estado (0=ok, 1=error)][u32 LE longitud][carga util cruda]

Puentes integrados:
  - ping / info: diagnostico, kernel, backends detectados y plugins cargados
  - clip_get / clip_set: portapapeles Linux (wl-copy/wl-paste -> xclip/xsel -> memoria headless)
  - open: abre URLs (http/https/mailto) o rutas (/Volumes/Linux/... o invitado) con xdg-open
  - notify: envia notificaciones de escritorio con notify-send
  - call: ejecuta plugins Python de usuario en ~/.config/limac/bridges/<nombre>.py
"""
import argparse
import importlib.util
import json
import os
from pathlib import Path
import platform
import shutil
import signal
import socket
import struct
import subprocess
import sys
import threading
import time

MAX_PAYLOAD = 256 * 1024
ALLOWED_URL_SCHEMES = ("http://", "https://", "mailto:")


def recv_exact(conn: socket.socket, n: int) -> bytes | None:
    chunks = []
    got = 0
    while got < n:
        part = conn.recv(n - got)
        if not part:
            return None
        chunks.append(part)
        got += len(part)
    return b"".join(chunks)


def send_reply(conn: socket.socket, status: int, payload: bytes) -> None:
    conn.sendall(struct.pack("<II", status, len(payload)) + payload)


def detect_clipboard_backend(headless: bool) -> str:
    if headless:
        return "memory"
    if os.environ.get("WAYLAND_DISPLAY") and shutil.which("wl-copy") and shutil.which("wl-paste"):
        return "wayland"
    if os.environ.get("DISPLAY"):
        if shutil.which("xclip"):
            return "xclip"
        if shutil.which("xsel"):
            return "xsel"
    return "memory"


def detect_open_backend(headless: bool) -> str:
    if not headless and (os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")) and shutil.which("xdg-open"):
        return "xdg-open"
    return "headless-log"


def detect_notify_backend(headless: bool) -> str:
    if not headless and (os.environ.get("DISPLAY") or os.environ.get("WAYLAND_DISPLAY")) and shutil.which("notify-send"):
        return "notify-send"
    return "headless-log"


class BridgeServer:
    def __init__(
        self,
        sock_path: Path,
        tahoe_root: Path | None,
        plugins_dir: Path,
        log_events: Path | None,
        headless: bool,
        allow_open: bool = True,
        allow_clip: bool = True,
        allow_notify: bool = True,
    ) -> None:
        self.sock_path = sock_path
        self.tahoe_root = tahoe_root.resolve() if tahoe_root else None
        self.plugins_dir = plugins_dir
        self.log_events = log_events
        self.headless = headless
        self.allow_open = allow_open
        self.allow_clip = allow_clip
        self.allow_notify = allow_notify
        self.clip_backend = detect_clipboard_backend(headless)
        self.open_backend = detect_open_backend(headless)
        self.notify_backend = detect_notify_backend(headless)
        self._mem_clip = b""
        self._lock = threading.Lock()
        self._plugins: dict[str, tuple[float, object]] = {}

    def _record_event(self, ev: dict) -> None:
        if not self.log_events:
            return
        line = json.dumps({"ts": round(time.time(), 3), **ev}, ensure_ascii=False) + "\n"
        with self._lock:
            self.log_events.parent.mkdir(parents=True, exist_ok=True)
            with self.log_events.open("a", encoding="utf-8") as f:
                f.write(line)

    def _list_plugins(self) -> list[str]:
        if not self.plugins_dir.is_dir():
            return []
        return sorted(
            p.stem for p in self.plugins_dir.glob("*.py") if not p.name.startswith("_")
        )

    def _load_plugin(self, name: str):
        if not name or not all(c.isalnum() or c in "_-" for c in name):
            return None, f"nombre de plugin invalido: {name!r}"
        path = self.plugins_dir / f"{name}.py"
        if not path.is_file():
            return None, f"plugin no encontrado: {path}"
        mtime = path.stat().st_mtime
        cached = self._plugins.get(name)
        if cached and cached[0] == mtime:
            return cached[1], None
        spec = importlib.util.spec_from_file_location(f"limac_bridge_plugin_{name}", path)
        if spec is None or spec.loader is None:
            return None, f"no se pudo cargar el modulo: {path}"
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        fn = getattr(mod, "handle", None)
        if not callable(fn):
            return None, f"el plugin {path} debe definir def handle(payload)"
        self._plugins[name] = (mtime, fn)
        return fn, None

    def _translate_target(self, target: str) -> tuple[str, str]:
        if any(target.startswith(s) for s in ALLOWED_URL_SCHEMES):
            return "url", target
        if target.lower() == "/volumes/linux" or target.lower().startswith("/volumes/linux/"):
            rest = target[len("/Volumes/Linux"):] or "/"
            return "path", rest
        if target.startswith("/") and self.tahoe_root is not None:
            cand = self.tahoe_root / target.lstrip("/")
            if cand.exists():
                return "path", str(cand)
        return "path", target

    def _clip_get(self) -> tuple[int, bytes]:
        if not self.allow_clip:
            return 1, b"portapapeles desactivado por configuracion"
        if self.clip_backend == "wayland":
            r = subprocess.run(["wl-paste", "--no-newline"], capture_output=True, timeout=5)
            return (0, r.stdout) if r.returncode == 0 else (0, b"")
        if self.clip_backend == "xclip":
            r = subprocess.run(["xclip", "-selection", "clipboard", "-o"], capture_output=True, timeout=5)
            return (0, r.stdout) if r.returncode == 0 else (0, b"")
        if self.clip_backend == "xsel":
            r = subprocess.run(["xsel", "--clipboard", "--output"], capture_output=True, timeout=5)
            return (0, r.stdout) if r.returncode == 0 else (0, b"")
        with self._lock:
            return 0, self._mem_clip

    def _clip_set(self, data: bytes) -> tuple[int, bytes]:
        if not self.allow_clip:
            return 1, b"portapapeles desactivado por configuracion"
        self._record_event({"op": "clip_set", "bytes": len(data), "backend": self.clip_backend})
        if self.clip_backend == "wayland":
            r = subprocess.run(["wl-copy"], input=data, capture_output=True, timeout=5)
            return (0, b"ok") if r.returncode == 0 else (1, r.stderr or b"wl-copy fallo")
        if self.clip_backend == "xclip":
            r = subprocess.run(["xclip", "-selection", "clipboard", "-i"], input=data, capture_output=True, timeout=5)
            return (0, b"ok") if r.returncode == 0 else (1, r.stderr or b"xclip fallo")
        if self.clip_backend == "xsel":
            r = subprocess.run(["xsel", "--clipboard", "--input"], input=data, capture_output=True, timeout=5)
            return (0, b"ok") if r.returncode == 0 else (1, r.stderr or b"xsel fallo")
        with self._lock:
            self._mem_clip = data
        return 0, b"ok"

    def _open_target(self, target: str) -> tuple[int, bytes]:
        if not self.allow_open:
            return 1, b"open desactivado por configuracion"
        kind, resolved = self._translate_target(target)
        if kind == "path" and not os.path.exists(resolved):
            return 1, f"ruta inexistente en Linux: {resolved}".encode()
        self._record_event(
            {"op": "open", "kind": kind, "target": target, "resolved": resolved, "backend": self.open_backend}
        )
        if self.open_backend == "xdg-open":
            subprocess.Popen(
                ["xdg-open", resolved],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
        return 0, json.dumps({"ok": True, "kind": kind, "resolved": resolved, "backend": self.open_backend}).encode()

    def _notify(self, title: str, body: str) -> tuple[int, bytes]:
        if not self.allow_notify:
            return 1, b"notify desactivado por configuracion"
        self._record_event({"op": "notify", "title": title, "body": body, "backend": self.notify_backend})
        if self.notify_backend == "notify-send":
            cmd = ["notify-send", title] + ([body] if body else [])
            r = subprocess.run(cmd, capture_output=True, timeout=5)
            if r.returncode != 0:
                return 1, r.stderr or b"notify-send fallo"
        return 0, json.dumps({"ok": True, "backend": self.notify_backend}).encode()

    def handle_request(self, raw: bytes) -> tuple[int, bytes]:
        try:
            req = json.loads(raw.decode("utf-8"))
        except Exception as e:
            return 1, f"JSON invalido: {e}".encode()
        if not isinstance(req, dict):
            return 1, b"la solicitud debe ser un objeto JSON"
        op = req.get("op", "")
        if op == "ping":
            return 0, b"pong"
        if op == "info":
            info = {
                "host_os": platform.system(),
                "kernel": platform.release(),
                "arch": platform.machine(),
                "clipboard": self.clip_backend if self.allow_clip else "disabled",
                "open": self.open_backend if self.allow_open else "disabled",
                "notify": self.notify_backend if self.allow_notify else "disabled",
                "plugins_dir": str(self.plugins_dir),
                "plugins": self._list_plugins(),
            }
            return 0, json.dumps(info, ensure_ascii=False, indent=2).encode("utf-8")
        if op == "clip_get":
            return self._clip_get()
        if op == "clip_set":
            data = req.get("data", "")
            if not isinstance(data, str):
                return 1, b"clip_set requiere data string"
            return self._clip_set(data.encode("utf-8"))
        if op == "open":
            target = req.get("target", "")
            if not isinstance(target, str) or not target:
                return 1, b"open requiere target"
            return self._open_target(target)
        if op == "notify":
            title = str(req.get("title", ""))
            body = str(req.get("body", ""))
            if not title:
                return 1, b"notify requiere title"
            return self._notify(title, body)
        if op == "call":
            plugin = str(req.get("plugin", ""))
            payload = req.get("payload", {})
            fn, err = self._load_plugin(plugin)
            if err:
                return 1, err.encode("utf-8")
            try:
                res = fn(payload)
            except Exception as e:
                return 1, f"error en plugin {plugin}: {e}".encode("utf-8")
            self._record_event({"op": "call", "plugin": plugin, "ok": True})
            if isinstance(res, bytes):
                return 0, res
            if isinstance(res, str):
                return 0, res.encode("utf-8")
            return 0, json.dumps(res, ensure_ascii=False).encode("utf-8")
        return 1, f"operacion desconocida: {op}".encode("utf-8")

    def _serve_client(self, conn: socket.socket) -> None:
        try:
            while True:
                hdr = recv_exact(conn, 4)
                if hdr is None:
                    break
                (n,) = struct.unpack("<I", hdr)
                if n == 0 or n > MAX_PAYLOAD:
                    send_reply(conn, 1, b"tamano de solicitud invalido")
                    break
                body = recv_exact(conn, n)
                if body is None:
                    break
                status, payload = self.handle_request(body)
                send_reply(conn, status, payload)
        except Exception:
            pass
        finally:
            conn.close()

    def serve_forever(self) -> int:
        if self.sock_path.exists():
            self.sock_path.unlink()
        self.sock_path.parent.mkdir(parents=True, exist_ok=True)
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(self.sock_path))
        os.chmod(self.sock_path, 0o600)
        srv.listen(32)
        srv.settimeout(0.5)

        stop = False

        def _on_sig(_s, _f):
            nonlocal stop
            stop = True

        signal.signal(signal.SIGTERM, _on_sig)
        signal.signal(signal.SIGINT, _on_sig)

        try:
            while not stop:
                try:
                    conn, _ = srv.accept()
                except socket.timeout:
                    continue
                except OSError:
                    break
                t = threading.Thread(target=self._serve_client, args=(conn,), daemon=True)
                t.start()
        finally:
            srv.close()
            try:
                self.sock_path.unlink()
            except OSError:
                pass
        return 0


def main() -> int:
    ap = argparse.ArgumentParser(
        description="Servidor de puentes Linux <-> macOS para LiMac (portapapeles, open, notify y plugins)."
    )
    ap.add_argument(
        "socket",
        nargs="?",
        default=f"/dev/shm/tahoe-bridge-{os.getuid()}.sock",
        help="Ruta del socket Unix (por omision /dev/shm/tahoe-bridge-<uid>.sock)",
    )
    ap.add_argument("--root", type=Path, default=None, help="Raiz de macOS (TAHOE_ROOT) para traducir rutas en open")
    ap.add_argument(
        "--plugins-dir",
        type=Path,
        default=Path(os.environ.get("TAHOE_BRIDGE_PLUGINS", str(Path.home() / ".config/limac/bridges"))),
        help="Carpeta de plugins Python de usuario (*.py con def handle(payload))",
    )
    ap.add_argument("--log-events", type=Path, default=None, help="Guarda un registro JSONL de eventos")
    ap.add_argument("--headless", action="store_true", help="Fuerza backends en memoria/log (sin X11/Wayland)")
    ap.add_argument("--no-open", action="store_true", help="Desactiva el puente open -> xdg-open")
    ap.add_argument("--no-clip", action="store_true", help="Desactiva el puente de portapapeles")
    ap.add_argument("--no-notify", action="store_true", help="Desactiva el puente de notificaciones")
    args = ap.parse_args()

    srv = BridgeServer(
        sock_path=Path(args.socket),
        tahoe_root=args.root,
        plugins_dir=args.plugins_dir,
        log_events=args.log_events,
        headless=args.headless,
        allow_open=not args.no_open,
        allow_clip=not args.no_clip,
        allow_notify=not args.no_notify,
    )
    return srv.serve_forever()


if __name__ == "__main__":
    raise SystemExit(main())
