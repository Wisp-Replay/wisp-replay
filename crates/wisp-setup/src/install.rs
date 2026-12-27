//! Thin setup orchestrator delegating 100% of validation, ownership, locking, quiescing,
//! journaled replacement, HKCU integration, Inno migration, and recovery to `wisp-install-common`.

use std::path::{Path, PathBuf};

use wisp_install_common::archive::{ExtractedPayloadFile, extract_verified_zip_bytes};
use wisp_install_common::identity::{ExitReason, InstallError};
use wisp_install_common::manifest::verify_bytes_sha256;
use wisp_install_common::paths::generate_tx_id;
use wisp_install_common::receipt::{
    InstallClassification, classify_install_dir, read_existing_preferences,
};
use wisp_install_common::registry::read_existing_install_location;
use wisp_install_common::transaction::{
    PayloadTransactionRequest, ProgressUpdate, TransactionCommitReport, TransactionMode,
    execute_extracted_payload_transaction,
};

pub const SETUP_VERSION: &str = env!("WISP_SETUP_VERSION");
pub const HAS_EMBEDDED_PAYLOAD: bool = env!("WISP_SETUP_HAS_PAYLOAD").len() == 1
    && env!("WISP_SETUP_HAS_PAYLOAD").as_bytes()[0] == b'1';
pub const EMBEDDED_PAYLOAD_SHA256: &str = env!("WISP_SETUP_PAYLOAD_SHA256");
pub const EMBEDDED_PAYLOAD_BYTES: &str = env!("WISP_SETUP_PAYLOAD_BYTES");
const EMBEDDED_PAYLOAD_ZIP: &[u8] = include_bytes!(env!("WISP_SETUP_PAYLOAD_PATH"));

#[derive(Clone, Debug)]
pub struct InstallOptions {
    pub install_dir: PathBuf,
    pub autostart: bool,
    pub desktop_shortcut: bool,
    pub launch_after: bool,
    pub repair: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        let dir = default_install_dir();
        let prefs = read_existing_preferences(&dir);
        Self {
            install_dir: dir,
            autostart: prefs.autostart,
            desktop_shortcut: prefs.desktop_shortcut,
            launch_after: true,
            repair: false,
        }
    }
}

/// Resolve the default per-user install directory (preferring a validated existing native or
/// legacy Inno installation, otherwise `%LOCALAPPDATA%\Programs\Wisp`).
#[must_use]
pub fn default_install_dir() -> PathBuf {
    if let Some(existing) = read_existing_install_location() {
        return existing;
    }
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Programs")
        .join("Wisp")
}

/// Returns `true` when `dir` is a positively identified existing Wisp installation (native receipt
/// or corroborated legacy Inno Setup registration — never an unrelated folder!).
#[must_use]
pub fn is_existing_install(dir: &Path) -> bool {
    matches!(
        classify_install_dir(dir),
        Ok(InstallClassification::NativeInstalled(_)
            | InstallClassification::LegacyInno { .. }
            | InstallClassification::Inconsistent { .. })
    )
}

/// Strictly verify AND extract the embedded release ZIP payload once (`L5`):
/// non-empty, SHA-256 parity against compile-time digest, narrow ZIP structure, CRC-32, and deep
/// PE32+ x64 validation on `wisp.exe` + `wisp-maintenance.exe`.
pub fn verify_and_extract_embedded_payload() -> Result<Vec<ExtractedPayloadFile>, InstallError> {
    if !HAS_EMBEDDED_PAYLOAD || EMBEDDED_PAYLOAD_ZIP.is_empty() {
        return Err(InstallError::new(
            ExitReason::PayloadIntegrity,
            "This wisp-setup binary was built without an embedded release payload (development build). Package with scripts/package-release.ps1 before distributing.",
        ));
    }
    verify_bytes_sha256(EMBEDDED_PAYLOAD_ZIP, EMBEDDED_PAYLOAD_SHA256)?;
    extract_verified_zip_bytes(EMBEDDED_PAYLOAD_ZIP)
}

/// Run the full 8-phase durable per-user installation / upgrade / Inno migration / repair
/// with single-pass ZIP decompression (`L5`).
pub fn run_install(
    opts: &InstallOptions,
    on_progress: impl FnMut(ProgressUpdate),
) -> Result<TransactionCommitReport, InstallError> {
    let extracted = verify_and_extract_embedded_payload()?;

    let req = PayloadTransactionRequest {
        tx_id: generate_tx_id(),
        target_dir: opts.install_dir.clone(),
        target_version: SETUP_VERSION.to_string(),
        expected_install_id: None,
        expected_target_binding: None,
        mode: TransactionMode::Setup {
            autostart: opts.autostart,
            desktop_shortcut: opts.desktop_shortcut,
            repair: opts.repair,
        },
        launch_after: opts.launch_after,
    };
    execute_extracted_payload_transaction(&req, &extracted, on_progress)
}
