//! Privacy-safe tester diagnostics bundler, startup hardware/OS environment banner,
//! and pure-Rust PKZIP Store archive writer.
//!
//! Exports a single `.zip` file (`%APPDATA%\Wisp\diagnostics\wisp-diag-*.zip`) containing
//! `system_report.txt`, versioned `runtime-telemetry.json`, secret-scrubbed
//! `config-sanitized.toml`, `wisp.log`, `wisp.prev.log`, and `crash.log` so beta testers and
//! test-lab operators can share bounded, privacy-filtered operational diagnostics.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use replay_capture::{AdapterInfo, MonitorDiagInfo, list_dxgi_adapters, list_monitors_diag_info};
use replay_core::{
    AppConfig, AudioTrackMode, AvailableCodecs, EngineState, EngineStatus, MAX_VST3_SLOTS,
    RemoteControlStatus, RuntimeBackendCapabilities, RuntimePerformanceCounters, VideoCodec,
    Vst3SlotState, resolve_diag_scenario_id,
};
use replay_encode::{
    list_hardware_video_mfts, probe_hardware_video_codecs, probe_hardware_video_codecs_for_adapter,
};
use serde::{Deserialize, Serialize};
use tracing::info;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, SYSTEMTIME};
use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::SystemInformation::{
    GetLocalTime, GetLogicalProcessorInformationEx, GlobalMemoryStatusEx, MEMORYSTATUSEX,
    RelationProcessorCore, SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX,
};
use windows_core::{PCSTR, PCWSTR};

use crate::config_io::default_config_path;
use crate::logging::{
    default_crash_log_path, default_log_file_path, default_logs_dir, log_health_counters,
    scrub_sensitive_text, set_crash_env_header,
};
use crate::win32_util::to_wide_z;

/// Hard ceiling (in bytes) on `RegGetValueW` `REG_SZ` string allocations during startup/diagnostics
/// queries so malformed or hostile registry values cannot trigger large allocation spikes.
pub const MAX_REGISTRY_STRING_BYTES: u32 = 4096;
/// Opt-in environment variable allowing private lab/certification runs to include sanitized raw
/// audio/display friendly names in `system_report.txt` (default: masked `<class>#<8-hex>` aliases).
const DIAG_INCLUDE_DEVICE_NAMES_ENV: &str = "WISP_DIAG_INCLUDE_DEVICE_NAMES";

const MAX_LOG_EMBED_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONFIG_EMBED_BYTES: usize = 256 * 1024;
/// Hard byte ceiling for `system_report.txt` inside diagnostics archives (128 KiB).
pub const MAX_SYSTEM_REPORT_BYTES: usize = 128 * 1024;
/// Hard byte ceiling for the entire exported `wisp-diag-*.zip` archive (8 MiB).
pub const MAX_DIAG_ZIP_BYTES: usize = 8 * 1024 * 1024;

/// Version of the structured `runtime-telemetry.json` artifact embedded in diagnostics ZIPs.
pub const RUNTIME_TELEMETRY_SCHEMA_VERSION: u32 = 3;
/// Marker recording the redaction/scrubber ruleset applied to `runtime-telemetry.json`.
pub const RUNTIME_TELEMETRY_REDACTION_MARKER: &str = "wisp-scrub-v1";
/// Hard byte ceiling for `runtime-telemetry.json` inside diagnostics archives (64 KiB).
pub const MAX_RUNTIME_TELEMETRY_BYTES: usize = 64 * 1024;

const MAX_TELEMETRY_ERROR_CHARS: usize = 512;
const MAX_TELEMETRY_NAME_CHARS: usize = 128;
const MAX_TELEMETRY_GPUS: usize = 8;
const MAX_TELEMETRY_VST3_PARAMS: usize = 32;
const MAX_DIAG_DISPLAYS: usize = 16;
const MAX_DIAG_AUDIO_ENDPOINTS: usize = 32;
const MAX_DIAG_MFTS_PER_CODEC: usize = 16;

static DIAG_EXPORT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Default directory where exported tester diagnostics `.zip` archives are saved.
#[must_use]
pub fn default_diagnostics_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Wisp")
        .join("diagnostics")
}

/// Snapshot of real Windows version/build details (`RtlGetVersion` + `CurrentVersion` registry).
#[derive(Clone, Debug)]
pub struct WindowsOsInfo {
    pub product_name: String,
    pub display_version: String,
    pub major: u32,
    pub minor: u32,
    pub build: u32,
    pub ubr: Option<u32>,
    pub arch: &'static str,
}

impl WindowsOsInfo {
    #[must_use]
    pub fn format_line(&self) -> String {
        let build_str = match self.ubr {
            Some(u) => format!("{}.{}.{}.{}", self.major, self.minor, self.build, u),
            None => format!("{}.{}.{}", self.major, self.minor, self.build),
        };
        if self.display_version.is_empty() {
            format!("{} (build {build_str}, {})", self.product_name, self.arch)
        } else {
            format!(
                "{} {} (build {build_str}, {})",
                self.product_name, self.display_version, self.arch
            )
        }
    }
}

/// Snapshot of CPU model, core topology, physical RAM, and pagefile/commit status.
#[derive(Clone, Debug)]
pub struct CpuMemoryInfo {
    pub cpu_brand: String,
    pub physical_cores: usize,
    pub logical_cores: usize,
    pub total_ram_gib: f64,
    pub avail_ram_gib: f64,
    pub total_commit_gib: f64,
    pub avail_commit_gib: f64,
    pub memory_load_pct: u32,
}

#[repr(C)]
#[allow(non_snake_case)]
struct RtlOsVersionInfoW {
    dwOSVersionInfoSize: u32,
    dwMajorVersion: u32,
    dwMinorVersion: u32,
    dwBuildNumber: u32,
    dwPlatformId: u32,
    szCSDVersion: [u16; 128],
}

/// Validate and convert a `RegGetValueW` `REG_SZ` byte count into a bounded UTF-16 element length
/// BEFORE allocating a buffer (rejecting empty or oversized `> MAX_REGISTRY_STRING_BYTES` values).
fn bounded_reg_string_u16_len(size_bytes: u32) -> Option<usize> {
    if !(2..=MAX_REGISTRY_STRING_BYTES).contains(&size_bytes) {
        return None;
    }
    Some((size_bytes as usize).div_ceil(2))
}

fn query_reg_string(subkey: &str, value: &str) -> Option<String> {
    let sub_w = to_wide_z(subkey);
    let val_w = to_wide_z(value);
    let mut size_bytes = 0_u32;
    // SAFETY: Standard read-only `RegGetValueW` size probe on `HKEY_LOCAL_MACHINE`.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub_w.as_ptr()),
            PCWSTR(val_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size_bytes),
        )
    };
    if rc.is_err() {
        return None;
    }
    let u16_len = bounded_reg_string_u16_len(size_bytes)?;
    let mut buf = vec![0_u16; u16_len];
    let mut read_bytes = (u16_len * 2) as u32;
    let rc2 = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub_w.as_ptr()),
            PCWSTR(val_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut read_bytes),
        )
    };
    if rc2.is_err() {
        return None;
    }
    let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let text = String::from_utf16_lossy(&buf[..nul]).trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn query_reg_dword(subkey: &str, value: &str) -> Option<u32> {
    let sub_w = to_wide_z(subkey);
    let val_w = to_wide_z(value);
    let mut out = 0_u32;
    let mut size_bytes = std::mem::size_of::<u32>() as u32;
    // SAFETY: Standard read-only `RegGetValueW` DWORD query on `HKEY_LOCAL_MACHINE`.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub_w.as_ptr()),
            PCWSTR(val_w.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut out).cast()),
            Some(&mut size_bytes),
        )
    };
    rc.is_ok().then_some(out)
}

fn query_rtl_version() -> Option<(u32, u32, u32)> {
    type RtlGetVersionFn = unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32;
    let ntdll_w = to_wide_z("ntdll.dll");
    // SAFETY: `ntdll.dll` is permanently loaded in every Win32 process; `RtlGetVersion` is a
    // stable kernel-level version query immune to compatibility manifest lies.
    unsafe {
        let hmod = GetModuleHandleW(PCWSTR(ntdll_w.as_ptr())).ok()?;
        let proc = GetProcAddress(hmod, PCSTR(c"RtlGetVersion".as_ptr().cast()))?;
        let rtl_fn: RtlGetVersionFn = std::mem::transmute(proc);
        let mut info = RtlOsVersionInfoW {
            dwOSVersionInfoSize: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
            dwMajorVersion: 0,
            dwMinorVersion: 0,
            dwBuildNumber: 0,
            dwPlatformId: 0,
            szCSDVersion: [0; 128],
        };
        if rtl_fn(&mut info) == 0 {
            Some((info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber))
        } else {
            None
        }
    }
}

/// Query real Windows OS version/build/edition details via `RtlGetVersion` + registry.
#[must_use]
pub fn query_windows_os_info() -> WindowsOsInfo {
    const CV_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let reg_product =
        query_reg_string(CV_KEY, "ProductName").unwrap_or_else(|| "Windows".to_string());
    let display_version = query_reg_string(CV_KEY, "DisplayVersion")
        .or_else(|| query_reg_string(CV_KEY, "ReleaseId"))
        .unwrap_or_default();
    let reg_build = query_reg_string(CV_KEY, "CurrentBuild")
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    let ubr = query_reg_dword(CV_KEY, "UBR");
    let (major, minor, build) = query_rtl_version().unwrap_or((10, 0, reg_build));
    // Windows 11 builds (`>= 22000`) keep `"Windows 10 ..."` in `ProductName` for legacy compat.
    let product_name = if build >= 22_000 && reg_product.starts_with("Windows 10") {
        reg_product.replacen("Windows 10", "Windows 11", 1)
    } else {
        reg_product
    };
    WindowsOsInfo {
        product_name,
        display_version,
        major,
        minor,
        build,
        ubr,
        arch: env!("WISP_TARGET_ARCH"),
    }
}

fn query_physical_core_count() -> usize {
    let mut len = 0_u32;
    // SAFETY: Standard Win32 buffer size query followed by exact allocation for
    // `GetLogicalProcessorInformationEx(RelationProcessorCore, ...)`.
    unsafe {
        let _ = GetLogicalProcessorInformationEx(RelationProcessorCore, None, &mut len);
    }
    if len == 0 {
        return 0;
    }
    let mut raw = vec![0_u8; len as usize];
    let ok = unsafe {
        GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            Some(
                raw.as_mut_ptr()
                    .cast::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX>(),
            ),
            &mut len,
        )
    }
    .is_ok();
    if !ok {
        return 0;
    }
    let mut count = 0_usize;
    let mut offset = 0_usize;
    let total = (len as usize).min(raw.len());
    // Each `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` record starts with a variable-length
    // 8-byte header (`Relationship: i32`, `Size: u32`); reading those header bytes directly avoids
    // skipping the final 48-byte core record (when `sizeof(union) == 80`) and avoids unaligned UB.
    while offset.checked_add(8).is_some_and(|end| end <= total) {
        let rel = i32::from_ne_bytes(raw[offset..offset + 4].try_into().unwrap());
        let size = u32::from_ne_bytes(raw[offset + 4..offset + 8].try_into().unwrap()) as usize;
        if size < 8 || offset.checked_add(size).is_none_or(|end| end > total) {
            break;
        }
        if rel == RelationProcessorCore.0 {
            count += 1;
        }
        offset += size;
    }
    count
}

/// Query CPU model string, physical & logical core counts, physical RAM, and commit/pagefile status.
#[must_use]
pub fn query_cpu_memory_info() -> CpuMemoryInfo {
    let cpu_brand = query_reg_string(
        r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
        "ProcessorNameString",
    )
    .unwrap_or_else(|| "Unknown CPU".to_string());
    let logical_cores = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(0);
    let physical_cores = {
        let p = query_physical_core_count();
        if p == 0 { logical_cores } else { p }
    };
    let mut mem = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    let (total_ram_gib, avail_ram_gib, total_commit_gib, avail_commit_gib, memory_load_pct) =
        // SAFETY: `dwLength` is initialized to the exact struct size as required by Win32.
        if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_ok() {
            let gib = 1024.0 * 1024.0 * 1024.0;
            (
                mem.ullTotalPhys as f64 / gib,
                mem.ullAvailPhys as f64 / gib,
                mem.ullTotalPageFile as f64 / gib,
                mem.ullAvailPageFile as f64 / gib,
                mem.dwMemoryLoad,
            )
        } else {
            (0.0, 0.0, 0.0, 0.0, 0)
        };
    CpuMemoryInfo {
        cpu_brand,
        physical_cores,
        logical_cores,
        total_ram_gib,
        avail_ram_gib,
        total_commit_gib,
        avail_commit_gib,
        memory_load_pct,
    }
}

fn probe_all_hw_codecs(adapters: &[AdapterInfo]) -> AvailableCodecs {
    if let Some(primary) = adapters.iter().find(|a| !a.is_software) {
        probe_hardware_video_codecs_for_adapter(primary)
    } else {
        probe_hardware_video_codecs(0)
    }
}

/// Pre-cap, flatten, scrub secrets, and strip filesystem paths from an individual human-readable
/// report field BEFORE formatting into `system_report.txt` or startup banners so oversized virtual
/// endpoint/adapter/MFT/hotkey names never trigger unbounded allocations or path leaks.
fn sanitize_report_field(raw: &str, max_chars: usize) -> String {
    let pre_cap_bytes = max_chars.saturating_mul(4).clamp(128, 2048);
    let prefix = if raw.len() <= pre_cap_bytes {
        raw
    } else {
        let mut end = pre_cap_bytes;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        &raw[..end]
    };
    let mut flat = String::with_capacity(prefix.len());
    for ch in prefix.chars() {
        if ch.is_control() {
            flat.push(' ');
        } else {
            flat.push(ch);
        }
    }
    let scrubbed = strip_filesystem_paths(&scrub_sensitive_text(&flat));
    let trimmed = scrubbed.trim();
    let count = trimmed.chars().count();
    if count <= max_chars && raw.len() <= pre_cap_bytes {
        return trimmed.to_string();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = trimmed.chars().take(keep).collect();
    if max_chars >= 3 {
        out.push_str("...");
    }
    out
}

fn diag_include_raw_device_names() -> bool {
    std::env::var(DIAG_INCLUDE_DEVICE_NAMES_ENV)
        .ok()
        .is_some_and(|v| {
            let trimmed = v.trim();
            trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
        })
}

/// Format an audio endpoint or display label in a privacy-preserving way by default.
///
/// Users frequently rename Bluetooth headsets, microphones, or monitors with personal names or
/// room labels (e.g. `"Alice's Bedroom AirPods"`). By default (`include_raw = false`), friendly
/// device names are mapped to a stable deterministic alias (`<class>#<8-hex>`) while preserving
/// anonymous OS display indices (`DISPLAY1`, `\\.\DISPLAY2` -> `DISPLAY2`). Private lab runs can
/// opt in to sanitized raw names via `WISP_DIAG_INCLUDE_DEVICE_NAMES=1`.
#[must_use]
pub fn format_privacy_safe_device_label(class: &str, raw_name: &str, include_raw: bool) -> String {
    let trimmed = raw_name.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("(unavailable)")
    {
        return trimmed.to_string();
    }
    if class == "display" {
        let stripped = trimmed
            .strip_prefix(r"\\.\")
            .or_else(|| trimmed.strip_prefix(r"\\?\"))
            .unwrap_or(trimmed);
        if let Some(num) = stripped
            .strip_prefix("DISPLAY")
            .or_else(|| stripped.strip_prefix("display"))
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && num.len() <= 4
        {
            return format!("DISPLAY{num}");
        }
    }
    if include_raw {
        return sanitize_report_field(trimmed, MAX_TELEMETRY_NAME_CHARS);
    }
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in trimmed.bytes().take(512) {
        hash ^= u64::from(b.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{class}#{:08x}", (hash & 0xFFFF_FFFF) as u32)
}

fn format_audio_endpoint_report_line(class: &str, name: &str, is_default: bool) -> String {
    format_audio_endpoint_report_line_with_privacy(
        class,
        name,
        is_default,
        diag_include_raw_device_names(),
    )
}

fn format_audio_endpoint_report_line_with_privacy(
    class: &str,
    name: &str,
    is_default: bool,
    include_raw: bool,
) -> String {
    format!(
        "    - {}{}\n",
        format_privacy_safe_device_label(class, name, include_raw),
        if is_default { " (Default)" } else { "" }
    )
}

fn format_hotkey_report_line(label: &str, binding: &str, registered: bool) -> String {
    let display = if binding.trim().is_empty() {
        "(unbound)".to_string()
    } else {
        sanitize_report_field(binding, 64)
    };
    format!(
        "  {label:<13} {display} (registered={})\n",
        yes_no(registered)
    )
}

fn format_adapter_line(a: &AdapterInfo) -> String {
    let umd = a
        .driver_version
        .as_deref()
        .map(|s| sanitize_report_field(s, 64))
        .unwrap_or_else(|| "n/a".to_string());
    let name = sanitize_report_field(&a.name, MAX_TELEMETRY_NAME_CHARS);
    let kind = if a.is_software { " [SOFTWARE]" } else { "" };
    format!(
        "  [{}] {}{} · PCI {:04X}:{:04X} · VRAM {} MB · Shared {} MB · UMD {} · LUID {:#018x}",
        a.index,
        name,
        kind,
        a.vendor_id,
        a.device_id,
        a.dedicated_vram_mb,
        a.shared_system_mem_mb,
        umd,
        a.luid
    )
}

fn format_monitor_line_with_privacy(m: &MonitorDiagInfo, include_raw: bool) -> String {
    let primary = if m.is_primary { " [Primary]" } else { "" };
    let hdr = if m.hdr_active { "HDR ON" } else { "SDR" };
    let device_name = format_privacy_safe_device_label("display", &m.device_name, include_raw);
    let res = if m.logical_width == m.physical_width && m.logical_height == m.physical_height {
        format!("{}x{}", m.physical_width, m.physical_height)
    } else {
        format!(
            "logical {}x{} / physical {}x{}",
            m.logical_width, m.logical_height, m.physical_width, m.physical_height
        )
    };
    format!(
        "  [{}] {}{} · {} @ {} Hz · DPI {}% · {}",
        m.index, device_name, primary, res, m.refresh_hz, m.dpi_scale_pct, hdr
    )
}

/// Build the complete hardware, OS, GPU driver, display topology, audio format, and hardware
/// encoder startup environment banner (pre-capping and scrubbing every field before formatting).
#[cfg(test)]
#[must_use]
pub fn build_startup_env_banner(role: &str) -> String {
    let os = query_windows_os_info();
    let cpu = query_cpu_memory_info();
    let adapters = list_dxgi_adapters();
    build_startup_env_banner_with_snapshot(role, &os, &cpu, &adapters)
}

fn build_startup_env_banner_with_snapshot(
    role: &str,
    os: &WindowsOsInfo,
    cpu: &CpuMemoryInfo,
    adapters: &[AdapterInfo],
) -> String {
    let monitors = list_monitors_diag_info();
    let codecs = probe_all_hw_codecs(adapters);
    let def_render = replay_audio::default_audio_endpoint_diag(false);
    let def_capture = replay_audio::default_audio_endpoint_diag(true);

    let safe_role = sanitize_report_field(role, 64);
    let safe_os = sanitize_report_field(&os.format_line(), 160);
    let safe_cpu = sanitize_report_field(&cpu.cpu_brand, MAX_TELEMETRY_NAME_CHARS);

    let mut out = String::with_capacity(1536);
    out.push_str(&format!("=== Wisp Startup Environment ({safe_role}) ===\n"));
    out.push_str(&format!(
        "Build:     v{} · git {} · profile={} · arch={} · built={}\n",
        replay_core::APP_VERSION,
        env!("WISP_GIT_SHA"),
        env!("WISP_BUILD_PROFILE"),
        env!("WISP_TARGET_ARCH"),
        env!("WISP_BUILD_TIMESTAMP_UTC"),
    ));
    out.push_str(&format!("OS:        {safe_os}\n"));
    out.push_str(&format!(
        "CPU:       {safe_cpu} ({} physical / {} logical cores)\n",
        cpu.physical_cores, cpu.logical_cores
    ));
    out.push_str(&format!(
        "Memory:    {:.1} GiB RAM ({:.1} GiB free, {}% load) · Commit {:.1} GiB ({:.1} GiB free)\n",
        cpu.total_ram_gib,
        cpu.avail_ram_gib,
        cpu.memory_load_pct,
        cpu.total_commit_gib,
        cpu.avail_commit_gib,
    ));

    out.push_str("GPUs & Drivers (DXGI):\n");
    if adapters.is_empty() {
        out.push_str("  (no DXGI adapters detected)\n");
    } else {
        for a in adapters.iter().take(MAX_TELEMETRY_GPUS) {
            out.push_str(&format_adapter_line(a));
            out.push('\n');
        }
        if adapters.len() > MAX_TELEMETRY_GPUS {
            out.push_str(&format!(
                "  ... (+{} more adapter(s) omitted)\n",
                adapters.len() - MAX_TELEMETRY_GPUS
            ));
        }
    }

    let include_raw_devices = diag_include_raw_device_names();
    out.push_str("Displays:\n");
    if monitors.is_empty() {
        out.push_str("  (no active displays detected)\n");
    } else {
        for m in monitors.iter().take(MAX_DIAG_DISPLAYS) {
            out.push_str(&format_monitor_line_with_privacy(m, include_raw_devices));
            out.push('\n');
        }
        if monitors.len() > MAX_DIAG_DISPLAYS {
            out.push_str(&format!(
                "  ... (+{} more display(s) omitted)\n",
                monitors.len() - MAX_DIAG_DISPLAYS
            ));
        }
    }

    out.push_str("Default Audio (WASAPI):\n");
    match def_render {
        Some(d) => out.push_str(&format!(
            "  Render:  {} ({} Hz · {}ch · {}-bit {})\n",
            format_privacy_safe_device_label("playback", &d.name, include_raw_devices),
            d.sample_rate_hz,
            d.channels,
            d.bits_per_sample,
            sanitize_report_field(&d.format_label, 32)
        )),
        None => out.push_str("  Render:  (unavailable)\n"),
    }
    match def_capture {
        Some(d) => out.push_str(&format!(
            "  Capture: {} ({} Hz · {}ch · {}-bit {})\n",
            format_privacy_safe_device_label("microphone", &d.name, include_raw_devices),
            d.sample_rate_hz,
            d.channels,
            d.bits_per_sample,
            sanitize_report_field(&d.format_label, 32)
        )),
        None => out.push_str("  Capture: (unavailable)\n"),
    }

    out.push_str(&format!(
        "HW Encoders Ready: H.264={} · HEVC={} (10-bit={}) · AV1={} (10-bit={})\n",
        yes_no(codecs.h264),
        yes_no(codecs.hevc),
        yes_no(codecs.hevc_10bit),
        yes_no(codecs.av1),
        yes_no(codecs.av1_10bit),
    ));
    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        let mfts = list_hardware_video_mfts(codec);
        if mfts.is_empty() {
            out.push_str(&format!("  MFT {}: (none registered)\n", codec.label()));
        } else {
            for (name, vendor, luid) in mfts.iter().take(MAX_DIAG_MFTS_PER_CODEC) {
                out.push_str(&format!(
                    "  MFT {}: {} [{}] · LUID {:#018x}\n",
                    codec.label(),
                    sanitize_report_field(name, MAX_TELEMETRY_NAME_CHARS),
                    vendor.label(),
                    luid
                ));
            }
            if mfts.len() > MAX_DIAG_MFTS_PER_CODEC {
                out.push_str(&format!(
                    "  MFT {}: ... (+{} more omitted)\n",
                    codec.label(),
                    mfts.len() - MAX_DIAG_MFTS_PER_CODEC
                ));
            }
        }
    }
    let scrubbed = scrub_sensitive_text(&out);
    bound_system_report_utf8(&scrubbed, MAX_SYSTEM_REPORT_BYTES)
}

/// Log the startup hardware/OS/driver/encoder environment banner to `wisp.log` and prime the
/// `crash.log` panic hook header so any fatal crash automatically carries OS/CPU/GPU details.
pub fn log_startup_environment(role: &str) {
    let os = query_windows_os_info();
    let cpu = query_cpu_memory_info();
    let adapters = list_dxgi_adapters();
    let primary_gpu = adapters
        .iter()
        .find(|a| !a.is_software)
        .or_else(|| adapters.first())
        .map(|a| {
            format!(
                "{} (PCI {:04X}:{:04X}, VRAM {} MB, UMD {})",
                sanitize_report_field(&a.name, MAX_TELEMETRY_NAME_CHARS),
                a.vendor_id,
                a.device_id,
                a.dedicated_vram_mb,
                a.driver_version
                    .as_deref()
                    .map(|s| sanitize_report_field(s, 64))
                    .unwrap_or_else(|| "n/a".to_string())
            )
        })
        .unwrap_or_else(|| "Unknown GPU".to_string());
    let crash_hdr = format!(
        "OS:       {}\nCPU:      {} ({}P/{}L cores, {:.1} GiB RAM)\nGPU:      {}\nBuilt:    {}",
        sanitize_report_field(&os.format_line(), 160),
        sanitize_report_field(&cpu.cpu_brand, MAX_TELEMETRY_NAME_CHARS),
        cpu.physical_cores,
        cpu.logical_cores,
        cpu.total_ram_gib,
        primary_gpu,
        env!("WISP_BUILD_TIMESTAMP_UTC"),
    );
    set_crash_env_header(crash_hdr);

    let banner = build_startup_env_banner_with_snapshot(role, &os, &cpu, &adapters);
    for line in banner.lines() {
        info!(target: "wisp::env", "{line}");
    }
}

/// Coarse, identity-free host environment classification (`physical`, `vm`, or `unknown`).
///
/// Determined strictly from generic BIOS/hypervisor/display-adapter tokens without reading or
/// emitting machine serial numbers, SMBIOS UUIDs, hostnames, MAC addresses, or user paths.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostEnvironmentKind {
    Physical,
    Vm,
    Unknown,
}

impl HostEnvironmentKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Physical => "physical",
            Self::Vm => "vm",
            Self::Unknown => "unknown",
        }
    }
}

/// Classify whether a host appears to be a VM or physical machine from generic BIOS/CPU/adapter
/// strings without persisting any identifying strings.
#[must_use]
pub fn classify_host_environment(
    bios_vendor: Option<&str>,
    system_manufacturer: Option<&str>,
    system_product: Option<&str>,
    cpu_brand: &str,
    adapters: &[AdapterInfo],
) -> HostEnvironmentKind {
    const VM_TOKENS: &[&str] = &[
        "qemu",
        "kvm",
        "proxmox",
        "bochs",
        "seabios",
        "ovmf",
        "edk ii",
        "vmware",
        "virtualbox",
        "innotek",
        "vbox",
        "parallels",
        "xen",
        "bhyve",
        "virtual machine",
        "hyper-v",
        "microsoft virtual",
        "virtio",
        "red hat",
        "qxl",
    ];

    let contains_vm_token = |s: &str| {
        let low = s.to_ascii_lowercase();
        VM_TOKENS.iter().any(|tok| low.contains(tok))
    };

    for field in [bios_vendor, system_manufacturer, system_product]
        .into_iter()
        .flatten()
    {
        if contains_vm_token(field) {
            return HostEnvironmentKind::Vm;
        }
    }
    if contains_vm_token(cpu_brand) {
        return HostEnvironmentKind::Vm;
    }
    if adapters.iter().any(|a| contains_vm_token(&a.name)) {
        return HostEnvironmentKind::Vm;
    }

    let has_non_generic_bios = [system_manufacturer, system_product, bios_vendor]
        .into_iter()
        .flatten()
        .any(|s| {
            let t = s.trim();
            !t.is_empty()
                && !t.eq_ignore_ascii_case("to be filled by o.e.m.")
                && !t.eq_ignore_ascii_case("system manufacturer")
                && !t.eq_ignore_ascii_case("system product name")
                && !t.eq_ignore_ascii_case("default string")
        });
    let has_hw_gpu = adapters.iter().any(|a| !a.is_software);
    if has_non_generic_bios || has_hw_gpu {
        HostEnvironmentKind::Physical
    } else {
        HostEnvironmentKind::Unknown
    }
}

fn query_host_environment(cpu: &CpuMemoryInfo, adapters: &[AdapterInfo]) -> HostEnvironmentKind {
    const BIOS_KEY: &str = r"HARDWARE\DESCRIPTION\System\BIOS";
    let bios_vendor = query_reg_string(BIOS_KEY, "BIOSVendor");
    let sys_mfr = query_reg_string(BIOS_KEY, "SystemManufacturer");
    let sys_prod = query_reg_string(BIOS_KEY, "SystemProductName");
    classify_host_environment(
        bios_vendor.as_deref(),
        sys_mfr.as_deref(),
        sys_prod.as_deref(),
        &cpu.cpu_brand,
        adapters,
    )
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryBuildInfo {
    pub version: String,
    pub git_sha: String,
    pub profile: String,
    pub arch: String,
    pub built_utc: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryOsInfo {
    pub product_name: String,
    pub display_version: String,
    pub major: u32,
    pub minor: u32,
    pub build: u32,
    pub ubr: Option<u32>,
    pub arch: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryGpuInfo {
    pub name: String,
    pub vendor_id_hex: String,
    pub device_id_hex: String,
    pub dedicated_vram_mb: u64,
    pub driver_version: Option<String>,
    pub is_software: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryCodecsInfo {
    pub h264: bool,
    pub hevc: bool,
    pub hevc_10bit: bool,
    pub av1: bool,
    pub av1_10bit: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryHardwareInfo {
    pub cpu_brand: String,
    pub physical_cores: usize,
    pub logical_cores: usize,
    pub total_ram_gib: f64,
    pub avail_ram_gib: f64,
    pub memory_load_pct: u32,
    pub gpus: Vec<TelemetryGpuInfo>,
    pub available_codecs: TelemetryCodecsInfo,
    pub active_gpu: Option<String>,
    pub active_encoder: Option<String>,
    pub active_codec: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryPipelineInfo {
    pub state: String,
    pub replay_buffering: bool,
    pub is_recording: bool,
    pub target_fps: u32,
    pub hdr_active: bool,
    pub display_hdr_capable: bool,
    pub audio_active: bool,
    pub audio_track_mode: String,
    pub mic_enabled: bool,
    pub dropped_frames: u64,
    pub cpu_pct: f64,
    pub ram_mb: f64,
    pub vram_mb: f64,
    pub idle_disk_write_bps: f64,
    #[serde(default)]
    pub performance: RuntimePerformanceCounters,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryControlApiInfo {
    pub enabled: bool,
    pub port: u16,
    pub status: String,
    pub ws_clients: usize,
    pub last_listener_error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryVst3Param {
    pub id: u32,
    pub title: String,
    pub current_normalized: f64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryVst3Slot {
    pub slot_index: usize,
    pub display_name: String,
    pub channel: String,
    pub enabled: bool,
    pub bypassed: bool,
    pub wet_pct: u8,
    pub state: String,
    pub crash_or_error_reason: Option<String>,
    pub crash_count: u32,
    pub latency_samples: u32,
    pub avg_proc_us: u32,
    pub params_total: usize,
    pub params: Vec<TelemetryVst3Param>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryVst3Info {
    pub enabled: bool,
    pub configured_slots: usize,
    pub slots: Vec<TelemetryVst3Slot>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryEngineQueueInfo {
    pub capacity: usize,
    pub saturated_drops: u64,
    pub remote_backpressure_count: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TelemetryAudioLoopbackInfo {
    pub seven_track_enabled: bool,
    pub dropped_packets: u64,
    pub invalidation_count: u64,
    pub discontinuities: u64,
    pub timestamp_errors: u64,
    pub qpc_gaps_filled: u64,
    pub max_gap_ms: f64,
    pub device_swaps_recovered: u64,
    pub restarts_recovered: u64,
    pub max_recovery_ms: f64,
    pub aac_alignment_pad_frames: u64,
    pub aac_alignment_recovery_events: u64,
    pub aac_alignment_max_drift_ms: f64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct TelemetryLoggingHealth {
    pub lock_failures: u64,
    pub dropped_file_writes: u64,
    pub tee_write_errors: u64,
}

/// Versioned, bounded, privacy-filtered operational telemetry artifact exported as
/// `runtime-telemetry.json` inside `wisp-diag-*.zip`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RuntimeTelemetryReport {
    pub schema_version: u32,
    pub redaction_marker: String,
    pub truncated: bool,
    pub scenario_id: Option<String>,
    pub build: TelemetryBuildInfo,
    pub os: TelemetryOsInfo,
    pub host_environment: HostEnvironmentKind,
    pub hardware: TelemetryHardwareInfo,
    #[serde(default)]
    pub backend: RuntimeBackendCapabilities,
    pub pipeline: TelemetryPipelineInfo,
    pub control_api: TelemetryControlApiInfo,
    pub vst3: TelemetryVst3Info,
    pub engine_queue: TelemetryEngineQueueInfo,
    pub audio_loopback: TelemetryAudioLoopbackInfo,
    pub logging: TelemetryLoggingHealth,
    pub last_error: Option<String>,
}

/// Strip arbitrary filesystem paths (Windows cross-drive `D:\...` / `E:/...`, UNC `\\host\share\...`,
/// `%USERPROFILE%\...`, and multi-segment POSIX `/opt/dir/...`) so no local directory structure
/// can leak into `runtime-telemetry.json` labels or error strings.
#[must_use]
pub fn strip_filesystem_paths(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0_usize;
    let is_path_stop = |b: u8| {
        b.is_ascii_whitespace()
            || matches!(
                b,
                b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'>' | b'<'
            )
    };
    let is_token_boundary = |idx: usize| -> bool {
        idx == 0
            || bytes[idx - 1].is_ascii_whitespace()
            || matches!(
                bytes[idx - 1],
                b'"' | b'\'' | b'(' | b'[' | b'{' | b':' | b'=' | b',' | b';'
            )
    };

    while i < bytes.len() {
        // 1. Windows drive path (`C:\...`, `D:/...`, or JSON-escaped `D:\\...`)
        if i + 3 <= bytes.len()
            && is_token_boundary(i)
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
        {
            let mut end = i + 3;
            while end < bytes.len() && !is_path_stop(bytes[end]) {
                end += 1;
            }
            out.push_str("[REDACTED_PATH]");
            i = end;
            continue;
        }
        // 2. Windows UNC path (`\\server\share\...`)
        if i + 3 <= bytes.len()
            && is_token_boundary(i)
            && bytes[i] == b'\\'
            && bytes[i + 1] == b'\\'
            && !is_path_stop(bytes[i + 2])
        {
            let mut end = i + 2;
            while end < bytes.len() && !is_path_stop(bytes[end]) {
                end += 1;
            }
            out.push_str("[REDACTED_PATH]");
            i = end;
            continue;
        }
        // 3. Scrubbed `%USERPROFILE%\...` path suffix
        if bytes[i..].starts_with(b"%USERPROFILE%") && is_token_boundary(i) {
            let mut end = i + "%USERPROFILE%".len();
            if end < bytes.len() && (bytes[end] == b'\\' || bytes[end] == b'/') {
                while end < bytes.len() && !is_path_stop(bytes[end]) {
                    end += 1;
                }
                out.push_str("[REDACTED_PATH]");
                i = end;
                continue;
            }
        }
        // 4. Multi-segment POSIX absolute path (`/opt/vst3/foo.vst3`)
        if bytes[i] == b'/'
            && is_token_boundary(i)
            && i + 1 < bytes.len()
            && bytes[i + 1] != b'/'
            && !is_path_stop(bytes[i + 1])
        {
            let mut end = i + 1;
            let mut slash_count = 1_usize;
            while end < bytes.len() && !is_path_stop(bytes[end]) {
                if bytes[end] == b'/' {
                    slash_count += 1;
                }
                end += 1;
            }
            if slash_count >= 2 && end > i + 2 {
                out.push_str("[REDACTED_PATH]");
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Sanitize a VST3 plugin `display_name` so cross-drive, UNC, or POSIX file paths can never leak
/// into `runtime-telemetry.json`, reducing pure path values to an opaque plugin basename.
#[must_use]
pub fn sanitize_vst3_display_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let candidate = if trimmed.contains('\\') || trimmed.contains('/') {
        let looks_like_whole_path = (trimmed.len() >= 3
            && trimmed.as_bytes()[0].is_ascii_alphabetic()
            && trimmed.as_bytes()[1] == b':'
            && matches!(trimmed.as_bytes()[2], b'\\' | b'/'))
            || trimmed.starts_with(r"\\")
            || trimmed.starts_with('/')
            || trimmed.starts_with("%USERPROFILE%");
        if looks_like_whole_path {
            let base = trimmed
                .rsplit(['\\', '/'])
                .find(|s| !s.is_empty())
                .unwrap_or("vst3_plugin");
            base.strip_suffix(".vst3")
                .or_else(|| base.strip_suffix(".VST3"))
                .or_else(|| base.strip_suffix(".dll"))
                .or_else(|| base.strip_suffix(".DLL"))
                .unwrap_or(base)
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let cleaned =
        sanitize_and_cap_text(&strip_filesystem_paths(candidate), MAX_TELEMETRY_NAME_CHARS);
    if cleaned.is_empty() || cleaned == "[REDACTED_PATH]" {
        "vst3_plugin".to_string()
    } else {
        cleaned
    }
}

fn sanitize_and_cap_text(raw: &str, max_chars: usize) -> String {
    let scrubbed = strip_filesystem_paths(&scrub_sensitive_text(raw));
    let compact: String = scrubbed
        .chars()
        .map(|c| if c.is_control() && c != ' ' { ' ' } else { c })
        .collect();
    let trimmed = compact.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars).collect();
        out.push_str("...");
        out
    }
}

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn round4(v: f64) -> f64 {
    if v.is_finite() {
        (v * 10_000.0).round() / 10_000.0
    } else {
        0.0
    }
}

fn build_vst3_telemetry(status: &EngineStatus, cfg: &AppConfig) -> TelemetryVst3Info {
    let slot_count = cfg
        .vst3_rack
        .slots
        .len()
        .max(status.vst3_slots.len())
        .min(MAX_VST3_SLOTS);
    let mut slots = Vec::with_capacity(slot_count);
    for idx in 0..slot_count {
        let cfg_slot = cfg.vst3_rack.slots.get(idx);
        let rt_slot = status.vst3_slots.iter().find(|s| s.slot_index == idx);

        let raw_name = rt_slot
            .map(|r| r.display_name.as_str())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                cfg_slot
                    .map(|c| c.display_name.as_str())
                    .filter(|s| !s.trim().is_empty())
            })
            .unwrap_or("unnamed_slot");
        let display_name = sanitize_vst3_display_name(raw_name);
        let channel = rt_slot
            .map(|r| r.channel)
            .or_else(|| cfg_slot.map(|c| c.channel))
            .map_or_else(|| "unknown".to_string(), |ch| format!("{ch:?}"));
        let enabled = cfg_slot.is_some_and(|c| c.enabled);
        let bypassed = cfg_slot.is_some_and(|c| c.bypassed)
            || matches!(rt_slot.map(|r| &r.state), Some(Vst3SlotState::Bypassed));
        let wet_pct = cfg_slot.map_or(100, |c| c.wet_pct.min(100));

        let (state_label, crash_or_error_reason, crash_count, latency_samples, avg_proc_us) =
            match rt_slot.map(|r| &r.state) {
                None | Some(Vst3SlotState::Disabled) => ("disabled", None, 0, 0, 0),
                Some(Vst3SlotState::Loading) => ("loading", None, 0, 0, 0),
                Some(Vst3SlotState::Active {
                    latency_samples,
                    avg_proc_us,
                }) => ("active", None, 0, *latency_samples, *avg_proc_us),
                Some(Vst3SlotState::Bypassed) => ("bypassed", None, 0, 0, 0),
                Some(Vst3SlotState::Crashed {
                    reason,
                    crash_count,
                }) => (
                    "crashed",
                    Some(sanitize_and_cap_text(reason, MAX_TELEMETRY_ERROR_CHARS)),
                    *crash_count,
                    0,
                    0,
                ),
                Some(Vst3SlotState::LoadError { reason }) => (
                    "load_error",
                    Some(sanitize_and_cap_text(reason, MAX_TELEMETRY_ERROR_CHARS)),
                    0,
                    0,
                    0,
                ),
            };

        let (params_total, params) = if let Some(rt) = rt_slot {
            let bounded = rt
                .params
                .iter()
                .take(MAX_TELEMETRY_VST3_PARAMS)
                .map(|p| TelemetryVst3Param {
                    id: p.id,
                    title: sanitize_and_cap_text(&p.title, 64),
                    current_normalized: round4(p.current_normalized.clamp(0.0, 1.0)),
                })
                .collect();
            (rt.params.len(), bounded)
        } else if let Some(cs) = cfg_slot {
            let bounded = cs
                .params
                .iter()
                .take(MAX_TELEMETRY_VST3_PARAMS)
                .map(|p| TelemetryVst3Param {
                    id: p.id,
                    title: format!("param_{}", p.id),
                    current_normalized: round4(p.normalized()),
                })
                .collect();
            (cs.params.len(), bounded)
        } else {
            (0, Vec::new())
        };

        slots.push(TelemetryVst3Slot {
            slot_index: idx,
            display_name,
            channel,
            enabled,
            bypassed,
            wet_pct,
            state: state_label.to_string(),
            crash_or_error_reason,
            crash_count,
            latency_samples,
            avg_proc_us,
            params_total,
            params,
        });
    }

    TelemetryVst3Info {
        enabled: cfg.vst3_rack.enabled,
        configured_slots: cfg.vst3_rack.slots.len(),
        slots,
    }
}

/// Build the structured, privacy-filtered [`RuntimeTelemetryReport`] from pre-queried hardware
/// snapshots plus live [`EngineStatus`] and [`AppConfig`].
#[must_use]
pub fn build_runtime_telemetry_report_from_snapshot(
    status: &EngineStatus,
    cfg: &AppConfig,
    scenario_id: Option<&str>,
    os: &WindowsOsInfo,
    cpu: &CpuMemoryInfo,
    adapters: &[AdapterInfo],
    host_environment: HostEnvironmentKind,
) -> RuntimeTelemetryReport {
    let resolved_scenario = resolve_diag_scenario_id(scenario_id);
    let gpus: Vec<TelemetryGpuInfo> = adapters
        .iter()
        .take(MAX_TELEMETRY_GPUS)
        .map(|a| TelemetryGpuInfo {
            name: sanitize_and_cap_text(&a.name, MAX_TELEMETRY_NAME_CHARS),
            vendor_id_hex: format!("0x{:04X}", a.vendor_id),
            device_id_hex: format!("0x{:04X}", a.device_id),
            dedicated_vram_mb: a.dedicated_vram_mb,
            driver_version: a
                .driver_version
                .as_deref()
                .map(|v| sanitize_and_cap_text(v, 64)),
            is_software: a.is_software,
        })
        .collect();

    let state_label = match &status.state {
        EngineState::Stopped => "stopped",
        EngineState::Starting => "starting",
        EngineState::Running => "running",
        EngineState::WaitingForTarget(_) => "waiting_for_target",
        EngineState::Error(_) => "error",
    };

    let (api_status_label, api_ws_clients, live_api_err) = match &status.remote_control_status {
        RemoteControlStatus::Disabled => ("disabled", 0, None),
        RemoteControlStatus::Listening { ws_clients, .. } => ("listening", *ws_clients, None),
        RemoteControlStatus::PortInUse { port } => (
            "port_in_use",
            0,
            Some(format!("loopback port {port} already in use")),
        ),
        RemoteControlStatus::Error { detail } => (
            "error",
            0,
            Some(sanitize_and_cap_text(detail, MAX_TELEMETRY_ERROR_CHARS)),
        ),
    };
    let last_listener_error = live_api_err.or_else(|| {
        status
            .runtime_telemetry
            .last_control_api_error
            .as_deref()
            .map(|e| sanitize_and_cap_text(e, MAX_TELEMETRY_ERROR_CHARS))
    });

    let last_error = status
        .last_error
        .as_deref()
        .or(match &status.state {
            EngineState::Error(detail) => Some(detail.as_str()),
            _ => None,
        })
        .map(|e| sanitize_and_cap_text(e, MAX_TELEMETRY_ERROR_CHARS));

    let rt = &status.runtime_telemetry;
    RuntimeTelemetryReport {
        schema_version: RUNTIME_TELEMETRY_SCHEMA_VERSION,
        redaction_marker: RUNTIME_TELEMETRY_REDACTION_MARKER.to_string(),
        truncated: false,
        scenario_id: resolved_scenario,
        build: TelemetryBuildInfo {
            version: replay_core::APP_VERSION.to_string(),
            git_sha: env!("WISP_GIT_SHA").to_string(),
            profile: env!("WISP_BUILD_PROFILE").to_string(),
            arch: env!("WISP_TARGET_ARCH").to_string(),
            built_utc: env!("WISP_BUILD_TIMESTAMP_UTC").to_string(),
        },
        os: TelemetryOsInfo {
            product_name: sanitize_and_cap_text(&os.product_name, MAX_TELEMETRY_NAME_CHARS),
            display_version: sanitize_and_cap_text(&os.display_version, 32),
            major: os.major,
            minor: os.minor,
            build: os.build,
            ubr: os.ubr,
            arch: os.arch.to_string(),
        },
        host_environment,
        hardware: TelemetryHardwareInfo {
            cpu_brand: sanitize_and_cap_text(&cpu.cpu_brand, MAX_TELEMETRY_NAME_CHARS),
            physical_cores: cpu.physical_cores,
            logical_cores: cpu.logical_cores,
            total_ram_gib: round2(cpu.total_ram_gib),
            avail_ram_gib: round2(cpu.avail_ram_gib),
            memory_load_pct: cpu.memory_load_pct,
            gpus,
            available_codecs: TelemetryCodecsInfo {
                h264: status.available_codecs.h264,
                hevc: status.available_codecs.hevc,
                hevc_10bit: status.available_codecs.hevc_10bit,
                av1: status.available_codecs.av1,
                av1_10bit: status.available_codecs.av1_10bit,
            },
            active_gpu: (!status.gpu_name.is_empty())
                .then(|| sanitize_and_cap_text(&status.gpu_name, MAX_TELEMETRY_NAME_CHARS)),
            active_encoder: (!status.encoder_name.is_empty())
                .then(|| sanitize_and_cap_text(&status.encoder_name, MAX_TELEMETRY_NAME_CHARS)),
            active_codec: status.active_codec.label().to_string(),
        },
        backend: rt.backend.clone(),
        pipeline: TelemetryPipelineInfo {
            state: state_label.to_string(),
            replay_buffering: status.replay_buffering,
            is_recording: status.is_recording,
            target_fps: status.target_fps,
            hdr_active: status.hdr_active,
            display_hdr_capable: status.display_hdr_capable,
            audio_active: status.audio_active,
            audio_track_mode: format!("{:?}", cfg.audio_track_mode),
            mic_enabled: cfg.mic_mode.is_enabled(),
            dropped_frames: status.dropped_frames,
            cpu_pct: round2(status.cpu_pct),
            ram_mb: round2(status.ram_mb),
            vram_mb: round2(status.vram_mb),
            idle_disk_write_bps: round2(status.idle_disk_write_bps),
            performance: rt.performance.clone(),
        },
        control_api: TelemetryControlApiInfo {
            enabled: cfg.remote_control.enabled,
            port: cfg.remote_control.port,
            status: api_status_label.to_string(),
            ws_clients: api_ws_clients,
            last_listener_error,
        },
        vst3: build_vst3_telemetry(status, cfg),
        engine_queue: TelemetryEngineQueueInfo {
            capacity: rt.engine_queue_capacity,
            saturated_drops: rt.engine_queue_saturated,
            remote_backpressure_count: rt.remote_action_backpressure,
        },
        audio_loopback: TelemetryAudioLoopbackInfo {
            seven_track_enabled: cfg.audio_track_mode == AudioTrackMode::SevenTrackPerApp,
            dropped_packets: rt.loopback_dropped_packets,
            invalidation_count: rt.loopback_invalidations,
            discontinuities: rt.loopback_discontinuities,
            timestamp_errors: rt.loopback_timestamp_errors,
            qpc_gaps_filled: rt.loopback_qpc_gaps_filled,
            max_gap_ms: round2(rt.loopback_max_gap_ms),
            device_swaps_recovered: rt.loopback_device_swaps_recovered,
            restarts_recovered: rt.loopback_restarts_recovered,
            max_recovery_ms: round2(rt.loopback_max_recovery_ms),
            aac_alignment_pad_frames: rt.aac_alignment_pad_frames,
            aac_alignment_recovery_events: rt.aac_alignment_recovery_events,
            aac_alignment_max_drift_ms: round2(rt.aac_alignment_max_drift_ms),
        },
        logging: {
            let lh = log_health_counters();
            TelemetryLoggingHealth {
                lock_failures: lh.lock_failures,
                dropped_file_writes: lh.dropped_file_writes,
                tee_write_errors: lh.tee_write_errors,
            }
        },
        last_error,
    }
}

/// Serialize a [`RuntimeTelemetryReport`] into bounded, privacy-scrubbed UTF-8 JSON
/// guaranteed to remain `<= MAX_RUNTIME_TELEMETRY_BYTES` and valid JSON even under extreme input.
#[must_use]
pub fn serialize_runtime_telemetry_bounded(mut report: RuntimeTelemetryReport) -> String {
    fn scrub_json_strings(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => {
                *text = scrub_sensitive_text(text);
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    scrub_json_strings(item);
                }
            }
            serde_json::Value::Object(fields) => {
                for value in fields.values_mut() {
                    scrub_json_strings(value);
                }
            }
            serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            }
        }
    }

    let encode_scrubbed = |r: &RuntimeTelemetryReport, pretty: bool| -> String {
        let mut value = serde_json::to_value(r).unwrap_or_else(|_| {
            serde_json::json!({
                "schema_version": RUNTIME_TELEMETRY_SCHEMA_VERSION,
                "redaction_marker": RUNTIME_TELEMETRY_REDACTION_MARKER,
                "truncated": true,
            })
        });
        scrub_json_strings(&mut value);
        if pretty {
            serde_json::to_string_pretty(&value)
        } else {
            serde_json::to_string(&value)
        }
        .unwrap_or_else(|_| {
            format!(
                "{{\"schema_version\":{RUNTIME_TELEMETRY_SCHEMA_VERSION},\"redaction_marker\":\"{RUNTIME_TELEMETRY_REDACTION_MARKER}\",\"truncated\":true}}"
            )
        })
    };

    let json = encode_scrubbed(&report, true);
    if json.len() <= MAX_RUNTIME_TELEMETRY_BYTES {
        return json;
    }

    // Fallback 1: compact JSON with VST3 parameter arrays dropped and long strings trimmed.
    report.truncated = true;
    for slot in &mut report.vst3.slots {
        slot.params.clear();
        if let Some(ref mut reason) = slot.crash_or_error_reason {
            *reason = sanitize_and_cap_text(reason, 128);
        }
    }
    report.hardware.gpus.truncate(4);
    if let Some(ref mut err) = report.last_error {
        *err = sanitize_and_cap_text(err, 160);
    }
    if let Some(ref mut err) = report.control_api.last_listener_error {
        *err = sanitize_and_cap_text(err, 128);
    }
    let compact = encode_scrubbed(&report, false);
    if compact.len() <= MAX_RUNTIME_TELEMETRY_BYTES {
        return compact;
    }

    // Fallback 2: drop optional detail vectors to stay within the hard byte budget.
    report.vst3.slots.clear();
    report.hardware.gpus.clear();
    report.last_error = None;
    report.control_api.last_listener_error = None;
    let fallback2 = encode_scrubbed(&report, false);
    if fallback2.len() <= MAX_RUNTIME_TELEMETRY_BYTES {
        return fallback2;
    }

    // Fallback 3 (structurally guaranteed <= MAX_RUNTIME_TELEMETRY_BYTES): emit a minimal valid
    // JSON envelope preserving version, redaction marker, scenario_id, host kind, and counters.
    let minimal = serde_json::json!({
        "schema_version": RUNTIME_TELEMETRY_SCHEMA_VERSION,
        "redaction_marker": RUNTIME_TELEMETRY_REDACTION_MARKER,
        "truncated": true,
        "scenario_id": report.scenario_id,
        "host_environment": report.host_environment,
        "engine_queue": report.engine_queue,
        "audio_loopback": report.audio_loopback,
    });
    let minimal_str = scrub_sensitive_text(&minimal.to_string());
    if minimal_str.len() <= MAX_RUNTIME_TELEMETRY_BYTES {
        minimal_str
    } else {
        format!(
            "{{\"schema_version\":{RUNTIME_TELEMETRY_SCHEMA_VERSION},\"redaction_marker\":\"{RUNTIME_TELEMETRY_REDACTION_MARKER}\",\"truncated\":true}}"
        )
    }
}

/// Collect live OS/CPU/GPU/host-environment info and serialize `runtime-telemetry.json`.
#[must_use]
pub fn build_runtime_telemetry_json(
    status: &EngineStatus,
    cfg: &AppConfig,
    scenario_id: Option<&str>,
) -> String {
    let os = query_windows_os_info();
    let cpu = query_cpu_memory_info();
    let adapters = list_dxgi_adapters();
    let host_env = query_host_environment(&cpu, &adapters);
    build_runtime_telemetry_json_with_snapshot(
        status,
        cfg,
        scenario_id,
        &os,
        &cpu,
        &adapters,
        host_env,
    )
}

fn build_runtime_telemetry_json_with_snapshot(
    status: &EngineStatus,
    cfg: &AppConfig,
    scenario_id: Option<&str>,
    os: &WindowsOsInfo,
    cpu: &CpuMemoryInfo,
    adapters: &[AdapterInfo],
    host_env: HostEnvironmentKind,
) -> String {
    let report = build_runtime_telemetry_report_from_snapshot(
        status,
        cfg,
        scenario_id,
        os,
        cpu,
        adapters,
        host_env,
    );
    serialize_runtime_telemetry_bounded(report)
}

/// Build a concise diagnostics summary with an optional sanitized scenario/run ID.
#[must_use]
pub fn build_compact_summary_with_scenario(
    status: &EngineStatus,
    cfg: &AppConfig,
    scenario_id: Option<&str>,
) -> String {
    let os = query_windows_os_info();
    let cpu = query_cpu_memory_info();
    let adapters = list_dxgi_adapters();
    let host_env = query_host_environment(&cpu, &adapters);
    build_compact_summary_with_snapshot(status, cfg, scenario_id, &os, &cpu, &adapters, host_env)
}

fn build_compact_summary_with_snapshot(
    status: &EngineStatus,
    cfg: &AppConfig,
    scenario_id: Option<&str>,
    os: &WindowsOsInfo,
    cpu: &CpuMemoryInfo,
    adapters: &[AdapterInfo],
    host_env: HostEnvironmentKind,
) -> String {
    let resolved_scenario = resolve_diag_scenario_id(scenario_id);
    let primary_umd = adapters
        .iter()
        .find(|a| !status.gpu_name.is_empty() && a.name.eq_ignore_ascii_case(&status.gpu_name))
        .or_else(|| adapters.iter().find(|a| !a.is_software))
        .and_then(|a| a.driver_version.as_deref())
        .map(|s| sanitize_report_field(s, 64))
        .unwrap_or_else(|| "n/a".to_string());
    let gpu_label = if status.gpu_name.is_empty() {
        adapters.iter().find(|a| !a.is_software).map_or_else(
            || "Unknown".to_string(),
            |a| sanitize_report_field(&a.name, MAX_TELEMETRY_NAME_CHARS),
        )
    } else {
        sanitize_report_field(&status.gpu_name, MAX_TELEMETRY_NAME_CHARS)
    };
    let safe_os = sanitize_report_field(&os.format_line(), 160);
    let safe_cpu = sanitize_report_field(&cpu.cpu_brand, MAX_TELEMETRY_NAME_CHARS);
    let safe_encoder = if status.encoder_name.is_empty() {
        "Inactive".to_string()
    } else {
        sanitize_report_field(&status.encoder_name, MAX_TELEMETRY_NAME_CHARS)
    };
    let include_raw_devices = diag_include_raw_device_names();
    let safe_audio_dev = if status.audio_device_name.is_empty() {
        "Off".to_string()
    } else {
        format_privacy_safe_device_label("playback", &status.audio_device_name, include_raw_devices)
    };
    let safe_mic_dev = if status.mic_device_name.is_empty() {
        "Off".to_string()
    } else {
        format_privacy_safe_device_label("microphone", &status.mic_device_name, include_raw_devices)
    };
    let log_health = log_health_counters();
    let codecs = format!(
        "H.264={} HEVC={} (10-bit={}) AV1={} (10-bit={})",
        yes_no(status.available_codecs.h264),
        yes_no(status.available_codecs.hevc),
        yes_no(status.available_codecs.hevc_10bit),
        yes_no(status.available_codecs.av1),
        yes_no(status.available_codecs.av1_10bit),
    );
    let err_line = status
        .last_error
        .as_deref()
        .map(|e| sanitize_report_field(e, MAX_TELEMETRY_ERROR_CHARS))
        .unwrap_or_else(|| "None".to_string());
    let safe_state_label = match &status.state {
        EngineState::WaitingForTarget(_) => "WaitingForTarget".to_string(),
        other => format!("{other:?}"),
    };
    let scenario_line = match resolved_scenario {
        Some(ref id) => format!("Scenario ID: {id}\n"),
        None => String::new(),
    };
    let raw = format!(
        concat!(
            "=== Wisp Diagnostics Summary ===\n",
            "{}",
            "Version:     v{} · git {} · {} ({})\n",
            "OS:          {} [host={}]\n",
            "CPU / RAM:   {} ({}P/{}L) · {:.1} GiB RAM ({:.1} GiB free, {}% load)\n",
            "GPU:         {} (UMD {})\n",
            "Encoder:     {} ({}{})\n",
            "HW Codecs:   {}\n",
            "HDR Display: {}\n",
            "Pipeline:    {} (Replay={} · Rec={}) · {}x{} -> {}x{} @ {} FPS · {} Mbps (Smart={}/{})\n",
            "Buffer:      {}s ({}) · Long {}s / Short {}s · Ring RAM {:.1} MB / Disk {:.1} MB · Eff {:.1} Mbps\n",
            "Telemetry:   CPU {:.1}% · Process RAM {:.0} MB · VRAM {:.0} MB · Drops {}\n",
            "Backend:     {} / {} / {} · Format {} -> {} · DirectTexture={} · Fallback={}\n",
            "Performance: DirectBGRA={} · Capture {:.1} FPS · Accepted {} · Skipped {} · Drops {} · Step P99 {} us · Convert P99 {} us · Encode P99 {} us\n",
            "Audio:       Active={} · Sys={} · Mic={} ({} · {} kbps)\n",
            "Logging:     lock_failures={} · dropped_file_writes={} · tee_write_errors={}\n",
            "Last Error:  {}\n"
        ),
        scenario_line,
        replay_core::APP_VERSION,
        env!("WISP_GIT_SHA"),
        env!("WISP_BUILD_PROFILE"),
        env!("WISP_BUILD_TIMESTAMP_UTC"),
        safe_os,
        host_env.as_str(),
        safe_cpu,
        cpu.physical_cores,
        cpu.logical_cores,
        cpu.total_ram_gib,
        cpu.avail_ram_gib,
        cpu.memory_load_pct,
        gpu_label,
        primary_umd,
        safe_encoder,
        status.active_codec.label(),
        if status.hdr_active {
            " · 10-bit HDR"
        } else {
            ""
        },
        codecs,
        yes_no(status.display_hdr_capable),
        safe_state_label,
        yes_no(status.replay_buffering),
        yes_no(status.is_recording),
        status.capture_resolution.0,
        status.capture_resolution.1,
        status.resolution.0,
        status.resolution.1,
        status.target_fps,
        cfg.replay.bitrate_mbps,
        yes_no(cfg.replay.smart_bitrate),
        cfg.replay.smart_bitrate_quality.label(),
        cfg.replay.lookback_secs,
        cfg.replay.buffer_storage.label(),
        cfg.effective_long_clip_secs(),
        cfg.short_clip_secs,
        status.buffer_ram_mb,
        status.buffer_disk_mb,
        status.effective_bitrate_mbps,
        status.cpu_pct,
        status.ram_mb,
        status.vram_mb,
        status.dropped_frames,
        if status.runtime_telemetry.backend.platform.is_empty() {
            "unknown"
        } else {
            &status.runtime_telemetry.backend.platform
        },
        if status.runtime_telemetry.backend.capture_backend.is_empty() {
            "unknown"
        } else {
            &status.runtime_telemetry.backend.capture_backend
        },
        if status.runtime_telemetry.backend.encoder_backend.is_empty() {
            "unknown"
        } else {
            &status.runtime_telemetry.backend.encoder_backend
        },
        if status.runtime_telemetry.backend.capture_format.is_empty() {
            "unknown"
        } else {
            &status.runtime_telemetry.backend.capture_format
        },
        if status.runtime_telemetry.backend.encode_format.is_empty() {
            "unknown"
        } else {
            &status.runtime_telemetry.backend.encode_format
        },
        yes_no(status.runtime_telemetry.backend.direct_texture_input),
        status
            .runtime_telemetry
            .backend
            .fallback_reason_code
            .as_deref()
            .unwrap_or("none"),
        yes_no(status.runtime_telemetry.performance.direct_bgra_active),
        status.runtime_telemetry.performance.capture_avg_fps,
        status.runtime_telemetry.performance.capture_accepted_frames,
        status
            .runtime_telemetry
            .performance
            .capture_paced_skipped_frames,
        status.runtime_telemetry.performance.capture_dropped_frames,
        status.runtime_telemetry.performance.frame_step_p99_us,
        status.runtime_telemetry.performance.conversion_p99_us,
        status.runtime_telemetry.performance.encoder_p99_us,
        yes_no(status.audio_active),
        safe_audio_dev,
        safe_mic_dev,
        cfg.mic_mode.label(),
        cfg.audio_bitrate_kbps,
        log_health.lock_failures,
        log_health.dropped_file_writes,
        log_health.tee_write_errors,
        err_line,
    );
    scrub_sensitive_text(&raw)
}

/// Build `system_report.txt` with an optional sanitized scenario/run ID.
#[cfg(test)]
#[must_use]
pub fn collect_full_system_report_with_scenario(
    status: &EngineStatus,
    cfg: &AppConfig,
    scenario_id: Option<&str>,
) -> String {
    let os = query_windows_os_info();
    let cpu = query_cpu_memory_info();
    let adapters = list_dxgi_adapters();
    let host_env = query_host_environment(&cpu, &adapters);
    collect_full_system_report_with_snapshot(
        status,
        cfg,
        scenario_id,
        &os,
        &cpu,
        &adapters,
        host_env,
    )
}

fn collect_full_system_report_with_snapshot(
    status: &EngineStatus,
    cfg: &AppConfig,
    scenario_id: Option<&str>,
    os: &WindowsOsInfo,
    cpu: &CpuMemoryInfo,
    adapters: &[AdapterInfo],
    host_env: HostEnvironmentKind,
) -> String {
    let mut out =
        build_compact_summary_with_snapshot(status, cfg, scenario_id, os, cpu, adapters, host_env);
    out.push('\n');
    out.push_str(&build_startup_env_banner_with_snapshot(
        "diagnostics-export",
        os,
        cpu,
        adapters,
    ));

    out.push_str("\n--- Audio Endpoints (WASAPI) ---\n");
    out.push_str("  Playback:\n");
    let playback = replay_audio::list_playback_devices();
    for d in playback.iter().take(MAX_DIAG_AUDIO_ENDPOINTS) {
        out.push_str(&format_audio_endpoint_report_line(
            "playback",
            &d.name,
            d.is_default,
        ));
    }
    if playback.len() > MAX_DIAG_AUDIO_ENDPOINTS {
        out.push_str(&format!(
            "    ... (+{} more playback endpoint(s) omitted)\n",
            playback.len() - MAX_DIAG_AUDIO_ENDPOINTS
        ));
    }
    out.push_str("  Microphones:\n");
    let mics = replay_audio::list_microphone_devices();
    for d in mics.iter().take(MAX_DIAG_AUDIO_ENDPOINTS) {
        out.push_str(&format_audio_endpoint_report_line(
            "microphone",
            &d.name,
            d.is_default,
        ));
    }
    if mics.len() > MAX_DIAG_AUDIO_ENDPOINTS {
        out.push_str(&format!(
            "    ... (+{} more microphone endpoint(s) omitted)\n",
            mics.len() - MAX_DIAG_AUDIO_ENDPOINTS
        ));
    }
    out.push_str("\n--- Global Hotkeys ---\n");
    out.push_str(&format_hotkey_report_line(
        "Overlay:",
        &cfg.overlay_hotkey,
        status.overlay_hotkey_registered,
    ));
    out.push_str(&format!(
        "  Overlay Exclusive Fullscreen Opens: {} (notice_active={})\n",
        status.overlay_exclusive_fs_events,
        yes_no(status.overlay_opened_over_exclusive_fullscreen)
    ));
    out.push_str(&format_hotkey_report_line(
        "Short Clip:",
        &cfg.short_clip_hotkey,
        status.short_clip_hotkey_registered,
    ));
    out.push_str(&format_hotkey_report_line(
        "Long Clip:",
        &cfg.save_hotkey,
        status.hotkey_registered,
    ));
    out.push_str(&format_hotkey_report_line(
        "Recording:",
        &cfg.record_hotkey,
        status.record_hotkey_registered,
    ));
    out.push_str(&format_hotkey_report_line(
        "Screenshot:",
        &cfg.screenshot_hotkey,
        status.screenshot_hotkey_registered,
    ));
    out.push_str(&format_hotkey_report_line(
        "Bookmark:",
        &cfg.bookmark_hotkey,
        status.bookmark_hotkey_registered,
    ));
    let overlay_display = if cfg.cope_overlay_hotkey.trim().is_empty() {
        "(unbound)".to_string()
    } else {
        sanitize_report_field(&cfg.cope_overlay_hotkey, 64)
    };
    out.push_str(&format!(
        "  Companion Overlay: {overlay_display} (registered={})\n",
        yes_no(status.cope_overlay_hotkey_registered)
    ));
    out.push_str(&format_hotkey_report_line(
        "Mic Mute:",
        &cfg.mic_mute_hotkey,
        status.mic_mute_hotkey_registered,
    ));
    out.push_str(&format_hotkey_report_line(
        "Audio Profile:",
        &cfg.audio_profile_hotkey,
        status.audio_profile_hotkey_registered,
    ));
    let scrubbed = scrub_sensitive_text(&out);
    bound_system_report_utf8(&scrubbed, MAX_SYSTEM_REPORT_BYTES)
}

/// Cap `system_report.txt` to `<= max_bytes` on a valid UTF-8 and line boundary.
#[must_use]
pub fn bound_system_report_utf8(text: &str, max_bytes: usize) -> String {
    const MARKER: &str = "\n[TRUNCATED: system_report exceeded diagnostics size limit]\n";
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes <= MARKER.len() {
        let mut end = max_bytes;
        while end > 0 && !MARKER.is_char_boundary(end) {
            end -= 1;
        }
        return MARKER[..end].to_string();
    }
    let mut end = max_bytes - MARKER.len();
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = match text[..end].rfind('\n') {
        Some(nl) => &text[..nl],
        None => &text[..end],
    };
    let mut out = String::with_capacity(prefix.len() + MARKER.len());
    out.push_str(prefix);
    out.push_str(MARKER);
    out
}

/// Extra overlap read before the bounded tail window so tokens, `Authorization:` headers,
/// Basic-auth URLs, or user paths split across the exact `max_bytes` cut point are still matched
/// and scrubbed in full before capping.
const TAIL_SCRUB_OVERLAP_BYTES: usize = 4096;

/// Read at most the trailing `max_bytes` of `path` by seeking directly to the tail without
/// allocating or reading an unbounded file into memory.
///
/// Returns `(bytes, truncated_prefix)` where `truncated_prefix` is `true` when the read started
/// past byte `0` of the file.
fn read_bounded_file_tail(path: &Path, max_bytes: usize) -> Option<(Vec<u8>, bool)> {
    if max_bytes == 0 {
        return Some((Vec::new(), false));
    }
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();
    let to_read = file_len.min(max_bytes as u64) as usize;
    let truncated_prefix = file_len > to_read as u64;
    if truncated_prefix {
        file.seek(SeekFrom::Start(file_len - to_read as u64)).ok()?;
    }
    let mut buf = Vec::with_capacity(to_read);
    file.take(to_read as u64).read_to_end(&mut buf).ok()?;
    Some((buf, truncated_prefix))
}

const TRUNCATED_SINGLE_LINE_NOTICE: &[u8] =
    b"[TRUNCATED: single log line exceeded bounded tail read window]\n";

/// Unconditionally discard the partial first line on a truncated tail read.
///
/// Even when a single log line exceeds `TAIL_SCRUB_OVERLAP_BYTES` (> 4 KiB) so no `\n` appears in
/// the overlap prefix, searching across the entire read window ensures we NEVER retain an
/// unsanitized suffix whose secret/header prefix started before the seek offset. If no `\n` exists
/// anywhere in the read window, returns `Err(TRUNCATED_SINGLE_LINE_NOTICE)`.
fn discard_truncated_partial_first_line(
    bytes: &[u8],
    truncated_prefix: bool,
) -> Result<&[u8], &'static [u8]> {
    if !truncated_prefix {
        return Ok(bytes);
    }
    match bytes.iter().position(|&b| b == b'\n') {
        Some(nl) => Ok(&bytes[nl + 1..]),
        None => Err(TRUNCATED_SINGLE_LINE_NOTICE),
    }
}

/// Read at most the leading `max_bytes` of `path` without loading an unbounded file into memory.
fn read_bounded_file_head(path: &Path, max_bytes: usize) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Read the last `max_lines` lines from `%APPDATA%\Wisp\logs\wisp.log` for the
/// in-app Diagnostics log viewer (bounded disk read, always scrubbed of secrets & PII).
#[must_use]
pub fn read_recent_log_tail(max_lines: usize) -> String {
    read_recent_log_tail_from_path(&default_log_file_path(), max_lines)
}

#[must_use]
pub fn read_recent_log_tail_from_path(path: &Path, max_lines: usize) -> String {
    const VIEWER_TAIL_BYTES: usize = 256 * 1024;
    let Some((bytes, truncated_prefix)) =
        read_bounded_file_tail(path, VIEWER_TAIL_BYTES + TAIL_SCRUB_OVERLAP_BYTES)
    else {
        return "No log entries recorded yet.".to_string();
    };
    let clean_slice = match discard_truncated_partial_first_line(&bytes, truncated_prefix) {
        Ok(slice) => slice,
        Err(notice) => return String::from_utf8_lossy(notice).trim().to_string(),
    };
    let scrubbed = scrub_sensitive_text(&String::from_utf8_lossy(clean_slice));
    let lines: Vec<&str> = scrubbed.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// Read the trailing `max_bytes` of `path` using a preceding overlap window so secrets/headers
/// split across the tail boundary are scrubbed in full BEFORE capping the output to `<= max_bytes`
/// on a valid UTF-8 boundary. Any truncated partial first line (even > 4 KiB) is discarded
/// unconditionally so an unsanitized suffix can never escape.
fn read_capped_redacted_file_with_limit(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    if max_bytes == 0 {
        return Some(Vec::new());
    }
    let read_limit = max_bytes.saturating_add(TAIL_SCRUB_OVERLAP_BYTES);
    let (bytes, truncated_prefix) = read_bounded_file_tail(path, read_limit)?;
    let clean_slice = match discard_truncated_partial_first_line(&bytes, truncated_prefix) {
        Ok(slice) => slice,
        Err(notice) => {
            let cap = max_bytes.min(notice.len());
            return Some(notice[..cap].to_vec());
        }
    };
    let text = String::from_utf8_lossy(clean_slice);
    let scrubbed = scrub_sensitive_text(&text);
    if scrubbed.len() <= max_bytes {
        return Some(scrubbed.into_bytes());
    }
    let mut start = scrubbed.len() - max_bytes;
    while start < scrubbed.len() && !scrubbed.is_char_boundary(start) {
        start += 1;
    }
    Some(scrubbed.as_bytes()[start..].to_vec())
}

/// Public helper for manual bug reports: reads up to `max_bytes` from the tail of `path`,
/// running `wisp-scrub-v1` overlap-aware redaction before capping on a valid UTF-8 boundary.
#[must_use]
pub fn read_scrubbed_file_tail_bounded(path: &Path, max_bytes: usize) -> Option<String> {
    let bytes = read_capped_redacted_file_with_limit(path, max_bytes)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Public helper for manual bug reports: builds a scrubbed, valid TOML copy of `config.toml`
/// capped strictly at `max_bytes` using the exact same redaction rules as diagnostics `.zip`.
#[must_use]
pub fn build_scrubbed_config_toml_bounded(cfg: &AppConfig, max_bytes: usize) -> String {
    let cfg_text = read_bounded_file_head(&default_config_path(), max_bytes.saturating_add(4096))
        .or_else(|| toml::to_string_pretty(cfg).ok())
        .unwrap_or_default();
    let cfg_scrubbed = scrub_sensitive_text(&cfg_text);
    let bounded = truncate_config_toml_utf8_bounded(&cfg_scrubbed, max_bytes);
    String::from_utf8_lossy(&bounded).into_owned()
}

const CONFIG_TRUNCATION_MARKER: &str = "\n# [TRUNCATED: config exceeded diagnostics size limit]\n";

/// Truncate scrubbed TOML config text to `<= max_bytes` on a valid UTF-8 boundary and verify via
/// `toml::from_str` that the resulting `config-sanitized.toml` ALWAYS parses as valid TOML (even
/// when multi-line arrays, multi-line strings, or multibyte UTF-8 characters straddle the cap).
#[must_use]
pub fn truncate_config_toml_utf8_bounded(scrubbed: &str, max_bytes: usize) -> Vec<u8> {
    if scrubbed.len() <= max_bytes && toml::from_str::<toml::Value>(scrubbed).is_ok() {
        return scrubbed.as_bytes().to_vec();
    }
    if max_bytes <= CONFIG_TRUNCATION_MARKER.len() {
        let mut end = max_bytes.min(CONFIG_TRUNCATION_MARKER.len());
        while end > 0 && !CONFIG_TRUNCATION_MARKER.is_char_boundary(end) {
            end -= 1;
        }
        return CONFIG_TRUNCATION_MARKER.as_bytes()[..end].to_vec();
    }
    let budget = max_bytes - CONFIG_TRUNCATION_MARKER.len();
    let mut end = budget.min(scrubbed.len());
    while end > 0 && !scrubbed.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &scrubbed[..end];

    let mut line_ends: Vec<usize> = prefix.match_indices('\n').map(|(idx, _)| idx).collect();
    if prefix.len() == scrubbed.len() && !prefix.is_empty() {
        line_ends.push(prefix.len());
    }

    let try_cut = |cut: usize| -> Option<Vec<u8>> {
        let candidate = &prefix[..cut];
        toml::from_str::<toml::Value>(candidate).ok()?;
        let mut out = String::with_capacity(candidate.len() + CONFIG_TRUNCATION_MARKER.len());
        out.push_str(candidate);
        out.push_str(CONFIG_TRUNCATION_MARKER);
        Some(out.into_bytes())
    };

    // Fast path: walk backwards over the last 64 complete lines.
    let linear_start = line_ends.len().saturating_sub(64);
    if let Some(bytes) = line_ends[linear_start..]
        .iter()
        .rev()
        .copied()
        .find_map(try_cut)
    {
        return bytes;
    }

    // Fallback for huge multi-line arrays/strings (>64 lines): test preceding `[section]` headers.
    let mut section_cuts: Vec<usize> = Vec::new();
    for (idx, line_end) in line_ends[..linear_start].iter().copied().enumerate() {
        let line_start = if idx == 0 { 0 } else { line_ends[idx - 1] + 1 };
        let line = prefix[line_start..line_end].trim_start();
        if line.starts_with('[') && line_start > 0 {
            section_cuts.push(line_start - 1);
        }
    }
    if let Some(bytes) = section_cuts
        .iter()
        .rev()
        .take(64)
        .copied()
        .chain(line_ends[..linear_start].iter().rev().take(64).copied())
        .find_map(try_cut)
    {
        return bytes;
    }

    // Guaranteed valid TOML comment fallback (parses cleanly as an empty TOML table).
    CONFIG_TRUNCATION_MARKER.trim_start().as_bytes().to_vec()
}

fn zip_entry_overhead_bytes(name: &str) -> usize {
    // Local file header (30) + Central directory header (46) + 2 * filename bytes.
    30 + 46 + (name.len() * 2)
}

/// Export a privacy-scrubbed `.zip` diagnostics bundle with an optional sanitized scenario/run ID
/// and optional target output directory (defaults to `%APPDATA%\Wisp\diagnostics`).
///
/// Enforces a hard total archive cap (`MAX_DIAG_ZIP_BYTES`), generates unique collision-safe
/// filenames across rapid same-second exports, and writes via a unique `.tmp` file + atomic rename.
pub fn export_diagnostics_zip_with_options(
    status: &EngineStatus,
    cfg: &AppConfig,
    scenario_id: Option<&str>,
    out_dir_override: Option<&Path>,
) -> Result<PathBuf, String> {
    let out_dir = out_dir_override
        .map(Path::to_path_buf)
        .unwrap_or_else(default_diagnostics_dir);
    fs::create_dir_all(&out_dir).map_err(|e| format!("create diagnostics dir: {e}"))?;

    let resolved_scenario = resolve_diag_scenario_id(scenario_id);

    // SAFETY: `GetLocalTime` writes calendar fields into stack `SYSTEMTIME`.
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    let pid = std::process::id();
    let make_stem = |seq: u64| match resolved_scenario {
        Some(ref id) => format!(
            "wisp-diag-{id}-{:04}{:02}{:02}_{:02}{:02}{:02}_{:03}-p{pid}-{seq:04}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
        ),
        None => format!(
            "wisp-diag-{:04}{:02}{:02}_{:02}{:02}{:02}_{:03}-p{pid}-{seq:04}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
        ),
    };

    fn push_bounded_entry(
        entries: &mut Vec<(&'static str, Vec<u8>)>,
        remaining_zip_bytes: &mut usize,
        name: &'static str,
        mut data: Vec<u8>,
    ) {
        let overhead = zip_entry_overhead_bytes(name);
        if *remaining_zip_bytes <= overhead {
            return;
        }
        let max_data = *remaining_zip_bytes - overhead;
        if data.len() > max_data {
            data.truncate(max_data);
        }
        *remaining_zip_bytes = remaining_zip_bytes.saturating_sub(overhead + data.len());
        entries.push((name, data));
    }

    let mut entries: Vec<(&'static str, Vec<u8>)> = Vec::new();
    // Reserve EOCD (22 bytes) from the hard archive budget.
    let mut remaining_zip_bytes = MAX_DIAG_ZIP_BYTES.saturating_sub(22);

    // Query OS, CPU/RAM, DXGI adapters, and host classification once for both reports.
    let os = query_windows_os_info();
    let cpu = query_cpu_memory_info();
    let adapters = list_dxgi_adapters();
    let host_env = query_host_environment(&cpu, &adapters);

    push_bounded_entry(
        &mut entries,
        &mut remaining_zip_bytes,
        "system_report.txt",
        collect_full_system_report_with_snapshot(
            status,
            cfg,
            resolved_scenario.as_deref(),
            &os,
            &cpu,
            &adapters,
            host_env,
        )
        .into_bytes(),
    );
    push_bounded_entry(
        &mut entries,
        &mut remaining_zip_bytes,
        "runtime-telemetry.json",
        build_runtime_telemetry_json_with_snapshot(
            status,
            cfg,
            resolved_scenario.as_deref(),
            &os,
            &cpu,
            &adapters,
            host_env,
        )
        .into_bytes(),
    );

    let cfg_text = read_bounded_file_head(&default_config_path(), MAX_CONFIG_EMBED_BYTES + 4096)
        .or_else(|| toml::to_string_pretty(cfg).ok())
        .unwrap_or_default();
    let cfg_scrubbed = scrub_sensitive_text(&cfg_text);
    let cfg_budget = remaining_zip_bytes
        .saturating_sub(zip_entry_overhead_bytes("config-sanitized.toml"))
        .min(MAX_CONFIG_EMBED_BYTES);
    let cfg_bytes = truncate_config_toml_utf8_bounded(&cfg_scrubbed, cfg_budget);
    push_bounded_entry(
        &mut entries,
        &mut remaining_zip_bytes,
        "config-sanitized.toml",
        cfg_bytes,
    );

    // Prioritize crash.log, then active wisp.log, then rotated wisp.prev.log within total ZIP cap.
    for (entry_name, log_path) in [
        ("crash.log", default_crash_log_path()),
        ("wisp.log", default_log_file_path()),
        ("wisp.prev.log", default_logs_dir().join("wisp.prev.log")),
    ] {
        let overhead = zip_entry_overhead_bytes(entry_name);
        if remaining_zip_bytes <= overhead {
            break;
        }
        let budget = (remaining_zip_bytes - overhead).min(MAX_LOG_EMBED_BYTES);
        if let Some(log_bytes) = read_capped_redacted_file_with_limit(&log_path, budget) {
            push_bounded_entry(
                &mut entries,
                &mut remaining_zip_bytes,
                entry_name,
                log_bytes,
            );
        }
    }

    let zip_bytes = build_store_zip(&entries);
    debug_assert!(zip_bytes.len() <= MAX_DIAG_ZIP_BYTES);

    publish_zip_bytes_no_clobber(&out_dir, &make_stem, &zip_bytes, ZipPublishMode::Normal)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ZipPublishMode {
    Normal,
    #[cfg(test)]
    NoHardlinkFallback,
    #[cfg(test)]
    FailAtomicPublish,
}

/// Atomically move `src` to `dst` WITHOUT replacing an existing destination (Win32 `MoveFileExW`
/// with flags = `0`, omitting `MOVEFILE_REPLACE_EXISTING`). Works on NTFS, FAT32, exFAT, and ReFS
/// and returns `ErrorKind::AlreadyExists` if `dst` already exists — zero check-then-act race.
fn move_file_no_clobber(src: &Path, dst: &Path) -> std::io::Result<()> {
    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: Standard Win32 `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`.
    unsafe {
        MoveFileExW(
            PCWSTR(src_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVE_FILE_FLAGS(0),
        )
    }
    .map_err(|err| {
        let code = (err.code().0 as u32) & 0xFFFF;
        if code == ERROR_ALREADY_EXISTS.0 || code == ERROR_FILE_EXISTS.0 {
            std::io::Error::new(std::io::ErrorKind::AlreadyExists, err.to_string())
        } else {
            std::io::Error::other(err.to_string())
        }
    })
}

fn write_synced_unique_temp(
    out_dir: &Path,
    make_stem: &dyn Fn(u64) -> String,
    suffix: &str,
    zip_bytes: &[u8],
) -> Result<(PathBuf, u64), String> {
    let mut created_tmp: Option<(PathBuf, File, u64)> = None;
    for _ in 0..64 {
        let seq = DIAG_EXPORT_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = out_dir.join(format!("{}{suffix}", make_stem(seq)));
        match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                created_tmp = Some((tmp_path, file, seq));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("create temp zip: {err}")),
        }
    }
    let (tmp_path, mut file, first_seq) =
        created_tmp.ok_or_else(|| "unable to allocate unique diagnostics temp file".to_string())?;
    if let Err(err) = file
        .write_all(zip_bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("write temp zip: {err}"));
    }
    drop(file);
    Ok((tmp_path, first_seq))
}

/// Write `zip_bytes` into a unique `create_new` `.tmp` file (`flush` + `sync_all`) and atomically
/// publish to a collision-free `.zip` filename without EVER clobbering an existing file or exposing
/// a partially written `.zip` at the final destination.
///
/// Uses `fs::hard_link` first, then Win32 atomic no-clobber `MoveFileExW(flags=0)` (with a second
/// synced staging temp retry). If the filesystem refuses all atomic no-clobber publishes, cleans up
/// all temp files and returns an explicit error instead of writing directly to a final `.zip`.
fn publish_zip_bytes_no_clobber(
    out_dir: &Path,
    make_stem: &dyn Fn(u64) -> String,
    zip_bytes: &[u8],
    mode: ZipPublishMode,
) -> Result<PathBuf, String> {
    let (tmp_path, first_seq) = write_synced_unique_temp(out_dir, make_stem, ".tmp", zip_bytes)?;

    let mut published: Option<PathBuf> = None;
    let mut seq_candidate = first_seq;
    for attempt in 0..64 {
        if attempt > 0 {
            seq_candidate = DIAG_EXPORT_SEQ.fetch_add(1, Ordering::Relaxed);
        }
        let out_path = out_dir.join(format!("{}.zip", make_stem(seq_candidate)));
        if mode == ZipPublishMode::Normal {
            match fs::hard_link(&tmp_path, &out_path) {
                Ok(()) => {
                    let _ = fs::remove_file(&tmp_path);
                    published = Some(out_path);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => {}
            }
        }
        // No-hard-link fallback: atomic Win32 `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING`.
        let move_res = match mode {
            #[cfg(test)]
            ZipPublishMode::FailAtomicPublish => {
                Err(std::io::Error::other("injected atomic publish failure"))
            }
            _ => move_file_no_clobber(&tmp_path, &out_path),
        };
        match move_res {
            Ok(()) => {
                published = Some(out_path);
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(move_err) => {
                // Retry once via a second freshly synced staging temp; NEVER write directly to
                // `out_path` so an interrupted/crashed write can never publish a partial `.zip`.
                let stage_res =
                    write_synced_unique_temp(out_dir, make_stem, ".stage.tmp", zip_bytes);
                if let Ok((stage_tmp, _)) = stage_res {
                    let retry_move = match mode {
                        #[cfg(test)]
                        ZipPublishMode::FailAtomicPublish => Err(std::io::Error::other(
                            "injected staging atomic publish failure",
                        )),
                        _ => move_file_no_clobber(&stage_tmp, &out_path),
                    };
                    match retry_move {
                        Ok(()) => {
                            let _ = fs::remove_file(&tmp_path);
                            published = Some(out_path);
                            break;
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                            let _ = fs::remove_file(&stage_tmp);
                            continue;
                        }
                        Err(stage_err) => {
                            let _ = fs::remove_file(&stage_tmp);
                            let _ = fs::remove_file(&tmp_path);
                            return Err(format!(
                                "publish diagnostics zip failed: filesystem rejected atomic no-clobber publish ({move_err}; staging retry: {stage_err})"
                            ));
                        }
                    }
                }
                let _ = fs::remove_file(&tmp_path);
                return Err(format!(
                    "publish diagnostics zip failed: filesystem rejected atomic no-clobber publish ({move_err})"
                ));
            }
        }
    }
    published.ok_or_else(|| {
        let _ = fs::remove_file(&tmp_path);
        "unable to allocate unique diagnostics zip filename".to_string()
    })
}

/// Lifecycle-guarded single-flight background diagnostics export worker.
///
/// When `cancelled` becomes `true` (e.g. daemon/tray shutdown begins), new exports are rejected
/// immediately and any in-flight worker suppresses `on_complete` (preventing late Explorer windows
/// or toasts from firing during or after teardown).
pub fn spawn_diagnostics_export_single_flight_cancellable<F, C>(
    busy: &Arc<AtomicBool>,
    cancelled: &Arc<AtomicBool>,
    work: F,
    on_complete: C,
) -> bool
where
    F: FnOnce() -> Result<PathBuf, String> + Send + 'static,
    C: FnOnce(Result<PathBuf, String>) + Send + 'static,
{
    struct BusyResetGuard(Arc<AtomicBool>);
    impl Drop for BusyResetGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    if cancelled.load(Ordering::Acquire) {
        return false;
    }
    if busy
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }

    let busy_bg = Arc::clone(busy);
    let cancelled_bg = Arc::clone(cancelled);
    let on_complete_slot = Arc::new(std::sync::Mutex::new(Some(on_complete)));
    let on_complete_bg = Arc::clone(&on_complete_slot);
    match std::thread::Builder::new()
        .name("wisp-diag-export".to_string())
        .spawn(move || {
            let _reset = BusyResetGuard(busy_bg);
            if cancelled_bg.load(Ordering::Acquire) {
                return;
            }
            let res = work();
            if cancelled_bg.load(Ordering::Acquire) {
                return;
            }
            if let Some(cb) = on_complete_bg
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                cb(res);
            }
        }) {
        Ok(_) => true,
        Err(err) => {
            busy.store(false, Ordering::Release);
            if !cancelled.load(Ordering::Acquire)
                && let Some(cb) = on_complete_slot
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            {
                cb(Err(format!("spawn diagnostics worker: {err}")));
            }
            true
        }
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

// ── Minimal Pure-Rust PKZIP Store Writer (Zero External Dependencies) ────────────────────────

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn build_store_zip(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central_dir = Vec::new();

    for (name, data) in entries {
        let name_bytes = name.as_bytes();
        let local_offset = out.len() as u32;
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let name_len = name_bytes.len() as u16;

        // Local file header (30 bytes + name + raw data)
        out.extend_from_slice(&0x0403_4B50_u32.to_le_bytes()); // signature
        out.extend_from_slice(&20_u16.to_le_bytes()); // version needed (2.0)
        out.extend_from_slice(&0_u16.to_le_bytes()); // flags
        out.extend_from_slice(&0_u16.to_le_bytes()); // compression = STORE (0)
        out.extend_from_slice(&0_u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0_u16.to_le_bytes()); // mod date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header (46 bytes + name)
        central_dir.extend_from_slice(&0x0201_4B50_u32.to_le_bytes());
        central_dir.extend_from_slice(&20_u16.to_le_bytes()); // version made by
        central_dir.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        central_dir.extend_from_slice(&0_u16.to_le_bytes()); // flags
        central_dir.extend_from_slice(&0_u16.to_le_bytes()); // method STORE
        central_dir.extend_from_slice(&0_u16.to_le_bytes()); // mod time
        central_dir.extend_from_slice(&0_u16.to_le_bytes()); // mod date
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&name_len.to_le_bytes());
        central_dir.extend_from_slice(&0_u16.to_le_bytes()); // extra len
        central_dir.extend_from_slice(&0_u16.to_le_bytes()); // comment len
        central_dir.extend_from_slice(&0_u16.to_le_bytes()); // disk start
        central_dir.extend_from_slice(&0_u16.to_le_bytes()); // internal attrs
        central_dir.extend_from_slice(&0_u32.to_le_bytes()); // external attrs
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central_dir.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&central_dir);

    // End of Central Directory (22 bytes)
    out.extend_from_slice(&0x0605_4B50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0_u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes()); // comment len
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_and_store_zip_structure_are_valid() {
        assert_eq!(crc32_ieee(b""), 0x0000_0000);
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(
            crc32_ieee(b"The quick brown fox jumps over the lazy dog"),
            0x414F_A339
        );
        let zip = build_store_zip(&[
            ("system_report.txt", b"hello diagnostics".to_vec()),
            ("log.txt", b"line 1\nline 2\n".to_vec()),
        ]);
        assert!(zip.starts_with(b"PK\x03\x04"));
        assert!(zip.windows(4).any(|w| w == b"PK\x01\x02"));
        assert!(zip.windows(4).any(|w| w == b"PK\x05\x06"));
    }

    #[test]
    fn startup_environment_banner_contains_build_os_cpu_gpu_display_audio_and_encoders() {
        let banner = build_startup_env_banner("test-role");
        assert!(banner.contains("=== Wisp Startup Environment (test-role) ==="));
        assert!(banner.contains("Build:"));
        assert!(banner.contains(replay_core::APP_VERSION));
        assert!(banner.contains("OS:"));
        assert!(banner.contains("Windows"));
        assert!(banner.contains("CPU:"));
        assert!(banner.contains("Memory:"));
        assert!(banner.contains("GPUs & Drivers (DXGI):"));
        assert!(banner.contains("Displays:"));
        assert!(banner.contains("Default Audio (WASAPI):"));
        assert!(banner.contains("HW Encoders Ready:"));
        // Ensure zero leakage of current Windows user home directory path
        if let Some(home) = dirs::home_dir() {
            assert!(!banner.contains(&home.to_string_lossy().to_string()));
        }
    }

    #[test]
    fn compact_summary_scrubs_secrets_in_last_error() {
        let status = EngineStatus {
            last_error: Some(
                "Auth failed for dev@example.com with wisp_at_secret123 and Authorization: Bearer xyz987654321".into(),
            ),
            ..EngineStatus::default()
        };
        let summary = build_compact_summary_with_scenario(&status, &AppConfig::default(), None);
        assert!(!summary.contains("dev@example.com"));
        assert!(!summary.contains("wisp_at_secret123"));
        assert!(!summary.contains("xyz987654321"));
        assert!(summary.contains("[REDACTED_EMAIL]"));
        assert!(summary.contains("[REDACTED_WISP_ACCESS_TOKEN]"));
        assert!(summary.contains("Authorization: Bearer [REDACTED]"));
    }

    fn parse_store_zip_entries(zip: &[u8]) -> std::collections::BTreeMap<String, Vec<u8>> {
        let mut entries = std::collections::BTreeMap::new();
        let mut pos = 0_usize;
        while pos + 30 <= zip.len() && &zip[pos..pos + 4] == b"PK\x03\x04" {
            let size = u32::from_le_bytes(zip[pos + 18..pos + 22].try_into().unwrap()) as usize;
            let name_len = u16::from_le_bytes(zip[pos + 26..pos + 28].try_into().unwrap()) as usize;
            let extra_len =
                u16::from_le_bytes(zip[pos + 28..pos + 30].try_into().unwrap()) as usize;
            let name_start = pos + 30;
            let data_start = name_start + name_len + extra_len;
            let name = String::from_utf8_lossy(&zip[name_start..name_start + name_len]).to_string();
            let data = zip[data_start..data_start + size].to_vec();
            entries.insert(name, data);
            pos = data_start + size;
        }
        entries
    }

    fn sample_os() -> WindowsOsInfo {
        WindowsOsInfo {
            product_name: "Windows 11 Pro".into(),
            display_version: "24H2".into(),
            major: 10,
            minor: 0,
            build: 26100,
            ubr: Some(1742),
            arch: "x86_64",
        }
    }

    fn sample_cpu() -> CpuMemoryInfo {
        CpuMemoryInfo {
            cpu_brand: "AMD Ryzen 7 7800X3D".into(),
            physical_cores: 8,
            logical_cores: 16,
            total_ram_gib: 32.0,
            avail_ram_gib: 20.5,
            total_commit_gib: 36.0,
            avail_commit_gib: 24.0,
            memory_load_pct: 36,
        }
    }

    fn sample_hw_adapter() -> AdapterInfo {
        AdapterInfo {
            index: 0,
            name: "NVIDIA GeForce RTX 4080".into(),
            vendor_id: 0x10DE,
            device_id: 0x2704,
            dedicated_vram_mb: 16384,
            shared_system_mem_mb: 16384,
            luid: 0x1234,
            is_software: false,
            owns_target_output: true,
            driver_version: Some("32.0.15.6636".into()),
        }
    }

    #[test]
    fn classify_host_environment_distinguishes_vm_physical_and_unknown() {
        let sw_adapter = AdapterInfo {
            index: 0,
            name: "Microsoft Basic Render Driver".into(),
            vendor_id: 0x1414,
            device_id: 0x008C,
            dedicated_vram_mb: 0,
            shared_system_mem_mb: 4096,
            luid: 0,
            is_software: true,
            owns_target_output: false,
            driver_version: None,
        };
        assert_eq!(
            classify_host_environment(
                Some("EFI Development Kit II / OVMF"),
                Some("QEMU"),
                Some("Standard PC (Q35 + ICH9, 2009)"),
                "Common KVM processor",
                std::slice::from_ref(&sw_adapter),
            ),
            HostEnvironmentKind::Vm
        );
        assert_eq!(
            classify_host_environment(
                Some("Phoenix Technologies LTD"),
                Some("VMware, Inc."),
                Some("VMware Virtual Platform"),
                "Intel(R) Core(TM) i7",
                std::slice::from_ref(&sw_adapter),
            ),
            HostEnvironmentKind::Vm
        );
        assert_eq!(
            classify_host_environment(
                Some("American Megatrends Inc."),
                Some("ASUSTeK COMPUTER INC."),
                Some("ROG STRIX B650E-F"),
                "AMD Ryzen 7 7800X3D",
                &[sample_hw_adapter()],
            ),
            HostEnvironmentKind::Physical
        );
        assert_eq!(
            classify_host_environment(
                Some("To be filled by O.E.M."),
                None,
                None,
                "Unknown CPU",
                &[sw_adapter],
            ),
            HostEnvironmentKind::Unknown
        );
    }

    #[test]
    fn runtime_telemetry_redacts_secrets_paths_ids_emails_uuids_and_credentials() {
        use replay_core::{
            MixerChannelId, Vst3ParamDescriptor, Vst3SlotConfig, Vst3SlotRuntimeStatus,
        };

        let secret_token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let mut cfg = AppConfig::default();
        cfg.remote_control.enabled = true;
        cfg.remote_control.auth_token = secret_token.into();
        cfg.vst3_rack.enabled = true;
        cfg.vst3_rack
            .extra_search_dirs
            .push(PathBuf::from(r"C:\Users\AliceSecret\CustomVST3"));
        cfg.vst3_rack.slots.push(Vst3SlotConfig {
            enabled: true,
            bypassed: false,
            channel: MixerChannelId::Microphone,
            binary_path: PathBuf::from(r"C:\Users\AliceSecret\Plugins\PrivateEQ.vst3"),
            class_id_hex: "0123456789abcdef0123456789abcdef".into(),
            display_name: r"PrivateEQ C:\Users\AliceSecret\foo dev@example.com".into(),
            wet_pct: 85,
            params: Vec::new(),
        });

        let mut status = EngineStatus {
            state: EngineState::Error(
                "raw body {\"auth_token\":\"body_tok_999\",\"password\":\"hunter2\"}".into(),
            ),
            remote_control_status: RemoteControlStatus::Error {
                detail: concat!(
                    "bind failed for bob@secret.org Authorization: Bearer bearer_xyz123 ",
                    r"C:\Users\BobPrivate\wisp X-Wisp-Token: hdr_secret_44",
                )
                .into(),
            },
            vst3_slots: vec![Vst3SlotRuntimeStatus {
                slot_index: 0,
                display_name: r"PrivateEQ C:\Users\AliceSecret\foo".into(),
                channel: MixerChannelId::Microphone,
                state: Vst3SlotState::Crashed {
                    reason: concat!(
                        "crash account_id=acct_998877 a504de2a-5aac-5b1c-968a-be06b31dca02 ",
                        "wisp_at_liveSecret99 wisp_rt_refreshSecret88 ",
                        "eyJhbGciOiJFZERTQSJ9.eyJzdWIiOiJ1c3JfMSJ9.sig1234567890",
                    )
                    .into(),
                    crash_count: 2,
                },
                params: vec![Vst3ParamDescriptor {
                    id: 1,
                    title: "Gain dev@example.com".into(),
                    units: "dB".into(),
                    default_normalized: 0.5,
                    current_normalized: 0.75,
                    step_count: 0,
                }],
            }],
            last_error: Some(
                "Basic dXNlcjpwYXNz steam_id=76561198000000001 token=qs_secret_77".into(),
            ),
            ..EngineStatus::default()
        };
        status.runtime_telemetry.last_control_api_error = Some("Bearer leaked_prev_tok_55".into());

        // Unsafe/account-bearing scenario IDs MUST be dropped to None and never serialized.
        for unsafe_id in [
            r"C:\Users\AliceSecret\bad",
            "acct_998877",
            "user_123",
            "puuid_abc123",
            "steam_76561198000000001",
            "76561198000000001",
            "998877",
        ] {
            let unsafe_report = build_runtime_telemetry_report_from_snapshot(
                &status,
                &cfg,
                Some(unsafe_id),
                &sample_os(),
                &sample_cpu(),
                &[sample_hw_adapter()],
                HostEnvironmentKind::Physical,
            );
            assert_eq!(
                unsafe_report.scenario_id, None,
                "unsafe/account scenario ID `{unsafe_id}` must be rejected"
            );
            let unsafe_json = serialize_runtime_telemetry_bounded(unsafe_report);
            assert!(
                !unsafe_json.contains(unsafe_id),
                "rejected scenario ID `{unsafe_id}` leaked into JSON"
            );
        }

        // Valid scenario ID MUST be preserved cleanly.
        let report = build_runtime_telemetry_report_from_snapshot(
            &status,
            &cfg,
            Some("SC-06_win11-26100_r2"),
            &sample_os(),
            &sample_cpu(),
            &[sample_hw_adapter()],
            HostEnvironmentKind::Physical,
        );
        let json = serialize_runtime_telemetry_bounded(report);
        assert!(json.len() <= MAX_RUNTIME_TELEMETRY_BYTES);
        let parsed: RuntimeTelemetryReport =
            serde_json::from_str(&json).expect("runtime-telemetry.json must parse as valid JSON");
        assert_eq!(parsed.schema_version, RUNTIME_TELEMETRY_SCHEMA_VERSION);
        assert_eq!(parsed.redaction_marker, RUNTIME_TELEMETRY_REDACTION_MARKER);
        assert_eq!(parsed.scenario_id.as_deref(), Some("SC-06_win11-26100_r2"));
        assert_eq!(parsed.host_environment, HostEnvironmentKind::Physical);

        for forbidden in [
            secret_token,
            "AliceSecret",
            "BobPrivate",
            "PrivateEQ.vst3",
            "CustomVST3",
            "dev@example.com",
            "bob@secret.org",
            "bearer_xyz123",
            "hdr_secret_44",
            "acct_998877",
            "a504de2a-5aac-5b1c-968a-be06b31dca02",
            "wisp_at_liveSecret99",
            "wisp_rt_refreshSecret88",
            "eyJhbGciOiJFZERTQSJ9",
            "dXNlcjpwYXNz",
            "76561198000000001",
            "qs_secret_77",
            "body_tok_999",
            "hunter2",
            "leaked_prev_tok_55",
        ] {
            assert!(
                !json.contains(forbidden),
                "secret/PII `{forbidden}` leaked into runtime-telemetry.json:\n{json}"
            );
        }
    }

    #[test]
    fn runtime_telemetry_valid_when_all_optional_subsystems_disabled() {
        let mut cfg = AppConfig::default();
        cfg.remote_control.enabled = false;
        cfg.vst3_rack.enabled = false;
        cfg.vst3_rack.slots.clear();
        cfg.audio_track_mode = AudioTrackMode::SingleTrack;
        cfg.mic_mode = replay_core::MicInputMode::Off;

        let status = EngineStatus::default();
        let report = build_runtime_telemetry_report_from_snapshot(
            &status,
            &cfg,
            None,
            &sample_os(),
            &sample_cpu(),
            &[],
            HostEnvironmentKind::Unknown,
        );
        let json = serialize_runtime_telemetry_bounded(report);
        let parsed: RuntimeTelemetryReport = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.schema_version, RUNTIME_TELEMETRY_SCHEMA_VERSION);
        assert!(!parsed.truncated);
        assert!(!parsed.control_api.enabled);
        assert_eq!(parsed.control_api.status, "disabled");
        assert!(!parsed.vst3.enabled);
        assert!(parsed.vst3.slots.is_empty());
        assert!(!parsed.audio_loopback.seven_track_enabled);
        assert!(!parsed.pipeline.mic_enabled);
        assert!(!parsed.pipeline.performance.direct_bgra_active);
        assert_eq!(parsed.pipeline.performance.frame_step_samples, 0);
        assert_eq!(parsed.last_error, None);
    }

    #[test]
    fn runtime_telemetry_exports_pipeline_performance_counters() {
        let mut status = EngineStatus::default();
        status.runtime_telemetry.backend.platform = "windows".into();
        status.runtime_telemetry.backend.capture_backend = "windows_graphics_capture".into();
        status.runtime_telemetry.backend.graphics_api = "d3d11".into();
        status.runtime_telemetry.backend.encoder_backend = "direct_nvenc".into();
        status.runtime_telemetry.backend.capture_format = "bgra8".into();
        status.runtime_telemetry.backend.encode_format = "nv12".into();
        status.runtime_telemetry.backend.direct_texture_input = true;
        status.runtime_telemetry.backend.target_output_match = true;
        status.runtime_telemetry.backend.selected_gpu_vendor_id = 0x10DE;
        status.runtime_telemetry.backend.selected_gpu_device_id = 0x2684;
        status.runtime_telemetry.performance.direct_bgra_active = true;
        status.runtime_telemetry.performance.capture_avg_fps = 143.5;
        status.runtime_telemetry.performance.capture_interval_p95_ms = 8.4;
        status.runtime_telemetry.performance.frame_step_samples = 128;
        status.runtime_telemetry.performance.frame_step_p99_us = 2_400;
        status.runtime_telemetry.performance.conversion_samples = 0;
        status.runtime_telemetry.performance.encoder_p99_us = 1_100;

        let report = build_runtime_telemetry_report_from_snapshot(
            &status,
            &AppConfig::default(),
            Some("SC-08_pipeline-perf"),
            &sample_os(),
            &sample_cpu(),
            &[sample_hw_adapter()],
            HostEnvironmentKind::Physical,
        );
        let parsed: RuntimeTelemetryReport =
            serde_json::from_str(&serialize_runtime_telemetry_bounded(report)).unwrap();
        assert_eq!(parsed.backend.platform, "windows");
        assert_eq!(parsed.backend.capture_backend, "windows_graphics_capture");
        assert_eq!(parsed.backend.graphics_api, "d3d11");
        assert_eq!(parsed.backend.encoder_backend, "direct_nvenc");
        assert_eq!(parsed.backend.capture_format, "bgra8");
        assert_eq!(parsed.backend.encode_format, "nv12");
        assert!(parsed.backend.direct_texture_input);
        assert!(parsed.backend.target_output_match);
        assert_eq!(parsed.backend.selected_gpu_vendor_id, 0x10DE);
        assert_eq!(parsed.backend.selected_gpu_device_id, 0x2684);
        assert!(parsed.pipeline.performance.direct_bgra_active);
        assert_eq!(parsed.pipeline.performance.capture_avg_fps, 143.5);
        assert_eq!(parsed.pipeline.performance.capture_interval_p95_ms, 8.4);
        assert_eq!(parsed.pipeline.performance.frame_step_samples, 128);
        assert_eq!(parsed.pipeline.performance.frame_step_p99_us, 2_400);
        assert_eq!(parsed.pipeline.performance.conversion_samples, 0);
        assert_eq!(parsed.pipeline.performance.encoder_p99_us, 1_100);
    }

    #[test]
    fn runtime_telemetry_stays_bounded_under_repeated_errors_and_queue_saturation() {
        use replay_core::{MixerChannelId, Vst3ParamDescriptor, Vst3SlotRuntimeStatus};

        let mut cfg = AppConfig::default();
        cfg.vst3_rack.enabled = true;
        let huge_error = "repeated_err_segment ".repeat(6_000);
        let mut status = EngineStatus {
            last_error: Some(huge_error.clone()),
            vst3_slots: (0..MAX_VST3_SLOTS)
                .map(|slot_index| Vst3SlotRuntimeStatus {
                    slot_index,
                    display_name: "StressPlugin".into(),
                    channel: MixerChannelId::Microphone,
                    state: Vst3SlotState::Crashed {
                        reason: huge_error.clone(),
                        crash_count: 99,
                    },
                    params: (0..200)
                        .map(|id| Vst3ParamDescriptor {
                            id,
                            title: format!("Param_{id}_extra_long_title"),
                            units: "%".into(),
                            default_normalized: 0.5,
                            current_normalized: 0.5,
                            step_count: 0,
                        })
                        .collect(),
                })
                .collect(),
            ..EngineStatus::default()
        };
        status.runtime_telemetry.engine_queue_saturated = 10_000;
        status.runtime_telemetry.remote_action_backpressure = 9_500;
        status.runtime_telemetry.loopback_dropped_packets = 4_200;
        status.runtime_telemetry.loopback_invalidations = 14;
        status.runtime_telemetry.loopback_discontinuities = 55;
        status.runtime_telemetry.loopback_device_swaps_recovered = 12;
        status.runtime_telemetry.loopback_restarts_recovered = 4;
        status.runtime_telemetry.aac_alignment_pad_frames = 3_000;
        status.runtime_telemetry.aac_alignment_recovery_events = 18;
        status.runtime_telemetry.aac_alignment_max_drift_ms = 9.82;

        let report = build_runtime_telemetry_report_from_snapshot(
            &status,
            &cfg,
            Some("SC-07_saturation-stress"),
            &sample_os(),
            &sample_cpu(),
            &[sample_hw_adapter()],
            HostEnvironmentKind::Vm,
        );
        let json = serialize_runtime_telemetry_bounded(report);
        assert!(
            json.len() <= MAX_RUNTIME_TELEMETRY_BYTES,
            "runtime-telemetry.json exceeded cap: {} > {}",
            json.len(),
            MAX_RUNTIME_TELEMETRY_BYTES
        );
        let parsed: RuntimeTelemetryReport = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.engine_queue.saturated_drops, 10_000);
        assert_eq!(parsed.engine_queue.remote_backpressure_count, 9_500);
        assert_eq!(parsed.audio_loopback.dropped_packets, 4_200);
        assert_eq!(parsed.audio_loopback.invalidation_count, 14);
        assert_eq!(parsed.audio_loopback.discontinuities, 55);
        assert_eq!(parsed.audio_loopback.device_swaps_recovered, 12);
        assert_eq!(parsed.audio_loopback.restarts_recovered, 4);
        assert_eq!(parsed.audio_loopback.aac_alignment_pad_frames, 3_000);
        assert_eq!(parsed.audio_loopback.aac_alignment_recovery_events, 18);
        assert!((parsed.audio_loopback.aac_alignment_max_drift_ms - 9.82).abs() < 0.01);
        for slot in &parsed.vst3.slots {
            assert!(slot.params.len() <= MAX_TELEMETRY_VST3_PARAMS);
            assert_eq!(slot.params_total, 200);
        }
    }

    #[test]
    fn export_diagnostics_zip_embeds_telemetry_and_never_blocks_on_saturated_queue() {
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        let (tx, _rx) = mpsc::sync_channel::<replay_core::EngineCommand>(2);
        let mut cfg = AppConfig::default();
        cfg.remote_control.auth_token =
            "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210".into();
        let handle = replay_core::EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(cfg.clone())),
        );
        handle
            .set_diag_scenario_id(Some("SC-04_vm-test_r1"))
            .unwrap();

        // Saturate the bounded engine queue completely (2 queued, 8 rejected).
        for _ in 0..10 {
            let _ = handle.send(replay_core::EngineCommand::ReloadVst3);
        }
        assert_eq!(handle.queue_saturated_count(), 8);

        let tmp = std::env::temp_dir().join(format!("wisp_diag_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);

        // Diagnostics collection MUST never block on a saturated queue or delay shutdown.
        let t0 = Instant::now();
        let st = handle.status();
        let scenario = handle.diag_scenario_id();
        let zip_path =
            export_diagnostics_zip_with_options(&st, &cfg, scenario.as_deref(), Some(&tmp))
                .expect("export_diagnostics_zip_with_options must succeed");
        handle
            .send(replay_core::EngineCommand::Shutdown)
            .expect("shutdown must still preempt immediately after diagnostics export");
        assert!(handle.is_shutdown_requested());
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "diagnostics export + shutdown must stay responsive ({:?})",
            t0.elapsed()
        );

        let zip_bytes = fs::read(&zip_path).expect("read exported diagnostics zip");
        let entries = parse_store_zip_entries(&zip_bytes);
        assert!(entries.contains_key("system_report.txt"));
        assert!(entries.contains_key("runtime-telemetry.json"));
        assert!(entries.contains_key("config-sanitized.toml"));

        let sys_txt = String::from_utf8_lossy(&entries["system_report.txt"]);
        assert!(sys_txt.contains("Scenario ID: SC-04_vm-test_r1"));

        let rt_bytes = &entries["runtime-telemetry.json"];
        assert!(rt_bytes.len() <= MAX_RUNTIME_TELEMETRY_BYTES);
        let rt_str = String::from_utf8_lossy(rt_bytes);
        assert!(!rt_str.contains(&cfg.remote_control.auth_token));
        let rt: RuntimeTelemetryReport =
            serde_json::from_str(&rt_str).expect("embedded runtime-telemetry.json must be valid");
        assert_eq!(rt.schema_version, RUNTIME_TELEMETRY_SCHEMA_VERSION);
        assert_eq!(rt.redaction_marker, RUNTIME_TELEMETRY_REDACTION_MARKER);
        assert_eq!(rt.scenario_id.as_deref(), Some("SC-04_vm-test_r1"));
        assert_eq!(rt.engine_queue.saturated_drops, 8);

        let cfg_txt = String::from_utf8_lossy(&entries["config-sanitized.toml"]);
        assert!(!cfg_txt.contains(&cfg.remote_control.auth_token));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn single_flight_export_worker_keeps_ui_ipc_and_shutdown_responsive_while_in_flight() {
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::{Duration, Instant};

        let (tx, _rx) = mpsc::sync_channel::<replay_core::EngineCommand>(2);
        let handle = replay_core::EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );

        let busy = Arc::new(AtomicBool::new(false));
        let never_cancelled = Arc::new(AtomicBool::new(false));
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (done_tx, done_rx) = mpsc::sync_channel::<Result<PathBuf, String>>(1);

        let t_spawn = Instant::now();
        let started = spawn_diagnostics_export_single_flight_cancellable(
            &busy,
            &never_cancelled,
            move || {
                let _ = entered_tx.send(());
                // Hold the worker parked mid-export until the caller finishes UI/IPC/shutdown ops.
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Ok(PathBuf::from("wisp-diag-async-test.zip"))
            },
            move |res| {
                let _ = done_tx.send(res);
            },
        );
        assert!(started);
        assert!(
            t_spawn.elapsed() < Duration::from_millis(100),
            "triggering background export must return immediately ({:?})",
            t_spawn.elapsed()
        );
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker thread must enter export task");

        // While the export worker is actively parked mid-collection:
        // 1. A duplicate click is rejected cleanly (single-flight bounded worker).
        assert!(!spawn_diagnostics_export_single_flight_cancellable(
            &busy,
            &never_cancelled,
            || Ok(PathBuf::from("duplicate.zip")),
            |_| {},
        ));

        // 2. UI status/config reads, queue commands, and out-of-band shutdown all remain instant.
        let t_ui = Instant::now();
        let _st = handle.status();
        let _cfg = handle.config();
        handle.send(replay_core::EngineCommand::ReloadVst3).unwrap();
        handle.send(replay_core::EngineCommand::ReloadVst3).unwrap();
        assert!(handle.send(replay_core::EngineCommand::ReloadVst3).is_err());
        handle.send(replay_core::EngineCommand::Shutdown).unwrap();
        assert!(handle.is_shutdown_requested());
        assert!(
            t_ui.elapsed() < Duration::from_millis(100),
            "UI/IPC/shutdown operations must never block while diagnostics export is in flight ({:?})",
            t_ui.elapsed()
        );

        // 3. Release worker and confirm completion + busy flag reset for subsequent exports.
        release_tx.send(()).unwrap();
        let res = done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker must deliver completion result");
        assert_eq!(res.unwrap(), PathBuf::from("wisp-diag-async-test.zip"));

        // Wait briefly for BusyResetGuard drop, then confirm another export can start.
        let deadline = Instant::now() + Duration::from_secs(1);
        while busy.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!busy.load(Ordering::Acquire));
    }

    #[test]
    fn runtime_telemetry_serializer_enforces_hard_cap_even_with_oversized_metadata() {
        let mut report = build_runtime_telemetry_report_from_snapshot(
            &EngineStatus::default(),
            &AppConfig::default(),
            Some("SC-07_oversized-meta"),
            &sample_os(),
            &sample_cpu(),
            &[sample_hw_adapter()],
            HostEnvironmentKind::Physical,
        );
        // Force even fallback-2 fields (build/OS/CPU) far past MAX_RUNTIME_TELEMETRY_BYTES.
        report.build.version = "v".repeat(MAX_RUNTIME_TELEMETRY_BYTES);
        report.os.product_name = "W".repeat(MAX_RUNTIME_TELEMETRY_BYTES);
        report.hardware.cpu_brand = "C".repeat(MAX_RUNTIME_TELEMETRY_BYTES);

        let json = serialize_runtime_telemetry_bounded(report);
        assert!(
            json.len() <= MAX_RUNTIME_TELEMETRY_BYTES,
            "final fallback must stay <= MAX_RUNTIME_TELEMETRY_BYTES ({} > {})",
            json.len(),
            MAX_RUNTIME_TELEMETRY_BYTES
        );
        let parsed: serde_json::Value =
            serde_json::from_str(&json).expect("minimal truncated telemetry must be valid JSON");
        assert_eq!(parsed["schema_version"], RUNTIME_TELEMETRY_SCHEMA_VERSION);
        assert_eq!(
            parsed["redaction_marker"],
            RUNTIME_TELEMETRY_REDACTION_MARKER
        );
        assert_eq!(parsed["truncated"], true);
        assert_eq!(parsed["scenario_id"], "SC-07_oversized-meta");
    }

    #[test]
    fn truncate_config_toml_preserves_valid_utf8_and_toml_on_multibyte_boundary() {
        let mut toml_text = String::from("[general]\nversion = 1\n");
        for i in 0..40 {
            toml_text.push_str(&format!("label_{i:02} = \"日本語テスト🎮_{i:02}\"\n"));
        }
        // Choose a byte limit that lands right inside multibyte UTF-8 characters.
        let cap = 260;
        let out = truncate_config_toml_utf8_bounded(&toml_text, cap);
        assert!(
            out.len() <= cap,
            "truncated config exceeded cap: {} > {}",
            out.len(),
            cap
        );
        let text = std::str::from_utf8(&out).expect("truncated config MUST be valid UTF-8");
        assert!(
            text.contains("[TRUNCATED: config exceeded diagnostics size limit]"),
            "truncated config must include explicit truncation marker"
        );
        let parsed: toml::Value =
            toml::from_str(text).expect("truncated config MUST remain valid parseable TOML");
        assert_eq!(parsed["general"]["version"].as_integer(), Some(1));
    }

    #[test]
    fn bounded_tail_reader_caps_oversized_log_and_scrubs_secrets() {
        let tmp = std::env::temp_dir().join(format!("wisp_tail_read_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let log_path = tmp.join("huge.log");

        // Write a >32 KiB log with secrets near the tail, then read with a 4 KiB cap.
        let mut content = String::new();
        for i in 0..600 {
            content.push_str(&format!(
                "INFO seq={i:04} filler=xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n"
            ));
        }
        content.push_str(
            r"ERROR final_tail C:\Users\AliceTail\wisp wisp_at_tailSecret99 dev@tail.org",
        );
        content.push('\n');
        fs::write(&log_path, content.as_bytes()).unwrap();
        assert!(fs::metadata(&log_path).unwrap().len() > 32 * 1024);

        let limit = 4096_usize;
        let embedded = read_capped_redacted_file_with_limit(&log_path, limit)
            .expect("bounded tail read must succeed");
        assert!(
            embedded.len() <= limit,
            "embedded log tail exceeded limit: {} > {}",
            embedded.len(),
            limit
        );
        let txt = std::str::from_utf8(&embedded).expect("embedded tail must be valid UTF-8");
        assert!(txt.contains("final_tail"));
        assert!(!txt.contains("seq=0000"));
        assert!(!txt.contains("AliceTail"));
        assert!(!txt.contains("wisp_at_tailSecret99"));
        assert!(!txt.contains("dev@tail.org"));

        let tail_view = read_recent_log_tail_from_path(&log_path, 5);
        assert!(tail_view.contains("final_tail"));
        assert!(!tail_view.contains("AliceTail"));
        assert!(!tail_view.contains("wisp_at_tailSecret99"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn vst3_display_name_and_errors_strip_cross_drive_unc_and_posix_paths() {
        use replay_core::{MixerChannelId, Vst3SlotConfig, Vst3SlotRuntimeStatus};

        assert_eq!(
            sanitize_vst3_display_name(r"D:\SecretStudio\ClientA\PrivateEQ.vst3"),
            "PrivateEQ"
        );
        assert_eq!(
            sanitize_vst3_display_name("E:/AudioVault/Custom/VocalComp.dll"),
            "VocalComp"
        );
        assert_eq!(
            sanitize_vst3_display_name(r"\\nas01\private\vst\BrickwallLim.vst3"),
            "BrickwallLim"
        );
        assert_eq!(
            sanitize_vst3_display_name("/opt/private/vst/NoiseGate.vst3"),
            "NoiseGate"
        );

        let mut cfg = AppConfig::default();
        cfg.vst3_rack.enabled = true;
        cfg.vst3_rack.slots.push(Vst3SlotConfig {
            enabled: true,
            bypassed: false,
            channel: MixerChannelId::Microphone,
            binary_path: PathBuf::from(r"D:\SecretStudio\ClientA\PrivateEQ.vst3"),
            class_id_hex: String::new(),
            display_name: r"D:\SecretStudio\ClientA\PrivateEQ.vst3".into(),
            wet_pct: 100,
            params: Vec::new(),
        });
        let status = EngineStatus {
            vst3_slots: vec![Vst3SlotRuntimeStatus {
                slot_index: 0,
                display_name: r"D:\SecretStudio\ClientA\PrivateEQ.vst3".into(),
                channel: MixerChannelId::Microphone,
                state: Vst3SlotState::LoadError {
                    reason: r"LoadLibrary failed on \\nas01\private\vst\BrickwallLim.vst3 and E:/AudioVault/bad.dll".into(),
                },
                params: Vec::new(),
            }],
            ..EngineStatus::default()
        };
        let report = build_runtime_telemetry_report_from_snapshot(
            &status,
            &cfg,
            Some("SC-08_path-strip"),
            &sample_os(),
            &sample_cpu(),
            &[sample_hw_adapter()],
            HostEnvironmentKind::Physical,
        );
        let json = serialize_runtime_telemetry_bounded(report);
        for leaked in [
            r"D:\",
            "SecretStudio",
            "ClientA",
            "nas01",
            "AudioVault",
            "PrivateEQ.vst3",
            "BrickwallLim.vst3",
            "bad.dll",
        ] {
            assert!(
                !json.contains(leaked),
                "filesystem path component `{leaked}` leaked into runtime-telemetry.json:\n{json}"
            );
        }
        assert!(json.contains("\"PrivateEQ\""));
    }

    #[test]
    fn truncate_config_toml_remains_valid_toml_across_multiline_arrays_and_strings() {
        let mut array_toml =
            String::from("[general]\nversion = 2\n\n[vst3_rack]\nextra_search_dirs = [\n");
        for i in 0..80 {
            array_toml.push_str(&format!("  \"entry_{i:02}_日本語\",\n"));
        }
        array_toml.push_str("]\n");

        let cap = 340;
        let out_arr = truncate_config_toml_utf8_bounded(&array_toml, cap);
        assert!(out_arr.len() <= cap);
        let text_arr = std::str::from_utf8(&out_arr).expect("valid UTF-8");
        assert!(text_arr.contains("[TRUNCATED:"));
        let parsed_arr: toml::Value =
            toml::from_str(text_arr).expect("truncated multi-line array config MUST be valid TOML");
        assert_eq!(parsed_arr["general"]["version"].as_integer(), Some(2));

        let mut ml_str_toml = String::from("[general]\nkeep = true\ndesc = \"\"\"\n");
        for i in 0..40 {
            ml_str_toml.push_str(&format!("line {i:02} 日本語テキスト\n"));
        }
        ml_str_toml.push_str("\"\"\"\n");
        let out_str = truncate_config_toml_utf8_bounded(&ml_str_toml, 220);
        assert!(out_str.len() <= 220);
        let text_str = std::str::from_utf8(&out_str).expect("valid UTF-8");
        assert!(text_str.contains("[TRUNCATED:"));
        let parsed_str: toml::Value = toml::from_str(text_str)
            .expect("truncated multi-line string config MUST be valid TOML");
        assert_eq!(parsed_str["general"]["keep"].as_bool(), Some(true));
    }

    #[test]
    fn system_report_bound_and_same_second_atomic_zip_exports_are_unique() {
        let huge_report = "line_日本語_1234567890\n".repeat(12_000);
        let bounded = bound_system_report_utf8(&huge_report, MAX_SYSTEM_REPORT_BYTES);
        assert!(bounded.len() <= MAX_SYSTEM_REPORT_BYTES);
        assert!(bounded.contains("[TRUNCATED: system_report"));

        let tmp = std::env::temp_dir().join(format!("wisp_zip_unique_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let status = EngineStatus::default();
        let cfg = AppConfig::default();

        let p1 = export_diagnostics_zip_with_options(&status, &cfg, Some("SC-01"), Some(&tmp))
            .expect("first export");
        let p2 = export_diagnostics_zip_with_options(&status, &cfg, Some("SC-01"), Some(&tmp))
            .expect("second export");
        assert_ne!(
            p1, p2,
            "rapid same-second exports must get unique filenames"
        );
        assert!(p1.exists() && p2.exists());
        assert!(fs::metadata(&p1).unwrap().len() as usize <= MAX_DIAG_ZIP_BYTES);
        assert!(fs::metadata(&p2).unwrap().len() as usize <= MAX_DIAG_ZIP_BYTES);

        // Ensure zero `.tmp` leftovers remain after atomic publish.
        for entry in fs::read_dir(&tmp).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with(".tmp"), "leftover temp file found: {name}");
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bounded_tail_reader_scrubs_secrets_split_across_tail_boundary() {
        let tmp = std::env::temp_dir().join(format!("wisp_tail_boundary_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let cases: &[(&str, &str, &str)] = &[
            (
                "bearer_split.log",
                "INFO req Authorization: Bearer tok_boundary_secret_value_999999\n",
                "boundary_secret_value_999999",
            ),
            (
                "basic_url_split.log",
                "WARN url=https://alice_user:super_secret_pw_888@api.example.com/v1\n",
                "super_secret_pw_888",
            ),
            (
                "user_path_split.log",
                "INFO path=C:\\Users\\BoundarySecretUser\\AppData\\Roaming\\Wisp\\config.toml\n",
                "BoundarySecretUser",
            ),
        ];

        for &(fname, secret_line, forbidden_suffix) in cases {
            let path = tmp.join(fname);
            let mut content = String::new();
            // Pad well beyond TAIL_SCRUB_OVERLAP_BYTES so `truncated_prefix == true`.
            for i in 0..200 {
                content.push_str(&format!(
                    "INFO prefix_line_{i:04}_padding_0123456789abcdef\n"
                ));
            }
            content.push_str(secret_line);
            let tail_padding = "INFO safe_trailing_log_line_0123456789\n".repeat(4);
            content.push_str(&tail_padding);
            fs::write(&path, &content).unwrap();

            // Place the exact `max_bytes` tail cut right in the middle of `secret_line` so that
            // without an overlap read the prefix (`Authorization: Bearer ` / `https://` /
            // `C:\Users\`) would be missing and `forbidden_suffix` would escape unsanitized.
            let max_bytes = tail_padding.len() + forbidden_suffix.len() + 6;
            let redacted =
                read_capped_redacted_file_with_limit(&path, max_bytes).expect("tail read succeeds");
            assert!(
                redacted.len() <= max_bytes,
                "{fname}: redacted len {} > max_bytes {max_bytes}",
                redacted.len()
            );
            let text = std::str::from_utf8(&redacted).expect("valid UTF-8");
            assert!(
                !text.contains(forbidden_suffix),
                "{fname}: secret suffix `{forbidden_suffix}` leaked across tail boundary:\n{text}"
            );
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn concurrent_same_second_zip_exports_never_overwrite_or_corrupt() {
        let tmp = std::env::temp_dir().join(format!("wisp_concurrent_zip_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        const WORKERS: usize = 6;
        let barrier = Arc::new(std::sync::Barrier::new(WORKERS));
        let mut handles = Vec::with_capacity(WORKERS);
        for _ in 0..WORKERS {
            let b = Arc::clone(&barrier);
            let dir = tmp.clone();
            handles.push(std::thread::spawn(move || {
                let status = EngineStatus::default();
                let cfg = AppConfig::default();
                b.wait();
                export_diagnostics_zip_with_options(&status, &cfg, Some("SC-02"), Some(&dir))
            }));
        }

        let mut paths = std::collections::HashSet::new();
        for h in handles {
            let path = h
                .join()
                .expect("worker thread panicked")
                .expect("concurrent export must succeed");
            assert!(path.exists(), "exported zip missing: {}", path.display());
            let bytes = fs::read(&path).expect("read exported zip");
            assert!(bytes.len() <= MAX_DIAG_ZIP_BYTES);
            assert!(
                bytes.starts_with(b"PK\x03\x04"),
                "exported zip corrupted: {}",
                path.display()
            );
            assert!(
                bytes.windows(4).any(|w| w == b"PK\x05\x06"),
                "exported zip missing EOCD: {}",
                path.display()
            );
            assert!(
                paths.insert(path.clone()),
                "concurrent exports collided on same filename: {}",
                path.display()
            );
        }
        assert_eq!(paths.len(), WORKERS);

        for entry in fs::read_dir(&tmp).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with(".tmp"), "leftover temp file found: {name}");
        }

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cancellable_export_worker_suppresses_late_completion_callback_after_teardown() {
        let busy = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let callback_invoked = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let cb_flag = Arc::clone(&callback_invoked);
        let launched = spawn_diagnostics_export_single_flight_cancellable(
            &busy,
            &cancelled,
            move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                Ok(PathBuf::from("late_bundle.zip"))
            },
            move |_| {
                cb_flag.store(true, Ordering::Release);
            },
        );
        assert!(launched);
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("worker started");

        // Simulate daemon/tray teardown while the worker is still in flight.
        cancelled.store(true, Ordering::Release);
        let _ = release_tx.send(());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while busy.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            !busy.load(Ordering::Acquire),
            "busy flag must clear on exit"
        );
        assert!(
            !callback_invoked.load(Ordering::Acquire),
            "late completion callback (Explorer/toast) MUST be suppressed after teardown"
        );

        // Further launches after shutdown must be rejected immediately.
        let cb_flag2 = Arc::clone(&callback_invoked);
        assert!(!spawn_diagnostics_export_single_flight_cancellable(
            &busy,
            &cancelled,
            || Ok(PathBuf::from("never.zip")),
            move |_| cb_flag2.store(true, Ordering::Release),
        ));
        assert!(!callback_invoked.load(Ordering::Acquire));
    }

    #[test]
    fn bounded_tail_reader_discards_over_4kib_single_line_secret_split() {
        let tmp =
            std::env::temp_dir().join(format!("wisp_over4k_tail_split_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Case 1: >6 KiB single-line secret followed by a safe trailing line.
        // Without unconditional partial-first-line discard, the 4 KiB overlap has no `\n`,
        // leaving `OVER4K_SECRET_SUFFIX_777` unsanitized because `Authorization: Bearer ` sat
        // before the seek offset.
        let p_with_trailing = tmp.join("over4k_with_trailing.log");
        let huge_secret_line = format!(
            "INFO Authorization: Bearer {}OVER4K_SECRET_SUFFIX_777\n",
            "x".repeat(6144)
        );
        let safe_tail = "INFO safe_line_after_huge_secret\n";
        fs::write(&p_with_trailing, format!("{huge_secret_line}{safe_tail}")).unwrap();

        let out1 = read_capped_redacted_file_with_limit(&p_with_trailing, 256)
            .expect("read with trailing safe line");
        assert!(out1.len() <= 256);
        let text1 = std::str::from_utf8(&out1).expect("valid UTF-8");
        assert!(
            !text1.contains("OVER4K_SECRET_SUFFIX_777"),
            "unsanitized >4 KiB single-line secret suffix leaked:\n{text1}"
        );
        assert!(text1.contains("safe_line_after_huge_secret"));

        // Case 2: >8 KiB single-line secret with ZERO newlines anywhere in the file.
        let p_no_newline = tmp.join("over4k_no_newline.log");
        let huge_no_nl = format!(
            "Authorization: Bearer {}NO_NEWLINE_SECRET_TAIL_999",
            "y".repeat(8192)
        );
        fs::write(&p_no_newline, &huge_no_nl).unwrap();

        let out2 = read_capped_redacted_file_with_limit(&p_no_newline, 256)
            .expect("read no-newline huge line");
        assert!(out2.len() <= 256);
        let text2 = std::str::from_utf8(&out2).expect("valid UTF-8");
        assert!(
            !text2.contains("NO_NEWLINE_SECRET_TAIL_999"),
            "unsanitized no-newline >4 KiB secret suffix leaked:\n{text2}"
        );
        assert!(text2.contains("[TRUNCATED:"));

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn report_field_sanitizer_caps_oversized_virtual_endpoints_adapters_and_hotkeys() {
        let huge_endpoint = format!(
            r"Virtual Cable D:\SecretStudio\ClientX\drv.dll Authorization: Bearer tok_ep_99 {}",
            "E".repeat(64 * 1024)
        );
        // Opt-in raw mode still caps and scrubs secrets/paths before formatting.
        let ep_line =
            format_audio_endpoint_report_line_with_privacy("playback", &huge_endpoint, true, true);
        assert!(
            ep_line.len() <= MAX_TELEMETRY_NAME_CHARS + 32,
            "endpoint line was not capped before formatting: {} bytes",
            ep_line.len()
        );
        for leaked in ["SecretStudio", "ClientX", "tok_ep_99"] {
            assert!(
                !ep_line.contains(leaked),
                "endpoint line leaked `{leaked}`: {ep_line}"
            );
        }
        assert!(ep_line.contains("..."));

        // Default privacy mode masks user-defined endpoint & display names to stable class+hash aliases.
        let personal_ep = format_audio_endpoint_report_line_with_privacy(
            "playback",
            "Alice Smith's Bedroom AirPods Pro",
            true,
            false,
        );
        assert!(
            !personal_ep.contains("Alice")
                && !personal_ep.contains("Bedroom")
                && !personal_ep.contains("AirPods"),
            "default diagnostics must mask personal endpoint labels: {personal_ep}"
        );
        assert!(personal_ep.contains("playback#"));
        assert!(personal_ep.contains("(Default)"));
        assert_eq!(
            format_privacy_safe_device_label(
                "playback",
                "Alice Smith's Bedroom AirPods Pro",
                false
            ),
            format_privacy_safe_device_label(
                "playback",
                "alice smith's bedroom airpods pro",
                false
            ),
            "masked alias must be stable across runs"
        );
        assert_eq!(
            format_privacy_safe_device_label("display", r"\\.\DISPLAY1", false),
            "DISPLAY1",
            "anonymous Win32 display IDs should stay human-readable"
        );
        let personal_disp =
            format_privacy_safe_device_label("display", "John's Office OLED Monitor", false);
        assert!(personal_disp.starts_with("display#") && !personal_disp.contains("John"));

        let fake_adapter = AdapterInfo {
            index: 0,
            name: format!(r"\\nas01\private\GpuDriver.sys {}", "G".repeat(32 * 1024)),
            vendor_id: 0x10DE,
            device_id: 0x2684,
            dedicated_vram_mb: 16384,
            shared_system_mem_mb: 16384,
            luid: 0x1234,
            is_software: false,
            owns_target_output: true,
            driver_version: Some(format!(
                "32.0.15.6094 wisp_at_drvSecret {}",
                "D".repeat(16 * 1024)
            )),
        };
        let adapter_line = format_adapter_line(&fake_adapter);
        assert!(
            adapter_line.len() <= MAX_TELEMETRY_NAME_CHARS + 192,
            "adapter line was not capped before formatting: {} bytes",
            adapter_line.len()
        );
        assert!(!adapter_line.contains("nas01"));
        assert!(!adapter_line.contains("wisp_at_drvSecret"));

        let huge_hotkey = format!(
            "Ctrl+Alt+F9\nINJECTED_LINE Authorization: Bearer tok_hk_42 {}",
            "K".repeat(32 * 1024)
        );
        let hk_line = format_hotkey_report_line("Overlay:", &huge_hotkey, true);
        assert!(hk_line.len() <= 128);
        assert_eq!(
            hk_line.lines().count(),
            1,
            "control/newlines must be flattened"
        );
        assert!(!hk_line.contains("tok_hk_42"));
    }

    #[test]
    fn concurrent_zip_publish_no_hardlink_fallback_never_clobbers_or_corrupts() {
        let tmp = std::env::temp_dir().join(format!(
            "wisp_zip_fallback_noclobber_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        // Pre-populate a collision target at slot 0; the fallback MUST NOT overwrite it.
        let sentinel_path = tmp.join("wisp-diag-fallback-0000.zip");
        let sentinel_bytes = b"PREEXISTING_SENTINEL_ARCHIVE_DO_NOT_CLOBBER";
        fs::write(&sentinel_path, sentinel_bytes).unwrap();

        let sample_zip = build_store_zip(&[("system_report.txt", b"fallback-ok".to_vec())]);
        const WORKERS: usize = 8;
        let barrier = Arc::new(std::sync::Barrier::new(WORKERS));
        let mut handles = Vec::with_capacity(WORKERS);
        for worker_idx in 0..WORKERS {
            let b = Arc::clone(&barrier);
            let dir = tmp.clone();
            let payload = sample_zip.clone();
            handles.push(std::thread::spawn(move || {
                let attempts = std::cell::Cell::new(0_u64);
                let make_stem = move |seq: u64| {
                    let n = attempts.get();
                    attempts.set(n + 1);
                    // Force every worker to collide on slot `0000` on its first publish attempt
                    // (after allocating a unique temp file) to prove no-clobber under contention.
                    if n == 1 {
                        "wisp-diag-fallback-0000".to_string()
                    } else {
                        format!("wisp-diag-fallback-w{worker_idx}-{seq:04}")
                    }
                };
                b.wait();
                publish_zip_bytes_no_clobber(
                    &dir,
                    &make_stem,
                    &payload,
                    ZipPublishMode::NoHardlinkFallback,
                )
            }));
        }

        let mut published = std::collections::HashSet::new();
        for h in handles {
            let out = h
                .join()
                .expect("fallback worker panicked")
                .expect("fallback publish must succeed without clobbering");
            assert_ne!(
                out, sentinel_path,
                "fallback must never return/overwrite preexisting sentinel path"
            );
            assert_eq!(
                fs::read(&out).expect("read fallback zip"),
                sample_zip,
                "fallback zip bytes must remain intact"
            );
            assert!(
                published.insert(out.clone()),
                "concurrent fallback exports collided on {}",
                out.display()
            );
        }
        assert_eq!(published.len(), WORKERS);
        assert_eq!(
            fs::read(&sentinel_path).unwrap(),
            sentinel_bytes,
            "preexisting file MUST remain byte-for-byte untouched"
        );
        for entry in fs::read_dir(&tmp).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with(".tmp"), "leftover temp file found: {name}");
        }

        // Simulated failed/interrupted atomic publish must fail closed: zero partial `.zip`,
        // zero `.tmp` leftovers, and preexisting sentinel archive remains intact.
        let fail_stem = |seq: u64| format!("wisp-diag-failclosed-{seq:04}");
        let err = publish_zip_bytes_no_clobber(
            &tmp,
            &fail_stem,
            &sample_zip,
            ZipPublishMode::FailAtomicPublish,
        )
        .expect_err("failed atomic publish must fail closed rather than writing partial .zip");
        assert!(err.contains("atomic no-clobber publish"));
        for entry in fs::read_dir(&tmp).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !name.ends_with(".tmp"),
                "leftover temp file after failure: {name}"
            );
            assert!(
                !name.starts_with("wisp-diag-failclosed-"),
                "partial or corrupt final .zip must never be published on failure: {name}"
            );
        }
        assert_eq!(fs::read(&sentinel_path).unwrap(), sentinel_bytes);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn registry_string_size_probe_rejects_oversized_and_empty_values_before_allocation() {
        assert_eq!(bounded_reg_string_u16_len(0), None);
        assert_eq!(bounded_reg_string_u16_len(1), None);
        assert_eq!(bounded_reg_string_u16_len(2), Some(1));
        assert_eq!(
            bounded_reg_string_u16_len(MAX_REGISTRY_STRING_BYTES),
            Some((MAX_REGISTRY_STRING_BYTES as usize) / 2)
        );
        assert_eq!(
            bounded_reg_string_u16_len(MAX_REGISTRY_STRING_BYTES + 1),
            None,
            "oversized registry probes must fail closed before allocation"
        );
        assert_eq!(bounded_reg_string_u16_len(u32::MAX), None);
    }

    #[test]
    fn forced_log_lock_failure_surfaces_in_runtime_telemetry_and_system_report() {
        let tmp = std::env::temp_dir().join(format!("wisp_diag_log_health_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let active = tmp.join("wisp.log");
        let prev = tmp.join("wisp.prev.log");
        let before = log_health_counters();
        let err = crate::logging::with_forced_log_lock_failure(|| {
            crate::logging::BoundedRotatingLogFile::open(active.clone(), prev.clone(), 1024)
        })
        .err()
        .expect("forced lock failure must fail closed");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            !active.exists(),
            "forced lock failure must not create an unguarded log file"
        );

        let status = EngineStatus::default();
        let cfg = AppConfig::default();
        let json = build_runtime_telemetry_json(&status, &cfg, Some("SC-04"));
        let parsed: RuntimeTelemetryReport =
            serde_json::from_str(&json).expect("valid runtime-telemetry.json");
        assert!(
            parsed.logging.lock_failures > before.lock_failures,
            "runtime-telemetry.json must surface incremented lock_failures ({} vs {})",
            parsed.logging.lock_failures,
            before.lock_failures
        );

        let report = collect_full_system_report_with_scenario(&status, &cfg, Some("SC-04"));
        assert!(
            report.contains(&format!(
                "Logging:     lock_failures={}",
                parsed.logging.lock_failures
            )),
            "system_report.txt must surface logging lock_failures:\n{report}"
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
