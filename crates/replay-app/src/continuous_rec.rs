//! Background streaming writer session for Continuous Recording mode.
//!
//! Consumes `Arc<[u8]>` video and multi-track AAC audio packets teed directly from Wisp's
//! single hardware encode pipeline (zero encoder duplication, zero extra VRAM) and writes
//! them straight to disk via [`replay_mux::StreamingMp4Writer`] with 2-second GOP crash
//! checkpoints.
//!
//! ## Queue Overflow Policy (Bounded Memory + Frame-Pacing Safe)
//! Capture and WASAPI audio threads always submit packets with non-blocking `try_send` into a
//! bounded channel (`REC_CHANNEL_CAPACITY = 1024`) so slow storage can never stall game frame
//! pacing or grow RAM without bound. On the first saturation (`TrySendError::Full`) for **either**
//! video or audio:
//! 1. The dropped packet is counted atomically (`dropped_video` / `dropped_audio`).
//! 2. Overflow is latched once per session (logging one structured error with zero log flooding)
//!    and `writer_failed` is set so the engine stops the recording promptly.
//! 3. Subsequent video/audio packets are rejected and counted without enqueuing so already-queued
//!    pre-overflow packets remain contiguous, drift-free, and artifact-free.
//! 4. The background writer drains the clean buffered packets, finalizes the MP4, populates
//!    `EngineStatus::last_error`, and emits a Warning toast (`REC SAVED (STOPPED)`) with the exact
//!    dropped video/audio counts instead of silently reporting a healthy save.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use replay_audio::AUDIO_SAMPLE_RATE;
use replay_core::{
    BookmarkEntry, ClipBookmark, ClipEventMeta, DEFAULT_TOAST_DURATION_MS, EncodedAudioPacket,
    EncodedVideoPacket, EngineStatus, HNS_PER_SECOND, QpcTimestamp, SavedClipInfo, ToastAction,
    ToastMessage, ToastTone, VideoCodecConfig,
};
use replay_mux::{StreamingAudioTrackConfig, StreamingMp4Writer};
use tracing::{error, info, warn};

use crate::companion_ipc::CompanionEventBus;
use crate::engine::{ToastEmitFn, persist_clip_meta_and_run_retention, write_bookmarks_sidecar};
use wisp_ipc::{
    ClipAudioTrackMeta, ClipBookmarkMeta, ClipClockMeta, ClipSidecar, CompanionEvent,
    clip_sidecar_path, write_sidecar_atomic,
};

const AAC_FRAME_DURATION_HNS: i64 = (1024 * HNS_PER_SECOND) / (AUDIO_SAMPLE_RATE as i64);
/// Bounded channel capacity between capture/audio threads and the sequential disk writer thread.
/// Absorbs temporary OS NTFS flushes without blocking capture or allowing unbounded RAM growth.
const REC_CHANNEL_CAPACITY: usize = 1024;

/// Optional game/match metadata attached to a continuous recording when started mid-match.
#[derive(Clone, Default)]
pub struct ContinuousRecMeta {
    pub game: Option<String>,
    pub game_exe: Option<String>,
    pub game_mode: Option<String>,
    pub map_name: Option<String>,
    pub match_id: Option<String>,
    pub round: Option<u32>,
    pub clip_start_unix_ms: Option<i64>,
    pub companion_bus: Option<CompanionEventBus>,
}

impl std::fmt::Debug for ContinuousRecMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContinuousRecMeta")
            .field("game", &self.game)
            .field("game_exe", &self.game_exe)
            .field("game_mode", &self.game_mode)
            .field("map_name", &self.map_name)
            .field("match_id", &self.match_id)
            .field("round", &self.round)
            .field("clip_start_unix_ms", &self.clip_start_unix_ms)
            .field("has_companion_bus", &self.companion_bus.is_some())
            .finish()
    }
}

impl ContinuousRecMeta {
    pub(crate) fn is_present(&self) -> bool {
        self.game.is_some()
            || self.game_exe.is_some()
            || self.game_mode.is_some()
            || self.map_name.is_some()
            || self.match_id.is_some()
            || self.round.is_some()
            || self.clip_start_unix_ms.is_some()
    }
}

/// Messages sent from the single capture/audio pipeline to the background continuous writer thread.
pub enum RecMsg {
    Video(EncodedVideoPacket),
    Audio {
        track_idx: usize,
        packet: EncodedAudioPacket,
    },
    Stop,
}

/// Outcome of a non-blocking packet submission into the continuous recorder's bounded queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecPushResult {
    /// Packet was accepted into the bounded writer queue.
    Queued,
    /// Queue was full (or already latched in overflow); packet was dropped and counted, and the
    /// recording has been flagged to stop cleanly with an error.
    Overflowed,
    /// Writer thread exited unexpectedly while recording was still active; packet was counted and
    /// failure was latched.
    Disconnected,
    /// Recording is already stopping cleanly; packet was ignored without error.
    Stopped,
}

struct StopSignal {
    bookmarks: Vec<ClipBookmark>,
    interrupted_reason: Option<String>,
}

struct RecorderQueueState {
    capacity: usize,
    dropped_video: AtomicU64,
    dropped_audio: AtomicU64,
    overflow_triggered: AtomicBool,
    stop_requested: AtomicBool,
    writer_failed: AtomicBool,
    error_detail: Mutex<Option<String>>,
    stop_signal: Mutex<Option<StopSignal>>,
}

impl RecorderQueueState {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            dropped_video: AtomicU64::new(0),
            dropped_audio: AtomicU64::new(0),
            overflow_triggered: AtomicBool::new(false),
            stop_requested: AtomicBool::new(false),
            writer_failed: AtomicBool::new(false),
            error_detail: Mutex::new(None),
            stop_signal: Mutex::new(None),
        }
    }

    fn is_stop_requested(&self) -> bool {
        self.stop_requested.load(Ordering::Acquire)
    }

    fn is_overflowed(&self) -> bool {
        self.overflow_triggered.load(Ordering::Acquire)
    }

    fn dropped_video(&self) -> u64 {
        self.dropped_video.load(Ordering::Acquire)
    }

    fn dropped_audio(&self) -> u64 {
        self.dropped_audio.load(Ordering::Acquire)
    }

    fn record_overflow(&self, is_video: bool) -> RecPushResult {
        if is_video {
            self.dropped_video.fetch_add(1, Ordering::AcqRel);
        } else {
            self.dropped_audio.fetch_add(1, Ordering::AcqRel);
        }
        let first = !self.overflow_triggered.swap(true, Ordering::AcqRel);
        if first {
            let stream = if is_video { "video" } else { "audio" };
            error!(
                stream,
                queue_capacity = self.capacity,
                "continuous recording writer queue overflowed; stopping recording cleanly to avoid silent data loss"
            );
            self.writer_failed.store(true, Ordering::Release);
        }
        RecPushResult::Overflowed
    }

    fn try_push(&self, tx: &SyncSender<RecMsg>, is_video: bool, msg: RecMsg) -> RecPushResult {
        if self.is_stop_requested() {
            return RecPushResult::Stopped;
        }
        if self.is_overflowed() {
            if is_video {
                self.dropped_video.fetch_add(1, Ordering::AcqRel);
            } else {
                self.dropped_audio.fetch_add(1, Ordering::AcqRel);
            }
            return RecPushResult::Overflowed;
        }
        match tx.try_send(msg) {
            Ok(()) => RecPushResult::Queued,
            Err(TrySendError::Full(_)) => self.record_overflow(is_video),
            Err(TrySendError::Disconnected(_)) => self.record_disconnected(is_video),
        }
    }

    fn record_disconnected(&self, is_video: bool) -> RecPushResult {
        if self.is_stop_requested() {
            return RecPushResult::Stopped;
        }
        if is_video {
            self.dropped_video.fetch_add(1, Ordering::AcqRel);
        } else {
            self.dropped_audio.fetch_add(1, Ordering::AcqRel);
        }
        let mut slot = self
            .error_detail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_none() {
            *slot = Some("Continuous recording writer stopped unexpectedly".into());
        }
        drop(slot);
        self.writer_failed.store(true, Ordering::Release);
        RecPushResult::Disconnected
    }

    fn format_overflow_reason(&self) -> Option<String> {
        let v = self.dropped_video();
        let a = self.dropped_audio();
        if self.is_overflowed() || v > 0 || a > 0 {
            Some(format!(
                "Disk writer queue overflowed ({v} video, {a} audio packets dropped)"
            ))
        } else {
            None
        }
    }
}

/// Cloneable non-blocking audio tee handle handed to the WASAPI audio thread.
///
/// Shares atomic overflow/drop tracking with [`ContinuousRecorderSession`] so audio backpressure
/// is never silently discarded.
#[derive(Clone)]
pub struct ContinuousRecAudioSender {
    tx: SyncSender<RecMsg>,
    queue: Arc<RecorderQueueState>,
}

impl ContinuousRecAudioSender {
    /// Push one encoded AAC audio packet without blocking the WASAPI capture thread.
    pub fn push_audio(&self, track_idx: usize, packet: EncodedAudioPacket) -> RecPushResult {
        self.queue
            .try_push(&self.tx, false, RecMsg::Audio { track_idx, packet })
    }
}

/// Live handle to an active Continuous Recording background writer thread.
pub struct ContinuousRecorderSession {
    final_path: PathBuf,
    filename: String,
    tx: Option<SyncSender<RecMsg>>,
    started_at: Instant,
    v_start_qpc: QpcTimestamp,
    bytes_written: Arc<AtomicU64>,
    queue: Arc<RecorderQueueState>,
    bookmarks: Vec<BookmarkEntry>,
    join: Option<JoinHandle<()>>,
}

impl ContinuousRecorderSession {
    /// Open a collision-safe crash-safe streaming MP4 file at `clips_dir/filename` (retrying with
    /// OS `create_new` collision suffixes if occupied) and spawn its writer thread.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        clips_dir: PathBuf,
        filename: String,
        created_label: String,
        v_start_qpc: QpcTimestamp,
        video_config: VideoCodecConfig,
        audio_tracks: Vec<StreamingAudioTrackConfig>,
        silent_aac_frame: Option<Arc<[u8]>>,
        meta: ContinuousRecMeta,
        retention: Option<(u32, u32)>,
        status: Arc<Mutex<EngineStatus>>,
        on_toast: Option<ToastEmitFn>,
    ) -> Result<Self, String> {
        Self::start_internal(
            clips_dir,
            filename,
            created_label,
            v_start_qpc,
            video_config,
            audio_tracks,
            silent_aac_frame,
            meta,
            retention,
            status,
            on_toast,
            REC_CHANNEL_CAPACITY,
            #[cfg(test)]
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_internal(
        clips_dir: PathBuf,
        filename: String,
        created_label: String,
        v_start_qpc: QpcTimestamp,
        video_config: VideoCodecConfig,
        audio_tracks: Vec<StreamingAudioTrackConfig>,
        silent_aac_frame: Option<Arc<[u8]>>,
        meta: ContinuousRecMeta,
        retention: Option<(u32, u32)>,
        status: Arc<Mutex<EngineStatus>>,
        on_toast: Option<ToastEmitFn>,
        channel_capacity: usize,
        #[cfg(test)] writer_gate: Option<Arc<std::sync::Barrier>>,
    ) -> Result<Self, String> {
        let requested_path = clips_dir.join(&filename);
        let has_audio = !audio_tracks.is_empty();
        let track_count = audio_tracks.len();
        let fps_nom = video_config.fps();
        let resolution = [video_config.width(), video_config.height()];
        let audio_track_metas: Vec<ClipAudioTrackMeta> = audio_tracks
            .iter()
            .enumerate()
            .map(|(idx, tr)| ClipAudioTrackMeta {
                index: idx as u32,
                name: tr.label.clone(),
                sample_rate_hz: Some(tr.config.sample_rate),
                channels: Some(tr.config.channels),
            })
            .collect();
        let writer = StreamingMp4Writer::create_unique(&requested_path, video_config, audio_tracks)
            .map_err(|e| format!("could not create continuous recording file: {e}"))?;
        let final_path = writer.final_path().to_path_buf();
        let resolved_filename = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned)
            .unwrap_or(filename);

        let capacity = channel_capacity.max(1);
        let (tx, rx) = mpsc::sync_channel::<RecMsg>(capacity);
        let bytes_written = Arc::new(AtomicU64::new(writer.bytes_written()));
        let queue = Arc::new(RecorderQueueState::new(capacity));

        let bytes_bg = Arc::clone(&bytes_written);
        let queue_bg = Arc::clone(&queue);
        let thread_filename = resolved_filename.clone();

        let join = thread::Builder::new()
            .name("continuous-rec".into())
            .spawn(move || {
                run_recorder_thread(
                    rx,
                    writer,
                    v_start_qpc,
                    fps_nom,
                    resolution,
                    audio_track_metas,
                    track_count,
                    silent_aac_frame,
                    clips_dir,
                    thread_filename,
                    created_label,
                    has_audio,
                    meta,
                    retention,
                    status,
                    on_toast,
                    bytes_bg,
                    queue_bg,
                    #[cfg(test)]
                    writer_gate,
                );
            })
            .map_err(|e| format!("failed to spawn continuous recording writer thread: {e}"))?;

        Ok(Self {
            final_path,
            filename: resolved_filename,
            tx: Some(tx),
            started_at: Instant::now(),
            v_start_qpc,
            bytes_written,
            queue,
            bookmarks: Vec::new(),
            join: Some(join),
        })
    }

    #[must_use]
    pub fn final_path(&self) -> &Path {
        &self.final_path
    }

    #[must_use]
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Cloneable bounded audio sender handed to the WASAPI audio thread for zero-copy `Arc<[u8]>`
    /// teeing with explicit overflow tracking.
    #[must_use]
    pub fn audio_sender(&self) -> Option<ContinuousRecAudioSender> {
        self.tx.clone().map(|tx| ContinuousRecAudioSender {
            tx,
            queue: Arc::clone(&self.queue),
        })
    }

    /// Push one encoded video packet without blocking the capture thread.
    pub fn push_video(&self, pkt: EncodedVideoPacket) -> RecPushResult {
        let Some(ref tx) = self.tx else {
            return RecPushResult::Stopped;
        };
        self.queue.try_push(tx, true, RecMsg::Video(pkt))
    }

    pub fn push_bookmark(&mut self, entry: BookmarkEntry) {
        self.bookmarks.push(entry);
    }

    #[must_use]
    pub fn elapsed_secs(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    #[must_use]
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn dropped_video(&self) -> u64 {
        self.queue.dropped_video()
    }

    #[must_use]
    pub fn dropped_audio(&self) -> u64 {
        self.queue.dropped_audio()
    }

    #[must_use]
    pub fn has_failed(&self) -> bool {
        self.queue.writer_failed.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn failure_message(&self) -> Option<String> {
        if let Some(reason) = self.queue.format_overflow_reason() {
            return Some(reason);
        }
        self.queue
            .error_detail
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn collect_clip_bookmarks(&self, end_qpc: QpcTimestamp) -> Vec<ClipBookmark> {
        let mut out = Vec::with_capacity(self.bookmarks.len());
        for entry in &self.bookmarks {
            if entry.qpc_hns >= self.v_start_qpc && entry.qpc_hns <= end_qpc {
                let offset_hns = entry
                    .qpc_hns
                    .as_hns()
                    .saturating_sub(self.v_start_qpc.as_hns())
                    .max(0);
                out.push(ClipBookmark {
                    offset_secs: offset_hns as f64 / HNS_PER_SECOND as f64,
                    label: entry.label.clone(),
                    created_label: entry.created_label.clone(),
                });
            }
        }
        out
    }

    /// Signal the background writer thread to finalize the MP4 and return its `JoinHandle`
    /// without ever blocking the capture thread (even when the bounded channel is saturated).
    pub fn stop_async(
        mut self,
        end_qpc: QpcTimestamp,
        interrupted_reason: Option<String>,
    ) -> Option<JoinHandle<()>> {
        let clip_bookmarks = self.collect_clip_bookmarks(end_qpc);
        *self
            .queue
            .stop_signal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(StopSignal {
            bookmarks: clip_bookmarks,
            interrupted_reason,
        });
        self.queue.stop_requested.store(true, Ordering::Release);
        if let Some(tx) = self.tx.take() {
            // Wake the writer immediately if space exists; if full, dropping `tx` + setting
            // `stop_requested` lets the writer drain queued packets and finalize cleanly.
            let _ = tx.try_send(RecMsg::Stop);
        }
        self.join.take()
    }

    /// Signal stop and block until the MP4 container is completely finalized and published on disk
    /// (used during graceful app exit / `Shutdown` so recordings are never left unfinalized).
    pub fn stop_sync(self, end_qpc: QpcTimestamp, interrupted_reason: Option<String>) {
        if let Some(join) = self.stop_async(end_qpc, interrupted_reason) {
            let _ = join.join();
        }
    }
}

/// Format an elapsed continuous recording duration cleanly (`MM:SS` under 1 hour, `H:MM:SS` >= 1 hour).
#[must_use]
pub fn format_rec_duration(secs: f64) -> String {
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

struct StreamingAudioTrackAligner {
    v_start_hns: i64,
    prev_end_hns: Option<i64>,
}

impl StreamingAudioTrackAligner {
    fn new(v_start_qpc: QpcTimestamp) -> Self {
        Self {
            v_start_hns: v_start_qpc.as_hns(),
            prev_end_hns: None,
        }
    }

    /// Push `pkt` to `writer` while filling any leading offset or > 42 ms mid-stream discontinuity
    /// with valid silent AAC-LC frames so multi-hour recordings stay lip-synced.
    fn push_aligned(
        &mut self,
        track_idx: usize,
        pkt: &EncodedAudioPacket,
        silent_frame: Option<&Arc<[u8]>>,
        writer: &mut StreamingMp4Writer,
    ) -> Result<(), replay_mux::MuxError> {
        let pkt_pts = pkt.pts_hns.as_hns();
        let dur = if pkt.duration_hns > 0 {
            pkt.duration_hns
        } else {
            AAC_FRAME_DURATION_HNS
        };
        // Drop audio packets captured before video frame 0.
        if pkt_pts.saturating_add(dur) <= self.v_start_hns {
            return Ok(());
        }

        if let Some(silent) = silent_frame {
            let (base_pts, min_gap) = match self.prev_end_hns {
                None => (self.v_start_hns, AAC_FRAME_DURATION_HNS),
                Some(prev_end) => (prev_end, AAC_FRAME_DURATION_HNS * 2),
            };
            let gap = pkt_pts.saturating_sub(base_pts);
            if gap >= min_gap {
                let pad_count = (gap / AAC_FRAME_DURATION_HNS).min(48 * 30) as usize;
                for i in 0..pad_count {
                    let pts = base_pts + (i as i64) * AAC_FRAME_DURATION_HNS;
                    writer.push_audio_packet(
                        track_idx,
                        &EncodedAudioPacket {
                            pts_hns: QpcTimestamp::from_hns(pts),
                            duration_hns: AAC_FRAME_DURATION_HNS,
                            data: Arc::clone(silent),
                        },
                    )?;
                }
            }
        }

        writer.push_audio_packet(track_idx, pkt)?;
        self.prev_end_hns = Some(pkt_pts.saturating_add(dur));
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn run_recorder_thread(
    rx: Receiver<RecMsg>,
    mut writer: StreamingMp4Writer,
    v_start_qpc: QpcTimestamp,
    fps_nom: u32,
    resolution: [u32; 2],
    audio_track_metas: Vec<ClipAudioTrackMeta>,
    track_count: usize,
    silent_aac_frame: Option<Arc<[u8]>>,
    clips_dir: PathBuf,
    filename: String,
    created_label: String,
    has_audio: bool,
    meta: ContinuousRecMeta,
    retention: Option<(u32, u32)>,
    status: Arc<Mutex<EngineStatus>>,
    on_toast: Option<ToastEmitFn>,
    bytes_written: Arc<AtomicU64>,
    queue: Arc<RecorderQueueState>,
    #[cfg(test)] writer_gate: Option<Arc<std::sync::Barrier>>,
) {
    #[cfg(test)]
    if let Some(gate) = writer_gate {
        gate.wait();
    }

    let mut aligners: Vec<StreamingAudioTrackAligner> = (0..track_count)
        .map(|_| StreamingAudioTrackAligner::new(v_start_qpc))
        .collect();
    let mut write_error_reason: Option<String> = None;

    loop {
        let msg = if queue.is_stop_requested() {
            match rx.try_recv() {
                Ok(m) => m,
                Err(_) => break,
            }
        } else {
            match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            }
        };
        let mut record_write_error = |stream: &str, detail: String, err: &dyn std::fmt::Display| {
            error!(error = %err, stream, "continuous recording packet write failed");
            *queue
                .error_detail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(detail.clone());
            queue.writer_failed.store(true, Ordering::Release);
            write_error_reason = Some(detail);
        };
        match msg {
            RecMsg::Video(pkt) => {
                if let Err(err) = writer.push_video_packet(&pkt) {
                    record_write_error(
                        "video",
                        format!("Disk write error during recording: {err}"),
                        &err,
                    );
                    break;
                }
                bytes_written.store(writer.bytes_written(), Ordering::Relaxed);
            }
            RecMsg::Audio { track_idx, packet } => {
                if let Some(aligner) = aligners.get_mut(track_idx) {
                    if let Err(err) = aligner.push_aligned(
                        track_idx,
                        &packet,
                        silent_aac_frame.as_ref(),
                        &mut writer,
                    ) {
                        record_write_error(
                            "audio",
                            format!("Disk write error during audio recording: {err}"),
                            &err,
                        );
                        break;
                    }
                    bytes_written.store(writer.bytes_written(), Ordering::Relaxed);
                }
            }
            RecMsg::Stop => {
                break;
            }
        }
    }

    let stop_signal = queue
        .stop_signal
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let stop_bookmarks = stop_signal
        .as_ref()
        .map(|s| s.bookmarks.clone())
        .unwrap_or_default();
    let dropped_video = queue.dropped_video();
    let dropped_audio = queue.dropped_audio();
    let interrupted_reason = write_error_reason
        .or_else(|| queue.format_overflow_reason())
        .or_else(|| stop_signal.and_then(|s| s.interrupted_reason));

    let finalize_start = Instant::now();
    let out_path = writer.final_path().to_path_buf();
    let bookmark_count = stop_bookmarks.len();

    match writer.finalize_with_outcome() {
        Ok(outcome) => {
            let summary = outcome.summary;
            if outcome.has_cleanup_warnings() {
                warn!(
                    path = %out_path.display(),
                    part_cleanup_error = ?outcome.part_cleanup_error,
                    idx_cleanup_error = ?outcome.idx_cleanup_error,
                    "continuous recording MP4 published cleanly, but temporary sidecar cleanup deferred to next startup scan"
                );
            }
            if !stop_bookmarks.is_empty()
                && let Err(err) = write_bookmarks_sidecar(&out_path, &stop_bookmarks)
            {
                warn!(error = %err, "failed to write continuous recording bookmarks sidecar");
            }
            let flush_ms = finalize_start.elapsed().as_secs_f64() * 1000.0;
            let dur_secs = summary.duration_secs();
            let size_mb = summary.bytes_written as f64 / (1024.0 * 1024.0);
            info!(
                path = %out_path.display(),
                duration_s = format_args!("{:.2}", dur_secs),
                size_mb = format_args!("{:.2}", size_mb),
                video_samples = summary.video_samples,
                audio_samples = summary.audio_samples,
                dropped_video,
                dropped_audio,
                bookmarks = bookmark_count,
                finalize_ms = format_args!("{:.1}", flush_ms),
                interrupted = ?interrupted_reason,
                "finalized continuous recording MP4"
            );

            let companion_bus = meta.companion_bus.clone();
            let clip_id = out_path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| filename.clone());
            let sidecar = ClipSidecar {
                clip_id,
                filename: filename.clone(),
                game_exe: meta.game_exe.clone(),
                game: meta.game.clone(),
                game_mode: meta.game_mode.clone(),
                map_name: meta.map_name.clone(),
                recorded_utc_ms: meta.clip_start_unix_ms,
                duration_ms: (dur_secs * 1000.0).round().max(0.0) as u64,
                size_bytes: Some(summary.bytes_written),
                audio_tracks: audio_track_metas,
                tags: Vec::new(),
                bookmarks: stop_bookmarks
                    .iter()
                    .map(|b| ClipBookmarkMeta {
                        offset_ms: (b.offset_secs * 1000.0).round().max(0.0) as u64,
                        label: b.label.clone(),
                        source: Some("manual".into()),
                    })
                    .collect(),
                match_id: meta.match_id.clone(),
                round: meta.round,
                local_agent: None,
                clock: ClipClockMeta {
                    clip_start_qpc: Some(v_start_qpc.as_hns()),
                    qpc_freq: Some(HNS_PER_SECOND),
                    clip_start_unix_ms: meta.clip_start_unix_ms,
                    fps_nom: Some(fps_nom),
                    vfr_drop_flag: Some(dropped_video > 0),
                    resolution: Some(resolution),
                },
                ..ClipSidecar::default()
            };
            if let Err(err) = write_sidecar_atomic(&clip_sidecar_path(&out_path), &sidecar) {
                warn!(error = %err, "failed to write open .wisp.json clip sidecar for recording");
            }
            if let Some(bus) = companion_bus {
                bus.publish(CompanionEvent::ClipSaved {
                    clip_path: out_path.clone(),
                    sidecar: Box::new(sidecar),
                });
            }

            let clip_meta = meta.is_present().then(|| ClipEventMeta {
                game: meta.game,
                game_exe: meta.game_exe,
                game_mode: meta.game_mode,
                map_name: meta.map_name,
                tags: Vec::new(),
                match_id: meta.match_id,
                round: meta.round,
                vrf_offset_ms: None,
                vrf_player_slot: None,
                clip_start_unix_ms: meta.clip_start_unix_ms,
                local_agent: None,
            });
            persist_clip_meta_and_run_retention(&clips_dir, &filename, clip_meta, retention);

            let mark_suffix = if bookmark_count > 0 {
                format!(" · ★{bookmark_count}")
            } else {
                String::new()
            };
            let dur_lbl = format_rec_duration(dur_secs);
            let (tone, badge, subtitle) = if let Some(ref reason) = interrupted_reason {
                (
                    ToastTone::Warning,
                    "REC SAVED (STOPPED)".to_string(),
                    format!("{filename} · {reason}"),
                )
            } else {
                (
                    ToastTone::Success,
                    "RECORDING SAVED".to_string(),
                    filename.clone(),
                )
            };
            if let Some(ref emit) = on_toast {
                emit(ToastMessage {
                    tone,
                    badge,
                    title: format!("{dur_lbl} · {size_mb:.1} MB{mark_suffix}"),
                    subtitle,
                    primary_action: Some(ToastAction {
                        label: "PLAY".to_string(),
                        path: out_path.clone(),
                    }),
                    folder_path: Some(clips_dir),
                    force_show: false,
                    duration_ms: DEFAULT_TOAST_DURATION_MS,
                });
            }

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
            st.recording_dropped_video = dropped_video;
            st.recording_dropped_audio = dropped_audio;
            if let Some(reason) = interrupted_reason {
                st.last_error = Some(reason);
            } else {
                st.last_error = None;
            }
        }
        Err(err) => {
            error!(
                error = %err,
                path = %out_path.display(),
                dropped_video,
                dropped_audio,
                "failed to finalize continuous recording MP4"
            );
            let detail = if let Some(reason) = interrupted_reason {
                format!("{reason} ({err})")
            } else {
                err.to_string()
            };
            if let Some(ref emit) = on_toast {
                emit(ToastMessage::simple(
                    ToastTone::Error,
                    "REC FAILED",
                    "Could not finalize recording",
                    detail.clone(),
                ));
            }
            let mut st = status
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.recording_dropped_video = dropped_video;
            st.recording_dropped_audio = dropped_audio;
            st.last_error = Some(format!("Continuous recording failed: {detail}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use replay_core::{AudioCodecConfig, AvcCodecConfig, LibraryMetadata};
    use replay_mux::probe_mp4_duration_secs;

    use super::*;

    #[test]
    fn formats_recording_elapsed_durations_cleanly() {
        assert_eq!(format_rec_duration(0.0), "00:00");
        assert_eq!(format_rec_duration(5.9), "00:05");
        assert_eq!(format_rec_duration(65.0), "01:05");
        assert_eq!(format_rec_duration(3661.0), "1:01:01");
    }

    #[test]
    fn continuous_session_finalizes_mp4_bookmarks_metadata_and_aligned_audio_on_stop() {
        let dir = std::env::temp_dir().join(format!("wisp-cont-rec-e2e-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let a_cfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);
        let silent: Arc<[u8]> = Arc::from([0x21_u8, 0x10, 0x04, 0x60]);
        let status = Arc::new(Mutex::new(EngineStatus::default()));
        let v_start = QpcTimestamp::from_hns(10 * HNS_PER_SECOND);

        let mut sess = ContinuousRecorderSession::start(
            dir.clone(),
            "wisp_20261214_201500_rec.mp4".into(),
            "2026-12-14 20:15:00".into(),
            v_start,
            test_video_cfg(),
            vec![StreamingAudioTrackConfig {
                label: "SoundHandler".into(),
                config: a_cfg,
            }],
            Some(silent),
            ContinuousRecMeta {
                game: Some("Valorant".into()),
                game_exe: None,
                map_name: Some("Ascent".into()),
                clip_start_unix_ms: Some(1_765_714_500_000),
                ..ContinuousRecMeta::default()
            },
            None,
            Arc::clone(&status),
            None,
        )
        .expect("start session");

        let audio_tx = sess.audio_sender().expect("audio sender");
        // Send 2 seconds of video (120 frames, 1s GOPs) + audio with a 0.25s lead gap.
        for f in 0..120_i64 {
            sess.push_video(test_video_pkt(v_start, f));
        }
        // Pre-start audio packet must be dropped cleanly, followed by aligned post-start packets.
        assert_eq!(
            audio_tx.push_audio(
                0,
                EncodedAudioPacket {
                    pts_hns: QpcTimestamp::from_hns(v_start.as_hns() - HNS_PER_SECOND),
                    duration_hns: AAC_FRAME_DURATION_HNS,
                    data: Arc::from([0xDE, 0xAD]),
                },
            ),
            RecPushResult::Queued
        );
        for i in 0..40_i64 {
            let pts =
                QpcTimestamp::from_hns(v_start.as_hns() + 2_500_000 + i * AAC_FRAME_DURATION_HNS);
            assert_eq!(
                audio_tx.push_audio(
                    0,
                    EncodedAudioPacket {
                        pts_hns: pts,
                        duration_hns: AAC_FRAME_DURATION_HNS,
                        data: Arc::from([0x21, 0x10, 0x05, 0x70]),
                    },
                ),
                RecPushResult::Queued
            );
        }
        drop(audio_tx);

        sess.push_bookmark(BookmarkEntry {
            qpc_hns: QpcTimestamp::from_hns(v_start.as_hns() + HNS_PER_SECOND),
            label: "Clutch".into(),
            created_label: "2026-12-14 20:15:01".into(),
        });

        let end_qpc = QpcTimestamp::from_hns(v_start.as_hns() + 2 * HNS_PER_SECOND);
        sess.stop_sync(end_qpc, None);

        let final_mp4 = dir.join("wisp_20261214_201500_rec.mp4");
        assert!(final_mp4.exists(), "finalized MP4 must exist on disk");
        assert!(
            replay_core::bookmarks_sidecar_path(&final_mp4).exists(),
            "bookmarks sidecar must be exported under .wisp/bookmarks/"
        );
        assert!(
            !replay_core::legacy_bookmarks_sidecar_path(&final_mp4).exists(),
            "root directory must not contain legacy .bookmarks.toml"
        );
        assert!(
            wisp_ipc::clip_sidecar_path(&final_mp4).exists(),
            "open .wisp.json sidecar must be exported under .wisp/sidecars/"
        );
        assert!(
            !wisp_ipc::legacy_clip_sidecar_path(&final_mp4).exists(),
            "root directory must not contain legacy .wisp.json"
        );
        let dur = probe_mp4_duration_secs(&final_mp4).expect("probe finalized mp4");
        assert!((dur - 2.0).abs() < 0.08, "expected ~2.0s, got {dur:.3}s");

        let lib_meta = LibraryMetadata::load(&dir);
        let clip_meta = lib_meta
            .clip_meta("wisp_20261214_201500_rec.mp4")
            .expect("library metadata persisted");
        assert_eq!(clip_meta.game.as_deref(), Some("Valorant"));
        assert_eq!(clip_meta.map_name.as_deref(), Some("Ascent"));

        let st = status.lock().unwrap();
        let saved = st.last_saved_clip.as_ref().expect("last_saved_clip set");
        assert_eq!(saved.bookmark_count, 1);
        assert!(saved.has_audio);

        let _ = fs::remove_dir_all(&dir);
    }

    fn test_video_cfg() -> VideoCodecConfig {
        VideoCodecConfig::Avc(AvcCodecConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            sps: vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        })
    }

    fn test_video_pkt(v_start: QpcTimestamp, frame: i64) -> EncodedVideoPacket {
        let step = HNS_PER_SECOND / 60;
        let ts = QpcTimestamp::from_hns(v_start.as_hns() + frame * step);
        let is_kf = frame % 60 == 0;
        EncodedVideoPacket {
            pts_hns: ts,
            dts_hns: ts,
            duration_hns: step,
            is_keyframe: is_kf,
            data: Arc::from([
                0,
                0,
                0,
                1,
                if is_kf { 0x65 } else { 0x41 },
                (frame & 0xFF) as u8,
                0xAA,
                0xBB,
            ]),
        }
    }

    fn test_audio_pkt(v_start: QpcTimestamp, idx: i64) -> EncodedAudioPacket {
        let pts = QpcTimestamp::from_hns(v_start.as_hns() + idx * AAC_FRAME_DURATION_HNS);
        EncodedAudioPacket {
            pts_hns: pts,
            duration_hns: AAC_FRAME_DURATION_HNS,
            data: Arc::from([0x21_u8, 0x10, 0x05, (idx & 0xFF) as u8]),
        }
    }

    fn run_two_session_collision_test(
        dir_tag: &str,
        first_req: (String, String),
        second_req: (String, String),
        first_gate: Option<Arc<std::sync::Barrier>>,
    ) {
        let dir = std::env::temp_dir().join(format!("{dir_tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let status = Arc::new(Mutex::new(EngineStatus::default()));
        let v_start = QpcTimestamp::from_hns(10 * HNS_PER_SECOND);

        let sess1 = ContinuousRecorderSession::start_internal(
            dir.clone(),
            first_req.0,
            first_req.1,
            v_start,
            test_video_cfg(),
            Vec::new(),
            None,
            ContinuousRecMeta::default(),
            None,
            Arc::clone(&status),
            None,
            REC_CHANNEL_CAPACITY,
            first_gate.clone(),
        )
        .expect("start recording 1");
        let path1 = sess1.final_path().to_path_buf();
        for f in 0..60_i64 {
            assert_eq!(
                sess1.push_video(test_video_pkt(v_start, f)),
                RecPushResult::Queued
            );
        }
        let jh1 = sess1
            .stop_async(
                QpcTimestamp::from_hns(v_start.as_hns() + HNS_PER_SECOND),
                None,
            )
            .expect("join handle 1");

        let sess2 = ContinuousRecorderSession::start(
            dir.clone(),
            second_req.0,
            second_req.1,
            v_start,
            test_video_cfg(),
            Vec::new(),
            None,
            ContinuousRecMeta::default(),
            None,
            Arc::clone(&status),
            None,
        )
        .expect("start recording 2");
        let path2 = sess2.final_path().to_path_buf();
        assert_ne!(
            path1, path2,
            "back-to-back recordings must get distinct collision-safe paths"
        );

        for f in 0..120_i64 {
            assert_eq!(
                sess2.push_video(test_video_pkt(v_start, f)),
                RecPushResult::Queued
            );
        }
        sess2.stop_sync(
            QpcTimestamp::from_hns(v_start.as_hns() + 2 * HNS_PER_SECOND),
            None,
        );

        if let Some(gate) = first_gate {
            gate.wait();
        }
        jh1.join().expect("join recording 1");

        assert!(path1.is_file(), "first recording must survive on disk");
        assert!(path2.is_file(), "second recording must survive on disk");
        let d1 = probe_mp4_duration_secs(&path1).expect("probe recording 1");
        let d2 = probe_mp4_duration_secs(&path2).expect("probe recording 2");
        assert!(
            (d1 - 1.0).abs() < 0.08,
            "expected ~1.0s for rec1, got {d1:.3}s"
        );
        assert!(
            (d2 - 2.0).abs() < 0.08,
            "expected ~2.0s for rec2, got {d2:.3}s"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_recordings_started_within_one_second_both_survive() {
        let req1 = crate::engine::build_clip_filename("rec");
        let req2 = crate::engine::build_clip_filename("rec");
        run_two_session_collision_test("wisp-cont-rec-same-sec", req1, req2, None);
    }

    #[test]
    fn async_finalization_cannot_overwrite_or_collide_even_with_identical_requested_filename() {
        // Recording 1 holds its `.part` and `.wispidx` open behind `gate1` while Recording 2
        // starts with the EXACT SAME requested filename.
        let gate1 = Arc::new(std::sync::Barrier::new(2));
        let req = (
            "wisp_20261215_143012_rec.mp4".to_string(),
            "2026-12-15 14:30:12".to_string(),
        );
        run_two_session_collision_test("wisp-cont-rec-async-race", req.clone(), req, Some(gate1));
    }

    struct SaturationTestFixture {
        dir: PathBuf,
        v_start: QpcTimestamp,
        status: Arc<Mutex<EngineStatus>>,
        toasts: Arc<Mutex<Vec<ToastMessage>>>,
        gate: Arc<std::sync::Barrier>,
        out_path: PathBuf,
        sess: ContinuousRecorderSession,
        audio_tx: ContinuousRecAudioSender,
    }

    impl SaturationTestFixture {
        fn start(dir_tag: &str, filename: &str, label: &str, track_labels: &[&str]) -> Self {
            let dir = std::env::temp_dir().join(format!("{dir_tag}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("mkdir");

            let a_cfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);
            let tracks = track_labels
                .iter()
                .map(|lbl| StreamingAudioTrackConfig {
                    label: (*lbl).into(),
                    config: a_cfg.clone(),
                })
                .collect();
            let status = Arc::new(Mutex::new(EngineStatus::default()));
            let toasts: Arc<Mutex<Vec<ToastMessage>>> = Arc::new(Mutex::new(Vec::new()));
            let toasts_cb = Arc::clone(&toasts);
            let on_toast: ToastEmitFn = Arc::new(move |msg| {
                toasts_cb.lock().unwrap().push(msg);
            });
            let v_start = QpcTimestamp::from_hns(10 * HNS_PER_SECOND);
            let gate = Arc::new(std::sync::Barrier::new(2));

            // Capacity 4 with writer paused at `gate` lets us deterministically saturate the channel.
            let sess = ContinuousRecorderSession::start_internal(
                dir.clone(),
                filename.into(),
                label.into(),
                v_start,
                test_video_cfg(),
                tracks,
                None,
                ContinuousRecMeta::default(),
                None,
                Arc::clone(&status),
                Some(on_toast),
                4,
                Some(Arc::clone(&gate)),
            )
            .expect("start saturation session");
            let out_path = sess.final_path().to_path_buf();
            let audio_tx = sess.audio_sender().expect("audio sender");
            Self {
                dir,
                v_start,
                status,
                toasts,
                gate,
                out_path,
                sess,
                audio_tx,
            }
        }

        fn verify_and_cleanup(
            self,
            expected_video_drops: u64,
            expected_audio_drops: u64,
            expected_substrings: &[&str],
            check_post_stop_audio: bool,
        ) {
            assert_eq!(self.sess.dropped_video(), expected_video_drops);
            assert_eq!(self.sess.dropped_audio(), expected_audio_drops);
            assert!(self.sess.has_failed(), "overflow must latch writer failure");
            let reason = self.sess.failure_message().expect("failure message set");
            for needle in expected_substrings {
                assert!(reason.contains(needle), "unexpected reason: {reason}");
            }

            // `stop_async` MUST NOT block even while the bounded channel is 100% full and the
            // writer thread is still stalled behind `gate`!
            let jh = self
                .sess
                .stop_async(
                    QpcTimestamp::from_hns(self.v_start.as_hns() + HNS_PER_SECOND),
                    Some(reason),
                )
                .expect("join handle");
            if check_post_stop_audio {
                assert_eq!(
                    self.audio_tx.push_audio(0, test_audio_pkt(self.v_start, 3)),
                    RecPushResult::Stopped
                );
            }
            drop(self.audio_tx);

            // Unblock writer so it drains the clean pre-overflow packets and finalizes.
            self.gate.wait();
            jh.join().expect("join writer");

            assert!(
                self.out_path.is_file(),
                "pre-overflow footage must still be saved"
            );
            assert!(probe_mp4_duration_secs(&self.out_path).is_ok());

            let st = self.status.lock().unwrap();
            assert_eq!(st.recording_dropped_video, expected_video_drops);
            assert_eq!(st.recording_dropped_audio, expected_audio_drops);
            let err = st
                .last_error
                .as_deref()
                .expect("last_error must surface overflow");
            for needle in expected_substrings {
                assert!(err.contains(needle), "err={err}");
            }

            let emitted = self.toasts.lock().unwrap();
            assert_eq!(emitted.len(), 1);
            assert_eq!(emitted[0].tone, ToastTone::Warning);
            assert_eq!(emitted[0].badge, "REC SAVED (STOPPED)");
            for needle in expected_substrings {
                if *needle != "overflow" {
                    assert!(
                        emitted[0].subtitle.contains(needle),
                        "subtitle={}",
                        emitted[0].subtitle
                    );
                }
            }

            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn audio_queue_saturation_tracks_drops_stops_recording_and_surfaces_error() {
        let fix = SaturationTestFixture::start(
            "wisp-cont-rec-audio-sat",
            "wisp_20261215_143100_rec.mp4",
            "2026-12-15 14:31:00",
            &["SystemSound", "Microphone"],
        );

        // Fill all 4 queue slots (2 video + 2 audio).
        assert_eq!(
            fix.sess.push_video(test_video_pkt(fix.v_start, 0)),
            RecPushResult::Queued
        );
        assert_eq!(
            fix.sess.push_video(test_video_pkt(fix.v_start, 1)),
            RecPushResult::Queued
        );
        assert_eq!(
            fix.audio_tx.push_audio(0, test_audio_pkt(fix.v_start, 0)),
            RecPushResult::Queued
        );
        assert_eq!(
            fix.audio_tx.push_audio(1, test_audio_pkt(fix.v_start, 0)),
            RecPushResult::Queued
        );
        assert!(!fix.sess.has_failed());

        // Next 3 audio pushes hit saturation -> non-blocking Overflowed, counted, failure latched.
        assert_eq!(
            fix.audio_tx.push_audio(0, test_audio_pkt(fix.v_start, 1)),
            RecPushResult::Overflowed
        );
        assert_eq!(
            fix.audio_tx.push_audio(1, test_audio_pkt(fix.v_start, 1)),
            RecPushResult::Overflowed
        );
        assert_eq!(
            fix.audio_tx.push_audio(0, test_audio_pkt(fix.v_start, 2)),
            RecPushResult::Overflowed
        );

        fix.verify_and_cleanup(0, 3, &["overflow", "3 audio"], true);
    }

    #[test]
    fn video_queue_saturation_tracks_drops_stops_recording_and_surfaces_error() {
        let fix = SaturationTestFixture::start(
            "wisp-cont-rec-video-sat",
            "wisp_20261215_143200_rec.mp4",
            "2026-12-15 14:32:00",
            &["SoundHandler"],
        );

        // Fill all 4 queue slots with video packets.
        for f in 0..4_i64 {
            assert_eq!(
                fix.sess.push_video(test_video_pkt(fix.v_start, f)),
                RecPushResult::Queued
            );
        }
        assert!(!fix.sess.has_failed());

        // Saturate with 5 extra video packets + 1 post-overflow audio packet.
        for f in 4..9_i64 {
            assert_eq!(
                fix.sess.push_video(test_video_pkt(fix.v_start, f)),
                RecPushResult::Overflowed
            );
        }
        assert_eq!(
            fix.audio_tx.push_audio(0, test_audio_pkt(fix.v_start, 0)),
            RecPushResult::Overflowed
        );

        fix.verify_and_cleanup(5, 1, &["5 video", "1 audio"], false);
    }
}
