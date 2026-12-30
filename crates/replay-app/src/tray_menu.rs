//! Native Win32 + DirectComposition Obsidian Grid system tray context menu.
//!
//! Replaces the legacy light-mode Win32 `TrackPopupMenu` with a bespoke high-DPI architectural
//! dark command menu coherent with Wisp's desktop UI and Minimal Overlay HUD:
//! - Runs directly on the existing `win32-tray-hotkey` thread (zero extra threads).
//! - Renders into an offscreen 32-bit BGRA DIB (`TopDownDib`) with official Rune Icons and the
//!   embedded Wisp brand mark, presented via `DCompPresenter` (`WS_EX_NOREDIRECTIONBITMAP`).
//! - Releases 100% of DirectComposition / DXGI / D3D11 VRAM (`0 MB`) and stops its live refresh
//!   timer (`0%` CPU) immediately on dismiss.
//! - Uses standard Win32 foreground activation (`WM_ACTIVATE(WA_INACTIVE)` / `WM_CANCELMODE`) for
//!   instant click-outside dismissal and full keyboard navigation with zero global hooks.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use replay_core::{
    AppConfig, EngineState, EngineStatus, UpdaterPhase, UpdaterStatusSnapshot, format_mm_ss,
};
use replay_ui::icons::{WispIcon, blit_icon_bgra, blit_wisp_logo_bgra};
use tracing::warn;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateSolidBrush, DT_CALCRECT, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT,
    DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, FillRect, FrameRect, GetMonitorInfoW, HDC,
    HFONT, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT,
    VK_SPACE, VK_TAB, VK_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow,
    GetCursorPos, GetForegroundWindow, HWND_TOPMOST, IDC_ARROW, IDC_HAND, KillTimer, LoadCursorW,
    RegisterClassW, SW_HIDE, SWP_NOOWNERZORDER, SWP_SHOWWINDOW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowDisplayAffinity, SetWindowPos, ShowWindow, WA_INACTIVE,
    WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WM_ACTIVATE, WM_CANCELMODE, WM_DESTROY, WM_ERASEBKGND,
    WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_RBUTTONUP,
    WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};
use windows_core::PCWSTR;

use crate::continuous_rec::format_rec_duration;
use crate::dcomp_presenter::DCompPresenter;
use crate::win32_util::{
    BeginPaintGuard, DibCache, create_gdi_font, dpi_key, extract_mouse_xy, pt_in_rect,
    request_mouse_leave_tracking, rgb, to_wide_slice, to_wide_z,
};

const TRAY_MENU_CLASS_NAME: &str = "WispTrayContextMenu";
const TRAY_MENU_WINDOW_TITLE: &str = "Wisp Menu";
const WM_MOUSELEAVE: u32 = 0x02A3;
const TIMER_LIVE_REFRESH_ID: usize = 1;
const TIMER_LIVE_REFRESH_MS: u32 = 250;

const MENU_LOGICAL_W: f32 = 348.0;
const HEADER_H: f32 = 44.0;
const BUFFER_H: f32 = 50.0;
const SWITCH_MONITOR_H: f32 = 32.0;
const UPDATE_BANNER_H: f32 = 44.0;
const SECTION_HDR_H: f32 = 24.0;
const REC_ROW_H: f32 = 36.0;
const CAPTURE_TILE_H: f32 = 48.0;
const LIST_ROW_H: f32 = 30.0;
const UTILITY_CELL_H: f32 = 50.0;
const FOOTER_H: f32 = 36.0;

// Shared Wisp Obsidian Grid RGB palette (kept 1:1 with `replay_ui::theme::palette`)
const BG_OBSIDIAN: (u8, u8, u8) = (9, 9, 11);
const BG_SURFACE: (u8, u8, u8) = (14, 14, 19);
const BG_CELL_HOVER: (u8, u8, u8) = (26, 26, 37);
const BG_KEYCAP: (u8, u8, u8) = (20, 20, 28);
const BORDER_GRID: (u8, u8, u8) = (34, 34, 46);
const BORDER_OUTER: (u8, u8, u8) = (48, 48, 66);
const BORDER_HOVER: (u8, u8, u8) = (68, 68, 94);
const DOT_GRID: (u8, u8, u8) = (25, 25, 34);

const TEXT_WHITE: (u8, u8, u8) = (248, 248, 250);
const TEXT_PRIMARY: (u8, u8, u8) = (230, 230, 240);
const TEXT_SECONDARY: (u8, u8, u8) = (180, 180, 196);
const TEXT_LABEL: (u8, u8, u8) = (126, 126, 146);
const TEXT_MUTED: (u8, u8, u8) = (92, 92, 112);

const INDIGO_SOLID: (u8, u8, u8) = (79, 70, 229);
const INDIGO_BORDER: (u8, u8, u8) = (112, 116, 255);
const INDIGO_SOFT: (u8, u8, u8) = (165, 174, 255);
const INDIGO_TINT: (u8, u8, u8) = (24, 23, 58);
const INDIGO_TINT_HOVER: (u8, u8, u8) = (33, 32, 78);

const EMERALD: (u8, u8, u8) = (52, 211, 153);
const EMERALD_BORDER: (u8, u8, u8) = (34, 197, 94);
const EMERALD_BG: (u8, u8, u8) = (12, 46, 28);
const EMERALD_BG_HOVER: (u8, u8, u8) = (17, 62, 38);

const AMBER: (u8, u8, u8) = (251, 191, 36);
const AMBER_BORDER: (u8, u8, u8) = (217, 119, 6);
const AMBER_BG: (u8, u8, u8) = (44, 29, 9);
const AMBER_BG_HOVER: (u8, u8, u8) = (58, 39, 12);

const CYAN: (u8, u8, u8) = (56, 189, 248);

const RED: (u8, u8, u8) = (248, 113, 113);
const CRIMSON: (u8, u8, u8) = (252, 165, 165);
const CRIMSON_BORDER: (u8, u8, u8) = (220, 38, 38);
const CRIMSON_BG: (u8, u8, u8) = (54, 16, 22);
const CRIMSON_BG_HOVER: (u8, u8, u8) = (72, 20, 29);

const fn color_ref(c: (u8, u8, u8)) -> COLORREF {
    rgb(c.0, c.1, c.2)
}

/// Every actionable command exposed in Wisp's system tray context menu.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) enum TrayMenuAction {
    StartReplay,
    StopReplay,
    UpdateAction,
    SwitchMainMonitor,
    ToggleRecording,
    ShortClip,
    LongClip,
    Screenshot,
    Bookmark,
    ToggleOverlay,
    OpenClips,
    OpenSettings,
    OpenExtensionReview,
    ToggleExtensionOverlay,
    ToggleExtensionOverlayLock,
    OpenExtensions,
    OpenClipsFolder,
    OpenLogsFolder,
    ExportDiagnostics,
    ReportBug,
    Quit,
}

impl TrayMenuAction {
    /// Header power segments update live in-place so the user sees the buffer flip immediately.
    const fn keeps_menu_open(self) -> bool {
        matches!(self, Self::StartReplay | Self::StopReplay)
    }
}

/// Discovered compatible companion extension metadata surfaced in the tray menu's `EXTENSIONS`
/// section (queried once on open so live 250ms ticks perform zero disk I/O).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct TrayExtensionInfo {
    /// Compatible extension supporting `"analytics"` or `"clip-review"` (`(id, display_name)`).
    pub review_extension: Option<(String, String)>,
    /// Display name of an installed compatible extension supporting `"overlay"`.
    pub overlay_extension_name: Option<String>,
    /// True when a discovered extension is currently connected over `wisp-ipc`.
    pub any_connected: bool,
}

impl TrayExtensionInfo {
    pub(crate) fn header_status(&self) -> Option<&str> {
        if let Some((_, ref name)) = self.review_extension {
            return Some(name.as_str());
        }
        self.overlay_extension_name.as_deref()
    }

    pub(crate) fn has_overlay(&self) -> bool {
        self.overlay_extension_name.is_some()
    }
}

/// Pending updater banner metadata displayed at the top of the tray menu.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UpdateBannerInfo {
    pub ready_to_restart: bool,
    pub version: String,
}

/// Immutable state snapshot rendered by the custom system tray context menu.
#[derive(Clone, Debug)]
pub(crate) struct TrayMenuSnapshot {
    pub replay_buffering: bool,
    pub is_running: bool,
    pub is_starting: bool,
    pub is_waiting_target: bool,
    pub is_error: bool,
    pub is_recording: bool,
    pub recording_starting: bool,
    pub recording_elapsed_secs: f64,
    pub buffered_secs: f64,
    pub target_lookback_secs: u16,
    pub active_codec_label: String,
    pub target_fps: u32,
    pub active_bookmarks: usize,
    pub show_switch_main_monitor: bool,
    pub update_banner: Option<UpdateBannerInfo>,
    pub short_clip_secs: u16,
    pub long_clip_secs: u16,
    pub overlay_hotkey: String,
    pub cope_overlay_hotkey: String,
    pub record_hotkey: String,
    pub short_clip_hotkey: String,
    pub save_hotkey: String,
    pub screenshot_hotkey: String,
    pub bookmark_hotkey: String,
    pub app_version: String,
    pub extensions: TrayExtensionInfo,
}

impl TrayMenuSnapshot {
    /// Build a live tray menu snapshot from the engine status, config, updater, and extension state.
    pub(crate) fn from_engine(
        status: &EngineStatus,
        cfg: &AppConfig,
        upd: &UpdaterStatusSnapshot,
        extensions: TrayExtensionInfo,
    ) -> Self {
        let update_banner = match &upd.phase {
            UpdaterPhase::ReadyToRestart { version } => Some(UpdateBannerInfo {
                ready_to_restart: true,
                version: version.clone(),
            }),
            UpdaterPhase::UpdateAvailable => upd.release.as_ref().map(|r| UpdateBannerInfo {
                ready_to_restart: false,
                version: r.version.clone(),
            }),
            _ => None,
        };
        Self {
            replay_buffering: status.replay_buffering,
            is_running: matches!(status.state, EngineState::Running),
            is_starting: matches!(status.state, EngineState::Starting),
            is_waiting_target: matches!(status.state, EngineState::WaitingForTarget(_)),
            is_error: matches!(status.state, EngineState::Error(_)),
            is_recording: status.is_recording,
            recording_starting: status.recording_starting,
            recording_elapsed_secs: status.recording_elapsed_secs,
            buffered_secs: status.buffered_secs,
            target_lookback_secs: status.target_lookback_secs,
            active_codec_label: status.active_codec.label().to_string(),
            target_fps: status.target_fps,
            active_bookmarks: status.active_bookmarks,
            show_switch_main_monitor: cfg.target.is_window() && !status.is_recording,
            update_banner,
            short_clip_secs: cfg.short_clip_secs,
            long_clip_secs: cfg.effective_long_clip_secs(),
            overlay_hotkey: cfg.overlay_hotkey.trim().to_string(),
            cope_overlay_hotkey: cfg.cope_overlay_hotkey.trim().to_string(),
            record_hotkey: cfg.record_hotkey.trim().to_string(),
            short_clip_hotkey: cfg.short_clip_hotkey.trim().to_string(),
            save_hotkey: cfg.save_hotkey.trim().to_string(),
            screenshot_hotkey: cfg.screenshot_hotkey.trim().to_string(),
            bookmark_hotkey: cfg.bookmark_hotkey.trim().to_string(),
            app_version: replay_core::APP_VERSION.to_string(),
            extensions,
        }
    }

    fn is_replay_live(&self) -> bool {
        self.replay_buffering && (self.is_running || self.is_starting)
    }

    fn buffer_fill_frac(&self) -> f32 {
        if self.target_lookback_secs == 0 {
            return 0.0;
        }
        (self.buffered_secs as f32 / f32::from(self.target_lookback_secs)).clamp(0.0, 1.0)
    }

    fn long_duration_label(&self) -> String {
        if self.long_clip_secs >= 60 && self.long_clip_secs.is_multiple_of(60) {
            format!("{}m", self.long_clip_secs / 60)
        } else {
            format!("{}s", self.long_clip_secs)
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct HitItem {
    action: TrayMenuAction,
    rect: RECT,
}

#[derive(Clone, Debug)]
pub(crate) struct TrayMenuLayout {
    pub width: i32,
    pub height: i32,
    header_rect: RECT,
    buffer_rect: RECT,
    switch_monitor_rect: Option<RECT>,
    update_banner_rect: Option<RECT>,
    capture_hdr_rect: RECT,
    rec_row_rect: RECT,
    tile_short_rect: RECT,
    tile_long_rect: RECT,
    tile_shot_rect: RECT,
    tile_mark_rect: RECT,
    workspace_hdr_rect: RECT,
    workspace_rows: Vec<(TrayMenuAction, RECT)>,
    extensions_hdr_rect: RECT,
    extension_rows: Vec<(TrayMenuAction, RECT)>,
    tools_hdr_rect: RECT,
    tool_cells: [(TrayMenuAction, RECT); 4],
    footer_rect: RECT,
    live_btn_rect: RECT,
    off_btn_rect: RECT,
    hits: Vec<HitItem>,
}

impl TrayMenuLayout {
    /// Compute exact physical-pixel layout rectangles for `snap` at DPI `scale`.
    pub(crate) fn compute(snap: &TrayMenuSnapshot, scale: f32) -> Self {
        let sc = |v: f32| -> i32 { (v * scale).round() as i32 };
        let width = sc(MENU_LOGICAL_W).max(260);
        let inset = 1;
        let inner_l = inset;
        let inner_r = width - inset;
        let inner_w = inner_r - inner_l;

        let mut y = inset;

        let header_h = sc(HEADER_H);
        let header_rect = RECT {
            left: inner_l,
            top: y,
            right: inner_r,
            bottom: y + header_h,
        };
        let off_w = sc(44.0);
        let live_w = sc(66.0);
        let toggle_h = sc(24.0);
        let toggle_top = header_rect.top + (header_h - toggle_h) / 2;
        let off_btn_rect = RECT {
            left: inner_r - sc(12.0) - off_w,
            top: toggle_top,
            right: inner_r - sc(12.0),
            bottom: toggle_top + toggle_h,
        };
        let live_btn_rect = RECT {
            left: off_btn_rect.left - live_w,
            top: toggle_top,
            right: off_btn_rect.left + 1,
            bottom: toggle_top + toggle_h,
        };
        y = header_rect.bottom;

        let buffer_rect = RECT {
            left: inner_l,
            top: y,
            right: inner_r,
            bottom: y + sc(BUFFER_H),
        };
        y = buffer_rect.bottom;

        let switch_monitor_rect = if snap.show_switch_main_monitor {
            let r = RECT {
                left: inner_l,
                top: y,
                right: inner_r,
                bottom: y + sc(SWITCH_MONITOR_H),
            };
            y = r.bottom;
            Some(r)
        } else {
            None
        };

        let update_banner_rect = if snap.update_banner.is_some() {
            let r = RECT {
                left: inner_l,
                top: y,
                right: inner_r,
                bottom: y + sc(UPDATE_BANNER_H),
            };
            y = r.bottom;
            Some(r)
        } else {
            None
        };

        // ── CAPTURE section ──────────────────────────────────────────────────────────
        let capture_hdr_rect = RECT {
            left: inner_l,
            top: y,
            right: inner_r,
            bottom: y + sc(SECTION_HDR_H),
        };
        y = capture_hdr_rect.bottom;

        let rec_row_rect = RECT {
            left: inner_l,
            top: y,
            right: inner_r,
            bottom: y + sc(REC_ROW_H),
        };
        y = rec_row_rect.bottom;

        let mid_x = inner_l + inner_w / 2;
        let tile_h = sc(CAPTURE_TILE_H);
        let tile_short_rect = RECT {
            left: inner_l,
            top: y,
            right: mid_x,
            bottom: y + tile_h,
        };
        let tile_long_rect = RECT {
            left: mid_x,
            top: y,
            right: inner_r,
            bottom: y + tile_h,
        };
        y += tile_h;
        let tile_shot_rect = RECT {
            left: inner_l,
            top: y,
            right: mid_x,
            bottom: y + tile_h,
        };
        let tile_mark_rect = RECT {
            left: mid_x,
            top: y,
            right: inner_r,
            bottom: y + tile_h,
        };
        y += tile_h;

        // ── WORKSPACE section (built-in Wisp HUD & desktop windows) ─────────────────
        let workspace_hdr_rect = RECT {
            left: inner_l,
            top: y,
            right: inner_r,
            bottom: y + sc(SECTION_HDR_H),
        };
        y = workspace_hdr_rect.bottom;

        let row_h = sc(LIST_ROW_H);
        let workspace_actions = [
            TrayMenuAction::ToggleOverlay,
            TrayMenuAction::OpenClips,
            TrayMenuAction::OpenSettings,
        ];
        let mut workspace_rows = Vec::with_capacity(workspace_actions.len());
        for action in workspace_actions {
            let r = RECT {
                left: inner_l,
                top: y,
                right: inner_r,
                bottom: y + row_h,
            };
            workspace_rows.push((action, r));
            y = r.bottom;
        }

        // ── EXTENSIONS section (installed companion extensions + overlay controls) ───
        let extensions_hdr_rect = RECT {
            left: inner_l,
            top: y,
            right: inner_r,
            bottom: y + sc(SECTION_HDR_H),
        };
        y = extensions_hdr_rect.bottom;

        let mut extension_actions = Vec::with_capacity(4);
        if snap.extensions.review_extension.is_some() {
            extension_actions.push(TrayMenuAction::OpenExtensionReview);
        }
        if snap.extensions.has_overlay() {
            extension_actions.push(TrayMenuAction::ToggleExtensionOverlay);
            extension_actions.push(TrayMenuAction::ToggleExtensionOverlayLock);
        }
        extension_actions.push(TrayMenuAction::OpenExtensions);

        let mut extension_rows = Vec::with_capacity(extension_actions.len());
        for action in extension_actions {
            let r = RECT {
                left: inner_l,
                top: y,
                right: inner_r,
                bottom: y + row_h,
            };
            extension_rows.push((action, r));
            y = r.bottom;
        }

        // ── FILES & DIAGNOSTICS 4-column utility grid ───────────────────────────────
        let tools_hdr_rect = RECT {
            left: inner_l,
            top: y,
            right: inner_r,
            bottom: y + sc(SECTION_HDR_H),
        };
        y = tools_hdr_rect.bottom;

        let util_h = sc(UTILITY_CELL_H);
        let col1_r = inner_l + inner_w / 4;
        let col2_r = inner_l + (inner_w * 2) / 4;
        let col3_r = inner_l + (inner_w * 3) / 4;
        let tool_cells = [
            (
                TrayMenuAction::OpenClipsFolder,
                RECT {
                    left: inner_l,
                    top: y,
                    right: col1_r,
                    bottom: y + util_h,
                },
            ),
            (
                TrayMenuAction::OpenLogsFolder,
                RECT {
                    left: col1_r,
                    top: y,
                    right: col2_r,
                    bottom: y + util_h,
                },
            ),
            (
                TrayMenuAction::ExportDiagnostics,
                RECT {
                    left: col2_r,
                    top: y,
                    right: col3_r,
                    bottom: y + util_h,
                },
            ),
            (
                TrayMenuAction::ReportBug,
                RECT {
                    left: col3_r,
                    top: y,
                    right: inner_r,
                    bottom: y + util_h,
                },
            ),
        ];
        y += util_h;

        // ── Footer Quit bar ──────────────────────────────────────────────────────────
        let footer_rect = RECT {
            left: inner_l,
            top: y,
            right: inner_r,
            bottom: y + sc(FOOTER_H),
        };
        y = footer_rect.bottom + inset;

        // Build ordered interactive hit-list (matching visual top-to-bottom keyboard traversal).
        let mut hits = Vec::with_capacity(21);
        hits.push(HitItem {
            action: TrayMenuAction::StartReplay,
            rect: live_btn_rect,
        });
        hits.push(HitItem {
            action: TrayMenuAction::StopReplay,
            rect: off_btn_rect,
        });
        if let Some(r) = switch_monitor_rect {
            hits.push(HitItem {
                action: TrayMenuAction::SwitchMainMonitor,
                rect: r,
            });
        }
        if let Some(r) = update_banner_rect {
            hits.push(HitItem {
                action: TrayMenuAction::UpdateAction,
                rect: r,
            });
        }
        hits.push(HitItem {
            action: TrayMenuAction::ToggleRecording,
            rect: rec_row_rect,
        });
        hits.push(HitItem {
            action: TrayMenuAction::ShortClip,
            rect: tile_short_rect,
        });
        hits.push(HitItem {
            action: TrayMenuAction::LongClip,
            rect: tile_long_rect,
        });
        hits.push(HitItem {
            action: TrayMenuAction::Screenshot,
            rect: tile_shot_rect,
        });
        hits.push(HitItem {
            action: TrayMenuAction::Bookmark,
            rect: tile_mark_rect,
        });
        for &(action, rect) in &workspace_rows {
            hits.push(HitItem { action, rect });
        }
        for &(action, rect) in &extension_rows {
            hits.push(HitItem { action, rect });
        }
        for &(action, rect) in &tool_cells {
            hits.push(HitItem { action, rect });
        }
        hits.push(HitItem {
            action: TrayMenuAction::Quit,
            rect: footer_rect,
        });

        Self {
            width,
            height: y,
            header_rect,
            buffer_rect,
            switch_monitor_rect,
            update_banner_rect,
            capture_hdr_rect,
            rec_row_rect,
            tile_short_rect,
            tile_long_rect,
            tile_shot_rect,
            tile_mark_rect,
            workspace_hdr_rect,
            workspace_rows,
            extensions_hdr_rect,
            extension_rows,
            tools_hdr_rect,
            tool_cells,
            footer_rect,
            live_btn_rect,
            off_btn_rect,
            hits,
        }
    }

    pub(crate) fn hit_test(&self, x: i32, y: i32) -> Option<TrayMenuAction> {
        self.hits
            .iter()
            .find(|item| pt_in_rect(item.rect, x, y))
            .map(|item| item.action)
    }

    fn step_selection(
        &self,
        current: Option<TrayMenuAction>,
        delta: isize,
    ) -> Option<TrayMenuAction> {
        if self.hits.is_empty() {
            return None;
        }
        let len = self.hits.len() as isize;
        let next_idx = match current.and_then(|a| self.hits.iter().position(|h| h.action == a)) {
            Some(idx) => (idx as isize + delta).rem_euclid(len) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    (len - 1) as usize
                }
            }
        };
        Some(self.hits[next_idx].action)
    }

    fn first_action(&self) -> Option<TrayMenuAction> {
        self.hits.first().map(|h| h.action)
    }

    fn last_action(&self) -> Option<TrayMenuAction> {
        self.hits.last().map(|h| h.action)
    }
}

/// Compute screen placement for the popup menu anchored cleanly to `cursor` while clamping
/// strictly inside `work` (never overlapping the taskbar or clipping off multi-monitor edges).
#[must_use]
pub(crate) fn compute_menu_rect(
    cursor: POINT,
    menu_w: i32,
    menu_h: i32,
    work: RECT,
    monitor: RECT,
    scale: f32,
) -> RECT {
    let margin = (8.0 * scale).round() as i32;
    let gap = (6.0 * scale).round() as i32;

    let work_w = (work.right - work.left).max(1);
    let work_h = (work.bottom - work.top).max(1);
    let min_x = work.left + margin;
    let max_x = (work.right - margin - menu_w).max(work.left);
    let min_y = work.top + margin;
    let max_y = (work.bottom - margin - menu_h).max(work.top);

    // Horizontal: prefer aligning left edge to cursor; flip leftwards if it would overflow right.
    let raw_x = if cursor.x + menu_w <= work.right - margin {
        cursor.x
    } else {
        cursor.x - menu_w
    };
    let x = if menu_w + 2 * margin <= work_w {
        raw_x.clamp(min_x, max_x)
    } else {
        work.left
    };

    // Vertical: taskbar is normally at the bottom, so open above cursor when in lower half or
    // when space above fits comfortably; open below when cursor is near a top taskbar.
    let mon_mid_y = monitor.top + (monitor.bottom - monitor.top) / 2;
    let open_above = cursor.y >= mon_mid_y || (cursor.y - gap - menu_h >= min_y);
    let raw_y = if open_above {
        cursor.y.min(work.bottom - margin) - gap - menu_h
    } else {
        cursor.y.max(work.top + margin) + gap
    };
    let y = if menu_h + 2 * margin <= work_h {
        raw_y.clamp(min_y, max_y)
    } else {
        work.top
    };

    RECT {
        left: x,
        top: y,
        right: x + menu_w,
        bottom: y + menu_h,
    }
}

fn monitor_info_and_dpi(pt: POINT) -> (RECT, RECT, f32) {
    // SAFETY: Standard read-only Win32 monitor + per-monitor DPI queries.
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (work, monitor) = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            (mi.rcWork, mi.rcMonitor)
        } else {
            let fallback = RECT {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            };
            (fallback, fallback)
        };
        let mut dpi_x = 96_u32;
        let mut dpi_y = 96_u32;
        let scale = if GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x > 0
        {
            dpi_x as f32 / 96.0
        } else {
            1.0
        };
        (work, monitor, scale)
    }
}

// ── Thread-local Tray Menu Popup Host (lives on `win32-tray-hotkey` thread) ───────────────────

type SnapshotFn = Box<dyn Fn() -> TrayMenuSnapshot>;
type DispatchFn = Box<dyn Fn(TrayMenuAction)>;

/// Visual render key for skipping redundant 250ms timer repaints when nothing visible changed.
#[derive(Clone, Debug, Eq, PartialEq)]
struct TrayMenuRenderKey {
    dpi: u32,
    focused: Option<TrayMenuAction>,
    replay_buffering: bool,
    is_running: bool,
    is_starting: bool,
    is_waiting_target: bool,
    is_error: bool,
    is_recording: bool,
    recording_starting: bool,
    recording_elapsed_secs: u64,
    buffered_secs: u16,
    target_lookback_secs: u16,
    lit_ticks: u8,
    active_codec_label: String,
    target_fps: u32,
    active_bookmarks: usize,
    show_switch_main_monitor: bool,
    update_banner: Option<UpdateBannerInfo>,
    short_clip_secs: u16,
    long_clip_secs: u16,
    overlay_hotkey: String,
    cope_overlay_hotkey: String,
    record_hotkey: String,
    short_clip_hotkey: String,
    save_hotkey: String,
    screenshot_hotkey: String,
    bookmark_hotkey: String,
    app_version: String,
    extensions: TrayExtensionInfo,
}

impl TrayMenuRenderKey {
    fn from_state(snap: &TrayMenuSnapshot, focused: Option<TrayMenuAction>, dpi: u32) -> Self {
        let lit_ticks = if snap.replay_buffering {
            ((snap.buffer_fill_frac() * 36.0).round() as usize).min(36) as u8
        } else {
            0
        };
        let recording_elapsed_secs = if snap.is_recording && !snap.recording_starting {
            snap.recording_elapsed_secs.max(0.0).floor() as u64
        } else {
            0
        };
        Self {
            dpi,
            focused,
            replay_buffering: snap.replay_buffering,
            is_running: snap.is_running,
            is_starting: snap.is_starting,
            is_waiting_target: snap.is_waiting_target,
            is_error: snap.is_error,
            is_recording: snap.is_recording,
            recording_starting: snap.recording_starting,
            recording_elapsed_secs,
            buffered_secs: snap.buffered_secs as u16,
            target_lookback_secs: snap.target_lookback_secs,
            lit_ticks,
            active_codec_label: snap.active_codec_label.clone(),
            target_fps: snap.target_fps,
            active_bookmarks: snap.active_bookmarks,
            show_switch_main_monitor: snap.show_switch_main_monitor,
            update_banner: snap.update_banner.clone(),
            short_clip_secs: snap.short_clip_secs,
            long_clip_secs: snap.long_clip_secs,
            overlay_hotkey: snap.overlay_hotkey.clone(),
            cope_overlay_hotkey: snap.cope_overlay_hotkey.clone(),
            record_hotkey: snap.record_hotkey.clone(),
            short_clip_hotkey: snap.short_clip_hotkey.clone(),
            save_hotkey: snap.save_hotkey.clone(),
            screenshot_hotkey: snap.screenshot_hotkey.clone(),
            bookmark_hotkey: snap.bookmark_hotkey.clone(),
            app_version: snap.app_version.clone(),
            extensions: snap.extensions.clone(),
        }
    }
}

fn tray_timer_should_repaint(
    last_painted: Option<&TrayMenuRenderKey>,
    next: &TrayMenuRenderKey,
    resized: bool,
) -> bool {
    resized || last_painted != Some(next)
}

struct TrayMenuState {
    hwnd: Option<HWND>,
    dcomp: DCompPresenter,
    dib: DibCache,
    fonts: Option<MenuFonts>,
    last_render_key: Option<TrayMenuRenderKey>,
    visible: bool,
    opening: bool,
    became_foreground: bool,
    anchor_cursor: POINT,
    scale: f32,
    exclude_from_capture: bool,
    snapshot: Option<TrayMenuSnapshot>,
    layout: Option<TrayMenuLayout>,
    focused: Option<TrayMenuAction>,
    pressed: Option<TrayMenuAction>,
    tracking_mouse: bool,
    last_hidden_at: Option<Instant>,
    build_snapshot: Option<SnapshotFn>,
    on_action: Option<DispatchFn>,
}

impl TrayMenuState {
    /// Release all DirectComposition, GDI DIB, and cached HFONT handles (`0 B` idle RAM).
    fn release_render_cache(&mut self) {
        self.dcomp.release();
        self.dib.release();
        self.fonts = None;
        self.last_render_key = None;
    }
}

impl Default for TrayMenuState {
    fn default() -> Self {
        Self {
            hwnd: None,
            dcomp: DCompPresenter::default(),
            dib: DibCache::default(),
            fonts: None,
            last_render_key: None,
            visible: false,
            opening: false,
            became_foreground: false,
            anchor_cursor: POINT::default(),
            scale: 1.0,
            exclude_from_capture: false,
            snapshot: None,
            layout: None,
            focused: None,
            pressed: None,
            tracking_mouse: false,
            last_hidden_at: None,
            build_snapshot: None,
            on_action: None,
        }
    }
}

thread_local! {
    static MENU_STATE: RefCell<TrayMenuState> = RefCell::new(TrayMenuState::default());
}

/// Sync capture-exclusion affinity onto the tray menu popup if already created.
pub(crate) fn set_capture_excluded(excluded: bool) {
    MENU_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.exclude_from_capture = excluded;
        if let Some(hwnd) = st.hwnd {
            apply_display_affinity(hwnd, excluded);
        }
    });
}

/// Returns `true` when the custom tray menu is open or was just dismissed (prevents a tray-icon
/// click intended to dismiss the menu from immediately toggling the Minimal HUD).
pub(crate) fn was_recently_open(window: Duration) -> bool {
    MENU_STATE.with(|cell| {
        let st = cell.borrow();
        if st.visible {
            return true;
        }
        st.last_hidden_at.is_some_and(|t| t.elapsed() <= window)
    })
}

/// Hide the custom tray context menu if currently open and release all DirectComposition VRAM.
pub(crate) fn hide_menu() {
    let hwnd = MENU_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        let was_visible = st.visible;
        st.visible = false;
        st.opening = false;
        st.became_foreground = false;
        st.focused = None;
        st.pressed = None;
        st.tracking_mouse = false;
        if was_visible {
            st.last_hidden_at = Some(Instant::now());
        }
        st.release_render_cache();
        st.hwnd
    });
    if let Some(hwnd) = hwnd {
        // SAFETY: Stops the live refresh timer and hides our own popup HWND (`0%` idle CPU).
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_LIVE_REFRESH_ID);
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

/// Destroy the hidden popup HWND cleanly when the tray message loop exits.
pub(crate) fn destroy_menu_window() {
    hide_menu();
    let hwnd = MENU_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.build_snapshot = None;
        st.on_action = None;
        st.hwnd.take()
    });
    if let Some(hwnd) = hwnd {
        // SAFETY: Destroys our own tray menu popup HWND during tray thread teardown.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

/// Open (or reposition & refresh) the custom Obsidian Grid tray context menu anchored near the
/// current cursor position on the tray monitor.
pub(crate) fn show_tray_menu(
    exclude_from_capture: bool,
    build_snapshot: impl Fn() -> TrayMenuSnapshot + 'static,
    on_action: impl Fn(TrayMenuAction) + 'static,
) {
    let mut pt = POINT::default();
    // SAFETY: Standard read-only cursor position query.
    let _ = unsafe { GetCursorPos(&mut pt) };
    let (work, monitor, scale) = monitor_info_and_dpi(pt);

    let snap = build_snapshot();
    let layout = TrayMenuLayout::compute(&snap, scale);
    let target_rect = compute_menu_rect(pt, layout.width, layout.height, work, monitor, scale);

    // Lazily create the popup HWND strictly outside any `MENU_STATE` borrow so synchronous Win32
    // creation messages delivered to `tray_menu_wnd_proc` can never trigger `RefCell` re-entrancy.
    let existing_hwnd = MENU_STATE.with(|cell| cell.borrow().hwnd);
    let hwnd = match existing_hwnd {
        Some(h) => h,
        None => match create_menu_hwnd(layout.width, layout.height) {
            Ok(h) => h,
            Err(err) => {
                warn!(error = %err, "failed to create custom Win32 tray menu window");
                return;
            }
        },
    };

    MENU_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.hwnd = Some(hwnd);
        st.exclude_from_capture = exclude_from_capture;
        st.build_snapshot = Some(Box::new(build_snapshot));
        st.on_action = Some(Box::new(on_action));
        st.anchor_cursor = pt;
        st.scale = scale;
        st.snapshot = Some(snap);
        st.layout = Some(layout);
        st.last_render_key = None;
        st.focused = None;
        st.pressed = None;
        st.tracking_mouse = false;
        st.opening = true;
        st.became_foreground = false;
        st.visible = true;
    });

    apply_display_affinity(hwnd, exclude_from_capture);

    // SAFETY: Positions, activates, shows, and schedules the 250ms live readout timer strictly
    // on our own tray context menu popup HWND.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            target_rect.left,
            target_rect.top,
            target_rect.right - target_rect.left,
            target_rect.bottom - target_rect.top,
            SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
        let is_fg = GetForegroundWindow() == hwnd;
        MENU_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            st.opening = false;
            st.became_foreground = is_fg;
        });
        let _ = SetTimer(
            Some(hwnd),
            TIMER_LIVE_REFRESH_ID,
            TIMER_LIVE_REFRESH_MS,
            None,
        );
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn create_menu_hwnd(width: i32, height: i32) -> windows_core::Result<HWND> {
    let class_w = to_wide_z(TRAY_MENU_CLASS_NAME);
    let title_w = to_wide_z(TRAY_MENU_WINDOW_TITLE);
    // SAFETY: Registers and creates our own activating topmost DirectComposition popup HWND.
    unsafe {
        let hinstance = GetModuleHandleW(None).ok().map(Into::into);
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_menu_wnd_proc),
            hInstance: hinstance.unwrap_or_default(),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            PCWSTR(class_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            WS_POPUP,
            0,
            0,
            width,
            height,
            None,
            None,
            hinstance,
            None,
        )
    }
}

fn apply_display_affinity(hwnd: HWND, exclude: bool) {
    // SAFETY: Updates display affinity strictly on our own popup HWND.
    unsafe {
        let _ = SetWindowDisplayAffinity(
            hwnd,
            if exclude {
                WDA_EXCLUDEFROMCAPTURE
            } else {
                WDA_NONE
            },
        );
    }
}

fn invoke_menu_action(hwnd: HWND, action: TrayMenuAction) {
    let keep_open = action.keeps_menu_open();
    if !keep_open {
        // Grant foreground activation rights before hiding the popup so newly launched Explorer
        // windows, companion extensions, and `--app-window` pop cleanly into the foreground.
        // SAFETY: Standard Win32 foreground handoff while our popup holds foreground focus.
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        hide_menu();
    } else {
        // Apply immediate optimistic toggle so `[ LIVE | OFF ]` reflects the click with zero lag.
        MENU_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            if let Some(ref mut snap) = st.snapshot {
                match action {
                    TrayMenuAction::StartReplay => {
                        snap.replay_buffering = true;
                        snap.is_starting = !snap.is_running;
                    }
                    TrayMenuAction::StopReplay => {
                        snap.replay_buffering = false;
                        snap.is_running = false;
                        snap.is_starting = false;
                        snap.is_waiting_target = false;
                    }
                    _ => {}
                }
            }
        });
    }

    // Extract callback invocation cleanly without holding `RefCell` across user callbacks.
    let mut dispatch: Option<DispatchFn> = None;
    MENU_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        dispatch = st.on_action.take();
    });
    if let Some(cb) = dispatch {
        cb(action);
        MENU_STATE.with(|cell| {
            let mut st = cell.borrow_mut();
            if st.on_action.is_none() {
                st.on_action = Some(cb);
            }
        });
    }

    if keep_open {
        // SAFETY: Repaints immediately after in-place toggle.
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

fn refresh_live_snapshot(hwnd: HWND) {
    let (visible, became_fg, builder) = MENU_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if !st.visible {
            return (false, false, None);
        }
        (true, st.became_foreground, st.build_snapshot.take())
    });
    if !visible {
        return;
    }
    // Safety net: if the popup previously gained foreground focus and later lost it without
    // delivering `WM_ACTIVATE(WA_INACTIVE)`, dismiss cleanly instead of lingering topmost.
    // SAFETY: Read-only foreground HWND check.
    if became_fg && unsafe { GetForegroundWindow() } != hwnd {
        if let Some(build) = builder {
            MENU_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if st.build_snapshot.is_none() {
                    st.build_snapshot = Some(build);
                }
            });
        }
        hide_menu();
        return;
    }
    let Some(build) = builder else {
        return;
    };
    let next_snap = build();
    let (resize_info, needs_repaint) = MENU_STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.build_snapshot.is_none() {
            st.build_snapshot = Some(build);
        }
        if !st.visible {
            return (None, false);
        }
        let next_key = TrayMenuRenderKey::from_state(&next_snap, st.focused, dpi_key(st.scale));
        let prev_size = st.layout.as_ref().map(|l| (l.width, l.height));
        let next_layout = TrayMenuLayout::compute(&next_snap, st.scale);
        let new_size = (next_layout.width, next_layout.height);
        let resized = prev_size != Some(new_size);
        let repaint = tray_timer_should_repaint(st.last_render_key.as_ref(), &next_key, resized);
        st.snapshot = Some(next_snap);
        st.layout = Some(next_layout);
        let resize = if resized {
            Some((st.anchor_cursor, new_size.0, new_size.1))
        } else {
            None
        };
        (resize, repaint)
    });

    if let Some((anchor_pt, w, h)) = resize_info {
        // Keep the popup anchored to its original tray click point rather than jumping to the
        // moving mouse pointer if a dynamic banner appears while the menu is open.
        let (work, monitor, scale) = monitor_info_and_dpi(anchor_pt);
        let rect = compute_menu_rect(anchor_pt, w, h, work, monitor, scale);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                rect.left,
                rect.top,
                w,
                h,
                SWP_NOOWNERZORDER,
            );
        }
    }

    if needs_repaint {
        // SAFETY: Triggers redraw only when visible menu state or geometry changed.
        unsafe {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

unsafe extern "system" fn tray_menu_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_ACTIVATE => {
            let state = (wparam.0 & 0xFFFF) as u32;
            if state == WA_INACTIVE {
                let opening = MENU_STATE.with(|cell| cell.borrow().opening);
                if !opening {
                    hide_menu();
                }
            } else {
                MENU_STATE.with(|cell| {
                    cell.borrow_mut().became_foreground = true;
                });
            }
            LRESULT(0)
        }
        WM_KILLFOCUS | WM_CANCELMODE => {
            let opening = MENU_STATE.with(|cell| cell.borrow().opening);
            if !opening {
                hide_menu();
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_LIVE_REFRESH_ID {
                refresh_live_snapshot(hwnd);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (mx, my) = extract_mouse_xy(lparam);
            let mut need_track = false;
            let mut changed = false;
            MENU_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                if !st.tracking_mouse {
                    st.tracking_mouse = true;
                    need_track = true;
                }
                let next_hover = st.layout.as_ref().and_then(|l| l.hit_test(mx, my));
                if next_hover != st.focused {
                    st.focused = next_hover;
                    changed = true;
                }
            });
            if need_track {
                request_mouse_leave_tracking(hwnd);
            }
            if changed {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let changed = MENU_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                st.tracking_mouse = false;
                st.pressed = None;
                let had = st.focused.is_some();
                st.focused = None;
                had
            });
            if changed {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let is_interactive = MENU_STATE.with(|cell| cell.borrow().focused.is_some());
            let cursor_id = if is_interactive { IDC_HAND } else { IDC_ARROW };
            unsafe {
                if let Ok(cur) = LoadCursorW(None, cursor_id) {
                    SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        WM_LBUTTONDOWN => {
            let (mx, my) = extract_mouse_xy(lparam);
            MENU_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                let hit = st.layout.as_ref().and_then(|l| l.hit_test(mx, my));
                st.pressed = hit;
                st.focused = hit;
            });
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            let (mx, my) = extract_mouse_xy(lparam);
            let triggered = MENU_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                let hit = st.layout.as_ref().and_then(|l| l.hit_test(mx, my));
                let prev_pressed = st.pressed.take();
                if msg == WM_LBUTTONUP {
                    // Require both press and release on the same interactive item so dragging off
                    // cancels cleanly and dragging from non-interactive space never misfires.
                    hit.filter(|&a| prev_pressed == Some(a))
                } else {
                    None
                }
            });
            if let Some(action) = triggered {
                invoke_menu_action(hwnd, action);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_ESCAPE.0 {
                hide_menu();
                return LRESULT(0);
            }
            if vk == VK_RETURN.0 || vk == VK_SPACE.0 {
                let focused = MENU_STATE.with(|cell| cell.borrow().focused);
                if let Some(action) = focused {
                    invoke_menu_action(hwnd, action);
                }
                return LRESULT(0);
            }
            // SAFETY: Read-only modifier key state query for Shift+Tab reverse navigation.
            let shift_down = unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0;
            let next_focus = MENU_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                let layout = st.layout.as_ref()?;
                let next = if vk == VK_TAB.0 {
                    layout.step_selection(st.focused, if shift_down { -1 } else { 1 })
                } else if vk == VK_DOWN.0 || vk == VK_RIGHT.0 {
                    layout.step_selection(st.focused, 1)
                } else if vk == VK_UP.0 || vk == VK_LEFT.0 {
                    layout.step_selection(st.focused, -1)
                } else if vk == VK_HOME.0 {
                    layout.first_action()
                } else if vk == VK_END.0 {
                    layout.last_action()
                } else {
                    return None;
                };
                if next != st.focused {
                    st.focused = next;
                    Some(())
                } else {
                    None
                }
            });
            if next_focus.is_some() {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_PAINT => {
            paint_menu_window(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            MENU_STATE.with(|cell| {
                let mut st = cell.borrow_mut();
                st.release_render_cache();
                st.visible = false;
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn paint_menu_window(hwnd: HWND) {
    let paint = BeginPaintGuard::begin(hwnd);
    let w = paint.width();
    let h = paint.height();

    MENU_STATE.with(|cell| {
        let st = &mut *cell.borrow_mut();
        let (Some(snap), Some(layout)) = (st.snapshot.as_ref(), st.layout.as_ref()) else {
            return;
        };
        let Some(dib) = st.dib.ensure(w, h) else {
            return;
        };
        let fonts = MenuFonts::ensure(&mut st.fonts, st.scale);

        // Pass 1: Obsidian canvas + architectural dot grid directly in BGRA pixels.
        fill_obsidian_dot_grid(dib.flush_and_pixels_mut(), w as usize, h as usize, st.scale);

        // Pass 2: GDI architectural cells, hairline grid seams, segmented tick bar, keycaps & ClearType text.
        paint_gdi_layers(dib.dc(), fonts, snap, layout, st.focused, st.scale);

        // Pass 3: Official Wisp brand logo, tinted Rune Icons, and anti-aliased live indicator dots.
        paint_sprites_and_dots(
            dib.flush_and_pixels_mut(),
            w as usize,
            h as usize,
            snap,
            layout,
            st.focused,
            st.scale,
        );

        st.last_render_key = Some(TrayMenuRenderKey::from_state(
            snap,
            st.focused,
            dpi_key(st.scale),
        ));

        // Pass 4: Present via DirectComposition Flip-Model MPO (opaque obsidian frame).
        let final_slice = dib.flush_and_pixels();
        let _ = st
            .dcomp
            .present_bgra(hwnd, final_slice, w as u32, h as u32, 255);
    });
}

/// Render a complete tray menu frame into an offscreen BGRA buffer (shared by visual tests).
#[cfg(test)]
pub(crate) fn render_menu_preview_bgra(
    snap: &TrayMenuSnapshot,
    focused: Option<TrayMenuAction>,
    scale: f32,
) -> Option<(u32, u32, Vec<u8>)> {
    let layout = TrayMenuLayout::compute(snap, scale);
    let mut dib = crate::win32_util::TopDownDib::new(layout.width, layout.height)?;
    let fonts = MenuFonts::create(scale);
    let w = dib.width() as usize;
    let h = dib.height() as usize;

    fill_obsidian_dot_grid(dib.flush_and_pixels_mut(), w, h, scale);
    paint_gdi_layers(dib.dc(), &fonts, snap, &layout, focused, scale);
    paint_sprites_and_dots(
        dib.flush_and_pixels_mut(),
        w,
        h,
        snap,
        &layout,
        focused,
        scale,
    );

    Some((w as u32, h as u32, dib.flush_and_pixels().to_vec()))
}

// ── Direct BGRA Software Primitives (Obsidian Dot Grid + Smooth AA Dots) ──────────────────────

fn fill_obsidian_dot_grid(bgra: &mut [u8], w: usize, h: usize, scale: f32) {
    for px in bgra.as_chunks_mut::<4>().0 {
        px[0] = BG_OBSIDIAN.2;
        px[1] = BG_OBSIDIAN.1;
        px[2] = BG_OBSIDIAN.0;
        px[3] = 255;
    }
    let step = (16.0 * scale).round().max(10.0) as usize;
    let offset = step / 2;
    let dot_sz = if scale >= 1.5 { 2 } else { 1 };
    let mut y = offset;
    while y + dot_sz < h {
        let mut x = offset;
        while x + dot_sz < w {
            for dy in 0..dot_sz {
                let row = (y + dy) * w * 4;
                for dx in 0..dot_sz {
                    let off = row + (x + dx) * 4;
                    bgra[off] = DOT_GRID.2;
                    bgra[off + 1] = DOT_GRID.1;
                    bgra[off + 2] = DOT_GRID.0;
                }
            }
            x += step;
        }
        y += step;
    }
}

fn blend_aa_circle(
    bgra: &mut [u8],
    w: usize,
    h: usize,
    cx: f32,
    cy: f32,
    radius: f32,
    col: (u8, u8, u8),
) {
    let x0 = (cx - radius - 1.0).floor().max(0.0) as usize;
    let y0 = (cy - radius - 1.0).floor().max(0.0) as usize;
    let x1 = ((cx + radius + 1.0).ceil() as usize).min(w);
    let y1 = ((cy + radius + 1.0).ceil() as usize).min(h);
    let (sr, sg, sb) = (f32::from(col.0), f32::from(col.1), f32::from(col.2));

    for py in y0..y1 {
        let dy = (py as f32 + 0.5) - cy;
        let row = py * w * 4;
        for px in x0..x1 {
            let dx = (px as f32 + 0.5) - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.002 {
                continue;
            }
            let inv = 1.0 - cov;
            let off = row + px * 4;
            bgra[off] = (sb * cov + f32::from(bgra[off]) * inv).round() as u8;
            bgra[off + 1] = (sg * cov + f32::from(bgra[off + 1]) * inv).round() as u8;
            bgra[off + 2] = (sr * cov + f32::from(bgra[off + 2]) * inv).round() as u8;
        }
    }
}

// ── GDI Drawing Helpers ───────────────────────────────────────────────────────────────────────

unsafe fn fill_solid(dc: HDC, r: RECT, col: (u8, u8, u8)) {
    unsafe {
        let br = CreateSolidBrush(color_ref(col));
        FillRect(dc, &r, br);
        let _ = DeleteObject(br.into());
    }
}

unsafe fn stroke_rect(dc: HDC, r: RECT, col: (u8, u8, u8)) {
    unsafe {
        let br = CreateSolidBrush(color_ref(col));
        FrameRect(dc, &r, br);
        let _ = DeleteObject(br.into());
    }
}

unsafe fn draw_hline(dc: HDC, left: i32, right: i32, y: i32, col: (u8, u8, u8)) {
    unsafe {
        fill_solid(
            dc,
            RECT {
                left,
                top: y,
                right,
                bottom: y + 1,
            },
            col,
        );
    }
}

unsafe fn draw_vline(dc: HDC, x: i32, top: i32, bottom: i32, col: (u8, u8, u8)) {
    unsafe {
        fill_solid(
            dc,
            RECT {
                left: x,
                top,
                right: x + 1,
                bottom,
            },
            col,
        );
    }
}

unsafe fn draw_text_line(
    dc: HDC,
    font: HFONT,
    col: (u8, u8, u8),
    rect: RECT,
    text: &str,
    flags: u32,
) {
    unsafe {
        let old = SelectObject(dc, font.into());
        SetTextColor(dc, color_ref(col));
        let mut wide = to_wide_slice(text);
        let mut r = rect;
        DrawTextW(
            dc,
            &mut wide,
            &mut r,
            windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(flags | DT_NOPREFIX.0),
        );
        SelectObject(dc, old);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_badge(
    dc: HDC,
    font: HFONT,
    rect: RECT,
    bg: (u8, u8, u8),
    border: (u8, u8, u8),
    fg: (u8, u8, u8),
    label: &str,
) {
    unsafe {
        fill_solid(dc, rect, bg);
        stroke_rect(dc, rect, border);
        draw_text_line(
            dc,
            font,
            fg,
            rect,
            label,
            DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
        );
    }
}

unsafe fn measure_text_width(dc: HDC, font: HFONT, text: &str) -> i32 {
    unsafe {
        let old = SelectObject(dc, font.into());
        let mut wide = to_wide_slice(text);
        let mut r = RECT::default();
        DrawTextW(
            dc,
            &mut wide,
            &mut r,
            DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
        );
        SelectObject(dc, old);
        (r.right - r.left).max(0)
    }
}

fn measure_keycap_width(text: &str, scale: f32) -> i32 {
    let chars = text.chars().count().max(2) as f32;
    ((chars * 5.8 + 12.0) * scale).round() as i32
}

struct MenuFonts {
    dpi: u32,
    brand: HFONT,
    timer: HFONT,
    section: HFONT,
    row: HFONT,
    row_bold: HFONT,
    mono: HFONT,
    mono_bold: HFONT,
    micro: HFONT,
    micro_bold: HFONT,
    small: HFONT,
}

impl MenuFonts {
    fn create(scale: f32) -> Self {
        let sc = |v: f32| -> i32 { (v * scale).round() as i32 };
        Self {
            dpi: dpi_key(scale),
            brand: create_gdi_font(sc(17.0), 700, "Segoe UI"),
            timer: create_gdi_font(sc(15.0), 700, "Consolas"),
            section: create_gdi_font(sc(9.5), 700, "Consolas"),
            row: create_gdi_font(sc(12.5), 400, "Segoe UI"),
            row_bold: create_gdi_font(sc(12.5), 600, "Segoe UI"),
            mono: create_gdi_font(sc(10.5), 400, "Consolas"),
            mono_bold: create_gdi_font(sc(10.5), 700, "Consolas"),
            micro: create_gdi_font(sc(9.5), 400, "Consolas"),
            micro_bold: create_gdi_font(sc(9.5), 700, "Consolas"),
            small: create_gdi_font(sc(11.0), 600, "Segoe UI"),
        }
    }

    fn ensure(slot: &mut Option<Self>, scale: f32) -> &Self {
        let dpi = dpi_key(scale);
        if slot.as_ref().is_none_or(|f| f.dpi != dpi) {
            *slot = Some(Self::create(scale));
        }
        slot.as_ref().expect("MenuFonts initialized")
    }
}

impl Drop for MenuFonts {
    fn drop(&mut self) {
        // SAFETY: Every HFONT was created via `create_gdi_font` and is deselected prior to drop.
        unsafe {
            for f in [
                self.brand,
                self.timer,
                self.section,
                self.row,
                self.row_bold,
                self.mono,
                self.mono_bold,
                self.micro,
                self.micro_bold,
                self.small,
            ] {
                let _ = DeleteObject(f.into());
            }
        }
    }
}

// ── Pass 2: GDI Surfaces, Architectural Hairlines, Tick Bar, Keycaps & Typography ─────────────

fn paint_gdi_layers(
    dc: HDC,
    fonts: &MenuFonts,
    snap: &TrayMenuSnapshot,
    layout: &TrayMenuLayout,
    focused: Option<TrayMenuAction>,
    scale: f32,
) {
    let sc = |v: f32| -> i32 { (v * scale).round() as i32 };

    // SAFETY: All GDI objects drawn into `dc` are freed cleanly before returning.
    unsafe {
        let _ = SetBkMode(dc, TRANSPARENT);

        // ── Band 1: Brand Header + Segmented `[ LIVE | OFF ]` Power Toggle ───────────
        fill_solid(dc, layout.header_rect, BG_SURFACE);
        let brand_x = layout.header_rect.left + sc(38.0);
        let wisp_w = measure_text_width(dc, fonts.brand, "wisp").max(sc(34.0));
        let wisp_rect = RECT {
            left: brand_x,
            top: layout.header_rect.top - sc(1.0),
            right: brand_x + wisp_w + sc(2.0),
            bottom: layout.header_rect.bottom,
        };
        draw_text_line(
            dc,
            fonts.brand,
            TEXT_WHITE,
            wisp_rect,
            "wisp",
            DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
        );
        let dot_rect = RECT {
            left: brand_x + wisp_w + sc(1.0),
            top: layout.header_rect.top - sc(1.0),
            right: brand_x + wisp_w + sc(12.0),
            bottom: layout.header_rect.bottom,
        };
        draw_text_line(
            dc,
            fonts.brand,
            INDIGO_BORDER,
            dot_rect,
            ".",
            DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
        );

        // Segmented `[ LIVE | OFF ]` toggle
        let live_hover = focused == Some(TrayMenuAction::StartReplay);
        let off_hover = focused == Some(TrayMenuAction::StopReplay);
        let (live_bg, live_bd, live_fg, live_lbl) = if snap.is_replay_live() {
            (EMERALD_BG, EMERALD_BORDER, EMERALD, "LIVE")
        } else if snap.replay_buffering && snap.is_waiting_target {
            (AMBER_BG, AMBER_BORDER, AMBER, "WAIT")
        } else if snap.replay_buffering && snap.is_error {
            (CRIMSON_BG, CRIMSON_BORDER, CRIMSON, "ERR")
        } else if live_hover {
            (BG_CELL_HOVER, BORDER_HOVER, TEXT_WHITE, "LIVE")
        } else {
            (BG_OBSIDIAN, BORDER_GRID, TEXT_LABEL, "LIVE")
        };
        fill_solid(dc, layout.live_btn_rect, live_bg);
        stroke_rect(dc, layout.live_btn_rect, live_bd);
        let live_text_rect = RECT {
            left: layout.live_btn_rect.left + sc(16.0),
            top: layout.live_btn_rect.top,
            right: layout.live_btn_rect.right - sc(4.0),
            bottom: layout.live_btn_rect.bottom,
        };
        draw_text_line(
            dc,
            fonts.mono_bold,
            live_fg,
            live_text_rect,
            live_lbl,
            DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
        );

        let (off_bg, off_bd, off_fg) = if !snap.replay_buffering {
            (CRIMSON_BG, CRIMSON_BORDER, CRIMSON)
        } else if off_hover {
            (BG_CELL_HOVER, BORDER_HOVER, TEXT_WHITE)
        } else {
            (BG_OBSIDIAN, BORDER_GRID, TEXT_LABEL)
        };
        draw_badge(
            dc,
            fonts.mono_bold,
            layout.off_btn_rect,
            off_bg,
            off_bd,
            off_fg,
            "OFF",
        );
        draw_hline(
            dc,
            layout.header_rect.left,
            layout.header_rect.right,
            layout.header_rect.bottom - 1,
            BORDER_GRID,
        );

        // ── Band 2: Live Buffer Telemetry + 36-Tick Segmented Bar ────────────────────
        // Left side leaves obsidian dot-grid visible behind telemetry!
        let buf_pad_x = sc(12.0);
        let buf_top = layout.buffer_rect.top + sc(6.0);
        let buf_row_bot = buf_top + sc(20.0);

        let cur_str = format_mm_ss(snap.buffered_secs as u16);
        let max_str = format!("/ {}", format_mm_ss(snap.target_lookback_secs));
        let timer_x = layout.buffer_rect.left + buf_pad_x + sc(20.0);
        let cur_w = measure_text_width(dc, fonts.timer, &cur_str).max(sc(38.0));
        draw_text_line(
            dc,
            fonts.timer,
            if snap.replay_buffering {
                TEXT_WHITE
            } else {
                TEXT_LABEL
            },
            RECT {
                left: timer_x,
                top: buf_top,
                right: timer_x + cur_w + sc(2.0),
                bottom: buf_row_bot,
            },
            &cur_str,
            DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
        );
        draw_text_line(
            dc,
            fonts.mono,
            TEXT_LABEL,
            RECT {
                left: timer_x + cur_w + sc(6.0),
                top: buf_top + sc(1.0),
                right: timer_x + cur_w + sc(76.0),
                bottom: buf_row_bot,
            },
            &max_str,
            DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
        );

        // Right telemetry badge inside buffer cell (avoid repeating recording timer shown below)
        let right_edge = layout.buffer_rect.right - buf_pad_x;
        if snap.replay_buffering && snap.is_waiting_target {
            let bw = measure_keycap_width("WAITING", scale);
            let br = RECT {
                left: right_edge - bw,
                top: buf_top + sc(1.0),
                right: right_edge,
                bottom: buf_row_bot - sc(1.0),
            };
            draw_badge(
                dc,
                fonts.micro_bold,
                br,
                AMBER_BG,
                AMBER_BORDER,
                AMBER,
                "WAITING",
            );
        } else if snap.replay_buffering && snap.is_error {
            let bw = measure_keycap_width("PIPELINE ERR", scale);
            let br = RECT {
                left: right_edge - bw,
                top: buf_top + sc(1.0),
                right: right_edge,
                bottom: buf_row_bot - sc(1.0),
            };
            draw_badge(
                dc,
                fonts.micro_bold,
                br,
                CRIMSON_BG,
                CRIMSON_BORDER,
                CRIMSON,
                "PIPELINE ERR",
            );
        } else if snap.replay_buffering {
            let fps_txt = format!("{} FPS", snap.target_fps);
            let fps_w = measure_keycap_width(&fps_txt, scale);
            let fps_rect = RECT {
                left: right_edge - fps_w,
                top: buf_top + sc(1.0),
                right: right_edge,
                bottom: buf_row_bot - sc(1.0),
            };
            draw_badge(
                dc,
                fonts.micro,
                fps_rect,
                BG_KEYCAP,
                BORDER_GRID,
                TEXT_SECONDARY,
                &fps_txt,
            );
            let codec_w = measure_keycap_width(&snap.active_codec_label, scale);
            let codec_rect = RECT {
                left: fps_rect.left - sc(5.0) - codec_w,
                top: buf_top + sc(1.0),
                right: fps_rect.left - sc(5.0),
                bottom: buf_row_bot - sc(1.0),
            };
            draw_badge(
                dc,
                fonts.micro_bold,
                codec_rect,
                INDIGO_TINT,
                INDIGO_SOLID,
                INDIGO_SOFT,
                &snap.active_codec_label,
            );
        } else if snap.is_recording {
            let bw = measure_keycap_width("REC ONLY", scale);
            let br = RECT {
                left: right_edge - bw,
                top: buf_top + sc(1.0),
                right: right_edge,
                bottom: buf_row_bot - sc(1.0),
            };
            draw_badge(
                dc,
                fonts.micro_bold,
                br,
                CRIMSON_BG,
                CRIMSON_BORDER,
                CRIMSON,
                "REC ONLY",
            );
        } else {
            draw_text_line(
                dc,
                fonts.micro_bold,
                TEXT_MUTED,
                RECT {
                    left: right_edge - sc(90.0),
                    top: buf_top,
                    right: right_edge,
                    bottom: buf_row_bot,
                },
                "REPLAY OFF",
                DT_RIGHT.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
            );
        }

        // 36-tick segmented indigo-to-white buffer progress bar spanning exact [bar_l..bar_r]
        let bar_l = layout.buffer_rect.left + buf_pad_x;
        let bar_r = right_edge;
        let bar_w = (bar_r - bar_l).max(36);
        let bar_top = layout.buffer_rect.top + sc(32.0);
        let bar_bot = bar_top + sc(8.0).max(5);
        let ticks = 36_usize;
        let gap = sc(2.0).max(1);
        let span = bar_w + gap;
        let lit = if snap.replay_buffering {
            ((snap.buffer_fill_frac() * ticks as f32).round() as usize).min(ticks)
        } else {
            0
        };
        for i in 0..ticks {
            let tx0 = bar_l + ((i as i32 * span) / ticks as i32);
            let tx1 = (bar_l + (((i as i32 + 1) * span) / ticks as i32) - gap)
                .max(tx0 + 1)
                .min(bar_r);
            let tr = RECT {
                left: tx0,
                top: bar_top,
                right: tx1,
                bottom: bar_bot,
            };
            let col = if i < lit {
                let u = i as f32 / ticks as f32;
                let t = u * u;
                (
                    (79.0 + (248.0 - 79.0) * t) as u8,
                    (70.0 + (248.0 - 70.0) * t) as u8,
                    (229.0 + (250.0 - 229.0) * t) as u8,
                )
            } else {
                (24, 24, 34)
            };
            fill_solid(dc, tr, col);
        }
        draw_hline(
            dc,
            layout.buffer_rect.left,
            layout.buffer_rect.right,
            layout.buffer_rect.bottom - 1,
            BORDER_GRID,
        );

        // ── Band 3 (Optional): Switch Capture to Main Monitor ────────────────────────
        if let Some(r) = layout.switch_monitor_rect {
            let hov = focused == Some(TrayMenuAction::SwitchMainMonitor);
            fill_solid(dc, r, if hov { AMBER_BG_HOVER } else { AMBER_BG });
            draw_text_line(
                dc,
                fonts.small,
                if hov { TEXT_WHITE } else { AMBER },
                RECT {
                    left: r.left + sc(34.0),
                    top: r.top,
                    right: r.right - sc(26.0),
                    bottom: r.bottom,
                },
                "Switch Capture to Main Monitor",
                DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
            );
            draw_hline(dc, r.left, r.right, r.bottom - 1, AMBER_BORDER);
        }

        // ── Band 4 (Optional): Update Available Banner ───────────────────────────────
        if let (Some(r), Some(upd)) = (layout.update_banner_rect, snap.update_banner.as_ref()) {
            let hov = focused == Some(TrayMenuAction::UpdateAction);
            let (bg, seam, cta_bg, cta_fg, title, cta_lbl, ver_col) = if upd.ready_to_restart {
                (
                    if hov { EMERALD_BG_HOVER } else { EMERALD_BG },
                    EMERALD_BORDER,
                    EMERALD,
                    BG_OBSIDIAN,
                    "Restart to Update",
                    "RESTART",
                    EMERALD,
                )
            } else {
                (
                    if hov { INDIGO_TINT_HOVER } else { INDIGO_TINT },
                    INDIGO_SOLID,
                    TEXT_WHITE,
                    BG_OBSIDIAN,
                    "Update Available",
                    "UPDATE",
                    INDIGO_SOFT,
                )
            };
            fill_solid(dc, r, bg);
            let cta_w = sc(62.0);
            let cta_h = sc(22.0);
            let cta_rect = RECT {
                left: r.right - sc(12.0) - cta_w,
                top: r.top + (r.bottom - r.top - cta_h) / 2,
                right: r.right - sc(12.0),
                bottom: r.top + (r.bottom - r.top + cta_h) / 2,
            };
            draw_badge(
                dc,
                fonts.micro_bold,
                cta_rect,
                cta_bg,
                cta_bg,
                cta_fg,
                cta_lbl,
            );

            let text_l = r.left + sc(36.0);
            let text_r = cta_rect.left - sc(8.0);
            draw_text_line(
                dc,
                fonts.row_bold,
                TEXT_WHITE,
                RECT {
                    left: text_l,
                    top: r.top + sc(5.0),
                    right: text_r,
                    bottom: r.top + sc(22.0),
                },
                title,
                DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
            );
            let ver_label = format!("v{}", upd.version);
            draw_text_line(
                dc,
                fonts.micro,
                ver_col,
                RECT {
                    left: text_l,
                    top: r.top + sc(22.0),
                    right: text_r,
                    bottom: r.bottom - sc(4.0),
                },
                &ver_label,
                DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
            );
            draw_hline(dc, r.left, r.right, r.bottom - 1, seam);
        }

        // ── Band 5: CAPTURE Section ──────────────────────────────────────────────────
        paint_section_header(
            dc,
            fonts.section,
            layout.capture_hdr_rect,
            "CAPTURE",
            None,
            scale,
        );

        // 5a. Continuous Recording full-width bar
        let rec_hov = focused == Some(TrayMenuAction::ToggleRecording);
        let rec_bg = if snap.is_recording {
            if rec_hov {
                CRIMSON_BG_HOVER
            } else {
                CRIMSON_BG
            }
        } else if rec_hov {
            BG_CELL_HOVER
        } else {
            BG_SURFACE
        };
        fill_solid(dc, layout.rec_row_rect, rec_bg);
        if snap.is_recording {
            stroke_rect(dc, layout.rec_row_rect, CRIMSON_BORDER);
        } else if rec_hov {
            stroke_rect(dc, layout.rec_row_rect, BORDER_HOVER);
        }
        let mut rec_right_limit = layout.rec_row_rect.right - sc(12.0);
        if !snap.record_hotkey.is_empty() {
            let kw = measure_keycap_width(&snap.record_hotkey, scale);
            let kh = sc(18.0);
            let ky = layout.rec_row_rect.top
                + (layout.rec_row_rect.bottom - layout.rec_row_rect.top - kh) / 2;
            let kr = RECT {
                left: rec_right_limit - kw,
                top: ky,
                right: rec_right_limit,
                bottom: ky + kh,
            };
            let (kb, kbd, kfg) = if snap.is_recording {
                ((76, 20, 30), CRIMSON_BORDER, CRIMSON)
            } else if rec_hov {
                ((36, 36, 52), BORDER_HOVER, TEXT_PRIMARY)
            } else {
                (BG_KEYCAP, BORDER_GRID, TEXT_LABEL)
            };
            draw_badge(dc, fonts.micro, kr, kb, kbd, kfg, &snap.record_hotkey);
            rec_right_limit = kr.left - sc(8.0);
        }
        let rec_title = if snap.is_recording {
            "Stop Recording"
        } else {
            "Start Recording"
        };
        let rec_text_l = layout.rec_row_rect.left + sc(36.0);
        if snap.is_recording {
            let title_w = measure_text_width(dc, fonts.row_bold, rec_title);
            draw_text_line(
                dc,
                fonts.row_bold,
                TEXT_WHITE,
                RECT {
                    left: rec_text_l,
                    top: layout.rec_row_rect.top,
                    right: (rec_text_l + title_w + sc(4.0)).min(rec_right_limit),
                    bottom: layout.rec_row_rect.bottom,
                },
                rec_title,
                DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
            );
            let dur_txt = if snap.recording_starting {
                "STARTING".to_string()
            } else {
                format_rec_duration(snap.recording_elapsed_secs)
            };
            let dw = measure_keycap_width(&dur_txt, scale);
            let dh = sc(17.0);
            let dy = layout.rec_row_rect.top
                + (layout.rec_row_rect.bottom - layout.rec_row_rect.top - dh) / 2;
            let dx = rec_text_l + title_w + sc(8.0);
            if dx + dw <= rec_right_limit {
                draw_badge(
                    dc,
                    fonts.micro_bold,
                    RECT {
                        left: dx,
                        top: dy,
                        right: dx + dw,
                        bottom: dy + dh,
                    },
                    (153, 27, 27),
                    RED,
                    TEXT_WHITE,
                    &dur_txt,
                );
            }
        } else {
            draw_text_line(
                dc,
                fonts.row_bold,
                if rec_hov { TEXT_WHITE } else { TEXT_PRIMARY },
                RECT {
                    left: rec_text_l,
                    top: layout.rec_row_rect.top,
                    right: rec_right_limit,
                    bottom: layout.rec_row_rect.bottom,
                },
                rec_title,
                DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
            );
        }
        draw_hline(
            dc,
            layout.rec_row_rect.left,
            layout.rec_row_rect.right,
            layout.rec_row_rect.bottom - 1,
            if snap.is_recording {
                CRIMSON_BORDER
            } else {
                BORDER_GRID
            },
        );

        // 5b. 2x2 Quick Capture Tile Grid
        let short_tag = format!("{}s", snap.short_clip_secs);
        let long_tag = snap.long_duration_label();
        let bookmark_tag = (snap.active_bookmarks > 0).then(|| snap.active_bookmarks.to_string());

        paint_capture_tile(
            dc,
            fonts,
            layout.tile_short_rect,
            "Short Clip",
            Some(TileTag {
                text: &short_tag,
                bg: INDIGO_TINT,
                border: INDIGO_SOLID,
                fg: INDIGO_SOFT,
            }),
            &snap.short_clip_hotkey,
            focused == Some(TrayMenuAction::ShortClip),
            true,
            scale,
        );
        paint_capture_tile(
            dc,
            fonts,
            layout.tile_long_rect,
            "Long Clip",
            Some(TileTag {
                text: &long_tag,
                bg: BG_KEYCAP,
                border: BORDER_GRID,
                fg: TEXT_SECONDARY,
            }),
            &snap.save_hotkey,
            focused == Some(TrayMenuAction::LongClip),
            false,
            scale,
        );
        paint_capture_tile(
            dc,
            fonts,
            layout.tile_shot_rect,
            "Screenshot",
            None,
            &snap.screenshot_hotkey,
            focused == Some(TrayMenuAction::Screenshot),
            false,
            scale,
        );
        paint_capture_tile(
            dc,
            fonts,
            layout.tile_mark_rect,
            "Bookmark",
            bookmark_tag.as_deref().map(|t| TileTag {
                text: t,
                bg: AMBER_BG,
                border: AMBER_BORDER,
                fg: AMBER,
            }),
            &snap.bookmark_hotkey,
            focused == Some(TrayMenuAction::Bookmark),
            false,
            scale,
        );

        // Internal hairline grid seams across the 2x2 tile grid
        draw_vline(
            dc,
            layout.tile_short_rect.right,
            layout.tile_short_rect.top,
            layout.tile_shot_rect.bottom,
            BORDER_GRID,
        );
        draw_hline(
            dc,
            layout.tile_short_rect.left,
            layout.tile_long_rect.right,
            layout.tile_short_rect.bottom - 1,
            BORDER_GRID,
        );
        draw_hline(
            dc,
            layout.tile_shot_rect.left,
            layout.tile_mark_rect.right,
            layout.tile_shot_rect.bottom - 1,
            BORDER_GRID,
        );

        // Re-stroke focused tile border cleanly on top of seams
        for (action, rect, primary) in [
            (TrayMenuAction::ShortClip, layout.tile_short_rect, true),
            (TrayMenuAction::LongClip, layout.tile_long_rect, false),
            (TrayMenuAction::Screenshot, layout.tile_shot_rect, false),
            (TrayMenuAction::Bookmark, layout.tile_mark_rect, false),
        ] {
            if focused == Some(action) {
                stroke_rect(dc, rect, if primary { INDIGO_BORDER } else { BORDER_HOVER });
            }
        }

        // ── Band 6: WORKSPACE Rows ───────────────────────────────────────────────────
        paint_section_header(
            dc,
            fonts.section,
            layout.workspace_hdr_rect,
            "WORKSPACE",
            None,
            scale,
        );

        for &(action, rect) in &layout.workspace_rows {
            let hov = focused == Some(action);
            let (label, keycap): (&str, Option<&str>) = match action {
                TrayMenuAction::ToggleOverlay => (
                    "Toggle Wisp HUD",
                    (!snap.overlay_hotkey.is_empty()).then_some(snap.overlay_hotkey.as_str()),
                ),
                TrayMenuAction::OpenClips => ("Clips & Screenshots", None),
                TrayMenuAction::OpenSettings => ("Settings", None),
                _ => ("", None),
            };
            paint_menu_list_row(dc, fonts, rect, label, keycap, hov, scale);
        }
        if let Some(&(_, last_r)) = layout.workspace_rows.last() {
            draw_hline(
                dc,
                last_r.left,
                last_r.right,
                last_r.bottom - 1,
                BORDER_GRID,
            );
        }

        // ── Band 6b: EXTENSIONS Section ──────────────────────────────────────────────
        let ext_header_right = snap.extensions.header_status().map(|name| {
            (
                name,
                if snap.extensions.any_connected {
                    EMERALD
                } else {
                    TEXT_LABEL
                },
            )
        });
        paint_section_header(
            dc,
            fonts.section,
            layout.extensions_hdr_rect,
            "EXTENSIONS",
            ext_header_right,
            scale,
        );

        let review_row_label = snap
            .extensions
            .review_extension
            .as_ref()
            .map(|(_, name)| format!("Open {name}"))
            .unwrap_or_else(|| "Open Extension".to_string());
        for &(action, rect) in &layout.extension_rows {
            let hov = focused == Some(action);
            let (label, keycap): (&str, Option<&str>) = match action {
                TrayMenuAction::OpenExtensionReview => (review_row_label.as_str(), None),
                TrayMenuAction::ToggleExtensionOverlay => (
                    "Extension Overlay",
                    (!snap.cope_overlay_hotkey.is_empty())
                        .then_some(snap.cope_overlay_hotkey.as_str()),
                ),
                TrayMenuAction::ToggleExtensionOverlayLock => (
                    "Lock Overlay Click-Through",
                    (!snap.cope_overlay_hotkey.is_empty()).then_some("Alt+Shift+C"),
                ),
                TrayMenuAction::OpenExtensions => ("Manage Extensions", None),
                _ => ("", None),
            };
            paint_menu_list_row(dc, fonts, rect, label, keycap, hov, scale);
        }
        if let Some(&(_, last_r)) = layout.extension_rows.last() {
            draw_hline(
                dc,
                last_r.left,
                last_r.right,
                last_r.bottom - 1,
                BORDER_GRID,
            );
        }

        // ── Band 7: FILES & DIAGNOSTICS 4-Column Utility Grid ────────────────────────
        paint_section_header(
            dc,
            fonts.section,
            layout.tools_hdr_rect,
            "FILES & DIAGNOSTICS",
            None,
            scale,
        );
        for (idx, &(action, rect)) in layout.tool_cells.iter().enumerate() {
            let hov = focused == Some(action);
            fill_solid(dc, rect, if hov { BG_CELL_HOVER } else { BG_SURFACE });
            let label = match action {
                TrayMenuAction::OpenClipsFolder => "Clips",
                TrayMenuAction::OpenLogsFolder => "Logs",
                TrayMenuAction::ExportDiagnostics => "Export .zip",
                TrayMenuAction::ReportBug => "Report Bug",
                _ => "",
            };
            draw_text_line(
                dc,
                fonts.small,
                if hov { TEXT_WHITE } else { TEXT_SECONDARY },
                RECT {
                    left: rect.left + sc(4.0),
                    top: rect.top + sc(26.0),
                    right: rect.right - sc(4.0),
                    bottom: rect.bottom - sc(4.0),
                },
                label,
                DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
            );
            if idx > 0 {
                draw_vline(dc, rect.left, rect.top, rect.bottom, BORDER_GRID);
            }
            if hov {
                stroke_rect(dc, rect, BORDER_HOVER);
            }
        }
        let util_bot = layout.tool_cells[0].1.bottom;
        draw_hline(
            dc,
            layout.tool_cells[0].1.left,
            layout.tool_cells[3].1.right,
            util_bot - 1,
            BORDER_GRID,
        );

        // ── Band 8: Footer Quit Bar ──────────────────────────────────────────────────
        let quit_hov = focused == Some(TrayMenuAction::Quit);
        if quit_hov {
            fill_solid(dc, layout.footer_rect, CRIMSON_BG);
            stroke_rect(dc, layout.footer_rect, CRIMSON_BORDER);
        }
        let ver_str = format!("v{}", snap.app_version);
        draw_text_line(
            dc,
            fonts.micro,
            if quit_hov { CRIMSON } else { TEXT_MUTED },
            RECT {
                left: layout.footer_rect.right - sc(86.0),
                top: layout.footer_rect.top,
                right: layout.footer_rect.right - sc(12.0),
                bottom: layout.footer_rect.bottom,
            },
            &ver_str,
            DT_RIGHT.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
        );
        draw_text_line(
            dc,
            fonts.row_bold,
            if quit_hov { TEXT_WHITE } else { CRIMSON },
            RECT {
                left: layout.footer_rect.left + sc(36.0),
                top: layout.footer_rect.top,
                right: layout.footer_rect.right - sc(90.0),
                bottom: layout.footer_rect.bottom,
            },
            "Quit Wisp",
            DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
        );

        // ── Crisp 1px Outer Architectural Frame ──────────────────────────────────────
        let outer_border = if snap.is_recording || (snap.replay_buffering && snap.is_error) {
            CRIMSON_BORDER
        } else if snap.replay_buffering && snap.is_waiting_target {
            AMBER_BORDER
        } else {
            BORDER_OUTER
        };
        stroke_rect(
            dc,
            RECT {
                left: 0,
                top: 0,
                right: layout.width,
                bottom: layout.height,
            },
            outer_border,
        );
    }
}

unsafe fn paint_section_header(
    dc: HDC,
    font: HFONT,
    rect: RECT,
    title: &str,
    right_tag: Option<(&str, (u8, u8, u8))>,
    scale: f32,
) {
    let sc = |v: f32| -> i32 { (v * scale).round() as i32 };
    unsafe {
        let mut left_right_limit = rect.right - sc(12.0);
        if let Some((tag, col)) = right_tag {
            let tag_w = measure_text_width(dc, font, tag).min(sc(160.0));
            draw_text_line(
                dc,
                font,
                col,
                RECT {
                    left: rect.right - sc(12.0) - tag_w - sc(4.0),
                    top: rect.top + sc(2.0),
                    right: rect.right - sc(12.0),
                    bottom: rect.bottom - 1,
                },
                tag,
                DT_RIGHT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
            );
            left_right_limit = rect.right - sc(12.0) - tag_w - sc(16.0);
        }
        draw_text_line(
            dc,
            font,
            TEXT_LABEL,
            RECT {
                left: rect.left + sc(12.0),
                top: rect.top + sc(2.0),
                right: left_right_limit,
                bottom: rect.bottom - 1,
            },
            title,
            DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0,
        );
        draw_hline(dc, rect.left, rect.right, rect.bottom - 1, BORDER_GRID);
    }
}

unsafe fn paint_menu_list_row(
    dc: HDC,
    fonts: &MenuFonts,
    rect: RECT,
    label: &str,
    keycap: Option<&str>,
    hov: bool,
    scale: f32,
) {
    let sc = |v: f32| -> i32 { (v * scale).round() as i32 };
    unsafe {
        fill_solid(dc, rect, if hov { BG_CELL_HOVER } else { BG_SURFACE });
        if hov {
            stroke_rect(dc, rect, BORDER_HOVER);
        }
        let mut right_limit = rect.right - sc(12.0);
        if let Some(hk) = keycap {
            let kw = measure_keycap_width(hk, scale);
            let kh = sc(17.0);
            let ky = rect.top + (rect.bottom - rect.top - kh) / 2;
            let kr = RECT {
                left: right_limit - kw,
                top: ky,
                right: right_limit,
                bottom: ky + kh,
            };
            draw_badge(
                dc,
                fonts.micro,
                kr,
                if hov { (36, 36, 52) } else { BG_KEYCAP },
                if hov { BORDER_HOVER } else { BORDER_GRID },
                if hov { TEXT_PRIMARY } else { TEXT_LABEL },
                hk,
            );
            right_limit = kr.left - sc(8.0);
        } else {
            right_limit -= sc(18.0);
        }
        draw_text_line(
            dc,
            fonts.row,
            if hov { TEXT_WHITE } else { TEXT_PRIMARY },
            RECT {
                left: rect.left + sc(36.0),
                top: rect.top,
                right: right_limit,
                bottom: rect.bottom,
            },
            label,
            DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
        );
    }
}

struct TileTag<'a> {
    text: &'a str,
    bg: (u8, u8, u8),
    border: (u8, u8, u8),
    fg: (u8, u8, u8),
}

#[allow(clippy::too_many_arguments)]
unsafe fn paint_capture_tile(
    dc: HDC,
    fonts: &MenuFonts,
    rect: RECT,
    title: &str,
    tag: Option<TileTag<'_>>,
    hotkey: &str,
    hovered: bool,
    primary_tint: bool,
    scale: f32,
) {
    let sc = |v: f32| -> i32 { (v * scale).round() as i32 };
    let bg = if hovered {
        if primary_tint {
            INDIGO_TINT_HOVER
        } else {
            BG_CELL_HOVER
        }
    } else if primary_tint {
        (17, 17, 32)
    } else {
        BG_SURFACE
    };
    unsafe {
        fill_solid(dc, rect, bg);

        let pad_x = sc(11.0);
        let top_row_top = rect.top + sc(6.0);
        let top_row_bot = rect.top + sc(24.0);
        let mut title_right = rect.right - pad_x;

        if let Some(t) = tag {
            let tw = ((t.text.chars().count() as f32 * 5.8 + 10.0) * scale)
                .round()
                .max(22.0 * scale) as i32;
            let th = sc(15.0);
            let tr = RECT {
                left: rect.right - pad_x - tw,
                top: top_row_top + (top_row_bot - top_row_top - th) / 2,
                right: rect.right - pad_x,
                bottom: top_row_top + (top_row_bot - top_row_top + th) / 2,
            };
            draw_badge(dc, fonts.micro_bold, tr, t.bg, t.border, t.fg, t.text);
            title_right = tr.left - sc(5.0);
        }

        let text_l = rect.left + sc(32.0);
        draw_text_line(
            dc,
            fonts.row_bold,
            if hovered { TEXT_WHITE } else { TEXT_PRIMARY },
            RECT {
                left: text_l,
                top: top_row_top,
                right: title_right,
                bottom: top_row_bot,
            },
            title,
            DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
        );

        let sub_txt = if hotkey.is_empty() { "Unbound" } else { hotkey };
        draw_text_line(
            dc,
            fonts.micro,
            if hotkey.is_empty() {
                TEXT_MUTED
            } else if hovered {
                TEXT_SECONDARY
            } else {
                TEXT_LABEL
            },
            RECT {
                left: text_l,
                top: rect.top + sc(24.0),
                right: rect.right - pad_x,
                bottom: rect.bottom - sc(5.0),
            },
            sub_txt,
            DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0,
        );
    }
}

// ── Pass 3: Official Wisp Logo, Crisp Rune Icons & Anti-Aliased Dots ──────────────────────────

fn paint_sprites_and_dots(
    bgra: &mut [u8],
    w: usize,
    h: usize,
    snap: &TrayMenuSnapshot,
    layout: &TrayMenuLayout,
    focused: Option<TrayMenuAction>,
    scale: f32,
) {
    let sc = |v: f32| -> i32 { (v * scale).round() as i32 };
    let icon_sm = sc(12.0).max(10);
    let icon_md = sc(15.0).max(12);
    let icon_lg = sc(16.0).max(13);

    // 1. Official Wisp brand logo in header
    let logo_sz = sc(20.0).max(16);
    let logo_x = layout.header_rect.left + sc(12.0);
    let logo_y =
        layout.header_rect.top + (layout.header_rect.bottom - layout.header_rect.top - logo_sz) / 2;
    blit_wisp_logo_bgra(bgra, w, h, logo_x, logo_y, logo_sz);

    // 2. Smooth AA live status dot inside the `[ LIVE | OFF ]` header toggle
    let dot_col = if snap.is_replay_live() {
        EMERALD
    } else if snap.replay_buffering && snap.is_waiting_target {
        AMBER
    } else if snap.replay_buffering && snap.is_error {
        RED
    } else {
        TEXT_MUTED
    };
    let dot_cx = (layout.live_btn_rect.left + sc(11.0)) as f32;
    let dot_cy = ((layout.live_btn_rect.top + layout.live_btn_rect.bottom) as f32) * 0.5;
    blend_aa_circle(bgra, w, h, dot_cx, dot_cy, (3.2 * scale).max(2.2), dot_col);

    // 3. History Rune Icon in live buffer readout (centered vertically with timer row)
    let buf_ic_sz = sc(14.0).max(12);
    let buf_row_top = layout.buffer_rect.top + sc(6.0);
    let buf_row_h = sc(20.0);
    let buf_ic_col = if snap.is_replay_live() {
        EMERALD
    } else if snap.replay_buffering && snap.is_waiting_target {
        AMBER
    } else if snap.replay_buffering && snap.is_error {
        RED
    } else {
        TEXT_LABEL
    };
    blit_icon_bgra(
        bgra,
        w,
        h,
        layout.buffer_rect.left + sc(12.0),
        buf_row_top + (buf_row_h - buf_ic_sz) / 2,
        buf_ic_sz,
        WispIcon::History,
        buf_ic_col,
        255,
    );

    // 4. Optional Switch to Main Monitor Rune Icon + chevron
    if let Some(r) = layout.switch_monitor_rect {
        let hov = focused == Some(TrayMenuAction::SwitchMainMonitor);
        let col = if hov { TEXT_WHITE } else { AMBER };
        blit_icon_bgra(
            bgra,
            w,
            h,
            r.left + sc(12.0),
            r.top + (r.bottom - r.top - icon_md) / 2,
            icon_md,
            WispIcon::Monitor,
            col,
            255,
        );
        blit_icon_bgra(
            bgra,
            w,
            h,
            r.right - sc(12.0) - icon_sm,
            r.top + (r.bottom - r.top - icon_sm) / 2,
            icon_sm,
            WispIcon::ChevronRight,
            col,
            220,
        );
    }

    // 5. Optional Update Available Banner Rune Icon
    if let (Some(r), Some(upd)) = (layout.update_banner_rect, snap.update_banner.as_ref()) {
        let (icon, col) = if upd.ready_to_restart {
            (WispIcon::Refresh, EMERALD)
        } else {
            (WispIcon::Download, INDIGO_SOFT)
        };
        blit_icon_bgra(
            bgra,
            w,
            h,
            r.left + sc(12.0),
            r.top + (r.bottom - r.top - icon_lg) / 2,
            icon_lg,
            icon,
            col,
            255,
        );
    }

    // 6. Recording Bar Rune Icon (`CircleDot` idle / `CircleStop` active)
    let rec_hov = focused == Some(TrayMenuAction::ToggleRecording);
    let (rec_icon, rec_col) = if snap.is_recording {
        (
            WispIcon::CircleStop,
            if rec_hov { TEXT_WHITE } else { CRIMSON },
        )
    } else {
        (WispIcon::CircleDot, if rec_hov { CRIMSON } else { RED })
    };
    blit_icon_bgra(
        bgra,
        w,
        h,
        layout.rec_row_rect.left + sc(12.0),
        layout.rec_row_rect.top
            + (layout.rec_row_rect.bottom - layout.rec_row_rect.top - icon_md) / 2,
        icon_md,
        rec_icon,
        rec_col,
        255,
    );

    // 7. 2x2 Quick Capture Grid Rune Icons
    let tile_icons = [
        (
            TrayMenuAction::ShortClip,
            layout.tile_short_rect,
            WispIcon::Zap,
            if focused == Some(TrayMenuAction::ShortClip) {
                TEXT_WHITE
            } else {
                INDIGO_SOFT
            },
        ),
        (
            TrayMenuAction::LongClip,
            layout.tile_long_rect,
            WispIcon::Clapperboard,
            if focused == Some(TrayMenuAction::LongClip) {
                INDIGO_SOFT
            } else {
                TEXT_SECONDARY
            },
        ),
        (
            TrayMenuAction::Screenshot,
            layout.tile_shot_rect,
            WispIcon::Camera,
            if focused == Some(TrayMenuAction::Screenshot) {
                CYAN
            } else {
                TEXT_SECONDARY
            },
        ),
        (
            TrayMenuAction::Bookmark,
            layout.tile_mark_rect,
            if snap.active_bookmarks > 0 {
                WispIcon::BookmarkFilled
            } else {
                WispIcon::Bookmark
            },
            if snap.active_bookmarks > 0 || focused == Some(TrayMenuAction::Bookmark) {
                AMBER
            } else {
                TEXT_SECONDARY
            },
        ),
    ];
    for (_, rect, icon, col) in tile_icons {
        let top_row_top = rect.top + sc(6.0);
        let top_row_h = sc(18.0);
        blit_icon_bgra(
            bgra,
            w,
            h,
            rect.left + sc(11.0),
            top_row_top + (top_row_h - icon_md) / 2,
            icon_md,
            icon,
            col,
            255,
        );
    }

    // 8. WORKSPACE & EXTENSIONS Row Rune Icons + trailing ChevronRight (and update dot on Settings)
    for &(action, rect) in layout
        .workspace_rows
        .iter()
        .chain(layout.extension_rows.iter())
    {
        let hov = focused == Some(action);
        let (icon, col, has_chevron) = match action {
            TrayMenuAction::ToggleOverlay => (
                WispIcon::PanelTop,
                if hov { INDIGO_SOFT } else { TEXT_SECONDARY },
                false,
            ),
            TrayMenuAction::OpenClips => (
                WispIcon::Film,
                if hov { INDIGO_SOFT } else { TEXT_SECONDARY },
                true,
            ),
            TrayMenuAction::OpenSettings => (
                WispIcon::Settings,
                if hov { INDIGO_SOFT } else { TEXT_SECONDARY },
                true,
            ),
            TrayMenuAction::OpenExtensionReview => (
                WispIcon::ChartLine,
                if hov { INDIGO_SOFT } else { TEXT_SECONDARY },
                true,
            ),
            TrayMenuAction::ToggleExtensionOverlay => (
                WispIcon::Layers,
                if hov { INDIGO_SOFT } else { TEXT_SECONDARY },
                false,
            ),
            TrayMenuAction::ToggleExtensionOverlayLock => (
                WispIcon::Lock,
                if hov { TEXT_WHITE } else { TEXT_SECONDARY },
                false,
            ),
            TrayMenuAction::OpenExtensions => (
                WispIcon::Sliders,
                if hov { INDIGO_SOFT } else { TEXT_SECONDARY },
                true,
            ),
            _ => continue,
        };
        blit_icon_bgra(
            bgra,
            w,
            h,
            rect.left + sc(12.0),
            rect.top + (rect.bottom - rect.top - icon_md) / 2,
            icon_md,
            icon,
            col,
            255,
        );
        if has_chevron {
            blit_icon_bgra(
                bgra,
                w,
                h,
                rect.right - sc(12.0) - icon_sm,
                rect.top + (rect.bottom - rect.top - icon_sm) / 2,
                icon_sm,
                WispIcon::ChevronRight,
                if hov { TEXT_PRIMARY } else { TEXT_MUTED },
                255,
            );
            if action == TrayMenuAction::OpenSettings
                && let Some(ref upd) = snap.update_banner
            {
                let dc = if upd.ready_to_restart {
                    EMERALD
                } else {
                    INDIGO_BORDER
                };
                blend_aa_circle(
                    bgra,
                    w,
                    h,
                    (rect.right - sc(30.0)) as f32,
                    ((rect.top + rect.bottom) as f32) * 0.5,
                    (3.0 * scale).max(2.2),
                    dc,
                );
            }
        }
    }

    // 9. 4-Column Utility Grid Rune Icons
    for &(action, rect) in &layout.tool_cells {
        let hov = focused == Some(action);
        let (icon, col) = match action {
            TrayMenuAction::OpenClipsFolder => (
                WispIcon::FolderOpen,
                if hov { INDIGO_SOFT } else { TEXT_SECONDARY },
            ),
            TrayMenuAction::OpenLogsFolder => (
                WispIcon::FileText,
                if hov { INDIGO_SOFT } else { TEXT_SECONDARY },
            ),
            TrayMenuAction::ExportDiagnostics => (
                WispIcon::Package,
                if hov { EMERALD } else { TEXT_SECONDARY },
            ),
            TrayMenuAction::ReportBug => (
                WispIcon::Flag,
                if hov { INDIGO_SOFT } else { TEXT_SECONDARY },
            ),
            _ => continue,
        };
        blit_icon_bgra(
            bgra,
            w,
            h,
            rect.left + (rect.right - rect.left - icon_lg) / 2,
            rect.top + sc(8.0),
            icon_lg,
            icon,
            col,
            255,
        );
    }

    // 10. Footer Quit Rune Icon (`LogOut`)
    let quit_hov = focused == Some(TrayMenuAction::Quit);
    blit_icon_bgra(
        bgra,
        w,
        h,
        layout.footer_rect.left + sc(12.0),
        layout.footer_rect.top + (layout.footer_rect.bottom - layout.footer_rect.top - icon_md) / 2,
        icon_md,
        WispIcon::LogOut,
        if quit_hov { TEXT_WHITE } else { RED },
        255,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> TrayMenuSnapshot {
        TrayMenuSnapshot {
            replay_buffering: true,
            is_running: true,
            is_starting: false,
            is_waiting_target: false,
            is_error: false,
            is_recording: false,
            recording_starting: false,
            recording_elapsed_secs: 0.0,
            buffered_secs: 48.0,
            target_lookback_secs: 60,
            active_codec_label: "H.264".to_string(),
            target_fps: 60,
            active_bookmarks: 0,
            show_switch_main_monitor: false,
            update_banner: None,
            short_clip_secs: 20,
            long_clip_secs: 120,
            overlay_hotkey: "Alt+X".to_string(),
            cope_overlay_hotkey: "Alt+C".to_string(),
            record_hotkey: "Ctrl+Shift+F8".to_string(),
            short_clip_hotkey: "Ctrl+Shift+F9".to_string(),
            save_hotkey: "Ctrl+Shift+F10".to_string(),
            screenshot_hotkey: "Ctrl+Shift+F11".to_string(),
            bookmark_hotkey: "Ctrl+Shift+B".to_string(),
            app_version: "0.1.0".to_string(),
            extensions: TrayExtensionInfo {
                review_extension: Some((
                    "wisp-analytics".to_string(),
                    "Wisp Analytics".to_string(),
                )),
                overlay_extension_name: Some("Wisp Analytics".to_string()),
                any_connected: true,
            },
        }
    }

    #[test]
    fn menu_rect_clamps_cleanly_on_bottom_right_and_top_left_taskbars() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let work_bottom = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        // Bottom-right tray icon click
        let r = compute_menu_rect(POINT { x: 1860, y: 1056 }, 348, 560, work_bottom, mon, 1.0);
        assert!(r.left >= work_bottom.left);
        assert!(r.right <= work_bottom.right - 8);
        assert!(r.top >= work_bottom.top + 8);
        assert!(r.bottom <= work_bottom.bottom - 8);
        assert_eq!(r.right - r.left, 348);
        assert_eq!(r.bottom - r.top, 560);

        // Top taskbar tray icon click
        let work_top = RECT {
            left: 0,
            top: 48,
            right: 1920,
            bottom: 1080,
        };
        let r2 = compute_menu_rect(POINT { x: 1860, y: 24 }, 348, 560, work_top, mon, 1.0);
        assert!(r2.top >= work_top.top + 8);
        assert!(r2.bottom <= work_top.bottom - 8);
        assert!(r2.right <= work_top.right - 8);
    }

    #[test]
    fn layout_hit_tests_every_action_and_wraps_keyboard_navigation() {
        let mut snap = sample_snapshot();
        snap.show_switch_main_monitor = true;
        snap.update_banner = Some(UpdateBannerInfo {
            ready_to_restart: false,
            version: "0.1.0-nightly.20261229.14".to_string(),
        });

        let layout = TrayMenuLayout::compute(&snap, 1.0);
        assert_eq!(layout.hits.len(), 21);
        assert!(
            layout
                .hits
                .iter()
                .any(|item| item.action == TrayMenuAction::ReportBug)
        );

        // Without extensions installed, extension overlay & review rows collapse cleanly.
        let mut no_ext = snap.clone();
        no_ext.extensions = TrayExtensionInfo::default();
        let compact_layout = TrayMenuLayout::compute(&no_ext, 1.0);
        assert_eq!(compact_layout.hits.len(), 18);

        for item in &layout.hits {
            let cx = (item.rect.left + item.rect.right) / 2;
            let cy = (item.rect.top + item.rect.bottom) / 2;
            assert_eq!(layout.hit_test(cx, cy), Some(item.action));
        }

        // Wrapping navigation forward & backward
        assert_eq!(
            layout.step_selection(None, 1),
            Some(TrayMenuAction::StartReplay)
        );
        assert_eq!(layout.step_selection(None, -1), Some(TrayMenuAction::Quit));
        assert_eq!(
            layout.step_selection(Some(TrayMenuAction::Quit), 1),
            Some(TrayMenuAction::StartReplay)
        );
        assert_eq!(
            layout.step_selection(Some(TrayMenuAction::StartReplay), -1),
            Some(TrayMenuAction::Quit)
        );
    }

    #[test]
    fn offscreen_renderer_produces_non_empty_pixels_for_all_states() {
        let mut snap = sample_snapshot();
        let (w, h, buf) = render_menu_preview_bgra(&snap, Some(TrayMenuAction::ShortClip), 1.0)
            .expect("render normal menu");
        assert_eq!(w, 348);
        assert!(h > 500 && h < 660, "unexpected menu height: {h}");
        assert_eq!(buf.len(), (w * h * 4) as usize);

        // Verify non-uniform pixel content (logo, Rune Icons, text, segmented ticks, borders)
        let bright = buf
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[0] > 120 || p[1] > 120 || p[2] > 120)
            .count();
        assert!(
            bright > 2000,
            "expected crisp rendered UI elements, got {bright}"
        );

        // Also render full recording + update + switch-monitor state at 150% DPI
        snap.is_recording = true;
        snap.recording_elapsed_secs = 84.0;
        snap.active_bookmarks = 3;
        snap.show_switch_main_monitor = true;
        snap.update_banner = Some(UpdateBannerInfo {
            ready_to_restart: false,
            version: "0.1.0-nightly.20261229.14".to_string(),
        });
        let (w2, h2, buf2) =
            render_menu_preview_bgra(&snap, Some(TrayMenuAction::UpdateAction), 1.5)
                .expect("render 150% DPI full menu");
        assert!(w2 > w && h2 > h);
        assert_eq!(buf2.len(), (w2 * h2 * 4) as usize);
    }

    #[test]
    fn tray_menu_render_key_skips_noop_subsecond_ticks_and_detects_visual_changes() {
        let mut snap = sample_snapshot();
        snap.buffered_secs = 60.0;
        let k0 = TrayMenuRenderKey::from_state(&snap, None, 96);

        // Initial paint always triggers when no prior render key exists.
        assert!(tray_timer_should_repaint(None, &k0, false));
        // Full replay buffer ticking at 250ms with identical visual state skips repaint.
        assert!(!tray_timer_should_repaint(Some(&k0), &k0, false));

        // Sub-second buffered progress that doesn't change MM:SS or 36-tick count skips repaint.
        snap.buffered_secs = 48.0;
        let k1 = TrayMenuRenderKey::from_state(&snap, None, 96);
        assert!(tray_timer_should_repaint(Some(&k0), &k1, false));
        snap.buffered_secs = 48.1;
        let k1_sub = TrayMenuRenderKey::from_state(&snap, None, 96);
        assert!(!tray_timer_should_repaint(Some(&k1), &k1_sub, false));

        // Whole-second change triggers repaint.
        snap.buffered_secs = 49.0;
        let k2 = TrayMenuRenderKey::from_state(&snap, None, 96);
        assert!(tray_timer_should_repaint(Some(&k1), &k2, false));

        // Resize always repaints even with identical key.
        assert!(tray_timer_should_repaint(Some(&k2), &k2, true));

        // Recording elapsed sub-second vs whole-second boundary.
        snap.is_recording = true;
        snap.recording_elapsed_secs = 12.1;
        let kr1 = TrayMenuRenderKey::from_state(&snap, None, 96);
        snap.recording_elapsed_secs = 12.8;
        let kr2 = TrayMenuRenderKey::from_state(&snap, None, 96);
        assert!(!tray_timer_should_repaint(Some(&kr1), &kr2, false));
        snap.recording_elapsed_secs = 13.0;
        let kr3 = TrayMenuRenderKey::from_state(&snap, None, 96);
        assert!(tray_timer_should_repaint(Some(&kr2), &kr3, false));
    }

    #[test]
    fn tray_menu_render_cache_reuses_invalidates_on_dpi_and_frees_on_release() {
        let mut st = TrayMenuState::default();
        let snap = sample_snapshot();
        st.last_render_key = Some(TrayMenuRenderKey::from_state(&snap, None, 96));

        let f1 = MenuFonts::ensure(&mut st.fonts, 1.0).brand;
        let f2 = MenuFonts::ensure(&mut st.fonts, 1.0).brand;
        assert_eq!(f1, f2, "identical DPI must reuse cached MenuFonts");
        assert!(st.dib.ensure(348, 560).is_some());

        // DPI change must recreate MenuFonts with updated DPI key.
        let f3 = MenuFonts::ensure(&mut st.fonts, 1.5).brand;
        assert_eq!(st.fonts.as_ref().map(|f| f.dpi), Some(144));
        assert_ne!(f1, f3, "DPI change must recreate MenuFonts");

        // Hide/release frees DIB, fonts, and render key back to 0 B idle RAM.
        st.release_render_cache();
        assert!(!st.dib.is_allocated());
        assert!(st.fonts.is_none());
        assert!(st.last_render_key.is_none());
    }
}
