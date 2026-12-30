//! Native Windows capture source enumeration (Discord-style Applications + Screens with live
//! preview thumbnails) and native MP4 clip thumbnail extraction via `IShellItemImageFactory`.
//!
//! Strictly read-only Win32/DWM/Shell APIs: zero DLL injection, zero process memory reading,
//! zero hooks.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use replay_core::{CaptureSourceKind, CaptureSourcePreview, CaptureTarget, PreviewImage};
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HWND, LPARAM, RECT, RPC_E_CHANGED_MODE, SIZE,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateDIBSection, DEVMODEW, DIB_RGB_COLORS, DeleteDC, DeleteObject,
    ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GdiFlush, GetDC, GetDIBits,
    GetMonitorInfoW, GetObjectW, HALFTONE, HBITMAP, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MONITORINFOEXW, MonitorFromWindow, ReleaseDC, SRCCOPY, SelectObject,
    SetBrushOrgEx, SetStretchBltMode, StretchBlt,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_RESIZETOFIT,
    SIIGBF_THUMBNAILONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    MONITORINFOF_PRIMARY, WS_EX_TOOLWINDOW,
};
use windows_core::{BOOL, PCWSTR, PWSTR};

const THUMB_W: i32 = 320;
const THUMB_H: i32 = 180;
const PW_RENDERFULLCONTENT: u32 = 0x0000_0002;
const MAX_WINDOW_SOURCES: usize = 16;

/// Lightweight connected monitor descriptor (fast enumeration with zero bitmap capture).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorInfo {
    pub index: usize,
    pub device_name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

fn enum_monitors() -> Vec<MonitorEntry> {
    let mut monitors: Vec<MonitorEntry> = Vec::new();
    // SAFETY: Standard Win32 `EnumDisplayMonitors` with stack `Vec` pointer.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_cb),
            LPARAM((&raw mut monitors) as isize),
        );
    }
    monitors
}

fn enum_visible_windows(self_pid: u32) -> Vec<WindowEntry> {
    let mut ctx = EnumWinCtx {
        self_pid,
        title_buf: Vec::with_capacity(256),
        pid_cache: HashMap::new(),
        entries: Vec::new(),
    };
    // SAFETY: Standard Win32 `EnumWindows` with stack context pointer.
    unsafe {
        let _ = EnumWindows(Some(enum_windows_cb), LPARAM((&raw mut ctx) as isize));
    }
    ctx.entries
}

/// Enumerate all connected Windows monitors quickly (no thumbnail capture) for UI pickers
/// and diagnostics reports.
#[must_use]
pub fn list_monitors_info() -> Vec<MonitorInfo> {
    enum_monitors()
        .into_iter()
        .enumerate()
        .map(|(index, m)| MonitorInfo {
            index,
            device_name: m.device_name,
            width: (m.rect.right - m.rect.left).max(0) as u32,
            height: (m.rect.bottom - m.rect.top).max(0) as u32,
            is_primary: m.is_primary,
        })
        .collect()
}

/// Detailed connected display topology snapshot for beta startup & diagnostics reports.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MonitorDiagInfo {
    pub index: usize,
    pub device_name: String,
    pub logical_width: u32,
    pub logical_height: u32,
    pub physical_width: u32,
    pub physical_height: u32,
    pub refresh_hz: u32,
    pub dpi_scale_pct: u32,
    pub hdr_active: bool,
    pub is_primary: bool,
}

/// Enumerate all connected Windows monitors with logical/physical resolution, refresh rate (Hz),
/// effective DPI scaling %, and active HDR state for beta diagnostics & startup logging.
#[must_use]
pub fn list_monitors_diag_info() -> Vec<MonitorDiagInfo> {
    enum_monitors()
        .into_iter()
        .enumerate()
        .map(|(index, m)| {
            let logical_width = (m.rect.right - m.rect.left).max(0) as u32;
            let logical_height = (m.rect.bottom - m.rect.top).max(0) as u32;
            let mut devmode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let dev_w: Vec<u16> = OsStr::new(&m.device_name)
                .encode_wide()
                .chain(Some(0))
                .collect();
            let (physical_width, physical_height, refresh_hz) =
                // SAFETY: `DEVMODEW::dmSize` is initialized and `dev_w` is NUL-terminated UTF-16.
                if unsafe {
                    EnumDisplaySettingsW(PCWSTR(dev_w.as_ptr()), ENUM_CURRENT_SETTINGS, &mut devmode)
                }
                .as_bool()
                {
                    (
                        if devmode.dmPelsWidth > 0 {
                            devmode.dmPelsWidth
                        } else {
                            logical_width
                        },
                        if devmode.dmPelsHeight > 0 {
                            devmode.dmPelsHeight
                        } else {
                            logical_height
                        },
                        devmode.dmDisplayFrequency,
                    )
                } else {
                    (logical_width, logical_height, 0)
                };
            let mut dpi_x = 96_u32;
            let mut dpi_y = 96_u32;
            // SAFETY: Valid `HMONITOR` collected from `EnumDisplayMonitors`.
            let _ = unsafe { GetDpiForMonitor(m.hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
            let dpi_scale_pct = ((dpi_x.max(96) * 100) + 48) / 96;
            let hdr_active = crate::d3d11::is_monitor_hdr(Some(m.hmon));
            MonitorDiagInfo {
                index,
                device_name: m.device_name,
                logical_width,
                logical_height,
                physical_width,
                physical_height,
                refresh_hz,
                dpi_scale_pct,
                hdr_active,
                is_primary: m.is_primary,
            }
        })
        .collect()
}

/// Fast list of visible open desktop application windows as `(exe_name, window_title)` pairs
/// (zero thumbnail screenshots, `< 2 ms`). Used by the Audio Custom App Assignment picker.
#[must_use]
pub fn list_visible_app_processes() -> Vec<(String, String)> {
    enum_visible_windows(unsafe { GetCurrentProcessId() })
        .into_iter()
        .map(|w| (w.exe_name.unwrap_or_else(|| "Application".into()), w.title))
        .collect()
}

/// Candidate captured/fullscreen game process detected via read-only Win32 window queries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveGameCandidate {
    pub pid: u32,
    pub creation_time_100ns: u64,
    pub exe_name: String,
}

fn query_process_creation_time_100ns(pid: u32) -> u64 {
    // SAFETY: Strictly read-only `PROCESS_QUERY_LIMITED_INFORMATION` + `GetProcessTimes`.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return 0;
    };
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok.is_ok() {
        (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
    } else {
        0
    }
}

/// Returns `true` if `pid` is still running and (when non-zero) matches `creation_time_100ns`.
#[must_use]
pub fn is_process_key_alive(pid: u32, creation_time_100ns: u64) -> bool {
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return false;
    }
    // SAFETY: Strictly read-only `PROCESS_QUERY_LIMITED_INFORMATION` handle.
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let mut exit_code = 0_u32;
    let code_ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) }.is_ok();
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let time_ok =
        unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) }.is_ok();
    unsafe {
        let _ = CloseHandle(handle);
    }
    if !code_ok || exit_code != STILL_ACTIVE {
        return false;
    }
    if creation_time_100ns != 0 && time_ok {
        let actual = (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        return actual == creation_time_100ns;
    }
    true
}

fn query_process_identity_info(pid: u32) -> (u64, Option<String>) {
    if pid == 0 {
        return (0, None);
    }
    // SAFETY: Strictly read-only `PROCESS_QUERY_LIMITED_INFORMATION` metadata query (no memory read).
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return (0, None);
    };
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let creation_time =
        if unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) }
            .is_ok()
        {
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
        } else {
            0
        };

    let mut buf = [0_u16; 512];
    let mut len = buf.len() as u32;
    let basename = if unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    }
    .is_ok()
    {
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
    } else {
        None
    };

    unsafe {
        let _ = CloseHandle(handle);
    }
    (creation_time, basename)
}

fn is_window_fullscreen_on_monitor(hwnd: HWND) -> bool {
    let mut win_rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
        return false;
    }
    let win_w = (win_rect.right - win_rect.left).max(0);
    let win_h = (win_rect.bottom - win_rect.top).max(0);
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { !GetMonitorInfoW(hmon, &mut mi).as_bool() } {
        return false;
    }
    let mon_w = (mi.rcMonitor.right - mi.rcMonitor.left).max(1);
    let mon_h = (mi.rcMonitor.bottom - mi.rcMonitor.top).max(1);
    // Match exclusive fullscreen or borderless fullscreen windows covering >= 90% of screen.
    win_w * 10 >= mon_w * 9 && win_h * 10 >= mon_h * 9
}

#[derive(Clone, Debug)]
struct ResolvedActiveGame {
    hwnd: isize,
    candidate: ActiveGameCandidate,
    title: String,
}

fn detect_active_game_candidate_with_window(target: &CaptureTarget) -> Option<ResolvedActiveGame> {
    let self_pid = unsafe { GetCurrentProcessId() };
    match target {
        CaptureTarget::WindowTitleContains(_) | CaptureTarget::WindowApp { .. } => {
            let best = crate::targets::resolve_window_candidate(target)?;
            if best.pid == 0 || best.pid == self_pid {
                return None;
            }
            let (creation_time_100ns, exe_name) = if let Some(exe) = best.exe_name {
                (query_process_creation_time_100ns(best.pid), exe)
            } else {
                let (created, queried_exe) = query_process_identity_info(best.pid);
                let exe = queried_exe.or_else(|| target.window_exe_name().map(str::to_string))?;
                (created, exe)
            };
            Some(ResolvedActiveGame {
                hwnd: best.hwnd.0 as isize,
                candidate: ActiveGameCandidate {
                    pid: best.pid,
                    creation_time_100ns,
                    exe_name: exe_name.to_ascii_lowercase(),
                },
                title: best.title,
            })
        }
        CaptureTarget::PrimaryMonitor | CaptureTarget::MonitorIndex(_) => {
            // SAFETY: Read-only foreground window + monitor bounds inspection.
            let hwnd = unsafe { GetForegroundWindow() };
            if hwnd.0.is_null() || unsafe { !IsWindowVisible(hwnd).as_bool() } {
                return None;
            }
            if unsafe { IsIconic(hwnd).as_bool() } {
                return None;
            }
            let mut pid = 0_u32;
            unsafe {
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if pid == 0 || pid == self_pid {
                return None;
            }
            if !is_window_fullscreen_on_monitor(hwnd) {
                return None;
            }
            let (creation_time_100ns, exe_name) = query_process_identity_info(pid);
            let exe_name = exe_name?.to_ascii_lowercase();
            let title = crate::targets::read_window_title(hwnd).unwrap_or_default();
            Some(ResolvedActiveGame {
                hwnd: hwnd.0 as isize,
                candidate: ActiveGameCandidate {
                    pid,
                    creation_time_100ns,
                    exe_name,
                },
                title,
            })
        }
    }
}

/// Detect the currently captured window process (`WindowTitleContains` / `WindowApp`) or a
/// borderless/fullscreen foreground application process (`PrimaryMonitor` / `MonitorIndex`) for
/// automatic `Game` stem classification in 7-track audio mode. Strictly read-only Win32 calls.
#[must_use]
pub fn detect_active_game_candidate(target: &CaptureTarget) -> Option<ActiveGameCandidate> {
    detect_active_game_candidate_with_window(target).map(|r| r.candidate)
}

/// Periodic full-scan cadence for cached fullscreen/exact-hint active windows (~30 s at 1 Hz).
const ACTIVE_GAME_FULLSCREEN_REVALIDATE_TICKS: u32 = 30;
/// Faster periodic full-scan cadence for non-fullscreen or fallback-title windows (e.g. a small
/// splash/launcher window) so a background-spawned real game window promotes quickly even if it
/// never steals foreground focus.
const ACTIVE_GAME_NON_FULLSCREEN_REVALIDATE_TICKS: u32 = 15;

#[derive(Clone, Debug, Eq, PartialEq)]
struct CachedActiveWindow {
    hwnd: isize,
    pid: u32,
    creation_time_100ns: u64,
    exe_name: String,
    cached_title: String,
    title_matched_hint: bool,
    is_fullscreen: bool,
    target_fingerprint: CaptureTarget,
    hits_since_full_scan: u32,
    /// Last foreground `(hwnd, pid)` already verified as non-promoting (either an unrelated app
    /// during Alt-Tab or a window `full_detect` already ranked below `self.hwnd`), avoiding repeat
    /// `QueryFullProcessImageNameW` or full-scan thrashing while focus stays unchanged.
    ignored_foreground: Option<(isize, u32)>,
}

impl CachedActiveWindow {
    fn revalidate_limit(&self) -> u32 {
        let exact_or_no_hint = match &self.target_fingerprint {
            CaptureTarget::WindowApp { title_hint, .. } => {
                title_hint.trim().is_empty() || self.title_matched_hint
            }
            CaptureTarget::WindowTitleContains(_)
            | CaptureTarget::PrimaryMonitor
            | CaptureTarget::MonitorIndex(_) => true,
        };
        if self.is_fullscreen && exact_or_no_hint {
            ACTIVE_GAME_FULLSCREEN_REVALIDATE_TICKS
        } else {
            ACTIVE_GAME_NON_FULLSCREEN_REVALIDATE_TICKS
        }
    }
}

trait ActiveGameProbe {
    fn is_window_capturable(&self, hwnd: isize) -> bool;
    fn window_pid(&self, hwnd: isize) -> Option<u32>;
    fn process_exe_name(&self, pid: u32) -> Option<String>;
    fn window_title(&self, hwnd: isize) -> Option<String>;
    fn is_process_identity_alive(&self, pid: u32, creation_time_100ns: u64) -> bool;
    fn foreground_window(&self) -> Option<isize>;
    fn is_fullscreen(&self, hwnd: isize) -> bool;
    fn full_detect(&mut self, target: &CaptureTarget) -> Option<ResolvedActiveGame>;
}

struct Win32ActiveGameProbe;

impl ActiveGameProbe for Win32ActiveGameProbe {
    fn is_window_capturable(&self, hwnd: isize) -> bool {
        crate::targets::is_window_capturable(HWND(hwnd as *mut core::ffi::c_void))
    }

    fn window_pid(&self, hwnd: isize) -> Option<u32> {
        let mut pid = 0_u32;
        // SAFETY: Read-only Win32 `GetWindowThreadProcessId` query.
        unsafe {
            let _ = GetWindowThreadProcessId(HWND(hwnd as *mut core::ffi::c_void), Some(&mut pid));
        }
        (pid != 0).then_some(pid)
    }

    fn process_exe_name(&self, pid: u32) -> Option<String> {
        query_process_basename(pid)
    }

    fn window_title(&self, hwnd: isize) -> Option<String> {
        crate::targets::read_window_title(HWND(hwnd as *mut core::ffi::c_void))
    }

    fn is_process_identity_alive(&self, pid: u32, creation_time_100ns: u64) -> bool {
        // Require a verified non-zero creation timestamp so PID reuse can never masquerade as a hit.
        creation_time_100ns != 0 && is_process_key_alive(pid, creation_time_100ns)
    }

    fn foreground_window(&self) -> Option<isize> {
        // SAFETY: Read-only Win32 `GetForegroundWindow` query.
        let fg = unsafe { GetForegroundWindow() };
        (!fg.0.is_null()).then_some(fg.0 as isize)
    }

    fn is_fullscreen(&self, hwnd: isize) -> bool {
        is_window_fullscreen_on_monitor(HWND(hwnd as *mut core::ffi::c_void))
    }

    fn full_detect(&mut self, target: &CaptureTarget) -> Option<ResolvedActiveGame> {
        detect_active_game_candidate_with_window(target)
    }
}

fn title_matches_cached_target(
    target: &CaptureTarget,
    live_title: &str,
    cached_title: &str,
    title_matched_hint: bool,
) -> bool {
    if crate::targets::is_excluded_window_title(live_title) {
        return false;
    }
    match target {
        CaptureTarget::WindowTitleContains(needle) => {
            let needle_lower = needle.trim().to_ascii_lowercase();
            !needle_lower.is_empty() && live_title.to_ascii_lowercase().contains(&needle_lower)
        }
        CaptureTarget::WindowApp {
            exe_name,
            title_hint,
        } => {
            let hint_lower = title_hint.trim().to_ascii_lowercase();
            if hint_lower.is_empty() {
                !exe_name.trim().is_empty()
            } else if title_matched_hint {
                live_title.to_ascii_lowercase().contains(&hint_lower)
            } else {
                live_title == cached_title
            }
        }
        CaptureTarget::PrimaryMonitor | CaptureTarget::MonitorIndex(_) => true,
    }
}

/// Stateful active-game detector that caches the resolved window `(hwnd, pid, creation_time,
/// target_fingerprint)` and validates it cheaply via `IsWindow` + `GetWindowThreadProcessId` +
/// `GetWindowTextW` + process creation-time check before falling back to a full desktop scan.
#[derive(Clone, Debug, Default)]
pub struct ActiveGameDetector {
    cached: Option<CachedActiveWindow>,
}

impl ActiveGameDetector {
    #[must_use]
    pub const fn new() -> Self {
        Self { cached: None }
    }

    /// Resolve the active game candidate for `target`, reusing the cached HWND when still valid.
    pub fn detect(&mut self, target: &CaptureTarget) -> Option<ActiveGameCandidate> {
        let mut probe = Win32ActiveGameProbe;
        self.detect_with_probe(target, &mut probe)
    }

    fn detect_with_probe<P: ActiveGameProbe>(
        &mut self,
        target: &CaptureTarget,
        probe: &mut P,
    ) -> Option<ActiveGameCandidate> {
        if let Some(entry) = self.cached.as_mut()
            && entry.target_fingerprint == *target
            && entry.hits_since_full_scan + 1 < entry.revalidate_limit()
            && Self::validate_cached(entry, target, probe)
        {
            entry.hits_since_full_scan += 1;
            return Some(ActiveGameCandidate {
                pid: entry.pid,
                creation_time_100ns: entry.creation_time_100ns,
                exe_name: entry.exe_name.clone(),
            });
        }

        self.cached = None;
        let resolved = probe.full_detect(target)?;
        let title_matched_hint = match target {
            CaptureTarget::WindowApp { title_hint, .. } => {
                let hint_lower = title_hint.trim().to_ascii_lowercase();
                !hint_lower.is_empty() && resolved.title.to_ascii_lowercase().contains(&hint_lower)
            }
            CaptureTarget::WindowTitleContains(_) => true,
            CaptureTarget::PrimaryMonitor | CaptureTarget::MonitorIndex(_) => false,
        };
        let is_fullscreen = probe.is_fullscreen(resolved.hwnd);
        // If `full_detect` already ran while another window held foreground and still selected
        // `resolved.hwnd`, remember that foreground `(hwnd, pid)` so we do not thrash full scans
        // while focus remains unchanged.
        let ignored_foreground = probe
            .foreground_window()
            .filter(|&fg| fg != resolved.hwnd)
            .and_then(|fg| probe.window_pid(fg).map(|pid| (fg, pid)));
        let candidate = resolved.candidate.clone();
        self.cached = Some(CachedActiveWindow {
            hwnd: resolved.hwnd,
            pid: resolved.candidate.pid,
            creation_time_100ns: resolved.candidate.creation_time_100ns,
            exe_name: resolved.candidate.exe_name,
            cached_title: resolved.title,
            title_matched_hint,
            is_fullscreen,
            target_fingerprint: target.clone(),
            hits_since_full_scan: 0,
            ignored_foreground,
        });
        Some(candidate)
    }

    fn foreground_switches_to_other_target_window<P: ActiveGameProbe>(
        entry: &mut CachedActiveWindow,
        target: &CaptureTarget,
        probe: &P,
    ) -> bool {
        let Some(fg_hwnd) = probe.foreground_window() else {
            entry.ignored_foreground = None;
            return false;
        };
        if fg_hwnd == entry.hwnd {
            entry.ignored_foreground = None;
            return false;
        }
        if !probe.is_window_capturable(fg_hwnd) {
            return false;
        }
        let Some(fg_pid) = probe.window_pid(fg_hwnd) else {
            return false;
        };
        if entry.ignored_foreground == Some((fg_hwnd, fg_pid)) {
            return false;
        }
        // Another capturable window owned by the same process just took foreground (e.g. single-
        // process splash/launcher opening the real game window).
        if fg_pid == entry.pid {
            return true;
        }
        match target {
            CaptureTarget::WindowApp {
                exe_name,
                title_hint,
            } => {
                let exe_lower = exe_name.trim();
                if !exe_lower.is_empty() {
                    if let Some(fg_exe) = probe.process_exe_name(fg_pid) {
                        if fg_exe.eq_ignore_ascii_case(exe_lower) {
                            return true;
                        }
                        entry.ignored_foreground = Some((fg_hwnd, fg_pid));
                        return false;
                    }
                    // Elevated/PPL fallback: if exe name could not be queried, check title hint.
                    let hint_lower = title_hint.trim().to_ascii_lowercase();
                    if !hint_lower.is_empty()
                        && let Some(fg_title) = probe.window_title(fg_hwnd)
                        && !crate::targets::is_excluded_window_title(&fg_title)
                        && fg_title.to_ascii_lowercase().contains(&hint_lower)
                    {
                        return true;
                    }
                    return false;
                }
                let hint_lower = title_hint.trim().to_ascii_lowercase();
                if !hint_lower.is_empty()
                    && let Some(fg_title) = probe.window_title(fg_hwnd)
                    && !crate::targets::is_excluded_window_title(&fg_title)
                    && fg_title.to_ascii_lowercase().contains(&hint_lower)
                {
                    return true;
                }
                false
            }
            CaptureTarget::WindowTitleContains(needle) => {
                let needle_lower = needle.trim().to_ascii_lowercase();
                if needle_lower.is_empty() {
                    return false;
                }
                probe.window_title(fg_hwnd).is_some_and(|fg_title| {
                    !crate::targets::is_excluded_window_title(&fg_title)
                        && fg_title.to_ascii_lowercase().contains(&needle_lower)
                })
            }
            CaptureTarget::PrimaryMonitor | CaptureTarget::MonitorIndex(_) => false,
        }
    }

    fn validate_cached<P: ActiveGameProbe>(
        entry: &mut CachedActiveWindow,
        target: &CaptureTarget,
        probe: &P,
    ) -> bool {
        if !probe.is_window_capturable(entry.hwnd) {
            return false;
        }
        if probe.window_pid(entry.hwnd) != Some(entry.pid) {
            return false;
        }
        if !probe.is_process_identity_alive(entry.pid, entry.creation_time_100ns) {
            return false;
        }
        match target {
            CaptureTarget::WindowTitleContains(_) | CaptureTarget::WindowApp { .. } => {
                let Some(live_title) = probe.window_title(entry.hwnd) else {
                    return false;
                };
                if !title_matches_cached_target(
                    target,
                    &live_title,
                    &entry.cached_title,
                    entry.title_matched_hint,
                ) {
                    return false;
                }
                !Self::foreground_switches_to_other_target_window(entry, target, probe)
            }
            CaptureTarget::PrimaryMonitor | CaptureTarget::MonitorIndex(_) => {
                probe.foreground_window() == Some(entry.hwnd) && probe.is_fullscreen(entry.hwnd)
            }
        }
    }
}

/// Enumerate all connected monitors and visible open application windows, each with a crisp
/// 16:9 RGBA preview thumbnail (`320 × 180`).
#[must_use]
pub fn list_capture_sources_with_previews() -> Vec<CaptureSourcePreview> {
    let mut out = Vec::new();
    out.extend(enumerate_screen_previews());
    out.extend(enumerate_window_previews());
    out
}

struct StaComGuard {
    should_uninit: bool,
}

impl StaComGuard {
    fn enter() -> Self {
        // SAFETY: Initializes STA COM on the current worker thread for Shell thumbnail handlers.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let should_uninit = hr.is_ok() && hr != RPC_E_CHANGED_MODE;
        Self { should_uninit }
    }
}

impl Drop for StaComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balances `CoInitializeEx` on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Extract a hardware-accelerated video thumbnail for a saved `.mp4` clip using Windows Shell's
/// native `IShellItemImageFactory` (zero external `ffmpeg` dependency).
#[must_use]
pub fn extract_video_thumbnail(path: &Path, width: u32, height: u32) -> Option<PreviewImage> {
    let _sta = StaComGuard::enter();
    let abs_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    // Strip `\\?\` extended prefix if present so Shell parsing always succeeds cleanly.
    let path_str = abs_path.to_string_lossy();
    let clean = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);
    let wide: Vec<u16> = OsStr::new(clean).encode_wide().chain(Some(0)).collect();

    // SAFETY: Standard Shell COM query for a file's `IShellItemImageFactory`.
    let factory: IShellItemImageFactory =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }.ok()?;

    let size = SIZE {
        cx: width.clamp(64, 640) as i32,
        cy: height.clamp(36, 360) as i32,
    };

    // First try video thumbnail extraction (`SIIGBF_THUMBNAILONLY`), falling back to general image.
    let hbmp = unsafe { factory.GetImage(size, SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK) }
        .or_else(|_| unsafe { factory.GetImage(size, SIIGBF_RESIZETOFIT | SIIGBF_BIGGERSIZEOK) })
        .ok()?;

    let img = hbitmap_to_preview_image(hbmp);
    // SAFETY: Caller owns the `HBITMAP` returned by `IShellItemImageFactory::GetImage`.
    unsafe {
        let _ = DeleteObject(hbmp.into());
    }
    img
}

// ── Monitor Enumeration & Preview ────────────────────────────────────────────────────────────

struct MonitorEntry {
    hmon: HMONITOR,
    rect: RECT,
    is_primary: bool,
    device_name: String,
}

unsafe extern "system" fn enum_monitors_cb(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = unsafe { &mut *(lparam.0 as *mut Vec<MonitorEntry>) };
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(hmon, (&raw mut info.monitorInfo)) }.as_bool() {
        let nul = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let name = String::from_utf16_lossy(&info.szDevice[..nul]);
        list.push(MonitorEntry {
            hmon,
            rect: info.monitorInfo.rcMonitor,
            is_primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            device_name: name,
        });
    }
    BOOL(1)
}

fn enumerate_screen_previews() -> Vec<CaptureSourcePreview> {
    enum_monitors()
        .into_iter()
        .enumerate()
        .map(|(idx, m)| {
            let w = (m.rect.right - m.rect.left).max(1);
            let h = (m.rect.bottom - m.rect.top).max(1);
            let title = if m.is_primary {
                format!("Display {} (Primary)", idx + 1)
            } else {
                format!("Display {}", idx + 1)
            };
            let subtitle = format!("{}x{} · {}", w, h, m.device_name);
            let target = if m.is_primary {
                CaptureTarget::PrimaryMonitor
            } else {
                CaptureTarget::MonitorIndex(idx)
            };
            let thumbnail = capture_screen_rect_thumb(m.rect);
            CaptureSourcePreview {
                id: format!("screen:{idx}"),
                kind: CaptureSourceKind::Screen,
                title,
                subtitle,
                target,
                thumbnail,
            }
        })
        .collect()
}

fn capture_screen_rect_thumb(rect: RECT) -> Option<PreviewImage> {
    let src_w = rect.right - rect.left;
    let src_h = rect.bottom - rect.top;
    if src_w <= 0 || src_h <= 0 {
        return None;
    }

    // SAFETY: Captures virtual desktop DC slice into a top-down 32-bit DIB, freeing all GDI handles.
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let img = stretch_dc_to_thumb(screen_dc, rect.left, rect.top, src_w, src_h);
        let _ = ReleaseDC(None, screen_dc);
        img
    }
}

// ── Window Enumeration & Preview ─────────────────────────────────────────────────────────────

struct WindowEntry {
    hwnd: HWND,
    title: String,
    exe_name: Option<String>,
    rect: RECT,
}

struct EnumWinCtx {
    self_pid: u32,
    title_buf: Vec<u16>,
    pid_cache: HashMap<u32, Option<String>>,
    entries: Vec<WindowEntry>,
}

unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumWinCtx) };
    if ctx.entries.len() >= MAX_WINDOW_SOURCES {
        return BOOL(0);
    }
    if !unsafe { IsWindowVisible(hwnd) }.as_bool() || unsafe { IsIconic(hwnd) }.as_bool() {
        return BOOL(1);
    }

    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return BOOL(1);
    }

    let mut pid = 0_u32;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == ctx.self_pid || pid == 0 {
        return BOOL(1);
    }

    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return BOOL(1);
    }
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w < 160 || h < 100 {
        return BOOL(1);
    }

    let title_len = unsafe { GetWindowTextLengthW(hwnd) };
    if title_len <= 0 {
        return BOOL(1);
    }
    let needed = (title_len as usize) + 1;
    if ctx.title_buf.len() < needed {
        ctx.title_buf.resize(needed, 0);
    }
    let copied = unsafe { GetWindowTextW(hwnd, &mut ctx.title_buf[..needed]) };
    if copied <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&ctx.title_buf[..copied as usize])
        .trim()
        .to_string();
    if crate::targets::is_excluded_window_title(&title) {
        return BOOL(1);
    }

    // Skip DWM-cloaked background UWP apps.
    let mut cloaked: u32 = 0;
    let dwm_res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    if dwm_res.is_ok() && cloaked != 0 {
        return BOOL(1);
    }

    let exe_name = ctx
        .pid_cache
        .entry(pid)
        .or_insert_with(|| query_process_basename(pid))
        .clone();
    ctx.entries.push(WindowEntry {
        hwnd,
        title,
        exe_name,
        rect,
    });
    BOOL(1)
}

pub(crate) fn query_process_basename(pid: u32) -> Option<String> {
    // SAFETY: Strictly read-only `PROCESS_QUERY_LIMITED_INFORMATION` metadata query (no memory read).
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let mut buf = [0_u16; 512];
    let mut len = buf.len() as u32;
    let res = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    res.ok()?;
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    Path::new(&full)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
}

fn enumerate_window_previews() -> Vec<CaptureSourcePreview> {
    enum_visible_windows(unsafe { GetCurrentProcessId() })
        .into_iter()
        .map(|w| {
            let width = (w.rect.right - w.rect.left).max(1);
            let height = (w.rect.bottom - w.rect.top).max(1);
            let thumbnail = capture_window_thumb(w.hwnd, w.rect);
            let exe_display = w.exe_name.as_deref().unwrap_or("Application");
            let subtitle = format!("{exe_display} · {width}x{height}");
            let target = match w.exe_name {
                Some(exe_name) if !exe_name.trim().is_empty() => CaptureTarget::WindowApp {
                    exe_name,
                    title_hint: w.title.clone(),
                },
                _ => CaptureTarget::WindowTitleContains(w.title.clone()),
            };
            CaptureSourcePreview {
                id: format!("hwnd:{}", w.hwnd.0 as usize),
                kind: CaptureSourceKind::Application,
                title: w.title,
                subtitle,
                target,
                thumbnail,
            }
        })
        .collect()
}

fn capture_window_thumb(hwnd: HWND, rect: RECT) -> Option<PreviewImage> {
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w <= 0 || h <= 0 {
        return None;
    }

    // SAFETY: Renders window snapshot into an offscreen compatible bitmap via `PrintWindow`
    // (`PW_RENDERFULLCONTENT`), scales to `320×180`, and releases every GDI object cleanly.
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let src_dc = CreateCompatibleDC(Some(screen_dc));
        let src_bmp = CreateCompatibleBitmap(screen_dc, w, h);
        let old = SelectObject(src_dc, src_bmp.into());

        let printed = PrintWindow(hwnd, src_dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        let img = if printed {
            stretch_dc_to_thumb(src_dc, 0, 0, w, h)
        } else {
            // Fallback to desktop region capture if the window declined `PrintWindow`.
            stretch_dc_to_thumb(screen_dc, rect.left, rect.top, w, h)
        };

        SelectObject(src_dc, old);
        let _ = DeleteObject(src_bmp.into());
        let _ = DeleteDC(src_dc);
        let _ = ReleaseDC(None, screen_dc);
        img
    }
}

// ── GDI Scaling & DIB Conversion Helpers ─────────────────────────────────────────────────────

/// Scale a source DC rectangle into a centered letterboxed `320 × 180` RGBA [`PreviewImage`].
unsafe fn stretch_dc_to_thumb(
    src_dc: HDC,
    src_x: i32,
    src_y: i32,
    src_w: i32,
    src_h: i32,
) -> Option<PreviewImage> {
    let mem_dc = unsafe { CreateCompatibleDC(Some(src_dc)) };
    if mem_dc.is_invalid() {
        return None;
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: THUMB_W,
            biHeight: -THUMB_H, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
    let dib =
        unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) };
    let Ok(dib) = dib else {
        unsafe {
            let _ = DeleteDC(mem_dc);
        }
        return None;
    };
    if bits_ptr.is_null() {
        unsafe {
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(mem_dc);
        }
        return None;
    }

    // Fill letterbox background with obsidian `#09090B` (BGRA: 0x0B, 0x09, 0x09, 0xFF).
    let pixel_count = (THUMB_W as usize) * (THUMB_H as usize);
    let bgra = unsafe { std::slice::from_raw_parts_mut(bits_ptr.cast::<u8>(), pixel_count * 4) };
    for px in bgra.as_chunks_mut::<4>().0 {
        px[0] = 11;
        px[1] = 9;
        px[2] = 9;
        px[3] = 255;
    }

    let old = unsafe { SelectObject(mem_dc, dib.into()) };
    unsafe {
        let _ = SetStretchBltMode(mem_dc, HALFTONE);
        let _ = SetBrushOrgEx(mem_dc, 0, 0, None);
    }

    // Preserve aspect ratio inside `THUMB_W × THUMB_H`.
    let scale = (THUMB_W as f64 / src_w as f64).min(THUMB_H as f64 / src_h as f64);
    let dst_w = ((src_w as f64 * scale).round() as i32).clamp(1, THUMB_W);
    let dst_h = ((src_h as f64 * scale).round() as i32).clamp(1, THUMB_H);
    let dst_x = (THUMB_W - dst_w) / 2;
    let dst_y = (THUMB_H - dst_h) / 2;

    let ok = if dst_w == src_w && dst_h == src_h {
        unsafe {
            BitBlt(
                mem_dc,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                Some(src_dc),
                src_x,
                src_y,
                SRCCOPY,
            )
        }
        .is_ok()
    } else {
        unsafe {
            StretchBlt(
                mem_dc,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                Some(src_dc),
                src_x,
                src_y,
                src_w,
                src_h,
                SRCCOPY,
            )
        }
        .as_bool()
    };

    let result = if ok {
        // Ensure GDI has flushed all batched `StretchBlt` pixels into the DIB section memory.
        unsafe {
            let _ = GdiFlush();
        }
        let mut rgba = Vec::with_capacity(pixel_count * 4);
        for px in bgra.as_chunks::<4>().0 {
            rgba.push(px[2]); // R
            rgba.push(px[1]); // G
            rgba.push(px[0]); // B
            rgba.push(255); // opaque A
        }
        Some(PreviewImage {
            width: THUMB_W as u32,
            height: THUMB_H as u32,
            rgba,
        })
    } else {
        None
    };

    unsafe {
        SelectObject(mem_dc, old);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(mem_dc);
    }
    result
}

fn hbitmap_to_preview_image(hbmp: HBITMAP) -> Option<PreviewImage> {
    // SAFETY: Queries `BITMAP` dimensions and extracts top-down 32-bit BGRA scanlines via `GetDIBits`.
    unsafe {
        let mut bm = BITMAP::default();
        let got = GetObjectW(
            hbmp.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&raw mut bm).cast()),
        );
        if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            return None;
        }
        let w = bm.bmWidth as usize;
        let h = bm.bmHeight as usize;

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: bm.bmWidth,
                biHeight: -bm.bmHeight, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bgra = vec![0_u8; w * h * 4];
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return None;
        }
        let lines = GetDIBits(
            screen_dc,
            hbmp,
            0,
            bm.bmHeight as u32,
            Some(bgra.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = ReleaseDC(None, screen_dc);
        if lines == 0 {
            return None;
        }

        let mut rgba = Vec::with_capacity(w * h * 4);
        for px in bgra.as_chunks::<4>().0 {
            rgba.push(px[2]);
            rgba.push(px[1]);
            rgba.push(px[0]);
            rgba.push(255);
        }
        Some(PreviewImage {
            width: w as u32,
            height: h as u32,
            rgba,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stretch_dc_to_thumb_scales_memory_dib_to_320x180_rgba() {
        // Verify GDI scaling + `GdiFlush` + BGRA->RGBA conversion deterministically even on
        // non-interactive WinStation desktops where `GetDC(None)` screen reads are isolated.
        unsafe {
            let src_dc = CreateCompatibleDC(None);
            assert!(!src_dc.is_invalid());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: 640,
                    biHeight: -360,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut ptr: *mut core::ffi::c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(Some(src_dc), &bmi, DIB_RGB_COLORS, &mut ptr, None, 0)
                .expect("CreateDIBSection");
            let slice = std::slice::from_raw_parts_mut(ptr.cast::<u8>(), 640 * 360 * 4);
            // Fill solid bright indigo-ish BGRA (B=241, G=102, R=99, A=255)
            for px in slice.as_chunks_mut::<4>().0 {
                px[0] = 241;
                px[1] = 102;
                px[2] = 99;
                px[3] = 255;
            }
            let old = SelectObject(src_dc, dib.into());
            let img = stretch_dc_to_thumb(src_dc, 0, 0, 640, 360).expect("scaled thumbnail");
            SelectObject(src_dc, old);
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(src_dc);

            assert_eq!(img.width, THUMB_W as u32);
            assert_eq!(img.height, THUMB_H as u32);
            assert_eq!(img.rgba.len(), (THUMB_W * THUMB_H * 4) as usize);
            // Center pixel must match RGBA (99, 102, 241, 255)
            let mid = ((90 * THUMB_W as usize) + 160) * 4;
            assert!((i32::from(img.rgba[mid]) - 99).abs() <= 2);
            assert!((i32::from(img.rgba[mid + 1]) - 102).abs() <= 2);
            assert!((i32::from(img.rgba[mid + 2]) - 241).abs() <= 2);
            assert_eq!(img.rgba[mid + 3], 255);
        }
    }

    #[test]
    fn enumerates_connected_monitors() {
        let sources = list_capture_sources_with_previews();
        let screens: Vec<_> = sources
            .iter()
            .filter(|s| s.kind == CaptureSourceKind::Screen)
            .collect();
        assert!(!screens.is_empty(), "expected at least one display monitor");
        for scr in &screens {
            if let Some(ref thumb) = scr.thumbnail {
                assert_eq!(thumb.width, THUMB_W as u32);
                assert_eq!(thumb.height, THUMB_H as u32);
                assert_eq!(thumb.rgba.len(), (THUMB_W * THUMB_H * 4) as usize);
            }
        }
    }

    #[derive(Clone)]
    struct MockWindowState {
        capturable: bool,
        pid: u32,
        creation_time_100ns: u64,
        exe_name: Option<String>,
        title: String,
        fullscreen: bool,
    }

    struct MockActiveGameProbe {
        windows: HashMap<isize, MockWindowState>,
        foreground: Option<isize>,
        next_full_result: Option<ResolvedActiveGame>,
        full_detect_calls: usize,
        exe_name_queries: std::cell::Cell<usize>,
    }

    impl ActiveGameProbe for MockActiveGameProbe {
        fn is_window_capturable(&self, hwnd: isize) -> bool {
            self.windows.get(&hwnd).is_some_and(|w| w.capturable)
        }

        fn window_pid(&self, hwnd: isize) -> Option<u32> {
            self.windows.get(&hwnd).map(|w| w.pid)
        }

        fn process_exe_name(&self, pid: u32) -> Option<String> {
            self.exe_name_queries
                .set(self.exe_name_queries.get().saturating_add(1));
            self.windows
                .values()
                .find(|w| w.pid == pid)
                .and_then(|w| w.exe_name.clone())
        }

        fn window_title(&self, hwnd: isize) -> Option<String> {
            self.windows.get(&hwnd).map(|w| w.title.clone())
        }

        fn is_process_identity_alive(&self, pid: u32, creation_time_100ns: u64) -> bool {
            creation_time_100ns != 0
                && self
                    .windows
                    .values()
                    .any(|w| w.pid == pid && w.creation_time_100ns == creation_time_100ns)
        }

        fn foreground_window(&self) -> Option<isize> {
            self.foreground
        }

        fn is_fullscreen(&self, hwnd: isize) -> bool {
            self.windows.get(&hwnd).is_some_and(|w| w.fullscreen)
        }

        fn full_detect(&mut self, _target: &CaptureTarget) -> Option<ResolvedActiveGame> {
            self.full_detect_calls += 1;
            self.next_full_result.clone()
        }
    }

    fn mk_resolved(
        hwnd: isize,
        pid: u32,
        created: u64,
        exe: &str,
        title: &str,
    ) -> ResolvedActiveGame {
        ResolvedActiveGame {
            hwnd,
            candidate: ActiveGameCandidate {
                pid,
                creation_time_100ns: created,
                exe_name: exe.to_string(),
            },
            title: title.to_string(),
        }
    }

    #[test]
    fn active_game_detector_reuses_valid_hwnd_and_invalidates_on_pid_reuse_close_title_and_target_change()
     {
        let target_a = CaptureTarget::WindowApp {
            exe_name: "cs2.exe".into(),
            title_hint: "Counter-Strike 2".into(),
        };
        let mut windows = HashMap::new();
        windows.insert(
            100,
            MockWindowState {
                capturable: true,
                pid: 4242,
                creation_time_100ns: 111_000,
                exe_name: Some("cs2.exe".into()),
                title: "Counter-Strike 2".into(),
                fullscreen: true,
            },
        );
        let mut probe = MockActiveGameProbe {
            windows,
            foreground: Some(100),
            next_full_result: Some(mk_resolved(
                100,
                4242,
                111_000,
                "cs2.exe",
                "Counter-Strike 2",
            )),
            full_detect_calls: 0,
            exe_name_queries: std::cell::Cell::new(0),
        };
        let mut detector = ActiveGameDetector::new();

        // 1. Cold tick performs 1 full scan; steady-state ticks reuse cache with 0 extra scans.
        let first = detector.detect_with_probe(&target_a, &mut probe).unwrap();
        assert_eq!(first.pid, 4242);
        assert_eq!(probe.full_detect_calls, 1);
        for _ in 0..10 {
            let hit = detector.detect_with_probe(&target_a, &mut probe).unwrap();
            assert_eq!(hit.pid, 4242);
        }
        assert_eq!(probe.full_detect_calls, 1);

        // 2. PID reuse (same HWND & PID, different process creation time) must invalidate cache.
        probe.windows.get_mut(&100).unwrap().creation_time_100ns = 222_000;
        probe.next_full_result = Some(mk_resolved(
            100,
            4242,
            222_000,
            "cs2.exe",
            "Counter-Strike 2",
        ));
        let reused = detector.detect_with_probe(&target_a, &mut probe).unwrap();
        assert_eq!(reused.creation_time_100ns, 222_000);
        assert_eq!(probe.full_detect_calls, 2);

        // 3. Window close & reopen with a new HWND must invalidate cache and attach new HWND.
        probe.windows.get_mut(&100).unwrap().capturable = false;
        probe.windows.insert(
            200,
            MockWindowState {
                capturable: true,
                pid: 5151,
                creation_time_100ns: 333_000,
                exe_name: Some("cs2.exe".into()),
                title: "Counter-Strike 2".into(),
                fullscreen: true,
            },
        );
        probe.foreground = Some(200);
        probe.next_full_result = Some(mk_resolved(
            200,
            5151,
            333_000,
            "cs2.exe",
            "Counter-Strike 2",
        ));
        let reopened = detector.detect_with_probe(&target_a, &mut probe).unwrap();
        assert_eq!(reopened.pid, 5151);
        assert_eq!(probe.full_detect_calls, 3);
        // Steady-state hit on reopened HWND.
        let _ = detector.detect_with_probe(&target_a, &mut probe).unwrap();
        assert_eq!(probe.full_detect_calls, 3);

        // 4. Title mismatch invalidates cached HWND and triggers full rescan.
        probe.windows.get_mut(&200).unwrap().title = "Settings".into();
        probe.next_full_result = Some(mk_resolved(200, 5151, 333_000, "cs2.exe", "Settings"));
        let _ = detector.detect_with_probe(&target_a, &mut probe).unwrap();
        assert_eq!(probe.full_detect_calls, 4);

        // 5. Target config change invalidates cache immediately even while previous HWND is valid.
        let target_b = CaptureTarget::WindowApp {
            exe_name: "valorant-win64-shipping.exe".into(),
            title_hint: "VALORANT".into(),
        };
        probe.windows.insert(
            300,
            MockWindowState {
                capturable: true,
                pid: 6262,
                creation_time_100ns: 444_000,
                exe_name: Some("valorant-win64-shipping.exe".into()),
                title: "VALORANT".into(),
                fullscreen: true,
            },
        );
        probe.foreground = Some(300);
        probe.next_full_result = Some(mk_resolved(
            300,
            6262,
            444_000,
            "valorant-win64-shipping.exe",
            "VALORANT",
        ));
        let switched = detector.detect_with_probe(&target_b, &mut probe).unwrap();
        assert_eq!(switched.pid, 6262);
        assert_eq!(switched.exe_name, "valorant-win64-shipping.exe");
        assert_eq!(probe.full_detect_calls, 5);
    }

    #[test]
    fn active_game_detector_promotes_splash_to_main_window_on_foreground_switch_and_ttl() {
        let target = CaptureTarget::WindowApp {
            exe_name: "game.exe".into(),
            title_hint: "My Game".into(),
        };
        let mut windows = HashMap::new();
        // Small launcher/splash window stays visible in the background throughout.
        windows.insert(
            100,
            MockWindowState {
                capturable: true,
                pid: 1000,
                creation_time_100ns: 10_000,
                exe_name: Some("game.exe".into()),
                title: "Launcher".into(),
                fullscreen: false,
            },
        );
        // Unrelated app (Discord) used to verify Alt-Tab neither invalidates nor thrashes lookups.
        windows.insert(
            900,
            MockWindowState {
                capturable: true,
                pid: 9000,
                creation_time_100ns: 90_000,
                exe_name: Some("discord.exe".into()),
                title: "Discord".into(),
                fullscreen: false,
            },
        );
        let mut probe = MockActiveGameProbe {
            windows,
            foreground: Some(100),
            next_full_result: Some(mk_resolved(100, 1000, 10_000, "game.exe", "Launcher")),
            full_detect_calls: 0,
            exe_name_queries: std::cell::Cell::new(0),
        };
        let mut detector = ActiveGameDetector::new();

        // 1. Cold tick caches small splash window (hwnd 100, pid 1000).
        let splash = detector.detect_with_probe(&target, &mut probe).unwrap();
        assert_eq!(splash.pid, 1000);
        assert_eq!(probe.full_detect_calls, 1);

        // 2. Alt-Tab to unrelated Discord window: exe queried once, cached as unrelated, 0 rescans.
        probe.foreground = Some(900);
        for _ in 0..5 {
            let hit = detector.detect_with_probe(&target, &mut probe).unwrap();
            assert_eq!(hit.pid, 1000);
        }
        assert_eq!(probe.full_detect_calls, 1);
        assert_eq!(probe.exe_name_queries.get(), 1);

        // 3. Real fullscreen game window (different PID, same exe_name) opens and takes foreground
        // while splash window 100 remains visible -> promotes IMMEDIATELY on that tick!
        probe.windows.insert(
            200,
            MockWindowState {
                capturable: true,
                pid: 2000,
                creation_time_100ns: 20_000,
                exe_name: Some("game.exe".into()),
                title: "My Game".into(),
                fullscreen: true,
            },
        );
        probe.foreground = Some(200);
        probe.next_full_result = Some(mk_resolved(200, 2000, 20_000, "game.exe", "My Game"));
        let promoted = detector.detect_with_probe(&target, &mut probe).unwrap();
        assert_eq!(promoted.pid, 2000);
        assert_eq!(probe.full_detect_calls, 2);

        // 4. Secondary options dialog of the SAME PID opens in foreground, but `full_detect` still
        // ranks main window 200 above dialog 201 -> checks once and does not thrash while open.
        probe.windows.insert(
            201,
            MockWindowState {
                capturable: true,
                pid: 2000,
                creation_time_100ns: 20_000,
                exe_name: Some("game.exe".into()),
                title: "Options".into(),
                fullscreen: false,
            },
        );
        probe.foreground = Some(201);
        let _ = detector.detect_with_probe(&target, &mut probe).unwrap();
        assert_eq!(probe.full_detect_calls, 3);
        for _ in 0..10 {
            let _ = detector.detect_with_probe(&target, &mut probe).unwrap();
        }
        assert_eq!(probe.full_detect_calls, 3);

        // 5. Background splash -> main window promotion without foreground focus change via
        // bounded periodic revalidation TTL (`ACTIVE_GAME_NON_FULLSCREEN_REVALIDATE_TICKS`).
        let mut bg_detector = ActiveGameDetector::new();
        let mut bg_windows = HashMap::new();
        bg_windows.insert(
            100,
            MockWindowState {
                capturable: true,
                pid: 1000,
                creation_time_100ns: 10_000,
                exe_name: Some("game.exe".into()),
                title: "Launcher".into(),
                fullscreen: false,
            },
        );
        let mut bg_probe = MockActiveGameProbe {
            windows: bg_windows,
            foreground: Some(100),
            next_full_result: Some(mk_resolved(100, 1000, 10_000, "game.exe", "Launcher")),
            full_detect_calls: 0,
            exe_name_queries: std::cell::Cell::new(0),
        };
        assert_eq!(
            bg_detector
                .detect_with_probe(&target, &mut bg_probe)
                .unwrap()
                .pid,
            1000
        );
        assert_eq!(bg_probe.full_detect_calls, 1);

        // Real game opens in the background (foreground stays on splash 100).
        bg_probe.windows.insert(
            300,
            MockWindowState {
                capturable: true,
                pid: 3000,
                creation_time_100ns: 30_000,
                exe_name: Some("game.exe".into()),
                title: "My Game".into(),
                fullscreen: true,
            },
        );
        bg_probe.next_full_result = Some(mk_resolved(300, 3000, 30_000, "game.exe", "My Game"));

        // Cached hits run for `ACTIVE_GAME_NON_FULLSCREEN_REVALIDATE_TICKS - 1` ticks.
        for _ in 1..ACTIVE_GAME_NON_FULLSCREEN_REVALIDATE_TICKS {
            let hit = bg_detector
                .detect_with_probe(&target, &mut bg_probe)
                .unwrap();
            assert_eq!(hit.pid, 1000);
        }
        assert_eq!(bg_probe.full_detect_calls, 1);

        // On the TTL boundary tick, periodic revalidation runs and promotes to main window 300.
        let bg_promoted = bg_detector
            .detect_with_probe(&target, &mut bg_probe)
            .unwrap();
        assert_eq!(bg_promoted.pid, 3000);
        assert_eq!(bg_probe.full_detect_calls, 2);

        // Fullscreen exact-hint window now uses the longer `ACTIVE_GAME_FULLSCREEN_REVALIDATE_TICKS`.
        bg_probe.foreground = Some(300);
        for _ in 1..ACTIVE_GAME_FULLSCREEN_REVALIDATE_TICKS {
            let hit = bg_detector
                .detect_with_probe(&target, &mut bg_probe)
                .unwrap();
            assert_eq!(hit.pid, 3000);
        }
        assert_eq!(bg_probe.full_detect_calls, 2);
        let _ = bg_detector
            .detect_with_probe(&target, &mut bg_probe)
            .unwrap();
        assert_eq!(bg_probe.full_detect_calls, 3);
    }

    #[test]
    fn active_game_detector_handles_minimized_and_restored_windows() {
        // 1. WindowApp target: minimizing drops cache and returns None; restoring re-attaches and
        // resumes cached hits cleanly.
        let win_target = CaptureTarget::WindowApp {
            exe_name: "cs2.exe".into(),
            title_hint: "Counter-Strike 2".into(),
        };
        let mut windows = HashMap::new();
        windows.insert(
            500,
            MockWindowState {
                capturable: true,
                pid: 7000,
                creation_time_100ns: 70_000,
                exe_name: Some("cs2.exe".into()),
                title: "Counter-Strike 2".into(),
                fullscreen: true,
            },
        );
        let mut probe = MockActiveGameProbe {
            windows,
            foreground: Some(500),
            next_full_result: Some(mk_resolved(
                500,
                7000,
                70_000,
                "cs2.exe",
                "Counter-Strike 2",
            )),
            full_detect_calls: 0,
            exe_name_queries: std::cell::Cell::new(0),
        };
        let mut detector = ActiveGameDetector::new();

        assert_eq!(
            detector
                .detect_with_probe(&win_target, &mut probe)
                .unwrap()
                .pid,
            7000
        );
        assert_eq!(probe.full_detect_calls, 1);

        // Minimize window (`IsIconic` -> `capturable = false`, `full_detect = None`).
        probe.windows.get_mut(&500).unwrap().capturable = false;
        probe.foreground = None;
        probe.next_full_result = None;
        assert!(
            detector
                .detect_with_probe(&win_target, &mut probe)
                .is_none()
        );
        assert_eq!(probe.full_detect_calls, 2);

        // Restore window -> re-attaches and subsequent ticks hit cache with 0 extra scans.
        probe.windows.get_mut(&500).unwrap().capturable = true;
        probe.foreground = Some(500);
        probe.next_full_result = Some(mk_resolved(
            500,
            7000,
            70_000,
            "cs2.exe",
            "Counter-Strike 2",
        ));
        let restored = detector.detect_with_probe(&win_target, &mut probe).unwrap();
        assert_eq!(restored.pid, 7000);
        assert_eq!(probe.full_detect_calls, 3);
        for _ in 0..5 {
            assert_eq!(
                detector
                    .detect_with_probe(&win_target, &mut probe)
                    .unwrap()
                    .pid,
                7000
            );
        }
        assert_eq!(probe.full_detect_calls, 3);

        // 2. PrimaryMonitor target: minimizing or leaving fullscreen invalidates immediately;
        // restoring to foreground fullscreen re-caches cleanly.
        let mon_target = CaptureTarget::PrimaryMonitor;
        let _ = detector.detect_with_probe(&mon_target, &mut probe).unwrap();
        assert_eq!(probe.full_detect_calls, 4);
        let _ = detector.detect_with_probe(&mon_target, &mut probe).unwrap();
        assert_eq!(probe.full_detect_calls, 4);

        // Leave fullscreen / minimize.
        probe.windows.get_mut(&500).unwrap().fullscreen = false;
        probe.next_full_result = None;
        assert!(
            detector
                .detect_with_probe(&mon_target, &mut probe)
                .is_none()
        );
        assert_eq!(probe.full_detect_calls, 5);

        // Restore fullscreen in foreground.
        probe.windows.get_mut(&500).unwrap().fullscreen = true;
        probe.next_full_result = Some(mk_resolved(
            500,
            7000,
            70_000,
            "cs2.exe",
            "Counter-Strike 2",
        ));
        assert_eq!(
            detector
                .detect_with_probe(&mon_target, &mut probe)
                .unwrap()
                .pid,
            7000
        );
        assert_eq!(probe.full_detect_calls, 6);
        assert_eq!(
            detector
                .detect_with_probe(&mon_target, &mut probe)
                .unwrap()
                .pid,
            7000
        );
        assert_eq!(probe.full_detect_calls, 6);
    }
}
