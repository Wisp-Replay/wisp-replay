use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use replay_audio::{
    AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, AudioCaptureConfig, AudioTopologyEvent, DesktopAllMode,
    PcmAudioChunk, PerAppLiveBus, ProcessIsolationCoordinator, STEM_FRAME_HNS, Vst3RuntimeBridge,
    WasapiCaptureGuard, WasapiProcessLoopbackBackend, WasapiSessionDirectory,
    WasapiTopologyWatcher, resolve_mic_device_name, resolve_playback_device_name,
};
use replay_capture::{
    ActiveGameDetector, CaptureError, CapturePixelFormat, CaptureSessionGuard, D3d11Context,
    GpuColorConverter, LatestFrameSlot, LatestFrameTap, ProcessTelemetry, ResolvedTarget,
    WgcCapturer, WinRtGuard, YuvOutputFormat, capture_d3d11_texture_rgba,
    capture_primary_screen_rgba, detect_active_game_candidate, is_monitor_hdr,
    is_process_key_alive, query_qpc_timestamp, resolve_target,
};
use replay_core::{
    AppConfig, AudioCodecConfig, AudioMixParams, AudioProfilePreset, AudioRingBuffer,
    AudioTrackCategory, AudioTrackMode, AvailableCodecs, BookmarkEntry, BookmarkRing,
    BufferStorageMode, CaptureManifest, CaptureTarget, CategoryManifestEntry, CategoryPolicy,
    ClipBookmark, ClipEventMeta, Cs2GsiStatus, DEFAULT_TOAST_DURATION_MS, ENGINE_COMMAND_QUEUE_CAP,
    EncodedAudioPacket, EncodedVideoPacket, EngineCommand, EngineHandle, EngineState, EngineStatus,
    GopRingBuffer, HNS_PER_SECOND, LibraryMetadata, LifecycleTelemetry, MIXER_CHANNEL_COUNT,
    MaintenanceShutdownResponse, MicInputMode, PendingTriggerQueue, ProcessKey, QpcTimestamp,
    RemoteControlEffect, RemoteControlStatus, ReplayTrigger, RuntimeBackendCapabilities,
    RuntimePerformanceCounters, SUBMIX_BUS_COUNT, SavedClipInfo, SavedScreenshotInfo,
    SourceConfidence, StemFrame, StemFrameFlags, ToastAction, ToastMessage, ToastTone, VideoCodec,
    apply_remote_control_action_with_runtime, audio_manifest_sidecar_path, bookmarks_sidecar_path,
    cleanup_stale_ring_cache, organize_clips_directory_if_needed, run_storage_retention,
    write_bytes_atomic,
};
use replay_encode::{
    HardwareVideoEncoder, NativeAacEncoder, VideoEncoder, probe_hardware_video_codecs_for_adapter,
};
#[cfg(test)]
use replay_mux::write_video_av_mp4_tracks_file;
use replay_mux::{
    MuxError, NamedAudioTrackInput, StreamingAudioTrackConfig,
    scan_and_recover_interrupted_recordings, write_gop_snapshot_av_mp4_tracks_file,
};
use replay_triggers::cs2::{
    Cs2AutoClipDirective, Cs2GsiServer, Cs2QpcClock, generate_csprng_token,
};
use replay_triggers::valorant::auto_clip::{AutoClipDirective, ValorantAutoClipTracker};
use replay_triggers::valorant::replay_log::ValorantLogTailer;
use serde::Serialize;
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::companion_ipc::CompanionEventBus;
use crate::config_io::save_config;
use crate::continuous_rec::{
    ContinuousRecAudioSender, ContinuousRecMeta, ContinuousRecorderSession,
};
use crate::control_api::{ControlApiCallbacks, ControlApiRuntime, ControlApiSnapshot};
use crate::logging::scrub_sensitive_text;
use crate::valorant_autoclip_tap::{ValorantAutoClipTap, is_valorant_foreground};
use wisp_ipc::{
    ClipAudioTrackMeta, ClipBookmarkMeta, ClipClockMeta, ClipSidecar, CompanionEvent,
    clip_sidecar_path, write_sidecar_atomic,
};

/// Callback invoked whenever hotkeys, notifications, or capture-exclusion settings change.
pub type TrayConfigUpdateFn = Arc<dyn Fn(&AppConfig) + Send + Sync>;
/// Callback invoked whenever Continuous Recording transitions active <-> stopped (updates tray tip).
pub type RecordingStateUpdateFn = Arc<dyn Fn(bool) + Send + Sync>;
/// Callback invoked whenever the engine emits a floating screen pop-up notification.
pub type ToastEmitFn = Arc<dyn Fn(ToastMessage) + Send + Sync>;

fn emit_toast(cb: &Option<ToastEmitFn>, msg: ToastMessage) {
    if let Some(f) = cb {
        f(msg);
    }
}

fn ring_cache_root() -> PathBuf {
    dirs::cache_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("Wisp")
        .join("ring_cache")
}

static RING_SESSION_COUNTER: AtomicU32 = AtomicU32::new(1);

fn compute_audio_ring_max_bytes(cfg: &AppConfig) -> usize {
    // Scale audio ring ceiling cleanly up to 20-minute (1200 s) buffers (~44 MiB @ 192 kbps).
    let est_audio = (u64::from(cfg.audio_bitrate_kbps.max(96)) * 1_000 / 8)
        * (u64::from(cfg.replay.lookback_secs) + 15);
    usize::try_from(est_audio.saturating_mul(3) / 2)
        .unwrap_or(128 * 1024 * 1024)
        .max(8 * 1024 * 1024)
}

/// Lean per-stem audio ring ceiling for isolated `7-TRACK` / `Microphone` stems (`1.5 MiB` floor
/// instead of `8 MiB`, keeping 60 s multi-track RAM well within lightweight targets).
fn compute_isolated_stem_ring_max_bytes(lookback_secs: u16, stem_bitrate_kbps: u32) -> usize {
    let est_audio =
        (u64::from(stem_bitrate_kbps.max(96)) * 1_000 / 8) * (u64::from(lookback_secs) + 15);
    usize::try_from(est_audio.saturating_mul(3) / 2)
        .unwrap_or(64 * 1024 * 1024)
        .max(1_536 * 1024)
}

/// Effective AAC-LC bitrate per track category (`128 kbps` cap for voice/browser/mic stems,
/// full user-configured bitrate for `Game`/`Music`/`DesktopAll`/`MasterMix`).
#[must_use]
fn effective_stem_bitrate_kbps(cat: AudioTrackCategory, configured_kbps: u32) -> u32 {
    match cat {
        AudioTrackCategory::VoiceChat
        | AudioTrackCategory::Browsers
        | AudioTrackCategory::Microphone => configured_kbps.clamp(96, 128),
        AudioTrackCategory::Game
        | AudioTrackCategory::Music
        | AudioTrackCategory::DesktopAll
        | AudioTrackCategory::MasterMix => configured_kbps.clamp(96, 320),
    }
}

/// Minimum new footage required before the SAME manual clip trigger (`SHORT` -> `SHORT` or
/// `LONG` -> `LONG`) can save again when `consume_buffer_on_manual_save` is `false`.
const MANUAL_SAME_LABEL_OVERLAP_GUARD_HNS: i64 = 2 * HNS_PER_SECOND;

/// Decide whether a manual save is a rapid duplicate of the previous manual save, and whether
/// the replay ring buffer should be wiped after taking the snapshot.
///
/// - Never wipes the ring while `has_pending_auto_clips == true` so Valorant/CS2 auto-clips
///   waiting on `post_sec` never lose their video GOPs.
/// - Allows pressing `SHORT` followed immediately by `LONG` (different labels) to capture the
///   full earlier buffer when `consume_buffer_on_manual_save` is `false` (default).
#[must_use]
fn evaluate_manual_save_policy(
    is_auto_clip: bool,
    trigger_label: &str,
    v_end_qpc: QpcTimestamp,
    last_manual_save: Option<&(String, QpcTimestamp)>,
    consume_buffer_on_manual_save: bool,
    has_pending_auto_clips: bool,
) -> (bool, bool) {
    if is_auto_clip {
        return (false, false);
    }
    let is_duplicate_overlap = last_manual_save.is_some_and(|(prev_lbl, prev_end)| {
        prev_lbl.eq_ignore_ascii_case(trigger_label)
            && v_end_qpc.as_hns().saturating_sub(prev_end.as_hns())
                < MANUAL_SAME_LABEL_OVERLAP_GUARD_HNS
    });
    let should_wipe_buffer = consume_buffer_on_manual_save && !has_pending_auto_clips;
    (is_duplicate_overlap, should_wipe_buffer)
}

/// Threshold below `-75 dBFS` (`max_abs < 1e-4`, ~`-80 dBFS`) treated as digital silence for
/// isolated per-app stem and main-track AAC silence-skipping.
const STEM_SILENCE_THRESHOLD: f32 = 1e-4;
/// Equivalent 16-bit PCM sample magnitude threshold (`3 / 32768 = 9.16e-5 < 1e-4`, ~`-80.8 dBFS`).
const STEM_SILENCE_I16_THRESHOLD: i16 = 3;
/// Consecutive silent 10 ms ticks (`100 ms`) before bypassing `rusty_aac` and emitting cached
/// zero-copy `silent_aac_frame` packets on idle audio streams.
const STEM_SILENCE_SKIP_TICKS: u32 = 10;

#[derive(Default)]
struct StemSilenceTracker {
    silent_ticks: u32,
    skipped_samples: usize,
    next_silent_pts_hns: i64,
}

impl StemSilenceTracker {
    /// Inspect one 10 ms [`StemFrame`] without allocating a per-tick `Vec<i64>`, fast-pathing
    /// frames already marked [`StemFrameFlags::SILENT`] so the static silence buffer is never
    /// rescanned. Returns `true` when silence-skip is active (with any ready 1024-sample AAC PTS
    /// timestamps written into `out_pts`), or `false` when real AAC encoding should run.
    fn observe_stem_frame(&mut self, frame: &StemFrame, out_pts: &mut Vec<i64>) -> bool {
        let is_silent = if frame.flags.contains(StemFrameFlags::SILENT) {
            true
        } else {
            let max_abs = frame
                .pcm_48k_stereo_f32
                .iter()
                .fold(0.0_f32, |acc, &[l, r]| acc.max(l.abs()).max(r.abs()));
            max_abs < STEM_SILENCE_THRESHOLD
        };
        self.record_silence_block_into(
            is_silent,
            frame.pcm_48k_stereo_f32.len(),
            frame.pts_qpc_hns,
            out_pts,
        )
    }

    /// Inspect one 10 ms (480-frame) stereo `f32` stem block. Returns `Some(pts_list)` when
    /// silence has lasted `> 100 ms` (caller emits cached `silent_aac_frame` packets and skips
    /// `rusty_aac`), or `None` when real AAC encoding should run.
    #[cfg(test)]
    fn observe_10ms(&mut self, frames: &[[f32; 2]], pts_hns: i64) -> Option<Vec<i64>> {
        let max_abs = frames
            .iter()
            .fold(0.0_f32, |acc, &[l, r]| acc.max(l.abs()).max(r.abs()));
        let mut emit_pts = Vec::new();
        self.record_silence_block_into(
            max_abs < STEM_SILENCE_THRESHOLD,
            frames.len(),
            pts_hns,
            &mut emit_pts,
        )
        .then_some(emit_pts)
    }

    /// Inspect one 10 ms stereo interleaved 16-bit little-endian PCM chunk (`4 bytes/frame`).
    fn observe_i16_le_10ms(&mut self, pcm_bytes: &[u8], pts_hns: i64) -> Option<Vec<i64>> {
        let frames = pcm_bytes.len() / 4;
        if frames == 0 {
            return None;
        }
        let is_silent = pcm_bytes[..frames * 4]
            .as_chunks::<2>()
            .0
            .iter()
            .all(|&b| i16::from_le_bytes(b).saturating_abs() <= STEM_SILENCE_I16_THRESHOLD);
        let mut emit_pts = Vec::new();
        self.record_silence_block_into(is_silent, frames, pts_hns, &mut emit_pts)
            .then_some(emit_pts)
    }

    fn record_silence_block_into(
        &mut self,
        is_silent: bool,
        sample_frames: usize,
        pts_hns: i64,
        out_pts: &mut Vec<i64>,
    ) -> bool {
        out_pts.clear();
        if is_silent {
            self.silent_ticks = self.silent_ticks.saturating_add(1);
            if self.silent_ticks > STEM_SILENCE_SKIP_TICKS {
                if self.skipped_samples == 0 {
                    self.next_silent_pts_hns = pts_hns;
                }
                self.skipped_samples += sample_frames;
                while self.skipped_samples >= 1024 {
                    self.skipped_samples -= 1024;
                    out_pts.push(self.next_silent_pts_hns);
                    self.next_silent_pts_hns += AAC_FRAME_DURATION_HNS;
                }
                return true;
            }
            false
        } else {
            self.silent_ticks = 0;
            self.skipped_samples = 0;
            false
        }
    }
}

/// Background Instant Replay supervisor owning capture, GPU encode, WASAPI audio, GOP ring
/// buffers, and zero-blocking MP4 clip flush workers.
pub struct ReplayEngine {
    handle: EngineHandle,
    join: Option<JoinHandle<()>>,
}

impl ReplayEngine {
    /// Spawn the engine supervisor thread and return a cloneable [`EngineHandle`].
    pub fn spawn(
        config_path: PathBuf,
        initial_config: AppConfig,
        on_tray_config_update: Option<TrayConfigUpdateFn>,
        on_toast: Option<ToastEmitFn>,
        on_recording_state: Option<RecordingStateUpdateFn>,
        companion_bus: Option<CompanionEventBus>,
    ) -> Self {
        let (tx, rx) = mpsc::sync_channel(ENGINE_COMMAND_QUEUE_CAP);
        let cmd_tx_bg = tx.clone();
        let status = Arc::new(Mutex::new(EngineStatus {
            target_fps: initial_config.replay.fps,
            target_lookback_secs: initial_config.replay.lookback_secs,
            ..EngineStatus::default()
        }));
        let config = Arc::new(Mutex::new(initial_config.clone()));
        let handle = EngineHandle::new(tx, Arc::clone(&status), Arc::clone(&config));

        let auto_start = initial_config.auto_start_replay;
        let status_bg = Arc::clone(&status);
        let config_bg = Arc::clone(&config);
        let shutdown_flag_bg = handle.shutdown_flag();
        let queue_saturated_bg = handle.queue_saturated_counter();
        let handle_bg = handle.clone();

        let join = thread::Builder::new()
            .name("replay-engine".into())
            .spawn(move || {
                run_engine_supervisor(
                    cmd_tx_bg,
                    rx,
                    shutdown_flag_bg,
                    queue_saturated_bg,
                    handle_bg,
                    config_path,
                    initial_config,
                    auto_start,
                    status_bg,
                    config_bg,
                    on_tray_config_update,
                    on_toast,
                    on_recording_state,
                    companion_bus,
                );
            })
            .expect("failed to spawn replay-engine thread");

        Self {
            handle,
            join: Some(join),
        }
    }

    #[must_use]
    pub fn handle(&self) -> EngineHandle {
        self.handle.clone()
    }

    pub fn shutdown(mut self) {
        let _ = self.handle.send(EngineCommand::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for ReplayEngine {
    fn drop(&mut self) {
        let _ = self.handle.send(EngineCommand::Shutdown);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

struct AudioMeters {
    system_peak_db_bits: AtomicU32,
    mic_peak_db_bits: AtomicU32,
    mic_ptt_active: AtomicBool,
    mic_comp_gr_db_bits: AtomicU32,
    system_duck_db_bits: AtomicU32,
    mixer_channel_db_bits: [AtomicU32; MIXER_CHANNEL_COUNT],
    mixer_submix_db_bits: [AtomicU32; SUBMIX_BUS_COUNT],
}

impl AudioMeters {
    fn new() -> Self {
        Self {
            system_peak_db_bits: AtomicU32::new((-96.0_f32).to_bits()),
            mic_peak_db_bits: AtomicU32::new((-96.0_f32).to_bits()),
            mic_ptt_active: AtomicBool::new(false),
            mic_comp_gr_db_bits: AtomicU32::new((0.0_f32).to_bits()),
            system_duck_db_bits: AtomicU32::new((0.0_f32).to_bits()),
            mixer_channel_db_bits: std::array::from_fn(|_| AtomicU32::new((-96.0_f32).to_bits())),
            mixer_submix_db_bits: std::array::from_fn(|_| AtomicU32::new((-96.0_f32).to_bits())),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        sys_db: f32,
        mic_db: f32,
        ptt_active: bool,
        comp_gr_db: f32,
        duck_db: f32,
        ch_db: [f32; MIXER_CHANNEL_COUNT],
        sub_db: [f32; SUBMIX_BUS_COUNT],
    ) {
        let prev_sys = f32::from_bits(self.system_peak_db_bits.load(Ordering::Relaxed));
        self.system_peak_db_bits
            .store(prev_sys.max(sys_db).to_bits(), Ordering::Relaxed);
        let prev_mic = f32::from_bits(self.mic_peak_db_bits.load(Ordering::Relaxed));
        self.mic_peak_db_bits
            .store(prev_mic.max(mic_db).to_bits(), Ordering::Relaxed);
        self.mic_ptt_active.store(ptt_active, Ordering::Relaxed);
        let prev_gr = f32::from_bits(self.mic_comp_gr_db_bits.load(Ordering::Relaxed));
        self.mic_comp_gr_db_bits
            .store(prev_gr.min(comp_gr_db).to_bits(), Ordering::Relaxed);
        let prev_duck = f32::from_bits(self.system_duck_db_bits.load(Ordering::Relaxed));
        self.system_duck_db_bits
            .store(prev_duck.min(duck_db).to_bits(), Ordering::Relaxed);
        for (slot, val) in self.mixer_channel_db_bits.iter().zip(ch_db) {
            let prev = f32::from_bits(slot.load(Ordering::Relaxed));
            slot.store(prev.max(val).to_bits(), Ordering::Relaxed);
        }
        for (slot, val) in self.mixer_submix_db_bits.iter().zip(sub_db) {
            let prev = f32::from_bits(slot.load(Ordering::Relaxed));
            slot.store(prev.max(val).to_bits(), Ordering::Relaxed);
        }
    }

    #[allow(clippy::type_complexity)]
    fn take_peaks(
        &self,
    ) -> (
        f32,
        f32,
        bool,
        f32,
        f32,
        [f32; MIXER_CHANNEL_COUNT],
        [f32; SUBMIX_BUS_COUNT],
    ) {
        let sys = f32::from_bits(
            self.system_peak_db_bits
                .swap((-96.0_f32).to_bits(), Ordering::Relaxed),
        );
        let mic = f32::from_bits(
            self.mic_peak_db_bits
                .swap((-96.0_f32).to_bits(), Ordering::Relaxed),
        );
        let ptt = self.mic_ptt_active.load(Ordering::Relaxed);
        let gr = f32::from_bits(
            self.mic_comp_gr_db_bits
                .swap((0.0_f32).to_bits(), Ordering::Relaxed),
        );
        let duck = f32::from_bits(
            self.system_duck_db_bits
                .swap((0.0_f32).to_bits(), Ordering::Relaxed),
        );
        let ch = std::array::from_fn(|i| {
            f32::from_bits(
                self.mixer_channel_db_bits[i].swap((-96.0_f32).to_bits(), Ordering::Relaxed),
            )
        });
        let sub = std::array::from_fn(|i| {
            f32::from_bits(
                self.mixer_submix_db_bits[i].swap((-96.0_f32).to_bits(), Ordering::Relaxed),
            )
        });
        (sys, mic, ptt, gr, duck, ch, sub)
    }
}

/// RAII guard raising Windows multimedia timer resolution to 1 ms when recording > 60 FPS
/// (e.g. 90/120/144/160 FPS) so `recv_timeout` pacing isn't quantized to the 15.6 ms system tick.
struct HighResTimerGuard {
    active: bool,
}

impl HighResTimerGuard {
    fn acquire_if(enable: bool) -> Self {
        if enable {
            crate::win32_util::disable_background_timer_throttling();
            // SAFETY: Paired with `timeEndPeriod(1)` in `Drop`.
            let ok = unsafe { timeBeginPeriod(1) } == 0;
            Self { active: ok }
        } else {
            Self { active: false }
        }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: Matches `timeBeginPeriod(1)` succeeded in `acquire_if`.
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

enum ActiveContinuousRec {
    WaitingForKeyframe {
        clips_dir: PathBuf,
        meta: ContinuousRecMeta,
        retention: Option<(u32, u32)>,
        status: Arc<Mutex<EngineStatus>>,
        on_toast: Option<ToastEmitFn>,
        /// Number of frames submitted to the encoder since requesting the initial IDR keyframe.
        frames_submitted: u32,
    },
    Writing(ContinuousRecorderSession),
}

/// Bounded wait duration while waiting for an asynchronous hardware encoder to emit the initial
/// continuous-recording IDR keyframe after the first priming frame has already been submitted.
const WAITING_REC_KF_POLL_INTERVAL: Duration = Duration::from_millis(8);
/// Minimum cadence between duplicate static-desktop priming frames while waiting for an IDR.
const WAITING_REC_KF_STATIC_FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// Compute the engine supervisor `Condvar` wait timeout for the next loop iteration.
///
/// - When continuous recording just requested its initial keyframe (`waiting_rec_kf_submitted ==
///   Some(0)`), returns `Duration::ZERO` so frame 0 submits immediately even on a static desktop.
/// - Once at least one priming frame has been submitted (`Some(n)` with `n > 0`), waits up to 8 ms
///   (waking immediately on any arriving WGC frame or command) instead of spinning at 100% CPU on
///   `THREAD_PRIORITY_ABOVE_NORMAL`.
/// - Otherwise sleeps until the earliest of the 250 ms static heartbeat, 125 ms telemetry deadline,
///   or 25 ms pending trigger deadline.
fn engine_wait_timeout(
    waiting_rec_kf_submitted: Option<u32>,
    until_heartbeat: Duration,
    until_telemetry: Duration,
    has_pending_triggers: bool,
) -> Duration {
    match waiting_rec_kf_submitted {
        Some(0) => Duration::ZERO,
        Some(_) => WAITING_REC_KF_POLL_INTERVAL.min(until_telemetry),
        None => {
            let mut timeout = until_heartbeat.min(until_telemetry);
            if has_pending_triggers {
                timeout = timeout.min(Duration::from_millis(25));
            }
            timeout
        }
    }
}

fn pipeline_prefers_direct_bgra(
    capture_format: CapturePixelFormat,
    capture_size: (u32, u32),
    encode_size: (u32, u32),
) -> bool {
    capture_format == CapturePixelFormat::Bgra8 && capture_size == encode_size
}

const PERF_WINDOW_SAMPLES: usize = 4096;

/// Compute `(p95, p99)` in `O(N)` via two-step `select_nth_unstable`.
/// Exact parity with sorting the entire slice with `sort_unstable`.
fn select_p95_p99_u64(samples: &mut [u64]) -> (u64, u64) {
    let n = samples.len();
    if n == 0 {
        return (0, 0);
    }
    let p95_idx = ((n as f64 * 0.95).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let p99_idx = ((n as f64 * 0.99).ceil() as usize)
        .saturating_sub(1)
        .min(n - 1);
    let (_, p95_ref, right) = samples.select_nth_unstable(p95_idx);
    let p95 = *p95_ref;
    let p99 = if p99_idx == p95_idx {
        p95
    } else {
        let (_, p99_ref, _) = right.select_nth_unstable(p99_idx - p95_idx - 1);
        *p99_ref
    };
    (p95, p99)
}

#[derive(Default)]
struct TimingWindow {
    samples_us: VecDeque<u64>,
    sum_us: u64,
    max_us: u64,
    max_count: usize,
}

impl TimingWindow {
    fn observe(&mut self, elapsed: Duration) {
        let sample_us = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
        if self.samples_us.len() >= PERF_WINDOW_SAMPLES
            && let Some(old) = self.samples_us.pop_front()
        {
            self.sum_us = self.sum_us.saturating_sub(old);
            if old == self.max_us {
                self.max_count = self.max_count.saturating_sub(1);
                if self.max_count == 0 {
                    self.max_us = self.samples_us.iter().copied().max().unwrap_or(0);
                    self.max_count = self
                        .samples_us
                        .iter()
                        .filter(|&&sample| sample == self.max_us)
                        .count();
                }
            }
        }
        self.samples_us.push_back(sample_us);
        self.sum_us = self.sum_us.saturating_add(sample_us);
        if sample_us > self.max_us {
            self.max_us = sample_us;
            self.max_count = 1;
        } else if sample_us == self.max_us {
            self.max_count += 1;
        }
    }

    fn summary_with_scratch(&self, scratch: &mut Vec<u64>) -> (u64, u64, u64, u64, u64) {
        let n = self.samples_us.len();
        if n == 0 {
            return (0, 0, 0, 0, 0);
        }
        scratch.clear();
        scratch.reserve(n);
        let (front, back) = self.samples_us.as_slices();
        scratch.extend_from_slice(front);
        scratch.extend_from_slice(back);
        let (p95, p99) = select_p95_p99_u64(scratch);
        (n as u64, self.sum_us / n as u64, p95, p99, self.max_us)
    }

    #[cfg(test)]
    fn summary(&self) -> (u64, u64, u64, u64, u64) {
        let mut scratch = Vec::with_capacity(self.samples_us.len());
        self.summary_with_scratch(&mut scratch)
    }
}

#[derive(Clone, Copy, Default)]
struct PipelinePerformanceSnapshot {
    direct_bgra_active: bool,
    frame_step: (u64, u64, u64, u64, u64),
    conversion: (u64, u64, u64, u64, u64),
    encoder: (u64, u64, u64, u64, u64),
}

impl PipelinePerformanceSnapshot {
    fn write_to(&self, out: &mut RuntimePerformanceCounters) {
        out.direct_bgra_active = self.direct_bgra_active;
        let (count, avg, p95, p99, max) = self.frame_step;
        out.frame_step_samples = count;
        out.frame_step_avg_us = avg;
        out.frame_step_p95_us = p95;
        out.frame_step_p99_us = p99;
        out.frame_step_max_us = max;

        let (count, avg, p95, p99, max) = self.conversion;
        out.conversion_samples = count;
        out.conversion_avg_us = avg;
        out.conversion_p95_us = p95;
        out.conversion_p99_us = p99;
        out.conversion_max_us = max;

        let (count, avg, p95, p99, max) = self.encoder;
        out.encoder_samples = count;
        out.encoder_avg_us = avg;
        out.encoder_p95_us = p95;
        out.encoder_p99_us = p99;
        out.encoder_max_us = max;
    }
}

#[derive(Default)]
struct PipelinePerformance {
    direct_bgra_active: bool,
    frame_step: TimingWindow,
    conversion: TimingWindow,
    encoder: TimingWindow,
    scratch_us: Vec<u64>,
}

impl PipelinePerformance {
    fn new(direct_bgra_active: bool) -> Self {
        Self {
            direct_bgra_active,
            ..Self::default()
        }
    }

    fn snapshot(&mut self) -> PipelinePerformanceSnapshot {
        let frame_step = self.frame_step.summary_with_scratch(&mut self.scratch_us);
        let conversion = self.conversion.summary_with_scratch(&mut self.scratch_us);
        let encoder = self.encoder.summary_with_scratch(&mut self.scratch_us);
        PipelinePerformanceSnapshot {
            direct_bgra_active: self.direct_bgra_active,
            frame_step,
            conversion,
            encoder,
        }
    }
}

struct ActivePipeline {
    // Drop WGC capture FIRST so WinRT `FrameArrived` callbacks stop and pool handles close before
    // the hardware encoder, color converter, GPU handoff slots, D3D11 device, and timer drop.
    capture_session: CaptureSessionGuard<LatestFrameTap>,
    encoder: HardwareVideoEncoder,
    /// Present only in direct-BGRA mode (for dynamic resize fallback). In non-direct-BGRA mode
    /// (AMD AMF, Intel QSV, scaled, HDR), conversion runs single-pass directly inside `latest_slot`.
    converter: Option<GpuColorConverter>,
    latest_slot: LatestFrameSlot,
    d3d11: D3d11Context,
    _high_res_timer: HighResTimerGuard,
    available_codecs: AvailableCodecs,
    active_codec: VideoCodec,
    hdr_active: bool,
    display_hdr_capable: bool,
    buffer_storage: BufferStorageMode,
    replay_buffering_flag: Arc<AtomicBool>,
    audio_rec_active: Arc<AtomicBool>,
    audio_rec_tx: Arc<Mutex<Option<ContinuousRecAudioSender>>>,
    continuous_rec: Option<ActiveContinuousRec>,
    video_ring: GopRingBuffer,
    bookmarks: BookmarkRing,
    bookmark_seq: u32,
    live_audio_mix: Arc<Mutex<AudioMixParams>>,
    submix_endpoints: Arc<Mutex<[Option<String>; SUBMIX_BUS_COUNT]>>,
    custom_app_overrides: Arc<Mutex<BTreeMap<String, AudioTrackCategory>>>,
    custom_app_rev: Arc<AtomicU64>,
    vst3_bridge: Arc<Vst3RuntimeBridge>,
    audio_meters: Arc<AudioMeters>,
    audio_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    desktop_audio_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    mic_audio_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    audio_config: Option<AudioCodecConfig>,
    audio_track_mode: AudioTrackMode,
    silent_aac_frame: Option<Arc<[u8]>>,
    audio_device_name: String,
    mic_device_name: String,
    audio_guard: Option<WasapiCaptureGuard>,
    seven_track_guard: Option<SevenTrackPerAppGuard>,
    telemetry: ProcessTelemetry,
    backend_capabilities: RuntimeBackendCapabilities,
    performance: PipelinePerformance,
    capture_summary_scratch: Vec<f64>,
    capture_size: (u32, u32),
    last_observed_tex_size: (u32, u32),
    last_observed_meta_size: (u32, u32),
    enc_size: (u32, u32),
    dropped_frames: u64,
    frame_duration_hns: i64,
    gop_interval_hns: i64,
    last_encoded_frame_index: Option<u64>,
    last_encoded_pts_hns: Option<i64>,
    last_idr_qpc_hns: Option<i64>,
    last_encoded_at: Instant,
    last_telemetry_update: Instant,
    last_os_telemetry_update: Instant,
    last_manual_save: Option<(String, QpcTimestamp)>,
    wake_clear_handle: Option<EngineHandle>,
}

impl Drop for ActivePipeline {
    fn drop(&mut self) {
        if let Some(ref handle) = self.wake_clear_handle {
            handle.set_engine_wake(None);
        }
    }
}

enum PipelineStartError {
    /// Target application window is not currently open/visible; engine should stay armed and
    /// auto-reattach cleanly without flashing errors or spamming logs.
    TargetUnavailable(String),
    /// Real capture, D3D11, or hardware encoder startup error.
    Failed(String),
}

impl ActivePipeline {
    fn start(
        cfg: &AppConfig,
        resolved: ResolvedTarget,
        replay_buffering: bool,
    ) -> Result<Self, PipelineStartError> {
        let display_hdr_capable = is_monitor_hdr(Some(resolved.monitor()));
        let d3d11 = D3d11Context::new_for_monitor(Some(resolved.monitor()))
            .map_err(|e| PipelineStartError::Failed(e.to_string()))?;
        let (latest_slot, latest_tap) = LatestFrameSlot::create(&d3d11)
            .map_err(|e| PipelineStartError::Failed(e.to_string()))?;

        let want_hdr = cfg.replay.effective_hdr_10bit() && d3d11.nv12_support().is_hdr_p010_ready();
        let capture_fmt = if want_hdr && d3d11.nv12_support().fp16_input_supported {
            CapturePixelFormat::Rgba16Float
        } else {
            CapturePixelFormat::Bgra8
        };

        let map_wgc_start_err = |err: CaptureError| {
            if cfg.target.is_window()
                && matches!(
                    resolve_target(&cfg.target),
                    Err(CaptureError::TargetNotFound(_))
                )
            {
                PipelineStartError::TargetUnavailable(cfg.target.display_label())
            } else {
                PipelineStartError::Failed(err.to_string())
            }
        };

        let (latest_slot, capture_session) = match WgcCapturer::start_with_options(
            &d3d11,
            &resolved,
            cfg.replay.fps,
            u64::from(cfg.replay.lookback_secs),
            cfg.replay.capture_cursor,
            capture_fmt,
            latest_tap,
        ) {
            Ok(s) => (latest_slot, s),
            Err(err) if want_hdr => {
                warn!(error = %err, "FP16 HDR WGC capture failed; falling back to 8-bit BGRA capture");
                let (fb_slot, fb_tap) = LatestFrameSlot::create(&d3d11)
                    .map_err(|e| PipelineStartError::Failed(e.to_string()))?;
                let fb_session = WgcCapturer::start_with_options(
                    &d3d11,
                    &resolved,
                    cfg.replay.fps,
                    u64::from(cfg.replay.lookback_secs),
                    cfg.replay.capture_cursor,
                    CapturePixelFormat::Bgra8,
                    fb_tap,
                )
                .map_err(map_wgc_start_err)?;
                (fb_slot, fb_session)
            }
            Err(err) => return Err(map_wgc_start_err(err)),
        };
        let (cap_w, cap_h) = capture_session.initial_size();

        // Wait up to 3s for first live WGC GPU frame (aborting immediately if window closes).
        let wait_start = Instant::now();
        while latest_slot
            .latest()
            .map_err(|e| PipelineStartError::Failed(e.to_string()))?
            .is_none()
        {
            if capture_session.is_target_closed() {
                return Err(PipelineStartError::TargetUnavailable(
                    cfg.target.display_label(),
                ));
            }
            if wait_start.elapsed() > Duration::from_secs(3) {
                if cfg.target.is_window()
                    && matches!(
                        resolve_target(&cfg.target),
                        Err(CaptureError::TargetNotFound(_))
                    )
                {
                    return Err(PipelineStartError::TargetUnavailable(
                        cfg.target.display_label(),
                    ));
                }
                return Err(PipelineStartError::Failed(
                    "timed out waiting for first WGC frame".into(),
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }

        let (target_w, target_h) =
            cfg.replay
                .resolution
                .resolve_dimensions_for_codec(cap_w, cap_h, cfg.replay.codec);
        let enc_w = (target_w & !1).max(2);
        let enc_h = (target_h & !1).max(2);
        let prefer_direct_bgra =
            pipeline_prefers_direct_bgra(capture_fmt, (cap_w, cap_h), (enc_w, enc_h));

        // Try 10-bit HDR encoder when requested; seamlessly fall back to 8-bit SDR if GPU lacks 10-bit.
        let mut effective_replay = cfg.replay.clone();
        if !want_hdr {
            effective_replay.hdr_10bit = false;
        }
        let (encoder, hdr_active) = match HardwareVideoEncoder::new(
            &d3d11,
            enc_w,
            enc_h,
            prefer_direct_bgra,
            &effective_replay,
        ) {
            Ok(enc) => (enc, effective_replay.effective_hdr_10bit()),
            Err(hdr_err) if effective_replay.effective_hdr_10bit() => {
                warn!(
                    error = %hdr_err,
                    codec = effective_replay.codec.label(),
                    "10-bit HDR encoder unavailable; falling back to 8-bit SDR NV12"
                );
                effective_replay.hdr_10bit = false;
                let sdr_enc = HardwareVideoEncoder::new(
                    &d3d11,
                    enc_w,
                    enc_h,
                    prefer_direct_bgra,
                    &effective_replay,
                )
                .map_err(|e| PipelineStartError::Failed(e.to_string()))?;
                (sdr_enc, false)
            }
            Err(err) => return Err(PipelineStartError::Failed(err.to_string())),
        };
        let available_codecs = encoder
            .available_codecs()
            .unwrap_or_else(|| probe_hardware_video_codecs_for_adapter(d3d11.adapter_info()));
        let direct_bgra_active = encoder.accepts_bgra_directly()
            && capture_fmt == CapturePixelFormat::Bgra8
            && (cap_w, cap_h) == (enc_w, enc_h);
        let yuv_fmt = if hdr_active {
            YuvOutputFormat::P010
        } else {
            YuvOutputFormat::Nv12
        };
        let (converter, nv12_ring_size, direct_yuv_handoff) = if direct_bgra_active {
            // Direct NVENC native SDR: keep a single-slot fallback converter only for dynamic resizes.
            let conv = GpuColorConverter::new_scaled_with_format(
                &d3d11,
                cap_w,
                cap_h,
                enc_w,
                enc_h,
                cfg.replay.fps,
                1,
                yuv_fmt,
            )
            .map_err(|e| PipelineStartError::Failed(e.to_string()))?;
            (Some(conv), 1, false)
        } else {
            // AMD AMF / Intel QSV / scaled / 10-bit HDR: run single-pass WGC -> NV12/P010
            // conversion directly inside `latest_slot`, dropping all 3 BGRA handoff textures
            // (-24.9 MB VRAM at 1080p, -59% GPU bandwidth, ~3x faster GPU pass on iGPUs).
            let protected_depth = if encoder.prefers_single_nv12_slot() {
                0
            } else if cfg.replay.fps > 60 {
                5
            } else {
                3
            };
            let ring_size = protected_depth + 3;
            let conv = GpuColorConverter::new_scaled_with_format(
                &d3d11,
                cap_w,
                cap_h,
                enc_w,
                enc_h,
                cfg.replay.fps,
                ring_size,
                yuv_fmt,
            )
            .map_err(|e| PipelineStartError::Failed(e.to_string()))?;
            latest_slot
                .enable_direct_yuv_handoff(conv, protected_depth)
                .map_err(|e| PipelineStartError::Failed(e.to_string()))?;
            (None, ring_size, true)
        };
        let high_res_timer = HighResTimerGuard::acquire_if(cfg.replay.fps > 60);
        info!(
            capture = %format!("{cap_w}x{cap_h}"),
            output = %format!("{enc_w}x{enc_h}"),
            preset = cfg.replay.resolution.label(),
            codec = cfg.replay.codec.label(),
            hdr_10bit = hdr_active,
            display_hdr = display_hdr_capable,
            encoder = encoder.encoder_name(),
            yuv_slots = nv12_ring_size,
            direct_yuv_handoff,
            hw_h264 = available_codecs.h264,
            hw_hevc = available_codecs.hevc,
            hw_av1 = available_codecs.av1,
            hw_hevc_10bit = available_codecs.hevc_10bit,
            hw_av1_10bit = available_codecs.av1_10bit,
            fps = cfg.replay.fps,
            cursor = cfg.replay.capture_cursor,
            direct_bgra = encoder.accepts_bgra_directly(),
            storage = cfg.replay.buffer_storage.label(),
            high_res_timer = high_res_timer.active,
            "configured capture, GPU scaling, and multi-codec encoder pipeline"
        );

        let max_video_bytes = cfg.replay.effective_video_ring_max_bytes();
        let spool_dir = match cfg.replay.buffer_storage {
            BufferStorageMode::DiskLowRam => {
                let root = ring_cache_root();
                cleanup_stale_ring_cache(&root);
                let seq = RING_SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
                Some(root.join(format!("session_{}_{}", std::process::id(), seq)))
            }
            BufferStorageMode::RamOnly => None,
        };
        let video_ring = GopRingBuffer::new_with_storage(
            cfg.replay.lookback_secs,
            cfg.replay.gop_secs,
            max_video_bytes,
            spool_dir,
        );
        debug!(
            lookback_secs = cfg.replay.lookback_secs,
            gop_secs = cfg.replay.gop_secs,
            storage = cfg.replay.buffer_storage.label(),
            max_video_mb = max_video_bytes / (1024 * 1024),
            "allocated compressed video GOP ring buffer"
        );

        let live_audio_mix = Arc::new(Mutex::new(cfg.audio_mix_params()));
        let submix_endpoints = Arc::new(Mutex::new(cfg.routing_matrix.output_device_ids()));
        let custom_app_overrides = Arc::new(Mutex::new(
            cfg.routing_matrix.to_category_policy_overrides(),
        ));
        let custom_app_rev = Arc::new(AtomicU64::new(1));
        let vst3_bridge = Arc::new(Vst3RuntimeBridge::new(cfg.vst3_rack.clone()));
        let audio_meters = Arc::new(AudioMeters::new());
        let replay_buffering_flag = Arc::new(AtomicBool::new(replay_buffering));
        let audio_rec_active = Arc::new(AtomicBool::new(false));
        let audio_rec_tx = Arc::new(Mutex::new(None));
        let telemetry =
            ProcessTelemetry::start().map_err(|e| PipelineStartError::Failed(e.to_string()))?;
        let fps = cfg.replay.fps.max(1);
        let now = Instant::now();
        let adapter_info = d3d11.adapter_info();
        let backend_capabilities = RuntimeBackendCapabilities {
            platform: "windows".into(),
            capture_backend: "windows_graphics_capture".into(),
            graphics_api: "d3d11".into(),
            encoder_backend: encoder.backend_label().into(),
            fallback_reason_code: encoder.fallback_reason_code().map(str::to_string),
            selected_gpu_vendor_id: adapter_info.vendor_id,
            selected_gpu_device_id: adapter_info.device_id,
            selected_gpu_driver_version: adapter_info.driver_version.clone(),
            target_output_match: adapter_info.owns_target_output,
            capture_format: match capture_fmt {
                CapturePixelFormat::Bgra8 => "bgra8".into(),
                CapturePixelFormat::Rgba16Float => "rgba16_float".into(),
            },
            encode_format: if hdr_active {
                "p010"
            } else if direct_bgra_active {
                "bgra8"
            } else {
                "nv12"
            }
            .into(),
            direct_texture_input: direct_bgra_active,
            nv12_video_processor_ready: d3d11.nv12_support().is_ready(),
            p010_video_processor_ready: d3d11.nv12_support().is_hdr_p010_ready(),
            fp16_capture_supported: d3d11.nv12_support().fp16_input_supported,
        };

        let mut active = Self {
            _high_res_timer: high_res_timer,
            d3d11,
            latest_slot,
            capture_session,
            converter,
            encoder,
            available_codecs,
            active_codec: cfg.replay.codec,
            hdr_active,
            display_hdr_capable,
            buffer_storage: cfg.replay.buffer_storage,
            replay_buffering_flag,
            audio_rec_active,
            audio_rec_tx,
            continuous_rec: None,
            video_ring,
            bookmarks: BookmarkRing::default(),
            bookmark_seq: 0,
            live_audio_mix,
            submix_endpoints,
            custom_app_overrides,
            custom_app_rev,
            vst3_bridge,
            audio_meters,
            audio_ring: None,
            desktop_audio_ring: None,
            mic_audio_ring: None,
            audio_config: None,
            audio_track_mode: cfg.audio_track_mode,
            silent_aac_frame: None,
            audio_device_name: String::new(),
            mic_device_name: String::new(),
            audio_guard: None,
            seven_track_guard: None,
            telemetry,
            backend_capabilities,
            performance: PipelinePerformance::new(direct_bgra_active),
            capture_summary_scratch: Vec::new(),
            capture_size: (cap_w, cap_h),
            last_observed_tex_size: (cap_w, cap_h),
            last_observed_meta_size: (cap_w, cap_h),
            enc_size: (enc_w, enc_h),
            dropped_frames: 0,
            frame_duration_hns: HNS_PER_SECOND / i64::from(fps),
            gop_interval_hns: i64::from(cfg.replay.gop_secs.max(1)) * HNS_PER_SECOND,
            last_encoded_frame_index: None,
            last_encoded_pts_hns: None,
            last_idr_qpc_hns: None,
            last_encoded_at: now - Duration::from_secs(1),
            last_telemetry_update: now,
            last_os_telemetry_update: now - Duration::from_secs(5),
            last_manual_save: None,
            wake_clear_handle: None,
        };
        active.restart_audio(cfg);
        Ok(active)
    }

    /// Hot-reload only the audio pipeline (keeping video encoding, GOP ring, and compatible
    /// audio history intact so toggling mic or switching devices mid-buffer never drops audio).
    fn restart_audio(&mut self, cfg: &AppConfig) {
        if let Some(old) = self.seven_track_guard.take() {
            old.stop();
        }
        if let Some(old) = self.audio_guard.take() {
            old.stop();
        }
        {
            let mut live = self
                .live_audio_mix
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keep_monitor = live.mic_monitor && cfg.mic_mode.is_enabled();
            let mut next = cfg.audio_mix_params();
            next.mic_monitor = keep_monitor;
            *live = next;
        }

        if !cfg.any_audio_enabled() {
            self.audio_ring = None;
            self.desktop_audio_ring = None;
            self.mic_audio_ring = None;
            self.audio_config = None;
            self.silent_aac_frame = None;
            self.audio_device_name.clear();
            self.mic_device_name.clear();
            return;
        }

        self.audio_device_name = if cfg.capture_desktop_audio {
            resolve_playback_device_name(cfg.audio_output_device.as_deref())
        } else {
            String::new()
        };
        self.mic_device_name = if cfg.mic_mode.is_enabled() {
            resolve_mic_device_name(cfg.audio_mic_device.as_deref())
        } else {
            String::new()
        };

        let same_codec = self.audio_config.as_ref().is_some_and(|prev_cfg| {
            prev_cfg.bitrate_bps
                == replay_encode::clamp_aac_bitrate_kbps(cfg.audio_bitrate_kbps) * 1_000
        }) && self.audio_track_mode == cfg.audio_track_mode;

        let existing_ring = if same_codec {
            self.audio_ring.as_ref().map(Arc::clone)
        } else {
            None
        };
        let existing_desktop_ring = if same_codec {
            self.desktop_audio_ring.as_ref().map(Arc::clone)
        } else {
            None
        };
        let existing_mic_ring = if same_codec {
            self.mic_audio_ring.as_ref().map(Arc::clone)
        } else {
            None
        };

        self.update_routing_runtime(cfg);

        match start_audio_pipeline(
            cfg,
            existing_ring,
            existing_desktop_ring,
            existing_mic_ring,
            Arc::clone(&self.live_audio_mix),
            Arc::clone(&self.submix_endpoints),
            Arc::clone(&self.custom_app_overrides),
            Arc::clone(&self.custom_app_rev),
            Arc::clone(&self.vst3_bridge),
            Arc::clone(&self.audio_meters),
            Arc::clone(&self.replay_buffering_flag),
            Arc::clone(&self.audio_rec_active),
            Arc::clone(&self.audio_rec_tx),
        ) {
            Ok(bundle) => {
                self.audio_ring = Some(bundle.audio_ring);
                self.desktop_audio_ring = bundle.desktop_audio_ring;
                self.mic_audio_ring = bundle.mic_audio_ring;
                self.audio_config = Some(bundle.audio_config);
                self.audio_track_mode = cfg.audio_track_mode;
                self.silent_aac_frame = bundle.silent_aac_frame;
                self.audio_guard = Some(bundle.audio_guard);
                self.seven_track_guard = bundle.seven_track_guard;
            }
            Err(err) => {
                warn!(error = %err, "audio pipeline unavailable; continuing video-only replay");
                self.audio_ring = None;
                self.desktop_audio_ring = None;
                self.mic_audio_ring = None;
                self.audio_config = None;
                self.silent_aac_frame = None;
                self.seven_track_guard = None;
            }
        }
    }

    fn update_audio_mix(&self, mix: AudioMixParams) {
        *self
            .live_audio_mix
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = mix;
    }

    fn update_routing_runtime(&self, cfg: &AppConfig) {
        *self
            .submix_endpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            cfg.routing_matrix.output_device_ids();
        let next_overrides = cfg.routing_matrix.to_category_policy_overrides();
        let mut cur = self
            .custom_app_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *cur != next_overrides {
            *cur = next_overrides;
            self.custom_app_rev.fetch_add(1, Ordering::Relaxed);
        }
        self.vst3_bridge.update_config(cfg.vst3_rack.clone());
    }

    /// Lengthen or shorten the active video & audio replay ring buffers live without restarting
    /// capture or discarding already-buffered frames.
    fn resize_buffers(&mut self, cfg: &AppConfig) {
        let max_video_bytes = cfg.replay.effective_video_ring_max_bytes();
        self.video_ring.set_limits(
            cfg.replay.lookback_secs,
            cfg.replay.gop_secs,
            max_video_bytes,
        );
        let max_audio_bytes = compute_audio_ring_max_bytes(cfg);
        let max_mic_bytes = compute_isolated_stem_ring_max_bytes(
            cfg.replay.lookback_secs,
            effective_stem_bitrate_kbps(AudioTrackCategory::Microphone, cfg.audio_bitrate_kbps),
        );
        let max_stem_bytes =
            compute_isolated_stem_ring_max_bytes(cfg.replay.lookback_secs, cfg.audio_bitrate_kbps);
        if let Some(ref ring) = self.audio_ring {
            ring.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_limits(cfg.replay.lookback_secs, max_audio_bytes);
        }
        if let Some(ref ring) = self.desktop_audio_ring {
            ring.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_limits(cfg.replay.lookback_secs, max_audio_bytes);
        }
        if let Some(ref ring) = self.mic_audio_ring {
            ring.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_limits(cfg.replay.lookback_secs, max_mic_bytes);
        }
        if let Some(ref guard) = self.seven_track_guard {
            guard.resize(cfg.replay.lookback_secs, max_stem_bytes);
        }
        info!(
            lookback_secs = cfg.replay.lookback_secs,
            max_video_mb = max_video_bytes / (1024 * 1024),
            "resized live replay buffer without restarting capture"
        );
    }

    fn set_replay_buffering(&mut self, enabled: bool) {
        self.replay_buffering_flag.store(enabled, Ordering::Relaxed);
        if !enabled {
            self.video_ring.clear();
            if let Some(ref ring) = self.audio_ring {
                ring.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
            }
            if let Some(ref ring) = self.mic_audio_ring {
                ring.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clear();
            }
            self.bookmarks.clear();
        }
    }

    fn begin_continuous_recording(
        &mut self,
        clips_dir: PathBuf,
        meta: ContinuousRecMeta,
        retention: Option<(u32, u32)>,
        status: Arc<Mutex<EngineStatus>>,
        on_toast: Option<ToastEmitFn>,
    ) {
        if self.continuous_rec.is_some() {
            return;
        }
        // Force an immediate IDR keyframe on the single active hardware encoder so continuous
        // recording begins cleanly on frame 0 without waiting up to `gop_secs`.
        self.encoder.request_keyframe();
        self.continuous_rec = Some(ActiveContinuousRec::WaitingForKeyframe {
            clips_dir,
            meta,
            retention,
            status,
            on_toast,
            frames_submitted: 0,
        });
    }

    fn finish_continuous_recording(
        &mut self,
        synchronous: bool,
        interrupted_reason: Option<String>,
    ) -> Option<JoinHandle<()>> {
        let mut flushed = Vec::new();
        if let Err(err) = self.encoder.flush_pending(&mut flushed) {
            debug!(error = %err, "encoder flush_pending before stopping recording failed");
        } else if !flushed.is_empty() {
            let want_replay = self.replay_buffering_flag.load(Ordering::Relaxed);
            for pkt in flushed {
                self.route_video_packet(pkt, want_replay);
            }
        }

        self.audio_rec_active.store(false, Ordering::Release);
        *self
            .audio_rec_tx
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

        match self.continuous_rec.take() {
            Some(ActiveContinuousRec::Writing(session)) => {
                let end_qpc = query_qpc_timestamp().unwrap_or_default();
                if synchronous {
                    session.stop_sync(end_qpc, interrupted_reason);
                    None
                } else {
                    session.stop_async(end_qpc, interrupted_reason)
                }
            }
            Some(ActiveContinuousRec::WaitingForKeyframe { .. }) | None => None,
        }
    }

    fn recording_telemetry(&self) -> (bool, bool, f64, u64, u64, u64) {
        match &self.continuous_rec {
            Some(ActiveContinuousRec::WaitingForKeyframe { .. }) => (true, true, 0.0, 0, 0, 0),
            Some(ActiveContinuousRec::Writing(sess)) => (
                true,
                false,
                sess.elapsed_secs(),
                sess.bytes_written(),
                sess.dropped_video(),
                sess.dropped_audio(),
            ),
            None => (false, false, 0.0, 0, 0, 0),
        }
    }

    fn continuous_rec_failure(&self) -> Option<String> {
        match &self.continuous_rec {
            Some(ActiveContinuousRec::Writing(sess)) if sess.has_failed() => Some(
                sess.failure_message()
                    .unwrap_or_else(|| "Continuous recording writer error".into()),
            ),
            _ => None,
        }
    }

    fn has_continuous_rec(&self) -> bool {
        self.continuous_rec.is_some()
    }

    fn push_recording_bookmark(&mut self, entry: BookmarkEntry) {
        if let Some(ActiveContinuousRec::Writing(ref mut sess)) = self.continuous_rec {
            sess.push_bookmark(entry);
        }
    }

    fn route_video_packet(&mut self, pkt: EncodedVideoPacket, want_replay: bool) {
        if matches!(
            self.continuous_rec,
            Some(ActiveContinuousRec::WaitingForKeyframe { .. })
        ) {
            if pkt.is_keyframe
                && let Some(video_config) = self.encoder.video_codec_config()
                && let Some(ActiveContinuousRec::WaitingForKeyframe {
                    clips_dir,
                    mut meta,
                    retention,
                    status,
                    on_toast,
                    ..
                }) = self.continuous_rec.take()
            {
                let v_start_qpc = pkt.pts_hns;
                meta.clip_start_unix_ms = query_qpc_timestamp().ok().and_then(|now_qpc| {
                    let now_utc_ms = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .ok()?
                        .as_millis() as i64;
                    let age_ms = now_qpc.as_hns().saturating_sub(v_start_qpc.as_hns()) / 10_000;
                    Some(now_utc_ms.saturating_sub(age_ms))
                });

                let mut audio_tracks: Vec<StreamingAudioTrackConfig> = Vec::new();
                if let Some(ref acfg) = self.audio_config {
                    let separate = self.mic_audio_ring.is_some();
                    if self.audio_ring.is_some() {
                        audio_tracks.push(StreamingAudioTrackConfig {
                            label: if self.seven_track_guard.is_some() {
                                "MasterMix".to_string()
                            } else if separate {
                                "SystemSound".to_string()
                            } else {
                                "SoundHandler".to_string()
                            },
                            config: acfg.clone(),
                        });
                    }
                    if self.mic_audio_ring.is_some() {
                        audio_tracks.push(StreamingAudioTrackConfig {
                            label: "Microphone".to_string(),
                            config: acfg.clone(),
                        });
                    }
                }

                let (filename, created_label) = build_clip_filename("rec");
                match ContinuousRecorderSession::start(
                    clips_dir,
                    filename.clone(),
                    created_label,
                    v_start_qpc,
                    video_config,
                    audio_tracks,
                    self.silent_aac_frame.clone(),
                    meta,
                    retention,
                    Arc::clone(&status),
                    on_toast.clone(),
                ) {
                    Ok(session) => {
                        info!(
                            filename = %session.filename(),
                            path = %session.final_path().display(),
                            shared_with_replay = want_replay,
                            "started crash-safe continuous MP4 recording on shared HW stream"
                        );
                        *self
                            .audio_rec_tx
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            session.audio_sender();
                        self.audio_rec_active.store(true, Ordering::Release);
                        let _ = session.push_video(pkt.clone());
                        self.continuous_rec = Some(ActiveContinuousRec::Writing(session));
                    }
                    Err(err) => {
                        error!(error = %err, "failed to open continuous recording MP4");
                        emit_toast(
                            &on_toast,
                            ToastMessage::simple(
                                ToastTone::Error,
                                "REC FAILED",
                                "Could not start recording",
                                err.clone(),
                            ),
                        );
                        let mut st = status
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st.last_error = Some(err);
                    }
                }
            }
        } else if let Some(ActiveContinuousRec::Writing(ref session)) = self.continuous_rec {
            let _ = session.push_video(pkt.clone());
        }

        if want_replay {
            self.video_ring.push(pkt);
        }
    }

    fn step_one_frame(
        &mut self,
        scratch: &mut Vec<EncodedVideoPacket>,
        want_replay: bool,
    ) -> Result<QpcTimestamp, String> {
        let now_qpc = query_qpc_timestamp().map_err(|e| e.to_string())?;
        let waiting_rec_kf_submitted = match self.continuous_rec {
            Some(ActiveContinuousRec::WaitingForKeyframe {
                frames_submitted, ..
            }) => Some(frames_submitted),
            _ => None,
        };
        if let Some(pinned) = self.latest_slot.pin_latest().map_err(|e| e.to_string())? {
            let meta = pinned.meta();
            let now = Instant::now();
            let frame_changed = self.last_encoded_frame_index != Some(meta.frame_index);
            let skip_static_submit = if frame_changed {
                self.last_encoded_frame_index = Some(meta.frame_index);
                false
            } else {
                match waiting_rec_kf_submitted {
                    None => {
                        now.saturating_duration_since(self.last_encoded_at)
                            < Duration::from_millis(250)
                    }
                    Some(0) => false,
                    Some(_) => {
                        now.saturating_duration_since(self.last_encoded_at)
                            < WAITING_REC_KF_STATIC_FRAME_INTERVAL
                    }
                }
            };
            if skip_static_submit {
                // Event-driven VFR: never duplicate unchanged frames during active capture or idle
                // desktop screens (and pace static priming frames while waiting for an async IDR).
                // Emit only a 4 FPS heartbeat when static so MP4 seek tables stay responsive while
                // every active frame is a real unique rendered frame with zero wasted bitrate or
                // pulldown judder.
                drop(pinned);
                scratch.clear();
                self.encoder
                    .drain_packets(scratch)
                    .map_err(|e| e.to_string())?;
                for pkt in scratch.drain(..) {
                    self.route_video_packet(pkt, want_replay);
                }
                return Ok(now_qpc);
            }

            // Stamp active frames with their true hardware WGC composition timestamp (`meta.qpc_hns`)
            // so MP4 `stts` durations reflect exact capture cadence without thread-wake jitter,
            // falling back to `now_qpc` for static-screen heartbeats and enforcing strict monotonicity.
            let raw_pts_hns = if frame_changed {
                let cap = meta.qpc_hns.as_hns();
                let drift = now_qpc.as_hns().saturating_sub(cap).abs();
                if drift <= HNS_PER_SECOND / 2 {
                    cap
                } else {
                    now_qpc.as_hns()
                }
            } else {
                now_qpc.as_hns()
            };
            let pts_hns = match self.last_encoded_pts_hns {
                Some(prev) if raw_pts_hns <= prev => QpcTimestamp::from_hns(prev + 1_000),
                _ => QpcTimestamp::from_hns(raw_pts_hns),
            };
            self.last_encoded_pts_hns = Some(pts_hns.as_hns());

            // Enforce wall-clock keyframe cadence (`gop_secs`) even under VFR or idle heartbeats
            // so Instant Replay GOP windows and lossless trim points never drift past `gop_secs`.
            let due_idr = match self.last_idr_qpc_hns {
                None => true,
                Some(prev_idr) => {
                    pts_hns.as_hns().saturating_sub(prev_idr) >= self.gop_interval_hns
                }
            };
            if due_idr {
                if self.last_idr_qpc_hns.is_some() {
                    self.encoder.request_keyframe();
                }
                self.last_idr_qpc_hns = Some(pts_hns.as_hns());
            }

            let input_texture = if pinned.is_preconverted_yuv() {
                let tex_size = pinned.source_texture_size();
                let meta_size = (meta.width, meta.height);
                let content_size = (
                    meta_size.0.min(tex_size.0).max(1),
                    meta_size.1.min(tex_size.1).max(1),
                );
                if tex_size != self.last_observed_tex_size
                    || meta_size != self.last_observed_meta_size
                {
                    let old_tex = self.last_observed_tex_size;
                    let old_meta = self.last_observed_meta_size;
                    self.last_observed_tex_size = tex_size;
                    self.last_observed_meta_size = meta_size;
                    self.capture_size = content_size;
                    info!(
                        old_tex = %format!("{}x{}", old_tex.0, old_tex.1),
                        new_tex = %format!("{}x{}", tex_size.0, tex_size.1),
                        old_meta = %format!("{}x{}", old_meta.0, old_meta.1),
                        new_meta = %format!("{}x{}", meta_size.0, meta_size.1),
                        encoder_size = %format!("{}x{}", self.enc_size.0, self.enc_size.1),
                        direct_input = false,
                        direct_yuv_handoff = true,
                        "WGC capture dimensions changed; adapting input path without restarting encoder"
                    );
                }
                if frame_changed {
                    self.performance
                        .conversion
                        .observe(pinned.conversion_duration());
                }
                self.latest_slot.mark_yuv_slot_encoded(pinned.slot_idx());
                pinned.texture().clone()
            } else {
                // Validate the actual `ID3D11Texture2D` dimensions via `GetDesc` instead of trusting
                // `FrameMeta` alone: during dynamic display/game resolution switches (e.g. stretched
                // `1280x880` <-> `1920x1080`), WGC's `ContentSize` can lead or lag the pooled surface
                // by one frame. Whenever either actual texture size or content size differs from
                // `self.enc_size`, route seamlessly through the GPU VideoProcessor scaler instead of
                // feeding a mismatched texture to Direct NVENC (preventing encoder errors & 500 ms restarts).
                let conversion_started = Instant::now();
                let tex_size = replay_capture::texture_dimensions(pinned.texture());
                let meta_size = (meta.width, meta.height);
                let content_size = (
                    meta_size.0.min(tex_size.0).max(1),
                    meta_size.1.min(tex_size.1).max(1),
                );
                let direct_input = self.encoder.accepts_bgra_directly()
                    && tex_size == self.enc_size
                    && meta_size == self.enc_size;
                if tex_size != self.last_observed_tex_size
                    || meta_size != self.last_observed_meta_size
                {
                    let old_tex = self.last_observed_tex_size;
                    let old_meta = self.last_observed_meta_size;
                    self.last_observed_tex_size = tex_size;
                    self.last_observed_meta_size = meta_size;
                    self.capture_size = content_size;
                    self.backend_capabilities.direct_texture_input = direct_input;
                    if self.backend_capabilities.encode_format != "p010" {
                        self.backend_capabilities.encode_format =
                            if direct_input { "bgra8" } else { "nv12" }.into();
                    }
                    info!(
                        old_tex = %format!("{}x{}", old_tex.0, old_tex.1),
                        new_tex = %format!("{}x{}", tex_size.0, tex_size.1),
                        old_meta = %format!("{}x{}", old_meta.0, old_meta.1),
                        new_meta = %format!("{}x{}", meta_size.0, meta_size.1),
                        encoder_size = %format!("{}x{}", self.enc_size.0, self.enc_size.1),
                        direct_input,
                        "WGC capture dimensions changed; adapting input path without restarting encoder"
                    );
                }
                if direct_input {
                    pinned.texture().clone()
                } else {
                    let texture = self
                        .converter
                        .as_mut()
                        .ok_or_else(|| "missing GPU color converter".to_string())?
                        .convert_bgra_to_nv12_for_frame_with_source_rect(
                            pinned.texture(),
                            meta.frame_index,
                            Some(content_size),
                        )
                        .map_err(|e| e.to_string())?;
                    self.performance
                        .conversion
                        .observe(conversion_started.elapsed());
                    texture
                }
            };
            let encoder_started = Instant::now();
            self.encoder
                .submit_texture(&input_texture, pts_hns, self.frame_duration_hns)
                .map_err(|e| e.to_string())?;
            if let Some(ActiveContinuousRec::WaitingForKeyframe {
                ref mut frames_submitted,
                ..
            }) = self.continuous_rec
            {
                *frames_submitted = frames_submitted.saturating_add(1);
            }
            drop(pinned);
            self.last_encoded_at = now;
            scratch.clear();
            self.encoder
                .drain_packets(scratch)
                .map_err(|e| e.to_string())?;
            self.performance.encoder.observe(encoder_started.elapsed());
            for pkt in scratch.drain(..) {
                self.route_video_packet(pkt, want_replay);
            }
        } else {
            self.dropped_frames += 1;
        }
        Ok(now_qpc)
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_flush(
        &mut self,
        trigger: ReplayTrigger,
        clips_dir: PathBuf,
        retention: Option<(u32, u32)>,
        consume_buffer_on_manual_save: bool,
        has_pending_auto_clips: bool,
        status: Arc<Mutex<EngineStatus>>,
        on_toast: Option<ToastEmitFn>,
        companion_bus: Option<CompanionEventBus>,
    ) {
        let is_auto_clip = !trigger.event_tags.is_empty() || trigger.merge_key.is_some();
        let mut flushed = Vec::new();
        if let Err(err) = self.encoder.flush_pending(&mut flushed) {
            debug!(error = %err, "encoder flush_pending before save failed");
        } else {
            let want_replay = self.replay_buffering_flag.load(Ordering::Relaxed);
            for pkt in flushed {
                self.route_video_packet(pkt, want_replay);
            }
        }
        let Some(video_config) = self.encoder.video_codec_config() else {
            warn!(
                auto = is_auto_clip,
                label = %trigger.label,
                "skipping save trigger: video codec sequence header not ready yet"
            );
            if !is_auto_clip {
                emit_toast(
                    &on_toast,
                    ToastMessage::simple(
                        ToastTone::Warning,
                        "BUFFERING",
                        "Encoder warming up",
                        "Try again in a moment",
                    ),
                );
            }
            return;
        };
        let end_qpc = trigger.flush_ready_qpc_hns();
        let v_snapshot = self
            .video_ring
            .snapshot_window_lazy(end_qpc, trigger.total_clip_secs());
        let (Some(v_start_qpc), Some(v_end_qpc)) =
            (v_snapshot.start_qpc_hns(), v_snapshot.end_qpc_hns())
        else {
            warn!(
                auto = is_auto_clip,
                label = %trigger.label,
                "skipping save trigger: video ring buffer has no IDR GOP yet"
            );
            if !is_auto_clip {
                emit_toast(
                    &on_toast,
                    ToastMessage::simple(
                        ToastTone::Warning,
                        "BUFFERING",
                        "Waiting for fresh footage",
                        "Buffer reset after last clip — try again in ~1s",
                    ),
                );
            }
            return;
        };

        // Guard against accidental rapid double-clicks / duplicate overlapping manual saves
        // while still allowing SHORT -> LONG back-to-back and protecting pending auto-clips.
        let snap_span_hns = v_end_qpc.as_hns().saturating_sub(v_start_qpc.as_hns());
        let (is_duplicate_overlap, should_wipe_buffer) = evaluate_manual_save_policy(
            is_auto_clip,
            &trigger.label,
            v_end_qpc,
            self.last_manual_save.as_ref(),
            consume_buffer_on_manual_save,
            has_pending_auto_clips,
        );
        if !is_auto_clip && (snap_span_hns < HNS_PER_SECOND / 2 || is_duplicate_overlap) {
            warn!(
                label = %trigger.label,
                span_ms = snap_span_hns / 10_000,
                duplicate_overlap = is_duplicate_overlap,
                "skipping rapid repeat manual save"
            );
            emit_toast(
                &on_toast,
                ToastMessage::simple(
                    ToastTone::Info,
                    "ALREADY SAVED",
                    "Waiting for fresh footage",
                    "Press LONG for full buffer or wait ~2s before saving again",
                ),
            );
            return;
        }
        if !is_auto_clip {
            self.last_manual_save = Some((trigger.label.clone(), v_end_qpc));
        }

        let is_short = trigger.label.eq_ignore_ascii_case("short");
        let trigger_label = trigger.label.clone();
        let trigger_game = trigger.game.clone();
        let trigger_game_exe = trigger.game_exe.clone();
        let trigger_game_mode = trigger.game_mode.clone();
        let trigger_map_name = trigger.map_name.clone();
        let trigger_tags = trigger.event_tags.clone();
        let trigger_match_id = trigger.match_id.clone();
        let trigger_round = trigger.round;
        let trigger_local_agent = trigger.local_agent.clone();

        // Capture exact UTC wall-clock timestamp of frame 0 (`v_start_qpc`) BEFORE disk muxing
        // so `.vrf` COPE synchronization stays frame-locked (±15 ms) regardless of `flush_ms`.
        let clip_start_unix_ms = query_qpc_timestamp().ok().and_then(|now_qpc| {
            let now_utc_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_millis() as i64;
            let age_ms = now_qpc.as_hns().saturating_sub(v_start_qpc.as_hns()) / 10_000;
            Some(now_utc_ms.saturating_sub(age_ms))
        });

        // Take only fast `O(log N + K)` raw ring snapshots synchronously before any buffer drain;
        // perform AAC timeline alignment and 7-track manifest assembly off `replay-engine` on the
        // background `clip-flush` thread so clip saves never stall capture/encode pacing.
        let pending_audio = if let Some(ref acfg) = self.audio_config {
            if self.audio_track_mode == AudioTrackMode::SevenTrackPerApp {
                let raw_by_category: BTreeMap<AudioTrackCategory, Vec<EncodedAudioPacket>> =
                    AudioTrackCategory::ALL
                        .into_iter()
                        .map(|cat| {
                            let pkts = match cat {
                                AudioTrackCategory::MasterMix => self
                                    .audio_ring
                                    .as_ref()
                                    .map(|r| {
                                        r.lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .snapshot_range(v_start_qpc, v_end_qpc)
                                    })
                                    .unwrap_or_default(),
                                AudioTrackCategory::DesktopAll => self
                                    .desktop_audio_ring
                                    .as_ref()
                                    .map(|r| {
                                        r.lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .snapshot_range(v_start_qpc, v_end_qpc)
                                    })
                                    .unwrap_or_default(),
                                AudioTrackCategory::Microphone => self
                                    .mic_audio_ring
                                    .as_ref()
                                    .map(|r| {
                                        r.lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                                            .snapshot_range(v_start_qpc, v_end_qpc)
                                    })
                                    .unwrap_or_default(),
                                app_cat => self
                                    .seven_track_guard
                                    .as_ref()
                                    .map(|g| {
                                        g.snapshot_category_packets(app_cat, v_start_qpc, v_end_qpc)
                                    })
                                    .unwrap_or_default(),
                            };
                            (cat, pkts)
                        })
                        .collect();
                let base_manifest = self
                    .seven_track_guard
                    .as_ref()
                    .map(SevenTrackPerAppGuard::snapshot_manifest)
                    .unwrap_or_default();
                PendingFlushAudio::SevenTrack {
                    acfg: acfg.clone(),
                    raw_by_category,
                    base_manifest: Box::new(base_manifest),
                    silent_aac_frame: self.silent_aac_frame.clone(),
                    desktop_captured: self.desktop_audio_ring.is_some(),
                    mic_captured: self.mic_audio_ring.is_some(),
                }
            } else {
                let sys_label = if self.mic_audio_ring.is_some() {
                    "SystemSound"
                } else {
                    "SoundHandler"
                };
                let mut raw_tracks = Vec::with_capacity(2);
                for (ring_opt, label) in [
                    (&self.audio_ring, sys_label),
                    (&self.mic_audio_ring, "Microphone"),
                ] {
                    let Some(ring) = ring_opt else {
                        continue;
                    };
                    let raw_pkts = ring
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .snapshot_range(v_start_qpc, v_end_qpc);
                    if !raw_pkts.is_empty() {
                        raw_tracks.push((label, raw_pkts));
                    }
                }
                PendingFlushAudio::Standard {
                    acfg: acfg.clone(),
                    raw_tracks,
                    silent_aac_frame: self.silent_aac_frame.clone(),
                }
            }
        } else {
            PendingFlushAudio::None
        };

        let clip_bookmarks = self.bookmarks.snapshot_for_clip(v_start_qpc, v_end_qpc);
        let bookmark_count = clip_bookmarks.len();
        let (filename, created_label) = build_clip_filename(&trigger.label);
        let out_path = clips_dir.join(&filename);

        // Optionally consume & reset the live replay buffer on manual saves ONLY when opted in
        // (`consume_buffer_on_manual_save = true`) AND no auto-clip is waiting on its `post_sec` tail.
        if should_wipe_buffer {
            self.video_ring.clear();
            self.bookmarks.drain_up_to(v_end_qpc);
            if let Some(ref ring) = self.audio_ring {
                ring.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .drain_up_to(v_end_qpc);
            }
            if let Some(ref ring) = self.desktop_audio_ring {
                ring.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .drain_up_to(v_end_qpc);
            }
            if let Some(ref ring) = self.mic_audio_ring {
                ring.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .drain_up_to(v_end_qpc);
            }
            if let Some(ref guard) = self.seven_track_guard {
                guard.drain_up_to(v_end_qpc);
            }
            // Start a fresh IDR keyframe on the very next captured frame (even on a static desktop)
            // so zero footage is missed after the clip boundary.
            self.encoder.request_keyframe();
            self.last_encoded_frame_index = None;
            self.last_idr_qpc_hns = None;
            {
                let mut st = status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st.buffered_secs = 0.0;
                st.buffer_mb = 0.0;
                st.buffer_video_mb = 0.0;
                st.buffer_audio_mb = 0.0;
                st.buffer_ram_mb = 0.0;
                st.buffer_disk_mb = 0.0;
                st.buffer_gop_count = 0;
                st.active_bookmarks = self.bookmarks.len();
            }
            info!(
                label = %trigger_label,
                "consumed and reset replay buffer after manual clip save"
            );
        } else if !is_auto_clip && consume_buffer_on_manual_save && has_pending_auto_clips {
            info!(
                label = %trigger_label,
                "preserved replay buffer after manual save because auto-clip triggers are pending"
            );
        }

        let _ = thread::Builder::new().name("clip-flush".into()).spawn(move || {
            let flush_start = Instant::now();
            if v_snapshot.is_empty() {
                warn!("empty video snapshot during clip flush");
                return;
            }
            let (audio_snapshots, audio_manifest) =
                resolve_pending_flush_audio(pending_audio, v_start_qpc, v_end_qpc, &status);
            let has_audio = !audio_snapshots.is_empty();
            let fps_nom = video_config.fps();
            let resolution = [video_config.width(), video_config.height()];
            let audio_track_metas: Vec<ClipAudioTrackMeta> = audio_snapshots
                .iter()
                .enumerate()
                .map(|(idx, (label, cfg, _))| ClipAudioTrackMeta {
                    index: idx as u32,
                    name: label.clone(),
                    sample_rate_hz: Some(cfg.sample_rate),
                    channels: Some(cfg.channels),
                })
                .collect();
            let audio_inputs: Vec<NamedAudioTrackInput<'_>> = audio_snapshots
                .iter()
                .map(|(label, cfg, pkts)| NamedAudioTrackInput {
                    label: label.as_str(),
                    config: cfg,
                    packets: pkts.as_slice(),
                })
                .collect();

            match write_gop_snapshot_av_mp4_tracks_file(
                &out_path,
                &video_config,
                &v_snapshot,
                &audio_inputs,
            ) {
                Ok(summary) => {
                    if !clip_bookmarks.is_empty()
                        && let Err(err) = write_bookmarks_sidecar(&out_path, &clip_bookmarks)
                    {
                        warn!(error = %err, "failed to write clip bookmarks sidecar");
                    }
                    let expected_frames = summary.duration_secs() * f64::from(fps_nom);
                    let vfr_drop_flag = expected_frames >= 5.0
                        && (summary.video_samples as f64) < expected_frames * 0.96;
                    let sidecar_clip_id = out_path
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| filename.clone());
                    let sidecar = ClipSidecar {
                        clip_id: sidecar_clip_id,
                        filename: filename.clone(),
                        game_exe: trigger_game_exe.clone(),
                        game: trigger_game.clone(),
                        game_mode: trigger_game_mode.clone(),
                        map_name: trigger_map_name.clone(),
                        recorded_utc_ms: clip_start_unix_ms,
                        duration_ms: (summary.duration_secs() * 1000.0).round().max(0.0) as u64,
                        size_bytes: Some(summary.bytes_written),
                        audio_tracks: audio_track_metas,
                        tags: trigger_tags.clone(),
                        bookmarks: clip_bookmarks
                            .iter()
                            .map(|b| ClipBookmarkMeta {
                                offset_ms: (b.offset_secs * 1000.0).round().max(0.0) as u64,
                                label: b.label.clone(),
                                source: Some(if is_auto_clip { "auto-clip" } else { "manual" }.into()),
                            })
                            .collect(),
                        match_id: trigger_match_id.clone(),
                        round: trigger_round,
                        local_agent: trigger_local_agent.clone(),
                        clock: ClipClockMeta {
                            clip_start_qpc: Some(v_start_qpc.as_hns()),
                            qpc_freq: Some(HNS_PER_SECOND),
                            clip_start_unix_ms,
                            fps_nom: Some(fps_nom),
                            vfr_drop_flag: Some(vfr_drop_flag),
                            resolution: Some(resolution),
                        },
                        ..ClipSidecar::default()
                    };
                    if let Err(err) = write_sidecar_atomic(&clip_sidecar_path(&out_path), &sidecar) {
                        warn!(error = %err, "failed to write open .wisp.json clip sidecar");
                    }
                    if let Some(ref bus) = companion_bus {
                        bus.publish(CompanionEvent::ClipSaved {
                            clip_path: out_path.clone(),
                            sidecar: Box::new(sidecar),
                        });
                    }
                    if let Some(ref manifest) = audio_manifest {
                        let sidecar = audio_manifest_sidecar_path(&out_path);
                        match serde_json::to_string_pretty(manifest) {
                            Ok(json) => {
                                if let Err(err) =
                                    write_bytes_atomic(&sidecar, "tmp", json.as_bytes())
                                {
                                    warn!(
                                        error = %err,
                                        path = %sidecar.display(),
                                        "failed to write 7-track audio manifest sidecar"
                                    );
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "failed to serialize 7-track audio manifest");
                            }
                        }
                    }
                    let flush_ms = flush_start.elapsed().as_secs_f64() * 1000.0;
                    info!(
                        path = %out_path.display(),
                        auto = is_auto_clip,
                        label = %trigger_label,
                        tags = ?trigger_tags,
                        game_mode = ?trigger_game_mode,
                        map = ?trigger_map_name,
                        round = ?trigger_round,
                        duration_s = format_args!("{:.2}", summary.duration_secs()),
                        size_mb = format_args!("{:.2}", summary.bytes_written as f64 / (1024.0 * 1024.0)),
                        video_samples = summary.video_samples,
                        audio_samples = summary.audio_samples,
                        bookmarks = bookmark_count,
                        flush_ms = format_args!("{:.1}", flush_ms),
                        "saved Instant Replay clip"
                    );
                    let dur_secs = summary.duration_secs();
                    let size_mb = summary.bytes_written as f64 / (1024.0 * 1024.0);
                    // Auto-clipping stays 100% silent (no pop-up notifications mid-game so it
                    // never disrupts a player's focus); full details are logged above.
                    if !is_auto_clip {
                        let mark_suffix = if bookmark_count > 0 {
                            format!(" · ★{bookmark_count}")
                        } else {
                            String::new()
                        };
                        let toast_badge = if is_short {
                            "SHORT CLIP".to_string()
                        } else {
                            "CLIP SAVED".to_string()
                        };
                        emit_toast(
                            &on_toast,
                            ToastMessage {
                                tone: ToastTone::Success,
                                badge: toast_badge,
                                title: format!("{dur_secs:.1}s · {size_mb:.1} MB{mark_suffix}"),
                                subtitle: filename.clone(),
                                primary_action: Some(ToastAction {
                                    label: "PLAY".to_string(),
                                    path: out_path.clone(),
                                }),
                                folder_path: Some(clips_dir.clone()),
                                force_show: false,
                                duration_ms: DEFAULT_TOAST_DURATION_MS,
                            },
                        );
                    }
                    let has_clip_meta = trigger_game.is_some()
                        || trigger_game_exe.is_some()
                        || trigger_game_mode.is_some()
                        || trigger_map_name.is_some()
                        || !trigger_tags.is_empty()
                        || trigger_match_id.is_some()
                        || trigger_round.is_some()
                        || clip_start_unix_ms.is_some()
                        || trigger_local_agent.is_some();
                    let clip_meta = has_clip_meta.then_some(ClipEventMeta {
                        game: trigger_game,
                        game_exe: trigger_game_exe,
                        game_mode: trigger_game_mode,
                        map_name: trigger_map_name,
                        tags: trigger_tags,
                        match_id: trigger_match_id,
                        round: trigger_round,
                        vrf_offset_ms: None,
                        vrf_player_slot: None,
                        clip_start_unix_ms,
                        local_agent: trigger_local_agent,
                    });
                    persist_clip_meta_and_run_retention(&clips_dir, &filename, clip_meta, retention);
                    let mut st = status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.last_saved_clip = Some(SavedClipInfo {
                        path: out_path,
                        filename,
                        size_bytes: summary.bytes_written,
                        duration_secs: dur_secs,
                        flush_ms,
                        has_audio,
                        bookmark_count,
                        created_label,
                    });
                    st.clips_saved_session = st.clips_saved_session.saturating_add(1);
                    st.last_error = None;
                }
                Err(MuxError::EmptyStream | MuxError::NoVideoSamples) => {
                    warn!(
                        auto = is_auto_clip,
                        label = %trigger_label,
                        "streamed empty video snapshot during clip flush"
                    );
                }
                Err(err) => {
                    error!(
                        error = %err,
                        auto = is_auto_clip,
                        label = %trigger_label,
                        path = %out_path.display(),
                        "failed to flush MP4 clip"
                    );
                    if !is_auto_clip {
                        emit_toast(
                            &on_toast,
                            ToastMessage::simple(
                                ToastTone::Error,
                                "SAVE FAILED",
                                "Could not save MP4 clip",
                                err.to_string(),
                            ),
                        );
                    }
                    let mut st = status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.last_error = Some(format!("Clip save failed: {err}"));
                }
            }
        });
    }

    fn capture_screenshot_now(
        &self,
        clips_dir: PathBuf,
        status: Arc<Mutex<EngineStatus>>,
        on_toast: Option<ToastEmitFn>,
    ) {
        let start = Instant::now();
        let frame_rgba = match self
            .latest_slot
            .capture_raw_frame(Duration::from_millis(50))
        {
            Ok(Some((tex, _))) => capture_d3d11_texture_rgba(&self.d3d11, &tex),
            _ => capture_primary_screen_rgba(),
        };
        spawn_screenshot_save(
            frame_rgba.map_err(|e| e.to_string()),
            clips_dir,
            status,
            start,
            on_toast,
        );
    }
}

/// Persist optional [`ClipEventMeta`] into `.wisp/library.toml` and run auto-cleanup retention
/// without clobbering existing favourites if the library metadata file cannot be parsed.
pub(crate) fn persist_clip_meta_and_run_retention(
    clips_dir: &Path,
    filename: &str,
    clip_meta: Option<ClipEventMeta>,
    retention: Option<(u32, u32)>,
) {
    let run_retention = retention.is_some_and(|(max_gb, max_days)| max_gb > 0 || max_days > 0);
    if clip_meta.is_none() && !run_retention {
        return;
    }
    match LibraryMetadata::try_load(clips_dir) {
        Ok(mut lib_meta) => {
            if let Some(meta) = clip_meta {
                lib_meta.set_clip_meta(filename, meta);
                if let Err(err) = lib_meta.save(clips_dir) {
                    warn!(error = %err, "failed to save clip event metadata to .wisp/library.toml");
                }
            }
            if let Some((max_gb, max_days)) = retention
                && (max_gb > 0 || max_days > 0)
            {
                let rep = run_storage_retention(
                    clips_dir,
                    &mut lib_meta,
                    max_gb,
                    max_days,
                    SystemTime::now(),
                );
                if rep.total_deleted() > 0 {
                    info!(
                        deleted_age = rep.deleted_by_age,
                        deleted_size = rep.deleted_by_size,
                        freed_mb =
                            format_args!("{:.1}", rep.freed_bytes as f64 / (1024.0 * 1024.0)),
                        protected_favourites = rep.protected_favourites,
                        "auto-cleanup storage retention pruned old clips"
                    );
                }
            }
        }
        Err(err) => {
            warn!(
                error = %err,
                "skipping library metadata save & retention because library metadata failed to load (preserving existing favourites)"
            );
        }
    }
}

const AAC_FRAME_DURATION_HNS: i64 = (1024 * HNS_PER_SECOND) / (AUDIO_SAMPLE_RATE as i64); // 213_333 HNS

/// Compute the exact rational QPC offset (in 100 ns ticks) of AAC frame index `frame_idx`
/// without integer truncation drift (`frame_idx * 1024 / 48_000 * 10_000_000`).
#[inline]
fn aac_frame_offset_hns(frame_idx: usize) -> i64 {
    let num = (frame_idx as i128) * 1024 * i128::from(HNS_PER_SECOND);
    (num / i128::from(AUDIO_SAMPLE_RATE)) as i64
}

/// Assemble all seven Phase 3 audio tracks in canonical [`AudioTrackCategory::ALL`] order
/// (`MasterMix`, `DesktopAll`, `Game`, `VoiceChat`, `Browsers`, `Music`, `Microphone`) and
/// complete the [`CaptureManifest`] sidecar with every category plus uncategorized disclosure.
///
/// `SevenTrackPerAppGuard` intentionally runs `ProcessIsolationCoordinator` with
/// `DesktopAllMode::Disabled` because the primary `wasapi-mixer` thread already captures the
/// unducked system loopback into `desktop_audio_ring`, avoiding duplicate loopback sessions.
#[derive(Clone, Copy, Debug, Default)]
struct AudioAlignmentStats {
    pad_frames: u64,
    recovery_events: u64,
    max_drift_ms: f64,
}

impl AudioAlignmentStats {
    fn merge(&mut self, other: Self) {
        self.pad_frames = self.pad_frames.saturating_add(other.pad_frames);
        self.recovery_events = self.recovery_events.saturating_add(other.recovery_events);
        if other.max_drift_ms > self.max_drift_ms {
            self.max_drift_ms = other.max_drift_ms;
        }
    }
}

fn record_alignment_telemetry(status: &Arc<Mutex<EngineStatus>>, stats: AudioAlignmentStats) {
    if stats.pad_frames == 0 && stats.recovery_events == 0 && stats.max_drift_ms <= 0.0 {
        return;
    }
    let mut st = status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    st.runtime_telemetry.aac_alignment_pad_frames = st
        .runtime_telemetry
        .aac_alignment_pad_frames
        .saturating_add(stats.pad_frames);
    st.runtime_telemetry.aac_alignment_recovery_events = st
        .runtime_telemetry
        .aac_alignment_recovery_events
        .saturating_add(stats.recovery_events);
    if stats.max_drift_ms > st.runtime_telemetry.aac_alignment_max_drift_ms {
        st.runtime_telemetry.aac_alignment_max_drift_ms = stats.max_drift_ms;
    }
}

type AssembledAudioTrack = (String, AudioCodecConfig, Vec<EncodedAudioPacket>);

enum PendingFlushAudio {
    None,
    SevenTrack {
        acfg: AudioCodecConfig,
        raw_by_category: BTreeMap<AudioTrackCategory, Vec<EncodedAudioPacket>>,
        base_manifest: Box<CaptureManifest>,
        silent_aac_frame: Option<Arc<[u8]>>,
        desktop_captured: bool,
        mic_captured: bool,
    },
    Standard {
        acfg: AudioCodecConfig,
        raw_tracks: Vec<(&'static str, Vec<EncodedAudioPacket>)>,
        silent_aac_frame: Option<Arc<[u8]>>,
    },
}

fn resolve_pending_flush_audio(
    pending: PendingFlushAudio,
    v_start_qpc: QpcTimestamp,
    v_end_qpc: QpcTimestamp,
    status: &Arc<Mutex<EngineStatus>>,
) -> (Vec<AssembledAudioTrack>, Option<CaptureManifest>) {
    match pending {
        PendingFlushAudio::None => (Vec::new(), None),
        PendingFlushAudio::SevenTrack {
            acfg,
            raw_by_category,
            base_manifest,
            silent_aac_frame,
            desktop_captured,
            mic_captured,
        } => {
            let (tracks, manifest, align_stats) = assemble_seven_track_clip_bundle_with_stats(
                &acfg,
                &raw_by_category,
                *base_manifest,
                v_start_qpc,
                v_end_qpc,
                silent_aac_frame.as_ref(),
                desktop_captured,
                mic_captured,
            );
            record_alignment_telemetry(status, align_stats);
            (tracks, Some(manifest))
        }
        PendingFlushAudio::Standard {
            acfg,
            raw_tracks,
            silent_aac_frame,
        } => {
            let mut audio_snapshots = Vec::with_capacity(raw_tracks.len());
            let mut total_align = AudioAlignmentStats::default();
            for (label, raw_pkts) in raw_tracks {
                if !raw_pkts.is_empty() {
                    let (aligned, stats) = align_audio_packets_to_video_with_stats(
                        &raw_pkts,
                        v_start_qpc,
                        Some(v_end_qpc),
                        silent_aac_frame.as_ref(),
                        false,
                    );
                    total_align.merge(stats);
                    audio_snapshots.push((label.to_string(), acfg.clone(), aligned));
                }
            }
            record_alignment_telemetry(status, total_align);
            (audio_snapshots, None)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn assemble_seven_track_clip_bundle_with_stats(
    acfg: &AudioCodecConfig,
    raw_by_category: &BTreeMap<AudioTrackCategory, Vec<EncodedAudioPacket>>,
    mut manifest: CaptureManifest,
    v_start_qpc: QpcTimestamp,
    v_end_qpc: QpcTimestamp,
    silent_frame: Option<&Arc<[u8]>>,
    desktop_captured: bool,
    mic_captured: bool,
) -> (
    Vec<AssembledAudioTrack>,
    CaptureManifest,
    AudioAlignmentStats,
) {
    let mut tracks = Vec::with_capacity(AudioTrackCategory::ALL.len());
    let mut total_stats = AudioAlignmentStats::default();
    for cat in AudioTrackCategory::ALL {
        let raw_pkts = raw_by_category.get(&cat).map(Vec::as_slice).unwrap_or(&[]);
        let (aligned, stats) = align_audio_packets_to_video_with_stats(
            raw_pkts,
            v_start_qpc,
            Some(v_end_qpc),
            silent_frame,
            true,
        );
        total_stats.merge(stats);
        if !aligned.is_empty() {
            tracks.push((cat.handler_name().to_string(), acfg.clone(), aligned));
        }
    }

    for cat in AudioTrackCategory::ALL {
        let default_confidence = match cat {
            AudioTrackCategory::MasterMix => SourceConfidence::IsolatedVerified,
            AudioTrackCategory::DesktopAll => {
                if desktop_captured {
                    SourceConfidence::IsolatedVerified
                } else {
                    SourceConfidence::Unavailable {
                        reason: "desktop audio capture disabled".into(),
                    }
                }
            }
            AudioTrackCategory::Microphone => {
                if mic_captured {
                    SourceConfidence::IsolatedVerified
                } else {
                    SourceConfidence::Unavailable {
                        reason: "microphone capture disabled".into(),
                    }
                }
            }
            _ => SourceConfidence::IsolatedVerified,
        };
        manifest
            .categories
            .entry(cat)
            .or_insert_with(|| CategoryManifestEntry {
                category: cat,
                root_pids: Vec::new(),
                processes: Vec::new(),
                confidence: default_confidence,
                active_intervals: Vec::new(),
            });
    }

    (tracks, manifest, total_stats)
}

#[cfg(test)]
fn align_audio_packets_to_video(
    packets: &[EncodedAudioPacket],
    v_start_qpc: QpcTimestamp,
    v_end_qpc: Option<QpcTimestamp>,
    silent_frame: Option<&Arc<[u8]>>,
    pad_if_empty: bool,
) -> Vec<EncodedAudioPacket> {
    align_audio_packets_to_video_with_stats(
        packets,
        v_start_qpc,
        v_end_qpc,
        silent_frame,
        pad_if_empty,
    )
    .0
}

/// Align snapshotted AAC packets to `[v_start_qpc, v_end_qpc]` against the exact cumulative
/// 48 kHz / 1024-sample AAC frame clock by inserting valid silent AAC-LC frames across any
/// leading offset, mid-stream silence/restart/hot-reload gap (up to 20 minutes), or trailing tail.
/// Guarantees every real audio packet lands within `<= +/-10.67 ms` (`< 15 ms` budget) of its
/// true QPC timestamp with zero cumulative drift across restarts or long pauses.
fn align_audio_packets_to_video_with_stats(
    packets: &[EncodedAudioPacket],
    v_start_qpc: QpcTimestamp,
    v_end_qpc: Option<QpcTimestamp>,
    silent_frame: Option<&Arc<[u8]>>,
    pad_if_empty: bool,
) -> (Vec<EncodedAudioPacket>, AudioAlignmentStats) {
    const MAX_PAD_FRAMES: usize = 48 * 1200; // >= 20 minutes @ 48 kHz / 1024 samples
    let mut stats = AudioAlignmentStats::default();
    let Some(silent) = silent_frame else {
        return (packets.to_vec(), stats);
    };
    let start_hns = v_start_qpc.as_hns();
    if packets.is_empty() {
        if !pad_if_empty {
            return (Vec::new(), stats);
        }
        let span_hns = v_end_qpc
            .map(|end| end.as_hns().saturating_sub(start_hns))
            .unwrap_or(AAC_FRAME_DURATION_HNS);
        let pad_count = (((span_hns + AAC_FRAME_DURATION_HNS / 2) / AAC_FRAME_DURATION_HNS)
            .clamp(1, MAX_PAD_FRAMES as i64)) as usize;
        let mut out = Vec::with_capacity(pad_count);
        for i in 0..pad_count {
            let pts = start_hns + aac_frame_offset_hns(i);
            out.push(EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(pts),
                duration_hns: AAC_FRAME_DURATION_HNS,
                data: Arc::clone(silent),
            });
        }
        stats.pad_frames = pad_count as u64;
        return (out, stats);
    }

    let mut out = Vec::with_capacity(packets.len() + 64);
    for pkt in packets {
        let pkt_pts = pkt.pts_hns.as_hns();
        let next_clock_hns = start_hns + aac_frame_offset_hns(out.len());
        let drift_hns = pkt_pts.saturating_sub(next_clock_hns);
        // Round to nearest AAC frame (`>= half a frame` = 10.67 ms) so every packet stays within
        // `+/-10.67 ms` (`<= 15 ms`) of its QPC timestamp with zero cumulative drift.
        if drift_hns >= AAC_FRAME_DURATION_HNS / 2 {
            let pad_count = (((drift_hns + AAC_FRAME_DURATION_HNS / 2) / AAC_FRAME_DURATION_HNS)
                .min(MAX_PAD_FRAMES as i64)) as usize;
            stats.pad_frames = stats.pad_frames.saturating_add(pad_count as u64);
            stats.recovery_events = stats.recovery_events.saturating_add(1);
            for _ in 0..pad_count {
                let pts = start_hns + aac_frame_offset_hns(out.len());
                out.push(EncodedAudioPacket {
                    pts_hns: QpcTimestamp::from_hns(pts),
                    duration_hns: AAC_FRAME_DURATION_HNS,
                    data: Arc::clone(silent),
                });
            }
        }
        let placed_clock_hns = start_hns + aac_frame_offset_hns(out.len());
        let residual_ms = (pkt_pts - placed_clock_hns).abs() as f64 / 10_000.0;
        if residual_ms > stats.max_drift_ms {
            stats.max_drift_ms = residual_ms;
        }
        out.push(pkt.clone());
    }

    if let Some(end_qpc) = v_end_qpc {
        let next_clock_hns = start_hns + aac_frame_offset_hns(out.len());
        let trail_gap = end_qpc.as_hns().saturating_sub(next_clock_hns);
        if trail_gap >= AAC_FRAME_DURATION_HNS / 2 {
            let pad_count = (((trail_gap + AAC_FRAME_DURATION_HNS / 2) / AAC_FRAME_DURATION_HNS)
                .min(MAX_PAD_FRAMES as i64)) as usize;
            stats.pad_frames = stats.pad_frames.saturating_add(pad_count as u64);
            for _ in 0..pad_count {
                let pts = start_hns + aac_frame_offset_hns(out.len());
                out.push(EncodedAudioPacket {
                    pts_hns: QpcTimestamp::from_hns(pts),
                    duration_hns: AAC_FRAME_DURATION_HNS,
                    data: Arc::clone(silent),
                });
            }
        }
    }

    (out, stats)
}

fn mix_i16_le_pcm_with_sys_gain(
    sys_pcm: &[u8],
    mic_pcm: &[u8],
    start_sys_gain: f32,
    end_sys_gain: f32,
    out: &mut Vec<u8>,
) {
    if (start_sys_gain - 1.0).abs() < 1e-4 && (end_sys_gain - 1.0).abs() < 1e-4 {
        mix_i16_le_pcm(sys_pcm, mic_pcm, out);
        return;
    }
    let len = sys_pcm.len().min(mic_pcm.len()) & !3;
    let frames = len / 4;
    out.clear();
    out.reserve(len);
    let inv_frames = if frames > 1 {
        1.0 / ((frames - 1) as f32)
    } else {
        0.0
    };
    for (idx, (sf, mf)) in sys_pcm[..len]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(mic_pcm[..len].as_chunks::<4>().0.iter())
        .enumerate()
    {
        let t = (idx as f32) * inv_frames;
        let g = start_sys_gain + (end_sys_gain - start_sys_gain) * t;
        for ch in 0..2 {
            let off = ch * 2;
            let sa = (f32::from(i16::from_le_bytes([sf[off], sf[off + 1]])) * g).round() as i32;
            let sb = i32::from(i16::from_le_bytes([mf[off], mf[off + 1]]));
            let sum = (sa + sb).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
            out.extend_from_slice(&sum.to_le_bytes());
        }
    }
}

fn mix_i16_le_pcm(a: &[u8], b: &[u8], out: &mut Vec<u8>) {
    let len = a.len().min(b.len()) & !1;
    out.clear();
    out.reserve(len);
    for (ca, cb) in a[..len]
        .as_chunks::<2>()
        .0
        .iter()
        .zip(b[..len].as_chunks::<2>().0.iter())
    {
        let sa = i32::from(i16::from_le_bytes([ca[0], ca[1]]));
        let sb = i32::from(i16::from_le_bytes([cb[0], cb[1]]));
        let sum = (sa + sb).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        out.extend_from_slice(&sum.to_le_bytes());
    }
}

fn f32_stereo_to_i16_le_pcm(frames: &[[f32; 2]], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(frames.len() * 4);
    for &[l, r] in frames {
        let li = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        let ri = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&li.to_le_bytes());
        out.extend_from_slice(&ri.to_le_bytes());
    }
}

/// Lazy per-application WASAPI process-loopback supervisor for `SevenTrackPerApp` mode (`P3-02`).
///
/// Only allocated when `AudioTrackMode::SevenTrackPerApp` is active with desktop capture enabled.
/// Inactive app categories keep zero encoders and zero ring buffers allocated (`0%` incremental cost).
struct SevenTrackPerAppGuard {
    stop: Arc<AtomicBool>,
    lookback_secs: Arc<AtomicU32>,
    max_ring_bytes: Arc<AtomicUsize>,
    app_rings: Arc<Mutex<BTreeMap<AudioTrackCategory, Arc<Mutex<AudioRingBuffer>>>>>,
    manifest: Arc<Mutex<CaptureManifest>>,
    join: Option<JoinHandle<()>>,
}

/// Returns `true` when an auto-detected foreground/captured executable should be routed to
/// `AudioTrackCategory::Game` via `CategoryPolicy::active_game_process` (rejects browsers, voice
/// chat, music players, Windows shell utilities, IDEs, and Wisp itself).
fn is_auto_game_candidate_allowed(policy: &CategoryPolicy, exe_lower: &str) -> bool {
    const NON_GAME_SHELL_EXES: &[&str] = &[
        "explorer.exe",
        "dwm.exe",
        "shellexperiencehost.exe",
        "searchhost.exe",
        "searchapp.exe",
        "startmenuexperiencehost.exe",
        "lockapp.exe",
        "applicationframehost.exe",
        "taskmgr.exe",
        "cmd.exe",
        "powershell.exe",
        "pwsh.exe",
        "windowsterminal.exe",
        "code.exe",
        "devenv.exe",
        "obs64.exe",
        "obs32.exe",
        "wisp.exe",
        "notepad.exe",
        "snippingtool.exe",
        "screenclippinghost.exe",
        "mstsc.exe",
    ];
    if exe_lower.is_empty()
        || NON_GAME_SHELL_EXES.contains(&exe_lower)
        || policy.voice_chat_exes.contains(exe_lower)
        || policy.browser_exes.contains(exe_lower)
        || policy.music_exes.contains(exe_lower)
    {
        return false;
    }
    if let Some(&override_cat) = policy.overrides.get(exe_lower)
        && override_cat != AudioTrackCategory::Game
    {
        return false;
    }
    true
}

impl SevenTrackPerAppGuard {
    #[allow(clippy::too_many_arguments)]
    fn start(
        capture_target: CaptureTarget,
        lookback_secs: u16,
        max_ring_bytes: usize,
        bitrate_kbps: u32,
        silent_aac_frame: Option<Arc<[u8]>>,
        live_bus: Arc<PerAppLiveBus>,
        custom_app_overrides: Arc<Mutex<BTreeMap<String, AudioTrackCategory>>>,
        custom_app_rev: Arc<AtomicU64>,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let lookback_atomic = Arc::new(AtomicU32::new(u32::from(lookback_secs)));
        let max_bytes_atomic = Arc::new(AtomicUsize::new(max_ring_bytes));
        let app_rings: Arc<Mutex<BTreeMap<AudioTrackCategory, Arc<Mutex<AudioRingBuffer>>>>> =
            Arc::new(Mutex::new(BTreeMap::new()));
        let manifest = Arc::new(Mutex::new(CaptureManifest::default()));

        let stop_bg = Arc::clone(&stop);
        let lookback_bg = Arc::clone(&lookback_atomic);
        let max_bytes_bg = Arc::clone(&max_bytes_atomic);
        let rings_bg = Arc::clone(&app_rings);
        let manifest_bg = Arc::clone(&manifest);

        let join = thread::Builder::new()
            .name("wisp-audio-per-app".into())
            .spawn(move || {
                let _winrt = match WinRtGuard::init_mta() {
                    Ok(g) => g,
                    Err(err) => {
                        warn!(error = %err, "per-app audio thread MTA init failed");
                        return;
                    }
                };
                let origin_qpc = query_qpc_timestamp()
                    .map(|q| q.as_hns())
                    .unwrap_or_default();
                let mut seen_override_rev = custom_app_rev.load(Ordering::Relaxed);
                let initial_overrides = custom_app_overrides
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let policy = CategoryPolicy {
                    self_pid: Some(std::process::id()),
                    overrides: initial_overrides,
                    ..CategoryPolicy::default()
                };
                let enabled: BTreeSet<AudioTrackCategory> =
                    AudioTrackCategory::ISOLATED_APP_CATEGORIES
                        .into_iter()
                        .collect();
                let mut coordinator = ProcessIsolationCoordinator::new(
                    WasapiProcessLoopbackBackend,
                    WasapiSessionDirectory::new(),
                    policy,
                    enabled,
                    DesktopAllMode::Disabled,
                    origin_qpc,
                );
                let watcher = match WasapiTopologyWatcher::start() {
                    Ok(w) => Some(w),
                    Err(err) => {
                        warn!(error = %err, "WASAPI topology watcher unavailable; using 1s periodic reconcile");
                        None
                    }
                };

                let mut encoders: BTreeMap<AudioTrackCategory, NativeAacEncoder> = BTreeMap::new();
                let mut silence_trackers: BTreeMap<AudioTrackCategory, StemSilenceTracker> =
                    BTreeMap::new();
                let mut pcm_scratch: Vec<u8> = Vec::with_capacity(1920);
                let mut aac_scratch: Vec<EncodedAudioPacket> = Vec::with_capacity(8);
                let mut silent_pts_scratch: Vec<i64> = Vec::with_capacity(4);
                let mut stem_scratch = Vec::with_capacity(32);
                let mut topo_events: Vec<AudioTopologyEvent> = Vec::with_capacity(16);
                let mut last_reconcile = Instant::now() - Duration::from_secs(2);
                let mut sticky_active_game: Option<ProcessKey> = None;
                let mut active_game_detector = ActiveGameDetector::new();

                while !stop_bg.load(Ordering::Relaxed) {
                    let now_qpc = query_qpc_timestamp()
                        .map(|q| q.as_hns())
                        .unwrap_or(origin_qpc);
                    let cur_override_rev = custom_app_rev.load(Ordering::Relaxed);
                    let overrides_changed = cur_override_rev != seen_override_rev;
                    if overrides_changed {
                        seen_override_rev = cur_override_rev;
                        coordinator.policy_mut().overrides = custom_app_overrides
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                    }
                    topo_events.clear();
                    if let Some(ref w) = watcher {
                        w.drain_events(&mut topo_events);
                    }
                    if overrides_changed
                        || !topo_events.is_empty()
                        || last_reconcile.elapsed() >= Duration::from_secs(1)
                    {
                        last_reconcile = Instant::now();
                        // Keep `active_game_process` synced with the captured window or active
                        // fullscreen game (sticky while alive so Alt-Tab never drops Game audio),
                        // validating the cached HWND cheaply before falling back to a full scan.
                        if let Some(cand) = active_game_detector.detect(&capture_target)
                            && is_auto_game_candidate_allowed(
                                coordinator.policy(),
                                &cand.exe_name,
                            )
                        {
                            sticky_active_game = Some(ProcessKey {
                                pid: cand.pid,
                                creation_time_100ns: cand.creation_time_100ns,
                            });
                        } else if let Some(prev) = sticky_active_game
                            && !is_process_key_alive(prev.pid, prev.creation_time_100ns)
                        {
                            sticky_active_game = None;
                        }
                        coordinator.policy_mut().active_game_process = sticky_active_game;
                        if topo_events.iter().any(|ev| {
                            matches!(
                                ev,
                                AudioTopologyEvent::DefaultRenderDeviceChanged { .. }
                                    | AudioTopologyEvent::DeviceStateChanged { .. }
                                    | AudioTopologyEvent::DeviceAdded { .. }
                                    | AudioTopologyEvent::DeviceRemoved { .. }
                            )
                        }) {
                            coordinator.invalidate_endpoint_cache();
                        }
                        if let Err(err) = coordinator.reconcile(now_qpc) {
                            debug!(error = %err, "per-app process loopback reconcile failed");
                        }
                        *manifest_bg
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            coordinator.manifest().clone();
                    }

                    if coordinator.active_stream_count() > 0 {
                        stem_scratch.clear();
                        // Trail emission by 60 ms behind wall QPC so Windows `audiodg.exe`
                        // process-loopback packets arriving under GPU load never get split
                        // across half-empty 10 ms ticks (0 ms A/V offset: frames carry exact QPC PTS).
                        let emit_until = now_qpc.saturating_sub(6 * STEM_FRAME_HNS);
                        coordinator.poll_and_emit(emit_until, &mut stem_scratch);
                        let get_or_create_stem_ring = |cat: AudioTrackCategory| {
                            let mut map = rings_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            Arc::clone(map.entry(cat).or_insert_with(|| {
                                let lb = lookback_bg.load(Ordering::Relaxed) as u16;
                                let mb = max_bytes_bg.load(Ordering::Relaxed);
                                Arc::new(Mutex::new(AudioRingBuffer::new(lb, mb)))
                            }))
                        };
                        for frame in stem_scratch.drain(..) {
                            let cat = frame.category;
                            if !cat.is_isolated_app() {
                                continue;
                            }
                            live_bus.push_category_frame(cat, &frame.pcm_48k_stereo_f32);
                            // Silence-skipping diet: if an active isolated app (e.g. idle Discord
                            // or browser tab) stays below `-75 dBFS` for `> 100 ms`, drop the
                            // active encoder (so stale pre-silence partial PCM can never flush out
                            // of order on speech resume) and emit cached zero-copy `silent_aac_frame`.
                            if let Some(ref silent_pkt) = silent_aac_frame
                                && silence_trackers
                                    .entry(cat)
                                    .or_default()
                                    .observe_stem_frame(&frame, &mut silent_pts_scratch)
                            {
                                encoders.remove(&cat);
                                if !silent_pts_scratch.is_empty() {
                                    let ring_arc = get_or_create_stem_ring(cat);
                                    let mut ring = ring_arc
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    for pts in silent_pts_scratch.drain(..) {
                                        ring.push(EncodedAudioPacket {
                                            pts_hns: QpcTimestamp::from_hns(pts),
                                            duration_hns: AAC_FRAME_DURATION_HNS,
                                            data: Arc::clone(silent_pkt),
                                        });
                                    }
                                }
                                continue;
                            }
                            let stem_kbps = effective_stem_bitrate_kbps(cat, bitrate_kbps);
                            let enc = match encoders.entry(cat) {
                                std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                                std::collections::btree_map::Entry::Vacant(v) => {
                                    match NativeAacEncoder::new(
                                        AUDIO_SAMPLE_RATE,
                                        AUDIO_CHANNELS,
                                        stem_kbps,
                                    ) {
                                        Ok(e) => v.insert(e),
                                        Err(err) => {
                                            warn!(
                                                category = ?cat,
                                                error = %err,
                                                "failed to create lazy AAC encoder for per-app stem"
                                            );
                                            continue;
                                        }
                                    }
                                }
                            };
                            f32_stereo_to_i16_le_pcm(&frame.pcm_48k_stereo_f32, &mut pcm_scratch);
                            aac_scratch.clear();
                            if enc
                                .encode_pcm(
                                    &pcm_scratch,
                                    QpcTimestamp::from_hns(frame.pts_qpc_hns),
                                    STEM_FRAME_HNS,
                                    &mut aac_scratch,
                                )
                                .is_ok()
                                && !aac_scratch.is_empty()
                            {
                                let ring_arc = get_or_create_stem_ring(cat);
                                let mut ring = ring_arc
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                for pkt in aac_scratch.drain(..) {
                                    ring.push(pkt);
                                }
                            }
                        }
                        thread::sleep(Duration::from_millis(10));
                    } else {
                        // Low-CPU idle poll (25 ms sleep keeps topology-event attach latency
                        // well under 50 ms while keeping idle CPU near 0%).
                        if !stop_bg.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(25));
                        }
                    }
                }

                coordinator.stop_all();
                drop(watcher);
            })
            .ok();

        Self {
            stop,
            lookback_secs: lookback_atomic,
            max_ring_bytes: max_bytes_atomic,
            app_rings,
            manifest,
            join,
        }
    }

    fn resize(&self, lookback_secs: u16, max_ring_bytes: usize) {
        self.lookback_secs
            .store(u32::from(lookback_secs), Ordering::Relaxed);
        self.max_ring_bytes.store(max_ring_bytes, Ordering::Relaxed);
        let rings: Vec<Arc<Mutex<AudioRingBuffer>>> = self
            .app_rings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for ring in rings {
            ring.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .set_limits(lookback_secs, max_ring_bytes);
        }
    }

    fn snapshot_category_packets(
        &self,
        category: AudioTrackCategory,
        v_start_qpc: QpcTimestamp,
        v_end_qpc: QpcTimestamp,
    ) -> Vec<EncodedAudioPacket> {
        let ring_opt = self
            .app_rings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&category)
            .cloned();
        ring_opt
            .map(|r| {
                r.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .snapshot_range(v_start_qpc, v_end_qpc)
            })
            .unwrap_or_default()
    }

    fn drain_up_to(&self, cutoff_qpc_hns: QpcTimestamp) {
        let rings: Vec<Arc<Mutex<AudioRingBuffer>>> = self
            .app_rings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        for ring in rings {
            ring.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .drain_up_to(cutoff_qpc_hns);
        }
    }

    fn snapshot_manifest(&self) -> CaptureManifest {
        self.manifest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn snapshot_telemetry(&self) -> LifecycleTelemetry {
        self.manifest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .telemetry
    }

    fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for SevenTrackPerAppGuard {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

struct AudioPipelineBundle {
    audio_ring: Arc<Mutex<AudioRingBuffer>>,
    desktop_audio_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    mic_audio_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    seven_track_guard: Option<SevenTrackPerAppGuard>,
    audio_config: AudioCodecConfig,
    silent_aac_frame: Option<Arc<[u8]>>,
    audio_guard: WasapiCaptureGuard,
}

#[allow(clippy::too_many_arguments)]
fn start_audio_pipeline(
    cfg: &AppConfig,
    existing_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    existing_desktop_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    existing_mic_ring: Option<Arc<Mutex<AudioRingBuffer>>>,
    live_mix: Arc<Mutex<AudioMixParams>>,
    submix_endpoints: Arc<Mutex<[Option<String>; SUBMIX_BUS_COUNT]>>,
    custom_app_overrides: Arc<Mutex<BTreeMap<String, AudioTrackCategory>>>,
    custom_app_rev: Arc<AtomicU64>,
    vst3_bridge: Arc<Vst3RuntimeBridge>,
    meters: Arc<AudioMeters>,
    replay_buffering_flag: Arc<AtomicBool>,
    audio_rec_active: Arc<AtomicBool>,
    audio_rec_tx: Arc<Mutex<Option<ContinuousRecAudioSender>>>,
) -> Result<AudioPipelineBundle, String> {
    let max_audio_bytes = compute_audio_ring_max_bytes(cfg);
    let audio_ring = existing_ring.unwrap_or_else(|| {
        Arc::new(Mutex::new(AudioRingBuffer::new(
            cfg.replay.lookback_secs,
            max_audio_bytes,
        )))
    });
    let seven_track_mode = cfg.audio_track_mode == AudioTrackMode::SevenTrackPerApp;
    let separate_tracks = matches!(
        cfg.audio_track_mode,
        AudioTrackMode::SeparateTracks | AudioTrackMode::SevenTrackPerApp
    ) && cfg.capture_desktop_audio
        && cfg.mic_mode.is_enabled();

    let desktop_audio_ring = (seven_track_mode && cfg.capture_desktop_audio).then(|| {
        existing_desktop_ring.unwrap_or_else(|| {
            Arc::new(Mutex::new(AudioRingBuffer::new(
                cfg.replay.lookback_secs,
                max_audio_bytes,
            )))
        })
    });
    let mic_bitrate_kbps =
        effective_stem_bitrate_kbps(AudioTrackCategory::Microphone, cfg.audio_bitrate_kbps);
    let max_mic_bytes =
        compute_isolated_stem_ring_max_bytes(cfg.replay.lookback_secs, mic_bitrate_kbps);
    let want_mic_ring = separate_tracks || (seven_track_mode && cfg.mic_mode.is_enabled());
    let mic_audio_ring = want_mic_ring.then(|| {
        existing_mic_ring.unwrap_or_else(|| {
            Arc::new(Mutex::new(AudioRingBuffer::new(
                cfg.replay.lookback_secs,
                max_mic_bytes,
            )))
        })
    });

    // Probe pure-Rust AAC encoder config synchronously (zero Media Foundation DLLs!) and generate
    // one valid silent 1024-sample AAC-LC frame for exact A/V timeline gap alignment.
    let mut probe_enc =
        NativeAacEncoder::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, cfg.audio_bitrate_kbps)
            .map_err(|e| e.to_string())?;
    let audio_cfg = probe_enc.codec_config();
    let silent_pcm = vec![0_u8; 1024 * 4]; // 1024 stereo 16-bit silent frames
    let mut silent_pkts = Vec::new();
    for i in 0..4_i64 {
        let _ = probe_enc.encode_pcm(
            &silent_pcm,
            QpcTimestamp::from_hns(i * AAC_FRAME_DURATION_HNS),
            AAC_FRAME_DURATION_HNS,
            &mut silent_pkts,
        );
    }
    let _ = probe_enc.finish(&mut silent_pkts);
    let silent_aac_frame = silent_pkts.last().map(|p| Arc::clone(&p.data));
    drop(probe_enc);

    let bitrate_kbps = cfg.audio_bitrate_kbps;
    let ring_for_cb = Arc::clone(&audio_ring);
    let desktop_ring_for_cb = desktop_audio_ring.as_ref().map(Arc::clone);
    let mic_ring_for_cb = mic_audio_ring.as_ref().map(Arc::clone);
    let capture_desktop = cfg.capture_desktop_audio;
    let capture_mic = cfg.mic_mode.is_enabled();

    let per_app_live_bus =
        (seven_track_mode && capture_desktop).then(|| Arc::new(PerAppLiveBus::new()));

    let capture_cfg = AudioCaptureConfig {
        open_system_loopback: capture_desktop,
        output_device_id: cfg.audio_output_device.clone(),
        open_microphone: capture_mic,
        mic_device_id: cfg.audio_mic_device.clone(),
        separate_tracks,
        preserve_raw_desktop_pcm: seven_track_mode && capture_desktop,
        per_app_live_bus: per_app_live_bus.as_ref().map(Arc::clone),
        submix_endpoints: Some(submix_endpoints),
        vst3_bridge: Some(vst3_bridge),
    };

    let silent_aac_for_cb = silent_aac_frame.clone();
    // Encode 10 ms PCM -> AAC-LC directly in pure Rust on the WASAPI mixer thread (zero MF/COM),
    // skipping MDCT encoding during sustained digital silence (`< -80 dBFS` for `> 100 ms`).
    let guard = WasapiCaptureGuard::start(capture_cfg, live_mix, move || {
        let mut encoder_opt: Option<NativeAacEncoder> = None;
        let mut desktop_encoder_opt: Option<NativeAacEncoder> = None;
        let mut mic_encoder_opt: Option<NativeAacEncoder> = None;
        let mut master_silence = StemSilenceTracker::default();
        let mut desktop_silence = StemSilenceTracker::default();
        let mut mic_silence = StemSilenceTracker::default();
        let mut master_pcm_scratch: Vec<u8> = Vec::with_capacity(1920);
        let mut prev_master_sys_gain = 1.0_f32;
        let mut aac_scratch: Vec<EncodedAudioPacket> = Vec::with_capacity(16);
        let mut encode_err_logged = false;

        move |chunk: &PcmAudioChunk| {
            meters.record(
                chunk.system_peak_db,
                chunk.mic_peak_db,
                chunk.mic_ptt_active,
                chunk.mic_comp_gr_db,
                chunk.system_duck_db,
                chunk.mixer_channel_db,
                chunk.mixer_submix_db,
            );

            if seven_track_mode {
                let push_replay = replay_buffering_flag.load(Ordering::Relaxed);
                let rec_tx_opt = if audio_rec_active.load(Ordering::Acquire) {
                    audio_rec_tx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                } else {
                    None
                };
                if !push_replay && rec_tx_opt.is_none() {
                    return;
                }
                if let Some(mic_pcm) = &chunk.mic_pcm_bytes {
                    // Both Desktop and Mic active: chunk.pcm_bytes = DesktopAll (unducked for
                    // clean post-save remixing), mic_pcm = Microphone. MasterMix uses custom
                    // `ClipMix` routing override when P3-05 routing matrix is active, otherwise
                    // the auto-ducked sum of DesktopAll + Microphone.
                    let master_pcm: &[u8] = if let Some(ref ov) = chunk.master_mix_override_pcm {
                        prev_master_sys_gain = chunk.system_duck_gain;
                        ov.as_slice()
                    } else {
                        mix_i16_le_pcm_with_sys_gain(
                            &chunk.pcm_bytes,
                            mic_pcm,
                            prev_master_sys_gain,
                            chunk.system_duck_gain,
                            &mut master_pcm_scratch,
                        );
                        prev_master_sys_gain = chunk.system_duck_gain;
                        master_pcm_scratch.as_slice()
                    };
                    if encode_i16_with_silence_skip(
                        &mut encoder_opt,
                        &mut master_silence,
                        silent_aac_for_cb.as_ref(),
                        bitrate_kbps,
                        master_pcm,
                        chunk.pts_hns,
                        chunk.duration_hns,
                        &mut aac_scratch,
                        &mut encode_err_logged,
                    ) {
                        dispatch_aac_packets(
                            &mut aac_scratch,
                            push_replay,
                            rec_tx_opt.as_ref(),
                            &ring_for_cb,
                            0,
                        );
                    }
                    if push_replay {
                        encode_desktop_ring(
                            &mut desktop_encoder_opt,
                            &mut desktop_silence,
                            silent_aac_for_cb.as_ref(),
                            desktop_ring_for_cb.as_ref(),
                            bitrate_kbps,
                            chunk,
                            &mut aac_scratch,
                        );
                    }
                    if let Some(ref m_ring) = mic_ring_for_cb
                        && encode_i16_with_silence_skip(
                            &mut mic_encoder_opt,
                            &mut mic_silence,
                            silent_aac_for_cb.as_ref(),
                            mic_bitrate_kbps,
                            mic_pcm,
                            chunk.pts_hns,
                            chunk.duration_hns,
                            &mut aac_scratch,
                            &mut encode_err_logged,
                        )
                    {
                        dispatch_aac_packets(
                            &mut aac_scratch,
                            push_replay,
                            rec_tx_opt.as_ref(),
                            m_ring,
                            1,
                        );
                    }
                } else if let Some(ref ov) = chunk.master_mix_override_pcm {
                    // Desktop-only 7-track mode with active routing matrix: encode routed
                    // `ClipMix` (`ov`) into `MasterMix` and preserve raw `DesktopAll` separately.
                    if encode_i16_with_silence_skip(
                        &mut encoder_opt,
                        &mut master_silence,
                        silent_aac_for_cb.as_ref(),
                        bitrate_kbps,
                        ov,
                        chunk.pts_hns,
                        chunk.duration_hns,
                        &mut aac_scratch,
                        &mut encode_err_logged,
                    ) {
                        dispatch_aac_packets(
                            &mut aac_scratch,
                            push_replay,
                            rec_tx_opt.as_ref(),
                            &ring_for_cb,
                            0,
                        );
                    }
                    if push_replay {
                        encode_desktop_ring(
                            &mut desktop_encoder_opt,
                            &mut desktop_silence,
                            silent_aac_for_cb.as_ref(),
                            desktop_ring_for_cb.as_ref(),
                            bitrate_kbps,
                            chunk,
                            &mut aac_scratch,
                        );
                    }
                } else if encode_i16_with_silence_skip(
                    &mut encoder_opt,
                    &mut master_silence,
                    silent_aac_for_cb.as_ref(),
                    bitrate_kbps,
                    &chunk.pcm_bytes,
                    chunk.pts_hns,
                    chunk.duration_hns,
                    &mut aac_scratch,
                    &mut encode_err_logged,
                ) {
                    // Single active source in 7-track mode (Desktop-only or Mic-only): encode once
                    // and share the `Arc<[u8]>` packet zero-copy between MasterMix and that source.
                    if let Some(ref rec_tx) = rec_tx_opt {
                        for pkt in &aac_scratch {
                            let _ = rec_tx.push_audio(0, pkt.clone());
                            if !capture_desktop && capture_mic {
                                let _ = rec_tx.push_audio(1, pkt.clone());
                            }
                        }
                    }
                    if push_replay {
                        {
                            let mut ring = ring_for_cb
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            for pkt in &aac_scratch {
                                ring.push(pkt.clone());
                            }
                        }
                        let secondary = if capture_desktop {
                            desktop_ring_for_cb.as_ref()
                        } else {
                            mic_ring_for_cb.as_ref()
                        };
                        if let Some(sec_ring) = secondary {
                            let mut ring = sec_ring
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            for pkt in aac_scratch.drain(..) {
                                ring.push(pkt);
                            }
                        } else {
                            aac_scratch.clear();
                        }
                    } else {
                        aac_scratch.clear();
                    }
                }
                return;
            }

            if encode_i16_with_silence_skip(
                &mut encoder_opt,
                &mut master_silence,
                silent_aac_for_cb.as_ref(),
                bitrate_kbps,
                &chunk.pcm_bytes,
                chunk.pts_hns,
                chunk.duration_hns,
                &mut aac_scratch,
                &mut encode_err_logged,
            ) {
                let push_replay = replay_buffering_flag.load(Ordering::Relaxed);
                let rec_tx_opt = if audio_rec_active.load(Ordering::Acquire) {
                    audio_rec_tx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                } else {
                    None
                };
                dispatch_aac_packets(
                    &mut aac_scratch,
                    push_replay,
                    rec_tx_opt.as_ref(),
                    &ring_for_cb,
                    0,
                );
            }

            if let (Some(mic_pcm), Some(mic_ring)) = (&chunk.mic_pcm_bytes, &mic_ring_for_cb)
                && encode_i16_with_silence_skip(
                    &mut mic_encoder_opt,
                    &mut mic_silence,
                    silent_aac_for_cb.as_ref(),
                    mic_bitrate_kbps,
                    mic_pcm,
                    chunk.pts_hns,
                    chunk.duration_hns,
                    &mut aac_scratch,
                    &mut encode_err_logged,
                )
            {
                let push_replay = replay_buffering_flag.load(Ordering::Relaxed);
                let rec_tx_opt = if audio_rec_active.load(Ordering::Acquire) {
                    audio_rec_tx
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                } else {
                    None
                };
                dispatch_aac_packets(
                    &mut aac_scratch,
                    push_replay,
                    rec_tx_opt.as_ref(),
                    mic_ring,
                    1,
                );
            }
        }
    })
    .map_err(|e| e.to_string())?;

    let max_stem_bytes =
        compute_isolated_stem_ring_max_bytes(cfg.replay.lookback_secs, bitrate_kbps);
    let seven_track_guard = per_app_live_bus.map(|live_bus| {
        SevenTrackPerAppGuard::start(
            cfg.target.clone(),
            cfg.replay.lookback_secs,
            max_stem_bytes,
            bitrate_kbps,
            silent_aac_frame.clone(),
            live_bus,
            custom_app_overrides,
            custom_app_rev,
        )
    });

    Ok(AudioPipelineBundle {
        audio_ring,
        desktop_audio_ring,
        mic_audio_ring,
        seven_track_guard,
        audio_config: audio_cfg,
        silent_aac_frame,
        audio_guard: guard,
    })
}

fn dispatch_aac_packets(
    aac_scratch: &mut Vec<EncodedAudioPacket>,
    push_replay: bool,
    rec_tx_opt: Option<&ContinuousRecAudioSender>,
    ring: &Mutex<AudioRingBuffer>,
    track_idx: usize,
) {
    if push_replay {
        let mut guard = ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pkt in aac_scratch.drain(..) {
            if let Some(rec_tx) = rec_tx_opt {
                let _ = rec_tx.push_audio(track_idx, pkt.clone());
            }
            guard.push(pkt);
        }
    } else if let Some(rec_tx) = rec_tx_opt {
        for pkt in aac_scratch.drain(..) {
            let _ = rec_tx.push_audio(track_idx, pkt);
        }
    } else {
        aac_scratch.clear();
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_i16_with_silence_skip(
    encoder_opt: &mut Option<NativeAacEncoder>,
    silence_tracker: &mut StemSilenceTracker,
    silent_aac_frame: Option<&Arc<[u8]>>,
    bitrate_kbps: u32,
    pcm_bytes: &[u8],
    pts_hns: QpcTimestamp,
    duration_hns: i64,
    aac_scratch: &mut Vec<EncodedAudioPacket>,
    encode_err_logged: &mut bool,
) -> bool {
    aac_scratch.clear();
    if let Some(silent_pkt) = silent_aac_frame
        && let Some(silent_pts_list) =
            silence_tracker.observe_i16_le_10ms(pcm_bytes, pts_hns.as_hns())
    {
        // Drop active encoder so stale partial PCM cannot flush out of order when audio resumes.
        *encoder_opt = None;
        for pts in silent_pts_list {
            aac_scratch.push(EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(pts),
                duration_hns: AAC_FRAME_DURATION_HNS,
                data: Arc::clone(silent_pkt),
            });
        }
        return !aac_scratch.is_empty();
    }
    if encoder_opt.is_none() {
        match NativeAacEncoder::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, bitrate_kbps) {
            Ok(enc) => *encoder_opt = Some(enc),
            Err(err) => {
                if !*encode_err_logged {
                    warn!(error = %err, "pure-Rust AAC encoder init failed on audio thread");
                    *encode_err_logged = true;
                }
                return false;
            }
        }
    }
    if let Some(enc) = encoder_opt.as_mut() {
        match enc.encode_pcm(pcm_bytes, pts_hns, duration_hns, aac_scratch) {
            Ok(()) => !aac_scratch.is_empty(),
            Err(err) => {
                if !*encode_err_logged {
                    warn!(error = %err, "pure-Rust AAC encode_pcm failed on audio thread");
                    *encode_err_logged = true;
                }
                false
            }
        }
    } else {
        false
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_desktop_ring(
    desktop_encoder_opt: &mut Option<NativeAacEncoder>,
    desktop_silence: &mut StemSilenceTracker,
    silent_aac_frame: Option<&Arc<[u8]>>,
    desktop_ring: Option<&Arc<Mutex<AudioRingBuffer>>>,
    bitrate_kbps: u32,
    chunk: &PcmAudioChunk,
    aac_scratch: &mut Vec<EncodedAudioPacket>,
) {
    let Some(d_ring) = desktop_ring else {
        return;
    };
    let mut dummy_logged = true;
    if encode_i16_with_silence_skip(
        desktop_encoder_opt,
        desktop_silence,
        silent_aac_frame,
        bitrate_kbps,
        &chunk.pcm_bytes,
        chunk.pts_hns,
        chunk.duration_hns,
        aac_scratch,
        &mut dummy_logged,
    ) {
        let mut ring = d_ring
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for pkt in aac_scratch.drain(..) {
            ring.push(pkt);
        }
    }
}

fn emit_recording_state(cb: &Option<RecordingStateUpdateFn>, is_recording: bool) {
    if let Some(f) = cb {
        f(is_recording);
    }
}

fn capture_live_rec_meta(
    valorant_log: &mut ValorantLogTailer,
    cs2_gsi_server: &Option<Cs2GsiServer>,
    capture_target: &CaptureTarget,
) -> ContinuousRecMeta {
    let mut meta = ContinuousRecMeta::default();
    let candidate = detect_active_game_candidate(capture_target);
    if let Some(ref cand) = candidate
        && let Some(game) = replay_core::detect_game_from_executable(&cand.exe_name)
    {
        meta.game_exe = Some(cand.exe_name.clone());
        meta.game = Some(game.to_string());
    }
    if is_valorant_foreground() {
        let _ = valorant_log.poll();
        let st = valorant_log.state();
        if st.in_live_match && !st.in_replay {
            meta.game = Some("Valorant".to_string());
            meta.game_mode = Some(
                st.live_mode_label
                    .clone()
                    .unwrap_or_else(|| st.live_game_mode.display_label().to_string()),
            );
            meta.map_name = st.live_map_name.clone();
            meta.match_id = st.live_match_id.clone();
            if !st.live_game_mode.is_respawn_mode() && st.live_round_number > 0 {
                meta.round = Some(st.live_round_number);
            }
        }
    } else {
        if let Some(cs2) = cs2_gsi_server
            && let Some(ctx) = cs2.live_context()
            && !ctx.map_name.is_empty()
        {
            meta.game = Some("CS2".to_string());
            if !ctx.mode_name.is_empty() {
                meta.game_mode = Some(ctx.mode_name);
            }
            meta.map_name = Some(ctx.map_name);
            if ctx.round_number > 0 {
                meta.round = Some(ctx.round_number);
            }
        }
    }
    meta
}

#[allow(clippy::too_many_arguments)]
fn run_engine_supervisor(
    cmd_tx: SyncSender<EngineCommand>,
    rx: Receiver<EngineCommand>,
    shutdown_flag: Arc<AtomicBool>,
    queue_saturated: Arc<AtomicU64>,
    handle: EngineHandle,
    config_path: PathBuf,
    mut cfg: AppConfig,
    auto_start: bool,
    status: Arc<Mutex<EngineStatus>>,
    shared_config: Arc<Mutex<AppConfig>>,
    on_tray_config_update: Option<TrayConfigUpdateFn>,
    on_toast: Option<ToastEmitFn>,
    on_recording_state: Option<RecordingStateUpdateFn>,
    companion_bus: Option<CompanionEventBus>,
) {
    let _winrt = match WinRtGuard::init_mta() {
        Ok(g) => g,
        Err(err) => {
            error!(error = %err, "engine thread WinRT init failed");
            return;
        }
    };
    crate::win32_util::elevate_current_thread_priority();

    // Crash-recovery sweep: finalize any orphaned `.mp4.part` + `.mp4.wispidx` continuous
    // recording left behind by a prior unexpected crash or power cut.
    for (rec_path, summary) in scan_and_recover_interrupted_recordings(&cfg.clips_dir) {
        let fname = rec_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("recovered.mp4")
            .to_string();
        let dur_secs = summary.duration_secs();
        let size_mb = summary.bytes_written as f64 / (1024.0 * 1024.0);
        info!(
            path = %rec_path.display(),
            duration_s = format_args!("{:.2}", dur_secs),
            size_mb = format_args!("{:.2}", size_mb),
            "recovered interrupted continuous recording from crash journal"
        );
        emit_toast(
            &on_toast,
            ToastMessage {
                tone: ToastTone::Info,
                badge: "REC RECOVERED".to_string(),
                title: format!(
                    "{} · {:.1} MB recovered",
                    crate::continuous_rec::format_rec_duration(dur_secs),
                    size_mb
                ),
                subtitle: fname.clone(),
                primary_action: Some(ToastAction {
                    label: "PLAY".to_string(),
                    path: rec_path.clone(),
                }),
                folder_path: Some(cfg.clips_dir.clone()),
                force_show: false,
                duration_ms: DEFAULT_TOAST_DURATION_MS,
            },
        );
        let (_, created_label) = build_clip_filename("rec");
        let mut st = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.last_saved_clip = Some(SavedClipInfo {
            path: rec_path,
            filename: fname,
            size_bytes: summary.bytes_written,
            duration_secs: dur_secs,
            flush_ms: 0.0,
            has_audio: summary.audio_samples > 0,
            bookmark_count: 0,
            created_label,
        });
        st.clips_saved_session = st.clips_saved_session.saturating_add(1);
    }

    // Reorganize any legacy root metadata/sidecars into `<clips_dir>/.wisp/` after crash recovery
    // so recovered MP4s are already present before orphan sidecar pruning runs.
    log_clips_dir_migration(&cfg.clips_dir);

    let mut want_replay = auto_start;
    let mut want_recording = false;
    let mut maintenance_locked = false;
    let mut active_maintenance_lease: Option<(u64, Instant)> = None;
    let mut committed_maintenance_lease: Option<(u64, bool)> = None;
    let mut pre_maintenance_want_replay: Option<bool> = None;
    let mut pipeline: Option<ActivePipeline> = None;
    let mut pending_rec_finalizers: Vec<JoinHandle<()>> = Vec::new();
    let mut trigger_queue = PendingTriggerQueue::default();
    let mut video_scratch: Vec<EncodedVideoPacket> = Vec::with_capacity(8);
    let mut next_retry_at: Option<Instant> = None;
    let mut waiting_target_logged: Option<String> = None;
    let mut waiting_for_reattach_toast = false;
    let mut buffered_cmd: Option<EngineCommand> = None;
    let mut last_enabled_mic_mode = if cfg.mic_mode.is_enabled() {
        cfg.mic_mode
    } else {
        MicInputMode::AlwaysOn
    };

    // Passive zero-injection Valorant live auto-clipper state (0% overhead when disabled).
    let mut valorant_log = ValorantLogTailer::default_client_log();
    let mut valorant_tracker = ValorantAutoClipTracker::new();
    let mut valorant_tap = ValorantAutoClipTap::new();
    let autoclip_epoch = Instant::now();
    let mut last_autoclip_poll = Instant::now() - Duration::from_millis(250);
    let mut last_autoclip_log_poll = Instant::now() - Duration::from_secs(2);

    // Official Valve CS2 GSI localhost auto-clipper (0.00% idle CPU when disabled or waiting).
    let cs2_clock: Cs2QpcClock = Arc::new(|| query_qpc_timestamp().unwrap_or_default());
    let mut cs2_gsi_server: Option<Cs2GsiServer> = None;
    let mut last_cs2_status_sync = Instant::now() - Duration::from_secs(2);
    sync_cs2_gsi_server(
        &mut cs2_gsi_server,
        &mut cfg,
        &config_path,
        &shared_config,
        &status,
        &cs2_clock,
    );

    // Opt-in localhost Control API (127.0.0.1 HTTP JSON + RFC 6455 WebSocket; 0 sockets when off).
    let remote_backpressure = Arc::new(AtomicU64::new(0));
    let mut control_api = ControlApiRuntime::new();
    sync_remote_control_server(
        &mut control_api,
        &mut cfg,
        &config_path,
        &shared_config,
        &status,
        &cmd_tx,
        &queue_saturated,
        &remote_backpressure,
    );

    loop {
        if shutdown_flag.load(Ordering::Acquire) {
            break;
        }
        if let Some((owner_id, _)) = active_maintenance_lease
            && handle.try_expire_maintenance_lease(owner_id)
        {
            active_maintenance_lease = None;
            maintenance_locked = false;
            if let Some(prev_want_replay) = pre_maintenance_want_replay.take() {
                want_replay = prev_want_replay;
            }
            warn!(
                request_id = owner_id,
                want_replay,
                "uncommitted maintenance shutdown prepare lease expired; restored replay state"
            );
        }
        let mut should_shutdown = false;
        let pre_drain_wake_gen = pipeline
            .as_ref()
            .map(|active| active.latest_slot.wake_generation());
        loop {
            if shutdown_flag.load(Ordering::Acquire) {
                should_shutdown = true;
                break;
            }
            let cmd = if let Some(c) = buffered_cmd.take() {
                Some(c)
            } else if pipeline.is_some() {
                match rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => {
                        should_shutdown = true;
                        None
                    }
                }
            } else {
                let wait = next_retry_at
                    .map(|t| t.saturating_duration_since(Instant::now()))
                    .unwrap_or(Duration::from_millis(25));
                match rx.recv_timeout(wait.min(Duration::from_millis(25))) {
                    Ok(c) => Some(c),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        should_shutdown = true;
                        None
                    }
                }
            };

            let Some(cmd) = cmd else {
                break;
            };

            match cmd {
                EngineCommand::StartReplay => {
                    if maintenance_locked {
                        info!("ignoring StartReplay while maintenance shutdown is active");
                        continue;
                    }
                    want_replay = true;
                    next_retry_at = None;
                    waiting_target_logged = None;
                    if let Some(ref mut active) = pipeline {
                        active.set_replay_buffering(true);
                    }
                    let mut st = status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.replay_buffering = true;
                }
                EngineCommand::StopReplay => {
                    want_replay = false;
                    waiting_target_logged = None;
                    waiting_for_reattach_toast = false;
                    trigger_queue = PendingTriggerQueue::default();
                    if !want_recording {
                        next_retry_at = None;
                        valorant_tap.release();
                        pipeline = None;
                        update_stopped_status(&status, &cfg);
                    } else {
                        if let Some(ref mut active) = pipeline {
                            active.set_replay_buffering(false);
                        }
                        {
                            let mut st = status
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            st.replay_buffering = false;
                            st.buffered_secs = 0.0;
                            st.buffer_mb = 0.0;
                            st.buffer_video_mb = 0.0;
                            st.buffer_audio_mb = 0.0;
                            st.buffer_ram_mb = 0.0;
                            st.buffer_disk_mb = 0.0;
                            st.buffer_gop_count = 0;
                            st.effective_bitrate_mbps = 0.0;
                            st.active_bookmarks = 0;
                        }
                        emit_toast(
                            &on_toast,
                            ToastMessage::simple(
                                ToastTone::Info,
                                "REPLAY OFF",
                                "Instant Replay paused",
                                "Continuous recording stays active on shared encoder",
                            ),
                        );
                    }
                }
                EngineCommand::StartRecording
                | EngineCommand::StopRecording
                | EngineCommand::ToggleRecording => {
                    let should_start = match cmd {
                        EngineCommand::StartRecording => !want_recording,
                        EngineCommand::StopRecording => false,
                        EngineCommand::ToggleRecording => !want_recording,
                        _ => false,
                    };
                    if should_start && maintenance_locked {
                        info!("ignoring StartRecording while maintenance shutdown is active");
                        continue;
                    }
                    let should_stop = match cmd {
                        EngineCommand::StopRecording => want_recording,
                        EngineCommand::ToggleRecording => want_recording,
                        _ => false,
                    };
                    if should_start {
                        if pipeline.is_none()
                            && cfg.target.is_window()
                            && matches!(
                                resolve_target(&cfg.target),
                                Err(CaptureError::TargetNotFound(_))
                            )
                        {
                            let target_label = cfg.target.display_label();
                            warn!(
                                target = %target_label,
                                "ignoring StartRecording while target window is not open"
                            );
                            emit_toast(
                                &on_toast,
                                ToastMessage::simple(
                                    ToastTone::Warning,
                                    "WINDOW NOT OPEN",
                                    format!("Cannot record — {target_label} is not open"),
                                    "Open that app or switch capture source to Main monitor",
                                ),
                            );
                            continue;
                        }
                        want_recording = true;
                        next_retry_at = None;
                        let retention = cfg
                            .retention_enabled
                            .then_some((cfg.retention_max_gb, cfg.retention_max_days));
                        if let Some(ref mut active) = pipeline {
                            let mut meta = capture_live_rec_meta(
                                &mut valorant_log,
                                &cs2_gsi_server,
                                &cfg.target,
                            );
                            meta.companion_bus = companion_bus.clone();
                            active.begin_continuous_recording(
                                cfg.clips_dir.clone(),
                                meta,
                                retention,
                                Arc::clone(&status),
                                on_toast.clone(),
                            );
                        }
                        {
                            let mut st = status
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            st.is_recording = true;
                            st.recording_starting = true;
                            st.recording_elapsed_secs = 0.0;
                            st.recording_bytes = 0;
                            st.recording_dropped_video = 0;
                            st.recording_dropped_audio = 0;
                            st.last_error = None;
                        }
                        emit_recording_state(&on_recording_state, true);
                        emit_toast(
                            &on_toast,
                            ToastMessage::simple(
                                ToastTone::Info,
                                "● REC",
                                "Recording started",
                                if cfg.record_hotkey.trim().is_empty() {
                                    "Use tray or Wisp window to stop & save MP4".to_string()
                                } else {
                                    format!("Press {} to stop & save MP4", cfg.record_hotkey)
                                },
                            ),
                        );
                    } else if should_stop {
                        want_recording = false;
                        if let Some(ref mut active) = pipeline
                            && let Some(jh) = active.finish_continuous_recording(false, None)
                        {
                            pending_rec_finalizers.push(jh);
                        }
                        emit_recording_state(&on_recording_state, false);
                        if !want_replay {
                            next_retry_at = None;
                            valorant_tap.release();
                            pipeline = None;
                            trigger_queue = PendingTriggerQueue::default();
                            update_stopped_status(&status, &cfg);
                        } else {
                            let mut st = status
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            st.is_recording = false;
                            st.recording_starting = false;
                            st.recording_elapsed_secs = 0.0;
                            st.recording_bytes = 0;
                            st.recording_dropped_video = 0;
                            st.recording_dropped_audio = 0;
                        }
                    }
                }
                EngineCommand::TriggerSave(mut trigger) => {
                    if maintenance_locked {
                        info!("ignoring TriggerSave while maintenance shutdown is active");
                        continue;
                    }
                    if pipeline.is_some() && want_replay {
                        // One-shot read-only ShooterGame.log / CS2 GSI check on manual saves so
                        // manual clips also carry exact `match_id` + `round` for Library COPE sync.
                        if trigger.match_id.is_none()
                            || trigger.game.is_none()
                            || trigger.game_exe.is_none()
                        {
                            let live = capture_live_rec_meta(
                                &mut valorant_log,
                                &cs2_gsi_server,
                                &cfg.target,
                            );
                            let is_val = live.game.as_deref() == Some("Valorant");
                            let needs_live_meta = trigger.game.is_none()
                                || trigger.game_exe.is_none()
                                || (is_val && trigger.match_id.is_none());
                            if live.is_present() && needs_live_meta {
                                if trigger.game.is_none() {
                                    trigger.game = live.game;
                                }
                                if trigger.game_exe.is_none() {
                                    trigger.game_exe = live.game_exe;
                                }
                                if trigger.game_mode.is_none() {
                                    trigger.game_mode = live.game_mode;
                                }
                                if trigger.map_name.is_none() {
                                    trigger.map_name = live.map_name;
                                }
                                if trigger.match_id.is_none() {
                                    trigger.match_id = live.match_id;
                                }
                                if (is_val && live.round.is_some()) || trigger.round.is_none() {
                                    trigger.round = live.round;
                                }
                            }
                        }
                        debug!(label = %trigger.label, pre_sec = trigger.pre_sec, "queued replay clip trigger");
                        trigger_queue.push(trigger);
                    } else if want_replay {
                        let cur_state = status
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .state
                            .clone();
                        match cur_state {
                            EngineState::WaitingForTarget(target) => {
                                warn!(
                                    target = %target,
                                    "save trigger ignored while waiting for target window to open"
                                );
                                emit_toast(
                                    &on_toast,
                                    ToastMessage::simple(
                                        ToastTone::Warning,
                                        "WINDOW NOT OPEN",
                                        format!("Waiting for {target}"),
                                        "Open that app or switch capture source to Main monitor",
                                    ),
                                );
                            }
                            EngineState::Starting => {
                                warn!("save trigger ignored while capture pipeline is starting");
                                emit_toast(
                                    &on_toast,
                                    ToastMessage::simple(
                                        ToastTone::Warning,
                                        "STARTING",
                                        "Capture pipeline is starting",
                                        "Try again in a moment",
                                    ),
                                );
                            }
                            EngineState::Error(detail) => {
                                warn!(
                                    error = %detail,
                                    "save trigger ignored while capture pipeline is in error state"
                                );
                                emit_toast(
                                    &on_toast,
                                    ToastMessage::simple(
                                        ToastTone::Error,
                                        "CAPTURE ERROR",
                                        "Capture source unavailable",
                                        detail,
                                    ),
                                );
                            }
                            EngineState::Stopped | EngineState::Running => {
                                warn!("save trigger ignored while pipeline is initializing");
                                emit_toast(
                                    &on_toast,
                                    ToastMessage::simple(
                                        ToastTone::Warning,
                                        "BUFFERING",
                                        "Waiting for capture pipeline",
                                        "Try again in a moment",
                                    ),
                                );
                            }
                        }
                    } else {
                        warn!("save trigger ignored because Wisp Instant Replay is stopped");
                        emit_toast(
                            &on_toast,
                            ToastMessage::simple(
                                ToastTone::Warning,
                                "REPLAY OFF",
                                "Instant Replay is OFF",
                                "Switch LIVE on to save replay clips",
                            ),
                        );
                    }
                }
                EngineCommand::CaptureScreenshot => {
                    if maintenance_locked {
                        continue;
                    }
                    if let Some(ref active) = pipeline {
                        active.capture_screenshot_now(
                            cfg.clips_dir.clone(),
                            Arc::clone(&status),
                            on_toast.clone(),
                        );
                    } else {
                        let start = Instant::now();
                        spawn_screenshot_save(
                            capture_primary_screen_rgba().map_err(|e| e.to_string()),
                            cfg.clips_dir.clone(),
                            Arc::clone(&status),
                            start,
                            on_toast.clone(),
                        );
                    }
                }
                EngineCommand::AddBookmark { qpc_hns, label } => {
                    if let Some(ref mut active) = pipeline {
                        active.bookmark_seq = active.bookmark_seq.saturating_add(1);
                        let (_, created_label) = build_clip_filename("mark");
                        let text = if label.trim().is_empty() {
                            format!("Bookmark #{}", active.bookmark_seq)
                        } else {
                            label
                        };
                        let entry = BookmarkEntry {
                            qpc_hns,
                            label: text.clone(),
                            created_label: created_label.clone(),
                        };
                        if want_replay {
                            active.bookmarks.push(entry.clone());
                        }
                        active.push_recording_bookmark(entry);
                        info!(bookmark = %text, at = %created_label, active_count = active.bookmarks.len(), "added replay bookmark");
                        let mark_sub = if want_recording && !want_replay {
                            "Saved into active recording's bookmarks".to_string()
                        } else if want_recording {
                            format!(
                                "{} active in buffer & recording · shown as pins in Trimmer",
                                active.bookmarks.len()
                            )
                        } else {
                            format!(
                                "{} active in buffer · shown as pins in Trimmer",
                                active.bookmarks.len()
                            )
                        };
                        emit_toast(
                            &on_toast,
                            ToastMessage::simple(
                                ToastTone::Warning,
                                "★ BOOKMARK",
                                format!("{text} · {created_label}"),
                                mark_sub,
                            ),
                        );
                        let mut st = status
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st.active_bookmarks = active.bookmarks.len();
                        st.last_bookmark_label = Some(format!("{text} ({created_label})"));
                        control_api.notify_state_changed();
                    } else if want_replay {
                        let cur_state = status
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .state
                            .clone();
                        match cur_state {
                            EngineState::WaitingForTarget(target) => {
                                warn!(
                                    target = %target,
                                    "bookmark ignored while waiting for target window"
                                );
                                emit_toast(
                                    &on_toast,
                                    ToastMessage::simple(
                                        ToastTone::Warning,
                                        "WINDOW NOT OPEN",
                                        format!("Waiting for {target}"),
                                        "Open that app or switch capture source to Main monitor",
                                    ),
                                );
                            }
                            _ => {
                                warn!("bookmark ignored while capture pipeline is unavailable");
                                emit_toast(
                                    &on_toast,
                                    ToastMessage::simple(
                                        ToastTone::Warning,
                                        "STARTING",
                                        "Cannot add bookmark yet",
                                        "Capture pipeline is starting",
                                    ),
                                );
                            }
                        }
                    } else {
                        warn!("bookmark ignored because Wisp Instant Replay is stopped");
                        emit_toast(
                            &on_toast,
                            ToastMessage::simple(
                                ToastTone::Warning,
                                "WISP OFF",
                                "Cannot add bookmark",
                                "Switch Wisp LIVE first",
                            ),
                        );
                    }
                }
                EngineCommand::UpdateAudioMix(mix) => {
                    if let Some(ref active) = pipeline {
                        active.update_audio_mix(mix);
                    }
                }
                EngineCommand::ToggleMicMute => {
                    let was_enabled = cfg.mic_mode.is_enabled();
                    if was_enabled {
                        last_enabled_mic_mode = cfg.mic_mode;
                        cfg.mic_mode = MicInputMode::Off;
                    } else {
                        cfg.mic_mode = last_enabled_mic_mode;
                    }
                    *shared_config
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.clone();
                    let _ = save_config(&config_path, &cfg);
                    if let Some(ref mut active) = pipeline {
                        active.update_audio_mix(cfg.audio_mix_params());
                        if !was_enabled && active.mic_device_name.is_empty() {
                            active.restart_audio(&cfg);
                        }
                    }
                    control_api.notify_state_changed();
                    let (tone, title, body) = if cfg.mic_mode.is_enabled() {
                        (
                            ToastTone::Success,
                            "MIC LIVE",
                            format!("Microphone set to {}", cfg.mic_mode.label()),
                        )
                    } else {
                        (
                            ToastTone::Warning,
                            "MIC MUTED",
                            "Microphone muted for clips & routing".to_string(),
                        )
                    };
                    emit_toast(&on_toast, ToastMessage::simple(tone, title, body, ""));
                }
                EngineCommand::CycleAudioProfile => {
                    let cur_idx = AudioProfilePreset::SELECTABLE
                        .iter()
                        .position(|&p| p == cfg.routing_matrix.active_profile);
                    let next = match cur_idx {
                        Some(i) => {
                            AudioProfilePreset::SELECTABLE
                                [(i + 1) % AudioProfilePreset::SELECTABLE.len()]
                        }
                        None => AudioProfilePreset::Gaming,
                    };
                    cfg.routing_matrix.enabled = true;
                    cfg.routing_matrix.apply_profile(next);
                    *shared_config
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.clone();
                    let _ = save_config(&config_path, &cfg);
                    if let Some(ref active) = pipeline {
                        active.update_audio_mix(cfg.audio_mix_params());
                        active.update_routing_runtime(&cfg);
                    }
                    control_api.notify_state_changed();
                    emit_toast(
                        &on_toast,
                        ToastMessage::simple(
                            ToastTone::Info,
                            "AUDIO PROFILE",
                            format!("Switched to {}", next.label()),
                            "Clip & Stream Mixes updated live",
                        ),
                    );
                }
                EngineCommand::ReloadVst3 => {
                    if let Some(ref active) = pipeline {
                        active.vst3_bridge.request_reload();
                    }
                }
                EngineCommand::ApplyConfig(boxed_cfg) => {
                    let new_cfg = *boxed_cfg;
                    if let Err(err) = new_cfg.validate() {
                        let mut st = status
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st.last_error = Some(err.to_string());
                        continue;
                    }
                    let tray_cfg_changed = new_cfg.save_hotkey != cfg.save_hotkey
                        || new_cfg.short_clip_hotkey != cfg.short_clip_hotkey
                        || new_cfg.record_hotkey != cfg.record_hotkey
                        || new_cfg.overlay_hotkey != cfg.overlay_hotkey
                        || new_cfg.screenshot_hotkey != cfg.screenshot_hotkey
                        || new_cfg.bookmark_hotkey != cfg.bookmark_hotkey
                        || new_cfg.cope_overlay_hotkey != cfg.cope_overlay_hotkey
                        || new_cfg.mic_mute_hotkey != cfg.mic_mute_hotkey
                        || new_cfg.audio_profile_hotkey != cfg.audio_profile_hotkey
                        || new_cfg.exclude_overlay_from_capture != cfg.exclude_overlay_from_capture
                        || new_cfg.notifications_enabled != cfg.notifications_enabled
                        || new_cfg.notification_position != cfg.notification_position
                        || new_cfg.notification_custom_x != cfg.notification_custom_x
                        || new_cfg.notification_custom_y != cfg.notification_custom_y;
                    let startup_changed = new_cfg.launch_on_startup != cfg.launch_on_startup;
                    let debug_changed = new_cfg.debug_logging != cfg.debug_logging;
                    let encoder_or_target_changed = new_cfg.replay.fps != cfg.replay.fps
                        || new_cfg.replay.resolution != cfg.replay.resolution
                        || new_cfg.replay.codec != cfg.replay.codec
                        || new_cfg.replay.hdr_10bit != cfg.replay.hdr_10bit
                        || new_cfg.replay.bitrate_mbps != cfg.replay.bitrate_mbps
                        || new_cfg.replay.smart_bitrate != cfg.replay.smart_bitrate
                        || new_cfg.replay.smart_bitrate_quality != cfg.replay.smart_bitrate_quality
                        || new_cfg.replay.rate_control != cfg.replay.rate_control
                        || new_cfg.replay.gop_secs != cfg.replay.gop_secs
                        || new_cfg.replay.buffer_storage != cfg.replay.buffer_storage
                        || new_cfg.replay.capture_cursor != cfg.replay.capture_cursor
                        || new_cfg.target != cfg.target;
                    let buffer_limits_changed = new_cfg.replay.lookback_secs
                        != cfg.replay.lookback_secs
                        || new_cfg.replay.buffer_max_ram_mb != cfg.replay.buffer_max_ram_mb;
                    let audio_endpoints_changed = new_cfg.capture_desktop_audio
                        != cfg.capture_desktop_audio
                        || new_cfg.audio_output_device != cfg.audio_output_device
                        || new_cfg.mic_mode.is_enabled() != cfg.mic_mode.is_enabled()
                        || new_cfg.audio_mic_device != cfg.audio_mic_device
                        || new_cfg.audio_bitrate_kbps != cfg.audio_bitrate_kbps
                        || new_cfg.audio_track_mode != cfg.audio_track_mode;

                    if want_recording && (encoder_or_target_changed || audio_endpoints_changed) {
                        warn!(
                            "blocked encoder/source/audio-endpoint restart while continuous recording is active"
                        );
                        emit_toast(
                            &on_toast,
                            ToastMessage::simple(
                                ToastTone::Warning,
                                "RECORDING ACTIVE",
                                "Stop recording before changing quality or source",
                                "Audio volume, hotkeys & buffer length can still change live",
                            ),
                        );
                        let mut st = status
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st.last_error = Some(
                            "Stop active continuous recording before changing video quality, source, or audio track layout."
                                .to_string(),
                        );
                        continue;
                    }

                    if let Err(err) = save_config(&config_path, &new_cfg) {
                        warn!(error = %err, "failed to save config.toml");
                    }
                    if startup_changed {
                        crate::startup::sync_windows_startup(new_cfg.launch_on_startup);
                    }
                    if debug_changed {
                        crate::logging::set_debug_logging(new_cfg.debug_logging);
                        info!(
                            debug = new_cfg.debug_logging,
                            "updated runtime log verbosity"
                        );
                    }

                    let clips_dir_changed = new_cfg.clips_dir != cfg.clips_dir;
                    cfg = new_cfg.clone();
                    *shared_config
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = new_cfg.clone();
                    if clips_dir_changed {
                        log_clips_dir_migration(&cfg.clips_dir);
                    }

                    if tray_cfg_changed && let Some(ref cb) = on_tray_config_update {
                        cb(&cfg);
                    }

                    if !cfg.valorant_auto_clip.enabled
                        || !cfg.valorant_auto_clip.any_event_enabled()
                    {
                        if let Some(ref active) = pipeline {
                            valorant_tap.cancel_pending_direct_yuv(&active.latest_slot);
                        }
                        valorant_tap.release();
                        valorant_log.release_handle();
                    }

                    sync_cs2_gsi_server(
                        &mut cs2_gsi_server,
                        &mut cfg,
                        &config_path,
                        &shared_config,
                        &status,
                        &cs2_clock,
                    );
                    sync_remote_control_server(
                        &mut control_api,
                        &mut cfg,
                        &config_path,
                        &shared_config,
                        &status,
                        &cmd_tx,
                        &queue_saturated,
                        &remote_backpressure,
                    );

                    if encoder_or_target_changed {
                        next_retry_at = None;
                        waiting_target_logged = None;
                        waiting_for_reattach_toast = false;
                    }

                    if let Some(ref mut active) = pipeline {
                        if encoder_or_target_changed {
                            info!("restarting Instant Replay pipeline for updated video settings");
                            valorant_tap.release();
                            pipeline = None;
                            next_retry_at = None;
                        } else {
                            if buffer_limits_changed {
                                active.resize_buffers(&cfg);
                            }
                            if audio_endpoints_changed {
                                info!(
                                    "hot-reloading WASAPI audio endpoints (keeping GOP video ring)"
                                );
                                active.restart_audio(&cfg);
                                let mut st = status
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                st.audio_active = active.audio_ring.is_some();
                                st.audio_device_name = active.audio_device_name.clone();
                                st.mic_device_name = active.mic_device_name.clone();
                            } else {
                                active.update_routing_runtime(&cfg);
                                let prev_monitor = active
                                    .live_audio_mix
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .mic_monitor;
                                let mut next_mix = cfg.audio_mix_params();
                                next_mix.mic_monitor = prev_monitor && cfg.mic_mode.is_enabled();
                                active.update_audio_mix(next_mix);
                            }
                        }
                    }

                    let mut st = status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.target_fps = cfg.replay.fps;
                    st.target_lookback_secs = cfg.replay.lookback_secs;
                    st.last_error = None;
                }
                EngineCommand::PrepareMaintenanceShutdown { seq, request_id } => {
                    drain_finished_finalizers(&mut pending_rec_finalizers);
                    if !handle.is_maintenance_request_active(seq) {
                        info!(
                            seq,
                            request_id, "ignoring timed-out maintenance prepare request"
                        );
                        continue;
                    }
                    if let Some((owner_id, started)) = active_maintenance_lease
                        && started.elapsed() < replay_core::MAINTENANCE_PREPARE_LEASE_TTL
                        && owner_id != request_id
                    {
                        let _ = handle.complete_maintenance_prepare(
                            seq,
                            request_id,
                            MaintenanceShutdownResponse::Busy,
                        );
                        continue;
                    }
                    let st_snapshot = status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    if want_recording || st_snapshot.is_recording || st_snapshot.recording_starting
                    {
                        let _ = handle.complete_maintenance_prepare(
                            seq,
                            request_id,
                            MaintenanceShutdownResponse::RecordingActive,
                        );
                    } else if !pending_rec_finalizers.is_empty() || !trigger_queue.is_empty() {
                        let _ = handle.complete_maintenance_prepare(
                            seq,
                            request_id,
                            MaintenanceShutdownResponse::FinalizingRecording,
                        );
                    } else {
                        let saved_want_replay = pre_maintenance_want_replay.unwrap_or(want_replay);
                        pre_maintenance_want_replay = Some(saved_want_replay);
                        maintenance_locked = true;
                        handle.set_maintenance_locked(true);
                        want_replay = false;
                        next_retry_at = None;
                        valorant_tap.release();
                        pipeline = None;
                        update_stopped_status(&status, &cfg);
                        if handle.complete_maintenance_prepare(
                            seq,
                            request_id,
                            MaintenanceShutdownResponse::Accepted,
                        ) {
                            active_maintenance_lease = Some((request_id, Instant::now()));
                            info!(
                                request_id,
                                "serialized engine prepared maintenance shutdown lease and locked new captures"
                            );
                        } else {
                            // Caller timed out during teardown -> restore replay state immediately (`H13`)!
                            maintenance_locked = false;
                            handle.set_maintenance_locked(false);
                            want_replay = pre_maintenance_want_replay
                                .take()
                                .unwrap_or(saved_want_replay);
                            warn!(
                                seq,
                                request_id,
                                want_replay,
                                "maintenance prepare caller timed out during teardown; restored replay state"
                            );
                        }
                    }
                }
                EngineCommand::CommitMaintenanceShutdown { request_id } => {
                    if active_maintenance_lease.is_some_and(|(owner, _)| owner == request_id) {
                        active_maintenance_lease = None;
                        let saved_want = pre_maintenance_want_replay.take().unwrap_or(false);
                        committed_maintenance_lease = Some((request_id, saved_want));
                        maintenance_locked = true;
                        handle.set_maintenance_locked(true);
                        info!(request_id, "maintenance shutdown lease committed");
                    } else {
                        warn!(
                            request_id,
                            "ignoring CommitMaintenanceShutdown for non-owning or expired request_id"
                        );
                    }
                }
                EngineCommand::CancelMaintenanceShutdown { request_id } => {
                    if active_maintenance_lease.is_some_and(|(owner, _)| owner == request_id) {
                        active_maintenance_lease = None;
                        maintenance_locked = false;
                        handle.set_maintenance_locked(false);
                        if let Some(prev_want_replay) = pre_maintenance_want_replay.take() {
                            want_replay = prev_want_replay;
                        }
                        info!(
                            request_id,
                            want_replay, "maintenance shutdown lease cancelled"
                        );
                    } else if committed_maintenance_lease
                        .is_some_and(|(owner, _)| owner == request_id)
                    {
                        let prev_want_replay = committed_maintenance_lease
                            .take()
                            .map(|(_, prev)| prev)
                            .unwrap_or(false);
                        maintenance_locked = false;
                        handle.set_maintenance_locked(false);
                        want_replay = prev_want_replay;
                        info!(
                            request_id,
                            want_replay,
                            "recovered committed maintenance shutdown lease after inert helper handoff failure"
                        );
                    } else {
                        warn!(
                            request_id,
                            "ignoring CancelMaintenanceShutdown for non-owning request_id"
                        );
                    }
                }
                EngineCommand::Shutdown => {
                    should_shutdown = true;
                    break;
                }
            }
        }

        if should_shutdown {
            break;
        }

        // Keep live CS2 GSI status updated even while Instant Replay buffering is paused/stopped.
        if cs2_gsi_server.is_some() && last_cs2_status_sync.elapsed() >= Duration::from_millis(500)
        {
            last_cs2_status_sync = Instant::now();
            let cs2_st = cs2_gsi_server
                .as_ref()
                .map_or(Cs2GsiStatus::Disabled, Cs2GsiServer::status);
            let mut st = status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.cs2_gsi_status = cs2_st;
        }

        drain_finished_finalizers(&mut pending_rec_finalizers);

        if (want_replay || want_recording) && pipeline.is_none() {
            let ready_to_start = next_retry_at.is_none_or(|t| Instant::now() >= t);
            if ready_to_start {
                let start_res = match resolve_target(&cfg.target) {
                    Ok(resolved) => {
                        {
                            let mut st = status
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            st.state = EngineState::Starting;
                            st.replay_buffering = want_replay;
                            st.is_recording = want_recording;
                            st.recording_starting = want_recording;
                            st.last_error = None;
                        }
                        ActivePipeline::start(&cfg, resolved, want_replay)
                    }
                    Err(CaptureError::TargetNotFound(_)) if cfg.target.is_window() => Err(
                        PipelineStartError::TargetUnavailable(cfg.target.display_label()),
                    ),
                    Err(err) => Err(PipelineStartError::Failed(err.to_string())),
                };

                match start_res {
                    Ok(mut active) => {
                        let reattached =
                            waiting_for_reattach_toast || waiting_target_logged.is_some();
                        waiting_target_logged = None;
                        waiting_for_reattach_toast = false;
                        if want_recording {
                            let retention = cfg
                                .retention_enabled
                                .then_some((cfg.retention_max_gb, cfg.retention_max_days));
                            let mut meta = capture_live_rec_meta(
                                &mut valorant_log,
                                &cs2_gsi_server,
                                &cfg.target,
                            );
                            meta.companion_bus = companion_bus.clone();
                            active.begin_continuous_recording(
                                cfg.clips_dir.clone(),
                                meta,
                                retention,
                                Arc::clone(&status),
                                on_toast.clone(),
                            );
                        }
                        {
                            let mut st = status
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            st.state = EngineState::Running;
                            st.replay_buffering = want_replay;
                            st.is_recording = want_recording;
                            st.recording_starting = want_recording;
                            st.gpu_name = active.d3d11.adapter_info().name.clone();
                            st.encoder_name = active.encoder.encoder_name().to_string();
                            st.available_codecs = active.available_codecs;
                            st.active_codec = active.active_codec;
                            st.hdr_active = active.hdr_active;
                            st.display_hdr_capable = active.display_hdr_capable;
                            st.buffer_storage = active.buffer_storage;
                            st.capture_resolution = active.capture_size;
                            st.resolution = active.enc_size;
                            st.target_fps = cfg.replay.fps;
                            st.target_lookback_secs = cfg.replay.lookback_secs;
                            st.audio_active = active.audio_ring.is_some();
                            st.audio_device_name = active.audio_device_name.clone();
                            st.mic_device_name = active.mic_device_name.clone();
                            st.runtime_telemetry.backend = active.backend_capabilities.clone();
                            st.system_audio_db = -96.0;
                            st.mic_audio_db = -96.0;
                            st.mic_ptt_active = false;
                            st.last_error = None;
                        }
                        if reattached && cfg.target.is_window() {
                            let label = cfg.target.display_label();
                            info!(
                                target = %label,
                                "auto-reattached Instant Replay capture to reopened window"
                            );
                            emit_toast(
                                &on_toast,
                                ToastMessage::simple(
                                    ToastTone::Info,
                                    "RECONNECTED",
                                    format!("Capturing {label}"),
                                    "Instant Replay buffer active",
                                ),
                            );
                        }
                        let wake_slot = active.latest_slot.clone();
                        handle.set_engine_wake(Some(Arc::new(move || wake_slot.wake_waiter())));
                        active.wake_clear_handle = Some(handle.clone());
                        pipeline = Some(active);
                        next_retry_at = None;
                        control_api.notify_state_changed();
                    }
                    Err(PipelineStartError::TargetUnavailable(target_label)) => {
                        if want_recording {
                            warn!(
                                target = %target_label,
                                "cannot start continuous recording while target window is closed"
                            );
                            want_recording = false;
                            emit_recording_state(&on_recording_state, false);
                            emit_toast(
                                &on_toast,
                                ToastMessage::simple(
                                    ToastTone::Warning,
                                    "WINDOW NOT OPEN",
                                    format!("Cannot record — {target_label} is not open"),
                                    "Open that app or switch capture source to Main monitor",
                                ),
                            );
                        }
                        if want_replay {
                            if waiting_target_logged.as_deref() != Some(target_label.as_str()) {
                                info!(
                                    target = %target_label,
                                    "target window not currently open; waiting to auto-attach"
                                );
                                waiting_target_logged = Some(target_label.clone());
                            }
                            update_waiting_for_target_status(&status, &cfg, &target_label);
                            next_retry_at = Some(Instant::now() + Duration::from_secs(1));
                        } else {
                            update_stopped_status(&status, &cfg);
                            next_retry_at = None;
                        }
                        control_api.notify_state_changed();
                    }
                    Err(PipelineStartError::Failed(err)) => {
                        waiting_target_logged = None;
                        if want_recording && !want_replay {
                            error!(error = %err, "failed to start continuous recording pipeline");
                            want_recording = false;
                            emit_recording_state(&on_recording_state, false);
                            emit_toast(
                                &on_toast,
                                ToastMessage::simple(
                                    ToastTone::Error,
                                    "REC FAILED",
                                    "Could not start recording",
                                    err.clone(),
                                ),
                            );
                            let mut st = status
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            st.state = EngineState::Error(err.clone());
                            st.is_recording = false;
                            st.recording_starting = false;
                            st.recording_elapsed_secs = 0.0;
                            st.recording_bytes = 0;
                            st.recording_dropped_video = 0;
                            st.recording_dropped_audio = 0;
                            st.last_error = Some(err);
                            next_retry_at = None;
                        } else {
                            error!(error = %err, "failed to start Instant Replay pipeline; retrying in 2s");
                            {
                                let mut st = status
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                st.state = EngineState::Error(err.clone());
                                st.last_error = Some(err);
                            }
                            next_retry_at = Some(Instant::now() + Duration::from_secs(2));
                        }
                        control_api.notify_state_changed();
                    }
                }
            }
            continue;
        }

        if let Some(ref mut active) = pipeline {
            // Event-driven WGC + command wakeup: `EngineHandle::try_send` wakes `latest_slot`
            // immediately, so static desktop ticks sleep up to the exact next due deadline
            // (telemetry 125 ms / static heartbeat 250 ms / pending trigger 25 ms) instead of
            // waking at 100 Hz (10 ms) to poll empty queues and COM event loops.
            let waiting_rec_kf_submitted = match active.continuous_rec {
                Some(ActiveContinuousRec::WaitingForKeyframe {
                    frames_submitted, ..
                }) => Some(frames_submitted),
                _ => None,
            };
            let waiting_rec_kf = waiting_rec_kf_submitted.is_some();
            let until_heartbeat =
                Duration::from_millis(250).saturating_sub(active.last_encoded_at.elapsed());
            let until_telemetry =
                Duration::from_millis(125).saturating_sub(active.last_telemetry_update.elapsed());
            let wait_timeout = engine_wait_timeout(
                waiting_rec_kf_submitted,
                until_heartbeat,
                until_telemetry,
                !trigger_queue.is_empty(),
            );
            let expected_wake_gen =
                pre_drain_wake_gen.unwrap_or_else(|| active.latest_slot.wake_generation());
            let got_new_frame = active.latest_slot.wait_for_new_frame_since_wake(
                active.last_encoded_frame_index,
                expected_wake_gen,
                wait_timeout,
            );
            match rx.try_recv() {
                Ok(cmd) => {
                    buffered_cmd = Some(cmd);
                    continue;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => break,
            }

            // Detect closed/destroyed captured targets immediately (`GraphicsCaptureItem::Closed`
            // or `!IsWindow(hwnd)`) so Wisp drops stale HWNDs & frozen frames and auto-reattaches
            // cleanly when the user reopens the app (or recovers if a monitor session closed).
            if active.capture_session.is_target_closed() {
                handle_closed_capture_session(
                    active,
                    &cfg,
                    want_replay,
                    &mut want_recording,
                    &mut pending_rec_finalizers,
                    &mut valorant_tap,
                    &mut trigger_queue,
                    &mut waiting_target_logged,
                    &mut waiting_for_reattach_toast,
                    &mut next_retry_at,
                    &status,
                    &on_recording_state,
                    &control_api,
                    None,
                );
                pipeline = None;
                continue;
            }

            let heartbeat_due = active.last_encoded_at.elapsed() >= Duration::from_millis(250);
            let should_step_frame = got_new_frame
                || waiting_rec_kf
                || heartbeat_due
                || active.encoder.has_pending_output();
            let step_result = if should_step_frame {
                let step_started = Instant::now();
                let res = active.step_one_frame(&mut video_scratch, want_replay);
                active
                    .performance
                    .frame_step
                    .observe(step_started.elapsed());
                res
            } else {
                query_qpc_timestamp().map_err(|e| e.to_string())
            };
            match step_result {
                Ok(now_qpc) => {
                    // Detect background continuous recording writer failures (e.g. disk full or
                    // queue saturation) or failed file open promptly so state never stays stuck.
                    if want_recording {
                        if let Some(reason) = active.continuous_rec_failure() {
                            let (_, _, _, _, dropped_v, dropped_a) = active.recording_telemetry();
                            warn!(
                                reason = %reason,
                                dropped_video = dropped_v,
                                dropped_audio = dropped_a,
                                "stopping continuous recording after writer error"
                            );
                            if let Some(jh) =
                                active.finish_continuous_recording(false, Some(reason.clone()))
                            {
                                pending_rec_finalizers.push(jh);
                            }
                            want_recording = false;
                            emit_recording_state(&on_recording_state, false);
                            if !want_replay {
                                valorant_tap.release();
                                pipeline = None;
                                trigger_queue = PendingTriggerQueue::default();
                                update_stopped_status(&status, &cfg);
                                let mut st = status
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                st.recording_dropped_video = dropped_v;
                                st.recording_dropped_audio = dropped_a;
                                st.last_error = Some(reason);
                                continue;
                            } else {
                                let mut st = status
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                st.is_recording = false;
                                st.recording_starting = false;
                                st.recording_elapsed_secs = 0.0;
                                st.recording_bytes = 0;
                                st.recording_dropped_video = dropped_v;
                                st.recording_dropped_audio = dropped_a;
                                st.last_error = Some(reason);
                            }
                        } else if !active.has_continuous_rec() {
                            want_recording = false;
                            emit_recording_state(&on_recording_state, false);
                            if !want_replay {
                                valorant_tap.release();
                                pipeline = None;
                                trigger_queue = PendingTriggerQueue::default();
                                update_stopped_status(&status, &cfg);
                                continue;
                            }
                        }
                    }

                    // Passive 5 Hz Valorant live auto-clipping (zero-injection 2-ROI GPU tap +
                    // read-only ShooterGame.log). Reclaims 100% of staging VRAM when disabled/idle.
                    if want_replay
                        && cfg.valorant_auto_clip.enabled
                        && cfg.valorant_auto_clip.any_event_enabled()
                        && last_autoclip_poll.elapsed() >= Duration::from_millis(200)
                    {
                        last_autoclip_poll = Instant::now();
                        let val_fg = is_valorant_foreground();
                        if val_fg || last_autoclip_log_poll.elapsed() >= Duration::from_secs(1) {
                            last_autoclip_log_poll = Instant::now();
                            let _ = valorant_log.poll();
                        }
                        let log_state = valorant_log.state();
                        valorant_tracker.set_buffer_lookback_secs(cfg.replay.lookback_secs);
                        let need_val_roi =
                            val_fg && log_state.in_live_match && !log_state.in_replay;
                        if need_val_roi {
                            let kf_view = if active.latest_slot.is_direct_yuv() {
                                valorant_tap
                                    .sample_killfeed_direct_yuv(&active.d3d11, &active.latest_slot)
                            } else if let Ok(Some((tex, _frame_qpc))) = active.latest_slot.latest()
                            {
                                valorant_tap.sample_killfeed(&active.d3d11, &tex)
                            } else {
                                None
                            };
                            if let Some(kf_view) = kf_view {
                                let wall_secs = autoclip_epoch.elapsed().as_secs_f64();
                                let directives = valorant_tracker.observe_frame(
                                    &cfg.valorant_auto_clip,
                                    log_state,
                                    kf_view,
                                    now_qpc,
                                    wall_secs,
                                );
                                for dir in directives {
                                    match dir {
                                        AutoClipDirective::AddBookmark { qpc_hns, label } => {
                                            let (_, created_label) = build_clip_filename("auto");
                                            info!(
                                                bookmark = %label,
                                                "Valorant auto-clip marker stamped"
                                            );
                                            active.bookmarks.push(BookmarkEntry {
                                                qpc_hns,
                                                label,
                                                created_label,
                                            });
                                        }
                                        AutoClipDirective::UpsertClip {
                                            trigger,
                                            max_total_secs,
                                        } => {
                                            info!(
                                                label = %trigger.label,
                                                tags = ?trigger.event_tags,
                                                mode = ?trigger.game_mode,
                                                map = ?trigger.map_name,
                                                round = ?trigger.round,
                                                pre_sec = trigger.pre_sec,
                                                post_sec = trigger.post_sec,
                                                max_total_secs,
                                                match_id = ?trigger.match_id,
                                                "Valorant auto-clip trigger queued/extended (silent)"
                                            );
                                            trigger_queue.upsert_or_extend(trigger, max_total_secs);
                                        }
                                        AutoClipDirective::ShortenRoundTail {
                                            merge_key,
                                            tail_secs,
                                        } => {
                                            info!(
                                                merge_key = %merge_key,
                                                tail_secs,
                                                "Valorant auto-clip flushing pending round/streak clip"
                                            );
                                            trigger_queue.shorten_tail_for_merge_key(
                                                &merge_key, now_qpc, tail_secs,
                                            );
                                        }
                                    }
                                }
                            }
                        } else {
                            valorant_tap.cancel_pending_direct_yuv(&active.latest_slot);
                            if !log_state.in_live_match || log_state.in_replay {
                                if let Some(AutoClipDirective::ShortenRoundTail {
                                    merge_key,
                                    tail_secs,
                                }) = valorant_tracker.flush_active_clip(now_qpc)
                                {
                                    info!(
                                        merge_key = %merge_key,
                                        tail_secs,
                                        "Valorant match ended — flushing final pending round clip"
                                    );
                                    trigger_queue
                                        .shorten_tail_for_merge_key(&merge_key, now_qpc, tail_secs);
                                }
                                valorant_tap.release();
                                if !val_fg {
                                    valorant_log.release_handle();
                                }
                            }
                        }
                    }

                    // Drain Counter-Strike 2 official Valve GSI auto-clip directives (0% GPU/VRAM).
                    if want_replay && let Some(ref cs2) = cs2_gsi_server {
                        for dir in cs2.drain_directives() {
                            match dir {
                                Cs2AutoClipDirective::AddBookmark { qpc_hns, label } => {
                                    let (_, created_label) = build_clip_filename("cs2");
                                    info!(bookmark = %label, "CS2 GSI auto-clip marker stamped");
                                    active.bookmarks.push(BookmarkEntry {
                                        qpc_hns,
                                        label,
                                        created_label,
                                    });
                                }
                                Cs2AutoClipDirective::UpsertClip {
                                    trigger,
                                    max_total_secs,
                                } => {
                                    info!(
                                        label = %trigger.label,
                                        tags = ?trigger.event_tags,
                                        mode = ?trigger.game_mode,
                                        map = ?trigger.map_name,
                                        round = ?trigger.round,
                                        pre_sec = trigger.pre_sec,
                                        post_sec = trigger.post_sec,
                                        max_total_secs,
                                        "CS2 GSI auto-clip trigger queued/extended (silent)"
                                    );
                                    trigger_queue.upsert_or_extend(trigger, max_total_secs);
                                }
                                Cs2AutoClipDirective::ShortenRoundTail {
                                    merge_key,
                                    tail_secs,
                                } => {
                                    info!(
                                        merge_key = %merge_key,
                                        tail_secs,
                                        "CS2 GSI flushing pending round/streak clip"
                                    );
                                    trigger_queue
                                        .shorten_tail_for_merge_key(&merge_key, now_qpc, tail_secs);
                                }
                            }
                        }
                    }

                    let retention = cfg
                        .retention_enabled
                        .then_some((cfg.retention_max_gb, cfg.retention_max_days));
                    let ready = trigger_queue.pop_ready(now_qpc);
                    let has_pending_auto = !trigger_queue.is_empty();
                    for ready_trigger in ready {
                        active.spawn_flush(
                            ready_trigger,
                            cfg.clips_dir.clone(),
                            retention,
                            cfg.consume_buffer_on_manual_save,
                            has_pending_auto,
                            Arc::clone(&status),
                            on_toast.clone(),
                            companion_bus.clone(),
                        );
                    }

                    if active.last_telemetry_update.elapsed() >= Duration::from_millis(125) {
                        active.last_telemetry_update = Instant::now();
                        active
                            .bookmarks
                            .prune_older_than(now_qpc, cfg.replay.lookback_secs);
                        // Sample heavy OS/DXGI telemetry (`GetProcessMemoryInfo`, `QueryVideoMemoryInfo`,
                        // `GetProcessTimes`) and O(N) capture/pipeline p95/p99 summaries at 1 Hz instead
                        // of 8 Hz, leaving live audio VU meters and buffer counters at 8 Hz.
                        let (snap, capture_summary, perf_snapshot, loopback_telemetry) = if active
                            .last_os_telemetry_update
                            .elapsed()
                            >= Duration::from_secs(1)
                        {
                            active.last_os_telemetry_update = Instant::now();
                            let snap = active.telemetry.sample(active.d3d11.adapter3()).ok();
                            let capture_summary = active
                                .capture_session
                                .live_summary_with_scratch(&mut active.capture_summary_scratch);
                            let perf_snapshot = active.performance.snapshot();
                            let loopback_telemetry = active
                                .seven_track_guard
                                .as_ref()
                                .map(SevenTrackPerAppGuard::snapshot_telemetry);
                            (
                                snap,
                                Some(capture_summary),
                                Some(perf_snapshot),
                                loopback_telemetry,
                            )
                        } else {
                            (None, None, None, None)
                        };
                        let sys_audio_bytes = active
                            .audio_ring
                            .as_ref()
                            .map(|r| {
                                r.lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .total_bytes()
                            })
                            .unwrap_or(0);
                        let mic_audio_bytes = active
                            .mic_audio_ring
                            .as_ref()
                            .map(|r| {
                                r.lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .total_bytes()
                            })
                            .unwrap_or(0);
                        let audio_bytes = sys_audio_bytes + mic_audio_bytes;
                        let video_bytes = active.video_ring.total_bytes();
                        let (sys_db, mic_db, ptt_active, comp_gr_db, duck_db, ch_db, sub_db) =
                            active.audio_meters.take_peaks();
                        let live_names = active
                            .audio_guard
                            .as_ref()
                            .map(WasapiCaptureGuard::active_device_names);
                        let (
                            rec_active,
                            rec_starting,
                            rec_elapsed,
                            rec_bytes,
                            rec_drop_v,
                            rec_drop_a,
                        ) = active.recording_telemetry();
                        let mut st = status
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st.replay_buffering = want_replay;
                        st.is_recording = want_recording && rec_active;
                        st.recording_starting = want_recording && rec_starting;
                        st.recording_elapsed_secs = if want_recording { rec_elapsed } else { 0.0 };
                        st.recording_bytes = if want_recording { rec_bytes } else { 0 };
                        if want_recording {
                            st.recording_dropped_video = rec_drop_v;
                            st.recording_dropped_audio = rec_drop_a;
                        }
                        if let Some((sys_name, mic_name)) = live_names {
                            if !sys_name.is_empty() {
                                st.audio_device_name = sys_name;
                            }
                            if !mic_name.is_empty() {
                                st.mic_device_name = mic_name;
                            }
                        }
                        st.buffered_secs = active.video_ring.buffered_secs();
                        st.buffer_video_mb = video_bytes as f64 / (1024.0 * 1024.0);
                        st.buffer_audio_mb = audio_bytes as f64 / (1024.0 * 1024.0);
                        st.buffer_ram_mb = (active.video_ring.ram_bytes() + audio_bytes) as f64
                            / (1024.0 * 1024.0);
                        st.buffer_disk_mb =
                            active.video_ring.disk_bytes() as f64 / (1024.0 * 1024.0);
                        st.buffer_mb = st.buffer_video_mb + st.buffer_audio_mb;
                        st.buffer_cap_mb = active.video_ring.max_bytes() as f64 / (1024.0 * 1024.0);
                        st.buffer_gop_count = active.video_ring.gop_count();
                        st.buffer_evicted_gops = active.video_ring.evicted_gops();
                        st.effective_bitrate_mbps = active.video_ring.effective_bitrate_mbps();
                        st.active_bookmarks = active.bookmarks.len();
                        if let Some(capture_summary) = capture_summary {
                            st.dropped_frames =
                                active.dropped_frames + capture_summary.dropped_frames;
                            let performance = &mut st.runtime_telemetry.performance;
                            performance.capture_arrived_frames = capture_summary.arrived_frames;
                            performance.capture_accepted_frames = capture_summary.accepted_frames;
                            performance.capture_paced_skipped_frames =
                                capture_summary.paced_skipped_frames;
                            performance.capture_dropped_frames = capture_summary.dropped_frames;
                            performance.capture_non_monotonic_frames =
                                capture_summary.non_monotonic_frames;
                            performance.capture_recreate_count = capture_summary.recreate_count;
                            performance.capture_avg_fps = capture_summary.avg_fps;
                            performance.capture_interval_avg_ms = capture_summary.interval_avg_ms;
                            performance.capture_interval_p95_ms = capture_summary.interval_p95_ms;
                            performance.capture_interval_p99_ms = capture_summary.interval_p99_ms;
                            performance.capture_interval_max_ms = capture_summary.interval_max_ms;
                            if let Some(perf_snapshot) = perf_snapshot {
                                perf_snapshot.write_to(performance);
                            }
                        }
                        st.system_audio_db = if sys_db > st.system_audio_db {
                            sys_db
                        } else {
                            (st.system_audio_db - 4.0).max(sys_db).max(-96.0)
                        };
                        st.mic_audio_db = if mic_db > st.mic_audio_db {
                            mic_db
                        } else {
                            (st.mic_audio_db - 4.0).max(mic_db).max(-96.0)
                        };
                        st.mic_ptt_active = ptt_active;
                        st.mic_comp_gr_db = if comp_gr_db < st.mic_comp_gr_db {
                            comp_gr_db
                        } else {
                            (st.mic_comp_gr_db + 2.5).min(comp_gr_db).min(0.0)
                        };
                        st.system_duck_db = if duck_db < st.system_duck_db {
                            duck_db
                        } else {
                            (st.system_duck_db + 2.5).min(duck_db).min(0.0)
                        };
                        for i in 0..MIXER_CHANNEL_COUNT {
                            st.mixer_channel_db[i] = if ch_db[i] > st.mixer_channel_db[i] {
                                ch_db[i]
                            } else {
                                (st.mixer_channel_db[i] - 4.0).max(ch_db[i]).max(-96.0)
                            };
                        }
                        for i in 0..SUBMIX_BUS_COUNT {
                            st.mixer_submix_db[i] = if sub_db[i] > st.mixer_submix_db[i] {
                                sub_db[i]
                            } else {
                                (st.mixer_submix_db[i] - 4.0).max(sub_db[i]).max(-96.0)
                            };
                        }
                        {
                            st.cs2_gsi_status = cs2_gsi_server
                                .as_ref()
                                .map_or(Cs2GsiStatus::Disabled, Cs2GsiServer::status);
                        }
                        st.vst3_slots = active.vst3_bridge.snapshot_statuses();
                        st.runtime_telemetry.engine_queue_capacity = ENGINE_COMMAND_QUEUE_CAP;
                        st.runtime_telemetry.engine_queue_saturated =
                            queue_saturated.load(Ordering::Relaxed);
                        st.runtime_telemetry.remote_action_backpressure =
                            remote_backpressure.load(Ordering::Relaxed);
                        if let Some(lt) = loopback_telemetry {
                            st.runtime_telemetry.loopback_dropped_packets = lt.dropped_packets;
                            st.runtime_telemetry.loopback_invalidations = lt.invalidation_count;
                            st.runtime_telemetry.loopback_discontinuities = lt.discontinuity_count;
                            st.runtime_telemetry.loopback_timestamp_errors =
                                lt.timestamp_error_count;
                            st.runtime_telemetry.loopback_qpc_gaps_filled =
                                lt.qpc_gap_bridged_count;
                            st.runtime_telemetry.loopback_max_gap_ms = lt.max_qpc_gap_ms;
                            st.runtime_telemetry.loopback_device_swaps_recovered =
                                lt.device_swaps_recovered;
                            st.runtime_telemetry.loopback_restarts_recovered =
                                lt.restarts_recovered;
                            st.runtime_telemetry.loopback_max_recovery_ms = lt.max_recovery_ms;
                        }
                        if let Some(s) = snap {
                            st.cpu_pct = s.cpu_pct;
                            st.ram_mb = s.ram_mb;
                            st.vram_mb = s.vram_mb;
                            st.idle_disk_write_bps = s.disk_write_bps;
                        }
                    }
                }
                Err(err) => {
                    if active.capture_session.is_target_closed() {
                        handle_closed_capture_session(
                            active,
                            &cfg,
                            want_replay,
                            &mut want_recording,
                            &mut pending_rec_finalizers,
                            &mut valorant_tap,
                            &mut trigger_queue,
                            &mut waiting_target_logged,
                            &mut waiting_for_reattach_toast,
                            &mut next_retry_at,
                            &status,
                            &on_recording_state,
                            &control_api,
                            Some(&err),
                        );
                        pipeline = None;
                        continue;
                    }
                    warn!(error = %err, "capture/encode error; recovering in 500ms");
                    if want_recording {
                        active.finish_continuous_recording(
                            true,
                            Some("Capture source interrupted".into()),
                        );
                        want_recording = false;
                        emit_recording_state(&on_recording_state, false);
                    }
                    {
                        let mut st = status
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        st.state = EngineState::Error(format!("Recovering: {err}"));
                        st.is_recording = false;
                        st.recording_starting = false;
                        st.recording_elapsed_secs = 0.0;
                        st.recording_bytes = 0;
                        st.last_error = Some(err);
                    }
                    valorant_tap.release();
                    pipeline = None;
                    next_retry_at = if want_replay {
                        Some(Instant::now() + Duration::from_millis(500))
                    } else {
                        None
                    };
                }
            }
        }
    }

    control_api.stop();

    // Synchronously finalize any active continuous recording before process exit so the MP4
    // container is always valid and playable on disk!
    if let Some(ref mut active) = pipeline {
        active.finish_continuous_recording(true, None);
    }
    for jh in pending_rec_finalizers.drain(..) {
        if let Err(panic_payload) = jh.join() {
            error!(
                ?panic_payload,
                "continuous recording finalizer thread panicked during shutdown"
            );
        }
    }
    emit_recording_state(&on_recording_state, false);
    if let Some(cs2) = cs2_gsi_server.take() {
        // Keep `gamestate_integration_wisp.cfg` installed across normal Wisp app restarts
        // (it is removed cleanly only when the user explicitly toggles CS2 Auto-Clipping OFF).
        cs2.stop(false);
    }
    valorant_tap.release();
    drop(pipeline);
    update_stopped_status(&status, &cfg);
    handle.mark_engine_stopped();
    info!("replay-engine supervisor shut down cleanly");
}

fn drain_finished_finalizers(pending: &mut Vec<JoinHandle<()>>) {
    let mut i = 0;
    while i < pending.len() {
        if pending[i].is_finished() {
            let jh = pending.swap_remove(i);
            if let Err(panic_payload) = jh.join() {
                error!(
                    ?panic_payload,
                    "continuous recording finalizer thread panicked"
                );
            }
        } else {
            i += 1;
        }
    }
}

fn sync_cs2_gsi_server(
    slot: &mut Option<Cs2GsiServer>,
    cfg: &mut AppConfig,
    config_path: &Path,
    shared_config: &Arc<Mutex<AppConfig>>,
    status: &Arc<Mutex<EngineStatus>>,
    clock: &Cs2QpcClock,
) {
    if !cfg.cs2_auto_clip.enabled {
        if let Some(old) = slot.take() {
            old.stop(true);
        } else if let Some(root) = replay_triggers::cs2::discover_cs2_install_dir(
            cfg.cs2_auto_clip.custom_cs2_dir.as_deref(),
        ) {
            let _ = replay_triggers::cs2::remove_gsi_cfg(&root);
        }
        let mut st = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.cs2_gsi_status = Cs2GsiStatus::Disabled;
        return;
    }

    if cfg.cs2_auto_clip.auth_token.trim().is_empty() {
        cfg.cs2_auto_clip.auth_token = generate_csprng_token();
        if let Err(err) = save_config(config_path, cfg) {
            warn!(error = %err, "failed to persist newly generated CS2 GSI auth token");
        }
        *shared_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.clone();
    }

    let need_new = match slot.as_ref() {
        None => true,
        Some(existing) => existing.needs_restart_for(&cfg.cs2_auto_clip),
    };
    if need_new {
        if let Some(old) = slot.take() {
            old.stop(false);
        }
        let srv = Cs2GsiServer::start(
            cfg.cs2_auto_clip.clone(),
            cfg.replay.lookback_secs,
            Arc::clone(clock),
            true,
        );
        let cs2_st = srv.status();
        *slot = Some(srv);
        let mut st = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.cs2_gsi_status = cs2_st;
    } else if let Some(existing) = slot.as_ref() {
        existing.update_config(cfg.cs2_auto_clip.clone(), cfg.replay.lookback_secs);
        let cs2_st = existing.status();
        let mut st = status
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.cs2_gsi_status = cs2_st;
    }
}

fn enqueue_remote_engine_command(
    tx: &SyncSender<EngineCommand>,
    cmd: EngineCommand,
    queue_saturated: &AtomicU64,
    remote_backpressure: &AtomicU64,
) -> Result<(), String> {
    tx.try_send(cmd).map_err(|e| match e {
        TrySendError::Full(_) => {
            queue_saturated.fetch_add(1, Ordering::Relaxed);
            remote_backpressure.fetch_add(1, Ordering::Relaxed);
            "engine command queue busy; retry shortly".to_string()
        }
        TrySendError::Disconnected(_) => "engine unavailable".to_string(),
    })
}

fn bound_telemetry_error_text(raw: &str) -> String {
    const MAX_CHARS: usize = 256;
    let scrubbed = scrub_sensitive_text(raw);
    if scrubbed.chars().count() <= MAX_CHARS {
        scrubbed
    } else {
        let mut out: String = scrubbed.chars().take(MAX_CHARS).collect();
        out.push_str("...");
        out
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_remote_control_server(
    runtime: &mut ControlApiRuntime,
    cfg: &mut AppConfig,
    config_path: &Path,
    shared_config: &Arc<Mutex<AppConfig>>,
    status: &Arc<Mutex<EngineStatus>>,
    cmd_tx: &SyncSender<EngineCommand>,
    queue_saturated: &Arc<AtomicU64>,
    remote_backpressure: &Arc<AtomicU64>,
) {
    let status_for_snap = Arc::clone(status);
    let status_for_act = Arc::clone(status);
    let config_for_snap = Arc::clone(shared_config);
    let config_for_act = Arc::clone(shared_config);
    let status_for_ws = Arc::clone(status);
    let tx_for_act = cmd_tx.clone();
    let q_sat_for_act = Arc::clone(queue_saturated);
    let r_bp_for_act = Arc::clone(remote_backpressure);
    let port_for_ws = cfg.remote_control.port;

    let (next_status, token_generated) =
        runtime.sync(&mut cfg.remote_control, move || ControlApiCallbacks {
            on_get_snapshot: Arc::new(move || {
                let s = status_for_snap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let c = config_for_snap
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                ControlApiSnapshot::from_live(&s, &c)
            }),
            on_action: Arc::new(move |action| {
                let mut next_cfg = config_for_act
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let vst3_slots = status_for_act
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .vst3_slots
                    .clone();
                let effect = apply_remote_control_action_with_runtime(
                    &mut next_cfg,
                    Some(&vst3_slots),
                    &action,
                )?;
                let qpc = query_qpc_timestamp().unwrap_or_default();
                let label = match effect {
                    RemoteControlEffect::NoOp => "ok".to_string(),
                    RemoteControlEffect::ConfigUpdated => {
                        enqueue_remote_engine_command(
                            &tx_for_act,
                            EngineCommand::ApplyConfig(Box::new(next_cfg)),
                            &q_sat_for_act,
                            &r_bp_for_act,
                        )?;
                        "config_updated".to_string()
                    }
                    RemoteControlEffect::TriggerSaveShort => {
                        enqueue_remote_engine_command(
                            &tx_for_act,
                            EngineCommand::TriggerSave(ReplayTrigger::short_clip(
                                qpc,
                                next_cfg.short_clip_secs,
                            )),
                            &q_sat_for_act,
                            &r_bp_for_act,
                        )?;
                        "save_short_queued".to_string()
                    }
                    RemoteControlEffect::TriggerSaveLong => {
                        enqueue_remote_engine_command(
                            &tx_for_act,
                            EngineCommand::TriggerSave(ReplayTrigger::manual(
                                qpc,
                                next_cfg.effective_long_clip_secs(),
                            )),
                            &q_sat_for_act,
                            &r_bp_for_act,
                        )?;
                        "save_long_queued".to_string()
                    }
                    RemoteControlEffect::TriggerScreenshot => {
                        enqueue_remote_engine_command(
                            &tx_for_act,
                            EngineCommand::CaptureScreenshot,
                            &q_sat_for_act,
                            &r_bp_for_act,
                        )?;
                        "screenshot_queued".to_string()
                    }
                    RemoteControlEffect::TriggerBookmark(text) => {
                        enqueue_remote_engine_command(
                            &tx_for_act,
                            EngineCommand::AddBookmark {
                                qpc_hns: qpc,
                                label: text,
                            },
                            &q_sat_for_act,
                            &r_bp_for_act,
                        )?;
                        "bookmark_added".to_string()
                    }
                    RemoteControlEffect::ReloadVst3 => {
                        enqueue_remote_engine_command(
                            &tx_for_act,
                            EngineCommand::ReloadVst3,
                            &q_sat_for_act,
                            &r_bp_for_act,
                        )?;
                        "vst3_reload_queued".to_string()
                    }
                };
                Ok(label)
            }),
            on_ws_count_changed: Arc::new(move |ws_clients| {
                let mut st = status_for_ws
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let RemoteControlStatus::Listening { port, .. } = st.remote_control_status {
                    st.remote_control_status = RemoteControlStatus::Listening { port, ws_clients };
                } else {
                    st.remote_control_status = RemoteControlStatus::Listening {
                        port: port_for_ws,
                        ws_clients,
                    };
                }
            }),
        });

    if token_generated && matches!(next_status, RemoteControlStatus::Listening { .. }) {
        if let Err(err) = save_config(config_path, cfg) {
            warn!(error = %err, "failed to persist newly generated Control API auth token");
        }
        *shared_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg.clone();
    }
    let mut st = status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match &next_status {
        RemoteControlStatus::PortInUse { port } => {
            st.runtime_telemetry.last_control_api_error =
                Some(format!("loopback port {port} already in use"));
        }
        RemoteControlStatus::Error { detail } => {
            st.runtime_telemetry.last_control_api_error = Some(bound_telemetry_error_text(detail));
        }
        RemoteControlStatus::Disabled | RemoteControlStatus::Listening { .. } => {}
    }
    st.runtime_telemetry.engine_queue_saturated = queue_saturated.load(Ordering::Relaxed);
    st.runtime_telemetry.remote_action_backpressure = remote_backpressure.load(Ordering::Relaxed);
    st.remote_control_status = next_status;
}

#[allow(clippy::too_many_arguments)]
fn handle_closed_capture_session(
    active: &mut ActivePipeline,
    cfg: &AppConfig,
    want_replay: bool,
    want_recording: &mut bool,
    pending_rec_finalizers: &mut Vec<JoinHandle<()>>,
    valorant_tap: &mut ValorantAutoClipTap,
    trigger_queue: &mut PendingTriggerQueue,
    waiting_target_logged: &mut Option<String>,
    waiting_for_reattach_toast: &mut bool,
    next_retry_at: &mut Option<Instant>,
    status: &Arc<Mutex<EngineStatus>>,
    on_recording_state: &Option<RecordingStateUpdateFn>,
    control_api: &ControlApiRuntime,
    step_error: Option<&str>,
) {
    let target_label = cfg.target.display_label();
    let is_window = cfg.target.is_window();
    if is_window {
        info!(
            target = %target_label,
            step_error,
            "captured window closed; tearing down stale WGC session and waiting for reopen"
        );
    } else {
        warn!(
            target = %target_label,
            step_error,
            "capture session closed by Windows; recovering in 500ms"
        );
    }
    if *want_recording {
        let stop_reason = if is_window {
            format!("Captured window ({target_label}) closed")
        } else {
            "Capture source closed".to_string()
        };
        if let Some(jh) = active.finish_continuous_recording(false, Some(stop_reason)) {
            pending_rec_finalizers.push(jh);
        }
        *want_recording = false;
        emit_recording_state(on_recording_state, false);
    }
    valorant_tap.cancel_pending_direct_yuv(&active.latest_slot);
    valorant_tap.release();
    *trigger_queue = PendingTriggerQueue::default();
    if want_replay {
        if is_window {
            *waiting_target_logged = Some(target_label.clone());
            *waiting_for_reattach_toast = true;
            update_waiting_for_target_status(status, cfg, &target_label);
            *next_retry_at = Some(Instant::now() + Duration::from_secs(1));
        } else {
            *waiting_target_logged = None;
            *waiting_for_reattach_toast = false;
            let mut st = status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.state = EngineState::Error("Recovering: capture session closed".into());
            st.is_recording = false;
            st.recording_starting = false;
            st.recording_elapsed_secs = 0.0;
            st.recording_bytes = 0;
            st.last_error = Some("Capture session closed".into());
            *next_retry_at = Some(Instant::now() + Duration::from_millis(500));
        }
    } else {
        *waiting_target_logged = None;
        *waiting_for_reattach_toast = false;
        update_stopped_status(status, cfg);
        *next_retry_at = None;
    }
    control_api.notify_state_changed();
}

fn update_waiting_for_target_status(
    status: &Arc<Mutex<EngineStatus>>,
    cfg: &AppConfig,
    target_label: &str,
) {
    let mut st = status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    st.state = EngineState::WaitingForTarget(target_label.to_string());
    st.replay_buffering = true;
    st.is_recording = false;
    st.recording_starting = false;
    st.recording_elapsed_secs = 0.0;
    st.recording_bytes = 0;
    st.recording_dropped_video = 0;
    st.recording_dropped_audio = 0;
    st.buffered_secs = 0.0;
    st.buffer_mb = 0.0;
    st.buffer_video_mb = 0.0;
    st.buffer_audio_mb = 0.0;
    st.buffer_ram_mb = 0.0;
    st.buffer_disk_mb = 0.0;
    st.buffer_storage = cfg.replay.buffer_storage;
    st.active_codec = cfg.replay.codec;
    st.buffer_cap_mb = cfg.replay.effective_video_ring_max_bytes() as f64 / (1024.0 * 1024.0);
    st.buffer_gop_count = 0;
    st.buffer_evicted_gops = 0;
    st.effective_bitrate_mbps = 0.0;
    st.active_bookmarks = 0;
    st.target_fps = cfg.replay.fps;
    st.target_lookback_secs = cfg.replay.lookback_secs;
    st.audio_active = false;
    st.system_audio_db = -96.0;
    st.mic_audio_db = -96.0;
    st.mic_ptt_active = false;
    st.mic_comp_gr_db = 0.0;
    st.system_duck_db = 0.0;
    st.mixer_channel_db = [-96.0; MIXER_CHANNEL_COUNT];
    st.mixer_submix_db = [-96.0; SUBMIX_BUS_COUNT];
    st.last_error = None;
}

fn update_stopped_status(status: &Arc<Mutex<EngineStatus>>, cfg: &AppConfig) {
    let mut st = status
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    st.state = EngineState::Stopped;
    st.replay_buffering = false;
    st.is_recording = false;
    st.recording_starting = false;
    st.recording_elapsed_secs = 0.0;
    st.recording_bytes = 0;
    st.recording_dropped_video = 0;
    st.recording_dropped_audio = 0;
    st.buffered_secs = 0.0;
    st.buffer_mb = 0.0;
    st.buffer_video_mb = 0.0;
    st.buffer_audio_mb = 0.0;
    st.buffer_ram_mb = 0.0;
    st.buffer_disk_mb = 0.0;
    st.buffer_storage = cfg.replay.buffer_storage;
    st.active_codec = cfg.replay.codec;
    st.buffer_cap_mb = cfg.replay.effective_video_ring_max_bytes() as f64 / (1024.0 * 1024.0);
    st.buffer_gop_count = 0;
    st.buffer_evicted_gops = 0;
    st.effective_bitrate_mbps = 0.0;
    st.active_bookmarks = 0;
    st.target_fps = cfg.replay.fps;
    st.target_lookback_secs = cfg.replay.lookback_secs;
    st.audio_active = false;
    st.system_audio_db = -96.0;
    st.mic_audio_db = -96.0;
    st.mic_ptt_active = false;
    st.mic_comp_gr_db = 0.0;
    st.system_duck_db = 0.0;
    st.mixer_channel_db = [-96.0; MIXER_CHANNEL_COUNT];
    st.mixer_submix_db = [-96.0; SUBMIX_BUS_COUNT];
}

static CLIP_FILENAME_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) fn build_clip_filename(label: &str) -> (String, String) {
    // SAFETY: `GetLocalTime` writes current local calendar date/time into stack `SYSTEMTIME`.
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    let seq = CLIP_FILENAME_SEQ.fetch_add(1, Ordering::Relaxed);
    let safe_label: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let stamp = format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}_{:03}-{:04}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds, seq
    );
    let human = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    );
    (format!("wisp_{stamp}_{safe_label}.mp4"), human)
}

fn log_clips_dir_migration(clips_dir: &Path) {
    match organize_clips_directory_if_needed(clips_dir) {
        Ok(report) if !report.is_clean() => {
            info!(
                clips_dir = %clips_dir.display(),
                library_meta = report.migrated_library_meta,
                bookmarks = report.moved_bookmarks,
                sidecars = report.moved_sidecars,
                audio_manifests = report.moved_audio_manifests,
                removed_duplicates = report.removed_duplicate_legacy,
                removed_orphans = report.removed_orphan_sidecars,
                skipped_conflicts = report.skipped_conflicts,
                failed_ops = report.failed_ops,
                "organized legacy clip metadata into .wisp/"
            );
        }
        Ok(_) => {}
        Err(err) => {
            warn!(
                error = %err,
                clips_dir = %clips_dir.display(),
                "failed to migrate legacy clip metadata into .wisp/"
            );
        }
    }
}

#[derive(Serialize)]
struct BookmarkSidecar<'a> {
    bookmark: &'a [ClipBookmark],
}

pub(crate) fn write_bookmarks_sidecar(
    mp4_path: &Path,
    bookmarks: &[ClipBookmark],
) -> Result<(), String> {
    let sidecar_path = bookmarks_sidecar_path(mp4_path);
    let text = toml::to_string_pretty(&BookmarkSidecar {
        bookmark: bookmarks,
    })
    .map_err(|e| e.to_string())?;
    write_bytes_atomic(&sidecar_path, "tmp", text.as_bytes()).map_err(|e| e.to_string())
}

fn build_screenshot_filename() -> String {
    // SAFETY: `GetLocalTime` writes current local calendar date/time into stack `SYSTEMTIME`.
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    format!(
        "shot_{:04}{:02}{:02}_{:02}{:02}{:02}_{:03}.png",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

fn spawn_screenshot_save(
    rgba_res: Result<(u32, u32, Vec<u8>), String>,
    clips_dir: PathBuf,
    status: Arc<Mutex<EngineStatus>>,
    start: Instant,
    on_toast: Option<ToastEmitFn>,
) {
    let _ = thread::Builder::new()
        .name("screenshot-save".into())
        .spawn(move || {
            let report_error = |log_msg: &str, toast_title: &str, err_prefix: &str, err: String| {
                error!(error = %err, "{log_msg}");
                emit_toast(
                    &on_toast,
                    ToastMessage::simple(ToastTone::Error, "SHOT FAILED", toast_title, err.clone()),
                );
                let mut st = status
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st.last_error = Some(format!("{err_prefix}: {err}"));
            };
            let (width, height, rgba) = match rgba_res {
                Ok(v) => v,
                Err(err) => {
                    report_error(
                        "screenshot capture failed",
                        "Screenshot capture failed",
                        "Screenshot failed",
                        err,
                    );
                    return;
                }
            };
            let shots_dir = clips_dir.join("Screenshots");
            if let Err(err) = fs::create_dir_all(&shots_dir) {
                error!(error = %err, "failed to create Screenshots directory");
                return;
            }
            let filename = build_screenshot_filename();
            let out_path = shots_dir.join(&filename);
            let write_res = (|| -> Result<u64, String> {
                let file = File::create(&out_path).map_err(|e| e.to_string())?;
                let writer = BufWriter::new(file);
                let mut enc = png::Encoder::new(writer, width, height);
                enc.set_color(png::ColorType::Rgba);
                enc.set_depth(png::BitDepth::Eight);
                enc.set_compression(png::Compression::Fast);
                let mut png_writer = enc.write_header().map_err(|e| e.to_string())?;
                png_writer
                    .write_image_data(&rgba)
                    .map_err(|e| e.to_string())?;
                png_writer.finish().map_err(|e| e.to_string())?;
                let bytes = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
                Ok(bytes)
            })();

            match write_res {
                Ok(size_bytes) => {
                    let capture_ms = start.elapsed().as_secs_f64() * 1000.0;
                    info!(
                        path = %out_path.display(),
                        width,
                        height,
                        size_kb = size_bytes / 1024,
                        capture_ms = format_args!("{:.1}", capture_ms),
                        "saved PNG screenshot"
                    );
                    let size_lbl = if size_bytes >= 1024 * 1024 {
                        format!("{:.1} MB", size_bytes as f64 / (1024.0 * 1024.0))
                    } else {
                        format!("{:.0} KB", size_bytes as f64 / 1024.0)
                    };
                    emit_toast(
                        &on_toast,
                        ToastMessage {
                            tone: ToastTone::Info,
                            badge: "SCREENSHOT".to_string(),
                            title: format!("{width}x{height} · {size_lbl}"),
                            subtitle: filename.clone(),
                            primary_action: Some(ToastAction {
                                label: "OPEN".to_string(),
                                path: out_path.clone(),
                            }),
                            folder_path: Some(shots_dir),
                            force_show: false,
                            duration_ms: DEFAULT_TOAST_DURATION_MS,
                        },
                    );
                    let mut st = status
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st.last_screenshot = Some(SavedScreenshotInfo {
                        path: out_path,
                        filename,
                        width,
                        height,
                        size_bytes,
                        capture_ms,
                    });
                    st.last_error = None;
                }
                Err(err) => {
                    report_error(
                        "failed to encode PNG screenshot",
                        "Screenshot save failed",
                        "Screenshot save failed",
                        err,
                    );
                }
            }
        });
}

/// Helper used by `tray.rs`, `replay-ui`, and CLI to dispatch a long-clip manual save trigger.
pub fn dispatch_manual_save(handle: &EngineHandle) {
    let long_secs = handle.config().effective_long_clip_secs();
    let now_qpc = query_qpc_timestamp().unwrap_or_default();
    let _ = handle.send(EngineCommand::TriggerSave(ReplayTrigger::manual(
        now_qpc, long_secs,
    )));
}

/// Dispatch a short-clip (`10..=30 s`) save trigger tagged `"short"`.
pub fn dispatch_short_save(handle: &EngineHandle) {
    let short_secs = handle.config().short_clip_secs;
    let now_qpc = query_qpc_timestamp().unwrap_or_default();
    let _ = handle.send(EngineCommand::TriggerSave(ReplayTrigger::short_clip(
        now_qpc, short_secs,
    )));
}

/// Dispatch an instant PNG screenshot capture.
pub fn dispatch_screenshot(handle: &EngineHandle) {
    let _ = handle.send(EngineCommand::CaptureScreenshot);
}

/// Dispatch an in-memory timestamp bookmark on the shared QPC clock.
pub fn dispatch_bookmark(handle: &EngineHandle) {
    let now_qpc = query_qpc_timestamp().unwrap_or_default();
    let _ = handle.send(EngineCommand::AddBookmark {
        qpc_hns: now_qpc,
        label: String::new(),
    });
}

/// Toggle Continuous Recording (start/stop direct-to-disk MP4 recording on the shared HW stream).
pub fn dispatch_toggle_recording(handle: &EngineHandle) {
    let _ = handle.send(EngineCommand::ToggleRecording);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_sdr_capture_prefers_direct_bgra_input() {
        assert!(pipeline_prefers_direct_bgra(
            CapturePixelFormat::Bgra8,
            (1920, 1080),
            (1920, 1080),
        ));
        assert!(!pipeline_prefers_direct_bgra(
            CapturePixelFormat::Bgra8,
            (2560, 1440),
            (1920, 1080),
        ));
        assert!(!pipeline_prefers_direct_bgra(
            CapturePixelFormat::Rgba16Float,
            (1920, 1080),
            (1920, 1080),
        ));
    }

    #[test]
    fn engine_wait_timeout_bounds_keyframe_wait_without_busy_spin() {
        let heartbeat = Duration::from_millis(200);
        let telemetry = Duration::from_millis(100);

        // Frame 0 submits immediately after requesting an IDR keyframe.
        assert_eq!(
            engine_wait_timeout(Some(0), heartbeat, telemetry, false),
            Duration::ZERO
        );
        // Once frame 0 is in flight, never busy-spin at Duration::ZERO while waiting for the IDR.
        assert_eq!(
            engine_wait_timeout(Some(1), heartbeat, telemetry, false),
            WAITING_REC_KF_POLL_INTERVAL
        );
        // Still honors an earlier telemetry deadline while waiting for the IDR.
        assert_eq!(
            engine_wait_timeout(Some(2), heartbeat, Duration::from_millis(3), false),
            Duration::from_millis(3)
        );
        // Normal idle mode sleeps until the earliest of heartbeat, telemetry, or pending triggers.
        assert_eq!(
            engine_wait_timeout(None, heartbeat, telemetry, false),
            telemetry
        );
        assert_eq!(
            engine_wait_timeout(None, heartbeat, telemetry, true),
            Duration::from_millis(25)
        );
    }

    #[test]
    fn timing_window_keeps_bounded_percentiles_and_maximum() {
        let mut window = TimingWindow::default();
        for sample_us in [100_u64, 200, 300, 400, 1_000] {
            window.observe(Duration::from_micros(sample_us));
        }

        assert_eq!(window.summary(), (5, 400, 1_000, 1_000, 1_000));

        for _ in 0..PERF_WINDOW_SAMPLES {
            window.observe(Duration::from_micros(2_000));
        }
        let (count, avg, p95, p99, max) = window.summary();
        assert_eq!(count as usize, PERF_WINDOW_SAMPLES);
        assert_eq!(avg, 2_000);
        assert_eq!(p95, 2_000);
        assert_eq!(p99, 2_000);
        assert_eq!(max, 2_000);

        for _ in 0..PERF_WINDOW_SAMPLES {
            window.observe(Duration::from_micros(100));
        }
        assert_eq!(
            window.summary(),
            (PERF_WINDOW_SAMPLES as u64, 100, 100, 100, 100)
        );
    }

    #[test]
    fn timing_window_select_matches_full_sort_across_edge_cases() {
        let full_sort = |vals: &[u64]| -> (u64, u64) {
            if vals.is_empty() {
                return (0, 0);
            }
            let mut s = vals.to_vec();
            s.sort_unstable();
            let p95_idx = ((s.len() as f64 * 0.95).ceil() as usize)
                .saturating_sub(1)
                .min(s.len() - 1);
            let p99_idx = ((s.len() as f64 * 0.99).ceil() as usize)
                .saturating_sub(1)
                .min(s.len() - 1);
            (s[p95_idx], s[p99_idx])
        };

        let mut cases: Vec<Vec<u64>> = vec![
            vec![],
            vec![42],
            vec![10, 2],
            vec![2, 10],
            vec![777; 256],
            vec![1, 1, 1, 2, 2, 99, 99, 99, 1000],
        ];
        for n in 3..=25_usize {
            cases.push((0..n).map(|i| ((i * 19) % n) as u64 * 13).collect());
        }
        let mut rng = 0x1234_5678_9ABC_DEF0_u64;
        let mut wrapped = Vec::with_capacity(PERF_WINDOW_SAMPLES + 512);
        for _ in 0..(PERF_WINDOW_SAMPLES + 512) {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            wrapped.push(rng % 20_000);
        }
        cases.push(wrapped);

        let mut scratch = Vec::with_capacity(PERF_WINDOW_SAMPLES);
        for case in &cases {
            let mut window = TimingWindow::default();
            for &us in case {
                window.observe(Duration::from_micros(us));
            }
            let active_slice = if case.len() > PERF_WINDOW_SAMPLES {
                &case[case.len() - PERF_WINDOW_SAMPLES..]
            } else {
                case.as_slice()
            };
            let (exp_p95, exp_p99) = full_sort(active_slice);
            let (count, _avg, got_p95, got_p99, _max) = window.summary_with_scratch(&mut scratch);
            assert_eq!(count as usize, active_slice.len());
            assert_eq!((got_p95, got_p99), (exp_p95, exp_p99));
        }
    }

    #[test]
    fn aligns_leading_offset_and_midstream_hot_reload_gap_with_silent_aac_frames() {
        let silent: Arc<[u8]> = Arc::from([0x21_u8, 0x10, 0x04, 0x60, 0x8C, 0x1C]);
        let real: Arc<[u8]> = Arc::from([0xAA_u8, 0xBB, 0xCC]);
        let v_start = QpcTimestamp::from_hns(10_000_000); // t = 1.0s

        // Audio started 1.0s after video, then had a 0.5s discontinuity (e.g. device hot-reload).
        let pkts = vec![
            EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(20_000_000),
                duration_hns: AAC_FRAME_DURATION_HNS,
                data: Arc::clone(&real),
            },
            EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(25_213_333),
                duration_hns: AAC_FRAME_DURATION_HNS,
                data: Arc::clone(&real),
            },
        ];

        let aligned = align_audio_packets_to_video(&pkts, v_start, None, Some(&silent), false);
        // ~46 silent frames for 1.0s lead + 1 real + ~23 silent frames for 0.5s gap + 1 real
        assert!(aligned.len() >= 68 && aligned.len() <= 73);
        assert_eq!(aligned.first().unwrap().data.as_ref(), silent.as_ref());
        assert_eq!(aligned.last().unwrap().data.as_ref(), real.as_ref());
    }

    #[test]
    fn sparse_seven_track_alignment_bridges_over_35s_silence_and_pads_quiet_stems() {
        let silent: Arc<[u8]> = Arc::from([0x21_u8, 0x10, 0x04, 0x60, 0x8C, 0x1C]);
        let real: Arc<[u8]> = Arc::from([0xAA_u8, 0xBB, 0xCC]);
        let v_start = QpcTimestamp::from_hns(0);
        let v_end = QpcTimestamp::from_hns(45 * HNS_PER_SECOND);

        // 1. Quiet stem with 0 active packets produces full 45s of aligned silent frames.
        let quiet = align_audio_packets_to_video(&[], v_start, Some(v_end), Some(&silent), true);
        let expected_45s = ((45 * HNS_PER_SECOND) / AAC_FRAME_DURATION_HNS) as usize;
        assert_eq!(quiet.len(), expected_45s);

        // 2. Sparse stem speaking at t=1s, silent for 36s (> old 30s cap!), speaking at t=37s,
        // then silent for 8s until v_end=45s.
        let pkts = vec![
            EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(HNS_PER_SECOND),
                duration_hns: AAC_FRAME_DURATION_HNS,
                data: Arc::clone(&real),
            },
            EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(37 * HNS_PER_SECOND),
                duration_hns: AAC_FRAME_DURATION_HNS,
                data: Arc::clone(&real),
            },
        ];
        let aligned =
            align_audio_packets_to_video(&pkts, v_start, Some(v_end), Some(&silent), true);
        // Should cover the entire ~45s clip (~2109 frames), NOT truncated at ~30s!
        assert!(
            aligned.len() >= expected_45s - 5 && aligned.len() <= expected_45s + 5,
            "expected ~{expected_45s} frames for 45s clip, got {}",
            aligned.len()
        );
    }

    #[test]
    fn manual_save_policy_preserves_short_to_long_and_never_wipes_pending_auto_clips() {
        let t0 = QpcTimestamp::from_hns(60 * HNS_PER_SECOND);
        let t1 = QpcTimestamp::from_hns(61 * HNS_PER_SECOND);
        let t3 = QpcTimestamp::from_hns(63 * HNS_PER_SECOND);

        // Default (`consume = false`): SHORT -> SHORT within 1s is flagged as duplicate overlap,
        // while SHORT -> LONG immediately is allowed and never wipes the ring!
        let prev_short = ("short".to_string(), t0);
        assert_eq!(
            evaluate_manual_save_policy(false, "short", t1, Some(&prev_short), false, false),
            (true, false)
        );
        assert_eq!(
            evaluate_manual_save_policy(false, "manual", t1, Some(&prev_short), false, false),
            (false, false)
        );
        assert_eq!(
            evaluate_manual_save_policy(false, "short", t3, Some(&prev_short), false, false),
            (false, false)
        );

        // Opt-in (`consume = true`): wipes when no auto-clips pending, NEVER wipes when pending!
        assert_eq!(
            evaluate_manual_save_policy(false, "short", t3, Some(&prev_short), true, false),
            (false, true)
        );
        assert_eq!(
            evaluate_manual_save_policy(false, "short", t3, Some(&prev_short), true, true),
            (false, false)
        );
    }

    #[test]
    fn silence_skip_tracker_and_stem_ring_diet_behave_accurately() {
        let mut tracker = StemSilenceTracker::default();
        let silent_block = [[0.0_f32, 0.0_f32]; 480];
        let loud_block = [[0.25_f32, -0.25_f32]; 480];

        // First 10 ticks (100 ms) allow natural encoder decay tail (`None`).
        for i in 0..10_i64 {
            assert!(
                tracker
                    .observe_10ms(&silent_block, i * STEM_FRAME_HNS)
                    .is_none()
            );
        }
        // Ticks 11..15 bypass `rusty_aac` and emit cached silent frames on 1024-sample cadence.
        let mut total_emitted = 0_usize;
        for i in 10..15_i64 {
            let pts = tracker
                .observe_10ms(&silent_block, i * STEM_FRAME_HNS)
                .expect("silence skip active after 100 ms");
            total_emitted += pts.len();
        }
        assert_eq!(total_emitted, (5 * 480) / 1024);

        // Resuming audio immediately resets skip tracker cleanly.
        assert!(
            tracker
                .observe_10ms(&loud_block, 15 * STEM_FRAME_HNS)
                .is_none()
        );
        assert!(
            tracker
                .observe_10ms(&silent_block, 16 * STEM_FRAME_HNS)
                .is_none()
        );

        // Ring RAM diet: 60s @ 128 kbps stays well below the old 8 MiB floor.
        let mic_kbps = effective_stem_bitrate_kbps(AudioTrackCategory::VoiceChat, 192);
        assert_eq!(mic_kbps, 128);
        assert_eq!(
            effective_stem_bitrate_kbps(AudioTrackCategory::Game, 192),
            192
        );
        let stem_bytes = compute_isolated_stem_ring_max_bytes(60, mic_kbps);
        assert!((1_536 * 1024..2_500 * 1024).contains(&stem_bytes));
    }

    #[test]
    fn silence_skip_resume_never_desyncs_or_emits_backward_pts() {
        let mut tracker = StemSilenceTracker::default();
        let mut encoder: Option<NativeAacEncoder> = None;
        let mut ring = AudioRingBuffer::new(30, 1_536 * 1024);
        let silent_pkt: Arc<[u8]> = Arc::from(vec![0x21_u8; 8]);
        let mut pcm_scratch = Vec::with_capacity(1920);
        let mut aac_scratch = Vec::with_capacity(8);

        let loud_block = [[0.25_f32, -0.25_f32]; 480];
        let silent_block = [[0.0_f32, 0.0_f32]; 480];

        // 0.5 s speech (ticks 0..50) -> 2.0 s silence (ticks 50..250) -> 0.5 s speech (ticks 250..300)
        for tick in 0..300_i64 {
            let pts_hns = tick * STEM_FRAME_HNS;
            let block = if (50..250).contains(&tick) {
                &silent_block
            } else {
                &loud_block
            };
            if let Some(silent_pts_list) = tracker.observe_10ms(block, pts_hns) {
                encoder = None;
                for pts in silent_pts_list {
                    ring.push(EncodedAudioPacket {
                        pts_hns: QpcTimestamp::from_hns(pts),
                        duration_hns: AAC_FRAME_DURATION_HNS,
                        data: Arc::clone(&silent_pkt),
                    });
                }
                continue;
            }
            let enc = encoder.get_or_insert_with(|| {
                NativeAacEncoder::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, 128).unwrap()
            });
            f32_stereo_to_i16_le_pcm(block, &mut pcm_scratch);
            aac_scratch.clear();
            enc.encode_pcm(
                &pcm_scratch,
                QpcTimestamp::from_hns(pts_hns),
                STEM_FRAME_HNS,
                &mut aac_scratch,
            )
            .unwrap();
            for pkt in aac_scratch.drain(..) {
                ring.push(pkt);
            }
        }

        let raw = ring.snapshot_range(
            QpcTimestamp::from_hns(0),
            QpcTimestamp::from_hns(3 * HNS_PER_SECOND),
        );
        assert!(raw.len() > 100);
        for w in raw.windows(2) {
            assert!(
                w[1].pts_hns >= w[0].pts_hns,
                "PTS went backwards: {:?} -> {:?}",
                w[0].pts_hns,
                w[1].pts_hns
            );
        }

        let aligned = align_audio_packets_to_video(
            &raw,
            QpcTimestamp::from_hns(0),
            Some(QpcTimestamp::from_hns(3 * HNS_PER_SECOND)),
            Some(&silent_pkt),
            false,
        );
        // Exact 3.0 s clip = ~140-142 AAC frames (never inflated by a 2 s duplicate silence jump!).
        assert!(
            (136..=146).contains(&aligned.len()),
            "expected ~141 frames for 3.0 s clip, got {}",
            aligned.len()
        );
    }

    #[test]
    fn main_track_i16_silence_skip_drops_encoder_and_resumes_cleanly() {
        let mut tracker = StemSilenceTracker::default();
        let mut encoder: Option<NativeAacEncoder> = None;
        let silent_pkt: Arc<[u8]> = Arc::from(vec![0x21_u8; 8]);
        let mut scratch = Vec::with_capacity(8);
        let mut err_logged = false;

        let silent_pcm = vec![0_u8; 480 * 4];
        let mut loud_pcm = Vec::with_capacity(480 * 4);
        for _ in 0..480 {
            loud_pcm.extend_from_slice(&8000_i16.to_le_bytes());
            loud_pcm.extend_from_slice(&(-8000_i16).to_le_bytes());
        }

        let mut all_pkts = Vec::new();
        for tick in 0..120_i64 {
            let pts = QpcTimestamp::from_hns(tick * STEM_FRAME_HNS);
            let pcm = if (20..90).contains(&tick) {
                &silent_pcm
            } else {
                &loud_pcm
            };
            if encode_i16_with_silence_skip(
                &mut encoder,
                &mut tracker,
                Some(&silent_pkt),
                192,
                pcm,
                pts,
                STEM_FRAME_HNS,
                &mut scratch,
                &mut err_logged,
            ) {
                all_pkts.append(&mut scratch);
            }
            if tick == 45 {
                assert!(
                    encoder.is_none(),
                    "main-track AAC encoder should drop after >100 ms silence"
                );
            }
            if tick == 100 {
                assert!(
                    encoder.is_some(),
                    "main-track AAC encoder should lazily resume when audio returns"
                );
            }
        }
        assert!(all_pkts.len() >= 45);
        for w in all_pkts.windows(2) {
            assert!(w[1].pts_hns >= w[0].pts_hns);
        }
    }

    #[test]
    fn auto_game_candidate_filters_desktop_shells_and_non_game_apps() {
        let mut policy = CategoryPolicy::default();
        assert!(is_auto_game_candidate_allowed(&policy, "eldenring.exe"));
        assert!(is_auto_game_candidate_allowed(&policy, "minecraft.exe"));
        assert!(!is_auto_game_candidate_allowed(&policy, "explorer.exe"));
        assert!(!is_auto_game_candidate_allowed(&policy, "chrome.exe"));
        assert!(!is_auto_game_candidate_allowed(&policy, "discord.exe"));
        assert!(!is_auto_game_candidate_allowed(&policy, "spotify.exe"));
        assert!(!is_auto_game_candidate_allowed(&policy, "wisp.exe"));
        policy.set_override("mycustomapp.exe", AudioTrackCategory::Music);
        assert!(!is_auto_game_candidate_allowed(&policy, "mycustomapp.exe"));
    }

    #[test]
    fn build_clip_filename_produces_unique_names_within_one_second() {
        use std::collections::HashSet;

        let mut seen = HashSet::new();
        for _ in 0..32 {
            let (name, human) = build_clip_filename("rec");
            assert!(name.starts_with("wisp_"), "unexpected prefix: {name}");
            assert!(name.ends_with("_rec.mp4"), "unexpected suffix: {name}");
            assert_eq!(human.len(), 19, "unexpected human timestamp: {human}");
            assert!(
                seen.insert(name.clone()),
                "duplicate filename generated within one second: {name}"
            );
        }
        assert_eq!(seen.len(), 32);
    }

    #[test]
    fn seven_track_bundle_contains_desktop_all_canonical_order_and_uncategorized_disclosure_e2e() {
        use replay_core::{AvcCodecConfig, ClipRemixRequest, RemixTrackGain, VideoCodecConfig};
        use sha2::{Digest, Sha256};

        let mut enc = NativeAacEncoder::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, 192).unwrap();
        let acfg = enc.codec_config();
        let silent_pcm = vec![0_u8; 1024 * 4];
        let mut silent_pkts = Vec::new();
        for i in 0..4_i64 {
            enc.encode_pcm(
                &silent_pcm,
                QpcTimestamp::from_hns(i * AAC_FRAME_DURATION_HNS),
                AAC_FRAME_DURATION_HNS,
                &mut silent_pkts,
            )
            .unwrap();
        }
        enc.finish(&mut silent_pkts).unwrap();
        let silent_aac = Arc::clone(&silent_pkts.last().unwrap().data);

        let make_tone_pkts = |freq_hz: f32, dur_secs: usize| -> Vec<EncodedAudioPacket> {
            let mut e = NativeAacEncoder::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, 192).unwrap();
            let mut out = Vec::new();
            let total_frames = dur_secs * AUDIO_SAMPLE_RATE as usize;
            let mut pcm = Vec::with_capacity(1024 * 4);
            let mut pos = 0_usize;
            let mut pkt_idx = 0_usize;
            while pos < total_frames {
                let n = 1024.min(total_frames - pos);
                pcm.clear();
                for k in 0..n {
                    let t = (pos + k) as f32 / AUDIO_SAMPLE_RATE as f32;
                    let s = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * 0.25;
                    let sample = (s * 32767.0) as i16;
                    pcm.extend_from_slice(&sample.to_le_bytes());
                    pcm.extend_from_slice(&sample.to_le_bytes());
                }
                let pts = QpcTimestamp::from_hns(aac_frame_offset_hns(pkt_idx));
                e.encode_pcm(&pcm, pts, AAC_FRAME_DURATION_HNS, &mut out)
                    .unwrap();
                pos += n;
                pkt_idx += 1;
            }
            e.finish(&mut out).unwrap();
            out
        };

        let v_start = QpcTimestamp::from_hns(0);
        let v_end = QpcTimestamp::from_hns(2 * HNS_PER_SECOND);
        let mut raw_by_cat = BTreeMap::new();
        raw_by_cat.insert(AudioTrackCategory::MasterMix, make_tone_pkts(440.0, 2));
        raw_by_cat.insert(AudioTrackCategory::DesktopAll, make_tone_pkts(520.0, 2));
        raw_by_cat.insert(AudioTrackCategory::Game, make_tone_pkts(660.0, 2));
        raw_by_cat.insert(AudioTrackCategory::VoiceChat, make_tone_pkts(880.0, 2));
        raw_by_cat.insert(AudioTrackCategory::Browsers, make_tone_pkts(1040.0, 2));
        raw_by_cat.insert(AudioTrackCategory::Music, make_tone_pkts(1320.0, 2));
        raw_by_cat.insert(AudioTrackCategory::Microphone, make_tone_pkts(300.0, 2));

        // Simulate `SevenTrackPerAppGuard`'s manifest (coordinator runs with DesktopAllMode::Disabled
        // while `wasapi-mixer` populates `desktop_audio_ring`, and coordinator flags uncategorized apps).
        let mut base_manifest = CaptureManifest {
            uncategorized_in_desktop: true,
            uncategorized_processes: vec!["unknown_notifier.exe".into()],
            ..CaptureManifest::default()
        };
        base_manifest.categories.insert(
            AudioTrackCategory::Game,
            CategoryManifestEntry {
                category: AudioTrackCategory::Game,
                root_pids: vec![1234],
                processes: vec![replay_core::ProcessIdentity {
                    pid: 1234,
                    creation_time_100ns: 100,
                    exe_name: "valorant-win64-shipping.exe".into(),
                    exe_path: None,
                    parent_pid: None,
                }],
                confidence: SourceConfidence::IsolatedVerified,
                active_intervals: Vec::new(),
            },
        );

        let (tracks, manifest, _) = assemble_seven_track_clip_bundle_with_stats(
            &acfg,
            &raw_by_cat,
            base_manifest,
            v_start,
            v_end,
            Some(&silent_aac),
            true,
            true,
        );

        // 1. Exact 7 tracks in canonical Phase 3 order including `DesktopAll`.
        let labels: Vec<&str> = tracks.iter().map(|(l, _, _)| l.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "MasterMix",
                "DesktopAll",
                "Game",
                "VoiceChat",
                "Browsers",
                "Music",
                "Microphone"
            ]
        );
        // 2. Manifest contains all 7 categories AND preserves uncategorized disclosure.
        for cat in AudioTrackCategory::ALL {
            assert!(
                manifest.categories.contains_key(&cat),
                "manifest missing category {cat:?}"
            );
        }
        assert!(manifest.uncategorized_in_desktop);
        assert_eq!(
            manifest.uncategorized_processes,
            vec!["unknown_notifier.exe"]
        );

        // 3. Mux real 7-track MP4 + `.audio.json` sidecar and verify probe + selective remix gate.
        let tmp = std::env::temp_dir().join(format!("wisp_7track_e2e_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let clip_path = tmp.join("test_7track.mp4");
        let vcfg = VideoCodecConfig::Avc(AvcCodecConfig {
            width: 320,
            height: 180,
            fps: 30,
            sps: vec![0x67, 0x42, 0x00, 0x1E, 0x95, 0xA8, 0x28, 0x28],
            pps: vec![0x68, 0xCE, 0x3C, 0x80],
        });
        let v_pkts: Vec<EncodedVideoPacket> = (0..60_i64)
            .map(|i| {
                let pts = QpcTimestamp::from_hns((i * HNS_PER_SECOND) / 30);
                EncodedVideoPacket {
                    pts_hns: pts,
                    dts_hns: pts,
                    duration_hns: HNS_PER_SECOND / 30,
                    is_keyframe: i == 0 || i == 30,
                    data: Arc::from([0x00_u8, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]),
                }
            })
            .collect();
        let audio_inputs: Vec<NamedAudioTrackInput<'_>> = tracks
            .iter()
            .map(|(l, c, p)| NamedAudioTrackInput {
                label: l.as_str(),
                config: c,
                packets: p.as_slice(),
            })
            .collect();
        write_video_av_mp4_tracks_file(&clip_path, &vcfg, &v_pkts, &audio_inputs).unwrap();
        write_bytes_atomic(
            &audio_manifest_sidecar_path(&clip_path),
            "tmp",
            serde_json::to_string_pretty(&manifest).unwrap().as_bytes(),
        )
        .unwrap();

        let orig_sha = Sha256::digest(fs::read(&clip_path).unwrap());
        let probe = crate::clip_remix::probe_clip_audio(&clip_path).unwrap();
        let probed_labels: Vec<&str> = probe.tracks.iter().map(|t| t.label.as_str()).collect();
        assert_eq!(probed_labels, labels);
        assert!(probe.uncategorized_in_desktop);
        assert_eq!(probe.uncategorized_processes, vec!["unknown_notifier.exe"]);

        let muted_voice = RemixTrackGain {
            gain_pct: 0,
            muted: true,
            ..RemixTrackGain::unity("VoiceChat")
        };
        // Without acknowledging uncategorized loss, selective remix MUST be blocked.
        let remix_out = tmp.join("test_7track_remix.mp4");
        let blocked = crate::clip_remix::export_remixed_clip(&ClipRemixRequest {
            input_path: clip_path.clone(),
            output_path: remix_out.clone(),
            tracks: vec![
                RemixTrackGain::unity("Game"),
                muted_voice.clone(),
                RemixTrackGain::unity("Microphone"),
            ],
            bitrate_kbps: 192,
            uncategorized_loss_acknowledged: false,
            master: Default::default(),
            range_secs: None,
        });
        assert!(
            blocked.is_err(),
            "selective remix without disclosure ack must fail"
        );

        // With disclosure acknowledged, selective remix succeeds and preserves original byte-for-byte.
        let summary = crate::clip_remix::export_remixed_clip(&ClipRemixRequest {
            input_path: clip_path.clone(),
            output_path: remix_out.clone(),
            tracks: vec![
                RemixTrackGain::unity("Game"),
                muted_voice,
                RemixTrackGain::unity("Microphone"),
            ],
            bitrate_kbps: 192,
            uncategorized_loss_acknowledged: true,
            master: Default::default(),
            range_secs: None,
        })
        .expect("acknowledged selective remix succeeds");
        assert_eq!(summary.audio_tracks_written, 1);
        assert_eq!(summary.mixed_sources, vec!["Game", "Microphone"]);
        assert_eq!(Sha256::digest(fs::read(&clip_path).unwrap()), orig_sha);

        let remix_probe = crate::clip_remix::probe_clip_audio(&remix_out).unwrap();
        assert_eq!(remix_probe.tracks.len(), 1);
        assert_eq!(remix_probe.tracks[0].label, "Remix");

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn per_app_lifecycle_late_start_long_silence_device_swap_and_pid_restart_stay_within_15ms() {
        let silent: Arc<[u8]> = Arc::from([0x21_u8, 0x10, 0x04, 0x60, 0x8C, 0x1C]);
        let marker_late: Arc<[u8]> = Arc::from([0xAA_u8, 0x01]);
        let marker_after_35s: Arc<[u8]> = Arc::from([0xBB_u8, 0x02]);
        let marker_after_swap: Arc<[u8]> = Arc::from([0xCC_u8, 0x03]);
        let marker_after_restart: Arc<[u8]> = Arc::from([0xDD_u8, 0x04]);

        let v_start = QpcTimestamp::from_hns(0);
        let v_end = QpcTimestamp::from_hns(50 * HNS_PER_SECOND);

        // Simulate realistic isolated stem packet arrival across:
        // 1. Late start at t = 5.000 s (+30 ms offset from exact frame grid)
        // 2. >30 s silence gap (35.015 s silent pause -> resumes at t = 40.045 s)
        // 3. Device swap gap (185 ms gap -> resumes at t = 40.251 s)
        // 4. PID restart gap (1.230 s gap -> resumes at t = 41.502 s)
        let events: Vec<(i64, Arc<[u8]>)> = vec![
            (5 * HNS_PER_SECOND + 300_000, Arc::clone(&marker_late)),
            (40 * HNS_PER_SECOND + 450_000, Arc::clone(&marker_after_35s)),
            (
                40 * HNS_PER_SECOND + 2_510_000,
                Arc::clone(&marker_after_swap),
            ),
            (
                41 * HNS_PER_SECOND + 5_020_000,
                Arc::clone(&marker_after_restart),
            ),
        ];

        let raw: Vec<EncodedAudioPacket> = events
            .iter()
            .map(|(pts, data)| EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(*pts),
                duration_hns: AAC_FRAME_DURATION_HNS,
                data: Arc::clone(data),
            })
            .collect();

        let aligned = align_audio_packets_to_video(&raw, v_start, Some(v_end), Some(&silent), true);

        // 1. Total aligned stream duration must cover full 50.0 s with NO >30 s silence truncation.
        let total_dur_ms = (aligned.len() as f64) * 1024.0 / (AUDIO_SAMPLE_RATE as f64) * 1000.0;
        assert!(
            (total_dur_ms - 50_000.0).abs() <= 15.0,
            "aligned duration {total_dur_ms:.2} ms drifted > 15 ms from 50000 ms"
        );

        // 2. Every single event marker must land within <= 15 ms of its true QPC timestamp on
        // the MP4 decoded AAC sample timeline (`idx * 1024 / 48_000`).
        for (expected_pts_hns, marker) in &events {
            let idx = aligned
                .iter()
                .position(|p| p.data.as_ref() == marker.as_ref())
                .expect("event marker must be preserved in aligned stream");
            let actual_ms = (idx as f64) * 1024.0 / (AUDIO_SAMPLE_RATE as f64) * 1000.0;
            let expected_ms = (*expected_pts_hns as f64) / 10_000.0;
            let err_ms = (actual_ms - expected_ms).abs();
            assert!(
                err_ms <= 15.0,
                "marker sync error {err_ms:.2} ms exceeded 15 ms budget (actual={actual_ms:.2} ms, expected={expected_ms:.2} ms)"
            );
        }
    }

    #[test]
    fn engine_remote_action_queue_is_bounded_and_returns_backpressure_without_blocking() {
        let (tx, _rx) = mpsc::sync_channel::<EngineCommand>(2);
        let q_sat = AtomicU64::new(0);
        let r_bp = AtomicU64::new(0);
        enqueue_remote_engine_command(&tx, EngineCommand::ReloadVst3, &q_sat, &r_bp).unwrap();
        enqueue_remote_engine_command(&tx, EngineCommand::ReloadVst3, &q_sat, &r_bp).unwrap();
        let err = enqueue_remote_engine_command(&tx, EngineCommand::ReloadVst3, &q_sat, &r_bp)
            .expect_err("saturated bounded engine queue must reject non-blockingly");
        assert!(err.contains("engine command queue busy"));
        assert_eq!(q_sat.load(Ordering::Relaxed), 1);
        assert_eq!(r_bp.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn saturated_engine_queue_never_blocks_ui_send_and_shutdown_exits_promptly() {
        let tmp = std::env::temp_dir().join(format!("wisp_sat_shutdown_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let cfg = AppConfig {
            auto_start_replay: false,
            clips_dir: tmp.join("clips"),
            ..AppConfig::default()
        };
        let engine = ReplayEngine::spawn(tmp.join("config.toml"), cfg, None, None, None, None);
        let handle = engine.handle();

        // Flood more than `ENGINE_COMMAND_QUEUE_CAP` commands via `handle.send`; every call must
        // return promptly (never block indefinitely).
        let t_flood = Instant::now();
        for _ in 0..(ENGINE_COMMAND_QUEUE_CAP + 64) {
            let _ = handle.send(EngineCommand::ReloadVst3);
        }
        assert!(
            t_flood.elapsed() < Duration::from_secs(1),
            "flooding EngineHandle::send must stay non-blocking"
        );

        // Out-of-band shutdown must preempt any queued commands and join cleanly well under 2 s.
        let t_shutdown = Instant::now();
        engine.shutdown();
        assert!(
            t_shutdown.elapsed() < Duration::from_secs(2),
            "engine.shutdown() stalled behind saturated command queue ({:?})",
            t_shutdown.elapsed()
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn missing_window_target_enters_waiting_state_with_accurate_clip_toast_and_clean_stop() {
        let tmp = std::env::temp_dir().join(format!("wisp_waiting_target_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let toasts: Arc<Mutex<Vec<ToastMessage>>> = Arc::new(Mutex::new(Vec::new()));
        let toasts_sink = Arc::clone(&toasts);
        let on_toast: ToastEmitFn = Arc::new(move |msg| {
            toasts_sink.lock().unwrap().push(msg);
        });

        let cfg = AppConfig {
            auto_start_replay: true,
            target: CaptureTarget::WindowApp {
                exe_name: "definitely_nonexistent_wisp_test_app.exe".into(),
                title_hint: "Wisp Ghost Window".into(),
            },
            clips_dir: tmp.join("clips"),
            ..AppConfig::default()
        };
        let engine = ReplayEngine::spawn(
            tmp.join("config.toml"),
            cfg,
            None,
            Some(on_toast),
            None,
            None,
        );
        let handle = engine.handle();

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let st = handle.status();
            if st.state == EngineState::WaitingForTarget("Wisp Ghost Window".into()) {
                assert!(st.replay_buffering);
                assert_eq!(st.last_error, None);
                assert_eq!(st.buffered_secs, 0.0);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "expected WaitingForTarget state, got {:?}",
                st.state
            );
            thread::sleep(Duration::from_millis(20));
        }

        // Pressing Clip while waiting must explain why instead of claiming Instant Replay is OFF.
        dispatch_manual_save(&handle);
        let toast_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let got = toasts.lock().unwrap().clone();
            if let Some(msg) = got.iter().find(|m| m.badge == "WINDOW NOT OPEN") {
                assert!(msg.title.contains("Wisp Ghost Window"));
                break;
            }
            assert!(
                Instant::now() < toast_deadline,
                "expected WINDOW NOT OPEN toast, got {:?}",
                got
            );
            thread::sleep(Duration::from_millis(20));
        }

        // Attempting continuous recording while the target window is closed must emit only
        // WINDOW NOT OPEN (never a contradictory "Recording started" toast) and stay idle.
        toasts.lock().unwrap().clear();
        handle.send(EngineCommand::StartRecording).unwrap();
        let rec_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let got = toasts.lock().unwrap().clone();
            if let Some(msg) = got.iter().find(|m| m.badge == "WINDOW NOT OPEN") {
                assert!(msg.title.contains("Cannot record"));
                assert!(
                    !got.iter().any(|m| m.badge.contains("REC")),
                    "must not emit contradictory Recording started toast: {got:?}"
                );
                let st = handle.status();
                assert!(!st.is_recording);
                assert_eq!(
                    st.state,
                    EngineState::WaitingForTarget("Wisp Ghost Window".into())
                );
                break;
            }
            assert!(
                Instant::now() < rec_deadline,
                "expected WINDOW NOT OPEN toast on StartRecording, got {:?}",
                got
            );
            thread::sleep(Duration::from_millis(20));
        }

        // Stopping replay while waiting transitions cleanly to Stopped.
        handle.send(EngineCommand::StopReplay).unwrap();
        let stop_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let st = handle.status();
            if st.state == EngineState::Stopped && !st.replay_buffering {
                break;
            }
            assert!(
                Instant::now() < stop_deadline,
                "expected Stopped after StopReplay, got {:?}",
                st.state
            );
            thread::sleep(Duration::from_millis(20));
        }

        engine.shutdown();
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn stem_silence_tracker_silent_flag_fast_path_matches_scan_and_resumes() {
        let mut fast_tracker = StemSilenceTracker::default();
        let mut scan_tracker = StemSilenceTracker::default();
        let mut scratch = Vec::with_capacity(4);
        let silent_slice = [[0.0_f32, 0.0_f32]; 480];

        for tick in 0..40_i64 {
            let pts = tick * STEM_FRAME_HNS;
            let frame = StemFrame::silent(
                AudioTrackCategory::VoiceChat,
                pts,
                STEM_FRAME_HNS,
                StemFrameFlags::SILENT,
            );
            let fast_skipped = fast_tracker.observe_stem_frame(&frame, &mut scratch);
            let scan_opt = scan_tracker.observe_10ms(&silent_slice, pts);
            assert_eq!(fast_skipped, scan_opt.is_some(), "mismatch at tick {tick}");
            if let Some(expected_pts) = scan_opt {
                assert_eq!(scratch, expected_pts, "PTS mismatch at tick {tick}");
            }
        }

        // Active frame immediately exits silence-skip mode cleanly.
        let loud_frame = StemFrame {
            category: AudioTrackCategory::VoiceChat,
            pts_qpc_hns: 40 * STEM_FRAME_HNS,
            duration_hns: STEM_FRAME_HNS,
            pcm_48k_stereo_f32: std::borrow::Cow::Owned(vec![[0.2, -0.2]; 480]),
            flags: StemFrameFlags::NONE,
        };
        assert!(!fast_tracker.observe_stem_frame(&loud_frame, &mut scratch));
        assert!(scratch.is_empty());
    }

    #[test]
    fn resolve_pending_flush_audio_off_engine_matches_seven_track_bundle_and_telemetry() {
        let acfg = AudioCodecConfig {
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: AUDIO_CHANNELS,
            bitrate_bps: 192_000,
            audio_specific_config: vec![0x11, 0x90],
        };
        let silent_aac: Arc<[u8]> = Arc::from(vec![0x21_u8; 8]);
        let v_start = QpcTimestamp::from_hns(10 * HNS_PER_SECOND);
        let v_end = QpcTimestamp::from_hns(12 * HNS_PER_SECOND);

        // Leave a 1 s gap in Game packets so alignment padding + recovery telemetry are non-zero.
        let mut raw_by_category = BTreeMap::new();
        raw_by_category.insert(
            AudioTrackCategory::Game,
            vec![
                EncodedAudioPacket {
                    pts_hns: v_start,
                    duration_hns: AAC_FRAME_DURATION_HNS,
                    data: Arc::from(vec![0xAA; 16]),
                },
                EncodedAudioPacket {
                    pts_hns: QpcTimestamp::from_hns(v_start.as_hns() + HNS_PER_SECOND),
                    duration_hns: AAC_FRAME_DURATION_HNS,
                    data: Arc::from(vec![0xBB; 16]),
                },
            ],
        );

        let status = Arc::new(Mutex::new(EngineStatus::default()));
        let (tracks, manifest_opt) = resolve_pending_flush_audio(
            PendingFlushAudio::SevenTrack {
                acfg: acfg.clone(),
                raw_by_category: raw_by_category.clone(),
                base_manifest: Box::new(CaptureManifest::default()),
                silent_aac_frame: Some(Arc::clone(&silent_aac)),
                desktop_captured: true,
                mic_captured: false,
            },
            v_start,
            v_end,
            &status,
        );
        let (expected_tracks, expected_manifest, expected_stats) =
            assemble_seven_track_clip_bundle_with_stats(
                &acfg,
                &raw_by_category,
                CaptureManifest::default(),
                v_start,
                v_end,
                Some(&silent_aac),
                true,
                false,
            );

        assert_eq!(tracks.len(), expected_tracks.len());
        for ((l1, _, p1), (l2, _, p2)) in tracks.iter().zip(expected_tracks.iter()) {
            assert_eq!(l1, l2);
            assert_eq!(p1.len(), p2.len());
        }
        assert_eq!(manifest_opt.unwrap(), expected_manifest);
        let st = status.lock().unwrap();
        assert_eq!(
            st.runtime_telemetry.aac_alignment_pad_frames,
            expected_stats.pad_frames
        );
        assert_eq!(
            st.runtime_telemetry.aac_alignment_recovery_events,
            expected_stats.recovery_events
        );
        drop(st);

        let (empty_tracks, empty_manifest) =
            resolve_pending_flush_audio(PendingFlushAudio::None, v_start, v_end, &status);
        assert!(empty_tracks.is_empty());
        assert!(empty_manifest.is_none());
    }
}
