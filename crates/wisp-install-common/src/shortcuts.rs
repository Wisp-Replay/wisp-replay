//! COM `IShellLinkW` shortcut management using `SHGetKnownFolderPath` (`FOLDERID_Programs` /
//! `FOLDERID_Desktop`), explicit COM apartment guards, manifest-driven creation, and
//! exact target + argument ownership verification so unrelated user shortcuts are NEVER
//! overwritten or deleted (`M15`).

use std::fs;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::System::Variant::{VT_EMPTY, VT_LPWSTR};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    SLGP_RAWPATH, ShellLink,
};
use windows_core::{GUID, Interface, PCWSTR};

/// `PKEY_Link_Arguments` (`{436F2667-14E2-4FEB-B30A-146C53B5B674}`, pid `100`): returns the full
/// untruncated Shell Link argument string without `IShellLinkW::GetArguments` buffer-truncation risk (`M30`).
const PKEY_LINK_ARGUMENTS: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x436f_2667_14e2_4feb_b30a_146c_53b5_b674),
    pid: 100,
};

use crate::identity::{ExitReason, InstallError, PRIMARY_EXE_NAME};
use crate::manifest::InstalledFileRecord;
use crate::paths::{
    files_share_same_ntfs_id, path_to_wide_z, paths_equal_case_insensitive,
    reject_reparse_points_in_ancestry, resolve_long_win_path, to_wide_z,
};

struct ComApartmentGuard;

impl ComApartmentGuard {
    fn init() -> Result<Self, InstallError> {
        // SAFETY: Single-threaded COM apartment initialization for `IShellLinkW`.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() {
            return Err(InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("Failed to initialize Windows COM apartment for shortcuts: {hr}"),
                hr.0 as u32,
            ));
        }
        Ok(Self)
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        // SAFETY: Balanced with successful `CoInitializeEx` in `ComApartmentGuard::init`.
        unsafe {
            CoUninitialize();
        }
    }
}

fn known_folder_path(folder_id: &GUID) -> Option<PathBuf> {
    // SAFETY: Standard Win32 `SHGetKnownFolderPath` freed via `CoTaskMemFree`.
    unsafe {
        let raw = SHGetKnownFolderPath(folder_id, KF_FLAG_DEFAULT, None).ok()?;
        let path_str = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0.cast()));
        path_str.map(PathBuf::from)
    }
}

#[must_use]
pub fn start_menu_wisp_dir() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_Programs).map(|p| p.join("Wisp"))
}

#[must_use]
pub fn desktop_shortcut_path() -> Option<PathBuf> {
    known_folder_path(&FOLDERID_Desktop).map(|p| p.join("Wisp.lnk"))
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ShortcutTargetInfo {
    target: PathBuf,
    args: String,
}

/// Read both the resolved target path AND full untruncated argument string of an existing `.lnk`
/// shortcut via `IPropertyStore(PKEY_Link_Arguments)` (`M15`, `M30`).
/// Returns `None` on ANY ambiguity, truncation, or read error so unrelated user shortcuts are
/// NEVER overwritten or deleted.
fn read_shortcut_info_in_com(lnk_path: &Path) -> Option<ShortcutTargetInfo> {
    let lnk_w = path_to_wide_z(lnk_path);
    // SAFETY: Valid COM apartment active in caller; read-only `IPersistFile::Load`, `GetPath`,
    // and `IPropertyStore::GetValue(PKEY_Link_Arguments)` cleared via `PropVariantClear`.
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let persist: IPersistFile = link.cast().ok()?;
        persist.Load(PCWSTR(lnk_w.as_ptr()), STGM_READ).ok()?;

        let mut path_buf = [0_u16; 4096];
        link.GetPath(&mut path_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .ok()?;
        let path_end = path_buf.iter().position(|&c| c == 0)?;
        if path_end >= path_buf.len() - 1 {
            // Potential silent buffer truncation -> treat as ambiguous (`None`).
            return None;
        }
        let target = String::from_utf16(&path_buf[..path_end]).ok()?;
        if target.trim().is_empty() {
            return None;
        }

        // Read FULL untruncated arguments via Shell Property Store (`PKEY_Link_Arguments`).
        // `IShellLinkW::GetArguments` truncates silently at the caller's fixed buffer length;
        // `IPropertyStore` allocates the exact full string or returns `VT_EMPTY` when empty.
        let store: IPropertyStore = link.cast().ok()?;
        let mut pv = store.GetValue(&PKEY_LINK_ARGUMENTS).ok()?;
        let args_res = if pv.Anonymous.Anonymous.vt == VT_EMPTY {
            Some(String::new())
        } else if pv.Anonymous.Anonymous.vt == VT_LPWSTR {
            let ptr = pv.Anonymous.Anonymous.Anonymous.pwszVal;
            if ptr.is_null() {
                Some(String::new())
            } else {
                ptr.to_string().ok().map(|s| s.trim().to_string())
            }
        } else {
            None
        };
        let _ = PropVariantClear(&mut pv);
        let args = args_res?;

        Some(ShortcutTargetInfo {
            target: PathBuf::from(target.trim()),
            args,
        })
    }
}

/// Compare two Windows shortcut target paths using verified NTFS file identity when both exist,
/// plus canonical `GetLongPathNameW` normalization so Windows 8.3 short paths (`ADMINI~1` vs
/// `Administrator`) expand consistently during COM Shell Link readback (`H2`).
fn shortcut_targets_match(actual: &Path, expected: &Path) -> bool {
    if paths_equal_case_insensitive(actual, expected) {
        return true;
    }
    if files_share_same_ntfs_id(actual, expected) {
        return true;
    }
    let long_a = resolve_long_win_path(actual);
    let long_b = resolve_long_win_path(expected);
    paths_equal_case_insensitive(&long_a, &long_b)
}

/// Check whether an existing `.lnk` shortcut is strictly owned by Wisp for `(expected_target, expected_args)`
/// (also allowing legacy Inno Setup `unins000.exe` with expected Inno uninstall args for `Uninstall Wisp.lnk`).
fn shortcut_is_owned(
    info: &ShortcutTargetInfo,
    install_dir: &Path,
    expected_target: &Path,
    expected_args: &str,
    allow_legacy_unins: bool,
) -> bool {
    if shortcut_targets_match(&info.target, expected_target)
        && info.args.eq_ignore_ascii_case(expected_args.trim())
    {
        return true;
    }
    if allow_legacy_unins
        && shortcut_targets_match(&info.target, &install_dir.join("unins000.exe"))
        && (info.args.is_empty()
            || info.args.eq_ignore_ascii_case("/SILENT")
            || info.args.eq_ignore_ascii_case("/VERYSILENT"))
    {
        return true;
    }
    false
}

/// Returns `true` if a Desktop `Wisp.lnk` exists and strictly points to `install_dir\wisp.exe` with empty args.
#[must_use]
pub fn has_owned_desktop_shortcut(install_dir: &Path) -> bool {
    let Some(lnk) = desktop_shortcut_path() else {
        return false;
    };
    if !lnk.is_file() {
        return false;
    }
    let Ok(_com) = ComApartmentGuard::init() else {
        return false;
    };
    let expected_exe = install_dir.join(PRIMARY_EXE_NAME);
    read_shortcut_info_in_com(&lnk)
        .is_some_and(|info| shortcut_is_owned(&info, install_dir, &expected_exe, "", false))
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ShortcutWriteOutcome {
    Written,
    PreservedForeign(String),
}

#[allow(clippy::too_many_arguments)]
fn create_owned_shell_shortcut_in_com(
    lnk_path: &Path,
    install_dir: &Path,
    target_path: &Path,
    args: &str,
    working_dir: &Path,
    description: &str,
    icon_path: &Path,
    allow_legacy_unins: bool,
) -> Result<ShortcutWriteOutcome, InstallError> {
    if let Some(parent) = lnk_path.parent() {
        reject_reparse_points_in_ancestry(parent)?;
        fs::create_dir_all(parent).map_err(|e| {
            InstallError::new(
                ExitReason::IntegrationFailed,
                format!(
                    "Failed creating shortcut folder '{}': {e}",
                    parent.display()
                ),
            )
        })?;
    }
    reject_reparse_points_in_ancestry(lnk_path)?;

    // M15 / H2: Never overwrite an existing unrelated shortcut — preserve it and return a
    // non-fatal warning rather than stranding a committed installation!
    if lnk_path.exists() {
        let owned = read_shortcut_info_in_com(lnk_path).is_some_and(|info| {
            shortcut_is_owned(&info, install_dir, target_path, args, allow_legacy_unins)
        });
        if !owned {
            return Ok(ShortcutWriteOutcome::PreservedForeign(format!(
                "Preserved existing unrelated shortcut '{}' (target/arguments do not match Wisp).",
                lnk_path.display()
            )));
        }
    }

    let canonical_target = resolve_long_win_path(target_path);
    let canonical_work = resolve_long_win_path(working_dir);
    let canonical_icon = resolve_long_win_path(icon_path);
    let target_w = path_to_wide_z(&canonical_target);
    let args_w = to_wide_z(args);
    let work_w = path_to_wide_z(&canonical_work);
    let desc_w = to_wide_z(description);
    let icon_w = path_to_wide_z(&canonical_icon);
    let lnk_w = path_to_wide_z(lnk_path);

    // SAFETY: Active COM apartment in caller; standard `IShellLinkW` + `IPersistFile::Save`.
    unsafe {
        let link: IShellLinkW =
            CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| {
                InstallError::with_win32(
                    ExitReason::IntegrationFailed,
                    format!("CoCreateInstance(ShellLink) failed: {e}"),
                    e.code().0 as u32,
                )
            })?;
        link.SetPath(PCWSTR(target_w.as_ptr())).map_err(|e| {
            InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("IShellLinkW::SetPath failed: {e}"),
                e.code().0 as u32,
            )
        })?;
        if !args.is_empty() {
            link.SetArguments(PCWSTR(args_w.as_ptr())).map_err(|e| {
                InstallError::with_win32(
                    ExitReason::IntegrationFailed,
                    format!("IShellLinkW::SetArguments failed: {e}"),
                    e.code().0 as u32,
                )
            })?;
        }
        link.SetWorkingDirectory(PCWSTR(work_w.as_ptr()))
            .map_err(|e| {
                InstallError::with_win32(
                    ExitReason::IntegrationFailed,
                    format!("IShellLinkW::SetWorkingDirectory failed: {e}"),
                    e.code().0 as u32,
                )
            })?;
        link.SetDescription(PCWSTR(desc_w.as_ptr())).map_err(|e| {
            InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("IShellLinkW::SetDescription failed: {e}"),
                e.code().0 as u32,
            )
        })?;
        link.SetIconLocation(PCWSTR(icon_w.as_ptr()), 0)
            .map_err(|e| {
                InstallError::with_win32(
                    ExitReason::IntegrationFailed,
                    format!("IShellLinkW::SetIconLocation failed: {e}"),
                    e.code().0 as u32,
                )
            })?;
        let persist: IPersistFile = link.cast().map_err(|e| {
            InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("QueryInterface(IPersistFile) failed: {e}"),
                e.code().0 as u32,
            )
        })?;
        persist.Save(PCWSTR(lnk_w.as_ptr()), true).map_err(|e| {
            InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("IPersistFile::Save('{}') failed: {e}", lnk_path.display()),
                e.code().0 as u32,
            )
        })?;
    }

    // M30 / H2: Reopen the saved shortcut and verify target file identity (handling 8.3 short-path
    // expansion cleanly) AND exact untruncated arguments via `PKEY_Link_Arguments`!
    let verified = read_shortcut_info_in_com(lnk_path).ok_or_else(|| {
        InstallError::new(
            ExitReason::IntegrationFailed,
            format!(
                "Saved shortcut '{}' could not be reopened for readback verification.",
                lnk_path.display()
            ),
        )
    })?;
    if !shortcut_targets_match(&verified.target, target_path)
        || !verified.args.eq_ignore_ascii_case(args.trim())
    {
        return Err(InstallError::new(
            ExitReason::IntegrationFailed,
            format!(
                "Saved shortcut '{}' failed target/arguments readback verification (got target='{}', args_len={}).",
                lnk_path.display(),
                verified.target.display(),
                verified.args.len()
            ),
        ));
    }
    Ok(ShortcutWriteOutcome::Written)
}

/// Create Start Menu shortcuts (and optional Desktop shortcut) strictly driven by the committed
/// payload inventory into explicit destination directories (`H2`: testable directly on temp dirs
/// with real COM `IShellLinkW`, including 8.3 short paths and foreign shortcut preservation!).
pub fn sync_install_shortcuts_in_dirs(
    install_dir: &Path,
    committed_files: &[InstalledFileRecord],
    desktop_shortcut: bool,
    start_menu_dir: Option<&Path>,
    desktop_lnk: Option<&Path>,
) -> Result<Vec<String>, InstallError> {
    let _com = ComApartmentGuard::init()?;
    let exe_path = install_dir.join(PRIMARY_EXE_NAME);
    let bat_path = install_dir.join("run-encoder-check.bat");
    let has_encoder_bat = committed_files
        .iter()
        .any(|f| f.name.eq_ignore_ascii_case("run-encoder-check.bat"));
    let mut warnings = Vec::new();

    if let Some(start_menu_dir) = start_menu_dir {
        if let ShortcutWriteOutcome::PreservedForeign(w) = create_owned_shell_shortcut_in_com(
            &start_menu_dir.join("Wisp.lnk"),
            install_dir,
            &exe_path,
            "",
            install_dir,
            "Wisp Instant Replay Recorder",
            &exe_path,
            false,
        )? {
            warnings.push(w);
        }
        let enc_lnk = start_menu_dir.join("Wisp Hardware Encoder Check.lnk");
        if has_encoder_bat {
            if let ShortcutWriteOutcome::PreservedForeign(w) = create_owned_shell_shortcut_in_com(
                &enc_lnk,
                install_dir,
                &bat_path,
                "",
                install_dir,
                "Probe NVIDIA/AMD/Intel hardware video encoders",
                &exe_path,
                false,
            )? {
                warnings.push(w);
            }
        } else if enc_lnk.is_file()
            && read_shortcut_info_in_com(&enc_lnk)
                .is_some_and(|i| shortcut_is_owned(&i, install_dir, &bat_path, "", false))
        {
            fs::remove_file(&enc_lnk).map_err(|e| {
                InstallError::new(
                    ExitReason::IntegrationFailed,
                    format!(
                        "Failed removing stale shortcut '{}': {e}",
                        enc_lnk.display()
                    ),
                )
            })?;
        }
        if let ShortcutWriteOutcome::PreservedForeign(w) = create_owned_shell_shortcut_in_com(
            &start_menu_dir.join("Uninstall Wisp.lnk"),
            install_dir,
            &exe_path,
            "--uninstall",
            install_dir,
            "Uninstall Wisp from this PC",
            &exe_path,
            true,
        )? {
            warnings.push(w);
        }
    }

    if let Some(desktop_lnk) = desktop_lnk {
        if desktop_shortcut {
            if let ShortcutWriteOutcome::PreservedForeign(w) = create_owned_shell_shortcut_in_com(
                desktop_lnk,
                install_dir,
                &exe_path,
                "",
                install_dir,
                "Wisp Instant Replay Recorder",
                &exe_path,
                false,
            )? {
                warnings.push(w);
            }
        } else if desktop_lnk.is_file()
            && read_shortcut_info_in_com(desktop_lnk)
                .is_some_and(|i| shortcut_is_owned(&i, install_dir, &exe_path, "", false))
        {
            fs::remove_file(desktop_lnk).map_err(|e| {
                InstallError::new(
                    ExitReason::IntegrationFailed,
                    format!(
                        "Failed removing Desktop shortcut '{}': {e}",
                        desktop_lnk.display()
                    ),
                )
            })?;
        }
    }

    Ok(warnings)
}

/// Create Start Menu shortcuts (and optional Desktop shortcut) strictly driven by the committed
/// payload inventory, preserving any unrelated user shortcuts as non-fatal warnings (`M15`, `H2`).
pub fn sync_install_shortcuts(
    install_dir: &Path,
    committed_files: &[InstalledFileRecord],
    desktop_shortcut: bool,
) -> Result<Vec<String>, InstallError> {
    let sm = start_menu_wisp_dir();
    let dl = desktop_shortcut_path();
    sync_install_shortcuts_in_dirs(
        install_dir,
        committed_files,
        desktop_shortcut,
        sm.as_deref(),
        dl.as_deref(),
    )
}

/// Remove ONLY owned Wisp shortcuts whose `.lnk` target AND arguments match Wisp, then remove
/// `start_menu_dir` ONLY if it is empty (`M15`, `H2`).
pub fn remove_owned_shortcuts_in_dirs(
    install_dir: &Path,
    start_menu_dir: Option<&Path>,
    desktop_lnk: Option<&Path>,
) -> Result<Vec<String>, InstallError> {
    let _com = ComApartmentGuard::init()?;
    let exe_path = install_dir.join(PRIMARY_EXE_NAME);
    let bat_path = install_dir.join("run-encoder-check.bat");
    let mut first_err: Option<InstallError> = None;
    let mut warnings = Vec::new();

    if let Some(start_menu_dir) = start_menu_dir
        && start_menu_dir.is_dir()
    {
        reject_reparse_points_in_ancestry(start_menu_dir)?;
        let specs: [(&str, &Path, &str, bool); 3] = [
            ("Wisp.lnk", &exe_path, "", false),
            ("Wisp Hardware Encoder Check.lnk", &bat_path, "", false),
            ("Uninstall Wisp.lnk", &exe_path, "--uninstall", true),
        ];
        for (name, exp_target, exp_args, allow_legacy) in specs {
            let lnk = start_menu_dir.join(name);
            if lnk.is_file() {
                let owned = read_shortcut_info_in_com(&lnk).is_some_and(|i| {
                    shortcut_is_owned(&i, install_dir, exp_target, exp_args, allow_legacy)
                });
                if owned {
                    if let Err(e) = fs::remove_file(&lnk)
                        && first_err.is_none()
                    {
                        first_err = Some(InstallError::new(
                            ExitReason::IntegrationFailed,
                            format!("Failed removing shortcut '{}': {e}", lnk.display()),
                        ));
                    }
                } else {
                    warnings.push(format!(
                        "Preserved unrelated shortcut '{}' during uninstall.",
                        lnk.display()
                    ));
                }
            }
        }
        if fs::read_dir(start_menu_dir)
            .ok()
            .is_some_and(|mut it| it.next().is_none())
        {
            let _ = fs::remove_dir(start_menu_dir);
        }
    }

    if let Some(desktop_lnk) = desktop_lnk
        && desktop_lnk.is_file()
    {
        let owned = read_shortcut_info_in_com(desktop_lnk)
            .is_some_and(|i| shortcut_is_owned(&i, install_dir, &exe_path, "", false));
        if owned {
            if let Err(e) = fs::remove_file(desktop_lnk)
                && first_err.is_none()
            {
                first_err = Some(InstallError::new(
                    ExitReason::IntegrationFailed,
                    format!(
                        "Failed removing Desktop shortcut '{}': {e}",
                        desktop_lnk.display()
                    ),
                ));
            }
        } else {
            warnings.push(format!(
                "Preserved unrelated Desktop shortcut '{}' during uninstall.",
                desktop_lnk.display()
            ));
        }
    }

    if let Some(err) = first_err {
        Err(err)
    } else {
        Ok(warnings)
    }
}

/// Remove ONLY owned Wisp shortcuts whose `.lnk` target AND arguments match Wisp, then remove
/// the `Start Menu\Programs\Wisp` folder ONLY if it is empty (`M15`, `H2`).
pub fn remove_owned_shortcuts(install_dir: &Path) -> Result<Vec<String>, InstallError> {
    let sm = start_menu_wisp_dir();
    let dl = desktop_shortcut_path();
    remove_owned_shortcuts_in_dirs(install_dir, sm.as_deref(), dl.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::sha256_hex_bytes;
    use crate::paths::{generate_tx_id, path_to_wide_z};
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use windows::Win32::Storage::FileSystem::GetShortPathNameW;

    fn try_short_path(path: &Path) -> Option<PathBuf> {
        let wide = path_to_wide_z(path);
        let needed = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), None) };
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0_u16; needed as usize];
        let written = unsafe { GetShortPathNameW(PCWSTR(wide.as_ptr()), Some(&mut buf)) };
        if written == 0 || written as usize >= buf.len() {
            return None;
        }
        Some(PathBuf::from(OsString::from_wide(&buf[..written as usize])))
    }

    #[test]
    fn round5_h2_real_com_shortcuts_handle_short_paths_long_args_and_preserve_foreign_links() {
        let root =
            std::env::temp_dir().join(format!("wisp-com-shortcuts-long-name-{}", generate_tx_id()));
        let _ = fs::remove_dir_all(&root);
        let install_dir = root.join("InstallDirWithLongName");
        let sm_dir = root.join("StartMenuWisp");
        let desk_lnk = root.join("DesktopWisp.lnk");
        fs::create_dir_all(&install_dir).unwrap();

        let exe_bytes = b"MZ-fake-wisp-shortcut-target";
        let bat_bytes = b"@echo off\r\n";
        fs::write(install_dir.join(PRIMARY_EXE_NAME), exe_bytes).unwrap();
        fs::write(install_dir.join("run-encoder-check.bat"), bat_bytes).unwrap();

        let files = vec![
            InstalledFileRecord {
                name: PRIMARY_EXE_NAME.into(),
                sha256: sha256_hex_bytes(exe_bytes),
                size_bytes: exe_bytes.len() as u64,
            },
            InstalledFileRecord {
                name: "run-encoder-check.bat".into(),
                sha256: sha256_hex_bytes(bat_bytes),
                size_bytes: bat_bytes.len() as u64,
            },
        ];

        // Test BOTH regular path AND actual Windows 8.3 short path (when enabled on the volume)!
        let mut dirs_to_test = vec![install_dir.clone()];
        if let Some(short_dir) = try_short_path(&install_dir)
            && short_dir != install_dir
        {
            dirs_to_test.push(short_dir);
        }

        for test_install_dir in &dirs_to_test {
            let w = sync_install_shortcuts_in_dirs(
                test_install_dir,
                &files,
                true,
                Some(&sm_dir),
                Some(&desk_lnk),
            )
            .expect("sync_install_shortcuts_in_dirs must succeed even with 8.3 short paths");
            assert!(w.is_empty(), "unexpected warnings: {w:?}");
            assert!(sm_dir.join("Wisp.lnk").is_file());
            assert!(sm_dir.join("Uninstall Wisp.lnk").is_file());
            assert!(desk_lnk.is_file());

            // Also verify 1600-char arguments survive untruncated via IPropertyStore even through 8.3 paths!
            let long_args = "a".repeat(1600);
            let long_lnk = root.join("long-args.lnk");
            let target_exe = test_install_dir.join(PRIMARY_EXE_NAME);
            {
                let _com = ComApartmentGuard::init().unwrap();
                let outcome = create_owned_shell_shortcut_in_com(
                    &long_lnk,
                    test_install_dir,
                    &target_exe,
                    &long_args,
                    test_install_dir,
                    "Long Args Test",
                    &target_exe,
                    false,
                )
                .expect("1600-char shortcut creation + readback must succeed");
                assert_eq!(outcome, ShortcutWriteOutcome::Written);
            }
            let _ = fs::remove_file(&long_lnk);

            let rw =
                remove_owned_shortcuts_in_dirs(test_install_dir, Some(&sm_dir), Some(&desk_lnk))
                    .expect("remove_owned_shortcuts_in_dirs must clean all owned shortcuts");
            assert!(rw.is_empty(), "unexpected removal warnings: {rw:?}");
            assert!(!sm_dir.exists());
            assert!(!desk_lnk.exists());
        }

        // Foreign shortcut collision (same target exe but foreign args `--evil`) MUST be preserved
        // as a non-fatal warning (`Ok(warnings)`) rather than aborting installation or uninstall!
        {
            let _com = ComApartmentGuard::init().unwrap();
            let target_exe = install_dir.join(PRIMARY_EXE_NAME);
            assert_eq!(
                create_owned_shell_shortcut_in_com(
                    &desk_lnk,
                    &install_dir,
                    &target_exe,
                    "--evil-foreign-arg",
                    &install_dir,
                    "Foreign Link",
                    &target_exe,
                    false,
                )
                .unwrap(),
                ShortcutWriteOutcome::Written
            );
        }
        let sync_warnings = sync_install_shortcuts_in_dirs(
            &install_dir,
            &files,
            true,
            Some(&sm_dir),
            Some(&desk_lnk),
        )
        .expect("foreign desktop shortcut must be preserved as non-fatal warning");
        assert_eq!(sync_warnings.len(), 1);
        assert!(desk_lnk.is_file());
        {
            let _com = ComApartmentGuard::init().unwrap();
            let info = read_shortcut_info_in_com(&desk_lnk).unwrap();
            assert_eq!(info.args, "--evil-foreign-arg");
        }

        let rm_warnings =
            remove_owned_shortcuts_in_dirs(&install_dir, Some(&sm_dir), Some(&desk_lnk))
                .expect("uninstall must preserve foreign desktop shortcut");
        assert_eq!(rm_warnings.len(), 1);
        assert!(desk_lnk.is_file());

        let _ = fs::remove_dir_all(&root);
    }
}
