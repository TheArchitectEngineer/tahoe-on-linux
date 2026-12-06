#![no_std]
#![allow(non_snake_case, non_camel_case_types)]

use core::ffi::{c_char, c_int, c_void};
use core::panic::PanicInfo;
use core::ptr;
use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    loop {
        core::hint::spin_loop();
    }
}

// =========================================================================
// FFI minimo contra libSystem.B.dylib + resolucion dinamica de CoreFoundation
// =========================================================================

const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;
const AF_UNIX: c_int = 1;
const SOCK_STREAM: c_int = 1;
const F_GETFL: c_int = 3;
const F_SETFL: c_int = 4;
const O_NONBLOCK: c_int = 0x0004; // Darwin O_NONBLOCK
const O_WRONLY: c_int = 0x0001;
const O_CREAT: c_int = 0x0200;
const O_APPEND: c_int = 0x0008;
const MSG_NOSIGNAL_DARWIN: c_int = 0; // Darwin usa SO_NOSIGPIPE; 0 es seguro en send()

#[repr(C)]
struct MachTimebaseInfo {
    numer: u32,
    denom: u32,
}

#[repr(C)]
struct SockaddrUn {
    sun_len: u8,
    sun_family: u8,
    sun_path: [u8; 104],
}

extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn getenv(name: *const c_char) -> *const c_char;
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebaseInfo) -> i32;
    fn socket(domain: c_int, ty: c_int, proto: c_int) -> c_int;
    fn connect(fd: c_int, addr: *const SockaddrUn, len: u32) -> c_int;
    fn send(fd: c_int, buf: *const c_void, len: usize, flags: c_int) -> isize;
    fn close(fd: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn write(fd: c_int, buf: *const c_void, len: usize) -> isize;
}

type CFStringCreateFn = unsafe extern "C" fn(*const c_void, *const c_char, u32) -> *const c_void;
type CFUUIDCreateConstFn = unsafe extern "C" fn(
    *const c_void,
    u8, u8, u8, u8, u8, u8, u8, u8,
    u8, u8, u8, u8, u8, u8, u8, u8,
) -> *const c_void;
type CFEqualFn = unsafe extern "C" fn(*const c_void, *const c_void) -> u8;

const K_CFSTRING_ENCODING_UTF8: u32 = 0x0800_0100;

unsafe fn cf_str(s: &[u8]) -> *const c_void {
    let f = dlsym(RTLD_DEFAULT, c"CFStringCreateWithCString".as_ptr());
    if f.is_null() {
        return ptr::null();
    }
    let fun: CFStringCreateFn = core::mem::transmute(f);
    fun(ptr::null(), s.as_ptr().cast(), K_CFSTRING_ENCODING_UTF8)
}

unsafe fn cf_equal(a: *const c_void, b: *const c_void) -> bool {
    if a.is_null() || b.is_null() {
        return false;
    }
    let f = dlsym(RTLD_DEFAULT, c"CFEqual".as_ptr());
    if f.is_null() {
        return false;
    }
    let fun: CFEqualFn = core::mem::transmute(f);
    fun(a, b) != 0
}

unsafe fn cf_uuid_const(u: &[u8; 16]) -> *const c_void {
    let f = dlsym(RTLD_DEFAULT, c"CFUUIDGetConstantUUIDWithBytes".as_ptr());
    if f.is_null() {
        return ptr::null();
    }
    let fun: CFUUIDCreateConstFn = core::mem::transmute(f);
    fun(
        ptr::null(),
        u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7],
        u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15],
    )
}

static LOG_CNT: AtomicU32 = AtomicU32::new(0);

fn log_prop(tag: &[u8], obj_id: u32, sel: u32, scope: u32, extra: i32) {
    if LOG_CNT.fetch_add(1, Ordering::Relaxed) > 150 {
        return;
    }
    unsafe {
        let on = getenv(c"TAHOE_AUDIO_LOG".as_ptr());
        if on.is_null() || *on == 0 || *on == b'0' as c_char {
            return;
        }
        let mut buf = [0u8; 64];
        let mut p = 0usize;
        for &b in tag {
            if p < buf.len() { buf[p] = b; p += 1; }
        }
        buf[p] = b' '; p += 1;
        buf[p] = b'0' + (obj_id.min(9) as u8); p += 1;
        buf[p] = b' '; p += 1;
        for sh in [24u32, 16, 8, 0] {
            let c = ((sel >> sh) & 0xff) as u8;
            buf[p] = if (0x20..0x7f).contains(&c) { c } else { b'?' };
            p += 1;
        }
        buf[p] = b'/'; p += 1;
        for sh in [24u32, 16, 8, 0] {
            let c = ((scope >> sh) & 0xff) as u8;
            buf[p] = if (0x20..0x7f).contains(&c) { c } else { b'?' };
            p += 1;
        }
        buf[p] = b'='; p += 1;
        buf[p] = if extra == 0 { b'0' } else if extra > 0 { b'1' } else { b'-' };
        p += 1;
        buf[p] = b'\n'; p += 1;
        log_msg(&buf[..p]);
    }
}

fn log_msg(msg: &[u8]) {
    unsafe {
        let on = getenv(c"TAHOE_AUDIO_LOG".as_ptr());
        if on.is_null() || *on == 0 || *on == b'0' as c_char {
            return;
        }
        let fd = open(
            c"/private/var/tmp/tahoe-audio.log".as_ptr(),
            O_WRONLY | O_CREAT | O_APPEND,
            0o666,
        );
        if fd >= 0 {
            let _ = write(fd, msg.as_ptr().cast(), msg.len());
            let _ = close(fd);
        }
    }
}

// =========================================================================
// Constantes y estructuras ABI de CoreAudio AudioServerPlugIn.h
// =========================================================================

const fn fourcc(b: &[u8; 4]) -> u32 {
    ((b[0] as u32) << 24) | ((b[1] as u32) << 16) | ((b[2] as u32) << 8) | (b[3] as u32)
}

const SAMPLE_RATE: f64 = 48_000.0;
const CHANNELS: u32 = 2;
const BYTES_PER_FRAME: u32 = 8; // 2ch * f32
const RING_FRAMES: u32 = 512;
const SAFETY_OFFSET: u32 = 64;

const OBJ_PLUGIN: u32 = 1;
const OBJ_DEVICE: u32 = 2;
const OBJ_STREAM_OUT: u32 = 3;
const OBJ_VOL_OUT: u32 = 4;
const OBJ_MUTE_OUT: u32 = 5;

const NO_ERR: i32 = 0;
const ERR_UNKNOWN_PROPERTY: i32 = fourcc(b"who?") as i32;
const ERR_BAD_PROPERTY_SIZE: i32 = fourcc(b"!siz") as i32;
const ERR_BAD_OBJECT: i32 = fourcc(b"!obj") as i32;
const ERR_ILLEGAL_OP: i32 = fourcc(b"nope") as i32;
const ERR_UNSUPPORTED_OP: i32 = fourcc(b"unop") as i32;
const E_NOINTERFACE: i32 = 0x8000_0004u32 as i32;

const SCOPE_GLOBAL: u32 = fourcc(b"glob");
const SCOPE_INPUT: u32 = fourcc(b"inpt");
const SCOPE_OUTPUT: u32 = fourcc(b"outp");
const SCOPE_WILDCARD: u32 = fourcc(b"****");

const CLS_OBJECT: u32 = fourcc(b"aobj");
const CLS_PLUGIN: u32 = fourcc(b"aplg");
const CLS_DEVICE: u32 = fourcc(b"adev");
const CLS_STREAM: u32 = fourcc(b"astr");
const CLS_LEVEL_CONTROL: u32 = fourcc(b"levl");
const CLS_VOLUME_CONTROL: u32 = fourcc(b"vlme");
const CLS_BOOLEAN_CONTROL: u32 = fourcc(b"togl");
const CLS_MUTE_CONTROL: u32 = fourcc(b"mute");

const PROP_BASE_CLASS: u32 = fourcc(b"bcls");
const PROP_CLASS: u32 = fourcc(b"clas");
const PROP_OWNER: u32 = fourcc(b"stdv");
const PROP_NAME: u32 = fourcc(b"lnam");
const PROP_MANUFACTURER: u32 = fourcc(b"lmak");
const PROP_OWNED_OBJECTS: u32 = fourcc(b"ownd");
const PROP_CONTROL_LIST: u32 = fourcc(b"ctrl");

const PROP_PLUGIN_DEVICE_LIST: u32 = fourcc(b"dev#");
const PROP_PLUGIN_TRANSLATE_UID: u32 = fourcc(b"uidd");
const PROP_PLUGIN_RESOURCE_BUNDLE: u32 = fourcc(b"rsrc");

const PROP_DEV_UID: u32 = fourcc(b"uid ");
const PROP_DEV_MODEL_UID: u32 = fourcc(b"muid");
const PROP_DEV_TRANSPORT: u32 = fourcc(b"tran");
const PROP_DEV_RELATED: u32 = fourcc(b"akin");
const PROP_DEV_CLOCK_DOMAIN: u32 = fourcc(b"clkd");
const PROP_DEV_IS_ALIVE: u32 = fourcc(b"livn");
const PROP_DEV_IS_RUNNING: u32 = fourcc(b"goin");
const PROP_DEV_CAN_BE_DEFAULT: u32 = fourcc(b"dflt");
const PROP_DEV_CAN_BE_SYS_DEFAULT: u32 = fourcc(b"sflt");
const PROP_DEV_LATENCY: u32 = fourcc(b"ltnc");
const PROP_DEV_STREAMS: u32 = fourcc(b"stm#");
const PROP_DEV_SAFETY_OFFSET: u32 = fourcc(b"saft");
const PROP_DEV_SAMPLE_RATE: u32 = fourcc(b"nsrt");
const PROP_DEV_ACTUAL_SAMPLE_RATE: u32 = fourcc(b"asrt");
const PROP_DEV_AVAIL_SAMPLE_RATES: u32 = fourcc(b"nsr#");
const PROP_DEV_BUF_FRAME_SIZE: u32 = fourcc(b"fsiz");
const PROP_DEV_BUF_FRAME_SIZE_RANGE: u32 = fourcc(b"fsz#");
const PROP_DEV_IS_HIDDEN: u32 = fourcc(b"hidn");
const PROP_DEV_ZERO_TS_PERIOD: u32 = fourcc(b"ring");
const PROP_DEV_PREF_STEREO: u32 = fourcc(b"dch2");
const PROP_DEV_PREF_LAYOUT: u32 = fourcc(b"srnd");
const PROP_DEV_CLOCK_STABLE: u32 = fourcc(b"cstb");

const PROP_STRM_IS_ACTIVE: u32 = fourcc(b"sact");
const PROP_STRM_DIRECTION: u32 = fourcc(b"sdir");
const PROP_STRM_TERMINAL: u32 = fourcc(b"term");
const PROP_STRM_START_CH: u32 = fourcc(b"schn");
const PROP_STRM_VIRT_FMT: u32 = fourcc(b"sfmt");
const PROP_STRM_AVAIL_VIRT_FMT: u32 = fourcc(b"sfma");
const PROP_STRM_PHYS_FMT: u32 = fourcc(b"pft ");
const PROP_STRM_AVAIL_PHYS_FMT: u32 = fourcc(b"pfta");

const PROP_CTRL_SCOPE: u32 = fourcc(b"cscp");
const PROP_CTRL_ELEMENT: u32 = fourcc(b"celm");
const PROP_LVL_SCALAR: u32 = fourcc(b"lcsv");
const PROP_LVL_DB: u32 = fourcc(b"lcdv");
const PROP_LVL_DB_RANGE: u32 = fourcc(b"lcdr");
const PROP_LVL_SCALAR_TO_DB: u32 = fourcc(b"lcsd");
const PROP_LVL_DB_TO_SCALAR: u32 = fourcc(b"lcds");
const PROP_BOOL_VAL: u32 = fourcc(b"bcvl");

const TRANSPORT_VIRTUAL: u32 = fourcc(b"virt");
const TERMINAL_SPEAKER: u32 = fourcc(b"spkr");
const FORMAT_LPCM: u32 = fourcc(b"lpcm");
const FORMAT_FLAGS_FLOAT_PACKED: u32 = (1 << 0) | (1 << 3); // kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked
const OP_WRITE_MIX: u32 = fourcc(b"rite");

const UUID_IUNKNOWN: [u8; 16] = [
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];
const UUID_DRIVER_IFACE: [u8; 16] = [
    0xEE, 0xA5, 0x77, 0x3D, 0xCC, 0x43, 0x49, 0xF1,
    0x8E, 0x00, 0x8F, 0x96, 0xE7, 0xD2, 0x3B, 0x17,
];
const UUID_PLUGIN_TYPE: [u8; 16] = [
    0x44, 0x3A, 0xBA, 0xB8, 0xE7, 0xB3, 0x49, 0x1A,
    0xB9, 0x85, 0xBE, 0xB9, 0x18, 0x70, 0x30, 0xDB,
];

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CFUUIDBytes {
    b: [u8; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioValueRange {
    minimum: f64,
    maximum: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioStreamRangedDescription {
    format: AudioStreamBasicDescription,
    sample_rate_range: AudioValueRange,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioChannelDescription {
    channel_label: u32,
    channel_flags: u32,
    coordinates: [f32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioChannelLayoutStereo {
    layout_tag: u32,
    channel_bitmap: u32,
    num_descriptions: u32,
    descs: [AudioChannelDescription; 2],
}

type DriverRef = *mut *const AudioServerPlugInDriverInterface;

#[repr(C)]
pub struct AudioServerPlugInDriverInterface {
    _reserved: *mut c_void,
    QueryInterface: unsafe extern "C" fn(*mut c_void, CFUUIDBytes, *mut *mut c_void) -> i32,
    AddRef: unsafe extern "C" fn(*mut c_void) -> u32,
    Release: unsafe extern "C" fn(*mut c_void) -> u32,
    Initialize: unsafe extern "C" fn(DriverRef, *const c_void) -> i32,
    CreateDevice: unsafe extern "C" fn(DriverRef, *const c_void, *const c_void, *mut u32) -> i32,
    DestroyDevice: unsafe extern "C" fn(DriverRef, u32) -> i32,
    AddDeviceClient: unsafe extern "C" fn(DriverRef, u32, *const c_void) -> i32,
    RemoveDeviceClient: unsafe extern "C" fn(DriverRef, u32, *const c_void) -> i32,
    PerformDeviceConfigurationChange: unsafe extern "C" fn(DriverRef, u32, u64, *mut c_void) -> i32,
    AbortDeviceConfigurationChange: unsafe extern "C" fn(DriverRef, u32, u64, *mut c_void) -> i32,
    HasProperty: unsafe extern "C" fn(DriverRef, u32, i32, *const AudioObjectPropertyAddress) -> u8,
    IsPropertySettable: unsafe extern "C" fn(DriverRef, u32, i32, *const AudioObjectPropertyAddress, *mut u8) -> i32,
    GetPropertyDataSize: unsafe extern "C" fn(DriverRef, u32, i32, *const AudioObjectPropertyAddress, u32, *const c_void, *mut u32) -> i32,
    GetPropertyData: unsafe extern "C" fn(DriverRef, u32, i32, *const AudioObjectPropertyAddress, u32, *const c_void, u32, *mut u32, *mut c_void) -> i32,
    SetPropertyData: unsafe extern "C" fn(DriverRef, u32, i32, *const AudioObjectPropertyAddress, u32, *const c_void, u32, *const c_void) -> i32,
    StartIO: unsafe extern "C" fn(DriverRef, u32, u32) -> i32,
    StopIO: unsafe extern "C" fn(DriverRef, u32, u32) -> i32,
    GetZeroTimeStamp: unsafe extern "C" fn(DriverRef, u32, u32, *mut f64, *mut u64, *mut u64) -> i32,
    WillDoIOOperation: unsafe extern "C" fn(DriverRef, u32, u32, u32, *mut u8, *mut u8) -> i32,
    BeginIOOperation: unsafe extern "C" fn(DriverRef, u32, u32, u32, u32, *const c_void) -> i32,
    DoIOOperation: unsafe extern "C" fn(DriverRef, u32, u32, u32, u32, u32, *const c_void, *mut c_void, *mut c_void) -> i32,
    EndIOOperation: unsafe extern "C" fn(DriverRef, u32, u32, u32, u32, *const c_void) -> i32,
}

unsafe impl Sync for AudioServerPlugInDriverInterface {}

// =========================================================================
// Estado global del dispositivo virtual (sin asignacion en el hilo RT)
// =========================================================================

static REF_COUNT: AtomicU32 = AtomicU32::new(1);
static IO_COUNT: AtomicU32 = AtomicU32::new(0);
static ANCHOR_HOST_TIME: AtomicU64 = AtomicU64::new(0);
static TICKS_PER_RING_NUM: AtomicU64 = AtomicU64::new(10_666_667); // 512 / 48000 s en ns por omision
static VOLUME_BITS: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
static MUTED: AtomicU32 = AtomicU32::new(0);
static SOCK_FD: AtomicI32 = AtomicI32::new(-1);

static VTABLE: AudioServerPlugInDriverInterface = AudioServerPlugInDriverInterface {
    _reserved: ptr::null_mut(),
    QueryInterface: drv_query_interface,
    AddRef: drv_add_ref,
    Release: drv_release,
    Initialize: drv_initialize,
    CreateDevice: drv_create_device,
    DestroyDevice: drv_destroy_device,
    AddDeviceClient: drv_add_client,
    RemoveDeviceClient: drv_remove_client,
    PerformDeviceConfigurationChange: drv_perform_cfg,
    AbortDeviceConfigurationChange: drv_abort_cfg,
    HasProperty: drv_has_property,
    IsPropertySettable: drv_is_settable,
    GetPropertyDataSize: drv_get_prop_size,
    GetPropertyData: drv_get_prop_data,
    SetPropertyData: drv_set_prop_data,
    StartIO: drv_start_io,
    StopIO: drv_stop_io,
    GetZeroTimeStamp: drv_get_zero_ts,
    WillDoIOOperation: drv_will_do_io,
    BeginIOOperation: drv_begin_io,
    DoIOOperation: drv_do_io,
    EndIOOperation: drv_end_io,
};

static mut DRIVER_INSTANCE: *const AudioServerPlugInDriverInterface = &VTABLE;

fn default_asbd() -> AudioStreamBasicDescription {
    AudioStreamBasicDescription {
        sample_rate: SAMPLE_RATE,
        format_id: FORMAT_LPCM,
        format_flags: FORMAT_FLAGS_FLOAT_PACKED,
        bytes_per_packet: BYTES_PER_FRAME,
        frames_per_packet: 1,
        bytes_per_frame: BYTES_PER_FRAME,
        channels_per_frame: CHANNELS,
        bits_per_channel: 32,
        reserved: 0,
    }
}

fn scalar_to_db(s: f32) -> f32 {
    if s <= 0.0 {
        -96.0
    } else if s >= 1.0 {
        0.0
    } else {
        -96.0 * (1.0 - s)
    }
}

fn db_to_scalar(db: f32) -> f32 {
    if db <= -96.0 {
        0.0
    } else if db >= 0.0 {
        1.0
    } else {
        1.0 + (db / 96.0)
    }
}

fn connect_audio_socket() -> c_int {
    unsafe {
        let env_p = getenv(c"TAHOE_AUDIO_SOCK".as_ptr());
        let default_p = c"/dev/shm/tahoe-audio.sock".as_ptr();
        let path_p = if !env_p.is_null() && *env_p != 0 { env_p } else { default_p };
        let mut sa = SockaddrUn {
            sun_len: 0,
            sun_family: AF_UNIX as u8,
            sun_path: [0; 104],
        };
        let mut i = 0usize;
        while i + 1 < sa.sun_path.len() {
            let b = *path_p.add(i) as u8;
            if b == 0 {
                break;
            }
            sa.sun_path[i] = b;
            i += 1;
        }
        if i == 0 {
            return -1;
        }
        sa.sun_len = (2 + i + 1) as u8;
        let fd = socket(AF_UNIX, SOCK_STREAM, 0);
        if fd < 0 {
            return -1;
        }
        if connect(fd, &sa, sa.sun_len as u32) != 0 {
            let _ = close(fd);
            return -1;
        }
        // Cabecera de 16 bytes: magic "TAUD", sample_rate u32, channels u16, bits u16, flags u32 (1=float32).
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(b"TAUD");
        hdr[4..8].copy_from_slice(&(SAMPLE_RATE as u32).to_le_bytes());
        hdr[8..10].copy_from_slice(&(CHANNELS as u16).to_le_bytes());
        hdr[10..12].copy_from_slice(&32u16.to_le_bytes());
        hdr[12..16].copy_from_slice(&1u32.to_le_bytes());
        let _ = send(fd, hdr.as_ptr().cast(), hdr.len(), MSG_NOSIGNAL_DARWIN);
        let fl = fcntl(fd, F_GETFL);
        if fl >= 0 {
            let _ = fcntl(fd, F_SETFL, fl | O_NONBLOCK);
        }
        fd
    }
}

fn close_audio_socket() {
    let fd = SOCK_FD.swap(-1, Ordering::AcqRel);
    if fd >= 0 {
        unsafe {
            let _ = close(fd);
        }
    }
}

// =========================================================================
// Punto de entrada CFPlugIn
// =========================================================================

#[no_mangle]
pub unsafe extern "C" fn TahoeAudio_Create(
    _allocator: *const c_void,
    requested_type_uuid: *const c_void,
) -> *mut c_void {
    log_msg(b"TahoeAudio_Create\n");
    let expected = cf_uuid_const(&UUID_PLUGIN_TYPE);
    if !expected.is_null() && !cf_equal(requested_type_uuid, expected) {
        return ptr::null_mut();
    }
    REF_COUNT.fetch_add(1, Ordering::Relaxed);
    (&raw mut DRIVER_INSTANCE).cast::<c_void>()
}

// =========================================================================
// Callbacks COM + AudioServerPlugInDriverInterface
// =========================================================================

unsafe extern "C" fn drv_query_interface(
    _driver: *mut c_void,
    uuid: CFUUIDBytes,
    out_iface: *mut *mut c_void,
) -> i32 {
    if out_iface.is_null() {
        return E_NOINTERFACE;
    }
    if uuid.b == UUID_IUNKNOWN || uuid.b == UUID_DRIVER_IFACE {
        REF_COUNT.fetch_add(1, Ordering::Relaxed);
        *out_iface = (&raw mut DRIVER_INSTANCE).cast::<c_void>();
        NO_ERR
    } else {
        *out_iface = ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "C" fn drv_add_ref(_driver: *mut c_void) -> u32 {
    REF_COUNT.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "C" fn drv_release(_driver: *mut c_void) -> u32 {
    let prev = REF_COUNT.load(Ordering::Relaxed);
    if prev > 1 {
        REF_COUNT.fetch_sub(1, Ordering::Relaxed) - 1
    } else {
        1
    }
}

unsafe extern "C" fn drv_initialize(_driver: DriverRef, _host: *const c_void) -> i32 {
    log_msg(b"Initialize\n");
    let mut tb = MachTimebaseInfo { numer: 1, denom: 1 };
    let _ = mach_timebase_info(&mut tb);
    let numer = if tb.numer == 0 { 1u128 } else { tb.numer as u128 };
    let denom = if tb.denom == 0 { 1u128 } else { tb.denom as u128 };
    // ticks_por_anillo = (RING_FRAMES / SAMPLE_RATE) * (1e9 * denom / numer)
    let ticks_per_ring =
        ((RING_FRAMES as u128) * 1_000_000_000u128 * denom) / ((SAMPLE_RATE as u128) * numer);
    TICKS_PER_RING_NUM.store((ticks_per_ring as u64).max(1), Ordering::Release);
    NO_ERR
}

unsafe extern "C" fn drv_create_device(_d: DriverRef, _desc: *const c_void, _ci: *const c_void, _out: *mut u32) -> i32 {
    ERR_UNSUPPORTED_OP
}

unsafe extern "C" fn drv_destroy_device(_d: DriverRef, _id: u32) -> i32 {
    ERR_UNSUPPORTED_OP
}

unsafe extern "C" fn drv_add_client(_d: DriverRef, id: u32, _ci: *const c_void) -> i32 {
    log_prop(b"ADDC", id, fourcc(b"clnt"), SCOPE_GLOBAL, 1);
    NO_ERR
}

unsafe extern "C" fn drv_remove_client(_d: DriverRef, _id: u32, _ci: *const c_void) -> i32 {
    NO_ERR
}

unsafe extern "C" fn drv_perform_cfg(_d: DriverRef, _id: u32, _act: u64, _info: *mut c_void) -> i32 {
    NO_ERR
}

unsafe extern "C" fn drv_abort_cfg(_d: DriverRef, _id: u32, _act: u64, _info: *mut c_void) -> i32 {
    NO_ERR
}

fn scope_is_output_or_global(scope: u32) -> bool {
    scope == SCOPE_GLOBAL || scope == SCOPE_OUTPUT || scope == SCOPE_WILDCARD
}

unsafe extern "C" fn drv_has_property(
    _driver: DriverRef,
    obj_id: u32,
    _client_pid: i32,
    addr: *const AudioObjectPropertyAddress,
) -> u8 {
    if addr.is_null() {
        return 0;
    }
    let a = *addr;
    let has = match obj_id {
        OBJ_PLUGIN => matches!(
            a.selector,
            PROP_BASE_CLASS
                | PROP_CLASS
                | PROP_OWNER
                | PROP_MANUFACTURER
                | PROP_OWNED_OBJECTS
                | PROP_PLUGIN_DEVICE_LIST
                | PROP_PLUGIN_TRANSLATE_UID
                | PROP_PLUGIN_RESOURCE_BUNDLE
        ),
        OBJ_DEVICE => matches!(
            a.selector,
            PROP_BASE_CLASS
                | PROP_CLASS
                | PROP_OWNER
                | PROP_NAME
                | PROP_MANUFACTURER
                | PROP_OWNED_OBJECTS
                | PROP_CONTROL_LIST
                | PROP_DEV_UID
                | PROP_DEV_MODEL_UID
                | PROP_DEV_TRANSPORT
                | PROP_DEV_RELATED
                | PROP_DEV_CLOCK_DOMAIN
                | PROP_DEV_IS_ALIVE
                | PROP_DEV_IS_RUNNING
                | PROP_DEV_CAN_BE_DEFAULT
                | PROP_DEV_CAN_BE_SYS_DEFAULT
                | PROP_DEV_LATENCY
                | PROP_DEV_STREAMS
                | PROP_DEV_SAFETY_OFFSET
                | PROP_DEV_SAMPLE_RATE
                | PROP_DEV_ACTUAL_SAMPLE_RATE
                | PROP_DEV_AVAIL_SAMPLE_RATES
                | PROP_DEV_BUF_FRAME_SIZE
                | PROP_DEV_BUF_FRAME_SIZE_RANGE
                | PROP_DEV_IS_HIDDEN
                | PROP_DEV_ZERO_TS_PERIOD
                | PROP_DEV_PREF_STEREO
                | PROP_DEV_PREF_LAYOUT
                | PROP_DEV_CLOCK_STABLE
        ),
        OBJ_STREAM_OUT => matches!(
            a.selector,
            PROP_BASE_CLASS
                | PROP_CLASS
                | PROP_OWNER
                | PROP_STRM_IS_ACTIVE
                | PROP_STRM_DIRECTION
                | PROP_STRM_TERMINAL
                | PROP_STRM_START_CH
                | PROP_DEV_LATENCY
                | PROP_STRM_VIRT_FMT
                | PROP_STRM_AVAIL_VIRT_FMT
                | PROP_STRM_PHYS_FMT
                | PROP_STRM_AVAIL_PHYS_FMT
        ),
        OBJ_VOL_OUT => matches!(
            a.selector,
            PROP_BASE_CLASS
                | PROP_CLASS
                | PROP_OWNER
                | PROP_CTRL_SCOPE
                | PROP_CTRL_ELEMENT
                | PROP_LVL_SCALAR
                | PROP_LVL_DB
                | PROP_LVL_DB_RANGE
                | PROP_LVL_SCALAR_TO_DB
                | PROP_LVL_DB_TO_SCALAR
        ),
        OBJ_MUTE_OUT => matches!(
            a.selector,
            PROP_BASE_CLASS
                | PROP_CLASS
                | PROP_OWNER
                | PROP_CTRL_SCOPE
                | PROP_CTRL_ELEMENT
                | PROP_BOOL_VAL
        ),
        _ => false,
    };
    let res = u8::from(has);
    if !has {
        log_prop(b"HAS0", obj_id, a.selector, a.scope, 0);
    }
    res
}

unsafe extern "C" fn drv_is_settable(
    _driver: DriverRef,
    obj_id: u32,
    _client_pid: i32,
    addr: *const AudioObjectPropertyAddress,
    out_settable: *mut u8,
) -> i32 {
    if addr.is_null() || out_settable.is_null() {
        return ERR_ILLEGAL_OP;
    }
    let a = *addr;
    let settable = match (obj_id, a.selector) {
        (OBJ_DEVICE, PROP_DEV_SAMPLE_RATE) => true,
        (OBJ_VOL_OUT, PROP_LVL_SCALAR | PROP_LVL_DB) => true,
        (OBJ_MUTE_OUT, PROP_BOOL_VAL) => true,
        _ => false,
    };
    *out_settable = u8::from(settable);
    NO_ERR
}

unsafe extern "C" fn drv_get_prop_size(
    _driver: DriverRef,
    obj_id: u32,
    _client_pid: i32,
    addr: *const AudioObjectPropertyAddress,
    _qual_sz: u32,
    _qual: *const c_void,
    out_sz: *mut u32,
) -> i32 {
    if addr.is_null() || out_sz.is_null() {
        return ERR_ILLEGAL_OP;
    }
    let a = *addr;
    let sz: usize = match obj_id {
        OBJ_PLUGIN => match a.selector {
            PROP_BASE_CLASS | PROP_CLASS | PROP_OWNER | PROP_PLUGIN_TRANSLATE_UID => 4,
            PROP_MANUFACTURER | PROP_PLUGIN_RESOURCE_BUNDLE => core::mem::size_of::<*const c_void>(),
            PROP_OWNED_OBJECTS | PROP_PLUGIN_DEVICE_LIST => 4, // 1 dispositivo
            _ => return ERR_UNKNOWN_PROPERTY,
        },
        OBJ_DEVICE => match a.selector {
            PROP_BASE_CLASS
            | PROP_CLASS
            | PROP_OWNER
            | PROP_DEV_TRANSPORT
            | PROP_DEV_RELATED
            | PROP_DEV_CLOCK_DOMAIN
            | PROP_DEV_IS_ALIVE
            | PROP_DEV_IS_RUNNING
            | PROP_DEV_CAN_BE_DEFAULT
            | PROP_DEV_CAN_BE_SYS_DEFAULT
            | PROP_DEV_LATENCY
            | PROP_DEV_SAFETY_OFFSET
            | PROP_DEV_BUF_FRAME_SIZE
            | PROP_DEV_IS_HIDDEN
            | PROP_DEV_ZERO_TS_PERIOD
            | PROP_DEV_CLOCK_STABLE => 4,
            PROP_NAME | PROP_MANUFACTURER | PROP_DEV_UID | PROP_DEV_MODEL_UID => {
                core::mem::size_of::<*const c_void>()
            }
            PROP_OWNED_OBJECTS => {
                if a.scope == SCOPE_INPUT { 0 } else { 3 * 4 } // stream + vol + mute
            }
            PROP_CONTROL_LIST => {
                if a.scope == SCOPE_INPUT { 0 } else { 2 * 4 } // vol + mute
            }
            PROP_DEV_STREAMS => {
                if a.scope == SCOPE_INPUT { 0 } else { 4 }
            }
            PROP_DEV_SAMPLE_RATE | PROP_DEV_ACTUAL_SAMPLE_RATE => 8,
            PROP_DEV_AVAIL_SAMPLE_RATES | PROP_DEV_BUF_FRAME_SIZE_RANGE => {
                core::mem::size_of::<AudioValueRange>()
            }
            PROP_DEV_PREF_STEREO => 8,
            PROP_DEV_PREF_LAYOUT => core::mem::size_of::<AudioChannelLayoutStereo>(),
            _ => return ERR_UNKNOWN_PROPERTY,
        },
        OBJ_STREAM_OUT => match a.selector {
            PROP_BASE_CLASS
            | PROP_CLASS
            | PROP_OWNER
            | PROP_STRM_IS_ACTIVE
            | PROP_STRM_DIRECTION
            | PROP_STRM_TERMINAL
            | PROP_STRM_START_CH
            | PROP_DEV_LATENCY => 4,
            PROP_STRM_VIRT_FMT | PROP_STRM_PHYS_FMT => {
                core::mem::size_of::<AudioStreamBasicDescription>()
            }
            PROP_STRM_AVAIL_VIRT_FMT | PROP_STRM_AVAIL_PHYS_FMT => {
                core::mem::size_of::<AudioStreamRangedDescription>()
            }
            _ => return ERR_UNKNOWN_PROPERTY,
        },
        OBJ_VOL_OUT => match a.selector {
            PROP_BASE_CLASS | PROP_CLASS | PROP_OWNER | PROP_CTRL_SCOPE | PROP_CTRL_ELEMENT => 4,
            PROP_LVL_SCALAR | PROP_LVL_DB | PROP_LVL_SCALAR_TO_DB | PROP_LVL_DB_TO_SCALAR => 4,
            PROP_LVL_DB_RANGE => core::mem::size_of::<AudioValueRange>(),
            _ => return ERR_UNKNOWN_PROPERTY,
        },
        OBJ_MUTE_OUT => match a.selector {
            PROP_BASE_CLASS
            | PROP_CLASS
            | PROP_OWNER
            | PROP_CTRL_SCOPE
            | PROP_CTRL_ELEMENT
            | PROP_BOOL_VAL => 4,
            _ => return ERR_UNKNOWN_PROPERTY,
        },
        _ => return ERR_BAD_OBJECT,
    };
    *out_sz = sz as u32;
    NO_ERR
}

unsafe fn write_val<T: Copy>(
    in_sz: u32,
    out_sz: *mut u32,
    out_data: *mut c_void,
    val: T,
) -> i32 {
    let need = core::mem::size_of::<T>() as u32;
    if in_sz < need {
        return ERR_BAD_PROPERTY_SIZE;
    }
    ptr::write_unaligned(out_data.cast::<T>(), val);
    *out_sz = need;
    NO_ERR
}

unsafe extern "C" fn drv_get_prop_data(
    _driver: DriverRef,
    obj_id: u32,
    _client_pid: i32,
    addr: *const AudioObjectPropertyAddress,
    qual_sz: u32,
    qual: *const c_void,
    in_sz: u32,
    out_sz: *mut u32,
    out_data: *mut c_void,
) -> i32 {
    if addr.is_null() || out_sz.is_null() || (in_sz > 0 && out_data.is_null()) {
        return ERR_ILLEGAL_OP;
    }
    let a = *addr;
    let rc = drv_get_prop_data_inner(obj_id, a, qual_sz, qual, in_sz, out_sz, out_data);
    log_prop(b"GET", obj_id, a.selector, a.scope, rc);
    rc
}

unsafe fn drv_get_prop_data_inner(
    obj_id: u32,
    a: AudioObjectPropertyAddress,
    qual_sz: u32,
    qual: *const c_void,
    in_sz: u32,
    out_sz: *mut u32,
    out_data: *mut c_void,
) -> i32 {
    match obj_id {
        OBJ_PLUGIN => match a.selector {
            PROP_BASE_CLASS => write_val(in_sz, out_sz, out_data, CLS_OBJECT),
            PROP_CLASS => write_val(in_sz, out_sz, out_data, CLS_PLUGIN),
            PROP_OWNER => write_val(in_sz, out_sz, out_data, 0u32),
            PROP_MANUFACTURER => write_val(in_sz, out_sz, out_data, cf_str(b"LiMac\0")),
            PROP_PLUGIN_RESOURCE_BUNDLE => write_val(in_sz, out_sz, out_data, cf_str(b"\0")),
            PROP_OWNED_OBJECTS | PROP_PLUGIN_DEVICE_LIST => {
                if in_sz < 4 {
                    *out_sz = 0;
                    return NO_ERR;
                }
                write_val(in_sz, out_sz, out_data, OBJ_DEVICE)
            }
            PROP_PLUGIN_TRANSLATE_UID => {
                let mut dev_id = 0u32;
                if qual_sz as usize >= core::mem::size_of::<*const c_void>() && !qual.is_null() {
                    let qstr = ptr::read_unaligned(qual.cast::<*const c_void>());
                    let my_uid = cf_str(b"org.tahoe-on-linux.TahoeAudio.Device\0");
                    if cf_equal(qstr, my_uid) {
                        dev_id = OBJ_DEVICE;
                    }
                }
                write_val(in_sz, out_sz, out_data, dev_id)
            }
            _ => ERR_UNKNOWN_PROPERTY,
        },
        OBJ_DEVICE => match a.selector {
            PROP_BASE_CLASS => write_val(in_sz, out_sz, out_data, CLS_OBJECT),
            PROP_CLASS => write_val(in_sz, out_sz, out_data, CLS_DEVICE),
            PROP_OWNER => write_val(in_sz, out_sz, out_data, OBJ_PLUGIN),
            PROP_NAME => write_val(in_sz, out_sz, out_data, cf_str(b"Tahoe Linux Audio\0")),
            PROP_MANUFACTURER => write_val(in_sz, out_sz, out_data, cf_str(b"LiMac\0")),
            PROP_DEV_UID => write_val(
                in_sz,
                out_sz,
                out_data,
                cf_str(b"org.tahoe-on-linux.TahoeAudio.Device\0"),
            ),
            PROP_DEV_MODEL_UID => write_val(
                in_sz,
                out_sz,
                out_data,
                cf_str(b"org.tahoe-on-linux.TahoeAudio.Model\0"),
            ),
            PROP_DEV_TRANSPORT => write_val(in_sz, out_sz, out_data, TRANSPORT_VIRTUAL),
            PROP_DEV_RELATED => write_val(in_sz, out_sz, out_data, OBJ_DEVICE),
            PROP_DEV_CLOCK_DOMAIN => write_val(in_sz, out_sz, out_data, 0u32),
            PROP_DEV_IS_ALIVE => write_val(in_sz, out_sz, out_data, 1u32),
            PROP_DEV_IS_RUNNING => {
                let running = u32::from(IO_COUNT.load(Ordering::Acquire) > 0);
                write_val(in_sz, out_sz, out_data, running)
            }
            PROP_DEV_CAN_BE_DEFAULT | PROP_DEV_CAN_BE_SYS_DEFAULT => {
                let yes = u32::from(scope_is_output_or_global(a.scope));
                write_val(in_sz, out_sz, out_data, yes)
            }
            PROP_DEV_LATENCY => write_val(in_sz, out_sz, out_data, 0u32),
            PROP_DEV_SAFETY_OFFSET => write_val(in_sz, out_sz, out_data, SAFETY_OFFSET),
            PROP_DEV_BUF_FRAME_SIZE => write_val(in_sz, out_sz, out_data, RING_FRAMES),
            PROP_DEV_BUF_FRAME_SIZE_RANGE => write_val(
                in_sz,
                out_sz,
                out_data,
                AudioValueRange { minimum: 64.0, maximum: 4096.0 },
            ),
            PROP_DEV_IS_HIDDEN => write_val(in_sz, out_sz, out_data, 0u32),
            PROP_DEV_ZERO_TS_PERIOD => write_val(in_sz, out_sz, out_data, RING_FRAMES),
            PROP_DEV_CLOCK_STABLE => write_val(in_sz, out_sz, out_data, 1u32),
            PROP_DEV_STREAMS => {
                if a.scope == SCOPE_INPUT || in_sz < 4 {
                    *out_sz = 0;
                    NO_ERR
                } else {
                    write_val(in_sz, out_sz, out_data, OBJ_STREAM_OUT)
                }
            }
            PROP_CONTROL_LIST => {
                if a.scope == SCOPE_INPUT {
                    *out_sz = 0;
                    NO_ERR
                } else {
                    let ids = [OBJ_VOL_OUT, OBJ_MUTE_OUT];
                    let cnt = ((in_sz as usize) / 4).min(ids.len());
                    for (i, &id) in ids.iter().take(cnt).enumerate() {
                        ptr::write_unaligned(out_data.cast::<u32>().add(i), id);
                    }
                    *out_sz = (cnt * 4) as u32;
                    NO_ERR
                }
            }
            PROP_OWNED_OBJECTS => {
                if a.scope == SCOPE_INPUT {
                    *out_sz = 0;
                    NO_ERR
                } else {
                    let ids = [OBJ_STREAM_OUT, OBJ_VOL_OUT, OBJ_MUTE_OUT];
                    let cnt = ((in_sz as usize) / 4).min(ids.len());
                    for (i, &id) in ids.iter().take(cnt).enumerate() {
                        ptr::write_unaligned(out_data.cast::<u32>().add(i), id);
                    }
                    *out_sz = (cnt * 4) as u32;
                    NO_ERR
                }
            }
            PROP_DEV_SAMPLE_RATE | PROP_DEV_ACTUAL_SAMPLE_RATE => {
                write_val(in_sz, out_sz, out_data, SAMPLE_RATE)
            }
            PROP_DEV_AVAIL_SAMPLE_RATES => write_val(
                in_sz,
                out_sz,
                out_data,
                AudioValueRange { minimum: SAMPLE_RATE, maximum: SAMPLE_RATE },
            ),
            PROP_DEV_PREF_STEREO => write_val(in_sz, out_sz, out_data, [1u32, 2u32]),
            PROP_DEV_PREF_LAYOUT => write_val(
                in_sz,
                out_sz,
                out_data,
                AudioChannelLayoutStereo {
                    layout_tag: 0,
                    channel_bitmap: 0,
                    num_descriptions: 2,
                    descs: [
                        AudioChannelDescription { channel_label: 1, channel_flags: 0, coordinates: [0.0; 3] },
                        AudioChannelDescription { channel_label: 2, channel_flags: 0, coordinates: [0.0; 3] },
                    ],
                },
            ),
            _ => ERR_UNKNOWN_PROPERTY,
        },
        OBJ_STREAM_OUT => match a.selector {
            PROP_BASE_CLASS => write_val(in_sz, out_sz, out_data, CLS_OBJECT),
            PROP_CLASS => write_val(in_sz, out_sz, out_data, CLS_STREAM),
            PROP_OWNER => write_val(in_sz, out_sz, out_data, OBJ_DEVICE),
            PROP_STRM_IS_ACTIVE => write_val(in_sz, out_sz, out_data, 1u32),
            PROP_STRM_DIRECTION => write_val(in_sz, out_sz, out_data, 0u32), // 0 = output
            PROP_STRM_TERMINAL => write_val(in_sz, out_sz, out_data, TERMINAL_SPEAKER),
            PROP_STRM_START_CH => write_val(in_sz, out_sz, out_data, 1u32),
            PROP_DEV_LATENCY => write_val(in_sz, out_sz, out_data, 0u32),
            PROP_STRM_VIRT_FMT | PROP_STRM_PHYS_FMT => {
                write_val(in_sz, out_sz, out_data, default_asbd())
            }
            PROP_STRM_AVAIL_VIRT_FMT | PROP_STRM_AVAIL_PHYS_FMT => write_val(
                in_sz,
                out_sz,
                out_data,
                AudioStreamRangedDescription {
                    format: default_asbd(),
                    sample_rate_range: AudioValueRange { minimum: SAMPLE_RATE, maximum: SAMPLE_RATE },
                },
            ),
            _ => ERR_UNKNOWN_PROPERTY,
        },
        OBJ_VOL_OUT => match a.selector {
            PROP_BASE_CLASS => write_val(in_sz, out_sz, out_data, CLS_LEVEL_CONTROL),
            PROP_CLASS => write_val(in_sz, out_sz, out_data, CLS_VOLUME_CONTROL),
            PROP_OWNER => write_val(in_sz, out_sz, out_data, OBJ_DEVICE),
            PROP_CTRL_SCOPE => write_val(in_sz, out_sz, out_data, SCOPE_OUTPUT),
            PROP_CTRL_ELEMENT => write_val(in_sz, out_sz, out_data, 0u32),
            PROP_LVL_SCALAR => {
                let v = f32::from_bits(VOLUME_BITS.load(Ordering::Relaxed));
                write_val(in_sz, out_sz, out_data, v)
            }
            PROP_LVL_DB => {
                let v = f32::from_bits(VOLUME_BITS.load(Ordering::Relaxed));
                write_val(in_sz, out_sz, out_data, scalar_to_db(v))
            }
            PROP_LVL_DB_RANGE => write_val(
                in_sz,
                out_sz,
                out_data,
                AudioValueRange { minimum: -96.0, maximum: 0.0 },
            ),
            PROP_LVL_SCALAR_TO_DB => {
                if in_sz < 4 {
                    return ERR_BAD_PROPERTY_SIZE;
                }
                let s = ptr::read_unaligned(out_data.cast::<f32>());
                write_val(in_sz, out_sz, out_data, scalar_to_db(s))
            }
            PROP_LVL_DB_TO_SCALAR => {
                if in_sz < 4 {
                    return ERR_BAD_PROPERTY_SIZE;
                }
                let db = ptr::read_unaligned(out_data.cast::<f32>());
                write_val(in_sz, out_sz, out_data, db_to_scalar(db))
            }
            _ => ERR_UNKNOWN_PROPERTY,
        },
        OBJ_MUTE_OUT => match a.selector {
            PROP_BASE_CLASS => write_val(in_sz, out_sz, out_data, CLS_BOOLEAN_CONTROL),
            PROP_CLASS => write_val(in_sz, out_sz, out_data, CLS_MUTE_CONTROL),
            PROP_OWNER => write_val(in_sz, out_sz, out_data, OBJ_DEVICE),
            PROP_CTRL_SCOPE => write_val(in_sz, out_sz, out_data, SCOPE_OUTPUT),
            PROP_CTRL_ELEMENT => write_val(in_sz, out_sz, out_data, 0u32),
            PROP_BOOL_VAL => write_val(in_sz, out_sz, out_data, MUTED.load(Ordering::Relaxed)),
            _ => ERR_UNKNOWN_PROPERTY,
        },
        _ => ERR_BAD_OBJECT,
    }
}

unsafe extern "C" fn drv_set_prop_data(
    _driver: DriverRef,
    obj_id: u32,
    _client_pid: i32,
    addr: *const AudioObjectPropertyAddress,
    _qual_sz: u32,
    _qual: *const c_void,
    in_sz: u32,
    in_data: *const c_void,
) -> i32 {
    if addr.is_null() || in_data.is_null() {
        return ERR_ILLEGAL_OP;
    }
    let a = *addr;
    log_prop(b"SET", obj_id, a.selector, a.scope, 1);
    match (obj_id, a.selector) {
        (OBJ_DEVICE, PROP_DEV_SAMPLE_RATE) => {
            if in_sz < 8 {
                return ERR_BAD_PROPERTY_SIZE;
            }
            let sr = ptr::read_unaligned(in_data.cast::<f64>());
            if (sr - SAMPLE_RATE).abs() < 1.0 {
                NO_ERR
            } else {
                ERR_UNSUPPORTED_OP
            }
        }
        (OBJ_VOL_OUT, PROP_LVL_SCALAR) => {
            if in_sz < 4 {
                return ERR_BAD_PROPERTY_SIZE;
            }
            let v = ptr::read_unaligned(in_data.cast::<f32>()).clamp(0.0, 1.0);
            VOLUME_BITS.store(v.to_bits(), Ordering::Relaxed);
            NO_ERR
        }
        (OBJ_VOL_OUT, PROP_LVL_DB) => {
            if in_sz < 4 {
                return ERR_BAD_PROPERTY_SIZE;
            }
            let db = ptr::read_unaligned(in_data.cast::<f32>());
            VOLUME_BITS.store(db_to_scalar(db).to_bits(), Ordering::Relaxed);
            NO_ERR
        }
        (OBJ_MUTE_OUT, PROP_BOOL_VAL) => {
            if in_sz < 4 {
                return ERR_BAD_PROPERTY_SIZE;
            }
            let m = u32::from(ptr::read_unaligned(in_data.cast::<u32>()) != 0);
            MUTED.store(m, Ordering::Relaxed);
            NO_ERR
        }
        _ => ERR_UNSUPPORTED_OP,
    }
}

unsafe extern "C" fn drv_start_io(_driver: DriverRef, obj_id: u32, _client_id: u32) -> i32 {
    if obj_id != OBJ_DEVICE {
        return ERR_BAD_OBJECT;
    }
    let prev = IO_COUNT.fetch_add(1, Ordering::AcqRel);
    if prev == 0 {
        ANCHOR_HOST_TIME.store(mach_absolute_time(), Ordering::Release);
        let fd = connect_audio_socket();
        let old = SOCK_FD.swap(fd, Ordering::AcqRel);
        if old >= 0 {
            let _ = close(old);
        }
        log_msg(if fd >= 0 { b"StartIO (conectado)\n" } else { b"StartIO (sin servidor)\n" });
    }
    NO_ERR
}

unsafe extern "C" fn drv_stop_io(_driver: DriverRef, obj_id: u32, _client_id: u32) -> i32 {
    if obj_id != OBJ_DEVICE {
        return ERR_BAD_OBJECT;
    }
    let prev = IO_COUNT.load(Ordering::Acquire);
    if prev > 0 && IO_COUNT.fetch_sub(1, Ordering::AcqRel) == 1 {
        close_audio_socket();
        log_msg(b"StopIO\n");
    }
    NO_ERR
}

unsafe extern "C" fn drv_get_zero_ts(
    _driver: DriverRef,
    obj_id: u32,
    _client_id: u32,
    out_sample_time: *mut f64,
    out_host_time: *mut u64,
    out_seed: *mut u64,
) -> i32 {
    if obj_id != OBJ_DEVICE {
        return ERR_BAD_OBJECT;
    }
    let now = mach_absolute_time();
    let anchor = ANCHOR_HOST_TIME.load(Ordering::Acquire);
    let ticks_per_ring = TICKS_PER_RING_NUM.load(Ordering::Acquire).max(1);
    let elapsed = now.saturating_sub(anchor);
    let periods = elapsed / ticks_per_ring;
    if !out_sample_time.is_null() {
        *out_sample_time = (periods as f64) * (RING_FRAMES as f64);
    }
    if !out_host_time.is_null() {
        *out_host_time = anchor.saturating_add(periods.saturating_mul(ticks_per_ring));
    }
    if !out_seed.is_null() {
        *out_seed = 1;
    }
    NO_ERR
}

unsafe extern "C" fn drv_will_do_io(
    _driver: DriverRef,
    obj_id: u32,
    _client_id: u32,
    op_id: u32,
    out_will_do: *mut u8,
    out_in_place: *mut u8,
) -> i32 {
    if obj_id != OBJ_DEVICE {
        return ERR_BAD_OBJECT;
    }
    let yes = op_id == OP_WRITE_MIX;
    if !out_will_do.is_null() {
        *out_will_do = u8::from(yes);
    }
    if !out_in_place.is_null() {
        *out_in_place = u8::from(yes);
    }
    NO_ERR
}

unsafe extern "C" fn drv_begin_io(
    _driver: DriverRef,
    _obj_id: u32,
    _client_id: u32,
    _op_id: u32,
    _frames: u32,
    _cycle: *const c_void,
) -> i32 {
    NO_ERR
}

unsafe extern "C" fn drv_do_io(
    _driver: DriverRef,
    obj_id: u32,
    _stream_id: u32,
    _client_id: u32,
    op_id: u32,
    io_frames: u32,
    _cycle: *const c_void,
    main_buf: *mut c_void,
    _sec_buf: *mut c_void,
) -> i32 {
    if obj_id != OBJ_DEVICE {
        return ERR_BAD_OBJECT;
    }
    if op_id != OP_WRITE_MIX || main_buf.is_null() || io_frames == 0 {
        return NO_ERR;
    }
    let fd = SOCK_FD.load(Ordering::Acquire);
    if fd < 0 {
        return NO_ERR;
    }
    let total_samples = (io_frames as usize).saturating_mul(CHANNELS as usize);
    let muted = MUTED.load(Ordering::Relaxed) != 0;
    let gain = if muted {
        0.0f32
    } else {
        f32::from_bits(VOLUME_BITS.load(Ordering::Relaxed))
    };

    if !muted && gain >= 0.9999 {
        let nbytes = total_samples * 4;
        let r = send(fd, main_buf.cast(), nbytes, MSG_NOSIGNAL_DARWIN);
        if r == 0 {
            close_audio_socket();
        }
    } else {
        let src = main_buf.cast::<f32>();
        let mut tmp = [0.0f32; 512];
        let mut off = 0usize;
        while off < total_samples {
            let chunk = (total_samples - off).min(tmp.len());
            for (i, dst) in tmp.iter_mut().take(chunk).enumerate() {
                *dst = if muted { 0.0 } else { *src.add(off + i) * gain };
            }
            let r = send(fd, tmp.as_ptr().cast(), chunk * 4, MSG_NOSIGNAL_DARWIN);
            if r == 0 {
                close_audio_socket();
                break;
            }
            off += chunk;
        }
    }
    NO_ERR
}

unsafe extern "C" fn drv_end_io(
    _driver: DriverRef,
    _obj_id: u32,
    _client_id: u32,
    _op_id: u32,
    _frames: u32,
    _cycle: *const c_void,
) -> i32 {
    NO_ERR
}
