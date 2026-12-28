//! Shared pure-Rust updater domain types mirrored between the daemon (`replay-app`),
//! loopback IPC (`ipc.rs`), and the Settings & What's New UI (`replay-ui`).
//!
//! # Security Invariant
//! Presigned Cloudflare R2 URLs (and query strings) are NEVER stored in any struct in this
//! module so they cannot be logged, serialized over IPC, or leaked into UI state.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::config::{UpdateTrack, default_update_track};

/// Public Wisp website root URL used for changelog links.
pub const DEFAULT_WISP_WEB_URL: &str = "https://wispreplay.com";

/// Default Wisp account & closed-beta portal base URL (strictly opt-in; zero calls unless user signs in).
pub const DEFAULT_WISP_APP_URL: &str = "https://app.wispreplay.com";

/// Default Wisp API base URL for opt-in desktop sign-in & closed-beta companion installs.
pub const DEFAULT_WISP_API_URL: &str = "https://api.wispreplay.com/v1";

/// Public open-source GitHub Releases page for Wisp Replay.
pub const DEFAULT_WISP_RELEASES_URL: &str = "https://github.com/Wisp-Replay/wisp-replay/releases";

/// Detected installation mode for the running `wisp.exe`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallKind {
    /// Installed via `Wisp-Setup-v{version}-win64.exe` (`.wisp-install.json` or legacy `unins000.exe`).
    Installed,
    /// Portable ZIP extraction (no install receipt beside `wisp.exe`).
    #[default]
    Portable,
}

impl InstallKind {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Installed => "Installed",
            Self::Portable => "Portable",
        }
    }

    #[must_use]
    pub const fn artifact_label(self) -> &'static str {
        match self {
            Self::Installed => "Verified Update Package",
            Self::Portable => "Portable ZIP",
        }
    }
}

/// Structured categorized patch-note entry returned by `wisp-web` release endpoints.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ReleaseNoteItem {
    /// Visual badge (`"New"`, `"Fix"`, `"Improved"`, `"Windows"`, etc.).
    pub badge: String,
    /// Category filters (`"new"`, `"fixes"`, `"performance"`, `"games"`, etc.).
    #[serde(default)]
    pub categories: Vec<String>,
    /// Concise plain-text item description.
    pub text: String,
}

/// Non-secret changelog summary entry for the in-app What's New / Release History viewer.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ReleaseSummaryEntry {
    pub version: String,
    pub tag_name: String,
    pub track: UpdateTrack,
    #[serde(default)]
    pub wave: Option<String>,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub changelog_url: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub items: Vec<ReleaseNoteItem>,
    #[serde(default)]
    pub release_notes: String,
}

/// Non-secret verified release metadata on the active track (never contains presigned R2 URLs).
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct AvailableUpdateInfo {
    pub version: String,
    pub tag_name: String,
    pub track: UpdateTrack,
    #[serde(default)]
    pub wave: Option<String>,
    #[serde(default)]
    pub published_at: String,
    #[serde(default)]
    pub changelog_url: String,
    #[serde(default)]
    pub installer_sha256: String,
    #[serde(default)]
    pub portable_sha256: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub items: Vec<ReleaseNoteItem>,
    #[serde(default)]
    pub release_notes: String,
    #[serde(default)]
    pub attestation_verified: bool,
    /// Non-secret compact Ed25519 JWS release attestation forwarded to `wisp-maintenance` for
    /// independent verification when a release key is pinned at compile time (`B6`, `H21`).
    #[serde(default)]
    pub attestation_jws: Option<String>,
}

impl AvailableUpdateInfo {
    /// Expected lowercase 64-hex SHA-256 digest verified for in-app updates (uses the verified
    /// portable ZIP package for fast zero-popup in-place updates on both Installed and Portable).
    #[must_use]
    pub fn expected_sha256(&self, _kind: InstallKind) -> &str {
        &self.portable_sha256
    }

    /// Convert to a [`ReleaseSummaryEntry`] for unified rendering in the What's New modal.
    #[must_use]
    pub fn to_summary_entry(&self) -> ReleaseSummaryEntry {
        ReleaseSummaryEntry {
            version: self.version.clone(),
            tag_name: self.tag_name.clone(),
            track: self.track,
            wave: self.wave.clone(),
            published_at: self.published_at.clone(),
            changelog_url: self.changelog_url.clone(),
            summary: self.summary.clone(),
            items: self.items.clone(),
            release_notes: self.release_notes.clone(),
        }
    }
}

/// Deterministic, TOML-serializable lifecycle phase of the in-app updater.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum UpdaterPhase {
    #[default]
    Idle,
    Checking,
    UpToDate,
    UpdateAvailable,
    /// Running a `-beta.*` build with `Stable` track selected where `latest_stable < current`.
    SwitchToStable,
    /// Clean server response when no release is published on the track/wave yet.
    NoReleasePublished {
        message: String,
    },
    /// `Beta` track selected while signed out or session expired (HTTP 401).
    BetaSignInRequired,
    /// `Beta` track selected while signed in without an assigned experimental wave (HTTP 403).
    BetaAccessRequired {
        message: String,
    },
    /// Streaming verified release binary to `%LOCALAPPDATA%\Wisp\updates\v{version}\`.
    Downloading {
        version: String,
        bytes_downloaded: u64,
        #[serde(default)]
        total_bytes: Option<u64>,
    },
    /// Verifying SHA-256 digest and extracting allowlisted binary payload.
    Verifying {
        version: String,
    },
    /// Verified update is extracted & staged on disk, ready for an instant restart & swap
    /// (held when recording is active so active gameplay captures are never interrupted).
    ReadyToRestart {
        version: String,
    },
    /// Swapping verified files in place and relaunching Wisp cleanly.
    Installing {
        version: String,
    },
    /// Verified update is ready on disk, but the portable directory is read-only.
    ReadyInFolder {
        version: String,
        folder_path: PathBuf,
        message: String,
    },
    /// Transient transport, integrity, or launch error.
    Error {
        message: String,
    },
}

/// Read-only live updater snapshot synchronized from the resident daemon to the UI process.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct UpdaterStatusSnapshot {
    pub current_version: String,
    pub track: UpdateTrack,
    pub install_kind: InstallKind,
    pub phase: UpdaterPhase,
    #[serde(default)]
    pub release: Option<AvailableUpdateInfo>,
    #[serde(default)]
    pub assigned_wave: Option<String>,
    #[serde(default)]
    pub beta_dashboard_url: String,
    #[serde(default)]
    pub changelog_url: String,
    #[serde(default)]
    pub last_checked_unix: Option<u64>,
    #[serde(default)]
    pub release_history: Vec<ReleaseSummaryEntry>,
}

impl Default for UpdaterStatusSnapshot {
    fn default() -> Self {
        Self {
            current_version: crate::APP_VERSION.to_string(),
            track: default_update_track(),
            install_kind: InstallKind::Portable,
            phase: UpdaterPhase::Idle,
            release: None,
            assigned_wave: None,
            beta_dashboard_url: DEFAULT_WISP_RELEASES_URL.to_string(),
            changelog_url: format!("{DEFAULT_WISP_WEB_URL}/changelog"),
            last_checked_unix: None,
            release_history: Vec::new(),
        }
    }
}

impl UpdaterStatusSnapshot {
    /// True while a check, download, verification, or launch is actively in progress.
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        matches!(
            self.phase,
            UpdaterPhase::Checking
                | UpdaterPhase::Downloading { .. }
                | UpdaterPhase::Verifying { .. }
                | UpdaterPhase::Installing { .. }
        )
    }

    /// True when a newer update is available or staged on the active track (triggers shell badges).
    #[must_use]
    pub const fn has_available_update(&self) -> bool {
        matches!(
            self.phase,
            UpdaterPhase::UpdateAvailable | UpdaterPhase::ReadyToRestart { .. }
        )
    }

    /// True when an upgrade, explicit Beta -> Stable switch, or staged restart can be invoked.
    /// When release attestation pinning is configured or misconfigured, ALSO refuses unverified
    /// release snapshots at the action gate (`Finding 3`).
    #[must_use]
    pub fn is_actionable_update(&self) -> bool {
        matches!(
            self.phase,
            UpdaterPhase::UpdateAvailable
                | UpdaterPhase::SwitchToStable
                | UpdaterPhase::ReadyToRestart { .. }
        )
    }

    /// Integer download percentage (`0..=100`) when downloading with known `Content-Length`.
    #[must_use]
    pub fn download_progress_pct(&self) -> Option<u8> {
        match self.phase {
            UpdaterPhase::Downloading {
                bytes_downloaded,
                total_bytes: Some(total),
                ..
            } if total > 0 => {
                let pct = ((bytes_downloaded.saturating_mul(100)) / total).min(100);
                Some(pct as u8)
            }
            _ => None,
        }
    }

    /// Preferred web changelog destination.
    #[must_use]
    pub fn active_changelog_url(&self) -> &str {
        let fallback = if self.changelog_url.is_empty() {
            "https://wispreplay.com/changelog"
        } else {
            self.changelog_url.as_str()
        };
        self.release
            .as_ref()
            .map(|r| r.changelog_url.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback)
    }
}

/// Lifecycle phase of the strictly opt-in Wisp Account & Closed Beta extension installer.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "phase", rename_all = "kebab-case")]
pub enum AccountAddonState {
    #[default]
    SignedOut,
    SigningIn,
    Checking,
    SignedIn,
    Downloading {
        bytes_downloaded: u64,
        total_bytes: Option<u64>,
    },
    Verifying,
    Installing,
    Installed {
        version: String,
    },
    Error {
        message: String,
    },
}

/// Read-only snapshot of opt-in Wisp Account sign-in and Closed Beta companion add-on status.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AccountAddonSnapshot {
    pub state: AccountAddonState,
    pub signed_in: bool,
    #[serde(default)]
    pub access_checked: bool,
    pub email: Option<String>,
    pub display_name: Option<String>,
    pub beta_approved: bool,
    #[serde(default)]
    pub is_admin: bool,
    pub application_status: Option<String>,
    pub wave: Option<String>,
    pub addon_version: Option<String>,
    pub addon_available: bool,
    pub status_message: Option<String>,
    pub beta_portal_url: String,
}

impl Default for AccountAddonSnapshot {
    fn default() -> Self {
        Self {
            state: AccountAddonState::SignedOut,
            signed_in: false,
            access_checked: false,
            email: None,
            display_name: None,
            beta_approved: false,
            is_admin: false,
            application_status: None,
            wave: None,
            addon_version: None,
            addon_available: false,
            status_message: None,
            beta_portal_url: format!("{DEFAULT_WISP_APP_URL}/beta"),
        }
    }
}

impl AccountAddonSnapshot {
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        matches!(
            self.state,
            AccountAddonState::SigningIn
                | AccountAddonState::Checking
                | AccountAddonState::Downloading { .. }
                | AccountAddonState::Verifying
                | AccountAddonState::Installing
        )
    }

    #[must_use]
    pub fn download_progress_pct(&self) -> Option<u8> {
        match self.state {
            AccountAddonState::Downloading {
                bytes_downloaded,
                total_bytes: Some(total),
            } if total > 0 => Some(((bytes_downloaded.saturating_mul(100)) / total).min(100) as u8),
            _ => None,
        }
    }
}
