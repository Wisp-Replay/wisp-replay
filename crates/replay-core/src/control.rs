use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Hard capacity bound on the background engine command queue (`SyncSender<EngineCommand>`),
/// preventing unbounded memory growth if a local Control API client or UI floods commands.
pub const ENGINE_COMMAND_QUEUE_CAP: usize = 256;

/// Environment variable allowing operators or automated test harnesses to attach a bounded,
/// sanitized scenario/run identifier to diagnostics exports without leaking arbitrary text.
pub const DIAG_SCENARIO_ENV_VAR: &str = "WISP_DIAG_SCENARIO";

/// Maximum length in ASCII bytes of a sanitized diagnostics scenario/run identifier.
pub const DIAG_SCENARIO_ID_MAX_LEN: usize = 64;

/// Validate and sanitize a caller-supplied diagnostics scenario/run identifier.
///
/// Accepts ONLY non-empty ASCII identifiers composed of `[A-Za-z0-9._-]` up to
/// [`DIAG_SCENARIO_ID_MAX_LEN`] bytes, while explicitly rejecting:
/// - control characters, whitespace, quotes, path separators, colons, `@`, query/header tokens
/// - dot-only / dot-prefixed traversal forms (`.` / `..` / `.hidden`)
/// - 36-char RFC 4122 UUIDs (e.g. account/Riot PUUIDs)
/// - known token prefixes (`wisp_at_`, `wisp_rt_`, `eyJ`, `bearer`)
/// - any segment starting with account/identity/credential prefixes (`acct`, `account`, `user`,
///   `usr`, `uid`, `puuid`, `riot`, `steam`, `discord`, `email`, `mail`, `token`, `secret`,
///   `bearer`, `apikey`, `passwd`, `password`, `auth`, `session`, `cookie`, `license`, `player`,
///   `profile`) regardless of suffix shape (blocks `acctA1`, `riotNA1`, `steamEUabc`, `userAB12`, etc.)
/// - standalone pure-digit strings of length `>= 6` (such as numeric account IDs, SteamID64,
///   Discord snowflakes, or unprefixed `20260415` — use hyphenated `2026-04-15` or prefixed
///   `SC-04_20260415` for dates) and any embedded run of `>= 9` consecutive digits
/// - long pure-hex strings (`>= 32` hex digits, such as 256-bit Control API bearer tokens)
#[must_use]
pub fn sanitize_scenario_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > DIAG_SCENARIO_ID_MAX_LEN {
        return None;
    }
    if trimmed.starts_with('.') || trimmed.contains("..") {
        return None;
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("wisp_at_")
        || lower.starts_with("wisp_rt_")
        || trimmed.starts_with("eyJ")
        || lower.starts_with("bearer")
    {
        return None;
    }
    // Reject any delimited segment starting with an account, identity, or credential prefix
    // regardless of suffix shape (blocks `acct_998877`, `acctA1`, `riotNA1`, `steamEUabc`,
    // `userAB12`, `discordTag99`, `puuidX9`, etc.) so account IDs cannot leak under `scenario_id`.
    const FORBIDDEN_PREFIXES: &[&str] = &[
        "acct", "account", "user", "usr", "uid", "puuid", "riot", "steam", "discord", "email",
        "mail", "token", "secret", "bearer", "apikey", "passwd", "password", "auth", "session",
        "cookie", "license", "player", "profile",
    ];
    for seg in lower.split(['_', '-', '.']) {
        if seg.is_empty() {
            continue;
        }
        if FORBIDDEN_PREFIXES
            .iter()
            .any(|prefix| seg.starts_with(prefix))
        {
            return None;
        }
    }
    // Reject standalone pure-digit strings of length `>= 6` (blocks numeric account IDs, SteamID64,
    // Discord snowflakes, and unprefixed numeric strings like `20260415`; use `2026-04-15` or
    // `SC-04_20260415` for dates) and any embedded run of `>= 9` consecutive digits.
    if trimmed.len() >= 6 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut digit_run = 0_usize;
    for b in trimmed.bytes() {
        if b.is_ascii_digit() {
            digit_run += 1;
            if digit_run >= 9 {
                return None;
            }
        } else {
            digit_run = 0;
        }
    }
    // Reject 36-char RFC 4122 UUIDs so account IDs / PUUIDs / machine GUIDs cannot pass through.
    if trimmed.len() == 36 {
        let bytes = trimmed.as_bytes();
        let is_uuid = bytes.iter().enumerate().all(|(idx, &b)| {
            if matches!(idx, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        });
        if is_uuid {
            return None;
        }
    }
    // Reject high-entropy pure-hex strings (`>= 32` hex chars, e.g. raw 256-bit bearer tokens).
    if trimmed.len() >= 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Resolve the active diagnostics scenario/run identifier from an explicit caller value (if
/// provided), falling back to the `WISP_DIAG_SCENARIO` environment variable.
#[must_use]
pub fn resolve_diag_scenario_id(explicit: Option<&str>) -> Option<String> {
    if let Some(raw) = explicit
        && !raw.trim().is_empty()
    {
        return sanitize_scenario_id(raw);
    }
    std::env::var(DIAG_SCENARIO_ENV_VAR)
        .ok()
        .as_deref()
        .and_then(sanitize_scenario_id)
}

/// Sanitized, bounded operational telemetry counters mirrored into [`EngineStatus`] and
/// exported into `runtime-telemetry.json` inside diagnostics bundles.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct RuntimeBackendCapabilities {
    /// Platform identifier selected by the build/runtime adapter.
    pub platform: String,
    /// Capture backend identifier, such as `windows_graphics_capture`.
    pub capture_backend: String,
    /// Graphics API identifier, such as `d3d11` or `metal`.
    pub graphics_api: String,
    /// Encoder backend identifier, such as `direct_nvenc` or `media_foundation_mft`.
    pub encoder_backend: String,
    /// Stable reason code when the preferred backend was unavailable and a fallback was selected.
    pub fallback_reason_code: Option<String>,
    pub selected_gpu_vendor_id: u32,
    pub selected_gpu_device_id: u32,
    pub selected_gpu_driver_version: Option<String>,
    pub target_output_match: bool,
    pub capture_format: String,
    pub encode_format: String,
    pub direct_texture_input: bool,
    pub nv12_video_processor_ready: bool,
    pub p010_video_processor_ready: bool,
    pub fp16_capture_supported: bool,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct RuntimePerformanceCounters {
    /// True when native-size SDR frames bypass BGRA -> NV12 conversion on Direct NVENC.
    pub direct_bgra_active: bool,
    /// WGC frames observed before pacing decisions.
    pub capture_arrived_frames: u64,
    /// WGC frames accepted by the target-FPS pacer.
    pub capture_accepted_frames: u64,
    /// WGC frames intentionally skipped because the source refresh exceeded target FPS.
    pub capture_paced_skipped_frames: u64,
    /// WGC frames dropped because a capture operation failed.
    pub capture_dropped_frames: u64,
    /// WGC frames rejected for non-monotonic timestamps.
    pub capture_non_monotonic_frames: u64,
    /// Number of frame-pool recreates caused by source size changes.
    pub capture_recreate_count: u64,
    /// Effective accepted WGC frame rate over the live session.
    pub capture_avg_fps: f64,
    pub capture_interval_avg_ms: f64,
    pub capture_interval_p95_ms: f64,
    pub capture_interval_p99_ms: f64,
    pub capture_interval_max_ms: f64,
    /// Recent engine `step_one_frame` samples retained in the bounded timing window.
    pub frame_step_samples: u64,
    pub frame_step_avg_us: u64,
    pub frame_step_p95_us: u64,
    pub frame_step_p99_us: u64,
    pub frame_step_max_us: u64,
    /// Recent BGRA -> NV12/P010 conversion samples. Zero is expected on direct-BGRA paths.
    pub conversion_samples: u64,
    pub conversion_avg_us: u64,
    pub conversion_p95_us: u64,
    pub conversion_p99_us: u64,
    pub conversion_max_us: u64,
    /// Recent encoder submit + packet-drain samples.
    pub encoder_samples: u64,
    pub encoder_avg_us: u64,
    pub encoder_p95_us: u64,
    pub encoder_p99_us: u64,
    pub encoder_max_us: u64,
}

impl Default for RuntimePerformanceCounters {
    fn default() -> Self {
        Self {
            direct_bgra_active: false,
            capture_arrived_frames: 0,
            capture_accepted_frames: 0,
            capture_paced_skipped_frames: 0,
            capture_dropped_frames: 0,
            capture_non_monotonic_frames: 0,
            capture_recreate_count: 0,
            capture_avg_fps: 0.0,
            capture_interval_avg_ms: 0.0,
            capture_interval_p95_ms: 0.0,
            capture_interval_p99_ms: 0.0,
            capture_interval_max_ms: 0.0,
            frame_step_samples: 0,
            frame_step_avg_us: 0,
            frame_step_p95_us: 0,
            frame_step_p99_us: 0,
            frame_step_max_us: 0,
            conversion_samples: 0,
            conversion_avg_us: 0,
            conversion_p95_us: 0,
            conversion_p99_us: 0,
            conversion_max_us: 0,
            encoder_samples: 0,
            encoder_avg_us: 0,
            encoder_p95_us: 0,
            encoder_p99_us: 0,
            encoder_max_us: 0,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct RuntimeTelemetryCounters {
    pub backend: RuntimeBackendCapabilities,
    pub engine_queue_capacity: usize,
    pub engine_queue_saturated: u64,
    pub remote_action_backpressure: u64,
    pub last_control_api_error: Option<String>,
    pub loopback_dropped_packets: u64,
    pub loopback_invalidations: u64,
    pub loopback_discontinuities: u64,
    pub loopback_timestamp_errors: u64,
    pub loopback_qpc_gaps_filled: u64,
    pub loopback_max_gap_ms: f64,
    pub loopback_device_swaps_recovered: u64,
    pub loopback_restarts_recovered: u64,
    pub loopback_max_recovery_ms: f64,
    pub aac_alignment_pad_frames: u64,
    pub aac_alignment_recovery_events: u64,
    pub aac_alignment_max_drift_ms: f64,
    pub performance: RuntimePerformanceCounters,
}

impl Default for RuntimeTelemetryCounters {
    fn default() -> Self {
        Self {
            backend: RuntimeBackendCapabilities::default(),
            engine_queue_capacity: ENGINE_COMMAND_QUEUE_CAP,
            engine_queue_saturated: 0,
            remote_action_backpressure: 0,
            last_control_api_error: None,
            loopback_dropped_packets: 0,
            loopback_invalidations: 0,
            loopback_discontinuities: 0,
            loopback_timestamp_errors: 0,
            loopback_qpc_gaps_filled: 0,
            loopback_max_gap_ms: 0.0,
            loopback_device_swaps_recovered: 0,
            loopback_restarts_recovered: 0,
            loopback_max_recovery_ms: 0.0,
            aac_alignment_pad_frames: 0,
            aac_alignment_recovery_events: 0,
            aac_alignment_max_drift_ms: 0.0,
            performance: RuntimePerformanceCounters::default(),
        }
    }
}

use serde::{Deserialize, Serialize};

use crate::config::{AppConfig, AudioMixParams, AvailableCodecs, BufferStorageMode, VideoCodec};
use crate::time::QpcTimestamp;
use crate::trigger::ReplayTrigger;
use crate::updater::UpdaterStatusSnapshot;
use crate::vst3_control::{RemoteControlStatus, Vst3SlotRuntimeStatus};

/// Control commands dispatched by the system tray, global hotkey, or Settings & Control UI
/// into the background Instant Replay engine.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "cmd", rename_all = "kebab-case")]
pub enum EngineCommand {
    /// Start or resume Instant Replay capture + encoding into the GOP ring buffer.
    StartReplay,
    /// Stop Instant Replay buffering (keeps the shared HW stream alive if Continuous Recording is active).
    StopReplay,
    /// Start continuous direct-to-disk recording (reuses the single active HW encode stream).
    StartRecording,
    /// Stop continuous direct-to-disk recording and cleanly finalize its MP4 container.
    StopRecording,
    /// Toggle continuous direct-to-disk recording on or off.
    ToggleRecording,
    /// Flush a clip covering `[trigger - pre_sec, trigger + post_sec]` to disk asynchronously.
    TriggerSave(ReplayTrigger),
    /// Capture an instant PNG screenshot from the active live capture frame (or desktop fallback).
    CaptureScreenshot,
    /// Stamp an in-memory bookmark on the shared QPC clock (automatically exported with saved clips).
    AddBookmark {
        qpc_hns: QpcTimestamp,
        label: String,
    },
    /// Persist and live-apply updated settings (restarts only affected subsystems).
    ApplyConfig(Box<AppConfig>),
    /// Live-update volume/boost/PTT mode without restarting capture or resetting the ring buffer.
    UpdateAudioMix(AudioMixParams),
    /// Global hotkey / quick-toggle microphone mute (switches between `Off` and previous/AlwaysOn mode).
    ToggleMicMute,
    /// Global hotkey to cycle audio routing presets (`Gaming -> Streaming -> Clean VOD -> Meeting`).
    CycleAudioProfile,
    /// Reset crashed/isolated VST3 slots and reload the out-of-process sandboxed VST3 worker.
    ReloadVst3,
    /// Phase 1 of 2-phase maintenance shutdown: atomically lock captures and stop replay while
    /// keeping the daemon alive under an expiring owner lease (`H23`, `M32`).
    PrepareMaintenanceShutdown { seq: u64, request_id: u64 },
    /// Phase 2 of 2-phase maintenance shutdown: commit teardown strictly for the owning `request_id`.
    CommitMaintenanceShutdown { request_id: u64 },
    /// Release an uncommitted maintenance shutdown lease strictly if `request_id` owns it (`M32`).
    CancelMaintenanceShutdown { request_id: u64 },
    /// Tear down the engine cleanly before process exit.
    Shutdown,
}

/// Default TTL for an uncommitted Phase-1 maintenance shutdown prepare lease (`H23`, `M32`).
pub const MAINTENANCE_PREPARE_LEASE_TTL: Duration = Duration::from_secs(10);

/// Serialized maintenance-shutdown decision returned by the recording engine supervisor.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceShutdownResponse {
    #[default]
    Accepted,
    RecordingActive,
    FinalizingRecording,
    Busy,
    Refused,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum MaintenanceLeaseState {
    #[default]
    Idle,
    Prepared {
        lease_id: u64,
        started: Instant,
    },
    /// Reversible reservation while IPC commit ack or helper `GO` is in flight (`Finding 4`).
    /// Still holds the owner lease ID and TTL until `finalize_commit_maintenance_shutdown` succeeds!
    Committing {
        lease_id: u64,
        started: Instant,
    },
    Committed {
        lease_id: u64,
    },
}

#[derive(Default)]
struct MaintenanceGateState {
    next_seq: u64,
    next_lease_nonce: u64,
    engine_stopped: bool,
    lease: MaintenanceLeaseState,
    pending: std::collections::HashMap<u64, Option<MaintenanceShutdownResponse>>,
}

impl MaintenanceGateState {
    fn allocate_daemon_lease_id(&mut self, caller_hint: u64) -> u64 {
        self.next_lease_nonce = self.next_lease_nonce.wrapping_add(1).max(1);
        let pid = u64::from(std::process::id());
        let mixed = self.next_lease_nonce.wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ pid.rotate_left(32)
            ^ caller_hint.rotate_left(17);
        let id = mixed.max(1);
        // Never collide with an existing active lease ID.
        match self.lease {
            MaintenanceLeaseState::Prepared { lease_id, .. }
            | MaintenanceLeaseState::Committing { lease_id, .. }
            | MaintenanceLeaseState::Committed { lease_id }
                if lease_id == id =>
            {
                id.wrapping_add(1).max(1)
            }
            _ => id,
        }
    }
}

/// Live connection & setup status of Wisp's Counter-Strike 2 Game State Integration (GSI) listener.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Cs2GsiStatus {
    /// CS2 auto-clipping is switched off (listener stopped, cfg removed).
    #[default]
    Disabled,
    /// Steam/CS2 installation could not be located automatically.
    GameNotFound,
    /// Failed to write `gamestate_integration_wisp.cfg` into CS2's `cfg` directory.
    ConfigWriteFailed { detail: String },
    /// Configured `127.0.0.1:<port>` is already in use by another local process.
    PortInUse { port: u16 },
    /// Listener is bound on `127.0.0.1:<port>` and waiting for CS2 packets.
    Ready {
        port: u16,
        cfg_installed: bool,
        needs_restart: bool,
    },
    /// Actively receiving authenticated GSI packets from a live CS2 client.
    Connected {
        port: u16,
        map: String,
        mode: String,
        round: u32,
        phase: String,
    },
}

impl Cs2GsiStatus {
    /// Concise human-readable badge text for the Settings → Auto-Clips UI.
    #[must_use]
    pub fn short_label(&self) -> String {
        match self {
            Self::Disabled => "OFF".into(),
            Self::GameNotFound => "CS2 NOT FOUND".into(),
            Self::ConfigWriteFailed { .. } => "CFG ERROR".into(),
            Self::PortInUse { port } => format!("PORT {port} BUSY"),
            Self::Ready {
                port,
                needs_restart: true,
                ..
            } => format!("READY :{port} · RESTART CS2"),
            Self::Ready { port, .. } => format!("READY · 127.0.0.1:{port}"),
            Self::Connected {
                map, round, phase, ..
            } => {
                if map.is_empty() {
                    "CONNECTED · MENU".into()
                } else if *round > 0 {
                    format!(
                        "LIVE · {} · R{} ({})",
                        map.to_uppercase(),
                        round,
                        phase.to_uppercase()
                    )
                } else {
                    format!("LIVE · {} ({})", map.to_uppercase(), phase.to_uppercase())
                }
            }
        }
    }
}

/// High-level lifecycle state of the Instant Replay engine.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "kebab-case")]
pub enum EngineState {
    #[default]
    Stopped,
    Starting,
    Running,
    /// Instant Replay is armed for a window target that is currently closed/minimized and will
    /// automatically re-attach as soon as a matching window appears.
    WaitingForTarget(String),
    Error(String),
}

impl EngineState {
    #[must_use]
    pub const fn is_waiting_for_target(&self) -> bool {
        matches!(self, Self::WaitingForTarget(_))
    }
}

/// Default auto-dismiss duration for floating screen pop-up notifications (5 seconds).
pub const DEFAULT_TOAST_DURATION_MS: u32 = 5_000;

/// Semantic visual tone of a floating screen pop-up notification.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToastTone {
    /// Emerald accent — clip saved, replay enabled.
    Success,
    /// Indigo accent — screenshot saved, settings applied, placement preview.
    Info,
    /// Amber accent — bookmark stamped, replay stopped notice.
    Warning,
    /// Crimson accent — capture/save error, invalid setting.
    Error,
}

/// Optional clickable primary button inside a floating pop-up notification.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToastAction {
    pub label: String,
    pub path: PathBuf,
}

/// Self-dismissing floating pop-up notification rendered outside the main overlay UI.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToastMessage {
    pub tone: ToastTone,
    pub badge: String,
    pub title: String,
    pub subtitle: String,
    pub primary_action: Option<ToastAction>,
    pub folder_path: Option<PathBuf>,
    /// Show even if general notifications are toggled off (e.g., placement preview or form error).
    pub force_show: bool,
    /// Auto-dismiss timeout in milliseconds (`0` = [`DEFAULT_TOAST_DURATION_MS`] = 5000 ms).
    pub duration_ms: u32,
}

impl ToastMessage {
    #[must_use]
    pub fn simple(
        tone: ToastTone,
        badge: impl Into<String>,
        title: impl Into<String>,
        subtitle: impl Into<String>,
    ) -> Self {
        Self {
            tone,
            badge: badge.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            primary_action: None,
            folder_path: None,
            force_show: false,
            duration_ms: DEFAULT_TOAST_DURATION_MS,
        }
    }

    #[must_use]
    pub fn effective_duration_ms(&self) -> u32 {
        if self.duration_ms == 0 {
            DEFAULT_TOAST_DURATION_MS
        } else {
            self.duration_ms
        }
    }
}

/// Metadata about a recently flushed MP4 clip.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SavedClipInfo {
    pub path: PathBuf,
    pub filename: String,
    pub size_bytes: u64,
    pub duration_secs: f64,
    pub flush_ms: f64,
    pub has_audio: bool,
    pub bookmark_count: usize,
    pub created_label: String,
}

/// Metadata about a recently saved PNG screenshot.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SavedScreenshotInfo {
    pub path: PathBuf,
    pub filename: String,
    pub width: u32,
    pub height: u32,
    pub size_bytes: u64,
    pub capture_ms: f64,
}

/// Read-only live status snapshot consumed by the tray menu and Settings & Control UI.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
pub struct EngineStatus {
    pub state: EngineState,
    /// True when Instant Replay rolling GOP ring buffering is active (independent of continuous recording).
    pub replay_buffering: bool,
    /// True when Continuous Recording direct-to-disk is active (or initializing its first keyframe).
    pub is_recording: bool,
    /// True during the brief startup window before the first continuous-recording IDR hits disk.
    pub recording_starting: bool,
    /// Elapsed wall-clock duration of the active Continuous Recording in seconds (`0.0` when idle).
    pub recording_elapsed_secs: f64,
    /// Approximate MP4 bytes written so far for the active Continuous Recording (`0` when idle).
    pub recording_bytes: u64,
    /// Video packets dropped due to Continuous Recording writer queue saturation (`0` normally).
    pub recording_dropped_video: u64,
    /// Audio packets dropped due to Continuous Recording writer queue saturation (`0` normally).
    pub recording_dropped_audio: u64,
    pub gpu_name: String,
    pub encoder_name: String,
    /// Hardware video codecs detected on the active GPU (`H.264`, `HEVC`, `AV1`).
    pub available_codecs: AvailableCodecs,
    /// Currently active hardware encoding codec.
    pub active_codec: VideoCodec,
    /// True when active capture & hardware encode are running in 10-bit HDR (`P010` BT.2020 PQ).
    pub hdr_active: bool,
    /// True when the targeted Windows display currently has HDR enabled (BT.2020 PQ output).
    pub display_hdr_capable: bool,
    /// Currently active replay buffer storage mode (`DiskLowRam` vs `RamOnly`).
    pub buffer_storage: BufferStorageMode,
    /// Native resolution of the captured display or window (`width`, `height`).
    pub capture_resolution: (u32, u32),
    /// Encoded output resolution (`width`, `height`) after optional GPU scaling.
    pub resolution: (u32, u32),
    pub target_fps: u32,
    pub audio_active: bool,
    pub audio_device_name: String,
    pub mic_device_name: String,
    pub system_audio_db: f32,
    pub mic_audio_db: f32,
    pub mic_ptt_active: bool,
    /// Live microphone DSP compressor + limiter gain reduction in dB (`<= 0.0`, `0.0` when idle/off).
    pub mic_comp_gr_db: f32,
    /// Live sidechain auto-ducking attenuation applied to system/desktop audio in dB (`<= 0.0`).
    pub system_duck_db: f32,
    /// Live `P3-05` routing matrix input channel peak levels in dBFS (`[Game, VoiceChat, Browsers, Music, DesktopOther, Mic]`).
    pub mixer_channel_db: [f32; 6],
    /// Live `P3-05` routing matrix output submix peak levels in dBFS (`[ClipMix, MonitorMix, StreamMix, VodMix, VoiceMix]`).
    pub mixer_submix_db: [f32; 5],
    pub buffered_secs: f64,
    pub target_lookback_secs: u16,
    pub buffer_mb: f64,
    pub buffer_video_mb: f64,
    pub buffer_audio_mb: f64,
    /// Video ring bytes currently held in process RAM (tiny ~3–5 MB in Disk Cache mode).
    pub buffer_ram_mb: f64,
    /// Video ring bytes currently spooled to rolling temp GOP files on disk.
    pub buffer_disk_mb: f64,
    pub buffer_cap_mb: f64,
    pub buffer_gop_count: usize,
    pub buffer_evicted_gops: u64,
    pub effective_bitrate_mbps: f64,
    pub active_bookmarks: usize,
    pub last_bookmark_label: Option<String>,
    pub cpu_pct: f64,
    pub ram_mb: f64,
    pub vram_mb: f64,
    pub idle_disk_write_bps: f64,
    pub dropped_frames: u64,
    /// True once the Win32 tray thread has completed its initial `RegisterHotKey` pass.
    pub hotkeys_checked: bool,
    pub hotkey_registered: bool,
    pub short_clip_hotkey_registered: bool,
    pub record_hotkey_registered: bool,
    pub overlay_hotkey_registered: bool,
    pub screenshot_hotkey_registered: bool,
    pub bookmark_hotkey_registered: bool,
    pub cope_overlay_hotkey_registered: bool,
    pub mic_mute_hotkey_registered: bool,
    pub audio_profile_hotkey_registered: bool,
    /// True when the most recent overlay open/toggle occurred while a legacy Exclusive Fullscreen
    /// D3D game (`QUNS_RUNNING_D3D_FULL_SCREEN`) was foreground. Cleared automatically the next
    /// time the overlay opens without Exclusive Fullscreen active.
    #[serde(default)]
    pub overlay_opened_over_exclusive_fullscreen: bool,
    /// Monotonic count of overlay open/toggle events triggered while a legacy Exclusive Fullscreen
    /// D3D game was foreground during this daemon session.
    #[serde(default)]
    pub overlay_exclusive_fs_events: u64,
    pub last_saved_clip: Option<SavedClipInfo>,
    /// Monotonic count of clips saved during this daemon lifetime (replay + continuous recording).
    #[serde(default)]
    pub clips_saved_session: u64,
    pub last_screenshot: Option<SavedScreenshotInfo>,
    pub last_error: Option<String>,
    /// Live status of the Counter-Strike 2 official Valve GSI localhost listener.
    pub cs2_gsi_status: Cs2GsiStatus,
    /// Live runtime status of sandboxed `P3-06` VST3 plugin insert slots.
    pub vst3_slots: Vec<Vst3SlotRuntimeStatus>,
    /// Live status of the opt-in `P3-06` `127.0.0.1` HTTP JSON + WebSocket control API.
    pub remote_control_status: RemoteControlStatus,
    /// Bounded operational counters for queue saturation, Control API errors, process-loopback
    /// packet drops/discontinuities/recoveries, and AAC timeline alignment.
    pub runtime_telemetry: RuntimeTelemetryCounters,
}

impl Default for EngineStatus {
    fn default() -> Self {
        Self {
            state: EngineState::Stopped,
            replay_buffering: false,
            is_recording: false,
            recording_starting: false,
            recording_elapsed_secs: 0.0,
            recording_bytes: 0,
            recording_dropped_video: 0,
            recording_dropped_audio: 0,
            gpu_name: String::new(),
            encoder_name: String::new(),
            available_codecs: AvailableCodecs {
                h264: true,
                hevc: false,
                av1: false,
                hevc_10bit: false,
                av1_10bit: false,
            },
            active_codec: VideoCodec::H264,
            hdr_active: false,
            display_hdr_capable: false,
            buffer_storage: BufferStorageMode::RamOnly,
            capture_resolution: (0, 0),
            resolution: (0, 0),
            target_fps: 60,
            audio_active: false,
            audio_device_name: String::new(),
            mic_device_name: String::new(),
            system_audio_db: -96.0,
            mic_audio_db: -96.0,
            mic_ptt_active: false,
            mic_comp_gr_db: 0.0,
            system_duck_db: 0.0,
            mixer_channel_db: [-96.0; 6],
            mixer_submix_db: [-96.0; 5],
            buffered_secs: 0.0,
            target_lookback_secs: 60,
            buffer_mb: 0.0,
            buffer_video_mb: 0.0,
            buffer_audio_mb: 0.0,
            buffer_ram_mb: 0.0,
            buffer_disk_mb: 0.0,
            buffer_cap_mb: 0.0,
            buffer_gop_count: 0,
            buffer_evicted_gops: 0,
            effective_bitrate_mbps: 0.0,
            active_bookmarks: 0,
            last_bookmark_label: None,
            cpu_pct: 0.0,
            ram_mb: 0.0,
            vram_mb: 0.0,
            idle_disk_write_bps: 0.0,
            dropped_frames: 0,
            hotkeys_checked: false,
            hotkey_registered: false,
            short_clip_hotkey_registered: false,
            record_hotkey_registered: false,
            overlay_hotkey_registered: false,
            screenshot_hotkey_registered: false,
            bookmark_hotkey_registered: false,
            cope_overlay_hotkey_registered: false,
            mic_mute_hotkey_registered: false,
            audio_profile_hotkey_registered: false,
            overlay_opened_over_exclusive_fullscreen: false,
            overlay_exclusive_fs_events: 0,
            last_saved_clip: None,
            clips_saved_session: 0,
            last_screenshot: None,
            last_error: None,
            cs2_gsi_status: Cs2GsiStatus::Disabled,
            vst3_slots: Vec::new(),
            remote_control_status: RemoteControlStatus::Disabled,
            runtime_telemetry: RuntimeTelemetryCounters::default(),
        }
    }
}

impl EngineStatus {
    /// Return every enabled global keybind that failed Win32 `RegisterHotKey` (e.g. already bound
    /// by another app) as `(label, key_combo)`. Disabled (empty) keybinds are never conflicts.
    #[must_use]
    pub fn conflicting_hotkeys(&self, cfg: &AppConfig) -> Vec<(&'static str, String)> {
        if !self.hotkeys_checked {
            return Vec::new();
        }
        [
            (
                self.overlay_hotkey_registered,
                "Overlay",
                &cfg.overlay_hotkey,
            ),
            (
                self.cope_overlay_hotkey_registered,
                "Companion overlay",
                &cfg.cope_overlay_hotkey,
            ),
            (
                self.short_clip_hotkey_registered,
                "Short clip",
                &cfg.short_clip_hotkey,
            ),
            (self.hotkey_registered, "Long clip", &cfg.save_hotkey),
            (
                self.record_hotkey_registered,
                "Recording",
                &cfg.record_hotkey,
            ),
            (
                self.screenshot_hotkey_registered,
                "Screenshot",
                &cfg.screenshot_hotkey,
            ),
            (
                self.bookmark_hotkey_registered,
                "Bookmark",
                &cfg.bookmark_hotkey,
            ),
            (
                self.mic_mute_hotkey_registered,
                "Mute microphone",
                &cfg.mic_mute_hotkey,
            ),
            (
                self.audio_profile_hotkey_registered,
                "Switch audio profile",
                &cfg.audio_profile_hotkey,
            ),
        ]
        .into_iter()
        .filter(|(registered, _, key)| !key.trim().is_empty() && !*registered)
        .map(|(_, label, key)| (label, key.trim().to_string()))
        .collect()
    }
}

/// Callback used by the tray thread to wake/show or close the UI viewport without coupling
/// `replay-app` or `replay-core` to `eframe` internals.
pub type UiWakeFn = Arc<dyn Fn() + Send + Sync>;

/// Callback invoked to wake the background capture/encode supervisor loop when a command arrives.
pub type EngineWakeFn = Arc<dyn Fn() + Send + Sync>;

/// Thread-safe handle shared by the Settings & Control UI, system tray, and future Phase 2 detectors.
#[derive(Clone)]
pub struct EngineHandle {
    tx: SyncSender<EngineCommand>,
    status: Arc<Mutex<EngineStatus>>,
    config: Arc<Mutex<AppConfig>>,
    updater: Arc<Mutex<UpdaterStatusSnapshot>>,
    telemetry: Arc<Mutex<crate::TelemetryStatusSnapshot>>,
    overlay_visible: Arc<AtomicBool>,
    quit_requested: Arc<AtomicBool>,
    shutdown_requested: Arc<AtomicBool>,
    queue_saturated: Arc<AtomicU64>,
    diag_scenario_id: Arc<Mutex<Option<String>>>,
    maintenance_locked: Arc<AtomicBool>,
    maintenance_gate: Arc<(Mutex<MaintenanceGateState>, Condvar)>,
    ui_wake: Arc<Mutex<Option<UiWakeFn>>>,
    engine_wake: Arc<Mutex<Option<EngineWakeFn>>>,
}

impl EngineHandle {
    #[must_use]
    pub fn new(
        tx: SyncSender<EngineCommand>,
        status: Arc<Mutex<EngineStatus>>,
        config: Arc<Mutex<AppConfig>>,
    ) -> Self {
        Self {
            tx,
            status,
            config,
            updater: Arc::new(Mutex::new(UpdaterStatusSnapshot::default())),
            telemetry: Arc::new(Mutex::new(crate::TelemetryStatusSnapshot::default())),
            overlay_visible: Arc::new(AtomicBool::new(true)),
            quit_requested: Arc::new(AtomicBool::new(false)),
            shutdown_requested: Arc::new(AtomicBool::new(false)),
            queue_saturated: Arc::new(AtomicU64::new(0)),
            diag_scenario_id: Arc::new(Mutex::new(None)),
            maintenance_locked: Arc::new(AtomicBool::new(false)),
            maintenance_gate: Arc::new((
                Mutex::new(MaintenanceGateState::default()),
                Condvar::new(),
            )),
            ui_wake: Arc::new(Mutex::new(None)),
            engine_wake: Arc::new(Mutex::new(None)),
        }
    }

    /// Shared atomic counter incremented whenever a command fails with `TrySendError::Full`.
    #[must_use]
    pub fn queue_saturated_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.queue_saturated)
    }

    /// Number of commands rejected because the bounded engine command queue was saturated.
    #[must_use]
    pub fn queue_saturated_count(&self) -> u64 {
        self.queue_saturated.load(Ordering::Relaxed)
    }

    /// Set or clear an explicit sanitized diagnostics scenario/run ID for this process.
    pub fn set_diag_scenario_id(&self, raw: Option<&str>) -> Result<Option<String>, String> {
        let next = match raw {
            None => None,
            Some(s) if s.trim().is_empty() => None,
            Some(s) => Some(sanitize_scenario_id(s).ok_or_else(|| {
                format!(
                    "invalid scenario ID: use 1..={DIAG_SCENARIO_ID_MAX_LEN} ASCII chars [A-Za-z0-9._-] with no paths, emails, UUIDs, or tokens"
                )
            })?),
        };
        *self
            .diag_scenario_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = next.clone();
        Ok(next)
    }

    /// Return the active sanitized diagnostics scenario/run ID (explicit value or `WISP_DIAG_SCENARIO`).
    #[must_use]
    pub fn diag_scenario_id(&self) -> Option<String> {
        let explicit = self
            .diag_scenario_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        resolve_diag_scenario_id(explicit.as_deref())
    }

    /// Return the shared out-of-band shutdown signal checked by the engine supervisor so
    /// shutdown can preempt and bypass a saturated command queue immediately.
    #[must_use]
    pub fn shutdown_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shutdown_requested)
    }

    #[must_use]
    pub fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested.load(Ordering::Acquire)
    }

    /// Non-blocking send into the bounded engine command queue.
    ///
    /// `EngineCommand::Shutdown` ALWAYS signals the out-of-band `shutdown_requested` atomic
    /// immediately (plus best-effort non-blocking wakeup) so shutdown can never block behind a
    /// saturated queue. All other commands fail fast on saturation instead of stalling IPC/UI/tray.
    pub fn send(&self, cmd: EngineCommand) -> Result<(), String> {
        self.try_send(cmd)
    }

    /// Non-blocking enqueue into the bounded engine command queue (returns an explicit error
    /// immediately if the queue is saturated; `Shutdown` is signaled out-of-band and never blocks).
    pub fn try_send(&self, cmd: EngineCommand) -> Result<(), String> {
        if matches!(cmd, EngineCommand::Shutdown) {
            self.shutdown_requested.store(true, Ordering::SeqCst);
            let _ = self.tx.try_send(EngineCommand::Shutdown);
            self.trigger_engine_wake();
            return Ok(());
        }
        let res = self.tx.try_send(cmd).map_err(|e| match e {
            TrySendError::Full(_) => {
                self.queue_saturated.fetch_add(1, Ordering::Relaxed);
                "engine command queue busy; retry shortly".to_string()
            }
            TrySendError::Disconnected(_) => "engine unavailable".to_string(),
        });
        if res.is_ok() {
            self.trigger_engine_wake();
        }
        res
    }

    /// Register or clear a wake callback for the background capture/encode supervisor loop so
    /// idle frames can sleep without 100 Hz command-polling overhead.
    pub fn set_engine_wake(&self, wake: Option<EngineWakeFn>) {
        *self
            .engine_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = wake;
    }

    /// Wake the background engine supervisor immediately if a wake callback is registered.
    pub fn trigger_engine_wake(&self) {
        if let Some(cb) = self
            .engine_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            cb();
        }
    }

    /// Read a consistent snapshot of the engine's live status and telemetry.
    #[must_use]
    pub fn status(&self) -> EngineStatus {
        let mut st = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let sat = self.queue_saturated.load(Ordering::Relaxed);
        if sat > st.runtime_telemetry.engine_queue_saturated {
            st.runtime_telemetry.engine_queue_saturated = sat;
        }
        st
    }

    /// Read the currently active persisted [`AppConfig`].
    #[must_use]
    pub fn config(&self) -> AppConfig {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Read a consistent snapshot of the in-app updater status & available release metadata.
    #[must_use]
    pub fn updater(&self) -> UpdaterStatusSnapshot {
        self.updater
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Update the live in-app updater snapshot and wake any attached UI.
    pub fn set_updater(&self, snapshot: UpdaterStatusSnapshot) {
        *self
            .updater
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        self.trigger_wake();
    }

    /// Read a consistent snapshot of the live desktop telemetry & privacy status.
    #[must_use]
    pub fn telemetry(&self) -> crate::TelemetryStatusSnapshot {
        self.telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Update the live desktop telemetry status snapshot and wake any attached UI.
    pub fn set_telemetry(&self, snapshot: crate::TelemetryStatusSnapshot) {
        *self
            .telemetry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        self.trigger_wake();
    }

    /// Register a wake callback (e.g., `egui::Context::request_repaint`) invoked by the tray thread.
    pub fn set_ui_wake(&self, wake: UiWakeFn) {
        *self
            .ui_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(wake);
    }

    /// Wake the UI event loop (`egui::Context::request_repaint`) if registered.
    pub fn trigger_wake(&self) {
        if let Some(cb) = self
            .ui_wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            cb();
        }
    }

    /// Update OS global hotkey registration statuses from the Win32 tray thread.
    #[allow(clippy::too_many_arguments)]
    pub fn set_hotkeys_registered(
        &self,
        save: bool,
        short_clip: bool,
        record: bool,
        overlay: bool,
        screenshot: bool,
        bookmark: bool,
        cope_overlay: bool,
        mic_mute: bool,
        audio_profile: bool,
    ) {
        let mut st = self
            .status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.hotkeys_checked = true;
        st.hotkey_registered = save;
        st.short_clip_hotkey_registered = short_clip;
        st.record_hotkey_registered = record;
        st.overlay_hotkey_registered = overlay;
        st.screenshot_hotkey_registered = screenshot;
        st.bookmark_hotkey_registered = bookmark;
        st.cope_overlay_hotkey_registered = cope_overlay;
        st.mic_mute_hotkey_registered = mic_mute;
        st.audio_profile_hotkey_registered = audio_profile;
    }

    /// Set overlay visibility directly (used by startup, `Esc`/`×` hide, and tray toggle).
    pub fn set_overlay_visible(&self, visible: bool) {
        self.overlay_visible.store(visible, Ordering::SeqCst);
        self.trigger_wake();
    }

    /// Record that the overlay was opened while a legacy Exclusive Fullscreen D3D game was
    /// foreground so the app can show a dismissible hint advising Windowed Fullscreen.
    pub fn record_overlay_opened_over_exclusive_fullscreen(&self) {
        {
            let mut st = self
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.overlay_opened_over_exclusive_fullscreen = true;
            st.overlay_exclusive_fs_events = st.overlay_exclusive_fs_events.saturating_add(1);
        }
        self.trigger_wake();
    }

    /// Clear the Exclusive Fullscreen overlay notice once the overlay opens normally.
    pub fn clear_overlay_exclusive_fullscreen_notice(&self) {
        let changed = {
            let mut st = self
                .status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let prev = st.overlay_opened_over_exclusive_fullscreen;
            st.overlay_opened_over_exclusive_fullscreen = false;
            prev
        };
        if changed {
            self.trigger_wake();
        }
    }

    /// Ask the UI host and engine to quit cleanly.
    pub fn request_quit(&self) {
        self.quit_requested.store(true, Ordering::SeqCst);
        let _ = self.send(EngineCommand::Shutdown);
        self.trigger_wake();
    }

    #[must_use]
    pub fn is_quit_requested(&self) -> bool {
        self.quit_requested.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn is_maintenance_locked(&self) -> bool {
        self.maintenance_locked.load(Ordering::SeqCst)
    }

    pub fn set_maintenance_locked(&self, locked: bool) {
        self.maintenance_locked.store(locked, Ordering::SeqCst);
    }

    /// Phase 1 of 2-phase maintenance shutdown (`H13`, `H23`, `M32`, Findings 4 & 9):
    /// Allocates a unique daemon-owned `lease_id` and negotiates capture quiesce & lock under an
    /// expiring reservation without terminating the daemon yet.
    ///
    /// Returns `(verdict, lease_id)` where `lease_id != 0` ONLY when `Accepted`.
    pub fn prepare_maintenance_shutdown_lease(
        &self,
        caller_hint: u64,
        timeout: Duration,
    ) -> (MaintenanceShutdownResponse, u64) {
        let (lock, cvar) = &*self.maintenance_gate;
        let (seq, lease_id) = {
            let mut gate = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match gate.lease {
                MaintenanceLeaseState::Idle => {}
                MaintenanceLeaseState::Prepared { started, .. }
                | MaintenanceLeaseState::Committing { started, .. } => {
                    if started.elapsed() >= MAINTENANCE_PREPARE_LEASE_TTL {
                        gate.lease = MaintenanceLeaseState::Idle;
                        self.maintenance_locked.store(false, Ordering::SeqCst);
                    } else {
                        return (MaintenanceShutdownResponse::Busy, 0);
                    }
                }
                MaintenanceLeaseState::Committed { .. } => {
                    return (MaintenanceShutdownResponse::Busy, 0);
                }
            }
            gate.next_seq = gate.next_seq.wrapping_add(1).max(1);
            let seq = gate.next_seq;
            let lease_id = gate.allocate_daemon_lease_id(caller_hint);
            gate.pending.insert(seq, None);
            (seq, lease_id)
        };
        if self
            .send(EngineCommand::PrepareMaintenanceShutdown {
                seq,
                request_id: lease_id,
            })
            .is_err()
        {
            let mut gate = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gate.pending.remove(&seq);
            if gate.engine_stopped {
                gate.lease = MaintenanceLeaseState::Prepared {
                    lease_id,
                    started: Instant::now(),
                };
                self.maintenance_locked.store(true, Ordering::SeqCst);
                return (MaintenanceShutdownResponse::Accepted, lease_id);
            }
            return (MaintenanceShutdownResponse::Busy, 0);
        }
        let deadline = Instant::now() + timeout;
        let mut gate = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(Some(resp)) = gate.pending.get(&seq).copied() {
                gate.pending.remove(&seq);
                return (
                    resp,
                    if resp == MaintenanceShutdownResponse::Accepted {
                        lease_id
                    } else {
                        0
                    },
                );
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if let Some(Some(resp)) = gate.pending.remove(&seq) {
                    return (
                        resp,
                        if resp == MaintenanceShutdownResponse::Accepted {
                            lease_id
                        } else {
                            0
                        },
                    );
                }
                return (MaintenanceShutdownResponse::Busy, 0);
            }
            let (guard, timed_out) = cvar
                .wait_timeout(gate, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gate = guard;
            if timed_out.timed_out() {
                if let Some(Some(resp)) = gate.pending.remove(&seq) {
                    return (
                        resp,
                        if resp == MaintenanceShutdownResponse::Accepted {
                            lease_id
                        } else {
                            0
                        },
                    );
                }
                return (MaintenanceShutdownResponse::Busy, 0);
            }
        }
    }

    /// Back-compat wrapper returning only the decision when caller supplies an explicit `request_id`.
    pub fn prepare_maintenance_shutdown(
        &self,
        request_id: u64,
        timeout: Duration,
    ) -> MaintenanceShutdownResponse {
        if request_id == 0 {
            return MaintenanceShutdownResponse::Refused;
        }
        let (lock, cvar) = &*self.maintenance_gate;
        let seq = {
            let mut gate = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match gate.lease {
                MaintenanceLeaseState::Idle => {}
                MaintenanceLeaseState::Prepared {
                    lease_id: owner,
                    started,
                }
                | MaintenanceLeaseState::Committing {
                    lease_id: owner,
                    started,
                } => {
                    if started.elapsed() >= MAINTENANCE_PREPARE_LEASE_TTL {
                        gate.lease = MaintenanceLeaseState::Idle;
                        self.maintenance_locked.store(false, Ordering::SeqCst);
                    } else if owner != request_id {
                        return MaintenanceShutdownResponse::Busy;
                    }
                }
                MaintenanceLeaseState::Committed { .. } => {
                    return MaintenanceShutdownResponse::Busy;
                }
            }
            gate.next_seq = gate.next_seq.wrapping_add(1).max(1);
            let seq = gate.next_seq;
            gate.pending.insert(seq, None);
            seq
        };
        if self
            .send(EngineCommand::PrepareMaintenanceShutdown { seq, request_id })
            .is_err()
        {
            let mut gate = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gate.pending.remove(&seq);
            if gate.engine_stopped {
                gate.lease = MaintenanceLeaseState::Prepared {
                    lease_id: request_id,
                    started: Instant::now(),
                };
                self.maintenance_locked.store(true, Ordering::SeqCst);
                return MaintenanceShutdownResponse::Accepted;
            }
            return MaintenanceShutdownResponse::Busy;
        }
        let deadline = Instant::now() + timeout;
        let mut gate = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if let Some(Some(resp)) = gate.pending.get(&seq).copied() {
                gate.pending.remove(&seq);
                return resp;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if let Some(Some(resp)) = gate.pending.remove(&seq) {
                    return resp;
                }
                return MaintenanceShutdownResponse::Busy;
            }
            let (guard, timed_out) = cvar
                .wait_timeout(gate, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            gate = guard;
            if timed_out.timed_out() {
                if let Some(Some(resp)) = gate.pending.remove(&seq) {
                    return resp;
                }
                return MaintenanceShutdownResponse::Busy;
            }
        }
    }

    /// Check whether maintenance shutdown request `seq` is still actively awaited by its caller.
    #[must_use]
    pub fn is_maintenance_request_active(&self, seq: u64) -> bool {
        let (lock, _) = &*self.maintenance_gate;
        let gate = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gate.pending.contains_key(&seq)
    }

    /// Called exclusively by the serialized engine supervisor thread to deliver its Phase-1 prepare
    /// decision. Records `Prepared { lease_id, started }` when `Accepted` and returns `true`
    /// only if the caller is still actively waiting (`H13`, `H23`, `M32`).
    #[must_use]
    pub fn complete_maintenance_prepare(
        &self,
        seq: u64,
        request_id: u64,
        response: MaintenanceShutdownResponse,
    ) -> bool {
        let (lock, cvar) = &*self.maintenance_gate;
        let mut gate = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = gate.pending.get_mut(&seq) {
            *slot = Some(response);
            if response == MaintenanceShutdownResponse::Accepted {
                gate.lease = MaintenanceLeaseState::Prepared {
                    lease_id: request_id,
                    started: Instant::now(),
                };
            }
            cvar.notify_all();
            true
        } else {
            false
        }
    }

    /// Step 2a (reversible!): Reserve commit for `lease_id` BEFORE delivering the IPC ack or
    /// sending `GO` to the helper (`Finding 4`).
    ///
    /// Keeps `lease_id` and its expiry timestamp intact so a subsequent write/flush failure can
    /// atomically call `abort_commit_maintenance_shutdown(lease_id)` and restore replay cleanly!
    #[must_use]
    pub fn begin_commit_maintenance_shutdown(&self, lease_id: u64) -> bool {
        let (lock, _) = &*self.maintenance_gate;
        let mut expired_owner = None;
        let ok = {
            let mut gate = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match gate.lease {
                MaintenanceLeaseState::Prepared {
                    lease_id: owner,
                    started,
                } if owner == lease_id && started.elapsed() < MAINTENANCE_PREPARE_LEASE_TTL => {
                    gate.lease = MaintenanceLeaseState::Committing {
                        lease_id,
                        started: Instant::now(),
                    };
                    true
                }
                MaintenanceLeaseState::Prepared {
                    lease_id: owner,
                    started,
                }
                | MaintenanceLeaseState::Committing {
                    lease_id: owner,
                    started,
                } if started.elapsed() >= MAINTENANCE_PREPARE_LEASE_TTL => {
                    gate.lease = MaintenanceLeaseState::Idle;
                    self.maintenance_locked.store(false, Ordering::SeqCst);
                    expired_owner = Some(owner);
                    false
                }
                _ => false,
            }
        };
        if let Some(owner) = expired_owner {
            let _ = self.send(EngineCommand::CancelMaintenanceShutdown { request_id: owner });
        }
        ok
    }

    /// Step 2b (terminal): Finalize commit ONLY AFTER the IPC commit reply write+flush succeeded
    /// (or helper `GO` was delivered) and confirm `lease_id` is still current and unexpired (`Finding 4`).
    #[must_use]
    pub fn finalize_commit_maintenance_shutdown(&self, lease_id: u64) -> bool {
        let (lock, _) = &*self.maintenance_gate;
        let mut expired_owner = None;
        let valid = {
            let mut gate = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match gate.lease {
                MaintenanceLeaseState::Committing {
                    lease_id: owner,
                    started,
                } if owner == lease_id && started.elapsed() < MAINTENANCE_PREPARE_LEASE_TTL => {
                    gate.lease = MaintenanceLeaseState::Committed { lease_id };
                    true
                }
                MaintenanceLeaseState::Committing {
                    lease_id: owner,
                    started,
                } if started.elapsed() >= MAINTENANCE_PREPARE_LEASE_TTL => {
                    gate.lease = MaintenanceLeaseState::Idle;
                    self.maintenance_locked.store(false, Ordering::SeqCst);
                    expired_owner = Some(owner);
                    false
                }
                _ => false,
            }
        };
        if let Some(owner) = expired_owner {
            let _ = self.send(EngineCommand::CancelMaintenanceShutdown { request_id: owner });
        }
        if valid {
            self.maintenance_locked.store(true, Ordering::SeqCst);
            let _ = self.send(EngineCommand::CommitMaintenanceShutdown {
                request_id: lease_id,
            });
        }
        valid
    }

    /// Step 2b-abort: Atomically roll back an in-flight `Committing` (or `Prepared`) reservation
    /// when IPC reply write/flush or helper `ARM` delivery fails (`Finding 4`).
    pub fn abort_commit_maintenance_shutdown(&self, lease_id: u64) -> bool {
        self.cancel_maintenance_shutdown(lease_id)
    }

    /// Recover a `Committed` maintenance shutdown reservation strictly when terminal helper `GO`
    /// delivery failed AND the helper verifiably exited inert before starting mutation (`H4`).
    ///
    /// Transitions `Committed { lease_id } -> Idle`, clears `maintenance_locked = false`, and
    /// sends `EngineCommand::CancelMaintenanceShutdown { request_id: lease_id }` so the engine
    /// restores prior replay intent cleanly.
    #[must_use]
    pub fn recover_failed_terminal_commit(&self, lease_id: u64) -> bool {
        let (lock, _) = &*self.maintenance_gate;
        let recovered = {
            let mut gate = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match gate.lease {
                MaintenanceLeaseState::Committed { lease_id: owner } if owner == lease_id => {
                    gate.lease = MaintenanceLeaseState::Idle;
                    true
                }
                _ => false,
            }
        };
        if recovered {
            self.maintenance_locked.store(false, Ordering::SeqCst);
            let _ = self.send(EngineCommand::CancelMaintenanceShutdown {
                request_id: lease_id,
            });
        }
        recovered
    }

    /// Single-step commit convenience for tests and local callers (`begin_commit` + `finalize_commit`).
    #[must_use]
    pub fn commit_maintenance_shutdown(&self, request_id: u64) -> bool {
        self.begin_commit_maintenance_shutdown(request_id)
            && self.finalize_commit_maintenance_shutdown(request_id)
    }

    /// Cancel an uncommitted (`Prepared` OR `Committing`) maintenance lease strictly if `request_id`
    /// is its active owner, restoring `maintenance_locked = false` and delivering
    /// `EngineCommand::CancelMaintenanceShutdown` to the engine (`M32`, Finding 4).
    pub fn cancel_maintenance_shutdown(&self, request_id: u64) -> bool {
        let (lock, _) = &*self.maintenance_gate;
        let owned = {
            let mut gate = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match gate.lease {
                MaintenanceLeaseState::Prepared {
                    lease_id: owner, ..
                }
                | MaintenanceLeaseState::Committing {
                    lease_id: owner, ..
                } if owner == request_id => {
                    gate.lease = MaintenanceLeaseState::Idle;
                    true
                }
                _ => false,
            }
        };
        if owned {
            self.maintenance_locked.store(false, Ordering::SeqCst);
            let _ = self.send(EngineCommand::CancelMaintenanceShutdown { request_id });
        }
        owned
    }

    /// Query the authoritative state of `lease_id` for lost-reply recovery (`Finding 4`).
    #[must_use]
    pub fn query_maintenance_status(&self, lease_id: u64) -> &'static str {
        let (lock, _) = &*self.maintenance_gate;
        let gate = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match gate.lease {
            MaintenanceLeaseState::Prepared {
                lease_id: owner,
                started,
            } if owner == lease_id && started.elapsed() < MAINTENANCE_PREPARE_LEASE_TTL => {
                "prepared"
            }
            MaintenanceLeaseState::Committing {
                lease_id: owner,
                started,
            } if owner == lease_id && started.elapsed() < MAINTENANCE_PREPARE_LEASE_TTL => {
                "committing"
            }
            MaintenanceLeaseState::Committed { lease_id: owner } if owner == lease_id => {
                "committed"
            }
            _ => "none",
        }
    }

    /// Atomically expire `owner_id`'s `Prepared` or `Committing` lease strictly under
    /// `maintenance_gate` if its deadline has elapsed (`Finding 4`, `M32`).
    ///
    /// Returns `true` ONLY when this call actually expired `owner_id` (transitioning it to `Idle`
    /// and unlocking `maintenance_locked`), ensuring the engine loop never races an in-flight
    /// `Committing` or `Committed` lease.
    #[must_use]
    pub fn try_expire_maintenance_lease(&self, owner_id: u64) -> bool {
        let (lock, _) = &*self.maintenance_gate;
        let mut gate = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match gate.lease {
            MaintenanceLeaseState::Prepared {
                lease_id: owner,
                started,
            }
            | MaintenanceLeaseState::Committing {
                lease_id: owner,
                started,
            } if owner == owner_id && started.elapsed() >= MAINTENANCE_PREPARE_LEASE_TTL => {
                gate.lease = MaintenanceLeaseState::Idle;
                self.maintenance_locked.store(false, Ordering::SeqCst);
                true
            }
            _ => false,
        }
    }

    /// Expire any stale `Prepared` or `Committing` lease whose owner disappeared (`H23`, Finding 4).
    pub fn expire_maintenance_prepare_if_stale(&self) -> Option<u64> {
        let (lock, _) = &*self.maintenance_gate;
        let mut gate = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match gate.lease {
            MaintenanceLeaseState::Prepared {
                lease_id: owner,
                started,
            }
            | MaintenanceLeaseState::Committing {
                lease_id: owner,
                started,
            } if started.elapsed() >= MAINTENANCE_PREPARE_LEASE_TTL => {
                gate.lease = MaintenanceLeaseState::Idle;
                self.maintenance_locked.store(false, Ordering::SeqCst);
                Some(owner)
            }
            _ => None,
        }
    }

    /// Mark the engine supervisor thread as having exited cleanly (`H13`).
    pub fn mark_engine_stopped(&self) {
        let (lock, cvar) = &*self.maintenance_gate;
        let mut gate = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gate.engine_stopped = true;
        cvar.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn engine_handle_send_is_nonblocking_on_saturated_queue_and_shutdown_preempts() {
        let (tx, _rx) = mpsc::sync_channel::<EngineCommand>(2);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );

        handle.send(EngineCommand::ReloadVst3).unwrap();
        handle.send(EngineCommand::ReloadVst3).unwrap();
        // Queue is now 100% full; synchronous callers (`send` & `try_send`) MUST fail fast.
        let err = handle
            .send(EngineCommand::CaptureScreenshot)
            .expect_err("send on saturated queue must return backpressure error without blocking");
        assert!(err.contains("engine command queue busy"));

        // Out-of-band shutdown MUST succeed immediately even while the queue stays 100% full.
        assert!(!handle.is_shutdown_requested());
        handle
            .send(EngineCommand::Shutdown)
            .expect("shutdown must bypass saturated command queue");
        assert!(handle.is_shutdown_requested());
        assert_eq!(handle.queue_saturated_count(), 1);
        assert_eq!(handle.status().runtime_telemetry.engine_queue_saturated, 1);
    }

    #[test]
    fn sanitize_scenario_id_validates_bounds_charset_and_rejects_secrets() {
        assert_eq!(sanitize_scenario_id("SC-01").as_deref(), Some("SC-01"));
        assert_eq!(
            sanitize_scenario_id("  SC-08_win11-26100_run01  ").as_deref(),
            Some("SC-08_win11-26100_run01")
        );
        assert_eq!(
            sanitize_scenario_id("vm-no-gpu.sc04.2026-04-15").as_deref(),
            Some("vm-no-gpu.sc04.2026-04-15")
        );
        assert_eq!(
            sanitize_scenario_id("2026-04-15").as_deref(),
            Some("2026-04-15")
        );
        assert_eq!(
            sanitize_scenario_id("SC-04_w10-19045_20260415").as_deref(),
            Some("SC-04_w10-19045_20260415")
        );
        let max_len = "S".repeat(DIAG_SCENARIO_ID_MAX_LEN);
        assert_eq!(sanitize_scenario_id(&max_len), Some(max_len));

        // Reject empty, overlong, path traversal, paths, emails, control chars, headers, UUIDs,
        // account/identity prefixes (numeric or alphanumeric suffixes), standalone pure-digit IDs
        // (including bare `20260415`), embedded >=9 digit runs, and tokens.
        for bad in [
            "",
            "   ",
            &"A".repeat(DIAG_SCENARIO_ID_MAX_LEN + 1),
            ".hidden",
            "SC..01",
            r"C:\Users\Alice\clip",
            "/etc/passwd",
            "dev@example.com",
            "SC-01\nInjected",
            "SC-01\0null",
            "Authorization: Bearer xyz123",
            "a504de2a-5aac-5b1c-968a-be06b31dca02",
            "wisp_at_secret123456",
            "wisp_rt_secret123456",
            "eyJhbGciOiJFZERTQSJ9",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "acct_998877",
            "acct12345",
            "acctA1",
            "account-42",
            "user_123",
            "user999",
            "userAB12",
            "usr_1",
            "usrAlpha",
            "uid_88",
            "uidDev9",
            "puuid_abc123",
            "puuidXYZ1",
            "riot_id_55",
            "riot1234",
            "riotNA1",
            "steam_76561198000000001",
            "steamid_12345",
            "steamEUabc",
            "discord_12345",
            "discordTag99",
            "player_01",
            "playerOne",
            "998877",
            "20260415",
            "76561198000000001",
            "123456789012345678",
            "SC-01_76561198000000001",
        ] {
            assert_eq!(
                sanitize_scenario_id(bad),
                None,
                "unsafe scenario ID must be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn engine_handle_scenario_id_setter_validates_and_clears() {
        let (tx, _rx) = mpsc::sync_channel::<EngineCommand>(2);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        assert_eq!(
            handle
                .set_diag_scenario_id(Some("SC-04_w10-19045_r1"))
                .unwrap(),
            Some("SC-04_w10-19045_r1".to_string())
        );
        assert_eq!(
            handle.diag_scenario_id().as_deref(),
            Some("SC-04_w10-19045_r1")
        );
        assert!(
            handle
                .set_diag_scenario_id(Some("dev@example.com"))
                .is_err()
        );
        // Rejected update must not overwrite existing valid scenario ID.
        assert_eq!(
            handle.diag_scenario_id().as_deref(),
            Some("SC-04_w10-19045_r1")
        );
        assert_eq!(handle.set_diag_scenario_id(None).unwrap(), None);
    }

    #[test]
    fn hotkey_conflicts_stay_empty_before_check_and_report_failed_bindings() {
        let mut cfg = AppConfig::default();
        let mut st = EngineStatus::default();
        assert!(st.conflicting_hotkeys(&cfg).is_empty());

        st.hotkeys_checked = true;
        st.hotkey_registered = true;
        st.short_clip_hotkey_registered = true;
        st.record_hotkey_registered = true;
        st.overlay_hotkey_registered = false; // e.g., Alt+X bound by another overlay
        st.screenshot_hotkey_registered = true;
        st.bookmark_hotkey_registered = true;
        st.cope_overlay_hotkey_registered = true;

        let conflicts = st.conflicting_hotkeys(&cfg);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].0, "Overlay");
        assert_eq!(conflicts[0].1, cfg.overlay_hotkey);

        // Disabling a keybind (empty string) must clear its conflict even when unregistered.
        cfg.overlay_hotkey.clear();
        assert!(st.conflicting_hotkeys(&cfg).is_empty());

        // Optional audio keybinds also report conflicts when non-empty and unregistered.
        cfg.mic_mute_hotkey = "Ctrl+Shift+M".into();
        st.mic_mute_hotkey_registered = false;
        let conflicts = st.conflicting_hotkeys(&cfg);
        assert_eq!(conflicts, vec![("Mute microphone", "Ctrl+Shift+M".into())]);
    }

    #[test]
    fn overlay_exclusive_fullscreen_notice_state_tracks_count_clears_and_deserializes() {
        let (tx, _rx) = std::sync::mpsc::sync_channel(ENGINE_COMMAND_QUEUE_CAP);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );

        let initial = handle.status();
        assert!(!initial.overlay_opened_over_exclusive_fullscreen);
        assert_eq!(initial.overlay_exclusive_fs_events, 0);

        handle.record_overlay_opened_over_exclusive_fullscreen();
        handle.record_overlay_opened_over_exclusive_fullscreen();
        let triggered = handle.status();
        assert!(triggered.overlay_opened_over_exclusive_fullscreen);
        assert_eq!(triggered.overlay_exclusive_fs_events, 2);

        handle.clear_overlay_exclusive_fullscreen_notice();
        let cleared = handle.status();
        assert!(!cleared.overlay_opened_over_exclusive_fullscreen);
        assert_eq!(cleared.overlay_exclusive_fs_events, 2);

        // Older daemon/UI snapshots without these fields deserialize cleanly to defaults.
        let legacy: EngineStatus = serde_json::from_str("{}").expect("deserialize legacy status");
        assert!(!legacy.overlay_opened_over_exclusive_fullscreen);
        assert_eq!(legacy.overlay_exclusive_fs_events, 0);
    }

    #[test]
    fn two_phase_maintenance_shutdown_enforces_single_owner_lease_and_timeout_cleanup() {
        let (tx, rx) = std::sync::mpsc::sync_channel(ENGINE_COMMAND_QUEUE_CAP);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );

        // 1. Timeout cancels request so late engine completion returns false (`H13`).
        let resp = handle.prepare_maintenance_shutdown(101, Duration::from_millis(15));
        assert_eq!(resp, MaintenanceShutdownResponse::Busy);
        let cmd = rx.try_recv().expect("prepare command queued");
        let EngineCommand::PrepareMaintenanceShutdown { seq, request_id } = cmd else {
            panic!("expected PrepareMaintenanceShutdown");
        };
        assert_eq!(request_id, 101);
        assert!(!handle.is_maintenance_request_active(seq));
        assert!(!handle.complete_maintenance_prepare(
            seq,
            request_id,
            MaintenanceShutdownResponse::Accepted
        ));

        // 2. Single-owner lease accepts owner 202, rejects overlapping owner 303, rejects wrong
        //    owner cancel/commit, and commits cleanly for owner 202 (`H23`, `M32`).
        let handle_bg = handle.clone();
        let responder = std::thread::spawn(move || {
            let EngineCommand::PrepareMaintenanceShutdown { seq, request_id } =
                rx.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected PrepareMaintenanceShutdown");
            };
            assert_eq!(request_id, 202);
            assert!(handle_bg.is_maintenance_request_active(seq));
            assert!(handle_bg.complete_maintenance_prepare(
                seq,
                request_id,
                MaintenanceShutdownResponse::Accepted
            ));
            // Drain commit command before closing channel.
            let commit_cmd = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                commit_cmd,
                EngineCommand::CommitMaintenanceShutdown { request_id: 202 }
            ));
            drop(rx);
        });
        assert_eq!(
            handle.prepare_maintenance_shutdown(202, Duration::from_secs(2)),
            MaintenanceShutdownResponse::Accepted
        );
        // Overlapping second caller gets Busy immediately without disrupting owner 202
        assert_eq!(
            handle.prepare_maintenance_shutdown(303, Duration::from_millis(20)),
            MaintenanceShutdownResponse::Busy
        );
        // Wrong owner cannot cancel or commit owner 202's lease (`M32`)
        assert!(!handle.cancel_maintenance_shutdown(303));
        assert!(!handle.commit_maintenance_shutdown(303));
        // Owning request_id commits cleanly
        assert!(handle.commit_maintenance_shutdown(202));
        responder.join().unwrap();

        // 3. Reversible commit delivery failure (`Finding 4`): begin_commit -> abort_commit
        //    MUST return true, unlock handle, and deliver CancelMaintenanceShutdown to worker!
        let (tx2, rx2) = std::sync::mpsc::sync_channel(ENGINE_COMMAND_QUEUE_CAP);
        let h2 = EngineHandle::new(
            tx2,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        let h2_bg = h2.clone();
        let worker2 = std::thread::spawn(move || {
            let EngineCommand::PrepareMaintenanceShutdown { seq, request_id } =
                rx2.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected PrepareMaintenanceShutdown");
            };
            h2_bg.set_maintenance_locked(true);
            assert!(h2_bg.complete_maintenance_prepare(
                seq,
                request_id,
                MaintenanceShutdownResponse::Accepted
            ));
            // Must receive CancelMaintenanceShutdown when commit ack delivery fails!
            let cancel_cmd = rx2.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(matches!(
                cancel_cmd,
                EngineCommand::CancelMaintenanceShutdown { request_id: got } if got == request_id
            ));
        });
        let (resp2, lease2) = h2.prepare_maintenance_shutdown_lease(999, Duration::from_secs(2));
        assert_eq!(resp2, MaintenanceShutdownResponse::Accepted);
        assert_ne!(lease2, 0);
        assert!(h2.begin_commit_maintenance_shutdown(lease2));
        assert_eq!(h2.query_maintenance_status(lease2), "committing");
        // Simulate IPC write/flush failure: abort_commit MUST succeed & unlock handle!
        assert!(h2.abort_commit_maintenance_shutdown(lease2));
        assert!(!h2.is_maintenance_locked());
        assert_eq!(h2.query_maintenance_status(lease2), "none");
        worker2.join().unwrap();

        // 4. Disconnected channel WITHOUT clean stop returns Busy (never Accepted!).
        assert_eq!(
            handle.prepare_maintenance_shutdown(404, Duration::from_millis(50)),
            MaintenanceShutdownResponse::Busy
        );

        // 5. Disconnected channel AFTER clean stop returns Accepted & allows commit.
        let (tx3, _rx3) = std::sync::mpsc::sync_channel(ENGINE_COMMAND_QUEUE_CAP);
        drop(_rx3);
        let h3 = EngineHandle::new(
            tx3,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        h3.mark_engine_stopped();
        let (resp3, lease3) = h3.prepare_maintenance_shutdown_lease(505, Duration::from_millis(50));
        assert_eq!(resp3, MaintenanceShutdownResponse::Accepted);
        assert!(h3.is_maintenance_locked());
        assert!(h3.begin_commit_maintenance_shutdown(lease3));
        assert!(h3.finalize_commit_maintenance_shutdown(lease3));
        assert_eq!(h3.query_maintenance_status(lease3), "committed");
    }
}
