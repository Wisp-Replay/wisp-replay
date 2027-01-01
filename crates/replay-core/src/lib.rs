//! Pure-Rust core domain types for Wisp Replay.
//!
//! Zero Windows COM/WinRT dependencies live here so timestamps, settings,
//! frame pacing, GOP ring buffering, audio routing, and adapter selection
//! remain fast and deterministic under `cargo test` on both Linux and Windows.

pub mod adapter;
pub mod audio_routing;
pub mod config;
pub mod control;
pub mod feedback;
pub mod game;
pub mod h264;
pub mod library;
pub mod pacer;
pub mod packet;
pub mod player;
pub mod ringbuf;
pub mod routing_matrix;
pub mod stats;
pub mod telemetry;
pub mod time;
pub mod trigger;
pub mod updater;
pub mod vst3_control;

/// Authoritative application release version compiled into every Wisp binary.
///
/// Matches `WISP_SETUP_VERSION` during Nightly/Stable release builds (e.g.
/// `0.1.0-nightly.20261228.5`) and falls back to `CARGO_PKG_VERSION` for local dev builds.
pub const APP_VERSION: &str = env!("WISP_APP_VERSION");

pub use adapter::{AdapterCandidate, AdapterSelectionError, select_hardware_adapter};
pub use audio_routing::{
    AudioSessionRecord, AudioSessionState, AudioTrackCategory, CaptureManifest,
    CategoryManifestEntry, CategoryPolicy, CategoryTargetPlan, ClipAudioTrackInfo,
    ClipAudioWaveforms, ClipRemixProbe, ClipRemixRequest, ClipRemixSummary, EndpointMetadata,
    LifecycleTelemetry, LiveMixMeterSnapshot, LoopbackMode, ObservedInterval, OsEvidence,
    ProcessIdentity, ProcessKey, RemixMasterSettings, RemixMixConfig, RemixMuteRegion,
    RemixNormalizeMode, RemixPlanError, RemixTrackGain, RoutingPlan, SILENCE_STEM_FRAME,
    SelectiveRemixAudit, SelectiveRemixRequest, SourceConfidence, StemFrame, StemFrameFlags,
    TrackMeterLevel, TrackWaveformData, audio_manifest_sidecar_path, compute_remix_normalize_gain,
    find_audio_manifest_sidecar_path, is_valid_direct_parent, legacy_audio_manifest_sidecar_path,
    legacy_stem_audio_manifest_sidecar_path, normalize_exe_name, resolve_category_plan,
    validate_selective_remix_plan,
};
pub use config::{
    AppConfig, AudioDeviceInfo, AudioMixParams, AudioTrackMode, AutoDuckConfig, AvailableCodecs,
    BufferStorageMode, CaptureSourceKind, CaptureSourcePreview, CaptureTarget, Cs2AutoClipConfig,
    DEFAULT_CS2_GSI_PORT, DEFAULT_DISCORD_SHARE_MAX_MB, DEFAULT_LONG_CLIP_SECS,
    DEFAULT_LOOKBACK_SECS, DEFAULT_SHORT_CLIP_SECS, DISCORD_SHARE_PRESETS_MB,
    DISK_CACHE_RECOMMENDED_MIN_LOOKBACK_SECS, EqBandConfig, HotkeySpec, MAX_DISCORD_SHARE_MAX_MB,
    MAX_LONG_CLIP_SECS, MAX_LOOKBACK_SECS, MAX_SHORT_CLIP_SECS, MAX_TARGET_FPS, MIN_CS2_GSI_PORT,
    MIN_DISCORD_SHARE_MAX_MB, MIN_LONG_CLIP_SECS, MIN_LOOKBACK_SECS, MIN_SHORT_CLIP_SECS,
    MicChannelMode, MicDspConfig, MicDspPreset, MicInputMode, NoiseSuppressionMode,
    NotificationPosition, OutputResolution, PreviewImage, QualityPreset, RateControlMode,
    ReplaySettings, SettingsError, SmartBitrateQuality, UiThemePreset, UpdateTrack,
    ValorantAutoClipConfig, VideoCodec, default_flat_eq_bands, default_update_track,
    discord_hard_cap_bytes, discord_target_encode_bytes, parse_hotkey_spec, parse_ptt_key_vk,
    recommended_bitrate_mbps,
};
pub use control::{
    Cs2GsiStatus, DEFAULT_TOAST_DURATION_MS, DIAG_SCENARIO_ENV_VAR, DIAG_SCENARIO_ID_MAX_LEN,
    ENGINE_COMMAND_QUEUE_CAP, EngineCommand, EngineHandle, EngineState, EngineStatus, EngineWakeFn,
    MAINTENANCE_PREPARE_LEASE_TTL, MaintenanceShutdownResponse, RuntimeBackendCapabilities,
    RuntimePerformanceCounters, RuntimeTelemetryCounters, SavedClipInfo, SavedScreenshotInfo,
    ToastAction, ToastMessage, ToastTone, UiWakeFn, resolve_diag_scenario_id, sanitize_scenario_id,
};
pub use feedback::{
    FEEDBACK_ACTUAL_MAX_CHARS, FEEDBACK_ACTUAL_MIN_CHARS, FEEDBACK_CONTACT_MAX_CHARS,
    FEEDBACK_DEDUPE_WINDOW_SECS, FEEDBACK_ERROR_CODE_MAX_CHARS, FEEDBACK_EXPECTED_MAX_CHARS,
    FEEDBACK_MAX_CONFIG_TOML_BYTES, FEEDBACK_MAX_CRASH_LOG_BYTES, FEEDBACK_MAX_LOG_TAIL_BYTES,
    FEEDBACK_MAX_REQUEST_BYTES, FEEDBACK_MAX_SNAPSHOT_BYTES, FEEDBACK_MIN_SUBMIT_INTERVAL_SECS,
    FEEDBACK_REDACTION_MARKER, FEEDBACK_SCHEMA_VERSION, FEEDBACK_SUBSYSTEM_MAX_CHARS,
    FEEDBACK_WORKAROUND_MAX_CHARS, FeedbackAppMetadataV1, FeedbackAttachmentBundleV1,
    FeedbackCategory, FeedbackDraftContext, FeedbackDraftInput, FeedbackKind,
    FeedbackPreviewSummary, FeedbackReportSubmitResponseV1, FeedbackReportSubmitV1,
    FeedbackTriggerSource, build_feedback_cluster_key, clamp_trimmed_chars,
    normalize_cluster_segment, sanitize_error_code, sanitize_subsystem, validate_feedback_draft,
};
pub use game::{detect_game_from_executable, detect_game_from_text, well_known_game_names};
pub use h264::{
    annex_b_to_avcc, annex_b_to_avcc_into, annex_b_to_avcc_len, annex_b_to_hvcc,
    annex_b_to_hvcc_into, annex_b_to_hvcc_len, contains_av1_keyframe, contains_hevc_keyframe,
    contains_idr_nal, extract_av1_sequence_header, extract_hevc_vps_sps_pps, extract_sps_pps,
    for_each_annex_b_nal, hevc_nal_unit_type, parse_annex_b_nals, parse_av1_seq_profile_level,
    try_for_each_annex_b_nal, write_annex_b_as_avcc, write_annex_b_as_hvcc,
};
pub use library::{
    AUDIO_MANIFESTS_SUBDIR, BOOKMARKS_SUBDIR, ClipEventMeta, ClipsLayoutMigrationReport,
    CustomFolder, LEGACY_WISP_LIBRARY_META_FILENAME, LIBRARY_META_FILENAME, LibraryMetadata,
    RetentionReport, StorageRetentionSnapshot, WISP_LAYOUT_MARKER_FILENAME, WISP_METADATA_DIR,
    bookmarks_sidecar_path, compute_clips_folder_usage, compute_storage_retention_snapshot,
    find_bookmarks_sidecar_path, legacy_bookmarks_sidecar_path, library_meta_path,
    migrate_clips_directory, organize_clips_directory_if_needed, preview_clips_directory_migration,
    preview_storage_retention, prune_orphaned_sidecars, remove_clip_sidecars,
    run_storage_retention, unique_derived_clip_path, unique_derived_path_with_ext,
    wisp_layout_marker_path, wisp_metadata_dir,
};
pub use pacer::{FramePacer, PaceDecision};
pub use packet::{
    AudioCodecConfig, Av1CodecConfig, AvcCodecConfig, EncodedAudioPacket, EncodedVideoPacket,
    HevcCodecConfig, VideoCodecConfig,
};
pub use player::{ClipPlayerSession, PlayerSnapshot, SharedGpuTextureFrame};
pub use ringbuf::{
    AudioRingBuffer, BookmarkEntry, BookmarkRing, ClipBookmark, GopClipSnapshot, GopRingBuffer,
    SnapshotPacketMeta, cleanup_stale_ring_cache,
};
pub use routing_matrix::{
    AudioProfilePreset, CustomAppRoute, MIXER_CHANNEL_COUNT, MixerChannelId, RouteCell,
    RoutingMatrixConfig, RoutingMatrixLive, RunningAudioApp, SUBMIX_BUS_COUNT, SubmixBus,
    SubmixBusConfig, mix_submix_bus_block, soft_limit_sample,
};
pub use stats::{
    CaptureStats, CaptureStatsCounters, CaptureSummary, FrameMeta, MAX_RETAINED_INTERVALS,
};
pub use telemetry::{
    ResolvedTelemetryLevel, TELEMETRY_MAX_EVENTS_PER_BATCH, TELEMETRY_SCHEMA_VERSION,
    TelemetryAppContextV1, TelemetryBatchV1, TelemetryCodec, TelemetryCpuArch,
    TelemetryDisplayResBucket, TelemetryEncoderBackend, TelemetryEventKind, TelemetryEventV1,
    TelemetryFullDiagnosticsV1, TelemetryGpuVendor, TelemetryInstallKind, TelemetryLevel,
    TelemetryOsBucket, TelemetryRecordingBucket, TelemetrySessionPayloadV1,
    TelemetryStatusSnapshot, TelemetryTrack, TelemetryUpdateOutcome, TelemetryUpdatePayloadV1,
    TelemetryUptimeBucket, bucket_recording_secs, bucket_uptime_secs, classify_display_res_bucket,
    classify_encoder_backend, classify_gpu_vendor, classify_os_bucket, current_cpu_arch,
    is_valid_error_code, is_valid_event_id, is_valid_gpu_model_bucket, is_valid_install_hash,
    is_valid_semver, is_valid_source_site, is_valid_unix_ms, resolve_effective_telemetry_level,
    sanitize_gpu_model_bucket,
};
pub use time::{HNS_PER_MILLISECOND, HNS_PER_SECOND, QpcTimestamp, format_mm_ss, qpc_ticks_to_hns};
pub use trigger::{AutoClipDirective, PendingTriggerQueue, ReplayTrigger};
pub use updater::{
    AccountAddonSnapshot, AccountAddonState, AvailableUpdateInfo, DEFAULT_WISP_API_URL,
    DEFAULT_WISP_APP_URL, DEFAULT_WISP_RELEASES_URL, DEFAULT_WISP_WEB_URL, InstallKind,
    ReleaseNoteItem, ReleaseSummaryEntry, UpdaterPhase, UpdaterStatusSnapshot,
};
pub use vst3_control::{
    DEFAULT_CONTROL_API_PORT, MAX_REMOTE_BOOKMARK_LABEL_CHARS, MAX_VST3_PARAMS_PER_SLOT,
    MAX_VST3_SLOTS, MIN_CONTROL_API_PORT, RemoteControlAction, RemoteControlConfig,
    RemoteControlEffect, RemoteControlStatus, VST3_PARAM_BP_MAX, Vst3ParamDescriptor,
    Vst3ParamOverride, Vst3PluginInfo, Vst3RackConfig, Vst3SlotConfig, Vst3SlotRuntimeStatus,
    Vst3SlotState, apply_remote_control_action_with_runtime, parse_remote_control_action_json,
};
pub use wisp_ipc::constant_time_eq;

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically persist `bytes` to `target_path` via a unique sibling temp file, `sync_all`, and rename.
pub fn write_bytes_atomic(target_path: &Path, tmp_ext: &str, bytes: &[u8]) -> io::Result<()> {
    let parent = match target_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => {
            fs::create_dir_all(p)?;
            wisp_ipc::hide_wisp_ancestor_dir(p);
            p
        }
        _ => Path::new("."),
    };
    let base_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("wisp");
    let pid = std::process::id();
    let mut tmp = None;
    let mut file = None;
    for _ in 0..8 {
        let seq = ATOMIC_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{base_name}.{pid}.{seq}.{tmp_ext}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                tmp = Some(candidate);
                file = Some(f);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (Some(tmp_path), Some(mut f)) = (tmp, file) else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temp file for atomic write",
        ));
    };
    let write_res = (|| -> io::Result<()> {
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        let mut last_err = None;
        for attempt in 0..3 {
            match fs::rename(&tmp_path, target_path) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let retryable = cfg!(windows) && err.kind() == io::ErrorKind::PermissionDenied;
                    last_err = Some(err);
                    if retryable && attempt < 2 {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("atomic rename failed")))
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}
