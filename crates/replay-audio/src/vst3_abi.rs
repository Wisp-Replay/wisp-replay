//! Pure-Rust Steinberg VST 3.7+ Windows COM ABI bindings & bundle discovery (`P3-06`).
//!
//! **Safety boundary**: [`probe_vst3_binary`] and [`LoadedVst3Plugin`] are intended to execute
//! **exclusively inside the isolated `wisp.exe --vst3-worker` child process** so a misbehaving
//! third-party `.vst3` DLL can never crash or corrupt the main Instant Replay daemon.

#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::ffi::{OsStr, c_char, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};

use replay_core::{Vst3ParamDescriptor, Vst3PluginInfo};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
};
use windows_core::{PCSTR, PCWSTR};

use crate::AUDIO_SAMPLE_RATE;

/// 16-byte Steinberg `TUID` (`FUID`).
pub type TUID = [u8; 16];
/// Steinberg `tresult` (matches Windows `HRESULT` under `COM_COMPATIBLE = 1`).
pub type TResult = i32;

const K_RESULT_OK: TResult = 0;
const K_NOT_IMPLEMENTED: TResult = -2147467263_i32; // E_NOTIMPL (0x80004001)
const K_NO_INTERFACE: TResult = -2147467262_i32; // E_NOINTERFACE (0x80004002)
const K_INVALID_ARG: TResult = -2147024809_i32; // E_INVALIDARG (0x80070057)

const K_AUDIO: i32 = 0;
const K_INPUT: i32 = 0;
const K_OUTPUT: i32 = 1;
const K_REALTIME: i32 = 0;
const K_SAMPLE32: i32 = 0;
const SPEAKER_EMPTY: u64 = 0; // deactivated / unused auxiliary bus
const SPEAKER_MONO: u64 = 0x01; // kSpeakerM
const SPEAKER_STEREO: u64 = 0x03; // kSpeakerL | kSpeakerR
const MAX_AUDIO_BUSES: usize = 8;
const K_CAN_AUTOMATE: i32 = 1 << 0;
const K_IS_READ_ONLY: i32 = 1 << 1;
const K_IS_HIDDEN: i32 = 1 << 4;
const K_CTX_PLAYING: u32 = 1 << 1;
const K_CTX_TEMPO_VALID: u32 = 1 << 10;
const K_CTX_TIME_SIG_VALID: u32 = 1 << 13;
const K_IB_SEEK_SET: i32 = 0;
const K_IB_SEEK_CUR: i32 = 1;
const K_IB_SEEK_END: i32 = 2;

/// Steinberg `INLINE_UID(l1, l2, l3, l4)` byte layout for Windows (`COM_COMPATIBLE = 1`).
#[must_use]
pub const fn vst3_com_uid(l1: u32, l2: u32, l3: u32, l4: u32) -> TUID {
    [
        (l1 & 0xFF) as u8,
        ((l1 >> 8) & 0xFF) as u8,
        ((l1 >> 16) & 0xFF) as u8,
        ((l1 >> 24) & 0xFF) as u8,
        ((l2 >> 16) & 0xFF) as u8,
        ((l2 >> 24) & 0xFF) as u8,
        (l2 & 0xFF) as u8,
        ((l2 >> 8) & 0xFF) as u8,
        ((l3 >> 24) & 0xFF) as u8,
        ((l3 >> 16) & 0xFF) as u8,
        ((l3 >> 8) & 0xFF) as u8,
        (l3 & 0xFF) as u8,
        ((l4 >> 24) & 0xFF) as u8,
        ((l4 >> 16) & 0xFF) as u8,
        ((l4 >> 8) & 0xFF) as u8,
        (l4 & 0xFF) as u8,
    ]
}

const IID_FUNKNOWN: TUID = vst3_com_uid(0x0000_0000, 0x0000_0000, 0xC000_0000, 0x0000_0046);
const IID_IPLUGIN_FACTORY2: TUID = vst3_com_uid(0x0007_B650, 0xF24B_4C0B, 0xA464_EDB9, 0xF00B_2ABB);
const IID_ICOMPONENT: TUID = vst3_com_uid(0xE831_FF31, 0xF2D5_4301, 0x928E_BBEE, 0x2569_7802);
const IID_IAUDIO_PROCESSOR: TUID = vst3_com_uid(0x4204_3F99, 0xB7DA_453C, 0xA569_E79D, 0x9AAE_C33D);
const IID_IEDIT_CONTROLLER: TUID = vst3_com_uid(0xDCD7_BBE3, 0x7742_448D, 0xA874_AACC, 0x979C_759E);
const IID_IHOST_APPLICATION: TUID =
    vst3_com_uid(0x58E5_95CC, 0xDB2D_4969, 0x8B6A_AF8C, 0x36A6_64E5);
const IID_IPARAMETER_CHANGES: TUID =
    vst3_com_uid(0xA477_9663, 0x0BB6_4A56, 0xB443_84A8, 0x466F_EB9D);
const IID_IPARAM_VALUE_QUEUE: TUID =
    vst3_com_uid(0x0126_3A18, 0xED07_4F6F, 0x98C9_D356, 0x4686_F9BA);
const IID_IBSTREAM: TUID = vst3_com_uid(0xC3BF_6EA2, 0x3099_4752, 0x9B6B_F990, 0x1EE3_3E9B);
const IID_ICONNECTION_POINT: TUID =
    vst3_com_uid(0x70A4_156F, 0x6E6E_4026, 0x9891_48BF, 0xAA60_D8D1);

#[must_use]
pub fn tuid_to_hex(uid: &TUID) -> String {
    let mut s = String::with_capacity(32);
    for b in uid {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02X}");
    }
    s
}

#[must_use]
pub fn hex_to_tuid(hex: &str) -> Option<TUID> {
    let clean = hex.trim();
    if clean.len() != 32 || !clean.is_ascii() {
        return None;
    }
    let mut out = [0_u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&clean[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

// ── Windows VST3 Bundle Discovery (Pure Filesystem, Zero DLL Loading) ───────────────────────

/// Default Windows VST3 installation directories per the Steinberg VST 3.7 packaging spec.
#[must_use]
pub fn default_vst3_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(common) = std::env::var_os("CommonProgramFiles") {
        dirs.push(PathBuf::from(common).join("VST3"));
    } else {
        dirs.push(PathBuf::from(r"C:\Program Files\Common Files\VST3"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(
            PathBuf::from(local)
                .join("Programs")
                .join("Common")
                .join("VST3"),
        );
    }
    dirs
}

/// Resolve a `.vst3` bundle directory or legacy single-file DLL path to the actual `x86_64-win`
/// PE DLL binary to load inside the worker.
#[must_use]
pub fn resolve_vst3_binary_path(entry: &Path) -> Option<PathBuf> {
    if entry.is_file() {
        let is_vst3 = entry
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("vst3"));
        return is_vst3.then(|| entry.to_path_buf());
    }
    if entry.is_dir() {
        let arch_dir = entry.join("Contents").join("x86_64-win");
        if arch_dir.is_dir() {
            if let Some(name) = entry.file_name() {
                let exact = arch_dir.join(name);
                if exact.is_file() {
                    return Some(exact);
                }
            }
            if let Ok(rd) = std::fs::read_dir(&arch_dir) {
                for item in rd.flatten() {
                    let p = item.path();
                    if p.is_file()
                        && p.extension()
                            .and_then(OsStr::to_str)
                            .is_some_and(|e| e.eq_ignore_ascii_case("vst3"))
                    {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

/// Recursively discover `(bundle_path, binary_path)` pairs across default + user VST3 folders
/// without loading any third-party code into the caller process.
#[must_use]
pub fn discover_vst3_bundles(extra_dirs: &[PathBuf]) -> Vec<(PathBuf, PathBuf)> {
    let mut roots = default_vst3_search_dirs();
    for dir in extra_dirs {
        if !dir.as_os_str().is_empty() && !roots.iter().any(|r| r == dir) {
            roots.push(dir.clone());
        }
    }
    let mut found = Vec::new();
    for root in roots {
        if root.is_dir() {
            walk_vst3_dir(&root, 0, &mut found);
        }
    }
    found.sort_by(|a, b| a.1.cmp(&b.1));
    found.dedup_by(|a, b| a.1 == b.1);
    found
}

fn walk_vst3_dir(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, PathBuf)>) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let has_vst3_ext = path
            .extension()
            .and_then(OsStr::to_str)
            .is_some_and(|e| e.eq_ignore_ascii_case("vst3"));
        if has_vst3_ext {
            if let Some(bin) = resolve_vst3_binary_path(&path) {
                out.push((path, bin));
            }
        } else if path.is_dir() {
            walk_vst3_dir(&path, depth + 1, out);
        }
    }
}

// ── Steinberg VST3 COM Vtable Definitions ────────────────────────────────────────────────────

#[repr(C)]
struct FUnknownVtbl {
    queryInterface:
        unsafe extern "system" fn(*mut c_void, *const TUID, *mut *mut c_void) -> TResult,
    addRef: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct FUnknown {
    vtbl: *const FUnknownVtbl,
}

#[repr(C)]
struct PFactoryInfo {
    vendor: [c_char; 64],
    url: [c_char; 256],
    email: [c_char; 128],
    flags: i32,
}

#[repr(C)]
struct PClassInfo {
    cid: TUID,
    cardinality: i32,
    category: [c_char; 32],
    name: [c_char; 64],
}

#[repr(C)]
struct PClassInfo2 {
    cid: TUID,
    cardinality: i32,
    category: [c_char; 32],
    name: [c_char; 64],
    class_flags: u32,
    sub_categories: [c_char; 128],
    vendor: [c_char; 64],
    version: [c_char; 64],
    sdk_version: [c_char; 64],
}

#[repr(C)]
struct IPluginFactoryVtbl {
    base: FUnknownVtbl,
    getFactoryInfo: unsafe extern "system" fn(*mut c_void, *mut PFactoryInfo) -> TResult,
    countClasses: unsafe extern "system" fn(*mut c_void) -> i32,
    getClassInfo: unsafe extern "system" fn(*mut c_void, i32, *mut PClassInfo) -> TResult,
    createInstance: unsafe extern "system" fn(
        *mut c_void,
        *const TUID,
        *const TUID,
        *mut *mut c_void,
    ) -> TResult,
}

#[repr(C)]
struct IPluginFactory {
    vtbl: *const IPluginFactoryVtbl,
}

#[repr(C)]
struct IPluginFactory2Vtbl {
    base: IPluginFactoryVtbl,
    getClassInfo2: unsafe extern "system" fn(*mut c_void, i32, *mut PClassInfo2) -> TResult,
}

#[repr(C)]
struct IPluginFactory2 {
    vtbl: *const IPluginFactory2Vtbl,
}

#[repr(C)]
struct IPluginBaseVtbl {
    base: FUnknownVtbl,
    initialize: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
    terminate: unsafe extern "system" fn(*mut c_void) -> TResult,
}

#[repr(C)]
struct IComponentVtbl {
    base: IPluginBaseVtbl,
    getControllerClassId: unsafe extern "system" fn(*mut c_void, *mut TUID) -> TResult,
    setIoMode: unsafe extern "system" fn(*mut c_void, i32) -> TResult,
    getBusCount: unsafe extern "system" fn(*mut c_void, i32, i32) -> i32,
    getBusInfo: unsafe extern "system" fn(*mut c_void, i32, i32, i32, *mut c_void) -> TResult,
    getRoutingInfo: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> TResult,
    activateBus: unsafe extern "system" fn(*mut c_void, i32, i32, i32, u8) -> TResult,
    setActive: unsafe extern "system" fn(*mut c_void, u8) -> TResult,
    setState: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
    getState: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
}

#[repr(C)]
struct IComponent {
    vtbl: *const IComponentVtbl,
}

#[repr(C)]
struct ProcessSetup {
    process_mode: i32,
    symbolic_sample_size: i32,
    max_samples_per_block: i32,
    sample_rate: f64,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct AudioBusBuffers {
    num_channels: i32,
    silence_flags: u64,
    channel_buffers32: *mut *mut f32,
}

#[repr(C)]
struct Chord {
    key_note: u8,
    root_note: u8,
    chord_mask: i16,
}

#[repr(C)]
struct FrameRate {
    frames_per_second: u32,
    flags: u32,
}

/// Steinberg `Vst::ProcessContext` (VST 3.7+ C ABI).
#[repr(C)]
struct ProcessContext {
    state: u32,
    sample_rate: f64,
    project_time_samples: i64,
    system_time_ns: i64,
    continous_time_samples: i64,
    project_time_music: f64,
    bar_position_music: f64,
    cycle_start_music: f64,
    cycle_end_music: f64,
    tempo: f64,
    time_sig_numerator: i32,
    time_sig_denominator: i32,
    chord: Chord,
    smpte_offset_subframes: i32,
    frame_rate: FrameRate,
    samples_to_next_clock: i32,
}

impl ProcessContext {
    fn new(sample_rate: f64) -> Self {
        Self {
            state: K_CTX_PLAYING | K_CTX_TEMPO_VALID | K_CTX_TIME_SIG_VALID,
            sample_rate,
            project_time_samples: 0,
            system_time_ns: 0,
            continous_time_samples: 0,
            project_time_music: 0.0,
            bar_position_music: 0.0,
            cycle_start_music: 0.0,
            cycle_end_music: 0.0,
            tempo: 120.0,
            time_sig_numerator: 4,
            time_sig_denominator: 4,
            chord: Chord {
                key_note: 0,
                root_note: 0,
                chord_mask: 0,
            },
            smpte_offset_subframes: 0,
            frame_rate: FrameRate {
                frames_per_second: 60,
                flags: 0,
            },
            samples_to_next_clock: 0,
        }
    }
}

#[repr(C)]
struct ProcessData {
    process_mode: i32,
    symbolic_sample_size: i32,
    num_samples: i32,
    num_inputs: i32,
    num_outputs: i32,
    inputs: *mut AudioBusBuffers,
    outputs: *mut AudioBusBuffers,
    input_parameter_changes: *mut c_void,
    output_parameter_changes: *mut c_void,
    input_events: *mut c_void,
    output_events: *mut c_void,
    process_context: *mut ProcessContext,
}

#[repr(C)]
struct IAudioProcessorVtbl {
    base: FUnknownVtbl,
    setBusArrangements:
        unsafe extern "system" fn(*mut c_void, *mut u64, i32, *mut u64, i32) -> TResult,
    getBusArrangement: unsafe extern "system" fn(*mut c_void, i32, i32, *mut u64) -> TResult,
    canProcessSampleSize: unsafe extern "system" fn(*mut c_void, i32) -> TResult,
    getLatencySamples: unsafe extern "system" fn(*mut c_void) -> u32,
    setupProcessing: unsafe extern "system" fn(*mut c_void, *mut ProcessSetup) -> TResult,
    setProcessing: unsafe extern "system" fn(*mut c_void, u8) -> TResult,
    process: unsafe extern "system" fn(*mut c_void, *mut ProcessData) -> TResult,
    getTailSamples: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IAudioProcessor {
    vtbl: *const IAudioProcessorVtbl,
}

#[repr(C)]
struct ParameterInfo {
    id: u32,
    title: [u16; 128],
    short_title: [u16; 128],
    units: [u16; 128],
    step_count: i32,
    default_normalized_value: f64,
    unit_id: i32,
    flags: i32,
}

#[repr(C)]
struct IEditControllerVtbl {
    base: IPluginBaseVtbl,
    setComponentState: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
    setState: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
    getState: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
    getParameterCount: unsafe extern "system" fn(*mut c_void) -> i32,
    getParameterInfo: unsafe extern "system" fn(*mut c_void, i32, *mut ParameterInfo) -> TResult,
    getParamStringByValue: unsafe extern "system" fn(*mut c_void, u32, f64, *mut u16) -> TResult,
    getParamValueByString:
        unsafe extern "system" fn(*mut c_void, u32, *mut u16, *mut f64) -> TResult,
    normalizedParamToPlain: unsafe extern "system" fn(*mut c_void, u32, f64) -> f64,
    plainParamToNormalized: unsafe extern "system" fn(*mut c_void, u32, f64) -> f64,
    getParamNormalized: unsafe extern "system" fn(*mut c_void, u32) -> f64,
    setParamNormalized: unsafe extern "system" fn(*mut c_void, u32, f64) -> TResult,
    setComponentHandler: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
    createView: unsafe extern "system" fn(*mut c_void, *const c_char) -> *mut c_void,
}

#[repr(C)]
struct IEditController {
    vtbl: *const IEditControllerVtbl,
}

#[repr(C)]
struct IConnectionPointVtbl {
    base: FUnknownVtbl,
    connect: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
    disconnect: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
    notify: unsafe extern "system" fn(*mut c_void, *mut c_void) -> TResult,
}

#[repr(C)]
struct IConnectionPoint {
    vtbl: *const IConnectionPointVtbl,
}

// ── Minimal Host COM Objects (IHostApplication + IParameterChanges) ─────────────────────────

#[repr(C)]
struct IHostApplicationVtbl {
    base: FUnknownVtbl,
    getName: unsafe extern "system" fn(*mut c_void, *mut u16) -> TResult,
    createInstance:
        unsafe extern "system" fn(*mut c_void, *mut TUID, *mut TUID, *mut *mut c_void) -> TResult,
}

#[repr(C)]
struct WispHostApplication {
    vtbl: *const IHostApplicationVtbl,
    ref_count: AtomicU32,
}

unsafe extern "system" fn host_qi(
    this: *mut c_void,
    iid: *const TUID,
    obj: *mut *mut c_void,
) -> TResult {
    if iid.is_null() || obj.is_null() {
        return K_INVALID_ARG;
    }
    // SAFETY: Caller passed valid pointers per COM contract.
    let target = unsafe { *iid };
    if target == IID_FUNKNOWN || target == IID_IHOST_APPLICATION {
        unsafe {
            *obj = this;
            host_add_ref(this);
        }
        K_RESULT_OK
    } else {
        unsafe {
            *obj = ptr::null_mut();
        }
        K_NO_INTERFACE
    }
}

unsafe extern "system" fn host_add_ref(this: *mut c_void) -> u32 {
    let me = unsafe { &*(this.cast::<WispHostApplication>()) };
    me.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn host_release(this: *mut c_void) -> u32 {
    let me = unsafe { &*(this.cast::<WispHostApplication>()) };
    me.ref_count
        .fetch_sub(1, Ordering::AcqRel)
        .saturating_sub(1)
}

unsafe extern "system" fn host_get_name(_this: *mut c_void, name: *mut u16) -> TResult {
    if name.is_null() {
        return K_INVALID_ARG;
    }
    let text = "Wisp\0";
    for (i, unit) in text.encode_utf16().enumerate() {
        // SAFETY: `String128` holds 128 UTF-16 code units.
        unsafe {
            *name.add(i) = unit;
        }
    }
    K_RESULT_OK
}

unsafe extern "system" fn host_create_instance(
    _this: *mut c_void,
    _cid: *mut TUID,
    _iid: *mut TUID,
    obj: *mut *mut c_void,
) -> TResult {
    if !obj.is_null() {
        unsafe {
            *obj = ptr::null_mut();
        }
    }
    K_NOT_IMPLEMENTED
}

static HOST_APP_VTBL: IHostApplicationVtbl = IHostApplicationVtbl {
    base: FUnknownVtbl {
        queryInterface: host_qi,
        addRef: host_add_ref,
        release: host_release,
    },
    getName: host_get_name,
    createInstance: host_create_instance,
};

// ── Minimal Pure-Rust In-Memory `IBStream` for `IComponent::getState -> setComponentState` ──

#[repr(C)]
struct IBStreamVtbl {
    base: FUnknownVtbl,
    read: unsafe extern "system" fn(*mut c_void, *mut c_void, i32, *mut i32) -> TResult,
    write: unsafe extern "system" fn(*mut c_void, *mut c_void, i32, *mut i32) -> TResult,
    seek: unsafe extern "system" fn(*mut c_void, i64, i32, *mut i64) -> TResult,
    tell: unsafe extern "system" fn(*mut c_void, *mut i64) -> TResult,
}

#[repr(C)]
struct MemoryBStream {
    vtbl: *const IBStreamVtbl,
    ref_count: AtomicU32,
    data: Vec<u8>,
    pos: usize,
}

impl MemoryBStream {
    fn new() -> Self {
        Self {
            vtbl: &MEMORY_BSTREAM_VTBL,
            ref_count: AtomicU32::new(1),
            data: Vec::new(),
            pos: 0,
        }
    }
}

unsafe extern "system" fn bstream_qi(
    this: *mut c_void,
    iid: *const TUID,
    obj: *mut *mut c_void,
) -> TResult {
    if iid.is_null() || obj.is_null() {
        return K_INVALID_ARG;
    }
    let target = unsafe { *iid };
    if target == IID_FUNKNOWN || target == IID_IBSTREAM {
        unsafe {
            *obj = this;
            bstream_add_ref(this);
        }
        K_RESULT_OK
    } else {
        unsafe {
            *obj = ptr::null_mut();
        }
        K_NO_INTERFACE
    }
}

unsafe extern "system" fn bstream_add_ref(this: *mut c_void) -> u32 {
    let me = unsafe { &*(this.cast::<MemoryBStream>()) };
    me.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn bstream_release(this: *mut c_void) -> u32 {
    let me = unsafe { &*(this.cast::<MemoryBStream>()) };
    me.ref_count
        .fetch_sub(1, Ordering::AcqRel)
        .saturating_sub(1)
}

unsafe extern "system" fn bstream_read(
    this: *mut c_void,
    buffer: *mut c_void,
    num_bytes: i32,
    num_bytes_read: *mut i32,
) -> TResult {
    if buffer.is_null() || num_bytes < 0 {
        return K_INVALID_ARG;
    }
    let me = unsafe { &mut *(this.cast::<MemoryBStream>()) };
    let avail = me.data.len().saturating_sub(me.pos);
    let to_read = (num_bytes as usize).min(avail);
    if to_read > 0 {
        unsafe {
            ptr::copy_nonoverlapping(me.data.as_ptr().add(me.pos), buffer.cast::<u8>(), to_read);
        }
        me.pos += to_read;
    }
    if !num_bytes_read.is_null() {
        unsafe {
            *num_bytes_read = to_read as i32;
        }
    }
    K_RESULT_OK
}

unsafe extern "system" fn bstream_write(
    this: *mut c_void,
    buffer: *mut c_void,
    num_bytes: i32,
    num_bytes_written: *mut i32,
) -> TResult {
    if buffer.is_null() || num_bytes < 0 {
        return K_INVALID_ARG;
    }
    let me = unsafe { &mut *(this.cast::<MemoryBStream>()) };
    let n = num_bytes as usize;
    if n > 0 {
        // Bound state stream to 4 MiB so a misbehaving plugin cannot OOM the worker.
        if me.pos.saturating_add(n) > 4 * 1024 * 1024 {
            return K_INVALID_ARG;
        }
        let end = me.pos + n;
        if end > me.data.len() {
            me.data.resize(end, 0);
        }
        unsafe {
            ptr::copy_nonoverlapping(buffer.cast::<u8>(), me.data.as_mut_ptr().add(me.pos), n);
        }
        me.pos = end;
    }
    if !num_bytes_written.is_null() {
        unsafe {
            *num_bytes_written = n as i32;
        }
    }
    K_RESULT_OK
}

unsafe extern "system" fn bstream_seek(
    this: *mut c_void,
    pos: i64,
    mode: i32,
    result: *mut i64,
) -> TResult {
    let me = unsafe { &mut *(this.cast::<MemoryBStream>()) };
    let base: i64 = match mode {
        K_IB_SEEK_SET => 0,
        K_IB_SEEK_CUR => me.pos as i64,
        K_IB_SEEK_END => me.data.len() as i64,
        _ => return K_INVALID_ARG,
    };
    let next = base.saturating_add(pos);
    if next < 0 {
        return K_INVALID_ARG;
    }
    me.pos = (next as usize).min(me.data.len());
    if !result.is_null() {
        unsafe {
            *result = me.pos as i64;
        }
    }
    K_RESULT_OK
}

unsafe extern "system" fn bstream_tell(this: *mut c_void, pos: *mut i64) -> TResult {
    if pos.is_null() {
        return K_INVALID_ARG;
    }
    let me = unsafe { &*(this.cast::<MemoryBStream>()) };
    unsafe {
        *pos = me.pos as i64;
    }
    K_RESULT_OK
}

static MEMORY_BSTREAM_VTBL: IBStreamVtbl = IBStreamVtbl {
    base: FUnknownVtbl {
        queryInterface: bstream_qi,
        addRef: bstream_add_ref,
        release: bstream_release,
    },
    read: bstream_read,
    write: bstream_write,
    seek: bstream_seek,
    tell: bstream_tell,
};

#[repr(C)]
struct IParamValueQueueVtbl {
    base: FUnknownVtbl,
    getParameterId: unsafe extern "system" fn(*mut c_void) -> u32,
    getPointCount: unsafe extern "system" fn(*mut c_void) -> i32,
    getPoint: unsafe extern "system" fn(*mut c_void, i32, *mut i32, *mut f64) -> TResult,
    addPoint: unsafe extern "system" fn(*mut c_void, i32, f64, *mut i32) -> TResult,
}

#[repr(C)]
struct SingleParamQueue {
    vtbl: *const IParamValueQueueVtbl,
    param_id: u32,
    value: f64,
}

unsafe extern "system" fn pvq_qi(
    this: *mut c_void,
    iid: *const TUID,
    obj: *mut *mut c_void,
) -> TResult {
    if iid.is_null() || obj.is_null() {
        return K_INVALID_ARG;
    }
    let target = unsafe { *iid };
    if target == IID_FUNKNOWN || target == IID_IPARAM_VALUE_QUEUE {
        unsafe {
            *obj = this;
        }
        K_RESULT_OK
    } else {
        unsafe {
            *obj = ptr::null_mut();
        }
        K_NO_INTERFACE
    }
}

unsafe extern "system" fn static_ref(_this: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn pvq_get_id(this: *mut c_void) -> u32 {
    unsafe { (*(this.cast::<SingleParamQueue>())).param_id }
}

unsafe extern "system" fn pvq_get_point_count(_this: *mut c_void) -> i32 {
    1
}

unsafe extern "system" fn pvq_get_point(
    this: *mut c_void,
    index: i32,
    sample_offset: *mut i32,
    value: *mut f64,
) -> TResult {
    if index != 0 || sample_offset.is_null() || value.is_null() {
        return K_INVALID_ARG;
    }
    let q = unsafe { &*(this.cast::<SingleParamQueue>()) };
    unsafe {
        *sample_offset = 0;
        *value = q.value;
    }
    K_RESULT_OK
}

unsafe extern "system" fn pvq_add_point(
    _this: *mut c_void,
    _offset: i32,
    _value: f64,
    _index: *mut i32,
) -> TResult {
    K_NOT_IMPLEMENTED
}

static PARAM_QUEUE_VTBL: IParamValueQueueVtbl = IParamValueQueueVtbl {
    base: FUnknownVtbl {
        queryInterface: pvq_qi,
        addRef: static_ref,
        release: static_ref,
    },
    getParameterId: pvq_get_id,
    getPointCount: pvq_get_point_count,
    getPoint: pvq_get_point,
    addPoint: pvq_add_point,
};

#[repr(C)]
struct IParameterChangesVtbl {
    base: FUnknownVtbl,
    getParameterCount: unsafe extern "system" fn(*mut c_void) -> i32,
    getParameterData: unsafe extern "system" fn(*mut c_void, i32) -> *mut c_void,
    addParameterData: unsafe extern "system" fn(*mut c_void, *const u32, *mut i32) -> *mut c_void,
}

#[repr(C)]
struct PendingParamChanges {
    vtbl: *const IParameterChangesVtbl,
    queues: Vec<SingleParamQueue>,
}

unsafe extern "system" fn pc_qi(
    this: *mut c_void,
    iid: *const TUID,
    obj: *mut *mut c_void,
) -> TResult {
    if iid.is_null() || obj.is_null() {
        return K_INVALID_ARG;
    }
    let target = unsafe { *iid };
    if target == IID_FUNKNOWN || target == IID_IPARAMETER_CHANGES {
        unsafe {
            *obj = this;
        }
        K_RESULT_OK
    } else {
        unsafe {
            *obj = ptr::null_mut();
        }
        K_NO_INTERFACE
    }
}

unsafe extern "system" fn pc_count(this: *mut c_void) -> i32 {
    let pc = unsafe { &*(this.cast::<PendingParamChanges>()) };
    pc.queues.len() as i32
}

unsafe extern "system" fn pc_get_data(this: *mut c_void, index: i32) -> *mut c_void {
    let pc = unsafe { &mut *(this.cast::<PendingParamChanges>()) };
    let Ok(idx) = usize::try_from(index) else {
        return ptr::null_mut();
    };
    pc.queues
        .get_mut(idx)
        .map_or(ptr::null_mut(), |q| ptr::from_mut(q).cast::<c_void>())
}

unsafe extern "system" fn pc_add_data(
    _this: *mut c_void,
    _id: *const u32,
    _index: *mut i32,
) -> *mut c_void {
    ptr::null_mut()
}

static PARAM_CHANGES_VTBL: IParameterChangesVtbl = IParameterChangesVtbl {
    base: FUnknownVtbl {
        queryInterface: pc_qi,
        addRef: static_ref,
        release: static_ref,
    },
    getParameterCount: pc_count,
    getParameterData: pc_get_data,
    addParameterData: pc_add_data,
};

// ── Safe Helper Conversions ──────────────────────────────────────────────────────────────────

fn c_buf_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).trim().to_string()
}

fn utf16_buf_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len]).trim().to_string()
}

fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

type InitDllFn = unsafe extern "C" fn() -> bool;
type ExitDllFn = unsafe extern "C" fn() -> bool;
type GetPluginFactoryFn = unsafe extern "system" fn() -> *mut IPluginFactory;

struct LoadedDll {
    module: HMODULE,
    exit_dll: Option<ExitDllFn>,
}

impl LoadedDll {
    fn open(binary_path: &Path) -> Result<Self, String> {
        let wide = wide_path(binary_path);
        // SAFETY: Loads user-selected `.vst3` PE module inside the isolated worker process.
        let module =
            unsafe { LoadLibraryExW(PCWSTR(wide.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH) }
                .map_err(|e| format!("LoadLibraryExW({}): {e}", binary_path.display()))?;

        // Optional `InitDll()` exported by standard Steinberg VST3 modules on Windows.
        let init_sym = unsafe { GetProcAddress(module, PCSTR(c"InitDll".as_ptr().cast())) };
        if let Some(sym) = init_sym {
            // SAFETY: Matches Steinberg VST3 Windows `bool InitDll()` entry point.
            let init_fn: InitDllFn = unsafe { std::mem::transmute(sym) };
            if !unsafe { init_fn() } {
                unsafe {
                    let _ = FreeLibrary(module);
                }
                return Err(format!(
                    "VST3 InitDll() returned false for {}",
                    binary_path.display()
                ));
            }
        }
        let exit_dll = unsafe { GetProcAddress(module, PCSTR(c"ExitDll".as_ptr().cast())) }
            .map(|sym| unsafe { std::mem::transmute::<_, ExitDllFn>(sym) });

        Ok(Self { module, exit_dll })
    }

    fn get_plugin_factory(&self) -> Result<*mut IPluginFactory, String> {
        let sym =
            unsafe { GetProcAddress(self.module, PCSTR(c"GetPluginFactory".as_ptr().cast())) }
                .ok_or_else(|| "VST3 DLL does not export GetPluginFactory".to_string())?;
        // SAFETY: Matches Steinberg VST3 `IPluginFactory* GetPluginFactory()`.
        let factory_fn: GetPluginFactoryFn = unsafe { std::mem::transmute(sym) };
        let factory = unsafe { factory_fn() };
        if factory.is_null() {
            return Err("GetPluginFactory() returned null".to_string());
        }
        Ok(factory)
    }
}

impl Drop for LoadedDll {
    fn drop(&mut self) {
        if let Some(exit_fn) = self.exit_dll {
            unsafe {
                let _ = exit_fn();
            }
        }
        unsafe {
            let _ = FreeLibrary(self.module);
        }
    }
}

/// Probe one resolved `.vst3` PE binary inside the sandboxed worker and return all exported
/// `"Audio Module Class"` plugins.
pub fn probe_vst3_binary(
    bundle_path: &Path,
    binary_path: &Path,
) -> Result<Vec<Vst3PluginInfo>, String> {
    let dll = LoadedDll::open(binary_path)?;
    let factory = dll.get_plugin_factory()?;

    // Query optional `IPluginFactory2` for vendor / version / subcategories.
    let mut factory2: *mut c_void = ptr::null_mut();
    let has_f2 = unsafe {
        ((*(*factory).vtbl).base.queryInterface)(
            factory.cast(),
            &IID_IPLUGIN_FACTORY2,
            &mut factory2,
        ) == K_RESULT_OK
            && !factory2.is_null()
    };

    let count = unsafe { ((*(*factory).vtbl).countClasses)(factory.cast()) }.max(0);
    let mut out = Vec::new();
    for i in 0..count {
        if has_f2 {
            let f2 = factory2.cast::<IPluginFactory2>();
            let mut info2: PClassInfo2 = unsafe { std::mem::zeroed() };
            if unsafe { ((*(*f2).vtbl).getClassInfo2)(f2.cast(), i, &mut info2) } == K_RESULT_OK {
                let cat = c_buf_to_string(&info2.category);
                if cat == "Audio Module Class" {
                    out.push(Vst3PluginInfo {
                        name: c_buf_to_string(&info2.name),
                        vendor: c_buf_to_string(&info2.vendor),
                        version: c_buf_to_string(&info2.version),
                        subcategories: c_buf_to_string(&info2.sub_categories),
                        class_id_hex: tuid_to_hex(&info2.cid),
                        bundle_path: bundle_path.to_path_buf(),
                        binary_path: binary_path.to_path_buf(),
                    });
                }
                continue;
            }
        }
        let mut info: PClassInfo = unsafe { std::mem::zeroed() };
        if unsafe { ((*(*factory).vtbl).getClassInfo)(factory.cast(), i, &mut info) } == K_RESULT_OK
        {
            let cat = c_buf_to_string(&info.category);
            if cat == "Audio Module Class" {
                out.push(Vst3PluginInfo {
                    name: c_buf_to_string(&info.name),
                    vendor: String::new(),
                    version: String::new(),
                    subcategories: String::new(),
                    class_id_hex: tuid_to_hex(&info.cid),
                    bundle_path: bundle_path.to_path_buf(),
                    binary_path: binary_path.to_path_buf(),
                });
            }
        }
    }

    if has_f2 {
        unsafe {
            let f2 = factory2.cast::<FUnknown>();
            ((*(*f2).vtbl).release)(factory2);
        }
    }
    unsafe {
        ((*(*factory).vtbl).base.release)(factory.cast());
    }
    Ok(out)
}

/// Negotiated input/output audio bus layout enforced between `setBusArrangements` and `process`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NegotiatedBusLayout {
    Stereo,
    MonoToStereo,
    Mono,
}

impl NegotiatedBusLayout {
    #[must_use]
    const fn input_channels(self) -> i32 {
        match self {
            Self::Stereo => 2,
            Self::MonoToStereo | Self::Mono => 1,
        }
    }

    #[must_use]
    const fn output_channels(self) -> i32 {
        match self {
            Self::Stereo | Self::MonoToStereo => 2,
            Self::Mono => 1,
        }
    }
}

/// Negotiated main-bus channel layout + component audio bus counts enforced between
/// `setBusArrangements`, `activateBus`, and `process`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NegotiatedBusConfig {
    pub(crate) layout: NegotiatedBusLayout,
    pub(crate) in_bus_count: usize,
    pub(crate) out_bus_count: usize,
}

unsafe fn try_bus_arrangements(
    processor: *mut IAudioProcessor,
    main_in: u64,
    main_out: u64,
    aux_in_defaults: &[u64],
    aux_out_defaults: &[u64],
) -> TResult {
    let total_in = 1 + aux_in_defaults.len();
    let total_out = 1 + aux_out_defaults.len();

    if total_in > 1 || total_out > 1 {
        let mut in_arr = [SPEAKER_EMPTY; MAX_AUDIO_BUSES];
        let mut out_arr = [SPEAKER_EMPTY; MAX_AUDIO_BUSES];
        in_arr[0] = main_in;
        for (idx, &a) in aux_in_defaults.iter().enumerate() {
            in_arr[1 + idx] = a;
        }
        out_arr[0] = main_out;
        for (idx, &a) in aux_out_defaults.iter().enumerate() {
            out_arr[1 + idx] = a;
        }
        let hr_full = unsafe {
            ((*(*processor).vtbl).setBusArrangements)(
                processor.cast(),
                in_arr.as_mut_ptr(),
                total_in as i32,
                out_arr.as_mut_ptr(),
                total_out as i32,
            )
        };
        if hr_full == K_RESULT_OK {
            return K_RESULT_OK;
        }

        // Retry with empty/disabled auxiliary bus arrangements for plugins that expect 0 on
        // deactivated sidechain or secondary buses.
        let mut in_empty = [SPEAKER_EMPTY; MAX_AUDIO_BUSES];
        let mut out_empty = [SPEAKER_EMPTY; MAX_AUDIO_BUSES];
        in_empty[0] = main_in;
        out_empty[0] = main_out;
        let hr_empty = unsafe {
            ((*(*processor).vtbl).setBusArrangements)(
                processor.cast(),
                in_empty.as_mut_ptr(),
                total_in as i32,
                out_empty.as_mut_ptr(),
                total_out as i32,
            )
        };
        if hr_empty == K_RESULT_OK {
            return K_RESULT_OK;
        }

        // Last resort for multi-bus plugins that also accept main-bus-only negotiation.
        let mut one_in = [main_in];
        let mut one_out = [main_out];
        let hr_single = unsafe {
            ((*(*processor).vtbl).setBusArrangements)(
                processor.cast(),
                one_in.as_mut_ptr(),
                1,
                one_out.as_mut_ptr(),
                1,
            )
        };
        if hr_single == K_RESULT_OK {
            return K_RESULT_OK;
        }
        return hr_full;
    }

    let mut one_in = [main_in];
    let mut one_out = [main_out];
    unsafe {
        ((*(*processor).vtbl).setBusArrangements)(
            processor.cast(),
            one_in.as_mut_ptr(),
            1,
            one_out.as_mut_ptr(),
            1,
        )
    }
}

/// Negotiate a supported 48 kHz main-bus arrangement (`2->2`, `1->2`, or `1->1`) before activation,
/// preserving any auxiliary/sidechain buses reported by `IComponent::getBusCount` so sidechain-
/// capable plugins (e.g., JUCE dynamic EQs / compressors) negotiate cleanly.
/// Fails closed if the plugin rejects all supported layouts so `process()` never passes mismatched
/// `AudioBusBuffers::num_channels`.
unsafe fn query_aux_bus_arrangements(
    processor: *mut IAudioProcessor,
    dir: i32,
    bus_count: usize,
) -> ([u64; MAX_AUDIO_BUSES], usize) {
    let mut aux = [SPEAKER_STEREO; MAX_AUDIO_BUSES];
    let aux_len = bus_count.saturating_sub(1);
    for (offset, slot) in aux.iter_mut().take(aux_len).enumerate() {
        let mut cur: u64 = 0;
        let hr = unsafe {
            ((*(*processor).vtbl).getBusArrangement)(
                processor.cast(),
                dir,
                (1 + offset) as i32,
                &mut cur,
            )
        };
        *slot = if hr == K_RESULT_OK && cur != 0 {
            cur
        } else {
            SPEAKER_STEREO
        };
    }
    (aux, aux_len)
}

unsafe fn negotiate_bus_layout(
    component: *mut IComponent,
    processor: *mut IAudioProcessor,
) -> Result<NegotiatedBusConfig, String> {
    let raw_in = unsafe { ((*(*component).vtbl).getBusCount)(component.cast(), K_AUDIO, K_INPUT) };
    let raw_out =
        unsafe { ((*(*component).vtbl).getBusCount)(component.cast(), K_AUDIO, K_OUTPUT) };
    let in_bus_count = if raw_in <= 0 {
        1
    } else {
        (raw_in as usize).min(MAX_AUDIO_BUSES)
    };
    let out_bus_count = if raw_out <= 0 {
        1
    } else {
        (raw_out as usize).min(MAX_AUDIO_BUSES)
    };

    let (aux_in, aux_in_len) =
        unsafe { query_aux_bus_arrangements(processor, K_INPUT, in_bus_count) };
    let (aux_out, aux_out_len) =
        unsafe { query_aux_bus_arrangements(processor, K_OUTPUT, out_bus_count) };

    let hr_stereo = unsafe {
        try_bus_arrangements(
            processor,
            SPEAKER_STEREO,
            SPEAKER_STEREO,
            &aux_in[..aux_in_len],
            &aux_out[..aux_out_len],
        )
    };
    if hr_stereo == K_RESULT_OK {
        return Ok(NegotiatedBusConfig {
            layout: NegotiatedBusLayout::Stereo,
            in_bus_count,
            out_bus_count,
        });
    }

    let hr_mono_stereo = unsafe {
        try_bus_arrangements(
            processor,
            SPEAKER_MONO,
            SPEAKER_STEREO,
            &aux_in[..aux_in_len],
            &aux_out[..aux_out_len],
        )
    };
    if hr_mono_stereo == K_RESULT_OK {
        return Ok(NegotiatedBusConfig {
            layout: NegotiatedBusLayout::MonoToStereo,
            in_bus_count,
            out_bus_count,
        });
    }

    let hr_mono_mono = unsafe {
        try_bus_arrangements(
            processor,
            SPEAKER_MONO,
            SPEAKER_MONO,
            &aux_in[..aux_in_len],
            &aux_out[..aux_out_len],
        )
    };
    if hr_mono_mono == K_RESULT_OK {
        return Ok(NegotiatedBusConfig {
            layout: NegotiatedBusLayout::Mono,
            in_bus_count,
            out_bus_count,
        });
    }

    Err(format!(
        "plugin rejected supported stereo/mono bus arrangements (buses={in_bus_count}in/{out_bus_count}out, 2->2=0x{:08X}, 1->2=0x{:08X}, 1->1=0x{:08X})",
        hr_stereo as u32, hr_mono_stereo as u32, hr_mono_mono as u32
    ))
}

/// Active loaded Steinberg VST3 audio effect instance running inside the sandboxed worker.
pub struct LoadedVst3Plugin {
    _dll: Option<LoadedDll>,
    host_app: Box<WispHostApplication>,
    component: *mut IComponent,
    processor: *mut IAudioProcessor,
    controller: Option<(*mut IEditController, bool)>,
    connection_points: Option<(*mut IConnectionPoint, *mut IConnectionPoint)>,
    bus_layout: NegotiatedBusLayout,
    in_bus_count: usize,
    out_bus_count: usize,
    max_block_frames: usize,
    latency_samples: u32,
    params: Vec<Vst3ParamDescriptor>,
    pending_changes: Box<PendingParamChanges>,
    process_ctx: Box<ProcessContext>,
    in_l: Vec<f32>,
    in_r: Vec<f32>,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
}

impl LoadedVst3Plugin {
    pub fn load(
        binary_path: &Path,
        class_id_hex: &str,
        max_block_frames: usize,
    ) -> Result<Self, String> {
        let resolved =
            resolve_vst3_binary_path(binary_path).unwrap_or_else(|| binary_path.to_path_buf());
        struct FactoryGuard(*mut IPluginFactory);
        impl Drop for FactoryGuard {
            fn drop(&mut self) {
                unsafe {
                    ((*(*self.0).vtbl).base.release)(self.0.cast());
                }
            }
        }

        let dll = LoadedDll::open(&resolved)?;
        let factory_guard = FactoryGuard(dll.get_plugin_factory()?);
        let factory = factory_guard.0;

        let target_cid = if class_id_hex.trim().is_empty() {
            find_first_audio_class_cid(factory)?
        } else {
            hex_to_tuid(class_id_hex)
                .ok_or_else(|| format!("invalid VST3 class ID '{class_id_hex}'"))?
        };

        let mut comp_raw: *mut c_void = ptr::null_mut();
        let hr = unsafe {
            ((*(*factory).vtbl).createInstance)(
                factory.cast(),
                &target_cid,
                &IID_ICOMPONENT,
                &mut comp_raw,
            )
        };
        if hr != K_RESULT_OK || comp_raw.is_null() {
            return Err(format!(
                "IPluginFactory::createInstance failed (hr=0x{:08X})",
                hr as u32
            ));
        }
        let component = comp_raw.cast::<IComponent>();
        let mut host_app = Box::new(WispHostApplication {
            vtbl: &HOST_APP_VTBL,
            ref_count: AtomicU32::new(1),
        });
        let host_ptr: *mut c_void = ptr::from_mut(host_app.as_mut()).cast();

        let hr_init = unsafe { ((*(*component).vtbl).base.initialize)(component.cast(), host_ptr) };
        if hr_init != K_RESULT_OK {
            unsafe {
                ((*(*component).vtbl).base.base.release)(component.cast());
            }
            return Err(format!(
                "IComponent::initialize failed (hr=0x{:08X})",
                hr_init as u32
            ));
        }

        let mut proc_raw: *mut c_void = ptr::null_mut();
        let hr_proc = unsafe {
            ((*(*component).vtbl).base.base.queryInterface)(
                component.cast(),
                &IID_IAUDIO_PROCESSOR,
                &mut proc_raw,
            )
        };
        if hr_proc != K_RESULT_OK || proc_raw.is_null() {
            unsafe {
                let _ = ((*(*component).vtbl).base.terminate)(component.cast());
                ((*(*component).vtbl).base.base.release)(component.cast());
            }
            return Err("plugin component does not expose IAudioProcessor".to_string());
        }
        let processor = proc_raw.cast::<IAudioProcessor>();

        // Query optional `IEditController` (single-component or split controller class), connect
        // split `IConnectionPoint` peers (required by JUCE and Steinberg VST3 split controllers
        // before parameter discovery), and sync initial component state into split controllers.
        let controller = open_edit_controller(factory, component, host_ptr);
        let connection_points = match controller {
            Some((ctrl, true)) => connect_split_controller(component, ctrl),
            _ => None,
        };
        if let Some((ctrl, true)) = controller {
            let mut stream = MemoryBStream::new();
            let hr_state = unsafe {
                let stream_ptr: *mut c_void = ptr::from_mut(&mut stream).cast();
                ((*(*component).vtbl).getState)(component.cast(), stream_ptr)
            };
            if hr_state == K_RESULT_OK && !stream.data.is_empty() {
                stream.pos = 0;
                unsafe {
                    let stream_ptr: *mut c_void = ptr::from_mut(&mut stream).cast();
                    let _ = ((*(*ctrl).vtbl).setComponentState)(ctrl.cast(), stream_ptr);
                }
            }
        }
        let params = controller
            .map(|(ctrl, _)| read_controller_params(ctrl))
            .unwrap_or_default();

        // Release factory now that instances are created.
        drop(factory_guard);

        let release_before_active = || unsafe {
            disconnect_split_controller(connection_points);
            if let Some((ctrl, separate)) = controller {
                if separate {
                    let _ = ((*(*ctrl).vtbl).base.terminate)(ctrl.cast());
                }
                ((*(*ctrl).vtbl).base.base.release)(ctrl.cast());
            }
            ((*(*processor).vtbl).base.release)(processor.cast());
            let _ = ((*(*component).vtbl).base.terminate)(component.cast());
            ((*(*component).vtbl).base.base.release)(component.cast());
        };

        let max_block_frames = max_block_frames.max(1);
        // Negotiate stereo or mono main-bus arrangement BEFORE activating buses or setupProcessing.
        let bus_cfg = match unsafe { negotiate_bus_layout(component, processor) } {
            Ok(cfg) => cfg,
            Err(err) => {
                release_before_active();
                return Err(err);
            }
        };
        unsafe {
            let _ = ((*(*component).vtbl).activateBus)(component.cast(), K_AUDIO, K_INPUT, 0, 1);
            for idx in 1..bus_cfg.in_bus_count {
                let _ = ((*(*component).vtbl).activateBus)(
                    component.cast(),
                    K_AUDIO,
                    K_INPUT,
                    idx as i32,
                    0,
                );
            }
            let _ = ((*(*component).vtbl).activateBus)(component.cast(), K_AUDIO, K_OUTPUT, 0, 1);
            for idx in 1..bus_cfg.out_bus_count {
                let _ = ((*(*component).vtbl).activateBus)(
                    component.cast(),
                    K_AUDIO,
                    K_OUTPUT,
                    idx as i32,
                    0,
                );
            }
        }

        let mut setup = ProcessSetup {
            process_mode: K_REALTIME,
            symbolic_sample_size: K_SAMPLE32,
            max_samples_per_block: max_block_frames as i32,
            sample_rate: f64::from(AUDIO_SAMPLE_RATE),
        };
        let hr_setup =
            unsafe { ((*(*processor).vtbl).setupProcessing)(processor.cast(), &mut setup) };
        if hr_setup != K_RESULT_OK {
            // Do not call `setProcessing(0)`/`setActive(0)` because neither was activated yet.
            release_before_active();
            return Err(format!(
                "IAudioProcessor::setupProcessing failed (hr=0x{:08X})",
                hr_setup as u32
            ));
        }

        unsafe {
            let _ = ((*(*component).vtbl).setActive)(component.cast(), 1);
            let _ = ((*(*processor).vtbl).setProcessing)(processor.cast(), 1);
        }
        let latency_samples = unsafe { ((*(*processor).vtbl).getLatencySamples)(processor.cast()) };

        Ok(Self {
            _dll: Some(dll),
            host_app,
            component,
            processor,
            controller,
            connection_points,
            bus_layout: bus_cfg.layout,
            in_bus_count: bus_cfg.in_bus_count,
            out_bus_count: bus_cfg.out_bus_count,
            max_block_frames,
            latency_samples,
            params,
            pending_changes: Box::new(PendingParamChanges {
                vtbl: &PARAM_CHANGES_VTBL,
                queues: Vec::new(),
            }),
            process_ctx: Box::new(ProcessContext::new(f64::from(AUDIO_SAMPLE_RATE))),
            in_l: vec![0.0_f32; max_block_frames],
            in_r: vec![0.0_f32; max_block_frames],
            out_l: vec![0.0_f32; max_block_frames],
            out_r: vec![0.0_f32; max_block_frames],
        })
    }

    #[must_use]
    pub const fn max_block_frames(&self) -> usize {
        self.max_block_frames
    }

    #[must_use]
    pub const fn latency_samples(&self) -> u32 {
        self.latency_samples
    }

    #[must_use]
    pub fn params(&self) -> &[Vst3ParamDescriptor] {
        &self.params
    }

    pub fn set_param(&mut self, param_id: u32, normalized: f64) {
        let clamped = if normalized.is_finite() {
            normalized.clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let Some((ctrl, _)) = self.controller {
            unsafe {
                let _ = ((*(*ctrl).vtbl).setParamNormalized)(ctrl.cast(), param_id, clamped);
            }
        }
        if let Some(desc) = self.params.iter_mut().find(|p| p.id == param_id) {
            desc.current_normalized = clamped;
        }
        if let Some(existing) = self
            .pending_changes
            .queues
            .iter_mut()
            .find(|q| q.param_id == param_id)
        {
            existing.value = clamped;
        } else {
            self.pending_changes.queues.push(SingleParamQueue {
                vtbl: &PARAM_QUEUE_VTBL,
                param_id,
                value: clamped,
            });
        }
    }

    /// Process one stereo 48 kHz block in-place with NaN/Inf sanitization and wet/dry blending.
    pub fn process_stereo_f32(
        &mut self,
        frames: &mut [[f32; 2]],
        wet_pct: u8,
    ) -> Result<(), String> {
        let n = frames.len();
        if n == 0 {
            return Ok(());
        }
        if n > self.max_block_frames {
            return Err(format!(
                "audio block frame count {n} exceeds negotiated max_block_frames {}",
                self.max_block_frames
            ));
        }
        let in_ch = self.bus_layout.input_channels();
        let out_ch = self.bus_layout.output_channels();
        if in_ch == 1 {
            for (i, &[l, r]) in frames.iter().enumerate() {
                self.in_l[i] = 0.5 * (l + r);
                self.out_l[i] = 0.0;
                self.out_r[i] = 0.0;
            }
        } else {
            for (i, &[l, r]) in frames.iter().enumerate() {
                self.in_l[i] = l;
                self.in_r[i] = r;
                self.out_l[i] = 0.0;
                self.out_r[i] = 0.0;
            }
        }

        let mut in_ptrs = if in_ch == 1 {
            [self.in_l.as_mut_ptr(), ptr::null_mut()]
        } else {
            [self.in_l.as_mut_ptr(), self.in_r.as_mut_ptr()]
        };
        let mut out_ptrs = if out_ch == 1 {
            [self.out_l.as_mut_ptr(), ptr::null_mut()]
        } else {
            [self.out_l.as_mut_ptr(), self.out_r.as_mut_ptr()]
        };
        let empty_bus = AudioBusBuffers {
            num_channels: 0,
            silence_flags: 0,
            channel_buffers32: ptr::null_mut(),
        };
        let mut in_buses = [empty_bus; MAX_AUDIO_BUSES];
        in_buses[0] = AudioBusBuffers {
            num_channels: in_ch,
            silence_flags: 0,
            channel_buffers32: in_ptrs.as_mut_ptr(),
        };
        let mut out_buses = [empty_bus; MAX_AUDIO_BUSES];
        out_buses[0] = AudioBusBuffers {
            num_channels: out_ch,
            silence_flags: 0,
            channel_buffers32: out_ptrs.as_mut_ptr(),
        };
        let param_ptr = if self.pending_changes.queues.is_empty() {
            ptr::null_mut()
        } else {
            ptr::from_mut(self.pending_changes.as_mut()).cast::<c_void>()
        };
        let mut data = ProcessData {
            process_mode: K_REALTIME,
            symbolic_sample_size: K_SAMPLE32,
            num_samples: n as i32,
            num_inputs: self.in_bus_count.clamp(1, MAX_AUDIO_BUSES) as i32,
            num_outputs: self.out_bus_count.clamp(1, MAX_AUDIO_BUSES) as i32,
            inputs: in_buses.as_mut_ptr(),
            outputs: out_buses.as_mut_ptr(),
            input_parameter_changes: param_ptr,
            output_parameter_changes: ptr::null_mut(),
            input_events: ptr::null_mut(),
            output_events: ptr::null_mut(),
            process_context: ptr::from_mut(self.process_ctx.as_mut()),
        };

        let hr = unsafe { ((*(*self.processor).vtbl).process)(self.processor.cast(), &mut data) };
        self.process_ctx.project_time_samples = self
            .process_ctx
            .project_time_samples
            .saturating_add(n as i64);
        self.process_ctx.continous_time_samples = self
            .process_ctx
            .continous_time_samples
            .saturating_add(n as i64);
        self.pending_changes.queues.clear();
        if hr != K_RESULT_OK {
            return Err(format!(
                "IAudioProcessor::process failed (hr=0x{:08X})",
                hr as u32
            ));
        }

        let wet = f32::from(wet_pct.min(100)) / 100.0;
        let dry = 1.0 - wet;
        for (i, slot) in frames.iter_mut().enumerate() {
            let wl = if self.out_l[i].is_finite() {
                self.out_l[i].clamp(-2.0, 2.0)
            } else {
                0.0
            };
            let raw_r = if out_ch == 1 {
                self.out_l[i]
            } else {
                self.out_r[i]
            };
            let wr = if raw_r.is_finite() {
                raw_r.clamp(-2.0, 2.0)
            } else {
                0.0
            };
            slot[0] = (slot[0] * dry + wl * wet).clamp(-1.0, 1.0);
            slot[1] = (slot[1] * dry + wr * wet).clamp(-1.0, 1.0);
        }
        Ok(())
    }
}

impl Drop for LoadedVst3Plugin {
    fn drop(&mut self) {
        unsafe {
            let _ = ((*(*self.processor).vtbl).setProcessing)(self.processor.cast(), 0);
            let _ = ((*(*self.component).vtbl).setActive)(self.component.cast(), 0);
            disconnect_split_controller(self.connection_points);
            if let Some((ctrl, separate)) = self.controller {
                if separate {
                    let _ = ((*(*ctrl).vtbl).base.terminate)(ctrl.cast());
                }
                ((*(*ctrl).vtbl).base.base.release)(ctrl.cast());
            }
            ((*(*self.processor).vtbl).base.release)(self.processor.cast());
            let _ = ((*(*self.component).vtbl).base.terminate)(self.component.cast());
            ((*(*self.component).vtbl).base.base.release)(self.component.cast());
        }
    }
}

fn find_first_audio_class_cid(factory: *mut IPluginFactory) -> Result<TUID, String> {
    let count = unsafe { ((*(*factory).vtbl).countClasses)(factory.cast()) }.max(0);
    for i in 0..count {
        let mut info: PClassInfo = unsafe { std::mem::zeroed() };
        if unsafe { ((*(*factory).vtbl).getClassInfo)(factory.cast(), i, &mut info) } == K_RESULT_OK
            && c_buf_to_string(&info.category) == "Audio Module Class"
        {
            return Ok(info.cid);
        }
    }
    Err("VST3 module contains no Audio Module Class".to_string())
}

fn open_edit_controller(
    factory: *mut IPluginFactory,
    component: *mut IComponent,
    host_ptr: *mut c_void,
) -> Option<(*mut IEditController, bool)> {
    // 1. Single-component plugin: IComponent also implements IEditController.
    let mut ctrl_raw: *mut c_void = ptr::null_mut();
    let hr_single = unsafe {
        ((*(*component).vtbl).base.base.queryInterface)(
            component.cast(),
            &IID_IEDIT_CONTROLLER,
            &mut ctrl_raw,
        )
    };
    if hr_single == K_RESULT_OK && !ctrl_raw.is_null() {
        return Some((ctrl_raw.cast::<IEditController>(), false));
    }

    // 2. Separate controller class via `IComponent::getControllerClassId`.
    let mut ctrl_cid: TUID = [0; 16];
    let hr_cid =
        unsafe { ((*(*component).vtbl).getControllerClassId)(component.cast(), &mut ctrl_cid) };
    if hr_cid != K_RESULT_OK || ctrl_cid == [0; 16] {
        return None;
    }
    let mut sep_raw: *mut c_void = ptr::null_mut();
    let hr_create = unsafe {
        ((*(*factory).vtbl).createInstance)(
            factory.cast(),
            &ctrl_cid,
            &IID_IEDIT_CONTROLLER,
            &mut sep_raw,
        )
    };
    if hr_create != K_RESULT_OK || sep_raw.is_null() {
        // Fallback per Steinberg VST3 spec: create as FUnknown then QueryInterface(IEditController).
        let mut unk_raw: *mut c_void = ptr::null_mut();
        let hr_unk = unsafe {
            ((*(*factory).vtbl).createInstance)(
                factory.cast(),
                &ctrl_cid,
                &IID_FUNKNOWN,
                &mut unk_raw,
            )
        };
        if hr_unk != K_RESULT_OK || unk_raw.is_null() {
            return None;
        }
        let unk = unk_raw.cast::<FUnknown>();
        let hr_qi = unsafe {
            ((*(*unk).vtbl).queryInterface)(unk.cast(), &IID_IEDIT_CONTROLLER, &mut sep_raw)
        };
        unsafe {
            ((*(*unk).vtbl).release)(unk.cast());
        }
        if hr_qi != K_RESULT_OK || sep_raw.is_null() {
            return None;
        }
    }
    let ctrl = sep_raw.cast::<IEditController>();
    let hr_init = unsafe { ((*(*ctrl).vtbl).base.initialize)(ctrl.cast(), host_ptr) };
    if hr_init != K_RESULT_OK {
        unsafe {
            ((*(*ctrl).vtbl).base.base.release)(ctrl.cast());
        }
        return None;
    }
    Some((ctrl, true))
}

fn connect_split_controller(
    component: *mut IComponent,
    controller: *mut IEditController,
) -> Option<(*mut IConnectionPoint, *mut IConnectionPoint)> {
    let mut comp_cp_raw: *mut c_void = ptr::null_mut();
    let hr_comp = unsafe {
        ((*(*component).vtbl).base.base.queryInterface)(
            component.cast(),
            &IID_ICONNECTION_POINT,
            &mut comp_cp_raw,
        )
    };
    if hr_comp != K_RESULT_OK || comp_cp_raw.is_null() {
        return None;
    }
    let comp_cp = comp_cp_raw.cast::<IConnectionPoint>();

    let mut ctrl_cp_raw: *mut c_void = ptr::null_mut();
    let hr_ctrl = unsafe {
        ((*(*controller).vtbl).base.base.queryInterface)(
            controller.cast(),
            &IID_ICONNECTION_POINT,
            &mut ctrl_cp_raw,
        )
    };
    if hr_ctrl != K_RESULT_OK || ctrl_cp_raw.is_null() {
        unsafe {
            ((*(*comp_cp).vtbl).base.release)(comp_cp.cast());
        }
        return None;
    }
    let ctrl_cp = ctrl_cp_raw.cast::<IConnectionPoint>();

    unsafe {
        let _ = ((*(*comp_cp).vtbl).connect)(comp_cp.cast(), ctrl_cp.cast());
        let _ = ((*(*ctrl_cp).vtbl).connect)(ctrl_cp.cast(), comp_cp.cast());
    }
    Some((comp_cp, ctrl_cp))
}

unsafe fn disconnect_split_controller(cps: Option<(*mut IConnectionPoint, *mut IConnectionPoint)>) {
    if let Some((comp_cp, ctrl_cp)) = cps {
        unsafe {
            let _ = ((*(*ctrl_cp).vtbl).disconnect)(ctrl_cp.cast(), comp_cp.cast());
            let _ = ((*(*comp_cp).vtbl).disconnect)(comp_cp.cast(), ctrl_cp.cast());
            ((*(*ctrl_cp).vtbl).base.release)(ctrl_cp.cast());
            ((*(*comp_cp).vtbl).base.release)(comp_cp.cast());
        }
    }
}

fn read_controller_params(ctrl: *mut IEditController) -> Vec<Vst3ParamDescriptor> {
    let total = unsafe { ((*(*ctrl).vtbl).getParameterCount)(ctrl.cast()) }.clamp(0, 512);
    let cap = (total as usize).min(replay_core::MAX_VST3_PARAMS_PER_SLOT);
    let mut out = Vec::with_capacity(cap);
    for i in 0..total {
        if out.len() >= replay_core::MAX_VST3_PARAMS_PER_SLOT {
            break;
        }
        let mut info: ParameterInfo = unsafe { std::mem::zeroed() };
        if unsafe { ((*(*ctrl).vtbl).getParameterInfo)(ctrl.cast(), i, &mut info) } != K_RESULT_OK {
            continue;
        }
        // Only surface visible, automatable, writable parameters for inline UI sliders.
        if (info.flags & K_IS_READ_ONLY) != 0
            || (info.flags & K_IS_HIDDEN) != 0
            || (info.flags & K_CAN_AUTOMATE) == 0
        {
            continue;
        }
        let cur = unsafe { ((*(*ctrl).vtbl).getParamNormalized)(ctrl.cast(), info.id) };
        let title = utf16_buf_to_string(&info.title);
        if title.is_empty() {
            continue;
        }
        out.push(Vst3ParamDescriptor {
            id: info.id,
            title,
            units: utf16_buf_to_string(&info.units),
            default_normalized: if info.default_normalized_value.is_finite() {
                info.default_normalized_value.clamp(0.0, 1.0)
            } else {
                0.0
            },
            current_normalized: if cur.is_finite() {
                cur.clamp(0.0, 1.0)
            } else {
                0.0
            },
            step_count: info.step_count,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vst3_com_uid_matches_windows_iunknown_and_roundtrips_hex() {
        // IUnknown GUID: {00000000-0000-0000-C000-000000000046}
        assert_eq!(
            IID_FUNKNOWN,
            [
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x46
            ]
        );
        // Verify Windows COM_COMPATIBLE=1 byte layout (little-endian Data1/Data2/Data3,
        // big-endian Data4) against literal byte arrays for non-zero IIDs.
        // IComponent: {E831FF31-F2D5-4301-928E-BBEE25697802}
        assert_eq!(
            IID_ICOMPONENT,
            [
                0x31, 0xFF, 0x31, 0xE8, 0xD5, 0xF2, 0x01, 0x43, 0x92, 0x8E, 0xBB, 0xEE, 0x25, 0x69,
                0x78, 0x02,
            ]
        );
        // IAudioProcessor: {42043F99-B7DA-453C-A569-E79D9AAEC33D}
        assert_eq!(
            IID_IAUDIO_PROCESSOR,
            [
                0x99, 0x3F, 0x04, 0x42, 0xDA, 0xB7, 0x3C, 0x45, 0xA5, 0x69, 0xE7, 0x9D, 0x9A, 0xAE,
                0xC3, 0x3D,
            ]
        );
        // IEditController: {DCD7BBE3-7742-448D-A874-AACC979C759E}
        assert_eq!(
            IID_IEDIT_CONTROLLER,
            [
                0xE3, 0xBB, 0xD7, 0xDC, 0x42, 0x77, 0x8D, 0x44, 0xA8, 0x74, 0xAA, 0xCC, 0x97, 0x9C,
                0x75, 0x9E,
            ]
        );
        let hex = tuid_to_hex(&IID_IAUDIO_PROCESSOR);
        assert_eq!(hex, "993F0442DAB73C45A569E79D9AAEC33D");
        assert_eq!(hex_to_tuid(&hex), Some(IID_IAUDIO_PROCESSOR));
        // Non-ASCII 32-byte UTF-8 input must return None instead of panicking on slice indexing.
        assert_eq!(hex_to_tuid(&"é".repeat(16)), None);
    }

    #[test]
    fn resolve_vst3_bundle_handles_directory_bundle_and_legacy_dll() {
        let tmp = std::env::temp_dir().join(format!("wisp_vst3_disc_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let bundle = tmp.join("ReaComp.vst3");
        let bin = bundle
            .join("Contents")
            .join("x86_64-win")
            .join("ReaComp.vst3");
        std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
        std::fs::write(&bin, b"dummy").unwrap();

        let legacy = tmp.join("LegacyFx.vst3");
        std::fs::write(&legacy, b"dummy").unwrap();

        assert_eq!(resolve_vst3_binary_path(&bundle), Some(bin.clone()));
        assert_eq!(resolve_vst3_binary_path(&legacy), Some(legacy.clone()));

        let discovered = discover_vst3_bundles(std::slice::from_ref(&tmp));
        assert!(discovered.iter().any(|(_, p)| p == &bin));
        assert!(discovered.iter().any(|(_, p)| p == &legacy));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cstr_and_utf16_helpers_trim_cleanly() {
        let mut raw = [0_i8; 32];
        for (i, b) in b"Audio Module Class".iter().enumerate() {
            raw[i] = *b as i8;
        }
        assert_eq!(c_buf_to_string(&raw), "Audio Module Class");
        assert_eq!(utf16_buf_to_string(&[b'o' as u16, b'k' as u16, 0]), "ok");
    }

    #[test]
    fn memory_bstream_and_process_context_roundtrip() {
        let mut s = MemoryBStream::new();
        let ptr_s: *mut c_void = ptr::from_mut(&mut s).cast();
        let payload = b"WISP_VST3_STATE";
        let mut written = 0_i32;
        assert_eq!(
            unsafe {
                bstream_write(
                    ptr_s,
                    payload.as_ptr() as *mut c_void,
                    payload.len() as i32,
                    &mut written,
                )
            },
            K_RESULT_OK
        );
        assert_eq!(written as usize, payload.len());
        let mut pos = -1_i64;
        assert_eq!(
            unsafe { bstream_seek(ptr_s, 0, K_IB_SEEK_SET, &mut pos) },
            K_RESULT_OK
        );
        assert_eq!(pos, 0);
        let mut out = vec![0_u8; payload.len()];
        let mut read = 0_i32;
        assert_eq!(
            unsafe { bstream_read(ptr_s, out.as_mut_ptr().cast(), out.len() as i32, &mut read,) },
            K_RESULT_OK
        );
        assert_eq!(read as usize, payload.len());
        assert_eq!(out, payload);

        let ctx = ProcessContext::new(48_000.0);
        assert_eq!(ctx.sample_rate, 48_000.0);
        assert_ne!(ctx.state & K_CTX_PLAYING, 0);
    }

    const K_RESULT_FALSE: TResult = 1;

    #[repr(C)]
    struct MockComComponent {
        vtbl: *const IComponentVtbl,
    }

    #[repr(C)]
    struct MockComProcessor {
        vtbl: *const IAudioProcessorVtbl,
        accept_mono_stereo: bool,
        saw_in_channels: i32,
        saw_out_channels: i32,
        saw_second_in_ptr_null: bool,
    }

    unsafe extern "system" fn mock_qi(
        _: *mut c_void,
        _: *const TUID,
        out: *mut *mut c_void,
    ) -> TResult {
        unsafe { *out = ptr::null_mut() };
        K_NO_INTERFACE
    }
    unsafe extern "system" fn mock_ref(_: *mut c_void) -> u32 {
        1
    }
    unsafe extern "system" fn mock_ok_init(_: *mut c_void, _: *mut c_void) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_ok_term(_: *mut c_void) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_get_ctrl_cid(_: *mut c_void, _: *mut TUID) -> TResult {
        K_RESULT_FALSE
    }
    unsafe extern "system" fn mock_set_io(_: *mut c_void, _: i32) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_get_bus_count(_: *mut c_void, _: i32, _: i32) -> i32 {
        1
    }
    unsafe extern "system" fn mock_get_bus_info(
        _: *mut c_void,
        _: i32,
        _: i32,
        _: i32,
        _: *mut c_void,
    ) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_get_routing(
        _: *mut c_void,
        _: *mut c_void,
        _: *mut c_void,
    ) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_activate_bus(
        _: *mut c_void,
        _: i32,
        _: i32,
        _: i32,
        _: u8,
    ) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_set_active(_: *mut c_void, _: u8) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_state(_: *mut c_void, _: *mut c_void) -> TResult {
        K_RESULT_OK
    }

    static MOCK_COMPONENT_VTBL: IComponentVtbl = IComponentVtbl {
        base: IPluginBaseVtbl {
            base: FUnknownVtbl {
                queryInterface: mock_qi,
                addRef: mock_ref,
                release: mock_ref,
            },
            initialize: mock_ok_init,
            terminate: mock_ok_term,
        },
        getControllerClassId: mock_get_ctrl_cid,
        setIoMode: mock_set_io,
        getBusCount: mock_get_bus_count,
        getBusInfo: mock_get_bus_info,
        getRoutingInfo: mock_get_routing,
        activateBus: mock_activate_bus,
        setActive: mock_set_active,
        setState: mock_state,
        getState: mock_state,
    };

    unsafe extern "system" fn mock_set_bus_arrangements(
        this: *mut c_void,
        inputs: *mut u64,
        num_ins: i32,
        outputs: *mut u64,
        num_outs: i32,
    ) -> TResult {
        let me = unsafe { &*(this.cast::<MockComProcessor>()) };
        if !me.accept_mono_stereo || num_ins != 1 || num_outs != 1 {
            return K_RESULT_FALSE;
        }
        let in_arr = unsafe { *inputs };
        let out_arr = unsafe { *outputs };
        if in_arr == SPEAKER_MONO && out_arr == SPEAKER_STEREO {
            K_RESULT_OK
        } else {
            K_RESULT_FALSE
        }
    }

    unsafe extern "system" fn mock_get_bus_arr(
        _: *mut c_void,
        _: i32,
        _: i32,
        _: *mut u64,
    ) -> TResult {
        K_RESULT_FALSE
    }
    unsafe extern "system" fn mock_can_sample_size(_: *mut c_void, _: i32) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_latency(_: *mut c_void) -> u32 {
        0
    }
    unsafe extern "system" fn mock_setup(_: *mut c_void, _: *mut ProcessSetup) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_set_processing(_: *mut c_void, _: u8) -> TResult {
        K_RESULT_OK
    }
    unsafe extern "system" fn mock_process(this: *mut c_void, data: *mut ProcessData) -> TResult {
        let me = unsafe { &mut *(this.cast::<MockComProcessor>()) };
        let pd = unsafe { &mut *data };
        let in_bus = unsafe { &*pd.inputs };
        let out_bus = unsafe { &*pd.outputs };
        me.saw_in_channels = in_bus.num_channels;
        me.saw_out_channels = out_bus.num_channels;
        if in_bus.num_channels != 1 || out_bus.num_channels != 2 {
            return K_RESULT_FALSE;
        }
        // Verify host nulled channel 1 pointer for mono input rather than exposing a stereo buffer.
        let ch0 = unsafe { *in_bus.channel_buffers32 };
        let ch1 = unsafe { *in_bus.channel_buffers32.add(1) };
        me.saw_second_in_ptr_null = ch1.is_null();
        let out0 = unsafe { *out_bus.channel_buffers32 };
        let out1 = unsafe { *out_bus.channel_buffers32.add(1) };
        for i in 0..(pd.num_samples as usize) {
            let m = unsafe { *ch0.add(i) };
            unsafe {
                *out0.add(i) = m * 0.5;
                *out1.add(i) = m * 0.25;
            }
        }
        K_RESULT_OK
    }

    static MOCK_PROCESSOR_VTBL: IAudioProcessorVtbl = IAudioProcessorVtbl {
        base: FUnknownVtbl {
            queryInterface: mock_qi,
            addRef: mock_ref,
            release: mock_ref,
        },
        setBusArrangements: mock_set_bus_arrangements,
        getBusArrangement: mock_get_bus_arr,
        canProcessSampleSize: mock_can_sample_size,
        getLatencySamples: mock_latency,
        setupProcessing: mock_setup,
        setProcessing: mock_set_processing,
        process: mock_process,
        getTailSamples: mock_latency,
    };

    fn make_test_loaded_plugin(
        component: *mut IComponent,
        processor: *mut IAudioProcessor,
        bus_cfg: NegotiatedBusConfig,
    ) -> LoadedVst3Plugin {
        LoadedVst3Plugin {
            _dll: None,
            host_app: Box::new(WispHostApplication {
                vtbl: &HOST_APP_VTBL,
                ref_count: AtomicU32::new(1),
            }),
            component,
            processor,
            controller: None,
            connection_points: None,
            bus_layout: bus_cfg.layout,
            in_bus_count: bus_cfg.in_bus_count,
            out_bus_count: bus_cfg.out_bus_count,
            max_block_frames: 480,
            latency_samples: 0,
            params: Vec::new(),
            pending_changes: Box::new(PendingParamChanges {
                vtbl: &PARAM_CHANGES_VTBL,
                queues: Vec::new(),
            }),
            process_ctx: Box::new(ProcessContext::new(48_000.0)),
            in_l: vec![0.0_f32; 480],
            in_r: vec![0.0_f32; 480],
            out_l: vec![0.0_f32; 480],
            out_r: vec![0.0_f32; 480],
        }
    }

    #[test]
    fn mono_in_stereo_out_negotiates_and_processes_with_exact_channel_counts() {
        let mut comp = Box::new(MockComComponent {
            vtbl: &MOCK_COMPONENT_VTBL,
        });
        let mut proc_obj = Box::new(MockComProcessor {
            vtbl: &MOCK_PROCESSOR_VTBL,
            accept_mono_stereo: true,
            saw_in_channels: -1,
            saw_out_channels: -1,
            saw_second_in_ptr_null: false,
        });
        let comp_ptr = ptr::from_mut(comp.as_mut()).cast::<IComponent>();
        let proc_ptr = ptr::from_mut(proc_obj.as_mut()).cast::<IAudioProcessor>();

        let bus_cfg =
            unsafe { negotiate_bus_layout(comp_ptr, proc_ptr) }.expect("mono->stereo accepted");
        assert_eq!(bus_cfg.layout, NegotiatedBusLayout::MonoToStereo);
        assert_eq!(bus_cfg.in_bus_count, 1);
        assert_eq!(bus_cfg.out_bus_count, 1);

        let mut plugin = make_test_loaded_plugin(comp_ptr, proc_ptr, bus_cfg);

        let mut frames = vec![[0.8_f32, 0.4_f32]; 16]; // mono sum = 0.6 -> L=0.3, R=0.15
        plugin.process_stereo_f32(&mut frames, 100).unwrap();
        assert!((frames[0][0] - 0.3).abs() < 1e-5);
        assert!((frames[0][1] - 0.15).abs() < 1e-5);

        // Oversized block beyond negotiated max_block_frames is rejected before process().
        let mut too_big = vec![[0.0_f32, 0.0_f32]; 481];
        assert!(plugin.process_stereo_f32(&mut too_big, 100).is_err());

        drop(plugin);
        assert_eq!(proc_obj.saw_in_channels, 1);
        assert_eq!(proc_obj.saw_out_channels, 2);
        assert!(proc_obj.saw_second_in_ptr_null);
    }

    #[test]
    fn unsupported_bus_arrangement_is_rejected_before_activation() {
        let mut comp = Box::new(MockComComponent {
            vtbl: &MOCK_COMPONENT_VTBL,
        });
        let mut proc_obj = Box::new(MockComProcessor {
            vtbl: &MOCK_PROCESSOR_VTBL,
            accept_mono_stereo: false,
            saw_in_channels: -1,
            saw_out_channels: -1,
            saw_second_in_ptr_null: false,
        });
        let comp_ptr = ptr::from_mut(comp.as_mut()).cast::<IComponent>();
        let proc_ptr = ptr::from_mut(proc_obj.as_mut()).cast::<IAudioProcessor>();
        let err = unsafe { negotiate_bus_layout(comp_ptr, proc_ptr) }.unwrap_err();
        assert!(err.contains("rejected supported stereo/mono bus arrangements"));
    }

    #[repr(C)]
    struct MockSidechainComponent {
        vtbl: *const IComponentVtbl,
        in_buses: i32,
        out_buses: i32,
    }

    #[repr(C)]
    struct MockSidechainProcessor {
        vtbl: *const IAudioProcessorVtbl,
        saw_num_inputs: i32,
        saw_aux_channels: i32,
        saw_aux_ptrs_null: bool,
    }

    unsafe extern "system" fn sc_get_bus_count(
        this: *mut c_void,
        media_type: i32,
        dir: i32,
    ) -> i32 {
        if media_type != K_AUDIO {
            return 0;
        }
        let me = unsafe { &*(this.cast::<MockSidechainComponent>()) };
        if dir == K_INPUT {
            me.in_buses
        } else {
            me.out_buses
        }
    }

    unsafe extern "system" fn sc_set_bus_arrangements(
        _: *mut c_void,
        inputs: *mut u64,
        num_ins: i32,
        outputs: *mut u64,
        num_outs: i32,
    ) -> TResult {
        // Mimic JUCE sidechain EQs (e.g., ZL Equalizer 2): reject 1-bus calls, accept 2-in/1-out stereo.
        if num_ins != 2 || num_outs != 1 {
            return K_RESULT_FALSE;
        }
        let main_in = unsafe { *inputs };
        let aux_in = unsafe { *inputs.add(1) };
        let main_out = unsafe { *outputs };
        if main_in == SPEAKER_STEREO && aux_in == SPEAKER_STEREO && main_out == SPEAKER_STEREO {
            K_RESULT_OK
        } else {
            K_RESULT_FALSE
        }
    }

    unsafe extern "system" fn sc_process(this: *mut c_void, data: *mut ProcessData) -> TResult {
        let me = unsafe { &mut *(this.cast::<MockSidechainProcessor>()) };
        let pd = unsafe { &mut *data };
        me.saw_num_inputs = pd.num_inputs;
        if pd.num_inputs != 2 || pd.num_outputs != 1 {
            return K_RESULT_FALSE;
        }
        let main_in = unsafe { &*pd.inputs };
        let aux_in = unsafe { &*pd.inputs.add(1) };
        let main_out = unsafe { &*pd.outputs };
        me.saw_aux_channels = aux_in.num_channels;
        me.saw_aux_ptrs_null = aux_in.channel_buffers32.is_null();
        let in0 = unsafe { *main_in.channel_buffers32 };
        let in1 = unsafe { *main_in.channel_buffers32.add(1) };
        let out0 = unsafe { *main_out.channel_buffers32 };
        let out1 = unsafe { *main_out.channel_buffers32.add(1) };
        for i in 0..(pd.num_samples as usize) {
            unsafe {
                *out0.add(i) = *in0.add(i) * 0.5;
                *out1.add(i) = *in1.add(i) * 0.5;
            }
        }
        K_RESULT_OK
    }

    static SC_COMPONENT_VTBL: IComponentVtbl = IComponentVtbl {
        base: IPluginBaseVtbl {
            base: FUnknownVtbl {
                queryInterface: mock_qi,
                addRef: mock_ref,
                release: mock_ref,
            },
            initialize: mock_ok_init,
            terminate: mock_ok_term,
        },
        getControllerClassId: mock_get_ctrl_cid,
        setIoMode: mock_set_io,
        getBusCount: sc_get_bus_count,
        getBusInfo: mock_get_bus_info,
        getRoutingInfo: mock_get_routing,
        activateBus: mock_activate_bus,
        setActive: mock_set_active,
        setState: mock_state,
        getState: mock_state,
    };

    static SC_PROCESSOR_VTBL: IAudioProcessorVtbl = IAudioProcessorVtbl {
        base: FUnknownVtbl {
            queryInterface: mock_qi,
            addRef: mock_ref,
            release: mock_ref,
        },
        setBusArrangements: sc_set_bus_arrangements,
        getBusArrangement: mock_get_bus_arr,
        canProcessSampleSize: mock_can_sample_size,
        getLatencySamples: mock_latency,
        setupProcessing: mock_setup,
        setProcessing: mock_set_processing,
        process: sc_process,
        getTailSamples: mock_latency,
    };

    #[test]
    fn sidechain_two_input_bus_plugin_negotiates_and_processes_with_inactive_aux_bus() {
        let mut comp = Box::new(MockSidechainComponent {
            vtbl: &SC_COMPONENT_VTBL,
            in_buses: 2,
            out_buses: 1,
        });
        let mut proc_obj = Box::new(MockSidechainProcessor {
            vtbl: &SC_PROCESSOR_VTBL,
            saw_num_inputs: -1,
            saw_aux_channels: -1,
            saw_aux_ptrs_null: false,
        });
        let comp_ptr = ptr::from_mut(comp.as_mut()).cast::<IComponent>();
        let proc_ptr = ptr::from_mut(proc_obj.as_mut()).cast::<IAudioProcessor>();

        let bus_cfg = unsafe { negotiate_bus_layout(comp_ptr, proc_ptr) }
            .expect("2-in/1-out sidechain stereo plugin must negotiate cleanly");
        assert_eq!(bus_cfg.layout, NegotiatedBusLayout::Stereo);
        assert_eq!(bus_cfg.in_bus_count, 2);
        assert_eq!(bus_cfg.out_bus_count, 1);

        let mut plugin = make_test_loaded_plugin(comp_ptr, proc_ptr, bus_cfg);

        let mut frames = vec![[0.6_f32, -0.4_f32]; 16];
        plugin.process_stereo_f32(&mut frames, 100).unwrap();
        assert!((frames[0][0] - 0.3).abs() < 1e-5);
        assert!((frames[0][1] + 0.2).abs() < 1e-5);
        drop(plugin);
        assert_eq!(proc_obj.saw_num_inputs, 2);
        assert_eq!(proc_obj.saw_aux_channels, 0);
        assert!(proc_obj.saw_aux_ptrs_null);
    }
}
