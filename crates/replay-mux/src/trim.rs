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
    AudioSampleMeta, ChunkRun, MuxError, MuxSummary, NamedAudioTrackInput, PreparedAudioSampleMeta,
    PreparedAudioTrack, StreamingAudioTrackMeta, VIDEO_TIMESCALE, VideoSampleMeta,
    VideoTrackDescription, build_named_audio_track_metas, open_mp4_buf_writer,
    write_interleaved_av_mp4_with_delay, write_streaming_av_mp4_with_delay,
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

struct StreamedVideoProbe {
    fourcc: [u8; 4],
    width: u32,
    height: u32,
    bit_depth: u8,
    color_transfer: Option<u16>,
    is_hdr_transfer: bool,
    has_ctts: bool,
    timescale: u32,
    total_ticks: u64,
    payload_bytes: u64,
    sample_count: usize,
}

struct StreamedAudioProbe {
    label: String,
    config: AudioCodecConfig,
    timescale: u32,
    total_ticks: u64,
    payload_bytes: u64,
    sample_count: usize,
    tkhd_flags: u32,
    alternate_group: u16,
}

struct VideoStsdSummary {
    fourcc: [u8; 4],
    width: u32,
    height: u32,
    bit_depth: u8,
    color_transfer: Option<u16>,
    is_hdr_transfer: bool,
}

struct ProbeScratch {
    stack: [u8; 2048],
    heap: Vec<u8>,
}

impl ProbeScratch {
    fn new() -> Self {
        Self {
            stack: [0_u8; 2048],
            heap: Vec::new(),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_probe_minf(
    reader: &mut BoundedProbeReader,
    minf: BoxSpan,
    is_video: bool,
    skip_empty: bool,
    ts: u32,
    label: Option<String>,
    tkhd_flags: u32,
    alternate_group: u16,
    video: &mut Option<StreamedVideoProbe>,
    audio_raw: &mut Vec<StreamedAudioProbe>,
    scratch: &mut ProbeScratch,
) -> Result<(), TrimError> {
    let Some(stbl) = find_child_box_span(reader, minf, b"stbl")? else {
        return Ok(());
    };
    let mut video_meta: Option<Result<VideoStsdSummary, TrimError>> = None;
    let mut audio_cfg: Option<Result<AudioCodecConfig, TrimError>> = None;
    let mut stts_totals: Option<(u64, u128)> = None;
    let mut stsz_res: Option<(usize, u64)> = None;
    let mut has_stsc = false;
    let mut has_chunk_offsets = false;
    let mut has_ctts = false;

    let mut spos = stbl.payload_start;
    while let Some(sc) = next_child_box(reader, &mut spos, stbl.payload_end)? {
        match &sc.fourcc {
            b"stsd" if video_meta.is_none() && audio_cfg.is_none() => {
                let stsd_res = reader.read_box_small(sc, &mut scratch.stack, &mut scratch.heap);
                if is_video {
                    video_meta = Some(stsd_res.and_then(|bytes| {
                        let m = parse_video_stsd_meta(bytes)?;
                        Ok(VideoStsdSummary {
                            fourcc: m.fourcc,
                            width: m.width,
                            height: m.height,
                            bit_depth: m.bit_depth,
                            color_transfer: m.color_transfer,
                            is_hdr_transfer: m.is_hdr_transfer,
                        })
                    }));
                } else {
                    audio_cfg = Some(stsd_res.and_then(|bytes| parse_audio_stsd(bytes, ts)));
                }
            }
            b"stts" if stts_totals.is_none() => {
                let (entries, table_off) = read_stts_header(reader, sc)?;
                stts_totals = Some(reader.stream_stts_totals(table_off, entries)?);
            }
            b"stsz" if stsz_res.is_none() => {
                let hdr = read_stsz_header(reader, sc)?;
                let bytes = sum_stsz_range(reader, hdr, 0..hdr.sample_count)?;
                stsz_res = Some((hdr.sample_count, bytes));
            }
            b"stsc" => has_stsc = true,
            b"stco" | b"co64" => has_chunk_offsets = true,
            b"ctts" => has_ctts = true,
            _ => {}
        }
    }

    let (stts_samples, stts_ticks_u128) =
        stts_totals.ok_or(TrimError::InvalidMp4("missing stts"))?;
    if !has_stsc {
        return Err(TrimError::InvalidMp4("missing stsc"));
    }
    let (sample_count, payload_bytes) = stsz_res.ok_or(TrimError::InvalidMp4("missing stsz"))?;
    if !has_chunk_offsets {
        return Err(TrimError::InvalidMp4("missing stco/co64"));
    }
    if stts_samples > sample_count as u64 {
        return Err(TrimError::InvalidMp4("stts sample count exceeds stsz"));
    }
    if stts_samples != sample_count as u64 {
        return Err(TrimError::InvalidMp4("stts sample count mismatch"));
    }
    let total_ticks = u64::try_from(stts_ticks_u128)
        .map_err(|_| TrimError::InvalidMp4("sample timestamp overflow"))?;
    if skip_empty && sample_count == 0 {
        return Ok(());
    }

    if is_video {
        let meta = video_meta.ok_or(TrimError::InvalidMp4("missing video stsd"))??;
        *video = Some(StreamedVideoProbe {
            fourcc: meta.fourcc,
            width: meta.width,
            height: meta.height,
            bit_depth: meta.bit_depth,
            color_transfer: meta.color_transfer,
            is_hdr_transfer: meta.is_hdr_transfer,
            has_ctts,
            timescale: ts,
            total_ticks,
            payload_bytes,
            sample_count,
        });
    } else {
        let config = audio_cfg.ok_or(TrimError::InvalidMp4("missing audio stsd"))??;
        audio_raw.push(StreamedAudioProbe {
            label: label.unwrap_or_else(|| "SoundHandler".to_string()),
            config,
            timescale: ts,
            total_ticks,
            payload_bytes,
            sample_count,
            tkhd_flags,
            alternate_group,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn stream_probe_trak(
    reader: &mut BoundedProbeReader,
    trak: BoxSpan,
    include_video: bool,
    skip_empty: bool,
    check_elst: bool,
    has_elst: &mut bool,
    video: &mut Option<StreamedVideoProbe>,
    audio_raw: &mut Vec<StreamedAudioProbe>,
    scratch: &mut ProbeScratch,
) -> Result<(), TrimError> {
    let audio_start_idx = audio_raw.len();
    let mut tkhd_flags = 0_u32;
    let mut alternate_group = 0_u16;
    let mut seen_tkhd = false;
    let mut seen_edts = false;
    let mut seen_mdia = false;

    let mut tpos = trak.payload_start;
    while let Some(tc) = next_child_box(reader, &mut tpos, trak.payload_end)? {
        match &tc.fourcc {
            b"tkhd" if !seen_tkhd => {
                seen_tkhd = true;
                if let Some((f, a)) = read_tkhd_flags_and_alt_group_span(reader, tc)? {
                    tkhd_flags = f;
                    alternate_group = a;
                    if let Some(pushed) = audio_raw.get_mut(audio_start_idx) {
                        pushed.tkhd_flags = f;
                        pushed.alternate_group = a;
                    }
                }
            }
            b"edts" if check_elst && !seen_edts => {
                seen_edts = true;
                if find_child_box_span(reader, tc, b"elst")?.is_some() {
                    *has_elst = true;
                }
            }
            b"mdia" if !seen_mdia => {
                seen_mdia = true;
                let mut timescale: Option<u32> = None;
                let mut handler: Option<[u8; 4]> = None;
                let mut label: Option<String> = None;
                let mut deferred_minf: Option<BoxSpan> = None;
                let mut skip_track = false;

                let mut mpos = tc.payload_start;
                while let Some(mc) = next_child_box(reader, &mut mpos, tc.payload_end)? {
                    match &mc.fourcc {
                        b"mdhd" if timescale.is_none() => {
                            timescale = Some(read_mdhd_timescale_span(reader, mc)?);
                        }
                        b"hdlr" if handler.is_none() => {
                            if let Some(h) = read_hdlr_type_span(reader, mc)? {
                                let want_v = include_video && h == *b"vide" && video.is_none();
                                let want_a = h == *b"soun";
                                if !want_v && !want_a {
                                    skip_track = true;
                                    break;
                                }
                                if want_a {
                                    label = Some(read_hdlr_name_span(
                                        reader,
                                        mc,
                                        &mut scratch.stack,
                                        &mut scratch.heap,
                                    )?);
                                }
                                handler = Some(h);
                            }
                        }
                        b"minf" if deferred_minf.is_none() => {
                            if let (Some(h), Some(ts)) = (handler, timescale) {
                                stream_probe_minf(
                                    reader,
                                    mc,
                                    h == *b"vide",
                                    skip_empty,
                                    ts,
                                    label.take(),
                                    tkhd_flags,
                                    alternate_group,
                                    video,
                                    audio_raw,
                                    scratch,
                                )?;
                                deferred_minf = Some(BoxSpan {
                                    fourcc: *b"done",
                                    payload_start: 0,
                                    payload_end: 0,
                                });
                            } else {
                                deferred_minf = Some(mc);
                            }
                        }
                        _ => {}
                    }
                }

                if !skip_track
                    && let Some(minf) = deferred_minf
                    && minf.fourcc == *b"minf"
                    && let (Some(h), Some(ts)) = (handler, timescale)
                {
                    stream_probe_minf(
                        reader,
                        minf,
                        h == *b"vide",
                        skip_empty,
                        ts,
                        label,
                        tkhd_flags,
                        alternate_group,
                        video,
                        audio_raw,
                        scratch,
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Inspect an MP4 container in pure Rust (`< 2 ms`, zero Media Foundation loads), computing
/// exact duration, FPS, bitrate, codec, bit depth, HDR flag, and audio track sizes from the
/// sample tables (`stts`/`stsz`/`stsd`) via single-pass forward streaming box traversal without
/// loading `moov` into memory or materializing sample offset tables.
pub fn probe_mp4_info(path: &Path) -> Result<Mp4ProbeInfo, TrimError> {
    let f = File::open(path)?;
    let file_size_bytes = f.metadata()?.len();
    let mut reader = BoundedProbeReader::new(f);
    let moov = locate_moov_span(&mut reader, file_size_bytes)?;

    let mut mvhd_duration_secs = 0.0_f64;
    let mut has_mvhd = false;
    let mut is_fragmented = false;
    let mut has_elst = false;
    let mut video: Option<StreamedVideoProbe> = None;
    let mut audio_raw: Vec<StreamedAudioProbe> = Vec::new();
    let mut scratch = ProbeScratch::new();

    let mut pos = moov.payload_start;
    while let Some(child) = next_child_box(&mut reader, &mut pos, moov.payload_end)? {
        match &child.fourcc {
            b"mvex" => is_fragmented = true,
            b"mvhd" if !has_mvhd => {
                has_mvhd = true;
                if let Ok(d) = read_mvhd_duration_span(&mut reader, child) {
                    mvhd_duration_secs = d;
                }
            }
            b"trak" => {
                stream_probe_trak(
                    &mut reader,
                    child,
                    true,
                    true,
                    true,
                    &mut has_elst,
                    &mut video,
                    &mut audio_raw,
                    &mut scratch,
                )?;
            }
            _ => {}
        }
    }

    let v = video.ok_or(TrimError::InvalidMp4("no supported video track found"))?;
    let duration_secs = if v.total_ticks > 0 && v.timescale > 0 {
        v.total_ticks as f64 / f64::from(v.timescale)
    } else {
        mvhd_duration_secs
    };
    let fps = if duration_secs > 0.001 && v.sample_count > 0 {
        (v.sample_count as f64 / duration_secs).clamp(1.0, 480.0)
    } else {
        60.0
    };
    let video_bitrate_bps = if duration_secs > 0.001 {
        ((v.payload_bytes as f64 * 8.0) / duration_secs).round() as u32
    } else {
        0
    };

    let audio_tracks: Vec<Mp4AudioTrackInfo> = audio_raw
        .into_iter()
        .enumerate()
        .map(|(index, a)| {
            let a_dur = if a.total_ticks > 0 && a.timescale > 0 {
                a.total_ticks as f64 / f64::from(a.timescale)
            } else {
                duration_secs
            };
            let measured_bps = if a_dur > 0.01 && a.payload_bytes > 0 {
                ((a.payload_bytes as f64 * 8.0) / a_dur).round() as u32
            } else {
                a.config.bitrate_bps
            };
            Mp4AudioTrackInfo {
                index,
                label: a.label,
                sample_rate: a.config.sample_rate,
                channels: a.config.channels,
                bitrate_bps: measured_bps.max(1),
                payload_bytes: a.payload_bytes,
                sample_count: a.sample_count,
                duration_secs: a_dur,
                tkhd_flags: a.tkhd_flags,
                alternate_group: a.alternate_group,
            }
        })
        .collect();

    Ok(Mp4ProbeInfo {
        file_size_bytes,
        duration_secs,
        video_fourcc: v.fourcc,
        width: v.width,
        height: v.height,
        fps,
        bit_depth: v.bit_depth,
        color_transfer: v.color_transfer,
        is_hdr_transfer: v.is_hdr_transfer,
        video_payload_bytes: v.payload_bytes,
        video_bitrate_bps,
        video_sample_count: v.sample_count,
        has_ctts: v.has_ctts,
        has_elst,
        is_fragmented,
        audio_tracks,
    })
}

/// Predict exact GOP-snapped trim boundaries and output byte size from the `moov` sample tables
/// without reading `mdat`, loading the full `moov`, or writing a file.
pub fn estimate_trimmed_mp4_size(
    path: &Path,
    start_secs: f64,
    end_secs: f64,
) -> Result<TrimmedSizeEstimate, TrimError> {
    validate_range(start_secs, end_secs)?;
    let f = File::open(path)?;
    let file_len = f.metadata()?.len();
    let mut reader = BoundedProbeReader::new(f);
    let moov = locate_moov_span(&mut reader, file_len)?;

    struct AudioEstimateTrack {
        timescale: u32,
        stts: BoxSpan,
        stsz: StszHeader,
    }

    let mut resolved_video: Option<(ResolvedTrimSpan, u64)> = None;
    let mut pending_audio: Vec<AudioEstimateTrack> = Vec::new();
    let mut audio_bytes = 0_u64;
    let mut audio_samples = 0_usize;
    let mut small_stack = [0_u8; 2048];
    let mut small_heap = Vec::new();

    let mut pos = moov.payload_start;
    while let Some(child) = next_child_box(&mut reader, &mut pos, moov.payload_end)? {
        if child.fourcc != *b"trak" {
            continue;
        }
        let Some(mdia) = find_child_box_span(&mut reader, child, b"mdia")? else {
            continue;
        };
        let mut timescale: Option<u32> = None;
        let mut handler: Option<[u8; 4]> = None;
        let mut minf_span: Option<BoxSpan> = None;
        let mut skip_track = false;

        let mut mpos = mdia.payload_start;
        while let Some(mc) = next_child_box(&mut reader, &mut mpos, mdia.payload_end)? {
            match &mc.fourcc {
                b"mdhd" if timescale.is_none() => {
                    timescale = Some(read_mdhd_timescale_span(&mut reader, mc)?);
                }
                b"hdlr" if handler.is_none() => {
                    if let Some(h) = read_hdlr_type_span(&mut reader, mc)? {
                        let is_v = h == *b"vide";
                        let is_a = h == *b"soun";
                        if (!is_v && !is_a) || (is_v && resolved_video.is_some()) {
                            skip_track = true;
                            break;
                        }
                        handler = Some(h);
                    }
                }
                b"minf" if minf_span.is_none() => {
                    minf_span = Some(mc);
                }
                _ => {}
            }
        }
        if skip_track {
            continue;
        }
        let (Some(handler), Some(timescale), Some(minf)) = (handler, timescale, minf_span) else {
            continue;
        };
        let is_video = handler == *b"vide";
        let Some(stbl) = find_child_box_span(&mut reader, minf, b"stbl")? else {
            continue;
        };

        let mut stsd_valid: Option<Result<(), TrimError>> = None;
        let mut stts_span: Option<BoxSpan> = None;
        let mut stss_span: Option<BoxSpan> = None;
        let mut stsz_hdr: Option<StszHeader> = None;
        let mut has_stsc = false;
        let mut has_chunk_offsets = false;

        let mut spos = stbl.payload_start;
        while let Some(sc) = next_child_box(&mut reader, &mut spos, stbl.payload_end)? {
            match &sc.fourcc {
                b"stsd" if stsd_valid.is_none() => {
                    let res = reader.read_box_small(sc, &mut small_stack, &mut small_heap);
                    stsd_valid = Some(if is_video {
                        res.and_then(|b| parse_video_stsd_meta(b).map(|_| ()))
                    } else {
                        res.and_then(|b| parse_audio_stsd(b, timescale).map(|_| ()))
                    });
                }
                b"stts" if stts_span.is_none() => stts_span = Some(sc),
                b"stss" if stss_span.is_none() => stss_span = Some(sc),
                b"stsc" => has_stsc = true,
                b"stsz" if stsz_hdr.is_none() => {
                    stsz_hdr = Some(read_stsz_header(&mut reader, sc)?)
                }
                b"stco" | b"co64" => has_chunk_offsets = true,
                _ => {}
            }
        }

        let stts = stts_span.ok_or(TrimError::InvalidMp4("missing stts"))?;
        if !has_stsc {
            return Err(TrimError::InvalidMp4("missing stsc"));
        }
        let stsz = stsz_hdr.ok_or(TrimError::InvalidMp4("missing stsz"))?;
        if !has_chunk_offsets {
            return Err(TrimError::InvalidMp4("missing stco/co64"));
        }
        if stsz.sample_count == 0 {
            let (entries, table_off) = read_stts_header(&mut reader, stts)?;
            let (stts_samples, _) = reader.stream_stts_totals(table_off, entries)?;
            if stts_samples > 0 {
                return Err(TrimError::InvalidMp4("stts sample count exceeds stsz"));
            }
            continue;
        }

        if is_video {
            stsd_valid.ok_or(TrimError::InvalidMp4("missing video stsd"))??;
            let span = resolve_video_trim_span_streaming(
                &mut reader,
                stts,
                stss_span,
                stsz.sample_count,
                timescale,
                start_secs,
                end_secs,
            )?;
            let v_bytes = sum_stsz_range(&mut reader, stsz, span.start_idx..span.end_idx + 1)?;
            resolved_video = Some((span, v_bytes));
            for a in pending_audio.drain(..) {
                let range = audio_track_time_range_streaming(
                    &mut reader,
                    a.stts,
                    a.stsz.sample_count,
                    a.timescale,
                    span.actual_start_secs,
                    span.actual_end_secs,
                )?;
                audio_samples += range.len();
                audio_bytes += sum_stsz_range(&mut reader, a.stsz, range)?;
            }
        } else {
            stsd_valid.ok_or(TrimError::InvalidMp4("missing audio stsd"))??;
            if let Some((span, _)) = resolved_video {
                let range = audio_track_time_range_streaming(
                    &mut reader,
                    stts,
                    stsz.sample_count,
                    timescale,
                    span.actual_start_secs,
                    span.actual_end_secs,
                )?;
                audio_samples += range.len();
                audio_bytes += sum_stsz_range(&mut reader, stsz, range)?;
            } else {
                pending_audio.push(AudioEstimateTrack {
                    timescale,
                    stts,
                    stsz,
                });
            }
        }
    }

    let (span, video_bytes) =
        resolved_video.ok_or(TrimError::InvalidMp4("no supported video track found"))?;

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

/// Read the total movie duration (seconds) of an MP4 file directly from its `moov`/`mvhd` box
/// via header-only traversal (zero heap box allocations).
pub fn probe_mp4_duration_secs(path: &Path) -> Result<f64, TrimError> {
    let f = File::open(path)?;
    let file_len = f.metadata()?.len();
    let mut reader = BoundedProbeReader::new(f);
    let moov = locate_moov_span(&mut reader, file_len)?;
    let mvhd = find_child_box_span(&mut reader, moov, b"mvhd")?
        .ok_or(TrimError::InvalidMp4("missing mvhd"))?;
    read_mvhd_duration_span(&mut reader, mvhd)
}

/// Probe all audio (`soun`) tracks inside an MP4 container without decoding media samples or
/// loading `moov` into memory (skips video tracks entirely).
pub fn probe_mp4_audio_tracks(path: &Path) -> Result<Vec<Mp4AudioTrackInfo>, TrimError> {
    let f = File::open(path)?;
    let file_len = f.metadata()?.len();
    let mut reader = BoundedProbeReader::new(f);
    let moov = locate_moov_span(&mut reader, file_len)?;

    let mut ignored_elst = false;
    let mut ignored_video = None;
    let mut audio_raw: Vec<StreamedAudioProbe> = Vec::new();
    let mut scratch = ProbeScratch::new();

    let mut pos = moov.payload_start;
    while let Some(child) = next_child_box(&mut reader, &mut pos, moov.payload_end)? {
        if child.fourcc != *b"trak" {
            continue;
        }
        stream_probe_trak(
            &mut reader,
            child,
            false,
            false,
            false,
            &mut ignored_elst,
            &mut ignored_video,
            &mut audio_raw,
            &mut scratch,
        )?;
    }

    Ok(audio_raw
        .into_iter()
        .enumerate()
        .map(|(index, a)| Mp4AudioTrackInfo {
            index,
            label: a.label,
            sample_rate: a.config.sample_rate,
            channels: a.config.channels,
            bitrate_bps: a.config.bitrate_bps,
            payload_bytes: a.payload_bytes,
            sample_count: a.sample_count,
            duration_secs: a.total_ticks as f64 / f64::from(a.timescale),
            tkhd_flags: a.tkhd_flags,
            alternate_group: a.alternate_group,
        })
        .collect())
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
///
/// Merges trimmed video and audio sample runs in ascending input file-offset order so `mdat`
/// is copied in a single sequential forward pass (`1.0x` read amplification, zero backward
/// seeks on monotonic inputs) while preserving exact fast-start `ftyp + moov + mdat` layout.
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
    let file_len = f.metadata()?.len();
    let plan = plan_lossless_trim(&mut f, file_len, start_secs, end_secs)?;

    let mut writer = open_mp4_buf_writer(output)?;
    let summary = execute_lossless_trim(f, &plan, &mut writer)?;
    writer.flush()?;
    Ok(summary)
}

#[cfg(test)]
fn trim_mp4_lossless_with_reader<R: Read + Seek, W: Write>(
    mut reader: R,
    file_len: u64,
    writer: &mut W,
    start_secs: f64,
    end_secs: f64,
) -> Result<TrimSummary, TrimError> {
    validate_range(start_secs, end_secs)?;
    let plan = plan_lossless_trim(&mut reader, file_len, start_secs, end_secs)?;
    execute_lossless_trim(reader, &plan, writer)
}

struct CopyOp {
    input_offset: u64,
    byte_len: u64,
}

struct PlannedLosslessTrim {
    video_desc: VideoTrackDescription,
    span: ResolvedTrimSpan,
    v_meta: Vec<VideoSampleMeta>,
    v_chunks: Vec<ChunkRun>,
    v_rel_offsets: Vec<u64>,
    audio_meta: Vec<StreamingAudioTrackMeta>,
    a_rel_offsets_all: Vec<Vec<u64>>,
    copy_ops: Vec<CopyOp>,
    total_mdat_payload: u64,
}

fn plan_lossless_trim<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    start_secs: f64,
    end_secs: f64,
) -> Result<PlannedLosslessTrim, TrimError> {
    let idx = parse_mp4_index_from_reader(reader, file_len)?;
    let vtrack = idx
        .video
        .ok_or(TrimError::InvalidMp4("no supported video track found"))?;
    let span = resolve_video_trim_span(&vtrack, start_secs, end_secs)?;
    let v_locs = &vtrack.samples[span.start_idx..=span.end_idx];
    let v_meta = build_sliced_video_sample_metas(&vtrack, span.start_idx, span.end_idx);

    let mut a_slices: Vec<(&ParsedAudioTrack, &[SampleLoc])> =
        Vec::with_capacity(idx.audio_tracks.len());
    for atrack in &idx.audio_tracks {
        let range = audio_track_time_range(atrack, span.actual_start_secs, span.actual_end_secs)?;
        if !range.is_empty() {
            a_slices.push((atrack, &atrack.samples[range]));
        }
    }

    let (v_chunks, v_rel_offsets, a_chunks_all, a_rel_offsets_all, copy_ops, total_mdat_payload) =
        build_interleaved_trim_plan(v_locs, &v_meta, &a_slices, file_len)?;

    let mut audio_meta = Vec::with_capacity(a_slices.len());
    for ((atrack, slice), chunks) in a_slices.into_iter().zip(a_chunks_all) {
        let samples = slice
            .iter()
            .map(|loc| AudioSampleMeta {
                byte_len: loc.size,
                delta_ticks: loc.delta_ticks,
            })
            .collect();
        audio_meta.push(StreamingAudioTrackMeta::new_with_chunks(
            atrack.label.clone(),
            atrack.config.clone(),
            samples,
            chunks,
        ));
    }

    Ok(PlannedLosslessTrim {
        video_desc: vtrack.config,
        span,
        v_meta,
        v_chunks,
        v_rel_offsets,
        audio_meta,
        a_rel_offsets_all,
        copy_ops,
        total_mdat_payload,
    })
}

fn execute_lossless_trim<R: Read + Seek, W: Write>(
    reader: R,
    plan: &PlannedLosslessTrim,
    writer: &mut W,
) -> Result<TrimSummary, TrimError> {
    let mut sample_reader = BufferedSampleReader::new(reader, MP4_IO_BUF_CAPACITY);
    let mut direct_scratch = Vec::new();
    let summary = write_interleaved_av_mp4_with_delay::<_, TrimError, _>(
        writer,
        &plan.video_desc,
        &plan.v_meta,
        &plan.v_chunks,
        &plan.v_rel_offsets,
        &plan.audio_meta,
        &plan.a_rel_offsets_all,
        plan.total_mdat_payload,
        0,
        |w| {
            for (i, op) in plan.copy_ops.iter().enumerate() {
                let next_off = plan.copy_ops.get(i + 1).map(|next| next.input_offset);
                sample_reader.copy_exact_at_hinted(
                    op.input_offset,
                    op.byte_len,
                    next_off,
                    &mut direct_scratch,
                    w,
                )?;
            }
            Ok(())
        },
    )?;

    Ok(TrimSummary {
        bytes_written: summary.bytes_written,
        actual_start_secs: plan.span.actual_start_secs,
        actual_end_secs: plan.span.actual_end_secs,
        duration_secs: summary.duration_secs(),
        video_samples: summary.video_samples,
        audio_tracks: plan.audio_meta.len(),
    })
}

type InterleavedTrimPlan = (
    Vec<ChunkRun>,
    Vec<u64>,
    Vec<Vec<ChunkRun>>,
    Vec<Vec<u64>>,
    Vec<CopyOp>,
    u64,
);

/// Merge trimmed video and audio slices in ascending input file-offset order, coalescing
/// contiguous runs into sequential `CopyOp`s and valid per-track output `ChunkRun` tables.
fn build_interleaved_trim_plan(
    v_locs: &[SampleLoc],
    v_meta: &[VideoSampleMeta],
    a_slices: &[(&ParsedAudioTrack, &[SampleLoc])],
    file_len: u64,
) -> Result<InterleavedTrimPlan, TrimError> {
    let validate_locs = |locs: &[SampleLoc]| -> Result<(), TrimError> {
        for loc in locs {
            if loc.size > 0
                && loc
                    .offset
                    .checked_add(u64::from(loc.size))
                    .is_none_or(|end| end > file_len)
            {
                return Err(TrimError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "MP4 sample extends past end of file",
                )));
            }
        }
        Ok(())
    };
    validate_locs(v_locs)?;
    for &(_, slice) in a_slices {
        validate_locs(slice)?;
    }

    let num_tracks = 1 + a_slices.len();
    let track_locs = |t: usize| -> &[SampleLoc] { if t == 0 { v_locs } else { a_slices[t - 1].1 } };

    let mut cursors = vec![0_usize; num_tracks];
    let mut first_nz: Vec<Option<usize>> = Vec::with_capacity(num_tracks);
    let mut chunks: Vec<Vec<ChunkRun>> = (0..num_tracks).map(|_| Vec::new()).collect();
    let mut rel_offsets: Vec<Vec<u64>> = (0..num_tracks).map(|_| Vec::new()).collect();
    let mut copy_ops: Vec<CopyOp> = Vec::new();
    let mut out_cursor = 0_u64;
    let mut last_emitted_track: Option<usize> = None;

    for t in 0..num_tracks {
        let locs = track_locs(t);
        if let Some(nz) = locs.iter().position(|loc| loc.size > 0) {
            first_nz.push(Some(nz));
        } else {
            if !locs.is_empty() {
                chunks[t].push(ChunkRun {
                    sample_count: locs.len() as u32,
                    byte_len: 0,
                });
                rel_offsets[t].push(out_cursor);
            }
            cursors[t] = locs.len();
            first_nz.push(None);
        }
    }

    const AUDIO_FRAMES_PER_CHUNK: u32 = 47;

    loop {
        let mut best_t: Option<usize> = None;
        let mut best_offset = u64::MAX;
        let mut next_other_offset = u64::MAX;

        for (t, &nz_opt) in first_nz.iter().enumerate() {
            let Some(nz) = nz_opt else {
                continue;
            };
            let off = track_locs(t)[nz].offset;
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

        let locs = track_locs(t);
        let start_i = cursors[t];
        let nz = first_nz[t].unwrap();
        let run_in_off = locs[nz].offset;
        let mut run_bytes = u64::from(locs[nz].size);
        let mut end_i = nz + 1;

        while end_i < locs.len() {
            let loc = &locs[end_i];
            if loc.size == 0 {
                end_i += 1;
                continue;
            }
            if run_in_off.checked_add(run_bytes) != Some(loc.offset)
                || loc.offset >= next_other_offset
            {
                break;
            }
            let Some(next_bytes) = run_bytes.checked_add(u64::from(loc.size)) else {
                break;
            };
            run_bytes = next_bytes;
            end_i += 1;
        }

        // Attach any trailing zero-sized samples at the end of the track to this run.
        let next_nz = locs[end_i..]
            .iter()
            .position(|loc| loc.size > 0)
            .map(|rel| end_i + rel);
        if next_nz.is_none() {
            end_i = locs.len();
        }

        // Coalesce contiguous input CopyOps both within and across interleaved tracks.
        if let Some(last) = copy_ops.last_mut()
            && last.input_offset.checked_add(last.byte_len) == Some(run_in_off)
            && let Some(merged) = last.byte_len.checked_add(run_bytes)
        {
            last.byte_len = merged;
        } else {
            copy_ops.push(CopyOp {
                input_offset: run_in_off,
                byte_len: run_bytes,
            });
        }

        let mut chunk_out = out_cursor;
        if t == 0 {
            for idx in start_i..end_i {
                let sz = u64::from(v_locs[idx].size);
                let can_extend = last_emitted_track == Some(0)
                    && !v_meta[idx].is_keyframe
                    && !chunks[0].is_empty();
                if can_extend {
                    let last = chunks[0].last_mut().unwrap();
                    last.sample_count += 1;
                    last.byte_len += sz;
                } else {
                    chunks[0].push(ChunkRun {
                        sample_count: 1,
                        byte_len: sz,
                    });
                    rel_offsets[0].push(chunk_out);
                    last_emitted_track = Some(0);
                }
                chunk_out += sz;
            }
        } else {
            for loc in &locs[start_i..end_i] {
                let sz = u64::from(loc.size);
                let can_extend = last_emitted_track == Some(t)
                    && chunks[t]
                        .last()
                        .is_some_and(|c| c.sample_count < AUDIO_FRAMES_PER_CHUNK);
                if can_extend {
                    let last = chunks[t].last_mut().unwrap();
                    last.sample_count += 1;
                    last.byte_len += sz;
                } else {
                    chunks[t].push(ChunkRun {
                        sample_count: 1,
                        byte_len: sz,
                    });
                    rel_offsets[t].push(chunk_out);
                    last_emitted_track = Some(t);
                }
                chunk_out += sz;
            }
        }

        debug_assert_eq!(chunk_out, out_cursor + run_bytes);
        out_cursor = out_cursor.checked_add(run_bytes).ok_or_else(|| {
            TrimError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "trimmed MP4 payload overflows 64-bit offsets",
            ))
        })?;
        cursors[t] = end_i;
        first_nz[t] = next_nz;
    }

    let mut chunks_iter = chunks.into_iter();
    let mut offsets_iter = rel_offsets.into_iter();
    let v_chunks = chunks_iter.next().unwrap_or_default();
    let v_rel_offsets = offsets_iter.next().unwrap_or_default();
    let a_chunks_all: Vec<Vec<ChunkRun>> = chunks_iter.collect();
    let a_rel_offsets_all: Vec<Vec<u64>> = offsets_iter.collect();

    Ok((
        v_chunks,
        v_rel_offsets,
        a_chunks_all,
        a_rel_offsets_all,
        copy_ops,
        out_cursor,
    ))
}

// ── Shared Parsed MP4 Index & Minimal ISO BMFF Box Parser ────────────────────────────────────

struct SampleLoc {
    offset: u64,
    size: u32,
    delta_ticks: u32,
}

struct ParsedVideoTrack {
    config: VideoTrackDescription,
    timescale: u32,
    samples: Vec<SampleLoc>,
    sync_samples: Vec<u32>,
}

struct ParsedAudioTrack {
    label: String,
    config: AudioCodecConfig,
    timescale: u32,
    samples: Vec<SampleLoc>,
}

struct ParsedMp4Index {
    file_size_bytes: u64,
    video: Option<ParsedVideoTrack>,
    audio_tracks: Vec<ParsedAudioTrack>,
}

#[derive(Clone, Copy)]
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
    let config = parse_video_stsd(stsd)?;
    let sync_samples = find_child_box(media.stbl, b"stss")
        .map(parse_stss)
        .transpose()?
        .unwrap_or_else(|| (1..=media.samples.len() as u32).collect());
    Ok(ParsedVideoTrack {
        config,
        timescale: media.timescale,
        samples: media.samples,
        sync_samples,
    })
}

fn parse_audio_track_from_media(media: RawTrakMedia<'_>) -> Result<ParsedAudioTrack, TrimError> {
    let stsd =
        find_child_box(media.stbl, b"stsd").ok_or(TrimError::InvalidMp4("missing audio stsd"))?;
    let config = parse_audio_stsd(stsd, media.timescale)?;
    Ok(ParsedAudioTrack {
        label: media.label,
        config,
        timescale: media.timescale,
        samples: media.samples,
    })
}

fn parse_audio_traks(moov: &[u8], skip_empty: bool) -> Result<Vec<ParsedAudioTrack>, TrimError> {
    let mut out = Vec::new();
    for (fourcc, payload) in iter_child_boxes(moov) {
        if fourcc != *b"trak" {
            continue;
        }
        if let Some(media) = parse_trak_media(payload, Some(b"soun"), skip_empty)? {
            out.push(parse_audio_track_from_media(media)?);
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
    parse_mp4_index_from_reader(f, file_size_bytes)
}

fn parse_mp4_index_from_reader<R: Read + Seek>(
    reader: &mut R,
    file_size_bytes: u64,
) -> Result<ParsedMp4Index, TrimError> {
    let moov = read_moov_bytes_from_reader(reader, file_size_bytes)?;

    let mut video: Option<ParsedVideoTrack> = None;
    let mut audio_tracks: Vec<ParsedAudioTrack> = Vec::new();

    for (fourcc, payload) in iter_child_boxes(&moov) {
        if fourcc != *b"trak" {
            continue;
        }
        let Some(media) = parse_trak_media(payload, None, true)? else {
            continue;
        };

        if media.handler == *b"vide" && video.is_none() {
            video = Some(parse_video_track_from_media(media)?);
        } else if media.handler == *b"soun" {
            audio_tracks.push(parse_audio_track_from_media(media)?);
        }
    }

    Ok(ParsedMp4Index {
        file_size_bytes,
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
const PROBE_HDR_WINDOW: usize = 512;
const PROBE_STREAM_STACK_BUF: usize = 8 * 1024;
const PROBE_STREAM_HEAP_BUF: usize = 64 * 1024;

fn read_some_retry<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match r.read(buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            res => return res,
        }
    }
}

/// Buffered MP4 sample reader that tracks the logical file offset and avoids discarding the
/// `BufReader` window (or issuing OS seeks) for contiguous reads and small in-buffer skips.
struct BufferedSampleReader<R: Read + Seek = File> {
    reader: BufReader<R>,
    pos: Option<u64>,
}

impl<R: Read + Seek> BufferedSampleReader<R> {
    fn new(file: R, capacity: usize) -> Self {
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

    /// Copy `remaining` bytes starting at `offset`, avoiding `BufReader` over-read past the end
    /// of this op when `next_offset` is `None` or separated by a large gap (`> 64 KiB`).
    fn copy_exact_at_hinted<W: Write>(
        &mut self,
        offset: u64,
        mut remaining: u64,
        next_offset: Option<u64>,
        scratch: &mut Vec<u8>,
        writer: &mut W,
    ) -> io::Result<()> {
        if remaining == 0 {
            return Ok(());
        }
        let op_end = offset.checked_add(remaining);
        let next_is_close = op_end.is_some_and(|end| {
            next_offset.is_some_and(|next| next >= end && next - end <= 64 * 1024)
        });
        if next_is_close {
            return self.copy_exact_at(offset, remaining, writer);
        }

        // First drain any already-buffered bytes if `offset` sits inside `BufReader`'s window.
        let mut cur_offset = offset;
        if let Some(cur) = self.pos
            && let Some(fwd) = offset.checked_sub(cur)
            && fwd <= self.reader.buffer().len() as u64
        {
            self.reader.consume(fwd as usize);
            let avail = self.reader.buffer().len();
            if avail > 0 {
                let take = (avail as u64).min(remaining) as usize;
                writer.write_all(&self.reader.buffer()[..take])?;
                self.reader.consume(take);
                remaining -= take as u64;
                cur_offset += take as u64;
                self.pos = Some(cur_offset);
                if remaining == 0 {
                    return Ok(());
                }
            }
        }

        // Seek once to `cur_offset` (clearing any remaining BufReader contents) and stream exact
        // bounded chunks so we never over-read past `op_end` into an unused gap.
        self.pos = None;
        self.reader.seek(SeekFrom::Start(cur_offset))?;
        let chunk_cap = (remaining.min(MP4_IO_BUF_CAPACITY as u64)) as usize;
        if scratch.len() < chunk_cap {
            scratch.resize(chunk_cap, 0);
        }
        let inner = self.reader.get_mut();
        while remaining > 0 {
            let want = (remaining as usize).min(scratch.len());
            let n = read_some_retry(inner, &mut scratch[..want])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF while copying MP4 sample data",
                ));
            }
            writer.write_all(&scratch[..n])?;
            remaining -= n as u64;
            cur_offset += n as u64;
        }
        self.pos = Some(cur_offset);
        Ok(())
    }
}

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

// ── Streaming ISO BMFF Box-Header Walker (Zero Full-`moov` Allocation) ──────────────────────

#[derive(Clone, Copy, Debug)]
struct BoxSpan {
    fourcc: [u8; 4],
    payload_start: u64,
    payload_end: u64,
}

impl BoxSpan {
    const fn payload_len(self) -> u64 {
        self.payload_end - self.payload_start
    }
}

trait BoxByteSource {
    fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> io::Result<()>;
}

/// Two-tier MP4 probe reader:
/// - A 512-byte stack window caches box headers and small metadata boxes (`mvhd`, `tkhd`, `mdhd`,
///   `hdlr`, `stsd`, table headers) so jumping past large boxes never over-reads 64 KiB.
/// - Table streaming (`stsz`, `stts`, `stss`) uses exact bounded reads into an 8 KiB stack buffer
///   (zero heap allocations for small slices) or a lazily allocated 64 KiB reusable heap buffer.
struct BoundedProbeReader<R: Read + Seek = File> {
    file: R,
    file_pos: Option<u64>,
    hdr_buf: [u8; PROBE_HDR_WINDOW],
    hdr_start: u64,
    hdr_len: usize,
    stream_buf: Vec<u8>,
}

impl<R: Read + Seek> BoundedProbeReader<R> {
    fn new(file: R) -> Self {
        Self {
            file,
            file_pos: None,
            hdr_buf: [0; PROBE_HDR_WINDOW],
            hdr_start: 0,
            hdr_len: 0,
            stream_buf: Vec::new(),
        }
    }

    fn seek_file(&mut self, offset: u64) -> io::Result<()> {
        if self.file_pos == Some(offset) {
            return Ok(());
        }
        self.file_pos = None;
        self.file.seek(SeekFrom::Start(offset))?;
        self.file_pos = Some(offset);
        Ok(())
    }

    fn read_box_small<'a>(
        &mut self,
        span: BoxSpan,
        stack: &'a mut [u8],
        heap: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], TrimError> {
        let len_u64 = span.payload_len();
        if len_u64 > MAX_MOOV_BYTES {
            return Err(TrimError::InvalidMp4("moov box exceeds size limit"));
        }
        let len = usize::try_from(len_u64)
            .map_err(|_| TrimError::InvalidMp4("moov box exceeds platform size limit"))?;
        if len <= stack.len() {
            self.read_exact_at(span.payload_start, &mut stack[..len])?;
            Ok(&stack[..len])
        } else {
            heap.resize(len, 0);
            self.read_exact_at(span.payload_start, &mut heap[..len])?;
            Ok(&heap[..len])
        }
    }

    fn stream_slice<E>(
        &mut self,
        mut offset: u64,
        mut remaining_bytes: u64,
        mut on_chunk: impl FnMut(&[u8]) -> Result<bool, E>,
    ) -> Result<(), E>
    where
        E: From<io::Error>,
    {
        if remaining_bytes == 0 {
            return Ok(());
        }
        let hdr_end = self.hdr_start.saturating_add(self.hdr_len as u64);
        if offset >= self.hdr_start && offset < hdr_end {
            let start = (offset - self.hdr_start) as usize;
            let take = ((self.hdr_len - start) as u64).min(remaining_bytes) as usize;
            if !on_chunk(&self.hdr_buf[start..start + take])? {
                return Ok(());
            }
            offset += take as u64;
            remaining_bytes -= take as u64;
            if remaining_bytes == 0 {
                return Ok(());
            }
        }

        self.seek_file(offset)?;
        if remaining_bytes <= PROBE_STREAM_STACK_BUF as u64 {
            let mut stack_buf = [0_u8; PROBE_STREAM_STACK_BUF];
            while remaining_bytes > 0 {
                let want = (remaining_bytes as usize).min(PROBE_STREAM_STACK_BUF);
                self.file_pos = None;
                let n = read_some_retry(&mut self.file, &mut stack_buf[..want])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while streaming MP4 sample table",
                    )
                    .into());
                }
                offset += n as u64;
                self.file_pos = Some(offset);
                remaining_bytes -= n as u64;
                if !on_chunk(&stack_buf[..n])? {
                    return Ok(());
                }
            }
        } else {
            let target_cap = (remaining_bytes.min(PROBE_STREAM_HEAP_BUF as u64)) as usize;
            if self.stream_buf.len() < target_cap {
                self.stream_buf.resize(target_cap, 0);
            }
            while remaining_bytes > 0 {
                let want = remaining_bytes.min(self.stream_buf.len() as u64) as usize;
                self.file_pos = None;
                let n = read_some_retry(&mut self.file, &mut self.stream_buf[..want])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "unexpected EOF while streaming MP4 sample table",
                    )
                    .into());
                }
                offset += n as u64;
                self.file_pos = Some(offset);
                remaining_bytes -= n as u64;
                if !on_chunk(&self.stream_buf[..n])? {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn stream_be_u32_sum(&mut self, offset: u64, count: usize) -> io::Result<u64> {
        let mut sum = 0_u64;
        let mut carry = [0_u8; 4];
        let mut carry_len = 0_usize;

        self.stream_slice::<io::Error>(offset, (count as u64) * 4, |mut slice| {
            if carry_len > 0 {
                let need = 4 - carry_len;
                if slice.len() < need {
                    carry[carry_len..carry_len + slice.len()].copy_from_slice(slice);
                    carry_len += slice.len();
                    return Ok(true);
                }
                carry[carry_len..4].copy_from_slice(&slice[..need]);
                sum += u64::from(u32::from_be_bytes(carry));
                carry_len = 0;
                slice = &slice[need..];
            }

            let mut s0 = 0_u64;
            let mut s1 = 0_u64;
            let mut s2 = 0_u64;
            let mut s3 = 0_u64;
            let (chunks16, rem16) = slice.as_chunks::<16>();
            for c in chunks16 {
                s0 += u64::from(u32::from_be_bytes([c[0], c[1], c[2], c[3]]));
                s1 += u64::from(u32::from_be_bytes([c[4], c[5], c[6], c[7]]));
                s2 += u64::from(u32::from_be_bytes([c[8], c[9], c[10], c[11]]));
                s3 += u64::from(u32::from_be_bytes([c[12], c[13], c[14], c[15]]));
            }
            sum += s0 + s1 + s2 + s3;

            let (chunks4, rem) = rem16.as_chunks::<4>();
            for &c in chunks4 {
                sum += u64::from(u32::from_be_bytes(c));
            }
            if !rem.is_empty() {
                carry[..rem.len()].copy_from_slice(rem);
                carry_len = rem.len();
            }
            Ok(true)
        })?;
        debug_assert_eq!(carry_len, 0);
        Ok(sum)
    }

    /// Specialized single-pass `stts` RLE accumulator returning `(total_samples, total_ticks_u128)`
    /// without per-entry closures or per-entry overflow branches.
    fn stream_stts_totals(&mut self, offset: u64, entries: usize) -> io::Result<(u64, u128)> {
        let mut sample_acc = 0_u64;
        let mut tick_acc = 0_u128;
        let mut carry = [0_u8; 8];
        let mut carry_len = 0_usize;

        self.stream_slice::<io::Error>(offset, (entries as u64) * 8, |mut slice| {
            if carry_len > 0 {
                let need = 8 - carry_len;
                if slice.len() < need {
                    carry[carry_len..carry_len + slice.len()].copy_from_slice(slice);
                    carry_len += slice.len();
                    return Ok(true);
                }
                carry[carry_len..8].copy_from_slice(&slice[..need]);
                let cnt = u64::from(u32::from_be_bytes([carry[0], carry[1], carry[2], carry[3]]));
                let d = u64::from(u32::from_be_bytes([carry[4], carry[5], carry[6], carry[7]]));
                sample_acc += cnt;
                tick_acc += u128::from(cnt * d);
                carry_len = 0;
                slice = &slice[need..];
            }

            let mut s0 = 0_u64;
            let mut s1 = 0_u64;
            let mut t0 = 0_u128;
            let mut t1 = 0_u128;
            let (chunks16, rem16) = slice.as_chunks::<16>();
            for c in chunks16 {
                let c0 = u64::from(u32::from_be_bytes([c[0], c[1], c[2], c[3]]));
                let d0 = u64::from(u32::from_be_bytes([c[4], c[5], c[6], c[7]]));
                let c1 = u64::from(u32::from_be_bytes([c[8], c[9], c[10], c[11]]));
                let d1 = u64::from(u32::from_be_bytes([c[12], c[13], c[14], c[15]]));
                s0 += c0;
                s1 += c1;
                t0 += u128::from(c0 * d0);
                t1 += u128::from(c1 * d1);
            }
            sample_acc += s0 + s1;
            tick_acc += t0 + t1;

            let (chunks8, rem) = rem16.as_chunks::<8>();
            for c in chunks8 {
                let cnt = u64::from(u32::from_be_bytes([c[0], c[1], c[2], c[3]]));
                let d = u64::from(u32::from_be_bytes([c[4], c[5], c[6], c[7]]));
                sample_acc += cnt;
                tick_acc += u128::from(cnt * d);
            }
            if !rem.is_empty() {
                carry[..rem.len()].copy_from_slice(rem);
                carry_len = rem.len();
            }
            Ok(true)
        })?;
        debug_assert_eq!(carry_len, 0);
        Ok((sample_acc, tick_acc))
    }

    fn stream_be_u32_pairs<E>(
        &mut self,
        offset: u64,
        count: usize,
        mut on_pair: impl FnMut(u32, u32) -> Result<bool, E>,
    ) -> Result<(), E>
    where
        E: From<io::Error>,
    {
        let mut carry = [0_u8; 8];
        let mut carry_len = 0_usize;

        self.stream_slice(offset, (count as u64) * 8, |mut slice| {
            if carry_len > 0 {
                let need = 8 - carry_len;
                if slice.len() < need {
                    carry[carry_len..carry_len + slice.len()].copy_from_slice(slice);
                    carry_len += slice.len();
                    return Ok(true);
                }
                carry[carry_len..8].copy_from_slice(&slice[..need]);
                carry_len = 0;
                slice = &slice[need..];
                let a = u32::from_be_bytes([carry[0], carry[1], carry[2], carry[3]]);
                let b = u32::from_be_bytes([carry[4], carry[5], carry[6], carry[7]]);
                if !on_pair(a, b)? {
                    return Ok(false);
                }
            }

            let (chunks8, rem) = slice.as_chunks::<8>();
            for c in chunks8 {
                let a = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
                let b = u32::from_be_bytes([c[4], c[5], c[6], c[7]]);
                if !on_pair(a, b)? {
                    return Ok(false);
                }
            }
            if !rem.is_empty() {
                carry[..rem.len()].copy_from_slice(rem);
                carry_len = rem.len();
            }
            Ok(true)
        })
    }

    fn stream_be_u32_until<E>(
        &mut self,
        offset: u64,
        count: usize,
        mut on_val: impl FnMut(u32) -> Result<bool, E>,
    ) -> Result<(), E>
    where
        E: From<io::Error>,
    {
        let mut carry = [0_u8; 4];
        let mut carry_len = 0_usize;

        self.stream_slice(offset, (count as u64) * 4, |mut slice| {
            if carry_len > 0 {
                let need = 4 - carry_len;
                if slice.len() < need {
                    carry[carry_len..carry_len + slice.len()].copy_from_slice(slice);
                    carry_len += slice.len();
                    return Ok(true);
                }
                carry[carry_len..4].copy_from_slice(&slice[..need]);
                carry_len = 0;
                slice = &slice[need..];
                if !on_val(u32::from_be_bytes(carry))? {
                    return Ok(false);
                }
            }

            let (chunks4, rem) = slice.as_chunks::<4>();
            for &c in chunks4 {
                if !on_val(u32::from_be_bytes(c))? {
                    return Ok(false);
                }
            }
            if !rem.is_empty() {
                carry[..rem.len()].copy_from_slice(rem);
                carry_len = rem.len();
            }
            Ok(true)
        })
    }
}

impl<R: Read + Seek> BoxByteSource for BoundedProbeReader<R> {
    fn read_exact_at(&mut self, mut offset: u64, mut dst: &mut [u8]) -> io::Result<()> {
        while !dst.is_empty() {
            let hdr_end = self.hdr_start.saturating_add(self.hdr_len as u64);
            if offset >= self.hdr_start && offset < hdr_end {
                let start_in_buf = (offset - self.hdr_start) as usize;
                let avail = self.hdr_len - start_in_buf;
                let take = avail.min(dst.len());
                dst[..take].copy_from_slice(&self.hdr_buf[start_in_buf..start_in_buf + take]);
                offset += take as u64;
                dst = &mut dst[take..];
                continue;
            }
            if dst.len() >= PROBE_HDR_WINDOW {
                self.seek_file(offset)?;
                self.file_pos = None;
                self.file.read_exact(dst)?;
                self.file_pos = offset.checked_add(dst.len() as u64);
                return Ok(());
            }
            self.seek_file(offset)?;
            self.file_pos = None;
            let mut filled = 0_usize;
            while filled < PROBE_HDR_WINDOW {
                let n = read_some_retry(&mut self.file, &mut self.hdr_buf[filled..])?;
                if n == 0 {
                    break;
                }
                filled += n;
                if filled >= dst.len() {
                    break;
                }
            }
            self.file_pos = offset.checked_add(filled as u64);
            self.hdr_start = offset;
            self.hdr_len = filled;
            if filled < dst.len() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF reading MP4 box",
                ));
            }
        }
        Ok(())
    }
}

struct DirectReaderSource<'a, R: Read + Seek>(&'a mut R);

impl<R: Read + Seek> BoxByteSource for DirectReaderSource<'_, R> {
    fn read_exact_at(&mut self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        self.0.seek(SeekFrom::Start(offset))?;
        self.0.read_exact(dst)
    }
}

fn locate_moov_span<S: BoxByteSource>(src: &mut S, file_len: u64) -> Result<BoxSpan, TrimError> {
    let mut pos = 0_u64;
    let mut hdr = [0_u8; 8];
    while pos.checked_add(8).is_some_and(|end| end <= file_len) {
        src.read_exact_at(pos, &mut hdr)?;
        let size32 = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
        let fourcc: [u8; 4] = hdr[4..8].try_into().unwrap();
        let (box_size, header_len) = if size32 == 1 {
            if pos.checked_add(16).is_none_or(|end| end > file_len) {
                return Err(TrimError::InvalidMp4("truncated 64-bit box header"));
            }
            let mut ext = [0_u8; 8];
            src.read_exact_at(pos + 8, &mut ext)?;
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
            return Ok(BoxSpan {
                fourcc,
                payload_start: pos + header_len,
                payload_end: next_pos,
            });
        }
        pos = next_pos;
    }
    Err(TrimError::IncompleteRecording)
}

fn next_child_box<S: BoxByteSource>(
    src: &mut S,
    pos: &mut u64,
    parent_end: u64,
) -> Result<Option<BoxSpan>, TrimError> {
    if pos.checked_add(8).is_none_or(|end| end > parent_end) {
        return Ok(None);
    }
    let mut hdr = [0_u8; 8];
    src.read_exact_at(*pos, &mut hdr)?;
    let size32 = u32::from_be_bytes(hdr[0..4].try_into().unwrap());
    let fourcc: [u8; 4] = hdr[4..8].try_into().unwrap();
    let (box_size, hdr_len) = if size32 == 1 {
        if pos.checked_add(16).is_none_or(|end| end > parent_end) {
            return Ok(None);
        }
        let mut ext = [0_u8; 8];
        src.read_exact_at(*pos + 8, &mut ext)?;
        (u64::from_be_bytes(ext), 16_u64)
    } else if size32 == 0 {
        (parent_end - *pos, 8_u64)
    } else {
        (u64::from(size32), 8_u64)
    };
    let Some(end) = pos.checked_add(box_size) else {
        return Ok(None);
    };
    if box_size < hdr_len || end > parent_end {
        return Ok(None);
    }
    let span = BoxSpan {
        fourcc,
        payload_start: *pos + hdr_len,
        payload_end: end,
    };
    *pos = end;
    Ok(Some(span))
}

fn find_child_box_span<S: BoxByteSource>(
    src: &mut S,
    parent: BoxSpan,
    target: &[u8; 4],
) -> Result<Option<BoxSpan>, TrimError> {
    let mut pos = parent.payload_start;
    while let Some(child) = next_child_box(src, &mut pos, parent.payload_end)? {
        if &child.fourcc == target {
            return Ok(Some(child));
        }
    }
    Ok(None)
}

fn read_mvhd_duration_span<S: BoxByteSource>(src: &mut S, mvhd: BoxSpan) -> Result<f64, TrimError> {
    let len = mvhd.payload_len();
    if len < 24 {
        return Err(TrimError::InvalidMp4("truncated mvhd"));
    }
    let read_len = len.min(32) as usize;
    let mut buf = [0_u8; 32];
    src.read_exact_at(mvhd.payload_start, &mut buf[..read_len])?;
    parse_mvhd_duration(&buf[..read_len])
}

fn read_tkhd_flags_and_alt_group_span<S: BoxByteSource>(
    src: &mut S,
    tkhd: BoxSpan,
) -> Result<Option<(u32, u16)>, TrimError> {
    let len = tkhd.payload_len();
    if len < 4 {
        return Ok(None);
    }
    let read_len = len.min(48) as usize;
    let mut buf = [0_u8; 48];
    src.read_exact_at(tkhd.payload_start, &mut buf[..read_len])?;
    Ok(parse_tkhd_flags_and_alt_group(&buf[..read_len]))
}

fn read_mdhd_timescale_span<S: BoxByteSource>(
    src: &mut S,
    mdhd: BoxSpan,
) -> Result<u32, TrimError> {
    let len = mdhd.payload_len();
    if len < 20 {
        return Err(TrimError::InvalidMp4("truncated mdhd"));
    }
    let read_len = len.min(28) as usize;
    let mut buf = [0_u8; 28];
    src.read_exact_at(mdhd.payload_start, &mut buf[..read_len])?;
    parse_mdhd_timescale(&buf[..read_len])
}

fn read_hdlr_type_span<S: BoxByteSource>(
    src: &mut S,
    hdlr: BoxSpan,
) -> Result<Option<[u8; 4]>, TrimError> {
    if hdlr.payload_len() < 12 {
        return Ok(None);
    }
    let mut fourcc = [0_u8; 4];
    src.read_exact_at(hdlr.payload_start + 8, &mut fourcc)?;
    Ok(Some(fourcc))
}

fn read_hdlr_name_span<R: Read + Seek>(
    reader: &mut BoundedProbeReader<R>,
    hdlr: BoxSpan,
    stack: &mut [u8],
    heap: &mut Vec<u8>,
) -> Result<String, TrimError> {
    if hdlr.payload_len() <= 24 {
        return Ok("SoundHandler".to_string());
    }
    let bytes = reader.read_box_small(hdlr, stack, heap)?;
    Ok(extract_hdlr_name(bytes))
}

#[derive(Clone, Copy)]
struct StszHeader {
    default_size: u32,
    sample_count: usize,
    table_offset: u64,
}

fn read_stsz_header<S: BoxByteSource>(src: &mut S, stsz: BoxSpan) -> Result<StszHeader, TrimError> {
    if stsz.payload_len() < 12 {
        return Err(TrimError::InvalidMp4("truncated stsz"));
    }
    let mut hdr = [0_u8; 12];
    src.read_exact_at(stsz.payload_start, &mut hdr)?;
    let default_size = u32::from_be_bytes(hdr[4..8].try_into().unwrap());
    let sample_count = u32::from_be_bytes(hdr[8..12].try_into().unwrap()) as usize;
    if sample_count > MAX_MP4_SAMPLES {
        return Err(TrimError::InvalidMp4("stsz sample count exceeds limit"));
    }
    if default_size == 0 {
        let needed = (sample_count as u64)
            .checked_mul(4)
            .and_then(|n| n.checked_add(12))
            .ok_or(TrimError::InvalidMp4("stsz entry overflow"))?;
        if needed > stsz.payload_len() {
            return Err(TrimError::InvalidMp4("stsz entry overflow"));
        }
    }
    Ok(StszHeader {
        default_size,
        sample_count,
        table_offset: stsz.payload_start + 12,
    })
}

fn sum_stsz_range<R: Read + Seek>(
    reader: &mut BoundedProbeReader<R>,
    hdr: StszHeader,
    range: Range<usize>,
) -> Result<u64, TrimError> {
    if range.is_empty() {
        return Ok(0);
    }
    if hdr.default_size != 0 {
        return Ok(u64::from(hdr.default_size) * (range.len() as u64));
    }
    let byte_off = hdr
        .table_offset
        .checked_add((range.start as u64) * 4)
        .ok_or(TrimError::InvalidMp4("stsz entry overflow"))?;
    Ok(reader.stream_be_u32_sum(byte_off, range.len())?)
}

fn read_stts_header<S: BoxByteSource>(
    src: &mut S,
    stts: BoxSpan,
) -> Result<(usize, u64), TrimError> {
    if stts.payload_len() < 8 {
        return Err(TrimError::InvalidMp4("truncated stts"));
    }
    let mut hdr = [0_u8; 8];
    src.read_exact_at(stts.payload_start, &mut hdr)?;
    let entries = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
    if entries > MAX_MP4_SAMPLES {
        return Err(TrimError::InvalidMp4("stts entry count exceeds limit"));
    }
    let needed = (entries as u64)
        .checked_mul(8)
        .and_then(|n| n.checked_add(8))
        .ok_or(TrimError::InvalidMp4("stts entry overflow"))?;
    if needed > stts.payload_len() {
        return Err(TrimError::InvalidMp4("stts entry overflow"));
    }
    Ok((entries, stts.payload_start + 8))
}

fn resolve_video_trim_span_streaming<R: Read + Seek>(
    reader: &mut BoundedProbeReader<R>,
    stts: BoxSpan,
    stss: Option<BoxSpan>,
    sample_count: usize,
    timescale: u32,
    start_secs: f64,
    end_secs: f64,
) -> Result<ResolvedTrimSpan, TrimError> {
    if sample_count == 0 {
        return Err(TrimError::InvalidRange {
            start_secs,
            end_secs,
        });
    }
    let (stts_entries, stts_table_off) = read_stts_header(reader, stts)?;
    let target_start_ticks = (start_secs * f64::from(timescale)).round() as u64;
    let target_end_ticks = (end_secs * f64::from(timescale)).round() as u64;

    // Validate `stss` header upfront and preload small monotonic `stss` tables (<= 64 KiB) so
    // `stts` is walked only once even for long VFR recordings.
    const STACK_STSS_CAP: usize = 2048;
    const SMALL_STSS_LIMIT: usize = 16_384;
    enum StssMode {
        AllSync,
        Empty,
        MonotonicStack(usize),
        MonotonicHeap(Vec<u32>),
        Streaming { table_off: u64, count: usize },
    }

    let mut stss_stack_buf = [0_u32; STACK_STSS_CAP];
    let stss_mode = if let Some(stss_span) = stss {
        if stss_span.payload_len() < 8 {
            return Err(TrimError::InvalidMp4("truncated stss"));
        }
        let mut hdr = [0_u8; 8];
        reader.read_exact_at(stss_span.payload_start, &mut hdr)?;
        let count = u32::from_be_bytes(hdr[4..8].try_into().unwrap()) as usize;
        if count > MAX_MP4_SAMPLES {
            return Err(TrimError::InvalidMp4("stss entry count exceeds limit"));
        }
        let needed = (count as u64)
            .checked_mul(4)
            .and_then(|n| n.checked_add(8))
            .ok_or(TrimError::InvalidMp4("stss entry overflow"))?;
        if needed > stss_span.payload_len() {
            return Err(TrimError::InvalidMp4("stss entry overflow"));
        }
        let table_off = stss_span.payload_start + 8;
        if count == 0 {
            StssMode::Empty
        } else if count <= STACK_STSS_CAP {
            let mut idx = 0_usize;
            let mut prev = 0_usize;
            let mut monotonic = true;
            reader.stream_be_u32_until::<TrimError>(table_off, count, |v| {
                let zero_based = (v as usize).saturating_sub(1);
                if idx > 0 && zero_based < prev {
                    monotonic = false;
                }
                prev = zero_based;
                stss_stack_buf[idx] = v;
                idx += 1;
                Ok(true)
            })?;
            if monotonic {
                StssMode::MonotonicStack(count)
            } else {
                StssMode::Streaming { table_off, count }
            }
        } else if count <= SMALL_STSS_LIMIT {
            let mut vec = Vec::with_capacity(count);
            let mut prev = 0_usize;
            let mut monotonic = true;
            reader.stream_be_u32_until::<TrimError>(table_off, count, |v| {
                let zero_based = (v as usize).saturating_sub(1);
                if !vec.is_empty() && zero_based < prev {
                    monotonic = false;
                }
                prev = zero_based;
                vec.push(v);
                Ok(true)
            })?;
            if monotonic {
                StssMode::MonotonicHeap(vec)
            } else {
                StssMode::Streaming { table_off, count }
            }
        } else {
            StssMode::Streaming { table_off, count }
        }
    } else {
        StssMode::AllSync
    };

    let (start_idx, start_ticks, start_delta, end_idx_opt, end_ticks_excl) = match &stss_mode {
        StssMode::AllSync
        | StssMode::Empty
        | StssMode::MonotonicStack(_)
        | StssMode::MonotonicHeap(_) => {
            let sync_slice: Option<&[u32]> = match &stss_mode {
                StssMode::AllSync => None,
                StssMode::Empty => Some(&[]),
                StssMode::MonotonicStack(len) => Some(&stss_stack_buf[..*len]),
                StssMode::MonotonicHeap(v) => Some(v.as_slice()),
                StssMode::Streaming { .. } => unreachable!(),
            };
            let mut sample_idx = 0_usize;
            let mut run_time = 0_u64;
            let mut start_idx = 0_usize;
            let mut start_ticks = 0_u64;
            let mut start_delta = 0_u32;
            let mut end_idx: Option<usize> = None;
            let mut end_ticks_excl = 0_u64;
            let mut stss_pos = 0_usize;
            let mut next_sync_idx = match sync_slice {
                Some(syncs) => syncs.first().map_or(usize::MAX, |&v| {
                    let idx = (v as usize).saturating_sub(1);
                    if idx < sample_count { idx } else { usize::MAX }
                }),
                None => usize::MAX,
            };
            let all_sync = sync_slice.is_none();
            let mut stopped_early = false;

            reader.stream_be_u32_pairs(stts_table_off, stts_entries, |cnt, delta| {
                let cnt_usize = cnt as usize;
                let remaining = sample_count.saturating_sub(sample_idx);
                if cnt_usize > remaining {
                    return Err(TrimError::InvalidMp4("stts sample count exceeds stsz"));
                }
                if cnt_usize == 0 {
                    return Ok(true);
                }
                let d = u64::from(delta);
                let run_ticks = u64::from(cnt) * d;
                let next_time = run_time
                    .checked_add(run_ticks)
                    .ok_or(TrimError::InvalidMp4("sample timestamp overflow"))?;
                let run_start = sample_idx;
                let run_end = sample_idx + cnt_usize;
                let last_sample_time = next_time - d;

                if run_start == 0 {
                    start_delta = delta;
                }

                if all_sync {
                    if run_time <= target_start_ticks {
                        if cnt_usize == 1 || last_sample_time <= target_start_ticks {
                            start_idx = run_end - 1;
                            start_ticks = last_sample_time;
                        } else {
                            let k = ((target_start_ticks - run_time) / d) as usize;
                            start_idx = run_start + k;
                            start_ticks = run_time + (k as u64) * d;
                        }
                        start_delta = delta;
                    }
                } else if next_sync_idx < run_end {
                    let syncs = sync_slice.unwrap();
                    while next_sync_idx < run_end {
                        let t = run_time + ((next_sync_idx - run_start) as u64) * d;
                        if t <= target_start_ticks {
                            start_idx = next_sync_idx;
                            start_ticks = t;
                            start_delta = delta;
                            stss_pos += 1;
                            next_sync_idx = syncs.get(stss_pos).map_or(usize::MAX, |&v| {
                                let idx = (v as usize).saturating_sub(1);
                                if idx < sample_count { idx } else { usize::MAX }
                            });
                        } else {
                            next_sync_idx = usize::MAX;
                            break;
                        }
                    }
                }

                if run_time < target_end_ticks {
                    if cnt_usize == 1 || last_sample_time < target_end_ticks {
                        end_idx = Some(run_end - 1);
                        end_ticks_excl = next_time;
                    } else {
                        let k = ((target_end_ticks - 1 - run_time) / d) as usize;
                        end_idx = Some(run_start + k);
                        end_ticks_excl = run_time + ((k + 1) as u64) * d;
                    }
                }

                sample_idx = run_end;
                run_time = next_time;

                if run_time >= target_end_ticks
                    && (next_sync_idx == usize::MAX || run_time > target_start_ticks)
                    && (!all_sync || run_time > target_start_ticks)
                {
                    stopped_early = true;
                    return Ok(false);
                }
                Ok(true)
            })?;

            if !stopped_early && sample_idx != sample_count {
                return Err(TrimError::InvalidMp4("stts sample count mismatch"));
            }
            (start_idx, start_ticks, start_delta, end_idx, end_ticks_excl)
        }
        &StssMode::Streaming { table_off, count } => {
            // Pass 1: find `max_start_idx` (last index with `t <= target_start_ticks`) and `end_idx`.
            let mut sample_idx = 0_usize;
            let mut run_time = 0_u64;
            let mut max_start_idx = 0_usize;
            let mut end_idx: Option<usize> = None;
            let mut end_ticks_excl = 0_u64;
            let mut stopped_early = false;

            reader.stream_be_u32_pairs(stts_table_off, stts_entries, |cnt, delta| {
                let cnt_usize = cnt as usize;
                let remaining = sample_count.saturating_sub(sample_idx);
                if cnt_usize > remaining {
                    return Err(TrimError::InvalidMp4("stts sample count exceeds stsz"));
                }
                if cnt_usize == 0 {
                    return Ok(true);
                }
                let d = u64::from(delta);
                let run_ticks = u64::from(cnt) * d;
                let next_time = run_time
                    .checked_add(run_ticks)
                    .ok_or(TrimError::InvalidMp4("sample timestamp overflow"))?;
                let last_sample_time = next_time - d;
                if run_time <= target_start_ticks {
                    if cnt_usize == 1 || last_sample_time <= target_start_ticks {
                        max_start_idx = sample_idx + cnt_usize - 1;
                    } else {
                        let k = ((target_start_ticks - run_time) / d) as usize;
                        max_start_idx = sample_idx + k;
                    }
                }
                if run_time < target_end_ticks {
                    if cnt_usize == 1 || last_sample_time < target_end_ticks {
                        end_idx = Some(sample_idx + cnt_usize - 1);
                        end_ticks_excl = next_time;
                    } else {
                        let k = ((target_end_ticks - 1 - run_time) / d) as usize;
                        end_idx = Some(sample_idx + k);
                        end_ticks_excl = run_time + ((k + 1) as u64) * d;
                    }
                }
                sample_idx += cnt_usize;
                run_time = next_time;
                if run_time >= target_end_ticks && run_time > target_start_ticks {
                    stopped_early = true;
                    return Ok(false);
                }
                Ok(true)
            })?;
            if !stopped_early && sample_idx != sample_count {
                return Err(TrimError::InvalidMp4("stts sample count mismatch"));
            }

            // Stream `stss` (0 heap alloc) up to the first sync entry > `max_start_idx`.
            let mut start_idx = 0_usize;
            reader.stream_be_u32_until::<TrimError>(table_off, count, |v| {
                let idx = (v as usize).saturating_sub(1);
                if idx <= max_start_idx {
                    start_idx = idx;
                    Ok(true)
                } else {
                    Ok(false)
                }
            })?;

            // Locate exact `(start_ticks, start_delta)` at `start_idx` in `stts`.
            let mut s_idx = 0_usize;
            let mut s_time = 0_u64;
            let mut start_ticks = 0_u64;
            let mut start_delta = 0_u32;
            reader.stream_be_u32_pairs::<TrimError>(
                stts_table_off,
                stts_entries,
                |cnt, delta| {
                    let cnt_usize = cnt as usize;
                    let d = u64::from(delta);
                    if start_idx < s_idx + cnt_usize {
                        start_ticks = s_time + ((start_idx - s_idx) as u64) * d;
                        start_delta = delta;
                        return Ok(false);
                    }
                    s_idx += cnt_usize;
                    s_time += u64::from(cnt) * d;
                    Ok(true)
                },
            )?;
            (start_idx, start_ticks, start_delta, end_idx, end_ticks_excl)
        }
    };

    let (end_idx, actual_end_ticks) = match end_idx_opt {
        Some(e) if e >= start_idx => (e, end_ticks_excl),
        _ => (
            start_idx,
            start_ticks
                .checked_add(u64::from(start_delta))
                .ok_or(TrimError::InvalidMp4("sample timestamp overflow"))?,
        ),
    };

    Ok(ResolvedTrimSpan {
        start_idx,
        end_idx,
        actual_start_secs: start_ticks as f64 / f64::from(timescale),
        actual_end_secs: actual_end_ticks as f64 / f64::from(timescale),
    })
}

fn audio_track_time_range_streaming<R: Read + Seek>(
    reader: &mut BoundedProbeReader<R>,
    stts: BoxSpan,
    sample_count: usize,
    timescale: u32,
    start_secs: f64,
    end_secs: f64,
) -> Result<Range<usize>, TrimError> {
    let (entries, table_off) = read_stts_header(reader, stts)?;
    let a_start_ticks = (start_secs * f64::from(timescale)).round() as u64;
    let a_end_ticks = (end_secs * f64::from(timescale)).round() as u64;

    let mut sample_idx = 0_usize;
    let mut run_time = 0_u64;
    let mut first: Option<usize> = None;
    let mut end = 0_usize;
    let mut stopped_early = false;

    reader.stream_be_u32_pairs(table_off, entries, |cnt, delta| {
        let cnt_usize = cnt as usize;
        let remaining = sample_count.saturating_sub(sample_idx);
        if cnt_usize > remaining {
            return Err(TrimError::InvalidMp4("stts sample count exceeds stsz"));
        }
        if cnt_usize == 0 {
            return Ok(true);
        }
        let d = u64::from(delta);
        let run_ticks = u64::from(cnt) * d;
        let next_time = run_time
            .checked_add(run_ticks)
            .ok_or(TrimError::InvalidMp4("sample timestamp overflow"))?;

        if d == 0 {
            if run_time > a_start_ticks && run_time < a_end_ticks {
                if first.is_none() {
                    first = Some(sample_idx);
                }
                end = sample_idx + cnt_usize;
            }
        } else if run_time < a_end_ticks && next_time > a_start_ticks {
            let k_lo = if run_time >= a_start_ticks {
                0_u64
            } else {
                (a_start_ticks - run_time) / d
            };
            let k_hi = if next_time <= a_end_ticks {
                cnt_usize as u64
            } else {
                (a_end_ticks - 1 - run_time) / d + 1
            };
            if k_lo < k_hi {
                if first.is_none() {
                    first = Some(sample_idx + k_lo as usize);
                }
                end = sample_idx + k_hi as usize;
            }
        }

        sample_idx += cnt_usize;
        run_time = next_time;
        if run_time >= a_end_ticks {
            stopped_early = true;
            return Ok(false);
        }
        Ok(true)
    })?;

    if !stopped_early && sample_idx != sample_count {
        return Err(TrimError::InvalidMp4("stts sample count mismatch"));
    }
    Ok(first.map_or(0..0, |s| s..end))
}

fn read_moov_bytes(f: &mut File) -> Result<Vec<u8>, TrimError> {
    let file_len = f.metadata()?.len();
    read_moov_bytes_from_reader(f, file_len)
}

fn read_moov_bytes_from_reader<R: Read + Seek>(
    r: &mut R,
    file_len: u64,
) -> Result<Vec<u8>, TrimError> {
    let mut src = DirectReaderSource(r);
    let moov = locate_moov_span(&mut src, file_len)?;
    let payload_len = usize::try_from(moov.payload_len())
        .map_err(|_| TrimError::InvalidMp4("moov box exceeds platform size limit"))?;
    let mut buf = vec![0_u8; payload_len];
    src.read_exact_at(moov.payload_start, &mut buf)?;
    Ok(buf)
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

struct VideoStsdMeta<'a> {
    fourcc: [u8; 4],
    width: u32,
    height: u32,
    bit_depth: u8,
    color_transfer: Option<u16>,
    is_hdr_transfer: bool,
    entry_payload: &'a [u8],
}

fn parse_video_stsd_meta(stsd: &[u8]) -> Result<VideoStsdMeta<'_>, TrimError> {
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
    Ok(VideoStsdMeta {
        fourcc,
        width,
        height,
        bit_depth,
        color_transfer,
        is_hdr_transfer,
        entry_payload: entry,
    })
}

fn parse_video_stsd(stsd: &[u8]) -> Result<VideoTrackDescription, TrimError> {
    let meta = parse_video_stsd_meta(stsd)?;
    Ok(VideoTrackDescription::RawSampleEntry {
        fourcc: meta.fourcc,
        width: meta.width,
        height: meta.height,
        entry_payload: meta.entry_payload.to_vec(),
    })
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

    fn make_full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + payload.len());
        out.extend_from_slice(&((12 + payload.len()) as u32).to_be_bytes());
        out.extend_from_slice(fourcc);
        out.push(version);
        out.extend_from_slice(&flags.to_be_bytes()[1..4]);
        out.extend_from_slice(payload);
        out
    }

    fn make_largesize_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + payload.len());
        out.extend_from_slice(&1_u32.to_be_bytes());
        out.extend_from_slice(fourcc);
        out.extend_from_slice(&((16 + payload.len()) as u64).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn streaming_probes_match_reference_across_box_variants_and_edge_cases() {
        let dir = std::env::temp_dir().join(format!(
            "wisp-mux-streaming-probe-parity-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);

        // Reference helper using full `parse_mp4_index` to check bit-exact parity.
        let assert_probe_parity = |path: &Path, ranges: &[(f64, f64)]| {
            let mut f = File::open(path).expect("open parity mp4");
            let idx = parse_mp4_index(&mut f).expect("reference parse_mp4_index");
            let moov = read_moov_bytes(&mut f).expect("reference moov");
            let ref_dur = parse_mvhd_duration(find_child_box(&moov, b"mvhd").expect("mvhd"))
                .expect("reference mvhd dur");
            let got_dur = probe_mp4_duration_secs(path).expect("streaming duration");
            assert_eq!(got_dur.to_bits(), ref_dur.to_bits());

            let info = probe_mp4_info(path).expect("streaming probe_mp4_info");
            let v = idx.video.as_ref().expect("ref video");
            let ref_v_ticks: u64 = v.samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
            let ref_v_bytes: u64 = v.samples.iter().map(|s| u64::from(s.size)).sum();
            let ref_v_dur = ref_v_ticks as f64 / f64::from(v.timescale);
            assert_eq!(info.video_sample_count, v.samples.len());
            assert_eq!(info.video_payload_bytes, ref_v_bytes);
            assert_eq!(info.duration_secs.to_bits(), ref_v_dur.to_bits());
            assert_eq!(info.audio_tracks.len(), idx.audio_tracks.len());
            for (got_a, ref_a) in info.audio_tracks.iter().zip(&idx.audio_tracks) {
                let ref_a_bytes: u64 = ref_a.samples.iter().map(|s| u64::from(s.size)).sum();
                let ref_a_ticks: u64 = ref_a.samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
                assert_eq!(got_a.label, ref_a.label);
                assert_eq!(got_a.sample_count, ref_a.samples.len());
                assert_eq!(got_a.payload_bytes, ref_a_bytes);
                assert_eq!(got_a.sample_rate, ref_a.config.sample_rate);
                assert_eq!(got_a.channels, ref_a.config.channels);
                assert_eq!(
                    got_a.duration_secs.to_bits(),
                    (ref_a_ticks as f64 / f64::from(ref_a.timescale)).to_bits()
                );
            }

            let audio_only = probe_mp4_audio_tracks(path).expect("streaming audio tracks");
            let ref_all_audio = parse_audio_traks(&moov, false).expect("ref all audio");
            assert_eq!(audio_only.len(), ref_all_audio.len());
            for (got_a, ref_a) in audio_only.iter().zip(&ref_all_audio) {
                let ref_a_bytes: u64 = ref_a.samples.iter().map(|s| u64::from(s.size)).sum();
                let ref_a_ticks: u64 = ref_a.samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
                assert_eq!(got_a.label, ref_a.label);
                assert_eq!(got_a.sample_count, ref_a.samples.len());
                assert_eq!(got_a.payload_bytes, ref_a_bytes);
                assert_eq!(got_a.bitrate_bps, ref_a.config.bitrate_bps);
                assert_eq!(
                    got_a.duration_secs.to_bits(),
                    (ref_a_ticks as f64 / f64::from(ref_a.timescale)).to_bits()
                );
            }

            for &(s, e) in ranges {
                let got_est = estimate_trimmed_mp4_size(path, s, e).expect("streaming estimate");
                let ref_span = resolve_video_trim_span(v, s, e).expect("ref span");
                let ref_vb: u64 = v.samples[ref_span.start_idx..=ref_span.end_idx]
                    .iter()
                    .map(|loc| u64::from(loc.size))
                    .sum();
                let mut ref_ab = 0_u64;
                let mut ref_as = 0_usize;
                for a in &idx.audio_tracks {
                    let r = audio_track_time_range(
                        a,
                        ref_span.actual_start_secs,
                        ref_span.actual_end_secs,
                    )
                    .expect("ref audio range");
                    ref_as += r.len();
                    ref_ab += a.samples[r].iter().map(|l| u64::from(l.size)).sum::<u64>();
                }
                let ref_vs = ref_span.end_idx - ref_span.start_idx + 1;
                let ref_tot = ref_vb + ref_ab + 8_192 + (ref_vs as u64) * 16 + (ref_as as u64) * 10;
                assert_eq!(
                    got_est.actual_start_secs.to_bits(),
                    ref_span.actual_start_secs.to_bits()
                );
                assert_eq!(
                    got_est.actual_end_secs.to_bits(),
                    ref_span.actual_end_secs.to_bits()
                );
                assert_eq!(got_est.video_bytes, ref_vb);
                assert_eq!(got_est.audio_bytes, ref_ab);
                assert_eq!(got_est.estimated_total_bytes, ref_tot);
                assert_eq!(got_est.video_samples, ref_vs);
            }
        };

        // Case 1: Exotic valid MP4 exercising:
        // - `mvhd` v1 (64-bit) & `mdhd` v1 (64-bit)
        // - 64-bit `largesize` `trak` box and `size == 0` EOF `moov` box
        // - `co64` > 4 GiB chunk offsets
        // - constant-size `stsz` (`default_size = 512`) on audio, variable `stsz` on video
        // - HEVC 10-bit PQ HDR (`hvc1` + `hvcC` + `colr` nclx 16 + `cLLI` + `mDCV`)
        // - out-of-order boxes: audio `trak` before video `trak`, `minf` before `hdlr`/`mdhd`,
        //   `mdia` before `tkhd` (verifying late `tkhd` flags/alt_group backfill), `stsz` before `stts`
        // - non-monotonic `stss` (`[1, 61, 31]`) and an extra 0-sample audio track
        let exotic_path = dir.join("exotic_v1_largesize_eof_co64_hdr.mp4");
        {
            let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isomhvc1mp41");
            let mdat = make_box(b"mdat", &[0_u8; 64]);

            // mvhd v1 (64-bit): creation(8) + mod(8) + timescale(4) + duration(8) + rest
            let mut mvhd_v1 = vec![0_u8; 108];
            mvhd_v1[16..20].copy_from_slice(&90_000_u32.to_be_bytes());
            mvhd_v1[20..28].copy_from_slice(&(4_u64 * 90_000).to_be_bytes());
            let mvhd = make_full_box(b"mvhd", 1, 0, &mvhd_v1);

            // Audio track 0 (placed BEFORE video track, constant-size stsz = 512, mdia before tkhd, minf before hdlr)
            let a_count = 188_u32; // ~4.01s @ 48kHz
            let mut mp4a_p = vec![0_u8; 28];
            mp4a_p[16..18].copy_from_slice(&2_u16.to_be_bytes());
            mp4a_p[24..28].copy_from_slice(&(48_000_u32 << 16).to_be_bytes());
            let mut a_stsd_p = Vec::new();
            a_stsd_p.extend_from_slice(&1_u32.to_be_bytes());
            a_stsd_p.extend_from_slice(&make_box(b"mp4a", &mp4a_p));
            let a_stsd = make_full_box(b"stsd", 0, 0, &a_stsd_p);

            // Constant-size stsz (`default_size = 512`, 0 entry table bytes)
            let mut a_stsz_p = Vec::new();
            a_stsz_p.extend_from_slice(&512_u32.to_be_bytes());
            a_stsz_p.extend_from_slice(&a_count.to_be_bytes());
            let a_stsz = make_full_box(b"stsz", 0, 0, &a_stsz_p);

            let mut a_stts_p = Vec::new();
            a_stts_p.extend_from_slice(&1_u32.to_be_bytes());
            a_stts_p.extend_from_slice(&a_count.to_be_bytes());
            a_stts_p.extend_from_slice(&1024_u32.to_be_bytes());
            let a_stts = make_full_box(b"stts", 0, 0, &a_stts_p);

            let mut a_stsc_p = Vec::new();
            a_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            a_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            a_stsc_p.extend_from_slice(&a_count.to_be_bytes());
            a_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            let a_stsc = make_full_box(b"stsc", 0, 0, &a_stsc_p);

            let mut a_co64_p = Vec::new();
            a_co64_p.extend_from_slice(&1_u32.to_be_bytes());
            a_co64_p.extend_from_slice(&(0x0000_0001_2000_0000_u64).to_be_bytes());
            let a_co64 = make_full_box(b"co64", 0, 0, &a_co64_p);

            let mut a_stbl_p = Vec::new();
            a_stbl_p.extend_from_slice(&a_stsz); // stsz BEFORE stts and stsd
            a_stbl_p.extend_from_slice(&a_stts);
            a_stbl_p.extend_from_slice(&a_stsc);
            a_stbl_p.extend_from_slice(&a_co64);
            a_stbl_p.extend_from_slice(&a_stsd);
            let a_minf = make_box(b"minf", &make_box(b"stbl", &a_stbl_p));

            // mdhd v1 (64-bit)
            let mut a_mdhd_v1 = vec![0_u8; 32];
            a_mdhd_v1[16..20].copy_from_slice(&48_000_u32.to_be_bytes());
            a_mdhd_v1[20..28].copy_from_slice(&(u64::from(a_count) * 1024).to_be_bytes());
            let a_mdhd = make_full_box(b"mdhd", 1, 0, &a_mdhd_v1);
            let mut a_hdlr_p = vec![0_u8; 20];
            a_hdlr_p[4..8].copy_from_slice(b"soun");
            a_hdlr_p.extend_from_slice(b"ConstAudio\0");
            let a_hdlr = make_full_box(b"hdlr", 0, 0, &a_hdlr_p);

            // minf BEFORE mdhd and hdlr
            let mut a_mdia_p = Vec::new();
            a_mdia_p.extend_from_slice(&a_minf);
            a_mdia_p.extend_from_slice(&a_mdhd);
            a_mdia_p.extend_from_slice(&a_hdlr);
            let a_mdia = make_box(b"mdia", &a_mdia_p);

            // tkhd v1 placed AFTER mdia
            let mut a_tkhd_v1 = vec![0_u8; 92];
            a_tkhd_v1[42..44].copy_from_slice(&7_u16.to_be_bytes()); // alternate_group = 7
            let a_tkhd = make_full_box(b"tkhd", 1, 0x03, &a_tkhd_v1);

            let mut a_trak_p = Vec::new();
            a_trak_p.extend_from_slice(&a_mdia);
            a_trak_p.extend_from_slice(&a_tkhd);
            let a_trak = make_largesize_box(b"trak", &a_trak_p);

            // Zero-sample audio track (skipped by probe_mp4_info, kept by probe_mp4_audio_tracks)
            let mut z_stsz_p = vec![0_u8; 8];
            z_stsz_p[4..8].copy_from_slice(&0_u32.to_be_bytes());
            let mut z_stbl_p = Vec::new();
            z_stbl_p.extend_from_slice(&a_stsd);
            z_stbl_p.extend_from_slice(&make_full_box(b"stts", 0, 0, &0_u32.to_be_bytes()));
            z_stbl_p.extend_from_slice(&make_full_box(b"stsc", 0, 0, &0_u32.to_be_bytes()));
            z_stbl_p.extend_from_slice(&make_full_box(b"stsz", 0, 0, &z_stsz_p));
            z_stbl_p.extend_from_slice(&make_full_box(b"stco", 0, 0, &0_u32.to_be_bytes()));
            let mut z_hdlr_p = vec![0_u8; 20];
            z_hdlr_p[4..8].copy_from_slice(b"soun");
            z_hdlr_p.extend_from_slice(b"EmptyStem\0");
            let mut z_mdia_p = Vec::new();
            z_mdia_p.extend_from_slice(&a_mdhd);
            z_mdia_p.extend_from_slice(&make_full_box(b"hdlr", 0, 0, &z_hdlr_p));
            z_mdia_p.extend_from_slice(&make_box(b"minf", &make_box(b"stbl", &z_stbl_p)));
            let z_trak = make_box(b"trak", &make_box(b"mdia", &z_mdia_p));

            // Video track: HEVC 10-bit PQ HDR (`colr` + `cLLI` + `mDCV`), non-monotonic `stss`
            let v_count = 120_usize; // 4s @ 30fps
            let mut hvcc_p = vec![0_u8; 23];
            hvcc_p[17] = 0xF8 | 2; // bitDepthLumaMinus8 = 2 -> 10-bit
            let colr = make_box(b"colr", &[b'n', b'c', b'l', b'x', 0, 9, 0, 16, 0, 9, 0]);
            let clli = make_box(b"cLLI", &[0x03, 0xE8, 0x01, 0x90]);
            let mdcv = make_box(b"mDCV", &[0_u8; 24]);
            let mut hvc1_p = vec![0_u8; 78];
            hvc1_p[24..26].copy_from_slice(&3840_u16.to_be_bytes());
            hvc1_p[26..28].copy_from_slice(&2160_u16.to_be_bytes());
            hvc1_p.extend_from_slice(&make_box(b"hvcC", &hvcc_p));
            hvc1_p.extend_from_slice(&colr);
            hvc1_p.extend_from_slice(&clli);
            hvc1_p.extend_from_slice(&mdcv);
            let mut v_stsd_p = Vec::new();
            v_stsd_p.extend_from_slice(&1_u32.to_be_bytes());
            v_stsd_p.extend_from_slice(&make_box(b"hvc1", &hvc1_p));
            let v_stsd = make_full_box(b"stsd", 0, 0, &v_stsd_p);

            let mut v_stts_p = Vec::new();
            v_stts_p.extend_from_slice(&2_u32.to_be_bytes());
            v_stts_p.extend_from_slice(&60_u32.to_be_bytes());
            v_stts_p.extend_from_slice(&2999_u32.to_be_bytes());
            v_stts_p.extend_from_slice(&60_u32.to_be_bytes());
            v_stts_p.extend_from_slice(&3001_u32.to_be_bytes());
            let v_stts = make_full_box(b"stts", 0, 0, &v_stts_p);

            // Non-monotonic `stss`: [1, 61, 31] forces Streaming fallback path
            let mut v_stss_p = Vec::new();
            v_stss_p.extend_from_slice(&3_u32.to_be_bytes());
            for kf in [1_u32, 61, 31] {
                v_stss_p.extend_from_slice(&kf.to_be_bytes());
            }
            let v_stss = make_full_box(b"stss", 0, 0, &v_stss_p);

            let mut v_stsz_p = Vec::new();
            v_stsz_p.extend_from_slice(&0_u32.to_be_bytes());
            v_stsz_p.extend_from_slice(&(v_count as u32).to_be_bytes());
            for i in 0..v_count {
                v_stsz_p.extend_from_slice(&(4000_u32 + (i as u32) * 37).to_be_bytes());
            }
            let v_stsz = make_full_box(b"stsz", 0, 0, &v_stsz_p);

            let mut v_stsc_p = Vec::new();
            v_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            v_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            v_stsc_p.extend_from_slice(&(v_count as u32).to_be_bytes());
            v_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            let v_stsc = make_full_box(b"stsc", 0, 0, &v_stsc_p);

            let mut v_co64_p = Vec::new();
            v_co64_p.extend_from_slice(&1_u32.to_be_bytes());
            v_co64_p.extend_from_slice(&(0x0000_0001_1000_0000_u64).to_be_bytes());
            let v_co64 = make_full_box(b"co64", 0, 0, &v_co64_p);

            let mut v_stbl_p = Vec::new();
            v_stbl_p.extend_from_slice(&v_stsd);
            v_stbl_p.extend_from_slice(&v_stts);
            v_stbl_p.extend_from_slice(&v_stss);
            v_stbl_p.extend_from_slice(&v_stsc);
            v_stbl_p.extend_from_slice(&v_stsz);
            v_stbl_p.extend_from_slice(&v_co64);

            let mut v_mdhd_v1 = vec![0_u8; 32];
            v_mdhd_v1[16..20].copy_from_slice(&90_000_u32.to_be_bytes());
            v_mdhd_v1[20..28].copy_from_slice(&(4_u64 * 90_000).to_be_bytes());
            let mut v_hdlr_p = vec![0_u8; 20];
            v_hdlr_p[4..8].copy_from_slice(b"vide");
            v_hdlr_p.extend_from_slice(b"VideoHandler\0");
            let mut v_mdia_p = Vec::new();
            v_mdia_p.extend_from_slice(&make_full_box(b"mdhd", 1, 0, &v_mdhd_v1));
            v_mdia_p.extend_from_slice(&make_full_box(b"hdlr", 0, 0, &v_hdlr_p));
            v_mdia_p.extend_from_slice(&make_box(b"minf", &make_box(b"stbl", &v_stbl_p)));
            let v_trak = make_box(b"trak", &make_box(b"mdia", &v_mdia_p));

            let mut moov_p = Vec::new();
            moov_p.extend_from_slice(&mvhd);
            moov_p.extend_from_slice(&a_trak);
            moov_p.extend_from_slice(&z_trak);
            moov_p.extend_from_slice(&v_trak);

            // `size == 0` EOF `moov` box at end of file!
            let mut file_bytes = Vec::new();
            file_bytes.extend_from_slice(&ftyp);
            file_bytes.extend_from_slice(&mdat);
            file_bytes.extend_from_slice(&0_u32.to_be_bytes());
            file_bytes.extend_from_slice(b"moov");
            file_bytes.extend_from_slice(&moov_p);
            std::fs::write(&exotic_path, &file_bytes).expect("write exotic mp4");
        }

        assert_probe_parity(
            &exotic_path,
            &[
                (0.0, 0.0001),  // sub-frame / clamped to 1 sample
                (0.5, 2.5),     // spans stts run boundary
                (2.2, 3.8),     // hits non-monotonic stss [1, 61, 31]
                (0.0, 999.0),   // clamped past EOF
                (500.0, 600.0), // start past EOF
            ],
        );
        let exotic_info = probe_mp4_info(&exotic_path).expect("exotic info");
        assert_eq!(&exotic_info.video_fourcc, b"hvc1");
        assert_eq!(exotic_info.bit_depth, 10);
        assert!(exotic_info.is_pq_hdr());
        assert_eq!((exotic_info.width, exotic_info.height), (3840, 2160));
        assert_eq!(exotic_info.audio_tracks.len(), 1);
        assert_eq!(exotic_info.audio_tracks[0].label, "ConstAudio");
        assert_eq!(exotic_info.audio_tracks[0].tkhd_flags, 0x03);
        assert_eq!(exotic_info.audio_tracks[0].alternate_group, 7);
        assert_eq!(exotic_info.audio_tracks[0].payload_bytes, 188 * 512);
        let exotic_all_aud = probe_mp4_audio_tracks(&exotic_path).expect("exotic all audio");
        assert_eq!(exotic_all_aud.len(), 2);
        assert_eq!(exotic_all_aud[0].tkhd_flags, 0x03);
        assert_eq!(exotic_all_aud[0].alternate_group, 7);
        assert_eq!(exotic_all_aud[1].label, "EmptyStem");
        assert_eq!(exotic_all_aud[1].sample_count, 0);

        // Case 2: Zero-audio video-only AV1 10-bit MP4 without `stss` (all-sync)
        let av1_path = dir.join("av1_video_only_no_stss.mp4");
        {
            let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isomav01mp41");
            let mut mvhd_p = vec![0_u8; 96];
            mvhd_p[8..12].copy_from_slice(&90_000_u32.to_be_bytes());
            mvhd_p[12..16].copy_from_slice(&(2_u32 * 90_000).to_be_bytes());
            let mut av01_p = vec![0_u8; 78];
            av01_p[24..26].copy_from_slice(&1920_u16.to_be_bytes());
            av01_p[26..28].copy_from_slice(&1080_u16.to_be_bytes());
            av01_p.extend_from_slice(&make_box(b"av1C", &[0x81, 0x08, 0x4C, 0x00]));
            let mut stsd_p = Vec::new();
            stsd_p.extend_from_slice(&1_u32.to_be_bytes());
            stsd_p.extend_from_slice(&make_box(b"av01", &av01_p));
            let mut stts_p = Vec::new();
            stts_p.extend_from_slice(&1_u32.to_be_bytes());
            stts_p.extend_from_slice(&60_u32.to_be_bytes());
            stts_p.extend_from_slice(&3000_u32.to_be_bytes());
            let mut stsc_p = Vec::new();
            stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            stsc_p.extend_from_slice(&60_u32.to_be_bytes());
            stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            let mut stsz_p = Vec::new();
            stsz_p.extend_from_slice(&1024_u32.to_be_bytes()); // constant size 1024
            stsz_p.extend_from_slice(&60_u32.to_be_bytes());
            let mut stco_p = Vec::new();
            stco_p.extend_from_slice(&1_u32.to_be_bytes());
            stco_p.extend_from_slice(&4096_u32.to_be_bytes());
            let mut stbl_p = Vec::new();
            stbl_p.extend_from_slice(&make_full_box(b"stsd", 0, 0, &stsd_p));
            stbl_p.extend_from_slice(&make_full_box(b"stts", 0, 0, &stts_p));
            stbl_p.extend_from_slice(&make_full_box(b"stsc", 0, 0, &stsc_p));
            stbl_p.extend_from_slice(&make_full_box(b"stsz", 0, 0, &stsz_p));
            stbl_p.extend_from_slice(&make_full_box(b"stco", 0, 0, &stco_p));
            let mut mdhd_p = vec![0_u8; 20];
            mdhd_p[8..12].copy_from_slice(&90_000_u32.to_be_bytes());
            mdhd_p[12..16].copy_from_slice(&(2_u32 * 90_000).to_be_bytes());
            let mut hdlr_p = vec![0_u8; 20];
            hdlr_p[4..8].copy_from_slice(b"vide");
            let mut mdia_p = Vec::new();
            mdia_p.extend_from_slice(&make_full_box(b"mdhd", 0, 0, &mdhd_p));
            mdia_p.extend_from_slice(&make_full_box(b"hdlr", 0, 0, &hdlr_p));
            mdia_p.extend_from_slice(&make_box(b"minf", &make_box(b"stbl", &stbl_p)));
            let mut moov_p = Vec::new();
            moov_p.extend_from_slice(&make_full_box(b"mvhd", 0, 0, &mvhd_p));
            moov_p.extend_from_slice(&make_box(b"trak", &make_box(b"mdia", &mdia_p)));
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&ftyp);
            bytes.extend_from_slice(&make_box(b"moov", &moov_p));
            bytes.extend_from_slice(&make_box(b"mdat", &[0_u8; 64]));
            std::fs::write(&av1_path, &bytes).expect("write av1 mp4");
        }
        assert_probe_parity(&av1_path, &[(0.0, 1.0), (0.75, 1.5), (1.99, 5.0)]);
        let av1_info = probe_mp4_info(&av1_path).expect("av1 info");
        assert_eq!(&av1_info.video_fourcc, b"av01");
        assert_eq!(av1_info.bit_depth, 10);
        assert!(av1_info.audio_tracks.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interleaved_lossless_trim_is_single_pass_and_preserves_exact_samples_and_edge_layouts() {
        struct CountingReader<R> {
            inner: R,
            pos: u64,
            bytes_read: u64,
            forward_seeks: usize,
            backward_seeks: usize,
            track_after_offset: Option<u64>,
            mdat_bytes_read: u64,
            mdat_forward_seeks: usize,
            mdat_backward_seeks: usize,
        }

        impl<R> CountingReader<R> {
            fn new(inner: R, mdat_end: Option<u64>) -> Self {
                Self {
                    inner,
                    pos: 0,
                    bytes_read: 0,
                    forward_seeks: 0,
                    backward_seeks: 0,
                    track_after_offset: mdat_end,
                    mdat_bytes_read: 0,
                    mdat_forward_seeks: 0,
                    mdat_backward_seeks: 0,
                }
            }
        }

        impl<R: Read> Read for CountingReader<R> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.inner.read(buf)?;
                let in_mdat = self
                    .track_after_offset
                    .is_some_and(|limit| self.pos < limit);
                self.pos += n as u64;
                self.bytes_read += n as u64;
                if in_mdat {
                    self.mdat_bytes_read += n as u64;
                }
                Ok(n)
            }
        }

        impl<R: Seek> Seek for CountingReader<R> {
            fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
                let prev = self.pos;
                let next = self.inner.seek(style)?;
                let in_mdat = self
                    .track_after_offset
                    .is_some_and(|limit| prev < limit && next < limit);
                if next < prev {
                    self.backward_seeks += 1;
                    if in_mdat {
                        self.mdat_backward_seeks += 1;
                    }
                } else if next > prev {
                    self.forward_seeks += 1;
                    if in_mdat {
                        self.mdat_forward_seeks += 1;
                    }
                }
                self.pos = next;
                Ok(next)
            }
        }

        // Build a finely-interleaved 7-track MP4 (2 KiB audio chunks interleaved every 30 KiB
        // video chunk, moov at EOF) and verify 0 backward seeks & ~1.0x read amp during trim.
        let rounds = 30_usize; // 5s @ 60fps (10 frames/round = 300 video frames)
        let v_per_round = 10_usize;
        let v_sz = 3072_usize; // 30 KiB video chunk per round
        let a_per_round = 8_usize;
        let a_sz = 256_usize; // 2 KiB audio chunk per track per round
        let n_audio = 7_usize;

        let ftyp = make_box(b"ftyp", b"isom\x00\x00\x02\x00isomiso2avc1mp41");
        let mdat_data_start = ftyp.len() as u64 + 16;
        let mut src_bytes = Vec::new();
        src_bytes.extend_from_slice(&ftyp);
        src_bytes.extend_from_slice(&1_u32.to_be_bytes());
        src_bytes.extend_from_slice(b"mdat");
        src_bytes.extend_from_slice(&0_u64.to_be_bytes()); // patched below

        let mut v_chunk_offs = Vec::with_capacity(rounds);
        let mut a_chunk_offs: Vec<Vec<u64>> =
            (0..n_audio).map(|_| Vec::with_capacity(rounds)).collect();
        let mut expected_v = Vec::with_capacity(rounds * v_per_round);
        let mut expected_a: Vec<Vec<Vec<u8>>> = (0..n_audio)
            .map(|_| Vec::with_capacity(rounds * a_per_round))
            .collect();

        for r in 0..rounds {
            v_chunk_offs.push(src_bytes.len() as u64);
            for vf in 0..v_per_round {
                let idx = r * v_per_round + vf;
                let mut pkt = vec![((idx * 13 + 7) & 0xFF) as u8; v_sz];
                pkt[0..4].copy_from_slice(&((v_sz - 4) as u32).to_be_bytes());
                pkt[4] = if idx.is_multiple_of(60) { 0x65 } else { 0x41 };
                pkt[5] = (idx & 0xFF) as u8;
                src_bytes.extend_from_slice(&pkt);
                expected_v.push(pkt);
            }
            for t in 0..n_audio {
                a_chunk_offs[t].push(src_bytes.len() as u64);
                for af in 0..a_per_round {
                    let idx = r * a_per_round + af;
                    let mut pkt = vec![((t * 37 + idx * 11) & 0xFF) as u8; a_sz];
                    pkt[0] = 0x21;
                    pkt[1] = t as u8;
                    pkt[2] = (idx & 0xFF) as u8;
                    src_bytes.extend_from_slice(&pkt);
                    expected_a[t].push(pkt);
                }
            }
        }
        let mdat_end = src_bytes.len() as u64;
        let mdat_total = mdat_end - (ftyp.len() as u64);
        src_bytes[ftyp.len() + 8..ftyp.len() + 16].copy_from_slice(&mdat_total.to_be_bytes());

        // Append moov at EOF
        let v_count = rounds * v_per_round;
        let a_count = rounds * a_per_round;
        let mut mvhd_p = vec![0_u8; 96];
        mvhd_p[8..12].copy_from_slice(&90_000_u32.to_be_bytes());
        mvhd_p[12..16].copy_from_slice(&((v_count as u32) * 1500).to_be_bytes());
        let mut avc1_p = vec![0_u8; 78];
        avc1_p[24..26].copy_from_slice(&1920_u16.to_be_bytes());
        avc1_p[26..28].copy_from_slice(&1080_u16.to_be_bytes());
        avc1_p.extend_from_slice(&make_box(
            b"avcC",
            &[
                1, 0x64, 0, 0x2A, 0xFF, 0xE1, 0, 4, 0x67, 0x64, 0, 0x2A, 1, 0, 2, 0x68, 0xEE,
            ],
        ));
        let mut v_stsd_p = Vec::new();
        v_stsd_p.extend_from_slice(&1_u32.to_be_bytes());
        v_stsd_p.extend_from_slice(&make_box(b"avc1", &avc1_p));
        let mut v_stts_p = Vec::new();
        v_stts_p.extend_from_slice(&1_u32.to_be_bytes());
        v_stts_p.extend_from_slice(&(v_count as u32).to_be_bytes());
        v_stts_p.extend_from_slice(&1500_u32.to_be_bytes());
        let mut v_stss_p = Vec::new();
        let kfs: Vec<u32> = (0..v_count).step_by(60).map(|i| (i + 1) as u32).collect();
        v_stss_p.extend_from_slice(&(kfs.len() as u32).to_be_bytes());
        for kf in kfs {
            v_stss_p.extend_from_slice(&kf.to_be_bytes());
        }
        let mut v_stsc_p = Vec::new();
        v_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
        v_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
        v_stsc_p.extend_from_slice(&(v_per_round as u32).to_be_bytes());
        v_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
        let mut v_stsz_p = Vec::new();
        v_stsz_p.extend_from_slice(&(v_sz as u32).to_be_bytes());
        v_stsz_p.extend_from_slice(&(v_count as u32).to_be_bytes());
        let mut v_co64_p = Vec::new();
        v_co64_p.extend_from_slice(&(v_chunk_offs.len() as u32).to_be_bytes());
        for &o in &v_chunk_offs {
            v_co64_p.extend_from_slice(&o.to_be_bytes());
        }
        let mut v_stbl_p = Vec::new();
        v_stbl_p.extend_from_slice(&make_full_box(b"stsd", 0, 0, &v_stsd_p));
        v_stbl_p.extend_from_slice(&make_full_box(b"stts", 0, 0, &v_stts_p));
        v_stbl_p.extend_from_slice(&make_full_box(b"stss", 0, 0, &v_stss_p));
        v_stbl_p.extend_from_slice(&make_full_box(b"stsc", 0, 0, &v_stsc_p));
        v_stbl_p.extend_from_slice(&make_full_box(b"stsz", 0, 0, &v_stsz_p));
        v_stbl_p.extend_from_slice(&make_full_box(b"co64", 0, 0, &v_co64_p));
        let mut v_mdhd_p = vec![0_u8; 20];
        v_mdhd_p[8..12].copy_from_slice(&90_000_u32.to_be_bytes());
        v_mdhd_p[12..16].copy_from_slice(&((v_count as u32) * 1500).to_be_bytes());
        let mut v_hdlr_p = vec![0_u8; 20];
        v_hdlr_p[4..8].copy_from_slice(b"vide");
        let mut v_mdia_p = Vec::new();
        v_mdia_p.extend_from_slice(&make_full_box(b"mdhd", 0, 0, &v_mdhd_p));
        v_mdia_p.extend_from_slice(&make_full_box(b"hdlr", 0, 0, &v_hdlr_p));
        v_mdia_p.extend_from_slice(&make_box(b"minf", &make_box(b"stbl", &v_stbl_p)));

        let mut moov_p = Vec::new();
        moov_p.extend_from_slice(&make_full_box(b"mvhd", 0, 0, &mvhd_p));
        moov_p.extend_from_slice(&make_box(b"trak", &make_box(b"mdia", &v_mdia_p)));

        for (t, chunk_offs) in a_chunk_offs.iter().enumerate() {
            let mut mp4a_p = vec![0_u8; 28];
            mp4a_p[16..18].copy_from_slice(&2_u16.to_be_bytes());
            mp4a_p[24..28].copy_from_slice(&(48_000_u32 << 16).to_be_bytes());
            let mut a_stsd_p = Vec::new();
            a_stsd_p.extend_from_slice(&1_u32.to_be_bytes());
            a_stsd_p.extend_from_slice(&make_box(b"mp4a", &mp4a_p));
            let mut a_stts_p = Vec::new();
            a_stts_p.extend_from_slice(&1_u32.to_be_bytes());
            a_stts_p.extend_from_slice(&(a_count as u32).to_be_bytes());
            a_stts_p.extend_from_slice(&1024_u32.to_be_bytes());
            let mut a_stsc_p = Vec::new();
            a_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            a_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            a_stsc_p.extend_from_slice(&(a_per_round as u32).to_be_bytes());
            a_stsc_p.extend_from_slice(&1_u32.to_be_bytes());
            let mut a_stsz_p = Vec::new();
            a_stsz_p.extend_from_slice(&(a_sz as u32).to_be_bytes());
            a_stsz_p.extend_from_slice(&(a_count as u32).to_be_bytes());
            let mut a_co64_p = Vec::new();
            a_co64_p.extend_from_slice(&(chunk_offs.len() as u32).to_be_bytes());
            for &o in chunk_offs {
                a_co64_p.extend_from_slice(&o.to_be_bytes());
            }
            let mut a_stbl_p = Vec::new();
            a_stbl_p.extend_from_slice(&make_full_box(b"stsd", 0, 0, &a_stsd_p));
            a_stbl_p.extend_from_slice(&make_full_box(b"stts", 0, 0, &a_stts_p));
            a_stbl_p.extend_from_slice(&make_full_box(b"stsc", 0, 0, &a_stsc_p));
            a_stbl_p.extend_from_slice(&make_full_box(b"stsz", 0, 0, &a_stsz_p));
            a_stbl_p.extend_from_slice(&make_full_box(b"co64", 0, 0, &a_co64_p));
            let mut a_mdhd_p = vec![0_u8; 20];
            a_mdhd_p[8..12].copy_from_slice(&48_000_u32.to_be_bytes());
            a_mdhd_p[12..16].copy_from_slice(&((a_count as u32) * 1024).to_be_bytes());
            let mut a_hdlr_p = vec![0_u8; 20];
            a_hdlr_p[4..8].copy_from_slice(b"soun");
            a_hdlr_p.extend_from_slice(format!("Track{t}\0").as_bytes());
            let mut a_mdia_p = Vec::new();
            a_mdia_p.extend_from_slice(&make_full_box(b"mdhd", 0, 0, &a_mdhd_p));
            a_mdia_p.extend_from_slice(&make_full_box(b"hdlr", 0, 0, &a_hdlr_p));
            a_mdia_p.extend_from_slice(&make_box(b"minf", &make_box(b"stbl", &a_stbl_p)));
            moov_p.extend_from_slice(&make_box(b"trak", &make_box(b"mdia", &a_mdia_p)));
        }
        src_bytes.extend_from_slice(&make_box(b"moov", &moov_p));
        let src_len = src_bytes.len() as u64;

        // Plan + execute via CountingReader
        let mut cursor = io::Cursor::new(&src_bytes);
        let plan = plan_lossless_trim(&mut cursor, src_len, 1.2, 4.1).expect("plan trim");
        // All interior interleaved rounds coalesce into 1 contiguous CopyOp; only the start/end
        // partial boundary rounds can contribute per-track ops (`<= 1 + 2 * n_audio`).
        assert!(
            plan.copy_ops.len() <= 1 + 2 * n_audio,
            "copy_ops={}",
            plan.copy_ops.len()
        );
        let mut counting = CountingReader::new(io::Cursor::new(&src_bytes), Some(mdat_end));
        let mut out_bytes = Vec::new();
        let sum = execute_lossless_trim(&mut counting, &plan, &mut out_bytes).expect("exec trim");
        assert_eq!(
            counting.mdat_backward_seeks, 0,
            "must perform 0 backward seeks"
        );
        assert!(
            counting.mdat_forward_seeks <= 2,
            "must copy interleaved mdat in a single forward pass (forward_seeks={})",
            counting.mdat_forward_seeks
        );
        assert!(
            counting.mdat_bytes_read <= plan.total_mdat_payload + MP4_IO_BUF_CAPACITY as u64,
            "single-pass mdat read overhead must not exceed one I/O buffer (read={}, payload={})",
            counting.mdat_bytes_read,
            plan.total_mdat_payload
        );
        assert_eq!(out_bytes.len() as u64, sum.bytes_written);
        assert_eq!(sum.audio_tracks, n_audio);

        // Verify fast-start top-level order: ftyp -> moov -> mdat
        let top_boxes: Vec<[u8; 4]> = iter_child_boxes(&out_bytes)
            .into_iter()
            .map(|(f, _)| f)
            .collect();
        assert_eq!(top_boxes, vec![*b"ftyp", *b"moov", *b"mdat"]);

        // Re-parse output and verify EVERY video & audio sample matches bit-for-bit!
        let mut out_cur = io::Cursor::new(&out_bytes);
        let out_idx =
            parse_mp4_index_from_reader(&mut out_cur, out_bytes.len() as u64).expect("parse out");
        let out_v = out_idx.video.expect("out video");
        assert_eq!(
            out_v.samples.len(),
            plan.span.end_idx - plan.span.start_idx + 1
        );
        for (i, loc) in out_v.samples.iter().enumerate() {
            let got = &out_bytes[loc.offset as usize..(loc.offset + u64::from(loc.size)) as usize];
            assert_eq!(got, expected_v[plan.span.start_idx + i].as_slice());
        }
        assert_eq!(out_idx.audio_tracks.len(), n_audio);
        let mut src_cur = io::Cursor::new(&src_bytes);
        let src_idx = parse_mp4_index_from_reader(&mut src_cur, src_len).expect("parse src");
        for t in 0..n_audio {
            let want_range = audio_track_time_range(
                &src_idx.audio_tracks[t],
                plan.span.actual_start_secs,
                plan.span.actual_end_secs,
            )
            .expect("want audio range");
            let out_a = &out_idx.audio_tracks[t];
            assert_eq!(out_a.samples.len(), want_range.len());
            for (i, loc) in out_a.samples.iter().enumerate() {
                let got =
                    &out_bytes[loc.offset as usize..(loc.offset + u64::from(loc.size)) as usize];
                assert_eq!(got, expected_a[t][want_range.start + i].as_slice());
            }
        }

        // Virtual > 4 GiB `co64` offset trim test (zero multi-GB disk/RAM usage!)
        struct VirtualHighOffsetMp4 {
            ftyp_and_mdat_hdr: Vec<u8>,
            high_offset: u64,
            high_payload: Vec<u8>,
            moov_offset: u64,
            moov: Vec<u8>,
            pos: u64,
        }
        impl Read for VirtualHighOffsetMp4 {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let total_len = self.moov_offset + self.moov.len() as u64;
                if self.pos >= total_len {
                    return Ok(0);
                }
                let (slice, base) = if self.pos < self.ftyp_and_mdat_hdr.len() as u64 {
                    (self.ftyp_and_mdat_hdr.as_slice(), 0_u64)
                } else if self.pos >= self.high_offset
                    && self.pos < self.high_offset + self.high_payload.len() as u64
                {
                    (self.high_payload.as_slice(), self.high_offset)
                } else if self.pos >= self.moov_offset {
                    (self.moov.as_slice(), self.moov_offset)
                } else {
                    let zeros = ((self.high_offset.min(self.moov_offset)) - self.pos)
                        .min(buf.len() as u64) as usize;
                    buf[..zeros].fill(0);
                    self.pos += zeros as u64;
                    return Ok(zeros);
                };
                let start = (self.pos - base) as usize;
                let take = (slice.len() - start).min(buf.len());
                buf[..take].copy_from_slice(&slice[start..start + take]);
                self.pos += take as u64;
                Ok(take)
            }
        }
        impl Seek for VirtualHighOffsetMp4 {
            fn seek(&mut self, style: SeekFrom) -> io::Result<u64> {
                let total_len = self.moov_offset + self.moov.len() as u64;
                let next = match style {
                    SeekFrom::Start(o) => o,
                    SeekFrom::Current(d) => self.pos.checked_add_signed(d).unwrap(),
                    SeekFrom::End(d) => total_len.checked_add_signed(d).unwrap(),
                };
                self.pos = next;
                Ok(next)
            }
        }

        let high_base = 0x0000_0001_1000_0000_u64; // > 4 GiB!
        let mut ftyp_mdat_hdr = ftyp.clone();
        ftyp_mdat_hdr.extend_from_slice(&1_u32.to_be_bytes());
        ftyp_mdat_hdr.extend_from_slice(b"mdat");
        let high_payload: Vec<u8> = (0..16_u8).flat_map(|i| vec![0xA0 + i; 32]).collect();
        let moov_offset = high_base + high_payload.len() as u64;
        let virt_mdat_size = moov_offset - (ftyp.len() as u64);
        ftyp_mdat_hdr.extend_from_slice(&virt_mdat_size.to_be_bytes());

        // Single-chunk video (out-of-order samples at high_base+256 then high_base+0) + 1 audio track
        let mut hv_stts = Vec::new();
        hv_stts.extend_from_slice(&1_u32.to_be_bytes());
        hv_stts.extend_from_slice(&2_u32.to_be_bytes());
        hv_stts.extend_from_slice(&3000_u32.to_be_bytes());
        let mut hv_stsc = Vec::new();
        hv_stsc.extend_from_slice(&1_u32.to_be_bytes());
        hv_stsc.extend_from_slice(&1_u32.to_be_bytes());
        hv_stsc.extend_from_slice(&1_u32.to_be_bytes());
        hv_stsc.extend_from_slice(&1_u32.to_be_bytes());
        let mut hv_stsz = Vec::new();
        hv_stsz.extend_from_slice(&64_u32.to_be_bytes());
        hv_stsz.extend_from_slice(&2_u32.to_be_bytes());
        let mut hv_co64 = Vec::new();
        hv_co64.extend_from_slice(&2_u32.to_be_bytes());
        // Deliberately non-monotonic (sample 0 at +256, sample 1 at +0)
        hv_co64.extend_from_slice(&(high_base + 256).to_be_bytes());
        hv_co64.extend_from_slice(&high_base.to_be_bytes());
        let mut hv_stbl = Vec::new();
        hv_stbl.extend_from_slice(&make_full_box(b"stsd", 0, 0, &v_stsd_p));
        hv_stbl.extend_from_slice(&make_full_box(b"stts", 0, 0, &hv_stts));
        hv_stbl.extend_from_slice(&make_full_box(b"stsc", 0, 0, &hv_stsc));
        hv_stbl.extend_from_slice(&make_full_box(b"stsz", 0, 0, &hv_stsz));
        hv_stbl.extend_from_slice(&make_full_box(b"co64", 0, 0, &hv_co64));
        let mut hv_mdia = Vec::new();
        hv_mdia.extend_from_slice(&make_full_box(b"mdhd", 0, 0, &v_mdhd_p));
        hv_mdia.extend_from_slice(&make_full_box(b"hdlr", 0, 0, &v_hdlr_p));
        hv_mdia.extend_from_slice(&make_box(b"minf", &make_box(b"stbl", &hv_stbl)));
        let mut h_moov_p = Vec::new();
        h_moov_p.extend_from_slice(&make_full_box(b"mvhd", 0, 0, &mvhd_p));
        h_moov_p.extend_from_slice(&make_box(b"trak", &make_box(b"mdia", &hv_mdia)));
        let h_moov = make_box(b"moov", &h_moov_p);
        let virt_len = moov_offset + h_moov.len() as u64;

        let virt_reader = VirtualHighOffsetMp4 {
            ftyp_and_mdat_hdr: ftyp_mdat_hdr,
            high_offset: high_base,
            high_payload: high_payload.clone(),
            moov_offset,
            moov: h_moov,
            pos: 0,
        };
        let mut high_out = Vec::new();
        let high_sum =
            trim_mp4_lossless_with_reader(virt_reader, virt_len, &mut high_out, 0.0, 1.0)
                .expect("trim >4GiB co64 out-of-order video-only");
        assert_eq!(high_sum.video_samples, 2);
        assert_eq!(high_sum.audio_tracks, 0);
        let mut ho_cur = io::Cursor::new(&high_out);
        let ho_idx =
            parse_mp4_index_from_reader(&mut ho_cur, high_out.len() as u64).expect("parse high");
        let ho_v = ho_idx.video.expect("high video");
        assert_eq!(
            &high_out[ho_v.samples[0].offset as usize..ho_v.samples[0].offset as usize + 64],
            &high_payload[256..320]
        );
        assert_eq!(
            &high_out[ho_v.samples[1].offset as usize..ho_v.samples[1].offset as usize + 64],
            &high_payload[0..64]
        );
        assert_eq!(mdat_data_start, ftyp.len() as u64 + 16);
    }

    #[test]
    fn streaming_probes_reject_malformed_and_truncated_containers_safely() {
        let dir = std::env::temp_dir().join(format!(
            "wisp-mux-streaming-malformed-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);

        // 1. Empty file -> IncompleteRecording
        let empty = dir.join("empty.mp4");
        std::fs::write(&empty, b"").unwrap();
        assert!(matches!(
            probe_mp4_duration_secs(&empty),
            Err(TrimError::IncompleteRecording)
        ));
        assert!(matches!(
            probe_mp4_info(&empty),
            Err(TrimError::IncompleteRecording)
        ));
        assert!(matches!(
            probe_mp4_audio_tracks(&empty),
            Err(TrimError::IncompleteRecording)
        ));
        assert!(matches!(
            estimate_trimmed_mp4_size(&empty, 0.0, 1.0),
            Err(TrimError::IncompleteRecording)
        ));

        // 2. Truncated 64-bit largesize box header
        let trunc64 = dir.join("trunc64.mp4");
        std::fs::write(&trunc64, b"\x00\x00\x00\x01moov\x00\x00").unwrap();
        assert!(matches!(
            probe_mp4_duration_secs(&trunc64),
            Err(TrimError::InvalidMp4("truncated 64-bit box header"))
        ));
        assert!(matches!(
            probe_mp4_info(&trunc64),
            Err(TrimError::InvalidMp4("truncated 64-bit box header"))
        ));

        // 3. Corrupt top-level box size (< 8 and > file_len)
        let bad_sz = dir.join("bad_size.mp4");
        std::fs::write(&bad_sz, b"\x00\x00\x00\x04ftyp0000").unwrap();
        assert!(matches!(
            probe_mp4_duration_secs(&bad_sz),
            Err(TrimError::InvalidMp4("corrupt top-level box size"))
        ));
        std::fs::write(&bad_sz, b"\x00\x00\xFF\xFFmoov0000").unwrap();
        assert!(matches!(
            probe_mp4_info(&bad_sz),
            Err(TrimError::InvalidMp4("corrupt top-level box size"))
        ));

        // 4. Truncated mvhd and zero-timescale mvhd
        let bad_mvhd = dir.join("bad_mvhd.mp4");
        std::fs::write(
            &bad_mvhd,
            make_box(b"moov", &make_box(b"mvhd", &[0_u8; 10])),
        )
        .unwrap();
        assert!(matches!(
            probe_mp4_duration_secs(&bad_mvhd),
            Err(TrimError::InvalidMp4("truncated mvhd"))
        ));
        std::fs::write(
            &bad_mvhd,
            make_box(b"moov", &make_box(b"mvhd", &[0_u8; 32])),
        )
        .unwrap();
        assert!(matches!(
            probe_mp4_duration_secs(&bad_mvhd),
            Err(TrimError::InvalidMp4("zero mvhd timescale"))
        ));

        // 5. Truncated stsz / stts mismatch in streaming probes
        let bad_stbl = dir.join("bad_stbl.mp4");
        let mut mdhd_p = vec![0_u8; 20];
        mdhd_p[8..12].copy_from_slice(&48_000_u32.to_be_bytes());
        let mut hdlr_p = vec![0_u8; 20];
        hdlr_p[4..8].copy_from_slice(b"soun");
        let mut stsz_ovf = vec![0_u8; 8];
        stsz_ovf[4..8].copy_from_slice(&100_u32.to_be_bytes()); // declares 100 entries, 0 follow
        let mut stbl_p = Vec::new();
        stbl_p.extend_from_slice(&make_full_box(b"stts", 0, 0, &0_u32.to_be_bytes()));
        stbl_p.extend_from_slice(&make_full_box(b"stsc", 0, 0, &0_u32.to_be_bytes()));
        stbl_p.extend_from_slice(&make_full_box(b"stsz", 0, 0, &stsz_ovf));
        stbl_p.extend_from_slice(&make_full_box(b"stco", 0, 0, &0_u32.to_be_bytes()));
        let mut mdia_p = Vec::new();
        mdia_p.extend_from_slice(&make_full_box(b"mdhd", 0, 0, &mdhd_p));
        mdia_p.extend_from_slice(&make_full_box(b"hdlr", 0, 0, &hdlr_p));
        mdia_p.extend_from_slice(&make_box(b"minf", &make_box(b"stbl", &stbl_p)));
        std::fs::write(
            &bad_stbl,
            make_box(b"moov", &make_box(b"trak", &make_box(b"mdia", &mdia_p))),
        )
        .unwrap();
        assert!(matches!(
            probe_mp4_audio_tracks(&bad_stbl),
            Err(TrimError::InvalidMp4("stsz entry overflow"))
        ));
        assert!(matches!(
            probe_mp4_info(&bad_stbl),
            Err(TrimError::InvalidMp4("stsz entry overflow"))
        ));
        assert!(matches!(
            estimate_trimmed_mp4_size(&bad_stbl, 0.0, 1.0),
            Err(TrimError::InvalidMp4("stsz entry overflow"))
        ));

        // 6. Invalid trim ranges rejected before file open
        assert!(matches!(
            estimate_trimmed_mp4_size(&empty, -1.0, 2.0),
            Err(TrimError::InvalidRange { .. })
        ));
        assert!(matches!(
            estimate_trimmed_mp4_size(&empty, 2.0, 2.0),
            Err(TrimError::InvalidRange { .. })
        ));
        assert!(matches!(
            estimate_trimmed_mp4_size(&empty, f64::NAN, 1.0),
            Err(TrimError::InvalidRange { .. })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
