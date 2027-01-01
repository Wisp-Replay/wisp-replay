//! Pure-Rust fast-start ISO BMFF / MP4 muxer (`ftyp` + `moov` + `mdat`).
//!
//! Supports both video-only H.264 clips and dual-track H.264 + AAC-LC A/V clips,
//! operating directly on pre-encoded packet slices with zero re-encoding.

mod streaming;
mod trim;

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use replay_core::{
    AudioCodecConfig, Av1CodecConfig, AvcCodecConfig, EncodedAudioPacket, EncodedVideoPacket,
    GopClipSnapshot, HNS_PER_SECOND, HevcCodecConfig, VideoCodecConfig, annex_b_to_avcc_len,
    annex_b_to_hvcc_len, parse_av1_seq_profile_level, write_annex_b_as_avcc, write_annex_b_as_hvcc,
};
use thiserror::Error;

pub use streaming::{
    RECORDING_INDEX_SUFFIX, RECORDING_PART_SUFFIX, StreamingAudioTrackConfig,
    StreamingFinalizeOutcome, StreamingMp4Writer, recover_interrupted_recording,
    scan_and_recover_interrupted_recordings,
};
pub use trim::{
    Mp4AudioTrackInfo, Mp4AudioTrackStream, Mp4ProbeInfo, TrimError, TrimSummary,
    TrimmedSizeEstimate, estimate_trimmed_mp4_size, extract_all_mp4_audio_tracks,
    extract_mp4_audio_tracks, open_mp4_audio_track_streams, paths_refer_to_same_file,
    probe_mp4_audio_tracks, probe_mp4_duration_secs, probe_mp4_info, remux_mp4_with_audio,
    rewrite_mp4_with_new_audio_tracks, trim_mp4_lossless,
};

/// MPEG/H.264 standard 90 kHz video & movie timescale.
pub const VIDEO_TIMESCALE: u32 = 90_000;
/// Standard AAC-LC frame size in PCM samples (1024 samples per frame).
pub const AAC_LC_SAMPLES_PER_FRAME: u32 = 1024;

#[derive(Debug, Error)]
pub enum MuxError {
    #[error("cannot mux MP4 with zero video packets")]
    EmptyStream,
    #[error("invalid AVC codec config: SPS must be at least 4 bytes and PPS non-empty")]
    InvalidAvcConfig,
    #[error("invalid HEVC codec config: VPS, SPS, and PPS must all be non-empty")]
    InvalidHevcConfig,
    #[error("invalid AV1 codec config: Sequence Header OBU must be non-empty")]
    InvalidAv1Config,
    #[error("invalid AAC codec config: sample_rate/channels/AudioSpecificConfig required")]
    InvalidAudioConfig,
    #[error("no video sample payloads remained after Annex-B to AVCC conversion")]
    NoVideoSamples,
    #[error("I/O error writing MP4: {0}")]
    Io(#[from] io::Error),
}

/// Named audio track input for multi-track MP4 muxing (e.g. `"SystemSound"` + `"Microphone"`).
pub struct NamedAudioTrackInput<'a> {
    pub label: &'a str,
    pub config: &'a AudioCodecConfig,
    pub packets: &'a [EncodedAudioPacket],
}

/// Summary returned after flushing an MP4 clip to disk.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MuxSummary {
    pub bytes_written: u64,
    pub video_samples: usize,
    pub audio_samples: usize,
    pub keyframes: usize,
    pub duration_ticks: u64,
}

impl MuxSummary {
    #[must_use]
    pub fn duration_secs(self) -> f64 {
        self.duration_ticks as f64 / f64::from(VIDEO_TIMESCALE)
    }
}

/// Write a fast-start (`ftyp` -> `moov` -> `mdat`) video-only H.264 MP4 file to `path`.
pub fn write_h264_mp4_file(
    path: &Path,
    config: &AvcCodecConfig,
    packets: &[EncodedVideoPacket],
) -> Result<MuxSummary, MuxError> {
    write_av_mp4_tracks_file(path, config, packets, &[])
}

/// Write a fast-start H.264 + 0..N independent AAC-LC audio tracks MP4 file to `path`.
pub fn write_av_mp4_tracks_file(
    path: &Path,
    video_config: &AvcCodecConfig,
    video_packets: &[EncodedVideoPacket],
    audio_tracks: &[NamedAudioTrackInput<'_>],
) -> Result<MuxSummary, MuxError> {
    write_video_av_mp4_tracks_file(
        path,
        &VideoCodecConfig::Avc(video_config.clone()),
        video_packets,
        audio_tracks,
    )
}

pub(crate) fn open_mp4_buf_writer(path: &Path) -> io::Result<BufWriter<File>> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(path)?;
    Ok(BufWriter::with_capacity(256 * 1024, file))
}

/// Stream a fast-start multi-codec (`H.264`, `HEVC`, or `AV1`) + 0..N AAC-LC audio tracks MP4 file
/// directly from a [`GopClipSnapshot`] in O(1) extra RAM (without calling `.materialize()` or
/// buffering all AVCC/HVCC video samples in memory).
pub fn write_gop_snapshot_av_mp4_tracks_file(
    path: &Path,
    video_config: &VideoCodecConfig,
    snapshot: &GopClipSnapshot,
    audio_tracks: &[NamedAudioTrackInput<'_>],
) -> Result<MuxSummary, MuxError> {
    if snapshot.is_empty() {
        return Err(MuxError::EmptyStream);
    }
    validate_video_config(video_config)?;

    // Pass 1: measure converted sample byte lengths and timestamps without copying payload bytes.
    struct RawPacketMeta {
        pts_hns: i64,
        duration_hns: i64,
        is_keyframe: bool,
        byte_len: u32,
    }
    let mut raw_meta: Vec<RawPacketMeta> = Vec::with_capacity(snapshot.estimated_packets());
    snapshot.try_for_each_packet::<MuxError>(|meta, payload| {
        let len = encoded_video_sample_len(video_config, payload);
        let byte_len = u32::try_from(len).map_err(|_| {
            MuxError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "video sample exceeds 4 GiB MP4 stsz limit",
            ))
        })?;
        raw_meta.push(RawPacketMeta {
            pts_hns: meta.pts_hns.as_hns(),
            duration_hns: meta.duration_hns,
            is_keyframe: meta.is_keyframe,
            byte_len,
        });
        Ok(())
    })?;

    if raw_meta.is_empty() {
        return Err(MuxError::EmptyStream);
    }

    let nominal_v_delta = (VIDEO_TIMESCALE / video_config.fps().max(1)).max(1);
    let mut v_samples: Vec<VideoSampleMeta> = Vec::with_capacity(raw_meta.len());
    for (idx, pkt) in raw_meta.iter().enumerate() {
        if pkt.byte_len == 0 {
            continue;
        }
        let delta_ticks = if let Some(next) = raw_meta.get(idx + 1) {
            let delta_hns = next.pts_hns.saturating_sub(pkt.pts_hns);
            hns_to_ticks(delta_hns, VIDEO_TIMESCALE).unwrap_or(nominal_v_delta)
        } else if pkt.duration_hns > 0 {
            hns_to_ticks(pkt.duration_hns, VIDEO_TIMESCALE).unwrap_or(nominal_v_delta)
        } else {
            nominal_v_delta
        };
        v_samples.push(VideoSampleMeta {
            byte_len: pkt.byte_len,
            delta_ticks,
            is_keyframe: pkt.is_keyframe,
        });
    }
    if v_samples.is_empty() {
        return Err(MuxError::NoVideoSamples);
    }

    let (audio_meta, included_audio) = build_named_audio_track_metas(audio_tracks)?;

    let mut writer = open_mp4_buf_writer(path)?;
    let desc = VideoTrackDescription::Codec(video_config.clone());
    let summary = write_streaming_av_mp4_with_delay::<_, MuxError, _>(
        &mut writer,
        &desc,
        &v_samples,
        &audio_meta,
        0,
        |w| {
            snapshot.try_for_each_packet::<MuxError>(|_meta, payload| {
                write_encoded_video_sample(w, video_config, payload)?;
                Ok(())
            })?;
            for &track_idx in &included_audio {
                for pkt in audio_tracks[track_idx].packets {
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

fn prepare_video_samples(
    video_config: &VideoCodecConfig,
    video_packets: &[EncodedVideoPacket],
) -> Result<(Vec<VideoSampleMeta>, Option<i64>), MuxError> {
    if video_packets.is_empty() {
        return Err(MuxError::EmptyStream);
    }
    validate_video_config(video_config)?;

    let nominal_v_delta = (VIDEO_TIMESCALE / video_config.fps().max(1)).max(1);
    let mut v_samples: Vec<VideoSampleMeta> = Vec::with_capacity(video_packets.len());
    let mut first_valid_pts_hns: Option<i64> = None;
    for (idx, pkt) in video_packets.iter().enumerate() {
        let sample_len = encoded_video_sample_len(video_config, &pkt.data);
        if sample_len == 0 {
            continue;
        }
        let byte_len = u32::try_from(sample_len).map_err(|_| {
            MuxError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "video sample exceeds 4 GiB MP4 stsz limit",
            ))
        })?;
        if first_valid_pts_hns.is_none() {
            first_valid_pts_hns = Some(pkt.pts_hns.as_hns());
        }
        let delta_ticks = if let Some(next) = video_packets.get(idx + 1) {
            let delta_hns = next.pts_hns.as_hns().saturating_sub(pkt.pts_hns.as_hns());
            hns_to_ticks(delta_hns, VIDEO_TIMESCALE).unwrap_or(nominal_v_delta)
        } else if pkt.duration_hns > 0 {
            hns_to_ticks(pkt.duration_hns, VIDEO_TIMESCALE).unwrap_or(nominal_v_delta)
        } else {
            nominal_v_delta
        };
        v_samples.push(VideoSampleMeta {
            byte_len,
            delta_ticks,
            is_keyframe: pkt.is_keyframe,
        });
    }
    if v_samples.is_empty() {
        return Err(MuxError::NoVideoSamples);
    }
    Ok((v_samples, first_valid_pts_hns))
}

/// Write a fast-start multi-codec (`H.264`, `HEVC`, or `AV1`) + 0..N AAC-LC audio tracks MP4 file.
pub fn write_video_av_mp4_tracks_file(
    path: &Path,
    video_config: &VideoCodecConfig,
    video_packets: &[EncodedVideoPacket],
    audio_tracks: &[NamedAudioTrackInput<'_>],
) -> Result<MuxSummary, MuxError> {
    let mut writer = open_mp4_buf_writer(path)?;
    let summary =
        write_video_av_mp4_tracks(&mut writer, video_config, video_packets, audio_tracks)?;
    writer.flush()?;
    Ok(summary)
}

/// Write a fast-start multi-codec (`H.264`, `HEVC`, or `AV1`) MP4 file using pre-extracted
/// lossless [`PreparedAudioTrack`] streams (e.g. preserving original AAC tracks during burned-in
/// COPE + Aim Trail video export).
pub fn write_encoded_video_with_prepared_audio_mp4_file(
    path: &Path,
    video_config: &VideoCodecConfig,
    video_packets: &[EncodedVideoPacket],
    prepared_audio: &[PreparedAudioTrack],
) -> Result<MuxSummary, MuxError> {
    let (v_samples, first_valid_pts_hns) = prepare_video_samples(video_config, video_packets)?;

    // Preserve any meaningful non-zero initial video presentation offset (>= 5 ms, < 60 s)
    // via a standard ISO BMFF `edts`/`elst` empty edit so VFR start gaps never play video early
    // relative to audio anchored at t = 0.
    let video_initial_delay_ticks = match first_valid_pts_hns {
        Some(hns) if (50_000..=60 * HNS_PER_SECOND).contains(&hns) => {
            u64::from(hns_to_ticks(hns, VIDEO_TIMESCALE).unwrap_or(0))
        }
        _ => 0,
    };

    let audio_meta: Vec<StreamingAudioTrackMeta> = prepared_audio
        .iter()
        .map(StreamingAudioTrackMeta::from_prepared)
        .collect::<Result<_, _>>()?;

    let mut writer = open_mp4_buf_writer(path)?;
    let desc = VideoTrackDescription::Codec(video_config.clone());
    let summary = write_streaming_av_mp4_with_delay::<_, MuxError, _>(
        &mut writer,
        &desc,
        &v_samples,
        &audio_meta,
        video_initial_delay_ticks,
        |w| {
            for pkt in video_packets {
                write_encoded_video_sample(w, video_config, &pkt.data)?;
            }
            for a in prepared_audio {
                if !a.payload.is_empty() {
                    w.write_all(&a.payload)?;
                }
            }
            Ok(())
        },
    )?;
    writer.flush()?;
    Ok(summary)
}

/// Write a fast-start multi-codec (`H.264`, `HEVC`, or `AV1`) + 0..N AAC-LC tracks MP4 stream.
pub fn write_video_av_mp4_tracks<W: Write>(
    writer: &mut W,
    video_config: &VideoCodecConfig,
    video_packets: &[EncodedVideoPacket],
    audio_tracks: &[NamedAudioTrackInput<'_>],
) -> Result<MuxSummary, MuxError> {
    let (v_samples, _) = prepare_video_samples(video_config, video_packets)?;

    let (audio_meta, included_audio) = build_named_audio_track_metas(audio_tracks)?;

    let desc = VideoTrackDescription::Codec(video_config.clone());
    write_streaming_av_mp4_with_delay::<_, MuxError, _>(
        writer,
        &desc,
        &v_samples,
        &audio_meta,
        0,
        |w| {
            for pkt in video_packets {
                write_encoded_video_sample(w, video_config, &pkt.data)?;
            }
            for &track_idx in &included_audio {
                for pkt in audio_tracks[track_idx].packets {
                    if !pkt.data.is_empty() {
                        w.write_all(&pkt.data)?;
                    }
                }
            }
            Ok(())
        },
    )
}

pub(crate) fn encoded_video_sample_len(video_config: &VideoCodecConfig, raw: &[u8]) -> usize {
    match video_config {
        VideoCodecConfig::Avc(_) => annex_b_to_avcc_len(raw),
        VideoCodecConfig::Hevc(_) => annex_b_to_hvcc_len(raw),
        VideoCodecConfig::Av1(_) => raw.len(),
    }
}

pub(crate) fn write_encoded_video_sample<W: Write>(
    writer: &mut W,
    video_config: &VideoCodecConfig,
    raw: &[u8],
) -> io::Result<()> {
    match video_config {
        VideoCodecConfig::Avc(_) => write_annex_b_as_avcc(raw, writer),
        VideoCodecConfig::Hevc(_) => write_annex_b_as_hvcc(raw, writer),
        VideoCodecConfig::Av1(_) => {
            if !raw.is_empty() {
                writer.write_all(raw)?;
            }
            Ok(())
        }
    }
}

pub(crate) fn build_named_audio_track_metas(
    audio_tracks: &[NamedAudioTrackInput<'_>],
) -> Result<(Vec<StreamingAudioTrackMeta>, Vec<usize>), MuxError> {
    let mut metas: Vec<StreamingAudioTrackMeta> = Vec::with_capacity(audio_tracks.len());
    let mut included: Vec<usize> = Vec::with_capacity(audio_tracks.len());
    for (idx, track) in audio_tracks.iter().enumerate() {
        if track.packets.is_empty() {
            continue;
        }
        if track.config.sample_rate == 0
            || track.config.channels == 0
            || track.config.audio_specific_config.is_empty()
        {
            return Err(MuxError::InvalidAudioConfig);
        }
        let samples: Vec<AudioSampleMeta> = track
            .packets
            .iter()
            .filter(|p| !p.data.is_empty())
            .map(|p| {
                u32::try_from(p.data.len())
                    .map(|byte_len| AudioSampleMeta {
                        byte_len,
                        delta_ticks: AAC_LC_SAMPLES_PER_FRAME,
                    })
                    .map_err(|_| {
                        MuxError::Io(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "audio sample exceeds 4 GiB MP4 stsz limit",
                        ))
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !samples.is_empty() {
            metas.push(StreamingAudioTrackMeta::new(
                track.label.to_string(),
                track.config.clone(),
                samples,
            ));
            included.push(idx);
        }
    }
    Ok((metas, included))
}

pub(crate) fn validate_video_config(cfg: &VideoCodecConfig) -> Result<(), MuxError> {
    match cfg {
        VideoCodecConfig::Avc(c) => {
            if c.sps.len() < 4 || c.pps.is_empty() {
                return Err(MuxError::InvalidAvcConfig);
            }
        }
        VideoCodecConfig::Hevc(c) => {
            if c.vps.is_empty() || c.sps.is_empty() || c.pps.is_empty() {
                return Err(MuxError::InvalidHevcConfig);
            }
        }
        VideoCodecConfig::Av1(c) => {
            if c.seq_header_obu.is_empty() {
                return Err(MuxError::InvalidAv1Config);
            }
        }
    }
    Ok(())
}

pub(crate) enum VideoTrackDescription {
    Codec(VideoCodecConfig),
    RawSampleEntry {
        fourcc: [u8; 4],
        width: u32,
        height: u32,
        entry_payload: Vec<u8>,
    },
}

impl VideoTrackDescription {
    pub(crate) fn width(&self) -> u32 {
        match self {
            Self::Codec(c) => c.width(),
            Self::RawSampleEntry { width, .. } => *width,
        }
    }

    pub(crate) fn height(&self) -> u32 {
        match self {
            Self::Codec(c) => c.height(),
            Self::RawSampleEntry { height, .. } => *height,
        }
    }

    pub(crate) fn compat_brand(&self) -> [u8; 4] {
        match self {
            Self::Codec(VideoCodecConfig::Avc(_)) => *b"avc1",
            Self::Codec(VideoCodecConfig::Hevc(_)) => *b"hvc1",
            Self::Codec(VideoCodecConfig::Av1(_)) => *b"av01",
            Self::RawSampleEntry { fourcc, .. } => *fourcc,
        }
    }
}

/// Write a fast-start MP4 (`ftyp` + `moov` + `mdat`) using compact sample metadata for `moov`
/// construction and streaming `mdat` payload bytes via `write_mdat_payload` in O(1) extra RAM.
pub(crate) fn write_streaming_av_mp4_with_delay<W, E, F>(
    writer: &mut W,
    video_desc: &VideoTrackDescription,
    v_samples: &[VideoSampleMeta],
    audio_tracks: &[StreamingAudioTrackMeta],
    video_initial_delay_ticks: u64,
    write_mdat_payload: F,
) -> Result<MuxSummary, E>
where
    W: Write,
    E: From<MuxError> + From<io::Error>,
    F: FnOnce(&mut W) -> Result<(), E>,
{
    if v_samples.is_empty() {
        return Err(MuxError::NoVideoSamples.into());
    }
    if let VideoTrackDescription::Codec(c) = video_desc {
        validate_video_config(c)?;
    }

    let v_chunks = build_video_chunks(v_samples);
    let mut cursor = 0_u64;
    let mut v_rel_offsets = Vec::with_capacity(v_chunks.len());
    for c in &v_chunks {
        v_rel_offsets.push(cursor);
        cursor = cursor.checked_add(c.byte_len).ok_or_else(|| {
            MuxError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "MP4 chunk offset overflows 64-bit offsets",
            ))
        })?;
    }
    let mut a_rel_offsets_all: Vec<Vec<u64>> = Vec::with_capacity(audio_tracks.len());
    for a in audio_tracks {
        let mut offs = Vec::with_capacity(a.chunks.len());
        for c in &a.chunks {
            offs.push(cursor);
            cursor = cursor.checked_add(c.byte_len).ok_or_else(|| {
                MuxError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MP4 chunk offset overflows 64-bit offsets",
                ))
            })?;
        }
        a_rel_offsets_all.push(offs);
    }

    write_fast_start_av_mp4_with_rel_offsets(
        writer,
        video_desc,
        v_samples,
        &v_chunks,
        &v_rel_offsets,
        audio_tracks,
        &a_rel_offsets_all,
        cursor,
        video_initial_delay_ticks,
        write_mdat_payload,
    )
}

/// Write a fast-start MP4 (`ftyp` + `moov` + `mdat`) with caller-supplied interleaved chunk
/// layouts (`v_chunks`/`v_rel_offsets` and `audio_tracks[*].chunks`/`a_rel_offsets_all`),
/// allowing single-pass ascending-offset lossless trims without planar reordering.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_interleaved_av_mp4_with_delay<W, E, F>(
    writer: &mut W,
    video_desc: &VideoTrackDescription,
    v_samples: &[VideoSampleMeta],
    v_chunks: &[ChunkRun],
    v_rel_offsets: &[u64],
    audio_tracks: &[StreamingAudioTrackMeta],
    a_rel_offsets_all: &[Vec<u64>],
    total_mdat_payload: u64,
    video_initial_delay_ticks: u64,
    write_mdat_payload: F,
) -> Result<MuxSummary, E>
where
    W: Write,
    E: From<MuxError> + From<io::Error>,
    F: FnOnce(&mut W) -> Result<(), E>,
{
    if v_samples.is_empty() {
        return Err(MuxError::NoVideoSamples.into());
    }
    if let VideoTrackDescription::Codec(c) = video_desc {
        validate_video_config(c)?;
    }
    debug_assert_eq!(v_chunks.len(), v_rel_offsets.len());
    debug_assert_eq!(audio_tracks.len(), a_rel_offsets_all.len());

    write_fast_start_av_mp4_with_rel_offsets(
        writer,
        video_desc,
        v_samples,
        v_chunks,
        v_rel_offsets,
        audio_tracks,
        a_rel_offsets_all,
        total_mdat_payload,
        video_initial_delay_ticks,
        write_mdat_payload,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_fast_start_av_mp4_with_rel_offsets<W, E, F>(
    writer: &mut W,
    video_desc: &VideoTrackDescription,
    v_samples: &[VideoSampleMeta],
    v_chunks: &[ChunkRun],
    v_rel_offsets: &[u64],
    audio_tracks: &[StreamingAudioTrackMeta],
    a_rel_offsets_all: &[Vec<u64>],
    total_mdat_payload: u64,
    video_initial_delay_ticks: u64,
    write_mdat_payload: F,
) -> Result<MuxSummary, E>
where
    W: Write,
    E: From<MuxError> + From<io::Error>,
    F: FnOnce(&mut W) -> Result<(), E>,
{
    let v_duration_ticks: u64 = v_samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
    let keyframes = v_samples.iter().filter(|s| s.is_keyframe).count();

    let mut movie_duration = v_duration_ticks.saturating_add(video_initial_delay_ticks);
    let mut audio_samples = 0_usize;
    let mut total_chunks = v_chunks.len() as u64;
    for a in audio_tracks {
        movie_duration = movie_duration.max(a.duration_movie_ticks);
        audio_samples += a.samples.len();
        total_chunks += a.chunks.len() as u64;
    }

    let ftyp = build_ftyp(video_desc.compat_brand());
    let mdat_header_size: u64 = if total_mdat_payload
        .checked_add(8)
        .is_some_and(|size| size <= u64::from(u32::MAX))
    {
        8
    } else {
        16
    };

    // Pass 1: measure `moov` size using relative offsets as placeholders to decide `stco` vs `co64`.
    let moov_32 = build_moov(
        video_desc,
        v_samples,
        v_chunks,
        v_rel_offsets,
        v_duration_ticks,
        video_initial_delay_ticks,
        audio_tracks,
        a_rel_offsets_all,
        movie_duration,
        false,
    );
    let max_offset_32 = (ftyp.len() as u64)
        .checked_add(moov_32.len() as u64)
        .and_then(|v| v.checked_add(mdat_header_size))
        .and_then(|v| v.checked_add(total_mdat_payload))
        .ok_or_else(|| {
            MuxError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "MP4 file size overflows 64-bit offsets",
            ))
        })?;
    let use_co64 = max_offset_32 > u64::from(u32::MAX);

    let moov_len = if use_co64 {
        (moov_32.len() as u64)
            .checked_add(total_chunks.saturating_mul(4))
            .ok_or_else(|| {
                MuxError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MP4 moov size overflows 64-bit offsets",
                ))
            })?
    } else {
        moov_32.len() as u64
    };

    // Pass 2: shift relative chunk offsets by `mdat_data_start` to get exact absolute offsets.
    let mdat_data_start = (ftyp.len() as u64)
        .checked_add(moov_len)
        .and_then(|v| v.checked_add(mdat_header_size))
        .ok_or_else(|| {
            MuxError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "MP4 mdat offset overflows 64-bit offsets",
            ))
        })?;
    let mut v_offsets = Vec::with_capacity(v_rel_offsets.len());
    for &rel in v_rel_offsets {
        v_offsets.push(mdat_data_start.checked_add(rel).ok_or_else(|| {
            MuxError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "MP4 chunk offset overflows 64-bit offsets",
            ))
        })?);
    }
    let mut a_offsets_all: Vec<Vec<u64>> = Vec::with_capacity(a_rel_offsets_all.len());
    for rels in a_rel_offsets_all {
        let mut offs = Vec::with_capacity(rels.len());
        for &rel in rels {
            offs.push(mdat_data_start.checked_add(rel).ok_or_else(|| {
                MuxError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MP4 chunk offset overflows 64-bit offsets",
                ))
            })?);
        }
        a_offsets_all.push(offs);
    }

    let moov = build_moov(
        video_desc,
        v_samples,
        v_chunks,
        &v_offsets,
        v_duration_ticks,
        video_initial_delay_ticks,
        audio_tracks,
        &a_offsets_all,
        movie_duration,
        use_co64,
    );
    debug_assert_eq!(moov.len() as u64, moov_len);

    writer.write_all(&ftyp)?;
    writer.write_all(&moov)?;

    if mdat_header_size == 8 {
        let mdat_size = (8 + total_mdat_payload) as u32;
        writer.write_all(&mdat_size.to_be_bytes())?;
        writer.write_all(b"mdat")?;
    } else {
        writer.write_all(&1_u32.to_be_bytes())?;
        writer.write_all(b"mdat")?;
        writer.write_all(&(16 + total_mdat_payload).to_be_bytes())?;
    }

    write_mdat_payload(writer)?;

    Ok(MuxSummary {
        bytes_written: mdat_data_start
            .checked_add(total_mdat_payload)
            .ok_or_else(|| {
                MuxError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MP4 output size overflows 64-bit offsets",
                ))
            })?,
        video_samples: v_samples.len(),
        audio_samples,
        keyframes,
        duration_ticks: movie_duration,
    })
}

/// Compact per-video-sample metadata for `moov` construction (12 bytes/frame, zero payload RAM).
#[derive(Clone, Copy, Debug)]
pub(crate) struct VideoSampleMeta {
    pub byte_len: u32,
    pub delta_ticks: u32,
    pub is_keyframe: bool,
}

/// Compact per-audio-sample metadata for `moov` construction (8 bytes/sample, zero payload RAM).
#[derive(Clone, Copy, Debug)]
pub(crate) struct AudioSampleMeta {
    pub byte_len: u32,
    pub delta_ticks: u32,
}

pub(crate) struct StreamingAudioTrackMeta {
    pub(crate) label: String,
    pub(crate) config: AudioCodecConfig,
    pub(crate) samples: Vec<AudioSampleMeta>,
    pub(crate) chunks: Vec<ChunkRun>,
    pub(crate) duration_ticks: u64,
    pub(crate) duration_movie_ticks: u64,
    pub(crate) payload_bytes: u64,
}

impl StreamingAudioTrackMeta {
    pub(crate) fn new(
        label: String,
        config: AudioCodecConfig,
        samples: Vec<AudioSampleMeta>,
    ) -> Self {
        let chunks = build_audio_chunks_meta(&samples);
        Self::new_with_chunks(label, config, samples, chunks)
    }

    pub(crate) fn new_with_chunks(
        label: String,
        config: AudioCodecConfig,
        samples: Vec<AudioSampleMeta>,
        chunks: Vec<ChunkRun>,
    ) -> Self {
        let duration_ticks: u64 = samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
        let duration_movie_ticks = ((u128::from(duration_ticks) * u128::from(VIDEO_TIMESCALE))
            / u128::from(config.sample_rate.max(1))) as u64;
        let payload_bytes: u64 = samples.iter().map(|s| u64::from(s.byte_len)).sum();
        Self {
            label,
            config,
            samples,
            chunks,
            duration_ticks,
            duration_movie_ticks,
            payload_bytes,
        }
    }

    pub(crate) fn from_prepared(track: &PreparedAudioTrack) -> Result<Self, MuxError> {
        let samples = track
            .samples
            .iter()
            .map(|s| AudioSampleMeta {
                byte_len: s.byte_len,
                delta_ticks: s.delta_ticks,
            })
            .collect();
        Ok(Self {
            label: track.label.clone(),
            config: track.config.clone(),
            samples,
            chunks: track.chunks.clone(),
            duration_ticks: track.duration_ticks,
            duration_movie_ticks: track.duration_movie_ticks,
            payload_bytes: track.payload_bytes,
        })
    }

    #[must_use]
    fn measured_bitrate_bps(&self) -> u32 {
        let cap = self.config.bitrate_bps.max(16_000);
        if self.duration_ticks == 0 || self.config.sample_rate == 0 {
            return cap;
        }
        let bps = (u128::from(self.payload_bytes) * 8 * u128::from(self.config.sample_rate))
            / u128::from(self.duration_ticks);
        bps.clamp(1_000, u128::from(cap)) as u32
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PreparedAudioSampleMeta {
    pub offset: usize,
    pub byte_len: u32,
    pub delta_ticks: u32,
}

pub struct PreparedAudioTrack {
    pub(crate) label: String,
    pub(crate) config: AudioCodecConfig,
    pub(crate) payload: Vec<u8>,
    pub(crate) samples: Vec<PreparedAudioSampleMeta>,
    pub(crate) chunks: Vec<ChunkRun>,
    pub(crate) duration_ticks: u64,
    pub(crate) duration_movie_ticks: u64,
    pub(crate) payload_bytes: u64,
}

impl PreparedAudioTrack {
    pub(crate) fn new(
        label: String,
        config: AudioCodecConfig,
        payload: Vec<u8>,
        samples: Vec<PreparedAudioSampleMeta>,
    ) -> Self {
        let chunks = build_audio_chunks(&samples);
        let duration_ticks: u64 = samples.iter().map(|s| u64::from(s.delta_ticks)).sum();
        let duration_movie_ticks =
            (duration_ticks * u64::from(VIDEO_TIMESCALE)) / u64::from(config.sample_rate.max(1));
        let payload_bytes = payload.len() as u64;
        Self {
            label,
            config,
            payload,
            samples,
            chunks,
            duration_ticks,
            duration_movie_ticks,
            payload_bytes,
        }
    }

    fn from_raw_slices<'a>(
        label: impl Into<String>,
        config: AudioCodecConfig,
        slices: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<Self, MuxError> {
        if config.sample_rate == 0
            || config.channels == 0
            || config.audio_specific_config.is_empty()
        {
            return Err(MuxError::InvalidAudioConfig);
        }
        let mut payload = Vec::new();
        let mut samples = Vec::new();
        for slice in slices {
            if slice.is_empty() {
                continue;
            }
            let byte_len = u32::try_from(slice.len()).map_err(|_| {
                MuxError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "audio sample exceeds 4 GiB MP4 stsz limit",
                ))
            })?;
            let offset = payload.len();
            payload.extend_from_slice(slice);
            samples.push(PreparedAudioSampleMeta {
                offset,
                byte_len,
                delta_ticks: AAC_LC_SAMPLES_PER_FRAME,
            });
        }
        Ok(Self::new(label.into(), config, payload, samples))
    }

    /// Construct a [`PreparedAudioTrack`] from raw AAC-LC access units (1024 PCM samples per frame).
    ///
    /// Public seam shared by Discord share audio downmixing and Phase 3 (`MIX 7T`) post-save remixing.
    pub fn from_aac_frames(
        label: impl Into<String>,
        config: AudioCodecConfig,
        frames: Vec<Vec<u8>>,
    ) -> Result<Self, MuxError> {
        Self::from_raw_slices(label, config, frames.iter().map(Vec::as_slice))
    }

    /// Construct a [`PreparedAudioTrack`] from encoded AAC packets produced by `NativeAacEncoder`
    /// or `MfAacEncoder`.
    pub fn from_encoded_packets(
        label: impl Into<String>,
        config: AudioCodecConfig,
        packets: &[EncodedAudioPacket],
    ) -> Result<Self, MuxError> {
        Self::from_raw_slices(label, config, packets.iter().map(|p| p.data.as_ref()))
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }

    #[must_use]
    pub const fn config(&self) -> &AudioCodecConfig {
        &self.config
    }

    #[must_use]
    pub const fn payload_bytes(&self) -> u64 {
        self.payload_bytes
    }

    #[must_use]
    pub fn sample_count(&self) -> usize {
        self.samples.len()
    }

    #[must_use]
    pub fn duration_secs(&self) -> f64 {
        self.duration_ticks as f64 / f64::from(self.config.sample_rate.max(1))
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn sample_bytes(&self) -> impl Iterator<Item = &[u8]> {
        self.samples
            .iter()
            .map(|s| &self.payload[s.offset..s.offset + s.byte_len as usize])
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ChunkRun {
    pub(crate) sample_count: u32,
    pub(crate) byte_len: u64,
}

fn build_video_chunks(samples: &[VideoSampleMeta]) -> Vec<ChunkRun> {
    let mut chunks = Vec::new();
    let mut cur_count = 0_u32;
    let mut cur_bytes = 0_u64;
    for (idx, sample) in samples.iter().enumerate() {
        if idx > 0 && sample.is_keyframe && cur_count > 0 {
            chunks.push(ChunkRun {
                sample_count: cur_count,
                byte_len: cur_bytes,
            });
            cur_count = 0;
            cur_bytes = 0;
        }
        cur_count += 1;
        cur_bytes += u64::from(sample.byte_len);
    }
    if cur_count > 0 {
        chunks.push(ChunkRun {
            sample_count: cur_count,
            byte_len: cur_bytes,
        });
    }
    chunks
}

fn build_audio_chunks(samples: &[PreparedAudioSampleMeta]) -> Vec<ChunkRun> {
    // Group ~1 second of AAC frames (~47 frames @ 48 kHz) per chunk.
    const FRAMES_PER_CHUNK: usize = 47;
    samples
        .chunks(FRAMES_PER_CHUNK)
        .map(|slice| ChunkRun {
            sample_count: slice.len() as u32,
            byte_len: slice.iter().map(|s| u64::from(s.byte_len)).sum(),
        })
        .collect()
}

fn build_audio_chunks_meta(samples: &[AudioSampleMeta]) -> Vec<ChunkRun> {
    // Group ~1 second of AAC frames (~47 frames @ 48 kHz) per chunk.
    const FRAMES_PER_CHUNK: usize = 47;
    samples
        .chunks(FRAMES_PER_CHUNK)
        .map(|slice| ChunkRun {
            sample_count: slice.len() as u32,
            byte_len: slice.iter().map(|s| u64::from(s.byte_len)).sum(),
        })
        .collect()
}

pub(crate) fn hns_to_ticks(hns: i64, timescale: u32) -> Option<u32> {
    if hns <= 0 {
        return None;
    }
    let ticks = ((hns as u128) * u128::from(timescale) + (HNS_PER_SECOND as u128 / 2))
        / (HNS_PER_SECOND as u128);
    u32::try_from(ticks.max(1)).ok()
}

pub(crate) fn wrap_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let size = (8 + payload.len()) as u32;
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.extend_from_slice(payload);
    out
}

pub(crate) fn wrap_full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let size = (12 + payload.len()) as u32;
    let mut out = Vec::with_capacity(12 + payload.len());
    out.extend_from_slice(&size.to_be_bytes());
    out.extend_from_slice(fourcc);
    out.push(version);
    out.extend_from_slice(&flags.to_be_bytes()[1..4]);
    out.extend_from_slice(payload);
    out
}

pub(crate) fn build_ftyp(compat_brand: [u8; 4]) -> Vec<u8> {
    let mut p = Vec::with_capacity(24);
    p.extend_from_slice(b"isom");
    p.extend_from_slice(&0x0000_0200_u32.to_be_bytes());
    p.extend_from_slice(b"isom");
    p.extend_from_slice(b"iso2");
    p.extend_from_slice(&compat_brand);
    p.extend_from_slice(b"mp41");
    wrap_box(b"ftyp", &p)
}

#[allow(clippy::too_many_arguments)]
fn build_moov(
    video_desc: &VideoTrackDescription,
    v_samples: &[VideoSampleMeta],
    v_chunks: &[ChunkRun],
    v_offsets: &[u64],
    v_duration: u64,
    v_initial_delay_ticks: u64,
    audio_tracks: &[StreamingAudioTrackMeta],
    a_offsets_all: &[Vec<u64>],
    movie_duration: u64,
    use_co64: bool,
) -> Vec<u8> {
    let next_track_id = 2 + audio_tracks.len() as u32;
    let mut p = Vec::new();
    p.extend_from_slice(&build_mvhd(movie_duration, next_track_id));
    p.extend_from_slice(&build_video_trak(
        video_desc,
        v_samples,
        v_chunks,
        v_offsets,
        v_duration,
        v_initial_delay_ticks,
        use_co64,
    ));
    let multi_audio = audio_tracks.len() > 1;
    let primary_audio_bps = audio_tracks
        .first()
        .map_or(192_000_u32, |a| a.config.bitrate_bps.max(16_000));
    let secondary_audio_bps_cap = primary_audio_bps.saturating_sub(8_000).max(1_000);
    for (idx, a) in audio_tracks.iter().enumerate() {
        let track_id = 2 + idx as u32;
        // Standard ISO/IEC 14496-12 multi-track audio player hygiene (`P3-02`):
        // - Place all audio tracks into `alternate_group = 1`, enabling only Track 0 (`MasterMix`)
        //   by default (`flags = 0x03`) while keeping tracks 1..N `in_movie` only (`flags = 0x02`)
        //   so VLC/Chrome/Discord/QuickTime never double-mix overlapping stems.
        // - Also ensure Track 0 carries a strictly higher `esds` `avgBitrate`/`maxBitrate` than
        //   tracks 1..N (which report their measured bitrate capped 8 kbps below Track 0), because
        //   Windows Media Foundation (`mfmp4srcsnk.dll` — Windows Media Player / Movies & TV)
        //   ignores `tkhd` enable bits, reverses `trak` order, and selects the audio track with
        //   the highest `esds` bitrate (breaking ties toward the last track, `Microphone`).
        let (tkhd_flags, alternate_group, esds_bitrate_bps) = if multi_audio {
            if idx == 0 {
                (0x0000_0003, 1_u16, primary_audio_bps)
            } else {
                (
                    0x0000_0002,
                    1_u16,
                    a.measured_bitrate_bps().min(secondary_audio_bps_cap),
                )
            }
        } else {
            (0x0000_0003, 0_u16, a.config.bitrate_bps)
        };
        p.extend_from_slice(&build_audio_trak(
            track_id,
            a,
            &a_offsets_all[idx],
            use_co64,
            tkhd_flags,
            alternate_group,
            esds_bitrate_bps,
        ));
    }
    wrap_box(b"moov", &p)
}

fn write_identity_matrix(buf: &mut Vec<u8>) {
    for v in [
        0x0001_0000_u32,
        0,
        0,
        0,
        0x0001_0000_u32,
        0,
        0,
        0,
        0x4000_0000_u32,
    ] {
        buf.extend_from_slice(&v.to_be_bytes());
    }
}

pub(crate) fn build_mvhd(duration: u64, next_track_id: u32) -> Vec<u8> {
    if let Ok(dur_u32) = u32::try_from(duration) {
        let mut p = Vec::with_capacity(96);
        p.extend_from_slice(&0_u32.to_be_bytes());
        p.extend_from_slice(&0_u32.to_be_bytes());
        p.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
        p.extend_from_slice(&dur_u32.to_be_bytes());
        p.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        p.extend_from_slice(&0x0100_u16.to_be_bytes());
        p.extend_from_slice(&[0_u8; 10]);
        write_identity_matrix(&mut p);
        p.extend_from_slice(&[0_u8; 24]);
        p.extend_from_slice(&next_track_id.to_be_bytes());
        wrap_full_box(b"mvhd", 0, 0, &p)
    } else {
        let mut p = Vec::with_capacity(108);
        p.extend_from_slice(&0_u64.to_be_bytes());
        p.extend_from_slice(&0_u64.to_be_bytes());
        p.extend_from_slice(&VIDEO_TIMESCALE.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
        p.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        p.extend_from_slice(&0x0100_u16.to_be_bytes());
        p.extend_from_slice(&[0_u8; 10]);
        write_identity_matrix(&mut p);
        p.extend_from_slice(&[0_u8; 24]);
        p.extend_from_slice(&next_track_id.to_be_bytes());
        wrap_full_box(b"mvhd", 1, 0, &p)
    }
}

pub(crate) fn build_tkhd(
    track_id: u32,
    duration: u64,
    volume: u16,
    width: u32,
    height: u32,
    flags: u32,
    alternate_group: u16,
) -> Vec<u8> {
    if let Ok(dur_u32) = u32::try_from(duration) {
        let mut p = Vec::with_capacity(80);
        p.extend_from_slice(&0_u32.to_be_bytes());
        p.extend_from_slice(&0_u32.to_be_bytes());
        p.extend_from_slice(&track_id.to_be_bytes());
        p.extend_from_slice(&0_u32.to_be_bytes());
        p.extend_from_slice(&dur_u32.to_be_bytes());
        p.extend_from_slice(&[0_u8; 8]);
        p.extend_from_slice(&0_u16.to_be_bytes());
        p.extend_from_slice(&alternate_group.to_be_bytes());
        p.extend_from_slice(&volume.to_be_bytes());
        p.extend_from_slice(&0_u16.to_be_bytes());
        write_identity_matrix(&mut p);
        p.extend_from_slice(&(width << 16).to_be_bytes());
        p.extend_from_slice(&(height << 16).to_be_bytes());
        wrap_full_box(b"tkhd", 0, flags, &p)
    } else {
        let mut p = Vec::with_capacity(92);
        p.extend_from_slice(&0_u64.to_be_bytes());
        p.extend_from_slice(&0_u64.to_be_bytes());
        p.extend_from_slice(&track_id.to_be_bytes());
        p.extend_from_slice(&0_u32.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
        p.extend_from_slice(&[0_u8; 8]);
        p.extend_from_slice(&0_u16.to_be_bytes());
        p.extend_from_slice(&alternate_group.to_be_bytes());
        p.extend_from_slice(&volume.to_be_bytes());
        p.extend_from_slice(&0_u16.to_be_bytes());
        write_identity_matrix(&mut p);
        p.extend_from_slice(&(width << 16).to_be_bytes());
        p.extend_from_slice(&(height << 16).to_be_bytes());
        wrap_full_box(b"tkhd", 1, flags, &p)
    }
}

pub(crate) fn build_mdhd(timescale: u32, duration: u64) -> Vec<u8> {
    if let Ok(dur_u32) = u32::try_from(duration) {
        let mut p = Vec::with_capacity(20);
        p.extend_from_slice(&0_u32.to_be_bytes());
        p.extend_from_slice(&0_u32.to_be_bytes());
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&dur_u32.to_be_bytes());
        p.extend_from_slice(&0x55C4_u16.to_be_bytes()); // "und"
        p.extend_from_slice(&0_u16.to_be_bytes());
        wrap_full_box(b"mdhd", 0, 0, &p)
    } else {
        let mut p = Vec::with_capacity(32);
        p.extend_from_slice(&0_u64.to_be_bytes());
        p.extend_from_slice(&0_u64.to_be_bytes());
        p.extend_from_slice(&timescale.to_be_bytes());
        p.extend_from_slice(&duration.to_be_bytes());
        p.extend_from_slice(&0x55C4_u16.to_be_bytes()); // "und"
        p.extend_from_slice(&0_u16.to_be_bytes());
        wrap_full_box(b"mdhd", 1, 0, &p)
    }
}

pub(crate) fn build_hdlr(handler_type: &[u8; 4], name: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(20 + name.len());
    p.extend_from_slice(&0_u32.to_be_bytes());
    p.extend_from_slice(handler_type);
    p.extend_from_slice(&[0_u8; 12]);
    p.extend_from_slice(name);
    wrap_full_box(b"hdlr", 0, 0, &p)
}

pub(crate) fn build_dinf() -> Vec<u8> {
    let url = wrap_full_box(b"url ", 0, 1, &[]);
    let mut dref_p = Vec::with_capacity(4 + url.len());
    dref_p.extend_from_slice(&1_u32.to_be_bytes());
    dref_p.extend_from_slice(&url);
    let dref = wrap_full_box(b"dref", 0, 0, &dref_p);
    wrap_box(b"dinf", &dref)
}

fn build_edts_delay(delay_ticks: u64, media_duration_ticks: u64) -> Vec<u8> {
    let elst = if let (Ok(d0), Ok(d1)) = (
        u32::try_from(delay_ticks),
        u32::try_from(media_duration_ticks),
    ) {
        let mut p = Vec::with_capacity(4 + 2 * 12);
        p.extend_from_slice(&2_u32.to_be_bytes());
        // Entry 1: empty edit delaying first video sample presentation by `delay_ticks`.
        p.extend_from_slice(&d0.to_be_bytes());
        p.extend_from_slice(&(-1_i32).to_be_bytes());
        p.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        // Entry 2: normal 1.0x media playback from media_time = 0.
        p.extend_from_slice(&d1.to_be_bytes());
        p.extend_from_slice(&0_i32.to_be_bytes());
        p.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        wrap_full_box(b"elst", 0, 0, &p)
    } else {
        let mut p = Vec::with_capacity(4 + 2 * 20);
        p.extend_from_slice(&2_u32.to_be_bytes());
        p.extend_from_slice(&delay_ticks.to_be_bytes());
        p.extend_from_slice(&(-1_i64).to_be_bytes());
        p.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        p.extend_from_slice(&media_duration_ticks.to_be_bytes());
        p.extend_from_slice(&0_i64.to_be_bytes());
        p.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        wrap_full_box(b"elst", 1, 0, &p)
    };
    wrap_box(b"edts", &elst)
}

pub(crate) struct VideoTrakSpec<'a> {
    pub video_desc: &'a VideoTrackDescription,
    pub keyframe_indices: &'a [u32],
    pub chunks: &'a [ChunkRun],
    pub chunk_offsets: &'a [u64],
    pub duration: u64,
    pub initial_delay_ticks: u64,
    pub use_co64: bool,
}

pub(crate) fn build_video_trak_from_tables(
    spec: &VideoTrakSpec<'_>,
    sample_deltas: impl Iterator<Item = u32>,
    sample_sizes: impl ExactSizeIterator<Item = u32>,
) -> Vec<u8> {
    let mut stbl_p = Vec::new();
    stbl_p.extend_from_slice(&build_video_stsd(spec.video_desc));
    stbl_p.extend_from_slice(&build_stts(sample_deltas));
    if !spec.keyframe_indices.is_empty() {
        stbl_p.extend_from_slice(&build_stss_indices(spec.keyframe_indices));
    }
    stbl_p.extend_from_slice(&build_stsc(spec.chunks));
    stbl_p.extend_from_slice(&build_stsz(sample_sizes));
    stbl_p.extend_from_slice(&build_chunk_offsets(spec.chunk_offsets, spec.use_co64));
    let stbl = wrap_box(b"stbl", &stbl_p);

    let mut minf_p = Vec::new();
    minf_p.extend_from_slice(&wrap_full_box(b"vmhd", 0, 1, &[0_u8; 8]));
    minf_p.extend_from_slice(&build_dinf());
    minf_p.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_p);

    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&build_mdhd(VIDEO_TIMESCALE, spec.duration));
    mdia_p.extend_from_slice(&build_hdlr(b"vide", b"VideoHandler\0"));
    mdia_p.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_p);

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&build_tkhd(
        1,
        spec.duration.saturating_add(spec.initial_delay_ticks),
        0,
        spec.video_desc.width(),
        spec.video_desc.height(),
        0x0000_0003,
        0,
    ));
    if spec.initial_delay_ticks > 0 {
        trak_p.extend_from_slice(&build_edts_delay(spec.initial_delay_ticks, spec.duration));
    }
    trak_p.extend_from_slice(&mdia);
    wrap_box(b"trak", &trak_p)
}

fn build_video_trak(
    video_desc: &VideoTrackDescription,
    samples: &[VideoSampleMeta],
    chunks: &[ChunkRun],
    chunk_offsets: &[u64],
    duration: u64,
    initial_delay_ticks: u64,
    use_co64: bool,
) -> Vec<u8> {
    let keyframe_indices: Vec<u32> = samples
        .iter()
        .enumerate()
        .filter_map(|(i, s)| s.is_keyframe.then_some((i + 1) as u32))
        .collect();
    build_video_trak_from_tables(
        &VideoTrakSpec {
            video_desc,
            keyframe_indices: &keyframe_indices,
            chunks,
            chunk_offsets,
            duration,
            initial_delay_ticks,
            use_co64,
        },
        samples.iter().map(|s| s.delta_ticks),
        samples.iter().map(|s| s.byte_len),
    )
}

pub(crate) struct AudioTrakSpec<'a> {
    pub track_id: u32,
    pub label: &'a str,
    pub config: &'a AudioCodecConfig,
    pub chunks: &'a [ChunkRun],
    pub chunk_offsets: &'a [u64],
    pub duration_ticks: u64,
    pub duration_movie_ticks: u64,
    pub use_co64: bool,
    pub tkhd_flags: u32,
    pub alternate_group: u16,
    pub esds_bitrate_bps: u32,
}

pub(crate) fn build_audio_trak_from_tables(
    spec: &AudioTrakSpec<'_>,
    sample_deltas: impl Iterator<Item = u32>,
    sample_sizes: impl ExactSizeIterator<Item = u32>,
) -> Vec<u8> {
    let mut stbl_p = Vec::new();
    stbl_p.extend_from_slice(&build_audio_stsd(
        spec.track_id,
        spec.config,
        spec.esds_bitrate_bps,
    ));
    stbl_p.extend_from_slice(&build_stts(sample_deltas));
    stbl_p.extend_from_slice(&build_stsc(spec.chunks));
    stbl_p.extend_from_slice(&build_stsz(sample_sizes));
    stbl_p.extend_from_slice(&build_chunk_offsets(spec.chunk_offsets, spec.use_co64));
    let stbl = wrap_box(b"stbl", &stbl_p);

    let mut minf_p = Vec::new();
    minf_p.extend_from_slice(&wrap_full_box(b"smhd", 0, 0, &[0_u8; 4]));
    minf_p.extend_from_slice(&build_dinf());
    minf_p.extend_from_slice(&stbl);
    let minf = wrap_box(b"minf", &minf_p);

    let mut hdlr_name = spec.label.as_bytes().to_vec();
    hdlr_name.push(0);
    let mut mdia_p = Vec::new();
    mdia_p.extend_from_slice(&build_mdhd(spec.config.sample_rate, spec.duration_ticks));
    mdia_p.extend_from_slice(&build_hdlr(b"soun", &hdlr_name));
    mdia_p.extend_from_slice(&minf);
    let mdia = wrap_box(b"mdia", &mdia_p);

    let mut trak_p = Vec::new();
    trak_p.extend_from_slice(&build_tkhd(
        spec.track_id,
        spec.duration_movie_ticks,
        0x0100,
        0,
        0,
        spec.tkhd_flags,
        spec.alternate_group,
    ));
    trak_p.extend_from_slice(&mdia);
    wrap_box(b"trak", &trak_p)
}

fn build_audio_trak(
    track_id: u32,
    audio: &StreamingAudioTrackMeta,
    chunk_offsets: &[u64],
    use_co64: bool,
    tkhd_flags: u32,
    alternate_group: u16,
    esds_bitrate_bps: u32,
) -> Vec<u8> {
    build_audio_trak_from_tables(
        &AudioTrakSpec {
            track_id,
            label: &audio.label,
            config: &audio.config,
            chunks: &audio.chunks,
            chunk_offsets,
            duration_ticks: audio.duration_ticks,
            duration_movie_ticks: audio.duration_movie_ticks,
            use_co64,
            tkhd_flags,
            alternate_group,
            esds_bitrate_bps,
        },
        audio.samples.iter().map(|s| s.delta_ticks),
        audio.samples.iter().map(|s| s.byte_len),
    )
}

pub(crate) fn build_video_stsd(video_desc: &VideoTrackDescription) -> Vec<u8> {
    let sample_entry = match video_desc {
        VideoTrackDescription::RawSampleEntry {
            fourcc,
            entry_payload,
            ..
        } => wrap_box(fourcc, entry_payload),
        VideoTrackDescription::Codec(cfg) => {
            let (fourcc, codec_box, width, height) = match cfg {
                VideoCodecConfig::Avc(c) => (b"avc1", build_avcc(c), c.width, c.height),
                VideoCodecConfig::Hevc(c) => (b"hvc1", build_hvcc(c), c.width, c.height),
                VideoCodecConfig::Av1(c) => (b"av01", build_av1c(c), c.width, c.height),
            };
            let colr = if cfg.is_hdr_10bit() {
                build_colr_bt2020_pq()
            } else {
                build_colr_bt709()
            };
            let mut entry_p = Vec::with_capacity(78 + codec_box.len() + colr.len());
            entry_p.extend_from_slice(&[0_u8; 6]);
            entry_p.extend_from_slice(&1_u16.to_be_bytes());
            entry_p.extend_from_slice(&[0_u8; 16]);
            entry_p.extend_from_slice(&(width as u16).to_be_bytes());
            entry_p.extend_from_slice(&(height as u16).to_be_bytes());
            entry_p.extend_from_slice(&0x0048_0000_u32.to_be_bytes());
            entry_p.extend_from_slice(&0x0048_0000_u32.to_be_bytes());
            entry_p.extend_from_slice(&0_u32.to_be_bytes());
            entry_p.extend_from_slice(&1_u16.to_be_bytes());
            entry_p.extend_from_slice(&[0_u8; 32]);
            entry_p.extend_from_slice(&0x0018_u16.to_be_bytes());
            entry_p.extend_from_slice(&0xFFFF_u16.to_be_bytes());
            entry_p.extend_from_slice(&codec_box);
            entry_p.extend_from_slice(&colr);
            wrap_box(fourcc, &entry_p)
        }
    };

    let mut p = Vec::with_capacity(4 + sample_entry.len());
    p.extend_from_slice(&1_u32.to_be_bytes());
    p.extend_from_slice(&sample_entry);
    wrap_full_box(b"stsd", 0, 0, &p)
}

pub(crate) fn build_audio_stsd(
    track_id: u32,
    config: &AudioCodecConfig,
    esds_bitrate_bps: u32,
) -> Vec<u8> {
    let esds = build_esds(track_id as u16, config, esds_bitrate_bps);
    let mut mp4a_p = Vec::with_capacity(28 + esds.len());
    mp4a_p.extend_from_slice(&[0_u8; 6]); // reserved
    mp4a_p.extend_from_slice(&1_u16.to_be_bytes()); // data_reference_index
    mp4a_p.extend_from_slice(&[0_u8; 8]); // reserved
    mp4a_p.extend_from_slice(&config.channels.to_be_bytes());
    mp4a_p.extend_from_slice(&16_u16.to_be_bytes()); // sampleSize
    mp4a_p.extend_from_slice(&0_u16.to_be_bytes()); // pre_defined
    mp4a_p.extend_from_slice(&0_u16.to_be_bytes()); // reserved
    mp4a_p.extend_from_slice(&(config.sample_rate << 16).to_be_bytes()); // 16.16 fixed point
    mp4a_p.extend_from_slice(&esds);

    let mp4a = wrap_box(b"mp4a", &mp4a_p);
    let mut p = Vec::with_capacity(4 + mp4a.len());
    p.extend_from_slice(&1_u32.to_be_bytes());
    p.extend_from_slice(&mp4a);
    wrap_full_box(b"stsd", 0, 0, &p)
}

fn build_esds(es_id: u16, config: &AudioCodecConfig, esds_bitrate_bps: u32) -> Vec<u8> {
    let asc = &config.audio_specific_config;
    // DecoderSpecificInfo (tag 0x05)
    let mut dsi = Vec::with_capacity(2 + asc.len());
    dsi.push(0x05);
    dsi.push(asc.len() as u8);
    dsi.extend_from_slice(asc);

    // DecoderConfigDescriptor (tag 0x04)
    let mut dcd_body = Vec::with_capacity(13 + dsi.len());
    dcd_body.push(0x40); // MPEG-4 Audio
    dcd_body.push(0x15); // streamType=5 (audio) << 2 | upstream=0 | reserved=1
    dcd_body.extend_from_slice(&[0x00, 0x00, 0x00]); // bufferSizeDB
    dcd_body.extend_from_slice(&esds_bitrate_bps.to_be_bytes()); // maxBitrate
    dcd_body.extend_from_slice(&esds_bitrate_bps.to_be_bytes()); // avgBitrate
    dcd_body.extend_from_slice(&dsi);

    let mut dcd = Vec::with_capacity(2 + dcd_body.len());
    dcd.push(0x04);
    dcd.push(dcd_body.len() as u8);
    dcd.extend_from_slice(&dcd_body);

    // SLConfigDescriptor (tag 0x06)
    let sl = [0x06_u8, 0x01, 0x02];

    // ES_Descriptor (tag 0x03)
    let mut es_body = Vec::with_capacity(3 + dcd.len() + sl.len());
    es_body.extend_from_slice(&es_id.to_be_bytes()); // ES_ID = track_id
    es_body.push(0x00); // flags
    es_body.extend_from_slice(&dcd);
    es_body.extend_from_slice(&sl);

    let mut es = Vec::with_capacity(2 + es_body.len());
    es.push(0x03);
    es.push(es_body.len() as u8);
    es.extend_from_slice(&es_body);

    wrap_full_box(b"esds", 0, 0, &es)
}

fn build_avcc(config: &AvcCodecConfig) -> Vec<u8> {
    let mut p = Vec::with_capacity(11 + config.sps.len() + config.pps.len());
    p.push(1);
    p.push(config.sps[1]);
    p.push(config.sps[2]);
    p.push(config.sps[3]);
    p.push(0xFF);
    p.push(0xE1);
    p.extend_from_slice(&(config.sps.len() as u16).to_be_bytes());
    p.extend_from_slice(&config.sps);
    p.push(1);
    p.extend_from_slice(&(config.pps.len() as u16).to_be_bytes());
    p.extend_from_slice(&config.pps);
    wrap_box(b"avcC", &p)
}

/// Remove Annex-B `00 00 03` emulation-prevention bytes from an HEVC NAL payload.
fn strip_emulation_prevention(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut i = 0;
    while i < nal.len() {
        if i + 2 < nal.len() && nal[i] == 0 && nal[i + 1] == 0 && nal[i + 2] == 3 {
            out.push(0);
            out.push(0);
            i += 3;
        } else {
            out.push(nal[i]);
            i += 1;
        }
    }
    out
}

/// Build an ISO/IEC 14496-15 `hvcC` (`HEVCDecoderConfigurationRecord`) box.
fn build_hvcc(config: &HevcCodecConfig) -> Vec<u8> {
    // Default Main (8-bit) or Main10 (10-bit) 4:2:0 Level 5.1 profile_tier_level (12 bytes).
    let mut ptl = [
        if config.hdr_10bit { 0x02_u8 } else { 0x01_u8 }, // general_profile_idc = 2 (Main10) / 1 (Main)
        if config.hdr_10bit { 0x20 } else { 0x60 },
        0x00,
        0x00,
        0x00, // general_profile_compatibility_flags
        0x90,
        0x00,
        0x00,
        0x00,
        0x00,
        0x00, // progressive source constraint flags
        153,  // general_level_idc = 5.1 * 30
    ];
    // Extract exact 12-byte general profile_tier_level from SPS RBSP if present.
    if config.sps.len() > 15 {
        let rbsp = strip_emulation_prevention(&config.sps[2..]);
        if rbsp.len() >= 13 {
            ptl.copy_from_slice(&rbsp[1..13]);
        }
    }

    let bit_depth_byte = if config.hdr_10bit { 0xFA_u8 } else { 0xF8_u8 }; // 0xF8 | bitDepthMinus8
    let mut p =
        Vec::with_capacity(23 + 15 + config.vps.len() + config.sps.len() + config.pps.len());
    p.push(1); // configurationVersion = 1
    p.extend_from_slice(&ptl); // bytes 1..13
    p.extend_from_slice(&[0xF0, 0x00]); // min_spatial_segmentation_idc
    p.push(0xFC); // parallelismType
    p.push(0xFD); // chromaFormat = 1 (4:2:0)
    p.push(bit_depth_byte); // bitDepthLumaMinus8 (0 = 8-bit, 2 = 10-bit)
    p.push(bit_depth_byte); // bitDepthChromaMinus8 (0 = 8-bit, 2 = 10-bit)
    p.extend_from_slice(&[0x00, 0x00]); // avgFrameRate
    p.push(0x0F); // numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3 (4-byte lengths)
    p.push(3); // numOfArrays = 3 (VPS, SPS, PPS)

    for (nal_type, nal_bytes) in [
        (32_u8, &config.vps),
        (33_u8, &config.sps),
        (34_u8, &config.pps),
    ] {
        p.push(0x80 | nal_type); // array_completeness=1 | NAL_unit_type
        p.extend_from_slice(&1_u16.to_be_bytes()); // numNalus = 1
        p.extend_from_slice(&(nal_bytes.len() as u16).to_be_bytes());
        p.extend_from_slice(nal_bytes);
    }

    wrap_box(b"hvcC", &p)
}

/// Build an AV1 ISO BMFF `av1C` (`AV1CodecConfigurationBox`) box.
fn build_av1c(config: &Av1CodecConfig) -> Vec<u8> {
    let (seq_profile, seq_level_idx_0, seq_tier_0) =
        parse_av1_seq_profile_level(&config.seq_header_obu);
    let mut p = Vec::with_capacity(4 + config.seq_header_obu.len());
    p.push(0x81); // marker=1, version=1
    p.push(((seq_profile & 0x07) << 5) | (seq_level_idx_0 & 0x1F));
    // seq_tier_0(1) | high_bitdepth(1 if 10-bit) | twelve_bit(0) | mono(0) | subsampling_x(1) | subsampling_y(1) | pos(0)
    let high_bitdepth = if config.hdr_10bit { 0x40_u8 } else { 0x00_u8 };
    p.push(((seq_tier_0 & 0x01) << 7) | high_bitdepth | 0x0C);
    p.push(0x00); // initial_presentation_delay_present = 0
    p.extend_from_slice(&config.seq_header_obu);
    wrap_box(b"av1C", &p)
}

fn build_colr_bt709() -> Vec<u8> {
    let mut p = Vec::with_capacity(11);
    p.extend_from_slice(b"nclx");
    p.extend_from_slice(&1_u16.to_be_bytes());
    p.extend_from_slice(&1_u16.to_be_bytes());
    p.extend_from_slice(&1_u16.to_be_bytes());
    p.push(0x00);
    wrap_box(b"colr", &p)
}

fn build_colr_bt2020_pq() -> Vec<u8> {
    let mut p = Vec::with_capacity(11);
    p.extend_from_slice(b"nclx");
    p.extend_from_slice(&9_u16.to_be_bytes()); // ITU-R BT.2020 colour primaries
    p.extend_from_slice(&16_u16.to_be_bytes()); // SMPTE ST 2084 (PQ) transfer characteristics
    p.extend_from_slice(&9_u16.to_be_bytes()); // ITU-R BT.2020 non-constant luminance matrix
    p.push(0x00); // studio range
    wrap_box(b"colr", &p)
}

pub(crate) fn build_stts(deltas: impl Iterator<Item = u32>) -> Vec<u8> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for delta in deltas {
        if let Some(last) = runs.last_mut()
            && last.1 == delta
        {
            last.0 += 1;
        } else {
            runs.push((1, delta));
        }
    }
    let mut p = Vec::with_capacity(4 + runs.len() * 8);
    p.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (count, delta) in runs {
        p.extend_from_slice(&count.to_be_bytes());
        p.extend_from_slice(&delta.to_be_bytes());
    }
    wrap_full_box(b"stts", 0, 0, &p)
}

fn build_stss_indices(indices: &[u32]) -> Vec<u8> {
    let mut p = Vec::with_capacity(4 + indices.len() * 4);
    p.extend_from_slice(&(indices.len() as u32).to_be_bytes());
    for &idx in indices {
        p.extend_from_slice(&idx.to_be_bytes());
    }
    wrap_full_box(b"stss", 0, 0, &p)
}

pub(crate) fn build_stsc(chunks: &[ChunkRun]) -> Vec<u8> {
    let mut entries: Vec<(u32, u32)> = Vec::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        let first_chunk = (idx + 1) as u32;
        if entries
            .last()
            .is_none_or(|&(_, count)| count != chunk.sample_count)
        {
            entries.push((first_chunk, chunk.sample_count));
        }
    }
    let mut p = Vec::with_capacity(4 + entries.len() * 12);
    p.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (first_chunk, samples_per_chunk) in entries {
        p.extend_from_slice(&first_chunk.to_be_bytes());
        p.extend_from_slice(&samples_per_chunk.to_be_bytes());
        p.extend_from_slice(&1_u32.to_be_bytes());
    }
    wrap_full_box(b"stsc", 0, 0, &p)
}

pub(crate) fn build_stsz(sizes: impl ExactSizeIterator<Item = u32>) -> Vec<u8> {
    let count = sizes.len() as u32;
    let mut p = Vec::with_capacity(8 + sizes.len() * 4);
    p.extend_from_slice(&0_u32.to_be_bytes());
    p.extend_from_slice(&count.to_be_bytes());
    for sz in sizes {
        p.extend_from_slice(&sz.to_be_bytes());
    }
    wrap_full_box(b"stsz", 0, 0, &p)
}

pub(crate) fn build_chunk_offsets(offsets: &[u64], use_co64: bool) -> Vec<u8> {
    if use_co64 {
        let mut p = Vec::with_capacity(4 + offsets.len() * 8);
        p.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
        for &off in offsets {
            p.extend_from_slice(&off.to_be_bytes());
        }
        wrap_full_box(b"co64", 0, 0, &p)
    } else {
        let mut p = Vec::with_capacity(4 + offsets.len() * 4);
        p.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
        for &off in offsets {
            p.extend_from_slice(&(off as u32).to_be_bytes());
        }
        wrap_full_box(b"stco", 0, 0, &p)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use replay_core::QpcTimestamp;

    use super::*;

    fn sample_config() -> AvcCodecConfig {
        AvcCodecConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            sps: vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        }
    }

    #[test]
    fn writes_fast_start_ftyp_moov_mdat_with_valid_offsets() {
        let frame_step = HNS_PER_SECOND / 60;
        let packets = vec![
            EncodedVideoPacket {
                pts_hns: QpcTimestamp::from_hns(0),
                dts_hns: QpcTimestamp::from_hns(0),
                duration_hns: frame_step,
                is_keyframe: true,
                data: Arc::from([0, 0, 0, 1, 0x65, 0xAA, 0xBB, 0xCC]),
            },
            EncodedVideoPacket {
                pts_hns: QpcTimestamp::from_hns(frame_step),
                dts_hns: QpcTimestamp::from_hns(frame_step),
                duration_hns: frame_step,
                is_keyframe: false,
                data: Arc::from([0, 0, 0, 1, 0x41, 0x11, 0x22]),
            },
            EncodedVideoPacket {
                pts_hns: QpcTimestamp::from_hns(frame_step * 2),
                dts_hns: QpcTimestamp::from_hns(frame_step * 2),
                duration_hns: frame_step,
                is_keyframe: true,
                data: Arc::from([0, 0, 0, 1, 0x65, 0xDD, 0xEE]),
            },
        ];

        let mut out = Vec::new();
        let summary = write_video_av_mp4_tracks(
            &mut out,
            &VideoCodecConfig::Avc(sample_config()),
            &packets,
            &[],
        )
        .expect("mux ok");
        assert_eq!(summary.video_samples, 3);
        assert_eq!(summary.audio_samples, 0);
        assert_eq!(summary.keyframes, 2);
        assert_eq!(summary.bytes_written as usize, out.len());
        assert_eq!(summary.duration_ticks, 4500);
    }

    #[test]
    fn writes_dual_track_h264_and_aac_mp4() {
        let frame_step = HNS_PER_SECOND / 60;
        let v_packets = vec![EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(0),
            dts_hns: QpcTimestamp::from_hns(0),
            duration_hns: frame_step,
            is_keyframe: true,
            data: Arc::from([0, 0, 0, 1, 0x65, 0xAA, 0xBB]),
        }];
        let a_cfg = AudioCodecConfig::aac_lc(48_000, 2, 192_000);
        assert_eq!(a_cfg.audio_specific_config, vec![0x11, 0x90]);
        let a_packets = vec![
            EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(0),
                duration_hns: 213_333,
                data: Arc::from([0x21, 0x10, 0x04, 0x60]),
            },
            EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(213_333),
                duration_hns: 213_333,
                data: Arc::from([0x21, 0x10, 0x05, 0x70]),
            },
        ];

        let mut out = Vec::new();
        let summary = write_video_av_mp4_tracks(
            &mut out,
            &VideoCodecConfig::Avc(sample_config()),
            &v_packets,
            &[NamedAudioTrackInput {
                label: "SoundHandler",
                config: &a_cfg,
                packets: &a_packets,
            }],
        )
        .expect("dual-track mux ok");

        assert_eq!(summary.video_samples, 1);
        assert_eq!(summary.audio_samples, 2);
        assert!(out.windows(4).any(|w| w == b"mp4a"));
        assert!(out.windows(4).any(|w| w == b"esds"));
        assert!(out.windows(4).any(|w| w == b"avc1"));
    }

    #[test]
    fn rejects_empty_stream_and_invalid_avc_config() {
        let mut out = Vec::new();
        assert!(matches!(
            write_video_av_mp4_tracks(&mut out, &VideoCodecConfig::Avc(sample_config()), &[], &[]),
            Err(MuxError::EmptyStream)
        ));
    }

    #[test]
    fn writes_valid_hevc_and_av1_mp4_containers() {
        let frame_step = HNS_PER_SECOND / 60;
        let hevc_cfg = VideoCodecConfig::Hevc(HevcCodecConfig {
            width: 2560,
            height: 1440,
            fps: 120,
            hdr_10bit: false,
            vps: vec![0x40, 0x01, 0x0C, 0x01],
            sps: vec![
                0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00,
                0x00, 0x03, 0x00, 0x99,
            ],
            pps: vec![0x44, 0x01, 0xC1, 0x72],
        });
        let hevc_pkts = vec![EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(0),
            dts_hns: QpcTimestamp::from_hns(0),
            duration_hns: frame_step,
            is_keyframe: true,
            data: Arc::from([0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB]),
        }];
        let mut hevc_out = Vec::new();
        let hevc_sum = write_video_av_mp4_tracks(&mut hevc_out, &hevc_cfg, &hevc_pkts, &[])
            .expect("hevc mux ok");
        assert_eq!(hevc_sum.video_samples, 1);
        assert!(hevc_out.windows(4).any(|w| w == b"hvc1"));
        assert!(hevc_out.windows(4).any(|w| w == b"hvcC"));

        let av1_cfg = VideoCodecConfig::Av1(Av1CodecConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            hdr_10bit: false,
            seq_header_obu: vec![0x0A, 0x04, 0x00, 0x00, 0x00, 0x00],
        });
        let av1_pkts = vec![EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(0),
            dts_hns: QpcTimestamp::from_hns(0),
            duration_hns: frame_step,
            is_keyframe: true,
            data: Arc::from([0x0A, 0x04, 0x00, 0x00, 0x00, 0x00, 0x32, 0x02, 0x10, 0x42]),
        }];
        let mut av1_out = Vec::new();
        let av1_sum =
            write_video_av_mp4_tracks(&mut av1_out, &av1_cfg, &av1_pkts, &[]).expect("av1 mux ok");
        assert_eq!(av1_sum.video_samples, 1);
        assert!(av1_out.windows(4).any(|w| w == b"av01"));
        assert!(av1_out.windows(4).any(|w| w == b"av1C"));
    }

    #[test]
    fn writes_10bit_hdr_bt2020_pq_boxes_for_hevc_and_av1() {
        let frame_step = HNS_PER_SECOND / 60;
        let hevc_hdr = VideoCodecConfig::Hevc(HevcCodecConfig {
            width: 3840,
            height: 2160,
            fps: 60,
            hdr_10bit: true,
            vps: vec![0x40, 0x01, 0x0C, 0x01],
            sps: vec![0x42, 0x01, 0x01, 0x02],
            pps: vec![0x44, 0x01, 0xC1, 0x72],
        });
        let hevc_pkts = vec![EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(0),
            dts_hns: QpcTimestamp::from_hns(0),
            duration_hns: frame_step,
            is_keyframe: true,
            data: Arc::from([0, 0, 0, 1, 0x26, 0x01, 0xAA, 0xBB]),
        }];
        let mut out = Vec::new();
        write_video_av_mp4_tracks(&mut out, &hevc_hdr, &hevc_pkts, &[]).expect("hevc hdr mux");
        // Verify `colr` nclx BT.2020 (9) + PQ ST.2084 (16) + BT.2020 NCL (9) + studio (0)
        let hdr_colr_payload: &[u8] = &[b'n', b'c', b'l', b'x', 0, 9, 0, 16, 0, 9, 0];
        assert!(
            out.windows(hdr_colr_payload.len())
                .any(|w| w == hdr_colr_payload)
        );
        // Verify `hvcC` bitDepthLumaMinus8 == 2 (`0xFA`) and bitDepthChromaMinus8 == 2 (`0xFA`)
        let hvcc_pos = out.windows(4).position(|w| w == b"hvcC").expect("hvcC");
        assert_eq!(out[hvcc_pos + 4 + 17], 0xFA);
        assert_eq!(out[hvcc_pos + 4 + 18], 0xFA);

        let av1_hdr = VideoCodecConfig::Av1(Av1CodecConfig {
            width: 2560,
            height: 1440,
            fps: 60,
            hdr_10bit: true,
            seq_header_obu: vec![0x0A, 0x04, 0x00, 0x00, 0x00, 0x00],
        });
        let av1_pkts = vec![EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(0),
            dts_hns: QpcTimestamp::from_hns(0),
            duration_hns: frame_step,
            is_keyframe: true,
            data: Arc::from([0x0A, 0x04, 0x00, 0x00, 0x00, 0x00, 0x32, 0x02, 0x10, 0x42]),
        }];
        let mut av1_out = Vec::new();
        write_video_av_mp4_tracks(&mut av1_out, &av1_hdr, &av1_pkts, &[]).expect("av1 hdr mux");
        assert!(
            av1_out
                .windows(hdr_colr_payload.len())
                .any(|w| w == hdr_colr_payload)
        );
        let av1c_pos = av1_out.windows(4).position(|w| w == b"av1C").expect("av1C");
        // Byte 2 of av1C payload must have high_bitdepth bit (0x40) set.
        assert_ne!(av1_out[av1c_pos + 4 + 2] & 0x40, 0);
    }

    #[test]
    fn encoded_video_with_initial_pts_offset_writes_edts_elst_delay() {
        let dir = std::env::temp_dir().join(format!("wisp-mux-elst-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let out_path = dir.join("offset_video.mp4");

        let frame_step = HNS_PER_SECOND / 30;
        let initial_offset_hns = 2_000_000_i64; // +200 ms VFR initial offset
        let avc = VideoCodecConfig::Avc(AvcCodecConfig {
            width: 1280,
            height: 720,
            fps: 30,
            sps: vec![0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        });
        let pkts = vec![
            EncodedVideoPacket {
                pts_hns: QpcTimestamp::from_hns(initial_offset_hns),
                dts_hns: QpcTimestamp::from_hns(initial_offset_hns),
                duration_hns: frame_step,
                is_keyframe: true,
                data: Arc::from([0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01]),
            },
            EncodedVideoPacket {
                pts_hns: QpcTimestamp::from_hns(initial_offset_hns + frame_step),
                dts_hns: QpcTimestamp::from_hns(initial_offset_hns + frame_step),
                duration_hns: frame_step,
                is_keyframe: false,
                data: Arc::from([0, 0, 0, 1, 0x41, 0x9A, 0x02, 0x03]),
            },
        ];

        write_encoded_video_with_prepared_audio_mp4_file(&out_path, &avc, &pkts, &[])
            .expect("mux offset video");

        let probe = probe_mp4_info(&out_path).expect("probe offset mp4");
        assert!(
            probe.has_elst,
            "non-zero initial video PTS offset must emit an ISO BMFF edts/elst box"
        );
        let raw = std::fs::read(&out_path).expect("read raw mp4");
        let elst_pos = raw
            .windows(4)
            .position(|w| w == b"elst")
            .expect("elst box present");
        // elst v0 layout after 'elst' (4B): version+flags (4B), entry_count=2 (4B),
        // entry0: segment_duration (4B = 18_000 for 200ms @ 90kHz), media_time (4B = -1).
        let entry_count = u32::from_be_bytes(raw[elst_pos + 8..elst_pos + 12].try_into().unwrap());
        let empty_dur = u32::from_be_bytes(raw[elst_pos + 12..elst_pos + 16].try_into().unwrap());
        let empty_media_time =
            i32::from_be_bytes(raw[elst_pos + 16..elst_pos + 20].try_into().unwrap());
        assert_eq!(entry_count, 2);
        assert_eq!(empty_dur, 18_000);
        assert_eq!(empty_media_time, -1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_gop_snapshot_mux_is_byte_identical_for_ram_and_disk_spool() {
        use replay_core::GopRingBuffer;

        let dir =
            std::env::temp_dir().join(format!("wisp_streaming_mux_parity_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let vcfg = VideoCodecConfig::Avc(AvcCodecConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            sps: vec![0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40, 0x78, 0x02, 0x27],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        });
        let acfg = AudioCodecConfig {
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 192_000,
            audio_specific_config: vec![0x11, 0x90],
        };
        let frame_step = HNS_PER_SECOND / 60;
        let audio_step = (HNS_PER_SECOND * 1024) / 48_000;
        let audio_pkts: Vec<EncodedAudioPacket> = (0..12_i64)
            .map(|i| EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(i * audio_step),
                duration_hns: audio_step,
                data: Arc::from([0x21, 0x10, i as u8, 0x44, 0x55]),
            })
            .collect();
        let audio_tracks = [
            NamedAudioTrackInput {
                label: "SystemSound",
                config: &acfg,
                packets: &audio_pkts,
            },
            NamedAudioTrackInput {
                label: "Microphone",
                config: &acfg,
                packets: &audio_pkts[..8],
            },
        ];

        for (tag, use_disk) in [("ram", false), ("disk", true)] {
            let spool_dir = use_disk.then(|| dir.join(format!("spool_{tag}")));
            let mut ring = GopRingBuffer::new_with_storage(30, 1, 16 * 1024 * 1024, spool_dir);
            for gop in 0..3_i64 {
                for f in 0..15_i64 {
                    let idx = gop * 15 + f;
                    let is_kf = f == 0;
                    let payload: Vec<u8> = if is_kf {
                        vec![
                            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, 0, 0, 0, 1, 0x68, 0xEE, 0, 0, 0, 1,
                            0x65, 0x88, idx as u8, 0xAA,
                        ]
                    } else {
                        vec![0, 0, 0, 1, 0x41, 0x9A, idx as u8, 0xBB, 0xCC]
                    };
                    ring.push(EncodedVideoPacket {
                        pts_hns: QpcTimestamp::from_hns(idx * frame_step),
                        dts_hns: QpcTimestamp::from_hns(idx * frame_step),
                        duration_hns: frame_step,
                        is_keyframe: is_kf,
                        data: Arc::from(payload),
                    });
                }
            }

            let snap = ring.snapshot_window_lazy(QpcTimestamp::from_hns(44 * frame_step), 30);
            let materialized = snap.materialize().expect("materialize");

            let streamed_path = dir.join(format!("streamed_{tag}.mp4"));
            let legacy_path = dir.join(format!("legacy_{tag}.mp4"));
            let s1 =
                write_gop_snapshot_av_mp4_tracks_file(&streamed_path, &vcfg, &snap, &audio_tracks)
                    .expect("streaming gop snapshot mux");
            let s2 =
                write_video_av_mp4_tracks_file(&legacy_path, &vcfg, &materialized, &audio_tracks)
                    .expect("materialized slice mux");

            assert_eq!(s1.bytes_written, s2.bytes_written);
            assert_eq!(s1.video_samples, s2.video_samples);
            assert_eq!(s1.audio_samples, s2.audio_samples);
            assert_eq!(s1.keyframes, s2.keyframes);
            assert_eq!(
                std::fs::read(&streamed_path).unwrap(),
                std::fs::read(&legacy_path).unwrap(),
                "streaming GOP snapshot MP4 must be byte-identical to materialized path ({tag})"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_streaming_video_sample_writes_are_bit_exact_for_h264_and_hevc() {
        use replay_core::{annex_b_to_avcc, annex_b_to_hvcc};

        let h264_cfg = VideoCodecConfig::Avc(AvcCodecConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            sps: vec![0x67, 0x64, 0x00, 0x2A],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        });
        let h264_frames: Vec<Vec<u8>> = vec![
            // IDR with AUD, SPS, PPS, 3/4-byte start codes, and 00 00 03 emulation prevention
            [
                &[0, 0, 0, 1, 0x09, 0x10][..],
                &[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A],
                &[0, 0, 1, 0x68, 0xEE, 0x3C, 0x80],
                &[0, 0, 0, 1, 0x65, 0x88, 0x00, 0x00, 0x03, 0x01],
                &[0xAB; 140],
            ]
            .concat(),
            // P-frame with AUD + SEI + slice
            [
                &[0, 0, 1, 0x09, 0x30][..],
                &[0, 0, 0, 1, 0x06, 0x05, 0x02, 0x11, 0x22],
                &[0, 0, 1, 0x41, 0x9A, 0x00, 0x00, 0x03, 0x00],
                &[0xCD; 140],
            ]
            .concat(),
        ];

        let hevc_cfg = VideoCodecConfig::Hevc(HevcCodecConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            hdr_10bit: false,
            vps: vec![0x40, 0x01, 0x0C, 0x01],
            sps: vec![0x42, 0x01, 0x01, 0x01],
            pps: vec![0x44, 0x01, 0xC1, 0x72],
        });
        let hevc_frames: Vec<Vec<u8>> = vec![
            [
                &[0, 0, 0, 1, 0x46, 0x01, 0x10][..],
                &[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01],
                &[0, 0, 1, 0x42, 0x01, 0x01, 0x01],
                &[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72],
                &[0, 0, 0, 1, 0x26, 0x01, 0x00, 0x00, 0x03, 0x02],
                &[0xEF; 140],
            ]
            .concat(),
            [
                &[0, 0, 1, 0x46, 0x01, 0x50][..],
                &[0, 0, 0, 1, 0x02, 0x01, 0xD0, 0x00, 0x00, 0x03, 0x03],
                &[0x12; 140],
            ]
            .concat(),
        ];

        for (label, cfg, frames, is_hevc) in [
            ("h264", &h264_cfg, &h264_frames, false),
            ("hevc", &hevc_cfg, &hevc_frames, true),
        ] {
            let pkts: Vec<EncodedVideoPacket> = frames
                .iter()
                .enumerate()
                .map(|(i, raw)| {
                    let pts = QpcTimestamp::from_hns(i as i64 * 166_667);
                    EncodedVideoPacket {
                        pts_hns: pts,
                        dts_hns: pts,
                        duration_hns: 166_667,
                        is_keyframe: i == 0,
                        data: Arc::from(raw.as_slice()),
                    }
                })
                .collect();

            let mut mp4_bytes = Vec::new();
            let summary = write_video_av_mp4_tracks(&mut mp4_bytes, cfg, &pkts, &[]).unwrap();
            assert_eq!(mp4_bytes.len() as u64, summary.bytes_written);

            // Verify the `mdat` payload matches the allocating reference conversion byte-for-byte.
            let mut expected_mdat = Vec::new();
            for raw in frames {
                let converted = if is_hevc {
                    annex_b_to_hvcc(raw)
                } else {
                    annex_b_to_avcc(raw)
                };
                assert_eq!(converted.len(), encoded_video_sample_len(cfg, raw));
                expected_mdat.extend_from_slice(&converted);
            }
            assert!(
                mp4_bytes.ends_with(&expected_mdat),
                "{label} mdat payload must match allocating converter byte-for-byte"
            );
        }
    }
}
