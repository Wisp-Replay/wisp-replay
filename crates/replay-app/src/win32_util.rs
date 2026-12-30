//! Shared Win32 overlay, GDI, DPI, window-thread guard, and process-query helpers internal to
//! `replay-app`.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use windows::Win32::Foundation::{COLORREF, CloseHandle, HANDLE, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_TRANSITIONS_FORCEDISABLED, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET,
    DEFAULT_PITCH, DIB_RGB_COLORS, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DeleteDC,
    DeleteObject, DrawTextW, EndPaint, FF_DONTCARE, FillRect, FrameRect, GdiFlush, GetMonitorInfoW,
    HBITMAP, HDC, HFONT, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, GetCurrentProcess,
    GetCurrentProcessId, GetCurrentThread, INFINITE, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, ProcessPowerThrottling,
    QueryFullProcessImageNameW, SetProcessInformation, SetThreadPriority, SetWaitableTimer,
    THREAD_PRIORITY_ABOVE_NORMAL, TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow,
    MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GW_HWNDPREV, GWL_STYLE, GetClassNameW, GetClientRect, GetDesktopWindow,
    GetForegroundWindow, GetShellWindow, GetWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, HWND_TOPMOST, IsIconic, IsWindowVisible, PostMessageW,
    RegisterClassW, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SetWindowDisplayAffinity,
    SetWindowPos, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WINDOW_EX_STYLE, WINDOWPOS, WNDCLASSW, WNDPROC,
    WS_CAPTION, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_MAXIMIZE, WS_POPUP,
};
use windows_core::{BOOL, PCWSTR, PWSTR};

/// Convert a UTF-8 string into a NUL-terminated UTF-16 buffer for Win32 `W` APIs.
pub(crate) fn to_wide_z(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Convert a UTF-8 string into a UTF-16 code-unit vector without a trailing NUL (for `DrawTextW`).
pub(crate) fn to_wide_slice(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().collect()
}

/// Construct a Win32 GDI `COLORREF` (`0x00BBGGRR`) from RGB bytes.
pub(crate) const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

/// Enable Per-Monitor DPI v2 awareness for the current process so DirectComposition overlays
/// (`hud.rs`, `toast.rs`, `tray_menu.rs`) render at native physical pixels instead of being
/// DPI-virtualized by DWM (which disqualifies hardware MPO promotion over fullscreen games).
pub(crate) fn enable_per_monitor_dpi_awareness() {
    // SAFETY: Standard Win32 DPI-awareness opt-in for our own process; safely ignored if the
    // embedded application manifest already declared `PerMonitorV2`.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Return the DPI scale factor (`dpi / 96.0`) for `hwnd`, falling back to `1.0`.
pub(crate) fn dpi_scale(hwnd: HWND) -> f32 {
    // SAFETY: Read-only DPI query for our own HWND.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi > 0 { dpi as f32 / 96.0 } else { 1.0 }
}

/// Quantize a floating-point DPI scale factor into an exact integer DPI cache key (`96`, `120`, `144`, `192`, ...).
pub(crate) fn dpi_key(scale: f32) -> u32 {
    (scale * 96.0).round().max(1.0) as u32
}

/// Return the effective DPI scale factor (`dpi_x / 96.0`) for `hmon`, falling back to
/// `fallback_hwnd`'s DPI or `1.0`.
pub(crate) fn monitor_dpi_scale(hmon: HMONITOR, fallback_hwnd: Option<HWND>) -> f32 {
    let mut dpi_x = 0_u32;
    let mut dpi_y = 0_u32;
    // SAFETY: Standard read-only per-monitor DPI query.
    if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok()
        && dpi_x > 0
    {
        dpi_x as f32 / 96.0
    } else {
        fallback_hwnd.map_or(1.0, dpi_scale)
    }
}

/// Return the `HMONITOR` currently containing `hwnd`, if valid.
pub(crate) fn window_monitor(hwnd: HWND) -> Option<HMONITOR> {
    if hwnd.0.is_null() {
        return None;
    }
    // SAFETY: Read-only monitor lookup for `hwnd`.
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    (!hmon.0.is_null()).then_some(hmon)
}

/// Returns `true` iff `overlay_hwnd` sits strictly above `target_hwnd` in the Win32 top-level
/// Z-order (walking `GW_HWNDPREV` upward from `target_hwnd`).
///
/// Used by floating overlays to avoid gratuitously hammering `SetWindowPos(HWND_TOPMOST)` when
/// already above the active game window, while recovering immediately if a Borderless/FSO window
/// slips above the overlay.
pub(crate) fn is_window_above(overlay_hwnd: HWND, target_hwnd: HWND) -> bool {
    if overlay_hwnd.0.is_null() || target_hwnd.0.is_null() || overlay_hwnd == target_hwnd {
        return true;
    }
    let mut cur = target_hwnd;
    // Bounded walk guards against concurrent Win32 Z-order mutations.
    for _ in 0..256 {
        // SAFETY: Read-only top-level Z-order traversal.
        let Ok(prev) = (unsafe { GetWindow(cur, GW_HWNDPREV) }) else {
            return false;
        };
        if prev.0.is_null() {
            return false;
        }
        if prev == overlay_hwnd {
            return true;
        }
        cur = prev;
    }
    false
}

/// Disable DWM show/hide transition animations on an overlay HWND so revealing or hiding it over
/// a fullscreen/borderless game never triggers a DWM fade animation that demotes Independent Flip.
pub(crate) fn disable_dwm_transitions(hwnd: HWND) {
    let disable = BOOL(1);
    // SAFETY: Sets `DWMWA_TRANSITIONS_FORCEDISABLED` strictly on our own overlay HWND.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            (&raw const disable).cast(),
            std::mem::size_of::<BOOL>() as u32,
        );
    }
}

/// Enforce `SWP_NOACTIVATE` inside `WM_WINDOWPOSCHANGING` so Win32/DWM window-position transitions
/// can never activate a non-activating overlay HWND or steal foreground focus from a game.
///
/// # Safety
/// Must only be called from a `WM_WINDOWPOSCHANGING` handler with the message's `lparam`.
pub(crate) unsafe fn enforce_noactivate_windowpos(lparam: LPARAM) {
    if lparam.0 != 0 {
        // SAFETY: Caller guarantees `lparam` is the valid `WINDOWPOS` pointer from `WM_WINDOWPOSCHANGING`.
        let wp = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
        wp.flags |= SWP_NOACTIVATE;
    }
}

/// Apply `SetWindowDisplayAffinity` only when `desired_excluded` differs from `applied_excluded`,
/// avoiding redundant DWM surface rebuilds on every overlay show/toggle.
pub(crate) fn sync_capture_exclusion_cached(
    hwnd: HWND,
    applied_excluded: &mut bool,
    desired_excluded: bool,
) {
    if *applied_excluded == desired_excluded {
        return;
    }
    // SAFETY: Updates display affinity strictly on our own top-level overlay HWND.
    unsafe {
        let _ = SetWindowDisplayAffinity(
            hwnd,
            if desired_excluded {
                WDA_EXCLUDEFROMCAPTURE
            } else {
                WDA_NONE
            },
        );
    }
    *applied_excluded = desired_excluded;
}

/// Pure geometry/style check used by [`is_exclusive_d3d_fullscreen`] to guard against Windows
/// leaving `SHQueryUserNotificationState()` stuck at `QUNS_RUNNING_D3D_FULL_SCREEN` while a game
/// is minimized in the background and a normal desktop window is in the foreground.
pub(crate) fn is_foreground_fullscreen_surface(
    fg_rect: RECT,
    mon_rect: RECT,
    style: u32,
    class_name: &str,
    is_visible: bool,
    is_iconic: bool,
    is_own_process: bool,
) -> bool {
    if !is_visible || is_iconic || is_own_process {
        return false;
    }
    if matches!(
        class_name,
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    ) {
        return false;
    }
    let has_caption = (style & WS_CAPTION.0) == WS_CAPTION.0;
    let is_maximized = (style & WS_MAXIMIZE.0) != 0;
    if has_caption && is_maximized {
        return false;
    }
    fg_rect.left <= mon_rect.left
        && fg_rect.top <= mon_rect.top
        && fg_rect.right >= mon_rect.right
        && fg_rect.bottom >= mon_rect.bottom
}

/// Returns `true` when Windows reports an exclusive Direct3D fullscreen surface is active AND the
/// current foreground window actually occupies a full monitor as a non-desktop fullscreen surface.
///
/// Cross-checking the foreground window prevents false positives when a minimized D3D game in the
/// background leaves `SHQueryUserNotificationState()` stuck at `QUNS_RUNNING_D3D_FULL_SCREEN`
/// while the user is interacting with the Windows desktop or a normal maximized app.
pub(crate) fn is_exclusive_d3d_fullscreen() -> bool {
    // SAFETY: Standard read-only Shell & Win32 foreground/monitor queries (zero process inspection).
    unsafe {
        if !SHQueryUserNotificationState().is_ok_and(|state| state == QUNS_RUNNING_D3D_FULL_SCREEN)
        {
            return false;
        }
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg == GetDesktopWindow() || fg == GetShellWindow() {
            return false;
        }
        let mut fg_pid = 0_u32;
        let _ = GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        let is_own_process = fg_pid != 0 && fg_pid == GetCurrentProcessId();
        let is_visible = IsWindowVisible(fg).as_bool();
        let is_iconic = IsIconic(fg).as_bool();
        let style = GetWindowLongW(fg, GWL_STYLE) as u32;

        let mut cls_buf = [0_u16; 64];
        let cls_len = GetClassNameW(fg, &mut cls_buf) as usize;
        let class_name = String::from_utf16_lossy(&cls_buf[..cls_len.min(cls_buf.len())]);

        let hmon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut fg_rect = RECT::default();
        if !GetMonitorInfoW(hmon, &mut mi).as_bool() || GetWindowRect(fg, &mut fg_rect).is_err() {
            return false;
        }

        is_foreground_fullscreen_surface(
            fg_rect,
            mi.rcMonitor,
            style,
            &class_name,
            is_visible,
            is_iconic,
            is_own_process,
        )
    }
}

/// Returns `true` iff `(x, y)` lies strictly inside non-empty `r`.
pub(crate) fn pt_in_rect(r: RECT, x: i32, y: i32) -> bool {
    r.right > r.left && r.bottom > r.top && x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// Extract signed `(x, y)` client coordinates packed in a Win32 mouse message `LPARAM`.
pub(crate) fn extract_mouse_xy(lparam: LPARAM) -> (i32, i32) {
    let raw = lparam.0 as u32;
    let x = (raw & 0xFFFF) as i16 as i32;
    let y = ((raw >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

/// Request a single `WM_MOUSELEAVE` notification when the pointer exits `hwnd`.
pub(crate) fn request_mouse_leave_tracking(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    // SAFETY: Standard Win32 mouse-leave tracking registration on our own HWND.
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

/// Move a topmost non-activating overlay window to `(x, y)` without resizing or stealing focus.
pub(crate) fn move_topmost_window_noactivate(hwnd: HWND, x: i32, y: i32) {
    // SAFETY: Repositions our own topmost popup HWND without activating it.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
        );
    }
}

/// Create a ClearType GDI logical font (`CreateFontW`). Caller owns and must `DeleteObject`.
pub(crate) fn create_gdi_font(px_height: i32, weight: i32, face: &str) -> HFONT {
    let face_w = to_wide_z(face);
    // SAFETY: Standard Win32 `CreateFontW`; caller deletes the returned `HFONT`.
    unsafe {
        CreateFontW(
            -px_height.abs().max(8),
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
            (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
            PCWSTR(face_w.as_ptr()),
        )
    }
}

/// Draw a filled rectangular GDI button with a 1px border and centered single-line label.
pub(crate) fn draw_filled_button(
    dc: HDC,
    rect: RECT,
    fill: COLORREF,
    border: COLORREF,
    text_col: COLORREF,
    font: HFONT,
    label: &str,
) {
    // SAFETY: Paints filled button rect, 1px frame, and centered label inside a valid memory DC.
    unsafe {
        let b_fill = CreateSolidBrush(fill);
        let b_border = CreateSolidBrush(border);
        FillRect(dc, &rect, b_fill);
        FrameRect(dc, &rect, b_border);
        let _ = DeleteObject(b_fill.into());
        let _ = DeleteObject(b_border.into());

        let old = SelectObject(dc, font.into());
        SetTextColor(dc, text_col);
        let mut txt = to_wide_slice(label);
        let mut tr = rect;
        DrawTextW(
            dc,
            &mut txt,
            &mut tr,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(dc, old);
    }
}

/// Register a Win32 window class and create a topmost, non-activating, DirectComposition-ready
/// (`WS_EX_NOREDIRECTIONBITMAP`) popup window with optional additional extended window styles.
///
/// # Safety
/// `wnd_proc` must be a valid Win32 window procedure for the created window class.
pub(crate) unsafe fn create_dcomp_popup_window_with_ex(
    class_name: &str,
    title: &str,
    wnd_proc: WNDPROC,
    width: i32,
    height: i32,
    extra_ex_style: WINDOW_EX_STYLE,
) -> windows_core::Result<HWND> {
    let class_w = to_wide_z(class_name);
    let title_w = to_wide_z(title);
    // SAFETY: Caller guarantees `wnd_proc` is valid; buffers live across registration and creation.
    unsafe {
        let hinstance = GetModuleHandleW(None).ok().map(Into::into);
        let wc = WNDCLASSW {
            lpfnWndProc: wnd_proc,
            hInstance: hinstance.unwrap_or_default(),
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let ex_style = WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE
            | WS_EX_NOREDIRECTIONBITMAP
            | extra_ex_style;
        let hwnd = CreateWindowExW(
            ex_style,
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
        )?;
        disable_dwm_transitions(hwnd);
        Ok(hwnd)
    }
}

/// Register a Win32 window class and create a topmost, non-activating, DirectComposition-ready
/// (`WS_EX_NOREDIRECTIONBITMAP`) popup window.
///
/// # Safety
/// `wnd_proc` must be a valid Win32 window procedure for the created window class.
pub(crate) unsafe fn create_dcomp_popup_window(
    class_name: &str,
    title: &str,
    wnd_proc: WNDPROC,
    width: i32,
    height: i32,
) -> windows_core::Result<HWND> {
    // SAFETY: Forwarded to `create_dcomp_popup_window_with_ex`.
    unsafe {
        create_dcomp_popup_window_with_ex(
            class_name,
            title,
            wnd_proc,
            width,
            height,
            WINDOW_EX_STYLE::default(),
        )
    }
}

/// Shared lifecycle guard for a dedicated Win32 message-loop thread (`PostMessageW` + quit & join).
pub(crate) struct WindowThreadGuard {
    hwnd: Arc<Mutex<Option<isize>>>,
    join: Option<JoinHandle<()>>,
    quit_msg: u32,
}

impl WindowThreadGuard {
    pub(crate) fn new(
        hwnd: Arc<Mutex<Option<isize>>>,
        join: JoinHandle<()>,
        quit_msg: u32,
    ) -> Self {
        Self {
            hwnd,
            join: Some(join),
            quit_msg,
        }
    }

    pub(crate) fn post(&self, msg: u32) {
        if let Some(raw) = *self
            .hwnd
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
        {
            // SAFETY: Posts a custom `WM_APP` control message to our own live Win32 HWND.
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub(crate) fn stop(&mut self) {
        self.post(self.quit_msg);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for WindowThreadGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

/// RAII 32-bit top-down GDI memory DC + DIBSection (`biHeight: -h`) for GDI + AA software canvas
/// rendering into DirectComposition or offscreen video exports.
pub(crate) struct TopDownDib {
    dc: HDC,
    bmp: HBITMAP,
    old_bmp: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
}

impl TopDownDib {
    pub(crate) fn new(width: i32, height: i32) -> Option<Self> {
        let w = width.max(1);
        let h = height.max(1);
        // SAFETY: Creates a memory DC and top-down 32-bit BGRA DIBSection owned exclusively by
        // `Self` and released deterministically on `Drop`.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
            let Ok(bmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0)
            else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits_ptr.is_null() {
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(dc);
                return None;
            }
            let old_bmp = SelectObject(dc, bmp.into());
            Some(Self {
                dc,
                bmp,
                old_bmp,
                bits: bits_ptr.cast::<u8>(),
                width: w,
                height: h,
            })
        }
    }

    pub(crate) fn dc(&self) -> HDC {
        self.dc
    }

    pub(crate) fn width(&self) -> i32 {
        self.width
    }

    pub(crate) fn height(&self) -> i32 {
        self.height
    }

    /// Flush queued GDI calls and view the top-down 32-bit BGRA pixel buffer.
    pub(crate) fn flush_and_pixels(&self) -> &[u8] {
        // SAFETY: `GdiFlush` commits all pending GDI draws before reading `self.bits`, which spans
        // exactly `width * height * 4` bytes while `self.bmp` is alive.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts(
                self.bits as *const u8,
                (self.width as usize) * (self.height as usize) * 4,
            )
        }
    }

    /// Flush queued GDI calls and mutably access the top-down 32-bit BGRA pixel buffer for
    /// software icon/logo/AA compositing prior to DirectComposition presentation.
    pub(crate) fn flush_and_pixels_mut(&mut self) -> &mut [u8] {
        // SAFETY: `GdiFlush` commits all pending GDI draws before writing `self.bits`, which is
        // uniquely owned by `&mut self` and spans `width * height * 4` bytes.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(
                self.bits,
                (self.width as usize) * (self.height as usize) * 4,
            )
        }
    }
}

impl Drop for TopDownDib {
    fn drop(&mut self) {
        // SAFETY: Deselects and destroys the DIBSection and memory DC created in `Self::new`.
        unsafe {
            SelectObject(self.dc, self.old_bmp);
            let _ = DeleteObject(self.bmp.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

/// Reusable offscreen [`TopDownDib`] slot that preserves GDI handles while an overlay is visible
/// (recreating only when `(width, height)` changes) and frees 100% of backing memory on [`Self::release`].
#[derive(Default)]
pub(crate) struct DibCache {
    dib: Option<TopDownDib>,
}

impl DibCache {
    /// Return a mutable reference to a cached [`TopDownDib`] matching `(width, height)`, recreating
    /// only when empty or resized.
    pub(crate) fn ensure(&mut self, width: i32, height: i32) -> Option<&mut TopDownDib> {
        let w = width.max(1);
        let h = height.max(1);
        let needs_alloc = self
            .dib
            .as_ref()
            .is_none_or(|d| d.width() != w || d.height() != h);
        if needs_alloc {
            self.dib = None;
            self.dib = TopDownDib::new(w, h);
        }
        self.dib.as_mut()
    }

    /// Release the cached GDI memory DC and DIBSection immediately (`0 B` idle RAM when hidden).
    pub(crate) fn release(&mut self) {
        self.dib = None;
    }

    #[cfg(test)]
    pub(crate) fn is_allocated(&self) -> bool {
        self.dib.is_some()
    }

    #[cfg(test)]
    pub(crate) fn size(&self) -> Option<(i32, i32)> {
        self.dib.as_ref().map(|d| (d.width(), d.height()))
    }
}

/// RAII `WM_PAINT` session pairing `BeginPaint`/`EndPaint` with client geometry for cached-DIB
/// DirectComposition overlays.
pub(crate) struct BeginPaintGuard {
    hwnd: HWND,
    ps: PAINTSTRUCT,
    width: i32,
    height: i32,
}

impl BeginPaintGuard {
    pub(crate) fn begin(hwnd: HWND) -> Self {
        let mut ps = PAINTSTRUCT::default();
        // SAFETY: Always paired with `EndPaint` in `Drop`.
        unsafe {
            let _hdc = BeginPaint(hwnd, &mut ps);
            let mut client_rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut client_rect);
            let width = (client_rect.right - client_rect.left).max(1);
            let height = (client_rect.bottom - client_rect.top).max(1);
            Self {
                hwnd,
                ps,
                width,
                height,
            }
        }
    }

    pub(crate) fn width(&self) -> i32 {
        self.width
    }

    pub(crate) fn height(&self) -> i32 {
        self.height
    }
}

impl Drop for BeginPaintGuard {
    fn drop(&mut self) {
        // SAFETY: Balances `BeginPaint` called in `Self::begin`.
        unsafe {
            let _ = EndPaint(self.hwnd, &self.ps);
        }
    }
}

/// Passive, zero-injection check returning `true` iff `hwnd` belongs to the Valorant game client.
/// Uses strictly `GetWindowThreadProcessId` + `PROCESS_QUERY_LIMITED_INFORMATION` (zero VM access).
#[must_use]
pub(crate) fn is_valorant_window(hwnd: HWND) -> bool {
    // SAFETY: Standard read-only Win32 process image-path query (zero VM access).
    unsafe {
        if hwnd.0.is_null() {
            return false;
        }
        let mut pid = 0_u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return false;
        }
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0_u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let exe = path
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        exe == "valorant-win64-shipping.exe" || exe == "valorant.exe"
    }
}

/// Passive, zero-injection check returning `true` iff Valorant currently owns the foreground window.
#[must_use]
pub(crate) fn is_valorant_foreground() -> bool {
    // SAFETY: Standard read-only Win32 foreground window query.
    is_valorant_window(unsafe { GetForegroundWindow() })
}

/// Opt out of Windows 11 background timer-resolution throttling
/// (`PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`) so the system-tray recorder daemon and
/// clip player keep sub-millisecond timer pacing even while a fullscreen game owns the foreground.
pub(crate) fn disable_background_timer_throttling() {
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: Standard Win32 process power-throttling opt-out on our own process handle;
    // safely ignored on Windows 10 builds that do not implement this control flag.
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const state).cast(),
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

/// Raise the current thread's Win32 scheduling priority to `ABOVE_NORMAL` so 120–160 FPS video
/// encoding is not starved when a game saturates CPU cores.
pub(crate) fn elevate_current_thread_priority() {
    // SAFETY: Raises only our own current thread's scheduling priority one step.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
}

/// Reusable Windows 10/11 high-resolution waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`)
/// for sub-millisecond pacing (120–240 FPS playback without 15.6 ms timer quantization).
pub(crate) struct HighResWaitableTimer {
    handle: Option<HANDLE>,
}

impl HighResWaitableTimer {
    #[must_use]
    pub(crate) fn new() -> Self {
        // SAFETY: Creates an unnamed anonymous high-resolution waitable timer owned by `self`.
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok()
        .filter(|h| !h.is_invalid() && !h.0.is_null());
        Self { handle }
    }

    /// Sleep accurately for `duration` using the high-resolution waitable timer when available.
    pub(crate) fn sleep(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        if let Some(handle) = self.handle {
            // Negative value specifies a relative due time in 100-nanosecond intervals.
            let hns = (duration.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64;
            let due_time = -hns;
            // SAFETY: Valid owned waitable timer handle and stack `i64` due-time pointer.
            if unsafe { SetWaitableTimer(handle, &due_time, 0, None, None, false) }.is_ok() {
                unsafe {
                    let _ = WaitForSingleObject(handle, INFINITE);
                }
                return;
            }
        }
        std::thread::sleep(duration);
    }
}

impl Drop for HighResWaitableTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            // SAFETY: Closes the timer handle created in `HighResWaitableTimer::new`.
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dib_cache_reuses_same_size_recreates_on_resize_and_frees_on_release() {
        let mut cache = DibCache::default();
        assert!(!cache.is_allocated());

        let (dc1, ptr1) = {
            let d = cache.ensure(340, 620).expect("alloc initial DIB");
            (d.dc(), d.flush_and_pixels().as_ptr())
        };
        assert_eq!(cache.size(), Some((340, 620)));

        // Identical dimensions must reuse the exact same DC and backing pixel buffer.
        let (dc2, ptr2) = {
            let d = cache.ensure(340, 620).expect("reuse DIB");
            (d.dc(), d.flush_and_pixels().as_ptr())
        };
        assert_eq!(dc1, dc2);
        assert_eq!(ptr1, ptr2);

        // Resizing (e.g. DPI change or banner added) recreates cleanly at the new dimensions.
        let d3 = cache.ensure(510, 930).expect("resize DIB");
        assert_eq!((d3.width(), d3.height()), (510, 930));
        assert_eq!(cache.size(), Some((510, 930)));

        // Release frees the DIB back to 0 B idle RAM.
        cache.release();
        assert!(!cache.is_allocated());
        assert_eq!(cache.size(), None);
    }

    const fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn foreground_fullscreen_surface_rejects_desktop_and_maximized_apps_but_matches_games() {
        let mon = rect(0, 0, 1920, 1080);

        // Maximized desktop app (taskbar visible) while an FSE game is minimized in background.
        assert!(!is_foreground_fullscreen_surface(
            rect(-8, -8, 1928, 1040),
            mon,
            WS_CAPTION.0 | WS_MAXIMIZE.0,
            "Chrome_WidgetWin_1",
            true,
            false,
            false,
        ));

        // Maximized desktop app even with auto-hide taskbar covering full monitor height.
        assert!(!is_foreground_fullscreen_surface(
            rect(-8, -8, 1928, 1088),
            mon,
            WS_CAPTION.0 | WS_MAXIMIZE.0,
            "Chrome_WidgetWin_1",
            true,
            false,
            false,
        ));

        // Desktop shell and taskbar never count as an exclusive D3D game.
        assert!(!is_foreground_fullscreen_surface(
            mon, mon, 0, "Progman", true, false, false,
        ));
        assert!(!is_foreground_fullscreen_surface(
            mon,
            mon,
            0,
            "Shell_TrayWnd",
            true,
            false,
            false,
        ));

        // Minimized game or own Wisp window never suppresses the HUD.
        assert!(!is_foreground_fullscreen_surface(
            mon,
            mon,
            0,
            "VALORANTUnrealWindow",
            true,
            true,
            false,
        ));
        assert!(!is_foreground_fullscreen_surface(
            mon,
            mon,
            0,
            "WispAppWindow",
            true,
            false,
            true,
        ));

        // Active foreground borderless/FSE game covering full monitor matches cleanly.
        assert!(is_foreground_fullscreen_surface(
            mon,
            mon,
            0x1400_0000,
            "VALORANTUnrealWindow",
            true,
            false,
            false,
        ));
    }
}
