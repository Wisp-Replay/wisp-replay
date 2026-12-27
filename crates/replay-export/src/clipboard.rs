//! Native Windows `CF_HDROP` clipboard writer so users can immediately `Ctrl+V` an MP4 file
//! straight into Discord, Slack, Explorer, or any shell drop target.
//!
//! Safety & Win32 invariants:
//! - Always owns a real `HWND` (hidden `HWND_MESSAGE` window created on the calling thread) before
//!   `OpenClipboard` + `EmptyClipboard` so `SetClipboardData` never fails due to a NULL owner.
//! - Places **only** `CF_HDROP` + `Preferred DropEffect` (`DROPEFFECT_COPY`) — never `CF_UNICODETEXT`
//!   so chat apps paste the video attachment instead of a file path string.
//! - Converts `\\?\UNC\` -> `\\` and strips `\\?\` when `< 260` chars so Electron/Discord accepts it.
//! - Frees `HGLOBAL` allocations ONLY on error; Windows owns them after `SetClipboardData` succeeds.

use std::ffi::OsStr;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, POINT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::Shell::DROPFILES;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
};
use windows_core::PCWSTR;

/// Shell `DROPEFFECT_COPY` constant (`1`).
const DROPEFFECT_COPY: u32 = 1;

/// Normalize a Win32 filesystem path for `CF_HDROP`:
/// - Resolves to an absolute path when possible.
/// - Converts `\\?\UNC\server\share\...` to `\\server\share\...`.
/// - Strips the `\\?\` verbatim prefix ONLY for drive-letter paths (`\\?\C:\...`) when the
///   resulting path fits in `MAX_PATH` (`< 260` UTF-16 code units), preserving volume GUID paths
///   (`\\?\Volume{...}`).
#[must_use]
pub fn normalize_hdrop_path(path: &Path) -> PathBuf {
    let abs = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    if let Some(unc_tail) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{unc_tail}"));
    }
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        let bytes = stripped.as_bytes();
        let is_drive_path = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/');
        if is_drive_path && stripped.encode_utf16().count() < 260 {
            return PathBuf::from(stripped);
        }
    }
    abs
}

fn build_hdrop_payload_already_normalized(paths: &[&Path]) -> Result<Vec<u8>, String> {
    if paths.is_empty() {
        return Err("CF_HDROP requires at least one file path".into());
    }
    let mut wide_chars: Vec<u16> = Vec::new();
    for p in paths {
        let os: &OsStr = p.as_os_str();
        if os.is_empty() {
            return Err("CF_HDROP path cannot be empty".into());
        }
        wide_chars.extend(os.encode_wide());
        wide_chars.push(0); // path terminator
    }
    wide_chars.push(0); // double-NUL list terminator

    let header = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: false.into(),
        fWide: true.into(),
    };

    let mut out = Vec::with_capacity(size_of::<DROPFILES>() + wide_chars.len() * 2);
    // SAFETY: `DROPFILES` is a plain-old-data C struct with no padding invariants violated by reading bytes.
    let hdr_bytes = unsafe {
        std::slice::from_raw_parts(
            (&header as *const DROPFILES).cast::<u8>(),
            size_of::<DROPFILES>(),
        )
    };
    out.extend_from_slice(hdr_bytes);
    for u in wide_chars {
        out.extend_from_slice(&u.to_le_bytes());
    }
    Ok(out)
}

/// Place `path` onto the Windows clipboard as `CF_HDROP` (+ `Preferred DropEffect = COPY`) so the
/// user can immediately press `Ctrl+V` in Discord to upload the MP4.
pub fn copy_file_to_clipboard_hdrop(path: &Path) -> Result<PathBuf, String> {
    if !path.is_file() {
        return Err(format!("Clip file does not exist: {}", path.display()));
    }
    let normalized = normalize_hdrop_path(path);
    let payload = build_hdrop_payload_already_normalized(&[normalized.as_path()])?;

    let owner = MessageOnlyOwner::create()?;
    let _clip = open_clipboard_with_retry(owner.hwnd)?;

    unsafe { EmptyClipboard() }.map_err(|e| format!("EmptyClipboard failed: {e}"))?;

    // 1. Place `CF_HDROP` payload onto clipboard (Windows owns `hmem` once SetClipboardData succeeds).
    set_clipboard_global_bytes(u32::from(CF_HDROP.0), &payload)?;

    // 2. Also advertise `Preferred DropEffect = DROPEFFECT_COPY` (standard Explorer copy semantics).
    let pref_wide: Vec<u16> = "Preferred DropEffect"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let pref_fmt = unsafe { RegisterClipboardFormatW(PCWSTR(pref_wide.as_ptr())) };
    if pref_fmt != 0 {
        let _ = set_clipboard_global_bytes(pref_fmt, &DROPEFFECT_COPY.to_le_bytes());
    }

    Ok(normalized)
}

fn set_clipboard_global_bytes(format: u32, bytes: &[u8]) -> Result<(), String> {
    let hmem: HGLOBAL = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len()) }
        .map_err(|e| format!("GlobalAlloc({} bytes) failed: {e}", bytes.len()))?;
    let ptr = unsafe { GlobalLock(hmem) };
    if ptr.is_null() {
        unsafe {
            let _ = GlobalFree(Some(hmem));
        }
        return Err("GlobalLock returned null".into());
    }
    // SAFETY: `hmem` has at least `bytes.len()` writable bytes and is locked.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(hmem);
    }

    // SAFETY: Clipboard is currently open on this thread and `hmem` is unlocked.
    if let Err(err) = unsafe { SetClipboardData(format, Some(HANDLE(hmem.0))) } {
        unsafe {
            let _ = GlobalFree(Some(hmem));
        }
        return Err(format!("SetClipboardData(format={format}) failed: {err}"));
    }
    // Ownership of `hmem` now belongs to Windows; do NOT call `GlobalFree`.
    Ok(())
}

struct MessageOnlyOwner {
    hwnd: HWND,
}

impl MessageOnlyOwner {
    fn create() -> Result<Self, String> {
        let class_wide: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        let hinst = unsafe { GetModuleHandleW(None) }.ok();
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_wide.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                hinst.map(Into::into),
                None,
            )
        }
        .map_err(|e| format!("CreateWindowExW(HWND_MESSAGE) failed: {e}"))?;
        Ok(Self { hwnd })
    }
}

impl Drop for MessageOnlyOwner {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

fn open_clipboard_with_retry(owner: HWND) -> Result<ClipboardGuard, String> {
    let mut last_err = None;
    for attempt in 0..10_u32 {
        match unsafe { OpenClipboard(Some(owner)) } {
            Ok(()) => return Ok(ClipboardGuard),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < 10 {
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
        }
    }
    Err(format!(
        "Windows clipboard is busy (OpenClipboard failed after retries): {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unknown".into())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_verbatim_and_unc_prefixes_cleanly() {
        assert_eq!(
            normalize_hdrop_path(Path::new(r"\\?\C:\Users\Test\Videos\clip.mp4")),
            PathBuf::from(r"C:\Users\Test\Videos\clip.mp4")
        );
        assert_eq!(
            normalize_hdrop_path(Path::new(r"\\?\UNC\nas\clips\ace.mp4")),
            PathBuf::from(r"\\nas\clips\ace.mp4")
        );
        let long_path = format!(r"\\?\C:\{}\clip.mp4", "a".repeat(260));
        assert_eq!(
            normalize_hdrop_path(Path::new(&long_path)),
            PathBuf::from(&long_path)
        );
        let vol_guid = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\clip.mp4";
        assert_eq!(
            normalize_hdrop_path(Path::new(vol_guid)),
            PathBuf::from(vol_guid)
        );
    }

    #[test]
    fn builds_valid_utf16_double_nul_dropfiles_payload() {
        let p = Path::new(r"C:\Clips\valorant_ace.mp4");
        let norm = normalize_hdrop_path(p);
        let buf = build_hdrop_payload_already_normalized(&[norm.as_path()])
            .expect("build_hdrop_payload_already_normalized");
        let hdr_sz = size_of::<DROPFILES>();
        assert!(buf.len() > hdr_sz + 4);
        let p_files = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
        assert_eq!(p_files, hdr_sz);
        let f_wide = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        assert_eq!(f_wide, 1);

        let u16s: Vec<u16> = buf[hdr_sz..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(u16s[u16s.len() - 2], 0);
        assert_eq!(u16s[u16s.len() - 1], 0);
        let decoded = String::from_utf16_lossy(&u16s[..u16s.len() - 2]);
        assert!(decoded.ends_with(r"Clips\valorant_ace.mp4"));
    }
}
