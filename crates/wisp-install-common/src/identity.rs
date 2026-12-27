//! Canonical product constants, registry layout, IPC identifiers, transaction ID validation,
//! and standardized exit-code contract shared across `wisp-setup`, `wisp-maintenance`, and
//! `replay-app`.

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const PRODUCT_ID: &str = "com.wispreplay.wisp";
pub const APP_NAME: &str = "Wisp";
pub const PRIMARY_EXE_NAME: &str = "wisp.exe";
pub const MAINTENANCE_EXE_NAME: &str = "wisp-maintenance.exe";

pub const INSTALL_RECEIPT_FILENAME: &str = ".wisp-install.json";
pub const TX_JOURNAL_FILENAME: &str = ".wisp-tx-journal.json";
pub const REPAIR_QUARANTINE_SENTINEL_FILENAME: &str = ".wisp-repair-active.json";
pub const MAINTENANCE_LOCK_FILENAME: &str = "maintenance.lock";
pub const LAST_UPDATE_RESULT_FILENAME: &str = "last-update-result.json";

pub const SINGLE_INSTANCE_MUTEX_NAME: &str = "Local\\WispSingleInstanceMutex";
pub const MAINTENANCE_MUTEX_NAME: &str = "Local\\WispMaintenanceMutex";
pub const GRACEFUL_EXIT_MSG_NAME: &str = "WispRequestGracefulExit";
pub const TRAY_WINDOW_CLASS: &str = "WispTrayClass";
pub const TRAY_WINDOW_TITLE: &str = "Wisp Tray";

pub const UNINSTALL_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Wisp";
pub const LEGACY_INNO_UNINSTALL_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\{8F6C42B1-7D9E-4C3A-9E12-5B7A9E41D6C0}_is1";
pub const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
pub const PROTOCOL_SUBKEY: &str = "Software\\Classes\\wisp";

pub const MIN_WINDOWS_BUILD: u32 = 19045;
/// Maximum allowed installation directory length in UTF-16 code units.
/// Leaves >= 80 UTF-16 units headroom for `\.wisp-stage-<24hex>\wisp-maintenance.exe` (59 units)
/// and `"<dir>\wisp.exe" --minimized` (23 units) so every derived path stays strictly <= 260
/// Windows `MAX_PATH` UTF-16 code units (`M19`).
pub const MAX_INSTALL_DIR_UTF16_UNITS: usize = 180;
pub const MAX_RUN_VALUE_UTF16_UNITS: usize = 260;

/// Standardized process exit codes for setup, update transactions, and silent uninstalls.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ExitReason {
    Ok = 0,
    Unclassified = 1,
    InvalidArgs = 2,
    UnsupportedOs = 3,
    OwnershipFailed = 4,
    MaintenanceBusy = 5,
    ShutdownConflict = 6,
    PayloadIntegrity = 7,
    FilesystemFailed = 8,
    IntegrationFailed = 9,
    RecoveryRequired = 10,
    CommittedLaunchFailed = 11,
    UserCancelled = 12,
}

impl ExitReason {
    #[must_use]
    pub const fn code(self) -> i32 {
        self as u8 as i32
    }

    #[must_use]
    pub const fn u8_code(self) -> u8 {
        self as u8
    }

    /// Recover the exact standardized `ExitReason` from a child process exit code (`R1`, `M8`).
    #[must_use]
    pub const fn from_code(code: i32) -> Self {
        match code {
            0 => Self::Ok,
            2 => Self::InvalidArgs,
            3 => Self::UnsupportedOs,
            4 => Self::OwnershipFailed,
            5 => Self::MaintenanceBusy,
            6 => Self::ShutdownConflict,
            7 => Self::PayloadIntegrity,
            8 => Self::FilesystemFailed,
            9 => Self::IntegrationFailed,
            10 => Self::RecoveryRequired,
            11 => Self::CommittedLaunchFailed,
            12 => Self::UserCancelled,
            _ => Self::Unclassified,
        }
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Unclassified => "unclassified_error",
            Self::InvalidArgs => "invalid_arguments",
            Self::UnsupportedOs => "unsupported_os",
            Self::OwnershipFailed => "ownership_or_path_validation_failed",
            Self::MaintenanceBusy => "maintenance_already_active",
            Self::ShutdownConflict => "shutdown_or_recording_conflict",
            Self::PayloadIntegrity => "payload_integrity_failed",
            Self::FilesystemFailed => "filesystem_replacement_failed",
            Self::IntegrationFailed => "windows_integration_failed",
            Self::RecoveryRequired => "recovery_or_rollback_required",
            Self::CommittedLaunchFailed => "committed_but_launch_failed",
            Self::UserCancelled => "user_cancelled",
        }
    }
}

/// Authoritative mutation / rollback status reported to UIs and maintenance result files (`M14`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackDisposition {
    /// Failed before mutating any installed files or Windows integration.
    #[default]
    NotMutated,
    /// Mutations occurred and every file + integration change rolled back cleanly.
    RolledBack,
    /// Rollback encountered an error; journal and backups were preserved for `--repair` / recovery.
    IncompleteRollback,
    /// Transaction committed durably (post-commit failure such as launch only).
    Committed,
}

/// Structured error propagated across preflight, transaction, integration, and UI layers.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstallError {
    pub reason: ExitReason,
    pub message: String,
    pub win32_code: Option<u32>,
    pub rollback: RollbackDisposition,
}

impl InstallError {
    #[must_use]
    pub fn new(reason: ExitReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            win32_code: None,
            rollback: RollbackDisposition::NotMutated,
        }
    }

    #[must_use]
    pub fn with_win32(reason: ExitReason, message: impl Into<String>, win32_code: u32) -> Self {
        Self {
            reason,
            message: message.into(),
            win32_code: Some(win32_code),
            rollback: RollbackDisposition::NotMutated,
        }
    }

    #[must_use]
    pub fn with_rollback(mut self, rollback: RollbackDisposition) -> Self {
        self.rollback = rollback;
        if rollback == RollbackDisposition::IncompleteRollback {
            self.reason = ExitReason::RecoveryRequired;
        }
        self
    }
}

impl fmt::Display for InstallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(code) = self.win32_code {
            write!(f, "{} (Win32 error 0x{code:08X})", self.message)
        } else {
            f.write_str(&self.message)
        }
    }
}

impl std::error::Error for InstallError {}

/// Strictly validate a transaction identifier (`16..=40` lowercase hex characters, `R2`).
pub fn validate_tx_id(raw: &str) -> Result<&str, InstallError> {
    if !(16..=40).contains(&raw.len())
        || !raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(InstallError::new(
            ExitReason::RecoveryRequired,
            format!("Invalid transaction identifier syntax: '{raw}'"),
        ));
    }
    Ok(raw)
}

/// Acknowledged shutdown verdict returned by the running Wisp daemon over authenticated local IPC.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShutdownResponse {
    #[default]
    Accepted,
    RecordingActive,
    FinalizingRecording,
    Busy,
    Refused,
}

/// Format the current UTC wall-clock time as ISO-8601 (`YYYY-MM-DDTHH:MM:SSZ`) without extra crates.
#[must_use]
pub fn now_utc_iso8601() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}
