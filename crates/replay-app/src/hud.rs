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

use replay_core::{EngineCommand, EngineHandle, EngineState, MicInputMode, format_mm_ss};
use tracing::{info, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreatePen, CreateSolidBrush, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, Ellipse, FillRect, FrameRect,
    InvalidateRect, PS_SOLID, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, GetWindowRect,
    HWND_TOPMOST, IDC_ARROW, IDC_HAND, IDC_SIZEALL, IsWindowVisible, KillTimer, LoadCursorW,
    MA_NOACTIVATE, MSG, PostQuitMessage, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
    SWP_NOSIZE, SWP_SHOWWINDOW, SetCursor, SetTimer, SetWindowDisplayAffinity, SetWindowPos,
    ShowWindow, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_APP, WM_DESTROY,
    WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCACTIVATE,
    WM_PAINT, WM_SETCURSOR, WM_TIMER,
};

use crate::continuous_rec::format_rec_duration;
use crate::dcomp_presenter::DCompPresenter;
use crate::engine::{
    dispatch_bookmark, dispatch_manual_save, dispatch_screenshot, dispatch_short_save,
    dispatch_toggle_recording,
};
use crate::tray::active_monitor_rects;
use crate::win32_util::{
    DCompPaintGuard, WindowThreadGuard, create_dcomp_popup_window, create_gdi_font, dpi_scale,
    draw_filled_button as draw_button, extract_mouse_xy, is_exclusive_d3d_fullscreen,
    move_topmost_window_noactivate, pt_in_rect, request_mouse_leave_tracking, rgb, to_wide_slice,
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
// Sub-opaque alpha keeps DWM compositing the HUD strictly as a non-occluding layered surface so
// toggling `Alt+X` never forces DXGI Exclusive Fullscreen apps to drop/alt-tab to the desktop.
const HUD_ALPHA: u8 = 250;

const HUD_LOGICAL_W: f32 = 1024.0;
const HUD_LOGICAL_H: f32 = 84.0;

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
}

#[derive(Default)]
struct HudLocalState {
    hover: HudHit,
    tracking_mouse: bool,
    dragging: bool,
    zorder_ticks: u8,
    drag_start_cursor: POINT,
    drag_start_win: POINT,
    r_live: RECT,
    r_off: RECT,
    r_rec: RECT,
    r_short: RECT,
    r_long: RECT,
    dcomp: DCompPresenter,
    r_shot: RECT,
    r_mark: RECT,
    r_mic: RECT,
    r_clips: RECT,
    r_settings: RECT,
    r_close: RECT,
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
        let join = thread::Builder::new()
            .name("win32-hud".into())
            .spawn(move || run_hud_loop(hwnd_bg, start_visible))
            .expect("failed to spawn Win32 HUD thread");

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
    // SAFETY: Sets compositor display affinity strictly on our own HUD HWND.
    unsafe {
        let _ = SetWindowDisplayAffinity(
            hwnd,
            if excluded {
                WDA_EXCLUDEFROMCAPTURE
            } else {
                WDA_NONE
            },
        );
    }
}

/// Place the Minimal HUD dead-center at the top-middle of the active display and show it
/// strictly without stealing focus or disrupting fullscreen surfaces (`WS_EX_NOREDIRECTIONBITMAP`
/// + `WS_EX_NOACTIVATE` + `SWP_NOACTIVATE`).
fn show_hud_top_center(hwnd: HWND) {
    apply_affinity(hwnd);
    let scale = dpi_scale(hwnd);
    let phys_w = (HUD_LOGICAL_W * scale).round() as i32;
    let phys_h = (HUD_LOGICAL_H * scale).round() as i32;

    let (x, y) = if let Some((mon, _, _)) = active_monitor_rects(Some(hwnd)) {
        let cx = mon.left + ((mon.right - mon.left - phys_w) / 2);
        let top = mon.top + (24.0 * scale).round() as i32;
        let margin = (12.0 * scale).round() as i32;
        let max_x = (mon.right - phys_w - margin).max(mon.left + margin);
        let max_y = (mon.bottom - phys_h - margin).max(mon.top + margin);
        (
            cx.clamp(mon.left + margin, max_x),
            top.clamp(mon.top + margin, max_y),
        )
    } else {
        (100, 24)
    };

    let exclusive_fs = is_exclusive_d3d_fullscreen();
    if let Some(shared) = HUD_SHARED.get() {
        shared.handle.set_overlay_visible(true);
    }
    HUD_LOCAL.with(|cell| {
        cell.borrow_mut().zorder_ticks = 0;
    });

    // SAFETY: Repositions and atomically shows our own DirectComposition non-activating topmost
    // HUD HWND via a single `SetWindowPos(..., SWP_SHOWWINDOW | SWP_NOACTIVATE)` call.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            phys_w,
            phys_h,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        );
        let _ = SetTimer(Some(hwnd), TIMER_REFRESH_ID, TIMER_REFRESH_MS, None);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    if exclusive_fs {
        info!(
            "minimal native HUD shown while an Exclusive Fullscreen D3D app is active; switch the game to Windowed Fullscreen for zero-hook overlay compositing"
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
        st.dcomp.release();
    });
    // SAFETY: Stops the refresh timer and hides our own HUD HWND (`0%` CPU while hidden).
    unsafe {
        let _ = KillTimer(Some(hwnd), TIMER_REFRESH_ID);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    info!("minimal native HUD hidden");
}

fn run_hud_loop(hwnd_slot: Arc<Mutex<Option<isize>>>, start_visible: bool) {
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
            return;
        };

        *hwnd_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hwnd.0 as isize);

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
    if pt_in_rect(st.r_close, x, y) {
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
        WM_ERASEBKGND => LRESULT(1),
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
                let reassert_topmost = HUD_LOCAL.with(|cell| {
                    let mut st = cell.borrow_mut();
                    st.zorder_ticks = st.zorder_ticks.wrapping_add(1);
                    !st.dragging && st.zorder_ticks % 4 == 0
                });
                if reassert_topmost {
                    // SAFETY: Periodically keeps the HUD above Windowed Fullscreen AND Windows 11
                    // FSO Fullscreen windows without ever activating or stealing input focus.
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
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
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
                cell.borrow_mut().dcomp.release();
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
    let Some(shared) = HUD_SHARED.get() else {
        return;
    };
    let status = shared.handle.status();
    let cfg = shared.handle.config();
    let is_replay_armed = status.replay_buffering;
    let is_waiting_target = matches!(status.state, EngineState::WaitingForTarget(_));
    let is_error_state = matches!(status.state, EngineState::Error(_));
    let is_replay_live =
        is_replay_armed && matches!(status.state, EngineState::Running | EngineState::Starting);
    let is_recording = status.is_recording;
    let save_enabled = matches!(status.state, EngineState::Running) && status.replay_buffering;
    let mark_enabled = matches!(status.state, EngineState::Running);

    let scale = dpi_scale(hwnd);
    let sc = |v: f32| -> i32 { (v * scale).round() as i32 };

    let Some(paint) = DCompPaintGuard::begin(hwnd) else {
        return;
    };
    let cr = paint.client_rect();
    let w = paint.width();
    let h = paint.height();
    let mem_dc = paint.dc();

    // SAFETY: Renders offscreen 32-bit BGRA DIB and presents via DirectComposition Flip-Model MPO;
    // every GDI object allocated here is deselected and deleted before returning.
    unsafe {
        // Obsidian background
        let bg = CreateSolidBrush(rgb(9, 9, 11));
        FillRect(mem_dc, &cr, bg);
        let _ = DeleteObject(bg.into());

        let _ = SetBkMode(mem_dc, TRANSPARENT);

        let f_brand = create_gdi_font(sc(18.0), 700, "Segoe UI");
        let f_mono_lg = create_gdi_font(sc(14.5), 700, "Consolas");
        let f_mono_btn = create_gdi_font(sc(11.0), 700, "Consolas");
        let f_mono_sm = create_gdi_font(sc(11.0), 400, "Consolas");
        let f_close = create_gdi_font(sc(17.0), 700, "Segoe UI");

        let row1_top = sc(10.0);
        let row1_bot = sc(40.0);
        let pad_x = sc(14.0);

        HUD_LOCAL.with(|cell| {
            let mut st = cell.borrow_mut();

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
            let upd_snap = shared.handle.updater();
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

            SelectObject(mem_dc, old_f);
        });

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

        // Cleanup fonts
        let _ = DeleteObject(f_brand.into());
        let _ = DeleteObject(f_mono_lg.into());
        let _ = DeleteObject(f_mono_btn.into());
        let _ = DeleteObject(f_mono_sm.into());
        let _ = DeleteObject(f_close.into());
    }

    let dib_slice = paint.flush_and_pixels();
    HUD_LOCAL.with(|cell| {
        let _ = cell
            .borrow_mut()
            .dcomp
            .present_bgra(hwnd, dib_slice, w as u32, h as u32, HUD_ALPHA);
    });
}
