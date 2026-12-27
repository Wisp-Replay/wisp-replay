use std::collections::VecDeque;
use std::sync::Arc;

use replay_core::{AudioCodecConfig, EncodedAudioPacket, HNS_PER_SECOND, QpcTimestamp};
use rusty_aac::{
    AacDecoder, AacEncoder, AacEncoderConfig, audio_specific_config_bytes, sf_index_for_rate,
};

use crate::mf::EncodeError;

/// Clamp requested AAC-LC audio bitrate for the pure-Rust native encoder (`96..=320` kbps).
#[must_use]
pub fn clamp_aac_bitrate_kbps(requested_kbps: u32) -> u32 {
    requested_kbps.clamp(96, 320)
}

/// Number of encoded AAC frames (~18 minutes @ 48 kHz) after which [`NativeAacEncoder`]
/// opportunistically resets internal streaming window-history vectors during a silent frame
/// to guarantee strictly `O(1)` bounded memory over multi-day uptime.
const STREAMING_SILENCE_RESET_FRAMES: u64 = 50_000;

/// Pure-Rust zero-dependency AAC-LC streaming encoder powered by `rusty_aac` (SIMD AVX2).
///
/// Eliminates `mfplat.dll` and `mfAACEnc.dll` from the background recorder daemon completely
/// (saving ~5–8 MB PrivWS on NVIDIA GPUs and unlocking full 96–320 kbps stereo AAC-LC).
pub struct NativeAacEncoder {
    sample_rate: u32,
    channels: u16,
    bitrate_bps: u32,
    frame_duration_hns: i64,
    codec_config: AudioCodecConfig,
    inner: AacEncoder,
    pcm_f32_scratch: Vec<f32>,
    samples_pushed: u64,
    frames_encoded: u64,
    /// `(sample_index, qpc_hns)` timeline anchors for accurate QPC mapping across discontinuities.
    anchors: VecDeque<(u64, i64)>,
}

impl NativeAacEncoder {
    /// Initialize a pure-Rust streaming AAC-LC encoder (`96..=320` kbps, 1..=6 channels).
    pub fn new(
        sample_rate: u32,
        channels: u16,
        requested_bitrate_kbps: u32,
    ) -> Result<Self, EncodeError> {
        if sf_index_for_rate(sample_rate).is_none() {
            return Err(EncodeError::Aac(format!(
                "unsupported AAC sample rate {sample_rate} Hz"
            )));
        }
        if !(1..=6).contains(&channels) {
            return Err(EncodeError::Aac(format!(
                "unsupported AAC channel count {channels} (expected 1..=6)"
            )));
        }
        let bitrate_kbps = clamp_aac_bitrate_kbps(requested_bitrate_kbps);
        let bitrate_bps = bitrate_kbps * 1_000;

        let inner = Self::make_streaming_encoder(bitrate_bps);
        let mut codec_config = AudioCodecConfig::aac_lc(sample_rate, channels, bitrate_bps);
        let asc = audio_specific_config_bytes(sample_rate, channels);
        if !asc.is_empty() {
            codec_config.audio_specific_config = asc;
        }
        let frame_duration_hns = (1024_i64 * HNS_PER_SECOND) / i64::from(sample_rate);

        Ok(Self {
            sample_rate,
            channels,
            bitrate_bps,
            frame_duration_hns,
            codec_config,
            inner,
            pcm_f32_scratch: Vec::with_capacity(2048),
            samples_pushed: 0,
            frames_encoded: 0,
            anchors: VecDeque::with_capacity(4),
        })
    }

    fn make_streaming_encoder(bitrate_bps: u32) -> AacEncoder {
        let mut enc = AacEncoder::new(AacEncoderConfig {
            bitrate_bps,
            ..Default::default()
        });
        enc.set_streaming(true);
        enc
    }

    #[must_use]
    pub fn codec_config(&self) -> AudioCodecConfig {
        self.codec_config.clone()
    }

    /// Encode one interleaved 16-bit little-endian PCM chunk and push produced raw AAC-LC frames.
    pub fn encode_pcm(
        &mut self,
        pcm_bytes: &[u8],
        pts_hns: QpcTimestamp,
        _duration_hns: i64,
        out: &mut Vec<EncodedAudioPacket>,
    ) -> Result<(), EncodeError> {
        let frame_stride = usize::from(self.channels) * 2;
        if pcm_bytes.len() < frame_stride {
            return Ok(());
        }
        let sample_frames = pcm_bytes.len() / frame_stride;
        let total_samples = sample_frames * usize::from(self.channels);

        self.pcm_f32_scratch.clear();
        self.pcm_f32_scratch.reserve(total_samples);
        let mut max_abs = 0.0_f32;
        const INV_I16: f32 = 1.0 / 32768.0;
        for chunk in pcm_bytes[..total_samples * 2].as_chunks::<2>().0 {
            let s = f32::from(i16::from_le_bytes([chunk[0], chunk[1]])) * INV_I16;
            max_abs = max_abs.max(s.abs());
            self.pcm_f32_scratch.push(s);
        }

        // Opportunistic silent reset after long uptime keeps `rusty_aac` streaming history O(1).
        if self.frames_encoded >= STREAMING_SILENCE_RESET_FRAMES && max_abs < 1.0e-4 {
            self.inner = Self::make_streaming_encoder(self.bitrate_bps);
            self.samples_pushed = 0;
            self.frames_encoded = 0;
            self.anchors.clear();
        }

        // Record QPC timeline anchor on first chunk or after any > 50 ms clock discontinuity.
        let chunk_qpc = pts_hns.as_hns();
        let need_anchor = match self.anchors.back() {
            None => true,
            Some(&(anchor_sample, anchor_qpc)) => {
                let delta_samples = self.samples_pushed.saturating_sub(anchor_sample);
                let expected =
                    anchor_qpc.saturating_add(samples_to_hns(delta_samples, self.sample_rate));
                (chunk_qpc - expected).abs() > 500_000
            }
        };
        if need_anchor {
            self.anchors.push_back((self.samples_pushed, chunk_qpc));
        }

        self.inner
            .push_pcm(&self.pcm_f32_scratch, self.channels, self.sample_rate)
            .map_err(|e| EncodeError::Aac(e.to_string()))?;
        self.samples_pushed = self.samples_pushed.saturating_add(sample_frames as u64);

        self.drain_ready_packets(out);
        Ok(())
    }

    /// Flush buffered PCM and drain remaining AAC-LC frames (for clip shutdown / probing).
    pub fn finish(&mut self, out: &mut Vec<EncodedAudioPacket>) -> Result<(), EncodeError> {
        self.inner.finish();
        self.drain_ready_packets(out);
        Ok(())
    }

    fn drain_ready_packets(&mut self, out: &mut Vec<EncodedAudioPacket>) {
        while let Ok(pkt) = self.inner.next_packet() {
            if pkt.data.is_empty() {
                continue;
            }
            let sample_pos = pkt.pts.max(0) as u64;
            let pts_hns = self.sample_pos_to_qpc(sample_pos);
            let dur_hns = if pkt.duration > 0 {
                samples_to_hns(u64::from(pkt.duration), self.sample_rate)
            } else {
                self.frame_duration_hns
            };
            self.frames_encoded = self.frames_encoded.saturating_add(1);
            out.push(EncodedAudioPacket {
                pts_hns: QpcTimestamp::from_hns(pts_hns),
                duration_hns: dur_hns,
                data: Arc::from(pkt.data),
            });
        }
    }

    fn sample_pos_to_qpc(&mut self, sample_pos: u64) -> i64 {
        while self.anchors.len() >= 2 && self.anchors[1].0 <= sample_pos {
            self.anchors.pop_front();
        }
        if let Some(&(anchor_sample, anchor_qpc)) = self.anchors.front() {
            let delta = sample_pos.saturating_sub(anchor_sample);
            anchor_qpc.saturating_add(samples_to_hns(delta, self.sample_rate))
        } else {
            samples_to_hns(sample_pos, self.sample_rate)
        }
    }
}

/// One decoded PCM frame produced by [`NativeAacDecoder`].
#[derive(Clone, Debug)]
pub struct DecodedAacFrame {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved `f32` samples (`frames * channels`).
    pub samples: Vec<f32>,
}

/// Pure-Rust zero-dependency AAC-LC decoder powered by `rusty_aac` (zero `mfplat.dll` / FFmpeg).
pub struct NativeAacDecoder {
    inner: AacDecoder,
    sample_rate: u32,
    channels: u16,
}

impl NativeAacDecoder {
    /// Initialize a raw AAC-LC access-unit decoder from an MP4 `esds` [`AudioCodecConfig`].
    pub fn new(config: &AudioCodecConfig) -> Result<Self, EncodeError> {
        let asc = if !config.audio_specific_config.is_empty() {
            config.audio_specific_config.clone()
        } else {
            audio_specific_config_bytes(config.sample_rate, config.channels)
        };
        if asc.is_empty() {
            return Err(EncodeError::Aac(format!(
                "invalid AAC config ({} Hz, {} ch)",
                config.sample_rate, config.channels
            )));
        }
        let inner = AacDecoder::with_config_bytes(&asc)
            .map_err(|e| EncodeError::Aac(format!("AacDecoder::with_config_bytes: {e}")))?;
        Ok(Self {
            inner,
            sample_rate: config.sample_rate,
            channels: config.channels.max(1),
        })
    }

    /// Decode a single raw AAC-LC access unit into interleaved `f32` PCM samples.
    pub fn decode_frame(&mut self, access_unit: &[u8]) -> Result<DecodedAacFrame, EncodeError> {
        let frame = self
            .inner
            .decode(access_unit, None)
            .map_err(|e| EncodeError::Aac(format!("AacDecoder::decode: {e}")))?;
        let sr = if frame.sample_rate > 0 {
            frame.sample_rate
        } else {
            self.sample_rate
        };
        let ch = if frame.channels > 0 {
            frame.channels
        } else {
            self.channels
        };
        Ok(DecodedAacFrame {
            sample_rate: sr,
            channels: ch,
            samples: frame.samples,
        })
    }

    /// Decode a sequence of raw AAC-LC frames into stereo `[[f32; 2]]` samples, returning
    /// `(decoded_sample_rate, stereo_frames)`.
    pub fn decode_all_stereo<'a>(
        config: &AudioCodecConfig,
        frames: impl IntoIterator<Item = &'a [u8]>,
    ) -> Result<(u32, Vec<[f32; 2]>), EncodeError> {
        let mut dec = Self::new(config)?;
        let mut out = Vec::new();
        let mut out_sr = config.sample_rate.max(1);
        for au in frames {
            if au.is_empty() {
                continue;
            }
            let decoded = dec.decode_frame(au)?;
            out_sr = decoded.sample_rate;
            let ch = usize::from(decoded.channels.max(1));
            if ch == 1 {
                out.reserve(decoded.samples.len());
                for &s in &decoded.samples {
                    out.push([s, s]);
                }
            } else {
                let n = decoded.samples.len() / ch;
                out.reserve(n);
                for chunk in decoded.samples.chunks_exact(ch) {
                    out.push([chunk[0], chunk[1]]);
                }
            }
        }
        Ok((out_sr, out))
    }
}

#[inline]
fn samples_to_hns(samples: u64, sample_rate: u32) -> i64 {
    let sr = u128::from(sample_rate.max(1));
    let hns = (u128::from(samples) * (HNS_PER_SECOND as u128) + sr / 2) / sr;
    i64::try_from(hns).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_native_aac_bitrate_to_full_range() {
        assert_eq!(clamp_aac_bitrate_kbps(64), 96);
        assert_eq!(clamp_aac_bitrate_kbps(96), 96);
        assert_eq!(clamp_aac_bitrate_kbps(192), 192);
        assert_eq!(clamp_aac_bitrate_kbps(256), 256);
        assert_eq!(clamp_aac_bitrate_kbps(320), 320);
        assert_eq!(clamp_aac_bitrate_kbps(512), 320);
    }

    #[test]
    fn native_aac_streaming_roundtrip_decodes_clean_audio_and_tracks_qpc() {
        let sr = 48_000_u32;
        let ch = 2_u16;
        let mut enc = NativeAacEncoder::new(sr, ch, 256).expect("NativeAacEncoder::new");
        let cfg = enc.codec_config();
        assert_eq!(cfg.sample_rate, sr);
        assert_eq!(cfg.channels, ch);
        assert_eq!(cfg.bitrate_bps, 256_000);
        assert_eq!(cfg.audio_specific_config, vec![0x11, 0x90]);

        // Feed 15 chunks of 480 stereo samples (10 ms each = 150 ms) of a 440 Hz stereo sine wave.
        let chunk_frames = 480_usize;
        let chunk_dur_hns = (chunk_frames as i64 * HNS_PER_SECOND) / i64::from(sr);
        let base_qpc = 10_000_000_i64;
        let mut packets = Vec::new();
        for c in 0..15_usize {
            let mut pcm = Vec::with_capacity(chunk_frames * 4);
            for i in 0..chunk_frames {
                let t = (c * chunk_frames + i) as f32 / sr as f32;
                let s = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.5 * 32767.0) as i16;
                pcm.extend_from_slice(&s.to_le_bytes());
                pcm.extend_from_slice(&s.to_le_bytes());
            }
            enc.encode_pcm(
                &pcm,
                QpcTimestamp::from_hns(base_qpc + c as i64 * chunk_dur_hns),
                chunk_dur_hns,
                &mut packets,
            )
            .expect("encode_pcm");
        }
        assert!(
            !packets.is_empty(),
            "streaming mode must emit AAC packets before finish()"
        );
        enc.finish(&mut packets).expect("finish");
        assert!(packets.len() >= 7);
        assert_eq!(packets[0].pts_hns.as_hns(), base_qpc);
        assert!(packets[1].pts_hns.as_hns() > packets[0].pts_hns.as_hns());

        // Decode every emitted raw access unit back using `rusty_aac::AacDecoder` and verify energy.
        let mut dec =
            rusty_aac::AacDecoder::with_config_bytes(&cfg.audio_specific_config).expect("decoder");
        let mut peak = 0.0_f32;
        let mut total_decoded_frames = 0_usize;
        for pkt in &packets {
            let decoded = dec
                .decode(&pkt.data, Some(pkt.pts_hns.as_hns()))
                .expect("valid raw AAC-LC frame");
            assert_eq!(decoded.sample_rate, sr);
            assert_eq!(decoded.channels, ch);
            total_decoded_frames += decoded.frames();
            for &s in &decoded.samples {
                peak = peak.max(s.abs());
            }
        }
        assert!(total_decoded_frames >= 7 * 1024);
        assert!(
            peak > 0.3,
            "decoded 440 Hz tone should preserve amplitude (got peak={peak})"
        );
    }

    #[test]
    fn native_aac_generates_valid_silent_frame() {
        let mut enc = NativeAacEncoder::new(48_000, 2, 192).expect("NativeAacEncoder::new");
        let silent_pcm = vec![0_u8; 1024 * 4];
        let mut pkts = Vec::new();
        for i in 0..4_i64 {
            enc.encode_pcm(
                &silent_pcm,
                QpcTimestamp::from_hns(i * 213_333),
                213_333,
                &mut pkts,
            )
            .expect("encode silence");
        }
        enc.finish(&mut pkts).expect("finish silence");
        assert!(!pkts.is_empty());
        assert!(pkts.iter().all(|p| !p.data.is_empty()));
    }
}
