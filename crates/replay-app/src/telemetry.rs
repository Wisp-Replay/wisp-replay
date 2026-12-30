//! First-party tiered desktop telemetry & diagnostics client (`Off` / `Minimal` / `Full`).
//!
//! Uses native WinHTTP (`Win32_Networking_WinHttp`), `flate2` gzip compression, `BCryptGenRandom`,
//! and `sha2` — zero extra crate dependencies and zero in-game overhead.
//!
//! # Privacy & Resource Invariants
//! - **Bounded footprint:** Fixed-cap in-memory queue (`64` events max, drops oldest on overflow),
//!   atomic counters for clip/trim/Discord actions, and flushing strictly on a low-priority
//!   background thread on startup, periodic idle intervals, or clean shutdown (never interrupting
//!   active continuous recording).
//! - **Separate install ID:** Random UUIDv4 persisted strictly in `%LOCALAPPDATA%\Wisp\telemetry.id`
//!   (never touching `device.id`, `auth.dpapi` contents, or any third-party app auth files). Sent
//!   exclusively as a lowercase SHA-256 hex digest.
//! - **Immediate Off semantics:** Switching to `Off` (or locking off via `DO_NOT_TRACK=1`,
//!   `WISP_TELEMETRY_ENABLED=false`, `WISP_TELEMETRY=off`, or CI env vars) immediately drops all
//!   queued events, deletes `telemetry.id`, clears preview state, and sends zero traffic — not even
//!   an opt-out ping.
//! - **Payload transparency:** Keeps the exact pretty-printed JSON of the latest sent batch (or a
//!   live preview payload) in [`TelemetryStatusSnapshot::last_payload_json`] for *Settings -> App*.

use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use replay_core::{
    APP_VERSION, AppConfig, AudioTrackMode, DEFAULT_WISP_API_URL, EngineHandle, InstallKind,
    TELEMETRY_MAX_EVENTS_PER_BATCH, TelemetryAppContextV1, TelemetryBatchV1, TelemetryCodec,
    TelemetryEventKind, TelemetryEventV1, TelemetryFullDiagnosticsV1, TelemetryInstallKind,
    TelemetryLevel, TelemetryOsBucket, TelemetrySessionPayloadV1, TelemetryStatusSnapshot,
    TelemetryTrack, TelemetryUpdateOutcome, TelemetryUpdatePayloadV1, bucket_recording_secs,
    bucket_uptime_secs, classify_display_res_bucket, classify_encoder_backend, classify_gpu_vendor,
    classify_os_bucket, current_cpu_arch, is_valid_error_code, is_valid_source_site,
    resolve_effective_telemetry_level, sanitize_gpu_model_bucket,
};
use sha2::{Digest, Sha256};
use tracing::{debug, warn};
use windows::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_FLAG_SECURE,
    WINHTTP_OPEN_REQUEST_FLAGS, WINHTTP_OPTION_REDIRECT_POLICY,
    WINHTTP_OPTION_REDIRECT_POLICY_NEVER, WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    WinHttpCloseHandle, WinHttpConnect, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryHeaders,
    WinHttpReceiveResponse, WinHttpSendRequest, WinHttpSetOption, WinHttpSetTimeouts,
};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows_core::PCWSTR;
use wisp_ipc::{PROTOCOL_VERSION, discover_extensions};

use crate::companion_ipc::default_extensions_dir;
use crate::diagnostics::query_windows_os_info;
use crate::updater::detect_install_kind;
use crate::win32_util::to_wide_z;

const STARTUP_FLUSH_DELAY: Duration = Duration::from_secs(20);
const PERIODIC_FLUSH_INTERVAL: Duration = Duration::from_secs(30 * 60);
const SHUTDOWN_JOIN_DEADLINE: Duration = Duration::from_millis(2500);
const TELEMETRY_ID_FILENAME: &str = "telemetry.id";
const AUTH_DPAPI_FILENAME: &str = "auth.dpapi";

struct WinHttpGuard(*mut std::ffi::c_void);

impl Drop for WinHttpGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: Handle created by WinHttpOpen / WinHttpConnect / WinHttpOpenRequest.
            unsafe {
                let _ = WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn random_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    // SAFETY: Standard Win32 CNG system CSPRNG filling a 16-byte stack buffer.
    let status = unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.is_err() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u128, |d| d.as_nanos());
        bytes = nanos.to_le_bytes();
    }
    // RFC 4122 v4 version + variant bits.
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn default_wisp_local_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Wisp")
}

fn resolve_os_bucket_once() -> TelemetryOsBucket {
    let info = query_windows_os_info();
    classify_os_bucket(info.major, info.build, &info.display_version)
}

struct TelemetryInner {
    saved_level: TelemetryLevel,
    effective_level: TelemetryLevel,
    lock_reason: Option<String>,
    api_base_url: String,
    queue: VecDeque<TelemetryEventV1>,
    events_sent: u64,
    last_sent_at_unix: Option<u64>,
    last_payload_json: Option<String>,
    last_error: Option<String>,
    install_hash: Option<String>,
    stop: bool,
    flush_requested: bool,
    last_flush_at: Instant,
    session_started_at: Instant,
    last_summary_at: Instant,
    recording_accum_secs: u64,
    last_recording_tick: Option<Instant>,
    prev_dropped_frames: u64,
    prev_capture_arrived_frames: u64,
    prev_capture_dropped_frames: u64,
    prev_clips_saved_session: u64,
}

type EnvLookupFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Thread-safe first-party telemetry & diagnostics manager owned by the resident `wisp.exe` daemon.
pub struct TelemetryManager {
    handle: EngineHandle,
    storage_dir: PathBuf,
    install_kind: InstallKind,
    os_bucket: TelemetryOsBucket,
    startup_delay: Duration,
    flush_interval: Duration,
    allow_loopback_http: bool,
    env_override: Option<EnvLookupFn>,
    clips_saved: AtomicU32,
    clips_trimmed: AtomicU32,
    discord_copies: AtomicU32,
    telemetry_enabled: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    stop_flag: AtomicBool,
    state: Arc<(Mutex<TelemetryInner>, Condvar)>,
    worker_done: Arc<(Mutex<bool>, Condvar)>,
    worker_join: Mutex<Option<JoinHandle<()>>>,
}

impl TelemetryManager {
    /// Spawn the resident background telemetry manager with production defaults.
    pub fn spawn(handle: EngineHandle, initial_cfg: &AppConfig) -> Arc<Self> {
        Self::spawn_with_options(
            handle,
            initial_cfg,
            default_wisp_local_dir(),
            detect_install_kind(),
            resolve_os_bucket_once(),
            STARTUP_FLUSH_DELAY,
            PERIODIC_FLUSH_INTERVAL,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_options(
        handle: EngineHandle,
        initial_cfg: &AppConfig,
        storage_dir: PathBuf,
        install_kind: InstallKind,
        os_bucket: TelemetryOsBucket,
        startup_delay: Duration,
        flush_interval: Duration,
        env_override: Option<EnvLookupFn>,
    ) -> Arc<Self> {
        let api_base_url = resolve_api_base_url(initial_cfg);
        let allow_loopback_http = is_loopback_http_url(&api_base_url);
        let resolved = resolve_level(initial_cfg.telemetry_level, env_override.as_ref());
        let install_hash = if resolved.effective == TelemetryLevel::Off {
            let _ = fs::remove_file(storage_dir.join(TELEMETRY_ID_FILENAME));
            None
        } else {
            load_or_create_install_hash(&storage_dir)
        };

        let now = Instant::now();
        let inner = TelemetryInner {
            saved_level: resolved.saved,
            effective_level: resolved.effective,
            lock_reason: resolved.lock_reason,
            api_base_url,
            queue: VecDeque::with_capacity(16),
            events_sent: 0,
            last_sent_at_unix: None,
            last_payload_json: None,
            last_error: None,
            install_hash,
            stop: false,
            flush_requested: false,
            last_flush_at: now,
            session_started_at: now,
            last_summary_at: now,
            recording_accum_secs: 0,
            last_recording_tick: None,
            prev_dropped_frames: 0,
            prev_capture_arrived_frames: 0,
            prev_capture_dropped_frames: 0,
            prev_clips_saved_session: 0,
        };

        let is_enabled = resolved.effective != TelemetryLevel::Off;
        let mgr = Arc::new(Self {
            handle,
            storage_dir,
            install_kind,
            os_bucket,
            startup_delay,
            flush_interval,
            allow_loopback_http,
            env_override,
            clips_saved: AtomicU32::new(0),
            clips_trimmed: AtomicU32::new(0),
            discord_copies: AtomicU32::new(0),
            telemetry_enabled: Arc::new(AtomicBool::new(is_enabled)),
            generation: Arc::new(AtomicU64::new(1)),
            stop_flag: AtomicBool::new(false),
            state: Arc::new((Mutex::new(inner), Condvar::new())),
            worker_done: Arc::new((Mutex::new(false), Condvar::new())),
            worker_join: Mutex::new(None),
        });

        mgr.enqueue_event(TelemetryEventV1 {
            event_id: random_uuid_v4(),
            kind: TelemetryEventKind::AppStart,
            occurred_at_unix_ms: unix_now_ms(),
            session: None,
            update: None,
            full: None,
        });
        mgr.refresh_preview_and_publish(initial_cfg);

        let bg = Arc::clone(&mgr);
        match thread::Builder::new()
            .name("wisp-telemetry".into())
            .spawn(move || {
                bg.worker_loop();
                let (done_lock, done_cv) = &*bg.worker_done;
                *done_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                done_cv.notify_all();
            }) {
            Ok(jh) => {
                *mgr.worker_join
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(jh);
            }
            Err(err) => {
                let (done_lock, done_cv) = &*mgr.worker_done;
                *done_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
                done_cv.notify_all();
                warn!(error = %err, "failed spawning telemetry background thread");
            }
        }

        mgr
    }

    /// Synchronize telemetry level & API URL changes from `AppConfig`.
    /// Switching to `Off` immediately clears queued events, removes `telemetry.id`, and stops sending.
    pub fn sync_config(&self, cfg: &AppConfig) {
        let resolved = resolve_level(cfg.telemetry_level, self.env_override.as_ref());
        let api_base_url = resolve_api_base_url(cfg);

        {
            let (lock, cvar) = &*self.state;
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let prev_effective = st.effective_level;
            st.saved_level = resolved.saved;
            st.effective_level = resolved.effective;
            st.lock_reason = resolved.lock_reason;
            st.api_base_url = api_base_url;

            if resolved.effective == TelemetryLevel::Off {
                self.telemetry_enabled.store(false, Ordering::SeqCst);
                self.generation.fetch_add(1, Ordering::SeqCst);
                st.queue.clear();
                st.install_hash = None;
                st.last_payload_json = None;
                st.last_error = None;
                st.flush_requested = false;
                let _ = fs::remove_file(self.storage_dir.join(TELEMETRY_ID_FILENAME));
            } else {
                if prev_effective != resolved.effective {
                    self.generation.fetch_add(1, Ordering::SeqCst);
                    st.last_payload_json = None;
                }
                self.telemetry_enabled.store(true, Ordering::SeqCst);
                if st.install_hash.is_none() {
                    st.install_hash = load_or_create_install_hash(&self.storage_dir);
                }
            }
            cvar.notify_all();
        }

        self.refresh_preview_and_publish(cfg);
    }

    pub fn record_clip_saved(&self) {
        self.clips_saved.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_clip_trimmed(&self) {
        self.clips_trimmed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_discord_copy(&self) {
        self.discord_copies.fetch_add(1, Ordering::Relaxed);
    }

    /// Record an in-place updater outcome (`succeeded`, `rolled_back`, or `failed`).
    pub fn record_update_result(
        &self,
        outcome: TelemetryUpdateOutcome,
        from_version: impl Into<String>,
        to_version: impl Into<String>,
    ) {
        self.enqueue_event(TelemetryEventV1 {
            event_id: random_uuid_v4(),
            kind: TelemetryEventKind::UpdateResult,
            occurred_at_unix_ms: unix_now_ms(),
            session: None,
            update: Some(TelemetryUpdatePayloadV1 {
                outcome,
                from_version: from_version.into(),
                to_version: to_version.into(),
            }),
            full: None,
        });
    }

    /// Record a stripped error signature (strictly no-op unless effective level is `Full`).
    pub fn record_error_report(&self, error_code: &str, source_site: Option<&str>) {
        if !is_valid_error_code(error_code) {
            return;
        }
        let valid_site = source_site.and_then(|s| is_valid_source_site(s).then(|| s.to_string()));
        let is_full = {
            let (lock, _) = &*self.state;
            lock.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .effective_level
                == TelemetryLevel::Full
        };
        if !is_full {
            return;
        }
        let status = self.handle.status();
        self.enqueue_event(TelemetryEventV1 {
            event_id: random_uuid_v4(),
            kind: TelemetryEventKind::ErrorReport,
            occurred_at_unix_ms: unix_now_ms(),
            session: None,
            update: None,
            full: Some(TelemetryFullDiagnosticsV1 {
                gpu_model_bucket: sanitize_gpu_model_bucket(&status.gpu_name),
                error_code: Some(error_code.to_string()),
                source_site: valid_site,
                ..Default::default()
            }),
        });
    }

    /// Flush pending events and stop the background thread cleanly within a bounded deadline.
    pub fn stop(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        {
            let (lock, cvar) = &*self.state;
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.stop = true;
            cvar.notify_all();
        }

        let deadline = Instant::now() + SHUTDOWN_JOIN_DEADLINE;
        if let Some(join) = self
            .worker_join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let (done_lock, done_cv) = &*self.worker_done;
            let mut done = done_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*done {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let (guard, _) = done_cv
                    .wait_timeout(done, deadline.saturating_duration_since(now))
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                done = guard;
            }
            if *done {
                let _ = join.join();
            } else {
                debug!("telemetry worker exceeded shutdown join deadline; detaching");
            }
        }
    }

    fn enqueue_event(&self, event: TelemetryEventV1) {
        let (lock, _) = &*self.state;
        let mut st = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if st.effective_level == TelemetryLevel::Off {
            return;
        }
        if st.effective_level == TelemetryLevel::Minimal
            && matches!(
                event.kind,
                TelemetryEventKind::RuntimePerf | TelemetryEventKind::ErrorReport
            )
        {
            return;
        }
        while st.queue.len() >= TELEMETRY_MAX_EVENTS_PER_BATCH {
            st.queue.pop_front();
        }
        st.queue.push_back(event);
    }

    fn build_app_context(&self, cfg: &AppConfig) -> TelemetryAppContextV1 {
        let status = self.handle.status();
        let signed_in = self.storage_dir.join(AUTH_DPAPI_FILENAME).is_file();
        TelemetryAppContextV1 {
            version: APP_VERSION.to_string(),
            track: TelemetryTrack::from(cfg.update_track),
            install_kind: TelemetryInstallKind::from(self.install_kind),
            os_family: "windows".to_string(),
            os_bucket: self.os_bucket,
            cpu_arch: current_cpu_arch(),
            gpu_vendor: classify_gpu_vendor(&status.gpu_name),
            encoder_backend: classify_encoder_backend(&status.encoder_name),
            codec: TelemetryCodec::from(status.active_codec),
            signed_in,
        }
    }

    fn build_session_summary_event(
        &self,
        cfg: &AppConfig,
        uptime_secs: u64,
        recording_secs: u64,
        prev_clips_saved_session: &mut u64,
        reset_counters: bool,
    ) -> TelemetryEventV1 {
        let engine_clips = self.handle.status().clips_saved_session;
        let engine_clip_delta =
            u32::try_from(engine_clips.saturating_sub(*prev_clips_saved_session))
                .unwrap_or(u32::MAX);
        let (manual_clips, clips_trimmed, discord_copies) = if reset_counters {
            *prev_clips_saved_session = engine_clips;
            (
                self.clips_saved.swap(0, Ordering::AcqRel),
                self.clips_trimmed.swap(0, Ordering::AcqRel),
                self.discord_copies.swap(0, Ordering::AcqRel),
            )
        } else {
            (
                self.clips_saved.load(Ordering::Relaxed),
                self.clips_trimmed.load(Ordering::Relaxed),
                self.discord_copies.load(Ordering::Relaxed),
            )
        };
        let clips_saved = manual_clips.saturating_add(engine_clip_delta);
        let companion_installed =
            !discover_extensions(&default_extensions_dir(), PROTOCOL_VERSION).is_empty();
        let multitrack = cfg.audio_track_mode != AudioTrackMode::SingleTrack;
        let vst3_enabled = cfg.vst3_rack.enabled && !cfg.vst3_rack.slots.is_empty();

        TelemetryEventV1 {
            event_id: random_uuid_v4(),
            kind: TelemetryEventKind::SessionSummary,
            occurred_at_unix_ms: unix_now_ms(),
            session: Some(TelemetrySessionPayloadV1 {
                uptime_bucket: bucket_uptime_secs(uptime_secs),
                recording_active_bucket: bucket_recording_secs(recording_secs),
                clips_saved: clips_saved.min(10_000),
                clips_trimmed: clips_trimmed.min(10_000),
                discord_copies: discord_copies.min(10_000),
                multitrack_audio_enabled: multitrack,
                vst3_enabled,
                valorant_autoclip_enabled: cfg.valorant_auto_clip.enabled,
                cs2_gsi_enabled: cfg.cs2_auto_clip.enabled,
                companion_installed,
            }),
            update: None,
            full: None,
        }
    }

    fn build_runtime_perf_event(
        &self,
        prev_dropped_frames: &mut u64,
        prev_capture_arrived: &mut u64,
        prev_capture_dropped: &mut u64,
    ) -> TelemetryEventV1 {
        let status = self.handle.status();
        let perf = &status.runtime_telemetry.performance;

        let arrived_delta = perf
            .capture_arrived_frames
            .saturating_sub(*prev_capture_arrived);
        let cap_dropped_delta = perf
            .capture_dropped_frames
            .saturating_sub(*prev_capture_dropped);
        *prev_capture_arrived = perf.capture_arrived_frames;
        *prev_capture_dropped = perf.capture_dropped_frames;

        let dropped_delta = status.dropped_frames.saturating_sub(*prev_dropped_frames);
        *prev_dropped_frames = status.dropped_frames;

        let total_dropped = cap_dropped_delta.max(dropped_delta);
        let dropped_bps = total_dropped
            .saturating_mul(10_000)
            .checked_div(arrived_delta)
            .map_or_else(
                || u32::try_from((dropped_delta.min(1000)) * 10).unwrap_or(10_000),
                |bps| u32::try_from(bps.min(10_000)).unwrap_or(10_000),
            );

        let encode_p95_ms_tenths = (perf.encoder_samples > 0).then(|| {
            u32::try_from(((perf.encoder_p95_us.saturating_add(50)) / 100).min(100_000))
                .unwrap_or(100_000)
        });

        let (cap_w, cap_h) = status.capture_resolution;
        let display_res =
            (cap_w > 0 && cap_h > 0).then(|| classify_display_res_bucket(cap_w, cap_h));
        let display_hz = (30..=1000)
            .contains(&status.target_fps)
            .then_some(status.target_fps);

        TelemetryEventV1 {
            event_id: random_uuid_v4(),
            kind: TelemetryEventKind::RuntimePerf,
            occurred_at_unix_ms: unix_now_ms(),
            session: None,
            update: None,
            full: Some(TelemetryFullDiagnosticsV1 {
                gpu_model_bucket: sanitize_gpu_model_bucket(&status.gpu_name),
                display_hz_bucket: display_hz,
                display_res_bucket: display_res,
                encode_p95_ms_tenths,
                dropped_frame_bps: Some(dropped_bps.min(10_000)),
                audio_underruns: Some(
                    u32::try_from(status.recording_dropped_audio.min(100_000)).unwrap_or(100_000),
                ),
                error_code: None,
                source_site: None,
            }),
        }
    }

    fn refresh_preview_and_publish(&self, cfg: &AppConfig) {
        let app_ctx = self.build_app_context(cfg);
        let snap = {
            let (lock, _) = &*self.state;
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.effective_level != TelemetryLevel::Off
                && st.last_payload_json.is_none()
                && let Some(ref hash) = st.install_hash
            {
                let mut dummy_clips = st.prev_clips_saved_session;
                let mut preview_events = vec![self.build_session_summary_event(
                    cfg,
                    st.session_started_at.elapsed().as_secs(),
                    st.recording_accum_secs,
                    &mut dummy_clips,
                    false,
                )];
                if st.effective_level == TelemetryLevel::Full {
                    let mut dummy_dropped = st.prev_dropped_frames;
                    let mut dummy_arrived = st.prev_capture_arrived_frames;
                    let mut dummy_cap_dropped = st.prev_capture_dropped_frames;
                    preview_events.push(self.build_runtime_perf_event(
                        &mut dummy_dropped,
                        &mut dummy_arrived,
                        &mut dummy_cap_dropped,
                    ));
                }
                if let Some(batch) = TelemetryBatchV1::build(
                    st.effective_level,
                    hash.clone(),
                    unix_now_ms(),
                    app_ctx,
                    preview_events,
                ) {
                    st.last_payload_json = serde_json::to_string_pretty(&batch).ok();
                }
            }
            TelemetryStatusSnapshot {
                saved_level: st.saved_level,
                effective_level: st.effective_level,
                lock_reason: st.lock_reason.clone(),
                install_hash_prefix: st
                    .install_hash
                    .as_ref()
                    .map(|h| h.chars().take(12).collect()),
                events_sent: st.events_sent,
                last_sent_at_unix: st.last_sent_at_unix,
                last_payload_json: st.last_payload_json.clone(),
                last_error: st.last_error.clone(),
            }
        };
        self.handle.set_telemetry(snap);
    }

    fn worker_loop(&self) {
        let mut first_wait = true;
        loop {
            let wait_for = if first_wait {
                first_wait = false;
                self.startup_delay
            } else {
                self.flush_interval
            };

            let (should_stop, should_flush) = {
                let (lock, cvar) = &*self.state;
                let mut st = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.stop {
                    (true, true)
                } else {
                    let (guard, wait_res) = cvar
                        .wait_timeout(st, wait_for)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st = guard;
                    let stopping = st.stop;
                    let flush_now = st.flush_requested
                        || stopping
                        || wait_res.timed_out()
                        || st.last_flush_at.elapsed() >= wait_for;
                    st.flush_requested = false;
                    (stopping, flush_now)
                }
            };

            // Track active recording time coarsely between flushes.
            self.sample_recording_clock();

            if should_flush {
                self.flush_once(should_stop);
            }
            if should_stop {
                return;
            }
        }
    }

    fn sample_recording_clock(&self) {
        let status = self.handle.status();
        let active = matches!(status.state, replay_core::EngineState::Running)
            && (status.replay_buffering || status.is_recording);
        let (lock, _) = &*self.state;
        let mut st = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = Instant::now();
        if active {
            if let Some(prev) = st.last_recording_tick {
                st.recording_accum_secs = st
                    .recording_accum_secs
                    .saturating_add(now.saturating_duration_since(prev).as_secs());
            }
            st.last_recording_tick = Some(now);
        } else {
            st.last_recording_tick = None;
        }
    }

    fn flush_once(&self, is_shutdown: bool) {
        let cfg = self.handle.config();
        let status = self.handle.status();

        // Never transmit during active continuous recording, including during shutdown.
        if status.is_recording {
            return;
        }

        let app_ctx = self.build_app_context(&cfg);
        let prepared: Option<(String, u64, TelemetryBatchV1)> = {
            let (lock, _) = &*self.state;
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.effective_level == TelemetryLevel::Off
                || !self.telemetry_enabled.load(Ordering::SeqCst)
            {
                st.queue.clear();
                return;
            }
            let expected_gen = self.generation.load(Ordering::SeqCst);
            let Some(install_hash) = st.install_hash.clone() else {
                return;
            };

            let should_emit_summary = is_shutdown
                || st.last_summary_at.elapsed() >= self.flush_interval
                || status.clips_saved_session > st.prev_clips_saved_session
                || self.clips_saved.load(Ordering::Relaxed) > 0
                || self.clips_trimmed.load(Ordering::Relaxed) > 0
                || self.discord_copies.load(Ordering::Relaxed) > 0;
            if should_emit_summary {
                let uptime_secs = st.session_started_at.elapsed().as_secs();
                let rec_secs = st.recording_accum_secs;
                st.recording_accum_secs = 0;
                st.last_summary_at = Instant::now();
                let ev = self.build_session_summary_event(
                    &cfg,
                    uptime_secs,
                    rec_secs,
                    &mut st.prev_clips_saved_session,
                    true,
                );
                while st.queue.len() >= TELEMETRY_MAX_EVENTS_PER_BATCH {
                    st.queue.pop_front();
                }
                st.queue.push_back(ev);

                if st.effective_level == TelemetryLevel::Full {
                    let st_ref = &mut *st;
                    let perf_ev = self.build_runtime_perf_event(
                        &mut st_ref.prev_dropped_frames,
                        &mut st_ref.prev_capture_arrived_frames,
                        &mut st_ref.prev_capture_dropped_frames,
                    );
                    while st.queue.len() >= TELEMETRY_MAX_EVENTS_PER_BATCH {
                        st.queue.pop_front();
                    }
                    st.queue.push_back(perf_ev);
                }
            }

            let drained: Vec<TelemetryEventV1> = st.queue.drain(..).collect();
            st.last_flush_at = Instant::now();
            TelemetryBatchV1::build(
                st.effective_level,
                install_hash,
                unix_now_ms(),
                app_ctx,
                drained,
            )
            .map(|batch| (st.api_base_url.clone(), expected_gen, batch))
        };

        let Some((api_base_url, expected_gen, batch)) = prepared else {
            return;
        };

        let is_cancelled = || {
            !self.telemetry_enabled.load(Ordering::SeqCst)
                || self.generation.load(Ordering::SeqCst) != expected_gen
                || self.handle.status().is_recording
        };
        if is_cancelled() {
            return;
        }

        let pretty_json = serde_json::to_string_pretty(&batch).ok();
        let compact_json = match serde_json::to_vec(&batch) {
            Ok(bytes) => bytes,
            Err(err) => {
                debug!(error = %err, "failed serializing telemetry batch");
                return;
            }
        };

        let endpoint = format!("{}/telemetry/events", api_base_url.trim_end_matches('/'));
        let timeout_ms = if is_shutdown { 1800 } else { 6000 };
        let post_result = post_telemetry_batch(
            &endpoint,
            &compact_json,
            self.allow_loopback_http || is_loopback_http_url(&endpoint),
            timeout_ms,
            &is_cancelled,
        );

        let event_count = u64::try_from(batch.events.len()).unwrap_or(0);
        {
            let (lock, _) = &*self.state;
            let mut st = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.effective_level == TelemetryLevel::Off
                || !self.telemetry_enabled.load(Ordering::SeqCst)
                || self.generation.load(Ordering::SeqCst) != expected_gen
            {
                return;
            }
            if let Some(pretty) = pretty_json {
                st.last_payload_json = Some(pretty);
            }
            match post_result {
                Ok(()) => {
                    st.events_sent = st.events_sent.saturating_add(event_count);
                    st.last_sent_at_unix = Some(unix_now_secs());
                    st.last_error = None;
                }
                Err(err) => {
                    st.last_error = Some(err);
                }
            }
        }
        self.refresh_preview_and_publish(&cfg);
    }
}

impl Drop for TelemetryManager {
    fn drop(&mut self) {
        self.stop();
    }
}

fn resolve_level(
    saved: TelemetryLevel,
    env_override: Option<&EnvLookupFn>,
) -> replay_core::ResolvedTelemetryLevel {
    if let Some(f) = env_override {
        resolve_effective_telemetry_level(saved, |k| f(k))
    } else {
        resolve_effective_telemetry_level(saved, |k| std::env::var(k).ok())
    }
}

fn resolve_api_base_url(cfg: &AppConfig) -> String {
    cfg.auth_api_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_WISP_API_URL)
        .trim_end_matches('/')
        .to_string()
}

fn is_loopback_http_url(url: &str) -> bool {
    url.starts_with("http://127.0.0.1:") || url.starts_with("http://localhost:")
}

fn load_or_create_install_hash(storage_dir: &PathBuf) -> Option<String> {
    let path = storage_dir.join(TELEMETRY_ID_FILENAME);
    if let Ok(existing) = fs::read_to_string(&path) {
        let trimmed = existing.trim();
        if trimmed.len() >= 16 && trimmed.len() <= 64 {
            return Some(sha256_hex(trimmed));
        }
    }
    let id = random_uuid_v4();
    if fs::create_dir_all(storage_dir).is_ok() {
        let _ = fs::write(&path, &id);
    }
    Some(sha256_hex(&id))
}

fn parse_endpoint_url(
    url: &str,
    allow_loopback_http: bool,
) -> Result<(bool, String, u16, String), String> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if allow_loopback_http && let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err("Telemetry endpoint must use HTTPS".into());
    };

    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| "Invalid telemetry endpoint port".to_string())?,
        ),
        None => (authority.to_string(), if https { 443 } else { 80 }),
    };

    if !https && host != "127.0.0.1" && host != "localhost" {
        return Err("Plain HTTP telemetry is only permitted for loopback testing".into());
    }
    Ok((https, host, port, path.to_string()))
}

fn gzip_bytes(raw: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(raw.len() / 2), Compression::fast());
    encoder
        .write_all(raw)
        .map_err(|e| format!("gzip write failed: {e}"))?;
    encoder
        .finish()
        .map_err(|e| format!("gzip finish failed: {e}"))
}

fn post_telemetry_batch(
    url: &str,
    compact_json: &[u8],
    allow_loopback_http: bool,
    timeout_ms: i32,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), String> {
    if is_cancelled() {
        return Err("Telemetry batch cancelled".into());
    }
    let (https, host, port, path) = parse_endpoint_url(url, allow_loopback_http)?;
    let body = gzip_bytes(compact_json)?;

    if is_cancelled() {
        return Err("Telemetry batch cancelled".into());
    }

    let is_loopback = host == "127.0.0.1" || host == "localhost";
    let access_type = if is_loopback {
        WINHTTP_ACCESS_TYPE_NO_PROXY
    } else {
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY
    };

    let ua = to_wide_z(&format!("Wisp-Replay/{APP_VERSION}"));
    // SAFETY: Standard WinHTTP session init with null-terminated wide strings.
    let session = WinHttpGuard(unsafe {
        WinHttpOpen(
            PCWSTR(ua.as_ptr()),
            access_type,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    });
    if session.0.is_null() {
        return Err("WinHttpOpen failed".into());
    }
    // SAFETY: Setting bounded timeouts on a valid session handle.
    unsafe {
        let _ = WinHttpSetTimeouts(session.0, timeout_ms, timeout_ms, timeout_ms, timeout_ms);
    }

    if is_cancelled() {
        return Err("Telemetry batch cancelled".into());
    }

    let host_w = to_wide_z(&host);
    // SAFETY: Valid session handle and wide hostname.
    let conn = WinHttpGuard(unsafe { WinHttpConnect(session.0, PCWSTR(host_w.as_ptr()), port, 0) });
    if conn.0.is_null() {
        return Err("WinHttpConnect failed".into());
    }

    let verb_w = to_wide_z("POST");
    let path_w = to_wide_z(&path);
    let flags = if https {
        WINHTTP_FLAG_SECURE
    } else {
        WINHTTP_OPEN_REQUEST_FLAGS(0)
    };
    // SAFETY: Valid connection handle and wide verb/path strings.
    let req = WinHttpGuard(unsafe {
        WinHttpOpenRequest(
            conn.0,
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            flags,
        )
    });
    if req.0.is_null() {
        return Err("WinHttpOpenRequest failed".into());
    }

    let no_redirects: u32 = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
    // SAFETY: Valid request handle and u32 buffer for redirect policy option.
    unsafe {
        let _ = WinHttpSetOption(
            Some(req.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(&no_redirects.to_ne_bytes()),
        );
    }

    if is_cancelled() {
        return Err("Telemetry batch cancelled".into());
    }

    let headers = to_wide_z(
        "Content-Type: application/json\r\nContent-Encoding: gzip\r\nAccept: application/json\r\n",
    );
    let body_len =
        u32::try_from(body.len()).map_err(|_| "Telemetry batch too large".to_string())?;
    // SAFETY: Valid request handle, UTF-16 header slice without trailing NUL, and valid body ptr.
    let sent = unsafe {
        WinHttpSendRequest(
            req.0,
            Some(&headers[..headers.len().saturating_sub(1)]),
            Some(body.as_ptr().cast()),
            body_len,
            body_len,
            0,
        )
    };
    if sent.is_err() {
        return Err("Telemetry network request failed".into());
    }

    // SAFETY: Valid request handle after successful send.
    if unsafe { WinHttpReceiveResponse(req.0, std::ptr::null_mut()) }.is_err() {
        return Err("Telemetry response timed out".into());
    }

    let mut status_code: u32 = 0;
    let mut status_len = u32::try_from(std::mem::size_of::<u32>()).unwrap_or(4);
    // SAFETY: Querying numeric HTTP status code into properly sized u32.
    let queried = unsafe {
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast()),
            &mut status_len,
            std::ptr::null_mut(),
        )
    };
    if queried.is_err() {
        return Err("Failed reading telemetry HTTP status".into());
    }
    if (200..300).contains(&status_code) {
        Ok(())
    } else {
        Err(format!("Telemetry ingest returned HTTP {status_code}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use replay_core::EngineStatus;
    use std::collections::HashMap;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::mpsc;

    fn make_handle_with_status(
        cfg: AppConfig,
        status: EngineStatus,
    ) -> (
        EngineHandle,
        Arc<Mutex<AppConfig>>,
        Arc<Mutex<EngineStatus>>,
    ) {
        let (tx, _rx) = mpsc::sync_channel(16);
        let cfg_arc = Arc::new(Mutex::new(cfg));
        let status_arc = Arc::new(Mutex::new(status));
        let handle = EngineHandle::new(tx, Arc::clone(&status_arc), Arc::clone(&cfg_arc));
        (handle, cfg_arc, status_arc)
    }

    fn make_handle(cfg: AppConfig) -> (EngineHandle, Arc<Mutex<AppConfig>>) {
        let (h, c, _) = make_handle_with_status(cfg, EngineStatus::default());
        (h, c)
    }

    struct MockIngestServer {
        api_url: String,
        received: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        join: Option<thread::JoinHandle<()>>,
    }

    impl MockIngestServer {
        fn spawn() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let port = listener.local_addr().expect("addr").port();
            listener.set_nonblocking(true).expect("nonblocking");
            let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let rec_bg = Arc::clone(&received);
            let stop_bg = Arc::clone(&stop);
            let jh = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !stop_bg.load(Ordering::SeqCst) && Instant::now() < deadline {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            // Windows accepted sockets inherit non-blocking mode from the listener.
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                            let mut buf = Vec::new();
                            let mut chunk = [0u8; 4096];
                            let mut content_len: Option<usize> = None;
                            let mut header_end: Option<usize> = None;
                            loop {
                                match stream.read(&mut chunk) {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        buf.extend_from_slice(&chunk[..n]);
                                        if header_end.is_none()
                                            && let Some(pos) =
                                                buf.windows(4).position(|w| w == b"\r\n\r\n")
                                        {
                                            header_end = Some(pos + 4);
                                            let hdrs = String::from_utf8_lossy(&buf[..pos]);
                                            for line in hdrs.lines() {
                                                if let Some(v) = line
                                                    .to_ascii_lowercase()
                                                    .strip_prefix("content-length:")
                                                {
                                                    content_len = v.trim().parse::<usize>().ok();
                                                }
                                            }
                                        }
                                        if let (Some(he), Some(cl)) = (header_end, content_len)
                                            && buf.len() >= he + cl
                                        {
                                            break;
                                        }
                                    }
                                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                        thread::sleep(Duration::from_millis(5));
                                    }
                                    Err(_) => break,
                                }
                            }
                            if let Some(he) = header_end {
                                let end =
                                    content_len.map_or(buf.len(), |cl| (he + cl).min(buf.len()));
                                let body = &buf[he..end];
                                let mut decoder = GzDecoder::new(body);
                                let mut text = String::new();
                                if decoder.read_to_string(&mut text).is_ok() {
                                    rec_bg.lock().unwrap().push(text);
                                }
                            }
                            let resp = "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: 45\r\nConnection: close\r\n\r\n{\"accepted\":1,\"server_time_utc\":\"2026-12-30T00:00:00Z\"}";
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                api_url: format!("http://127.0.0.1:{port}/v1"),
                received,
                stop,
                join: Some(jh),
            }
        }

        fn wait_for_batches(&self, min_count: usize, timeout: Duration) -> bool {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                if self.received.lock().unwrap().len() >= min_count {
                    return true;
                }
                thread::sleep(Duration::from_millis(15));
            }
            self.received.lock().unwrap().len() >= min_count
        }

        fn shutdown(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(jh) = self.join.take() {
                let _ = jh.join();
            }
        }
    }

    impl Drop for MockIngestServer {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wisp-telemetry-test-{label}-{}", random_uuid_v4()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn minimal_sends_valid_gzip_batch_and_off_deletes_install_id() {
        let mut server = MockIngestServer::spawn();
        let dir = temp_dir("minimal");
        let mut cfg = AppConfig {
            auth_api_url: Some(server.api_url.clone()),
            telemetry_level: TelemetryLevel::Minimal,
            ..AppConfig::default()
        };
        let (handle, cfg_arc) = make_handle(cfg.clone());
        let empty_env: EnvLookupFn = Arc::new(|_| None);

        let mgr = TelemetryManager::spawn_with_options(
            handle.clone(),
            &cfg,
            dir.clone(),
            InstallKind::Installed,
            TelemetryOsBucket::Win1124h2,
            Duration::from_millis(30),
            Duration::from_secs(60),
            Some(empty_env),
        );
        mgr.record_clip_saved();
        // Error reports must be ignored in Minimal mode
        mgr.record_error_report("NVENC_INIT_FAILED", Some("replay-encode/src/nvenc.rs:412"));

        let got_batch = server.wait_for_batches(1, Duration::from_secs(5));
        assert!(
            got_batch,
            "expected at least one telemetry batch (last_error={:?})",
            handle.telemetry().last_error
        );
        assert!(dir.join(TELEMETRY_ID_FILENAME).is_file());

        // Switching to Off must immediately delete telemetry.id and clear preview
        cfg.telemetry_level = TelemetryLevel::Off;
        *cfg_arc.lock().unwrap() = cfg.clone();
        mgr.sync_config(&cfg);
        assert!(!dir.join(TELEMETRY_ID_FILENAME).exists());
        assert_eq!(handle.telemetry().effective_level, TelemetryLevel::Off);
        assert!(handle.telemetry().last_payload_json.is_none());

        mgr.stop();
        server.shutdown();
        let _ = fs::remove_dir_all(&dir);

        let batches = server.received.lock().unwrap();
        let parsed: TelemetryBatchV1 =
            serde_json::from_str(&batches[0]).expect("valid TelemetryBatchV1 JSON");
        assert!(parsed.validate().is_ok());
        assert_eq!(parsed.level, TelemetryLevel::Minimal);
        assert_eq!(parsed.install_hash.len(), 64);
        assert!(parsed.events.iter().all(|e| e.full.is_none()));
        assert!(
            parsed
                .events
                .iter()
                .all(|e| e.kind != TelemetryEventKind::ErrorReport)
        );
    }

    #[test]
    fn do_not_track_env_blocks_all_traffic_and_install_id_creation() {
        let mut server = MockIngestServer::spawn();
        let dir = temp_dir("dnt");
        let cfg = AppConfig {
            auth_api_url: Some(server.api_url.clone()),
            telemetry_level: TelemetryLevel::Full,
            ..AppConfig::default()
        };
        let (handle, _) = make_handle(cfg.clone());
        let env_map: HashMap<&'static str, &'static str> = HashMap::from([("DO_NOT_TRACK", "1")]);
        let env_fn: EnvLookupFn = Arc::new(move |k| env_map.get(k).map(|v| (*v).to_string()));

        let mgr = TelemetryManager::spawn_with_options(
            handle.clone(),
            &cfg,
            dir.clone(),
            InstallKind::Portable,
            TelemetryOsBucket::Win10,
            Duration::from_millis(30),
            Duration::from_secs(60),
            Some(env_fn),
        );
        mgr.record_clip_saved();
        mgr.record_error_report("DXGI_ACCESS_LOST", Some("replay-capture/src/dxgi.rs:100"));
        thread::sleep(Duration::from_millis(150));
        mgr.stop();
        server.shutdown();
        let _ = fs::remove_dir_all(&dir);

        assert!(!dir.join(TELEMETRY_ID_FILENAME).exists());
        assert_eq!(handle.telemetry().effective_level, TelemetryLevel::Off);
        assert!(handle.telemetry().lock_reason.is_some());
        assert!(
            server.received.lock().unwrap().is_empty(),
            "DO_NOT_TRACK=1 must send zero HTTP requests"
        );
    }

    #[test]
    fn full_tier_sends_encode_p95_and_error_report() {
        let mut server = MockIngestServer::spawn();
        let dir = temp_dir("full");
        let cfg = AppConfig {
            auth_api_url: Some(server.api_url.clone()),
            telemetry_level: TelemetryLevel::Full,
            ..AppConfig::default()
        };
        let mut st = EngineStatus {
            gpu_name: "NVIDIA GeForce RTX 4070".into(),
            encoder_name: "NVENC".into(),
            capture_resolution: (2560, 1440),
            target_fps: 240,
            ..EngineStatus::default()
        };
        st.runtime_telemetry.performance.encoder_samples = 120;
        st.runtime_telemetry.performance.encoder_p95_us = 3_420;
        st.runtime_telemetry.performance.capture_arrived_frames = 10_000;
        st.runtime_telemetry.performance.capture_dropped_frames = 15;
        let (handle, _, _) = make_handle_with_status(cfg.clone(), st);
        let empty_env: EnvLookupFn = Arc::new(|_| None);

        let mgr = TelemetryManager::spawn_with_options(
            handle.clone(),
            &cfg,
            dir.clone(),
            InstallKind::Installed,
            TelemetryOsBucket::Win1124h2,
            Duration::from_millis(30),
            Duration::from_secs(60),
            Some(empty_env),
        );
        mgr.record_clip_saved();
        mgr.record_error_report("NVENC_INIT_FAILED", Some("replay-encode/src/nvenc.rs:412"));

        assert!(
            server.wait_for_batches(1, Duration::from_secs(5)),
            "expected full telemetry batch (last_error={:?})",
            handle.telemetry().last_error
        );
        mgr.stop();
        server.shutdown();
        let _ = fs::remove_dir_all(&dir);

        let batches = server.received.lock().unwrap();
        let parsed: TelemetryBatchV1 =
            serde_json::from_str(&batches[0]).expect("valid Full TelemetryBatchV1");
        assert!(parsed.validate().is_ok());
        assert_eq!(parsed.level, TelemetryLevel::Full);
        let perf_ev = parsed
            .events
            .iter()
            .find(|e| e.kind == TelemetryEventKind::RuntimePerf)
            .expect("runtime_perf event expected");
        let full = perf_ev.full.as_ref().expect("full diagnostics");
        assert_eq!(full.encode_p95_ms_tenths, Some(34));
        assert_eq!(full.dropped_frame_bps, Some(15));
        assert_eq!(
            full.gpu_model_bucket.as_deref(),
            Some("NVIDIA GeForce RTX 4070")
        );
        assert_eq!(full.display_hz_bucket, Some(240));
        assert!(
            parsed
                .events
                .iter()
                .any(|e| e.kind == TelemetryEventKind::ErrorReport)
        );
    }

    #[test]
    fn active_recording_suppresses_periodic_and_shutdown_flushes() {
        let mut server = MockIngestServer::spawn();
        let dir = temp_dir("recording");
        let cfg = AppConfig {
            auth_api_url: Some(server.api_url.clone()),
            telemetry_level: TelemetryLevel::Minimal,
            ..AppConfig::default()
        };
        let st = EngineStatus {
            is_recording: true,
            ..EngineStatus::default()
        };
        let (handle, _, _) = make_handle_with_status(cfg.clone(), st);
        let empty_env: EnvLookupFn = Arc::new(|_| None);

        let mgr = TelemetryManager::spawn_with_options(
            handle,
            &cfg,
            dir.clone(),
            InstallKind::Installed,
            TelemetryOsBucket::Win1124h2,
            Duration::from_millis(30),
            Duration::from_secs(60),
            Some(empty_env),
        );
        mgr.record_clip_saved();
        thread::sleep(Duration::from_millis(150));
        mgr.stop();
        server.shutdown();
        let _ = fs::remove_dir_all(&dir);

        assert!(
            server.received.lock().unwrap().is_empty(),
            "must never transmit telemetry while continuous recording is active, even on shutdown"
        );
    }

    #[test]
    fn off_generation_check_aborts_send_before_network_io() {
        let mut server = MockIngestServer::spawn();
        let res = post_telemetry_batch(
            &format!("{}/telemetry/events", server.api_url),
            b"{}",
            true,
            1000,
            &|| true,
        );
        server.shutdown();
        assert!(res.is_err());
        assert!(server.received.lock().unwrap().is_empty());
    }
}
