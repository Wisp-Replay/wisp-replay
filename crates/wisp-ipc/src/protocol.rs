//! Versioned length-prefixed JSON wire protocol for Wisp companion IPC (`protocol_version = 1`).

use std::io::{Read, Write};
use std::path::PathBuf;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{ClipSidecar, ClipSummary, InstallFlavor, IpcError, MAX_FRAME_BYTES};

/// Structured IPC error codes returned in `CompanionResponse::Error`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorCode {
    Unauthorized,
    ProtocolMismatch,
    NotFound,
    InvalidRequest,
    Busy,
    #[default]
    Internal,
}

/// Companion invocation actions dispatched from Wisp to a registered extension.
///
/// Well-known variants serialize as kebab-case strings (`"open-review"`, `"inspect-clip"`,
/// `"toggle-overlay"`, `"share-analytical"`), while unrecognized strings roundtrip losslessly
/// via [`CompanionAction::Custom`] for forward compatibility.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CompanionAction {
    OpenReview,
    InspectClip,
    ToggleOverlay,
    ShareAnalytical,
    Custom(String),
}

impl CompanionAction {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::OpenReview => "open-review",
            Self::InspectClip => "inspect-clip",
            Self::ToggleOverlay => "toggle-overlay",
            Self::ShareAnalytical => "share-analytical",
            Self::Custom(s) => s.as_str(),
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "open-review" => Self::OpenReview,
            "inspect-clip" => Self::InspectClip,
            "toggle-overlay" => Self::ToggleOverlay,
            "share-analytical" => Self::ShareAnalytical,
            other => Self::Custom(other.to_string()),
        }
    }
}

impl Serialize for CompanionAction {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for CompanionAction {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw))
    }
}

/// Authenticated request envelope sent by a companion client over loopback TCP.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CompanionEnvelopeReq {
    pub token: String,
    pub request: CompanionRequest,
}

/// Operations accepted on Wisp's companion loopback JSON endpoint.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum CompanionRequest {
    /// Initial capability & protocol version negotiation handshake.
    Hello {
        client_id: String,
        #[serde(default)]
        client_version: String,
        #[serde(default)]
        protocol_version: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
    },
    /// Liveness check.
    Ping,
    /// Register a running companion process as healthy/ready (supports trial activation &
    /// coordinated graceful shutdown during `wisp-maintenance` swaps).
    ReportReady {
        client_id: String,
        #[serde(default)]
        client_version: String,
        pid: u32,
    },
    /// Enumerate clips in the active clips folder (newest first).
    ListClips {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offset: Option<usize>,
    },
    /// Load open `<clip>.wisp.json` metadata (or synthesized fallback metadata) for a clip.
    GetClipMeta { clip_id_or_path: String },
    /// Upgrade this TCP connection into a push event stream (`ClipSaved`, `PlayheadTick`,
    /// `GameSessionStarted/Ended`, `PrepareUpdate`, `ShutdownRequested`, etc.).
    SubscribeEvents {
        /// Optional event names to receive (empty = subscribe to all events).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        filter: Vec<String>,
    },
    /// Open or seek Wisp's clip player to an exact millisecond timestamp.
    OpenClipAt {
        clip_path: PathBuf,
        time_ms: u64,
        #[serde(default)]
        autoplay: bool,
    },
    /// Ask the recorder daemon to save a manual clip from the active replay buffer.
    TriggerManualClip {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_sec: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tag: Option<String>,
    },
    /// Forward live playback scrub ticks from the UI player to subscribed companions.
    PublishPlayhead {
        clip_id: String,
        clip_path: PathBuf,
        position_ms: u64,
        playing: bool,
    },
    /// Dispatch a companion action (e.g. `open-review`, `inspect-clip`, `toggle-overlay`,
    /// `share-analytical`) to a subscribed companion or spawn it via its manifest.
    LaunchCompanion {
        extension_id: String,
        action: CompanionAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clip_path: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clip_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        time_ms: Option<u64>,
    },
}

/// Responses and pushed events emitted by Wisp's companion loopback JSON endpoint.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "res", rename_all = "kebab-case")]
pub enum CompanionResponse {
    Ok,
    HelloAck {
        protocol_version: u32,
        app_version: String,
        #[serde(default)]
        install_flavor: InstallFlavor,
        pid: u32,
        #[serde(default)]
        capabilities: Vec<String>,
    },
    Pong {
        pid: u32,
        protocol_version: u32,
    },
    ClipList {
        clips: Vec<ClipSummary>,
        total: usize,
    },
    ClipMeta {
        clip_path: PathBuf,
        sidecar: Box<ClipSidecar>,
    },
    Subscribed {
        protocol_version: u32,
    },
    Event {
        seq: u64,
        event: CompanionEvent,
    },
    ClipTriggered {
        queued: bool,
    },
    Error {
        #[serde(default)]
        code: ErrorCode,
        message: String,
    },
}

/// Real-time daemon lifecycle and clip events broadcast to subscribed companions.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum CompanionEvent {
    /// Emitted immediately after a clip `.mp4` and its `<clip>.wisp.json` sidecar finish saving.
    /// The embedded `sidecar` includes optional QPC clock anchors (`clip_start_qpc`, `qpc_freq`,
    /// `clip_start_unix_ms`, `fps_nom`, `vfr_drop_flag`, `resolution`).
    ClipSaved {
        clip_path: PathBuf,
        sidecar: Box<ClipSidecar>,
    },
    /// Emitted when Wisp detects an active game capture session (companions should pause
    /// heavy background network/disk work to preserve 0 FPS game impact).
    GameSessionStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        game_exe: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        game_title: Option<String>,
        started_utc_ms: i64,
    },
    /// Emitted when the active game capture session ends (safe to resume background sync).
    GameSessionEnded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        game_exe: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        game_title: Option<String>,
        ended_utc_ms: i64,
    },
    /// Emitted when a user or auto-clip trigger adds a bookmark during recording.
    BookmarkAdded {
        clip_id: String,
        offset_ms: u64,
        label: String,
        #[serde(default)]
        source: String,
    },
    /// Low-latency playhead tick (~64 B) emitted while scrubbing/playing a clip in Wisp's player.
    PlayheadTick {
        clip_id: String,
        clip_path: PathBuf,
        position_ms: u64,
        playing: bool,
    },
    /// Action routed to a running companion (e.g. `toggle-overlay`, `inspect-clip`, `share-analytical`).
    CompanionActionRequested {
        extension_id: String,
        action: CompanionAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clip_path: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clip_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        time_ms: Option<u64>,
    },
    /// Two-phase update preparation: companions should drain in-flight work cleanly.
    PrepareUpdate { request_id: u64, reason: String },
    /// Coordinated graceful shutdown request (e.g. before `wisp-maintenance` swaps binaries).
    ShutdownRequested { reason: String },
}

impl CompanionEvent {
    /// Canonical kebab-case event topic name used by `SubscribeEvents { filter }`.
    #[must_use]
    pub const fn topic_name(&self) -> &'static str {
        match self {
            Self::ClipSaved { .. } => "clip-saved",
            Self::GameSessionStarted { .. } => "game-session-started",
            Self::GameSessionEnded { .. } => "game-session-ended",
            Self::BookmarkAdded { .. } => "bookmark-added",
            Self::PlayheadTick { .. } => "playhead-tick",
            Self::CompanionActionRequested { .. } => "companion-action-requested",
            Self::PrepareUpdate { .. } => "prepare-update",
            Self::ShutdownRequested { .. } => "shutdown-requested",
        }
    }
}

/// Encode a value into a single 4-byte little-endian length-prefixed UTF-8 JSON frame.
///
/// Useful when broadcasting the same frame to multiple subscribers so serialization happens once.
pub fn encode_json_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, IpcError> {
    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(&[0_u8; 4]);
    serde_json::to_writer(&mut buf, msg)?;
    let payload_len = buf.len() - 4;
    if payload_len == 0 {
        return Err(IpcError::EmptyFrame);
    }
    if payload_len > MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge(payload_len));
    }
    buf[..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    Ok(buf)
}

/// Write a 4-byte little-endian length-prefixed UTF-8 JSON frame in a single write call.
pub fn write_json_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> Result<(), IpcError> {
    let frame = encode_json_frame(msg)?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// Read a 4-byte little-endian length-prefixed UTF-8 JSON frame.
pub fn read_json_frame<R: Read, T: for<'de> Deserialize<'de>>(
    reader: &mut R,
) -> Result<T, IpcError> {
    let mut len_hdr = [0_u8; 4];
    reader.read_exact(&mut len_hdr)?;
    let len = u32::from_le_bytes(len_hdr) as usize;
    if len == 0 {
        return Err(IpcError::EmptyFrame);
    }
    if len > MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge(len));
    }
    let mut buf = vec![0_u8; len];
    reader.read_exact(&mut buf)?;
    let text = String::from_utf8(buf)?;
    Ok(serde_json::from_str(&text)?)
}
