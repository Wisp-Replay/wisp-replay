//! Ultra-lightweight native Win32 Minimal Overlay HUD (`Alt+X`).
//!
//! Renders the sleek Obsidian Grid floating bar (`1024 × 84`) into an offscreen 32-bit GDI DIB
//! presented via DirectComposition Flip-Model MPO (`WS_EX_NOREDIRECTIONBITMAP`) with **zero**
//! OpenGL / `eframe` / `winit` overhead:
//! - Eliminates `nvoglv64.dll` (~46 MB) + `nvgpucomp64.dll` (~94 MB) from the resident daemon.
//! - Uses `0%` CPU when hidden (pure blocking `GetMessageW`, zero `ControlFlow::Poll` spin).
//! - Always opens dead-center at the top-middle of the active display (`WS_EX_TOPMOST |
//!   WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` + `MA_NOACTIVATE`), never stealing focus from games.
//! - Clicking **SETTINGS** or **CLIPS** hides the HUD and opens/focuses the standalone desktop
//!   Settings & Clips App Window on demand.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;

use replay_core::{
    AppConfig, EngineCommand, EngineHandle, EngineState, EngineStatus, MicInputMode,
    UpdaterStatusSnapshot, VideoCodec, format_mm_ss,
};
use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreatePen, CreateSolidBrush, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, Ellipse, FillRect, FrameRect,
    HFONT, InvalidateRect, PS_SOLID, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    ValidateRect,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetForegroundWindow,
    GetMessageW, GetWindowRect, HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_SIZEALL, IsWindowVisible,
    KillTimer, LoadCursorW, MA_NOACTIVATE, MSG, PostQuitMessage, SW_HIDE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SetCursor, SetTimer,
    SetWindowPos, ShowWindow, TranslateMessage, WM_ACTIVATE, WM_APP, WM_CAPTURECHANGED, WM_DESTROY,
    WM_DPICHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_NCACTIVATE, WM_PAINT, WM_SETCURSOR, WM_TIMER, WM_WINDOWPOSCHANGING,
};

use crate::continuous_rec::format_rec_duration;
use crate::dcomp_presenter::DCompPresenter;
use crate::engine::{
    dispatch_bookmark, dispatch_manual_save, dispatch_screenshot, dispatch_short_save,
    dispatch_toggle_recording,
};
use crate::tray::active_monitor_info;
use crate::win32_util::{
    BeginPaintGuard, DibCache, WindowThreadGuard, create_dcomp_popup_window, create_gdi_font,
    dpi_key, dpi_scale, draw_filled_button as draw_button, enforce_noactivate_windowpos,
    extract_mouse_xy, is_exclusive_d3d_fullscreen, is_window_above, monitor_dpi_scale,
    move_topmost_window_noactivate, pt_in_rect, request_mouse_leave_tracking, rgb,
    sync_capture_exclusion_cached, to_wide_slice, window_monitor,
};

const HUD_CLASS_NAME: &str = "WispMinimalHud";
const HUD_WINDOW_TITLE: &str = "Wisp HUD";

const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_APP_SHOW: u32 = WM_APP + 31;
const WM_APP_HIDE: u32 = WM_APP + 32;
const WM_APP_TOGGLE: u32 = WM_APP + 33;
const WM_APP_SYNC_AFFINITY: u32 = WM_APP + 34;
const WM_APP_QUIT: u32 = WM_APP + 35;

const TIMER_REFRESH_ID: usize = 1;
const TIMER_REFRESH_MS: u32 = 150;
// Sub-opaque alpha keeps DWM compositing the HUD as a premultiplied DirectComposition layer over
// Windowed Fullscreen / Borderless and Fullscreen Optimizations (FSO) surfaces.
const HUD_ALPHA: u8 = 250;

const HUD_LOGICAL_W: f32 = 1024.0;
const HUD_LOGICAL_H: f32 = 84.0;
const HUD_NOTICE_LOGICAL_H: f32 = 30.0;

/// Callback invoked when the user clicks `SETTINGS` or `CLIPS` on the Minimal HUD to open or
/// focus the full standalone Settings & Clips desktop app window on the requested tab.
pub type OpenAppWindowFn = Arc<dyn Fn(&str) + Send + Sync>;

struct HudSharedState {
    handle: EngineHandle,
    on_open_app_window: OpenAppWindowFn,
    exclude_from_capture: AtomicBool,
    last_mic_enabled_mode: Mutex<MicInputMode>,
}

static HUD_SHARED: OnceLock<Arc<HudSharedState>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum HudHit {
    #[default]
    DragBar,
    LiveBtn,
    OffBtn,
    RecBtn,
    ShortBtn,
    LongBtn,
    ShotBtn,
    MarkBtn,
    MicBtn,
    ClipsBtn,
    SettingsBtn,
    CloseBtn,
    DismissNoticeBtn,
}

struct HudFonts {
    dpi: u32,
    brand: HFONT,
    mono_lg: HFONT,
    mono_btn: HFONT,
    mono_sm: HFONT,
    close: HFONT,
    notice: HFONT,
}

impl HudFonts {
    fn create(scale: f32) -> Self {
        let sc = |v: f32| -> i32 { (v * scale).round() as i32 };
        Self {
            dpi: dpi_key(scale),
            brand: create_gdi_font(sc(18.0), 700, "Segoe UI"),
            mono_lg: create_gdi_font(sc(14.5), 700, "Consolas"),
            mono_btn: create_gdi_font(sc(11.0), 700, "Consolas"),
            mono_sm: create_gdi_font(sc(11.0), 400, "Consolas"),
            close: create_gdi_font(sc(17.0), 700, "Segoe UI"),
            notice: create_gdi_font(sc(12.0), 600, "Segoe UI"),
        }
    }

    fn ensure(slot: &mut Option<Self>, scale: f32) -> &Self {
        let dpi = dpi_key(scale);
        if slot.as_ref().is_none_or(|f| f.dpi != dpi) {
            *slot = Some(Self::create(scale));
        }
        slot.as_ref().expect("HudFonts initialized")
    }
}

impl Drop for HudFonts {
    fn drop(&mut self) {
        // SAFETY: Every HFONT was created via `create_gdi_font` and deselected prior to drop.
        unsafe {
            for f in [
                self.brand,
                self.mono_lg,
                self.mono_btn,
                self.mono_sm,
                self.close,
                self.notice,
            ] {
                let _ = DeleteObject(f.into());
            }
        }
    }
}

/// Visual render key for skipping no-op 150ms HUD timer repaints when nothing visually changed.
#[derive(Clone, Debug, Eq, PartialEq)]
struct HudRenderKey {
    dpi: u32,
    hover: HudHit,
    show_exclusive_fs_notice: bool,
    replay_buffering: bool,
    state_tag: u8,
    state_detail: Option<String>,
    buffered_secs: u16,
    target_lookback_secs: u16,
    lit_ticks: u8,
    clip_save_enabled: bool,
    update_dot: u8,
    mic_mode: MicInputMode,
    capture_desktop_audio: bool,
    sys_audio_hot: bool,
    mic_audio_hot: bool,
    active_bookmarks: usize,
    short_clip_secs: u16,
    long_clip_secs: u16,
    is_recording: bool,
    recording_starting: bool,
    recording_elapsed_secs: u64,
    recording_mb_tenths: u64,
    active_codec: VideoCodec,
    cpu_tenths: i32,
    ram_mb_rounded: i32,
    vram_mb_rounded: i32,
    buf_mb_tenths: i32,
    dropped_frames: u64,
    conflict_first: Option<String>,
    conflict_count: usize,
    overlay_hotkey: String,
}

impl HudRenderKey {
    fn from_state(
        status: &EngineStatus,
        cfg: &AppConfig,
        upd: &UpdaterStatusSnapshot,
        hover: HudHit,
        show_exclusive_fs_notice: bool,
        dpi: u32,
    ) -> Self {
        let (state_tag, state_detail) = match &status.state {
            EngineState::Stopped => (0, None),
            EngineState::Starting => (1, None),
            EngineState::Running => (2, None),
            EngineState::WaitingForTarget(target) => (3, Some(target.clone())),
            EngineState::Error(err) => (4, Some(err.clone())),
        };
        let fill_frac = if status.target_lookback_secs > 0 {
            (status.buffered_secs as f32 / f32::from(status.target_lookback_secs)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let lit_ticks = ((fill_frac * 10.0).round() as usize).min(10) as u8;
        let save_enabled = matches!(status.state, EngineState::Running) && status.replay_buffering;
        let clip_save_enabled =
            save_enabled && status.buffer_gop_count > 0 && status.buffered_secs >= 0.5;
        let update_dot = if !upd.has_available_update() {
            0
        } else if matches!(upd.phase, replay_core::UpdaterPhase::ReadyToRestart { .. }) {
            2
        } else {
            1
        };
        let recording_elapsed_secs = if status.is_recording && !status.recording_starting {
            status.recording_elapsed_secs.max(0.0).floor() as u64
        } else {
            0
        };
        let recording_mb_tenths = if status.is_recording {
            ((status.recording_bytes as f64 / (1024.0 * 1024.0)) * 10.0).round() as u64
        } else {
            0
        };
        let conflicts = status.conflicting_hotkeys(cfg);
        let conflict_first = conflicts.first().map(|(_, hk)| hk.to_ascii_uppercase());
        let conflict_count = conflicts.len();
        Self {
            dpi,
            hover,
            show_exclusive_fs_notice,
            replay_buffering: status.replay_buffering,
            state_tag,
            state_detail,
            buffered_secs: status.buffered_secs as u16,
            target_lookback_secs: status.target_lookback_secs,
            lit_ticks,
            clip_save_enabled,
            update_dot,
            mic_mode: cfg.mic_mode,
            capture_desktop_audio: cfg.capture_desktop_audio,
            sys_audio_hot: status.system_audio_db > -55.0,
            mic_audio_hot: status.mic_audio_db > -55.0,
            active_bookmarks: status.active_bookmarks,
            short_clip_secs: cfg.short_clip_secs,
            long_clip_secs: cfg.effective_long_clip_secs(),
            is_recording: status.is_recording,
            recording_starting: status.recording_starting,
            recording_elapsed_secs,
            recording_mb_tenths,
            active_codec: status.active_codec,
            cpu_tenths: (status.cpu_pct * 10.0).round() as i32,
            ram_mb_rounded: status.ram_mb.round() as i32,
            vram_mb_rounded: status.vram_mb.round() as i32,
            buf_mb_tenths: (status.buffer_mb * 10.0).round() as i32,
            dropped_frames: status.dropped_frames,
            conflict_first,
            conflict_count,
            overlay_hotkey: cfg.overlay_hotkey.trim().to_ascii_uppercase(),
        }
    }
}

fn hud_timer_should_repaint(last_painted: Option<&HudRenderKey>, next: &HudRenderKey) -> bool {
    last_painted != Some(next)
}

#[derive(Default)]
struct HudLocalState {
    hover: HudHit,
    tracking_mouse: bool,
    dragging: bool,
    applied_capture_excluded: bool,
    show_exclusive_fs_notice: bool,
    exclusive_fs_notice_dismissed: bool,
    render_scale: f32,
    drag_start_cursor: POINT,
    drag_start_win: POINT,
    r_live: RECT,
    r_off: RECT,
    r_rec: RECT,
    r_short: RECT,
    r_long: RECT,
    dcomp: DCompPresenter,
    dib: DibCache,
    fonts: Option<HudFonts>,
    last_render_key: Option<HudRenderKey>,
    r_shot: RECT,
    r_mark: RECT,
    r_mic: RECT,
    r_clips: RECT,
    r_settings: RECT,
    r_close: RECT,
    r_dismiss_notice: RECT,
}

impl HudLocalState {
    /// Release all DirectComposition, GDI DIB, and cached HFONT handles (`0 B` idle RAM).
    fn release_render_cache(&mut self) {
        self.dcomp.release();
        self.dib.release();
        self.fonts = None;
        self.last_render_key = None;
    }
}

thread_local! {
    static HUD_LOCAL: RefCell<HudLocalState> = RefCell::new(HudLocalState::default());
}

/// Handle to the native Win32 Minimal Overlay HUD thread (`0%` CPU when hidden, zero OpenGL).
pub struct HudGuard {
    guard: WindowThreadGuard,
}

impl HudGuard {
    pub fn spawn(
        handle: EngineHandle,
        exclude_from_capture: bool,
        start_visible: bool,
        on_open_app_window: OpenAppWindowFn,
    ) -> Self {
        let init_mic = handle.config().mic_mode;
        let last_mic = if init_mic.is_enabled() {
            init_mic
        } else {
            MicInputMode::AlwaysOn
        };
        let shared = Arc::new(HudSharedState {
            handle,
            on_open_app_window,
            exclude_from_capture: AtomicBool::new(exclude_from_capture),
            last_mic_enabled_mode: Mutex::new(last_mic),
        });
        let _ = HUD_SHARED.set(shared);

        let hwnd_slot = Arc::new(Mutex::new(None));
        let hwnd_bg = Arc::clone(&hwnd_slot);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let join = thread::Builder::new()
            .name("win32-hud".into())
            .spawn(move || run_hud_loop(hwnd_bg, start_visible, ready_tx))
            .expect("failed to spawn Win32 HUD thread");
        let _ = ready_rx.recv();

        Self {
            guard: WindowThreadGuard::new(hwnd_slot, join, WM_APP_QUIT),
        }
    }

    pub fn show(&self) {
        self.guard.post(WM_APP_SHOW);
    }

    pub fn toggle(&self) {
        self.guard.post(WM_APP_TOGGLE);
    }

    pub fn set_capture_excluded(&self, excluded: bool) {
        if let Some(shared) = HUD_SHARED.get() {
            shared
                .exclude_from_capture
                .store(excluded, Ordering::SeqCst);
        }
        self.guard.post(WM_APP_SYNC_AFFINITY);
    }

    pub fn stop(mut self) {
        self.guard.stop();
    }
}

fn apply_affinity(hwnd: HWND) {
    let excluded = HUD_SHARED
        .get()
        .is_some_and(|s| s.exclude_from_capture.load(Ordering::SeqCst));
    HUD_LOCAL.with(|cell| {
        let mut st = cell.borrow_mut();
        sync_capture_exclusion_cached(hwnd, &mut st.applied_capture_excluded, excluded);
    });
}

/// Compute top-center HUD physical placement `(x, y, phys_w, phys_h, effective_scale)` for a
/// monitor rect and DPI scale, shrinking gracefully on narrow/portrait displays so the HUD never
/// overflows onto an adjacent monitor.
fn compute_hud_rect(
    mon: RECT,
    raw_scale: f32,
    show_exclusive_fs_notice: bool,
) -> (i32, i32, i32, i32, f32) {
    let dpi = raw_scale.clamp(0.5, 4.0);
    let mon_w = (mon.right - mon.left).max(320);
    let margin = (12.0 * dpi).round() as i32;
    let max_fit_w = (mon_w - margin * 2).max(320);
    let effective_scale = dpi.min(max_fit_w as f32 / HUD_LOGICAL_W).max(0.5);
    let logical_h = HUD_LOGICAL_H
        + if show_exclusive_fs_notice {
            HUD_NOTICE_LOGICAL_H
        } else {
            0.0
        };
    let phys_w = (HUD_LOGICAL_W * effective_scale).round().max(1.0) as i32;
    let phys_h = (logical_h * effective_scale).round().max(1.0) as i32;
    let eff_margin = (12.0 * effective_scale).round() as i32;
    let cx = mon.left + ((mon_w - phys_w) / 2);
    let top = mon.top + (24.0 * effective_scale).round() as i32;
    let max_x = (mon.right - phys_w - eff_margin).max(mon.left + eff_margin);
    let max_y = (mon.bottom - phys_h - eff_margin).max(mon.top + eff_margin);
    (
        cx.clamp(mon.left + eff_margin, max_x),
        top.clamp(mon.top + eff_margin, max_y),
        phys_w,
        phys_h,
        effective_scale,
    )
}

/// Returns `true` iff the HUD slipped below a non-exclusive foreground window on the same monitor
/// (e.g., after clicking back into a Borderless/FSO game) and should be lifted back on top.
fn should_reassert_topmost(hwnd: HWND) -> bool {
    // SAFETY: Read-only Win32 foreground, monitor, and Z-order queries.
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() || fg == hwnd {
        return false;
    }
    if window_monitor(fg) != window_monitor(hwnd) {
        return false;
    }
    if is_window_above(hwnd, fg) {
        return false;
    }
    !is_exclusive_d3d_fullscreen()
}

/// Place the Minimal HUD dead-center at the top-middle of the active display and show it
/// strictly without stealing focus or disrupting Windowed Fullscreen / Borderless surfaces
/// (`WS_EX_NOREDIRECTIONBITMAP` + `WS_EX_NOACTIVATE` + `SWP_NOACTIVATE` + pre-committed
/// DirectComposition frame before show).
///
/// Always honors explicit `Alt+X` / show requests—even if a legacy Exclusive Fullscreen D3D game
/// is foreground (where Windows drops exclusive scanout)—and records a dismissible in-app notice
/// advising Windowed Fullscreen so players know why Windows minimized the game.
fn show_hud_top_center(hwnd: HWND) {
    apply_affinity(hwnd);
    let exclusive_fs = is_exclusive_d3d_fullscreen();
    let show_notice = HUD_LOCAL.with(|cell| {
        let mut st = cell.borrow_mut();
        let show = exclusive_fs && !st.exclusive_fs_notice_dismissed;
        st.show_exclusive_fs_notice = show;
        if !show {
            st.r_dismiss_notice = RECT::default();
        }
        show
    });
    let (x, y, phys_w, phys_h, effective_scale) =
        if let Some(info) = active_monitor_info(Some(hwnd)) {
            let raw_scale = monitor_dpi_scale(info.hmon, Some(hwnd));
            compute_hud_rect(info.rc_monitor, raw_scale, show_notice)
        } else {
            let raw_scale = dpi_scale(hwnd).clamp(0.5, 4.0);
            let logical_h = HUD_LOGICAL_H
                + if show_notice {
                    HUD_NOTICE_LOGICAL_H
                } else {
                    0.0
                };
            (
                100,
                24,
                (HUD_LOGICAL_W * raw_scale).round() as i32,
                (logical_h * raw_scale).round() as i32,
                raw_scale,
            )
        };

    if let Some(shared) = HUD_SHARED.get() {
        if show_notice {
            shared
                .handle
                .record_overlay_opened_over_exclusive_fullscreen();
        } else if !exclusive_fs {
            shared.handle.clear_overlay_exclusive_fullscreen_notice();
        }
        shared.handle.set_overlay_visible(true);
    }
    HUD_LOCAL.with(|cell| {
        let mut st = cell.borrow_mut();
        st.render_scale = effective_scale;
        st.last_render_key = None;
    });

    // SAFETY: Sizes our hidden HUD first, commits the initial DirectComposition MPO visual before
    // `SWP_SHOWWINDOW`, and reveals atomically without activation or focus transfer.
    unsafe {
        let was_visible = IsWindowVisible(hwnd).as_bool();
        if !was_visible {
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                phys_w,
                phys_h,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            );
            render_hud_frame(hwnd, phys_w, phys_h, effective_scale);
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
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                phys_w,
                phys_h,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        let _ = SetTimer(Some(hwnd), TIMER_REFRESH_ID, TIMER_REFRESH_MS, None);
    }
    if exclusive_fs {
        info!(
            "minimal native HUD opened while an Exclusive Fullscreen D3D app was foreground; switch the game to Windowed Fullscreen to overlay without Alt-Tabbing"
        );
    } else {
        info!("minimal native HUD visible at top-center of active display");
    }
}

fn hide_hud(hwnd: HWND) {
    if let Some(shared) = HUD_SHARED.get() {
        shared.handle.set_overlay_visible(false);
    }
    HUD_LOCAL.with(|cell| {
        let mut st = cell.borrow_mut();
        st.hover = HudHit::DragBar;
        st.tracking_mouse = false;
        st.dragging = false;
        st.release_render_cache();
    });
    // SAFETY: Stops the refresh timer and hides our own HUD HWND (`0%` CPU while hidden).
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_REFRESH_ID);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    info!("minimal native HUD hidden");
}

fn run_hud_loop(
    hwnd_slot: Arc<Mutex<Option<isize>>>,
    start_visible: bool,
    ready_tx: std::sync::mpsc::SyncSender<()>,
) {
    // SAFETY: Standard Win32 popup window class registration and blocking message pump.
    unsafe {
        let Ok(hwnd) = create_dcomp_popup_window(
            HUD_CLASS_NAME,
            HUD_WINDOW_TITLE,
            Some(hud_wnd_proc),
            HUD_LOGICAL_W as i32,
            HUD_LOGICAL_H as i32,
        ) else {
            warn!("failed to create native Win32 Minimal HUD window");
            let _ = ready_tx.send(());
            return;
        };

        *hwnd_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hwnd.0 as isize);
        let _ = ready_tx.send(());

        if start_visible {
            show_hud_top_center(hwnd);
        } else {
            apply_affinity(hwnd);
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

fn hit_test(st: &HudLocalState, x: i32, y: i32) -> HudHit {
    if st.show_exclusive_fs_notice && pt_in_rect(st.r_dismiss_notice, x, y) {
        HudHit::DismissNoticeBtn
    } else if pt_in_rect(st.r_close, x, y) {
        HudHit::CloseBtn
    } else if pt_in_rect(st.r_settings, x, y) {
        HudHit::SettingsBtn
    } else if pt_in_rect(st.r_clips, x, y) {
        HudHit::ClipsBtn
    } else if pt_in_rect(st.r_mic, x, y) {
        HudHit::MicBtn
    } else if pt_in_rect(st.r_mark, x, y) {
        HudHit::MarkBtn
    } else if pt_in_rect(st.r_shot, x, y) {
        HudHit::ShotBtn
    } else if pt_in_rect(st.r_long, x, y) {
        HudHit::LongBtn
    } else if pt_in_rect(st.r_short, x, y) {
        HudHit::ShortBtn
    } else if pt_in_rect(st.r_rec, x, y) {
        HudHit::RecBtn
    } else if pt_in_rect(st.r_live, x, y) {
        HudHit::LiveBtn
    } else if pt_in_rect(st.r_off, x, y) {
        HudHit::OffBtn
    } else {
        HudHit::DragBar
    }
}

fn toggle_quick_mic(shared: &HudSharedState) {
    let mut cfg = shared.handle.config();
    if cfg.mic_mode.is_enabled() {
        *shared
            .last_mic_enabled_mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.mic_mode;
        cfg.mic_mode = MicInputMode::Off;
    } else {
        let prev = *shared
            .last_mic_enabled_mode
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cfg.mic_mode = if prev.is_enabled() {
            prev
        } else {
            MicInputMode::AlwaysOn
        };
    }
    let _ = shared
        .handle
        .send(EngineCommand::UpdateAudioMix(cfg.audio_mix_params()));
    let _ = shared
        .handle
        .send(EngineCommand::ApplyConfig(Box::new(cfg)));
}

unsafe extern "system" fn hud_wnd_proc(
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
            // SAFETY: Enforces `SWP_NOACTIVATE` on every Win32 window-pos transition so the HUD
            // can never steal foreground focus or trigger game focus-loss minimization.
            unsafe { enforce_noactivate_windowpos(lparam) };
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_CAPTURECHANGED => {
            HUD_LOCAL.with(|cell| {
                cell.borrow_mut().dragging = false;
            });
            LRESULT(0)
        }
        WM_DPICHANGED => {
            if unsafe { IsWindowVisible(hwnd).as_bool() } {
                let new_dpi = (wparam.0 & 0xFFFF) as u32;
                if new_dpi > 0 {
                    let raw_scale = (new_dpi as f32 / 96.0).clamp(0.5, 4.0);
                    let show_notice = HUD_LOCAL.with(|cell| cell.borrow().show_exclusive_fs_notice);
                    let (phys_w, phys_h, effective_scale) = window_monitor(hwnd)
                        .and_then(|hmon| {
                            let mut mi = windows::Win32::Graphics::Gdi::MONITORINFO {
                                cbSize: std::mem::size_of::<
                                    windows::Win32::Graphics::Gdi::MONITORINFO,
                                >() as u32,
                                ..Default::default()
                            };
                            // SAFETY: Read-only monitor rect lookup for our own HUD HWND.
                            unsafe { windows::Win32::Graphics::Gdi::GetMonitorInfoW(hmon, &mut mi) }
                                .as_bool()
                                .then(|| {
                                    let (_, _, w, h, eff) =
                                        compute_hud_rect(mi.rcMonitor, raw_scale, show_notice);
                                    (w, h, eff)
                                })
                        })
                        .unwrap_or_else(|| {
                            let logical_h = HUD_LOGICAL_H
                                + if show_notice {
                                    HUD_NOTICE_LOGICAL_H
                                } else {
                                    0.0
                                };
                            (
                                (HUD_LOGICAL_W * raw_scale).round() as i32,
                                (logical_h * raw_scale).round() as i32,
                                raw_scale,
                            )
                        });
                    HUD_LOCAL.with(|cell| {
                        let mut st = cell.borrow_mut();
                        st.render_scale = effective_scale;
                        st.last_render_key = None;
                    });
                    // SAFETY: Resizes our own HUD HWND cleanly for the new monitor DPI without activation.
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            0,
                            0,
                            phys_w,
                            phys_h,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                        );
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_APP_SHOW => {
            show_hud_top_center(hwnd);
            LRESULT(0)
        }
        WM_APP_HIDE => {
            hide_hud(hwnd);
            LRESULT(0)
        }
        WM_APP_TOGGLE => {
            if unsafe { IsWindowVisible(hwnd).as_bool() } {
                hide_hud(hwnd);
            } else {
                show_hud_top_center(hwnd);
            }
            LRESULT(0)
        }
        WM_APP_SYNC_AFFINITY => {
            apply_affinity(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_REFRESH_ID {
                let (dragging, hover, show_notice, render_scale) = HUD_LOCAL.with(|cell| {
                    let st = cell.borrow();
                    (
                        st.dragging,
                        st.hover,
                        st.show_exclusive_fs_notice,
                        st.render_scale,
                    )
                });
                if !dragging && should_reassert_topmost(hwnd) {
                    // SAFETY: Only lifts the HUD back to `HWND_TOPMOST` when it actually slipped
                    // behind a non-exclusive foreground window (avoiding gratuitous 600ms DWM
                    // Z-order churn while already sitting on top of the game).
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                        );
                    }
                }
                let effective_scale = if render_scale > 0.0 {
                    render_scale
                } else {
                    dpi_scale(hwnd)
                };
                let should_repaint = HUD_SHARED.get().is_none_or(|shared| {
                    let status = shared.handle.status();
                    let cfg = shared.handle.config();
                    let upd = shared.handle.updater();
                    let next_key = HudRenderKey::from_state(
                        &status,
                        &cfg,
                        &upd,
                        hover,
                        show_notice,
                        dpi_key(effective_scale),
                    );
                    HUD_LOCAL.with(|cell| {
                        hud_timer_should_repaint(cell.borrow().last_render_key.as_ref(), &next_key)
                    })
                });
                if should_repaint {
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
            let mut hover_changed = false;

            HUD_LOCAL.with(|cell| {
                let mut st = cell.borrow_mut();
                if !st.tracking_mouse {
                    st.tracking_mouse = true;
                    need_track = true;
                }
                if st.dragging {
                    let mut cur = POINT::default();
                    if unsafe { GetCursorPos(&mut cur).is_ok() } {
                        let dx = cur.x - st.drag_start_cursor.x;
                        let dy = cur.y - st.drag_start_cursor.y;
                        drag_pos = Some((st.drag_start_win.x + dx, st.drag_start_win.y + dy));
                    }
                } else {
                    let next = hit_test(&st, mx, my);
                    if next != st.hover {
                        st.hover = next;
                        hover_changed = true;
                    }
                }
            });

            if need_track {
                request_mouse_leave_tracking(hwnd);
            }
            if let Some((nx, ny)) = drag_pos {
                move_topmost_window_noactivate(hwnd, nx, ny);
            } else if hover_changed {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            HUD_LOCAL.with(|cell| {
                let mut st = cell.borrow_mut();
                st.tracking_mouse = false;
                st.hover = HudHit::DragBar;
            });
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let (dragging, zone) = HUD_LOCAL.with(|cell| {
                let st = cell.borrow();
                (st.dragging, st.hover)
            });
            let cur_id = if dragging {
                IDC_SIZEALL
            } else if zone == HudHit::DragBar {
                IDC_ARROW
            } else {
                IDC_HAND
            };
            unsafe {
                if let Ok(cur) = LoadCursorW(None, cur_id) {
                    SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let (mx, my) = extract_mouse_xy(lparam);
            let zone = HUD_LOCAL.with(|cell| {
                let mut st = cell.borrow_mut();
                let z = hit_test(&st, mx, my);
                if z == HudHit::DragBar {
                    let mut cur = POINT::default();
                    let mut wr = RECT::default();
                    let _ = unsafe { GetCursorPos(&mut cur) };
                    let _ = unsafe { GetWindowRect(hwnd, &mut wr) };
                    st.dragging = true;
                    st.drag_start_cursor = cur;
                    st.drag_start_win = POINT {
                        x: wr.left,
                        y: wr.top,
                    };
                }
                z
            });

            if zone == HudHit::DragBar {
                unsafe {
                    SetCapture(hwnd);
                }
            } else if let Some(shared) = HUD_SHARED.get() {
                match zone {
                    HudHit::CloseBtn => hide_hud(hwnd),
                    HudHit::LiveBtn => {
                        let _ = shared.handle.send(EngineCommand::StartReplay);
                    }
                    HudHit::OffBtn => {
                        let _ = shared.handle.send(EngineCommand::StopReplay);
                    }
                    HudHit::RecBtn => dispatch_toggle_recording(&shared.handle),
                    HudHit::ShortBtn => dispatch_short_save(&shared.handle),
                    HudHit::LongBtn => dispatch_manual_save(&shared.handle),
                    HudHit::ShotBtn => dispatch_screenshot(&shared.handle),
                    HudHit::MarkBtn => dispatch_bookmark(&shared.handle),
                    HudHit::MicBtn => toggle_quick_mic(shared),
                    HudHit::ClipsBtn => {
                        hide_hud(hwnd);
                        (shared.on_open_app_window)("library");
                    }
                    HudHit::SettingsBtn => {
                        hide_hud(hwnd);
                        (shared.on_open_app_window)("quality");
                    }
                    HudHit::DismissNoticeBtn => {
                        shared.handle.clear_overlay_exclusive_fullscreen_notice();
                        let next_size = HUD_LOCAL.with(|cell| {
                            let mut st = cell.borrow_mut();
                            st.show_exclusive_fs_notice = false;
                            st.exclusive_fs_notice_dismissed = true;
                            st.r_dismiss_notice = RECT::default();
                            st.hover = HudHit::DragBar;
                            st.last_render_key = None;
                            let scale = if st.render_scale > 0.0 {
                                st.render_scale
                            } else {
                                dpi_scale(hwnd).clamp(0.5, 4.0)
                            };
                            (
                                (HUD_LOGICAL_W * scale).round().max(1.0) as i32,
                                (HUD_LOGICAL_H * scale).round().max(1.0) as i32,
                            )
                        });
                        // SAFETY: Collapses the notice strip without moving or activating the HUD.
                        unsafe {
                            let _ = SetWindowPos(
                                hwnd,
                                None,
                                0,
                                0,
                                next_size.0,
                                next_size.1,
                                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                            );
                        }
                    }
                    HudHit::DragBar => {}
                }
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let was_dragging = HUD_LOCAL.with(|cell| {
                let mut st = cell.borrow_mut();
                let d = st.dragging;
                st.dragging = false;
                d
            });
            if was_dragging {
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            paint_hud(hwnd);
            LRESULT(0)
        }
        WM_APP_QUIT => {
            hide_hud(hwnd);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            HUD_LOCAL.with(|cell| {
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

fn format_compact_dur(secs: u16) -> String {
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}M", secs / 60)
    } else {
        format!("{secs}S")
    }
}

fn paint_hud(hwnd: HWND) {
    let paint = BeginPaintGuard::begin(hwnd);
    let scale = HUD_LOCAL.with(|cell| {
        let cached = cell.borrow().render_scale;
        if cached > 0.0 {
            cached
        } else {
            dpi_scale(hwnd)
        }
    });
    render_hud_frame(hwnd, paint.width(), paint.height(), scale);
}

fn render_hud_frame(hwnd: HWND, w: i32, h: i32, scale: f32) {
    let Some(shared) = HUD_SHARED.get() else {
        return;
    };
    let status = shared.handle.status();
    let cfg = shared.handle.config();
    let upd_snap = shared.handle.updater();
    let is_replay_armed = status.replay_buffering;
    let is_waiting_target = matches!(status.state, EngineState::WaitingForTarget(_));
    let is_error_state = matches!(status.state, EngineState::Error(_));
    let is_replay_live =
        is_replay_armed && matches!(status.state, EngineState::Running | EngineState::Starting);
    let is_recording = status.is_recording;
    let save_enabled = matches!(status.state, EngineState::Running) && status.replay_buffering;
    let mark_enabled = matches!(status.state, EngineState::Running);

    let sc = |v: f32| -> i32 { (v * scale).round() as i32 };

    // SAFETY: Renders offscreen 32-bit BGRA DIB (reused while visible) and presents via
    // DirectComposition Flip-Model MPO; cached fonts are deselected before returning and freed on hide.
    HUD_LOCAL.with(|cell| {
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
        let fonts = HudFonts::ensure(&mut st.fonts, scale);
        let f_brand = fonts.brand;
        let f_mono_lg = fonts.mono_lg;
        let f_mono_btn = fonts.mono_btn;
        let f_mono_sm = fonts.mono_sm;
        let f_close = fonts.close;
        let f_notice = fonts.notice;

        unsafe {
            // Obsidian background
            let bg = CreateSolidBrush(rgb(9, 9, 11));
            FillRect(mem_dc, &cr, bg);
            let _ = DeleteObject(bg.into());

            let _ = SetBkMode(mem_dc, TRANSPARENT);

            let row1_top = sc(10.0);
            let row1_bot = sc(40.0);
            let pad_x = sc(14.0);

            // ── Left Brand (`⋮⋮ wisp.`) ──────────────────────────────────────────────────────
            let mut x = pad_x;
            let old_f = SelectObject(mem_dc, f_mono_sm.into());
            SetTextColor(mem_dc, rgb(126, 126, 146));
            let mut grip = to_wide_slice("⋮⋮");
            let mut r_grip = RECT {
                left: x,
                top: row1_top,
                right: x + sc(16.0),
                bottom: row1_bot,
            };
            DrawTextW(
                mem_dc,
                &mut grip,
                &mut r_grip,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            x += sc(16.0);

            SelectObject(mem_dc, f_brand.into());
            SetTextColor(mem_dc, rgb(248, 248, 250));
            let mut word = to_wide_slice("wisp");
            let mut r_calc = RECT {
                left: x,
                top: row1_top - sc(1.0),
                right: x + sc(80.0),
                bottom: row1_bot,
            };
            DrawTextW(
                mem_dc,
                &mut word,
                &mut r_calc,
                DT_LEFT | DT_SINGLELINE | DT_CALCRECT,
            );
            let word_w = (r_calc.right - r_calc.left).max(sc(34.0));
            let mut r_word = RECT {
                left: x,
                top: row1_top - sc(1.0),
                right: x + word_w + sc(2.0),
                bottom: row1_bot,
            };
            DrawTextW(
                mem_dc,
                &mut word,
                &mut r_word,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            x += word_w;

            SetTextColor(mem_dc, rgb(112, 116, 255));
            let mut dot = to_wide_slice(".");
            let mut r_dot = RECT {
                left: x,
                top: row1_top - sc(1.0),
                right: x + sc(10.0),
                bottom: row1_bot,
            };
            DrawTextW(
                mem_dc,
                &mut dot,
                &mut r_dot,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            x += sc(16.0);

            // ── Power Toggle `[ ● LIVE | OFF ]` ─────────────────────────────────────────────
            let live_w = sc(58.0);
            let off_w = sc(44.0);
            st.r_live = RECT {
                left: x,
                top: row1_top + sc(1.0),
                right: x + live_w,
                bottom: row1_bot - sc(1.0),
            };
            st.r_off = RECT {
                left: st.r_live.right,
                top: row1_top + sc(1.0),
                right: st.r_live.right + off_w,
                bottom: row1_bot - sc(1.0),
            };
            let (live_bg, live_bd, live_fg, live_lbl) = if is_replay_live {
                (
                    rgb(12, 46, 28),
                    rgb(34, 197, 94),
                    rgb(52, 211, 153),
                    "● LIVE",
                )
            } else if is_replay_armed && is_waiting_target {
                (rgb(52, 34, 8), rgb(217, 119, 6), rgb(251, 191, 36), "WAIT")
            } else if is_replay_armed && is_error_state {
                (rgb(54, 16, 22), rgb(220, 38, 38), rgb(252, 165, 165), "ERR")
            } else if st.hover == HudHit::LiveBtn {
                (
                    rgb(24, 24, 34),
                    rgb(38, 38, 50),
                    rgb(126, 126, 146),
                    "● LIVE",
                )
            } else {
                (rgb(9, 9, 11), rgb(38, 38, 50), rgb(126, 126, 146), "● LIVE")
            };
            draw_button(
                mem_dc, st.r_live, live_bg, live_bd, live_fg, f_mono_btn, live_lbl,
            );
            draw_button(
                mem_dc,
                st.r_off,
                if !is_replay_armed {
                    rgb(54, 16, 22)
                } else if st.hover == HudHit::OffBtn {
                    rgb(24, 24, 34)
                } else {
                    rgb(9, 9, 11)
                },
                if !is_replay_armed {
                    rgb(220, 38, 38)
                } else {
                    rgb(38, 38, 50)
                },
                if !is_replay_armed {
                    rgb(252, 165, 165)
                } else {
                    rgb(126, 126, 146)
                },
                f_mono_btn,
                "OFF",
            );
            x = st.r_off.right + sc(14.0);

            // ── Live Buffer Timer + 10-Tick Progress Bar ─────────────────────────────────────
            SelectObject(mem_dc, f_mono_lg.into());
            SetTextColor(mem_dc, rgb(248, 248, 250));
            let mut cur_t = to_wide_slice(&format_mm_ss(status.buffered_secs as u16));
            let mut r_cur = RECT {
                left: x,
                top: row1_top,
                right: x + sc(48.0),
                bottom: row1_bot,
            };
            DrawTextW(
                mem_dc,
                &mut cur_t,
                &mut r_cur,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            x += sc(46.0);

            SelectObject(mem_dc, f_mono_sm.into());
            SetTextColor(mem_dc, rgb(126, 126, 146));
            let mut max_t =
                to_wide_slice(&format!("/ {}", format_mm_ss(status.target_lookback_secs)));
            let mut r_max = RECT {
                left: x,
                top: row1_top + sc(1.0),
                right: x + sc(56.0),
                bottom: row1_bot,
            };
            DrawTextW(
                mem_dc,
                &mut max_t,
                &mut r_max,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            x += sc(54.0);

            let fill_frac = if status.target_lookback_secs > 0 {
                (status.buffered_secs as f32 / f32::from(status.target_lookback_secs))
                    .clamp(0.0, 1.0)
            } else {
                0.0
            };
            let ticks = 10_usize;
            let lit = ((fill_frac * ticks as f32).round() as usize).min(ticks);
            let tick_w = sc(3.5).max(2);
            let tick_gap = sc(2.0).max(1);
            let bar_y = row1_top + sc(11.0);
            let bar_h = sc(8.0);
            for i in 0..ticks {
                let tx = x + (i as i32) * (tick_w + tick_gap);
                let col = if i < lit {
                    let u = i as f32 / ticks as f32;
                    let t = u * u;
                    let r = (79.0 + (248.0 - 79.0) * t) as u8;
                    let g = (70.0 + (248.0 - 70.0) * t) as u8;
                    let b = (229.0 + (250.0 - 229.0) * t) as u8;
                    rgb(r, g, b)
                } else {
                    rgb(24, 24, 34)
                };
                let tb = CreateSolidBrush(col);
                let tr = RECT {
                    left: tx,
                    top: bar_y,
                    right: tx + tick_w,
                    bottom: bar_y + bar_h,
                };
                FillRect(mem_dc, &tr, tb);
                let _ = DeleteObject(tb.into());
            }

            // ── Right Action Buttons (right-to-left, crisp spacing inside 1024px) ────────────
            let mut rx = w - pad_x;
            let gap = sc(6.0);
            let b_top = row1_top + sc(1.0);
            let b_bot = row1_bot - sc(1.0);

            // × Hide button
            let close_w = sc(24.0);
            st.r_close = RECT {
                left: rx - close_w,
                top: b_top,
                right: rx,
                bottom: b_bot,
            };
            if st.hover == HudHit::CloseBtn {
                let hb = CreateSolidBrush(rgb(36, 36, 48));
                FillRect(mem_dc, &st.r_close, hb);
                let _ = DeleteObject(hb.into());
            }
            SelectObject(mem_dc, f_close.into());
            SetTextColor(mem_dc, rgb(248, 248, 250));
            let mut x_txt = to_wide_slice("×");
            let mut r_x = st.r_close;
            DrawTextW(
                mem_dc,
                &mut x_txt,
                &mut r_x,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
            rx = st.r_close.left - gap;

            // SETTINGS (opens App Window)
            let set_w = sc(84.0);
            st.r_settings = RECT {
                left: rx - set_w,
                top: b_top,
                right: rx,
                bottom: b_bot,
            };
            draw_button(
                mem_dc,
                st.r_settings,
                if st.hover == HudHit::SettingsBtn {
                    rgb(32, 32, 46)
                } else {
                    rgb(20, 20, 28)
                },
                if st.hover == HudHit::SettingsBtn {
                    rgb(112, 116, 255)
                } else {
                    rgb(44, 44, 58)
                },
                rgb(230, 230, 242),
                f_mono_btn,
                "SETTINGS",
            );
            if upd_snap.has_available_update() {
                let dot_col = if matches!(
                    upd_snap.phase,
                    replay_core::UpdaterPhase::ReadyToRestart { .. }
                ) {
                    rgb(34, 197, 94)
                } else {
                    rgb(112, 116, 255)
                };
                let dot_sz = sc(6.0).max(5);
                let dot_x = st.r_settings.right - dot_sz - sc(4.0);
                let dot_y = st.r_settings.top + sc(4.0);
                let dot_br = CreateSolidBrush(dot_col);
                let dot_pen = CreatePen(PS_SOLID, 1, dot_col);
                let old_br = SelectObject(mem_dc, dot_br.into());
                let old_pen = SelectObject(mem_dc, dot_pen.into());
                let _ = Ellipse(mem_dc, dot_x, dot_y, dot_x + dot_sz, dot_y + dot_sz);
                SelectObject(mem_dc, old_br);
                SelectObject(mem_dc, old_pen);
                let _ = DeleteObject(dot_br.into());
                let _ = DeleteObject(dot_pen.into());
            }
            rx = st.r_settings.left - gap;

            // CLIPS (opens App Window directly on Clips tab)
            let clips_w = sc(54.0);
            st.r_clips = RECT {
                left: rx - clips_w,
                top: b_top,
                right: rx,
                bottom: b_bot,
            };
            draw_button(
                mem_dc,
                st.r_clips,
                if st.hover == HudHit::ClipsBtn {
                    rgb(32, 32, 46)
                } else {
                    rgb(20, 20, 28)
                },
                if st.hover == HudHit::ClipsBtn {
                    rgb(112, 116, 255)
                } else {
                    rgb(44, 44, 58)
                },
                rgb(230, 230, 242),
                f_mono_btn,
                "CLIPS",
            );
            rx = st.r_clips.left - gap;

            // MIC quick toggle
            let mic_w = sc(62.0);
            st.r_mic = RECT {
                left: rx - mic_w,
                top: b_top,
                right: rx,
                bottom: b_bot,
            };
            let (mic_lbl, mic_bg, mic_bd, mic_col) = match cfg.mic_mode {
                MicInputMode::AlwaysOn => (
                    "MIC ON",
                    rgb(12, 46, 28),
                    rgb(34, 197, 94),
                    rgb(52, 211, 153),
                ),
                MicInputMode::PushToTalk => (
                    "MIC PTT",
                    rgb(52, 34, 8),
                    rgb(217, 119, 6),
                    rgb(251, 191, 36),
                ),
                MicInputMode::Off => (
                    "MIC OFF",
                    rgb(54, 16, 22),
                    rgb(220, 38, 38),
                    rgb(252, 165, 165),
                ),
            };
            draw_button(
                mem_dc, st.r_mic, mic_bg, mic_bd, mic_col, f_mono_btn, mic_lbl,
            );
            rx = st.r_mic.left - gap;

            // ★ Bookmark
            let mark_w = sc(40.0);
            st.r_mark = RECT {
                left: rx - mark_w,
                top: b_top,
                right: rx,
                bottom: b_bot,
            };
            let mark_lbl = if status.active_bookmarks > 0 {
                format!("★ {}", status.active_bookmarks)
            } else {
                "★".to_string()
            };
            draw_button(
                mem_dc,
                st.r_mark,
                if status.active_bookmarks > 0 {
                    rgb(52, 34, 8)
                } else if st.hover == HudHit::MarkBtn {
                    rgb(32, 32, 46)
                } else {
                    rgb(20, 20, 28)
                },
                if status.active_bookmarks > 0 || st.hover == HudHit::MarkBtn {
                    rgb(217, 119, 6)
                } else {
                    rgb(44, 44, 58)
                },
                if status.active_bookmarks > 0 {
                    rgb(251, 191, 36)
                } else if mark_enabled {
                    rgb(210, 210, 224)
                } else {
                    rgb(110, 110, 130)
                },
                f_mono_btn,
                &mark_lbl,
            );
            rx = st.r_mark.left - gap;

            // SHOT (PNG Screenshot)
            let shot_w = sc(50.0);
            st.r_shot = RECT {
                left: rx - shot_w,
                top: b_top,
                right: rx,
                bottom: b_bot,
            };
            draw_button(
                mem_dc,
                st.r_shot,
                if st.hover == HudHit::ShotBtn {
                    rgb(32, 32, 46)
                } else {
                    rgb(20, 20, 28)
                },
                if st.hover == HudHit::ShotBtn {
                    rgb(112, 116, 255)
                } else {
                    rgb(44, 44, 58)
                },
                rgb(230, 230, 242),
                f_mono_btn,
                "SHOT",
            );
            rx = st.r_shot.left - gap;

            let clip_save_enabled =
                save_enabled && status.buffer_gop_count > 0 && status.buffered_secs >= 0.5;

            // LONG clip save
            let long_w = sc(74.0);
            st.r_long = RECT {
                left: rx - long_w,
                top: b_top,
                right: rx,
                bottom: b_bot,
            };
            let long_lbl = format!(
                "LONG {}",
                format_compact_dur(cfg.effective_long_clip_secs())
            );
            draw_button(
                mem_dc,
                st.r_long,
                if !clip_save_enabled {
                    rgb(20, 20, 28)
                } else if st.hover == HudHit::LongBtn {
                    rgb(44, 42, 102)
                } else {
                    rgb(28, 27, 68)
                },
                if clip_save_enabled {
                    rgb(112, 116, 255)
                } else {
                    rgb(38, 38, 50)
                },
                if clip_save_enabled {
                    rgb(248, 248, 250)
                } else {
                    rgb(110, 110, 130)
                },
                f_mono_btn,
                &long_lbl,
            );
            rx = st.r_long.left - gap;

            // SHORT clip save (primary vivid indigo)
            let short_w = sc(80.0);
            st.r_short = RECT {
                left: rx - short_w,
                top: b_top,
                right: rx,
                bottom: b_bot,
            };
            let short_lbl = format!("SHORT {}S", cfg.short_clip_secs);
            draw_button(
                mem_dc,
                st.r_short,
                if !clip_save_enabled {
                    rgb(20, 20, 28)
                } else if st.hover == HudHit::ShortBtn {
                    rgb(99, 102, 241)
                } else {
                    rgb(79, 70, 229)
                },
                if clip_save_enabled {
                    rgb(129, 132, 255)
                } else {
                    rgb(38, 38, 50)
                },
                if clip_save_enabled {
                    rgb(255, 255, 255)
                } else {
                    rgb(110, 110, 130)
                },
                f_mono_btn,
                &short_lbl,
            );
            rx = st.r_short.left - gap;

            // Continuous Recording toggle (`● REC` / `■ MM:SS`)
            let rec_w = sc(78.0);
            st.r_rec = RECT {
                left: rx - rec_w,
                top: b_top,
                right: rx,
                bottom: b_bot,
            };
            let rec_lbl = if is_recording {
                if status.recording_starting {
                    "● REC…".to_string()
                } else {
                    format!("■ {}", format_rec_duration(status.recording_elapsed_secs))
                }
            } else {
                "● REC".to_string()
            };
            draw_button(
                mem_dc,
                st.r_rec,
                if is_recording {
                    if st.hover == HudHit::RecBtn {
                        rgb(185, 28, 28)
                    } else {
                        rgb(153, 27, 27)
                    }
                } else if st.hover == HudHit::RecBtn {
                    rgb(54, 16, 22)
                } else {
                    rgb(20, 20, 28)
                },
                if is_recording || st.hover == HudHit::RecBtn {
                    rgb(239, 68, 68)
                } else {
                    rgb(44, 44, 58)
                },
                if is_recording {
                    rgb(255, 255, 255)
                } else {
                    rgb(252, 165, 165)
                },
                f_mono_btn,
                &rec_lbl,
            );

            // ── Hairline Divider ──────────────────────────────────────────────────────────────
            let div_y = sc(48.0);
            let div_rect = RECT {
                left: pad_x,
                top: div_y,
                right: w - pad_x,
                bottom: div_y + 1,
            };
            let div_brush = CreateSolidBrush(rgb(38, 38, 50));
            FillRect(mem_dc, &div_rect, div_brush);
            let _ = DeleteObject(div_brush.into());

            // ── Row 2: Live Audio Signal Dots + Compact Telemetry + Shortcut Hint ────────────
            let row2_top = sc(54.0);
            let row2_bot = sc(76.0);
            let cy = (row2_top + row2_bot) / 2;
            let dot_r = sc(3.2).max(2);

            let sys_col = if !cfg.capture_desktop_audio {
                rgb(48, 48, 62)
            } else if status.system_audio_db > -55.0 {
                rgb(52, 211, 153)
            } else {
                rgb(126, 126, 146)
            };
            let mic_dot_col = if !cfg.mic_mode.is_enabled() {
                rgb(48, 48, 62)
            } else if status.mic_audio_db > -55.0 {
                rgb(52, 211, 153)
            } else {
                rgb(126, 126, 146)
            };

            let mut tx = pad_x;
            for (lbl, col) in [("SYS", sys_col), ("MIC", mic_dot_col)] {
                let br = CreateSolidBrush(col);
                let pen = CreatePen(PS_SOLID, 1, col);
                let old_br = SelectObject(mem_dc, br.into());
                let old_pen = SelectObject(mem_dc, pen.into());
                let _ = Ellipse(mem_dc, tx, cy - dot_r, tx + dot_r * 2, cy + dot_r);
                SelectObject(mem_dc, old_br);
                SelectObject(mem_dc, old_pen);
                let _ = DeleteObject(br.into());
                let _ = DeleteObject(pen.into());
                tx += dot_r * 2 + sc(5.0);

                SelectObject(mem_dc, f_mono_sm.into());
                SetTextColor(mem_dc, rgb(180, 180, 196));
                let mut l_txt = to_wide_slice(lbl);
                let mut l_rect = RECT {
                    left: tx,
                    top: row2_top,
                    right: tx + sc(28.0),
                    bottom: row2_bot,
                };
                DrawTextW(
                    mem_dc,
                    &mut l_txt,
                    &mut l_rect,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                );
                tx += sc(32.0);
            }

            tx += sc(8.0);
            let (stats_col, stats_str) = match &status.state {
                EngineState::WaitingForTarget(target) => (
                    rgb(251, 191, 36),
                    format!("Waiting for {target} — open app or switch source"),
                ),
                EngineState::Error(err) => (rgb(252, 165, 165), format!("Capture error: {err}")),
                _ => {
                    let rec_prefix = if is_recording {
                        let rec_mb = status.recording_bytes as f64 / (1024.0 * 1024.0);
                        format!(
                            "● REC {} ({:.1}M) · ",
                            format_rec_duration(status.recording_elapsed_secs),
                            rec_mb
                        )
                    } else {
                        String::new()
                    };
                    let mut s = format!(
                        "{rec_prefix}{} · CPU {:.1}% · RAM {:.0}M · VRAM {:.0}M · BUF {:.1}M",
                        status.active_codec.label(),
                        status.cpu_pct,
                        status.ram_mb,
                        status.vram_mb,
                        status.buffer_mb,
                    );
                    if status.dropped_frames > 0 {
                        s.push_str(&format!(" · {} DROPS", status.dropped_frames));
                    }
                    (rgb(180, 180, 196), s)
                }
            };
            SelectObject(mem_dc, f_mono_sm.into());
            SetTextColor(mem_dc, stats_col);
            let mut s_txt = to_wide_slice(&stats_str);
            let mut s_rect = RECT {
                left: tx,
                top: row2_top,
                right: w - sc(296.0),
                bottom: row2_bot,
            };
            DrawTextW(
                mem_dc,
                &mut s_txt,
                &mut s_rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            // Right hint (surface any Win32 global RegisterHotKey conflict prominently in amber)
            let conflicts = status.conflicting_hotkeys(&cfg);
            let (hint_col, hint_str) = if !conflicts.is_empty() {
                let first = &conflicts[0].1;
                let extra = if conflicts.len() > 1 {
                    format!(" +{}", conflicts.len() - 1)
                } else {
                    String::new()
                };
                (
                    rgb(251, 191, 36),
                    format!(
                        "⚠ HOTKEY CONFLICT: {}{extra} · REBIND",
                        first.to_ascii_uppercase()
                    ),
                )
            } else if cfg.overlay_hotkey.trim().is_empty() {
                (rgb(126, 126, 146), "SETTINGS OPENS APP".to_string())
            } else {
                (
                    rgb(126, 126, 146),
                    format!(
                        "OVERLAY {} · SETTINGS OPENS APP",
                        cfg.overlay_hotkey.to_ascii_uppercase()
                    ),
                )
            };
            SetTextColor(mem_dc, hint_col);
            let mut h_txt = to_wide_slice(&hint_str);
            let mut h_rect = RECT {
                left: w - sc(290.0),
                top: row2_top,
                right: w - pad_x,
                bottom: row2_bot,
            };
            DrawTextW(
                mem_dc,
                &mut h_txt,
                &mut h_rect,
                DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            // ── Optional Row 3: Exclusive Fullscreen notice strip (directly on the HUD) ──────
            let strip_top = sc(HUD_LOGICAL_H);
            if st.show_exclusive_fs_notice && h > strip_top + sc(12.0) {
                let strip_rect = RECT {
                    left: 2,
                    top: strip_top,
                    right: w - 2,
                    bottom: h - 2,
                };
                let strip_bg = CreateSolidBrush(rgb(32, 23, 12));
                FillRect(mem_dc, &strip_rect, strip_bg);
                let _ = DeleteObject(strip_bg.into());

                let sep_rect = RECT {
                    left: 2,
                    top: strip_top,
                    right: w - 2,
                    bottom: strip_top + 1,
                };
                let sep_br = CreateSolidBrush(rgb(146, 94, 22));
                FillRect(mem_dc, &sep_rect, sep_br);
                let _ = DeleteObject(sep_br.into());

                let btn_w = sc(66.0);
                let btn_h = sc(20.0);
                let btn_top = strip_top + ((h - 2 - strip_top - btn_h) / 2).max(2);
                st.r_dismiss_notice = RECT {
                    left: w - pad_x - btn_w,
                    top: btn_top,
                    right: w - pad_x,
                    bottom: btn_top + btn_h,
                };
                draw_button(
                    mem_dc,
                    st.r_dismiss_notice,
                    if st.hover == HudHit::DismissNoticeBtn {
                        rgb(68, 46, 18)
                    } else {
                        rgb(46, 32, 14)
                    },
                    if st.hover == HudHit::DismissNoticeBtn {
                        rgb(251, 191, 36)
                    } else {
                        rgb(168, 112, 28)
                    },
                    rgb(254, 243, 199),
                    f_mono_btn,
                    "Dismiss",
                );

                SelectObject(mem_dc, f_notice.into());
                SetTextColor(mem_dc, rgb(251, 191, 36));
                let mut n_txt = to_wide_slice(
                    "Game was in Exclusive Fullscreen — switch to Windowed Fullscreen to use the overlay without Alt-Tabbing.",
                );
                let mut n_rect = RECT {
                    left: pad_x,
                    top: strip_top + 1,
                    right: st.r_dismiss_notice.left - sc(10.0),
                    bottom: h - 2,
                };
                DrawTextW(
                    mem_dc,
                    &mut n_txt,
                    &mut n_rect,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            } else {
                st.r_dismiss_notice = RECT::default();
            }

            SelectObject(mem_dc, old_f);

            // Outer architectural border (crimson when recording/error, amber when waiting for window,
            // indigo when live, hairline grid when stopped)
            let border_col = if is_recording || (is_replay_armed && is_error_state) {
                rgb(220, 38, 38)
            } else if is_replay_armed && is_waiting_target {
                rgb(217, 119, 6)
            } else if is_replay_live {
                rgb(112, 116, 255)
            } else {
                rgb(44, 44, 58)
            };
            let border_brush = CreateSolidBrush(border_col);
            FrameRect(mem_dc, &cr, border_brush);
            let inner_cr = RECT {
                left: cr.left + 1,
                top: cr.top + 1,
                right: cr.right - 1,
                bottom: cr.bottom - 1,
            };
            FrameRect(mem_dc, &inner_cr, border_brush);
            let _ = DeleteObject(border_brush.into());
        }

        st.last_render_key = Some(HudRenderKey::from_state(
            &status,
            &cfg,
            &upd_snap,
            st.hover,
            st.show_exclusive_fs_notice,
            dpi_key(scale),
        ));
        let dib_slice = dib.flush_and_pixels();
        let _ = st
            .dcomp
            .present_bgra(hwnd, dib_slice, w as u32, h as u32, HUD_ALPHA);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetWindowLongW, SWP_SHOWWINDOW, WINDOWPOS, WS_EX_NOACTIVATE,
        WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    };
    use windows_core::BOOL;

    #[test]
    fn hud_render_key_skips_identical_timer_ticks_and_invalidates_on_changes() {
        let mut status = EngineStatus {
            state: EngineState::Running,
            replay_buffering: true,
            buffered_secs: 60.0,
            target_lookback_secs: 60,
            buffer_gop_count: 30,
            cpu_pct: 2.42,
            ram_mb: 84.2,
            vram_mb: 128.1,
            buffer_mb: 42.34,
            system_audio_db: -72.0,
            mic_audio_db: -80.0,
            ..Default::default()
        };

        let cfg = AppConfig::default();
        let upd = UpdaterStatusSnapshot::default();

        let k0 = HudRenderKey::from_state(&status, &cfg, &upd, HudHit::DragBar, false, 96);
        assert!(hud_timer_should_repaint(None, &k0));
        assert!(!hud_timer_should_repaint(Some(&k0), &k0));

        // Sub-display-precision telemetry noise should not trigger a repaint.
        status.cpu_pct = 2.44;
        status.ram_mb = 84.4;
        status.system_audio_db = -60.0; // still <= -55 dB
        let k_same = HudRenderKey::from_state(&status, &cfg, &upd, HudHit::DragBar, false, 96);
        assert!(!hud_timer_should_repaint(Some(&k0), &k_same));

        // Crossing audio activity threshold (-55 dB) must trigger repaint.
        status.system_audio_db = -40.0;
        let k_audio = HudRenderKey::from_state(&status, &cfg, &upd, HudHit::DragBar, false, 96);
        assert!(hud_timer_should_repaint(Some(&k0), &k_audio));

        // Displayed CPU tenth change must trigger repaint.
        status.cpu_pct = 2.6;
        let k_cpu = HudRenderKey::from_state(&status, &cfg, &upd, HudHit::DragBar, false, 96);
        assert!(hud_timer_should_repaint(Some(&k_audio), &k_cpu));

        // Hover, notice visibility, or DPI change must trigger repaint.
        let k_hover = HudRenderKey::from_state(&status, &cfg, &upd, HudHit::ShortBtn, false, 96);
        assert!(hud_timer_should_repaint(Some(&k_cpu), &k_hover));
        let k_notice = HudRenderKey::from_state(&status, &cfg, &upd, HudHit::ShortBtn, true, 96);
        assert!(hud_timer_should_repaint(Some(&k_hover), &k_notice));
        let k_dpi = HudRenderKey::from_state(&status, &cfg, &upd, HudHit::ShortBtn, true, 144);
        assert!(hud_timer_should_repaint(Some(&k_notice), &k_dpi));
    }

    #[test]
    fn hud_render_cache_reuses_invalidates_on_dpi_and_frees_on_hide() {
        let mut st = HudLocalState::default();
        assert!(!st.dib.is_allocated());
        assert!(st.fonts.is_none());

        let f1 = HudFonts::ensure(&mut st.fonts, 1.0).brand;
        let f2 = HudFonts::ensure(&mut st.fonts, 1.0).brand;
        assert_eq!(f1, f2, "identical DPI must reuse cached HudFonts");
        assert!(st.dib.ensure(1024, 84).is_some());

        let f3 = HudFonts::ensure(&mut st.fonts, 1.5).brand;
        assert_eq!(st.fonts.as_ref().map(|f| f.dpi), Some(144));
        assert_ne!(f1, f3, "DPI change must recreate HudFonts");

        st.release_render_cache();
        assert!(!st.dib.is_allocated());
        assert!(st.fonts.is_none());
        assert!(st.last_render_key.is_none());
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn compute_hud_rect_centers_at_top_and_clamps_on_narrow_or_negative_monitors() {
        // Standard 1080p @ 100%
        let (x, y, w, h, eff) = compute_hud_rect(rect(0, 0, 1920, 1080), 1.0, false);
        assert_eq!((w, h), (1024, 84));
        assert_eq!((x, y), ((1920 - 1024) / 2, 24));
        assert!((eff - 1.0).abs() < 0.001);

        // Standard 1080p @ 100% with Exclusive Fullscreen notice strip expanded
        let (_, _, w_n, h_n, _) = compute_hud_rect(rect(0, 0, 1920, 1080), 1.0, true);
        assert_eq!((w_n, h_n), (1024, 114));

        // 1440p @ 150% DPI
        let (x, y, w, h, eff) = compute_hud_rect(rect(0, 0, 2560, 1440), 1.5, false);
        assert_eq!((w, h), (1536, 126));
        assert_eq!(x, (2560 - 1536) / 2);
        assert_eq!(y, 36);
        assert!((eff - 1.5).abs() < 0.001);

        // Narrow portrait secondary monitor at negative X coordinates @ 125% DPI:
        // must shrink to stay strictly within [-1080, 0] so it never spills onto primary monitor.
        let mon = rect(-1080, -464, 0, 1456);
        let (x, y, w, h, eff) = compute_hud_rect(mon, 1.25, true);
        assert!(eff < 1.25);
        assert!(x >= mon.left);
        assert!(x + w <= mon.right);
        assert!(y >= mon.top);
        assert!(y + h <= mon.bottom);
    }

    #[test]
    fn overlay_popup_enforces_non_activating_topmost_and_dwm_transition_guards() {
        unsafe extern "system" fn probe_wnd_proc(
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
                    unsafe { enforce_noactivate_windowpos(lparam) };
                    LRESULT(0)
                }
                _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
            }
        }

        // SAFETY: Creates two off-screen test popups strictly to verify non-activating styles,
        // `WM_WINDOWPOSCHANGING` enforcement, DWM transition disablement, and Z-order detection.
        unsafe {
            let hud = create_dcomp_popup_window(
                "WispHudGuardProbeA",
                "Probe HUD",
                Some(probe_wnd_proc),
                128,
                32,
            )
            .expect("create probe overlay window");
            let other = create_dcomp_popup_window(
                "WispHudGuardProbeB",
                "Probe Other",
                Some(probe_wnd_proc),
                128,
                32,
            )
            .expect("create second probe window");

            let ex = GetWindowLongW(hud, GWL_EXSTYLE) as u32;
            assert_ne!(ex & WS_EX_TOPMOST.0, 0);
            assert_ne!(ex & WS_EX_TOOLWINDOW.0, 0);
            assert_ne!(ex & WS_EX_NOACTIVATE.0, 0);
            assert_ne!(ex & WS_EX_NOREDIRECTIONBITMAP.0, 0);

            let mut transitions_disabled = BOOL(0);
            if DwmGetWindowAttribute(
                hud,
                DWMWA_TRANSITIONS_FORCEDISABLED,
                (&raw mut transitions_disabled).cast(),
                std::mem::size_of::<BOOL>() as u32,
            )
            .is_ok()
            {
                assert!(transitions_disabled.as_bool());
            }

            let mut wp = WINDOWPOS::default();
            enforce_noactivate_windowpos(LPARAM((&raw mut wp) as isize));
            assert_ne!(wp.flags.0 & SWP_NOACTIVATE.0, 0);

            // Show off-screen with pre-committed DirectComposition frame; neither popup may steal
            // foreground focus (avoid asserting equality with `fg_before`, which flakes if the
            // user clicks another desktop window while `cargo test` runs).
            let mut presenter = DCompPresenter::default();
            let frame = vec![0x22_u8; 128 * 32 * 4];
            let _ = SetWindowPos(
                hud,
                None,
                -32_000,
                -32_000,
                128,
                32,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
            );
            assert!(presenter.present_bgra(hud, &frame, 128, 32, HUD_ALPHA));
            let _ = SetWindowPos(
                hud,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
            assert_ne!(GetForegroundWindow(), hud);

            // Verify Z-order check accurately distinguishes above vs below.
            let _ = SetWindowPos(
                other,
                Some(HWND_TOPMOST),
                -32_000,
                -32_000,
                128,
                32,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            );
            assert!(!is_window_above(hud, other));
            let _ = SetWindowPos(
                hud,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
            assert!(is_window_above(hud, other));
            let fg_after = GetForegroundWindow();
            assert_ne!(fg_after, hud);
            assert_ne!(fg_after, other);

            presenter.release();
            let _ = DestroyWindow(other);
            let _ = DestroyWindow(hud);
        }
    }
}
