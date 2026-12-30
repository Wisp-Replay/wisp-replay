//! Open, versioned loopback IPC, clip sidecar, and companion extension contract for Wisp.
//!
//! Licensed under Apache-2.0 and intentionally free of OS-specific dependencies so open-source
//! `wisp-replay`, companion extensions, and external tooling can interoperate across process
//! boundaries without static linking or lockstep deploys.

pub mod client;
pub mod endpoint;
pub mod extensions;
pub mod protocol;
pub mod sidecar;

use std::fmt;
use std::io;

/// Wire protocol version for companion loopback JSON RPC and event streaming.
pub const PROTOCOL_VERSION: u32 = 1;

/// Schema version for `<clip>.wisp.json` open clip sidecars.
pub const SIDECAR_SCHEMA_VERSION: u32 = 1;

/// Schema version for `%LOCALAPPDATA%\Wisp\extensions\<id>.json` companion manifests.
pub const EXTENSION_MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Maximum serialized IPC frame size (2 MiB) enforced by both sender and receiver.
pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;

pub use client::{CompanionClient, CompanionEventStream, CompanionSession, DaemonHello};
pub use endpoint::{DaemonEndpointFile, InstallFlavor};
pub use extensions::{DiscoveredExtension, ExtensionManifest, discover_extensions};
pub use protocol::{
    CompanionAction, CompanionEnvelopeReq, CompanionEvent, CompanionRequest, CompanionResponse,
    ErrorCode, encode_json_frame, read_json_frame, write_json_frame,
};
pub use sidecar::{
    ClipAudioTrackMeta, ClipBookmarkMeta, ClipClockMeta, ClipSidecar, ClipSummary,
    SIDECARS_SUBDIR_NAME, WISP_METADATA_DIR_NAME, clip_sidecar_path, detect_vfr_drop_flag,
    ensure_wisp_metadata_dir, find_clip_sidecar_path, hide_wisp_ancestor_dir,
    legacy_clip_sidecar_path, mark_directory_hidden_on_windows, read_sidecar, write_sidecar_atomic,
};

/// Unified error type returned by `wisp-ipc` serialization, validation, and transport helpers.
#[derive(Debug)]
pub enum IpcError {
    Io(io::Error),
    Json(serde_json::Error),
    TomlDe(toml::de::Error),
    TomlSer(toml::ser::Error),
    FrameTooLarge(usize),
    EmptyFrame,
    InvalidUtf8(std::string::FromUtf8Error),
    Validation(String),
    Protocol { code: ErrorCode, message: String },
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "IPC I/O error: {err}"),
            Self::Json(err) => write!(f, "IPC JSON error: {err}"),
            Self::TomlDe(err) => write!(f, "IPC TOML decode error: {err}"),
            Self::TomlSer(err) => write!(f, "IPC TOML encode error: {err}"),
            Self::FrameTooLarge(len) => {
                write!(
                    f,
                    "IPC frame size {len} exceeds maximum {MAX_FRAME_BYTES} bytes"
                )
            }
            Self::EmptyFrame => f.write_str("IPC frame was empty (0 bytes)"),
            Self::InvalidUtf8(err) => write!(f, "IPC UTF-8 error: {err}"),
            Self::Validation(msg) => write!(f, "IPC validation error: {msg}"),
            Self::Protocol { code, message } => write!(f, "IPC error ({code:?}): {message}"),
        }
    }
}

impl std::error::Error for IpcError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::TomlDe(err) => Some(err),
            Self::TomlSer(err) => Some(err),
            Self::InvalidUtf8(err) => Some(err),
            Self::FrameTooLarge(_)
            | Self::EmptyFrame
            | Self::Validation(_)
            | Self::Protocol { .. } => None,
        }
    }
}

impl From<io::Error> for IpcError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<serde_json::Error> for IpcError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl From<toml::de::Error> for IpcError {
    fn from(value: toml::de::Error) -> Self {
        Self::TomlDe(value)
    }
}

impl From<toml::ser::Error> for IpcError {
    fn from(value: toml::ser::Error) -> Self {
        Self::TomlSer(value)
    }
}

impl From<std::string::FromUtf8Error> for IpcError {
    fn from(value: std::string::FromUtf8Error) -> Self {
        Self::InvalidUtf8(value)
    }
}

/// Constant-time byte-slice equality check for bearer session token verification.
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
