//! Shared installation, verification, transaction, recovery, and maintenance engine for Wisp.
//!
//! Consolidates product identity, strict Windows path/reparse/hardlink guards, archive validation,
//! receipt ownership classification, pluggable OS integration (`RealWindowsEnv` / `IsolatedTestEnv`),
//! HKCU snapshot/restore, COM shortcuts, cross-session maintenance locking, acknowledged IPC
//! shutdown, and durable journaled transactions across `wisp-setup`, `wisp-maintenance`, and
//! `replay-app`.

pub mod archive;
pub mod attestation;
pub mod env;
pub mod identity;
pub mod logging;
pub mod maintenance;
pub mod manifest;
pub mod paths;
pub mod receipt;
pub mod recovery;
pub mod registry;
pub mod shortcuts;
pub mod transaction;
#[allow(dead_code)]
pub(crate) mod winres_build;

#[cfg(test)]
mod integration_tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Duration;

    static SERIAL_TX_TEST: Mutex<()> = Mutex::new(());

    use crate::archive::build_test_zip;
    use crate::env::OsIntegrationEnv;
    use crate::env::isolated::IsolatedTestEnv;
    use crate::identity::{
        ExitReason, INSTALL_RECEIPT_FILENAME, InstallError, MAINTENANCE_EXE_NAME, PRIMARY_EXE_NAME,
        PRODUCT_ID, REPAIR_QUARANTINE_SENTINEL_FILENAME, RollbackDisposition, TX_JOURNAL_FILENAME,
    };
    use crate::manifest::minimal_pe_x64_test_stub;
    use crate::paths::generate_tx_id;
    use crate::receipt::{
        InstallClassification, classify_install_dir_in_env, read_and_validate_receipt,
    };
    use crate::recovery::{
        RecoveryOutcome, cleanup_committed_journal_only_in_env, cleanup_staging_lifecycle_in_env,
        probe_has_tx_journal_in_env, recover_interrupted_transaction_in_env,
    };
    use crate::transaction::{
        PayloadTransactionRequest, TransactionFaultHooks, TransactionMode, UninstallRequest,
        execute_uninstall_transaction_in_env, execute_zip_payload_transaction_in_env,
    };

    fn make_isolated_sandbox(tag: &str) -> (PathBuf, IsolatedTestEnv, PathBuf) {
        let base = std::env::temp_dir().join(format!("wisp-iso-{tag}-{}", generate_tx_id()));
        let _ = fs::remove_dir_all(&base);
        let env_root = base.join("env");
        let install_dir = base.join("Wisp");
        let env = IsolatedTestEnv::new(env_root);
        (base, env, install_dir)
    }

    fn make_pe_with_marker(marker: &[u8]) -> Vec<u8> {
        let mut pe = minimal_pe_x64_test_stub();
        pe.extend_from_slice(marker);
        pe
    }

    fn make_release_zip(exe_marker: &[u8], readme: &[u8]) -> Vec<u8> {
        let mut pe = minimal_pe_x64_test_stub();
        pe.extend_from_slice(exe_marker);
        let mut maint_pe = minimal_pe_x64_test_stub();
        maint_pe.extend_from_slice(b"maint");
        maint_pe.extend_from_slice(exe_marker);
        build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe),
            (MAINTENANCE_EXE_NAME, &maint_pe),
            ("README.txt", readme),
            ("LICENSE", b"Copyright (c) 2026 Wisp. All rights reserved."),
            ("run-encoder-check.bat", b"@echo off\r\n"),
        ])
    }

    fn base_req(dir: PathBuf, version: &str, mode: TransactionMode) -> PayloadTransactionRequest {
        PayloadTransactionRequest {
            tx_id: generate_tx_id(),
            target_dir: dir,
            target_version: version.to_string(),
            expected_install_id: None,
            expected_target_binding: None,
            mode,
            launch_after: false,
        }
    }

    #[test]
    fn isolated_fresh_install_upgrade_and_recoverable_uninstall_lifecycle() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("lifecycle");
        let zip_v1 = make_release_zip(b"VER1", b"README v1");
        let zip_v2 = make_release_zip(b"VER2", b"README v2");

        // 1. Fresh install v0.1.0 (writes ONLY to IsolatedTestEnv, NEVER live HKCU!)
        let req1 = base_req(
            dir.clone(),
            "0.1.0",
            TransactionMode::Setup {
                autostart: true,
                desktop_shortcut: true,
                repair: false,
            },
        );
        let rep1 = execute_zip_payload_transaction_in_env(
            &req1,
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("fresh install should commit");
        assert_eq!(rep1.version, "0.1.0");
        assert!(dir.join(PRIMARY_EXE_NAME).is_file());
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        assert_eq!(
            env.read_native_install_location().as_deref(),
            Some(dir.as_path())
        );
        assert!(env.is_autostart_registered_for_dir(&dir));
        assert!(env.has_owned_desktop_shortcut(&dir));
        let r1 = read_and_validate_receipt(&dir).unwrap().unwrap();
        assert_eq!(r1.schema_version, 2);
        assert_eq!(r1.files.len(), 5);

        // 2. In-place update to v0.2.0 preserves install_id, installed_at_utc, autostart, desktop
        let req2 = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        let rep2 = execute_zip_payload_transaction_in_env(
            &req2,
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("in-place update should commit");
        assert_eq!(rep2.version, "0.2.0");
        let r2 = read_and_validate_receipt(&dir).unwrap().unwrap();
        assert_eq!(r2.version, "0.2.0");
        assert_eq!(r2.install_id, r1.install_id);
        assert_eq!(r2.installed_at_utc, r1.installed_at_utc);
        assert!(env.is_autostart_registered_for_dir(&dir));
        assert_eq!(
            env.snapshot_state()
                .hkcu
                .uninstall_display_version
                .as_deref(),
            Some("0.2.0")
        );

        // 3. Inject HKCU removal failure during uninstall -> MUST roll back ALL files & preserve Apps & Features (`R5`)!
        env.state.lock().unwrap().fail_remove_hkcu = true;
        let fail_uninst = execute_uninstall_transaction_in_env(
            &UninstallRequest {
                tx_id: generate_tx_id(),
                target_dir: dir.clone(),
                expected_install_id: Some(r2.install_id.clone()),
                expected_target_binding: None,
                silent: false,
                exempt_parent: None,
                remove_updates_cache: true,
            },
            &env,
        )
        .expect_err("uninstall with HKCU failure must abort and roll back");
        assert_eq!(fail_uninst.rollback, RollbackDisposition::RolledBack);
        assert!(
            dir.join(PRIMARY_EXE_NAME).is_file(),
            "wisp.exe must be restored on failed uninstall!"
        );
        assert!(dir.join(MAINTENANCE_EXE_NAME).is_file());
        assert!(dir.join(INSTALL_RECEIPT_FILENAME).is_file());
        assert_eq!(
            env.read_native_install_location().as_deref(),
            Some(dir.as_path()),
            "Apps & Features registration must stay intact so user can retry!"
        );

        // 4. Retry uninstall cleanly -> succeeds and cleans HKCU + shortcuts + empty dir!
        env.state.lock().unwrap().fail_remove_hkcu = false;
        let ok_uninst = execute_uninstall_transaction_in_env(
            &UninstallRequest {
                tx_id: generate_tx_id(),
                target_dir: dir.clone(),
                expected_install_id: Some(r2.install_id),
                expected_target_binding: None,
                silent: false,
                exempt_parent: None,
                remove_updates_cache: true,
            },
            &env,
        )
        .expect("retry uninstall should succeed");
        assert!(ok_uninst.removed_files >= 6);
        assert!(!dir.exists());
        assert!(env.read_native_install_location().is_none());
        assert!(!env.is_autostart_registered_for_dir(&dir));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hkcu_registration_failure_rolls_back_both_files_and_registry_snapshot() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("hkcu-rollback");
        let zip_v1 = make_release_zip(b"V1_GOOD", b"README v1");
        let zip_v2 = make_release_zip(b"V2_FAIL", b"README v2");

        // Install v0.1.0 cleanly first
        let req1 = base_req(
            dir.clone(),
            "0.1.0",
            TransactionMode::Setup {
                autostart: false,
                desktop_shortcut: false,
                repair: false,
            },
        );
        execute_zip_payload_transaction_in_env(
            &req1,
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
        let orig_hkcu = env.capture_hkcu_snapshot().unwrap();

        // Now fail mid-HKCU registration on v0.2.0 (`autostart: true` gets written BEFORE failure!)
        env.state.lock().unwrap().fail_register_hkcu = true;
        let req2 = base_req(
            dir.clone(),
            "0.2.0",
            TransactionMode::Setup {
                autostart: true,
                desktop_shortcut: false,
                repair: false,
            },
        );
        let err = execute_zip_payload_transaction_in_env(
            &req2,
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("HKCU registration failure must abort");
        assert_eq!(err.reason, ExitReason::IntegrationFailed);
        assert_eq!(err.rollback, RollbackDisposition::RolledBack);

        // Verify BOTH filesystem AND HKCU snapshot were restored completely to v0.1.0 (`R4`)!
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        assert_eq!(fs::read(dir.join("README.txt")).unwrap(), b"README v1");
        assert_eq!(
            read_and_validate_receipt(&dir).unwrap().unwrap().version,
            "0.1.0"
        );
        assert_eq!(env.capture_hkcu_snapshot().unwrap(), orig_hkcu);
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn legacy_inno_migration_cleans_up_strictly_post_commit_and_recovers_after_crash() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("legacy-inno");
        fs::create_dir_all(&dir).unwrap();
        let mut old_pe = minimal_pe_x64_test_stub();
        old_pe.extend_from_slice(b"INNO_V0");
        fs::write(dir.join(PRIMARY_EXE_NAME), &old_pe).unwrap();
        fs::write(dir.join("unins000.exe"), b"legacy-inno-unins").unwrap();
        fs::write(dir.join("unins000.dat"), b"legacy-inno-dat").unwrap();
        env.state.lock().unwrap().legacy_inno_location = Some(dir.clone());

        let zip_v1 = make_release_zip(b"NATIVE_V1", b"README native");

        // 1. Crash BEFORE commit (fail_during_integrate) -> legacy Inno files & key MUST remain 100% untouched (`R4`)!
        let req_abort = base_req(
            dir.clone(),
            "0.1.0",
            TransactionMode::Setup {
                autostart: true,
                desktop_shortcut: false,
                repair: false,
            },
        );
        let err = execute_zip_payload_transaction_in_env(
            &req_abort,
            &zip_v1,
            &env,
            TransactionFaultHooks {
                fail_during_integrate: true,
                ..Default::default()
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.rollback, RollbackDisposition::RolledBack);
        assert!(dir.join("unins000.exe").is_file());
        assert!(dir.join("unins000.dat").is_file());
        assert_eq!(
            env.read_legacy_inno_install_location().as_deref(),
            Some(dir.as_path())
        );
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), old_pe);

        // 2. Crash RIGHT AFTER TxPhase::Committed -> native registration is live, legacy still pending cleanup!
        let req_post_crash = base_req(
            dir.clone(),
            "0.1.0",
            TransactionMode::Setup {
                autostart: true,
                desktop_shortcut: false,
                repair: false,
            },
        );
        let _ = execute_zip_payload_transaction_in_env(
            &req_post_crash,
            &zip_v1,
            &env,
            TransactionFaultHooks {
                simulate_crash_post_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .unwrap_err();
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
        assert!(dir.join("unins000.exe").is_file());
        assert_eq!(
            env.read_native_install_location().as_deref(),
            Some(dir.as_path())
        );

        // 3. Post-commit recovery idempotently completes legacy Inno retirement & deletes journal!
        let outcome =
            recover_interrupted_transaction_in_env(&dir, &env).expect("post-commit recovery");
        assert!(matches!(
            outcome,
            RecoveryOutcome::CleanedCommitted {
                legacy_inno_cleaned: true,
                ..
            }
        ));
        assert!(!dir.join("unins000.exe").exists());
        assert!(!dir.join("unins000.dat").exists());
        assert!(env.read_legacy_inno_install_location().is_none());
        assert_eq!(
            env.read_native_install_location().as_deref(),
            Some(dir.as_path())
        );
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tampered_journal_paths_and_inventory_are_rejected_without_mutating_files() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("tampered-journal");
        fs::create_dir_all(&dir).unwrap();
        let victim = base.join("victim.txt");
        fs::write(&victim, b"DO-NOT-DELETE").unwrap();
        fs::write(dir.join(PRIMARY_EXE_NAME), minimal_pe_x64_test_stub()).unwrap();

        // 1. Journal attempting directory traversal via `backup_dir_name` -> rejected (`R2`)!
        let bad_dir_journal = serde_json::json!({
            "schema_version": 2,
            "tx_id": "0123456789abcdef01234567",
            "operation": "update",
            "phase": "replacing",
            "target_dir": dir.to_string_lossy(),
            "target_version": "0.2.0",
            "previous_version": "0.1.0",
            "created_install_dir": false,
            "is_legacy_inno_migration": false,
            "pending_legacy_inno_cleanup": false,
            "stage_dir_name": "..",
            "backup_dir_name": "..",
            "planned_adds": [],
            "added_files": [],
            "backed_up_files": [],
            "started_at_utc": "2026-12-22T00:00:00Z"
        });
        fs::write(
            dir.join(TX_JOURNAL_FILENAME),
            serde_json::to_string_pretty(&bad_dir_journal).unwrap(),
        )
        .unwrap();
        let err = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("tampered journal dirs must be rejected");
        assert_eq!(err.reason, ExitReason::RecoveryRequired);
        assert_eq!(fs::read(&victim).unwrap(), b"DO-NOT-DELETE");

        // 2. Journal listing disallowed filename in `added_files` -> rejected (`R2`)!
        let bad_file_journal = serde_json::json!({
            "schema_version": 2,
            "tx_id": "0123456789abcdef01234567",
            "operation": "update",
            "phase": "replacing",
            "target_dir": dir.to_string_lossy(),
            "target_version": "0.2.0",
            "previous_version": "0.1.0",
            "created_install_dir": false,
            "is_legacy_inno_migration": false,
            "pending_legacy_inno_cleanup": false,
            "stage_dir_name": ".wisp-stage-0123456789abcdef01234567",
            "backup_dir_name": ".wisp-bak-0123456789abcdef01234567",
            "planned_adds": ["../victim.txt"],
            "added_files": [],
            "backed_up_files": [],
            "started_at_utc": "2026-12-22T00:00:00Z"
        });
        fs::write(
            dir.join(TX_JOURNAL_FILENAME),
            serde_json::to_string_pretty(&bad_file_journal).unwrap(),
        )
        .unwrap();
        let err2 = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("disallowed journal filename must be rejected");
        assert_eq!(err2.reason, ExitReason::RecoveryRequired);
        assert_eq!(fs::read(&victim).unwrap(), b"DO-NOT-DELETE");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn inconsistent_install_requires_explicit_repair_and_cannot_be_uninstalled_or_updated() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("inconsistent-repair");
        let zip_v1 = make_release_zip(b"V1", b"README v1");

        // Install cleanly, then corrupt the receipt (`Inconsistent`).
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        fs::write(dir.join(INSTALL_RECEIPT_FILENAME), b"{broken").unwrap();
        fs::remove_file(dir.join("README.txt")).unwrap();

        assert!(matches!(
            classify_install_dir_in_env(&dir, &env).unwrap(),
            InstallClassification::Inconsistent { .. }
        ));

        // Ordinary update -> rejected (`RecoveryRequired`, `H14`)
        let upd_err = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.1.0", TransactionMode::InPlaceUpdate),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(upd_err.reason, ExitReason::RecoveryRequired);

        // Ordinary uninstall -> rejected (`RecoveryRequired`, `H2`, `H14`)
        let uninst_err = execute_uninstall_transaction_in_env(
            &UninstallRequest {
                tx_id: generate_tx_id(),
                target_dir: dir.clone(),
                expected_install_id: None,
                expected_target_binding: None,
                silent: false,
                exempt_parent: None,
                remove_updates_cache: false,
            },
            &env,
        )
        .unwrap_err();
        assert_eq!(uninst_err.reason, ExitReason::RecoveryRequired);

        // Explicit `--repair` -> restores missing `README.txt` and rebuilds strict v2 receipt (`M21`)!
        let rep = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("explicit --repair must succeed on inconsistent install");
        assert!(rep.repaired_files >= 1);
        assert!(dir.join("README.txt").is_file());
        let r = read_and_validate_receipt(&dir).unwrap().unwrap();
        assert_eq!(r.schema_version, 2);
        assert_eq!(r.product_id, PRODUCT_ID);

        // Verify staging cleanup ignores unrelated `vault/` folder while pruning strict `v0.0.9` (`H17`, `H5`):
        // Create private root via `create_private_dir` so stock elevated Windows runners assign explicit TokenUser owner!
        let upd_root = env.updates_root();
        crate::paths::create_private_dir(&upd_root, false).unwrap();
        fs::create_dir_all(upd_root.join("vault")).unwrap();
        fs::create_dir_all(upd_root.join("v0.0.9")).unwrap();
        fs::write(
            upd_root.join("v0.0.9").join("Wisp-v0.0.9-win64.zip"),
            b"legacy-wisp-zip",
        )
        .unwrap();
        cleanup_staging_lifecycle_in_env(None, &env);
        assert!(
            upd_root.join("vault").is_dir(),
            "unrelated folder starting with 'v' must NEVER be pruned"
        );
        assert!(
            !upd_root.join("v0.0.9").exists(),
            "strict legacy SemVer folder v0.0.9 should be pruned"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hardlink_destination_and_mid_replace_crash_recover_cleanly_in_isolation() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("hardlink-crash");
        let zip_v1 = make_release_zip(b"V1_BASE", b"README v1");
        let zip_v2 = make_release_zip(b"V2_NEXT", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();

        // 1. Mid-replace crash recovery restores v0.1.0 cleanly
        let crash_err = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(crash_err.reason, ExitReason::RecoveryRequired);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
        assert_ne!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);

        let rec = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
        assert!(matches!(
            rec,
            RecoveryOutcome::RolledBack {
                restored_files,
                ..
            } if restored_files >= 1
        ));
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());

        // 2. Hardlinked destination file is rejected leaving external file intact
        let outside = base.join("external-victim.txt");
        fs::write(&outside, b"DO-NOT-OVERWRITE").unwrap();
        fs::remove_file(dir.join("README.txt")).unwrap();
        fs::hard_link(&outside, dir.join("README.txt")).unwrap();

        let hl_err = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(hl_err.reason, ExitReason::OwnershipFailed);
        assert_eq!(hl_err.rollback, RollbackDisposition::RolledBack);
        assert_eq!(fs::read(&outside).unwrap(), b"DO-NOT-OVERWRITE");
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);

        // 3. Receipt mismatch / foreign non-empty dir rejected untouched
        let foreign = base.join("ForeignFolder");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(foreign.join("clip.mp4"), b"precious").unwrap();
        let f_err = execute_zip_payload_transaction_in_env(
            &base_req(
                foreign.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(f_err.reason, ExitReason::OwnershipFailed);
        assert_eq!(fs::read(foreign.join("clip.mp4")).unwrap(), b"precious");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn intent_before_add_crash_cleans_up_new_files_cleanly_on_recovery() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("intent-add");
        let zip_v1 = make_release_zip(b"NEW_V1", b"README v1");

        let err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks {
                simulate_crash_after_intent_before_add: true,
                ..Default::default()
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.reason, ExitReason::RecoveryRequired);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());

        // Recovery cleans up the newly created empty directory & journal cleanly!
        let rec = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
        assert!(matches!(rec, RecoveryOutcome::RolledBack { .. }));
        assert!(!dir.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn silent_uninstall_passes_exempt_parent_and_records_pending_reap_without_deadlock() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("silent-uninst");
        let zip_v1 = make_release_zip(b"SILENT_V1", b"README v1");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let r1 = read_and_validate_receipt(&dir).unwrap().unwrap();

        // Simulate holding `wisp.exe` open with NO FILE_SHARE_DELETE (just like a running waiting
        // silent parent!) while passing our own `ProcessIdentity` as `exempt_parent` (`R1`, `R5`)!
        let exe_path = dir.join(PRIMARY_EXE_NAME);
        let lock_file = fs::OpenOptions::new().read(true).open(&exe_path).unwrap();
        let self_id = crate::maintenance::current_process_identity();
        let report = execute_uninstall_transaction_in_env(
            &UninstallRequest {
                tx_id: generate_tx_id(),
                target_dir: dir.clone(),
                expected_install_id: Some(r1.install_id),
                expected_target_binding: None,
                silent: true,
                exempt_parent: Some(self_id),
                remove_updates_cache: true,
            },
            &env,
        )
        .expect("silent uninstall should complete cleanly without circular wait");
        drop(lock_file);
        assert!(report.removed_files >= 6);
        assert!(env.read_native_install_location().is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn commit_failure_rolls_back_both_files_and_hkcu_and_never_reports_not_mutated() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("commit-fail-rb");
        let zip_v1 = make_release_zip(b"V1_BASE", b"README v1");
        let zip_v2 = make_release_zip(b"V2_ABORT", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
        let orig_hkcu = env.capture_hkcu_snapshot().unwrap();

        // Fail during atomic commit -> MUST roll back files + HKCU and return `RolledBack` (`B1`, `M14`)!
        let err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks {
                fail_during_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("commit failure must abort");
        assert_eq!(err.rollback, RollbackDisposition::RolledBack);
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        assert_eq!(fs::read(dir.join("README.txt")).unwrap(), b"README v1");
        assert_eq!(
            read_and_validate_receipt(&dir).unwrap().unwrap().version,
            "0.1.0"
        );
        assert_eq!(env.capture_hkcu_snapshot().unwrap(), orig_hkcu);
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn post_crash_after_hkcu_mutation_restores_hkcu_and_files_from_protected_evidence() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("crash-after-hkcu");
        let zip_v1 = make_release_zip(b"V1_ORIG", b"README v1");
        let zip_v2 = make_release_zip(b"V2_CRASH", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
        let orig_hkcu = env.capture_hkcu_snapshot().unwrap();
        assert!(!env.is_autostart_registered_for_dir(&dir));

        let err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_after_hkcu_before_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("crash after HKCU mutation must leave journal for recovery");
        assert_eq!(err.reason, ExitReason::RecoveryRequired);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
        assert!(env.is_autostart_registered_for_dir(&dir));

        // Process-restart recovery restores BOTH files AND original HKCU snapshot (`B1`, `R4`)!
        let outcome = recover_interrupted_transaction_in_env(&dir, &env)
            .expect("recovery after HKCU crash should succeed");
        assert!(matches!(
            outcome,
            RecoveryOutcome::RolledBack {
                hkcu_restored: true,
                ..
            }
        ));
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        assert_eq!(env.capture_hkcu_snapshot().unwrap(), orig_hkcu);
        assert!(!env.is_autostart_registered_for_dir(&dir));
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn tampered_committed_journal_and_foreign_planned_add_are_rejected_and_preserved() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("tamper-evidence");
        let zip_v1 = make_release_zip(b"V1_BASE", b"README v1");

        // 1. Crash fresh install after writing intent before adds (`B3`, `R3`)
        let err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks {
                simulate_crash_after_intent_before_add: true,
                ..Default::default()
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(err.reason, ExitReason::RecoveryRequired);

        // Tamper protected `TxEvidence` to claim `phase: "committed"` while `committed: false`
        // AND tamper locator `tx_id` -> both MUST be rejected cleanly (`B3`, Finding 6)!
        let journal_path = dir.join(TX_JOURNAL_FILENAME);
        let orig_locator_text = fs::read_to_string(&journal_path).unwrap();
        let locator: crate::transaction::TxLocator =
            serde_json::from_str(&orig_locator_text).unwrap();
        let forged_locator = orig_locator_text.replace(&locator.tx_id, "000000000000000000000000");
        fs::write(&journal_path, &forged_locator).unwrap();
        let forged_loc_err = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("forged locator tx_id must be rejected against protected TxEvidence");
        assert_eq!(forged_loc_err.reason, ExitReason::RecoveryRequired);
        fs::write(&journal_path, &orig_locator_text).unwrap();

        let evidence_path = crate::recovery::tx_evidence_path_in_env(&env, &locator.tx_id).unwrap();
        let orig_ev_text = fs::read_to_string(&evidence_path).unwrap();
        let forged_ev = orig_ev_text.replace("\"replacing\"", "\"committed\"");
        assert_ne!(forged_ev, orig_ev_text);
        fs::write(&evidence_path, &forged_ev).unwrap();

        let forged_err = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("contradictory phase/committed in TxEvidence must be rejected");
        assert_eq!(forged_err.reason, ExitReason::RecoveryRequired);

        // Restore valid evidence, then place a foreign file with DIFFERENT bytes at `README.txt`
        // (which is in `planned_adds`). Rollback MUST preserve the foreign file (`B3`, `R3`)!
        fs::write(&evidence_path, &orig_ev_text).unwrap();
        fs::write(dir.join("README.txt"), b"USER_FOREIGN_DATA_DO_NOT_DELETE").unwrap();
        let rec = recover_interrupted_transaction_in_env(&dir, &env)
            .expect("corroborated rollback should complete safely");
        assert!(matches!(rec, RecoveryOutcome::RolledBack { .. }));
        assert_eq!(
            fs::read(dir.join("README.txt")).unwrap(),
            b"USER_FOREIGN_DATA_DO_NOT_DELETE",
            "rollback must never delete a file whose digest does not match evidence.planned_add_digests"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn elevated_process_is_rejected_for_install_update_and_uninstall_without_mutation() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("elevation-policy");
        let zip_v1 = make_release_zip(b"V1_NON_ELEV", b"README v1");
        let zip_v2 = make_release_zip(b"V2_NON_ELEV", b"README v2");

        // Elevated fresh install -> rejected BEFORE creating target directory (`H25`, `H29`)!
        env.state.lock().unwrap().simulated_elevated = true;
        let err_fresh = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("elevated install must fail closed");
        assert_eq!(err_fresh.reason, ExitReason::OwnershipFailed);
        assert!(!dir.exists());

        // Non-elevated install succeeds cleanly
        env.state.lock().unwrap().simulated_elevated = false;
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let r1 = read_and_validate_receipt(&dir).unwrap().unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();

        // Elevated update & uninstall -> both fail closed without touching files or HKCU!
        env.state.lock().unwrap().simulated_elevated = true;
        let err_upd = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("elevated update must fail closed");
        assert_eq!(err_upd.reason, ExitReason::OwnershipFailed);

        let err_uninst = execute_uninstall_transaction_in_env(
            &UninstallRequest {
                tx_id: generate_tx_id(),
                target_dir: dir.clone(),
                expected_install_id: Some(r1.install_id),
                expected_target_binding: None,
                silent: false,
                exempt_parent: None,
                remove_updates_cache: false,
            },
            &env,
        )
        .expect_err("elevated uninstall must fail closed");
        assert_eq!(err_uninst.reason, ExitReason::OwnershipFailed);
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        assert_eq!(
            env.read_native_install_location().as_deref(),
            Some(dir.as_path())
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn silent_uninstall_with_real_running_child_retires_commits_and_reaps_cleanly() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("real-child-silent-uninst");

        // Use real Windows x64 `sort.exe` (~48 KB) as `wisp.exe` so the Windows kernel genuinely
        // maps the executable image section while the child sits blocked on piped stdin (`B2`, `M29`)!
        let sort_exe_bytes = fs::read(r"C:\Windows\System32\sort.exe")
            .expect("Windows System32 sort.exe present on x64 host");
        let mut maint_pe = minimal_pe_x64_test_stub();
        maint_pe.extend_from_slice(b"maint-real-child");
        let real_zip = build_test_zip(&[
            (PRIMARY_EXE_NAME, &sort_exe_bytes),
            (MAINTENANCE_EXE_NAME, &maint_pe),
            ("README.txt", b"README real child"),
            ("LICENSE", b"Copyright (c) 2026 Wisp. All rights reserved."),
            ("run-encoder-check.bat", b"@echo off\r\n"),
        ]);

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &real_zip,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let r1 = read_and_validate_receipt(&dir).unwrap().unwrap();

        // Launch the installed `dir\wisp.exe` as a real running child process (working dir outside `dir`!).
        let mut child = std::process::Command::new(dir.join(PRIMARY_EXE_NAME))
            .current_dir(&base)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn real running child copy of wisp.exe");
        let child_ident = crate::maintenance::query_process_identity(child.id())
            .expect("query real child ProcessIdentity");

        let report = execute_uninstall_transaction_in_env(
            &UninstallRequest {
                tx_id: generate_tx_id(),
                target_dir: dir.clone(),
                expected_install_id: Some(r1.install_id),
                expected_target_binding: None,
                silent: true,
                exempt_parent: Some(child_ident),
                remove_updates_cache: true,
            },
            &env,
        )
        .expect("silent uninstall with live mapped child executable must commit cleanly");

        // Verify `wisp.exe` was retired out of `dir` and committed `PendingReapRecord` v2 exists (`B2`, `H28`)!
        assert!(!dir.join(PRIMARY_EXE_NAME).exists());
        assert!(env.read_native_install_location().is_none());
        let reap_record_path = report
            .pending_reap_record
            .expect("committed PendingReapRecord v2 must be created");
        let rec: crate::recovery::PendingReapRecord =
            serde_json::from_str(&fs::read_to_string(&reap_record_path).unwrap()).unwrap();
        assert_eq!(rec.schema_version, 2);
        assert!(rec.committed);
        assert_eq!(rec.tx_id, report.tx_id);
        assert!(rec.retired_file.is_file());

        // Let the running child exit cleanly with a strict monotonic deadline (`M3`: never wait unbounded!).
        drop(child.stdin.take());
        let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let status = loop {
            if let Ok(Some(st)) = child.try_wait() {
                break st;
            }
            if std::time::Instant::now() >= wait_deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("running child copy of wisp.exe did not exit within bounded 5s deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        assert!(status.success());

        // Reap the retired executable using the committed v2 record and verify complete cleanup!
        crate::recovery::execute_pending_reap_record_in_env(
            &reap_record_path,
            &env,
            std::time::Duration::from_secs(5),
        )
        .expect("committed pending reap must delete retired exe and record cleanly");
        assert!(!rec.retired_file.exists());
        assert!(!reap_record_path.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round4_finding1_silent_uninstall_retired_exe_survives_aging_and_committed_recovery_enqueues_reap_and_shortcuts()
     {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r4-finding1");
        let zip_v1 = make_release_zip(b"R4_F1_EXE", b"README f1");
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: true,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe_bytes = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
        let (orig_sha, orig_sz) =
            crate::manifest::sha256_hex_file(&dir.join(PRIMARY_EXE_NAME)).unwrap();
        let r1 = read_and_validate_receipt(&dir).unwrap().unwrap();
        let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();

        // Part A: Interrupted silent uninstall BEFORE commit, with retired exe in non-prunable
        // `<maintenance_root>\retired` AND an aged `uninstall-<tx_id>` dir with dead owner & NO lease.
        let tx_id = generate_tx_id();
        let (retired_path, in_private) =
            crate::recovery::derive_retired_exe_path(&env, &dir, &tx_id).unwrap();
        assert!(in_private);
        crate::paths::create_private_dir(retired_path.parent().unwrap(), false).unwrap();
        let uninst_tx_dir = env.maintenance_root().join(format!("uninstall-{tx_id}"));
        crate::paths::create_private_dir(&uninst_tx_dir, true).unwrap();
        fs::write(uninst_tx_dir.join("state.txt"), "applying").unwrap();

        // Move live `wisp.exe` to non-prunable retired path and persist uncommitted evidence + locator.
        fs::rename(dir.join(PRIMARY_EXE_NAME), &retired_path).unwrap();
        let ret_id = crate::paths::query_ntfs_object_id(&retired_path).unwrap();
        let started = crate::identity::now_utc_iso8601();
        let locator = crate::transaction::TxLocator {
            schema_version: 3,
            tx_id: tx_id.clone(),
            operation: crate::transaction::TxOperation::Uninstall,
            target_dir: dir.to_string_lossy().into_owned(),
            target_dir_ntfs_id: dir_id,
            expected_install_id: Some(r1.install_id.clone()),
            started_at_utc: started.clone(),
        };
        let mut ev = crate::recovery::TxEvidence {
            schema_version: 2,
            generation: 0,
            tx_id: tx_id.clone(),
            operation: crate::transaction::TxOperation::Uninstall,
            phase: crate::transaction::TxPhase::Replacing,
            target_dir: locator.target_dir.clone(),
            target_dir_ntfs_id: dir_id,
            target_version: None,
            previous_version: Some("0.1.0".into()),
            expected_install_id: Some(r1.install_id.clone()),
            created_install_dir: false,
            is_legacy_inno_migration: false,
            pending_legacy_inno_cleanup: false,
            expected_legacy_inno_files: Vec::new(),
            post_commit_shortcuts: crate::transaction::PostCommitShortcuts::RemoveOwned,
            hkcu_snapshot: env.capture_hkcu_snapshot().unwrap(),
            hkcu_mutations: crate::registry::HkcuMutationPlan::default(),
            hkcu_mutated: false,
            planned_add_digests: Vec::new(),
            staged_digests: Vec::new(),
            backed_up_digests: Vec::new(),
            expected_uninstall_digests: Vec::new(),
            retired_exe: Some(crate::transaction::RetiredExeRecord {
                name: PRIMARY_EXE_NAME.into(),
                retired_path: retired_path.clone(),
                sha256: orig_sha.clone(),
                size_bytes: orig_sz,
                ntfs_id: Some(ret_id),
                parent_identity: None,
            }),
            supersedes_quarantine_id: None,
            predecessor_cleanup_dirs: Vec::new(),
            predecessor_cleanup_digests: Vec::new(),
            committed_install_id: None,
            committed_receipt_sha256: None,
            rollback_completed: false,
            committed: false,
            started_at_utc: started,
        };
        crate::recovery::persist_tx_evidence(&env, &mut ev).unwrap();
        crate::paths::write_file_atomic_same_volume(
            &dir.join(TX_JOURNAL_FILENAME),
            &serde_json::to_vec_pretty(&locator).unwrap(),
        )
        .unwrap();

        // Run staging cleanup with `min_age = ZERO` semantics (even with no lease held!):
        // Uncommitted `TxEvidence` MUST veto deletion of BOTH `uninstall-<tx_id>` AND `retired_path`!
        cleanup_staging_lifecycle_in_env(None, &env);
        assert!(retired_path.is_file(), "retired exe MUST survive cleanup");
        assert!(
            uninst_tx_dir.is_dir(),
            "evidence-referenced tx dir MUST survive cleanup"
        );

        // Recovery MUST restore `wisp.exe` byte-for-byte!
        let rec = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
        assert!(matches!(
            rec,
            RecoveryOutcome::RolledBack {
                restored_files: 1,
                ..
            }
        ));
        assert_eq!(
            fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(),
            orig_exe_bytes
        );
        assert!(!retired_path.exists());

        // Part B: Crash strictly AFTER authoritative commit and BEFORE PendingReapRecord creation!
        // Recovery MUST durably create PendingReapRecord v2 AND remove owned shortcuts BEFORE
        // discarding locator & evidence!
        let tx2 = generate_tx_id();
        let (retired2, _) = crate::recovery::derive_retired_exe_path(&env, &dir, &tx2).unwrap();
        fs::rename(dir.join(PRIMARY_EXE_NAME), &retired2).unwrap();
        let ret2_id = crate::paths::query_ntfs_object_id(&retired2).unwrap();
        let started2 = crate::identity::now_utc_iso8601();
        let loc2 = crate::transaction::TxLocator {
            schema_version: 3,
            tx_id: tx2.clone(),
            operation: crate::transaction::TxOperation::Uninstall,
            target_dir: dir.to_string_lossy().into_owned(),
            target_dir_ntfs_id: dir_id,
            expected_install_id: Some(r1.install_id.clone()),
            started_at_utc: started2.clone(),
        };
        let mut ev2 = crate::recovery::TxEvidence {
            schema_version: 2,
            generation: 0,
            tx_id: tx2.clone(),
            operation: crate::transaction::TxOperation::Uninstall,
            phase: crate::transaction::TxPhase::Committed,
            target_dir: loc2.target_dir.clone(),
            target_dir_ntfs_id: dir_id,
            target_version: None,
            previous_version: Some("0.1.0".into()),
            expected_install_id: Some(r1.install_id),
            created_install_dir: false,
            is_legacy_inno_migration: false,
            pending_legacy_inno_cleanup: false,
            expected_legacy_inno_files: Vec::new(),
            post_commit_shortcuts: crate::transaction::PostCommitShortcuts::RemoveOwned,
            hkcu_snapshot: env.capture_hkcu_snapshot().unwrap(),
            hkcu_mutations: crate::registry::HkcuMutationPlan::default(),
            hkcu_mutated: true,
            planned_add_digests: Vec::new(),
            staged_digests: Vec::new(),
            backed_up_digests: Vec::new(),
            expected_uninstall_digests: Vec::new(),
            retired_exe: Some(crate::transaction::RetiredExeRecord {
                name: PRIMARY_EXE_NAME.into(),
                retired_path: retired2.clone(),
                sha256: orig_sha,
                size_bytes: orig_sz,
                ntfs_id: Some(ret2_id),
                parent_identity: None,
            }),
            supersedes_quarantine_id: None,
            predecessor_cleanup_dirs: Vec::new(),
            predecessor_cleanup_digests: Vec::new(),
            committed_install_id: None,
            committed_receipt_sha256: None,
            rollback_completed: false,
            committed: true,
            started_at_utc: started2,
        };
        crate::recovery::persist_tx_evidence(&env, &mut ev2).unwrap();
        crate::paths::write_file_atomic_same_volume(
            &dir.join(TX_JOURNAL_FILENAME),
            &serde_json::to_vec_pretty(&loc2).unwrap(),
        )
        .unwrap();
        assert!(env.has_owned_desktop_shortcut(&dir));
        assert!(!env.snapshot_state().start_menu_shortcuts.is_empty());

        let rec2 = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
        assert!(matches!(rec2, RecoveryOutcome::CleanedCommitted { .. }));
        assert!(!env.has_owned_desktop_shortcut(&dir));
        assert!(env.snapshot_state().start_menu_shortcuts.is_empty());
        let reap_path = crate::recovery::pending_reap_dir_in_env(&env).join(format!("{tx2}.json"));
        assert!(
            reap_path.is_file(),
            "committed recovery MUST recreate missing PendingReapRecord v2"
        );
        crate::recovery::execute_pending_reap_record_in_env(
            &reap_path,
            &env,
            std::time::Duration::from_secs(2),
        )
        .unwrap();
        assert!(!retired2.exists());
        assert!(!reap_path.exists());

        // Part C: Second-volume retirement path derives same-volume sibling `.wisp-retired-<tx>.exe`.
        let second_vol_env = IsolatedTestEnv::new(PathBuf::from(r"Z:\WispTestEnv"));
        let (sib_path, sib_priv) =
            crate::recovery::derive_retired_exe_path(&second_vol_env, &dir, &tx2).unwrap();
        assert!(!sib_priv);
        assert_eq!(sib_path, base.join(format!(".wisp-retired-{tx2}.exe")));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round4_finding2_corrupt_evidence_fails_closed_normally_and_recovers_via_trusted_repair() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r4-finding2");
        let zip_v1 = make_release_zip(b"R4_F2_V1", b"README v1");
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        // Write a corrupt transaction locator with no matching protected evidence.
        fs::write(dir.join(TX_JOURNAL_FILENAME), b"{corrupt-json").unwrap();

        // Normal setup MUST fail closed (`RecoveryRequired`).
        let normal_err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("normal setup must fail closed on corrupt locator/evidence");
        assert_eq!(normal_err.reason, ExitReason::RecoveryRequired);

        // Explicit `--repair` on a corroborated Wisp folder quarantines corrupt locator and succeeds!
        let rep = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("explicit --repair must quarantine corrupt evidence on owned Wisp folder");
        assert_eq!(rep.version, "0.1.0");
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        assert!(env.maintenance_root().join("quarantine").is_dir());

        // Foreign folder with a corrupt locator MUST STILL be rejected by `--repair` (`OwnershipFailed`)!
        let foreign_dir = base.join("ForeignWithCorruptJournal");
        fs::create_dir_all(&foreign_dir).unwrap();
        fs::write(foreign_dir.join("notes.docx"), b"user document").unwrap();
        fs::write(foreign_dir.join(TX_JOURNAL_FILENAME), b"{corrupt").unwrap();
        let foreign_err = execute_zip_payload_transaction_in_env(
            &base_req(
                foreign_dir,
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("--repair must never quarantine or mutate foreign folders");
        assert_eq!(foreign_err.reason, ExitReason::OwnershipFailed);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round4_finding6_and_7_untracked_wisp_old_preserved_and_fresh_commit_failure_leaves_zero_shortcuts()
     {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r4-finding6-7");
        let zip_v1 = make_release_zip(b"R4_F67_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R4_F67_V2", b"README v2");

        // 1. Fresh install with commit failure + desktop_shortcut=true MUST leave ZERO shortcuts (`Finding 7`)!
        let commit_err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: true,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks {
                fail_during_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("injected commit failure must roll back");
        assert_eq!(commit_err.rollback, RollbackDisposition::RolledBack);
        assert!(!dir.exists());
        assert!(
            env.snapshot_state().desktop_shortcut_target.is_none(),
            "rolled-back fresh install must leave zero desktop shortcuts"
        );
        assert!(
            env.snapshot_state().start_menu_shortcuts.is_empty(),
            "rolled-back fresh install must leave zero Start Menu shortcuts"
        );

        // 2. Fallible HKCU snapshot capture error aborts BEFORE mutating filesystem (`Finding 7`)!
        env.state.lock().unwrap().fail_capture_hkcu = true;
        let snap_err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: true,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("HKCU snapshot capture failure must abort before mutation");
        assert_eq!(snap_err.reason, ExitReason::IntegrationFailed);
        assert!(!dir.exists());
        env.state.lock().unwrap().fail_capture_hkcu = false;

        // 3. Normal update MUST preserve a pre-existing untracked `wisp.exe.old` (`Finding 6`)!
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let old_backup = dir.join("wisp.exe.old");
        fs::write(&old_backup, b"USER_KEPT_BACKUP_BYTES").unwrap();
        execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("normal update succeeds with pre-existing wisp.exe.old");
        assert_eq!(
            fs::read(&old_backup).unwrap(),
            b"USER_KEPT_BACKUP_BYTES",
            "committed cleanup MUST NEVER delete untracked wisp.exe.old"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round4_finding8_evidence_storage_failure_cleans_prep_artifacts_so_retry_succeeds() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r4-finding8");
        let zip_v1 = make_release_zip(b"R4_F8_V1", b"README f8");

        // Block evidence directory creation by placing a regular file at `<maintenance_root>\tx-evidence`.
        crate::paths::create_private_dir(&env.maintenance_root(), false).unwrap();
        let ev_blocker = crate::recovery::tx_evidence_dir_in_env(&env);
        fs::write(&ev_blocker, b"blocker").unwrap();

        let err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("unavailable evidence directory must fail initialization");
        assert!(matches!(
            err.reason,
            ExitReason::FilesystemFailed | ExitReason::OwnershipFailed
        ));
        assert!(
            !dir.exists(),
            "PreparationGuard must remove newly created install/stage/backup dirs on init failure"
        );

        // Once evidence storage recovers, setup/repair MUST succeed with zero OwnershipFailed!
        fs::remove_file(&ev_blocker).unwrap();
        let ok = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("setup/repair must succeed once evidence storage recovers");
        assert_eq!(ok.version, "0.1.0");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round4_finding10_11_and_13_elevated_cleanup_noop_nested_owner_and_strict_readiness_probe() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, _dir) = make_isolated_sandbox("r4-f10-11-13");

        // Finding 10: Elevated cleanup MUST be a complete no-op.
        let tx_hex = generate_tx_id();
        let done_tx = env.updates_root().join(format!("tx-{tx_hex}"));
        crate::paths::create_private_dir(&done_tx, true).unwrap();
        fs::write(done_tx.join("state.txt"), "committed").unwrap();
        env.state.lock().unwrap().simulated_elevated = true;
        cleanup_staging_lifecycle_in_env(None, &env);
        assert!(
            done_tx.is_dir(),
            "elevated cleanup must NOT delete staging dirs"
        );
        env.state.lock().unwrap().simulated_elevated = false;

        // Finding 11: Nested `create_private_dir` assigns explicit `TokenUser` owner to newly
        // created ancestors so subsequent `create_private_dir` on an intermediate ancestor passes!
        let mid = base.join("nested-a").join("nested-b");
        let leaf = mid.join("leaf");
        crate::paths::create_private_dir(&leaf, true).expect("nested leaf created");
        crate::paths::create_private_dir(&mid, false)
            .expect("intermediate ancestor created by create_private_dir must pass owner check");

        // Finding 13: Astra's exact Win32 readiness probe — real `hostname.exe` copied as `wisp.exe`
        // exits 0 immediately without running an authenticated Wisp daemon -> MUST return
        // `CommittedLaunchFailed` (NEVER `Ok(())`!) without leaving any stray child process!
        let fake_daemon_dir = base.join("FakeDaemonEarlyExit");
        fs::create_dir_all(&fake_daemon_dir).unwrap();
        let host_bytes = fs::read(r"C:\Windows\System32\hostname.exe").unwrap();
        let fake_exe = fake_daemon_dir.join(PRIMARY_EXE_NAME);
        fs::write(&fake_exe, &host_bytes).unwrap();
        let host_sha = crate::manifest::sha256_hex_bytes(&host_bytes);
        let launch_err =
            crate::transaction::verify_and_launch_installed_wisp(&fake_daemon_dir, &host_sha, true)
                .expect_err("early-exiting non-daemon binary MUST fail readiness check");
        assert_eq!(launch_err.reason, ExitReason::CommittedLaunchFailed);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round5_b1_repair_preserves_valid_rollback_on_locked_evidence_and_pre_commit_abort() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r5-b1");
        let zip_v1 = make_release_zip(b"R5_B1_V1_ORIG", b"README v1");
        let zip_v2 = make_release_zip(b"R5_B1_V2_NEW", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();

        // Interrupt update mid-replace (leaving valid locator, backup, and protected TxEvidence).
        let interrupted_tx = generate_tx_id();
        let mut req_v2 = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        req_v2.tx_id = interrupted_tx.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &req_v2,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("simulated mid-replace crash");
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
        let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &interrupted_tx).unwrap();
        assert!(ev_path.is_file());

        // Hold the evidence file under an exclusive sharing lock (share_mode = 0) AND attempt `--repair`.
        // B1: Transient sharing/permission/IO failure MUST NOT quarantine or delete rollback data!
        let lock_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&ev_path)
            .expect("exclusively lock evidence file");
        let repair_err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("repair MUST fail closed while valid evidence is locked");
        assert_eq!(repair_err.reason, ExitReason::RecoveryRequired);
        assert!(
            dir.join(TX_JOURNAL_FILENAME).is_file(),
            "locator MUST survive locked-evidence repair attempt"
        );
        assert!(
            dir.join(format!(".wisp-bak-{interrupted_tx}")).is_dir(),
            "backup directory MUST survive locked-evidence repair attempt"
        );
        drop(lock_file);

        // Once lock clears, ordinary recovery rolls back cleanly to exact v0.1.0 bytes!
        let rec = recover_interrupted_transaction_in_env(&dir, &env)
            .expect("recovery after releasing evidence lock must succeed");
        assert!(matches!(rec, RecoveryOutcome::RolledBack { .. }));
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);

        // Part B: Corrupt locator on corroborated install + quarantine write blocked (regular file
        // blocking `<maintenance_root>\quarantine`) -> fails BEFORE deleting locator!
        let corrupt_bytes = b"{corrupt-locator-b1";
        fs::write(dir.join(TX_JOURNAL_FILENAME), corrupt_bytes).unwrap();
        let quar_blocker = env.maintenance_root().join("quarantine");
        fs::write(&quar_blocker, b"blocker").unwrap();
        let q_err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("blocked quarantine archival must abort before deleting locator");
        assert!(matches!(
            q_err.reason,
            ExitReason::FilesystemFailed
                | ExitReason::RecoveryRequired
                | ExitReason::OwnershipFailed
        ));
        assert_eq!(
            fs::read(dir.join(TX_JOURNAL_FILENAME)).unwrap(),
            corrupt_bytes,
            "unarchived corrupt locator must NOT be deleted when quarantine write fails"
        );
        fs::remove_file(&quar_blocker).unwrap();

        // Part C: Pre-commit repair failure restores quarantined locator cleanly (`B1`)!
        let fail_rep = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks {
                fail_during_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("pre-commit repair failure must roll back");
        assert_eq!(fail_rep.rollback, RollbackDisposition::RolledBack);
        assert_eq!(
            fs::read(dir.join(TX_JOURNAL_FILENAME)).unwrap(),
            corrupt_bytes,
            "pre-commit repair rollback must restore quarantined locator"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round5_b2_cleanup_and_repair_preserve_unrelated_bak_and_reclaim_directories() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r5-b2");
        let zip_v1 = make_release_zip(b"R5_B2_V1", b"README v1");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        // Case A (Astra's exact probe 1): unrelated `.wisp-bak-photos` inside install_dir + corrupt locator.
        let photos_dir = dir.join(".wisp-bak-photos");
        fs::create_dir_all(&photos_dir).unwrap();
        let photo_sentinel = photos_dir.join("family-photo.txt");
        fs::write(&photo_sentinel, b"DO_NOT_DELETE_PHOTOS").unwrap();
        fs::write(dir.join(TX_JOURNAL_FILENAME), b"{corrupt").unwrap();

        let err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("repair MUST reject directory containing unrelated .wisp-bak-photos");
        assert_eq!(err.reason, ExitReason::OwnershipFailed);
        assert_eq!(
            fs::read(&photo_sentinel).unwrap(),
            b"DO_NOT_DELETE_PHOTOS",
            "unrelated .wisp-bak-photos sentinel MUST be preserved"
        );

        // Case B (Astra's exact probe 2): `.wisp-reclaim-photographs` AND uncorroborated
        // `.wisp-reclaim-<valid_tx_id>` (missing private ReclaimClaimRecord) inside updates_root.
        let upd_root = env.updates_root();
        crate::paths::create_private_dir(&upd_root, false).unwrap();
        let fake_reclaim = upd_root.join(".wisp-reclaim-photographs");
        fs::create_dir_all(&fake_reclaim).unwrap();
        let reclaim_sentinel = fake_reclaim.join("keep.txt");
        fs::write(&reclaim_sentinel, b"DO_NOT_DELETE_RECLAIM").unwrap();

        let uncorrob_tx = generate_tx_id();
        let uncorrob_reclaim = upd_root.join(format!(".wisp-reclaim-{uncorrob_tx}"));
        fs::create_dir_all(&uncorrob_reclaim).unwrap();
        let uncorrob_sentinel = uncorrob_reclaim.join("keep2.txt");
        fs::write(&uncorrob_sentinel, b"UNCORROBORATED_TX_NAME").unwrap();

        cleanup_staging_lifecycle_in_env(None, &env);
        assert_eq!(
            fs::read(&reclaim_sentinel).unwrap(),
            b"DO_NOT_DELETE_RECLAIM",
            "ordinary staging cleanup MUST preserve .wisp-reclaim-photographs"
        );
        assert_eq!(
            fs::read(&uncorrob_sentinel).unwrap(),
            b"UNCORROBORATED_TX_NAME",
            "ordinary staging cleanup MUST preserve uncorroborated .wisp-reclaim-<tx> without private ReclaimClaimRecord"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round5_b3_schema_v1_receipt_and_zero_byte_original_commit_and_rollback_cleanly() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r5-b3");
        let zip_v1 = make_release_zip(b"R5_B3_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R5_B3_V2", b"README v2");

        // Helper to seed a schema-v1 receipt (no `install_id` JSON key at all!).
        let seed_v1 = |target: &PathBuf| {
            let _ = fs::remove_dir_all(target);
            execute_zip_payload_transaction_in_env(
                &base_req(
                    target.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let v2_rec = read_and_validate_receipt(target).unwrap().unwrap();
            let v1_json = serde_json::json!({
                "schema_version": 1,
                "product_id": PRODUCT_ID,
                "version": v2_rec.version,
                "install_dir": v2_rec.install_dir,
                "installed_at_utc": v2_rec.installed_at_utc,
                "updated_at_utc": null,
                "autostart": false,
                "desktop_shortcut": false,
                "files": v2_rec.files,
            });
            fs::write(
                target.join(INSTALL_RECEIPT_FILENAME),
                serde_json::to_vec_pretty(&v1_json).unwrap(),
            )
            .unwrap();
        };

        // 1a. Schema-v1 receipt + forced commit failure -> clean RolledBack to original v1 receipt!
        seed_v1(&dir);
        let orig_v1_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
        let v1_fail = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.1",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks {
                fail_during_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("forced commit failure on v1 install must roll back");
        assert_eq!(v1_fail.rollback, RollbackDisposition::RolledBack);
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_v1_exe);
        assert_eq!(
            read_and_validate_receipt(&dir).unwrap().unwrap().version,
            "0.1.0"
        );

        // 1b. Schema-v1 receipt + repair commit -> commits cleanly with zero residual journal!
        let v1_ok = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.1",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("repair of schema-v1 receipt must commit cleanly");
        assert!(v1_ok.warnings.is_empty(), "warnings={:?}", v1_ok.warnings);
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        assert_eq!(
            read_and_validate_receipt(&dir).unwrap().unwrap().version,
            "0.1.1"
        );

        // 2. Schema-v2 installation containing a 0-byte original `README.txt` on disk (both with
        //    unchanged receipt — Astra's exact probe — AND with 0-byte receipt entry) (`B3`):
        let seed_empty_readme = |target: &PathBuf, update_receipt: bool| {
            let _ = fs::remove_dir_all(target);
            execute_zip_payload_transaction_in_env(
                &base_req(
                    target.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            fs::write(target.join("README.txt"), b"").unwrap();
            if update_receipt {
                let mut rec = read_and_validate_receipt(target).unwrap().unwrap();
                for f in &mut rec.files {
                    if f.name.eq_ignore_ascii_case("README.txt") {
                        f.sha256 = crate::manifest::EMPTY_SHA256_HEX.to_string();
                        f.size_bytes = 0;
                    }
                }
                fs::write(
                    target.join(INSTALL_RECEIPT_FILENAME),
                    serde_json::to_vec_pretty(&rec).unwrap(),
                )
                .unwrap();
            }
        };

        for update_receipt in [false, true] {
            // 2a. Forced commit failure restores exact 0-byte README.txt cleanly!
            seed_empty_readme(&dir, update_receipt);
            let empty_fail = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    fail_during_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("forced commit failure with 0-byte original must roll back");
            assert_eq!(empty_fail.rollback, RollbackDisposition::RolledBack);
            assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
            assert_eq!(fs::read(dir.join("README.txt")).unwrap(), b"");
            assert_eq!(
                read_and_validate_receipt(&dir).unwrap().unwrap().version,
                "0.1.0"
            );

            // 2b. Repair of 0-byte original commits cleanly with zero residual journal!
            let empty_ok = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .expect("repair of 0-byte original must commit cleanly");
            assert!(
                empty_ok.warnings.is_empty(),
                "warnings={:?}",
                empty_ok.warnings
            );
            assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
            assert_eq!(fs::read(dir.join("README.txt")).unwrap(), b"README v2");
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round5_h1_required_native_install_id_and_binding_rejected_when_replaced_by_portable() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r5-h1");
        let zip_v1 = make_release_zip(b"R5_H1_NATIVE", b"README native");
        let zip_v2 = make_release_zip(b"R5_H1_UPDATE", b"README update");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let native_rec = read_and_validate_receipt(&dir).unwrap().unwrap();
        let orig_ntfs_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
        let (orig_exe_sha, _) =
            crate::manifest::sha256_hex_file(&dir.join(PRIMARY_EXE_NAME)).unwrap();

        // Replace `dir` with a portable folder (no `.wisp-install.json`).
        fs::remove_dir_all(&dir).unwrap();
        fs::create_dir_all(&dir).unwrap();
        let mut portable_pe = minimal_pe_x64_test_stub();
        portable_pe.extend_from_slice(b"PORTABLE_UNTOUCHED");
        fs::write(dir.join(PRIMARY_EXE_NAME), &portable_pe).unwrap();
        fs::write(dir.join("README.txt"), b"portable readme").unwrap();

        // Case A: `expected_install_id: Some(native_id)` MUST fail closed with OwnershipFailed!
        let mut req_id = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        req_id.expected_install_id = Some(native_rec.install_id.clone());
        let err_id = execute_zip_payload_transaction_in_env(
            &req_id,
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err(
            "required native install_id MUST be rejected when dir was replaced by portable",
        );
        assert_eq!(err_id.reason, ExitReason::OwnershipFailed);
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), portable_pe);

        // Case B: `expected_target_binding` (NTFS ID + kind + exe SHA) MUST also fail closed!
        let mut req_bind = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        req_bind.expected_install_id = Some(native_rec.install_id);
        req_bind.expected_target_binding = Some(crate::transaction::ExpectedTargetBinding {
            target_dir_ntfs_id: orig_ntfs_id,
            expected_kind: crate::transaction::ExpectedTargetKind::NativeInstalled,
            expected_exe_sha256: Some(orig_exe_sha),
        });
        let err_bind = execute_zip_payload_transaction_in_env(
            &req_bind,
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("mismatched ExpectedTargetBinding MUST fail closed");
        assert_eq!(err_bind.reason, ExitReason::OwnershipFailed);
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), portable_pe);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round5_h2_persistent_shortcut_failure_decoupled_from_startup_and_repair() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r5-h2");
        let zip_v1 = make_release_zip(b"R5_H2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R5_H2_V2", b"README v2");

        // Persistent shortcut failure during install: commit succeeds with warning, journal IS
        // cleaned up (NOT left behind), and a retryable `PendingShortcutsRecord` is queued!
        env.state.lock().unwrap().fail_sync_shortcuts = true;
        let rep1 = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: true,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("persistent shortcut failure must NOT block durable commit");
        assert!(
            !rep1.warnings.is_empty(),
            "shortcut failure must surface a clear warning"
        );
        assert!(
            !dir.join(TX_JOURNAL_FILENAME).exists(),
            "committed journal MUST be cleaned even when shortcut sync fails"
        );

        // Both startup cleanup AND `--repair` MUST succeed while shortcut sync still fails!
        assert_eq!(
            crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env).unwrap(),
            RecoveryOutcome::NothingToRecover
        );
        let rep2 = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.1",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: true,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("repair MUST succeed despite persistent shortcut failure");
        assert!(!rep2.warnings.is_empty());
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        assert!(!env.has_owned_desktop_shortcut(&dir));

        // Once shortcut sync recovers, bounded pending reconciliation creates shortcuts & removes record!
        env.state.lock().unwrap().fail_sync_shortcuts = false;
        let applied = crate::recovery::process_pending_shortcuts_bounded_in_env(
            &env,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert!(applied >= 1);
        assert!(env.has_owned_desktop_shortcut(&dir));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round5_m1_and_l1_reject_forged_evidence_combinations_and_exact_capped_read() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r5-m1-l1");
        fs::create_dir_all(&dir).unwrap();
        let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
        let tx_id = generate_tx_id();
        let started = crate::identity::now_utc_iso8601();

        let make_base_pair = |op: crate::transaction::TxOperation| {
            let loc = crate::transaction::TxLocator {
                schema_version: 3,
                tx_id: tx_id.clone(),
                operation: op,
                target_dir: dir.to_string_lossy().into_owned(),
                target_dir_ntfs_id: dir_id,
                expected_install_id: None,
                started_at_utc: started.clone(),
            };
            let ev = crate::recovery::TxEvidence {
                schema_version: 2,
                generation: 1,
                tx_id: tx_id.clone(),
                operation: op,
                phase: crate::transaction::TxPhase::Replacing,
                target_dir: loc.target_dir.clone(),
                target_dir_ntfs_id: dir_id,
                target_version: if op == crate::transaction::TxOperation::Uninstall {
                    None
                } else {
                    Some("0.1.0".into())
                },
                previous_version: None,
                expected_install_id: None,
                created_install_dir: false,
                is_legacy_inno_migration: false,
                pending_legacy_inno_cleanup: false,
                expected_legacy_inno_files: Vec::new(),
                post_commit_shortcuts: crate::transaction::PostCommitShortcuts::None,
                hkcu_snapshot: env.capture_hkcu_snapshot().unwrap(),
                hkcu_mutations: crate::registry::HkcuMutationPlan::default(),
                hkcu_mutated: false,
                planned_add_digests: Vec::new(),
                staged_digests: Vec::new(),
                backed_up_digests: Vec::new(),
                expected_uninstall_digests: Vec::new(),
                retired_exe: None,
                supersedes_quarantine_id: None,
                predecessor_cleanup_dirs: Vec::new(),
                predecessor_cleanup_digests: Vec::new(),
                committed_install_id: None,
                committed_receipt_sha256: None,
                rollback_completed: false,
                committed: false,
                started_at_utc: started.clone(),
            };
            (loc, ev)
        };

        let fake_ev_path = env
            .maintenance_root()
            .join("tx-evidence")
            .join(format!("{tx_id}.json"));

        // 1. generation == 0 rejected
        let (loc, mut ev) = make_base_pair(crate::transaction::TxOperation::Install);
        ev.generation = 0;
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path.clone(),
                &env,
            )
            .is_err()
        );

        // 2. RemoveOwned shortcut intent on Install rejected
        let (loc, mut ev) = make_base_pair(crate::transaction::TxOperation::Install);
        ev.post_commit_shortcuts = crate::transaction::PostCommitShortcuts::RemoveOwned;
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path.clone(),
                &env,
            )
            .is_err()
        );

        // 3. pending_legacy_inno_cleanup without is_legacy_inno_migration rejected
        let (loc, mut ev) = make_base_pair(crate::transaction::TxOperation::Install);
        ev.pending_legacy_inno_cleanup = true;
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path.clone(),
                &env,
            )
            .is_err()
        );

        // 4. Committed retired_exe without ntfs_id rejected
        let (loc, mut ev) = make_base_pair(crate::transaction::TxOperation::Uninstall);
        ev.phase = crate::transaction::TxPhase::Committed;
        ev.committed = true;
        ev.retired_exe = Some(crate::transaction::RetiredExeRecord {
            name: PRIMARY_EXE_NAME.into(),
            retired_path: env.maintenance_root().join("retired").join("x.exe"),
            sha256: "a".repeat(64),
            size_bytes: 128,
            ntfs_id: None,
            parent_identity: None,
        });
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path,
                &env,
            )
            .is_err()
        );

        // 5. L1 exact capped read: accepts `cap` bytes, rejects `cap + 1` bytes cleanly.
        let sample_path = base.join("exact-cap.bin");
        fs::write(&sample_path, vec![0xAB_u8; 256]).unwrap();
        let exact = crate::paths::PinnedReadFileGuard::open_verified(&sample_path)
            .unwrap()
            .read_all_capped(256)
            .expect("exact cap bytes must succeed");
        assert_eq!(exact.len(), 256);
        let over = crate::paths::PinnedReadFileGuard::open_verified(&sample_path)
            .unwrap()
            .read_all_capped(255)
            .expect_err("cap + 1 bytes must fail cleanly");
        assert!(
            over.message.contains("maximum allowed read cap"),
            "unexpected cap error: {}",
            over.message
        );

        // 6. H5: Owner rejection preserved in production: `C:\Windows\win.ini` is readable by both
        //    standard and elevated accounts but owned by SYSTEM/TrustedInstaller (NEVER current user),
        //    so `read_private_file_verified` hits the exact owner-SID rejection on all tokens, and
        //    `verify_and_harden_private_acl` also rejects `C:\Windows\System32` fail-closed!
        let foreign_dir_err = crate::paths::verify_and_harden_private_acl(
            std::path::Path::new(r"C:\Windows\System32"),
            true,
        )
        .expect_err("non-user-owned directory MUST be rejected fail-closed");
        assert_eq!(foreign_dir_err.reason, ExitReason::OwnershipFailed);

        let foreign_file_err = crate::paths::read_private_file_verified(
            std::path::Path::new(r"C:\Windows\win.ini"),
            64 * 1024,
        )
        .expect_err("SYSTEM-owned file MUST be rejected by private owner check");
        assert_eq!(foreign_file_err.reason, ExitReason::OwnershipFailed);
        assert!(
            foreign_file_err
                .message
                .contains("not owned by the current Windows user"),
            "unexpected error: {foreign_file_err}"
        );

        let upd = env.updates_root();
        crate::paths::create_private_dir(&upd, false).unwrap();
        let _held_reg = crate::paths::TxRegistryLock::acquire_with_timeout(
            &upd,
            std::time::Duration::from_secs(1),
        )
        .expect("hold TxRegistryLock to simulate contention");
        cleanup_staging_lifecycle_in_env(None, &env);
        drop(_held_reg);
        let log_contents =
            fs::read_to_string(env.logs_root().join("update.log")).unwrap_or_default();
        assert!(
            log_contents.contains("prune_skipped"),
            "skipped staging cleanup MUST log `prune_skipped` diagnostic; got: {log_contents}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round6_b1_incomplete_repair_rollback_preserves_active_locator_for_recovery() {
        use std::os::windows::fs::OpenOptionsExt;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r6-b1");
        let zip_v1 = make_release_zip(b"R6_B1_V1_ORIG", b"README v1");
        let zip_v2 = make_release_zip(b"R6_B1_V2_NEW", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();

        // Seed a damaged locator, then run `--repair` with an integration fault while locking the
        // new backup file exclusively at 78% progress -> triggers `IncompleteRollback`!
        let corrupt_bytes = b"{corrupt-r6-b1";
        fs::write(dir.join(TX_JOURNAL_FILENAME), corrupt_bytes).unwrap();

        let repair_tx = generate_tx_id();
        let mut req = base_req(
            dir.clone(),
            "0.2.0",
            TransactionMode::Setup {
                autostart: false,
                desktop_shortcut: false,
                repair: true,
            },
        );
        req.tx_id = repair_tx.clone();
        let held_lock: std::sync::Mutex<Option<fs::File>> = std::sync::Mutex::new(None);
        let bak_exe = dir
            .join(format!(".wisp-bak-{repair_tx}"))
            .join(PRIMARY_EXE_NAME);

        let err = execute_zip_payload_transaction_in_env(
            &req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                fail_during_integrate: true,
                ..Default::default()
            },
            |p| {
                if p.percent == 78 && bak_exe.is_file() {
                    let f = fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .share_mode(0)
                        .open(&bak_exe)
                        .expect("lock new backup exe exclusively");
                    *held_lock.lock().unwrap() = Some(f);
                }
            },
        )
        .expect_err("locked backup during integration rollback MUST fail with IncompleteRollback");
        assert_eq!(err.rollback, RollbackDisposition::IncompleteRollback);

        // Active locator MUST still be the valid schema-v3 locator for `repair_tx` (NOT overwritten
        // by old corrupt bytes!).
        let loc_raw = fs::read(dir.join(TX_JOURNAL_FILENAME)).unwrap();
        assert_ne!(
            loc_raw, corrupt_bytes,
            "IncompleteRollback MUST NOT restore old corrupt locator over the active transaction!"
        );
        let parsed_loc: crate::transaction::TxLocator = serde_json::from_slice(&loc_raw).unwrap();
        assert_eq!(parsed_loc.tx_id, repair_tx);

        // Release the backup lock -> recovery cleanly rolls back `repair_tx` to original v1 bytes
        // AND preserves `active-<dir_key>.json` (Round-8 B1) so normal startup remains blocked
        // until a follow-up `--repair` completes!
        drop(held_lock.lock().unwrap().take());
        let rec_err = recover_interrupted_transaction_in_env(&dir, &env).expect_err(
            "rolling back interrupted --repair must still keep predecessor recovery required",
        );
        assert_eq!(rec_err.reason, ExitReason::RecoveryRequired);
        assert_eq!(rec_err.rollback, RollbackDisposition::RolledBack);
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        assert!(crate::recovery::probe_has_tx_journal_in_env(&dir, &env).unwrap());

        // Follow-up `--repair` completes cleanly and clears the active quarantine marker!
        let healed = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("follow-up --repair after unlocked rollback must heal cleanly");
        assert_eq!(healed.version, "0.2.0");
        assert!(!crate::recovery::probe_has_tx_journal_in_env(&dir, &env).unwrap());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round6_b2_preserves_user_added_optional_file_uncorroborated_bak_and_unmarked_cache_dirs() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r6-b2");
        let zip_v1 = make_release_zip(b"R6_B2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R6_B2_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        // Part A: User-added optional file absent from both old receipt & incoming ZIP survives update!
        let user_notices = dir.join("THIRD_PARTY_NOTICES.txt");
        fs::write(&user_notices, b"USER_ADDED_OPTIONAL_NOTICES").unwrap();
        let rep = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("update with user-added optional file must succeed while preserving file");
        assert_eq!(
            fs::read(&user_notices).unwrap(),
            b"USER_ADDED_OPTIONAL_NOTICES",
            "user-added THIRD_PARTY_NOTICES.txt MUST NOT be deleted during update"
        );
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("THIRD_PARTY_NOTICES.txt"))
        );
        fs::remove_file(&user_notices).unwrap();

        // Part B: Partial locator containing ONLY tx_id + actual target_dir_ntfs_id + uncorroborated
        // `.wisp-bak-<tx>` containing an unrelated sentinel (NO private OwnedTempDirRecord!) ->
        // `--repair` MUST fail with OwnershipFailed and preserve the sentinel!
        let fake_tx = generate_tx_id();
        let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
        let fake_bak = dir.join(format!(".wisp-bak-{fake_tx}"));
        fs::create_dir_all(&fake_bak).unwrap();
        let sentinel = fake_bak.join("unrelated-sentinel.txt");
        fs::write(&sentinel, b"KEEP_THIS_SENTINEL").unwrap();
        let partial_loc = serde_json::json!({
            "tx_id": fake_tx,
            "target_dir_ntfs_id": dir_id,
        });
        fs::write(
            dir.join(TX_JOURNAL_FILENAME),
            serde_json::to_vec(&partial_loc).unwrap(),
        )
        .unwrap();

        let err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err(
            "repair MUST reject uncorroborated .wisp-bak-<tx> without private OwnedTempDirRecord",
        );
        assert_eq!(err.reason, ExitReason::OwnershipFailed);
        assert_eq!(fs::read(&sentinel).unwrap(), b"KEEP_THIS_SENTINEL");

        // Part C: Unmarked `tx-<hex>` and legacy `v0.1.9` containing unrelated user files inside
        // `updates_root` MUST survive `cleanup_owned_updates_entries_in_env` (min_age = ZERO)!
        let upd = env.updates_root();
        crate::paths::create_private_dir(&upd, false).unwrap();
        let unmarked_tx = upd.join(format!("tx-{}", generate_tx_id()));
        let legacy_ver = upd.join("v0.1.9");
        fs::create_dir_all(&unmarked_tx).unwrap();
        fs::create_dir_all(&legacy_ver).unwrap();
        fs::write(unmarked_tx.join("user-notes.txt"), b"DO_NOT_DELETE_TX").unwrap();
        fs::write(legacy_ver.join("user-backup.txt"), b"DO_NOT_DELETE_LEGACY").unwrap();

        crate::recovery::cleanup_owned_updates_entries_in_env(None, &env);
        assert_eq!(
            fs::read(unmarked_tx.join("user-notes.txt")).unwrap(),
            b"DO_NOT_DELETE_TX"
        );
        assert_eq!(
            fs::read(legacy_ver.join("user-backup.txt")).unwrap(),
            b"DO_NOT_DELETE_LEGACY"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round6_b3_shared_receipt_size_cap_and_large_hkcu_evidence_crash_recovery() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r6-b3");
        let zip_v1 = make_release_zip(b"R6_B3_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R6_B3_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        let receipt_path = dir.join(INSTALL_RECEIPT_FILENAME);
        let orig_receipt_bytes = fs::read(&receipt_path).unwrap();
        let cap = crate::receipt::MAX_RECEIPT_BYTES as usize;
        assert!(orig_receipt_bytes.len() < cap - 16);

        // Cap - 1 and exact cap MUST both be accepted identically by live and bounded readers!
        for target_len in [cap - 1, cap] {
            let mut padded = orig_receipt_bytes.clone();
            padded.resize(target_len, b' ');
            fs::write(&receipt_path, &padded).unwrap();
            assert!(crate::receipt::read_receipt_bytes_bounded(&receipt_path).is_ok());
            assert!(read_and_validate_receipt(&dir).unwrap().is_some());
        }

        // Cap + 1 AND 135,000 bytes MUST be rejected identically BEFORE any file mutation!
        for over_len in [cap + 1, 135_000] {
            let mut over = orig_receipt_bytes.clone();
            over.resize(over_len, b' ');
            fs::write(&receipt_path, &over).unwrap();
            assert!(crate::receipt::read_receipt_bytes_bounded(&receipt_path).is_err());
            assert!(read_and_validate_receipt(&dir).is_err());
        }
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
        let err_over = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("135,000-byte receipt MUST be rejected at preflight before mutating files");
        assert_eq!(err_over.reason, ExitReason::RecoveryRequired);
        assert_eq!(
            fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(),
            orig_exe,
            "oversized receipt MUST NOT strand replacement files"
        );

        // Restore normal receipt and test large HKCU values (two 29,000-char / 58,002-byte strings)
        // across simulated post-HKCU crash + recovery (`B3`)!
        fs::write(&receipt_path, &orig_receipt_bytes).unwrap();
        let big_str_a: String = "A".repeat(29_000);
        let big_str_b: String = "B".repeat(29_000);
        {
            let mut st = env.state.lock().unwrap();
            st.hkcu.uninstall_present = true;
            st.hkcu.uninstall_display_version = Some(big_str_a.clone());
            st.hkcu.uninstall_values_raw.push((
                "HelpLink".into(),
                Some(crate::registry::RegRawValue::from_sz(&big_str_a)),
            ));
            st.hkcu.uninstall_values_raw.push((
                "DisplayName".into(),
                Some(crate::registry::RegRawValue::from_sz(&big_str_b)),
            ));
        }

        let crash_err = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_after_hkcu_before_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("simulated crash after large HKCU registration");
        assert_eq!(crash_err.reason, ExitReason::RecoveryRequired);

        // Recovery MUST read back the large compact-base64 evidence cleanly and restore values!
        let rec = recover_interrupted_transaction_in_env(&dir, &env)
            .expect("recovery MUST accept large HKCU evidence within reader cap");
        assert!(matches!(
            rec,
            RecoveryOutcome::RolledBack {
                hkcu_restored: true,
                ..
            }
        ));
        let st_after = env.snapshot_state();
        assert_eq!(
            st_after.hkcu.uninstall_display_version.as_deref(),
            Some(big_str_a.as_str())
        );
        assert!(st_after.hkcu.uninstall_values_raw.iter().any(|(k, v)| {
            k == "HelpLink" && *v == Some(crate::registry::RegRawValue::from_sz(&big_str_a))
        }));
        assert!(st_after.hkcu.uninstall_values_raw.iter().any(|(k, v)| {
            k == "DisplayName" && *v == Some(crate::registry::RegRawValue::from_sz(&big_str_b))
        }));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round6_h1_and_payload_integrity_reject_concurrent_exe_and_staged_mutations() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r6-h1-integrity");
        let zip_v1 = make_release_zip(b"R6_H1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R6_H1_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let rec1 = read_and_validate_receipt(&dir).unwrap().unwrap();
        let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
        let (exe_v1_sha, _) =
            crate::manifest::sha256_hex_file(&dir.join(PRIMARY_EXE_NAME)).unwrap();

        // Case A: Mutate `wisp.exe` at 32% progress (after initial preflight check!) -> MUST reject
        // with OwnershipFailed and MUST NOT silently overwrite the concurrent modification!
        let mut concurrent_exe = minimal_pe_x64_test_stub();
        concurrent_exe.extend_from_slice(b"CONCURRENT_USER_EDIT");
        let mut req_a = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        req_a.expected_install_id = Some(rec1.install_id.clone());
        req_a.expected_target_binding = Some(crate::transaction::ExpectedTargetBinding {
            target_dir_ntfs_id: dir_id,
            expected_kind: crate::transaction::ExpectedTargetKind::NativeInstalled,
            expected_exe_sha256: Some(exe_v1_sha),
        });
        let err_a = execute_zip_payload_transaction_in_env(
            &req_a,
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                if p.percent == 32 {
                    fs::write(dir.join(PRIMARY_EXE_NAME), &concurrent_exe).unwrap();
                }
            },
        )
        .expect_err("concurrent change to wisp.exe at 32% MUST be rejected");
        assert_eq!(err_a.reason, ExitReason::OwnershipFailed);
        assert_eq!(
            fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(),
            concurrent_exe,
            "concurrently modified wisp.exe MUST NOT be overwritten"
        );

        // Case B: Mutate staged `README.txt` at 58% progress (between staging and move!) ->
        // MUST reject with PayloadIntegrity, roll back cleanly, and never commit tampered bytes!
        let tx_b = generate_tx_id();
        let mut req_b = base_req(
            dir.clone(),
            "0.2.0",
            TransactionMode::Setup {
                autostart: false,
                desktop_shortcut: false,
                repair: true,
            },
        );
        req_b.tx_id = tx_b.clone();
        let staged_readme = dir.join(format!(".wisp-stage-{tx_b}")).join("README.txt");
        let err_b = execute_zip_payload_transaction_in_env(
            &req_b,
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                if p.percent == 58 && staged_readme.is_file() {
                    fs::write(&staged_readme, b"TAMPERED_STAGED_README").unwrap();
                }
            },
        )
        .expect_err("tampered staged README.txt at 58% MUST be rejected before commit");
        assert_eq!(err_b.reason, ExitReason::PayloadIntegrity);
        assert_eq!(err_b.rollback, RollbackDisposition::RolledBack);
        assert_ne!(
            fs::read(dir.join("README.txt")).unwrap(),
            b"TAMPERED_STAGED_README"
        );

        // Case C: Clean repair commits and EVERY on-disk file matches InstallReceipt.files 100%!
        let ok_rep = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let final_rec = read_and_validate_receipt(&dir).unwrap().unwrap();
        assert_eq!(final_rec.files.len(), ok_rep.committed_files.len());
        for f in &final_rec.files {
            let (disk_sha, disk_sz) = crate::manifest::sha256_hex_file(&dir.join(&f.name)).unwrap();
            assert_eq!(disk_sha, f.sha256);
            assert_eq!(disk_sz, f.size_bytes);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round6_m1_h2_m4_phase_schema_shortcut_identity_and_wide_dir_cleanup() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r6-m1-h2-m4");
        fs::create_dir_all(&dir).unwrap();
        let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
        let tx_id = generate_tx_id();
        let started = crate::identity::now_utc_iso8601();
        let fake_ev_path = env
            .maintenance_root()
            .join("tx-evidence")
            .join(format!("{tx_id}.json"));

        let mk = |op: crate::transaction::TxOperation, phase: crate::transaction::TxPhase| {
            let loc = crate::transaction::TxLocator {
                schema_version: 3,
                tx_id: tx_id.clone(),
                operation: op,
                target_dir: dir.to_string_lossy().into_owned(),
                target_dir_ntfs_id: dir_id,
                expected_install_id: None,
                started_at_utc: started.clone(),
            };
            let ev = crate::recovery::TxEvidence {
                schema_version: 2,
                generation: 1,
                tx_id: tx_id.clone(),
                operation: op,
                phase,
                target_dir: loc.target_dir.clone(),
                target_dir_ntfs_id: dir_id,
                target_version: if op == crate::transaction::TxOperation::Uninstall {
                    None
                } else {
                    Some("0.1.0".into())
                },
                previous_version: None,
                expected_install_id: None,
                created_install_dir: false,
                is_legacy_inno_migration: false,
                pending_legacy_inno_cleanup: false,
                expected_legacy_inno_files: Vec::new(),
                post_commit_shortcuts: crate::transaction::PostCommitShortcuts::None,
                hkcu_snapshot: env.capture_hkcu_snapshot().unwrap(),
                hkcu_mutations: crate::registry::HkcuMutationPlan::default(),
                hkcu_mutated: false,
                planned_add_digests: Vec::new(),
                staged_digests: Vec::new(),
                backed_up_digests: Vec::new(),
                expected_uninstall_digests: Vec::new(),
                retired_exe: None,
                supersedes_quarantine_id: None,
                predecessor_cleanup_dirs: Vec::new(),
                predecessor_cleanup_digests: Vec::new(),
                committed_install_id: None,
                committed_receipt_sha256: None,
                rollback_completed: false,
                committed: phase == crate::transaction::TxPhase::Committed,
                started_at_utc: started.clone(),
            };
            (loc, ev)
        };

        // 1. M1: Preparing phase carrying backups or HKCU changes -> REJECTED!
        let (loc, mut ev) = mk(
            crate::transaction::TxOperation::Install,
            crate::transaction::TxPhase::Preparing,
        );
        ev.backed_up_digests
            .push(crate::transaction::BackedUpFileRecord {
                name: "README.txt".into(),
                sha256: "a".repeat(64),
                size_bytes: 10,
            });
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path.clone(),
                &env,
            )
            .is_err()
        );

        // 2. M1: Unrecognized HKCU subkey in HkcuMutationPlan -> REJECTED!
        let (loc, mut ev) = mk(
            crate::transaction::TxOperation::Install,
            crate::transaction::TxPhase::Integrating,
        );
        ev.hkcu_mutated = true;
        ev.hkcu_mutations.recorded = true;
        ev.hkcu_mutations
            .value_mutations
            .push(crate::registry::HkcuValueMutation {
                subkey: r"Software\Evil\Unowned".into(),
                value_name: "Malicious".into(),
                old_value: None,
                expected_new_value: Some(crate::registry::RegRawValue::from_sz("bad")),
            });
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path.clone(),
                &env,
            )
            .is_err()
        );

        // 3. M1: Committed native Repair missing SyncInstall shortcut obligation -> REJECTED!
        let (loc, ev) = mk(
            crate::transaction::TxOperation::Repair,
            crate::transaction::TxPhase::Committed,
        );
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path,
                &env,
            )
            .is_err()
        );

        // 4. H2: Stale queued shortcut record MUST NOT apply after dir is replaced by a different install!
        let zip_v1 = make_release_zip(b"R6_H2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R6_H2_V2", b"README v2");
        env.state.lock().unwrap().fail_sync_shortcuts = true;
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: true,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        // Now delete `dir` and reinstall a brand-new installation (new NTFS dir ID + new install_id)
        // with `desktop_shortcut: false` while the old pending record is still sitting on disk!
        fs::remove_dir_all(&dir).unwrap();
        env.state.lock().unwrap().fail_sync_shortcuts = false;
        let dir2 = base.join("InstallDir2");
        // Keep the old pending record by manually re-installing into `dir` after removing dir:
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir2.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        // Move install #2 onto `dir`'s path (different NTFS ID + different install_id) without
        // clearing install #1's stale pending record:
        fs::rename(&dir2, &dir).unwrap();
        let mut r2 = read_and_validate_receipt(&dir).ok().flatten();
        if r2.is_none() {
            // Update install_dir in receipt so it matches `dir` with install #2's distinct install_id
            let raw = fs::read_to_string(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap();
            let updated = raw.replace(
                &dir2.to_string_lossy().replace('\\', "\\\\"),
                &dir.to_string_lossy().replace('\\', "\\\\"),
            );
            fs::write(dir.join(INSTALL_RECEIPT_FILENAME), updated).unwrap();
            r2 = read_and_validate_receipt(&dir).unwrap();
        }
        assert!(r2.is_some());
        let reconciled = crate::recovery::process_pending_shortcuts_bounded_in_env(
            &env,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert_eq!(
            reconciled, 0,
            "stale pending shortcut record from replaced install MUST NOT apply to new install"
        );
        assert!(
            !env.has_owned_desktop_shortcut(&dir),
            "new install (desktop_shortcut=false) MUST NOT receive stale desktop shortcut"
        );

        // 5. M4: `remove_dir_bounded` MUST make guaranteed deletion progress across 260 empty child
        //    directories (completing in 2 passes instead of stalling at 0 deletions)!
        let wide_root = base.join("wide-260-empty");
        fs::create_dir_all(&wide_root).unwrap();
        for i in 0..260 {
            fs::create_dir(wide_root.join(format!("child-{i:03}"))).unwrap();
        }
        let pass1 = crate::recovery::remove_dir_bounded(
            &wide_root,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
            256,
        )
        .unwrap();
        assert!(!pass1, "260 entries should exceed 256 cap in pass 1");
        let remaining_after_p1 = fs::read_dir(&wide_root).unwrap().count();
        assert!(
            remaining_after_p1 < 10,
            "pass 1 MUST make real deletion progress (expected <10 left, got {remaining_after_p1})"
        );
        let pass2 = crate::recovery::remove_dir_bounded(
            &wide_root,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
            256,
        )
        .unwrap();
        assert!(
            pass2,
            "pass 2 MUST finish removing all remaining child dirs and root"
        );
        assert!(!wide_root.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round7_b1_interrupted_repair_at_18_percent_remains_discoverable_by_startup_and_recovery() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r7-b1-18pct");
        let zip_v1 = make_release_zip(b"R7_B1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R7_B1_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        // Simulate mixed versions + corrupt locator left by an interrupted update.
        let mut fake_v2_exe = minimal_pe_x64_test_stub();
        fake_v2_exe.extend_from_slice(b"R7_B1_MIXED_V2");
        fs::write(dir.join(PRIMARY_EXE_NAME), &fake_v2_exe).unwrap();
        fs::write(dir.join(TX_JOURNAL_FILENAME), b"{corrupt-locator").unwrap();

        // Simulate an abrupt kill/crash right at the 18% repair callback (AFTER corrupt locator
        // was quarantined and unlinked, BEFORE replacement locator was written at 32%)!
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.2.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |p| {
                    if p.percent == 18 {
                        panic!("simulated hard crash at 18% repair callback");
                    }
                },
            );
        }));
        assert!(panic_res.is_err(), "expected simulated crash panic at 18%");
        assert!(
            !dir.join(TX_JOURNAL_FILENAME).exists(),
            "corrupt locator was unlinked before 18%"
        );

        // Startup probe, startup cleanup, AND recovery MUST all discover the interrupted repair
        // via the durable active quarantine marker (NEVER returning Ok(NothingToRecover)!)!
        assert!(
            crate::recovery::probe_has_tx_journal_in_env(&dir, &env).unwrap(),
            "startup probe MUST detect outstanding repair quarantine marker"
        );
        let startup_err = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
            .expect_err("startup cleanup MUST refuse mixed-version state after interrupted repair");
        assert_eq!(startup_err.reason, ExitReason::RecoveryRequired);

        let rec_err = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("recovery MUST NOT return NothingToRecover after interrupted repair");
        assert_eq!(rec_err.reason, ExitReason::RecoveryRequired);

        // Re-running `--repair` to completion MUST heal the installation and clear the marker!
        let ok = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("follow-up --repair MUST heal interrupted quarantine cleanly");
        assert_eq!(ok.version, "0.2.0");
        assert!(
            !crate::recovery::probe_has_tx_journal_in_env(&dir, &env).unwrap(),
            "active quarantine marker MUST be cleared after repair commits"
        );
        assert_eq!(
            recover_interrupted_transaction_in_env(&dir, &env).unwrap(),
            RecoveryOutcome::NothingToRecover
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round7_b2_late_receipt_mutation_at_78_percent_rolls_back_cleanly() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r7-b2-78pct");
        let zip_v1 = make_release_zip(b"R7_B2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R7_B2_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
        let orig_readme = fs::read(dir.join("README.txt")).unwrap();
        let orig_receipt_bytes = fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap();
        let orig_receipt = read_and_validate_receipt(&dir).unwrap().unwrap();

        // Case A: Replace live `.wisp-install.json` at 78% with a DIFFERENT valid `install_id`!
        let mut swapped_receipt = orig_receipt.clone();
        swapped_receipt.install_id = "deadbeefdeadbeefdeadbeef".into();
        let swapped_bytes = serde_json::to_vec_pretty(&swapped_receipt).unwrap();
        let err_a = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                if p.percent == 78 {
                    fs::write(dir.join(INSTALL_RECEIPT_FILENAME), &swapped_bytes).unwrap();
                }
            },
        )
        .expect_err("swapping receipt install_id at 78% MUST fail and roll back cleanly");
        assert_eq!(err_a.reason, ExitReason::OwnershipFailed);
        assert_eq!(err_a.rollback, RollbackDisposition::RolledBack);
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        assert_eq!(fs::read(dir.join("README.txt")).unwrap(), orig_readme);
        assert_eq!(
            fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap(),
            orig_receipt_bytes
        );
        assert_eq!(
            recover_interrupted_transaction_in_env(&dir, &env).unwrap(),
            RecoveryOutcome::NothingToRecover
        );

        // Case B: Overwrite live `.wisp-install.json` at 78% with an oversized 135,000-byte receipt!
        let mut oversized_raw = orig_receipt_bytes.clone();
        oversized_raw.extend(std::iter::repeat_n(b' ', 135_000));
        let err_b = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                if p.percent == 78 {
                    fs::write(dir.join(INSTALL_RECEIPT_FILENAME), &oversized_raw).unwrap();
                }
            },
        )
        .expect_err("oversized 135KB receipt at 78% MUST fail and roll back cleanly");
        assert_eq!(err_b.reason, ExitReason::OwnershipFailed);
        assert_eq!(err_b.rollback, RollbackDisposition::RolledBack);
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        assert_eq!(fs::read(dir.join("README.txt")).unwrap(), orig_readme);
        assert_eq!(
            fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap(),
            orig_receipt_bytes
        );
        assert_eq!(
            recover_interrupted_transaction_in_env(&dir, &env).unwrap(),
            RecoveryOutcome::NothingToRecover
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round7_b3_ownership_guards_preserve_user_optional_files_and_temp_dir_extras() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r7-b3-ownership");
        let zip_v1 = make_release_zip(b"R7_B3_V1", b"README v1");

        // Build v2 ZIP that INCLUDES optional `THIRD_PARTY_NOTICES.txt`.
        let mut pe_v2 = minimal_pe_x64_test_stub();
        pe_v2.extend_from_slice(b"R7_B3_V2");
        let mut maint_v2 = minimal_pe_x64_test_stub();
        maint_v2.extend_from_slice(b"maintR7_B3_V2");
        let zip_v2_with_notices = build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe_v2),
            (MAINTENANCE_EXE_NAME, &maint_v2),
            ("README.txt", b"README v2"),
            ("LICENSE", b"Copyright (c) 2026 Wisp. All rights reserved."),
            ("run-encoder-check.bat", b"@echo off\r\n"),
            ("THIRD_PARTY_NOTICES.txt", b"OFFICIAL_NOTICES_V2"),
        ]);

        // Install v1 (does NOT include `THIRD_PARTY_NOTICES.txt`).
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();

        // Case A: User creates `THIRD_PARTY_NOTICES.txt` (absent from v1 receipt).
        // Incoming v2 optional file MUST refuse to overwrite it and roll back cleanly!
        let notices_path = dir.join("THIRD_PARTY_NOTICES.txt");
        fs::write(&notices_path, b"USER_CUSTOM_NOTES").unwrap();
        let err_a = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2_with_notices,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err(
            "incoming optional file MUST NOT overwrite user-created file absent from receipt",
        );
        assert_eq!(err_a.reason, ExitReason::OwnershipFailed);
        assert_eq!(err_a.rollback, RollbackDisposition::RolledBack);
        assert_eq!(fs::read(&notices_path).unwrap(), b"USER_CUSTOM_NOTES");
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        fs::remove_file(&notices_path).unwrap();

        // Case B: Unrelated user text files placed inside active `.wisp-stage-<tx>` and
        // `.wisp-bak-<tx>` directories during update MUST survive finalization!
        let req_b = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        let stage_extra = dir
            .join(format!(".wisp-stage-{}", req_b.tx_id))
            .join("user-stage-note.txt");
        let bak_extra = dir
            .join(format!(".wisp-bak-{}", req_b.tx_id))
            .join("user-bak-note.txt");
        let rep_b = execute_zip_payload_transaction_in_env(
            &req_b,
            &zip_v2_with_notices,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                if p.percent == 58 {
                    fs::write(&stage_extra, b"KEEP_STAGE_NOTE").unwrap();
                    fs::write(&bak_extra, b"KEEP_BAK_NOTE").unwrap();
                }
            },
        )
        .expect("update with extra user notes in temp dirs should commit while preserving notes");
        assert_eq!(fs::read(&stage_extra).unwrap(), b"KEEP_STAGE_NOTE");
        assert_eq!(fs::read(&bak_extra).unwrap(), b"KEEP_BAK_NOTE");
        assert!(
            rep_b
                .warnings
                .iter()
                .any(|w| w.contains("user-stage-note.txt"))
                && rep_b
                    .warnings
                    .iter()
                    .any(|w| w.contains("user-bak-note.txt")),
            "finalization warnings must report preserved extra temp-dir files: {:?}",
            rep_b.warnings
        );
        // Clean our test notes before running uninstall Case C.
        fs::remove_file(&stage_extra).unwrap();
        fs::remove_dir(stage_extra.parent().unwrap()).unwrap();
        fs::remove_file(&bak_extra).unwrap();
        fs::remove_dir(bak_extra.parent().unwrap()).unwrap();

        // Case C: Locally modified optional file (`run-encoder-check.bat`) MUST survive uninstall!
        let bat_path = dir.join("run-encoder-check.bat");
        fs::write(&bat_path, b"echo USER_LOCAL_CUSTOMIZATION\r\n").unwrap();
        let uninst_rep = execute_uninstall_transaction_in_env(
            &UninstallRequest {
                tx_id: generate_tx_id(),
                target_dir: dir.clone(),
                expected_install_id: None,
                expected_target_binding: None,
                silent: false,
                exempt_parent: None,
                remove_updates_cache: false,
            },
            &env,
        )
        .expect("uninstall must succeed while preserving locally modified optional file");
        assert!(!dir.join(PRIMARY_EXE_NAME).exists());
        assert!(!dir.join(INSTALL_RECEIPT_FILENAME).exists());
        assert_eq!(
            fs::read(&bat_path).unwrap(),
            b"echo USER_LOCAL_CUSTOMIZATION\r\n",
            "locally modified run-encoder-check.bat MUST NOT be deleted by uninstall"
        );
        assert!(
            uninst_rep
                .warnings
                .iter()
                .any(|w| w.contains("run-encoder-check.bat")),
            "uninstall warnings must mention preserved run-encoder-check.bat: {:?}",
            uninst_rep.warnings
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round7_high1_installed_file_pins_block_mutation_through_commit() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r7-high1-pins");
        let zip_v1 = make_release_zip(b"R7_H1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R7_H1_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        // 1. Deterministically verify `README.txt` is actively pinned (`FILE_SHARE_READ` only)
        //    at 78% right before commit so concurrent writes fail with ERROR_SHARING_VIOLATION (32)!
        let readme_path = dir.join("README.txt");
        let mut saw_sharing_violation = false;
        execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                if p.percent == 78 {
                    let open_err = fs::OpenOptions::new()
                        .write(true)
                        .open(&readme_path)
                        .expect_err(
                            "pinned installed README.txt MUST reject write opens before commit",
                        );
                    assert_eq!(open_err.raw_os_error(), Some(32));
                    saw_sharing_violation = true;
                }
            },
        )
        .unwrap();
        assert!(saw_sharing_violation);

        // 2. Race a writer thread aggressively hammering `README.txt` across the exact Phase 5 ->
        //    Phase 6 commit window (`78%..92%`, where Round-6 previously dropped `installed_pins`
        //    early and allowed 5/8 stale commits!) for 8 iterations: `installed_pins` MUST actively
        //    block EVERY write attempt through durable commit (`blocked_attempts > 0`), and 8/8
        //    runs MUST commit with on-disk `README.txt` matching `InstallReceipt.files` 100%!
        for iter in 0..8u32 {
            let target_ver = format!("0.3.{iter}");
            let readme_bytes = format!("README v0.3.{iter}").into_bytes();
            let zip_n = make_release_zip(target_ver.as_bytes(), &readme_bytes);
            let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let blocked_attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let armed_bg = std::sync::Arc::clone(&armed);
            let stop_bg = std::sync::Arc::clone(&stop);
            let blocked_bg = std::sync::Arc::clone(&blocked_attempts);
            let bg_readme = readme_path.clone();
            let racer = std::thread::spawn(move || {
                while !stop_bg.load(std::sync::atomic::Ordering::Acquire) {
                    if armed_bg.load(std::sync::atomic::Ordering::Acquire) {
                        match fs::OpenOptions::new().write(true).open(&bg_readme) {
                            Ok(mut f) => {
                                use std::io::Write as _;
                                let _ = f.write_all(b"MUTATED_DURING_COMMIT_WINDOW");
                            }
                            Err(_) => {
                                blocked_bg.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                    std::thread::yield_now();
                }
            });

            let res = execute_zip_payload_transaction_in_env(
                &base_req(dir.clone(), &target_ver, TransactionMode::InPlaceUpdate),
                &zip_n,
                &env,
                TransactionFaultHooks::default(),
                |p| {
                    if p.percent == 78 {
                        // Installed-file read pins are held across Phase 5 + Phase 6 commit!
                        armed.store(true, std::sync::atomic::Ordering::Release);
                    } else if p.percent == 92 {
                        // Commit has already landed; stop racer before post-commit window.
                        stop.store(true, std::sync::atomic::Ordering::Release);
                    }
                },
            );
            stop.store(true, std::sync::atomic::Ordering::Release);
            racer.join().unwrap();

            assert!(
                res.is_ok(),
                "iteration {iter} should commit cleanly while pins block commit-window racer: {res:?}"
            );
            assert!(
                blocked_attempts.load(std::sync::atomic::Ordering::Relaxed) > 0,
                "iteration {iter} racer must have actually attempted writes blocked by installed_pins"
            );
            let rec = read_and_validate_receipt(&dir).unwrap().unwrap();
            let rec_readme = rec
                .files
                .iter()
                .find(|f| f.name == "README.txt")
                .expect("receipt must include README.txt");
            let (disk_sha, disk_sz) = crate::manifest::sha256_hex_file(&readme_path).unwrap();
            assert_eq!(
                disk_sha, rec_readme.sha256,
                "iteration {iter}: on-disk README.txt MUST match committed receipt digest"
            );
            assert_eq!(disk_sz, rec_readme.size_bytes);
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round7_high2_and_high3_v2_migration_legacy_hkcu_plan_and_strict_v3_validator() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r7-high2-high3");
        let zip_v1 = make_release_zip(b"R7_H2_V1", b"README v1");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let r1 = read_and_validate_receipt(&dir).unwrap().unwrap();
        let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();

        // 1. High #2a: Legacy schema-v2 Uninstall evidence in `TxPhase::Replacing` with
        //    `hkcu_mutated: true`, `RemoveOwned`, and populated legacy `HkcuMutationPlan`
        //    deserialized WITHOUT `"recorded"` field (`recorded: false`) MUST recover cleanly
        //    AND preserve an intervening edit to `run_wisp` instead of broad-restoring snapshot!
        let mut legacy_plan = env.plan_owned_hkcu_removal(&dir).unwrap();
        let orig_snap = env.capture_hkcu_snapshot().unwrap();
        env.apply_hkcu_removal_plan(&dir, &legacy_plan).unwrap();
        // Simulate an intervening third-party edit to `run_wisp` AFTER uninstall removed it!
        env.state.lock().unwrap().hkcu.run_wisp = Some(r#""C:\OtherApp\other.exe""#.into());
        // Strip `"recorded"` by round-tripping through legacy JSON without the field.
        let mut legacy_plan_json = serde_json::to_value(&legacy_plan).unwrap();
        legacy_plan_json.as_object_mut().unwrap().remove("recorded");
        legacy_plan = serde_json::from_value(legacy_plan_json).unwrap();
        assert!(!legacy_plan.recorded);
        assert!(legacy_plan.has_authoritative_plan());

        let tx_v2 = generate_tx_id();
        let started = crate::identity::now_utc_iso8601();
        let loc_v2 = crate::transaction::TxLocator {
            schema_version: 3,
            tx_id: tx_v2.clone(),
            operation: crate::transaction::TxOperation::Uninstall,
            target_dir: dir.to_string_lossy().into_owned(),
            target_dir_ntfs_id: dir_id,
            expected_install_id: Some(r1.install_id.clone()),
            started_at_utc: started.clone(),
        };
        let mut ev_v2 = crate::recovery::TxEvidence {
            schema_version: 2,
            generation: 0,
            tx_id: tx_v2.clone(),
            operation: crate::transaction::TxOperation::Uninstall,
            phase: crate::transaction::TxPhase::Replacing,
            target_dir: loc_v2.target_dir.clone(),
            target_dir_ntfs_id: dir_id,
            target_version: None,
            previous_version: Some("0.1.0".into()),
            expected_install_id: Some(r1.install_id.clone()),
            created_install_dir: false,
            is_legacy_inno_migration: false,
            pending_legacy_inno_cleanup: false,
            expected_legacy_inno_files: Vec::new(),
            post_commit_shortcuts: crate::transaction::PostCommitShortcuts::RemoveOwned,
            hkcu_snapshot: orig_snap,
            hkcu_mutations: legacy_plan,
            hkcu_mutated: true,
            planned_add_digests: Vec::new(),
            staged_digests: Vec::new(),
            backed_up_digests: Vec::new(),
            expected_uninstall_digests: Vec::new(),
            retired_exe: None,
            supersedes_quarantine_id: None,
            predecessor_cleanup_dirs: Vec::new(),
            predecessor_cleanup_digests: Vec::new(),
            committed_install_id: None,
            committed_receipt_sha256: None,
            rollback_completed: false,
            committed: false,
            started_at_utc: started.clone(),
        };
        crate::recovery::persist_tx_evidence(&env, &mut ev_v2).unwrap();
        crate::paths::write_file_atomic_same_volume(
            &dir.join(TX_JOURNAL_FILENAME),
            &serde_json::to_vec_pretty(&loc_v2).unwrap(),
        )
        .unwrap();

        let rec = recover_interrupted_transaction_in_env(&dir, &env)
            .expect("schema-v2 uninstall evidence MUST remain recoverable");
        assert!(matches!(
            rec,
            RecoveryOutcome::RolledBack {
                hkcu_restored: true,
                ..
            }
        ));
        let post_hkcu = env.snapshot_state().hkcu;
        assert_eq!(
            post_hkcu.run_wisp.as_deref(),
            Some(r#""C:\OtherApp\other.exe""#),
            "populated legacy plan without `recorded` MUST preserve intervening third-party HKCU edits"
        );
        assert_eq!(
            post_hkcu.uninstall_install_location.as_deref(),
            Some(dir.to_string_lossy().as_ref()),
            "still-owned InstallLocation MUST be restored"
        );

        // 2. High #3: Contradictory schema-v3 evidence records MUST ALL be rejected!
        let fake_ev_path = env
            .maintenance_root()
            .join("tx-evidence")
            .join(format!("{tx_v2}.json"));
        let mk_v3 = |op: crate::transaction::TxOperation, phase: crate::transaction::TxPhase| {
            let loc = crate::transaction::TxLocator {
                schema_version: 3,
                tx_id: tx_v2.clone(),
                operation: op,
                target_dir: dir.to_string_lossy().into_owned(),
                target_dir_ntfs_id: dir_id,
                expected_install_id: None,
                started_at_utc: started.clone(),
            };
            let ev = crate::recovery::TxEvidence {
                schema_version: 3,
                generation: 1,
                tx_id: tx_v2.clone(),
                operation: op,
                phase,
                target_dir: loc.target_dir.clone(),
                target_dir_ntfs_id: dir_id,
                target_version: if op == crate::transaction::TxOperation::Uninstall {
                    None
                } else {
                    Some("0.2.0".into())
                },
                previous_version: None,
                expected_install_id: None,
                created_install_dir: false,
                is_legacy_inno_migration: false,
                pending_legacy_inno_cleanup: false,
                expected_legacy_inno_files: Vec::new(),
                post_commit_shortcuts: crate::transaction::PostCommitShortcuts::None,
                hkcu_snapshot: env.capture_hkcu_snapshot().unwrap(),
                hkcu_mutations: crate::registry::HkcuMutationPlan::default(),
                hkcu_mutated: false,
                planned_add_digests: Vec::new(),
                staged_digests: Vec::new(),
                backed_up_digests: Vec::new(),
                expected_uninstall_digests: Vec::new(),
                retired_exe: None,
                supersedes_quarantine_id: None,
                predecessor_cleanup_dirs: Vec::new(),
                predecessor_cleanup_digests: Vec::new(),
                committed_install_id: None,
                committed_receipt_sha256: None,
                rollback_completed: false,
                committed: phase == crate::transaction::TxPhase::Committed,
                started_at_utc: started.clone(),
            };
            (loc, ev)
        };

        // 2a. Integrating with hkcu_mutated=true, recorded=true, but shortcuts=None -> REJECT!
        let (loc, mut ev) = mk_v3(
            crate::transaction::TxOperation::Install,
            crate::transaction::TxPhase::Integrating,
        );
        ev.hkcu_mutated = true;
        ev.hkcu_mutations.recorded = true;
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path.clone(),
                &env,
            )
            .is_err()
        );

        // 2b. Integrating with hkcu_mutated=false, shortcuts=SyncInstall -> REJECT!
        let (loc, mut ev) = mk_v3(
            crate::transaction::TxOperation::Install,
            crate::transaction::TxPhase::Integrating,
        );
        ev.post_commit_shortcuts = crate::transaction::PostCommitShortcuts::SyncInstall {
            committed_files: r1.files.clone(),
            desktop_shortcut: false,
        };
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path.clone(),
                &env,
            )
            .is_err()
        );

        // 2c. Schema-v3 Integrating with hkcu_mutated=true, SyncInstall, but recorded=false -> REJECT!
        let (loc, mut ev) = mk_v3(
            crate::transaction::TxOperation::Install,
            crate::transaction::TxPhase::Integrating,
        );
        ev.hkcu_mutated = true;
        ev.post_commit_shortcuts = crate::transaction::PostCommitShortcuts::SyncInstall {
            committed_files: r1.files.clone(),
            desktop_shortcut: false,
        };
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path.clone(),
                &env,
            )
            .is_err()
        );

        // 2d. Schema-v3 portable Update entering Integrating -> REJECT!
        let (loc, ev) = mk_v3(
            crate::transaction::TxOperation::Update,
            crate::transaction::TxPhase::Integrating,
        );
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path.clone(),
                &env,
            )
            .is_err()
        );

        // 2e. Schema-v3 Uninstall in Replacing with hkcu_mutated=true -> REJECT!
        let (loc, mut ev) = mk_v3(
            crate::transaction::TxOperation::Uninstall,
            crate::transaction::TxPhase::Replacing,
        );
        ev.hkcu_mutated = true;
        ev.hkcu_mutations.recorded = true;
        ev.post_commit_shortcuts = crate::transaction::PostCommitShortcuts::RemoveOwned;
        assert!(
            crate::recovery::ValidatedTransaction::validate_corroborated(
                dir.clone(),
                dir_id,
                loc,
                ev,
                fake_ev_path,
                &env,
            )
            .is_err()
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round7_medium1_and_low2_pending_shortcuts_transient_lock_stale_pref_and_isolated_cas() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r7-m1-l2");
        let zip_v1 = make_release_zip(b"R7_M1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R7_M1_V2", b"README v2");

        // 1. Medium #1a: Temporary sharing violation on `.wisp-install.json` MUST preserve pending
        //    shortcut retry record so a subsequent pass after unlock applies it cleanly!
        env.state.lock().unwrap().fail_sync_shortcuts = true;
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: true,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        env.state.lock().unwrap().fail_sync_shortcuts = false;

        let pending_dir = env.maintenance_root().join("pending-shortcuts");
        let pending_files: Vec<PathBuf> = fs::read_dir(&pending_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        assert_eq!(pending_files.len(), 1);
        let saved_old_pending_bytes = fs::read(&pending_files[0]).unwrap();
        let saved_old_pending_path = pending_files[0].clone();

        // Hold an exclusive Windows sharing lock (`share_mode(0)`) on `.wisp-install.json`!
        let exclusive_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(dir.join(INSTALL_RECEIPT_FILENAME))
            .expect("open receipt with exclusive share_mode(0)");
        let applied_while_locked = crate::recovery::process_pending_shortcuts_bounded_in_env(
            &env,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert_eq!(applied_while_locked, 0);
        assert!(
            saved_old_pending_path.is_file(),
            "temporary receipt sharing violation MUST preserve pending shortcut retry record!"
        );
        drop(exclusive_lock);

        let applied_after_unlock = crate::recovery::process_pending_shortcuts_bounded_in_env(
            &env,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert_eq!(applied_after_unlock, 1);
        assert!(env.has_owned_desktop_shortcut(&dir));
        assert!(!saved_old_pending_path.exists());

        // 2. Medium #1b: Newer receipt in the SAME dir with the SAME `install_id` updated to
        //    `desktop_shortcut: false` MUST retire a stale `desktop_shortcut: true` pending record
        //    WITHOUT re-creating the desktop shortcut!
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        assert!(!env.has_owned_desktop_shortcut(&dir));
        // Re-inject the older v1 pending record (`desktop_shortcut: true`) on disk.
        crate::paths::write_private_file_atomic(&saved_old_pending_path, &saved_old_pending_bytes)
            .unwrap();
        let replayed_stale = crate::recovery::process_pending_shortcuts_bounded_in_env(
            &env,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert_eq!(
            replayed_stale, 0,
            "stale desktop_shortcut=true pending record MUST NOT replay against newer receipt with desktop_shortcut=false"
        );
        assert!(!env.has_owned_desktop_shortcut(&dir));
        assert!(
            !saved_old_pending_path.exists(),
            "superseded stale pending record should be retired cleanly"
        );

        // 3. Low #2: Isolated registry adapter MUST enforce compare-and-swap against intervening
        //    edits between `plan_native_hkcu_registration` and `apply_hkcu_registration_plan`!
        let plan = env
            .plan_native_hkcu_registration(&dir, "0.2.0", 4096, true)
            .unwrap();
        env.state.lock().unwrap().hkcu.run_wisp = Some(r#""C:\Concurrent\editor.exe""#.into());
        let cas_err = env
            .apply_hkcu_registration_plan(&dir, "0.2.0", 4096, true, &plan)
            .expect_err("isolated apply MUST reject intervening HKCU edit between plan and apply");
        assert_eq!(cas_err.reason, ExitReason::IntegrationFailed);
        assert_eq!(
            env.snapshot_state().hkcu.run_wisp.as_deref(),
            Some(r#""C:\Concurrent\editor.exe""#)
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round8_b1_interrupted_repair_18_58_78_and_locked_marker_never_strand_or_allow_mixed_startup()
    {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R8_B1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R8_B1_V2", b"README v2");

        // Subcases: abrupt crash at 18%, 58%, and 78% during `--repair` after an interrupted
        // update left Wisp's own `.wisp-bak-<prev_tx>`, mixed versions, and corrupt evidence!
        for crash_pct in [18u8, 58u8, 78u8] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r8-b1-p{crash_pct}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();

            // Create a REAL interrupted update (leaving real `OwnedTempDirRecord` + `.wisp-bak-<prev_tx>`
            // + mixed v2 `wisp.exe` with v1 receipt!), then corrupt its protected `TxEvidence`.
            let interrupted_req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
            let prev_tx = interrupted_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &interrupted_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace crash");
            let prev_ev_path = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
            crate::paths::write_private_file_atomic(&prev_ev_path, b"{corrupt-evidence").unwrap();
            assert!(dir.join(format!(".wisp-bak-{prev_tx}")).is_dir());

            // Simulate abrupt crash at `crash_pct` (18%, 58%, or 78%)!
            let pan = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = execute_zip_payload_transaction_in_env(
                    &base_req(
                        dir.clone(),
                        "0.2.0",
                        TransactionMode::Setup {
                            autostart: false,
                            desktop_shortcut: false,
                            repair: true,
                        },
                    ),
                    &zip_v2,
                    &env,
                    TransactionFaultHooks::default(),
                    |p| {
                        if p.percent == crash_pct {
                            panic!("abrupt worker crash at {crash_pct}%");
                        }
                    },
                );
            }));
            assert!(pan.is_err());

            // 1. Ordinary startup MUST be blocked (`RecoveryRequired`), NEVER permitting mixed versions!
            assert!(
                crate::recovery::probe_has_tx_journal_in_env(&dir, &env).unwrap(),
                "crash at {crash_pct}%: startup probe MUST still detect recovery state"
            );
            let startup_err = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("mixed-version startup MUST be blocked");
            assert_eq!(startup_err.reason, ExitReason::RecoveryRequired);

            // 2. Normal recovery MUST NOT return false-success Ok(RolledBack) and clear discovery!
            let rec_err = recover_interrupted_transaction_in_env(&dir, &env)
                .expect_err("recovery after interrupted repair MUST still require --repair");
            assert_eq!(rec_err.reason, ExitReason::RecoveryRequired);

            // Even AFTER recovery rolled back the aborted repair, startup MUST STILL be blocked!
            assert!(
                crate::recovery::probe_has_tx_journal_in_env(&dir, &env).unwrap(),
                "crash at {crash_pct}%: startup MUST remain blocked after rolling back aborted repair"
            );
            let startup_err2 = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("startup MUST STILL be blocked after rolling back aborted repair");
            assert_eq!(startup_err2.reason, ExitReason::RecoveryRequired);

            // 3. Follow-up `--repair` MUST resume cleanly using validated quarantine metadata
            //    (recognizing Wisp's own `.wisp-bak-<prev_tx>`) and heal to v0.2.0!
            let ok = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.2.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap_or_else(|e| panic!("follow-up --repair after {crash_pct}% crash failed: {e}"));
            assert_eq!(ok.version, "0.2.0");
            assert!(!crate::recovery::probe_has_tx_journal_in_env(&dir, &env).unwrap());
            assert_eq!(
                crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env).unwrap(),
                RecoveryOutcome::NothingToRecover
            );
            assert!(!dir.join(format!(".wisp-bak-{prev_tx}")).exists());
            let _ = fs::remove_dir_all(&base);
        }

        // Subcase D: Locking `active-<dir_key>.json` during `--repair` finalization MUST NOT
        // silently return Ok while stranding subsequent startup — it returns Err(Committed) while
        // retaining committed locator + evidence so subsequent startup auto-retires once unlocked!
        let (base, env, dir) = make_isolated_sandbox("r8-b1-lock-marker");
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        fs::write(dir.join(TX_JOURNAL_FILENAME), b"{corrupt-lock-test").unwrap();

        let key = &crate::manifest::sha256_hex_bytes(
            crate::paths::normalize_win_path_key(&dir).as_bytes(),
        )[..24];
        let active_marker = env
            .maintenance_root()
            .join("quarantine")
            .join(format!("active-{key}.json"));
        let mut marker_lock: Option<fs::File> = None;

        let lock_res = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                if p.percent == 92 && active_marker.is_file() {
                    marker_lock = Some(
                        fs::OpenOptions::new()
                            .read(true)
                            .write(true)
                            .share_mode(0)
                            .open(&active_marker)
                            .expect("lock active quarantine marker"),
                    );
                }
            },
        );
        let err = lock_res.expect_err("locked active marker retirement MUST NOT silently succeed");
        assert_eq!(err.rollback, RollbackDisposition::Committed);
        assert!(
            dir.join(TX_JOURNAL_FILENAME).is_file(),
            "committed locator must be retained when active marker retirement fails"
        );
        drop(marker_lock);

        // Once unlocked, subsequent startup automatically finishes finalization, retires the active
        // marker + committed journal, and succeeds!
        let startup_ok = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
            .expect("subsequent startup after unlock MUST retire marker and succeed");
        assert!(matches!(
            startup_ok,
            RecoveryOutcome::CleanedCommitted { .. }
        ));
        assert!(!active_marker.exists());
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round8_b2_incomplete_schema_v3_evidence_rejected_instead_of_false_success_rollback() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r8-b2-incomplete");
        let zip_v1 = make_release_zip(b"R8_B2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R8_B2_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        // Interrupt update right AFTER HKCU integration (before commit).
        let req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        let tx_id = req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_after_hkcu_before_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("crash after HKCU");

        let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &tx_id).unwrap();
        let orig_ev_bytes = fs::read(&ev_path).unwrap();
        let orig_ev: crate::recovery::TxEvidence = serde_json::from_slice(&orig_ev_bytes).unwrap();
        assert_eq!(orig_ev.schema_version, 4);

        // Case A: Omit primary `wisp.exe` backup entry from `backed_up_digests` -> MUST be
        // rejected with `RecoveryRequired` and retain journal + evidence!
        let mut omitted_exe = orig_ev.clone();
        omitted_exe
            .backed_up_digests
            .retain(|b| !b.name.eq_ignore_ascii_case(PRIMARY_EXE_NAME));
        crate::paths::write_private_file_atomic(
            &ev_path,
            &serde_json::to_vec_pretty(&omitted_exe).unwrap(),
        )
        .unwrap();
        let err_a = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("omitting primary wisp.exe backup MUST fail closed");
        assert_eq!(err_a.reason, ExitReason::RecoveryRequired);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
        assert!(ev_path.is_file());

        // Case B: Omit BOTH rollback inventories (`backed_up_digests` + `planned_add_digests`) ->
        // MUST be rejected with `RecoveryRequired` (NEVER zero-file false-success RolledBack)!
        let mut omitted_both = orig_ev.clone();
        omitted_both.backed_up_digests.clear();
        omitted_both.planned_add_digests.clear();
        crate::paths::write_private_file_atomic(
            &ev_path,
            &serde_json::to_vec_pretty(&omitted_both).unwrap(),
        )
        .unwrap();
        let err_b = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("omitting both rollback inventories MUST fail closed");
        assert_eq!(err_b.reason, ExitReason::RecoveryRequired);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());

        // Restoring authentic complete evidence rolls back cleanly!
        crate::paths::write_private_file_atomic(&ev_path, &orig_ev_bytes).unwrap();
        let ok = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
        assert!(matches!(ok, RecoveryOutcome::RolledBack { .. }));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round8_b3_repair_enforces_optional_ownership_and_quarantine_preserves_uncorroborated_files()
    {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r8-b3-repair-own");
        let zip_v1 = make_release_zip(b"R8_B3_V1", b"README v1");

        let mut pe_v2 = minimal_pe_x64_test_stub();
        pe_v2.extend_from_slice(b"R8_B3_V2");
        let mut maint_v2 = minimal_pe_x64_test_stub();
        maint_v2.extend_from_slice(b"maintR8_B3_V2");
        let zip_v2_with_notices = build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe_v2),
            (MAINTENANCE_EXE_NAME, &maint_v2),
            ("README.txt", b"README v2"),
            ("LICENSE", b"Copyright (c) 2026 Wisp. All rights reserved."),
            ("run-encoder-check.bat", b"@echo off\r\n"),
            ("THIRD_PARTY_NOTICES.txt", b"OFFICIAL_NOTICES_V2"),
        ]);

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        // Case A: Explicit `--repair` MUST NOT overwrite user-created optional file absent from receipt!
        let notices_path = dir.join("THIRD_PARTY_NOTICES.txt");
        fs::write(&notices_path, b"USER_NOTICES_ON_REPAIR").unwrap();
        let err_a = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2_with_notices,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("--repair MUST refuse to overwrite user-created optional file");
        assert_eq!(err_a.reason, ExitReason::OwnershipFailed);
        assert_eq!(err_a.rollback, RollbackDisposition::RolledBack);
        assert_eq!(fs::read(&notices_path).unwrap(), b"USER_NOTICES_ON_REPAIR");
        fs::remove_file(&notices_path).unwrap();

        // Case B: Explicit `--repair` MUST NOT overwrite locally modified receipted optional file!
        let bat_path = dir.join("run-encoder-check.bat");
        let orig_bat = fs::read(&bat_path).unwrap();
        fs::write(&bat_path, b"echo MY_LOCAL_MOD\r\n").unwrap();
        let err_b = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2_with_notices,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("--repair MUST refuse to overwrite locally modified optional file");
        assert_eq!(err_b.reason, ExitReason::OwnershipFailed);
        assert_eq!(err_b.rollback, RollbackDisposition::RolledBack);
        assert_eq!(fs::read(&bat_path).unwrap(), b"echo MY_LOCAL_MOD\r\n");
        fs::write(&bat_path, &orig_bat).unwrap();

        // Case C: Quarantine cleanup MUST NOT delete unrelated content bearing an allowlisted
        // filename (`README.txt`) inside a corroborated `.wisp-bak-<prev_tx>` directory!
        let crash_req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        let prev_tx = crash_req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &crash_req,
            &zip_v2_with_notices,
            &env,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("mid-replace crash");
        let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
        crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt-ev").unwrap();
        let fake_readme_in_bak = dir.join(format!(".wisp-bak-{prev_tx}")).join("README.txt");
        fs::write(&fake_readme_in_bak, b"UNRELATED_USER_CONTENT_IN_README").unwrap();

        let rep = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2_with_notices,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect(
            "repair should succeed while preserving uncorroborated file inside quarantined bak dir",
        );
        assert_eq!(
            fs::read(&fake_readme_in_bak).unwrap(),
            b"UNRELATED_USER_CONTENT_IN_README",
            "quarantine cleanup MUST NOT delete unrelated content even with allowlisted filename!"
        );
        assert!(
            rep.warnings.iter().any(|w| w.contains("README.txt")),
            "repair warnings must mention preserved uncorroborated README.txt: {:?}",
            rep.warnings
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round8_high1_high2_high3_new_receipt_pin_oversized_repair_and_bound_primary_disappearance() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r8-h123");
        let zip_v1 = make_release_zip(b"R8_H123_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R8_H123_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        // High #1: Verify freshly written `.wisp-install.json` is actively pinned (`FILE_SHARE_READ`
        // only — blocking BOTH edits AND deletes!) through durable commit AND race a one-shot
        // mutator across `[78%..92%]` proving it can NEVER commit a tampered or deleted receipt!
        let receipt_path = dir.join(INSTALL_RECEIPT_FILENAME);
        let orig_v1_receipt = fs::read(&receipt_path).unwrap();
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let blocked = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let armed_bg = std::sync::Arc::clone(&armed);
        let stop_bg = std::sync::Arc::clone(&stop);
        let blocked_bg = std::sync::Arc::clone(&blocked);
        let bg_receipt = receipt_path.clone();
        let orig_v1_clone = orig_v1_receipt.clone();
        let racer = std::thread::spawn(move || {
            while !stop_bg.load(std::sync::atomic::Ordering::Acquire) {
                if armed_bg.load(std::sync::atomic::Ordering::Acquire) {
                    // Only attempt mutation AFTER the new v0.2.0 receipt has replaced v0.1.0!
                    if let Ok(cur) = fs::read(&bg_receipt)
                        && cur != orig_v1_clone
                    {
                        match fs::OpenOptions::new().write(true).open(&bg_receipt) {
                            Ok(mut f) => {
                                use std::io::Write as _;
                                let _ = f.write_all(b"TAMPERED_NEW_RECEIPT");
                                // Break after a single successful sub-ms tamper so rollback isn't
                                // held locked by the test thread itself.
                                break;
                            }
                            Err(_) => {
                                blocked_bg.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                }
                std::thread::yield_now();
            }
        });
        let mut saw_receipt_pinned_at_92 = false;
        let h1_res = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                if p.percent == 78 {
                    armed.store(true, std::sync::atomic::Ordering::Release);
                } else if p.percent == 92 {
                    stop.store(true, std::sync::atomic::Ordering::Release);
                    let w_err = fs::OpenOptions::new()
                        .write(true)
                        .open(&receipt_path)
                        .expect_err(
                            "pinned newly written receipt MUST block writes through commit",
                        );
                    assert_eq!(w_err.raw_os_error(), Some(32));
                    let d_err = fs::remove_file(&receipt_path).expect_err(
                        "pinned newly written receipt MUST block deletes through commit",
                    );
                    assert_eq!(d_err.raw_os_error(), Some(32));
                    saw_receipt_pinned_at_92 = true;
                }
            },
        );
        stop.store(true, std::sync::atomic::Ordering::Release);
        racer.join().unwrap();
        // Either the racer snuck into the sub-ms window before open_verified (caught & rolled back
        // cleanly to v0.1.0!), OR receipt_pin blocked it and committed a 100% authentic v0.2.0!
        match h1_res {
            Ok(_) => {
                assert!(saw_receipt_pinned_at_92);
                let parsed = read_and_validate_receipt(&dir).unwrap().unwrap();
                assert_eq!(parsed.version, "0.2.0");
            }
            Err(e) => {
                assert_eq!(e.rollback, RollbackDisposition::RolledBack);
                assert_eq!(fs::read(&receipt_path).unwrap(), orig_v1_receipt);
                // Re-run cleanly without the sub-ms tamper so deterministic pin assertion at 92%
                // is ALWAYS exercised and v0.2.0 is installed for High #3 & High #2 below!
                let mut verified_pin = false;
                execute_zip_payload_transaction_in_env(
                    &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
                    &zip_v2,
                    &env,
                    TransactionFaultHooks::default(),
                    |p| {
                        if p.percent == 92 {
                            let w_err = fs::OpenOptions::new()
                                .write(true)
                                .open(&receipt_path)
                                .expect_err("pinned receipt must reject write");
                            assert_eq!(w_err.raw_os_error(), Some(32));
                            let d_err = fs::remove_file(&receipt_path)
                                .expect_err("pinned receipt must reject delete");
                            assert_eq!(d_err.raw_os_error(), Some(32));
                            verified_pin = true;
                        }
                    },
                )
                .unwrap();
                assert!(verified_pin);
            }
        }

        // High #3: Moving bound original `wisp.exe` aside at 58% MUST abort with OwnershipFailed
        // instead of classifying replacement as a brand-new addition!
        let moved_aside = base.join("moved-aside-wisp.exe");
        let h3_err = execute_zip_payload_transaction_in_env(
            &base_req(dir.clone(), "0.2.1", TransactionMode::InPlaceUpdate),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                if p.percent == 58 {
                    fs::rename(dir.join(PRIMARY_EXE_NAME), &moved_aside).unwrap();
                }
            },
        )
        .expect_err("bound primary disappearance at 58% MUST abort with OwnershipFailed");
        assert_eq!(h3_err.reason, ExitReason::OwnershipFailed);
        assert_eq!(h3_err.rollback, RollbackDisposition::RolledBack);
        assert!(
            !dir.join(PRIMARY_EXE_NAME).exists(),
            "rollback must not leave new v0.2.1 wisp.exe behind"
        );
        fs::rename(&moved_aside, dir.join(PRIMARY_EXE_NAME)).unwrap();

        // High #2: 135,000-byte oversized receipt followed by explicit `--repair` + commit failure
        // MUST refuse mutation BEFORE touching files and preserve the 135,000-byte receipt intact!
        let mut oversized = fs::read(&receipt_path).unwrap();
        oversized.extend(std::iter::repeat_n(b' ', 135_000));
        fs::write(&receipt_path, &oversized).unwrap();
        let h2_err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.2",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks {
                fail_during_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("explicit --repair MUST refuse oversized >128 KiB receipt before mutation");
        assert_eq!(h2_err.reason, ExitReason::OwnershipFailed);
        assert_eq!(h2_err.rollback, RollbackDisposition::NotMutated);
        assert_eq!(
            fs::read(&receipt_path).unwrap().len(),
            oversized.len(),
            "oversized original receipt MUST remain untouched on disk!"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round8_medium1_and_low1_bound_pending_shortcuts_under_lock_and_isolated_hkcu_parity() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r8-m1-l1");
        let zip_v1 = make_release_zip(b"R8_M1_V1", b"README v1");

        // Medium #1: Fresh install (`expected_install_id == None`) with shortcut failure AND
        // exclusive sharing lock on `.wisp-install.json` during post-commit finalization MUST STILL
        // bind the queued `PendingShortcutsRecord` to the exact committed `(install_id, receipt_sha256)`
        // from `TxEvidence` — NEVER saving an unbound record that could apply to a changed install!
        env.state.lock().unwrap().fail_sync_shortcuts = true;
        let receipt_path = dir.join(INSTALL_RECEIPT_FILENAME);
        let mut receipt_lock: Option<fs::File> = None;
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: true,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |p| {
                // At 92%, `receipt_pin` holds FILE_SHARE_READ; open a shared-read handle (or test
                // directly post-commit via `finalize_committed_transaction` under share_mode(0)!).
                if p.percent == 92 && receipt_path.is_file() {
                    receipt_lock = fs::OpenOptions::new().read(true).open(&receipt_path).ok();
                }
            },
        )
        .unwrap();
        drop(receipt_lock);

        let pending_dir = env.maintenance_root().join("pending-shortcuts");
        let pending_file = fs::read_dir(&pending_dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .next()
            .expect("queued pending shortcut record must exist");
        let pending_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&pending_file).unwrap()).unwrap();
        assert!(
            pending_json
                .get("expected_install_id")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty()),
            "queued SyncInstall record MUST bind committed install_id even on fresh install"
        );
        assert!(
            pending_json
                .get("expected_receipt_sha256")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s.len() == 64),
            "queued SyncInstall record MUST bind committed receipt SHA-256"
        );

        // Even if someone manually crafts an UNBOUND legacy SyncInstall record (`null` ID & SHA),
        // `process_pending_shortcuts_bounded_in_env` MUST refuse to apply it and retire it!
        let mut unbound = pending_json;
        unbound["expected_install_id"] = serde_json::Value::Null;
        unbound["expected_receipt_sha256"] = serde_json::Value::Null;
        crate::paths::write_private_file_atomic(
            &pending_file,
            &serde_json::to_vec_pretty(&unbound).unwrap(),
        )
        .unwrap();
        env.state.lock().unwrap().fail_sync_shortcuts = false;
        let replayed = crate::recovery::process_pending_shortcuts_bounded_in_env(
            &env,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert_eq!(replayed, 0, "unbound SyncInstall record MUST NOT replay");
        assert!(!env.has_owned_desktop_shortcut(&dir));
        assert!(!pending_file.exists());

        // Round-10 H2 + Round-8 M1: Under exclusive `share_mode(0)` on `.wisp-install.json`,
        // post-commit finalization MUST defer irreversible backup/journal cleanup until the receipt
        // can be verified! Once unlocked, shortcut failure queues a strictly bound pending record
        // from `TxEvidence` that still refuses to apply if `install_id` changes afterward!
        let (base2, env2, dir2) = make_isolated_sandbox("r8-m1-locked-fin");
        env2.state.lock().unwrap().fail_sync_shortcuts = true;
        let _ = execute_zip_payload_transaction_in_env(
            &base_req(
                dir2.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: true,
                    repair: false,
                },
            ),
            &zip_v1,
            &env2,
            TransactionFaultHooks {
                simulate_crash_post_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("simulated post-commit crash");
        let excl = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(dir2.join(INSTALL_RECEIPT_FILENAME))
            .expect("exclusively lock receipt during post-commit finalization");
        let lock_err = crate::recovery::cleanup_committed_journal_only_in_env(&dir2, &env2)
            .expect_err("locked receipt MUST defer irreversible backup/journal cleanup");
        assert_eq!(lock_err.reason, ExitReason::FilesystemFailed);
        assert!(dir2.join(TX_JOURNAL_FILENAME).is_file());
        drop(excl);
        crate::recovery::cleanup_committed_journal_only_in_env(&dir2, &env2)
            .expect("unlocked post-commit finalization MUST queue bound shortcut from TxEvidence");
        // Change receipt `install_id` in-place (same NTFS dir!) -> replay MUST NOT apply!
        let mut r2 = read_and_validate_receipt(&dir2).unwrap().unwrap();
        r2.install_id = "cafebabecafebabecafebabe".into();
        fs::write(
            dir2.join(INSTALL_RECEIPT_FILENAME),
            serde_json::to_vec_pretty(&r2).unwrap(),
        )
        .unwrap();
        env2.state.lock().unwrap().fail_sync_shortcuts = false;
        let replayed2 = crate::recovery::process_pending_shortcuts_bounded_in_env(
            &env2,
            std::time::Instant::now() + std::time::Duration::from_secs(2),
        );
        assert_eq!(
            replayed2, 0,
            "bound pending record queued under receipt lock MUST NOT apply to changed install_id!"
        );
        assert!(!env2.has_owned_desktop_shortcut(&dir2));
        let _ = fs::remove_dir_all(&base2);

        // Low #1: Isolated registry adapter MUST match production semantics:
        // 1. Repeated application of the same plan is idempotent (`AlreadyApplied` -> Ok).
        // 2. Removal plan encountering an external edit skips & preserves it (`SkipExternalEditOnRemoval` -> Ok).
        let reg_plan = env
            .plan_native_hkcu_registration(&dir, "0.1.0", 4096, true)
            .unwrap();
        env.apply_hkcu_registration_plan(&dir, "0.1.0", 4096, true, &reg_plan)
            .unwrap();
        env.apply_hkcu_registration_plan(&dir, "0.1.0", 4096, true, &reg_plan)
            .expect(
                "repeated apply of identical registration plan MUST be idempotent like production",
            );

        let rem_plan = env.plan_owned_hkcu_removal(&dir).unwrap();
        // Simulate external third-party edit to `run_wisp` between removal planning and apply!
        env.state.lock().unwrap().hkcu.run_wisp = Some(r#""C:\External\other.exe""#.into());
        env.apply_hkcu_removal_plan(&dir, &rem_plan)
            .expect("removal plan MUST skip external edit on removal like production");
        assert_eq!(
            env.snapshot_state().hkcu.run_wisp.as_deref(),
            Some(r#""C:\External\other.exe""#),
            "external edit to Run\\Wisp MUST be preserved during removal plan apply"
        );
        assert!(
            env.snapshot_state()
                .hkcu
                .uninstall_install_location
                .is_none(),
            "still-owned InstallLocation MUST still be removed"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round9_b1_temporary_sharing_locks_never_strand_rollback_or_repair() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R9_B1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R9_B1_V2", b"README v2");

        // Test ALL four Round-9 Blocker #1 lock targets using a read-only sharing handle
        // (`FILE_SHARE_READ` = 1, WITHOUT `FILE_SHARE_DELETE` or `FILE_SHARE_WRITE`)!
        #[derive(Clone, Copy, Debug)]
        enum LockTarget {
            NewExe,
            BackupExe,
            Receipt,
            Locator,
        }

        for target in [
            LockTarget::NewExe,
            LockTarget::BackupExe,
            LockTarget::Receipt,
            LockTarget::Locator,
        ] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r9-b1-{target:?}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
            let orig_readme = fs::read(dir.join("README.txt")).unwrap();
            let orig_receipt = fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap();

            let req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
            let tx_id = req.tx_id.clone();
            let hooks = match target {
                LockTarget::Receipt => TransactionFaultHooks {
                    simulate_crash_after_hkcu_before_commit: true,
                    ..Default::default()
                },
                _ => TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
            };
            let _ = execute_zip_payload_transaction_in_env(&req, &zip_v2, &env, hooks, |_| {})
                .expect_err("injected crash");

            let stage_dir = dir.join(format!(".wisp-stage-{tx_id}"));
            let bak_dir = dir.join(format!(".wisp-bak-{tx_id}"));
            let lock_path = match target {
                LockTarget::NewExe => dir.join(PRIMARY_EXE_NAME),
                LockTarget::BackupExe => bak_dir.join(PRIMARY_EXE_NAME),
                LockTarget::Receipt => dir.join(INSTALL_RECEIPT_FILENAME),
                LockTarget::Locator => dir.join(TX_JOURNAL_FILENAME),
            };
            let lock_handle = fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ only (blocks rename/replace/delete!)
                .open(&lock_path)
                .unwrap_or_else(|e| panic!("open read-only lock on {target:?}: {e}"));

            // Attempt 1 under sharing lock -> MUST fail with IncompleteRollback WITHOUT stranding!
            let err1 = recover_interrupted_transaction_in_env(&dir, &env)
                .expect_err("rollback under active sharing lock must fail");
            assert_eq!(
                err1.rollback,
                RollbackDisposition::IncompleteRollback,
                "{target:?}: expected IncompleteRollback"
            );
            assert!(
                dir.join(TX_JOURNAL_FILENAME).is_file(),
                "{target:?}: locator must survive incomplete rollback"
            );
            let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &tx_id).unwrap();
            let ev_after_1: crate::recovery::TxEvidence =
                serde_json::from_slice(&fs::read(&ev_path).unwrap()).unwrap();
            match target {
                LockTarget::Locator => {
                    assert!(
                        ev_after_1.rollback_completed,
                        "Locator lock occurs in Phase B strictly AFTER rollback_completed=true"
                    );
                    assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
                }
                _ => {
                    assert!(
                        !ev_after_1.rollback_completed,
                        "{target:?}: Phase A failure must NOT mark rollback_completed"
                    );
                    assert!(
                        stage_dir.is_dir(),
                        "{target:?}: stage_dir MUST remain intact during Phase A failure"
                    );
                }
            }

            // Release temporary sharing handle -> Attempt 2 MUST succeed cleanly!
            drop(lock_handle);
            let rec2 = recover_interrupted_transaction_in_env(&dir, &env)
                .unwrap_or_else(|e| panic!("{target:?}: retry recovery after unlock failed: {e}"));
            assert!(matches!(rec2, RecoveryOutcome::RolledBack { .. }));
            assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
            assert_eq!(fs::read(dir.join("README.txt")).unwrap(), orig_readme);
            assert_eq!(
                fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap(),
                orig_receipt
            );
            assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
            assert!(!stage_dir.exists());
            assert!(!bak_dir.exists());
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round9_b2_interrupted_repair_before_locator_persists_resumes_cleanly() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R9_B2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R9_B2_V2", b"README v2");

        for before_own_records in [true, false] {
            let (base, env, dir) = make_isolated_sandbox(&format!(
                "r9-b2-{}",
                if before_own_records {
                    "before-own"
                } else {
                    "after-own"
                }
            ));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();

            // Create a real interrupted update (`prev_tx`) leaving `.wisp-bak-<prev_tx>`, then corrupt its evidence.
            let prev_req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
            let prev_tx = prev_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &prev_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace crash");
            let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
            crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt-ev").unwrap();

            // First `--repair` abruptly terminates right after creating `.wisp-stage-<r1>` & `.wisp-bak-<r1>`
            // (either BEFORE or AFTER persisting `OwnedTempDirRecord`) and BEFORE `persist_locator`!
            let r1_req = base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            );
            let r1_tx = r1_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &r1_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_abrupt_exit_after_temp_dirs_before_own_records: before_own_records,
                    simulate_abrupt_exit_after_own_records_before_locator: !before_own_records,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("abrupt pre-locator exit");

            assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
            assert!(dir.join(format!(".wisp-stage-{r1_tx}")).is_dir());
            assert!(dir.join(format!(".wisp-bak-{r1_tx}")).is_dir());

            // Ordinary startup MUST stay blocked (`RecoveryRequired`).
            let startup_err = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("abrupt pre-locator repair exit MUST block startup");
            assert_eq!(startup_err.reason, ExitReason::RecoveryRequired);

            // Follow-up `--repair` MUST recognize BOTH `prev_tx` AND `r1_tx`, succeed cleanly, and
            // clean BOTH predecessor and aborted replacement temp directories!
            let ok = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.2.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap_or_else(|e| {
                panic!("follow-up --repair (before_own_records={before_own_records}) failed: {e}")
            });
            assert_eq!(ok.version, "0.2.0");
            assert!(!dir.join(format!(".wisp-bak-{prev_tx}")).exists());
            assert!(!dir.join(format!(".wisp-stage-{prev_tx}")).exists());
            assert!(!dir.join(format!(".wisp-stage-{r1_tx}")).exists());
            assert!(!dir.join(format!(".wisp-bak-{r1_tx}")).exists());
            assert!(!crate::recovery::probe_has_tx_journal_in_env(&dir, &env).unwrap());
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round9_b3_uninstall_rejects_any_omitted_rollback_inventory_entry() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r9-b3-uninstall-inv");
        let zip_v1 = make_release_zip(b"R9_B3_V1", b"README v1");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let r1 = read_and_validate_receipt(&dir).unwrap().unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
        let orig_maint = fs::read(dir.join(MAINTENANCE_EXE_NAME)).unwrap();
        let orig_readme = fs::read(dir.join("README.txt")).unwrap();
        let orig_bat = fs::read(dir.join("run-encoder-check.bat")).unwrap();

        // Interrupt a real schema-v4 uninstall in `TxPhase::Integrating`!
        let uninst_tx = generate_tx_id();
        let _ = crate::transaction::execute_uninstall_transaction_in_env_with_hooks(
            &UninstallRequest {
                tx_id: uninst_tx.clone(),
                target_dir: dir.clone(),
                expected_install_id: Some(r1.install_id),
                expected_target_binding: None,
                silent: false,
                exempt_parent: None,
                remove_updates_cache: false,
            },
            &env,
            TransactionFaultHooks {
                simulate_crash_after_hkcu_before_commit: true,
                ..Default::default()
            },
        )
        .expect_err("simulated crash in uninstall Integrating");

        let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &uninst_tx).unwrap();
        let orig_ev_bytes = fs::read(&ev_path).unwrap();
        let orig_ev: crate::recovery::TxEvidence = serde_json::from_slice(&orig_ev_bytes).unwrap();
        assert_eq!(orig_ev.schema_version, 4);
        assert_eq!(orig_ev.expected_uninstall_digests.len(), 6);

        // Independently omit EACH of the 5 entries Astra tested -> ALL FIVE MUST fail closed!
        for omitted in [
            PRIMARY_EXE_NAME,
            INSTALL_RECEIPT_FILENAME,
            MAINTENANCE_EXE_NAME,
            "README.txt",
            "run-encoder-check.bat",
        ] {
            let mut tampered = orig_ev.clone();
            tampered
                .backed_up_digests
                .retain(|b| !b.name.eq_ignore_ascii_case(omitted));
            crate::paths::write_private_file_atomic(
                &ev_path,
                &serde_json::to_vec_pretty(&tampered).unwrap(),
            )
            .unwrap();
            let err = recover_interrupted_transaction_in_env(&dir, &env).expect_err(&format!(
                "omitting '{omitted}' from uninstall backup MUST fail closed"
            ));
            assert_eq!(err.reason, ExitReason::RecoveryRequired);
            assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
            assert!(ev_path.is_file());
        }

        // Restoring complete authentic evidence rolls back cleanly and restores ALL 6 files!
        crate::paths::write_private_file_atomic(&ev_path, &orig_ev_bytes).unwrap();
        let rec = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
        assert!(matches!(rec, RecoveryOutcome::RolledBack { .. }));
        assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
        assert_eq!(
            fs::read(dir.join(MAINTENANCE_EXE_NAME)).unwrap(),
            orig_maint
        );
        assert_eq!(fs::read(dir.join("README.txt")).unwrap(), orig_readme);
        assert_eq!(
            fs::read(dir.join("run-encoder-check.bat")).unwrap(),
            orig_bat
        );
        assert!(dir.join(INSTALL_RECEIPT_FILENAME).is_file());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round9_b4_legacy_v1_and_portable_preserve_user_created_and_modified_optional_files() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut pe_v2 = minimal_pe_x64_test_stub();
        pe_v2.extend_from_slice(b"R9_B4_V2");
        let mut maint_v2 = minimal_pe_x64_test_stub();
        maint_v2.extend_from_slice(b"maintR9_B4_V2");
        let zip_v2 = build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe_v2),
            (MAINTENANCE_EXE_NAME, &maint_v2),
            ("README.txt", b"README v2"),
            ("LICENSE", b"Copyright (c) 2026 Wisp. All rights reserved."),
            (
                "run-encoder-check.bat",
                b"@echo off\r\necho official v2\r\n",
            ),
            ("THIRD_PARTY_NOTICES.txt", b"OFFICIAL_NOTICES_V2"),
        ]);

        // ── 1. Legacy Inno: Update, Repair, AND Uninstall across user-created + modified optionals ──
        {
            let (base, env, dir) = make_isolated_sandbox("r9-b4-legacy");
            fs::create_dir_all(&dir).unwrap();
            let mut pe_v1 = minimal_pe_x64_test_stub();
            pe_v1.extend_from_slice(b"LEGACY_V1");
            fs::write(dir.join(PRIMARY_EXE_NAME), &pe_v1).unwrap();
            fs::write(dir.join(MAINTENANCE_EXE_NAME), &pe_v1).unwrap();
            fs::write(dir.join("README.txt"), b"legacy readme").unwrap();
            fs::write(dir.join("LICENSE"), b"legacy license").unwrap();
            fs::write(dir.join("unins000.exe"), b"MZlegacy_unins").unwrap();
            fs::write(dir.join("unins000.dat"), b"legacy_dat").unwrap();
            fs::write(
                dir.join("run-encoder-check.bat"),
                b"echo USER_LEGACY_BAT\r\n",
            )
            .unwrap();
            fs::write(dir.join("THIRD_PARTY_NOTICES.txt"), b"USER_LEGACY_NOTICES").unwrap();
            env.state.lock().unwrap().legacy_inno_location = Some(dir.clone());

            // Legacy update & repair MUST fail closed with OwnershipFailed preserving BOTH files!
            for mode in [
                TransactionMode::InPlaceUpdate,
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ] {
                let err = execute_zip_payload_transaction_in_env(
                    &base_req(dir.clone(), "0.2.0", mode),
                    &zip_v2,
                    &env,
                    TransactionFaultHooks::default(),
                    |_| {},
                )
                .expect_err(
                    "legacy Inno update/repair MUST NOT overwrite uncorroborated optional file",
                );
                assert_eq!(err.reason, ExitReason::OwnershipFailed);
                assert_eq!(err.rollback, RollbackDisposition::RolledBack);
                assert_eq!(
                    fs::read(dir.join("run-encoder-check.bat")).unwrap(),
                    b"echo USER_LEGACY_BAT\r\n"
                );
                assert_eq!(
                    fs::read(dir.join("THIRD_PARTY_NOTICES.txt")).unwrap(),
                    b"USER_LEGACY_NOTICES"
                );
            }

            // Legacy uninstall MUST remove Wisp + unins000.* while PRESERVING BOTH optional files with warnings!
            let rep = execute_uninstall_transaction_in_env(
                &UninstallRequest {
                    tx_id: generate_tx_id(),
                    target_dir: dir.clone(),
                    expected_install_id: None,
                    expected_target_binding: None,
                    silent: false,
                    exempt_parent: None,
                    remove_updates_cache: false,
                },
                &env,
            )
            .unwrap();
            assert!(!dir.join(PRIMARY_EXE_NAME).exists());
            assert!(!dir.join("unins000.exe").exists());
            assert_eq!(
                fs::read(dir.join("run-encoder-check.bat")).unwrap(),
                b"echo USER_LEGACY_BAT\r\n"
            );
            assert_eq!(
                fs::read(dir.join("THIRD_PARTY_NOTICES.txt")).unwrap(),
                b"USER_LEGACY_NOTICES"
            );
            assert!(
                rep.warnings
                    .iter()
                    .any(|w| w.contains("run-encoder-check.bat"))
                    && rep
                        .warnings
                        .iter()
                        .any(|w| w.contains("THIRD_PARTY_NOTICES.txt")),
                "legacy uninstall must warn about preserved optional files: {:?}",
                rep.warnings
            );
            let _ = fs::remove_dir_all(&base);
        }

        // ── 2. Schema-v1 Native: Update, Repair, AND Uninstall ──
        {
            let (base, env, dir) = make_isolated_sandbox("r9-b4-v1");
            fs::create_dir_all(&dir).unwrap();
            let mut pe_v1 = minimal_pe_x64_test_stub();
            pe_v1.extend_from_slice(b"V1_NATIVE");
            fs::write(dir.join(PRIMARY_EXE_NAME), &pe_v1).unwrap();
            fs::write(dir.join(MAINTENANCE_EXE_NAME), &pe_v1).unwrap();
            fs::write(dir.join("README.txt"), b"v1 readme").unwrap();
            fs::write(dir.join("LICENSE"), b"v1 license").unwrap();
            fs::write(dir.join("run-encoder-check.bat"), b"echo USER_V1_BAT\r\n").unwrap();
            fs::write(dir.join("THIRD_PARTY_NOTICES.txt"), b"USER_V1_NOTICES").unwrap();
            let v1_receipt = serde_json::json!({
                "schema_version": 1,
                "version": "0.1.0",
                "install_dir": dir.to_string_lossy(),
                "installed_at_utc": "2026-01-01T00:00:00Z",
                "autostart": false,
                "desktop_shortcut": false,
            });
            fs::write(
                dir.join(INSTALL_RECEIPT_FILENAME),
                serde_json::to_vec_pretty(&v1_receipt).unwrap(),
            )
            .unwrap();
            let reg_plan = env
                .plan_native_hkcu_registration(&dir, "0.1.0", 4096, false)
                .unwrap();
            env.apply_hkcu_registration_plan(&dir, "0.1.0", 4096, false, &reg_plan)
                .unwrap();

            for mode in [
                TransactionMode::InPlaceUpdate,
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ] {
                let err = execute_zip_payload_transaction_in_env(
                    &base_req(dir.clone(), "0.2.0", mode),
                    &zip_v2,
                    &env,
                    TransactionFaultHooks::default(),
                    |_| {},
                )
                .expect_err(
                    "schema-v1 update/repair MUST NOT overwrite uncorroborated optional file",
                );
                assert_eq!(err.reason, ExitReason::OwnershipFailed);
                assert_eq!(err.rollback, RollbackDisposition::RolledBack);
                assert_eq!(
                    fs::read(dir.join("run-encoder-check.bat")).unwrap(),
                    b"echo USER_V1_BAT\r\n"
                );
                assert_eq!(
                    fs::read(dir.join("THIRD_PARTY_NOTICES.txt")).unwrap(),
                    b"USER_V1_NOTICES"
                );
            }

            let parsed_v1 = read_and_validate_receipt(&dir).unwrap().unwrap();
            let rep = execute_uninstall_transaction_in_env(
                &UninstallRequest {
                    tx_id: generate_tx_id(),
                    target_dir: dir.clone(),
                    expected_install_id: Some(parsed_v1.install_id),
                    expected_target_binding: None,
                    silent: false,
                    exempt_parent: None,
                    remove_updates_cache: false,
                },
                &env,
            )
            .unwrap();
            assert!(!dir.join(PRIMARY_EXE_NAME).exists());
            assert!(!dir.join(INSTALL_RECEIPT_FILENAME).exists());
            assert_eq!(
                fs::read(dir.join("run-encoder-check.bat")).unwrap(),
                b"echo USER_V1_BAT\r\n"
            );
            assert_eq!(
                fs::read(dir.join("THIRD_PARTY_NOTICES.txt")).unwrap(),
                b"USER_V1_NOTICES"
            );
            assert!(
                rep.warnings
                    .iter()
                    .any(|w| w.contains("run-encoder-check.bat"))
                    && rep
                        .warnings
                        .iter()
                        .any(|w| w.contains("THIRD_PARTY_NOTICES.txt"))
            );
            let _ = fs::remove_dir_all(&base);
        }

        // ── 3. Portable: InPlaceUpdate, Setup, AND Repair ──
        {
            let (base, env, dir) = make_isolated_sandbox("r9-b4-portable");
            fs::create_dir_all(&dir).unwrap();
            let mut pe_p = minimal_pe_x64_test_stub();
            pe_p.extend_from_slice(b"PORTABLE_V1");
            fs::write(dir.join(PRIMARY_EXE_NAME), &pe_p).unwrap();
            fs::write(dir.join(MAINTENANCE_EXE_NAME), &pe_p).unwrap();
            fs::write(dir.join("README.txt"), b"portable readme").unwrap();
            fs::write(dir.join("LICENSE"), b"portable license").unwrap();
            fs::write(
                dir.join("run-encoder-check.bat"),
                b"echo USER_PORTABLE_BAT\r\n",
            )
            .unwrap();
            fs::write(
                dir.join("THIRD_PARTY_NOTICES.txt"),
                b"USER_PORTABLE_NOTICES",
            )
            .unwrap();

            for mode in [
                TransactionMode::InPlaceUpdate,
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ] {
                let err = execute_zip_payload_transaction_in_env(
                    &base_req(dir.clone(), "0.2.0", mode),
                    &zip_v2,
                    &env,
                    TransactionFaultHooks::default(),
                    |_| {},
                )
                .expect_err(
                    "portable update/setup/repair MUST NOT overwrite uncorroborated optional file",
                );
                assert_eq!(err.reason, ExitReason::OwnershipFailed);
                assert_eq!(err.rollback, RollbackDisposition::RolledBack);
                assert_eq!(
                    fs::read(dir.join("run-encoder-check.bat")).unwrap(),
                    b"echo USER_PORTABLE_BAT\r\n"
                );
                assert_eq!(
                    fs::read(dir.join("THIRD_PARTY_NOTICES.txt")).unwrap(),
                    b"USER_PORTABLE_NOTICES"
                );
            }
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round9_high1_quarantine_marker_loss_and_corrupt_or_mismatched_markers_never_allow_mixed_startup()
     {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R9_H1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R9_H1_V2", b"README v2");

        // ── Part A: 58% repair exit + external active marker deletion MUST reconstruct marker
        // BEFORE unlinking locator so subsequent startup NEVER reports NothingToRecover! ──
        {
            let (base, env, dir) = make_isolated_sandbox("r9-h1-marker-loss");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();

            let prev_req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
            let prev_tx = prev_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &prev_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace crash leaving mixed versions");
            let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
            crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt-ev").unwrap();

            let _ = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.2.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("interrupted repair at mid-replace");

            let key = &crate::manifest::sha256_hex_bytes(
                crate::paths::normalize_win_path_key(&dir).as_bytes(),
            )[..24];
            let active_marker = env
                .maintenance_root()
                .join("quarantine")
                .join(format!("active-{key}.json"));
            assert!(active_marker.is_file());
            // Simulate external loss of active quarantine marker!
            fs::remove_file(&active_marker).unwrap();

            // Recovery #1 MUST reconstruct `active-<dir_key>.json` BEFORE rolling back locator and
            // MUST return `RecoveryRequired`!
            let rec1 = recover_interrupted_transaction_in_env(&dir, &env)
                .expect_err("interrupted repair rollback MUST require follow-up --repair");
            assert_eq!(rec1.reason, ExitReason::RecoveryRequired);
            assert!(
                active_marker.is_file(),
                "active quarantine marker MUST be reconstructed durably before locator removal!"
            );

            // Subsequent startup AND recovery MUST STILL block with RecoveryRequired (NEVER NothingToRecover!)
            let start_err = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("mixed-version startup MUST stay blocked after marker loss!");
            assert_eq!(start_err.reason, ExitReason::RecoveryRequired);
            let rec2 = recover_interrupted_transaction_in_env(&dir, &env)
                .expect_err("subsequent recovery MUST STILL block with RecoveryRequired!");
            assert_eq!(rec2.reason, ExitReason::RecoveryRequired);

            // Follow-up `--repair` heals cleanly to v0.2.0!
            let ok = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.2.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            assert_eq!(ok.version, "0.2.0");
            assert!(!active_marker.exists());
            let _ = fs::remove_dir_all(&base);
        }

        // ── Part B: Committed repair MUST NOT discard corrupt or mismatched `active-<dir_key>.json`! ──
        {
            let (base, env, dir) = make_isolated_sandbox("r9-h1-marker-protect");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            fs::write(dir.join(TX_JOURNAL_FILENAME), b"{corrupt-loc").unwrap();

            let _ = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.2.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("post-commit crash");

            let key = &crate::manifest::sha256_hex_bytes(
                crate::paths::normalize_win_path_key(&dir).as_bytes(),
            )[..24];
            let active_marker = env
                .maintenance_root()
                .join("quarantine")
                .join(format!("active-{key}.json"));
            let orig_marker_bytes = fs::read(&active_marker).unwrap();

            // Subcase B1: Corrupt active marker -> MUST fail closed and preserve marker + journal!
            crate::paths::write_private_file_atomic(&active_marker, b"{corrupt-marker").unwrap();
            let err_corrupt = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("corrupt active marker MUST NOT be discarded");
            assert_eq!(err_corrupt.reason, ExitReason::RecoveryRequired);
            assert!(active_marker.is_file());
            assert!(dir.join(TX_JOURNAL_FILENAME).is_file());

            // Subcase B2: Mismatched `quarantine_id` -> MUST fail closed and preserve marker + journal!
            let mut mismatched: serde_json::Value =
                serde_json::from_slice(&orig_marker_bytes).unwrap();
            mismatched["quarantine_id"] = serde_json::Value::String(generate_tx_id());
            crate::paths::write_private_file_atomic(
                &active_marker,
                &serde_json::to_vec_pretty(&mismatched).unwrap(),
            )
            .unwrap();
            let err_mismatch = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("mismatched active marker MUST NOT be discarded");
            assert_eq!(err_mismatch.reason, ExitReason::RecoveryRequired);
            assert!(active_marker.is_file());
            assert!(dir.join(TX_JOURNAL_FILENAME).is_file());

            // Restore authentic marker -> cleanup succeeds cleanly!
            crate::paths::write_private_file_atomic(&active_marker, &orig_marker_bytes).unwrap();
            let ok = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env).unwrap();
            assert!(matches!(ok, RecoveryOutcome::CleanedCommitted { .. }));
            assert!(!active_marker.exists());
            assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round9_high2_direct_committed_cleanup_enforces_live_receipt_generation_and_preferences() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r9-h2-live-commit");
        let zip_v1 = make_release_zip(b"R9_H2_V1", b"README v1");

        let req = base_req(
            dir.clone(),
            "0.1.0",
            TransactionMode::Setup {
                autostart: false,
                desktop_shortcut: true,
                repair: false,
            },
        );
        let tx_id = req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &req,
            &zip_v1,
            &env,
            TransactionFaultHooks {
                simulate_crash_post_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("simulated post-commit crash");
        assert!(!env.has_owned_desktop_shortcut(&dir));
        assert!(env.snapshot_state().start_menu_shortcuts.is_empty());

        let receipt_path = dir.join(INSTALL_RECEIPT_FILENAME);
        let orig_receipt_bytes = fs::read(&receipt_path).unwrap();
        let orig_receipt: serde_json::Value = serde_json::from_slice(&orig_receipt_bytes).unwrap();
        let bak_dir = dir.join(format!(".wisp-bak-{tx_id}"));

        // 1. Missing receipt
        fs::remove_file(&receipt_path).unwrap();
        let err_missing = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
            .expect_err("missing receipt MUST block direct committed cleanup & shortcut sync");
        assert_eq!(err_missing.reason, ExitReason::OwnershipFailed);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
        assert!(bak_dir.is_dir());
        assert!(!env.has_owned_desktop_shortcut(&dir));
        assert!(env.snapshot_state().start_menu_shortcuts.is_empty());

        // 2. Changed install_id
        let mut bad_id = orig_receipt.clone();
        bad_id["install_id"] = serde_json::Value::String(generate_tx_id());
        fs::write(&receipt_path, serde_json::to_vec_pretty(&bad_id).unwrap()).unwrap();
        let err_id = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
            .expect_err("changed install_id MUST block direct committed cleanup");
        assert_eq!(err_id.reason, ExitReason::OwnershipFailed);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
        assert!(!env.has_owned_desktop_shortcut(&dir));

        // 3. Changed version
        let mut bad_ver = orig_receipt.clone();
        bad_ver["version"] = serde_json::Value::String("0.9.9".into());
        fs::write(&receipt_path, serde_json::to_vec_pretty(&bad_ver).unwrap()).unwrap();
        let err_ver = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
            .expect_err("changed version MUST block direct committed cleanup");
        assert_eq!(err_ver.reason, ExitReason::OwnershipFailed);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
        assert!(!env.has_owned_desktop_shortcut(&dir));

        // 4. Disabled desktop_shortcut preference
        let mut bad_pref = orig_receipt;
        bad_pref["desktop_shortcut"] = serde_json::Value::Bool(false);
        fs::write(&receipt_path, serde_json::to_vec_pretty(&bad_pref).unwrap()).unwrap();
        let err_pref = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
            .expect_err("disabled desktop_shortcut MUST block direct committed cleanup");
        assert_eq!(err_pref.reason, ExitReason::OwnershipFailed);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
        assert!(!env.has_owned_desktop_shortcut(&dir));
        assert!(env.snapshot_state().start_menu_shortcuts.is_empty());

        // Restore authentic committed receipt -> direct cleanup succeeds and creates shortcuts!
        fs::write(&receipt_path, &orig_receipt_bytes).unwrap();
        let ok = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env).unwrap();
        assert!(matches!(ok, RecoveryOutcome::CleanedCommitted { .. }));
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        assert!(env.has_owned_desktop_shortcut(&dir));
        assert!(!env.snapshot_state().start_menu_shortcuts.is_empty());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round9_high3_previous_schema_v3_journals_recover_and_finalize_cleanly() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R9_H3_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R9_H3_V2", b"README v2");

        let downgrade_to_c5e9759_v3 = |ev_path: &std::path::Path| {
            let mut val: serde_json::Value =
                serde_json::from_slice(&fs::read(ev_path).unwrap()).unwrap();
            let obj = val.as_object_mut().unwrap();
            obj.insert("schema_version".into(), serde_json::json!(3));
            obj.remove("committed_install_id");
            obj.remove("committed_receipt_sha256");
            obj.remove("expected_uninstall_digests");
            obj.remove("predecessor_cleanup_dirs");
            obj.remove("predecessor_cleanup_digests");
            obj.remove("rollback_completed");
            crate::paths::write_private_file_atomic(
                ev_path,
                &serde_json::to_vec_pretty(&val).unwrap(),
            )
            .unwrap();
        };

        // Case A: Interrupted `c5e9759` schema-v3 native update in `Integrating` -> rolls back cleanly!
        {
            let (base, env, dir) = make_isolated_sandbox("r9-h3-v3-int");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();

            let req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
            let tx_id = req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_after_hkcu_before_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("crash after HKCU");
            let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &tx_id).unwrap();
            downgrade_to_c5e9759_v3(&ev_path);

            let rec = recover_interrupted_transaction_in_env(&dir, &env)
                .expect("previous schema-v3 Integrating journal MUST remain recoverable!");
            assert!(matches!(rec, RecoveryOutcome::RolledBack { .. }));
            assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
            assert_eq!(
                read_and_validate_receipt(&dir).unwrap().unwrap().version,
                "0.1.0"
            );
            let _ = fs::remove_dir_all(&base);
        }

        // Case B: Committed `c5e9759` schema-v3 native update -> finalizes cleanly!
        {
            let (base, env, dir) = make_isolated_sandbox("r9-h3-v3-commit");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();

            let req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
            let tx_id = req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("post-commit crash");
            let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &tx_id).unwrap();
            downgrade_to_c5e9759_v3(&ev_path);

            let fin = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect("previous schema-v3 Committed journal MUST finalize cleanly!");
            assert!(matches!(fin, RecoveryOutcome::CleanedCommitted { .. }));
            assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
            assert_eq!(
                read_and_validate_receipt(&dir).unwrap().unwrap().version,
                "0.2.0"
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round9_medium1_committed_repair_restart_cleans_predecessor_backups() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r9-m1-pred-cleanup");
        let zip_v1 = make_release_zip(b"R9_M1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R9_M1_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        let prev_req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        let prev_tx = prev_req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &prev_req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("mid-replace crash");
        let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
        crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt-ev").unwrap();
        let prev_bak = dir.join(format!(".wisp-bak-{prev_tx}"));
        assert!(prev_bak.is_dir());

        // Abrupt 92% post-commit exit during `--repair`!
        let _ = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_post_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("abrupt post-commit exit");

        let key = &crate::manifest::sha256_hex_bytes(
            crate::paths::normalize_win_path_key(&dir).as_bytes(),
        )[..24];
        let active_marker = env
            .maintenance_root()
            .join("quarantine")
            .join(format!("active-{key}.json"));
        assert!(active_marker.is_file());
        assert!(prev_bak.is_dir());

        // Startup committed cleanup MUST clean locator, active marker, AND predecessor `.wisp-bak-<prev_tx>`!
        let fin = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
            .expect("startup committed cleanup after repair crash must succeed");
        assert!(matches!(fin, RecoveryOutcome::CleanedCommitted { .. }));
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        assert!(!active_marker.exists());
        assert!(
            !prev_bak.exists(),
            "startup committed cleanup MUST clean corroborated predecessor backup directory!"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round10_b1_uninstall_target_disappearing_during_replace_rolls_back_removed_files() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R10_B1_V1", b"README v1");

        // All four cases where an uninstall target disappears AFTER preflight (during Replacing):
        // previously removed/retired files MUST roll back cleanly without stranding recovery/repair!
        for (silent, deleted_file) in [
            (false, "README.txt"),
            (false, "run-encoder-check.bat"),
            (false, MAINTENANCE_EXE_NAME),
            (true, MAINTENANCE_EXE_NAME),
        ] {
            let (base, env, dir) =
                make_isolated_sandbox(&format!("r10-b1-{silent}-{deleted_file}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let r1 = read_and_validate_receipt(&dir).unwrap().unwrap();
            let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
            let orig_receipt = fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap();

            let err = crate::transaction::execute_uninstall_transaction_in_env_with_hooks(
                &UninstallRequest {
                    tx_id: generate_tx_id(),
                    target_dir: dir.clone(),
                    expected_install_id: Some(r1.install_id),
                    expected_target_binding: None,
                    silent,
                    exempt_parent: None,
                    remove_updates_cache: false,
                },
                &env,
                TransactionFaultHooks {
                    delete_file_before_replace_in_uninstall: Some(deleted_file),
                    ..Default::default()
                },
            )
            .expect_err("disappearing uninstall target must abort uninstall");
            assert_eq!(err.reason, ExitReason::OwnershipFailed);
            assert_eq!(
                err.rollback,
                RollbackDisposition::RolledBack,
                "silent={silent}, deleted={deleted_file}: previously moved files MUST roll back cleanly!"
            );
            assert_eq!(fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap(), orig_exe);
            assert_eq!(
                fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap(),
                orig_receipt
            );
            assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
            assert_eq!(
                recover_interrupted_transaction_in_env(&dir, &env).unwrap(),
                RecoveryOutcome::NothingToRecover
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round10_b2_rollback_preserves_post_interruption_local_edits_on_update_and_uninstall() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R10_B2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R10_B2_V2", b"README v2");

        // Case A: Interrupted Update + post-crash local edit to README.txt -> MUST NOT overwrite!
        {
            let (base, env, dir) = make_isolated_sandbox("r10-b2-update");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let _ = execute_zip_payload_transaction_in_env(
                &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_after_hkcu_before_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("crash after HKCU");

            let readme = dir.join("README.txt");
            fs::write(&readme, b"USER_POST_CRASH_UPDATE_EDIT").unwrap();
            let err = recover_interrupted_transaction_in_env(&dir, &env)
                .expect_err("update rollback MUST NOT silently overwrite post-crash user edit");
            assert_eq!(err.reason, ExitReason::RecoveryRequired);
            assert!(err.message.contains("README.txt"), "err={err:?}");
            assert_eq!(err.rollback, RollbackDisposition::IncompleteRollback);
            assert_eq!(fs::read(&readme).unwrap(), b"USER_POST_CRASH_UPDATE_EDIT");
            assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
            let _ = fs::remove_dir_all(&base);
        }

        // Case B: Interrupted Uninstall + post-crash user-created README.txt -> MUST NOT overwrite!
        {
            let (base, env, dir) = make_isolated_sandbox("r10-b2-uninstall");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let r1 = read_and_validate_receipt(&dir).unwrap().unwrap();
            let _ = crate::transaction::execute_uninstall_transaction_in_env_with_hooks(
                &UninstallRequest {
                    tx_id: generate_tx_id(),
                    target_dir: dir.clone(),
                    expected_install_id: Some(r1.install_id),
                    expected_target_binding: None,
                    silent: false,
                    exempt_parent: None,
                    remove_updates_cache: false,
                },
                &env,
                TransactionFaultHooks {
                    simulate_crash_after_hkcu_before_commit: true,
                    ..Default::default()
                },
            )
            .expect_err("crash in uninstall Integrating");

            let readme = dir.join("README.txt");
            fs::write(&readme, b"USER_POST_CRASH_UNINSTALL_FILE").unwrap();
            let err = recover_interrupted_transaction_in_env(&dir, &env)
                .expect_err("uninstall rollback MUST NOT overwrite post-crash user file");
            assert_eq!(err.reason, ExitReason::RecoveryRequired);
            assert!(err.message.contains("README.txt"), "err={err:?}");
            assert_eq!(err.rollback, RollbackDisposition::IncompleteRollback);
            assert_eq!(
                fs::read(&readme).unwrap(),
                b"USER_POST_CRASH_UNINSTALL_FILE"
            );
            assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round10_b3_stale_rollback_completed_checkpoint_revalidates_restored_destinations() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r10-b3-stale-ckpt");
        let zip_v1 = make_release_zip(b"R10_B3_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R10_B3_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();

        let req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        let tx_id = req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("mid-replace crash");

        let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &tx_id).unwrap();
        let mut ev: crate::recovery::TxEvidence =
            serde_json::from_slice(&fs::read(&ev_path).unwrap()).unwrap();
        ev.rollback_completed = true;
        crate::paths::write_private_file_atomic(&ev_path, &serde_json::to_vec_pretty(&ev).unwrap())
            .unwrap();
        // Remove backup files so only stale checkpoint + un-restored v0.2.0 exe remain:
        let bak_dir = dir.join(format!(".wisp-bak-{tx_id}"));
        let _ = fs::remove_file(bak_dir.join(PRIMARY_EXE_NAME));
        let _ = fs::remove_file(bak_dir.join(INSTALL_RECEIPT_FILENAME));

        // Case A: Stale checkpoint with DIFFERENT (v0.2.0) executable -> MUST fail closed!
        let err_a = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("stale rollback_completed with v0.2.0 exe MUST fail closed");
        assert_eq!(err_a.reason, ExitReason::RecoveryRequired);
        assert_eq!(err_a.rollback, RollbackDisposition::IncompleteRollback);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());

        // Case B: Stale checkpoint with MISSING executable -> MUST fail closed!
        fs::remove_file(dir.join(PRIMARY_EXE_NAME)).unwrap();
        let err_b = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("stale rollback_completed with missing exe MUST fail closed");
        assert_eq!(err_b.reason, ExitReason::RecoveryRequired);
        assert_eq!(err_b.rollback, RollbackDisposition::IncompleteRollback);
        assert!(dir.join(TX_JOURNAL_FILENAME).is_file());

        // Restoring authentic original v0.1.0 executable allows Phase B to complete cleanly!
        fs::write(dir.join(PRIMARY_EXE_NAME), &orig_exe).unwrap();
        let ok = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
        assert!(matches!(ok, RecoveryOutcome::RolledBack { .. }));
        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round10_b4_incompatible_active_quarantine_marker_blocks_startup_and_recovery() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r10-b4-marker-ver");
        let zip_v1 = make_release_zip(b"R10_B4_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R10_B4_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let prev_req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        let prev_tx = prev_req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &prev_req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("mid-replace crash");
        let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
        crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt-ev").unwrap();

        // Interrupt repair at 18% leaving mixed versions + active marker + no locator:
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.2.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |p| {
                    if p.percent == 18 {
                        panic!("abrupt exit at 18%");
                    }
                },
            );
        }));

        let key = &crate::manifest::sha256_hex_bytes(
            crate::paths::normalize_win_path_key(&dir).as_bytes(),
        )[..24];
        let active_marker = env
            .maintenance_root()
            .join("quarantine")
            .join(format!("active-{key}.json"));
        let orig_marker: serde_json::Value =
            serde_json::from_slice(&fs::read(&active_marker).unwrap()).unwrap();

        for mut bad in [
            {
                let mut m = orig_marker.clone();
                m["schema_version"] = serde_json::json!(99);
                m
            },
            {
                let mut m = orig_marker.clone();
                m["target_dir"] = serde_json::json!(r"C:\Other\Wisp");
                m
            },
            {
                let mut m = orig_marker.clone();
                m["target_dir_ntfs_id"]["file_index_low"] = serde_json::json!(999_999_999u32);
                m
            },
        ] {
            let _ = &mut bad;
            crate::paths::write_private_file_atomic(
                &active_marker,
                &serde_json::to_vec_pretty(&bad).unwrap(),
            )
            .unwrap();
            let err_start = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("incompatible active marker MUST block startup");
            assert_eq!(err_start.reason, ExitReason::RecoveryRequired);
            let err_rec = recover_interrupted_transaction_in_env(&dir, &env)
                .expect_err("incompatible active marker MUST block recovery");
            assert_eq!(err_rec.reason, ExitReason::RecoveryRequired);
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round10_h1_h2_h3_committed_checks_binary_verification_and_repair_reconciliation() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R10_H123_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R10_H123_V2", b"README v2");

        // H2 & H3: Oversized receipt, locked receipt, missing wisp.exe, missing wisp-maintenance.exe,
        // and old wisp.exe bytes MUST ALL block committed cleanup and shortcut creation!
        {
            let (base, env, dir) = make_isolated_sandbox("r10-h2-h3");
            let req = base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: true,
                    repair: false,
                },
            );
            let tx_id = req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("post-commit crash");
            let receipt_path = dir.join(INSTALL_RECEIPT_FILENAME);
            let orig_receipt = fs::read(&receipt_path).unwrap();
            let orig_exe = fs::read(dir.join(PRIMARY_EXE_NAME)).unwrap();
            let orig_maint = fs::read(dir.join(MAINTENANCE_EXE_NAME)).unwrap();
            let bak_dir = dir.join(format!(".wisp-bak-{tx_id}"));

            // H2a: Oversized 135KB receipt -> OwnershipFailed, preserves backup & journal!
            let mut oversized = orig_receipt.clone();
            oversized.extend(std::iter::repeat_n(b' ', 135_000));
            fs::write(&receipt_path, &oversized).unwrap();
            let err_ov = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("oversized receipt MUST fail committed cleanup");
            assert_eq!(err_ov.reason, ExitReason::OwnershipFailed);
            assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
            assert!(bak_dir.is_dir());
            assert!(!env.has_owned_desktop_shortcut(&dir));
            fs::write(&receipt_path, &orig_receipt).unwrap();

            // H2b: Exclusively locked receipt -> FilesystemFailed, preserves backup & journal!
            let lock = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&receipt_path)
                .unwrap();
            let err_lk = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("locked receipt MUST defer committed cleanup");
            assert_eq!(err_lk.reason, ExitReason::FilesystemFailed);
            assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
            assert!(bak_dir.is_dir());
            assert!(!env.has_owned_desktop_shortcut(&dir));
            drop(lock);

            // H3a: Missing wisp.exe with matching receipt -> OwnershipFailed, zero shortcuts!
            fs::remove_file(dir.join(PRIMARY_EXE_NAME)).unwrap();
            let err_no_exe = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("missing wisp.exe MUST block committed cleanup");
            assert_eq!(err_no_exe.reason, ExitReason::OwnershipFailed);
            assert!(!env.has_owned_desktop_shortcut(&dir));
            fs::write(dir.join(PRIMARY_EXE_NAME), &orig_exe).unwrap();

            // H3b: Missing wisp-maintenance.exe with matching receipt -> OwnershipFailed!
            fs::remove_file(dir.join(MAINTENANCE_EXE_NAME)).unwrap();
            let err_no_maint = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("missing wisp-maintenance.exe MUST block committed cleanup");
            assert_eq!(err_no_maint.reason, ExitReason::OwnershipFailed);
            assert!(!env.has_owned_desktop_shortcut(&dir));
            fs::write(dir.join(MAINTENANCE_EXE_NAME), &orig_maint).unwrap();

            // H3c: Old wisp.exe bytes with matching v0.2.0 receipt -> OwnershipFailed!
            let mut old_pe = minimal_pe_x64_test_stub();
            old_pe.extend_from_slice(b"OLD_V1_BYTES");
            fs::write(dir.join(PRIMARY_EXE_NAME), &old_pe).unwrap();
            let err_old_exe = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("old wisp.exe bytes MUST block committed cleanup");
            assert_eq!(err_old_exe.reason, ExitReason::OwnershipFailed);
            assert!(!env.has_owned_desktop_shortcut(&dir));
            fs::write(dir.join(PRIMARY_EXE_NAME), &orig_exe).unwrap();

            // Authentic live state cleans up cleanly!
            let ok = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env).unwrap();
            assert!(matches!(ok, RecoveryOutcome::CleanedCommitted { .. }));
            assert!(env.has_owned_desktop_shortcut(&dir));
            let _ = fs::remove_dir_all(&base);
        }

        // H1: ALL five committed receipt inconsistencies + missing binary MUST reconcile cleanly
        // via explicit `--repair` on independently verified owned installations!
        #[derive(Clone, Copy, Debug)]
        enum DivergeCase {
            MissingReceipt,
            CorruptReceipt,
            ChangedInstallId,
            ChangedVersion,
            DisabledDesktopPref,
            MissingPrimaryExe,
        }
        for case in [
            DivergeCase::MissingReceipt,
            DivergeCase::CorruptReceipt,
            DivergeCase::ChangedInstallId,
            DivergeCase::ChangedVersion,
            DivergeCase::DisabledDesktopPref,
            DivergeCase::MissingPrimaryExe,
        ] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r10-h1-{case:?}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: true,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let _ = execute_zip_payload_transaction_in_env(
                &base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate),
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("post-commit crash");

            let receipt_path = dir.join(INSTALL_RECEIPT_FILENAME);
            let mut r_json: serde_json::Value =
                serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
            match case {
                DivergeCase::MissingReceipt => fs::remove_file(&receipt_path).unwrap(),
                DivergeCase::CorruptReceipt => fs::write(&receipt_path, b"{corrupt-json").unwrap(),
                DivergeCase::ChangedInstallId => {
                    r_json["install_id"] = serde_json::json!(generate_tx_id());
                    fs::write(&receipt_path, serde_json::to_vec_pretty(&r_json).unwrap()).unwrap();
                }
                DivergeCase::ChangedVersion => {
                    r_json["version"] = serde_json::json!("0.9.9");
                    fs::write(&receipt_path, serde_json::to_vec_pretty(&r_json).unwrap()).unwrap();
                }
                DivergeCase::DisabledDesktopPref => {
                    r_json["desktop_shortcut"] = serde_json::json!(false);
                    fs::write(&receipt_path, serde_json::to_vec_pretty(&r_json).unwrap()).unwrap();
                }
                DivergeCase::MissingPrimaryExe => {
                    fs::remove_file(dir.join(PRIMARY_EXE_NAME)).unwrap();
                }
            }

            // Ordinary startup MUST remain blocked:
            let st_err = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env)
                .expect_err("ordinary startup must block on diverged committed state");
            assert_eq!(st_err.reason, ExitReason::OwnershipFailed);

            // Explicit `--repair` MUST reconcile cleanly!
            let rep = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.2.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap_or_else(|e| panic!("explicit --repair failed for {case:?}: {e}"));
            assert_eq!(rep.version, "0.2.0");
            assert!(!crate::recovery::probe_has_tx_journal_in_env(&dir, &env).unwrap());
            assert_eq!(
                read_and_validate_receipt(&dir).unwrap().unwrap().version,
                "0.2.0"
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round10_h4_interrupted_first_install_before_locator_recovers_instead_of_foreign_non_empty() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R10_H4_V1", b"README v1");

        for (before_own_records, retry_repair) in
            [(true, false), (true, true), (false, false), (false, true)]
        {
            let (base, env, dir) =
                make_isolated_sandbox(&format!("r10-h4-{before_own_records}-{retry_repair}"));
            let first_req = base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            );
            let tx1 = first_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &first_req,
                &zip_v1,
                &env,
                TransactionFaultHooks {
                    simulate_abrupt_exit_after_temp_dirs_before_own_records: before_own_records,
                    simulate_abrupt_exit_after_own_records_before_locator: !before_own_records,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("simulated abrupt first-install exit before locator");
            assert!(dir.join(format!(".wisp-stage-{tx1}")).is_dir());
            assert!(dir.join(format!(".wisp-bak-{tx1}")).is_dir());
            assert!(!dir.join(TX_JOURNAL_FILENAME).exists());

            // Subsequent Setup (both normal AND --repair!) MUST recover abandoned prep dirs and succeed!
            let ok = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: retry_repair,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap_or_else(|e| {
                panic!(
                    "retry setup (before_own={before_own_records}, repair={retry_repair}) failed: {e}"
                )
            });
            assert_eq!(ok.version, "0.1.0");
            assert!(!dir.join(format!(".wisp-stage-{tx1}")).exists());
            assert!(!dir.join(format!(".wisp-bak-{tx1}")).exists());
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round10_h5_relocated_maintenance_root_clears_verified_owned_temp_dir_record() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env1, dir) = make_isolated_sandbox("r10-h5-reloc");
        let zip_v1 = make_release_zip(b"R10_H5_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R10_H5_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env1,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        let prev_req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
        let prev_tx = prev_req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &prev_req,
            &zip_v2,
            &env1,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("mid-replace crash");
        let prev_ev = crate::recovery::tx_evidence_path_in_env(&env1, &prev_tx).unwrap();
        crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt-ev").unwrap();

        let _ = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.2.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env1,
            TransactionFaultHooks {
                simulate_crash_post_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("post-commit crash");

        // Relocate ALL maintenance metadata to a brand-new root (`env-relocated\maintenance`)!
        let old_maint = env1.maintenance_root();
        let new_root = base.join("env-relocated");
        let new_maint = new_root.join("maintenance");
        fn copy_dir_recursive(src: &std::path::Path, dst: &std::path::Path) {
            crate::paths::create_private_dir(dst, false).unwrap();
            for entry in fs::read_dir(src).unwrap() {
                let entry = entry.unwrap();
                let sp = entry.path();
                let dp = dst.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_dir_recursive(&sp, &dp);
                } else {
                    crate::paths::write_private_file_atomic(&dp, &fs::read(&sp).unwrap()).unwrap();
                }
            }
        }
        copy_dir_recursive(&old_maint, &new_maint);
        let relocated_own_rec = new_maint
            .join("owned-temp-dirs")
            .join(format!("{prev_tx}-bak.json"));
        assert!(relocated_own_rec.is_file());

        let env2 = IsolatedTestEnv::new(new_root);
        *env2.state.lock().unwrap() = env1.snapshot_state();
        let fin = crate::recovery::cleanup_committed_journal_only_in_env(&dir, &env2).unwrap();
        assert!(matches!(fin, RecoveryOutcome::CleanedCommitted { .. }));
        assert!(!dir.join(format!(".wisp-bak-{prev_tx}")).exists());
        assert!(
            !relocated_own_rec.exists(),
            "relocated OwnedTempDirRecord MUST be derived from current maintenance_root and removed!"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round10_m1_temporary_predecessor_locks_queue_and_complete_cleanup_after_unlock() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R10_M1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R10_M1_V2", b"README v2");

        for (label, share_mode) in [("shared", 1u32), ("exclusive", 0u32)] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r10-m1-{label}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let prev_req = base_req(dir.clone(), "0.2.0", TransactionMode::InPlaceUpdate);
            let prev_tx = prev_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &prev_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace crash");
            let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
            crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt-ev").unwrap();

            let prev_bak = dir.join(format!(".wisp-bak-{prev_tx}"));
            let prev_bak_exe = prev_bak.join(PRIMARY_EXE_NAME);
            let lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(share_mode)
                .open(&prev_bak_exe)
                .expect("lock predecessor backup exe");

            let rep = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.2.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap_or_else(|e| panic!("repair under {label} predecessor lock failed: {e}"));
            assert_eq!(rep.version, "0.2.0");
            assert!(
                prev_bak.is_dir(),
                "{label}: locked predecessor backup remains while locked"
            );

            // Release lock -> subsequent recovery MUST drain PendingPredecessorCleanupRecord and
            // remove `.wisp-bak-<prev_tx>` completely!
            drop(lock);
            let rec = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
            assert_eq!(rec, RecoveryOutcome::NothingToRecover);
            assert!(
                !prev_bak.exists(),
                "{label}: unlocked predecessor backup MUST be removed on retry recovery!"
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round11_b1_delete_retry_preserves_saved_local_edit_on_planned_add() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pe_v1 = make_pe_with_marker(b"R11_B1_V1");
        let pe_v2 = make_pe_with_marker(b"R11_B1_V2");
        let zip_v1 = crate::archive::build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe_v1),
            (MAINTENANCE_EXE_NAME, &pe_v1),
            ("LICENSE", b"fixture"),
            ("README.txt", b"fixture 1"),
            ("run-encoder-check.bat", b"@echo off"),
        ]);
        let zip_v2 = crate::archive::build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe_v2),
            (MAINTENANCE_EXE_NAME, &pe_v1),
            ("LICENSE", b"fixture"),
            ("README.txt", b"fixture 2"),
            ("run-encoder-check.bat", b"@echo off"),
            ("THIRD_PARTY_NOTICES.txt", b"added note"),
        ]);

        for case in ["plain", "before", "waitonly", "during"] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-b1-{case}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: true,
                        desktop_shortcut: true,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();

            let up_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let up_tx = up_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &up_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_after_hkcu_before_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("crash after HKCU before commit");

            let note = dir.join("THIRD_PARTY_NOTICES.txt");
            let backup_exe = dir
                .join(format!(".wisp-bak-{up_tx}"))
                .join(PRIMARY_EXE_NAME);
            assert_eq!(fs::read(&note).unwrap(), b"added note");
            let local_edit = b"local annotation saved during retry";
            if case == "before" {
                fs::write(&note, local_edit).unwrap();
            }

            let worker = if case == "waitonly" || case == "during" {
                // Hold reader with FILE_SHARE_READ | FILE_SHARE_WRITE (NO FILE_SHARE_DELETE) so
                // delete waits while a concurrent write can succeed!
                let h = fs::OpenOptions::new()
                    .read(true)
                    .share_mode(3)
                    .open(&note)
                    .expect("hold reader without FILE_SHARE_DELETE");
                let note_path = note.clone();
                let do_edit = case == "during";
                let started = std::time::Instant::now();
                Some(std::thread::spawn(move || {
                    while backup_exe.is_file() && started.elapsed() < Duration::from_secs(3) {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    std::thread::sleep(Duration::from_millis(250));
                    if do_edit {
                        fs::write(&note_path, local_edit).unwrap();
                        assert_eq!(fs::read(&note_path).unwrap(), local_edit);
                    }
                    drop(h);
                }))
            } else {
                None
            };

            let res = recover_interrupted_transaction_in_env(&dir, &env)
                .unwrap_or_else(|e| panic!("{case}: rollback failed: {e}"));
            if let Some(w) = worker {
                w.join().unwrap();
            }
            match case {
                "plain" | "waitonly" => {
                    assert!(
                        matches!(
                            res,
                            RecoveryOutcome::RolledBack {
                                removed_added_files: 1,
                                ..
                            }
                        ),
                        "{case}: unmodified planned add should be removed: {res:?}"
                    );
                    assert!(
                        !note.exists(),
                        "{case}: unmodified added note should be gone"
                    );
                }
                "before" | "during" => {
                    assert!(
                        matches!(
                            res,
                            RecoveryOutcome::RolledBack {
                                removed_added_files: 0,
                                ..
                            }
                        ),
                        "{case}: locally edited planned add must NOT be removed: {res:?}"
                    );
                    assert_eq!(
                        fs::read(&note).unwrap(),
                        local_edit,
                        "{case}: saved local edit MUST be preserved intact!"
                    );
                }
                _ => unreachable!(),
            }
            assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round11_b2_missing_active_marker_blocks_mixed_startup_and_heals_on_repair() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r11-b2-markerloss");
        let zip_v1 = make_release_zip(b"R11_B2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R11_B2_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        let bad_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
        let bad_tx = bad_req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &bad_req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("mid-replace crash");
        let bad_ev = crate::recovery::tx_evidence_path_in_env(&env, &bad_tx).unwrap();
        crate::paths::write_private_file_atomic(&bad_ev, b"{damaged").unwrap();

        // Interrupt replacement --repair BEFORE replacement locator is persisted (after temp dirs).
        let _ = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.1",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_abrupt_exit_after_temp_dirs_before_own_records: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("abrupt repair exit before replacement locator");

        assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
        assert!(
            dir.join(REPAIR_QUARANTINE_SENTINEL_FILENAME).is_file(),
            "in-directory quarantine sentinel must exist before locator removal"
        );
        let q_dir = env.maintenance_root().join("quarantine");
        let active_marker = fs::read_dir(&q_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("active-")
            })
            .expect("active marker exists");

        // Simulate external loss of `active-<dir_key>.json` while permanent manifest + dir sentinel exist.
        fs::remove_file(&active_marker).unwrap();

        assert!(
            probe_has_tx_journal_in_env(&dir, &env).unwrap(),
            "fast probe MUST detect unresolved quarantine via directory sentinel!"
        );
        assert_eq!(
            cleanup_committed_journal_only_in_env(&dir, &env)
                .unwrap_err()
                .reason,
            ExitReason::RecoveryRequired,
            "startup MUST block mixed executable+receipt when active marker is missing!"
        );
        assert_eq!(
            recover_interrupted_transaction_in_env(&dir, &env)
                .unwrap_err()
                .reason,
            ExitReason::RecoveryRequired
        );

        // Follow-up explicit --repair MUST reconcile via sentinel + permanent manifest, heal
        // completely, remove predecessor backup, retire BOTH markers, and mark manifest completed!
        let repaired = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.1",
                TransactionMode::Setup {
                    autostart: true,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect("follow-up --repair must succeed");
        assert_eq!(repaired.version, "0.1.1");
        assert!(!dir.join(format!(".wisp-bak-{bad_tx}")).exists());
        assert!(!dir.join(REPAIR_QUARANTINE_SENTINEL_FILENAME).exists());
        assert!(!active_marker.exists());
        assert!(!probe_has_tx_journal_in_env(&dir, &env).unwrap());
        assert_eq!(
            cleanup_committed_journal_only_in_env(&dir, &env).unwrap(),
            RecoveryOutcome::NothingToRecover
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round11_b3_exclusive_lock_on_planned_add_checkpoint_retains_evidence() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R11_B3_V1", b"README v1");

        for case in ["control", "visible", "exclusive", "edited"] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-b3-{case}"));
            let req = base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            );
            let tx_id = req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &req,
                &zip_v1,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace first-install crash");

            let exe = dir.join(PRIMARY_EXE_NAME);
            let loc = dir.join(TX_JOURNAL_FILENAME);
            let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &tx_id).unwrap();
            let added_exe_bytes = fs::read(&exe).unwrap();

            // Lock locator during first rollback so Phase A checkpoints `rollback_completed=true`
            // and removes `wisp.exe`, then Phase B fails removing locator.
            let loc_lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&loc)
                .unwrap();
            let first = recover_interrupted_transaction_in_env(&dir, &env).unwrap_err();
            assert_eq!(first.rollback, RollbackDisposition::IncompleteRollback);
            drop(loc_lock);
            assert!(!exe.exists());

            let lock_guard = match case {
                "control" => None,
                "visible" => {
                    fs::write(&exe, &added_exe_bytes).unwrap();
                    None
                }
                "exclusive" => {
                    fs::write(&exe, &added_exe_bytes).unwrap();
                    Some(
                        fs::OpenOptions::new()
                            .read(true)
                            .share_mode(0)
                            .open(&exe)
                            .unwrap(),
                    )
                }
                "edited" => {
                    fs::write(&exe, b"completely different user file").unwrap();
                    None
                }
                _ => unreachable!(),
            };

            let retry = recover_interrupted_transaction_in_env(&dir, &env);
            drop(lock_guard);
            match case {
                "control" | "edited" => {
                    assert!(
                        matches!(retry, Ok(RecoveryOutcome::RolledBack { .. })),
                        "{case}: expected RolledBack, got {retry:?}"
                    );
                    assert!(!loc.exists() && !ev_path.exists());
                }
                "visible" | "exclusive" => {
                    let err = retry.expect_err(&format!(
                        "{case}: MUST refuse retiring evidence when planned add is present or locked!"
                    ));
                    assert_eq!(err.reason, ExitReason::RecoveryRequired);
                    assert_eq!(err.rollback, RollbackDisposition::IncompleteRollback);
                    assert!(
                        loc.exists() && ev_path.exists(),
                        "{case}: locator & evidence MUST be preserved!"
                    );
                    assert_eq!(
                        cleanup_committed_journal_only_in_env(&dir, &env)
                            .unwrap_err()
                            .reason,
                        ExitReason::RecoveryRequired
                    );
                }
                _ => unreachable!(),
            }
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round11_b4_committed_recovery_pins_verified_files_across_cleanup() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RacingMoveEnv<'a> {
            inner: &'a IsolatedTestEnv,
            dir: &'a Path,
            tx_id: &'a str,
            target_file: &'a str,
            attempted: AtomicBool,
            move_succeeded: AtomicBool,
        }

        impl crate::env::OsIntegrationEnv for RacingMoveEnv<'_> {
            fn maintenance_root(&self) -> PathBuf {
                let stage = self.dir.join(format!(".wisp-stage-{}", self.tx_id));
                let backup = self.dir.join(format!(".wisp-bak-{}", self.tx_id));
                if !stage.exists()
                    && backup.is_dir()
                    && self.dir.join(TX_JOURNAL_FILENAME).exists()
                    && !self.attempted.swap(true, Ordering::AcqRel)
                {
                    let moved = fs::rename(
                        self.dir.join(self.target_file),
                        self.dir
                            .parent()
                            .unwrap()
                            .join(format!("held-{}", self.target_file)),
                    )
                    .is_ok();
                    self.move_succeeded.store(moved, Ordering::Release);
                }
                self.inner.maintenance_root()
            }
            fn updates_root(&self) -> PathBuf {
                self.inner.updates_root()
            }
            fn logs_root(&self) -> PathBuf {
                self.inner.logs_root()
            }
            fn is_process_elevated(&self) -> Result<bool, InstallError> {
                self.inner.is_process_elevated()
            }
            fn read_native_install_location(&self) -> Option<PathBuf> {
                self.inner.read_native_install_location()
            }
            fn read_native_uninstall_string(&self) -> Option<String> {
                self.inner.read_native_uninstall_string()
            }
            fn read_legacy_inno_install_location(&self) -> Option<PathBuf> {
                self.inner.read_legacy_inno_install_location()
            }
            fn is_autostart_registered_for_dir(&self, install_dir: &Path) -> bool {
                self.inner.is_autostart_registered_for_dir(install_dir)
            }
            fn has_owned_desktop_shortcut(&self, install_dir: &Path) -> bool {
                self.inner.has_owned_desktop_shortcut(install_dir)
            }
            fn capture_hkcu_snapshot(&self) -> Result<crate::registry::HkcuSnapshot, InstallError> {
                self.inner.capture_hkcu_snapshot()
            }
            fn plan_native_hkcu_registration(
                &self,
                install_dir: &Path,
                version: &str,
                installed_bytes: u64,
                autostart: bool,
            ) -> Result<crate::registry::HkcuMutationPlan, InstallError> {
                self.inner.plan_native_hkcu_registration(
                    install_dir,
                    version,
                    installed_bytes,
                    autostart,
                )
            }
            fn plan_owned_hkcu_removal(
                &self,
                install_dir: &Path,
            ) -> Result<crate::registry::HkcuMutationPlan, InstallError> {
                self.inner.plan_owned_hkcu_removal(install_dir)
            }
            fn restore_hkcu_snapshot(
                &self,
                snap: &crate::registry::HkcuSnapshot,
            ) -> Result<(), InstallError> {
                self.inner.restore_hkcu_snapshot(snap)
            }
            fn restore_hkcu_mutations(
                &self,
                install_dir: &Path,
                is_uninstall: bool,
                plan: &crate::registry::HkcuMutationPlan,
                fallback_snap: &crate::registry::HkcuSnapshot,
            ) -> Result<(), InstallError> {
                self.inner
                    .restore_hkcu_mutations(install_dir, is_uninstall, plan, fallback_snap)
            }
            fn apply_hkcu_registration_plan(
                &self,
                install_dir: &Path,
                version: &str,
                installed_bytes: u64,
                autostart: bool,
                plan: &crate::registry::HkcuMutationPlan,
            ) -> Result<(), InstallError> {
                self.inner.apply_hkcu_registration_plan(
                    install_dir,
                    version,
                    installed_bytes,
                    autostart,
                    plan,
                )
            }
            fn apply_hkcu_removal_plan(
                &self,
                install_dir: &Path,
                plan: &crate::registry::HkcuMutationPlan,
            ) -> Result<(), InstallError> {
                self.inner.apply_hkcu_removal_plan(install_dir, plan)
            }
            fn register_native_hkcu(
                &self,
                install_dir: &Path,
                version: &str,
                installed_bytes: u64,
                autostart: bool,
            ) -> Result<(), InstallError> {
                self.inner
                    .register_native_hkcu(install_dir, version, installed_bytes, autostart)
            }
            fn remove_legacy_inno_registration_if_owned(
                &self,
                install_dir: &Path,
            ) -> Result<(), InstallError> {
                self.inner
                    .remove_legacy_inno_registration_if_owned(install_dir)
            }
            fn remove_owned_hkcu_entries(&self, install_dir: &Path) -> Result<(), InstallError> {
                self.inner.remove_owned_hkcu_entries(install_dir)
            }
            fn sync_install_shortcuts(
                &self,
                install_dir: &Path,
                committed_files: &[crate::manifest::InstalledFileRecord],
                desktop_shortcut: bool,
            ) -> Result<Vec<String>, InstallError> {
                self.inner
                    .sync_install_shortcuts(install_dir, committed_files, desktop_shortcut)
            }
            fn remove_owned_shortcuts(
                &self,
                install_dir: &Path,
            ) -> Result<Vec<String>, InstallError> {
                self.inner.remove_owned_shortcuts(install_dir)
            }
        }

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R11_B4_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R11_B4_V2", b"README v2");

        for target_file in [
            PRIMARY_EXE_NAME,
            MAINTENANCE_EXE_NAME,
            INSTALL_RECEIPT_FILENAME,
        ] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-b4-{target_file}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: true,
                        desktop_shortcut: true,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();

            let up_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let up_tx = up_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &up_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("post-commit crash");

            let racing = RacingMoveEnv {
                inner: &env,
                dir: &dir,
                tx_id: &up_tx,
                target_file,
                attempted: AtomicBool::new(false),
                move_succeeded: AtomicBool::new(false),
            };
            let res = cleanup_committed_journal_only_in_env(&dir, &racing).unwrap();
            assert!(matches!(res, RecoveryOutcome::CleanedCommitted { .. }));
            assert!(
                racing.attempted.load(Ordering::Acquire),
                "{target_file}: race hook must have fired after stage removal"
            );
            assert!(
                !racing.move_succeeded.load(Ordering::Acquire),
                "{target_file}: pinned verified handle MUST block external rename/move during committed cleanup!"
            );
            assert!(dir.join(target_file).is_file());
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round11_h1_h2_l1_prep_intent_locator_tmp_recreated_dir_and_created_flag() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R11_H1_V1", b"README v1");

        // 1. L1 (`prepstate`): newly created install dir preserves `created_install_dir=true` and
        //    removes the empty created dir on recovery; pre-existing dir stays intact!
        for existed_before in [false, true] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-l1-{existed_before}"));
            if existed_before {
                fs::create_dir_all(&dir).unwrap();
            }
            let _ = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks {
                    simulate_abrupt_exit_after_own_records_before_locator: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("pre-locator abrupt exit");
            let rec = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
            assert!(matches!(rec, RecoveryOutcome::RolledBack { .. }));
            assert_eq!(
                dir.exists(),
                existed_before,
                "existed_before={existed_before}: target dir retention must match initial state"
            );
            let _ = fs::remove_dir_all(&base);
        }

        // 2. H1 (`atomicexit` / `precopy`): complete or truncated `.wisp-tmp-<hex>.tmp` matching
        //    recorded locator prefix recovers cleanly, while foreign `.wisp-tmp-<hex>.tmp` is preserved!
        for case in ["complete-temp", "partial-temp", "foreign-temp"] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-h1-{case}"));
            let req = base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            );
            let tx_id = req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &req,
                &zip_v1,
                &env,
                TransactionFaultHooks {
                    simulate_abrupt_exit_after_own_records_before_locator: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("pre-locator abrupt exit");

            let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
            let locator = crate::transaction::TxLocator {
                schema_version: 3,
                tx_id: tx_id.clone(),
                operation: crate::transaction::TxOperation::Install,
                target_dir: dir.to_string_lossy().into_owned(),
                target_dir_ntfs_id: dir_id,
                expected_install_id: None,
                started_at_utc: crate::identity::now_utc_iso8601(),
            };
            let loc_json = serde_json::to_string_pretty(&locator).unwrap();
            let tmp_name = format!(".wisp-tmp-{}.tmp", crate::paths::generate_tx_id());
            let _ = crate::recovery::update_prep_intent_for_locator_write(
                &env, &tx_id, &dir, dir_id, true, &tmp_name, &loc_json,
            )
            .unwrap();
            let scratch = dir.join(&tmp_name);
            match case {
                "complete-temp" => fs::write(&scratch, loc_json.as_bytes()).unwrap(),
                "partial-temp" => fs::write(&scratch, &loc_json.as_bytes()[..15]).unwrap(),
                "foreign-temp" => fs::write(&scratch, b"unrelated user scratch file").unwrap(),
                _ => unreachable!(),
            }

            let next = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            );
            if case == "foreign-temp" {
                assert_eq!(next.unwrap_err().reason, ExitReason::OwnershipFailed);
                assert_eq!(fs::read(&scratch).unwrap(), b"unrelated user scratch file");
            } else {
                assert!(
                    next.is_ok(),
                    "{case}: abandoned locator temp file must recover cleanly: {next:?}"
                );
                assert!(dir.join(PRIMARY_EXE_NAME).is_file());
                assert!(!scratch.exists());
            }
            let _ = fs::remove_dir_all(&base);
        }

        // 3. H2 (`recreate`): moving aside abandoned prep dir and recreating a brand-new EMPTY dir
        //    at the same path recovers cleanly for both normal setup and --repair!
        for repair in [false, true] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-h2-recreate-{repair}"));
            let _ = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks {
                    simulate_abrupt_exit_after_own_records_before_locator: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("pre-locator abrupt exit");
            let old_moved = base.join("moved-aside");
            fs::rename(&dir, &old_moved).unwrap();
            crate::paths::create_private_dir(&dir, true).unwrap();
            let res = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            );
            assert!(
                res.is_ok(),
                "repair={repair}: recreated empty directory must NOT be permanently blocked: {res:?}"
            );
            assert!(
                old_moved.is_dir(),
                "moved-aside directory must remain untouched"
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round11_h3_latecommit_receipt_divergence_after_backup_removed_repairs_cleanly() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R11_H3_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R11_H3_V2", b"README v2");

        for case in [
            "missing",
            "changed-id",
            "bad-json",
            "preference",
            "version",
            "big",
        ] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-h3-late-{case}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: true,
                        desktop_shortcut: true,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let up_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let up_tx = up_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &up_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("post-commit crash");

            // Lock locator during first recovery so backup dir is removed while journal remains!
            let loc = dir.join(TX_JOURNAL_FILENAME);
            let loc_lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&loc)
                .unwrap();
            let first = cleanup_committed_journal_only_in_env(&dir, &env).unwrap_err();
            assert_eq!(first.reason, ExitReason::FilesystemFailed);
            drop(loc_lock);
            assert!(loc.exists());
            assert!(!dir.join(format!(".wisp-bak-{up_tx}")).exists());

            let receipt_path = dir.join(INSTALL_RECEIPT_FILENAME);
            match case {
                "missing" => fs::remove_file(&receipt_path).unwrap(),
                "bad-json" => fs::write(&receipt_path, b"{malformed").unwrap(),
                "big" => fs::write(&receipt_path, vec![b'x'; 135_000]).unwrap(),
                "changed-id" | "preference" | "version" => {
                    let mut r: serde_json::Value =
                        serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
                    match case {
                        "changed-id" => {
                            r["install_id"] = serde_json::json!(crate::paths::generate_tx_id());
                        }
                        "preference" => r["desktop_shortcut"] = serde_json::json!(false),
                        "version" => r["version"] = serde_json::json!("0.1.8"),
                        _ => unreachable!(),
                    }
                    fs::write(&receipt_path, serde_json::to_vec(&r).unwrap()).unwrap();
                }
                _ => unreachable!(),
            }

            // Normal startup & recovery MUST refuse all 6 cases and keep journal intact!
            assert!(cleanup_committed_journal_only_in_env(&dir, &env).is_err());
            assert!(loc.exists());

            // Explicit --repair MUST reconcile the 5 bounded cases and STILL refuse `big` (>128 KiB)!
            let rep = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: true,
                        desktop_shortcut: true,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            );
            if case == "big" {
                let err = rep.unwrap_err();
                assert_eq!(err.reason, ExitReason::OwnershipFailed);
                assert_eq!(err.rollback, RollbackDisposition::NotMutated);
                assert!(
                    loc.exists(),
                    "oversized receipt must retain journal untouched"
                );
            } else {
                assert!(
                    rep.is_ok(),
                    "{case}: explicit --repair MUST reconcile post-backup committed divergence: {rep:?}"
                );
                assert!(!loc.exists());
                assert_eq!(
                    cleanup_committed_journal_only_in_env(&dir, &env).unwrap(),
                    RecoveryOutcome::NothingToRecover
                );
            }
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round11_h4_portable_committed_recovery_verifies_live_payload_files() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pe_v1 = make_pe_with_marker(b"R11_H4_V1");
        let pe_v2 = make_pe_with_marker(b"R11_H4_V2");
        let zip_v1 = crate::archive::build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe_v1),
            (MAINTENANCE_EXE_NAME, &pe_v1),
            ("LICENSE", b"fixture"),
            ("README.txt", b"fixture 1"),
        ]);
        let zip_v2 = crate::archive::build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe_v2),
            (MAINTENANCE_EXE_NAME, &pe_v1),
            ("LICENSE", b"fixture"),
            ("README.txt", b"fixture 2"),
        ]);

        for case in ["normal", "missing", "old", "changed-license"] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-h4-port-{case}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            // Convert to PortableOnly (no receipt, no HKCU).
            fs::remove_file(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap();
            env.state.lock().unwrap().hkcu = Default::default();

            let up_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let up_tx = up_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &up_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("portable post-commit crash");

            match case {
                "normal" => {}
                "missing" => fs::remove_file(dir.join(PRIMARY_EXE_NAME)).unwrap(),
                "old" => fs::write(dir.join(PRIMARY_EXE_NAME), &pe_v1).unwrap(),
                "changed-license" => fs::write(dir.join("LICENSE"), b"tampered").unwrap(),
                _ => unreachable!(),
            }

            let res = cleanup_committed_journal_only_in_env(&dir, &env);
            let backup_exe = dir
                .join(format!(".wisp-bak-{up_tx}"))
                .join(PRIMARY_EXE_NAME);
            if case == "normal" {
                assert!(matches!(res, Ok(RecoveryOutcome::CleanedCommitted { .. })));
                assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
                assert!(!backup_exe.exists());
            } else {
                assert_eq!(
                    res.unwrap_err().reason,
                    ExitReason::OwnershipFailed,
                    "{case}: portable committed recovery MUST verify live required files!"
                );
                assert!(dir.join(TX_JOURNAL_FILENAME).exists());
                assert!(backup_exe.exists());
            }
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round11_h5_stale_rollback_checkpoint_recovers_via_explicit_repair() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R11_H5_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R11_H5_V2", b"README v2");

        for case in [
            "late-missing",
            "stale-checkpoint",
            "late-receipt",
            "inconsistent-flag",
        ] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-h5-chk-{case}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: true,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let up_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let up_tx = up_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &up_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace crash");

            let loc = dir.join(TX_JOURNAL_FILENAME);
            let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &up_tx).unwrap();
            if case == "inconsistent-flag" {
                let mut ev: serde_json::Value =
                    serde_json::from_slice(&fs::read(&ev_path).unwrap()).unwrap();
                ev["rollback_completed"] = serde_json::json!(true);
                crate::paths::write_private_file_atomic(
                    &ev_path,
                    &serde_json::to_vec(&ev).unwrap(),
                )
                .unwrap();
            } else {
                let loc_lock = fs::OpenOptions::new()
                    .read(true)
                    .share_mode(1)
                    .open(&loc)
                    .unwrap();
                let first = recover_interrupted_transaction_in_env(&dir, &env).unwrap_err();
                assert_eq!(first.rollback, RollbackDisposition::IncompleteRollback);
                drop(loc_lock);
                match case {
                    "late-missing" => fs::remove_file(dir.join(PRIMARY_EXE_NAME)).unwrap(),
                    "stale-checkpoint" => {
                        fs::write(dir.join(PRIMARY_EXE_NAME), b"changed").unwrap()
                    }
                    "late-receipt" => fs::remove_file(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap(),
                    _ => unreachable!(),
                }
            }

            // Normal recovery & startup MUST stay blocked (`RecoveryRequired`)!
            assert_eq!(
                recover_interrupted_transaction_in_env(&dir, &env)
                    .unwrap_err()
                    .reason,
                ExitReason::RecoveryRequired,
                "{case}: normal retry must refuse stale rollback_completed checkpoint"
            );
            assert!(loc.exists());

            // Explicit --repair MUST reconcile cleanly!
            let rep = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: true,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap_or_else(|e| panic!("{case}: explicit --repair failed: {e}"));
            assert_eq!(rep.version, "0.1.1");
            assert!(!loc.exists());
            assert!(!dir.join(format!(".wisp-bak-{up_tx}")).exists());
            assert_eq!(
                cleanup_committed_journal_only_in_env(&dir, &env).unwrap(),
                RecoveryOutcome::NothingToRecover
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round11_m1_committed_divergence_repair_protects_rolled_back_optional_file() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pe_v1 = make_pe_with_marker(b"R11_M1_V1");
        let pe_v2 = make_pe_with_marker(b"R11_M1_V2");
        let zip_v1 = crate::archive::build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe_v1),
            (MAINTENANCE_EXE_NAME, &pe_v1),
            ("LICENSE", b"fixture"),
            ("README.txt", b"fixture 1"),
            ("run-encoder-check.bat", b"@echo off"),
        ]);
        let zip_v2 = crate::archive::build_test_zip(&[
            (PRIMARY_EXE_NAME, &pe_v2),
            (MAINTENANCE_EXE_NAME, &pe_v1),
            ("LICENSE", b"fixture"),
            ("README.txt", b"fixture 2"),
            ("run-encoder-check.bat", b"new user-facing script"),
        ]);

        for case in ["current", "rolled-back-copy", "local", "missing-receipt"] {
            let (base, env, dir) = make_isolated_sandbox(&format!("r11-m1-{case}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: true,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let _ = execute_zip_payload_transaction_in_env(
                &base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate),
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("post-commit crash");

            let opt = dir.join("run-encoder-check.bat");
            assert_eq!(fs::read(&opt).unwrap(), b"new user-facing script");
            match case {
                "rolled-back-copy" => {
                    fs::write(&opt, b"@echo off").unwrap();
                    fs::remove_file(dir.join("README.txt")).unwrap();
                }
                "local" => {
                    fs::write(&opt, b"custom script").unwrap();
                    fs::remove_file(dir.join("README.txt")).unwrap();
                }
                "missing-receipt" => fs::remove_file(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap(),
                "current" => fs::remove_file(dir.join("README.txt")).unwrap(),
                _ => unreachable!(),
            }
            let before = fs::read(&opt).unwrap();

            let rep = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: true,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            );
            match case {
                "rolled-back-copy" | "local" => {
                    assert_eq!(
                        rep.unwrap_err().reason,
                        ExitReason::OwnershipFailed,
                        "{case}: must NOT overwrite optional file whose bytes differ from committed payload!"
                    );
                    assert_eq!(
                        fs::read(&opt).unwrap(),
                        before,
                        "{case}: user bytes must be preserved"
                    );
                }
                "current" | "missing-receipt" => {
                    assert!(rep.is_ok(), "{case}: expected repair Ok, got {rep:?}");
                    assert_eq!(fs::read(&opt).unwrap(), b"new user-facing script");
                }
                _ => unreachable!(),
            }
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round11_m2_and_m3_locked_owned_record_and_unreadable_batch_starvation() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R11_M2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R11_M2_V2", b"README v2");

        // M2: Shared lock during repair AND exclusive lock before repair / during pending drain!
        // Part A: Shared lock (FILE_SHARE_READ) on predecessor `OwnedTempDirRecord` during `--repair`
        // allows corroboration, queues `PendingPredecessorCleanupRecord`, and cleans after unlock.
        {
            let (base, env, dir) = make_isolated_sandbox("r11-m2-shared");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let prev_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let prev_tx = prev_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &prev_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace crash");
            let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
            crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt").unwrap();

            let own_rec = env
                .maintenance_root()
                .join("owned-temp-dirs")
                .join(format!("{prev_tx}-bak.json"));
            assert!(own_rec.is_file());
            let lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(1_u32)
                .open(&own_rec)
                .unwrap();

            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            assert!(own_rec.is_file(), "shared: locked record still present");
            drop(lock);

            let drained = crate::recovery::process_pending_predecessor_cleanup_bounded_in_env(
                &env,
                std::time::Instant::now() + Duration::from_secs(2),
            );
            assert!(drained >= 1, "shared: expected pending cleanup to drain");
            assert!(
                !own_rec.exists(),
                "shared: unlocked OwnedTempDirRecord MUST be deleted on retry!"
            );
            let _ = fs::remove_dir_all(&base);
        }

        // Part B: Exclusive lock (share_mode = 0) on `OwnedTempDirRecord`:
        // 1) Pre-repair exclusive lock propagates FilesystemFailed/NotMutated (not OwnershipFailed).
        // 2) Exclusive lock during pending predecessor cleanup drain retains the retry record
        //    even after `.wisp-bak` itself is deleted, then removes `own_rec` after unlock!
        {
            let (base, env, dir) = make_isolated_sandbox("r11-m2-exclusive");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let prev_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let prev_tx = prev_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &prev_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace crash");
            let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
            crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt").unwrap();

            let own_rec = env
                .maintenance_root()
                .join("owned-temp-dirs")
                .join(format!("{prev_tx}-bak.json"));
            assert!(own_rec.is_file());

            // (1) Exclusive lock BEFORE repair -> FilesystemFailed / NotMutated (NOT OwnershipFailed!).
            let pre_lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&own_rec)
                .unwrap();
            let pre_err = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .expect_err("exclusive lock before repair must fail transiently");
            assert_eq!(pre_err.reason, ExitReason::FilesystemFailed);
            assert_eq!(pre_err.rollback, RollbackDisposition::NotMutated);
            drop(pre_lock);

            // (2) Lock `.wisp-bak/wisp.exe` during repair so cleanup queues, then unlock `.wisp-bak`
            //     and take an EXCLUSIVE lock on `own_rec` during pass 1 of pending cleanup drain!
            let prev_bak = dir.join(format!(".wisp-bak-{prev_tx}"));
            let prev_bak_exe = prev_bak.join(PRIMARY_EXE_NAME);
            let bak_lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&prev_bak_exe)
                .unwrap();
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            drop(bak_lock);

            let excl_own_lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(&own_rec)
                .unwrap();
            let drained_while_locked =
                crate::recovery::process_pending_predecessor_cleanup_bounded_in_env(
                    &env,
                    std::time::Instant::now() + Duration::from_secs(2),
                );
            assert_eq!(
                drained_while_locked, 0,
                "exclusive lock on OwnedTempDirRecord MUST retain pending retry record!"
            );
            assert!(
                !prev_bak.exists(),
                "unlocked predecessor backup dir was already removed"
            );
            assert!(
                own_rec.is_file(),
                "exclusively locked OwnedTempDirRecord still present"
            );
            drop(excl_own_lock);

            let drained_after_unlock =
                crate::recovery::process_pending_predecessor_cleanup_bounded_in_env(
                    &env,
                    std::time::Instant::now() + Duration::from_secs(2),
                );
            assert!(
                drained_after_unlock >= 1,
                "exclusive: pending cleanup MUST complete on retry after unlock!"
            );
            assert!(
                !own_rec.exists(),
                "exclusive: unlocked OwnedTempDirRecord MUST be deleted on retry!"
            );
            let _ = fs::remove_dir_all(&base);
        }

        // M3: 16 unreadable `.json` entries sorted BEFORE entry #17 MUST NOT starve entry #17!
        let (base, env, dir) = make_isolated_sandbox("r11-m3-starve");
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        let prev_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
        let prev_tx = prev_req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &prev_req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("mid-replace crash");
        let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
        crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt").unwrap();

        let prev_bak = dir.join(format!(".wisp-bak-{prev_tx}"));
        let prev_bak_exe = prev_bak.join(PRIMARY_EXE_NAME);
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&prev_bak_exe)
            .unwrap();
        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.1",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            ),
            &zip_v2,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();
        drop(lock);

        let pending_dir = env.maintenance_root().join("pending-cleanup");
        let mut blocker_handles = Vec::new();
        for i in 0..16 {
            let p = pending_dir.join(format!("0000000000000000000000{:02}.json", i));
            crate::paths::write_private_file_atomic(&p, b"{bad").unwrap();
            blocker_handles.push(
                fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(&p)
                    .unwrap(),
            );
        }

        let drained = crate::recovery::process_pending_predecessor_cleanup_bounded_in_env(
            &env,
            std::time::Instant::now() + Duration::from_secs(2),
        );
        drop(blocker_handles);
        assert_eq!(
            drained, 1,
            "pass 1 MUST scan past 16 unreadable entries and complete entry #17!"
        );
        assert!(
            !prev_bak.exists(),
            "unlocked predecessor backup MUST be removed on pass 1 despite 16 unreadable entries ahead!"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round12_h1_rollback_backup_move_retry_preserves_concurrent_user_edit() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r12-h1-rollback-retry");
        let zip_v1 = make_release_zip(b"R12_H1_V1", b"README V1 ORIGINAL");
        let zip_v2 = make_release_zip(b"R12_H1_V2", b"README V2 STAGED");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        let update_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
        let tx_id = update_req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &update_req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_after_hkcu_before_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("mid-replace crash");

        let bak_readme = dir.join(format!(".wisp-bak-{tx_id}")).join("README.txt");
        let live_readme = dir.join("README.txt");
        assert_eq!(fs::read(&bak_readme).unwrap(), b"README V1 ORIGINAL");

        // Hold backup README open with FILE_SHARE_READ only (blocks DELETE -> forces retry in
        // `restore_file_if_verified`), edit live README while recovery retries, then unlock!
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&bak_readme)
            .unwrap();
        let live_clone = live_readme.clone();
        let racer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(90));
            fs::write(&live_clone, b"USER EDIT LONG").unwrap();
            drop(lock);
        });

        let err = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("rollback MUST refuse to overwrite concurrent user edit after retry");
        racer.join().unwrap();

        assert_eq!(err.reason, ExitReason::RecoveryRequired);
        assert_eq!(err.rollback, RollbackDisposition::IncompleteRollback);
        assert_eq!(
            fs::read(&live_readme).unwrap(),
            b"USER EDIT LONG",
            "concurrent user edit saved during backup-move retries MUST be preserved!"
        );
        assert_eq!(
            fs::read(&bak_readme).unwrap(),
            b"README V1 ORIGINAL",
            "original backup file MUST remain intact!"
        );
        assert!(
            dir.join(TX_JOURNAL_FILENAME).is_file(),
            "recovery locator MUST remain intact after IncompleteRollback!"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round12_h2_pending_reap_retry_preserves_modified_retired_file_and_record() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r12-h2-reap-race");
        let retired_dir = env.maintenance_root().join("retired");
        crate::paths::create_private_dir(&retired_dir, false).unwrap();

        let tx_id = crate::paths::generate_tx_id();
        let retired_file = retired_dir.join(format!("retired-wisp-{tx_id}.exe"));
        let orig_bytes = b"ORIGINAL_RETIRED_WISP_EXE_BYTES";
        fs::write(&retired_file, orig_bytes).unwrap();
        let ntfs_id = crate::paths::query_ntfs_object_id(&retired_file).unwrap();
        let orig_sha = crate::manifest::sha256_hex_bytes(orig_bytes);

        let rec = crate::recovery::PendingReapRecord {
            schema_version: 2,
            tx_id: tx_id.clone(),
            committed: true,
            target_dir: dir.clone(),
            retired_file: retired_file.clone(),
            expected_sha256: orig_sha,
            expected_size_bytes: orig_bytes.len() as u64,
            ntfs_id,
            parent_identity: None,
            created_at_utc: crate::identity::now_utc_iso8601(),
        };
        let rec_path = crate::recovery::record_pending_reap(&env, &rec).unwrap();
        assert!(rec_path.is_file());

        // Lock retired_file without FILE_SHARE_DELETE (blocks delete -> forces retry), mutate
        // file contents during retry backoff, then unlock!
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(3)
            .open(&retired_file)
            .unwrap();
        let retired_clone = retired_file.clone();
        let racer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(90));
            fs::write(&retired_clone, b"TAMPERED_OR_REPLACED_BYTES").unwrap();
            drop(lock);
        });

        let err = crate::recovery::execute_pending_reap_record_in_env(
            &rec_path,
            &env,
            Duration::from_millis(50),
        )
        .expect_err("reap MUST fail closed when retired file mutates during delete retries");
        racer.join().unwrap();

        assert_eq!(err.reason, ExitReason::OwnershipFailed);
        assert_eq!(
            fs::read(&retired_file).unwrap(),
            b"TAMPERED_OR_REPLACED_BYTES",
            "modified retired file MUST be preserved untouched!"
        );
        assert!(
            rec_path.is_file(),
            "pending-reap record MUST be retained on digest mismatch!"
        );

        // Positive control: unmodified matching file IS removed cleanly along with its record.
        let tx_ok = crate::paths::generate_tx_id();
        let ok_file = retired_dir.join(format!("retired-wisp-{tx_ok}.exe"));
        fs::write(&ok_file, orig_bytes).unwrap();
        let ok_id = crate::paths::query_ntfs_object_id(&ok_file).unwrap();
        let ok_rec = crate::recovery::PendingReapRecord {
            schema_version: 2,
            tx_id: tx_ok,
            committed: true,
            target_dir: dir.clone(),
            retired_file: ok_file.clone(),
            expected_sha256: crate::manifest::sha256_hex_bytes(orig_bytes),
            expected_size_bytes: orig_bytes.len() as u64,
            ntfs_id: ok_id,
            parent_identity: None,
            created_at_utc: crate::identity::now_utc_iso8601(),
        };
        let ok_rec_path = crate::recovery::record_pending_reap(&env, &ok_rec).unwrap();
        crate::recovery::execute_pending_reap_record_in_env(
            &ok_rec_path,
            &env,
            Duration::from_millis(50),
        )
        .unwrap();
        assert!(!ok_file.exists());
        assert!(!ok_rec_path.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round12_h3_tracked_atomic_receipt_and_sentinel_crash_leftovers_repair_cleanly_while_preserving_foreign()
     {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R12_H3_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R12_H3_V2", b"README v2");

        // Subcase A + B: Crashed `.wisp-install.json` (.wisp-tmp-* + .wisp-prev-*), crashed
        // `.wisp-repair-active.json` (.wisp-tmp-* + .wisp-prev-*), AND crashed quarantine
        // `.wisp-priv-*.tmp` tracked in private atomic-write ledger ALL repair cleanly!
        {
            let (base, env, dir) = make_isolated_sandbox("r12-h3-tracked");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
            let old_receipt_bytes = fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap();
            let old_receipt_sha = crate::manifest::sha256_hex_bytes(&old_receipt_bytes);

            // Simulate corrupt locator/evidence + crashed receipt write (.wisp-tmp-* + .wisp-prev-*)
            // + crashed sentinel write (.wisp-tmp-* + .wisp-prev-*) + crashed quarantine .wisp-priv-*.tmp!
            fs::write(dir.join(TX_JOURNAL_FILENAME), b"{corrupt-loc").unwrap();
            let r_tmp = format!(".wisp-tmp-{}.tmp", crate::paths::generate_tx_id());
            let r_prev = format!(".wisp-prev-{}.tmp", crate::paths::generate_tx_id());
            let new_receipt_json = br#"{"schema_version":2,"version":"0.1.1"}"#;
            crate::recovery::register_tracked_atomic_write_for_test(
                &env,
                &dir,
                dir_id,
                false,
                INSTALL_RECEIPT_FILENAME,
                &r_tmp,
                new_receipt_json,
                Some(&r_prev),
                Some(&old_receipt_sha),
                Some(old_receipt_bytes.len() as u64),
            )
            .unwrap();
            // Truncated prefix in `.wisp-tmp-*` AND exact old receipt in `.wisp-prev-*`:
            fs::write(dir.join(&r_tmp), &new_receipt_json[..20]).unwrap();
            fs::write(dir.join(&r_prev), &old_receipt_bytes).unwrap();

            let s_tmp = format!(".wisp-tmp-{}.tmp", crate::paths::generate_tx_id());
            let s_prev = format!(".wisp-prev-{}.tmp", crate::paths::generate_tx_id());
            let sentinel_new = br#"{"schema_version":1,"quarantine_id":"abc"}"#;
            let sentinel_old = br#"{"schema_version":1,"quarantine_id":"old"}"#;
            let sentinel_old_sha = crate::manifest::sha256_hex_bytes(sentinel_old);
            crate::recovery::register_tracked_atomic_write_for_test(
                &env,
                &dir,
                dir_id,
                false,
                REPAIR_QUARANTINE_SENTINEL_FILENAME,
                &s_tmp,
                sentinel_new,
                Some(&s_prev),
                Some(&sentinel_old_sha),
                Some(sentinel_old.len() as u64),
            )
            .unwrap();
            fs::write(dir.join(&s_tmp), sentinel_new).unwrap();
            fs::write(dir.join(&s_prev), sentinel_old).unwrap();

            let q_dir = env.maintenance_root().join("quarantine");
            crate::paths::create_private_dir(&q_dir, false).unwrap();
            let q_priv = format!(".wisp-priv-{}.tmp", crate::paths::generate_tx_id());
            let q_bytes = br#"{"schema_version":1,"manifest":"partial"}"#;
            crate::recovery::register_tracked_atomic_write_for_test(
                &env,
                &dir,
                dir_id,
                true,
                "active-test.json",
                &q_priv,
                q_bytes,
                None,
                None,
                None,
            )
            .unwrap();
            crate::paths::write_private_file_atomic(&q_dir.join(&q_priv), &q_bytes[..18]).unwrap();

            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .expect("--repair MUST clean all handle-verified tracked atomic leftovers and succeed");

            assert!(!dir.join(&r_tmp).exists());
            assert!(!dir.join(&r_prev).exists());
            assert!(!dir.join(&s_tmp).exists());
            assert!(!dir.join(&s_prev).exists());
            assert!(!q_dir.join(&q_priv).exists());
            let _ = fs::remove_dir_all(&base);
        }

        // Subcase C: Foreign/untracked OR tampered `.wisp-tmp-*` and `.wisp-prev-*` MUST be
        // preserved untouched and fail `--repair` with `OwnershipFailed`!
        {
            let (base, env, dir) = make_isolated_sandbox("r12-h3-foreign");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
            fs::write(dir.join(TX_JOURNAL_FILENAME), b"{corrupt-loc").unwrap();

            let f_tmp = format!(".wisp-tmp-{}.tmp", crate::paths::generate_tx_id());
            let f_prev = format!(".wisp-prev-{}.tmp", crate::paths::generate_tx_id());
            crate::recovery::register_tracked_atomic_write_for_test(
                &env,
                &dir,
                dir_id,
                false,
                INSTALL_RECEIPT_FILENAME,
                &f_tmp,
                br#"{"expected":"receipt"}"#,
                Some(&f_prev),
                Some(&crate::manifest::sha256_hex_bytes(b"expected-prev")),
                Some(13),
            )
            .unwrap();
            fs::write(dir.join(&f_tmp), b"USER_FOREIGN_TMP_NOTES").unwrap();
            fs::write(dir.join(&f_prev), b"USER_FOREIGN_PREV_NOTES").unwrap();

            let err = execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .expect_err("foreign/tampered tmp/prev leftovers MUST fail closed");
            assert_eq!(err.reason, ExitReason::OwnershipFailed);
            assert_eq!(
                fs::read(dir.join(&f_tmp)).unwrap(),
                b"USER_FOREIGN_TMP_NOTES"
            );
            assert_eq!(
                fs::read(dir.join(&f_prev)).unwrap(),
                b"USER_FOREIGN_PREV_NOTES"
            );
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round12_m1_cleanup_queue_deadlines_bound_retry_sleeps_on_locked_entries() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r12-m1-deadline");
        let zip_v1 = make_release_zip(b"R12_M1_V1", b"README v1");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        // 1. Pending shortcuts queue with locked pending record MUST deserialize cleanly, exercise
        //    sharing retries up to the 120ms deadline (NOT skip silently!), and complete after unlock!
        //    (`Round-12 Medium 1`, `Round-13 Low 2`)
        let sc_dir = env.maintenance_root().join("pending-shortcuts");
        crate::paths::create_private_dir(&sc_dir, false).unwrap();
        let sc_file = sc_dir.join("000000000000000000000001.json");
        let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
        let sc_rec = crate::recovery::PendingShortcutsRecord {
            schema_version: 2,
            tx_id: crate::paths::generate_tx_id(),
            target_dir: dir.clone(),
            target_dir_ntfs_id: dir_id,
            expected_install_id: Some("stale-id-triggers-retire".to_string()),
            expected_receipt_sha256: Some("0".repeat(64)),
            action: crate::transaction::PostCommitShortcuts::None,
            updated_at_utc: crate::identity::now_utc_iso8601(),
        };
        let sc_bytes = serde_json::to_vec_pretty(&sc_rec).unwrap();
        let _: crate::recovery::PendingShortcutsRecord = serde_json::from_slice(&sc_bytes)
            .expect("PendingShortcutsRecord test fixture MUST deserialize cleanly");
        crate::paths::write_private_file_atomic(&sc_file, &sc_bytes).unwrap();
        let sc_lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&sc_file)
            .unwrap();
        let t0 = std::time::Instant::now();
        let sc_done = crate::recovery::process_pending_shortcuts_bounded_in_env(
            &env,
            t0 + Duration::from_millis(120),
        );
        let sc_elapsed = t0.elapsed();
        drop(sc_lock);
        assert_eq!(sc_done, 0);
        assert!(
            sc_elapsed >= Duration::from_millis(70) && sc_elapsed < Duration::from_millis(600),
            "pending shortcuts queue MUST exercise retry backoff up to 120ms deadline (took {sc_elapsed:?})"
        );
        assert!(sc_file.is_file(), "locked shortcut record MUST stay queued");
        let _ = crate::recovery::process_pending_shortcuts_bounded_in_env(
            &env,
            std::time::Instant::now() + Duration::from_secs(2),
        );
        assert!(
            !sc_file.exists(),
            "unlocked PendingShortcutsRecord MUST be cleaned up cleanly after unlock!"
        );

        // 2. Pending reap queue with locked retired exe MUST honor 120ms deadline!
        let retired_dir = env.maintenance_root().join("retired");
        crate::paths::create_private_dir(&retired_dir, false).unwrap();
        let r_tx = crate::paths::generate_tx_id();
        let retired_file = retired_dir.join(format!("retired-wisp-{r_tx}.exe"));
        let r_bytes = b"RETIRED_LOCKED_DEADLINE_TEST";
        fs::write(&retired_file, r_bytes).unwrap();
        let r_rec = crate::recovery::PendingReapRecord {
            schema_version: 2,
            tx_id: r_tx,
            committed: true,
            target_dir: dir.clone(),
            retired_file: retired_file.clone(),
            expected_sha256: crate::manifest::sha256_hex_bytes(r_bytes),
            expected_size_bytes: r_bytes.len() as u64,
            ntfs_id: crate::paths::query_ntfs_object_id(&retired_file).unwrap(),
            parent_identity: None,
            created_at_utc: crate::identity::now_utc_iso8601(),
        };
        let r_rec_path = crate::recovery::record_pending_reap(&env, &r_rec).unwrap();
        let r_lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&retired_file)
            .unwrap();
        let t1 = std::time::Instant::now();
        let r_done = crate::recovery::process_pending_reaps_bounded_in_env(
            &env,
            4,
            Duration::from_millis(120),
            t1 + Duration::from_millis(120),
        );
        let r_elapsed = t1.elapsed();
        drop(r_lock);
        assert_eq!(r_done, 0);
        assert!(
            r_elapsed < Duration::from_millis(600),
            "pending reap queue ignored 120ms deadline (took {r_elapsed:?})"
        );
        assert!(retired_file.is_file());
        assert!(r_rec_path.is_file());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round12_m2_permanent_quarantine_completion_failure_preserves_markers_and_journal_until_retry()
     {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (base, env, dir) = make_isolated_sandbox("r12-m2-perm-lock");
        let zip_v1 = make_release_zip(b"R12_M2_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R12_M2_V2", b"README v2");

        execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .unwrap();

        let prev_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
        let prev_tx = prev_req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &prev_req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_mid_replace: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("mid-replace crash");
        let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
        crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt").unwrap();

        // Run `--repair` halting right AFTER durable commit (before post-commit cleanup!).
        let repair_req = base_req(
            dir.clone(),
            "0.1.1",
            TransactionMode::Setup {
                autostart: false,
                desktop_shortcut: false,
                repair: true,
            },
        );
        let repair_tx = repair_req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &repair_req,
            &zip_v2,
            &env,
            TransactionFaultHooks {
                simulate_crash_post_commit: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("simulated crash right after commit");

        let q_dir = env.maintenance_root().join("quarantine");
        let perm_manifest = fs::read_dir(&q_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("manifest-") && n.ends_with(".json"))
            })
            .expect("permanent quarantine manifest must exist");
        let active_marker = fs::read_dir(&q_dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("active-") && n.ends_with(".json"))
            })
            .expect("active quarantine marker must exist");
        let dir_sentinel = dir.join(REPAIR_QUARANTINE_SENTINEL_FILENAME);
        let locator_path = dir.join(TX_JOURNAL_FILENAME);
        let repair_ev = crate::recovery::tx_evidence_path_in_env(&env, &repair_tx).unwrap();
        assert!(dir_sentinel.is_file());
        assert!(locator_path.is_file());
        assert!(repair_ev.is_file());

        // Lock permanent `manifest-<q_id>.json` exclusively -> finalization MUST FAIL and MUST
        // preserve active marker, directory sentinel, locator, AND evidence for retry!
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&perm_manifest)
            .unwrap();
        let err = recover_interrupted_transaction_in_env(&dir, &env)
            .expect_err("locked permanent manifest MUST fail finalization");
        assert_eq!(err.reason, ExitReason::FilesystemFailed);
        assert!(
            active_marker.is_file(),
            "active marker MUST be preserved when permanent completion write fails!"
        );
        assert!(
            dir_sentinel.is_file(),
            "directory sentinel MUST be preserved when permanent completion write fails!"
        );
        assert!(
            locator_path.is_file(),
            "committed locator MUST be preserved when permanent completion write fails!"
        );
        assert!(
            repair_ev.is_file(),
            "committed evidence MUST be preserved when permanent completion write fails!"
        );
        drop(lock);

        let before_unlock_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&perm_manifest).unwrap()).unwrap();
        assert_eq!(before_unlock_json["completed"], serde_json::json!(false));

        // Retry after unlock -> MUST mark permanent manifest completed AND clean markers & journal!
        let out = recover_interrupted_transaction_in_env(&dir, &env)
            .expect("recovery retry after unlock MUST succeed");
        assert!(matches!(out, RecoveryOutcome::CleanedCommitted { .. }));

        let after_json: serde_json::Value =
            serde_json::from_slice(&fs::read(&perm_manifest).unwrap()).unwrap();
        assert_eq!(after_json["completed"], serde_json::json!(true));
        assert_eq!(after_json["retired_by_tx_id"], serde_json::json!(repair_tx));
        assert!(!active_marker.exists());
        assert!(!dir_sentinel.exists());
        assert!(!locator_path.exists());
        assert!(!repair_ev.exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round13_h1_large_corrupt_and_large_valid_evidence_repair_succeeds_without_ledger_overflow() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R13_H1_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R13_H1_V2", b"README v2");

        // Case A: 450 KiB corrupt evidence following mid-replace crash -> TWO consecutive `--repair`
        // runs MUST succeed cleanly (zero atomic-intent ledger overflow)!
        {
            let (base, env, dir) = make_isolated_sandbox("r13-h1-large-corrupt");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let prev_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let prev_tx = prev_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &prev_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace crash");

            let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
            let mut large_corrupt = Vec::with_capacity(460 * 1024);
            large_corrupt.extend_from_slice(b"{corrupt-large-evidence-");
            large_corrupt.extend(std::iter::repeat_n(b'X', 450 * 1024));
            crate::paths::write_private_file_atomic(&prev_ev, &large_corrupt).unwrap();

            for attempt in 1..=2 {
                execute_zip_payload_transaction_in_env(
                    &base_req(
                        dir.clone(),
                        "0.1.1",
                        TransactionMode::Setup {
                            autostart: false,
                            desktop_shortcut: false,
                            repair: true,
                        },
                    ),
                    &zip_v2,
                    &env,
                    TransactionFaultHooks::default(),
                    |_| {},
                )
                .unwrap_or_else(|e| {
                    panic!("large corrupt evidence repair attempt #{attempt} MUST succeed: {e}")
                });
            }
            assert!(read_and_validate_receipt(&dir).unwrap().is_some());
            let _ = fs::remove_dir_all(&base);
        }

        // Case B: >480 KiB valid installer-generated evidence with large isolated HKCU values
        // followed by missing committed receipt -> `--repair` MUST succeed cleanly!
        {
            let (base, env, dir) = make_isolated_sandbox("r13-h1-large-valid");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            // Seed 6 large (64 KiB each) isolated HKCU values under Uninstall\Wisp so captured
            // `hkcu_snapshot` generates >480 KiB of real valid `TxEvidence` JSON!
            {
                let mut st = env.state.lock().unwrap();
                for i in 0..6 {
                    st.hkcu.uninstall_values_raw.push((
                        format!("LargeCustom{i}"),
                        Some(crate::registry::RegRawValue {
                            reg_type: 1,
                            data: vec![b'A'; 64 * 1024],
                        }),
                    ));
                }
            }

            let upd_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let upd_tx = upd_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &upd_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("post-commit crash");

            let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &upd_tx).unwrap();
            let ev_len = fs::metadata(&ev_path).unwrap().len();
            assert!(
                ev_len > 450 * 1024,
                "expected >450 KiB real installer-generated evidence, got {ev_len} bytes"
            );

            // Simulate missing committed receipt -> explicit `--repair` must reconcile >450 KiB evidence!
            fs::remove_file(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap();
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.1",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: true,
                    },
                ),
                &zip_v2,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .expect("--repair MUST succeed on >450 KiB valid committed-divergence evidence");
            assert!(read_and_validate_receipt(&dir).unwrap().is_some());
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round13_h2_legacy_schema_v2_rollback_fails_closed_on_concurrent_user_edit_and_receipt_quarantines()
     {
        use std::os::windows::fs::OpenOptionsExt as _;

        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R13_H2_V1", b"README V1 LEGACY");
        let zip_v2 = make_release_zip(b"R13_H2_V2", b"README V2 STAGED");

        // Case A: Legacy schema-v2 evidence without `staged_digests` MUST fail closed and preserve
        // concurrent user edits during backup-move retries!
        {
            let (base, env, dir) = make_isolated_sandbox("r13-h2-legacy-v2");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();

            let upd_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let tx_id = upd_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &upd_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_after_hkcu_before_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("after-hkcu crash");

            // Rewrite protected evidence as legacy schema_version: 2 with empty staged_digests!
            let ev_path = crate::recovery::tx_evidence_path_in_env(&env, &tx_id).unwrap();
            let mut ev: crate::recovery::TxEvidence =
                serde_json::from_slice(&fs::read(&ev_path).unwrap()).unwrap();
            ev.schema_version = 2;
            ev.staged_digests.clear();
            crate::paths::write_private_file_atomic(
                &ev_path,
                &serde_json::to_vec_pretty(&ev).unwrap(),
            )
            .unwrap();

            let bak_readme = dir.join(format!(".wisp-bak-{tx_id}")).join("README.txt");
            let live_readme = dir.join("README.txt");
            let lock = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&bak_readme)
                .unwrap();
            let live_clone = live_readme.clone();
            let racer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(90));
                fs::write(&live_clone, b"USER EDIT LEGACY V2").unwrap();
                drop(lock);
            });

            let err = recover_interrupted_transaction_in_env(&dir, &env)
                .expect_err("legacy v2 rollback MUST fail closed on uncorroborated destination");
            racer.join().unwrap();

            assert_eq!(err.reason, ExitReason::RecoveryRequired);
            assert_eq!(err.rollback, RollbackDisposition::IncompleteRollback);
            assert_eq!(fs::read(&live_readme).unwrap(), b"USER EDIT LEGACY V2");
            assert_eq!(fs::read(&bak_readme).unwrap(), b"README V1 LEGACY");
            assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
            let _ = fs::remove_dir_all(&base);
        }

        // Case B: Authoritative receipt rollback quarantines unexpected replacement receipt bytes
        // into `<maintenance_root>\quarantine\rolled-back-receipt-*.bin` while restoring original!
        {
            let (base, env, dir) = make_isolated_sandbox("r13-h2-receipt-quar");
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let orig_receipt = fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap();
            let upd_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let _ = execute_zip_payload_transaction_in_env(
                &upd_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_after_hkcu_before_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("after-hkcu crash");
            let mut unexpected = br#"{"unexpected":"external-edit","pad":""#.to_vec();
            unexpected.extend(std::iter::repeat_n(b'Z', 512 * 1024));
            unexpected.extend_from_slice(br#""}"#);
            fs::write(dir.join(INSTALL_RECEIPT_FILENAME), &unexpected).unwrap();

            let out = recover_interrupted_transaction_in_env(&dir, &env).unwrap();
            assert!(matches!(out, RecoveryOutcome::RolledBack { .. }));
            assert_eq!(
                fs::read(dir.join(INSTALL_RECEIPT_FILENAME)).unwrap(),
                orig_receipt
            );
            let q_dir = env.maintenance_root().join("quarantine");
            let found_quar = fs::read_dir(&q_dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("rolled-back-receipt-"))
                })
                .expect(
                    "unexpected >256 KiB receipt bytes MUST be quarantined before authoritative restore",
                );
            assert_eq!(fs::read(&found_quar).unwrap(), unexpected);
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn round13_h3_unregistered_prefix_matching_tmp_file_preserved_during_prep_and_repair() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R13_H3_V1", b"README v1");

        let (base, env, dir) = make_isolated_sandbox("r13-h3-unregistered-prefix");
        let req = base_req(
            dir.clone(),
            "0.1.0",
            TransactionMode::Setup {
                autostart: false,
                desktop_shortcut: false,
                repair: false,
            },
        );
        let tx_id = req.tx_id.clone();
        let _ = execute_zip_payload_transaction_in_env(
            &req,
            &zip_v1,
            &env,
            TransactionFaultHooks {
                simulate_abrupt_exit_after_own_records_before_locator: true,
                ..Default::default()
            },
            |_| {},
        )
        .expect_err("pre-locator exit");

        let dir_id = crate::paths::query_ntfs_object_id(&dir).unwrap();
        let locator = crate::transaction::TxLocator {
            schema_version: 3,
            tx_id: tx_id.clone(),
            operation: crate::transaction::TxOperation::Install,
            target_dir: dir.to_string_lossy().into_owned(),
            target_dir_ntfs_id: dir_id,
            expected_install_id: None,
            started_at_utc: crate::identity::now_utc_iso8601(),
        };
        let loc_json = serde_json::to_string_pretty(&locator).unwrap();
        let registered_name = format!(".wisp-tmp-{}.tmp", crate::paths::generate_tx_id());
        let unregistered_name = format!(".wisp-tmp-{}.tmp", crate::paths::generate_tx_id());
        let _ = crate::recovery::update_prep_intent_for_locator_write(
            &env,
            &tx_id,
            &dir,
            dir_id,
            true,
            &registered_name,
            &loc_json,
        )
        .unwrap();
        // Registered partial locator file + SEPARATE unregistered file containing `{` (1-byte JSON prefix!):
        fs::write(dir.join(&registered_name), &loc_json.as_bytes()[..12]).unwrap();
        fs::write(dir.join(&unregistered_name), b"{").unwrap();

        let err = execute_zip_payload_transaction_in_env(
            &base_req(
                dir.clone(),
                "0.1.0",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: false,
                },
            ),
            &zip_v1,
            &env,
            TransactionFaultHooks::default(),
            |_| {},
        )
        .expect_err("unregistered `{` file MUST NOT be deleted and MUST trigger OwnershipFailed");
        assert_eq!(err.reason, ExitReason::OwnershipFailed);
        assert!(
            !dir.join(&registered_name).exists(),
            "exact registered locator temp file SHOULD be cleaned"
        );
        assert_eq!(
            fs::read(dir.join(&unregistered_name)).unwrap(),
            b"{",
            "unregistered `.wisp-tmp-*.tmp` file MUST be preserved untouched!"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn round13_m1_m2_m3_prev_backup_verify_missing_perm_manifest_and_large_reap_deadline() {
        let _guard = SERIAL_TX_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let zip_v1 = make_release_zip(b"R13_M_V1", b"README v1");
        let zip_v2 = make_release_zip(b"R13_M_V2", b"README v2");

        // M1: Modified previous-generation backup MUST NOT be deleted when digest mismatches!
        {
            let (base, _env, dir) = make_isolated_sandbox("r13-m1-prev-verify");
            fs::create_dir_all(&dir).unwrap();
            let target = dir.join("sample.json");
            fs::write(&target, b"ORIGINAL_DATA").unwrap();
            let tmp_name = format!(".wisp-tmp-{}.tmp", crate::paths::generate_tx_id());
            let prev_name = format!(".wisp-prev-{}.tmp", crate::paths::generate_tx_id());
            // Deliberately pass a mismatched `expected_prev_digest` -> immediate handle-bound
            // cleanup MUST preserve `.wisp-prev-*` untouched instead of blindly deleting it!
            let wrong_sha = crate::manifest::sha256_hex_bytes(b"DIFFERENT_CONTENT");
            crate::paths::write_file_atomic_same_volume_tracked(
                &target,
                &tmp_name,
                Some(&prev_name),
                Some((&wrong_sha, 17)),
                b"NEW_DATA",
            )
            .unwrap();
            assert_eq!(fs::read(&target).unwrap(), b"NEW_DATA");
            assert_eq!(
                fs::read(dir.join(&prev_name)).unwrap(),
                b"ORIGINAL_DATA",
                "mismatched previous-generation backup MUST be preserved by handle-bound verifier!"
            );
            let _ = fs::remove_dir_all(&base);
        }

        // M2: Missing permanent manifest reconstructs & completes when active marker exists, and
        // FAILS CLOSED when BOTH permanent manifest AND active marker are missing!
        for delete_active_too in [false, true] {
            let (base, env, dir) =
                make_isolated_sandbox(&format!("r13-m2-missing-perm-{delete_active_too}"));
            execute_zip_payload_transaction_in_env(
                &base_req(
                    dir.clone(),
                    "0.1.0",
                    TransactionMode::Setup {
                        autostart: false,
                        desktop_shortcut: false,
                        repair: false,
                    },
                ),
                &zip_v1,
                &env,
                TransactionFaultHooks::default(),
                |_| {},
            )
            .unwrap();
            let prev_req = base_req(dir.clone(), "0.1.1", TransactionMode::InPlaceUpdate);
            let prev_tx = prev_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &prev_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_mid_replace: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("mid-replace crash");
            let prev_ev = crate::recovery::tx_evidence_path_in_env(&env, &prev_tx).unwrap();
            crate::paths::write_private_file_atomic(&prev_ev, b"{corrupt").unwrap();

            let repair_req = base_req(
                dir.clone(),
                "0.1.1",
                TransactionMode::Setup {
                    autostart: false,
                    desktop_shortcut: false,
                    repair: true,
                },
            );
            let repair_tx = repair_req.tx_id.clone();
            let _ = execute_zip_payload_transaction_in_env(
                &repair_req,
                &zip_v2,
                &env,
                TransactionFaultHooks {
                    simulate_crash_post_commit: true,
                    ..Default::default()
                },
                |_| {},
            )
            .expect_err("post-commit crash");

            let q_dir = env.maintenance_root().join("quarantine");
            let perm_manifest = fs::read_dir(&q_dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("manifest-") && n.ends_with(".json"))
                })
                .unwrap();
            let active_marker = fs::read_dir(&q_dir)
                .unwrap()
                .flatten()
                .map(|e| e.path())
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("active-") && n.ends_with(".json"))
                })
                .unwrap();

            fs::remove_file(&perm_manifest).unwrap();
            if delete_active_too {
                fs::remove_file(&active_marker).unwrap();
                let err = recover_interrupted_transaction_in_env(&dir, &env)
                    .expect_err("missing BOTH permanent and active manifests MUST fail closed");
                assert_eq!(err.reason, ExitReason::RecoveryRequired);
                assert!(dir.join(REPAIR_QUARANTINE_SENTINEL_FILENAME).is_file());
                assert!(dir.join(TX_JOURNAL_FILENAME).is_file());
            } else {
                let out = recover_interrupted_transaction_in_env(&dir, &env)
                    .expect("missing permanent manifest with valid active marker MUST reconstruct & complete");
                assert!(matches!(out, RecoveryOutcome::CleanedCommitted { .. }));
                assert!(
                    perm_manifest.is_file(),
                    "permanent manifest MUST be reconstructed on disk before retiring markers!"
                );
                let parsed: serde_json::Value =
                    serde_json::from_slice(&fs::read(&perm_manifest).unwrap()).unwrap();
                assert_eq!(parsed["completed"], serde_json::json!(true));
                assert_eq!(parsed["retired_by_tx_id"], serde_json::json!(repair_tx));
                assert!(!active_marker.exists());
                assert!(!dir.join(REPAIR_QUARANTINE_SENTINEL_FILENAME).exists());
                assert!(!dir.join(TX_JOURNAL_FILENAME).exists());
            }
            let _ = fs::remove_dir_all(&base);
        }

        // M3: Large (64 MiB) unlocked retired executable MUST stop hashing at a tight deadline
        // (preserving file & record!) and complete cleanly via `process_pending_reaps_unbounded_in_env`!
        {
            let (base, env, dir) = make_isolated_sandbox("r13-m3-large-hash-deadline");
            let retired_dir = env.maintenance_root().join("retired");
            crate::paths::create_private_dir(&retired_dir, false).unwrap();
            let tx_id = crate::paths::generate_tx_id();
            let retired_file = retired_dir.join(format!("retired-wisp-{tx_id}.exe"));
            let big = vec![0x5Au8; 64 * 1024 * 1024];
            fs::write(&retired_file, &big).unwrap();
            let big_sha = crate::manifest::sha256_hex_bytes(&big);
            let ntfs_id = crate::paths::query_ntfs_object_id(&retired_file).unwrap();
            let rec = crate::recovery::PendingReapRecord {
                schema_version: 2,
                tx_id,
                committed: true,
                target_dir: dir,
                retired_file: retired_file.clone(),
                expected_sha256: big_sha,
                expected_size_bytes: big.len() as u64,
                ntfs_id,
                parent_identity: None,
                created_at_utc: crate::identity::now_utc_iso8601(),
            };
            let rec_path = crate::recovery::record_pending_reap(&env, &rec).unwrap();

            // Tight 20ms deadline on a 64 MiB file -> MUST abort hashing cleanly without deleting!
            let t0 = std::time::Instant::now();
            let cleaned_tight = crate::recovery::process_pending_reaps_bounded_in_env(
                &env,
                4,
                Duration::from_millis(20),
                t0 + Duration::from_millis(20),
            );
            let elapsed = t0.elapsed();
            assert_eq!(
                cleaned_tight, 0,
                "64 MiB hash exceeding 20ms budget MUST abort without deleting!"
            );
            assert!(
                elapsed < Duration::from_millis(250),
                "64 MiB hash MUST abort promptly near 20ms deadline (took {elapsed:?})"
            );
            assert!(retired_file.is_file(), "retired file MUST remain preserved");
            assert!(rec_path.is_file(), "pending record MUST remain queued");

            // Dedicated unbounded completion path MUST finish reaping cleanly!
            let cleaned_unbounded = crate::recovery::process_pending_reaps_unbounded_in_env(
                &env,
                4,
                Duration::from_millis(50),
            );
            assert_eq!(cleaned_unbounded, 1);
            assert!(!retired_file.exists());
            assert!(!rec_path.exists());
            let _ = fs::remove_dir_all(&base);
        }
    }
}
