//! Single-instance Win32 guard so launching `wisp.exe` a second time brings the
//! existing running instance's window to the foreground instead of colliding on hotkeys.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LPARAM, WPARAM,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, FindWindowW, HWND_BROADCAST, PostMessageW,
    RegisterWindowMessageW,
};
use windows_core::PCWSTR;

const MUTEX_NAME: &str = "Local\\WispSingleInstanceMutex";
const SHOW_UI_MSG_NAME: &str = "WispShowExistingUI";
const GRACEFUL_EXIT_MSG_NAME: &str = "WispRequestGracefulExit";
pub const TRAY_WINDOW_CLASS: &str = "WispTrayClass";
pub const TRAY_WINDOW_TITLE: &str = "Wisp Tray";

/// Returns the system-wide registered Win32 message ID used to wake an existing instance's UI.
#[must_use]
pub fn show_ui_window_message() -> u32 {
    let wide: Vec<u16> = OsStr::new(SHOW_UI_MSG_NAME)
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: Standard Win32 `RegisterWindowMessageW` with NUL-terminated UTF-16 string.
    unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) }
}

/// Returns the system-wide registered Win32 message ID used by `Wisp-Setup` and `wisp --uninstall`
/// to ask a running Wisp daemon to shut down cleanly (finalizing any active recording first).
#[must_use]
pub fn graceful_exit_window_message() -> u32 {
    let wide: Vec<u16> = OsStr::new(GRACEFUL_EXIT_MSG_NAME)
        .encode_wide()
        .chain(Some(0))
        .collect();
    // SAFETY: Standard Win32 `RegisterWindowMessageW` with NUL-terminated UTF-16 string.
    unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) }
}

/// RAII handle holding the single-instance Win32 mutex for the lifetime of the GUI process.
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl SingleInstanceGuard {
    /// Attempt to claim single-instance ownership. Returns `None` if another instance is already
    /// running (and wakes that instance so its Settings UI pops straight to the foreground).
    pub fn acquire_or_wake_existing() -> Option<Self> {
        let wide: Vec<u16> = OsStr::new(MUTEX_NAME)
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: Standard Win32 named mutex creation in the user's `Local\` session namespace.
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(wide.as_ptr())) }.ok()?;
        let already = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        if already {
            unsafe {
                let _ = CloseHandle(handle);
            }
            let msg = show_ui_window_message();
            if msg != 0 {
                let class_w: Vec<u16> = OsStr::new(TRAY_WINDOW_CLASS)
                    .encode_wide()
                    .chain(Some(0))
                    .collect();
                let title_w: Vec<u16> = OsStr::new(TRAY_WINDOW_TITLE)
                    .encode_wide()
                    .chain(Some(0))
                    .collect();
                // SAFETY: Transfer foreground activation rights from this newly launched process
                // to the existing instance, then deliver our wakeup message directly to its tray
                // window (falling back to `HWND_BROADCAST` if the tray window is still initializing).
                unsafe {
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    let target = FindWindowW(PCWSTR(class_w.as_ptr()), PCWSTR(title_w.as_ptr()))
                        .unwrap_or(HWND_BROADCAST);
                    let _ = PostMessageW(Some(target), msg, WPARAM(0), LPARAM(0));
                }
            }
            return None;
        }
        Some(Self { handle })
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: Releases our named mutex handle cleanly on exit.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}
