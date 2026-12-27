//! Built-in per-user uninstaller invoked via `wisp.exe --uninstall [--silent]` from Windows
//! Apps & Features or the Start Menu shortcut.
//!
//! # Security & Reliability Invariants
//! - Enforces non-elevated per-user policy before any dialog or mutation (`H16`).
//! - Verifies strict installation ownership via `wisp_install_common::receipt::verify_uninstall_ownership`
//!   BEFORE confirming, stopping processes, or deleting anything.
//! - Uses a live authenticated anonymous pipe handoff (`MaintenancePipeSession`) with zero-gap
//!   `TxRegistryLock` + `tx.launcher.lease` / `tx.helper.lease` handoff (`Findings 5, 10, 12`).
//! - Passes verified `(parent_identity, parent_exe_sha256, target_dir_ntfs_id)` over the pipe and
//!   preserves exact helper `ExitReason` exit codes in silent mode (`R1`, `M8`).

use std::path::Path;
use std::time::Duration;

use windows::Win32::UI::WindowsAndMessaging::{
    IDYES, MB_ICONERROR, MB_ICONQUESTION, MB_OK, MB_YESNO, MessageBoxW,
};
use windows_core::PCWSTR;
use wisp_install_common::identity::{ExitReason, InstallError, MAINTENANCE_EXE_NAME};
use wisp_install_common::logging::{
    MaintenanceLogKind, append_maintenance_log, maintenance_log_path,
};
use wisp_install_common::maintenance::{
    MaintenancePipeSession, current_process_identity, enforce_per_user_elevation_policy,
    verify_authenticode_signature,
};
use wisp_install_common::manifest::{
    MAX_RELEASE_ARCHIVE_BYTES, constant_time_eq, sha256_hex_bytes, sha256_hex_file,
    trusted_release_policy, validate_pe_x64_bytes,
};
use wisp_install_common::paths::{
    PinnedReadFileGuard, TxDirLease, TxRegistryLock, create_private_dir, generate_tx_id,
    maintenance_root_dir, query_ntfs_object_id, read_regular_file_capped, to_wide_z,
    write_file_atomic_same_volume,
};
use wisp_install_common::receipt::{InstallClassification, verify_uninstall_ownership};
use wisp_install_common::transaction::{MaintenanceOp, MaintenancePlan};

fn confirm_uninstall_dialog(install_dir: &Path) -> bool {
    let title = to_wide_z("Uninstall Wisp");
    let body = to_wide_z(&format!(
        "Are you sure you want to uninstall Wisp from:\n{}\n\n\
         Your saved clips, screenshots, and replay files will NOT be deleted.",
        install_dir.display()
    ));
    // SAFETY: Standard Win32 modal confirmation MessageBox.
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_YESNO | MB_ICONQUESTION,
        ) == IDYES
    }
}

fn show_error_dialog(msg: &str) {
    let title = to_wide_z("Wisp Uninstall");
    let body = to_wide_z(msg);
    // SAFETY: Standard Win32 modal error MessageBox.
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(body.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn map_silent_child_exit_code(raw_code: i32) -> Result<ExitReason, InstallError> {
    let reason = ExitReason::from_code(raw_code);
    if reason == ExitReason::Ok {
        Ok(ExitReason::Ok)
    } else {
        Err(InstallError::new(
            reason,
            format!(
                "Silent uninstall failed with {} (exit code {raw_code}; see {}).",
                reason.label(),
                maintenance_log_path(MaintenanceLogKind::Uninstall).display()
            ),
        ))
    }
}

fn run_uninstall_inner(silent: bool) -> Result<ExitReason, InstallError> {
    // 0. Enforce consistent non-elevated per-user policy before any UI or mutation (`H16`).
    let _ = enforce_per_user_elevation_policy(false)?;

    let cur_exe = std::env::current_exe().map_err(|e| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            format!("Unable to resolve current wisp.exe path: {e}"),
        )
    })?;
    let exe_dir = cur_exe.parent().ok_or_else(|| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            "Unable to determine Wisp installation directory.",
        )
    })?;

    // 1. Strict ownership verification BEFORE confirming or touching any global state.
    let (install_dir, classification) = verify_uninstall_ownership(exe_dir)?;
    let target_dir_ntfs_id = query_ntfs_object_id(&install_dir).ok_or_else(|| {
        InstallError::new(
            ExitReason::OwnershipFailed,
            "Unable to verify installation directory NTFS identity.",
        )
    })?;
    let (expected_install_id, expected_maint_sha) = match &classification {
        InstallClassification::NativeInstalled(r) => {
            let maint_sha = r
                .files
                .iter()
                .find(|f| f.name.eq_ignore_ascii_case(MAINTENANCE_EXE_NAME))
                .map(|f| f.sha256.clone())
                .ok_or_else(|| {
                    InstallError::new(
                        ExitReason::RecoveryRequired,
                        "Install receipt is missing wisp-maintenance.exe inventory. Re-run Wisp Setup with --repair before uninstalling.",
                    )
                })?;
            (Some(r.install_id.clone()), Some(maint_sha))
        }
        _ => (None, None),
    };

    // 2. Ask confirmation in interactive mode (user cancel returns ExitReason::UserCancelled = 12).
    if !silent && !confirm_uninstall_dialog(&install_dir) {
        return Ok(ExitReason::UserCancelled);
    }

    // 3. Single pinned bounded read of `wisp-maintenance.exe` and `wisp.exe` SHA-256 (`B5`, Finding 15).
    let src_maint = install_dir.join(MAINTENANCE_EXE_NAME);
    let maint_bytes = read_regular_file_capped(&src_maint, MAX_RELEASE_ARCHIVE_BYTES).map_err(|e| {
        InstallError::new(
            ExitReason::RecoveryRequired,
            format!(
                "Native maintenance helper '{}' is missing or unreadable ({e}). Re-run Wisp Setup with --repair before uninstalling.",
                src_maint.display()
            ),
        )
    })?;
    validate_pe_x64_bytes(&maint_bytes, MAINTENANCE_EXE_NAME)?;
    let src_sha = sha256_hex_bytes(&maint_bytes);
    if let Some(ref expected) = expected_maint_sha
        && !constant_time_eq(src_sha.as_bytes(), expected.as_bytes())
    {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            "Installed wisp-maintenance.exe failed SHA-256 verification against install receipt.",
        ));
    }
    let (parent_exe_sha256, _) = sha256_hex_file(&cur_exe)?;

    // 4. Create unique private transaction directory under `TxRegistryLock`, acquire launcher lease
    //    (kept held until helper confirms `READY` with its own `tx.helper.lease`!), pin `helper_exe`
    //    across verification & pipe spawn (`B5`, `H27`, Findings 5, 10, 12).
    let tx_id = generate_tx_id();
    let maint_root = maintenance_root_dir();
    let tx_dir = maint_root.join(format!("uninstall-{tx_id}"));
    let parent_ident = current_process_identity();
    let tx_launcher_lease = {
        let _reg_lock = TxRegistryLock::acquire_with_timeout(&maint_root, Duration::from_secs(2))?;
        create_private_dir(&tx_dir, true)?;
        let lease = TxDirLease::try_acquire_launcher(&tx_dir)?;
        let owner_bytes = serde_json::to_vec(&parent_ident).map_err(|e| {
            InstallError::new(
                ExitReason::FilesystemFailed,
                format!("Failed serializing uninstall owner marker: {e}"),
            )
        })?;
        write_file_atomic_same_volume(&tx_dir.join("owner.json"), &owner_bytes)?;
        lease
    };

    let helper_exe = tx_dir.join(MAINTENANCE_EXE_NAME);
    write_file_atomic_same_volume(&helper_exe, &maint_bytes)?;
    let pin = PinnedReadFileGuard::open_verified(&helper_exe)?;
    let (copied_sha, _) = sha256_hex_file(&helper_exe)?;
    if !constant_time_eq(copied_sha.as_bytes(), src_sha.as_bytes()) {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            "Staged maintenance helper failed SHA-256 readback verification.",
        ));
    }
    let policy = trusted_release_policy();
    if policy.require_authenticode {
        verify_authenticode_signature(&helper_exe, policy.expected_publisher)?;
    }
    pin.verify_path_unchanged(&helper_exe)?;

    let result_path = tx_dir.join("result.json");
    let plan = MaintenancePlan {
        schema_version: 2,
        tx_id: tx_id.clone(),
        target_dir: install_dir.clone(),
        target_dir_ntfs_id,
        parent_pid: parent_ident.pid,
        parent_identity: parent_ident,
        parent_exe_sha256,
        child_pids: Vec::new(),
        result_path,
        op: MaintenanceOp::Uninstall {
            silent,
            remove_updates_cache: true,
            expected_install_id,
        },
    };

    append_maintenance_log(
        MaintenanceLogKind::Uninstall,
        &tx_id,
        "handoff_to_maintenance_helper",
        &format!(
            "Spawning native wisp-maintenance.exe over authenticated pipe for '{}' (silent={silent})",
            install_dir.display()
        ),
        None,
        None,
    );

    // 5. Spawn inert helper over inherited anonymous pipe & await explicit READY while `pin` and
    //    `tx_launcher_lease` are STILL held (zero lease gap and live preflight error reporting!).
    let session = MaintenancePipeSession::spawn_and_await_ready(
        &helper_exe,
        &tx_dir,
        &plan,
        Duration::from_secs(10),
    )?;
    drop(pin);

    // Helper already holds `tx.helper.lease`; authorize execution and release launcher lease!
    let mut child = session.authorize_go(&[])?;
    drop(tx_launcher_lease);

    if silent {
        let status = child.wait().map_err(|e| {
            InstallError::new(
                ExitReason::Unclassified,
                format!("Failed waiting for silent uninstall helper: {e}"),
            )
        })?;
        let raw_code = status.code().unwrap_or(ExitReason::Unclassified.code());
        map_silent_child_exit_code(raw_code)
    } else {
        Ok(ExitReason::Ok)
    }
}

/// Run the built-in per-user Wisp uninstaller (`wisp.exe --uninstall [--silent]`).
pub fn run_uninstall(silent: bool) -> Result<ExitReason, InstallError> {
    let res = run_uninstall_inner(silent);
    if let Err(ref err) = res {
        append_maintenance_log(
            MaintenanceLogKind::Uninstall,
            "preflight",
            "uninstall_aborted",
            &err.message,
            Some(err.reason),
            err.win32_code,
        );
        if !silent {
            show_error_dialog(&format!(
                "{err}\n\nLog file: {}",
                maintenance_log_path(MaintenanceLogKind::Uninstall).display()
            ));
        }
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_uninstall_preserves_exact_exit_reason_codes() {
        assert_eq!(map_silent_child_exit_code(0).unwrap(), ExitReason::Ok);
        for expected in [
            ExitReason::ShutdownConflict,
            ExitReason::MaintenanceBusy,
            ExitReason::OwnershipFailed,
            ExitReason::RecoveryRequired,
            ExitReason::UserCancelled,
        ] {
            let err = map_silent_child_exit_code(expected.code()).unwrap_err();
            assert_eq!(err.reason, expected);
        }
    }
}
