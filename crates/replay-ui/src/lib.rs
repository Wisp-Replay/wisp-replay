//! Minimalist obsidian-grid Settings & Control UI (`egui` + native Direct3D 11).
//!
//! Architectural dark aesthetic: deep obsidian canvas (`#09090B`), hairline grid borders
//! (`#23232E`), high-contrast semantic controls (emerald LIVE/ON, crimson OFF, vivid indigo
//! primary actions), Discord-style live capture source previews (Applications + Entire Screen),
//! and native video preview thumbnails & in-app playback in the Clips gallery.

mod d3d11_host;
pub mod icons;
pub mod theme;
mod tracked_state;
mod views;

use tracked_state::{
    BookmarksFingerprint, ClipsFingerprint, LibraryMetaFingerprint, TrackedBookmarks, TrackedClips,
    TrackedLibraryMeta, bookmarks_fingerprint,
};

use views::audio_remix_editor::*;
use views::capture_settings::{AutoClipGame, KeybindSlot};
use views::clip_player::*;
use views::clips_library::*;
use views::feedback::{FeedbackModalState, PassiveFeedbackBanner};
use views::home::CachedHomeTelemetry;

use icons::{
    WispIcon, icon_button_styled, icon_only_button, icon_primary_button, icon_sharp_button,
    icon_tinted_button, icon_white_primary_button, icon_widget, paint_game_icon,
    paint_icon_centered,
};
use theme::palette::*;
use theme::{IconFill, UiTheme, active_theme, set_active_theme};

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

pub use d3d11_host::UiHostError;
use d3d11_host::{D3d11EguiApp, SHARED_VIDEO_TEXTURE_ID, WindowConfig, run_d3d11_window};
use egui::{
    self, Align, Color32, ColorImage, CornerRadius, FontId, Frame, Key, Layout, Margin, Rect,
    RichText, Sense, Stroke, TextureHandle, TextureId, TextureOptions, Vec2, ViewportCommand, pos2,
    vec2,
};
use replay_core::{
    AccountAddonSnapshot, AccountAddonState, AppConfig, AudioDeviceInfo, AudioProfilePreset,
    AudioTrackCategory, AudioTrackMode, BufferStorageMode, CaptureSourceKind, CaptureSourcePreview,
    CaptureTarget, ClipAudioTrackInfo, ClipAudioWaveforms, ClipBookmark, ClipEventMeta,
    ClipPlayerSession, ClipRemixProbe, ClipRemixRequest, ClipRemixSummary,
    ClipsLayoutMigrationReport, Cs2GsiStatus, CustomFolder, DEFAULT_TOAST_DURATION_MS,
    DISCORD_SHARE_PRESETS_MB, EngineCommand, EngineHandle, EngineState, EngineStatus,
    FEEDBACK_ACTUAL_MAX_CHARS, FEEDBACK_ACTUAL_MIN_CHARS, FEEDBACK_CONTACT_MAX_CHARS,
    FEEDBACK_EXPECTED_MAX_CHARS, FEEDBACK_REDACTION_MARKER, FEEDBACK_WORKAROUND_MAX_CHARS,
    FeedbackCategory, FeedbackDraftContext, FeedbackDraftInput, FeedbackKind,
    FeedbackPreviewSummary, FeedbackReportSubmitResponseV1, FeedbackTriggerSource, LibraryMetadata,
    LiveMixMeterSnapshot, MAX_LOOKBACK_SECS, MAX_SHORT_CLIP_SECS, MAX_TARGET_FPS, MAX_VST3_SLOTS,
    MIN_CONTROL_API_PORT, MIN_CS2_GSI_PORT, MIN_LONG_CLIP_SECS, MIN_LOOKBACK_SECS,
    MIN_SHORT_CLIP_SECS, MicChannelMode, MicDspPreset, MicInputMode, MixerChannelId,
    NoiseSuppressionMode, NotificationPosition, OutputResolution, PreviewImage, QualityPreset,
    ReleaseSummaryEntry, RemixMasterSettings, RemixMixConfig, RemixMuteRegion, RemixNormalizeMode,
    RemixTrackGain, RemoteControlStatus, RunningAudioApp, SharedGpuTextureFrame,
    SmartBitrateQuality, SourceConfidence, StorageRetentionSnapshot, SubmixBus, TelemetryLevel,
    ToastAction, ToastMessage, ToastTone, TrackWaveformData, UiThemePreset, UiWakeFn, UpdateTrack,
    UpdaterPhase, UpdaterStatusSnapshot, VideoCodec, Vst3PluginInfo, Vst3SlotConfig, Vst3SlotState,
    compute_remix_normalize_gain, compute_storage_retention_snapshot, default_flat_eq_bands,
    detect_game_from_executable, detect_game_from_text, discord_hard_cap_bytes,
    find_bookmarks_sidecar_path, format_mm_ss, organize_clips_directory_if_needed,
    parse_hotkey_spec, parse_ptt_key_vk, remove_clip_sidecars, run_storage_retention,
    unique_derived_clip_path, unique_derived_path_with_ext, validate_feedback_draft,
};
use serde::Deserialize;

/// Callback invoked by the UI to open a clip or folder in Windows Explorer / default player.
pub type ShellOpenFn = Arc<dyn Fn(&Path) + Send + Sync>;
/// Callback invoked by the UI to open Windows Explorer highlighting a specific file (e.g. `.zip`).
pub type RevealInExplorerFn = Arc<dyn Fn(&Path) + Send + Sync>;
/// Callback invoked by the UI to trigger a manual save stamped with the current QPC clock.
pub type ManualSaveFn = Arc<dyn Fn(&EngineHandle) + Send + Sync>;
/// Callback returning `(playback_devices, microphone_devices)` from Windows WASAPI.
pub type ListAudioDevicesFn =
    Arc<dyn Fn() -> (Vec<AudioDeviceInfo>, Vec<AudioDeviceInfo>) + Send + Sync>;
/// Callback returning running audio-session and visible desktop apps for Custom App Assignment.
pub type ListRunningAudioAppsFn = Arc<dyn Fn() -> Vec<RunningAudioApp> + Send + Sync>;
/// Callback enumerating monitors & open windows with live preview thumbnails.
pub type ListCaptureSourcesFn = Arc<dyn Fn() -> Vec<CaptureSourcePreview> + Send + Sync>;
/// Fast callback listing connected monitors `(index, device_name, width, height, is_primary)`.
pub type ListMonitorsFn = Arc<dyn Fn() -> Vec<(usize, String, u32, u32, bool)> + Send + Sync>;
/// Callback extracting a video frame thumbnail for a saved MP4 clip.
pub type LoadVideoThumbFn = Arc<dyn Fn(&Path) -> Option<PreviewImage> + Send + Sync>;
/// Callback opening an in-app native Windows video & audio preview player for an MP4 clip.
pub type OpenClipPlayerFn = Arc<
    dyn Fn(&Path, Option<UiWakeFn>) -> Result<Box<dyn ClipPlayerSession>, String> + Send + Sync,
>;
/// Callback reading total duration (seconds) from a saved MP4 clip for the lossless trimmer.
pub type ProbeDurationFn = Arc<dyn Fn(&Path) -> Result<f64, String> + Send + Sync>;
/// Callback losslessly trimming `(src, dst, start_secs, end_secs)` -> `(actual_start_secs, duration_secs, bytes)`.
pub type TrimClipFn =
    Arc<dyn Fn(&Path, &Path, f64, f64) -> Result<(f64, f64, u64), String> + Send + Sync>;
/// Callback probing all audio tracks + optional `.audio.json` manifest of a saved MP4 clip.
pub type ProbeClipAudioFn = Arc<dyn Fn(&Path) -> Result<ClipRemixProbe, String> + Send + Sync>;
/// Callback scanning normalized per-track peak & RMS waveform envelopes for the Audio Studio.
pub type ScanClipWaveformsFn =
    Arc<dyn Fn(&Path, usize) -> Result<ClipAudioWaveforms, String> + Send + Sync>;
/// Callback non-destructively exporting a remixed MP4 or WAV copy (pure-Rust AAC/PCM).
pub type ExportClipRemixFn =
    Arc<dyn Fn(ClipRemixRequest) -> Result<ClipRemixSummary, String> + Send + Sync>;

/// Parameters for 1-click "Copy for Discord" (`< 10/25/50/100 MB` + Windows `CF_HDROP` clipboard).
#[derive(Clone, Debug)]
pub struct DiscordShareRequest {
    pub clip_path: PathBuf,
    /// Optional trim range `(start_secs, end_secs)` when invoked from the Inline Trimmer.
    pub range_secs: Option<(f64, f64)>,
    /// Target file size cap in MB (e.g. `10`, `25`, `50`, `100`).
    pub max_mb: u32,
    /// Keep original HEVC/AV1 codec when already under cap instead of transcoding to H.264.
    pub keep_original_codec: bool,
    /// Optional multi-track audio remix configuration applied to the exported Discord copy.
    pub remix_config: Option<RemixMixConfig>,
    /// Whether the user acknowledged omitted uncategorized desktop apps for `remix_config`.
    pub remix_uncategorized_ack: bool,
}

/// Result of a completed "Copy for Discord" fast-path or hardware-shrink operation.
#[derive(Clone, Debug)]
pub struct DiscordShareResult {
    pub output_path: PathBuf,
    pub output_bytes: u64,
    pub max_mb: u32,
    pub summary: String,
    pub fast_path: bool,
}

/// Callback preparing a Discord-ready MP4 under `req.max_mb` and placing it onto `CF_HDROP`.
pub type CopyForDiscordFn = Arc<
    dyn Fn(
            DiscordShareRequest,
            Arc<AtomicU32>,
            Arc<AtomicBool>,
        ) -> Result<DiscordShareResult, String>
        + Send
        + Sync,
>;
/// Callback applying or removing `WDA_EXCLUDEFROMCAPTURE` on the native HUD & toast HWNDs.
pub type SetCaptureExcludedFn = Arc<dyn Fn(bool) + Send + Sync>;
/// Callback displaying the lightweight native Win32 Minimal Overlay HUD (`Alt+X`).
pub type ShowOverlayFn = Arc<dyn Fn() + Send + Sync>;
/// Callback displaying a self-dismissing (5s) floating Win32 pop-up notification.
pub type ShowToastFn = Arc<dyn Fn(ToastMessage) + Send + Sync>;
/// Callback syncing notification visibility, placement, and capture exclusion synchronously.
pub type SyncToastSettingsFn =
    Arc<dyn Fn(bool, NotificationPosition, Option<i32>, Option<i32>, bool) + Send + Sync>;
/// Callback exporting a privacy-safe `.zip` diagnostics bundle for beta testers.
pub type ExportDiagnosticsFn = Arc<dyn Fn() -> Result<PathBuf, String> + Send + Sync>;
/// Callback building a concise clipboard-ready diagnostics summary string.
pub type BuildDiagnosticsSummaryFn = Arc<dyn Fn() -> String + Send + Sync>;
/// Callback reading the recent redacted tail of `replay.log` for the in-app viewer.
pub type ReadLogTailFn = Arc<dyn Fn() -> String + Send + Sync>;
/// Callback dispatching a companion action over `wisp-ipc` (or spawning the extension).
pub type LaunchCompanionFn =
    Arc<dyn Fn(String, wisp_ipc::CompanionAction, Option<PathBuf>, Option<u64>) + Send + Sync>;
/// Callback opening an `https://` URL in the user's default system browser (zero WebView).
pub type OpenUrlFn = Arc<dyn Fn(&str) + Send + Sync>;

/// Callback triggering a daemon-side update check (optionally specifying a track override).
pub type CheckUpdatesFn = Arc<dyn Fn(Option<UpdateTrack>) + Send + Sync>;
/// Callback initiating verified in-app download + SHA-256 verification + installer/portable launch.
pub type StartUpdateDownloadFn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;
/// Callback cancelling an active in-app update download.
pub type CancelUpdateDownloadFn = Arc<dyn Fn() + Send + Sync>;
/// Callback scanning installed Windows `.vst3` plugins inside an isolated worker process.
pub type ScanVst3PluginsFn =
    Arc<dyn Fn(&[PathBuf]) -> Result<Vec<Vst3PluginInfo>, String> + Send + Sync>;
/// Callback generating a cryptographically random hex token for the localhost Control API.
pub type GenerateControlTokenFn = Arc<dyn Fn() -> Result<String, String> + Send + Sync>;
/// Callback returning the opt-in Wisp Account & Closed Beta companion add-on snapshot.
pub type AccountSnapshotFn = Arc<dyn Fn() -> AccountAddonSnapshot + Send + Sync>;
/// Callback starting opt-in RFC 8252 browser sign-in (`app.wispreplay.com/auth/desktop`).
pub type AccountActionFn = Arc<dyn Fn() + Send + Sync>;
/// Callback triggering verified download + silent install of the Closed Beta analytics add-on.
pub type InstallBetaAddonFn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;
/// Callback building an inspectable `wisp-scrub-v1` JSON preview for the bug report dialog (zero network).
pub type BuildFeedbackPreviewFn =
    Arc<dyn Fn(FeedbackDraftInput) -> FeedbackPreviewSummary + Send + Sync>;
/// Callback submitting one explicit manual bug report to `POST /v1/feedback`.
pub type SubmitFeedbackFn =
    Arc<dyn Fn(FeedbackDraftInput) -> Result<FeedbackReportSubmitResponseV1, String> + Send + Sync>;
/// Passive startup check for an undismissed recent `crash.log` (never auto-sends).
pub type CheckCrashPromptFn = Arc<dyn Fn() -> Option<FeedbackDraftContext> + Send + Sync>;
/// Persists dismissal of a passive `crash.log` prompt so it does not reappear.
pub type DismissCrashPromptFn = Arc<dyn Fn() + Send + Sync>;

/// Exact title of the standalone Settings & Clips desktop app window (used for single-window focus).
pub const APP_WINDOW_TITLE: &str = "Wisp";

/// Bundle of host OS callbacks passed into [`run_control_ui`] so `replay-ui` remains decoupled
/// from raw Win32/COM/WASAPI crates.
pub struct UiCallbacks {
    pub on_manual_save: ManualSaveFn,
    pub on_short_save: ManualSaveFn,
    pub on_screenshot: ManualSaveFn,
    pub on_bookmark: ManualSaveFn,
    pub on_shell_open: ShellOpenFn,
    pub on_reveal_in_explorer: RevealInExplorerFn,
    pub on_open_url: OpenUrlFn,
    pub on_list_audio_devices: ListAudioDevicesFn,
    pub on_list_running_audio_apps: ListRunningAudioAppsFn,
    pub on_list_capture_sources: ListCaptureSourcesFn,
    pub on_list_monitors: ListMonitorsFn,
    pub on_load_video_thumb: LoadVideoThumbFn,
    pub on_open_clip_player: OpenClipPlayerFn,
    pub on_probe_duration: ProbeDurationFn,
    pub on_trim_clip: TrimClipFn,
    pub on_probe_clip_audio: ProbeClipAudioFn,
    pub on_scan_clip_waveforms: ScanClipWaveformsFn,
    pub on_export_clip_remix: ExportClipRemixFn,
    pub on_export_clip_wav: ExportClipRemixFn,
    pub on_copy_for_discord: CopyForDiscordFn,
    pub on_set_capture_excluded: SetCaptureExcludedFn,
    pub on_show_overlay: ShowOverlayFn,
    pub on_show_toast: ShowToastFn,
    pub on_sync_toast_settings: SyncToastSettingsFn,
    pub on_export_diagnostics: ExportDiagnosticsFn,
    pub on_build_diagnostics_summary: BuildDiagnosticsSummaryFn,
    pub on_read_log_tail: ReadLogTailFn,
    pub on_launch_companion: LaunchCompanionFn,
    pub on_check_updates: CheckUpdatesFn,
    pub on_start_update_download: StartUpdateDownloadFn,
    pub on_cancel_update_download: CancelUpdateDownloadFn,
    pub on_scan_vst3_plugins: ScanVst3PluginsFn,
    pub on_generate_control_token: GenerateControlTokenFn,
    pub on_account_snapshot: AccountSnapshotFn,
    pub on_account_sign_in: AccountActionFn,
    pub on_account_cancel_sign_in: AccountActionFn,
    pub on_account_refresh: AccountActionFn,
    pub on_account_sign_out: AccountActionFn,
    pub on_install_beta_addon: InstallBetaAddonFn,
    pub on_build_feedback_preview: BuildFeedbackPreviewFn,
    pub on_submit_feedback: SubmitFeedbackFn,
    pub on_check_crash_prompt: CheckCrashPromptFn,
    pub on_dismiss_crash_prompt: DismissCrashPromptFn,
    pub log_file_path: PathBuf,
    /// Shared hint controlling the IPC bridge polling period (ms) so idle/minimized UI stays near 0% CPU.
    pub ipc_poll_interval_ms: Option<Arc<AtomicU32>>,
}

// ── Desktop App Window Dimensions ────────────────────────────────────────────────────────────
const APP_W: f32 = 1280.0;
const APP_H: f32 = 800.0;

#[derive(Clone, Copy)]
enum SegmentTone {
    Indigo,
    Emerald,
    Crimson,
    Amber,
}

impl SegmentTone {
    const fn colors(self) -> (Color32, Color32, Color32) {
        match self {
            Self::Indigo => (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE),
            Self::Emerald => (EMERALD_BG, EMERALD_BORDER, EMERALD),
            Self::Crimson => (CRIMSON_BG, CRIMSON_BORDER, CRIMSON),
            Self::Amber => (AMBER_BG, AMBER_BORDER, AMBER),
        }
    }
}

/// Initial destination when launching or focusing the standalone App Window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum InitialTab {
    #[default]
    Home,
    Library,
    Extensions,
    Quality,
    Audio,
    Hotkeys,
    Games,
    AutoClips,
    Storage,
    AppSettings,
    Diagnostics,
    Feedback,
}

impl InitialTab {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "home" => Self::Home,
            "library" | "clips" | "screenshots" => Self::Library,
            "extensions" | "companions" => Self::Extensions,
            "quality" | "video" => Self::Quality,
            "audio" => Self::Audio,
            "hotkeys" | "capture-hotkeys" | "keybinds" => Self::Hotkeys,
            "games" => Self::Games,
            "auto-clips" | "autoclips" => Self::AutoClips,
            "storage" => Self::Storage,
            "app" | "general" => Self::AppSettings,
            "diagnostics" | "logs" => Self::Diagnostics,
            "feedback" | "bug" | "report" => Self::Feedback,
            _ => Self::Quality,
        }
    }
}

/// Launch the standalone resizable App Window (`Home`, `Library`, `Settings`) on demand
/// using our native Direct3D 11 `egui` renderer (zero OpenGL / zero `nvoglv64.dll`).
/// Closing this window exits the UI child process cleanly so Windows immediately reclaims 100%
/// of UI / thumbnail memory while the background recorder continues uninterrupted.
pub fn run_control_ui(
    handle: EngineHandle,
    callbacks: UiCallbacks,
    initial_tab: InitialTab,
    requested_tab_slot: Arc<Mutex<Option<String>>>,
) -> Result<(), UiHostError> {
    let icon = build_app_icon_data();
    let cfg = WindowConfig {
        title: APP_WINDOW_TITLE.to_string(),
        width: f64::from(APP_W),
        height: f64::from(APP_H),
        min_width: 920.0,
        min_height: 580.0,
        icon_rgba: icon.rgba,
        icon_width: icon.width,
        icon_height: icon.height,
    };

    run_d3d11_window(cfg, move |egui_ctx, wake_fn| {
        apply_obsidian_theme_preset(egui_ctx, handle.config().ui_theme);
        handle.set_ui_wake(Arc::clone(&wake_fn));
        ControlApp::new(handle, callbacks, initial_tab, requested_tab_slot, wake_fn)
    })
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum MainTab {
    Home,
    Library,
    Settings,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SettingsTab {
    // Companion Extensions (wisp-ipc)
    Extensions,
    // Recording
    Quality,
    Audio,
    Keybinds,
    Games,
    AutoClips,
    // Storage
    Storage,
    // App
    AppSettings,
    Diagnostics,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum SourceSubTab {
    Applications,
    Screens,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum MediaSubTab {
    Clips,
    Screenshots,
    CloudTbd,
    EditorTbd,
    MontagesTbd,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum LibraryFilter {
    All,
    Today,
    ThisWeek,
    Favourites,
    Edited,
    Game(String),
    Folder(String),
}

impl LibraryFilter {
    fn label(&self, meta: &LibraryMetadata) -> String {
        match self {
            Self::All => "ALL CLIPS".to_string(),
            Self::Today => "TODAY".to_string(),
            Self::ThisWeek => "THIS WEEK".to_string(),
            Self::Favourites => "FAVOURITES".to_string(),
            Self::Edited => "EDITED".to_string(),
            Self::Game(name) => name.clone(),
            Self::Folder(id) => meta
                .folders
                .iter()
                .find(|f| f.id == *id)
                .map_or_else(|| "FOLDER".to_string(), |f| f.name.to_uppercase()),
        }
    }

    #[cfg(test)]
    fn matches(&self, clip: &ClipEntry, now: SystemTime, meta: &LibraryMetadata) -> bool {
        match self {
            Self::All => true,
            Self::Today => {
                now.duration_since(clip.modified).unwrap_or_default()
                    <= Duration::from_secs(24 * 3600)
            }
            Self::ThisWeek => {
                now.duration_since(clip.modified).unwrap_or_default()
                    <= Duration::from_secs(7 * 24 * 3600)
            }
            Self::Favourites => meta.is_favourite(&clip.name),
            Self::Edited => is_edited_clip_name(&clip.name),
            Self::Game(name) => meta
                .clip_meta(&clip.name)
                .and_then(|m| m.game.as_deref())
                .is_some_and(|game| game.eq_ignore_ascii_case(name)),
            Self::Folder(id) => meta.clip_in_folder(id, &clip.name),
        }
    }
}

fn is_edited_clip_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("_trim") || lower.contains("_edit")
}

#[derive(Clone, Debug)]
struct ClipEntry {
    path: PathBuf,
    name: String,
    size_mb: f64,
    modified: SystemTime,
    bookmarks: Vec<ClipBookmark>,
}

#[derive(Clone, Debug)]
struct ScreenshotEntry {
    path: PathBuf,
    name: String,
    size_kb: f64,
    modified: SystemTime,
}

struct LoadedSourceCard {
    meta: CaptureSourcePreview,
    texture: Option<TextureHandle>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ClipLibraryCacheKey {
    pub(crate) clips_rev: u64,
    pub(crate) clips_fp: ClipsFingerprint,
    pub(crate) library_meta_rev: u64,
    pub(crate) library_meta_fp: LibraryMetaFingerprint,
    pub(crate) filter: LibraryFilter,
    pub(crate) group_by_match: bool,
}

pub(crate) struct CachedClipLibraryView {
    pub(crate) key: ClipLibraryCacheKey,
    pub(crate) built_at: SystemTime,
    /// Earliest timestamp when a time-window filter (`Today` / `ThisWeek`) could drop a clip.
    pub(crate) expires_at: Option<SystemTime>,
    pub(crate) visible_clips: Vec<ClipEntry>,
    pub(crate) visible_index_by_path: HashMap<PathBuf, usize>,
    pub(crate) clip_groups: Vec<ClipGroup>,
}

impl CachedClipLibraryView {
    fn is_valid(&self, key: &ClipLibraryCacheKey, now: SystemTime) -> bool {
        if self.key != *key {
            return false;
        }
        if matches!(
            self.key.filter,
            LibraryFilter::Today | LibraryFilter::ThisWeek
        ) {
            if now < self.built_at {
                return false;
            }
            if let Some(exp) = self.expires_at
                && now >= exp
            {
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LibrarySidebarCacheKey {
    clips_rev: u64,
    clips_fp: ClipsFingerprint,
    library_meta_rev: u64,
    library_meta_fp: LibraryMetaFingerprint,
}

struct CachedLibrarySidebarStats {
    key: LibrarySidebarCacheKey,
    built_at: SystemTime,
    expires_at: Option<SystemTime>,
    all_n: usize,
    today_n: usize,
    week_n: usize,
    fav_n: usize,
    edited_n: usize,
    detected_games: Vec<(String, usize)>,
    folder_counts: Vec<(String, String, usize)>,
}

impl CachedLibrarySidebarStats {
    fn is_valid(&self, key: &LibrarySidebarCacheKey, now: SystemTime) -> bool {
        if self.key != *key || now < self.built_at {
            return false;
        }
        if let Some(exp) = self.expires_at
            && now >= exp
        {
            return false;
        }
        true
    }
}

fn earliest_window_expiry(
    current: Option<SystemTime>,
    modified: SystemTime,
    window: Duration,
) -> Option<SystemTime> {
    let exp = modified
        .checked_add(window)
        .and_then(|t| t.checked_add(Duration::from_nanos(1)));
    match (current, exp) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (None, b) => b,
        (a, None) => a,
    }
}

struct ActiveClipPreview {
    path: PathBuf,
    name: String,
    bookmarks: TrackedBookmarks,
    timeline_markers_cache: CachedTimelineMarkers,
    session: Box<dyn ClipPlayerSession>,
    texture: Option<TextureHandle>,
    shared_gpu_enabled: bool,
    shared_gpu_frame: Option<SharedGpuTextureFrame>,
    last_frame_seq: u64,
    /// Exact video PTS (seconds) of the GPU frame currently held in `texture`, so synced COPE
    /// playback stays 100% locked to the visible video frame across all speeds (`0.25x..2x`).
    displayed_pts_secs: f64,
    /// Active mouse drag-scrub PTS (seconds) while dragging the COPE velocity curve so the
    /// curve tracks the cursor smoothly at 60+ FPS while video frames lockstep underneath.
    scrub_pts_secs: Option<f64>,
}

impl ActiveClipPreview {
    fn new(
        path: PathBuf,
        name: String,
        bookmarks: Vec<ClipBookmark>,
        session: Box<dyn ClipPlayerSession>,
    ) -> Self {
        Self {
            path,
            name,
            bookmarks: TrackedBookmarks::new(bookmarks),
            timeline_markers_cache: CachedTimelineMarkers::default(),
            session,
            texture: None,
            shared_gpu_enabled: true,
            shared_gpu_frame: None,
            last_frame_seq: 0,
            displayed_pts_secs: 0.0,
            scrub_pts_secs: None,
        }
    }

    pub(crate) fn bookmarks(&self) -> &[ClipBookmark] {
        self.bookmarks.as_slice()
    }

    pub(crate) fn set_bookmarks(&mut self, bookmarks: Vec<ClipBookmark>) {
        self.bookmarks.replace(bookmarks);
    }

    #[allow(dead_code)]
    pub(crate) fn mutate_bookmarks<R>(&mut self, f: impl FnOnce(&mut Vec<ClipBookmark>) -> R) -> R {
        self.bookmarks.mutate(f)
    }

    pub(crate) fn timeline_markers(&mut self, dur: f32) -> &[CachedTimelineMarker] {
        self.timeline_markers_cache.get_or_build(
            &self.path,
            self.bookmarks.as_slice(),
            self.bookmarks.rev(),
            dur,
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TrimDragTarget {
    Start,
    End,
    Playhead,
}

#[derive(Clone, Debug)]
struct TrimModalState {
    path: PathBuf,
    duration_secs: f32,
    start_secs: f32,
    end_secs: f32,
    active_drag: Option<TrimDragTarget>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum BulkDeleteTarget {
    Selected,
    Group { key: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ClipCardAction {
    None,
    Play,
    ExternalPlay,
    Trim,
    CopyForDiscord,
    CancelDiscordShare,
    ToggleFavourite,
    ToggleSelect,
    AssignFolder(Option<String>),
    Folder,
    RequestDelete,
    ConfirmDelete,
    CancelDelete,
}

/// Hard LRU cap on GPU-resident clip & screenshot thumbnail textures (`48 × 320×180×4 B ≈ 11 MB`).
const MAX_CACHED_THUMBS: usize = 48;
/// Cap concurrent queued thumbnail decodes so rapid gallery scrolling never backlogs off-screen work.
const MAX_PENDING_THUMBS: usize = 12;

struct ActiveDiscordShare {
    clip_path: PathBuf,
    clip_name: String,
    max_mb: u32,
    progress_pct: Arc<AtomicU32>,
    cancel_flag: Arc<AtomicBool>,
    rx: Receiver<Result<DiscordShareResult, String>>,
}

/// Target payload for the per-clip "Copy for Discord" size-cap modal.
enum DiscordShareModalTarget {
    /// Standard full-clip or trimmed `[IN..OUT]` range copy/shrink.
    Clip {
        clip_path: PathBuf,
        clip_name: String,
        file_size_bytes: Option<u64>,
        range_secs: Option<(f64, f64)>,
        remix_config: Option<RemixMixConfig>,
        remix_uncategorized_ack: bool,
    },
}

struct DiscordShareModalState {
    target: DiscordShareModalTarget,
    max_mb: u32,
    keep_original_codec: bool,
}

struct ActiveRemixExport {
    clip_name: String,
    rx: Receiver<Result<ClipRemixSummary, String>>,
}

/// Scrub raw paths (cross-drive, UNC, `%USERPROFILE%`) and secrets/tokens before displaying
/// diagnostic error messages, file labels, or VST3 failure reasons in the UI.
fn sanitize_ui_diagnostic_text(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0_usize;
    let is_stop = |b: u8| {
        b.is_ascii_whitespace()
            || matches!(
                b,
                b'"' | b'\'' | b',' | b';' | b')' | b']' | b'}' | b'>' | b'<'
            )
    };
    let is_boundary = |idx: usize| -> bool {
        idx == 0
            || bytes[idx - 1].is_ascii_whitespace()
            || matches!(
                bytes[idx - 1],
                b'"' | b'\'' | b'(' | b'[' | b'{' | b':' | b'=' | b',' | b';'
            )
    };
    while i < bytes.len() {
        if is_boundary(i)
            && ((i + 7 <= bytes.len()
                && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
                && bytes[i + 6] == b' ')
                || (i + 6 <= bytes.len()
                    && bytes[i..i + 5].eq_ignore_ascii_case(b"basic")
                    && bytes[i + 5] == b' '))
        {
            let sp = raw[i..].find(' ').unwrap_or(0) + i + 1;
            let mut end = sp;
            while end < bytes.len() && !is_stop(bytes[end]) {
                end += 1;
            }
            out.push_str(&raw[i..sp]);
            out.push_str("[REDACTED]");
            i = end;
            continue;
        }
        if bytes[i..].starts_with(b"wisp_at_") || bytes[i..].starts_with(b"wisp_rt_") {
            let mut end = i + 8;
            while end < bytes.len() && !is_stop(bytes[end]) {
                end += 1;
            }
            out.push_str("[REDACTED_TOKEN]");
            i = end;
            continue;
        }
        if is_boundary(i)
            && ((i + 3 <= bytes.len()
                && bytes[i].is_ascii_alphabetic()
                && bytes[i + 1] == b':'
                && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/'))
                || (i + 3 <= bytes.len()
                    && bytes[i] == b'\\'
                    && bytes[i + 1] == b'\\'
                    && !is_stop(bytes[i + 2])))
        {
            let mut end = i + 2;
            while end < bytes.len() && !is_stop(bytes[end]) {
                end += 1;
            }
            let base = raw[i..end]
                .rsplit(['\\', '/'])
                .find(|s| !s.is_empty())
                .unwrap_or("path");
            out.push_str("[path]/");
            out.push_str(base);
            i = end;
            continue;
        }
        let ch = raw[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    let trimmed = out.trim();
    if trimmed.chars().count() <= 320 {
        trimmed.to_string()
    } else {
        let mut capped: String = trimmed.chars().take(320).collect();
        capped.push_str("...");
        capped
    }
}

/// Format a local filesystem path for UI diagnostics display using only its basename so Windows
/// usernames and full directory trees are never exposed on-screen (e.g. in streams/screenshots).
fn ui_display_path_basename(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| "file".to_string())
}

/// Non-blocking single-flight background task slot used by UI diagnostics actions (ZIP export,
/// system summary collection, and bounded log-tail reads) so slow registry/DXGI/disk calls never
/// stall the `egui` UI thread.
///
/// Tracks an atomic cancellation guard that flips on [`Drop`] so detached worker threads
/// deterministically suppress late `wake()` (`egui::Context::request_repaint`) calls after UI
/// teardown.
struct SingleFlightJob<T> {
    busy: bool,
    rx: Option<Receiver<T>>,
    cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl<T> Drop for SingleFlightJob<T> {
    fn drop(&mut self) {
        if let Some(flag) = self.cancel.take() {
            flag.store(true, std::sync::atomic::Ordering::Release);
        }
        self.rx = None;
        self.busy = false;
    }
}

impl<T: Send + 'static> SingleFlightJob<T> {
    const fn new() -> Self {
        Self {
            busy: false,
            rx: None,
            cancel: None,
        }
    }

    const fn is_busy(&self) -> bool {
        self.busy
    }

    fn trigger(
        &mut self,
        thread_name: &str,
        work: impl FnOnce() -> T + Send + 'static,
        wake: impl FnOnce() + Send + 'static,
    ) -> Result<bool, String> {
        if self.busy {
            return Ok(false);
        }
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                if cancel_bg.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                let res = work();
                if cancel_bg.load(std::sync::atomic::Ordering::Acquire) {
                    return;
                }
                if tx.send(res).is_ok() && !cancel_bg.load(std::sync::atomic::Ordering::Acquire) {
                    wake();
                }
            })
            .map_err(|e| format!("spawn {thread_name}: {e}"))?;
        self.busy = true;
        self.rx = Some(rx);
        self.cancel = Some(cancel);
        Ok(true)
    }

    fn poll(&mut self) -> Option<Result<T, ()>> {
        let rx = self.rx.as_ref()?;
        match rx.try_recv() {
            Ok(val) => {
                self.busy = false;
                self.rx = None;
                self.cancel = None;
                Some(Ok(val))
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.busy = false;
                self.rx = None;
                self.cancel = None;
                Some(Err(()))
            }
        }
    }
}

const STORAGE_RETENTION_CACHE_TTL: Duration = Duration::from_secs(30);

struct CachedStorageRetention {
    clips_dir: PathBuf,
    library_meta_rev: u64,
    retention_max_gb: u32,
    retention_max_days: u32,
    computed_at: Instant,
    snapshot: StorageRetentionSnapshot,
}

/// Returns `true` only when `current` transitions to an unseen path that is not already loaded,
/// preventing an infinite per-frame `refresh_clips()` loop after deleting the latest clip or
/// screenshot.
pub(crate) fn should_refresh_for_new_media_path(
    last_seen: &mut Option<PathBuf>,
    current: Option<&Path>,
    already_loaded: impl FnOnce() -> bool,
) -> bool {
    let Some(path) = current else {
        *last_seen = None;
        return false;
    };
    if last_seen.as_deref() == Some(path) {
        return false;
    }
    *last_seen = Some(path.to_path_buf());
    !already_loaded()
}

/// Returns `true` once when `AccountAddonState::Installed { version }` transitions to a newly
/// installed version, avoiding per-frame extension directory scans while remaining installed.
pub(crate) fn should_force_extension_rescan(
    last_seen_version: &mut Option<String>,
    current_installed_version: Option<&str>,
) -> bool {
    match current_installed_version {
        Some(ver) => {
            if last_seen_version.as_deref() != Some(ver) {
                *last_seen_version = Some(ver.to_string());
                true
            } else {
                false
            }
        }
        None => {
            *last_seen_version = None;
            false
        }
    }
}

struct ClipsDirMigrationOutcome {
    clips_dir: PathBuf,
    report: std::io::Result<ClipsLayoutMigrationReport>,
}

/// Non-blocking single-flight background `.wisp/` migration coordinator so opening the app window
/// or switching clips folders never stalls the UI thread on legacy clip libraries.
///
/// Deduplicates requests for the same directory while in-flight, queues at most one pending
/// folder switch, and suppresses late wakeups after UI teardown via [`SingleFlightJob`].
struct ClipsDirMigrationWorker {
    job: SingleFlightJob<ClipsDirMigrationOutcome>,
    in_flight_dir: Option<PathBuf>,
    pending_dir: Option<PathBuf>,
    completed_dirs: HashSet<PathBuf>,
}

impl ClipsDirMigrationWorker {
    fn new() -> Self {
        Self {
            job: SingleFlightJob::new(),
            in_flight_dir: None,
            pending_dir: None,
            completed_dirs: HashSet::new(),
        }
    }

    fn request(&mut self, clips_dir: PathBuf, wake: UiWakeFn) -> bool {
        self.request_with_runner(clips_dir, wake, |dir| {
            organize_clips_directory_if_needed(&dir)
        })
    }

    fn request_with_runner<F>(&mut self, clips_dir: PathBuf, wake: UiWakeFn, runner: F) -> bool
    where
        F: FnOnce(PathBuf) -> std::io::Result<ClipsLayoutMigrationReport> + Send + 'static,
    {
        if self.completed_dirs.contains(&clips_dir) {
            return false;
        }
        if self.in_flight_dir.as_ref() == Some(&clips_dir) {
            self.pending_dir = None;
            return false;
        }
        if self.job.is_busy() {
            self.pending_dir = Some(clips_dir);
            return false;
        }
        let dir_for_worker = clips_dir.clone();
        match self.job.trigger(
            "wisp-clips-migrate",
            move || {
                let report = runner(dir_for_worker.clone());
                ClipsDirMigrationOutcome {
                    clips_dir: dir_for_worker,
                    report,
                }
            },
            move || {
                (wake)();
            },
        ) {
            Ok(true) => {
                self.in_flight_dir = Some(clips_dir);
                true
            }
            Ok(false) | Err(_) => false,
        }
    }

    fn poll(&mut self, wake: UiWakeFn) -> Option<ClipsDirMigrationOutcome> {
        let polled = self.job.poll()?;
        self.in_flight_dir = None;
        let outcome = match polled {
            Ok(outcome) => {
                if let Ok(report) = outcome.report
                    && report.skipped_conflicts == 0
                    && report.failed_ops == 0
                {
                    self.completed_dirs.insert(outcome.clips_dir.clone());
                }
                Some(outcome)
            }
            Err(()) => None,
        };
        if let Some(next_dir) = self.pending_dir.take() {
            self.request(next_dir, wake);
        }
        outcome
    }
}

struct ControlApp {
    handle: EngineHandle,
    callbacks: UiCallbacks,
    requested_tab_slot: Arc<Mutex<Option<String>>>,
    main_tab: MainTab,
    settings_tab: SettingsTab,
    source_sub_tab: SourceSubTab,
    media_sub_tab: MediaSubTab,
    library_filter: LibraryFilter,
    show_source_picker: bool,
    mic_monitor_on: bool,
    draft: AppConfig,
    manual_window_filter: String,
    monitors: Vec<(usize, String, u32, u32, bool)>,
    playback_devices: Vec<AudioDeviceInfo>,
    mic_devices: Vec<AudioDeviceInfo>,
    // Async capture source previews (Discord-style, loaded only when PICK WINDOW / SOURCE is opened)
    source_cards: Vec<LoadedSourceCard>,
    sources_loading: bool,
    source_rx: Option<Receiver<Vec<CaptureSourcePreview>>>,
    // Async MP4 clip & PNG screenshot thumbnails + inline delete confirmation & lossless trimmer
    clips: TrackedClips,
    clip_library_cache: Option<Arc<CachedClipLibraryView>>,
    library_sidebar_cache: Option<Arc<CachedLibrarySidebarStats>>,
    /// Measured exact clip card row stride `(card_w_tenths, has_folders, ppp_hundredths, stride_px)`.
    measured_clip_row_stride: Option<(u32, bool, u32, f32)>,
    /// Measured exact match-group header stride `(avail_w_tenths, compact_rail, ppp_hundredths, stride_px)`.
    measured_group_header_stride: Option<(u32, bool, u32, f32)>,
    /// Measured exact screenshot card row stride `(card_w_tenths, ppp_hundredths, stride_px)`.
    measured_shot_row_stride: Option<(u32, u32, f32)>,
    screenshots: Vec<ScreenshotEntry>,
    last_clips_scan_dir: Option<PathBuf>,
    last_seen_saved_clip: Option<PathBuf>,
    last_seen_screenshot: Option<PathBuf>,
    storage_retention_cache: Option<CachedStorageRetention>,
    home_telemetry_cache: Option<CachedHomeTelemetry>,
    clips_migration: ClipsDirMigrationWorker,
    clip_textures: HashMap<PathBuf, Option<TextureHandle>>,
    clip_thumb_last_used: HashMap<PathBuf, u64>,
    thumb_use_clock: u64,
    clip_thumb_pending: HashSet<PathBuf>,
    thumb_req_tx: Sender<PathBuf>,
    thumb_res_rx: Receiver<(PathBuf, Option<PreviewImage>)>,
    confirm_delete_clip: Option<PathBuf>,
    trim_modal: Option<TrimModalState>,
    /// Cached multi-track audio probes for opened clips (`P3-03` Post-Save Remixer).
    clip_audio_probe_cache: HashMap<PathBuf, ClipRemixProbe>,
    /// Cached per-track peak & RMS waveform envelopes for opened clips.
    clip_waveform_cache: HashMap<PathBuf, ClipAudioWaveforms>,
    /// Inline Post-Save Audio Studio state for the currently opened multi-track clip.
    remix_panel: Option<RemixPanelState>,
    /// In-flight background pure-Rust AAC remix export job.
    remix_export_job: Option<ActiveRemixExport>,
    /// Most recent completed remix export `(output_path, summary_text)` banner.
    last_remix_export: Option<(PathBuf, String)>,
    // Active in-app native MP4 video & audio preview player (shared by Library preview & Trimmer)
    active_preview: Option<ActiveClipPreview>,
    ui_wake: UiWakeFn,
    // Favourites & custom folders metadata persisted to `<clips_dir>/.wisp/library.toml`
    library_meta: TrackedLibraryMeta,
    /// Non-`None` when `.wisp/library.toml` could not be loaded for the active clips folder;
    /// prevents overwriting an unreadable/locked metadata file with empty defaults.
    library_meta_load_error: Option<String>,
    library_group_by_match: bool,
    collapsed_clip_groups: HashSet<String>,
    selected_clips: HashSet<PathBuf>,
    confirm_delete_bulk: Option<BulkDeleteTarget>,
    adding_folder: bool,
    new_folder_name: String,
    renaming_folder: Option<(String, String)>,
    // Diagnostics log tail cache & non-blocking single-flight background workers
    diag_log_tail: String,
    diag_log_loaded: bool,
    diag_export_job: SingleFlightJob<Result<PathBuf, String>>,
    diag_summary_job: SingleFlightJob<String>,
    diag_log_job: SingleFlightJob<String>,
    last_diag_export: Option<String>,
    /// Theater mode expands the pinned clip player + synced COPE across 100% width (hides right clip rail).
    player_theater_mode: bool,
    /// Cached CS2 auto-detected installation directory (evaluated lazily once to avoid per-frame registry I/O).
    cs2_detected_dir: Option<Option<PathBuf>>,
    /// Editable localhost port buffer for CS2 GSI settings.
    cs2_port_text: String,
    /// Active keybind currently listening for a key combination in Settings -> Keybinds.
    recording_keybind: Option<KeybindSlot>,
    /// Manual shortcut text buffer for the keybind preset/custom popover.
    custom_keybind_edit: Option<(KeybindSlot, String)>,
    /// Most recent non-empty binding per keybind slot so toggling a keybind off/on restores it.
    last_bound_keybinds: HashMap<KeybindSlot, String>,
    /// Currently selected game in Settings -> Auto-clips.
    selected_autoclip_game: AutoClipGame,
    /// In-flight background hardware-accelerated MP4 MALD / Aim Trail burn-in export job.
    /// Most recent completed MALD export `(output_path, summary_text)` for quick reveal/share banner.
    /// In-flight background 1-click "Copy for Discord" fast-path / HW shrink job.
    discord_share_job: Option<ActiveDiscordShare>,
    /// Most recent completed "Copy for Discord" `(output_path, summary_text)` banner.
    last_discord_share: Option<(PathBuf, String)>,
    /// Per-clip "Copy for Discord" size-cap & codec selection modal.
    discord_share_modal: Option<DiscordShareModalState>,
    /// Inline export layer selector bar visibility & user-selected burn-in layers.
    /// Show the synchronized live AIM TRACE sidebar beside the video in Theater Mode.
    /// In-app What's New / Release Notes modal state.
    changelog_modal_open: bool,
    changelog_selected_version: Option<String>,
    /// Disclosure state for inspecting the exact JSON telemetry payload in Settings -> App.
    telemetry_payload_expanded: bool,
    /// Cached official Wisp logo texture (`assets/wisp_logo.png`) for the titlebar brand mark.
    logo_texture: Option<TextureHandle>,
    /// Input draft & live running-app list for Custom App Assignment inside the routing matrix.
    custom_app_exe_input: String,
    custom_app_channel: MixerChannelId,
    running_audio_apps: Vec<RunningAudioApp>,
    running_audio_apps_loaded: bool,
    /// Out-of-process `P3-06` VST3 plugin scan & UI state (strictly on user click).
    vst3_scan_busy: bool,
    vst3_scan_rx: Option<Receiver<Result<Vec<Vst3PluginInfo>, String>>>,
    vst3_discovered: Vec<Vst3PluginInfo>,
    vst3_scan_error: Option<String>,
    vst3_extra_dir_input: String,
    vst3_expanded_slot: Option<usize>,
    /// `P3-06` Localhost Control API UI state.
    control_api_port_text: String,
    control_api_show_token: bool,
    /// Whether the collapsible "Advanced & Streamer Audio" drawer is open.
    advanced_audio_expanded: bool,
    /// Cached `wisp-ipc` v1 companion manifests scanned periodically from `%LOCALAPPDATA%\Wisp\extensions`.
    cached_extensions: Vec<wisp_ipc::DiscoveredExtension>,
    extensions_last_scan: Instant,
    /// Last seen `AccountAddonState::Installed { version }` so extension rescan triggers once per install.
    last_seen_installed_addon_version: Option<String>,
    /// Ensures signed-in users trigger one automatic Closed Beta access check when opening Settings -> Extensions.
    account_auto_refresh_triggered: bool,
    /// Open In-App Bug Report & Feedback modal state (never auto-submitted).
    feedback_modal: Option<FeedbackModalState>,
    /// Deferred launch trigger when opened directly via tray `"Report Bug / Send Feedback..."`.
    pending_open_feedback: Option<FeedbackDraftContext>,
    /// Passive, never-auto-sent banner offered after crashes, encoder init failures, or clip-save errors.
    passive_feedback_banner: Option<PassiveFeedbackBanner>,
    /// Banner keys dismissed during this session.
    dismissed_feedback_banners: HashSet<String>,
    /// Last `EngineStatus::overlay_exclusive_fs_events` count dismissed in the UI.
    dismissed_overlay_fse_event_count: u64,
}

/// Poll an active background worker slot (`discord_share_job`, `cope_export_job`, or
/// `remix_export_job`), returning `Some(Ok/Err)` when finished or when the worker
/// panicked/disconnected. Callers clear `job_slot` once a result is returned.
fn take_completed_worker_result<J, T>(
    job_slot: &mut Option<J>,
    rx_fn: impl FnOnce(&J) -> &mpsc::Receiver<Result<T, String>>,
    disconnected_msg: &str,
) -> Option<Result<T, String>> {
    let recv = job_slot.as_ref().map(|j| rx_fn(j).try_recv())?;
    match recv {
        Err(mpsc::TryRecvError::Empty) => None,
        Ok(res) => Some(res),
        Err(mpsc::TryRecvError::Disconnected) => Some(Err(disconnected_msg.to_string())),
    }
}

impl ControlApp {
    fn new(
        handle: EngineHandle,
        callbacks: UiCallbacks,
        initial_tab: InitialTab,
        requested_tab_slot: Arc<Mutex<Option<String>>>,
        ui_wake: UiWakeFn,
    ) -> Self {
        let draft = handle.config();
        let cs2_port_text = draft.cs2_auto_clip.port.to_string();
        let selected_autoclip_game = AutoClipGame::default_for_config(&draft);
        let control_api_port_text = draft.remote_control.port.to_string();
        let advanced_audio_expanded =
            draft.routing_matrix.enabled || draft.vst3_rack.enabled || draft.remote_control.enabled;
        let manual_window_filter = match &draft.target {
            CaptureTarget::WindowTitleContains(s) => s.clone(),
            CaptureTarget::WindowApp { title_hint, .. } => title_hint.clone(),
            _ => String::new(),
        };
        let monitors = (callbacks.on_list_monitors)();
        let (playback_devices, mic_devices) = (callbacks.on_list_audio_devices)();
        let clips = scan_clips_dir(&draft.clips_dir);
        let screenshots = scan_screenshots_dir(&draft.clips_dir);
        let (library_meta, library_meta_load_error) =
            match LibraryMetadata::try_load(&draft.clips_dir) {
                Ok(meta) => (meta, None),
                Err(err) => (LibraryMetadata::default(), Some(err.to_string())),
            };
        let initial_status = handle.status();
        let last_seen_saved_clip = initial_status.last_saved_clip.map(|c| c.path);
        let last_seen_screenshot = initial_status.last_screenshot.map(|s| s.path);
        let last_clips_scan_dir = Some(draft.clips_dir.clone());
        let mut clips_migration = ClipsDirMigrationWorker::new();
        clips_migration.request(draft.clips_dir.clone(), Arc::clone(&ui_wake));
        let diag_log_tail = "Loading recent log tail...".to_string();

        // Single lightweight background worker for MP4 & PNG thumbnails (blocks when idle = 0% CPU).
        let (thumb_req_tx, thumb_req_rx) = mpsc::channel::<PathBuf>();
        let (thumb_res_tx, thumb_res_rx) = mpsc::channel::<(PathBuf, Option<PreviewImage>)>();
        let loader = Arc::clone(&callbacks.on_load_video_thumb);
        let wake_for_thumbs = Arc::clone(&ui_wake);
        let _ = thread::Builder::new()
            .name("clip-thumbs".into())
            .spawn(move || {
                while let Ok(path) = thumb_req_rx.recv() {
                    let is_png = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
                    let img = if is_png {
                        load_png_thumbnail(&path, 320, 180)
                    } else {
                        loader(&path)
                    };
                    if thumb_res_tx.send((path, img)).is_err() {
                        break;
                    }
                    (wake_for_thumbs)();
                }
            });

        let (main_tab, settings_tab) = map_initial_tab(initial_tab);
        let initial_media_sub = MediaSubTab::Clips;
        let pending_open_feedback = if initial_tab == InitialTab::Feedback {
            Some(FeedbackDraftContext {
                kind: FeedbackKind::Bug,
                category: FeedbackCategory::Capture,
                trigger_source: FeedbackTriggerSource::ManualTray,
                ..Default::default()
            })
        } else {
            None
        };
        let passive_feedback_banner = (callbacks.on_check_crash_prompt)().map(|ctx| {
            let detail = ctx
                .banner_headline
                .clone()
                .unwrap_or_else(|| "Recent crash log detected on disk.".to_string());
            PassiveFeedbackBanner {
                key: "crash_log_recent".to_string(),
                title: "Wisp recovered from a recent crash".to_string(),
                detail,
                is_crash_log: true,
                context: ctx,
            }
        });

        Self {
            handle,
            callbacks,
            requested_tab_slot,
            main_tab,
            settings_tab,
            source_sub_tab: SourceSubTab::Applications,
            media_sub_tab: initial_media_sub,
            library_filter: LibraryFilter::All,
            show_source_picker: false,
            mic_monitor_on: false,
            draft,
            manual_window_filter,
            monitors,
            playback_devices,
            mic_devices,
            source_cards: Vec::new(),
            sources_loading: false,
            source_rx: None,
            clips: TrackedClips::new(clips),
            clip_library_cache: None,
            library_sidebar_cache: None,
            measured_clip_row_stride: None,
            measured_group_header_stride: None,
            measured_shot_row_stride: None,
            screenshots,
            last_clips_scan_dir,
            last_seen_saved_clip,
            last_seen_screenshot,
            storage_retention_cache: None,
            home_telemetry_cache: None,
            clips_migration,
            clip_textures: HashMap::new(),
            clip_thumb_last_used: HashMap::new(),
            thumb_use_clock: 0,
            clip_thumb_pending: HashSet::new(),
            thumb_req_tx,
            thumb_res_rx,
            confirm_delete_clip: None,
            trim_modal: None,
            clip_audio_probe_cache: HashMap::new(),
            clip_waveform_cache: HashMap::new(),
            remix_panel: None,
            remix_export_job: None,
            last_remix_export: None,
            active_preview: None,
            ui_wake,
            library_meta: TrackedLibraryMeta::new(library_meta),
            library_meta_load_error,
            library_group_by_match: true,
            collapsed_clip_groups: HashSet::new(),
            selected_clips: HashSet::new(),
            confirm_delete_bulk: None,
            adding_folder: false,
            new_folder_name: String::new(),
            renaming_folder: None,
            diag_log_tail,
            diag_log_loaded: false,
            diag_export_job: SingleFlightJob::new(),
            diag_summary_job: SingleFlightJob::new(),
            diag_log_job: SingleFlightJob::new(),
            last_diag_export: None,
            player_theater_mode: false,
            cs2_detected_dir: None,
            cs2_port_text,
            recording_keybind: None,
            custom_keybind_edit: None,
            last_bound_keybinds: HashMap::new(),
            selected_autoclip_game,
            discord_share_job: None,
            last_discord_share: None,
            discord_share_modal: None,
            changelog_modal_open: false,
            changelog_selected_version: None,
            telemetry_payload_expanded: false,
            logo_texture: None,
            custom_app_exe_input: String::new(),
            custom_app_channel: MixerChannelId::Game,
            running_audio_apps: Vec::new(),
            running_audio_apps_loaded: false,
            vst3_scan_busy: false,
            vst3_scan_rx: None,
            vst3_discovered: Vec::new(),
            vst3_scan_error: None,
            vst3_extra_dir_input: String::new(),
            vst3_expanded_slot: None,
            control_api_port_text,
            control_api_show_token: false,
            advanced_audio_expanded,
            cached_extensions: scan_installed_extensions(),
            extensions_last_scan: Instant::now(),
            last_seen_installed_addon_version: None,
            account_auto_refresh_triggered: false,
            feedback_modal: None,
            pending_open_feedback,
            passive_feedback_banner,
            dismissed_feedback_banners: HashSet::new(),
            dismissed_overlay_fse_event_count: 0,
        }
    }

    pub(crate) fn refresh_extensions_if_stale(&mut self, force: bool) {
        if force || self.extensions_last_scan.elapsed() >= Duration::from_secs(2) {
            self.cached_extensions = scan_installed_extensions();
            self.extensions_last_scan = Instant::now();
        }
    }

    pub(crate) fn storage_retention_snapshot(&mut self) -> StorageRetentionSnapshot {
        self.storage_retention_snapshot_at(Instant::now(), SystemTime::now())
    }

    pub(crate) fn storage_retention_snapshot_at(
        &mut self,
        now_mono: Instant,
        now_wall: SystemTime,
    ) -> StorageRetentionSnapshot {
        let clips_dir = self.handle.config().clips_dir;
        let meta_rev = self.library_meta.rev();
        let max_gb = self.draft.retention_max_gb;
        let max_days = self.draft.retention_max_days;
        if let Some(ref cached) = self.storage_retention_cache
            && cached.clips_dir == clips_dir
            && cached.library_meta_rev == meta_rev
            && cached.retention_max_gb == max_gb
            && cached.retention_max_days == max_days
            && now_mono.saturating_duration_since(cached.computed_at) < STORAGE_RETENTION_CACHE_TTL
        {
            return cached.snapshot;
        }
        let snapshot = compute_storage_retention_snapshot(
            &clips_dir,
            &self.library_meta,
            max_gb,
            max_days,
            now_wall,
        );
        self.storage_retention_cache = Some(CachedStorageRetention {
            clips_dir,
            library_meta_rev: meta_rev,
            retention_max_gb: max_gb,
            retention_max_days: max_days,
            computed_at: now_mono,
            snapshot,
        });
        snapshot
    }

    pub(crate) fn find_compatible_extension_with_capability(
        &self,
        capability: &str,
    ) -> Option<&wisp_ipc::DiscoveredExtension> {
        self.cached_extensions
            .iter()
            .find(|e| e.protocol_compatible && e.manifest.has_capability(capability))
    }

    fn trigger_source_refresh(&mut self) {
        if self.sources_loading {
            return;
        }
        self.sources_loading = true;
        let (tx, rx) = mpsc::channel();
        self.source_rx = Some(rx);
        let list_fn = Arc::clone(&self.callbacks.on_list_capture_sources);
        let wake_for_sources = Arc::clone(&self.ui_wake);
        let spawn_res = thread::Builder::new()
            .name("source-previews".into())
            .spawn(move || {
                let list = list_fn();
                let _ = tx.send(list);
                (wake_for_sources)();
            });
        if spawn_res.is_err() {
            self.sources_loading = false;
            self.source_rx = None;
        }
    }

    fn poll_async_textures(&mut self, ctx: &egui::Context) {
        // 1. Poll async Discord-style capture source previews.
        if let Some(ref rx) = self.source_rx {
            match rx.try_recv() {
                Ok(raw_sources) => {
                    self.sources_loading = false;
                    self.source_rx = None;
                    self.source_cards = raw_sources
                        .into_iter()
                        .map(|mut meta| {
                            let texture = meta.thumbnail.take().map(|img| {
                                let ci = ColorImage::from_rgba_unmultiplied(
                                    [img.width as usize, img.height as usize],
                                    &img.rgba,
                                );
                                ctx.load_texture(
                                    format!("src_{}", meta.id),
                                    ci,
                                    TextureOptions::LINEAR,
                                )
                            });
                            LoadedSourceCard { meta, texture }
                        })
                        .collect();
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.sources_loading = false;
                    self.source_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        // 2. Poll async MP4 clip video thumbnails.
        while let Ok((path, img_opt)) = self.thumb_res_rx.try_recv() {
            self.clip_thumb_pending.remove(&path);
            let tex = img_opt.map(|img| {
                let ci = ColorImage::from_rgba_unmultiplied(
                    [img.width as usize, img.height as usize],
                    &img.rgba,
                );
                ctx.load_texture(
                    format!("clip_{}", path.display()),
                    ci,
                    TextureOptions::LINEAR,
                )
            });
            self.thumb_use_clock = self.thumb_use_clock.saturating_add(1);
            self.clip_thumb_last_used
                .insert(path.clone(), self.thumb_use_clock);
            self.clip_textures.insert(path, tex);
        }
    }

    fn poll_remix_waveforms(&mut self) {
        if let Some(ref mut panel) = self.remix_panel
            && let Some(wf) = panel.poll_waveform_scan()
        {
            self.clip_waveform_cache.insert(panel.path.clone(), wf);
            if let Some(ref preview) = self.active_preview
                && preview.path == panel.path
            {
                preview
                    .session
                    .set_live_mix_config(Some(panel.config.clone()));
            }
        }
    }

    fn poll_remix_export(&mut self) {
        let Some(res) = take_completed_worker_result(
            &mut self.remix_export_job,
            |job| &job.rx,
            "Audio remix worker exited unexpectedly. Please retry.",
        ) else {
            return;
        };
        self.remix_export_job = None;
        match res {
            Ok(summary) => {
                let is_wav = summary
                    .output_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("wav"));
                let fname = summary.output_path.file_name().map_or_else(
                    || {
                        if is_wav {
                            "clip_remix.wav"
                        } else {
                            "clip_remix.mp4"
                        }
                        .into()
                    },
                    |n| n.to_string_lossy().into_owned(),
                );
                let mb = summary.bytes_written as f64 / (1024.0 * 1024.0);
                let tracks_desc = if summary.silent_export {
                    if is_wav {
                        "silent WAV".to_string()
                    } else {
                        "silent video-only".to_string()
                    }
                } else {
                    format!("{} stems", summary.mixed_sources.len())
                };
                let banner = if is_wav {
                    format!(
                        "{fname} ({tracks_desc}, {mb:.1} MB, 48 kHz WAV in {:.0} ms)",
                        summary.elapsed_ms
                    )
                } else {
                    format!(
                        "{fname} ({tracks_desc}, {mb:.1} MB, lossless video in {:.0} ms)",
                        summary.elapsed_ms
                    )
                };
                let folder = summary.output_path.parent().map(Path::to_path_buf);
                (self.callbacks.on_show_toast)(ToastMessage {
                    tone: ToastTone::Success,
                    badge: if is_wav { "WAV MIXDOWN" } else { "AUDIO REMIX" }.to_string(),
                    title: if is_wav {
                        format!("Saved WAV mixdown ({mb:.1} MB)")
                    } else {
                        format!("Saved remixed clip ({mb:.1} MB)")
                    },
                    subtitle: fname,
                    primary_action: Some(ToastAction {
                        label: if is_wav { "OPEN" } else { "PLAY" }.to_string(),
                        path: summary.output_path.clone(),
                    }),
                    folder_path: folder,
                    force_show: true,
                    duration_ms: DEFAULT_TOAST_DURATION_MS,
                });
                self.last_remix_export = Some((summary.output_path, banner));
                if !is_wav {
                    self.refresh_clips();
                }
            }
            Err(err) => {
                self.show_error_toast("Audio Remix Failed", &err);
                self.offer_passive_feedback_banner(
                    format!("remix_err:{err}"),
                    "Clip audio remix failed",
                    err.clone(),
                    false,
                    FeedbackDraftContext {
                        kind: FeedbackKind::Audio,
                        category: FeedbackCategory::ClipExport,
                        trigger_source: FeedbackTriggerSource::ClipSaveErrorBanner,
                        error_code: Some("CLIP_REMIX_FAILED".into()),
                        subsystem: Some("clip_remix".into()),
                        banner_headline: Some(format!("Clip remix error: {err}")),
                        actual_hint: Some(format!("Audio remix export failed: {err}")),
                    },
                );
            }
        }
    }

    /// Returns `true` when a modal overlay or keybind capture is open and should
    /// block underlying Clip Player and Audio Studio keyboard shortcuts.
    pub(crate) fn has_blocking_modal(&self) -> bool {
        self.feedback_modal.is_some()
            || self.changelog_modal_open
            || self.discord_share_modal.is_some()
            || self.show_source_picker
            || self.recording_keybind.is_some()
    }

    fn close_remix_panel(&mut self) {
        let had_selection_loop = self
            .remix_panel
            .as_ref()
            .is_some_and(|r| r.selection_loop_active);
        self.remix_panel = None;
        if let Some(ref preview) = self.active_preview {
            preview.session.set_live_mix_config(None);
            if had_selection_loop && self.trim_modal.is_none() {
                preview.session.set_loop_range(None);
            }
        }
    }

    fn probe_clip_audio_cached(&mut self, path: &Path) -> Option<ClipRemixProbe> {
        if let Some(cached) = self.clip_audio_probe_cache.get(path) {
            return Some(cached.clone());
        }
        match (self.callbacks.on_probe_clip_audio)(path) {
            Ok(probe) => {
                self.clip_audio_probe_cache
                    .insert(path.to_path_buf(), probe.clone());
                Some(probe)
            }
            Err(_) => None,
        }
    }

    fn open_discord_share_modal_for_clip(
        &mut self,
        clip_path: PathBuf,
        range_secs: Option<(f64, f64)>,
    ) {
        self.open_discord_share_modal_for_clip_with_remix(clip_path, range_secs, None, false);
    }

    fn open_discord_share_modal_for_clip_with_remix(
        &mut self,
        clip_path: PathBuf,
        range_secs: Option<(f64, f64)>,
        remix_config: Option<RemixMixConfig>,
        remix_uncategorized_ack: bool,
    ) {
        if self.discord_share_job.is_some() {
            self.show_info_toast(
                "Discord Copy Busy",
                "Another clip is already being prepared for Discord.",
            );
            return;
        }
        let clip_name = clip_path
            .file_name()
            .map_or_else(|| "clip.mp4".into(), |n| n.to_string_lossy().into_owned());
        let file_size_bytes = fs::metadata(&clip_path).ok().map(|m| m.len());
        self.discord_share_modal = Some(DiscordShareModalState {
            target: DiscordShareModalTarget::Clip {
                clip_path,
                clip_name,
                file_size_bytes,
                range_secs,
                remix_config,
                remix_uncategorized_ack,
            },
            max_mb: self.draft.discord_share_max_mb,
            keep_original_codec: self.draft.discord_keep_original_codec,
        });
    }

    fn start_discord_share(&mut self, req: DiscordShareRequest) {
        if self.discord_share_job.is_some() {
            self.show_info_toast(
                "Discord Copy Busy",
                "Another clip is already being prepared for Discord.",
            );
            return;
        }
        let clip_path = req.clip_path.clone();
        let clip_name = clip_path
            .file_name()
            .map_or_else(|| "clip.mp4".into(), |n| n.to_string_lossy().into_owned());
        let max_mb = req.max_mb;
        let progress_pct = Arc::new(AtomicU32::new(0));
        let pct_worker = Arc::clone(&progress_pct);
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let cancel_worker = Arc::clone(&cancel_flag);
        let (tx, rx) = mpsc::channel();
        let copy_fn = Arc::clone(&self.callbacks.on_copy_for_discord);
        let wake = Arc::clone(&self.ui_wake);
        self.last_discord_share = None;
        self.discord_share_job = Some(ActiveDiscordShare {
            clip_path,
            clip_name,
            max_mb,
            progress_pct,
            cancel_flag,
            rx,
        });
        if let Err(err) = thread::Builder::new()
            .name("discord-share".into())
            .spawn(move || {
                let res = copy_fn(req, pct_worker, cancel_worker);
                let _ = tx.send(res);
                (wake)();
            })
        {
            self.discord_share_job = None;
            self.show_error_toast(
                "Copy for Discord Failed",
                &format!("Failed to start export thread: {err}"),
            );
        }
    }

    fn poll_discord_share(&mut self) {
        let Some(res) = take_completed_worker_result(
            &mut self.discord_share_job,
            |j| &j.rx,
            "Discord export worker exited unexpectedly. Please retry.",
        ) else {
            return;
        };
        self.discord_share_job = None;
        match res {
            Ok(done) => {
                let folder = done.output_path.parent().map(Path::to_path_buf);
                (self.callbacks.on_show_toast)(ToastMessage {
                    tone: ToastTone::Success,
                    badge: "DISCORD READY".to_string(),
                    title: format!("Copied (<{} MB) — Hit Ctrl+V in Discord", done.max_mb),
                    subtitle: done.summary.clone(),
                    primary_action: Some(ToastAction {
                        label: "PLAY".to_string(),
                        path: done.output_path.clone(),
                    }),
                    folder_path: folder,
                    force_show: true,
                    duration_ms: DEFAULT_TOAST_DURATION_MS,
                });
                self.last_discord_share = Some((done.output_path, done.summary));
            }
            Err(err) if err == "Export cancelled." => {
                self.show_info_toast("Discord Copy Cancelled", "Cancelled clip shrink cleanly.");
            }
            Err(err) => {
                self.show_error_toast("Copy for Discord Failed", &err);
                self.offer_passive_feedback_banner(
                    format!("discord_err:{err}"),
                    "Clip export for Discord failed",
                    err.clone(),
                    false,
                    FeedbackDraftContext {
                        kind: FeedbackKind::Bug,
                        category: FeedbackCategory::ClipExport,
                        trigger_source: FeedbackTriggerSource::ClipSaveErrorBanner,
                        error_code: Some("CLIP_EXPORT_FAILED".into()),
                        subsystem: Some("discord_export".into()),
                        banner_headline: Some(format!("Clip export error: {err}")),
                        actual_hint: Some(format!("Copy for Discord clip export failed: {err}")),
                    },
                );
            }
        }
    }
    /// Lazily touch or enqueue a thumbnail decode ONLY when its card is visible in the viewport.
    fn touch_or_request_thumb(&mut self, path: &Path) {
        self.thumb_use_clock = self.thumb_use_clock.saturating_add(1);
        self.clip_thumb_last_used
            .insert(path.to_path_buf(), self.thumb_use_clock);
        if !self.clip_textures.contains_key(path)
            && self.clip_thumb_pending.len() < MAX_PENDING_THUMBS
            && self.clip_thumb_pending.insert(path.to_path_buf())
        {
            let _ = self.thumb_req_tx.send(path.to_path_buf());
        }
    }

    /// Evict least-recently-used GPU thumbnail textures beyond `MAX_CACHED_THUMBS`, preserving
    /// every thumbnail currently visible in the active scroll viewport.
    fn evict_lru_thumbs(&mut self, keep_visible: &HashSet<PathBuf>) {
        if self.clip_textures.len() <= MAX_CACHED_THUMBS {
            return;
        }
        let mut candidates: Vec<(u64, PathBuf)> = self
            .clip_textures
            .keys()
            .filter(|p| !keep_visible.contains(*p))
            .map(|p| {
                (
                    self.clip_thumb_last_used.get(p).copied().unwrap_or(0),
                    p.clone(),
                )
            })
            .collect();
        candidates.sort_by_key(|(ts, _)| *ts);
        let excess = self.clip_textures.len().saturating_sub(MAX_CACHED_THUMBS);
        for (_, path) in candidates.into_iter().take(excess) {
            self.clip_textures.remove(&path);
            self.clip_thumb_last_used.remove(&path);
        }
    }

    fn sync_draft_derived_fields(&mut self) {
        self.draft.replay.sync_rate_control_from_smart();
        self.draft.clamp_long_clip_to_buffer();
    }

    fn show_info_toast(&self, title: &str, subtitle: &str) {
        (self.callbacks.on_show_toast)(ToastMessage::simple(
            ToastTone::Info,
            "INFO",
            title,
            subtitle,
        ));
    }

    fn show_error_toast(&self, title: &str, subtitle: &str) {
        let mut msg = ToastMessage::simple(ToastTone::Error, "ERROR", title, subtitle);
        msg.force_show = true;
        (self.callbacks.on_show_toast)(msg);
    }

    fn show_placement_preview_toast(&self) {
        (self.callbacks.on_sync_toast_settings)(
            self.draft.notifications_enabled,
            self.draft.notification_position,
            self.draft.notification_custom_x,
            self.draft.notification_custom_y,
            self.draft.exclude_overlay_from_capture,
        );
        let pos_label = match self.draft.notification_position {
            NotificationPosition::Custom => match (
                self.draft.notification_custom_x,
                self.draft.notification_custom_y,
            ) {
                (Some(x), Some(y)) => format!("Custom ({x}, {y})"),
                _ => "Custom".to_string(),
            },
            other => other.label().to_string(),
        };
        (self.callbacks.on_show_toast)(ToastMessage {
            tone: ToastTone::Info,
            badge: "PREVIEW".to_string(),
            title: format!("Pop-up Position: {pos_label}"),
            subtitle: "Drag this notification anywhere on screen · auto-hides in 5s".to_string(),
            primary_action: None,
            folder_path: None,
            force_show: true,
            duration_ms: DEFAULT_TOAST_DURATION_MS,
        });
    }

    fn commit_config_now(&mut self, msg: Option<&str>) {
        self.sync_draft_derived_fields();
        if self.draft.target.validate().is_err() {
            self.show_error_toast("Invalid Source", "Window title filter cannot be empty.");
            return;
        }
        if self.handle.status().is_recording {
            let active = self.handle.config();
            let audio_endpoints_changed = self.draft.capture_desktop_audio
                != active.capture_desktop_audio
                || self.draft.audio_output_device != active.audio_output_device
                || self.draft.mic_mode.is_enabled() != active.mic_mode.is_enabled()
                || self.draft.audio_mic_device != active.audio_mic_device
                || self.draft.audio_bitrate_kbps != active.audio_bitrate_kbps
                || self.draft.audio_track_mode != active.audio_track_mode;
            if self.video_settings_dirty() || audio_endpoints_changed {
                // Keep UI draft aligned with the live engine while continuous recording holds
                // the single hardware encoder & audio track layout open.
                self.draft.replay.fps = active.replay.fps;
                self.draft.replay.resolution = active.replay.resolution;
                self.draft.replay.codec = active.replay.codec;
                self.draft.replay.hdr_10bit = active.replay.hdr_10bit;
                self.draft.replay.bitrate_mbps = active.replay.bitrate_mbps;
                self.draft.replay.smart_bitrate = active.replay.smart_bitrate;
                self.draft.replay.smart_bitrate_quality = active.replay.smart_bitrate_quality;
                self.draft.replay.gop_secs = active.replay.gop_secs;
                self.draft.replay.capture_cursor = active.replay.capture_cursor;
                self.draft.target = active.target;
                self.draft.capture_desktop_audio = active.capture_desktop_audio;
                self.draft.audio_output_device = active.audio_output_device;
                self.draft.mic_mode = active.mic_mode;
                self.draft.audio_mic_device = active.audio_mic_device;
                self.draft.audio_bitrate_kbps = active.audio_bitrate_kbps;
                self.draft.audio_track_mode = active.audio_track_mode;
                self.show_error_toast(
                    "Recording Active",
                    "Stop active recording before changing video quality, source, or audio track layout.",
                );
                return;
            }
        }
        if let Err(err) = self.draft.validate() {
            self.show_error_toast("Invalid Setting", &err.to_string());
            return;
        }
        if let Err(err) = self
            .handle
            .send(EngineCommand::ApplyConfig(Box::new(self.draft.clone())))
        {
            self.show_error_toast("Engine Error", &format!("Engine channel error: {err}"));
        } else if let Some(text) = msg {
            self.show_info_toast(text, "Saved · auto-closes in 5s");
        }
    }

    pub(crate) fn switch_target_to_primary_monitor(&mut self) {
        if self.handle.status().is_recording {
            self.show_error_toast(
                "Recording Active",
                "Stop active recording before switching capture source.",
            );
            return;
        }
        let mut next = self.handle.config();
        next.target = CaptureTarget::PrimaryMonitor;
        self.draft.target = CaptureTarget::PrimaryMonitor;
        self.manual_window_filter.clear();
        if let Err(err) = self.handle.send(EngineCommand::ApplyConfig(Box::new(next))) {
            self.show_error_toast("Engine Error", &format!("Engine channel error: {err}"));
        } else {
            self.show_info_toast(
                "Switched to Main monitor",
                "Instant Replay is now capturing your primary display",
            );
        }
    }

    fn push_live_audio_mix(&self) {
        let mut mix = self.draft.audio_mix_params();
        mix.mic_monitor = self.mic_monitor_on && self.draft.mic_mode.is_enabled();
        let _ = self.handle.send(EngineCommand::UpdateAudioMix(mix));
    }

    /// True only when capture source, resolution, FPS, codec, smart bitrate, or cursor changed
    /// (buffer duration & RAM cap resize live immediately without restarting capture!).
    fn video_settings_dirty(&self) -> bool {
        let active = self.handle.config();
        self.draft.replay.fps != active.replay.fps
            || self.draft.replay.resolution != active.replay.resolution
            || self.draft.replay.codec != active.replay.codec
            || self.draft.replay.hdr_10bit != active.replay.hdr_10bit
            || self.draft.replay.bitrate_mbps != active.replay.bitrate_mbps
            || self.draft.replay.smart_bitrate != active.replay.smart_bitrate
            || self.draft.replay.smart_bitrate_quality != active.replay.smart_bitrate_quality
            || self.draft.replay.gop_secs != active.replay.gop_secs
            || self.draft.replay.capture_cursor != active.replay.capture_cursor
            || self.draft.target != active.target
    }

    /// Commit buffer length / RAM cap / storage mode changes directly.
    fn commit_buffer_limits_live(&mut self) {
        self.draft.clamp_long_clip_to_buffer();
        let mut next = self.handle.config();
        next.replay.lookback_secs = self.draft.replay.lookback_secs;
        next.replay.buffer_max_ram_mb = self.draft.replay.buffer_max_ram_mb;
        next.replay.buffer_storage = self.draft.replay.buffer_storage;
        next.long_clip_secs = self.draft.long_clip_secs.min(next.replay.lookback_secs);
        if let Err(err) = next.validate() {
            self.show_error_toast("Invalid Buffer Setting", &err.to_string());
            return;
        }
        let _ = self.handle.send(EngineCommand::ApplyConfig(Box::new(next)));
    }

    /// Commit ONLY Discord Share default cap & codec compatibility preferences live onto the
    /// active config without applying any unapplied capture/encoder/audio edits in `self.draft`
    /// (so changing a sharing preference can never restart Instant Replay or discard footage).
    fn commit_discord_prefs_live(&mut self, max_mb: u32, keep_original_codec: bool) {
        if let Err(err) = commit_discord_prefs_on_handle(
            &mut self.draft,
            &self.handle,
            max_mb,
            keep_original_codec,
        ) {
            self.show_error_toast("Invalid Discord Setting", &err);
        }
    }

    fn invalidate_library_caches(&mut self) {
        self.clip_library_cache = None;
        self.library_sidebar_cache = None;
    }

    fn sync_active_preview_bookmarks_from_clips(&mut self) {
        let Some(ref mut preview) = self.active_preview else {
            return;
        };
        if let Some(clip) = self.clips.iter().find(|c| c.path == preview.path)
            && preview.bookmarks() != clip.bookmarks.as_slice()
        {
            preview.set_bookmarks(clip.bookmarks.clone());
        }
    }

    pub(crate) fn replace_clips(&mut self, clips: Vec<ClipEntry>) {
        self.clips.replace(clips);
        self.invalidate_library_caches();
        self.sync_active_preview_bookmarks_from_clips();
    }

    #[allow(dead_code)]
    pub(crate) fn mutate_clips<R>(&mut self, f: impl FnOnce(&mut Vec<ClipEntry>) -> R) -> R {
        let out = self.clips.mutate(f);
        self.invalidate_library_caches();
        self.sync_active_preview_bookmarks_from_clips();
        out
    }

    pub(crate) fn replace_library_meta(&mut self, meta: LibraryMetadata) {
        self.library_meta.replace(meta);
        self.invalidate_library_caches();
    }

    pub(crate) fn mutate_library_meta<R>(
        &mut self,
        f: impl FnOnce(&mut LibraryMetadata) -> R,
    ) -> R {
        let out = self.library_meta.mutate(f);
        self.invalidate_library_caches();
        out
    }

    pub(crate) fn mutate_and_save_library_meta<R>(
        &mut self,
        f: impl FnOnce(&mut LibraryMetadata) -> R,
    ) -> R {
        let out = self.mutate_library_meta(f);
        self.save_library_meta();
        out
    }

    pub(crate) fn clip_library_view(&mut self, now: SystemTime) -> Arc<CachedClipLibraryView> {
        let key = ClipLibraryCacheKey {
            clips_rev: self.clips.rev(),
            clips_fp: self.clips.fingerprint(),
            library_meta_rev: self.library_meta.rev(),
            library_meta_fp: self.library_meta.fingerprint(),
            filter: self.library_filter.clone(),
            group_by_match: self.library_group_by_match,
        };
        if let Some(ref cached) = self.clip_library_cache
            && cached.is_valid(&key, now)
        {
            return Arc::clone(cached);
        }

        // Pre-index metadata for O(N) filtering on large libraries instead of O(N^2) linear scans.
        let mut visible_clips: Vec<ClipEntry> = Vec::new();
        let mut expires_at: Option<SystemTime> = None;

        match &self.library_filter {
            LibraryFilter::All => {
                visible_clips.extend_from_slice(self.clips.as_slice());
            }
            LibraryFilter::Today => {
                let window = Duration::from_secs(24 * 3600);
                for c in &self.clips {
                    if now.duration_since(c.modified).unwrap_or_default() <= window {
                        expires_at = earliest_window_expiry(expires_at, c.modified, window);
                        visible_clips.push(c.clone());
                    }
                }
            }
            LibraryFilter::ThisWeek => {
                let window = Duration::from_secs(7 * 24 * 3600);
                for c in &self.clips {
                    if now.duration_since(c.modified).unwrap_or_default() <= window {
                        expires_at = earliest_window_expiry(expires_at, c.modified, window);
                        visible_clips.push(c.clone());
                    }
                }
            }
            LibraryFilter::Favourites => {
                let favs_lower: HashSet<String> = self
                    .library_meta
                    .favourites
                    .iter()
                    .map(|f| f.to_ascii_lowercase())
                    .collect();
                for c in &self.clips {
                    if favs_lower.contains(&c.name.to_ascii_lowercase()) {
                        visible_clips.push(c.clone());
                    }
                }
            }
            LibraryFilter::Edited => {
                for c in &self.clips {
                    if is_edited_clip_name(&c.name) {
                        visible_clips.push(c.clone());
                    }
                }
            }
            LibraryFilter::Game(game_name) => {
                let matching_lower: HashSet<String> = self
                    .library_meta
                    .clips
                    .iter()
                    .filter(|(_, m)| {
                        m.game
                            .as_deref()
                            .is_some_and(|g| g.eq_ignore_ascii_case(game_name))
                    })
                    .map(|(k, _)| k.to_ascii_lowercase())
                    .collect();
                for c in &self.clips {
                    if matching_lower.contains(&c.name.to_ascii_lowercase()) {
                        visible_clips.push(c.clone());
                    }
                }
            }
            LibraryFilter::Folder(folder_id) => {
                let folder_clips_lower: HashSet<String> = self
                    .library_meta
                    .folders
                    .iter()
                    .find(|f| f.id == *folder_id)
                    .map(|f| f.clips.iter().map(|c| c.to_ascii_lowercase()).collect())
                    .unwrap_or_default();
                for c in &self.clips {
                    if folder_clips_lower.contains(&c.name.to_ascii_lowercase()) {
                        visible_clips.push(c.clone());
                    }
                }
            }
        }

        let mut visible_index_by_path: HashMap<PathBuf, usize> =
            HashMap::with_capacity(visible_clips.len());
        for (idx, clip) in visible_clips.iter().enumerate() {
            visible_index_by_path.insert(clip.path.clone(), idx);
        }

        let clip_groups = if self.library_group_by_match {
            build_clip_groups(&visible_clips, &self.library_meta)
        } else {
            Vec::new()
        };

        let cached = Arc::new(CachedClipLibraryView {
            key,
            built_at: now,
            expires_at,
            visible_clips,
            visible_index_by_path,
            clip_groups,
        });
        self.clip_library_cache = Some(Arc::clone(&cached));
        cached
    }

    fn library_sidebar_stats(&mut self, now: SystemTime) -> Arc<CachedLibrarySidebarStats> {
        let key = LibrarySidebarCacheKey {
            clips_rev: self.clips.rev(),
            clips_fp: self.clips.fingerprint(),
            library_meta_rev: self.library_meta.rev(),
            library_meta_fp: self.library_meta.fingerprint(),
        };
        if let Some(ref cached) = self.library_sidebar_cache
            && cached.is_valid(&key, now)
        {
            return Arc::clone(cached);
        }

        let day_window = Duration::from_secs(24 * 3600);
        let week_window = Duration::from_secs(7 * 24 * 3600);
        let favs_lower: HashSet<String> = self
            .library_meta
            .favourites
            .iter()
            .map(|f| f.to_ascii_lowercase())
            .collect();
        let meta_by_lower: HashMap<String, &ClipEventMeta> = if self.library_meta.clips.is_empty() {
            HashMap::new()
        } else {
            self.library_meta
                .clips
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v))
                .collect()
        };
        let mut clip_folder_by_lower: HashMap<String, Vec<usize>> = HashMap::new();
        for (fi, folder) in self.library_meta.folders.iter().enumerate() {
            for cname in &folder.clips {
                clip_folder_by_lower
                    .entry(cname.to_ascii_lowercase())
                    .or_default()
                    .push(fi);
            }
        }

        let mut today_n = 0_usize;
        let mut week_n = 0_usize;
        let mut fav_n = 0_usize;
        let mut edited_n = 0_usize;
        let mut expires_at: Option<SystemTime> = None;
        let mut game_counts: HashMap<String, (String, usize)> = HashMap::new();
        let mut folder_tallies = vec![0_usize; self.library_meta.folders.len()];

        for clip in &self.clips {
            let age = now.duration_since(clip.modified).unwrap_or_default();
            if age <= day_window {
                today_n += 1;
                expires_at = earliest_window_expiry(expires_at, clip.modified, day_window);
            }
            if age <= week_window {
                week_n += 1;
                expires_at = earliest_window_expiry(expires_at, clip.modified, week_window);
            }
            if is_edited_clip_name(&clip.name) {
                edited_n += 1;
            }
            let lower_name = clip.name.to_ascii_lowercase();
            if favs_lower.contains(&lower_name) {
                fav_n += 1;
            }
            if let Some(game) = self
                .library_meta
                .clips
                .get(&clip.name)
                .or_else(|| meta_by_lower.get(&lower_name).copied())
                .and_then(|m| m.game.as_deref())
            {
                let game_key = game.to_ascii_lowercase();
                game_counts
                    .entry(game_key)
                    .and_modify(|(_, count)| *count += 1)
                    .or_insert_with(|| (game.to_string(), 1));
            }
            if let Some(indices) = clip_folder_by_lower.get(&lower_name) {
                for &fi in indices {
                    folder_tallies[fi] += 1;
                }
            }
        }

        let mut detected_games: Vec<(String, usize)> = game_counts.into_values().collect();
        detected_games.sort_by_key(|a| a.0.to_ascii_lowercase());

        let folder_counts: Vec<(String, String, usize)> = self
            .library_meta
            .folders
            .iter()
            .enumerate()
            .map(|(fi, f)| (f.id.clone(), f.name.clone(), folder_tallies[fi]))
            .collect();

        let cached = Arc::new(CachedLibrarySidebarStats {
            key,
            built_at: now,
            expires_at,
            all_n: self.clips.len(),
            today_n,
            week_n,
            fav_n,
            edited_n,
            detected_games,
            folder_counts,
        });
        self.library_sidebar_cache = Some(Arc::clone(&cached));
        cached
    }

    fn refresh_clips(&mut self) {
        let dir = self.handle.config().clips_dir;
        let dir_changed = self.last_clips_scan_dir.as_ref() != Some(&dir);
        self.replace_clips(scan_clips_dir(&dir));
        self.screenshots = scan_screenshots_dir(&dir);
        match LibraryMetadata::try_load(&dir) {
            Ok(mut meta) => {
                let changed = hydrate_detected_game_metadata(&self.clips, &mut meta);
                if changed {
                    let _ = meta.save(&dir);
                }
                self.replace_library_meta(meta);
                self.library_meta_load_error = None;
            }
            Err(err) => {
                if self.last_clips_scan_dir.as_ref() != Some(&dir) {
                    self.replace_library_meta(LibraryMetadata::default());
                    self.library_meta_load_error = Some(err.to_string());
                }
                self.show_error_toast(
                    "Library Metadata Read Failed",
                    &format!("Preserving current library state: {err}"),
                );
            }
        }
        self.storage_retention_cache = None;
        self.home_telemetry_cache = None;
        self.last_clips_scan_dir = Some(dir.clone());
        if dir_changed {
            self.clips_migration.request(dir, Arc::clone(&self.ui_wake));
        }
        // Prune deleted clip & screenshot textures from GPU cache.
        let keep: HashSet<&PathBuf> = self
            .clips
            .iter()
            .map(|c| &c.path)
            .chain(self.screenshots.iter().map(|s| &s.path))
            .collect();
        self.clip_textures.retain(|p, _| keep.contains(p));
        self.clip_thumb_last_used.retain(|p, _| keep.contains(p));
        // Thumbnails load lazily on visibility inside Library galleries (zero eager decode spikes).
    }

    fn poll_clips_migration(&mut self) {
        let Some(outcome) = self.clips_migration.poll(Arc::clone(&self.ui_wake)) else {
            return;
        };
        if let Ok(report) = outcome.report
            && report.total_changes() > 0
            && self.handle.config().clips_dir == outcome.clips_dir
        {
            self.refresh_clips();
        }
    }

    fn open_clip_preview(
        &mut self,
        path: PathBuf,
        name: String,
        bookmarks: Vec<ClipBookmark>,
        autoplay: bool,
    ) {
        self.confirm_delete_clip = None;
        self.confirm_delete_bulk = None;
        if let Some(ref mut existing) = self.active_preview
            && existing.path == path
        {
            if existing.bookmarks() != bookmarks.as_slice() {
                existing.set_bookmarks(bookmarks);
            }
            existing.session.set_loop_range(None);
            existing.session.set_playing(autoplay);
            return;
        }
        // Close any previous player & remix panel first so old audio/decoder handles free immediately.
        self.close_remix_panel();
        self.active_preview = None;
        let _ = self.probe_clip_audio_cached(&path);
        match (self.callbacks.on_open_clip_player)(&path, Some(Arc::clone(&self.ui_wake))) {
            Ok(session) => {
                session.set_shared_gpu_enabled(true);
                if autoplay {
                    session.set_playing(true);
                }
                self.active_preview = Some(ActiveClipPreview::new(path, name, bookmarks, session));
            }
            Err(err) => {
                self.show_error_toast("Preview Unavailable", &err);
            }
        }
    }

    fn close_clip_preview(&mut self) {
        self.close_remix_panel();
        self.active_preview = None;
    }

    fn poll_clip_preview_texture(&mut self, ctx: &egui::Context) {
        let Some(ref mut preview) = self.active_preview else {
            return;
        };
        if preview.shared_gpu_enabled
            && let Some((seq, pts, gpu)) = preview
                .session
                .latest_shared_gpu_frame(preview.last_frame_seq)
        {
            preview.last_frame_seq = seq;
            preview.displayed_pts_secs = pts;
            preview.shared_gpu_frame = Some(gpu);
            preview.texture = None;
            return;
        }
        if let Some((seq, pts, img)) = preview.session.take_latest_frame(preview.last_frame_seq) {
            preview.last_frame_seq = seq;
            preview.displayed_pts_secs = pts;
            preview.shared_gpu_frame = None;
            let ci = ColorImage::from_rgba_unmultiplied(
                [img.width as usize, img.height as usize],
                &img.rgba,
            );
            preview.session.recycle_frame_buffer(img.rgba);
            if let Some(ref mut tex) = preview.texture {
                tex.set(ci, TextureOptions::LINEAR);
            } else {
                preview.texture =
                    Some(ctx.load_texture("clip_preview_frame", ci, TextureOptions::LINEAR));
            }
        }
    }

    fn save_library_meta(&self) {
        if let Some(ref reason) = self.library_meta_load_error {
            self.show_error_toast(
                "Library Save Blocked",
                &format!("Refusing to overwrite library metadata after load error: {reason}"),
            );
            return;
        }
        let dir = self.handle.config().clips_dir;
        if let Err(err) = self.library_meta.save(&dir) {
            self.show_error_toast("Library Save Failed", &err.to_string());
        }
    }

    fn delete_clips_bulk(&mut self, targets: Vec<(PathBuf, String)>) {
        if targets.is_empty() {
            return;
        }
        let mut deleted = 0_usize;
        let mut freed_bytes = 0_u64;
        let mut failed = 0_usize;
        let mut removed_names: Vec<String> = Vec::with_capacity(targets.len());

        for (path, name) in targets {
            if self.trim_modal.as_ref().is_some_and(|t| t.path == path) {
                self.trim_modal = None;
            }
            if self.remix_panel.as_ref().is_some_and(|r| r.path == path) {
                self.close_remix_panel();
            }
            if self.active_preview.as_ref().is_some_and(|p| p.path == path) {
                self.close_clip_preview();
            }
            let bytes = fs::metadata(&path).map_or(0, |m| m.len());
            match fs::remove_file(&path) {
                Ok(()) => {
                    remove_clip_sidecars(&path);
                    removed_names.push(name);
                    self.clip_audio_probe_cache.remove(&path);
                    self.clip_waveform_cache.remove(&path);
                    self.clip_textures.remove(&path);
                    self.clip_thumb_last_used.remove(&path);
                    self.clip_thumb_pending.remove(&path);
                    self.selected_clips.remove(&path);
                    deleted += 1;
                    freed_bytes = freed_bytes.saturating_add(bytes);
                }
                Err(_) => {
                    failed += 1;
                }
            }
        }
        if !removed_names.is_empty() {
            self.mutate_library_meta(|m| m.remove_clips(&removed_names));
        }

        self.confirm_delete_clip = None;
        self.confirm_delete_bulk = None;

        if deleted > 0 {
            self.save_library_meta();
            self.refresh_clips();
            let freed_mb = freed_bytes as f64 / (1024.0 * 1024.0);
            let title = if deleted == 1 {
                "1 Clip Deleted".to_string()
            } else {
                format!("{deleted} Clips Deleted")
            };
            let detail = if failed > 0 {
                format!("{freed_mb:.1} MB freed · {failed} failed")
            } else {
                format!("{freed_mb:.1} MB freed")
            };
            self.show_info_toast(&title, &detail);
        } else if failed > 0 {
            self.show_error_toast(
                "Delete Failed",
                &format!("Could not remove {failed} clip file(s)."),
            );
        }
    }
}

impl D3d11EguiApp for ControlApp {
    fn clear_color(&self) -> [f32; 4] {
        [9.0 / 255.0, 9.0 / 255.0, 11.0 / 255.0, 1.0]
    }

    fn shared_video_frame(&self) -> Option<SharedGpuTextureFrame> {
        self.active_preview
            .as_ref()
            .filter(|p| p.shared_gpu_enabled)
            .and_then(|p| p.shared_gpu_frame)
    }

    fn on_shared_video_failed(&mut self) {
        if let Some(ref mut preview) = self.active_preview {
            preview.shared_gpu_enabled = false;
            preview.shared_gpu_frame = None;
            preview.session.set_shared_gpu_enabled(false);
        }
    }

    fn should_exit(&self) -> bool {
        self.handle.is_quit_requested()
    }

    fn on_exit(&mut self) {
        self.active_preview = None;
        if self.mic_monitor_on {
            self.mic_monitor_on = false;
            self.push_live_audio_mix();
        }
    }

    fn update(&mut self, ctx: &egui::Context) {
        if self.handle.is_quit_requested() {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        self.poll_diagnostics_jobs(ctx);
        self.poll_feedback_jobs(ctx);
        self.poll_clips_migration();

        if let Some(pending_ctx) = self.pending_open_feedback.take() {
            self.open_feedback_modal(ctx, pending_ctx);
        }

        // Switch tab on demand if the Minimal HUD or tray requested e.g. LIBRARY or QUALITY.
        let req_tab = self
            .requested_tab_slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(req_tab) = req_tab {
            let parsed = InitialTab::parse(&req_tab);
            let (m, s) = map_initial_tab(parsed);
            self.main_tab = m;
            self.settings_tab = s;
            if parsed == InitialTab::Feedback {
                self.open_feedback_modal(
                    ctx,
                    FeedbackDraftContext {
                        kind: FeedbackKind::Bug,
                        category: FeedbackCategory::Capture,
                        trigger_source: FeedbackTriggerSource::ManualTray,
                        ..Default::default()
                    },
                );
            }
            if self.main_tab == MainTab::Library {
                self.refresh_clips();
            } else if self.main_tab == MainTab::Settings
                && self.settings_tab == SettingsTab::Diagnostics
            {
                self.trigger_refresh_log_tail(ctx);
            }
        }

        if self.main_tab != MainTab::Settings || self.settings_tab != SettingsTab::Keybinds {
            self.recording_keybind = None;
            self.custom_keybind_edit = None;
        }

        // Pressing Escape cleanly dismisses open modals/pickers/trimmers/previews/delete confirmations.
        if !ctx.wants_keyboard_input() && ctx.input(|i| i.key_pressed(Key::Escape)) {
            if self.recording_keybind.is_some() {
                self.recording_keybind = None;
            } else if self.feedback_modal.is_some() {
                self.feedback_modal = None;
            } else if self.changelog_modal_open {
                self.changelog_modal_open = false;
            } else if self.discord_share_modal.is_some() {
                self.discord_share_modal = None;
            } else if self.show_source_picker {
                self.show_source_picker = false;
                self.source_cards.clear();
            } else if let Some(ref mut panel) = self.remix_panel {
                let (handled, clear_loop) = panel.dismiss_on_escape();
                if handled {
                    if clear_loop
                        && self.trim_modal.is_none()
                        && let Some(ref preview) = self.active_preview
                    {
                        preview.session.set_loop_range(None);
                    }
                } else {
                    self.close_remix_panel();
                }
            } else if self.trim_modal.is_some() {
                self.trim_modal = None;
                if let Some(ref preview) = self.active_preview {
                    preview.session.set_loop_range(None);
                }
            } else if self.active_preview.is_some() {
                self.close_clip_preview();
            } else if self.confirm_delete_bulk.is_some() {
                self.confirm_delete_bulk = None;
            } else if !self.selected_clips.is_empty() {
                self.selected_clips.clear();
            } else if self.confirm_delete_clip.is_some() {
                self.confirm_delete_clip = None;
            }
        }

        // Pressing Space toggles Play/Pause once cleanly (consuming the key so a previously
        // clicked button cannot also fire and double-toggle playback!).
        if !ctx.wants_keyboard_input()
            && !self.has_blocking_modal()
            && self.main_tab == MainTab::Library
            && self.media_sub_tab == MediaSubTab::Clips
            && self.active_preview.is_some()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Space))
            && let Some(ref preview) = self.active_preview
        {
            let snap = preview.session.snapshot();
            if snap.is_playing {
                preview.session.set_playing(false);
            } else {
                if let Some(ref tm) = self.trim_modal
                    && tm.path == preview.path
                    && (snap.position_secs < f64::from(tm.start_secs)
                        || snap.position_secs >= f64::from(tm.end_secs) - 0.1)
                {
                    preview.session.seek(f64::from(tm.start_secs));
                }
                preview.session.set_playing(true);
            }
        }

        // Pause preview audio cleanly if user switches away from Library.
        if self.main_tab != MainTab::Library
            && let Some(ref preview) = self.active_preview
        {
            let snap = preview.session.snapshot();
            if snap.is_playing {
                preview.session.set_playing(false);
            }
        }

        self.poll_async_textures(ctx);
        self.poll_clip_preview_texture(ctx);
        self.poll_remix_waveforms();
        self.poll_remix_export();
        self.poll_discord_share();

        // Adaptive repaint + IPC polling cadence:
        // - Minimized: 0 Hz UI repaint, 1.5 s IPC heartbeat (0.00% CPU).
        // - Focused Audio tab (live VU meters): 10 Hz UI + 100 ms IPC.
        // - Loading visible async thumbnails/sources: ~6.7 Hz UI until loaded.
        // - Home dashboard (buffer clock + 1 Hz telemetry): 1 Hz focused, 0.5 Hz unfocused.
        // - Static tabs (Quality, Hotkeys, Auto-Clips, Storage, App, Diagnostics, paused Library):
        //   true 0 Hz event-driven idle (zero idle GPU/CPU repaints; wakes instantaneously on input,
        //   thumbnail completion, or IPC status events).
        let (is_minimized, is_focused) = ctx.input(|i| {
            (
                i.viewport().minimized.unwrap_or(false),
                i.viewport().focused.unwrap_or(true),
            )
        });
        let status = self.handle.status();
        let updater_busy = self.handle.updater().is_busy();
        let account_busy = (self.callbacks.on_account_snapshot)().is_busy();
        self.refresh_extensions_if_stale(false);
        let is_running = matches!(status.state, EngineState::Running | EngineState::Starting);
        let is_recording = status.is_recording;

        let live_meters_visible =
            self.main_tab == MainTab::Settings && self.settings_tab == SettingsTab::Audio;
        let async_loading = self.sources_loading
            || !self.clip_thumb_pending.is_empty()
            || updater_busy
            || account_busy;
        let home_visible = self.main_tab == MainTab::Home;

        let ipc_ms: u32 = if is_minimized {
            1500
        } else if is_focused && live_meters_visible {
            100
        } else if updater_busy {
            200
        } else if is_recording {
            500
        } else if is_focused {
            1000
        } else {
            1500
        };
        if let Some(ref hint) = self.callbacks.ipc_poll_interval_ms {
            hint.store(ipc_ms, Ordering::Relaxed);
        }

        let preview_playing = self.main_tab == MainTab::Library
            && self
                .active_preview
                .as_ref()
                .is_some_and(|p| p.session.snapshot().is_playing);
        let export_busy = self.discord_share_job.is_some();
        let remix_busy = self.remix_export_job.is_some();

        if !is_minimized {
            let repaint_interval = if export_busy || remix_busy {
                Some(Duration::from_millis(100))
            } else if preview_playing {
                // `player.rs` wakes the UI directly on every newly decoded frame at native clip
                // cadence; keep only a gentle 120 ms fallback so we never double-fire repaints.
                Some(Duration::from_millis(120))
            } else if async_loading {
                Some(Duration::from_millis(150))
            } else if is_focused && live_meters_visible {
                Some(Duration::from_millis(100))
            } else if is_recording {
                // Keep elapsed recording timer ticking smoothly across all tabs.
                Some(Duration::from_millis(500))
            } else if home_visible {
                Some(Duration::from_millis(if is_focused { 1000 } else { 2000 }))
            } else {
                // Static tabs (Settings, paused Library): true 0 Hz event-driven idle.
                None
            };
            if let Some(interval) = repaint_interval {
                ctx.request_repaint_after(interval);
            }
        }

        // Reflect live notification drag-to-place coordinates saved from the Win32 popup window.
        let live_cfg = self.handle.config();
        if live_cfg.notification_position == NotificationPosition::Custom
            && (self.draft.notification_custom_x != live_cfg.notification_custom_x
                || self.draft.notification_custom_y != live_cfg.notification_custom_y)
        {
            self.draft.notification_position = live_cfg.notification_position;
            self.draft.notification_custom_x = live_cfg.notification_custom_x;
            self.draft.notification_custom_y = live_cfg.notification_custom_y;
        }
        // Keep Quick Mic toggle changes made on the Minimal HUD reflected here too.
        if self.draft.mic_mode != live_cfg.mic_mode {
            self.draft.mic_mode = live_cfg.mic_mode;
            if !self.draft.mic_mode.is_enabled() {
                self.mic_monitor_on = false;
            }
        }

        let need_clip_refresh = should_refresh_for_new_media_path(
            &mut self.last_seen_saved_clip,
            status.last_saved_clip.as_ref().map(|c| c.path.as_path()),
            || {
                status
                    .last_saved_clip
                    .as_ref()
                    .is_some_and(|saved| self.clips.iter().any(|c| c.path == saved.path))
            },
        );
        let need_shot_refresh = should_refresh_for_new_media_path(
            &mut self.last_seen_screenshot,
            status.last_screenshot.as_ref().map(|s| s.path.as_path()),
            || {
                status
                    .last_screenshot
                    .as_ref()
                    .is_some_and(|shot| self.screenshots.iter().any(|s| s.path == shot.path))
            },
        );
        if need_clip_refresh || need_shot_refresh {
            self.refresh_clips();
        }

        if active_theme(ctx).id != self.draft.ui_theme {
            apply_obsidian_theme_preset(ctx, self.draft.ui_theme);
        }

        self.render_app_window(ctx, &status, is_running);
    }
}

impl ControlApp {
    fn render_app_window(&mut self, ctx: &egui::Context, status: &EngineStatus, is_running: bool) {
        let is_maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if !is_maximized {
            handle_frameless_resize_edges(ctx);
        }

        // ── Integrated Frameless Obsidian Titlebar (Brand + Breadcrumb + Quick Actions + ─ □ ×)
        egui::TopBottomPanel::top("wisp_titlebar")
            .exact_height(44.0)
            .frame(Frame::NONE.fill(BG_SURFACE).inner_margin(Margin::ZERO))
            .show(ctx, |ui| {
                let bar_rect = ui.max_rect();

                // Background drag / double-click-to-maximize zone across the entire titlebar
                // (drawn first in lower interact layer so buttons placed on top receive clicks).
                let drag_resp = ui.interact(
                    bar_rect,
                    ui.id().with("titlebar_drag"),
                    Sense::click_and_drag(),
                );
                if drag_resp.double_clicked() {
                    ctx.send_viewport_cmd(ViewportCommand::Maximized(!is_maximized));
                } else if drag_resp.drag_started_by(egui::PointerButton::Primary) {
                    ctx.send_viewport_cmd(ViewportCommand::StartDrag);
                }

                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(bar_rect)
                        .layout(Layout::left_to_right(Align::Center)),
                    |ui| {
                        // Left brand zone aligned exactly with the 214px left sidebar.
                        ui.allocate_ui_with_layout(
                            vec2(214.0, 44.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add_space(12.0);
                                if self.logo_texture.is_none() {
                                    self.logo_texture = load_wisp_logo_texture(ctx);
                                }
                                paint_wisp_mini_badge(ui, self.logo_texture.as_ref(), is_running);
                                ui.add_space(8.0);
                                ui.spacing_mut().item_spacing.x = 0.0;
                                ui.label(
                                    RichText::new("wisp")
                                        .font(FontId::proportional(17.5))
                                        .strong()
                                        .color(TEXT_WHITE),
                                );
                                let dot_brand_col =
                                    if active_theme(ctx).id == UiThemePreset::ObsidianPrism {
                                        CYAN
                                    } else {
                                        INDIGO_BORDER
                                    };
                                ui.label(
                                    RichText::new(".")
                                        .font(FontId::proportional(17.5))
                                        .strong()
                                        .color(dot_brand_col),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.add_space(12.0);
                                    let (dot_col, txt) = if status.is_recording {
                                        (
                                            RED,
                                            if status.recording_starting {
                                                "● REC…".to_string()
                                            } else {
                                                format!(
                                                    "● REC {}",
                                                    format_rec_elapsed(
                                                        status.recording_elapsed_secs
                                                    )
                                                )
                                            },
                                        )
                                    } else if status.replay_buffering {
                                        (EMERALD, "● LIVE".to_string())
                                    } else {
                                        (CRIMSON, "● OFF".to_string())
                                    };
                                    ui.label(
                                        RichText::new(txt)
                                            .font(FontId::monospace(9.5))
                                            .strong()
                                            .color(dot_col),
                                    );
                                });
                            },
                        );

                        // Vertical seam matching the left sidebar border.
                        ui.painter().line_segment(
                            [
                                pos2(bar_rect.left() + 214.0, bar_rect.top()),
                                pos2(bar_rect.left() + 214.0, bar_rect.bottom()),
                            ],
                            Stroke::new(1.0_f32, BORDER_GRID),
                        );

                        // Center breadcrumb + Right quick capture actions + Window controls (`─ □ ×`)
                        let rem_w = (bar_rect.width() - 214.0).max(200.0);
                        ui.allocate_ui_with_layout(
                            vec2(rem_w, 44.0),
                            Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.add_space(16.0);
                                let (crumb, status_tag): (String, Option<&'static str>) = match self.main_tab {
                                    MainTab::Home => ("HOME".to_string(), None),
                                    MainTab::Library => match self.media_sub_tab {
                                        MediaSubTab::Clips => (
                                            format!(
                                                "LIBRARY / {}",
                                                self.library_filter.label(&self.library_meta)
                                            ),
                                            None,
                                        ),
                                        MediaSubTab::Screenshots => {
                                            ("LIBRARY / SCREENSHOTS".to_string(), None)
                                        }
                                        MediaSubTab::CloudTbd => {
                                            ("LIBRARY / CLOUD".to_string(), Some("NOT INTEGRATED"))
                                        }
                                        MediaSubTab::EditorTbd => {
                                            ("LIBRARY / CLIP EDITOR".to_string(), Some("PLANNED"))
                                        }
                                        MediaSubTab::MontagesTbd => {
                                            ("LIBRARY / MONTAGES".to_string(), Some("PLANNED"))
                                        }
                                    },
                                    MainTab::Settings => match self.settings_tab {
                                        SettingsTab::Extensions => {
                                            ("SETTINGS / EXTENSIONS".to_string(), None)
                                        }
                                        SettingsTab::Quality => {
                                            ("SETTINGS / QUALITY".to_string(), None)
                                        }
                                        SettingsTab::Audio => {
                                            ("SETTINGS / AUDIO".to_string(), None)
                                        }
                                        SettingsTab::Keybinds => {
                                            ("SETTINGS / KEYBINDS".to_string(), None)
                                        }
                                        SettingsTab::Games => {
                                            ("SETTINGS / GAMES".to_string(), Some("PLANNED"))
                                        }
                                        SettingsTab::AutoClips => {
                                            ("SETTINGS / AUTO-CLIPS".to_string(), None)
                                        }
                                        SettingsTab::Storage => {
                                            ("SETTINGS / STORAGE".to_string(), None)
                                        }
                                        SettingsTab::AppSettings => {
                                            ("SETTINGS / APP SETTINGS".to_string(), None)
                                        }
                                        SettingsTab::Diagnostics => {
                                            ("SETTINGS / DIAGNOSTICS".to_string(), None)
                                        }
                                    },
                                };
                                ui.label(
                                    RichText::new(crumb)
                                        .font(FontId::monospace(11.5))
                                        .strong()
                                        .color(TEXT_WHITE),
                                );
                                if let Some(tag) = status_tag {
                                    ui.add_space(6.0);
                                    incomplete_badge(ui, tag);
                                }

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    // Native-style frameless window controls (Rune Icons + stroke-matched Maximize)
                                    ui.spacing_mut().item_spacing.x = 0.0;
                                    if titlebar_chrome_btn(ui, WispIcon::Close, true, "Close")
                                        .clicked()
                                    {
                                        ctx.send_viewport_cmd(ViewportCommand::Close);
                                    }
                                    let (max_icon, max_tip) = if is_maximized {
                                        (WispIcon::Restore, "Restore")
                                    } else {
                                        (WispIcon::Maximize, "Maximize")
                                    };
                                    if titlebar_chrome_btn(ui, max_icon, false, max_tip).clicked() {
                                        ctx.send_viewport_cmd(ViewportCommand::Maximized(
                                            !is_maximized,
                                        ));
                                    }
                                    if titlebar_chrome_btn(
                                        ui,
                                        WispIcon::Minimize,
                                        false,
                                        "Minimize",
                                    )
                                    .clicked()
                                    {
                                        ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
                                    }

                                    // Vertical separator between capture actions and window buttons
                                    ui.add_space(8.0);
                                    let (sep_r, _) =
                                        ui.allocate_exact_size(vec2(1.0, 20.0), Sense::hover());
                                    ui.painter().line_segment(
                                        [sep_r.center_top(), sep_r.center_bottom()],
                                        Stroke::new(1.0_f32, BORDER_GRID),
                                    );
                                    ui.add_space(10.0);

                                    // Quick capture controls: [● LIVE | OFF], [● REC], [SHORT], [LONG], [SHOT], [Bookmark]
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let cfg_now = self.handle.config();
                                    let save_enabled = matches!(status.state, EngineState::Running)
                                        && status.replay_buffering;
                                    let mark_enabled = matches!(status.state, EngineState::Running);
                                    let clip_save_enabled = save_enabled
                                        && status.buffer_gop_count > 0
                                        && status.buffered_secs >= 0.5;
                                    let ui_theme = active_theme(ctx);

                                    if ui
                                        .add_enabled_ui(mark_enabled, |ui| {
                                            icon_button_styled(
                                                ui,
                                                WispIcon::BookmarkFilled,
                                                13.0,
                                                "",
                                                10.0,
                                                if mark_enabled {
                                                    ui_theme.icon_warning
                                                } else {
                                                    IconFill::solid(TEXT_LABEL)
                                                },
                                                AMBER,
                                                if mark_enabled { AMBER_BG } else { BG_CELL },
                                                Color32::from_rgb(56, 36, 12),
                                                if mark_enabled {
                                                    AMBER_BORDER
                                                } else {
                                                    BORDER_GRID
                                                },
                                                AMBER,
                                                vec2(28.0, 26.0),
                                            )
                                        })
                                        .inner
                                        .on_hover_text(format_label_with_keybind(
                                            "Add Bookmark",
                                            &cfg_now.bookmark_hotkey,
                                        ))
                                        .clicked()
                                    {
                                        (self.callbacks.on_bookmark)(&self.handle);
                                    }

                                    if icon_sharp_button(
                                        ui,
                                        WispIcon::Camera,
                                        "SHOT",
                                        false,
                                        vec2(62.0, 26.0),
                                    )
                                    .on_hover_text(format_label_with_keybind(
                                        "Take Screenshot",
                                        &cfg_now.screenshot_hotkey,
                                    ))
                                    .clicked()
                                    {
                                        (self.callbacks.on_screenshot)(&self.handle);
                                    }

                                    let quick_save_btn =
                                        |ui: &mut egui::Ui,
                                         label: String,
                                         active_fill: Color32,
                                         min_w: f32,
                                         enabled_tip: String|
                                         -> bool {
                                            ui.add_enabled(
                                                clip_save_enabled,
                                                egui::Button::new(
                                                    RichText::new(label)
                                                        .font(FontId::monospace(10.0))
                                                        .strong()
                                                        .color(if clip_save_enabled {
                                                            TEXT_WHITE
                                                        } else {
                                                            TEXT_LABEL
                                                        }),
                                                )
                                                .fill(if clip_save_enabled {
                                                    active_fill
                                                } else {
                                                    BG_CELL
                                                })
                                                .stroke(Stroke::new(
                                                    1.0_f32,
                                                    if clip_save_enabled {
                                                        INDIGO_BORDER
                                                    } else {
                                                        BORDER_GRID
                                                    },
                                                ))
                                                .corner_radius(CornerRadius::same(4))
                                                .min_size(vec2(min_w, 26.0)),
                                            )
                                            .on_hover_text(if clip_save_enabled {
                                                enabled_tip
                                            } else if let EngineState::WaitingForTarget(
                                                ref target,
                                            ) = status.state
                                            {
                                                format!(
                                                    "Waiting for {target} to open before buffering clips"
                                                )
                                            } else if save_enabled {
                                                "Buffering fresh footage after clip save..."
                                                    .to_string()
                                            } else {
                                                "Start Instant Replay to save clips".to_string()
                                            })
                                            .clicked()
                                        };

                                    let long_secs = cfg_now.effective_long_clip_secs();
                                    let long_tip = if cfg_now.save_hotkey.trim().is_empty() {
                                        format!("Save Long Clip ({})", format_mm_ss(long_secs))
                                    } else {
                                        format!(
                                            "Save Long Clip ({} · {})",
                                            format_mm_ss(long_secs),
                                            cfg_now.save_hotkey.trim()
                                        )
                                    };
                                    if quick_save_btn(
                                        ui,
                                        format!("LONG {}", format_compact_dur(long_secs)),
                                        INDIGO_TINT,
                                        70.0,
                                        long_tip,
                                    ) {
                                        (self.callbacks.on_manual_save)(&self.handle);
                                    }

                                    let short_tip = if cfg_now.short_clip_hotkey.trim().is_empty() {
                                        format!("Save Short Clip ({}s)", cfg_now.short_clip_secs)
                                    } else {
                                        format!(
                                            "Save Short Clip ({}s · {})",
                                            cfg_now.short_clip_secs,
                                            cfg_now.short_clip_hotkey.trim()
                                        )
                                    };
                                    if quick_save_btn(
                                        ui,
                                        format!("SHORT {}S", cfg_now.short_clip_secs),
                                        INDIGO_SOLID,
                                        78.0,
                                        short_tip,
                                    ) {
                                        (self.callbacks.on_short_save)(&self.handle);
                                    }

                                    // Continuous Recording toggle (`● REC` / `■ MM:SS`)
                                    let is_rec = status.is_recording;
                                    let rec_lbl = if is_rec {
                                        if status.recording_starting {
                                            "● REC…".to_string()
                                        } else {
                                            format!(
                                                "■ {}",
                                                format_rec_elapsed(status.recording_elapsed_secs)
                                            )
                                        }
                                    } else {
                                        "● REC".to_string()
                                    };
                                    let rec_key = cfg_now.record_hotkey.trim();
                                    let rec_tip = if is_rec {
                                        let mb = status.recording_bytes as f64 / (1024.0 * 1024.0);
                                        if rec_key.is_empty() {
                                            format!("Stop Continuous Recording ({mb:.1} MB written)")
                                        } else {
                                            format!(
                                                "Stop Continuous Recording ({mb:.1} MB written · {rec_key})"
                                            )
                                        }
                                    } else if rec_key.is_empty() {
                                        "Start Continuous Recording to MP4 (shares single HW encoder)".to_string()
                                    } else {
                                        format!(
                                            "Start Continuous Recording to MP4 ({rec_key} · shares single HW encoder)"
                                        )
                                    };
                                    if ui
                                        .add_sized(
                                            vec2(74.0, 26.0),
                                            egui::Button::new(
                                                RichText::new(rec_lbl)
                                                    .font(FontId::monospace(10.0))
                                                    .strong()
                                                    .color(if is_rec { TEXT_WHITE } else { CRIMSON }),
                                            )
                                            .fill(if is_rec {
                                                Color32::from_rgb(153, 27, 27)
                                            } else {
                                                CRIMSON_BG
                                            })
                                            .stroke(Stroke::new(
                                                1.0_f32,
                                                if is_rec { RED } else { CRIMSON_BORDER },
                                            ))
                                            .corner_radius(CornerRadius::same(4)),
                                        )
                                        .on_hover_text(rec_tip)
                                        .clicked()
                                    {
                                        let _ = self.handle.send(EngineCommand::ToggleRecording);
                                    }

                                    let mut mode_idx = usize::from(!status.replay_buffering);
                                    let (live_lbl, live_tone) = match &status.state {
                                        EngineState::WaitingForTarget(_)
                                            if status.replay_buffering =>
                                        {
                                            ("WAIT", SegmentTone::Amber)
                                        }
                                        EngineState::Error(_) if status.replay_buffering => {
                                            ("ERR", SegmentTone::Crimson)
                                        }
                                        _ => ("● LIVE", SegmentTone::Emerald),
                                    };
                                    if segmented_group_toned(
                                        ui,
                                        &mut mode_idx,
                                        &[
                                            (live_lbl, live_tone),
                                            ("OFF", SegmentTone::Crimson),
                                        ],
                                        52.0,
                                        26.0,
                                    ) {
                                        let cmd = if mode_idx == 0 {
                                            EngineCommand::StartReplay
                                        } else {
                                            EngineCommand::StopReplay
                                        };
                                        let _ = self.handle.send(cmd);
                                    }
                                });
                            },
                        );
                    },
                );

                // Crisp bottom border under the integrated titlebar
                ui.painter().line_segment(
                    [bar_rect.left_bottom(), bar_rect.right_bottom()],
                    Stroke::new(1.0_f32, BORDER_GRID),
                );
            });

        // ── Left Navigation Sidebar (`Home`, `Library`, `Settings` + Categorized Settings) ─
        egui::SidePanel::left("obs_sidebar")
            .exact_width(214.0)
            .resizable(false)
            .frame(
                Frame::NONE
                    .fill(BG_SURFACE)
                    .inner_margin(Margin::symmetric(12, 12)),
            )
            .show(ctx, |ui| {
                // Right hairline border
                let sr = ui.max_rect();
                ui.painter().line_segment(
                    [
                        pos2(sr.right() + 12.0, sr.top() - 12.0),
                        pos2(sr.right() + 12.0, sr.bottom() + 12.0),
                    ],
                    Stroke::new(1.0_f32, BORDER_GRID),
                );

                // Primary Main Navigation (`Home`, `Library`, `Settings`)
                if sidebar_nav_item(
                    ui,
                    WispIcon::House,
                    "Home",
                    self.main_tab == MainTab::Home,
                    None,
                    false,
                ) {
                    self.main_tab = MainTab::Home;
                }
                ui.add_space(3.0);
                let lib_count = self.clips.len() + self.screenshots.len();
                let lib_badge = (lib_count > 0).then(|| lib_count.to_string());
                if sidebar_nav_item(
                    ui,
                    WispIcon::Library,
                    "Library",
                    self.main_tab == MainTab::Library,
                    lib_badge.as_deref(),
                    false,
                ) {
                    self.main_tab = MainTab::Library;
                    self.refresh_clips();
                }
                ui.add_space(3.0);
                let has_update_badge = self.handle.updater().has_available_update();
                if paint_sidebar_row(
                    ui,
                    SidebarRowStyle::Primary,
                    Some(WispIcon::Settings),
                    None,
                    "Settings",
                    self.main_tab == MainTab::Settings,
                    None,
                    if has_update_badge {
                        SidebarPill::UpdateDot
                    } else {
                        SidebarPill::None
                    },
                ) {
                    self.main_tab = MainTab::Settings;
                }

                ui.add_space(10.0);
                obs_divider(ui);

                // Bottom-anchored compact Replay Buffer dock, optional update notice, and
                // Show overlay trigger. Reserving the footer via `TopBottomPanel::bottom` lets
                // the sub-navigation scroll area cleanly occupy the exact remaining height.
                egui::TopBottomPanel::bottom("obs_sidebar_footer")
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(Frame::NONE)
                    .show_inside(ui, |ui| {
                        self.render_sidebar_footer(ui, status);
                    });

                // Context-Aware Sub-Navigation (changes dynamically for Home / Library / Settings)
                egui::CentralPanel::default()
                    .frame(Frame::NONE)
                    .show_inside(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt(("sidebar_sub_scroll", self.main_tab as u8))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                match self.main_tab {
                                    MainTab::Home => {
                                        sidebar_section_header(ui, "OVERVIEW");
                                        let _ = sidebar_sub_item(
                                            ui,
                                            WispIcon::House,
                                            "Dashboard",
                                            true,
                                            None,
                                            false,
                                        );
                                        ui.add_space(2.0);
                                        let all_cnt = self.clips.len().to_string();
                                        if sidebar_sub_item(
                                            ui,
                                            WispIcon::Film,
                                            "All clips",
                                            false,
                                            Some(all_cnt.as_str()),
                                            false,
                                        ) {
                                            self.main_tab = MainTab::Library;
                                            self.media_sub_tab = MediaSubTab::Clips;
                                            self.library_filter = LibraryFilter::All;
                                            self.refresh_clips();
                                        }
                                        ui.add_space(2.0);
                                        let shot_cnt = self.screenshots.len().to_string();
                                        if sidebar_sub_item(
                                            ui,
                                            WispIcon::Image,
                                            "Screenshots",
                                            false,
                                            Some(shot_cnt.as_str()),
                                            false,
                                        ) {
                                            self.main_tab = MainTab::Library;
                                            self.media_sub_tab = MediaSubTab::Screenshots;
                                            self.refresh_clips();
                                        }

                                        ui.add_space(8.0);
                                        sidebar_section_header(ui, "QUICK SETTINGS");
                                        for (tab, icon, label) in [
                                            (
                                                SettingsTab::Quality,
                                                WispIcon::Sliders,
                                                "Quality & Codec",
                                            ),
                                            (SettingsTab::Audio, WispIcon::Mic, "Audio & Mic"),
                                            (SettingsTab::Keybinds, WispIcon::Terminal, "Keybinds"),
                                            (
                                                SettingsTab::Storage,
                                                WispIcon::Archive,
                                                "Storage & Buffer",
                                            ),
                                            (
                                                SettingsTab::Diagnostics,
                                                WispIcon::ShieldCheck,
                                                "Diagnostics & Logs",
                                            ),
                                        ] {
                                            if sidebar_sub_item(ui, icon, label, false, None, false)
                                            {
                                                self.main_tab = MainTab::Settings;
                                                self.settings_tab = tab;
                                                if tab == SettingsTab::Diagnostics {
                                                    self.trigger_refresh_log_tail(ui.ctx());
                                                }
                                            }
                                            ui.add_space(2.0);
                                        }
                                    }
                                    MainTab::Library => {
                                        let now = SystemTime::now();
                                        let mut sidebar_stats = self.library_sidebar_stats(now);
                                        let all_n = sidebar_stats.all_n;
                                        let today_n = sidebar_stats.today_n;
                                        let week_n = sidebar_stats.week_n;
                                        let fav_n = sidebar_stats.fav_n;
                                        let edited_n = sidebar_stats.edited_n;
                                        let shots_n = self.screenshots.len();
                                        let ui_theme = active_theme(ui.ctx());

                                        sidebar_section_header(ui, "CLIPS");
                                        for (filter, icon, tint, label, count) in [
                                            (
                                                LibraryFilter::All,
                                                WispIcon::Film,
                                                None,
                                                "All clips",
                                                all_n,
                                            ),
                                            (
                                                LibraryFilter::Today,
                                                WispIcon::Clock,
                                                None,
                                                "Today",
                                                today_n,
                                            ),
                                            (
                                                LibraryFilter::ThisWeek,
                                                WispIcon::Clock,
                                                None,
                                                "This week",
                                                week_n,
                                            ),
                                            (
                                                LibraryFilter::Favourites,
                                                WispIcon::StarFilled,
                                                Some(ui_theme.icon_warning),
                                                "Favourites",
                                                fav_n,
                                            ),
                                            (
                                                LibraryFilter::Edited,
                                                WispIcon::Scissors,
                                                None,
                                                "Edited",
                                                edited_n,
                                            ),
                                        ] {
                                            let cnt_str = count.to_string();
                                            let active = self.media_sub_tab == MediaSubTab::Clips
                                                && self.library_filter == filter;
                                            if paint_sidebar_row(
                                                ui,
                                                SidebarRowStyle::Sub,
                                                Some(icon),
                                                tint,
                                                label,
                                                active,
                                                Some(cnt_str.as_str()),
                                                SidebarPill::None,
                                            ) {
                                                self.media_sub_tab = MediaSubTab::Clips;
                                                self.library_filter = filter;
                                                self.confirm_delete_clip = None;
                                                self.renaming_folder = None;
                                            }
                                            ui.add_space(2.0);
                                        }

                                        if !sidebar_stats.detected_games.is_empty() {
                                            ui.add_space(8.0);
                                            sidebar_section_header(ui, "Games");
                                            for (game, count) in &sidebar_stats.detected_games {
                                                let filter = LibraryFilter::Game(game.clone());
                                                let cnt_str = count.to_string();
                                                let active = self.media_sub_tab
                                                    == MediaSubTab::Clips
                                                    && self.library_filter == filter;
                                                if paint_sidebar_game_row(
                                                    ui,
                                                    game,
                                                    active,
                                                    Some(cnt_str.as_str()),
                                                ) {
                                                    self.media_sub_tab = MediaSubTab::Clips;
                                                    self.library_filter = filter;
                                                    self.confirm_delete_clip = None;
                                                    self.renaming_folder = None;
                                                }
                                                ui.add_space(2.0);
                                            }
                                        }

                                        if sidebar_sub_item(
                                            ui,
                                            WispIcon::Cloud,
                                            "Cloud",
                                            self.media_sub_tab == MediaSubTab::CloudTbd,
                                            None,
                                            true,
                                        ) {
                                            self.media_sub_tab = MediaSubTab::CloudTbd;
                                            self.confirm_delete_clip = None;
                                        }
                                        ui.add_space(2.0);

                                        let shots_str = shots_n.to_string();
                                        if sidebar_sub_item(
                                            ui,
                                            WispIcon::Image,
                                            "Screenshots",
                                            self.media_sub_tab == MediaSubTab::Screenshots,
                                            Some(shots_str.as_str()),
                                            false,
                                        ) {
                                            self.media_sub_tab = MediaSubTab::Screenshots;
                                            self.confirm_delete_clip = None;
                                        }
                                        ui.add_space(2.0);
                                        ui.add_space(8.0);
                                        sidebar_section_header(ui, "CREATE");
                                        if sidebar_sub_item(
                                            ui,
                                            WispIcon::Scissors,
                                            "Clip Editor",
                                            self.media_sub_tab == MediaSubTab::EditorTbd,
                                            None,
                                            true,
                                        ) {
                                            self.media_sub_tab = MediaSubTab::EditorTbd;
                                        }
                                        ui.add_space(2.0);
                                        if sidebar_sub_item(
                                            ui,
                                            WispIcon::Clapperboard,
                                            "Montages",
                                            self.media_sub_tab == MediaSubTab::MontagesTbd,
                                            None,
                                            true,
                                        ) {
                                            self.media_sub_tab = MediaSubTab::MontagesTbd;
                                        }

                                        ui.add_space(8.0);
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                RichText::new("FOLDERS")
                                                    .font(FontId::monospace(9.5))
                                                    .strong()
                                                    .color(TEXT_LABEL),
                                            );
                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    let add_resp = icon_only_button(
                                                        ui,
                                                        if self.adding_folder {
                                                            WispIcon::Close
                                                        } else {
                                                            WispIcon::FolderPlus
                                                        },
                                                        12.0,
                                                        if self.adding_folder {
                                                            ui_theme.icon_warning
                                                        } else {
                                                            ui_theme.icon_accent
                                                        },
                                                        false,
                                                        vec2(22.0, 20.0),
                                                    )
                                                    .on_hover_text("Create a custom clip folder");
                                                    if add_resp.clicked() {
                                                        self.adding_folder = !self.adding_folder;
                                                        self.new_folder_name.clear();
                                                    }
                                                },
                                            );
                                        });
                                        ui.add_space(4.0);
                                        if self.adding_folder {
                                            let edit = ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.new_folder_name,
                                                )
                                                .hint_text("Folder name...")
                                                .font(FontId::monospace(10.5))
                                                .desired_width(ui.available_width()),
                                            );
                                            ui.add_space(3.0);
                                            let enter = edit.lost_focus()
                                                && ui.input(|i| i.key_pressed(Key::Enter));
                                            let create_clicked = ui
                                                .horizontal(|ui| {
                                                    let c = primary_mini_button(
                                                        ui,
                                                        "CREATE",
                                                        vec2(66.0, 22.0),
                                                    )
                                                    .clicked();
                                                    if sharp_button(
                                                        ui,
                                                        "CANCEL",
                                                        false,
                                                        vec2(60.0, 22.0),
                                                    )
                                                    .clicked()
                                                    {
                                                        self.adding_folder = false;
                                                        self.new_folder_name.clear();
                                                    }
                                                    c
                                                })
                                                .inner;
                                            if enter || create_clicked {
                                                let candidate =
                                                    self.new_folder_name.trim().to_string();
                                                if let Some(fid) = self.mutate_library_meta(|m| {
                                                    m.create_folder(&candidate)
                                                }) {
                                                    self.save_library_meta();
                                                    sidebar_stats = self.library_sidebar_stats(now);
                                                    self.adding_folder = false;
                                                    self.new_folder_name.clear();
                                                    self.media_sub_tab = MediaSubTab::Clips;
                                                    self.library_filter =
                                                        LibraryFilter::Folder(fid);
                                                    self.show_info_toast(
                                                        "Folder Created",
                                                        &candidate,
                                                    );
                                                } else if !candidate.is_empty() {
                                                    self.show_error_toast(
                                            "Folder Exists",
                                            &format!(
                                                "A folder named \"{candidate}\" already exists."
                                            ),
                                        );
                                                }
                                            }
                                            ui.add_space(4.0);
                                        }

                                        if sidebar_stats.folder_counts.is_empty() {
                                            ui.label(
                                                RichText::new("Click + to add custom folders")
                                                    .font(FontId::monospace(9.5))
                                                    .color(TEXT_LABEL),
                                            );
                                        } else {
                                            for (fid, fname, cnt) in &sidebar_stats.folder_counts {
                                                let cnt_str = cnt.to_string();
                                                let target_filter =
                                                    LibraryFilter::Folder(fid.clone());
                                                let active = self.media_sub_tab
                                                    == MediaSubTab::Clips
                                                    && self.library_filter == target_filter;
                                                if sidebar_sub_item(
                                                    ui,
                                                    WispIcon::Folder,
                                                    fname,
                                                    active,
                                                    Some(cnt_str.as_str()),
                                                    false,
                                                ) {
                                                    self.media_sub_tab = MediaSubTab::Clips;
                                                    self.library_filter = target_filter;
                                                    self.confirm_delete_clip = None;
                                                    self.renaming_folder = None;
                                                }
                                                ui.add_space(2.0);
                                            }
                                        }
                                    }
                                    MainTab::Settings => {
                                        sidebar_section_header(ui, "COMPANIONS");
                                        if sidebar_sub_item(
                                            ui,
                                            WispIcon::Sliders,
                                            "Extensions",
                                            self.settings_tab == SettingsTab::Extensions,
                                            None,
                                            false,
                                        ) {
                                            self.settings_tab = SettingsTab::Extensions;
                                        }
                                        ui.add_space(8.0);
                                        sidebar_section_header(ui, "RECORDING");
                                        for (tab, icon, label, is_tbd) in [
                                            (
                                                SettingsTab::Quality,
                                                WispIcon::Sliders,
                                                "Quality",
                                                false,
                                            ),
                                            (SettingsTab::Audio, WispIcon::Mic, "Audio", false),
                                            (
                                                SettingsTab::Keybinds,
                                                WispIcon::Terminal,
                                                "Keybinds",
                                                false,
                                            ),
                                            (SettingsTab::Games, WispIcon::Video, "Games", true),
                                            (
                                                SettingsTab::AutoClips,
                                                WispIcon::Zap,
                                                "Auto-clips",
                                                false,
                                            ),
                                        ] {
                                            let active = self.settings_tab == tab;
                                            if sidebar_sub_item(
                                                ui, icon, label, active, None, is_tbd,
                                            ) {
                                                self.settings_tab = tab;
                                            }
                                            ui.add_space(2.0);
                                        }

                                        ui.add_space(8.0);
                                        sidebar_section_header(ui, "STORAGE");
                                        if sidebar_sub_item(
                                            ui,
                                            WispIcon::Archive,
                                            "Storage & Buffer",
                                            self.settings_tab == SettingsTab::Storage,
                                            None,
                                            false,
                                        ) {
                                            self.settings_tab = SettingsTab::Storage;
                                        }

                                        ui.add_space(8.0);
                                        sidebar_section_header(ui, "APP SETTINGS");
                                        let app_upd_dot =
                                            self.handle.updater().has_available_update();
                                        for (tab, icon, label) in [
                                            (
                                                SettingsTab::AppSettings,
                                                WispIcon::Monitor,
                                                "App Settings",
                                            ),
                                            (
                                                SettingsTab::Diagnostics,
                                                WispIcon::ShieldCheck,
                                                "Diagnostics & Logs",
                                            ),
                                        ] {
                                            let active = self.settings_tab == tab;
                                            let pill =
                                                if tab == SettingsTab::AppSettings && app_upd_dot {
                                                    SidebarPill::UpdateDot
                                                } else {
                                                    SidebarPill::None
                                                };
                                            if paint_sidebar_row(
                                                ui,
                                                SidebarRowStyle::Sub,
                                                Some(icon),
                                                None,
                                                label,
                                                active,
                                                None,
                                                pill,
                                            ) {
                                                self.settings_tab = tab;
                                                if tab == SettingsTab::Diagnostics {
                                                    self.trigger_refresh_log_tail(ui.ctx());
                                                }
                                            }
                                            ui.add_space(2.0);
                                        }
                                    }
                                }
                                ui.add_space(6.0);
                            });
                    });
            });

        // ── Main Content Canvas (with architectural dot grid, zero inline banner clutter) ──
        // Keep padding INSIDE `main_scroll` so the floating scrollbar sits flush at the outer
        // window edge instead of floating inward like a vertical wall right next to roster cards.
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(BG_OBSIDIAN))
            .show(ctx, |ui| {
                paint_dot_grid(ui);

                // Keep Library → Clips pinned (In-App Player stays fixed on top while clips
                // scroll independently underneath); other tabs use the standard full-page scroll.
                self.sync_passive_feedback_banner(status);
                if self.main_tab == MainTab::Library && self.media_sub_tab == MediaSubTab::Clips {
                    Frame::NONE
                        .inner_margin(Margin::symmetric(18, 14))
                        .show(ui, |ui| {
                            self.render_passive_feedback_banner(ctx, ui);
                            self.render_overlay_exclusive_fs_notice(ui, status);
                            self.render_clips_tab(ui);
                        });
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("main_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            Frame::NONE
                                .inner_margin(Margin::symmetric(18, 14))
                                .show(ui, |ui| {
                                    self.render_passive_feedback_banner(ctx, ui);
                                    self.render_overlay_exclusive_fs_notice(ui, status);
                                    match self.main_tab {
                                        MainTab::Home => self.render_home_tab(ui, status),
                                        MainTab::Library => self.render_clips_tab(ui),
                                        MainTab::Settings => match self.settings_tab {
                                            SettingsTab::Extensions => {
                                                self.render_extensions_tab(ui)
                                            }
                                            SettingsTab::Quality => {
                                                self.render_quality_tab(ui, status)
                                            }
                                            SettingsTab::Audio => self.render_audio_tab(ui, status),
                                            SettingsTab::Keybinds => {
                                                self.render_hotkeys_tab(ui, status)
                                            }
                                            SettingsTab::Games => self.render_tbd_games_tab(ui),
                                            SettingsTab::AutoClips => {
                                                self.render_autoclips_tab(ui, status)
                                            }
                                            SettingsTab::Storage => {
                                                self.render_storage_tab(ui, status)
                                            }
                                            SettingsTab::AppSettings => {
                                                self.render_app_settings_tab(ui, status)
                                            }
                                            SettingsTab::Diagnostics => {
                                                self.render_diagnostics_tab(ctx, ui, status)
                                            }
                                        },
                                    }
                                    ui.add_space(16.0);
                                });
                        });
                }
            });

        self.render_discord_share_modal(ctx);
        self.render_feedback_modal(ctx);

        // In-app What's New & Patch Notes modal overlay
        if self.changelog_modal_open {
            self.render_changelog_modal(ctx, status);
        }

        // Subtle 1px architectural window frame when not maximized (crisp border on Win10 & Win11).
        if !is_maximized {
            let sr = ctx.screen_rect();
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("wisp_outer_frame"),
            ))
            .rect_stroke(
                sr.shrink(0.5),
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, Color32::from_rgb(46, 46, 62)),
                egui::StrokeKind::Inside,
            );
        }
    }

    fn render_sidebar_footer(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        ui.spacing_mut().item_spacing.y = 0.0;
        let w = ui.available_width();
        ui.add_space(4.0);

        self.render_sidebar_buffer_dock(ui, status);

        let upd_snap = self.handle.updater();
        let show_sidebar_update = matches!(
            upd_snap.phase,
            UpdaterPhase::UpdateAvailable
                | UpdaterPhase::ReadyToRestart { .. }
                | UpdaterPhase::Downloading { .. }
                | UpdaterPhase::Verifying { .. }
                | UpdaterPhase::Installing { .. }
        );
        if show_sidebar_update {
            ui.add_space(8.0);
            let (title, version_lbl, is_ready, border_col, bg_col, title_col) = match &upd_snap
                .phase
            {
                UpdaterPhase::ReadyToRestart { version } => (
                    "Restart to update".to_string(),
                    format!("v{version}"),
                    true,
                    EMERALD_BORDER,
                    EMERALD_BG,
                    EMERALD,
                ),
                UpdaterPhase::UpdateAvailable => {
                    let ver = upd_snap
                        .release
                        .as_ref()
                        .map(|r| format!("v{}", r.version))
                        .unwrap_or_default();
                    (
                        "Update available".to_string(),
                        ver,
                        false,
                        INDIGO_BORDER,
                        INDIGO_TINT,
                        TEXT_WHITE,
                    )
                }
                UpdaterPhase::Downloading {
                    version,
                    bytes_downloaded,
                    ..
                } => {
                    let lbl = match upd_snap.download_progress_pct() {
                        Some(pct) => format!("Downloading {pct}%"),
                        None => format!("Downloading {}", format_update_bytes(*bytes_downloaded)),
                    };
                    (
                        lbl,
                        format!("v{version}"),
                        false,
                        INDIGO_BORDER,
                        INDIGO_TINT,
                        TEXT_WHITE,
                    )
                }
                UpdaterPhase::Verifying { version } => (
                    "Verifying update".to_string(),
                    format!("v{version}"),
                    false,
                    EMERALD_BORDER,
                    EMERALD_BG,
                    EMERALD,
                ),
                UpdaterPhase::Installing { version } => (
                    "Installing update".to_string(),
                    format!("v{version}"),
                    false,
                    EMERALD_BORDER,
                    EMERALD_BG,
                    EMERALD,
                ),
                _ => (
                    String::new(),
                    String::new(),
                    false,
                    BORDER_GRID,
                    BG_CELL,
                    TEXT_WHITE,
                ),
            };

            let card_h = 42.0;
            let (rect, resp) = ui.allocate_exact_size(vec2(w, card_h), Sense::click());
            let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
            let fill = if resp.hovered() {
                bg_col.linear_multiply(1.18)
            } else {
                bg_col
            };
            ui.painter().rect(
                rect,
                CornerRadius::same(4),
                fill,
                Stroke::new(1.0_f32, border_col),
                egui::StrokeKind::Inside,
            );
            ui.painter().text(
                pos2(rect.left() + 10.0, rect.top() + 7.0),
                egui::Align2::LEFT_TOP,
                &title,
                FontId::proportional(11.5),
                title_col,
            );
            let ver_galley = ui.painter().layout(
                version_lbl.clone(),
                FontId::monospace(10.0),
                TEXT_SECONDARY,
                (w - 20.0).max(40.0),
            );
            ui.painter().galley(
                pos2(rect.left() + 10.0, rect.top() + 23.0),
                ver_galley,
                TEXT_SECONDARY,
            );
            let hover_tip = if is_ready {
                format!("Apply {version_lbl} and relaunch Wisp")
            } else {
                format!("Open App Settings to update ({version_lbl})")
            };
            if resp.on_hover_text(hover_tip).clicked() {
                if is_ready {
                    if let Err(err) = (self.callbacks.on_start_update_download)() {
                        self.main_tab = MainTab::Settings;
                        self.settings_tab = SettingsTab::AppSettings;
                        self.show_error_toast("Update Failed", &err);
                    }
                } else {
                    self.main_tab = MainTab::Settings;
                    self.settings_tab = SettingsTab::AppSettings;
                }
            }
            ui.add_space(8.0);
        } else {
            ui.add_space(8.0);
        }

        let overlay_hotkey = self.handle.config().overlay_hotkey.clone();
        if paint_sidebar_overlay_button(ui, w, &overlay_hotkey) {
            (self.callbacks.on_show_overlay)();
        }
    }

    fn render_overlay_exclusive_fs_notice(&mut self, ui: &mut egui::Ui, status: &EngineStatus) {
        if !should_show_overlay_exclusive_fs_notice(status, self.dismissed_overlay_fse_event_count)
        {
            return;
        }
        let mut dismiss = false;
        Frame::NONE
            .fill(AMBER_BG)
            .stroke(Stroke::new(1.0_f32, AMBER_BORDER))
            .corner_radius(CornerRadius::same(4))
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    icon_widget(ui, WispIcon::AlertTriangle, 16.0, AMBER);
                    ui.vertical(|ui| {
                        ui.set_max_width((ui.available_width() - 96.0).max(180.0));
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.label(
                            RichText::new("Game was in Exclusive Fullscreen")
                                .font(FontId::proportional(12.5))
                                .strong()
                                .color(AMBER),
                        );
                        ui.label(
                            RichText::new(
                                "Windows minimizes legacy Exclusive Fullscreen games when an anti-cheat-safe overlay opens. Switch the game to Windowed Fullscreen to use the overlay without Alt-Tabbing.",
                            )
                            .font(FontId::proportional(11.5))
                            .color(TEXT_SECONDARY),
                        );
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_sharp_button(ui, WispIcon::Close, "Dismiss", false, vec2(76.0, 26.0))
                            .clicked()
                        {
                            dismiss = true;
                        }
                    });
                });
            });
        ui.add_space(10.0);
        if dismiss {
            self.dismissed_overlay_fse_event_count = status.overlay_exclusive_fs_events;
        }
    }
}

const fn should_show_overlay_exclusive_fs_notice(
    status: &EngineStatus,
    dismissed_event_count: u64,
) -> bool {
    status.overlay_opened_over_exclusive_fullscreen
        && status.overlay_exclusive_fs_events > dismissed_event_count
}

// ── Visual Preview Cards ─────────────────────────────────────────────────────────────────────

fn render_source_preview_card(
    ui: &mut egui::Ui,
    card: &LoadedSourceCard,
    card_w: f32,
    is_selected: bool,
    is_active: bool,
) -> bool {
    let mut clicked = false;
    let border_col = if is_active && is_selected {
        EMERALD_BORDER
    } else if is_selected {
        INDIGO_BORDER
    } else {
        BORDER_GRID
    };
    let bg_col = if is_selected { INDIGO_TINT } else { BG_CELL };

    Frame::NONE
        .fill(bg_col)
        .stroke(Stroke::new(
            if is_selected { 1.5_f32 } else { 1.0_f32 },
            border_col,
        ))
        .corner_radius(CornerRadius::same(3))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            let inner_w = (card_w - 18.0).max(120.0);
            ui.vertical(|ui| {
                ui.set_width(inner_w);
                let thumb_h = (inner_w * 9.0 / 16.0).round();
                let (rect, resp) = ui.allocate_exact_size(vec2(inner_w, thumb_h), Sense::click());
                if resp.clicked() {
                    clicked = true;
                }

                let p = ui.painter();
                p.rect_filled(rect, CornerRadius::same(2), BG_OBSIDIAN);
                if let Some(ref tex) = card.texture {
                    p.image(
                        tex.id(),
                        rect,
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else {
                    p.text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "NO PREVIEW",
                        FontId::monospace(10.0),
                        TEXT_LABEL,
                    );
                }

                if resp.hovered() {
                    p.rect_stroke(
                        rect,
                        CornerRadius::same(2),
                        Stroke::new(1.5_f32, INDIGO_BORDER),
                        egui::StrokeKind::Inside,
                    );
                }

                // Active / Selected corner badge
                if is_active || is_selected {
                    let (badge_txt, badge_bg, badge_col) = if is_active {
                        ("LIVE", EMERALD_BG, EMERALD)
                    } else {
                        ("SELECTED", INDIGO_SOLID, TEXT_WHITE)
                    };
                    let badge_rect = Rect::from_min_size(
                        pos2(rect.left() + 6.0, rect.top() + 6.0),
                        vec2(if is_active { 42.0 } else { 66.0 }, 18.0),
                    );
                    p.rect_filled(badge_rect, CornerRadius::same(2), badge_bg);
                    p.text(
                        badge_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        badge_txt,
                        FontId::monospace(9.5),
                        badge_col,
                    );
                }

                ui.add_space(6.0);
                let max_chars = ((inner_w / 7.2) as usize).max(16);
                let title_resp = ui.add(
                    egui::Label::new(
                        RichText::new(truncate_label(&card.meta.title, max_chars))
                            .font(FontId::proportional(12.5))
                            .strong()
                            .color(TEXT_WHITE),
                    )
                    .sense(Sense::click()),
                );
                if title_resp.clicked() {
                    clicked = true;
                }
                ui.label(
                    RichText::new(truncate_label(&card.meta.subtitle, max_chars + 4))
                        .font(FontId::monospace(10.0))
                        .color(TEXT_LABEL),
                );
            });
        });
    clicked
}

fn render_job_progress_banner(
    ui: &mut egui::Ui,
    colors: (Color32, Color32, Color32, Color32),
    label: &str,
    pct: u32,
    cancelling: bool,
    cancel_w: f32,
    cancel_tip: Option<&str>,
) -> bool {
    let (bg, border, fg, bar_color) = colors;
    let mut cancel_clicked = false;
    Frame::NONE
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(8, 4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.spinner();
                ui.label(
                    RichText::new(label)
                        .font(FontId::monospace(9.5))
                        .strong()
                        .color(fg),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !cancelling {
                        let mut btn = icon_tinted_button(
                            ui,
                            WispIcon::Close,
                            "CANCEL",
                            CRIMSON,
                            CRIMSON,
                            CRIMSON_BG,
                            CRIMSON_BORDER,
                            vec2(cancel_w, 20.0),
                        );
                        if let Some(tip) = cancel_tip {
                            btn = btn.on_hover_text(tip);
                        }
                        if btn.clicked() {
                            cancel_clicked = true;
                        }
                    }
                    let bar_w = (ui.available_width() - 10.0).clamp(60.0, 180.0);
                    let (bar_r, _) = ui.allocate_exact_size(vec2(bar_w, 6.0), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(bar_r, CornerRadius::same(1), BG_OBSIDIAN);
                    let fill_r = Rect::from_min_size(
                        bar_r.min,
                        vec2(bar_r.width() * (pct as f32 / 100.0), bar_r.height()),
                    );
                    p.rect_filled(fill_r, CornerRadius::same(1), bar_color);
                });
            });
        });
    cancel_clicked
}

fn render_bulk_delete_confirm_buttons<'a>(
    ui: &mut egui::Ui,
    clips: impl Iterator<Item = &'a ClipEntry> + Clone,
    lib_meta: &LibraryMetadata,
    delete_all_w: f32,
) -> (Option<Vec<(PathBuf, String)>>, bool) {
    let total = clips.clone().count();
    let fav_count = clips
        .clone()
        .filter(|c| lib_meta.is_favourite(&c.name))
        .count();
    let mut delete_targets = None;
    let mut cancelled = false;
    if fav_count > 0 && fav_count < total {
        let unstarred = total - fav_count;
        if icon_tinted_button(
            ui,
            WispIcon::Trash,
            &format!("DELETE {unstarred} UNSTARRED (KEEP FAV)"),
            active_theme(ui.ctx()).icon_danger,
            CRIMSON,
            CRIMSON_BG,
            CRIMSON_BORDER,
            vec2(204.0, 22.0),
        )
        .clicked()
        {
            delete_targets = Some(
                clips
                    .clone()
                    .filter(|c| !lib_meta.is_favourite(&c.name))
                    .map(|c| (c.path.clone(), c.name.clone()))
                    .collect(),
            );
        }
    }
    if icon_tinted_button(
        ui,
        WispIcon::Trash,
        &format!("DELETE ALL {total}"),
        active_theme(ui.ctx()).icon_danger,
        CRIMSON,
        CRIMSON_BG,
        CRIMSON_BORDER,
        vec2(delete_all_w, 22.0),
    )
    .clicked()
    {
        delete_targets = Some(clips.map(|c| (c.path.clone(), c.name.clone())).collect());
    }
    if sharp_button(ui, "CANCEL", false, vec2(60.0, 22.0)).clicked() {
        cancelled = true;
    }
    (delete_targets, cancelled)
}

fn obs_slider(
    ui: &mut egui::Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    format_readout: impl FnOnce(f32) -> String,
) -> egui::Response {
    let min = *range.start();
    let max = *range.end();
    let total_w = ui.available_width();
    let readout_w = 62.0_f32;
    let slider_w = (total_w - readout_w - 10.0).max(100.0);

    ui.horizontal(|ui| {
        let (rect, mut resp) =
            ui.allocate_exact_size(vec2(slider_w, 22.0), Sense::click_and_drag());
        if (resp.dragged() || resp.clicked())
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let t = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            let next = min + t * (max - min);
            if (next - *value).abs() > f32::EPSILON {
                *value = next;
                resp.mark_changed();
            }
        }
        let readout = format_readout(*value);
        let t = ((*value - min) / (max - min).max(f32::EPSILON)).clamp(0.0, 1.0);
        let cy = rect.center().y;
        let thumb_x = rect.left() + t * rect.width();
        let p = ui.painter();
        p.line_segment(
            [pos2(rect.left(), cy), pos2(rect.right(), cy)],
            Stroke::new(2.0_f32, BORDER_GRID),
        );
        p.line_segment(
            [pos2(rect.left(), cy), pos2(thumb_x, cy)],
            Stroke::new(2.0_f32, INDIGO_BORDER),
        );
        let thumb_h = if resp.hovered() || resp.dragged() {
            14.0
        } else {
            12.0
        };
        let thumb_rect = Rect::from_center_size(pos2(thumb_x, cy), vec2(5.0, thumb_h));
        p.rect_filled(thumb_rect, CornerRadius::same(1), TEXT_WHITE);

        ui.add_space(6.0);
        let (r_rect, _) = ui.allocate_exact_size(vec2(readout_w, 22.0), Sense::hover());
        ui.painter().rect(
            r_rect,
            CornerRadius::same(2),
            BG_CELL,
            Stroke::new(1.0_f32, BORDER_GRID),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            r_rect.center(),
            egui::Align2::CENTER_CENTER,
            readout,
            FontId::monospace(11.0),
            TEXT_WHITE,
        );
        resp
    })
    .inner
}

fn paint_segmented_ticks(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    ticks: usize,
    mut tick_color: impl FnMut(usize) -> Option<Color32>,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let p = ui.painter();
    let gap = 2.0_f32;
    let tick_w = ((width - gap * (ticks.saturating_sub(1) as f32)) / ticks as f32).max(2.0);
    let unlit = Color32::from_rgb(24, 24, 34);

    for i in 0..ticks {
        let x0 = rect.left() + (i as f32) * (tick_w + gap);
        let r = Rect::from_min_size(pos2(x0, rect.top()), vec2(tick_w, height));
        let col = tick_color(i).unwrap_or(unlit);
        p.rect_filled(r, CornerRadius::ZERO, col);
    }
}

fn mini_segmented_bar(ui: &mut egui::Ui, frac: f32, ticks: usize, width: f32, height: f32) {
    let lit = ((frac.clamp(0.0, 1.0) * ticks as f32).round() as usize).min(ticks);
    paint_segmented_ticks(ui, width, height, ticks, |i| {
        (i < lit).then(|| {
            let u = i as f32 / (ticks.max(1) as f32);
            theme::lerp_color32(INDIGO_SOLID, TEXT_WHITE, u * u)
        })
    });
}

fn segmented_audio_ticks(ui: &mut egui::Ui, db: f32, active: bool, ticks: usize, height: f32) {
    let frac = ((db + 60.0) / 60.0).clamp(0.0, 1.0);
    let lit = ((frac * ticks as f32).round() as usize).min(ticks);
    let w = ui.available_width();
    paint_segmented_ticks(ui, w, height, ticks, |i| {
        (i < lit).then(|| {
            let u = i as f32 / (ticks.max(1) as f32);
            if !active {
                Color32::from_rgb(84, 84, 102)
            } else if u > 0.90 {
                RED
            } else if u > 0.78 {
                AMBER
            } else if u > 0.40 {
                EMERALD
            } else {
                INDIGO_BORDER
            }
        })
    });
}

fn full_meter_row(ui: &mut egui::Ui, label: &str, db: f32, active: bool) {
    ui.horizontal(|ui| {
        field_label(ui, label);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let db_text = if db <= -90.0 {
                "SILENT".to_string()
            } else {
                format!("{db:.0} dB")
            };
            ui.label(
                RichText::new(db_text)
                    .font(FontId::monospace(10.5))
                    .strong()
                    .color(if db > -6.0 && active {
                        AMBER
                    } else if db > -90.0 && active {
                        EMERALD
                    } else {
                        TEXT_LABEL
                    }),
            );
        });
    });
    ui.add_space(4.0);
    segmented_audio_ticks(ui, db, active, 44, 8.0);
}

fn gain_reduction_meter_row(ui: &mut egui::Ui, label: &str, gr_db: f32, max_db: f32, active: bool) {
    let clamped = gr_db.min(0.0);
    ui.horizontal(|ui| {
        field_label(ui, label);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let txt = if clamped > -0.15 {
                "0.0 dB".to_string()
            } else {
                format!("{clamped:.1} dB")
            };
            ui.label(
                RichText::new(txt)
                    .font(FontId::monospace(10.5))
                    .strong()
                    .color(if !active || clamped > -0.15 {
                        TEXT_LABEL
                    } else if clamped <= -(max_db * 0.6) {
                        RED
                    } else {
                        AMBER
                    }),
            );
        });
    });
    ui.add_space(4.0);
    let ticks = 36_usize;
    let frac = ((-clamped) / max_db.max(1.0)).clamp(0.0, 1.0);
    let lit = ((frac * ticks as f32).round() as usize).min(ticks);
    let w = ui.available_width();
    // Broadcast-style right-to-left gain reduction bar
    paint_segmented_ticks(ui, w, 6.0, ticks, |i| {
        let from_right = ticks - 1 - i;
        (active && from_right < lit).then(|| {
            let u = from_right as f32 / (ticks.max(1) as f32);
            if u > 0.65 { RED } else { AMBER }
        })
    });
}

/// Strictly vertical KPI mini cell sized to its column width — never overflows horizontally!
fn kpi_mini_cell(ui: &mut egui::Ui, label: &str, value: &str, bar_frac: f32) {
    Frame::NONE
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER_GRID))
        .corner_radius(CornerRadius::same(2))
        .inner_margin(Margin::symmetric(7, 7))
        .show(ui, |ui| {
            ui.vertical(|ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(label)
                        .font(FontId::monospace(9.5))
                        .color(TEXT_LABEL),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(value)
                        .font(FontId::proportional(14.0))
                        .strong()
                        .color(TEXT_WHITE),
                );
                ui.add_space(5.0);
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 2.5), Sense::hover());
                let p = ui.painter();
                p.rect_filled(rect, CornerRadius::ZERO, BORDER_GRID);
                let fill = Rect::from_min_size(
                    rect.min,
                    vec2(rect.width() * bar_frac.clamp(0.08, 1.0), rect.height()),
                );
                p.rect_filled(fill, CornerRadius::ZERO, INDIGO_BORDER);
            });
        });
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn decode_png_rgba(bytes: &[u8]) -> Option<(Vec<u8>, u32, u32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0_u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..info.buffer_size()].to_vec(),
        png::ColorType::Rgb => buf[..info.buffer_size()]
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        _ => return None,
    };
    Some((rgba, info.width, info.height))
}

fn build_app_icon_data() -> egui::IconData {
    if let Some((rgba, width, height)) = decode_png_rgba(WISP_LOGO_PNG_BYTES) {
        return egui::IconData {
            rgba,
            width,
            height,
        };
    }
    const W: usize = 32;
    const H: usize = 32;
    let mut px = vec![[9_u8, 9, 11, 255]; W * H];

    for y in 0..H {
        for x in 0..W {
            if !(2..W - 2).contains(&x) || !(2..H - 2).contains(&y) {
                px[y * W + x] = [99, 102, 241, 255];
            } else if x == 2 || x == W - 3 || y == 2 || y == H - 3 {
                px[y * W + x] = [24, 24, 48, 255];
            }
        }
    }
    let seg_dist = |px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32| -> f32 {
        let vx = bx - ax;
        let vy = by - ay;
        let len2 = vx * vx + vy * vy;
        let t = if len2 > 0.0 {
            (((px - ax) * vx + (py - ay) * vy) / len2).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let cx = ax + t * vx;
        let cy = ay + t * vy;
        ((px - cx) * (px - cx) + (py - cy) * (py - cy)).sqrt()
    };
    let white = [248, 248, 252, 255];
    let strokes = [
        (6.0_f32, 9.5_f32, 9.0_f32, 22.0_f32),
        (9.0, 22.0, 13.0, 14.0),
        (13.0, 14.0, 17.0, 22.0),
        (17.0, 22.0, 20.0, 9.5),
    ];
    for y in 7..=25 {
        for x in 4..=22 {
            let fx = x as f32;
            let fy = y as f32;
            let d = strokes
                .iter()
                .map(|&(ax, ay, bx, by)| seg_dist(fx, fy, ax, ay, bx, by))
                .fold(f32::INFINITY, f32::min);
            if d <= 1.45 {
                px[y * W + x] = white;
            }
        }
    }
    let emerald = [34, 197, 94, 255];
    for y in 18..=26 {
        for x in 21..=28 {
            let dx = x as f32 - 24.5;
            let dy = y as f32 - 21.5;
            if dx * dx + dy * dy <= 9.0 {
                px[y * W + x] = emerald;
            }
        }
    }

    let mut rgba = Vec::with_capacity(W * H * 4);
    for c in px {
        rgba.extend_from_slice(&c);
    }
    egui::IconData {
        rgba,
        width: W as u32,
        height: H as u32,
    }
}

fn describe_capture_target(target: &CaptureTarget) -> (&'static str, String) {
    match target {
        CaptureTarget::PrimaryMonitor => ("SCREEN", "Primary Display (Full Screen)".to_string()),
        CaptureTarget::MonitorIndex(i) => ("SCREEN", format!("Display #{}", i + 1)),
        CaptureTarget::WindowTitleContains(s) => ("WINDOW", s.clone()),
        CaptureTarget::WindowApp { .. } => ("WINDOW", target.display_label()),
    }
}

fn format_rec_elapsed(secs: f64) -> String {
    let total = secs.max(0.0).floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

fn format_compact_dur(secs: u16) -> String {
    if secs >= 60 && secs.is_multiple_of(60) {
        format!("{}M", secs / 60)
    } else {
        format!("{secs}S")
    }
}

pub(crate) fn format_label_with_keybind(label: &str, keybind: &str) -> String {
    let trimmed = keybind.trim();
    if trimmed.is_empty() {
        label.to_string()
    } else {
        format!("{label} ({trimmed})")
    }
}

fn paint_card_thumbnail(
    p: &egui::Painter,
    rect: Rect,
    texture: Option<&TextureHandle>,
    loading_text: &str,
) {
    p.rect_filled(rect, CornerRadius::same(2), BG_OBSIDIAN);
    if let Some(tex) = texture {
        p.image(
            tex.id(),
            rect,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        p.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            loading_text,
            FontId::monospace(10.0),
            TEXT_LABEL,
        );
    }
}

fn paint_card_size_badge(p: &egui::Painter, rect: Rect, size_txt: &str) {
    let badge_rect = Rect::from_min_size(
        pos2(rect.right() - 62.0, rect.bottom() - 22.0),
        vec2(56.0, 17.0),
    );
    p.rect_filled(
        badge_rect,
        CornerRadius::same(2),
        Color32::from_rgba_unmultiplied(9, 9, 11, 215),
    );
    p.text(
        badge_rect.center(),
        egui::Align2::CENTER_CENTER,
        size_txt,
        FontId::monospace(9.5),
        TEXT_WHITE,
    );
}

fn paint_sidebar_overlay_button(ui: &mut egui::Ui, width: f32, overlay_hotkey: &str) -> bool {
    let theme = active_theme(ui.ctx());
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let hovered = resp.hovered();
        p.rect(
            rect,
            CornerRadius::ZERO,
            if hovered { BG_CELL_HOVER } else { BG_OBSIDIAN },
            Stroke::new(
                1.0_f32,
                if hovered {
                    theme.border_active
                } else {
                    BORDER_GRID
                },
            ),
            egui::StrokeKind::Inside,
        );
        let label = "Show overlay";
        let font = FontId::proportional(12.0);
        let text_color = if hovered {
            TEXT_WHITE
        } else {
            theme.text_primary
        };
        let galley = p.layout_no_wrap(label.to_string(), font, text_color);
        let icon_sz = 13.0;
        let gap = 6.0;
        let content_w = icon_sz + gap + galley.size().x;
        let start_x = rect.center().x - content_w * 0.5;
        paint_icon_centered(
            p,
            ui.ctx(),
            pos2(start_x + icon_sz * 0.5, rect.center().y),
            icon_sz,
            WispIcon::Monitor,
            if hovered {
                theme.icon_on_accent
            } else {
                theme.icon_default
            },
        );
        p.galley(
            pos2(
                start_x + icon_sz + gap,
                rect.center().y - galley.size().y * 0.5,
            ),
            galley,
            text_color,
        );
    }
    resp.on_hover_text(format_label_with_keybind(
        "Show floating HUD",
        overlay_hotkey,
    ))
    .clicked()
}

fn paint_update_progress_bar(ui: &mut egui::Ui, frac: f32) {
    let w = ui.available_width().max(80.0);
    let (rect, _) = ui.allocate_exact_size(vec2(w, 5.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(3), BG_CELL);
        let fill_w = (rect.width() * frac.clamp(0.0, 1.0)).max(if frac > 0.0 { 4.0 } else { 0.0 });
        if fill_w > 0.0 {
            let fill_rect = Rect::from_min_size(rect.min, vec2(fill_w, rect.height()));
            p.rect_filled(fill_rect, CornerRadius::same(3), INDIGO_BORDER);
        }
    }
}

fn format_update_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_published_date(iso: &str) -> Option<String> {
    let trimmed = iso.trim();
    if trimmed.len() >= 10
        && trimmed.as_bytes()[4] == b'-'
        && trimmed.as_bytes()[7] == b'-'
        && trimmed[..4].bytes().all(|b| b.is_ascii_digit())
        && trimmed[5..7].bytes().all(|b| b.is_ascii_digit())
        && trimmed[8..10].bytes().all(|b| b.is_ascii_digit())
    {
        Some(trimmed[..10].to_string())
    } else {
        None
    }
}

fn release_note_badge_colors(badge: &str) -> (Color32, Color32, Color32) {
    match badge.trim().to_ascii_lowercase().as_str() {
        "new" | "added" => (EMERALD_BG, EMERALD_BORDER, EMERALD),
        "fix" | "fixed" => (AMBER_BG, AMBER_BORDER, AMBER),
        "improved" | "changed" | "perf" | "performance" => (INDIGO_TINT, INDIGO_BORDER, TEXT_WHITE),
        "windows" | "security" => (CYAN_BG, CYAN_BORDER, CYAN),
        _ => (BG_CELL, BORDER_GRID, TEXT_SECONDARY),
    }
}

fn render_release_notes_body(ui: &mut egui::Ui, entry: &ReleaseSummaryEntry) {
    if let Some(ref summary) = entry.summary
        && !summary.trim().is_empty()
    {
        ui.label(
            RichText::new(summary.trim())
                .font(FontId::proportional(13.0))
                .color(TEXT_WHITE),
        );
        ui.add_space(12.0);
    }

    if !entry.items.is_empty() {
        for (idx, item) in entry.items.iter().enumerate() {
            if idx > 0 {
                ui.add_space(7.0);
            }
            let badge_raw = if item.badge.trim().is_empty() {
                "Note"
            } else {
                item.badge.trim()
            };
            let (bg, bd, fg) = release_note_badge_colors(badge_raw);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                Frame::NONE
                    .fill(bg)
                    .stroke(Stroke::new(1.0_f32, bd))
                    .corner_radius(CornerRadius::same(3))
                    .inner_margin(Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.set_min_width(54.0);
                        ui.with_layout(
                            Layout::centered_and_justified(egui::Direction::LeftToRight),
                            |ui| {
                                ui.label(
                                    RichText::new(badge_raw.to_ascii_uppercase())
                                        .font(FontId::monospace(8.5))
                                        .strong()
                                        .color(fg),
                                );
                            },
                        );
                    });
                ui.label(
                    RichText::new(item.text.trim())
                        .font(FontId::proportional(12.0))
                        .color(TEXT_SECONDARY),
                );
            });
        }
    } else if !entry.release_notes.trim().is_empty() {
        for line in entry.release_notes.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                ui.add_space(6.0);
                continue;
            }
            if let Some(bullet) = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .or_else(|| trimmed.strip_prefix("• "))
            {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.label(
                        RichText::new("•")
                            .font(FontId::proportional(12.0))
                            .strong()
                            .color(INDIGO_BORDER),
                    );
                    ui.label(
                        RichText::new(bullet.trim())
                            .font(FontId::proportional(12.0))
                            .color(TEXT_SECONDARY),
                    );
                });
                ui.add_space(3.0);
            } else if let Some(heading) = trimmed
                .strip_prefix("### ")
                .or_else(|| trimmed.strip_prefix("## "))
            {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(heading.trim())
                        .font(FontId::proportional(12.5))
                        .strong()
                        .color(TEXT_WHITE),
                );
                ui.add_space(3.0);
            } else {
                ui.label(
                    RichText::new(trimmed)
                        .font(FontId::proportional(12.0))
                        .color(TEXT_SECONDARY),
                );
                ui.add_space(3.0);
            }
        }
    } else {
        ui.label(
            RichText::new("No detailed patch notes were provided for this release.")
                .font(FontId::proportional(12.0))
                .color(TEXT_LABEL),
        );
    }
}

fn apply_obsidian_theme_preset(ctx: &egui::Context, preset: UiThemePreset) {
    set_active_theme(ctx, UiTheme::from_preset(preset));
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_OBSIDIAN;
    visuals.window_fill = BG_SURFACE;
    visuals.extreme_bg_color = BG_CELL;
    visuals.widgets.noninteractive.bg_fill = BG_SURFACE;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_WHITE);
    visuals.widgets.inactive.bg_fill = BG_CELL;
    visuals.widgets.inactive.weak_bg_fill = BG_CELL;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_GRID);
    visuals.widgets.inactive.corner_radius = CornerRadius::same(4);
    visuals.widgets.hovered.bg_fill = BG_CELL_HOVER;
    visuals.widgets.hovered.weak_bg_fill = BG_CELL_HOVER;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, INDIGO_SOLID_HOVER);
    visuals.widgets.hovered.corner_radius = CornerRadius::same(4);
    visuals.widgets.active.bg_fill = INDIGO_TINT;
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, INDIGO_BORDER);
    visuals.widgets.active.corner_radius = CornerRadius::same(4);
    visuals.selection.bg_fill = INDIGO_TINT;
    visuals.selection.stroke = Stroke::new(1.0_f32, INDIGO_BORDER);
    ctx.set_visuals(visuals);

    // Calm, non-intrusive floating scrollbar: zero permanent vertical track wall and invisible
    // while interacting with the canvas; fades in cleanly only when hovering/dragging the far edge.
    ctx.style_mut(|style| {
        let mut scroll = egui::style::ScrollStyle::floating();
        scroll.bar_width = 7.0;
        scroll.floating_width = 3.0;
        scroll.bar_outer_margin = 2.0;
        scroll.foreground_color = true;
        scroll.dormant_background_opacity = 0.0;
        scroll.active_background_opacity = 0.0;
        scroll.interact_background_opacity = 0.14;
        scroll.dormant_handle_opacity = 0.0;
        scroll.active_handle_opacity = 0.0;
        scroll.interact_handle_opacity = 0.55;
        style.spacing.scroll = scroll;
    });
}

fn map_initial_tab(tab: InitialTab) -> (MainTab, SettingsTab) {
    match tab {
        InitialTab::Home => (MainTab::Home, SettingsTab::Quality),
        InitialTab::Library => (MainTab::Library, SettingsTab::Quality),
        InitialTab::Extensions => (MainTab::Settings, SettingsTab::Extensions),
        InitialTab::Quality => (MainTab::Settings, SettingsTab::Quality),
        InitialTab::Audio => (MainTab::Settings, SettingsTab::Audio),
        InitialTab::Hotkeys => (MainTab::Settings, SettingsTab::Keybinds),
        InitialTab::Games => (MainTab::Settings, SettingsTab::Games),
        InitialTab::AutoClips => (MainTab::Settings, SettingsTab::AutoClips),
        InitialTab::Storage => (MainTab::Settings, SettingsTab::Storage),
        InitialTab::AppSettings => (MainTab::Settings, SettingsTab::AppSettings),
        InitialTab::Diagnostics | InitialTab::Feedback => {
            (MainTab::Settings, SettingsTab::Diagnostics)
        }
    }
}

fn status_pill(
    ui: &mut egui::Ui,
    text: &str,
    bg: Color32,
    border: Color32,
    fg: Color32,
) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .font(FontId::monospace(8.5))
                .strong()
                .color(fg),
        )
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(4))
        .sense(Sense::hover()),
    )
}

fn incomplete_badge(ui: &mut egui::Ui, label: &str) {
    status_pill(ui, label, AMBER_BG, AMBER_BORDER, AMBER);
}

fn sidebar_section_header(ui: &mut egui::Ui, title: &str) {
    ui.add_space(2.0);
    ui.label(
        RichText::new(title)
            .font(FontId::monospace(9.5))
            .strong()
            .color(TEXT_LABEL),
    );
    ui.add_space(4.0);
}

#[derive(Clone, Copy)]
enum SidebarRowStyle {
    Primary,
    Sub,
}

#[derive(Clone, Copy)]
enum SidebarPill {
    None,
    Planned,
    UpdateDot,
}

#[allow(clippy::too_many_arguments)]
fn paint_sidebar_row(
    ui: &mut egui::Ui,
    style: SidebarRowStyle,
    icon: Option<WispIcon>,
    icon_fill_override: Option<IconFill>,
    label: &str,
    active: bool,
    badge: Option<&str>,
    pill: SidebarPill,
) -> bool {
    let (font, height, active_fill, icon_sz) = match style {
        SidebarRowStyle::Primary => (FontId::proportional(13.5), 32.0, INDIGO_TINT, 15.0),
        SidebarRowStyle::Sub => (FontId::monospace(11.0), 26.0, BG_CELL_HOVER, 13.0),
    };
    let w = ui.available_width().max(80.0);
    // Single full-row `allocate_exact_size(..., Sense::click())` painted directly via `Painter`
    // guarantees clicks register everywhere on the row — including directly over the text letters!
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = resp.hovered();

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let theme = active_theme(ui.ctx());
        let (fill, stroke, txt_col) = if active {
            (active_fill, INDIGO_BORDER, TEXT_WHITE)
        } else if hovered {
            (BG_CELL, BORDER_GRID, TEXT_WHITE)
        } else {
            (Color32::TRANSPARENT, Color32::TRANSPARENT, TEXT_SECONDARY)
        };
        if fill != Color32::TRANSPARENT {
            p.rect_filled(rect, CornerRadius::same(4), fill);
        }
        if stroke != Color32::TRANSPARENT {
            p.rect_stroke(
                rect,
                CornerRadius::same(4),
                Stroke::new(1.0_f32, stroke),
                egui::StrokeKind::Inside,
            );
        }

        let text_left = if let Some(ic) = icon {
            let ic_fill = icon_fill_override.unwrap_or(if active {
                theme.icon_accent
            } else if hovered {
                theme.icon_default
            } else {
                theme.icon_muted
            });
            paint_icon_centered(
                p,
                ui.ctx(),
                pos2(rect.left() + 10.0 + icon_sz * 0.5, rect.center().y),
                icon_sz,
                ic,
                ic_fill,
            );
            rect.left() + 10.0 + icon_sz + 8.0
        } else {
            rect.left() + 10.0
        };

        p.text(
            pos2(text_left, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            font,
            txt_col,
        );

        match pill {
            SidebarPill::Planned => {
                let (pill_txt, pill_w) = ("PLANNED", 48.0_f32);
                let pill_h = 15.0_f32;
                let pill_rect = Rect::from_min_size(
                    pos2(rect.right() - pill_w - 8.0, rect.center().y - pill_h * 0.5),
                    vec2(pill_w, pill_h),
                );
                p.rect_filled(pill_rect, CornerRadius::same(2), AMBER_BG);
                p.rect_stroke(
                    pill_rect,
                    CornerRadius::same(2),
                    Stroke::new(1.0_f32, AMBER_BORDER),
                    egui::StrokeKind::Inside,
                );
                p.text(
                    pill_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    pill_txt,
                    FontId::monospace(8.0),
                    AMBER,
                );
            }
            SidebarPill::UpdateDot => {
                let dot_center = pos2(rect.right() - 12.0, rect.center().y);
                p.circle_filled(
                    dot_center,
                    5.5,
                    Color32::from_rgba_unmultiplied(52, 211, 153, 55),
                );
                p.circle_filled(dot_center, 3.2, EMERALD);
            }
            SidebarPill::None => {
                if let Some(b) = badge {
                    p.text(
                        pos2(rect.right() - 10.0, rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        b,
                        FontId::monospace(10.0),
                        if active { TEXT_SECONDARY } else { TEXT_LABEL },
                    );
                }
            }
        }
    }

    resp.clicked()
}

fn paint_sidebar_game_row(
    ui: &mut egui::Ui,
    game: &str,
    active: bool,
    badge: Option<&str>,
) -> bool {
    let w = ui.available_width().max(80.0);
    let height = 26.0_f32;
    let icon_sz = 15.0_f32;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, height), Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = resp.hovered();

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (fill, stroke, txt_col) = if active {
            (BG_CELL_HOVER, INDIGO_BORDER, TEXT_WHITE)
        } else if hovered {
            (BG_CELL, BORDER_GRID, TEXT_WHITE)
        } else {
            (Color32::TRANSPARENT, Color32::TRANSPARENT, TEXT_SECONDARY)
        };
        if fill != Color32::TRANSPARENT {
            p.rect_filled(rect, CornerRadius::same(4), fill);
        }
        if stroke != Color32::TRANSPARENT {
            p.rect_stroke(
                rect,
                CornerRadius::same(4),
                Stroke::new(1.0_f32, stroke),
                egui::StrokeKind::Inside,
            );
        }

        let icon_rect = Rect::from_center_size(
            pos2(rect.left() + 10.0 + icon_sz * 0.5, rect.center().y),
            vec2(icon_sz, icon_sz),
        );
        paint_game_icon(p, ui.ctx(), icon_rect, game);

        p.text(
            pos2(rect.left() + 10.0 + icon_sz + 8.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            game,
            FontId::monospace(11.0),
            txt_col,
        );

        if let Some(b) = badge {
            p.text(
                pos2(rect.right() - 10.0, rect.center().y),
                egui::Align2::RIGHT_CENTER,
                b,
                FontId::monospace(10.0),
                if active { TEXT_WHITE } else { TEXT_LABEL },
            );
        }
    }

    resp.clicked()
}

fn sidebar_nav_item(
    ui: &mut egui::Ui,
    icon: WispIcon,
    label: &str,
    active: bool,
    badge: Option<&str>,
    is_tbd: bool,
) -> bool {
    paint_sidebar_row(
        ui,
        SidebarRowStyle::Primary,
        Some(icon),
        None,
        label,
        active,
        badge,
        if is_tbd {
            SidebarPill::Planned
        } else {
            SidebarPill::None
        },
    )
}

fn sidebar_sub_item(
    ui: &mut egui::Ui,
    icon: WispIcon,
    label: &str,
    active: bool,
    badge: Option<&str>,
    is_tbd: bool,
) -> bool {
    paint_sidebar_row(
        ui,
        SidebarRowStyle::Sub,
        Some(icon),
        None,
        label,
        active,
        badge,
        if is_tbd {
            SidebarPill::Planned
        } else {
            SidebarPill::None
        },
    )
}

fn render_roadmap_card(
    ui: &mut egui::Ui,
    title: &str,
    badge_label: &str,
    subtitle: &str,
    bullets: &[&str],
    cta_label: Option<&str>,
) -> bool {
    let mut clicked = false;
    grid_panel(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            mono_label(ui, title);
            ui.add_space(6.0);
            incomplete_badge(ui, badge_label);
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new(subtitle)
                .font(FontId::proportional(13.0))
                .color(TEXT_SECONDARY),
        );
        obs_divider(ui);
        for item in bullets {
            ui.horizontal(|ui| {
                icon_widget(
                    ui,
                    WispIcon::ChevronRight,
                    11.5,
                    active_theme(ui.ctx()).icon_warning,
                );
                ui.label(
                    RichText::new(*item)
                        .font(FontId::proportional(12.5))
                        .color(TEXT_WHITE),
                );
            });
            ui.add_space(4.0);
        }
        if let Some(cta) = cta_label {
            ui.add_space(8.0);
            if primary_mini_button(ui, cta, vec2(128.0, 28.0)).clicked() {
                clicked = true;
            }
        }
    });
    clicked
}

#[derive(Deserialize)]
struct BookmarkSidecarRead {
    #[serde(default)]
    bookmark: Vec<ClipBookmark>,
}

fn load_clip_bookmarks(mp4_path: &Path) -> Vec<ClipBookmark> {
    let Some(sidecar) = find_bookmarks_sidecar_path(mp4_path) else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(&sidecar) else {
        return Vec::new();
    };
    toml::from_str::<BookmarkSidecarRead>(&text)
        .map(|s| s.bookmark)
        .unwrap_or_default()
}

fn scan_media_dir<T>(
    dir: &Path,
    ext: &str,
    mut build: impl FnMut(PathBuf, String, u64, SystemTime) -> T,
    modified_of: impl Fn(&T) -> SystemTime,
) -> Vec<T> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut items: Vec<T> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let path = e.path();
            let matches_ext = path
                .extension()
                .and_then(|x| x.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case(ext));
            if !matches_ext {
                return None;
            }
            let meta = e.metadata().ok()?;
            let name = path.file_name()?.to_string_lossy().to_string();
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            Some(build(path, name, meta.len(), modified))
        })
        .collect();
    items.sort_by_key(|a| std::cmp::Reverse(modified_of(a)));
    items.truncate(50);
    items
}

fn scan_installed_extensions() -> Vec<wisp_ipc::DiscoveredExtension> {
    let ext_dir = dirs::data_local_dir()
        .map(|d| d.join("Wisp").join("extensions"))
        .unwrap_or_else(|| PathBuf::from("extensions"));
    wisp_ipc::discover_extensions(&ext_dir, wisp_ipc::PROTOCOL_VERSION)
}

fn scan_clips_dir(dir: &Path) -> Vec<ClipEntry> {
    let mut clips = scan_media_dir(
        dir,
        "mp4",
        |path, name, len, modified| ClipEntry {
            path,
            name,
            size_mb: len as f64 / (1024.0 * 1024.0),
            modified,
            bookmarks: Vec::new(),
        },
        |c| c.modified,
    );
    for clip in &mut clips {
        clip.bookmarks = load_clip_bookmarks(&clip.path);
    }
    clips
}

/// Backfill game metadata for older clips. New clips already write this information while saving,
/// while older libraries can recover it from the open sidecar, executable name, or clip filename.
fn hydrate_detected_game_metadata(clips: &[ClipEntry], meta: &mut LibraryMetadata) -> bool {
    let mut changed = false;
    for clip in clips {
        let existing = meta.clip_meta(&clip.name).cloned().unwrap_or_default();
        if existing.game.is_some() && existing.game_exe.is_some() {
            continue;
        }
        let sidecar = wisp_ipc::find_clip_sidecar_path(&clip.path)
            .and_then(|p| wisp_ipc::read_sidecar(&p).ok());
        let sidecar_exe = sidecar.as_ref().and_then(|s| s.game_exe.as_deref());
        let detected_exe = existing
            .game_exe
            .as_deref()
            .or(sidecar_exe)
            .map(str::to_string);
        let detected_game = existing
            .game
            .clone()
            .or_else(|| sidecar.as_ref().and_then(|s| s.game.clone()))
            .or_else(|| {
                detected_exe
                    .as_deref()
                    .and_then(detect_game_from_executable)
                    .map(str::to_string)
            })
            .or_else(|| detect_game_from_text(&clip.name).map(str::to_string));
        if detected_game.is_none() && detected_exe.is_none() {
            continue;
        }
        let mut next = existing;
        if next.game.is_none() {
            next.game = detected_game;
        }
        if next.game_exe.is_none() {
            next.game_exe = detected_exe;
        }
        if meta.clip_meta(&clip.name) != Some(&next) {
            meta.set_clip_meta(&clip.name, next);
            changed = true;
        }
    }
    changed
}

fn scan_screenshots_dir(clips_dir: &Path) -> Vec<ScreenshotEntry> {
    let dir = clips_dir.join("Screenshots");
    scan_media_dir(
        &dir,
        "png",
        |path, name, len, modified| ScreenshotEntry {
            path,
            name,
            size_kb: len as f64 / 1024.0,
            modified,
        },
        |s| s.modified,
    )
}

fn load_png_thumbnail(path: &Path, max_w: u32, max_h: u32) -> Option<PreviewImage> {
    let file = fs::File::open(path).ok()?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_len = reader.output_buffer_size()?;
    let mut buf = vec![0_u8; buf_len];
    let info = reader.next_frame(&mut buf).ok()?;
    let src_w = info.width;
    let src_h = info.height;
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let scale = (max_w as f32 / src_w as f32)
        .min(max_h as f32 / src_h as f32)
        .min(1.0);
    let dst_w = ((src_w as f32 * scale).round() as u32).max(1);
    let dst_h = ((src_h as f32 * scale).round() as u32).max(1);
    let bytes = &buf[..info.buffer_size()];

    let mut rgba = vec![0_u8; (dst_w as usize) * (dst_h as usize) * 4];
    for dy in 0..dst_h {
        let sy = ((dy as u64 * src_h as u64) / dst_h as u64) as usize;
        for dx in 0..dst_w {
            let sx = ((dx as u64 * src_w as u64) / dst_w as u64) as usize;
            let dst_off = ((dy * dst_w + dx) as usize) * 4;
            match info.color_type {
                png::ColorType::Rgba => {
                    let s = (sy * src_w as usize + sx) * 4;
                    rgba[dst_off..dst_off + 4].copy_from_slice(&bytes[s..s + 4]);
                }
                png::ColorType::Rgb => {
                    let s = (sy * src_w as usize + sx) * 3;
                    rgba[dst_off] = bytes[s];
                    rgba[dst_off + 1] = bytes[s + 1];
                    rgba[dst_off + 2] = bytes[s + 2];
                    rgba[dst_off + 3] = 255;
                }
                png::ColorType::GrayscaleAlpha => {
                    let s = (sy * src_w as usize + sx) * 2;
                    let g = bytes[s];
                    rgba[dst_off] = g;
                    rgba[dst_off + 1] = g;
                    rgba[dst_off + 2] = g;
                    rgba[dst_off + 3] = bytes[s + 1];
                }
                png::ColorType::Grayscale => {
                    let g = bytes[sy * src_w as usize + sx];
                    rgba[dst_off] = g;
                    rgba[dst_off + 1] = g;
                    rgba[dst_off + 2] = g;
                    rgba[dst_off + 3] = 255;
                }
                png::ColorType::Indexed => return None,
            }
        }
    }

    Some(PreviewImage {
        width: dst_w,
        height: dst_h,
        rgba,
    })
}

/// Apply ONLY Discord Share defaults onto a clone of the live active config without inheriting
/// unrelated unapplied edits from `self.draft` (never restarts capture or discards replay buffer).
fn apply_discord_prefs_to_config(
    active: &AppConfig,
    max_mb: u32,
    keep_original_codec: bool,
) -> Result<AppConfig, String> {
    let mut next = active.clone();
    next.discord_share_max_mb = max_mb;
    next.discord_keep_original_codec = keep_original_codec;
    next.validate().map_err(|e| e.to_string())?;
    Ok(next)
}

fn commit_discord_prefs_on_handle(
    draft: &mut AppConfig,
    handle: &EngineHandle,
    max_mb: u32,
    keep_original_codec: bool,
) -> Result<(), String> {
    let active = handle.config();
    let next = apply_discord_prefs_to_config(&active, max_mb, keep_original_codec)?;
    draft.discord_share_max_mb = max_mb;
    draft.discord_keep_original_codec = keep_original_codec;
    let _ = handle.send(EngineCommand::ApplyConfig(Box::new(next)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_clip(name: &str, bookmarks: Vec<&str>) -> ClipEntry {
        ClipEntry {
            path: PathBuf::from(name),
            name: name.to_string(),
            size_mb: 50.0,
            modified: SystemTime::UNIX_EPOCH,
            bookmarks: bookmarks
                .into_iter()
                .map(|lbl| ClipBookmark {
                    offset_secs: 10.0,
                    label: lbl.to_string(),
                    created_label: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn groups_clips_by_match_mode_and_game_cleanly() {
        let mut meta = LibraryMetadata::default();
        meta.set_clip_meta(
            "wisp_20261209_205503_valorant-3k.mp4",
            ClipEventMeta {
                game: Some("Valorant".into()),
                game_mode: None,
                map_name: None,
                tags: vec!["3K".into()],
                match_id: Some("bbd09923-c9cd-4a14-b650-696e3989c3bb".into()),
                round: None,
                vrf_offset_ms: None,
                vrf_player_slot: None,
                ..ClipEventMeta::default()
            },
        );
        meta.set_clip_meta(
            "wisp_20261209_205317_valorant-kill.mp4",
            ClipEventMeta {
                game: Some("Valorant".into()),
                game_mode: None,
                map_name: None,
                tags: vec!["KILL".into()],
                match_id: Some("bbd09923-c9cd-4a14-b650-696e3989c3bb".into()),
                round: None,
                vrf_offset_ms: None,
                vrf_player_slot: None,
                ..ClipEventMeta::default()
            },
        );
        meta.set_clip_meta(
            "wisp_20261209_211500_valorant-ace.mp4",
            ClipEventMeta {
                game: Some("Valorant".into()),
                game_mode: Some("Swiftplay".into()),
                map_name: Some("Bind".into()),
                tags: vec!["ACE".into()],
                match_id: Some("11111111-2222-3333-4444-555555555555".into()),
                round: Some(4),
                vrf_offset_ms: None,
                vrf_player_slot: None,
                ..ClipEventMeta::default()
            },
        );

        let clips = vec![
            mk_clip("wisp_20261209_211500_valorant-ace.mp4", vec!["R4 ACE"]),
            mk_clip("wisp_20261209_205503_valorant-3k.mp4", vec!["DM 3K"]),
            mk_clip("wisp_20261209_205317_valorant-kill.mp4", vec!["DM KILL"]),
            mk_clip("wisp_20261209_065906_manual.mp4", vec![]),
        ];

        let groups = build_clip_groups(&clips, &meta);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].game_badge, "VALORANT");
        assert_eq!(groups[0].title, "SWIFTPLAY · BIND");
        assert_eq!(groups[0].clips.len(), 1);
        assert_eq!(groups[0].top_tags, vec![("ACE".to_string(), 1)]);

        assert_eq!(groups[1].game_badge, "VALORANT");
        assert_eq!(groups[1].title, "DEATHMATCH");
        assert_eq!(groups[1].clips.len(), 2);
        assert!(groups[1].subtitle.contains("20:53–20:55"));
        assert!(groups[1].subtitle.contains("#bbd09923"));

        assert_eq!(groups[2].game_badge, "MANUAL");
        assert_eq!(groups[2].clips.len(), 1);
    }

    #[test]
    fn backfills_game_metadata_from_clip_filename() {
        let clips = vec![mk_clip("wisp_20261229_minecraft.mp4", vec![])];
        let mut meta = LibraryMetadata::default();
        assert!(hydrate_detected_game_metadata(&clips, &mut meta));
        assert_eq!(
            meta.clip_meta("wisp_20261229_minecraft.mp4")
                .and_then(|m| m.game.as_deref()),
            Some("Minecraft")
        );
    }

    #[test]
    fn load_clip_bookmarks_reads_canonical_and_legacy_sidecars() {
        let dir =
            std::env::temp_dir().join(format!("wisp_ui_bookmarks_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let modern_mp4 = dir.join("clip_modern.mp4");
        fs::write(&modern_mp4, b"mp4").expect("write modern mp4");
        replay_core::write_bytes_atomic(
            &replay_core::bookmarks_sidecar_path(&modern_mp4),
            "tmp",
            b"[[bookmark]]\noffset_secs = 2.5\nlabel = \"R1 KILL\"\ncreated_label = \"2026-12-30\"\n",
        )
        .expect("write canonical bookmarks");

        let legacy_mp4 = dir.join("clip_legacy.mp4");
        fs::write(&legacy_mp4, b"mp4").expect("write legacy mp4");
        fs::write(
            replay_core::legacy_bookmarks_sidecar_path(&legacy_mp4),
            "[[bookmark]]\noffset_secs = 7.0\nlabel = \"CLUTCH\"\ncreated_label = \"2026-12-30\"\n",
        )
        .expect("write legacy bookmarks");

        let modern_bms = load_clip_bookmarks(&modern_mp4);
        assert_eq!(modern_bms.len(), 1);
        assert_eq!(modern_bms[0].label, "R1 KILL");

        let legacy_bms = load_clip_bookmarks(&legacy_mp4);
        assert_eq!(legacy_bms.len(), 1);
        assert_eq!(legacy_bms[0].label, "CLUTCH");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_kill_headshot_death_assist_and_manual_timeline_markers() {
        assert_eq!(
            classify_timeline_marker("R4 KILL [HS]"),
            TimelineMarkerKind::HeadshotKill
        );
        assert_eq!(
            classify_timeline_marker("DM 3K [HS]"),
            TimelineMarkerKind::HeadshotKill
        );
        assert_eq!(
            classify_timeline_marker("R4 KILL"),
            TimelineMarkerKind::Kill
        );
        assert_eq!(classify_timeline_marker("R4 2K"), TimelineMarkerKind::Kill);
        assert_eq!(classify_timeline_marker("R4 ACE"), TimelineMarkerKind::Kill);
        assert_eq!(
            classify_timeline_marker("DM 6K (KNIFE)"),
            TimelineMarkerKind::Kill
        );
        assert_eq!(
            classify_timeline_marker("R4 DEATH"),
            TimelineMarkerKind::Death
        );
        assert_eq!(
            classify_timeline_marker("R4 ASSIST"),
            TimelineMarkerKind::Assist
        );
        assert_eq!(
            classify_timeline_marker("Bookmark #1"),
            TimelineMarkerKind::Manual
        );
    }

    #[test]
    fn formats_friendly_clip_titles_for_legacy_and_subsecond_filenames() {
        assert_eq!(
            friendly_clip_title("wisp_20261208_133508_manual.mp4"),
            "2026-12-08 13:35:08 · manual"
        );
        assert_eq!(
            friendly_clip_title("wisp_20261215_143012_456-0001_rec.mp4"),
            "2026-12-15 14:30:12 · rec"
        );
        assert_eq!(
            friendly_clip_title("wisp_20261215_143012_456-0002_rec_2.mp4"),
            "2026-12-15 14:30:12 · rec_2"
        );
        assert_eq!(
            parse_clip_date_time("wisp_20261215_143012_456-0001_rec.mp4"),
            Some(("2026-12-15".to_string(), "14:30".to_string()))
        );
    }

    #[test]
    fn single_flight_ui_diagnostics_jobs_never_block_while_summary_and_log_workers_run() {
        use std::time::Instant;

        let mut summary_job: SingleFlightJob<String> = SingleFlightJob::new();
        let mut log_job: SingleFlightJob<String> = SingleFlightJob::new();

        let (sum_enter_tx, sum_enter_rx) = mpsc::sync_channel::<()>(1);
        let (sum_rel_tx, sum_rel_rx) = mpsc::sync_channel::<()>(1);
        let (log_enter_tx, log_enter_rx) = mpsc::sync_channel::<()>(1);
        let (log_rel_tx, log_rel_rx) = mpsc::sync_channel::<()>(1);

        let t0 = Instant::now();
        assert!(
            summary_job
                .trigger(
                    "test-ui-summary",
                    move || {
                        let _ = sum_enter_tx.send(());
                        let _ = sum_rel_rx.recv_timeout(Duration::from_secs(5));
                        "=== Wisp Diagnostics Summary ===".to_string()
                    },
                    || {},
                )
                .unwrap()
        );
        assert!(
            log_job
                .trigger(
                    "test-ui-logs",
                    move || {
                        let _ = log_enter_tx.send(());
                        let _ = log_rel_rx.recv_timeout(Duration::from_secs(5));
                        "INFO scrubbed tail".to_string()
                    },
                    || {},
                )
                .unwrap()
        );
        assert!(
            t0.elapsed() < Duration::from_millis(100),
            "launching UI diagnostics workers must return immediately"
        );

        sum_enter_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        log_enter_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // While both workers are blocked mid-collection, duplicate triggers return false and
        // non-blocking UI frame polls return None immediately.
        let t_poll = Instant::now();
        assert!(!summary_job.trigger("dup", String::new, || {}).unwrap());
        assert!(!log_job.trigger("dup", String::new, || {}).unwrap());
        assert!(summary_job.poll().is_none());
        assert!(log_job.poll().is_none());
        assert!(t_poll.elapsed() < Duration::from_millis(50));

        // Release both workers and confirm completion + busy reset.
        sum_rel_tx.send(()).unwrap();
        log_rel_tx.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut got_sum = None;
        let mut got_log = None;
        while (got_sum.is_none() || got_log.is_none()) && Instant::now() < deadline {
            if got_sum.is_none() {
                got_sum = summary_job.poll();
            }
            if got_log.is_none() {
                got_log = log_job.poll();
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            got_sum,
            Some(Ok("=== Wisp Diagnostics Summary ===".to_string()))
        );
        assert_eq!(got_log, Some(Ok("INFO scrubbed tail".to_string())));
        assert!(!summary_job.is_busy());
        assert!(!log_job.is_busy());
    }

    #[test]
    fn ui_diagnostic_sanitizer_scrubs_paths_tokens_and_extracts_basenames() {
        let raw = concat!(
            r"Failed loading D:\SecretStudio\ClientA\MyEq.vst3 from \\nas01\private\share.dll ",
            "Authorization: Bearer tok_super_99 wisp_at_secret42",
        );
        let cleaned = sanitize_ui_diagnostic_text(raw);
        for leaked in [
            "SecretStudio",
            "ClientA",
            "nas01",
            "tok_super_99",
            "wisp_at_secret42",
        ] {
            assert!(
                !cleaned.contains(leaked),
                "UI diagnostic text leaked `{leaked}`: {cleaned}"
            );
        }
        assert!(cleaned.contains("[path]/MyEq.vst3"));
        assert!(cleaned.contains("Bearer [REDACTED]"));
        assert_eq!(
            ui_display_path_basename(Path::new(
                r"C:\Users\Alice\AppData\Roaming\Wisp\logs\wisp.log"
            )),
            "wisp.log"
        );
    }

    #[test]
    fn single_flight_job_suppresses_late_wake_after_teardown() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let wake_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let wake_flag = Arc::clone(&wake_called);

        let mut job: SingleFlightJob<String> = SingleFlightJob::new();
        assert_eq!(
            job.trigger(
                "wisp-diag-drop-test",
                move || {
                    let _ = started_tx.send(());
                    let _ = release_rx.recv();
                    let _ = finished_tx.send(());
                    "late summary".to_string()
                },
                move || {
                    wake_flag.store(true, std::sync::atomic::Ordering::Release);
                },
            ),
            Ok(true)
        );
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker started");

        // Simulate UI window teardown while the background job is still running.
        drop(job);
        let _ = release_tx.send(());
        finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker exited");
        // Give the worker a brief moment past `work()` to confirm `wake()` is never reached.
        thread::sleep(Duration::from_millis(25));
        assert!(
            !wake_called.load(std::sync::atomic::Ordering::Acquire),
            "egui wake/repaint callback MUST be suppressed after SingleFlightJob teardown"
        );
    }

    #[test]
    fn sidebar_buffer_helpers_format_clean_unslopped_copy_and_states() {
        let mut status = EngineStatus {
            state: EngineState::Running,
            replay_buffering: true,
            buffered_secs: 123.0,
            target_lookback_secs: 120,
            buffer_mb: 55.2,
            buffer_ram_mb: 2.0,
            buffer_disk_mb: 53.2,
            buffer_storage: BufferStorageMode::DiskLowRam,
            encoder_name: "Direct NVIDIA H.264 Encoder MFT".to_string(),
            resolution: (1920, 1080),
            target_fps: 160,
            dropped_frames: 0,
            system_audio_db: -96.0,
            mic_audio_db: -59.0,
            audio_device_name: "Speakers (HyperX Cloud II Wireless)".to_string(),
            mic_device_name: "Microphone (HyperX Cloud II Wireless)".to_string(),
            ..EngineStatus::default()
        };

        // Architectural status chip reflects live / off / init / err states cleanly.
        assert_eq!(views::home::architectural_status_chip(&status).0, "LIVE");
        status.replay_buffering = false;
        assert_eq!(views::home::architectural_status_chip(&status).0, "OFF");
        status.state = EngineState::Starting;
        assert_eq!(views::home::architectural_status_chip(&status).0, "INIT");
        status.state = EngineState::WaitingForTarget("Valorant".to_string());
        assert_eq!(views::home::architectural_status_chip(&status).0, "WAIT");
        status.state = EngineState::Error("encoder reset".to_string());
        assert_eq!(views::home::architectural_status_chip(&status).0, "ERR");
        status.state = EngineState::Running;
        status.replay_buffering = true;

        // Heatmap & size distribution compute exact buckets and percentiles from real clips.
        assert_eq!(views::home::weekday_mon0(2026, 12, 28), Some(0)); // Mon
        assert_eq!(views::home::weekday_mon0(2026, 12, 30), Some(2)); // Wed
        let now = SystemTime::now();
        let sample_clips = vec![
            ClipEntry {
                path: PathBuf::from("wisp_20261230_211500_manual.mp4"),
                name: "wisp_20261230_211500_manual.mp4".to_string(),
                size_mb: 12.0,
                modified: now,
                bookmarks: Vec::new(),
            },
            ClipEntry {
                path: PathBuf::from("wisp_20261230_214500_manual.mp4"),
                name: "wisp_20261230_214500_manual.mp4".to_string(),
                size_mb: 42.0,
                modified: now,
                bookmarks: Vec::new(),
            },
            ClipEntry {
                path: PathBuf::from("wisp_20261228_090500_manual.mp4"),
                name: "wisp_20261228_090500_manual.mp4".to_string(),
                size_mb: 88.0,
                modified: now,
                bookmarks: Vec::new(),
            },
        ];
        let hm = views::home::compute_clip_activity_heatmap(&sample_clips, now);
        assert_eq!(hm[2][21], 2);
        assert_eq!(hm[0][9], 1);
        let dist = views::home::compute_clip_size_distribution(&sample_clips);
        assert_eq!(dist.count, 3);
        // p95 = 88 MB -> auto-scales to 10 MB buckets (0..160M+) instead of clamping at 80M+.
        assert_eq!(dist.bucket_step_mb, 10);
        assert_eq!(dist.buckets[1], 1); // 10-20 MB
        assert_eq!(dist.buckets[4], 1); // 40-50 MB
        assert_eq!(dist.buckets[8], 1); // 80-90 MB
        assert!((dist.p50_mb - 42.0).abs() < 1e-6);
        assert!((dist.total_mb - 142.0).abs() < 1e-6);

        // Deduplicates codec suffix when encoder_name already mentions the active codec.
        assert_eq!(
            views::home::format_encoder_label(&status),
            "Direct NVENC H.264"
        );

        // Pipeline details live cleanly in the hover tooltip with no `·` / `|` separators.
        let tip = views::home::format_sidebar_pipeline_tooltip(&status);
        assert!(tip.contains("Encoder: Direct NVENC H.264"));
        assert!(tip.contains("Capture: 1920x1080 at 160 fps"));
        assert!(tip.contains("Storage: Disk (2 MB RAM, 53 MB disk)"));
        assert!(tip.contains("Dropped frames: 0"));
        assert!(!tip.contains('·'));
        assert!(!tip.contains('|'));

        // Audio rows keep full device names in tooltips and crisp short readouts.
        let sys = views::home::sidebar_system_audio_row(true, &status);
        assert_eq!(sys.icon, WispIcon::VolumeHigh);
        assert_eq!(sys.readout, "—");
        assert!(sys.tooltip.contains("Speakers (HyperX Cloud II Wireless)"));
        assert!(!sys.tooltip.contains('·'));

        let sys_muted = views::home::sidebar_system_audio_row(false, &status);
        assert_eq!(sys_muted.icon, WispIcon::VolumeOff);
        assert_eq!(sys_muted.readout, "Muted");

        let mic = views::home::sidebar_mic_audio_row(MicInputMode::AlwaysOn, &status);
        assert_eq!(mic.icon, WispIcon::Mic);
        assert_eq!(mic.readout, "-59 dB");
        assert!(
            mic.tooltip
                .contains("Microphone (HyperX Cloud II Wireless)")
        );
        assert!(!mic.tooltip.contains('·'));

        let mic_ptt = views::home::sidebar_mic_audio_row(MicInputMode::PushToTalk, &status);
        assert_eq!(mic_ptt.readout, "PTT");
        assert_eq!(mic_ptt.bar_frac, 0.0);

        let mic_off = views::home::sidebar_mic_audio_row(MicInputMode::Off, &status);
        assert_eq!(mic_off.icon, WispIcon::MicOff);
        assert_eq!(mic_off.readout, "Off");
    }

    fn test_ui_callbacks() -> UiCallbacks {
        UiCallbacks {
            on_manual_save: Arc::new(|_| {}),
            on_short_save: Arc::new(|_| {}),
            on_screenshot: Arc::new(|_| {}),
            on_bookmark: Arc::new(|_| {}),
            on_shell_open: Arc::new(|_| {}),
            on_reveal_in_explorer: Arc::new(|_| {}),
            on_open_url: Arc::new(|_| {}),
            on_list_audio_devices: Arc::new(|| (Vec::new(), Vec::new())),
            on_list_running_audio_apps: Arc::new(Vec::new),
            on_list_capture_sources: Arc::new(Vec::new),
            on_list_monitors: Arc::new(Vec::new),
            on_load_video_thumb: Arc::new(|_| None),
            on_open_clip_player: Arc::new(|_, _| Err("unused in test".to_string())),
            on_probe_duration: Arc::new(|_| Err("unused in test".to_string())),
            on_trim_clip: Arc::new(|_, _, _, _| Err("unused in test".to_string())),
            on_probe_clip_audio: Arc::new(|_| Err("unused in test".to_string())),
            on_scan_clip_waveforms: Arc::new(|_, _| Err("unused in test".to_string())),
            on_export_clip_remix: Arc::new(|_| Err("unused in test".to_string())),
            on_export_clip_wav: Arc::new(|_| Err("unused in test".to_string())),
            on_copy_for_discord: Arc::new(|_, _, _| Err("unused in test".to_string())),
            on_set_capture_excluded: Arc::new(|_| {}),
            on_show_overlay: Arc::new(|| {}),
            on_show_toast: Arc::new(|_| {}),
            on_sync_toast_settings: Arc::new(|_, _, _, _, _| {}),
            on_export_diagnostics: Arc::new(|| Err("unused in test".to_string())),
            on_build_diagnostics_summary: Arc::new(String::new),
            on_read_log_tail: Arc::new(String::new),
            on_launch_companion: Arc::new(|_, _, _, _| {}),
            on_check_updates: Arc::new(|_| {}),
            on_start_update_download: Arc::new(|| Ok(())),
            on_cancel_update_download: Arc::new(|| {}),
            on_scan_vst3_plugins: Arc::new(|_| Ok(Vec::new())),
            on_generate_control_token: Arc::new(|| Ok(String::new())),
            on_account_snapshot: Arc::new(AccountAddonSnapshot::default),
            on_account_sign_in: Arc::new(|| {}),
            on_account_cancel_sign_in: Arc::new(|| {}),
            on_account_refresh: Arc::new(|| {}),
            on_account_sign_out: Arc::new(|| {}),
            on_install_beta_addon: Arc::new(|| Ok(())),
            on_build_feedback_preview: Arc::new(|_| FeedbackPreviewSummary {
                payload_json: "{}".to_string(),
                snapshot_bytes: 2,
                attachment_bytes: 0,
                total_bytes: 2,
                cluster_key_preview: "capture::bug::general".to_string(),
                redaction_marker: FEEDBACK_REDACTION_MARKER.to_string(),
                install_hash_included: false,
                has_log_tail: false,
                has_crash_log: false,
                has_config_toml: false,
            }),
            on_submit_feedback: Arc::new(|_| Err("unused in test".to_string())),
            on_check_crash_prompt: Arc::new(|| None),
            on_dismiss_crash_prompt: Arc::new(|| {}),
            log_file_path: PathBuf::new(),
            ipc_poll_interval_ms: None,
        }
    }

    #[test]
    fn sidebar_footer_dock_is_compact_and_reclaims_full_main_viewer_width() {
        let mut status = EngineStatus {
            state: EngineState::Running,
            replay_buffering: true,
            buffered_secs: 123.0,
            target_lookback_secs: 120,
            buffer_mb: 55.2,
            cpu_pct: 0.5,
            ram_mb: 45.0,
            vram_mb: 107.0,
            mic_audio_db: -59.0,
            ..EngineStatus::default()
        };
        let (tx, _rx) = mpsc::sync_channel(4);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(status.clone())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        let mut app = ControlApp::new(
            handle,
            test_ui_callbacks(),
            InitialTab::Library,
            Arc::new(Mutex::new(None)),
            Arc::new(|| {}),
        );

        let ctx = egui::Context::default();
        apply_obsidian_theme_preset(&ctx, UiThemePreset::Obsidian);

        // Run two layout passes at default (1280x800) and minimum (920x580) window sizes so
        // TopBottomPanel::show_inside settles its measured height cleanly.
        for &(win_w, win_h) in &[(1280.0_f32, 800.0_f32), (920.0_f32, 580.0_f32)] {
            let mut footer_rect = Rect::NOTHING;
            let mut sidebar_rect = Rect::NOTHING;
            let mut main_rect = Rect::NOTHING;
            let mut right_rail_present = false;
            for _ in 0..2 {
                let raw = egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(win_w, win_h))),
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    app.render_app_window(ctx, &status, true);
                    footer_rect =
                        egui::panel::PanelState::load(ctx, egui::Id::new("obs_sidebar_footer"))
                            .map(|s| s.rect)
                            .unwrap_or(Rect::NOTHING);
                    sidebar_rect = egui::panel::PanelState::load(ctx, egui::Id::new("obs_sidebar"))
                        .map(|s| s.rect)
                        .unwrap_or(Rect::NOTHING);
                    right_rail_present =
                        egui::panel::PanelState::load(ctx, egui::Id::new("obs_right_rail"))
                            .is_some()
                            || egui::panel::PanelState::load(
                                ctx,
                                egui::Id::new("obs_right_rail_collapsed"),
                            )
                            .is_some();
                    main_rect = ctx.available_rect();
                });
            }

            assert!(
                !right_rail_present,
                "right telemetry sidebar must be completely removed at {win_w}x{win_h}"
            );
            // Footer sits anchored at the bottom of the 214 px left sidebar with a compact height (< 195 px).
            assert!(
                footer_rect.height() > 140.0 && footer_rect.height() <= 195.0,
                "expected compact footer height at {win_w}x{win_h}, got {}",
                footer_rect.height()
            );
            assert!(
                footer_rect.width() <= 214.0 && footer_rect.bottom() <= sidebar_rect.bottom() + 1.0,
                "footer must stay inside left sidebar bounds, footer={footer_rect:?}, sidebar={sidebar_rect:?}"
            );
            // Sub-navigation above the footer retains ample vertical space even at min window height.
            let sub_nav_avail_h = footer_rect.top() - (sidebar_rect.top() + 145.0);
            assert!(
                sub_nav_avail_h >= 180.0,
                "expected >= 180 px sub-nav height above footer at {win_w}x{win_h}, got {sub_nav_avail_h}"
            );
            // Right telemetry sidebar is completely gone, giving the main viewer full remaining width.
            assert!(
                (main_rect.width() - (win_w - 214.0)).abs() <= 2.0,
                "main viewer should span full width minus 214 px left sidebar at {win_w}x{win_h}, got {}",
                main_rect.width()
            );
        }

        // Verify active continuous recording adds only a slim strip without blowing up height.
        status.is_recording = true;
        status.recording_elapsed_secs = 83.0;
        status.recording_bytes = 42 * 1024 * 1024;
        let mut rec_footer_rect = Rect::NOTHING;
        for _ in 0..2 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                app.render_app_window(ctx, &status, true);
                rec_footer_rect =
                    egui::panel::PanelState::load(ctx, egui::Id::new("obs_sidebar_footer"))
                        .map(|s| s.rect)
                        .unwrap_or(Rect::NOTHING);
            });
        }
        assert!(
            rec_footer_rect.height() <= 230.0,
            "recording footer height should remain compact, got {}",
            rec_footer_rect.height()
        );

        // Also render the upgraded Home dashboard (hero card + heatmap + distribution) headlessly.
        app.main_tab = MainTab::Home;
        app.mutate_clips(|clips| {
            clips.push(ClipEntry {
                path: PathBuf::from("wisp_20261230_211500_manual.mp4"),
                name: "wisp_20261230_211500_manual.mp4".to_string(),
                size_mb: 24.5,
                modified: SystemTime::now(),
                bookmarks: Vec::new(),
            });
        });
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            app.render_app_window(ctx, &status, true);
        });
    }

    #[test]
    fn panicking_discord_worker_disconnect_clears_busy_state_instead_of_hanging() {
        let (tx, rx) = mpsc::channel::<Result<DiscordShareResult, String>>();
        let mut job = Some(ActiveDiscordShare {
            clip_path: PathBuf::from("clip.mp4"),
            clip_name: "clip.mp4".to_string(),
            max_mb: 10,
            progress_pct: Arc::new(AtomicU32::new(10)),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            rx,
        });

        // While worker is still running, poll returns None and keeps job active.
        assert!(take_completed_worker_result(&mut job, |j| &j.rx, "worker panicked").is_none());
        assert!(job.is_some());

        // Simulate worker thread panicking before sending a result (dropping `tx`).
        let handle = thread::spawn(move || {
            let _sender = tx;
            panic!("simulated worker panic");
        });
        assert!(handle.join().is_err());

        // Polling must surface Err (never None) so `poll_discord_share` clears the job!
        let polled = take_completed_worker_result(&mut job, |j| &j.rx, "worker panicked");
        assert!(matches!(polled, Some(Err(ref msg)) if msg == "worker panicked"));
    }

    #[test]
    fn discord_prefs_live_commit_preserves_active_capture_settings_and_ignores_dirty_draft() {
        let mut active = AppConfig::default();
        active.replay.fps = 60;
        active.replay.bitrate_mbps = 35;
        active.discord_share_max_mb = 10;
        active.discord_keep_original_codec = false;

        let (tx, rx) = mpsc::sync_channel(4);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(active.clone())),
        );

        // Simulate unapplied encoder edits sitting in `self.draft` while user changes Discord cap.
        let mut draft = active.clone();
        draft.replay.fps = 120;
        draft.replay.bitrate_mbps = 80;

        commit_discord_prefs_on_handle(&mut draft, &handle, 50, true)
            .expect("valid Discord prefs update");

        let submitted = match rx.try_recv().expect("ApplyConfig command queued") {
            EngineCommand::ApplyConfig(cfg) => *cfg,
            other => panic!("expected ApplyConfig, got {other:?}"),
        };
        assert_eq!(submitted.discord_share_max_mb, 50);
        assert!(submitted.discord_keep_original_codec);
        // Must NOT inherit unapplied draft capture/encoder changes (which would restart capture).
        assert_eq!(submitted.replay.fps, 60);
        assert_eq!(submitted.replay.bitrate_mbps, 35);
        // Draft updates its Discord prefs while keeping unapplied encoder edits intact.
        assert_eq!(draft.discord_share_max_mb, 50);
        assert!(draft.discord_keep_original_codec);
        assert_eq!(draft.replay.fps, 120);
        assert_eq!(draft.replay.bitrate_mbps, 80);

        // Invalid Discord cap must be rejected without sending a command or mutating draft.
        assert!(commit_discord_prefs_on_handle(&mut draft, &handle, 0, false).is_err());
        assert!(rx.try_recv().is_err());
        assert_eq!(draft.discord_share_max_mb, 50);
        assert!(draft.discord_keep_original_codec);
    }

    #[test]
    fn updater_ui_helpers_format_bytes_and_dates_cleanly() {
        assert_eq!(format_update_bytes(512), "512 B");
        assert_eq!(format_update_bytes(10 * 1024), "10 KB");
        assert_eq!(format_update_bytes(15 * 1024 * 1024), "15.0 MB");
        assert_eq!(
            format_published_date("2026-12-22T12:00:00Z").as_deref(),
            Some("2026-12-22")
        );
        assert_eq!(format_published_date("invalid"), None);
    }

    #[test]
    fn overlay_exclusive_fs_notice_respects_dismiss_retrigger_and_clear() {
        let mut st = EngineStatus::default();
        assert!(!should_show_overlay_exclusive_fs_notice(&st, 0));

        st.overlay_opened_over_exclusive_fullscreen = true;
        st.overlay_exclusive_fs_events = 1;
        assert!(should_show_overlay_exclusive_fs_notice(&st, 0));
        // Dismissing at count 1 hides until a newer Exclusive Fullscreen open occurs.
        assert!(!should_show_overlay_exclusive_fs_notice(&st, 1));

        // Pressing Alt+X again while Exclusive Fullscreen is foreground re-shows the notice.
        st.overlay_exclusive_fs_events = 2;
        assert!(should_show_overlay_exclusive_fs_notice(&st, 1));

        // Opening the HUD cleanly clears the notice regardless of count.
        st.overlay_opened_over_exclusive_fullscreen = false;
        assert!(!should_show_overlay_exclusive_fs_notice(&st, 1));
    }

    struct StubPlayerSession {
        path: PathBuf,
        duration_secs: f64,
    }

    impl ClipPlayerSession for StubPlayerSession {
        fn snapshot(&self) -> replay_core::PlayerSnapshot {
            replay_core::PlayerSnapshot {
                path: self.path.clone(),
                duration_secs: self.duration_secs,
                position_secs: 0.0,
                width: 1920,
                height: 1080,
                is_playing: true,
                has_audio: true,
                volume: 1.0,
                muted: false,
                playback_speed: 1.0,
                error: None,
                frame_seq: 1,
            }
        }
        fn take_latest_frame(&self, _last_seen_seq: u64) -> Option<(u64, f64, PreviewImage)> {
            None
        }
        fn set_playing(&self, _playing: bool) {}
        fn seek(&self, _secs: f64) {}
        fn set_volume(&self, _volume: f32) {}
        fn set_muted(&self, _muted: bool) {}
        fn set_loop_range(&self, _range: Option<(f64, f64)>) {}
        fn set_playback_speed(&self, _speed: f32) {}
    }

    fn make_test_control_app() -> ControlApp {
        let cfg = AppConfig {
            clips_dir: PathBuf::from("nonexistent_wisp_ui_cache_test_dir"),
            ..AppConfig::default()
        };
        let (tx, _rx) = mpsc::sync_channel(4);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(cfg.clone())),
        );
        let mut app = ControlApp::new(
            handle,
            test_ui_callbacks(),
            InitialTab::Library,
            Arc::new(Mutex::new(None)),
            Arc::new(|| {}),
        );
        app.last_clips_scan_dir = Some(cfg.clips_dir);
        app.replace_clips(Vec::new());
        app.replace_library_meta(LibraryMetadata::default());
        app.library_meta_load_error = None;
        app
    }

    #[test]
    fn clip_library_cache_hits_on_playback_frames_and_invalidates_on_mutations() {
        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut app = make_test_control_app();

        let make_clip = |name: &str, age_secs: u64| ClipEntry {
            path: PathBuf::from(format!("clips/{name}")),
            name: name.to_string(),
            size_mb: 25.0,
            modified: base_time - Duration::from_secs(age_secs),
            bookmarks: Vec::new(),
        };

        app.replace_clips(vec![
            make_clip("wisp_20261230_200000_val.mp4", 60),
            make_clip("wisp_20261230_190000_cs2_trim.mp4", 3600),
            make_clip("wisp_20261220_180000_old.mp4", 10 * 24 * 3600),
        ]);
        app.mutate_library_meta(|m| {
            m.set_clip_meta(
                "wisp_20261230_200000_val.mp4",
                ClipEventMeta {
                    game: Some("Valorant".into()),
                    match_id: Some("match-1".into()),
                    ..ClipEventMeta::default()
                },
            );
            m.set_clip_meta(
                "wisp_20261230_190000_cs2_trim.mp4",
                ClipEventMeta {
                    game: Some("Counter-Strike 2".into()),
                    match_id: Some("match-2".into()),
                    ..ClipEventMeta::default()
                },
            );
        });

        // 1. Repeated playback frames with unchanged state must return the exact same Arc (cache hit).
        let v1 = app.clip_library_view(base_time);
        let v2 = app.clip_library_view(base_time + Duration::from_millis(7));
        assert!(
            Arc::ptr_eq(&v1, &v2),
            "expected cache hit across playback frames"
        );
        assert_eq!(v1.visible_clips.len(), 3);
        assert_eq!(v1.clip_groups.len(), 3);

        // Verify O(1) prev/next lookup index matches visible_clips order.
        for (idx, clip) in v1.visible_clips.iter().enumerate() {
            assert_eq!(v1.visible_index_by_path.get(&clip.path), Some(&idx));
        }

        // 2. Group-mode toggle invalidates and skips group building in flat mode.
        app.library_group_by_match = false;
        let v_flat = app.clip_library_view(base_time);
        assert!(!Arc::ptr_eq(&v1, &v_flat));
        assert_eq!(v_flat.visible_clips.len(), 3);
        assert!(v_flat.clip_groups.is_empty());
        app.library_group_by_match = true;

        // 3. Favourite mutation invalidates Favourites filter and sidebar stats (even without save).
        app.library_filter = LibraryFilter::Favourites;
        let fav_empty = app.clip_library_view(base_time);
        assert!(fav_empty.visible_clips.is_empty());

        app.mutate_library_meta(|m| {
            m.toggle_favourite("wisp_20261230_200000_val.mp4");
        });
        let fav_one = app.clip_library_view(base_time);
        assert!(!Arc::ptr_eq(&fav_empty, &fav_one));
        assert_eq!(fav_one.visible_clips.len(), 1);
        assert_eq!(
            fav_one.visible_clips[0].name,
            "wisp_20261230_200000_val.mp4"
        );

        // 4. Folder mutation invalidates Folder filter.
        let fid = app
            .mutate_library_meta(|m| m.create_folder("Clutch"))
            .expect("create folder");
        app.mutate_library_meta(|m| {
            m.set_clip_folder("wisp_20261230_190000_cs2_trim.mp4", Some(&fid));
        });
        app.library_filter = LibraryFilter::Folder(fid.clone());
        let folder_view = app.clip_library_view(base_time);
        assert_eq!(folder_view.visible_clips.len(), 1);
        assert_eq!(
            folder_view.visible_clips[0].name,
            "wisp_20261230_190000_cs2_trim.mp4"
        );

        // 5. Game metadata mutation invalidates Game filter.
        app.library_filter = LibraryFilter::Game("Valorant".to_string());
        let val_before = app.clip_library_view(base_time);
        assert_eq!(val_before.visible_clips.len(), 1);
        app.mutate_library_meta(|m| {
            m.set_clip_meta(
                "wisp_20261220_180000_old.mp4",
                ClipEventMeta {
                    game: Some("Valorant".into()),
                    ..ClipEventMeta::default()
                },
            );
        });
        let val_after = app.clip_library_view(base_time);
        assert_eq!(val_after.visible_clips.len(), 2);

        // 6. Add & delete clip invalidates cache and updates visible_index_by_path.
        app.library_filter = LibraryFilter::All;
        let all_before = app.clip_library_view(base_time);
        app.mutate_clips(|clips| {
            clips.push(make_clip("wisp_20261230_210000_new.mp4", 10));
        });
        let all_added = app.clip_library_view(base_time);
        assert!(!Arc::ptr_eq(&all_before, &all_added));
        assert_eq!(all_added.visible_clips.len(), 4);
        assert_eq!(
            all_added
                .visible_index_by_path
                .get(&PathBuf::from("clips/wisp_20261230_210000_new.mp4")),
            Some(&3)
        );
        app.mutate_clips(|clips| {
            clips.remove(1);
        });
        let all_deleted = app.clip_library_view(base_time);
        assert_eq!(all_deleted.visible_clips.len(), 3);
        assert!(
            !all_deleted
                .visible_index_by_path
                .contains_key(&PathBuf::from("clips/wisp_20261230_190000_cs2_trim.mp4"))
        );

        // 7. Time-window filter (`Today`) hits cache before expiry and invalidates right at expiry.
        app.library_filter = LibraryFilter::Today;
        let today_a = app.clip_library_view(base_time);
        let today_b = app.clip_library_view(base_time + Duration::from_secs(10));
        assert!(Arc::ptr_eq(&today_a, &today_b));
        assert_eq!(today_a.visible_clips.len(), 2);
        // Advance past the 24h window for the 60s-old clip (which expires at base_time + 24h - 60s).
        let after_expiry = base_time + Duration::from_secs(24 * 3600 - 30);
        let today_c = app.clip_library_view(after_expiry);
        assert!(!Arc::ptr_eq(&today_a, &today_c));
        assert_eq!(today_c.visible_clips.len(), 1);
        assert_eq!(
            today_c.visible_clips[0].name,
            "wisp_20261230_210000_new.mp4"
        );

        // 8. Cross-check every filter variant against legacy `LibraryFilter::matches` semantics.
        for filter in [
            LibraryFilter::All,
            LibraryFilter::Today,
            LibraryFilter::ThisWeek,
            LibraryFilter::Favourites,
            LibraryFilter::Edited,
            LibraryFilter::Game("valorant".into()),
            LibraryFilter::Folder(fid),
        ] {
            app.library_filter = filter.clone();
            let cached = app.clip_library_view(base_time);
            let expected: Vec<String> = app
                .clips
                .iter()
                .filter(|c| filter.matches(c, base_time, &app.library_meta))
                .map(|c| c.name.clone())
                .collect();
            let actual: Vec<String> = cached
                .visible_clips
                .iter()
                .map(|c| c.name.clone())
                .collect();
            assert_eq!(actual, expected, "filter mismatch for {filter:?}");
        }

        // 9. Sidebar stats cache hits on steady frames and invalidates on metadata/time changes.
        let s1 = app.library_sidebar_stats(base_time);
        let s2 = app.library_sidebar_stats(base_time + Duration::from_secs(5));
        assert!(Arc::ptr_eq(&s1, &s2));
        assert_eq!(s1.all_n, 3);
        assert_eq!(s1.today_n, 2);
        assert_eq!(s1.fav_n, 1);
        assert_eq!(s1.detected_games, vec![("Valorant".to_string(), 2)]);
        let s_expired = app.library_sidebar_stats(after_expiry);
        assert!(!Arc::ptr_eq(&s1, &s_expired));
        assert_eq!(s_expired.today_n, 1);
    }

    #[test]
    fn timeline_marker_cache_preserves_indices_staggering_duplicates_and_invalidates() {
        let mk_bm = |offset_secs: f64, label: &str| ClipBookmark {
            offset_secs,
            label: label.to_string(),
            created_label: "2026-12-30".to_string(),
        };
        let path_a = PathBuf::from("clips/clip_a.mp4");
        let path_b = PathBuf::from("clips/clip_b.mp4");
        let bookmarks = vec![
            mk_bm(30.0, "R4 KILL [HS]"),  // orig_idx 0
            mk_bm(10.0, "R2 DEATH"),      // orig_idx 1 (duplicate timestamp)
            mk_bm(10.0, "R2 ASSIST"),     // orig_idx 2 (duplicate timestamp)
            mk_bm(-5.0, "CLAMPED EARLY"), // orig_idx 3 -> norm_x 0.0
            mk_bm(90.0, "CLAMPED LATE"),  // orig_idx 4 -> norm_x 1.0
        ];

        let mut preview = ActiveClipPreview::new(
            path_a.clone(),
            "clip_a.mp4".to_string(),
            bookmarks,
            Box::new(StubPlayerSession {
                path: path_a.clone(),
                duration_secs: 60.0,
            }),
        );

        // First call builds cache; subsequent playback frames hit without rebuilding.
        let first_ptr = {
            let m = preview.timeline_markers(60.0);
            assert_eq!(m.len(), 5);
            // Sorted by norm_x ascending, preserving original bookmark indices & duplicate order.
            assert_eq!(
                m.iter().map(|x| x.orig_idx).collect::<Vec<_>>(),
                vec![3, 1, 2, 0, 4]
            );
            assert_eq!(m[0].norm_x, 0.0);
            assert!((m[1].norm_x - (10.0 / 60.0)).abs() < 1e-6);
            assert!((m[2].norm_x - (10.0 / 60.0)).abs() < 1e-6);
            assert_eq!(m[1].kind, TimelineMarkerKind::Death);
            assert_eq!(m[2].kind, TimelineMarkerKind::Assist);
            assert_eq!(m[3].kind, TimelineMarkerKind::HeadshotKill);
            assert_eq!(m[4].norm_x, 1.0);
            m.as_ptr()
        };
        assert_eq!(preview.timeline_markers_cache.rebuilds, 1);

        let second_ptr = preview.timeline_markers(60.0).as_ptr();
        assert_eq!(
            first_ptr, second_ptr,
            "steady playback must hit marker cache"
        );
        assert_eq!(preview.timeline_markers_cache.rebuilds, 1);

        // Duplicate timestamps & nearby markers stagger across row 0 and row 1 deterministically.
        let mut last_r0 = f32::NEG_INFINITY;
        let mut last_r1 = f32::NEG_INFINITY;
        let bar_w = 600.0_f32;
        let rows: Vec<bool> = preview
            .timeline_markers(60.0)
            .iter()
            .map(|m| timeline_marker_row_stagger(m.norm_x * bar_w, &mut last_r0, &mut last_r1))
            .collect();
        // orig_idx 1 (x=100) -> row 0, orig_idx 2 (duplicate x=100) -> row 1.
        assert_eq!(rows, vec![false, false, true, false, false]);

        // Duration change (e.g. decoder update or entering trim mode with probed duration) rebuilds.
        {
            let m_trim = preview.timeline_markers(40.0);
            assert!((m_trim[1].norm_x - 0.25).abs() < 1e-6);
            assert!((m_trim[3].norm_x - 0.75).abs() < 1e-6);
        }
        assert_eq!(preview.timeline_markers_cache.rebuilds, 2);

        // Bookmark edit invalidates cache and updates sorted layout.
        preview.mutate_bookmarks(|bms| {
            bms[0].offset_secs = 2.0;
            bms[0].label = "SPIKE DEFUSED".to_string();
        });
        {
            let m_edited = preview.timeline_markers(40.0);
            assert_eq!(
                m_edited.iter().map(|x| x.orig_idx).collect::<Vec<_>>(),
                vec![3, 0, 1, 2, 4]
            );
            assert_eq!(m_edited[1].kind, TimelineMarkerKind::SpikeDefused);
            assert!(m_edited[1].hover_text.contains("SPIKE DEFUSED"));
        }
        assert_eq!(preview.timeline_markers_cache.rebuilds, 3);

        // Switching clip path invalidates cache even with identical duration and rev.
        preview.path = path_b;
        let _ = preview.timeline_markers(40.0);
        assert_eq!(preview.timeline_markers_cache.rebuilds, 4);

        // Zero / non-finite duration returns empty slice safely.
        assert!(preview.timeline_markers(0.0).is_empty());
        assert!(preview.timeline_markers(f32::NAN).is_empty());
    }

    #[test]
    fn pinned_player_preserves_prev_next_lookup_and_trim_mode_marker_invalidation() {
        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut app = make_test_control_app();
        let path_0 = PathBuf::from("clips/wisp_20261230_200000_first.mp4");
        let path_1 = PathBuf::from("clips/wisp_20261230_200100_second.mp4");
        let path_2 = PathBuf::from("clips/wisp_20261230_200200_third.mp4");
        let bms_1 = vec![
            ClipBookmark {
                offset_secs: 25.0,
                label: "R4 KILL [HS]".to_string(),
                created_label: "2026-12-30".to_string(),
            },
            ClipBookmark {
                offset_secs: 10.0,
                label: "R2 KILL".to_string(),
                created_label: "2026-12-30".to_string(),
            },
        ];
        app.replace_clips(vec![
            ClipEntry {
                path: path_0.clone(),
                name: "wisp_20261230_200000_first.mp4".to_string(),
                size_mb: 20.0,
                modified: base_time,
                bookmarks: Vec::new(),
            },
            ClipEntry {
                path: path_1.clone(),
                name: "wisp_20261230_200100_second.mp4".to_string(),
                size_mb: 20.0,
                modified: base_time,
                bookmarks: bms_1.clone(),
            },
            ClipEntry {
                path: path_2.clone(),
                name: "wisp_20261230_200200_third.mp4".to_string(),
                size_mb: 20.0,
                modified: base_time,
                bookmarks: Vec::new(),
            },
        ]);
        app.active_preview = Some(ActiveClipPreview::new(
            path_1.clone(),
            "wisp_20261230_200100_second.mp4".to_string(),
            bms_1,
            Box::new(StubPlayerSession {
                path: path_1.clone(),
                duration_secs: 50.0,
            }),
        ));

        let ctx = egui::Context::default();
        apply_obsidian_theme_preset(&ctx, UiThemePreset::Obsidian);

        // Render two playback frames in normal mode: cache builds once and hits on frame 2.
        let cached_view = app.clip_library_view(base_time);
        assert_eq!(cached_view.visible_index_by_path.get(&path_0), Some(&0));
        assert_eq!(cached_view.visible_index_by_path.get(&path_1), Some(&1));
        assert_eq!(cached_view.visible_index_by_path.get(&path_2), Some(&2));
        for _ in 0..2 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.render_pinned_clip_player(ui, &cached_view, 700.0, true);
                });
            });
        }
        {
            let p = app.active_preview.as_ref().expect("preview active");
            assert_eq!(p.timeline_markers_cache.rebuilds, 1);
            assert!((p.timeline_markers_cache.markers[0].norm_x - 0.2).abs() < 1e-6);
            assert!((p.timeline_markers_cache.markers[1].norm_x - 0.5).abs() < 1e-6);
        }

        // Entering trim mode with a different probed duration invalidates and recomputes marker layout.
        app.trim_modal = Some(TrimModalState {
            path: path_1,
            duration_secs: 40.0,
            start_secs: 5.0,
            end_secs: 35.0,
            active_drag: None,
        });
        for _ in 0..2 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 800.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.render_pinned_clip_player(ui, &cached_view, 700.0, true);
                });
            });
        }
        {
            let p = app.active_preview.as_ref().expect("preview active");
            assert_eq!(p.timeline_markers_cache.rebuilds, 2);
            assert!((p.timeline_markers_cache.markers[0].norm_x - 0.25).abs() < 1e-6);
            assert!((p.timeline_markers_cache.markers[1].norm_x - 0.625).abs() < 1e-6);
        }
    }

    fn make_test_control_app_in_dir(dir: PathBuf) -> ControlApp {
        let cfg = AppConfig {
            clips_dir: dir.clone(),
            ..AppConfig::default()
        };
        let (tx, _rx) = mpsc::sync_channel(4);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(cfg)),
        );
        let mut app = ControlApp::new(
            handle,
            test_ui_callbacks(),
            InitialTab::Library,
            Arc::new(Mutex::new(None)),
            Arc::new(|| {}),
        );
        app.last_clips_scan_dir = Some(dir);
        app
    }

    #[test]
    fn structural_o1_fingerprints_detect_mutations_even_without_rev_bump() {
        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mk_bm = |t: f64, label: &str| ClipBookmark {
            offset_secs: t,
            label: label.to_string(),
            created_label: "2026-12-30".to_string(),
        };

        // 1. CachedTimelineMarkers O(1) structural guard catches edited bookmarks even with stale rev=0.
        let path = PathBuf::from("clips/guard.mp4");
        let mut cache = CachedTimelineMarkers::default();
        let mut bms = vec![mk_bm(5.0, "R1 KILL"), mk_bm(15.0, "R2 DEATH")];
        let _ = cache.get_or_build(&path, &bms, 0, 60.0);
        assert_eq!(cache.rebuilds, 1);

        // Mutate endpoint label & offset WITHOUT bumping bookmarks_rev (stays 0).
        bms[1].offset_secs = 22.0;
        bms[1].label = "R2 ACE".to_string();
        {
            let rebuilt = cache.get_or_build(&path, &bms, 0, 60.0);
            assert!((rebuilt[1].norm_x - (22.0 / 60.0)).abs() < 1e-6);
            assert!(rebuilt[1].hover_text.contains("R2 ACE"));
        }
        assert_eq!(
            cache.rebuilds, 2,
            "O(1) bookmark fingerprint must invalidate even on unchanged rev"
        );

        // 2. TrackedClips fingerprint reacts to count, endpoint path, size, and bookmark changes.
        let mut tracked_clips = TrackedClips::new(vec![ClipEntry {
            path: PathBuf::from("clips/a.mp4"),
            name: "a.mp4".into(),
            size_mb: 10.0,
            modified: base_time,
            bookmarks: vec![mk_bm(3.0, "KILL")],
        }]);
        let fp0 = tracked_clips.fingerprint();
        let rev0 = tracked_clips.rev();
        tracked_clips.mutate(|v| v[0].size_mb = 12.5);
        assert_ne!(tracked_clips.rev(), rev0);
        assert_ne!(tracked_clips.fingerprint(), fp0);

        let fp1 = tracked_clips.fingerprint();
        tracked_clips.mutate(|v| v[0].bookmarks.push(mk_bm(9.0, "CLUTCH")));
        assert_ne!(tracked_clips.fingerprint(), fp1);

        // 3. TrackedLibraryMeta fingerprint reacts to favourites, folder rename, folder membership, and game tags.
        let mut tracked_meta = TrackedLibraryMeta::new(LibraryMetadata::default());
        let mfp0 = tracked_meta.fingerprint();
        tracked_meta.mutate(|m| m.toggle_favourite("a.mp4"));
        let mfp1 = tracked_meta.fingerprint();
        assert_ne!(mfp0, mfp1);

        let fid = tracked_meta
            .mutate(|m| m.create_folder("Highlights"))
            .expect("create folder");
        let mfp2 = tracked_meta.fingerprint();
        assert_ne!(mfp1, mfp2);

        assert!(tracked_meta.mutate(|m| m.rename_folder(&fid, "Best Clutches")));
        let mfp3 = tracked_meta.fingerprint();
        assert_ne!(mfp2, mfp3);

        tracked_meta.mutate(|m| {
            m.set_clip_meta(
                "a.mp4",
                ClipEventMeta {
                    game: Some("Valorant".into()),
                    tags: vec!["3K".into()],
                    ..ClipEventMeta::default()
                },
            );
        });
        let mfp4 = tracked_meta.fingerprint();
        assert_ne!(mfp3, mfp4);
    }

    #[test]
    fn library_cache_edge_cases_refresh_rename_delete_trim_folders_and_game_tags() {
        let unique = format!(
            "wisp_ui_cache_edge_{}_{:?}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let dir = std::env::temp_dir().join(unique);
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp clips dir");

        let clip_a = dir.join("wisp_20261230_200000_alpha.mp4");
        let clip_b = dir.join("wisp_20261230_200500_beta.mp4");
        fs::write(&clip_a, vec![0_u8; 2048]).expect("write clip_a");
        fs::write(&clip_b, vec![0_u8; 4096]).expect("write clip_b");
        replay_core::write_bytes_atomic(
            &replay_core::bookmarks_sidecar_path(&clip_a),
            "tmp",
            b"[[bookmark]]\noffset_secs = 4.0\nlabel = \"R1 KILL\"\ncreated_label = \"2026-12-30\"\n",
        )
        .expect("write clip_a bookmarks");

        let mut app = make_test_control_app_in_dir(dir.clone());
        let now = SystemTime::now();

        // 1. Refresh loads clips from disk and populates caches.
        app.refresh_clips();
        let v_init = app.clip_library_view(now);
        assert_eq!(v_init.visible_clips.len(), 2);
        assert!(v_init.visible_index_by_path.contains_key(&clip_a));
        assert!(v_init.visible_index_by_path.contains_key(&clip_b));

        // Open active preview on clip_a and verify initial timeline marker build.
        let initial_bms = app
            .clips
            .iter()
            .find(|c| c.path == clip_a)
            .expect("clip_a present")
            .bookmarks
            .clone();
        app.active_preview = Some(ActiveClipPreview::new(
            clip_a.clone(),
            "wisp_20261230_200000_alpha.mp4".into(),
            initial_bms,
            Box::new(StubPlayerSession {
                path: clip_a.clone(),
                duration_secs: 40.0,
            }),
        ));
        {
            let p = app.active_preview.as_mut().expect("preview");
            assert_eq!(p.timeline_markers(40.0).len(), 1);
            assert_eq!(p.timeline_markers_cache.rebuilds, 1);
        }

        // 2. Updating clip_a's bookmark sidecar on disk + refresh_clips syncs active_preview & invalidates markers.
        replay_core::write_bytes_atomic(
            &replay_core::bookmarks_sidecar_path(&clip_a),
            "tmp",
            b"[[bookmark]]\noffset_secs = 4.0\nlabel = \"R1 KILL\"\ncreated_label = \"2026-12-30\"\n\n[[bookmark]]\noffset_secs = 18.0\nlabel = \"R3 ACE\"\ncreated_label = \"2026-12-30\"\n",
        )
        .expect("update clip_a bookmarks");
        app.refresh_clips();
        {
            let p = app.active_preview.as_mut().expect("preview");
            assert_eq!(p.bookmarks().len(), 2);
            let m = p.timeline_markers(40.0);
            assert_eq!(m.len(), 2);
            assert!(m[1].hover_text.contains("R3 ACE"));
            assert_eq!(p.timeline_markers_cache.rebuilds, 2);
        }

        // 3. Folder create, assign, rename, remove, and delete all invalidate view + sidebar stats.
        let fid_a = app
            .mutate_and_save_library_meta(|m| m.create_folder("Clutches"))
            .expect("create folder A");
        let fid_b = app
            .mutate_and_save_library_meta(|m| m.create_folder("Fails"))
            .expect("create folder B");
        app.mutate_and_save_library_meta(|m| {
            m.set_clip_folder("wisp_20261230_200000_alpha.mp4", Some(&fid_a));
        });
        app.library_filter = LibraryFilter::Folder(fid_a.clone());
        assert_eq!(app.clip_library_view(now).visible_clips.len(), 1);
        let stats_before_rename = app.library_sidebar_stats(now);
        assert!(
            stats_before_rename
                .folder_counts
                .iter()
                .any(|(id, name, cnt)| id == &fid_a && name == "Clutches" && *cnt == 1)
        );

        assert!(app.mutate_library_meta(|m| m.rename_folder(&fid_a, "Insane Clutches")));
        app.save_library_meta();
        let stats_after_rename = app.library_sidebar_stats(now);
        assert!(!Arc::ptr_eq(&stats_before_rename, &stats_after_rename));
        assert!(
            stats_after_rename
                .folder_counts
                .iter()
                .any(|(id, name, cnt)| id == &fid_a && name == "Insane Clutches" && *cnt == 1)
        );

        // Reassign to folder B then unassign (None), verifying both folder filters update.
        app.mutate_and_save_library_meta(|m| {
            m.set_clip_folder("wisp_20261230_200000_alpha.mp4", Some(&fid_b));
        });
        assert!(app.clip_library_view(now).visible_clips.is_empty());
        app.library_filter = LibraryFilter::Folder(fid_b.clone());
        assert_eq!(app.clip_library_view(now).visible_clips.len(), 1);
        app.mutate_and_save_library_meta(|m| {
            m.set_clip_folder("wisp_20261230_200000_alpha.mp4", None);
        });
        assert!(app.clip_library_view(now).visible_clips.is_empty());
        app.mutate_and_save_library_meta(|m| m.delete_folder(&fid_b));
        assert!(
            !app.library_sidebar_stats(now)
                .folder_counts
                .iter()
                .any(|(id, _, _)| id == &fid_b)
        );

        // 4. Game & tag mutation invalidates Game filter, detected_games, and clip_groups top_tags.
        app.library_filter = LibraryFilter::All;
        app.mutate_and_save_library_meta(|m| {
            m.set_clip_meta(
                "wisp_20261230_200000_alpha.mp4",
                ClipEventMeta {
                    game: Some("Valorant".into()),
                    match_id: Some("match-edge-1".into()),
                    tags: vec!["3K".into()],
                    ..ClipEventMeta::default()
                },
            );
        });
        let v_tag1 = app.clip_library_view(now);
        assert!(
            v_tag1
                .clip_groups
                .iter()
                .any(|g| g.top_tags.iter().any(|(t, _)| t == "3K"))
        );
        app.mutate_and_save_library_meta(|m| {
            m.set_clip_meta(
                "wisp_20261230_200000_alpha.mp4",
                ClipEventMeta {
                    game: Some("Counter-Strike 2".into()),
                    match_id: Some("match-edge-1".into()),
                    tags: vec!["ACE".into()],
                    ..ClipEventMeta::default()
                },
            );
        });
        let v_tag2 = app.clip_library_view(now);
        assert!(!Arc::ptr_eq(&v_tag1, &v_tag2));
        assert!(
            v_tag2
                .clip_groups
                .iter()
                .any(|g| g.game_badge == "COUNTER-STRIKE 2"
                    && g.top_tags.iter().any(|(t, _)| t == "ACE"))
        );
        assert_eq!(
            app.library_sidebar_stats(now).detected_games,
            vec![("Counter-Strike 2".to_string(), 1)]
        );

        // 5. Trim save (creating `_trim.mp4` + copying metadata + refresh_clips) updates Edited & All views.
        let trimmed = replay_core::unique_derived_clip_path(&clip_a, "trim", "");
        let trimmed_name = trimmed
            .file_name()
            .expect("trimmed name")
            .to_string_lossy()
            .into_owned();
        fs::write(&trimmed, vec![0_u8; 1024]).expect("write trimmed mp4");
        let orig_meta = app
            .library_meta
            .clip_meta("wisp_20261230_200000_alpha.mp4")
            .cloned()
            .expect("orig meta");
        app.mutate_and_save_library_meta(|m| m.set_clip_meta(&trimmed_name, orig_meta));
        app.refresh_clips();
        app.library_filter = LibraryFilter::Edited;
        let v_edited = app.clip_library_view(now);
        assert_eq!(v_edited.visible_clips.len(), 1);
        assert_eq!(v_edited.visible_clips[0].path, trimmed);
        assert_eq!(app.library_sidebar_stats(now).edited_n, 1);

        // 6. External file rename on disk + refresh_clips updates visible_index_by_path cleanly.
        let clip_b_renamed = dir.join("wisp_20261230_200500_beta_renamed.mp4");
        fs::rename(&clip_b, &clip_b_renamed).expect("rename clip_b");
        app.library_filter = LibraryFilter::All;
        app.refresh_clips();
        let v_renamed = app.clip_library_view(now);
        assert!(!v_renamed.visible_index_by_path.contains_key(&clip_b));
        assert!(
            v_renamed
                .visible_index_by_path
                .contains_key(&clip_b_renamed)
        );

        // 7. Deleting the currently active clip via delete_clips_bulk closes preview and updates caches.
        app.delete_clips_bulk(vec![(
            clip_a.clone(),
            "wisp_20261230_200000_alpha.mp4".into(),
        )]);
        assert!(
            app.active_preview.is_none(),
            "deleting active clip must close preview"
        );
        let v_after_del = app.clip_library_view(now);
        assert!(!v_after_del.visible_index_by_path.contains_key(&clip_a));
        assert_eq!(v_after_del.visible_clips.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn today_and_this_week_midnight_rollover_and_clock_rollback_invalidate_caches() {
        // Explicit UTC calendar boundary: 2026-12-30 23:59:55Z -> 2026-12-31 00:00:05Z.
        // Unix timestamp for 2026-12-31 00:00:00Z = 1_798_675_200.
        let midnight = SystemTime::UNIX_EPOCH + Duration::from_secs(1_798_675_200);
        let before_midnight = midnight - Duration::from_secs(5);
        let two_secs_later = midnight - Duration::from_secs(3);
        let after_midnight = midnight + Duration::from_secs(5);

        let mut app = make_test_control_app();
        let mk = |name: &str, modified: SystemTime| ClipEntry {
            path: PathBuf::from(format!("clips/{name}")),
            name: name.into(),
            size_mb: 12.0,
            modified,
            bookmarks: Vec::new(),
        };

        // Clip 1: fresh clip recorded 10s before midnight (stays in Today & ThisWeek across midnight).
        // Clip 2: recorded 23h59m57s before `before_midnight` -> expires 2s after `before_midnight`
        //         (specifically at `midnight - 2s + 1ns`, crossing the 24h boundary right at midnight).
        // Clip 3: recorded 6d 23h 59m 55s before `before_midnight` -> rolls out of ThisWeek at midnight!
        let clip_fresh = mk("fresh.mp4", midnight - Duration::from_secs(10));
        let clip_day_edge = mk(
            "day_edge.mp4",
            midnight - Duration::from_secs(24 * 3600 + 2),
        );
        let clip_week_edge = mk(
            "week_edge.mp4",
            midnight - Duration::from_secs(7 * 24 * 3600 + 2),
        );
        // Shift clip_day_edge & clip_week_edge by +4s so they are inside window at `before_midnight`
        // (age = 24h-3s and 7d-3s) and outside window at `after_midnight` (age = 24h+7s and 7d+7s).
        let mut clip_day_edge = clip_day_edge;
        clip_day_edge.modified += Duration::from_secs(4);
        let mut clip_week_edge = clip_week_edge;
        clip_week_edge.modified += Duration::from_secs(4);

        app.replace_clips(vec![clip_fresh, clip_day_edge, clip_week_edge]);

        // Before midnight: Today has 2 clips (fresh + day_edge), hits cache 2s later.
        app.library_filter = LibraryFilter::Today;
        let t_pre1 = app.clip_library_view(before_midnight);
        let t_pre2 = app.clip_library_view(two_secs_later);
        assert!(Arc::ptr_eq(&t_pre1, &t_pre2));
        assert_eq!(t_pre1.visible_clips.len(), 2);

        let sb_pre = app.library_sidebar_stats(before_midnight);
        assert_eq!(sb_pre.today_n, 2);
        assert_eq!(sb_pre.week_n, 3);

        // Cross midnight: day_edge drops out of Today, week_edge drops out of ThisWeek!
        let t_post = app.clip_library_view(after_midnight);
        assert!(!Arc::ptr_eq(&t_pre1, &t_post));
        assert_eq!(t_post.visible_clips.len(), 1);
        assert_eq!(t_post.visible_clips[0].name, "fresh.mp4");

        app.library_filter = LibraryFilter::ThisWeek;
        let w_pre = app.clip_library_view(before_midnight);
        assert_eq!(w_pre.visible_clips.len(), 3);
        let w_post = app.clip_library_view(after_midnight);
        assert!(!Arc::ptr_eq(&w_pre, &w_post));
        assert_eq!(w_post.visible_clips.len(), 2);

        let sb_post = app.library_sidebar_stats(after_midnight);
        assert!(!Arc::ptr_eq(&sb_pre, &sb_post));
        assert_eq!(sb_post.today_n, 1);
        assert_eq!(sb_post.week_n, 2);

        // Backwards clock step across midnight (NTP adjustment) must also invalidate cleanly.
        let w_rollback = app.clip_library_view(before_midnight);
        assert!(!Arc::ptr_eq(&w_post, &w_rollback));
        assert_eq!(w_rollback.visible_clips.len(), 3);
        let sb_rollback = app.library_sidebar_stats(before_midnight);
        assert!(!Arc::ptr_eq(&sb_post, &sb_rollback));
        assert_eq!(sb_rollback.today_n, 2);
        assert_eq!(sb_rollback.week_n, 3);
    }

    #[test]
    fn prev_next_navigation_and_audio_studio_bookmarks_stay_consistent_across_mutations() {
        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut app = make_test_control_app();
        let path_0 = PathBuf::from("clips/wisp_20261230_200000_0.mp4");
        let path_1 = PathBuf::from("clips/wisp_20261230_200100_1.mp4");
        let path_2 = PathBuf::from("clips/wisp_20261230_200200_2.mp4");

        let mk_bm = |t: f64, label: &str| ClipBookmark {
            offset_secs: t,
            label: label.into(),
            created_label: "2026-12-30".into(),
        };

        app.replace_clips(vec![
            ClipEntry {
                path: path_0.clone(),
                name: "wisp_20261230_200000_0.mp4".into(),
                size_mb: 15.0,
                modified: base_time,
                bookmarks: Vec::new(),
            },
            ClipEntry {
                path: path_1.clone(),
                name: "wisp_20261230_200100_1.mp4".into(),
                size_mb: 18.0,
                modified: base_time,
                bookmarks: vec![mk_bm(12.0, "R3 KILL")],
            },
            ClipEntry {
                path: path_2.clone(),
                name: "wisp_20261230_200200_2.mp4".into(),
                size_mb: 22.0,
                modified: base_time,
                bookmarks: Vec::new(),
            },
        ]);
        app.mutate_library_meta(|m| {
            m.toggle_favourite("wisp_20261230_200000_0.mp4");
            m.toggle_favourite("wisp_20261230_200100_1.mp4");
            m.toggle_favourite("wisp_20261230_200200_2.mp4");
        });

        // Open active preview + Audio Studio on the middle clip (index 1).
        app.active_preview = Some(ActiveClipPreview::new(
            path_1.clone(),
            "wisp_20261230_200100_1.mp4".into(),
            vec![mk_bm(12.0, "R3 KILL")],
            Box::new(StubPlayerSession {
                path: path_1.clone(),
                duration_secs: 40.0,
            }),
        ));
        let probe = ClipRemixProbe {
            tracks: vec![
                replay_core::ClipAudioTrackInfo {
                    index: 0,
                    label: "MasterMix".into(),
                    category: Some(AudioTrackCategory::MasterMix),
                    sample_rate: 48_000,
                    channels: 2,
                    duration_secs: 40.0,
                    confidence: Some(replay_core::SourceConfidence::IsolatedVerified),
                    is_aggregate: true,
                },
                replay_core::ClipAudioTrackInfo {
                    index: 1,
                    label: "Game".into(),
                    category: Some(AudioTrackCategory::Game),
                    sample_rate: 48_000,
                    channels: 2,
                    duration_secs: 40.0,
                    confidence: Some(replay_core::SourceConfidence::IsolatedVerified),
                    is_aggregate: false,
                },
                replay_core::ClipAudioTrackInfo {
                    index: 2,
                    label: "Microphone".into(),
                    category: Some(AudioTrackCategory::Microphone),
                    sample_rate: 48_000,
                    channels: 1,
                    duration_secs: 40.0,
                    confidence: Some(replay_core::SourceConfidence::IsolatedVerified),
                    is_aggregate: false,
                },
            ],
            manifest: None,
            uncategorized_in_desktop: false,
            uncategorized_processes: Vec::new(),
        };
        app.clip_audio_probe_cache
            .insert(path_1.clone(), probe.clone());
        app.remix_panel = Some(RemixPanelState::from_probe(path_1.clone(), probe, None));

        // 1. Prev/Next around index 1 -> prev=0, next=2.
        let v0 = app.clip_library_view(base_time);
        assert_eq!(v0.visible_index_by_path.get(&path_1), Some(&1));
        assert_eq!(v0.visible_clips[0].path, path_0);
        assert_eq!(v0.visible_clips[2].path, path_2);

        // Render Clip Player + embedded Audio Studio for 2 frames: marker cache builds once and hits.
        let ctx = egui::Context::default();
        apply_obsidian_theme_preset(&ctx, UiThemePreset::Obsidian);
        for _ in 0..2 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 860.0))),
                ..Default::default()
            };
            let _ = ctx.run(raw, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    app.render_pinned_clip_player(ui, &v0, 760.0, true);
                });
            });
        }
        assert_eq!(
            app.active_preview
                .as_ref()
                .expect("preview")
                .timeline_markers_cache
                .rebuilds,
            1
        );

        // 2. Edit bookmarks while BOTH Clip Player & Audio Studio are open -> rebuilds cleanly.
        app.active_preview
            .as_mut()
            .expect("preview")
            .mutate_bookmarks(|bms| {
                bms.push(mk_bm(4.0, "R1 HEADSHOT [HS]"));
                bms[0].label = "R3 DEATH".into();
            });
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 860.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.render_pinned_clip_player(ui, &v0, 760.0, true);
            });
        });
        {
            let p = app.active_preview.as_ref().expect("preview");
            assert_eq!(p.timeline_markers_cache.rebuilds, 2);
            assert_eq!(p.timeline_markers_cache.markers.len(), 2);
            assert_eq!(
                p.timeline_markers_cache.markers[0].kind,
                TimelineMarkerKind::HeadshotKill
            );
            assert_eq!(
                p.timeline_markers_cache.markers[1].kind,
                TimelineMarkerKind::Death
            );
        }

        // 3. Removing preceding clip shifts active clip from index 1 -> 0 (prev=None, next=clip_2).
        app.mutate_clips(|clips| {
            clips.remove(0);
        });
        let v_shifted = app.clip_library_view(base_time);
        assert_eq!(v_shifted.visible_index_by_path.get(&path_1), Some(&0));
        assert_eq!(
            v_shifted.visible_clips.get(1).map(|c| &c.path),
            Some(&path_2)
        );

        // 4. Unfavouriting active clip while in Favourites filter removes it from visible_clips:
        //    cur_vis_idx becomes None, Prev/Next safely disable, and player renders with zero panic.
        app.library_filter = LibraryFilter::Favourites;
        app.mutate_library_meta(|m| {
            m.toggle_favourite("wisp_20261230_200100_1.mp4");
        });
        let v_unfav = app.clip_library_view(base_time);
        assert_eq!(v_unfav.visible_index_by_path.get(&path_1), None);
        assert_eq!(v_unfav.visible_clips.len(), 1);
        assert_eq!(v_unfav.visible_clips[0].path, path_2);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 860.0))),
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                app.render_pinned_clip_player(ui, &v_unfav, 760.0, true);
            });
        });

        // 5. Removing the active clip from clips list leaves remaining visible_index_by_path contiguous.
        app.library_filter = LibraryFilter::All;
        app.mutate_clips(|clips| clips.retain(|c| c.path != path_1));
        let v_deleted = app.clip_library_view(base_time);
        assert_eq!(v_deleted.visible_index_by_path.get(&path_1), None);
        assert_eq!(v_deleted.visible_index_by_path.get(&path_2), Some(&0));
        assert_eq!(v_deleted.visible_clips.len(), 1);
    }

    #[test]
    fn clips_dir_migration_worker_runs_off_ui_thread_deduplicates_and_queues_folder_switch() {
        let base =
            std::env::temp_dir().join(format!("wisp_ui_bg_migrate_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let dir_a = base.join("folder_a");
        let dir_b = base.join("folder_b");
        fs::create_dir_all(&dir_a).expect("create dir_a");
        fs::create_dir_all(&dir_b).expect("create dir_b");

        // Seed legacy clips in both folders.
        fs::write(dir_a.join("clip_a.mp4"), b"mp4-a").expect("clip a");
        fs::write(
            dir_a.join("clip_a.bookmarks.toml"),
            "[[bookmark]]\noffset_secs = 3.0\nlabel = \"KILL\"\ncreated_label = \"2026-12-30\"\n",
        )
        .expect("bm a");
        fs::write(
            dir_a.join(replay_core::LEGACY_WISP_LIBRARY_META_FILENAME),
            "favourites = [\"clip_a.mp4\"]\nfolders = []\n",
        )
        .expect("legacy lib a");

        fs::write(dir_b.join("clip_b.mp4"), b"mp4-b").expect("clip b");
        fs::write(
            dir_b.join("clip_b.bookmarks.toml"),
            "[[bookmark]]\noffset_secs = 7.0\nlabel = \"ACE\"\ncreated_label = \"2026-12-30\"\n",
        )
        .expect("bm b");

        // Legacy fallback reads work immediately before background migration completes.
        let clips_before = scan_clips_dir(&dir_a);
        assert_eq!(clips_before.len(), 1);
        assert_eq!(clips_before[0].bookmarks.len(), 1);
        let meta_before = LibraryMetadata::try_load(&dir_a).expect("fallback meta load");
        assert!(meta_before.is_favourite("clip_a.mp4"));

        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (wake_tx, wake_rx) = mpsc::sync_channel::<()>(4);
        let wake: UiWakeFn = Arc::new(move || {
            let _ = wake_tx.send(());
        });

        let mut worker = ClipsDirMigrationWorker::new();
        assert!(
            worker.request_with_runner(dir_a.clone(), Arc::clone(&wake), move |dir| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                organize_clips_directory_if_needed(&dir)
            })
        );
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker started");

        // Duplicate request for the same in-flight dir must be deduplicated; switching to dir_b
        // queues dir_b without spawning a second concurrent migration.
        assert!(!worker.request(dir_a.clone(), Arc::clone(&wake)));
        assert!(!worker.request(dir_b.clone(), Arc::clone(&wake)));
        assert!(worker.poll(Arc::clone(&wake)).is_none());

        // Release dir_a migration and wait deterministically on the UI wake signal.
        release_tx.send(()).expect("release dir_a");
        wake_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wake for dir_a");
        let outcome_a = worker
            .poll(Arc::clone(&wake))
            .expect("dir_a outcome available");
        assert_eq!(outcome_a.clips_dir, dir_a);
        let rep_a = outcome_a.report.expect("dir_a report ok");
        assert_eq!(rep_a.moved_bookmarks, 1);
        assert!(rep_a.migrated_library_meta);
        assert!(rep_a.total_changes() > 0);
        assert!(replay_core::wisp_layout_marker_path(&dir_a).is_file());

        // Polling dir_a automatically launched queued dir_b; wait on wake for dir_b completion.
        wake_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("wake for dir_b");
        let outcome_b = worker
            .poll(Arc::clone(&wake))
            .expect("dir_b outcome available");
        assert_eq!(outcome_b.clips_dir, dir_b);
        let rep_b = outcome_b.report.expect("dir_b report ok");
        assert_eq!(rep_b.moved_bookmarks, 1);
        assert!(replay_core::wisp_layout_marker_path(&dir_b).is_file());

        // Already-completed directories are not re-triggered during the same UI session.
        assert!(!worker.request(dir_a.clone(), Arc::clone(&wake)));
        assert!(!worker.request(dir_b.clone(), Arc::clone(&wake)));

        // Post-migration clips and metadata remain readable from canonical `.wisp/` paths.
        let clips_after = scan_clips_dir(&dir_a);
        assert_eq!(clips_after.len(), 1);
        assert_eq!(clips_after[0].bookmarks.len(), 1);
        assert!(
            LibraryMetadata::try_load(&dir_a)
                .expect("canonical meta load")
                .is_favourite("clip_a.mp4")
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn clips_dir_migration_worker_drops_cleanly_suppressing_late_wake_and_pending_dir() {
        let base = std::env::temp_dir().join(format!(
            "wisp_ui_bg_migrate_drop_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let dir_a = base.join("folder_a");
        let dir_b = base.join("folder_b");
        fs::create_dir_all(&dir_a).expect("create dir_a");
        fs::create_dir_all(&dir_b).expect("create dir_b");
        fs::write(dir_b.join("clip_b.mp4"), b"mp4-b").expect("clip b");
        fs::write(
            dir_b.join("clip_b.bookmarks.toml"),
            "[[bookmark]]\noffset_secs = 2.0\nlabel = \"PENDING\"\n",
        )
        .expect("bm b");

        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let (finished_tx, finished_rx) = mpsc::sync_channel::<()>(1);
        let (wake_tx, wake_rx) = mpsc::sync_channel::<()>(4);
        let wake: UiWakeFn = Arc::new(move || {
            let _ = wake_tx.send(());
        });

        let mut worker = ClipsDirMigrationWorker::new();
        assert!(
            worker.request_with_runner(dir_a.clone(), Arc::clone(&wake), move |dir| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                let res = organize_clips_directory_if_needed(&dir);
                let _ = finished_tx.send(());
                res
            })
        );
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker started");

        // Queue a pending folder switch, then drop the worker mid-flight (simulating UI close).
        assert!(!worker.request(dir_b.clone(), Arc::clone(&wake)));
        drop(worker);

        // Release the in-flight worker and confirm it exits cleanly without waking the closed UI
        // or starting the dropped pending folder migration.
        release_tx.send(()).expect("release worker");
        finished_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("in-flight thread finished cleanly");
        assert!(
            wake_rx.try_recv().is_err(),
            "dropping ClipsDirMigrationWorker must suppress late UI wakeups"
        );
        assert!(
            dir_b.join("clip_b.bookmarks.toml").is_file(),
            "queued pending_dir must not launch after worker teardown"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn virtualized_library_caps_geometry_for_empty_single_and_large_galleries() {
        let make_app = |clip_count: usize, grouped: bool, shot_count: usize| {
            let cfg = AppConfig {
                clips_dir: PathBuf::from("nonexistent_wisp_virtual_gallery_test_dir"),
                ..AppConfig::default()
            };
            let (tx, _rx) = mpsc::sync_channel(4);
            let handle = EngineHandle::new(
                tx,
                Arc::new(Mutex::new(EngineStatus::default())),
                Arc::new(Mutex::new(cfg.clone())),
            );
            let mut app = ControlApp::new(
                handle,
                test_ui_callbacks(),
                InitialTab::Library,
                Arc::new(Mutex::new(None)),
                Arc::new(|| {}),
            );
            app.last_clips_scan_dir = Some(cfg.clips_dir);
            app.library_group_by_match = grouped;
            let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_000_000);
            let mut clips = Vec::with_capacity(clip_count);
            let mut meta = LibraryMetadata::default();
            for i in 0..clip_count {
                let name = format!("wisp_20261229_{:06}_clip_{i:04}.mp4", 100_000 + i);
                meta.set_clip_meta(
                    &name,
                    ClipEventMeta {
                        game: Some("Valorant".to_string()),
                        match_id: Some(format!("match-{:04}", i / 12)),
                        ..ClipEventMeta::default()
                    },
                );
                clips.push(ClipEntry {
                    path: PathBuf::from(format!(
                        "nonexistent_wisp_virtual_gallery_test_dir/{name}"
                    )),
                    name,
                    size_mb: 24.0,
                    modified: base_time + Duration::from_secs((clip_count - i) as u64 * 10),
                    bookmarks: Vec::new(),
                });
            }
            if let Some(fid) = meta.create_folder("Highlights")
                && let Some(first) = clips.first()
            {
                meta.set_clip_folder(&first.name, Some(&fid));
            }
            app.replace_clips(clips);
            app.replace_library_meta(meta);
            app.screenshots = (0..shot_count)
                .map(|i| ScreenshotEntry {
                    path: PathBuf::from(format!(
                        "nonexistent_wisp_virtual_gallery_test_dir/Screenshots/shot_{i:04}.png"
                    )),
                    name: format!("shot_{i:04}.png"),
                    size_kb: 1200.0,
                    modified: base_time + Duration::from_secs((shot_count - i) as u64 * 10),
                })
                .collect();
            app
        };

        let status = EngineStatus::default();
        let render_and_count = |ctx: &egui::Context, app: &mut ControlApp, w: f32, h: f32| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(w, h))),
                ..Default::default()
            };
            let out = ctx.run(raw, |c| app.render_app_window(c, &status, true));
            let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
            let verts: usize = prims
                .iter()
                .filter_map(|cp| match &cp.primitive {
                    egui::epaint::Primitive::Mesh(m) => Some(m.vertices.len()),
                    _ => None,
                })
                .sum();
            verts
        };

        // 0 clips and 1 clip render cleanly in both flat and grouped modes.
        for &(n, grouped) in &[(0, false), (0, true), (1, false), (1, true)] {
            let ctx = egui::Context::default();
            let mut app = make_app(n, grouped, 0);
            let v = render_and_count(&ctx, &mut app, 1280.0, 720.0);
            assert!(
                v > 0 && v < 25_000,
                "unexpected vertex count {v} for n={n} grouped={grouped}"
            );
        }

        // Large libraries (500 clips flat/grouped + 500 screenshots) must keep vertex counts
        // bounded to the visible viewport instead of scaling O(N) with total items.
        for &grouped in &[false, true] {
            let ctx = egui::Context::default();
            let mut app = make_app(500, grouped, 0);
            let _ = render_and_count(&ctx, &mut app, 1280.0, 720.0);
            let v = render_and_count(&ctx, &mut app, 1280.0, 720.0);
            assert!(
                v < 30_000,
                "virtualized 500-clip library (grouped={grouped}) emitted {v} vertices"
            );
            assert!(app.measured_clip_row_stride.is_some());
        }

        let ctx = egui::Context::default();
        let mut shots_app = make_app(0, false, 500);
        shots_app.media_sub_tab = MediaSubTab::Screenshots;
        let _ = render_and_count(&ctx, &mut shots_app, 1280.0, 720.0);
        let v_shots = render_and_count(&ctx, &mut shots_app, 1280.0, 720.0);
        assert!(
            v_shots < 25_000,
            "virtualized 500-screenshot gallery emitted {v_shots} vertices"
        );
        assert!(shots_app.measured_shot_row_stride.is_some());
    }
}
