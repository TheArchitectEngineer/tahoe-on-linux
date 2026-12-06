//! Frontera FFI de semáforos Mach, `__semwait_signal` y semáforos POSIX con nombre.
//!
//! Reemplaza por completo `emu_sem.c`: exporta `sem_create`, `machsem_destroy` y
//! `emu_sem_init`. Usa la máquina de estados pura de `mach_semaforo.rs` y las esperas
//! basadas en futex de `candado.rs` (resistentes a `fork` directo y con `CLOCK_MONOTONIC`).
#![deny(unsafe_op_in_unsafe_fn)]

use core::ffi::{CStr, c_char, c_int, c_long, c_uint, c_void};
use core::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, Ordering};
use core::{mem, ptr};

use super::candado::{ETIMEDOUT, avisar, esperar, reloj, soltar, sumar_ns, tomar};
use super::mach_semaforo::{
    BAD_ARG, Estado, LINUX_O_CREAT, OK, TIMED_OUT, WAIT, formatear_nombre_psem, psem_open_flags,
    relative_ns,
};
use super::runtime_ffi::{
    Cerrojo, Ctx, D_EFAULT, D_EINTR, D_EINVAL, D_EMFILE, D_ETIMEDOUT, __errno_location, alloc_port,
    ctx_arg, err_darwin, reg_bsd, reg_mach, safe_string,
};

const CLOCK_REALTIME: c_int = 0;
const CLOCK_MONOTONIC: c_int = 1;
const EINTR_LINUX: c_int = 4;
const PSEM_MAX: usize = 256;
const MAX_SEMS: usize = 4096;
const ESRCH_LINUX: c_int = 3;

const O_RDWR: c_int = 2;
const O_CREAT_LINUX: c_int = 0x40;
const O_CLOEXEC: c_int = 0x80000;
const PROT_READ: c_int = 1;
const PROT_WRITE: c_int = 2;
const MAP_SHARED: c_int = 0x01;
const MAP_PRIVATE: c_int = 0x02;
const MAP_ANONYMOUS: c_int = 0x20;
const MAP_FAILED: *mut u8 = usize::MAX as *mut u8;

#[repr(C)]
struct Sem {
    name: AtomicU32,
    /// PID (Linux, mismo espacio de PID de la sesión) de la tarea creadora: en XNU los semáforos
    /// pertenecen a la tarea y se destruyen al terminar ésta; aquí se recuperan las ranuras huérfanas.
    owner: AtomicI32,
    lk: AtomicU32,
    cv: AtomicU32,
    state: Estado,
}

#[repr(C)]
struct ShmSemTable {
    table_lk: AtomicU32,
    hiwater: AtomicU32,
    slots: [Sem; MAX_SEMS],
}

static SHM_SEMS: AtomicPtr<ShmSemTable> = AtomicPtr::new(ptr::null_mut());
static SHM_INIT_LK: Cerrojo<()> = Cerrojo::nuevo(());

/// Tabla de semáforos POSIX con nombre (`sem_t*` de glibc); Darwin recibe `índice + 1`.
struct TablaPsem([*mut c_void; PSEM_MAX]);
// SAFETY: todo acceso a `TablaPsem` está serializado por `PSEM_LOCK`.
unsafe impl Send for TablaPsem {}

static PSEM_LOCK: Cerrojo<TablaPsem> = Cerrojo::nuevo(TablaPsem([ptr::null_mut(); PSEM_MAX]));

extern "C" {
    fn getenv(name: *const c_char) -> *const c_char;
    fn getpid() -> c_int;
    fn kill(pid: c_int, sig: c_int) -> c_int;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn ftruncate(fd: c_int, len: i64) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn mmap(addr: *mut u8, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut u8;
    fn sem_open(name: *const c_char, oflag: c_int, ...) -> *mut c_void;
    fn sem_close(sem: *mut c_void) -> c_int;
    fn sem_unlink(name: *const c_char) -> c_int;
    fn sem_wait(sem: *mut c_void) -> c_int;
    fn sem_trywait(sem: *mut c_void) -> c_int;
    fn sem_post(sem: *mut c_void) -> c_int;
}

fn sem_table() -> *mut ShmSemTable {
    let p = SHM_SEMS.load(Ordering::Acquire);
    if !p.is_null() {
        return p;
    }
    let _g = SHM_INIT_LK.bloquear();
    let p2 = SHM_SEMS.load(Ordering::Relaxed);
    if !p2.is_null() {
        return p2;
    }
    let sz = mem::size_of::<ShmSemTable>();
    // SAFETY: consulta `TAHOE_PORTS_OWNER` para compartir semáforos Mach entre procesos de la
    // misma sesión `launchd` en `/dev/shm/tahoe.<owner>.sem` (limpiado automáticamente al cerrar).
    let mapped = unsafe {
        let owner_p = getenv(c"TAHOE_PORTS_OWNER".as_ptr());
        let owner = if owner_p.is_null() {
            b"" as &[u8]
        } else {
            CStr::from_ptr(owner_p).to_bytes()
        };
        if !owner.is_empty() && owner.len() < 64 {
            let mut path = [0u8; 128];
            let pref = b"/dev/shm/tahoe.";
            let suf = b".sem";
            let mut n = 0usize;
            path[n..n + pref.len()].copy_from_slice(pref);
            n += pref.len();
            path[n..n + owner.len()].copy_from_slice(owner);
            n += owner.len();
            path[n..n + suf.len()].copy_from_slice(suf);
            n += suf.len();
            path[n] = 0;
            let fd = open(path.as_ptr().cast(), O_RDWR | O_CREAT_LINUX | O_CLOEXEC, 0o600 as c_uint);
            if fd >= 0 {
                let _ = ftruncate(fd, sz as i64);
                let m = mmap(ptr::null_mut(), sz, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
                let _ = close(fd);
                m
            } else {
                MAP_FAILED
            }
        } else {
            mmap(ptr::null_mut(), sz, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0)
        }
    };
    if mapped == MAP_FAILED || mapped.is_null() {
        return ptr::null_mut();
    }
    let tab = mapped.cast::<ShmSemTable>();
    SHM_SEMS.store(tab, Ordering::Release);
    tab
}

/// Crea un semáforo Mach compartido con contador inicial `value` y devuelve su nombre de puerto.
// SAFETY: símbolo único que coincide con `uint32_t sem_create(int)` en `tahoe.h`.
#[unsafe(no_mangle)]
pub extern "C" fn sem_create(value: c_int) -> u32 {
    if value < 0 {
        return 0;
    }
    let tab = sem_table();
    if tab.is_null() {
        return 0;
    }
    // SAFETY: `alloc_port` asigna un identificador de puerto globalmente único en la sesión.
    let name = unsafe { alloc_port() };
    // SAFETY: `tab` apunta a `ShmSemTable` válido y `table_lk` serializa altas/bajas entre procesos.
    unsafe {
        let _ = tomar(&(*tab).table_lk);
        let mut slot: Option<usize> = None;
        for i in 0..MAX_SEMS {
            if (*tab).slots[i].name.load(Ordering::Relaxed) == 0 {
                slot = Some(i);
                break;
            }
        }
        if slot.is_none() {
            slot = recuperar_huerfanos_locked(tab);
        }
        let Some(idx) = slot else {
            soltar(&(*tab).table_lk);
            return 0;
        };
        let s = &mut (*tab).slots[idx];
        s.lk.store(0, Ordering::Relaxed);
        s.cv.store(0, Ordering::Relaxed);
        s.state = Estado::new(value);
        s.owner.store(getpid(), Ordering::Relaxed);
        s.name.store(name, Ordering::Release);
        let hw = (*tab).hiwater.load(Ordering::Relaxed);
        if (idx as u32) + 1 > hw {
            (*tab).hiwater.store((idx as u32) + 1, Ordering::Release);
        }
        soltar(&(*tab).table_lk);
    }
    name
}

/// Libera las ranuras cuyos procesos creadores ya no existen (como XNU al terminar la tarea:
/// despierta a quien espere con `KERN_TERMINATED`) y devuelve la primera libre.
/// Requiere `table_lk` tomado.
unsafe fn recuperar_huerfanos_locked(tab: *mut ShmSemTable) -> Option<usize> {
    let mut first = None;
    for i in 0..MAX_SEMS {
        // SAFETY: `i < MAX_SEMS` y `table_lk` está tomado por el llamador.
        let s = unsafe { &mut (*tab).slots[i] };
        let owner = s.owner.load(Ordering::Relaxed);
        if owner <= 0 || s.name.load(Ordering::Relaxed) == 0 {
            continue;
        }
        // SAFETY: `kill(pid, 0)` solo comprueba existencia; errno es por hilo.
        let muerto = unsafe { kill(owner, 0) != 0 && *__errno_location() == ESRCH_LINUX };
        if !muerto {
            continue;
        }
        s.name.store(0, Ordering::Release);
        let _ = tomar(&s.lk);
        s.state = s.state.destroy().state;
        avisar(&s.cv);
        soltar(&s.lk);
        if first.is_none() {
            first = Some(i);
        }
    }
    first
}

fn find_sem(name: u32) -> *mut Sem {
    if name == 0 {
        return ptr::null_mut();
    }
    let tab = sem_table();
    if tab.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: `tab` permanece mapeada toda la vida del proceso; lectura atómica de `name`.
    unsafe {
        let hw = ((*tab).hiwater.load(Ordering::Acquire) as usize).min(MAX_SEMS);
        for i in 0..hw {
            if (*tab).slots[i].name.load(Ordering::Acquire) == name {
                return ptr::addr_of_mut!((*tab).slots[i]);
            }
        }
    }
    ptr::null_mut()
}

/// Destruye el semáforo Mach `name` y despierta a los hilos que esperaban.
// SAFETY: símbolo único que coincide con `int machsem_destroy(uint32_t)` en `tahoe.h`.
#[unsafe(no_mangle)]
pub extern "C" fn machsem_destroy(name: u32) -> c_int {
    let tab = sem_table();
    if tab.is_null() || name == 0 {
        return BAD_ARG;
    }
    // SAFETY: `tab` es válida y `table_lk` serializa destrucción entre procesos.
    unsafe {
        let _ = tomar(&(*tab).table_lk);
        let hw = ((*tab).hiwater.load(Ordering::Acquire) as usize).min(MAX_SEMS);
        let mut found: *mut Sem = ptr::null_mut();
        for i in 0..hw {
            if (*tab).slots[i].name.load(Ordering::Relaxed) == name {
                found = ptr::addr_of_mut!((*tab).slots[i]);
                (*tab).slots[i].name.store(0, Ordering::Release);
                break;
            }
        }
        soltar(&(*tab).table_lk);
        if found.is_null() {
            return BAD_ARG;
        }
        let _ = tomar(&(*found).lk);
        (*found).state = (*found).state.destroy().state;
        avisar(&(*found).cv);
        soltar(&(*found).lk);
    }
    OK
}

fn signal_sem(s: *mut Sem, all: bool) -> c_int {
    // SAFETY: `s` proviene de `find_sem` y su memoria no se libera; `lk` serializa el estado.
    unsafe {
        let _ = tomar(&(*s).lk);
        let t = (*s).state.signal(all);
        (*s).state = t.state;
        if t.result == 0 {
            avisar(&(*s).cv);
        }
        soltar(&(*s).lk);
        t.result
    }
}

fn wait_sem(s: *mut Sem, rel_ns: i64) -> c_int {
    let deadline = if rel_ns >= 0 {
        Some(sumar_ns(reloj(CLOCK_MONOTONIC), rel_ns as u64))
    } else {
        None
    };
    // SAFETY: `s` proviene de `find_sem` y permanece válido durante toda la espera; `lk` protege `state`.
    unsafe {
        let _ = tomar(&(*s).lk);
        let generation = (*s).state.generation;
        let mut error = 0;
        loop {
            let t = (*s).state.poll(generation, error);
            (*s).state = t.state;
            if t.result != WAIT {
                soltar(&(*s).lk);
                return t.result;
            }
            let r = esperar(&(*s).cv, &(*s).lk, deadline.as_ref());
            error = if r == ETIMEDOUT { TIMED_OUT } else { 0 };
        }
    }
}

unsafe extern "C" fn t_signal(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador Mach.
    let s = find_sem(unsafe { (*c).a[0] } as u32);
    c_long::from(if s.is_null() { BAD_ARG } else { signal_sem(s, false) })
}

unsafe extern "C" fn t_signal_all(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador Mach.
    let s = find_sem(unsafe { (*c).a[0] } as u32);
    c_long::from(if s.is_null() { BAD_ARG } else { signal_sem(s, true) })
}

unsafe extern "C" fn t_wait(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador Mach.
    let s = find_sem(unsafe { (*c).a[0] } as u32);
    c_long::from(if s.is_null() { BAD_ARG } else { wait_sem(s, -1) })
}

unsafe extern "C" fn t_wait_signal(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador Mach.
    let (w, g) = unsafe { (find_sem((*c).a[0] as u32), find_sem((*c).a[1] as u32)) };
    if w.is_null() || g.is_null() {
        return c_long::from(BAD_ARG);
    }
    let r = signal_sem(g, false);
    c_long::from(if r != 0 { r } else { wait_sem(w, -1) })
}

unsafe extern "C" fn t_timedwait(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador Mach.
    let (nm, sec, nsec) = unsafe { ((*c).a[0] as u32, (*c).a[1] as u32, (*c).a[2] as u32) };
    let s = find_sem(nm);
    let ns = relative_ns(sec, nsec);
    c_long::from(if s.is_null() || ns < 0 { BAD_ARG } else { wait_sem(s, ns) })
}

unsafe extern "C" fn t_timedwait_signal(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador Mach.
    let (w, g, sec, nsec) = unsafe {
        (
            find_sem((*c).a[0] as u32),
            find_sem((*c).a[1] as u32),
            (*c).a[2] as u32,
            (*c).a[3] as u32,
        )
    };
    let ns = relative_ns(sec, nsec);
    if w.is_null() || g.is_null() || ns < 0 {
        return c_long::from(BAD_ARG);
    }
    let r = signal_sem(g, false);
    c_long::from(if r != 0 { r } else { wait_sem(w, ns) })
}

unsafe extern "C" fn bsd_semwait_signal(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador BSD.
    let (a0, a1, a2, a3, a4) = unsafe { ((*c).a[0], (*c).a[1], (*c).a[2], (*c).a[3], (*c).a[4]) };
    let w = find_sem(a0 as u32);
    if w.is_null() {
        return -D_EINVAL;
    }
    if a1 != 0 {
        let g = find_sem(a1 as u32);
        if !g.is_null() {
            let _ = signal_sem(g, false);
        }
    }
    let mut ns: i64 = -1;
    if a2 != 0 {
        let sec = a4 as i64;
        // SAFETY: `ctx_arg(c, 5)` lee el sexto argumento del contexto de syscall.
        let nsec = i64::from(unsafe { ctx_arg(c, 5) } as i32);
        if a3 != 0 {
            ns = sec.saturating_mul(1_000_000_000).saturating_add(nsec);
        } else {
            let now = reloj(CLOCK_REALTIME);
            ns = (sec - now.tv_sec)
                .saturating_mul(1_000_000_000)
                .saturating_add(nsec - now.tv_nsec);
            if ns < 0 {
                ns = 0;
            }
        }
    }
    let r = wait_sem(w, ns);
    if r == OK {
        0
    } else if r == TIMED_OUT {
        -D_ETIMEDOUT
    } else {
        -D_EINTR
    }
}

// ---- Semáforos POSIX con nombre ----

fn leer_psem_nombre(gname: u64, out: &mut [u8; 300]) -> Result<(), c_long> {
    let mut raw = [0u8; 256];
    // SAFETY: `safe_string` copia una cadena NUL-terminada desde memoria invitada en `raw`.
    if unsafe { safe_string(gname, raw.as_mut_ptr().cast(), raw.len()) } != 0 {
        return Err(-D_EFAULT);
    }
    // SAFETY: `safe_string` devolvió 0, por lo que `raw` contiene un NUL terminador.
    let bytes = unsafe { CStr::from_ptr(raw.as_ptr().cast()) }.to_bytes();
    let _ = formatear_nombre_psem(bytes, out);
    Ok(())
}

fn psem_get(id: u64) -> *mut c_void {
    if id < 1 || id > PSEM_MAX as u64 {
        return ptr::null_mut();
    }
    PSEM_LOCK.bloquear().0[(id - 1) as usize]
}

unsafe extern "C" fn bsd_sem_open(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador BSD.
    let (gname, df, mode, val) = unsafe { ((*c).a[0], (*c).a[1] as i32, (*c).a[2] as c_uint, (*c).a[3] as c_uint) };
    let mut nm = [0u8; 300];
    if let Err(e) = leer_psem_nombre(gname, &mut nm) {
        return e;
    }
    let lf = psem_open_flags(df);
    // SAFETY: `nm` está terminado en NUL; pasamos `(mode, val)` únicamente con `O_CREAT`.
    let s = if lf & LINUX_O_CREAT != 0 {
        unsafe { sem_open(nm.as_ptr().cast(), lf, mode, val) }
    } else {
        unsafe { sem_open(nm.as_ptr().cast(), lf) }
    };
    // En glibc `SEM_FAILED` es `(sem_t*)0` (`NULL`).
    if s.is_null() {
        return err_darwin();
    }
    let id = {
        let mut tab = PSEM_LOCK.bloquear();
        let mut asignado: c_long = -D_EMFILE;
        for (i, slot) in tab.0.iter_mut().enumerate() {
            if slot.is_null() {
                *slot = s;
                asignado = (i + 1) as c_long;
                break;
            }
        }
        asignado
    };
    if id < 0 {
        // SAFETY: `s` fue abierto por `sem_open` y no se insertó en la tabla.
        unsafe { sem_close(s) };
    }
    id
}

unsafe extern "C" fn bsd_sem_close(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador BSD.
    let id = unsafe { (*c).a[0] };
    let s = {
        let mut tab = PSEM_LOCK.bloquear();
        if id >= 1 && id <= PSEM_MAX as u64 {
            let slot = &mut tab.0[(id - 1) as usize];
            let prev = *slot;
            *slot = ptr::null_mut();
            prev
        } else {
            ptr::null_mut()
        }
    };
    if s.is_null() {
        return -D_EINVAL;
    }
    // SAFETY: `s` fue retirado de la tabla y pertenecía a este proceso.
    unsafe { sem_close(s) };
    0
}

unsafe extern "C" fn bsd_sem_unlink(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador BSD.
    let gname = unsafe { (*c).a[0] };
    let mut nm = [0u8; 300];
    if let Err(e) = leer_psem_nombre(gname, &mut nm) {
        return e;
    }
    // SAFETY: `nm` está terminado en NUL.
    if unsafe { sem_unlink(nm.as_ptr().cast()) } == 0 {
        0
    } else {
        err_darwin()
    }
}

unsafe extern "C" fn bsd_sem_wait(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador BSD.
    let s = psem_get(unsafe { (*c).a[0] });
    if s.is_null() {
        return -D_EINVAL;
    }
    // SAFETY: `s` es un `sem_t*` válido devuelto por `sem_open`.
    if unsafe { sem_wait(s) } != 0 {
        // SAFETY: lectura del errno del hilo actual.
        if unsafe { *__errno_location() } != EINTR_LINUX {
            return err_darwin();
        }
        return -D_EINTR;
    }
    0
}

unsafe extern "C" fn bsd_sem_trywait(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador BSD.
    let s = psem_get(unsafe { (*c).a[0] });
    if s.is_null() {
        return -D_EINVAL;
    }
    // SAFETY: `s` es un `sem_t*` válido devuelto por `sem_open`.
    if unsafe { sem_trywait(s) } == 0 {
        0
    } else {
        err_darwin()
    }
}

unsafe extern "C" fn bsd_sem_post(c: *mut Ctx) -> c_long {
    // SAFETY: `c` proviene del despachador BSD.
    let s = psem_get(unsafe { (*c).a[0] });
    if s.is_null() {
        return -D_EINVAL;
    }
    // SAFETY: `s` es un `sem_t*` válido devuelto por `sem_open`.
    if unsafe { sem_post(s) } == 0 {
        0
    } else {
        err_darwin()
    }
}

/// Registra las 6 trampas Mach de semáforos y las 8 syscalls BSD asociadas.
// SAFETY: símbolo único que coincide con `void emu_sem_init(void)` en `tahoe.h`.
#[unsafe(no_mangle)]
pub extern "C" fn emu_sem_init() {
    // SAFETY: registro de manejadores `EmuFn` durante la inicialización.
    unsafe {
        reg_mach(33, t_signal);
        reg_mach(34, t_signal_all);
        reg_mach(36, t_wait);
        reg_mach(37, t_wait_signal);
        reg_mach(38, t_timedwait);
        reg_mach(39, t_timedwait_signal);
        reg_bsd(334, bsd_semwait_signal);
        reg_bsd(423, bsd_semwait_signal);
        reg_bsd(268, bsd_sem_open);
        reg_bsd(269, bsd_sem_close);
        reg_bsd(270, bsd_sem_unlink);
        reg_bsd(271, bsd_sem_wait);
        reg_bsd(272, bsd_sem_trywait);
        reg_bsd(273, bsd_sem_post);
    }
}
