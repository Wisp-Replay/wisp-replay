//! Authoritative unified 8-phase durable transaction engine with immutable locator + single
//! atomic `TxEvidence` record, preparation cleanup guard, deferred post-commit OS integration,
//! non-prunable same-volume silent binary retirement, and strict authenticated launch readiness
//! (`B1`–`B6`, `H24`–`H30`, `M26`–`M31`, Findings 1, 2, 5–8, 13).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL, ERROR_LOCK_VIOLATION,
    ERROR_SHARING_VIOLATION, ERROR_UNABLE_TO_MOVE_REPLACEMENT, ERROR_UNABLE_TO_MOVE_REPLACEMENT_2,
    ERROR_UNABLE_TO_REMOVE_REPLACED, GetLastError,
};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    REPLACEFILE_IGNORE_MERGE_ERRORS, ReplaceFileW,
};
use windows_core::PCWSTR;

use crate::archive::{ExtractedPayloadFile, extract_verified_zip_bytes};
use crate::env::{OsIntegrationEnv, RealWindowsEnv};
use crate::identity::{
    ExitReason, INSTALL_RECEIPT_FILENAME, InstallError, MAINTENANCE_EXE_NAME, PRIMARY_EXE_NAME,
    PRODUCT_ID, RollbackDisposition, TX_JOURNAL_FILENAME, now_utc_iso8601, validate_tx_id,
};
use crate::logging::{MaintenanceLogKind, append_maintenance_log_in_dir};
use crate::maintenance::{
    MaintenanceLock, ProcessIdentity, enforce_per_user_elevation_policy_in_env,
    probe_daemon_ipc_ready_bounded, quiesce_running_wisp_in_dir, verify_authenticode_signature,
};
use crate::manifest::{
    ALLOWED_PAYLOAD_FILES, InstalledFileRecord, PAYLOAD_INVENTORY_V1, constant_time_eq,
    is_lower_sha256_hex, sha256_hex_bytes, sha256_hex_file, trusted_release_policy,
    validate_pe_x64_bytes, validate_release_version,
};
use crate::paths::{
    DirectoryHandleGuard, NtfsObjectId, PathProbe, PinnedReadFileGuard,
    check_sufficient_disk_space, create_private_dir, ensure_current_exe_not_colliding_with_target,
    generate_tx_id, path_to_wide_z, probe_win32_attributes, query_ntfs_object_id,
    reject_reparse_points_in_ancestry, sleep_retry_until, validate_install_dir_path,
    verify_existing_file_safe_to_mutate,
};
use crate::receipt::{
    InstallClassification, InstallReceipt, MAX_RECEIPT_BYTES, classify_install_dir_in_env,
    parse_and_validate_receipt_bytes, read_and_validate_receipt, read_existing_preferences_in_env,
    verify_uninstall_ownership_in_env,
};
use crate::recovery::{
    RecoveryLoadErrorKind, RepairQuarantineGuard, TxEvidence, ValidatedTransaction,
    check_evidence_within_cap, cleanup_owned_updates_entries_in_env,
    cleanup_staging_lifecycle_in_env, clear_prep_intent, derive_retired_exe_path,
    finalize_committed_transaction, pending_reap_dir_in_env, persist_tx_evidence,
    prepare_repair_committed_divergence_reconciliation_in_env,
    prepare_repair_corrupt_evidence_quarantine_in_env,
    prepare_repair_stale_rollback_checkpoint_reconciliation_in_env,
    reconcile_tracked_atomic_write_leftovers_in_env, record_owned_temp_dir, record_prep_intent,
    recover_interrupted_transaction_classified_in_env, recover_interrupted_transaction_in_env,
    remove_dir_if_empty_safe, rollback_validated_transaction, tx_evidence_path_in_env,
    update_prep_intent_for_locator_write, write_tracked_target_dir_file_atomic,
};
use crate::registry::{HkcuMutationPlan, HkcuSnapshot, check_windows_compatibility};

const MAX_FILE_OP_ATTEMPTS: usize = 8;
const DISK_SPACE_SAFETY_MARGIN_BYTES: u64 = 32 * 1024 * 1024;

// ── Locator, Evidence Subtypes, and Live Pipe Maintenance Handoff Schemas ───────────────────

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TxPhase {
    Preparing,
    Replacing,
    Integrating,
    Committed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TxOperation {
    Install,
    Update,
    Repair,
    Uninstall,
}

/// Cryptographically verified backup record stored inside `TxEvidence`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BackedUpFileRecord {
    pub name: String,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Intent-first same-volume retired executable record for silent uninstall (`B2`, Finding 1).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RetiredExeRecord {
    pub name: String,
    pub retired_path: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
    #[serde(default)]
    pub ntfs_id: Option<NtfsObjectId>,
    pub parent_identity: Option<ProcessIdentity>,
}

/// Durable post-commit Windows shortcut obligations persisted in `TxEvidence` BEFORE commit so
/// pre-commit rollbacks leave ZERO orphan shortcuts and committed recovery reconciles idempotently
/// (`Finding 7`).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PostCommitShortcuts {
    #[default]
    None,
    SyncInstall {
        committed_files: Vec<InstalledFileRecord>,
        desktop_shortcut: bool,
    },
    RemoveOwned,
}

/// Immutable schema-v3 transaction locator persisted ONCE inside `<install_dir>\.wisp-tx-journal.json`
/// strictly AFTER generation 0 of protected `TxEvidence` lands on disk (`Finding 2`).
///
/// NEVER rewritten during mutation, retirement, or commit — ALL state transitions happen in one
/// single atomic replacement of `%LOCALAPPDATA%\Wisp\maintenance\tx-evidence\<tx_id>.json`!
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TxLocator {
    pub schema_version: u32,
    pub tx_id: String,
    pub operation: TxOperation,
    pub target_dir: String,
    pub target_dir_ntfs_id: NtfsObjectId,
    #[serde(default)]
    pub expected_install_id: Option<String>,
    pub started_at_utc: String,
}

/// Authenticated live-pipe maintenance handoff sent directly from the verified parent `wisp.exe`
/// process to `wisp-maintenance.exe` over an inherited anonymous stdin pipe (`Findings 5, 10, 12`).
///
/// Security properties:
/// - Never trusts a mutable file on disk for operation, target directory, wave, install ID, or
///   previous image hash!
/// - Binds exact `(parent_identity, parent_exe_sha256, target_dir_ntfs_id, tx_id, operation)`.
/// - Does NOT accept `zip_path` or `retired_exe_dir` — both are strictly derived inside the helper!
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum MaintenanceOp {
    ApplyUpdate {
        channel: String,
        #[serde(default)]
        wave: Option<String>,
        current_version: String,
        target_version: String,
        #[serde(default)]
        published_at: String,
        expected_zip_sha256: String,
        #[serde(default)]
        attestation_jws: Option<String>,
        #[serde(default)]
        expected_install_id: Option<String>,
        previous_exe_sha256: String,
        relaunch: bool,
    },
    Uninstall {
        silent: bool,
        remove_updates_cache: bool,
        #[serde(default)]
        expected_install_id: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MaintenancePlan {
    pub schema_version: u32,
    pub tx_id: String,
    pub target_dir: PathBuf,
    pub target_dir_ntfs_id: NtfsObjectId,
    pub parent_pid: u32,
    pub parent_identity: ProcessIdentity,
    pub parent_exe_sha256: String,
    #[serde(default)]
    pub child_pids: Vec<u32>,
    pub result_path: PathBuf,
    pub op: MaintenanceOp,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MaintenanceResult {
    pub schema_version: u32,
    pub tx_id: String,
    pub exit_code: i32,
    pub reason: String,
    pub message: String,
    pub rollback: RollbackDisposition,
    #[serde(default)]
    pub warnings: Vec<String>,
    pub completed_at_utc: String,
}

// ── Preparation Guard (`Finding 8`) ─────────────────────────────────────────────────────────

/// Tracks exclusively created objects during pre-locator initialization so ANY setup failure
/// (e.g. evidence store unavailable, HKCU snapshot failure) cleans up EVERY created stage/backup
/// directory cleanly without leaving foreign-looking artifacts behind (`Finding 8`).
#[derive(Default)]
struct PreparationGuard {
    created_stage_dir: Option<PathBuf>,
    created_backup_dir: Option<PathBuf>,
    created_owned_temp_records: Vec<PathBuf>,
    created_evidence_path: Option<PathBuf>,
    created_prep_intent: Option<PathBuf>,
    created_install_dir: Option<PathBuf>,
    disarmed: bool,
}

impl PreparationGuard {
    fn disarm(&mut self) {
        self.disarmed = true;
    }

    fn cleanup_uninitialized(&mut self) {
        if self.disarmed {
            return;
        }
        self.disarmed = true;
        if let Some(ref p) = self.created_evidence_path {
            let _ = remove_file_if_exists_with_retry(p);
        }
        for rec in &self.created_owned_temp_records {
            let _ = remove_file_if_exists_with_retry(rec);
        }
        if let Some(ref p) = self.created_stage_dir {
            let _ = remove_dir_if_empty_safe(p);
        }
        if let Some(ref p) = self.created_backup_dir {
            let _ = remove_dir_if_empty_safe(p);
        }
        if let Some(ref p) = self.created_prep_intent {
            let _ = remove_file_if_exists_with_retry(p);
        }
        if let Some(ref d) = self.created_install_dir
            && fs::read_dir(d)
                .ok()
                .is_some_and(|mut it| it.next().is_none())
        {
            let _ = fs::remove_dir(d);
        }
    }
}

// ── Transaction Request & Result ────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct ProgressUpdate {
    pub percent: u8,
    pub step: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionMode {
    Setup {
        autostart: bool,
        desktop_shortcut: bool,
        repair: bool,
    },
    InPlaceUpdate,
}

/// Expected installation classification verified prior to handoff and revalidated strictly inside
/// `MaintenanceLock` before recovery and before mutation (`H1`, `H10`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpectedTargetKind {
    NativeInstalled,
    LegacyInno,
    PortableOnly,
}

impl ExpectedTargetKind {
    #[must_use]
    pub fn from_classification(c: &InstallClassification) -> Option<Self> {
        match c {
            InstallClassification::NativeInstalled(_) => Some(Self::NativeInstalled),
            InstallClassification::LegacyInno { .. } => Some(Self::LegacyInno),
            InstallClassification::PortableOnly => Some(Self::PortableOnly),
            _ => None,
        }
    }

    #[must_use]
    pub fn matches_classification(self, c: &InstallClassification) -> bool {
        Self::from_classification(c) == Some(self)
    }
}

/// Verified pre-handoff target identity binding carried into the locked transaction (`H1`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpectedTargetBinding {
    pub target_dir_ntfs_id: NtfsObjectId,
    pub expected_kind: ExpectedTargetKind,
    pub expected_exe_sha256: Option<String>,
}

/// Production transaction configuration (`H25`: strictly per-user non-elevated; `H1`: target identity continuity; `L11`: zero test hooks).
#[derive(Clone, Debug)]
pub struct PayloadTransactionRequest {
    pub tx_id: String,
    pub target_dir: PathBuf,
    pub target_version: String,
    pub expected_install_id: Option<String>,
    pub expected_target_binding: Option<ExpectedTargetBinding>,
    pub mode: TransactionMode,
    pub launch_after: bool,
}

/// Test-only deterministic fault-injection hooks decoupled completely from `OsIntegrationEnv` (`R7`, `L11`).
#[cfg(any(test, feature = "test-helpers"))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TransactionFaultHooks {
    pub fail_after_first_replace: bool,
    pub fail_during_integrate: bool,
    pub fail_during_commit: bool,
    pub simulate_crash_after_intent_before_add: bool,
    pub simulate_crash_mid_replace: bool,
    pub simulate_crash_after_hkcu_before_commit: bool,
    pub simulate_crash_post_commit: bool,
    pub simulate_abrupt_exit_after_temp_dirs_before_own_records: bool,
    pub simulate_abrupt_exit_after_own_records_before_locator: bool,
    pub delete_file_before_replace_in_uninstall: Option<&'static str>,
}

#[cfg(not(any(test, feature = "test-helpers")))]
#[derive(Clone, Copy, Debug, Default)]
struct TransactionFaultHooks;

#[derive(Clone, Debug)]
pub struct TransactionCommitReport {
    pub tx_id: String,
    pub target_dir: PathBuf,
    pub version: String,
    pub classification: InstallClassification,
    pub committed_files: Vec<InstalledFileRecord>,
    pub repaired_files: usize,
    pub legacy_inno_migrated: bool,
    pub launched: bool,
    pub launch_error: Option<String>,
    pub warnings: Vec<String>,
}

// ── Retry-Hardened Win32 File Replacement Primitives ────────────────────────────────────────

fn retry_backoff_delay(attempt: usize) -> Duration {
    const BASE_MS: [u64; MAX_FILE_OP_ATTEMPTS] = [40, 80, 160, 280, 420, 600, 800, 1000];
    let base = BASE_MS[attempt.min(BASE_MS.len() - 1)];
    let jitter = u64::from(std::process::id().wrapping_mul((attempt as u32) + 7) % 37);
    Duration::from_millis(base + jitter)
}

fn is_transient_win32_sharing_error(code: u32) -> bool {
    code == ERROR_SHARING_VIOLATION.0
        || code == ERROR_LOCK_VIOLATION.0
        || code == ERROR_UNABLE_TO_REMOVE_REPLACED.0
}

fn classify_win32_fs_error(action: &str, path: &Path, code: u32, detail: &str) -> InstallError {
    let msg = if code == ERROR_ACCESS_DENIED.0 {
        format!(
            "Access denied while {action} '{}' (check folder permissions or antivirus exclusion): {detail}",
            path.display()
        )
    } else if code == ERROR_DISK_FULL.0 || code == ERROR_HANDLE_DISK_FULL.0 {
        format!(
            "Disk full while {action} '{}'. Free disk space and retry: {detail}",
            path.display()
        )
    } else if is_transient_win32_sharing_error(code) {
        format!(
            "File '{}' remained locked by another process or antivirus scanner after retries: {detail}",
            path.display()
        )
    } else {
        format!("Failed {action} '{}': {detail}", path.display())
    };
    InstallError::with_win32(ExitReason::FilesystemFailed, msg, code)
}

pub fn move_file_with_retry(
    src: &Path,
    dst: &Path,
    replace_existing: bool,
) -> Result<(), InstallError> {
    let src_w = path_to_wide_z(src);
    let dst_w = path_to_wide_z(dst);
    let flags = if replace_existing {
        MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH
    } else {
        MOVEFILE_WRITE_THROUGH
    };

    for attempt in 0..MAX_FILE_OP_ATTEMPTS {
        // SAFETY: Valid NUL-terminated UTF-16 paths on the same local volume.
        let res = unsafe { MoveFileExW(PCWSTR(src_w.as_ptr()), PCWSTR(dst_w.as_ptr()), flags) };
        match res {
            Ok(()) => return Ok(()),
            Err(e) => {
                let code = unsafe { GetLastError().0 };
                if is_transient_win32_sharing_error(code) && attempt + 1 < MAX_FILE_OP_ATTEMPTS {
                    thread::sleep(retry_backoff_delay(attempt));
                    continue;
                }
                return Err(classify_win32_fs_error("moving", dst, code, &e.to_string()));
            }
        }
    }
    Err(InstallError::new(
        ExitReason::FilesystemFailed,
        format!("Exhausted retries moving '{}'.", dst.display()),
    ))
}

pub fn remove_file_if_exists_with_retry(path: &Path) -> Result<(), InstallError> {
    remove_file_if_exists_with_retry_until(path, None)
}

/// Deadline-aware variant of `remove_file_if_exists_with_retry` (`Round-12 Medium 1`):
/// never sleeps past `deadline`, returning the transient error promptly so bounded cleanup queues
/// respect caller latency budgets while preserving pending records for retry!
pub fn remove_file_if_exists_with_retry_until(
    path: &Path,
    deadline: Option<Instant>,
) -> Result<(), InstallError> {
    if matches!(probe_win32_attributes(path)?, PathProbe::Missing) {
        return Ok(());
    }
    for attempt in 0..MAX_FILE_OP_ATTEMPTS {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                let code = e.raw_os_error().unwrap_or(0) as u32;
                if is_transient_win32_sharing_error(code)
                    && attempt + 1 < MAX_FILE_OP_ATTEMPTS
                    && sleep_retry_until(retry_backoff_delay(attempt), deadline)
                {
                    continue;
                }
                return Err(classify_win32_fs_error(
                    "removing",
                    path,
                    code,
                    &e.to_string(),
                ));
            }
        }
    }
    Ok(())
}

fn replace_file_same_volume_with_backup(
    dst: &Path,
    staged: &Path,
    backup_dst: &Path,
) -> Result<(), (InstallError, bool)> {
    let dst_w = path_to_wide_z(dst);
    let staged_w = path_to_wide_z(staged);
    let backup_w = path_to_wide_z(backup_dst);

    for attempt in 0..MAX_FILE_OP_ATTEMPTS {
        // SAFETY: Same-volume `ReplaceFileW` with verified non-reparse paths.
        let res = unsafe {
            ReplaceFileW(
                PCWSTR(dst_w.as_ptr()),
                PCWSTR(staged_w.as_ptr()),
                PCWSTR(backup_w.as_ptr()),
                REPLACEFILE_IGNORE_MERGE_ERRORS,
                None,
                None,
            )
        };
        match res {
            Ok(()) => return Ok(()),
            Err(e) => {
                let code = unsafe { GetLastError().0 };
                if code == ERROR_UNABLE_TO_MOVE_REPLACEMENT_2.0 {
                    return Err((
                        InstallError::with_win32(
                            ExitReason::FilesystemFailed,
                            format!(
                                "ReplaceFileW partial failure on '{}' (original preserved in backup): {e}",
                                dst.display()
                            ),
                            code,
                        ),
                        true,
                    ));
                }
                if code == ERROR_UNABLE_TO_MOVE_REPLACEMENT.0 {
                    if attempt + 1 < MAX_FILE_OP_ATTEMPTS {
                        thread::sleep(retry_backoff_delay(attempt));
                        continue;
                    }
                    return Err((
                        classify_win32_fs_error("replacing", dst, code, &e.to_string()),
                        false,
                    ));
                }
                if is_transient_win32_sharing_error(code) && attempt + 1 < MAX_FILE_OP_ATTEMPTS {
                    thread::sleep(retry_backoff_delay(attempt));
                    continue;
                }
                return Err((
                    classify_win32_fs_error("replacing", dst, code, &e.to_string()),
                    backup_dst.is_file(),
                ));
            }
        }
    }
    Err((
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Exhausted retries replacing '{}'.", dst.display()),
        ),
        backup_dst.is_file(),
    ))
}

/// Serialize immutable locator JSON and persist it using tracked atomic-write intent recording
/// (`Finding 2`, `Round-11 H1`, `Round-12 High 3`) so any abrupt exit mid-write leaves only
/// handle-verified leftovers in `<maintenance_root>\atomic-intents\` AND `PrepIntentRecord` /
/// `QuarantineManifest`!
fn persist_locator_tracked(
    env: &dyn OsIntegrationEnv,
    dir: &Path,
    dir_ntfs_id: NtfsObjectId,
    locator: &TxLocator,
    prep_intent_ctx: Option<(&dyn OsIntegrationEnv, NtfsObjectId, bool)>,
    quarantine_guard: Option<&mut RepairQuarantineGuard>,
) -> Result<(), InstallError> {
    let json_str = serde_json::to_string_pretty(locator).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing transaction locator: {e}"),
        )
    })?;
    let tmp_name = format!(".wisp-tmp-{}.tmp", generate_tx_id());
    if let Some((p_env, p_dir_ntfs_id, created_install_dir)) = prep_intent_ctx {
        let _ = update_prep_intent_for_locator_write(
            p_env,
            &locator.tx_id,
            dir,
            p_dir_ntfs_id,
            created_install_dir,
            &tmp_name,
            &json_str,
        )?;
    } else if let Some(qg) = quarantine_guard {
        qg.record_pending_locator_json(env, &tmp_name, &json_str)?;
    }
    write_tracked_target_dir_file_atomic(
        env,
        dir,
        dir_ntfs_id,
        TX_JOURNAL_FILENAME,
        Some(&tmp_name),
        json_str.as_bytes(),
    )
}

fn is_optional_payload_file(name: &str) -> bool {
    PAYLOAD_INVENTORY_V1
        .iter()
        .any(|e| !e.required && e.name.eq_ignore_ascii_case(name))
}

fn write_verified_bytes_to_backup(
    raw: &[u8],
    dst: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<(), InstallError> {
    if raw.len() as u64 != expected_size {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Backup byte length mismatch for '{}'.", dst.display()),
        ));
    }
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)
        .map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed creating backup '{}': {e}", dst.display()),
            )
        })?;
    f.write_all(raw).and_then(|()| f.sync_all()).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed writing backup '{}': {e}", dst.display()),
        )
    })?;
    drop(f);
    let pin = PinnedReadFileGuard::open_verified(dst)?;
    let (actual_sha, actual_size) = pin.sha256_and_size()?;
    if !constant_time_eq(actual_sha.as_bytes(), expected_sha256.as_bytes())
        || actual_size != expected_size
    {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Backup readback verification failed for '{}'.",
                dst.display()
            ),
        ));
    }
    Ok(())
}

/// Shared coordinated rollback handler used by BOTH install/update and uninstall (`B1`, `M14`).
fn execute_coordinated_rollback(
    target_dir: &Path,
    locator: TxLocator,
    evidence: TxEvidence,
    env: &dyn OsIntegrationEnv,
    log_kind: MaintenanceLogKind,
    primary_err: InstallError,
) -> InstallError {
    let tx_id = locator.tx_id.clone();
    let ev_path = tx_evidence_path_in_env(env, &tx_id).unwrap_or_default();
    let actual_dir_id = query_ntfs_object_id(target_dir).unwrap_or(locator.target_dir_ntfs_id);
    let validated = ValidatedTransaction::validate_corroborated(
        target_dir.to_path_buf(),
        actual_dir_id,
        locator,
        evidence,
        ev_path,
        env,
    );
    let rb = validated.and_then(|vt| rollback_validated_transaction(&vt, env));
    match rb {
        Ok((restored, removed, hkcu_restored)) => {
            append_maintenance_log_in_dir(
                &env.logs_root(),
                log_kind,
                &tx_id,
                "tx_aborted_rolled_back",
                &format!(
                    "Aborted before commit and rolled back cleanly (restored={restored}, removed_added={removed}, hkcu_restored={hkcu_restored}): {primary_err}"
                ),
                Some(primary_err.reason),
                primary_err.win32_code,
            );
            primary_err.with_rollback(RollbackDisposition::RolledBack)
        }
        Err(rb_err) => {
            append_maintenance_log_in_dir(
                &env.logs_root(),
                log_kind,
                &tx_id,
                "tx_rollback_incomplete",
                &format!("Primary error: {primary_err} | Rollback error: {rb_err}"),
                Some(ExitReason::RecoveryRequired),
                rb_err.win32_code,
            );
            InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "{primary_err}\nAutomatic rollback was incomplete ({rb_err}). Re-run Wisp Setup with --repair to recover."
                ),
            )
            .with_rollback(RollbackDisposition::IncompleteRollback)
        }
    }
}

/// Shared single-file atomic commit coordinator (`B1`, `B3`, `M14`, Findings 2 & 8):
/// - Validates prospective committed `TxEvidence` via `ValidatedTransaction::validate_corroborated`
///   STRICTLY BEFORE persisting `committed = true` so a writer can NEVER commit evidence that its
///   own recovery reader would reject (`B3`)!
/// - Atomically flips `evidence.committed = true` & `evidence.phase = TxPhase::Committed` in ONE
///   single atomic replacement of ACL-protected `TxEvidence` (never touching `.wisp-tx-journal.json`!).
/// - On commit write error, checks durable on-disk evidence:
///   - Committed on disk -> completes as committed (never returning `NotMutated`!).
///   - Uncommitted on disk -> runs `execute_coordinated_rollback`.
///   - Unreadable/ambiguous -> preserves evidence and returns `RecoveryRequired` (`IncompleteRollback`).
/// - Once committed on disk, returns the ALREADY-VALIDATED `ValidatedTransaction` (never `.ok()`!).
fn commit_or_rollback_transaction(
    target_dir: &Path,
    locator: &TxLocator,
    evidence: &mut TxEvidence,
    env: &dyn OsIntegrationEnv,
    log_kind: MaintenanceLogKind,
    inject_commit_failure: bool,
    installed_pins: &mut Option<Vec<(InstalledFileRecord, PinnedReadFileGuard)>>,
) -> Result<ValidatedTransaction, InstallError> {
    let prev_phase = evidence.phase;

    // Verify EVERY pinned installed file path is STILL unchanged while keeping all
    // `FILE_SHARE_READ`-only handles OPEN THROUGH durable commit persistence (`High #1`)!
    if let Some(ref pins) = *installed_pins {
        for (rec, pin) in pins {
            if let Err(pin_err) = pin.verify_path_unchanged(&target_dir.join(&rec.name)) {
                installed_pins.take();
                return Err(execute_coordinated_rollback(
                    target_dir,
                    locator.clone(),
                    evidence.clone(),
                    env,
                    log_kind,
                    pin_err,
                ));
            }
        }
    }

    let ev_path = match tx_evidence_path_in_env(env, &locator.tx_id) {
        Ok(p) => p,
        Err(e) => {
            installed_pins.take();
            return Err(execute_coordinated_rollback(
                target_dir,
                locator.clone(),
                evidence.clone(),
                env,
                log_kind,
                e,
            ));
        }
    };
    let actual_dir_id = match query_ntfs_object_id(target_dir) {
        Some(id) => id,
        None => {
            installed_pins.take();
            return Err(execute_coordinated_rollback(
                target_dir,
                locator.clone(),
                evidence.clone(),
                env,
                log_kind,
                InstallError::new(
                    ExitReason::FilesystemFailed,
                    "Unable to verify installation directory NTFS identity before commit.",
                ),
            ));
        }
    };

    // Validate the prospective committed evidence AND serialized size cap BEFORE persisting
    // `committed = true` (`B3`)!
    let mut prospective = evidence.clone();
    prospective.phase = TxPhase::Committed;
    prospective.committed = true;
    prospective.generation = prospective.generation.saturating_add(1);
    let mut prevalidated = match check_evidence_within_cap(&prospective).and_then(|_| {
        ValidatedTransaction::validate_corroborated(
            target_dir.to_path_buf(),
            actual_dir_id,
            locator.clone(),
            prospective,
            ev_path,
            env,
        )
    }) {
        Ok(vt) => vt,
        Err(val_err) => {
            installed_pins.take();
            return Err(execute_coordinated_rollback(
                target_dir,
                locator.clone(),
                evidence.clone(),
                env,
                log_kind,
                val_err,
            ));
        }
    };

    evidence.phase = TxPhase::Committed;
    evidence.committed = true;

    let commit_write = if inject_commit_failure {
        evidence.phase = prev_phase;
        evidence.committed = false;
        Err(InstallError::new(
            ExitReason::FilesystemFailed,
            "Injected failure during authoritative commit persistence.",
        ))
    } else {
        persist_tx_evidence(env, evidence).map(|_| ())
    };

    if let Err(commit_err) = commit_write {
        match ValidatedTransaction::load_with_evidence(target_dir, env) {
            Ok(Some(vt)) if vt.is_committed() => {
                return Ok(vt);
            }
            Ok(Some(vt)) => {
                // Release read pins strictly BEFORE rollback restores previous files (`High #1`)!
                installed_pins.take();
                return Err(execute_coordinated_rollback(
                    target_dir,
                    vt.locator,
                    vt.evidence,
                    env,
                    log_kind,
                    commit_err,
                ));
            }
            Ok(None) | Err(_) => {
                installed_pins.take();
                evidence.phase = prev_phase;
                evidence.committed = false;
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Commit persistence failed ({commit_err}) and durable state could not be verified. Re-run Wisp Setup with --repair."
                    ),
                )
                .with_rollback(RollbackDisposition::IncompleteRollback));
            }
        }
    }

    // Durable commit landed on disk while all installed-file handles remained pinned; caller
    // retains them through post-commit finalization and drops them alongside `dir_guard`!
    prevalidated.evidence.generation = evidence.generation;
    Ok(prevalidated)
}

// ── Public Production Transaction Entry Points ──────────────────────────────────────────────

pub fn execute_zip_payload_transaction(
    req: &PayloadTransactionRequest,
    zip_bytes: &[u8],
    on_progress: impl FnMut(ProgressUpdate),
) -> Result<TransactionCommitReport, InstallError> {
    let extracted = extract_verified_zip_bytes(zip_bytes)?;
    execute_extracted_payload_transaction(req, &extracted, on_progress)
}

#[allow(clippy::default_constructed_unit_structs)]
pub fn execute_extracted_payload_transaction(
    req: &PayloadTransactionRequest,
    files: &[ExtractedPayloadFile],
    on_progress: impl FnMut(ProgressUpdate),
) -> Result<TransactionCommitReport, InstallError> {
    execute_extracted_payload_transaction_core(
        req,
        files,
        &RealWindowsEnv,
        TransactionFaultHooks::default(),
        on_progress,
    )
}

#[cfg(any(test, feature = "test-helpers"))]
pub fn execute_zip_payload_transaction_in_env(
    req: &PayloadTransactionRequest,
    zip_bytes: &[u8],
    env: &dyn OsIntegrationEnv,
    hooks: TransactionFaultHooks,
    on_progress: impl FnMut(ProgressUpdate),
) -> Result<TransactionCommitReport, InstallError> {
    let extracted = extract_verified_zip_bytes(zip_bytes)?;
    execute_extracted_payload_transaction_core(req, &extracted, env, hooks, on_progress)
}

// ── Unified 8-Phase Coordinator ─────────────────────────────────────────────────────────────

#[allow(clippy::too_many_lines)]
#[cfg_attr(
    not(any(test, feature = "test-helpers")),
    allow(unused_variables, unused_mut)
)]
fn execute_extracted_payload_transaction_core(
    req: &PayloadTransactionRequest,
    files: &[ExtractedPayloadFile],
    env: &dyn OsIntegrationEnv,
    hooks: TransactionFaultHooks,
    mut on_progress: impl FnMut(ProgressUpdate),
) -> Result<TransactionCommitReport, InstallError> {
    let log_kind = match req.mode {
        TransactionMode::Setup { .. } => MaintenanceLogKind::Install,
        TransactionMode::InPlaceUpdate => MaintenanceLogKind::Update,
    };
    let is_repair = matches!(req.mode, TransactionMode::Setup { repair: true, .. });
    validate_tx_id(&req.tx_id)?;
    let version = validate_release_version(&req.target_version)?;
    let release_policy = trusted_release_policy();

    // ── Phase 1: Preflight (strict non-elevated per-user policy BEFORE any shutdown/mutation) ──
    on_progress(ProgressUpdate {
        percent: 5,
        step: "Checking system compatibility and permissions…",
    });
    let win_build = check_windows_compatibility()?;
    let _ = enforce_per_user_elevation_policy_in_env(false, env)?;
    let target_dir = validate_install_dir_path(&req.target_dir)?;
    ensure_current_exe_not_colliding_with_target(&target_dir)?;

    let total_payload_bytes: u64 = files.iter().map(|f| f.bytes.len() as u64).sum();
    if !files.iter().any(|f| f.name == PRIMARY_EXE_NAME)
        || !files.iter().any(|f| f.name == MAINTENANCE_EXE_NAME)
    {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            "Release payload is missing required wisp.exe or wisp-maintenance.exe.",
        ));
    }
    for f in files {
        if matches!(f.name, PRIMARY_EXE_NAME | MAINTENANCE_EXE_NAME) {
            validate_pe_x64_bytes(&f.bytes, f.name)?;
        }
    }

    let maint_lock = MaintenanceLock::try_acquire_in_dir(
        &env.maintenance_root(),
        &req.tx_id,
        match req.mode {
            TransactionMode::Setup { repair: true, .. } => "repair",
            TransactionMode::Setup { .. } => "install",
            TransactionMode::InPlaceUpdate => "update",
        },
    )?;

    append_maintenance_log_in_dir(
        &env.logs_root(),
        log_kind,
        &req.tx_id,
        "tx_begin",
        &format!(
            "target='{}' version={version} win_build={win_build} mode={:?}",
            target_dir.display(),
            req.mode
        ),
        None,
        None,
    );

    // Revalidate target directory NTFS identity STRICTLY INSIDE `MaintenanceLock` BEFORE recovery
    // can touch anything (`H1`).
    if let Some(ref binding) = req.expected_target_binding
        && query_ntfs_object_id(&target_dir) != Some(binding.target_dir_ntfs_id)
    {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Target installation directory NTFS identity changed before transaction started; refusing mutation.",
        ));
    }

    // Recover any interrupted prior transaction BEFORE classifying ownership.
    // On explicit `--repair`, quarantine ONLY genuinely corrupt/missing locator/evidence JSON
    // (`B1`, `B2`) with a reversible `RepairQuarantineGuard` that restores on pre-commit abort and
    // deletes corroborated temp dirs ONLY after replacement commits! Transient sharing/ACL/I/O
    // errors ALWAYS preserve rollback data and abort cleanly.
    let mut quarantine_guard: Option<RepairQuarantineGuard> = None;
    if let Err((load_kind, err)) =
        recover_interrupted_transaction_classified_in_env(&target_dir, env)
    {
        if is_repair && load_kind == RecoveryLoadErrorKind::CorruptOrMissingEvidence {
            quarantine_guard = Some(prepare_repair_corrupt_evidence_quarantine_in_env(
                &target_dir,
                env,
            )?);
        } else if is_repair && load_kind == RecoveryLoadErrorKind::CommittedDiverged {
            quarantine_guard = Some(prepare_repair_committed_divergence_reconciliation_in_env(
                &target_dir,
                env,
            )?);
        } else if is_repair && load_kind == RecoveryLoadErrorKind::StaleRollbackCheckpoint {
            quarantine_guard = Some(
                prepare_repair_stale_rollback_checkpoint_reconciliation_in_env(&target_dir, env)?,
            );
        } else {
            return Err(err);
        }
    }

    // Safe quarantine restoration helper (`B1`):
    // - ONLY restores the quarantined predecessor when NO new active transaction needs recovery
    //   (`NotMutated` or verified `RolledBack` AND `.wisp-tx-journal.json` is absent on disk).
    // - On `IncompleteRollback` or if an active locator exists, preserves the new active
    //   transaction as authoritative instead of overwriting it with old corrupt bytes!
    // - Propagates any restore write failure explicitly instead of discarding it.
    let restore_quarantine_on_err = |quarantine_guard: &mut Option<RepairQuarantineGuard>,
                                     err: InstallError|
     -> InstallError {
        let Some(ref mut qg) = *quarantine_guard else {
            return err;
        };
        let active_locator_missing = matches!(
            probe_win32_attributes(&target_dir.join(TX_JOURNAL_FILENAME)),
            Ok(PathProbe::Missing)
        );
        let safe_to_restore = matches!(
            err.rollback,
            RollbackDisposition::NotMutated | RollbackDisposition::RolledBack
        ) && active_locator_missing;
        if !safe_to_restore {
            qg.preserve_active_transaction();
            return err;
        }
        if let Err(restore_err) = qg.restore_on_abort(env) {
            append_maintenance_log_in_dir(
                &env.logs_root(),
                log_kind,
                &req.tx_id,
                "quarantine_restore_failed",
                &format!("Primary error: {err} | Quarantine restore error: {restore_err}"),
                Some(ExitReason::RecoveryRequired),
                restore_err.win32_code,
            );
            return InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "{err}\nAdditionally failed restoring quarantined predecessor metadata ({restore_err})."
                ),
            )
            .with_rollback(RollbackDisposition::IncompleteRollback);
        }
        err
    };

    if let Err(e) = reconcile_tracked_atomic_write_leftovers_in_env(env, &target_dir) {
        return Err(restore_quarantine_on_err(&mut quarantine_guard, e));
    }

    let classification = match classify_install_dir_in_env(&target_dir, env) {
        Ok(c) => c,
        Err(e) => return Err(restore_quarantine_on_err(&mut quarantine_guard, e)),
    };

    // Unconditional `expected_install_id` enforcement (`H1`): if a native installation ID was
    // required, ANY classification other than `NativeInstalled` matching that exact ID is rejected!
    if let Some(ref want_id) = req.expected_install_id
        && !want_id.is_empty()
    {
        match &classification {
            InstallClassification::NativeInstalled(r) if r.install_id == *want_id => {}
            _ => {
                return Err(restore_quarantine_on_err(
                    &mut quarantine_guard,
                    InstallError::new(
                        ExitReason::OwnershipFailed,
                        "Required native installation identity is missing or changed before update began; refusing to mutate target.",
                    ),
                ));
            }
        }
    }
    if let Some(ref binding) = req.expected_target_binding {
        if !binding
            .expected_kind
            .matches_classification(&classification)
        {
            return Err(restore_quarantine_on_err(
                &mut quarantine_guard,
                InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Target installation classification changed before transaction began; refusing mutation.",
                ),
            ));
        }
        if let Some(ref want_exe_sha) = binding.expected_exe_sha256 {
            let exe_matches = sha256_hex_file(&target_dir.join(PRIMARY_EXE_NAME))
                .ok()
                .is_some_and(|(sha, _)| constant_time_eq(sha.as_bytes(), want_exe_sha.as_bytes()));
            if !exe_matches {
                return Err(restore_quarantine_on_err(
                    &mut quarantine_guard,
                    InstallError::new(
                        ExitReason::OwnershipFailed,
                        "Target wisp.exe digest changed before update began; refusing mutation.",
                    ),
                ));
            }
        }
    }

    match &classification {
        InstallClassification::ForeignNonEmpty { sample_entry } => {
            let err = InstallError::new(
                ExitReason::OwnershipFailed,
                format!(
                    "Refusing to modify folder '{}' because it contains unrelated file/folder '{sample_entry}'. Choose an empty folder or a dedicated subfolder such as '{}\\Wisp'.",
                    target_dir.display(),
                    target_dir.display()
                ),
            );
            append_maintenance_log_in_dir(
                &env.logs_root(),
                log_kind,
                &req.tx_id,
                "preflight_rejected",
                &err.message,
                Some(err.reason),
                err.win32_code,
            );
            return Err(restore_quarantine_on_err(&mut quarantine_guard, err));
        }
        InstallClassification::FreshEmpty if matches!(req.mode, TransactionMode::InPlaceUpdate) => {
            return Err(restore_quarantine_on_err(
                &mut quarantine_guard,
                InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Cannot run in-place update on an empty directory.",
                ),
            ));
        }
        InstallClassification::Inconsistent { reason } if !is_repair => {
            return Err(restore_quarantine_on_err(
                &mut quarantine_guard,
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Installation in '{}' is inconsistent ({reason}). Re-run Wisp Setup with --repair to restore it cleanly.",
                        target_dir.display()
                    ),
                ),
            ));
        }
        _ => {}
    }

    let required_bytes = total_payload_bytes
        .saturating_mul(3)
        .saturating_add(DISK_SPACE_SAFETY_MARGIN_BYTES);
    if let Err(e) = check_sufficient_disk_space(&target_dir, required_bytes) {
        return Err(restore_quarantine_on_err(&mut quarantine_guard, e));
    }

    let mut repaired_files = 0usize;
    if is_repair {
        for f in files {
            let p = target_dir.join(f.name);
            let matches_on_disk = sha256_hex_file(&p).ok().is_some_and(|(sha, sz)| {
                constant_time_eq(sha.as_bytes(), f.sha256.as_bytes()) && sz == f.bytes.len() as u64
            });
            if !matches_on_disk {
                repaired_files += 1;
            }
        }
    }

    let prev_receipt = read_and_validate_receipt(&target_dir).ok().flatten();
    let prev_prefs = read_existing_preferences_in_env(&target_dir, env);
    let previous_version = prev_receipt.as_ref().map(|r| r.version.clone());
    let is_portable_update = matches!(
        (&req.mode, &classification),
        (
            TransactionMode::InPlaceUpdate,
            InstallClassification::PortableOnly
        )
    );
    let is_legacy_inno = matches!(classification, InstallClassification::LegacyInno { .. });

    let mut expected_legacy_inno_files = Vec::new();
    if is_legacy_inno && !is_portable_update {
        for legacy_name in ["unins000.exe", "unins000.dat"] {
            let p = target_dir.join(legacy_name);
            let present = match probe_win32_attributes(&p) {
                Ok(PathProbe::Present(_)) => true,
                Ok(PathProbe::Missing) => false,
                Err(e) => return Err(restore_quarantine_on_err(&mut quarantine_guard, e)),
            };
            if present {
                if let Err(e) = verify_existing_file_safe_to_mutate(&p) {
                    return Err(restore_quarantine_on_err(&mut quarantine_guard, e));
                }
                let (sha, sz) = match sha256_hex_file(&p) {
                    Ok(v) => v,
                    Err(e) => return Err(restore_quarantine_on_err(&mut quarantine_guard, e)),
                };
                expected_legacy_inno_files.push(BackedUpFileRecord {
                    name: legacy_name.to_string(),
                    sha256: sha,
                    size_bytes: sz,
                });
            }
        }
    }

    // ── Phase 2: Quiesce running processes from `target_dir` BEFORE capturing HKCU state (`H6`) ──
    on_progress(ProgressUpdate {
        percent: 18,
        step: "Closing running Wisp instance cleanly…",
    });
    if let Err(e) = quiesce_running_wisp_in_dir(
        &target_dir,
        match req.mode {
            TransactionMode::Setup { .. } => "setup",
            TransactionMode::InPlaceUpdate => "in_place_update",
        },
        Duration::from_secs(12),
        None,
        is_legacy_inno,
    ) {
        return Err(restore_quarantine_on_err(&mut quarantine_guard, e));
    }

    // Fallible HKCU snapshot capture STRICTLY AFTER quiescence and under `MaintenanceLock` (`H6`, `H30`).
    let hkcu_snapshot = match env.capture_hkcu_snapshot() {
        Ok(s) => s,
        Err(e) => return Err(restore_quarantine_on_err(&mut quarantine_guard, e)),
    };

    // ── Phase 3: Guarded Preparation (`Finding 8`), Pin Handles (`B4`), Evidence Gen-1 + Immutable Locator (`Finding 2`) ──
    on_progress(ProgressUpdate {
        percent: 32,
        step: "Staging verified files on target volume…",
    });
    let mut prep_guard = PreparationGuard::default();
    let created_install_dir = match probe_win32_attributes(&target_dir) {
        Ok(PathProbe::Missing) => true,
        Ok(PathProbe::Present(_)) => false,
        Err(e) => return Err(restore_quarantine_on_err(&mut quarantine_guard, e)),
    };

    struct PreparedTxState {
        dir_guard: DirectoryHandleGuard,
        stage_guard: DirectoryHandleGuard,
        backup_guard: DirectoryHandleGuard,
        stage_dir: PathBuf,
        backup_dir: PathBuf,
        locator: TxLocator,
        evidence: TxEvidence,
        expected_orig_exe_sha256: Option<String>,
        /// Pre-validated original `.wisp-install.json` bytes + `(sha256, size)` captured BEFORE
        /// `persist_locator` so Phase 4 secures an authentic bounded backup BEFORE any payload
        /// file is replaced, making late live-receipt tampering 100% recoverable (`B2`)!
        initial_orig_receipt: Option<(Vec<u8>, String, u64)>,
    }

    let init_res = (|| -> Result<PreparedTxState, InstallError> {
        if created_install_dir {
            reject_reparse_points_in_ancestry(&target_dir)?;
            fs::create_dir_all(&target_dir).map_err(|e| {
                InstallError::new(
                    ExitReason::FilesystemFailed,
                    format!(
                        "Failed creating installation directory '{}': {e}",
                        target_dir.display()
                    ),
                )
            })?;
            prep_guard.created_install_dir = Some(target_dir.clone());
        }
        let dir_guard = DirectoryHandleGuard::open_verified(&target_dir)?;

        // Revalidate target directory identity, classification, install ID, and original `wisp.exe`
        // bytes AFTER quiescence and AFTER pinning `dir_guard` (`#5 / H1`).
        if let Some(ref binding) = req.expected_target_binding
            && dir_guard.ntfs_id() != binding.target_dir_ntfs_id
        {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Target directory NTFS identity changed while pinning directory handle.",
            ));
        }
        if !created_install_dir {
            let recheck_class = classify_install_dir_in_env(&target_dir, env)?;
            if let Some(ref want_id) = req.expected_install_id
                && !want_id.is_empty()
            {
                match &recheck_class {
                    InstallClassification::NativeInstalled(r) if r.install_id == *want_id => {}
                    _ => {
                        return Err(InstallError::new(
                            ExitReason::OwnershipFailed,
                            "Required native installation identity changed after quiescence; refusing mutation.",
                        ));
                    }
                }
            }
            if let Some(ref binding) = req.expected_target_binding
                && !binding.expected_kind.matches_classification(&recheck_class)
            {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Target installation classification changed after quiescence; refusing mutation.",
                ));
            }
        }
        let orig_exe_path = target_dir.join(PRIMARY_EXE_NAME);
        let pinned_orig_exe_sha = if matches!(
            probe_win32_attributes(&orig_exe_path)?,
            PathProbe::Present(_)
        ) {
            let exe_pin = PinnedReadFileGuard::open_verified(&orig_exe_path)?;
            let (sha, _) = exe_pin.sha256_and_size()?;
            Some(sha)
        } else {
            None
        };
        if let Some(ref binding) = req.expected_target_binding
            && let Some(ref want_exe_sha) = binding.expected_exe_sha256
        {
            let matches_now = pinned_orig_exe_sha
                .as_deref()
                .is_some_and(|s| constant_time_eq(s.as_bytes(), want_exe_sha.as_bytes()));
            if !matches_now {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Target wisp.exe changed after quiescence; refusing to overwrite concurrent modification.",
                ));
            }
        }
        let expected_orig_exe_sha256 = req
            .expected_target_binding
            .as_ref()
            .and_then(|b| b.expected_exe_sha256.clone())
            .or(pinned_orig_exe_sha);

        // Capture & validate original `.wisp-install.json` BEFORE `persist_locator` (`B2`, `Round-8 High #2`):
        // - ALWAYS enforces `MAX_RECEIPT_BYTES` (even during `--repair`!) so an oversized 135KB
        //   original receipt is NEVER overwritten or lost on rollback — refused cleanly as `NotMutated`!
        // - For valid receipts (or small `<= 128 KiB` corrupt receipts during `--repair`), captures
        //   exact bytes for immediate backup at Phase 4 entry so any later tampering or rollback
        //   restores the original receipt byte-for-byte!
        let initial_orig_receipt = if !is_portable_update && !created_install_dir {
            let receipt_path = target_dir.join(INSTALL_RECEIPT_FILENAME);
            if matches!(
                probe_win32_attributes(&receipt_path)?,
                PathProbe::Present(_)
            ) {
                verify_existing_file_safe_to_mutate(&receipt_path)?;
                let r_pin = PinnedReadFileGuard::open_verified(&receipt_path)?;
                let raw = r_pin.read_all_capped(MAX_RECEIPT_BYTES).map_err(|e| {
                    let reason = if e.reason == ExitReason::PayloadIntegrity {
                        ExitReason::OwnershipFailed
                    } else {
                        e.reason
                    };
                    InstallError::new(
                        reason,
                        format!(
                            "Live install receipt exceeds {} byte limit or failed bounded read during preflight: {}",
                            MAX_RECEIPT_BYTES, e.message
                        ),
                    )
                })?;
                if !is_repair || prev_receipt.is_some() {
                    let parsed =
                        parse_and_validate_receipt_bytes(&raw, &target_dir, &receipt_path)?;
                    if let Some(ref want_id) = prev_prefs.install_id
                        && !want_id.is_empty()
                        && parsed.install_id != *want_id
                    {
                        return Err(InstallError::new(
                            ExitReason::OwnershipFailed,
                            "Live installation receipt install_id changed concurrently before transaction began.",
                        ));
                    }
                }
                let orig_sha = sha256_hex_bytes(&raw);
                let orig_size = raw.len() as u64;
                Some((raw, orig_sha, orig_size))
            } else {
                None
            }
        } else {
            None
        };

        // Round-9 Blocker #2 + Round-10 H4 + Round-11 L1:
        // - Under an active `--repair` quarantine guard, durably register this replacement tx ID
        //   into `manifest-<q_id>.json` and `active-<dir_key>.json` BEFORE creating temp dirs.
        // - Otherwise (including first installs into empty/new dirs!), persist a single discoverable
        //   `PrepIntentRecord` preserving the true `created_install_dir` BEFORE creating
        //   `.wisp-stage-<tx>` / `.wisp-bak-<tx>`!
        if let Some(ref mut qg) = quarantine_guard {
            qg.register_replacement_tx(env, &req.tx_id)?;
        } else {
            let prep_path = record_prep_intent(
                env,
                &req.tx_id,
                &target_dir,
                dir_guard.ntfs_id(),
                created_install_dir,
            )?;
            prep_guard.created_prep_intent = Some(prep_path);
        }

        let stage_name = format!(".wisp-stage-{}", req.tx_id);
        let backup_name = format!(".wisp-bak-{}", req.tx_id);
        let stage_dir = target_dir.join(&stage_name);
        let backup_dir = target_dir.join(&backup_name);
        create_private_dir(&stage_dir, true)?;
        prep_guard.created_stage_dir = Some(stage_dir.clone());
        create_private_dir(&backup_dir, true)?;
        prep_guard.created_backup_dir = Some(backup_dir.clone());

        let stage_guard = DirectoryHandleGuard::open_verified(&stage_dir)?;
        let backup_guard = DirectoryHandleGuard::open_verified(&backup_dir)?;

        #[cfg(any(test, feature = "test-helpers"))]
        if hooks.simulate_abrupt_exit_after_temp_dirs_before_own_records {
            prep_guard.disarm();
            if let Some(ref mut qg) = quarantine_guard {
                qg.preserve_active_transaction();
            }
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Simulated abrupt process exit after temp dir creation before OwnedTempDirRecord persistence.",
            ));
        }

        // Persist independently verified private ownership records for both temp dirs at creation
        // time (`B2`) so `--repair` never trusts a partial locator alone to authorize deletion.
        let stage_own_rec = record_owned_temp_dir(
            env,
            &req.tx_id,
            &target_dir,
            dir_guard.ntfs_id(),
            &stage_name,
            stage_guard.ntfs_id(),
        )?;
        prep_guard.created_owned_temp_records.push(stage_own_rec);
        let bak_own_rec = record_owned_temp_dir(
            env,
            &req.tx_id,
            &target_dir,
            dir_guard.ntfs_id(),
            &backup_name,
            backup_guard.ntfs_id(),
        )?;
        prep_guard.created_owned_temp_records.push(bak_own_rec);

        #[cfg(any(test, feature = "test-helpers"))]
        if hooks.simulate_abrupt_exit_after_own_records_before_locator {
            prep_guard.disarm();
            if let Some(ref mut qg) = quarantine_guard {
                qg.preserve_active_transaction();
            }
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Simulated abrupt process exit after OwnedTempDirRecord persistence before locator write.",
            ));
        }

        let started_at_utc = now_utc_iso8601();
        let operation = match req.mode {
            TransactionMode::Setup { repair: true, .. } => TxOperation::Repair,
            TransactionMode::Setup { .. } => TxOperation::Install,
            TransactionMode::InPlaceUpdate => TxOperation::Update,
        };
        let locator = TxLocator {
            schema_version: 3,
            tx_id: req.tx_id.clone(),
            operation,
            target_dir: target_dir.to_string_lossy().into_owned(),
            target_dir_ntfs_id: dir_guard.ntfs_id(),
            expected_install_id: prev_prefs.install_id.clone(),
            started_at_utc: started_at_utc.clone(),
        };
        let planned_staged_digests: Vec<InstalledFileRecord> = files
            .iter()
            .map(|f| InstalledFileRecord {
                name: f.name.to_string(),
                sha256: f.sha256.clone(),
                size_bytes: f.bytes.len() as u64,
            })
            .collect();
        let predecessor_cleanup_dirs = quarantine_guard
            .as_ref()
            .map(|qg| qg.predecessor_cleanup_dirs())
            .unwrap_or_default();
        let mut predecessor_cleanup_digests = quarantine_guard
            .as_ref()
            .map(|qg| qg.predecessor_cleanup_digests())
            .unwrap_or_default();
        if quarantine_guard.is_some() {
            for staged in &planned_staged_digests {
                if !predecessor_cleanup_digests
                    .iter()
                    .any(|x| x.name.eq_ignore_ascii_case(&staged.name) && x.sha256 == staged.sha256)
                {
                    predecessor_cleanup_digests.push(staged.clone());
                }
            }
        }
        let mut evidence = TxEvidence {
            schema_version: 4,
            generation: 0,
            tx_id: req.tx_id.clone(),
            operation,
            phase: TxPhase::Preparing,
            target_dir: locator.target_dir.clone(),
            target_dir_ntfs_id: dir_guard.ntfs_id(),
            target_version: Some(version.clone()),
            previous_version,
            expected_install_id: prev_prefs.install_id.clone(),
            created_install_dir,
            is_legacy_inno_migration: is_legacy_inno,
            pending_legacy_inno_cleanup: is_legacy_inno && !is_portable_update,
            expected_legacy_inno_files,
            post_commit_shortcuts: PostCommitShortcuts::None,
            hkcu_snapshot,
            hkcu_mutations: HkcuMutationPlan::default(),
            hkcu_mutated: false,
            planned_add_digests: Vec::new(),
            staged_digests: planned_staged_digests,
            backed_up_digests: Vec::new(),
            expected_uninstall_digests: Vec::new(),
            retired_exe: None,
            supersedes_quarantine_id: quarantine_guard
                .as_ref()
                .map(|qg| qg.quarantine_id().to_string()),
            predecessor_cleanup_dirs,
            predecessor_cleanup_digests,
            committed_install_id: None,
            committed_receipt_sha256: None,
            rollback_completed: false,
            committed: false,
            started_at_utc,
        };

        // Pre-mutation evidence self-validation & reader-cap check (`B3`): prove our recovery
        // reader accepts the initial evidence AND fits within `MAX_EVIDENCE_BYTES` BEFORE writing
        // locator or mutating ANY installation files!
        let mut prospective_init = evidence.clone();
        prospective_init.generation = 1;
        let _ = check_evidence_within_cap(&prospective_init)?;
        let prospective_ev_path = tx_evidence_path_in_env(env, &locator.tx_id)?;
        let _ = ValidatedTransaction::validate_corroborated(
            target_dir.clone(),
            dir_guard.ntfs_id(),
            locator.clone(),
            prospective_init,
            prospective_ev_path,
            env,
        )?;

        // Persist generation 1 of protected evidence FIRST, then immutable locator ONCE (`Finding 2`, `Round-11 H1`).
        let ev_path = persist_tx_evidence(env, &mut evidence)?;
        prep_guard.created_evidence_path = Some(ev_path);
        let prep_ctx =
            quarantine_guard
                .is_none()
                .then_some((env, dir_guard.ntfs_id(), created_install_dir));
        persist_locator_tracked(
            env,
            &target_dir,
            dir_guard.ntfs_id(),
            &locator,
            prep_ctx,
            quarantine_guard.as_mut(),
        )?;
        clear_prep_intent(env, &target_dir);
        prep_guard.disarm();
        Ok(PreparedTxState {
            dir_guard,
            stage_guard,
            backup_guard,
            stage_dir,
            backup_dir,
            locator,
            evidence,
            expected_orig_exe_sha256,
            initial_orig_receipt,
        })
    })();

    let PreparedTxState {
        dir_guard,
        stage_guard,
        backup_guard,
        stage_dir,
        backup_dir,
        locator,
        mut evidence,
        expected_orig_exe_sha256,
        initial_orig_receipt,
    } = match init_res {
        Ok(st) => st,
        Err(err) => {
            // Handles inside the closure are already dropped; remove ONLY exclusively created prep artifacts (`Finding 8`).
            prep_guard.cleanup_uninitialized();
            return Err(restore_quarantine_on_err(&mut quarantine_guard, err));
        }
    };

    // Round-8 B1: Intentionally keep `active-<dir_key>.json` on disk across the entire
    // replacement transaction (linked via `evidence.supersedes_quarantine_id`) until checked
    // post-commit retirement in `finalize_committed_transaction`!

    let mut warnings: Vec<String> = Vec::new();
    let mut staged_records = Vec::with_capacity(files.len());
    let mut installed_pins: Vec<(InstalledFileRecord, PinnedReadFileGuard)> =
        Vec::with_capacity(files.len() + 1);
    let mut receipt_pin: Option<(InstalledFileRecord, PinnedReadFileGuard)> = None;
    let mut simulated_crash = false;

    // ── Unified Pre-Commit Mutation Block (Phases 3b -> 4 -> 5) ─────────────────────────────
    let precommit_res: Result<(), InstallError> = (|| {
        // Phase 3b: Stage every file exclusively on target volume, sync, re-hash via pinned handle, check Authenticode.
        for file in files {
            stage_guard.verify_unchanged(&stage_dir)?;
            let staged_path = stage_dir.join(file.name);
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged_path)
                .and_then(|mut f| {
                    f.write_all(&file.bytes)?;
                    f.sync_all()
                })
                .map_err(|e| {
                    InstallError::new(
                        ExitReason::FilesystemFailed,
                        format!("Failed staging '{}' on target volume: {e}", file.name),
                    )
                })?;

            let pin = PinnedReadFileGuard::open_verified(&staged_path)?;
            let (actual_sha, actual_size) = pin.sha256_and_size()?;
            if !constant_time_eq(actual_sha.as_bytes(), file.sha256.as_bytes())
                || actual_size != file.bytes.len() as u64
            {
                return Err(InstallError::new(
                    ExitReason::PayloadIntegrity,
                    format!("Staged file '{}' failed SHA-256 verification.", file.name),
                ));
            }
            if release_policy.require_authenticode
                && matches!(file.name, PRIMARY_EXE_NAME | MAINTENANCE_EXE_NAME)
            {
                verify_authenticode_signature(&staged_path, release_policy.expected_publisher)?;
            }
            drop(pin);
            staged_records.push(InstalledFileRecord {
                name: file.name.to_string(),
                sha256: actual_sha,
                size_bytes: actual_size,
            });
        }

        // Phase 4: Transition to `Replacing`, secure the pre-validated original `.wisp-install.json`
        // backup FIRST (BEFORE `on_progress(58)` and BEFORE mutating ANY payload file, `B2`!), then
        // replace/add owned files with single-file atomic intent-first evidence (`Finding 2`),
        // re-verifying EVERY staged file right before move AND pinning + re-verifying EVERY installed
        // file on disk immediately after move and holding those pins through commit (`#5 / H1`)!
        dir_guard.verify_unchanged(&target_dir)?;
        backup_guard.verify_unchanged(&backup_dir)?;
        evidence.phase = TxPhase::Replacing;
        if let Some((ref orig_raw, ref orig_sha, orig_size)) = initial_orig_receipt {
            write_verified_bytes_to_backup(
                orig_raw,
                &backup_dir.join(INSTALL_RECEIPT_FILENAME),
                orig_sha,
                orig_size,
            )?;
            evidence.backed_up_digests.push(BackedUpFileRecord {
                name: INSTALL_RECEIPT_FILENAME.to_string(),
                sha256: orig_sha.clone(),
                size_bytes: orig_size,
            });
            persist_tx_evidence(env, &mut evidence)?;

            // Verify live `.wisp-install.json` is STILL identical to the secured original backup
            // before touching any payload file (`B2`).
            let receipt_path = target_dir.join(INSTALL_RECEIPT_FILENAME);
            verify_existing_file_safe_to_mutate(&receipt_path)?;
            let live_pin = PinnedReadFileGuard::open_verified(&receipt_path)?;
            let (live_sha, live_size) = live_pin.sha256_and_size()?;
            drop(live_pin);
            if !constant_time_eq(live_sha.as_bytes(), orig_sha.as_bytes()) || live_size != orig_size
            {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Live installation receipt changed concurrently before payload replacement; aborting safely.",
                ));
            }
        } else {
            persist_tx_evidence(env, &mut evidence)?;
        }

        on_progress(ProgressUpdate {
            percent: 58,
            step: "Installing verified Wisp files…",
        });

        let mut ordered_records: Vec<InstalledFileRecord> = staged_records.clone();
        ordered_records.sort_by_key(|r| !r.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME));

        for (idx, staged_rec) in ordered_records.iter().enumerate() {
            dir_guard.verify_unchanged(&target_dir)?;
            stage_guard.verify_unchanged(&stage_dir)?;
            backup_guard.verify_unchanged(&backup_dir)?;

            let name = staged_rec.name.as_str();
            let staged_path = stage_dir.join(name);
            let dst_path = target_dir.join(name);
            let backup_path = backup_dir.join(name);

            // Re-pin & re-verify staged file IMMEDIATELY BEFORE replacement so any concurrent
            // tampering with `stage_dir` after Phase 3b is caught before touching `target_dir` (`#5`)!
            let staged_pin = PinnedReadFileGuard::open_verified(&staged_path)?;
            let (pre_move_sha, pre_move_size) = staged_pin.sha256_and_size()?;
            if !constant_time_eq(pre_move_sha.as_bytes(), staged_rec.sha256.as_bytes())
                || pre_move_size != staged_rec.size_bytes
            {
                return Err(InstallError::new(
                    ExitReason::PayloadIntegrity,
                    format!(
                        "Staged file '{}' was modified after staging validation; aborting installation.",
                        name
                    ),
                ));
            }
            let staged_ntfs_id = staged_pin.ntfs_id();
            drop(staged_pin);

            verify_existing_file_safe_to_mutate(&dst_path)?;

            if matches!(probe_win32_attributes(&dst_path)?, PathProbe::Present(_)) {
                let dst_pin = PinnedReadFileGuard::open_verified(&dst_path)?;
                let (orig_sha, orig_size) = dst_pin.sha256_and_size()?;
                drop(dst_pin);

                // Re-verify original `wisp.exe` digest right before replacement (`#5 / H1`).
                if name.eq_ignore_ascii_case(PRIMARY_EXE_NAME)
                    && let Some(ref want_orig_sha) = expected_orig_exe_sha256
                    && !constant_time_eq(orig_sha.as_bytes(), want_orig_sha.as_bytes())
                {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        "Target wisp.exe was modified concurrently after validation; aborting without overwriting.",
                    ));
                }

                // Round-9 Blocker #4: Universal per-file optional-file ownership protection across
                // EVERY installation classification (Native v2, Native v1, Legacy Inno, Portable,
                // Inconsistent, and explicit `--repair`)!
                // An existing optional payload file may be overwritten ONLY when:
                //  1. Its on-disk bytes ALREADY match the incoming verified payload (no user data changed), OR
                //  2. A valid schema-v2 `prev_receipt.files` entry positively proves its exact `(sha256, size_bytes)`.
                if is_optional_payload_file(name) {
                    let already_matches_incoming =
                        constant_time_eq(orig_sha.as_bytes(), staged_rec.sha256.as_bytes())
                            && orig_size == staged_rec.size_bytes;
                    let proven_unmodified_v2 = prev_receipt.as_ref().is_some_and(|prev_r| {
                        prev_r.schema_version == 2
                            && prev_r.files.iter().any(|f| {
                                f.name.eq_ignore_ascii_case(name)
                                    && constant_time_eq(orig_sha.as_bytes(), f.sha256.as_bytes())
                                    && orig_size == f.size_bytes
                            })
                    }) || quarantine_guard.as_ref().is_some_and(|qg| {
                        qg.corroborated_live_optional_digests().iter().any(|f| {
                            f.name.eq_ignore_ascii_case(name)
                                && constant_time_eq(orig_sha.as_bytes(), f.sha256.as_bytes())
                                && orig_size == f.size_bytes
                        })
                    });
                    if !already_matches_incoming && !proven_unmodified_v2 {
                        return Err(InstallError::new(
                            ExitReason::OwnershipFailed,
                            format!(
                                "Refusing to overwrite uncorroborated or locally modified optional file '{name}'."
                            ),
                        ));
                    }
                }

                let rec = BackedUpFileRecord {
                    name: name.to_string(),
                    sha256: orig_sha,
                    size_bytes: orig_size,
                };
                evidence.backed_up_digests.push(rec);
                persist_tx_evidence(env, &mut evidence)?;

                if let Err((err, backup_created)) =
                    replace_file_same_volume_with_backup(&dst_path, &staged_path, &backup_path)
                {
                    if !backup_created {
                        evidence.backed_up_digests.pop();
                        let _ = persist_tx_evidence(env, &mut evidence);
                    }
                    return Err(err);
                }
            } else {
                // Round-8 High #3: If a bound original `wisp.exe` was present at validation and
                // vanished concurrently before replacement (e.g. moved aside at 58%), REFUSE to
                // classify its replacement as a brand-new addition!
                if name.eq_ignore_ascii_case(PRIMARY_EXE_NAME) && expected_orig_exe_sha256.is_some()
                {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        "Bound original wisp.exe disappeared concurrently before replacement; aborting safely.",
                    ));
                }
                evidence.planned_add_digests.push(staged_rec.clone());
                persist_tx_evidence(env, &mut evidence)?;

                #[cfg(any(test, feature = "test-helpers"))]
                if idx == 0 && hooks.simulate_crash_after_intent_before_add {
                    simulated_crash = true;
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Simulated crash after persisting planned_adds before move.",
                    ));
                }

                move_file_with_retry(&staged_path, &dst_path, false)?;
            }

            // Immediately pin the newly installed file (`FILE_SHARE_READ` ONLY — blocking concurrent
            // writes/deletes through commit!) and verify its on-disk NTFS ID + SHA-256 against the
            // approved payload (`#5 / H1`)!
            let installed_pin = PinnedReadFileGuard::open_verified(&dst_path)?;
            let (inst_sha, inst_size) = installed_pin.sha256_and_size()?;
            if installed_pin.ntfs_id() != staged_ntfs_id
                || !constant_time_eq(inst_sha.as_bytes(), staged_rec.sha256.as_bytes())
                || inst_size != staged_rec.size_bytes
            {
                return Err(InstallError::new(
                    ExitReason::PayloadIntegrity,
                    format!(
                        "Installed file '{}' failed post-replace pinned integrity verification.",
                        name
                    ),
                ));
            }
            if release_policy.require_authenticode
                && matches!(name, PRIMARY_EXE_NAME | MAINTENANCE_EXE_NAME)
            {
                verify_authenticode_signature(&dst_path, release_policy.expected_publisher)?;
            }
            installed_pin.verify_path_unchanged(&dst_path)?;
            installed_pins.push((
                InstalledFileRecord {
                    name: name.to_string(),
                    sha256: inst_sha,
                    size_bytes: inst_size,
                },
                installed_pin,
            ));

            #[cfg(any(test, feature = "test-helpers"))]
            {
                if idx == 0 && hooks.fail_after_first_replace {
                    return Err(InstallError::new(
                        ExitReason::FilesystemFailed,
                        "Injected fault after first replaced file.",
                    ));
                }
                if idx == 0 && hooks.simulate_crash_mid_replace {
                    simulated_crash = true;
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Simulated power loss mid-replace (evidence intentionally left uncommitted).",
                    ));
                }
            }
        }

        // Move obsolete previously-owned optional files (absent in new inventory) into `backup_dir`
        // ONLY when positively proven by the prior verified `InstallReceipt.files` AND matching
        // exact on-disk `(sha256, size_bytes)` (`B2`: NEVER delete user-added or modified optional files!).
        for allowed in ALLOWED_PAYLOAD_FILES {
            if ordered_records
                .iter()
                .any(|r| r.name.eq_ignore_ascii_case(allowed))
            {
                continue;
            }
            let obsolete = target_dir.join(allowed);
            if matches!(probe_win32_attributes(&obsolete)?, PathProbe::Present(_)) {
                let Some(prior_rec) = prev_receipt.as_ref().and_then(|r| {
                    if r.schema_version != 2 {
                        return None;
                    }
                    r.files
                        .iter()
                        .find(|f| f.name.eq_ignore_ascii_case(allowed))
                }) else {
                    warnings.push(format!(
                        "Preserved user-added optional file '{allowed}' absent from prior installation receipt."
                    ));
                    continue;
                };
                verify_existing_file_safe_to_mutate(&obsolete)?;
                let obs_pin = PinnedReadFileGuard::open_verified(&obsolete)?;
                let (orig_sha, orig_size) = obs_pin.sha256_and_size()?;
                drop(obs_pin);
                if !constant_time_eq(orig_sha.as_bytes(), prior_rec.sha256.as_bytes())
                    || orig_size != prior_rec.size_bytes
                {
                    warnings.push(format!(
                        "Preserved locally modified optional file '{allowed}' whose contents differ from prior receipt."
                    ));
                    continue;
                }
                let rec = BackedUpFileRecord {
                    name: (*allowed).to_string(),
                    sha256: orig_sha,
                    size_bytes: orig_size,
                };
                evidence.backed_up_digests.push(rec);
                persist_tx_evidence(env, &mut evidence)?;
                move_file_with_retry(&obsolete, &backup_dir.join(allowed), true)?;
            }
        }

        // Re-verify every pinned installed file path is unchanged before building receipt (`#5`).
        let mut verified_installed_files = Vec::with_capacity(installed_pins.len());
        for (rec, pin) in &installed_pins {
            pin.verify_path_unchanged(&target_dir.join(&rec.name))?;
            verified_installed_files.push(rec.clone());
        }

        // Phase 5: Integrate (Receipt v2 built strictly from pinned verified installed inventory +
        // readback validation `M27` + Checked Native HKCU plan apply `H6`).
        // Shortcuts are recorded as durable post-commit obligations in `TxEvidence` and NEVER
        // created before commit so pre-commit rollbacks leave ZERO orphan links (`Finding 7`)!
        if !is_portable_update {
            on_progress(ProgressUpdate {
                percent: 78,
                step: "Registering Wisp with Windows…",
            });
            dir_guard.verify_unchanged(&target_dir)?;
            evidence.phase = TxPhase::Integrating;
            persist_tx_evidence(env, &mut evidence)?;

            #[cfg(any(test, feature = "test-helpers"))]
            if hooks.fail_during_integrate {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Injected fault during integration phase.",
                ));
            }

            let (autostart, desktop_shortcut) = match req.mode {
                TransactionMode::Setup {
                    autostart,
                    desktop_shortcut,
                    ..
                } => (autostart, desktop_shortcut),
                TransactionMode::InPlaceUpdate => {
                    (prev_prefs.autostart, prev_prefs.desktop_shortcut)
                }
            };
            let now_ts = now_utc_iso8601();
            let receipt = InstallReceipt {
                schema_version: 2,
                product_id: PRODUCT_ID.to_string(),
                install_id: prev_prefs.install_id.unwrap_or_else(generate_tx_id),
                version: version.clone(),
                install_dir: target_dir.to_string_lossy().into_owned(),
                installed_at_utc: prev_prefs
                    .installed_at_utc
                    .unwrap_or_else(|| now_ts.clone()),
                updated_at_utc: Some(now_ts),
                autostart,
                desktop_shortcut,
                files: verified_installed_files.clone(),
            };
            let receipt_bytes = serde_json::to_vec_pretty(&receipt).map_err(|e| {
                InstallError::new(
                    ExitReason::IntegrationFailed,
                    format!("Failed serializing install receipt: {e}"),
                )
            })?;
            if receipt_bytes.len() as u64 > MAX_RECEIPT_BYTES {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    format!(
                        "Serialized install receipt ({} bytes) exceeds maximum allowed limit ({MAX_RECEIPT_BYTES} bytes).",
                        receipt_bytes.len()
                    ),
                ));
            }
            let receipt_sha = sha256_hex_bytes(&receipt_bytes);
            let receipt_len = receipt_bytes.len() as u64;

            let receipt_path = target_dir.join(INSTALL_RECEIPT_FILENAME);
            if let Some((_, ref want_orig_sha, want_orig_size)) = initial_orig_receipt {
                // Original valid receipt was ALREADY backed up & recorded in `evidence.backed_up_digests`
                // BEFORE any payload file was replaced (`B2`). Verify the live receipt on disk was
                // NOT mutated concurrently (e.g. swapped to a different install_id or >128 KiB file);
                // any mismatch aborts and rolls back cleanly using the already-secured backup!
                if !matches!(
                    probe_win32_attributes(&receipt_path)?,
                    PathProbe::Present(_)
                ) {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        "Live installation receipt disappeared concurrently before integration; aborting and rolling back.",
                    ));
                }
                verify_existing_file_safe_to_mutate(&receipt_path)?;
                let live_pin = PinnedReadFileGuard::open_verified(&receipt_path)?;
                let (live_sha, live_size) = live_pin.sha256_and_size()?;
                drop(live_pin);
                if !constant_time_eq(live_sha.as_bytes(), want_orig_sha.as_bytes())
                    || live_size != want_orig_size
                {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        "Live installation receipt was modified concurrently before integration; aborting and rolling back.",
                    ));
                }
            } else if matches!(
                probe_win32_attributes(&receipt_path)?,
                PathProbe::Present(_)
            ) {
                // Any receipt present at entry (valid OR small corrupt under `--repair`) was
                // ALREADY captured and backed up at Phase 4 start (`Round-8 High #2`). A receipt
                // appearing here unexpectedly is ALWAYS a concurrent mutation -> abort & roll back!
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Unexpected installation receipt appeared concurrently during setup; aborting safely.",
                ));
            } else {
                evidence.planned_add_digests.push(InstalledFileRecord {
                    name: INSTALL_RECEIPT_FILENAME.to_string(),
                    sha256: receipt_sha.clone(),
                    size_bytes: receipt_len,
                });
                persist_tx_evidence(env, &mut evidence)?;
            }

            write_tracked_target_dir_file_atomic(
                env,
                &target_dir,
                dir_guard.ntfs_id(),
                INSTALL_RECEIPT_FILENAME,
                None,
                &receipt_bytes,
            )?;

            // Round-8 High #1: Immediately pin the freshly written `.wisp-install.json` with
            // `FILE_SHARE_READ`-only access, verify exact byte readback + parsed schema from the
            // pinned handle, and keep `receipt_pin` held through durable commit persistence!
            let r_pin = PinnedReadFileGuard::open_verified(&receipt_path)?;
            let raw_readback = r_pin.read_all_capped(MAX_RECEIPT_BYTES)?;
            if raw_readback != receipt_bytes {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Written schema-v2 install receipt bytes changed concurrently before commit.",
                ));
            }
            let parsed_written =
                parse_and_validate_receipt_bytes(&raw_readback, &target_dir, &receipt_path)?;
            if parsed_written.version != version || parsed_written.install_id != receipt.install_id
            {
                return Err(InstallError::new(
                    ExitReason::IntegrationFailed,
                    "Written schema-v2 install receipt failed pre-commit validation.",
                ));
            }
            r_pin.verify_path_unchanged(&receipt_path)?;
            receipt_pin = Some((
                InstalledFileRecord {
                    name: INSTALL_RECEIPT_FILENAME.to_string(),
                    sha256: receipt_sha.clone(),
                    size_bytes: receipt_len,
                },
                r_pin,
            ));

            // Plan exact per-value HKCU mutations, persist them + committed receipt identity +
            // post-commit shortcut obligation + `hkcu_mutated = true` BEFORE touching HKCU
            // (verifying evidence fits `MAX_EVIDENCE_BYTES` BEFORE mutating HKCU!), then apply
            // strictly THAT recorded plan (`B1`, `B3`, `H6`, `Round-8 Medium #1`, Finding 7)!
            let hkcu_plan = env.plan_native_hkcu_registration(
                &target_dir,
                &version,
                total_payload_bytes,
                autostart,
            )?;
            evidence.committed_install_id = Some(receipt.install_id.clone());
            evidence.committed_receipt_sha256 = Some(receipt_sha);
            evidence.hkcu_mutations = hkcu_plan.clone();
            evidence.post_commit_shortcuts = PostCommitShortcuts::SyncInstall {
                committed_files: verified_installed_files.clone(),
                desktop_shortcut,
            };
            evidence.hkcu_mutated = true;
            persist_tx_evidence(env, &mut evidence)?;
            env.apply_hkcu_registration_plan(
                &target_dir,
                &version,
                total_payload_bytes,
                autostart,
                &hkcu_plan,
            )?;

            #[cfg(any(test, feature = "test-helpers"))]
            if hooks.simulate_crash_after_hkcu_before_commit {
                simulated_crash = true;
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Simulated crash after HKCU registration before commit.",
                ));
            }
        }

        // Final directory, installed-file & newly-written-receipt pin checks INSIDE the
        // rollback-protected phase (`#5`, `Round-8 High #1`, Finding 8)!
        for (rec, pin) in &installed_pins {
            pin.verify_path_unchanged(&target_dir.join(&rec.name))?;
        }
        if let Some((ref r_rec, ref r_pin)) = receipt_pin {
            r_pin.verify_path_unchanged(&target_dir.join(&r_rec.name))?;
        }
        dir_guard.verify_unchanged(&target_dir)?;
        Ok(())
    })();

    // Drop staging/backup directory pins BEFORE rollback or cleanup deletes those folders!
    drop(stage_guard);
    drop(backup_guard);

    if let Err(err) = precommit_res {
        // Release installed-file and receipt read pins so rollback can restore original files cleanly (`#5`)!
        drop(receipt_pin);
        drop(installed_pins);
        if simulated_crash {
            if let Some(ref mut qg) = quarantine_guard {
                qg.preserve_active_transaction();
            }
            return Err(err);
        }
        let rb_err =
            execute_coordinated_rollback(&target_dir, locator, evidence, env, log_kind, err);
        drop(dir_guard);
        if created_install_dir
            && fs::read_dir(&target_dir)
                .ok()
                .is_some_and(|mut it| it.next().is_none())
        {
            let _ = fs::remove_dir(&target_dir);
        }
        return Err(restore_quarantine_on_err(&mut quarantine_guard, rb_err));
    }

    // ── Phase 6: Single-File Atomic Durable Commit (`B1`, `B3`, `M14`, `High #1`, Findings 2 & 8) ──
    // Keep EVERY installed-file AND freshly-written-receipt `FILE_SHARE_READ`-only handle pinned
    // THROUGH durable commit persistence AND post-commit finalization (released strictly before
    // rollback on error)!
    #[cfg(any(test, feature = "test-helpers"))]
    let inject_commit_fail = hooks.fail_during_commit;
    #[cfg(not(any(test, feature = "test-helpers")))]
    let inject_commit_fail = false;

    let committed_files_out: Vec<InstalledFileRecord> =
        installed_pins.iter().map(|(rec, _)| rec.clone()).collect();
    if let Some(rp) = receipt_pin.take() {
        installed_pins.push(rp);
    }
    let mut installed_pins = Some(installed_pins);

    let vt_committed = match commit_or_rollback_transaction(
        &target_dir,
        &locator,
        &mut evidence,
        env,
        log_kind,
        inject_commit_fail,
        &mut installed_pins,
    ) {
        Ok(vt) => vt,
        Err(err) => {
            drop(dir_guard);
            if created_install_dir
                && fs::read_dir(&target_dir)
                    .ok()
                    .is_some_and(|mut it| it.next().is_none())
            {
                let _ = fs::remove_dir(&target_dir);
            }
            return Err(restore_quarantine_on_err(&mut quarantine_guard, err));
        }
    };

    #[cfg(any(test, feature = "test-helpers"))]
    if hooks.simulate_crash_post_commit {
        if let Some(ref mut qg) = quarantine_guard {
            qg.preserve_active_transaction();
        }
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            "Simulated crash right after commit (shortcuts, backups, and legacy cleanup left for post-commit recovery).",
        )
        .with_rollback(RollbackDisposition::Committed));
    }

    // ── Phase 7: Post-Commit Shortcuts, Legacy Inno Retirement, Predecessor Cleanup & Marker Retirement ──
    on_progress(ProgressUpdate {
        percent: 92,
        step: "Updating Start Menu shortcuts and finalizing…",
    });
    let legacy_inno_migrated = match finalize_committed_transaction(&vt_committed, env) {
        Ok(fin) => {
            warnings.extend(fin.warnings);
            // Both `predecessor_cleanup_dirs` AND `active-<dir_key>.json` were already finalized
            // inside `finalize_committed_transaction` (`Round-9 Medium #1`); disarm guard cleanly!
            if let Some(ref mut qg) = quarantine_guard {
                qg.preserve_active_transaction();
            }
            fin.legacy_inno_cleaned
        }
        Err(cleanup_err) => {
            // Round-8 B1: If `active-<dir_key>.json` could NOT be retired (e.g. file lock), DO NOT
            // report silent success while a blocking marker remains! Retain committed locator +
            // evidence on disk (already preserved by `finalize_committed_transaction`) and return
            // `Err(...).with_rollback(RollbackDisposition::Committed)` so callers know finalization
            // failed while next startup automatically retires the marker once unlocked!
            let active_marker_still_blocking = quarantine_guard.as_ref().is_some_and(|qg| {
                matches!(
                    probe_win32_attributes(qg.active_marker_path()),
                    Ok(PathProbe::Present(_))
                ) || matches!(
                    probe_win32_attributes(qg.dir_sentinel_path()),
                    Ok(PathProbe::Present(_))
                )
            });
            if active_marker_still_blocking {
                if let Some(ref mut qg) = quarantine_guard {
                    qg.preserve_active_transaction();
                }
                append_maintenance_log_in_dir(
                    &env.logs_root(),
                    log_kind,
                    &req.tx_id,
                    "post_commit_quarantine_marker_retire_failed",
                    &cleanup_err.message,
                    Some(cleanup_err.reason),
                    cleanup_err.win32_code,
                );
                drop(installed_pins);
                drop(dir_guard);
                return Err(cleanup_err.with_rollback(RollbackDisposition::Committed));
            }
            if let Some(ref mut qg) = quarantine_guard {
                qg.preserve_active_transaction();
            }
            let msg = format!(
                "Installation committed, but post-commit finalization will retry on next startup: {cleanup_err}"
            );
            append_maintenance_log_in_dir(
                &env.logs_root(),
                log_kind,
                &req.tx_id,
                "post_commit_cleanup_deferred",
                &msg,
                Some(cleanup_err.reason),
                cleanup_err.win32_code,
            );
            warnings.push(msg);
            false
        }
    };
    drop(installed_pins);
    drop(dir_guard);

    append_maintenance_log_in_dir(
        &env.logs_root(),
        log_kind,
        &req.tx_id,
        "tx_committed",
        &format!(
            "Committed v{version} into '{}' (portable={is_portable_update}, legacy_migrated={legacy_inno_migrated}, repaired={repaired_files}, files={})",
            target_dir.display(),
            committed_files_out.len()
        ),
        Some(ExitReason::Ok),
        None,
    );

    // Release `MaintenanceLock` strictly AFTER commit cleanup and BEFORE launching `wisp.exe` (`H10`).
    drop(maint_lock);

    // ── Phase 8: Post-Commit Verified Launch (NEVER rolls back a committed install!) ────────
    let mut launched = false;
    let mut launch_error = None;
    if req.launch_after {
        on_progress(ProgressUpdate {
            percent: 98,
            step: "Launching Wisp…",
        });
        let expected_exe_sha = committed_files_out
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME))
            .map(|f| f.sha256.as_str())
            .unwrap_or("");
        match verify_and_launch_installed_wisp(&target_dir, expected_exe_sha, true) {
            Ok(()) => {
                launched = true;
            }
            Err(err) => {
                append_maintenance_log_in_dir(
                    &env.logs_root(),
                    log_kind,
                    &req.tx_id,
                    "post_commit_launch_failed",
                    &err.message,
                    Some(ExitReason::CommittedLaunchFailed),
                    err.win32_code,
                );
                launch_error = Some(err.to_string());
            }
        }
    }

    on_progress(ProgressUpdate {
        percent: 100,
        step: "Done",
    });

    Ok(TransactionCommitReport {
        tx_id: req.tx_id.clone(),
        target_dir,
        version,
        classification,
        committed_files: committed_files_out,
        repaired_files,
        legacy_inno_migrated,
        launched,
        launch_error,
        warnings,
    })
}

/// Strictly verify `install_dir\wisp.exe` against a REQUIRED `expected_exe_sha256` (plus compile-time
/// Authenticode policy when enabled) while holding `PinnedReadFileGuard` across verification and
/// `Command::spawn()`, then enforce authenticated daemon readiness when requested (`B5`, `B6`, `M26`, Finding 13).
///
/// When `require_daemon_readiness == true`:
/// - Requires a real authenticated `Pong` from `child_pid` OR an independently verified already-
///   running matching instance in `install_dir` within one monotonic 6-second deadline.
/// - NEVER returns `Ok(())` on early exit without an authenticated matching daemon OR on timeout!
pub fn verify_and_launch_installed_wisp(
    install_dir: &Path,
    expected_exe_sha256: &str,
    require_daemon_readiness: bool,
) -> Result<(), InstallError> {
    if !is_lower_sha256_hex(expected_exe_sha256) {
        return Err(InstallError::new(
            ExitReason::CommittedLaunchFailed,
            "Refusing to launch wisp.exe without positive expected SHA-256 verification evidence.",
        ));
    }
    let exe_path = install_dir.join(PRIMARY_EXE_NAME);
    let pin = PinnedReadFileGuard::open_verified(&exe_path).map_err(|e| {
        InstallError::new(
            ExitReason::CommittedLaunchFailed,
            format!("Unable to pin wisp.exe for launch verification: {e}"),
        )
    })?;
    let (actual_sha, _) = sha256_hex_file(&exe_path)?;
    if !constant_time_eq(actual_sha.as_bytes(), expected_exe_sha256.as_bytes()) {
        return Err(InstallError::new(
            ExitReason::CommittedLaunchFailed,
            "Installed wisp.exe failed pre-launch SHA-256 verification.",
        ));
    }
    let policy = trusted_release_policy();
    if policy.require_authenticode {
        verify_authenticode_signature(&exe_path, policy.expected_publisher).map_err(|e| {
            InstallError::new(
                ExitReason::CommittedLaunchFailed,
                format!("Installed wisp.exe failed Authenticode verification before launch: {e}"),
            )
        })?;
    }
    pin.verify_path_unchanged(&exe_path)?;
    let verified_exe_ntfs_id = pin.ntfs_id();

    let mut child = Command::new(&exe_path)
        .current_dir(install_dir)
        .spawn()
        .map_err(|e| {
            InstallError::new(
                ExitReason::CommittedLaunchFailed,
                format!("Wisp installed cleanly, but failed to launch: {e}"),
            )
        })?;
    drop(pin);

    let child_pid = child.id();
    let deadline = Instant::now()
        + if require_daemon_readiness {
            Duration::from_secs(6)
        } else {
            Duration::from_millis(250)
        };
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            if !status.success() {
                return Err(InstallError::new(
                    ExitReason::CommittedLaunchFailed,
                    format!(
                        "Wisp launched after install/update but exited immediately ({status})."
                    ),
                ));
            }
            if !require_daemon_readiness {
                return Ok(());
            }
            // Child exited 0 (e.g. single-instance handoff): accept ONLY if an independently
            // verified live daemon instance in `install_dir` answers an authenticated Ping within
            // the remaining monotonic deadline (`Finding 13`, `M4`)!
            if probe_daemon_ipc_ready_bounded(
                None,
                install_dir,
                Some(verified_exe_ntfs_id),
                Some(expected_exe_sha256),
                deadline,
            ) {
                return Ok(());
            }
            return Err(InstallError::new(
                ExitReason::CommittedLaunchFailed,
                "Wisp process exited without establishing an authenticated running daemon instance.",
            ));
        }
        if require_daemon_readiness
            && probe_daemon_ipc_ready_bounded(
                Some(child_pid),
                install_dir,
                Some(verified_exe_ntfs_id),
                Some(expected_exe_sha256),
                deadline,
            )
        {
            return Ok(());
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            if require_daemon_readiness {
                return Err(InstallError::new(
                    ExitReason::CommittedLaunchFailed,
                    "Wisp launched after install/update, but did not confirm authenticated daemon readiness before the deadline.",
                ));
            }
            return Ok(());
        }
        thread::sleep(Duration::from_millis(50).min(rem));
    }
}

// ── Recoverable Transactional Uninstall (`B1`, `B2`, `B4`, `H1`, `H6`, `H25`, `H28`, `H29`, Findings 1, 5, 7, 8) ──

#[derive(Clone, Debug)]
pub struct UninstallRequest {
    pub tx_id: String,
    pub target_dir: PathBuf,
    pub expected_install_id: Option<String>,
    pub expected_target_binding: Option<ExpectedTargetBinding>,
    pub silent: bool,
    pub exempt_parent: Option<ProcessIdentity>,
    pub remove_updates_cache: bool,
}

#[derive(Clone, Debug)]
pub struct UninstallReport {
    pub tx_id: String,
    pub target_dir: PathBuf,
    pub removed_files: usize,
    pub pending_reap_record: Option<PathBuf>,
    pub warnings: Vec<String>,
}

pub fn execute_uninstall_transaction(
    req: &UninstallRequest,
) -> Result<UninstallReport, InstallError> {
    execute_uninstall_transaction_in_env(req, &RealWindowsEnv)
}

#[allow(clippy::default_constructed_unit_structs)]
pub fn execute_uninstall_transaction_in_env(
    req: &UninstallRequest,
    env: &dyn OsIntegrationEnv,
) -> Result<UninstallReport, InstallError> {
    execute_uninstall_transaction_core(req, env, TransactionFaultHooks::default())
}

#[cfg(any(test, feature = "test-helpers"))]
pub fn execute_uninstall_transaction_in_env_with_hooks(
    req: &UninstallRequest,
    env: &dyn OsIntegrationEnv,
    hooks: TransactionFaultHooks,
) -> Result<UninstallReport, InstallError> {
    execute_uninstall_transaction_core(req, env, hooks)
}

#[allow(clippy::too_many_lines)]
fn execute_uninstall_transaction_core(
    req: &UninstallRequest,
    env: &dyn OsIntegrationEnv,
    #[allow(unused_variables)] hooks: TransactionFaultHooks,
) -> Result<UninstallReport, InstallError> {
    validate_tx_id(&req.tx_id)?;
    let _ = enforce_per_user_elevation_policy_in_env(false, env)?;

    let _maint_lock =
        MaintenanceLock::try_acquire_in_dir(&env.maintenance_root(), &req.tx_id, "uninstall")?;

    let validated_target = validate_install_dir_path(&req.target_dir)?;
    if let Some(ref binding) = req.expected_target_binding
        && query_ntfs_object_id(&validated_target) != Some(binding.target_dir_ntfs_id)
    {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Target installation directory NTFS identity changed before uninstall began.",
        ));
    }
    let _ = recover_interrupted_transaction_in_env(&validated_target, env)?;
    let _ = reconcile_tracked_atomic_write_leftovers_in_env(env, &validated_target)?;

    let (target_dir, classification) = verify_uninstall_ownership_in_env(&validated_target, env)?;
    if let Some(ref want_id) = req.expected_install_id
        && !want_id.is_empty()
    {
        match &classification {
            InstallClassification::NativeInstalled(r) if r.install_id == *want_id => {}
            _ => {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Required native installation identity is missing or changed before uninstall began.",
                ));
            }
        }
    }
    if let Some(ref binding) = req.expected_target_binding {
        if !binding
            .expected_kind
            .matches_classification(&classification)
        {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Target installation classification changed before uninstall began.",
            ));
        }
        if let Some(ref want_exe_sha) = binding.expected_exe_sha256 {
            let exe_matches = sha256_hex_file(&target_dir.join(PRIMARY_EXE_NAME))
                .ok()
                .is_some_and(|(sha, _)| constant_time_eq(sha.as_bytes(), want_exe_sha.as_bytes()));
            if !exe_matches {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Target wisp.exe digest changed before uninstall began.",
                ));
            }
        }
    }
    let verified_install_id = match &classification {
        InstallClassification::NativeInstalled(r) => Some(r.install_id.clone()),
        _ => req.expected_install_id.clone(),
    };

    let is_legacy_inno = matches!(classification, InstallClassification::LegacyInno { .. });

    append_maintenance_log_in_dir(
        &env.logs_root(),
        MaintenanceLogKind::Uninstall,
        &req.tx_id,
        "uninstall_begin",
        &format!(
            "target='{}' silent={} classification={:?}",
            target_dir.display(),
            req.silent,
            classification
        ),
        None,
        None,
    );

    // 1. Quiesce running Wisp processes in `target_dir` BEFORE capturing HKCU state (`R1`, `H6`).
    quiesce_running_wisp_in_dir(
        &target_dir,
        "uninstall",
        Duration::from_secs(12),
        if req.silent { req.exempt_parent } else { None },
        is_legacy_inno,
    )?;

    // Capture fallible HKCU snapshot STRICTLY AFTER quiescence (`H6`).
    let hkcu_snapshot: HkcuSnapshot = env.capture_hkcu_snapshot()?;

    // 2. Build owned removal inventory STRICTLY from validated installation ownership (`R5`).
    let mut owned_names: Vec<String> = match &classification {
        InstallClassification::NativeInstalled(r) => {
            let mut list: Vec<String> = if r.schema_version == 2 && !r.files.is_empty() {
                r.files.iter().map(|f| f.name.clone()).collect()
            } else {
                ALLOWED_PAYLOAD_FILES
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect()
            };
            list.push(INSTALL_RECEIPT_FILENAME.to_string());
            list
        }
        InstallClassification::LegacyInno { .. } => {
            let mut list: Vec<String> = ALLOWED_PAYLOAD_FILES
                .iter()
                .map(|s| (*s).to_string())
                .collect();
            list.push("unins000.exe".to_string());
            list.push("unins000.dat".to_string());
            list
        }
        _ => {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Unexpected installation classification during uninstall.",
            ));
        }
    };
    owned_names.sort_by_key(|n| {
        if n.eq_ignore_ascii_case(MAINTENANCE_EXE_NAME) {
            2u8
        } else if n.eq_ignore_ascii_case(PRIMARY_EXE_NAME) {
            1u8
        } else {
            0u8
        }
    });

    // 3. Guarded preparation (`Finding 8`), post-quiescence identity revalidation (`#5 / H1`),
    //    private temp-dir ownership record (`B2`), single-evidence gen-1 + immutable locator (`Finding 2`).
    struct PreparedUninstallState {
        dir_guard: DirectoryHandleGuard,
        backup_guard: DirectoryHandleGuard,
        backup_dir: PathBuf,
        locator: TxLocator,
        evidence: TxEvidence,
        expected_orig_exe_sha256: Option<String>,
        initial_orig_receipt: Option<(Vec<u8>, String, u64)>,
        expected_uninstall_files: Vec<BackedUpFileRecord>,
        uninstall_warnings: Vec<String>,
    }

    let mut prep_guard = PreparationGuard::default();
    let init_res = (|| -> Result<PreparedUninstallState, InstallError> {
        let dir_guard = DirectoryHandleGuard::open_verified(&target_dir)?;
        if let Some(ref binding) = req.expected_target_binding
            && dir_guard.ntfs_id() != binding.target_dir_ntfs_id
        {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Target installation directory NTFS identity changed while pinning uninstall handle.",
            ));
        }

        // Revalidate uninstall ownership, install ID, classification, and original `wisp.exe`
        // bytes AFTER quiescence and AFTER pinning `dir_guard` (`#5 / H1`).
        let (_, recheck_class) = verify_uninstall_ownership_in_env(&target_dir, env)?;
        if let Some(ref want_id) = verified_install_id
            && !want_id.is_empty()
        {
            match &recheck_class {
                InstallClassification::NativeInstalled(r) if r.install_id == *want_id => {}
                _ => {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        "Required native installation identity changed after quiescence; refusing uninstall.",
                    ));
                }
            }
        }
        if let Some(ref binding) = req.expected_target_binding
            && !binding.expected_kind.matches_classification(&recheck_class)
        {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Target installation classification changed after quiescence; refusing uninstall.",
            ));
        }
        let orig_exe_path = target_dir.join(PRIMARY_EXE_NAME);
        let pinned_orig_exe_sha = if matches!(
            probe_win32_attributes(&orig_exe_path)?,
            PathProbe::Present(_)
        ) {
            let exe_pin = PinnedReadFileGuard::open_verified(&orig_exe_path)?;
            let (sha, _) = exe_pin.sha256_and_size()?;
            Some(sha)
        } else {
            None
        };
        if let Some(ref binding) = req.expected_target_binding
            && let Some(ref want_exe_sha) = binding.expected_exe_sha256
        {
            let matches_now = pinned_orig_exe_sha
                .as_deref()
                .is_some_and(|s| constant_time_eq(s.as_bytes(), want_exe_sha.as_bytes()));
            if !matches_now {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Target wisp.exe changed after quiescence; refusing uninstall.",
                ));
            }
        }
        let expected_orig_exe_sha256 = req
            .expected_target_binding
            .as_ref()
            .and_then(|b| b.expected_exe_sha256.clone())
            .or(pinned_orig_exe_sha);

        // Capture & validate original `.wisp-install.json` BEFORE `persist_locator` so uninstall
        // secures an authentic bounded receipt backup BEFORE retiring or moving any other file (`B2`)!
        let initial_orig_receipt = if matches!(
            recheck_class,
            InstallClassification::NativeInstalled(_)
        ) {
            let receipt_path = target_dir.join(INSTALL_RECEIPT_FILENAME);
            verify_existing_file_safe_to_mutate(&receipt_path)?;
            let r_pin = PinnedReadFileGuard::open_verified(&receipt_path)?;
            let raw = r_pin.read_all_capped(MAX_RECEIPT_BYTES).map_err(|e| {
                let reason = if e.reason == ExitReason::PayloadIntegrity {
                    ExitReason::OwnershipFailed
                } else {
                    e.reason
                };
                InstallError::new(
                    reason,
                    format!(
                        "Live install receipt failed bounded read before uninstall: {}",
                        e.message
                    ),
                )
            })?;
            let parsed = parse_and_validate_receipt_bytes(&raw, &target_dir, &receipt_path)?;
            if let Some(ref want_id) = verified_install_id
                && !want_id.is_empty()
                && parsed.install_id != *want_id
            {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Live installation receipt install_id changed concurrently before uninstall.",
                ));
            }
            let orig_sha = sha256_hex_bytes(&raw);
            let orig_size = raw.len() as u64;
            Some((raw, orig_sha, orig_size))
        } else {
            None
        };

        // Build complete verified removal inventory (`Round-9 Blocker #3`) AND enforce universal
        // optional-file ownership preservation across ALL classifications (`Round-9 Blocker #4`)!
        let mut expected_uninstall_files: Vec<BackedUpFileRecord> = Vec::new();
        let mut init_uninstall_warnings: Vec<String> = Vec::new();
        if let Some((_, ref r_sha, r_sz)) = initial_orig_receipt {
            expected_uninstall_files.push(BackedUpFileRecord {
                name: INSTALL_RECEIPT_FILENAME.to_string(),
                sha256: r_sha.clone(),
                size_bytes: r_sz,
            });
        }
        for name in &owned_names {
            if initial_orig_receipt.is_some() && name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME)
            {
                continue;
            }
            let path = target_dir.join(name);
            if matches!(probe_win32_attributes(&path)?, PathProbe::Missing) {
                if name.eq_ignore_ascii_case(PRIMARY_EXE_NAME) && expected_orig_exe_sha256.is_some()
                {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        "Bound original wisp.exe disappeared concurrently before uninstall; aborting safely.",
                    ));
                }
                continue;
            }
            verify_existing_file_safe_to_mutate(&path)?;
            let f_pin = PinnedReadFileGuard::open_verified(&path)?;
            let (orig_sha, orig_size) = f_pin.sha256_and_size()?;
            drop(f_pin);

            if name.eq_ignore_ascii_case(PRIMARY_EXE_NAME)
                && let Some(ref want_orig) = expected_orig_exe_sha256
                && !constant_time_eq(orig_sha.as_bytes(), want_orig.as_bytes())
            {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Target wisp.exe changed concurrently before uninstall; aborting safely.",
                ));
            }

            // Round-9 Blocker #4: Only delete optional payload files when a valid schema-v2
            // receipt positively proves exact `(sha256, size_bytes)`! Preserve optional files
            // untouched across Legacy Inno, Schema-v1, and locally modified v2 installs!
            if is_optional_payload_file(name) {
                let verified_unmodified_v2 = match &recheck_class {
                    InstallClassification::NativeInstalled(r)
                        if r.schema_version == 2 && !r.files.is_empty() =>
                    {
                        r.files
                            .iter()
                            .find(|f| f.name.eq_ignore_ascii_case(name))
                            .is_some_and(|prior_rec| {
                                constant_time_eq(orig_sha.as_bytes(), prior_rec.sha256.as_bytes())
                                    && orig_size == prior_rec.size_bytes
                            })
                    }
                    _ => false,
                };
                if !verified_unmodified_v2 {
                    init_uninstall_warnings.push(format!(
                        "Preserved optional file '{name}' during uninstall (locally modified or uncorroborated without schema-v2 receipt digest)."
                    ));
                    continue;
                }
            }
            expected_uninstall_files.push(BackedUpFileRecord {
                name: name.clone(),
                sha256: orig_sha,
                size_bytes: orig_size,
            });
        }

        let prep_path =
            record_prep_intent(env, &req.tx_id, &target_dir, dir_guard.ntfs_id(), false)?;
        prep_guard.created_prep_intent = Some(prep_path);

        let backup_name = format!(".wisp-bak-{}", req.tx_id);
        let backup_dir = target_dir.join(&backup_name);
        create_private_dir(&backup_dir, true)?;
        prep_guard.created_backup_dir = Some(backup_dir.clone());
        let backup_guard = DirectoryHandleGuard::open_verified(&backup_dir)?;
        let bak_own_rec = record_owned_temp_dir(
            env,
            &req.tx_id,
            &target_dir,
            dir_guard.ntfs_id(),
            &backup_name,
            backup_guard.ntfs_id(),
        )?;
        prep_guard.created_owned_temp_records.push(bak_own_rec);

        let started_at_utc = now_utc_iso8601();
        let locator = TxLocator {
            schema_version: 3,
            tx_id: req.tx_id.clone(),
            operation: TxOperation::Uninstall,
            target_dir: target_dir.to_string_lossy().into_owned(),
            target_dir_ntfs_id: dir_guard.ntfs_id(),
            expected_install_id: verified_install_id.clone(),
            started_at_utc: started_at_utc.clone(),
        };
        let mut evidence = TxEvidence {
            schema_version: 4,
            generation: 0,
            tx_id: req.tx_id.clone(),
            operation: TxOperation::Uninstall,
            phase: TxPhase::Preparing,
            target_dir: locator.target_dir.clone(),
            target_dir_ntfs_id: dir_guard.ntfs_id(),
            target_version: None,
            previous_version: match &classification {
                InstallClassification::NativeInstalled(r) => Some(r.version.clone()),
                _ => None,
            },
            expected_install_id: verified_install_id,
            created_install_dir: false,
            is_legacy_inno_migration: is_legacy_inno,
            // Defer legacy Inno HKCU deletion strictly POST-COMMIT (`Finding 7`)!
            pending_legacy_inno_cleanup: is_legacy_inno,
            expected_legacy_inno_files: Vec::new(),
            post_commit_shortcuts: PostCommitShortcuts::None,
            hkcu_snapshot,
            hkcu_mutations: HkcuMutationPlan::default(),
            hkcu_mutated: false,
            planned_add_digests: Vec::new(),
            staged_digests: Vec::new(),
            backed_up_digests: Vec::new(),
            expected_uninstall_digests: expected_uninstall_files.clone(),
            retired_exe: None,
            supersedes_quarantine_id: None,
            predecessor_cleanup_dirs: Vec::new(),
            predecessor_cleanup_digests: Vec::new(),
            committed_install_id: None,
            committed_receipt_sha256: None,
            rollback_completed: false,
            committed: false,
            started_at_utc,
        };
        // Pre-mutation evidence self-validation & reader-cap check (`B3`, `M1`).
        let mut prospective_init = evidence.clone();
        prospective_init.generation = 1;
        let _ = check_evidence_within_cap(&prospective_init)?;
        let prospective_ev_path = tx_evidence_path_in_env(env, &locator.tx_id)?;
        let _ = ValidatedTransaction::validate_corroborated(
            target_dir.clone(),
            dir_guard.ntfs_id(),
            locator.clone(),
            prospective_init,
            prospective_ev_path,
            env,
        )?;
        let ev_path = persist_tx_evidence(env, &mut evidence)?;
        prep_guard.created_evidence_path = Some(ev_path);
        persist_locator_tracked(
            env,
            &target_dir,
            dir_guard.ntfs_id(),
            &locator,
            Some((env, dir_guard.ntfs_id(), false)),
            None,
        )?;
        clear_prep_intent(env, &target_dir);
        prep_guard.disarm();
        Ok(PreparedUninstallState {
            dir_guard,
            backup_guard,
            backup_dir,
            locator,
            evidence,
            expected_orig_exe_sha256,
            initial_orig_receipt,
            expected_uninstall_files,
            uninstall_warnings: init_uninstall_warnings,
        })
    })();

    let PreparedUninstallState {
        dir_guard,
        backup_guard,
        backup_dir,
        locator,
        mut evidence,
        expected_orig_exe_sha256,
        initial_orig_receipt,
        expected_uninstall_files,
        uninstall_warnings,
    } = match init_res {
        Ok(st) => st,
        Err(err) => {
            prep_guard.cleanup_uninitialized();
            return Err(err);
        }
    };

    let mut removed_files = 0usize;
    #[allow(unused_mut)]
    let mut simulated_crash = false;

    let uninstall_res: Result<(), InstallError> = (|| {
        evidence.phase = TxPhase::Replacing;
        // Secure the pre-validated original `.wisp-install.json` backup FIRST before retiring or
        // moving any other file (`B2`).
        if let Some((ref orig_raw, ref orig_sha, orig_size)) = initial_orig_receipt {
            write_verified_bytes_to_backup(
                orig_raw,
                &backup_dir.join(INSTALL_RECEIPT_FILENAME),
                orig_sha,
                orig_size,
            )?;
            evidence.backed_up_digests.push(BackedUpFileRecord {
                name: INSTALL_RECEIPT_FILENAME.to_string(),
                sha256: orig_sha.clone(),
                size_bytes: orig_size,
            });
            persist_tx_evidence(env, &mut evidence)?;

            let receipt_path = target_dir.join(INSTALL_RECEIPT_FILENAME);
            verify_existing_file_safe_to_mutate(&receipt_path)?;
            let live_pin = PinnedReadFileGuard::open_verified(&receipt_path)?;
            let (live_sha, live_size) = live_pin.sha256_and_size()?;
            drop(live_pin);
            if !constant_time_eq(live_sha.as_bytes(), orig_sha.as_bytes()) || live_size != orig_size
            {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Live installation receipt changed concurrently during uninstall; aborting safely.",
                ));
            }
            remove_file_if_exists_with_retry(&receipt_path)?;
            removed_files += 1;
        } else {
            persist_tx_evidence(env, &mut evidence)?;
        }

        for exp_file in &expected_uninstall_files {
            let name = &exp_file.name;
            if initial_orig_receipt.is_some() && name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME)
            {
                continue;
            }
            dir_guard.verify_unchanged(&target_dir)?;
            backup_guard.verify_unchanged(&backup_dir)?;
            let path = target_dir.join(name);
            #[cfg(any(test, feature = "test-helpers"))]
            if let Some(target_del) = hooks.delete_file_before_replace_in_uninstall
                && name.eq_ignore_ascii_case(target_del)
            {
                let _ = fs::remove_file(&path);
            }
            if matches!(probe_win32_attributes(&path)?, PathProbe::Missing) {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Expected uninstall target '{name}' disappeared concurrently during uninstall; aborting safely."
                    ),
                ));
            }
            verify_existing_file_safe_to_mutate(&path)?;
            let f_pin = PinnedReadFileGuard::open_verified(&path)?;
            let (orig_sha, orig_size) = f_pin.sha256_and_size()?;
            drop(f_pin);

            if !constant_time_eq(orig_sha.as_bytes(), exp_file.sha256.as_bytes())
                || orig_size != exp_file.size_bytes
            {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    format!(
                        "Uninstall target '{name}' was modified concurrently during uninstall; aborting safely."
                    ),
                ));
            }
            if name.eq_ignore_ascii_case(PRIMARY_EXE_NAME)
                && let Some(ref want_orig) = expected_orig_exe_sha256
                && !constant_time_eq(orig_sha.as_bytes(), want_orig.as_bytes())
            {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Target wisp.exe was modified concurrently during uninstall; aborting safely.",
                ));
            }

            // Unified durable non-prunable same-volume retirement protocol for silent `wisp.exe`
            // (`B2`, `H28`, Findings 1 & 5):
            // - Strictly derives non-prunable retirement location (`<maintenance_root>\retired`
            //   or same-volume parent on second volume).
            // - Atomically persists retirement intent in `TxEvidence` BEFORE move.
            // - Captures & persists required NTFS file ID right after move (fails & rolls back if unreadable!).
            if req.silent && name.eq_ignore_ascii_case(PRIMARY_EXE_NAME) {
                let (retired_path, in_private_retired_dir) =
                    derive_retired_exe_path(env, &target_dir, &req.tx_id)?;
                if in_private_retired_dir && let Some(ret_dir) = retired_path.parent() {
                    create_private_dir(ret_dir, false)?;
                }
                let ret_rec = RetiredExeRecord {
                    name: name.clone(),
                    retired_path: retired_path.clone(),
                    sha256: orig_sha,
                    size_bytes: orig_size,
                    ntfs_id: None,
                    parent_identity: req.exempt_parent,
                };
                evidence.retired_exe = Some(ret_rec);
                persist_tx_evidence(env, &mut evidence)?;

                if let Err(err) = move_file_with_retry(&path, &retired_path, true) {
                    if !retired_path.exists() {
                        evidence.retired_exe = None;
                        let _ = persist_tx_evidence(env, &mut evidence);
                    }
                    return Err(err);
                }
                let ntfs_id = query_ntfs_object_id(&retired_path).ok_or_else(|| {
                    InstallError::new(
                        ExitReason::FilesystemFailed,
                        "Unable to capture NTFS object ID of retired wisp.exe after move.",
                    )
                })?;
                if let Some(ref mut rec) = evidence.retired_exe {
                    rec.ntfs_id = Some(ntfs_id);
                }
                persist_tx_evidence(env, &mut evidence)?;
                removed_files += 1;
                continue;
            }

            let bak_dst = backup_dir.join(name);
            let rec = BackedUpFileRecord {
                name: name.clone(),
                sha256: orig_sha,
                size_bytes: orig_size,
            };
            evidence.backed_up_digests.push(rec);
            persist_tx_evidence(env, &mut evidence)?;
            if let Err(err) = move_file_with_retry(&path, &bak_dst, true) {
                evidence.backed_up_digests.pop();
                let _ = persist_tx_evidence(env, &mut evidence);
                return Err(err);
            }
            removed_files += 1;
        }

        if matches!(
            probe_win32_attributes(&target_dir.join(PRIMARY_EXE_NAME))?,
            PathProbe::Present(_)
        ) {
            return Err(InstallError::new(
                ExitReason::FilesystemFailed,
                "wisp.exe still exists in installation folder after removal.",
            ));
        }

        // Transition explicitly to `Integrating`, record exact per-value HKCU removal plan +
        // `RemoveOwned` post-commit shortcut obligation + `hkcu_mutated = true` BEFORE mutating
        // HKCU, then apply strictly THAT recorded plan (`B1`, `B3`, `R5`, `H6`, `M1`, Finding 7)!
        let hkcu_plan = env.plan_owned_hkcu_removal(&target_dir)?;
        evidence.phase = TxPhase::Integrating;
        evidence.post_commit_shortcuts = PostCommitShortcuts::RemoveOwned;
        evidence.hkcu_mutations = hkcu_plan.clone();
        evidence.hkcu_mutated = true;
        persist_tx_evidence(env, &mut evidence)?;
        env.apply_hkcu_removal_plan(&target_dir, &hkcu_plan)?;

        #[cfg(any(test, feature = "test-helpers"))]
        if hooks.simulate_crash_after_hkcu_before_commit {
            simulated_crash = true;
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Simulated power loss during uninstall Integrating phase before commit.",
            ));
        }

        // Final directory pin check INSIDE rollback-protected closure (`Finding 8`).
        dir_guard.verify_unchanged(&target_dir)?;
        Ok(())
    })();

    drop(backup_guard);

    if let Err(err) = uninstall_res {
        if simulated_crash {
            return Err(err.with_rollback(RollbackDisposition::IncompleteRollback));
        }
        return Err(execute_coordinated_rollback(
            &target_dir,
            locator,
            evidence,
            env,
            MaintenanceLogKind::Uninstall,
            err,
        ));
    }

    // ── Coordinated Single-File Atomic Commit (`B1`, `B2`, `B3`, Finding 8) ─────────────────
    let mut no_pins = None;
    let vt_committed = commit_or_rollback_transaction(
        &target_dir,
        &locator,
        &mut evidence,
        env,
        MaintenanceLogKind::Uninstall,
        false,
        &mut no_pins,
    )?;

    let mut warnings = uninstall_warnings;
    let expected_reap_path = pending_reap_dir_in_env(env).join(format!("{}.json", req.tx_id));

    // Checked post-commit finalization (`H2`, Findings 1 & 7): creates durable `PendingReapRecord` v2,
    // retires legacy Inno HKCU if applicable, deletes `backup_dir`, removes owned shortcuts (queueing
    // retryable record on failure without stranding journal), and deletes locator + evidence LAST!
    match finalize_committed_transaction(&vt_committed, env) {
        Ok(fin) => warnings.extend(fin.warnings),
        Err(cleanup_err) => {
            warnings.push(format!(
                "Uninstall committed, but post-commit finalization deferred: {cleanup_err}"
            ));
        }
    }

    let pending_reap_record = if expected_reap_path.is_file() {
        Some(expected_reap_path)
    } else {
        None
    };

    drop(dir_guard);
    if fs::read_dir(&target_dir)
        .ok()
        .is_some_and(|mut it| it.next().is_none())
    {
        let _ = fs::remove_dir(&target_dir);
    }

    if req.remove_updates_cache {
        cleanup_owned_updates_entries_in_env(Some(&req.tx_id), env);
    }
    cleanup_staging_lifecycle_in_env(Some(&req.tx_id), env);

    append_maintenance_log_in_dir(
        &env.logs_root(),
        MaintenanceLogKind::Uninstall,
        &req.tx_id,
        "uninstall_committed",
        &format!(
            "Removed Wisp from '{}' (removed_files={removed_files}, pending_reap={})",
            target_dir.display(),
            pending_reap_record.is_some()
        ),
        Some(ExitReason::Ok),
        None,
    );

    Ok(UninstallReport {
        tx_id: req.tx_id.clone(),
        target_dir,
        removed_files,
        pending_reap_record,
        warnings,
    })
}
