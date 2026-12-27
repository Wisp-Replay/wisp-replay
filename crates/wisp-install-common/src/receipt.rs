//! Authoritative version-specific installation receipt schemas (v1 legacy + strict v2),
//! installation ownership classification, and uninstall ownership verification (`H2`, `H14`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::env::{OsIntegrationEnv, RealWindowsEnv};
use crate::identity::{
    ExitReason, INSTALL_RECEIPT_FILENAME, InstallError, PRIMARY_EXE_NAME, PRODUCT_ID,
    REPAIR_QUARANTINE_SENTINEL_FILENAME, TX_JOURNAL_FILENAME, validate_tx_id,
};
use crate::manifest::{
    ALLOWED_PAYLOAD_FILES, InstalledFileRecord, PAYLOAD_INVENTORY_V1, is_lower_sha256_hex,
    sha256_hex_bytes, validate_release_version,
};
use crate::paths::{
    normalize_win_path_key, paths_equal_case_insensitive, read_regular_file_capped,
    reject_reparse_points_in_ancestry, validate_install_dir_path,
};
use crate::registry::command_line_targets_exe;

/// Authoritative size cap shared identically by BOTH live receipt reads (`read_and_validate_receipt`)
/// and backed-up receipt corroboration in recovery (`B3`).
pub const MAX_RECEIPT_BYTES: u64 = 128 * 1024;

#[derive(Deserialize)]
struct ReceiptVersionProbe {
    schema_version: u32,
}

#[derive(Deserialize)]
struct RawReceiptV1 {
    #[allow(dead_code)]
    schema_version: u32,
    version: String,
    install_dir: String,
    installed_at_utc: String,
    autostart: bool,
    desktop_shortcut: bool,
}

#[derive(Deserialize)]
struct RawReceiptV2 {
    schema_version: u32,
    product_id: String,
    install_id: String,
    version: String,
    install_dir: String,
    installed_at_utc: String,
    #[serde(default)]
    updated_at_utc: Option<String>,
    autostart: bool,
    desktop_shortcut: bool,
    files: Vec<InstalledFileRecord>,
}

/// Authoritative validated installation receipt (`<install_dir>\.wisp-install.json`).
/// Schema v1 receipts are deterministically upgraded in memory (never inventing random IDs on read)
/// and persisted as strict schema v2 on the next install/update/repair (`H14`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct InstallReceipt {
    pub schema_version: u32,
    pub product_id: String,
    pub install_id: String,
    pub version: String,
    pub install_dir: String,
    pub installed_at_utc: String,
    pub updated_at_utc: Option<String>,
    pub autostart: bool,
    pub desktop_shortcut: bool,
    pub files: Vec<InstalledFileRecord>,
}

/// Explicit classification of an installation directory.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InstallClassification {
    /// Directory does not exist yet or exists and is completely empty.
    FreshEmpty,
    /// Verified native Wisp installation with a valid `.wisp-install.json` receipt matching `dir`.
    NativeInstalled(InstallReceipt),
    /// Verified legacy Inno Setup Wisp installation corroborated by Wisp's exact HKCU Inno key.
    LegacyInno { registered_dir: PathBuf },
    /// Unregistered portable Wisp folder containing only Wisp payload files.
    PortableOnly,
    /// Partially migrated, interrupted, or corrupt Wisp installation state requiring recovery/repair.
    /// Rejected by ordinary updates and uninstalls (`H2`, `H14`).
    Inconsistent { reason: String },
    /// Non-empty directory containing unrelated user or third-party files — MUST NOT be overwritten.
    ForeignNonEmpty { sample_entry: String },
}

/// Preserved user preferences discovered from an existing installation before upgrading.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExistingPreferences {
    pub autostart: bool,
    pub desktop_shortcut: bool,
    pub installed_at_utc: Option<String>,
    pub install_id: Option<String>,
}

/// Derive a deterministic hex installation ID when migrating a legacy schema-v1 receipt (`H14`).
#[must_use]
pub fn deterministic_v1_install_id(install_dir: &Path, installed_at_utc: &str) -> String {
    let key = format!(
        "wisp-v1|{}|{}",
        normalize_win_path_key(install_dir),
        installed_at_utc
    );
    sha256_hex_bytes(key.as_bytes())[..24].to_string()
}

fn has_strict_tx_suffix(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|rest| validate_tx_id(rest).is_ok())
}

#[must_use]
pub fn is_known_wisp_dir_entry(name: &str, allow_legacy_inno_files: bool) -> bool {
    if ALLOWED_PAYLOAD_FILES
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(name))
    {
        return true;
    }
    if name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME)
        || name.eq_ignore_ascii_case(TX_JOURNAL_FILENAME)
        || name.eq_ignore_ascii_case(REPAIR_QUARANTINE_SENTINEL_FILENAME)
        || name.eq_ignore_ascii_case("wisp.exe.old")
        || has_strict_tx_suffix(name, ".wisp-stage-")
        || has_strict_tx_suffix(name, ".wisp-bak-")
        || has_strict_tx_suffix(name, ".wisp-tmp-")
        || has_strict_tx_suffix(name, ".wisp-prev-")
    {
        return true;
    }
    if allow_legacy_inno_files
        && (name.eq_ignore_ascii_case("unins000.exe") || name.eq_ignore_ascii_case("unins000.dat"))
    {
        return true;
    }
    false
}

/// Shared schema-aware receipt parser used identically by BOTH live receipt validation and
/// backed-up receipt corroboration in transaction recovery (`H14`, `B3`).
///
/// Deterministically derives the v1 `install_id` against `expected_install_dir` for schema-v1
/// receipts and enforces full product/ID/version/path/inventory checks for schema-v2 receipts.
pub fn parse_and_validate_receipt_bytes(
    raw_bytes: &[u8],
    expected_install_dir: &Path,
    source_label: &Path,
) -> Result<InstallReceipt, InstallError> {
    let raw = std::str::from_utf8(raw_bytes).map_err(|e| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Install receipt '{}' is not valid UTF-8: {e}",
                source_label.display()
            ),
        )
    })?;

    let probe: ReceiptVersionProbe = serde_json::from_str(raw).map_err(|e| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            format!("Corrupt install receipt '{}': {e}", source_label.display()),
        )
    })?;

    match probe.schema_version {
        1 => {
            let v1: RawReceiptV1 = serde_json::from_str(raw).map_err(|e| {
                InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Corrupt schema-v1 receipt '{}': {e}",
                        source_label.display()
                    ),
                )
            })?;
            validate_release_version(&v1.version).map_err(|e| {
                InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!("Schema-v1 receipt has invalid version: {}", e.message),
                )
            })?;
            let receipt_dir = PathBuf::from(&v1.install_dir);
            if !paths_equal_case_insensitive(&receipt_dir, expected_install_dir) {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Install receipt location '{}' does not match target directory '{}'.",
                        v1.install_dir,
                        expected_install_dir.display()
                    ),
                ));
            }
            if v1.installed_at_utc.trim().is_empty() {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Schema-v1 receipt is missing installed_at_utc.",
                ));
            }
            Ok(InstallReceipt {
                schema_version: 1,
                product_id: PRODUCT_ID.to_string(),
                install_id: deterministic_v1_install_id(expected_install_dir, &v1.installed_at_utc),
                version: v1.version,
                install_dir: v1.install_dir,
                installed_at_utc: v1.installed_at_utc,
                updated_at_utc: None,
                autostart: v1.autostart,
                desktop_shortcut: v1.desktop_shortcut,
                files: Vec::new(),
            })
        }
        2 => {
            let v2: RawReceiptV2 = serde_json::from_str(raw).map_err(|e| {
                InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Corrupt schema-v2 receipt '{}': {e}",
                        source_label.display()
                    ),
                )
            })?;
            if v2.product_id != PRODUCT_ID {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Install receipt belongs to unexpected product '{}'.",
                        v2.product_id
                    ),
                ));
            }
            validate_tx_id(&v2.install_id).map_err(|_| {
                InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Install receipt has invalid install_id '{}'.",
                        v2.install_id
                    ),
                )
            })?;
            validate_release_version(&v2.version).map_err(|e| {
                InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!("Install receipt has invalid version: {}", e.message),
                )
            })?;
            if v2.installed_at_utc.trim().is_empty() {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Install receipt is missing installed_at_utc.",
                ));
            }
            let receipt_dir = PathBuf::from(&v2.install_dir);
            if !paths_equal_case_insensitive(&receipt_dir, expected_install_dir) {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Install receipt location '{}' does not match target directory '{}'.",
                        v2.install_dir,
                        expected_install_dir.display()
                    ),
                ));
            }

            // Strict v2 file inventory validation (`H14`):
            // non-empty, allowlisted, no duplicates, valid lowercase SHA-256, non-zero size,
            // and EVERY required payload file must be listed!
            if v2.files.is_empty() {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Schema-v2 install receipt has an empty file inventory.",
                ));
            }
            let mut seen = HashSet::new();
            for f in &v2.files {
                let Some(canonical) = ALLOWED_PAYLOAD_FILES
                    .iter()
                    .copied()
                    .find(|a| a.eq_ignore_ascii_case(&f.name))
                else {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!("Install receipt references unowned file '{}'.", f.name),
                    ));
                };
                if !seen.insert(canonical.to_ascii_lowercase()) {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Install receipt contains duplicate file record '{}'.",
                            f.name
                        ),
                    ));
                }
                let zero_non_exe_ok = f.size_bytes == 0
                    && !canonical.eq_ignore_ascii_case(crate::identity::PRIMARY_EXE_NAME)
                    && !canonical.eq_ignore_ascii_case(crate::identity::MAINTENANCE_EXE_NAME)
                    && f.sha256 == crate::manifest::EMPTY_SHA256_HEX;
                if !is_lower_sha256_hex(&f.sha256) || (f.size_bytes == 0 && !zero_non_exe_ok) {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Install receipt file record '{}' has invalid SHA-256 or zero size.",
                            f.name
                        ),
                    ));
                }
            }
            for req in PAYLOAD_INVENTORY_V1.iter().filter(|e| e.required) {
                if !seen.contains(&req.name.to_ascii_lowercase()) {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Schema-v2 install receipt is missing required file record '{}'.",
                            req.name
                        ),
                    ));
                }
            }

            Ok(InstallReceipt {
                schema_version: v2.schema_version,
                product_id: v2.product_id,
                install_id: v2.install_id,
                version: v2.version,
                install_dir: v2.install_dir,
                installed_at_utc: v2.installed_at_utc,
                updated_at_utc: v2.updated_at_utc,
                autostart: v2.autostart,
                desktop_shortcut: v2.desktop_shortcut,
                files: v2.files,
            })
        }
        other => Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!("Unsupported install receipt schema_version {other}"),
        )),
    }
}

/// Read an installation receipt file with the single authoritative bounded reader shared by BOTH
/// live receipt validation and backed-up receipt corroboration (`B3`).
pub fn read_receipt_bytes_bounded(receipt_path: &Path) -> Result<Vec<u8>, InstallError> {
    reject_reparse_points_in_ancestry(receipt_path)?;
    read_regular_file_capped(receipt_path, MAX_RECEIPT_BYTES).map_err(|e| {
        let reason = if e.reason == ExitReason::PayloadIntegrity {
            ExitReason::OwnershipFailed
        } else {
            e.reason
        };
        InstallError {
            reason,
            message: format!(
                "Failed reading install receipt '{}' within {} byte limit: {}",
                receipt_path.display(),
                MAX_RECEIPT_BYTES,
                e.message
            ),
            win32_code: e.win32_code,
            rollback: e.rollback,
        }
    })
}

/// Parse and strictly validate `.wisp-install.json` inside `install_dir` (`H14`, `B3`).
pub fn read_and_validate_receipt(
    install_dir: &Path,
) -> Result<Option<InstallReceipt>, InstallError> {
    let receipt_path = install_dir.join(INSTALL_RECEIPT_FILENAME);
    if !receipt_path.exists() {
        return Ok(None);
    }
    let raw = read_receipt_bytes_bounded(&receipt_path)?;
    parse_and_validate_receipt_bytes(&raw, install_dir, &receipt_path).map(Some)
}

/// Classify an installation directory using the production Windows environment.
pub fn classify_install_dir(raw_dir: &Path) -> Result<InstallClassification, InstallError> {
    classify_install_dir_in_env(raw_dir, &RealWindowsEnv)
}

/// Classify an installation directory against a supplied `OsIntegrationEnv` (`R7`).
pub fn classify_install_dir_in_env(
    raw_dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<InstallClassification, InstallError> {
    classify_install_dir_with_registry(
        raw_dir,
        env.read_native_install_location().as_deref(),
        env.read_legacy_inno_install_location().as_deref(),
    )
}

/// Testable core of `classify_install_dir` accepting injected HKCU locations.
pub fn classify_install_dir_with_registry(
    raw_dir: &Path,
    native_reg_dir: Option<&Path>,
    legacy_inno_reg_dir: Option<&Path>,
) -> Result<InstallClassification, InstallError> {
    let dir = validate_install_dir_path(raw_dir)?;
    if !dir.exists() {
        return Ok(InstallClassification::FreshEmpty);
    }

    let entries: Vec<String> = fs::read_dir(&dir)
        .map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Unable to inspect folder '{}': {e}", dir.display()),
            )
        })?
        .filter_map(|res| res.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();

    if entries.is_empty() {
        return Ok(InstallClassification::FreshEmpty);
    }

    let legacy_reg_matches =
        legacy_inno_reg_dir.is_some_and(|reg| paths_equal_case_insensitive(reg, &dir));
    let native_reg_matches =
        native_reg_dir.is_some_and(|reg| paths_equal_case_insensitive(reg, &dir));
    let has_receipt = entries
        .iter()
        .any(|e| e.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME));
    let has_wisp_exe = entries
        .iter()
        .any(|e| e.eq_ignore_ascii_case(PRIMARY_EXE_NAME));
    let has_journal = entries
        .iter()
        .any(|e| e.eq_ignore_ascii_case(TX_JOURNAL_FILENAME));
    let has_repair_sentinel = entries
        .iter()
        .any(|e| e.eq_ignore_ascii_case(REPAIR_QUARANTINE_SENTINEL_FILENAME));

    for entry in &entries {
        if !is_known_wisp_dir_entry(entry, legacy_reg_matches) {
            return Ok(InstallClassification::ForeignNonEmpty {
                sample_entry: entry.clone(),
            });
        }
    }

    if has_receipt {
        match read_and_validate_receipt(&dir) {
            Ok(Some(receipt)) => {
                if !has_wisp_exe && !has_journal && !has_repair_sentinel {
                    return Ok(InstallClassification::Inconsistent {
                        reason: "Install receipt is present, but wisp.exe is missing.".into(),
                    });
                }
                return Ok(InstallClassification::NativeInstalled(receipt));
            }
            Ok(None) => {}
            Err(err) => {
                return Ok(InstallClassification::Inconsistent {
                    reason: err.message,
                });
            }
        }
    }

    if legacy_reg_matches {
        return Ok(InstallClassification::LegacyInno {
            registered_dir: dir,
        });
    }

    if has_journal || has_repair_sentinel || native_reg_matches {
        return Ok(InstallClassification::Inconsistent {
            reason: if has_journal {
                "An interrupted Wisp install/update transaction journal was detected.".into()
            } else if has_repair_sentinel {
                "An interrupted Wisp --repair quarantine sentinel was detected.".into()
            } else {
                "Windows Apps & Features points to this folder, but the install receipt is missing."
                    .into()
            },
        });
    }

    if has_wisp_exe {
        return Ok(InstallClassification::PortableOnly);
    }

    Ok(InstallClassification::ForeignNonEmpty {
        sample_entry: entries[0].clone(),
    })
}

/// Strictly verify that `exe_dir` owns the currently registered per-user Wisp installation before
/// allowing global uninstall (`wisp.exe --uninstall`) to touch registry entries, shortcuts, or files.
///
/// Rejects portable copies, foreign folders, unregistered copies, AND `Inconsistent` installations
/// (`H2`, `H14` — inconsistent installations must be recovered/repaired via Wisp Setup first).
pub fn verify_uninstall_ownership(
    raw_exe_dir: &Path,
) -> Result<(PathBuf, InstallClassification), InstallError> {
    verify_uninstall_ownership_in_env(raw_exe_dir, &RealWindowsEnv)
}

pub fn verify_uninstall_ownership_in_env(
    raw_exe_dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<(PathBuf, InstallClassification), InstallError> {
    let dir = validate_install_dir_path(raw_exe_dir)?;
    if crate::recovery::probe_has_tx_journal_in_env(&dir, env)? {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Installation in '{}' has an interrupted transaction or repair quarantine marker. Re-run Wisp Setup with --repair before uninstalling.",
                dir.display()
            ),
        ));
    }
    let classification = classify_install_dir_in_env(&dir, env)?;
    let expected_exe = dir.join(PRIMARY_EXE_NAME);

    let native_loc_ok = env
        .read_native_install_location()
        .is_some_and(|loc| paths_equal_case_insensitive(&loc, &dir));
    let native_cmd_ok = env
        .read_native_uninstall_string()
        .is_some_and(|cmd| command_line_targets_exe(&cmd, &expected_exe));
    let legacy_loc_ok = env
        .read_legacy_inno_install_location()
        .is_some_and(|loc| paths_equal_case_insensitive(&loc, &dir));

    match &classification {
        InstallClassification::NativeInstalled(_) if native_loc_ok && native_cmd_ok => {
            Ok((dir, classification))
        }
        InstallClassification::LegacyInno { .. } if legacy_loc_ok => Ok((dir, classification)),
        InstallClassification::Inconsistent { reason } => Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Installation in '{}' is inconsistent ({reason}). Re-run Wisp Setup with --repair before uninstalling.",
                dir.display()
            ),
        )),
        InstallClassification::PortableOnly => Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "This copy of Wisp is a portable folder, not the registered Windows installation. Delete the portable folder manually; uninstall was cancelled to protect any installed copy.",
        )),
        InstallClassification::ForeignNonEmpty { sample_entry } => Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Refusing to uninstall from folder '{}' because it contains unrelated file/folder '{sample_entry}'.",
                dir.display()
            ),
        )),
        _ => Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Refusing to uninstall '{}': directory does not match the registered per-user Wisp installation in Windows Apps & Features.",
                dir.display()
            ),
        )),
    }
}

/// Read existing user preferences (`autostart`, `desktop_shortcut`, original `installed_at_utc`,
/// and `install_id`) using the production Windows environment.
#[must_use]
pub fn read_existing_preferences(install_dir: &Path) -> ExistingPreferences {
    read_existing_preferences_in_env(install_dir, &RealWindowsEnv)
}

#[must_use]
pub fn read_existing_preferences_in_env(
    install_dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> ExistingPreferences {
    let receipt = read_and_validate_receipt(install_dir).ok().flatten();
    let existing_install = receipt.is_some() || install_dir.join(PRIMARY_EXE_NAME).is_file();
    let autostart = if existing_install {
        env.is_autostart_registered_for_dir(install_dir)
    } else {
        true
    };
    let desktop_shortcut = if existing_install {
        env.has_owned_desktop_shortcut(install_dir)
    } else {
        false
    };
    ExistingPreferences {
        autostart,
        desktop_shortcut,
        installed_at_utc: receipt.as_ref().map(|r| r.installed_at_utc.clone()),
        install_id: receipt.map(|r| r.install_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_v2_files() -> Vec<InstalledFileRecord> {
        let sha = "a".repeat(64);
        vec![
            InstalledFileRecord {
                name: "wisp.exe".into(),
                sha256: sha.clone(),
                size_bytes: 512,
            },
            InstalledFileRecord {
                name: "wisp-maintenance.exe".into(),
                sha256: sha.clone(),
                size_bytes: 512,
            },
            InstalledFileRecord {
                name: "README.txt".into(),
                sha256: sha.clone(),
                size_bytes: 32,
            },
            InstalledFileRecord {
                name: "LICENSE".into(),
                sha256: sha,
                size_bytes: 32,
            },
        ]
    }

    #[test]
    fn ownership_classifier_and_strict_v2_receipt_validation() {
        let root =
            std::env::temp_dir().join(format!("wisp-own-test-{}", crate::paths::generate_tx_id()));
        let _ = fs::remove_dir_all(&root);

        // 1. Valid schema-v2 receipt with full mandatory inventory
        let native = root.join("NativeWisp");
        fs::create_dir_all(&native).unwrap();
        fs::write(native.join("wisp.exe"), b"exe").unwrap();
        let receipt = InstallReceipt {
            schema_version: 2,
            product_id: PRODUCT_ID.to_string(),
            install_id: "0123456789abcdef01234567".to_string(),
            version: "0.1.0".to_string(),
            install_dir: native.to_string_lossy().into_owned(),
            installed_at_utc: "2026-12-22T00:00:00Z".to_string(),
            updated_at_utc: None,
            autostart: true,
            desktop_shortcut: false,
            files: sample_v2_files(),
        };
        fs::write(
            native.join(INSTALL_RECEIPT_FILENAME),
            serde_json::to_string_pretty(&receipt).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            classify_install_dir_with_registry(&native, Some(&native), None).unwrap(),
            InstallClassification::NativeInstalled(r) if r.version == "0.1.0"
        ));

        // 2. Schema-v2 receipt with empty files -> rejected as Inconsistent (`H14`)!
        let mut empty_files = receipt.clone();
        empty_files.files.clear();
        fs::write(
            native.join(INSTALL_RECEIPT_FILENAME),
            serde_json::to_string_pretty(&empty_files).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            classify_install_dir_with_registry(&native, Some(&native), None).unwrap(),
            InstallClassification::Inconsistent { .. }
        ));

        // 3. Schema-v1 receipt reads deterministically across repeated reads (`H14`)
        let v1_dir = root.join("LegacyV1");
        fs::create_dir_all(&v1_dir).unwrap();
        fs::write(v1_dir.join("wisp.exe"), b"exe").unwrap();
        let v1_json = serde_json::json!({
            "schema_version": 1,
            "version": "0.1.0",
            "install_dir": v1_dir.to_string_lossy(),
            "installed_at_utc": "2026-12-22T00:00:00Z",
            "autostart": true,
            "desktop_shortcut": false
        });
        fs::write(
            v1_dir.join(INSTALL_RECEIPT_FILENAME),
            serde_json::to_string_pretty(&v1_json).unwrap(),
        )
        .unwrap();
        let r_a = read_and_validate_receipt(&v1_dir).unwrap().unwrap();
        let r_b = read_and_validate_receipt(&v1_dir).unwrap().unwrap();
        assert_eq!(r_a.install_id, r_b.install_id);

        let _ = fs::remove_dir_all(&root);
    }
}
