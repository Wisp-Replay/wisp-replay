//! Cross-session exclusive maintenance lock, elevation policy, bound Authenticode (`WinVerifyTrust`
//! + verified signer chain CN) verification, acknowledged local IPC shutdown client, and verified
//!   process-handle waiting with initiating-parent exemption for silent uninstall (`R1`, `H12`, `H16`, `H19`).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_LOCK_VIOLATION,
    ERROR_NO_MORE_FILES, ERROR_SHARING_VIOLATION, FILETIME, GetLastError, HANDLE, LPARAM,
    WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Security::Cryptography::{
    CERT_NAME_ATTR_TYPE, CertGetNameStringW, szOID_COMMON_NAME,
};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
    WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
    WTHelperGetProvCertFromChain, WTHelperGetProvSignerFromChain, WTHelperProvDataFromStateData,
    WinVerifyTrust,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, OPEN_ALWAYS,
    UnlockFileEx,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::IO::OVERLAPPED;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
    WaitForMultipleObjects, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowThreadProcessId, PostMessageW, RegisterWindowMessageW,
};
use windows_core::PCWSTR;

use crate::env::{OsIntegrationEnv, RealWindowsEnv};
use crate::identity::{
    ExitReason, GRACEFUL_EXIT_MSG_NAME, InstallError, MAINTENANCE_LOCK_FILENAME, PRIMARY_EXE_NAME,
    ShutdownResponse, TRAY_WINDOW_CLASS, TRAY_WINDOW_TITLE, now_utc_iso8601,
};
use crate::manifest::{constant_time_eq, sha256_hex_file};
use crate::paths::{
    PathProbe, create_private_dir, files_share_same_ntfs_id, generate_random_u64,
    maintenance_root_dir, path_to_wide_z, paths_equal_case_insensitive, probe_win32_attributes,
    reject_reparse_points_in_ancestry, to_wide_z,
};

const MAX_IPC_FRAME_BYTES: usize = 256 * 1024;

/// Verified Windows process identity (`pid` + exact kernel creation timestamp `FILETIME`)
/// preventing PID-reuse collisions (`R1`, `H5`).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub creation_time_100ns: u64,
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

/// Fallible process identity verification verdict (`M2`): explicitly separates proven exit/reuse
/// from inaccessible or indeterminate process metadata so maintenance/cleanup NEVER mistakes an
/// unknown status for a clean exit!
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessIdentityStatus {
    /// Process is confirmed live with matching PID and kernel creation timestamp.
    AliveMatching,
    /// Process is proven exited (`ERROR_INVALID_PARAMETER`) OR PID was reused by a newer process.
    ExitedOrReused,
    /// Process status could not be proven (e.g. `ERROR_ACCESS_DENIED`, `GetProcessTimes` error).
    Unknown { win32_code: u32 },
}

/// Query exact kernel process creation timestamp (`FILETIME` 100ns ticks) on an open handle,
/// returning the Win32 error code on failure (`M2`).
fn query_handle_creation_time_checked(handle: HANDLE) -> Result<u64, u32> {
    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: Read-only `GetProcessTimes` on valid `PROCESS_QUERY_LIMITED_INFORMATION` handle.
    if unsafe { GetProcessTimes(handle, &mut create, &mut exit, &mut kernel, &mut user) }.is_ok() {
        Ok(filetime_to_u64(create))
    } else {
        Err(unsafe { GetLastError().0 })
    }
}

fn query_handle_creation_time(handle: HANDLE) -> Option<u64> {
    query_handle_creation_time_checked(handle).ok()
}

fn handle_identity_status(
    handle: HANDLE,
    pid: u32,
    identity: ProcessIdentity,
) -> ProcessIdentityStatus {
    if pid != identity.pid {
        return ProcessIdentityStatus::ExitedOrReused;
    }
    if identity.creation_time_100ns == 0 {
        return ProcessIdentityStatus::Unknown {
            win32_code: ERROR_INVALID_PARAMETER.0,
        };
    }
    match query_handle_creation_time_checked(handle) {
        Ok(ct) if ct == identity.creation_time_100ns => ProcessIdentityStatus::AliveMatching,
        Ok(_) => ProcessIdentityStatus::ExitedOrReused,
        Err(code) => ProcessIdentityStatus::Unknown { win32_code: code },
    }
}

/// Single authoritative fallible process-identity status check (`M2`).
#[must_use]
pub fn check_process_identity_status(identity: ProcessIdentity) -> ProcessIdentityStatus {
    if identity.pid == 0 || identity.creation_time_100ns == 0 {
        return ProcessIdentityStatus::Unknown {
            win32_code: ERROR_INVALID_PARAMETER.0,
        };
    }
    // SAFETY: Read-only limited query handle.
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, identity.pid) {
            Ok(h) => {
                let status = handle_identity_status(h, identity.pid, identity);
                let _ = CloseHandle(h);
                status
            }
            Err(_) => {
                let code = GetLastError();
                if code == ERROR_INVALID_PARAMETER {
                    ProcessIdentityStatus::ExitedOrReused
                } else {
                    ProcessIdentityStatus::Unknown { win32_code: code.0 }
                }
            }
        }
    }
}

/// Return the verified `(pid, creation_time_100ns)` identity of the current process (`R1`).
#[must_use]
pub fn current_process_identity() -> ProcessIdentity {
    let pid = std::process::id();
    // SAFETY: `GetCurrentProcess()` pseudo-handle requires no close.
    let ct = query_handle_creation_time(unsafe { GetCurrentProcess() }).unwrap_or(0);
    ProcessIdentity {
        pid,
        creation_time_100ns: ct,
    }
}

/// Query the verified `(pid, creation_time_100ns)` identity of another process by PID.
pub fn query_process_identity(pid: u32) -> Option<ProcessIdentity> {
    // SAFETY: Read-only limited query handle.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let ct = query_handle_creation_time(h);
        let _ = CloseHandle(h);
        ct.map(|creation_time_100ns| ProcessIdentity {
            pid,
            creation_time_100ns,
        })
    }
}

/// Query the kernel-recorded parent PID (`th32ParentProcessID`) of the current process (`Finding 5`).
#[must_use]
pub fn query_current_parent_pid() -> Option<u32> {
    let self_pid = std::process::id();
    // SAFETY: Read-only Toolhelp32 process snapshot inspecting our own `th32ParentProcessID`.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut pe = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = None;
        let mut has = Process32FirstW(snap, &mut pe).is_ok();
        while has {
            if pe.th32ProcessID == self_pid {
                found = Some(pe.th32ParentProcessID);
                break;
            }
            has = Process32NextW(snap, &mut pe).is_ok();
        }
        let _ = CloseHandle(snap);
        found.filter(|&p| p != 0 && p != self_pid)
    }
}

/// Structured terminal `GO` handoff failure distinguishing a helper proven dead/inert before
/// touching disk from an ambiguous failure where helper liveness could not be ruled out (`H4`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GoDeliveryError {
    /// The armed helper verifiably exited while the parent was still alive (proven inert:
    /// cannot have passed parent-exit wait). Caller can safely recover its committed shutdown
    /// reservation and keep running.
    HelperExitedInert(String),
    /// Delivery or acknowledgement failed and the helper could not be reaped cleanly. Caller MUST
    /// NOT resume recording under an ambiguous helper; perform a controlled exit/reconciliation.
    Ambiguous(String),
}

impl std::fmt::Display for GoDeliveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HelperExitedInert(m) | Self::Ambiguous(m) => f.write_str(m),
        }
    }
}

fn wait_child_exit_until(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    loop {
        if let Ok(Some(st)) = child.try_wait() {
            return Some(st);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return kill_and_reap_child_until(child, deadline);
        }
        thread::sleep(Duration::from_millis(15).min(rem));
    }
}

fn kill_and_reap_child_until(child: &mut Child, deadline: Instant) -> Option<ExitStatus> {
    if let Ok(Some(st)) = child.try_wait() {
        return Some(st);
    }
    let _ = child.kill();
    let now = Instant::now();
    let final_deadline = if deadline > now {
        deadline.min(now + Duration::from_millis(150))
    } else {
        now + Duration::from_millis(50)
    };
    loop {
        if let Ok(Some(st)) = child.try_wait() {
            return Some(st);
        }
        if Instant::now() >= final_deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn write_pipe_line_bounded(
    mut stdin: ChildStdin,
    line: String,
    deadline: Instant,
) -> Result<ChildStdin, String> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err("Deadline expired before writing to maintenance helper pipe.".into());
    }
    let (tx, rx) = mpsc::channel::<Result<ChildStdin, String>>();
    thread::spawn(move || {
        let res = writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .map(|()| stdin)
            .map_err(|e| e.to_string());
        let _ = tx.send(res);
    });
    let rem_after_spawn = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(rem_after_spawn) {
        Ok(res) => res,
        Err(_) => Err("Timed out writing to maintenance helper pipe.".into()),
    }
}

/// Authenticated parent-side session for the inert helper handshake (`READY` -> optional `ARM`/`ARMED`
/// -> `GO`/`GO_ACK` or `ABORT`) over inherited anonymous pipes (`Findings 5, 9, 10, 12`, `H4`, `M3`).
///
/// Carries ONE overall monotonic `overall_deadline` across spawn, plan write, `READY`, `ARM`/`ARMED`,
/// `GO`/`GO_ACK`, `ABORT`, and bounded child kill/reap waits so phase deadlines never compound!
pub struct MaintenancePipeSession {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout_rx: mpsc::Receiver<Result<String, String>>,
    overall_deadline: Instant,
    armed: bool,
}

impl MaintenancePipeSession {
    /// Spawn `helper_exe --handoff-pipe` with inherited anonymous pipes, transmit `plan` over stdin,
    /// and wait within ONE shared monotonic `preflight_timeout` for the helper's explicit `READY`
    /// acknowledgment (or structured `ERROR:<code>:<message>` failure) while parent is alive (`M3`)!
    pub fn spawn_and_await_ready(
        helper_exe: &Path,
        work_dir: &Path,
        plan: &crate::transaction::MaintenancePlan,
        preflight_timeout: Duration,
    ) -> Result<Self, InstallError> {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let deadline = Instant::now() + preflight_timeout;
        let plan_json = serde_json::to_string(plan).map_err(|e| {
            InstallError::new(
                ExitReason::Unclassified,
                format!("Failed serializing maintenance pipe handoff: {e}"),
            )
        })?;
        if plan_json.contains(['\n', '\r']) {
            return Err(InstallError::new(
                ExitReason::Unclassified,
                "Serialized maintenance handoff unexpectedly contained newline.",
            ));
        }

        let mut child = Command::new(helper_exe)
            .arg("--handoff-pipe")
            .current_dir(work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| {
                InstallError::new(
                    ExitReason::Unclassified,
                    format!("Failed launching native maintenance helper: {e}"),
                )
            })?;

        let stdout = child.stdout.take().ok_or_else(|| {
            let _ = kill_and_reap_child_until(&mut child, deadline);
            InstallError::new(
                ExitReason::Unclassified,
                "Failed attaching stdout pipe to maintenance helper.",
            )
        })?;
        let stdin = child.stdin.take().ok_or_else(|| {
            let _ = kill_and_reap_child_until(&mut child, deadline);
            InstallError::new(
                ExitReason::Unclassified,
                "Failed attaching stdin pipe to maintenance helper.",
            )
        })?;

        let (tx, rx) = mpsc::channel::<Result<String, String>>();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout.take(64 * 1024));
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        let _ =
                            tx.send(Err("Maintenance helper closed stdout unexpectedly.".into()));
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ =
                            tx.send(Err(format!("Failed reading maintenance helper pipe: {e}")));
                        break;
                    }
                }
            }
        });

        let stdin = match write_pipe_line_bounded(stdin, plan_json, deadline) {
            Ok(s) => s,
            Err(e) => {
                let _ = kill_and_reap_child_until(&mut child, deadline);
                return Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    format!("Failed delivering maintenance handoff over pipe: {e}"),
                ));
            }
        };

        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem) {
            Ok(Ok(line)) => {
                let trimmed = line.trim();
                if trimmed == "READY" {
                    Ok(Self {
                        child,
                        stdin: Some(stdin),
                        stdout_rx: rx,
                        overall_deadline: deadline,
                        armed: false,
                    })
                } else if let Some(rest) = trimmed.strip_prefix("ERROR:") {
                    drop(stdin);
                    let status = wait_child_exit_until(&mut child, deadline);
                    let (reason, msg) = if let Some((code_str, detail)) = rest.split_once(':') {
                        let code = code_str.parse::<i32>().unwrap_or_else(|_| {
                            status
                                .and_then(|s| s.code())
                                .unwrap_or(ExitReason::Unclassified.code())
                        });
                        (ExitReason::from_code(code), detail.trim().to_string())
                    } else {
                        let code = status
                            .and_then(|s| s.code())
                            .unwrap_or(ExitReason::Unclassified.code());
                        (ExitReason::from_code(code), rest.trim().to_string())
                    };
                    Err(InstallError::new(reason, msg))
                } else {
                    drop(stdin);
                    let _ = kill_and_reap_child_until(&mut child, deadline);
                    Err(InstallError::new(
                        ExitReason::Unclassified,
                        format!("Unexpected preflight reply from maintenance helper: '{trimmed}'"),
                    ))
                }
            }
            Ok(Err(err_msg)) => {
                drop(stdin);
                let status = wait_child_exit_until(&mut child, deadline);
                let code = status
                    .and_then(|s| s.code())
                    .unwrap_or(ExitReason::Unclassified.code());
                let reason = if code == 0 {
                    ExitReason::Unclassified
                } else {
                    ExitReason::from_code(code)
                };
                Err(InstallError::new(reason, err_msg))
            }
            Err(_) => {
                drop(stdin);
                let _ = kill_and_reap_child_until(&mut child, deadline);
                Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    "Timed out waiting for maintenance helper preflight confirmation.",
                ))
            }
        }
    }

    /// Check whether the waiting helper child is still alive (`H4`).
    #[must_use]
    pub fn is_child_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Step 2a (`H4`, `M3`): Deliver `ARM:<child_pids>` and await the helper's explicit `ARMED`
    /// reply strictly within the session's overall monotonic deadline (clamped by `timeout`),
    /// keeping the helper 100% INERT until `authorize_armed_go()` runs!
    pub fn arm(&mut self, child_pids: &[u32], timeout: Duration) -> Result<(), InstallError> {
        let deadline = self.overall_deadline.min(Instant::now() + timeout);
        let stdin = self.stdin.take().ok_or_else(|| {
            InstallError::new(
                ExitReason::Unclassified,
                "Maintenance helper pipe already closed before ARM handshake.",
            )
        })?;
        let csv = child_pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let stdin = match write_pipe_line_bounded(stdin, format!("ARM:{csv}"), deadline) {
            Ok(s) => s,
            Err(e) => {
                let _ = kill_and_reap_child_until(&mut self.child, deadline);
                return Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    format!("Failed sending ARM handshake to maintenance helper: {e}"),
                ));
            }
        };
        let rem = deadline.saturating_duration_since(Instant::now());
        match self.stdout_rx.recv_timeout(rem) {
            Ok(Ok(line)) if line.trim() == "ARMED" => {
                self.stdin = Some(stdin);
                self.armed = true;
                Ok(())
            }
            Ok(Ok(line)) => {
                drop(stdin);
                let _ = kill_and_reap_child_until(&mut self.child, deadline);
                Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    format!(
                        "Maintenance helper rejected ARM handshake: '{}'",
                        line.trim()
                    ),
                ))
            }
            Ok(Err(e)) => {
                drop(stdin);
                let _ = wait_child_exit_until(&mut self.child, deadline);
                Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    format!("Maintenance helper exited before confirming ARM: {e}"),
                ))
            }
            Err(_) => {
                drop(stdin);
                let _ = kill_and_reap_child_until(&mut self.child, deadline);
                Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    "Timed out waiting for maintenance helper ARM confirmation.",
                ))
            }
        }
    }

    /// Step 2b (`H4`, `M3`): Send terminal `GO` to an already-`ARMED` helper and REQUIRE explicit
    /// `GO_ACK` within ONE bounded deadline!
    ///
    /// Because the helper cannot start mutating files while the parent process is still alive, a
    /// helper that is verifiably killed/exited on failure is proven inert (`HelperExitedInert`),
    /// allowing the caller to recover its committed shutdown lease and keep running cleanly.
    pub fn authorize_armed_go(mut self) -> Result<Child, GoDeliveryError> {
        let deadline = self
            .overall_deadline
            .min(Instant::now() + Duration::from_secs(2));
        if !self.armed {
            let reaped = kill_and_reap_child_until(&mut self.child, deadline);
            let msg = "authorize_armed_go called before arm() succeeded.".to_string();
            return Err(if reaped.is_some() {
                GoDeliveryError::HelperExitedInert(msg)
            } else {
                GoDeliveryError::Ambiguous(msg)
            });
        }
        let Some(stdin) = self.stdin.take() else {
            let reaped = kill_and_reap_child_until(&mut self.child, deadline);
            let msg = "Maintenance helper pipe already closed before GO authorization.".to_string();
            return Err(if reaped.is_some() {
                GoDeliveryError::HelperExitedInert(msg)
            } else {
                GoDeliveryError::Ambiguous(msg)
            });
        };
        let stdin = match write_pipe_line_bounded(stdin, "GO".into(), deadline) {
            Ok(s) => s,
            Err(e) => {
                let reaped = kill_and_reap_child_until(&mut self.child, deadline);
                let msg = format!("Failed sending terminal GO to armed maintenance helper: {e}");
                return Err(if reaped.is_some() {
                    GoDeliveryError::HelperExitedInert(msg)
                } else {
                    GoDeliveryError::Ambiguous(msg)
                });
            }
        };
        drop(stdin);

        let rem = deadline.saturating_duration_since(Instant::now());
        match self.stdout_rx.recv_timeout(rem) {
            Ok(Ok(line)) if line.trim() == "GO_ACK" => Ok(self.child),
            Ok(Ok(line)) => {
                let reaped = kill_and_reap_child_until(&mut self.child, deadline);
                let msg = format!(
                    "Maintenance helper returned unexpected reply after GO: '{}'",
                    line.trim()
                );
                Err(if reaped.is_some() {
                    GoDeliveryError::HelperExitedInert(msg)
                } else {
                    GoDeliveryError::Ambiguous(msg)
                })
            }
            Ok(Err(e)) => {
                let reaped = kill_and_reap_child_until(&mut self.child, deadline);
                let msg = format!("Maintenance helper closed pipe before acknowledging GO: {e}");
                Err(if reaped.is_some() {
                    GoDeliveryError::HelperExitedInert(msg)
                } else {
                    GoDeliveryError::Ambiguous(msg)
                })
            }
            Err(_) => {
                let reaped = kill_and_reap_child_until(&mut self.child, deadline);
                let msg = "Timed out waiting for maintenance helper GO_ACK confirmation.".into();
                Err(if reaped.is_some() {
                    GoDeliveryError::HelperExitedInert(msg)
                } else {
                    GoDeliveryError::Ambiguous(msg)
                })
            }
        }
    }

    /// Single-step authorization (`GO:<child_pids>` -> `GO_ACK`) for non-lease callers such as `uninstall.rs`.
    pub fn authorize_go(mut self, child_pids: &[u32]) -> Result<Child, InstallError> {
        let deadline = self
            .overall_deadline
            .min(Instant::now() + Duration::from_secs(2));
        let stdin = self.stdin.take().ok_or_else(|| {
            InstallError::new(
                ExitReason::Unclassified,
                "Maintenance helper pipe already closed before GO authorization.",
            )
        })?;
        let csv = child_pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let stdin = match write_pipe_line_bounded(stdin, format!("GO:{csv}"), deadline) {
            Ok(s) => s,
            Err(e) => {
                let _ = kill_and_reap_child_until(&mut self.child, deadline);
                return Err(InstallError::new(
                    ExitReason::Unclassified,
                    format!("Failed sending GO authorization to maintenance helper: {e}"),
                ));
            }
        };
        drop(stdin);
        let rem = deadline.saturating_duration_since(Instant::now());
        match self.stdout_rx.recv_timeout(rem) {
            Ok(Ok(line)) if line.trim() == "GO_ACK" => Ok(self.child),
            Ok(Ok(line)) => {
                let _ = kill_and_reap_child_until(&mut self.child, deadline);
                Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    format!(
                        "Maintenance helper returned unexpected reply after GO: '{}'",
                        line.trim()
                    ),
                ))
            }
            Ok(Err(e)) => {
                let _ = kill_and_reap_child_until(&mut self.child, deadline);
                Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    format!("Maintenance helper exited before acknowledging GO: {e}"),
                ))
            }
            Err(_) => {
                let _ = kill_and_reap_child_until(&mut self.child, deadline);
                Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    "Timed out waiting for maintenance helper GO_ACK confirmation.",
                ))
            }
        }
    }

    /// Cleanly abort the waiting inert helper (before or after `arm()`) and wait strictly within
    /// the session's overall monotonic deadline (clamped to 2s) for it to release `tx.helper.lease`
    /// and exit (`H4`, `M3`).
    pub fn abort(mut self) -> Option<ExitStatus> {
        let deadline = self
            .overall_deadline
            .min(Instant::now() + Duration::from_secs(2));
        if let Some(stdin) = self.stdin.take() {
            let write_deadline = deadline.min(Instant::now() + Duration::from_millis(400));
            let _ = write_pipe_line_bounded(stdin, "ABORT".into(), write_deadline);
        }
        wait_child_exit_until(&mut self.child, deadline)
    }
}

// ── Cross-Session Exclusive Maintenance Lock ────────────────────────────────────────────────

#[derive(Debug)]
pub struct MaintenanceLock {
    handle: HANDLE,
    lock_path: PathBuf,
}

impl MaintenanceLock {
    pub fn try_acquire(tx_id: &str, op_label: &str) -> Result<Self, InstallError> {
        Self::try_acquire_in_dir(&maintenance_root_dir(), tx_id, op_label)
    }

    pub fn try_acquire_in_dir(
        dir: &Path,
        tx_id: &str,
        op_label: &str,
    ) -> Result<Self, InstallError> {
        create_private_dir(dir, false)?;
        let lock_path = dir.join(MAINTENANCE_LOCK_FILENAME);
        reject_reparse_points_in_ancestry(&lock_path)?;

        let wide = path_to_wide_z(&lock_path);
        // SAFETY: Opens or creates per-user lock file in owner-verified private directory.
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
                    "Unable to open maintenance lock '{}': {e}",
                    lock_path.display()
                ),
                code,
            )
        })?;

        let mut overlapped = OVERLAPPED::default();
        // SAFETY: Acquires exclusive non-blocking OS byte-range lock on byte 0..1.
        let locked = unsafe {
            LockFileEx(
                handle,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                Some(0),
                1,
                0,
                &mut overlapped,
            )
        };
        if let Err(e) = locked {
            let err = unsafe { GetLastError() };
            unsafe {
                let _ = CloseHandle(handle);
            }
            if err == ERROR_LOCK_VIOLATION || err == ERROR_SHARING_VIOLATION {
                return Err(InstallError::with_win32(
                    ExitReason::MaintenanceBusy,
                    "Another Wisp install, update, or uninstall operation is already in progress. Please wait for it to finish and try again.",
                    err.0,
                ));
            }
            if err == ERROR_ACCESS_DENIED {
                return Err(InstallError::with_win32(
                    ExitReason::FilesystemFailed,
                    "Access denied acquiring Wisp maintenance lock.",
                    err.0,
                ));
            }
            return Err(InstallError::with_win32(
                ExitReason::MaintenanceBusy,
                format!("Failed acquiring Wisp maintenance lock: {e}"),
                err.0,
            ));
        }

        let meta_path = dir.join("maintenance.owner.txt");
        let _ = fs::write(
            &meta_path,
            format!(
                "pid={} tx={} op={} started_utc={}\n",
                std::process::id(),
                tx_id,
                op_label,
                now_utc_iso8601()
            ),
        );

        Ok(Self { handle, lock_path })
    }

    pub fn probe_is_busy() -> Result<bool, InstallError> {
        Self::probe_is_busy_in_dir(&maintenance_root_dir())
    }

    pub fn probe_is_busy_in_dir(dir: &Path) -> Result<bool, InstallError> {
        let lock_path = dir.join(MAINTENANCE_LOCK_FILENAME);
        if matches!(probe_win32_attributes(&lock_path)?, PathProbe::Missing) {
            return Ok(false);
        }
        match Self::try_acquire_in_dir(dir, "probe", "probe") {
            Ok(guard) => {
                drop(guard);
                Ok(false)
            }
            Err(err) if err.reason == ExitReason::MaintenanceBusy => Ok(true),
            Err(err) => Err(err),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for MaintenanceLock {
    fn drop(&mut self) {
        if !self.handle.is_invalid() {
            let mut overlapped = OVERLAPPED::default();
            // SAFETY: Releases byte-range lock and OS file handle cleanly.
            unsafe {
                let _ = UnlockFileEx(self.handle, Some(0), 1, 0, &mut overlapped);
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

// ── Token Elevation Policy ──────────────────────────────────────────────────────────────────

pub fn is_process_elevated() -> Result<bool, InstallError> {
    let mut token = HANDLE::default();
    // SAFETY: Queries current process token for `TokenElevation` (read-only).
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).map_err(|e| {
            InstallError::with_win32(
                ExitReason::OwnershipFailed,
                format!("Unable to query process elevation token: {e}"),
                e.code().0 as u32,
            )
        })?;
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0_u32;
        let res = GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elev).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        let _ = CloseHandle(token);
        res.map_err(|e| {
            InstallError::with_win32(
                ExitReason::OwnershipFailed,
                format!("GetTokenInformation(TokenElevation) failed: {e}"),
                e.code().0 as u32,
            )
        })?;
        Ok(elev.TokenIsElevated != 0)
    }
}

pub fn enforce_per_user_elevation_policy(allow_elevated: bool) -> Result<bool, InstallError> {
    enforce_per_user_elevation_policy_in_env(allow_elevated, &RealWindowsEnv)
}

/// Enforce the consistent per-user elevation policy using the injected `OsIntegrationEnv`
/// so isolated tests do not fail on elevated GitHub-hosted Windows runners (`H25`, `H29`).
pub fn enforce_per_user_elevation_policy_in_env(
    allow_elevated: bool,
    env: &dyn OsIntegrationEnv,
) -> Result<bool, InstallError> {
    let elevated = env.is_process_elevated()?;
    if elevated && !allow_elevated {
        return Err(InstallError::new(
            ExitReason::OwnershipFailed,
            "Wisp is a per-user application and must run without Administrator privileges. Please close this window and run Wisp normally (without 'Run as administrator').",
        ));
    }
    Ok(elevated)
}

// ── Bound Authenticode Verification (`WinVerifyTrust` + Verified Signer Chain CN, `H19`) ────

/// Verify Authenticode signature via `WinVerifyTrust` (`WINTRUST_ACTION_GENERIC_VERIFY_V2`) AND,
/// when `expected_publisher` is configured, extract the Subject Common Name (`szOID_COMMON_NAME`)
/// DIRECTLY from the verified `hWVTStateData` signer chain BEFORE `WTD_STATEACTION_CLOSE` (`H19`).
pub fn verify_authenticode_signature(
    pe_path: &Path,
    expected_publisher: Option<&str>,
) -> Result<(), InstallError> {
    reject_reparse_points_in_ancestry(pe_path)?;
    let wide = path_to_wide_z(pe_path);

    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(wide.as_ptr()),
        ..Default::default()
    };
    let mut trust_data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &raw mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;

    // SAFETY: Verifies Authenticode via `WinVerifyTrust`, inspects the verified signer's leaf
    // certificate Subject CN directly from `trust_data.hWVTStateData`, and unconditionally closes
    // state with `WTD_STATEACTION_CLOSE`.
    unsafe {
        let rc = WinVerifyTrust(
            windows::Win32::Foundation::HWND(std::ptr::null_mut()),
            &mut action,
            (&raw mut trust_data).cast(),
        );

        let verify_result = if rc != 0 {
            Err(InstallError::with_win32(
                ExitReason::PayloadIntegrity,
                format!(
                    "Authenticode signature verification failed for '{}'.",
                    pe_path.display()
                ),
                rc as u32,
            ))
        } else if let Some(want_pub) = expected_publisher.map(str::trim).filter(|s| !s.is_empty()) {
            match extract_verified_signer_common_name(trust_data.hWVTStateData) {
                Some(actual_cn) if actual_cn.eq_ignore_ascii_case(want_pub) => Ok(()),
                Some(actual_cn) => Err(InstallError::new(
                    ExitReason::PayloadIntegrity,
                    format!(
                        "Authenticode publisher CN mismatch for '{}': expected '{want_pub}', got '{actual_cn}'.",
                        pe_path.display()
                    ),
                )),
                None => Err(InstallError::new(
                    ExitReason::PayloadIntegrity,
                    format!(
                        "Unable to extract verified Authenticode Subject CN from '{}'.",
                        pe_path.display()
                    ),
                )),
            }
        } else {
            Ok(())
        };

        trust_data.dwStateAction = WTD_STATEACTION_CLOSE;
        let _ = WinVerifyTrust(
            windows::Win32::Foundation::HWND(std::ptr::null_mut()),
            &mut action,
            (&raw mut trust_data).cast(),
        );
        verify_result
    }
}

/// Extract the exact Subject Common Name (`2.5.4.3`) from the primary verified signer's leaf
/// certificate inside an active `WinVerifyTrust` `hWVTStateData` handle (`H19`).
unsafe fn extract_verified_signer_common_name(state_data: HANDLE) -> Option<String> {
    if state_data.is_invalid() || state_data.0.is_null() {
        return None;
    }
    unsafe {
        let prov_data = WTHelperProvDataFromStateData(state_data);
        if prov_data.is_null() {
            return None;
        }
        let signer = WTHelperGetProvSignerFromChain(prov_data, 0, false, 0);
        if signer.is_null() {
            return None;
        }
        let leaf_cert = WTHelperGetProvCertFromChain(signer, 0);
        if leaf_cert.is_null() {
            return None;
        }
        let p_cert = (*leaf_cert).pCert;
        if p_cert.is_null() {
            return None;
        }
        let mut name_buf = [0_u16; 256];
        let chars = CertGetNameStringW(
            p_cert,
            CERT_NAME_ATTR_TYPE,
            0,
            Some(szOID_COMMON_NAME.as_ptr().cast()),
            Some(&mut name_buf),
        );
        if chars > 1 {
            String::from_utf16(&name_buf[..(chars as usize - 1)])
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        }
    }
}

// ── Verified Process Handle Inspection & Waiting ────────────────────────────────────────────

pub fn query_process_image_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: Read-only limited query handle.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let res = query_handle_image_path(handle);
        let _ = CloseHandle(handle);
        res
    }
}

fn query_handle_image_path(handle: HANDLE) -> Option<PathBuf> {
    let mut buf = [0_u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: Read-only `QueryFullProcessImageNameW` on valid process handle.
    let ok = unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            windows_core::PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok()
    };
    if ok && len > 0 {
        String::from_utf16(&buf[..len as usize])
            .ok()
            .map(PathBuf::from)
    } else {
        None
    }
}

fn process_handle_is_signaled(handle: HANDLE) -> bool {
    // SAFETY: `handle` was opened with `SYNCHRONIZE`; a zero-time wait only observes whether the
    // process has already exited and does not mutate process state.
    unsafe { WaitForSingleObject(handle, 0) == WAIT_OBJECT_0 }
}

fn image_matches_exe(img: &Path, expected_exe: &Path) -> bool {
    paths_equal_case_insensitive(img, expected_exe)
        || (expected_exe.exists() && files_share_same_ntfs_id(img, expected_exe))
}

#[must_use]
pub fn process_matches_exe(pid: u32, expected_exe: &Path) -> bool {
    query_process_image_path(pid).is_some_and(|img| image_matches_exe(&img, expected_exe))
}

fn process_entry_exe_name(pe: &PROCESSENTRY32W) -> String {
    let end = pe
        .szExeFile
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(pe.szExeFile.len());
    String::from_utf16_lossy(&pe.szExeFile[..end])
}

fn close_all_handles(handles: Vec<(u32, HANDLE)>) {
    for (_, h) in handles {
        unsafe {
            let _ = CloseHandle(h);
        }
    }
}

/// Open Win32 `SYNCHRONIZE` handles for every currently running process whose verified full
/// executable path matches `install_dir\wisp.exe` (excluding `self_pid` and, when supplied for
/// silent uninstall, the verified `exempt_parent` process identity (`R1`, `M2`)).
///
/// Prefilters by executable basename (`wisp.exe`), verifies Toolhelp32 termination reached
/// `ERROR_NO_MORE_FILES`, and fails closed if a matching-basename candidate cannot be opened or
/// verified (never dropping inconclusive matches!).
pub fn find_verified_running_processes_in_dir(
    install_dir: &Path,
    exempt_parent: Option<ProcessIdentity>,
) -> Result<Vec<(u32, HANDLE)>, InstallError> {
    let self_pid = std::process::id();
    let target_exe = install_dir.join(PRIMARY_EXE_NAME);
    let mut found: Vec<(u32, HANDLE)> = Vec::new();

    // SAFETY: Standard Toolhelp32 process enumeration with basename prefilter + fail-closed checks.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).map_err(|e| {
            InstallError::with_win32(
                ExitReason::ShutdownConflict,
                format!("Failed enumerating running processes: {e}"),
                e.code().0 as u32,
            )
        })?;

        let mut pe = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut iter_res = Process32FirstW(snap, &mut pe);
        while iter_res.is_ok() {
            let pid = pe.th32ProcessID;
            let exe_basename = process_entry_exe_name(&pe);
            if pid != 0 && pid != self_pid && exe_basename.eq_ignore_ascii_case(PRIMARY_EXE_NAME) {
                match OpenProcess(
                    PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                    false,
                    pid,
                ) {
                    Ok(h) => {
                        // A tracked process may terminate between PID collection and this sweep.
                        // Treat a signaled handle as proven exit before querying image metadata.
                        // This avoids converting a harmless teardown race into a fail-closed update
                        // rejection while preserving strict verification for live processes.
                        if process_handle_is_signaled(h) {
                            let _ = CloseHandle(h);
                            continue;
                        }
                        let exempt_status =
                            exempt_parent.map(|ex| handle_identity_status(h, pid, ex));
                        if let Some(ProcessIdentityStatus::Unknown { win32_code }) = exempt_status {
                            let _ = CloseHandle(h);
                            let _ = CloseHandle(snap);
                            close_all_handles(found);
                            return Err(InstallError::with_win32(
                                ExitReason::ShutdownConflict,
                                format!(
                                    "Unable to verify identity of running wisp.exe PID {pid} (fail-closed)."
                                ),
                                win32_code,
                            ));
                        }
                        let is_exempt = exempt_status == Some(ProcessIdentityStatus::AliveMatching);
                        if is_exempt {
                            let _ = CloseHandle(h);
                        } else {
                            let Some(img) = query_handle_image_path(h) else {
                                let code = GetLastError().0;
                                let _ = CloseHandle(h);
                                let _ = CloseHandle(snap);
                                close_all_handles(found);
                                return Err(InstallError::with_win32(
                                    ExitReason::ShutdownConflict,
                                    format!(
                                        "Unable to inspect executable image path of running wisp.exe PID {pid} (fail-closed)."
                                    ),
                                    code,
                                ));
                            };
                            if image_matches_exe(&img, &target_exe) {
                                found.push((pid, h));
                            } else {
                                let _ = CloseHandle(h);
                            }
                        }
                    }
                    Err(e) => {
                        let code = GetLastError();
                        if code != ERROR_INVALID_PARAMETER {
                            let _ = CloseHandle(snap);
                            close_all_handles(found);
                            return Err(InstallError::with_win32(
                                ExitReason::ShutdownConflict,
                                format!(
                                    "Unable to open running wisp.exe candidate PID {pid} to verify target ownership (fail-closed): {e}"
                                ),
                                code.0,
                            ));
                        }
                    }
                }
            }
            iter_res = Process32NextW(snap, &mut pe);
        }
        let end_err = GetLastError();
        let _ = CloseHandle(snap);
        if end_err != ERROR_NO_MORE_FILES {
            close_all_handles(found);
            return Err(InstallError::with_win32(
                ExitReason::ShutdownConflict,
                "Process enumeration ended unexpectedly before scanning all processes (fail-closed).",
                end_err.0,
            ));
        }
    }
    Ok(found)
}

/// Wait on real Win32 process handles for known `pids` (verifying executable image on each opened
/// handle) until all exit or `timeout` expires. Fails closed on access-denied or unreadable image
/// metadata rather than mistaking an unknown status for process exit (`M2`)!
pub fn wait_for_verified_pids_to_exit(
    pids: &[u32],
    expected_exe: &Path,
    timeout: Duration,
) -> Result<(), InstallError> {
    let self_pid = std::process::id();
    let mut handles: Vec<HANDLE> = Vec::new();
    for &pid in pids {
        if pid == 0 || pid == self_pid {
            continue;
        }
        // SAFETY: Opens process handle strictly for synchronization and fail-closed image check.
        unsafe {
            match OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                pid,
            ) {
                Ok(h) => {
                    // A child can exit after the updater collected its PID but before this wait
                    // opens the handle. A signaled handle proves the process is already gone, so
                    // no image-path verification is needed for that PID.
                    if process_handle_is_signaled(h) {
                        let _ = CloseHandle(h);
                        continue;
                    }
                    let Some(img) = query_handle_image_path(h) else {
                        if process_handle_is_signaled(h) {
                            let _ = CloseHandle(h);
                            continue;
                        }
                        let code = GetLastError().0;
                        let _ = CloseHandle(h);
                        for prev in handles {
                            let _ = CloseHandle(prev);
                        }
                        return Err(InstallError::with_win32(
                            ExitReason::ShutdownConflict,
                            format!(
                                "Unable to inspect executable image of child PID {pid} while waiting for exit (fail-closed)."
                            ),
                            code,
                        ));
                    };
                    if image_matches_exe(&img, expected_exe) {
                        handles.push(h);
                    } else {
                        let _ = CloseHandle(h);
                    }
                }
                Err(e) => {
                    let code = GetLastError();
                    if code != ERROR_INVALID_PARAMETER {
                        for prev in handles {
                            let _ = CloseHandle(prev);
                        }
                        return Err(InstallError::with_win32(
                            ExitReason::ShutdownConflict,
                            format!(
                                "Unable to verify exit status of child PID {pid} (fail-closed): {e}"
                            ),
                            code.0,
                        ));
                    }
                }
            }
        }
    }

    let result = wait_for_handles(&handles, timeout);
    for h in handles {
        unsafe {
            let _ = CloseHandle(h);
        }
    }
    result
}

/// Wait on a single verified process identity `(pid, creation_time_100ns)` to exit (`M24`, `M2`).
/// Fails closed on ambiguous `OpenProcess` or `GetProcessTimes` failures — treats ONLY
/// `ERROR_INVALID_PARAMETER` (PID absent) or proven creation-time mismatch (PID reused) as exited!
pub fn wait_for_process_identity_to_exit(
    identity: ProcessIdentity,
    timeout: Duration,
) -> Result<(), InstallError> {
    if identity.pid == 0 || identity.pid == std::process::id() {
        return Ok(());
    }
    // SAFETY: Synchronizes strictly on handle verified against `identity.creation_time_100ns`.
    unsafe {
        let h = match OpenProcess(
            PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            identity.pid,
        ) {
            Ok(h) => h,
            Err(e) => {
                let code = GetLastError();
                if code == ERROR_INVALID_PARAMETER {
                    return Ok(());
                }
                return Err(InstallError::with_win32(
                    ExitReason::ShutdownConflict,
                    format!(
                        "Unable to verify exit status of process PID {} (fail-closed): {e}",
                        identity.pid
                    ),
                    code.0,
                ));
            }
        };
        match handle_identity_status(h, identity.pid, identity) {
            ProcessIdentityStatus::ExitedOrReused => {
                let _ = CloseHandle(h);
                Ok(())
            }
            ProcessIdentityStatus::Unknown { win32_code } => {
                let _ = CloseHandle(h);
                Err(InstallError::with_win32(
                    ExitReason::ShutdownConflict,
                    format!(
                        "Unable to confirm creation timestamp of process PID {} while waiting for exit (fail-closed).",
                        identity.pid
                    ),
                    win32_code,
                ))
            }
            ProcessIdentityStatus::AliveMatching => {
                let res = wait_for_handles(&[h], timeout);
                let _ = CloseHandle(h);
                res
            }
        }
    }
}

fn wait_for_handles(handles: &[HANDLE], timeout: Duration) -> Result<(), InstallError> {
    if handles.is_empty() {
        return Ok(());
    }
    let deadline = Instant::now() + timeout;
    for chunk in handles.chunks(64) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let ms = u32::try_from(remaining.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: Standard Win32 synchronization wait on valid process handles.
        let wait_rc = unsafe {
            if chunk.len() == 1 {
                WaitForSingleObject(chunk[0], ms)
            } else {
                WaitForMultipleObjects(chunk, true, ms)
            }
        };
        if wait_rc.0 >= WAIT_OBJECT_0.0 + chunk.len() as u32 {
            return Err(InstallError::new(
                ExitReason::ShutdownConflict,
                "Timed out waiting for running Wisp processes to close. Please finish any active recording, close Wisp from the system tray, and try again.",
            ));
        }
    }
    Ok(())
}

// ── 2-Phase Acknowledged Local IPC Graceful Shutdown & Readiness Probe (`H12`, `H23`, `M26`, `M32`) ──

use wisp_ipc::DaemonEndpointFile as DaemonIpcEndpoint;

#[derive(Serialize)]
struct IpcShutdownEnvelopeReq {
    token: String,
    request: IpcShutdownRequest,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
enum IpcShutdownRequest {
    Ping,
    PrepareMaintenanceShutdown {
        request_id: u64,
        target_dir: PathBuf,
        reason: String,
    },
    CommitMaintenanceShutdown {
        request_id: u64,
    },
    CancelMaintenanceShutdown {
        request_id: u64,
    },
    QueryMaintenanceStatus {
        request_id: u64,
    },
}

#[derive(Deserialize)]
#[serde(tag = "res", rename_all = "kebab-case")]
enum IpcShutdownResponseFrame {
    Ok,
    Pong {
        pid: u32,
    },
    MaintenanceShutdown {
        response: ShutdownResponse,
        #[serde(default)]
        lease_id: u64,
        daemon_pid: u32,
        #[serde(default)]
        child_pids: Vec<u32>,
    },
    MaintenanceStatus {
        state: String,
    },
    Error {
        message: String,
    },
}

fn default_daemon_ipc_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("Wisp").join("daemon.ipc"))
}

fn generate_ipc_request_id() -> u64 {
    generate_random_u64()
}

fn write_all_with_deadline(
    stream: &mut TcpStream,
    mut buf: &[u8],
    deadline: Instant,
) -> Result<(), String> {
    while !buf.is_empty() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("IPC deadline expired while writing request.".into());
        }
        stream
            .set_write_timeout(Some(rem))
            .map_err(|e| format!("Failed setting IPC write timeout: {e}"))?;
        match stream.write(buf) {
            Ok(0) => return Err("IPC peer closed connection during write.".into()),
            Ok(n) => {
                if Instant::now() > deadline {
                    return Err("IPC deadline exceeded during write.".into());
                }
                buf = &buf[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("Failed sending IPC request: {e}")),
        }
    }
    let rem_flush = deadline.saturating_duration_since(Instant::now());
    if rem_flush.is_zero() {
        return Err("IPC deadline expired before flushing request.".into());
    }
    stream
        .set_write_timeout(Some(rem_flush))
        .map_err(|e| format!("Failed setting IPC flush timeout: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("Failed flushing IPC request: {e}"))?;
    if Instant::now() > deadline {
        return Err("IPC deadline exceeded while flushing request.".into());
    }
    Ok(())
}

/// Strictly deadline-bounded socket read recomputing remaining monotonic time before EVERY
/// `read()` syscall so fragmented responses can NEVER outlive `deadline` (`M4`).
fn read_exact_with_deadline(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    deadline: Instant,
) -> Result<(), String> {
    while !buf.is_empty() {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("IPC deadline expired while reading response.".into());
        }
        stream
            .set_read_timeout(Some(rem))
            .map_err(|e| format!("Failed setting IPC read timeout: {e}"))?;
        match stream.read(buf) {
            Ok(0) => return Err("IPC peer closed connection unexpectedly.".into()),
            Ok(n) => {
                if Instant::now() > deadline {
                    return Err("IPC deadline exceeded during fragmented response read.".into());
                }
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("Timed out or failed reading IPC response: {e}")),
        }
    }
    Ok(())
}

fn send_ipc_frame_with_deadline(
    port: u16,
    token: &str,
    request: IpcShutdownRequest,
    deadline: Instant,
) -> Result<IpcShutdownResponseFrame, String> {
    let rem_connect = deadline.saturating_duration_since(Instant::now());
    if rem_connect.is_zero() {
        return Err("IPC readiness/shutdown deadline expired before connect.".into());
    }
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, rem_connect.min(Duration::from_secs(2)))
        .map_err(|e| format!("Unable to connect to running Wisp daemon IPC endpoint: {e}"))?;

    let req = IpcShutdownEnvelopeReq {
        token: token.to_string(),
        request,
    };
    let payload =
        toml::to_string(&req).map_err(|e| format!("Failed encoding IPC shutdown request: {e}"))?;
    let bytes = payload.as_bytes();
    let len_hdr = (bytes.len() as u32).to_le_bytes();
    write_all_with_deadline(&mut stream, &len_hdr, deadline)?;
    write_all_with_deadline(&mut stream, bytes, deadline)?;

    let mut hdr = [0_u8; 4];
    read_exact_with_deadline(&mut stream, &mut hdr, deadline)?;
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_IPC_FRAME_BYTES {
        return Err("Received invalid IPC frame length from Wisp daemon.".into());
    }
    let mut body = vec![0_u8; len];
    read_exact_with_deadline(&mut stream, &mut body, deadline)?;
    let text =
        String::from_utf8(body).map_err(|_| "Received non-UTF-8 IPC response.".to_string())?;
    toml::from_str::<IpcShutdownResponseFrame>(&text)
        .map_err(|_| "Received unrecognized IPC response from Wisp daemon.".to_string())
}

/// Authenticated daemon readiness probe bounded by one caller-owned monotonic `deadline` (`M26`,
/// `M4`, Finding 13):
/// Verifies `daemon.ipc` belongs to a live daemon executing `install_dir\wisp.exe` (matching
/// `expected_pid` when `Some`, AND verifying `expected_exe_ntfs_id` / `expected_exe_sha256` without
/// re-hashing on every poll) that responds with an authenticated `Pong { pid }` before `deadline`!
#[must_use]
pub fn probe_daemon_ipc_ready_bounded(
    expected_pid: Option<u32>,
    install_dir: &Path,
    expected_exe_ntfs_id: Option<crate::paths::NtfsObjectId>,
    expected_exe_sha256: Option<&str>,
    deadline: Instant,
) -> bool {
    if Instant::now() >= deadline {
        return false;
    }
    let Some(ep_path) = default_daemon_ipc_path() else {
        return false;
    };
    let Ok(raw_bytes) = crate::paths::read_private_file_verified(&ep_path, 16 * 1024) else {
        return false;
    };
    let Ok(raw) = std::str::from_utf8(&raw_bytes) else {
        return false;
    };
    let Ok(ep): Result<DaemonIpcEndpoint, _> = toml::from_str(raw) else {
        return false;
    };
    if let Some(want_pid) = expected_pid
        && ep.pid != want_pid
    {
        return false;
    }
    let target_exe = install_dir.join(PRIMARY_EXE_NAME);
    if !process_matches_exe(ep.pid, &target_exe) {
        return false;
    }
    match ep.install_dir.as_deref() {
        Some(reg_dir) if paths_equal_case_insensitive(Path::new(reg_dir), install_dir) => {}
        _ => return false,
    }
    if let Some(want_id) = expected_exe_ntfs_id {
        if crate::paths::query_ntfs_object_id(&target_exe) != Some(want_id) {
            return false;
        }
    } else if let Some(want_sha) = expected_exe_sha256 {
        let Ok((actual_sha, _)) = sha256_hex_file(&target_exe) else {
            return false;
        };
        if !constant_time_eq(actual_sha.as_bytes(), want_sha.as_bytes()) {
            return false;
        }
    }
    let ping_deadline = deadline.min(Instant::now() + Duration::from_millis(500));
    match send_ipc_frame_with_deadline(ep.port, &ep.token, IpcShutdownRequest::Ping, ping_deadline)
    {
        Ok(IpcShutdownResponseFrame::Pong { pid }) => pid == ep.pid,
        _ => false,
    }
}

/// Convenience wrapper for one-shot readiness probes with a 500ms budget.
#[must_use]
pub fn probe_daemon_ipc_ready(
    expected_pid: Option<u32>,
    install_dir: &Path,
    expected_exe_sha256: Option<&str>,
) -> bool {
    probe_daemon_ipc_ready_bounded(
        expected_pid,
        install_dir,
        None,
        expected_exe_sha256,
        Instant::now() + Duration::from_millis(500),
    )
}

enum IpcShutdownAttempt {
    NoEndpoint,
    NotTargetInstall,
    Acknowledged {
        response: ShutdownResponse,
        daemon_pid: u32,
        child_pids: Vec<u32>,
    },
    /// Any timeout, read/write error, EOF, or malformed response from a live target daemon ->
    /// MUST abort with `ShutdownConflict` and NEVER infer legacy or bypass the recording gate (`H12`, `H23`)!
    TransportConflict(String),
}

fn try_ipc_maintenance_shutdown(
    install_dir: &Path,
    reason: &str,
    overall_deadline: Instant,
) -> IpcShutdownAttempt {
    let Some(ep_path) = default_daemon_ipc_path() else {
        return IpcShutdownAttempt::NoEndpoint;
    };
    if !ep_path.is_file() {
        return IpcShutdownAttempt::NoEndpoint;
    }
    let Ok(raw) = fs::read_to_string(&ep_path) else {
        return IpcShutdownAttempt::TransportConflict(
            "Unable to read running Wisp daemon IPC endpoint.".into(),
        );
    };
    let Ok(ep): Result<DaemonIpcEndpoint, _> = toml::from_str(&raw) else {
        return IpcShutdownAttempt::TransportConflict(
            "Running Wisp daemon IPC endpoint file is malformed.".into(),
        );
    };

    let target_exe = install_dir.join(PRIMARY_EXE_NAME);
    if !process_matches_exe(ep.pid, &target_exe) {
        if let Some(ref reg_dir) = ep.install_dir
            && !paths_equal_case_insensitive(Path::new(reg_dir), install_dir)
        {
            return IpcShutdownAttempt::NotTargetInstall;
        }
        // Stale endpoint file whose PID is no longer running `install_dir\wisp.exe`.
        return IpcShutdownAttempt::NoEndpoint;
    }

    let client_nonce = generate_ipc_request_id();
    // Phase 1: Prepare maintenance shutdown bounded by `overall_deadline` (`H23`, `M3`).
    let prep_deadline = overall_deadline.min(Instant::now() + Duration::from_secs(6));
    let prep = match send_ipc_frame_with_deadline(
        ep.port,
        &ep.token,
        IpcShutdownRequest::PrepareMaintenanceShutdown {
            request_id: client_nonce,
            target_dir: install_dir.to_path_buf(),
            reason: reason.to_string(),
        },
        prep_deadline,
    ) {
        Ok(frame) => frame,
        Err(msg) => {
            let cancel_deadline = overall_deadline.min(Instant::now() + Duration::from_millis(500));
            let _ = send_ipc_frame_with_deadline(
                ep.port,
                &ep.token,
                IpcShutdownRequest::CancelMaintenanceShutdown {
                    request_id: client_nonce,
                },
                cancel_deadline,
            );
            return IpcShutdownAttempt::TransportConflict(msg);
        }
    };

    let (lease_id, daemon_pid, child_pids) = match prep {
        IpcShutdownResponseFrame::MaintenanceShutdown {
            response: ShutdownResponse::Accepted,
            lease_id,
            daemon_pid,
            child_pids,
        } => {
            let effective_id = if lease_id != 0 {
                lease_id
            } else {
                client_nonce
            };
            (effective_id, daemon_pid, child_pids)
        }
        IpcShutdownResponseFrame::MaintenanceShutdown {
            response,
            daemon_pid,
            child_pids,
            ..
        } => {
            return IpcShutdownAttempt::Acknowledged {
                response,
                daemon_pid,
                child_pids,
            };
        }
        IpcShutdownResponseFrame::Error { message } => {
            return IpcShutdownAttempt::TransportConflict(message);
        }
        IpcShutdownResponseFrame::Ok
        | IpcShutdownResponseFrame::Pong { .. }
        | IpcShutdownResponseFrame::MaintenanceStatus { .. } => {
            return IpcShutdownAttempt::TransportConflict(
                "Received unexpected frame during maintenance shutdown prepare.".into(),
            );
        }
    };

    // Phase 2: Commit maintenance shutdown bounded by `overall_deadline` (`H23`, `M3`).
    let commit_deadline = overall_deadline.min(Instant::now() + Duration::from_secs(4));
    match send_ipc_frame_with_deadline(
        ep.port,
        &ep.token,
        IpcShutdownRequest::CommitMaintenanceShutdown {
            request_id: lease_id,
        },
        commit_deadline,
    ) {
        Ok(IpcShutdownResponseFrame::Ok)
        | Ok(IpcShutdownResponseFrame::MaintenanceShutdown {
            response: ShutdownResponse::Accepted,
            ..
        }) => IpcShutdownAttempt::Acknowledged {
            response: ShutdownResponse::Accepted,
            daemon_pid,
            child_pids,
        },
        Ok(IpcShutdownResponseFrame::Error { message }) => {
            let cancel_deadline = overall_deadline.min(Instant::now() + Duration::from_millis(500));
            let _ = send_ipc_frame_with_deadline(
                ep.port,
                &ep.token,
                IpcShutdownRequest::CancelMaintenanceShutdown {
                    request_id: lease_id,
                },
                cancel_deadline,
            );
            IpcShutdownAttempt::TransportConflict(message)
        }
        Ok(IpcShutdownResponseFrame::MaintenanceShutdown {
            response,
            daemon_pid,
            child_pids,
            ..
        }) => IpcShutdownAttempt::Acknowledged {
            response,
            daemon_pid,
            child_pids,
        },
        Ok(IpcShutdownResponseFrame::Pong { .. })
        | Ok(IpcShutdownResponseFrame::MaintenanceStatus { .. }) => {
            let cancel_deadline = overall_deadline.min(Instant::now() + Duration::from_millis(500));
            let _ = send_ipc_frame_with_deadline(
                ep.port,
                &ep.token,
                IpcShutdownRequest::CancelMaintenanceShutdown {
                    request_id: lease_id,
                },
                cancel_deadline,
            );
            IpcShutdownAttempt::TransportConflict(
                "Received unexpected response during maintenance shutdown commit.".into(),
            )
        }
        Err(msg) => {
            let query_deadline = overall_deadline.min(Instant::now() + Duration::from_millis(600));
            if let Ok(IpcShutdownResponseFrame::MaintenanceStatus { state }) =
                send_ipc_frame_with_deadline(
                    ep.port,
                    &ep.token,
                    IpcShutdownRequest::QueryMaintenanceStatus {
                        request_id: lease_id,
                    },
                    query_deadline,
                )
                && state == "committed"
            {
                return IpcShutdownAttempt::Acknowledged {
                    response: ShutdownResponse::Accepted,
                    daemon_pid,
                    child_pids,
                };
            }
            let cancel_deadline = overall_deadline.min(Instant::now() + Duration::from_millis(500));
            let _ = send_ipc_frame_with_deadline(
                ep.port,
                &ep.token,
                IpcShutdownRequest::CancelMaintenanceShutdown {
                    request_id: lease_id,
                },
                cancel_deadline,
            );
            IpcShutdownAttempt::TransportConflict(msg)
        }
    }
}

/// Verified legacy fallback ONLY when positively corroborated as a pre-IPC legacy installation.
fn try_verified_legacy_tray_shutdown(install_dir: &Path) -> Result<Option<u32>, InstallError> {
    let target_exe = install_dir.join(PRIMARY_EXE_NAME);
    let cls_w = to_wide_z(TRAY_WINDOW_CLASS);
    let ttl_w = to_wide_z(TRAY_WINDOW_TITLE);
    let msg_w = to_wide_z(GRACEFUL_EXIT_MSG_NAME);

    // SAFETY: Dedicated tray class + title + verified owning PID matching `install_dir\wisp.exe`.
    unsafe {
        let Ok(hwnd) = FindWindowW(PCWSTR(cls_w.as_ptr()), PCWSTR(ttl_w.as_ptr())) else {
            return Ok(None);
        };
        if hwnd.0.is_null() {
            return Ok(None);
        }
        let mut owner_pid = 0_u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut owner_pid));
        if owner_pid == 0
            || owner_pid == std::process::id()
            || !process_matches_exe(owner_pid, &target_exe)
        {
            return Ok(None);
        }
        let exit_msg = RegisterWindowMessageW(PCWSTR(msg_w.as_ptr()));
        if exit_msg == 0 {
            return Err(InstallError::new(
                ExitReason::ShutdownConflict,
                "Unable to register graceful-exit message for legacy Wisp daemon.",
            ));
        }
        if let Err(e) = PostMessageW(Some(hwnd), exit_msg, WPARAM(0), LPARAM(0)) {
            let err = GetLastError();
            return Err(InstallError::with_win32(
                ExitReason::ShutdownConflict,
                format!(
                    "Unable to signal running legacy Wisp instance to close ({e}). Close Wisp manually from the system tray and retry."
                ),
                err.0,
            ));
        }
        Ok(Some(owner_pid))
    }
}

/// Gracefully quiesce any running Wisp daemon + `--app-window` child processes executing from
/// `install_dir`, exempting ONLY the verified `exempt_parent` (for silent uninstall, `R1`),
/// never bypassing the recording gate on IPC failures (`H12`), and waiting on real Win32 process
/// handles until termination.
pub fn quiesce_running_wisp_in_dir(
    install_dir: &Path,
    reason: &str,
    timeout: Duration,
    exempt_parent: Option<ProcessIdentity>,
    allow_legacy_tray_fallback: bool,
) -> Result<(), InstallError> {
    let deadline = Instant::now() + timeout;
    let target_exe = install_dir.join(PRIMARY_EXE_NAME);
    let mut pids_to_wait: Vec<u32> = Vec::new();

    match try_ipc_maintenance_shutdown(install_dir, reason, deadline) {
        IpcShutdownAttempt::Acknowledged {
            response,
            daemon_pid,
            child_pids,
        } => match response {
            ShutdownResponse::Accepted => {
                pids_to_wait.push(daemon_pid);
                pids_to_wait.extend(child_pids);
            }
            ShutdownResponse::RecordingActive => {
                return Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    "Wisp is currently recording. Please stop your active recording before installing, updating, or uninstalling.",
                ));
            }
            ShutdownResponse::FinalizingRecording => {
                return Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    "Wisp is finalizing a saved clip or recording. Please wait a few seconds and retry.",
                ));
            }
            ShutdownResponse::Busy => {
                return Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    "Wisp is busy with another operation. Please wait a moment and retry.",
                ));
            }
            ShutdownResponse::Refused => {
                return Err(InstallError::new(
                    ExitReason::ShutdownConflict,
                    "Running Wisp instance refused maintenance shutdown (installation path mismatch).",
                ));
            }
        },
        IpcShutdownAttempt::NoEndpoint | IpcShutdownAttempt::NotTargetInstall => {
            // ONLY try legacy tray shutdown when independently corroborated as a legacy Inno install (`H12`, `H23`).
            if allow_legacy_tray_fallback
                && let Some(pid) = try_verified_legacy_tray_shutdown(install_dir)?
            {
                pids_to_wait.push(pid);
            }
        }
        IpcShutdownAttempt::TransportConflict(msg) => {
            return Err(InstallError::new(
                ExitReason::ShutdownConflict,
                format!(
                    "Unable to safely confirm shutdown with running Wisp instance (recording may be active): {msg}. Close Wisp manually from the system tray and retry."
                ),
            ));
        }
    }

    if !pids_to_wait.is_empty() {
        let rem = deadline.saturating_duration_since(Instant::now());
        wait_for_verified_pids_to_exit(&pids_to_wait, &target_exe, rem)?;
    }

    // Final sweep bounded by the SAME monotonic `deadline` (`R1`, `M3`).
    let remaining = find_verified_running_processes_in_dir(install_dir, exempt_parent)?;
    if !remaining.is_empty() {
        let handles: Vec<HANDLE> = remaining.iter().map(|(_, h)| *h).collect();
        let rem = deadline.saturating_duration_since(Instant::now());
        let wait_res = wait_for_handles(&handles, rem);
        for h in handles {
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        wait_res?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_lock_serializes_concurrent_acquisitions_and_identity_matches_self() {
        let dir =
            std::env::temp_dir().join(format!("wisp-lock-test-{}", crate::paths::generate_tx_id()));
        let first = MaintenanceLock::try_acquire_in_dir(&dir, "tx-test-1", "test")
            .expect("first lock acquisition should succeed");

        let second = MaintenanceLock::try_acquire_in_dir(&dir, "tx-test-2", "test");
        assert!(second.is_err());
        assert_eq!(second.unwrap_err().reason, ExitReason::MaintenanceBusy);

        drop(first);
        let third = MaintenanceLock::try_acquire_in_dir(&dir, "tx-test-3", "test")
            .expect("lock should be acquirable after release");
        drop(third);
        let _ = fs::remove_dir_all(&dir);

        let me = current_process_identity();
        assert_eq!(me.pid, std::process::id());
        assert_ne!(me.creation_time_100ns, 0);
        assert_eq!(query_process_identity(me.pid), Some(me));
    }

    #[test]
    fn round6_m4_fragmented_ipc_response_rejected_strictly_within_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut hdr = [0_u8; 4];
                if stream.read_exact(&mut hdr).is_ok() {
                    let len = u32::from_le_bytes(hdr) as usize;
                    let mut req_buf = vec![0_u8; len];
                    let _ = stream.read_exact(&mut req_buf);
                }
                let body = b"res = \"pong\"\npid = 1\n";
                let mut frame = Vec::with_capacity(4 + body.len());
                frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
                frame.extend_from_slice(body);
                // Trickle 1 byte every 150ms (total > 3 seconds) to test strict per-read deadline!
                for b in frame {
                    thread::sleep(Duration::from_millis(150));
                    if stream.write_all(&[b]).is_err() {
                        break;
                    }
                    let _ = stream.flush();
                }
            }
        });

        let started = Instant::now();
        let deadline = started + Duration::from_millis(250);
        let res = send_ipc_frame_with_deadline(port, "tok", IpcShutdownRequest::Ping, deadline);
        let elapsed = started.elapsed();
        assert!(
            res.is_err(),
            "fragmented IPC response exceeding 250ms deadline MUST fail"
        );
        assert!(
            elapsed < Duration::from_millis(480),
            "fragmented IPC read outlived 250ms deadline (elapsed={}ms)",
            elapsed.as_millis()
        );
        drop(srv);
    }
}
