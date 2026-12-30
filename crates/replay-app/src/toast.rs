//! Lightweight native Win32 floating pop-up notification window.
//!
//! Runs on its own low-overhead message loop (`0%` CPU / `0` GPU contexts when hidden), works
//! independently whether the main Instant Replay overlay is open or hidden in the tray, never
//! steals focus (`WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP`
//! with `MA_NOACTIVATE`), supports 4 corner presets (`Top-Left`, `Top-Right`, `Bottom-Left`,
//! `Bottom-Right`) AND direct drag-anywhere placement across monitors, and auto-dismisses
//! cleanly after 5 seconds.

use std::cell::RefCell;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use replay_core::{AppConfig, NotificationPosition, ToastMessage, ToastTone};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    DeleteObject, DrawTextW, EnumDisplayMonitors, FillRect, FrameRect, GetMonitorInfoW, HDC, HFONT,
    HMONITOR, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
    MonitorFromWindow, SelectObject, SetBkMode, SetTextColor, TRANSPARENT, ValidateRect,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetForegroundWindow,
    GetMessageW, GetWindowRect, HWND_TOPMOST, IDC_HAND, IDC_SIZEALL, IsWindowVisible, KillTimer,
    LoadCursorW, MA_NOACTIVATE, MONITORINFOF_PRIMARY, MSG, PostMessageW, PostQuitMessage, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetCursor, SetTimer, SetWindowPos, ShowWindow, TranslateMessage, WM_ACTIVATE, WM_APP,
    WM_CAPTURECHANGED, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_NCACTIVATE, WM_PAINT, WM_SETCURSOR, WM_TIMER, WM_WINDOWPOSCHANGING,
};
use windows_core::BOOL;

use crate::dcomp_presenter::DCompPresenter;
use crate::tray::{active_monitor_info, active_monitor_rects, open_in_windows_shell};
use crate::win32_util::{
    BeginPaintGuard, DibCache, WindowThreadGuard, create_dcomp_popup_window, create_gdi_font,
    dpi_key, dpi_scale, draw_filled_button, enforce_noactivate_windowpos, extract_mouse_xy,
    is_exclusive_d3d_fullscreen, monitor_dpi_scale, move_topmost_window_noactivate, pt_in_rect,
    request_mouse_leave_tracking, rgb, sync_capture_exclusion_cached, to_wide_slice,
};

const TOAST_CLASS_NAME: &str = "WispToastWindow";
const TOAST_WINDOW_TITLE: &str = "Wisp Notification";

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APP_SHOW_TOAST: u32 = WM_APP + 21;
const WM_APP_SYNC_SETTINGS: u32 = WM_APP + 22;
const WM_APP_QUIT: u32 = WM_APP + 23;

const TIMER_ANIM_ID: usize = 1;
const TIMER_TICK_MS: u32 = 33;
const FADE_OUT_MS: f64 = 260.0;
const TOAST_PEAK_ALPHA: u8 = 252;

const TOAST_LOGICAL_W: f32 = 420.0;
const TOAST_LOGICAL_H: f32 = 72.0;

/// Callback invoked when the user finishes dragging the floating notification to custom `(x, y)`
/// virtual-screen coordinates so the app persists `NotificationPosition::Custom`.
pub type ToastMovedFn = Arc<dyn Fn(i32, i32) + Send + Sync>;

#[derive(Clone, Copy, Debug)]
struct ToastSettings {
    enabled: bool,
    position: NotificationPosition,
    custom_x: Option<i32>,
    custom_y: Option<i32>,
    exclude_from_capture: bool,
}

struct ToastSharedState {
    settings: Mutex<ToastSettings>,
    pending_msg: Mutex<Option<ToastMessage>>,
    on_moved: ToastMovedFn,
}

static TOAST_SHARED: OnceLock<Arc<ToastSharedState>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum HitZone {
    #[default]
    Body,
    Close,
    Primary,
    Folder,
}

struct ToastFonts {
    dpi: u32,
    badge: HFONT,
    title: HFONT,
    sub: HFONT,
    btn: HFONT,
    close: HFONT,
}

impl ToastFonts {
    fn create(scale: f32) -> Self {
        let sc = |v: f32| -> i32 { (v * scale).round() as i32 };
        Self {
            dpi: dpi_key(scale),
            badge: create_gdi_font(sc(11.0), 700, "Consolas"),
            title: create_gdi_font(sc(13.5), 600, "Segoe UI"),
            sub: create_gdi_font(sc(11.0), 400, "Consolas"),
            btn: create_gdi_font(sc(10.5), 700, "Consolas"),
            close: create_gdi_font(sc(16.0), 700, "Segoe UI"),
        }
    }

    fn ensure(slot: &mut Option<Self>, scale: f32) -> &Self {
        let dpi = dpi_key(scale);
        if slot.as_ref().is_none_or(|f| f.dpi != dpi) {
            *slot = Some(Self::create(scale));
        }
        slot.as_ref().expect("ToastFonts initialized")
    }
}

impl Drop for ToastFonts {
    fn drop(&mut self) {
        // SAFETY: Every HFONT was created via `create_gdi_font` and deselected prior to drop.
        unsafe {
            for f in [self.badge, self.title, self.sub, self.btn, self.close] {
                let _ = DeleteObject(f.into());
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ToastVisualKey {
    dpi: u32,
    alpha: u8,
    hover_zone: HitZone,
    bar_fill_px: i32,
}

fn toast_bar_fill_px(remaining_ms: f64, duration_ms: f64, track_w: i32) -> i32 {
    if track_w <= 0 || duration_ms <= 0.0 {
        return 0;
    }
    let frac = (remaining_ms / duration_ms).clamp(0.0, 1.0);
    ((track_w as f64) * frac).round() as i32
}

fn toast_timer_needs_repaint(
    hovered: bool,
    dragging: bool,
    last_painted: Option<ToastVisualKey>,
    next: ToastVisualKey,
) -> bool {
    if last_painted == Some(next) {
        return false;
    }
    // When hovered/dragging, timer does not advance countdown; only repaint if something else
    // (initial paint, DPI, alpha, or hover zone) differs from the last painted frame.
    let _ = (hovered, dragging);
    true
}

#[derive(Default)]
struct ToastLocalState {
    active: Option<ToastMessage>,
    duration_ms: f64,
    remaining_ms: f64,
    last_tick: Option<Instant>,
    alpha: u8,
    hovered: bool,
    hover_zone: HitZone,
    tracking_mouse: bool,
    dragging: bool,
    drag_moved: bool,
    applied_capture_excluded: bool,
    render_scale: f32,
    drag_start_cursor: POINT,
    drag_start_win: POINT,
    close_rect: RECT,
    primary_rect: RECT,
    folder_rect: RECT,
    dcomp: DCompPresenter,
    dib: DibCache,
    fonts: Option<ToastFonts>,
    last_render_key: Option<ToastVisualKey>,
    last_track_w: i32,
}

impl ToastLocalState {
    /// Release all DirectComposition, GDI DIB, and cached HFONT handles (`0 B` idle RAM).
    fn release_render_cache(&mut self) {
        self.dcomp.release();
        self.dib.release();
        self.fonts = None;
        self.last_render_key = None;
        self.last_track_w = 0;
    }
}

thread_local! {
    static LOCAL_STATE: RefCell<ToastLocalState> = RefCell::new(ToastLocalState::default());
}

/// Handle to the dedicated floating Win32 pop-up notification thread.
pub struct ToastGuard {
    guard: WindowThreadGuard,
}

impl ToastGuard {
    /// Spawn the hidden Win32 floating pop-up notification window on its own message thread.
    pub fn spawn(initial_cfg: &AppConfig, on_moved: ToastMovedFn) -> Self {
        let shared = Arc::new(ToastSharedState {
            settings: Mutex::new(ToastSettings {
                enabled: initial_cfg.notifications_enabled,
                position: initial_cfg.notification_position,
                custom_x: initial_cfg.notification_custom_x,
                custom_y: initial_cfg.notification_custom_y,
                exclude_from_capture: initial_cfg.exclude_overlay_from_capture,
            }),
            pending_msg: Mutex::new(None),
            on_moved,
        });
        let _ = TOAST_SHARED.set(shared);

        let hwnd_slot = Arc::new(Mutex::new(None));
        let hwnd_bg = Arc::clone(&hwnd_slot);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let join = thread::Builder::new()
            .name("win32-toast".into())
            .spawn(move || run_toast_loop(hwnd_bg, ready_tx))
            .expect("failed to spawn Win32 toast thread");
        // Wait for `CreateWindowExW` to publish `hwnd_slot` (or fail) so immediate `show()`
        // calls and early `stop()/Drop` never race against startup or deadlock on `join()`.
        let _ = ready_rx.recv();

        Self {
            guard: WindowThreadGuard::new(hwnd_slot, join, WM_APP_QUIT),
        }
    }

    /// Show a floating screen pop-up notification (auto-dismisses after 5 seconds by default).
    pub fn show(&self, msg: ToastMessage) {
        let Some(shared) = TOAST_SHARED.get() else {
            return;
        };
        let enabled = shared
            .settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enabled;
        if !enabled && !msg.force_show {
            return;
        }
        *shared
            .pending_msg
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg);
        self.guard.post(WM_APP_SHOW_TOAST);
    }

    /// Sync notification toggle, corner/custom placement, and capture-exclusion affinity live.
    pub fn sync_settings(
        &self,
        enabled: bool,
        position: NotificationPosition,
        custom_x: Option<i32>,
        custom_y: Option<i32>,
        exclude_from_capture: bool,
    ) {
        if let Some(shared) = TOAST_SHARED.get() {
            *shared
                .settings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = ToastSettings {
                enabled,
                position,
                custom_x,
                custom_y,
                exclude_from_capture,
            };
        }
        self.guard.post(WM_APP_SYNC_SETTINGS);
    }

    pub fn sync_from_config(&self, cfg: &AppConfig) {
        self.sync_settings(
            cfg.notifications_enabled,
            cfg.notification_position,
            cfg.notification_custom_x,
            cfg.notification_custom_y,
            cfg.exclude_overlay_from_capture,
        );
    }

    pub fn stop(mut self) {
        self.guard.stop();
    }
}

fn run_toast_loop(hwnd_slot: Arc<Mutex<Option<isize>>>, ready_tx: std::sync::mpsc::SyncSender<()>) {
    // SAFETY: Standard Win32 popup window class registration and blocking message pump.
    unsafe {
        let Ok(hwnd) = create_dcomp_popup_window(
            TOAST_CLASS_NAME,
            TOAST_WINDOW_TITLE,
            Some(toast_wnd_proc),
            TOAST_LOGICAL_W as i32,
            TOAST_LOGICAL_H as i32,
        ) else {
            warn!("failed to create Win32 floating notification window");
            let _ = ready_tx.send(());
            return;
        };

        if let Some(shared) = TOAST_SHARED.get() {
            let ex = shared
                .settings
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .exclude_from_capture;
            apply_display_affinity(hwnd, ex);
        }

        *hwnd_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hwnd.0 as isize);
        let _ = ready_tx.send(());

        // Flush any toast queued before the message loop began.
        if let Some(shared) = TOAST_SHARED.get()
            && shared
                .pending_msg
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        {
            let _ = PostMessageW(Some(hwnd), WM_APP_SHOW_TOAST, WPARAM(0), LPARAM(0));
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        *hwnd_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

fn apply_display_affinity(hwnd: HWND, exclude: bool) {
    LOCAL_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        sync_capture_exclusion_cached(hwnd, &mut st.applied_capture_excluded, exclude);
    });
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MonitorSnapshot {
    id: isize,
    rc_monitor: RECT,
    rc_work: RECT,
    is_primary: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ToastPlacement {
    /// Display at `(x, y)` on a safe monitor (either the normal active/custom monitor, or a
    /// secondary non-game monitor when True Exclusive Fullscreen is active on the game monitor).
    Show {
        x: i32,
        y: i32,
        rerouted_secondary: bool,
    },
    /// Silently skip showing the visual pop-up to prevent Alt-Tabbing a single-monitor True-FSE game.
    SuppressForExclusiveFullscreen,
}

unsafe extern "system" fn enum_monitors_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let out = lparam.0 as *mut Vec<MonitorSnapshot>;
    if out.is_null() {
        return BOOL(0);
    }
    let mut mi = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: Read-only Win32 monitor geometry query on the enumerated `HMONITOR`.
    if unsafe { GetMonitorInfoW(hmon, &mut mi).as_bool() } {
        // SAFETY: `lparam` points to the caller's stack `Vec<MonitorSnapshot>` for the duration of `EnumDisplayMonitors`.
        unsafe {
            (*out).push(MonitorSnapshot {
                id: hmon.0 as isize,
                rc_monitor: mi.rcMonitor,
                rc_work: mi.rcWork,
                is_primary: (mi.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
    }
    BOOL(1)
}

fn enumerate_monitors() -> Vec<MonitorSnapshot> {
    let mut monitors = Vec::new();
    // SAFETY: Standard Win32 display monitor enumeration; `monitors` outlives the synchronous callback.
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitors_proc),
            LPARAM((&mut monitors as *mut Vec<MonitorSnapshot>) as isize),
        );
    }
    monitors
}

fn foreground_monitor_id(own_hwnd: HWND) -> Option<isize> {
    // SAFETY: Read-only Win32 foreground window & monitor lookup.
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg == own_hwnd {
            return None;
        }
        let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        (!hmon.0.is_null()).then_some(hmon.0 as isize)
    }
}

fn place_in_bounds(
    bounds: RECT,
    phys_w: i32,
    phys_h: i32,
    scale: f32,
    position: NotificationPosition,
) -> (i32, i32) {
    let margin = (20.0 * scale).round() as i32;
    let left_x = bounds.left + margin;
    let right_x = (bounds.right - phys_w - margin).max(left_x);
    let top_y = bounds.top + margin;
    let bottom_y = (bounds.bottom - phys_h - margin).max(top_y);

    match position {
        NotificationPosition::TopLeft => (left_x, top_y),
        NotificationPosition::TopRight | NotificationPosition::Custom => (right_x, top_y),
        NotificationPosition::BottomLeft => (left_x, bottom_y),
        NotificationPosition::BottomRight => (right_x, bottom_y),
    }
}

fn clamp_to_rect(cx: i32, cy: i32, phys_w: i32, phys_h: i32, mon: RECT) -> (i32, i32) {
    let max_x = (mon.right - phys_w).max(mon.left);
    let max_y = (mon.bottom - phys_h).max(mon.top);
    (cx.clamp(mon.left, max_x), cy.clamp(mon.top, max_y))
}

struct ToastPlacementQuery<'a> {
    monitors: &'a [MonitorSnapshot],
    fg_monitor_id: Option<isize>,
    exclusive_d3d_fs: bool,
    force_show: bool,
    active_fallback: Option<(RECT, RECT, bool)>,
    phys_w: i32,
    phys_h: i32,
    scale: f32,
    settings: ToastSettings,
}

fn resolve_toast_placement(q: &ToastPlacementQuery<'_>) -> ToastPlacement {
    let monitors = q.monitors;
    let fg_monitor_id = q.fg_monitor_id;
    let exclusive_d3d_fs = q.exclusive_d3d_fs;
    let force_show = q.force_show;
    let active_fallback = q.active_fallback;
    let phys_w = q.phys_w;
    let phys_h = q.phys_h;
    let scale = q.scale;
    let settings = q.settings;
    // True-FSE Anti-Alt-Tab Guard: showing an external HWND on an exclusive Direct3D fullscreen
    // monitor forces Windows to Alt-Tab the game. Route to a non-game monitor when available, or
    // silently suppress the visual pop-up on single-monitor setups while keeping background saves.
    if exclusive_d3d_fs && !force_show {
        if let Some(fg_id) = fg_monitor_id {
            if settings.position == NotificationPosition::Custom
                && let (Some(cx), Some(cy)) = (settings.custom_x, settings.custom_y)
                && let Some(safe_mon) = monitors.iter().find(|m| {
                    m.id != fg_id && pt_in_rect(m.rc_monitor, cx + phys_w / 2, cy + phys_h / 2)
                })
            {
                let (x, y) = clamp_to_rect(cx, cy, phys_w, phys_h, safe_mon.rc_monitor);
                return ToastPlacement::Show {
                    x,
                    y,
                    rerouted_secondary: false,
                };
            }

            if let Some(secondary) = monitors
                .iter()
                .filter(|m| m.id != fg_id)
                .min_by_key(|m| if m.is_primary { 0_u8 } else { 1_u8 })
            {
                let (x, y) =
                    place_in_bounds(secondary.rc_work, phys_w, phys_h, scale, settings.position);
                return ToastPlacement::Show {
                    x,
                    y,
                    rerouted_secondary: true,
                };
            }
        }
        return ToastPlacement::SuppressForExclusiveFullscreen;
    }

    if settings.position == NotificationPosition::Custom
        && let (Some(cx), Some(cy)) = (settings.custom_x, settings.custom_y)
    {
        let center_x = cx + phys_w / 2;
        let center_y = cy + phys_h / 2;
        if let Some(mon) = monitors
            .iter()
            .find(|m| pt_in_rect(m.rc_monitor, center_x, center_y))
            .or_else(|| {
                monitors.iter().min_by_key(|m| {
                    let dx = center_x - center_x.clamp(m.rc_monitor.left, m.rc_monitor.right);
                    let dy = center_y - center_y.clamp(m.rc_monitor.top, m.rc_monitor.bottom);
                    i64::from(dx) * i64::from(dx) + i64::from(dy) * i64::from(dy)
                })
            })
        {
            let (x, y) = clamp_to_rect(cx, cy, phys_w, phys_h, mon.rc_monitor);
            return ToastPlacement::Show {
                x,
                y,
                rerouted_secondary: false,
            };
        }
        return ToastPlacement::Show {
            x: cx,
            y: cy,
            rerouted_secondary: false,
        };
    }

    let margin = (20.0 * scale).round() as i32;
    let Some((rc_mon, rc_work, fg_fullscreen)) = active_fallback else {
        return ToastPlacement::Show {
            x: margin,
            y: margin,
            rerouted_secondary: false,
        };
    };
    let bounds = if fg_fullscreen { rc_mon } else { rc_work };
    let (x, y) = place_in_bounds(bounds, phys_w, phys_h, scale, settings.position);
    ToastPlacement::Show {
        x,
        y,
        rerouted_secondary: false,
    }
}

fn compute_toast_placement(
    hwnd: HWND,
    phys_w: i32,
    phys_h: i32,
    scale: f32,
    settings: ToastSettings,
    force_show: bool,
) -> ToastPlacement {
    let exclusive_fs = is_exclusive_d3d_fullscreen();
    let monitors = enumerate_monitors();
    let fg_mon = foreground_monitor_id(hwnd);
    let active_fallback = active_monitor_rects(Some(hwnd));

    // When not suppressed by True-FSE and `monitors` happens to be empty, preserve Win32's
    // `MonitorFromPoint` fallback for `Custom` coordinates.
    if !exclusive_fs
        && monitors.is_empty()
        && settings.position == NotificationPosition::Custom
        && let (Some(cx), Some(cy)) = (settings.custom_x, settings.custom_y)
    {
        // SAFETY: Read-only Win32 monitor lookup.
        unsafe {
            let center = POINT {
                x: cx + phys_w / 2,
                y: cy + phys_h / 2,
            };
            let hmon = MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                let (x, y) = clamp_to_rect(cx, cy, phys_w, phys_h, mi.rcMonitor);
                return ToastPlacement::Show {
                    x,
                    y,
                    rerouted_secondary: false,
                };
            }
        }
    }

    resolve_toast_placement(&ToastPlacementQuery {
        monitors: &monitors,
        fg_monitor_id: fg_mon,
        exclusive_d3d_fs: exclusive_fs,
        force_show,
        active_fallback,
        phys_w,
        phys_h,
        scale,
        settings,
    })
}

fn position_and_show_toast(hwnd: HWND, show: bool, force_show: bool) -> bool {
    let Some(shared) = TOAST_SHARED.get() else {
        return false;
    };
    let settings = *shared
        .settings
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    apply_display_affinity(hwnd, settings.exclude_from_capture);

    let scale = active_monitor_info(Some(hwnd))
        .map_or_else(
            || dpi_scale(hwnd),
            |m| monitor_dpi_scale(m.hmon, Some(hwnd)),
        )
        .clamp(0.5, 4.0);
    let phys_w = (TOAST_LOGICAL_W * scale).round() as i32;
    let phys_h = (TOAST_LOGICAL_H * scale).round() as i32;
    let (x, y) = match compute_toast_placement(hwnd, phys_w, phys_h, scale, settings, force_show) {
        ToastPlacement::Show {
            x,
            y,
            rerouted_secondary,
        } => {
            if rerouted_secondary {
                debug!(
                    x,
                    y,
                    "routed toast notification to secondary monitor to avoid True Exclusive Fullscreen Alt-Tab"
                );
            }
            (x, y)
        }
        ToastPlacement::SuppressForExclusiveFullscreen => {
            return false;
        }
    };

    LOCAL_STATE.with(|cell| {
        cell.borrow_mut().render_scale = scale;
    });

    // SAFETY: Positions while hidden, commits the initial DirectComposition visual before
    // `SWP_SHOWWINDOW`, and reveals atomically without activation or focus transfer.
    unsafe {
        let was_visible = IsWindowVisible(hwnd).as_bool();
        if show && !was_visible {
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                phys_w,
                phys_h,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            );
            render_toast_frame(hwnd, phys_w, phys_h, scale);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
            let _ = ValidateRect(Some(hwnd), None);
        } else {
            let mut flags = SWP_NOACTIVATE | SWP_NOOWNERZORDER;
            if show {
                flags |= SWP_SHOWWINDOW;
            }
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, phys_w, phys_h, flags);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
    true
}

fn dismiss_toast(hwnd: HWND) {
    LOCAL_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.active = None;
        st.hovered = false;
        st.hover_zone = HitZone::Body;
        st.tracking_mouse = false;
        st.dragging = false;
        st.drag_moved = false;
        st.last_tick = None;
        st.release_render_cache();
    });
    // SAFETY: Stops animation timer and hides our own popup HWND.
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_ANIM_ID);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn hit_test_zone(st: &ToastLocalState, x: i32, y: i32) -> HitZone {
    if pt_in_rect(st.close_rect, x, y) {
        HitZone::Close
    } else if pt_in_rect(st.primary_rect, x, y) {
        HitZone::Primary
    } else if pt_in_rect(st.folder_rect, x, y) {
        HitZone::Folder
    } else {
        HitZone::Body
    }
}

unsafe extern "system" fn toast_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCACTIVATE => LRESULT(1),
        WM_ACTIVATE => LRESULT(0),
        WM_WINDOWPOSCHANGING => {
            // SAFETY: Enforces `SWP_NOACTIVATE` on every Win32 window-pos transition so toasts
            // never steal focus or trigger game focus-loss minimization.
            unsafe { enforce_noactivate_windowpos(lparam) };
            LRESULT(0)
        }
        WM_CAPTURECHANGED => {
            LOCAL_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                st.dragging = false;
                st.drag_moved = false;
            });
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_APP_SHOW_TOAST => {
            let next = TOAST_SHARED.get().and_then(|s| {
                s.pending_msg
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            });
            if let Some(toast) = next {
                let dur = f64::from(toast.effective_duration_ms());
                let force_show = toast.force_show;
                let badge = toast.badge.clone();
                let title = toast.title.clone();
                LOCAL_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    st.active = Some(toast);
                    st.duration_ms = dur;
                    st.remaining_ms = dur;
                    st.last_tick = Some(Instant::now());
                    st.alpha = TOAST_PEAK_ALPHA;
                    st.hover_zone = HitZone::Body;
                    st.last_render_key = None;
                });
                if position_and_show_toast(hwnd, true, force_show) {
                    unsafe {
                        let _ = SetTimer(Some(hwnd), TIMER_ANIM_ID, TIMER_TICK_MS, None);
                    }
                } else {
                    info!(
                        badge = %badge,
                        title = %title,
                        "suppressed visual toast over single-monitor True Exclusive Fullscreen to prevent Alt-Tab"
                    );
                    dismiss_toast(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_APP_SYNC_SETTINGS => {
            if let Some(shared) = TOAST_SHARED.get() {
                let settings = *shared
                    .settings
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                apply_display_affinity(hwnd, settings.exclude_from_capture);
                if unsafe { IsWindowVisible(hwnd).as_bool() } {
                    let force_show = LOCAL_STATE.with(|cell| {
                        let mut st = cell.borrow_mut();
                        st.last_render_key = None;
                        st.active.as_ref().is_some_and(|a| a.force_show)
                    });
                    if !position_and_show_toast(hwnd, false, force_show) {
                        dismiss_toast(hwnd);
                    }
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_ANIM_ID {
                let mut should_hide = false;
                let mut needs_repaint = false;
                LOCAL_STATE.with(|cell| {
                    let mut st = cell.borrow_mut();
                    if st.active.is_none() {
                        should_hide = true;
                        return;
                    }
                    let scale = if st.render_scale > 0.0 {
                        st.render_scale
                    } else {
                        dpi_scale(hwnd)
                    };
                    let dpi = dpi_key(scale);
                    let default_track_w = ((TOAST_LOGICAL_W * scale).round() as i32 - 2).max(1);
                    let now = Instant::now();
                    let dt = st.last_tick.map_or(f64::from(TIMER_TICK_MS), |t| {
                        now.saturating_duration_since(t).as_secs_f64() * 1000.0
                    });
                    st.last_tick = Some(now);

                    if !st.hovered && !st.dragging {
                        st.remaining_ms = (st.remaining_ms - dt).max(0.0);
                    }
                    if st.remaining_ms <= 0.0 {
                        should_hide = true;
                        return;
                    }
                    let target_alpha = if st.remaining_ms < FADE_OUT_MS {
                        ((st.remaining_ms / FADE_OUT_MS).clamp(0.0, 1.0)
                            * f64::from(TOAST_PEAK_ALPHA))
                        .round() as u8
                    } else {
                        TOAST_PEAK_ALPHA
                    };
                    if target_alpha != st.alpha {
                        st.alpha = target_alpha;
                    }
                    let track_w = if st.last_track_w > 0 {
                        st.last_track_w
                    } else {
                        default_track_w
                    };
                    let next_key = ToastVisualKey {
                        dpi,
                        alpha: st.alpha,
                        hover_zone: st.hover_zone,
                        bar_fill_px: toast_bar_fill_px(st.remaining_ms, st.duration_ms, track_w),
                    };
                    needs_repaint = toast_timer_needs_repaint(
                        st.hovered,
                        st.dragging,
                        st.last_render_key,
                        next_key,
                    );
                });
                if should_hide {
                    dismiss_toast(hwnd);
                } else if needs_repaint {
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (mx, my) = extract_mouse_xy(lparam);
            let mut need_track = false;
            let mut drag_pos: Option<(i32, i32)> = None;
            let mut zone_changed = false;

            LOCAL_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                st.hovered = true;
                if !st.tracking_mouse {
                    st.tracking_mouse = true;
                    need_track = true;
                }
                if st.dragging {
                    let mut cur = POINT::default();
                    if unsafe { GetCursorPos(&mut cur).is_ok() } {
                        let dx = cur.x - st.drag_start_cursor.x;
                        let dy = cur.y - st.drag_start_cursor.y;
                        if dx.abs() > 3 || dy.abs() > 3 {
                            st.drag_moved = true;
                        }
                        drag_pos = Some((st.drag_start_win.x + dx, st.drag_start_win.y + dy));
                    }
                } else {
                    let next_zone = hit_test_zone(&st, mx, my);
                    if next_zone != st.hover_zone {
                        st.hover_zone = next_zone;
                        zone_changed = true;
                    }
                }
            });

            if need_track {
                request_mouse_leave_tracking(hwnd);
            }
            if let Some((nx, ny)) = drag_pos {
                move_topmost_window_noactivate(hwnd, nx, ny);
            } else if zone_changed {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            LOCAL_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                st.hovered = false;
                st.tracking_mouse = false;
                st.hover_zone = HitZone::Body;
                st.last_tick = Some(Instant::now());
            });
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let zone = LOCAL_STATE.with(|cell| {
                let st = cell.borrow();
                if st.dragging {
                    HitZone::Body
                } else {
                    st.hover_zone
                }
            });
            let cursor_id = match zone {
                HitZone::Body => IDC_SIZEALL,
                HitZone::Close | HitZone::Primary | HitZone::Folder => IDC_HAND,
            };
            unsafe {
                if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let (mx, my) = extract_mouse_xy(lparam);
            enum ClickOutcome {
                Close,
                OpenPath(std::path::PathBuf),
                StartDrag,
            }
            let outcome = LOCAL_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                match hit_test_zone(&st, mx, my) {
                    HitZone::Close => ClickOutcome::Close,
                    HitZone::Primary => st
                        .active
                        .as_ref()
                        .and_then(|a| a.primary_action.as_ref())
                        .map_or(ClickOutcome::StartDrag, |act| {
                            ClickOutcome::OpenPath(act.path.clone())
                        }),
                    HitZone::Folder => st
                        .active
                        .as_ref()
                        .and_then(|a| a.folder_path.as_ref())
                        .map_or(ClickOutcome::StartDrag, |dir| {
                            ClickOutcome::OpenPath(dir.clone())
                        }),
                    HitZone::Body => {
                        let mut cur = POINT::default();
                        let mut wr = RECT::default();
                        let _ = unsafe { GetCursorPos(&mut cur) };
                        let _ = unsafe { GetWindowRect(hwnd, &mut wr) };
                        st.dragging = true;
                        st.drag_moved = false;
                        st.drag_start_cursor = cur;
                        st.drag_start_win = POINT {
                            x: wr.left,
                            y: wr.top,
                        };
                        ClickOutcome::StartDrag
                    }
                }
            });

            match outcome {
                ClickOutcome::Close => dismiss_toast(hwnd),
                ClickOutcome::OpenPath(path) => {
                    open_in_windows_shell(&path);
                    dismiss_toast(hwnd);
                }
                ClickOutcome::StartDrag => unsafe {
                    SetCapture(hwnd);
                },
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let mut moved_to: Option<(i32, i32)> = None;
            LOCAL_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if st.dragging {
                    st.dragging = false;
                    if st.drag_moved {
                        let mut wr = RECT::default();
                        if unsafe { GetWindowRect(hwnd, &mut wr).is_ok() } {
                            moved_to = Some((wr.left, wr.top));
                        }
                        st.remaining_ms = st.duration_ms.max(5000.0);
                        st.last_tick = Some(Instant::now());
                        st.alpha = 255;
                        st.last_render_key = None;
                    }
                    st.drag_moved = false;
                }
            });
            unsafe {
                let _ = ReleaseCapture();
            }
            if let Some((x, y)) = moved_to {
                debug!(x, y, "saved custom dragged notification position");
                if let Some(shared) = TOAST_SHARED.get() {
                    {
                        let mut s = shared
                            .settings
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        s.position = NotificationPosition::Custom;
                        s.custom_x = Some(x);
                        s.custom_y = Some(y);
                    }
                    (shared.on_moved)(x, y);
                }
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            paint_toast(hwnd);
            LRESULT(0)
        }
        WM_APP_QUIT => {
            dismiss_toast(hwnd);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            LOCAL_STATE.with(|cell| {
                cell.borrow_mut().release_render_cache();
            });
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn tone_colors(tone: ToastTone) -> (COLORREF, COLORREF, COLORREF, COLORREF) {
    // Returns (card_bg, border_and_accent, pill_bg, pill_text)
    match tone {
        ToastTone::Success => (
            rgb(11, 29, 20),
            rgb(34, 197, 94),
            rgb(14, 54, 34),
            rgb(52, 211, 153),
        ),
        ToastTone::Info => (
            rgb(16, 16, 32),
            rgb(112, 116, 255),
            rgb(30, 29, 72),
            rgb(145, 148, 255),
        ),
        ToastTone::Warning => (
            rgb(30, 21, 9),
            rgb(217, 119, 6),
            rgb(58, 38, 10),
            rgb(251, 191, 36),
        ),
        ToastTone::Error => (
            rgb(36, 13, 17),
            rgb(220, 38, 38),
            rgb(64, 18, 26),
            rgb(252, 165, 165),
        ),
    }
}

fn paint_toast(hwnd: HWND) {
    let paint = BeginPaintGuard::begin(hwnd);
    let scale = LOCAL_STATE.with(|cell| {
        let cached = cell.borrow().render_scale;
        if cached > 0.0 {
            cached
        } else {
            dpi_scale(hwnd)
        }
    });
    render_toast_frame(hwnd, paint.width(), paint.height(), scale);
}

fn render_toast_frame(hwnd: HWND, w: i32, h: i32, scale: f32) {
    let sc = |v: f32| -> i32 { (v * scale).round() as i32 };

    // SAFETY: Renders offscreen 32-bit BGRA DIB (reused while visible) and presents via
    // DirectComposition Flip-Model MPO; cached fonts are deselected before returning and freed on dismiss.
    LOCAL_STATE.with(|cell| {
        let st = &mut *cell.borrow_mut();
        let Some(dib) = st.dib.ensure(w, h) else {
            return;
        };
        let w = dib.width();
        let h = dib.height();
        let cr = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let mem_dc = dib.dc();

        unsafe {
            let Some(toast) = st.active.clone() else {
                let bg = CreateSolidBrush(rgb(9, 9, 11));
                FillRect(mem_dc, &cr, bg);
                let _ = DeleteObject(bg.into());
                st.last_render_key = None;
                let dib_slice = dib.flush_and_pixels();
                let alpha = st.alpha;
                let _ = st
                    .dcomp
                    .present_bgra(hwnd, dib_slice, w as u32, h as u32, alpha);
                return;
            };

            let fonts = ToastFonts::ensure(&mut st.fonts, scale);
            let badge_font = fonts.badge;
            let title_font = fonts.title;
            let sub_font = fonts.sub;
            let btn_font = fonts.btn;
            let close_font = fonts.close;

            let (card_bg, accent, pill_bg, pill_text) = tone_colors(toast.tone);
            let bg_brush = CreateSolidBrush(card_bg);
            FillRect(mem_dc, &cr, bg_brush);
            let _ = DeleteObject(bg_brush.into());

            // Left 4px semantic accent stripe
            let stripe_rect = RECT {
                left: 0,
                top: 0,
                right: sc(4.0).max(3),
                bottom: h,
            };
            let accent_brush = CreateSolidBrush(accent);
            FillRect(mem_dc, &stripe_rect, accent_brush);

            // Outer hairline border
            FrameRect(mem_dc, &cr, accent_brush);

            let _ = SetBkMode(mem_dc, TRANSPARENT);

            // ── Top Row: Badge Pill + Title + Close × ────────────────────────────────────────
            let badge_chars = toast.badge.chars().count().clamp(4, 16) as f32;
            let badge_w = sc((badge_chars * 7.2 + 16.0).clamp(58.0, 128.0));
            let badge_rect = RECT {
                left: sc(13.0),
                top: sc(10.0),
                right: sc(13.0) + badge_w,
                bottom: sc(30.0),
            };
            let pill_brush = CreateSolidBrush(pill_bg);
            FillRect(mem_dc, &badge_rect, pill_brush);
            FrameRect(mem_dc, &badge_rect, accent_brush);
            let _ = DeleteObject(pill_brush.into());

            let old_font = SelectObject(mem_dc, badge_font.into());
            SetTextColor(mem_dc, pill_text);
            let mut badge_wtext = to_wide_slice(&toast.badge);
            let mut badge_tr = badge_rect;
            DrawTextW(
                mem_dc,
                &mut badge_wtext,
                &mut badge_tr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            // Close × button rect
            let close_rect = RECT {
                left: w - sc(30.0),
                top: sc(8.0),
                right: w - sc(6.0),
                bottom: sc(32.0),
            };
            st.close_rect = close_rect;
            if st.hover_zone == HitZone::Close {
                let h_brush = CreateSolidBrush(rgb(42, 42, 58));
                FillRect(mem_dc, &close_rect, h_brush);
                let _ = DeleteObject(h_brush.into());
            }
            SelectObject(mem_dc, close_font.into());
            SetTextColor(
                mem_dc,
                if st.hover_zone == HitZone::Close {
                    rgb(255, 255, 255)
                } else {
                    rgb(180, 180, 196)
                },
            );
            let mut close_wtext = to_wide_slice("×");
            let mut close_tr = close_rect;
            DrawTextW(
                mem_dc,
                &mut close_wtext,
                &mut close_tr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );

            // Title text (between badge and ×)
            let mut title_rect = RECT {
                left: badge_rect.right + sc(9.0),
                top: sc(9.0),
                right: close_rect.left - sc(6.0),
                bottom: sc(31.0),
            };
            SelectObject(mem_dc, title_font.into());
            SetTextColor(mem_dc, rgb(248, 248, 250));
            let mut title_wtext = to_wide_slice(&toast.title);
            DrawTextW(
                mem_dc,
                &mut title_wtext,
                &mut title_rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            // ── Bottom Row: Subtitle + Optional [PLAY/OPEN] & [FOLDER] Buttons ───────────────
            let mut right_edge = w - sc(12.0);
            let btn_top = sc(38.0);
            let btn_bottom = sc(60.0);

            if toast.folder_path.is_some() {
                let f_rect = RECT {
                    left: right_edge - sc(58.0),
                    top: btn_top,
                    right: right_edge,
                    bottom: btn_bottom,
                };
                st.folder_rect = f_rect;
                draw_filled_button(
                    mem_dc,
                    f_rect,
                    if st.hover_zone == HitZone::Folder {
                        rgb(38, 38, 54)
                    } else {
                        rgb(22, 22, 32)
                    },
                    rgb(64, 64, 86),
                    rgb(224, 224, 236),
                    btn_font,
                    "FOLDER",
                );
                right_edge = f_rect.left - sc(6.0);
            } else {
                st.folder_rect = RECT::default();
            }

            if let Some(ref act) = toast.primary_action {
                let p_rect = RECT {
                    left: right_edge - sc(52.0),
                    top: btn_top,
                    right: right_edge,
                    bottom: btn_bottom,
                };
                st.primary_rect = p_rect;
                draw_filled_button(
                    mem_dc,
                    p_rect,
                    if st.hover_zone == HitZone::Primary {
                        rgb(99, 102, 241)
                    } else {
                        rgb(79, 70, 229)
                    },
                    rgb(129, 132, 255),
                    rgb(255, 255, 255),
                    btn_font,
                    &act.label,
                );
                right_edge = p_rect.left - sc(8.0);
            } else {
                st.primary_rect = RECT::default();
            }

            // Subtitle text
            let mut sub_rect = RECT {
                left: sc(13.0),
                top: sc(38.0),
                right: right_edge,
                bottom: sc(60.0),
            };
            SelectObject(mem_dc, sub_font.into());
            SetTextColor(mem_dc, rgb(176, 176, 194));
            let mut sub_wtext = to_wide_slice(&toast.subtitle);
            DrawTextW(
                mem_dc,
                &mut sub_wtext,
                &mut sub_rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            // ── Bottom 3px Auto-Dismiss Progress Bar ─────────────────────────────────────────
            let bar_h = sc(3.0).max(2);
            let bar_track = RECT {
                left: 1,
                top: h - bar_h - 1,
                right: w - 1,
                bottom: h - 1,
            };
            let track_brush = CreateSolidBrush(rgb(26, 26, 38));
            FillRect(mem_dc, &bar_track, track_brush);
            let _ = DeleteObject(track_brush.into());

            let track_w = bar_track.right - bar_track.left;
            let fill_w = toast_bar_fill_px(st.remaining_ms, st.duration_ms, track_w);
            if fill_w > 0 {
                let bar_fill = RECT {
                    left: bar_track.left,
                    top: bar_track.top,
                    right: (bar_track.left + fill_w).min(bar_track.right),
                    bottom: bar_track.bottom,
                };
                FillRect(mem_dc, &bar_fill, accent_brush);
            }

            // Restore stock font & release per-paint brush
            SelectObject(mem_dc, old_font);
            let _ = DeleteObject(accent_brush.into());

            st.last_track_w = track_w;
            st.last_render_key = Some(ToastVisualKey {
                dpi: dpi_key(scale),
                alpha: st.alpha,
                hover_zone: st.hover_zone,
                bar_fill_px: fill_w,
            });
        }

        let dib_slice = dib.flush_and_pixels();
        let alpha = st.alpha;
        let _ = st
            .dcomp
            .present_bgra(hwnd, dib_slice, w as u32, h as u32, alpha);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    fn mon(id: isize, x0: i32, w: i32, h: i32, is_primary: bool) -> MonitorSnapshot {
        MonitorSnapshot {
            id,
            rc_monitor: rect(x0, 0, x0 + w, h),
            rc_work: rect(x0, 0, x0 + w, h - 40),
            is_primary,
        }
    }

    fn base_settings(position: NotificationPosition) -> ToastSettings {
        ToastSettings {
            enabled: true,
            position,
            custom_x: None,
            custom_y: None,
            exclude_from_capture: true,
        }
    }

    #[test]
    fn single_monitor_true_fse_suppresses_visual_toast_to_prevent_alt_tab() {
        let primary = mon(1, 0, 1920, 1080, true);
        let placement = resolve_toast_placement(&ToastPlacementQuery {
            monitors: &[primary],
            fg_monitor_id: Some(1),
            exclusive_d3d_fs: true,
            force_show: false,
            active_fallback: Some((primary.rc_monitor, primary.rc_work, true)),
            phys_w: 420,
            phys_h: 72,
            scale: 1.0,
            settings: base_settings(NotificationPosition::TopRight),
        });
        assert_eq!(placement, ToastPlacement::SuppressForExclusiveFullscreen);
    }

    #[test]
    fn multi_monitor_true_fse_routes_toast_to_non_game_monitor() {
        let primary = mon(1, 0, 1920, 1080, true);
        let secondary = mon(2, 1920, 1920, 1080, false);
        let placement = resolve_toast_placement(&ToastPlacementQuery {
            monitors: &[primary, secondary],
            fg_monitor_id: Some(1),
            exclusive_d3d_fs: true,
            force_show: false,
            active_fallback: Some((primary.rc_monitor, primary.rc_work, true)),
            phys_w: 420,
            phys_h: 72,
            scale: 1.0,
            settings: base_settings(NotificationPosition::TopRight),
        });
        assert_eq!(
            placement,
            ToastPlacement::Show {
                x: 1920 + 1920 - 420 - 20,
                y: 20,
                rerouted_secondary: true,
            }
        );
    }

    #[test]
    fn multi_monitor_true_fse_preserves_custom_position_already_on_safe_monitor() {
        let primary = mon(1, 0, 1920, 1080, true);
        let secondary = mon(2, 1920, 1920, 1080, false);
        let mut settings = base_settings(NotificationPosition::Custom);
        settings.custom_x = Some(2100);
        settings.custom_y = Some(120);

        let placement = resolve_toast_placement(&ToastPlacementQuery {
            monitors: &[primary, secondary],
            fg_monitor_id: Some(1),
            exclusive_d3d_fs: true,
            force_show: false,
            active_fallback: Some((primary.rc_monitor, primary.rc_work, true)),
            phys_w: 420,
            phys_h: 72,
            scale: 1.0,
            settings,
        });
        assert_eq!(
            placement,
            ToastPlacement::Show {
                x: 2100,
                y: 120,
                rerouted_secondary: false,
            }
        );
    }

    #[test]
    fn windowed_fullscreen_shows_normally_on_active_monitor() {
        let primary = mon(1, 0, 1920, 1080, true);
        let placement = resolve_toast_placement(&ToastPlacementQuery {
            monitors: &[primary],
            fg_monitor_id: Some(1),
            exclusive_d3d_fs: false,
            force_show: false,
            active_fallback: Some((primary.rc_monitor, primary.rc_work, true)),
            phys_w: 420,
            phys_h: 72,
            scale: 1.0,
            settings: base_settings(NotificationPosition::TopRight),
        });
        assert_eq!(
            placement,
            ToastPlacement::Show {
                x: 1920 - 420 - 20,
                y: 20,
                rerouted_secondary: false,
            }
        );
    }

    #[test]
    fn toast_timer_skips_repaints_while_hovered_or_dragging_and_paints_on_change() {
        let k0 = ToastVisualKey {
            dpi: 96,
            alpha: TOAST_PEAK_ALPHA,
            hover_zone: HitZone::Body,
            bar_fill_px: toast_bar_fill_px(4000.0, 5000.0, 418),
        };
        // Initial frame must paint.
        assert!(toast_timer_needs_repaint(false, false, None, k0));

        // While hovered or dragging with unchanged visual state, timer skips 100% of repaints (0 Hz).
        assert!(!toast_timer_needs_repaint(true, false, Some(k0), k0));
        assert!(!toast_timer_needs_repaint(false, true, Some(k0), k0));

        // Progress bar advancing by >= 1 pixel triggers repaint.
        let k_prog = ToastVisualKey {
            bar_fill_px: toast_bar_fill_px(3967.0, 5000.0, 418),
            ..k0
        };
        assert_ne!(k_prog.bar_fill_px, k0.bar_fill_px);
        assert!(toast_timer_needs_repaint(false, false, Some(k0), k_prog));

        // Alpha fade or hover zone change triggers repaint.
        let k_fade = ToastVisualKey { alpha: 180, ..k0 };
        assert!(toast_timer_needs_repaint(false, false, Some(k0), k_fade));
        let k_hover = ToastVisualKey {
            hover_zone: HitZone::Close,
            ..k0
        };
        assert!(toast_timer_needs_repaint(true, false, Some(k0), k_hover));
    }

    #[test]
    fn toast_render_cache_reuses_invalidates_on_dpi_and_frees_on_dismiss() {
        let mut st = ToastLocalState::default();
        assert!(!st.dib.is_allocated());
        assert!(st.fonts.is_none());

        let f1 = ToastFonts::ensure(&mut st.fonts, 1.0).title;
        let f2 = ToastFonts::ensure(&mut st.fonts, 1.0).title;
        assert_eq!(f1, f2, "identical DPI must reuse cached ToastFonts");
        assert!(st.dib.ensure(420, 72).is_some());
        st.last_track_w = 418;
        st.last_render_key = Some(ToastVisualKey {
            dpi: 96,
            alpha: TOAST_PEAK_ALPHA,
            hover_zone: HitZone::Body,
            bar_fill_px: 418,
        });

        let f3 = ToastFonts::ensure(&mut st.fonts, 1.5).title;
        assert_eq!(st.fonts.as_ref().map(|f| f.dpi), Some(144));
        assert_ne!(f1, f3, "DPI change must recreate ToastFonts");

        st.release_render_cache();
        assert!(!st.dib.is_allocated());
        assert!(st.fonts.is_none());
        assert!(st.last_render_key.is_none());
        assert_eq!(st.last_track_w, 0);
    }
}
