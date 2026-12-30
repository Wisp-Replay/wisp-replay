//! Pure-Rust Phase 3 (`P3-03`) post-save multi-track clip remixer & live WASAPI audition engine.
//!
//! Decodes saved AAC-LC audio tracks directly via `rusty_aac` (`NativeAacDecoder`), mixes only
//! validated non-overlapping stems with per-track volume (`0%..=200%`), Mute/Solo, and a
//! transparent soft-knee limiter, re-encodes a single flattened `"Remix"` AAC-LC stream via
//! `NativeAacEncoder`, and copies H.264 / HEVC / AV1 video packets bit-for-bit via `replay-mux`
//! — zero `mfplat.dll`, zero external FFmpeg, and strictly non-destructive to the original MP4.

use std::collections::{HashMap, VecDeque};
use std::f64::consts::{PI, SQRT_2};
use std::fs::{self, File};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use replay_audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, ContinuousResampler};
use replay_core::routing_matrix::soft_limit_sample;
use replay_core::{
    AudioTrackCategory, CaptureManifest, ClipAudioTrackInfo, ClipAudioWaveforms, ClipRemixProbe,
    ClipRemixRequest, ClipRemixSummary, EncodedAudioPacket, HNS_PER_SECOND, LiveMixMeterSnapshot,
    QpcTimestamp, RemixMasterSettings, RemixMixConfig, RemixNormalizeMode, RemixPlanError,
    RemixTrackGain, SelectiveRemixRequest, TrackMeterLevel, TrackWaveformData,
    audio_manifest_sidecar_path, compute_remix_normalize_gain, find_audio_manifest_sidecar_path,
    unique_derived_clip_path, validate_selective_remix_plan, write_bytes_atomic,
};
use replay_encode::{NativeAacDecoder, NativeAacEncoder, clamp_aac_bitrate_kbps};
use replay_export::PcmSource;
use replay_mux::{
    Mp4AudioTrackStream, NamedAudioTrackInput, PreparedAudioTrack, estimate_trimmed_mp4_size,
    open_mp4_audio_track_streams, paths_refer_to_same_file, probe_mp4_audio_tracks,
    remux_mp4_with_audio, rewrite_mp4_with_new_audio_tracks,
};

const REMIX_LIMITER_CEILING: f32 = 0.995;
const SAMPLE_RATE_F32: f32 = AUDIO_SAMPLE_RATE as f32;
const SAMPLE_RATE_F64: f64 = AUDIO_SAMPLE_RATE as f64;
const DUCK_HOLD_SAMPLES: u32 = (AUDIO_SAMPLE_RATE * 120) / 1000;
const GATE_HOLD_SAMPLES: u32 = (AUDIO_SAMPLE_RATE * 90) / 1000;

const AAC_FRAME_SAMPLES: usize = 1024;
const AAC_FRAME_DURATION_HNS: i64 = (AAC_FRAME_SAMPLES as i64 * HNS_PER_SECOND) / 48_000;
/// Preceding AAC-LC packets decoded and discarded on random-access seek so MDCT overlap-add
/// converges before emitting target samples.
const AAC_SEEK_PREROLL_PACKETS: usize = 2;
/// Small forward jumps (`<= 4096` frames / ~85 ms) advance through the live decoder without
/// resetting MDCT state.
const AAC_FORWARD_SKIP_NO_RESET_FRAMES: usize = 4096;

/// Load optional [`CaptureManifest`] sidecar (`.wisp/audio/<stem>.audio.json`, with legacy
/// root `<clip>.audio.json` fallback) if present for `clip_path`.
#[must_use]
pub fn load_audio_manifest(clip_path: &Path) -> Option<CaptureManifest> {
    let sidecar = find_audio_manifest_sidecar_path(clip_path)?;
    let raw = fs::read_to_string(sidecar).ok()?;
    serde_json::from_str::<CaptureManifest>(&raw).ok()
}

/// Copy a clip's audio manifest sidecar into `dst_clip`'s canonical `.wisp/audio/<stem>.audio.json`
/// path when trimming a multi-track clip.
pub fn copy_audio_manifest_sidecar(src_clip: &Path, dst_clip: &Path) {
    if let Some(src_sidecar) = find_audio_manifest_sidecar_path(src_clip)
        && let Ok(bytes) = fs::read(&src_sidecar)
    {
        let dst_sidecar = audio_manifest_sidecar_path(dst_clip);
        let _ = write_bytes_atomic(&dst_sidecar, "tmp", &bytes);
    }
}

/// True when `label` identifies an overlapping aggregate track that must never be summed into a
/// selective post-save remix.
///
/// - `"MasterMix"` and `"DesktopAll"` (and aliases `"master"`, `"mix"`, `"desktop"`) are always
///   treated as aggregates.
/// - Legacy 2-track `"SystemSound"` is a non-overlapping stem when no per-app isolated stems exist
///   in the clip, and an aggregate if per-app isolated stems are present.
#[must_use]
fn is_aggregate_track_label(label: &str, has_isolated_app_stems: bool) -> bool {
    let norm = label.trim().to_ascii_lowercase();
    if matches!(
        norm.as_str(),
        "mastermix" | "master" | "mix" | "desktopall" | "desktop"
    ) {
        return true;
    }
    if has_isolated_app_stems {
        return AudioTrackCategory::from_handler_name(&norm)
            .is_some_and(AudioTrackCategory::is_aggregate);
    }
    false
}

/// Probe all audio tracks and optional `CaptureManifest` sidecar for a saved MP4 clip.
pub fn probe_clip_audio(path: &Path) -> Result<ClipRemixProbe, String> {
    let raw_tracks = probe_mp4_audio_tracks(path).map_err(|e| e.to_string())?;
    let manifest = load_audio_manifest(path);
    let has_isolated_app_stems = raw_tracks.iter().any(|t| {
        AudioTrackCategory::from_handler_name(&t.label)
            .is_some_and(AudioTrackCategory::is_isolated_app)
    });

    let tracks = raw_tracks
        .into_iter()
        .map(|t| {
            let category = AudioTrackCategory::from_handler_name(&t.label);
            let is_aggregate = is_aggregate_track_label(&t.label, has_isolated_app_stems);
            let confidence = manifest.as_ref().and_then(|m| {
                category
                    .and_then(|cat| m.categories.get(&cat))
                    .map(|entry| entry.confidence.clone())
            });
            ClipAudioTrackInfo {
                index: t.index,
                label: t.label,
                category,
                sample_rate: t.sample_rate,
                channels: t.channels,
                duration_secs: t.duration_secs,
                confidence,
                is_aggregate,
            }
        })
        .collect();

    let (uncategorized_in_desktop, uncategorized_processes) = manifest.as_ref().map_or_else(
        || (false, Vec::new()),
        |m| {
            (
                m.uncategorized_in_desktop,
                m.uncategorized_processes.clone(),
            )
        },
    );

    Ok(ClipRemixProbe {
        tracks,
        manifest,
        uncategorized_in_desktop,
        uncategorized_processes,
    })
}

/// Bounded-memory (`O(1)` decoded PCM) frame-by-frame AAC-LC decoder backed by an indexed
/// [`Mp4AudioTrackStream`], with optional continuous resampling to 48 kHz stereo and
/// sample-accurate random-access seeking.
struct StreamingAacTrackDecoder {
    stream: Mp4AudioTrackStream,
    decoder: NativeAacDecoder,
    resampler: Option<ContinuousResampler>,
    decoded_sr: u32,
    next_packet_idx: usize,
    /// Rolling 48 kHz stereo PCM window ahead of `cursor_48k_frame` (bounded to ~24 KiB).
    fifo: VecDeque<[f32; 2]>,
    cursor_48k_frame: usize,
    au_buf: Vec<u8>,
    stereo_scratch: Vec<[f32; 2]>,
    resample_scratch: Vec<[f32; 2]>,
    eof: bool,
}

impl StreamingAacTrackDecoder {
    fn new(stream: Mp4AudioTrackStream) -> Result<Self, String> {
        let cfg = stream.config().clone();
        let decoder = NativeAacDecoder::new(&cfg)
            .map_err(|e| format!("failed to init AAC decoder for '{}': {e}", stream.label()))?;
        let decoded_sr = cfg.sample_rate.max(1);
        let resampler = if decoded_sr != AUDIO_SAMPLE_RATE {
            Some(ContinuousResampler::new(decoded_sr, AUDIO_SAMPLE_RATE))
        } else {
            None
        };
        let eof = stream.sample_count() == 0;
        Ok(Self {
            stream,
            decoder,
            resampler,
            decoded_sr,
            next_packet_idx: 0,
            fifo: VecDeque::with_capacity(AAC_FRAME_SAMPLES * 2),
            cursor_48k_frame: 0,
            au_buf: Vec::with_capacity(2048),
            stereo_scratch: Vec::with_capacity(AAC_FRAME_SAMPLES),
            resample_scratch: Vec::with_capacity(AAC_FRAME_SAMPLES + 128),
            eof,
        })
    }

    fn estimated_total_48k_frames(&self) -> usize {
        let src_frames = self.stream.sample_count() as u64 * AAC_FRAME_SAMPLES as u64;
        let src_sr = u64::from(self.stream.config().sample_rate.max(1));
        if src_sr == u64::from(AUDIO_SAMPLE_RATE) {
            src_frames as usize
        } else {
            ((src_frames * u64::from(AUDIO_SAMPLE_RATE)) / src_sr) as usize
        }
    }

    fn decode_next_packet(&mut self) -> Result<bool, String> {
        while self.next_packet_idx < self.stream.sample_count() {
            let idx = self.next_packet_idx;
            self.next_packet_idx += 1;
            let ok = self
                .stream
                .read_sample_into(idx, &mut self.au_buf)
                .map_err(|e| {
                    format!(
                        "failed reading AAC packet {idx} for '{}': {e}",
                        self.stream.label()
                    )
                })?;
            if !ok {
                self.eof = true;
                return Ok(false);
            }
            if self.au_buf.is_empty() {
                continue;
            }
            let decoded = self.decoder.decode_frame(&self.au_buf).map_err(|e| {
                format!("failed to decode AAC track '{}': {e}", self.stream.label())
            })?;
            let sr = decoded.sample_rate.max(1);
            if sr != self.decoded_sr {
                self.decoded_sr = sr;
                self.resampler = if sr != AUDIO_SAMPLE_RATE {
                    Some(ContinuousResampler::new(sr, AUDIO_SAMPLE_RATE))
                } else {
                    None
                };
            }
            let ch = usize::from(decoded.channels.max(1));
            self.stereo_scratch.clear();
            if ch == 1 {
                for &s in &decoded.samples {
                    self.stereo_scratch.push([s, s]);
                }
            } else {
                for chunk in decoded.samples.chunks_exact(ch) {
                    self.stereo_scratch.push([chunk[0], chunk[1]]);
                }
            }
            if let Some(ref mut rs) = self.resampler {
                self.resample_scratch.clear();
                rs.process(&self.stereo_scratch, &mut self.resample_scratch);
                self.fifo.extend(self.resample_scratch.iter().copied());
            } else {
                self.fifo.extend(self.stereo_scratch.iter().copied());
            }
            return Ok(true);
        }
        self.eof = true;
        Ok(false)
    }

    fn seek_to_48k_frame(&mut self, target_48k_frame: usize) -> Result<(), String> {
        if target_48k_frame == self.cursor_48k_frame {
            return Ok(());
        }
        let small_forward_skip = target_48k_frame > self.cursor_48k_frame
            && target_48k_frame - self.cursor_48k_frame <= AAC_FORWARD_SKIP_NO_RESET_FRAMES;
        if !small_forward_skip {
            let src_sr = self.decoded_sr.max(1);
            let target_src_frame = if src_sr == AUDIO_SAMPLE_RATE {
                target_48k_frame
            } else {
                ((target_48k_frame as u64 * u64::from(src_sr)) / u64::from(AUDIO_SAMPLE_RATE))
                    as usize
            };
            let target_pkt = target_src_frame / AAC_FRAME_SAMPLES;
            let start_pkt = target_pkt.saturating_sub(AAC_SEEK_PREROLL_PACKETS);

            self.decoder = NativeAacDecoder::new(self.stream.config()).map_err(|e| {
                format!(
                    "failed to reset AAC decoder for '{}': {e}",
                    self.stream.label()
                )
            })?;
            if let Some(ref mut rs) = self.resampler {
                rs.reset(src_sr);
            }
            self.fifo.clear();
            self.next_packet_idx = start_pkt.min(self.stream.sample_count());
            self.eof = self.next_packet_idx >= self.stream.sample_count();

            let start_src_frame = start_pkt * AAC_FRAME_SAMPLES;
            self.cursor_48k_frame = if src_sr == AUDIO_SAMPLE_RATE {
                start_src_frame
            } else {
                ((start_src_frame as u64 * u64::from(AUDIO_SAMPLE_RATE)) / u64::from(src_sr))
                    as usize
            };
        }

        let mut remaining_skip = target_48k_frame.saturating_sub(self.cursor_48k_frame);
        while remaining_skip > 0 && (!self.fifo.is_empty() || !self.eof) {
            if self.fifo.is_empty() && !self.decode_next_packet()? {
                break;
            }
            let drop_n = remaining_skip.min(self.fifo.len());
            self.fifo.drain(..drop_n);
            self.cursor_48k_frame += drop_n;
            remaining_skip -= drop_n;
        }
        if remaining_skip > 0 {
            self.cursor_48k_frame = target_48k_frame;
        }
        Ok(())
    }

    fn read_raw_frames(&mut self, out: &mut [[f32; 2]]) -> Result<usize, String> {
        while self.fifo.len() < out.len() && !self.eof {
            if !self.decode_next_packet()? {
                break;
            }
        }
        let take = out.len().min(self.fifo.len());
        for slot in &mut out[..take] {
            *slot = self.fifo.pop_front().unwrap_or([0.0, 0.0]);
        }
        if take < out.len() {
            out[take..].fill([0.0, 0.0]);
        }
        self.cursor_48k_frame += take;
        Ok(take)
    }

    #[cfg(test)]
    fn fifo_len(&self) -> usize {
        self.fifo.len()
    }
}

// ── Pure-Rust Per-Track & Master DSP Primitives (Shared by Live Audition + Exports) ─────────

#[inline]
fn linear_to_db(lin: f32) -> f32 {
    if lin <= 1e-6 {
        -120.0
    } else {
        20.0 * lin.log10()
    }
}

#[inline]
fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

#[inline]
fn ms_to_one_pole(ms: f32) -> f32 {
    let samples = (ms.max(0.1) * 0.001) * SAMPLE_RATE_F32;
    (1.0 - (-1.0 / samples).exp()).clamp(1e-5, 1.0)
}

#[inline]
fn flush_denormal(v: f32) -> f32 {
    if v.abs() < 1e-24 || !v.is_finite() {
        0.0
    } else {
        v
    }
}

#[derive(Clone, Copy, Debug)]
struct RemixBiquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: [f32; 2],
    z2: [f32; 2],
}

impl Default for RemixBiquad {
    fn default() -> Self {
        Self::identity()
    }
}

impl RemixBiquad {
    const fn identity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    fn reset(&mut self) {
        self.z1 = [0.0; 2];
        self.z2 = [0.0; 2];
    }

    fn set_normalized(&mut self, b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) {
        let inv = if a0.abs() > 1e-12 { 1.0 / a0 } else { 1.0 };
        self.b0 = (b0 * inv) as f32;
        self.b1 = (b1 * inv) as f32;
        self.b2 = (b2 * inv) as f32;
        self.a1 = (a1 * inv) as f32;
        self.a2 = (a2 * inv) as f32;
    }

    fn set_high_pass(&mut self, cutoff_hz: f64) {
        let w0 = 2.0 * PI * cutoff_hz.clamp(20.0, SAMPLE_RATE_F64 * 0.45) / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * (1.0 / SQRT_2));
        let b0 = (1.0 + cos_w0) * 0.5;
        let b1 = -(1.0 + cos_w0);
        let b2 = (1.0 + cos_w0) * 0.5;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    fn set_low_shelf(&mut self, freq_hz: f64, gain_db: f64, q: f64) {
        let a_amp = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq_hz.clamp(20.0, SAMPLE_RATE_F64 * 0.45) / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.clamp(0.25, 8.0));
        let two_sqrt_a_alpha = 2.0 * a_amp.sqrt() * alpha;
        let b0 = a_amp * ((a_amp + 1.0) - (a_amp - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = 2.0 * a_amp * ((a_amp - 1.0) - (a_amp + 1.0) * cos_w0);
        let b2 = a_amp * ((a_amp + 1.0) - (a_amp - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a_amp + 1.0) + (a_amp - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = -2.0 * ((a_amp - 1.0) + (a_amp + 1.0) * cos_w0);
        let a2 = (a_amp + 1.0) + (a_amp - 1.0) * cos_w0 - two_sqrt_a_alpha;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    fn set_peaking(&mut self, freq_hz: f64, gain_db: f64, q: f64) {
        let a_amp = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq_hz.clamp(20.0, SAMPLE_RATE_F64 * 0.45) / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.clamp(0.25, 8.0));
        let b0 = 1.0 + alpha * a_amp;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a_amp;
        let a0 = 1.0 + alpha / a_amp;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a_amp;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    fn set_high_shelf(&mut self, freq_hz: f64, gain_db: f64, q: f64) {
        let a_amp = 10.0_f64.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * freq_hz.clamp(20.0, SAMPLE_RATE_F64 * 0.45) / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.clamp(0.25, 8.0));
        let two_sqrt_a_alpha = 2.0 * a_amp.sqrt() * alpha;
        let b0 = a_amp * ((a_amp + 1.0) + (a_amp - 1.0) * cos_w0 + two_sqrt_a_alpha);
        let b1 = -2.0 * a_amp * ((a_amp - 1.0) + (a_amp + 1.0) * cos_w0);
        let b2 = a_amp * ((a_amp + 1.0) + (a_amp - 1.0) * cos_w0 - two_sqrt_a_alpha);
        let a0 = (a_amp + 1.0) - (a_amp - 1.0) * cos_w0 + two_sqrt_a_alpha;
        let a1 = 2.0 * ((a_amp - 1.0) - (a_amp + 1.0) * cos_w0);
        let a2 = (a_amp + 1.0) - (a_amp - 1.0) * cos_w0 - two_sqrt_a_alpha;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    fn process_block_in_place(&mut self, frames: &mut [[f32; 2]]) {
        for slot in frames.iter_mut() {
            for ch in 0..2 {
                let x = slot[ch];
                let y = self.b0 * x + self.z1[ch];
                self.z1[ch] = self.b1 * x - self.a1 * y + self.z2[ch];
                self.z2[ch] = self.b2 * x - self.a2 * y;
                slot[ch] = y;
            }
        }
        for ch in 0..2 {
            self.z1[ch] = flush_denormal(self.z1[ch]);
            self.z2[ch] = flush_denormal(self.z2[ch]);
        }
    }
}

/// Lazily updated per-track channel-strip DSP state (mono, 85 Hz HPF, noise gate, 3-band EQ, pan).
struct TrackDspState {
    hpf: RemixBiquad,
    eq_low: RemixBiquad,
    eq_mid: RemixBiquad,
    eq_high: RemixBiquad,
    cached_low: i8,
    cached_mid: i8,
    cached_high: i8,
    hpf_was_on: bool,
    gate_env: f32,
    gate_gain: f32,
    gate_hold_left: u32,
    gate_was_on: bool,
}

impl Default for TrackDspState {
    fn default() -> Self {
        let mut hpf = RemixBiquad::identity();
        hpf.set_high_pass(85.0);
        Self {
            hpf,
            eq_low: RemixBiquad::identity(),
            eq_mid: RemixBiquad::identity(),
            eq_high: RemixBiquad::identity(),
            cached_low: 0,
            cached_mid: 0,
            cached_high: 0,
            hpf_was_on: false,
            gate_env: 0.0,
            gate_gain: 1.0,
            gate_hold_left: 0,
            gate_was_on: false,
        }
    }
}

impl TrackDspState {
    fn reset(&mut self) {
        self.hpf.reset();
        self.eq_low.reset();
        self.eq_mid.reset();
        self.eq_high.reset();
        self.gate_env = 0.0;
        self.gate_gain = 1.0;
        self.gate_hold_left = 0;
    }

    fn process_block(&mut self, cfg: &RemixTrackGain, frames: &mut [[f32; 2]]) {
        if !cfg.has_fx() {
            if self.hpf_was_on || self.gate_was_on {
                self.reset();
                self.hpf_was_on = false;
                self.gate_was_on = false;
            }
            return;
        }

        if cfg.mono {
            for slot in frames.iter_mut() {
                let m = 0.5 * (slot[0] + slot[1]);
                *slot = [m, m];
            }
        }

        if cfg.hpf_enabled {
            if !self.hpf_was_on {
                self.hpf.reset();
                self.hpf_was_on = true;
            }
            self.hpf.process_block_in_place(frames);
        } else {
            self.hpf_was_on = false;
        }

        if cfg.gate_enabled {
            if !self.gate_was_on {
                self.gate_env = 0.0;
                self.gate_gain = db_to_linear(-28.0);
                self.gate_hold_left = 0;
                self.gate_was_on = true;
            }
            let open_thresh = db_to_linear(-38.0);
            let close_thresh = db_to_linear(-42.0);
            let floor_gain = db_to_linear(-28.0);
            let env_atk = ms_to_one_pole(2.0);
            let env_rel = ms_to_one_pole(25.0);
            let gain_atk = ms_to_one_pole(4.0);
            let gain_rel = ms_to_one_pole(140.0);
            for slot in frames.iter_mut() {
                let level = slot[0].abs().max(slot[1].abs());
                let ec = if level > self.gate_env {
                    env_atk
                } else {
                    env_rel
                };
                self.gate_env += (level - self.gate_env) * ec;
                let target = if self.gate_env >= open_thresh {
                    self.gate_hold_left = GATE_HOLD_SAMPLES;
                    1.0
                } else if self.gate_hold_left > 0 {
                    if self.gate_env >= close_thresh {
                        self.gate_hold_left = GATE_HOLD_SAMPLES;
                    } else {
                        self.gate_hold_left -= 1;
                    }
                    1.0
                } else {
                    floor_gain
                };
                let gc = if target > self.gate_gain {
                    gain_atk
                } else {
                    gain_rel
                };
                self.gate_gain += (target - self.gate_gain) * gc;
                slot[0] *= self.gate_gain;
                slot[1] *= self.gate_gain;
            }
            self.gate_env = flush_denormal(self.gate_env);
        } else {
            self.gate_was_on = false;
        }

        let low_db = cfg.eq_low_db.clamp(-12, 12);
        if low_db != 0 {
            if self.cached_low != low_db {
                self.eq_low.set_low_shelf(160.0, f64::from(low_db), 0.707);
                self.cached_low = low_db;
            }
            self.eq_low.process_block_in_place(frames);
        } else if self.cached_low != 0 {
            self.eq_low.reset();
            self.cached_low = 0;
        }

        let mid_db = cfg.eq_mid_db.clamp(-12, 12);
        if mid_db != 0 {
            if self.cached_mid != mid_db {
                self.eq_mid.set_peaking(1800.0, f64::from(mid_db), 1.0);
                self.cached_mid = mid_db;
            }
            self.eq_mid.process_block_in_place(frames);
        } else if self.cached_mid != 0 {
            self.eq_mid.reset();
            self.cached_mid = 0;
        }

        let high_db = cfg.eq_high_db.clamp(-12, 12);
        if high_db != 0 {
            if self.cached_high != high_db {
                self.eq_high
                    .set_high_shelf(7500.0, f64::from(high_db), 0.707);
                self.cached_high = high_db;
            }
            self.eq_high.process_block_in_place(frames);
        } else if self.cached_high != 0 {
            self.eq_high.reset();
            self.cached_high = 0;
        }

        if cfg.pan != 0 {
            let (pl, pr) = cfg.pan_gains();
            for slot in frames.iter_mut() {
                slot[0] *= pl;
                slot[1] *= pr;
            }
        }
    }
}

/// Sidechain auto-ducker that smoothly attenuates non-voice stems while Microphone or VoiceChat speaks.
struct RemixAutoDucker {
    envelope: f32,
    gain: f32,
    hold_left: u32,
}

impl Default for RemixAutoDucker {
    fn default() -> Self {
        Self {
            envelope: 0.0,
            gain: 1.0,
            hold_left: 0,
        }
    }
}

impl RemixAutoDucker {
    fn reset(&mut self) {
        self.envelope = 0.0;
        self.gain = 1.0;
        self.hold_left = 0;
    }

    /// Compute per-sample ducking multipliers (`0.0..=1.0`) from `voice_key` peaks and return
    /// peak attenuation in dB (`<= 0.0`).
    fn compute_gains(&mut self, voice_key: &[f32], duck_db: u8, out_gains: &mut [f32]) -> f32 {
        let open_thresh = db_to_linear(-32.0);
        let close_thresh = db_to_linear(-35.0);
        let target_duck = db_to_linear(-f32::from(duck_db.clamp(3, 18))).clamp(0.08, 1.0);
        let env_atk = ms_to_one_pole(3.0);
        let env_rel = ms_to_one_pole(30.0);
        let atk = ms_to_one_pole(15.0);
        let rel = ms_to_one_pole(260.0);
        let mut min_g = 1.0_f32;

        for (&level, dst) in voice_key.iter().zip(out_gains.iter_mut()) {
            let ec = if level > self.envelope {
                env_atk
            } else {
                env_rel
            };
            self.envelope += (level - self.envelope) * ec;
            let target = if self.envelope >= open_thresh {
                self.hold_left = DUCK_HOLD_SAMPLES;
                target_duck
            } else if self.hold_left > 0 {
                if self.envelope >= close_thresh {
                    self.hold_left = DUCK_HOLD_SAMPLES;
                } else {
                    self.hold_left -= 1;
                }
                target_duck
            } else {
                1.0
            };
            let gc = if target < self.gain { atk } else { rel };
            self.gain += (target - self.gain) * gc;
            *dst = self.gain;
            min_g = min_g.min(self.gain);
        }
        self.envelope = flush_denormal(self.envelope);
        if min_g >= 0.999 {
            0.0
        } else {
            linear_to_db(min_g).min(0.0)
        }
    }
}

fn is_voice_sidechain_label(label: &str) -> bool {
    matches!(
        AudioTrackCategory::from_handler_name(label),
        Some(AudioTrackCategory::Microphone | AudioTrackCategory::VoiceChat)
    )
}

/// Average AAC packets per waveform bin above which [`scan_clip_audio_waveforms`] switches from
/// exact full-track decoding to size-guided strided bin probing (~55 s at 220 bins).
const STRIDED_WAVEFORM_PACKETS_PER_BIN_THRESHOLD: usize = 12;

/// Exclusive 48 kHz frame index where `bin` ends under the exact linear mapping
/// `((frame * bins) / est_frames).min(bins - 1)`.
#[inline]
fn waveform_bin_end_frame(bin: usize, bins: usize, est_frames: usize) -> usize {
    if bin + 1 >= bins {
        usize::MAX
    } else {
        let num = (bin as u128 + 1) * (est_frames as u128) + (bins as u128 - 1);
        usize::try_from(num / bins as u128).unwrap_or(usize::MAX)
    }
}

/// Accumulate `(peak_abs, sum_of_mean_stereo_squares)` over a contiguous slice of interleaved
/// PCM samples (`samples.len() == frames * ch`) with zero copies or divisions.
#[inline]
fn accumulate_interleaved_pcm_run(samples: &[f32], ch: usize) -> (f32, f64) {
    let mut peak = 0.0_f32;
    let mut sum_sq = 0.0_f64;
    if ch == 2 {
        for &[l, r] in samples.as_chunks::<2>().0 {
            let abs = l.abs().max(r.abs());
            if abs > peak {
                peak = abs;
            }
            sum_sq += 0.5 * (f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r));
        }
    } else if ch == 1 {
        for &s in samples {
            let abs = s.abs();
            if abs > peak {
                peak = abs;
            }
            let sf = f64::from(s);
            sum_sq += sf * sf;
        }
    } else {
        for frame in samples.chunks_exact(ch) {
            let l = frame[0];
            let r = frame[1];
            let abs = l.abs().max(r.abs());
            if abs > peak {
                peak = abs;
            }
            sum_sq += 0.5 * (f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r));
        }
    }
    (peak, sum_sq)
}

#[inline]
fn accumulate_stereo_pcm_run(frames: &[[f32; 2]]) -> (f32, f64) {
    let mut peak = 0.0_f32;
    let mut sum_sq = 0.0_f64;
    for &[l, r] in frames {
        let abs = l.abs().max(r.abs());
        if abs > peak {
            peak = abs;
        }
        sum_sq += 0.5 * (f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r));
    }
    (peak, sum_sq)
}

/// Exact direct AAC-LC waveform scan with zero `VecDeque` buffering and precomputed bin-boundary
/// run lengths (zero per-sample 64-bit divisions).
fn scan_track_waveform_exact(
    mut stream: Mp4AudioTrackStream,
    bins: usize,
) -> Result<TrackWaveformData, String> {
    let label = stream.label().to_string();
    let cfg = stream.config().clone();
    let mut decoder = NativeAacDecoder::new(&cfg)
        .map_err(|e| format!("failed to init AAC decoder for '{label}': {e}"))?;
    let mut decoded_sr = cfg.sample_rate.max(1);
    let mut resampler = if decoded_sr != AUDIO_SAMPLE_RATE {
        Some(ContinuousResampler::new(decoded_sr, AUDIO_SAMPLE_RATE))
    } else {
        None
    };

    let src_frames = stream.sample_count() as u64 * AAC_FRAME_SAMPLES as u64;
    let est_frames = if u64::from(decoded_sr) == u64::from(AUDIO_SAMPLE_RATE) {
        src_frames as usize
    } else {
        ((src_frames * u64::from(AUDIO_SAMPLE_RATE)) / u64::from(decoded_sr)) as usize
    }
    .max(1);

    let mut peaks = vec![0.0_f32; bins];
    let mut sum_sq = vec![0.0_f64; bins];
    let mut counts = vec![0_usize; bins];
    let mut overall_peak = 0.0_f32;
    let mut overall_sum_sq = 0.0_f64;
    let mut total_read = 0_usize;
    let mut cur_bin = 0_usize;
    let mut next_bin_boundary = waveform_bin_end_frame(0, bins, est_frames);

    let mut au_buf = Vec::with_capacity(2048);
    let mut stereo_scratch = Vec::new();
    let mut resample_scratch = Vec::new();

    for idx in 0..stream.sample_count() {
        let ok = stream
            .read_sample_into(idx, &mut au_buf)
            .map_err(|e| format!("failed reading AAC packet {idx} for '{label}': {e}"))?;
        if !ok {
            break;
        }
        if au_buf.is_empty() {
            continue;
        }
        let decoded = decoder
            .decode_frame(&au_buf)
            .map_err(|e| format!("failed to decode AAC track '{label}': {e}"))?;
        let sr = decoded.sample_rate.max(1);
        if sr != decoded_sr {
            decoded_sr = sr;
            resampler = if sr != AUDIO_SAMPLE_RATE {
                Some(ContinuousResampler::new(sr, AUDIO_SAMPLE_RATE))
            } else {
                None
            };
        }
        let ch = usize::from(decoded.channels.max(1));
        if let Some(ref mut rs) = resampler {
            stereo_scratch.clear();
            if ch == 1 {
                stereo_scratch.extend(decoded.samples.iter().map(|&s| [s, s]));
            } else {
                stereo_scratch.extend(decoded.samples.chunks_exact(ch).map(|c| [c[0], c[1]]));
            }
            resample_scratch.clear();
            rs.process(&stereo_scratch, &mut resample_scratch);
            let n_frames = resample_scratch.len();
            let mut offset = 0_usize;
            while offset < n_frames {
                if total_read >= next_bin_boundary {
                    cur_bin = (((total_read as u128 * bins as u128) / est_frames as u128)
                        .min((bins - 1) as u128)) as usize;
                    next_bin_boundary = waveform_bin_end_frame(cur_bin, bins, est_frames);
                }
                let run = (n_frames - offset).min(next_bin_boundary - total_read);
                let (run_peak, run_sq) =
                    accumulate_stereo_pcm_run(&resample_scratch[offset..offset + run]);
                if run_peak > peaks[cur_bin] {
                    peaks[cur_bin] = run_peak;
                }
                if run_peak > overall_peak {
                    overall_peak = run_peak;
                }
                sum_sq[cur_bin] += run_sq;
                overall_sum_sq += run_sq;
                counts[cur_bin] += run;
                offset += run;
                total_read += run;
            }
        } else {
            let n_frames = decoded.samples.len() / ch;
            let mut offset = 0_usize;
            while offset < n_frames {
                if total_read >= next_bin_boundary {
                    cur_bin = (((total_read as u128 * bins as u128) / est_frames as u128)
                        .min((bins - 1) as u128)) as usize;
                    next_bin_boundary = waveform_bin_end_frame(cur_bin, bins, est_frames);
                }
                let run = (n_frames - offset).min(next_bin_boundary - total_read);
                let slice = &decoded.samples[offset * ch..(offset + run) * ch];
                let (run_peak, run_sq) = accumulate_interleaved_pcm_run(slice, ch);
                if run_peak > peaks[cur_bin] {
                    peaks[cur_bin] = run_peak;
                }
                if run_peak > overall_peak {
                    overall_peak = run_peak;
                }
                sum_sq[cur_bin] += run_sq;
                overall_sum_sq += run_sq;
                counts[cur_bin] += run;
                offset += run;
                total_read += run;
            }
        }
    }

    let rms: Vec<f32> = sum_sq
        .iter()
        .zip(&counts)
        .map(|(&sq, &c)| {
            if c == 0 {
                0.0
            } else {
                (sq / c as f64).sqrt() as f32
            }
        })
        .collect();
    let dur = total_read as f64 / SAMPLE_RATE_F64;
    let peak_db = linear_to_db(overall_peak);
    let overall_rms = if total_read == 0 {
        0.0
    } else {
        (overall_sum_sq / total_read as f64).sqrt() as f32
    };
    let rms_db = linear_to_db(overall_rms);

    Ok(TrackWaveformData {
        label,
        peaks,
        rms,
        peak_db,
        rms_db,
        is_silent: peak_db < -65.0,
        duration_secs: dur,
    })
}

/// Select 3–4 sorted, deduplicated AAC packet indices to probe inside `[pkt_start, pkt_end)`:
/// the largest `stsz` packet (preserving transient spikes and speech bursts inside silence)
/// plus 2–3 evenly spaced packets for RMS fidelity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BinProbe {
    packet_idx: usize,
    contributes_rms: bool,
}

fn select_probe_indices(len: usize, max_relative_idx: usize, out: &mut Vec<BinProbe>) {
    out.clear();
    if len == 0 {
        return;
    }

    let mut uniform = Vec::with_capacity(3);
    if len < 24 {
        uniform.push(len / 3);
        uniform.push((len * 2) / 3);
    } else {
        uniform.push(len / 6);
        uniform.push(len / 2);
        uniform.push((len * 5) / 6);
    }
    out.extend(uniform.into_iter().map(|relative_idx| BinProbe {
        packet_idx: relative_idx,
        contributes_rms: true,
    }));
    if !out.iter().any(|probe| probe.packet_idx == max_relative_idx) {
        out.push(BinProbe {
            packet_idx: max_relative_idx,
            contributes_rms: false,
        });
    }
    out.sort_unstable_by_key(|probe| probe.packet_idx);
}

fn select_bin_probe_packets(
    stream: &Mp4AudioTrackStream,
    pkt_start: usize,
    pkt_end: usize,
    out: &mut Vec<BinProbe>,
) {
    out.clear();
    let len = pkt_end.saturating_sub(pkt_start);
    if len == 0 {
        return;
    }

    let mut max_idx = pkt_start;
    let mut max_size = stream.sample_size(pkt_start).unwrap_or(0);
    for idx in (pkt_start + 1)..pkt_end {
        let sz = stream.sample_size(idx).unwrap_or(0);
        if sz > max_size {
            max_size = sz;
            max_idx = idx;
        }
    }

    select_probe_indices(len, max_idx - pkt_start, out);
    for probe in out {
        probe.packet_idx += pkt_start;
    }
}

/// Size-guided strided bin probing for long clips (`packets_per_bin > 12`): inspects already-parsed
/// MP4 `stsz` packet sizes to probe 3–4 targeted frames per bin (max-size transient packet + 2–3
/// evenly spaced RMS packets), each preceded by a 2-frame IMDCT overlap-add preroll with clean
/// decoder resets across discontinuous jumps.
fn scan_track_waveform_strided(
    mut stream: Mp4AudioTrackStream,
    bins: usize,
) -> Result<TrackWaveformData, String> {
    let label = stream.label().to_string();
    let cfg = stream.config().clone();
    let total_pkts = stream.sample_count();
    let mut decoder = NativeAacDecoder::new(&cfg)
        .map_err(|e| format!("failed to init AAC decoder for '{label}': {e}"))?;
    let mut decoded_sr = cfg.sample_rate.max(1);
    let mut decoder_next_pkt = 0_usize;
    let mut decoder_dirty = false;

    let mut peaks = vec![0.0_f32; bins];
    let mut sum_sq = vec![0.0_f64; bins];
    let mut counts = vec![0_usize; bins];
    let mut overall_peak = 0.0_f32;

    let mut au_buf = Vec::with_capacity(2048);
    let mut probes = Vec::with_capacity(4);

    for bin in 0..bins {
        let pkt_start = (bin * total_pkts) / bins;
        let pkt_end = ((bin + 1) * total_pkts) / bins;
        select_bin_probe_packets(&stream, pkt_start, pkt_end, &mut probes);

        for probe in &probes {
            let target_pkt = probe.packet_idx;
            let need_reset = target_pkt < decoder_next_pkt
                || (decoder_dirty && target_pkt > decoder_next_pkt + AAC_SEEK_PREROLL_PACKETS + 1);
            if need_reset {
                decoder = NativeAacDecoder::new(&cfg)
                    .map_err(|e| format!("failed to reset AAC decoder for '{label}': {e}"))?;
                decoder_next_pkt = target_pkt.saturating_sub(AAC_SEEK_PREROLL_PACKETS);
                decoder_dirty = false;
            } else if !decoder_dirty && target_pkt > AAC_SEEK_PREROLL_PACKETS {
                decoder_next_pkt = target_pkt.saturating_sub(AAC_SEEK_PREROLL_PACKETS);
            }

            while decoder_next_pkt < target_pkt {
                let idx = decoder_next_pkt;
                decoder_next_pkt += 1;
                let ok = stream
                    .read_sample_into(idx, &mut au_buf)
                    .map_err(|e| format!("failed reading AAC packet {idx} for '{label}': {e}"))?;
                if !ok {
                    break;
                }
                if !au_buf.is_empty() {
                    let _ = decoder
                        .decode_frame(&au_buf)
                        .map_err(|e| format!("failed to decode AAC track '{label}': {e}"))?;
                    decoder_dirty = true;
                }
            }

            let ok = stream
                .read_sample_into(target_pkt, &mut au_buf)
                .map_err(|e| {
                    format!("failed reading AAC packet {target_pkt} for '{label}': {e}")
                })?;
            decoder_next_pkt = target_pkt + 1;
            if !ok || au_buf.is_empty() {
                continue;
            }

            let decoded = decoder
                .decode_frame(&au_buf)
                .map_err(|e| format!("failed to decode AAC track '{label}': {e}"))?;
            decoder_dirty = true;
            decoded_sr = decoded.sample_rate.max(1);
            let ch = usize::from(decoded.channels.max(1));
            let n_frames = decoded.samples.len() / ch;
            if n_frames == 0 {
                continue;
            }

            let (pkt_peak, pkt_sq) =
                accumulate_interleaved_pcm_run(&decoded.samples[..n_frames * ch], ch);
            if pkt_peak > peaks[bin] {
                peaks[bin] = pkt_peak;
            }
            if pkt_peak > overall_peak {
                overall_peak = pkt_peak;
            }
            if probe.contributes_rms {
                sum_sq[bin] += pkt_sq;
                counts[bin] += n_frames;
            }
        }
    }

    let mut rms = vec![0.0_f32; bins];
    let mut bin_mean_sq_sum = 0.0_f64;
    let mut non_empty_bins = 0_usize;
    for b in 0..bins {
        if counts[b] > 0 {
            let mean_sq = sum_sq[b] / counts[b] as f64;
            rms[b] = mean_sq.sqrt() as f32;
            bin_mean_sq_sum += mean_sq;
            non_empty_bins += 1;
        }
    }

    let stream_dur = stream.duration_secs();
    let dur = if stream_dur > 0.0 {
        stream_dur
    } else {
        (total_pkts as f64 * AAC_FRAME_SAMPLES as f64) / f64::from(decoded_sr.max(1))
    };
    let peak_db = linear_to_db(overall_peak);
    let overall_rms = if non_empty_bins == 0 {
        0.0
    } else {
        (bin_mean_sq_sum / non_empty_bins as f64).sqrt() as f32
    };
    let rms_db = linear_to_db(overall_rms);

    Ok(TrackWaveformData {
        label,
        peaks,
        rms,
        peak_db,
        rms_db,
        is_silent: peak_db < -65.0,
        duration_secs: dur,
    })
}

fn scan_single_track_waveform(
    stream: Mp4AudioTrackStream,
    bins: usize,
) -> Result<TrackWaveformData, String> {
    if stream.sample_count() > bins.saturating_mul(STRIDED_WAVEFORM_PACKETS_PER_BIN_THRESHOLD) {
        scan_track_waveform_strided(stream, bins)
    } else {
        scan_track_waveform_exact(stream, bins)
    }
}

/// Fast O(1)-RAM parallel streaming scan computing normalized peak & RMS waveform envelopes for
/// every non-aggregate isolated track in `path`.
pub fn scan_clip_audio_waveforms(path: &Path, bins: usize) -> Result<ClipAudioWaveforms, String> {
    let bins = bins.clamp(64, 512);
    let streams = open_mp4_audio_track_streams(path).map_err(|e| e.to_string())?;
    let has_isolated_app_stems = streams.iter().any(|t| {
        AudioTrackCategory::from_handler_name(t.label())
            .is_some_and(AudioTrackCategory::is_isolated_app)
    });

    let isolated: Vec<(usize, Mp4AudioTrackStream)> = streams
        .into_iter()
        .filter(|stream| !is_aggregate_track_label(stream.label(), has_isolated_app_stems))
        .enumerate()
        .collect();

    if isolated.is_empty() {
        return Ok(ClipAudioWaveforms {
            duration_secs: 0.0,
            tracks: Vec::new(),
        });
    }

    let tracks_out = if isolated.len() == 1 {
        let (_, stream) = isolated.into_iter().next().unwrap();
        vec![scan_single_track_waveform(stream, bins)?]
    } else {
        let max_workers = std::thread::available_parallelism()
            .map_or(4, std::num::NonZeroUsize::get)
            .clamp(1, 8);
        let worker_count = isolated.len().min(max_workers);
        let queue = std::sync::Mutex::new(isolated.into_iter());
        let results: std::sync::Mutex<Vec<(usize, Result<TrackWaveformData, String>)>> =
            std::sync::Mutex::new(Vec::new());

        let run_worker = || {
            let mut local = Vec::new();
            loop {
                let next = {
                    let mut guard = queue.lock().unwrap_or_else(|e| e.into_inner());
                    guard.next()
                };
                let Some((idx, stream)) = next else {
                    break;
                };
                local.push((idx, scan_single_track_waveform(stream, bins)));
            }
            if !local.is_empty() {
                let mut guard = results.lock().unwrap_or_else(|e| e.into_inner());
                guard.extend(local);
            }
        };

        std::thread::scope(|s| {
            for _ in 1..worker_count {
                s.spawn(run_worker);
            }
            run_worker();
        });

        let mut indexed = results.into_inner().unwrap_or_else(|e| e.into_inner());
        indexed.sort_by_key(|(idx, _)| *idx);
        let mut ordered = Vec::with_capacity(indexed.len());
        for (_, res) in indexed {
            ordered.push(res?);
        }
        ordered
    };

    let max_duration_secs = tracks_out
        .iter()
        .map(|t| t.duration_secs)
        .fold(0.0_f64, f64::max);

    Ok(ClipAudioWaveforms {
        duration_secs: max_duration_secs,
        tracks: tracks_out,
    })
}

fn validate_remix_request_invariants(
    input_path: &Path,
    tracks: &[RemixTrackGain],
    uncategorized_loss_acknowledged: bool,
    has_isolated_app_stems: bool,
) -> Result<(), String> {
    let manifest_opt = load_audio_manifest(input_path);
    let any_solo = tracks.iter().any(|t| !t.muted && t.solo);
    let mut selected_categories = Vec::new();
    for g in tracks {
        let eff = g.effective_gain(any_solo);
        if eff > 0.0 {
            if is_aggregate_track_label(&g.label, has_isolated_app_stems) {
                let category = AudioTrackCategory::from_handler_name(&g.label)
                    .unwrap_or(AudioTrackCategory::MasterMix);
                return Err(RemixPlanError::AggregateTrackForbidden { category }.to_string());
            }
            if let Some(cat) = AudioTrackCategory::from_handler_name(&g.label)
                && (has_isolated_app_stems || !cat.is_aggregate())
            {
                selected_categories.push(cat);
            }
        }
    }
    if has_isolated_app_stems || manifest_opt.is_some() {
        let effective_manifest = manifest_opt.unwrap_or_default();
        validate_selective_remix_plan(
            &SelectiveRemixRequest {
                selected_sources: selected_categories,
                uncategorized_loss_acknowledged,
            },
            &effective_manifest,
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Resolve an export's effective [`RemixMasterSettings`], automatically scanning waveforms to
/// compute `normalize_gain` if normalization was requested without a pre-computed value.
fn resolve_master_settings_for_export(
    input_path: &Path,
    tracks: &[RemixTrackGain],
    master: &RemixMasterSettings,
) -> RemixMasterSettings {
    let mut resolved = master.clone();
    resolved.bypass_original = false;
    if resolved.normalize != RemixNormalizeMode::Off
        && (resolved.normalize_gain - 1.0).abs() < 1e-4
        && let Ok(wf) = scan_clip_audio_waveforms(input_path, 200)
    {
        let cfg = RemixMixConfig {
            tracks: tracks.to_vec(),
            master: resolved.clone(),
        };
        resolved.normalize_gain = compute_remix_normalize_gain(&wf, &cfg);
    }
    resolved
}

/// Non-destructively remix selected audio tracks of `req.input_path` into `req.output_path`,
/// preserving H.264 / HEVC / AV1 video packets bit-for-bit with zero Media Foundation dependency.
///
/// Decodes, applies per-track channel-strip DSP, cut/duck regions, sidechain auto-ducking, master
/// gain/normalize/fades, soft-knee limiting, and re-encodes in streaming `1024`-frame chunks so
/// peak decoded PCM working memory stays `O(1)` (`< 2 MiB`) regardless of clip duration.
pub fn export_remixed_clip(req: &ClipRemixRequest) -> Result<ClipRemixSummary, String> {
    let start = Instant::now();
    if paths_refer_to_same_file(&req.input_path, &req.output_path) {
        return Err(
            "output path must differ from input path to preserve original clip".to_string(),
        );
    }

    let streams = open_mp4_audio_track_streams(&req.input_path).map_err(|e| e.to_string())?;
    let has_isolated_app_stems = streams.iter().any(|t| {
        AudioTrackCategory::from_handler_name(t.label())
            .is_some_and(AudioTrackCategory::is_isolated_app)
    });
    validate_remix_request_invariants(
        &req.input_path,
        &req.tracks,
        req.uncategorized_loss_acknowledged,
        has_isolated_app_stems,
    )?;

    let any_solo = req.tracks.iter().any(|t| !t.muted && t.solo);
    let mut gain_by_label: HashMap<String, f32> = HashMap::with_capacity(req.tracks.len());
    for g in &req.tracks {
        gain_by_label.insert(
            g.label.trim().to_ascii_lowercase(),
            g.effective_gain(any_solo),
        );
    }

    let mut mixed_sources: Vec<String> = Vec::new();
    for stream in &streams {
        if is_aggregate_track_label(stream.label(), has_isolated_app_stems) {
            continue;
        }
        let key = stream.label().trim().to_ascii_lowercase();
        if gain_by_label.get(&key).copied().unwrap_or(0.0) > 0.0 {
            mixed_sources.push(stream.label().to_string());
        }
    }
    drop(streams);

    // Handle optional trimmed export span: resolve lossless IDR bounds once for exact audio alignment
    // while passing the caller's original `(s, e)` to `remux_mp4_with_audio` to prevent double-rounding.
    let trimmed_span = if let Some((s, e)) = req.range_secs {
        if !s.is_finite() || !e.is_finite() || e <= s {
            return Err("invalid trim range: end must be greater than start".to_string());
        }
        let est = estimate_trimmed_mp4_size(&req.input_path, s, e)
            .map_err(|err| format!("failed resolving trimmed video span: {err}"))?;
        Some((s, e, est.actual_start_secs, est.actual_end_secs))
    } else {
        None
    };

    // Intentional all-muted / silent export (0 audio tracks, video copied losslessly).
    if mixed_sources.is_empty() {
        let (bytes_written, duration_secs) = if let Some((orig_s, orig_e, _, _)) = trimmed_span {
            let sum = remux_mp4_with_audio(&req.input_path, &req.output_path, orig_s, orig_e, &[])
                .map_err(|err| err.to_string())?;
            (sum.bytes_written, sum.duration_secs)
        } else {
            let sum = rewrite_mp4_with_new_audio_tracks(&req.input_path, &req.output_path, &[])
                .map_err(|err| err.to_string())?;
            (sum.bytes_written, sum.duration_secs())
        };
        return Ok(ClipRemixSummary {
            output_path: req.output_path.clone(),
            bytes_written,
            duration_secs,
            audio_tracks_written: 0,
            silent_export: true,
            mixed_sources: Vec::new(),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        });
    }

    let resolved_master =
        resolve_master_settings_for_export(&req.input_path, &req.tracks, &req.master);
    let mix_cfg = RemixMixConfig {
        tracks: req.tracks.clone(),
        master: resolved_master,
    };
    let mut stems = StreamingLiveMixStems::open(&req.input_path)?;
    let (start_frame, end_frame) = if let Some((_, _, actual_s, actual_e)) = trimmed_span {
        let sf = (actual_s.max(0.0) * SAMPLE_RATE_F64).round() as usize;
        let ef =
            ((actual_e.max(actual_s) * SAMPLE_RATE_F64).round() as usize).min(stems.total_frames);
        (sf.min(ef), ef)
    } else {
        (0, stems.total_frames)
    };
    let total_export_frames = end_frame.saturating_sub(start_frame);
    if total_export_frames == 0 {
        let (bytes_written, duration_secs) = if let Some((orig_s, orig_e, _, _)) = trimmed_span {
            let sum = remux_mp4_with_audio(&req.input_path, &req.output_path, orig_s, orig_e, &[])
                .map_err(|err| err.to_string())?;
            (sum.bytes_written, sum.duration_secs)
        } else {
            let sum = rewrite_mp4_with_new_audio_tracks(&req.input_path, &req.output_path, &[])
                .map_err(|err| err.to_string())?;
            (sum.bytes_written, sum.duration_secs())
        };
        return Ok(ClipRemixSummary {
            output_path: req.output_path.clone(),
            bytes_written,
            duration_secs,
            audio_tracks_written: 0,
            silent_export: true,
            mixed_sources: Vec::new(),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        });
    }
    let estimated_packets = total_export_frames.div_ceil(AAC_FRAME_SAMPLES);

    let bitrate_kbps = clamp_aac_bitrate_kbps(if req.bitrate_kbps == 0 {
        192
    } else {
        req.bitrate_kbps
    });
    let mut encoder = NativeAacEncoder::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, bitrate_kbps)
        .map_err(|e| format!("NativeAacEncoder::new: {e}"))?;
    let aac_cfg = encoder.codec_config();

    let mut aac_packets: Vec<EncodedAudioPacket> = Vec::with_capacity(estimated_packets + 4);
    let mut mix_block = [[0.0_f32; 2]; AAC_FRAME_SAMPLES];
    let mut pcm_bytes: Vec<u8> = Vec::with_capacity(AAC_FRAME_SAMPLES * 4);
    let mut chunk_idx = 0_i64;
    let mut cursor = start_frame;

    while cursor < end_frame {
        let block_frames = (end_frame - cursor).min(AAC_FRAME_SAMPLES);
        let _ = stems.render_span_block(
            cursor,
            start_frame,
            total_export_frames,
            &mix_cfg,
            1.0,
            false,
            &mut mix_block[..block_frames],
        );
        pcm_bytes.clear();
        for &[l, r] in &mix_block[..block_frames] {
            let li = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            let ri = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            pcm_bytes.extend_from_slice(&li.to_le_bytes());
            pcm_bytes.extend_from_slice(&ri.to_le_bytes());
        }
        // Pad final partial block to 1024 samples so `rusty_aac` flushes cleanly without truncating.
        if block_frames < AAC_FRAME_SAMPLES {
            pcm_bytes.resize(AAC_FRAME_SAMPLES * 4, 0);
        }
        let pts = QpcTimestamp::from_hns(chunk_idx * AAC_FRAME_DURATION_HNS);
        encoder
            .encode_pcm(&pcm_bytes, pts, AAC_FRAME_DURATION_HNS, &mut aac_packets)
            .map_err(|e| format!("NativeAacEncoder::encode_pcm: {e}"))?;
        chunk_idx += 1;
        cursor += block_frames;
    }
    encoder
        .finish(&mut aac_packets)
        .map_err(|e| format!("NativeAacEncoder::finish: {e}"))?;

    let has_audio_out = !aac_packets.is_empty();
    let (bytes_written, duration_secs) = if let Some((orig_s, orig_e, _, _)) = trimmed_span {
        if has_audio_out {
            let prepared = PreparedAudioTrack::from_encoded_packets("Remix", aac_cfg, &aac_packets)
                .map_err(|err| format!("PreparedAudioTrack build failed: {err}"))?;
            let sum = remux_mp4_with_audio(
                &req.input_path,
                &req.output_path,
                orig_s,
                orig_e,
                &[prepared],
            )
            .map_err(|err| err.to_string())?;
            (sum.bytes_written, sum.duration_secs)
        } else {
            let sum = remux_mp4_with_audio(&req.input_path, &req.output_path, orig_s, orig_e, &[])
                .map_err(|err| err.to_string())?;
            (sum.bytes_written, sum.duration_secs)
        }
    } else if has_audio_out {
        let sum = rewrite_mp4_with_new_audio_tracks(
            &req.input_path,
            &req.output_path,
            &[NamedAudioTrackInput {
                label: "Remix",
                config: &aac_cfg,
                packets: &aac_packets,
            }],
        )
        .map_err(|err| err.to_string())?;
        (sum.bytes_written, sum.duration_secs())
    } else {
        let sum = rewrite_mp4_with_new_audio_tracks(&req.input_path, &req.output_path, &[])
            .map_err(|err| err.to_string())?;
        (sum.bytes_written, sum.duration_secs())
    };

    Ok(ClipRemixSummary {
        output_path: req.output_path.clone(),
        bytes_written,
        duration_secs,
        audio_tracks_written: usize::from(has_audio_out),
        silent_export: !has_audio_out,
        mixed_sources: if has_audio_out {
            mixed_sources
        } else {
            Vec::new()
        },
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Export the current multi-track audio mix as a standalone 48 kHz 16-bit stereo RIFF `.wav`
/// audio mixdown (streaming O(1) RAM, identical DSP & master bus to live audition and MP4 export).
pub fn export_remixed_wav(req: &ClipRemixRequest) -> Result<ClipRemixSummary, String> {
    let start = Instant::now();
    if paths_refer_to_same_file(&req.input_path, &req.output_path) {
        return Err("output path must differ from input path".to_string());
    }

    let streams = open_mp4_audio_track_streams(&req.input_path).map_err(|e| e.to_string())?;
    let has_isolated_app_stems = streams.iter().any(|t| {
        AudioTrackCategory::from_handler_name(t.label())
            .is_some_and(AudioTrackCategory::is_isolated_app)
    });
    validate_remix_request_invariants(
        &req.input_path,
        &req.tracks,
        req.uncategorized_loss_acknowledged,
        has_isolated_app_stems,
    )?;

    let any_solo = req.tracks.iter().any(|t| !t.muted && t.solo);
    let mut mixed_sources = Vec::new();
    for stream in &streams {
        if is_aggregate_track_label(stream.label(), has_isolated_app_stems) {
            continue;
        }
        if req
            .tracks
            .iter()
            .find(|g| g.label.trim().eq_ignore_ascii_case(stream.label().trim()))
            .is_some_and(|g| g.effective_gain(any_solo) > 0.0)
        {
            mixed_sources.push(stream.label().to_string());
        }
    }
    drop(streams);

    let resolved_master =
        resolve_master_settings_for_export(&req.input_path, &req.tracks, &req.master);
    let mix_cfg = RemixMixConfig {
        tracks: req.tracks.clone(),
        master: resolved_master,
    };
    let mut stems = StreamingLiveMixStems::open(&req.input_path)?;
    let (start_frame, end_frame) = if let Some((s, e)) = req.range_secs {
        if !s.is_finite() || !e.is_finite() || e <= s {
            return Err("invalid trim range: end must be greater than start".to_string());
        }
        let sf = (s.max(0.0) * SAMPLE_RATE_F64).round() as usize;
        let ef = ((e.max(s) * SAMPLE_RATE_F64).round() as usize).min(stems.total_frames);
        (sf.min(ef), ef)
    } else {
        (0, stems.total_frames)
    };
    let total_export_frames = end_frame.saturating_sub(start_frame);

    let file = File::create(&req.output_path).map_err(|e| {
        format!(
            "failed creating WAV output '{}': {e}",
            req.output_path.display()
        )
    })?;
    let mut writer = BufWriter::with_capacity(64 * 1024, file);
    // Write 44-byte placeholder RIFF/WAVE header (patched on completion).
    let header_placeholder = [0_u8; 44];
    writer
        .write_all(&header_placeholder)
        .map_err(|e| format!("failed writing WAV header: {e}"))?;

    let mut mix_block = [[0.0_f32; 2]; AAC_FRAME_SAMPLES];
    let mut pcm_bytes: Vec<u8> = Vec::with_capacity(AAC_FRAME_SAMPLES * 4);
    let mut data_bytes: u64 = 0;
    let mut cursor = start_frame;
    while cursor < end_frame {
        let n = (end_frame - cursor).min(AAC_FRAME_SAMPLES);
        let _ = stems.render_span_block(
            cursor,
            start_frame,
            total_export_frames,
            &mix_cfg,
            1.0,
            false,
            &mut mix_block[..n],
        );
        pcm_bytes.clear();
        for &[l, r] in &mix_block[..n] {
            let li = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            let ri = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            pcm_bytes.extend_from_slice(&li.to_le_bytes());
            pcm_bytes.extend_from_slice(&ri.to_le_bytes());
        }
        writer
            .write_all(&pcm_bytes)
            .map_err(|e| format!("failed writing WAV samples: {e}"))?;
        data_bytes = data_bytes.saturating_add(pcm_bytes.len() as u64);
        cursor += n;
    }

    writer
        .flush()
        .map_err(|e| format!("WAV flush error: {e}"))?;
    let mut file = writer
        .into_inner()
        .map_err(|e| format!("WAV finalize error: {}", e.error()))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| format!("WAV header seek error: {e}"))?;

    let data_u32 = data_bytes.min(u64::from(u32::MAX - 36)) as u32;
    let riff_u32 = data_u32.saturating_add(36);
    let byte_rate = AUDIO_SAMPLE_RATE * u32::from(AUDIO_CHANNELS) * 2;
    let block_align = AUDIO_CHANNELS * 2;
    let mut hdr = [0_u8; 44];
    hdr[0..4].copy_from_slice(b"RIFF");
    hdr[4..8].copy_from_slice(&riff_u32.to_le_bytes());
    hdr[8..12].copy_from_slice(b"WAVE");
    hdr[12..16].copy_from_slice(b"fmt ");
    hdr[16..20].copy_from_slice(&16_u32.to_le_bytes());
    hdr[20..22].copy_from_slice(&1_u16.to_le_bytes()); // PCM
    hdr[22..24].copy_from_slice(&AUDIO_CHANNELS.to_le_bytes());
    hdr[24..28].copy_from_slice(&AUDIO_SAMPLE_RATE.to_le_bytes());
    hdr[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    hdr[32..34].copy_from_slice(&block_align.to_le_bytes());
    hdr[34..36].copy_from_slice(&16_u16.to_le_bytes());
    hdr[36..40].copy_from_slice(b"data");
    hdr[40..44].copy_from_slice(&data_u32.to_le_bytes());
    file.write_all(&hdr)
        .map_err(|e| format!("WAV header patch error: {e}"))?;
    file.flush().map_err(|e| format!("WAV flush error: {e}"))?;

    Ok(ClipRemixSummary {
        output_path: req.output_path.clone(),
        bytes_written: 44 + data_bytes,
        duration_secs: total_export_frames as f64 / SAMPLE_RATE_F64,
        audio_tracks_written: usize::from(!mixed_sources.is_empty()),
        silent_export: mixed_sources.is_empty(),
        mixed_sources,
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Streaming [`PcmSource`] adapter plugging our live multi-track DSP remixer directly into
/// `replay-export`'s Discord Share (`AudioExportPlan::Pcm`) pipeline.
pub struct RemixPcmSource {
    stems: StreamingLiveMixStems,
    config: RemixMixConfig,
    start_frame: usize,
    end_frame: usize,
    cursor_frame: usize,
    block_buf: Vec<[f32; 2]>,
}

impl RemixPcmSource {
    pub fn open(
        input_path: &Path,
        config: RemixMixConfig,
        uncategorized_loss_acknowledged: bool,
        range_secs: Option<(f64, f64)>,
    ) -> Result<Self, String> {
        let streams = open_mp4_audio_track_streams(input_path).map_err(|e| e.to_string())?;
        let has_isolated_app_stems = streams.iter().any(|t| {
            AudioTrackCategory::from_handler_name(t.label())
                .is_some_and(AudioTrackCategory::is_isolated_app)
        });
        drop(streams);
        validate_remix_request_invariants(
            input_path,
            &config.tracks,
            uncategorized_loss_acknowledged,
            has_isolated_app_stems,
        )?;
        let resolved_master =
            resolve_master_settings_for_export(input_path, &config.tracks, &config.master);
        let stems = StreamingLiveMixStems::open(input_path)?;
        let (start_frame, end_frame) = if let Some((s, e)) = range_secs {
            if !s.is_finite() || !e.is_finite() || e <= s {
                return Err("invalid trim range: end must be greater than start".to_string());
            }
            let sf = (s.max(0.0) * SAMPLE_RATE_F64).round() as usize;
            let ef = ((e.max(s) * SAMPLE_RATE_F64).round() as usize).min(stems.total_frames);
            (sf.min(ef), ef)
        } else {
            (0, stems.total_frames)
        };
        Ok(Self {
            stems,
            config: RemixMixConfig {
                tracks: config.tracks,
                master: resolved_master,
            },
            start_frame,
            end_frame,
            cursor_frame: start_frame,
            block_buf: Vec::with_capacity(AAC_FRAME_SAMPLES),
        })
    }
}

impl PcmSource for RemixPcmSource {
    fn sample_rate(&self) -> u32 {
        AUDIO_SAMPLE_RATE
    }

    fn channels(&self) -> u16 {
        AUDIO_CHANNELS
    }

    fn read_interleaved_f32(&mut self, out: &mut [f32]) -> Result<usize, String> {
        let max_frames = out.len() / 2;
        if max_frames == 0 || self.cursor_frame >= self.end_frame {
            return Ok(0);
        }
        let take = max_frames.min(self.end_frame - self.cursor_frame);
        self.block_buf.resize(take, [0.0, 0.0]);
        let total_span = self.end_frame.saturating_sub(self.start_frame);
        let _ = self.stems.render_span_block(
            self.cursor_frame,
            self.start_frame,
            total_span,
            &self.config,
            1.0,
            false,
            &mut self.block_buf,
        );
        for (i, &[l, r]) in self.block_buf.iter().enumerate() {
            out[i * 2] = l;
            out[i * 2 + 1] = r;
        }
        self.cursor_frame += take;
        Ok(take * 2)
    }
}

// ── Live Real-Time Multi-Track Stem Mixer (used by inline clip player & exports) ────────────

enum LiveMixTrackSource {
    StreamingAac(Box<StreamingAacTrackDecoder>),
    #[cfg(test)]
    RawPcm(Vec<[f32; 2]>),
}

struct LiveMixTrackSlot {
    label: String,
    label_low: String,
    is_voice_sidechain: bool,
    source: LiveMixTrackSource,
    dsp: TrackDspState,
}

impl LiveMixTrackSlot {
    fn read_block_with_delay(
        &mut self,
        start_frame: usize,
        delay_ms: i16,
        scratch: &mut [[f32; 2]],
    ) {
        scratch.fill([0.0, 0.0]);
        let delay_samples =
            (i64::from(delay_ms.clamp(-250, 250)) * i64::from(AUDIO_SAMPLE_RATE)) / 1000;
        let src_start = start_frame as i64 - delay_samples;
        let (dst_offset, read_start) = if src_start < 0 {
            let lead = (-src_start) as usize;
            if lead >= scratch.len() {
                return;
            }
            (lead, 0_usize)
        } else {
            (0_usize, src_start as usize)
        };
        let target = &mut scratch[dst_offset..];
        match &mut self.source {
            LiveMixTrackSource::StreamingAac(dec) => {
                if dec.seek_to_48k_frame(read_start).is_ok() {
                    let _ = dec.read_raw_frames(target);
                }
            }
            #[cfg(test)]
            LiveMixTrackSource::RawPcm(pcm) => {
                if read_start >= pcm.len() {
                    return;
                }
                let slice_end = (read_start + target.len()).min(pcm.len());
                let n = slice_end - read_start;
                target[..n].copy_from_slice(&pcm[read_start..slice_end]);
            }
        }
    }
}

/// Bounded-memory (`O(1)` decoded PCM RAM) multi-track 48 kHz stereo stem mixer for real-time
/// synced clip playback, WASAPI audition, MP4/WAV export, and Discord Share.
///
/// Decodes only unmuted non-aggregate stems on demand in rolling `~24 KiB` windows per track,
/// runs per-track channel-strip DSP + cut/duck regions + sidechain auto-ducking + master bus
/// processing, and emits real-time per-track and master L/R VU meter telemetry.
pub struct StreamingLiveMixStems {
    tracks: Vec<LiveMixTrackSlot>,
    total_frames: usize,
    ducker: RemixAutoDucker,
    track_scratch: Vec<[f32; 2]>,
    voice_key_buf: Vec<f32>,
    duck_gain_buf: Vec<f32>,
    last_rendered_end_frame: Option<usize>,
}

impl StreamingLiveMixStems {
    /// Open all non-aggregate remixable audio tracks of `path` as indexed streaming AAC decoders.
    pub fn open(path: &Path) -> Result<Self, String> {
        let streams = open_mp4_audio_track_streams(path).map_err(|e| e.to_string())?;
        let has_isolated_app_stems = streams.iter().any(|t| {
            AudioTrackCategory::from_handler_name(t.label())
                .is_some_and(AudioTrackCategory::is_isolated_app)
        });

        let mut tracks = Vec::new();
        let mut total_frames = 0_usize;
        for stream in streams {
            if is_aggregate_track_label(stream.label(), has_isolated_app_stems) {
                continue;
            }
            let label = stream.label().trim().to_string();
            let label_low = label.to_ascii_lowercase();
            let is_voice_sidechain = is_voice_sidechain_label(&label);
            let decoder = StreamingAacTrackDecoder::new(stream)?;
            total_frames = total_frames.max(decoder.estimated_total_48k_frames());
            tracks.push(LiveMixTrackSlot {
                label,
                label_low,
                is_voice_sidechain,
                source: LiveMixTrackSource::StreamingAac(Box::new(decoder)),
                dsp: TrackDspState::default(),
            });
        }
        if tracks.is_empty() || total_frames == 0 {
            return Err("no remixable audio tracks found in clip".to_string());
        }
        Ok(Self {
            tracks,
            total_frames,
            ducker: RemixAutoDucker::default(),
            track_scratch: Vec::with_capacity(AAC_FRAME_SAMPLES),
            voice_key_buf: Vec::with_capacity(AAC_FRAME_SAMPLES),
            duck_gain_buf: Vec::with_capacity(AAC_FRAME_SAMPLES),
            last_rendered_end_frame: None,
        })
    }

    /// Mix `out_buf.len()` stereo frames starting at `start_frame` using simple track `gains`.
    #[cfg(test)]
    pub fn render_block(
        &mut self,
        start_frame: usize,
        gains: &[RemixTrackGain],
        master_volume: f32,
        master_muted: bool,
        out_buf: &mut [[f32; 2]],
    ) {
        let cfg = RemixMixConfig {
            tracks: gains.to_vec(),
            master: RemixMasterSettings::default(),
        };
        let _ =
            self.render_block_with_config(start_frame, &cfg, master_volume, master_muted, out_buf);
    }

    /// Mix `out_buf.len()` stereo frames starting at `start_frame` using full [`RemixMixConfig`]
    /// (channel-strip DSP, cut/duck regions, sidechain auto-ducking, master fades, normalization,
    /// and soft-knee limiter) and return live per-track + master VU meter telemetry.
    pub fn render_block_with_config(
        &mut self,
        start_frame: usize,
        config: &RemixMixConfig,
        master_volume: f32,
        master_muted: bool,
        out_buf: &mut [[f32; 2]],
    ) -> LiveMixMeterSnapshot {
        self.render_span_block(
            start_frame,
            0,
            self.total_frames,
            config,
            master_volume,
            master_muted,
            out_buf,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_span_block(
        &mut self,
        start_frame: usize,
        span_start_frame: usize,
        span_total_frames: usize,
        config: &RemixMixConfig,
        master_volume: f32,
        master_muted: bool,
        out_buf: &mut [[f32; 2]],
    ) -> LiveMixMeterSnapshot {
        for slot in out_buf.iter_mut() {
            *slot = [0.0, 0.0];
        }
        let n = out_buf.len();
        if n == 0 || start_frame >= self.total_frames {
            return LiveMixMeterSnapshot {
                tracks: self
                    .tracks
                    .iter()
                    .map(|t| TrackMeterLevel {
                        label: t.label.clone(),
                        peak_db: -120.0,
                        rms_db: -120.0,
                    })
                    .collect(),
                ..LiveMixMeterSnapshot::default()
            };
        }

        // Reset filter & envelope state on discontinuous random-access seeks so no stale tails leak.
        if self.last_rendered_end_frame != Some(start_frame) {
            for t in &mut self.tracks {
                t.dsp.reset();
            }
            self.ducker.reset();
        }
        self.last_rendered_end_frame = Some(start_frame + n);

        let any_solo = config.tracks.iter().any(|g| !g.muted && g.solo);
        let auto_duck = config.master.auto_duck_enabled;
        self.track_scratch.resize(n, [0.0, 0.0]);
        if auto_duck {
            self.voice_key_buf.resize(n, 0.0);
            self.voice_key_buf.fill(0.0);
            self.duck_gain_buf.resize(n, 1.0);
            self.duck_gain_buf.fill(1.0);
        }

        let mut track_meters: Vec<TrackMeterLevel> = self
            .tracks
            .iter()
            .map(|t| TrackMeterLevel {
                label: t.label.clone(),
                peak_db: -120.0,
                rms_db: -120.0,
            })
            .collect();

        // Helper closure processing one track index with optional duck gain curve.
        let process_track_idx = |idx: usize,
                                 apply_duck: bool,
                                 record_voice_key: bool,
                                 tracks: &mut [LiveMixTrackSlot],
                                 scratch: &mut [[f32; 2]],
                                 voice_key: &mut [f32],
                                 duck_gains: &[f32],
                                 meters: &mut [TrackMeterLevel],
                                 out: &mut [[f32; 2]]| {
            let track = &mut tracks[idx];
            let Some(cfg) = config
                .tracks
                .iter()
                .find(|g| g.label.trim().eq_ignore_ascii_case(&track.label_low))
            else {
                return;
            };
            let eff = cfg.effective_gain(any_solo);
            if eff <= 0.0 {
                return;
            }
            track.read_block_with_delay(start_frame, cfg.delay_ms, scratch);
            track.dsp.process_block(cfg, scratch);

            let has_regions = !cfg.regions.is_empty();
            let mut pk = 0.0_f32;
            let mut sq_sum = 0.0_f64;
            for (i, (&[sl, sr], dst)) in scratch.iter().zip(out.iter_mut()).enumerate() {
                let mut g = eff;
                if has_regions {
                    let t_secs = (start_frame + i) as f64 / SAMPLE_RATE_F64;
                    g *= cfg.region_gain_at(t_secs);
                }
                if apply_duck {
                    g *= duck_gains[i];
                }
                let l = sl * g;
                let r = sr * g;
                let a = l.abs().max(r.abs());
                pk = pk.max(a);
                sq_sum += 0.5 * (f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r));
                if record_voice_key && a > voice_key[i] {
                    voice_key[i] = a;
                }
                dst[0] += l;
                dst[1] += r;
            }
            let rms = (sq_sum / n as f64).sqrt() as f32;
            meters[idx].peak_db = linear_to_db(pk);
            meters[idx].rms_db = linear_to_db(rms);
        };

        let mut duck_atten_db = 0.0_f32;
        if auto_duck {
            // Pass 1: voice & mic stems drive the sidechain detector.
            for idx in 0..self.tracks.len() {
                if self.tracks[idx].is_voice_sidechain {
                    process_track_idx(
                        idx,
                        false,
                        true,
                        &mut self.tracks,
                        &mut self.track_scratch,
                        &mut self.voice_key_buf,
                        &self.duck_gain_buf,
                        &mut track_meters,
                        out_buf,
                    );
                }
            }
            duck_atten_db = self.ducker.compute_gains(
                &self.voice_key_buf,
                config.master.auto_duck_db,
                &mut self.duck_gain_buf,
            );
            // Pass 2: game, music, browser, and desktop stems receive smooth ducking attenuation.
            for idx in 0..self.tracks.len() {
                if !self.tracks[idx].is_voice_sidechain {
                    process_track_idx(
                        idx,
                        true,
                        false,
                        &mut self.tracks,
                        &mut self.track_scratch,
                        &mut self.voice_key_buf,
                        &self.duck_gain_buf,
                        &mut track_meters,
                        out_buf,
                    );
                }
            }
        } else {
            for idx in 0..self.tracks.len() {
                process_track_idx(
                    idx,
                    false,
                    false,
                    &mut self.tracks,
                    &mut self.track_scratch,
                    &mut self.voice_key_buf,
                    &self.duck_gain_buf,
                    &mut track_meters,
                    out_buf,
                );
            }
        }

        // Master bus: trim + normalize makeup + raised-cosine fades + transparent soft-knee limiter.
        let master_gain = config.master.effective_master_gain();
        let has_fades = config.master.fade_in_tenths > 0 || config.master.fade_out_tenths > 0;
        let span_secs = span_total_frames as f64 / SAMPLE_RATE_F64;
        let player_vol = if master_muted || master_volume <= 0.001 {
            0.0
        } else {
            master_volume.clamp(0.0, 1.0)
        };

        let mut master_peak_l = 0.0_f32;
        let mut master_peak_r = 0.0_f32;
        let mut min_lim_ratio = 1.0_f32;

        for (i, slot) in out_buf.iter_mut().enumerate() {
            let fade = if has_fades {
                let rel_secs =
                    (start_frame + i).saturating_sub(span_start_frame) as f64 / SAMPLE_RATE_F64;
                config.master.fade_multiplier(rel_secs, span_secs)
            } else {
                1.0
            };
            let scale = master_gain * fade;
            let pre_l = slot[0] * scale;
            let pre_r = slot[1] * scale;
            let lim_l = soft_limit_sample(pre_l, REMIX_LIMITER_CEILING).clamp(-1.0, 1.0);
            let lim_r = soft_limit_sample(pre_r, REMIX_LIMITER_CEILING).clamp(-1.0, 1.0);

            let pre_abs = pre_l.abs().max(pre_r.abs());
            if pre_abs > 0.85 {
                let lim_abs = lim_l.abs().max(lim_r.abs());
                min_lim_ratio = min_lim_ratio.min((lim_abs / pre_abs).clamp(0.01, 1.0));
            }
            master_peak_l = master_peak_l.max(lim_l.abs());
            master_peak_r = master_peak_r.max(lim_r.abs());

            slot[0] = lim_l * player_vol;
            slot[1] = lim_r * player_vol;
        }

        let limiter_gr_db = if min_lim_ratio >= 0.995 {
            0.0
        } else {
            linear_to_db(min_lim_ratio).min(0.0)
        };

        LiveMixMeterSnapshot {
            tracks: track_meters,
            master_left_db: linear_to_db(master_peak_l),
            master_right_db: linear_to_db(master_peak_r),
            limiter_gr_db,
            duck_atten_db,
            loading: false,
        }
    }

    #[cfg(test)]
    fn from_raw_pcm_for_test(tracks: Vec<(String, Vec<[f32; 2]>)>) -> Self {
        let total_frames = tracks.iter().map(|(_, p)| p.len()).max().unwrap_or(0);
        Self {
            tracks: tracks
                .into_iter()
                .map(|(lbl, pcm)| {
                    let low = lbl.to_ascii_lowercase();
                    let voice = is_voice_sidechain_label(&lbl);
                    LiveMixTrackSlot {
                        label: lbl,
                        label_low: low,
                        is_voice_sidechain: voice,
                        source: LiveMixTrackSource::RawPcm(pcm),
                        dsp: TrackDspState::default(),
                    }
                })
                .collect(),
            total_frames,
            ducker: RemixAutoDucker::default(),
            track_scratch: Vec::with_capacity(AAC_FRAME_SAMPLES),
            voice_key_buf: Vec::with_capacity(AAC_FRAME_SAMPLES),
            duck_gain_buf: Vec::with_capacity(AAC_FRAME_SAMPLES),
            last_rendered_end_frame: None,
        }
    }

    #[cfg(test)]
    fn max_fifo_len(&self) -> usize {
        self.tracks
            .iter()
            .map(|slot| match &slot.source {
                LiveMixTrackSource::StreamingAac(dec) => dec.fifo_len(),
                LiveMixTrackSource::RawPcm(_) => 0,
            })
            .max()
            .unwrap_or(0)
    }
}

// ── CLI Runner (`wisp remix-clip`) ───────────────────────────────────────────────────────────

pub struct RemixClipCliArgs {
    pub input: PathBuf,
    pub output: Option<PathBuf>,
    pub probe_only: bool,
    pub mute: Vec<String>,
    pub solo: Vec<String>,
    pub gain: Vec<String>,
    pub ack_uncategorized_loss: bool,
    pub bitrate_kbps: u32,
    pub json: bool,
}

pub fn run_remix_clip_cli(args: RemixClipCliArgs) -> Result<(), Box<dyn std::error::Error>> {
    let probe = probe_clip_audio(&args.input)?;

    if args.probe_only {
        if args.json {
            println!("{}", serde_json::to_string_pretty(&probe)?);
        } else {
            println!("=== Wisp Multi-Track Clip Probe ===");
            println!("input:                    {}", args.input.display());
            println!("audio_tracks:             {}", probe.tracks.len());
            println!("supports_remix:           {}", probe.supports_remix());
            println!(
                "has_isolated_app_stems:   {}",
                probe.has_isolated_app_stems()
            );
            println!(
                "uncategorized_in_desktop: {}",
                probe.uncategorized_in_desktop
            );
            if !probe.uncategorized_processes.is_empty() {
                println!(
                    "uncategorized_processes:  {}",
                    probe.uncategorized_processes.join(", ")
                );
            }
            for t in &probe.tracks {
                println!(
                    "  [{}] {:<12} {} Hz {}ch {:.2}s aggregate={} confidence={:?}",
                    t.index,
                    t.label,
                    t.sample_rate,
                    t.channels,
                    t.duration_secs,
                    t.is_aggregate,
                    t.confidence,
                );
            }
        }
        return Ok(());
    }

    let mut gains: Vec<RemixTrackGain> = probe
        .tracks
        .iter()
        .filter(|t| !t.is_aggregate)
        .map(|t| RemixTrackGain::unity(t.label.clone()))
        .collect();

    let available_labels = gains
        .iter()
        .map(|g| g.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    fn find_track<'a>(
        gains: &'a mut [RemixTrackGain],
        flag: &str,
        label: &str,
        available_labels: &str,
    ) -> Result<&'a mut RemixTrackGain, Box<dyn std::error::Error>> {
        gains
            .iter_mut()
            .find(|g| g.label.eq_ignore_ascii_case(label.trim()))
            .ok_or_else(|| {
                format!(
                    "unknown or non-remixable --{flag} track '{label}' (remixable tracks: {available_labels})"
                )
                .into()
            })
    }

    for m in &args.mute {
        find_track(&mut gains, "mute", m, &available_labels)?.muted = true;
    }
    for s in &args.solo {
        find_track(&mut gains, "solo", s, &available_labels)?.solo = true;
    }
    for spec in &args.gain {
        let Some((lbl, pct_raw)) = spec.split_once('=') else {
            return Err(
                format!("invalid --gain '{spec}' (expected Label=Pct, e.g. Music=50)").into(),
            );
        };
        let pct: u16 = pct_raw.trim().parse().map_err(|_| {
            format!("invalid gain percentage in '--gain {spec}' (expected 0..=200)")
        })?;
        if pct > 200 {
            return Err(
                format!("gain percentage {pct} exceeds max 200% in '--gain {spec}'").into(),
            );
        }
        find_track(&mut gains, "gain", lbl, &available_labels)?.gain_pct = pct;
    }

    let output = args
        .output
        .unwrap_or_else(|| unique_derived_clip_path(&args.input, "remix", "_"));

    let summary = export_remixed_clip(&ClipRemixRequest {
        input_path: args.input,
        output_path: output,
        tracks: gains,
        uncategorized_loss_acknowledged: args.ack_uncategorized_loss,
        bitrate_kbps: args.bitrate_kbps,
        master: RemixMasterSettings::default(),
        range_secs: None,
    })?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&summary)?);
    } else {
        println!(
            "remixed={} duration={:.3}s audio_tracks={} silent={} sources=[{}] bytes={} elapsed_ms={:.1}",
            summary.output_path.display(),
            summary.duration_secs,
            summary.audio_tracks_written,
            summary.silent_export,
            summary.mixed_sources.join(","),
            summary.bytes_written,
            summary.elapsed_ms,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    use replay_core::{AvcCodecConfig, EncodedVideoPacket};
    use replay_mux::{PreparedAudioTrack, extract_all_mp4_audio_tracks, write_av_mp4_tracks_file};
    use sha2::{Digest, Sha256};

    const AUDITION_BLOCK_FRAMES: usize = 480;

    fn decode_track_to_48k_stereo(track: &PreparedAudioTrack) -> Result<Vec<[f32; 2]>, String> {
        let (decoded_sr, raw_stereo) =
            NativeAacDecoder::decode_all_stereo(track.config(), track.sample_bytes())
                .map_err(|e| format!("failed to decode AAC track '{}': {e}", track.label()))?;
        if decoded_sr == AUDIO_SAMPLE_RATE || raw_stereo.is_empty() {
            return Ok(raw_stereo);
        }
        let mut resampler = ContinuousResampler::new(decoded_sr, AUDIO_SAMPLE_RATE);
        let mut resampled = Vec::with_capacity(
            ((raw_stereo.len() as u64 * u64::from(AUDIO_SAMPLE_RATE))
                / u64::from(decoded_sr.max(1))) as usize
                + 16,
        );
        resampler.process(&raw_stereo, &mut resampled);
        Ok(resampled)
    }

    fn sine_pcm_f32(freq_hz: f64, amplitude: f32, frames: usize) -> Vec<[f32; 2]> {
        (0..frames)
            .map(|i| {
                let t = i as f64 / f64::from(AUDIO_SAMPLE_RATE);
                let s = ((2.0 * std::f64::consts::PI * freq_hz * t).sin() as f32) * amplitude;
                [s, s]
            })
            .collect()
    }

    fn encode_stereo_aac(
        frames: &[[f32; 2]],
        bitrate_kbps: u32,
    ) -> (replay_core::AudioCodecConfig, Vec<EncodedAudioPacket>) {
        let mut enc =
            NativeAacEncoder::new(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS, bitrate_kbps).expect("enc");
        let cfg = enc.codec_config();
        let mut pkts = Vec::new();
        let mut pcm = Vec::with_capacity(AAC_FRAME_SAMPLES * 4);
        for (idx, chunk) in frames.chunks(AAC_FRAME_SAMPLES).enumerate() {
            pcm.clear();
            for &[l, r] in chunk {
                let li = (l.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                let ri = (r.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                pcm.extend_from_slice(&li.to_le_bytes());
                pcm.extend_from_slice(&ri.to_le_bytes());
            }
            if chunk.len() < AAC_FRAME_SAMPLES {
                pcm.resize(AAC_FRAME_SAMPLES * 4, 0);
            }
            enc.encode_pcm(
                &pcm,
                QpcTimestamp::from_hns(idx as i64 * AAC_FRAME_DURATION_HNS),
                AAC_FRAME_DURATION_HNS,
                &mut pkts,
            )
            .expect("encode_pcm");
        }
        enc.finish(&mut pkts).expect("finish");
        (cfg, pkts)
    }

    fn goertzel_rms(samples: &[[f32; 2]], freq_hz: f64) -> f64 {
        let n = samples.len();
        if n == 0 {
            return 0.0;
        }
        let omega = 2.0 * std::f64::consts::PI * freq_hz / f64::from(AUDIO_SAMPLE_RATE);
        let coeff = 2.0 * omega.cos();
        let mut s_prev = 0.0_f64;
        let mut s_prev2 = 0.0_f64;
        for (i, &[l, r]) in samples.iter().enumerate() {
            // Hann window eliminates spectral leakage between adjacent sine frequencies.
            let w = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos());
            let x = 0.5 * (f64::from(l) + f64::from(r)) * w;
            let s = x + coeff * s_prev - s_prev2;
            s_prev2 = s_prev;
            s_prev = s;
        }
        let power = s_prev2 * s_prev2 + s_prev * s_prev - coeff * s_prev * s_prev2;
        // Compensate for Hann window coherent gain (0.5) and convert peak to RMS (/ sqrt(2)).
        let peak = 4.0 * power.max(0.0).sqrt() / (n as f64);
        peak / std::f64::consts::SQRT_2
    }

    fn ratio_db(measured: f64, reference: f64) -> f64 {
        20.0 * (measured.max(1e-9) / reference.max(1e-9)).log10()
    }

    #[test]
    fn strided_probe_weights_max_size_packet_for_peak_only() {
        let mut probes = Vec::new();
        select_probe_indices(24, 7, &mut probes);
        assert_eq!(
            probes,
            vec![
                BinProbe {
                    packet_idx: 4,
                    contributes_rms: true,
                },
                BinProbe {
                    packet_idx: 7,
                    contributes_rms: false,
                },
                BinProbe {
                    packet_idx: 12,
                    contributes_rms: true,
                },
                BinProbe {
                    packet_idx: 20,
                    contributes_rms: true,
                },
            ]
        );
    }

    #[test]
    fn strided_probe_weights_uniform_packet_when_it_is_also_max_size() {
        let mut probes = Vec::new();
        select_probe_indices(24, 12, &mut probes);
        assert_eq!(
            probes,
            vec![
                BinProbe {
                    packet_idx: 4,
                    contributes_rms: true,
                },
                BinProbe {
                    packet_idx: 12,
                    contributes_rms: true,
                },
                BinProbe {
                    packet_idx: 20,
                    contributes_rms: true,
                },
            ]
        );
    }

    fn sha256_file(path: &Path) -> [u8; 32] {
        let data = fs::read(path).expect("read file for sha256");
        let mut hasher = Sha256::new();
        hasher.update(&data);
        hasher.finalize().into()
    }

    fn make_synthetic_video_packets(count: i64) -> (AvcCodecConfig, Vec<EncodedVideoPacket>) {
        let vcfg = AvcCodecConfig {
            sps: vec![0x67, 0x64, 0x00, 0x28, 0xAC],
            pps: vec![0x68, 0xEE, 0x3C, 0x80],
            width: 1920,
            height: 1080,
            fps: 60,
        };
        let frame_hns = HNS_PER_SECOND / 60;
        let pkts = (0..count)
            .map(|i| {
                let is_idr = i % 60 == 0;
                let nal = if is_idr { 0x65_u8 } else { 0x41_u8 };
                EncodedVideoPacket {
                    pts_hns: QpcTimestamp::from_hns(i * frame_hns),
                    dts_hns: QpcTimestamp::from_hns(i * frame_hns),
                    duration_hns: frame_hns,
                    is_keyframe: is_idr,
                    data: Arc::from([0, 0, 0, 1, nal, (i & 0xFF) as u8, 0x3C, 0xC3]),
                }
            })
            .collect();
        (vcfg, pkts)
    }

    #[test]
    fn seven_track_remix_mutes_voicechat_below_minus_40db_and_preserves_original_and_video() {
        let dir = std::env::temp_dir().join(format!("wisp_p303_remix_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("clip_7t.mp4");
        let out = dir.join("clip_7t_remix.mp4");
        let silent_out = dir.join("clip_7t_silent.mp4");

        let total_frames = AUDIO_SAMPLE_RATE as usize * 2; // 2.0 seconds
        let amp = 0.14_f32;
        let game = sine_pcm_f32(430.0, amp, total_frames);
        let voice = sine_pcm_f32(790.0, amp, total_frames);
        let browser = sine_pcm_f32(1270.0, amp, total_frames);
        let music = sine_pcm_f32(1810.0, amp, total_frames);
        let mic = sine_pcm_f32(2570.0, amp, total_frames);

        // DesktopAll = Game + VoiceChat + Browsers + Music; MasterMix = DesktopAll + Microphone.
        let desktop_all: Vec<[f32; 2]> = (0..total_frames)
            .map(|i| {
                [
                    game[i][0] + voice[i][0] + browser[i][0] + music[i][0],
                    game[i][1] + voice[i][1] + browser[i][1] + music[i][1],
                ]
            })
            .collect();
        let master_mix: Vec<[f32; 2]> = (0..total_frames)
            .map(|i| [desktop_all[i][0] + mic[i][0], desktop_all[i][1] + mic[i][1]])
            .collect();

        let (acfg, p_master) = encode_stereo_aac(&master_mix, 256);
        let (_, p_desktop) = encode_stereo_aac(&desktop_all, 256);
        let (_, p_game) = encode_stereo_aac(&game, 256);
        let (_, p_voice) = encode_stereo_aac(&voice, 256);
        let (_, p_browser) = encode_stereo_aac(&browser, 256);
        let (_, p_music) = encode_stereo_aac(&music, 256);
        let (_, p_mic) = encode_stereo_aac(&mic, 256);

        let (vcfg, v_pkts) = make_synthetic_video_packets(120);
        write_av_mp4_tracks_file(
            &src,
            &vcfg,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "MasterMix",
                    config: &acfg,
                    packets: &p_master,
                },
                NamedAudioTrackInput {
                    label: "DesktopAll",
                    config: &acfg,
                    packets: &p_desktop,
                },
                NamedAudioTrackInput {
                    label: "Game",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "VoiceChat",
                    config: &acfg,
                    packets: &p_voice,
                },
                NamedAudioTrackInput {
                    label: "Browsers",
                    config: &acfg,
                    packets: &p_browser,
                },
                NamedAudioTrackInput {
                    label: "Music",
                    config: &acfg,
                    packets: &p_music,
                },
                NamedAudioTrackInput {
                    label: "Microphone",
                    config: &acfg,
                    packets: &p_mic,
                },
            ],
        )
        .expect("write 7-track source mp4");

        // Write sidecar manifest with uncategorized audio to verify disclosure enforcement.
        let manifest = CaptureManifest {
            uncategorized_in_desktop: true,
            uncategorized_processes: vec!["soundboard.exe".to_string()],
            ..CaptureManifest::default()
        };
        write_bytes_atomic(
            &audio_manifest_sidecar_path(&src),
            "tmp",
            serde_json::to_string_pretty(&manifest)
                .expect("json")
                .as_bytes(),
        )
        .expect("write sidecar");

        let orig_sha = sha256_file(&src);

        // 1. Probe verifies 7 tracks, aggregate flags, and manifest metadata.
        let probed = probe_clip_audio(&src).expect("probe");
        assert_eq!(probed.tracks.len(), 7);
        assert!(probed.supports_remix());
        assert!(probed.has_isolated_app_stems());
        assert!(probed.uncategorized_in_desktop);
        assert!(probed.tracks[0].is_aggregate);
        assert!(probed.tracks[1].is_aggregate);
        assert!(!probed.tracks[2].is_aggregate);

        // 2. Reject aggregate track in selective remix.
        let agg_err = export_remixed_clip(&ClipRemixRequest {
            input_path: src.clone(),
            output_path: out.clone(),
            tracks: vec![
                RemixTrackGain::unity("DesktopAll"),
                RemixTrackGain::unity("Microphone"),
            ],
            uncategorized_loss_acknowledged: true,
            bitrate_kbps: 256,
            master: RemixMasterSettings::default(),
            range_secs: None,
        })
        .expect_err("must reject aggregate DesktopAll");
        assert!(agg_err.contains("aggregate track"), "err={agg_err}");

        // 3. Reject missing uncategorized disclosure acknowledgment.
        let disc_err = export_remixed_clip(&ClipRemixRequest {
            input_path: src.clone(),
            output_path: out.clone(),
            tracks: vec![RemixTrackGain::unity("Game")],
            uncategorized_loss_acknowledged: false,
            bitrate_kbps: 256,
            master: RemixMasterSettings::default(),
            range_secs: None,
        })
        .expect_err("must require uncategorized disclosure");
        assert!(disc_err.contains("uncategorized"), "err={disc_err}");

        // 4. Export selective remix: mute VoiceChat (790 Hz), lower Music (1810 Hz) to 50% (-6 dB),
        //    keep Game (430 Hz), Browsers (1270 Hz), Microphone (2570 Hz) at 100%.
        let mut voice_muted = RemixTrackGain::unity("VoiceChat");
        voice_muted.muted = true;
        let mut music_half = RemixTrackGain::unity("Music");
        music_half.gain_pct = 50;

        let summary = export_remixed_clip(&ClipRemixRequest {
            input_path: src.clone(),
            output_path: out.clone(),
            tracks: vec![
                RemixTrackGain::unity("Game"),
                voice_muted,
                RemixTrackGain::unity("Browsers"),
                music_half,
                RemixTrackGain::unity("Microphone"),
            ],
            uncategorized_loss_acknowledged: true,
            bitrate_kbps: 256,
            master: RemixMasterSettings::default(),
            range_secs: None,
        })
        .expect("export remix");

        assert_eq!(summary.audio_tracks_written, 1);
        assert!(!summary.silent_export);
        assert_eq!(
            summary.mixed_sources,
            vec!["Game", "Browsers", "Music", "Microphone"]
        );

        // Original MP4 SHA-256 must be untouched.
        assert_eq!(sha256_file(&src), orig_sha);

        // Exported MP4 must have exactly 1 flattened `"Remix"` stream with `alternate_group = 0`.
        let out_tracks = probe_mp4_audio_tracks(&out).expect("probe remixed mp4");
        assert_eq!(out_tracks.len(), 1);
        assert_eq!(out_tracks[0].label, "Remix");
        assert_eq!(out_tracks[0].alternate_group, 0);
        assert_eq!(out_tracks[0].tkhd_flags, 0x03);

        // Decode exported `"Remix"` via pure-Rust `NativeAacDecoder` and verify spectral levels!
        let extracted_remix = extract_all_mp4_audio_tracks(&out).expect("extract remix");
        assert_eq!(extracted_remix.len(), 1);
        let decoded = decode_track_to_48k_stereo(&extracted_remix[0]).expect("decode remix");
        let steady = &decoded[12_000..decoded.len().saturating_sub(12_000)];
        let ref_rms = f64::from(amp) / std::f64::consts::SQRT_2;

        let game_db = ratio_db(goertzel_rms(steady, 430.0), ref_rms);
        let voice_db = ratio_db(goertzel_rms(steady, 790.0), ref_rms);
        let browser_db = ratio_db(goertzel_rms(steady, 1270.0), ref_rms);
        let music_db = ratio_db(goertzel_rms(steady, 1810.0), ref_rms);
        let mic_db = ratio_db(goertzel_rms(steady, 2570.0), ref_rms);

        assert!(game_db.abs() < 1.0, "Game tone error {game_db:.2} dB");
        assert!(
            browser_db.abs() < 1.0,
            "Browsers tone error {browser_db:.2} dB"
        );
        assert!(mic_db.abs() < 1.0, "Mic tone error {mic_db:.2} dB");
        assert!(
            (music_db - (-6.02)).abs() < 1.0,
            "Music 50% expected ~-6.0 dB, got {music_db:.2} dB"
        );
        assert!(
            voice_db <= -40.0,
            "Muted VoiceChat must be <= -40 dB, got {voice_db:.2} dB"
        );

        // 5. All-muted export produces valid silent video-only MP4.
        let mut game_muted = RemixTrackGain::unity("Game");
        game_muted.muted = true;
        let silent_sum = export_remixed_clip(&ClipRemixRequest {
            input_path: src.clone(),
            output_path: silent_out.clone(),
            tracks: vec![game_muted],
            uncategorized_loss_acknowledged: true,
            bitrate_kbps: 192,
            master: RemixMasterSettings::default(),
            range_secs: None,
        })
        .expect("silent export");
        assert!(silent_sum.silent_export);
        assert_eq!(silent_sum.audio_tracks_written, 0);
        assert!(
            probe_mp4_audio_tracks(&silent_out)
                .expect("probe silent")
                .is_empty()
        );
        assert_eq!(sha256_file(&src), orig_sha);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_two_track_clip_remixes_cleanly_without_sidecar_manifest() {
        let dir =
            std::env::temp_dir().join(format!("wisp_p303_legacy2t_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("clip_2t.mp4");
        let out = dir.join("clip_2t_remix.mp4");

        let total_frames = AUDIO_SAMPLE_RATE as usize; // 1.0s
        let amp = 0.2_f32;
        let sys = sine_pcm_f32(520.0, amp, total_frames);
        let mic = sine_pcm_f32(1480.0, amp, total_frames);
        let (acfg, p_sys) = encode_stereo_aac(&sys, 192);
        let (_, p_mic) = encode_stereo_aac(&mic, 192);
        let (vcfg, v_pkts) = make_synthetic_video_packets(60);

        write_av_mp4_tracks_file(
            &src,
            &vcfg,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "SystemSound",
                    config: &acfg,
                    packets: &p_sys,
                },
                NamedAudioTrackInput {
                    label: "Microphone",
                    config: &acfg,
                    packets: &p_mic,
                },
            ],
        )
        .expect("write 2-track mp4");

        let probe = probe_clip_audio(&src).expect("probe 2t");
        assert!(probe.supports_remix());
        assert!(!probe.has_isolated_app_stems());
        assert!(probe.tracks.iter().all(|t| !t.is_aggregate));

        // Mute Microphone on legacy 2-track clip -> keeps SystemSound cleanly.
        let mut mic_muted = RemixTrackGain::unity("Microphone");
        mic_muted.muted = true;
        let sum = export_remixed_clip(&ClipRemixRequest {
            input_path: src.clone(),
            output_path: out.clone(),
            tracks: vec![RemixTrackGain::unity("SystemSound"), mic_muted],
            uncategorized_loss_acknowledged: false,
            bitrate_kbps: 192,
            master: RemixMasterSettings::default(),
            range_secs: None,
        })
        .expect("export 2t remix");
        assert_eq!(sum.audio_tracks_written, 1);
        assert_eq!(sum.mixed_sources, vec!["SystemSound"]);

        let extracted = extract_all_mp4_audio_tracks(&out).expect("extract");
        let decoded = decode_track_to_48k_stereo(&extracted[0]).expect("decode");
        let steady = &decoded[8_000..decoded.len().saturating_sub(8_000)];
        let ref_rms = f64::from(amp) / std::f64::consts::SQRT_2;
        assert!(ratio_db(goertzel_rms(steady, 520.0), ref_rms).abs() < 1.0);
        assert!(ratio_db(goertzel_rms(steady, 1480.0), ref_rms) <= -40.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn soft_knee_limiter_is_identity_below_knee_and_bounded_above() {
        assert_eq!(soft_limit_sample(0.0, REMIX_LIMITER_CEILING), 0.0);
        assert_eq!(soft_limit_sample(0.5, REMIX_LIMITER_CEILING), 0.5);
        assert_eq!(soft_limit_sample(-0.9, REMIX_LIMITER_CEILING), -0.9);
        assert!(
            soft_limit_sample(1.5, REMIX_LIMITER_CEILING) > 0.90
                && soft_limit_sample(1.5, REMIX_LIMITER_CEILING) < 0.996
        );
        assert!(
            soft_limit_sample(-4.0, REMIX_LIMITER_CEILING) < -0.90
                && soft_limit_sample(-4.0, REMIX_LIMITER_CEILING) > -0.996
        );
    }

    #[test]
    fn decoded_live_mix_stems_respects_mute_solo_gain_and_master_controls() {
        let mut stems = StreamingLiveMixStems::from_raw_pcm_for_test(vec![
            ("game".to_string(), vec![[0.2, 0.2]; 16]),
            ("browsers".to_string(), vec![[0.5, -0.5]; 16]),
        ]);
        let mut out = vec![[0.0_f32; 2]; 4];

        // Muting Browsers leaves only Game cleanly at unity.
        let mut browsers_muted = RemixTrackGain::unity("Browsers");
        browsers_muted.muted = true;
        stems.render_block(
            0,
            &[RemixTrackGain::unity("Game"), browsers_muted],
            1.0,
            false,
            &mut out,
        );
        assert!((out[0][0] - 0.2).abs() < 1e-6);
        assert!((out[0][1] - 0.2).abs() < 1e-6);

        // Soloing Browsers silences Game and scales by master volume (0.5).
        let mut browsers_solo = RemixTrackGain::unity("Browsers");
        browsers_solo.solo = true;
        stems.render_block(
            0,
            &[RemixTrackGain::unity("Game"), browsers_solo],
            0.5,
            false,
            &mut out,
        );
        assert!((out[0][0] - 0.25).abs() < 1e-6);
        assert!((out[0][1] + 0.25).abs() < 1e-6);

        // Master mute zeroes everything regardless of per-track sliders.
        stems.render_block(
            0,
            &[
                RemixTrackGain::unity("Game"),
                RemixTrackGain::unity("Browsers"),
            ],
            1.0,
            true,
            &mut out,
        );
        assert_eq!(out[0], [0.0, 0.0]);
    }

    #[test]
    fn streaming_live_mix_stems_matches_sequential_and_mid_clip_seeks_with_bounded_fifo() {
        let dir = std::env::temp_dir().join(format!("wisp_p303_stream_mix_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("clip_stream_7t.mp4");

        let total_frames = AUDIO_SAMPLE_RATE as usize * 2; // 2.0 s
        let amp = 0.14_f32;
        let game = sine_pcm_f32(430.0, amp, total_frames);
        let voice = sine_pcm_f32(790.0, amp, total_frames);
        let browser = sine_pcm_f32(1270.0, amp, total_frames);
        let music = sine_pcm_f32(1810.0, amp, total_frames);
        let mic = sine_pcm_f32(2570.0, amp, total_frames);

        let (acfg, p_game) = encode_stereo_aac(&game, 192);
        let (_, p_voice) = encode_stereo_aac(&voice, 192);
        let (_, p_browser) = encode_stereo_aac(&browser, 192);
        let (_, p_music) = encode_stereo_aac(&music, 192);
        let (_, p_mic) = encode_stereo_aac(&mic, 192);
        let (vcfg, v_pkts) = make_synthetic_video_packets(120);

        write_av_mp4_tracks_file(
            &src,
            &vcfg,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "MasterMix",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "DesktopAll",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "Game",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "VoiceChat",
                    config: &acfg,
                    packets: &p_voice,
                },
                NamedAudioTrackInput {
                    label: "Browsers",
                    config: &acfg,
                    packets: &p_browser,
                },
                NamedAudioTrackInput {
                    label: "Music",
                    config: &acfg,
                    packets: &p_music,
                },
                NamedAudioTrackInput {
                    label: "Microphone",
                    config: &acfg,
                    packets: &p_mic,
                },
            ],
        )
        .expect("write 7t stream mp4");

        let mut stems = StreamingLiveMixStems::open(&src).expect("open streaming live mix");
        let mut voice_muted = RemixTrackGain::unity("VoiceChat");
        voice_muted.muted = true;
        let gains_pass1 = vec![
            RemixTrackGain::unity("Game"),
            voice_muted,
            RemixTrackGain::unity("Browsers"),
            RemixTrackGain::unity("Music"),
            RemixTrackGain::unity("Microphone"),
        ];

        // 1. Sequential streaming playback in 10 ms blocks with VoiceChat muted.
        let mut rendered = Vec::with_capacity(total_frames);
        let mut block = vec![[0.0_f32; 2]; AUDITION_BLOCK_FRAMES];
        let mut peak_fifo = 0_usize;
        let mut cursor = 0_usize;
        while cursor + AUDITION_BLOCK_FRAMES <= total_frames {
            stems.render_block(cursor, &gains_pass1, 1.0, false, &mut block);
            peak_fifo = peak_fifo.max(stems.max_fifo_len());
            rendered.extend_from_slice(&block);
            cursor += AUDITION_BLOCK_FRAMES;
        }
        assert!(
            peak_fifo <= 3072,
            "streaming FIFO must stay O(1) bounded (<= 3072 frames / ~24 KiB per track), got {peak_fifo}"
        );
        let steady = &rendered[12_000..rendered.len() - 12_000];
        let ref_rms = f64::from(amp) / std::f64::consts::SQRT_2;
        assert!(ratio_db(goertzel_rms(steady, 430.0), ref_rms).abs() < 1.0);
        assert!(ratio_db(goertzel_rms(steady, 790.0), ref_rms) <= -40.0);
        assert!(ratio_db(goertzel_rms(steady, 1270.0), ref_rms).abs() < 1.0);
        assert!(ratio_db(goertzel_rms(steady, 1810.0), ref_rms).abs() < 1.0);
        assert!(ratio_db(goertzel_rms(steady, 2570.0), ref_rms).abs() < 1.0);

        // 2. Random-access backward seek to t=0.60s, unmuting VoiceChat and muting Game.
        let mut game_muted = RemixTrackGain::unity("Game");
        game_muted.muted = true;
        let gains_pass2 = vec![
            game_muted,
            RemixTrackGain::unity("VoiceChat"),
            RemixTrackGain::unity("Browsers"),
            RemixTrackGain::unity("Music"),
            RemixTrackGain::unity("Microphone"),
        ];
        let mut sought = Vec::with_capacity(AUDIO_SAMPLE_RATE as usize);
        let seek_start = (AUDIO_SAMPLE_RATE as usize * 6) / 10; // 0.60 s (non-packet-aligned!)
        let mut s_cursor = seek_start;
        for _ in 0..80 {
            stems.render_block(s_cursor, &gains_pass2, 1.0, false, &mut block);
            peak_fifo = peak_fifo.max(stems.max_fifo_len());
            sought.extend_from_slice(&block);
            s_cursor += AUDITION_BLOCK_FRAMES;
        }
        assert!(peak_fifo <= 3072, "post-seek FIFO overflow: {peak_fifo}");
        let sought_steady = &sought[2_400..sought.len() - 2_400];
        assert!(
            ratio_db(goertzel_rms(sought_steady, 790.0), ref_rms).abs() < 1.0,
            "unmuted VoiceChat after mid-clip seek must decode accurately"
        );
        assert!(
            ratio_db(goertzel_rms(sought_steady, 430.0), ref_rms) <= -40.0,
            "muted Game after seek must be silent"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_manifest_sidecar_reads_legacy_root_and_copies_to_canonical_wisp_dir() {
        let dir =
            std::env::temp_dir().join(format!("wisp_remix_legacy_manifest_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let src = dir.join("old_clip.mp4");
        let dst = dir.join("old_clip_trim.mp4");
        fs::write(&src, b"mp4").expect("src mp4");
        fs::write(&dst, b"mp4").expect("dst mp4");

        let manifest = CaptureManifest {
            uncategorized_in_desktop: true,
            uncategorized_processes: vec!["legacy_app.exe".to_string()],
            ..CaptureManifest::default()
        };
        let legacy_path = replay_core::legacy_audio_manifest_sidecar_path(&src);
        fs::write(
            &legacy_path,
            serde_json::to_string_pretty(&manifest).expect("json"),
        )
        .expect("write legacy audio manifest");

        let loaded = load_audio_manifest(&src).expect("load legacy manifest");
        assert!(loaded.uncategorized_in_desktop);
        assert_eq!(loaded.uncategorized_processes, vec!["legacy_app.exe"]);

        copy_audio_manifest_sidecar(&src, &dst);
        let dst_canonical = audio_manifest_sidecar_path(&dst);
        assert!(
            dst_canonical.is_file(),
            "copied manifest must land under .wisp/audio/"
        );
        assert!(
            !replay_core::legacy_audio_manifest_sidecar_path(&dst).exists(),
            "copied manifest must not clutter clips root"
        );
        let dst_loaded = load_audio_manifest(&dst).expect("load copied canonical manifest");
        assert_eq!(dst_loaded.uncategorized_processes, vec!["legacy_app.exe"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn waveform_scanner_detects_active_and_silent_stems() {
        let dir = std::env::temp_dir().join(format!("wisp_p303_wave_scan_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("clip_wf.mp4");

        let total_frames = AUDIO_SAMPLE_RATE as usize; // 1.0 s
        let game = sine_pcm_f32(500.0, 0.4, total_frames);
        let silence = vec![[0.0_f32; 2]; total_frames];
        let (acfg, p_game) = encode_stereo_aac(&game, 192);
        let (_, p_silent) = encode_stereo_aac(&silence, 192);
        let (vcfg, v_pkts) = make_synthetic_video_packets(60);

        write_av_mp4_tracks_file(
            &src,
            &vcfg,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "MasterMix",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "DesktopAll",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "Game",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "Music",
                    config: &acfg,
                    packets: &p_silent,
                },
            ],
        )
        .expect("write mp4");

        let wf = scan_clip_audio_waveforms(&src, 128).expect("scan waveforms");
        // Aggregates excluded: only Game and Music scanned.
        assert_eq!(wf.tracks.len(), 2);
        let wf_game = wf
            .tracks
            .iter()
            .find(|t| t.label == "Game")
            .expect("Game wf");
        let wf_music = wf
            .tracks
            .iter()
            .find(|t| t.label == "Music")
            .expect("Music wf");
        assert_eq!(wf_game.peaks.len(), 128);
        assert!(!wf_game.is_silent);
        assert!(wf_game.peak_db > -12.0 && wf_game.peak_db < -4.0);
        assert!(wf_music.is_silent);
        assert!(wf_music.peak_db < -65.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn channel_strip_dsp_regions_auto_duck_delay_and_live_meters_work() {
        let sr = AUDIO_SAMPLE_RATE as usize;
        let total = sr * 2; // 2.0 s

        // 1. Mono sum + hard-right pan + 85 Hz HPF + mid EQ + cut region [0.4..0.8]
        let mut left_only_rumble_and_voice = Vec::with_capacity(total);
        for i in 0..total {
            let t = i as f64 / SAMPLE_RATE_F64;
            let s = (2.0 * PI * 40.0 * t).sin() as f32 * 0.25
                + (2.0 * PI * 1800.0 * t).sin() as f32 * 0.12;
            left_only_rumble_and_voice.push([s, 0.0]);
        }
        let game_bed = sine_pcm_f32(1000.0, 0.35, total);

        let mut stems = StreamingLiveMixStems::from_raw_pcm_for_test(vec![
            ("Game".to_string(), game_bed),
            ("Microphone".to_string(), left_only_rumble_and_voice),
        ]);

        let mut mic_cfg = RemixTrackGain::unity("Microphone");
        mic_cfg.mono = true;
        mic_cfg.pan = 100; // hard right -> L must be ~0, R carries centered signal
        mic_cfg.hpf_enabled = true;
        mic_cfg.eq_mid_db = 6;
        mic_cfg
            .regions
            .push(replay_core::RemixMuteRegion::mute(0.4, 0.8));

        let mut game_cfg = RemixTrackGain::unity("Game");
        game_cfg.muted = true; // isolate Microphone first

        let mix_cfg = RemixMixConfig {
            tracks: vec![game_cfg, mic_cfg],
            master: RemixMasterSettings::default(),
        };

        let mut out = Vec::with_capacity(total);
        let mut block = vec![[0.0_f32; 2]; AUDITION_BLOCK_FRAMES];
        let mut last_meters = LiveMixMeterSnapshot::default();
        let mut cur = 0;
        while cur + AUDITION_BLOCK_FRAMES <= total {
            last_meters = stems.render_block_with_config(cur, &mix_cfg, 1.0, false, &mut block);
            out.extend_from_slice(&block);
            cur += AUDITION_BLOCK_FRAMES;
        }

        // Active meters populated cleanly for Mic (and muted for Game)
        let mic_m = last_meters
            .tracks
            .iter()
            .find(|m| m.label == "Microphone")
            .expect("mic meter");
        let game_m = last_meters
            .tracks
            .iter()
            .find(|m| m.label == "Game")
            .expect("game meter");
        assert!(mic_m.peak_db > -25.0);
        assert!(game_m.peak_db <= -119.0);
        assert!(last_meters.master_right_db > -25.0);
        assert!(last_meters.master_left_db <= -80.0);

        // Inside the cut region [0.45..0.75], audio must be silenced (< -60 dB)
        let cut_slice = &out[(sr * 45) / 100..(sr * 75) / 100];
        let cut_peak = cut_slice
            .iter()
            .fold(0.0_f32, |acc, &[l, r]| acc.max(l.abs()).max(r.abs()));
        assert!(
            cut_peak < 1e-4,
            "expected silence inside cut region, got {cut_peak}"
        );

        // Outside the cut region [1.0..1.8], 40 Hz rumble must be strongly attenuated vs boosted 1.8 kHz
        let post_slice = &out[sr..(sr * 18) / 10];
        let r_only: Vec<[f32; 2]> = post_slice.iter().map(|&[_, r]| [r, r]).collect();
        let rumble_rms = goertzel_rms(&r_only, 40.0);
        let voice_rms = goertzel_rms(&r_only, 1800.0);
        assert!(
            ratio_db(voice_rms, rumble_rms) > 12.0,
            "HPF + mid boost should strongly favor 1.8 kHz over 40 Hz rumble"
        );

        // 2. Sidechain Auto-Duck: Game attenuated while Mic speaks
        let mut duck_stems = StreamingLiveMixStems::from_raw_pcm_for_test(vec![
            ("Game".to_string(), sine_pcm_f32(1000.0, 0.35, sr)),
            ("Microphone".to_string(), sine_pcm_f32(400.0, 0.25, sr)),
        ]);
        let duck_cfg = RemixMixConfig {
            tracks: vec![
                RemixTrackGain::unity("Game"),
                RemixTrackGain::unity("Microphone"),
            ],
            master: RemixMasterSettings {
                auto_duck_enabled: true,
                auto_duck_db: 12,
                ..RemixMasterSettings::default()
            },
        };
        let mut duck_out = Vec::with_capacity(sr);
        let mut min_duck_atten = 0.0_f32;
        for step in 0..(sr / AUDITION_BLOCK_FRAMES) {
            let m = duck_stems.render_block_with_config(
                step * AUDITION_BLOCK_FRAMES,
                &duck_cfg,
                1.0,
                false,
                &mut block,
            );
            min_duck_atten = min_duck_atten.min(m.duck_atten_db);
            duck_out.extend_from_slice(&block);
        }
        assert!(
            min_duck_atten < -9.0,
            "expected >9 dB sidechain duck attenuation, got {min_duck_atten:.2} dB"
        );
        let steady = &duck_out[sr / 3..(sr * 9) / 10];
        let game_ref = 0.35_f64 / std::f64::consts::SQRT_2;
        assert!(
            ratio_db(goertzel_rms(steady, 1000.0), game_ref) < -9.0,
            "Game tone must be ducked while Microphone speaks"
        );

        // 3. Per-track positive delay_ms shifts an impulse forward cleanly
        let mut impulse = vec![[0.0_f32; 2]; sr];
        impulse[1000] = [0.8, 0.8];
        let mut delay_stems =
            StreamingLiveMixStems::from_raw_pcm_for_test(vec![("Game".to_string(), impulse)]);
        let mut delayed_track = RemixTrackGain::unity("Game");
        delayed_track.delay_ms = 50; // +2400 samples -> lands at frame 3400
        let delay_cfg = RemixMixConfig {
            tracks: vec![delayed_track],
            master: RemixMasterSettings::default(),
        };
        let mut delay_out = vec![[0.0_f32; 2]; 4800];
        let _ = delay_stems.render_block_with_config(0, &delay_cfg, 1.0, false, &mut delay_out);
        assert!(delay_out[1000][0].abs() < 1e-5);
        assert!((delay_out[3400][0] - 0.8).abs() < 1e-4);
    }

    #[test]
    fn wav_mixdown_trimmed_remix_and_discord_pcm_source_export_cleanly() {
        let dir = std::env::temp_dir().join(format!("wisp_p303_wav_pcm_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("clip_src.mp4");
        let wav_out = dir.join("clip_src_remix.wav");
        let trimmed_mp4 = dir.join("clip_src_trim_remix.mp4");

        let total_frames = AUDIO_SAMPLE_RATE as usize * 2; // 2.0 s
        let amp = 0.2_f32;
        let game = sine_pcm_f32(520.0, amp, total_frames);
        let voice = sine_pcm_f32(1480.0, amp, total_frames);
        let (acfg, p_game) = encode_stereo_aac(&game, 192);
        let (_, p_voice) = encode_stereo_aac(&voice, 192);
        let (vcfg, v_pkts) = make_synthetic_video_packets(120);

        write_av_mp4_tracks_file(
            &src,
            &vcfg,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "MasterMix",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "Game",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "VoiceChat",
                    config: &acfg,
                    packets: &p_voice,
                },
            ],
        )
        .expect("write src mp4");

        let orig_sha = sha256_file(&src);
        let mut voice_muted = RemixTrackGain::unity("VoiceChat");
        voice_muted.muted = true;
        let tracks = vec![RemixTrackGain::unity("Game"), voice_muted];

        // 1. Standalone 48 kHz 16-bit stereo WAV mixdown
        let wav_sum = export_remixed_wav(&ClipRemixRequest {
            input_path: src.clone(),
            output_path: wav_out.clone(),
            tracks: tracks.clone(),
            uncategorized_loss_acknowledged: true,
            bitrate_kbps: 192,
            master: RemixMasterSettings::default(),
            range_secs: None,
        })
        .expect("export wav");
        assert_eq!(wav_sum.audio_tracks_written, 1);
        let wav_bytes = fs::read(&wav_out).expect("read wav");
        assert!(wav_bytes.len() > 44);
        assert_eq!(&wav_bytes[0..4], b"RIFF");
        assert_eq!(&wav_bytes[8..12], b"WAVE");
        assert_eq!(&wav_bytes[36..40], b"data");
        let ch = u16::from_le_bytes([wav_bytes[22], wav_bytes[23]]);
        let sr = u32::from_le_bytes([wav_bytes[24], wav_bytes[25], wav_bytes[26], wav_bytes[27]]);
        assert_eq!(ch, 2);
        assert_eq!(sr, 48_000);

        // 2. Trimmed + remixed lossless-video MP4 export [1.0..2.0]
        let trim_sum = export_remixed_clip(&ClipRemixRequest {
            input_path: src.clone(),
            output_path: trimmed_mp4.clone(),
            tracks: tracks.clone(),
            uncategorized_loss_acknowledged: true,
            bitrate_kbps: 192,
            master: RemixMasterSettings::default(),
            range_secs: Some((1.0, 2.0)),
        })
        .expect("export trimmed remix");
        assert_eq!(trim_sum.audio_tracks_written, 1);
        assert!(trim_sum.duration_secs <= 1.25 && trim_sum.duration_secs >= 0.8);
        assert_eq!(sha256_file(&src), orig_sha);

        // 3. Streaming Discord PcmSource adapter
        let mut pcm_src = RemixPcmSource::open(
            &src,
            RemixMixConfig {
                tracks,
                master: RemixMasterSettings::default(),
            },
            true,
            Some((0.5, 1.5)),
        )
        .expect("open RemixPcmSource");
        assert_eq!(pcm_src.sample_rate(), 48_000);
        assert_eq!(pcm_src.channels(), 2);
        let mut total_scalars = 0_usize;
        let mut buf = vec![0.0_f32; 2048];
        loop {
            let n = pcm_src.read_interleaved_f32(&mut buf).expect("read pcm");
            if n == 0 {
                break;
            }
            total_scalars += n;
        }
        assert_eq!(total_scalars, AUDIO_SAMPLE_RATE as usize * 2);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Reference legacy sequential scanner using `StreamingAacTrackDecoder` + per-sample bin
    /// division, used only to verify short-clip bit/value parity.
    fn legacy_sequential_scan_waveforms(
        path: &Path,
        bins: usize,
    ) -> Result<ClipAudioWaveforms, String> {
        let bins = bins.clamp(64, 512);
        let streams = open_mp4_audio_track_streams(path).map_err(|e| e.to_string())?;
        let has_isolated_app_stems = streams.iter().any(|t| {
            AudioTrackCategory::from_handler_name(t.label())
                .is_some_and(AudioTrackCategory::is_isolated_app)
        });
        let mut tracks_out = Vec::new();
        let mut max_duration_secs = 0.0_f64;
        let mut block = [[0.0_f32; 2]; AAC_FRAME_SAMPLES];

        for stream in streams {
            if is_aggregate_track_label(stream.label(), has_isolated_app_stems) {
                continue;
            }
            let label = stream.label().to_string();
            let mut dec = StreamingAacTrackDecoder::new(stream)?;
            let est_frames = dec.estimated_total_48k_frames().max(1);
            let mut peaks = vec![0.0_f32; bins];
            let mut sum_sq = vec![0.0_f64; bins];
            let mut counts = vec![0_usize; bins];
            let mut overall_peak = 0.0_f32;
            let mut overall_sum_sq = 0.0_f64;
            let mut total_read = 0_usize;

            loop {
                let n = dec.read_raw_frames(&mut block)?;
                if n == 0 {
                    break;
                }
                for &[l, r] in &block[..n] {
                    let abs = l.abs().max(r.abs());
                    let sq = 0.5 * (f64::from(l) * f64::from(l) + f64::from(r) * f64::from(r));
                    overall_peak = overall_peak.max(abs);
                    overall_sum_sq += sq;
                    let bin = ((total_read as u64 * bins as u64) / est_frames as u64)
                        .min((bins - 1) as u64) as usize;
                    if abs > peaks[bin] {
                        peaks[bin] = abs;
                    }
                    sum_sq[bin] += sq;
                    counts[bin] += 1;
                    total_read += 1;
                }
            }

            let rms: Vec<f32> = sum_sq
                .iter()
                .zip(&counts)
                .map(|(&sq, &c)| {
                    if c == 0 {
                        0.0
                    } else {
                        (sq / c as f64).sqrt() as f32
                    }
                })
                .collect();
            let dur = total_read as f64 / SAMPLE_RATE_F64;
            max_duration_secs = max_duration_secs.max(dur);
            let peak_db = linear_to_db(overall_peak);
            let overall_rms = if total_read == 0 {
                0.0
            } else {
                (overall_sum_sq / total_read as f64).sqrt() as f32
            };
            let rms_db = linear_to_db(overall_rms);
            tracks_out.push(TrackWaveformData {
                label,
                peaks,
                rms,
                peak_db,
                rms_db,
                is_silent: peak_db < -65.0,
                duration_secs: dur,
            });
        }

        Ok(ClipAudioWaveforms {
            duration_secs: max_duration_secs,
            tracks: tracks_out,
        })
    }

    #[test]
    fn waveform_scanner_short_clip_parallel_exact_matches_legacy_sequential() {
        let dir = std::env::temp_dir().join(format!("wisp_wf_short_exact_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("short_exact.mp4");

        let total_frames = (AUDIO_SAMPLE_RATE as usize * 3) / 2; // 1.5 s (~72 pkts -> exact path)
        let game = sine_pcm_f32(440.0, 0.5, total_frames);
        let voice = sine_pcm_f32(1100.0, 0.25, total_frames);
        let music = sine_pcm_f32(220.0, 0.35, total_frames);
        let silence = vec![[0.0_f32; 2]; total_frames];

        let (acfg, p_game) = encode_stereo_aac(&game, 192);
        let (_, p_voice) = encode_stereo_aac(&voice, 192);
        let (_, p_music) = encode_stereo_aac(&music, 192);
        let (_, p_silent) = encode_stereo_aac(&silence, 192);
        let (vcfg, v_pkts) = make_synthetic_video_packets(60);

        write_av_mp4_tracks_file(
            &src,
            &vcfg,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "MasterMix",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "DesktopAll",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "Game",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "VoiceChat",
                    config: &acfg,
                    packets: &p_voice,
                },
                NamedAudioTrackInput {
                    label: "Music",
                    config: &acfg,
                    packets: &p_music,
                },
                NamedAudioTrackInput {
                    label: "Microphone",
                    config: &acfg,
                    packets: &p_silent,
                },
            ],
        )
        .expect("write mp4");

        for bins in [10_usize, 128, 220, 999] {
            let expected = legacy_sequential_scan_waveforms(&src, bins).expect("legacy scan");
            let actual = scan_clip_audio_waveforms(&src, bins).expect("parallel exact scan");

            assert!((actual.duration_secs - expected.duration_secs).abs() < 1e-12);
            assert_eq!(actual.tracks.len(), expected.tracks.len());
            for (a, e) in actual.tracks.iter().zip(&expected.tracks) {
                assert_eq!(a.label, e.label);
                assert_eq!(a.is_silent, e.is_silent);
                assert_eq!(a.peaks.len(), e.peaks.len());
                assert_eq!(a.rms.len(), e.rms.len());
                assert!((a.duration_secs - e.duration_secs).abs() < 1e-12);
                assert!(
                    (a.peak_db - e.peak_db).abs() < 1e-4,
                    "peak_db mismatch for {}: {} vs {}",
                    a.label,
                    a.peak_db,
                    e.peak_db
                );
                assert!(
                    (a.rms_db - e.rms_db).abs() < 1e-4,
                    "rms_db mismatch for {}: {} vs {}",
                    a.label,
                    a.rms_db,
                    e.rms_db
                );
                for (bin_idx, (&ap, &ep)) in a.peaks.iter().zip(&e.peaks).enumerate() {
                    assert!(
                        (ap - ep).abs() < 1e-6,
                        "peak mismatch track={} bin={bin_idx}: {ap} vs {ep}",
                        a.label
                    );
                }
                for (bin_idx, (&ar, &er)) in a.rms.iter().zip(&e.rms).enumerate() {
                    assert!(
                        (ar - er).abs() < 1e-5,
                        "rms mismatch track={} bin={bin_idx}: {ar} vs {er}",
                        a.label
                    );
                }
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn waveform_scanner_long_clip_strided_catches_isolated_burst_and_preserves_silence() {
        let dir = std::env::temp_dir().join(format!("wisp_wf_long_strided_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("long_strided.mp4");

        let tile_frames = AUDIO_SAMPLE_RATE as usize; // 1.0 s tile
        let game_tile = sine_pcm_f32(520.0, 0.45, tile_frames);
        let silence_tile = vec![[0.0_f32; 2]; tile_frames];
        // 0.25 s isolated transient burst inside silence [0.30s..0.55s]
        let mut burst_tile = vec![[0.0_f32; 2]; tile_frames];
        for (i, slot) in burst_tile[(tile_frames * 30) / 100..(tile_frames * 55) / 100]
            .iter_mut()
            .enumerate()
        {
            let t = i as f64 / SAMPLE_RATE_F64;
            let s = ((2.0 * PI * 1200.0 * t).sin() as f32) * 0.65;
            *slot = [s, s];
        }

        let (acfg, p_game_1s) = encode_stereo_aac(&game_tile, 192);
        let (_, p_silent_1s) = encode_stereo_aac(&silence_tile, 192);
        let (_, p_burst_1s) = encode_stereo_aac(&burst_tile, 192);

        // 36 s (~1,728 packets/track) triggers strided probing for both bins=64 (27 pkts/bin -> 4 probes)
        // and bins=100 (17 pkts/bin -> 3 probes).
        let secs = 36_usize;
        let burst_sec = 17_usize;
        let tile_track =
            |default_tile: &[EncodedAudioPacket],
             override_sec: Option<(usize, &[EncodedAudioPacket])>| {
                let mut out = Vec::with_capacity(default_tile.len() * secs);
                let mut pts = 0_i64;
                for s in 0..secs {
                    let src = match override_sec {
                        Some((target, alt)) if s == target => alt,
                        _ => default_tile,
                    };
                    for pkt in src {
                        out.push(EncodedAudioPacket {
                            pts_hns: QpcTimestamp::from_hns(pts),
                            duration_hns: pkt.duration_hns,
                            data: Arc::clone(&pkt.data),
                        });
                        pts += pkt.duration_hns;
                    }
                }
                out
            };

        let p_game = tile_track(&p_game_1s, None);
        let p_silent = tile_track(&p_silent_1s, None);
        let p_mic = tile_track(&p_silent_1s, Some((burst_sec, &p_burst_1s)));
        let (vcfg, v_pkts) = make_synthetic_video_packets(60);

        write_av_mp4_tracks_file(
            &src,
            &vcfg,
            &v_pkts,
            &[
                NamedAudioTrackInput {
                    label: "MasterMix",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "Game",
                    config: &acfg,
                    packets: &p_game,
                },
                NamedAudioTrackInput {
                    label: "Browser",
                    config: &acfg,
                    packets: &p_silent,
                },
                NamedAudioTrackInput {
                    label: "Microphone",
                    config: &acfg,
                    packets: &p_mic,
                },
            ],
        )
        .expect("write long mp4");

        // Verify `Mp4AudioTrackStream::sample_size` exposes stsz sizes accurately.
        let streams = open_mp4_audio_track_streams(&src).expect("open streams");
        let mic_stream = streams
            .iter()
            .find(|s| s.label() == "Microphone")
            .expect("mic stream");
        assert!(mic_stream.sample_count() > 100 * STRIDED_WAVEFORM_PACKETS_PER_BIN_THRESHOLD);
        assert!(mic_stream.sample_size(0).is_some());
        assert_eq!(mic_stream.sample_size(mic_stream.sample_count()), None);
        let max_mic_pkt = (0..mic_stream.sample_count())
            .filter_map(|i| mic_stream.sample_size(i))
            .max()
            .unwrap_or(0);
        let silent_pkt = mic_stream.sample_size(0).unwrap_or(0);
        assert!(
            max_mic_pkt > silent_pkt,
            "burst packets ({max_mic_pkt} B) must exceed silent packets ({silent_pkt} B)"
        );

        for bins in [64_usize, 100] {
            let wf = scan_clip_audio_waveforms(&src, bins).expect("strided scan");
            assert_eq!(wf.tracks.len(), 3);
            assert!(wf.duration_secs > 35.0 && wf.duration_secs < 38.0);

            let game = wf.tracks.iter().find(|t| t.label == "Game").expect("Game");
            let browser = wf
                .tracks
                .iter()
                .find(|t| t.label == "Browser")
                .expect("Browser");
            let mic = wf
                .tracks
                .iter()
                .find(|t| t.label == "Microphone")
                .expect("Microphone");

            assert_eq!(game.peaks.len(), bins);
            assert!(!game.is_silent);
            assert!(
                game.peak_db > -10.0 && game.peak_db < -4.0,
                "unexpected Game peak_db={} (bins={bins})",
                game.peak_db
            );
            assert!(
                game.rms_db > -13.0 && game.rms_db < -7.0,
                "unexpected Game rms_db={} (bins={bins})",
                game.rms_db
            );

            // Pure silence must remain silent across all bins (no IMDCT state bleed).
            assert!(browser.is_silent);
            assert!(browser.peak_db < -65.0);
            let browser_max = browser.peaks.iter().copied().fold(0.0_f32, f32::max);
            assert!(
                browser_max < 1e-4,
                "pure silence track leaked non-zero peak {browser_max} (bins={bins})"
            );

            // Isolated 0.25 s burst must be caught accurately without leaking into distant bins.
            assert!(
                !mic.is_silent,
                "strided scan missed isolated 0.25s burst (bins={bins})"
            );
            assert!(
                mic.peak_db > -8.0 && mic.peak_db < -1.0,
                "strided scan mismeasured burst peak_db={} (bins={bins})",
                mic.peak_db
            );
            let mic_max = mic.peaks.iter().copied().fold(0.0_f32, f32::max);
            assert!(
                mic_max > 0.5,
                "expected burst bin peak > 0.5, got {mic_max} (bins={bins})"
            );
            // Early and late bins far from the burst must stay silent.
            assert!(mic.peaks[0] < 1e-4);
            assert!(mic.peaks[bins - 1] < 1e-4);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn waveform_scanner_handles_single_track_empty_and_corrupt_edge_cases() {
        let dir = std::env::temp_dir().join(format!("wisp_wf_edge_cases_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("mkdir");

        let total_frames = AUDIO_SAMPLE_RATE as usize / 2; // 0.5 s
        let tone = sine_pcm_f32(600.0, 0.4, total_frames);
        let (acfg, p_tone) = encode_stereo_aac(&tone, 192);
        let (vcfg, v_pkts) = make_synthetic_video_packets(30);

        // 1. Single non-aggregate track (e.g. legacy SystemSound) scans on calling thread.
        let single_path = dir.join("single.mp4");
        write_av_mp4_tracks_file(
            &single_path,
            &vcfg,
            &v_pkts,
            &[NamedAudioTrackInput {
                label: "SystemSound",
                config: &acfg,
                packets: &p_tone,
            }],
        )
        .expect("write single-track mp4");
        let single_wf = scan_clip_audio_waveforms(&single_path, 64).expect("scan single");
        assert_eq!(single_wf.tracks.len(), 1);
        assert_eq!(single_wf.tracks[0].label, "SystemSound");
        assert!(!single_wf.tracks[0].is_silent);
        assert!(single_wf.tracks[0].peak_db > -12.0);

        // 2. Aggregate-only clip returns empty tracks cleanly without error.
        let agg_only_path = dir.join("agg_only.mp4");
        write_av_mp4_tracks_file(
            &agg_only_path,
            &vcfg,
            &v_pkts,
            &[NamedAudioTrackInput {
                label: "MasterMix",
                config: &acfg,
                packets: &p_tone,
            }],
        )
        .expect("write agg-only mp4");
        let agg_wf = scan_clip_audio_waveforms(&agg_only_path, 64).expect("scan agg-only");
        assert!(agg_wf.tracks.is_empty());
        assert_eq!(agg_wf.duration_secs, 0.0);

        // 3. Corrupt container returns Err cleanly.
        let corrupt_mp4 = dir.join("corrupt.mp4");
        fs::write(&corrupt_mp4, b"not a valid mp4 container").expect("write corrupt");
        assert!(scan_clip_audio_waveforms(&corrupt_mp4, 64).is_err());

        // 4. Missing file returns Err cleanly.
        assert!(scan_clip_audio_waveforms(&dir.join("missing.mp4"), 64).is_err());

        // 5. Truncated/corrupt AAC CPE access unit inside an otherwise valid MP4 returns Err cleanly.
        let corrupt_aac_path = dir.join("corrupt_aac.mp4");
        let bad_pkts = vec![EncodedAudioPacket {
            pts_hns: QpcTimestamp::from_hns(0),
            duration_hns: AAC_FRAME_DURATION_HNS,
            data: Arc::from(vec![0x21_u8, 0x00]),
        }];
        write_av_mp4_tracks_file(
            &corrupt_aac_path,
            &vcfg,
            &v_pkts,
            &[NamedAudioTrackInput {
                label: "Game",
                config: &acfg,
                packets: &bad_pkts,
            }],
        )
        .expect("write corrupt-aac mp4");
        assert!(scan_clip_audio_waveforms(&corrupt_aac_path, 64).is_err());

        // 6. Video-only MP4 (zero audio tracks) returns empty tracks cleanly.
        let no_audio_path = dir.join("video_only.mp4");
        write_av_mp4_tracks_file(&no_audio_path, &vcfg, &v_pkts, &[]).expect("write video-only");
        let no_audio_wf = scan_clip_audio_waveforms(&no_audio_path, 64).expect("scan video-only");
        assert!(no_audio_wf.tracks.is_empty());
        assert_eq!(no_audio_wf.duration_secs, 0.0);

        let _ = fs::remove_dir_all(&dir);
    }
}
