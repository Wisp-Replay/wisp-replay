use replay_core::CaptureTarget;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, HDC, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint,
    MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextLengthW, GetWindowTextW, IsWindowVisible,
};
use windows_core::BOOL;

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
        CaptureTarget::WindowTitleContains(needle) => {
            let (hwnd, title) = find_window_by_title(needle)
                .ok_or_else(|| CaptureError::TargetNotFound(format!("window:{needle}")))?;
            // SAFETY: `hwnd` was returned by `EnumWindows`; `MONITOR_DEFAULTTOPRIMARY` guarantees a valid fallback.
            let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
            Ok(ResolvedTarget::Window {
                hwnd,
                monitor,
                title,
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

struct WindowSearch {
    needle_lower: String,
    found: Option<(HWND, String)>,
}

fn find_window_by_title(needle: &str) -> Option<(HWND, String)> {
    unsafe extern "system" fn match_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `IsWindowVisible` only inspects a Win32 window handle.
        if unsafe { !IsWindowVisible(hwnd).as_bool() } {
            return BOOL(1);
        }
        // SAFETY: `GetWindowTextLengthW` reads the title length for a valid `HWND`.
        let len = unsafe { GetWindowTextLengthW(hwnd) };
        if len <= 0 {
            return BOOL(1);
        }
        let mut buf = vec![0_u16; (len as usize) + 1];
        // SAFETY: `buf` has capacity `len + 1` UTF-16 code units.
        let written = unsafe { GetWindowTextW(hwnd, &mut buf) };
        if written <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..written as usize]);

        // SAFETY: `lparam` points to the live `WindowSearch` stack variable for the synchronous `EnumWindows` call.
        let state = unsafe { &mut *(lparam.0 as *mut WindowSearch) };
        if title.to_ascii_lowercase().contains(&state.needle_lower) {
            state.found = Some((hwnd, title));
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut search = WindowSearch {
        needle_lower: needle.to_ascii_lowercase(),
        found: None,
    };
    let ptr = (&mut search as *mut WindowSearch) as isize;
    // SAFETY: `EnumWindows` invokes `match_window` synchronously on the current thread before returning.
    unsafe {
        let _ = EnumWindows(Some(match_window), LPARAM(ptr));
    }
    search.found
}
