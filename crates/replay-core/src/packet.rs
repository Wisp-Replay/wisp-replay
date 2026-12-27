use std::sync::Arc;

use crate::time::QpcTimestamp;

/// Codec configuration required to build an MP4 `avcC` video sample description box.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AvcCodecConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Raw H.264 SPS NAL unit (without Annex-B start code).
    pub sps: Vec<u8>,
    /// Raw H.264 PPS NAL unit (without Annex-B start code).
    pub pps: Vec<u8>,
}

/// Codec configuration required to build an MP4 `hvc1` / `hvcC` HEVC sample description box.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HevcCodecConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// True when encoded as 10-bit HDR (`Main10`, `P010`, BT.2020 + SMPTE ST 2084 PQ).
    pub hdr_10bit: bool,
    /// Raw HEVC VPS NAL unit (type 32, without Annex-B start code).
    pub vps: Vec<u8>,
    /// Raw HEVC SPS NAL unit (type 33, without Annex-B start code).
    pub sps: Vec<u8>,
    /// Raw HEVC PPS NAL unit (type 34, without Annex-B start code).
    pub pps: Vec<u8>,
}

/// Codec configuration required to build an MP4 `av01` / `av1C` AV1 sample description box.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Av1CodecConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// True when encoded as 10-bit HDR (`P010`, BT.2020 + SMPTE ST 2084 PQ).
    pub hdr_10bit: bool,
    /// Raw `OBU_SEQUENCE_HEADER` OBU (including OBU header + LEB128 size + payload).
    pub seq_header_obu: Vec<u8>,
}

/// Unified video codec configuration supporting H.264, HEVC (H.265), and AV1 MP4 muxing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VideoCodecConfig {
    Avc(AvcCodecConfig),
    Hevc(HevcCodecConfig),
    Av1(Av1CodecConfig),
}

impl VideoCodecConfig {
    #[must_use]
    pub const fn width(&self) -> u32 {
        match self {
            Self::Avc(c) => c.width,
            Self::Hevc(c) => c.width,
            Self::Av1(c) => c.width,
        }
    }

    #[must_use]
    pub const fn height(&self) -> u32 {
        match self {
            Self::Avc(c) => c.height,
            Self::Hevc(c) => c.height,
            Self::Av1(c) => c.height,
        }
    }

    #[must_use]
    pub const fn fps(&self) -> u32 {
        match self {
            Self::Avc(c) => c.fps,
            Self::Hevc(c) => c.fps,
            Self::Av1(c) => c.fps,
        }
    }

    #[must_use]
    pub const fn is_hdr_10bit(&self) -> bool {
        match self {
            Self::Avc(_) => false,
            Self::Hevc(c) => c.hdr_10bit,
            Self::Av1(c) => c.hdr_10bit,
        }
    }
}

/// Codec configuration required to build an MP4 `mp4a` / `esds` audio sample description box.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioCodecConfig {
    /// Sample rate in Hz (typically `48_000`).
    pub sample_rate: u32,
    /// Channel count (typically `2` for stereo).
    pub channels: u16,
    /// Target AAC bitrate in bits/sec (e.g., `192_000`).
    pub bitrate_bps: u32,
    /// ISO 14496-3 AudioSpecificConfig bytes (2 bytes for AAC-LC 48kHz stereo: `[0x11, 0x90]`).
    pub audio_specific_config: Vec<u8>,
}

impl AudioCodecConfig {
    /// Build a standard 2-byte ISO 14496-3 AAC-LC `AudioSpecificConfig` for `(sample_rate, channels)`.
    #[must_use]
    pub fn aac_lc(sample_rate: u32, channels: u16, bitrate_bps: u32) -> Self {
        let freq_idx: u8 = match sample_rate {
            96_000 => 0,
            88_200 => 1,
            64_000 => 2,
            48_000 => 3,
            44_100 => 4,
            32_000 => 5,
            24_000 => 6,
            22_050 => 7,
            16_000 => 8,
            _ => 3, // default 48 kHz
        };
        let audio_object_type: u8 = 2; // AAC-LC
        let chan_cfg = (channels.clamp(1, 7)) as u8;
        // 5 bits objectType | 4 bits freqIndex | 4 bits channelConfig | 3 bits zeros
        let b0 = (audio_object_type << 3) | (freq_idx >> 1);
        let b1 = ((freq_idx & 0x01) << 7) | (chan_cfg << 3);
        Self {
            sample_rate,
            channels,
            bitrate_bps,
            audio_specific_config: vec![b0, b1],
        }
    }
}

/// One compressed video access unit (H.264, HEVC, or AV1) emitted by a hardware encoder.
///
/// Stored directly in [`crate::GopRingBuffer`] and muxed with zero re-encoding in `replay-mux`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodedVideoPacket {
    /// Presentation timestamp on the shared QPC 100ns timeline.
    pub pts_hns: QpcTimestamp,
    /// Decode timestamp on the shared QPC 100ns timeline (equals `pts_hns` in low-latency mode).
    pub dts_hns: QpcTimestamp,
    /// Nominal frame duration in 100ns ticks.
    pub duration_hns: i64,
    /// True if this access unit starts with an IDR keyframe (safe GOP slice boundary).
    pub is_keyframe: bool,
    /// Encoded bitstream payload (Annex-B for H.264/HEVC, OBU sequence for AV1; cheaply cloneable across ring-buffer snapshots).
    pub data: Arc<[u8]>,
}

/// One compressed raw AAC frame (without ADTS header) on the shared QPC 100ns timeline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EncodedAudioPacket {
    /// Presentation timestamp on the shared QPC 100ns timeline.
    pub pts_hns: QpcTimestamp,
    /// Frame duration in 100ns ticks (typically `1024 / 48000 s` ≈ `213_333` HNS).
    pub duration_hns: i64,
    /// Raw AAC-LC access unit bytes.
    pub data: Arc<[u8]>,
}
