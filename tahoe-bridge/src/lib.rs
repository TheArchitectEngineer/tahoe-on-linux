//! SDK invitado `no_std` para puentes Linux <-> macOS en LiMac (`tahoe-run`).
//!
//! Proporciona primitivas ligeras y sin asignaciones dinamicas para conectarse al servidor
//! de puentes del anfitrion (`TAHOE_BRIDGE_SOCK`, por omision `/dev/shm/tahoe-bridge.sock`),
//! construir solicitudes JSON con escape UTF-8 seguro y recibir respuestas enmarcadas.
#![no_std]

use core::ffi::{c_char, c_int, c_void};

pub const AF_UNIX: c_int = 1;
pub const SOCK_STREAM: c_int = 1;
pub const MAX_PAYLOAD: usize = 256 * 1024;

#[repr(C)]
struct SockaddrUn {
    sun_len: u8,
    sun_family: u8,
    sun_path: [u8; 104],
}

extern "C" {
    fn getenv(name: *const c_char) -> *const c_char;
    fn socket(domain: c_int, ty: c_int, proto: c_int) -> c_int;
    fn connect(fd: c_int, addr: *const SockaddrUn, len: u32) -> c_int;
    fn send(fd: c_int, buf: *const c_void, len: usize, flags: c_int) -> isize;
    fn recv(fd: c_int, buf: *mut c_void, len: usize, flags: c_int) -> isize;
    fn read(fd: c_int, buf: *mut c_void, len: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, len: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn strlen(s: *const c_char) -> usize;
    fn exit(code: c_int) -> !;
}

/// Termina el proceso invitado con el codigo indicado.
pub fn exit_process(code: c_int) -> ! {
    unsafe { exit(code) }
}

/// Convierte un puntero C `argv[i]` en slice de bytes.
///
/// # Safety
/// `p` debe ser una cadena C valida terminada en NUL.
pub unsafe fn cstr_slice<'a>(p: *const c_char) -> &'a [u8] {
    if p.is_null() {
        return &[];
    }
    let len = strlen(p);
    core::slice::from_raw_parts(p.cast::<u8>(), len)
}

/// Escribe todos los bytes en `fd` (1 = stdout, 2 = stderr).
pub fn write_fd(fd: c_int, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = unsafe { write(fd, data.as_ptr().cast(), data.len()) };
        if n <= 0 {
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

pub fn write_stdout(data: &[u8]) {
    let _ = write_fd(1, data);
}

pub fn write_stderr(data: &[u8]) {
    let _ = write_fd(2, data);
}

/// Lee stdin completo hasta EOF o hasta llenar `out`.
pub fn read_stdin_all(out: &mut [u8]) -> usize {
    let mut total = 0usize;
    while total < out.len() {
        let n = unsafe { read(0, out.as_mut_ptr().add(total).cast(), out.len() - total) };
        if n <= 0 {
            break;
        }
        total += n as usize;
    }
    total
}

/// Cliente sobre socket Unix hacia `tools/tahoe_bridge_srv.py`.
///
/// Protocolo binario enmarcado:
/// - Solicitud: `[u32 LE len][len bytes JSON UTF-8]`
/// - Respuesta: `[u32 LE status (0=ok, !=0=error)][u32 LE len][len bytes de carga util]`
pub struct BridgeClient {
    fd: c_int,
}

impl BridgeClient {
    /// Conecta usando `TAHOE_BRIDGE_SOCK` o `/dev/shm/tahoe-bridge.sock`.
    pub fn connect_default() -> Option<Self> {
        let env_p = unsafe { getenv(c"TAHOE_BRIDGE_SOCK".as_ptr()) };
        if !env_p.is_null() {
            let b = unsafe { cstr_slice(env_p) };
            if !b.is_empty() {
                return Self::connect(b);
            }
        }
        Self::connect(b"/dev/shm/tahoe-bridge.sock")
    }

    /// Conecta a la ruta de socket Unix indicada.
    pub fn connect(path: &[u8]) -> Option<Self> {
        if path.is_empty() || path.len() >= 104 {
            return None;
        }
        let mut sa = SockaddrUn {
            sun_len: (2 + path.len() + 1) as u8,
            sun_family: AF_UNIX as u8,
            sun_path: [0; 104],
        };
        sa.sun_path[..path.len()].copy_from_slice(path);
        let fd = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
        if fd < 0 {
            return None;
        }
        if unsafe { connect(fd, &sa, sa.sun_len as u32) } != 0 {
            unsafe {
                let _ = close(fd);
            }
            return None;
        }
        Some(Self { fd })
    }

    fn send_all(&self, mut buf: &[u8]) -> bool {
        while !buf.is_empty() {
            let n = unsafe { send(self.fd, buf.as_ptr().cast(), buf.len(), 0) };
            if n <= 0 {
                return false;
            }
            buf = &buf[n as usize..];
        }
        true
    }

    fn recv_exact(&self, buf: &mut [u8]) -> bool {
        let mut got = 0usize;
        while got < buf.len() {
            let n = unsafe { recv(self.fd, buf.as_mut_ptr().add(got).cast(), buf.len() - got, 0) };
            if n <= 0 {
                return false;
            }
            got += n as usize;
        }
        true
    }

    /// Envia una solicitud JSON y recibe `(status, bytes_escritos_en_out)`.
    pub fn call(&self, req_json: &[u8], out: &mut [u8]) -> Option<(u32, usize)> {
        if req_json.len() > MAX_PAYLOAD {
            return None;
        }
        let hdr = (req_json.len() as u32).to_le_bytes();
        if !self.send_all(&hdr) || !self.send_all(req_json) {
            return None;
        }
        let mut rhdr = [0u8; 8];
        if !self.recv_exact(&mut rhdr) {
            return None;
        }
        let status = u32::from_le_bytes([rhdr[0], rhdr[1], rhdr[2], rhdr[3]]);
        let rlen = u32::from_le_bytes([rhdr[4], rhdr[5], rhdr[6], rhdr[7]]) as usize;
        let take = rlen.min(out.len());
        if take > 0 && !self.recv_exact(&mut out[..take]) {
            return None;
        }
        // Drena cualquier exceso si la respuesta supera `out.len()`.
        let mut rem = rlen.saturating_sub(take);
        let mut sink = [0u8; 256];
        while rem > 0 {
            let chunk = rem.min(sink.len());
            if !self.recv_exact(&mut sink[..chunk]) {
                break;
            }
            rem -= chunk;
        }
        Some((status, take))
    }
}

impl Drop for BridgeClient {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                let _ = close(self.fd);
            }
        }
    }
}

/// Constructor minimo de objetos JSON sobre un bufer fijo (sin asignacion en monton).
pub struct JsonWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
    first: bool,
    overflow: bool,
}

impl<'a> JsonWriter<'a> {
    pub fn new(buf: &'a mut [u8]) -> Self {
        let mut w = Self {
            buf,
            pos: 0,
            first: true,
            overflow: false,
        };
        w.push_byte(b'{');
        w
    }

    fn push_byte(&mut self, b: u8) {
        if self.pos < self.buf.len() {
            self.buf[self.pos] = b;
            self.pos += 1;
        } else {
            self.overflow = true;
        }
    }

    fn push_bytes(&mut self, s: &[u8]) {
        if self.pos + s.len() <= self.buf.len() {
            self.buf[self.pos..self.pos + s.len()].copy_from_slice(s);
            self.pos += s.len();
        } else {
            self.overflow = true;
        }
    }

    fn push_escaped_str(&mut self, s: &[u8]) {
        self.push_byte(b'"');
        for &b in s {
            match b {
                b'"' => self.push_bytes(b"\\\""),
                b'\\' => self.push_bytes(b"\\\\"),
                b'\n' => self.push_bytes(b"\\n"),
                b'\r' => self.push_bytes(b"\\r"),
                b'\t' => self.push_bytes(b"\\t"),
                0x00..=0x1f => {
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    self.push_bytes(b"\\u00");
                    self.push_byte(HEX[(b >> 4) as usize]);
                    self.push_byte(HEX[(b & 0x0f) as usize]);
                }
                _ => self.push_byte(b),
            }
        }
        self.push_byte(b'"');
    }

    fn sep(&mut self) {
        if !self.first {
            self.push_byte(b',');
        }
        self.first = false;
    }

    pub fn kv_str(&mut self, key: &[u8], val: &[u8]) {
        self.sep();
        self.push_escaped_str(key);
        self.push_byte(b':');
        self.push_escaped_str(val);
    }

    pub fn kv_raw_json(&mut self, key: &[u8], raw: &[u8]) {
        self.sep();
        self.push_escaped_str(key);
        self.push_byte(b':');
        self.push_bytes(raw);
    }

    pub fn finish(mut self) -> Option<&'a [u8]> {
        self.push_byte(b'}');
        if self.overflow {
            None
        } else {
            Some(&self.buf[..self.pos])
        }
    }
}
