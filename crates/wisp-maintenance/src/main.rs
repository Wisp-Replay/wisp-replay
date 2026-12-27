//! Native pure-Rust maintenance helper (`wisp-maintenance.exe`) replacing PowerShell scripts
//! for both in-place updates (including Legacy Inno -> Native migration) and verified uninstalls.
//!
//! # Security Invariants
//! - Enforces `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` and fails closed (`H16`).
//! - Enforces non-elevated per-user policy BEFORE any state mutation (`H16`, `H25`).
//! - Accepts operations ONLY over an inherited live anonymous pipe (`--handoff-pipe`) from a
//!   kernel-verified parent process (`th32ParentProcessID` + `ProcessIdentity` + live executable
//!   path inside `target_dir` + verified SHA-256 + `target_dir_ntfs_id`) (`Finding 5`).
//! - Performs ALL preflight checks (elevation, parent provenance, containment, `tx.helper.lease`,
//!   fail-closed `ReleasePinPolicy` Ed25519 attestation with channel/wave binding, pinned capped
//!   single-handle ZIP read & extraction) BEFORE emitting `READY\n`, then waits inertly for
//!   explicit `GO:<child_pids>\n` or `ABORT\n` while the parent is still live (`Findings 3, 5, 9, 10, 12, 15`).
//! - Derives the release ZIP path and silent-uninstall retirement directory strictly inside the
//!   helper (never from mutable plan fields) and enforces compile-time `trusted_release_policy()`.
//! - Shares one monotonic deadline across parent + child exit waits (`Finding 14`).

#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW,
};
use windows_core::PCWSTR;
use wisp_install_common::archive::{ExtractedPayloadFile, extract_verified_zip_bytes};
use wisp_install_common::attestation::{
    ExpectedReleaseMetadata, ReleasePinPolicy, pinned_release_attestation_policy,
    verify_release_attestation_canonical,
};
use wisp_install_common::env::RealWindowsEnv;
use wisp_install_common::identity::{
    ExitReason, InstallError, LAST_UPDATE_RESULT_FILENAME, PRIMARY_EXE_NAME, RollbackDisposition,
    now_utc_iso8601, validate_tx_id,
};
use wisp_install_common::logging::{
    MaintenanceLogKind, append_maintenance_log, maintenance_log_path,
};
use wisp_install_common::maintenance::{
    current_process_identity, enforce_per_user_elevation_policy, query_current_parent_pid,
    query_process_identity, query_process_image_path, wait_for_process_identity_to_exit,
    wait_for_verified_pids_to_exit,
};
use wisp_install_common::manifest::{
    MAX_RELEASE_ARCHIVE_BYTES, constant_time_eq, is_lower_sha256_hex, sha256_hex_bytes,
    validate_release_version, validate_update_transition, verify_bytes_sha256,
};
use wisp_install_common::paths::{
    PinnedReadFileGuard, TxDirLease, create_private_dir, enable_strict_dll_search_policy,
    files_share_same_ntfs_id, maintenance_root_dir, path_is_within, paths_equal_case_insensitive,
    query_ntfs_object_id, reject_reparse_points_in_ancestry, to_wide_z, updates_root_dir,
    validate_install_dir_path, verify_and_harden_private_acl, write_file_atomic_same_volume,
    write_private_file_atomic,
};
use wisp_install_common::receipt::{
    InstallClassification, classify_install_dir, verify_uninstall_ownership,
};
use wisp_install_common::recovery::{
    cleanup_staging_lifecycle, execute_pending_reap_record, pending_reap_dir_in_env,
};
use wisp_install_common::transaction::{
    ExpectedTargetBinding, ExpectedTargetKind, MaintenanceOp, MaintenancePlan, MaintenanceResult,
    PayloadTransactionRequest, TransactionMode, UninstallRequest,
    execute_extracted_payload_transaction, execute_uninstall_transaction,
    remove_file_if_exists_with_retry, verify_and_launch_installed_wisp,
};

const MAINT_VERSION: &str = env!("WISP_MAINT_VERSION");
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_HANDOFF_BYTES: u64 = 256 * 1024;
const MAX_PARENT_EXE_HASH_BYTES: u64 = 192 * 1024 * 1024;
const HANDOFF_PIPE_READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Eq, PartialEq)]
enum CliAction {
    Version,
    HandoffPipe,
    ReapRecord(PathBuf),
}

fn attach_parent_console_if_present() {
    // SAFETY: Best-effort attach ONLY for `--version` CLI diagnostics (never in piped mode!).
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

fn parse_cli_args(args: &[OsString]) -> Result<CliAction, InstallError> {
    if args.is_empty() {
        return Err(InstallError::new(
            ExitReason::InvalidArgs,
            "Usage: wisp-maintenance.exe --handoff-pipe | --reap-record <record.json> | --version",
        ));
    }
    if args.len() == 1 {
        let s = args[0].to_string_lossy();
        if s.eq_ignore_ascii_case("--version") || s.eq_ignore_ascii_case("-v") {
            return Ok(CliAction::Version);
        }
        if s.eq_ignore_ascii_case("--handoff-pipe") {
            return Ok(CliAction::HandoffPipe);
        }
        return Err(InstallError::new(
            ExitReason::InvalidArgs,
            format!("Unrecognized argument '{s}'."),
        ));
    }
    if args.len() == 2
        && args[0]
            .to_string_lossy()
            .eq_ignore_ascii_case("--reap-record")
    {
        let rec_path = PathBuf::from(&args[1]);
        if rec_path.as_os_str().is_empty() {
            return Err(InstallError::new(
                ExitReason::InvalidArgs,
                "--reap-record requires a non-empty file path.",
            ));
        }
        return Ok(CliAction::ReapRecord(rec_path));
    }
    Err(InstallError::new(
        ExitReason::InvalidArgs,
        "Invalid arguments supplied to wisp-maintenance.",
    ))
}

fn show_message_box(title: &str, body: &str, error: bool) {
    let title_w = to_wide_z(title);
    let body_w = to_wide_z(body);
    let flags = MB_OK
        | if error {
            MB_ICONERROR
        } else {
            MB_ICONINFORMATION
        };
    // SAFETY: Standard Win32 modal MessageBox displayed after verified completion.
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(body_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            flags,
        );
    }
}

fn write_state_marker(tx_dir: &Path, state: &str) {
    let _ = write_file_atomic_same_volume(&tx_dir.join("state.txt"), state.as_bytes());
}

fn persist_result(result_path: &Path, res: &MaintenanceResult) -> Result<(), InstallError> {
    let bytes = serde_json::to_vec_pretty(res).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing maintenance result: {e}"),
        )
    })?;
    write_file_atomic_same_volume(result_path, &bytes)
}

fn persist_last_update_result(res: &MaintenanceResult) -> Result<(), InstallError> {
    let root = maintenance_root_dir();
    create_private_dir(&root, false)?;
    let bytes = serde_json::to_vec_pretty(res).map_err(|e| {
        InstallError::new(
            ExitReason::FilesystemFailed,
            format!("Failed serializing last-update-result: {e}"),
        )
    })?;
    write_private_file_atomic(&root.join(LAST_UPDATE_RESULT_FILENAME), &bytes)
}

fn clear_last_update_result() {
    let p = maintenance_root_dir().join(LAST_UPDATE_RESULT_FILENAME);
    let _ = remove_file_if_exists_with_retry(&p);
}

fn make_result(
    tx_id: &str,
    reason: ExitReason,
    message: String,
    rollback: RollbackDisposition,
    warnings: Vec<String>,
) -> MaintenanceResult {
    MaintenanceResult {
        schema_version: 1,
        tx_id: tx_id.to_string(),
        exit_code: reason.code(),
        reason: reason.label().to_string(),
        message,
        rollback,
        warnings,
        completed_at_utc: now_utc_iso8601(),
    }
}

/// Write and flush a single control line over the parent handoff stdout pipe, propagating I/O
/// failures so broken pipes abort handoff inertly instead of continuing blindly (`M3`).
fn emit_pipe_line(line: &str) -> Result<(), InstallError> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{line}")
        .and_then(|()| out.flush())
        .map_err(|e| {
            InstallError::new(
                ExitReason::ShutdownConflict,
                format!("Failed delivering '{line}' over maintenance handoff pipe: {e}"),
            )
        })
}

fn emit_pipe_error(err: &InstallError) {
    let sanitized = err.message.replace(['\r', '\n'], " ");
    let _ = emit_pipe_line(&format!("ERROR:{}:{}", err.reason.code(), sanitized));
}

/// Strictly validate `plan` containment inside our owned per-user transaction directory (`R6`, `Finding 5`).
fn validate_handoff_containment(plan: &MaintenancePlan) -> Result<PathBuf, InstallError> {
    if plan.schema_version != 2 {
        return Err(InstallError::new(
            ExitReason::InvalidArgs,
            format!(
                "Unsupported maintenance handoff schema_version {} (expected 2).",
                plan.schema_version
            ),
        ));
    }
    let tx_id = validate_tx_id(&plan.tx_id)?;
    let expected_tx_dir = match &plan.op {
        MaintenanceOp::ApplyUpdate { .. } => updates_root_dir().join(format!("tx-{tx_id}")),
        MaintenanceOp::Uninstall { .. } => {
            maintenance_root_dir().join(format!("uninstall-{tx_id}"))
        }
    };
    let expected_result_path = expected_tx_dir.join("result.json");

    reject_reparse_points_in_ancestry(&expected_tx_dir)?;
    if !paths_equal_case_insensitive(&plan.result_path, &expected_result_path) {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Refusing maintenance handoff with result_path outside its own transaction directory.",
        ));
    }
    verify_and_harden_private_acl(&expected_tx_dir, true)?;
    Ok(expected_tx_dir)
}

/// Independently authenticate the live parent process invoking `--handoff-pipe` (`Finding 5`):
/// 1. Verifies kernel `th32ParentProcessID` matches `plan.parent_identity.pid`.
/// 2. Verifies kernel creation timestamp matches `plan.parent_identity.creation_time_100ns`.
/// 3. Verifies live parent executable image path IS `<target_dir>\wisp.exe` (same path or NTFS ID).
/// 4. Hashes pinned `<target_dir>\wisp.exe` and verifies it matches `plan.parent_exe_sha256`.
/// 5. Verifies `<target_dir>` actual NTFS object ID matches `plan.target_dir_ntfs_id`.
/// 6. For `NativeInstalled(receipt)`: requires exact `expected_install_id` AND receipt `wisp.exe`
///    digest match (never conditional on an optional field!).
fn verify_live_parent_provenance(
    plan: &MaintenancePlan,
    target_dir: &Path,
) -> Result<InstallClassification, InstallError> {
    if !is_lower_sha256_hex(&plan.parent_exe_sha256) {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Maintenance handoff contains malformed parent_exe_sha256.",
        ));
    }

    let actual_parent_pid = query_current_parent_pid().ok_or_else(|| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            "Unable to verify kernel parent process ID for maintenance handoff.",
        )
    })?;
    if actual_parent_pid != plan.parent_pid || actual_parent_pid != plan.parent_identity.pid {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Maintenance handoff parent PID disagrees with live kernel parent process.",
        ));
    }
    let live_parent_ident = query_process_identity(actual_parent_pid).ok_or_else(|| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            "Unable to query live parent process identity.",
        )
    })?;
    if live_parent_ident != plan.parent_identity {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Live parent process creation timestamp disagrees with maintenance handoff.",
        ));
    }

    let actual_dir_id = query_ntfs_object_id(target_dir).ok_or_else(|| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            "Unable to verify target directory NTFS identity.",
        )
    })?;
    if actual_dir_id != plan.target_dir_ntfs_id {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Target directory NTFS identity disagrees with maintenance handoff.",
        ));
    }

    let parent_image = query_process_image_path(actual_parent_pid).ok_or_else(|| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            "Unable to resolve live parent executable image path.",
        )
    })?;
    let expected_parent_exe = target_dir.join(PRIMARY_EXE_NAME);
    if !paths_equal_case_insensitive(&parent_image, &expected_parent_exe)
        && !files_share_same_ntfs_id(&parent_image, &expected_parent_exe)
    {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Live parent process executable does not belong to the requested target installation.",
        ));
    }

    // Single pinned read verifying live parent executable SHA-256 (`Finding 5`).
    let parent_pin = PinnedReadFileGuard::open_verified(&expected_parent_exe)?;
    let parent_bytes = parent_pin.read_all_capped(MAX_PARENT_EXE_HASH_BYTES)?;
    let actual_parent_sha = sha256_hex_bytes(&parent_bytes);
    if !constant_time_eq(
        actual_parent_sha.as_bytes(),
        plan.parent_exe_sha256.as_bytes(),
    ) {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Live parent executable SHA-256 disagrees with maintenance handoff.",
        ));
    }

    let classification = classify_install_dir(target_dir)?;
    let expected_install_id = match &plan.op {
        MaintenanceOp::ApplyUpdate {
            expected_install_id,
            previous_exe_sha256,
            ..
        } => {
            if !constant_time_eq(
                previous_exe_sha256.as_bytes(),
                plan.parent_exe_sha256.as_bytes(),
            ) {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Update previous_exe_sha256 disagrees with authenticated parent image.",
                ));
            }
            // Reject unsupported classifications BEFORE emitting READY so the live app stays open
            // and surfaces an actionable error (`H10`)!
            match &classification {
                InstallClassification::NativeInstalled(_)
                | InstallClassification::LegacyInno { .. }
                | InstallClassification::PortableOnly => {}
                InstallClassification::Inconsistent { reason } => {
                    return Err(InstallError::new(
                        ExitReason::RecoveryRequired,
                        format!(
                            "Installation in '{}' is inconsistent ({reason}). Re-run Wisp Setup with --repair before updating.",
                            target_dir.display()
                        ),
                    ));
                }
                InstallClassification::ForeignNonEmpty { sample_entry } => {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        format!(
                            "Refusing in-place update on '{}' because unrelated entry '{sample_entry}' is present.",
                            target_dir.display()
                        ),
                    ));
                }
                InstallClassification::FreshEmpty => {
                    return Err(InstallError::new(
                        ExitReason::OwnershipFailed,
                        "Cannot run in-place update on an empty directory.",
                    ));
                }
            }
            expected_install_id.as_deref()
        }
        MaintenanceOp::Uninstall {
            expected_install_id,
            ..
        } => {
            // Verify strict uninstall ownership BEFORE emitting READY (`H10`)!
            let _ = verify_uninstall_ownership(target_dir)?;
            expected_install_id.as_deref()
        }
    };

    if let Some(want_id) = expected_install_id.filter(|s| !s.is_empty()) {
        match &classification {
            InstallClassification::NativeInstalled(receipt) if receipt.install_id == want_id => {}
            _ => {
                return Err(InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Required native installation identity is missing or disagrees with target directory.",
                ));
            }
        }
    }

    if let InstallClassification::NativeInstalled(ref receipt) = classification {
        let want_id = expected_install_id
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                InstallError::new(
                    ExitReason::OwnershipFailed,
                    "Native installation handoff is missing required expected_install_id.",
                )
            })?;
        if receipt.install_id != want_id {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Native installation receipt install_id disagrees with maintenance handoff.",
            ));
        }
        let receipt_exe_sha = receipt
            .files
            .iter()
            .find(|f| f.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME))
            .map(|f| f.sha256.as_str())
            .ok_or_else(|| {
                InstallError::new(
                    ExitReason::RecoveryRequired,
                    "Native installation receipt is missing wisp.exe digest.",
                )
            })?;
        if !constant_time_eq(receipt_exe_sha.as_bytes(), actual_parent_sha.as_bytes()) {
            return Err(InstallError::new(
                ExitReason::OwnershipFailed,
                "Live parent wisp.exe digest does not match installed native receipt.",
            ));
        }
    }

    Ok(classification)
}

/// Derive the release archive path strictly from `(tx_dir, target_version)`, validate the shared
/// app/helper version transition policy (`H1`), and enforce canonical compile-time `ReleasePinPolicy`
/// fail-closed including exact UTC `published_at` and beta `wave` parity (`B6`, `H21`, `H11`, Findings 3 & 5).
#[allow(clippy::too_many_arguments)]
fn authorize_update_archive(
    tx_dir: &Path,
    channel: &str,
    wave: Option<&str>,
    current_version: &str,
    target_version: &str,
    published_at: &str,
    expected_zip_sha256: &str,
    attestation_jws: Option<&str>,
    pin_policy: &ReleasePinPolicy,
) -> Result<PathBuf, InstallError> {
    // Share the app's exact SemVer transition policy (`H1`: upgrade OR explicit Beta->Stable switch).
    let _ = validate_update_transition(channel, current_version, target_version)?;
    let _ = validate_release_version(target_version)?;
    if !is_lower_sha256_hex(expected_zip_sha256) {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            "Maintenance handoff contains malformed expected_zip_sha256.",
        ));
    }

    // Fail-closed canonical attestation enforcement (`B6`, `H21`, `H11`, Finding 3):
    let expected_meta = ExpectedReleaseMetadata {
        channel,
        wave,
        version: target_version,
        published_at,
        installer_sha256: None,
        portable_sha256: expected_zip_sha256,
        download_url: None,
        changelog_url: None,
    };
    let _ = verify_release_attestation_canonical(pin_policy, attestation_jws, &expected_meta)?;

    let zip_path = tx_dir.join(format!("Wisp-v{target_version}-win64.zip"));
    if !path_is_within(&zip_path, tx_dir) {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Derived update archive path escaped the active transaction directory.",
        ));
    }
    Ok(zip_path)
}

/// Pin, bounded-read (`take(MAX_RELEASE_ARCHIVE_BYTES + 1)`), SHA-256 verify, and extract the
/// release ZIP from ONE pinned open handle (`R6`, `B5`, `B6`, Finding 15).
fn verify_and_extract_release_zip(
    tx_dir: &Path,
    zip_path: &Path,
    expected_zip_sha256: &str,
) -> Result<Vec<ExtractedPayloadFile>, InstallError> {
    if !is_lower_sha256_hex(expected_zip_sha256) {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            "Maintenance handoff contains malformed expected_zip_sha256.",
        ));
    }
    if !path_is_within(zip_path, tx_dir) {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Refusing update archive located outside the active transaction directory.",
        ));
    }
    let pin = PinnedReadFileGuard::open_verified(zip_path)?;
    let zip_bytes = pin.read_all_capped(MAX_RELEASE_ARCHIVE_BYTES)?;
    if zip_bytes.is_empty() {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            "Update archive is empty.",
        ));
    }
    verify_bytes_sha256(&zip_bytes, expected_zip_sha256)?;
    extract_verified_zip_bytes(&zip_bytes)
}

/// Wait for parent and all child processes under ONE shared monotonic deadline (`Finding 14`).
fn wait_for_plan_parent_and_children(
    plan: &MaintenancePlan,
    extra_child_pids: &[u32],
    target_exe: &Path,
    deadline: Instant,
) -> Result<(), InstallError> {
    let rem_parent = deadline.saturating_duration_since(Instant::now());
    wait_for_process_identity_to_exit(plan.parent_identity, rem_parent)?;

    let mut all_children = plan.child_pids.clone();
    all_children.extend_from_slice(extra_child_pids);
    all_children.sort_unstable();
    all_children.dedup();
    if !all_children.is_empty() {
        let rem_children = deadline.saturating_duration_since(Instant::now());
        wait_for_verified_pids_to_exit(&all_children, target_exe, rem_children)?;
    }
    Ok(())
}

/// Safely relaunch the intact previous `wisp.exe` ONLY after an authorized pre-commit update
/// cleanly aborted/rolled back, revalidating exact target directory NTFS identity, original
/// classification, install ID, and `verified_parent_exe_sha256` (`H1`, `H20`, `Finding 5`).
fn relaunch_previous_wisp_if_intact(
    target_dir: &Path,
    expected_binding: &ExpectedTargetBinding,
    rollback: RollbackDisposition,
    expected_install_id: Option<&str>,
    verified_parent_exe_sha256: &str,
) {
    if !matches!(
        rollback,
        RollbackDisposition::NotMutated | RollbackDisposition::RolledBack
    ) {
        return;
    }
    if !is_lower_sha256_hex(verified_parent_exe_sha256) {
        return;
    }
    if query_ntfs_object_id(target_dir) != Some(expected_binding.target_dir_ntfs_id) {
        return;
    }
    let Ok(classification) = classify_install_dir(target_dir) else {
        return;
    };
    if !expected_binding
        .expected_kind
        .matches_classification(&classification)
    {
        return;
    }
    let verified_exe_sha = match classification {
        InstallClassification::NativeInstalled(receipt) => {
            let Some(want_id) = expected_install_id else {
                return;
            };
            if receipt.install_id != want_id {
                return;
            }
            let Some(rec_sha) = receipt
                .files
                .iter()
                .find(|f| f.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME))
                .map(|f| f.sha256.as_str())
            else {
                return;
            };
            if !constant_time_eq(rec_sha.as_bytes(), verified_parent_exe_sha256.as_bytes()) {
                return;
            }
            rec_sha.to_string()
        }
        InstallClassification::PortableOnly | InstallClassification::LegacyInno { .. } => {
            verified_parent_exe_sha256.to_string()
        }
        _ => return,
    };
    let _ = verify_and_launch_installed_wisp(target_dir, &verified_exe_sha, false);
}

enum GoDirective {
    Go(Vec<u32>),
    Abort,
}

fn parse_csv_pids(csv: &str) -> Vec<u32> {
    csv.split(',')
        .filter(|s| !s.trim().is_empty())
        .filter_map(|s| s.trim().parse::<u32>().ok())
        .collect()
}

fn spawn_bounded_stdin_reader() -> mpsc::Receiver<Result<String, String>> {
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    thread::spawn(move || {
        let mut reader = BufReader::new(std::io::stdin().take(MAX_HANDOFF_BYTES));
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(Err("stdin closed".into()));
                    break;
                }
                Ok(_) => {
                    if tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    break;
                }
            }
        }
    });
    rx
}

/// Read either 1-step `GO[:<csv>]` OR 2-step `ARM:<csv>` -> emits `ARMED` (stays 100% inert!) ->
/// terminal `GO` / `ABORT` strictly within the caller's SINGLE overall `handoff_deadline` (`H4`, `M3`).
/// Propagates stdout write/flush failures on `ARMED` and `GO_ACK` by aborting inertly!
fn read_go_or_abort(
    stdin_rx: &mpsc::Receiver<Result<String, String>>,
    handoff_deadline: Instant,
) -> GoDirective {
    let rem1 = handoff_deadline.saturating_duration_since(Instant::now());
    if rem1.is_zero() {
        return GoDirective::Abort;
    }
    let Ok(Ok(line)) = stdin_rx.recv_timeout(rem1) else {
        return GoDirective::Abort;
    };
    let trimmed = line.trim();
    if let Some(csv) = trimmed.strip_prefix("ARM:") {
        let armed_pids = parse_csv_pids(csv);
        if emit_pipe_line("ARMED").is_err() {
            return GoDirective::Abort;
        }
        let rem2 = handoff_deadline.saturating_duration_since(Instant::now());
        if rem2.is_zero() {
            return GoDirective::Abort;
        }
        let Ok(Ok(line2)) = stdin_rx.recv_timeout(rem2) else {
            return GoDirective::Abort;
        };
        let t2 = line2.trim();
        if t2 == "GO" {
            if emit_pipe_line("GO_ACK").is_err() {
                return GoDirective::Abort;
            }
            GoDirective::Go(armed_pids)
        } else if let Some(csv2) = t2.strip_prefix("GO:") {
            let mut all = armed_pids;
            all.extend(parse_csv_pids(csv2));
            if emit_pipe_line("GO_ACK").is_err() {
                return GoDirective::Abort;
            }
            GoDirective::Go(all)
        } else {
            GoDirective::Abort
        }
    } else if let Some(csv) = trimmed.strip_prefix("GO:") {
        if emit_pipe_line("GO_ACK").is_err() {
            return GoDirective::Abort;
        }
        GoDirective::Go(parse_csv_pids(csv))
    } else if trimmed == "GO" {
        if emit_pipe_line("GO_ACK").is_err() {
            return GoDirective::Abort;
        }
        GoDirective::Go(Vec::new())
    } else {
        GoDirective::Abort
    }
}

#[allow(clippy::too_many_lines)]
fn run_handoff_pipe() -> ExitReason {
    // One overall monotonic deadline covering initial plan read + preflight + ARM/GO handoff (`M3`).
    let handoff_deadline = Instant::now() + HANDOFF_PIPE_READ_TIMEOUT;

    // 1. Refuse elevated execution IMMEDIATELY before reading/mutating anything (`H25`, Finding 10).
    if let Err(err) = enforce_per_user_elevation_policy(false) {
        append_maintenance_log(
            MaintenanceLogKind::Update,
            "elevated",
            "elevation_rejected",
            &err.message,
            Some(err.reason),
            err.win32_code,
        );
        emit_pipe_error(&err);
        return err.reason;
    }

    let stdin_rx = spawn_bounded_stdin_reader();
    let plan_rem = handoff_deadline.saturating_duration_since(Instant::now());
    let plan_line = match stdin_rx.recv_timeout(plan_rem) {
        Ok(Ok(line)) => line,
        Ok(Err(e)) => {
            let err = InstallError::new(
                ExitReason::InvalidArgs,
                format!("Failed reading maintenance handoff from stdin pipe: {e}"),
            );
            emit_pipe_error(&err);
            return err.reason;
        }
        Err(_) => {
            let err = InstallError::new(
                ExitReason::ShutdownConflict,
                "Timed out waiting for maintenance handoff plan on stdin pipe.",
            );
            emit_pipe_error(&err);
            return err.reason;
        }
    };
    let plan: MaintenancePlan = match serde_json::from_str(plan_line.trim()) {
        Ok(p) => p,
        Err(e) => {
            let err = InstallError::new(
                ExitReason::InvalidArgs,
                format!("Malformed maintenance handoff JSON: {e}"),
            );
            emit_pipe_error(&err);
            return err.reason;
        }
    };

    let tx_dir = match validate_handoff_containment(&plan) {
        Ok(d) => d,
        Err(err) => {
            append_maintenance_log(
                MaintenanceLogKind::Update,
                "rejected-handoff",
                "handoff_containment_failed",
                &err.message,
                Some(err.reason),
                err.win32_code,
            );
            emit_pipe_error(&err);
            return err.reason;
        }
    };

    // 2. Acquire dedicated `tx.helper.lease` BEFORE replying READY (zero handoff gap with
    //    `tx.launcher.lease` held by parent, `Finding 12`!).
    let _helper_lease = match TxDirLease::try_acquire_helper(&tx_dir) {
        Ok(lease) => lease,
        Err(err) => {
            emit_pipe_error(&err);
            return err.reason;
        }
    };
    if let Ok(owner_bytes) = serde_json::to_vec(&current_process_identity()) {
        let _ = write_file_atomic_same_volume(&tx_dir.join("owner.json"), &owner_bytes);
    }

    let target_dir = match validate_install_dir_path(&plan.target_dir) {
        Ok(d) => d,
        Err(err) => {
            emit_pipe_error(&err);
            return err.reason;
        }
    };
    if let Ok(cur_exe) = std::env::current_exe()
        && path_is_within(&cur_exe, &target_dir)
    {
        let err = InstallError::new(
            ExitReason::OwnershipFailed,
            "wisp-maintenance must run from outside the target installation directory.",
        );
        emit_pipe_error(&err);
        return err.reason;
    }

    // 3. Authenticate live kernel parent process, target directory NTFS ID, classification, and
    //    receipt (`H1`, `H10`, Finding 5) — carry exact verified binding into the locked transaction!
    let verified_classification = match verify_live_parent_provenance(&plan, &target_dir) {
        Ok(c) => c,
        Err(err) => {
            append_maintenance_log(
                MaintenanceLogKind::Update,
                &plan.tx_id,
                "parent_provenance_rejected",
                &err.message,
                Some(err.reason),
                err.win32_code,
            );
            emit_pipe_error(&err);
            return err.reason;
        }
    };
    let Some(expected_kind) = ExpectedTargetKind::from_classification(&verified_classification)
    else {
        let err = InstallError::new(
            ExitReason::OwnershipFailed,
            "Verified target directory classification is not eligible for maintenance.",
        );
        emit_pipe_error(&err);
        return err.reason;
    };
    let target_binding = ExpectedTargetBinding {
        target_dir_ntfs_id: plan.target_dir_ntfs_id,
        expected_kind,
        expected_exe_sha256: Some(plan.parent_exe_sha256.clone()),
    };

    match &plan.op {
        MaintenanceOp::ApplyUpdate {
            channel,
            wave,
            current_version,
            target_version,
            published_at,
            expected_zip_sha256,
            attestation_jws,
            expected_install_id,
            relaunch,
            ..
        } => {
            // 4. Perform ALL release pin / Ed25519 attestation / pinned ZIP extraction checks
            //    BEFORE replying READY while the parent Wisp app is still live (`Findings 3, 9, 10, 15`, `H11`)!
            let pin_policy = pinned_release_attestation_policy();
            let zip_path = match authorize_update_archive(
                &tx_dir,
                channel,
                wave.as_deref(),
                current_version,
                target_version,
                published_at,
                expected_zip_sha256,
                attestation_jws.as_deref(),
                &pin_policy,
            ) {
                Ok(p) => p,
                Err(err) => {
                    write_state_marker(&tx_dir, "failed");
                    append_maintenance_log(
                        MaintenanceLogKind::Update,
                        &plan.tx_id,
                        "attestation_or_archive_rejected",
                        &err.message,
                        Some(err.reason),
                        err.win32_code,
                    );
                    emit_pipe_error(&err);
                    return err.reason;
                }
            };

            let extracted =
                match verify_and_extract_release_zip(&tx_dir, &zip_path, expected_zip_sha256) {
                    Ok(files) => files,
                    Err(err) => {
                        write_state_marker(&tx_dir, "failed");
                        append_maintenance_log(
                            MaintenanceLogKind::Update,
                            &plan.tx_id,
                            "reverify_failed",
                            &err.message,
                            Some(err.reason),
                            err.win32_code,
                        );
                        emit_pipe_error(&err);
                        return err.reason;
                    }
                };

            // 5. Preflight passed! Emit READY (checking stdout delivery!) and wait inertly for
            //    parent's explicit GO/ABORT under the shared monotonic `handoff_deadline` (`M3`).
            if let Err(err) = emit_pipe_line("READY") {
                write_state_marker(&tx_dir, "aborted");
                return err.reason;
            }
            let extra_child_pids = match read_go_or_abort(&stdin_rx, handoff_deadline) {
                GoDirective::Go(pids) => pids,
                GoDirective::Abort => {
                    write_state_marker(&tx_dir, "aborted");
                    return ExitReason::UserCancelled;
                }
            };

            write_state_marker(&tx_dir, "applying");
            let target_exe = target_dir.join(PRIMARY_EXE_NAME);
            let wait_deadline = Instant::now() + Duration::from_secs(15);

            if let Err(err) = wait_for_plan_parent_and_children(
                &plan,
                &extra_child_pids,
                &target_exe,
                wait_deadline,
            ) {
                write_state_marker(&tx_dir, "failed");
                append_maintenance_log(
                    MaintenanceLogKind::Update,
                    &plan.tx_id,
                    "wait_parent_failed",
                    &err.message,
                    Some(err.reason),
                    err.win32_code,
                );
                let res = make_result(
                    &plan.tx_id,
                    err.reason,
                    err.to_string(),
                    RollbackDisposition::NotMutated,
                    vec![],
                );
                let _ = persist_result(&plan.result_path, &res);
                if let Err(p_err) = persist_last_update_result(&res) {
                    append_maintenance_log(
                        MaintenanceLogKind::Update,
                        &plan.tx_id,
                        "persist_last_result_failed",
                        &p_err.message,
                        Some(p_err.reason),
                        p_err.win32_code,
                    );
                }
                if *relaunch {
                    relaunch_previous_wisp_if_intact(
                        &target_dir,
                        &target_binding,
                        RollbackDisposition::NotMutated,
                        expected_install_id.as_deref(),
                        &plan.parent_exe_sha256,
                    );
                }
                return err.reason;
            }

            let req = PayloadTransactionRequest {
                tx_id: plan.tx_id.clone(),
                target_dir: target_dir.clone(),
                target_version: target_version.clone(),
                expected_install_id: expected_install_id.clone(),
                expected_target_binding: Some(target_binding.clone()),
                mode: TransactionMode::InPlaceUpdate,
                launch_after: *relaunch,
            };

            match execute_extracted_payload_transaction(&req, &extracted, |_| {}) {
                Ok(report) => {
                    write_state_marker(&tx_dir, "committed");
                    clear_last_update_result();
                    let (reason, msg) = if let Some(ref launch_err) = report.launch_error {
                        (ExitReason::CommittedLaunchFailed, launch_err.clone())
                    } else {
                        (
                            ExitReason::Ok,
                            format!("Updated Wisp cleanly to v{}.", report.version),
                        )
                    };
                    let res = make_result(
                        &plan.tx_id,
                        reason,
                        msg,
                        RollbackDisposition::Committed,
                        report.warnings,
                    );
                    let _ = persist_result(&plan.result_path, &res);
                    if reason == ExitReason::CommittedLaunchFailed
                        && let Err(p_err) = persist_last_update_result(&res)
                    {
                        append_maintenance_log(
                            MaintenanceLogKind::Update,
                            &plan.tx_id,
                            "persist_last_result_failed",
                            &p_err.message,
                            Some(p_err.reason),
                            p_err.win32_code,
                        );
                    }
                    cleanup_staging_lifecycle(Some(&plan.tx_id));
                    reason
                }
                Err(err) => {
                    write_state_marker(&tx_dir, "failed");
                    let res = make_result(
                        &plan.tx_id,
                        err.reason,
                        err.to_string(),
                        err.rollback,
                        vec![],
                    );
                    let _ = persist_result(&plan.result_path, &res);
                    if let Err(p_err) = persist_last_update_result(&res) {
                        append_maintenance_log(
                            MaintenanceLogKind::Update,
                            &plan.tx_id,
                            "persist_last_result_failed",
                            &p_err.message,
                            Some(p_err.reason),
                            p_err.win32_code,
                        );
                    }

                    if err.rollback == RollbackDisposition::IncompleteRollback {
                        show_message_box(
                            "Wisp Update Recovery Required",
                            &format!(
                                "Wisp could not finish updating and automatic rollback was incomplete:\n\n{}\n\n\
                                 Please run Wisp Setup with --repair.\n\
                                 Log file: {}",
                                err,
                                maintenance_log_path(MaintenanceLogKind::Update).display()
                            ),
                            true,
                        );
                    } else if *relaunch {
                        relaunch_previous_wisp_if_intact(
                            &target_dir,
                            &target_binding,
                            err.rollback,
                            expected_install_id.as_deref(),
                            &plan.parent_exe_sha256,
                        );
                    }
                    err.reason
                }
            }
        }
        MaintenanceOp::Uninstall {
            silent,
            remove_updates_cache,
            expected_install_id,
        } => {
            if let Err(err) = emit_pipe_line("READY") {
                write_state_marker(&tx_dir, "aborted");
                return err.reason;
            }
            let extra_child_pids = match read_go_or_abort(&stdin_rx, handoff_deadline) {
                GoDirective::Go(pids) => pids,
                GoDirective::Abort => {
                    write_state_marker(&tx_dir, "aborted");
                    return ExitReason::UserCancelled;
                }
            };

            write_state_marker(&tx_dir, "applying");
            let target_exe = target_dir.join(PRIMARY_EXE_NAME);

            if !silent {
                let wait_deadline = Instant::now() + Duration::from_secs(15);
                if let Err(err) = wait_for_plan_parent_and_children(
                    &plan,
                    &extra_child_pids,
                    &target_exe,
                    wait_deadline,
                ) {
                    write_state_marker(&tx_dir, "failed");
                    let res = make_result(
                        &plan.tx_id,
                        err.reason,
                        err.to_string(),
                        RollbackDisposition::NotMutated,
                        vec![],
                    );
                    let _ = persist_result(&plan.result_path, &res);
                    show_message_box(
                        "Wisp Uninstall Failed",
                        &format!(
                            "{}\n\nLog file: {}",
                            err,
                            maintenance_log_path(MaintenanceLogKind::Uninstall).display()
                        ),
                        true,
                    );
                    return err.reason;
                }
            }

            let uninstall_req = UninstallRequest {
                tx_id: plan.tx_id.clone(),
                target_dir: target_dir.clone(),
                expected_install_id: expected_install_id.clone(),
                expected_target_binding: Some(target_binding),
                silent: *silent,
                exempt_parent: Some(plan.parent_identity),
                remove_updates_cache: *remove_updates_cache,
            };

            match execute_uninstall_transaction(&uninstall_req) {
                Ok(report) => {
                    write_state_marker(&tx_dir, "completed");
                    let res = make_result(
                        &plan.tx_id,
                        ExitReason::Ok,
                        format!(
                            "Removed Wisp from '{}' ({} files).",
                            report.target_dir.display(),
                            report.removed_files
                        ),
                        RollbackDisposition::Committed,
                        report.warnings,
                    );
                    let _ = persist_result(&plan.result_path, &res);

                    if let Some(record_path) = report.pending_reap_record
                        && let Ok(self_exe) = std::env::current_exe()
                    {
                        let _ = Command::new(self_exe)
                            .args(["--reap-record"])
                            .arg(&record_path)
                            .current_dir(std::env::temp_dir())
                            .creation_flags(CREATE_NO_WINDOW)
                            .spawn();
                    }

                    if !silent {
                        show_message_box(
                            "Wisp Uninstalled",
                            "Wisp has been removed from this PC.\n\n\
                             Your saved clips, screenshots, and replay files were kept untouched.",
                            false,
                        );
                    }
                    ExitReason::Ok
                }
                Err(err) => {
                    write_state_marker(&tx_dir, "failed");
                    let res = make_result(
                        &plan.tx_id,
                        err.reason,
                        err.to_string(),
                        err.rollback,
                        vec![],
                    );
                    let _ = persist_result(&plan.result_path, &res);
                    if !silent {
                        show_message_box(
                            "Wisp Uninstall Failed",
                            &format!(
                                "{}\n\nLog file: {}",
                                err,
                                maintenance_log_path(MaintenanceLogKind::Uninstall).display()
                            ),
                            true,
                        );
                    }
                    err.reason
                }
            }
        }
    }
}

fn run_reap_record(record_path: &Path) -> ExitReason {
    if let Err(err) = enforce_per_user_elevation_policy(false) {
        return err.reason;
    }
    let expected_dir = pending_reap_dir_in_env(&RealWindowsEnv);
    if !path_is_within(record_path, &expected_dir) {
        append_maintenance_log(
            MaintenanceLogKind::Uninstall,
            "reap-rejected",
            "reap_containment_failed",
            "Refusing --reap-record outside Wisp's owned pending-reap directory.",
            Some(ExitReason::OwnershipFailed),
            None,
        );
        return ExitReason::OwnershipFailed;
    }
    match execute_pending_reap_record(record_path, Duration::from_secs(30)) {
        Ok(()) => ExitReason::Ok,
        Err(err) => {
            append_maintenance_log(
                MaintenanceLogKind::Uninstall,
                "reap",
                "reap_failed",
                &err.message,
                Some(err.reason),
                err.win32_code,
            );
            err.reason
        }
    }
}

fn main() -> ExitCode {
    if let Err(err) = enable_strict_dll_search_policy() {
        append_maintenance_log(
            MaintenanceLogKind::Update,
            "startup",
            "dll_policy_failed",
            &err.message,
            Some(err.reason),
            err.win32_code,
        );
        return ExitCode::from(err.reason.code() as u8);
    }

    let raw_args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match parse_cli_args(&raw_args) {
        Ok(CliAction::Version) => {
            attach_parent_console_if_present();
            println!("wisp-maintenance {MAINT_VERSION}");
            ExitCode::SUCCESS
        }
        Ok(CliAction::HandoffPipe) => ExitCode::from(run_handoff_pipe().code() as u8),
        Ok(CliAction::ReapRecord(path)) => ExitCode::from(run_reap_record(&path).code() as u8),
        Err(err) => {
            attach_parent_console_if_present();
            eprintln!("{err}");
            ExitCode::from(err.reason.code() as u8)
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use ed25519_dalek::{Signer as _, SigningKey};
    use wisp_install_common::attestation::DEFAULT_RELEASE_ED25519_KID;
    use wisp_install_common::paths::NtfsObjectId;

    use super::*;

    #[test]
    fn cli_parser_requires_handoff_pipe_reap_or_version() {
        assert_eq!(
            parse_cli_args(&[OsString::from("--version")]).unwrap(),
            CliAction::Version
        );
        assert_eq!(
            parse_cli_args(&[OsString::from("--handoff-pipe")]).unwrap(),
            CliAction::HandoffPipe
        );
        assert!(matches!(
            parse_cli_args(&[
                OsString::from("--reap-record"),
                OsString::from("C:\\tmp\\r.json")
            ]),
            Ok(CliAction::ReapRecord(_))
        ));
        // Mutable `--plan <file>` is no longer accepted (`Finding 5`)!
        assert!(
            parse_cli_args(&[OsString::from("--plan"), OsString::from("C:\\tmp\\p.json")]).is_err()
        );
        assert!(parse_cli_args(&[]).is_err());
    }

    #[test]
    fn authorize_update_archive_enforces_pin_policy_wave_and_version_transition() {
        let tx_dir = updates_root_dir().join("tx-0123456789abcdef01234567");
        let zip_sha = "a".repeat(64);
        let sk = SigningKey::from_bytes(&[11_u8; 32]);
        let pk_b64 = URL_SAFE_NO_PAD.encode(sk.verifying_key().to_bytes());
        let prod_policy = ReleasePinPolicy::from_config(true, Some(&pk_b64), None);

        let hdr = URL_SAFE_NO_PAD.encode(
            format!(r#"{{"alg":"EdDSA","kid":"{DEFAULT_RELEASE_ED25519_KID}"}}"#).as_bytes(),
        );
        let payload = serde_json::json!({
            "schema_version": 1,
            "channel": "beta",
            "wave": "wave-1",
            "version": "0.2.0-beta.1",
            "published_at": "2026-12-22T12:00:00Z",
            "installer_sha256": "b".repeat(64),
            "portable_sha256": zip_sha,
        });
        let b64_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap());
        let sig = sk.sign(format!("{hdr}.{b64_payload}").as_bytes());
        let valid_jws = format!(
            "{hdr}.{b64_payload}.{}",
            URL_SAFE_NO_PAD.encode(sig.to_bytes())
        );

        // Valid signed beta attestation with matching wave and timestamp passes and derives strict ZIP path.
        let p = authorize_update_archive(
            &tx_dir,
            "beta",
            Some("wave-1"),
            "0.1.0",
            "0.2.0-beta.1",
            "2026-12-22T12:00:00Z",
            &zip_sha,
            Some(&valid_jws),
            &prod_policy,
        )
        .unwrap();
        assert_eq!(p, tx_dir.join("Wisp-v0.2.0-beta.1-win64.zip"));

        // Mismatched published_at timestamp -> rejected (`H11`)!
        assert!(
            authorize_update_archive(
                &tx_dir,
                "beta",
                Some("wave-1"),
                "0.1.0",
                "0.2.0-beta.1",
                "2026-12-23T00:00:00Z",
                &zip_sha,
                Some(&valid_jws),
                &prod_policy,
            )
            .is_err()
        );

        // Missing JWS under Required policy -> rejected!
        assert!(
            authorize_update_archive(
                &tx_dir,
                "beta",
                Some("wave-1"),
                "0.1.0",
                "0.2.0-beta.1",
                "2026-12-22T12:00:00Z",
                &zip_sha,
                None,
                &prod_policy,
            )
            .is_err()
        );

        // Wrong wave -> rejected!
        assert!(
            authorize_update_archive(
                &tx_dir,
                "beta",
                Some("wave-2"),
                "0.1.0",
                "0.2.0-beta.1",
                "2026-12-22T12:00:00Z",
                &zip_sha,
                Some(&valid_jws),
                &prod_policy,
            )
            .is_err()
        );

        // Misconfigured / malformed pin policy -> ALWAYS rejected (`Finding 3`)!
        let malformed = ReleasePinPolicy::from_config(false, Some("!!!bad-key!!!"), None);
        assert!(
            authorize_update_archive(
                &tx_dir,
                "beta",
                Some("wave-1"),
                "0.1.0",
                "0.2.0-beta.1",
                "2026-12-22T12:00:00Z",
                &zip_sha,
                Some(&valid_jws),
                &malformed,
            )
            .is_err()
        );

        // Missing key in production mode -> ALWAYS rejected (`Finding 3`)!
        let missing_prod = ReleasePinPolicy::from_config(true, None, None);
        assert!(
            authorize_update_archive(
                &tx_dir,
                "beta",
                Some("wave-1"),
                "0.1.0",
                "0.2.0-beta.1",
                "2026-12-22T12:00:00Z",
                &zip_sha,
                Some(&valid_jws),
                &missing_prod,
            )
            .is_err()
        );

        // No-op version transition (0.1.0 -> 0.1.0) -> rejected (`Finding 5`)!
        assert!(
            authorize_update_archive(
                &tx_dir,
                "stable",
                None,
                "0.1.0",
                "0.1.0",
                "2026-12-22T12:00:00Z",
                &zip_sha,
                None,
                &ReleasePinPolicy::UnpinnedDevPreview,
            )
            .is_err()
        );

        // Silent stable downgrade (0.2.0 -> 0.1.0) -> rejected (`H1`), while Beta->Stable switch
        // (0.2.0-beta.1 -> 0.1.0 on stable) IS permitted!
        assert!(
            authorize_update_archive(
                &tx_dir,
                "stable",
                None,
                "0.2.0",
                "0.1.0",
                "2026-12-22T12:00:00Z",
                &zip_sha,
                None,
                &ReleasePinPolicy::UnpinnedDevPreview,
            )
            .is_err()
        );
        assert!(
            authorize_update_archive(
                &tx_dir,
                "stable",
                None,
                "0.2.0-beta.1",
                "0.1.0",
                "2026-12-22T12:00:00Z",
                &zip_sha,
                None,
                &ReleasePinPolicy::UnpinnedDevPreview,
            )
            .is_ok()
        );

        // Public Nightly upgrades and Nightly -> Stable switches are permitted; Nightly downgrades are rejected.
        let nightly_p = authorize_update_archive(
            &tx_dir,
            "nightly",
            None,
            "0.1.0-nightly.20261227.4",
            "0.1.0-nightly.20261228.5",
            "2026-12-28T06:00:00Z",
            &zip_sha,
            None,
            &ReleasePinPolicy::UnpinnedDevPreview,
        )
        .unwrap();
        assert_eq!(
            nightly_p,
            tx_dir.join("Wisp-v0.1.0-nightly.20261228.5-win64.zip")
        );
        assert!(
            authorize_update_archive(
                &tx_dir,
                "stable",
                None,
                "0.2.0-nightly.20261228.1",
                "0.1.0",
                "2026-12-28T06:00:00Z",
                &zip_sha,
                None,
                &ReleasePinPolicy::UnpinnedDevPreview,
            )
            .is_ok()
        );
        assert!(
            authorize_update_archive(
                &tx_dir,
                "nightly",
                None,
                "0.1.0-nightly.20261228.5",
                "0.1.0-nightly.20261227.4",
                "2026-12-27T06:00:00Z",
                &zip_sha,
                None,
                &ReleasePinPolicy::UnpinnedDevPreview,
            )
            .is_err()
        );

        // Containment check rejects foreign result_path.
        let plan = MaintenancePlan {
            schema_version: 2,
            tx_id: "0123456789abcdef01234567".into(),
            target_dir: PathBuf::from(r"C:\Users\Test\AppData\Local\Programs\Wisp"),
            target_dir_ntfs_id: NtfsObjectId {
                volume_serial: 1,
                file_id: [1; 16],
            },
            parent_pid: 123,
            parent_identity: current_process_identity(),
            parent_exe_sha256: "a".repeat(64),
            child_pids: vec![],
            result_path: PathBuf::from(r"C:\Temp\evil-result.json"),
            op: MaintenanceOp::Uninstall {
                silent: true,
                remove_updates_cache: false,
                expected_install_id: None,
            },
        };
        assert!(validate_handoff_containment(&plan).is_err());
    }
}
