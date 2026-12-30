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
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    WS_EX_TOOLWINDOW,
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
            let need_exe = matches!(target, CaptureTarget::WindowApp { .. });
            let candidates = enumerate_capturable_windows(need_exe);
            let best = select_best_window_candidate(&candidates, target).ok_or_else(|| {
                CaptureError::TargetNotFound(format!("window:{}", target.display_label()))
            })?;
            // SAFETY: `best.hwnd` was returned by `EnumWindows`; `MONITOR_DEFAULTTOPRIMARY` guarantees a valid fallback.
            let monitor = unsafe { MonitorFromWindow(best.hwnd, MONITOR_DEFAULTTOPRIMARY) };
            Ok(ResolvedTarget::Window {
                hwnd: best.hwnd,
                monitor,
                title: best.title.clone(),
            })
        }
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
    title: String,
    exe_name: Option<String>,
    area: i64,
    is_foreground: bool,
}

struct WindowEnumCtx {
    self_pid: u32,
    foreground: HWND,
    query_exe: bool,
    candidates: Vec<WindowCandidate>,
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

        let mut pid = 0_u32;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid == 0 || pid == ctx.self_pid {
            return BOOL(1);
        }

        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0_u16; (len as usize) + 1];
        let written = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if written <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..written as usize])
            .trim()
            .to_string();
        if title.is_empty()
            || title == "Program Manager"
            || title == "Windows Input Experience"
            || title == "Wisp"
            || title == "Wisp HUD"
            || title == "Wisp Notification"
            || title == "Instant Replay"
        {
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

        let exe_name = if ctx.query_exe {
            query_process_basename(pid)
        } else {
            None
        };
        ctx.candidates.push(WindowCandidate {
            hwnd,
            title,
            exe_name,
            area: w.saturating_mul(h),
            is_foreground: hwnd == ctx.foreground,
        });
        BOOL(1)
    }

    let mut ctx = WindowEnumCtx {
        self_pid: unsafe { GetCurrentProcessId() },
        foreground: unsafe { GetForegroundWindow() },
        query_exe,
        candidates: Vec::new(),
    };
    let ptr = (&raw mut ctx) as isize;
    // SAFETY: `EnumWindows` invokes `collect_window` synchronously on the current thread before returning.
    unsafe {
        let _ = EnumWindows(Some(collect_window), LPARAM(ptr));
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
            title: title.to_string(),
            exe_name: exe.map(str::to_string),
            area: w * h,
            is_foreground: fg,
        }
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
