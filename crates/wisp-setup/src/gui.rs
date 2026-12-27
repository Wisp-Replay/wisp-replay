//! Hardened, UB-free, accessible, PerMonitorV2 native Win32 installer window for Wisp.
//!
//! # Reentrancy, Reliability & Accessibility Guarantees (`R8`, `M12`–`M14`, `M23`, `L8`, `L10`)
//! - **Zero overlapping `&mut` references (`R8`)**: `GWLP_USERDATA` owns a `Box<RefCell<SetupWindowController>>`.
//!   Every borrow is strictly scoped to pure Rust state reads/writes and dropped BEFORE calling
//!   ANY Win32 API that can synchronously dispatch messages back into `wnd_proc` (`CreateWindowExW`,
//!   `MoveWindow`, `SetWindowPos`, `SetWindowTextW`, `ShowWindow`, `EnableWindow`, `SetFocus`,
//!   `SendMessageW`, `DestroyWindow`, `SetTimer`, `KillTimer`, `InvalidateRect`, `DwmSetWindowAttribute`).
//! - **Checked control creation (`L10`)**: Every child `CreateWindowExW` handle is checked; any
//!   failure aborts `WM_CREATE` cleanly with `LRESULT(-1)`.
//! - **Race-free worker completion (`M12`, `M13`)**: Joins a finished worker BEFORE declaring
//!   unexpected exit, re-checks `done`, validates `SetTimer`, tracks progress-stall watchdog, and
//!   never hangs `WM_DESTROY` with an unbounded join.
//! - **Accurate rollback messaging (`M14`)**: Surfaces exact `RollbackDisposition` (`NotMutated`,
//!   `RolledBack`, `IncompleteRollback`, `Committed`) in both the error banner and diagnostics.
//! - **Live High Contrast & Narrator/UIA (`M23`)**: Reacts to `WM_SETTINGCHANGE`/`WM_SYSCOLORCHANGE`,
//!   uses `GetSysColor` in High Contrast mode, and updates a native read-only `STATIC` status label
//!   (`IDC_STATUS_LABEL`) so screen readers announce progress and completion natively.
//! - **Zero clipboard leak (`L8`)**: Calls `GlobalFree` whenever `SetClipboardData` fails.

use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    COLORREF, GetLastError, HGLOBAL, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, COLOR_BTNFACE, COLOR_GRAYTEXT,
    COLOR_HIGHLIGHT, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
    DrawTextW, EndPaint, FillRect, GetStockObject, GetSysColor, GetTextExtentPoint32W, HBITMAP,
    HBRUSH, HDC, HFONT, HPEN, InvalidateRect, NULL_BRUSH, OUT_DEFAULT_PRECIS, PAINTSTRUCT,
    PS_SOLID, Rectangle, RoundRect, SRCCOPY, SelectObject, SetBkColor, SetBkMode, SetTextColor,
    TRANSPARENT,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CREATESTRUCTW,
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    ES_AUTOHSCROLL, ES_MULTILINE, ES_READONLY, GWLP_USERDATA, GetClientRect, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, HMENU, HTCLIENT, IDC_ARROW, IsDialogMessageW, KillTimer,
    LoadCursorW, LoadIconW, MSG, MoveWindow, PostMessageW, PostQuitMessage, RegisterClassW,
    SM_CXSCREEN, SM_CYSCREEN, SPI_GETHIGHCONTRAST, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOZORDER,
    SendMessageW, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow,
    SystemParametersInfoW, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLOSE,
    WM_COMMAND, WM_CREATE, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY,
    WM_DPICHANGED, WM_ERASEBKGND, WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WM_SETCURSOR, WM_SETFONT,
    WM_SETTINGCHANGE, WM_SYSCOLORCHANGE, WM_TIMER, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD,
    WS_EX_APPWINDOW, WS_MINIMIZEBOX, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows_core::PCWSTR;
use wisp_install_common::identity::{ExitReason, RollbackDisposition};
use wisp_install_common::logging::{
    MaintenanceLogKind, append_maintenance_log, maintenance_log_path,
};
use wisp_install_common::transaction::ProgressUpdate;

use crate::install::{InstallOptions, SETUP_VERSION, is_existing_install, run_install};

const WIN_W_DIP: i32 = 520;
const WIN_H_DIP: i32 = 408;

const WM_APP_WORKER_UPDATE: u32 = WM_APP + 20;
const TIMER_WATCHDOG: usize = 1;
const TIMER_AUTO_CLOSE: usize = 2;
const PROGRESS_STALL_NOTICE_SECS: u64 = 90;

const IDC_PATH_EDIT: isize = 101;
const IDC_CHK_AUTOSTART: isize = 102;
const IDC_CHK_DESKTOP: isize = 103;
const IDC_ERR_EDIT: isize = 104;
const IDC_BTN_COPY: isize = 105;
const IDC_BTN_CANCEL: isize = 106;
const IDC_BTN_PRIMARY: isize = 107;
const IDC_STATUS_LABEL: isize = 108;

const BST_CHECKED_VAL: usize = 1;
const CF_UNICODETEXT_VAL: u32 = 13;
const SS_LEFT_VAL: u32 = 0x0000_0000;
const SS_NOPREFIX_VAL: u32 = 0x0000_0080;
const SS_ENDELLIPSIS_VAL: u32 = 0x0000_4000;

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

const COL_BG: COLORREF = rgb(9, 9, 11);
const COL_SURFACE: COLORREF = rgb(14, 14, 19);
const COL_CELL: COLORREF = rgb(22, 22, 31);
const COL_BORDER: COLORREF = rgb(38, 38, 52);
const COL_TEXT_WHITE: COLORREF = rgb(248, 248, 250);
const COL_TEXT_SEC: COLORREF = rgb(186, 186, 202);
const COL_TEXT_MUTED: COLORREF = rgb(132, 132, 152);
const COL_INDIGO_HOVER: COLORREF = rgb(99, 102, 241);
const COL_INDIGO_BORDER: COLORREF = rgb(129, 140, 248);
const COL_EMERALD: COLORREF = rgb(52, 211, 153);
const COL_AMBER: COLORREF = rgb(251, 191, 36);
const COL_CRIMSON: COLORREF = rgb(248, 113, 113);

fn to_wide_z(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn scale(dip: i32, dpi: u32) -> i32 {
    (dip * dpi as i32 + 48) / 96
}

fn is_high_contrast_active() -> bool {
    #[repr(C)]
    struct HighContrastW {
        cb_size: u32,
        dw_flags: u32,
        lpsz_default_scheme: *mut u16,
    }
    const HCF_HIGHCONTRASTON: u32 = 0x0000_0001;
    let mut hc = HighContrastW {
        cb_size: std::mem::size_of::<HighContrastW>() as u32,
        dw_flags: 0,
        lpsz_default_scheme: std::ptr::null_mut(),
    };
    // SAFETY: Standard Win32 `SPI_GETHIGHCONTRAST` read-only accessibility query.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cb_size,
            Some((&raw mut hc).cast()),
            Default::default(),
        )
    };
    ok.is_ok() && (hc.dw_flags & HCF_HIGHCONTRASTON) != 0
}

fn copy_text_to_clipboard(hwnd: HWND, text: &str) {
    let wide = to_wide_z(text);
    let byte_len = wide.len() * 2;
    // SAFETY: Standard Win32 clipboard copy; frees HGLOBAL on ANY failure path (`L8`).
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) {
            let ptr = GlobalLock(hmem);
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(
                    wide.as_ptr().cast::<u8>(),
                    ptr.cast::<u8>(),
                    byte_len,
                );
                let _ = GlobalUnlock(hmem);
                let res = SetClipboardData(
                    CF_UNICODETEXT_VAL,
                    Some(windows::Win32::Foundation::HANDLE(hmem.0)),
                );
                if res.is_err() {
                    // Ownership did NOT transfer to clipboard -> free to prevent leak (`L8`).
                    let _ = windows::Win32::Foundation::GlobalFree(Some(HGLOBAL(hmem.0)));
                }
            } else {
                let _ = windows::Win32::Foundation::GlobalFree(Some(HGLOBAL(hmem.0)));
            }
        }
        let _ = CloseClipboard();
    }
}

fn rollback_status_banner(rollback: RollbackDisposition) -> &'static str {
    match rollback {
        RollbackDisposition::NotMutated => {
            "Installation did not start. Existing files were left untouched."
        }
        RollbackDisposition::RolledBack => {
            "Installation did not complete. Previous installation was restored cleanly."
        }
        RollbackDisposition::IncompleteRollback => {
            "Automatic rollback was incomplete. Re-run Wisp Setup with --repair."
        }
        RollbackDisposition::Committed => {
            "Installation committed with warnings (see details above)."
        }
    }
}

// ── RAII Cached GDI Resources ───────────────────────────────────────────────────────────────

struct GdiCache {
    dpi: u32,
    f_brand: HFONT,
    f_sub: HFONT,
    f_body: HFONT,
    f_mono: HFONT,
    f_small: HFONT,
    br_bg: HBRUSH,
    br_surface: HBRUSH,
    br_cell: HBRUSH,
    pen_border: HPEN,
    pen_frame: HPEN,
    back_w: i32,
    back_h: i32,
    back_dc: HDC,
    back_bmp: HBITMAP,
}

impl GdiCache {
    unsafe fn create(dpi: u32) -> Self {
        unsafe fn make_font(height: i32, weight: i32, face: &str) -> HFONT {
            let face_w = to_wide_z(face);
            unsafe {
                CreateFontW(
                    -height,
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    DEFAULT_PITCH.0 as u32,
                    PCWSTR(face_w.as_ptr()),
                )
            }
        }
        unsafe {
            Self {
                dpi,
                f_brand: make_font(scale(22, dpi), 700, "Segoe UI"),
                f_sub: make_font(scale(13, dpi), 400, "Segoe UI"),
                f_body: make_font(scale(13, dpi), 400, "Segoe UI"),
                f_mono: make_font(scale(12, dpi), 500, "Consolas"),
                f_small: make_font(scale(11, dpi), 400, "Segoe UI"),
                br_bg: CreateSolidBrush(COL_BG),
                br_surface: CreateSolidBrush(COL_SURFACE),
                br_cell: CreateSolidBrush(COL_CELL),
                pen_border: CreatePen(PS_SOLID, 1, COL_BORDER),
                pen_frame: CreatePen(PS_SOLID, 1, rgb(28, 28, 38)),
                back_w: 0,
                back_h: 0,
                back_dc: HDC::default(),
                back_bmp: HBITMAP::default(),
            }
        }
    }

    unsafe fn ensure_backbuffer(&mut self, hdc: HDC, w: i32, h: i32) -> bool {
        if self.back_w == w
            && self.back_h == h
            && !self.back_dc.0.is_null()
            && !self.back_bmp.0.is_null()
        {
            return true;
        }
        unsafe {
            self.release_backbuffer();
            let dc = CreateCompatibleDC(Some(hdc));
            if dc.0.is_null() {
                return false;
            }
            let bmp = CreateCompatibleBitmap(hdc, w, h);
            if bmp.0.is_null() {
                let _ = DeleteDC(dc);
                return false;
            }
            self.back_dc = dc;
            self.back_bmp = bmp;
            self.back_w = w;
            self.back_h = h;
            true
        }
    }

    unsafe fn release_backbuffer(&mut self) {
        unsafe {
            if !self.back_bmp.0.is_null() {
                let _ = DeleteObject(self.back_bmp.into());
                self.back_bmp = HBITMAP::default();
            }
            if !self.back_dc.0.is_null() {
                let _ = DeleteDC(self.back_dc);
                self.back_dc = HDC::default();
            }
            self.back_w = 0;
            self.back_h = 0;
        }
    }
}

impl Drop for GdiCache {
    fn drop(&mut self) {
        unsafe {
            self.release_backbuffer();
            for f in [
                self.f_brand,
                self.f_sub,
                self.f_body,
                self.f_mono,
                self.f_small,
            ] {
                if !f.0.is_null() {
                    let _ = DeleteObject(f.into());
                }
            }
            for b in [self.br_bg, self.br_surface, self.br_cell] {
                if !b.0.is_null() {
                    let _ = DeleteObject(b.into());
                }
            }
            for p in [self.pen_border, self.pen_frame] {
                if !p.0.is_null() {
                    let _ = DeleteObject(p.into());
                }
            }
        }
    }
}

// ── Window-Owned Controller State (Strictly Scoped RefCell — Zero Aliasing UB) ──────────────

#[derive(Clone, Copy, Default)]
struct ChildHandles {
    path_edit: HWND,
    chk_autostart: HWND,
    chk_desktop: HWND,
    status_label: HWND,
    err_edit: HWND,
    btn_copy: HWND,
    btn_cancel: HWND,
    btn_primary: HWND,
}

#[derive(Clone, Eq, PartialEq)]
enum UiPhase {
    Ready,
    Installing {
        step: String,
        percent: u8,
        stalled: bool,
    },
    Succeeded {
        launched: bool,
    },
    CommittedLaunchFailed(String),
    Failed {
        detail: String,
        rollback: RollbackDisposition,
    },
}

struct WorkerStatus {
    step: String,
    percent: u8,
    done: Option<WorkerOutcome>,
}

enum WorkerOutcome {
    Succeeded {
        launched: bool,
    },
    CommittedLaunchFailed {
        detail: String,
        diagnostics: String,
    },
    Failed {
        exit_code: i32,
        rollback: RollbackDisposition,
        detail: String,
        diagnostics: String,
    },
}

struct SetupWindowController {
    opts: InstallOptions,
    is_upgrade: bool,
    high_contrast: bool,
    phase: UiPhase,
    exit_code: i32,
    exit_code_out: Arc<Mutex<i32>>,
    diagnostics_text: String,
    gdi: Option<GdiCache>,
    worker_slot: Option<Arc<Mutex<WorkerStatus>>>,
    worker_join: Option<JoinHandle<()>>,
    last_progress_at: Option<Instant>,
    children: ChildHandles,
}

impl SetupWindowController {
    fn new(opts: InstallOptions, exit_code_out: Arc<Mutex<i32>>) -> Self {
        let is_upgrade = is_existing_install(&opts.install_dir);
        let init_code = ExitReason::UserCancelled.code();
        *exit_code_out
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = init_code;
        Self {
            opts,
            is_upgrade,
            high_contrast: is_high_contrast_active(),
            phase: UiPhase::Ready,
            // Closing before install succeeds reports UserCancelled (12), NEVER 0.
            exit_code: init_code,
            exit_code_out,
            diagnostics_text: String::new(),
            gdi: None,
            worker_slot: None,
            worker_join: None,
            last_progress_at: None,
            children: ChildHandles::default(),
        }
    }

    fn set_exit_code(&mut self, code: i32) {
        self.exit_code = code;
        *self
            .exit_code_out
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = code;
    }

    fn ready_primary_label(&self) -> &'static str {
        if self.opts.repair {
            "Repair Wisp"
        } else if self.is_upgrade {
            "Update Wisp"
        } else {
            "Install Wisp"
        }
    }

    fn status_label_text(&self) -> String {
        match &self.phase {
            UiPhase::Ready => {
                "By installing Wisp you agree to the included proprietary license terms."
                    .to_string()
            }
            UiPhase::Installing {
                step,
                percent,
                stalled: false,
            } => format!("{step} ({percent}%)"),
            UiPhase::Installing {
                step,
                percent,
                stalled: true,
            } => format!("{step} ({percent}%) — waiting on Windows or antivirus scan…"),
            UiPhase::Succeeded { launched: true } => {
                "Wisp installed successfully! Launching…".to_string()
            }
            UiPhase::Succeeded { launched: false } => "Wisp installed successfully.".to_string(),
            UiPhase::CommittedLaunchFailed(_) => {
                "Installed cleanly, but auto-launch failed (see details above).".to_string()
            }
            UiPhase::Failed { rollback, .. } => rollback_status_banner(*rollback).to_string(),
        }
    }

    unsafe fn ensure_gdi(&mut self, dpi: u32) -> &mut GdiCache {
        let needs_rebuild = self.gdi.as_ref().is_none_or(|g| g.dpi != dpi);
        if needs_rebuild {
            self.gdi = Some(unsafe { GdiCache::create(dpi) });
        }
        self.gdi.as_mut().expect("GdiCache initialized")
    }
}

/// Pure-Rust helper that safely drains a completed worker outcome even if the thread finished
/// between polling `slot.done` and checking `join.is_finished()` (`M12`).
fn resolve_worker_after_finished_join(
    slot: &Arc<Mutex<WorkerStatus>>,
    join: JoinHandle<()>,
) -> Option<WorkerOutcome> {
    let _ = join.join();
    let mut st = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    st.done.take()
}

// ── Reentrancy-Safe Controller Access & Win32 Orchestration (`R8`) ──────────────────────────

unsafe fn with_controller<R>(
    hwnd: HWND,
    f: impl FnOnce(&RefCell<SetupWindowController>) -> R,
) -> Option<R> {
    let ptr =
        unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<SetupWindowController>;
    if ptr.is_null() {
        None
    } else {
        Some(f(unsafe { &*ptr }))
    }
}

fn create_checked_child(
    hwnd: HWND,
    hinst: windows::Win32::Foundation::HMODULE,
    class: &str,
    text: &str,
    style: WINDOW_STYLE,
    id: isize,
) -> Result<HWND, windows_core::Error> {
    let cls_w = to_wide_z(class);
    let txt_w = to_wide_z(text);
    // SAFETY: Standard Win32 child control creation; NO RefCell borrow is held here.
    let child = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(cls_w.as_ptr()),
            PCWSTR(txt_w.as_ptr()),
            style,
            0,
            0,
            100,
            24,
            Some(hwnd),
            Some(HMENU(id as *mut _)),
            Some(hinst.into()),
            None,
        )?
    };
    if child.0.is_null() {
        return Err(windows_core::Error::from_thread());
    }
    Ok(child)
}

unsafe fn handle_wm_create(hwnd: HWND) -> LRESULT {
    let init = unsafe {
        with_controller(hwnd, |cell| {
            let c = cell.borrow();
            (
                c.opts.install_dir.to_string_lossy().into_owned(),
                c.opts.autostart,
                c.opts.desktop_shortcut,
                c.ready_primary_label(),
                c.status_label_text(),
            )
        })
    };
    let Some((install_dir_str, autostart, desktop_shortcut, primary_label, status_text)) = init
    else {
        return LRESULT(-1);
    };

    let hinst = unsafe { GetModuleHandleW(None).unwrap_or_default() };
    let created: Result<ChildHandles, windows_core::Error> = (|| {
        let path_edit = create_checked_child(
            hwnd,
            hinst,
            "EDIT",
            &install_dir_str,
            WS_CHILD
                | WS_VISIBLE
                | WS_TABSTOP
                | WS_BORDER
                | WINDOW_STYLE(ES_READONLY as u32 | ES_AUTOHSCROLL as u32),
            IDC_PATH_EDIT,
        )?;
        let chk_autostart = create_checked_child(
            hwnd,
            hinst,
            "BUTTON",
            "Start Wisp minimized when Windows starts",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            IDC_CHK_AUTOSTART,
        )?;
        let chk_desktop = create_checked_child(
            hwnd,
            hinst,
            "BUTTON",
            "Create a Desktop shortcut",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            IDC_CHK_DESKTOP,
        )?;
        let status_label = create_checked_child(
            hwnd,
            hinst,
            "STATIC",
            &status_text,
            WS_CHILD
                | WS_VISIBLE
                | WINDOW_STYLE(SS_LEFT_VAL | SS_NOPREFIX_VAL | SS_ENDELLIPSIS_VAL),
            IDC_STATUS_LABEL,
        )?;
        let err_edit = create_checked_child(
            hwnd,
            hinst,
            "EDIT",
            "",
            WS_CHILD
                | WS_TABSTOP
                | WS_BORDER
                | WS_VSCROLL
                | WINDOW_STYLE(ES_MULTILINE as u32 | ES_READONLY as u32),
            IDC_ERR_EDIT,
        )?;
        let btn_copy = create_checked_child(
            hwnd,
            hinst,
            "BUTTON",
            "Copy Details",
            WS_CHILD | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            IDC_BTN_COPY,
        )?;
        let btn_cancel = create_checked_child(
            hwnd,
            hinst,
            "BUTTON",
            "Cancel",
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
            IDC_BTN_CANCEL,
        )?;
        let btn_primary = create_checked_child(
            hwnd,
            hinst,
            "BUTTON",
            primary_label,
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
            IDC_BTN_PRIMARY,
        )?;
        Ok(ChildHandles {
            path_edit,
            chk_autostart,
            chk_desktop,
            status_label,
            err_edit,
            btn_copy,
            btn_cancel,
            btn_primary,
        })
    })();

    let children = match created {
        Ok(c) => c,
        Err(err) => {
            append_maintenance_log(
                MaintenanceLogKind::Install,
                "gui-create",
                "child_control_create_failed",
                &format!("Failed creating Win32 setup child control: {err}"),
                Some(ExitReason::Unclassified),
                Some(err.code().0 as u32),
            );
            return LRESULT(-1);
        }
    };

    unsafe {
        with_controller(hwnd, |cell| {
            cell.borrow_mut().children = children;
        });

        let _ = SendMessageW(
            children.chk_autostart,
            BM_SETCHECK,
            Some(WPARAM(usize::from(autostart))),
            Some(LPARAM(0)),
        );
        let _ = SendMessageW(
            children.chk_desktop,
            BM_SETCHECK,
            Some(WPARAM(usize::from(desktop_shortcut))),
            Some(LPARAM(0)),
        );
        let dpi = GetDpiForWindow(hwnd).max(96);
        apply_fonts_and_layout(hwnd, dpi);
        let _ = SetFocus(Some(children.btn_primary));
    }
    LRESULT(0)
}

unsafe fn apply_fonts_and_layout(hwnd: HWND, dpi: u32) {
    let mut client = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut client);
    }
    // Borrow ONLY to update/read cached fonts and copy child HWNDs; drop BEFORE calling MoveWindow!
    let extracted = unsafe {
        with_controller(hwnd, |cell| {
            let mut c = cell.borrow_mut();
            let children = c.children;
            let gdi = c.ensure_gdi(dpi);
            (children, gdi.f_body, gdi.f_mono, gdi.f_small)
        })
    };
    let Some((children, f_body, f_mono, f_small)) = extracted else {
        return;
    };

    let w = client.right - client.left;
    let h = client.bottom - client.top;
    let pad = scale(22, dpi);
    let card_left = pad;
    let card_top = scale(74, dpi);
    let card_right = w - pad;
    let card_bottom = h - scale(72, dpi);
    let inner_x = card_left + scale(16, dpi);
    let inner_w = (card_right - card_left - scale(32, dpi)).max(80);

    let btn_h = scale(34, dpi);
    let btn_y = h - scale(52, dpi);
    let primary_w = scale(134, dpi);
    let cancel_w = scale(88, dpi);
    let copy_w = scale(104, dpi);
    let gap = scale(10, dpi);

    unsafe {
        for (ctrl, font) in [
            (children.path_edit, f_mono),
            (children.chk_autostart, f_body),
            (children.chk_desktop, f_body),
            (children.status_label, f_small),
            (children.err_edit, f_small),
            (children.btn_copy, f_body),
            (children.btn_cancel, f_body),
            (children.btn_primary, f_body),
        ] {
            if !ctrl.0.is_null() {
                let _ = SendMessageW(
                    ctrl,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        }

        let _ = MoveWindow(
            children.path_edit,
            inner_x,
            card_top + scale(34, dpi),
            inner_w,
            scale(26, dpi),
            true,
        );
        let _ = MoveWindow(
            children.chk_autostart,
            inner_x,
            card_top + scale(70, dpi),
            inner_w,
            scale(24, dpi),
            true,
        );
        let _ = MoveWindow(
            children.chk_desktop,
            inner_x,
            card_top + scale(100, dpi),
            inner_w,
            scale(24, dpi),
            true,
        );
        let err_top = card_top + scale(132, dpi);
        let status_h = scale(18, dpi);
        let status_y = card_bottom - scale(26, dpi);
        let err_h = (status_y - err_top - scale(14, dpi)).max(scale(48, dpi));
        let _ = MoveWindow(children.err_edit, inner_x, err_top, inner_w, err_h, true);
        let _ = MoveWindow(
            children.status_label,
            inner_x,
            status_y,
            inner_w,
            status_h,
            true,
        );

        let primary_x = w - pad - primary_w;
        let cancel_x = primary_x - gap - cancel_w;
        let copy_x = cancel_x - gap - copy_w;
        let _ = MoveWindow(
            children.btn_primary,
            primary_x,
            btn_y,
            primary_w,
            btn_h,
            true,
        );
        let _ = MoveWindow(children.btn_cancel, cancel_x, btn_y, cancel_w, btn_h, true);
        let _ = MoveWindow(children.btn_copy, copy_x, btn_y, copy_w, btn_h, true);
    }
}

struct SyncUiSnapshot {
    children: ChildHandles,
    ready: bool,
    busy: bool,
    show_err: bool,
    primary_label: &'static str,
    cancel_label: &'static str,
    status_text: String,
    err_text: String,
}

unsafe fn sync_controls_to_phase(hwnd: HWND) {
    let snap = unsafe {
        with_controller(hwnd, |cell| {
            let c = cell.borrow();
            let ready = matches!(c.phase, UiPhase::Ready);
            let busy = matches!(c.phase, UiPhase::Installing { .. });
            let show_err = matches!(
                c.phase,
                UiPhase::Failed { .. } | UiPhase::CommittedLaunchFailed(_)
            );
            let primary_label = match &c.phase {
                UiPhase::Ready => c.ready_primary_label(),
                UiPhase::Installing { .. } => "Installing…",
                UiPhase::Succeeded { .. } | UiPhase::CommittedLaunchFailed(_) => "Close",
                UiPhase::Failed { .. } => "Retry",
            };
            let cancel_label = match &c.phase {
                UiPhase::Ready | UiPhase::Installing { .. } => "Cancel",
                _ => "Close",
            };
            let err_text = match &c.phase {
                UiPhase::Failed { detail, .. } | UiPhase::CommittedLaunchFailed(detail) => {
                    detail.replace('\n', "\r\n")
                }
                _ => String::new(),
            };
            SyncUiSnapshot {
                children: c.children,
                ready,
                busy,
                show_err,
                primary_label,
                cancel_label,
                status_text: c.status_label_text(),
                err_text,
            }
        })
    };
    let Some(s) = snap else {
        return;
    };

    // All Win32 control updates happen with ZERO RefCell borrow held (`R8`)!
    unsafe {
        let _ = EnableWindow(s.children.chk_autostart, s.ready);
        let _ = EnableWindow(s.children.chk_desktop, s.ready);
        let _ = EnableWindow(s.children.btn_cancel, !s.busy);
        let _ = EnableWindow(s.children.btn_primary, !s.busy);

        let p_w = to_wide_z(s.primary_label);
        let c_w = to_wide_z(s.cancel_label);
        let st_w = to_wide_z(&s.status_text);
        let _ = SetWindowTextW(s.children.btn_primary, PCWSTR(p_w.as_ptr()));
        let _ = SetWindowTextW(s.children.btn_cancel, PCWSTR(c_w.as_ptr()));
        let _ = SetWindowTextW(s.children.status_label, PCWSTR(st_w.as_ptr()));

        if s.show_err {
            let t_w = to_wide_z(&s.err_text);
            let _ = SetWindowTextW(s.children.err_edit, PCWSTR(t_w.as_ptr()));
            let _ = ShowWindow(s.children.err_edit, SW_SHOW);
            let _ = ShowWindow(s.children.btn_copy, SW_SHOW);
        } else {
            let _ = ShowWindow(s.children.err_edit, SW_HIDE);
            let _ = ShowWindow(s.children.btn_copy, SW_HIDE);
        }
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

unsafe fn start_worker(hwnd: HWND) {
    let children_opt = unsafe {
        with_controller(hwnd, |cell| {
            let c = cell.borrow();
            if matches!(c.phase, UiPhase::Installing { .. }) {
                None
            } else {
                Some(c.children)
            }
        })
        .flatten()
    };
    let Some(children) = children_opt else {
        return;
    };

    // Read checkbox states with ZERO RefCell borrow held (`R8`).
    let autostart = unsafe {
        SendMessageW(
            children.chk_autostart,
            BM_GETCHECK,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        )
        .0 as usize
            == BST_CHECKED_VAL
    };
    let desktop_shortcut = unsafe {
        SendMessageW(
            children.chk_desktop,
            BM_GETCHECK,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        )
        .0 as usize
            == BST_CHECKED_VAL
    };

    let opts = unsafe {
        with_controller(hwnd, |cell| {
            let mut c = cell.borrow_mut();
            c.opts.autostart = autostart;
            c.opts.desktop_shortcut = desktop_shortcut;
            c.opts.clone()
        })
    };
    let Some(opts) = opts else {
        return;
    };

    let slot = Arc::new(Mutex::new(WorkerStatus {
        step: "Preparing installation…".to_string(),
        percent: 5,
        done: None,
    }));
    let slot_bg = Arc::clone(&slot);
    let hwnd_raw = hwnd.0 as usize;
    let log_path_display = maintenance_log_path(MaintenanceLogKind::Install)
        .display()
        .to_string();
    let log_path_bg = log_path_display.clone();

    match thread::Builder::new()
        .name("wisp-setup-worker".into())
        .spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                run_install(&opts, |p: ProgressUpdate| {
                    {
                        let mut st = slot_bg
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st.step = p.step.to_string();
                        st.percent = p.percent;
                    }
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(hwnd_raw as *mut _)),
                            WM_APP_WORKER_UPDATE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                })
            }));

            let final_outcome = match outcome {
                Ok(Ok(report)) => {
                    if let Some(launch_err) = report.launch_error {
                        let detail = format!(
                            "Wisp v{} was installed cleanly to '{}', but could not be launched automatically:\n{launch_err}\n\nLog file: {log_path_bg}",
                            report.version,
                            report.target_dir.display()
                        );
                        let diag = format!(
                            "Wisp Setup v{SETUP_VERSION}\nExitCode: {} (committed_but_launch_failed)\nRollback: committed\nTargetDir: {}\nError: {launch_err}\nLogFile: {log_path_bg}",
                            ExitReason::CommittedLaunchFailed.code(),
                            report.target_dir.display()
                        );
                        WorkerOutcome::CommittedLaunchFailed {
                            detail,
                            diagnostics: diag,
                        }
                    } else {
                        WorkerOutcome::Succeeded {
                            launched: report.launched,
                        }
                    }
                }
                Ok(Err(err)) => {
                    let detail = format!(
                        "{err}\n\nStatus: {}\nExit code: {} ({})\nLog file: {log_path_bg}",
                        rollback_status_banner(err.rollback),
                        err.reason.code(),
                        err.reason.label()
                    );
                    let diag = format!(
                        "Wisp Setup v{SETUP_VERSION}\nExitCode: {} ({})\nRollback: {:?}\nWin32Code: {:?}\nTargetDir: {}\nError: {err}\nLogFile: {log_path_bg}",
                        err.reason.code(),
                        err.reason.label(),
                        err.rollback,
                        err.win32_code,
                        opts.install_dir.display()
                    );
                    WorkerOutcome::Failed {
                        exit_code: err.reason.code(),
                        rollback: err.rollback,
                        detail,
                        diagnostics: diag,
                    }
                }
                Err(_) => {
                    let detail = format!(
                        "Internal installer error occurred while applying changes.\nLog file: {log_path_bg}"
                    );
                    WorkerOutcome::Failed {
                        exit_code: ExitReason::Unclassified.code(),
                        rollback: RollbackDisposition::IncompleteRollback,
                        detail: detail.clone(),
                        diagnostics: detail,
                    }
                }
            };

            {
                let mut st = slot_bg
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st.done = Some(final_outcome);
            }
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd_raw as *mut _)),
                    WM_APP_WORKER_UPDATE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }) {
        Ok(join) => {
            unsafe {
                with_controller(hwnd, |cell| {
                    let mut c = cell.borrow_mut();
                    c.worker_slot = Some(slot);
                    c.worker_join = Some(join);
                    c.last_progress_at = Some(Instant::now());
                    c.phase = UiPhase::Installing {
                        step: "Preparing installation…".to_string(),
                        percent: 5,
                        stalled: false,
                    };
                });
                // Check SetTimer return (`M13`); log if unavailable while still relying on WM_APP_WORKER_UPDATE.
                if SetTimer(Some(hwnd), TIMER_WATCHDOG, 100, None) == 0 {
                    append_maintenance_log(
                        MaintenanceLogKind::Install,
                        "gui-timer",
                        "watchdog_timer_failed",
                        "SetTimer(TIMER_WATCHDOG) returned 0; relying on posted worker messages",
                        None,
                        Some(GetLastError().0),
                    );
                }
                sync_controls_to_phase(hwnd);
            }
        }
        Err(err) => {
            let msg = format!(
                "Failed starting installer worker thread: {err}\nLog file: {log_path_display}"
            );
            unsafe {
                with_controller(hwnd, |cell| {
                    let mut c = cell.borrow_mut();
                    c.set_exit_code(ExitReason::Unclassified.code());
                    c.diagnostics_text = msg.clone();
                    c.phase = UiPhase::Failed {
                        detail: msg,
                        rollback: RollbackDisposition::NotMutated,
                    };
                });
                sync_controls_to_phase(hwnd);
            }
        }
    }
}

unsafe fn poll_worker(hwnd: HWND) {
    let slot_opt =
        unsafe { with_controller(hwnd, |cell| cell.borrow().worker_slot.clone()).flatten() };
    let Some(slot) = slot_opt else {
        return;
    };

    let (step, percent, mut outcome) = {
        let mut st = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (st.step.clone(), st.percent, st.done.take())
    };

    // Race-free worker termination check (`M12`): if `done` was None while `is_finished()` is
    // true, join FIRST and re-read `slot.done` BEFORE declaring an unexpected termination!
    if outcome.is_none() {
        let finished_join = unsafe {
            with_controller(hwnd, |cell| {
                let mut c = cell.borrow_mut();
                if c.worker_join.as_ref().is_some_and(JoinHandle::is_finished) {
                    c.worker_join.take()
                } else {
                    None
                }
            })
            .flatten()
        };
        if let Some(join) = finished_join {
            outcome = resolve_worker_after_finished_join(&slot, join);
            if outcome.is_none() {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_WATCHDOG);
                    with_controller(hwnd, |cell| {
                        let mut c = cell.borrow_mut();
                        c.worker_slot = None;
                        c.last_progress_at = None;
                        let msg = format!(
                            "Installer worker stopped unexpectedly.\nLog file: {}",
                            maintenance_log_path(MaintenanceLogKind::Install).display()
                        );
                        c.set_exit_code(ExitReason::Unclassified.code());
                        c.diagnostics_text = msg.clone();
                        c.phase = UiPhase::Failed {
                            detail: msg,
                            rollback: RollbackDisposition::IncompleteRollback,
                        };
                    });
                    sync_controls_to_phase(hwnd);
                }
                return;
            }
        }
    }

    if let Some(done) = outcome {
        unsafe {
            let _ = KillTimer(Some(hwnd), TIMER_WATCHDOG);
        }
        let join = unsafe {
            with_controller(hwnd, |cell| {
                let mut c = cell.borrow_mut();
                c.worker_slot = None;
                c.last_progress_at = None;
                c.worker_join.take()
            })
            .flatten()
        };
        if let Some(j) = join {
            let _ = j.join();
        }

        let start_auto_close = unsafe {
            with_controller(hwnd, |cell| {
                let mut c = cell.borrow_mut();
                match done {
                    WorkerOutcome::Succeeded { launched } => {
                        c.set_exit_code(ExitReason::Ok.code());
                        c.phase = UiPhase::Succeeded { launched };
                        launched
                    }
                    WorkerOutcome::CommittedLaunchFailed {
                        detail,
                        diagnostics,
                    } => {
                        c.set_exit_code(ExitReason::CommittedLaunchFailed.code());
                        c.diagnostics_text = diagnostics;
                        c.phase = UiPhase::CommittedLaunchFailed(detail);
                        false
                    }
                    WorkerOutcome::Failed {
                        exit_code,
                        rollback,
                        detail,
                        diagnostics,
                    } => {
                        c.set_exit_code(exit_code);
                        c.diagnostics_text = diagnostics;
                        c.phase = UiPhase::Failed { detail, rollback };
                        false
                    }
                }
            })
            .unwrap_or(false)
        };

        unsafe {
            sync_controls_to_phase(hwnd);
            if start_auto_close {
                let _ = SetTimer(Some(hwnd), TIMER_AUTO_CLOSE, 650, None);
            }
        }
        return;
    }

    let status_update = unsafe {
        with_controller(hwnd, |cell| {
            let mut c = cell.borrow_mut();
            let now = Instant::now();
            let last_progress_at = c.last_progress_at;
            let mut updated_progress = false;
            let mut changed = false;
            if let UiPhase::Installing {
                step: cur_s,
                percent: cur_p,
                stalled: cur_stalled,
            } = &mut c.phase
            {
                if *cur_s != step || *cur_p != percent {
                    *cur_s = step;
                    *cur_p = percent;
                    *cur_stalled = false;
                    updated_progress = true;
                    changed = true;
                } else if !*cur_stalled
                    && last_progress_at.is_some_and(|t| {
                        now.saturating_duration_since(t)
                            >= Duration::from_secs(PROGRESS_STALL_NOTICE_SECS)
                    })
                {
                    *cur_stalled = true;
                    changed = true;
                }
            }
            if updated_progress {
                c.last_progress_at = Some(now);
            }
            if changed {
                Some((c.children.status_label, c.status_label_text()))
            } else {
                None
            }
        })
        .flatten()
    };

    if let Some((status_hwnd, label_text)) = status_update {
        let wide = to_wide_z(&label_text);
        unsafe {
            let _ = SetWindowTextW(status_hwnd, PCWSTR(wide.as_ptr()));
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

unsafe fn handle_wm_paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    let mut client = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut client);
    }
    let w = (client.right - client.left).max(1);
    let h = (client.bottom - client.top).max(1);
    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);

    unsafe {
        with_controller(hwnd, |cell| {
            let Ok(mut c) = cell.try_borrow_mut() else {
                return;
            };
            let phase_snapshot = c.phase.clone();
            let high_contrast = c.high_contrast;
            let gdi = c.ensure_gdi(dpi);

            let use_back = gdi.ensure_backbuffer(hdc, w, h);
            let target_dc = if use_back { gdi.back_dc } else { hdc };
            let old_bmp = if use_back {
                Some(SelectObject(gdi.back_dc, gdi.back_bmp.into()))
            } else {
                None
            };

            SetBkMode(target_dc, TRANSPARENT);

            // Live High Contrast palette using `GetSysColor` (`M23`) vs Obsidian dark palette.
            let (col_txt_primary, col_txt_sec, col_txt_muted, col_accent) = if high_contrast {
                let bg = COLORREF(GetSysColor(COLOR_WINDOW));
                let fg = COLORREF(GetSysColor(COLOR_WINDOWTEXT));
                let muted = COLORREF(GetSysColor(COLOR_GRAYTEXT));
                let hi = COLORREF(GetSysColor(COLOR_HIGHLIGHT));
                let br_hc = CreateSolidBrush(bg);
                FillRect(target_dc, &client, br_hc);
                let _ = DeleteObject(br_hc.into());
                (fg, fg, muted, hi)
            } else {
                FillRect(target_dc, &client, gdi.br_bg);
                (
                    COL_TEXT_WHITE,
                    COL_TEXT_SEC,
                    COL_TEXT_MUTED,
                    COL_INDIGO_BORDER,
                )
            };

            let pad = scale(22, dpi);
            let card = RECT {
                left: pad,
                top: scale(74, dpi),
                right: w - pad,
                bottom: h - scale(72, dpi),
            };

            // Brand header: `wisp.` + accurately measured version pill + subtitle
            draw_text_noprefix(
                target_dc,
                "wisp",
                RECT {
                    left: pad,
                    top: scale(14, dpi),
                    right: pad + scale(62, dpi),
                    bottom: scale(44, dpi),
                },
                col_txt_primary,
                gdi.f_brand,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            draw_text_noprefix(
                target_dc,
                ".",
                RECT {
                    left: pad + scale(52, dpi),
                    top: scale(14, dpi),
                    right: pad + scale(70, dpi),
                    bottom: scale(44, dpi),
                },
                col_accent,
                gdi.f_brand,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );

            let ver_str = format!("v{SETUP_VERSION}");
            let ver_wide: Vec<u16> = OsStr::new(&ver_str).encode_wide().collect();
            let mut extent = SIZE::default();
            let old_f = SelectObject(target_dc, gdi.f_mono.into());
            let _ = GetTextExtentPoint32W(target_dc, &ver_wide, &mut extent);
            SelectObject(target_dc, old_f);
            let pill_w = extent.cx.max(scale(42, dpi)) + scale(18, dpi);
            let pill_r = RECT {
                left: pad + scale(70, dpi),
                top: scale(20, dpi),
                right: pad + scale(70, dpi) + pill_w,
                bottom: scale(40, dpi),
            };
            if high_contrast {
                let br = CreateSolidBrush(COLORREF(GetSysColor(COLOR_BTNFACE)));
                let pen = CreatePen(PS_SOLID, 1, col_txt_primary);
                draw_rounded_cached(target_dc, pill_r, scale(6, dpi), br, pen);
                let _ = DeleteObject(br.into());
                let _ = DeleteObject(pen.into());
            } else {
                draw_rounded_cached(
                    target_dc,
                    pill_r,
                    scale(6, dpi),
                    gdi.br_cell,
                    gdi.pen_border,
                );
            }
            draw_text_noprefix(
                target_dc,
                &ver_str,
                pill_r,
                col_txt_sec,
                gdi.f_mono,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );

            draw_text_noprefix(
                target_dc,
                "Zero-bloat Windows Instant Replay & Match Analytics",
                RECT {
                    left: pad,
                    top: scale(46, dpi),
                    right: w - pad,
                    bottom: scale(66, dpi),
                },
                col_txt_muted,
                gdi.f_sub,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );

            // Main card
            if high_contrast {
                let br = CreateSolidBrush(COLORREF(GetSysColor(COLOR_WINDOW)));
                let pen = CreatePen(PS_SOLID, 1, col_txt_primary);
                draw_rounded_cached(target_dc, card, scale(8, dpi), br, pen);
                let _ = DeleteObject(br.into());
                let _ = DeleteObject(pen.into());
            } else {
                draw_rounded_cached(
                    target_dc,
                    card,
                    scale(8, dpi),
                    gdi.br_surface,
                    gdi.pen_border,
                );
            }

            draw_text_noprefix(
                target_dc,
                "INSTALL LOCATION (PER-USER, NO ADMIN REQUIRED)",
                RECT {
                    left: card.left + scale(16, dpi),
                    top: card.top + scale(12, dpi),
                    right: card.right - scale(16, dpi),
                    bottom: card.top + scale(30, dpi),
                },
                col_txt_muted,
                gdi.f_small,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );

            let progress_bar = RECT {
                left: card.left + scale(16, dpi),
                top: card.bottom - scale(40, dpi),
                right: card.right - scale(16, dpi),
                bottom: card.bottom - scale(32, dpi),
            };

            match &phase_snapshot {
                UiPhase::Installing { percent, .. } => {
                    if high_contrast {
                        let br = CreateSolidBrush(COLORREF(GetSysColor(COLOR_WINDOW)));
                        let pen = CreatePen(PS_SOLID, 1, col_txt_primary);
                        draw_rounded_cached(target_dc, progress_bar, scale(4, dpi), br, pen);
                        let _ = DeleteObject(br.into());
                        let _ = DeleteObject(pen.into());
                    } else {
                        draw_rounded_cached(
                            target_dc,
                            progress_bar,
                            scale(4, dpi),
                            gdi.br_cell,
                            gdi.pen_border,
                        );
                    }
                    let fill_w =
                        ((progress_bar.right - progress_bar.left) * i32::from(*percent)) / 100;
                    if fill_w > 0 {
                        let fill_r = RECT {
                            left: progress_bar.left,
                            top: progress_bar.top,
                            right: (progress_bar.left + fill_w).min(progress_bar.right),
                            bottom: progress_bar.bottom,
                        };
                        let fill_col = if high_contrast {
                            col_accent
                        } else {
                            COL_INDIGO_HOVER
                        };
                        let border_col = if high_contrast {
                            col_txt_primary
                        } else {
                            COL_INDIGO_BORDER
                        };
                        let br = CreateSolidBrush(fill_col);
                        let pen = CreatePen(PS_SOLID, 1, border_col);
                        draw_rounded_cached(target_dc, fill_r, scale(4, dpi), br, pen);
                        let _ = DeleteObject(br.into());
                        let _ = DeleteObject(pen.into());
                    }
                }
                UiPhase::Succeeded { .. } => {
                    let fill_col = if high_contrast {
                        col_accent
                    } else {
                        COL_EMERALD
                    };
                    let br = CreateSolidBrush(fill_col);
                    let pen = CreatePen(PS_SOLID, 1, fill_col);
                    draw_rounded_cached(target_dc, progress_bar, scale(4, dpi), br, pen);
                    let _ = DeleteObject(br.into());
                    let _ = DeleteObject(pen.into());
                }
                UiPhase::Ready | UiPhase::CommittedLaunchFailed(_) | UiPhase::Failed { .. } => {}
            }

            // Footer OS label
            draw_text_noprefix(
                target_dc,
                "Windows 10 22H2 / 11 x64",
                RECT {
                    left: pad,
                    top: h - scale(52, dpi),
                    right: pad + scale(170, dpi),
                    bottom: h - scale(18, dpi),
                },
                col_txt_muted,
                gdi.f_small,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );

            // Crisp 1px inner border
            let null_brush = HBRUSH(GetStockObject(NULL_BRUSH).0);
            let old_b = SelectObject(target_dc, null_brush.into());
            let old_p = if high_contrast {
                let hc_pen = CreatePen(PS_SOLID, 1, col_txt_primary);
                let prev = SelectObject(target_dc, hc_pen.into());
                let _ = Rectangle(target_dc, 0, 0, w, h);
                SelectObject(target_dc, prev);
                let _ = DeleteObject(hc_pen.into());
                None
            } else {
                let prev = SelectObject(target_dc, gdi.pen_frame.into());
                let _ = Rectangle(target_dc, 0, 0, w, h);
                Some(prev)
            };
            SelectObject(target_dc, old_b);
            if let Some(p) = old_p {
                SelectObject(target_dc, p);
            }

            if let Some(prev) = old_bmp {
                let _ = BitBlt(hdc, 0, 0, w, h, Some(gdi.back_dc), 0, 0, SRCCOPY);
                SelectObject(gdi.back_dc, prev);
            }
        });
        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe fn draw_text_noprefix(
    hdc: HDC,
    text: &str,
    mut rect: RECT,
    color: COLORREF,
    font: HFONT,
    flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<u16> = OsStr::new(text).encode_wide().collect();
    unsafe {
        let old = SelectObject(hdc, font.into());
        SetTextColor(hdc, color);
        let _ = DrawTextW(hdc, &mut wide, &mut rect, flags | DT_NOPREFIX);
        SelectObject(hdc, old);
    }
}

unsafe fn draw_rounded_cached(hdc: HDC, r: RECT, radius: i32, brush: HBRUSH, pen: HPEN) {
    unsafe {
        let old_b = SelectObject(hdc, brush.into());
        let old_p = SelectObject(hdc, pen.into());
        let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
        SelectObject(hdc, old_b);
        SelectObject(hdc, old_p);
    }
}

unsafe fn sync_dwm_titlebar(hwnd: HWND, high_contrast: bool) {
    let dark: i32 = i32::from(!high_contrast);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            std::mem::size_of::<i32>() as u32,
        );
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let res = catch_unwind(AssertUnwindSafe(|| unsafe {
        wnd_proc_inner(hwnd, msg, wparam, lparam)
    }));
    res.unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
}

enum CommandAction {
    None,
    StartWorker,
    Destroy,
    CopyText(String),
}

unsafe fn wnd_proc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = lparam.0 as *const CREATESTRUCTW;
            if let Some(cs_ref) = unsafe { cs.as_ref() }
                && !cs_ref.lpCreateParams.is_null()
            {
                let slot = unsafe {
                    &mut *(cs_ref.lpCreateParams
                        as *mut Option<Box<RefCell<SetupWindowController>>>)
                };
                if let Some(boxed) = slot.take() {
                    unsafe {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(boxed) as isize);
                    }
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CREATE => unsafe { handle_wm_create(hwnd) },
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            unsafe {
                handle_wm_paint(hwnd);
            }
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam.0 & 0xFFFF) as u32;
            let suggested = lparam.0 as *const RECT;
            if let Some(r) = unsafe { suggested.as_ref() } {
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            unsafe {
                apply_fonts_and_layout(hwnd, new_dpi.max(96));
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
            LRESULT(0)
        }
        WM_SETTINGCHANGE | WM_SYSCOLORCHANGE => {
            // Live High Contrast / system theme transition support (`M23`).
            let hc = is_high_contrast_active();
            unsafe {
                with_controller(hwnd, |cell| {
                    if let Ok(mut c) = cell.try_borrow_mut() {
                        c.high_contrast = hc;
                    }
                });
                sync_dwm_titlebar(hwnd, hc);
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let hit_code = (lparam.0 & 0xFFFF) as u32;
            if hit_code == HTCLIENT {
                unsafe {
                    if let Ok(c) = LoadCursorW(None, IDC_ARROW) {
                        SetCursor(Some(c));
                    }
                }
                LRESULT(1)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let ctrl_hwnd = HWND(lparam.0 as *mut _);
            let styling = unsafe {
                with_controller(hwnd, |cell| {
                    let c = cell.try_borrow().ok()?;
                    if c.high_contrast {
                        return None;
                    }
                    let gdi = c.gdi.as_ref()?;
                    let fg = if ctrl_hwnd == c.children.status_label {
                        match c.phase {
                            UiPhase::Ready => COL_TEXT_MUTED,
                            UiPhase::Installing { .. } => COL_TEXT_SEC,
                            UiPhase::Succeeded { .. } => COL_EMERALD,
                            UiPhase::CommittedLaunchFailed(_) => COL_AMBER,
                            UiPhase::Failed { .. } => COL_CRIMSON,
                        }
                    } else {
                        COL_TEXT_SEC
                    };
                    Some((fg, COL_SURFACE, gdi.br_surface))
                })
                .flatten()
            };
            if let Some((fg, bg, brush)) = styling {
                let hdc = HDC(wparam.0 as *mut _);
                unsafe {
                    SetTextColor(hdc, fg);
                    SetBkColor(hdc, bg);
                }
                return LRESULT(brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CTLCOLOREDIT => {
            let ctrl_hwnd = HWND(lparam.0 as *mut _);
            let styling = unsafe {
                with_controller(hwnd, |cell| {
                    let c = cell.try_borrow().ok()?;
                    if c.high_contrast {
                        return None;
                    }
                    let gdi = c.gdi.as_ref()?;
                    let fg = if ctrl_hwnd == c.children.err_edit {
                        if matches!(c.phase, UiPhase::CommittedLaunchFailed(_)) {
                            COL_AMBER
                        } else {
                            COL_CRIMSON
                        }
                    } else {
                        COL_TEXT_SEC
                    };
                    Some((fg, COL_CELL, gdi.br_cell))
                })
                .flatten()
            };
            if let Some((fg, bg, brush)) = styling {
                let hdc = HDC(wparam.0 as *mut _);
                unsafe {
                    SetTextColor(hdc, fg);
                    SetBkColor(hdc, bg);
                }
                return LRESULT(brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_COMMAND => {
            let ctrl_id = (wparam.0 & 0xFFFF) as isize;
            let action = unsafe {
                with_controller(hwnd, |cell| {
                    let c = cell.borrow();
                    match ctrl_id {
                        IDC_BTN_PRIMARY => match c.phase {
                            UiPhase::Ready | UiPhase::Failed { .. } => CommandAction::StartWorker,
                            UiPhase::Succeeded { .. } | UiPhase::CommittedLaunchFailed(_) => {
                                CommandAction::Destroy
                            }
                            UiPhase::Installing { .. } => CommandAction::None,
                        },
                        IDC_BTN_CANCEL => {
                            if matches!(c.phase, UiPhase::Installing { .. }) {
                                CommandAction::None
                            } else {
                                CommandAction::Destroy
                            }
                        }
                        IDC_BTN_COPY if !c.diagnostics_text.is_empty() => {
                            CommandAction::CopyText(c.diagnostics_text.clone())
                        }
                        _ => CommandAction::None,
                    }
                })
                .unwrap_or(CommandAction::None)
            };
            match action {
                CommandAction::StartWorker => unsafe { start_worker(hwnd) },
                CommandAction::Destroy => unsafe {
                    let _ = DestroyWindow(hwnd);
                },
                CommandAction::CopyText(text) => copy_text_to_clipboard(hwnd, &text),
                CommandAction::None => {}
            }
            LRESULT(0)
        }
        WM_APP_WORKER_UPDATE => {
            unsafe {
                poll_worker(hwnd);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let timer_id = wparam.0;
            if timer_id == TIMER_WATCHDOG {
                unsafe {
                    poll_worker(hwnd);
                }
            } else if timer_id == TIMER_AUTO_CLOSE {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_AUTO_CLOSE);
                }
                let should_close = unsafe {
                    with_controller(hwnd, |cell| {
                        matches!(cell.borrow().phase, UiPhase::Succeeded { launched: true })
                    })
                    .unwrap_or(false)
                };
                if should_close {
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let busy = unsafe {
                with_controller(hwnd, |cell| {
                    matches!(cell.borrow().phase, UiPhase::Installing { .. })
                })
                .unwrap_or(false)
            };
            if !busy {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_WATCHDOG);
                let _ = KillTimer(Some(hwnd), TIMER_AUTO_CLOSE);
            }
            let finished_join = unsafe {
                with_controller(hwnd, |cell| {
                    let mut c = cell.borrow_mut();
                    let code = c.exit_code;
                    c.set_exit_code(code);
                    // Avoid unbounded UI freeze on forced OS destroy (`M13`): join only if already finished.
                    if c.worker_join.as_ref().is_some_and(JoinHandle::is_finished) {
                        c.worker_join.take()
                    } else {
                        None
                    }
                })
                .flatten()
            };
            if let Some(j) = finished_join {
                let _ = j.join();
            }
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_NCDESTROY => {
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) }
                as *mut RefCell<SetupWindowController>;
            if !ptr.is_null() {
                let _ = unsafe { Box::from_raw(ptr) };
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn run_gui(opts: InstallOptions) -> i32 {
    let class_name = to_wide_z("WispSetupWindowClass");
    let title = to_wide_z(&format!("Wisp Setup v{SETUP_VERSION}"));

    let final_exit = Arc::new(Mutex::new(ExitReason::UserCancelled.code()));
    let mut controller_slot: Option<Box<RefCell<SetupWindowController>>> = Some(Box::new(
        RefCell::new(SetupWindowController::new(opts, Arc::clone(&final_exit))),
    ));

    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let icon = LoadIconW(
            Some(hinst.into()),
            PCWSTR(std::ptr::without_provenance::<u16>(1)),
        )
        .ok();
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst.into(),
            hIcon: icon.unwrap_or_default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let style = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE;
        let ex_style = WS_EX_APPWINDOW;

        let hwnd = match CreateWindowExW(
            ex_style,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(title.as_ptr()),
            style,
            0,
            0,
            WIN_W_DIP,
            WIN_H_DIP,
            None,
            None,
            Some(hinst.into()),
            Some((&raw mut controller_slot).cast()),
        ) {
            Ok(h) => h,
            Err(err) => {
                append_maintenance_log(
                    MaintenanceLogKind::Install,
                    "gui-create",
                    "window_create_failed",
                    &format!("CreateWindowExW failed: {err}"),
                    Some(ExitReason::Unclassified),
                    Some(err.code().0 as u32),
                );
                return ExitReason::Unclassified.code();
            }
        };

        let dpi = GetDpiForWindow(hwnd).max(96);
        let mut wr = RECT {
            left: 0,
            top: 0,
            right: scale(WIN_W_DIP, dpi),
            bottom: scale(WIN_H_DIP, dpi),
        };
        let _ = AdjustWindowRectExForDpi(&mut wr, style, false, ex_style, dpi);
        let win_w = wr.right - wr.left;
        let win_h = wr.bottom - wr.top;
        let sx = GetSystemMetrics(SM_CXSCREEN);
        let sy = GetSystemMetrics(SM_CYSCREEN);
        let x = ((sx - win_w) / 2).max(0);
        let y = ((sy - win_h) / 2).max(0);
        let _ = SetWindowPos(hwnd, None, x, y, win_w, win_h, SWP_NOZORDER);

        sync_dwm_titlebar(hwnd, is_high_contrast_active());
        apply_fonts_and_layout(hwnd, dpi);
        let _ = ShowWindow(hwnd, SW_SHOW);

        let mut msg = MSG::default();
        loop {
            let rc = GetMessageW(&mut msg, None, 0, 0).0;
            match rc {
                -1 => {
                    let err = GetLastError();
                    append_maintenance_log(
                        MaintenanceLogKind::Install,
                        "gui-loop",
                        "getmessage_failed",
                        "Win32 GetMessageW returned -1",
                        Some(ExitReason::Unclassified),
                        Some(err.0),
                    );
                    return ExitReason::Unclassified.code();
                }
                0 => break,
                _ => {
                    if !IsDialogMessageW(hwnd, &msg).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }
        }
    }

    *final_exit
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_status_banner_accurately_reflects_each_disposition() {
        assert!(rollback_status_banner(RollbackDisposition::NotMutated).contains("untouched"));
        assert!(rollback_status_banner(RollbackDisposition::RolledBack).contains("restored"));
        assert!(
            rollback_status_banner(RollbackDisposition::IncompleteRollback).contains("--repair")
        );
        assert!(rollback_status_banner(RollbackDisposition::Committed).contains("committed"));
    }

    #[test]
    fn worker_completion_race_recovers_outcome_after_join() {
        let slot = Arc::new(Mutex::new(WorkerStatus {
            step: "Working".into(),
            percent: 50,
            done: None,
        }));
        let slot_bg = Arc::clone(&slot);
        let jh = thread::spawn(move || {
            let mut st = slot_bg.lock().unwrap();
            st.done = Some(WorkerOutcome::Succeeded { launched: true });
        });
        while !jh.is_finished() {
            thread::yield_now();
        }
        let outcome = resolve_worker_after_finished_join(&slot, jh);
        assert!(matches!(
            outcome,
            Some(WorkerOutcome::Succeeded { launched: true })
        ));
    }
}
