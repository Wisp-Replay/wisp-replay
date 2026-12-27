//! Shared `%APPDATA%\Wisp\daemon.ipc` endpoint rendezvous schema.
//!
//! All new fields carry `#[serde(default)]` so existing `wisp-maintenance` binaries and
//! earlier `--app-window` processes continue reading `daemon.ipc` cleanly across upgrades.

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{IpcError, PROTOCOL_VERSION};

/// Distribution channel marker distinguishing pure open-source builds from official bundles.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallFlavor {
    /// Pure open-source `Wisp-Replay/wisp-replay` build (GitHub Releases).
    #[default]
    Oss,
    /// Official `wispreplay.com` bundle installer.
    Official,
}

const fn default_protocol_version() -> u32 {
    PROTOCOL_VERSION
}

/// On-disk rendezvous file written atomically with an owner-only DACL to
/// `%APPDATA%\Wisp\daemon.ipc` by the background recorder daemon.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DaemonEndpointFile {
    /// Loopback TCP port speaking Wisp's internal TOML control & maintenance protocol.
    pub port: u16,
    /// Random 128-bit hex session token authenticating both internal and companion IPC ports.
    pub token: String,
    /// OS process ID of the running `wisp.exe` daemon.
    pub pid: u32,
    /// Directory containing the running `wisp.exe` binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_dir: Option<String>,
    /// Version of the companion `wisp-ipc` JSON wire contract (`PROTOCOL_VERSION`).
    #[serde(default = "default_protocol_version")]
    pub protocol_version: u32,
    /// Loopback TCP port speaking length-prefixed JSON `wisp-ipc` companion RPC & event push.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_port: Option<u16>,
    /// SemVer string of the running `wisp.exe` daemon (e.g. `"0.1.0"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    /// Distribution channel (`"oss"` or `"official"`).
    #[serde(default)]
    pub install_flavor: InstallFlavor,
}

impl DaemonEndpointFile {
    /// Parse a `daemon.ipc` TOML document from disk.
    pub fn load_from_path(path: &Path) -> Result<Self, IpcError> {
        let text = fs::read_to_string(path)?;
        Self::parse_toml(&text)
    }

    /// Parse a `daemon.ipc` TOML string.
    pub fn parse_toml(text: &str) -> Result<Self, IpcError> {
        let ep: Self = toml::from_str(text)?;
        if ep.port == 0 {
            return Err(IpcError::Validation(
                "daemon.ipc port must be non-zero".into(),
            ));
        }
        if ep.token.trim().is_empty() {
            return Err(IpcError::Validation(
                "daemon.ipc token must not be empty".into(),
            ));
        }
        Ok(ep)
    }

    /// Serialize this endpoint descriptor as pretty TOML.
    pub fn to_toml_pretty(&self) -> Result<String, IpcError> {
        Ok(toml::to_string_pretty(self)?)
    }
}
