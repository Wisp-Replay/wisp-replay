//! Generic companion extension manifest discovery (`%LOCALAPPDATA%\Wisp\extensions\<id>.json`).
//!
//! Keeps open-source `wisp.exe` completely free of hardcoded closed-source paths or names while
//! allowing any compatible local companion process to register capabilities cleanly.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{EXTENSION_MANIFEST_SCHEMA_VERSION, IpcError, PROTOCOL_VERSION};

const fn default_manifest_schema() -> u32 {
    EXTENSION_MANIFEST_SCHEMA_VERSION
}

const fn default_min_protocol() -> u32 {
    PROTOCOL_VERSION
}

/// Manifest JSON dropped into `%LOCALAPPDATA%\Wisp\extensions\<id>.json` by an installed companion.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ExtensionManifest {
    #[serde(default = "default_manifest_schema")]
    pub schema_version: u32,
    /// Stable lowercase slug matching `[a-z0-9][a-z0-9_-]{0,63}`.
    pub id: String,
    /// Human-readable label displayed in Wisp's Extensions UI.
    pub display_name: String,
    /// SemVer version of the installed companion executable.
    pub version: String,
    /// Absolute path to the companion executable (no `..` path traversal allowed).
    pub executable_path: PathBuf,
    /// Optional default CLI arguments passed when launching the companion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default_args: Vec<String>,
    /// Declared capability tags (e.g. `"match-review"`, `"aim-trace"`, `"analytical-share"`, `"overlay"`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Minimum `wisp-ipc` protocol version required by this companion.
    #[serde(default = "default_min_protocol")]
    pub min_protocol: u32,
    /// Optional maximum `wisp-ipc` protocol version supported by this companion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_protocol: Option<u32>,
}

/// A validated extension manifest paired with its manifest path and protocol compatibility flag.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredExtension {
    pub manifest_path: PathBuf,
    pub manifest: ExtensionManifest,
    pub protocol_compatible: bool,
}

impl ExtensionManifest {
    /// Validate manifest identifier, display name, protocol bounds, and executable path hygiene.
    pub fn validate(&self) -> Result<(), IpcError> {
        if self.schema_version == 0 {
            return Err(IpcError::Validation(
                "extension schema_version must be >= 1".into(),
            ));
        }
        if !is_valid_extension_id(&self.id) {
            return Err(IpcError::Validation(format!(
                "invalid extension id '{}': must match [a-z0-9][a-z0-9_-]{{0,63}}",
                self.id
            )));
        }
        if self.display_name.trim().is_empty() || self.display_name.len() > 80 {
            return Err(IpcError::Validation(
                "extension display_name must be 1..=80 characters".into(),
            ));
        }
        if self.display_name.chars().any(|c| c.is_control()) {
            return Err(IpcError::Validation(
                "extension display_name must not contain control characters".into(),
            ));
        }
        if !self.executable_path.is_absolute() {
            return Err(IpcError::Validation(
                "extension executable_path must be an absolute path".into(),
            ));
        }
        if self
            .executable_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(IpcError::Validation(
                "extension executable_path must not contain '..' traversal".into(),
            ));
        }
        if self.min_protocol == 0 {
            return Err(IpcError::Validation(
                "extension min_protocol must be >= 1".into(),
            ));
        }
        if let Some(max_proto) = self.max_protocol
            && max_proto < self.min_protocol
        {
            return Err(IpcError::Validation(
                "extension max_protocol must be >= min_protocol".into(),
            ));
        }
        Ok(())
    }

    /// Check whether this companion supports the running daemon's `protocol_version`.
    #[must_use]
    pub const fn is_compatible_with(&self, daemon_protocol: u32) -> bool {
        if daemon_protocol < self.min_protocol {
            return false;
        }
        match self.max_protocol {
            Some(max_proto) => daemon_protocol <= max_proto,
            None => true,
        }
    }

    /// Check whether this companion declares a given capability slug.
    #[must_use]
    pub fn has_capability(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }
}

/// Validate an extension slug (`[a-z0-9][a-z0-9_-]{0,63}`).
#[must_use]
pub fn is_valid_extension_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if !matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9') {
        return false;
    }
    bytes
        .iter()
        .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
}

/// Scan an extensions directory for valid `*.json` manifests sorted deterministically by `id`.
///
/// Malformed, unreadable, or invalid manifests are skipped gracefully so a broken third-party
/// file never impacts the core recorder daemon.
#[must_use]
pub fn discover_extensions(
    extensions_dir: &Path,
    daemon_protocol: u32,
) -> Vec<DiscoveredExtension> {
    let Ok(entries) = fs::read_dir(extensions_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_json = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_str::<ExtensionManifest>(&text) else {
            continue;
        };
        if manifest.validate().is_err() {
            continue;
        }
        let protocol_compatible = manifest.is_compatible_with(daemon_protocol);
        found.push(DiscoveredExtension {
            manifest_path: path,
            manifest,
            protocol_compatible,
        });
    }
    found.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    found.dedup_by(|a, b| a.manifest.id == b.manifest.id);
    found
}
