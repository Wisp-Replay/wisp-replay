//! Audio preparation & Phase 3 (`MIX 7T`) seam for Discord-ready clip export.
//!
//! Supports:
//! - Lossless AAC passthrough (`replay_mux::extract_mp4_audio_tracks`) when a single track fits cleanly.
//! - Multi-track (`SystemSound` + `Microphone`, or future 7-track) decode via Media Foundation
//!   `IMFSourceReader` -> sample-accurate range trim -> stereo mix with smooth soft-clip limiter ->
//!   pure-Rust SIMD `NativeAacEncoder` (`rusty_aac`) with encoder priming delay compensation.
//! - Direct PCM seam (`PcmSource`) and pre-encoded escape hatch (`EncodedAac`) so Phase 3
//!   post-save remixing (`CUT VOICE` / `DMCA SAFE` / 7-fader mix) plugs straight in without
//!   duplicating a line of video scaling, bitrate planning, retry, or clipboard code.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use replay_core::{EncodedAudioPacket, HNS_PER_SECOND, QpcTimestamp};
use replay_encode::{NativeAacDecoder, NativeAacEncoder};
use replay_mux::{
    Mp4ProbeInfo, PreparedAudioTrack, extract_mp4_audio_tracks, open_mp4_audio_track_streams,
};
use tracing::warn;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{
    IMFSourceReader, MF_E_INVALIDSTREAMNUMBER, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ANY_STREAM, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_STREAMTICK,
    MF_VERSION, MFAudioFormat_PCM, MFCreateMediaType, MFCreateSourceReaderFromURL,
    MFMediaType_Audio, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows_core::PCWSTR;

use crate::planner::{
    PlannedAudioAction, SQUEEZED_AUDIO_KBPS_STD, alternate_group_master_index,
    choose_auto_audio_action,
};

const EXPORT_AUDIO_SR: u32 = 48_000;
const EXPORT_AUDIO_CH: u16 = 2;
/// Standard AAC-LC MDCT overlap priming compensation (~1024 stereo frames = 21.33 ms @ 48 kHz).
const AAC_PRIMING_FRAMES: usize = 1024;
/// Streaming mix window block size in frames (`4096` frames = ~85 ms @ 48 kHz = 32 KiB per block).
const MIX_BLOCK_FRAMES: usize = 4096;
/// Hard ceiling on buffered rolling PCM scratch blocks (`64` blocks = ~5.5 s / ~2 MiB max PCM
/// scratch RAM even if one audio stream lags or has missing timestamps). Note: compressed output
/// AAC packets still accumulate in memory (~16 KB/s at 128 kbps) until muxed.
const MAX_BUFFERED_MIX_BLOCKS: usize = 64;

/// Streaming stereo/multi-channel PCM source seam for Phase 3 (`MIX 7T`) post-save clip remixing.
///
/// Implementors render pre-mixed `f32` PCM samples (interleaved `[-1.0 .. 1.0]`, e.g., after
/// muting `VoiceChat` for `CUT VOICE`, muting `Music` for `DMCA SAFE`, or applying 7 track faders)
/// for the clip window `[start_secs .. end_secs]`.
pub trait PcmSource: Send {
    fn sample_rate(&self) -> u32;
    fn channels(&self) -> u16;
    /// Read the next chunk of interleaved `f32` PCM samples into `out`, returning the number of
    /// scalar `f32` samples written (`0` = end of stream).
    fn read_interleaved_f32(&mut self, out: &mut [f32]) -> Result<usize, String>;
}

/// Extensible audio preparation strategy shared by Discord Share and Phase 3 (`MIX 7T`).
pub enum AudioExportPlan {
    /// Automatic Discord policy: lossless copy single AAC track when bitrate budget allows, or
    /// mix all audio tracks (`SystemSound` + `Microphone`) / squeeze long clips to 96–128 kbps AAC.
    Auto,
    /// Force lossless AAC copy of original audio track(s) (zero re-encode).
    LosslessCopy,
    /// Force downmix/re-encode of all source audio tracks to a single stereo AAC-LC track.
    DownmixAac { bitrate_kbps: u32 },
    /// Phase 3 (`MIX 7T`) primary seam: encode a caller-rendered PCM mix (e.g., `CUT VOICE` /
    /// `DMCA SAFE` / 7-fader remixer) to AAC-LC at `bitrate_kbps`.
    Pcm {
        source: Box<dyn PcmSource>,
        bitrate_kbps: u32,
    },
    /// Escape hatch: caller supplies pre-encoded [`PreparedAudioTrack`] streams directly.
    EncodedAac(Vec<PreparedAudioTrack>),
}

impl AudioExportPlan {
    /// Stable cache key tag identifying this audio plan variant.
    #[must_use]
    pub fn cache_tag(&self) -> String {
        match self {
            Self::Auto => "auto".to_string(),
            Self::LosslessCopy => "copy".to_string(),
            Self::DownmixAac { bitrate_kbps } => format!("mix{bitrate_kbps}"),
            Self::Pcm { bitrate_kbps, .. } => format!("pcm{bitrate_kbps}"),
            Self::EncodedAac(tracks) => {
                let total_b: u64 = tracks.iter().map(PreparedAudioTrack::payload_bytes).sum();
                format!("enc{}_{total_b}", tracks.len())
            }
        }
    }

    #[must_use]
    pub const fn is_custom(&self) -> bool {
        matches!(self, Self::Pcm { .. } | Self::EncodedAac(_))
    }
}

/// Prepared audio tracks plus exact total compressed payload bytes for precise video budgeting.
pub struct PreparedExportAudio {
    pub tracks: Vec<PreparedAudioTrack>,
    pub payload_bytes: u64,
    pub was_reencoded: bool,
    /// Number of source audio tracks that failed to configure/select during multi-track downmix
    /// (`0` on a complete mix; surfaced to the user when non-zero).
    pub dropped_audio_tracks: usize,
}

/// Minimum audio duration remaining inside `[start_secs .. end_secs]` for a track to be
/// considered actively expected during downmix auditing (`50 ms` = `2,400` frames at 48 kHz).
const EXPECTED_AUDIO_MIN_SECS: f64 = 0.05;
const MIN_EXPECTED_IN_RANGE_FRAMES: usize =
    (EXPECTED_AUDIO_MIN_SECS * EXPORT_AUDIO_SR as f64) as usize;

/// Prepare audio tracks for `[start_secs .. end_secs]` BEFORE sizing video so the bitrate planner
/// knows the exact compressed audio byte count.
pub fn prepare_export_audio(
    src_path: &Path,
    probe: &Mp4ProbeInfo,
    start_secs: f64,
    end_secs: f64,
    max_mb: u32,
    plan: AudioExportPlan,
    cancel_flag: &AtomicBool,
) -> Result<PreparedExportAudio, String> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("Export cancelled.".into());
    }

    let alt_master_idx = alternate_group_master_index(probe);
    let expected_tracks = if alt_master_idx.is_some() {
        1
    } else {
        probe.audio_tracks.len()
    };
    let expected_in_range_tracks = if let Some(master_idx) = alt_master_idx {
        usize::from(probe.audio_tracks.get(master_idx).is_some_and(|t| {
            t.sample_count > 0
                && t.duration_secs.min(end_secs) > start_secs + EXPECTED_AUDIO_MIN_SECS
        }))
    } else {
        probe
            .audio_tracks
            .iter()
            .filter(|t| {
                t.sample_count > 0
                    && t.duration_secs.min(end_secs) > start_secs + EXPECTED_AUDIO_MIN_SECS
            })
            .count()
    };
    let expect_audio_in_range = expected_in_range_tracks > 0;

    let extract_selected_tracks = || -> Result<Vec<PreparedAudioTrack>, String> {
        let tracks = extract_mp4_audio_tracks(src_path, start_secs, end_secs)
            .map_err(|e| format!("Audio track extraction failed: {e}"))?;
        if let Some(master_idx) = alt_master_idx {
            Ok(tracks.into_iter().nth(master_idx).into_iter().collect())
        } else {
            Ok(tracks)
        }
    };

    let reencode_selected = |kbps: u32| -> Result<(PreparedAudioTrack, usize), String> {
        if let Some(master_idx) = alt_master_idx {
            let track = reencode_single_aac_track(
                src_path,
                master_idx,
                start_secs,
                end_secs,
                kbps,
                cancel_flag,
            )?;
            Ok((track, 0))
        } else {
            downmix_mp4_audio_to_aac_checked(
                src_path,
                start_secs,
                end_secs,
                kbps,
                expected_tracks,
                expected_in_range_tracks,
                cancel_flag,
            )
        }
    };

    let finalize_reencoded = |bitrate_kbps: u32, empty_err: &str| {
        let (track, dropped_audio_tracks) = reencode_selected(bitrate_kbps)?;
        if expect_audio_in_range && track.is_empty() {
            return Err(empty_err.into());
        }
        let payload_bytes = track.payload_bytes();
        let tracks = if track.is_empty() {
            Vec::new()
        } else {
            vec![track]
        };
        Ok(PreparedExportAudio {
            tracks,
            payload_bytes,
            was_reencoded: true,
            dropped_audio_tracks,
        })
    };

    match plan {
        AudioExportPlan::EncodedAac(tracks) => {
            let payload_bytes = tracks.iter().map(PreparedAudioTrack::payload_bytes).sum();
            Ok(PreparedExportAudio {
                tracks,
                payload_bytes,
                was_reencoded: false,
                dropped_audio_tracks: 0,
            })
        }
        AudioExportPlan::Pcm {
            mut source,
            bitrate_kbps,
        } => {
            let track = encode_pcm_source_to_aac(
                source.as_mut(),
                bitrate_kbps.clamp(96, 320),
                cancel_flag,
            )?;
            let payload_bytes = track.payload_bytes();
            let tracks = if track.is_empty() {
                Vec::new()
            } else {
                vec![track]
            };
            Ok(PreparedExportAudio {
                tracks,
                payload_bytes,
                was_reencoded: true,
                dropped_audio_tracks: 0,
            })
        }
        AudioExportPlan::LosslessCopy => {
            let tracks = extract_selected_tracks()?;
            if expect_audio_in_range && !tracks.iter().any(|t| !t.is_empty()) {
                return Err(
                    "Audio track extraction produced 0 samples for a clip with active audio."
                        .into(),
                );
            }
            let payload_bytes = tracks.iter().map(PreparedAudioTrack::payload_bytes).sum();
            Ok(PreparedExportAudio {
                tracks,
                payload_bytes,
                was_reencoded: false,
                dropped_audio_tracks: 0,
            })
        }
        AudioExportPlan::DownmixAac { bitrate_kbps } => {
            if probe.audio_tracks.is_empty() {
                return Ok(PreparedExportAudio {
                    tracks: Vec::new(),
                    payload_bytes: 0,
                    was_reencoded: false,
                    dropped_audio_tracks: 0,
                });
            }
            finalize_reencoded(
                bitrate_kbps.clamp(96, 320),
                "Audio downmix produced 0 AAC samples for a clip with audio.",
            )
        }
        AudioExportPlan::Auto => {
            let span_secs = (end_secs - start_secs).max(0.5);
            match choose_auto_audio_action(probe, span_secs, max_mb) {
                PlannedAudioAction::None => Ok(PreparedExportAudio {
                    tracks: Vec::new(),
                    payload_bytes: 0,
                    was_reencoded: false,
                    dropped_audio_tracks: 0,
                }),
                PlannedAudioAction::LosslessCopy => match extract_selected_tracks() {
                    Ok(tracks)
                        if !expect_audio_in_range || tracks.iter().any(|t| !t.is_empty()) =>
                    {
                        let payload_bytes =
                            tracks.iter().map(PreparedAudioTrack::payload_bytes).sum();
                        Ok(PreparedExportAudio {
                            tracks,
                            payload_bytes,
                            was_reencoded: false,
                            dropped_audio_tracks: 0,
                        })
                    }
                    Ok(_) | Err(_) => {
                        warn!(
                            "lossless audio copy unavailable or empty; falling back to AAC re-encode"
                        );
                        finalize_reencoded(
                            SQUEEZED_AUDIO_KBPS_STD,
                            "Audio fallback re-encode produced 0 samples for a clip with audio.",
                        )
                    }
                },
                PlannedAudioAction::DownmixOrReencode { bitrate_kbps } => finalize_reencoded(
                    bitrate_kbps,
                    "Audio downmix produced 0 AAC samples for a clip with audio.",
                ),
            }
        }
    }
}

/// Smooth soft-clip limiter matching Wisp's mixed stereo output so summing `SystemSound` +
/// `Microphone` (or 7 tracks) never causes harsh digital clipping.
#[inline]
pub fn soft_limit_sample(x: f32) -> f32 {
    replay_core::soft_limit_sample(x, 0.999)
}

/// Encode interleaved `f32` PCM frames into a single AAC-LC [`PreparedAudioTrack`] using
/// `NativeAacEncoder` (`rusty_aac`), trimming priming delay when `drop_priming_frames > 0`.
pub fn encode_interleaved_f32_to_aac(
    samples_f32: &[f32],
    sample_rate: u32,
    channels: u16,
    bitrate_kbps: u32,
    drop_priming_frames: usize,
) -> Result<PreparedAudioTrack, String> {
    let ch = usize::from(channels.max(1));
    let total_frames = samples_f32.len() / ch;
    if total_frames == 0 {
        let cfg = replay_core::AudioCodecConfig::aac_lc(
            sample_rate,
            channels,
            bitrate_kbps.clamp(96, 320) * 1_000,
        );
        return PreparedAudioTrack::from_aac_frames("SoundHandler", cfg, Vec::new())
            .map_err(|e| e.to_string());
    }

    let mut enc = NativeAacEncoder::new(sample_rate, channels, bitrate_kbps)
        .map_err(|e| format!("NativeAacEncoder init: {e}"))?;
    let mut packets: Vec<EncodedAudioPacket> = Vec::with_capacity((total_frames / 1024) + 8);
    let mut pcm_i16_bytes: Vec<u8> = Vec::with_capacity(4096 * ch * 2);

    let chunk_frames = 4096_usize;
    let mut frame_cursor = 0_usize;
    while frame_cursor < total_frames {
        let take = (total_frames - frame_cursor).min(chunk_frames);
        let slice = &samples_f32[frame_cursor * ch..(frame_cursor + take) * ch];
        encode_f32_chunk_into_aac(
            &mut enc,
            slice,
            sample_rate,
            ch,
            &mut frame_cursor,
            &mut pcm_i16_bytes,
            &mut packets,
        )?;
    }

    finish_streaming_aac_track(
        enc,
        sample_rate,
        ch,
        frame_cursor,
        total_frames,
        drop_priming_frames,
        packets,
    )
}

fn encode_f32_chunk_into_aac(
    enc: &mut NativeAacEncoder,
    samples_f32: &[f32],
    sample_rate: u32,
    channels: usize,
    frame_cursor: &mut usize,
    pcm_i16_bytes: &mut Vec<u8>,
    packets: &mut Vec<EncodedAudioPacket>,
) -> Result<(), String> {
    let take = samples_f32.len() / channels;
    if take == 0 {
        return Ok(());
    }
    pcm_i16_bytes.clear();
    pcm_i16_bytes.reserve(take * channels * 2);
    for &s in &samples_f32[..take * channels] {
        let clamped = soft_limit_sample(s).clamp(-1.0, 1.0);
        let i16_val = (clamped * 32767.0).round() as i16;
        pcm_i16_bytes.extend_from_slice(&i16_val.to_le_bytes());
    }
    let pts_hns = ((*frame_cursor as i128 * i128::from(HNS_PER_SECOND))
        / i128::from(sample_rate.max(1))) as i64;
    let dur_hns =
        ((take as i128 * i128::from(HNS_PER_SECOND)) / i128::from(sample_rate.max(1))) as i64;
    enc.encode_pcm(
        pcm_i16_bytes,
        QpcTimestamp::from_hns(pts_hns),
        dur_hns,
        packets,
    )
    .map_err(|e| format!("AAC encode failed: {e}"))?;
    *frame_cursor += take;
    Ok(())
}

fn finish_streaming_aac_track(
    mut enc: NativeAacEncoder,
    sample_rate: u32,
    channels: usize,
    frame_cursor: usize,
    target_source_frames: usize,
    drop_priming_frames: usize,
    mut packets: Vec<EncodedAudioPacket>,
) -> Result<PreparedAudioTrack, String> {
    if target_source_frames == 0 {
        return PreparedAudioTrack::from_aac_frames("SoundHandler", enc.codec_config(), Vec::new())
            .map_err(|e| e.to_string());
    }
    // Pad with trailing silence for priming flush so the final audible samples are never cut short.
    if drop_priming_frames > 0 {
        let pad_bytes = vec![0_u8; AAC_PRIMING_FRAMES * channels * 2];
        let pts_hns = ((frame_cursor as i128 * i128::from(HNS_PER_SECOND))
            / i128::from(sample_rate.max(1))) as i64;
        let dur_hns = ((AAC_PRIMING_FRAMES as i128 * i128::from(HNS_PER_SECOND))
            / i128::from(sample_rate.max(1))) as i64;
        let _ = enc.encode_pcm(
            &pad_bytes,
            QpcTimestamp::from_hns(pts_hns),
            dur_hns,
            &mut packets,
        );
    }

    enc.finish(&mut packets)
        .map_err(|e| format!("AAC finish failed: {e}"))?;

    let skip = drop_priming_frames.min(packets.len().saturating_sub(1));
    let expected_aac_frames = target_source_frames.div_ceil(1024).max(1);
    let trimmed_slice = &packets[skip..packets.len().min(skip + expected_aac_frames)];
    PreparedAudioTrack::from_encoded_packets("SoundHandler", enc.codec_config(), trimmed_slice)
        .map_err(|e| format!("PreparedAudioTrack build failed: {e}"))
}

/// Pure-Rust O(1)-RAM sample-accurate re-encode of a single AAC-LC track (e.g. Phase 3 Track 0
/// `MasterMix` from a 7-track `alternate_group = 1` clip) without touching Media Foundation or
/// summing mutually exclusive isolated stems.
fn reencode_single_aac_track(
    src_path: &Path,
    track_index: usize,
    start_secs: f64,
    end_secs: f64,
    bitrate_kbps: u32,
    cancel_flag: &AtomicBool,
) -> Result<PreparedAudioTrack, String> {
    let streams = open_mp4_audio_track_streams(src_path)
        .map_err(|e| format!("Open MP4 audio streams failed: {e}"))?;
    let Some(mut stream) = streams.into_iter().nth(track_index) else {
        return Err(format!("MP4 audio track index {track_index} not found"));
    };
    let src_cfg = stream.config().clone();
    let sr = src_cfg.sample_rate.max(8_000);
    let out_ch = 2_u16;
    let start_frame = (start_secs.max(0.0) * f64::from(sr)).round() as usize;
    let end_frame = (end_secs.max(start_secs) * f64::from(sr)).round() as usize;
    if end_frame <= start_frame || stream.sample_count() == 0 {
        let cfg =
            replay_core::AudioCodecConfig::aac_lc(sr, out_ch, bitrate_kbps.clamp(96, 320) * 1_000);
        return PreparedAudioTrack::from_aac_frames("SoundHandler", cfg, Vec::new())
            .map_err(|e| e.to_string());
    }

    let mut dec = NativeAacDecoder::new(&src_cfg)
        .map_err(|e| format!("NativeAacDecoder init failed: {e}"))?;
    let mut enc = NativeAacEncoder::new(sr, out_ch, bitrate_kbps.clamp(96, 320))
        .map_err(|e| format!("NativeAacEncoder init: {e}"))?;

    let pkt_samples = replay_mux::AAC_LC_SAMPLES_PER_FRAME as usize;
    let first_pkt = (start_frame / pkt_samples).saturating_sub(2);
    let last_pkt = end_frame
        .div_ceil(pkt_samples)
        .saturating_add(1)
        .min(stream.sample_count());

    let mut au_buf = Vec::new();
    let mut stereo_buf: Vec<f32> = Vec::with_capacity(pkt_samples * 2);
    let mut pcm_i16_bytes: Vec<u8> = Vec::with_capacity(pkt_samples * 4);
    let mut packets: Vec<EncodedAudioPacket> = Vec::new();
    let mut frame_cursor = 0_usize;
    let mut total_source_frames = 0_usize;

    for pkt_idx in first_pkt..last_pkt {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err("Export cancelled.".into());
        }
        if !stream
            .read_sample_into(pkt_idx, &mut au_buf)
            .map_err(|e| format!("Read AAC sample {pkt_idx} failed: {e}"))?
        {
            break;
        }
        if au_buf.is_empty() {
            continue;
        }
        let decoded = dec
            .decode_frame(&au_buf)
            .map_err(|e| format!("Decode AAC sample {pkt_idx} failed: {e}"))?;
        let in_ch = usize::from(decoded.channels.max(1));
        let pkt_frames = decoded.samples.len() / in_ch;
        let pkt_start = pkt_idx.saturating_mul(pkt_samples);
        let pkt_end = pkt_start.saturating_add(pkt_frames);
        let slice_lo = start_frame.max(pkt_start);
        let slice_hi = end_frame.min(pkt_end);
        if slice_hi <= slice_lo {
            continue;
        }
        let rel_lo = slice_lo - pkt_start;
        let rel_hi = slice_hi - pkt_start;
        stereo_buf.clear();
        if in_ch == 1 {
            for &s in &decoded.samples[rel_lo..rel_hi] {
                stereo_buf.push(s);
                stereo_buf.push(s);
            }
        } else {
            for f in rel_lo..rel_hi {
                let base = f * in_ch;
                stereo_buf.push(decoded.samples[base]);
                stereo_buf.push(decoded.samples[base + 1]);
            }
        }
        total_source_frames += rel_hi - rel_lo;
        encode_f32_chunk_into_aac(
            &mut enc,
            &stereo_buf,
            sr,
            2,
            &mut frame_cursor,
            &mut pcm_i16_bytes,
            &mut packets,
        )?;
    }

    finish_streaming_aac_track(enc, sr, 2, frame_cursor, total_source_frames, 1, packets)
}

fn encode_pcm_source_to_aac(
    source: &mut dyn PcmSource,
    bitrate_kbps: u32,
    cancel_flag: &AtomicBool,
) -> Result<PreparedAudioTrack, String> {
    let sr = source.sample_rate().max(8_000);
    let ch_u16 = source.channels().max(1);
    let ch = usize::from(ch_u16);
    let mut enc = NativeAacEncoder::new(sr, ch_u16, bitrate_kbps)
        .map_err(|e| format!("NativeAacEncoder init: {e}"))?;
    let mut packets: Vec<EncodedAudioPacket> = Vec::new();
    let mut pcm_i16_bytes: Vec<u8> = Vec::with_capacity(MIX_BLOCK_FRAMES * ch * 2);
    let mut frame_cursor = 0_usize;

    // `rusty_aac::AacEncoder` already introduces `priming_samples() == 1024` samples (1 packet)
    // of internal MDCT priming delay, so feed sample 0 directly and drop 1 leading priming packet
    // in `finish_streaming_aac_track` for exact 0-ms alignment with video PTS 0.
    let mut total_source_frames = 0_usize;
    let mut buf = vec![0.0_f32; MIX_BLOCK_FRAMES * ch];
    let mut carry: Vec<f32> = Vec::new();
    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err("Export cancelled.".into());
        }
        let n = source.read_interleaved_f32(&mut buf)?;
        if n == 0 {
            break;
        }
        if carry.is_empty() && n % ch == 0 {
            let frames = n / ch;
            total_source_frames += frames;
            encode_f32_chunk_into_aac(
                &mut enc,
                &buf[..n],
                sr,
                ch,
                &mut frame_cursor,
                &mut pcm_i16_bytes,
                &mut packets,
            )?;
        } else {
            carry.extend_from_slice(&buf[..n]);
            let complete = (carry.len() / ch) * ch;
            if complete > 0 {
                total_source_frames += complete / ch;
                encode_f32_chunk_into_aac(
                    &mut enc,
                    &carry[..complete],
                    sr,
                    ch,
                    &mut frame_cursor,
                    &mut pcm_i16_bytes,
                    &mut packets,
                )?;
                carry.drain(..complete);
            }
        }
    }

    finish_streaming_aac_track(enc, sr, ch, frame_cursor, total_source_frames, 1, packets)
}

/// Order-independent audio track completeness audit.
///
/// Windows Media Foundation (`IMFSourceReader`) can enumerate MP4 audio streams in a different
/// order than the MP4 `moov` box (for example, reversed on Windows 11), so auditing must not
/// pair streams with `probe.audio_tracks` by ordinal index. Because any track excluded from
/// `expected_in_range_tracks` ends within `50 ms` (`<= 2,400` frames at 48 kHz) after `IN`,
/// only genuinely expected active tracks can contribute strictly more than
/// `MIN_EXPECTED_IN_RANGE_FRAMES` in-range PCM frames.
fn audit_expected_audio_streams(
    expected_in_range_tracks: usize,
    in_range_frames_per_stream: &HashMap<u32, usize>,
    failed_audio_streams: usize,
) -> Result<usize, String> {
    if expected_in_range_tracks == 0 {
        return Ok(failed_audio_streams);
    }
    let qualifying_streams = in_range_frames_per_stream
        .values()
        .filter(|&&frames| frames > MIN_EXPECTED_IN_RANGE_FRAMES)
        .count();
    if qualifying_streams == 0 {
        return Err(
            "Media Foundation decoded 0 in-range audio samples from expected active audio tracks."
                .into(),
        );
    }
    let missing_expected_tracks = expected_in_range_tracks.saturating_sub(qualifying_streams);
    Ok(failed_audio_streams.max(missing_expected_tracks))
}

fn downmix_mp4_audio_to_aac_checked(
    src_path: &Path,
    start_secs: f64,
    end_secs: f64,
    bitrate_kbps: u32,
    expected_tracks: usize,
    expected_in_range_tracks: usize,
    cancel_flag: &AtomicBool,
) -> Result<(PreparedAudioTrack, usize), String> {
    let span_secs = (end_secs - start_secs).max(0.05);
    let target_frames = (span_secs * f64::from(EXPORT_AUDIO_SR)).round() as usize;
    let ch = usize::from(EXPORT_AUDIO_CH);

    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_inited = com_hr.is_ok();
    if com_hr.is_err() && com_hr != RPC_E_CHANGED_MODE {
        return Err(format!("CoInitializeEx(audio): {com_hr:?}"));
    }
    if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
        if com_inited {
            unsafe { CoUninitialize() };
        }
        return Err(format!("MFStartup(audio): {err}"));
    }

    let res = decode_and_mix_audio_tracks_mf(
        src_path,
        start_secs,
        end_secs,
        target_frames,
        ch,
        bitrate_kbps,
        expected_tracks,
        expected_in_range_tracks,
        cancel_flag,
    );

    unsafe {
        let _ = MFShutdown();
        if com_inited {
            CoUninitialize();
        }
    }
    res
}

#[allow(clippy::too_many_arguments)]
fn decode_and_mix_audio_tracks_mf(
    src_path: &Path,
    start_secs: f64,
    end_secs: f64,
    target_frames: usize,
    ch: usize,
    bitrate_kbps: u32,
    expected_tracks: usize,
    expected_in_range_tracks: usize,
    cancel_flag: &AtomicBool,
) -> Result<(PreparedAudioTrack, usize), String> {
    let wide: Vec<u16> = OsStr::new(src_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let reader: IMFSourceReader =
        unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None) }
            .map_err(|e| format!("MFCreateSourceReaderFromURL(audio): {e}"))?;

    // Deselect everything first, then selectively enable EVERY audio stream (`SystemSound`, `Microphone`, etc.).
    let _ = unsafe { reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false) };

    let mut audio_stream_indices: Vec<u32> = Vec::new();
    let mut failed_audio_streams: usize = 0;
    for stream_idx in 0..16_u32 {
        match unsafe { reader.GetNativeMediaType(stream_idx, 0) } {
            Ok(mt) => {
                if let Ok(major) = unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) }
                    && major == MFMediaType_Audio
                {
                    let pcm_mt = build_pcm_48k_stereo_media_type()?;
                    match unsafe { reader.SetCurrentMediaType(stream_idx, None, &pcm_mt) } {
                        Ok(()) => match unsafe { reader.SetStreamSelection(stream_idx, true) } {
                            Ok(()) => {
                                audio_stream_indices.push(stream_idx);
                            }
                            Err(err) => {
                                failed_audio_streams += 1;
                                warn!(
                                    stream_idx,
                                    error = %err,
                                    "failed to select audio stream for downmix; skipping track"
                                );
                            }
                        },
                        Err(err) => {
                            failed_audio_streams += 1;
                            warn!(
                                stream_idx,
                                error = %err,
                                "failed to configure 48 kHz stereo PCM on audio stream; skipping track"
                            );
                        }
                    }
                }
            }
            Err(err) if err.code() == MF_E_INVALIDSTREAMNUMBER => break,
            Err(_) => continue,
        }
    }

    if audio_stream_indices.is_empty() {
        if expected_tracks > 0 || failed_audio_streams > 0 {
            return Err(format!(
                "Failed to decode audio from clip ({expected_tracks} expected track(s), {failed_audio_streams} failed to initialize) — refusing to export a silent copy."
            ));
        }
        let cfg = replay_core::AudioCodecConfig::aac_lc(
            EXPORT_AUDIO_SR,
            EXPORT_AUDIO_CH,
            bitrate_kbps * 1_000,
        );
        let track = PreparedAudioTrack::from_aac_frames("SoundHandler", cfg, Vec::new())
            .map_err(|e| e.to_string())?;
        return Ok((track, 0));
    }

    let dropped_config_tracks =
        failed_audio_streams.max(expected_tracks.saturating_sub(audio_stream_indices.len()));

    // Seek slightly before `start_secs` (0.25 s) so AAC decoders warm up cleanly before exact trim.
    let seek_secs = (start_secs - 0.25).max(0.0);
    if seek_secs > 0.01 {
        let _ = crate::transcode::seek_reader_hns(
            &reader,
            (seek_secs * HNS_PER_SECOND as f64).round() as i64,
        );
    }

    // Stream-mix into bounded rolling 4096-frame PCM scratch blocks (capped at
    // `MAX_BUFFERED_MIX_BLOCKS` = ~2 MiB worst-case PCM scratch even on skewed streams) and flush
    // completed blocks into `NativeAacEncoder`. Compressed output AAC packets accumulate until mux.
    // Note: `rusty_aac` already produces `priming_samples() == 1024` (1 packet) of internal MDCT
    // priming, so slice strictly `[start_frame_abs .. start_frame_abs + target_frames)` without
    // extra leading silence and drop 1 leading priming packet at finish for exact 0-ms alignment.
    let start_frame_abs = (start_secs * f64::from(EXPORT_AUDIO_SR)).round() as i64;
    let buf_start_abs = start_frame_abs;
    let total_buf_frames = target_frames;
    let total_blocks = total_buf_frames.div_ceil(MIX_BLOCK_FRAMES);

    let enc = NativeAacEncoder::new(EXPORT_AUDIO_SR, EXPORT_AUDIO_CH, bitrate_kbps)
        .map_err(|e| format!("NativeAacEncoder init: {e}"))?;
    let mut flusher = AacMixFlusher {
        enc,
        ch,
        total_buf_frames,
        total_blocks,
        next_flush_block: 0,
        silence_block: vec![0.0_f32; MIX_BLOCK_FRAMES * ch],
        pcm_i16_bytes: Vec::with_capacity(MIX_BLOCK_FRAMES * ch * 2),
        packets: Vec::with_capacity((target_frames / 1024) + 8),
        frame_cursor: 0,
    };

    let mix_window = MixWindow {
        start_frame_abs,
        buf_start_abs,
        total_buf_frames,
        ch,
    };
    let mut blocks: BTreeMap<usize, Vec<f32>> = BTreeMap::new();
    let mut block_pool: Vec<Vec<f32>> = Vec::new();
    let mut in_range_frames_per_stream: HashMap<u32, usize> = HashMap::new();
    let mut logged_skew_flush = false;

    let mut ended_streams: HashMap<u32, bool> =
        audio_stream_indices.iter().map(|&s| (s, false)).collect();
    let mut stream_frontier: HashMap<u32, usize> =
        audio_stream_indices.iter().map(|&s| (s, 0_usize)).collect();
    let end_limit_hns = ((end_secs + 0.15) * HNS_PER_SECOND as f64).round() as i64;

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err("Export cancelled.".into());
        }
        if ended_streams.values().all(|&done| done) {
            break;
        }

        let mut actual_stream = 0_u32;
        let mut flags = 0_u32;
        let mut ts_hns = 0_i64;
        let mut sample_opt = None;
        unsafe {
            reader.ReadSample(
                MF_SOURCE_READER_ANY_STREAM.0 as u32,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut ts_hns),
                Some(&mut sample_opt),
            )
        }
        .map_err(|e| format!("ReadSample(audio): {e}"))?;

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            if let Some(slot) = ended_streams.get_mut(&actual_stream) {
                *slot = true;
                stream_frontier.insert(actual_stream, total_buf_frames);
            } else {
                break;
            }
        } else if (flags & (MF_SOURCE_READERF_STREAMTICK.0 as u32)) != 0 {
            // Stream tick signals a gap in `actual_stream` up to `ts_hns`; advance its frontier so
            // earlier mixed blocks flush cleanly instead of accumulating PCM scratch memory.
            let tick_abs = ((i128::from(ts_hns) * i128::from(EXPORT_AUDIO_SR))
                / i128::from(HNS_PER_SECOND)) as i64;
            let tick_rel = (tick_abs - buf_start_abs).clamp(0, total_buf_frames as i64) as usize;
            if let Some(f) = stream_frontier.get_mut(&actual_stream) {
                *f = (*f).max(tick_rel);
            }
        } else if ts_hns > end_limit_hns {
            if let Some(slot) = ended_streams.get_mut(&actual_stream) {
                *slot = true;
                stream_frontier.insert(actual_stream, total_buf_frames);
            }
        } else if let Some(sample) = sample_opt {
            let buf = unsafe { sample.ConvertToContiguousBuffer() }
                .map_err(|e| format!("Audio sample ConvertToContiguousBuffer failed: {e}"))?;
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0_u32;
            unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }
                .map_err(|e| format!("Audio buffer Lock failed: {e}"))?;
            if !ptr.is_null() && len >= (ch * 2) as u32 {
                let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
                let sample_frames = bytes.len() / (ch * 2);
                let sample_start_abs = ((i128::from(ts_hns) * i128::from(EXPORT_AUDIO_SR))
                    / i128::from(HNS_PER_SECOND)) as i64;
                let sample_end_rel = (sample_start_abs + sample_frames as i64 - buf_start_abs)
                    .clamp(0, total_buf_frames as i64)
                    as usize;
                if let Some(f) = stream_frontier.get_mut(&actual_stream) {
                    *f = (*f).max(sample_end_rel);
                }
                let stream_in_range_written = mix_window.mix_pcm_i16_packet(
                    bytes,
                    sample_start_abs,
                    flusher.next_flush_block,
                    &mut blocks,
                    &mut block_pool,
                );
                if stream_in_range_written > 0 {
                    *in_range_frames_per_stream.entry(actual_stream).or_insert(0) +=
                        stream_in_range_written;
                }
            }
            unsafe {
                let _ = buf.Unlock();
            }
        }

        // Flush any blocks that every active audio stream has safely moved past, AND enforce the
        // hard `MAX_BUFFERED_MIX_BLOCKS` rolling PCM cap ONLY across streams that are STILL ACTIVE
        // (never letting an early-EOS track pull `max_active_frontier` to `total_buf_frames` and
        // flush the remaining track as silence!).
        let min_frontier = stream_frontier
            .values()
            .copied()
            .min()
            .unwrap_or(total_buf_frames);
        let max_active_frontier = stream_frontier
            .iter()
            .filter(|(id, _)| !ended_streams.get(id).copied().unwrap_or(true))
            .map(|(_, &pos)| pos)
            .max()
            .unwrap_or(0);
        let max_frontier_block = max_active_frontier / MIX_BLOCK_FRAMES;
        let forced_flush_target = max_frontier_block.saturating_sub(MAX_BUFFERED_MIX_BLOCKS);
        if forced_flush_target > flusher.next_flush_block && !logged_skew_flush {
            logged_skew_flush = true;
            warn!(
                next_flush_block = flusher.next_flush_block,
                forced_flush_target,
                max_blocks = MAX_BUFFERED_MIX_BLOCKS,
                "audio stream skew exceeded bounded mix window; force-flushing oldest PCM scratch blocks"
            );
        }
        flusher.flush_blocks(
            &mut blocks,
            &mut block_pool,
            Some((min_frontier, forced_flush_target)),
        )?;
    }

    let dropped_audio_tracks = audit_expected_audio_streams(
        expected_in_range_tracks,
        &in_range_frames_per_stream,
        dropped_config_tracks,
    )?;

    // Flush remaining blocks up to `total_buf_frames`.
    flusher.flush_blocks(&mut blocks, &mut block_pool, None)?;

    let track = finish_streaming_aac_track(
        flusher.enc,
        EXPORT_AUDIO_SR,
        ch,
        flusher.frame_cursor,
        target_frames,
        1,
        flusher.packets,
    )?;
    Ok((track, dropped_audio_tracks))
}

struct MixWindow {
    start_frame_abs: i64,
    buf_start_abs: i64,
    total_buf_frames: usize,
    ch: usize,
}

fn take_mix_block(pool: &mut Vec<Vec<f32>>, needed_samples: usize) -> Vec<f32> {
    if let Some(mut buf) = pool.pop() {
        buf.clear();
        buf.resize(needed_samples, 0.0);
        buf
    } else {
        vec![0.0_f32; needed_samples]
    }
}

fn recycle_mix_block(pool: &mut Vec<Vec<f32>>, buf: Vec<f32>) {
    if pool.len() < MAX_BUFFERED_MIX_BLOCKS {
        pool.push(buf);
    }
}

impl MixWindow {
    /// Accumulate one decoded interleaved `i16` PCM packet into `MIX_BLOCK_FRAMES`-sized scratch
    /// blocks using one `BTreeMap::entry` lookup per contiguous block run.
    fn mix_pcm_i16_packet(
        &self,
        bytes: &[u8],
        sample_start_abs: i64,
        next_flush_block: usize,
        blocks: &mut BTreeMap<usize, Vec<f32>>,
        block_pool: &mut Vec<Vec<f32>>,
    ) -> usize {
        const INV_I16: f32 = 1.0 / 32768.0;
        let frame_bytes = self.ch * 2;
        let sample_frames = bytes.len() / frame_bytes;
        if sample_frames == 0 || self.total_buf_frames == 0 {
            return 0;
        }

        // Strictly exclude any source audio sample before `start_secs` as well as late samples
        // behind the already-flushed block frontier, and stop at `total_buf_frames`.
        let min_abs = self
            .start_frame_abs
            .max(self.buf_start_abs + (next_flush_block * MIX_BLOCK_FRAMES) as i64);
        let max_abs = self.buf_start_abs + self.total_buf_frames as i64;
        let pkt_end = sample_start_abs + sample_frames as i64;
        let clamped_start = sample_start_abs.max(min_abs);
        let clamped_end = pkt_end.min(max_abs);
        if clamped_start >= clamped_end {
            return 0;
        }

        let mut f_i = (clamped_start - sample_start_abs) as usize;
        let mut dst_u = (clamped_start - self.buf_start_abs) as usize;
        let mut rem = (clamped_end - clamped_start) as usize;
        let written = rem;

        while rem > 0 {
            let blk_idx = dst_u / MIX_BLOCK_FRAMES;
            let in_blk = dst_u - blk_idx * MIX_BLOCK_FRAMES;
            let run_frames = rem.min(MIX_BLOCK_FRAMES - in_blk);
            let blk_len_frames =
                (self.total_buf_frames - blk_idx * MIX_BLOCK_FRAMES).min(MIX_BLOCK_FRAMES);
            let needed_samples = blk_len_frames * self.ch;
            let blk = blocks
                .entry(blk_idx)
                .or_insert_with(|| take_mix_block(block_pool, needed_samples));

            let src_bytes = &bytes[f_i * frame_bytes..(f_i + run_frames) * frame_bytes];
            let (src_chunks, _) = src_bytes.as_chunks::<2>();
            let dst_samples = &mut blk[in_blk * self.ch..(in_blk + run_frames) * self.ch];
            for (dst, &src) in dst_samples.iter_mut().zip(src_chunks) {
                let v = f32::from(i16::from_le_bytes(src)) * INV_I16;
                *dst += v;
            }

            f_i += run_frames;
            dst_u += run_frames;
            rem -= run_frames;
        }
        written
    }
}

struct AacMixFlusher {
    enc: NativeAacEncoder,
    ch: usize,
    total_buf_frames: usize,
    total_blocks: usize,
    next_flush_block: usize,
    silence_block: Vec<f32>,
    pcm_i16_bytes: Vec<u8>,
    packets: Vec<EncodedAudioPacket>,
    frame_cursor: usize,
}

impl AacMixFlusher {
    fn flush_blocks(
        &mut self,
        blocks: &mut BTreeMap<usize, Vec<f32>>,
        block_pool: &mut Vec<Vec<f32>>,
        stop_gate: Option<(usize, usize)>,
    ) -> Result<(), String> {
        while self.next_flush_block < self.total_blocks {
            let block_end_frame =
                ((self.next_flush_block + 1) * MIX_BLOCK_FRAMES).min(self.total_buf_frames);
            if let Some((min_frontier, forced_flush_target)) = stop_gate
                && min_frontier < block_end_frame
                && self.next_flush_block >= forced_flush_target
            {
                break;
            }
            let blk_frames = block_end_frame - self.next_flush_block * MIX_BLOCK_FRAMES;
            let popped = blocks.remove(&self.next_flush_block);
            let samples = popped.as_deref().unwrap_or(&self.silence_block);
            let enc_res = encode_f32_chunk_into_aac(
                &mut self.enc,
                &samples[..blk_frames * self.ch],
                EXPORT_AUDIO_SR,
                self.ch,
                &mut self.frame_cursor,
                &mut self.pcm_i16_bytes,
                &mut self.packets,
            );
            if let Some(buf) = popped {
                recycle_mix_block(block_pool, buf);
            }
            enc_res?;
            self.next_flush_block += 1;
        }
        Ok(())
    }
}

fn build_pcm_48k_stereo_media_type()
-> Result<windows::Win32::Media::MediaFoundation::IMFMediaType, String> {
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType(PCM): {e}"))?;
    let block_align = u32::from(EXPORT_AUDIO_CH) * 2;
    let avg_bytes = EXPORT_AUDIO_SR * block_align;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .and_then(|()| mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(EXPORT_AUDIO_CH)))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, EXPORT_AUDIO_SR))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes))
    }
    .map_err(|e| format!("Set*(PCM audio type): {e}"))?;
    Ok(mt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_limiter_preserves_normal_levels_and_prevents_clipping() {
        assert!((soft_limit_sample(0.5) - 0.5).abs() < 1e-6);
        assert!((soft_limit_sample(-0.85) + 0.85).abs() < 1e-6);
        let hot = soft_limit_sample(2.0);
        assert!(hot > 0.90 && hot < 1.0);
        let neg = soft_limit_sample(-2.0);
        assert!(neg < -0.90 && neg > -1.0);
    }

    #[test]
    fn pcm_source_seam_encodes_valid_aac_track() {
        struct SinePcm {
            remaining: usize,
            phase: f32,
        }
        impl PcmSource for SinePcm {
            fn sample_rate(&self) -> u32 {
                48_000
            }
            fn channels(&self) -> u16 {
                2
            }
            fn read_interleaved_f32(&mut self, out: &mut [f32]) -> Result<usize, String> {
                let frames = (out.len() / 2).min(self.remaining);
                for i in 0..frames {
                    let v = (self.phase * 0.05).sin() * 0.25;
                    out[i * 2] = v;
                    out[i * 2 + 1] = v;
                    self.phase += 1.0;
                }
                self.remaining -= frames;
                Ok(frames * 2)
            }
        }
        let mut src = SinePcm {
            remaining: 48_000,
            phase: 0.0,
        };
        let cancel = AtomicBool::new(false);
        let track = encode_pcm_source_to_aac(&mut src, 128, &cancel).expect("encode_pcm_source");
        assert!(track.sample_count() >= 45 && track.sample_count() <= 49);
        assert!(track.payload_bytes() > 8_000);
    }

    #[test]
    fn downmix_errors_instead_of_emitting_silent_track_when_probe_expects_audio() {
        use replay_core::{AvcCodecConfig, EncodedVideoPacket, VideoCodecConfig};
        use replay_mux::{Mp4AudioTrackInfo, write_encoded_video_with_prepared_audio_mp4_file};
        use std::sync::Arc;

        // Build a valid video-only MP4 on disk, then pass a probe declaring 1 audio track to
        // verify `prepare_export_audio` fails loudly instead of silently outputting a mute file.
        let dir = std::env::temp_dir().join(format!("wisp-audio-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let vid_only = dir.join("video_only.mp4");

        let avc = VideoCodecConfig::Avc(AvcCodecConfig {
            width: 320,
            height: 240,
            fps: 30,
            sps: vec![0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        });
        let pkts = vec![EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(0),
            dts_hns: QpcTimestamp::from_hns(0),
            duration_hns: HNS_PER_SECOND / 30,
            is_keyframe: true,
            data: Arc::from([0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01]),
        }];
        write_encoded_video_with_prepared_audio_mp4_file(&vid_only, &avc, &pkts, &[])
            .expect("write video-only mp4");

        let mut probe = replay_mux::probe_mp4_info(&vid_only).expect("probe video-only");
        probe.audio_tracks.push(Mp4AudioTrackInfo {
            index: 0,
            label: "SystemSound".into(),
            sample_rate: 48_000,
            channels: 2,
            bitrate_bps: 192_000,
            payload_bytes: 24_000,
            sample_count: 47,
            duration_secs: 1.0,
            tkhd_flags: 0x03,
            alternate_group: 0,
        });

        let cancel = AtomicBool::new(false);
        let res = prepare_export_audio(
            &vid_only,
            &probe,
            0.0,
            1.0,
            10,
            AudioExportPlan::DownmixAac { bitrate_kbps: 128 },
            &cancel,
        );
        assert!(
            res.is_err(),
            "must error instead of silently returning empty audio when clip has expected audio tracks"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn dummy_avc_10fps_packets(
        frame_count: i64,
    ) -> (
        replay_core::AvcCodecConfig,
        Vec<replay_core::EncodedVideoPacket>,
    ) {
        use std::sync::Arc;

        let avc = replay_core::AvcCodecConfig {
            width: 320,
            height: 240,
            fps: 10,
            sps: vec![0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40, 0x50, 0x05, 0xBB],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
        };
        let frame_hns = HNS_PER_SECOND / 10;
        let v_pkts = (0..frame_count)
            .map(|i| replay_core::EncodedVideoPacket {
                pts_hns: QpcTimestamp::from_hns(i * frame_hns),
                dts_hns: QpcTimestamp::from_hns(i * frame_hns),
                duration_hns: frame_hns,
                is_keyframe: i % 10 == 0,
                data: Arc::from([
                    0,
                    0,
                    0,
                    1,
                    if i % 10 == 0 { 0x65 } else { 0x41 },
                    0x88,
                    0x84,
                    0x01,
                ]),
            })
            .collect();
        (avc, v_pkts)
    }

    fn encode_test_1khz_aac_track(
        total_frames: usize,
        tone_range: std::ops::Range<usize>,
    ) -> (replay_core::AudioCodecConfig, Vec<EncodedAudioPacket>) {
        let mut pcm = vec![0_u8; total_frames * 4];
        for f in tone_range {
            let phase = (f as f32) * 2.0 * std::f32::consts::PI * 1000.0 / 48_000.0;
            let s = (phase.sin() * 0.70 * 32767.0).round() as i16;
            let b = s.to_le_bytes();
            let off = f * 4;
            pcm[off] = b[0];
            pcm[off + 1] = b[1];
            pcm[off + 2] = b[0];
            pcm[off + 3] = b[1];
        }
        let duration_hns =
            ((total_frames as i128 * i128::from(HNS_PER_SECOND)) / 48_000_i128) as i64;
        let mut enc = NativeAacEncoder::new(48_000, 2, 128).unwrap();
        let mut pkts = Vec::new();
        enc.encode_pcm(&pcm, QpcTimestamp::from_hns(0), duration_hns, &mut pkts)
            .unwrap();
        enc.finish(&mut pkts).unwrap();
        (enc.codec_config(), pkts)
    }

    fn find_first_10ms_impulse_secs_mf(mp4_path: &Path, rms_threshold: f32) -> Option<f64> {
        use windows::Win32::Media::MediaFoundation::MF_SOURCE_READER_FIRST_AUDIO_STREAM;

        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.expect("MFStartup");
        let wide: Vec<u16> = OsStr::new(mp4_path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let reader = unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None) }.unwrap();
        let aud_idx = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
        let pcm_mt = build_pcm_48k_stereo_media_type().unwrap();
        unsafe {
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
            reader.SetCurrentMediaType(aud_idx, None, &pcm_mt).unwrap();
            reader.SetStreamSelection(aud_idx, true).unwrap();
        }
        let mut samples_l: Vec<f32> = Vec::new();
        loop {
            let mut flags = 0_u32;
            let mut ts = 0_i64;
            let mut sample_opt = None;
            unsafe {
                reader
                    .ReadSample(
                        aud_idx,
                        0,
                        None,
                        Some(&mut flags),
                        Some(&mut ts),
                        Some(&mut sample_opt),
                    )
                    .unwrap();
            }
            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                break;
            }
            let Some(sample) = sample_opt else { continue };
            let buf = unsafe { sample.ConvertToContiguousBuffer() }.unwrap();
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut len = 0_u32;
            unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }.unwrap();
            let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
            for f in bytes.as_chunks::<4>().0 {
                samples_l.push(i16::from_le_bytes([f[0], f[1]]) as f32 / 32768.0);
            }
            unsafe {
                let _ = buf.Unlock();
            }
        }
        drop(reader);
        unsafe {
            let _ = MFShutdown();
        }

        let win = 480_usize; // 10 ms @ 48 kHz
        samples_l
            .chunks_exact(win)
            .enumerate()
            .find(|(_, chunk)| {
                let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / win as f32).sqrt();
                rms >= rms_threshold
            })
            .map(|(i, _)| (i * win) as f64 / 48_000.0)
    }

    #[test]
    fn unequal_duration_dual_track_early_mic_eos_preserves_long_system_audio() {
        use replay_core::VideoCodecConfig;
        use replay_mux::{
            NamedAudioTrackInput, write_av_mp4_tracks_file,
            write_encoded_video_with_prepared_audio_mp4_file,
        };

        // Regression test for H9: an 8.0 s clip (> 5.5 s `MAX_BUFFERED_MIX_BLOCKS` window!) where
        // Track 2 (`Microphone`) ends early at 0.3 s while Track 1 (`SystemSound`) runs the full
        // 8.0 s with a loud 1 kHz impulse burst at `t = 2.0 s .. 2.3 s`. Previously, Track 2's EOS
        // pulled `max_frontier` to 8.0 s and prematurely flushed 0..2.5 s as silence, erasing the
        // 2.0 s impulse on Track 1!
        let dir = std::env::temp_dir().join(format!("wisp-audio-eos-h9-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src_mp4 = dir.join("unequal_tracks.mp4");
        let out_mp4 = dir.join("downmixed.mp4");

        let (avc, v_pkts) = dummy_avc_10fps_packets(80);
        // Track 1 (`SystemSound`): 8.0 s with loud 1 kHz tone burst at `t = 2.0 s .. 2.3 s`.
        let (sys_cfg, sys_pkts) =
            encode_test_1khz_aac_track(48_000 * 8, (48_000 * 2)..(48_000 * 23 / 10));
        // Track 2 (`Microphone`): short 0.3 s track that hits EOS immediately.
        let (mic_cfg, mic_pkts) = encode_test_1khz_aac_track(48_000 * 3 / 10, 0..0);

        write_av_mp4_tracks_file(
            &src_mp4,
            &avc,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "SystemSound",
                    config: &sys_cfg,
                    packets: &sys_pkts,
                },
                NamedAudioTrackInput {
                    label: "Microphone",
                    config: &mic_cfg,
                    packets: &mic_pkts,
                },
            ],
        )
        .expect("write unequal tracks mp4");

        let probe = replay_mux::probe_mp4_info(&src_mp4).expect("probe unequal tracks");
        let cancel = AtomicBool::new(false);
        let prepared = prepare_export_audio(
            &src_mp4,
            &probe,
            0.0,
            8.0,
            10,
            AudioExportPlan::DownmixAac { bitrate_kbps: 128 },
            &cancel,
        )
        .expect("downmix unequal tracks");
        assert_eq!(prepared.tracks.len(), 1);
        assert_eq!(prepared.dropped_audio_tracks, 0);

        // Mux downmixed track and decode PCM via MF to verify the 2.0 s impulse survived intact!
        write_encoded_video_with_prepared_audio_mp4_file(
            &out_mp4,
            &VideoCodecConfig::Avc(avc),
            &v_pkts,
            &prepared.tracks,
        )
        .expect("mux downmixed");

        let impulse_secs = find_first_10ms_impulse_secs_mf(&out_mp4, 0.15)
            .expect("1 kHz impulse at 2.0 s on long SystemSound track must survive early Mic EOS!");
        assert!(
            (impulse_secs - 2.0).abs() < 0.08,
            "impulse on longer track landed at {impulse_secs:.3}s (expected ~2.00s)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_audit_catches_missing_expected_track_despite_short_mic_and_reordered_streams() {
        // Track A (long SystemSound) is expected in range; Track B (short Mic tail contributing
        // 24 ms = 1,152 frames <= 50 ms threshold) is NOT expected. Track B producing 1,152 frames
        // MUST NOT mask Track A producing 0 frames, regardless of MF stream index numbering!
        let mut decoded: HashMap<u32, usize> = HashMap::new();
        decoded.insert(0, 1_152); // 24 ms on short mic track only

        // 1 expected track, 0 streams exceeding 50 ms -> must error loudly.
        assert!(audit_expected_audio_streams(1, &decoded, 0).is_err());

        // 2 expected tracks: one stream succeeded (72,000 frames), one expected track failed (0),
        // and short mic contributed 24 ms (1,152 frames) -> must report 1 dropped track.
        decoded.insert(2, 72_000);
        let dropped = audit_expected_audio_streams(2, &decoded, 0)
            .expect("partial mix with one surviving expected track");
        assert_eq!(dropped, 1);

        // 1 expected track when MF enumerates the short track as stream 0 (0 frames) and the long
        // track as stream 1 (72,000 frames) -> reversed order must still succeed with 0 dropped!
        let mut reversed: HashMap<u32, usize> = HashMap::new();
        reversed.insert(1, 72_000);
        assert_eq!(audit_expected_audio_streams(1, &reversed, 0).unwrap(), 0);
    }

    #[test]
    fn unequal_duration_dual_track_trim_succeeds_in_both_moov_track_orders() {
        use replay_core::VideoCodecConfig;
        use replay_mux::{
            NamedAudioTrackInput, write_av_mp4_tracks_file,
            write_encoded_video_with_prepared_audio_mp4_file,
        };

        // Real Windows MF `IMFSourceReader` enumerates MP4 audio streams in reverse of `moov`
        // order on Windows 11. Build TWO real dual-track MP4s (4.0 s long track with a 1 kHz tone
        // at 2.5..2.8 s + 1.0 s short track) in BOTH `moov` orders (`[Long, Short]` and
        // `[Short, Long]`), trim to `[2.0, 3.5]`, and verify BOTH succeed with 0 dropped tracks
        // and preserve the 2.5 s impulse at ~0.5 s in the output!
        let dir = std::env::temp_dir().join(format!("wisp-audio-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (avc, v_pkts) = dummy_avc_10fps_packets(40);
        // Long track (4.0 s) with loud 1 kHz tone burst at `t = 2.5 .. 2.8 s`.
        let (long_cfg, long_pkts) =
            encode_test_1khz_aac_track(48_000 * 4, (48_000 * 25 / 10)..(48_000 * 28 / 10));
        // Short track (1.0 s) ending well before cut IN (`2.0 s`).
        let (short_cfg, short_pkts) = encode_test_1khz_aac_track(48_000, 0..0);

        for (tag, long_first) in [("long_first", true), ("short_first", false)] {
            let src_mp4 = dir.join(format!("src_{tag}.mp4"));
            let out_mp4 = dir.join(format!("out_{tag}.mp4"));
            let tracks = if long_first {
                [
                    NamedAudioTrackInput {
                        label: "SystemSound",
                        config: &long_cfg,
                        packets: &long_pkts,
                    },
                    NamedAudioTrackInput {
                        label: "Microphone",
                        config: &short_cfg,
                        packets: &short_pkts,
                    },
                ]
            } else {
                [
                    NamedAudioTrackInput {
                        label: "Microphone",
                        config: &short_cfg,
                        packets: &short_pkts,
                    },
                    NamedAudioTrackInput {
                        label: "SystemSound",
                        config: &long_cfg,
                        packets: &long_pkts,
                    },
                ]
            };
            write_av_mp4_tracks_file(&src_mp4, &avc, &v_pkts, &tracks).expect("write test mp4");

            let probe = replay_mux::probe_mp4_info(&src_mp4).expect("probe test mp4");
            let cancel = AtomicBool::new(false);
            let prepared = prepare_export_audio(
                &src_mp4,
                &probe,
                2.0,
                3.5,
                10,
                AudioExportPlan::DownmixAac { bitrate_kbps: 128 },
                &cancel,
            )
            .unwrap_or_else(|e| panic!("prepare_export_audio failed for {tag}: {e}"));
            assert_eq!(prepared.tracks.len(), 1, "{tag}: expected 1 mixed track");
            assert_eq!(
                prepared.dropped_audio_tracks, 0,
                "{tag}: expected 0 dropped audio tracks"
            );

            write_encoded_video_with_prepared_audio_mp4_file(
                &out_mp4,
                &VideoCodecConfig::Avc(avc.clone()),
                &v_pkts[..15],
                &prepared.tracks,
            )
            .expect("mux output");

            let impulse_secs = find_first_10ms_impulse_secs_mf(&out_mp4, 0.15)
                .unwrap_or_else(|| panic!("{tag}: 2.5 s tone must survive in [2.0, 3.5] trim"));
            assert!(
                (impulse_secs - 0.5).abs() < 0.08,
                "{tag}: impulse landed at {impulse_secs:.3}s (expected ~0.50s)"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn seven_track_alternate_group_exports_only_master_mix_without_summing_stems() {
        use replay_core::{AvcCodecConfig, EncodedVideoPacket, QpcTimestamp, VideoCodecConfig};
        use replay_mux::write_encoded_video_with_prepared_audio_mp4_file;

        let dir = std::env::temp_dir().join("wisp_export_seven_track_alt_group_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("seven_track.mp4");

        let sr = 48_000_u32;
        let total_frames = 48_000_usize; // 1.0 s
        let make_tone = |freq: f32, amp: f32, label: &str| -> PreparedAudioTrack {
            let mut pcm = Vec::with_capacity(total_frames * 2);
            for i in 0..total_frames {
                let s = (2.0 * std::f32::consts::PI * freq * (i as f32) / sr as f32).sin() * amp;
                pcm.push(s);
                pcm.push(s);
            }
            let t = encode_interleaved_f32_to_aac(&pcm, sr, 2, 192, 1).expect("encode aac");
            let frames: Vec<Vec<u8>> = t.sample_bytes().map(|b| b.to_vec()).collect();
            PreparedAudioTrack::from_aac_frames(label, t.config().clone(), frames).unwrap()
        };

        // Track 0 (`MasterMix`) holds a clean 440 Hz tone at 0.25 amplitude; Tracks 1..6 hold
        // loud 0.90 amplitude stems that MUST NOT be mixed into Discord export!
        let mut tracks = vec![make_tone(440.0, 0.25, "MasterMix")];
        for lbl in [
            "DesktopAll",
            "Game",
            "VoiceChat",
            "Browsers",
            "Music",
            "Microphone",
        ] {
            tracks.push(make_tone(880.0, 0.90, lbl));
        }

        let avc = VideoCodecConfig::Avc(AvcCodecConfig {
            width: 320,
            height: 180,
            fps: 30,
            sps: vec![0x67, 0x42, 0x00, 0x1e],
            pps: vec![0x68, 0xce, 0x3c, 0x80],
        });
        let pkts = vec![EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(0),
            dts_hns: QpcTimestamp::from_hns(0),
            duration_hns: 10_000_000,
            is_keyframe: true,
            data: std::sync::Arc::from([0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01]),
        }];
        write_encoded_video_with_prepared_audio_mp4_file(&src, &avc, &pkts, &tracks)
            .expect("write 7-track mp4");

        let probe = replay_mux::probe_mp4_info(&src).expect("probe 7-track");
        assert_eq!(probe.audio_tracks.len(), 7);
        assert_eq!(alternate_group_master_index(&probe), Some(0));

        // 1. Auto plan on short 1s 10MB clip selects lossless single-track MasterMix copy!
        let cancel = AtomicBool::new(false);
        let auto_res =
            prepare_export_audio(&src, &probe, 0.0, 1.0, 10, AudioExportPlan::Auto, &cancel)
                .expect("auto 7-track audio");
        assert_eq!(auto_res.tracks.len(), 1);
        assert!(!auto_res.was_reencoded);
        assert_eq!(auto_res.tracks[0].label(), "MasterMix");

        // 2. Forced DownmixAac re-encodes ONLY MasterMix (0.25 peak, never summing 0.90 stems!).
        let squeezed = prepare_export_audio(
            &src,
            &probe,
            0.0,
            1.0,
            10,
            AudioExportPlan::DownmixAac { bitrate_kbps: 128 },
            &cancel,
        )
        .expect("reencode 7-track master");
        assert_eq!(squeezed.tracks.len(), 1);
        assert!(squeezed.was_reencoded);
        assert_eq!(squeezed.dropped_audio_tracks, 0);

        let (_, pcm) = NativeAacDecoder::decode_all_stereo(
            squeezed.tracks[0].config(),
            squeezed.tracks[0].sample_bytes(),
        )
        .expect("decode squeezed master");
        let peak = pcm
            .iter()
            .skip(2048)
            .take(40_000)
            .map(|&[l, r]| l.abs().max(r.abs()))
            .fold(0.0_f32, f32::max);
        assert!(
            (0.15..=0.40).contains(&peak),
            "squeezed MasterMix peak {peak:.3} must match single ~0.25 tone (not summed stems)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mix_window_block_run_hoist_and_pool_match_per_sample_reference_bit_exact() {
        let ch = 2_usize;
        let start_frame_abs = 1_500_i64;
        let buf_start_abs = start_frame_abs;
        // 2 full blocks + 777-frame partial final block.
        let total_buf_frames = MIX_BLOCK_FRAMES * 2 + 777;
        let total_blocks = total_buf_frames.div_ceil(MIX_BLOCK_FRAMES);

        let window = MixWindow {
            start_frame_abs,
            buf_start_abs,
            total_buf_frames,
            ch,
        };

        // Construct multi-track packets covering lead-in, block boundaries, late behind flush,
        // and tail overflow past `total_buf_frames`.
        let make_pkt = |seed: usize, frames: usize| -> Vec<u8> {
            let mut out = Vec::with_capacity(frames * ch * 2);
            for i in 0..frames {
                let l = (((seed * 97 + i * 31) % 30_000) as i32 - 15_000) as i16;
                let r = (((seed * 53 + i * 19) % 30_000) as i32 - 15_000) as i16;
                out.extend_from_slice(&l.to_le_bytes());
                out.extend_from_slice(&r.to_le_bytes());
            }
            out
        };

        let events: Vec<(usize, i64, Vec<u8>)> = vec![
            // Lead-in straddling `start_frame_abs` (300 frames before, 724 frames in-range)
            (0, start_frame_abs - 300, make_pkt(1, 1024)),
            // Straddling block 0 -> block 1 boundary (4096)
            (0, start_frame_abs + 3_700, make_pkt(2, 1024)),
            // Second track overlapping same boundary at different phase
            (0, start_frame_abs + 3_950, make_pkt(3, 1500)),
            // Flush block 0 before next events (`next_flush_block = 1`):
            // Late packet straddling flushed block 0 -> live block 1
            (1, start_frame_abs + 3_800, make_pkt(4, 1024)),
            // Completely late packet behind block 1
            (1, start_frame_abs + 100, make_pkt(5, 512)),
            // Straddling block 1 -> partial block 2 and overflowing past `total_buf_frames`
            (
                1,
                start_frame_abs + (MIX_BLOCK_FRAMES * 2 - 200) as i64,
                make_pkt(6, 1500),
            ),
        ];

        let mut fast_blocks: BTreeMap<usize, Vec<f32>> = BTreeMap::new();
        let mut ref_blocks: BTreeMap<usize, Vec<f32>> = BTreeMap::new();
        let mut pool: Vec<Vec<f32>> = Vec::new();
        let mut flushed_fast: Vec<Vec<f32>> = Vec::new();
        let mut flushed_ref: Vec<Vec<f32>> = Vec::new();
        let mut flushed_up_to = 0_usize;

        for (next_flush, sample_start_abs, bytes) in &events {
            while flushed_up_to < *next_flush {
                if let Some(buf) = fast_blocks.remove(&flushed_up_to) {
                    flushed_fast.push(buf.clone());
                    recycle_mix_block(&mut pool, buf);
                }
                if let Some(buf) = ref_blocks.remove(&flushed_up_to) {
                    flushed_ref.push(buf);
                }
                flushed_up_to += 1;
            }

            let fast_written = window.mix_pcm_i16_packet(
                bytes,
                *sample_start_abs,
                *next_flush,
                &mut fast_blocks,
                &mut pool,
            );

            // Reference per-sample accumulation matching original implementation.
            const INV_I16: f32 = 1.0 / 32768.0;
            let sample_frames = bytes.len() / (ch * 2);
            let mut ref_written = 0_usize;
            for f_i in 0..sample_frames {
                let abs_f = *sample_start_abs + f_i as i64;
                if abs_f < start_frame_abs {
                    continue;
                }
                let dst_u = (abs_f - buf_start_abs) as usize;
                if dst_u >= total_buf_frames {
                    break;
                }
                let blk_idx = dst_u / MIX_BLOCK_FRAMES;
                if blk_idx < *next_flush {
                    continue;
                }
                let blk_len_frames =
                    (total_buf_frames - blk_idx * MIX_BLOCK_FRAMES).min(MIX_BLOCK_FRAMES);
                let blk = ref_blocks
                    .entry(blk_idx)
                    .or_insert_with(|| vec![0.0_f32; blk_len_frames * ch]);
                let in_blk = dst_u - blk_idx * MIX_BLOCK_FRAMES;
                let s_off = f_i * ch * 2;
                let d_off = in_blk * ch;
                for c in 0..ch {
                    let v = f32::from(i16::from_le_bytes([
                        bytes[s_off + c * 2],
                        bytes[s_off + c * 2 + 1],
                    ])) * INV_I16;
                    blk[d_off + c] += v;
                }
                ref_written += 1;
            }
            assert_eq!(fast_written, ref_written);
        }

        // Pool must have been reused when block 2 was allocated after block 0 was recycled.
        assert!(
            pool.is_empty(),
            "recycled block 0 should have been reused by block 2"
        );

        for blk_idx in flushed_up_to..total_blocks {
            if let Some(buf) = fast_blocks.remove(&blk_idx) {
                flushed_fast.push(buf);
            }
            if let Some(buf) = ref_blocks.remove(&blk_idx) {
                flushed_ref.push(buf);
            }
        }
        assert_eq!(flushed_fast.len(), flushed_ref.len());
        for (idx, (fast, reference)) in flushed_fast.iter().zip(&flushed_ref).enumerate() {
            assert_eq!(fast.len(), reference.len(), "block {idx} length mismatch");
            for (s_i, (&a, &b)) in fast.iter().zip(reference).enumerate() {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "bit-exact mismatch at block {idx} sample {s_i}: {a} vs {b}"
                );
            }
        }
    }
}
