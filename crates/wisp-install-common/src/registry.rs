//! Hardened per-user Windows `HKCU` registry integration, fallible exact-type snapshot/restore
//! rollback support, complete readback verification, and OS/architecture validation (`B1`, `H30`).

use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_EXPAND_SZ,
    REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE, RRF_NOEXPAND, RRF_RT_ANY, RRF_RT_REG_DWORD,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteTreeW, RegDeleteValueW,
    RegGetValueW, RegOpenKeyExW, RegQueryInfoKeyW, RegSetValueExW,
};
use windows::Win32::System::SystemInformation::{
    GetNativeSystemInfo, PROCESSOR_ARCHITECTURE_AMD64, SYSTEM_INFO,
};
use windows_core::PCWSTR;

use crate::identity::{
    ExitReason, InstallError, LEGACY_INNO_UNINSTALL_SUBKEY, MAX_RUN_VALUE_UTF16_UNITS,
    MIN_WINDOWS_BUILD, PRIMARY_EXE_NAME, PROTOCOL_SUBKEY, RUN_SUBKEY, UNINSTALL_SUBKEY,
};
use crate::paths::{paths_equal_case_insensitive, to_wide_z, validate_install_dir_path};

mod serde_reg_bytes {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&BASE64_STD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum RawOrB64 {
            B64(String),
            Bytes(Vec<u8>),
        }
        match RawOrB64::deserialize(deserializer)? {
            RawOrB64::B64(s) => BASE64_STD.decode(s).map_err(serde::de::Error::custom),
            RawOrB64::Bytes(v) => Ok(v),
        }
    }
}

/// Exact registry value type and raw byte payload captured before mutation (`H30`, `B3`, `H6`).
/// Serialized as compact base64 (~3x smaller than JSON byte arrays) while remaining backward-compatible.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RegRawValue {
    pub reg_type: u32,
    #[serde(with = "serde_reg_bytes")]
    pub data: Vec<u8>,
}

impl RegRawValue {
    #[must_use]
    pub fn from_sz(value: &str) -> Self {
        let wide = to_wide_z(value);
        let mut data = Vec::with_capacity(wide.len() * 2);
        for unit in wide {
            data.extend_from_slice(&unit.to_le_bytes());
        }
        Self {
            reg_type: REG_SZ.0,
            data,
        }
    }

    #[must_use]
    pub fn from_expand_sz(value: &str) -> Self {
        let wide = to_wide_z(value);
        let mut data = Vec::with_capacity(wide.len() * 2);
        for unit in wide {
            data.extend_from_slice(&unit.to_le_bytes());
        }
        Self {
            reg_type: REG_EXPAND_SZ.0,
            data,
        }
    }

    #[must_use]
    pub fn from_dword(value: u32) -> Self {
        Self {
            reg_type: REG_DWORD.0,
            data: value.to_le_bytes().to_vec(),
        }
    }
}

/// Single per-value HKCU mutation intent recording old value AND exact expected post-image (`H6`).
/// Rollback restores `old_value` ONLY when the live value still matches `expected_new_value`
/// (preserving untouched entries and intervening third-party edits!).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HkcuValueMutation {
    pub subkey: String,
    pub value_name: String,
    pub old_value: Option<RegRawValue>,
    pub expected_new_value: Option<RegRawValue>,
}

/// Ordered per-transaction HKCU mutation plan captured under `MaintenanceLock` AFTER quiescence
/// and immediately before applying HKCU changes (`H6`).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct HkcuMutationPlan {
    /// Distinguishes a valid empty per-value plan (`recorded = true`, e.g. uninstall when nothing
    /// in HKCU belonged to this directory -> NO-OP rollback!) from a legacy pre-H6 evidence file
    /// (`recorded = false` -> fallback snapshot restore) (`H6`).
    #[serde(default)]
    pub recorded: bool,
    #[serde(default)]
    pub value_mutations: Vec<HkcuValueMutation>,
    /// Subkeys newly created by THIS transaction (ordered deepest-first); pruned on rollback ONLY
    /// when `RegQueryInfoKeyW` confirms zero remaining values and zero subkeys (`H6`).
    #[serde(default)]
    pub created_subkeys: Vec<String>,
}

impl HkcuMutationPlan {
    /// Returns `true` when this plan is authoritative for per-value rollback: either explicitly
    /// marked `recorded = true`, OR a populated legacy plan from before `recorded` existed whose
    /// recorded per-value mutations must still be honored so intervening third-party edits are
    /// NEVER clobbered by a broad snapshot restore (`H6`).
    #[must_use]
    pub fn has_authoritative_plan(&self) -> bool {
        self.recorded || !self.value_mutations.is_empty() || !self.created_subkeys.is_empty()
    }
}

/// Restorable exact snapshot of Wisp's per-user `HKCU` integration state captured fallibly prior
/// to ANY mutation (`B1`, `R4`, `H30`, Finding 7).
///
/// Tracks exact key presence AND exact `(reg_type, raw_bytes)` for every value touched by Wisp so
/// rollback restores ONLY changes this transaction made and NEVER deletes pre-existing keys or
/// unrelated third-party values!
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct HkcuSnapshot {
    #[serde(default)]
    pub run_key_existed: bool,
    #[serde(default)]
    pub run_wisp_raw: Option<RegRawValue>,
    #[serde(default)]
    pub run_legacy_clipping_raw: Option<RegRawValue>,

    pub protocol_present: bool,
    #[serde(default)]
    pub protocol_icon_key_existed: bool,
    #[serde(default)]
    pub protocol_command_key_existed: bool,
    #[serde(default)]
    pub protocol_default_raw: Option<RegRawValue>,
    #[serde(default)]
    pub protocol_url_marker_raw: Option<RegRawValue>,
    #[serde(default)]
    pub protocol_icon_raw: Option<RegRawValue>,
    #[serde(default)]
    pub protocol_command_raw: Option<RegRawValue>,

    pub uninstall_present: bool,
    #[serde(default)]
    pub uninstall_values_raw: Vec<(String, Option<RegRawValue>)>,

    // Convenience decoded views kept for isolated tests & display inspection.
    #[serde(default)]
    pub run_wisp: Option<String>,
    #[serde(default)]
    pub run_legacy_clipping: Option<String>,
    #[serde(default)]
    pub protocol_command: Option<String>,
    #[serde(default)]
    pub uninstall_display_name: Option<String>,
    #[serde(default)]
    pub uninstall_display_version: Option<String>,
    #[serde(default)]
    pub uninstall_install_location: Option<String>,
    #[serde(default)]
    pub uninstall_string: Option<String>,
    #[serde(default)]
    pub quiet_uninstall_string: Option<String>,
    #[serde(default)]
    pub uninstall_estimated_size: Option<u32>,
}

const TRACKED_UNINSTALL_VALUES: &[&str] = &[
    "DisplayName",
    "DisplayVersion",
    "Publisher",
    "DisplayIcon",
    "InstallLocation",
    "URLInfoAbout",
    "URLUpdateInfo",
    "HelpLink",
    "UninstallString",
    "QuietUninstallString",
    "EstimatedSize",
    "NoModify",
    "NoRepair",
];

/// Explicit registry read result distinguishing key/value absence from access or corruption errors (`H30`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RegReadResult<T> {
    Missing,
    Value(T),
}

/// Probe whether `HKCU\<subkey>` exists, returning `Ok(false)` ONLY for `ERROR_FILE_NOT_FOUND` /
/// `ERROR_PATH_NOT_FOUND` and propagating `ERROR_ACCESS_DENIED` or any other Win32 failure (`H30`).
pub fn probe_hkcu_key_exists(subkey: &str) -> Result<bool, InstallError> {
    let subkey_w = to_wide_z(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: Read-only `RegOpenKeyExW` existence check.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if rc.is_ok() {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        Ok(true)
    } else if rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
        Ok(false)
    } else {
        Err(InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegOpenKeyExW('{subkey}') failed while probing key presence."),
            rc.0,
        ))
    }
}

/// Read exact registry value type and raw bytes without collapsing read errors into absence (`H30`).
pub fn read_reg_raw_value_checked(
    root: HKEY,
    subkey: &str,
    value_name: &str,
) -> Result<RegReadResult<RegRawValue>, InstallError> {
    let subkey_w = to_wide_z(subkey);
    let val_w = to_wide_z(value_name);
    let mut reg_type = REG_VALUE_TYPE(0);
    let mut buf_bytes = 0_u32;

    // SAFETY: Read-only Win32 `RegGetValueW` with `RRF_RT_ANY | RRF_NOEXPAND` capturing exact
    // type (`REG_EXPAND_SZ` preserved verbatim without expanding `%VAR%`!) & raw byte length (`H6`).
    unsafe {
        let rc = RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(val_w.as_ptr()),
            RRF_RT_ANY | RRF_NOEXPAND,
            Some(&mut reg_type),
            None,
            Some(&mut buf_bytes),
        );
        if rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
            return Ok(RegReadResult::Missing);
        }
        if rc.is_err() {
            return Err(InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("RegGetValueW('{subkey}\\{value_name}') failed."),
                rc.0,
            ));
        }
        if buf_bytes > 65_536 {
            return Err(InstallError::new(
                ExitReason::IntegrationFailed,
                format!("Registry value '{subkey}\\{value_name}' exceeds 64 KiB snapshot limit."),
            ));
        }
        let mut data = vec![0_u8; buf_bytes as usize];
        let mut actual_bytes = buf_bytes;
        let rc2 = RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(val_w.as_ptr()),
            RRF_RT_ANY | RRF_NOEXPAND,
            Some(&mut reg_type),
            if data.is_empty() {
                None
            } else {
                Some(data.as_mut_ptr().cast())
            },
            Some(&mut actual_bytes),
        );
        if rc2 == ERROR_FILE_NOT_FOUND || rc2 == ERROR_PATH_NOT_FOUND {
            return Ok(RegReadResult::Missing);
        }
        if rc2.is_err() {
            return Err(InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("RegGetValueW('{subkey}\\{value_name}') data read failed."),
                rc2.0,
            ));
        }
        data.truncate(actual_bytes as usize);
        Ok(RegReadResult::Value(RegRawValue {
            reg_type: reg_type.0,
            data,
        }))
    }
}

/// Strictly read a `REG_SZ` string via `RegGetValueW`, explicitly propagating non-NotFound errors (`H30`).
pub fn read_reg_sz_checked(
    root: HKEY,
    subkey: &str,
    value_name: &str,
) -> Result<RegReadResult<String>, InstallError> {
    let subkey_w = to_wide_z(subkey);
    let val_w = to_wide_z(value_name);
    let mut buf_bytes = 0_u32;

    // SAFETY: Read-only Win32 `RegGetValueW` query with strict `RRF_RT_REG_SZ`.
    unsafe {
        let rc = RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(val_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut buf_bytes),
        );
        if rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
            return Ok(RegReadResult::Missing);
        }
        if rc.is_err() {
            return Err(InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("RegGetValueW('{subkey}\\{value_name}') failed."),
                rc.0,
            ));
        }
        if !(2..=32_768).contains(&buf_bytes) || !buf_bytes.is_multiple_of(2) {
            return Err(InstallError::new(
                ExitReason::IntegrationFailed,
                format!("Registry value '{subkey}\\{value_name}' has invalid UTF-16 byte size."),
            ));
        }
        let mut buf = vec![0_u16; (buf_bytes as usize) / 2];
        let mut actual_bytes = buf_bytes;
        let rc2 = RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(val_w.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut actual_bytes),
        );
        if rc2 == ERROR_FILE_NOT_FOUND || rc2 == ERROR_PATH_NOT_FOUND {
            return Ok(RegReadResult::Missing);
        }
        if rc2.is_err() {
            return Err(InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("RegGetValueW('{subkey}\\{value_name}') data read failed."),
                rc2.0,
            ));
        }
        if actual_bytes < 2 || !actual_bytes.is_multiple_of(2) {
            return Err(InstallError::new(
                ExitReason::IntegrationFailed,
                format!("Registry value '{subkey}\\{value_name}' returned truncated UTF-16."),
            ));
        }
        let units = (actual_bytes as usize / 2).min(buf.len());
        let slice = &buf[..units];
        let body = slice.strip_suffix(&[0]).unwrap_or(slice);
        if body.contains(&0) {
            return Err(InstallError::new(
                ExitReason::IntegrationFailed,
                format!("Registry value '{subkey}\\{value_name}' contains embedded NUL."),
            ));
        }
        let decoded = String::from_utf16(body).map_err(|_| {
            InstallError::new(
                ExitReason::IntegrationFailed,
                format!("Registry value '{subkey}\\{value_name}' contains invalid UTF-16."),
            )
        })?;
        Ok(RegReadResult::Value(decoded))
    }
}

/// Strictly read a `REG_DWORD`, propagating non-NotFound errors (`H30`).
pub fn read_reg_dword_checked(
    root: HKEY,
    subkey: &str,
    value_name: &str,
) -> Result<RegReadResult<u32>, InstallError> {
    let subkey_w = to_wide_z(subkey);
    let val_w = to_wide_z(value_name);
    let mut val = 0_u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: Read-only Win32 `RegGetValueW` query with strict `RRF_RT_REG_DWORD`.
    let rc = unsafe {
        RegGetValueW(
            root,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR(val_w.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut val).cast()),
            Some(&mut size),
        )
    };
    if rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
        return Ok(RegReadResult::Missing);
    }
    if rc.is_err() {
        return Err(InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegGetValueW(DWORD '{subkey}\\{value_name}') failed."),
            rc.0,
        ));
    }
    if size != 4 {
        return Err(InstallError::new(
            ExitReason::IntegrationFailed,
            format!(
                "Registry DWORD '{subkey}\\{value_name}' returned unexpected byte length {size}."
            ),
        ));
    }
    Ok(RegReadResult::Value(val))
}

/// Strictly read a `REG_SZ` string via `RegGetValueW` (returns `None` if absent or malformed).
pub fn read_reg_sz_strict(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
    match read_reg_sz_checked(root, subkey, value_name) {
        Ok(RegReadResult::Value(s)) => Some(s),
        _ => None,
    }
}

fn read_reg_sz_nonempty(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
    let s = read_reg_sz_strict(root, subkey, value_name)?;
    let trimmed = s.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn decode_raw_sz_opt(raw: Option<&RegRawValue>) -> Option<String> {
    let v = raw?;
    if (v.reg_type != REG_SZ.0 && v.reg_type != REG_EXPAND_SZ.0)
        || v.data.len() < 2
        || !v.data.len().is_multiple_of(2)
    {
        return None;
    }
    let units: Vec<u16> = v
        .data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let body = units.strip_suffix(&[0]).unwrap_or(&units);
    String::from_utf16(body).ok()
}

fn decode_raw_dword_opt(raw: Option<&RegRawValue>) -> Option<u32> {
    let v = raw?;
    if v.reg_type != REG_DWORD.0 || v.data.len() != 4 {
        return None;
    }
    Some(u32::from_le_bytes([
        v.data[0], v.data[1], v.data[2], v.data[3],
    ]))
}

/// Strictly verify Windows x64 architecture and Windows 10 22H2+ (build >= 19045).
pub fn check_windows_compatibility() -> Result<u32, InstallError> {
    let mut si = SYSTEM_INFO::default();
    // SAFETY: Standard Win32 read-only architecture query.
    unsafe {
        GetNativeSystemInfo(&mut si);
    }
    let arch = unsafe { si.Anonymous.Anonymous.wProcessorArchitecture };
    if arch != PROCESSOR_ARCHITECTURE_AMD64 {
        return Err(InstallError::new(
            ExitReason::UnsupportedOs,
            "Wisp requires 64-bit Windows (x64).",
        ));
    }

    let raw_build = read_reg_sz_nonempty(
        HKEY_LOCAL_MACHINE,
        "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion",
        "CurrentBuildNumber",
    )
    .ok_or_else(|| {
        InstallError::new(
            ExitReason::UnsupportedOs,
            "Unable to verify Windows build number from registry.",
        )
    })?;
    let build = raw_build.parse::<u32>().map_err(|_| {
        InstallError::new(
            ExitReason::UnsupportedOs,
            format!("Unrecognized Windows build number '{raw_build}'."),
        )
    })?;
    if build < MIN_WINDOWS_BUILD {
        return Err(InstallError::new(
            ExitReason::UnsupportedOs,
            format!(
                "Wisp requires Windows 10 22H2 (build {MIN_WINDOWS_BUILD}) or Windows 11. Detected build {build}."
            ),
        ));
    }
    Ok(build)
}

/// Read the validated registered installation directory from native `Uninstall\Wisp`.
pub fn read_native_registered_install_location() -> Option<PathBuf> {
    let loc = read_reg_sz_nonempty(HKEY_CURRENT_USER, UNINSTALL_SUBKEY, "InstallLocation")?;
    validate_install_dir_path(Path::new(&loc)).ok()
}

/// Read the validated registered `UninstallString` from native `Uninstall\Wisp`.
pub fn read_native_uninstall_string() -> Option<String> {
    read_reg_sz_nonempty(HKEY_CURRENT_USER, UNINSTALL_SUBKEY, "UninstallString")
}

/// Read the validated registered installation directory from Wisp's legacy Inno Setup key.
pub fn read_legacy_inno_install_location() -> Option<PathBuf> {
    let loc = read_reg_sz_nonempty(
        HKEY_CURRENT_USER,
        LEGACY_INNO_UNINSTALL_SUBKEY,
        "InstallLocation",
    )?;
    validate_install_dir_path(Path::new(&loc)).ok()
}

/// Checked version of legacy Inno lookup propagating Win32 access errors (`H30`).
pub fn read_legacy_inno_install_location_checked() -> Result<Option<PathBuf>, InstallError> {
    match read_reg_sz_checked(
        HKEY_CURRENT_USER,
        LEGACY_INNO_UNINSTALL_SUBKEY,
        "InstallLocation",
    )? {
        RegReadResult::Missing => Ok(None),
        RegReadResult::Value(loc) => {
            let trimmed = loc.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(validate_install_dir_path(Path::new(trimmed)).ok())
            }
        }
    }
}

/// Read the best validated existing installation directory (native first, then verified legacy Inno).
pub fn read_existing_install_location() -> Option<PathBuf> {
    read_native_registered_install_location().or_else(read_legacy_inno_install_location)
}

/// Check whether `HKCU\...\Run\Wisp` currently points at `install_dir\wisp.exe` (propagating errors, `H30`).
pub fn is_autostart_registered_for_dir_checked(install_dir: &Path) -> Result<bool, InstallError> {
    match read_reg_sz_checked(HKEY_CURRENT_USER, RUN_SUBKEY, "Wisp")? {
        RegReadResult::Missing => Ok(false),
        RegReadResult::Value(cmd) => Ok(command_line_targets_exe(
            &cmd,
            &install_dir.join(PRIMARY_EXE_NAME),
        )),
    }
}

/// Check whether `HKCU\...\Run\Wisp` currently points at `install_dir\wisp.exe`.
#[must_use]
pub fn is_autostart_registered_for_dir(install_dir: &Path) -> bool {
    is_autostart_registered_for_dir_checked(install_dir).unwrap_or(false)
}

/// Check whether a quoted/unquoted registry command line begins with `expected_exe`.
#[must_use]
pub fn command_line_targets_exe(cmd: &str, expected_exe: &Path) -> bool {
    let trimmed = cmd.trim();
    let exe_part = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else {
        trimmed.split_whitespace().next().unwrap_or("")
    };
    if exe_part.is_empty() {
        return false;
    }
    paths_equal_case_insensitive(Path::new(exe_part), expected_exe)
}

fn opt_raw(res: RegReadResult<RegRawValue>) -> Option<RegRawValue> {
    match res {
        RegReadResult::Missing => None,
        RegReadResult::Value(v) => Some(v),
    }
}

/// Fallibly capture a complete exact-type restorable snapshot of Wisp's `HKCU` integration keys
/// BEFORE any mutation (`B1`, `R4`, `H30`, Finding 7). Propagates all non-NotFound Win32 errors.
pub fn capture_hkcu_snapshot() -> Result<HkcuSnapshot, InstallError> {
    let proto_icon_subkey = format!("{PROTOCOL_SUBKEY}\\DefaultIcon");
    let proto_cmd_subkey = format!("{PROTOCOL_SUBKEY}\\shell\\open\\command");

    let run_key_existed = probe_hkcu_key_exists(RUN_SUBKEY)?;
    let run_wisp_raw = if run_key_existed {
        opt_raw(read_reg_raw_value_checked(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            "Wisp",
        )?)
    } else {
        None
    };
    let run_legacy_clipping_raw = if run_key_existed {
        opt_raw(read_reg_raw_value_checked(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            "ClippingVidApp",
        )?)
    } else {
        None
    };

    let protocol_present = probe_hkcu_key_exists(PROTOCOL_SUBKEY)?;
    let protocol_icon_key_existed = if protocol_present {
        probe_hkcu_key_exists(&proto_icon_subkey)?
    } else {
        false
    };
    let protocol_command_key_existed = if protocol_present {
        probe_hkcu_key_exists(&proto_cmd_subkey)?
    } else {
        false
    };
    let protocol_default_raw = if protocol_present {
        opt_raw(read_reg_raw_value_checked(
            HKEY_CURRENT_USER,
            PROTOCOL_SUBKEY,
            "",
        )?)
    } else {
        None
    };
    let protocol_url_marker_raw = if protocol_present {
        opt_raw(read_reg_raw_value_checked(
            HKEY_CURRENT_USER,
            PROTOCOL_SUBKEY,
            "URL Protocol",
        )?)
    } else {
        None
    };
    let protocol_icon_raw = if protocol_icon_key_existed {
        opt_raw(read_reg_raw_value_checked(
            HKEY_CURRENT_USER,
            &proto_icon_subkey,
            "",
        )?)
    } else {
        None
    };
    let protocol_command_raw = if protocol_command_key_existed {
        opt_raw(read_reg_raw_value_checked(
            HKEY_CURRENT_USER,
            &proto_cmd_subkey,
            "",
        )?)
    } else {
        None
    };

    let uninstall_present = probe_hkcu_key_exists(UNINSTALL_SUBKEY)?;
    let mut uninstall_values_raw = Vec::with_capacity(TRACKED_UNINSTALL_VALUES.len());
    if uninstall_present {
        for &name in TRACKED_UNINSTALL_VALUES {
            let v = opt_raw(read_reg_raw_value_checked(
                HKEY_CURRENT_USER,
                UNINSTALL_SUBKEY,
                name,
            )?);
            uninstall_values_raw.push((name.to_string(), v));
        }
    }

    let find_u = |k: &str| {
        uninstall_values_raw
            .iter()
            .find(|(n, _)| n == k)
            .and_then(|(_, v)| v.as_ref())
    };

    Ok(HkcuSnapshot {
        run_key_existed,
        run_wisp: decode_raw_sz_opt(run_wisp_raw.as_ref()),
        run_legacy_clipping: decode_raw_sz_opt(run_legacy_clipping_raw.as_ref()),
        run_wisp_raw,
        run_legacy_clipping_raw,
        protocol_present,
        protocol_icon_key_existed,
        protocol_command_key_existed,
        protocol_command: decode_raw_sz_opt(protocol_command_raw.as_ref()),
        protocol_default_raw,
        protocol_url_marker_raw,
        protocol_icon_raw,
        protocol_command_raw,
        uninstall_present,
        uninstall_display_name: decode_raw_sz_opt(find_u("DisplayName")),
        uninstall_display_version: decode_raw_sz_opt(find_u("DisplayVersion")),
        uninstall_install_location: decode_raw_sz_opt(find_u("InstallLocation")),
        uninstall_string: decode_raw_sz_opt(find_u("UninstallString")),
        quiet_uninstall_string: decode_raw_sz_opt(find_u("QuietUninstallString")),
        uninstall_estimated_size: decode_raw_dword_opt(find_u("EstimatedSize")),
        uninstall_values_raw,
    })
}

fn reg_set_raw(hkey: HKEY, name: &str, raw: &RegRawValue) -> Result<(), InstallError> {
    let name_w = to_wide_z(name);
    // SAFETY: Restores exact captured registry value type and raw byte payload.
    unsafe {
        RegSetValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            Some(0),
            REG_VALUE_TYPE(raw.reg_type),
            Some(&raw.data),
        )
    }
    .ok()
    .map_err(|e| {
        InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegSetValueExW('{name}') raw restore failed: {e}"),
            e.code().0 as u32,
        )
    })
}

fn reg_set_sz(hkey: HKEY, name: &str, value: &str) -> Result<(), InstallError> {
    let name_w = to_wide_z(name);
    let val_w = to_wide_z(value);
    let bytes = unsafe { std::slice::from_raw_parts(val_w.as_ptr().cast::<u8>(), val_w.len() * 2) };
    // SAFETY: Valid open HKCU registry key and NUL-terminated UTF-16 value buffer.
    unsafe { RegSetValueExW(hkey, PCWSTR(name_w.as_ptr()), Some(0), REG_SZ, Some(bytes)) }
        .ok()
        .map_err(|e| {
            InstallError::with_win32(
                ExitReason::IntegrationFailed,
                format!("RegSetValueExW('{name}') failed: {e}"),
                e.code().0 as u32,
            )
        })
}

fn reg_set_dword(hkey: HKEY, name: &str, value: u32) -> Result<(), InstallError> {
    let name_w = to_wide_z(name);
    let bytes = value.to_le_bytes();
    // SAFETY: Valid open HKCU registry key and 4-byte little-endian DWORD slice.
    unsafe {
        RegSetValueExW(
            hkey,
            PCWSTR(name_w.as_ptr()),
            Some(0),
            REG_DWORD,
            Some(&bytes),
        )
    }
    .ok()
    .map_err(|e| {
        InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegSetValueExW('{name}') failed: {e}"),
            e.code().0 as u32,
        )
    })
}

fn reg_delete_value_checked(hkey: HKEY, name: &str) -> Result<(), InstallError> {
    let name_w = to_wide_z(name);
    // SAFETY: Valid open HKCU registry key.
    let err = unsafe { RegDeleteValueW(hkey, PCWSTR(name_w.as_ptr())) };
    if err.is_ok() || err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
        Ok(())
    } else {
        Err(InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegDeleteValueW('{name}') failed."),
            err.0,
        ))
    }
}

fn reg_delete_tree_checked(subkey: &str) -> Result<(), InstallError> {
    let tree_w = to_wide_z(subkey);
    // SAFETY: Deletes owned HKCU subkey tree, reporting non-NotFound errors explicitly (`R4`).
    let err = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(tree_w.as_ptr())) };
    if err.is_ok() || err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
        Ok(())
    } else {
        Err(InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegDeleteTreeW('{subkey}') failed."),
            err.0,
        ))
    }
}

/// Delete an HKCU subkey ONLY if `RegQueryInfoKeyW` confirms it has ZERO values and ZERO subkeys
/// (`H6`: never loses unrelated values or third-party subkeys!).
pub fn reg_delete_key_if_empty_checked(subkey: &str) -> Result<bool, InstallError> {
    let subkey_w = to_wide_z(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: Opens existing HKCU subkey read-only to inspect subkey/value counts.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
    };
    if rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
        return Ok(false);
    }
    if rc.is_err() {
        return Err(InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegOpenKeyExW('{subkey}') failed while checking if key is empty."),
            rc.0,
        ));
    }
    let mut num_subkeys = 0_u32;
    let mut num_values = 0_u32;
    let qrc = unsafe {
        RegQueryInfoKeyW(
            hkey,
            None,
            None,
            None,
            Some(&mut num_subkeys),
            None,
            None,
            Some(&mut num_values),
            None,
            None,
            None,
            None,
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if qrc.is_err() {
        return Err(InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegQueryInfoKeyW('{subkey}') failed."),
            qrc.0,
        ));
    }
    if num_subkeys > 0 || num_values > 0 {
        return Ok(false);
    }
    // SAFETY: Leaf-only `RegDeleteKeyW` refuses non-empty subkey trees at the kernel level too.
    let drc = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr())) };
    if drc.is_ok() {
        Ok(true)
    } else if drc == ERROR_FILE_NOT_FOUND || drc == ERROR_PATH_NOT_FOUND {
        Ok(false)
    } else {
        // Re-check if an unrelated subkey appeared concurrently before failing.
        let mut h2 = HKEY::default();
        if unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                Some(0),
                KEY_READ,
                &mut h2,
            )
        }
        .is_ok()
        {
            let mut sk2 = 0_u32;
            let mut val2 = 0_u32;
            let _ = unsafe {
                RegQueryInfoKeyW(
                    h2,
                    None,
                    None,
                    None,
                    Some(&mut sk2),
                    None,
                    None,
                    Some(&mut val2),
                    None,
                    None,
                    None,
                    None,
                )
            };
            unsafe {
                let _ = RegCloseKey(h2);
            }
            if sk2 > 0 || val2 > 0 {
                return Ok(false);
            }
        }
        Err(InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegDeleteKeyW('{subkey}') failed."),
            drc.0,
        ))
    }
}

fn prefixed_subkey(prefix: &str, rel: &str) -> String {
    if prefix.is_empty() {
        rel.to_string()
    } else {
        format!("{prefix}\\{rel}")
    }
}

fn with_created_hkcu_key(
    subkey: &str,
    f: impl FnOnce(HKEY) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let subkey_w = to_wide_z(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: Creates/opens per-user HKCU subkey without admin privileges.
    unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    }
    .ok()
    .map_err(|e| {
        InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegCreateKeyExW('{subkey}') failed: {e}"),
            e.code().0 as u32,
        )
    })?;
    let res = f(hkey);
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    res
}

fn with_existing_hkcu_key_write(
    subkey: &str,
    f: impl FnOnce(HKEY) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let subkey_w = to_wide_z(subkey);
    let mut hkey = HKEY::default();
    // SAFETY: Opens existing HKCU subkey strictly for value rollback without creating new keys.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            Some(0),
            KEY_WRITE,
            &mut hkey,
        )
    };
    if rc == ERROR_FILE_NOT_FOUND || rc == ERROR_PATH_NOT_FOUND {
        return Ok(());
    }
    if rc.is_err() {
        return Err(InstallError::with_win32(
            ExitReason::IntegrationFailed,
            format!("RegOpenKeyExW('{subkey}') failed during rollback."),
            rc.0,
        ));
    }
    let res = f(hkey);
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    res
}

fn restore_optional_raw(
    hkey: HKEY,
    name: &str,
    raw: Option<&RegRawValue>,
) -> Result<(), InstallError> {
    if let Some(v) = raw {
        reg_set_raw(hkey, name, v)
    } else {
        reg_delete_value_checked(hkey, name)
    }
}

/// Strictly validate every subkey, value name, reg type, and target-path binding in an
/// `HkcuMutationPlan` against the exact closed Wisp HKCU schema before applying or restoring (`M1`, `H6`).
pub fn validate_hkcu_mutation_plan_under(
    root_prefix: &str,
    plan: &HkcuMutationPlan,
    install_dir: &Path,
    is_uninstall: bool,
) -> Result<(), InstallError> {
    let run_key = prefixed_subkey(root_prefix, RUN_SUBKEY);
    let proto_key = prefixed_subkey(root_prefix, PROTOCOL_SUBKEY);
    let proto_icon = format!("{proto_key}\\DefaultIcon");
    let proto_shell = format!("{proto_key}\\shell");
    let proto_open = format!("{proto_key}\\shell\\open");
    let proto_cmd = format!("{proto_key}\\shell\\open\\command");
    let uninst_key = prefixed_subkey(root_prefix, UNINSTALL_SUBKEY);
    let allowed_subkeys = [
        run_key.as_str(),
        proto_key.as_str(),
        proto_icon.as_str(),
        proto_shell.as_str(),
        proto_open.as_str(),
        proto_cmd.as_str(),
        uninst_key.as_str(),
    ];
    let expected_exe = install_dir.join(PRIMARY_EXE_NAME);
    let exe_str = expected_exe.to_string_lossy().into_owned();
    let app_dir = install_dir.to_string_lossy().into_owned();
    let expected_icon = format!("\"{exe_str}\",0");
    let expected_proto_cmd = format!("\"{exe_str}\" --auth-callback \"%1\"");
    let expected_run_cmd = format!("\"{exe_str}\" --minimized");
    let expected_uninst_cmd = format!("\"{exe_str}\" --uninstall");
    let expected_quiet_cmd = format!("\"{exe_str}\" --uninstall --silent");

    for subkey in &plan.created_subkeys {
        if is_uninstall {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Uninstall HKCU mutation plan must not list created_subkeys.",
            ));
        }
        if !allowed_subkeys
            .iter()
            .any(|ok| ok.eq_ignore_ascii_case(subkey))
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!("HKCU mutation plan references unrecognized created subkey '{subkey}'."),
            ));
        }
    }

    let mut seen_pairs = std::collections::HashSet::new();
    for m in &plan.value_mutations {
        let pair_key = (
            m.subkey.to_ascii_lowercase(),
            m.value_name.to_ascii_lowercase(),
        );
        if !seen_pairs.insert(pair_key) {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "HKCU mutation plan contains duplicate entry '{}\\{}'.",
                    m.subkey, m.value_name
                ),
            ));
        }
        if let Some(ref old) = m.old_value
            && old.data.len() > 65_536
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "HKCU mutation plan old_value for '{}\\{}' exceeds 64 KiB cap.",
                    m.subkey, m.value_name
                ),
            ));
        }
        if let Some(ref new_v) = m.expected_new_value
            && new_v.data.len() > 65_536
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "HKCU mutation plan expected_new_value for '{}\\{}' exceeds 64 KiB cap.",
                    m.subkey, m.value_name
                ),
            ));
        }
        if is_uninstall && m.expected_new_value.is_some() {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Uninstall HKCU mutation plan must not write new value for '{}\\{}'.",
                    m.subkey, m.value_name
                ),
            ));
        }

        let name = m.value_name.as_str();
        if m.subkey.eq_ignore_ascii_case(&run_key) {
            if !name.eq_ignore_ascii_case("Wisp") && !name.eq_ignore_ascii_case("ClippingVidApp") {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!("HKCU mutation plan references disallowed Run value '{name}'."),
                ));
            }
            if let Some(ref new_v) = m.expected_new_value
                && (!name.eq_ignore_ascii_case("Wisp")
                    || *new_v != RegRawValue::from_sz(&expected_run_cmd))
            {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!("HKCU mutation plan has unexpected Run post-image for '{name}'."),
                ));
            }
        } else if m.subkey.eq_ignore_ascii_case(&proto_key) {
            if !name.is_empty() && !name.eq_ignore_ascii_case("URL Protocol") {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!("HKCU mutation plan references disallowed protocol value '{name}'."),
                ));
            }
            if let Some(ref new_v) = m.expected_new_value {
                let want = if name.is_empty() {
                    RegRawValue::from_sz("URL:Wisp Protocol")
                } else {
                    RegRawValue::from_sz("")
                };
                if *new_v != want {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!("HKCU mutation plan has unexpected protocol value for '{name}'."),
                    ));
                }
            }
        } else if m.subkey.eq_ignore_ascii_case(&proto_icon) {
            if !name.is_empty() {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!("HKCU mutation plan references disallowed DefaultIcon value '{name}'."),
                ));
            }
            if let Some(ref new_v) = m.expected_new_value
                && *new_v != RegRawValue::from_sz(&expected_icon)
            {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    "HKCU mutation plan DefaultIcon post-image disagrees with install_dir.",
                ));
            }
        } else if m.subkey.eq_ignore_ascii_case(&proto_cmd) {
            if !name.is_empty() {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "HKCU mutation plan references disallowed protocol command value '{name}'."
                    ),
                ));
            }
            if let Some(ref new_v) = m.expected_new_value
                && *new_v != RegRawValue::from_sz(&expected_proto_cmd)
            {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    "HKCU mutation plan protocol command post-image disagrees with install_dir.",
                ));
            }
        } else if m.subkey.eq_ignore_ascii_case(&uninst_key) {
            if !TRACKED_UNINSTALL_VALUES
                .iter()
                .any(|ok| ok.eq_ignore_ascii_case(name))
            {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!("HKCU mutation plan references disallowed Uninstall value '{name}'."),
                ));
            }
            if let Some(ref new_v) = m.expected_new_value {
                let valid_post = match name {
                    "DisplayName" => *new_v == RegRawValue::from_sz("Wisp"),
                    "Publisher" => *new_v == RegRawValue::from_sz("Wisp"),
                    "DisplayIcon" => *new_v == RegRawValue::from_sz(&expected_icon),
                    "InstallLocation" => *new_v == RegRawValue::from_sz(&app_dir),
                    "URLInfoAbout" => *new_v == RegRawValue::from_sz("https://wispreplay.com"),
                    "URLUpdateInfo" => {
                        *new_v == RegRawValue::from_sz("https://wispreplay.com/changelog")
                    }
                    "HelpLink" => *new_v == RegRawValue::from_sz("https://discord.gg/mf5Be7eR25"),
                    "UninstallString" => *new_v == RegRawValue::from_sz(&expected_uninst_cmd),
                    "QuietUninstallString" => *new_v == RegRawValue::from_sz(&expected_quiet_cmd),
                    "DisplayVersion" => {
                        new_v.reg_type == REG_SZ.0 && decode_raw_sz_opt(Some(new_v)).is_some()
                    }
                    "EstimatedSize" => new_v.reg_type == REG_DWORD.0 && new_v.data.len() == 4,
                    "NoModify" | "NoRepair" => *new_v == RegRawValue::from_dword(1),
                    _ => false,
                };
                if !valid_post {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "HKCU mutation plan has unexpected Uninstall post-image for '{name}'."
                        ),
                    ));
                }
            }
        } else {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "HKCU mutation plan references unrecognized subkey '{}'.",
                    m.subkey
                ),
            ));
        }
    }
    Ok(())
}

pub fn validate_hkcu_mutation_plan(
    plan: &HkcuMutationPlan,
    install_dir: &Path,
    is_uninstall: bool,
) -> Result<(), InstallError> {
    validate_hkcu_mutation_plan_under("", plan, install_dir, is_uninstall)
}

/// Single authoritative per-value compare-and-swap decision shared identically between production
/// Win32 HKCU application (`apply_hkcu_mutation_plan_checked_under`) and the isolated test adapter
/// (`IsolatedTestEnv::apply_isolated_plan_checked`) (`H6`, Round-8 Low #1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HkcuMutationDecision {
    /// Live value already equals `expected_new_value` -> idempotent no-op.
    AlreadyApplied,
    /// Live value still matches planned `old_value` -> apply `expected_new_value`.
    Apply,
    /// Planned removal (`expected_new_value == None`) encountered an external edit -> skip to preserve it.
    SkipExternalEditOnRemoval,
    /// Planned write encountered a concurrent external edit -> fail closed with `IntegrationFailed`.
    Conflict,
}

#[must_use]
pub fn evaluate_hkcu_mutation_decision(
    current: Option<&RegRawValue>,
    m: &HkcuValueMutation,
) -> HkcuMutationDecision {
    if current == m.expected_new_value.as_ref() {
        return HkcuMutationDecision::AlreadyApplied;
    }
    if current == m.old_value.as_ref() {
        return HkcuMutationDecision::Apply;
    }
    if m.expected_new_value.is_none() {
        return HkcuMutationDecision::SkipExternalEditOnRemoval;
    }
    HkcuMutationDecision::Conflict
}

/// Apply a validated `HkcuMutationPlan` ONLY while every target value's live HKCU state still
/// matches its planned `old_value` (or already matches `expected_new_value`), preventing silent
/// clobbering of concurrent edits that landed between planning and apply (`H6`).
pub fn apply_hkcu_mutation_plan_checked_under(
    root_prefix: &str,
    plan: &HkcuMutationPlan,
    install_dir: &Path,
    is_uninstall: bool,
) -> Result<(), InstallError> {
    validate_hkcu_mutation_plan_under(root_prefix, plan, install_dir, is_uninstall)?;
    for m in &plan.value_mutations {
        let current = opt_raw(read_reg_raw_value_checked(
            HKEY_CURRENT_USER,
            &m.subkey,
            &m.value_name,
        )?);
        match evaluate_hkcu_mutation_decision(current.as_ref(), m) {
            HkcuMutationDecision::AlreadyApplied
            | HkcuMutationDecision::SkipExternalEditOnRemoval => continue,
            HkcuMutationDecision::Conflict => {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    format!(
                        "HKCU value '{}\\{}' changed concurrently between planning and registration; aborting safely to preserve external edits.",
                        m.subkey, m.value_name
                    ),
                ));
            }
            HkcuMutationDecision::Apply => {}
        }
        match &m.expected_new_value {
            Some(new_v) => {
                with_created_hkcu_key(&m.subkey, |hkey| reg_set_raw(hkey, &m.value_name, new_v))?;
                let readback = opt_raw(read_reg_raw_value_checked(
                    HKEY_CURRENT_USER,
                    &m.subkey,
                    &m.value_name,
                )?);
                if readback.as_ref() != Some(new_v) {
                    return Err(InstallError::new(
                        ExitReason::IntegrationFailed,
                        format!(
                            "HKCU value '{}\\{}' failed post-write readback verification.",
                            m.subkey, m.value_name
                        ),
                    ));
                }
            }
            None => {
                with_existing_hkcu_key_write(&m.subkey, |hkey| {
                    reg_delete_value_checked(hkey, &m.value_name)
                })?;
                let readback = opt_raw(read_reg_raw_value_checked(
                    HKEY_CURRENT_USER,
                    &m.subkey,
                    &m.value_name,
                )?);
                if readback.is_some() {
                    return Err(InstallError::new(
                        ExitReason::IntegrationFailed,
                        format!(
                            "HKCU value '{}\\{}' remained present after deletion.",
                            m.subkey, m.value_name
                        ),
                    ));
                }
            }
        }
    }

    if is_uninstall && !plan.value_mutations.is_empty() {
        let proto_key = prefixed_subkey(root_prefix, PROTOCOL_SUBKEY);
        let proto_icon = format!("{proto_key}\\DefaultIcon");
        let proto_shell = format!("{proto_key}\\shell");
        let proto_open = format!("{proto_key}\\shell\\open");
        let proto_cmd = format!("{proto_key}\\shell\\open\\command");
        let uninst_key = prefixed_subkey(root_prefix, UNINSTALL_SUBKEY);
        let touched_proto = plan
            .value_mutations
            .iter()
            .any(|m| m.subkey.eq_ignore_ascii_case(&proto_cmd));
        let touched_uninst = plan
            .value_mutations
            .iter()
            .any(|m| m.subkey.eq_ignore_ascii_case(&uninst_key));
        if touched_proto {
            for sk in [
                proto_cmd.as_str(),
                proto_open.as_str(),
                proto_shell.as_str(),
                proto_icon.as_str(),
                proto_key.as_str(),
            ] {
                let _ = reg_delete_key_if_empty_checked(sk)?;
            }
        }
        if touched_uninst {
            let _ = reg_delete_key_if_empty_checked(&uninst_key)?;
        }
    }
    Ok(())
}

/// Restore ONLY per-value HKCU changes owned by this transaction (`H6`):
/// - For every recorded `HkcuValueMutation`: restores `old_value` ONLY when the live value still
///   equals `expected_new_value` (or is already equal to `old_value`), NEVER overwriting untouched
///   values (like a foreign `ClippingVidApp`) or intervening third-party edits!
/// - Prunes ONLY `created_subkeys` (deepest-first) and ONLY when `RegQueryInfoKeyW` confirms they
///   contain zero remaining values and zero subkeys!
pub fn restore_hkcu_mutations(plan: &HkcuMutationPlan) -> Result<(), InstallError> {
    let mut first_err: Option<InstallError> = None;

    for m in &plan.value_mutations {
        let current = match read_reg_raw_value_checked(HKEY_CURRENT_USER, &m.subkey, &m.value_name)
        {
            Ok(res) => opt_raw(res),
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
                continue;
            }
        };
        if current == m.old_value {
            // Already matches pre-transaction state (e.g. crash before this write landed).
            continue;
        }
        if current != m.expected_new_value {
            // Intervening unrelated modification detected — preserve external change (`H6`)!
            continue;
        }
        let restore_res = match &m.old_value {
            Some(old) => {
                with_created_hkcu_key(&m.subkey, |hkey| reg_set_raw(hkey, &m.value_name, old))
            }
            None => with_existing_hkcu_key_write(&m.subkey, |hkey| {
                reg_delete_value_checked(hkey, &m.value_name)
            }),
        };
        if let Err(e) = restore_res
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }

    for subkey in &plan.created_subkeys {
        if let Err(e) = reg_delete_key_if_empty_checked(subkey)
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }

    if let Some(err) = first_err {
        Err(err)
    } else {
        Ok(())
    }
}

/// Restore a previously captured exact-type `HkcuSnapshot` during legacy fallback rollback (`R4`, `H30`, `H6`).
/// Preserves pre-existing keys and unrelated values; prunes ONLY empty keys (NEVER `RegDeleteTreeW`).
pub fn restore_hkcu_snapshot(snap: &HkcuSnapshot) -> Result<(), InstallError> {
    if snap.run_key_existed || snap.run_wisp_raw.is_some() || snap.run_legacy_clipping_raw.is_some()
    {
        with_created_hkcu_key(RUN_SUBKEY, |hkey| {
            restore_optional_raw(hkey, "Wisp", snap.run_wisp_raw.as_ref())?;
            restore_optional_raw(
                hkey,
                "ClippingVidApp",
                snap.run_legacy_clipping_raw.as_ref(),
            )
        })?;
    } else {
        with_existing_hkcu_key_write(RUN_SUBKEY, |hkey| {
            reg_delete_value_checked(hkey, "Wisp")?;
            reg_delete_value_checked(hkey, "ClippingVidApp")
        })?;
    }

    let proto_icon_subkey = format!("{PROTOCOL_SUBKEY}\\DefaultIcon");
    let proto_shell_subkey = format!("{PROTOCOL_SUBKEY}\\shell");
    let proto_open_subkey = format!("{PROTOCOL_SUBKEY}\\shell\\open");
    let proto_cmd_subkey = format!("{PROTOCOL_SUBKEY}\\shell\\open\\command");
    if snap.protocol_present {
        with_created_hkcu_key(PROTOCOL_SUBKEY, |hkey| {
            restore_optional_raw(hkey, "", snap.protocol_default_raw.as_ref())?;
            restore_optional_raw(hkey, "URL Protocol", snap.protocol_url_marker_raw.as_ref())
        })?;
        if snap.protocol_icon_key_existed {
            with_created_hkcu_key(&proto_icon_subkey, |hkey| {
                restore_optional_raw(hkey, "", snap.protocol_icon_raw.as_ref())
            })?;
        } else {
            with_existing_hkcu_key_write(&proto_icon_subkey, |hkey| {
                reg_delete_value_checked(hkey, "")
            })?;
            let _ = reg_delete_key_if_empty_checked(&proto_icon_subkey)?;
        }
        if snap.protocol_command_key_existed {
            with_created_hkcu_key(&proto_cmd_subkey, |hkey| {
                restore_optional_raw(hkey, "", snap.protocol_command_raw.as_ref())
            })?;
        } else {
            with_existing_hkcu_key_write(&proto_cmd_subkey, |hkey| {
                reg_delete_value_checked(hkey, "")
            })?;
            let _ = reg_delete_key_if_empty_checked(&proto_cmd_subkey)?;
            let _ = reg_delete_key_if_empty_checked(&proto_open_subkey)?;
            let _ = reg_delete_key_if_empty_checked(&proto_shell_subkey)?;
        }
    } else {
        with_existing_hkcu_key_write(&proto_cmd_subkey, |hkey| reg_delete_value_checked(hkey, ""))?;
        with_existing_hkcu_key_write(&proto_icon_subkey, |hkey| {
            reg_delete_value_checked(hkey, "")
        })?;
        with_existing_hkcu_key_write(PROTOCOL_SUBKEY, |hkey| {
            reg_delete_value_checked(hkey, "")?;
            reg_delete_value_checked(hkey, "URL Protocol")
        })?;
        for sk in [
            proto_cmd_subkey.as_str(),
            proto_open_subkey.as_str(),
            proto_shell_subkey.as_str(),
            proto_icon_subkey.as_str(),
            PROTOCOL_SUBKEY,
        ] {
            let _ = reg_delete_key_if_empty_checked(sk)?;
        }
    }

    if snap.uninstall_present {
        with_created_hkcu_key(UNINSTALL_SUBKEY, |hkey| {
            for &name in TRACKED_UNINSTALL_VALUES {
                let captured = snap
                    .uninstall_values_raw
                    .iter()
                    .find(|(n, _)| n == name)
                    .and_then(|(_, v)| v.as_ref());
                restore_optional_raw(hkey, name, captured)?;
            }
            Ok(())
        })?;
    } else {
        with_existing_hkcu_key_write(UNINSTALL_SUBKEY, |hkey| {
            for &name in TRACKED_UNINSTALL_VALUES {
                reg_delete_value_checked(hkey, name)?;
            }
            Ok(())
        })?;
        let _ = reg_delete_key_if_empty_checked(UNINSTALL_SUBKEY)?;
    }
    Ok(())
}

/// Plan exact per-value HKCU mutations for `register_native_hkcu` immediately BEFORE mutation
/// under `MaintenanceLock` and AFTER quiescence (`H6`), parameterized by `root_prefix` so tests
/// exercise the real Win32 registry code on disposable HKCU keys without polluting live Wisp keys.
pub fn plan_native_hkcu_registration_under(
    root_prefix: &str,
    install_dir: &Path,
    version: &str,
    installed_bytes: u64,
    autostart: bool,
) -> Result<HkcuMutationPlan, InstallError> {
    let run_key = prefixed_subkey(root_prefix, RUN_SUBKEY);
    let proto_key = prefixed_subkey(root_prefix, PROTOCOL_SUBKEY);
    let proto_icon = format!("{proto_key}\\DefaultIcon");
    let proto_shell = format!("{proto_key}\\shell");
    let proto_open = format!("{proto_key}\\shell\\open");
    let proto_cmd = format!("{proto_key}\\shell\\open\\command");
    let uninst_key = prefixed_subkey(root_prefix, UNINSTALL_SUBKEY);

    let app_dir = install_dir.to_string_lossy().into_owned();
    let exe_path = install_dir.join(PRIMARY_EXE_NAME);
    let exe_str = exe_path.to_string_lossy().into_owned();
    let run_cmd = format!("\"{exe_str}\" --minimized");
    if run_cmd.encode_utf16().count() > MAX_RUN_VALUE_UTF16_UNITS {
        return Err(InstallError::new(
            ExitReason::IntegrationFailed,
            format!(
                "Auto-start command exceeds Windows 260-unit HKCU\\Run limit ({} UTF-16 units).",
                run_cmd.encode_utf16().count()
            ),
        ));
    }

    let mut value_mutations = Vec::new();
    let mut created_subkeys = Vec::new();

    // Record ONLY keys this transaction will actually create (deepest-first for empty-only pruning).
    let run_existed = probe_hkcu_key_exists(&run_key)?;
    let proto_existed = probe_hkcu_key_exists(&proto_key)?;
    let proto_icon_existed = if proto_existed {
        probe_hkcu_key_exists(&proto_icon)?
    } else {
        false
    };
    let proto_shell_existed = if proto_existed {
        probe_hkcu_key_exists(&proto_shell)?
    } else {
        false
    };
    let proto_open_existed = if proto_shell_existed {
        probe_hkcu_key_exists(&proto_open)?
    } else {
        false
    };
    let proto_cmd_existed = if proto_open_existed {
        probe_hkcu_key_exists(&proto_cmd)?
    } else {
        false
    };
    let uninst_existed = probe_hkcu_key_exists(&uninst_key)?;

    // Only touch `Run\ClippingVidApp` if it currently targets OUR `wisp.exe`! Never record/touch a foreign value!
    let legacy_clipping_raw = if run_existed {
        opt_raw(read_reg_raw_value_checked(
            HKEY_CURRENT_USER,
            &run_key,
            "ClippingVidApp",
        )?)
    } else {
        None
    };
    let legacy_clipping_owned = decode_raw_sz_opt(legacy_clipping_raw.as_ref())
        .is_some_and(|cmd| command_line_targets_exe(&cmd, &exe_path));
    if legacy_clipping_owned {
        value_mutations.push(HkcuValueMutation {
            subkey: run_key.clone(),
            value_name: "ClippingVidApp".into(),
            old_value: legacy_clipping_raw,
            expected_new_value: None,
        });
    }

    // Only touch `Run\Wisp` if enabling autostart OR removing an existing entry owned by OUR dir!
    let run_wisp_raw = if run_existed {
        opt_raw(read_reg_raw_value_checked(
            HKEY_CURRENT_USER,
            &run_key,
            "Wisp",
        )?)
    } else {
        None
    };
    let current_run_owned = decode_raw_sz_opt(run_wisp_raw.as_ref())
        .is_some_and(|cmd| command_line_targets_exe(&cmd, &exe_path));
    if autostart {
        value_mutations.push(HkcuValueMutation {
            subkey: run_key.clone(),
            value_name: "Wisp".into(),
            old_value: run_wisp_raw,
            expected_new_value: Some(RegRawValue::from_sz(&run_cmd)),
        });
    } else if current_run_owned {
        value_mutations.push(HkcuValueMutation {
            subkey: run_key.clone(),
            value_name: "Wisp".into(),
            old_value: run_wisp_raw,
            expected_new_value: None,
        });
    }
    if !run_existed && (autostart || legacy_clipping_owned || current_run_owned) {
        created_subkeys.push(run_key);
    }

    let expected_proto_cmd = format!("\"{exe_str}\" --auth-callback \"%1\"");
    let expected_icon = format!("\"{exe_str}\",0");
    let proto_entries: [(&str, &str, RegRawValue, bool); 4] = [
        (
            &proto_key,
            "",
            RegRawValue::from_sz("URL:Wisp Protocol"),
            proto_existed,
        ),
        (
            &proto_key,
            "URL Protocol",
            RegRawValue::from_sz(""),
            proto_existed,
        ),
        (
            &proto_icon,
            "",
            RegRawValue::from_sz(&expected_icon),
            proto_icon_existed,
        ),
        (
            &proto_cmd,
            "",
            RegRawValue::from_sz(&expected_proto_cmd),
            proto_cmd_existed,
        ),
    ];
    for (sk, name, new_val, key_existed) in proto_entries {
        let old_val = if key_existed {
            opt_raw(read_reg_raw_value_checked(HKEY_CURRENT_USER, sk, name)?)
        } else {
            None
        };
        value_mutations.push(HkcuValueMutation {
            subkey: sk.to_string(),
            value_name: name.to_string(),
            old_value: old_val,
            expected_new_value: Some(new_val),
        });
    }
    if !proto_cmd_existed {
        created_subkeys.push(proto_cmd);
    }
    if !proto_open_existed {
        created_subkeys.push(proto_open);
    }
    if !proto_shell_existed {
        created_subkeys.push(proto_shell);
    }
    if !proto_icon_existed {
        created_subkeys.push(proto_icon);
    }
    if !proto_existed {
        created_subkeys.push(proto_key);
    }

    let size_kb = u32::try_from(installed_bytes.div_ceil(1024)).unwrap_or(u32::MAX);
    let expected_uninstall = format!("\"{exe_str}\" --uninstall");
    let expected_quiet = format!("\"{exe_str}\" --uninstall --silent");
    let uninst_entries: [(&str, RegRawValue); 13] = [
        ("DisplayName", RegRawValue::from_sz("Wisp")),
        ("DisplayVersion", RegRawValue::from_sz(version)),
        ("Publisher", RegRawValue::from_sz("Wisp")),
        ("DisplayIcon", RegRawValue::from_sz(&expected_icon)),
        ("InstallLocation", RegRawValue::from_sz(&app_dir)),
        (
            "URLInfoAbout",
            RegRawValue::from_sz("https://wispreplay.com"),
        ),
        (
            "URLUpdateInfo",
            RegRawValue::from_sz("https://wispreplay.com/changelog"),
        ),
        (
            "HelpLink",
            RegRawValue::from_sz("https://discord.gg/mf5Be7eR25"),
        ),
        ("UninstallString", RegRawValue::from_sz(&expected_uninstall)),
        (
            "QuietUninstallString",
            RegRawValue::from_sz(&expected_quiet),
        ),
        ("EstimatedSize", RegRawValue::from_dword(size_kb)),
        ("NoModify", RegRawValue::from_dword(1)),
        ("NoRepair", RegRawValue::from_dword(1)),
    ];
    for (name, new_val) in uninst_entries {
        let old_val = if uninst_existed {
            opt_raw(read_reg_raw_value_checked(
                HKEY_CURRENT_USER,
                &uninst_key,
                name,
            )?)
        } else {
            None
        };
        value_mutations.push(HkcuValueMutation {
            subkey: uninst_key.clone(),
            value_name: name.to_string(),
            old_value: old_val,
            expected_new_value: Some(new_val),
        });
    }
    if !uninst_existed {
        created_subkeys.push(uninst_key);
    }

    Ok(HkcuMutationPlan {
        recorded: true,
        value_mutations,
        created_subkeys,
    })
}

pub fn plan_native_hkcu_registration(
    install_dir: &Path,
    version: &str,
    installed_bytes: u64,
    autostart: bool,
) -> Result<HkcuMutationPlan, InstallError> {
    plan_native_hkcu_registration_under("", install_dir, version, installed_bytes, autostart)
}

/// Register per-user `HKCU` entries under `root_prefix` (`""` in production) and verify complete
/// checked readback before returning `Ok(())` (`R4`, `H30`, `H6`).
pub fn register_native_hkcu_under(
    root_prefix: &str,
    install_dir: &Path,
    version: &str,
    installed_bytes: u64,
    autostart: bool,
) -> Result<(), InstallError> {
    let run_key = prefixed_subkey(root_prefix, RUN_SUBKEY);
    let proto_key = prefixed_subkey(root_prefix, PROTOCOL_SUBKEY);
    let proto_icon = format!("{proto_key}\\DefaultIcon");
    let proto_cmd = format!("{proto_key}\\shell\\open\\command");
    let uninst_key = prefixed_subkey(root_prefix, UNINSTALL_SUBKEY);

    let app_dir = install_dir.to_string_lossy().into_owned();
    let exe_path = install_dir.join(PRIMARY_EXE_NAME);
    let exe_str = exe_path.to_string_lossy().into_owned();

    let run_cmd = format!("\"{exe_str}\" --minimized");
    if run_cmd.encode_utf16().count() > MAX_RUN_VALUE_UTF16_UNITS {
        return Err(InstallError::new(
            ExitReason::IntegrationFailed,
            format!(
                "Auto-start command exceeds Windows 260-unit HKCU\\Run limit ({} UTF-16 units).",
                run_cmd.encode_utf16().count()
            ),
        ));
    }

    let legacy_clipping_owned =
        match read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "ClippingVidApp")? {
            RegReadResult::Missing => false,
            RegReadResult::Value(cmd) => command_line_targets_exe(&cmd, &exe_path),
        };
    let current_run_owned = match read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "Wisp")? {
        RegReadResult::Missing => false,
        RegReadResult::Value(cmd) => command_line_targets_exe(&cmd, &exe_path),
    };
    if autostart || legacy_clipping_owned || current_run_owned {
        with_created_hkcu_key(&run_key, |hkey| {
            if legacy_clipping_owned {
                reg_delete_value_checked(hkey, "ClippingVidApp")?;
            }
            if autostart {
                reg_set_sz(hkey, "Wisp", &run_cmd)?;
            } else if current_run_owned {
                reg_delete_value_checked(hkey, "Wisp")?;
            }
            Ok(())
        })?;
    }

    if autostart {
        let verified_run = match read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "Wisp")? {
            RegReadResult::Value(cmd) => command_line_targets_exe(&cmd, &exe_path),
            RegReadResult::Missing => false,
        };
        if !verified_run {
            return Err(InstallError::new(
                ExitReason::IntegrationFailed,
                "Auto-start HKCU\\Run registration failed readback verification.",
            ));
        }
    }

    let expected_proto_cmd = format!("\"{exe_str}\" --auth-callback \"%1\"");
    with_created_hkcu_key(&proto_key, |hkey| {
        reg_set_sz(hkey, "", "URL:Wisp Protocol")?;
        reg_set_sz(hkey, "URL Protocol", "")
    })?;
    with_created_hkcu_key(&proto_icon, |hkey| {
        reg_set_sz(hkey, "", &format!("\"{exe_str}\",0"))
    })?;
    with_created_hkcu_key(&proto_cmd, |hkey| reg_set_sz(hkey, "", &expected_proto_cmd))?;

    let size_kb = u32::try_from(installed_bytes.div_ceil(1024)).unwrap_or(u32::MAX);
    let expected_uninstall = format!("\"{exe_str}\" --uninstall");
    let expected_quiet = format!("\"{exe_str}\" --uninstall --silent");
    with_created_hkcu_key(&uninst_key, |hkey| {
        reg_set_sz(hkey, "DisplayName", "Wisp")?;
        reg_set_sz(hkey, "DisplayVersion", version)?;
        reg_set_sz(hkey, "Publisher", "Wisp")?;
        reg_set_sz(hkey, "DisplayIcon", &format!("\"{exe_str}\",0"))?;
        reg_set_sz(hkey, "InstallLocation", &app_dir)?;
        reg_set_sz(hkey, "URLInfoAbout", "https://wispreplay.com")?;
        reg_set_sz(hkey, "URLUpdateInfo", "https://wispreplay.com/changelog")?;
        reg_set_sz(hkey, "HelpLink", "https://discord.gg/mf5Be7eR25")?;
        reg_set_sz(hkey, "UninstallString", &expected_uninstall)?;
        reg_set_sz(hkey, "QuietUninstallString", &expected_quiet)?;
        reg_set_dword(hkey, "EstimatedSize", size_kb)?;
        reg_set_dword(hkey, "NoModify", 1)?;
        reg_set_dword(hkey, "NoRepair", 1)?;
        Ok(())
    })?;

    // Complete checked readback verification (`R4`, `H30`).
    let verified_loc = read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "InstallLocation")?;
    let verified_ver = read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "DisplayVersion")?;
    let verified_uninst = read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "UninstallString")?;
    let verified_quiet =
        read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "QuietUninstallString")?;
    let verified_proto = read_reg_sz_checked(HKEY_CURRENT_USER, &proto_cmd, "")?;
    if verified_loc != RegReadResult::Value(app_dir)
        || verified_ver != RegReadResult::Value(version.to_string())
        || verified_uninst != RegReadResult::Value(expected_uninstall)
        || verified_quiet != RegReadResult::Value(expected_quiet)
        || verified_proto != RegReadResult::Value(expected_proto_cmd)
    {
        return Err(InstallError::new(
            ExitReason::IntegrationFailed,
            "Native HKCU installation registration failed complete readback verification.",
        ));
    }
    Ok(())
}

/// Register per-user `HKCU` entries (`Run`, `wisp://` dedicated `--auth-callback` handler,
/// and `Uninstall\Wisp`) and verify COMPLETE checked readback before returning `Ok(())` (`R4`, `H30`).
pub fn register_native_hkcu(
    install_dir: &Path,
    version: &str,
    installed_bytes: u64,
    autostart: bool,
) -> Result<(), InstallError> {
    register_native_hkcu_under("", install_dir, version, installed_bytes, autostart)
}

/// Remove Wisp's legacy Inno Setup uninstall key ONLY when its `InstallLocation` matches
/// `install_dir`, propagating BOTH lookup AND `RegDeleteTreeW` errors (`R4`, `H30`, Finding 7).
pub fn remove_legacy_inno_registration_if_owned(install_dir: &Path) -> Result<(), InstallError> {
    let Some(legacy_loc) = read_legacy_inno_install_location_checked()? else {
        return Ok(());
    };
    if !paths_equal_case_insensitive(&legacy_loc, install_dir) {
        return Ok(());
    }
    reg_delete_tree_checked(LEGACY_INNO_UNINSTALL_SUBKEY)
}

/// Plan exact per-value HKCU deletions owned by `install_dir` under `root_prefix` immediately
/// BEFORE uninstall removes them (`H6`). Untouched values and unrelated subkeys are NEVER listed!
pub fn plan_owned_hkcu_removal_under(
    root_prefix: &str,
    install_dir: &Path,
) -> Result<HkcuMutationPlan, InstallError> {
    let run_key = prefixed_subkey(root_prefix, RUN_SUBKEY);
    let proto_key = prefixed_subkey(root_prefix, PROTOCOL_SUBKEY);
    let proto_icon = format!("{proto_key}\\DefaultIcon");
    let proto_cmd = format!("{proto_key}\\shell\\open\\command");
    let uninst_key = prefixed_subkey(root_prefix, UNINSTALL_SUBKEY);
    let expected_exe = install_dir.join(PRIMARY_EXE_NAME);

    let mut value_mutations = Vec::new();

    if let RegReadResult::Value(raw) =
        read_reg_raw_value_checked(HKEY_CURRENT_USER, &run_key, "Wisp")?
        && decode_raw_sz_opt(Some(&raw))
            .is_some_and(|c| command_line_targets_exe(&c, &expected_exe))
    {
        value_mutations.push(HkcuValueMutation {
            subkey: run_key.clone(),
            value_name: "Wisp".into(),
            old_value: Some(raw),
            expected_new_value: None,
        });
    }
    if let RegReadResult::Value(raw) =
        read_reg_raw_value_checked(HKEY_CURRENT_USER, &run_key, "ClippingVidApp")?
        && decode_raw_sz_opt(Some(&raw))
            .is_some_and(|c| command_line_targets_exe(&c, &expected_exe))
    {
        value_mutations.push(HkcuValueMutation {
            subkey: run_key,
            value_name: "ClippingVidApp".into(),
            old_value: Some(raw),
            expected_new_value: None,
        });
    }

    if let RegReadResult::Value(cmd_raw) =
        read_reg_raw_value_checked(HKEY_CURRENT_USER, &proto_cmd, "")?
        && decode_raw_sz_opt(Some(&cmd_raw))
            .is_some_and(|c| command_line_targets_exe(&c, &expected_exe))
    {
        for (sk, name) in [
            (proto_cmd.as_str(), ""),
            (proto_icon.as_str(), ""),
            (proto_key.as_str(), ""),
            (proto_key.as_str(), "URL Protocol"),
        ] {
            if let RegReadResult::Value(v) =
                read_reg_raw_value_checked(HKEY_CURRENT_USER, sk, name)?
            {
                value_mutations.push(HkcuValueMutation {
                    subkey: sk.to_string(),
                    value_name: name.to_string(),
                    old_value: Some(v),
                    expected_new_value: None,
                });
            }
        }
    }

    let native_loc_owned =
        match read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "InstallLocation")? {
            RegReadResult::Value(loc) => {
                paths_equal_case_insensitive(Path::new(loc.trim()), install_dir)
            }
            RegReadResult::Missing => false,
        };
    let native_cmd_owned =
        match read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "UninstallString")? {
            RegReadResult::Value(cmd) => command_line_targets_exe(&cmd, &expected_exe),
            RegReadResult::Missing => false,
        };
    if native_loc_owned || native_cmd_owned {
        for &name in TRACKED_UNINSTALL_VALUES {
            if let RegReadResult::Value(v) =
                read_reg_raw_value_checked(HKEY_CURRENT_USER, &uninst_key, name)?
            {
                value_mutations.push(HkcuValueMutation {
                    subkey: uninst_key.clone(),
                    value_name: name.to_string(),
                    old_value: Some(v),
                    expected_new_value: None,
                });
            }
        }
    }

    Ok(HkcuMutationPlan {
        recorded: true,
        value_mutations,
        created_subkeys: Vec::new(),
    })
}

pub fn plan_owned_hkcu_removal(install_dir: &Path) -> Result<HkcuMutationPlan, InstallError> {
    plan_owned_hkcu_removal_under("", install_dir)
}

/// Remove ONLY owned Wisp HKCU values under `root_prefix`, then prune ONLY empty subkeys
/// deepest-first via `reg_delete_key_if_empty_checked` so unrelated extra values or third-party
/// subkeys are NEVER destroyed (`M16`, `H30`, `H6`).
pub fn remove_owned_hkcu_entries_under(
    root_prefix: &str,
    install_dir: &Path,
) -> Result<(), InstallError> {
    let run_key = prefixed_subkey(root_prefix, RUN_SUBKEY);
    let proto_key = prefixed_subkey(root_prefix, PROTOCOL_SUBKEY);
    let proto_icon = format!("{proto_key}\\DefaultIcon");
    let proto_shell = format!("{proto_key}\\shell");
    let proto_open = format!("{proto_key}\\shell\\open");
    let proto_cmd = format!("{proto_key}\\shell\\open\\command");
    let uninst_key = prefixed_subkey(root_prefix, UNINSTALL_SUBKEY);
    let expected_exe = install_dir.join(PRIMARY_EXE_NAME);
    let mut first_err: Option<InstallError> = None;

    let run_wisp_owned = match read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "Wisp") {
        Ok(RegReadResult::Value(cmd)) => command_line_targets_exe(&cmd, &expected_exe),
        Ok(RegReadResult::Missing) => false,
        Err(e) => {
            first_err = Some(e);
            false
        }
    };
    let run_legacy_owned = match read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "ClippingVidApp")
    {
        Ok(RegReadResult::Value(cmd)) => command_line_targets_exe(&cmd, &expected_exe),
        Ok(RegReadResult::Missing) => false,
        Err(e) => {
            if first_err.is_none() {
                first_err = Some(e);
            }
            false
        }
    };
    if (run_wisp_owned || run_legacy_owned)
        && let Err(e) = with_existing_hkcu_key_write(&run_key, |hkey| {
            if run_wisp_owned {
                reg_delete_value_checked(hkey, "Wisp")?;
            }
            if run_legacy_owned {
                reg_delete_value_checked(hkey, "ClippingVidApp")?;
            }
            Ok(())
        })
        && first_err.is_none()
    {
        first_err = Some(e);
    }

    let mut proto_owned = false;
    match read_reg_sz_checked(HKEY_CURRENT_USER, &proto_cmd, "") {
        Ok(RegReadResult::Value(proto_cmd_val)) => {
            if command_line_targets_exe(&proto_cmd_val, &expected_exe) {
                proto_owned = true;
                for (sk, name) in [
                    (proto_cmd.as_str(), ""),
                    (proto_icon.as_str(), ""),
                    (proto_key.as_str(), ""),
                    (proto_key.as_str(), "URL Protocol"),
                ] {
                    if let Err(e) = with_existing_hkcu_key_write(sk, |hkey| {
                        reg_delete_value_checked(hkey, name)
                    }) && first_err.is_none()
                    {
                        first_err = Some(e);
                    }
                }
                for sk in [
                    proto_cmd.as_str(),
                    proto_open.as_str(),
                    proto_shell.as_str(),
                    proto_icon.as_str(),
                    proto_key.as_str(),
                ] {
                    if let Err(e) = reg_delete_key_if_empty_checked(sk)
                        && first_err.is_none()
                    {
                        first_err = Some(e);
                    }
                }
            }
        }
        Ok(RegReadResult::Missing) => {}
        Err(e) => {
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
    }

    let native_loc_owned =
        match read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "InstallLocation") {
            Ok(RegReadResult::Value(loc)) => {
                paths_equal_case_insensitive(Path::new(loc.trim()), install_dir)
            }
            Ok(RegReadResult::Missing) => false,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
                false
            }
        };
    let native_cmd_owned =
        match read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "UninstallString") {
            Ok(RegReadResult::Value(cmd)) => command_line_targets_exe(&cmd, &expected_exe),
            Ok(RegReadResult::Missing) => false,
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
                false
            }
        };
    let native_owned = native_loc_owned || native_cmd_owned;
    if native_owned {
        if let Err(e) = with_existing_hkcu_key_write(&uninst_key, |hkey| {
            for &name in TRACKED_UNINSTALL_VALUES {
                reg_delete_value_checked(hkey, name)?;
            }
            Ok(())
        }) && first_err.is_none()
        {
            first_err = Some(e);
        }
        if let Err(e) = reg_delete_key_if_empty_checked(&uninst_key)
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }

    if let Some(err) = first_err {
        return Err(err);
    }

    // Checked readback verification (`H30`): never collapse read errors into absence!
    if run_wisp_owned
        && matches!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "Wisp")?,
            RegReadResult::Value(cmd) if command_line_targets_exe(&cmd, &expected_exe)
        )
    {
        return Err(InstallError::new(
            ExitReason::IntegrationFailed,
            "Auto-start HKCU\\Run\\Wisp remained present after uninstall deletion.",
        ));
    }
    if proto_owned
        && matches!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &proto_cmd, "")?,
            RegReadResult::Value(_)
        )
    {
        return Err(InstallError::new(
            ExitReason::IntegrationFailed,
            "wisp:// protocol registration remained present after uninstall deletion.",
        ));
    }
    if native_owned
        && (matches!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "InstallLocation")?,
            RegReadResult::Value(_)
        ) || matches!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "UninstallString")?,
            RegReadResult::Value(_)
        ))
    {
        return Err(InstallError::new(
            ExitReason::IntegrationFailed,
            "Apps & Features Uninstall\\Wisp key remained present after uninstall deletion.",
        ));
    }

    Ok(())
}

/// Remove native `HKCU` entries (`Run\Wisp`, owned `Run\ClippingVidApp`, `Classes\wisp`,
/// `Uninstall\Wisp`) ONLY when their current registered target belongs to `install_dir`, deleting
/// ONLY owned values and pruning ONLY empty subkeys (`M16`, `H30`, `H6`).
pub fn remove_owned_hkcu_entries(install_dir: &Path) -> Result<(), InstallError> {
    remove_owned_hkcu_entries_under("", install_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_target_matcher_handles_quoted_and_unquoted_paths() {
        let exe = Path::new(r"C:\Users\Alice\AppData\Local\Programs\Wisp\wisp.exe");
        assert!(command_line_targets_exe(
            r#""C:\Users\Alice\AppData\Local\Programs\Wisp\wisp.exe" --minimized"#,
            exe
        ));
        assert!(command_line_targets_exe(
            r#""c:\users\alice\appdata\local\programs\wisp\wisp.exe" --uninstall"#,
            exe
        ));
        assert!(!command_line_targets_exe(
            r#""D:\Other\Wisp\wisp.exe" --minimized"#,
            exe
        ));
    }

    #[test]
    fn disposable_hkcu_key_preserves_exact_value_types_and_propagates_checked_errors() {
        // Uses an isolated disposable HKCU subkey cleaned up via Drop guard (NEVER touches live Wisp keys!).
        struct DisposableHkcuKey(String);
        impl Drop for DisposableHkcuKey {
            fn drop(&mut self) {
                let _ = reg_delete_tree_checked(&self.0);
            }
        }
        let subkey = format!(
            "Software\\WispTestDisposable-{}",
            crate::paths::generate_tx_id()
        );
        let _guard = DisposableHkcuKey(subkey.clone());

        assert!(!probe_hkcu_key_exists(&subkey).unwrap());
        assert_eq!(
            read_reg_raw_value_checked(HKEY_CURRENT_USER, &subkey, "Missing").unwrap(),
            RegReadResult::Missing
        );

        let custom_bin = RegRawValue {
            reg_type: 3, // REG_BINARY
            data: vec![0xDE, 0xAD, 0xBE, 0xEF],
        };
        with_created_hkcu_key(&subkey, |hkey| {
            reg_set_sz(hkey, "StrVal", "hello-wisp")?;
            reg_set_dword(hkey, "NumVal", 42)?;
            reg_set_raw(hkey, "BinVal", &custom_bin)
        })
        .unwrap();

        assert!(probe_hkcu_key_exists(&subkey).unwrap());
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &subkey, "StrVal").unwrap(),
            RegReadResult::Value("hello-wisp".into())
        );
        assert_eq!(
            read_reg_dword_checked(HKEY_CURRENT_USER, &subkey, "NumVal").unwrap(),
            RegReadResult::Value(42)
        );
        // Reading a REG_BINARY value via strict `read_reg_sz_checked` MUST propagate an error
        // (NEVER collapse type mismatch or read error into `Missing` — `H30`!).
        assert!(read_reg_sz_checked(HKEY_CURRENT_USER, &subkey, "BinVal").is_err());

        let captured = read_reg_raw_value_checked(HKEY_CURRENT_USER, &subkey, "BinVal").unwrap();
        assert_eq!(captured, RegReadResult::Value(custom_bin.clone()));

        // Overwrite `BinVal` with a string, then restore exact captured `RegRawValue` -> type & bytes restored!
        with_existing_hkcu_key_write(&subkey, |hkey| reg_set_sz(hkey, "BinVal", "overwritten"))
            .unwrap();
        with_existing_hkcu_key_write(&subkey, |hkey| {
            restore_optional_raw(hkey, "BinVal", Some(&custom_bin))
        })
        .unwrap();
        assert_eq!(
            read_reg_raw_value_checked(HKEY_CURRENT_USER, &subkey, "BinVal").unwrap(),
            RegReadResult::Value(custom_bin)
        );
    }

    #[test]
    fn round5_h6_per_value_hkcu_rollback_and_uninstall_preserve_foreign_values_subkeys_and_intervening_edits()
     {
        struct DisposablePrefix(String);
        impl Drop for DisposablePrefix {
            fn drop(&mut self) {
                let _ = reg_delete_tree_checked(&self.0);
            }
        }
        let prefix = format!("Software\\WispTestH6-{}", crate::paths::generate_tx_id());
        let _guard = DisposablePrefix(prefix.clone());

        let run_key = prefixed_subkey(&prefix, RUN_SUBKEY);
        let uninst_key = prefixed_subkey(&prefix, UNINSTALL_SUBKEY);
        let proto_key = prefixed_subkey(&prefix, PROTOCOL_SUBKEY);
        let extra_proto_subkey = format!("{proto_key}\\ThirdPartyExtension");
        let install_dir = PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\Wisp");

        // Seed foreign `Run\ClippingVidApp`, extra unrelated value in `Uninstall\Wisp`, and
        // unrelated subkey under `Classes\wisp` BEFORE registration!
        with_created_hkcu_key(&run_key, |hkey| {
            reg_set_sz(hkey, "ClippingVidApp", r#""D:\OtherVendor\app.exe""#)
        })
        .unwrap();
        with_created_hkcu_key(&uninst_key, |hkey| {
            reg_set_sz(hkey, "ThirdPartyTag", "keep-me")
        })
        .unwrap();
        with_created_hkcu_key(&extra_proto_subkey, |hkey| {
            reg_set_sz(hkey, "Extra", "keep-subkey")
        })
        .unwrap();

        // Plan & apply registration under disposable prefix.
        let reg_plan =
            plan_native_hkcu_registration_under(&prefix, &install_dir, "0.1.0", 4096, true)
                .unwrap();
        register_native_hkcu_under(&prefix, &install_dir, "0.1.0", 4096, true).unwrap();

        // Simulate an intervening third-party edit to `DisplayVersion` AFTER registration.
        with_existing_hkcu_key_write(&uninst_key, |hkey| {
            reg_set_sz(hkey, "DisplayVersion", "9.9.9-external")
        })
        .unwrap();

        // Rollback via per-value `restore_hkcu_mutations` (`H6`)!
        restore_hkcu_mutations(&reg_plan).unwrap();

        // Foreign `ClippingVidApp`, extra `ThirdPartyTag`, extra subkey, AND intervening edit
        // `DisplayVersion` MUST ALL survive, while untouched owned values were reverted!
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "ClippingVidApp").unwrap(),
            RegReadResult::Value(r#""D:\OtherVendor\app.exe""#.into())
        );
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "Wisp").unwrap(),
            RegReadResult::Missing
        );
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "ThirdPartyTag").unwrap(),
            RegReadResult::Value("keep-me".into())
        );
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "DisplayVersion").unwrap(),
            RegReadResult::Value("9.9.9-external".into())
        );
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "InstallLocation").unwrap(),
            RegReadResult::Missing
        );
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &extra_proto_subkey, "Extra").unwrap(),
            RegReadResult::Value("keep-subkey".into())
        );

        // Re-register cleanly, then uninstall via `remove_owned_hkcu_entries_under` -> owned
        // values are removed, while `ThirdPartyTag`, `ThirdPartyExtension`, and foreign
        // `ClippingVidApp` are NEVER destroyed!
        register_native_hkcu_under(&prefix, &install_dir, "0.1.0", 4096, true).unwrap();
        let rem_plan = plan_owned_hkcu_removal_under(&prefix, &install_dir).unwrap();
        assert!(!rem_plan.value_mutations.is_empty());
        remove_owned_hkcu_entries_under(&prefix, &install_dir).unwrap();

        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "Wisp").unwrap(),
            RegReadResult::Missing
        );
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "InstallLocation").unwrap(),
            RegReadResult::Missing
        );
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &run_key, "ClippingVidApp").unwrap(),
            RegReadResult::Value(r#""D:\OtherVendor\app.exe""#.into())
        );
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "ThirdPartyTag").unwrap(),
            RegReadResult::Value("keep-me".into())
        );
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &extra_proto_subkey, "Extra").unwrap(),
            RegReadResult::Value("keep-subkey".into())
        );

        // On a clean disposable prefix with NO extra values/subkeys, uninstall prunes empty keys!
        let clean_prefix = format!(
            "Software\\WispTestH6Clean-{}",
            crate::paths::generate_tx_id()
        );
        let _clean_guard = DisposablePrefix(clean_prefix.clone());
        register_native_hkcu_under(&clean_prefix, &install_dir, "0.1.0", 4096, true).unwrap();
        remove_owned_hkcu_entries_under(&clean_prefix, &install_dir).unwrap();
        assert!(!probe_hkcu_key_exists(&prefixed_subkey(&clean_prefix, UNINSTALL_SUBKEY)).unwrap());
        assert!(!probe_hkcu_key_exists(&prefixed_subkey(&clean_prefix, PROTOCOL_SUBKEY)).unwrap());
    }

    #[test]
    fn round6_h6_real_hkcu_preserves_expand_sz_empty_removal_plan_and_intervening_edit() {
        struct DisposablePrefix(String);
        impl Drop for DisposablePrefix {
            fn drop(&mut self) {
                let _ = reg_delete_tree_checked(&self.0);
            }
        }

        let prefix = format!("Software\\WispTestR6H6-{}", crate::paths::generate_tx_id());
        let _guard = DisposablePrefix(prefix.clone());
        let uninst_key = prefixed_subkey(&prefix, UNINSTALL_SUBKEY);
        let install_dir = PathBuf::from(r"C:\Users\Alice\AppData\Local\Programs\Wisp");

        // 1. Seed a real REG_EXPAND_SZ value with literal `%USERPROFILE%` environment variable.
        let orig_expand = RegRawValue::from_expand_sz(r"%USERPROFILE%\wisp-docs");
        with_created_hkcu_key(&uninst_key, |hkey| {
            reg_set_raw(hkey, "HelpLink", &orig_expand)
        })
        .unwrap();

        // Readback via `read_reg_raw_value_checked` MUST preserve REG_EXPAND_SZ (type 2) unexpanded!
        let read_back =
            read_reg_raw_value_checked(HKEY_CURRENT_USER, &uninst_key, "HelpLink").unwrap();
        assert_eq!(read_back, RegReadResult::Value(orig_expand.clone()));

        // Plan & apply checked registration, then rollback -> HelpLink MUST remain REG_EXPAND_SZ (2)
        // with literal `%USERPROFILE%\wisp-docs` (NEVER expanded to plain REG_SZ)!
        let reg_plan =
            plan_native_hkcu_registration_under(&prefix, &install_dir, "0.1.0", 4096, false)
                .unwrap();
        assert!(reg_plan.recorded);
        apply_hkcu_mutation_plan_checked_under(&prefix, &reg_plan, &install_dir, false).unwrap();
        restore_hkcu_mutations(&reg_plan).unwrap();
        assert_eq!(
            read_reg_raw_value_checked(HKEY_CURRENT_USER, &uninst_key, "HelpLink").unwrap(),
            RegReadResult::Value(orig_expand)
        );

        // 2. Intervening edit between plan and apply MUST abort cleanly instead of clobbering!
        let reg_plan2 =
            plan_native_hkcu_registration_under(&prefix, &install_dir, "0.1.0", 4096, false)
                .unwrap();
        with_existing_hkcu_key_write(&uninst_key, |hkey| {
            reg_set_sz(hkey, "DisplayVersion", "7.7.7-intervening")
        })
        .unwrap();
        let conflict =
            apply_hkcu_mutation_plan_checked_under(&prefix, &reg_plan2, &install_dir, false)
                .expect_err("intervening edit between plan and apply MUST fail closed");
        assert_eq!(conflict.reason, ExitReason::IntegrationFailed);
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &uninst_key, "DisplayVersion").unwrap(),
            RegReadResult::Value("7.7.7-intervening".into())
        );

        // 3. Valid empty removal plan (`recorded == true`, 0 value_mutations) MUST be a NO-OP on
        //    rollback and MUST preserve concurrent edits without falling back to whole-snapshot overwrite!
        let empty_prefix = format!(
            "Software\\WispTestR6H6Empty-{}",
            crate::paths::generate_tx_id()
        );
        let _empty_guard = DisposablePrefix(empty_prefix.clone());
        let empty_uninst = prefixed_subkey(&empty_prefix, UNINSTALL_SUBKEY);
        let rem_plan = plan_owned_hkcu_removal_under(&empty_prefix, &install_dir).unwrap();
        assert!(rem_plan.recorded);
        assert!(rem_plan.value_mutations.is_empty());

        with_created_hkcu_key(&empty_uninst, |hkey| {
            reg_set_sz(hkey, "DisplayVersion", "concurrent-edit")
        })
        .unwrap();
        restore_hkcu_mutations(&rem_plan).unwrap();
        assert_eq!(
            read_reg_sz_checked(HKEY_CURRENT_USER, &empty_uninst, "DisplayVersion").unwrap(),
            RegReadResult::Value("concurrent-edit".into())
        );
    }
}
