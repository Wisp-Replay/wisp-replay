//! Pure-Rust Phase 3 (`P3-03`) post-save multi-track clip remixer & live WASAPI audition engine.
//!
//! Decodes saved AAC-LC audio tracks directly via `rusty_aac` (`NativeAacDecoder`), mixes only
//! validated non-overlapping stems with per-track volume (`0%..=200%`), Mute/Solo, and a
//! transparent soft-knee limiter, re-encodes a single flattened `"Remix"` AAC-LC stream via
//! `NativeAacEncoder`, and copies H.264 / HEVC / AV1 video packets bit-for-bit via `replay-mux`
//! — zero `mfplat.dll`, zero external FFmpeg, and strictly non-destructive to the original MP4.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use replay_audio::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE, ContinuousResampler};
use replay_core::routing_matrix::soft_limit_sample;
use replay_core::{
    AudioTrackCategory, CaptureManifest, ClipAudioTrackInfo, ClipRemixProbe, ClipRemixRequest,
    ClipRemixSummary, EncodedAudioPacket, HNS_PER_SECOND, QpcTimestamp, RemixPlanError,
    RemixTrackGain, SelectiveRemixRequest, audio_manifest_sidecar_path,
    find_audio_manifest_sidecar_path, unique_derived_clip_path, validate_selective_remix_plan,
    write_bytes_atomic,
};
use replay_encode::{NativeAacDecoder, NativeAacEncoder, clamp_aac_bitrate_kbps};
use replay_mux::{
    Mp4AudioTrackStream, NamedAudioTrackInput, open_mp4_audio_track_streams,
    paths_refer_to_same_file, probe_mp4_audio_tracks, rewrite_mp4_with_new_audio_tracks,
};

const REMIX_LIMITER_CEILING: f32 = 0.995;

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

    fn mix_next_frames(&mut self, gain: f32, out: &mut [[f32; 2]]) -> Result<usize, String> {
        while self.fifo.len() < out.len() && !self.eof {
            if !self.decode_next_packet()? {
                break;
            }
        }
        let take = out.len().min(self.fifo.len());
        for slot in &mut out[..take] {
            let [l, r] = self.fifo.pop_front().unwrap_or([0.0, 0.0]);
            slot[0] += l * gain;
            slot[1] += r * gain;
        }
        self.cursor_48k_frame += take;
        Ok(take)
    }

    #[cfg(test)]
    fn fifo_len(&self) -> usize {
        self.fifo.len()
    }
}

/// Non-destructively remix selected audio tracks of `req.input_path` into `req.output_path`,
/// preserving H.264 / HEVC / AV1 video packets bit-for-bit with zero Media Foundation dependency.
///
/// Decodes, sums, soft-knee-limits, and re-encodes in streaming `1024`-frame chunks so peak
/// decoded PCM working memory stays `O(1)` (`< 2 MiB`) regardless of clip duration.
pub fn export_remixed_clip(req: &ClipRemixRequest) -> Result<ClipRemixSummary, String> {
    let start = Instant::now();
    if paths_refer_to_same_file(&req.input_path, &req.output_path) {
        return Err(
            "output path must differ from input path to preserve original clip".to_string(),
        );
    }

    let streams = open_mp4_audio_track_streams(&req.input_path).map_err(|e| e.to_string())?;
    let manifest_opt = load_audio_manifest(&req.input_path);
    let has_isolated_app_stems = streams.iter().any(|t| {
        AudioTrackCategory::from_handler_name(t.label())
            .is_some_and(AudioTrackCategory::is_isolated_app)
    });

    let any_solo = req.tracks.iter().any(|t| !t.muted && t.solo);

    // 1. Enforce selective-remix safety invariants before decoding or writing any bytes:
    //    - Reject any overlapping aggregate track (`MasterMix` / `DesktopAll`) with non-zero gain.
    //    - Require explicit `uncategorized_loss_acknowledged` whenever `CaptureManifest` reports
    //      uncategorized desktop audio.
    let mut selected_categories = Vec::new();
    let mut gain_by_label: HashMap<String, f32> = HashMap::with_capacity(req.tracks.len());
    for g in &req.tracks {
        let eff = g.effective_gain(any_solo);
        let norm = g.label.trim().to_ascii_lowercase();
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
        gain_by_label.insert(norm, eff);
    }

    if has_isolated_app_stems || manifest_opt.is_some() {
        let effective_manifest = manifest_opt.unwrap_or_default();
        validate_selective_remix_plan(
            &SelectiveRemixRequest {
                selected_sources: selected_categories,
                uncategorized_loss_acknowledged: req.uncategorized_loss_acknowledged,
            },
            &effective_manifest,
        )
        .map_err(|e| e.to_string())?;
    }

    // 2. Initialize streaming decoders only for non-aggregate tracks with effective gain > 0.
    let mut active_decoders: Vec<(StreamingAacTrackDecoder, f32)> = Vec::new();
    let mut mixed_sources: Vec<String> = Vec::new();
    let mut estimated_packets = 0_usize;
    for stream in streams {
        if is_aggregate_track_label(stream.label(), has_isolated_app_stems) {
            continue;
        }
        let key = stream.label().trim().to_ascii_lowercase();
        if let Some(&gain) = gain_by_label.get(&key)
            && gain > 0.0
        {
            mixed_sources.push(stream.label().to_string());
            estimated_packets = estimated_packets.max(stream.sample_count());
            let decoder = StreamingAacTrackDecoder::new(stream)?;
            active_decoders.push((decoder, gain));
        }
    }

    // 3. Handle intentional all-muted / silent export (0 audio tracks, video copied losslessly).
    if active_decoders.is_empty() {
        let summary = rewrite_mp4_with_new_audio_tracks(&req.input_path, &req.output_path, &[])
            .map_err(|e| e.to_string())?;
        return Ok(ClipRemixSummary {
            output_path: req.output_path.clone(),
            bytes_written: summary.bytes_written,
            duration_secs: summary.duration_secs(),
            audio_tracks_written: 0,
            silent_export: true,
            mixed_sources: Vec::new(),
            elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        });
    }

    // 4. Streaming O(1)-RAM decode -> linear f32 sum -> soft-knee limit -> AAC-LC encode.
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

    loop {
        mix_block.fill([0.0, 0.0]);
        let mut block_frames = 0_usize;
        for (decoder, gain) in &mut active_decoders {
            let n = decoder.mix_next_frames(*gain, &mut mix_block)?;
            block_frames = block_frames.max(n);
        }
        if block_frames == 0 {
            break;
        }

        pcm_bytes.clear();
        for &[l, r] in &mix_block[..block_frames] {
            let li = (soft_limit_sample(l, REMIX_LIMITER_CEILING).clamp(-1.0, 1.0) * 32767.0)
                .round() as i16;
            let ri = (soft_limit_sample(r, REMIX_LIMITER_CEILING).clamp(-1.0, 1.0) * 32767.0)
                .round() as i16;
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
    }
    encoder
        .finish(&mut aac_packets)
        .map_err(|e| format!("NativeAacEncoder::finish: {e}"))?;

    // 6. Lossless video rewrite with 1 flattened `"Remix"` audio track (original MP4 untouched).
    let summary = rewrite_mp4_with_new_audio_tracks(
        &req.input_path,
        &req.output_path,
        &[NamedAudioTrackInput {
            label: "Remix",
            config: &aac_cfg,
            packets: &aac_packets,
        }],
    )
    .map_err(|e| e.to_string())?;

    Ok(ClipRemixSummary {
        output_path: req.output_path.clone(),
        bytes_written: summary.bytes_written,
        duration_secs: summary.duration_secs(),
        audio_tracks_written: 1,
        silent_export: false,
        mixed_sources,
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
    })
}

// ── Live Real-Time Multi-Track Stem Mixer (used by inline clip player) ──────────────────────

enum LiveMixTrackSource {
    StreamingAac(Box<StreamingAacTrackDecoder>),
    #[cfg(test)]
    RawPcm(Vec<[f32; 2]>),
}

/// Bounded-memory (`O(1)` decoded PCM RAM) multi-track 48 kHz stereo stem mixer for real-time
/// synced clip playback and WASAPI audition.
///
/// Decodes only unmuted non-aggregate stems on demand in rolling `~24 KiB` windows per track and
/// supports sample-accurate random-access seeking with 2-frame AAC MDCT overlap-add preroll.
pub struct StreamingLiveMixStems {
    tracks: Vec<(String, LiveMixTrackSource)>,
    total_frames: usize,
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
            let label_low = stream.label().trim().to_ascii_lowercase();
            let decoder = StreamingAacTrackDecoder::new(stream)?;
            total_frames = total_frames.max(decoder.estimated_total_48k_frames());
            tracks.push((
                label_low,
                LiveMixTrackSource::StreamingAac(Box::new(decoder)),
            ));
        }
        if tracks.is_empty() || total_frames == 0 {
            return Err("no remixable audio tracks found in clip".to_string());
        }
        Ok(Self {
            tracks,
            total_frames,
        })
    }

    /// Mix `out_buf.len()` stereo frames starting at `start_frame` using live track `gains`
    /// (respecting Mute, Solo, and `0%..=200%` sliders) and player master `volume`/`muted`.
    ///
    /// Muted tracks perform zero AAC decoding and zero disk I/O; unmuting or seeking any track
    /// transparently seeks its streaming decoder with MDCT preroll to stay frame-locked.
    pub fn render_block(
        &mut self,
        start_frame: usize,
        gains: &[RemixTrackGain],
        master_volume: f32,
        master_muted: bool,
        out_buf: &mut [[f32; 2]],
    ) {
        for slot in out_buf.iter_mut() {
            *slot = [0.0, 0.0];
        }
        if master_muted || master_volume <= 0.001 || start_frame >= self.total_frames {
            return;
        }
        let any_solo = gains.iter().any(|g| !g.muted && g.solo);
        for (label_low, source) in &mut self.tracks {
            let gain = gains
                .iter()
                .find(|g| g.label.trim().eq_ignore_ascii_case(label_low))
                .map_or(0.0, |g| g.effective_gain(any_solo));
            if gain <= 0.0 {
                continue;
            }
            match source {
                LiveMixTrackSource::StreamingAac(dec) => {
                    if dec.seek_to_48k_frame(start_frame).is_ok() {
                        let _ = dec.mix_next_frames(gain, out_buf);
                    }
                }
                #[cfg(test)]
                LiveMixTrackSource::RawPcm(pcm) => {
                    if start_frame >= pcm.len() {
                        continue;
                    }
                    let slice_end = (start_frame + out_buf.len()).min(pcm.len());
                    for (dst, &[l, r]) in out_buf.iter_mut().zip(&pcm[start_frame..slice_end]) {
                        dst[0] += l * gain;
                        dst[1] += r * gain;
                    }
                }
            }
        }
        let vol = master_volume.clamp(0.0, 1.0);
        for slot in out_buf.iter_mut() {
            slot[0] = soft_limit_sample(slot[0], REMIX_LIMITER_CEILING).clamp(-1.0, 1.0) * vol;
            slot[1] = soft_limit_sample(slot[1], REMIX_LIMITER_CEILING).clamp(-1.0, 1.0) * vol;
        }
    }

    #[cfg(test)]
    fn from_raw_pcm_for_test(tracks: Vec<(String, Vec<[f32; 2]>)>) -> Self {
        let total_frames = tracks.iter().map(|(_, p)| p.len()).max().unwrap_or(0);
        Self {
            tracks: tracks
                .into_iter()
                .map(|(lbl, pcm)| (lbl, LiveMixTrackSource::RawPcm(pcm)))
                .collect(),
            total_frames,
        }
    }

    #[cfg(test)]
    fn max_fifo_len(&self) -> usize {
        self.tracks
            .iter()
            .map(|(_, src)| match src {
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
}
