//! Pure-Rust lossless GOP-aligned ISO BMFF/MP4 clip trimmer (zero re-encoding, < 20 ms).
//!
//! Reads `moov` sample tables (`stts`, `stss`, `stsc`, `stsz`, `stco`/`co64`, `avcC`, `esds`)
//! from any saved replay MP4 (single-track or multi-track audio), snaps `start_secs` to the
//! nearest preceding IDR keyframe so playback starts cleanly without decode artifacts, slices
//! raw compressed samples straight out of `mdat`, and writes a new fast-start MP4 clip.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

use replay_core::AudioCodecConfig;
use thiserror::Error;

use crate::{
    AudioSampleMeta, MuxError, MuxSummary, NamedAudioTrackInput, PreparedAudioSampleMeta,
    PreparedAudioTrack, StreamingAudioTrackMeta, VIDEO_TIMESCALE, VideoSampleMeta,
    VideoTrackDescription, build_named_audio_track_metas, open_mp4_buf_writer,
    write_streaming_av_mp4_with_delay,
};

#[derive(Debug, Error)]
pub enum TrimError {
    #[error("I/O error during MP4 trim: {0}")]
    Io(#[from] io::Error),
    #[error("mux error writing trimmed MP4: {0}")]
    Mux(#[from] MuxError),
    #[error("MP4 is still recording or not yet finalized (missing moov box)")]
    IncompleteRecording,
    #[error("invalid or unsupported MP4 container: {0}")]
    InvalidMp4(&'static str),
    #[error("invalid trim range ({start_secs:.2}s .. {end_secs:.2}s)")]
    InvalidRange { start_secs: f64, end_secs: f64 },
    #[error("output path must differ from input path to preserve original clip")]
    OutputMatchesInput,
}

/// Metadata for a single audio (`soun`) track discovered inside an MP4 container.
#[derive(Clone, Debug, PartialEq)]
pub struct Mp4AudioTrackInfo {
    pub index: usize,
    pub label: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub bitrate_bps: u32,
    pub payload_bytes: u64,
    pub sample_count: usize,
    pub duration_secs: f64,
    pub tkhd_flags: u32,
    pub alternate_group: u16,
}

/// Summary of a completed lossless MP4 trim or audio-replacement remux operation.
#[derive(Clone, Copy, Debug)]
pub struct TrimSummary {
    pub bytes_written: u64,
    pub actual_start_secs: f64,
    pub actual_end_secs: f64,
    pub duration_secs: f64,
    pub video_samples: usize,
    pub audio_tracks: usize,
}

/// Fast pure-Rust metadata snapshot of an MP4 clip parsed directly from its `moov` box
/// (`< 2 ms`, zero COM / Media Foundation DLL loads).
#[derive(Clone, Debug, PartialEq)]
pub struct Mp4ProbeInfo {
    pub file_size_bytes: u64,
    pub duration_secs: f64,
    pub video_fourcc: [u8; 4],
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub bit_depth: u8,
    /// ISO/IEC 23001-8 transfer characteristics from `colr` `nclx` (`16` = PQ, `18` = HLG, `1` = BT.709).
    pub color_transfer: Option<u16>,
    pub is_hdr_transfer: bool,
    pub video_payload_bytes: u64,
    pub video_bitrate_bps: u32,
    pub video_sample_count: usize,
    pub has_ctts: bool,
    pub has_elst: bool,
    pub is_fragmented: bool,
    pub audio_tracks: Vec<Mp4AudioTrackInfo>,
}

impl Mp4ProbeInfo {
    /// True when the video track uses universally playable H.264 / AVC (`avc1`).
    #[must_use]
    pub const fn is_h264(&self) -> bool {
        self.video_fourcc[0] == b'a'
            && self.video_fourcc[1] == b'v'
            && self.video_fourcc[2] == b'c'
            && self.video_fourcc[3] == b'1'
    }

    /// True when the video track explicitly declares SMPTE ST 2084 (PQ, transfer 16) HDR metadata.
    #[must_use]
    pub const fn is_pq_hdr(&self) -> bool {
        matches!(self.color_transfer, Some(16))
    }

    /// True when the video track declares HDR transfer metadata (PQ or HLG).
    ///
    /// Does NOT treat untagged or BT.709 10-bit SDR clips as HDR so they are never mistakenly
    /// fed through the PQ EOTF tone-mapper.
    #[must_use]
    pub const fn is_hdr(&self) -> bool {
        self.is_hdr_transfer
    }

    /// True when lossless sample-table trimming/remuxing preserves exact timing (`no ctts/elst/mvex`).
    #[must_use]
    pub const fn supports_lossless_mux(&self) -> bool {
        !self.has_ctts && !self.has_elst && !self.is_fragmented
    }
}

/// Exact pre-flight size prediction for a lossless GOP-aligned trim without touching `mdat`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrimmedSizeEstimate {
    pub actual_start_secs: f64,
    pub actual_end_secs: f64,
    pub duration_secs: f64,
    pub video_bytes: u64,
    pub audio_bytes: u64,
    pub estimated_total_bytes: u64,
    pub video_samples: usize,
}

/// Inspect an MP4 container in pure Rust (`< 2 ms`, zero Media Foundation loads), computing
/// exact duration, FPS, bitrate, codec, bit depth, HDR flag, and audio track sizes from the
/// sample tables (`stts`/`stsz`/`stsd`).
pub fn probe_mp4_info(path: &Path) -> Result<Mp4ProbeInfo, TrimError> {
    let mut f = File::open(path)?;
    let idx = parse_mp4_index(&mut f)?;
    let v = idx
        .video
        .ok_or(TrimError::InvalidMp4("no supported video track found"))?;

    let total_v_ticks: u64 = v.samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
    let duration_secs = if total_v_ticks > 0 && v.timescale > 0 {
        total_v_ticks as f64 / f64::from(v.timescale)
    } else {
        idx.mvhd_duration_secs
    };
    let fps = if duration_secs > 0.001 && !v.samples.is_empty() {
        (v.samples.len() as f64 / duration_secs).clamp(1.0, 480.0)
    } else {
        60.0
    };
    let video_payload_bytes: u64 = v.samples.iter().map(|s| u64::from(s.size)).sum();
    let video_bitrate_bps = if duration_secs > 0.001 {
        ((video_payload_bytes as f64 * 8.0) / duration_secs).round() as u32
    } else {
        0
    };

    let audio_tracks: Vec<Mp4AudioTrackInfo> = idx
        .audio_tracks
        .iter()
        .enumerate()
        .map(|(index, a)| {
            let a_ticks: u64 = a.samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
            let a_dur = if a_ticks > 0 && a.timescale > 0 {
                a_ticks as f64 / f64::from(a.timescale)
            } else {
                duration_secs
            };
            let payload_bytes: u64 = a.samples.iter().map(|s| u64::from(s.size)).sum();
            let measured_bps = if a_dur > 0.01 && payload_bytes > 0 {
                ((payload_bytes as f64 * 8.0) / a_dur).round() as u32
            } else {
                a.config.bitrate_bps
            };
            Mp4AudioTrackInfo {
                index,
                label: a.label.clone(),
                sample_rate: a.config.sample_rate,
                channels: a.config.channels,
                bitrate_bps: measured_bps.max(1),
                payload_bytes,
                sample_count: a.samples.len(),
                duration_secs: a_dur,
                tkhd_flags: a.tkhd_flags,
                alternate_group: a.alternate_group,
            }
        })
        .collect();

    Ok(Mp4ProbeInfo {
        file_size_bytes: idx.file_size_bytes,
        duration_secs,
        video_fourcc: v.config.compat_brand(),
        width: v.config.width(),
        height: v.config.height(),
        fps,
        bit_depth: v.bit_depth,
        color_transfer: v.color_transfer,
        is_hdr_transfer: v.is_hdr_transfer,
        video_payload_bytes,
        video_bitrate_bps,
        video_sample_count: v.samples.len(),
        has_ctts: v.has_ctts,
        has_elst: idx.has_elst,
        is_fragmented: idx.is_fragmented,
        audio_tracks,
    })
}

/// Predict exact GOP-snapped trim boundaries and output byte size from the `moov` sample tables
/// without reading `mdat` or writing a file.
pub fn estimate_trimmed_mp4_size(
    path: &Path,
    start_secs: f64,
    end_secs: f64,
) -> Result<TrimmedSizeEstimate, TrimError> {
    validate_range(start_secs, end_secs)?;
    let mut f = File::open(path)?;
    let idx = parse_mp4_index(&mut f)?;
    let v = idx
        .video
        .ok_or(TrimError::InvalidMp4("no supported video track found"))?;
    let span = resolve_video_trim_span(&v, start_secs, end_secs)?;

    let video_bytes: u64 = v.samples[span.start_idx..=span.end_idx]
        .iter()
        .map(|s| u64::from(s.size))
        .sum();
    let mut audio_bytes = 0_u64;
    let mut audio_samples = 0_usize;
    for a in &idx.audio_tracks {
        let range = audio_track_time_range(a, span.actual_start_secs, span.actual_end_secs)?;
        for loc in &a.samples[range] {
            audio_bytes += u64::from(loc.size);
            audio_samples += 1;
        }
    }
    let video_samples = span.end_idx - span.start_idx + 1;
    // Fast-start ftyp + moov + mdat headers + stsz/stts/stco tables (~12 B/video + 8 B/audio).
    let box_overhead = 8_192_u64 + (video_samples as u64) * 16 + (audio_samples as u64) * 10;
    Ok(TrimmedSizeEstimate {
        actual_start_secs: span.actual_start_secs,
        actual_end_secs: span.actual_end_secs,
        duration_secs: (span.actual_end_secs - span.actual_start_secs).max(0.0),
        video_bytes,
        audio_bytes,
        estimated_total_bytes: video_bytes + audio_bytes + box_overhead,
        video_samples,
    })
}

/// Losslessly copy the video stream over `[start_secs, end_secs]` (snapping `start_secs` to the
/// nearest preceding IDR keyframe) and mux it with caller-supplied `replacement_audio` tracks.
///
/// Zero video re-encoding (`< 500 ms` on typical clips): powers under-cap `SeparateTracks`
/// Discord downmixing and Phase 3 (`MIX 7T`) post-save clip remixing.
pub fn remux_mp4_with_audio(
    input: &Path,
    output: &Path,
    start_secs: f64,
    end_secs: f64,
    replacement_audio: &[PreparedAudioTrack],
) -> Result<TrimSummary, TrimError> {
    if paths_refer_to_same_file(input, output) {
        return Err(TrimError::OutputMatchesInput);
    }
    validate_range(start_secs, end_secs)?;
    let mut f = File::open(input)?;
    let idx = parse_mp4_index(&mut f)?;
    let vtrack = idx
        .video
        .ok_or(TrimError::InvalidMp4("no supported video track found"))?;
    let span = resolve_video_trim_span(&vtrack, start_secs, end_secs)?;
    let v_meta = build_sliced_video_sample_metas(&vtrack, span.start_idx, span.end_idx);
    let audio_meta: Vec<StreamingAudioTrackMeta> = replacement_audio
        .iter()
        .map(StreamingAudioTrackMeta::from_prepared)
        .collect::<Result<_, _>>()?;

    let mut writer = open_mp4_buf_writer(output)?;
    let mut reader = BufferedSampleReader::new(f, MP4_IO_BUF_CAPACITY);
    let summary = write_streaming_av_mp4_with_delay::<_, TrimError, _>(
        &mut writer,
        &vtrack.config,
        &v_meta,
        &audio_meta,
        0,
        |w| {
            stream_sample_locs(
                &mut reader,
                &vtrack.samples[span.start_idx..=span.end_idx],
                w,
            )?;
            for a in replacement_audio {
                if !a.payload.is_empty() {
                    w.write_all(&a.payload)?;
                }
            }
            Ok(())
        },
    )?;
    writer.flush()?;

    Ok(TrimSummary {
        bytes_written: summary.bytes_written,
        actual_start_secs: span.actual_start_secs,
        actual_end_secs: span.actual_end_secs,
        duration_secs: summary.duration_secs(),
        video_samples: summary.video_samples,
        audio_tracks: replacement_audio.len(),
    })
}

/// Read the total movie duration (seconds) of an MP4 file directly from its `moov`/`mvhd` box.
pub fn probe_mp4_duration_secs(path: &Path) -> Result<f64, TrimError> {
    let mut f = File::open(path)?;
    let moov = read_moov_bytes(&mut f)?;
    let mvhd = find_child_box(&moov, b"mvhd").ok_or(TrimError::InvalidMp4("missing mvhd"))?;
    parse_mvhd_duration(mvhd)
}

/// Probe all audio (`soun`) tracks inside an MP4 container without decoding media samples.
pub fn probe_mp4_audio_tracks(path: &Path) -> Result<Vec<Mp4AudioTrackInfo>, TrimError> {
    let mut f = File::open(path)?;
    let moov = read_moov_bytes(&mut f)?;
    let tracks = parse_audio_traks(&moov, false)?;
    let out = tracks
        .into_iter()
        .enumerate()
        .map(|(index, track)| {
            let total_ticks: u64 = track.samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
            let payload_bytes: u64 = track.samples.iter().map(|s| u64::from(s.size)).sum();
            let duration_secs = total_ticks as f64 / f64::from(track.timescale);
            Mp4AudioTrackInfo {
                index,
                label: track.label,
                sample_rate: track.config.sample_rate,
                channels: track.config.channels,
                bitrate_bps: track.config.bitrate_bps,
                payload_bytes,
                sample_count: track.samples.len(),
                duration_secs,
                tkhd_flags: track.tkhd_flags,
                alternate_group: track.alternate_group,
            }
        })
        .collect();

    Ok(out)
}

/// File-backed indexed reader for one AAC audio track inside an MP4 container.
///
/// Parses only `moov` sample tables (`~16 bytes/packet`) on open and streams compressed access
/// units sequentially or on seek via a bounded 16 KiB `BufReader` — keeping memory O(1) in media
/// payload size even on 20-minute+ 7-track clips.
pub struct Mp4AudioTrackStream {
    label: String,
    config: AudioCodecConfig,
    timescale: u32,
    samples: Vec<SampleLoc>,
    duration_ticks: u64,
    reader: BufferedSampleReader,
}

impl Mp4AudioTrackStream {
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub fn config(&self) -> &AudioCodecConfig {
        &self.config
    }

    #[must_use]
    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    /// Compressed byte size of the AAC access unit at `index` from the MP4 `stsz` table,
    /// or `None` if `index >= self.sample_count()`.
    #[must_use]
    pub fn sample_size(&self, index: usize) -> Option<u32> {
        self.samples.get(index).map(|s| s.size)
    }

    #[must_use]
    pub fn duration_ticks(&self) -> u64 {
        self.duration_ticks
    }

    #[must_use]
    pub fn duration_secs(&self) -> f64 {
        self.duration_ticks as f64 / f64::from(self.timescale.max(1))
    }

    /// Read compressed AAC access unit at `index` into `out` (reusing `out`'s allocation).
    /// Returns `Ok(false)` when `index >= self.sample_count()`.
    pub fn read_sample_into(&mut self, index: usize, out: &mut Vec<u8>) -> Result<bool, TrimError> {
        let Some(loc) = self.samples.get(index) else {
            out.clear();
            return Ok(false);
        };
        let size = loc.size as usize;
        out.resize(size, 0);
        if size > 0 {
            self.reader.read_exact_at(loc.offset, out)?;
        }
        Ok(true)
    }
}

/// Open indexed file-backed streaming readers for every audio (`soun`) track in `input` without
/// loading compressed media payloads into memory.
pub fn open_mp4_audio_track_streams(input: &Path) -> Result<Vec<Mp4AudioTrackStream>, TrimError> {
    let mut f = File::open(input)?;
    let moov = read_moov_bytes(&mut f)?;
    let tracks = parse_audio_traks(&moov, true)?;
    let mut out_streams = Vec::with_capacity(tracks.len());

    for track in tracks {
        let duration_ticks: u64 = track.samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
        let track_file = File::open(input)?;
        out_streams.push(Mp4AudioTrackStream {
            label: track.label,
            config: track.config,
            timescale: track.timescale,
            samples: track.samples,
            duration_ticks,
            reader: BufferedSampleReader::new(track_file, 16 * 1024),
        });
    }

    Ok(out_streams)
}

/// Extract every raw AAC audio track in full from `input` with zero re-encoding.
pub fn extract_all_mp4_audio_tracks(input: &Path) -> Result<Vec<PreparedAudioTrack>, TrimError> {
    let mut f = File::open(input)?;
    let file_len = f.metadata()?.len();
    let moov = read_moov_bytes(&mut f)?;
    let tracks = parse_audio_traks(&moov, true)?;
    let track_slices: Vec<(&ParsedAudioTrack, &[SampleLoc])> = tracks
        .iter()
        .map(|track| (track, track.samples.as_slice()))
        .collect();
    read_audio_track_slices(f, file_len, &track_slices)
}

/// Losslessly copy the video track (`H.264`, `HEVC`, or `AV1`) from `input` into a new fast-start
/// MP4 at `output`, replacing all audio streams with `replacement_audio` (0 tracks = silent MP4;
/// 1 track = single flattened `"Remix"` stream). Never modifies `input`.
pub fn rewrite_mp4_with_new_audio_tracks(
    input: &Path,
    output: &Path,
    replacement_audio: &[NamedAudioTrackInput<'_>],
) -> Result<MuxSummary, TrimError> {
    if paths_refer_to_same_file(input, output) {
        return Err(TrimError::OutputMatchesInput);
    }

    let mut f = File::open(input)?;
    let moov = read_moov_bytes(&mut f)?;
    let vtrack = parse_first_video_trak(&moov)?
        .ok_or(TrimError::InvalidMp4("no supported video track found"))?;
    let v_meta = build_sliced_video_sample_metas(&vtrack, 0, vtrack.samples.len() - 1);
    let (audio_meta, included_audio) = build_named_audio_track_metas(replacement_audio)?;

    let mut writer = open_mp4_buf_writer(output)?;
    let mut reader = BufferedSampleReader::new(f, MP4_IO_BUF_CAPACITY);
    let summary = write_streaming_av_mp4_with_delay::<_, TrimError, _>(
        &mut writer,
        &vtrack.config,
        &v_meta,
        &audio_meta,
        0,
        |w| {
            stream_sample_locs(&mut reader, &vtrack.samples, w)?;
            for &track_idx in &included_audio {
                for pkt in replacement_audio[track_idx].packets {
                    if !pkt.data.is_empty() {
                        w.write_all(&pkt.data)?;
                    }
                }
            }
            Ok(())
        },
    )?;
    writer.flush()?;
    Ok(summary)
}

/// Returns `true` when `a` and `b` refer to the same file on disk (handling symlinks/case).
#[must_use]
pub fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    false
}

/// Extract raw AAC audio tracks from `input` overlapping `[start_secs, end_secs]` with zero
/// re-encoding, ready to mux alongside a re-encoded video stream (e.g. burned-in COPE export).
pub fn extract_mp4_audio_tracks(
    input: &Path,
    start_secs: f64,
    end_secs: f64,
) -> Result<Vec<PreparedAudioTrack>, TrimError> {
    validate_range(start_secs, end_secs)?;
    let mut f = File::open(input)?;
    let idx = parse_mp4_index(&mut f)?;
    read_sliced_audio_tracks(
        f,
        idx.file_size_bytes,
        &idx.audio_tracks,
        start_secs,
        end_secs,
    )
}

/// Losslessly trim `input` to `[start_secs, end_secs]` (snapping `start_secs` to the nearest
/// preceding IDR keyframe) and write a fast-start MP4 clip to `output` with zero re-encoding.
pub fn trim_mp4_lossless(
    input: &Path,
    output: &Path,
    start_secs: f64,
    end_secs: f64,
) -> Result<TrimSummary, TrimError> {
    if paths_refer_to_same_file(input, output) {
        return Err(TrimError::OutputMatchesInput);
    }
    validate_range(start_secs, end_secs)?;
    let mut f = File::open(input)?;
    let idx = parse_mp4_index(&mut f)?;
    let vtrack = idx
        .video
        .ok_or(TrimError::InvalidMp4("no supported video track found"))?;
    let span = resolve_video_trim_span(&vtrack, start_secs, end_secs)?;
    let v_meta = build_sliced_video_sample_metas(&vtrack, span.start_idx, span.end_idx);
    let (audio_meta, audio_ranges) = build_sliced_audio_track_metas(
        &idx.audio_tracks,
        span.actual_start_secs,
        span.actual_end_secs,
    )?;

    let mut writer = open_mp4_buf_writer(output)?;
    let mut reader = BufferedSampleReader::new(f, MP4_IO_BUF_CAPACITY);
    let summary = write_streaming_av_mp4_with_delay::<_, TrimError, _>(
        &mut writer,
        &vtrack.config,
        &v_meta,
        &audio_meta,
        0,
        |w| {
            stream_sample_locs(
                &mut reader,
                &vtrack.samples[span.start_idx..=span.end_idx],
                w,
            )?;
            for (track_idx, range) in &audio_ranges {
                let samples = &idx.audio_tracks[*track_idx].samples[range.clone()];
                stream_sample_locs(&mut reader, samples, w)?;
            }
            Ok(())
        },
    )?;
    writer.flush()?;

    Ok(TrimSummary {
        bytes_written: summary.bytes_written,
        actual_start_secs: span.actual_start_secs,
        actual_end_secs: span.actual_end_secs,
        duration_secs: summary.duration_secs(),
        video_samples: summary.video_samples,
        audio_tracks: audio_meta.len(),
    })
}

// ── Shared Parsed MP4 Index & Minimal ISO BMFF Box Parser ────────────────────────────────────

struct SampleLoc {
    offset: u64,
    size: u32,
    delta_ticks: u32,
}

struct ParsedVideoTrack {
    config: VideoTrackDescription,
    bit_depth: u8,
    color_transfer: Option<u16>,
    is_hdr_transfer: bool,
    has_ctts: bool,
    timescale: u32,
    samples: Vec<SampleLoc>,
    sync_samples: Vec<u32>,
}

struct ParsedAudioTrack {
    label: String,
    config: AudioCodecConfig,
    timescale: u32,
    samples: Vec<SampleLoc>,
    tkhd_flags: u32,
    alternate_group: u16,
}

struct ParsedMp4Index {
    file_size_bytes: u64,
    mvhd_duration_secs: f64,
    is_fragmented: bool,
    has_elst: bool,
    video: Option<ParsedVideoTrack>,
    audio_tracks: Vec<ParsedAudioTrack>,
}

struct ResolvedTrimSpan {
    start_idx: usize,
    end_idx: usize,
    actual_start_secs: f64,
    actual_end_secs: f64,
}

fn validate_range(start_secs: f64, end_secs: f64) -> Result<(), TrimError> {
    if !start_secs.is_finite()
        || !end_secs.is_finite()
        || start_secs < 0.0
        || end_secs <= start_secs
    {
        return Err(TrimError::InvalidRange {
            start_secs,
            end_secs,
        });
    }
    Ok(())
}

struct RawTrakMedia<'a> {
    handler: [u8; 4],
    label: String,
    timescale: u32,
    stbl: &'a [u8],
    samples: Vec<SampleLoc>,
}

fn parse_trak_media<'a>(
    trak_payload: &'a [u8],
    wanted_handler: Option<&[u8; 4]>,
    skip_empty: bool,
) -> Result<Option<RawTrakMedia<'a>>, TrimError> {
    let Some(mdia) = find_child_box(trak_payload, b"mdia") else {
        return Ok(None);
    };
    let Some(hdlr) = find_child_box(mdia, b"hdlr") else {
        return Ok(None);
    };
    if hdlr.len() < 12 {
        return Ok(None);
    }
    let handler: [u8; 4] = hdlr[8..12].try_into().unwrap();
    if let Some(expected) = wanted_handler
        && &handler != expected
    {
        return Ok(None);
    }
    let Some(mdhd) = find_child_box(mdia, b"mdhd") else {
        return Ok(None);
    };
    let timescale = parse_mdhd_timescale(mdhd)?;
    let Some(minf) = find_child_box(mdia, b"minf") else {
        return Ok(None);
    };
    let Some(stbl) = find_child_box(minf, b"stbl") else {
        return Ok(None);
    };
    let samples = parse_sample_table(stbl)?;
    if skip_empty && samples.is_empty() {
        return Ok(None);
    }
    Ok(Some(RawTrakMedia {
        handler,
        label: extract_hdlr_name(hdlr),
        timescale,
        stbl,
        samples,
    }))
}

fn parse_video_track_from_media(media: RawTrakMedia<'_>) -> Result<ParsedVideoTrack, TrimError> {
    let stsd =
        find_child_box(media.stbl, b"stsd").ok_or(TrimError::InvalidMp4("missing video stsd"))?;
    let (config, bit_depth, color_transfer, is_hdr_transfer) = parse_video_stsd(stsd)?;
    let has_ctts = find_child_box(media.stbl, b"ctts").is_some();
    let sync_samples = find_child_box(media.stbl, b"stss")
        .map(parse_stss)
        .transpose()?
        .unwrap_or_else(|| (1..=media.samples.len() as u32).collect());
    Ok(ParsedVideoTrack {
        config,
        bit_depth,
        color_transfer,
        is_hdr_transfer,
        has_ctts,
        timescale: media.timescale,
        samples: media.samples,
        sync_samples,
    })
}

fn parse_audio_track_from_media(
    trak_payload: &[u8],
    media: RawTrakMedia<'_>,
) -> Result<ParsedAudioTrack, TrimError> {
    let (tkhd_flags, alternate_group) = find_child_box(trak_payload, b"tkhd")
        .and_then(parse_tkhd_flags_and_alt_group)
        .unwrap_or((0, 0));
    let stsd =
        find_child_box(media.stbl, b"stsd").ok_or(TrimError::InvalidMp4("missing audio stsd"))?;
    let config = parse_audio_stsd(stsd, media.timescale)?;
    Ok(ParsedAudioTrack {
        label: media.label,
        config,
        timescale: media.timescale,
        samples: media.samples,
        tkhd_flags,
        alternate_group,
    })
}

fn parse_audio_traks(moov: &[u8], skip_empty: bool) -> Result<Vec<ParsedAudioTrack>, TrimError> {
    let mut out = Vec::new();
    for (fourcc, payload) in iter_child_boxes(moov) {
        if fourcc != *b"trak" {
            continue;
        }
        if let Some(media) = parse_trak_media(payload, Some(b"soun"), skip_empty)? {
            out.push(parse_audio_track_from_media(payload, media)?);
        }
    }
    Ok(out)
}

fn parse_first_video_trak(moov: &[u8]) -> Result<Option<ParsedVideoTrack>, TrimError> {
    for (fourcc, payload) in iter_child_boxes(moov) {
        if fourcc != *b"trak" {
            continue;
        }
        if let Some(media) = parse_trak_media(payload, Some(b"vide"), true)? {
            return Ok(Some(parse_video_track_from_media(media)?));
        }
    }
    Ok(None)
}

fn parse_mp4_index(f: &mut File) -> Result<ParsedMp4Index, TrimError> {
    let file_size_bytes = f.metadata()?.len();
    let moov = read_moov_bytes(f)?;
    let is_fragmented = find_child_box(&moov, b"mvex").is_some();
    let mvhd_duration_secs = find_child_box(&moov, b"mvhd")
        .and_then(|mvhd| parse_mvhd_duration(mvhd).ok())
        .unwrap_or(0.0);

    let mut video: Option<ParsedVideoTrack> = None;
    let mut audio_tracks: Vec<ParsedAudioTrack> = Vec::new();
    let mut has_elst = false;

    for (fourcc, payload) in iter_child_boxes(&moov) {
        if fourcc != *b"trak" {
            continue;
        }
        if let Some(edts) = find_child_box(payload, b"edts")
            && find_child_box(edts, b"elst").is_some()
        {
            has_elst = true;
        }
        let Some(media) = parse_trak_media(payload, None, true)? else {
            continue;
        };

        if media.handler == *b"vide" && video.is_none() {
            video = Some(parse_video_track_from_media(media)?);
        } else if media.handler == *b"soun" {
            audio_tracks.push(parse_audio_track_from_media(payload, media)?);
        }
    }

    Ok(ParsedMp4Index {
        file_size_bytes,
        mvhd_duration_secs,
        is_fragmented,
        has_elst,
        video,
        audio_tracks,
    })
}

fn parse_mvhd_duration(mvhd: &[u8]) -> Result<f64, TrimError> {
    if mvhd.len() < 24 {
        return Err(TrimError::InvalidMp4("truncated mvhd"));
    }
    let version = mvhd[0];
    let (timescale, duration) = if version == 0 {
        let ts = u32::from_be_bytes(mvhd[12..16].try_into().unwrap());
        let dur = u32::from_be_bytes(mvhd[16..20].try_into().unwrap()) as u64;
        (ts, dur)
    } else if version == 1 && mvhd.len() >= 32 {
        let ts = u32::from_be_bytes(mvhd[20..24].try_into().unwrap());
        let dur = u64::from_be_bytes(mvhd[24..32].try_into().unwrap());
        (ts, dur)
    } else {
        return Err(TrimError::InvalidMp4("unsupported mvhd version"));
    };
    if timescale == 0 {
        return Err(TrimError::InvalidMp4("zero mvhd timescale"));
    }
    Ok(duration as f64 / f64::from(timescale))
}

fn resolve_video_trim_span(
    vtrack: &ParsedVideoTrack,
    start_secs: f64,
    end_secs: f64,
) -> Result<ResolvedTrimSpan, TrimError> {
    let v_times = cumulative_sample_times(&vtrack.samples)?;
    let target_start_ticks = (start_secs * f64::from(vtrack.timescale)).round() as u64;
    let target_end_ticks = (end_secs * f64::from(vtrack.timescale)).round() as u64;

    let mut start_idx = 0_usize;
    for &sync_1based in &vtrack.sync_samples {
        let idx = (sync_1based as usize).saturating_sub(1);
        if idx < v_times.len() && v_times[idx] <= target_start_ticks {
            start_idx = idx;
        } else {
            break;
        }
    }

    let mut end_idx = start_idx;
    for (idx, &t) in v_times.iter().enumerate().skip(start_idx) {
        if t < target_end_ticks {
            end_idx = idx;
        } else {
            break;
        }
    }
    if start_idx >= vtrack.samples.len() {
        return Err(TrimError::InvalidRange {
            start_secs,
            end_secs,
        });
    }

    let actual_start_secs = v_times[start_idx] as f64 / f64::from(vtrack.timescale);
    let actual_end_ticks = v_times[end_idx] + u64::from(vtrack.samples[end_idx].delta_ticks);
    let actual_end_secs = actual_end_ticks as f64 / f64::from(vtrack.timescale);

    Ok(ResolvedTrimSpan {
        start_idx,
        end_idx,
        actual_start_secs,
        actual_end_secs,
    })
}

fn build_sliced_video_sample_metas(
    vtrack: &ParsedVideoTrack,
    start_idx: usize,
    end_idx: usize,
) -> Vec<VideoSampleMeta> {
    let sync_set: std::collections::HashSet<usize> = vtrack
        .sync_samples
        .iter()
        .map(|&s| (s as usize).saturating_sub(1))
        .collect();

    let mut out = Vec::with_capacity(end_idx - start_idx + 1);
    for idx in start_idx..=end_idx {
        let loc = &vtrack.samples[idx];
        let delta_ticks = if vtrack.timescale == VIDEO_TIMESCALE {
            loc.delta_ticks
        } else {
            ((u64::from(loc.delta_ticks) * u64::from(VIDEO_TIMESCALE))
                / u64::from(vtrack.timescale.max(1)))
            .max(1) as u32
        };
        out.push(VideoSampleMeta {
            byte_len: loc.size,
            delta_ticks,
            is_keyframe: sync_set.contains(&idx) || idx == start_idx,
        });
    }
    out
}

const MP4_IO_BUF_CAPACITY: usize = 256 * 1024;
const MAX_AUDIO_RUN_READ_BYTES: usize = 1024 * 1024;

/// Buffered MP4 sample reader that tracks the logical file offset and avoids discarding the
/// `BufReader` window (or issuing OS seeks) for contiguous reads and small in-buffer skips.
struct BufferedSampleReader {
    reader: BufReader<File>,
    pos: Option<u64>,
}

impl BufferedSampleReader {
    fn new(file: File, capacity: usize) -> Self {
        Self {
            reader: BufReader::with_capacity(capacity, file),
            pos: None,
        }
    }

    fn seek_to(&mut self, offset: u64) -> io::Result<()> {
        if let Some(cur) = self.pos {
            if cur == offset {
                return Ok(());
            }
            if let Some(fwd) = offset.checked_sub(cur) {
                if fwd <= self.reader.buffer().len() as u64 {
                    self.reader.consume(fwd as usize);
                    self.pos = Some(offset);
                    return Ok(());
                }
            } else if let Some(back) = cur.checked_sub(offset) {
                // Keep small backward jumps within the buffer window zero-syscall via
                // `seek_relative`; out-of-window jumps fall back to an absolute seek.
                if back <= self.reader.capacity() as u64
                    && let Ok(back_i64) = i64::try_from(back)
                {
                    self.pos = None;
                    self.reader.seek_relative(-back_i64)?;
                    self.pos = Some(offset);
                    return Ok(());
                }
            }
        }
        self.pos = None;
        self.reader.seek(SeekFrom::Start(offset))?;
        self.pos = Some(offset);
        Ok(())
    }

    fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        if dst.is_empty() {
            return Ok(());
        }
        self.seek_to(offset)?;
        self.pos = None;
        self.reader.read_exact(dst)?;
        self.pos = offset.checked_add(dst.len() as u64);
        Ok(())
    }

    fn copy_exact_at<W: Write>(
        &mut self,
        offset: u64,
        mut remaining: u64,
        writer: &mut W,
    ) -> io::Result<()> {
        if remaining == 0 {
            return Ok(());
        }
        self.seek_to(offset)?;
        let target_end = offset.checked_add(remaining);
        self.pos = None;
        while remaining > 0 {
            let buf = self.reader.fill_buf()?;
            if buf.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while copying MP4 sample data",
                ));
            }
            let take = (buf.len() as u64).min(remaining) as usize;
            writer.write_all(&buf[..take])?;
            self.reader.consume(take);
            remaining -= take as u64;
        }
        self.pos = target_end;
        Ok(())
    }
}

type SlicedAudioTrackMetas = (Vec<StreamingAudioTrackMeta>, Vec<(usize, Range<usize>)>);

/// Compute the contiguous index range of samples in `atrack` overlapping `[start_secs, end_secs]`.
fn audio_track_time_range(
    atrack: &ParsedAudioTrack,
    start_secs: f64,
    end_secs: f64,
) -> Result<Range<usize>, TrimError> {
    let a_start_ticks = (start_secs * f64::from(atrack.timescale)).round() as u64;
    let a_end_ticks = (end_secs * f64::from(atrack.timescale)).round() as u64;
    let mut acc = 0_u64;
    let mut first: Option<usize> = None;
    let mut end = 0_usize;
    for (idx, loc) in atrack.samples.iter().enumerate() {
        let t = acc;
        acc = acc
            .checked_add(u64::from(loc.delta_ticks))
            .ok_or(TrimError::InvalidMp4("sample timestamp overflow"))?;
        if t.saturating_add(u64::from(loc.delta_ticks)) <= a_start_ticks {
            continue;
        }
        if t < a_end_ticks {
            if first.is_none() {
                first = Some(idx);
            }
            end = idx + 1;
        }
    }
    Ok(first.map_or(0..0, |s| s..end))
}

fn build_sliced_audio_track_metas(
    audio_tracks: &[ParsedAudioTrack],
    start_secs: f64,
    end_secs: f64,
) -> Result<SlicedAudioTrackMetas, TrimError> {
    let mut metas = Vec::with_capacity(audio_tracks.len());
    let mut ranges = Vec::with_capacity(audio_tracks.len());
    for (track_idx, atrack) in audio_tracks.iter().enumerate() {
        let range = audio_track_time_range(atrack, start_secs, end_secs)?;
        if range.is_empty() {
            continue;
        }
        let samples = atrack.samples[range.clone()]
            .iter()
            .map(|loc| AudioSampleMeta {
                byte_len: loc.size,
                delta_ticks: loc.delta_ticks,
            })
            .collect();
        metas.push(StreamingAudioTrackMeta::new(
            atrack.label.clone(),
            atrack.config.clone(),
            samples,
        ));
        ranges.push((track_idx, range));
    }
    Ok((metas, ranges))
}

fn stream_sample_locs<W: Write>(
    reader: &mut BufferedSampleReader,
    locs: &[SampleLoc],
    writer: &mut W,
) -> io::Result<()> {
    let mut run: Option<(u64, u64)> = None;
    for loc in locs {
        if loc.size == 0 {
            continue;
        }
        let len = u64::from(loc.size);
        match run {
            Some((start, total)) if start.checked_add(total) == Some(loc.offset) => {
                if let Some(new_total) = total.checked_add(len) {
                    run = Some((start, new_total));
                } else {
                    reader.copy_exact_at(start, total, writer)?;
                    run = Some((loc.offset, len));
                }
            }
            Some((start, total)) => {
                reader.copy_exact_at(start, total, writer)?;
                run = Some((loc.offset, len));
            }
            None => {
                run = Some((loc.offset, len));
            }
        }
    }
    if let Some((start, total)) = run {
        reader.copy_exact_at(start, total, writer)?;
    }
    Ok(())
}

fn read_sliced_audio_tracks(
    file: File,
    file_len: u64,
    audio_tracks: &[ParsedAudioTrack],
    start_secs: f64,
    end_secs: f64,
) -> Result<Vec<PreparedAudioTrack>, TrimError> {
    let mut track_slices: Vec<(&ParsedAudioTrack, &[SampleLoc])> =
        Vec::with_capacity(audio_tracks.len());
    for atrack in audio_tracks {
        let range = audio_track_time_range(atrack, start_secs, end_secs)?;
        if !range.is_empty() {
            track_slices.push((atrack, &atrack.samples[range]));
        }
    }
    read_audio_track_slices(file, file_len, &track_slices)
}

fn read_audio_track_slices(
    file: File,
    file_len: u64,
    track_slices: &[(&ParsedAudioTrack, &[SampleLoc])],
) -> Result<Vec<PreparedAudioTrack>, TrimError> {
    if track_slices.is_empty() {
        return Ok(Vec::new());
    }

    let track_count = track_slices.len();
    let mut sample_metas: Vec<Vec<PreparedAudioSampleMeta>> = Vec::with_capacity(track_count);
    let mut payloads: Vec<Vec<u8>> = Vec::with_capacity(track_count);
    let mut cursors: Vec<usize> = Vec::with_capacity(track_count);

    for &(_, slice) in track_slices {
        let mut metas = Vec::with_capacity(slice.len());
        let mut total_bytes = 0_usize;
        for loc in slice {
            if loc.size > 0
                && loc
                    .offset
                    .checked_add(u64::from(loc.size))
                    .is_none_or(|end| end > file_len)
            {
                return Err(TrimError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "MP4 audio sample extends past end of file",
                )));
            }
            let size_usize = usize::try_from(loc.size)
                .map_err(|_| TrimError::InvalidMp4("audio sample exceeds platform size limit"))?;
            let next_total = total_bytes
                .checked_add(size_usize)
                .ok_or(TrimError::InvalidMp4(
                    "audio track payload exceeds platform size limit",
                ))?;
            metas.push(PreparedAudioSampleMeta {
                offset: total_bytes,
                byte_len: loc.size,
                delta_ticks: loc.delta_ticks,
            });
            total_bytes = next_total;
        }
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(total_bytes)
            .map_err(|_| TrimError::InvalidMp4("audio track payload exceeds available memory"))?;
        let first_non_empty = slice
            .iter()
            .position(|loc| loc.size > 0)
            .unwrap_or(slice.len());
        sample_metas.push(metas);
        payloads.push(payload);
        cursors.push(first_non_empty);
    }

    let mut reader = BufferedSampleReader::new(file, MP4_IO_BUF_CAPACITY);

    // Read samples in ascending file-offset order across tracks so interleaved multi-track MP4s
    // require a single sequential pass over `mdat` while preserving per-track sample order.
    loop {
        let mut best_t: Option<usize> = None;
        let mut best_offset = u64::MAX;
        let mut next_other_offset = u64::MAX;

        for t in 0..track_count {
            let cur = cursors[t];
            let slice = track_slices[t].1;
            if cur >= slice.len() {
                continue;
            }
            let off = slice[cur].offset;
            if best_t.is_none() || off < best_offset {
                if best_t.is_some() {
                    next_other_offset = next_other_offset.min(best_offset);
                }
                best_t = Some(t);
                best_offset = off;
            } else {
                next_other_offset = next_other_offset.min(off);
            }
        }

        let Some(t) = best_t else {
            break;
        };

        let slice = track_slices[t].1;
        let mut cur = cursors[t];
        let run_offset = slice[cur].offset;
        let mut run_len = 0_usize;

        while cur < slice.len() {
            let loc = &slice[cur];
            if loc.size == 0 {
                cur += 1;
                continue;
            }
            let expected_off = run_offset.checked_add(run_len as u64);
            let size_usize = loc.size as usize;
            if run_len > 0
                && (expected_off != Some(loc.offset)
                    || loc.offset >= next_other_offset
                    || run_len.saturating_add(size_usize) > MAX_AUDIO_RUN_READ_BYTES)
            {
                break;
            }
            run_len += size_usize;
            cur += 1;
        }
        while cur < slice.len() && slice[cur].size == 0 {
            cur += 1;
        }
        cursors[t] = cur;

        let dst_start = payloads[t].len();
        payloads[t].resize(dst_start + run_len, 0);
        reader.read_exact_at(run_offset, &mut payloads[t][dst_start..])?;
    }

    let mut out_audio_tracks = Vec::with_capacity(track_count);
    for ((&(atrack, _), payload), metas) in track_slices.iter().zip(payloads).zip(sample_metas) {
        out_audio_tracks.push(PreparedAudioTrack::new(
            atrack.label.clone(),
            atrack.config.clone(),
            payload,
            metas,
        ));
    }
    Ok(out_audio_tracks)
}

const MAX_MOOV_BYTES: u64 = 256 * 1024 * 1024;
const MAX_MP4_SAMPLES: usize = 10_000_000;

fn read_moov_bytes(f: &mut File) -> Result<Vec<u8>, TrimError> {
    let file_len = f.metadata()?.len();
    let mut pos = 0_u64;
    let mut hdr = [0_u8; 8];
    while pos.checked_add(8).is_some_and(|end| end <= file_len) {
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(&mut hdr)?;
        let size32 = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
        let fourcc: [u8; 4] = hdr[4..8].try_into().unwrap();
        let (box_size, header_len) = if size32 == 1 {
            if pos.checked_add(16).is_none_or(|end| end > file_len) {
                return Err(TrimError::InvalidMp4("truncated 64-bit box header"));
            }
            let mut ext = [0_u8; 8];
            f.read_exact(&mut ext)?;
            (u64::from_be_bytes(ext), 16_u64)
        } else if size32 == 0 {
            (file_len - pos, 8_u64)
        } else {
            (u64::from(size32), 8_u64)
        };
        let Some(next_pos) = pos.checked_add(box_size) else {
            return Err(TrimError::InvalidMp4("corrupt top-level box size"));
        };
        if box_size < header_len || next_pos > file_len {
            return Err(TrimError::InvalidMp4("corrupt top-level box size"));
        }
        if fourcc == *b"moov" {
            let payload_u64 = box_size - header_len;
            if payload_u64 > MAX_MOOV_BYTES {
                return Err(TrimError::InvalidMp4("moov box exceeds size limit"));
            }
            let payload_len = usize::try_from(payload_u64)
                .map_err(|_| TrimError::InvalidMp4("moov box exceeds platform size limit"))?;
            let mut buf = vec![0_u8; payload_len];
            f.read_exact(&mut buf)?;
            return Ok(buf);
        }
        pos = next_pos;
    }
    Err(TrimError::IncompleteRecording)
}

fn iter_child_boxes(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0_usize;
    while pos.checked_add(8).is_some_and(|end| end <= data.len()) {
        let size32 = u32::from_be_bytes(data[pos..pos + 4].try_into().unwrap());
        let fourcc: [u8; 4] = data[pos + 4..pos + 8].try_into().unwrap();
        let (box_size, hdr_len) = if size32 == 1 {
            if pos.checked_add(16).is_none_or(|end| end > data.len()) {
                break;
            }
            let sz64 = u64::from_be_bytes(data[pos + 8..pos + 16].try_into().unwrap());
            let Ok(sz) = usize::try_from(sz64) else {
                break;
            };
            (sz, 16)
        } else if size32 == 0 {
            (data.len() - pos, 8)
        } else {
            (size32 as usize, 8)
        };
        let Some(end) = pos.checked_add(box_size) else {
            break;
        };
        if box_size < hdr_len || end > data.len() {
            break;
        }
        out.push((fourcc, &data[pos + hdr_len..end]));
        pos = end;
    }
    out
}

fn find_child_box<'a>(data: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    iter_child_boxes(data)
        .into_iter()
        .find(|(f, _)| f == target)
        .map(|(_, payload)| payload)
}

fn extract_hdlr_name(hdlr: &[u8]) -> String {
    if hdlr.len() <= 24 {
        return "SoundHandler".to_string();
    }
    let raw = &hdlr[24..];
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let s = String::from_utf8_lossy(&raw[..end]).trim().to_string();
    if s.is_empty() {
        "SoundHandler".to_string()
    } else {
        s
    }
}

fn parse_tkhd_flags_and_alt_group(tkhd: &[u8]) -> Option<(u32, u16)> {
    if tkhd.len() < 4 {
        return None;
    }
    let version = tkhd[0];
    let flags = u32::from_be_bytes([0, tkhd[1], tkhd[2], tkhd[3]]);
    let alt_group = if version == 0 && tkhd.len() >= 36 {
        u16::from_be_bytes(tkhd[34..36].try_into().ok()?)
    } else if version == 1 && tkhd.len() >= 48 {
        u16::from_be_bytes(tkhd[46..48].try_into().ok()?)
    } else {
        0
    };
    Some((flags, alt_group))
}

fn parse_mdhd_timescale(mdhd: &[u8]) -> Result<u32, TrimError> {
    if mdhd.len() < 20 {
        return Err(TrimError::InvalidMp4("truncated mdhd"));
    }
    let ts = if mdhd[0] == 0 {
        u32::from_be_bytes(mdhd[12..16].try_into().unwrap())
    } else if mdhd[0] == 1 && mdhd.len() >= 28 {
        u32::from_be_bytes(mdhd[20..24].try_into().unwrap())
    } else {
        return Err(TrimError::InvalidMp4("unsupported mdhd version"));
    };
    if ts == 0 {
        return Err(TrimError::InvalidMp4("zero mdhd timescale"));
    }
    Ok(ts)
}

fn parse_video_stsd(
    stsd: &[u8],
) -> Result<(VideoTrackDescription, u8, Option<u16>, bool), TrimError> {
    if stsd.len() < 8 {
        return Err(TrimError::InvalidMp4("truncated video stsd"));
    }
    let supported = [*b"avc1", *b"hvc1", *b"hev1", *b"av01"];
    let (fourcc, entry) = iter_child_boxes(&stsd[8..])
        .into_iter()
        .find(|(f, _)| supported.contains(f))
        .ok_or(TrimError::InvalidMp4(
            "missing supported video sample entry (avc1/hvc1/av01)",
        ))?;
    if entry.len() < 78 {
        return Err(TrimError::InvalidMp4("truncated video sample entry"));
    }
    let width = u32::from(u16::from_be_bytes(entry[24..26].try_into().unwrap()));
    let height = u32::from(u16::from_be_bytes(entry[26..28].try_into().unwrap()));
    let ext = &entry[78..];
    let mut bit_depth = 8_u8;
    let mut color_transfer: Option<u16> = None;
    let mut is_hdr_transfer = false;
    for (child_fourcc, child_payload) in iter_child_boxes(ext) {
        match &child_fourcc {
            b"hvcC" if child_payload.len() >= 19 => {
                let luma_m8 = child_payload[17] & 0x07;
                bit_depth = bit_depth.max(8 + luma_m8);
            }
            b"av1C" if child_payload.len() >= 3 => {
                let high_bd = (child_payload[2] & 0x40) != 0;
                let twelve_bit = (child_payload[2] & 0x20) != 0;
                if high_bd {
                    bit_depth = bit_depth.max(if twelve_bit { 12 } else { 10 });
                }
            }
            b"avcC" if child_payload.len() >= 2 => {
                // AVC High 10 profile (110) signals 10-bit H.264.
                if child_payload[1] == 110 {
                    bit_depth = bit_depth.max(10);
                }
            }
            b"colr" if child_payload.len() >= 10 && &child_payload[0..4] == b"nclx" => {
                let transfer = u16::from_be_bytes([child_payload[6], child_payload[7]]);
                color_transfer = Some(transfer);
                // 16 = SMPTE ST 2084 (PQ), 18 = ARIB STD-B67 (HLG).
                if transfer == 16 || transfer == 18 {
                    is_hdr_transfer = true;
                }
            }
            _ => {}
        }
    }
    Ok((
        VideoTrackDescription::RawSampleEntry {
            fourcc,
            width,
            height,
            entry_payload: entry.to_vec(),
        },
        bit_depth,
        color_transfer,
        is_hdr_transfer,
    ))
}

fn parse_audio_stsd(stsd: &[u8], timescale: u32) -> Result<AudioCodecConfig, TrimError> {
    if stsd.len() < 8 {
        return Err(TrimError::InvalidMp4("truncated audio stsd"));
    }
    let mp4a = find_child_box(&stsd[8..], b"mp4a")
        .ok_or(TrimError::InvalidMp4("missing mp4a sample entry"))?;
    if mp4a.len() < 28 {
        return Err(TrimError::InvalidMp4("truncated mp4a"));
    }
    let channels = u16::from_be_bytes(mp4a[16..18].try_into().unwrap()).max(1);
    let sr_fixed = u32::from_be_bytes(mp4a[24..28].try_into().unwrap()) >> 16;
    let sample_rate = if sr_fixed > 0 { sr_fixed } else { timescale };

    let mut cfg = AudioCodecConfig::aac_lc(sample_rate, channels, 192_000);
    if let Some(esds) = find_child_box(&mp4a[28..], b"esds")
        && esds.len() > 6
        && let Some((bitrate, asc)) = parse_esds_descriptors(&esds[4..])
    {
        if bitrate > 0 {
            cfg.bitrate_bps = bitrate;
        }
        if !asc.is_empty() {
            cfg.audio_specific_config = asc;
        }
    }
    Ok(cfg)
}

fn read_mp4_desc_len(buf: &[u8], pos: &mut usize) -> Option<usize> {
    let mut len = 0_usize;
    for _ in 0..4 {
        let b = *buf.get(*pos)?;
        *pos += 1;
        len = (len << 7) | usize::from(b & 0x7F);
        if (b & 0x80) == 0 {
            return Some(len);
        }
    }
    Some(len)
}

fn parse_esds_descriptors(buf: &[u8]) -> Option<(u32, Vec<u8>)> {
    let mut pos = 0_usize;
    let mut bitrate = 0_u32;
    let mut asc = Vec::new();
    while pos < buf.len() {
        let tag = buf[pos];
        pos += 1;
        let len = read_mp4_desc_len(buf, &mut pos)?;
        let end = (pos + len).min(buf.len());
        match tag {
            0x03 => {
                // ES_Descriptor: skip ES_ID (2) + flags (1)
                pos = (pos + 3).min(end);
            }
            0x04 => {
                // DecoderConfigDescriptor: 13 bytes before DecoderSpecificInfo
                if pos + 13 <= end {
                    bitrate = u32::from_be_bytes(buf[pos + 9..pos + 13].try_into().ok()?);
                    pos += 13;
                } else {
                    pos = end;
                }
            }
            0x05 => {
                asc = buf[pos..end].to_vec();
                pos = end;
            }
            _ => pos = end,
        }
    }
    Some((bitrate, asc))
}

fn parse_stss(stss: &[u8]) -> Result<Vec<u32>, TrimError> {
    if stss.len() < 8 {
        return Err(TrimError::InvalidMp4("truncated stss"));
    }
    let count = u32::from_be_bytes(stss[4..8].try_into().unwrap()) as usize;
    if count > MAX_MP4_SAMPLES {
        return Err(TrimError::InvalidMp4("stss entry count exceeds limit"));
    }
    let needed = count
        .checked_mul(4)
        .and_then(|n| n.checked_add(8))
        .ok_or(TrimError::InvalidMp4("stss entry overflow"))?;
    if needed > stss.len() {
        return Err(TrimError::InvalidMp4("stss entry overflow"));
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = 8 + i * 4;
        out.push(u32::from_be_bytes(stss[off..off + 4].try_into().unwrap()));
    }
    Ok(out)
}

fn parse_sample_table(stbl: &[u8]) -> Result<Vec<SampleLoc>, TrimError> {
    let stts = find_child_box(stbl, b"stts").ok_or(TrimError::InvalidMp4("missing stts"))?;
    let stsc = find_child_box(stbl, b"stsc").ok_or(TrimError::InvalidMp4("missing stsc"))?;
    let stsz = find_child_box(stbl, b"stsz").ok_or(TrimError::InvalidMp4("missing stsz"))?;

    // 1. Sample sizes (`stsz`)
    if stsz.len() < 12 {
        return Err(TrimError::InvalidMp4("truncated stsz"));
    }
    let default_size = u32::from_be_bytes(stsz[4..8].try_into().unwrap());
    let sample_count = u32::from_be_bytes(stsz[8..12].try_into().unwrap()) as usize;
    if sample_count > MAX_MP4_SAMPLES {
        return Err(TrimError::InvalidMp4("stsz sample count exceeds limit"));
    }
    let sizes = if default_size != 0 {
        vec![default_size; sample_count]
    } else {
        let needed = sample_count
            .checked_mul(4)
            .and_then(|n| n.checked_add(12))
            .ok_or(TrimError::InvalidMp4("stsz entry overflow"))?;
        if needed > stsz.len() {
            return Err(TrimError::InvalidMp4("stsz entry overflow"));
        }
        let mut s = Vec::with_capacity(sample_count);
        for i in 0..sample_count {
            let off = 12 + i * 4;
            s.push(u32::from_be_bytes(stsz[off..off + 4].try_into().unwrap()));
        }
        s
    };

    // 2. Sample deltas (`stts`)
    if stts.len() < 8 {
        return Err(TrimError::InvalidMp4("truncated stts"));
    }
    let stts_entries = u32::from_be_bytes(stts[4..8].try_into().unwrap()) as usize;
    if stts_entries > MAX_MP4_SAMPLES {
        return Err(TrimError::InvalidMp4("stts entry count exceeds limit"));
    }
    let stts_needed = stts_entries
        .checked_mul(8)
        .and_then(|n| n.checked_add(8))
        .ok_or(TrimError::InvalidMp4("stts entry overflow"))?;
    if stts_needed > stts.len() {
        return Err(TrimError::InvalidMp4("stts entry overflow"));
    }
    let mut deltas = Vec::with_capacity(sample_count);
    for i in 0..stts_entries {
        let off = 8 + i * 8;
        let cnt = u32::from_be_bytes(stts[off..off + 4].try_into().unwrap()) as usize;
        let d = u32::from_be_bytes(stts[off + 4..off + 8].try_into().unwrap());
        let remaining = sample_count.saturating_sub(deltas.len());
        if cnt > remaining {
            return Err(TrimError::InvalidMp4("stts sample count exceeds stsz"));
        }
        deltas.extend(std::iter::repeat_n(d, cnt));
    }
    if deltas.len() != sample_count {
        return Err(TrimError::InvalidMp4("stts sample count mismatch"));
    }

    // 3. Chunk offsets (`stco` or `co64`)
    let chunk_offsets: Vec<u64> = if let Some(stco) = find_child_box(stbl, b"stco") {
        if stco.len() < 8 {
            return Err(TrimError::InvalidMp4("truncated stco"));
        }
        let n = u32::from_be_bytes(stco[4..8].try_into().unwrap()) as usize;
        if n > MAX_MP4_SAMPLES {
            return Err(TrimError::InvalidMp4("stco chunk count exceeds limit"));
        }
        let needed = n
            .checked_mul(4)
            .and_then(|b| b.checked_add(8))
            .ok_or(TrimError::InvalidMp4("stco entry overflow"))?;
        if needed > stco.len() {
            return Err(TrimError::InvalidMp4("stco entry overflow"));
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let off = 8 + i * 4;
            out.push(u64::from(u32::from_be_bytes(
                stco[off..off + 4].try_into().unwrap(),
            )));
        }
        out
    } else if let Some(co64) = find_child_box(stbl, b"co64") {
        if co64.len() < 8 {
            return Err(TrimError::InvalidMp4("truncated co64"));
        }
        let n = u32::from_be_bytes(co64[4..8].try_into().unwrap()) as usize;
        if n > MAX_MP4_SAMPLES {
            return Err(TrimError::InvalidMp4("co64 chunk count exceeds limit"));
        }
        let needed = n
            .checked_mul(8)
            .and_then(|b| b.checked_add(8))
            .ok_or(TrimError::InvalidMp4("co64 entry overflow"))?;
        if needed > co64.len() {
            return Err(TrimError::InvalidMp4("co64 entry overflow"));
        }
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let off = 8 + i * 8;
            out.push(u64::from_be_bytes(co64[off..off + 8].try_into().unwrap()));
        }
        out
    } else {
        return Err(TrimError::InvalidMp4("missing stco/co64"));
    };

    // 4. Sample-to-chunk mapping (`stsc`)
    if stsc.len() < 8 {
        return Err(TrimError::InvalidMp4("truncated stsc"));
    }
    let stsc_entries = u32::from_be_bytes(stsc[4..8].try_into().unwrap()) as usize;
    if stsc_entries > MAX_MP4_SAMPLES {
        return Err(TrimError::InvalidMp4("stsc entry count exceeds limit"));
    }
    let stsc_needed = stsc_entries
        .checked_mul(12)
        .and_then(|b| b.checked_add(8))
        .ok_or(TrimError::InvalidMp4("stsc entry overflow"))?;
    if stsc_needed > stsc.len() {
        return Err(TrimError::InvalidMp4("stsc entry overflow"));
    }
    let total_chunks = u32::try_from(chunk_offsets.len())
        .map_err(|_| TrimError::InvalidMp4("chunk count overflow"))?;
    let mut runs: Vec<(u32, u32)> = Vec::with_capacity(stsc_entries);
    let mut prev_first_chunk = 0_u32;
    for i in 0..stsc_entries {
        let off = 8 + i * 12;
        let first_chunk = u32::from_be_bytes(stsc[off..off + 4].try_into().unwrap());
        let samples_per_chunk = u32::from_be_bytes(stsc[off + 4..off + 8].try_into().unwrap());
        if first_chunk == 0 || first_chunk <= prev_first_chunk || first_chunk > total_chunks {
            return Err(TrimError::InvalidMp4("invalid stsc first_chunk"));
        }
        if samples_per_chunk == 0 {
            return Err(TrimError::InvalidMp4("invalid stsc samples_per_chunk"));
        }
        prev_first_chunk = first_chunk;
        runs.push((first_chunk, samples_per_chunk));
    }
    if sample_count > 0 && runs.first().is_none_or(|&(fc, _)| fc != 1) {
        return Err(TrimError::InvalidMp4("stsc missing chunk 1"));
    }

    let mut samples = Vec::with_capacity(sample_count);
    let mut sample_idx = 0_usize;
    let total_chunks_end = total_chunks
        .checked_add(1)
        .ok_or(TrimError::InvalidMp4("chunk count overflow"))?;
    for (run_i, &(first_chunk, spc)) in runs.iter().enumerate() {
        let next_first = runs.get(run_i + 1).map_or(total_chunks_end, |&(fc, _)| fc);
        for chunk_1based in first_chunk..next_first {
            let &base_off = chunk_offsets
                .get((chunk_1based - 1) as usize)
                .ok_or(TrimError::InvalidMp4("stsc references missing chunk"))?;
            let mut cursor = base_off;
            for _ in 0..spc {
                if sample_idx >= sample_count {
                    return Err(TrimError::InvalidMp4("stsc sample count exceeds stsz"));
                }
                let sz = sizes[sample_idx];
                let next_cursor = cursor
                    .checked_add(u64::from(sz))
                    .ok_or(TrimError::InvalidMp4("sample offset overflow"))?;
                samples.push(SampleLoc {
                    offset: cursor,
                    size: sz,
                    delta_ticks: deltas[sample_idx],
                });
                cursor = next_cursor;
                sample_idx += 1;
            }
        }
    }
    if sample_idx != sample_count {
        return Err(TrimError::InvalidMp4("stsc sample count mismatch"));
    }

    Ok(samples)
}

fn cumulative_sample_times(samples: &[SampleLoc]) -> Result<Vec<u64>, TrimError> {
    cumulative_sample_times_from(samples, 0)
}

fn cumulative_sample_times_from(
    samples: &[SampleLoc],
    initial_ticks: u64,
) -> Result<Vec<u64>, TrimError> {
    let mut times = Vec::with_capacity(samples.len());
    let mut acc = initial_ticks;
    for s in samples {
        times.push(acc);
        acc = acc
            .checked_add(u64::from(s.delta_ticks))
            .ok_or(TrimError::InvalidMp4("sample timestamp overflow"))?;
    }
    Ok(times)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use replay_core::{
        AvcCodecConfig, EncodedAudioPacket, EncodedVideoPacket, HNS_PER_SECOND, QpcTimestamp,
    };

    use super::*;
    use crate::{NamedAudioTrackInput, write_av_mp4_tracks_file};

    #[test]
    fn lossless_trim_slices_three_track_mp4_on_idr_boundary() {
        let dir = std::env::temp_dir().join("clipping-vid-app-trim-test");
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("source.mp4");
        let dst = dir.join("trimmed.mp4");

        let vcfg = AvcCodecConfig {
            sps: vec![0x67, 0x64, 0x00, 0x28, 0xAC],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
            width: 1920,
            height: 1080,
            fps: 30,
        };
        let acfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);

        // Build 6 seconds @ 30 fps (180 frames), IDR every 2 seconds (frame 0, 60, 120).
        let frame_hns = HNS_PER_SECOND / 30;
        let mut v_pkts = Vec::new();
        for i in 0..180_i64 {
            let is_idr = i % 60 == 0;
            let nal = if is_idr { 0x65_u8 } else { 0x41_u8 };
            v_pkts.push(EncodedVideoPacket {
                pts_hns: QpcTimestamp::from_hns(i * frame_hns),
                dts_hns: QpcTimestamp::from_hns(i * frame_hns),
                duration_hns: frame_hns,
                is_keyframe: is_idr,
                data: Arc::from([0, 0, 0, 1, nal, (i & 0xFF) as u8, 0xAA, 0xBB]),
            });
        }
        // 6 seconds of 48 kHz AAC (~281 frames) on TWO separate audio tracks (System + Mic).
        let a_hns = (1024 * HNS_PER_SECOND) / 48_000;
        let sys_pkts: Vec<EncodedAudioPacket> = (0..281_i64)
            .map(|i| EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(i * a_hns),
                duration_hns: a_hns,
                data: Arc::from([0x21, 0x10, 0x04, (i & 0xFF) as u8]),
            })
            .collect();
        let mic_pkts: Vec<EncodedAudioPacket> = (0..281_i64)
            .map(|i| EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(i * a_hns),
                duration_hns: a_hns,
                data: Arc::from([0x21, 0x11, 0x05, (i & 0xFF) as u8]),
            })
            .collect();

        write_av_mp4_tracks_file(
            &src,
            &vcfg,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "SystemSound",
                    config: &acfg,
                    packets: &sys_pkts,
                },
                NamedAudioTrackInput {
                    label: "Microphone",
                    config: &acfg,
                    packets: &mic_pkts,
                },
            ],
        )
        .expect("write 3-track source mp4");

        let full_dur = probe_mp4_duration_secs(&src).expect("probe duration");
        assert!((full_dur - 6.0).abs() < 0.1);

        // Request trim 2.4s..5.0s -> should snap start cleanly back to IDR at 2.0s!
        let summary = trim_mp4_lossless(&src, &dst, 2.4, 5.0).expect("lossless trim");
        assert!((summary.actual_start_secs - 2.0).abs() < 0.05);
        assert!(summary.duration_secs >= 2.9 && summary.duration_secs <= 3.2);
        assert_eq!(summary.audio_tracks, 2);

        let trimmed_dur = probe_mp4_duration_secs(&dst).expect("probe trimmed duration");
        assert!((trimmed_dur - summary.duration_secs).abs() < 0.05);

        // Verify fast pure-Rust `probe_mp4_info`, `estimate_trimmed_mp4_size`, and `remux_mp4_with_audio`.
        let info = probe_mp4_info(&src).expect("probe_mp4_info");
        assert!(info.is_h264());
        assert!(!info.is_hdr());
        assert_eq!(info.bit_depth, 8);
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert!((info.fps - 30.0).abs() < 0.5);
        assert_eq!(info.audio_tracks.len(), 2);
        assert_eq!(info.audio_tracks[0].label, "SystemSound");
        assert_eq!(info.audio_tracks[1].label, "Microphone");
        assert!(info.supports_lossless_mux());

        let est = estimate_trimmed_mp4_size(&src, 2.4, 5.0).expect("estimate trim");
        assert!((est.actual_start_secs - 2.0).abs() < 0.05);
        assert!(est.estimated_total_bytes > est.video_bytes + est.audio_bytes);

        let remuxed = dir.join("remuxed_single_audio.mp4");
        let single_audio =
            PreparedAudioTrack::from_encoded_packets("SoundHandler", acfg, &sys_pkts)
                .expect("from_encoded_packets");
        assert!(single_audio.payload_bytes() > 0);
        let remux_sum = remux_mp4_with_audio(&src, &remuxed, 0.0, 6.0, &[single_audio])
            .expect("remux_mp4_with_audio");
        assert_eq!(remux_sum.audio_tracks, 1);
        let remux_info = probe_mp4_info(&remuxed).expect("probe remuxed");
        assert_eq!(remux_info.audio_tracks.len(), 1);
        assert_eq!(remux_info.audio_tracks[0].label, "SoundHandler");

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);
        let _ = std::fs::remove_file(&remuxed);
    }

    #[test]
    fn probe_detects_hevc_10bit_hdr_and_incomplete_recording() {
        use crate::write_video_av_mp4_tracks_file;
        use replay_core::{HevcCodecConfig, VideoCodecConfig};

        let dir = std::env::temp_dir().join("clipping-vid-app-probe-hdr-test");
        let _ = std::fs::create_dir_all(&dir);
        let hdr_path = dir.join("hdr10.mp4");
        let partial_path = dir.join("recording.mp4");

        let hevc = VideoCodecConfig::Hevc(HevcCodecConfig {
            vps: vec![0x40, 0x01, 0x0C, 0x01],
            sps: vec![0x42, 0x01, 0x01, 0x02],
            pps: vec![0x44, 0x01, 0xC0, 0xF7],
            width: 2560,
            height: 1440,
            fps: 60,
            hdr_10bit: true,
        });
        let frame_hns = HNS_PER_SECOND / 60;
        let pkts = vec![
            EncodedVideoPacket {
                pts_hns: QpcTimestamp::from_hns(0),
                dts_hns: QpcTimestamp::from_hns(0),
                duration_hns: frame_hns,
                is_keyframe: true,
                data: Arc::from([0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB]),
            },
            EncodedVideoPacket {
                pts_hns: QpcTimestamp::from_hns(frame_hns),
                dts_hns: QpcTimestamp::from_hns(frame_hns),
                duration_hns: frame_hns,
                is_keyframe: false,
                data: Arc::from([0, 0, 0, 1, 0x02, 0x01, 0xCC, 0xDD]),
            },
        ];
        write_video_av_mp4_tracks_file(&hdr_path, &hevc, &pkts, &[]).expect("write hdr10 mp4");

        let info = probe_mp4_info(&hdr_path).expect("probe hdr10");
        assert!(!info.is_h264());
        assert_eq!(&info.video_fourcc, b"hvc1");
        assert_eq!(info.bit_depth, 10);
        assert!(info.is_hdr());
        assert!(info.is_pq_hdr());
        assert_eq!(info.color_transfer, Some(16));
        assert_eq!((info.width, info.height), (2560, 1440));

        // 10-bit SDR (bit_depth == 10 with BT.709 transfer 1) must NOT be misclassified as HDR!
        let mut sdr10_bytes = std::fs::read(&hdr_path).unwrap();
        let pq_nclx = [b'n', b'c', b'l', b'x', 0, 9, 0, 16, 0, 9, 0];
        let bt709_nclx = [b'n', b'c', b'l', b'x', 0, 1, 0, 1, 0, 1, 0];
        let pos = sdr10_bytes
            .windows(pq_nclx.len())
            .position(|w| w == pq_nclx)
            .expect("PQ colr box present");
        sdr10_bytes[pos..pos + bt709_nclx.len()].copy_from_slice(&bt709_nclx);
        let sdr10_path = dir.join("sdr10.mp4");
        std::fs::write(&sdr10_path, &sdr10_bytes).unwrap();
        let sdr10_info = probe_mp4_info(&sdr10_path).expect("probe sdr10");
        assert_eq!(sdr10_info.bit_depth, 10);
        assert_eq!(sdr10_info.color_transfer, Some(1));
        assert!(!sdr10_info.is_hdr(), "10-bit BT.709 SDR must not flag HDR");
        assert!(!sdr10_info.is_pq_hdr());
        let _ = std::fs::remove_file(&sdr10_path);

        // File with only `ftyp` + `mdat` (no `moov` yet) reports `IncompleteRecording`.
        std::fs::write(&partial_path, b"\x00\x00\x00\x10ftypisom\x00\x00\x02\x00").unwrap();
        let err = probe_mp4_info(&partial_path).unwrap_err();
        assert!(matches!(err, TrimError::IncompleteRecording));

        let _ = std::fs::remove_file(&hdr_path);
        let _ = std::fs::remove_file(&partial_path);
    }

    #[test]
    fn seven_track_mp4_sets_alternate_group_and_rewrite_preserves_video_losslessly() {
        let dir = std::env::temp_dir().join("clipping-vid-app-seven-track-test");
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("seven_track_src.mp4");
        let remix_out = dir.join("seven_track_remix.mp4");
        let silent_out = dir.join("seven_track_silent.mp4");

        let vcfg = AvcCodecConfig {
            sps: vec![0x67, 0x64, 0x00, 0x28, 0xAC],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
            width: 1920,
            height: 1080,
            fps: 60,
        };
        let acfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);
        let frame_hns = HNS_PER_SECOND / 60;
        let v_pkts: Vec<EncodedVideoPacket> = (0..120_i64)
            .map(|i| {
                let is_idr = i % 60 == 0;
                let nal = if is_idr { 0x65_u8 } else { 0x41_u8 };
                EncodedVideoPacket {
                    pts_hns: QpcTimestamp::from_hns(i * frame_hns),
                    dts_hns: QpcTimestamp::from_hns(i * frame_hns),
                    duration_hns: frame_hns,
                    is_keyframe: is_idr,
                    data: Arc::from([0, 0, 0, 1, nal, (i & 0xFF) as u8, 0x5A, 0xA5]),
                }
            })
            .collect();
        let a_hns = (1024 * HNS_PER_SECOND) / 48_000;
        let labels = [
            "MasterMix",
            "DesktopAll",
            "Game",
            "VoiceChat",
            "Browsers",
            "Music",
            "Microphone",
        ];
        let per_track_pkts: Vec<Vec<EncodedAudioPacket>> = (0..labels.len())
            .map(|t| {
                (0..94_i64)
                    .map(|i| EncodedAudioPacket {
                        pts_hns: QpcTimestamp::from_hns(i * a_hns),
                        duration_hns: a_hns,
                        data: Arc::from([0x21, 0x10 + t as u8, 0x04, (i & 0xFF) as u8]),
                    })
                    .collect()
            })
            .collect();
        let inputs: Vec<NamedAudioTrackInput<'_>> = labels
            .iter()
            .zip(per_track_pkts.iter())
            .map(|(label, packets)| NamedAudioTrackInput {
                label,
                config: &acfg,
                packets,
            })
            .collect();

        write_av_mp4_tracks_file(&src, &vcfg, &v_pkts, &inputs).expect("write 7-track mp4");
        let original_bytes = std::fs::read(&src).expect("read original");

        let probed = probe_mp4_audio_tracks(&src).expect("probe 7 tracks");
        assert_eq!(probed.len(), 7);
        for (idx, info) in probed.iter().enumerate() {
            assert_eq!(info.index, idx);
            assert_eq!(info.label, labels[idx]);
            assert_eq!(info.sample_rate, 48_000);
            assert_eq!(info.channels, 2);
            assert_eq!(info.sample_count, 94);
            assert_eq!(info.alternate_group, 1);
            assert_eq!(info.tkhd_flags, if idx == 0 { 0x03 } else { 0x02 });
            if idx > 0 {
                assert!(
                    probed[0].bitrate_bps >= info.bitrate_bps + 8_000,
                    "Track 0 (MasterMix) esds bitrate ({}) must strictly exceed track {} ({}) by >= 8 kbps for Windows MF default selection",
                    probed[0].bitrate_bps,
                    idx,
                    info.bitrate_bps
                );
            }
        }

        let extracted = extract_all_mp4_audio_tracks(&src).expect("extract all audio tracks");
        assert_eq!(extracted.len(), 7);
        assert_eq!(extracted[3].label(), "VoiceChat");
        assert_eq!(extracted[3].sample_count(), 94);

        // Must refuse overwriting input in-place.
        let err = rewrite_mp4_with_new_audio_tracks(&src, &src, &[])
            .expect_err("must reject in-place overwrite");
        assert!(matches!(err, TrimError::OutputMatchesInput));

        // Rewrite with 1 flattened Remix track.
        let remix_pkts = &per_track_pkts[2];
        let remix_sum = rewrite_mp4_with_new_audio_tracks(
            &src,
            &remix_out,
            &[NamedAudioTrackInput {
                label: "Remix",
                config: &acfg,
                packets: remix_pkts,
            }],
        )
        .expect("rewrite remix");
        assert_eq!(remix_sum.video_samples, 120);
        assert_eq!(remix_sum.audio_samples, 94);

        let remix_probed = probe_mp4_audio_tracks(&remix_out).expect("probe remix");
        assert_eq!(remix_probed.len(), 1);
        assert_eq!(remix_probed[0].label, "Remix");
        assert_eq!(remix_probed[0].alternate_group, 0);
        assert_eq!(remix_probed[0].tkhd_flags, 0x03);

        // Verify original file untouched byte-for-byte.
        assert_eq!(
            std::fs::read(&src).expect("re-read original"),
            original_bytes
        );

        // Verify every single video sample payload matches bit-for-bit between source and remix.
        let read_video_samples = |path: &Path| -> Vec<Vec<u8>> {
            let mut f = File::open(path).expect("open mp4");
            let moov = read_moov_bytes(&mut f).expect("moov");
            for (fourcc, payload) in iter_child_boxes(&moov) {
                if fourcc != *b"trak" {
                    continue;
                }
                let mdia = find_child_box(payload, b"mdia").expect("mdia");
                let hdlr = find_child_box(mdia, b"hdlr").expect("hdlr");
                if &hdlr[8..12] == b"vide" {
                    let minf = find_child_box(mdia, b"minf").expect("minf");
                    let stbl = find_child_box(minf, b"stbl").expect("stbl");
                    let locs = parse_sample_table(stbl).expect("stbl");
                    return locs
                        .into_iter()
                        .map(|loc| {
                            let mut buf = vec![0_u8; loc.size as usize];
                            f.seek(SeekFrom::Start(loc.offset)).expect("seek");
                            f.read_exact(&mut buf).expect("read");
                            buf
                        })
                        .collect();
                }
            }
            panic!("missing video track");
        };
        assert_eq!(read_video_samples(&src), read_video_samples(&remix_out));

        // Rewrite with 0 tracks -> valid silent video-only MP4.
        let silent_sum =
            rewrite_mp4_with_new_audio_tracks(&src, &silent_out, &[]).expect("rewrite silent");
        assert_eq!(silent_sum.video_samples, 120);
        assert_eq!(silent_sum.audio_samples, 0);
        assert!(
            probe_mp4_audio_tracks(&silent_out)
                .expect("probe silent")
                .is_empty()
        );
        assert_eq!(read_video_samples(&src), read_video_samples(&silent_out));

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&remix_out);
        let _ = std::fs::remove_file(&silent_out);
    }

    fn make_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(8 + payload.len());
        out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn sample_table_rejects_oversized_counts_truncated_boxes_bad_stsc_and_overflows() {
        // 1. Oversized `stss` count rejected before allocation.
        let mut bad_stss = vec![0_u8; 8];
        bad_stss[4..8].copy_from_slice(&((MAX_MP4_SAMPLES as u32) + 1).to_be_bytes());
        assert!(matches!(
            parse_stss(&bad_stss),
            Err(TrimError::InvalidMp4("stss entry count exceeds limit"))
        ));

        // 2. Truncated `stco` rejected instead of silently clamping.
        let mut stsz = vec![0_u8; 12];
        stsz[4..8].copy_from_slice(&16_u32.to_be_bytes()); // default_size = 16
        stsz[8..12].copy_from_slice(&1_u32.to_be_bytes()); // sample_count = 1
        let mut stts = vec![0_u8; 16];
        stts[4..8].copy_from_slice(&1_u32.to_be_bytes());
        stts[8..12].copy_from_slice(&1_u32.to_be_bytes());
        stts[12..16].copy_from_slice(&3000_u32.to_be_bytes());
        let mut stsc = vec![0_u8; 20];
        stsc[4..8].copy_from_slice(&1_u32.to_be_bytes());
        stsc[8..12].copy_from_slice(&1_u32.to_be_bytes());
        stsc[12..16].copy_from_slice(&1_u32.to_be_bytes());
        stsc[16..20].copy_from_slice(&1_u32.to_be_bytes());
        let mut trunc_stco = vec![0_u8; 8];
        trunc_stco[4..8].copy_from_slice(&4_u32.to_be_bytes()); // declares 4 chunks, 0 bytes follow
        let mut stbl_trunc = Vec::new();
        stbl_trunc.extend(make_box(b"stsz", &stsz));
        stbl_trunc.extend(make_box(b"stts", &stts));
        stbl_trunc.extend(make_box(b"stsc", &stsc));
        stbl_trunc.extend(make_box(b"stco", &trunc_stco));
        assert!(matches!(
            parse_sample_table(&stbl_trunc),
            Err(TrimError::InvalidMp4("stco entry overflow"))
        ));

        // 3. Invalid `stsc` first_chunk == 0 rejected.
        let mut bad_stsc = stsc.clone();
        bad_stsc[8..12].copy_from_slice(&0_u32.to_be_bytes());
        let mut ok_co64 = vec![0_u8; 16];
        ok_co64[4..8].copy_from_slice(&1_u32.to_be_bytes());
        ok_co64[8..16].copy_from_slice(&100_u64.to_be_bytes());
        let mut stbl_bad_stsc = Vec::new();
        stbl_bad_stsc.extend(make_box(b"stsz", &stsz));
        stbl_bad_stsc.extend(make_box(b"stts", &stts));
        stbl_bad_stsc.extend(make_box(b"stsc", &bad_stsc));
        stbl_bad_stsc.extend(make_box(b"co64", &ok_co64));
        assert!(matches!(
            parse_sample_table(&stbl_bad_stsc),
            Err(TrimError::InvalidMp4("invalid stsc first_chunk"))
        ));

        // 4. `co64` near u64::MAX triggers checked sample offset overflow.
        let mut overflow_co64 = vec![0_u8; 16];
        overflow_co64[4..8].copy_from_slice(&1_u32.to_be_bytes());
        overflow_co64[8..16].copy_from_slice(&(u64::MAX - 4).to_be_bytes());
        let mut stbl_off = Vec::new();
        stbl_off.extend(make_box(b"stsz", &stsz));
        stbl_off.extend(make_box(b"stts", &stts));
        stbl_off.extend(make_box(b"stsc", &stsc));
        stbl_off.extend(make_box(b"co64", &overflow_co64));
        assert!(matches!(
            parse_sample_table(&stbl_off),
            Err(TrimError::InvalidMp4("sample offset overflow"))
        ));

        // 5. `cumulative_sample_times_from` catches u64 timestamp overflow cleanly.
        let near_max = [SampleLoc {
            offset: 0,
            size: 1,
            delta_ticks: 10,
        }];
        assert!(matches!(
            cumulative_sample_times_from(&near_max, u64::MAX - 5),
            Err(TrimError::InvalidMp4("sample timestamp overflow"))
        ));

        // 6. Inconsistent `stts` (both excess and missing sample deltas) rejected.
        let mut stts_excess = stts.clone();
        stts_excess[8..12].copy_from_slice(&2_u32.to_be_bytes()); // 2 > stsz sample_count 1
        let mut stbl_stts_excess = Vec::new();
        stbl_stts_excess.extend(make_box(b"stsz", &stsz));
        stbl_stts_excess.extend(make_box(b"stts", &stts_excess));
        stbl_stts_excess.extend(make_box(b"stsc", &stsc));
        stbl_stts_excess.extend(make_box(b"co64", &ok_co64));
        assert!(matches!(
            parse_sample_table(&stbl_stts_excess),
            Err(TrimError::InvalidMp4("stts sample count exceeds stsz"))
        ));

        let mut stts_short = vec![0_u8; 8];
        stts_short[4..8].copy_from_slice(&0_u32.to_be_bytes()); // 0 < stsz sample_count 1
        let mut stbl_stts_short = Vec::new();
        stbl_stts_short.extend(make_box(b"stsz", &stsz));
        stbl_stts_short.extend(make_box(b"stts", &stts_short));
        stbl_stts_short.extend(make_box(b"stsc", &stsc));
        stbl_stts_short.extend(make_box(b"co64", &ok_co64));
        assert!(matches!(
            parse_sample_table(&stbl_stts_short),
            Err(TrimError::InvalidMp4("stts sample count mismatch"))
        ));

        // 7. Invalid `stsc` (samples_per_chunk == 0, out-of-range first_chunk, incomplete/excess coverage) rejected.
        let mut zero_spc = stsc.clone();
        zero_spc[12..16].copy_from_slice(&0_u32.to_be_bytes());
        let mut stbl_zero_spc = Vec::new();
        stbl_zero_spc.extend(make_box(b"stsz", &stsz));
        stbl_zero_spc.extend(make_box(b"stts", &stts));
        stbl_zero_spc.extend(make_box(b"stsc", &zero_spc));
        stbl_zero_spc.extend(make_box(b"co64", &ok_co64));
        assert!(matches!(
            parse_sample_table(&stbl_zero_spc),
            Err(TrimError::InvalidMp4("invalid stsc samples_per_chunk"))
        ));

        let mut oob_chunk = stsc.clone();
        oob_chunk[8..12].copy_from_slice(&2_u32.to_be_bytes()); // chunk 2 > 1 chunk in co64
        let mut stbl_oob_chunk = Vec::new();
        stbl_oob_chunk.extend(make_box(b"stsz", &stsz));
        stbl_oob_chunk.extend(make_box(b"stts", &stts));
        stbl_oob_chunk.extend(make_box(b"stsc", &oob_chunk));
        stbl_oob_chunk.extend(make_box(b"co64", &ok_co64));
        assert!(matches!(
            parse_sample_table(&stbl_oob_chunk),
            Err(TrimError::InvalidMp4("invalid stsc first_chunk"))
        ));

        let mut stsz_two = stsz.clone();
        stsz_two[8..12].copy_from_slice(&2_u32.to_be_bytes());
        let mut stts_two = stts.clone();
        stts_two[8..12].copy_from_slice(&2_u32.to_be_bytes());
        let mut stbl_incomplete = Vec::new();
        stbl_incomplete.extend(make_box(b"stsz", &stsz_two));
        stbl_incomplete.extend(make_box(b"stts", &stts_two));
        stbl_incomplete.extend(make_box(b"stsc", &stsc)); // only maps 1 sample across 1 chunk
        stbl_incomplete.extend(make_box(b"co64", &ok_co64));
        assert!(matches!(
            parse_sample_table(&stbl_incomplete),
            Err(TrimError::InvalidMp4("stsc sample count mismatch"))
        ));

        let mut excess_spc = stsc.clone();
        excess_spc[12..16].copy_from_slice(&2_u32.to_be_bytes()); // maps 2 > stsz sample_count 1
        let mut stbl_excess_spc = Vec::new();
        stbl_excess_spc.extend(make_box(b"stsz", &stsz));
        stbl_excess_spc.extend(make_box(b"stts", &stts));
        stbl_excess_spc.extend(make_box(b"stsc", &excess_spc));
        stbl_excess_spc.extend(make_box(b"co64", &ok_co64));
        assert!(matches!(
            parse_sample_table(&stbl_excess_spc),
            Err(TrimError::InvalidMp4("stsc sample count exceeds stsz"))
        ));
    }

    #[test]
    fn interleaved_multitrack_extraction_streaming_and_trim_match_exact_payloads() {
        use crate::{StreamingAudioTrackConfig, StreamingMp4Writer};
        use replay_core::VideoCodecConfig;

        let dir = std::env::temp_dir().join("clipping-vid-app-interleaved-7t-test");
        let _ = std::fs::create_dir_all(&dir);
        let src = dir.join("interleaved_7t.mp4");
        let trimmed = dir.join("interleaved_7t_trimmed.mp4");
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&trimmed);

        let vcfg = VideoCodecConfig::Avc(AvcCodecConfig {
            sps: vec![0x67, 0x64, 0x00, 0x28, 0xAC],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
            width: 1920,
            height: 1080,
            fps: 30,
        });
        let acfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);
        let labels = [
            "MasterMix",
            "DesktopAll",
            "Game",
            "VoiceChat",
            "Browsers",
            "Music",
            "Microphone",
        ];
        let track_cfgs: Vec<StreamingAudioTrackConfig> = labels
            .iter()
            .map(|&l| StreamingAudioTrackConfig {
                label: l.to_string(),
                config: acfg.clone(),
            })
            .collect();

        let mut writer =
            StreamingMp4Writer::create(&src, vcfg, track_cfgs).expect("create streaming writer");

        // 6 seconds @ 30 fps (180 frames, IDR every 60 frames = 2.0s) interleaved with
        // 7 audio tracks (~281 AAC frames per track @ 48 kHz).
        let frame_hns = HNS_PER_SECOND / 30;
        let a_hns = (1024 * HNS_PER_SECOND) / 48_000;
        let total_audio = 281_usize;
        let mut expected_audio: Vec<Vec<Vec<u8>>> = (0..labels.len())
            .map(|_| Vec::with_capacity(total_audio))
            .collect();

        let mut next_a = 0_usize;
        for f_idx in 0..180_usize {
            let is_idr = f_idx % 60 == 0;
            let nal = if is_idr { 0x65_u8 } else { 0x41_u8 };
            writer
                .push_video_packet(&EncodedVideoPacket {
                    pts_hns: QpcTimestamp::from_hns(f_idx as i64 * frame_hns),
                    dts_hns: QpcTimestamp::from_hns(f_idx as i64 * frame_hns),
                    duration_hns: frame_hns,
                    is_keyframe: is_idr,
                    data: Arc::from([0, 0, 0, 1, nal, (f_idx & 0xFF) as u8, 0xCA, 0xFE]),
                })
                .expect("push video");

            let target_a = (((f_idx + 1) * total_audio) / 180).min(total_audio);
            for a_idx in next_a..target_a {
                for (t_idx, exp) in expected_audio.iter_mut().enumerate() {
                    let payload = vec![
                        0x21,
                        t_idx as u8,
                        ((a_idx >> 8) & 0xFF) as u8,
                        (a_idx & 0xFF) as u8,
                        ((t_idx * 31 + a_idx * 17) & 0xFF) as u8,
                    ];
                    exp.push(payload.clone());
                    writer
                        .push_audio_packet(
                            t_idx,
                            &EncodedAudioPacket {
                                pts_hns: QpcTimestamp::from_hns(a_idx as i64 * a_hns),
                                duration_hns: a_hns,
                                data: Arc::from(payload),
                            },
                        )
                        .expect("push audio");
                }
            }
            next_a = target_a;
        }
        writer.finalize().expect("finalize streaming mp4");

        // 1. Full extraction matches every track and sample payload bit-for-bit.
        let extracted_all = extract_all_mp4_audio_tracks(&src).expect("extract_all");
        assert_eq!(extracted_all.len(), labels.len());
        for (t_idx, track) in extracted_all.iter().enumerate() {
            assert_eq!(track.label(), labels[t_idx]);
            assert_eq!(track.sample_count(), total_audio);
            let got: Vec<&[u8]> = track.sample_bytes().collect();
            let want: Vec<&[u8]> = expected_audio[t_idx].iter().map(Vec::as_slice).collect();
            assert_eq!(got, want, "track {t_idx} full extraction mismatch");
        }

        // 2. Streaming reader matches both sequentially and across backward/forward random seeks.
        let mut streams = open_mp4_audio_track_streams(&src).expect("open streams");
        assert_eq!(streams.len(), labels.len());
        let mut scratch = Vec::new();
        for (t_idx, stream) in streams.iter_mut().enumerate() {
            for (idx, want) in expected_audio[t_idx].iter().enumerate() {
                assert!(
                    stream
                        .read_sample_into(idx, &mut scratch)
                        .expect("seq read")
                );
                assert_eq!(&scratch, want);
            }
            for &idx in &[total_audio - 1, 10, 200, 12, 0, 150, 149, 280] {
                assert!(
                    stream
                        .read_sample_into(idx, &mut scratch)
                        .expect("seek read")
                );
                assert_eq!(scratch, expected_audio[t_idx][idx]);
            }
            assert!(
                !stream
                    .read_sample_into(total_audio, &mut scratch)
                    .expect("eof")
            );
            assert!(scratch.is_empty());
        }

        // 3. Lossless trim on interleaved 7-track MP4 snaps to IDR at 2.0s and matches
        //    `extract_mp4_audio_tracks` over the exact snapped window bit-for-bit.
        let summary = trim_mp4_lossless(&src, &trimmed, 2.35, 4.9).expect("trim interleaved");
        assert!((summary.actual_start_secs - 2.0).abs() < 0.05);
        assert_eq!(summary.audio_tracks, labels.len());

        let sliced_from_src =
            extract_mp4_audio_tracks(&src, summary.actual_start_secs, summary.actual_end_secs)
                .expect("extract sliced");
        let extracted_trimmed =
            extract_all_mp4_audio_tracks(&trimmed).expect("extract trimmed audio");
        assert_eq!(sliced_from_src.len(), labels.len());
        assert_eq!(extracted_trimmed.len(), labels.len());
        for t_idx in 0..labels.len() {
            assert_eq!(sliced_from_src[t_idx].label(), labels[t_idx]);
            let want: Vec<&[u8]> = sliced_from_src[t_idx].sample_bytes().collect();
            let got: Vec<&[u8]> = extracted_trimmed[t_idx].sample_bytes().collect();
            assert_eq!(got, want, "trimmed track {t_idx} payload mismatch");
            assert!(got.len() > 100 && got.len() < total_audio);
        }

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&trimmed);
    }

    #[test]
    fn buffered_reader_handles_stco_co64_sparse_non_monotonic_zero_size_and_truncated_samples() {
        let dir = std::env::temp_dir().join("clipping-vid-app-sparse-nonmono-test");
        let _ = std::fs::create_dir_all(&dir);

        // Build a synthetic 2-track audio MP4 where:
        // - Track 0 has: normal sample, zero-sized sample, small in-buffer forward gap,
        //   large (>256 KiB) out-of-buffer forward jump, backward in-buffer jump, and
        //   backward out-of-buffer jump.
        // - Track 1 is interleaved with Track 0 in non-monotonic file order and also has a
        //   zero-sized sample.
        // Tested with both 32-bit `stco` and 64-bit `co64` chunk offset tables.
        let build_custom_mp4 = |path: &Path, use_co64: bool, truncate_tail_bytes: usize| {
            let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isommp41");
            let mdat_payload_start = ftyp.len() as u64 + 16;

            // Place distinct payloads at deliberate offsets inside a 320 KiB mdat buffer.
            let mut mdat_data = vec![0xEE_u8; 320 * 1024];
            let t0_payloads: [(&[u8], usize); 6] = [
                (b"T0-S0-first", 64),
                (b"", 9999), // zero-sized sample (offset ignored)
                (b"T0-S2-inbuf-fwd", 1024),
                (b"T0-S3-far-fwd-past-256k", 280 * 1024),
                (b"T0-S4-inbuf-back", 279 * 1024),
                (b"T0-S5-far-back-to-start", 128),
            ];
            let t1_payloads: [(&[u8], usize); 4] = [
                (b"T1-S0-mid", 2048),
                (b"T1-S1-back-before-t0", 16),
                (b"", 0), // zero-sized sample
                (b"T1-S3-tail", 310 * 1024),
            ];
            for &(bytes, rel_off) in t0_payloads.iter().chain(t1_payloads.iter()) {
                if !bytes.is_empty() {
                    mdat_data[rel_off..rel_off + bytes.len()].copy_from_slice(bytes);
                }
            }

            let build_audio_trak = |label: &str, entries: &[(&[u8], usize)]| -> Vec<u8> {
                let sample_count = entries.len() as u32;
                let mut mdhd = vec![0_u8; 24];
                mdhd[12..16].copy_from_slice(&48_000_u32.to_be_bytes());
                mdhd[16..20].copy_from_slice(&(sample_count * 1024).to_be_bytes());

                let mut hdlr = vec![0_u8; 24];
                hdlr[8..12].copy_from_slice(b"soun");
                hdlr.extend_from_slice(label.as_bytes());
                hdlr.push(0);

                let mut mp4a = vec![0_u8; 28];
                mp4a[16..18].copy_from_slice(&2_u16.to_be_bytes());
                mp4a[24..28].copy_from_slice(&(48_000_u32 << 16).to_be_bytes());
                let mut stsd = vec![0_u8; 8];
                stsd[4..8].copy_from_slice(&1_u32.to_be_bytes());
                stsd.extend(make_box(b"mp4a", &mp4a));

                let mut stts = vec![0_u8; 16];
                stts[4..8].copy_from_slice(&1_u32.to_be_bytes());
                stts[8..12].copy_from_slice(&sample_count.to_be_bytes());
                stts[12..16].copy_from_slice(&1024_u32.to_be_bytes());

                let mut stsc = vec![0_u8; 20];
                stsc[4..8].copy_from_slice(&1_u32.to_be_bytes());
                stsc[8..12].copy_from_slice(&1_u32.to_be_bytes());
                stsc[12..16].copy_from_slice(&1_u32.to_be_bytes());
                stsc[16..20].copy_from_slice(&1_u32.to_be_bytes());

                let mut stsz = vec![0_u8; 12 + entries.len() * 4];
                stsz[8..12].copy_from_slice(&sample_count.to_be_bytes());
                for (i, &(bytes, _)) in entries.iter().enumerate() {
                    let off = 12 + i * 4;
                    stsz[off..off + 4].copy_from_slice(&(bytes.len() as u32).to_be_bytes());
                }

                let chunk_box = if use_co64 {
                    let mut co64 = vec![0_u8; 8 + entries.len() * 8];
                    co64[4..8].copy_from_slice(&sample_count.to_be_bytes());
                    for (i, &(_, rel_off)) in entries.iter().enumerate() {
                        let off = 8 + i * 8;
                        let abs = mdat_payload_start + rel_off as u64;
                        co64[off..off + 8].copy_from_slice(&abs.to_be_bytes());
                    }
                    make_box(b"co64", &co64)
                } else {
                    let mut stco = vec![0_u8; 8 + entries.len() * 4];
                    stco[4..8].copy_from_slice(&sample_count.to_be_bytes());
                    for (i, &(_, rel_off)) in entries.iter().enumerate() {
                        let off = 8 + i * 4;
                        let abs = (mdat_payload_start + rel_off as u64) as u32;
                        stco[off..off + 4].copy_from_slice(&abs.to_be_bytes());
                    }
                    make_box(b"stco", &stco)
                };

                let mut stbl = Vec::new();
                stbl.extend(make_box(b"stsd", &stsd));
                stbl.extend(make_box(b"stts", &stts));
                stbl.extend(make_box(b"stsc", &stsc));
                stbl.extend(make_box(b"stsz", &stsz));
                stbl.extend(chunk_box);

                let mut mdia = Vec::new();
                mdia.extend(make_box(b"mdhd", &mdhd));
                mdia.extend(make_box(b"hdlr", &hdlr));
                mdia.extend(make_box(b"minf", &make_box(b"stbl", &stbl)));
                make_box(b"trak", &make_box(b"mdia", &mdia))
            };

            let mut mvhd = vec![0_u8; 100];
            mvhd[12..16].copy_from_slice(&48_000_u32.to_be_bytes());
            mvhd[16..20].copy_from_slice(&(6_u32 * 1024).to_be_bytes());

            let mut moov_payload = Vec::new();
            moov_payload.extend(make_box(b"mvhd", &mvhd));
            moov_payload.extend(build_audio_trak("SparseA", &t0_payloads));
            moov_payload.extend(build_audio_trak("SparseB", &t1_payloads));
            let moov_box = make_box(b"moov", &moov_payload);

            // Put `moov` BEFORE `mdat` when truncating `mdat` so `moov` remains readable and
            // sample reads hit EOF inside `mdat`.
            let mut file_bytes = Vec::new();
            if truncate_tail_bytes > 0 {
                // Recompute offsets with moov before mdat by shifting sample offsets by moov_box.len().
                let shift = moov_box.len();
                let shifted_t0: Vec<(&[u8], usize)> =
                    t0_payloads.iter().map(|&(b, o)| (b, o + shift)).collect();
                let shifted_t1: Vec<(&[u8], usize)> =
                    t1_payloads.iter().map(|&(b, o)| (b, o + shift)).collect();
                let mut moov_shifted = Vec::new();
                moov_shifted.extend(make_box(b"mvhd", &mvhd));
                moov_shifted.extend(build_audio_trak("SparseA", &shifted_t0));
                moov_shifted.extend(build_audio_trak("SparseB", &shifted_t1));
                let moov_shifted_box = make_box(b"moov", &moov_shifted);
                assert_eq!(moov_shifted_box.len(), shift);

                file_bytes.extend_from_slice(&ftyp);
                file_bytes.extend_from_slice(&moov_shifted_box);
                file_bytes.extend_from_slice(&1_u32.to_be_bytes());
                file_bytes.extend_from_slice(b"mdat");
                file_bytes.extend_from_slice(&(16 + mdat_data.len() as u64).to_be_bytes());
                file_bytes.extend_from_slice(&mdat_data[..mdat_data.len() - truncate_tail_bytes]);
            } else {
                file_bytes.extend_from_slice(&ftyp);
                file_bytes.extend_from_slice(&1_u32.to_be_bytes());
                file_bytes.extend_from_slice(b"mdat");
                file_bytes.extend_from_slice(&(16 + mdat_data.len() as u64).to_be_bytes());
                file_bytes.extend_from_slice(&mdat_data);
                file_bytes.extend_from_slice(&moov_box);
            }
            std::fs::write(path, &file_bytes).expect("write custom mp4");
            (
                t0_payloads
                    .iter()
                    .map(|&(b, _)| b.to_vec())
                    .collect::<Vec<_>>(),
                t1_payloads
                    .iter()
                    .map(|&(b, _)| b.to_vec())
                    .collect::<Vec<_>>(),
            )
        };

        for use_co64 in [false, true] {
            let tag = if use_co64 { "co64" } else { "stco" };
            let ok_path = dir.join(format!("sparse_nonmono_{tag}.mp4"));
            let (want_t0, want_t1) = build_custom_mp4(&ok_path, use_co64, 0);

            // Full extraction preserves exact order, sparse/non-monotonic payloads, and zero-sized samples.
            let tracks = extract_all_mp4_audio_tracks(&ok_path).expect("extract_all sparse");
            assert_eq!(tracks.len(), 2);
            assert_eq!(tracks[0].label(), "SparseA");
            assert_eq!(tracks[1].label(), "SparseB");
            assert_eq!(
                tracks[0]
                    .sample_bytes()
                    .map(<[u8]>::to_vec)
                    .collect::<Vec<_>>(),
                want_t0
            );
            assert_eq!(
                tracks[1]
                    .sample_bytes()
                    .map(<[u8]>::to_vec)
                    .collect::<Vec<_>>(),
                want_t1
            );

            // Sliced extraction over samples 1..=4 (1024..5120 ticks @ 48 kHz).
            let start_s = 1024.0 / 48_000.0;
            let end_s = 5120.0 / 48_000.0;
            let sliced =
                extract_mp4_audio_tracks(&ok_path, start_s, end_s).expect("extract sliced");
            assert_eq!(sliced.len(), 2);
            assert_eq!(
                sliced[0]
                    .sample_bytes()
                    .map(<[u8]>::to_vec)
                    .collect::<Vec<_>>(),
                want_t0[1..5].to_vec()
            );
            assert_eq!(
                sliced[1]
                    .sample_bytes()
                    .map(<[u8]>::to_vec)
                    .collect::<Vec<_>>(),
                want_t1[1..4].to_vec()
            );

            // Stream reader handles sparse/non-monotonic jumps and zero-sized samples.
            let mut streams = open_mp4_audio_track_streams(&ok_path).expect("open sparse streams");
            let mut buf = Vec::new();
            for (i, want) in want_t0.iter().enumerate() {
                assert!(streams[0].read_sample_into(i, &mut buf).expect("stream t0"));
                assert_eq!(&buf, want);
            }
            for (i, want) in want_t1.iter().enumerate() {
                assert!(streams[1].read_sample_into(i, &mut buf).expect("stream t1"));
                assert_eq!(&buf, want);
            }

            // Truncated mdat (cuts off T1-S3 at 310 KiB) returns UnexpectedEof cleanly across all APIs.
            let trunc_path = dir.join(format!("sparse_truncated_{tag}.mp4"));
            let _ = build_custom_mp4(&trunc_path, use_co64, 20 * 1024);
            match extract_all_mp4_audio_tracks(&trunc_path) {
                Err(TrimError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
                Err(other) => {
                    panic!("expected UnexpectedEof from extract_all ({tag}), got {other:?}")
                }
                Ok(tracks) => panic!(
                    "expected UnexpectedEof from extract_all ({tag}), got Ok({} tracks)",
                    tracks.len()
                ),
            }
            match extract_mp4_audio_tracks(&trunc_path, 0.0, 1.0) {
                Err(TrimError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
                Err(other) => {
                    panic!("expected UnexpectedEof from extract_sliced ({tag}), got {other:?}")
                }
                Ok(tracks) => panic!(
                    "expected UnexpectedEof from extract_sliced ({tag}), got Ok({} tracks)",
                    tracks.len()
                ),
            }
            let mut t_streams =
                open_mp4_audio_track_streams(&trunc_path).expect("open truncated streams");
            match t_streams[1].read_sample_into(3, &mut buf) {
                Err(TrimError::Io(e)) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
                other => panic!("expected UnexpectedEof from stream ({tag}), got {other:?}"),
            }
            // After an I/O error, subsequent reads of valid earlier samples still succeed.
            assert!(
                t_streams[1]
                    .read_sample_into(0, &mut buf)
                    .expect("recover after eof")
            );
            assert_eq!(buf, want_t1[0]);

            let _ = std::fs::remove_file(&ok_path);
            let _ = std::fs::remove_file(&trunc_path);
        }
    }
}
