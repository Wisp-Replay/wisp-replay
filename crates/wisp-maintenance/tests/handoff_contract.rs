//! Bounded real-subprocess contract integration tests for `wisp-maintenance.exe` (`H4`, `H10`, `M3`).
//!
//! Spawns the actual compiled `wisp-maintenance.exe` binary under ONE shared monotonic deadline
//! covering pipe writes, pipe reads (never blocking indefinitely!), and process exits.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use wisp_install_common::archive::crc32_ieee;
use wisp_install_common::identity::{
    ExitReason, INSTALL_RECEIPT_FILENAME, MAINTENANCE_EXE_NAME, PRIMARY_EXE_NAME,
};
use wisp_install_common::maintenance::current_process_identity;
use wisp_install_common::manifest::sha256_hex_file;
use wisp_install_common::paths::{
    NtfsObjectId, TxDirLease, create_private_dir, generate_tx_id, query_ntfs_object_id,
    updates_root_dir,
};
use wisp_install_common::transaction::{MaintenanceOp, MaintenancePlan};

const HELPER_EXE: &str = env!("CARGO_BIN_EXE_wisp-maintenance");
const TEST_DEADLINE: Duration = Duration::from_secs(20);

struct CleanupDirGuard(PathBuf);
impl Drop for CleanupDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Strictly bounded kill + reap helper (`M3` — NEVER calls unbounded `child.wait()`!).
fn kill_and_reap_bounded(child: &mut Child) {
    let _ = child.kill();
    let reap_deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < reap_deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write_line_bounded(
    mut stdin: std::process::ChildStdin,
    line: String,
    deadline: Instant,
) -> std::process::ChildStdin {
    let rem = deadline.saturating_duration_since(Instant::now());
    assert!(
        !rem.is_zero(),
        "bounded pipe write deadline expired before writing"
    );
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let res = writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .map(|()| stdin);
        let _ = tx.send(res);
    });
    match rx.recv_timeout(rem) {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => panic!("pipe write error: {e}"),
        Err(_) => panic!("wisp-maintenance pipe write exceeded bounded test deadline"),
    }
}

fn wait_child_bounded(child: &mut Child, deadline: Instant) -> i32 {
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return status.code().unwrap_or(-1);
        }
        if Instant::now() >= deadline {
            kill_and_reap_bounded(child);
            panic!("wisp-maintenance subprocess exceeded bounded test deadline");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Spawn a reader thread feeding lines over a channel so every pipe `read_line` is strictly bounded
/// by the caller's single monotonic `deadline` (`M3` — zero unbounded blocking pipe reads!).
fn spawn_line_reader(stdout: std::process::ChildStdout) -> mpsc::Receiver<std::io::Result<String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            }
        }
    });
    rx
}

fn read_line_bounded(
    child: &mut Child,
    rx: &mpsc::Receiver<std::io::Result<String>>,
    deadline: Instant,
) -> String {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        kill_and_reap_bounded(child);
        panic!("bounded pipe read deadline expired before waiting");
    }
    match rx.recv_timeout(rem) {
        Ok(Ok(line)) => line,
        Ok(Err(e)) => {
            kill_and_reap_bounded(child);
            panic!("pipe read error: {e}");
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            kill_and_reap_bounded(child);
            panic!("wisp-maintenance pipe read exceeded bounded test deadline");
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => String::new(),
    }
}

fn build_store_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for &(name, data) in entries {
        let local_offset = out.len() as u32;
        let crc = crc32_ieee(data);
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&20_u16.to_le_bytes());
        cd.extend_from_slice(&20_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(data.len() as u32).to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u16.to_le_bytes());
        cd.extend_from_slice(&0_u32.to_le_bytes());
        cd.extend_from_slice(&local_offset.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out
}

fn real_x64_pe_bytes() -> Vec<u8> {
    fs::read(r"C:\Windows\System32\hostname.exe").expect("read System32 hostname.exe PE64")
}

fn make_stage_update_zip(marker: &[u8]) -> Vec<u8> {
    let mut pe = real_x64_pe_bytes();
    pe.extend_from_slice(marker);
    let mut maint_pe = real_x64_pe_bytes();
    maint_pe.extend_from_slice(b"maint");
    maint_pe.extend_from_slice(marker);
    build_store_zip(&[
        (PRIMARY_EXE_NAME, &pe),
        (MAINTENANCE_EXE_NAME, &maint_pe),
        ("README.txt", b"Wisp README"),
        ("LICENSE", b"Copyright (c) 2026 Wisp. All rights reserved."),
        ("run-encoder-check.bat", b"@echo off\r\n"),
    ])
}

#[test]
fn real_helper_subprocess_cli_version_rejects_legacy_plan_and_foreign_reap() {
    let deadline = Instant::now() + TEST_DEADLINE;

    // 1. `--version` prints exact `wisp-maintenance <version>` and exits 0.
    let mut ver_child = Command::new(HELPER_EXE)
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wisp-maintenance --version");
    let code = wait_child_bounded(&mut ver_child, deadline);
    assert_eq!(code, ExitReason::Ok.code());
    let mut out = String::new();
    ver_child
        .stdout
        .take()
        .unwrap()
        .read_to_string_bounded(&mut out);
    assert!(
        out.trim().starts_with("wisp-maintenance "),
        "unexpected --version output: '{out}'"
    );

    // 2. Removed mutable `--plan <file>` returns exact InvalidArgs (2).
    let mut plan_child = Command::new(HELPER_EXE)
        .args(["--plan", r"C:\Temp\forged-plan.json"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn wisp-maintenance --plan");
    let plan_code = wait_child_bounded(&mut plan_child, deadline);
    assert_eq!(plan_code, ExitReason::InvalidArgs.code());

    // 3. `--reap-record` outside owned `pending-reap` dir returns exact OwnershipFailed (4).
    let mut reap_child = Command::new(HELPER_EXE)
        .args(["--reap-record", r"C:\Temp\evil-reap.json"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn wisp-maintenance --reap-record");
    let reap_code = wait_child_bounded(&mut reap_child, deadline);
    assert_eq!(reap_code, ExitReason::OwnershipFailed.code());
}

#[test]
fn real_helper_subprocess_handoff_pipe_enforces_schema_containment_and_provenance() {
    let deadline = Instant::now() + TEST_DEADLINE;
    let is_elevated =
        wisp_install_common::maintenance::enforce_per_user_elevation_policy(false).is_err();

    // Case A: Malformed JSON over `--handoff-pipe` (strictly bounded pipe read!).
    let mut bad_json_child = Command::new(HELPER_EXE)
        .arg("--handoff-pipe")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn wisp-maintenance --handoff-pipe");
    let rx1 = spawn_line_reader(bad_json_child.stdout.take().unwrap());
    {
        let mut stdin = bad_json_child.stdin.take().unwrap();
        let _ = writeln!(stdin, "{{not-valid-json");
        let _ = stdin.flush();
    }
    let line = read_line_bounded(&mut bad_json_child, &rx1, deadline);
    let code = wait_child_bounded(&mut bad_json_child, deadline);
    if is_elevated {
        assert!(
            line.trim().starts_with("ERROR:4:"),
            "elevated helper must reject before reading stdin with ERROR:4:, got '{line}'"
        );
        assert_eq!(code, ExitReason::OwnershipFailed.code());
    } else {
        assert!(
            line.trim().starts_with("ERROR:2:"),
            "expected ERROR:2: preflight rejection, got '{line}'"
        );
        assert_eq!(code, ExitReason::InvalidArgs.code());
    }

    // Case B: Forged `result_path` outside owned tx_dir emits `ERROR:4:...` and exits 4.
    let plan = MaintenancePlan {
        schema_version: 2,
        tx_id: generate_tx_id(),
        target_dir: PathBuf::from(r"C:\Users\Test\AppData\Local\Programs\Wisp"),
        target_dir_ntfs_id: NtfsObjectId {
            volume_serial: 1,
            file_id: [1; 16],
        },
        parent_pid: std::process::id(),
        parent_identity: current_process_identity(),
        parent_exe_sha256: "a".repeat(64),
        child_pids: Vec::new(),
        result_path: PathBuf::from(r"C:\Temp\evil-result.json"),
        op: MaintenanceOp::Uninstall {
            silent: true,
            remove_updates_cache: false,
            expected_install_id: None,
        },
    };
    let mut contain_child = Command::new(HELPER_EXE)
        .arg("--handoff-pipe")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn wisp-maintenance containment check");
    let rx2 = spawn_line_reader(contain_child.stdout.take().unwrap());
    {
        let mut stdin = contain_child.stdin.take().unwrap();
        let _ = writeln!(stdin, "{}", serde_json::to_string(&plan).unwrap());
        let _ = stdin.flush();
    }
    let line2 = read_line_bounded(&mut contain_child, &rx2, deadline);
    let code2 = wait_child_bounded(&mut contain_child, deadline);
    assert!(
        line2.trim().starts_with("ERROR:4:"),
        "expected ERROR:4: containment rejection, got '{line2}'"
    );
    assert_eq!(code2, ExitReason::OwnershipFailed.code());
}

#[test]
fn round5_h10_and_m3_helper_rejects_foreign_or_inconsistent_before_ready_and_supports_arm_abort() {
    let deadline = Instant::now() + TEST_DEADLINE;

    // Re-exec driver mode: this process IS literally `<target_dir>\wisp.exe` so `wisp-maintenance`
    // authenticates our REAL live kernel PID, image path, and parent EXE SHA-256 (`H10`, `M3`)!
    if let Ok(mode) = std::env::var("WISP_R5_PARENT_DRIVER_MODE") {
        let target_dir = PathBuf::from(std::env::var("WISP_R5_TARGET_DIR").unwrap());
        let tx_dir = PathBuf::from(std::env::var("WISP_R5_TX_DIR").unwrap());
        let tx_id = std::env::var("WISP_R5_TX_ID").unwrap();
        let zip_sha = std::env::var("WISP_R5_ZIP_SHA").unwrap();
        let helper_copy = tx_dir.join(MAINTENANCE_EXE_NAME);
        let cur_exe = std::env::current_exe().expect("driver current_exe");
        let (parent_sha, _) = sha256_hex_file(&cur_exe).expect("hash driver wisp.exe");
        let _lease = TxDirLease::try_acquire_launcher(&tx_dir).expect("acquire launcher lease");

        let plan = MaintenancePlan {
            schema_version: 2,
            tx_id,
            target_dir: target_dir.clone(),
            target_dir_ntfs_id: query_ntfs_object_id(&target_dir).expect("target ntfs id"),
            parent_pid: std::process::id(),
            parent_identity: current_process_identity(),
            parent_exe_sha256: parent_sha.clone(),
            child_pids: Vec::new(),
            result_path: tx_dir.join("result.json"),
            op: MaintenanceOp::ApplyUpdate {
                channel: "stable".into(),
                wave: None,
                current_version: "0.1.0".into(),
                target_version: "0.2.0".into(),
                published_at: "2026-12-22T12:00:00Z".into(),
                expected_zip_sha256: zip_sha,
                attestation_jws: None,
                expected_install_id: None,
                previous_exe_sha256: parent_sha,
                relaunch: false,
            },
        };

        let mut child = Command::new(&helper_copy)
            .arg("--handoff-pipe")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn helper copy inside tx_dir");

        if mode == "broken_stdout_before_go_ack" {
            // Read READY + ARMED synchronously on a locally owned BufReader, then DROP stdout to
            // close the OS pipe handle BEFORE sending `GO` so `emit_pipe_line("GO_ACK")` hits a
            // real OS broken-pipe error and aborts inertly without mutating files (`M3`)!
            let mut reader = BufReader::new(child.stdout.take().unwrap());
            let stdin = write_line_bounded(
                child.stdin.take().unwrap(),
                serde_json::to_string(&plan).unwrap(),
                deadline,
            );
            let mut l1 = String::new();
            reader.read_line(&mut l1).unwrap();
            assert_eq!(l1.trim(), "READY");
            let stdin = write_line_bounded(stdin, "ARM:".into(), deadline);
            let mut l2 = String::new();
            reader.read_line(&mut l2).unwrap();
            assert_eq!(l2.trim(), "ARMED");
            drop(reader); // Immediately closes parent's read end of stdout pipe!
            let stdin = write_line_bounded(stdin, "GO".into(), deadline);
            drop(stdin);
            let code = wait_child_bounded(&mut child, deadline);
            assert_eq!(
                code,
                ExitReason::UserCancelled.code(),
                "broken stdout on GO_ACK must abort inertly with UserCancelled"
            );
            return;
        }

        let rx = spawn_line_reader(child.stdout.take().unwrap());
        let stdin = write_line_bounded(
            child.stdin.take().unwrap(),
            serde_json::to_string(&plan).unwrap(),
            deadline,
        );

        let first_line = read_line_bounded(&mut child, &rx, deadline);
        match mode.as_str() {
            "expect_foreign_reject" => {
                drop(stdin);
                let code = wait_child_bounded(&mut child, deadline);
                assert!(
                    first_line.trim().starts_with("ERROR:4:")
                        && first_line.contains("user-notes.txt"),
                    "foreign portable folder MUST reject BEFORE READY citing user-notes.txt, got '{first_line}'"
                );
                assert_eq!(code, ExitReason::OwnershipFailed.code());
            }
            "expect_corrupt_reject" => {
                drop(stdin);
                let code = wait_child_bounded(&mut child, deadline);
                assert!(
                    first_line.trim().starts_with("ERROR:10:")
                        && first_line.contains("inconsistent"),
                    "corrupt native folder MUST reject BEFORE READY with ERROR:10 (RecoveryRequired) as inconsistent, got '{first_line}'"
                );
                assert_eq!(code, ExitReason::RecoveryRequired.code());
            }
            "arm_then_abort" => {
                assert_eq!(first_line.trim(), "READY", "clean portable must emit READY");
                let stdin = write_line_bounded(stdin, "ARM:".into(), deadline);
                let armed_line = read_line_bounded(&mut child, &rx, deadline);
                assert_eq!(
                    armed_line.trim(),
                    "ARMED",
                    "ARM: must return ARMED while helper remains inert"
                );
                let stdin = write_line_bounded(stdin, "ABORT".into(), deadline);
                drop(stdin);
                let code = wait_child_bounded(&mut child, deadline);
                assert_eq!(code, ExitReason::UserCancelled.code());
            }
            "arm_then_go_commit" => {
                assert_eq!(first_line.trim(), "READY", "clean portable must emit READY");
                let stdin = write_line_bounded(stdin, "ARM:".into(), deadline);
                let armed_line = read_line_bounded(&mut child, &rx, deadline);
                assert_eq!(armed_line.trim(), "ARMED");
                let stdin = write_line_bounded(stdin, "GO".into(), deadline);
                let go_ack = read_line_bounded(&mut child, &rx, deadline);
                assert_eq!(
                    go_ack.trim(),
                    "GO_ACK",
                    "helper MUST explicitly acknowledge terminal GO with GO_ACK"
                );
                // Drop stdin & launcher lease and exit so `wisp-maintenance.exe` performs the
                // REAL portable update transaction on disk!
                drop(stdin);
                drop(_lease);
            }
            other => panic!("unexpected WISP_R5_PARENT_DRIVER_MODE: {other}"),
        }
        return;
    }

    let is_elevated =
        wisp_install_common::maintenance::enforce_per_user_elevation_policy(false).is_err();
    if is_elevated {
        // Under elevated CI runners, `wisp-maintenance` fails closed at startup before reading
        // stdin (`OwnershipFailed`), which is already asserted above.
        return;
    }

    let runner_exe = std::env::current_exe().expect("test runner exe path");
    let updates_root = updates_root_dir();
    create_private_dir(&updates_root, false).expect("private updates root");
    let sandbox = std::env::temp_dir().join(format!("wisp-r5-handoff-{}", generate_tx_id()));
    let _sandbox_guard = CleanupDirGuard(sandbox.clone());
    let zip_v2 = make_stage_update_zip(b"R5_HANDOFF_V2_COMMITTED");

    let run_as_real_parent = |target_dir: &PathBuf, mode: &str| -> PathBuf {
        let tx_id = generate_tx_id();
        let tx_dir = updates_root.join(format!("tx-{tx_id}"));
        create_private_dir(&tx_dir, true).expect("create disposable private tx dir");
        let zip_path = tx_dir.join("Wisp-v0.2.0-win64.zip");
        fs::write(&zip_path, &zip_v2).expect("write update zip");
        let (zip_sha, _) = sha256_hex_file(&zip_path).expect("hash update zip");
        fs::copy(HELPER_EXE, tx_dir.join(MAINTENANCE_EXE_NAME)).expect("copy helper");

        let parent_wisp_exe = target_dir.join(PRIMARY_EXE_NAME);
        fs::copy(&runner_exe, &parent_wisp_exe).expect("copy test runner as target wisp.exe");

        let mut driver = Command::new(&parent_wisp_exe)
            .args([
                "--exact",
                "round5_h10_and_m3_helper_rejects_foreign_or_inconsistent_before_ready_and_supports_arm_abort",
                "--nocapture",
            ])
            .current_dir(&sandbox)
            .env("WISP_R5_PARENT_DRIVER_MODE", mode)
            .env("WISP_R5_TARGET_DIR", target_dir)
            .env("WISP_R5_TX_DIR", &tx_dir)
            .env("WISP_R5_TX_ID", &tx_id)
            .env("WISP_R5_ZIP_SHA", &zip_sha)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn target_dir\\wisp.exe parent driver");

        let code = wait_child_bounded(&mut driver, deadline);
        if code != 0 {
            let mut out = String::new();
            let mut err = String::new();
            if let Some(mut s) = driver.stdout.take() {
                s.read_to_string_bounded(&mut out);
            }
            if let Some(mut s) = driver.stderr.take() {
                s.read_to_string_bounded(&mut err);
            }
            let _ = fs::remove_dir_all(&tx_dir);
            panic!("parent driver mode '{mode}' failed (exit {code}):\nstdout={out}\nstderr={err}");
        }
        tx_dir
    };

    // 1. H10: Running portable `wisp.exe` with a user-added file (`ForeignNonEmpty`) MUST be
    // rejected BEFORE `READY` citing `user-notes.txt`!
    let foreign_portable = sandbox.join("PortableWithUserFile");
    fs::create_dir_all(&foreign_portable).unwrap();
    fs::write(foreign_portable.join("README.txt"), b"readme").unwrap();
    fs::write(
        foreign_portable.join("user-notes.txt"),
        b"important user file",
    )
    .unwrap();
    let tx1 = run_as_real_parent(&foreign_portable, "expect_foreign_reject");
    let _ = fs::remove_dir_all(&tx1);

    // 2. H10: Running native `wisp.exe` with a corrupt `.wisp-install.json` (`Inconsistent`) MUST
    // be rejected BEFORE `READY` as inconsistent!
    let corrupt_native = sandbox.join("NativeCorruptReceipt");
    fs::create_dir_all(&corrupt_native).unwrap();
    fs::write(
        corrupt_native.join(INSTALL_RECEIPT_FILENAME),
        b"{corrupt-json",
    )
    .unwrap();
    let tx2 = run_as_real_parent(&corrupt_native, "expect_corrupt_reject");
    let _ = fs::remove_dir_all(&tx2);

    // 3. H4 + M3: Running clean portable `wisp.exe` reaches `READY`, accepts `ARM:` -> `ARMED`,
    // and exits cleanly on `ABORT` without mutating `wisp.exe`!
    let clean_abort = sandbox.join("CleanPortableAbort");
    fs::create_dir_all(&clean_abort).unwrap();
    fs::write(clean_abort.join("README.txt"), b"v1 readme").unwrap();
    fs::write(clean_abort.join("LICENSE"), b"All rights reserved").unwrap();
    let tx3 = run_as_real_parent(&clean_abort, "arm_then_abort");
    assert_eq!(
        fs::read(clean_abort.join("README.txt")).unwrap(),
        b"v1 readme"
    );
    let _ = fs::remove_dir_all(&tx3);

    // 3b. M3: Broken stdout pipe BEFORE `GO_ACK` causes helper to abort inertly WITHOUT mutating!
    let clean_broken_stdout = sandbox.join("CleanPortableBrokenStdout");
    fs::create_dir_all(&clean_broken_stdout).unwrap();
    fs::write(clean_broken_stdout.join("README.txt"), b"v1 readme").unwrap();
    fs::write(clean_broken_stdout.join("LICENSE"), b"All rights reserved").unwrap();
    let tx3b = run_as_real_parent(&clean_broken_stdout, "broken_stdout_before_go_ack");
    assert_eq!(
        fs::read(clean_broken_stdout.join("README.txt")).unwrap(),
        b"v1 readme",
        "helper MUST NOT mutate files when GO_ACK delivery fails on broken stdout"
    );
    let _ = fs::remove_dir_all(&tx3b);

    // 4. M3: REAL positive end-to-end standard-user CLI-to-helper portable update (`READY` ->
    // `ARM:` -> `ARMED` -> `GO` -> `GO_ACK`, parent exits, helper applies atomic update and writes
    // `result.json`) under ONE single overall `deadline` (no compounding deadlines)!
    let clean_commit = sandbox.join("CleanPortableCommit");
    fs::create_dir_all(&clean_commit).unwrap();
    fs::write(clean_commit.join("README.txt"), b"v1 readme").unwrap();
    fs::write(clean_commit.join("LICENSE"), b"All rights reserved").unwrap();
    let tx4 = run_as_real_parent(&clean_commit, "arm_then_go_commit");
    let _tx4_cleanup = CleanupDirGuard(tx4.clone());

    let result_path = tx4.join("result.json");
    let result_text = loop {
        if let Ok(txt) = fs::read_to_string(&result_path)
            && !txt.trim().is_empty()
        {
            break txt;
        }
        if Instant::now() >= deadline {
            panic!("positive standard-user portable update did not finish within bounded deadline");
        }
        std::thread::sleep(Duration::from_millis(30));
    };
    let result_json: serde_json::Value =
        serde_json::from_str(&result_text).expect("parse helper result.json");
    assert_eq!(
        result_json
            .get("exit_code")
            .and_then(serde_json::Value::as_i64),
        Some(0),
        "positive standard-user helper update must exit 0: {result_text}"
    );
    assert_eq!(
        result_json
            .get("reason")
            .and_then(serde_json::Value::as_str),
        Some("ok")
    );
    assert_eq!(
        result_json
            .get("rollback")
            .and_then(serde_json::Value::as_str),
        Some("committed")
    );
    assert!(
        result_json
            .get("message")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|m| m.contains("v0.2.0")),
        "unexpected message: {result_text}"
    );
    assert_eq!(
        fs::read(clean_commit.join("README.txt")).unwrap(),
        b"Wisp README"
    );
    assert!(
        fs::read(clean_commit.join(PRIMARY_EXE_NAME))
            .unwrap()
            .ends_with(b"R5_HANDOFF_V2_COMMITTED"),
        "target wisp.exe must contain updated v0.2.0 bytes after real helper commit"
    );
    assert!(
        !clean_commit.join(".wisp-tx-journal.json").exists(),
        "committed journal must be cleaned after positive helper update"
    );
    while TxDirLease::is_busy_or_unknown(&tx4) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

trait BoundedReadExt {
    fn read_to_string_bounded(&mut self, dst: &mut String);
}

impl<R: std::io::Read> BoundedReadExt for R {
    fn read_to_string_bounded(&mut self, dst: &mut String) {
        use std::io::Read as _;
        let _ = self.take(4096).read_to_string(dst);
    }
}
