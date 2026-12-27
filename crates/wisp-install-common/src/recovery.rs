//! Strictly corroborated single-authoritative-evidence transaction recovery, committed-only
//! startup cleanup, non-prunable same-volume binary retirement, committed pending reaping,
//! and lock-coordinated bounded staging lifecycle cleanup (`B1`–`B4`, `H24`, `H27`, `H28`, `M33`).

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::env::{OsIntegrationEnv, RealWindowsEnv};
use crate::identity::{
    ExitReason, INSTALL_RECEIPT_FILENAME, InstallError, MAINTENANCE_EXE_NAME, PRIMARY_EXE_NAME,
    REPAIR_QUARANTINE_SENTINEL_FILENAME, RollbackDisposition, TX_JOURNAL_FILENAME, now_utc_iso8601,
    validate_tx_id,
};
use crate::logging::{MaintenanceLogKind, append_maintenance_log_in_dir};
use crate::maintenance::{
    MaintenanceLock, ProcessIdentity, ProcessIdentityStatus, check_process_identity_status,
    enforce_per_user_elevation_policy_in_env, quiesce_running_wisp_in_dir,
    wait_for_process_identity_to_exit,
};
use crate::manifest::{
    ALLOWED_PAYLOAD_FILES, EMPTY_SHA256_HEX, InstalledFileRecord, PAYLOAD_INVENTORY_V1,
    constant_time_eq, is_lower_sha256_hex, sha256_hex_bytes, sha256_hex_file,
    validate_release_version,
};
use crate::paths::{
    DirectoryHandleGuard, NtfsObjectId, PathProbe, PinnedReadFileGuard, TxDirLease, TxRegistryLock,
    VerifiedDeleteOutcome, VerifiedRestoreOutcome, create_private_dir, is_same_volume,
    normalize_win_path_key, paths_equal_case_insensitive, probe_win32_attributes,
    query_ntfs_object_id, read_private_file_verified, read_regular_file_capped,
    reject_reparse_points_in_ancestry, remove_file_if_digest_matches_verified,
    remove_file_if_digest_matches_verified_until,
    remove_file_if_identity_and_digest_matches_verified_until,
    remove_file_if_prefix_matches_verified, restore_file_if_verified, validate_install_dir_path,
    verify_existing_file_safe_to_mutate, write_file_atomic_same_volume_tracked,
    write_private_file_atomic, write_private_file_atomic_with_tmp_name,
};
use crate::receipt::{
    parse_and_validate_receipt_bytes, read_and_validate_receipt, read_receipt_bytes_bounded,
};
use crate::registry::{HkcuMutationPlan, HkcuSnapshot, validate_hkcu_mutation_plan};
use crate::transaction::{
    BackedUpFileRecord, PostCommitShortcuts, RetiredExeRecord, TxLocator, TxOperation, TxPhase,
    remove_file_if_exists_with_retry, remove_file_if_exists_with_retry_until,
};

const MAX_LOCATOR_BYTES: u64 = 128 * 1024;
/// Authoritative size cap shared by BOTH `persist_tx_evidence` writer and `ValidatedTransaction`
/// reader (`B3`: comfortably covers the largest reachable base64-encoded HKCU snapshot + mutation
/// plan while preventing writer/reader size divergence).
pub(crate) const MAX_EVIDENCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_REAP_RECORD_BYTES: u64 = 64 * 1024;
const MAX_OWNER_BYTES: u64 = 4096;
const MAX_STATE_BYTES: u64 = 256;
const MAX_CLAIM_RECORD_BYTES: u64 = 16 * 1024;
const MAX_OWNED_TEMP_RECORD_BYTES: u64 = 16 * 1024;
const MAX_QUARANTINE_MANIFEST_BYTES: u64 = 32 * 1024;
const MAX_PENDING_SHORTCUTS_BYTES: u64 = 128 * 1024;
const MAX_PREP_INTENT_BYTES: u64 = 16 * 1024;
const MAX_ATOMIC_INTENT_LEDGER_BYTES: u64 = 4 * 1024 * 1024;
const MAX_INLINE_ATOMIC_INTENT_BYTES: usize = 64 * 1024;
const MAX_ATOMIC_INTENT_ENTRIES: usize = 16;
const MAX_PENDING_CLEANUP_BYTES: u64 = 128 * 1024;
const MAX_PRUNE_SCAN_ENTRIES: usize = 128;
const MAX_EVIDENCE_SCAN_ENTRIES: usize = 512;
const MAX_CACHE_INSPECT_ENTRIES: usize = 64;
const MAX_CLAIMS_PER_PASS: usize = 8;
const MAX_DELETE_ENTRIES_PER_DIR: usize = 256;

/// Distinguishes genuinely corrupt/missing locator or evidence JSON (eligible for safe two-phase
/// `--repair` quarantine), committed live-state divergence (eligible for bounded `--repair`
/// reconciliation on verified owned installations, `Round-10 H1`), and transient sharing, ACL,
/// I/O, or semantic mismatch errors where valid rollback material MUST be preserved untouched (`B1`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecoveryLoadErrorKind {
    CorruptOrMissingEvidence,
    CommittedDiverged,
    StaleRollbackCheckpoint,
    TransientOrProtectedAccess,
}

static PENDING_CLEANUP_CURSOR: AtomicUsize = AtomicUsize::new(0);
static PENDING_SHORTCUTS_CURSOR: AtomicUsize = AtomicUsize::new(0);
static PENDING_REAP_CURSOR: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FinalizationReport {
    pub legacy_inno_cleaned: bool,
    pub warnings: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecoveryOutcome {
    NothingToRecover,
    RolledBack {
        tx_id: String,
        restored_files: usize,
        removed_added_files: usize,
        hkcu_restored: bool,
    },
    CleanedCommitted {
        tx_id: String,
        legacy_inno_cleaned: bool,
    },
}

/// Durable record of a corroborated predecessor temporary directory (`.wisp-stage-<id>` or
/// `.wisp-bak-<id>`) carried inside committed `TxEvidence` so both normal Phase 7 AND post-commit
/// restart recovery clean predecessor backups via the single common finalizer (`Round-9 Medium #1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PredecessorTempDirCleanup {
    pub dir_name: String,
    #[serde(default)]
    pub own_rec_path: Option<PathBuf>,
    pub expected_ntfs_id: NtfsObjectId,
}

/// Single authoritative atomic per-transaction undo/commit record stored in ACL-hardened
/// `%LOCALAPPDATA%\Wisp\maintenance\tx-evidence\<tx_id>.json` (`B1`, `B2`, `B3`, Finding 2).
///
/// `<target_dir>\.wisp-tx-journal.json` is an IMMUTABLE locator written once at transaction start;
/// ALL state transitions (`phase`, `generation`, inventory, `hkcu_mutated`, `retired_exe`,
/// `post_commit_shortcuts`, `rollback_completed`, `committed`) happen atomically in THIS single
/// file, eliminating any two-file split-brain crash window!
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TxEvidence {
    pub schema_version: u32,
    pub generation: u64,
    pub tx_id: String,
    pub operation: TxOperation,
    pub phase: TxPhase,
    pub target_dir: String,
    pub target_dir_ntfs_id: NtfsObjectId,
    #[serde(default)]
    pub target_version: Option<String>,
    #[serde(default)]
    pub previous_version: Option<String>,
    #[serde(default)]
    pub expected_install_id: Option<String>,
    pub created_install_dir: bool,
    pub is_legacy_inno_migration: bool,
    pub pending_legacy_inno_cleanup: bool,
    #[serde(default)]
    pub expected_legacy_inno_files: Vec<BackedUpFileRecord>,
    #[serde(default)]
    pub post_commit_shortcuts: PostCommitShortcuts,
    pub hkcu_snapshot: HkcuSnapshot,
    #[serde(default)]
    pub hkcu_mutations: HkcuMutationPlan,
    pub hkcu_mutated: bool,
    #[serde(default)]
    pub planned_add_digests: Vec<InstalledFileRecord>,
    #[serde(default)]
    pub staged_digests: Vec<InstalledFileRecord>,
    #[serde(default)]
    pub backed_up_digests: Vec<BackedUpFileRecord>,
    /// Complete expected file removal inventory for schema-v4 `Uninstall` (`Round-9 Blocker #3`).
    #[serde(default)]
    pub expected_uninstall_digests: Vec<BackedUpFileRecord>,
    #[serde(default)]
    pub retired_exe: Option<RetiredExeRecord>,
    /// Durable link to a quarantined corrupt predecessor (`Round-8 B1`): persisted through
    /// replacement, rollback, and commit so interrupted repairs NEVER allow mixed-version startup
    /// and `active-<dir_key>.json` is retired strictly inside checked post-commit finalization!
    #[serde(default)]
    pub supersedes_quarantine_id: Option<String>,
    /// Durable predecessor temp-dir cleanup obligations executed inside `finalize_committed_transaction`
    /// so abrupt 92% post-commit restarts still clean corroborated predecessor backups (`Round-9 Medium #1`).
    #[serde(default)]
    pub predecessor_cleanup_dirs: Vec<PredecessorTempDirCleanup>,
    #[serde(default)]
    pub predecessor_cleanup_digests: Vec<InstalledFileRecord>,
    /// Exact committed native receipt identity (`Round-8 Medium #1`) persisted before commit so
    /// deferred shortcut queues are ALWAYS strictly bound even under live receipt contention!
    #[serde(default)]
    pub committed_install_id: Option<String>,
    #[serde(default)]
    pub committed_receipt_sha256: Option<String>,
    /// Persisted strictly AFTER all file/HKCU rollback restores succeed and BEFORE removing
    /// `stage_dir`, `backup_dir`, `locator_path`, or `evidence_path` (`Round-9 Blocker #1`).
    #[serde(default)]
    pub rollback_completed: bool,
    pub committed: bool,
    pub started_at_utc: String,
}

#[must_use]
pub fn tx_evidence_dir_in_env(env: &dyn OsIntegrationEnv) -> PathBuf {
    env.maintenance_root().join("tx-evidence")
}

pub fn tx_evidence_path_in_env(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
) -> Result<PathBuf, InstallError> {
    let valid = validate_tx_id(tx_id)?;
    Ok(tx_evidence_dir_in_env(env).join(format!("{valid}.json")))
}

/// Derive the NON-PRUNABLE same-volume parent directory for silent-uninstall `wisp.exe` retirement
/// strictly from `(env, target_dir)` (never from untrusted mutable plan fields, Findings 1 & 5):
/// - Same volume as `maintenance_root`: `<maintenance_root>\retired` (private, never pruned).
/// - Second volume (e.g. `D:\Apps\Wisp`): `target_dir.parent()` (non-reparse same-volume sibling).
pub fn derive_retired_exe_parent(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
) -> Result<(PathBuf, bool), InstallError> {
    let maint_root = env.maintenance_root();
    if is_same_volume(target_dir, &maint_root) {
        Ok((maint_root.join("retired"), true))
    } else {
        let parent = target_dir.parent().ok_or_else(|| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                "Unable to locate same-volume parent folder for silent binary retirement.",
            )
        })?;
        reject_reparse_points_in_ancestry(parent)?;
        Ok((parent.to_path_buf(), false))
    }
}

pub fn derive_retired_exe_path(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
    tx_id: &str,
) -> Result<(PathBuf, bool), InstallError> {
    let valid_tx = validate_tx_id(tx_id)?;
    let (parent, in_private_retired_dir) = derive_retired_exe_parent(env, target_dir)?;
    let filename = if in_private_retired_dir {
        format!("retired-wisp-{valid_tx}.exe")
    } else {
        format!(".wisp-retired-{valid_tx}.exe")
    };
    Ok((parent.join(filename), in_private_retired_dir))
}

/// Private ownership record persisted in ACL-hardened `<maintenance_root>\owned-temp-dirs\` at
/// the exact moment Wisp creates `.wisp-stage-<tx>` or `.wisp-bak-<tx>` (`B2`).
/// `--repair` NEVER deletes a temp directory based solely on a corrupt/partial locator in
/// `target_dir` — it requires this independently persisted private record matching the directory's
/// NTFS identity AND a clean allowlisted file inventory inside the directory!
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct OwnedTempDirRecord {
    pub schema_version: u32,
    pub tx_id: String,
    pub target_dir: PathBuf,
    pub target_dir_ntfs_id: NtfsObjectId,
    pub dir_name: String,
    pub dir_ntfs_id: NtfsObjectId,
    pub created_at_utc: String,
}

fn owned_temp_dirs_root_in_env(env: &dyn OsIntegrationEnv) -> PathBuf {
    env.maintenance_root().join("owned-temp-dirs")
}

fn owned_temp_dir_record_path(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
    dir_name: &str,
) -> Result<PathBuf, InstallError> {
    let valid_tx = validate_tx_id(tx_id)?;
    let kind = if dir_name == format!(".wisp-stage-{valid_tx}") {
        "stage"
    } else if dir_name == format!(".wisp-bak-{valid_tx}") {
        "bak"
    } else {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!("Unsupported temporary directory name '{dir_name}' for ownership record."),
        ));
    };
    Ok(owned_temp_dirs_root_in_env(env).join(format!("{valid_tx}-{kind}.json")))
}

pub(crate) fn record_owned_temp_dir(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    dir_name: &str,
    dir_ntfs_id: NtfsObjectId,
) -> Result<PathBuf, InstallError> {
    let root = owned_temp_dirs_root_in_env(env);
    create_private_dir(&root, false)?;
    let path = owned_temp_dir_record_path(env, tx_id, dir_name)?;
    let rec = OwnedTempDirRecord {
        schema_version: 1,
        tx_id: tx_id.to_string(),
        target_dir: target_dir.to_path_buf(),
        target_dir_ntfs_id,
        dir_name: dir_name.to_string(),
        dir_ntfs_id,
        created_at_utc: now_utc_iso8601(),
    };
    let bytes = serde_json::to_vec_pretty(&rec).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing owned temp directory record: {e}"),
        )
    })?;
    write_private_file_atomic(&path, &bytes)?;
    Ok(path)
}

pub(crate) fn clear_owned_temp_dir_record(env: &dyn OsIntegrationEnv, tx_id: &str, dir_name: &str) {
    if let Ok(path) = owned_temp_dir_record_path(env, tx_id, dir_name) {
        let _ = remove_file_if_exists_with_retry(&path);
    }
}

fn verify_owned_temp_dir_record(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    dir_name: &str,
    dir_path: &Path,
) -> Result<Option<(PathBuf, NtfsObjectId)>, InstallError> {
    let Ok(rec_path) = owned_temp_dir_record_path(env, tx_id, dir_name) else {
        return Ok(None);
    };
    if !matches!(probe_win32_attributes(&rec_path)?, PathProbe::Present(_)) {
        return Ok(None);
    }
    let raw = match read_private_file_verified(&rec_path, MAX_OWNED_TEMP_RECORD_BYTES) {
        Ok(b) => b,
        Err(e) if e.reason == ExitReason::FilesystemFailed => return Err(e),
        Err(_) => return Ok(None),
    };
    let Ok(rec): Result<OwnedTempDirRecord, _> = serde_json::from_slice(&raw) else {
        return Ok(None);
    };
    if rec.schema_version != 1
        || rec.tx_id != tx_id
        || rec.target_dir_ntfs_id != target_dir_ntfs_id
        || !paths_equal_case_insensitive(&rec.target_dir, target_dir)
        || rec.dir_name != dir_name
    {
        return Ok(None);
    }
    let Some(actual_id) = query_ntfs_object_id(dir_path) else {
        return Ok(None);
    };
    if actual_id != rec.dir_ntfs_id {
        return Ok(None);
    }
    Ok(Some((rec_path, actual_id)))
}

/// Derive the `OwnedTempDirRecord` path strictly from the CURRENT `env.maintenance_root()` and
/// verify ALL identity fields (`schema_version`, `tx_id`, `target_dir`, `target_dir_ntfs_id`,
/// `dir_name`, `dir_ntfs_id`) before removing it (`Round-10 H5`, `Round-11 M2`: propagates
/// transient lock/IO errors so locked ownership records are queued for retry instead of orphaned!).
fn clear_verified_owned_temp_dir_record(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    dir_name: &str,
    expected_dir_ntfs_id: NtfsObjectId,
) -> Result<(), InstallError> {
    clear_verified_owned_temp_dir_record_until(
        env,
        tx_id,
        target_dir,
        target_dir_ntfs_id,
        dir_name,
        expected_dir_ntfs_id,
        None,
    )
}

fn clear_verified_owned_temp_dir_record_until(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    dir_name: &str,
    expected_dir_ntfs_id: NtfsObjectId,
    deadline: Option<Instant>,
) -> Result<(), InstallError> {
    let Ok(rec_path) = owned_temp_dir_record_path(env, tx_id, dir_name) else {
        return Ok(());
    };
    if matches!(probe_win32_attributes(&rec_path)?, PathProbe::Missing) {
        return Ok(());
    }
    let raw = match read_private_file_verified(&rec_path, MAX_OWNED_TEMP_RECORD_BYTES) {
        Ok(b) => b,
        Err(e) if e.reason == ExitReason::FilesystemFailed => return Err(e),
        Err(_) => return Ok(()),
    };
    let Ok(rec): Result<OwnedTempDirRecord, _> = serde_json::from_slice(&raw) else {
        return Ok(());
    };
    if rec.schema_version == 1
        && rec.tx_id == tx_id
        && rec.target_dir_ntfs_id == target_dir_ntfs_id
        && paths_equal_case_insensitive(&rec.target_dir, target_dir)
        && rec.dir_name == dir_name
        && rec.dir_ntfs_id == expected_dir_ntfs_id
    {
        remove_file_if_exists_with_retry_until(&rec_path, deadline)?;
    }
    Ok(())
}

/// Scope of a tracked critical atomic write recorded BEFORE creating `.wisp-tmp-*`/`.wisp-prev-*`/`.wisp-priv-*`
/// (`Round-12 High 3`).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum AtomicWriteScope {
    TargetDir,
    QuarantineDir,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct TrackedAtomicWriteEntry {
    scope: AtomicWriteScope,
    target_name: String,
    tmp_name: String,
    /// Inline Base64 bytes ONLY for small metadata files (<= `MAX_INLINE_ATOMIC_INTENT_BYTES` for
    /// quarantine copies, or target-dir metadata files <= 128 KiB). Large quarantine archives (up
    /// to 8 MiB `MAX_EVIDENCE_BYTES`) store bounded `(expected_new_sha256, expected_new_size, source_path)`
    /// so the ledger stays tiny and NEVER overflows on large evidence (`Round-13 High 1`)!
    #[serde(default)]
    expected_new_bytes_b64: Option<String>,
    #[serde(default)]
    expected_new_sha256: Option<String>,
    #[serde(default)]
    expected_new_size: Option<u64>,
    #[serde(default)]
    source_path: Option<PathBuf>,
    #[serde(default)]
    prev_bak_name: Option<String>,
    #[serde(default)]
    expected_prev_sha256: Option<String>,
    #[serde(default)]
    expected_prev_size: Option<u64>,
    created_at_utc: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct AtomicWriteIntentLedger {
    schema_version: u32,
    target_dir: PathBuf,
    target_dir_ntfs_id: NtfsObjectId,
    entries: Vec<TrackedAtomicWriteEntry>,
}

fn atomic_intent_ledger_path(env: &dyn OsIntegrationEnv, target_dir: &Path) -> PathBuf {
    let key = &sha256_hex_bytes(normalize_win_path_key(target_dir).as_bytes())[..24];
    env.maintenance_root()
        .join("atomic-intents")
        .join(format!("intents-{key}.json"))
}

fn is_wisp_prev_bak_filename(name: &str) -> bool {
    name.strip_prefix(".wisp-prev-")
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|hex| validate_tx_id(hex).is_ok())
}

fn is_wisp_priv_tmp_filename(name: &str) -> bool {
    name.strip_prefix(".wisp-priv-")
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|hex| validate_tx_id(hex).is_ok())
}

fn load_atomic_intent_ledger(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
) -> Result<Option<(PathBuf, AtomicWriteIntentLedger)>, InstallError> {
    let path = atomic_intent_ledger_path(env, target_dir);
    if matches!(probe_win32_attributes(&path)?, PathProbe::Missing) {
        return Ok(None);
    }
    let raw = read_private_file_verified(&path, MAX_ATOMIC_INTENT_LEDGER_BYTES)?;
    let Ok(ledger): Result<AtomicWriteIntentLedger, _> = serde_json::from_slice(&raw) else {
        return Ok(None);
    };
    if ledger.schema_version != 1 || !paths_equal_case_insensitive(&ledger.target_dir, target_dir) {
        return Ok(None);
    }
    Ok(Some((path, ledger)))
}

fn save_atomic_intent_ledger(
    path: &Path,
    ledger: &AtomicWriteIntentLedger,
) -> Result<(), InstallError> {
    if ledger.entries.is_empty() {
        let _ = remove_file_if_exists_with_retry(path);
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        create_private_dir(parent, false)?;
    }
    let bytes = serde_json::to_vec_pretty(ledger).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing atomic write intent ledger: {e}"),
        )
    })?;
    if bytes.len() as u64 > MAX_ATOMIC_INTENT_LEDGER_BYTES {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Atomic write intent ledger ({} bytes) exceeds cap ({MAX_ATOMIC_INTENT_LEDGER_BYTES}).",
                bytes.len()
            ),
        ));
    }
    write_private_file_atomic(path, &bytes)
}

fn register_tracked_atomic_write(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    entry: TrackedAtomicWriteEntry,
) -> Result<PathBuf, InstallError> {
    let path = atomic_intent_ledger_path(env, target_dir);
    let mut ledger = match load_atomic_intent_ledger(env, target_dir)? {
        Some((_, existing)) if existing.target_dir_ntfs_id == target_dir_ntfs_id => existing,
        _ => AtomicWriteIntentLedger {
            schema_version: 1,
            target_dir: target_dir.to_path_buf(),
            target_dir_ntfs_id,
            entries: Vec::new(),
        },
    };
    ledger
        .entries
        .retain(|e| !(e.scope == entry.scope && e.tmp_name.eq_ignore_ascii_case(&entry.tmp_name)));
    if ledger.entries.len() >= MAX_ATOMIC_INTENT_ENTRIES {
        let drop_n = ledger.entries.len() + 1 - MAX_ATOMIC_INTENT_ENTRIES;
        ledger.entries.drain(0..drop_n);
    }
    ledger.entries.push(entry);
    save_atomic_intent_ledger(&path, &ledger)?;
    Ok(path)
}

fn complete_tracked_atomic_write(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    scope: AtomicWriteScope,
    tmp_name: &str,
    prev_bak_name: Option<&str>,
) {
    let parent = match scope {
        AtomicWriteScope::TargetDir => target_dir.to_path_buf(),
        AtomicWriteScope::QuarantineDir => env.maintenance_root().join("quarantine"),
    };
    let tmp_still_exists = !matches!(
        probe_win32_attributes(&parent.join(tmp_name)),
        Ok(PathProbe::Missing)
    );
    let prev_still_exists = prev_bak_name.is_some_and(|p| {
        !matches!(
            probe_win32_attributes(&parent.join(p)),
            Ok(PathProbe::Missing)
        )
    });
    if tmp_still_exists || prev_still_exists {
        // Retain ledger entry so next recovery/repair reconciles the remaining leftover safely!
        return;
    }
    let Ok(Some((path, mut ledger))) = load_atomic_intent_ledger(env, target_dir) else {
        return;
    };
    if ledger.target_dir_ntfs_id != target_dir_ntfs_id {
        return;
    }
    let before = ledger.entries.len();
    ledger
        .entries
        .retain(|e| !(e.scope == scope && e.tmp_name.eq_ignore_ascii_case(tmp_name)));
    if ledger.entries.len() != before {
        let _ = save_atomic_intent_ledger(&path, &ledger);
    }
}

/// Atomically write a critical target-directory metadata file (`.wisp-tx-journal.json`,
/// `.wisp-install.json`, or `.wisp-repair-active.json`) while durably recording BOTH the temp
/// filename + expected bytes AND the `ReplaceFileW` previous-generation backup filename + pre-write
/// SHA-256 into private `<maintenance_root>\atomic-intents\` BEFORE creating any temp file
/// (`Round-12 High 3`).
pub(crate) fn write_tracked_target_dir_file_atomic(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    target_name: &str,
    explicit_tmp_name: Option<&str>,
    bytes: &[u8],
) -> Result<(), InstallError> {
    let allowed = target_name.eq_ignore_ascii_case(TX_JOURNAL_FILENAME)
        || target_name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME)
        || target_name.eq_ignore_ascii_case(REPAIR_QUARANTINE_SENTINEL_FILENAME);
    if !allowed {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!("Refusing tracked atomic write for non-metadata target '{target_name}'."),
        ));
    }
    let dst = target_dir.join(target_name);
    let tmp_name = explicit_tmp_name
        .map(str::to_string)
        .unwrap_or_else(|| format!(".wisp-tmp-{}.tmp", crate::paths::generate_tx_id()));
    let prev_bak_name = format!(".wisp-prev-{}.tmp", crate::paths::generate_tx_id());

    let (prev_sha, prev_size) = match probe_win32_attributes(&dst)? {
        PathProbe::Present(_) => {
            verify_existing_file_safe_to_mutate(&dst)?;
            let (s, sz) = PinnedReadFileGuard::open_verified(&dst)?.sha256_and_size()?;
            (Some(s), Some(sz))
        }
        PathProbe::Missing => (None, None),
    };

    let entry = TrackedAtomicWriteEntry {
        scope: AtomicWriteScope::TargetDir,
        target_name: target_name.to_string(),
        tmp_name: tmp_name.clone(),
        expected_new_bytes_b64: Some(base64::engine::general_purpose::STANDARD.encode(bytes)),
        expected_new_sha256: Some(sha256_hex_bytes(bytes)),
        expected_new_size: Some(bytes.len() as u64),
        source_path: None,
        prev_bak_name: prev_sha.as_ref().map(|_| prev_bak_name.clone()),
        expected_prev_sha256: prev_sha.clone(),
        expected_prev_size: prev_size,
        created_at_utc: now_utc_iso8601(),
    };
    let prev_opt = entry.prev_bak_name.clone();
    let _ = register_tracked_atomic_write(env, target_dir, target_dir_ntfs_id, entry)?;

    let prev_digest_ref = prev_sha.as_deref().zip(prev_size);
    let res = write_file_atomic_same_volume_tracked(
        &dst,
        &tmp_name,
        prev_opt.as_deref(),
        prev_digest_ref,
        bytes,
    );
    complete_tracked_atomic_write(
        env,
        target_dir,
        target_dir_ntfs_id,
        AtomicWriteScope::TargetDir,
        &tmp_name,
        prev_opt.as_deref(),
    );
    res
}

fn write_and_verify_quarantine_copy_tracked(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    dst: &Path,
    raw: &[u8],
    source_path: Option<&Path>,
) -> Result<(), InstallError> {
    let target_name = dst
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp_name = format!(".wisp-priv-{}.tmp", crate::paths::generate_tx_id());
    let expected_sha = sha256_hex_bytes(raw);
    // Round-13 High 1: Never base64-inline large (> 64 KiB) evidence archives into the ledger!
    // Store bounded digest + retained `source_path` so repair handles up to full 8 MiB evidence!
    let expected_new_bytes_b64 = if raw.len() <= MAX_INLINE_ATOMIC_INTENT_BYTES {
        Some(base64::engine::general_purpose::STANDARD.encode(raw))
    } else {
        None
    };
    let entry = TrackedAtomicWriteEntry {
        scope: AtomicWriteScope::QuarantineDir,
        target_name,
        tmp_name: tmp_name.clone(),
        expected_new_bytes_b64,
        expected_new_sha256: Some(expected_sha.clone()),
        expected_new_size: Some(raw.len() as u64),
        source_path: source_path.map(Path::to_path_buf),
        prev_bak_name: None,
        expected_prev_sha256: None,
        expected_prev_size: None,
        created_at_utc: now_utc_iso8601(),
    };
    let _ = register_tracked_atomic_write(env, target_dir, target_dir_ntfs_id, entry)?;

    let write_res = write_private_file_atomic_with_tmp_name(dst, &tmp_name, raw);
    complete_tracked_atomic_write(
        env,
        target_dir,
        target_dir_ntfs_id,
        AtomicWriteScope::QuarantineDir,
        &tmp_name,
        None,
    );
    write_res?;

    let readback = read_private_file_verified(dst, (raw.len() as u64).saturating_add(1))?;
    let actual_sha = sha256_hex_bytes(&readback);
    if readback.len() != raw.len()
        || !constant_time_eq(actual_sha.as_bytes(), expected_sha.as_bytes())
    {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Quarantine archive readback verification failed for '{}'; preserving original transaction data.",
                dst.display()
            ),
        ));
    }
    Ok(())
}

/// Remove ONLY handle-verified `.wisp-tmp-*`, `.wisp-prev-*`, and quarantine `.wisp-priv-*`
/// leftovers matching private `AtomicWriteIntentLedger` entries for `dir` (`Round-12 High 3`,
/// `Round-13 High 1`).
/// Foreign or user-modified files fail handle-bound prefix/digest verification and are NEVER touched!
pub(crate) fn reconcile_tracked_atomic_write_leftovers_in_env(
    env: &dyn OsIntegrationEnv,
    dir: &Path,
) -> Result<usize, InstallError> {
    let Some((ledger_path, mut ledger)) = load_atomic_intent_ledger(env, dir)? else {
        return Ok(0);
    };
    let dir_present = match probe_win32_attributes(dir)? {
        PathProbe::Present(_) => true,
        PathProbe::Missing => false,
    };
    let actual_dir_id = if dir_present {
        query_ntfs_object_id(dir)
    } else {
        None
    };

    let mut removed = 0usize;
    let mut retained: Vec<TrackedAtomicWriteEntry> = Vec::new();
    let mut first_transient_err: Option<InstallError> = None;

    for entry in ledger.entries.drain(..) {
        match entry.scope {
            AtomicWriteScope::TargetDir => {
                if !dir_present {
                    continue;
                }
                if actual_dir_id != Some(ledger.target_dir_ntfs_id) {
                    // Target directory was moved aside and replaced: drop stale intent if recreated empty,
                    // otherwise leave untouched without mutating a foreign directory!
                    let is_empty = fs::read_dir(dir)
                        .ok()
                        .is_some_and(|mut it| it.next().is_none());
                    if !is_empty {
                        retained.push(entry);
                    }
                    continue;
                }
                let mut keep_entry = false;
                if is_wisp_atomic_tmp_filename(&entry.tmp_name)
                    && let Some(ref b64) = entry.expected_new_bytes_b64
                    && let Ok(expected_new) =
                        base64::engine::general_purpose::STANDARD.decode(b64.as_bytes())
                {
                    let tmp_path = dir.join(&entry.tmp_name);
                    match remove_file_if_prefix_matches_verified(&tmp_path, &expected_new) {
                        Ok(VerifiedDeleteOutcome::Removed) => removed += 1,
                        Ok(
                            VerifiedDeleteOutcome::Missing
                            | VerifiedDeleteOutcome::PreservedDifferent,
                        ) => {}
                        Err(e) if e.reason == ExitReason::FilesystemFailed => {
                            keep_entry = true;
                            if first_transient_err.is_none() {
                                first_transient_err = Some(e);
                            }
                        }
                        Err(_) => {}
                    }
                }
                if let (Some(prev_name), Some(prev_sha), Some(prev_sz)) = (
                    entry.prev_bak_name.as_deref(),
                    entry.expected_prev_sha256.as_deref(),
                    entry.expected_prev_size,
                ) && is_wisp_prev_bak_filename(prev_name)
                    && is_lower_sha256_hex(prev_sha)
                {
                    let prev_path = dir.join(prev_name);
                    match remove_file_if_digest_matches_verified(&prev_path, &[(prev_sha, prev_sz)])
                    {
                        Ok(VerifiedDeleteOutcome::Removed) => removed += 1,
                        Ok(
                            VerifiedDeleteOutcome::Missing
                            | VerifiedDeleteOutcome::PreservedDifferent,
                        ) => {}
                        Err(e) if e.reason == ExitReason::FilesystemFailed => {
                            keep_entry = true;
                            if first_transient_err.is_none() {
                                first_transient_err = Some(e);
                            }
                        }
                        Err(_) => {}
                    }
                }
                if keep_entry {
                    retained.push(entry);
                }
            }
            AtomicWriteScope::QuarantineDir => {
                let q_dir = env.maintenance_root().join("quarantine");
                let mut keep_entry = false;
                if is_wisp_priv_tmp_filename(&entry.tmp_name) {
                    let tmp_path = q_dir.join(&entry.tmp_name);
                    if let Some(ref b64) = entry.expected_new_bytes_b64 {
                        if let Ok(expected_new) =
                            base64::engine::general_purpose::STANDARD.decode(b64.as_bytes())
                        {
                            match remove_file_if_prefix_matches_verified(&tmp_path, &expected_new) {
                                Ok(VerifiedDeleteOutcome::Removed) => removed += 1,
                                Ok(
                                    VerifiedDeleteOutcome::Missing
                                    | VerifiedDeleteOutcome::PreservedDifferent,
                                ) => {}
                                Err(e) if e.reason == ExitReason::FilesystemFailed => {
                                    keep_entry = true;
                                    if first_transient_err.is_none() {
                                        first_transient_err = Some(e);
                                    }
                                }
                                Err(_) => {}
                            }
                        }
                    } else if let (Some(want_sha), Some(want_sz)) = (
                        entry.expected_new_sha256.as_deref(),
                        entry.expected_new_size,
                    ) && is_lower_sha256_hex(want_sha)
                    {
                        // Round-13 High 1: Large quarantine archive (> 64 KiB, up to 8 MiB):
                        // 1) Try full handle-bound `(sha256, size)` verification first.
                        // 2) If partial write (`PreservedDifferent`), corroborate against the
                        //    retained original `source_path` (which stays on disk until AFTER the
                        //    archive write finishes!) verified against `(want_sha, want_sz)`.
                        match remove_file_if_digest_matches_verified(
                            &tmp_path,
                            &[(want_sha, want_sz)],
                        ) {
                            Ok(VerifiedDeleteOutcome::Removed) => removed += 1,
                            Ok(VerifiedDeleteOutcome::Missing) => {}
                            Ok(VerifiedDeleteOutcome::PreservedDifferent) => {
                                if let Some(ref src_path) = entry.source_path
                                    && matches!(
                                        probe_win32_attributes(src_path),
                                        Ok(PathProbe::Present(_))
                                    )
                                {
                                    let is_in_maint = crate::paths::path_is_within(
                                        src_path,
                                        &env.maintenance_root(),
                                    );
                                    let src_bytes = if is_in_maint {
                                        read_private_file_verified(src_path, MAX_EVIDENCE_BYTES)
                                            .ok()
                                    } else {
                                        read_regular_file_capped(src_path, MAX_LOCATOR_BYTES).ok()
                                    };
                                    if let Some(full_bytes) = src_bytes
                                        && full_bytes.len() as u64 == want_sz
                                        && constant_time_eq(
                                            sha256_hex_bytes(&full_bytes).as_bytes(),
                                            want_sha.as_bytes(),
                                        )
                                    {
                                        match remove_file_if_prefix_matches_verified(
                                            &tmp_path,
                                            &full_bytes,
                                        ) {
                                            Ok(VerifiedDeleteOutcome::Removed) => removed += 1,
                                            Ok(
                                                VerifiedDeleteOutcome::Missing
                                                | VerifiedDeleteOutcome::PreservedDifferent,
                                            ) => {}
                                            Err(e) if e.reason == ExitReason::FilesystemFailed => {
                                                keep_entry = true;
                                                if first_transient_err.is_none() {
                                                    first_transient_err = Some(e);
                                                }
                                            }
                                            Err(_) => {}
                                        }
                                    }
                                }
                            }
                            Err(e) if e.reason == ExitReason::FilesystemFailed => {
                                keep_entry = true;
                                if first_transient_err.is_none() {
                                    first_transient_err = Some(e);
                                }
                            }
                            Err(_) => {}
                        }
                    }
                }
                if keep_entry {
                    retained.push(entry);
                }
            }
        }
    }

    ledger.entries = retained;
    let _ = save_atomic_intent_ledger(&ledger_path, &ledger);
    if let Some(err) = first_transient_err {
        return Err(err);
    }
    Ok(removed)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn register_tracked_atomic_write_for_test(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    in_quarantine_dir: bool,
    target_name: &str,
    tmp_name: &str,
    expected_new_bytes: &[u8],
    prev_bak_name: Option<&str>,
    expected_prev_sha256: Option<&str>,
    expected_prev_size: Option<u64>,
) -> Result<PathBuf, InstallError> {
    let entry = TrackedAtomicWriteEntry {
        scope: if in_quarantine_dir {
            AtomicWriteScope::QuarantineDir
        } else {
            AtomicWriteScope::TargetDir
        },
        target_name: target_name.to_string(),
        tmp_name: tmp_name.to_string(),
        expected_new_bytes_b64: Some(
            base64::engine::general_purpose::STANDARD.encode(expected_new_bytes),
        ),
        expected_new_sha256: Some(sha256_hex_bytes(expected_new_bytes)),
        expected_new_size: Some(expected_new_bytes.len() as u64),
        source_path: None,
        prev_bak_name: prev_bak_name.map(str::to_string),
        expected_prev_sha256: expected_prev_sha256.map(str::to_string),
        expected_prev_size,
        created_at_utc: now_utc_iso8601(),
    };
    register_tracked_atomic_write(env, target_dir, target_dir_ntfs_id, entry)
}

/// Discoverable pre-locator preparation intent persisted in ACL-hardened
/// `<maintenance_root>\prep-intent\prep-<dir_key>.json` BEFORE creating `.wisp-stage-<tx>` or
/// `.wisp-bak-<tx>` (`Round-10 H4`, `Round-11 H1/H2/L1`): guarantees an abrupt exit during
/// first-install preparation OR atomic locator creation NEVER orphans empty temp dirs or
/// `.wisp-tmp-*.tmp` locator files as `ForeignNonEmpty` on subsequent setup or repair!
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct PrepIntentRecord {
    schema_version: u32,
    tx_id: String,
    target_dir: PathBuf,
    target_dir_ntfs_id: NtfsObjectId,
    created_install_dir: bool,
    #[serde(default)]
    locator_temp_name: Option<String>,
    #[serde(default)]
    expected_locator_json: Option<String>,
    created_at_utc: String,
}

fn prep_intent_path(env: &dyn OsIntegrationEnv, target_dir: &Path) -> PathBuf {
    let key = &sha256_hex_bytes(normalize_win_path_key(target_dir).as_bytes())[..24];
    env.maintenance_root()
        .join("prep-intent")
        .join(format!("prep-{key}.json"))
}

pub(crate) fn record_prep_intent(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    created_install_dir: bool,
) -> Result<PathBuf, InstallError> {
    write_prep_intent_record(
        env,
        tx_id,
        target_dir,
        target_dir_ntfs_id,
        created_install_dir,
        None,
        None,
    )
}

pub(crate) fn update_prep_intent_for_locator_write(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    created_install_dir: bool,
    locator_temp_name: &str,
    expected_locator_json: &str,
) -> Result<PathBuf, InstallError> {
    write_prep_intent_record(
        env,
        tx_id,
        target_dir,
        target_dir_ntfs_id,
        created_install_dir,
        Some(locator_temp_name.to_string()),
        Some(expected_locator_json.to_string()),
    )
}

fn write_prep_intent_record(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    created_install_dir: bool,
    locator_temp_name: Option<String>,
    expected_locator_json: Option<String>,
) -> Result<PathBuf, InstallError> {
    let valid_tx = validate_tx_id(tx_id)?;
    let root = env.maintenance_root().join("prep-intent");
    create_private_dir(&root, false)?;
    let path = prep_intent_path(env, target_dir);
    let rec = PrepIntentRecord {
        schema_version: 1,
        tx_id: valid_tx.to_string(),
        target_dir: target_dir.to_path_buf(),
        target_dir_ntfs_id,
        created_install_dir,
        locator_temp_name,
        expected_locator_json,
        created_at_utc: now_utc_iso8601(),
    };
    let bytes = serde_json::to_vec_pretty(&rec).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing preparation intent record: {e}"),
        )
    })?;
    write_and_verify_quarantine_copy(&path, &bytes)?;
    Ok(path)
}

pub(crate) fn clear_prep_intent(env: &dyn OsIntegrationEnv, target_dir: &Path) {
    let path = prep_intent_path(env, target_dir);
    let _ = remove_file_if_exists_with_retry(&path);
}

fn is_wisp_atomic_tmp_filename(name: &str) -> bool {
    name.strip_prefix(".wisp-tmp-")
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|hex| validate_tx_id(hex).is_ok())
}

fn reconcile_abandoned_prep_intent_in_env(
    dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<Option<RecoveryOutcome>, (RecoveryLoadErrorKind, InstallError)> {
    let intent_path = prep_intent_path(env, dir);
    if matches!(
        probe_win32_attributes(&intent_path)
            .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?,
        PathProbe::Missing
    ) {
        return Ok(None);
    }
    if matches!(
        probe_win32_attributes(dir)
            .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?,
        PathProbe::Missing
    ) {
        let _ = remove_file_if_exists_with_retry(&intent_path);
        return Ok(None);
    }
    let dir_guard = DirectoryHandleGuard::open_verified(dir)
        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
    let raw = read_private_file_verified(&intent_path, MAX_PREP_INTENT_BYTES)
        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
    let rec: PrepIntentRecord = serde_json::from_slice(&raw).map_err(|e| {
        (
            RecoveryLoadErrorKind::CorruptOrMissingEvidence,
            InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Corrupt preparation intent record '{}': {e}",
                    intent_path.display()
                ),
            ),
        )
    })?;
    if rec.schema_version != 1
        || validate_tx_id(&rec.tx_id).is_err()
        || !paths_equal_case_insensitive(&rec.target_dir, dir)
    {
        return Err((
            RecoveryLoadErrorKind::CorruptOrMissingEvidence,
            InstallError::new(
                ExitReason::RecoveryRequired,
                "Preparation intent record disagrees with target directory identity.",
            ),
        ));
    }
    if rec.target_dir_ntfs_id != dir_guard.ntfs_id() {
        // Round-11 H2: If the original interrupted preparation folder was moved aside/deleted
        // and replaced by a brand-new EMPTY folder at the same path, do NOT touch the new folder
        // or the old moved folder — simply retire the orphaned path-keyed prep-intent record so
        // fresh installation or --repair can proceed cleanly!
        let dir_is_empty = fs::read_dir(dir)
            .map_err(|e| {
                (
                    RecoveryLoadErrorKind::TransientOrProtectedAccess,
                    InstallError::new(
                        ExitReason::FilesystemFailed,
                        format!(
                            "Failed inspecting target directory '{}': {e}",
                            dir.display()
                        ),
                    ),
                )
            })?
            .next()
            .is_none();
        if dir_is_empty {
            remove_file_if_exists_with_retry(&intent_path)
                .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
            return Ok(None);
        }
        return Err((
            RecoveryLoadErrorKind::CorruptOrMissingEvidence,
            InstallError::new(
                ExitReason::RecoveryRequired,
                "Preparation intent record disagrees with target directory identity.",
            ),
        ));
    }

    for prefix in [".wisp-stage-", ".wisp-bak-"] {
        let dir_name = format!("{prefix}{}", rec.tx_id);
        let tmp_path = dir.join(&dir_name);
        if matches!(
            probe_win32_attributes(&tmp_path)
                .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?,
            PathProbe::Present(_)
        ) {
            reject_reparse_points_in_ancestry(&tmp_path)
                .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
            let tmp_id = query_ntfs_object_id(&tmp_path);
            let removed = remove_dir_if_empty_safe(&tmp_path)
                .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
            if !removed {
                return Err((
                    RecoveryLoadErrorKind::TransientOrProtectedAccess,
                    InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Abandoned preparation temp directory '{}' is not empty; preserving unexpected files.",
                            tmp_path.display()
                        ),
                    ),
                ));
            }
            if let Some(tid) = tmp_id {
                let _ = clear_verified_owned_temp_dir_record(
                    env,
                    &rec.tx_id,
                    dir,
                    dir_guard.ntfs_id(),
                    &dir_name,
                    tid,
                );
            }
        }
    }

    // Round-11 H1 + Round-13 High 3: Clean ONLY the EXACT pre-registered `locator_temp_name`
    // (validated as `.wisp-tmp-<24hex>.tmp`) when its handle-bound bytes match a complete or
    // truncated prefix of `expected_locator_json`! NEVER scan arbitrary `.wisp-tmp-*.tmp` files!
    if let (Some(tmp_name), Some(expected_locator_json)) = (
        rec.locator_temp_name.as_deref(),
        rec.expected_locator_json.as_deref(),
    ) && is_wisp_atomic_tmp_filename(tmp_name)
    {
        let p = dir.join(tmp_name);
        match remove_file_if_prefix_matches_verified(&p, expected_locator_json.as_bytes()) {
            Ok(
                VerifiedDeleteOutcome::Removed
                | VerifiedDeleteOutcome::Missing
                | VerifiedDeleteOutcome::PreservedDifferent,
            ) => {}
            Err(e) if e.reason == ExitReason::FilesystemFailed => {
                return Err((RecoveryLoadErrorKind::TransientOrProtectedAccess, e));
            }
            Err(_) => {}
        }
    }

    // If gen-1 `Preparing` evidence was persisted before an abrupt pre-locator exit, verify it is
    // strictly untouched `Preparing` evidence for this exact dir before retiring it.
    if let Ok(ev_path) = tx_evidence_path_in_env(env, &rec.tx_id)
        && matches!(probe_win32_attributes(&ev_path), Ok(PathProbe::Present(_)))
        && let Ok(ev_raw) = read_private_file_verified(&ev_path, MAX_EVIDENCE_BYTES)
        && let Ok(ev) = serde_json::from_slice::<TxEvidence>(&ev_raw)
        && ev.tx_id == rec.tx_id
        && ev.target_dir_ntfs_id == dir_guard.ntfs_id()
        && ev.phase == TxPhase::Preparing
        && !ev.committed
        && !ev.hkcu_mutated
        && ev.backed_up_digests.is_empty()
        && ev.planned_add_digests.is_empty()
        && ev.retired_exe.is_none()
    {
        let _ = remove_file_if_exists_with_retry(&ev_path);
    }

    remove_file_if_exists_with_retry(&intent_path)
        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
    drop(dir_guard);
    if rec.created_install_dir {
        let _ = remove_dir_if_empty_safe(dir);
    }
    Ok(Some(RecoveryOutcome::RolledBack {
        tx_id: rec.tx_id,
        restored_files: 0,
        removed_added_files: 0,
        hkcu_restored: false,
    }))
}

/// Verify serialized evidence fits strictly within `MAX_EVIDENCE_BYTES` BEFORE replacing the last
/// readable generation on disk (`B3`).
pub(crate) fn check_evidence_within_cap(evidence: &TxEvidence) -> Result<Vec<u8>, InstallError> {
    let bytes = serde_json::to_vec_pretty(evidence).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing protected transaction evidence: {e}"),
        )
    })?;
    if bytes.len() as u64 > MAX_EVIDENCE_BYTES {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Serialized protected transaction evidence ({} bytes) exceeds maximum recovery cap ({MAX_EVIDENCE_BYTES} bytes).",
                bytes.len()
            ),
        ));
    }
    Ok(bytes)
}

pub(crate) fn persist_tx_evidence(
    env: &dyn OsIntegrationEnv,
    evidence: &mut TxEvidence,
) -> Result<PathBuf, InstallError> {
    let dir = tx_evidence_dir_in_env(env);
    create_private_dir(&dir, false)?;
    let path = tx_evidence_path_in_env(env, &evidence.tx_id)?;
    let prev_gen = evidence.generation;
    evidence.generation = evidence.generation.saturating_add(1);
    let bytes = match check_evidence_within_cap(evidence) {
        Ok(b) => b,
        Err(e) => {
            evidence.generation = prev_gen;
            return Err(e);
        }
    };
    if let Err(e) = write_private_file_atomic(&path, &bytes) {
        evidence.generation = prev_gen;
        return Err(e);
    }
    Ok(path)
}

/// Closed, strictly validated transaction inventory built from immutable `TxLocator` + handle-ACL-
/// verified `TxEvidence` BEFORE touching any filesystem path (`B1`, `B2`, `B3`, Finding 6).
///
/// Rollback and committed cleanup execute EXCLUSIVELY against these validated fields!
#[derive(Clone, Debug)]
pub struct ValidatedTransaction {
    pub locator: TxLocator,
    pub evidence: TxEvidence,
    pub evidence_path: PathBuf,
    pub target_dir: PathBuf,
    pub stage_dir: PathBuf,
    pub backup_dir: PathBuf,
    pub locator_path: PathBuf,
    pub validated_backups: Vec<BackedUpFileRecord>,
    pub validated_planned_adds: Vec<InstalledFileRecord>,
    pub validated_legacy_inno_files: Vec<BackedUpFileRecord>,
    pub validated_retired_exe: Option<RetiredExeRecord>,
}

fn is_valid_journal_filename(name: &str, allow_legacy_inno: bool) -> bool {
    if name.is_empty() || name.contains(['\\', '/', ':', '\0']) || name == "." || name == ".." {
        return false;
    }
    if ALLOWED_PAYLOAD_FILES
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(name))
        || name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME)
    {
        return true;
    }
    allow_legacy_inno
        && (name.eq_ignore_ascii_case("unins000.exe") || name.eq_ignore_ascii_case("unins000.dat"))
}

/// Second discoverable, transaction-bound unresolved-quarantine indicator persisted directly
/// inside `<target_dir>\.wisp-repair-active.json` BEFORE removing a predecessor locator
/// (`Round-11 B2`): ensures losing `active-<dir_key>.json` alone NEVER admits mixed-version
/// startup and reconciles cleanly against permanent `<maintenance_root>\quarantine\manifest-<q_id>.json`!
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct DirQuarantineSentinel {
    schema_version: u32,
    quarantine_id: String,
    target_dir: String,
    target_dir_ntfs_id: NtfsObjectId,
    #[serde(default)]
    corroborated_tx_id: Option<String>,
    created_at_utc: String,
}

fn dir_quarantine_sentinel_path(target_dir: &Path) -> PathBuf {
    target_dir.join(REPAIR_QUARANTINE_SENTINEL_FILENAME)
}

fn write_and_verify_dir_sentinel(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
    manifest: &QuarantineManifest,
) -> Result<PathBuf, InstallError> {
    let sentinel_path = dir_quarantine_sentinel_path(target_dir);
    let sentinel = DirQuarantineSentinel {
        schema_version: 1,
        quarantine_id: manifest.quarantine_id.clone(),
        target_dir: target_dir.to_string_lossy().into_owned(),
        target_dir_ntfs_id: manifest.target_dir_ntfs_id,
        corroborated_tx_id: manifest.corroborated_tx_id.clone(),
        created_at_utc: manifest.created_at_utc.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&sentinel).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing directory quarantine sentinel: {e}"),
        )
    })?;
    let expected_sha = sha256_hex_bytes(&bytes);
    write_tracked_target_dir_file_atomic(
        env,
        target_dir,
        manifest.target_dir_ntfs_id,
        REPAIR_QUARANTINE_SENTINEL_FILENAME,
        None,
        &bytes,
    )?;
    let readback =
        read_regular_file_capped(&sentinel_path, (bytes.len() as u64).saturating_add(1))?;
    let actual_sha = sha256_hex_bytes(&readback);
    if readback.len() != bytes.len()
        || !constant_time_eq(actual_sha.as_bytes(), expected_sha.as_bytes())
    {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Directory quarantine sentinel readback verification failed for '{}'.",
                sentinel_path.display()
            ),
        ));
    }
    Ok(sentinel_path)
}

fn read_and_validate_dir_sentinel(
    dir: &Path,
    actual_dir_id: NtfsObjectId,
) -> Result<Option<DirQuarantineSentinel>, InstallError> {
    let sentinel_path = dir_quarantine_sentinel_path(dir);
    if matches!(probe_win32_attributes(&sentinel_path)?, PathProbe::Missing) {
        return Ok(None);
    }
    let raw =
        read_regular_file_capped(&sentinel_path, MAX_QUARANTINE_MANIFEST_BYTES).map_err(|e| {
            InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Unable to read directory quarantine sentinel '{}': {e}",
                    sentinel_path.display()
                ),
            )
        })?;
    let sentinel: DirQuarantineSentinel = serde_json::from_slice(&raw).map_err(|e| {
        InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Corrupt directory quarantine sentinel '{}': {e}",
                sentinel_path.display()
            ),
        )
    })?;
    if sentinel.schema_version != 1 {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Unsupported directory quarantine sentinel schema version {} in '{}'.",
                sentinel.schema_version,
                sentinel_path.display()
            ),
        ));
    }
    if validate_tx_id(&sentinel.quarantine_id).is_err() {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Directory quarantine sentinel '{}' has invalid quarantine_id.",
                sentinel_path.display()
            ),
        ));
    }
    if !paths_equal_case_insensitive(Path::new(&sentinel.target_dir), dir)
        || sentinel.target_dir_ntfs_id != actual_dir_id
    {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Directory quarantine sentinel '{}' disagrees with target directory identity.",
                sentinel_path.display()
            ),
        ));
    }
    Ok(Some(sentinel))
}

/// Active per-directory quarantine marker persisted in ACL-hardened
/// `<maintenance_root>\quarantine\active-<dir_key>.json` across the window between unlinking a
/// corrupt locator and durably writing the replacement transaction locator (`B1`).
fn active_quarantine_marker_path(env: &dyn OsIntegrationEnv, target_dir: &Path) -> PathBuf {
    let key = &sha256_hex_bytes(normalize_win_path_key(target_dir).as_bytes())[..24];
    env.maintenance_root()
        .join("quarantine")
        .join(format!("active-{key}.json"))
}

fn validate_quarantine_manifest_for_dir(
    manifest: &QuarantineManifest,
    label_path: &Path,
    dir: &Path,
    actual_id: NtfsObjectId,
) -> Result<(), InstallError> {
    // Round-10 B4: ANY present active quarantine marker with an unsupported schema version,
    // malformed quarantine_id, or mismatched directory path/NTFS identity MUST fail closed as
    // `RecoveryRequired` (NEVER return `Ok(None)` -> `NothingToRecover` over a mixed install)!
    if manifest.schema_version != 1 {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Unsupported active repair quarantine marker schema version {} in '{}'.",
                manifest.schema_version,
                label_path.display()
            ),
        ));
    }
    if validate_tx_id(&manifest.quarantine_id).is_err() {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Active repair quarantine marker '{}' has invalid quarantine_id.",
                label_path.display()
            ),
        ));
    }
    if !paths_equal_case_insensitive(&manifest.target_dir, dir) {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Active repair quarantine marker '{}' target_dir disagrees with '{}'.",
                label_path.display(),
                dir.display()
            ),
        ));
    }
    if manifest.target_dir_ntfs_id != actual_id {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Active repair quarantine marker '{}' directory NTFS identity disagrees with '{}'.",
                label_path.display(),
                dir.display()
            ),
        ));
    }
    Ok(())
}

fn load_active_quarantine_for_dir(
    env: &dyn OsIntegrationEnv,
    dir: &Path,
) -> Result<Option<(PathBuf, QuarantineManifest)>, InstallError> {
    let marker_path = active_quarantine_marker_path(env, dir);
    let sentinel_path = dir_quarantine_sentinel_path(dir);
    let has_active_marker = matches!(probe_win32_attributes(&marker_path)?, PathProbe::Present(_));
    let has_dir_sentinel = matches!(
        probe_win32_attributes(&sentinel_path)?,
        PathProbe::Present(_)
    );
    if !has_active_marker && !has_dir_sentinel {
        return Ok(None);
    }

    let Some(actual_id) = query_ntfs_object_id(dir) else {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Unable to verify installation directory NTFS identity against active repair quarantine state for '{}'.",
                dir.display()
            ),
        ));
    };

    if has_active_marker {
        let raw = read_private_file_verified(&marker_path, MAX_QUARANTINE_MANIFEST_BYTES)?;
        let manifest: QuarantineManifest = serde_json::from_slice(&raw).map_err(|e| {
            InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Corrupt active repair quarantine marker '{}': {e}",
                    marker_path.display()
                ),
            )
        })?;
        validate_quarantine_manifest_for_dir(&manifest, &marker_path, dir, actual_id)?;
        if manifest.completed {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Active repair quarantine marker '{}' is unexpectedly marked completed.",
                    marker_path.display()
                ),
            ));
        }
        if has_dir_sentinel {
            let sentinel = read_and_validate_dir_sentinel(dir, actual_id)?.ok_or_else(|| {
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Directory quarantine sentinel disappeared during validation.",
                )
            })?;
            if sentinel.quarantine_id != manifest.quarantine_id {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Directory quarantine sentinel '{}' disagrees with active marker '{}'.",
                        sentinel.quarantine_id, manifest.quarantine_id
                    ),
                ));
            }
        }
        return Ok(Some((marker_path, manifest)));
    }

    // Round-11 B2: `active-<dir_key>.json` is absent, but `<dir>\.wisp-repair-active.json` is
    // present! Reconcile it strictly against permanent `manifest-<quarantine_id>.json` using
    // directory NTFS identity so losing `active-<dir_key>.json` NEVER permits mixed startup!
    let sentinel = read_and_validate_dir_sentinel(dir, actual_id)?.ok_or_else(|| {
        InstallError::new(
            ExitReason::RecoveryRequired,
            "Directory quarantine sentinel disappeared during validation.",
        )
    })?;
    let perm_manifest_path = env
        .maintenance_root()
        .join("quarantine")
        .join(format!("manifest-{}.json", sentinel.quarantine_id));
    if matches!(
        probe_win32_attributes(&perm_manifest_path)?,
        PathProbe::Missing
    ) {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Unresolved directory quarantine sentinel '{}' has no matching permanent quarantine manifest; refusing startup.",
                sentinel.quarantine_id
            ),
        ));
    }
    let perm_raw = read_private_file_verified(&perm_manifest_path, MAX_QUARANTINE_MANIFEST_BYTES)?;
    let perm_manifest: QuarantineManifest = serde_json::from_slice(&perm_raw).map_err(|e| {
        InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Permanent quarantine manifest '{}' is corrupt: {e}",
                perm_manifest_path.display()
            ),
        )
    })?;
    validate_quarantine_manifest_for_dir(&perm_manifest, &perm_manifest_path, dir, actual_id)?;
    if perm_manifest.quarantine_id != sentinel.quarantine_id {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            "Permanent quarantine manifest disagrees with directory quarantine sentinel.",
        ));
    }
    if perm_manifest.completed {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Stale directory quarantine sentinel '{}' points to an already-completed quarantine manifest.",
                sentinel.quarantine_id
            ),
        ));
    }
    Ok(Some((marker_path, perm_manifest)))
}

/// Lightweight locator + dual active-repair-quarantine presence probe that does NOT reject healthy
/// portable directories located in shared folders like Downloads or Desktop (`H24`, `B1`, `Round-11 B2`).
pub fn probe_has_tx_journal(dir: &Path) -> Result<bool, InstallError> {
    probe_has_tx_journal_in_env(dir, &RealWindowsEnv)
}

pub fn probe_has_tx_journal_in_env(
    dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<bool, InstallError> {
    if matches!(
        probe_win32_attributes(&dir.join(TX_JOURNAL_FILENAME))?,
        PathProbe::Present(_)
    ) {
        return Ok(true);
    }
    if matches!(
        probe_win32_attributes(&dir_quarantine_sentinel_path(dir))?,
        PathProbe::Present(_)
    ) {
        return Ok(true);
    }
    let active_q = active_quarantine_marker_path(env, dir);
    Ok(matches!(
        probe_win32_attributes(&active_q)?,
        PathProbe::Present(_)
    ))
}

impl ValidatedTransaction {
    /// Load and strictly corroborate `<target_dir>\.wisp-tx-journal.json` against its protected
    /// `TxEvidence` record WITHOUT mutating anything (`B1`, `B3`, `M1`, Finding 6).
    ///
    /// Classifies errors into `CorruptOrMissingEvidence` vs `TransientOrProtectedAccess` so
    /// transient sharing locks, ACL failures, and I/O errors NEVER trigger `--repair` quarantine!
    pub fn load_with_evidence_classified(
        target_dir: &Path,
        env: &dyn OsIntegrationEnv,
    ) -> Result<Option<Self>, (RecoveryLoadErrorKind, InstallError)> {
        let dir = validate_install_dir_path(target_dir)
            .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
        let locator_path = dir.join(TX_JOURNAL_FILENAME);
        if matches!(
            probe_win32_attributes(&locator_path)
                .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?,
            PathProbe::Missing
        ) {
            return Ok(None);
        }
        let actual_dir_id = query_ntfs_object_id(&dir).ok_or_else(|| {
            (
                RecoveryLoadErrorKind::TransientOrProtectedAccess,
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Unable to query NTFS identity of installation directory during recovery.",
                ),
            )
        })?;

        let raw_bytes =
            read_regular_file_capped(&locator_path, MAX_LOCATOR_BYTES).map_err(|e| {
                (
                    RecoveryLoadErrorKind::TransientOrProtectedAccess,
                    InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Failed reading interrupted transaction locator '{}': {e}",
                            locator_path.display()
                        ),
                    ),
                )
            })?;
        let locator: TxLocator = serde_json::from_slice(&raw_bytes).map_err(|e| {
            (
                RecoveryLoadErrorKind::CorruptOrMissingEvidence,
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Corrupt transaction locator '{}': {e}",
                        locator_path.display()
                    ),
                ),
            )
        })?;

        let tx_id = validate_tx_id(&locator.tx_id)
            .map_err(|e| (RecoveryLoadErrorKind::CorruptOrMissingEvidence, e))?;
        let evidence_path = tx_evidence_path_in_env(env, tx_id)
            .map_err(|e| (RecoveryLoadErrorKind::CorruptOrMissingEvidence, e))?;
        if matches!(
            probe_win32_attributes(&evidence_path)
                .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?,
            PathProbe::Missing
        ) {
            return Err((
                RecoveryLoadErrorKind::CorruptOrMissingEvidence,
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Interrupted transaction locator (tx={tx_id}) has no matching protected transaction evidence; refusing uncorroborated recovery."
                    ),
                ),
            ));
        }

        // Open, verify owner (`TokenUser`) + closed-set protected DACL ON THE OPEN HANDLE, and
        // read bounded bytes in a single zero-TOCTOU operation (`B1`, Finding 6 & 11)!
        // ANY sharing, lock, ACL, or I/O error here is `TransientOrProtectedAccess` -> NEVER quarantine!
        let ev_bytes =
            read_private_file_verified(&evidence_path, MAX_EVIDENCE_BYTES).map_err(|e| {
                (
                    RecoveryLoadErrorKind::TransientOrProtectedAccess,
                    InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Protected transaction evidence '{}' failed ACL or read verification: {e}",
                            evidence_path.display()
                        ),
                    ),
                )
            })?;
        let evidence: TxEvidence = serde_json::from_slice(&ev_bytes).map_err(|e| {
            (
                RecoveryLoadErrorKind::CorruptOrMissingEvidence,
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Corrupt protected transaction evidence '{}': {e}",
                        evidence_path.display()
                    ),
                ),
            )
        })?;

        Self::validate_corroborated_internal(
            dir,
            actual_dir_id,
            locator,
            evidence,
            evidence_path,
            env,
            false,
        )
        .map(Some)
    }

    /// Internal loader used strictly by explicit `--repair` reconciliation AFTER verifying
    /// positive Wisp ownership (`has_valid_receipt || native_match || legacy_match`) so post-backup
    /// live-receipt divergence on a committed tx (`Round-11 H3`) or stale `rollback_completed`
    /// checkpoint (`Round-11 H5`) can be safely archived and repaired!
    fn load_for_repair_reconciliation(
        target_dir: &Path,
        env: &dyn OsIntegrationEnv,
    ) -> Result<Option<Self>, InstallError> {
        let dir = validate_install_dir_path(target_dir)?;
        let locator_path = dir.join(TX_JOURNAL_FILENAME);
        if matches!(probe_win32_attributes(&locator_path)?, PathProbe::Missing) {
            return Ok(None);
        }
        let actual_dir_id = query_ntfs_object_id(&dir).ok_or_else(|| {
            InstallError::new(
                ExitReason::RecoveryRequired,
                "Unable to query NTFS identity of installation directory during repair reconciliation.",
            )
        })?;
        let raw_bytes = read_regular_file_capped(&locator_path, MAX_LOCATOR_BYTES)?;
        let locator: TxLocator = serde_json::from_slice(&raw_bytes).map_err(|e| {
            InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Corrupt transaction locator '{}': {e}",
                    locator_path.display()
                ),
            )
        })?;
        let tx_id = validate_tx_id(&locator.tx_id)?;
        let evidence_path = tx_evidence_path_in_env(env, tx_id)?;
        let ev_bytes = read_private_file_verified(&evidence_path, MAX_EVIDENCE_BYTES)?;
        let evidence: TxEvidence = serde_json::from_slice(&ev_bytes).map_err(|e| {
            InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Corrupt protected transaction evidence '{}': {e}",
                    evidence_path.display()
                ),
            )
        })?;
        Self::validate_corroborated_internal(
            dir,
            actual_dir_id,
            locator,
            evidence,
            evidence_path,
            env,
            true,
        )
        .map(Some)
        .map_err(|(_, e)| e)
    }

    pub fn load_with_evidence(
        target_dir: &Path,
        env: &dyn OsIntegrationEnv,
    ) -> Result<Option<Self>, InstallError> {
        Self::load_with_evidence_classified(target_dir, env).map_err(|(_, e)| e)
    }

    /// Build a closed, operation- and phase-specific validated inventory directly from
    /// `locator` + `evidence` so recovery NEVER executes any unvalidated path (`B1`, `B2`, `B3`, `M1`, Finding 6).
    pub fn validate_corroborated(
        dir: PathBuf,
        actual_dir_id: NtfsObjectId,
        locator: TxLocator,
        evidence: TxEvidence,
        evidence_path: PathBuf,
        env: &dyn OsIntegrationEnv,
    ) -> Result<Self, InstallError> {
        Self::validate_corroborated_internal(
            dir,
            actual_dir_id,
            locator,
            evidence,
            evidence_path,
            env,
            false,
        )
        .map_err(|(_, e)| e)
    }

    #[allow(clippy::too_many_lines)]
    fn validate_corroborated_internal(
        dir: PathBuf,
        actual_dir_id: NtfsObjectId,
        locator: TxLocator,
        evidence: TxEvidence,
        evidence_path: PathBuf,
        env: &dyn OsIntegrationEnv,
        allow_post_backup_live_receipt_divergence: bool,
    ) -> Result<Self, (RecoveryLoadErrorKind, InstallError)> {
        let (
            stage_dir,
            backup_dir,
            locator_path,
            seen_baks,
            planned_set,
            validated_backups,
            validated_planned_adds,
            validated_legacy_inno_files,
            validated_retired_exe,
        ) = (|| -> Result<_, InstallError> {
        if locator.schema_version != 3 || !matches!(evidence.schema_version, 2..=4) {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Unsupported locator/evidence schema versions ({}/{}).",
                    locator.schema_version, evidence.schema_version
                ),
            ));
        }
        let strict_v3 = evidence.schema_version >= 3;
        let strict_v4 = evidence.schema_version >= 4;
        if evidence.committed && evidence.rollback_completed {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Protected transaction evidence cannot set both committed=true and rollback_completed=true.",
            ));
        }
        if evidence.generation == 0 {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Protected transaction evidence must have a non-zero generation counter.",
            ));
        }
        let tx_id = validate_tx_id(&locator.tx_id)?;
        if evidence.tx_id != tx_id
            || evidence.operation != locator.operation
            || evidence.expected_install_id != locator.expected_install_id
            || evidence.started_at_utc != locator.started_at_utc
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Transaction locator disagrees with protected transaction evidence.",
            ));
        }
        if !paths_equal_case_insensitive(Path::new(&locator.target_dir), &dir)
            || !paths_equal_case_insensitive(Path::new(&evidence.target_dir), &dir)
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Transaction locator or evidence target_dir disagrees with installation directory.",
            ));
        }
        // Unconditional directory NTFS identity corroboration (Finding 6).
        if locator.target_dir_ntfs_id != actual_dir_id
            || evidence.target_dir_ntfs_id != actual_dir_id
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Installation directory NTFS identity does not match protected transaction evidence.",
            ));
        }
        if (evidence.phase == TxPhase::Committed) != evidence.committed {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Protected transaction evidence has inconsistent commit phase.",
            ));
        }

        // Strict legal phase invariants with explicit schema-v2 -> v3 compatibility (`M1`, High #2 & #3):
        // - `schema_version == 3`: full writer-aligned transitions across ALL operations
        //   (`Preparing -> Replacing -> Integrating -> Committed`) with strict correlation of
        //   `hkcu_mutated`, `hkcu_mutations`, and `post_commit_shortcuts`.
        // - `schema_version == 2`: preserves backwards recovery for earlier v2 Uninstall records
        //   that kept `phase == Replacing` with `RemoveOwned` / `hkcu_mutated`, while still
        //   validating `hkcu_mutations` and rejecting contradictory states.
        let hkcu_plan_present = evidence.hkcu_mutations.has_authoritative_plan();
        if hkcu_plan_present && !evidence.hkcu_mutated {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Protected transaction evidence carries an HKCU mutation plan while hkcu_mutated=false.",
            ));
        }
        match evidence.phase {
            TxPhase::Preparing => {
                if evidence.hkcu_mutated
                    || hkcu_plan_present
                    || !evidence.backed_up_digests.is_empty()
                    || !evidence.planned_add_digests.is_empty()
                    || (evidence.operation == TxOperation::Uninstall
                        && !evidence.staged_digests.is_empty())
                    || evidence.retired_exe.is_some()
                    || evidence.post_commit_shortcuts != PostCommitShortcuts::None
                {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Protected transaction evidence in Preparing phase illegally carries replacement or integration state.",
                    ));
                }
            }
            TxPhase::Replacing => {
                let legacy_v2_uninstall =
                    !strict_v3 && evidence.operation == TxOperation::Uninstall;
                if !legacy_v2_uninstall {
                    if evidence.hkcu_mutated || hkcu_plan_present {
                        return Err(InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Protected transaction evidence in Replacing phase illegally carries HKCU mutation state.",
                        ));
                    }
                    if evidence.post_commit_shortcuts != PostCommitShortcuts::None {
                        return Err(InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Transaction evidence in Replacing phase must not carry post-commit shortcut intent.",
                        ));
                    }
                } else if matches!(
                    evidence.post_commit_shortcuts,
                    PostCommitShortcuts::SyncInstall { .. }
                ) {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Uninstall transaction evidence must not carry SyncInstall shortcut intent.",
                    ));
                } else if evidence.hkcu_mutated
                    && evidence.post_commit_shortcuts != PostCommitShortcuts::RemoveOwned
                {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Legacy v2 uninstall evidence with hkcu_mutated=true must carry RemoveOwned shortcut intent.",
                    ));
                }
            }
            TxPhase::Integrating => {
                // Portable updates never enter `Integrating`; non-portable updates carry either
                // `expected_install_id` or `is_legacy_inno_migration`.
                if strict_v3
                    && evidence.operation == TxOperation::Update
                    && evidence.expected_install_id.is_none()
                    && !evidence.is_legacy_inno_migration
                {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Portable update evidence must not enter Integrating phase without native or legacy identity.",
                    ));
                }
                if evidence.hkcu_mutated {
                    if strict_v3 && !evidence.hkcu_mutations.recorded {
                        return Err(InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Schema-v3 evidence in Integrating phase with hkcu_mutated=true must record an explicit HkcuMutationPlan.",
                        ));
                    }
                    match evidence.operation {
                        TxOperation::Uninstall => {
                            if evidence.post_commit_shortcuts != PostCommitShortcuts::RemoveOwned {
                                return Err(InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    "Uninstall Integrating evidence with hkcu_mutated=true must carry RemoveOwned shortcut intent.",
                                ));
                            }
                        }
                        TxOperation::Install | TxOperation::Update | TxOperation::Repair => {
                            if !matches!(
                                evidence.post_commit_shortcuts,
                                PostCommitShortcuts::SyncInstall { .. }
                            ) {
                                return Err(InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    "Native Integrating evidence with hkcu_mutated=true must carry SyncInstall shortcut intent.",
                                ));
                            }
                        }
                    }
                } else if evidence.post_commit_shortcuts != PostCommitShortcuts::None {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Integrating evidence with hkcu_mutated=false must not carry post-commit shortcut intent.",
                    ));
                }
            }
            TxPhase::Committed => match evidence.operation {
                TxOperation::Uninstall => {
                    if !evidence.hkcu_mutated
                        || (strict_v3 && !evidence.hkcu_mutations.recorded)
                        || evidence.post_commit_shortcuts != PostCommitShortcuts::RemoveOwned
                    {
                        return Err(InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Committed uninstall evidence is missing required HKCU mutation or RemoveOwned shortcut obligation.",
                        ));
                    }
                }
                TxOperation::Install | TxOperation::Repair => {
                    if !evidence.hkcu_mutated
                        || (strict_v3 && !evidence.hkcu_mutations.recorded)
                        || !matches!(
                            evidence.post_commit_shortcuts,
                            PostCommitShortcuts::SyncInstall { .. }
                        )
                    {
                        return Err(InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Committed native install/repair evidence is missing required HKCU mutation or SyncInstall shortcut obligation.",
                        ));
                    }
                }
                TxOperation::Update => {
                    if strict_v3
                        && evidence.expected_install_id.is_none()
                        && !evidence.is_legacy_inno_migration
                    {
                        if evidence.hkcu_mutated
                            || hkcu_plan_present
                            || evidence.post_commit_shortcuts != PostCommitShortcuts::None
                        {
                            return Err(InstallError::new(
                                ExitReason::RecoveryRequired,
                                "Committed portable update evidence must not carry HKCU mutation or shortcut obligations.",
                            ));
                        }
                    } else {
                        let is_native_update = evidence.expected_install_id.is_some()
                            || evidence.hkcu_mutated
                            || hkcu_plan_present
                            || evidence.is_legacy_inno_migration
                            || evidence.post_commit_shortcuts != PostCommitShortcuts::None;
                        if is_native_update
                            && (!evidence.hkcu_mutated
                                || (strict_v3 && !evidence.hkcu_mutations.recorded)
                                || !matches!(
                                    evidence.post_commit_shortcuts,
                                    PostCommitShortcuts::SyncInstall { .. }
                                ))
                        {
                            return Err(InstallError::new(
                                ExitReason::RecoveryRequired,
                                "Committed native update evidence has inconsistent HKCU mutation or SyncInstall shortcut obligation.",
                            ));
                        }
                    }
                }
            },
        }

        // Validate any recorded HKCU mutation plan against our closed Wisp subkey/value/path
        // allowlist strictly BEFORE allowing recovery or rollback to touch the registry (`M1`, `H6`).
        if hkcu_plan_present {
            validate_hkcu_mutation_plan(
                &evidence.hkcu_mutations,
                &dir,
                evidence.operation == TxOperation::Uninstall,
            )
            .map_err(|e| {
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Protected transaction evidence contains invalid HKCU mutation plan: {}",
                        e.message
                    ),
                )
            })?;
        }

        // Validate `supersedes_quarantine_id` & `predecessor_cleanup_dirs` (`Round-8 B1`, `Round-9 Medium #1`):
        if let Some(ref q_id) = evidence.supersedes_quarantine_id {
            if evidence.operation != TxOperation::Repair {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Non-repair transaction evidence must not carry supersedes_quarantine_id.",
                ));
            }
            validate_tx_id(q_id).map_err(|_| {
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Transaction evidence contains malformed supersedes_quarantine_id.",
                )
            })?;
        } else if !evidence.predecessor_cleanup_dirs.is_empty()
            || !evidence.predecessor_cleanup_digests.is_empty()
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Transaction evidence carries predecessor cleanup obligations without supersedes_quarantine_id.",
            ));
        }
        for pdir in &evidence.predecessor_cleanup_dirs {
            let valid_name = pdir
                .dir_name
                .strip_prefix(".wisp-stage-")
                .or_else(|| pdir.dir_name.strip_prefix(".wisp-bak-"))
                .is_some_and(|rest| validate_tx_id(rest).is_ok());
            if !valid_name {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence carries invalid predecessor temp dir '{}'.",
                        pdir.dir_name
                    ),
                ));
            }
        }

        // Validate `committed_install_id` / `committed_receipt_sha256` (`Round-8 Medium #1`).
        if let Some(ref cid) = evidence.committed_install_id
            && cid.trim().is_empty()
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Transaction evidence contains empty committed_install_id.",
            ));
        }
        if let Some(ref csha) = evidence.committed_receipt_sha256
            && !is_lower_sha256_hex(csha)
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Transaction evidence contains malformed committed_receipt_sha256.",
            ));
        }

        // Strict operation- and phase-specific schema invariants (`M1`).
        match evidence.operation {
            TxOperation::Install | TxOperation::Update | TxOperation::Repair => {
                let Some(ref v) = evidence.target_version else {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Non-uninstall transaction evidence is missing target_version.",
                    ));
                };
                validate_release_version(v).map_err(|_| {
                    InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!("Transaction evidence contains invalid target_version '{v}'."),
                    )
                })?;
                if matches!(
                    evidence.post_commit_shortcuts,
                    PostCommitShortcuts::RemoveOwned
                ) {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Non-uninstall transaction evidence must not carry RemoveOwned shortcut intent.",
                    ));
                }
                if (evidence.pending_legacy_inno_cleanup
                    || !evidence.expected_legacy_inno_files.is_empty())
                    && !evidence.is_legacy_inno_migration
                {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Legacy Inno cleanup intent requires is_legacy_inno_migration=true.",
                    ));
                }
            }
            TxOperation::Uninstall => {
                if evidence.target_version.is_some() {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Uninstall transaction evidence must not contain target_version.",
                    ));
                }
                if evidence.created_install_dir {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Uninstall transaction evidence must not set created_install_dir.",
                    ));
                }
                if !evidence.planned_add_digests.is_empty() {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Uninstall transaction evidence must not contain planned_add_digests.",
                    ));
                }
                if !evidence.staged_digests.is_empty() {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Uninstall transaction evidence must not contain staged_digests.",
                    ));
                }
                if !evidence.expected_legacy_inno_files.is_empty() {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Uninstall transaction evidence must not contain expected_legacy_inno_files.",
                    ));
                }
                if evidence.pending_legacy_inno_cleanup && !evidence.is_legacy_inno_migration {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Uninstall legacy Inno cleanup requires is_legacy_inno_migration=true.",
                    ));
                }
                if matches!(
                    evidence.post_commit_shortcuts,
                    PostCommitShortcuts::SyncInstall { .. }
                ) {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Uninstall transaction evidence must not carry SyncInstall shortcut intent.",
                    ));
                }
            }
        }

        let allow_legacy =
            evidence.is_legacy_inno_migration || evidence.operation == TxOperation::Uninstall;
        let stage_dir = dir.join(format!(".wisp-stage-{tx_id}"));
        let backup_dir = dir.join(format!(".wisp-bak-{tx_id}"));
        let locator_path = dir.join(TX_JOURNAL_FILENAME);

        let mut planned_set = HashSet::new();
        let mut validated_planned_adds = Vec::with_capacity(evidence.planned_add_digests.len());
        for rec in &evidence.planned_add_digests {
            if !is_valid_journal_filename(&rec.name, false) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence contains disallowed planned_add '{}'.",
                        rec.name
                    ),
                ));
            }
            let key = rec.name.to_ascii_lowercase();
            if !planned_set.insert(key) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence contains duplicate planned_add '{}'.",
                        rec.name
                    ),
                ));
            }
            let zero_non_exe_ok = rec.size_bytes == 0
                && !rec.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME)
                && !rec.name.eq_ignore_ascii_case(MAINTENANCE_EXE_NAME)
                && rec.sha256 == crate::manifest::EMPTY_SHA256_HEX;
            if !is_lower_sha256_hex(&rec.sha256) || (rec.size_bytes == 0 && !zero_non_exe_ok) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence planned_add '{}' has malformed digest or zero size.",
                        rec.name
                    ),
                ));
            }
            validated_planned_adds.push(rec.clone());
        }

        // Closed validation of `staged_digests` (`B3`: exact verified inventory of `.wisp-stage-<tx>`).
        let mut seen_staged = HashSet::new();
        for rec in &evidence.staged_digests {
            if !is_valid_journal_filename(&rec.name, false) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence contains disallowed staged_digest '{}'.",
                        rec.name
                    ),
                ));
            }
            if !seen_staged.insert(rec.name.to_ascii_lowercase()) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence contains duplicate staged_digest '{}'.",
                        rec.name
                    ),
                ));
            }
            let zero_non_exe_ok = rec.size_bytes == 0
                && !rec.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME)
                && !rec.name.eq_ignore_ascii_case(MAINTENANCE_EXE_NAME)
                && rec.sha256 == crate::manifest::EMPTY_SHA256_HEX;
            if !is_lower_sha256_hex(&rec.sha256) || (rec.size_bytes == 0 && !zero_non_exe_ok) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence staged_digest '{}' has malformed digest or zero size.",
                        rec.name
                    ),
                ));
            }
        }

        // Closed validation of `backed_up_digests` (`B3`: allow verified 0-byte original files whose
        // digest equals `EMPTY_SHA256_HEX`, while keeping non-empty files strictly checked!).
        let mut seen_baks = HashSet::new();
        let mut validated_backups = Vec::with_capacity(evidence.backed_up_digests.len());
        for rec in &evidence.backed_up_digests {
            if !is_valid_journal_filename(&rec.name, allow_legacy) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence contains disallowed backed-up filename '{}'.",
                        rec.name
                    ),
                ));
            }
            let key = rec.name.to_ascii_lowercase();
            if planned_set.contains(&key) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence lists '{}' in both planned_adds and backed_up_digests.",
                        rec.name
                    ),
                ));
            }
            if !seen_baks.insert(key) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence contains duplicate backup record '{}'.",
                        rec.name
                    ),
                ));
            }
            let valid_empty_original = rec.size_bytes == 0
                && constant_time_eq(rec.sha256.as_bytes(), EMPTY_SHA256_HEX.as_bytes());
            let valid_nonempty = rec.size_bytes > 0 && is_lower_sha256_hex(&rec.sha256);
            if !valid_empty_original && !valid_nonempty {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence backup record '{}' has malformed digest or inconsistent size.",
                        rec.name
                    ),
                ));
            }
            validated_backups.push(rec.clone());
        }

        // Closed validation of `expected_legacy_inno_files`.
        let mut seen_legacy = HashSet::new();
        let mut validated_legacy_inno_files =
            Vec::with_capacity(evidence.expected_legacy_inno_files.len());
        for rec in &evidence.expected_legacy_inno_files {
            if !rec.name.eq_ignore_ascii_case("unins000.exe")
                && !rec.name.eq_ignore_ascii_case("unins000.dat")
            {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence contains disallowed legacy Inno file '{}'.",
                        rec.name
                    ),
                ));
            }
            if !seen_legacy.insert(rec.name.to_ascii_lowercase()) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence contains duplicate legacy Inno record '{}'.",
                        rec.name
                    ),
                ));
            }
            if !is_lower_sha256_hex(&rec.sha256) || rec.size_bytes == 0 {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence legacy Inno record '{}' has invalid digest.",
                        rec.name
                    ),
                ));
            }
            validated_legacy_inno_files.push(rec.clone());
        }

        // Closed validation of `retired_exe` (`M1`: committed retirement MUST carry `ntfs_id`!).
        let validated_retired_exe = if let Some(ref ret) = evidence.retired_exe {
            if evidence.operation != TxOperation::Uninstall {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Non-uninstall transaction evidence must not contain retired_exe.",
                ));
            }
            let (expected_retired_path, _) = derive_retired_exe_path(env, &dir, tx_id)?;
            if !ret.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME)
                || !is_lower_sha256_hex(&ret.sha256)
                || ret.size_bytes == 0
                || !paths_equal_case_insensitive(&ret.retired_path, &expected_retired_path)
            {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Transaction evidence contains invalid or unowned retired_exe path.",
                ));
            }
            if evidence.committed && ret.ntfs_id.is_none() {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Committed silent-uninstall retirement is missing required NTFS file identity.",
                ));
            }
            Some(ret.clone())
        } else {
            None
        };

        // Full inventory validation of `post_commit_shortcuts` (`M1`, Finding 6).
        if let PostCommitShortcuts::SyncInstall {
            ref committed_files,
            ..
        } = evidence.post_commit_shortcuts
        {
            if committed_files.is_empty() {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Transaction evidence post_commit_shortcuts SyncInstall has empty file inventory.",
                ));
            }
            let mut seen_sc = HashSet::new();
            for rec in committed_files {
                let Some(canonical) = ALLOWED_PAYLOAD_FILES
                    .iter()
                    .copied()
                    .find(|allowed| allowed.eq_ignore_ascii_case(&rec.name))
                else {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Transaction evidence post_commit_shortcuts contains disallowed file '{}'.",
                            rec.name
                        ),
                    ));
                };
                if !seen_sc.insert(canonical.to_ascii_lowercase()) {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Transaction evidence post_commit_shortcuts contains duplicate file '{}'.",
                            rec.name
                        ),
                    ));
                }
                let zero_non_exe_ok = rec.size_bytes == 0
                    && !canonical.eq_ignore_ascii_case(PRIMARY_EXE_NAME)
                    && !canonical.eq_ignore_ascii_case(MAINTENANCE_EXE_NAME)
                    && rec.sha256 == crate::manifest::EMPTY_SHA256_HEX;
                if !is_lower_sha256_hex(&rec.sha256) || (rec.size_bytes == 0 && !zero_non_exe_ok) {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Transaction evidence post_commit_shortcuts record '{}' has invalid digest or zero size.",
                            rec.name
                        ),
                    ));
                }
            }
            for req in PAYLOAD_INVENTORY_V1.iter().filter(|e| e.required) {
                if !seen_sc.contains(&req.name.to_ascii_lowercase()) {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Transaction evidence post_commit_shortcuts is missing required file '{}'.",
                            req.name
                        ),
                    ));
                }
            }
        }

        // Disjointness invariant: a file can NEVER appear in both `backed_up_digests` AND
        // `planned_add_digests` (`Round-8 B2`).
        for bak_key in &seen_baks {
            if planned_set.contains(bak_key) {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Transaction evidence lists '{bak_key}' in both backed_up_digests and planned_add_digests."
                    ),
                ));
            }
        }

        // Schema-v3 completeness & correspondence invariants (`Round-8 B2`):
        // Prevents incomplete or partially corrupted evidence from ever producing a false-success
        // rollback that drops files or retains mixed versions!
        if strict_v3 {
            match evidence.operation {
                TxOperation::Install | TxOperation::Update | TxOperation::Repair => {
                    if evidence.staged_digests.is_empty() {
                        return Err(InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Schema-v3 payload transaction evidence is missing staged_digests inventory.",
                        ));
                    }
                    for req in PAYLOAD_INVENTORY_V1.iter().filter(|e| e.required) {
                        if !seen_staged.contains(&req.name.to_ascii_lowercase()) {
                            return Err(InstallError::new(
                                ExitReason::RecoveryRequired,
                                format!(
                                    "Schema-v3 payload transaction evidence staged_digests is missing required file '{}'.",
                                    req.name
                                ),
                            ));
                        }
                    }

                    match evidence.phase {
                        TxPhase::Preparing => {}
                        TxPhase::Replacing => {
                            if evidence.expected_install_id.is_some()
                                && !seen_baks
                                    .contains(&INSTALL_RECEIPT_FILENAME.to_ascii_lowercase())
                            {
                                return Err(InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    "Schema-v3 native Replacing evidence is missing required original receipt backup.",
                                ));
                            }
                            for s in &evidence.staged_digests {
                                let key = s.name.to_ascii_lowercase();
                                if !seen_baks.contains(&key) && !planned_set.contains(&key) {
                                    // Unprocessed staged file MUST still be present in `stage_dir`
                                    // while rollback has NOT yet completed (`Round-9 Blocker #1`)!
                                    if !evidence.rollback_completed {
                                        let st_path = stage_dir.join(&s.name);
                                        if !matches!(
                                            probe_win32_attributes(&st_path),
                                            Ok(PathProbe::Present(_))
                                        ) {
                                            return Err(InstallError::new(
                                                ExitReason::RecoveryRequired,
                                                format!(
                                                    "Incomplete schema-v3 Replacing evidence: staged file '{}' is absent from stage_dir and unaccounted for in backups or planned_adds.",
                                                    s.name
                                                ),
                                            ));
                                        }
                                    }
                                } else if let Some(pa) = validated_planned_adds
                                    .iter()
                                    .find(|p| p.name.eq_ignore_ascii_case(&s.name))
                                    && (pa.size_bytes != s.size_bytes
                                        || !constant_time_eq(
                                            pa.sha256.as_bytes(),
                                            s.sha256.as_bytes(),
                                        ))
                                {
                                    return Err(InstallError::new(
                                        ExitReason::RecoveryRequired,
                                        format!(
                                            "Schema-v3 planned_add '{}' disagrees with staged_digests.",
                                            s.name
                                        ),
                                    ));
                                }
                            }
                        }
                        TxPhase::Integrating | TxPhase::Committed => {
                            // Every staged payload file MUST be accounted for in EXACTLY ONE of
                            // `backed_up_digests` or `planned_add_digests`!
                            for s in &evidence.staged_digests {
                                let key = s.name.to_ascii_lowercase();
                                let in_bak = seen_baks.contains(&key);
                                let in_add = planned_set.contains(&key);
                                if !(in_bak ^ in_add) {
                                    return Err(InstallError::new(
                                        ExitReason::RecoveryRequired,
                                        format!(
                                            "Incomplete schema-v3 {:?} evidence: payload file '{}' is unaccounted for in rollback inventories.",
                                            evidence.phase, s.name
                                        ),
                                    ));
                                }
                                if in_add
                                    && let Some(pa) = validated_planned_adds
                                        .iter()
                                        .find(|p| p.name.eq_ignore_ascii_case(&s.name))
                                    && (pa.size_bytes != s.size_bytes
                                        || !constant_time_eq(
                                            pa.sha256.as_bytes(),
                                            s.sha256.as_bytes(),
                                        ))
                                {
                                    return Err(InstallError::new(
                                        ExitReason::RecoveryRequired,
                                        format!(
                                            "Schema-v3 planned_add '{}' disagrees with staged_digests.",
                                            s.name
                                        ),
                                    ));
                                }
                            }
                            if let PostCommitShortcuts::SyncInstall {
                                ref committed_files,
                                ..
                            } = evidence.post_commit_shortcuts
                            {
                                if committed_files.len() != evidence.staged_digests.len() {
                                    return Err(InstallError::new(
                                        ExitReason::RecoveryRequired,
                                        "Schema-v3 SyncInstall committed_files length disagrees with staged_digests.",
                                    ));
                                }
                                for s in &evidence.staged_digests {
                                    let matches_sc = committed_files.iter().any(|cf| {
                                        cf.name.eq_ignore_ascii_case(&s.name)
                                            && cf.size_bytes == s.size_bytes
                                            && constant_time_eq(
                                                cf.sha256.as_bytes(),
                                                s.sha256.as_bytes(),
                                            )
                                    });
                                    if !matches_sc {
                                        return Err(InstallError::new(
                                            ExitReason::RecoveryRequired,
                                            format!(
                                                "Schema-v3 SyncInstall committed_files is missing or disagrees on '{}'.",
                                                s.name
                                            ),
                                        ));
                                    }
                                }
                            }
                            let is_native_integrated = evidence.hkcu_mutated
                                || (evidence.phase == TxPhase::Committed
                                    && (evidence.operation != TxOperation::Update
                                        || evidence.expected_install_id.is_some()
                                        || evidence.is_legacy_inno_migration));
                            if evidence.expected_install_id.is_some()
                                && !seen_baks
                                    .contains(&INSTALL_RECEIPT_FILENAME.to_ascii_lowercase())
                            {
                                return Err(InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    "Incomplete schema-v3 native evidence: original install receipt is missing from backed_up_digests.",
                                ));
                            }
                            if is_native_integrated {
                                let r_key = INSTALL_RECEIPT_FILENAME.to_ascii_lowercase();
                                if !(seen_baks.contains(&r_key) ^ planned_set.contains(&r_key)) {
                                    return Err(InstallError::new(
                                        ExitReason::RecoveryRequired,
                                        "Incomplete schema-v3 native evidence: install receipt is unaccounted for in rollback inventories.",
                                    ));
                                }
                                // Schema-v4 requires committed receipt identity bindings; schema-v3
                                // (`c5e9759`) preceded these fields and remains recoverable (`Round-9 High #3`).
                                if strict_v4
                                    && (evidence.committed_install_id.is_none()
                                        || evidence.committed_receipt_sha256.is_none())
                                {
                                    return Err(InstallError::new(
                                        ExitReason::RecoveryRequired,
                                        "Schema-v4 native integrated/committed evidence is missing committed receipt identity binding.",
                                    ));
                                }
                            }
                        }
                    }
                }
                TxOperation::Uninstall => {
                    if strict_v4 {
                        if evidence.expected_uninstall_digests.is_empty() {
                            return Err(InstallError::new(
                                ExitReason::RecoveryRequired,
                                "Schema-v4 uninstall evidence is missing expected_uninstall_digests inventory.",
                            ));
                        }
                        let mut seen_exp_uninst = HashSet::new();
                        for exp in &evidence.expected_uninstall_digests {
                            if !is_valid_journal_filename(&exp.name, true) {
                                return Err(InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    format!(
                                        "Schema-v4 uninstall expected inventory contains disallowed file '{}'.",
                                        exp.name
                                    ),
                                ));
                            }
                            if !seen_exp_uninst.insert(exp.name.to_ascii_lowercase()) {
                                return Err(InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    format!(
                                        "Schema-v4 uninstall expected inventory contains duplicate file '{}'.",
                                        exp.name
                                    ),
                                ));
                            }
                            let zero_non_exe_ok = exp.size_bytes == 0
                                && !exp.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME)
                                && !exp.name.eq_ignore_ascii_case(MAINTENANCE_EXE_NAME)
                                && exp.sha256 == EMPTY_SHA256_HEX;
                            if !is_lower_sha256_hex(&exp.sha256)
                                || (exp.size_bytes == 0 && !zero_non_exe_ok)
                            {
                                return Err(InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    format!(
                                        "Schema-v4 uninstall expected inventory file '{}' has malformed digest.",
                                        exp.name
                                    ),
                                ));
                            }
                        }
                        if !seen_exp_uninst.contains(&PRIMARY_EXE_NAME.to_ascii_lowercase()) {
                            return Err(InstallError::new(
                                ExitReason::RecoveryRequired,
                                "Schema-v4 uninstall expected inventory is missing wisp.exe.",
                            ));
                        }
                        if evidence.expected_install_id.is_some()
                            && !seen_exp_uninst
                                .contains(&INSTALL_RECEIPT_FILENAME.to_ascii_lowercase())
                        {
                            return Err(InstallError::new(
                                ExitReason::RecoveryRequired,
                                "Schema-v4 native uninstall expected inventory is missing install receipt.",
                            ));
                        }
                        match evidence.phase {
                            TxPhase::Preparing => {}
                            TxPhase::Replacing => {
                                // Round-10 B1: During `Replacing`, an untouched uninstall target
                                // may disappear concurrently after preflight, aborting uninstall
                                // before that file was moved. Rollback only compensates completed
                                // moves (`validated_backups` + `validated_retired_exe`), so verify
                                // every completed backup/retirement belongs to
                                // `expected_uninstall_digests` with exact `(sha256, size_bytes)`
                                // without stranding already-removed files when an untouched file
                                // vanished externally!
                                for b in &validated_backups {
                                    let matches_expected =
                                        evidence.expected_uninstall_digests.iter().any(|exp| {
                                            exp.name.eq_ignore_ascii_case(&b.name)
                                                && exp.size_bytes == b.size_bytes
                                                && constant_time_eq(
                                                    exp.sha256.as_bytes(),
                                                    b.sha256.as_bytes(),
                                                )
                                        });
                                    if !matches_expected {
                                        return Err(InstallError::new(
                                            ExitReason::RecoveryRequired,
                                            format!(
                                                "Schema-v4 uninstall Replacing backup '{}' disagrees with expected_uninstall_digests.",
                                                b.name
                                            ),
                                        ));
                                    }
                                }
                                if let Some(ref r) = validated_retired_exe {
                                    let matches_expected =
                                        evidence.expected_uninstall_digests.iter().any(|exp| {
                                            exp.name.eq_ignore_ascii_case(&r.name)
                                                && exp.size_bytes == r.size_bytes
                                                && constant_time_eq(
                                                    exp.sha256.as_bytes(),
                                                    r.sha256.as_bytes(),
                                                )
                                        });
                                    if !matches_expected {
                                        return Err(InstallError::new(
                                            ExitReason::RecoveryRequired,
                                            "Schema-v4 uninstall Replacing retired_exe disagrees with expected_uninstall_digests.",
                                        ));
                                    }
                                }
                            }
                            TxPhase::Integrating | TxPhase::Committed => {
                                // Round-9 Blocker #3: EVERY expected uninstall file MUST be
                                // accounted for in EXACTLY ONE of `backed_up_digests` or
                                // `retired_exe` with exact matching `(sha256, size_bytes)`!
                                for exp in &evidence.expected_uninstall_digests {
                                    let in_bak = validated_backups.iter().any(|b| {
                                        b.name.eq_ignore_ascii_case(&exp.name)
                                            && b.size_bytes == exp.size_bytes
                                            && constant_time_eq(
                                                b.sha256.as_bytes(),
                                                exp.sha256.as_bytes(),
                                            )
                                    });
                                    let in_ret = validated_retired_exe.as_ref().is_some_and(|r| {
                                        r.name.eq_ignore_ascii_case(&exp.name)
                                            && r.size_bytes == exp.size_bytes
                                            && constant_time_eq(
                                                r.sha256.as_bytes(),
                                                exp.sha256.as_bytes(),
                                            )
                                    });
                                    if !(in_bak ^ in_ret) {
                                        return Err(InstallError::new(
                                            ExitReason::RecoveryRequired,
                                            format!(
                                                "Incomplete schema-v4 uninstall {:?} evidence: '{}' is missing or duplicated across backups and retired_exe.",
                                                evidence.phase, exp.name
                                            ),
                                        ));
                                    }
                                }
                            }
                        }
                    } else if matches!(evidence.phase, TxPhase::Integrating | TxPhase::Committed) {
                        let exe_key = PRIMARY_EXE_NAME.to_ascii_lowercase();
                        let exe_in_bak = seen_baks.contains(&exe_key);
                        let exe_retired = validated_retired_exe.is_some();
                        if !(exe_in_bak ^ exe_retired) {
                            return Err(InstallError::new(
                                ExitReason::RecoveryRequired,
                                "Incomplete schema-v3 uninstall evidence: wisp.exe must appear in exactly one of backups or retired_exe.",
                            ));
                        }
                        if evidence.expected_install_id.is_some()
                            && !seen_baks.contains(&INSTALL_RECEIPT_FILENAME.to_ascii_lowercase())
                        {
                            return Err(InstallError::new(
                                ExitReason::RecoveryRequired,
                                "Incomplete schema-v3 native uninstall evidence: install receipt missing from backups.",
                            ));
                        }
                    }
                }
            }
        }

        Ok((
            stage_dir,
            backup_dir,
            locator_path,
            seen_baks,
            planned_set,
            validated_backups,
            validated_planned_adds,
            validated_legacy_inno_files,
            validated_retired_exe,
        ))
        })()
        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;

        // Strict schema-aware receipt `install_id` corroboration against backed-up OR live receipt
        // using the shared `parse_and_validate_receipt_bytes` parser so schema-v1 receipts derive
        // their deterministic `install_id` identically (`B3`, `M1`, Finding 6, `Round-11 H3/H5`)!
        if let Some(ref want_id) = evidence.expected_install_id {
            let receipt_backed_up =
                seen_baks.contains(&INSTALL_RECEIPT_FILENAME.to_ascii_lowercase());
            let receipt_planned_add =
                planned_set.contains(&INSTALL_RECEIPT_FILENAME.to_ascii_lowercase());
            let mut corroborated = false;
            let bak_receipt_path = backup_dir.join(INSTALL_RECEIPT_FILENAME);
            let backup_receipt_present = if receipt_backed_up {
                matches!(
                    probe_win32_attributes(&bak_receipt_path)
                        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?,
                    PathProbe::Present(_)
                )
            } else {
                false
            };
            let post_backup_committed = evidence.committed
                && evidence.operation != TxOperation::Uninstall
                && !backup_receipt_present;
            let post_backup_rollback_checkpoint =
                !evidence.committed && evidence.rollback_completed && !backup_receipt_present;

            if backup_receipt_present {
                let raw = read_receipt_bytes_bounded(&bak_receipt_path).map_err(|e| {
                    (
                        RecoveryLoadErrorKind::TransientOrProtectedAccess,
                        InstallError::new(
                            ExitReason::RecoveryRequired,
                            format!(
                                "Backed-up install receipt failed bounded read during corroboration: {e}"
                            ),
                        ),
                    )
                })?;
                if let Some(bak_rec) = validated_backups
                    .iter()
                    .find(|b| b.name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME))
                {
                    let actual_sha = sha256_hex_bytes(&raw);
                    if raw.len() as u64 != bak_rec.size_bytes
                        || !constant_time_eq(actual_sha.as_bytes(), bak_rec.sha256.as_bytes())
                    {
                        return Err((
                            RecoveryLoadErrorKind::TransientOrProtectedAccess,
                            InstallError::new(
                                ExitReason::RecoveryRequired,
                                "Backed-up install receipt digest disagrees with protected transaction evidence.",
                            ),
                        ));
                    }
                }
                let parsed =
                    parse_and_validate_receipt_bytes(&raw, &dir, &bak_receipt_path).map_err(
                        |e| {
                            (
                                RecoveryLoadErrorKind::TransientOrProtectedAccess,
                                InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    format!(
                                        "Backed-up install receipt failed schema validation during corroboration: {e}"
                                    ),
                                ),
                            )
                        },
                    )?;
                if parsed.install_id != *want_id {
                    return Err((
                        RecoveryLoadErrorKind::TransientOrProtectedAccess,
                        InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Backed-up installation receipt install_id disagrees with transaction evidence.",
                        ),
                    ));
                }
                corroborated = true;
            }
            if !corroborated && !receipt_planned_add {
                let live_receipt_path = dir.join(INSTALL_RECEIPT_FILENAME);
                if matches!(
                    probe_win32_attributes(&live_receipt_path)
                        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?,
                    PathProbe::Present(_)
                ) {
                    match read_and_validate_receipt(&dir) {
                        Ok(Some(live_r)) => {
                            if live_r.install_id != *want_id {
                                let err = InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    "Live installation receipt install_id disagrees with transaction evidence.",
                                );
                                if allow_post_backup_live_receipt_divergence
                                    && (post_backup_committed || post_backup_rollback_checkpoint)
                                {
                                    corroborated = true;
                                } else if post_backup_committed {
                                    return Err((RecoveryLoadErrorKind::CommittedDiverged, err));
                                } else if post_backup_rollback_checkpoint {
                                    return Err((
                                        RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                                        err,
                                    ));
                                } else {
                                    return Err((
                                        RecoveryLoadErrorKind::TransientOrProtectedAccess,
                                        err,
                                    ));
                                }
                            } else {
                                corroborated = true;
                            }
                        }
                        Ok(None) => {
                            let err = InstallError::new(
                                ExitReason::RecoveryRequired,
                                "Expected live installation receipt disappeared during corroboration.",
                            );
                            if allow_post_backup_live_receipt_divergence
                                && (post_backup_committed || post_backup_rollback_checkpoint)
                            {
                                corroborated = true;
                            } else if post_backup_committed {
                                return Err((RecoveryLoadErrorKind::CommittedDiverged, err));
                            } else if post_backup_rollback_checkpoint {
                                return Err((RecoveryLoadErrorKind::StaleRollbackCheckpoint, err));
                            } else {
                                return Err((
                                    RecoveryLoadErrorKind::TransientOrProtectedAccess,
                                    err,
                                ));
                            }
                        }
                        Err(e) => {
                            if e.reason == ExitReason::FilesystemFailed {
                                return Err((RecoveryLoadErrorKind::TransientOrProtectedAccess, e));
                            }
                            if allow_post_backup_live_receipt_divergence
                                && (post_backup_committed || post_backup_rollback_checkpoint)
                            {
                                corroborated = true;
                            } else if post_backup_committed {
                                return Err((RecoveryLoadErrorKind::CommittedDiverged, e));
                            } else if post_backup_rollback_checkpoint {
                                return Err((RecoveryLoadErrorKind::StaleRollbackCheckpoint, e));
                            } else {
                                return Err((RecoveryLoadErrorKind::TransientOrProtectedAccess, e));
                            }
                        }
                    }
                }
            }
            if !corroborated {
                let require_corroboration = (!evidence.committed
                    && (evidence.operation == TxOperation::Uninstall || receipt_backed_up))
                    || (evidence.committed && evidence.operation != TxOperation::Uninstall);
                if require_corroboration {
                    let err = InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Transaction evidence could not be corroborated against either live or backed-up installation receipt.",
                    );
                    if allow_post_backup_live_receipt_divergence
                        && (post_backup_committed || post_backup_rollback_checkpoint)
                    {
                        // Permitted strictly for bounded `--repair` reconciliation after positive
                        // Wisp ownership (`native_match || legacy_match`) was independently proven!
                    } else if post_backup_committed {
                        return Err((RecoveryLoadErrorKind::CommittedDiverged, err));
                    } else if post_backup_rollback_checkpoint {
                        return Err((RecoveryLoadErrorKind::StaleRollbackCheckpoint, err));
                    } else {
                        return Err((RecoveryLoadErrorKind::TransientOrProtectedAccess, err));
                    }
                }
            }
        }

        Ok(Self {
            locator,
            evidence,
            evidence_path,
            target_dir: dir,
            stage_dir,
            backup_dir,
            locator_path,
            validated_backups,
            validated_planned_adds,
            validated_legacy_inno_files,
            validated_retired_exe,
        })
    }

    #[must_use]
    pub fn is_committed(&self) -> bool {
        self.evidence.committed
    }
}

/// Inspect `target_dir` for an interrupted transaction using the production Windows environment.
pub fn recover_interrupted_transaction(target_dir: &Path) -> Result<RecoveryOutcome, InstallError> {
    recover_interrupted_transaction_in_env(target_dir, &RealWindowsEnv)
}

/// Strictly committed-only startup cleanup (`H24`): finishes idempotent post-commit cleanup when
/// `evidence.committed == true`, and refuses startup (`RecoveryRequired`) WITHOUT mutating any
/// files when an uncommitted or uncorroborated locator is present. Caller MUST hold `MaintenanceLock`.
pub fn cleanup_committed_journal_only_in_env(
    target_dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<RecoveryOutcome, InstallError> {
    enforce_per_user_elevation_policy_in_env(false, env)?;
    let _ = process_pending_predecessor_cleanup_locked_in_env(
        env,
        Instant::now() + Duration::from_secs(2),
    );
    if !probe_has_tx_journal_in_env(target_dir, env)? {
        return Ok(RecoveryOutcome::NothingToRecover);
    }
    let dir = validate_install_dir_path(target_dir)?;
    let _dir_guard = DirectoryHandleGuard::open_verified(&dir)?;
    let Some(vt) = ValidatedTransaction::load_with_evidence(&dir, env)? else {
        if load_active_quarantine_for_dir(env, &dir)?.is_some() {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "An earlier Wisp --repair quarantine was interrupted before completing replacement. Refusing ordinary startup; please re-run Wisp Setup with --repair.",
            ));
        }
        return Ok(RecoveryOutcome::NothingToRecover);
    };
    if !vt.is_committed() {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "An earlier Wisp {:?} transaction (tx={}, phase={:?}) was interrupted before commit. Refusing ordinary startup; please re-run Wisp Setup with --repair.",
                vt.evidence.operation, vt.evidence.tx_id, vt.evidence.phase
            ),
        ));
    }
    let fin = finalize_committed_transaction(&vt, env)?;
    let _ = process_pending_predecessor_cleanup_locked_in_env(
        env,
        Instant::now() + Duration::from_secs(2),
    );
    append_maintenance_log_in_dir(
        &env.logs_root(),
        MaintenanceLogKind::Install,
        &vt.evidence.tx_id,
        "startup_cleaned_committed",
        &format!(
            "Finished committed post-commit cleanup in '{}' (legacy_inno_cleaned={}, warnings={})",
            vt.target_dir.display(),
            fin.legacy_inno_cleaned,
            fin.warnings.len()
        ),
        Some(ExitReason::Ok),
        None,
    );
    Ok(RecoveryOutcome::CleanedCommitted {
        tx_id: vt.evidence.tx_id,
        legacy_inno_cleaned: fin.legacy_inno_cleaned,
    })
}

/// Inspect `target_dir` for an interrupted transaction and deterministically recover against `env`.
/// Caller MUST hold `MaintenanceLock`. Pins `target_dir` with `DirectoryHandleGuard` (`B4`) and
/// quiesces running processes before uncommitted rollback (`B3`).
pub fn recover_interrupted_transaction_in_env(
    target_dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<RecoveryOutcome, InstallError> {
    recover_interrupted_transaction_classified_in_env(target_dir, env).map_err(|(_, e)| e)
}

pub(crate) fn recover_interrupted_transaction_classified_in_env(
    target_dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<RecoveryOutcome, (RecoveryLoadErrorKind, InstallError)> {
    enforce_per_user_elevation_policy_in_env(false, env)
        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
    let dir = validate_install_dir_path(target_dir)
        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
    // Round-10 M1: Drain bounded pending predecessor cleanups once any prior lock has released!
    let _ = process_pending_predecessor_cleanup_locked_in_env(
        env,
        Instant::now() + Duration::from_secs(2),
    );
    if !probe_has_tx_journal_in_env(&dir, env)
        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?
    {
        // Round-12 High 3: Clean any handle-verified tracked `.wisp-tmp-*`/`.wisp-prev-*`/`.wisp-priv-*`
        // crash leftovers bound to this directory BEFORE prep-intent reconciliation or classification!
        let _ = reconcile_tracked_atomic_write_leftovers_in_env(env, &dir)
            .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
        if let Some(outcome) = reconcile_abandoned_prep_intent_in_env(&dir, env)? {
            return Ok(outcome);
        }
        return Ok(RecoveryOutcome::NothingToRecover);
    }

    let dir_guard = DirectoryHandleGuard::open_verified(&dir)
        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
    let Some(vt) = ValidatedTransaction::load_with_evidence_classified(&dir, env)? else {
        if load_active_quarantine_for_dir(env, &dir)
            .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?
            .is_some()
        {
            return Err((
                RecoveryLoadErrorKind::CorruptOrMissingEvidence,
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    "An earlier Wisp --repair quarantine was interrupted before completing replacement. Re-run Wisp Setup with --repair.",
                ),
            ));
        }
        drop(dir_guard);
        if let Some(outcome) = reconcile_abandoned_prep_intent_in_env(&dir, env)? {
            return Ok(outcome);
        }
        return Ok(RecoveryOutcome::NothingToRecover);
    };

    if vt.is_committed() {
        let fin = finalize_committed_transaction(&vt, env).map_err(|e| {
            // Round-10 H1: Distinguish live-state divergence (`OwnershipFailed`) from transient
            // file locks / ACL / I/O failures (`TransientOrProtectedAccess`) so explicit `--repair`
            // can perform bounded reconciliation on independently verified owned installations!
            let kind = if e.reason == ExitReason::OwnershipFailed {
                RecoveryLoadErrorKind::CommittedDiverged
            } else {
                RecoveryLoadErrorKind::TransientOrProtectedAccess
            };
            (kind, e)
        })?;
        drop(dir_guard);
        if vt.evidence.operation == TxOperation::Uninstall
            && fs::read_dir(&vt.target_dir)
                .ok()
                .is_some_and(|mut it| it.next().is_none())
        {
            let _ = fs::remove_dir(&vt.target_dir);
        }
        append_maintenance_log_in_dir(
            &env.logs_root(),
            MaintenanceLogKind::Install,
            &vt.evidence.tx_id,
            "recovery_cleaned_committed",
            &format!(
                "Finished post-commit cleanup in '{}' (legacy_inno_cleaned={}, warnings={})",
                vt.target_dir.display(),
                fin.legacy_inno_cleaned,
                fin.warnings.len()
            ),
            Some(ExitReason::Ok),
            None,
        );
        return Ok(RecoveryOutcome::CleanedCommitted {
            tx_id: vt.evidence.tx_id,
            legacy_inno_cleaned: fin.legacy_inno_cleaned,
        });
    }

    // Round-9 High #1: Before rolling back an interrupted `--repair` that superseded a
    // quarantined predecessor (which will unlink `locator_new` & `evidence_new` once rollback
    // finishes!), guarantee a valid durable `active-<dir_key>.json` EXISTS ON DISK! If the active
    // marker was lost/deleted externally, reconstruct & SHA-256 verify it from the permanent
    // `manifest-<q_id>.json` (or from `vt.evidence`) BEFORE touching `locator_new` so mixed-version
    // startup stays permanently blocked until a follow-up `--repair` completes!
    if let Some(ref q_id) = vt.evidence.supersedes_quarantine_id {
        ensure_active_quarantine_marker_durable(
            env,
            &dir,
            vt.evidence.target_dir_ntfs_id,
            q_id,
            &vt.evidence,
        )
        .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
    }

    // Quiesce any running Wisp process from `dir` BEFORE rolling back files (`B3`).
    quiesce_running_wisp_in_dir(
        &dir,
        "recovery_rollback",
        Duration::from_secs(8),
        None,
        vt.evidence.is_legacy_inno_migration,
    )
    .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;

    let (restored, removed_added, hkcu_restored) =
        rollback_validated_transaction_classified(&vt, env)?;
    drop(dir_guard);
    if vt.evidence.created_install_dir
        && fs::read_dir(&vt.target_dir)
            .ok()
            .is_some_and(|mut it| it.next().is_none())
    {
        let _ = fs::remove_dir(&vt.target_dir);
    }

    append_maintenance_log_in_dir(
        &env.logs_root(),
        MaintenanceLogKind::Install,
        &vt.evidence.tx_id,
        "recovery_rolled_back",
        &format!(
            "Rolled back interrupted {:?} transaction (phase={:?}, restored_files={restored}, removed_added={removed_added}, hkcu_restored={hkcu_restored}) in '{}'",
            vt.evidence.operation,
            vt.evidence.phase,
            vt.target_dir.display()
        ),
        Some(ExitReason::Ok),
        None,
    );

    // Round-8 B1 & Round-11 B2: If this rolled-back transaction was an interrupted `--repair`
    // superseding a quarantined corrupt predecessor (or an active quarantine marker/sentinel still
    // exists for this dir), rolling back the aborted repair returns disk to the pre-repair
    // corrupt/mixed state — NEVER report clean `Ok(RolledBack)` or allow mixed-version startup!
    let predecessor_marker_present = matches!(
        probe_win32_attributes(&active_quarantine_marker_path(env, &dir)),
        Ok(PathProbe::Present(_))
    ) || matches!(
        probe_win32_attributes(&dir_quarantine_sentinel_path(&dir)),
        Ok(PathProbe::Present(_))
    );
    if vt.evidence.supersedes_quarantine_id.is_some() || predecessor_marker_present {
        return Err((
            RecoveryLoadErrorKind::CorruptOrMissingEvidence,
            InstallError::new(
                ExitReason::RecoveryRequired,
                "Rolled back an interrupted --repair attempt, but the quarantined predecessor still requires --repair before normal startup.",
            )
            .with_rollback(RollbackDisposition::RolledBack),
        ));
    }

    Ok(RecoveryOutcome::RolledBack {
        tx_id: vt.evidence.tx_id,
        restored_files: restored,
        removed_added_files: removed_added,
        hkcu_restored,
    })
}

/// Retryable post-commit shortcut obligation queued in ACL-hardened
/// `<maintenance_root>\pending-shortcuts\<dir_key>.json` and bound strictly to
/// `(tx_id, target_dir_ntfs_id, expected_install_id, expected_receipt_sha256)` so persistent
/// shortcut failures NEVER strand startup/repair, transient receipt locks NEVER discard retry work,
/// and stale preferences NEVER apply to a newer or replaced installation (`H2`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PendingShortcutsRecord {
    pub schema_version: u32,
    pub tx_id: String,
    pub target_dir: PathBuf,
    pub target_dir_ntfs_id: NtfsObjectId,
    #[serde(default)]
    pub expected_install_id: Option<String>,
    #[serde(default)]
    pub expected_receipt_sha256: Option<String>,
    pub action: PostCommitShortcuts,
    pub updated_at_utc: String,
}

#[must_use]
pub fn pending_shortcuts_dir_in_env(env: &dyn OsIntegrationEnv) -> PathBuf {
    env.maintenance_root().join("pending-shortcuts")
}

fn pending_shortcuts_record_path(env: &dyn OsIntegrationEnv, target_dir: &Path) -> PathBuf {
    let key = &sha256_hex_bytes(normalize_win_path_key(target_dir).as_bytes())[..24];
    pending_shortcuts_dir_in_env(env).join(format!("{key}.json"))
}

fn save_pending_shortcuts_record(
    env: &dyn OsIntegrationEnv,
    tx_id: &str,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    expected_install_id: Option<String>,
    expected_receipt_sha256: Option<String>,
    action: &PostCommitShortcuts,
) -> Result<(), InstallError> {
    let valid_tx = validate_tx_id(tx_id)?;
    // Round-8 Medium #1: NEVER save an unbound `SyncInstall` pending shortcut record!
    if matches!(action, PostCommitShortcuts::SyncInstall { .. })
        && (expected_install_id
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
            || expected_receipt_sha256
                .as_deref()
                .is_none_or(|s| !is_lower_sha256_hex(s)))
    {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            "Refusing to queue unbound SyncInstall pending shortcut record without committed install_id and receipt SHA-256.",
        ));
    }
    let dir = pending_shortcuts_dir_in_env(env);
    create_private_dir(&dir, false)?;
    let path = pending_shortcuts_record_path(env, target_dir);
    let rec = PendingShortcutsRecord {
        schema_version: 2,
        tx_id: valid_tx.to_string(),
        target_dir: target_dir.to_path_buf(),
        target_dir_ntfs_id,
        expected_install_id,
        expected_receipt_sha256,
        action: action.clone(),
        updated_at_utc: now_utc_iso8601(),
    };
    let bytes = serde_json::to_vec_pretty(&rec).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing pending shortcuts record: {e}"),
        )
    })?;
    if bytes.len() as u64 > MAX_PENDING_SHORTCUTS_BYTES {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Serialized pending shortcuts record ({} bytes) exceeds cap ({MAX_PENDING_SHORTCUTS_BYTES} bytes).",
                bytes.len()
            ),
        ));
    }
    write_private_file_atomic(&path, &bytes)
}

fn clear_pending_shortcuts_record(env: &dyn OsIntegrationEnv, target_dir: &Path) {
    let path = pending_shortcuts_record_path(env, target_dir);
    let _ = remove_file_if_exists_with_retry(&path);
}

/// Replay queued post-commit shortcut reconciliations under `MaintenanceLock` and within `deadline`,
/// verifying `(target_dir_ntfs_id, expected_install_id, expected_receipt_sha256, desktop_shortcut)`
/// while preserving inconclusive/transient sharing failures for later retry (`H2`).
pub fn process_pending_shortcuts_bounded_in_env(
    env: &dyn OsIntegrationEnv,
    deadline: Instant,
) -> usize {
    let dir = pending_shortcuts_dir_in_env(env);
    if !dir.is_dir() || reject_reparse_points_in_ancestry(&dir).is_err() {
        return 0;
    }
    let Ok(_maint_lock) = MaintenanceLock::try_acquire_in_dir(
        &env.maintenance_root(),
        "pending-shortcuts",
        "shortcuts",
    ) else {
        return 0;
    };
    let Ok(rd) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut json_paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
        .take(512)
        .collect();
    if json_paths.is_empty() {
        return 0;
    }
    json_paths.sort();
    let total = json_paths.len();
    let start_idx = PENDING_SHORTCUTS_CURSOR.fetch_add(1, Ordering::Relaxed) % total;
    let mut reconciled = 0usize;
    let mut attempted = 0usize;
    for offset in 0..total {
        if attempted >= 8 || Instant::now() >= deadline {
            break;
        }
        let p = &json_paths[(start_idx + offset) % total];
        let Ok(raw) = read_private_file_verified(p, MAX_PENDING_SHORTCUTS_BYTES) else {
            continue;
        };
        let Ok(rec): Result<PendingShortcutsRecord, _> = serde_json::from_slice(&raw) else {
            continue;
        };
        if rec.schema_version != 2 || validate_tx_id(&rec.tx_id).is_err() {
            continue;
        }
        let Ok(valid_dir) = validate_install_dir_path(&rec.target_dir) else {
            continue;
        };
        attempted += 1;
        if probe_has_tx_journal_in_env(&valid_dir, env).unwrap_or(true) {
            continue;
        }

        match &rec.action {
            PostCommitShortcuts::None => {
                let _ = remove_file_if_exists_with_retry_until(p, Some(deadline));
            }
            PostCommitShortcuts::SyncInstall {
                committed_files,
                desktop_shortcut,
            } => {
                // Distinguish genuine removal/replacement from transient I/O / sharing errors (`H2`)!
                match probe_win32_attributes(&valid_dir) {
                    Ok(PathProbe::Missing) => {
                        let _ = remove_file_if_exists_with_retry_until(p, Some(deadline));
                        continue;
                    }
                    Err(_) => continue,
                    Ok(PathProbe::Present(_)) => {}
                }
                let Some(actual_dir_id) = query_ntfs_object_id(&valid_dir) else {
                    // Directory exists but NTFS ID query failed transiently -> preserve for retry!
                    continue;
                };
                if actual_dir_id != rec.target_dir_ntfs_id {
                    let _ = remove_file_if_exists_with_retry_until(p, Some(deadline));
                    continue;
                }
                let (Some(want_id), Some(want_sha)) = (
                    rec.expected_install_id
                        .as_deref()
                        .filter(|s| !s.trim().is_empty()),
                    rec.expected_receipt_sha256
                        .as_deref()
                        .filter(|s| is_lower_sha256_hex(s)),
                ) else {
                    // Unbound legacy SyncInstall record without committed identity/digest ->
                    // retire without applying (`Round-8 Medium #1`)!
                    let _ = remove_file_if_exists_with_retry_until(p, Some(deadline));
                    continue;
                };
                match verify_live_receipt_matches_sync(
                    &valid_dir,
                    Some(want_id),
                    Some(want_sha),
                    None,
                    *desktop_shortcut,
                    committed_files,
                ) {
                    LiveReceiptSyncMatch::Matches(_verified_pins) => {
                        // Round-11 B4 + Round-12 Medium 1: Keep `_verified_pins` pinned across
                        // `sync_install_shortcuts` AND deadline-bounded pending-record removal!
                        if env
                            .sync_install_shortcuts(&valid_dir, committed_files, *desktop_shortcut)
                            .is_ok()
                            && remove_file_if_exists_with_retry_until(p, Some(deadline)).is_ok()
                        {
                            reconciled += 1;
                        }
                    }
                    LiveReceiptSyncMatch::Superseded(_) => {
                        // Positively superseded by a newer receipt/preference or different install -> retire!
                        let _ = remove_file_if_exists_with_retry_until(p, Some(deadline));
                    }
                    LiveReceiptSyncMatch::TransientAccessError(_) => {
                        // Transient sharing violation, lock, or unreadable receipt -> PRESERVE retry!
                    }
                }
            }
            PostCommitShortcuts::RemoveOwned => {
                match probe_win32_attributes(&valid_dir) {
                    Err(_) => continue,
                    Ok(PathProbe::Missing) => {}
                    Ok(PathProbe::Present(_)) => {
                        let Some(actual_dir_id) = query_ntfs_object_id(&valid_dir) else {
                            continue;
                        };
                        if actual_dir_id != rec.target_dir_ntfs_id {
                            let _ = remove_file_if_exists_with_retry_until(p, Some(deadline));
                            continue;
                        }
                        let receipt_path = valid_dir.join(INSTALL_RECEIPT_FILENAME);
                        match probe_win32_attributes(&receipt_path) {
                            Err(_) => continue,
                            Ok(PathProbe::Missing) => {}
                            Ok(PathProbe::Present(_)) => {
                                let Ok(raw_r) = read_receipt_bytes_bounded(&receipt_path) else {
                                    continue;
                                };
                                if let Ok(r) = parse_and_validate_receipt_bytes(
                                    &raw_r,
                                    &valid_dir,
                                    &receipt_path,
                                ) && rec
                                    .expected_install_id
                                    .as_deref()
                                    .is_none_or(|old_id| r.install_id != old_id)
                                {
                                    let _ =
                                        remove_file_if_exists_with_retry_until(p, Some(deadline));
                                    continue;
                                }
                            }
                        }
                    }
                }
                if env.remove_owned_shortcuts(&valid_dir).is_ok()
                    && remove_file_if_exists_with_retry_until(p, Some(deadline)).is_ok()
                {
                    reconciled += 1;
                }
            }
        }
    }
    reconciled
}

/// Guard owning `FILE_SHARE_READ`-only pinned Win32 handles for every verified live payload binary
/// and (when native) the verified `.wisp-install.json` receipt across destructive committed
/// cleanup, shortcut synchronization, and journal retirement (`Round-11 B4 & H4`).
struct VerifiedCommittedPins {
    _receipt_pin: Option<PinnedReadFileGuard>,
    _payload_pins: Vec<PinnedReadFileGuard>,
}

enum LiveReceiptSyncMatch {
    Matches(VerifiedCommittedPins),
    Superseded(String),
    TransientAccessError(InstallError),
}

fn verify_and_pin_required_payload_files(
    target_dir: &Path,
    expected_files: &[InstalledFileRecord],
) -> Result<Vec<PinnedReadFileGuard>, LiveReceiptSyncMatch> {
    let mut payload_pins = Vec::new();
    for req_entry in PAYLOAD_INVENTORY_V1.iter().filter(|e| e.required) {
        let Some(cf) = expected_files
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(req_entry.name))
        else {
            return Err(LiveReceiptSyncMatch::Superseded(format!(
                "Committed file inventory is missing required file '{}'.",
                req_entry.name
            )));
        };
        let live_file_path = target_dir.join(&cf.name);
        match probe_win32_attributes(&live_file_path) {
            Ok(PathProbe::Missing) => {
                return Err(LiveReceiptSyncMatch::Superseded(format!(
                    "Committed required file '{}' is missing on disk.",
                    cf.name
                )));
            }
            Err(e) => {
                if matches!(
                    e.reason,
                    ExitReason::OwnershipFailed | ExitReason::PayloadIntegrity
                ) {
                    return Err(LiveReceiptSyncMatch::Superseded(format!(
                        "Required file '{}' failed safety checks on disk: {e}",
                        cf.name
                    )));
                }
                return Err(LiveReceiptSyncMatch::TransientAccessError(e));
            }
            Ok(PathProbe::Present(_)) => {}
        }
        let pin = match PinnedReadFileGuard::open_verified(&live_file_path) {
            Ok(p) => p,
            Err(e) => {
                if matches!(
                    e.reason,
                    ExitReason::OwnershipFailed | ExitReason::PayloadIntegrity
                ) {
                    return Err(LiveReceiptSyncMatch::Superseded(format!(
                        "Required file '{}' failed ownership/safety verification on disk: {e}",
                        cf.name
                    )));
                }
                return Err(LiveReceiptSyncMatch::TransientAccessError(e));
            }
        };
        let (actual_sha, actual_sz) = match pin.sha256_and_size() {
            Ok(v) => v,
            Err(e) => return Err(LiveReceiptSyncMatch::TransientAccessError(e)),
        };
        if actual_sz != cf.size_bytes
            || !constant_time_eq(actual_sha.as_bytes(), cf.sha256.as_bytes())
        {
            return Err(LiveReceiptSyncMatch::Superseded(format!(
                "Live on-disk '{}' digest disagrees with committed payload.",
                cf.name
            )));
        }
        payload_pins.push(pin);
    }
    Ok(payload_pins)
}

/// Shared live-receipt & required-payload generation verifier used identically by BOTH direct
/// committed cleanup (`finalize_committed_transaction`, `Round-9 H2`, `Round-10 H2/H3`,
/// `Round-11 B4`) AND deferred shortcut replay (`process_pending_shortcuts_bounded_in_env`, `H2`)!
///
/// Returns `VerifiedCommittedPins` holding `FILE_SHARE_READ`-only handles for the receipt AND all
/// required binaries so callers keep them pinned through cleanup, shortcut sync, and journal retirement!
fn verify_live_receipt_matches_sync(
    target_dir: &Path,
    expected_install_id: Option<&str>,
    expected_receipt_sha256: Option<&str>,
    expected_version: Option<&str>,
    desktop_shortcut: bool,
    committed_files: &[InstalledFileRecord],
) -> LiveReceiptSyncMatch {
    let receipt_path = target_dir.join(INSTALL_RECEIPT_FILENAME);
    match probe_win32_attributes(&receipt_path) {
        Ok(PathProbe::Missing) => {
            return LiveReceiptSyncMatch::Superseded("Install receipt is missing on disk.".into());
        }
        Err(e) => {
            if matches!(
                e.reason,
                ExitReason::OwnershipFailed | ExitReason::PayloadIntegrity
            ) {
                return LiveReceiptSyncMatch::Superseded(format!(
                    "Live install receipt failed safety checks: {e}"
                ));
            }
            return LiveReceiptSyncMatch::TransientAccessError(e);
        }
        Ok(PathProbe::Present(_)) => {}
    }
    // Round-11 B4: Pin `.wisp-install.json` with `FILE_SHARE_READ` ONLY, read bounded bytes from
    // THAT pinned handle, and keep `receipt_pin` alive in `VerifiedCommittedPins`!
    let receipt_pin = match PinnedReadFileGuard::open_verified(&receipt_path) {
        Ok(p) => p,
        Err(e) => {
            if matches!(
                e.reason,
                ExitReason::OwnershipFailed | ExitReason::PayloadIntegrity
            ) {
                return LiveReceiptSyncMatch::Superseded(format!(
                    "Live install receipt failed ownership/safety checks: {e}"
                ));
            }
            return LiveReceiptSyncMatch::TransientAccessError(e);
        }
    };
    let raw_receipt = match receipt_pin.read_all_capped(crate::receipt::MAX_RECEIPT_BYTES) {
        Ok(bytes) => bytes,
        Err(e) => {
            if matches!(
                e.reason,
                ExitReason::PayloadIntegrity | ExitReason::OwnershipFailed
            ) {
                return LiveReceiptSyncMatch::Superseded(format!(
                    "Live install receipt exceeds size cap or failed safety validation: {e}"
                ));
            }
            return LiveReceiptSyncMatch::TransientAccessError(e);
        }
    };
    let live_receipt_sha = sha256_hex_bytes(&raw_receipt);
    let live_r = match parse_and_validate_receipt_bytes(&raw_receipt, target_dir, &receipt_path) {
        Ok(r) => r,
        Err(e) => {
            return LiveReceiptSyncMatch::Superseded(format!(
                "Live install receipt failed validation: {e}"
            ));
        }
    };
    if let Some(want_id) = expected_install_id.filter(|s| !s.trim().is_empty())
        && live_r.install_id != want_id
    {
        return LiveReceiptSyncMatch::Superseded(format!(
            "Live receipt install_id '{}' disagrees with committed '{}'.",
            live_r.install_id, want_id
        ));
    }
    if let Some(want_sha) = expected_receipt_sha256.filter(|s| is_lower_sha256_hex(s))
        && !constant_time_eq(live_receipt_sha.as_bytes(), want_sha.as_bytes())
    {
        return LiveReceiptSyncMatch::Superseded(
            "Live receipt SHA-256 disagrees with committed receipt generation.".into(),
        );
    }
    if let Some(want_ver) = expected_version.filter(|s| !s.trim().is_empty())
        && live_r.version != want_ver
    {
        return LiveReceiptSyncMatch::Superseded(format!(
            "Live receipt version '{}' disagrees with committed '{}'.",
            live_r.version, want_ver
        ));
    }
    if live_r.desktop_shortcut != desktop_shortcut {
        return LiveReceiptSyncMatch::Superseded(format!(
            "Live receipt desktop_shortcut ({}) disagrees with committed ({desktop_shortcut}).",
            live_r.desktop_shortcut
        ));
    }
    for req_entry in PAYLOAD_INVENTORY_V1.iter().filter(|e| e.required) {
        let Some(cf) = committed_files
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(req_entry.name))
        else {
            return LiveReceiptSyncMatch::Superseded(format!(
                "Committed file inventory is missing required file '{}'.",
                req_entry.name
            ));
        };
        let receipt_matches = live_r.files.iter().any(|rf| {
            rf.name.eq_ignore_ascii_case(&cf.name)
                && rf.size_bytes == cf.size_bytes
                && constant_time_eq(rf.sha256.as_bytes(), cf.sha256.as_bytes())
        });
        if !receipt_matches {
            return LiveReceiptSyncMatch::Superseded(format!(
                "Live receipt digest for '{}' disagrees with committed payload.",
                cf.name
            ));
        }
    }
    let payload_pins = match verify_and_pin_required_payload_files(target_dir, committed_files) {
        Ok(pins) => pins,
        Err(mismatch) => return mismatch,
    };
    LiveReceiptSyncMatch::Matches(VerifiedCommittedPins {
        _receipt_pin: Some(receipt_pin),
        _payload_pins: payload_pins,
    })
}

/// Idempotently fulfill ALL durable post-commit obligations for a committed transaction BEFORE
/// discarding locator & protected evidence (`R4`, `B1`, `B2`, `B3`, `H2`, `Round-9/10/11`):
pub(crate) fn finalize_committed_transaction(
    vt: &ValidatedTransaction,
    env: &dyn OsIntegrationEnv,
) -> Result<FinalizationReport, InstallError> {
    let mut warnings = Vec::new();

    // 0. Round-9/10 H2 & H3 + Round-11 B4 & H4:
    //    - Native committed `SyncInstall`: verify AND PIN live `.wisp-install.json` + all required
    //      on-disk payload binaries (`wisp.exe`, `wisp-maintenance.exe`, `README.txt`, `LICENSE`)!
    //    - Portable committed updates (`PostCommitShortcuts::None` with non-empty `staged_digests`):
    //      verify AND PIN all required on-disk payload binaries against `staged_digests`!
    //    - Keep `_verified_committed_pins` alive through destructive backup/stage deletion,
    //      shortcut sync, predecessor cleanup, marker retirement, AND journal deletion!
    let _verified_committed_pins: Option<VerifiedCommittedPins> =
        if let PostCommitShortcuts::SyncInstall {
            ref committed_files,
            desktop_shortcut,
        } = vt.evidence.post_commit_shortcuts
        {
            let exp_id = vt
                .evidence
                .committed_install_id
                .as_deref()
                .or(vt.evidence.expected_install_id.as_deref());
            let exp_sha = vt.evidence.committed_receipt_sha256.as_deref();
            let exp_ver = vt.evidence.target_version.as_deref();
            match verify_live_receipt_matches_sync(
                &vt.target_dir,
                exp_id,
                exp_sha,
                exp_ver,
                desktop_shortcut,
                committed_files,
            ) {
                LiveReceiptSyncMatch::Matches(pins) => Some(pins),
                LiveReceiptSyncMatch::Superseded(reason) => {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Refusing committed finalization because live installation state no longer matches committed transaction: {reason}"
                        ),
                    ));
                }
                LiveReceiptSyncMatch::TransientAccessError(lock_err) => {
                    return Err(lock_err);
                }
            }
        } else if vt.evidence.operation != TxOperation::Uninstall
            && !vt.evidence.staged_digests.is_empty()
        {
            match verify_and_pin_required_payload_files(&vt.target_dir, &vt.evidence.staged_digests)
            {
                Ok(payload_pins) => Some(VerifiedCommittedPins {
                    _receipt_pin: None,
                    _payload_pins: payload_pins,
                }),
                Err(LiveReceiptSyncMatch::Superseded(reason)) => {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Refusing portable committed finalization because live payload no longer matches committed transaction: {reason}"
                        ),
                    ));
                }
                Err(LiveReceiptSyncMatch::TransientAccessError(lock_err)) => {
                    return Err(lock_err);
                }
                Err(LiveReceiptSyncMatch::Matches(_)) => unreachable!(),
            }
        } else {
            None
        };

    // 1. Guarantee durable pending reap obligation whenever retired executable still exists (`Finding 1`).
    if let Some(ref ret) = vt.validated_retired_exe
        && matches!(
            probe_win32_attributes(&ret.retired_path)?,
            PathProbe::Present(_)
        )
    {
        reject_reparse_points_in_ancestry(&ret.retired_path)?;
        verify_existing_file_safe_to_mutate(&ret.retired_path)?;
        let actual_id = query_ntfs_object_id(&ret.retired_path).ok_or_else(|| {
            InstallError::new(
                ExitReason::RecoveryRequired,
                "Unable to query NTFS ID of committed retired executable; preserving evidence for retry.",
            )
        })?;
        if let Some(expected_id) = ret.ntfs_id
            && expected_id != actual_id
        {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Committed retired executable NTFS ID mismatch; refusing to discard evidence.",
            ));
        }
        let (actual_sha, actual_size) = sha256_hex_file(&ret.retired_path)?;
        if !constant_time_eq(actual_sha.as_bytes(), ret.sha256.as_bytes())
            || actual_size != ret.size_bytes
        {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Committed retired executable digest mismatch; refusing to discard evidence.",
            ));
        }
        let _ = record_pending_reap(
            env,
            &PendingReapRecord {
                schema_version: 2,
                tx_id: vt.evidence.tx_id.clone(),
                committed: true,
                target_dir: vt.target_dir.clone(),
                retired_file: ret.retired_path.clone(),
                expected_sha256: ret.sha256.clone(),
                expected_size_bytes: ret.size_bytes,
                ntfs_id: actual_id,
                parent_identity: ret.parent_identity,
                created_at_utc: now_utc_iso8601(),
            },
        )?;
    }

    // 2. Reconcile deferred post-commit legacy Inno retirement (`R4`, `Finding 7`).
    let mut legacy_cleaned = false;
    if vt.evidence.pending_legacy_inno_cleanup {
        let legacy_still_owned = env
            .read_legacy_inno_install_location()
            .is_some_and(|loc| paths_equal_case_insensitive(&loc, &vt.target_dir));
        if legacy_still_owned {
            env.remove_legacy_inno_registration_if_owned(&vt.target_dir)?;
        }
        for expected in &vt.validated_legacy_inno_files {
            let p = vt.target_dir.join(&expected.name);
            let _ = remove_file_if_digest_matches_verified(
                &p,
                &[(expected.sha256.as_str(), expected.size_bytes)],
            )?;
        }
        legacy_cleaned = true;
    }

    // 3. Clean derived staging & backup directories via VERIFIED PER-ENTRY deletion followed by
    //    empty-directory removal (`B3`: NEVER run blind `remove_dir_all` over unrelated user files!).
    let stage_expected: Vec<(&str, &str, u64)> = vt
        .evidence
        .staged_digests
        .iter()
        .map(|r| (r.name.as_str(), r.sha256.as_str(), r.size_bytes))
        .collect();
    let (stage_removed, stage_warns) = remove_dir_entries_verified(&vt.stage_dir, &stage_expected)?;
    warnings.extend(stage_warns);
    if stage_removed {
        clear_owned_temp_dir_record(
            env,
            &vt.evidence.tx_id,
            &format!(".wisp-stage-{}", vt.evidence.tx_id),
        );
    }

    let backup_expected: Vec<(&str, &str, u64)> = vt
        .validated_backups
        .iter()
        .map(|r| (r.name.as_str(), r.sha256.as_str(), r.size_bytes))
        .collect();
    let (bak_removed, bak_warns) = remove_dir_entries_verified(&vt.backup_dir, &backup_expected)?;
    warnings.extend(bak_warns);
    if bak_removed {
        clear_owned_temp_dir_record(
            env,
            &vt.evidence.tx_id,
            &format!(".wisp-bak-{}", vt.evidence.tx_id),
        );
    }

    // 4. Reconcile retryable post-commit shortcuts decoupled from journal retention (`H2`, `Finding 7`):
    //    - Success -> clear any stale pending-shortcuts retry record and surface foreign-link warnings.
    //    - Failure -> durably queue generation-bound `PendingShortcutsRecord` v2 (failing finalization
    //      if saving the retry record fails so shortcut work is NEVER silently lost!).
    match &vt.evidence.post_commit_shortcuts {
        PostCommitShortcuts::None => {}
        action @ PostCommitShortcuts::SyncInstall {
            committed_files,
            desktop_shortcut,
        } => {
            let sync_res =
                env.sync_install_shortcuts(&vt.target_dir, committed_files, *desktop_shortcut);
            match sync_res {
                Ok(sc_warnings) => {
                    clear_pending_shortcuts_record(env, &vt.target_dir);
                    warnings.extend(sc_warnings);
                }
                Err(sc_err) => {
                    // Round-8 Medium #1: Bind queued SyncInstall strictly from committed `TxEvidence`
                    // (falling back to checked live receipt read only for legacy schema-v2/v3 evidence).
                    // NEVER save an unbound record if receipt identity is unavailable — defer finalization!
                    let (bound_install_id, bound_receipt_sha) = match (
                        vt.evidence.committed_install_id.clone(),
                        vt.evidence.committed_receipt_sha256.clone(),
                    ) {
                        (Some(cid), Some(csha)) => (Some(cid), Some(csha)),
                        _ => {
                            let receipt_path = vt.target_dir.join(INSTALL_RECEIPT_FILENAME);
                            let raw = read_receipt_bytes_bounded(&receipt_path)?;
                            let sha = sha256_hex_bytes(&raw);
                            let parsed = parse_and_validate_receipt_bytes(
                                &raw,
                                &vt.target_dir,
                                &receipt_path,
                            )?;
                            (Some(parsed.install_id), Some(sha))
                        }
                    };
                    save_pending_shortcuts_record(
                        env,
                        &vt.evidence.tx_id,
                        &vt.target_dir,
                        vt.evidence.target_dir_ntfs_id,
                        bound_install_id,
                        bound_receipt_sha,
                        action,
                    )?;
                    let msg = format!(
                        "Installation committed, but Start Menu/Desktop shortcut sync will retry on next startup: {sc_err}"
                    );
                    append_maintenance_log_in_dir(
                        &env.logs_root(),
                        MaintenanceLogKind::Install,
                        &vt.evidence.tx_id,
                        "post_commit_shortcuts_deferred",
                        &msg,
                        Some(sc_err.reason),
                        sc_err.win32_code,
                    );
                    warnings.push(msg);
                }
            }
        }
        action @ PostCommitShortcuts::RemoveOwned => {
            match env.remove_owned_shortcuts(&vt.target_dir) {
                Ok(sc_warnings) => {
                    clear_pending_shortcuts_record(env, &vt.target_dir);
                    warnings.extend(sc_warnings);
                }
                Err(sc_err) => {
                    save_pending_shortcuts_record(
                        env,
                        &vt.evidence.tx_id,
                        &vt.target_dir,
                        vt.evidence.target_dir_ntfs_id,
                        vt.evidence.expected_install_id.clone(),
                        None,
                        action,
                    )?;
                    let msg = format!(
                        "Uninstall committed, but shortcut removal will retry on next cleanup: {sc_err}"
                    );
                    append_maintenance_log_in_dir(
                        &env.logs_root(),
                        MaintenanceLogKind::Uninstall,
                        &vt.evidence.tx_id,
                        "post_commit_shortcuts_deferred",
                        &msg,
                        Some(sc_err.reason),
                        sc_err.win32_code,
                    );
                    warnings.push(msg);
                }
            }
        }
    }

    // 4b. Round-9 Medium #1 + Round-10 H5 & M1 + Round-11 M2: Clean durably recorded predecessor
    //     temp dirs via digest-verified per-entry deletion inside the common committed finalizer:
    //     - ALWAYS derive `OwnedTempDirRecord` path from current `env.maintenance_root()` and
    //       verify all identity fields before removing (`Round-10 H5`).
    //     - On ANY transient sharing/IO error on EITHER the temp directory OR its `OwnedTempDirRecord`
    //       (shared OR exclusive lock!), durably persist a bounded `PendingPredecessorCleanupRecord`
    //       so unlocking + recovery/startup/repair finishes removing BOTH (`Round-10 M1`, `Round-11 M2`)!
    if !vt.evidence.predecessor_cleanup_dirs.is_empty() {
        let pred_expected: Vec<(&str, &str, u64)> = vt
            .evidence
            .predecessor_cleanup_digests
            .iter()
            .map(|r| (r.name.as_str(), r.sha256.as_str(), r.size_bytes))
            .collect();
        for pdir in &vt.evidence.predecessor_cleanup_dirs {
            let pred_tx_id = pdir
                .dir_name
                .strip_prefix(".wisp-stage-")
                .or_else(|| pdir.dir_name.strip_prefix(".wisp-bak-"));
            let tmp_path = vt.target_dir.join(&pdir.dir_name);
            let queue_cleanup = |reason_err: InstallError,
                                 warnings: &mut Vec<String>|
             -> Result<(), InstallError> {
                save_pending_predecessor_cleanup_record(
                    env,
                    &vt.target_dir,
                    vt.evidence.target_dir_ntfs_id,
                    &pdir.dir_name,
                    pdir.expected_ntfs_id,
                    &vt.evidence.predecessor_cleanup_digests,
                )?;
                let msg = format!(
                    "Deferred quarantined predecessor temp directory '{}' cleanup for retry after transient error: {reason_err}",
                    tmp_path.display()
                );
                append_maintenance_log_in_dir(
                    &env.logs_root(),
                    MaintenanceLogKind::Install,
                    &vt.evidence.tx_id,
                    "pending_predecessor_cleanup_queued",
                    &msg,
                    Some(reason_err.reason),
                    reason_err.win32_code,
                );
                warnings.push(msg);
                Ok(())
            };
            if matches!(probe_win32_attributes(&tmp_path)?, PathProbe::Missing) {
                if let Some(ptx) = pred_tx_id
                    && let Err(e) = clear_verified_owned_temp_dir_record(
                        env,
                        ptx,
                        &vt.target_dir,
                        vt.evidence.target_dir_ntfs_id,
                        &pdir.dir_name,
                        pdir.expected_ntfs_id,
                    )
                {
                    queue_cleanup(e, &mut warnings)?;
                }
                continue;
            }
            if query_ntfs_object_id(&tmp_path) == Some(pdir.expected_ntfs_id) {
                match remove_dir_entries_verified(&tmp_path, &pred_expected) {
                    Ok((removed, w)) => {
                        warnings.extend(w);
                        if removed
                            && let Some(ptx) = pred_tx_id
                            && let Err(e) = clear_verified_owned_temp_dir_record(
                                env,
                                ptx,
                                &vt.target_dir,
                                vt.evidence.target_dir_ntfs_id,
                                &pdir.dir_name,
                                pdir.expected_ntfs_id,
                            )
                        {
                            queue_cleanup(e, &mut warnings)?;
                        }
                    }
                    Err(e) => {
                        queue_cleanup(e, &mut warnings)?;
                    }
                }
            }
        }
    }

    // 4c. Round-8 B1 + Round-9 High #1 + Round-11 B2 + Round-12 Medium 2:
    //     1) Verify `active-<dir_key>.json` and `<dir>\.wisp-repair-active.json` (if present) match
    //        `(q_id, target_dir_ntfs_id)` (allowing restart idempotency if permanent manifest was
    //        already marked `completed = true` strictly by THIS `vt.evidence.tx_id`).
    //     2) Update permanent `manifest-<q_id>.json` (`completed = true, retired_by_tx_id = Some(tx_id)`)
    //        FALLIBLY FIRST — if locked/unwritable, fail finalization and preserve BOTH markers and
    //        the committed journal for clean retry!
    //     3) ONLY AFTER permanent completion is durably readback-verified, fallibly remove both
    //        markers and then the committed locator/evidence!
    if let Some(ref q_id) = vt.evidence.supersedes_quarantine_id {
        let active_q = active_quarantine_marker_path(env, &vt.target_dir);
        let dir_sentinel = dir_quarantine_sentinel_path(&vt.target_dir);
        let perm_path = env
            .maintenance_root()
            .join("quarantine")
            .join(format!("manifest-{q_id}.json"));
        let has_active_q = matches!(probe_win32_attributes(&active_q)?, PathProbe::Present(_));
        let has_dir_sentinel = matches!(
            probe_win32_attributes(&dir_sentinel)?,
            PathProbe::Present(_)
        );

        let mut active_manifest_opt: Option<QuarantineManifest> = None;
        if has_active_q {
            let Some((_, m)) = load_active_quarantine_for_dir(env, &vt.target_dir)? else {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Active repair quarantine marker disagrees with installation directory identity; refusing to retire.",
                ));
            };
            if m.quarantine_id != *q_id || m.target_dir_ntfs_id != vt.evidence.target_dir_ntfs_id {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Active repair quarantine marker '{}' disagrees with committed repair predecessor '{}'; refusing to retire.",
                        m.quarantine_id, q_id
                    ),
                ));
            }
            active_manifest_opt = Some(m);
        } else if has_dir_sentinel {
            let sentinel = read_and_validate_dir_sentinel(
                &vt.target_dir,
                vt.evidence.target_dir_ntfs_id,
            )?
            .ok_or_else(|| {
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Directory quarantine sentinel disappeared during committed retirement.",
                )
            })?;
            if sentinel.quarantine_id != *q_id {
                return Err(InstallError::new(
                    ExitReason::RecoveryRequired,
                    format!(
                        "Directory quarantine sentinel '{}' disagrees with committed repair predecessor '{}'; refusing to retire.",
                        sentinel.quarantine_id, q_id
                    ),
                ));
            }
        }

        // Persist `completed = true` on permanent `manifest-<q_id>.json` FALLIBLY BEFORE deleting
        // active markers or journal (`Round-12 Medium 2`, `Round-13 Medium 2`)!
        // If `manifest-<q_id>.json` is missing on disk, reconstruct & durably verify it from the
        // corroborated `active-<dir_key>.json` BEFORE retiring markers; if neither exists, FAIL
        // CLOSED (`RecoveryRequired`) so missing permanent audit state can NEVER retire silently!
        match probe_win32_attributes(&perm_path)? {
            PathProbe::Present(_) => {
                let raw = read_private_file_verified(&perm_path, MAX_QUARANTINE_MANIFEST_BYTES)?;
                let mut perm: QuarantineManifest = serde_json::from_slice(&raw).map_err(|e| {
                    InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Permanent quarantine manifest '{}' is corrupt during committed finalization: {e}",
                            perm_path.display()
                        ),
                    )
                })?;
                validate_quarantine_manifest_for_dir(
                    &perm,
                    &perm_path,
                    &vt.target_dir,
                    vt.evidence.target_dir_ntfs_id,
                )?;
                if perm.quarantine_id != *q_id {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Permanent quarantine manifest '{}' disagrees with committed repair predecessor '{}'.",
                            perm.quarantine_id, q_id
                        ),
                    ));
                }
                let already_retired_by_us = perm.completed
                    && perm.retired_by_tx_id.as_deref() == Some(vt.evidence.tx_id.as_str());
                if !already_retired_by_us {
                    if perm.completed {
                        return Err(InstallError::new(
                            ExitReason::RecoveryRequired,
                            format!(
                                "Permanent quarantine manifest '{}' was already completed by another transaction; refusing retirement.",
                                perm.quarantine_id
                            ),
                        ));
                    }
                    perm.completed = true;
                    perm.retired_by_tx_id = Some(vt.evidence.tx_id.clone());
                    let bytes = serde_json::to_vec_pretty(&perm).map_err(|e| {
                        InstallError::new(
                            ExitReason::FilesystemFailed,
                            format!("Failed serializing completed quarantine manifest: {e}"),
                        )
                    })?;
                    write_and_verify_quarantine_copy_tracked(
                        env,
                        &vt.target_dir,
                        vt.evidence.target_dir_ntfs_id,
                        &perm_path,
                        &bytes,
                        None,
                    )?;
                }
            }
            PathProbe::Missing => {
                let Some(mut reconstructed) = active_manifest_opt else {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Permanent quarantine manifest '{}' is missing and no corroborated active marker exists to reconstruct completion; preserving recovery obligations.",
                            perm_path.display()
                        ),
                    ));
                };
                if let Some(q_parent) = perm_path.parent() {
                    create_private_dir(q_parent, false)?;
                }
                reconstructed.completed = true;
                reconstructed.retired_by_tx_id = Some(vt.evidence.tx_id.clone());
                let bytes = serde_json::to_vec_pretty(&reconstructed).map_err(|e| {
                    InstallError::new(
                        ExitReason::FilesystemFailed,
                        format!(
                            "Failed serializing reconstructed permanent quarantine manifest: {e}"
                        ),
                    )
                })?;
                write_and_verify_quarantine_copy_tracked(
                    env,
                    &vt.target_dir,
                    vt.evidence.target_dir_ntfs_id,
                    &perm_path,
                    &bytes,
                    None,
                )?;
            }
        }

        if has_dir_sentinel {
            remove_file_if_exists_with_retry(&dir_sentinel)?;
        }
        if has_active_q {
            remove_file_if_exists_with_retry(&active_q)?;
        }
    }

    // 4d. Round-12 High 3: Clean any handle-verified tracked `.wisp-tmp-*`/`.wisp-prev-*`/`.wisp-priv-*`
    //     leftovers bound to this directory before retiring the committed journal!
    let _ = reconcile_tracked_atomic_write_leftovers_in_env(env, &vt.target_dir)?;

    // 5. Discard locator & evidence strictly LAST once every durable obligation succeeded!
    remove_file_if_exists_with_retry(&vt.locator_path)?;
    remove_file_if_exists_with_retry(&vt.evidence_path)?;
    Ok(FinalizationReport {
        legacy_inno_cleaned: legacy_cleaned,
        warnings,
    })
}

/// Deterministically roll back a corroborated uncommitted transaction strictly from its closed
/// validated inventory (`B1`, `B2`, `B3`, Finding 6):
/// - Restores `evidence.hkcu_snapshot` whenever `evidence.hkcu_mutated == true`.
/// - Restores `validated_retired_exe` (for silent uninstall) with verified digest and NTFS ID.
/// - Restores `validated_backups` (`wisp.exe` first) verified against protected digests.
/// - Removes files in `validated_planned_adds` ONLY when on-disk `(sha256, size_bytes)` proves
///   THIS transaction wrote them.
/// - Preserves ALL backups, locator, and evidence on ANY error (`IncompleteRollback`).
pub(crate) fn rollback_validated_transaction(
    vt: &ValidatedTransaction,
    env: &dyn OsIntegrationEnv,
) -> Result<(usize, usize, bool), InstallError> {
    rollback_validated_transaction_classified(vt, env).map_err(|(_, e)| e)
}

#[allow(clippy::too_many_lines)]
fn rollback_validated_transaction_classified(
    vt: &ValidatedTransaction,
    env: &dyn OsIntegrationEnv,
) -> Result<(usize, usize, bool), (RecoveryLoadErrorKind, InstallError)> {
    let mut restored = 0usize;
    let mut removed_added = 0usize;
    let mut hkcu_restored = false;

    // Round-9 Blocker #1: Two-phase restartable rollback!
    // - Phase A: Restore HKCU, retired exe, backed-up files, and remove planned adds WITHOUT
    //   deleting `stage_dir` or `backup_dir` if ANY sharing/IO error occurs (`first_err.is_some()`),
    //   so temporary sharing locks NEVER destroy inputs needed for retry!
    // - Once Phase A finishes cleanly (`first_err.is_none()`), durably persist
    //   `evidence.rollback_completed = true` BEFORE Phase B cleanup!
    // - Phase B: Idempotently remove `stage_dir`, `backup_dir`, `locator_path`, and `evidence_path`
    //   (fully restartable even if `locator_path` or `backup_dir` is temporarily locked!).
    if !vt.evidence.rollback_completed {
        let mut first_err: Option<InstallError> = None;

        // 1. Restore ONLY per-value HKCU mutations owned by this transaction (`B1`, `R4`, `H6`, Finding 7).
        if vt.evidence.hkcu_mutated {
            match env.restore_hkcu_mutations(
                &vt.target_dir,
                vt.evidence.operation == TxOperation::Uninstall,
                &vt.evidence.hkcu_mutations,
                &vt.evidence.hkcu_snapshot,
            ) {
                Ok(()) => hkcu_restored = true,
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        // 2. Restore same-volume retired `wisp.exe` if silent uninstall retired it (`B2`, `Finding 1`,
        //    `Round-10 B2`, `Round-12 High 1`: handle-bound source & destination verification on
        //    EVERY retry attempt so post-interruption edits can NEVER be overwritten!).
        if let Some(ref ret) = vt.validated_retired_exe {
            let dst = vt.target_dir.join(&ret.name);
            let allowed_dst = [(ret.sha256.as_str(), ret.size_bytes)];
            match restore_file_if_verified(
                &ret.retired_path,
                &dst,
                ret.ntfs_id,
                &ret.sha256,
                ret.size_bytes,
                Some(&allowed_dst),
            ) {
                Ok(VerifiedRestoreOutcome::Restored) => restored += 1,
                Ok(VerifiedRestoreOutcome::SourceMissing) => {
                    let already_back = sha256_hex_file(&dst).ok().is_some_and(|(s, sz)| {
                        constant_time_eq(s.as_bytes(), ret.sha256.as_bytes())
                            && sz == ret.size_bytes
                    });
                    if !already_back && first_err.is_none() {
                        first_err = Some(InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Retired wisp.exe is missing during rollback and installation executable was not restored.",
                        ));
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        // 3. Restore corroborated backed-up files (`wisp.exe` first!) while pinning `backup_dir`
        //    (`Finding 6`, `Round-10 B2`, `Round-12 High 1`: handle-bound source AND destination
        //    verification on EVERY retry attempt so a local edit saved while backup-move retries
        //    wait on a lock can NEVER be overwritten!).
        let mut backups: Vec<&BackedUpFileRecord> = vt.validated_backups.iter().collect();
        backups.sort_by_key(|r| !r.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME));

        let backup_dir_guard = if matches!(
            probe_win32_attributes(&vt.backup_dir)
                .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?,
            PathProbe::Present(_)
        ) {
            reject_reparse_points_in_ancestry(&vt.backup_dir)
                .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
            Some(
                DirectoryHandleGuard::open_verified(&vt.backup_dir)
                    .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?,
            )
        } else {
            None
        };

        for rec in &backups {
            if let Some(ref bg) = backup_dir_guard {
                bg.verify_unchanged(&vt.backup_dir)
                    .map_err(|e| (RecoveryLoadErrorKind::TransientOrProtectedAccess, e))?;
            }
            let src = vt.backup_dir.join(&rec.name);
            let dst = vt.target_dir.join(&rec.name);

            // Round-13 High 2: NEVER bypass destination digest verification for legacy schema-v2
            // payload evidence lacking `staged_digests`! If destination was modified concurrently
            // and legacy evidence cannot prove Wisp wrote those bytes, fail closed (`OwnershipFailed`
            // -> `IncompleteRollback`) so user edits are preserved until explicit reconciliation!
            // For authoritative `.wisp-install.json` receipt rollback on payload transactions,
            // preserve a bounded quarantine copy of any unexpected replacement bytes before restoring
            // the authoritative receipt backup (`Round-7 B2`, `Round-13 High 2`).
            let is_receipt_on_payload_tx = vt.evidence.operation != TxOperation::Uninstall
                && rec.name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME);

            if is_receipt_on_payload_tx
                && matches!(probe_win32_attributes(&dst), Ok(PathProbe::Present(_)))
            {
                let quarantine_res = (|| -> Result<(), InstallError> {
                    let cur_bytes = read_regular_file_capped(&dst, MAX_EVIDENCE_BYTES)?;
                    let cur_sha = sha256_hex_bytes(&cur_bytes);
                    let matches_orig = constant_time_eq(cur_sha.as_bytes(), rec.sha256.as_bytes())
                        && cur_bytes.len() as u64 == rec.size_bytes;
                    let matches_planned = vt.evidence.planned_add_digests.iter().any(|p| {
                        p.name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME)
                            && constant_time_eq(cur_sha.as_bytes(), p.sha256.as_bytes())
                            && cur_bytes.len() as u64 == p.size_bytes
                    });
                    if !matches_orig && !matches_planned {
                        let q_dir = env.maintenance_root().join("quarantine");
                        create_private_dir(&q_dir, false)?;
                        let q_copy = q_dir.join(format!(
                            "rolled-back-receipt-{}-{}.bin",
                            vt.evidence.tx_id,
                            crate::paths::generate_tx_id()
                        ));
                        write_private_file_atomic(&q_copy, &cur_bytes)?;
                    }
                    Ok(())
                })();
                if let Err(err) = quarantine_res {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                    continue;
                }
            }

            let mut allowed_dst_storage: Vec<(&str, u64)> = Vec::new();
            let allowed_dst: Option<&[(&str, u64)]> = if is_receipt_on_payload_tx {
                None
            } else {
                allowed_dst_storage.push((rec.sha256.as_str(), rec.size_bytes));
                if vt.evidence.operation != TxOperation::Uninstall {
                    for s in &vt.evidence.staged_digests {
                        if s.name.eq_ignore_ascii_case(&rec.name) {
                            allowed_dst_storage.push((s.sha256.as_str(), s.size_bytes));
                        }
                    }
                }
                Some(&allowed_dst_storage)
            };

            match restore_file_if_verified(
                &src,
                &dst,
                None,
                &rec.sha256,
                rec.size_bytes,
                allowed_dst,
            ) {
                Ok(VerifiedRestoreOutcome::Restored) => restored += 1,
                Ok(VerifiedRestoreOutcome::SourceMissing) => {
                    let already_restored = sha256_hex_file(&dst).ok().is_some_and(|(s, sz)| {
                        constant_time_eq(s.as_bytes(), rec.sha256.as_bytes())
                            && sz == rec.size_bytes
                    });
                    if !already_restored && first_err.is_none() {
                        first_err = Some(InstallError::new(
                            ExitReason::RecoveryRequired,
                            format!(
                                "Required backup file '{}' is missing during rollback and destination does not match original digest.",
                                rec.name
                            ),
                        ));
                    }
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        // 4. Remove newly added files ONLY via handle-bound write-exclusive digest verification
        //    on EVERY retry attempt (`B3`, `R3`, `Round-11 B1`: closes the hash-then-delete retry
        //    race so a local edit saved while a reader delays deletion is NEVER silently discarded!).
        for planned in &vt.validated_planned_adds {
            let dst = vt.target_dir.join(&planned.name);
            match remove_file_if_digest_matches_verified(
                &dst,
                &[(planned.sha256.as_str(), planned.size_bytes)],
            ) {
                Ok(VerifiedDeleteOutcome::Removed) => {
                    removed_added += 1;
                }
                Ok(VerifiedDeleteOutcome::Missing | VerifiedDeleteOutcome::PreservedDifferent) => {
                    // Absent or confirmed edited locally -> preserve untouched!
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        drop(backup_dir_guard);

        // On ANY Phase A error (e.g. temporary sharing conflict on wisp.exe, backup, or receipt),
        // return `IncompleteRollback` WITHOUT touching `stage_dir`, `backup_dir`, `locator_path`,
        // or `evidence_path` so retrying after unlock ALWAYS succeeds (`Round-9 Blocker #1`)!
        if let Some(err) = first_err {
            return Err((
                RecoveryLoadErrorKind::TransientOrProtectedAccess,
                err.with_rollback(RollbackDisposition::IncompleteRollback),
            ));
        }

        // Durably checkpoint `rollback_completed = true` BEFORE Phase B removes temp dirs/locator!
        let mut completed_ev = vt.evidence.clone();
        completed_ev.rollback_completed = true;
        persist_tx_evidence(env, &mut completed_ev).map_err(|e| {
            (
                RecoveryLoadErrorKind::TransientOrProtectedAccess,
                e.with_rollback(RollbackDisposition::IncompleteRollback),
            )
        })?;
    } else {
        // Round-10 B3 + Round-11 B3 & H5: Before retiring recovery evidence on a pre-existing
        // `rollback_completed` checkpoint, REVALIDATE every restored destination and every planned
        // addition on disk, explicitly distinguishing:
        // - Transient lock / unverifiable (`TransientOrProtectedAccess` + `IncompleteRollback`) ->
        //   retains evidence AND refuses even `--repair` quarantine while locked (`Round-11 B3`)!
        // - Confirmed stale checkpoint (`StaleRollbackCheckpoint` + `IncompleteRollback`) ->
        //   blocks startup/normal recovery AND allows bounded explicit `--repair` reconciliation (`Round-11 H5`)!
        if let Some(ref ret) = vt.validated_retired_exe {
            match probe_win32_attributes(&ret.retired_path) {
                Ok(PathProbe::Missing) => {}
                Ok(PathProbe::Present(_)) => {
                    return Err((
                        RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                        InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Stale rollback_completed checkpoint: retired wisp.exe has not been restored.",
                        )
                        .with_rollback(RollbackDisposition::IncompleteRollback),
                    ));
                }
                Err(e) => {
                    return Err((
                        RecoveryLoadErrorKind::TransientOrProtectedAccess,
                        e.with_rollback(RollbackDisposition::IncompleteRollback),
                    ));
                }
            }
            let dst = vt.target_dir.join(&ret.name);
            match probe_win32_attributes(&dst) {
                Ok(PathProbe::Missing) => {
                    return Err((
                        RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                        InstallError::new(
                            ExitReason::RecoveryRequired,
                            "Stale rollback_completed checkpoint: restored wisp.exe is missing or does not match original digest.",
                        )
                        .with_rollback(RollbackDisposition::IncompleteRollback),
                    ));
                }
                Err(e) => {
                    return Err((
                        RecoveryLoadErrorKind::TransientOrProtectedAccess,
                        e.with_rollback(RollbackDisposition::IncompleteRollback),
                    ));
                }
                Ok(PathProbe::Present(_)) => {
                    match PinnedReadFileGuard::open_verified(&dst).and_then(|p| p.sha256_and_size())
                    {
                        Ok((s, sz))
                            if constant_time_eq(s.as_bytes(), ret.sha256.as_bytes())
                                && sz == ret.size_bytes => {}
                        Ok(_) => {
                            return Err((
                                RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                                InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    "Stale rollback_completed checkpoint: restored wisp.exe is missing or does not match original digest.",
                                )
                                .with_rollback(RollbackDisposition::IncompleteRollback),
                            ));
                        }
                        Err(e) if e.reason == ExitReason::FilesystemFailed => {
                            return Err((
                                RecoveryLoadErrorKind::TransientOrProtectedAccess,
                                e.with_rollback(RollbackDisposition::IncompleteRollback),
                            ));
                        }
                        Err(_) => {
                            return Err((
                                RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                                InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    "Stale rollback_completed checkpoint: restored wisp.exe is missing or does not match original digest.",
                                )
                                .with_rollback(RollbackDisposition::IncompleteRollback),
                            ));
                        }
                    }
                }
            }
        }
        for rec in &vt.validated_backups {
            let bak = vt.backup_dir.join(&rec.name);
            match probe_win32_attributes(&bak) {
                Ok(PathProbe::Missing) => {}
                Ok(PathProbe::Present(_)) => {
                    return Err((
                        RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                        InstallError::new(
                            ExitReason::RecoveryRequired,
                            format!(
                                "Stale rollback_completed checkpoint: backup '{}' is still present in backup_dir.",
                                rec.name
                            ),
                        )
                        .with_rollback(RollbackDisposition::IncompleteRollback),
                    ));
                }
                Err(e) => {
                    return Err((
                        RecoveryLoadErrorKind::TransientOrProtectedAccess,
                        e.with_rollback(RollbackDisposition::IncompleteRollback),
                    ));
                }
            }
            let dst = vt.target_dir.join(&rec.name);
            match probe_win32_attributes(&dst) {
                Ok(PathProbe::Missing) => {
                    return Err((
                        RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                        InstallError::new(
                            ExitReason::RecoveryRequired,
                            format!(
                                "Stale rollback_completed checkpoint: restored '{}' is missing or does not match original digest.",
                                rec.name
                            ),
                        )
                        .with_rollback(RollbackDisposition::IncompleteRollback),
                    ));
                }
                Err(e) => {
                    return Err((
                        RecoveryLoadErrorKind::TransientOrProtectedAccess,
                        e.with_rollback(RollbackDisposition::IncompleteRollback),
                    ));
                }
                Ok(PathProbe::Present(_)) => {
                    match PinnedReadFileGuard::open_verified(&dst).and_then(|p| p.sha256_and_size())
                    {
                        Ok((s, sz))
                            if constant_time_eq(s.as_bytes(), rec.sha256.as_bytes())
                                && sz == rec.size_bytes => {}
                        Ok(_) => {
                            return Err((
                                RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                                InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    format!(
                                        "Stale rollback_completed checkpoint: restored '{}' is missing or does not match original digest.",
                                        rec.name
                                    ),
                                )
                                .with_rollback(RollbackDisposition::IncompleteRollback),
                            ));
                        }
                        Err(e) if e.reason == ExitReason::FilesystemFailed => {
                            return Err((
                                RecoveryLoadErrorKind::TransientOrProtectedAccess,
                                e.with_rollback(RollbackDisposition::IncompleteRollback),
                            ));
                        }
                        Err(_) => {
                            return Err((
                                RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                                InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    format!(
                                        "Stale rollback_completed checkpoint: restored '{}' is missing or does not match original digest.",
                                        rec.name
                                    ),
                                )
                                .with_rollback(RollbackDisposition::IncompleteRollback),
                            ));
                        }
                    }
                }
            }
        }
        for planned in &vt.validated_planned_adds {
            let dst = vt.target_dir.join(&planned.name);
            match probe_win32_attributes(&dst) {
                Ok(PathProbe::Missing) => {
                    // Confirmed missing -> planned add already removed!
                }
                Err(e) => {
                    // Attribute probe failed -> UNVERIFIABLE, retain recovery evidence (`Round-11 B3`)!
                    return Err((
                        RecoveryLoadErrorKind::TransientOrProtectedAccess,
                        e.with_rollback(RollbackDisposition::IncompleteRollback),
                    ));
                }
                Ok(PathProbe::Present(_)) => {
                    match PinnedReadFileGuard::open_verified(&dst).and_then(|p| p.sha256_and_size())
                    {
                        Ok((s, sz))
                            if constant_time_eq(s.as_bytes(), planned.sha256.as_bytes())
                                && sz == planned.size_bytes =>
                        {
                            // Confirmed identical to planned addition -> stale checkpoint!
                            return Err((
                                RecoveryLoadErrorKind::StaleRollbackCheckpoint,
                                InstallError::new(
                                    ExitReason::RecoveryRequired,
                                    format!(
                                        "Stale rollback_completed checkpoint: planned addition '{}' is still present on disk.",
                                        planned.name
                                    ),
                                )
                                .with_rollback(RollbackDisposition::IncompleteRollback),
                            ));
                        }
                        Ok(_) => {
                            // Confirmed different content -> user created their own file, safe!
                        }
                        Err(e) => {
                            // Locked (e.g. exclusive share_mode(0)) or unreadable -> UNVERIFIABLE!
                            // NEVER collapse open/hash error into "not ours" (`Round-11 B3`)!
                            return Err((
                                RecoveryLoadErrorKind::TransientOrProtectedAccess,
                                e.with_rollback(RollbackDisposition::IncompleteRollback),
                            ));
                        }
                    }
                }
            }
        }
    }

    // Phase B (restartable cleanup after durable `rollback_completed = true`!):
    let stage_expected: Vec<(&str, &str, u64)> = vt
        .evidence
        .staged_digests
        .iter()
        .map(|r| (r.name.as_str(), r.sha256.as_str(), r.size_bytes))
        .collect();
    let (stage_removed, _) =
        remove_dir_entries_verified(&vt.stage_dir, &stage_expected).map_err(|e| {
            (
                RecoveryLoadErrorKind::TransientOrProtectedAccess,
                e.with_rollback(RollbackDisposition::IncompleteRollback),
            )
        })?;
    if stage_removed {
        clear_owned_temp_dir_record(
            env,
            &vt.evidence.tx_id,
            &format!(".wisp-stage-{}", vt.evidence.tx_id),
        );
    }

    let backup_expected: Vec<(&str, &str, u64)> = vt
        .validated_backups
        .iter()
        .map(|r| (r.name.as_str(), r.sha256.as_str(), r.size_bytes))
        .collect();
    let (bak_removed, _) =
        remove_dir_entries_verified(&vt.backup_dir, &backup_expected).map_err(|e| {
            (
                RecoveryLoadErrorKind::TransientOrProtectedAccess,
                e.with_rollback(RollbackDisposition::IncompleteRollback),
            )
        })?;
    if bak_removed {
        clear_owned_temp_dir_record(
            env,
            &vt.evidence.tx_id,
            &format!(".wisp-bak-{}", vt.evidence.tx_id),
        );
    }
    // Round-12 High 3: Clean handle-verified tracked `.wisp-tmp-*`/`.wisp-prev-*`/`.wisp-priv-*`
    // crash leftovers bound to this directory before retiring rollback evidence!
    let _ = reconcile_tracked_atomic_write_leftovers_in_env(env, &vt.target_dir).map_err(|e| {
        (
            RecoveryLoadErrorKind::TransientOrProtectedAccess,
            e.with_rollback(RollbackDisposition::IncompleteRollback),
        )
    })?;
    remove_file_if_exists_with_retry(&vt.locator_path).map_err(|e| {
        (
            RecoveryLoadErrorKind::TransientOrProtectedAccess,
            e.with_rollback(RollbackDisposition::IncompleteRollback),
        )
    })?;
    remove_file_if_exists_with_retry(&vt.evidence_path).map_err(|e| {
        (
            RecoveryLoadErrorKind::TransientOrProtectedAccess,
            e.with_rollback(RollbackDisposition::IncompleteRollback),
        )
    })?;

    Ok((restored, removed_added, hkcu_restored))
}

/// Durable journal record persisted to `<maintenance_root>\quarantine\manifest-<stamp>.json`
/// AND mirrored at `<maintenance_root>\quarantine\active-<dir_key>.json` BEFORE unlinking either
/// corrupt locator or corrupt evidence so startup and recovery ALWAYS discover an interrupted
/// repair across the entire pre-locator window (`B1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct QuarantineManifest {
    schema_version: u32,
    quarantine_id: String,
    target_dir: PathBuf,
    target_dir_ntfs_id: NtfsObjectId,
    corroborated_tx_id: Option<String>,
    /// All transaction IDs durably associated with this active repair quarantine (predecessor +
    /// any replacement repair attempt registered BEFORE creating `.wisp-stage-*`/`.wisp-bak-*`)
    /// so abrupt exits before `persist_locator` remain resumable (`Round-9 Blocker #2`)!
    #[serde(default)]
    associated_tx_ids: Vec<String>,
    locator_archive: Option<PathBuf>,
    locator_sha256: Option<String>,
    evidence_archive: Option<PathBuf>,
    evidence_sha256: Option<String>,
    /// Independently corroborated per-file digests captured from a valid prior schema-v2 receipt
    /// at quarantine time (`Round-8 B3`): quarantine cleanup deletes ONLY files matching exact
    /// `(name, sha256, size_bytes)` and preserves any uncorroborated files with explicit warnings!
    #[serde(default)]
    corroborated_temp_digests: Vec<InstalledFileRecord>,
    /// Exact pre-registered replacement locator temp filename (`.wisp-tmp-<24hex>.tmp`) recorded
    /// right before `persist_locator_tracked` (`Round-13 High 3`: NEVER clean untracked filenames!).
    #[serde(default)]
    pending_locator_tmp_name: Option<String>,
    /// Serialized replacement locator JSON recorded right before `persist_locator_tracked` so an
    /// abrupt exit mid-write during replacement `--repair` reconciles ONLY `pending_locator_tmp_name` (`Round-11 H1`, `Round-13 High 3`).
    #[serde(default)]
    pending_locator_json: Option<String>,
    /// Marked `true` strictly AFTER a replacement transaction commits and retires both active
    /// quarantine markers so historical permanent manifests can NEVER block a healthy install (`Round-11 B2`).
    #[serde(default)]
    completed: bool,
    #[serde(default)]
    retired_by_tx_id: Option<String>,
    created_at_utc: String,
}

/// Ensure BOTH a valid, SHA-256 readback-verified `active-<dir_key>.json` AND an in-directory
/// `<dir>\.wisp-repair-active.json` sentinel exist on disk BEFORE unlinking an interrupted
/// `--repair` locator/evidence so external loss of EITHER marker NEVER permits mixed-version
/// startup (`Round-9 High #1`, `Round-11 B2`).
fn ensure_active_quarantine_marker_durable(
    env: &dyn OsIntegrationEnv,
    dir: &Path,
    actual_dir_id: NtfsObjectId,
    quarantine_id: &str,
    evidence: &TxEvidence,
) -> Result<(), InstallError> {
    let active_marker_path = active_quarantine_marker_path(env, dir);
    let dir_sentinel_path = dir_quarantine_sentinel_path(dir);
    let has_active = matches!(
        probe_win32_attributes(&active_marker_path)?,
        PathProbe::Present(_)
    );
    if has_active {
        let Some((_, existing)) = load_active_quarantine_for_dir(env, dir)? else {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Active repair quarantine marker disagrees with installation directory identity; refusing to overwrite.",
            ));
        };
        if existing.quarantine_id != quarantine_id || existing.target_dir_ntfs_id != actual_dir_id {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                format!(
                    "Active repair quarantine marker '{}' disagrees with interrupted repair predecessor '{}'; refusing to overwrite.",
                    existing.quarantine_id, quarantine_id
                ),
            ));
        }
        if matches!(
            probe_win32_attributes(&dir_sentinel_path)?,
            PathProbe::Missing
        ) {
            let _ = write_and_verify_dir_sentinel(env, dir, &existing)?;
        }
        return Ok(());
    }
    let quarantine_dir = env.maintenance_root().join("quarantine");
    create_private_dir(&quarantine_dir, false)?;
    let perm_manifest_path = quarantine_dir.join(format!("manifest-{quarantine_id}.json"));
    let manifest = if matches!(
        probe_win32_attributes(&perm_manifest_path)?,
        PathProbe::Present(_)
    ) {
        let raw = read_private_file_verified(&perm_manifest_path, MAX_QUARANTINE_MANIFEST_BYTES)?;
        let mut parsed: QuarantineManifest = serde_json::from_slice(&raw).map_err(|e| {
            InstallError::new(
                ExitReason::RecoveryRequired,
                format!("Permanent quarantine manifest is corrupt: {e}"),
            )
        })?;
        if parsed.quarantine_id != quarantine_id || parsed.target_dir_ntfs_id != actual_dir_id {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Permanent quarantine manifest disagrees with interrupted repair evidence.",
            ));
        }
        if !parsed
            .associated_tx_ids
            .iter()
            .any(|id| id == &evidence.tx_id)
        {
            parsed.associated_tx_ids.push(evidence.tx_id.clone());
        }
        parsed.completed = false;
        parsed
    } else {
        let mut associated = vec![evidence.tx_id.clone()];
        for pdir in &evidence.predecessor_cleanup_dirs {
            if let Some(id) = pdir
                .dir_name
                .strip_prefix(".wisp-stage-")
                .or_else(|| pdir.dir_name.strip_prefix(".wisp-bak-"))
                && validate_tx_id(id).is_ok()
                && !associated.iter().any(|x| x == id)
            {
                associated.push(id.to_string());
            }
        }
        QuarantineManifest {
            schema_version: 1,
            quarantine_id: quarantine_id.to_string(),
            target_dir: dir.to_path_buf(),
            target_dir_ntfs_id: actual_dir_id,
            corroborated_tx_id: associated.get(1).cloned(),
            associated_tx_ids: associated,
            locator_archive: None,
            locator_sha256: None,
            evidence_archive: None,
            evidence_sha256: None,
            corroborated_temp_digests: evidence.predecessor_cleanup_digests.clone(),
            pending_locator_tmp_name: None,
            pending_locator_json: None,
            completed: false,
            retired_by_tx_id: None,
            created_at_utc: now_utc_iso8601(),
        }
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing reconstructed active quarantine marker: {e}"),
        )
    })?;
    write_and_verify_quarantine_copy_tracked(
        env,
        dir,
        actual_dir_id,
        &perm_manifest_path,
        &bytes,
        None,
    )?;
    write_and_verify_quarantine_copy_tracked(
        env,
        dir,
        actual_dir_id,
        &active_marker_path,
        &bytes,
        None,
    )?;
    let _ = write_and_verify_dir_sentinel(env, dir, &manifest)?;
    Ok(())
}

/// Reversible two-phase quarantine guard for `--repair` when locator/evidence is genuinely
/// corrupt JSON or missing on disk (`B1`, `B2`, `Round-8 B1/B3`, `Round-9 Blocker #2 & Medium #1`,
/// `Round-11 B2/M1`):
pub(crate) struct RepairQuarantineGuard {
    quarantine_id: String,
    active_marker_path: PathBuf,
    dir_sentinel_path: PathBuf,
    permanent_manifest_path: PathBuf,
    manifest: QuarantineManifest,
    quarantined_locator: Option<(PathBuf, Vec<u8>)>,
    quarantined_evidence: Option<(PathBuf, Vec<u8>)>,
    corroborated_temp_dirs: Vec<PredecessorTempDirCleanup>,
    corroborated_temp_digests: Vec<InstalledFileRecord>,
    /// Digests authorized STRICTLY for corroborating unmodified LIVE optional files in
    /// `target_dir` during committed-divergence `--repair` (contains ONLY committed payload
    /// `staged_digests` — NEVER pre-commit `validated_backups`, `Round-11 M1`)!
    corroborated_live_optional_digests: Vec<InstalledFileRecord>,
    disarmed: bool,
}

impl RepairQuarantineGuard {
    #[must_use]
    pub(crate) fn quarantine_id(&self) -> &str {
        &self.quarantine_id
    }

    #[must_use]
    pub(crate) fn active_marker_path(&self) -> &Path {
        &self.active_marker_path
    }

    #[must_use]
    pub(crate) fn dir_sentinel_path(&self) -> &Path {
        &self.dir_sentinel_path
    }

    #[must_use]
    pub(crate) fn predecessor_cleanup_dirs(&self) -> Vec<PredecessorTempDirCleanup> {
        self.corroborated_temp_dirs.clone()
    }

    #[must_use]
    pub(crate) fn predecessor_cleanup_digests(&self) -> Vec<InstalledFileRecord> {
        self.corroborated_temp_digests.clone()
    }

    #[must_use]
    pub(crate) fn corroborated_live_optional_digests(&self) -> &[InstalledFileRecord] {
        &self.corroborated_live_optional_digests
    }

    /// Durably register a replacement `--repair` transaction ID in `active-<dir_key>.json` (and
    /// permanent `manifest-<q_id>.json`) STRICTLY BEFORE creating `.wisp-stage-<tx>` or
    /// `.wisp-bak-<tx>` so any abrupt termination prior to `persist_locator` remains cleanly
    /// resumable (`Round-9 Blocker #2`)!
    pub(crate) fn register_replacement_tx(
        &mut self,
        env: &dyn OsIntegrationEnv,
        replacement_tx_id: &str,
    ) -> Result<(), InstallError> {
        let valid_id = validate_tx_id(replacement_tx_id)?;
        if !self
            .manifest
            .associated_tx_ids
            .iter()
            .any(|x| x == valid_id)
        {
            self.manifest.associated_tx_ids.push(valid_id.to_string());
        }
        let bytes = serde_json::to_vec_pretty(&self.manifest).map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed serializing updated quarantine manifest: {e}"),
            )
        })?;
        write_and_verify_quarantine_copy_tracked(
            env,
            &self.manifest.target_dir,
            self.manifest.target_dir_ntfs_id,
            &self.permanent_manifest_path,
            &bytes,
            None,
        )?;
        write_and_verify_quarantine_copy_tracked(
            env,
            &self.manifest.target_dir,
            self.manifest.target_dir_ntfs_id,
            &self.active_marker_path,
            &bytes,
            None,
        )?;
        let _ = write_and_verify_dir_sentinel(env, &self.manifest.target_dir, &self.manifest)?;
        Ok(())
    }

    pub(crate) fn record_pending_locator_json(
        &mut self,
        env: &dyn OsIntegrationEnv,
        tmp_name: &str,
        locator_json: &str,
    ) -> Result<(), InstallError> {
        self.manifest.pending_locator_tmp_name = Some(tmp_name.to_string());
        self.manifest.pending_locator_json = Some(locator_json.to_string());
        let bytes = serde_json::to_vec_pretty(&self.manifest).map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed serializing quarantine manifest pending locator: {e}"),
            )
        })?;
        write_and_verify_quarantine_copy_tracked(
            env,
            &self.manifest.target_dir,
            self.manifest.target_dir_ntfs_id,
            &self.permanent_manifest_path,
            &bytes,
            None,
        )?;
        write_and_verify_quarantine_copy_tracked(
            env,
            &self.manifest.target_dir,
            self.manifest.target_dir_ntfs_id,
            &self.active_marker_path,
            &bytes,
            None,
        )
    }

    /// Called ONLY when the replacement `--repair` transaction has NOT left an active transaction
    /// requiring recovery (`NotMutated` or verified `RolledBack` with no active locator on disk):
    /// restores the quarantined predecessor with checked writes FIRST, then fallibly removes BOTH
    /// `active_marker_path` and `dir_sentinel_path` only after restoration succeeds (`Round-8 B1`,
    /// `Round-11 B2`).
    pub(crate) fn restore_on_abort(
        &mut self,
        env: &dyn OsIntegrationEnv,
    ) -> Result<(), InstallError> {
        if self.disarmed {
            return Ok(());
        }
        self.disarmed = true;
        if let Some((ref loc_path, _)) = self.quarantined_locator
            && matches!(probe_win32_attributes(loc_path)?, PathProbe::Present(_))
        {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Refusing to restore quarantined corrupt locator over an active replacement transaction locator.",
            ));
        }
        if let Some((ref ev_path, ref ev_bytes)) = self.quarantined_evidence {
            write_private_file_atomic(ev_path, ev_bytes)?;
        }
        if let Some((_, ref loc_bytes)) = self.quarantined_locator {
            write_tracked_target_dir_file_atomic(
                env,
                &self.manifest.target_dir,
                self.manifest.target_dir_ntfs_id,
                TX_JOURNAL_FILENAME,
                None,
                loc_bytes,
            )?;
        }
        // Only retire `active_marker_path` & `dir_sentinel_path` AFTER original locator is durably
        // restored (and check deletion errors!). If resuming an earlier interrupted quarantine with
        // no original locator, KEEP BOTH markers intact so startup/recovery STILL enforces RecoveryRequired!
        if self.quarantined_locator.is_some() {
            remove_file_if_exists_with_retry(&self.active_marker_path)?;
            remove_file_if_exists_with_retry(&self.dir_sentinel_path)?;
        }
        Ok(())
    }

    /// Disarm without restoring when a replacement transaction left its own active locator/evidence
    /// (e.g. `IncompleteRollback`, simulated crash, or deferred marker retirement) while PRESERVING
    /// `active_marker_path` intact on disk so startup/recovery NEVER permits mixed-version state!
    pub(crate) fn preserve_active_transaction(&mut self) {
        self.disarmed = true;
    }
}

fn dir_contains_only_allowlisted_regular_files(
    dir: &Path,
    allow_legacy_inno: bool,
) -> Result<bool, InstallError> {
    reject_reparse_points_in_ancestry(dir)?;
    let rd = fs::read_dir(dir).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Unable to inspect temporary directory '{}': {e}",
                dir.display()
            ),
        )
    })?;
    let mut count = 0usize;
    for entry in rd {
        count += 1;
        if count > MAX_CACHE_INSPECT_ENTRIES {
            return Ok(false);
        }
        let entry = entry.map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed enumerating '{}': {e}", dir.display()),
            )
        })?;
        let p = entry.path();
        if reject_reparse_points_in_ancestry(&p).is_err() {
            return Ok(false);
        }
        let ft = entry.file_type().map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed inspecting entry type in '{}': {e}", dir.display()),
            )
        })?;
        if !ft.is_file() {
            return Ok(false);
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_valid_journal_filename(&name, allow_legacy_inno) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn write_and_verify_quarantine_copy(dst: &Path, raw: &[u8]) -> Result<(), InstallError> {
    let expected_sha = sha256_hex_bytes(raw);
    write_private_file_atomic(dst, raw)?;
    let readback = read_private_file_verified(dst, (raw.len() as u64).saturating_add(1))?;
    let actual_sha = sha256_hex_bytes(&readback);
    if readback.len() != raw.len()
        || !constant_time_eq(actual_sha.as_bytes(), expected_sha.as_bytes())
    {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Quarantine archive readback verification failed for '{}'; preserving original transaction data.",
                dst.display()
            ),
        ));
    }
    Ok(())
}

/// Separate trusted `--repair` path for genuinely corrupt/missing locator or transaction evidence
/// (`B1`, `B2`, Finding 2): NEVER runs on transient sharing/ACL/I/O failures, normal setup, or update.
///
/// Enforces:
/// 1. Positive Wisp ownership corroboration (`has_valid_receipt || native_match || legacy_match` —
///    NEVER `wisp.exe` existence alone!).
/// 2. Zero foreign/ambiguous entries: rejects `.wisp-bak-photos` or ANY directory that is not an
///    exact validated `.wisp-stage-<tx_id>` / `.wisp-bak-<tx_id>` corroborated by the locator/evidence
///    for THIS `target_dir_ntfs_id`!
/// 3. Checked SHA-256 readback verification of every archived quarantine copy BEFORE unlinking!
/// 4. Returns a `RepairQuarantineGuard` retaining full restore capability until replacement commits!
pub(crate) fn prepare_repair_corrupt_evidence_quarantine_in_env(
    target_dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<RepairQuarantineGuard, InstallError> {
    enforce_per_user_elevation_policy_in_env(false, env)?;
    let dir = validate_install_dir_path(target_dir)?;
    let _dir_guard = DirectoryHandleGuard::open_verified(&dir)?;
    let actual_dir_id = query_ntfs_object_id(&dir).ok_or_else(|| {
        InstallError::new(
            ExitReason::RecoveryRequired,
            "Unable to query NTFS identity of target directory during corrupt-evidence repair.",
        )
    })?;

    let native_match = env
        .read_native_install_location()
        .is_some_and(|loc| paths_equal_case_insensitive(&loc, &dir));
    let legacy_match = env
        .read_legacy_inno_install_location()
        .is_some_and(|loc| paths_equal_case_insensitive(&loc, &dir));
    let valid_prior_receipt = read_and_validate_receipt(&dir).ok().flatten();
    let has_valid_receipt = valid_prior_receipt.is_some();

    // Positive Wisp installation corroboration required (`B2`: never `wisp.exe` alone!).
    if !has_valid_receipt && !native_match && !legacy_match {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Refusing --repair corrupt-evidence quarantine on '{}' because the directory is not corroborated as a Wisp installation.",
                dir.display()
            ),
        ));
    }

    // Consult any existing validated `active-<dir_key>.json` from an earlier interrupted repair
    // (`Round-8 B1`) so resuming after an 18%/58%/78% abrupt exit recognizes Wisp's own prior
    // corroborated `tx_id` and backup/stage directories!
    let prior_active_quarantine = load_active_quarantine_for_dir(env, &dir)?.map(|(_, m)| m);

    // Inspect locator BEFORE scanning directories so we know whether a corroborated `tx_id` exists
    // bound specifically to `actual_dir_id` (`B1`, `B2`).
    let locator_path = dir.join(TX_JOURNAL_FILENAME);
    let locator_raw: Option<Vec<u8>> = if matches!(
        probe_win32_attributes(&locator_path)?,
        PathProbe::Present(_)
    ) {
        Some(read_regular_file_capped(&locator_path, MAX_LOCATOR_BYTES)?)
    } else {
        None
    };

    let mut corroborated_tx_id: Option<String> = None;
    if let Some(ref raw) = locator_raw
        && let Ok(v) = serde_json::from_slice::<serde_json::Value>(raw)
        && let Some(id_str) = v.get("tx_id").and_then(|x| x.as_str())
        && let Ok(valid_id) = validate_tx_id(id_str)
        && let Some(ntfs_val) = v.get("target_dir_ntfs_id")
        && let Ok(loc_ntfs) = serde_json::from_value::<NtfsObjectId>(ntfs_val.clone())
        && loc_ntfs == actual_dir_id
    {
        corroborated_tx_id = Some(valid_id.to_string());
    }
    if corroborated_tx_id.is_none()
        && let Some(ref pq) = prior_active_quarantine
    {
        corroborated_tx_id = pq.corroborated_tx_id.clone();
    }

    let mut associated_tx_ids: Vec<String> = Vec::new();
    let mut push_unique_tx = |id: &str| {
        if validate_tx_id(id).is_ok() && !associated_tx_ids.iter().any(|x| x == id) {
            associated_tx_ids.push(id.to_string());
        }
    };
    if let Some(ref tx_id) = corroborated_tx_id {
        push_unique_tx(tx_id);
    }
    if let Some(ref pq) = prior_active_quarantine {
        if let Some(ref tx_id) = pq.corroborated_tx_id {
            push_unique_tx(tx_id);
        }
        for id in &pq.associated_tx_ids {
            push_unique_tx(id);
        }
    }

    // Collect independently corroborated per-file digests (NEVER filename-only!) from the valid
    // prior schema-v2 receipt or resumed quarantine manifest (`Round-8 B3`).
    let mut corroborated_temp_digests: Vec<InstalledFileRecord> = Vec::new();
    if let Some(ref r) = valid_prior_receipt
        && r.schema_version == 2
    {
        corroborated_temp_digests.extend(r.files.iter().cloned());
        if let Ok(raw_r) = read_receipt_bytes_bounded(&dir.join(INSTALL_RECEIPT_FILENAME)) {
            corroborated_temp_digests.push(InstalledFileRecord {
                name: INSTALL_RECEIPT_FILENAME.to_string(),
                sha256: sha256_hex_bytes(&raw_r),
                size_bytes: raw_r.len() as u64,
            });
        }
    }
    if let Some(ref pq) = prior_active_quarantine {
        for rec in &pq.corroborated_temp_digests {
            if !corroborated_temp_digests
                .iter()
                .any(|x| x.name.eq_ignore_ascii_case(&rec.name) && x.sha256 == rec.sha256)
            {
                corroborated_temp_digests.push(rec.clone());
            }
        }
    }

    // Round-12 High 3: Reconcile handle-verified tracked `.wisp-tmp-*`/`.wisp-prev-*`/`.wisp-priv-*`
    // crash leftovers BEFORE scanning `dir` so crashed receipt/locator/sentinel atomic writes never
    // permanently block `--repair` (foreign files fail handle verification and stay rejected!).
    let _ = reconcile_tracked_atomic_write_leftovers_in_env(env, &dir)?;

    let rd = fs::read_dir(&dir).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Unable to inspect folder '{}' during corrupt-evidence repair: {e}",
                dir.display()
            ),
        )
    })?;

    let mut corroborated_temp_dirs: Vec<PredecessorTempDirCleanup> = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!(
                    "Failed enumerating '{}' during corrupt-evidence repair: {e}",
                    dir.display()
                ),
            )
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.eq_ignore_ascii_case(TX_JOURNAL_FILENAME)
            || name.eq_ignore_ascii_case(REPAIR_QUARANTINE_SENTINEL_FILENAME)
            || name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME)
            || name.eq_ignore_ascii_case("wisp.exe.old")
            || ALLOWED_PAYLOAD_FILES
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        if legacy_match
            && (name.eq_ignore_ascii_case("unins000.exe")
                || name.eq_ignore_ascii_case("unins000.dat"))
        {
            continue;
        }
        // Round-9 Blocker #2: Accept `.wisp-stage-<id>` / `.wisp-bak-<id>` belonging to ANY
        // transaction ID durably recorded in `associated_tx_ids` (predecessor OR prior aborted
        // replacement registered before dir creation!) when EITHER:
        // 1. An independently persisted private `OwnedTempDirRecord` matches `(id, dir, dir_id, name, ntfs_id)`, OR
        // 2. The directory is completely EMPTY (crash occurred after `create_private_dir` and before
        //    `record_owned_temp_dir`)!
        let matched_tx_id = name
            .strip_prefix(".wisp-stage-")
            .or_else(|| name.strip_prefix(".wisp-bak-"))
            .filter(|suffix| associated_tx_ids.iter().any(|known| known == suffix));
        if let Some(tx_id) = matched_tx_id
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            let p = entry.path();
            reject_reparse_points_in_ancestry(&p)?;
            if let Some((_, id)) =
                verify_owned_temp_dir_record(env, tx_id, &dir, actual_dir_id, &name, &p)?
            {
                corroborated_temp_dirs.push(PredecessorTempDirCleanup {
                    dir_name: name,
                    own_rec_path: None,
                    expected_ntfs_id: id,
                });
                continue;
            }
            let is_empty_dir = fs::read_dir(&p)
                .ok()
                .is_some_and(|mut it| it.next().is_none());
            if is_empty_dir && let Some(id) = query_ntfs_object_id(&p) {
                corroborated_temp_dirs.push(PredecessorTempDirCleanup {
                    dir_name: name,
                    own_rec_path: None,
                    expected_ntfs_id: id,
                });
                continue;
            }
        }
        if is_wisp_atomic_tmp_filename(&name)
            && entry.file_type().is_ok_and(|t| t.is_file())
            && let Some(ref pq) = prior_active_quarantine
            && pq
                .pending_locator_tmp_name
                .as_deref()
                .is_some_and(|recorded| recorded.eq_ignore_ascii_case(&name))
            && let Some(ref expected_locator_json) = pq.pending_locator_json
            && matches!(
                remove_file_if_prefix_matches_verified(
                    &entry.path(),
                    expected_locator_json.as_bytes()
                ),
                Ok(VerifiedDeleteOutcome::Removed | VerifiedDeleteOutcome::Missing)
            )
        {
            continue;
        }
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Refusing --repair corrupt-evidence quarantine on '{}' because uncorroborated entry '{name}' is present.",
                dir.display()
            ),
        ));
    }

    quiesce_running_wisp_in_dir(
        &dir,
        "repair_quarantine_corrupt_evidence",
        Duration::from_secs(8),
        None,
        legacy_match,
    )?;

    let quarantine_dir = env.maintenance_root().join("quarantine");
    create_private_dir(&quarantine_dir, false)?;
    let active_marker_path = active_quarantine_marker_path(env, &dir);
    let stamp = if locator_raw.is_none()
        && let Some(ref pq) = prior_active_quarantine
    {
        pq.quarantine_id.clone()
    } else {
        crate::paths::generate_tx_id()
    };

    let mut quarantined_locator: Option<(PathBuf, Vec<u8>)> = None;
    let mut quarantined_evidence: Option<(PathBuf, Vec<u8>)> = None;
    let mut locator_archive_path: Option<PathBuf> = prior_active_quarantine
        .as_ref()
        .and_then(|pq| pq.locator_archive.clone());
    let mut locator_sha256: Option<String> = prior_active_quarantine
        .as_ref()
        .and_then(|pq| pq.locator_sha256.clone());
    let mut evidence_archive_path: Option<PathBuf> = prior_active_quarantine
        .as_ref()
        .and_then(|pq| pq.evidence_archive.clone());
    let mut evidence_sha256: Option<String> = prior_active_quarantine
        .as_ref()
        .and_then(|pq| pq.evidence_sha256.clone());

    // 1. Archive & verify corrupt evidence ONLY IF corroborated by `actual_dir_id` AND genuinely
    //    corrupt JSON (NEVER delete readable valid evidence on transient errors, `B1`).
    if let Some(ref tx_id) = corroborated_tx_id
        && let Ok(ev_path) = tx_evidence_path_in_env(env, tx_id)
        && matches!(probe_win32_attributes(&ev_path)?, PathProbe::Present(_))
    {
        let ev_raw = read_private_file_verified(&ev_path, MAX_EVIDENCE_BYTES)?;
        let ev_is_corrupt = serde_json::from_slice::<TxEvidence>(&ev_raw).is_err();
        if !ev_is_corrupt {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Protected transaction evidence is syntactically valid; refusing destructive quarantine.",
            ));
        }
        let dst = quarantine_dir.join(format!("evidence-{tx_id}-{stamp}.json"));
        write_and_verify_quarantine_copy_tracked(
            env,
            &dir,
            actual_dir_id,
            &dst,
            &ev_raw,
            Some(&ev_path),
        )?;
        evidence_sha256 = Some(sha256_hex_bytes(&ev_raw));
        evidence_archive_path = Some(dst);
        quarantined_evidence = Some((ev_path, ev_raw));
    }

    // 2. Archive & verify locator copy strictly BEFORE unlinking locator (`B1`).
    if let Some(loc_raw) = locator_raw {
        let dst = quarantine_dir.join(format!("locator-{stamp}.json"));
        write_and_verify_quarantine_copy_tracked(
            env,
            &dir,
            actual_dir_id,
            &dst,
            &loc_raw,
            Some(&locator_path),
        )?;
        locator_sha256 = Some(sha256_hex_bytes(&loc_raw));
        locator_archive_path = Some(dst);
        quarantined_locator = Some((locator_path.clone(), loc_raw));
    }

    // 3. Persist permanent QuarantineManifest, discoverable `active-<dir_key>.json`, AND
    //    in-directory `<dir>\.wisp-repair-active.json` sentinel BEFORE unlinking either original
    //    file so ANY interruption (18%, 58%, 78%) OR loss of one marker remains discoverable by
    //    startup & recovery until replacement DURABLY COMMITS (`Round-8 B1`, `Round-11 B2`)!
    let manifest = QuarantineManifest {
        schema_version: 1,
        quarantine_id: stamp.clone(),
        target_dir: dir.clone(),
        target_dir_ntfs_id: actual_dir_id,
        corroborated_tx_id: corroborated_tx_id.clone(),
        associated_tx_ids,
        locator_archive: locator_archive_path,
        locator_sha256,
        evidence_archive: evidence_archive_path,
        evidence_sha256,
        corroborated_temp_digests: corroborated_temp_digests.clone(),
        pending_locator_tmp_name: None,
        pending_locator_json: None,
        completed: false,
        retired_by_tx_id: None,
        created_at_utc: now_utc_iso8601(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing quarantine manifest: {e}"),
        )
    })?;
    let permanent_manifest_path = quarantine_dir.join(format!("manifest-{stamp}.json"));
    write_and_verify_quarantine_copy_tracked(
        env,
        &dir,
        actual_dir_id,
        &permanent_manifest_path,
        &manifest_bytes,
        None,
    )?;
    write_and_verify_quarantine_copy_tracked(
        env,
        &dir,
        actual_dir_id,
        &active_marker_path,
        &manifest_bytes,
        None,
    )?;
    let dir_sentinel_path = write_and_verify_dir_sentinel(env, &dir, &manifest)?;

    // 4. Unlink corrupt LOCATOR FIRST, then corrupt evidence, ONLY after every archive + dual
    //    quarantine markers passed byte-for-byte SHA-256 readback (`B1`, `Round-11 B2`)!
    if quarantined_locator.is_some() {
        remove_file_if_exists_with_retry(&locator_path)?;
    }
    if let Some((ref ev_path, _)) = quarantined_evidence {
        remove_file_if_exists_with_retry(ev_path)?;
    }

    append_maintenance_log_in_dir(
        &env.logs_root(),
        MaintenanceLogKind::Install,
        corroborated_tx_id.as_deref().unwrap_or("corrupt-repair"),
        "repair_quarantined_corrupt_evidence",
        &format!(
            "Quarantined corrupt transaction locator/evidence in '{}' with reversible guard (quarantine_id={stamp})",
            dir.display()
        ),
        Some(ExitReason::Ok),
        None,
    );

    Ok(RepairQuarantineGuard {
        quarantine_id: stamp,
        active_marker_path,
        dir_sentinel_path,
        permanent_manifest_path,
        manifest,
        quarantined_locator,
        quarantined_evidence,
        corroborated_temp_dirs,
        corroborated_temp_digests,
        corroborated_live_optional_digests: Vec::new(),
        disarmed: false,
    })
}

/// Bounded explicit `--repair` reconciliation when a committed transaction's live installation
/// state diverged before post-commit cleanup (`Round-10 H1`, `Round-11 H3/M1`), OR when an
/// uncommitted transaction carries a confirmed stale `rollback_completed` checkpoint (`Round-11 H5`).
#[allow(clippy::too_many_lines)]
pub(crate) fn prepare_repair_committed_divergence_reconciliation_in_env(
    target_dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<RepairQuarantineGuard, InstallError> {
    prepare_repair_validated_reconciliation_in_env(target_dir, env, true)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn prepare_repair_stale_rollback_checkpoint_reconciliation_in_env(
    target_dir: &Path,
    env: &dyn OsIntegrationEnv,
) -> Result<RepairQuarantineGuard, InstallError> {
    prepare_repair_validated_reconciliation_in_env(target_dir, env, false)
}

#[allow(clippy::too_many_lines)]
fn prepare_repair_validated_reconciliation_in_env(
    target_dir: &Path,
    env: &dyn OsIntegrationEnv,
    expect_committed: bool,
) -> Result<RepairQuarantineGuard, InstallError> {
    enforce_per_user_elevation_policy_in_env(false, env)?;
    let dir = validate_install_dir_path(target_dir)?;
    let _dir_guard = DirectoryHandleGuard::open_verified(&dir)?;
    let actual_dir_id = query_ntfs_object_id(&dir).ok_or_else(|| {
        InstallError::new(
            ExitReason::RecoveryRequired,
            "Unable to query NTFS identity of target directory during repair reconciliation.",
        )
    })?;

    // Reject oversized (>128 KiB) or unsafe live receipts BEFORE mutating/archiving any journal!
    let live_receipt_path = dir.join(INSTALL_RECEIPT_FILENAME);
    if matches!(
        probe_win32_attributes(&live_receipt_path)?,
        PathProbe::Present(_)
    ) {
        let _ = read_receipt_bytes_bounded(&live_receipt_path)?;
    }

    let native_match = env
        .read_native_install_location()
        .is_some_and(|loc| paths_equal_case_insensitive(&loc, &dir));
    let legacy_match = env
        .read_legacy_inno_install_location()
        .is_some_and(|loc| paths_equal_case_insensitive(&loc, &dir));
    let valid_prior_receipt = read_and_validate_receipt(&dir).ok().flatten();
    let has_valid_receipt = valid_prior_receipt.is_some();

    if !has_valid_receipt && !native_match && !legacy_match {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Refusing --repair reconciliation on '{}' because the directory is not corroborated as a Wisp installation.",
                dir.display()
            ),
        ));
    }

    let Some(vt) = ValidatedTransaction::load_for_repair_reconciliation(&dir, env)? else {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            "Transaction journal disappeared before repair reconciliation.",
        ));
    };
    if vt.evidence.target_dir_ntfs_id != actual_dir_id {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            "Transaction journal directory NTFS identity disagrees with target directory.",
        ));
    }
    if expect_committed {
        if !vt.is_committed() {
            return Err(InstallError::new(
                ExitReason::RecoveryRequired,
                "Transaction journal is not a corroborated committed transaction for this directory.",
            ));
        }
    } else if vt.is_committed() || !vt.evidence.rollback_completed {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            "Transaction journal is not a corroborated stale rollback_completed checkpoint for this directory.",
        ));
    }

    let prior_active_quarantine = load_active_quarantine_for_dir(env, &dir)?.map(|(_, m)| m);

    let mut associated_tx_ids: Vec<String> = Vec::new();
    let mut push_unique_tx = |id: &str| {
        if validate_tx_id(id).is_ok() && !associated_tx_ids.iter().any(|x| x == id) {
            associated_tx_ids.push(id.to_string());
        }
    };
    push_unique_tx(&vt.evidence.tx_id);
    for pdir in &vt.evidence.predecessor_cleanup_dirs {
        if let Some(id) = pdir
            .dir_name
            .strip_prefix(".wisp-stage-")
            .or_else(|| pdir.dir_name.strip_prefix(".wisp-bak-"))
        {
            push_unique_tx(id);
        }
    }
    if let Some(ref pq) = prior_active_quarantine {
        if let Some(ref tx_id) = pq.corroborated_tx_id {
            push_unique_tx(tx_id);
        }
        for id in &pq.associated_tx_ids {
            push_unique_tx(id);
        }
    }

    // `corroborated_temp_digests`: authorized ONLY for removing verified files inside
    // `.wisp-stage-*` and `.wisp-bak-*` temp dirs!
    let mut corroborated_temp_digests: Vec<InstalledFileRecord> = Vec::new();
    let mut push_unique_digest = |rec: InstalledFileRecord| {
        if !corroborated_temp_digests
            .iter()
            .any(|x| x.name.eq_ignore_ascii_case(&rec.name) && x.sha256 == rec.sha256)
        {
            corroborated_temp_digests.push(rec);
        }
    };
    for rec in &vt.evidence.staged_digests {
        push_unique_digest(rec.clone());
    }
    for rec in &vt.validated_backups {
        push_unique_digest(InstalledFileRecord {
            name: rec.name.clone(),
            sha256: rec.sha256.clone(),
            size_bytes: rec.size_bytes,
        });
    }
    for rec in &vt.evidence.predecessor_cleanup_digests {
        push_unique_digest(rec.clone());
    }
    if let Some(ref r) = valid_prior_receipt
        && r.schema_version == 2
    {
        for rec in &r.files {
            push_unique_digest(rec.clone());
        }
        if let Ok(raw_r) = read_receipt_bytes_bounded(&live_receipt_path) {
            push_unique_digest(InstalledFileRecord {
                name: INSTALL_RECEIPT_FILENAME.to_string(),
                sha256: sha256_hex_bytes(&raw_r),
                size_bytes: raw_r.len() as u64,
            });
        }
    }
    if let Some(ref pq) = prior_active_quarantine {
        for rec in &pq.corroborated_temp_digests {
            push_unique_digest(rec.clone());
        }
    }

    // Round-11 M1: ONLY committed `staged_digests` represent the installed committed payload!
    // NEVER include pre-commit `validated_backups` or predecessor temp digests in live optional-file
    // ownership corroboration (and for stale rollback checkpoints, grant NO extra live optional
    // overwrite rights beyond what a valid live schema-v2 `prev_receipt` proves)!
    let corroborated_live_optional_digests = if expect_committed {
        vt.evidence.staged_digests.clone()
    } else {
        Vec::new()
    };

    // Round-12 High 3: Reconcile handle-verified tracked `.wisp-tmp-*`/`.wisp-prev-*`/`.wisp-priv-*`
    // crash leftovers BEFORE scanning `dir`!
    let _ = reconcile_tracked_atomic_write_leftovers_in_env(env, &dir)?;

    let rd = fs::read_dir(&dir).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Unable to inspect folder '{}' during repair reconciliation: {e}",
                dir.display()
            ),
        )
    })?;
    let mut corroborated_temp_dirs: Vec<PredecessorTempDirCleanup> = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!(
                    "Failed enumerating '{}' during repair reconciliation: {e}",
                    dir.display()
                ),
            )
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.eq_ignore_ascii_case(TX_JOURNAL_FILENAME)
            || name.eq_ignore_ascii_case(REPAIR_QUARANTINE_SENTINEL_FILENAME)
            || name.eq_ignore_ascii_case(INSTALL_RECEIPT_FILENAME)
            || name.eq_ignore_ascii_case("wisp.exe.old")
            || ALLOWED_PAYLOAD_FILES
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&name))
        {
            continue;
        }
        if legacy_match
            && (name.eq_ignore_ascii_case("unins000.exe")
                || name.eq_ignore_ascii_case("unins000.dat"))
        {
            continue;
        }
        let matched_tx_id = name
            .strip_prefix(".wisp-stage-")
            .or_else(|| name.strip_prefix(".wisp-bak-"))
            .filter(|suffix| associated_tx_ids.iter().any(|known| known == suffix));
        if let Some(tx_id) = matched_tx_id
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            let p = entry.path();
            reject_reparse_points_in_ancestry(&p)?;
            if let Some((_, id)) =
                verify_owned_temp_dir_record(env, tx_id, &dir, actual_dir_id, &name, &p)?
            {
                corroborated_temp_dirs.push(PredecessorTempDirCleanup {
                    dir_name: name,
                    own_rec_path: None,
                    expected_ntfs_id: id,
                });
                continue;
            }
            let is_empty_dir = fs::read_dir(&p)
                .ok()
                .is_some_and(|mut it| it.next().is_none());
            if is_empty_dir && let Some(id) = query_ntfs_object_id(&p) {
                corroborated_temp_dirs.push(PredecessorTempDirCleanup {
                    dir_name: name,
                    own_rec_path: None,
                    expected_ntfs_id: id,
                });
                continue;
            }
        }
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Refusing --repair reconciliation on '{}' because uncorroborated entry '{name}' is present.",
                dir.display()
            ),
        ));
    }

    // Preserve any committed retired-executable reap obligation before archiving committed evidence.
    if expect_committed
        && let Some(ref ret) = vt.validated_retired_exe
        && matches!(
            probe_win32_attributes(&ret.retired_path)?,
            PathProbe::Present(_)
        )
    {
        reject_reparse_points_in_ancestry(&ret.retired_path)?;
        verify_existing_file_safe_to_mutate(&ret.retired_path)?;
        let actual_id = query_ntfs_object_id(&ret.retired_path).ok_or_else(|| {
            InstallError::new(
                ExitReason::RecoveryRequired,
                "Unable to query NTFS ID of committed retired executable during repair reconciliation.",
            )
        })?;
        let (actual_sha, actual_size) = sha256_hex_file(&ret.retired_path)?;
        if constant_time_eq(actual_sha.as_bytes(), ret.sha256.as_bytes())
            && actual_size == ret.size_bytes
            && ret.ntfs_id.is_none_or(|want| want == actual_id)
        {
            let _ = record_pending_reap(
                env,
                &PendingReapRecord {
                    schema_version: 2,
                    tx_id: vt.evidence.tx_id.clone(),
                    committed: true,
                    target_dir: vt.target_dir.clone(),
                    retired_file: ret.retired_path.clone(),
                    expected_sha256: ret.sha256.clone(),
                    expected_size_bytes: ret.size_bytes,
                    ntfs_id: actual_id,
                    parent_identity: ret.parent_identity,
                    created_at_utc: now_utc_iso8601(),
                },
            )?;
        }
    }

    quiesce_running_wisp_in_dir(
        &dir,
        if expect_committed {
            "repair_reconcile_committed_divergence"
        } else {
            "repair_reconcile_stale_rollback_checkpoint"
        },
        Duration::from_secs(8),
        None,
        legacy_match,
    )?;

    let quarantine_dir = env.maintenance_root().join("quarantine");
    create_private_dir(&quarantine_dir, false)?;
    let active_marker_path = active_quarantine_marker_path(env, &dir);
    let stamp = prior_active_quarantine
        .as_ref()
        .map(|pq| pq.quarantine_id.clone())
        .unwrap_or_else(crate::paths::generate_tx_id);

    let loc_raw = read_regular_file_capped(&vt.locator_path, MAX_LOCATOR_BYTES)?;
    let ev_raw = read_private_file_verified(&vt.evidence_path, MAX_EVIDENCE_BYTES)?;
    let tag = if expect_committed {
        "diverged"
    } else {
        "stale-checkpoint"
    };

    let loc_archive = quarantine_dir.join(format!("locator-{tag}-{stamp}.json"));
    write_and_verify_quarantine_copy_tracked(
        env,
        &dir,
        actual_dir_id,
        &loc_archive,
        &loc_raw,
        Some(&vt.locator_path),
    )?;
    let ev_archive =
        quarantine_dir.join(format!("evidence-{tag}-{}-{stamp}.json", vt.evidence.tx_id));
    write_and_verify_quarantine_copy_tracked(
        env,
        &dir,
        actual_dir_id,
        &ev_archive,
        &ev_raw,
        Some(&vt.evidence_path),
    )?;

    let manifest = QuarantineManifest {
        schema_version: 1,
        quarantine_id: stamp.clone(),
        target_dir: dir.clone(),
        target_dir_ntfs_id: actual_dir_id,
        corroborated_tx_id: Some(vt.evidence.tx_id.clone()),
        associated_tx_ids,
        locator_archive: Some(loc_archive),
        locator_sha256: Some(sha256_hex_bytes(&loc_raw)),
        evidence_archive: Some(ev_archive),
        evidence_sha256: Some(sha256_hex_bytes(&ev_raw)),
        corroborated_temp_digests: corroborated_temp_digests.clone(),
        pending_locator_tmp_name: None,
        pending_locator_json: None,
        completed: false,
        retired_by_tx_id: None,
        created_at_utc: now_utc_iso8601(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing reconciliation quarantine manifest: {e}"),
        )
    })?;
    let permanent_manifest_path = quarantine_dir.join(format!("manifest-{stamp}.json"));
    write_and_verify_quarantine_copy_tracked(
        env,
        &dir,
        actual_dir_id,
        &permanent_manifest_path,
        &manifest_bytes,
        None,
    )?;
    write_and_verify_quarantine_copy_tracked(
        env,
        &dir,
        actual_dir_id,
        &active_marker_path,
        &manifest_bytes,
        None,
    )?;
    let dir_sentinel_path = write_and_verify_dir_sentinel(env, &dir, &manifest)?;

    remove_file_if_exists_with_retry(&vt.locator_path)?;
    remove_file_if_exists_with_retry(&vt.evidence_path)?;

    append_maintenance_log_in_dir(
        &env.logs_root(),
        MaintenanceLogKind::Install,
        &vt.evidence.tx_id,
        if expect_committed {
            "repair_reconciled_committed_divergence"
        } else {
            "repair_reconciled_stale_rollback_checkpoint"
        },
        &format!(
            "Archived {tag} journal in '{}' for bounded --repair reconciliation (quarantine_id={stamp})",
            dir.display()
        ),
        Some(ExitReason::Ok),
        None,
    );

    Ok(RepairQuarantineGuard {
        quarantine_id: stamp,
        active_marker_path,
        dir_sentinel_path,
        permanent_manifest_path,
        manifest,
        quarantined_locator: Some((vt.locator_path, loc_raw)),
        quarantined_evidence: Some((vt.evidence_path, ev_raw)),
        corroborated_temp_dirs,
        corroborated_temp_digests,
        corroborated_live_optional_digests,
        disarmed: false,
    })
}

/// Durable bounded retry record for quarantined predecessor temporary directories whose cleanup
/// hit a transient sharing/IO lock during committed finalization (`Round-10 M1`).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct PendingPredecessorCleanupRecord {
    schema_version: u32,
    target_dir: PathBuf,
    target_dir_ntfs_id: NtfsObjectId,
    dir_name: String,
    expected_ntfs_id: NtfsObjectId,
    expected_digests: Vec<InstalledFileRecord>,
    created_at_utc: String,
}

fn pending_predecessor_cleanup_dir_in_env(env: &dyn OsIntegrationEnv) -> PathBuf {
    env.maintenance_root().join("pending-cleanup")
}

fn pending_predecessor_cleanup_record_path(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
    dir_name: &str,
) -> PathBuf {
    let key_src = format!(
        "{}|{}",
        normalize_win_path_key(target_dir),
        dir_name.to_ascii_lowercase()
    );
    let key = &sha256_hex_bytes(key_src.as_bytes())[..24];
    pending_predecessor_cleanup_dir_in_env(env).join(format!("{key}.json"))
}

fn save_pending_predecessor_cleanup_record(
    env: &dyn OsIntegrationEnv,
    target_dir: &Path,
    target_dir_ntfs_id: NtfsObjectId,
    dir_name: &str,
    expected_ntfs_id: NtfsObjectId,
    expected_digests: &[InstalledFileRecord],
) -> Result<(), InstallError> {
    let valid_name = dir_name
        .strip_prefix(".wisp-stage-")
        .or_else(|| dir_name.strip_prefix(".wisp-bak-"))
        .is_some_and(|rest| validate_tx_id(rest).is_ok());
    if !valid_name {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!("Refusing to queue invalid predecessor cleanup directory '{dir_name}'."),
        ));
    }
    let root = pending_predecessor_cleanup_dir_in_env(env);
    create_private_dir(&root, false)?;
    let path = pending_predecessor_cleanup_record_path(env, target_dir, dir_name);
    let rec = PendingPredecessorCleanupRecord {
        schema_version: 1,
        target_dir: target_dir.to_path_buf(),
        target_dir_ntfs_id,
        dir_name: dir_name.to_string(),
        expected_ntfs_id,
        expected_digests: expected_digests.to_vec(),
        created_at_utc: now_utc_iso8601(),
    };
    let bytes = serde_json::to_vec_pretty(&rec).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing pending predecessor cleanup record: {e}"),
        )
    })?;
    if bytes.len() as u64 > MAX_PENDING_CLEANUP_BYTES {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Pending predecessor cleanup record ({} bytes) exceeds cap ({MAX_PENDING_CLEANUP_BYTES} bytes).",
                bytes.len()
            ),
        ));
    }
    write_private_file_atomic(&path, &bytes)
}

/// Drain pending predecessor temp-dir cleanup records when the caller ALREADY holds `MaintenanceLock`
/// (e.g., startup committed cleanup, transaction recovery, or repair/update entry, `Round-10 M1`).
pub(crate) fn process_pending_predecessor_cleanup_locked_in_env(
    env: &dyn OsIntegrationEnv,
    deadline: Instant,
) -> usize {
    let dir = pending_predecessor_cleanup_dir_in_env(env);
    if !dir.is_dir() || reject_reparse_points_in_ancestry(&dir).is_err() {
        return 0;
    }
    let Ok(rd) = fs::read_dir(&dir) else {
        return 0;
    };
    // Round-11 M3: Scan deterministically with a round-robin cursor and count ONLY parsed
    // executable records toward the 16-item work cap so a batch of unreadable/locked files ahead
    // in directory order NEVER starves valid unlocked cleanup records behind them!
    let mut json_paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
        .take(512)
        .collect();
    if json_paths.is_empty() {
        return 0;
    }
    json_paths.sort();
    let total = json_paths.len();
    let start_idx = PENDING_CLEANUP_CURSOR.fetch_add(1, Ordering::Relaxed) % total;
    let mut cleaned = 0usize;
    let mut attempted = 0usize;
    for offset in 0..total {
        if attempted >= 16 || Instant::now() >= deadline {
            break;
        }
        let p = &json_paths[(start_idx + offset) % total];
        let Ok(raw) = read_private_file_verified(p, MAX_PENDING_CLEANUP_BYTES) else {
            continue;
        };
        let Ok(rec): Result<PendingPredecessorCleanupRecord, _> = serde_json::from_slice(&raw)
        else {
            continue;
        };
        if rec.schema_version != 1 {
            continue;
        }
        attempted += 1;
        let Some(pred_tx_id) = rec
            .dir_name
            .strip_prefix(".wisp-stage-")
            .or_else(|| rec.dir_name.strip_prefix(".wisp-bak-"))
            .filter(|id| validate_tx_id(id).is_ok())
        else {
            let _ = remove_file_if_exists_with_retry_until(p, Some(deadline));
            continue;
        };
        let Ok(valid_dir) = validate_install_dir_path(&rec.target_dir) else {
            continue;
        };
        match probe_win32_attributes(&valid_dir) {
            Ok(PathProbe::Missing) => {
                if clear_verified_owned_temp_dir_record_until(
                    env,
                    pred_tx_id,
                    &valid_dir,
                    rec.target_dir_ntfs_id,
                    &rec.dir_name,
                    rec.expected_ntfs_id,
                    Some(deadline),
                )
                .is_ok()
                    && remove_file_if_exists_with_retry_until(p, Some(deadline)).is_ok()
                {
                    cleaned += 1;
                }
                continue;
            }
            Err(_) => continue,
            Ok(PathProbe::Present(_)) => {}
        }
        let Some(actual_dir_id) = query_ntfs_object_id(&valid_dir) else {
            continue;
        };
        if actual_dir_id != rec.target_dir_ntfs_id {
            let _ = remove_file_if_exists_with_retry_until(p, Some(deadline));
            continue;
        }
        let tmp_path = valid_dir.join(&rec.dir_name);
        match probe_win32_attributes(&tmp_path) {
            Ok(PathProbe::Missing) => {
                // Round-11 M2 + Round-12 Medium 1: Only retire pending record once the
                // `OwnedTempDirRecord` is ALSO cleanly cleared within `deadline`!
                if clear_verified_owned_temp_dir_record_until(
                    env,
                    pred_tx_id,
                    &valid_dir,
                    rec.target_dir_ntfs_id,
                    &rec.dir_name,
                    rec.expected_ntfs_id,
                    Some(deadline),
                )
                .is_ok()
                    && remove_file_if_exists_with_retry_until(p, Some(deadline)).is_ok()
                {
                    cleaned += 1;
                }
                continue;
            }
            Err(_) => continue,
            Ok(PathProbe::Present(_)) => {}
        }
        let Some(actual_tmp_id) = query_ntfs_object_id(&tmp_path) else {
            continue;
        };
        if actual_tmp_id != rec.expected_ntfs_id {
            let _ = remove_file_if_exists_with_retry_until(p, Some(deadline));
            continue;
        }
        let expected: Vec<(&str, &str, u64)> = rec
            .expected_digests
            .iter()
            .map(|r| (r.name.as_str(), r.sha256.as_str(), r.size_bytes))
            .collect();
        match remove_dir_entries_verified_until(&tmp_path, &expected, Some(deadline)) {
            Ok((removed, _)) => {
                if removed
                    && clear_verified_owned_temp_dir_record_until(
                        env,
                        pred_tx_id,
                        &valid_dir,
                        rec.target_dir_ntfs_id,
                        &rec.dir_name,
                        rec.expected_ntfs_id,
                        Some(deadline),
                    )
                    .is_err()
                {
                    // Ownership record still transiently locked or deadline hit -> retain retry record!
                    continue;
                }
                if remove_file_if_exists_with_retry_until(p, Some(deadline)).is_ok() {
                    cleaned += 1;
                }
            }
            Err(_) => {
                // Still locked transiently or deadline hit -> preserve retry record for next pass!
            }
        }
    }
    cleaned
}

/// Standalone `MaintenanceLock`-acquiring entry point for bounded pending predecessor cleanup
/// (called from `cleanup_staging_lifecycle_bounded_in_env`, `Round-10 M1`).
pub fn process_pending_predecessor_cleanup_bounded_in_env(
    env: &dyn OsIntegrationEnv,
    deadline: Instant,
) -> usize {
    let dir = pending_predecessor_cleanup_dir_in_env(env);
    if !dir.is_dir() || reject_reparse_points_in_ancestry(&dir).is_err() {
        return 0;
    }
    let Ok(_maint_lock) =
        MaintenanceLock::try_acquire_in_dir(&env.maintenance_root(), "pending-cleanup", "cleanup")
    else {
        return 0;
    };
    process_pending_predecessor_cleanup_locked_in_env(env, deadline)
}

/// Remove ONLY verified files matching `(name, sha256, size_bytes)` inside an active transaction
/// backup or staging directory, preserving any unrelated user files untouched, and remove the
/// directory ONLY if it is completely empty (`B3`: replaces blind `fs::remove_dir_all`!).
pub(crate) fn remove_dir_entries_verified(
    dir: &Path,
    expected_files: &[(&str, &str, u64)],
) -> Result<(bool, Vec<String>), InstallError> {
    remove_dir_entries_verified_until(dir, expected_files, None)
}

fn remove_dir_entries_verified_until(
    dir: &Path,
    expected_files: &[(&str, &str, u64)],
    deadline: Option<Instant>,
) -> Result<(bool, Vec<String>), InstallError> {
    if matches!(probe_win32_attributes(dir)?, PathProbe::Missing) {
        return Ok((true, Vec::new()));
    }
    reject_reparse_points_in_ancestry(dir)?;
    let rd = fs::read_dir(dir).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Failed enumerating temporary directory '{}': {e}",
                dir.display()
            ),
        )
    })?;
    let mut warnings = Vec::new();
    let mut kept_unexpected = false;
    for entry in rd {
        if deadline.is_some_and(|dl| Instant::now() >= dl) {
            return Err(InstallError::new(
                ExitReason::FilesystemFailed,
                format!(
                    "Cleanup deadline expired while removing entries in '{}'.",
                    dir.display()
                ),
            ));
        }
        let entry = entry.map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed reading entry in '{}': {e}", dir.display()),
            )
        })?;
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if reject_reparse_points_in_ancestry(&p).is_err()
            || !entry.file_type().is_ok_and(|t| t.is_file())
        {
            kept_unexpected = true;
            warnings.push(format!(
                "Preserved unexpected non-file entry '{name}' inside '{}'.",
                dir.display()
            ));
            continue;
        }
        let matching_digests: Vec<(&str, u64)> = expected_files
            .iter()
            .filter(|(n, _, _)| n.eq_ignore_ascii_case(&name))
            .map(|(_, sha, sz)| (*sha, *sz))
            .collect();
        if matching_digests.is_empty() {
            kept_unexpected = true;
            warnings.push(format!(
                "Preserved unowned file '{name}' inside '{}'.",
                dir.display()
            ));
            continue;
        }
        // Round-10 M1 + Round-11 B1 + Round-12 Medium 1: Handle-bound write-exclusive digest
        // verification and deletion bounded by optional `deadline`!
        match remove_file_if_digest_matches_verified_until(&p, &matching_digests, deadline) {
            Ok(VerifiedDeleteOutcome::Removed | VerifiedDeleteOutcome::Missing) => {}
            Ok(VerifiedDeleteOutcome::PreservedDifferent) => {
                kept_unexpected = true;
                warnings.push(format!(
                    "Preserved modified file '{name}' inside '{}' whose contents did not match transaction inventory.",
                    dir.display()
                ));
            }
            Err(e) if e.reason == ExitReason::FilesystemFailed => return Err(e),
            Err(_) => {
                kept_unexpected = true;
                warnings.push(format!(
                    "Preserved non-regular or unverified file '{name}' inside '{}'.",
                    dir.display()
                ));
            }
        }
    }
    if kept_unexpected {
        return Ok((false, warnings));
    }
    match fs::remove_dir(dir) {
        Ok(()) => Ok((true, warnings)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((true, warnings)),
        Err(e) => Err(InstallError::new(
            ExitReason::FilesystemFailed,
            format!(
                "Failed removing empty temporary directory '{}': {e}",
                dir.display()
            ),
        )),
    }
}

pub(crate) fn remove_dir_if_empty_safe(dir: &Path) -> Result<bool, InstallError> {
    if matches!(probe_win32_attributes(dir)?, PathProbe::Missing) {
        return Ok(true);
    }
    reject_reparse_points_in_ancestry(dir)?;
    if fs::read_dir(dir)
        .ok()
        .is_some_and(|mut it| it.next().is_none())
    {
        match fs::remove_dir(dir) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed removing empty directory '{}': {e}", dir.display()),
            )),
        }
    } else {
        Ok(false)
    }
}

// ── Committed Durable Pending Retired-Executable Cleanup (`B2`, `H28`, `M24`, `M33`) ────────

/// Schema-v2 pending retired-executable reap record written strictly AFTER commit and bound to
/// `(tx_id, committed, target_dir, derived retired_file, ntfs_id, sha256, size_bytes)` (`B2`, `H28`, Findings 1 & 5).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct PendingReapRecord {
    pub schema_version: u32,
    pub tx_id: String,
    pub committed: bool,
    pub target_dir: PathBuf,
    pub retired_file: PathBuf,
    pub expected_sha256: String,
    pub expected_size_bytes: u64,
    pub ntfs_id: NtfsObjectId,
    pub parent_identity: Option<ProcessIdentity>,
    pub created_at_utc: String,
}

#[must_use]
pub fn pending_reap_dir_in_env(env: &dyn OsIntegrationEnv) -> PathBuf {
    env.maintenance_root().join("pending-reap")
}

pub fn record_pending_reap(
    env: &dyn OsIntegrationEnv,
    record: &PendingReapRecord,
) -> Result<PathBuf, InstallError> {
    if record.schema_version != 2 || !record.committed {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Pending reap record must be schema_version 2 and bound to a committed transaction.",
        ));
    }
    let tx_id = validate_tx_id(&record.tx_id)?;
    let (expected_path, _) = derive_retired_exe_path(env, &record.target_dir, tx_id)?;
    if !paths_equal_case_insensitive(&record.retired_file, &expected_path) {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Pending reap target path does not match derived non-prunable retirement location.",
        ));
    }
    let dir = pending_reap_dir_in_env(env);
    create_private_dir(&dir, false)?;
    let path = dir.join(format!("{tx_id}.json"));
    let bytes = serde_json::to_vec_pretty(record).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing pending-reap record: {e}"),
        )
    })?;
    write_private_file_atomic(&path, &bytes)?;
    Ok(path)
}

#[must_use]
pub fn validate_retired_exe_filename_for_tx(path: &Path, tx_id: &str) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == format!("retired-wisp-{tx_id}.exe") || name == format!(".wisp-retired-{tx_id}.exe")
}

pub fn execute_pending_reap_record(
    record_path: &Path,
    wait_timeout: Duration,
) -> Result<(), InstallError> {
    execute_pending_reap_record_in_env(record_path, &RealWindowsEnv, wait_timeout)
}

/// Complete a single committed pending retired-executable reap after verifying handle-bound
/// private ACLs, derived retirement parent, independent commit obligation, verified parent exit
/// (failing closed on access errors!), NTFS file ID, and SHA-256 (`H28`, Findings 1 & 5).
pub fn execute_pending_reap_record_in_env(
    record_path: &Path,
    env: &dyn OsIntegrationEnv,
    wait_timeout: Duration,
) -> Result<(), InstallError> {
    execute_pending_reap_record_in_env_until(record_path, env, wait_timeout, None)
}

fn execute_pending_reap_record_in_env_until(
    record_path: &Path,
    env: &dyn OsIntegrationEnv,
    wait_timeout: Duration,
    deadline: Option<Instant>,
) -> Result<(), InstallError> {
    let stem = record_path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_suffix(".json"))
        .ok_or_else(|| {
            InstallError::new(
                ExitReason::OwnershipFailed,
                "Pending-reap record must be a <tx_id>.json file.",
            )
        })?;
    let expected_tx_id = validate_tx_id(stem)?;

    // Verify owner (`TokenUser`) and closed-set protected DACL on the open handle before decoding!
    let raw_bytes = read_private_file_verified(record_path, MAX_REAP_RECORD_BYTES)?;
    let rec: PendingReapRecord = serde_json::from_slice(&raw_bytes).map_err(|e| {
        InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Malformed pending-reap record '{}': {e}",
                record_path.display()
            ),
        )
    })?;
    if rec.schema_version != 2
        || !rec.committed
        || rec.tx_id != expected_tx_id
        || !is_lower_sha256_hex(&rec.expected_sha256)
        || rec.expected_size_bytes == 0
    {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Pending-reap record failed commit, schema, or tx_id binding checks.",
        ));
    }

    // Independently derive the expected non-prunable retirement location (`Finding 5`).
    let (expected_retired_path, _) = derive_retired_exe_path(env, &rec.target_dir, expected_tx_id)?;
    if !paths_equal_case_insensitive(&rec.retired_file, &expected_retired_path) {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            format!(
                "Refusing to reap retired file '{}' outside derived retirement path.",
                rec.retired_file.display()
            ),
        ));
    }

    // Independent commit & full-field corroboration (`M1`): if `tx-evidence/<tx_id>.json` still
    // exists, correlate schema, generation, tx_id, operation, phase, target_dir, and retired_exe!
    // (When `tx-evidence/<tx_id>.json` was already cleaned up post-commit, proceed normally.)
    let ev_path = tx_evidence_path_in_env(env, expected_tx_id)?;
    if matches!(probe_win32_attributes(&ev_path)?, PathProbe::Present(_)) {
        let ev_bytes = read_private_file_verified(&ev_path, MAX_EVIDENCE_BYTES)?;
        let ev: TxEvidence = serde_json::from_slice(&ev_bytes).map_err(|_| {
            InstallError::new(
                ExitReason::RecoveryRequired,
                "Unable to parse transaction evidence during pending reap; refusing reap.",
            )
        })?;
        let retired_matches = ev.retired_exe.as_ref().is_some_and(|ret| {
            ret.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME)
                && ret.parent_identity == rec.parent_identity
                && paths_equal_case_insensitive(&ret.retired_path, &rec.retired_file)
                && constant_time_eq(ret.sha256.as_bytes(), rec.expected_sha256.as_bytes())
                && ret.size_bytes == rec.expected_size_bytes
                && ret.ntfs_id == Some(rec.ntfs_id)
        });
        if !matches!(ev.schema_version, 2..=4)
            || ev.generation == 0
            || !ev.committed
            || ev.phase != TxPhase::Committed
            || ev.tx_id != expected_tx_id
            || ev.operation != TxOperation::Uninstall
            || !paths_equal_case_insensitive(Path::new(&ev.target_dir), &rec.target_dir)
            || !retired_matches
        {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Refusing to reap retired executable whose coexisting transaction evidence disagrees with the pending-reap record.",
            ));
        }
    }

    if let Some(parent) = rec.parent_identity {
        wait_for_process_identity_to_exit(parent, wait_timeout)?;
    }
    if deadline.is_some_and(|dl| Instant::now() >= dl) {
        return Err(InstallError::new(
            ExitReason::FilesystemFailed,
            "Pending reap deadline expired before deleting retired executable.",
        ));
    }
    // Round-12 High 2 & Medium 1: Handle-bound write+delete-exclusive verification of BOTH NTFS
    // file ID AND exact `(sha256, size_bytes)` on EVERY retry attempt within `deadline`!
    // Retain `record_path` on ANY mismatch (`PreservedDifferent`) or transient sharing/deadline error!
    let expected = [(rec.expected_sha256.as_str(), rec.expected_size_bytes)];
    match remove_file_if_identity_and_digest_matches_verified_until(
        &rec.retired_file,
        Some(rec.ntfs_id),
        &expected,
        deadline,
    )? {
        VerifiedDeleteOutcome::Removed | VerifiedDeleteOutcome::Missing => {}
        VerifiedDeleteOutcome::PreservedDifferent => {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Retired executable NTFS file ID or digest does not match pending-reap record; preserving file and pending record.",
            ));
        }
    }
    remove_file_if_exists_with_retry_until(record_path, deadline)?;
    Ok(())
}

/// Drain pending retired-executable reaps within strict count, per-record wait, AND total
/// monotonic time budgets (`M33`, Finding 14, `Round-12 Medium 1`).
pub fn process_pending_reaps_bounded_in_env(
    env: &dyn OsIntegrationEnv,
    max_records: usize,
    per_record_wait: Duration,
    deadline: Instant,
) -> usize {
    let dir = pending_reap_dir_in_env(env);
    if !dir.is_dir() || reject_reparse_points_in_ancestry(&dir).is_err() {
        return 0;
    }
    let Ok(rd) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut json_paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
        .take(512)
        .collect();
    if json_paths.is_empty() {
        return 0;
    }
    json_paths.sort();
    let total = json_paths.len();
    let start_idx = PENDING_REAP_CURSOR.fetch_add(1, Ordering::Relaxed) % total;
    let mut cleaned = 0usize;
    for (attempted, offset) in (0..total).enumerate() {
        if attempted >= max_records || Instant::now() >= deadline {
            break;
        }
        let p = &json_paths[(start_idx + offset) % total];
        let remaining = deadline.saturating_duration_since(Instant::now());
        let wait = per_record_wait.min(remaining);
        if execute_pending_reap_record_in_env_until(p, env, wait, Some(deadline)).is_ok() {
            cleaned += 1;
        }
    }
    cleaned
}

/// Dedicated unbounded pending-reap completion path for large retired executables whose SHA-256
/// verification exceeds the bounded startup budget (`Round-13 Medium 3`).
pub fn process_pending_reaps_unbounded_in_env(
    env: &dyn OsIntegrationEnv,
    max_records: usize,
    per_record_wait: Duration,
) -> usize {
    let dir = pending_reap_dir_in_env(env);
    if !dir.is_dir() || reject_reparse_points_in_ancestry(&dir).is_err() {
        return 0;
    }
    let Ok(rd) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut json_paths: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        })
        .take(512)
        .collect();
    if json_paths.is_empty() {
        return 0;
    }
    json_paths.sort();
    let total = json_paths.len();
    let start_idx = PENDING_REAP_CURSOR.fetch_add(1, Ordering::Relaxed) % total;
    let mut cleaned = 0usize;
    for (attempted, offset) in (0..total).enumerate() {
        if attempted >= max_records {
            break;
        }
        let p = &json_paths[(start_idx + offset) % total];
        if execute_pending_reap_record_in_env_until(p, env, per_record_wait, None).is_ok() {
            cleaned += 1;
        }
    }
    cleaned
}

// ── Strict Lock-Coordinated, Evidence-Vetoed, Time-Bounded Staging Cleanup (`H17`, `H27`, `M33`) ──

/// Fast bounded staging cleanup safe to run on a non-elevated startup background worker
/// (strict item + monotonic elapsed-time budget, zero elevated mutation, Findings 10 & 14).
pub fn cleanup_staging_lifecycle_startup(keep_tx_id: Option<&str>) {
    if RealWindowsEnv.is_process_elevated().unwrap_or(true) {
        return;
    }
    cleanup_staging_lifecycle_bounded_in_env(
        keep_tx_id,
        &RealWindowsEnv,
        4,
        Duration::ZERO,
        Duration::from_millis(1500),
    );
}

/// Prune completed/abandoned Wisp transaction staging directories using the production Windows env.
pub fn cleanup_staging_lifecycle(keep_tx_id: Option<&str>) {
    cleanup_staging_lifecycle_in_env(keep_tx_id, &RealWindowsEnv);
}

/// Prune ONLY strictly owned Wisp transaction directories while coordinating under `TxRegistryLock`,
/// respecting uncommitted `TxEvidence` hard vetoes, active leases/owners, and time budgets (`H27`, Findings 1, 12, 14).
pub fn cleanup_staging_lifecycle_in_env(keep_tx_id: Option<&str>, env: &dyn OsIntegrationEnv) {
    cleanup_staging_lifecycle_bounded_in_env(
        keep_tx_id,
        env,
        16,
        Duration::from_millis(500),
        Duration::from_secs(15),
    );
}

pub fn cleanup_staging_lifecycle_bounded_in_env(
    keep_tx_id: Option<&str>,
    env: &dyn OsIntegrationEnv,
    max_reaps: usize,
    reap_wait: Duration,
    max_elapsed: Duration,
) {
    if env.is_process_elevated().unwrap_or(true) {
        return;
    }
    let deadline = Instant::now() + max_elapsed;
    let _ = process_pending_reaps_bounded_in_env(env, max_reaps, reap_wait, deadline);
    if Instant::now() >= deadline {
        return;
    }
    let _ = process_pending_shortcuts_bounded_in_env(env, deadline);
    if Instant::now() >= deadline {
        return;
    }
    let _ = process_pending_predecessor_cleanup_bounded_in_env(env, deadline);
    if Instant::now() >= deadline {
        return;
    }
    prune_root_transactions(
        env,
        &env.updates_root(),
        keep_tx_id,
        2,
        Duration::from_secs(3600),
        true,
        deadline,
    );
    if Instant::now() >= deadline {
        return;
    }
    prune_root_transactions(
        env,
        &env.maintenance_root(),
        keep_tx_id,
        1,
        Duration::from_secs(300),
        false,
        deadline,
    );
}

/// Remove ONLY owned Wisp transaction entries inside `updates_root` during uninstall (`H17`).
pub fn cleanup_owned_updates_entries_in_env(keep_tx_id: Option<&str>, env: &dyn OsIntegrationEnv) {
    let deadline = Instant::now() + Duration::from_secs(3);
    prune_root_transactions(
        env,
        &env.updates_root(),
        keep_tx_id,
        0,
        Duration::ZERO,
        true,
        deadline,
    );
    let root = env.updates_root();
    if root.is_dir()
        && fs::read_dir(&root)
            .ok()
            .is_some_and(|mut it| it.next().is_none())
    {
        let _ = fs::remove_dir(&root);
    }
}

/// Collect EVERY `tx_id` referenced by `tx-evidence/*.json` within strict entry and deadline
/// budgets so an uncommitted or active evidence record acts as an unconditional HARD VETO against
/// pruning (`Finding 1`, `M4`). Aborts pruning completely if inspection fails or exceeds budget!
fn collect_evidence_protected_tx_ids(
    env: &dyn OsIntegrationEnv,
    deadline: Instant,
) -> Result<HashSet<String>, String> {
    let dir = tx_evidence_dir_in_env(env);
    match probe_win32_attributes(&dir) {
        Ok(PathProbe::Missing) => return Ok(HashSet::new()),
        Ok(PathProbe::Present(_)) => {}
        Err(e) => return Err(format!("failed probing tx-evidence dir: {e}")),
    }
    if let Err(e) = reject_reparse_points_in_ancestry(&dir) {
        return Err(format!("tx-evidence reparse check failed: {e}"));
    }
    let rd = fs::read_dir(&dir).map_err(|e| format!("failed reading tx-evidence dir: {e}"))?;
    let mut protected = HashSet::new();
    for (scanned, entry) in rd.enumerate() {
        if Instant::now() >= deadline || scanned >= MAX_EVIDENCE_SCAN_ENTRIES {
            return Err("tx-evidence scan exceeded bounded cleanup budget; skipping prune".into());
        }
        let entry = entry.map_err(|e| format!("failed reading tx-evidence entry: {e}"))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = name.strip_suffix(".json") {
            protected.insert(stem.to_ascii_lowercase());
        }
    }
    Ok(protected)
}

fn is_strict_legacy_version_dir_name(name: &str) -> bool {
    name.strip_prefix('v')
        .is_some_and(|ver| validate_release_version(ver).is_ok())
}

fn is_strict_tx_dir_name(name: &str) -> Option<&str> {
    let hex = name
        .strip_prefix("tx-")
        .or_else(|| name.strip_prefix("uninstall-"))?;
    validate_tx_id(hex).ok()
}

/// Strictly validate a pruner-claimed directory name: ONLY `.wisp-reclaim-<valid_tx_id>` or
/// (when `allow_legacy`) `.wisp-reclaim-legacy-v<valid_semver>` (`B2`: NEVER `.wisp-reclaim-photographs`!).
fn parse_strict_reclaim_name(name: &str, allow_legacy: bool) -> Option<Option<&str>> {
    let rest = name.strip_prefix(".wisp-reclaim-")?;
    if let Some(legacy_ver) = rest.strip_prefix("legacy-") {
        if allow_legacy && is_strict_legacy_version_dir_name(legacy_ver) {
            return Some(None);
        }
        return None;
    }
    validate_tx_id(rest).ok().map(Some)
}

/// Private pruner-written ownership claim persisted in `<maintenance_root>\reclaim-claims\`
/// binding a claimed directory strictly to `(root_dir, root_ntfs_id, claimed_name, claimed_dir_ntfs_id)`
/// (`B2`, `M4`). Preexisting `.wisp-reclaim-*` directories without a matching verified private claim
/// record are NEVER deleted!
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReclaimClaimRecord {
    schema_version: u32,
    root_dir: PathBuf,
    root_ntfs_id: NtfsObjectId,
    claimed_name: String,
    claimed_dir_ntfs_id: NtfsObjectId,
    original_name: String,
    created_at_utc: String,
}

fn reclaim_claims_dir_in_env(env: &dyn OsIntegrationEnv) -> PathBuf {
    env.maintenance_root().join("reclaim-claims")
}

fn reclaim_claim_record_path(
    env: &dyn OsIntegrationEnv,
    root_ntfs_id: NtfsObjectId,
    claimed_name: &str,
) -> PathBuf {
    let key_input = format!(
        "{:08x}|{:02x?}|{}",
        root_ntfs_id.volume_serial,
        root_ntfs_id.file_id,
        claimed_name.to_ascii_lowercase()
    );
    let key = &sha256_hex_bytes(key_input.as_bytes())[..24];
    reclaim_claims_dir_in_env(env).join(format!("{key}.json"))
}

fn verify_reclaim_claim_record(
    env: &dyn OsIntegrationEnv,
    root: &Path,
    root_ntfs_id: NtfsObjectId,
    claimed_name: &str,
    claimed_path: &Path,
) -> Option<(PathBuf, NtfsObjectId)> {
    let claim_path = reclaim_claim_record_path(env, root_ntfs_id, claimed_name);
    if !matches!(
        probe_win32_attributes(&claim_path),
        Ok(PathProbe::Present(_))
    ) {
        return None;
    }
    let raw = read_private_file_verified(&claim_path, MAX_CLAIM_RECORD_BYTES).ok()?;
    let rec: ReclaimClaimRecord = serde_json::from_slice(&raw).ok()?;
    if rec.schema_version != 1
        || rec.root_ntfs_id != root_ntfs_id
        || !paths_equal_case_insensitive(&rec.root_dir, root)
        || !rec.claimed_name.eq_ignore_ascii_case(claimed_name)
    {
        return None;
    }
    let actual_dir_id = query_ntfs_object_id(claimed_path)?;
    if actual_dir_id != rec.claimed_dir_ntfs_id {
        return None;
    }
    Some((claim_path, actual_dir_id))
}

fn claim_dir_for_reclaim(
    env: &dyn OsIntegrationEnv,
    root: &Path,
    root_ntfs_id: NtfsObjectId,
    src_path: &Path,
    original_name: &str,
    claim_name: &str,
) -> Option<(PathBuf, PathBuf, NtfsObjectId)> {
    reject_reparse_points_in_ancestry(src_path).ok()?;
    let dir_id = query_ntfs_object_id(src_path)?;
    let claim_dst = root.join(claim_name);
    if matches!(
        probe_win32_attributes(&claim_dst),
        Ok(PathProbe::Present(_))
    ) {
        return None;
    }
    let claims_dir = reclaim_claims_dir_in_env(env);
    create_private_dir(&claims_dir, false).ok()?;
    let claim_rec_path = reclaim_claim_record_path(env, root_ntfs_id, claim_name);
    let rec = ReclaimClaimRecord {
        schema_version: 1,
        root_dir: root.to_path_buf(),
        root_ntfs_id,
        claimed_name: claim_name.to_string(),
        claimed_dir_ntfs_id: dir_id,
        original_name: original_name.to_string(),
        created_at_utc: now_utc_iso8601(),
    };
    let rec_bytes = serde_json::to_vec_pretty(&rec).ok()?;
    if fs::rename(src_path, &claim_dst).is_err() {
        return None;
    }
    if write_private_file_atomic(&claim_rec_path, &rec_bytes).is_err() {
        let _ = fs::rename(&claim_dst, src_path);
        return None;
    }
    Some((claim_dst, claim_rec_path, dir_id))
}

fn is_recognized_wisp_release_artifact_filename(name: &str) -> bool {
    let base = if let Some(prefix) = name.strip_suffix(".part") {
        // Optional `.<tx_id>.part` or direct `.part`
        if let Some((before_tx, tx_part)) = prefix.rsplit_once('.')
            && validate_tx_id(tx_part).is_ok()
        {
            before_tx
        } else {
            prefix
        }
    } else {
        name
    };
    if base.eq_ignore_ascii_case("SHA256SUMS.txt")
        || base.eq_ignore_ascii_case("release-manifest.v1.json")
    {
        return true;
    }
    if let Some(rest) = base.strip_prefix("Wisp-v")
        && let Some(ver) = rest.strip_suffix("-win64.zip")
        && validate_release_version(ver).is_ok()
    {
        return true;
    }
    if let Some(rest) = base.strip_prefix("Wisp-Setup-v")
        && let Some(ver) = rest.strip_suffix("-win64.exe")
        && validate_release_version(ver).is_ok()
    {
        return true;
    }
    false
}

fn is_recognized_tx_cache_filename(name: &str) -> bool {
    name.eq_ignore_ascii_case("state.txt")
        || name.eq_ignore_ascii_case("owner.json")
        || name.eq_ignore_ascii_case("result.json")
        || name.eq_ignore_ascii_case("tx.launcher.lease")
        || name.eq_ignore_ascii_case("tx.helper.lease")
        || name.eq_ignore_ascii_case(crate::identity::MAINTENANCE_EXE_NAME)
        || is_recognized_wisp_release_artifact_filename(name)
}

/// Inspect a candidate cache directory (`tx-*`, `uninstall-*`, or legacy `v<semver>`) BEFORE
/// claiming it for reclaim (`B2`): requires EVERY entry to belong to Wisp's recognized cache
/// inventory and requires at least one recognized Wisp marker/artifact when `require_marker` is
/// set, preserving unmarked directories containing unrelated user files!
fn is_recognized_wisp_cache_dir(
    dir: &Path,
    is_legacy_version_dir: bool,
    require_recognized_entry: bool,
    deadline: Instant,
) -> bool {
    if Instant::now() >= deadline || reject_reparse_points_in_ancestry(dir).is_err() {
        return false;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return false;
    };
    let mut has_recognized = false;
    for (inspected, entry) in rd.enumerate() {
        if Instant::now() >= deadline || inspected >= MAX_CACHE_INSPECT_ENTRIES {
            return false;
        }
        let Ok(entry) = entry else {
            return false;
        };
        let p = entry.path();
        if reject_reparse_points_in_ancestry(&p).is_err() {
            return false;
        }
        let Ok(ft) = entry.file_type() else {
            return false;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if ft.is_file() {
            let ok = if is_legacy_version_dir {
                is_recognized_wisp_release_artifact_filename(&name)
            } else {
                is_recognized_tx_cache_filename(&name)
            };
            if !ok {
                return false;
            }
            has_recognized = true;
        } else if !is_legacy_version_dir && ft.is_dir() && name.eq_ignore_ascii_case("stage") {
            let Ok(stage_ok) = dir_contains_only_allowlisted_regular_files(&p, false) else {
                return false;
            };
            if !stage_ok {
                return false;
            }
            has_recognized = true;
        } else {
            return false;
        }
    }
    !require_recognized_entry || has_recognized
}

/// Time- and entry-bounded iterative non-reparse recursive directory remover (`M4`).
/// Removes empty child directories IMMEDIATELY as encountered and descends depth-first into the
/// first non-empty child directory so EVERY bounded pass makes guaranteed forward progress even
/// across wide trees of 260+ empty child directories or deep hierarchies!
/// Returns `Ok(true)` iff the entire directory tree was removed; returns `Ok(false)` when stopped
/// early by `deadline` or `max_entries` so the private claim remains resumable on the next pass.
pub(crate) fn remove_dir_bounded(
    root: &Path,
    deadline: Instant,
    max_entries: usize,
) -> Result<bool, InstallError> {
    if matches!(probe_win32_attributes(root)?, PathProbe::Missing) {
        return Ok(true);
    }
    reject_reparse_points_in_ancestry(root)?;
    let mut ops = 0usize;
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if Instant::now() >= deadline || ops >= max_entries {
            return Ok(false);
        }
        reject_reparse_points_in_ancestry(&dir)?;
        let Ok(rd) = fs::read_dir(&dir) else {
            return Ok(false);
        };
        let mut descended = false;
        for entry in rd {
            if Instant::now() >= deadline || ops >= max_entries {
                return Ok(false);
            }
            let Ok(entry) = entry else {
                return Ok(false);
            };
            let p = entry.path();
            if reject_reparse_points_in_ancestry(&p).is_err() {
                return Ok(false);
            }
            let Ok(ft) = entry.file_type() else {
                return Ok(false);
            };
            if ft.is_dir() {
                // Fast-path: remove empty child directory immediately so wide trees make full
                // deletion progress on every single bounded pass (`M4`).
                if fs::remove_dir(&p).is_ok() {
                    ops += 1;
                    continue;
                }
                // Non-empty child directory: re-queue parent and descend immediately!
                ops += 1;
                stack.push(dir.clone());
                stack.push(p);
                descended = true;
                break;
            }
            if fs::remove_file(&p).is_err() {
                return Ok(false);
            }
            ops += 1;
        }
        if !descended {
            if fs::remove_dir(&dir).is_err() {
                return Ok(false);
            }
            ops += 1;
        }
    }
    Ok(matches!(probe_win32_attributes(root)?, PathProbe::Missing))
}

/// Fail-closed active-owner check using capped reads (`M4`) and unified `check_process_identity_status` (`M2`):
/// returns `true` (DO NOT PRUNE!) if:
/// 1. Any `tx.*.lease` slot is actively held or unreadable, OR
/// 2. `owner.json` exists and cannot be read (within 4 KiB cap) or parsed, OR
/// 3. `check_process_identity_status(ident)` returns `AliveMatching` OR `Unknown` (fail-closed)!
fn is_tx_dir_active_or_unknown(dir: &Path) -> bool {
    if TxDirLease::is_busy_or_unknown(dir) {
        return true;
    }
    let owner_path = dir.join("owner.json");
    match probe_win32_attributes(&owner_path) {
        Ok(PathProbe::Missing) => return false,
        Ok(PathProbe::Present(_)) => {}
        Err(_) => return true,
    }
    let Ok(raw_bytes) = read_regular_file_capped(&owner_path, MAX_OWNER_BYTES) else {
        return true;
    };
    let Ok(ident): Result<ProcessIdentity, _> = serde_json::from_slice(&raw_bytes) else {
        return true;
    };
    if ident.pid == 0 {
        return true;
    }
    !matches!(
        check_process_identity_status(ident),
        ProcessIdentityStatus::ExitedOrReused
    )
}

/// Lock-coordinated atomic claim-before-delete pruning (`B2`, `H5`, `H27`, `M2`, `M4`, Findings 1, 12, 14):
/// Acquires `TxRegistryLock`, checks bounded evidence hard vetoes + active leases + owners,
/// atomically renames ONLY corroborated Wisp directories and writes a private `ReclaimClaimRecord`
/// recording `(root_ntfs_id, claimed_dir_ntfs_id)`, releases the lock immediately, and runs
/// deadline-bounded removal (re-verifying directory NTFS ID before removing and deleting the claim
/// record ONLY after full removal). Preserves EVERY uncorroborated `.wisp-reclaim-*` directory!
#[allow(clippy::too_many_arguments)]
fn prune_root_transactions(
    env: &dyn OsIntegrationEnv,
    root: &Path,
    keep_tx_id: Option<&str>,
    max_recent_failed: usize,
    min_age_for_unmarked: Duration,
    allow_legacy_version_dirs: bool,
    deadline: Instant,
) {
    if Instant::now() >= deadline
        || !root.is_dir()
        || reject_reparse_points_in_ancestry(root).is_err()
    {
        return;
    }
    let Some(root_ntfs_id) = query_ntfs_object_id(root) else {
        append_maintenance_log_in_dir(
            &env.logs_root(),
            MaintenanceLogKind::Update,
            "staging-cleanup",
            "prune_skipped",
            &format!(
                "Skipped staging cleanup on '{}': unable to query root NTFS identity.",
                root.display()
            ),
            None,
            None,
        );
        return;
    };
    let lock_wait = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(250));
    let reg_lock = match TxRegistryLock::acquire_with_timeout(root, lock_wait) {
        Ok(lock) => lock,
        Err(err) => {
            append_maintenance_log_in_dir(
                &env.logs_root(),
                MaintenanceLogKind::Update,
                "staging-cleanup",
                "prune_skipped",
                &format!(
                    "Skipped staging cleanup on '{}' (registry lock/owner check): {err}",
                    root.display()
                ),
                Some(err.reason),
                err.win32_code,
            );
            return;
        }
    };

    // Inspect protected `tx-evidence` STRICTLY INSIDE `TxRegistryLock` under bounded budget (`M4`)!
    let protected_evidence_tx_ids = match collect_evidence_protected_tx_ids(env, deadline) {
        Ok(ids) => ids,
        Err(reason) => {
            drop(reg_lock);
            append_maintenance_log_in_dir(
                &env.logs_root(),
                MaintenanceLogKind::Update,
                "staging-cleanup",
                "prune_skipped",
                &format!("Skipped staging cleanup on '{}': {reason}", root.display()),
                None,
                None,
            );
            return;
        }
    };

    let now = SystemTime::now();
    let Ok(rd) = fs::read_dir(root) else {
        drop(reg_lock);
        return;
    };

    let mut claimed_for_delete: Vec<(PathBuf, PathBuf, NtfsObjectId)> = Vec::new();
    let mut failed_dirs: Vec<(SystemTime, String, String, PathBuf)> = Vec::new();

    for (scanned, entry) in rd.flatten().enumerate() {
        if Instant::now() >= deadline
            || scanned >= MAX_PRUNE_SCAN_ENTRIES
            || claimed_for_delete.len() >= MAX_CLAIMS_PER_PASS
        {
            break;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }

        // Resume ONLY strictly named `.wisp-reclaim-*` directories corroborated by a verified
        // private `ReclaimClaimRecord` with matching `(root_ntfs_id, claimed_dir_ntfs_id)` (`B2`)!
        // Uncorroborated or non-transaction names (e.g. `.wisp-reclaim-photographs`) are PRESERVED!
        if name.starts_with(".wisp-reclaim-") {
            if let Some(opt_tx_hex) = parse_strict_reclaim_name(&name, allow_legacy_version_dirs) {
                if let Some(tx_hex) = opt_tx_hex
                    && (keep_tx_id == Some(tx_hex)
                        || protected_evidence_tx_ids.contains(&tx_hex.to_ascii_lowercase()))
                {
                    continue;
                }
                if !is_tx_dir_active_or_unknown(&path)
                    && let Some((claim_rec_path, dir_id)) =
                        verify_reclaim_claim_record(env, root, root_ntfs_id, &name, &path)
                {
                    claimed_for_delete.push((path, claim_rec_path, dir_id));
                }
            }
            continue;
        }

        if allow_legacy_version_dirs && is_strict_legacy_version_dir_name(&name) {
            if is_recognized_wisp_cache_dir(&path, true, true, deadline) {
                let claim_name = format!(".wisp-reclaim-legacy-{name}");
                if let Some(claimed) =
                    claim_dir_for_reclaim(env, root, root_ntfs_id, &path, &name, &claim_name)
                {
                    claimed_for_delete.push(claimed);
                }
            }
            continue;
        }

        let Some(tx_hex) = is_strict_tx_dir_name(&name) else {
            continue;
        };
        if keep_tx_id == Some(tx_hex) {
            continue;
        }
        // Hard veto: NEVER prune any transaction directory whose `tx_id` still has evidence (`Finding 1`)!
        if protected_evidence_tx_ids.contains(&tx_hex.to_ascii_lowercase()) {
            continue;
        }
        // Positive active-lease & fail-closed active-owner protection (`H17`, `H27`, `M2`).
        if is_tx_dir_active_or_unknown(&path) {
            continue;
        }

        let state_text = read_regular_file_capped(&path.join("state.txt"), MAX_STATE_BYTES)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default();
        let state = state_text.trim();
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let age = now.duration_since(modified).unwrap_or(Duration::ZERO);

        if state == "committed" || state == "completed" {
            if is_recognized_wisp_cache_dir(&path, false, true, deadline) {
                let claim_name = format!(".wisp-reclaim-{tx_hex}");
                if let Some(claimed) =
                    claim_dir_for_reclaim(env, root, root_ntfs_id, &path, &name, &claim_name)
                {
                    claimed_for_delete.push(claimed);
                }
            }
        } else if state == "failed" {
            if is_recognized_wisp_cache_dir(&path, false, true, deadline) {
                failed_dirs.push((modified, tx_hex.to_string(), name, path));
            }
        } else if age >= min_age_for_unmarked
            && is_recognized_wisp_cache_dir(&path, false, true, deadline)
        {
            let claim_name = format!(".wisp-reclaim-{tx_hex}");
            if let Some(claimed) =
                claim_dir_for_reclaim(env, root, root_ntfs_id, &path, &name, &claim_name)
            {
                claimed_for_delete.push(claimed);
            }
        }
    }

    failed_dirs.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_, tx_hex, orig_name, old_path) in failed_dirs.into_iter().skip(max_recent_failed) {
        if Instant::now() >= deadline || claimed_for_delete.len() >= MAX_CLAIMS_PER_PASS {
            break;
        }
        if !protected_evidence_tx_ids.contains(&tx_hex.to_ascii_lowercase())
            && !is_tx_dir_active_or_unknown(&old_path)
        {
            let claim_name = format!(".wisp-reclaim-{tx_hex}");
            if let Some(claimed) =
                claim_dir_for_reclaim(env, root, root_ntfs_id, &old_path, &orig_name, &claim_name)
            {
                claimed_for_delete.push(claimed);
            }
        }
    }

    // Release registry lock immediately BEFORE bounded recursive removal (`M4`)!
    drop(reg_lock);

    for (claimed_path, claim_rec_path, expected_dir_id) in claimed_for_delete {
        if Instant::now() >= deadline {
            break;
        }
        // Re-verify exact directory NTFS identity right before deleting (`B2`).
        if query_ntfs_object_id(&claimed_path) != Some(expected_dir_id) {
            continue;
        }
        if remove_dir_bounded(&claimed_path, deadline, MAX_DELETE_ENTRIES_PER_DIR)
            .ok()
            .is_some_and(|fully_removed| fully_removed)
        {
            let _ = remove_file_if_exists_with_retry(&claim_rec_path);
        }
    }
}
