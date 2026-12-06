#!/usr/bin/env python3
"""Servidor de audio en el anfitrion Linux para TahoeAudio.driver (CoreAudio HAL).

Recibe audio PCM f32le de macOS por un socket Unix (/dev/shm/tahoe-audio-<uid>.sock) y lo envia a
PipeWire (`pw-cat`), PulseAudio (`pacat`), ALSA (`aplay`) o a un archivo WAV (--wav) para pruebas
headless / CI.
"""
import argparse
import array
import math
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import wave


def detect_backend(requested: str) -> str:
    if requested != "auto":
        return requested
    if shutil.which("pw-cat") and (os.environ.get("PIPEWIRE_RUNTIME_DIR") or os.environ.get("XDG_RUNTIME_DIR")):
        return "pipewire"
    if shutil.which("pacat") and (os.environ.get("PULSE_SERVER") or os.environ.get("XDG_RUNTIME_DIR")):
        return "pulse"
    if shutil.which("aplay"):
        return "alsa"
    return "null"


def open_player(backend: str, rate: int, channels: int):
    if backend == "pipewire":
        return subprocess.Popen(
            ["pw-cat", "--playback", "--raw", "--format", "f32", "--rate", str(rate), "--channels", str(channels), "-"],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    if backend == "pulse":
        return subprocess.Popen(
            ["pacat", "--playback", "--raw", "--format=float32le", f"--rate={rate}", f"--channels={channels}"],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    if backend == "alsa":
        return subprocess.Popen(
            ["aplay", "-q", "-f", "S16_LE", "-r", str(rate), "-c", str(channels), "-t", "raw", "-"],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    return None


def f32_to_s16(data: bytes) -> bytes:
    n = len(data) // 4
    floats = struct.unpack(f"<{n}f", data[: n * 4])
    out = array.array("h", (max(-32768, min(32767, int(v * 32767.0))) for v in floats))
    return out.tobytes()


def recv_exact(conn: socket.socket, n: int) -> bytes:
    buf = bytearray()
    while len(buf) < n:
        chunk = conn.recv(n - len(buf))
        if not chunk:
            break
        buf.extend(chunk)
    return bytes(buf)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("sock", help="Ruta del socket Unix (p. ej. /dev/shm/tahoe-audio-1000.sock)")
    ap.add_argument("--backend", choices=("auto", "pipewire", "pulse", "alsa", "wav", "null"), default="auto")
    ap.add_argument("--wav", help="Guardar la salida recibida en un archivo WAV (PCM16)")
    ap.add_argument("--stats", action="store_true", help="Imprimir estadisticas de muestras y energia RMS")
    args = ap.parse_args()

    backend = "wav" if (args.wav and args.backend == "auto") else detect_backend(args.backend)
    if os.path.exists(args.sock):
        os.unlink(args.sock)

    srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    srv.bind(args.sock)
    os.chmod(args.sock, 0o666)
    srv.listen(8)

    running = True

    def stop(_sig, _frame):
        nonlocal running
        running = False
        try:
            srv.close()
        except OSError:
            pass

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    wf = None
    total_frames = 0
    nonzero_frames = 0
    sum_sq = 0.0
    peak = 0.0

    try:
        while running:
            try:
                conn, _ = srv.accept()
            except OSError:
                break
            with conn:
                hdr = recv_exact(conn, 16)
                if len(hdr) < 16 or hdr[:4] != b"TAUD":
                    continue
                rate, channels, bits, _flags = struct.unpack("<IHHI", hdr[4:16])
                if rate == 0 or channels == 0 or bits != 32:
                    continue
                if args.wav and wf is None:
                    wf = wave.open(args.wav, "wb")
                    wf.setnchannels(channels)
                    wf.setsampwidth(2)
                    wf.setframerate(rate)
                player = open_player(backend, rate, channels) if backend in ("pipewire", "pulse", "alsa") else None
                frame_bytes = channels * 4
                rem = b""
                try:
                    while running:
                        chunk = conn.recv(16384)
                        if not chunk:
                            break
                        data = rem + chunk
                        usable = (len(data) // frame_bytes) * frame_bytes
                        rem = data[usable:]
                        if usable == 0:
                            continue
                        pcm = data[:usable]
                        if player and player.stdin:
                            try:
                                if backend == "alsa":
                                    player.stdin.write(f32_to_s16(pcm))
                                else:
                                    player.stdin.write(pcm)
                                player.stdin.flush()
                            except BrokenPipeError:
                                player = None
                        if wf is not None:
                            wf.writeframes(f32_to_s16(pcm))
                        if args.stats:
                            n = usable // 4
                            vals = struct.unpack(f"<{n}f", pcm)
                            total_frames += usable // frame_bytes
                            for i in range(0, n, channels):
                                fpeak = max(abs(vals[i + c]) for c in range(channels))
                                if fpeak > 1e-5:
                                    nonzero_frames += 1
                                if fpeak > peak:
                                    peak = fpeak
                                for c in range(channels):
                                    v = vals[i + c]
                                    sum_sq += v * v
                finally:
                    if player:
                        try:
                            if player.stdin:
                                player.stdin.close()
                            player.wait(timeout=2)
                        except Exception:
                            player.kill()
    finally:
        if wf is not None:
            wf.close()
        try:
            os.unlink(args.sock)
        except OSError:
            pass
        if args.stats:
            rms = math.sqrt(sum_sq / max(1, total_frames * 2))
            print(
                f"TAHOE_AUDIO_STATS frames={total_frames} nonzero_frames={nonzero_frames} peak={peak:.4f} rms={rms:.4f}",
                flush=True,
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
