//! Crash-safe streaming ISO BMFF / MP4 writer for Continuous Recording mode.
//!
//! Writes compressed hardware-encoded video (`H.264`, `HEVC`, `AV1`, 8-bit SDR or 10-bit HDR)
//! and 0..N independent AAC-LC audio tracks directly to `<clip>.mp4.part` in GOP-aligned
//! interleaved chunks (`ftyp` + 64-bit `mdat` + appended `moov` on stop), maintaining O(1)
//! payload RAM regardless of recording length (even multi-hour >4 GiB recordings via `co64`
//! and 64-bit `mvhd`/`tkhd`/`mdhd` v1 boxes).
//!
//! Every flushed video GOP / audio chunk (~1–2 seconds) is journaled to a compact sidecar
//! `<clip>.mp4.wispidx` AFTER the media bytes are flushed to disk, followed by a shared
//! `REC_KIND_CHECKPOINT` boundary record at every GOP+audio flush.
//! - On clean stop (or graceful app exit): flushes remaining samples + journal checkpoint,
//!   patches the 64-bit `mdat` header, appends `moov` in <20 ms with zero file re-copying,
//!   publishes `.mp4.part` to `.mp4` without deleting any existing destination file, and removes
//!   `.wispidx` ONLY after publication succeeds (preserving recoverable `.part` + `.wispidx` on
//!   any publication failure).
//! - After an unexpected hard crash / power cut: [`scan_and_recover_interrupted_recordings`]
//!   reads all verified `ENDR`-terminated records from `.wispidx`, trims recovered audio tracks
//!   to the last recovered video GOP duration so audio never outruns video, truncates any partial
//!   or out-of-range trailing bytes, patches `mdat` + appends a valid `moov`, publishes to
//!   `*_recovered.mp4`, and only then removes `.wispidx`.

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use replay_core::{
    AudioCodecConfig, Av1CodecConfig, AvcCodecConfig, EncodedAudioPacket, EncodedVideoPacket,
    HevcCodecConfig, QpcTimestamp, VideoCodecConfig, annex_b_to_avcc, annex_b_to_hvcc,
};
use tracing::warn;

use crate::{
    AAC_LC_SAMPLES_PER_FRAME, AudioTrakSpec, ChunkRun, MuxError, MuxSummary, VIDEO_TIMESCALE,
    VideoTrackDescription, VideoTrakSpec, build_audio_trak_from_tables, build_ftyp, build_mvhd,
    build_video_trak_from_tables, hns_to_ticks, validate_video_config, wrap_box,
};

/// Suffix appended to the target `.mp4` path while a continuous recording is in progress so
/// clip library scanners and storage retention ignore in-flight files.
pub const RECORDING_PART_SUFFIX: &str = ".part";
/// Crash-recovery checkpoint journal suffix written alongside `.mp4.part`.
pub const RECORDING_INDEX_SUFFIX: &str = ".wispidx";

const JOURNAL_MAGIC: &[u8; 8] = b"WISPIDX1";
const RECORD_SENTINEL: &[u8; 4] = b"ENDR";
const REC_KIND_VIDEO_CHUNK: u8 = 1;
const REC_KIND_AUDIO_CHUNK: u8 = 2;
const REC_KIND_CHECKPOINT: u8 = 3;
/// Maximum collision-retry attempts when reserving a unique recording/recovery filename.
const MAX_UNIQUE_PATH_ATTEMPTS: u32 = 1024;

/// Cap staged video bytes in RAM before forcing an intermediate `mdat` chunk flush (~4 MiB).
const MAX_PENDING_VIDEO_BYTES: usize = 4 * 1024 * 1024;
/// Flush audio chunks every ~1 second (~47 AAC frames @ 48 kHz ≈ 24 KiB).
const AUDIO_CHUNK_FLUSH_FRAMES: usize = 47;

/// Audio track descriptor supplied when opening [`StreamingMp4Writer`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StreamingAudioTrackConfig {
    pub label: String,
    pub config: AudioCodecConfig,
}

/// Outcome returned by [`StreamingMp4Writer::finalize_with_outcome`].
///
/// Whenever `Ok(StreamingFinalizeOutcome)` is returned, the final MP4 at `final_path` is durably
/// published on disk. Any non-fatal temporary-file cleanup failure after publication (for example,
/// an antivirus/indexer sharing lock on `.mp4.part` or `.mp4.wispidx`) is surfaced explicitly
/// instead of being silently ignored; startup recovery will clean up the stale hard link/journal
/// safely without duplicating or mutating the published MP4.
#[derive(Debug)]
pub struct StreamingFinalizeOutcome {
    pub summary: MuxSummary,
    /// Non-fatal error if removing the temporary `.mp4.part` link failed after `final_path` was
    /// already published.
    pub part_cleanup_error: Option<io::Error>,
    /// Non-fatal error if removing the `.mp4.wispidx` journal failed after `final_path` was
    /// already published.
    pub idx_cleanup_error: Option<io::Error>,
}

impl StreamingFinalizeOutcome {
    #[must_use]
    pub fn has_cleanup_warnings(&self) -> bool {
        self.part_cleanup_error.is_some() || self.idx_cleanup_error.is_some()
    }
}

#[derive(Debug)]
struct PublishOutcome {
    part_cleanup_error: Option<io::Error>,
}

#[derive(Clone, Copy, Debug)]
struct VideoSampleIndex {
    size: u32,
    delta_ticks: u32,
    is_keyframe: bool,
}

#[derive(Clone, Copy, Debug)]
struct AudioSampleIndex {
    size: u32,
    delta_ticks: u32,
}

#[derive(Clone, Copy, Debug)]
struct StreamChunk {
    offset: u64,
    sample_count: u32,
    byte_len: u64,
}

struct PendingVideoFrame {
    bytes: Vec<u8>,
    pts_hns: QpcTimestamp,
    duration_hns: i64,
    delta_ticks: Option<u32>,
    is_keyframe: bool,
}

struct AudioTrackState {
    label: String,
    config: AudioCodecConfig,
    pending: Vec<Vec<u8>>,
    pending_bytes: usize,
    samples: Vec<AudioSampleIndex>,
    chunks: Vec<StreamChunk>,
    duration_ticks: u64,
}

impl AudioTrackState {
    fn new(cfg: StreamingAudioTrackConfig) -> Self {
        Self {
            label: cfg.label,
            config: cfg.config,
            pending: Vec::with_capacity(AUDIO_CHUNK_FLUSH_FRAMES),
            pending_bytes: 0,
            samples: Vec::new(),
            chunks: Vec::new(),
            duration_ticks: 0,
        }
    }

    fn duration_movie_ticks(&self) -> u64 {
        let scaled = u128::from(self.duration_ticks) * u128::from(VIDEO_TIMESCALE);
        (scaled / u128::from(self.config.sample_rate.max(1))) as u64
    }
}

/// Append a string suffix to `path` (e.g. `clip.mp4` + `.part` -> `clip.mp4.part`).
#[must_use]
pub fn append_path_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Crash-safe streaming MP4 writer for Continuous Recording mode.
pub struct StreamingMp4Writer {
    final_path: PathBuf,
    part_path: PathBuf,
    idx_path: PathBuf,
    video_config: VideoCodecConfig,
    nominal_v_delta: u32,
    ftyp_len: u64,
    mdat_data_start: u64,
    mdat_cursor: u64,
    mp4_writer: Option<BufWriter<File>>,
    idx_writer: Option<BufWriter<File>>,
    pending_video: Vec<PendingVideoFrame>,
    pending_video_bytes: usize,
    video_samples: Vec<VideoSampleIndex>,
    video_keyframe_indices: Vec<u32>,
    video_chunks: Vec<StreamChunk>,
    video_duration_ticks: u64,
    audio_tracks: Vec<AudioTrackState>,
    finalized: bool,
}

impl StreamingMp4Writer {
    /// Create a new streaming MP4 recording targeting `final_mp4_path`.
    ///
    /// Writes to `<final_mp4_path>.part` and `<final_mp4_path>.wispidx` until [`Self::finalize`]
    /// publishes `final_mp4_path`. Refuses with `AlreadyExists` if `final_mp4_path`, its `.part`,
    /// or its `.wispidx` already exists so concurrent or async-finalizing recordings can never be
    /// truncated or overwritten.
    pub fn create(
        final_mp4_path: &Path,
        video_config: VideoCodecConfig,
        audio_tracks: Vec<StreamingAudioTrackConfig>,
    ) -> Result<Self, MuxError> {
        validate_video_config(&video_config)?;
        for track in &audio_tracks {
            if track.config.sample_rate == 0
                || track.config.channels == 0
                || track.config.audio_specific_config.is_empty()
            {
                return Err(MuxError::InvalidAudioConfig);
            }
        }
        if let Some(parent) = final_mp4_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        if final_mp4_path.symlink_metadata().is_ok() {
            return Err(MuxError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "refusing to overwrite existing recording {}",
                    final_mp4_path.display()
                ),
            )));
        }

        let part_path = append_path_suffix(final_mp4_path, RECORDING_PART_SUFFIX);
        let idx_path = append_path_suffix(final_mp4_path, RECORDING_INDEX_SUFFIX);

        let desc = VideoTrackDescription::Codec(video_config.clone());
        let ftyp = build_ftyp(desc.compat_brand());
        let ftyp_len = ftyp.len() as u64;
        let mdat_data_start = ftyp_len + 16;

        let part_file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&part_path)?;
        let mut mp4_writer = BufWriter::with_capacity(256 * 1024, part_file);
        if let Err(err) = (|| -> io::Result<()> {
            mp4_writer.write_all(&ftyp)?;
            // 16-byte 64-bit `mdat` header placeholder (`size = 1`, `mdat`, `largesize = 16`).
            mp4_writer.write_all(&1_u32.to_be_bytes())?;
            mp4_writer.write_all(b"mdat")?;
            mp4_writer.write_all(&16_u64.to_be_bytes())?;
            mp4_writer.flush()
        })() {
            drop(mp4_writer);
            let _ = fs::remove_file(&part_path);
            return Err(err.into());
        }

        let idx_file = match OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&idx_path)
        {
            Ok(f) => f,
            Err(err) => {
                drop(mp4_writer);
                let _ = fs::remove_file(&part_path);
                return Err(err.into());
            }
        };
        let mut idx_writer = BufWriter::with_capacity(32 * 1024, idx_file);
        if let Err(err) = (|| -> io::Result<()> {
            write_journal_header(
                &mut idx_writer,
                ftyp_len as u32,
                &video_config,
                &audio_tracks,
            )?;
            idx_writer.flush()
        })() {
            drop(idx_writer);
            drop(mp4_writer);
            let _ = fs::remove_file(&idx_path);
            let _ = fs::remove_file(&part_path);
            return Err(err.into());
        }

        let nominal_v_delta = (VIDEO_TIMESCALE / video_config.fps().max(1)).max(1);
        let tracks = audio_tracks.into_iter().map(AudioTrackState::new).collect();

        Ok(Self {
            final_path: final_mp4_path.to_path_buf(),
            part_path,
            idx_path,
            video_config,
            nominal_v_delta,
            ftyp_len,
            mdat_data_start,
            mdat_cursor: mdat_data_start,
            mp4_writer: Some(mp4_writer),
            idx_writer: Some(idx_writer),
            pending_video: Vec::with_capacity(128),
            pending_video_bytes: 0,
            video_samples: Vec::new(),
            video_keyframe_indices: Vec::new(),
            video_chunks: Vec::new(),
            video_duration_ticks: 0,
            audio_tracks: tracks,
            finalized: false,
        })
    }

    /// Create a new streaming MP4 recording targeting `preferred_final_path`, automatically
    /// retrying with `_2`, `_3`, ... suffixes using OS `create_new` collision detection if the
    /// path (or its `.part` / `.wispidx` sidecars) is already occupied.
    pub fn create_unique(
        preferred_final_path: &Path,
        video_config: VideoCodecConfig,
        audio_tracks: Vec<StreamingAudioTrackConfig>,
    ) -> Result<Self, MuxError> {
        let mut candidate = preferred_final_path.to_path_buf();
        for attempt in 1..=MAX_UNIQUE_PATH_ATTEMPTS {
            match Self::create(&candidate, video_config.clone(), audio_tracks.clone()) {
                Ok(writer) => return Ok(writer),
                Err(MuxError::Io(ref err)) if err.kind() == io::ErrorKind::AlreadyExists => {
                    candidate = numbered_mp4_path(preferred_final_path, attempt + 1);
                }
                Err(err) => return Err(err),
            }
        }
        Err(MuxError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "exhausted {MAX_UNIQUE_PATH_ATTEMPTS} unique filename attempts for {}",
                preferred_final_path.display()
            ),
        )))
    }

    #[must_use]
    pub fn final_path(&self) -> &Path {
        &self.final_path
    }

    #[must_use]
    pub fn part_path(&self) -> &Path {
        &self.part_path
    }

    #[must_use]
    pub fn idx_path(&self) -> &Path {
        &self.idx_path
    }

    #[must_use]
    pub fn bytes_written(&self) -> u64 {
        let pending_audio: usize = self.audio_tracks.iter().map(|t| t.pending_bytes).sum();
        self.mdat_cursor + self.pending_video_bytes as u64 + pending_audio as u64
    }

    #[must_use]
    pub fn duration_secs(&self) -> f64 {
        let pending_ticks: u64 = self
            .pending_video
            .iter()
            .map(|f| u64::from(f.delta_ticks.unwrap_or(self.nominal_v_delta)))
            .sum();
        (self.video_duration_ticks + pending_ticks) as f64 / f64::from(VIDEO_TIMESCALE)
    }

    #[must_use]
    pub fn video_sample_count(&self) -> usize {
        self.video_samples.len() + self.pending_video.len()
    }

    /// Append one hardware-encoded video packet to the stream.
    ///
    /// Leading non-keyframes before the first IDR are dropped so the recording always starts
    /// cleanly on a keyframe. Completed GOPs flush straight to disk + crash-recovery journal.
    pub fn push_video_packet(&mut self, pkt: &EncodedVideoPacket) -> Result<(), MuxError> {
        if self.video_samples.is_empty() && self.pending_video.is_empty() && !pkt.is_keyframe {
            return Ok(());
        }
        let sample_bytes = match &self.video_config {
            VideoCodecConfig::Avc(_) => annex_b_to_avcc(&pkt.data),
            VideoCodecConfig::Hevc(_) => annex_b_to_hvcc(&pkt.data),
            VideoCodecConfig::Av1(_) => pkt.data.to_vec(),
        };
        if sample_bytes.is_empty() {
            return Ok(());
        }

        // Compute exact presentation delta for the immediately preceding frame now that we know `pkt.pts_hns`.
        if let Some(prev) = self.pending_video.last_mut() {
            let delta_hns = pkt.pts_hns.as_hns().saturating_sub(prev.pts_hns.as_hns());
            prev.delta_ticks =
                Some(hns_to_ticks(delta_hns, VIDEO_TIMESCALE).unwrap_or(self.nominal_v_delta));
        }

        // Flush previous completed GOP (or oversized staging buffer) cleanly to disk before starting
        // the new keyframe / frame. Every frame in `pending_video` now has an exact `delta_ticks`.
        if !self.pending_video.is_empty()
            && (pkt.is_keyframe || self.pending_video_bytes >= MAX_PENDING_VIDEO_BYTES)
        {
            self.flush_pending_video_chunk(false)?;
            // Also flush any accumulated audio tracks so audio stays interleaved with video GOPs
            // and write a shared checkpoint boundary for crash recovery.
            for idx in 0..self.audio_tracks.len() {
                self.flush_pending_audio_chunk(idx)?;
            }
            self.write_journal_checkpoint()?;
        }

        self.pending_video_bytes += sample_bytes.len();
        self.pending_video.push(PendingVideoFrame {
            bytes: sample_bytes,
            pts_hns: pkt.pts_hns,
            duration_hns: pkt.duration_hns,
            delta_ticks: None,
            is_keyframe: pkt.is_keyframe,
        });
        Ok(())
    }

    /// Append one raw AAC-LC audio packet for `track_idx` (`0` = System/Mixed, `1` = Microphone).
    pub fn push_audio_packet(
        &mut self,
        track_idx: usize,
        pkt: &EncodedAudioPacket,
    ) -> Result<(), MuxError> {
        let Some(track) = self.audio_tracks.get_mut(track_idx) else {
            return Ok(());
        };
        if pkt.data.is_empty() {
            return Ok(());
        }
        track.pending_bytes += pkt.data.len();
        track.pending.push(pkt.data.to_vec());
        if track.pending.len() >= AUDIO_CHUNK_FLUSH_FRAMES {
            self.flush_pending_audio_chunk(track_idx)?;
        }
        Ok(())
    }

    fn flush_pending_video_chunk(&mut self, is_eof: bool) -> Result<(), MuxError> {
        if self.pending_video.is_empty() {
            return Ok(());
        }
        let mp4_w = self
            .mp4_writer
            .as_mut()
            .ok_or_else(|| io::Error::other("streaming MP4 handle already closed"))?;
        let chunk_offset = self.mdat_cursor;
        let mut chunk_bytes = 0_u64;
        let mut chunk_entries: Vec<VideoSampleIndex> = Vec::with_capacity(self.pending_video.len());

        for frame in self.pending_video.drain(..) {
            let delta_ticks = frame.delta_ticks.unwrap_or_else(|| {
                if is_eof && frame.duration_hns > 0 {
                    hns_to_ticks(frame.duration_hns, VIDEO_TIMESCALE)
                        .unwrap_or(self.nominal_v_delta)
                } else {
                    self.nominal_v_delta
                }
            });
            let sz = u32::try_from(frame.bytes.len()).unwrap_or(u32::MAX);
            mp4_w.write_all(&frame.bytes)?;
            chunk_bytes += frame.bytes.len() as u64;

            let sample_1based = (self.video_samples.len() + 1) as u32;
            if frame.is_keyframe {
                self.video_keyframe_indices.push(sample_1based);
            }
            let entry = VideoSampleIndex {
                size: sz,
                delta_ticks,
                is_keyframe: frame.is_keyframe,
            };
            self.video_samples.push(entry);
            self.video_duration_ticks += u64::from(delta_ticks);
            chunk_entries.push(entry);
        }
        self.pending_video_bytes = 0;

        mp4_w.flush()?;
        self.mdat_cursor += chunk_bytes;
        self.video_chunks.push(StreamChunk {
            offset: chunk_offset,
            sample_count: chunk_entries.len() as u32,
            byte_len: chunk_bytes,
        });

        if let Some(idx_w) = self.idx_writer.as_mut() {
            write_journal_video_chunk(idx_w, chunk_offset, chunk_bytes, &chunk_entries)?;
            idx_w.flush()?;
        }
        Ok(())
    }

    fn flush_pending_audio_chunk(&mut self, track_idx: usize) -> Result<(), MuxError> {
        let Some(track) = self.audio_tracks.get_mut(track_idx) else {
            return Ok(());
        };
        if track.pending.is_empty() {
            return Ok(());
        }
        let mp4_w = self
            .mp4_writer
            .as_mut()
            .ok_or_else(|| io::Error::other("streaming MP4 handle already closed"))?;
        let chunk_offset = self.mdat_cursor;
        let mut chunk_bytes = 0_u64;
        let mut chunk_entries: Vec<AudioSampleIndex> = Vec::with_capacity(track.pending.len());

        for frame in track.pending.drain(..) {
            let sz = u32::try_from(frame.len()).unwrap_or(u32::MAX);
            mp4_w.write_all(&frame)?;
            chunk_bytes += frame.len() as u64;
            let entry = AudioSampleIndex {
                size: sz,
                delta_ticks: AAC_LC_SAMPLES_PER_FRAME,
            };
            track.samples.push(entry);
            track.duration_ticks += u64::from(AAC_LC_SAMPLES_PER_FRAME);
            chunk_entries.push(entry);
        }
        track.pending_bytes = 0;

        mp4_w.flush()?;
        self.mdat_cursor += chunk_bytes;
        track.chunks.push(StreamChunk {
            offset: chunk_offset,
            sample_count: chunk_entries.len() as u32,
            byte_len: chunk_bytes,
        });

        if let Some(idx_w) = self.idx_writer.as_mut() {
            write_journal_audio_chunk(
                idx_w,
                track_idx as u8,
                chunk_offset,
                chunk_bytes,
                &chunk_entries,
            )?;
            idx_w.flush()?;
        }
        Ok(())
    }

    fn write_journal_checkpoint(&mut self) -> Result<(), MuxError> {
        if let Some(idx_w) = self.idx_writer.as_mut() {
            write_journal_checkpoint_record(
                idx_w,
                self.mdat_cursor,
                self.video_duration_ticks,
                self.video_chunks.len() as u32,
            )?;
            idx_w.flush()?;
        }
        Ok(())
    }

    /// Flush remaining buffered samples, write the final journal checkpoint, sync & close
    /// `.wispidx` (without deleting it), patch the 64-bit `mdat` header, append `moov`, and sync
    /// & close `.mp4.part` ready for publication.
    fn write_final_container_and_sync(&mut self) -> Result<MuxSummary, MuxError> {
        self.finalized = true;
        self.flush_pending_video_chunk(true)?;
        for idx in 0..self.audio_tracks.len() {
            self.flush_pending_audio_chunk(idx)?;
        }

        if self.video_samples.is_empty() {
            drop(self.mp4_writer.take());
            drop(self.idx_writer.take());
            let _ = fs::remove_file(&self.part_path);
            let _ = fs::remove_file(&self.idx_path);
            return Err(MuxError::EmptyStream);
        }

        self.write_journal_checkpoint()?;

        // Flush, sync, and close the journal handle WITHOUT deleting `.wispidx`. If publication
        // fails or the system crashes before publication completes, both `.part` and `.wispidx`
        // remain intact for automatic startup recovery.
        if let Some(mut idx_w) = self.idx_writer.take() {
            idx_w.flush()?;
            let idx_file = idx_w.into_inner().map_err(io::IntoInnerError::into_error)?;
            idx_file.sync_data()?;
        }

        let mut mp4_w = self
            .mp4_writer
            .take()
            .ok_or_else(|| io::Error::other("streaming MP4 handle already closed"))?;
        mp4_w.flush()?;
        let mut file = mp4_w.into_inner().map_err(io::IntoInnerError::into_error)?;

        let summary = write_moov_and_patch_mdat(
            &mut file,
            self.ftyp_len,
            self.mdat_data_start,
            self.mdat_cursor,
            &self.video_config,
            &self.video_samples,
            &self.video_keyframe_indices,
            &self.video_chunks,
            self.video_duration_ticks,
            &self.audio_tracks,
        )?;
        file.sync_data()?;
        drop(file);
        Ok(summary)
    }

    /// Flush remaining buffered samples, patch the 64-bit `mdat` header, append the standard
    /// `moov` atom, publish `final_path` without overwriting any existing destination, and delete
    /// the temporary `.part` link and crash-recovery `.wispidx` journal ONLY after publication
    /// succeeds.
    ///
    /// Returns [`StreamingFinalizeOutcome`] so callers can explicitly observe any non-fatal
    /// post-publication cleanup warning while still treating the published recording as saved.
    pub fn finalize_with_outcome(self) -> Result<StreamingFinalizeOutcome, MuxError> {
        self.finalize_with_cleanup_ops(remove_temp_file_with_retry, remove_temp_file_with_retry)
    }

    fn finalize_with_cleanup_ops<FPart, FIdx>(
        mut self,
        remove_part: FPart,
        mut remove_idx: FIdx,
    ) -> Result<StreamingFinalizeOutcome, MuxError>
    where
        FPart: FnMut(&Path) -> io::Result<()>,
        FIdx: FnMut(&Path) -> io::Result<()>,
    {
        let summary = self.write_final_container_and_sync()?;

        // Publish `.mp4.part` -> `.mp4` first; keep `.wispidx` on disk if publication fails!
        let publish = publish_part_to_final_with(&self.part_path, &self.final_path, remove_part)?;
        if let Some(ref err) = publish.part_cleanup_error {
            warn!(
                part = %self.part_path.display(),
                final_path = %self.final_path.display(),
                error = %err,
                "published continuous recording MP4, but failed to remove temporary .part link; startup recovery will clean it up"
            );
        }

        let idx_cleanup_error = match remove_idx(&self.idx_path) {
            Ok(()) => None,
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => {
                warn!(
                    idx = %self.idx_path.display(),
                    final_path = %self.final_path.display(),
                    error = %err,
                    "published continuous recording MP4, but failed to remove .wispidx journal; startup recovery will clean it up"
                );
                Some(err)
            }
        };

        Ok(StreamingFinalizeOutcome {
            summary,
            part_cleanup_error: publish.part_cleanup_error,
            idx_cleanup_error,
        })
    }

    /// Flush remaining buffered samples, patch the 64-bit `mdat` header, append the standard
    /// `moov` atom, publish `final_path` without overwriting any existing destination, and delete
    /// the crash-recovery journal ONLY after publication succeeds.
    pub fn finalize(self) -> Result<MuxSummary, MuxError> {
        self.finalize_with_outcome().map(|out| out.summary)
    }

    /// Discard an in-progress recording and delete its `.part` and `.wispidx` files.
    pub fn abort(mut self) {
        self.finalized = true;
        drop(self.mp4_writer.take());
        drop(self.idx_writer.take());
        let _ = fs::remove_file(&self.part_path);
        let _ = fs::remove_file(&self.idx_path);
    }
}

impl Drop for StreamingMp4Writer {
    fn drop(&mut self) {
        if !self.finalized {
            if let Some(w) = self.mp4_writer.as_mut() {
                let _ = w.flush();
            }
            if let Some(w) = self.idx_writer.as_mut() {
                let _ = w.flush();
            }
        }
    }
}

/// Recover an interrupted recording from its `<name>.mp4.part` and `<name>.mp4.wispidx` pair
/// (left behind after an unexpected crash or power cut) into a valid playable `final_mp4_path`.
///
/// Returns `Ok(None)` (and removes the empty orphan files) if zero full video chunks had been
/// committed before the crash.
pub fn recover_interrupted_recording(
    part_path: &Path,
    idx_path: &Path,
    final_mp4_path: &Path,
) -> Result<Option<MuxSummary>, MuxError> {
    // Guard against crashing right after `hard_link(part, final)` and before `.part` removal:
    // never truncate/rewrite `part_path` in place when `final_mp4_path` already hard-links to it.
    if already_published_from_part(final_mp4_path, part_path) {
        cleanup_published_leftovers(final_mp4_path, part_path, idx_path);
        return Ok(None);
    }

    let part_len = fs::metadata(part_path)?.len();
    let idx_file = File::open(idx_path)?;
    let mut reader = BufReader::new(idx_file);

    let (ftyp_len, video_config, audio_cfgs) = match read_journal_header(&mut reader) {
        Ok(h) => h,
        Err(_) => {
            let _ = fs::remove_file(part_path);
            let _ = fs::remove_file(idx_path);
            return Ok(None);
        }
    };
    let mdat_data_start = u64::from(ftyp_len) + 16;
    if part_len < mdat_data_start {
        let _ = fs::remove_file(part_path);
        let _ = fs::remove_file(idx_path);
        return Ok(None);
    }

    let mut video_samples: Vec<VideoSampleIndex> = Vec::new();
    let mut video_keyframes: Vec<u32> = Vec::new();
    let mut video_chunks: Vec<StreamChunk> = Vec::new();
    let mut video_duration_ticks = 0_u64;
    let mut audio_tracks: Vec<AudioTrackState> =
        audio_cfgs.into_iter().map(AudioTrackState::new).collect();

    loop {
        let mut hdr = [0_u8; 22];
        match reader.read_exact(&mut hdr) {
            Ok(()) => {}
            Err(_) => break,
        }
        let rec_kind = hdr[0];
        let track_idx = hdr[1] as usize;
        let offset = u64::from_le_bytes(hdr[2..10].try_into().unwrap());
        let chunk_bytes = u64::from_le_bytes(hdr[10..18].try_into().unwrap());
        let sample_count = u32::from_le_bytes(hdr[18..22].try_into().unwrap()) as usize;

        match rec_kind {
            REC_KIND_VIDEO_CHUNK => {
                let Some(raw) = read_verified_journal_chunk(
                    &mut reader,
                    offset,
                    chunk_bytes,
                    sample_count,
                    9,
                    mdat_data_start,
                    part_len,
                ) else {
                    break;
                };
                let mut sum_sizes = 0_u64;
                let mut parsed = Vec::with_capacity(sample_count);
                for i in 0..sample_count {
                    let base = i * 9;
                    let size = u32::from_le_bytes(raw[base..base + 4].try_into().unwrap());
                    let delta_ticks =
                        u32::from_le_bytes(raw[base + 4..base + 8].try_into().unwrap()).max(1);
                    let is_keyframe = (raw[base + 8] & 1) != 0;
                    sum_sizes += u64::from(size);
                    parsed.push(VideoSampleIndex {
                        size,
                        delta_ticks,
                        is_keyframe,
                    });
                }
                if sum_sizes != chunk_bytes {
                    break;
                }
                for s in parsed {
                    let sample_1based = (video_samples.len() + 1) as u32;
                    if s.is_keyframe {
                        video_keyframes.push(sample_1based);
                    }
                    video_duration_ticks += u64::from(s.delta_ticks);
                    video_samples.push(s);
                }
                video_chunks.push(StreamChunk {
                    offset,
                    sample_count: sample_count as u32,
                    byte_len: chunk_bytes,
                });
            }
            REC_KIND_AUDIO_CHUNK => {
                let Some(raw) = read_verified_journal_chunk(
                    &mut reader,
                    offset,
                    chunk_bytes,
                    sample_count,
                    8,
                    mdat_data_start,
                    part_len,
                ) else {
                    break;
                };
                let Some(track) = audio_tracks.get_mut(track_idx) else {
                    break;
                };
                let mut sum_sizes = 0_u64;
                let mut parsed = Vec::with_capacity(sample_count);
                for i in 0..sample_count {
                    let base = i * 8;
                    let size = u32::from_le_bytes(raw[base..base + 4].try_into().unwrap());
                    let delta_ticks =
                        u32::from_le_bytes(raw[base + 4..base + 8].try_into().unwrap()).max(1);
                    sum_sizes += u64::from(size);
                    parsed.push(AudioSampleIndex { size, delta_ticks });
                }
                if sum_sizes != chunk_bytes {
                    break;
                }
                for s in parsed {
                    track.duration_ticks += u64::from(s.delta_ticks);
                    track.samples.push(s);
                }
                track.chunks.push(StreamChunk {
                    offset,
                    sample_count: sample_count as u32,
                    byte_len: chunk_bytes,
                });
            }
            REC_KIND_CHECKPOINT => {
                let mut sentinel = [0_u8; 4];
                if reader.read_exact(&mut sentinel).is_err() {
                    break;
                }
                if &sentinel != RECORD_SENTINEL {
                    break;
                }
                let committed_mdat_end = offset;
                let ckpt_video_ticks = chunk_bytes;
                let ckpt_video_chunks = sample_count;
                if committed_mdat_end < mdat_data_start
                    || committed_mdat_end > part_len
                    || ckpt_video_ticks > video_duration_ticks
                    || ckpt_video_chunks > video_chunks.len()
                {
                    break;
                }
            }
            _ => break,
        }
    }
    drop(reader);

    if video_samples.is_empty() {
        let _ = fs::remove_file(part_path);
        let _ = fs::remove_file(idx_path);
        return Ok(None);
    }

    // Enforce the A/V recovery cutoff using the total duration of all verified video chunks
    // (`REC_KIND_CHECKPOINT` validates GOP+audio flush integrity without discarding a committed
    // video GOP if a crash occurred immediately before its trailing checkpoint record was written).
    // Discard any independently journaled audio samples or chunks extending past `video_duration_ticks`,
    // then recompute `max_committed_end` strictly from surviving video + audio chunks.
    for track in &mut audio_tracks {
        trim_audio_track_to_video_duration(track, video_duration_ticks);
    }
    let mut max_committed_end = mdat_data_start;
    for chunk in &video_chunks {
        max_committed_end = max_committed_end.max(chunk.offset.saturating_add(chunk.byte_len));
    }
    for track in &audio_tracks {
        for chunk in &track.chunks {
            max_committed_end = max_committed_end.max(chunk.offset.saturating_add(chunk.byte_len));
        }
    }

    let mut file = OpenOptions::new().read(true).write(true).open(part_path)?;
    // Truncate any uncommitted partial write or discarded trailing audio beyond the last verified
    // surviving chunk.
    file.set_len(max_committed_end)?;
    let summary = write_moov_and_patch_mdat(
        &mut file,
        u64::from(ftyp_len),
        mdat_data_start,
        max_committed_end,
        &video_config,
        &video_samples,
        &video_keyframes,
        &video_chunks,
        video_duration_ticks,
        &audio_tracks,
    )?;
    file.sync_data()?;
    drop(file);

    // Publish first and delete the recovery journal ONLY after publication succeeds.
    let publish =
        publish_part_to_final_with(part_path, final_mp4_path, remove_temp_file_with_retry)?;
    if let Some(ref err) = publish.part_cleanup_error {
        warn!(
            part = %part_path.display(),
            final_path = %final_mp4_path.display(),
            error = %err,
            "published recovered MP4, but failed to remove temporary .part link; next startup scan will retry"
        );
    }
    if let Err(err) = remove_temp_file_with_retry(idx_path) {
        warn!(
            idx = %idx_path.display(),
            final_path = %final_mp4_path.display(),
            error = %err,
            "published recovered MP4, but failed to remove .wispidx journal; next startup scan will retry"
        );
    }
    Ok(Some(summary))
}

/// Scan `clips_dir` on startup for orphaned `<clip>.mp4.part` + `<clip>.mp4.wispidx` pairs left
/// behind by a prior hard crash or power cut, and finalize each into `<clip>_recovered.mp4`.
///
/// Recognizes post-publish crash windows (both after `hard_link(part, final)` prior to `.part`
/// unlink, and after `.part` unlink prior to `.wispidx` cleanup) by checking file identity so
/// already-published recordings are cleaned up without creating duplicate `*_recovered.mp4` files
/// while unrelated pre-existing files remain untouched.
pub fn scan_and_recover_interrupted_recordings(clips_dir: &Path) -> Vec<(PathBuf, MuxSummary)> {
    let Ok(entries) = fs::read_dir(clips_dir) else {
        return Vec::new();
    };
    let mut recovered = Vec::new();
    for entry in entries.flatten() {
        let entry_path = entry.path();
        let Some(fname) = entry_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        // Clean up a stale `.wispidx` left behind if the process crashed right after `.mp4.part`
        // was already published to `.mp4` and `.part` was removed, before `.wispidx` deletion ran.
        if let Some(base_mp4) = fname.strip_suffix(RECORDING_INDEX_SUFFIX)
            && base_mp4.ends_with(".mp4")
        {
            let base_path = clips_dir.join(base_mp4);
            let part_path = append_path_suffix(&base_path, RECORDING_PART_SUFFIX);
            if !part_path.exists() && base_path.is_file() {
                let _ = fs::remove_file(&entry_path);
            }
            continue;
        }

        let Some(base_mp4) = fname.strip_suffix(RECORDING_PART_SUFFIX) else {
            continue;
        };
        if !base_mp4.ends_with(".mp4") {
            continue;
        }
        let part_path = &entry_path;
        let base_path = clips_dir.join(base_mp4);
        let idx_path = append_path_suffix(&base_path, RECORDING_INDEX_SUFFIX);

        // Crash window immediately after `hard_link(part_path, final_path)` succeeded and before
        // `remove_file(part_path)` / `.wispidx` cleanup ran: `base_path` is already the finalized
        // MP4 sharing the exact same underlying file identity. Clean up the duplicate `.part` link
        // and stale `.wispidx` without touching `base_path` or creating a duplicate `_recovered.mp4`.
        if already_published_from_part(&base_path, part_path) {
            cleanup_published_leftovers(&base_path, part_path, &idx_path);
            continue;
        }

        if !idx_path.is_file() {
            continue;
        }

        let stem = base_mp4.strip_suffix(".mp4").unwrap_or(base_mp4);
        let mut target = clips_dir.join(format!("{stem}_recovered.mp4"));
        let mut suffix = 2_u32;
        let mut already_recovered = false;
        for _ in 0..MAX_UNIQUE_PATH_ATTEMPTS {
            while target.symlink_metadata().is_ok() {
                // Also recognize a crash right after `hard_link(part, <stem>_recovered*.mp4)`
                // during an earlier startup recovery pass.
                if already_published_from_part(&target, part_path) {
                    cleanup_published_leftovers(&target, part_path, &idx_path);
                    already_recovered = true;
                    break;
                }
                target = clips_dir.join(format!("{stem}_recovered_{suffix}.mp4"));
                suffix += 1;
            }
            if already_recovered {
                break;
            }
            match recover_interrupted_recording(part_path, &idx_path, &target) {
                Ok(Some(summary)) => {
                    recovered.push((target, summary));
                    break;
                }
                Ok(None) => break,
                Err(MuxError::Io(ref err)) if err.kind() == io::ErrorKind::AlreadyExists => {
                    target = clips_dir.join(format!("{stem}_recovered_{suffix}.mp4"));
                    suffix += 1;
                }
                Err(_) => break,
            }
        }
    }
    recovered
}

#[allow(clippy::too_many_arguments)]
fn write_moov_and_patch_mdat(
    file: &mut File,
    ftyp_len: u64,
    mdat_data_start: u64,
    mdat_end: u64,
    video_config: &VideoCodecConfig,
    video_samples: &[VideoSampleIndex],
    video_keyframes: &[u32],
    video_chunks: &[StreamChunk],
    video_duration_ticks: u64,
    audio_tracks: &[AudioTrackState],
) -> Result<MuxSummary, MuxError> {
    let total_mdat_payload = mdat_end.saturating_sub(mdat_data_start);

    // Patch the 16-byte 64-bit `mdat` box size at `ftyp_len`.
    file.seek(SeekFrom::Start(ftyp_len))?;
    file.write_all(&1_u32.to_be_bytes())?;
    file.write_all(b"mdat")?;
    file.write_all(&(16_u64 + total_mdat_payload).to_be_bytes())?;

    let active_audio: Vec<&AudioTrackState> = audio_tracks
        .iter()
        .filter(|t| !t.samples.is_empty())
        .collect();
    let mut movie_duration = video_duration_ticks;
    for a in &active_audio {
        movie_duration = movie_duration.max(a.duration_movie_ticks());
    }

    let use_co64 = mdat_end > u64::from(u32::MAX);
    let desc = VideoTrackDescription::Codec(video_config.clone());
    let moov = build_streaming_moov(
        &desc,
        video_samples,
        video_keyframes,
        video_chunks,
        video_duration_ticks,
        &active_audio,
        movie_duration,
        use_co64,
    );

    file.seek(SeekFrom::Start(mdat_end))?;
    file.write_all(&moov)?;
    file.flush()?;

    let audio_sample_total: usize = active_audio.iter().map(|a| a.samples.len()).sum();
    Ok(MuxSummary {
        bytes_written: mdat_end + moov.len() as u64,
        video_samples: video_samples.len(),
        audio_samples: audio_sample_total,
        keyframes: video_keyframes.len(),
        duration_ticks: movie_duration,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_streaming_moov(
    video_desc: &VideoTrackDescription,
    v_samples: &[VideoSampleIndex],
    v_keyframes: &[u32],
    v_chunks: &[StreamChunk],
    v_duration: u64,
    audio_tracks: &[&AudioTrackState],
    movie_duration: u64,
    use_co64: bool,
) -> Vec<u8> {
    let next_track_id = 2 + audio_tracks.len() as u32;
    let mut p = Vec::new();
    p.extend_from_slice(&build_mvhd(movie_duration, next_track_id));
    p.extend_from_slice(&build_streaming_video_trak(
        video_desc,
        v_samples,
        v_keyframes,
        v_chunks,
        v_duration,
        use_co64,
    ));
    let multi_audio = audio_tracks.len() > 1;
    for (idx, a) in audio_tracks.iter().enumerate() {
        let track_id = 2 + idx as u32;
        let is_primary = idx == 0;
        let esds_bitrate_bps = if multi_audio && is_primary {
            a.config.bitrate_bps.max(192_000).saturating_add(8_000)
        } else {
            a.config.bitrate_bps
        };
        p.extend_from_slice(&build_streaming_audio_trak(
            track_id,
            a,
            use_co64,
            is_primary,
            multi_audio,
            esds_bitrate_bps,
        ));
    }
    wrap_box(b"moov", &p)
}

fn read_verified_journal_chunk(
    reader: &mut BufReader<File>,
    offset: u64,
    chunk_bytes: u64,
    sample_count: usize,
    entry_stride: usize,
    mdat_data_start: u64,
    part_len: u64,
) -> Option<Vec<u8>> {
    if sample_count == 0 || sample_count > 100_000 {
        return None;
    }
    let chunk_end = offset.checked_add(chunk_bytes)?;
    let mut raw = vec![0_u8; sample_count * entry_stride + 4];
    reader.read_exact(&mut raw).ok()?;
    if &raw[raw.len() - 4..] != RECORD_SENTINEL {
        return None;
    }
    if offset < mdat_data_start || chunk_end > part_len {
        return None;
    }
    Some(raw)
}

fn stream_chunks_to_runs_and_offsets(chunks: &[StreamChunk]) -> (Vec<ChunkRun>, Vec<u64>) {
    let runs = chunks
        .iter()
        .map(|c| ChunkRun {
            sample_count: c.sample_count,
            byte_len: c.byte_len,
        })
        .collect();
    let offsets = chunks.iter().map(|c| c.offset).collect();
    (runs, offsets)
}

fn build_streaming_video_trak(
    video_desc: &VideoTrackDescription,
    samples: &[VideoSampleIndex],
    keyframes: &[u32],
    chunks: &[StreamChunk],
    duration: u64,
    use_co64: bool,
) -> Vec<u8> {
    let (chunk_runs, chunk_offsets) = stream_chunks_to_runs_and_offsets(chunks);
    build_video_trak_from_tables(
        &VideoTrakSpec {
            video_desc,
            keyframe_indices: keyframes,
            chunks: &chunk_runs,
            chunk_offsets: &chunk_offsets,
            duration,
            initial_delay_ticks: 0,
            use_co64,
        },
        samples.iter().map(|s| s.delta_ticks),
        samples.iter().map(|s| s.size),
    )
}

fn build_streaming_audio_trak(
    track_id: u32,
    audio: &AudioTrackState,
    use_co64: bool,
    is_primary: bool,
    multi_audio: bool,
    esds_bitrate_bps: u32,
) -> Vec<u8> {
    let (chunk_runs, chunk_offsets) = stream_chunks_to_runs_and_offsets(&audio.chunks);
    let tkhd_flags = if is_primary { 0x0000_0003 } else { 0x0000_0002 };
    let alternate_group = if multi_audio { 1 } else { 0 };
    build_audio_trak_from_tables(
        &AudioTrakSpec {
            track_id,
            label: &audio.label,
            config: &audio.config,
            chunks: &chunk_runs,
            chunk_offsets: &chunk_offsets,
            duration_ticks: audio.duration_ticks,
            duration_movie_ticks: audio.duration_movie_ticks(),
            use_co64,
            tkhd_flags,
            alternate_group,
            esds_bitrate_bps,
        },
        audio.samples.iter().map(|s| s.delta_ticks),
        audio.samples.iter().map(|s| s.size),
    )
}

fn numbered_mp4_path(base: &Path, suffix: u32) -> PathBuf {
    let file_name = base
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("recording.mp4");
    let next_name = if let Some(stem) = file_name.strip_suffix(".mp4") {
        format!("{stem}_{suffix}.mp4")
    } else {
        format!("{file_name}_{suffix}")
    };
    match base.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(next_name),
        _ => PathBuf::from(next_name),
    }
}

fn audio_ticks_within_video(audio_ticks: u64, sample_rate: u32, video_duration_ticks: u64) -> bool {
    u128::from(audio_ticks) * u128::from(VIDEO_TIMESCALE)
        <= u128::from(video_duration_ticks) * u128::from(sample_rate.max(1))
}

/// Discard any audio samples/chunks whose cumulative duration exceeds `video_duration_ticks`.
///
/// Trims both whole trailing chunks and the tail of a boundary-straddling chunk in place so the
/// surviving `chunks` offsets remain valid contiguous prefixes inside `mdat`.
fn trim_audio_track_to_video_duration(track: &mut AudioTrackState, video_duration_ticks: u64) {
    let sample_rate = track.config.sample_rate.max(1);
    let mut kept_samples: Vec<AudioSampleIndex> = Vec::with_capacity(track.samples.len());
    let mut kept_chunks: Vec<StreamChunk> = Vec::with_capacity(track.chunks.len());
    let mut cum_ticks = 0_u64;
    let mut sample_cursor = 0_usize;

    for chunk in &track.chunks {
        let count = chunk.sample_count as usize;
        let end = sample_cursor.saturating_add(count).min(track.samples.len());
        let slice = &track.samples[sample_cursor..end];
        sample_cursor = end;

        let mut chunk_kept_count = 0_u32;
        let mut chunk_kept_bytes = 0_u64;
        let mut hit_cutoff = false;

        for &sample in slice {
            let next_ticks = cum_ticks.saturating_add(u64::from(sample.delta_ticks));
            if !audio_ticks_within_video(next_ticks, sample_rate, video_duration_ticks) {
                hit_cutoff = true;
                break;
            }
            cum_ticks = next_ticks;
            chunk_kept_count += 1;
            chunk_kept_bytes += u64::from(sample.size);
            kept_samples.push(sample);
        }

        if chunk_kept_count > 0 {
            kept_chunks.push(StreamChunk {
                offset: chunk.offset,
                sample_count: chunk_kept_count,
                byte_len: chunk_kept_bytes,
            });
        }
        if hit_cutoff {
            break;
        }
    }

    track.samples = kept_samples;
    track.chunks = kept_chunks;
    track.duration_ticks = cum_ticks;
}

#[cfg(unix)]
fn is_same_hard_linked_file(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let ma = fs::symlink_metadata(a)?;
    let mb = fs::symlink_metadata(b)?;
    if !ma.is_file() || !mb.is_file() {
        return Ok(false);
    }
    Ok(ma.dev() == mb.dev() && ma.ino() == mb.ino() && ma.nlink() >= 2)
}

#[cfg(windows)]
fn is_same_hard_linked_file(a: &Path, b: &Path) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[repr(C)]
    struct ByHandleFileInformation {
        dw_file_attributes: u32,
        ft_creation_time: FileTime,
        ft_last_access_time: FileTime,
        ft_last_write_time: FileTime,
        dw_volume_serial_number: u32,
        n_file_size_high: u32,
        n_file_size_low: u32,
        n_number_of_links: u32,
        n_file_index_high: u32,
        n_file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }

    fn query_info(file: &File) -> io::Result<ByHandleFileInformation> {
        let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
        // SAFETY: `file` is a valid open Win32 handle and `info` points to aligned writable
        // storage matching `BY_HANDLE_FILE_INFORMATION`.
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `GetFileInformationByHandle` succeeded and initialized `info`.
        Ok(unsafe { info.assume_init() })
    }

    let ma = fs::symlink_metadata(a)?;
    let mb = fs::symlink_metadata(b)?;
    if !ma.is_file() || !mb.is_file() {
        return Ok(false);
    }
    // Keep both handles open simultaneously so Windows guarantees file indices remain stable.
    let fa = File::open(a)?;
    let fb = File::open(b)?;
    let ia = query_info(&fa)?;
    let ib = query_info(&fb)?;
    let non_zero_id =
        ia.dw_volume_serial_number != 0 || ia.n_file_index_high != 0 || ia.n_file_index_low != 0;
    Ok(non_zero_id
        && ia.n_number_of_links >= 2
        && ia.dw_volume_serial_number == ib.dw_volume_serial_number
        && ia.n_file_index_high == ib.n_file_index_high
        && ia.n_file_index_low == ib.n_file_index_low)
}

#[cfg(not(any(unix, windows)))]
fn is_same_hard_linked_file(_a: &Path, _b: &Path) -> io::Result<bool> {
    Ok(false)
}

/// Returns `true` ONLY when `published_mp4` and `part_path` are hard links to the exact same
/// underlying file AND `published_mp4` already has a valid finalized MP4 `moov` header.
///
/// Uniquely identifies a crash between `hard_link(part_path, final_path)` and `.part` removal,
/// while returning `false` for any unrelated pre-existing file (even with identical bytes).
fn already_published_from_part(published_mp4: &Path, part_path: &Path) -> bool {
    is_same_hard_linked_file(published_mp4, part_path).unwrap_or(false)
        && crate::probe_mp4_duration_secs(published_mp4).is_ok()
}

fn is_hard_link_unsupported(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::Unsupported {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_INVALID_FUNCTION (1), ERROR_NOT_SUPPORTED (50) on exFAT / FAT32 / some SMB shares.
        matches!(err.raw_os_error(), Some(1 | 50))
    }
    #[cfg(not(windows))]
    {
        // EPERM (1) on vfat/exfat FUSE mounts, EOPNOTSUPP / ENOTSUP (95 on Linux, 45 on macOS).
        matches!(err.raw_os_error(), Some(1 | 45 | 95))
    }
}

fn is_transient_cleanup_error(err: &io::Error) -> bool {
    if err.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
        // from transient antivirus/search-indexer handles on newly published files.
        matches!(err.raw_os_error(), Some(5 | 32 | 33))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn remove_temp_file_with_retry_using<F>(
    path: &Path,
    retry_delays: &[Duration],
    mut remove_fn: F,
) -> io::Result<()>
where
    F: FnMut(&Path) -> io::Result<()>,
{
    let mut attempt = 0_usize;
    loop {
        match remove_fn(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) if attempt < retry_delays.len() && is_transient_cleanup_error(&err) => {
                let delay = retry_delays[attempt];
                attempt += 1;
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn remove_temp_file_with_retry(path: &Path) -> io::Result<()> {
    const RETRY_DELAYS: [Duration; 3] = [
        Duration::from_millis(10),
        Duration::from_millis(25),
        Duration::from_millis(50),
    ];
    remove_temp_file_with_retry_using(path, &RETRY_DELAYS, |p| fs::remove_file(p))
}

fn cleanup_published_leftovers(published_mp4: &Path, part_path: &Path, idx_path: &Path) {
    if let Err(err) = remove_temp_file_with_retry(part_path) {
        warn!(
            published = %published_mp4.display(),
            part = %part_path.display(),
            error = %err,
            "failed to remove stale hard-linked .part leftover during startup recovery"
        );
    }
    if let Err(err) = remove_temp_file_with_retry(idx_path) {
        warn!(
            published = %published_mp4.display(),
            idx = %idx_path.display(),
            error = %err,
            "failed to remove stale .wispidx leftover during startup recovery"
        );
    }
}

/// Publish `part_path` to `final_path` without ever deleting or overwriting an existing
/// destination file.
///
/// Uses atomic `hard_link` + unlink of `part_path` so an occupied `final_path` fails atomically
/// with `AlreadyExists` while leaving both the existing `final_path` and the recoverable
/// `.part` + `.wispidx` files untouched. If unlinking `part_path` fails after `hard_link`
/// already succeeded, `final_path` is preserved and the cleanup error is returned explicitly in
/// [`PublishOutcome::part_cleanup_error`] rather than being silently ignored.
///
/// Falls back to `fs::rename` only when `final_path` does not exist and the underlying filesystem
/// does not support hard links (e.g. exFAT / FAT32).
fn publish_part_to_final_with<F>(
    part_path: &Path,
    final_path: &Path,
    mut remove_part: F,
) -> io::Result<PublishOutcome>
where
    F: FnMut(&Path) -> io::Result<()>,
{
    match fs::hard_link(part_path, final_path) {
        Ok(()) => {
            let part_cleanup_error = match remove_part(part_path) {
                Ok(()) => None,
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => Some(err),
            };
            Ok(PublishOutcome { part_cleanup_error })
        }
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
        Err(err) => {
            if final_path.symlink_metadata().is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "refusing to overwrite existing destination {}",
                        final_path.display()
                    ),
                ));
            }
            if is_hard_link_unsupported(&err) {
                fs::rename(part_path, final_path)?;
                Ok(PublishOutcome {
                    part_cleanup_error: None,
                })
            } else {
                Err(err)
            }
        }
    }
}

// ── Binary Crash-Recovery Journal Serialization ──────────────────────────────────────────────

fn write_u32_bytes<W: Write>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    w.write_all(&(bytes.len() as u32).to_le_bytes())?;
    w.write_all(bytes)
}

fn read_u32_bytes<R: Read>(r: &mut R, max_len: usize) -> io::Result<Vec<u8>> {
    let mut len_b = [0_u8; 4];
    r.read_exact(&mut len_b)?;
    let len = u32::from_le_bytes(len_b) as usize;
    if len > max_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "journal field exceeds max length",
        ));
    }
    let mut buf = vec![0_u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn write_journal_header<W: Write>(
    w: &mut W,
    ftyp_len: u32,
    video_config: &VideoCodecConfig,
    audio_tracks: &[StreamingAudioTrackConfig],
) -> io::Result<()> {
    w.write_all(JOURNAL_MAGIC)?;
    w.write_all(&ftyp_len.to_le_bytes())?;
    match video_config {
        VideoCodecConfig::Avc(c) => {
            w.write_all(&[1_u8])?;
            w.write_all(&c.width.to_le_bytes())?;
            w.write_all(&c.height.to_le_bytes())?;
            w.write_all(&c.fps.to_le_bytes())?;
            w.write_all(&[0_u8])?;
            write_u32_bytes(w, &c.sps)?;
            write_u32_bytes(w, &c.pps)?;
        }
        VideoCodecConfig::Hevc(c) => {
            w.write_all(&[2_u8])?;
            w.write_all(&c.width.to_le_bytes())?;
            w.write_all(&c.height.to_le_bytes())?;
            w.write_all(&c.fps.to_le_bytes())?;
            w.write_all(&[u8::from(c.hdr_10bit)])?;
            write_u32_bytes(w, &c.vps)?;
            write_u32_bytes(w, &c.sps)?;
            write_u32_bytes(w, &c.pps)?;
        }
        VideoCodecConfig::Av1(c) => {
            w.write_all(&[3_u8])?;
            w.write_all(&c.width.to_le_bytes())?;
            w.write_all(&c.height.to_le_bytes())?;
            w.write_all(&c.fps.to_le_bytes())?;
            w.write_all(&[u8::from(c.hdr_10bit)])?;
            write_u32_bytes(w, &c.seq_header_obu)?;
        }
    }

    let count = u8::try_from(audio_tracks.len()).unwrap_or(u8::MAX);
    w.write_all(&[count])?;
    for track in audio_tracks.iter().take(usize::from(count)) {
        let lbl = track.label.as_bytes();
        w.write_all(&(lbl.len().min(usize::from(u16::MAX)) as u16).to_le_bytes())?;
        w.write_all(&lbl[..lbl.len().min(usize::from(u16::MAX))])?;
        w.write_all(&track.config.sample_rate.to_le_bytes())?;
        w.write_all(&track.config.channels.to_le_bytes())?;
        w.write_all(&track.config.bitrate_bps.to_le_bytes())?;
        let asc = &track.config.audio_specific_config;
        w.write_all(&(asc.len().min(usize::from(u16::MAX)) as u16).to_le_bytes())?;
        w.write_all(&asc[..asc.len().min(usize::from(u16::MAX))])?;
    }
    Ok(())
}

fn read_journal_header<R: Read>(
    r: &mut R,
) -> io::Result<(u32, VideoCodecConfig, Vec<StreamingAudioTrackConfig>)> {
    let mut magic = [0_u8; 8];
    r.read_exact(&mut magic)?;
    if &magic != JOURNAL_MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid journal magic",
        ));
    }
    let mut ftyp_b = [0_u8; 4];
    r.read_exact(&mut ftyp_b)?;
    let ftyp_len = u32::from_le_bytes(ftyp_b);

    let mut v_hdr = [0_u8; 14];
    r.read_exact(&mut v_hdr)?;
    let codec_tag = v_hdr[0];
    let width = u32::from_le_bytes(v_hdr[1..5].try_into().unwrap());
    let height = u32::from_le_bytes(v_hdr[5..9].try_into().unwrap());
    let fps = u32::from_le_bytes(v_hdr[9..13].try_into().unwrap());
    let hdr_10bit = v_hdr[13] != 0;

    let video_config = match codec_tag {
        1 => VideoCodecConfig::Avc(AvcCodecConfig {
            width,
            height,
            fps,
            sps: read_u32_bytes(r, 64 * 1024)?,
            pps: read_u32_bytes(r, 64 * 1024)?,
        }),
        2 => VideoCodecConfig::Hevc(HevcCodecConfig {
            width,
            height,
            fps,
            hdr_10bit,
            vps: read_u32_bytes(r, 64 * 1024)?,
            sps: read_u32_bytes(r, 64 * 1024)?,
            pps: read_u32_bytes(r, 64 * 1024)?,
        }),
        3 => VideoCodecConfig::Av1(Av1CodecConfig {
            width,
            height,
            fps,
            hdr_10bit,
            seq_header_obu: read_u32_bytes(r, 64 * 1024)?,
        }),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown codec tag in journal",
            ));
        }
    };

    let mut count_b = [0_u8; 1];
    r.read_exact(&mut count_b)?;
    let count = usize::from(count_b[0]);
    let mut audio_tracks = Vec::with_capacity(count);
    for _ in 0..count {
        let mut lbl_len_b = [0_u8; 2];
        r.read_exact(&mut lbl_len_b)?;
        let lbl_len = usize::from(u16::from_le_bytes(lbl_len_b));
        let mut lbl_bytes = vec![0_u8; lbl_len];
        r.read_exact(&mut lbl_bytes)?;
        let label = String::from_utf8_lossy(&lbl_bytes).into_owned();

        let mut a_hdr = [0_u8; 12];
        r.read_exact(&mut a_hdr)?;
        let sample_rate = u32::from_le_bytes(a_hdr[0..4].try_into().unwrap());
        let channels = u16::from_le_bytes(a_hdr[4..6].try_into().unwrap());
        let bitrate_bps = u32::from_le_bytes(a_hdr[6..10].try_into().unwrap());
        let asc_len = usize::from(u16::from_le_bytes(a_hdr[10..12].try_into().unwrap()));
        let mut asc = vec![0_u8; asc_len];
        r.read_exact(&mut asc)?;

        audio_tracks.push(StreamingAudioTrackConfig {
            label,
            config: AudioCodecConfig {
                sample_rate,
                channels,
                bitrate_bps,
                audio_specific_config: asc,
            },
        });
    }

    Ok((ftyp_len, video_config, audio_tracks))
}

fn write_journal_video_chunk<W: Write>(
    w: &mut W,
    offset: u64,
    chunk_bytes: u64,
    entries: &[VideoSampleIndex],
) -> io::Result<()> {
    w.write_all(&[REC_KIND_VIDEO_CHUNK, 0])?;
    w.write_all(&offset.to_le_bytes())?;
    w.write_all(&chunk_bytes.to_le_bytes())?;
    w.write_all(&(entries.len() as u32).to_le_bytes())?;
    for e in entries {
        w.write_all(&e.size.to_le_bytes())?;
        w.write_all(&e.delta_ticks.to_le_bytes())?;
        w.write_all(&[u8::from(e.is_keyframe)])?;
    }
    w.write_all(RECORD_SENTINEL)
}

fn write_journal_audio_chunk<W: Write>(
    w: &mut W,
    track_idx: u8,
    offset: u64,
    chunk_bytes: u64,
    entries: &[AudioSampleIndex],
) -> io::Result<()> {
    w.write_all(&[REC_KIND_AUDIO_CHUNK, track_idx])?;
    w.write_all(&offset.to_le_bytes())?;
    w.write_all(&chunk_bytes.to_le_bytes())?;
    w.write_all(&(entries.len() as u32).to_le_bytes())?;
    for e in entries {
        w.write_all(&e.size.to_le_bytes())?;
        w.write_all(&e.delta_ticks.to_le_bytes())?;
    }
    w.write_all(RECORD_SENTINEL)
}

fn write_journal_checkpoint_record<W: Write>(
    w: &mut W,
    committed_mdat_end: u64,
    video_duration_ticks: u64,
    video_chunk_count: u32,
) -> io::Result<()> {
    w.write_all(&[REC_KIND_CHECKPOINT, 0])?;
    w.write_all(&committed_mdat_end.to_le_bytes())?;
    w.write_all(&video_duration_ticks.to_le_bytes())?;
    w.write_all(&video_chunk_count.to_le_bytes())?;
    w.write_all(RECORD_SENTINEL)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use replay_core::HNS_PER_SECOND;

    use super::*;
    use crate::{extract_mp4_audio_tracks, probe_mp4_duration_secs, trim_mp4_lossless};

    fn test_avc_cfg() -> VideoCodecConfig {
        VideoCodecConfig::Avc(AvcCodecConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            sps: vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        })
    }

    fn mk_v_pkt(frame: i64, is_keyframe: bool) -> EncodedVideoPacket {
        let step = HNS_PER_SECOND / 60;
        let ts = QpcTimestamp::from_hns(frame * step);
        let nal = if is_keyframe { 0x65_u8 } else { 0x41_u8 };
        EncodedVideoPacket {
            pts_hns: ts,
            dts_hns: ts,
            duration_hns: step,
            is_keyframe,
            data: Arc::from([0, 0, 0, 1, nal, (frame & 0xFF) as u8, 0xAA, 0xBB]),
        }
    }

    fn mk_a_pkt(idx: i64, tag: u8) -> EncodedAudioPacket {
        let step = (1024 * HNS_PER_SECOND) / 48_000;
        EncodedAudioPacket {
            pts_hns: QpcTimestamp::from_hns(idx * step),
            duration_hns: step,
            data: Arc::from([0x21, 0x10, tag, (idx & 0xFF) as u8]),
        }
    }

    #[test]
    fn streams_multi_track_av_mp4_and_roundtrips_with_probe_and_lossless_trimmer() {
        let dir = std::env::temp_dir().join(format!("wisp-stream-av-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let final_mp4 = dir.join("wisp_20261214_200000_rec.mp4");
        let trimmed_mp4 = dir.join("trimmed.mp4");

        let a_cfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);
        let mut writer = StreamingMp4Writer::create(
            &final_mp4,
            test_avc_cfg(),
            vec![
                StreamingAudioTrackConfig {
                    label: "SystemSound".into(),
                    config: a_cfg.clone(),
                },
                StreamingAudioTrackConfig {
                    label: "Microphone".into(),
                    config: a_cfg,
                },
            ],
        )
        .expect("create streaming writer");

        // Leading non-keyframes before first IDR are cleanly discarded.
        writer
            .push_video_packet(&mk_v_pkt(0, false))
            .expect("drop pre-idr");
        assert_eq!(writer.video_sample_count(), 0);

        // Stream 3 seconds (180 frames, 1s GOPs = 3 keyframes) + 2 interleaved audio tracks.
        for f in 0..180_i64 {
            writer
                .push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                .expect("push video");
            if f % 2 == 0 {
                writer
                    .push_audio_packet(0, &mk_a_pkt(f / 2, 0xA0))
                    .expect("push sys audio");
                writer
                    .push_audio_packet(1, &mk_a_pkt(f / 2, 0xB0))
                    .expect("push mic audio");
            }
        }

        // While recording, only `.part` and `.wispidx` exist (never half-written `.mp4`).
        assert!(!final_mp4.exists());
        assert!(writer.part_path().exists());

        let summary = writer.finalize().expect("finalize streaming mp4");
        assert!(final_mp4.exists());
        assert!(!append_path_suffix(&final_mp4, RECORDING_PART_SUFFIX).exists());
        assert!(!append_path_suffix(&final_mp4, RECORDING_INDEX_SUFFIX).exists());
        assert_eq!(summary.video_samples, 180);
        assert_eq!(summary.keyframes, 3);
        assert_eq!(summary.audio_samples, 180); // 90 per track * 2 tracks
        assert!((summary.duration_secs() - 3.0).abs() < 0.05);

        let probed = probe_mp4_duration_secs(&final_mp4).expect("probe finalized mp4");
        assert!((probed - 3.0).abs() < 0.05);

        let trim = trim_mp4_lossless(&final_mp4, &trimmed_mp4, 1.0, 2.5).expect("trim ok");
        assert_eq!(trim.audio_tracks, 2);
        assert!(trim.video_samples >= 80);

        let extracted =
            extract_mp4_audio_tracks(&final_mp4, 0.0, 2.0).expect("extract audio tracks");
        assert_eq!(extracted.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovers_playable_trimmable_mp4_after_simulated_hard_crash_and_truncated_write() {
        let dir = std::env::temp_dir().join(format!("wisp-stream-crash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let final_mp4 = dir.join("wisp_20261214_200500_rec.mp4");
        let part_path = append_path_suffix(&final_mp4, RECORDING_PART_SUFFIX);
        let idx_path = append_path_suffix(&final_mp4, RECORDING_INDEX_SUFFIX);

        let a_cfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);
        {
            let mut writer = StreamingMp4Writer::create(
                &final_mp4,
                test_avc_cfg(),
                vec![StreamingAudioTrackConfig {
                    label: "SoundHandler".into(),
                    config: a_cfg,
                }],
            )
            .expect("create streaming writer");

            // Push 2 full 1-second GOPs + 20 frames of a 3rd uncommitted GOP, then DROP without finalize!
            for f in 0..140_i64 {
                writer
                    .push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                    .expect("push video");
                if f % 2 == 0 {
                    writer
                        .push_audio_packet(0, &mk_a_pkt(f / 2, 0xCC))
                        .expect("push audio");
                }
            }
            // Simulate hard crash (no `finalize()` call).
        }

        assert!(!final_mp4.exists());
        assert!(part_path.exists());
        assert!(idx_path.exists());

        // Simulate power-loss torn writes appended to both `.part` and `.wispidx`.
        {
            let mut pf = OpenOptions::new().append(true).open(&part_path).unwrap();
            pf.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02]).unwrap();
            let mut jf = OpenOptions::new().append(true).open(&idx_path).unwrap();
            jf.write_all(&[REC_KIND_VIDEO_CHUNK, 0, 0x11, 0x22, 0x33])
                .unwrap();
        }

        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert_eq!(recovered.len(), 1);
        let (rec_path, sum) = &recovered[0];
        assert!(rec_path.exists());
        assert!(!part_path.exists());
        assert!(!idx_path.exists());
        // Both committed 60-frame GOPs (120 frames = 2.0s) must be recovered intact!
        assert_eq!(sum.video_samples, 120);
        assert_eq!(sum.keyframes, 2);
        assert!(sum.audio_samples > 0);
        assert!((sum.duration_secs() - 2.0).abs() < 0.05);

        let probed = probe_mp4_duration_secs(rec_path).expect("probe recovered mp4");
        assert!((probed - 2.0).abs() < 0.05);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn streams_and_recovers_hevc_10bit_hdr_and_av1_recordings() {
        let dir = std::env::temp_dir().join(format!("wisp-stream-codecs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let step = HNS_PER_SECOND / 60;
        let hevc_mp4 = dir.join("hevc_hdr_rec.mp4");
        let hevc_cfg = VideoCodecConfig::Hevc(HevcCodecConfig {
            width: 2560,
            height: 1440,
            fps: 60,
            hdr_10bit: true,
            vps: vec![0x40, 0x01, 0x0C, 0x01],
            sps: vec![0x42, 0x01, 0x01, 0x02],
            pps: vec![0x44, 0x01, 0xC1, 0x72],
        });
        let mut hw = StreamingMp4Writer::create(&hevc_mp4, hevc_cfg, Vec::new()).expect("hevc");
        for f in 0..60_i64 {
            let ts = QpcTimestamp::from_hns(f * step);
            hw.push_video_packet(&EncodedVideoPacket {
                pts_hns: ts,
                dts_hns: ts,
                duration_hns: step,
                is_keyframe: f % 30 == 0,
                data: Arc::from([0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB]),
            })
            .expect("push hevc");
        }
        let hsum = hw.finalize().expect("finalize hevc");
        assert_eq!(hsum.video_samples, 60);
        assert!((probe_mp4_duration_secs(&hevc_mp4).expect("probe hevc") - 1.0).abs() < 0.05);

        let av1_mp4 = dir.join("av1_rec.mp4");
        let av1_cfg = VideoCodecConfig::Av1(Av1CodecConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            hdr_10bit: false,
            seq_header_obu: vec![0x0A, 0x04, 0x00, 0x00, 0x00, 0x00],
        });
        {
            let mut aw = StreamingMp4Writer::create(&av1_mp4, av1_cfg, Vec::new()).expect("av1");
            for f in 0..65_i64 {
                let ts = QpcTimestamp::from_hns(f * step);
                aw.push_video_packet(&EncodedVideoPacket {
                    pts_hns: ts,
                    dts_hns: ts,
                    duration_hns: step,
                    is_keyframe: f % 30 == 0,
                    data: Arc::from([0x0A, 0x04, 0x00, 0x00, 0x00, 0x00, 0x32, 0x02, 0x10, 0x42]),
                })
                .expect("push av1");
            }
            // Drop without finalize to verify AV1 crash recovery too.
        }
        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].1.video_samples, 60);
        assert!((probe_mp4_duration_secs(&recovered[0].0).expect("probe av1") - 1.0).abs() < 0.05);

        let _ = fs::remove_dir_all(&dir);
    }

    fn create_seeded_av_writer(
        final_mp4: &Path,
        audio_fill: u8,
    ) -> (StreamingMp4Writer, PathBuf, PathBuf) {
        let a_cfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);
        let mut writer = StreamingMp4Writer::create(
            final_mp4,
            test_avc_cfg(),
            vec![StreamingAudioTrackConfig {
                label: "SoundHandler".into(),
                config: a_cfg,
            }],
        )
        .expect("create streaming writer");

        let part_path = writer.part_path().to_path_buf();
        let idx_path = writer.idx_path().to_path_buf();

        for f in 0..120_i64 {
            writer
                .push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                .expect("push video");
            if f % 2 == 0 {
                writer
                    .push_audio_packet(0, &mk_a_pkt(f / 2, audio_fill))
                    .expect("push audio");
            }
        }
        (writer, part_path, idx_path)
    }

    #[test]
    fn finalize_preserves_existing_destination_and_recoverable_journal_on_publication_failure() {
        let dir = std::env::temp_dir().join(format!(
            "wisp-stream-pub-fail-existing-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let final_mp4 = dir.join("wisp_20261215_143012_rec.mp4");
        let (writer, part_path, idx_path) = create_seeded_av_writer(&final_mp4, 0xA1);

        // Simulate a pre-existing valid recording appearing at `final_mp4` before publication.
        let sentinel = b"PREEXISTING_VALID_RECORDING_SENTINEL";
        fs::write(&final_mp4, sentinel).expect("write preexisting destination");

        let err = writer
            .finalize()
            .expect_err("publication must fail rather than overwrite existing file");
        match err {
            MuxError::Io(io_err) => assert_eq!(io_err.kind(), io::ErrorKind::AlreadyExists),
            other => panic!("expected AlreadyExists I/O error, got {other:?}"),
        }

        // Existing destination must NEVER have been deleted or modified.
        assert_eq!(
            fs::read(&final_mp4).expect("read existing final"),
            sentinel,
            "existing final recording must remain untouched"
        );
        // Both `.part` and `.wispidx` must remain intact for automatic startup recovery.
        assert!(part_path.is_file(), ".part must be preserved on failure");
        assert!(idx_path.is_file(), ".wispidx must be preserved on failure");

        // Next startup recovery pass must recover the full 2.0s recording into `*_recovered.mp4`.
        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert_eq!(recovered.len(), 1);
        let (rec_path, sum) = &recovered[0];
        assert_ne!(rec_path, &final_mp4);
        assert!(rec_path.is_file());
        assert!(!part_path.exists());
        assert!(!idx_path.exists());
        assert_eq!(sum.video_samples, 120);
        assert!((probe_mp4_duration_secs(rec_path).expect("probe recovered") - 2.0).abs() < 0.05);
        assert_eq!(
            fs::read(&final_mp4).expect("read existing final after recovery"),
            sentinel
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn publication_failure_when_destination_is_directory_preserves_part_and_journal_and_recovers() {
        let dir =
            std::env::temp_dir().join(format!("wisp-stream-pub-fail-dir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let final_mp4 = dir.join("wisp_20261215_143015_rec.mp4");
        let mut writer =
            StreamingMp4Writer::create(&final_mp4, test_avc_cfg(), Vec::new()).expect("create");
        let part_path = writer.part_path().to_path_buf();
        let idx_path = writer.idx_path().to_path_buf();

        for f in 0..90_i64 {
            writer
                .push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                .expect("push video");
        }

        // Create a directory at `final_mp4` so publication fails on both Windows and Linux.
        fs::create_dir(&final_mp4).expect("mkdir blocking destination");

        assert!(
            writer.finalize().is_err(),
            "publication must fail when destination is a directory"
        );
        assert!(final_mp4.is_dir(), "blocking directory must not be removed");
        assert!(part_path.is_file(), ".part must stay recoverable");
        assert!(idx_path.is_file(), ".wispidx must stay recoverable");

        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert_eq!(recovered.len(), 1);
        let (rec_path, sum) = &recovered[0];
        assert_eq!(sum.video_samples, 90);
        assert!((probe_mp4_duration_secs(rec_path).expect("probe recovered") - 1.5).abs() < 0.05);
        assert!(!part_path.exists());
        assert!(!idx_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_window_after_publish_before_idx_cleanup_preserves_final_mp4() {
        let dir = std::env::temp_dir().join(format!(
            "wisp-stream-post-publish-crash-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let final_mp4 = dir.join("wisp_20261215_143020_rec.mp4");
        let mut writer =
            StreamingMp4Writer::create(&final_mp4, test_avc_cfg(), Vec::new()).expect("create");
        for f in 0..60_i64 {
            writer
                .push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                .expect("push video");
        }
        writer.finalize().expect("finalize");
        assert!(final_mp4.is_file());

        // Simulate a power cut in the tiny window AFTER `.mp4` was published and `.part` unlinked,
        // right BEFORE `.wispidx` deletion ran.
        let stale_idx = append_path_suffix(&final_mp4, RECORDING_INDEX_SUFFIX);
        fs::write(&stale_idx, JOURNAL_MAGIC).expect("write stale idx");

        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert!(recovered.is_empty(), "must not emit duplicate recovery");
        assert!(final_mp4.is_file(), "published MP4 must remain intact");
        assert!(!stale_idx.exists(), "stale .wispidx should be cleaned up");
        assert!((probe_mp4_duration_secs(&final_mp4).expect("probe") - 1.0).abs() < 0.05);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_unique_avoids_overwriting_existing_or_in_flight_recording() {
        let dir = std::env::temp_dir().join(format!("wisp-stream-unique-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let base_mp4 = dir.join("wisp_20261215_143030_rec.mp4");
        let mut w1 =
            StreamingMp4Writer::create(&base_mp4, test_avc_cfg(), Vec::new()).expect("create w1");

        // Direct `create` on the exact same in-flight path must fail with AlreadyExists.
        match StreamingMp4Writer::create(&base_mp4, test_avc_cfg(), Vec::new()) {
            Err(MuxError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists),
            Ok(_) => panic!("expected AlreadyExists when .part is in flight"),
            Err(other) => panic!("expected AlreadyExists, got {other:?}"),
        }

        // `create_unique` must pick a distinct path (`_2.mp4`) without touching `w1`'s `.part`.
        let mut w2 = StreamingMp4Writer::create_unique(&base_mp4, test_avc_cfg(), Vec::new())
            .expect("create_unique w2");
        assert_ne!(w1.final_path(), w2.final_path());
        assert_ne!(w1.part_path(), w2.part_path());

        for f in 0..60_i64 {
            w1.push_video_packet(&mk_v_pkt(f, f % 60 == 0)).unwrap();
        }
        for f in 0..120_i64 {
            w2.push_video_packet(&mk_v_pkt(f, f % 60 == 0)).unwrap();
        }
        let p1 = w1.final_path().to_path_buf();
        let p2 = w2.final_path().to_path_buf();
        w1.finalize().expect("finalize w1");
        w2.finalize().expect("finalize w2");

        assert!((probe_mp4_duration_secs(&p1).unwrap() - 1.0).abs() < 0.05);
        assert!((probe_mp4_duration_secs(&p2).unwrap() - 2.0).abs() < 0.05);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_recovery_discards_audio_committed_beyond_last_video_gop() {
        let dir =
            std::env::temp_dir().join(format!("wisp-stream-av-cutoff-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let final_mp4 = dir.join("wisp_20261215_143045_rec.mp4");
        let part_path = append_path_suffix(&final_mp4, RECORDING_PART_SUFFIX);
        let idx_path = append_path_suffix(&final_mp4, RECORDING_INDEX_SUFFIX);
        let a_cfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);
        let a_step = (1024 * HNS_PER_SECOND) / 48_000;

        {
            let mut writer = StreamingMp4Writer::create(
                &final_mp4,
                test_avc_cfg(),
                vec![
                    StreamingAudioTrackConfig {
                        label: "SystemSound".into(),
                        config: a_cfg.clone(),
                    },
                    StreamingAudioTrackConfig {
                        label: "Microphone".into(),
                        config: a_cfg,
                    },
                ],
            )
            .expect("create streaming writer");

            // Push 2 full 1-second video GOPs (frames 0..120 = 2.000s) + keyframe at frame 120
            // (which flushes GOP 2 + checkpoint at 2.000s) + 10 uncommitted frames of GOP 3.
            for f in 0..130_i64 {
                writer
                    .push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                    .expect("push video");
            }

            // Now push ~5.0 seconds of audio (235 AAC frames = 5 independent audio chunk flushes)
            // on BOTH audio tracks WITHOUT flushing another video GOP, then drop (hard crash)!
            for i in 0..235_i64 {
                let mut sys_payload = vec![0xA0_u8; 256];
                sys_payload[0] = (i & 0xFF) as u8;
                let mut mic_payload = vec![0xB0_u8; 256];
                mic_payload[0] = (i & 0xFF) as u8;
                writer
                    .push_audio_packet(
                        0,
                        &EncodedAudioPacket {
                            pts_hns: QpcTimestamp::from_hns(i * a_step),
                            duration_hns: a_step,
                            data: Arc::from(sys_payload),
                        },
                    )
                    .expect("push sys audio");
                writer
                    .push_audio_packet(
                        1,
                        &EncodedAudioPacket {
                            pts_hns: QpcTimestamp::from_hns(i * a_step),
                            duration_hns: a_step,
                            data: Arc::from(mic_payload),
                        },
                    )
                    .expect("push mic audio");
            }
            // Drop without finalize to simulate power loss with audio committed way past video.
        }

        assert!(part_path.is_file());
        assert!(idx_path.is_file());
        let pre_recovery_part_len = fs::metadata(&part_path).unwrap().len();

        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert_eq!(recovered.len(), 1);
        let (rec_path, sum) = &recovered[0];
        assert!(rec_path.is_file());
        assert!(!part_path.exists());
        assert!(!idx_path.exists());

        // Recovered video is exactly 2 full 1-second GOPs (120 frames = 2.000s).
        let expected_video_secs = 2.0_f64;
        assert_eq!(sum.video_samples, 120);
        assert_eq!(sum.keyframes, 2);
        assert!(
            (sum.duration_secs() - expected_video_secs).abs() < 0.01,
            "movie duration must match recovered video (~2.0s), not 5.0s audio; got {:.4}s",
            sum.duration_secs()
        );

        let probed = probe_mp4_duration_secs(rec_path).expect("probe recovered mp4");
        assert!(
            probed <= expected_video_secs + 0.001 && (probed - expected_video_secs).abs() < 0.01,
            "probed MP4 duration must not exceed recovered video duration (got {probed:.4}s)"
        );

        // Verify EACH recovered audio track was trimmed to <= recovered video duration (<= 2.0s),
        // while keeping all in-range audio samples up to the 2.0s cutoff (93 frames = 1.984s).
        let tracks =
            extract_mp4_audio_tracks(rec_path, 0.0, 60.0).expect("extract recovered audio");
        assert_eq!(tracks.len(), 2);
        for track in &tracks {
            let track_secs =
                (track.samples.len() as f64 * f64::from(AAC_LC_SAMPLES_PER_FRAME)) / 48_000.0;
            assert!(
                track_secs <= expected_video_secs + 1e-6,
                "track {} audio duration ({track_secs:.4}s) exceeded recovered video ({expected_video_secs:.4}s)",
                track.label
            );
            assert!(
                track_secs >= 1.95,
                "track {} should retain in-range audio up to 2.0s cutoff (got {track_secs:.4}s)",
                track.label
            );
            assert_eq!(track.samples.len(), 93);
        }

        // Verify the recovered file physically truncated the trailing 3s of out-of-range audio
        // chunks from `.part` before appending `moov`, and remains losslessly trimmable.
        let recovered_len = fs::metadata(rec_path).unwrap().len();
        assert!(
            recovered_len < pre_recovery_part_len,
            "expected trailing out-of-range audio chunks to be truncated (recovered={recovered_len}B vs pre_recovery_part={pre_recovery_part_len}B)"
        );
        let trimmed = dir.join("trimmed_recovered.mp4");
        let trim = trim_mp4_lossless(rec_path, &trimmed, 0.0, 1.5).expect("trim recovered mp4");
        assert_eq!(trim.audio_tracks, 2);
        assert!(trim.video_samples >= 60);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crash_window_after_hard_link_before_part_cleanup_avoids_duplicate_recovery() {
        let dir = std::env::temp_dir().join(format!(
            "wisp-stream-hardlink-crash-window-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let final_mp4 = dir.join("wisp_20261215_150000_rec.mp4");
        let (mut writer, part_path, idx_path) = create_seeded_av_writer(&final_mp4, 0xC1);

        // Execute finalization up through `moov` + `sync_data`, then perform ONLY step 1 of
        // `publish_part_to_final` (`hard_link(part, final)`) and stop before `remove_file(part)`
        // and `.wispidx` deletion to simulate an exact mid-publication crash.
        let summary = writer
            .write_final_container_and_sync()
            .expect("write finalized container");
        assert_eq!(summary.video_samples, 120);
        fs::hard_link(&part_path, &final_mp4).expect("hard_link part -> final");

        assert!(final_mp4.is_file());
        assert!(part_path.is_file());
        assert!(idx_path.is_file());
        assert!(
            is_same_hard_linked_file(&final_mp4, &part_path).expect("hard link identity"),
            "final and part must share underlying file identity right after hard_link"
        );
        let published_bytes = fs::read(&final_mp4).expect("read published mp4");

        // Startup recovery must recognize the already-published recording, clean up the leftover
        // `.part` hard link and `.wispidx`, preserve `final_mp4` byte-for-byte, and NOT create any
        // duplicate `*_recovered.mp4`.
        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert!(
            recovered.is_empty(),
            "already-published hard-linked recording must not emit a duplicate recovery"
        );
        assert!(
            final_mp4.is_file(),
            "published final MP4 must remain intact"
        );
        assert!(
            !part_path.exists(),
            "stale .part hard link must be cleaned up"
        );
        assert!(!idx_path.exists(), "stale .wispidx must be cleaned up");
        assert_eq!(
            fs::read(&final_mp4).expect("read final mp4 after scan"),
            published_bytes,
            "published final MP4 bytes must not be modified or truncated"
        );
        assert!((probe_mp4_duration_secs(&final_mp4).expect("probe final") - 2.0).abs() < 0.05);

        let dir_files: Vec<String> = fs::read_dir(&dir)
            .expect("read_dir")
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        assert_eq!(
            dir_files,
            vec!["wisp_20261215_150000_rec.mp4".to_string()],
            "no duplicate *_recovered.mp4 or orphan sidecars may remain"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unrelated_preexisting_valid_mp4_is_preserved_and_part_recovers_separately() {
        let dir =
            std::env::temp_dir().join(format!("wisp-stream-unrelated-dest-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        // First create a genuine, valid, playable 1.0s MP4 (e.g. a previous recording) at another
        // path, then stage a brand-new 2.0s recording targeting `final_mp4`.
        let existing_src = dir.join("preexisting_1s.mp4");
        {
            let mut prev = StreamingMp4Writer::create(&existing_src, test_avc_cfg(), Vec::new())
                .expect("create prev");
            for f in 0..60_i64 {
                prev.push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                    .expect("push prev");
            }
            prev.finalize().expect("finalize prev");
        }
        let existing_bytes = fs::read(&existing_src).expect("read preexisting valid mp4");

        let final_mp4 = dir.join("wisp_20261215_150100_rec.mp4");
        let mut writer =
            StreamingMp4Writer::create(&final_mp4, test_avc_cfg(), Vec::new()).expect("create");
        let part_path = writer.part_path().to_path_buf();
        let idx_path = writer.idx_path().to_path_buf();
        for f in 0..120_i64 {
            writer
                .push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                .expect("push video");
        }

        // Place an unrelated valid MP4 (distinct file identity, NOT hard-linked) at `final_mp4`.
        fs::rename(&existing_src, &final_mp4).expect("place unrelated preexisting mp4");
        assert!(
            !is_same_hard_linked_file(&final_mp4, &part_path).expect("distinct file check"),
            "unrelated destination must not be mistaken for a hard link to .part"
        );
        // Even an exact byte-for-byte copy (separate file identity) must return false.
        let byte_copy = dir.join("byte_copy.tmp");
        fs::copy(&part_path, &byte_copy).expect("copy part");
        assert!(
            !is_same_hard_linked_file(&byte_copy, &part_path).expect("copy identity check"),
            "copied file with identical bytes must not match hard-link identity"
        );
        fs::remove_file(&byte_copy).expect("remove byte copy");

        // Publication must fail with AlreadyExists without deleting `final_mp4`.
        match writer.finalize() {
            Err(MuxError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::AlreadyExists),
            other => panic!("expected AlreadyExists on unrelated destination, got {other:?}"),
        }
        assert!(part_path.is_file());
        assert!(idx_path.is_file());
        assert_eq!(fs::read(&final_mp4).unwrap(), existing_bytes);

        // Startup recovery must STILL recover the 2.0s `.part` into `*_recovered.mp4` and leave
        // the unrelated 1.0s `final_mp4` completely intact!
        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert_eq!(recovered.len(), 1);
        let (rec_path, sum) = &recovered[0];
        assert_ne!(rec_path, &final_mp4);
        assert_eq!(sum.video_samples, 120);
        assert!((probe_mp4_duration_secs(rec_path).expect("probe rec") - 2.0).abs() < 0.05);
        assert!((probe_mp4_duration_secs(&final_mp4).expect("probe existing") - 1.0).abs() < 0.05);
        assert_eq!(fs::read(&final_mp4).unwrap(), existing_bytes);
        assert!(!part_path.exists());
        assert!(!idx_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovery_crash_after_hard_link_before_part_cleanup_avoids_recovered_2_duplicate() {
        let dir = std::env::temp_dir().join(format!(
            "wisp-stream-recovery-hardlink-window-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let final_mp4 = dir.join("wisp_20261215_150200_rec.mp4");
        let mut writer =
            StreamingMp4Writer::create(&final_mp4, test_avc_cfg(), Vec::new()).expect("create");
        let part_path = writer.part_path().to_path_buf();
        let idx_path = writer.idx_path().to_path_buf();
        for f in 0..90_i64 {
            writer
                .push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                .expect("push video");
        }
        writer
            .write_final_container_and_sync()
            .expect("write finalized container");

        // Simulate a crash during a PRIOR startup recovery right after
        // `hard_link(part_path, <stem>_recovered.mp4)` and before `.part` removal.
        let recovered_target = dir.join("wisp_20261215_150200_rec_recovered.mp4");
        fs::hard_link(&part_path, &recovered_target).expect("hard_link part -> recovered");
        let expected_bytes = fs::read(&recovered_target).expect("read recovered");

        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert!(
            recovered.is_empty(),
            "must not create _recovered_2.mp4 duplicate"
        );
        assert!(recovered_target.is_file());
        assert_eq!(fs::read(&recovered_target).unwrap(), expected_bytes);
        assert!(!part_path.exists());
        assert!(!idx_path.exists());
        assert!(
            !dir.join("wisp_20261215_150200_rec_recovered_2.mp4")
                .exists()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_surfaces_part_cleanup_failure_preserves_final_and_startup_cleans_stale_part() {
        let dir = std::env::temp_dir().join(format!(
            "wisp-stream-part-cleanup-fail-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let final_mp4 = dir.join("wisp_20261215_150300_rec.mp4");
        let (writer, part_path, idx_path) = create_seeded_av_writer(&final_mp4, 0xD1);

        // Real `hard_link` succeeds, then `.part` cleanup deterministically fails (e.g. AV lock).
        let outcome = writer
            .finalize_with_cleanup_ops(
                |_| {
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "simulated antivirus sharing lock on .part",
                    ))
                },
                |p| fs::remove_file(p),
            )
            .expect("published recording must still return Ok with explicit cleanup warning");

        assert_eq!(outcome.summary.video_samples, 120);
        assert!(outcome.has_cleanup_warnings());
        assert_eq!(
            outcome
                .part_cleanup_error
                .as_ref()
                .expect("part cleanup error must be surfaced")
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(outcome.idx_cleanup_error.is_none());

        // Final MP4 is durably published and playable; stale `.part` remains hard-linked.
        assert!(final_mp4.is_file());
        assert!(part_path.is_file());
        assert!(!idx_path.exists());
        assert!(is_same_hard_linked_file(&final_mp4, &part_path).expect("hard link check"));
        let published_bytes = fs::read(&final_mp4).expect("read published mp4");
        assert!((probe_mp4_duration_secs(&final_mp4).expect("probe") - 2.0).abs() < 0.05);

        // Next startup scan must clean up the stale `.part` link without duplicating or mutating
        // `final_mp4`.
        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert!(recovered.is_empty());
        assert!(
            !part_path.exists(),
            "stale .part link must be removed on startup"
        );
        assert_eq!(fs::read(&final_mp4).unwrap(), published_bytes);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn finalize_surfaces_both_part_and_idx_cleanup_failures_and_startup_cleans_both() {
        let dir = std::env::temp_dir().join(format!(
            "wisp-stream-both-cleanup-fail-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let final_mp4 = dir.join("wisp_20261215_150400_rec.mp4");
        let mut writer =
            StreamingMp4Writer::create(&final_mp4, test_avc_cfg(), Vec::new()).expect("create");
        let part_path = writer.part_path().to_path_buf();
        let idx_path = writer.idx_path().to_path_buf();

        for f in 0..60_i64 {
            writer
                .push_video_packet(&mk_v_pkt(f, f % 60 == 0))
                .expect("push video");
        }

        let outcome = writer
            .finalize_with_cleanup_ops(
                |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "part busy")),
                |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "idx busy")),
            )
            .expect("published recording must return Ok with both cleanup warnings surfaced");

        assert!(outcome.has_cleanup_warnings());
        assert_eq!(
            outcome.part_cleanup_error.as_ref().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            outcome.idx_cleanup_error.as_ref().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(final_mp4.is_file());
        assert!(part_path.is_file());
        assert!(idx_path.is_file());
        let published_bytes = fs::read(&final_mp4).unwrap();

        let recovered = scan_and_recover_interrupted_recordings(&dir);
        assert!(
            recovered.is_empty(),
            "must not emit duplicate *_recovered.mp4"
        );
        assert!(!part_path.exists());
        assert!(!idx_path.exists());
        assert_eq!(fs::read(&final_mp4).unwrap(), published_bytes);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn remove_temp_file_with_retry_recovers_from_transient_permission_denied() {
        let dir =
            std::env::temp_dir().join(format!("wisp-stream-cleanup-retry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let temp_file = dir.join("stale.mp4.part");
        fs::write(&temp_file, b"temp").expect("write temp file");

        let mut calls = 0_usize;
        let delays = [Duration::ZERO, Duration::ZERO, Duration::ZERO];
        remove_temp_file_with_retry_using(&temp_file, &delays, |p| {
            calls += 1;
            if calls < 3 {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "transient lock",
                ))
            } else {
                fs::remove_file(p)
            }
        })
        .expect("retry helper must succeed on third attempt");

        assert_eq!(calls, 3);
        assert!(!temp_file.exists());

        // Non-existent file must also be treated as cleanly removed without extra retries.
        let mut not_found_calls = 0_usize;
        remove_temp_file_with_retry_using(&temp_file, &delays, |p| {
            not_found_calls += 1;
            fs::remove_file(p)
        })
        .expect("NotFound treated as already removed");
        assert_eq!(not_found_calls, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
