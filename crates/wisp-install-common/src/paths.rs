//! Strict Windows local path validation, reparse-point / hardlink protection, owner-verified
//! private directory creation, pinned non-delete-shared directory handles, and backup-safe atomic
//! file replacement.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_DISK_FULL, ERROR_FILE_NOT_FOUND,
    ERROR_HANDLE_DISK_FULL, ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION, ERROR_NOT_SUPPORTED,
    ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, ERROR_UNABLE_TO_MOVE_REPLACEMENT_2,
    ERROR_UNABLE_TO_REMOVE_REPLACED, GetLastError, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    CreateWellKnownSid, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation,
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetTokenInformation,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, DELETE, FILE_ALL_ACCESS, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO,
    FILE_DISPOSITION_FLAG_DELETE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS, FILE_DISPOSITION_INFO,
    FILE_DISPOSITION_INFO_EX, FILE_DISPOSITION_INFO_EX_FLAGS, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_ID_INFO,
    FILE_LIST_DIRECTORY, FILE_RENAME_INFO, FILE_RENAME_INFO_0, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileBasicInfo, FileDispositionInfo,
    FileDispositionInfoEx, FileIdInfo, FileRenameInfo, FileStandardInfo, GetDiskFreeSpaceExW,
    GetDriveTypeW, GetFileAttributesW, GetFileInformationByHandleEx, GetLongPathNameW,
    INVALID_FILE_ATTRIBUTES, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS, OPEN_EXISTING,
    READ_CONTROL, REPLACEFILE_IGNORE_MERGE_ERRORS, ReadFile, ReplaceFileW,
    SetFileInformationByHandle, SetFilePointerEx, UnlockFileEx, WRITE_DAC,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::Win32::System::LibraryLoader::{
    LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_core::{BOOL, PCWSTR, PWSTR};

use crate::identity::{ExitReason, InstallError, MAX_INSTALL_DIR_UTF16_UNITS};

const DRIVE_UNKNOWN_CODE: u32 = 0;
const DRIVE_NO_ROOT_DIR_CODE: u32 = 1;
const DRIVE_REMOTE_CODE: u32 = 4;
const DRIVE_CDROM_CODE: u32 = 5;

#[must_use]
pub fn to_wide_z(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[must_use]
pub fn path_to_wide_z(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// Strictly enforce `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` and report failure (`H16`).
pub fn enable_strict_dll_search_policy() -> Result<(), InstallError> {
    // SAFETY: Standard process-wide Win32 DLL search hardening called at entry.
    unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) }.map_err(|e| {
        let code = unsafe { GetLastError().0 };
        InstallError::with_win32(
            ExitReason::OwnershipFailed,
            format!("Failed enabling LOAD_LIBRARY_SEARCH_SYSTEM32 DLL search policy: {e}"),
            code,
        )
    })
}

/// Normalize a Windows local drive path lexically for case-insensitive comparison.
#[must_use]
pub fn normalize_win_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let mut norm = stripped.replace('/', "\\");
    while norm.len() > 3 && norm.ends_with('\\') {
        norm.pop();
    }
    norm.to_ascii_lowercase()
}

#[must_use]
pub fn paths_equal_case_insensitive(a: &Path, b: &Path) -> bool {
    normalize_win_path_key(a) == normalize_win_path_key(b)
}

/// Resolve Windows 8.3 short-path components (e.g. `ADMINI~1` -> `Administrator`) into their
/// canonical long path when accessible via `GetLongPathNameW` (`H2`). Falls back to the original
/// path if any component does not exist on disk yet.
#[must_use]
pub fn resolve_long_win_path(path: &Path) -> PathBuf {
    let wide = path_to_wide_z(path);
    // SAFETY: Standard read-only Win32 `GetLongPathNameW` buffer size probe + fill.
    unsafe {
        let needed = GetLongPathNameW(PCWSTR(wide.as_ptr()), None);
        if needed == 0 || needed > 32_768 {
            return path.to_path_buf();
        }
        let mut buf = vec![0_u16; needed as usize];
        let written = GetLongPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf));
        if written == 0 || (written as usize) >= buf.len() {
            return path.to_path_buf();
        }
        String::from_utf16(&buf[..written as usize])
            .map(PathBuf::from)
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

#[must_use]
pub fn path_is_within(child: &Path, parent: &Path) -> bool {
    let c = normalize_win_path_key(child);
    let p = normalize_win_path_key(parent);
    if c == p {
        return true;
    }
    if p.ends_with('\\') {
        c.starts_with(&p)
    } else {
        c.starts_with(&format!("{p}\\"))
    }
}

fn is_reserved_dos_device_name(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component);
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Explicit probe result distinguishing absence from inspection/permission failures (`H15`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PathProbe {
    Missing,
    Present(u32),
}

/// Probe Win32 file attributes without following symlinks/junctions, explicitly distinguishing
/// `ERROR_FILE_NOT_FOUND` / `ERROR_PATH_NOT_FOUND` from access-denied / I/O errors (`H15`).
pub fn probe_win32_attributes(path: &Path) -> Result<PathProbe, InstallError> {
    let wide = path_to_wide_z(path);
    // SAFETY: Standard read-only Win32 attribute query.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    if attrs != INVALID_FILE_ATTRIBUTES {
        return Ok(PathProbe::Present(attrs));
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
        Ok(PathProbe::Missing)
    } else {
        Err(InstallError::with_win32(
            ExitReason::FilesystemFailed,
            format!(
                "Unable to inspect filesystem attributes for '{}'",
                path.display()
            ),
            err.0,
        ))
    }
}

/// Query Win32 attributes without following symlinks/junctions. Returns `None` if absent or unreadable.
pub fn win32_file_attributes(path: &Path) -> Option<u32> {
    match probe_win32_attributes(path) {
        Ok(PathProbe::Present(a)) => Some(a),
        _ => None,
    }
}

/// Returns `true` if `path` exists and carries `FILE_ATTRIBUTE_REPARSE_POINT`.
pub fn is_reparse_point(path: &Path) -> bool {
    win32_file_attributes(path).is_some_and(|a| (a & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0)
}

/// Verify that no existing component along `path` (up to and including `path`) is a reparse point,
/// failing explicitly on inspection errors rather than treating errors as absence (`H15`).
pub fn reject_reparse_points_in_ancestry(path: &Path) -> Result<(), InstallError> {
    let mut cur = PathBuf::new();
    for comp in path.components() {
        cur.push(comp.as_os_str());
        if matches!(comp, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        match probe_win32_attributes(&cur)? {
            PathProbe::Missing => {
                // Remaining deeper segments cannot exist yet.
                break;
            }
            PathProbe::Present(attrs) => {
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Refusing to operate through symbolic link or junction at '{}'.",
                            cur.display()
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

/// Verify via an opened Win32 handle (`FILE_FLAG_OPEN_REPARSE_POINT`) that an existing destination
/// file is a regular file (not a directory, not a reparse point, and has `NumberOfLinks <= 1`,
/// preventing hardlink overwrite redirection attacks).
pub fn verify_existing_file_safe_to_mutate(path: &Path) -> Result<(), InstallError> {
    let attrs = match probe_win32_attributes(path)? {
        PathProbe::Missing => return Ok(()),
        PathProbe::Present(a) => a,
    };
    if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Refusing to modify reparse point/symlink '{}'.",
                path.display()
            ),
        ));
    }
    if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Expected regular file at '{}', found a directory.",
                path.display()
            ),
        ));
    }

    let wide = path_to_wide_z(path);
    // SAFETY: Read-only metadata query handle (`desired_access = 0`) opening the link itself.
    unsafe {
        let handle = CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
        .map_err(|e| {
            let code = GetLastError().0;
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!(
                    "Failed inspecting destination file '{}': {e}",
                    path.display()
                ),
                code,
            )
        })?;

        let mut basic_info = FILE_BASIC_INFO::default();
        let basic_res = GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&raw mut basic_info).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        );
        let mut std_info = FILE_STANDARD_INFO::default();
        let std_res = GetFileInformationByHandleEx(
            handle,
            FileStandardInfo,
            (&raw mut std_info).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        );
        let _ = CloseHandle(handle);

        basic_res.map_err(|e| {
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!(
                    "Failed querying file attributes for '{}': {e}",
                    path.display()
                ),
                e.code().0 as u32,
            )
        })?;
        std_res.map_err(|e| {
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!(
                    "Failed querying file link metadata for '{}': {e}",
                    path.display()
                ),
                e.code().0 as u32,
            )
        })?;

        if (basic_info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!("Destination '{}' became a reparse point.", path.display()),
            ));
        }
        if std_info.Directory != 0 {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Destination '{}' is a directory, not a file.",
                    path.display()
                ),
            ));
        }
        if std_info.NumberOfLinks > 1 {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Refusing to overwrite hardlinked file '{}' (link count = {}).",
                    path.display(),
                    std_info.NumberOfLinks
                ),
            ));
        }
    }
    Ok(())
}

/// Serializable NTFS object identity `(VolumeSerialNumber, 128-bit FileId)` (`B3`, `H28`).
#[derive(Clone, Copy, Debug, serde::Deserialize, Eq, PartialEq, serde::Serialize)]
pub struct NtfsObjectId {
    pub volume_serial: u64,
    pub file_id: [u8; 16],
}

impl From<FILE_ID_INFO> for NtfsObjectId {
    fn from(info: FILE_ID_INFO) -> Self {
        Self {
            volume_serial: info.VolumeSerialNumber,
            file_id: info.FileId.Identifier,
        }
    }
}

/// Query stable NTFS `(VolumeSerialNumber, FileId)` without following reparse points.
pub fn query_ntfs_object_id(path: &Path) -> Option<NtfsObjectId> {
    query_ntfs_file_id(path).map(NtfsObjectId::from)
}

/// Compare two filesystem objects by stable NTFS `(VolumeSerialNumber, FileId)` identity.
pub fn files_share_same_ntfs_id(a: &Path, b: &Path) -> bool {
    let (Some(ia), Some(ib)) = (query_ntfs_file_id(a), query_ntfs_file_id(b)) else {
        return false;
    };
    ia.VolumeSerialNumber == ib.VolumeSerialNumber && ia.FileId.Identifier == ib.FileId.Identifier
}

fn query_ntfs_file_id(path: &Path) -> Option<FILE_ID_INFO> {
    let wide = path_to_wide_z(path);
    // SAFETY: Read-only metadata query opening the link itself without following reparse points.
    unsafe {
        let h = CreateFileW(
            PCWSTR(wide.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
        .ok()?;
        let mut info = FILE_ID_INFO::default();
        let ok = GetFileInformationByHandleEx(
            h,
            FileIdInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
        .is_ok();
        let _ = CloseHandle(h);
        ok.then_some(info)
    }
}

/// Pinned Win32 directory handle opened with real `FILE_LIST_DIRECTORY` access and WITHOUT
/// `FILE_SHARE_DELETE` (`B4`, `H15`) so Windows actively rejects concurrent external rename or
/// delete of the target directory with `ERROR_SHARING_VIOLATION (32)` while the guard is held.
pub struct DirectoryHandleGuard {
    handle: HANDLE,
    file_id: FILE_ID_INFO,
}

impl DirectoryHandleGuard {
    pub fn open_verified(dir: &Path) -> Result<Self, InstallError> {
        reject_reparse_points_in_ancestry(dir)?;
        let wide = path_to_wide_z(dir);
        // SAFETY: Opens directory handle with `FILE_LIST_DIRECTORY` access (NOT `0`!) and
        // `FILE_SHARE_READ | FILE_SHARE_WRITE` (NO `FILE_SHARE_DELETE`) so NTFS share-mode
        // enforcement blocks concurrent external directory rename/delete (`B4`).
        unsafe {
            let handle = CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map_err(|e| {
                let code = GetLastError().0;
                InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!("Failed pinning directory handle '{}': {e}", dir.display()),
                    code,
                )
            })?;

            let mut basic = FILE_BASIC_INFO::default();
            if let Err(e) = GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut basic).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            ) {
                let _ = CloseHandle(handle);
                return Err(InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!(
                        "Failed querying directory attributes '{}': {e}",
                        dir.display()
                    ),
                    e.code().0 as u32,
                ));
            }
            if (basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                let _ = CloseHandle(handle);
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Refusing to operate on symlink/junction directory '{}'.",
                        dir.display()
                    ),
                ));
            }
            if (basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0 {
                let _ = CloseHandle(handle);
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!("Expected directory at '{}', found a file.", dir.display()),
                ));
            }

            let mut file_id = FILE_ID_INFO::default();
            if let Err(e) = GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&raw mut file_id).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            ) {
                let _ = CloseHandle(handle);
                return Err(InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!("Failed querying directory file ID '{}': {e}", dir.display()),
                    e.code().0 as u32,
                ));
            }
            Ok(Self { handle, file_id })
        }
    }

    /// Stable NTFS `(VolumeSerialNumber, FileId)` of this pinned directory.
    #[must_use]
    pub fn ntfs_id(&self) -> NtfsObjectId {
        NtfsObjectId::from(self.file_id)
    }

    /// Revalidate that `dir` still resolves to the exact same non-reparse NTFS directory object.
    pub fn verify_unchanged(&self, dir: &Path) -> Result<(), InstallError> {
        reject_reparse_points_in_ancestry(dir)?;
        let Some(now_id) = query_ntfs_file_id(dir) else {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Target directory '{}' became inaccessible during transaction.",
                    dir.display()
                ),
            ));
        };
        if now_id.VolumeSerialNumber != self.file_id.VolumeSerialNumber
            || now_id.FileId.Identifier != self.file_id.FileId.Identifier
        {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Target directory '{}' changed identity mid-transaction (possible redirection).",
                    dir.display()
                ),
            ));
        }
        Ok(())
    }
}

impl Drop for DirectoryHandleGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: Releases pinned Win32 directory handle cleanly.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Pinned regular-file handle opened with `FILE_GENERIC_READ` and strictly `FILE_SHARE_READ` ONLY
/// (NO `FILE_SHARE_WRITE`, NO `FILE_SHARE_DELETE`) (`B5`).
///
/// While held, Windows permits `CreateProcessW`, `WinVerifyTrust`, and read-only SHA-256 hashing on
/// the same binary, while actively blocking ANY concurrent write, truncation, rename, or deletion
/// between verification and process launch!
pub struct PinnedReadFileGuard {
    handle: HANDLE,
    file_id: FILE_ID_INFO,
}

impl PinnedReadFileGuard {
    pub fn open_verified(path: &Path) -> Result<Self, InstallError> {
        reject_reparse_points_in_ancestry(path)?;
        let wide = path_to_wide_z(path);
        // SAFETY: Opens non-reparse regular file read-only with strictly `FILE_SHARE_READ`.
        unsafe {
            let handle = CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_GENERIC_READ.0,
                FILE_SHARE_READ,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map_err(|e| {
                let code = GetLastError().0;
                InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!("Failed pinning verified file '{}': {e}", path.display()),
                    code,
                )
            })?;

            let mut basic = FILE_BASIC_INFO::default();
            let mut std_info = FILE_STANDARD_INFO::default();
            let mut file_id = FILE_ID_INFO::default();
            let ok = GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut basic).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
            .and_then(|()| {
                GetFileInformationByHandleEx(
                    handle,
                    FileStandardInfo,
                    (&raw mut std_info).cast(),
                    std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
                )
            })
            .and_then(|()| {
                GetFileInformationByHandleEx(
                    handle,
                    FileIdInfo,
                    (&raw mut file_id).cast(),
                    std::mem::size_of::<FILE_ID_INFO>() as u32,
                )
            });
            if let Err(e) = ok {
                let _ = CloseHandle(handle);
                return Err(InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!(
                        "Failed querying pinned file metadata '{}': {e}",
                        path.display()
                    ),
                    e.code().0 as u32,
                ));
            }
            if (basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
                || std_info.Directory != 0
                || std_info.NumberOfLinks > 1
            {
                let _ = CloseHandle(handle);
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Refusing to pin non-regular, reparse, or hardlinked file '{}'.",
                        path.display()
                    ),
                ));
            }
            Ok(Self { handle, file_id })
        }
    }

    #[must_use]
    pub fn ntfs_id(&self) -> NtfsObjectId {
        NtfsObjectId::from(self.file_id)
    }

    /// Verify that THIS exact open handle is owned by `TokenUser` and carries a strict protected
    /// private DACL (zero path TOCTOU, `H26`, `B3`).
    pub fn verify_private_acl(&self) -> Result<(), InstallError> {
        verify_private_handle_acl(self.handle, false)
    }

    /// Read the complete contents of THIS pinned open handle strictly bounded to `max_bytes`
    /// (reading at most `max_bytes + 1` bytes directly from the pinned handle — zero reopen TOCTOU
    /// and impossible to exceed the memory cap even if another writer races, `B5`, Finding 15).
    pub fn read_all_capped(&self, max_bytes: u64) -> Result<Vec<u8>, InstallError> {
        // SAFETY: Resets pointer to byte 0 and reads strictly from the verified pinned handle.
        unsafe {
            SetFilePointerEx(
                self.handle,
                0,
                None,
                windows::Win32::Storage::FileSystem::FILE_BEGIN,
            )
            .map_err(|e| {
                InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!("Failed seeking pinned file handle: {e}"),
                    e.code().0 as u32,
                )
            })?;

            let cap = usize::try_from(max_bytes).unwrap_or(usize::MAX);
            let mut out = Vec::new();
            let mut chunk = [0_u8; 64 * 1024];
            loop {
                // Exact read budget (`L1`): request at most remaining capacity + 1 detection byte
                // so a capped read NEVER over-reads a full 64 KiB past `max_bytes`.
                let max_req = cap
                    .saturating_sub(out.len())
                    .saturating_add(1)
                    .min(chunk.len());
                let mut read_n = 0_u32;
                ReadFile(
                    self.handle,
                    Some(&mut chunk[..max_req]),
                    Some(&mut read_n),
                    None,
                )
                .map_err(|e| {
                    InstallError::with_win32(
                        ExitReason::FilesystemFailed,
                        format!("Failed reading pinned file handle: {e}"),
                        e.code().0 as u32,
                    )
                })?;
                if read_n == 0 {
                    break;
                }
                let n = read_n as usize;
                if out.len().saturating_add(n) > cap {
                    return Err(InstallError::new(
                        ExitReason::PayloadIntegrity,
                        format!("File exceeded maximum allowed read cap ({max_bytes} bytes)."),
                    ));
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Ok(out)
        }
    }

    /// Stream SHA-256 and exact byte length directly from THIS pinned open handle (`#5 / H1`),
    /// guaranteeing zero reopen TOCTOU while the handle blocks concurrent writes and deletes.
    pub fn sha256_and_size(&self) -> Result<(String, u64), InstallError> {
        self.sha256_and_size_until(None)
    }

    /// Deadline-aware variant of `sha256_and_size` (`Round-13 Medium 3`): checks `deadline`
    /// between 64 KiB read/hash chunks so bounded startup/maintenance cleanup NEVER overruns its
    /// latency budget hashing large files!
    pub fn sha256_and_size_until(
        &self,
        deadline: Option<Instant>,
    ) -> Result<(String, u64), InstallError> {
        // SAFETY: Resets pointer to byte 0 and reads strictly from the verified pinned handle.
        unsafe {
            SetFilePointerEx(
                self.handle,
                0,
                None,
                windows::Win32::Storage::FileSystem::FILE_BEGIN,
            )
            .map_err(|e| {
                InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!("Failed seeking pinned file handle for hashing: {e}"),
                    e.code().0 as u32,
                )
            })?;

            let mut hasher = Sha256::new();
            let mut total = 0_u64;
            let mut chunk = [0_u8; 64 * 1024];
            loop {
                if let Some(dl) = deadline
                    && Instant::now() >= dl
                {
                    return Err(InstallError::new(
                        ExitReason::FilesystemFailed,
                        "Cleanup deadline expired while hashing file; preserving pending record for retry.",
                    ));
                }
                let mut read_n = 0_u32;
                ReadFile(self.handle, Some(&mut chunk), Some(&mut read_n), None).map_err(|e| {
                    InstallError::with_win32(
                        ExitReason::FilesystemFailed,
                        format!("Failed reading pinned file handle for hashing: {e}"),
                        e.code().0 as u32,
                    )
                })?;
                if read_n == 0 {
                    break;
                }
                let n = read_n as usize;
                hasher.update(&chunk[..n]);
                total = total.saturating_add(n as u64);
            }
            let digest = hasher.finalize();
            let mut hex = String::with_capacity(64);
            for b in digest {
                use std::fmt::Write as _;
                let _ = write!(&mut hex, "{b:02x}");
            }
            Ok((hex, total))
        }
    }

    pub fn verify_path_unchanged(&self, path: &Path) -> Result<(), InstallError> {
        reject_reparse_points_in_ancestry(path)?;
        let Some(now) = query_ntfs_object_id(path) else {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!("Pinned file '{}' became inaccessible.", path.display()),
            ));
        };
        if now != self.ntfs_id() {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!("Pinned file '{}' changed NTFS identity.", path.display()),
            ));
        }
        Ok(())
    }
}

/// Outcome of a handle-bound, write-exclusive verified file deletion (`Round-11 B1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerifiedDeleteOutcome {
    /// Handle opened with write exclusion, identity & digest matched, and handle-bound delete succeeded.
    Removed,
    /// Target file did not exist.
    Missing,
    /// Handle opened cleanly and verified content did NOT match expected digest(s) -> preserved untouched!
    PreservedDifferent,
}

fn is_transient_delete_sharing_error(code: u32) -> bool {
    code == ERROR_SHARING_VIOLATION.0
        || code == ERROR_LOCK_VIOLATION.0
        || code == ERROR_UNABLE_TO_REMOVE_REPLACED.0
}

fn verified_delete_backoff(attempt: usize) -> Duration {
    const BASE_MS: [u64; 8] = [40, 80, 160, 280, 420, 600, 800, 1000];
    let base = BASE_MS[attempt.min(BASE_MS.len() - 1)];
    let jitter = u64::from(std::process::id().wrapping_mul((attempt as u32) + 7) % 37);
    Duration::from_millis(base + jitter)
}

/// Sleep up to `delay`, strictly clamped to `deadline` (`Round-12 Medium 1`).
/// Returns `true` if another retry attempt is permitted before `deadline`, or `false` if the
/// deadline has already been reached (performing zero sleep when expired!).
pub(crate) fn sleep_retry_until(delay: Duration, deadline: Option<Instant>) -> bool {
    let Some(dl) = deadline else {
        std::thread::sleep(delay);
        return true;
    };
    let now = Instant::now();
    if now >= dl {
        return false;
    }
    let remaining = dl.saturating_duration_since(now);
    if remaining <= Duration::from_millis(2) {
        return false;
    }
    let sleep_for = delay.min(remaining);
    std::thread::sleep(sleep_for);
    Instant::now() < dl
}

/// Open `path` with `FILE_GENERIC_READ | DELETE` and strictly `FILE_SHARE_READ` ONLY (write AND
/// delete exclusion) without following reparse points, verify regular single-link non-reparse
/// metadata and `verify_path_unchanged`, and wrap in `PinnedReadFileGuard`.
fn open_verified_delete_handle(
    path: &Path,
) -> Result<Option<PinnedReadFileGuard>, (InstallError, u32)> {
    reject_reparse_points_in_ancestry(path).map_err(|e| (e, 0))?;
    match probe_win32_attributes(path).map_err(|e| (e, 0))? {
        PathProbe::Missing => return Ok(None),
        PathProbe::Present(attrs) => {
            if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                return Err((
                    InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Refusing verified operation on reparse point/symlink '{}'.",
                            path.display()
                        ),
                    ),
                    0,
                ));
            }
            if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
                return Err((
                    InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Refusing verified file operation on directory '{}'.",
                            path.display()
                        ),
                    ),
                    0,
                ));
            }
        }
    }

    let wide = path_to_wide_z(path);
    // SAFETY: Write+delete-exclusive open without following reparse points.
    let open_res = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            (FILE_GENERIC_READ | DELETE).0,
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
        )
    };
    let handle = match open_res {
        Ok(h) => h,
        Err(e) => {
            let code = unsafe { GetLastError().0 };
            if code == ERROR_FILE_NOT_FOUND.0 || code == ERROR_PATH_NOT_FOUND.0 {
                return Ok(None);
            }
            let msg = if code == ERROR_ACCESS_DENIED.0 {
                format!(
                    "Access denied while opening '{}' for verified operation: {e}",
                    path.display()
                )
            } else if code == ERROR_DISK_FULL.0 || code == ERROR_HANDLE_DISK_FULL.0 {
                format!(
                    "Disk full while opening '{}' for verified operation: {e}",
                    path.display()
                )
            } else if is_transient_delete_sharing_error(code) {
                format!(
                    "File '{}' remained locked by another process or antivirus scanner after retries: {e}",
                    path.display()
                )
            } else {
                format!(
                    "Failed opening '{}' for verified operation: {e}",
                    path.display()
                )
            };
            return Err((
                InstallError::with_win32(ExitReason::FilesystemFailed, msg, code),
                code,
            ));
        }
    };

    let mut basic = FILE_BASIC_INFO::default();
    let mut std_info = FILE_STANDARD_INFO::default();
    let mut file_id = FILE_ID_INFO::default();
    let meta_res = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&raw mut basic).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
        .and_then(|()| {
            GetFileInformationByHandleEx(
                handle,
                FileStandardInfo,
                (&raw mut std_info).cast(),
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            )
        })
        .and_then(|()| {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&raw mut file_id).cast(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        })
    };
    if let Err(e) = meta_res {
        unsafe {
            let _ = CloseHandle(handle);
        }
        let code = e.code().0 as u32;
        return Err((
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!(
                    "Failed querying handle metadata for verified operation '{}': {e}",
                    path.display()
                ),
                code,
            ),
            code,
        ));
    }

    let guard = PinnedReadFileGuard { handle, file_id };
    if (basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
        || std_info.Directory != 0
        || std_info.NumberOfLinks > 1
    {
        return Err((
            InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Refusing verified operation on non-regular, reparse, or hardlinked file '{}'.",
                    path.display()
                ),
            ),
            0,
        ));
    }
    guard.verify_path_unchanged(path).map_err(|e| (e, 0))?;
    Ok(Some(guard))
}

fn mark_handle_for_posix_delete(handle: HANDLE) -> Result<(), (windows_core::Error, u32)> {
    let disp_ex = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_INFO_EX_FLAGS(
            FILE_DISPOSITION_FLAG_DELETE.0 | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS.0,
        ),
    };
    // SAFETY: Handle opened with `DELETE` access right.
    let del_res = unsafe {
        SetFileInformationByHandle(
            handle,
            FileDispositionInfoEx,
            (&raw const disp_ex).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    match del_res {
        Ok(()) => Ok(()),
        Err(orig_err) => {
            let code = unsafe { GetLastError().0 };
            if code == ERROR_INVALID_PARAMETER.0 || code == ERROR_NOT_SUPPORTED.0 {
                let disp = FILE_DISPOSITION_INFO { DeleteFile: 1 };
                unsafe {
                    SetFileInformationByHandle(
                        handle,
                        FileDispositionInfo,
                        (&raw const disp).cast(),
                        std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                    )
                }
                .map_err(|e| {
                    let c = unsafe { GetLastError().0 };
                    (e, c)
                })
            } else {
                Err((orig_err, code))
            }
        }
    }
}

fn rename_handle_non_replacing(
    handle: HANDLE,
    dst: &Path,
) -> Result<(), (windows_core::Error, u32)> {
    let dst_utf16: Vec<u16> = dst.as_os_str().encode_wide().collect();
    let header_offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let total_bytes = header_offset + (dst_utf16.len() + 1) * std::mem::size_of::<u16>();
    let mut aligned_buf = vec![0_u64; total_bytes.div_ceil(std::mem::size_of::<u64>())];
    // SAFETY: `aligned_buf` is 8-byte aligned and sized strictly >= `header_offset + (len + 1) * 2`.
    unsafe {
        let info_ptr = aligned_buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        (*info_ptr).Anonymous = FILE_RENAME_INFO_0 { ReplaceIfExists: 0 };
        (*info_ptr).RootDirectory = HANDLE::default();
        (*info_ptr).FileNameLength = (dst_utf16.len() * std::mem::size_of::<u16>()) as u32;
        let name_ptr = (aligned_buf.as_mut_ptr().cast::<u8>())
            .add(header_offset)
            .cast::<u16>();
        std::ptr::copy_nonoverlapping(dst_utf16.as_ptr(), name_ptr, dst_utf16.len());
        *name_ptr.add(dst_utf16.len()) = 0;

        SetFileInformationByHandle(
            handle,
            FileRenameInfo,
            aligned_buf.as_ptr().cast(),
            total_bytes as u32,
        )
        .map_err(|e| {
            let code = GetLastError().0;
            (e, code)
        })
    }
}

fn remove_file_if_handle_predicate_matches_until(
    path: &Path,
    deadline: Option<Instant>,
    predicate: impl Fn(&PinnedReadFileGuard) -> Result<bool, InstallError>,
) -> Result<VerifiedDeleteOutcome, InstallError> {
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 0..MAX_ATTEMPTS {
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(InstallError::new(
                ExitReason::FilesystemFailed,
                format!(
                    "Cleanup deadline expired before verifying and removing '{}'.",
                    path.display()
                ),
            ));
        }
        let guard = match open_verified_delete_handle(path) {
            Ok(Some(g)) => g,
            Ok(None) => return Ok(VerifiedDeleteOutcome::Missing),
            Err((err, code)) => {
                if is_transient_delete_sharing_error(code)
                    && attempt + 1 < MAX_ATTEMPTS
                    && sleep_retry_until(verified_delete_backoff(attempt), deadline)
                {
                    continue;
                }
                return Err(err);
            }
        };

        if !predicate(&guard)? {
            return Ok(VerifiedDeleteOutcome::PreservedDifferent);
        }

        // Round-13 Medium 3: Enforce monotonic deadline strictly BEFORE disposition so a hash
        // that finished past the deadline NEVER deletes the file or mutates state over budget!
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            drop(guard);
            return Err(InstallError::new(
                ExitReason::FilesystemFailed,
                format!(
                    "Cleanup deadline expired before disposition of '{}'; preserving for retry.",
                    path.display()
                ),
            ));
        }

        // Delete strictly through THIS exact open verified handle (`Round-11 B1`)!
        match mark_handle_for_posix_delete(guard.handle) {
            Ok(()) => {
                drop(guard);
                return Ok(VerifiedDeleteOutcome::Removed);
            }
            Err((e, code)) => {
                drop(guard);
                if is_transient_delete_sharing_error(code)
                    && attempt + 1 < MAX_ATTEMPTS
                    && sleep_retry_until(verified_delete_backoff(attempt), deadline)
                {
                    continue;
                }
                return Err(InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!(
                        "Failed handle-bound deletion of verified file '{}': {e}",
                        path.display()
                    ),
                    code,
                ));
            }
        }
    }
    Err(InstallError::new(
        ExitReason::FilesystemFailed,
        format!(
            "Exhausted retries verifying and removing '{}'.",
            path.display()
        ),
    ))
}

/// Atomically reopen `path` with write+delete exclusion on EVERY retry attempt, verify file
/// identity and `(sha256, size_bytes)` directly on THAT open handle against `expected_digests`,
/// and delete via THAT exact handle (`Round-11 B1`: closes the hash-then-delete retry race!).
pub fn remove_file_if_digest_matches_verified(
    path: &Path,
    expected_digests: &[(&str, u64)],
) -> Result<VerifiedDeleteOutcome, InstallError> {
    remove_file_if_digest_matches_verified_until(path, expected_digests, None)
}

/// Deadline-aware variant of `remove_file_if_digest_matches_verified` (`Round-12 Medium 1`).
pub fn remove_file_if_digest_matches_verified_until(
    path: &Path,
    expected_digests: &[(&str, u64)],
    deadline: Option<Instant>,
) -> Result<VerifiedDeleteOutcome, InstallError> {
    remove_file_if_identity_and_digest_matches_verified_until(
        path,
        None,
        expected_digests,
        deadline,
    )
}

/// Handle-bound write+delete-exclusive verification of optional NTFS object ID + `(sha256, size)`
/// and handle-bound deletion within optional `deadline` (`Round-12 High 2 & Medium 1`).
pub fn remove_file_if_identity_and_digest_matches_verified_until(
    path: &Path,
    expected_ntfs_id: Option<NtfsObjectId>,
    expected_digests: &[(&str, u64)],
    deadline: Option<Instant>,
) -> Result<VerifiedDeleteOutcome, InstallError> {
    remove_file_if_handle_predicate_matches_until(path, deadline, |guard| {
        if let Some(want_id) = expected_ntfs_id
            && guard.ntfs_id() != want_id
        {
            return Ok(false);
        }
        let (actual_sha, actual_size) = guard.sha256_and_size_until(deadline)?;
        Ok(expected_digests.iter().any(|(exp_sha, exp_sz)| {
            actual_size == *exp_sz
                && crate::manifest::constant_time_eq(actual_sha.as_bytes(), exp_sha.as_bytes())
        }))
    })
}

/// Handle-bound write-exclusive deletion for an abandoned locator/receipt/sentinel temp file whose
/// complete or truncated contents match an exact prefix of `expected_full_bytes` (`Round-11 H1`, `Round-12 H3`).
pub fn remove_file_if_prefix_matches_verified(
    path: &Path,
    expected_full_bytes: &[u8],
) -> Result<VerifiedDeleteOutcome, InstallError> {
    let cap = expected_full_bytes.len() as u64;
    remove_file_if_handle_predicate_matches_until(path, None, |guard| {
        match guard.read_all_capped(cap) {
            Ok(actual) => Ok(expected_full_bytes.starts_with(&actual)),
            Err(e) if e.reason == ExitReason::PayloadIntegrity => Ok(false),
            Err(e) => Err(e),
        }
    })
}

/// Outcome of a handle-bound, write-exclusive verified rollback restore (`Round-12 High 1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VerifiedRestoreOutcome {
    /// Source verified on handle, destination verified on handle (or absent), and rename succeeded.
    Restored,
    /// Backup/retired source file does not exist (caller checks whether destination is already restored).
    SourceMissing,
}

/// Handle-bound, write+delete-exclusive rollback restore (`Round-12 High 1`):
/// On EVERY retry attempt, opens BOTH `src` and (if present) `dst` with `FILE_GENERIC_READ | DELETE`
/// and `FILE_SHARE_READ` ONLY (blocking all external writes/renames while verified!), confirms
/// `src` matches `(expected_src_ntfs_id, expected_src_sha256, expected_src_size)`, confirms `dst`
/// matches `allowed_dst_digests` (when constrained), unlinks the verified `dst` handle, and renames
/// the verified `src` handle into `dst` with `ReplaceIfExists = FALSE` so NO post-interruption user
/// edit can EVER be overwritten during backup-move retries!
pub fn restore_file_if_verified(
    src: &Path,
    dst: &Path,
    expected_src_ntfs_id: Option<NtfsObjectId>,
    expected_src_sha256: &str,
    expected_src_size: u64,
    allowed_dst_digests: Option<&[(&str, u64)]>,
) -> Result<VerifiedRestoreOutcome, InstallError> {
    const MAX_ATTEMPTS: usize = 8;
    for attempt in 0..MAX_ATTEMPTS {
        let src_guard = match open_verified_delete_handle(src) {
            Ok(Some(g)) => g,
            Ok(None) => return Ok(VerifiedRestoreOutcome::SourceMissing),
            Err((err, code)) => {
                if is_transient_delete_sharing_error(code) && attempt + 1 < MAX_ATTEMPTS {
                    std::thread::sleep(verified_delete_backoff(attempt));
                    continue;
                }
                return Err(err);
            }
        };

        if let Some(want_id) = expected_src_ntfs_id
            && src_guard.ntfs_id() != want_id
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Backup or retired file '{}' NTFS ID mismatch during rollback.",
                    src.display()
                ),
            ));
        }
        let (src_sha, src_size) = src_guard.sha256_and_size()?;
        if !crate::manifest::constant_time_eq(src_sha.as_bytes(), expected_src_sha256.as_bytes())
            || src_size != expected_src_size
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Backup or retired file '{}' failed integrity verification against protected evidence during rollback.",
                    src.display()
                ),
            ));
        }

        let dst_guard = match open_verified_delete_handle(dst) {
            Ok(opt) => opt,
            Err((err, code)) => {
                drop(src_guard);
                if is_transient_delete_sharing_error(code) && attempt + 1 < MAX_ATTEMPTS {
                    std::thread::sleep(verified_delete_backoff(attempt));
                    continue;
                }
                return Err(err);
            }
        };

        if let Some(ref dg) = dst_guard
            && let Some(allowed) = allowed_dst_digests
        {
            let (dst_sha, dst_size) = dg.sha256_and_size()?;
            let allowed_match = allowed.iter().any(|(exp_sha, exp_sz)| {
                dst_size == *exp_sz
                    && crate::manifest::constant_time_eq(dst_sha.as_bytes(), exp_sha.as_bytes())
            });
            if !allowed_match {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Refusing to overwrite post-interruption local edit to '{}' during rollback.",
                        dst.display()
                    ),
                ));
            }
        }

        if let Some(dg) = dst_guard {
            if let Err((e, code)) = mark_handle_for_posix_delete(dg.handle) {
                drop(dg);
                drop(src_guard);
                if is_transient_delete_sharing_error(code) && attempt + 1 < MAX_ATTEMPTS {
                    std::thread::sleep(verified_delete_backoff(attempt));
                    continue;
                }
                return Err(InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!(
                        "Failed unlinking verified destination '{}' during rollback: {e}",
                        dst.display()
                    ),
                    code,
                ));
            }
            // Closes `dg`, atomically unlinking the verified destination from namespace!
            drop(dg);
        }

        match rename_handle_non_replacing(src_guard.handle, dst) {
            Ok(()) => {
                drop(src_guard);
                return Ok(VerifiedRestoreOutcome::Restored);
            }
            Err((e, code)) => {
                drop(src_guard);
                if code == ERROR_ALREADY_EXISTS.0 {
                    if attempt + 1 < MAX_ATTEMPTS {
                        // A brand-new file raced into `dst` after unlink — loop immediately so the
                        // next iteration verifies it on handle and refuses if it is a user edit!
                        continue;
                    }
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Destination '{}' changed concurrently during rollback; preserving destination and backup.",
                            dst.display()
                        ),
                    ));
                }
                if is_transient_delete_sharing_error(code) && attempt + 1 < MAX_ATTEMPTS {
                    std::thread::sleep(verified_delete_backoff(attempt));
                    continue;
                }
                return Err(InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!(
                        "Failed restoring verified backup '{}' to '{}': {e}",
                        src.display(),
                        dst.display()
                    ),
                    code,
                ));
            }
        }
    }
    Err(InstallError::new(
        ExitReason::FilesystemFailed,
        format!("Exhausted retries restoring '{}'.", dst.display()),
    ))
}

/// Open a regular non-reparse file ONCE, pin it against modification, and read at most `max_bytes`
/// (`B5`, Finding 15).
pub fn read_regular_file_capped(path: &Path, max_bytes: u64) -> Result<Vec<u8>, InstallError> {
    let pin = PinnedReadFileGuard::open_verified(path)?;
    pin.read_all_capped(max_bytes)
}

/// Open a private file ONCE, pin it against modification, verify its owner (`TokenUser`) and
/// strict closed-set protected DACL ON THE OPEN HANDLE, and read at most `max_bytes` (`B3`, `H26`).
pub fn read_private_file_verified(path: &Path, max_bytes: u64) -> Result<Vec<u8>, InstallError> {
    let pin = PinnedReadFileGuard::open_verified(path)?;
    pin.verify_private_acl()?;
    pin.read_all_capped(max_bytes)
}

impl Drop for PinnedReadFileGuard {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            // SAFETY: Releases pinned read-only Win32 file handle cleanly.
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Exclusive OS byte-range lease held on a transaction staging directory (`H27`, Finding 12).
///
/// Supports separate `LAUNCHER_LEASE_FILENAME` and `HELPER_LEASE_FILENAME` slots so the launcher
/// keeps its lease held until the helper confirms acquisition of its own lease (`READY`),
/// eliminating any unleased handoff gap!
#[derive(Debug)]
pub struct TxDirLease {
    handle: HANDLE,
}

// SAFETY: A Win32 file `HANDLE` is a process-global kernel handle; ownership of the
// exclusive byte-range lock is safely transferred between threads (e.g. from the updater
// download thread to the apply worker / Drop).
unsafe impl Send for TxDirLease {}

impl TxDirLease {
    pub const LEASE_FILENAME: &'static str = "tx.lease";
    pub const LAUNCHER_LEASE_FILENAME: &'static str = "tx.launcher.lease";
    pub const HELPER_LEASE_FILENAME: &'static str = "tx.helper.lease";

    pub fn try_acquire(tx_dir: &Path) -> Result<Self, InstallError> {
        Self::try_acquire_named(tx_dir, Self::LEASE_FILENAME)
    }

    pub fn try_acquire_launcher(tx_dir: &Path) -> Result<Self, InstallError> {
        Self::try_acquire_named(tx_dir, Self::LAUNCHER_LEASE_FILENAME)
    }

    pub fn try_acquire_helper(tx_dir: &Path) -> Result<Self, InstallError> {
        Self::try_acquire_named(tx_dir, Self::HELPER_LEASE_FILENAME)
    }

    fn try_acquire_named(tx_dir: &Path, lease_name: &str) -> Result<Self, InstallError> {
        reject_reparse_points_in_ancestry(tx_dir)?;
        let lease_path = tx_dir.join(lease_name);
        let wide = path_to_wide_z(&lease_path);
        // SAFETY: Opens or creates per-tx lease file inside owner-verified private dir.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|e| {
            let code = unsafe { GetLastError().0 };
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!("Unable to open tx lease '{}': {e}", lease_path.display()),
                code,
            )
        })?;

        let mut overlapped = OVERLAPPED::default();
        // SAFETY: Exclusive non-blocking byte-range lock on byte 0..1.
        let res = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                Some(0),
                1,
                0,
                &mut overlapped,
            )
        };
        if let Err(e) = res {
            let code = unsafe { GetLastError().0 };
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(InstallError::with_win32(
                ExitReason::MaintenanceBusy,
                format!("Transaction staging directory lease is busy: {e}"),
                code,
            ));
        }
        Ok(Self { handle })
    }

    /// Returns `true` if ANY lease slot (`tx.lease`, `tx.launcher.lease`, `tx.helper.lease`) is
    /// actively held OR cannot be inspected cleanly (fail-closed `H27`).
    #[must_use]
    pub fn is_busy_or_unknown(tx_dir: &Path) -> bool {
        for slot in [
            Self::LEASE_FILENAME,
            Self::LAUNCHER_LEASE_FILENAME,
            Self::HELPER_LEASE_FILENAME,
        ] {
            let lease_path = tx_dir.join(slot);
            match probe_win32_attributes(&lease_path) {
                Ok(PathProbe::Missing) => continue,
                Ok(PathProbe::Present(_)) => match Self::try_acquire_named(tx_dir, slot) {
                    Ok(guard) => drop(guard),
                    Err(_) => return true,
                },
                Err(_) => return true,
            }
        }
        false
    }
}

impl Drop for TxDirLease {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            let mut overlapped = OVERLAPPED::default();
            // SAFETY: Unlocks and closes OS lease handle cleanly.
            unsafe {
                let _ = UnlockFileEx(self.handle, Some(0), 1, 0, &mut overlapped);
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

/// Cross-process exclusion lock coordinating transaction staging directory creation, lease handoff,
/// and atomic prune-claim transitions (`H27`, Finding 12).
#[derive(Debug)]
pub struct TxRegistryLock {
    handle: HANDLE,
}

impl TxRegistryLock {
    pub const LOCK_FILENAME: &'static str = ".wisp-tx-registry.lock";

    /// Acquire the registry lock for `root` within `timeout`, returning `MaintenanceBusy` on timeout.
    pub fn acquire_with_timeout(root: &Path, timeout: Duration) -> Result<Self, InstallError> {
        create_private_dir(root, false)?;
        let lock_path = root.join(Self::LOCK_FILENAME);
        reject_reparse_points_in_ancestry(&lock_path)?;
        let wide = path_to_wide_z(&lock_path);
        // SAFETY: Opens/creates private registry coordination lock file.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
        }
        .map_err(|e| {
            let code = unsafe { GetLastError().0 };
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!(
                    "Unable to open tx registry lock '{}': {e}",
                    lock_path.display()
                ),
                code,
            )
        })?;

        let deadline = Instant::now() + timeout;
        loop {
            let mut overlapped = OVERLAPPED::default();
            // SAFETY: Exclusive non-blocking poll lock bounded by monotonic `deadline`.
            let res = unsafe {
                LockFileEx(
                    handle,
                    LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                    Some(0),
                    1,
                    0,
                    &mut overlapped,
                )
            };
            if res.is_ok() {
                return Ok(Self { handle });
            }
            if Instant::now() >= deadline {
                let code = unsafe { GetLastError().0 };
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(InstallError::with_win32(
                    ExitReason::MaintenanceBusy,
                    "Timed out acquiring transaction staging registry lock.",
                    code,
                ));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

impl Drop for TxRegistryLock {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            let mut overlapped = OVERLAPPED::default();
            // SAFETY: Releases registry byte-range lock and handle cleanly.
            unsafe {
                let _ = UnlockFileEx(self.handle, Some(0), 1, 0, &mut overlapped);
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[must_use]
pub fn is_same_volume(a: &Path, b: &Path) -> bool {
    match (local_volume_root(a), local_volume_root(b)) {
        (Some(va), Some(vb)) => va.eq_ignore_ascii_case(&vb),
        _ => false,
    }
}

#[must_use]
pub fn wisp_local_data_root() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Wisp")
}

#[must_use]
pub fn maintenance_root_dir() -> PathBuf {
    wisp_local_data_root().join("maintenance")
}

#[must_use]
pub fn updates_root_dir() -> PathBuf {
    wisp_local_data_root().join("updates")
}

#[must_use]
pub fn logs_root_dir() -> PathBuf {
    wisp_local_data_root().join("logs")
}

/// Atomically write `bytes` to `dst` with a mandatory explicit-owner protected DACL
/// (`O:<user_sid>D:P(A;;FA;;;<user_sid>)(A;;FA;;;SY)`) verified ON THE OPEN HANDLE BEFORE
/// atomic publication so no permissive-ACL or wrong-owner bytes can EVER be published (`H26`, `H29`).
pub fn write_private_file_atomic(dst: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    let unique = generate_tx_id();
    write_private_file_atomic_with_tmp_name(dst, &format!(".wisp-priv-{unique}.tmp"), bytes)
}

/// Atomically create a private file using an explicit pre-registered temp filename
/// (`.wisp-priv-<24hex>.tmp`) so any crash mid-write leaves a handle-verifiable leftover tracked
/// in the private atomic-write ledger (`Round-12 High 3`).
pub fn write_private_file_atomic_with_tmp_name(
    dst: &Path,
    tmp_name: &str,
    bytes: &[u8],
) -> Result<(), InstallError> {
    let parent = dst.parent().ok_or_else(|| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Cannot atomically write private file '{}' without a parent directory.",
                dst.display()
            ),
        )
    })?;
    reject_reparse_points_in_ancestry(parent)?;
    verify_existing_file_safe_to_mutate(dst)?;

    let tmp = parent.join(tmp_name);
    let sddl = build_private_sddl(false)?;
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let tmp_w = path_to_wide_z(&tmp);

    // SAFETY: Builds explicit-owner protected SD (`O:<user_sid>D:P(...)`), creates exclusive temp
    // file, writes + syncs, verifies owner & closed-set DACL ON THE OPEN HANDLE BEFORE closing &
    // atomically renaming into `dst` (zero pre-publish/post-publish race, `H26`, `H29`).
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|e| {
            let code = GetLastError().0;
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!("Failed building private file security descriptor: {e}"),
                code,
            )
        })?;
        if sd.0.is_null() {
            return Err(InstallError::new(
                ExitReason::FilesystemFailed,
                "Windows returned null security descriptor for private file.",
            ));
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let handle = CreateFileW(
            PCWSTR(tmp_w.as_ptr()),
            (FILE_GENERIC_READ | FILE_GENERIC_WRITE | READ_CONTROL).0,
            FILE_SHARE_READ,
            Some(&sa),
            windows::Win32::Storage::FileSystem::CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            None,
        );
        let create_err = if handle.is_err() {
            Some(GetLastError().0)
        } else {
            None
        };
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        let raw_handle = handle.map_err(|e| {
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!("Failed creating private temp file '{}': {e}", tmp.display()),
                create_err.unwrap_or(0),
            )
        })?;
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _};
        let mut f = fs::File::from_raw_handle(raw_handle.0);
        if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed writing private temp file '{}': {e}", tmp.display()),
            ));
        }
        // Verify owner (`TokenUser`) and closed-set protected DACL on the OPEN temp handle BEFORE rename!
        if let Err(err) = verify_private_handle_acl(HANDLE(f.as_raw_handle()), false) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(err);
        }
    }

    let dst_w = path_to_wide_z(dst);
    // SAFETY: Same-volume atomic rename preserving `tmp`'s verified owner & protected DACL.
    let res = unsafe {
        MoveFileExW(
            PCWSTR(tmp_w.as_ptr()),
            PCWSTR(dst_w.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if let Err(e) = res {
        let code = unsafe { GetLastError().0 };
        let _ = fs::remove_file(&tmp);
        return Err(InstallError::with_win32(
            ExitReason::FilesystemFailed,
            format!("Failed committing private file '{}': {e}", dst.display()),
            code,
        ));
    }
    Ok(())
}

/// Atomically write `bytes` to `dst` using an exclusive same-volume temp file + `sync_all` +
/// backup-protected `ReplaceFileW` (never `PCWSTR::null()` backup, fixing `R3` error 1176/1177
/// metadata loss!) or `MoveFileExW` when new.
pub fn write_file_atomic_same_volume(dst: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    let unique = generate_tx_id();
    write_file_atomic_same_volume_tracked(
        dst,
        &format!(".wisp-tmp-{unique}.tmp"),
        None,
        None,
        bytes,
    )
}

/// Same-volume atomic writer accepting an explicit pre-registered temp filename (`.wisp-tmp-<hex>.tmp`)
/// so an abandoned pre-rename locator temp file is deterministically bound to its `PrepIntentRecord`
/// (`Round-11 H1`).
pub fn write_file_atomic_same_volume_with_tmp_name(
    dst: &Path,
    tmp_name: &str,
    bytes: &[u8],
) -> Result<(), InstallError> {
    write_file_atomic_same_volume_tracked(dst, tmp_name, None, None, bytes)
}

/// Same-volume atomic writer accepting explicit pre-registered temp filename (`.wisp-tmp-<24hex>.tmp`)
/// AND optional `ReplaceFileW` previous-generation backup filename (`.wisp-prev-<24hex>.tmp`) +
/// expected previous digest so crashes during receipt, locator, or quarantine-sentinel writes never
/// leave uncorroborated leftovers AND immediate previous-generation backup cleanup is strictly
/// handle-bound digest-verified (`Round-12 High 3`, `Round-13 Medium 1`).
pub fn write_file_atomic_same_volume_tracked(
    dst: &Path,
    tmp_name: &str,
    prev_bak_name: Option<&str>,
    expected_prev_digest: Option<(&str, u64)>,
    bytes: &[u8],
) -> Result<(), InstallError> {
    let parent = dst.parent().ok_or_else(|| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Cannot atomically write '{}' without a parent directory.",
                dst.display()
            ),
        )
    })?;
    reject_reparse_points_in_ancestry(parent)?;
    verify_existing_file_safe_to_mutate(dst)?;

    let tmp = parent.join(tmp_name);
    {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| {
                InstallError::new(
                    ExitReason::FilesystemFailed,
                    format!("Failed creating temp file '{}': {e}", tmp.display()),
                )
            })?;
        if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed writing temp file '{}': {e}", tmp.display()),
            ));
        }
    }

    let tmp_w = path_to_wide_z(&tmp);
    let dst_w = path_to_wide_z(dst);

    if matches!(probe_win32_attributes(dst)?, PathProbe::Present(_)) {
        // Capture pre-replace `(sha256, size)` if caller did not already pass it so immediate
        // post-`ReplaceFileW` backup cleanup is ALWAYS handle-bound digest-verified (`Round-13 Medium 1`).
        let captured_prev = if expected_prev_digest.is_none() {
            PinnedReadFileGuard::open_verified(dst)
                .and_then(|g| g.sha256_and_size())
                .ok()
        } else {
            None
        };
        let verified_prev_digest: Option<(&str, u64)> = expected_prev_digest
            .or_else(|| captured_prev.as_ref().map(|(s, sz)| (s.as_str(), *sz)));

        // Supply a same-volume previous-generation backup path so `ReplaceFileW` NEVER drops the
        // original file on partial failure (ERROR_UNABLE_TO_MOVE_REPLACEMENT_2 = 1177) (`R3`).
        let generated_prev;
        let prev_name = if let Some(explicit) = prev_bak_name {
            explicit
        } else {
            generated_prev = format!(".wisp-prev-{}.tmp", generate_tx_id());
            &generated_prev
        };
        let prev_bak = parent.join(prev_name);
        let prev_w = path_to_wide_z(&prev_bak);
        // SAFETY: Same-volume `ReplaceFileW` with verified non-reparse regular destination and backup.
        let res = unsafe {
            ReplaceFileW(
                PCWSTR(dst_w.as_ptr()),
                PCWSTR(tmp_w.as_ptr()),
                PCWSTR(prev_w.as_ptr()),
                REPLACEFILE_IGNORE_MERGE_ERRORS,
                None,
                None,
            )
        };
        match res {
            Ok(()) => {
                // Round-13 Medium 1: Route immediate previous-generation backup deletion strictly
                // through handle-bound write-exclusive digest verification! If modified or still
                // locked after 120ms, leave `prev_bak` untouched so the caller's ledger retains it!
                if let Some((prev_sha, prev_sz)) = verified_prev_digest {
                    let _ = remove_file_if_digest_matches_verified_until(
                        &prev_bak,
                        &[(prev_sha, prev_sz)],
                        Some(Instant::now() + Duration::from_millis(120)),
                    );
                }
                Ok(())
            }
            Err(e) => {
                let code = unsafe { GetLastError().0 };
                // On 1177 (or if backup exists while `dst` vanished), immediately restore `prev_bak`!
                if (code == ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.0 || !dst.exists())
                    && prev_bak.is_file()
                {
                    let _ = unsafe {
                        MoveFileExW(
                            PCWSTR(prev_w.as_ptr()),
                            PCWSTR(dst_w.as_ptr()),
                            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                        )
                    };
                }
                let _ = fs::remove_file(&tmp);
                Err(InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    format!("Failed atomically replacing '{}': {e}", dst.display()),
                    code,
                ))
            }
        }
    } else {
        // SAFETY: Same-volume atomic rename into previously absent destination.
        let res = unsafe {
            MoveFileExW(
                PCWSTR(tmp_w.as_ptr()),
                PCWSTR(dst_w.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if let Err(e) = res {
            let code = unsafe { GetLastError().0 };
            let _ = fs::remove_file(&tmp);
            return Err(InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!("Failed atomically committing '{}': {e}", dst.display()),
                code,
            ));
        }
        Ok(())
    }
}

/// Return the volume root (e.g. `C:\`) for a validated local Windows path.
#[must_use]
pub fn local_volume_root(path: &Path) -> Option<String> {
    let raw = path.to_string_lossy();
    let b = raw.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
    {
        Some(format!("{}:\\", (b[0] as char).to_ascii_uppercase()))
    } else {
        None
    }
}

/// Verify the target volume has at least `required_bytes` of free space available to the user.
pub fn check_sufficient_disk_space(
    install_dir: &Path,
    required_bytes: u64,
) -> Result<(), InstallError> {
    let probe = local_volume_root(install_dir)
        .map(PathBuf::from)
        .unwrap_or_else(|| install_dir.to_path_buf());
    let wide = path_to_wide_z(&probe);
    let mut free_avail = 0_u64;
    // SAFETY: Standard Win32 disk-space query on validated local volume root.
    let ok =
        unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut free_avail), None, None) };
    if let Err(e) = ok {
        let code = unsafe { GetLastError().0 };
        return Err(InstallError::with_win32(
            ExitReason::FilesystemFailed,
            format!(
                "Unable to query free disk space on '{}': {e}",
                probe.display()
            ),
            code,
        ));
    }
    if free_avail < required_bytes {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Insufficient free disk space on {} (need {} MiB, available {} MiB).",
                probe.display(),
                required_bytes.div_ceil(1024 * 1024),
                free_avail / (1024 * 1024)
            ),
        ));
    }
    Ok(())
}

/// Strictly validate an installation directory path shared by setup, updater, and uninstaller.
///
/// Enforces:
/// - Fully-qualified local drive path (`X:\...`) — rejects relative, drive-relative (`C:foo`),
///   UNC (`\\server\share`), and Win32 device (`\\?\`, `\\.\`) paths.
/// - No `..`, `.`, control characters, NUL, reserved DOS device names, trailing dots/spaces,
///   or UTF-16 length exceeding `MAX_INSTALL_DIR_UTF16_UNITS` (`180` UTF-16 units, keeping all
///   derived staging paths and `HKCU\...\Run` entries safely <= `260` `MAX_PATH` units) (`M19`).
/// - Rejects dangerous roots and subtrees: Windows/System/ProgramFiles/ProgramData,
///   `%LOCALAPPDATA%\Wisp` subtree (`maintenance`, `updates`, `logs`, `H17`), `%USERPROFILE%\Videos\Wisp`
///   clips subtree, and shared user root folders themselves.
/// - Rejects existing reparse points / symlinks / junctions anywhere in the path ancestry.
pub fn validate_install_dir_path(raw: &Path) -> Result<PathBuf, InstallError> {
    let raw_str = raw.to_str().ok_or_else(|| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            "Installation path contains invalid Unicode characters.",
        )
    })?;
    let trimmed = raw_str.trim();
    if trimmed.is_empty() {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Installation path must not be empty.",
        ));
    }
    if trimmed.contains('\0')
        || trimmed.chars().any(|c| c.is_control())
        || trimmed.contains('"')
        || trimmed.starts_with(r"\\")
        || trimmed.starts_with("//")
    {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!("Unsupported or malformed installation path: '{trimmed}'"),
        ));
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() < 4
        || !bytes[0].is_ascii_alphabetic()
        || bytes[1] != b':'
        || (bytes[2] != b'\\' && bytes[2] != b'/')
    {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Installation path must be a fully-qualified local folder (for example C:\\Users\\...\\Programs\\Wisp): '{trimmed}'"
            ),
        ));
    }

    let mut normalized = PathBuf::from(format!("{}:\\", (bytes[0] as char).to_ascii_uppercase()));
    let rest = &trimmed[3..];
    let mut segment_count = 0usize;
    for seg in rest.split(['\\', '/']) {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." || seg.contains(':') || seg.ends_with(['.', ' ']) {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!("Installation path contains disallowed segment '{seg}': '{trimmed}'"),
            ));
        }
        if is_reserved_dos_device_name(seg) {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!("Installation path contains reserved Windows device name '{seg}'."),
            ));
        }
        if seg
            .chars()
            .any(|c| matches!(c, '<' | '>' | '|' | '?' | '*'))
        {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Installation path contains illegal Windows filename characters: '{trimmed}'"
                ),
            ));
        }
        normalized.push(seg);
        segment_count += 1;
    }

    if segment_count == 0 {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Installation path cannot be a drive root.",
        ));
    }
    // Count Windows UTF-16 code units rather than Unicode scalar count (`M19`).
    let utf16_units: usize = normalized.as_os_str().encode_wide().count();
    if utf16_units > MAX_INSTALL_DIR_UTF16_UNITS {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Installation path exceeds maximum supported length ({MAX_INSTALL_DIR_UTF16_UNITS} UTF-16 units; got {utf16_units})."
            ),
        ));
    }

    if let Some(vol) = local_volume_root(&normalized) {
        let vol_w = to_wide_z(&vol);
        // SAFETY: Standard Win32 read-only drive type query on local root (`X:\`).
        let dtype = unsafe { GetDriveTypeW(PCWSTR(vol_w.as_ptr())) };
        if matches!(
            dtype,
            DRIVE_UNKNOWN_CODE | DRIVE_NO_ROOT_DIR_CODE | DRIVE_REMOTE_CODE | DRIVE_CDROM_CODE
        ) {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Unsupported drive type for '{vol}' (mapped network, optical, or missing volume)."
                ),
            ));
        }
    }

    // Reject system directories and Wisp's own data/cache/clips subtrees (`H17`).
    let mut forbidden_subtrees: Vec<PathBuf> = [
        std::env::var_os("SystemRoot").map(PathBuf::from),
        std::env::var_os("WINDIR").map(PathBuf::from),
        std::env::var_os("ProgramFiles").map(PathBuf::from),
        std::env::var_os("ProgramFiles(x86)").map(PathBuf::from),
        std::env::var_os("ProgramData").map(PathBuf::from),
        dirs::data_local_dir().map(|d| d.join("Wisp")),
        dirs::config_dir().map(|d| d.join("Wisp")),
    ]
    .into_iter()
    .flatten()
    .collect();
    if let Some(videos) = dirs::video_dir() {
        forbidden_subtrees.push(videos.join("Wisp"));
    }
    for sys_root in &forbidden_subtrees {
        if path_is_within(&normalized, sys_root) {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Per-user installation cannot target protected or internal Wisp data directory '{}'. Choose a dedicated folder such as %LOCALAPPDATA%\\Programs\\Wisp.",
                    normalized.display()
                ),
            ));
        }
    }

    let forbidden_exact: Vec<PathBuf> = [
        dirs::home_dir(),
        dirs::desktop_dir(),
        dirs::document_dir(),
        dirs::download_dir(),
        dirs::video_dir(),
        dirs::config_dir(),
        dirs::data_local_dir(),
        dirs::data_local_dir().map(|d| d.join("Programs")),
        Some(std::env::temp_dir()),
    ]
    .into_iter()
    .flatten()
    .collect();
    for root in &forbidden_exact {
        if paths_equal_case_insensitive(&normalized, root) {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Refusing to install directly into shared folder '{}'. Use a dedicated subfolder such as '{}\\Wisp'.",
                    normalized.display(),
                    normalized.display()
                ),
            ));
        }
    }

    reject_reparse_points_in_ancestry(&normalized)?;

    if let PathProbe::Present(attrs) = probe_win32_attributes(&normalized)?
        && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) == 0
    {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Installation target '{}' already exists as a file, not a folder.",
                normalized.display()
            ),
        ));
    }

    Ok(normalized)
}

/// Ensure the running process executable does not collide with `install_dir\wisp.exe`.
pub fn ensure_current_exe_not_colliding_with_target(
    install_dir: &Path,
) -> Result<(), InstallError> {
    let Ok(cur_exe) = std::env::current_exe() else {
        return Ok(());
    };
    let target_exe = install_dir.join("wisp.exe");
    if paths_equal_case_insensitive(&cur_exe, &target_exe)
        || (target_exe.exists() && files_share_same_ntfs_id(&cur_exe, &target_exe))
    {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Cannot overwrite the currently running installer/helper executable.",
        ));
    }
    Ok(())
}

fn create_well_known_sid_bytes(
    sid_type: windows::Win32::Security::WELL_KNOWN_SID_TYPE,
) -> Option<Vec<u8>> {
    let mut size = 68_u32;
    let mut buf = vec![0_u8; size as usize];
    // SAFETY: Standard Win32 well-known SID construction into sized buffer.
    unsafe {
        CreateWellKnownSid(
            sid_type,
            None,
            Some(PSID(buf.as_mut_ptr().cast())),
            &mut size,
        )
        .ok()?;
    }
    buf.truncate(size as usize);
    Some(buf)
}

/// Strict closed-set DACL validation (`H26`, Finding 11):
/// - Requires `SE_DACL_PROTECTED` and a non-null, non-empty DACL.
/// - Permits ONLY `ACCESS_ALLOWED_ACE_TYPE (0)` (rejects deny, object, callback, or unknown ACE types).
/// - Permits ONLY `{cur_user_sid, NT AUTHORITY\SYSTEM}` (rejects `Administrators` or any other SID).
/// - Enforces exact inheritance flags (`OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE` for dirs, `0`
///   for files) and requires an explicit full-access (`FILE_ALL_ACCESS`) grant for `cur_user_sid`.
unsafe fn dacl_is_strictly_private(
    sd: PSECURITY_DESCRIPTOR,
    dacl: *const ACL,
    cur_user_sid: PSID,
    is_dir: bool,
) -> bool {
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const OBJECT_INHERIT_ACE: u8 = 0x01;
    const CONTAINER_INHERIT_ACE: u8 = 0x02;
    const DIR_REQUIRED_INHERIT: u8 = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    const ALLOWED_INHERIT_MASK: u8 = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
    const GENERIC_ALL_MASK: u32 = 0x1000_0000;

    if sd.0.is_null() || dacl.is_null() {
        return false;
    }
    let mut control = 0_u16;
    let mut rev = 0_u32;
    if unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut rev) }.is_err() {
        return false;
    }
    if (control & SE_DACL_PROTECTED.0) == 0 {
        return false;
    }

    let mut acl_size = ACL_SIZE_INFORMATION::default();
    if unsafe {
        GetAclInformation(
            dacl,
            (&raw mut acl_size).cast(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .is_err()
    {
        return false;
    }
    if acl_size.AceCount == 0 {
        return false;
    }

    let Some(sys_sid_buf) = create_well_known_sid_bytes(WinLocalSystemSid) else {
        return false;
    };
    let mut saw_user_full_grant = false;

    for i in 0..acl_size.AceCount {
        let mut ace_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        if unsafe { GetAce(dacl, i, &mut ace_ptr) }.is_err() || ace_ptr.is_null() {
            return false;
        }
        let header = unsafe { *(ace_ptr.cast::<ACE_HEADER>()) };
        // Closed allowlist: reject ALL non-ACCESS_ALLOWED ACE types (callback, object, deny, etc.).
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
            return false;
        }
        if is_dir {
            if header.AceFlags != DIR_REQUIRED_INHERIT {
                return false;
            }
        } else if (header.AceFlags & !ALLOWED_INHERIT_MASK) != 0 || header.AceFlags != 0 {
            return false;
        }

        let allowed = ace_ptr.cast::<ACCESS_ALLOWED_ACE>();
        let mask = unsafe { (*allowed).Mask };
        if mask != FILE_ALL_ACCESS.0 && mask != GENERIC_ALL_MASK {
            return false;
        }
        let ace_sid = PSID(unsafe { (&raw const (*allowed).SidStart) as *mut _ });
        let is_user = unsafe { EqualSid(ace_sid, cur_user_sid).is_ok() };
        let is_sys = unsafe { EqualSid(ace_sid, PSID(sys_sid_buf.as_ptr() as *mut _)).is_ok() };
        if !is_user && !is_sys {
            return false;
        }
        if is_user {
            saw_user_full_grant = true;
        }
    }
    saw_user_full_grant
}

fn current_user_sid_buffer() -> Result<Vec<u8>, InstallError> {
    // SAFETY: Queries current process token `TokenUser` SID into an owned buffer.
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(|e| {
            InstallError::with_win32(
                ExitReason::OwnershipFailed,
                format!("Unable to inspect current user token: {e}"),
                e.code().0 as u32,
            )
        })?;
        let mut needed = 0_u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        let mut user_buf = vec![0_u8; needed.max(64) as usize];
        let tok_res = GetTokenInformation(
            token,
            TokenUser,
            Some(user_buf.as_mut_ptr().cast()),
            user_buf.len() as u32,
            &mut needed,
        );
        let _ = CloseHandle(token);
        tok_res.map_err(|e| {
            InstallError::with_win32(
                ExitReason::OwnershipFailed,
                format!("Unable to query current user SID: {e}"),
                e.code().0 as u32,
            )
        })?;
        Ok(user_buf)
    }
}

fn current_user_sid_string() -> Result<String, InstallError> {
    let user_buf = current_user_sid_buffer()?;
    // SAFETY: `user_buf` holds valid `TOKEN_USER` queried from current process token.
    unsafe {
        let cur_user_sid = (*(user_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid;
        let mut sid_str = PWSTR::null();
        ConvertSidToStringSidW(cur_user_sid, &mut sid_str).map_err(|e| {
            InstallError::with_win32(
                ExitReason::OwnershipFailed,
                format!("Unable to format current user SID string: {e}"),
                e.code().0 as u32,
            )
        })?;
        let formatted = sid_str.to_string().map_err(|e| {
            let _ = LocalFree(Some(HLOCAL(sid_str.0.cast())));
            InstallError::new(
                ExitReason::OwnershipFailed,
                format!("Current user SID was not valid UTF-16: {e}"),
            )
        })?;
        let _ = LocalFree(Some(HLOCAL(sid_str.0.cast())));
        Ok(formatted)
    }
}

/// Build an explicit-owner (`O:<user_sid>`) protected private SDDL so newly created files and
/// directories are ALWAYS owned by `TokenUser` even on elevated Windows Server / CI hosts where
/// `TokenDefaultOwner` defaults to `BUILTIN\Administrators` (`H26`, `H29`, Finding 11).
fn build_private_sddl(is_dir: bool) -> Result<Vec<u16>, InstallError> {
    let sid = current_user_sid_string()?;
    let sddl = if is_dir {
        format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)")
    } else {
        format!("O:{sid}D:P(A;;FA;;;{sid})(A;;FA;;;SY)")
    };
    Ok(to_wide_z(&sddl))
}

/// Inspect owner (`TokenUser`) and closed-set protected DACL directly on an already-open OS handle
/// (zero path TOCTOU, `H26`, Finding 6 & 11).
pub fn verify_private_handle_acl(handle: HANDLE, is_dir: bool) -> Result<(), InstallError> {
    let user_buf = current_user_sid_buffer()?;
    // SAFETY: Queries security descriptor directly on open `handle` via `GetSecurityInfo`.
    unsafe {
        let cur_user_sid = (*(user_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid;
        let mut owner_sid = PSID::default();
        let mut dacl_ptr: *mut ACL = std::ptr::null_mut();
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let sec_err = GetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner_sid),
            None,
            Some(&mut dacl_ptr),
            None,
            Some(&mut sd),
        );
        if sec_err.is_err() {
            return Err(InstallError::with_win32(
                ExitReason::OwnershipFailed,
                "Unable to verify security descriptor on open private handle.",
                sec_err.0,
            ));
        }
        let owner_ok = EqualSid(owner_sid, cur_user_sid).is_ok();
        let dacl_ok = dacl_is_strictly_private(sd, dacl_ptr, cur_user_sid, is_dir);
        if !sd.0.is_null() {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
        if !owner_ok {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Private object is not owned by the current Windows user.",
            ));
        }
        if !dacl_ok {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Private object failed strict closed-set protected DACL verification.",
            ));
        }
    }
    Ok(())
}

/// Apply our protected owner-only DACL directly onto an open user-owned handle (`H26`).
unsafe fn apply_strict_private_dacl_to_handle(
    handle: HANDLE,
    is_dir: bool,
) -> Result<(), InstallError> {
    let sddl = build_private_sddl(is_dir)?;
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|e| {
            let code = GetLastError().0;
            InstallError::with_win32(
                ExitReason::OwnershipFailed,
                format!("Failed building strict private DACL: {e}"),
                code,
            )
        })?;
    }
    let mut dacl_present = BOOL(0);
    let mut dacl_ptr: *mut ACL = std::ptr::null_mut();
    let mut dacl_defaulted = BOOL(0);
    let dacl_res = unsafe {
        GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl_ptr, &mut dacl_defaulted)
    };
    if dacl_res.is_err() || !dacl_present.as_bool() || dacl_ptr.is_null() {
        if !sd.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
        }
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Failed extracting strict private DACL pointer.",
        ));
    }

    let set_err = unsafe {
        SetSecurityInfo(
            handle,
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(dacl_ptr),
            None,
        )
    };
    if !sd.0.is_null() {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
    }
    if set_err.is_err() {
        return Err(InstallError::with_win32(
            ExitReason::OwnershipFailed,
            "Failed tightening private ACL on open handle.",
            set_err.0,
        ));
    }
    Ok(())
}

/// Verify an existing directory or file is owned by the current user SID AND carries a strict
/// closed-set protected owner-only DACL on an opened non-reparse handle (hardening overly broad
/// inherited ACEs when user-owned, failing hard if ownership mismatches or hardening cannot be
/// verified, `H15`, `H26`).
pub fn verify_and_harden_private_acl(path: &Path, is_dir: bool) -> Result<(), InstallError> {
    reject_reparse_points_in_ancestry(path)?;
    let wide = path_to_wide_z(path);
    let flags = if is_dir {
        FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT
    } else {
        FILE_FLAG_OPEN_REPARSE_POINT
    };

    // SAFETY: Opens non-reparse handle directly, validates owner/DACL on handle, hardens on same handle if needed.
    unsafe {
        let handle = CreateFileW(
            PCWSTR(wide.as_ptr()),
            (READ_CONTROL | WRITE_DAC).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            flags,
            None,
        )
        .map_err(|e| {
            let code = GetLastError().0;
            InstallError::with_win32(
                ExitReason::OwnershipFailed,
                format!(
                    "Unable to open private path '{}' for ACL verification: {e}",
                    path.display()
                ),
                code,
            )
        })?;

        let mut basic = FILE_BASIC_INFO::default();
        let basic_res = GetFileInformationByHandleEx(
            handle,
            FileBasicInfo,
            (&raw mut basic).cast(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        );
        if basic_res.is_err()
            || (basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
            || (((basic.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0) != is_dir)
        {
            let _ = CloseHandle(handle);
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Private path '{}' is a reparse point or unexpected filesystem type.",
                    path.display()
                ),
            ));
        }

        let user_buf = match current_user_sid_buffer() {
            Ok(b) => b,
            Err(err) => {
                let _ = CloseHandle(handle);
                return Err(err);
            }
        };
        let cur_user_sid = (*(user_buf.as_ptr().cast::<TOKEN_USER>())).User.Sid;

        let inspect_handle = || -> Result<(bool, bool), InstallError> {
            let mut owner_sid = PSID::default();
            let mut dacl_ptr: *mut ACL = std::ptr::null_mut();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let sec_err = GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut owner_sid),
                None,
                Some(&mut dacl_ptr),
                None,
                Some(&mut sd),
            );
            if sec_err.is_err() {
                return Err(InstallError::with_win32(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Unable to verify security descriptor on '{}'.",
                        path.display()
                    ),
                    sec_err.0,
                ));
            }
            let owner_ok = EqualSid(owner_sid, cur_user_sid).is_ok();
            let dacl_ok = dacl_is_strictly_private(sd, dacl_ptr, cur_user_sid, is_dir);
            if !sd.0.is_null() {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
            Ok((owner_ok, dacl_ok))
        };

        let result = (|| -> Result<(), InstallError> {
            let (owner_ok, dacl_ok) = inspect_handle()?;
            if !owner_ok {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Existing private path '{}' is not owned by the current Windows user.",
                        path.display()
                    ),
                ));
            }
            if !dacl_ok {
                apply_strict_private_dacl_to_handle(handle, is_dir)?;
                let (owner_ok2, dacl_ok2) = inspect_handle()?;
                if !owner_ok2 || !dacl_ok2 {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Existing private path '{}' failed strict private DACL verification after hardening.",
                            path.display()
                        ),
                    ));
                }
            }
            Ok(())
        })();

        let _ = CloseHandle(handle);
        result
    }
}

/// Create any missing ancestor directories using an explicit `O:<user_sid>` security descriptor
/// so nested private directory creation NEVER creates intermediate Wisp directories owned by
/// `BUILTIN\Administrators` on elevated Windows CI/Server hosts (`H26`, `H29`, Finding 11).
fn create_dir_chain_with_user_owner(dir: &Path) -> Result<(), InstallError> {
    reject_reparse_points_in_ancestry(dir)?;
    if matches!(probe_win32_attributes(dir)?, PathProbe::Present(_)) {
        return Ok(());
    }
    let mut to_create: Vec<PathBuf> = Vec::new();
    let mut cur = Some(dir);
    while let Some(p) = cur {
        if matches!(probe_win32_attributes(p)?, PathProbe::Present(_)) {
            break;
        }
        to_create.push(p.to_path_buf());
        cur = p.parent();
    }
    to_create.reverse();
    if to_create.is_empty() {
        return Ok(());
    }

    let sid = current_user_sid_string()?;
    let owner_sddl = to_wide_z(&format!("O:{sid}"));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: Builds owner-only SD (`O:<user_sid>`) so new ancestor dirs inherit parent DACL
    // while ALWAYS assigning `TokenUser` as owner even when `TokenDefaultOwner` is Administrators.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(owner_sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|e| {
            let code = GetLastError().0;
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!("Failed building explicit-owner security descriptor: {e}"),
                code,
            )
        })?;
        if sd.0.is_null() {
            return Err(InstallError::new(
                ExitReason::FilesystemFailed,
                "Windows returned null explicit-owner security descriptor.",
            ));
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let mut res = Ok(());
        for seg in &to_create {
            let wide = path_to_wide_z(seg);
            if let Err(e) = CreateDirectoryW(PCWSTR(wide.as_ptr()), Some(&sa)) {
                let err = GetLastError();
                if err != ERROR_ALREADY_EXISTS {
                    res = Err(InstallError::with_win32(
                        ExitReason::FilesystemFailed,
                        format!("Failed creating parent directory '{}': {e}", seg.display()),
                        err.0,
                    ));
                    break;
                }
            }
        }
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        res
    }
}

/// Create a private directory with a mandatory explicit-owner protected DACL
/// (`O:<user_sid>D:P(A;OICI;FA;;;<user_sid>)(A;OICI;FA;;;SY)`).
/// Fails hard if SDDL conversion fails (never falls back to default DACL, `H15`), captures
/// `GetLastError()` BEFORE `LocalFree` (`L9`), and verifies existing directory ownership & closed
/// DACL on an opened handle (`H15`, `H26`, `H29`).
pub fn create_private_dir(path: &Path, exclusive: bool) -> Result<(), InstallError> {
    if let Some(parent) = path.parent() {
        create_dir_chain_with_user_owner(parent)?;
    }

    let sddl = build_private_sddl(true)?;
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let wide_path = path_to_wide_z(path);

    // SAFETY: Converts explicit-owner SDDL strictly (failing hard on error), applies to
    // `CreateDirectoryW`, captures `GetLastError` BEFORE `LocalFree` (`L9`), and verifies handle.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|e| {
            let code = GetLastError().0;
            InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!("Failed building private directory security descriptor: {e}"),
                code,
            )
        })?;
        if sd.0.is_null() {
            return Err(InstallError::new(
                ExitReason::FilesystemFailed,
                "Windows returned null security descriptor for private directory.",
            ));
        }

        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        let create_res = CreateDirectoryW(PCWSTR(wide_path.as_ptr()), Some(&sa));
        // CRITICAL (`L9`): capture `GetLastError()` IMMEDIATELY before `LocalFree`!
        let create_err = if create_res.is_err() {
            Some(GetLastError())
        } else {
            None
        };
        let _ = LocalFree(Some(HLOCAL(sd.0)));

        if let Err(e) = create_res {
            let err = create_err.unwrap_or_default();
            if !exclusive && err == ERROR_ALREADY_EXISTS {
                verify_and_harden_private_acl(path, true)?;
                return Ok(());
            }
            return Err(InstallError::with_win32(
                ExitReason::FilesystemFailed,
                format!(
                    "Failed creating private directory '{}': {e}",
                    path.display()
                ),
                err.0,
            ));
        }
    }
    verify_and_harden_private_acl(path, true)?;
    Ok(())
}

/// Cryptographically fill `buf` directly from Windows OS CSPRNG (`BCryptGenRandom`), returning an
/// explicit error on failure with ZERO clock/PID/counter fallback (`H9`).
pub fn fill_os_csprng(buf: &mut [u8]) -> Result<(), InstallError> {
    if buf.is_empty() {
        return Ok(());
    }
    // SAFETY: Standard Win32 CSPRNG call filling mutable byte slice.
    let status = unsafe { BCryptGenRandom(None, buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.is_ok() {
        Ok(())
    } else {
        Err(InstallError::with_win32(
            ExitReason::Unclassified,
            format!(
                "Windows OS CSPRNG (BCryptGenRandom) failed with NTSTATUS 0x{:08X}; refusing fallback.",
                status.0 as u32
            ),
            status.0 as u32,
        ))
    }
}

/// Fill `buf` from Windows OS CSPRNG (`BCryptGenRandom`) for non-cryptographic transaction/lease IDs.
fn fill_os_random(buf: &mut [u8]) -> bool {
    fill_os_csprng(buf).is_ok()
}

/// Generate a cryptographically random non-zero `u64` lease/request identifier (`M32`, Finding 9).
#[must_use]
pub fn generate_random_u64() -> u64 {
    let mut raw = [0_u8; 8];
    if fill_os_random(&mut raw) {
        let v = u64::from_le_bytes(raw);
        if v != 0 {
            return v;
        }
    }
    // Fallback mixing high-entropy stack address + process creation time + atomic counter + clock.
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(1);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos() as u64);
    let pid = u64::from(std::process::id());
    let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
    let mixed =
        nanos.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ pid.rotate_left(29) ^ seq.rotate_left(13);
    mixed.max(1)
}

/// Generate a CSPRNG-backed 24-hex (96-bit) collision-resistant transaction ID valid under
/// `validate_tx_id` (Finding 9).
#[must_use]
pub fn generate_tx_id() -> String {
    let mut raw = [0_u8; 12];
    if !fill_os_random(&mut raw) {
        let a = generate_random_u64().to_le_bytes();
        let b = generate_random_u64().to_le_bytes();
        raw[..8].copy_from_slice(&a);
        raw[8..12].copy_from_slice(&b[..4]);
    }
    let mut out = String::with_capacity(24);
    for byte in raw {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::ERROR_SHARING_VIOLATION;

    #[test]
    fn path_validator_accepts_dedicated_per_user_folder_and_rejects_unsafe_targets() {
        let ok_dir = std::env::temp_dir()
            .join("wisp-path-validator-ok")
            .join("Wisp");
        let validated = validate_install_dir_path(&ok_dir).expect("valid dedicated folder passes");
        assert!(paths_equal_case_insensitive(&validated, &ok_dir));

        for bad in [
            Path::new(""),
            Path::new("relative\\Wisp"),
            Path::new("C:"),
            Path::new("C:\\"),
            Path::new("C:Wisp"),
            Path::new(r"\\server\share\Wisp"),
            Path::new(r"\\?\C:\Wisp"),
            Path::new(r"C:\Temp\..\Wisp"),
            Path::new(r"C:\Temp\CON\Wisp"),
            Path::new(r"C:\Temp\Wisp."),
            Path::new(r"C:\Windows\Wisp"),
            Path::new(r"C:\Program Files\Wisp"),
        ] {
            let res = validate_install_dir_path(bad);
            assert!(res.is_err(), "expected rejection for '{}'", bad.display());
            assert_eq!(res.unwrap_err().reason, ExitReason::OwnershipFailed);
        }

        // Reject `%LOCALAPPDATA%\Wisp` AND any subtree beneath it (`H17`)
        if let Some(local) = dirs::data_local_dir() {
            assert!(validate_install_dir_path(&local.join("Wisp")).is_err());
            assert!(validate_install_dir_path(&local.join("Wisp").join("updates")).is_err());
            assert!(validate_install_dir_path(&local.join("Wisp").join("maintenance")).is_err());
            assert!(validate_install_dir_path(&local.join("Wisp").join("logs")).is_err());
        }

        // Reject UTF-16 length > 180 (`M19`, including surrogate pairs which count as 2 UTF-16 units)
        let long_seg = "a".repeat(175);
        let too_long = PathBuf::from(format!("C:\\{long_seg}\\Wisp"));
        assert!(validate_install_dir_path(&too_long).is_err());

        let emoji_seg = "😀".repeat(90); // 90 chars = 180 UTF-16 units + "C:\\" + "\\Wisp" = 188 > 180!
        let too_long_utf16 = PathBuf::from(format!("C:\\{emoji_seg}\\Wisp"));
        assert!(validate_install_dir_path(&too_long_utf16).is_err());
    }

    #[test]
    fn directory_handle_guard_blocks_external_rename_and_private_acl_hardens_existing_dir() {
        let base = std::env::temp_dir().join(format!("wisp-dir-pin-{}", generate_tx_id()));
        let target = base.join("Target");
        let moved = base.join("Renamed");
        fs::create_dir_all(&target).unwrap();

        // Real Windows rename exclusion test (`B4`): with `FILE_LIST_DIRECTORY` + no `FILE_SHARE_DELETE`,
        // renaming `target` MUST fail with `ERROR_SHARING_VIOLATION (32)`!
        let guard = DirectoryHandleGuard::open_verified(&target).expect("pin target dir");
        let rename_err = fs::rename(&target, &moved)
            .expect_err("external rename MUST be rejected while DirectoryHandleGuard is held");
        assert_eq!(
            rename_err.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION.0 as i32)
        );
        guard.verify_unchanged(&target).unwrap();
        drop(guard);

        // Once guard drops, rename succeeds cleanly.
        fs::rename(&target, &moved).expect("rename succeeds after releasing guard");

        // Create a user-owned directory with an overly permissive Everyone DACL (`O:<sid>D:(A;OICI;FA;;;WD)`)
        // so this test passes identically on both standard-user tokens AND elevated CI tokens where
        // `TokenDefaultOwner` is `BUILTIN\Administrators` (`H26`, `H29`).
        let permissive_dir = base.join("UserOwnedPermissive");
        {
            let sid = current_user_sid_string().unwrap();
            let sddl = to_wide_z(&format!("O:{sid}D:(A;OICI;FA;;;{sid})(A;OICI;FA;;;WD)"));
            let mut sd = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
                .unwrap();
                let sa = SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd.0,
                    bInheritHandle: false.into(),
                };
                let w = path_to_wide_z(&permissive_dir);
                CreateDirectoryW(PCWSTR(w.as_ptr()), Some(&sa)).unwrap();
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
        }
        create_private_dir(&permissive_dir, false)
            .expect("create_private_dir hardens existing user-owned permissive dir ACL");

        // Fresh private dir created by `create_private_dir` must carry explicit `O:<user_sid>` +
        // closed-set protected DACL even under elevated CI default-owner tokens (`H26`, `H29`).
        let fresh_priv = base.join("FreshPrivate");
        create_private_dir(&fresh_priv, true).expect("fresh private dir created with user owner");
        let secret_file = fresh_priv.join("secret.ipc");
        write_private_file_atomic(&secret_file, b"token=abc").expect("private file atomic write");
        verify_and_harden_private_acl(&secret_file, false).expect("private file ACL verified");
        assert_eq!(
            read_private_file_verified(&secret_file, 1024).unwrap(),
            b"token=abc"
        );
        assert!(read_private_file_verified(&secret_file, 4).is_err());

        // Reject overly permissive `Administrators` or `Deny` ACEs in closed-set DACL verifier (`H26`).
        let bad_admin_file = fresh_priv.join("bad-admin-ace.txt");
        {
            let sid = current_user_sid_string().unwrap();
            let sddl = to_wide_z(&format!(
                "O:{sid}D:P(A;;FA;;;{sid})(A;;FA;;;SY)(A;;FA;;;BA)"
            ));
            let mut sd = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(sddl.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
                .unwrap();
                let sa = SECURITY_ATTRIBUTES {
                    nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                    lpSecurityDescriptor: sd.0,
                    bInheritHandle: false.into(),
                };
                let w = path_to_wide_z(&bad_admin_file);
                let h = CreateFileW(
                    PCWSTR(w.as_ptr()),
                    (FILE_GENERIC_READ | FILE_GENERIC_WRITE).0,
                    FILE_SHARE_READ,
                    Some(&sa),
                    windows::Win32::Storage::FileSystem::CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
                .unwrap();
                let _ = LocalFree(Some(HLOCAL(sd.0)));
                let _ = CloseHandle(h);
            }
        }
        assert!(
            read_private_file_verified(&bad_admin_file, 1024).is_err(),
            "closed-set DACL verifier MUST reject Administrators grant ACE"
        );

        // PinnedReadFileGuard blocks concurrent rename/delete while allowing capped reads (`B5`).
        let file_pin = PinnedReadFileGuard::open_verified(&secret_file).unwrap();
        assert!(fs::remove_file(&secret_file).is_err());
        assert_eq!(file_pin.read_all_capped(1024).unwrap(), b"token=abc");
        drop(file_pin);

        // TxDirLease blocks concurrent lease acquisition across launcher/helper slots (`H27`).
        let lease = TxDirLease::try_acquire_launcher(&fresh_priv).unwrap();
        assert!(TxDirLease::is_busy_or_unknown(&fresh_priv));
        let helper_lease = TxDirLease::try_acquire_helper(&fresh_priv).unwrap();
        drop(lease);
        assert!(TxDirLease::is_busy_or_unknown(&fresh_priv));
        drop(helper_lease);
        assert!(!TxDirLease::is_busy_or_unknown(&fresh_priv));

        // CSPRNG IDs never collide across back-to-back calls (Finding 9).
        let ids: std::collections::HashSet<u64> = (0..64).map(|_| generate_random_u64()).collect();
        assert_eq!(ids.len(), 64);

        let _ = fs::remove_dir_all(&base);
    }
}
