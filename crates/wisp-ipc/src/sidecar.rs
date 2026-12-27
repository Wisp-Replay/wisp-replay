//! Open `<clip>.wisp.json` clip sidecar format including sub-frame QPC clock anchors.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{IpcError, SIDECAR_SCHEMA_VERSION};

const fn default_sidecar_schema_version() -> u32 {
    SIDECAR_SCHEMA_VERSION
}

/// Optional QPC & frame-timing metadata (~40 bytes JSON) enabling sub-frame (`<= 8.33 ms`)
/// alignment between saved MP4 video frames and external replay/match timelines.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ClipClockMeta {
    /// Raw QPC timestamp of video frame 0 on the shared capture clock (100ns HNS ticks when
    /// `qpc_freq == 10_000_000`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_start_qpc: Option<i64>,
    /// Frequency (ticks per second) of `clip_start_qpc` (typically `10_000_000`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qpc_freq: Option<i64>,
    /// Wall-clock UTC Unix timestamp in milliseconds of video frame 0 (`t = 0.0 s`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_start_unix_ms: Option<i64>,
    /// Nominal capture/encode frame rate in frames per second (e.g. `60`, `120`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps_nom: Option<u32>,
    /// True if variable frame-rate gaps or dropped frames were detected in the saved clip.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vfr_drop_flag: Option<bool>,
    /// Encoded video resolution `[width, height]` in pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<[u32; 2]>,
}

/// Metadata for a single audio track muxed into the MP4 clip.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ClipAudioTrackMeta {
    /// 0-based audio track index inside the MP4 container.
    pub index: u32,
    /// Human-readable track title (e.g. `"Game Audio"`, `"Microphone"`, `"Master Mix"`).
    pub name: String,
    /// Sample rate in Hz (e.g. `48_000`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate_hz: Option<u32>,
    /// Channel count (e.g. `2`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
}

/// Timestamped highlight or manual bookmark inside a saved clip.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ClipBookmarkMeta {
    /// Offset from the start of the clip in milliseconds.
    pub offset_ms: u64,
    /// Short bookmark label (e.g. `"Kill"`, `"Bookmark"`, `"3K"`).
    pub label: String,
    /// Optional origin tag (e.g. `"manual"`, `"auto-clip"`, `"gsi"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Open JSON sidecar written beside every saved MP4 clip as `<stem>.wisp.json`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ClipSidecar {
    /// Sidecar format version (`SIDECAR_SCHEMA_VERSION`).
    #[serde(default = "default_sidecar_schema_version")]
    pub schema_version: u32,
    /// Stable clip identifier (defaults to the clip filename stem).
    pub clip_id: String,
    /// MP4 filename (basename, e.g. `"Wisp_2026-12-27_09-30-00.mp4"`).
    pub filename: String,
    /// Process executable name captured during the clip, if known (e.g. `"VALORANT-Win64-Shipping.exe"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_exe: Option<String>,
    /// Optional friendly game title (e.g. `"Valorant"`, `"CS2"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    /// Optional mode label (e.g. `"Competitive"`, `"Deathmatch"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_mode: Option<String>,
    /// Optional map name (e.g. `"Ascent"`, `"Mirage"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub map_name: Option<String>,
    /// UTC Unix timestamp (ms) when the clip was saved/recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_utc_ms: Option<i64>,
    /// Total clip duration in milliseconds.
    pub duration_ms: u64,
    /// File size of the saved `.mp4` in bytes, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Audio tracks muxed inside the `.mp4`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_tracks: Vec<ClipAudioTrackMeta>,
    /// Highlight/event tags attached to the clip.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Bookmarks inside the clip timeline.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bookmarks: Vec<ClipBookmarkMeta>,
    /// Optional match/round hints for deterministic timeline correlation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_agent: Option<String>,
    /// Flattened QPC clock & video timing anchor fields (`clip_start_qpc`, `qpc_freq`,
    /// `clip_start_unix_ms`, `fps_nom`, `vfr_drop_flag`, `resolution`).
    #[serde(flatten)]
    pub clock: ClipClockMeta,
}

/// Lightweight clip list entry returned by `CompanionRequest::ListClips`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ClipSummary {
    pub clip_id: String,
    pub filename: String,
    pub clip_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidecar_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_utc_ms: Option<i64>,
    pub duration_ms: u64,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Derive the canonical `<stem>.wisp.json` sidecar path beside a clip `.mp4`.
#[must_use]
pub fn clip_sidecar_path(clip_path: &Path) -> PathBuf {
    let parent = clip_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = clip_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "clip".to_string());
    parent.join(format!("{stem}.wisp.json"))
}

/// Load a `<stem>.wisp.json` clip sidecar from disk.
pub fn read_sidecar(sidecar_path: &Path) -> Result<ClipSidecar, IpcError> {
    let text = fs::read_to_string(sidecar_path)?;
    Ok(serde_json::from_str(&text)?)
}

/// Atomically persist a `<stem>.wisp.json` clip sidecar via temp-file + rename.
pub fn write_sidecar_atomic(sidecar_path: &Path, sidecar: &ClipSidecar) -> Result<(), IpcError> {
    if let Some(parent) = sidecar_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(sidecar)?;
    let tmp_name = format!(
        ".{}.tmp.{}",
        sidecar_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sidecar"),
        std::process::id()
    );
    let tmp_path = sidecar_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(tmp_name);
    {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(json.as_bytes())?;
        f.sync_all()?;
    }
    if let Err(err) = fs::rename(&tmp_path, sidecar_path) {
        // On Windows `fs::rename` fails if the destination already exists; fall back safely.
        if sidecar_path.exists() {
            let _ = fs::remove_file(sidecar_path);
            fs::rename(&tmp_path, sidecar_path)?;
        } else {
            let _ = fs::remove_file(&tmp_path);
            return Err(err.into());
        }
    }
    Ok(())
}

/// Detect whether a sequence of frame presentation timestamps (in 100ns HNS units) exhibits
/// dropped frames or variable-frame-rate gaps (> 1.75× nominal frame interval).
#[must_use]
pub fn detect_vfr_drop_flag(frame_pts_hns: &[i64], fps_nom: u32) -> bool {
    if frame_pts_hns.len() < 2 || fps_nom == 0 {
        return false;
    }
    let nominal_hns = 10_000_000_i64 / i64::from(fps_nom);
    if nominal_hns <= 0 {
        return false;
    }
    // 1.75x threshold allows minor DWM/compositor jitter while catching missed frames cleanly.
    let drop_threshold_hns = (nominal_hns * 7) / 4;
    frame_pts_hns
        .windows(2)
        .any(|w| w[1].saturating_sub(w[0]) > drop_threshold_hns)
}
