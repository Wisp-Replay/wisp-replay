use std::collections::HashMap;

use replay_core::CaptureTarget;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint,
    MonitorFromWindow,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, WS_EX_TOOLWINDOW,
};
use windows_core::BOOL;

use crate::sources::query_process_basename;
use crate::wgc::CaptureError;

/// Concrete Win32 target resolved from [`CaptureTarget`].
#[derive(Clone, Debug)]
pub enum ResolvedTarget {
    Monitor {
        hmonitor: HMONITOR,
        description: String,
    },
    Window {
        hwnd: HWND,
        monitor: HMONITOR,
        title: String,
    },
}

impl ResolvedTarget {
    #[must_use]
    pub const fn monitor(&self) -> HMONITOR {
        match *self {
            Self::Monitor { hmonitor, .. } => hmonitor,
            Self::Window { monitor, .. } => monitor,
        }
    }

    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Monitor { description, .. } => description,
            Self::Window { title, .. } => title,
        }
    }
}

/// Resolve a logical [`CaptureTarget`] into a live Win32 `HMONITOR` or `HWND`.
pub fn resolve_target(target: &CaptureTarget) -> Result<ResolvedTarget, CaptureError> {
    match target {
        CaptureTarget::PrimaryMonitor => {
            // SAFETY: `MonitorFromPoint` with `MONITOR_DEFAULTTOPRIMARY` always returns the primary
            // display monitor handle without dereferencing any pointers.
            let hmonitor =
                unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
            if hmonitor.is_invalid() {
                return Err(CaptureError::TargetNotFound("primary monitor".into()));
            }
            Ok(ResolvedTarget::Monitor {
                hmonitor,
                description: "primary monitor".into(),
            })
        }
        CaptureTarget::MonitorIndex(idx) => {
            let monitors = enumerate_monitors();
            let hmonitor = monitors
                .get(*idx)
                .copied()
                .ok_or_else(|| CaptureError::TargetNotFound(format!("monitor:{idx}")))?;
            Ok(ResolvedTarget::Monitor {
                hmonitor,
                description: format!("monitor:{idx}"),
            })
        }
        CaptureTarget::WindowTitleContains(_) | CaptureTarget::WindowApp { .. } => {
            let best = resolve_window_candidate(target).ok_or_else(|| {
                CaptureError::TargetNotFound(format!("window:{}", target.display_label()))
            })?;
            // SAFETY: `best.hwnd` was returned by `EnumWindows`; `MONITOR_DEFAULTTOPRIMARY` guarantees a valid fallback.
            let monitor = unsafe { MonitorFromWindow(best.hwnd, MONITOR_DEFAULTTOPRIMARY) };
            Ok(ResolvedTarget::Window {
                hwnd: best.hwnd,
                monitor,
                title: best.title,
            })
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedWindowCandidate {
    pub hwnd: HWND,
    pub pid: u32,
    pub title: String,
    pub exe_name: Option<String>,
}

pub(crate) fn resolve_window_candidate(target: &CaptureTarget) -> Option<ResolvedWindowCandidate> {
    let need_exe = matches!(
        target,
        CaptureTarget::WindowApp { exe_name, .. } if !exe_name.trim().is_empty()
    );
    let candidates = enumerate_capturable_windows(need_exe);
    let best = select_best_window_candidate(&candidates, target)?;
    Some(ResolvedWindowCandidate {
        hwnd: best.hwnd,
        pid: best.pid,
        title: best.title.clone(),
        exe_name: best.exe_name.clone(),
    })
}

pub(crate) fn is_excluded_window_title(title: &str) -> bool {
    title.is_empty()
        || title == "Program Manager"
        || title == "Windows Input Experience"
        || title == "Wisp"
        || title == "Wisp HUD"
        || title == "Wisp Notification"
        || title == "Instant Replay"
}

pub(crate) fn is_window_capturable(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    // SAFETY: Read-only Win32 window validity, visibility, bounds, and DWM cloaked checks.
    if !unsafe { IsWindow(Some(hwnd)).as_bool() }
        || !unsafe { IsWindowVisible(hwnd).as_bool() }
        || unsafe { IsIconic(hwnd).as_bool() }
    {
        return false;
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return false;
    }
    if (rect.right - rect.left) < 32 || (rect.bottom - rect.top) < 32 {
        return false;
    }
    let mut cloaked: u32 = 0;
    let dwm_res = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    };
    !(dwm_res.is_ok() && cloaked != 0)
}

pub(crate) fn read_window_title(hwnd: HWND) -> Option<String> {
    // SAFETY: Read-only `GetWindowTextW` retrieves the OS-cached title without cross-process send.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return None;
    }
    let needed = (len as usize) + 1;
    let title = if needed <= 256 {
        let mut stack_buf = [0_u16; 256];
        let written = unsafe { GetWindowTextW(hwnd, &mut stack_buf[..needed]) };
        if written <= 0 {
            return None;
        }
        String::from_utf16_lossy(&stack_buf[..written as usize])
    } else {
        let mut heap_buf = vec![0_u16; needed];
        let written = unsafe { GetWindowTextW(hwnd, &mut heap_buf) };
        if written <= 0 {
            return None;
        }
        String::from_utf16_lossy(&heap_buf[..written as usize])
    };
    let trimmed = title.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn enumerate_monitors() -> Vec<HMONITOR> {
    unsafe extern "system" fn collect_monitor(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        // SAFETY: `lparam` points to the live `Vec<HMONITOR>` stack variable for the duration of `EnumDisplayMonitors`.
        let list = unsafe { &mut *(lparam.0 as *mut Vec<HMONITOR>) };
        list.push(hmonitor);
        BOOL(1)
    }

    let mut monitors: Vec<HMONITOR> = Vec::new();
    let ptr = (&mut monitors as *mut Vec<HMONITOR>) as isize;
    // SAFETY: `EnumDisplayMonitors` invokes `collect_monitor` synchronously before returning,
    // so `monitors` remains exclusively borrowed for the callback lifetime.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(collect_monitor), LPARAM(ptr));
    }
    monitors
}

#[derive(Clone, Debug)]
struct WindowCandidate {
    hwnd: HWND,
    pid: u32,
    title: String,
    exe_name: Option<String>,
    area: i64,
    is_foreground: bool,
}

struct WindowEnumCtx {
    self_pid: u32,
    foreground: HWND,
    title_buf: Vec<u16>,
    candidates: Vec<WindowCandidate>,
}

fn populate_exe_names_with<F>(candidates: &mut [WindowCandidate], mut query_exe: F)
where
    F: FnMut(u32) -> Option<String>,
{
    let mut by_pid: HashMap<u32, Option<String>> = HashMap::new();
    for cand in candidates {
        let exe = by_pid
            .entry(cand.pid)
            .or_insert_with(|| query_exe(cand.pid));
        cand.exe_name = exe.clone();
    }
}

fn enumerate_capturable_windows(query_exe: bool) -> Vec<WindowCandidate> {
    unsafe extern "system" fn collect_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the live `WindowEnumCtx` stack variable for synchronous `EnumWindows`.
        let ctx = unsafe { &mut *(lparam.0 as *mut WindowEnumCtx) };

        // Skip invisible or minimized windows (minimized windows have 0x0 DWM surfaces and stall WGC).
        if !unsafe { IsWindowVisible(hwnd).as_bool() } || unsafe { IsIconic(hwnd).as_bool() } {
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
        if pid == 0 || pid == ctx.self_pid {
            return BOOL(1);
        }

        let mut rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return BOOL(1);
        }
        let w = i64::from(rect.right - rect.left);
        let h = i64::from(rect.bottom - rect.top);
        if w < 32 || h < 32 {
            return BOOL(1);
        }

        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let needed = (len as usize) + 1;
        if ctx.title_buf.len() < needed {
            ctx.title_buf.resize(needed, 0);
        }
        let written = unsafe { GetWindowTextW(hwnd, &mut ctx.title_buf[..needed]) };
        if written <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&ctx.title_buf[..written as usize])
            .trim()
            .to_string();
        if is_excluded_window_title(&title) {
            return BOOL(1);
        }

        // Run the cross-process DWM attribute query only after cheap visibility, bounds, and title
        // filters leave viable candidates.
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

        ctx.candidates.push(WindowCandidate {
            hwnd,
            pid,
            title,
            exe_name: None,
            area: w.saturating_mul(h),
            is_foreground: hwnd == ctx.foreground,
        });
        BOOL(1)
    }

    let mut ctx = WindowEnumCtx {
        self_pid: unsafe { GetCurrentProcessId() },
        foreground: unsafe { GetForegroundWindow() },
        title_buf: Vec::with_capacity(256),
        candidates: Vec::new(),
    };
    let ptr = (&raw mut ctx) as isize;
    // SAFETY: `EnumWindows` invokes `collect_window` synchronously on the current thread before returning.
    unsafe {
        let _ = EnumWindows(Some(collect_window), LPARAM(ptr));
    }

    // Defer process-image lookups until visibility/title/DWM filtering leaves viable candidates,
    // caching per PID so multi-window apps query each process at most once per scan.
    if query_exe && !ctx.candidates.is_empty() {
        populate_exe_names_with(&mut ctx.candidates, query_process_basename);
    }
    ctx.candidates
}

/// Rank visible capturable windows against `target`, preferring exact title + executable match,
/// then executable fallback when an app's title changes across sessions, and finally foreground /
/// largest area to avoid binding to tiny popup helpers.
fn select_best_window_candidate<'a>(
    candidates: &'a [WindowCandidate],
    target: &CaptureTarget,
) -> Option<&'a WindowCandidate> {
    match target {
        CaptureTarget::WindowTitleContains(needle) => {
            let needle_lower = needle.trim().to_ascii_lowercase();
            if needle_lower.is_empty() {
                return None;
            }
            candidates
                .iter()
                .filter_map(|cand| {
                    let title_lower = cand.title.to_ascii_lowercase();
                    if !title_lower.contains(&needle_lower) {
                        return None;
                    }
                    let exact = u8::from(title_lower == needle_lower);
                    let fg = u8::from(cand.is_foreground);
                    Some(((exact, fg, cand.area), cand))
                })
                .max_by_key(|(rank, _)| *rank)
                .map(|(_, cand)| cand)
        }
        CaptureTarget::WindowApp {
            exe_name,
            title_hint,
        } => {
            let exe_lower = exe_name.trim().to_ascii_lowercase();
            let title_lower = title_hint.trim().to_ascii_lowercase();
            if exe_lower.is_empty() && title_lower.is_empty() {
                return None;
            }
            candidates
                .iter()
                .filter_map(|cand| {
                    let cand_title_lower = cand.title.to_ascii_lowercase();
                    let exe_matches = !exe_lower.is_empty()
                        && cand
                            .exe_name
                            .as_deref()
                            .is_some_and(|e| e.eq_ignore_ascii_case(&exe_lower));
                    let title_exact = !title_lower.is_empty() && cand_title_lower == title_lower;
                    let title_contains =
                        !title_lower.is_empty() && cand_title_lower.contains(&title_lower);

                    let tier = if exe_matches && title_exact {
                        4_u8
                    } else if exe_matches && title_contains {
                        3_u8
                    } else if exe_matches {
                        2_u8
                    } else if (exe_lower.is_empty() || cand.exe_name.is_none()) && title_contains {
                        // Only fall back to title-only matching when no exe filter was specified or
                        // the candidate's process executable could not be queried (e.g. elevated game),
                        // so `chrome.exe` never hijacks `firefox.exe`.
                        1_u8
                    } else {
                        return None;
                    };
                    let fg = u8::from(cand.is_foreground);
                    Some(((tier, u8::from(title_exact), fg, cand.area), cand))
                })
                .max_by_key(|(rank, _)| *rank)
                .map(|(_, cand)| cand)
        }
        CaptureTarget::PrimaryMonitor | CaptureTarget::MonitorIndex(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_cand(
        id: isize,
        title: &str,
        exe: Option<&str>,
        w: i64,
        h: i64,
        fg: bool,
    ) -> WindowCandidate {
        WindowCandidate {
            hwnd: HWND(id as *mut core::ffi::c_void),
            pid: id as u32,
            title: title.to_string(),
            exe_name: exe.map(str::to_string),
            area: w * h,
            is_foreground: fg,
        }
    }

    #[test]
    fn populate_exe_names_caches_per_pid_across_many_windows() {
        let mut candidates = Vec::new();
        for i in 0..300_isize {
            let pid = match i % 3 {
                0 => 1001_u32,
                1 => 2002_u32,
                _ => 3003_u32,
            };
            candidates.push(WindowCandidate {
                hwnd: HWND((i + 1) as *mut core::ffi::c_void),
                pid,
                title: format!("Win #{i}"),
                exe_name: None,
                area: 200 * 150,
                is_foreground: false,
            });
        }

        let mut query_calls: HashMap<u32, usize> = HashMap::new();
        populate_exe_names_with(&mut candidates, |pid| {
            *query_calls.entry(pid).or_insert(0) += 1;
            match pid {
                1001 => Some("game.exe".into()),
                2002 => Some("chrome.exe".into()),
                // Simulate access-denied / PPL process returning `None` (must still cache miss).
                _ => None,
            }
        });

        assert_eq!(query_calls.len(), 3);
        assert_eq!(query_calls[&1001], 1);
        assert_eq!(query_calls[&2002], 1);
        assert_eq!(query_calls[&3003], 1);
        assert_eq!(candidates[0].exe_name.as_deref(), Some("game.exe"));
        assert_eq!(candidates[1].exe_name.as_deref(), Some("chrome.exe"));
        assert_eq!(candidates[2].exe_name, None);
    }

    #[test]
    fn window_app_reattaches_when_title_changes_across_reopen() {
        let target = CaptureTarget::WindowApp {
            exe_name: "chrome.exe".into(),
            title_hint: "YouTube - Google Chrome".into(),
        };
        let candidates = vec![
            mk_cand(
                1,
                "New Tab - Google Chrome",
                Some("chrome.exe"),
                1920,
                1080,
                false,
            ),
            mk_cand(
                2,
                "YouTube - Mozilla Firefox",
                Some("firefox.exe"),
                1920,
                1080,
                true,
            ),
        ];
        let picked =
            select_best_window_candidate(&candidates, &target).expect("should match chrome");
        assert_eq!(picked.hwnd.0 as isize, 1);
    }

    #[test]
    fn window_app_prefers_exact_title_within_same_exe_over_other_windows() {
        let target = CaptureTarget::WindowApp {
            exe_name: "chrome.exe".into(),
            title_hint: "YouTube - Google Chrome".into(),
        };
        let candidates = vec![
            mk_cand(
                1,
                "Docs - Google Chrome",
                Some("chrome.exe"),
                2560,
                1440,
                true,
            ),
            mk_cand(
                2,
                "YouTube - Google Chrome",
                Some("chrome.exe"),
                1280,
                720,
                false,
            ),
        ];
        let picked =
            select_best_window_candidate(&candidates, &target).expect("should match exact");
        assert_eq!(picked.hwnd.0 as isize, 2);
    }

    #[test]
    fn window_app_never_hijacks_different_known_exe_when_target_closed() {
        let target = CaptureTarget::WindowApp {
            exe_name: "chrome.exe".into(),
            title_hint: "YouTube".into(),
        };
        let candidates = vec![mk_cand(
            1,
            "YouTube - Mozilla Firefox",
            Some("firefox.exe"),
            1920,
            1080,
            true,
        )];
        assert!(select_best_window_candidate(&candidates, &target).is_none());
    }

    #[test]
    fn window_app_matches_elevated_window_with_unreadable_exe_by_title() {
        let target = CaptureTarget::WindowApp {
            exe_name: "VALORANT-Win64-Shipping.exe".into(),
            title_hint: "VALORANT".into(),
        };
        let candidates = vec![mk_cand(9, "VALORANT", None, 1920, 1080, true)];
        let picked =
            select_best_window_candidate(&candidates, &target).expect("should match elevated game");
        assert_eq!(picked.hwnd.0 as isize, 9);
    }

    #[test]
    fn window_title_contains_prefers_exact_and_largest_window() {
        let target = CaptureTarget::WindowTitleContains("VALORANT".into());
        let candidates = vec![
            mk_cand(1, "VALORANT Helper", None, 300, 200, false),
            mk_cand(2, "VALORANT", None, 1920, 1080, false),
        ];
        let picked = select_best_window_candidate(&candidates, &target).expect("should match");
        assert_eq!(picked.hwnd.0 as isize, 2);
    }
}
