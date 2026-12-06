//! Cliente CLI invitado `limac-bridge` (Mach-O x86_64 `no_std`, sin Xcode ni SDK de Apple).
//!
//! Se inyecta automaticamente en `/usr/local/bin/limac-bridge` mediante `TAHOE_OVERLAYS` y habla
//! con `tools/tahoe_bridge_srv.py` en Linux a traves de `TAHOE_BRIDGE_SOCK`.
#![no_std]
#![no_main]

use core::ffi::{c_char, c_int};
use core::panic::PanicInfo;

use tahoe_bridge::{
    BridgeClient, JsonWriter, cstr_slice, exit_process, read_stdin_all, write_stderr, write_stdout,
};

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    write_stderr(b"limac-bridge: panic\n");
    exit_process(101)
}

static mut REQ_BUF: [u8; 262_144] = [0u8; 262_144];
static mut RESP_BUF: [u8; 262_144] = [0u8; 262_144];
static mut STDIN_BUF: [u8; 131_072] = [0u8; 131_072];

const USO: &[u8] = b"\
Uso: limac-bridge <orden> [argumentos]
Puente invitado macOS 26 <-> anfitrion Linux (socket TAHOE_BRIDGE_SOCK).

Ordenes:
  ping                      Comprueba conexion con el servidor de puentes en Linux
  info                      Muestra kernel, backends (portapapeles/open/notify) y plugins cargados
  open <url|ruta>           Abre una URL o archivo en Linux (xdg-open, traduce /Volumes/Linux)
  clip get                  Imprime el portapapeles actual del anfitrion Linux en stdout
  clip set [texto]          Escribe texto (o stdin) en el portapapeles del anfitrion Linux
  notify <titulo> [cuerpo]  Envia una notificacion de escritorio Linux (notify-send)
  call <plugin> [json]      Invoca un plugin personalizado (~/.config/limac/bridges/<plugin>.py)
  -h, --help                Muestra esta ayuda
";

fn enviar_y_imprimir(req: &[u8], raw_output: bool) -> c_int {
    let Some(cli) = BridgeClient::connect_default() else {
        write_stderr(b"limac-bridge: no se pudo conectar con el servidor de puentes (TAHOE_BRIDGE_SOCK)\n");
        return 2;
    };
    let resp = unsafe { &mut *(&raw mut RESP_BUF) };
    let Some((status, n)) = cli.call(req, resp) else {
        write_stderr(b"limac-bridge: error de comunicacion con el servidor de puentes\n");
        return 3;
    };
    let payload = &resp[..n];
    if status == 0 {
        if !payload.is_empty() {
            write_stdout(payload);
            if !raw_output && payload[payload.len() - 1] != b'\n' {
                write_stdout(b"\n");
            }
        }
        0
    } else {
        if !payload.is_empty() {
            write_stderr(payload);
            if payload[payload.len() - 1] != b'\n' {
                write_stderr(b"\n");
            }
        } else {
            write_stderr(b"limac-bridge: el servidor devolvio un error\n");
        }
        1
    }
}

#[no_mangle]
pub unsafe extern "C" fn main(argc: c_int, argv: *const *const c_char) -> c_int {
    if argc < 2 || argv.is_null() {
        write_stdout(USO);
        return 0;
    }
    let arg = |i: c_int| -> &'static [u8] {
        if i < argc {
            cstr_slice(*argv.offset(i as isize))
        } else {
            &[]
        }
    };

    let cmd = arg(1);
    if cmd == b"-h" || cmd == b"--help" || cmd == b"help" {
        write_stdout(USO);
        return 0;
    }

    let req_buf = &mut *(&raw mut REQ_BUF);
    let mut jw = JsonWriter::new(req_buf);
    let mut raw_output = false;

    if cmd == b"ping" {
        jw.kv_str(b"op", b"ping");
    } else if cmd == b"info" {
        jw.kv_str(b"op", b"info");
    } else if cmd == b"open" {
        let target = arg(2);
        if target.is_empty() {
            write_stderr(b"Uso: limac-bridge open <url|ruta>\n");
            return 2;
        }
        jw.kv_str(b"op", b"open");
        jw.kv_str(b"target", target);
    } else if cmd == b"clip" {
        let sub = arg(2);
        if sub == b"get" {
            jw.kv_str(b"op", b"clip_get");
            raw_output = true;
        } else if sub == b"set" {
            jw.kv_str(b"op", b"clip_set");
            if argc >= 4 {
                jw.kv_str(b"data", arg(3));
            } else {
                let sbuf = &mut *(&raw mut STDIN_BUF);
                let n = read_stdin_all(sbuf);
                jw.kv_str(b"data", &sbuf[..n]);
            }
        } else {
            write_stderr(b"Uso: limac-bridge clip <get|set [texto]>\n");
            return 2;
        }
    } else if cmd == b"notify" {
        let title = arg(2);
        if title.is_empty() {
            write_stderr(b"Uso: limac-bridge notify <titulo> [cuerpo]\n");
            return 2;
        }
        jw.kv_str(b"op", b"notify");
        jw.kv_str(b"title", title);
        if argc >= 4 {
            jw.kv_str(b"body", arg(3));
        }
    } else if cmd == b"call" {
        let plugin = arg(2);
        if plugin.is_empty() {
            write_stderr(b"Uso: limac-bridge call <plugin> [json]\n");
            return 2;
        }
        jw.kv_str(b"op", b"call");
        jw.kv_str(b"plugin", plugin);
        let payload = if argc >= 4 { arg(3) } else { b"{}" };
        jw.kv_raw_json(b"payload", payload);
    } else {
        write_stderr(b"limac-bridge: orden desconocida (usa --help)\n");
        return 2;
    }

    let Some(req) = jw.finish() else {
        write_stderr(b"limac-bridge: carga demasiado grande (max 256 KiB)\n");
        return 2;
    };
    enviar_y_imprimir(req, raw_output)
}
