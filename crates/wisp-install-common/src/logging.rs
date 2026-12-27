//! Persistent per-user structured maintenance logging (`%LOCALAPPDATA%\Wisp\logs\{install,update,uninstall}.log`),
//! with explicit directory injection for isolated tests (`R7`) and boolean write-status reporting (`L12`).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::identity::{ExitReason, now_utc_iso8601};
use crate::paths::{create_private_dir, logs_root_dir};

const MAX_LOG_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MaintenanceLogKind {
    Install,
    Update,
    Uninstall,
}

impl MaintenanceLogKind {
    #[must_use]
    pub const fn filename(self) -> &'static str {
        match self {
            Self::Install => "install.log",
            Self::Update => "update.log",
            Self::Uninstall => "uninstall.log",
        }
    }
}

#[must_use]
pub fn maintenance_log_path(kind: MaintenanceLogKind) -> PathBuf {
    logs_root_dir().join(kind.filename())
}

/// Append a structured diagnostic line to the production logs directory. Returns `true` if persisted.
pub fn append_maintenance_log(
    kind: MaintenanceLogKind,
    tx_id: &str,
    event: &str,
    detail: &str,
    exit_reason: Option<ExitReason>,
    win32_code: Option<u32>,
) -> bool {
    append_maintenance_log_in_dir(
        &logs_root_dir(),
        kind,
        tx_id,
        event,
        detail,
        exit_reason,
        win32_code,
    )
}

/// Append a structured diagnostic line into an explicit `logs_dir` (for isolated tests, `R7`).
pub fn append_maintenance_log_in_dir(
    logs_dir: &Path,
    kind: MaintenanceLogKind,
    tx_id: &str,
    event: &str,
    detail: &str,
    exit_reason: Option<ExitReason>,
    win32_code: Option<u32>,
) -> bool {
    if create_private_dir(logs_dir, false).is_err() {
        return false;
    }
    let path = logs_dir.join(kind.filename());
    if let Ok(meta) = fs::metadata(&path)
        && meta.len() >= MAX_LOG_BYTES
    {
        let rotated = logs_dir.join(format!("{}.1", kind.filename()));
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&path, &rotated);
    }

    let ts = now_utc_iso8601();
    let pid = std::process::id();
    let safe_detail = detail.replace(['\r', '\n'], " ");
    let reason_part = exit_reason
        .map(|r| format!(" exit={}({})", r.code(), r.label()))
        .unwrap_or_default();
    let win32_part = win32_code
        .map(|c| format!(" win32=0x{c:08X}"))
        .unwrap_or_default();
    let line = format!(
        "[{ts}] pid={pid} tx={tx_id} event={event}{reason_part}{win32_part} | {safe_detail}\n"
    );

    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        f.write_all(line.as_bytes()).is_ok()
    } else {
        false
    }
}
