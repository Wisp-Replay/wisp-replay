//! Windows per-user auto-start registration via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//! (requires zero administrator privileges).

use tracing::warn;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegSetValueExW,
};
use windows_core::PCWSTR;

use crate::win32_util::to_wide_z;

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "Wisp";
const LEGACY_VALUE_NAME: &str = "ClippingVidApp";

/// Synchronize Windows sign-in auto-start (`--minimized`) with `enabled`.
pub fn sync_windows_startup(enabled: bool) {
    let subkey_w = to_wide_z(RUN_SUBKEY);
    let value_w = to_wide_z(VALUE_NAME);
    let mut hkey = HKEY::default();

    // SAFETY: Opens/creates the standard per-user `HKCU\...\Run` registry key.
    let open_res = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if open_res.is_err() {
        warn!(error = ?open_res, "failed to open HKCU Run registry key");
        return;
    }

    // Always clean up legacy `ClippingVidApp` startup entry if present after the Wisp rebrand.
    let legacy_w = to_wide_z(LEGACY_VALUE_NAME);
    // SAFETY: Deleting an optional legacy value on our open `HKCU\...\Run` key is safe.
    unsafe {
        let _ = RegDeleteValueW(hkey, PCWSTR(legacy_w.as_ptr()));
    }

    if enabled {
        if let Ok(exe) = std::env::current_exe() {
            let cmd = format!("\"{}\" --minimized", exe.display());
            let cmd_w = to_wide_z(&cmd);
            // SAFETY: Byte view of NUL-terminated UTF-16 string passed to `RegSetValueExW`.
            let bytes =
                unsafe { std::slice::from_raw_parts(cmd_w.as_ptr().cast::<u8>(), cmd_w.len() * 2) };
            let res = unsafe {
                RegSetValueExW(hkey, PCWSTR(value_w.as_ptr()), Some(0), REG_SZ, Some(bytes))
            };
            if res.is_err() {
                warn!(error = ?res, "failed to register Windows startup value");
            }
        }
    } else {
        // SAFETY: Deletes our startup entry if present (ignoring not-found errors).
        unsafe {
            let _ = RegDeleteValueW(hkey, PCWSTR(value_w.as_ptr()));
        }
    }

    // SAFETY: Balances `RegCreateKeyExW`.
    unsafe {
        let _ = RegCloseKey(hkey);
    }
}
