use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::routing_matrix::{RoutingMatrixConfig, RoutingMatrixLive};
use crate::vst3_control::{RemoteControlConfig, Vst3RackConfig};

/// Default Instant Replay lookback duration in seconds (1 minute).
pub const DEFAULT_LOOKBACK_SECS: u16 = 60;
/// Minimum user-configurable replay buffer duration in seconds (15 seconds).
pub const MIN_LOOKBACK_SECS: u16 = 15;
/// Maximum user-configurable replay buffer duration in seconds (20 minutes).
pub const MAX_LOOKBACK_SECS: u16 = 1200;
/// Default long-clip save duration in seconds (1 minute, independent of buffer length).
pub const DEFAULT_LONG_CLIP_SECS: u16 = 60;
/// Minimum user-configurable long-clip save duration in seconds (15 seconds).
pub const MIN_LONG_CLIP_SECS: u16 = MIN_LOOKBACK_SECS;
/// Maximum user-configurable long-clip save duration in seconds (20 minutes, clamped to `lookback_secs`).
pub const MAX_LONG_CLIP_SECS: u16 = MAX_LOOKBACK_SECS;
/// Default short-clip lookback duration in seconds.
pub const DEFAULT_SHORT_CLIP_SECS: u16 = 15;
/// Minimum short-clip lookback duration in seconds.
pub const MIN_SHORT_CLIP_SECS: u16 = 10;
/// Maximum short-clip lookback duration in seconds.
pub const MAX_SHORT_CLIP_SECS: u16 = 30;
/// Maximum supported target recording FPS exposed in UI & config presets.
pub const MAX_TARGET_FPS: u32 = 160;
/// Default Discord share target size cap in MB (Free Discord tier safety cap).
pub const DEFAULT_DISCORD_SHARE_MAX_MB: u32 = 10;
/// Minimum user-configurable Discord share target size cap in MB.
pub const MIN_DISCORD_SHARE_MAX_MB: u32 = 5;
/// Maximum user-configurable Discord share target size cap in MB.
pub const MAX_DISCORD_SHARE_MAX_MB: u32 = 500;
/// Data-driven Discord share preset buttons (`< 10 MB`, `< 25 MB`, `< 50 MB`, `< 100 MB`).
pub const DISCORD_SHARE_PRESETS_MB: [u32; 4] = [10, 25, 50, 100];

const fn clamp_discord_share_mb(max_mb: u32) -> u64 {
    if max_mb < MIN_DISCORD_SHARE_MAX_MB {
        MIN_DISCORD_SHARE_MAX_MB as u64
    } else if max_mb > MAX_DISCORD_SHARE_MAX_MB {
        MAX_DISCORD_SHARE_MAX_MB as u64
    } else {
        max_mb as u64
    }
}

/// Conservative hard byte ceiling for a target `max_mb` Discord upload cap.
///
/// Stays strictly below both decimal `max_mb * 1_000_000` bytes and binary `max_mb` MiB,
/// leaving headroom for Discord's multipart HTTP upload framing.
#[must_use]
pub const fn discord_hard_cap_bytes(max_mb: u32) -> u64 {
    clamp_discord_share_mb(max_mb) * 995_000
}

/// Pass-1 encode byte budget (~96% of [`discord_hard_cap_bytes`]) for predictable VBR sizing.
#[must_use]
pub const fn discord_target_encode_bytes(max_mb: u32) -> u64 {
    clamp_discord_share_mb(max_mb) * 955_000
}
/// Default localhost port for Counter-Strike 2 official Valve Game State Integration (GSI).
pub const DEFAULT_CS2_GSI_PORT: u16 = 47392;
/// Minimum user-configurable localhost port for CS2 GSI (unprivileged user range).
pub const MIN_CS2_GSI_PORT: u16 = 1024;
/// Hardware H.264 encoder maximum frame dimension (NVIDIA NVENC / AMD VCN H.264 ceiling).
const MAX_H264_HW_DIM: u32 = 4096;
/// Hardware HEVC / AV1 encoder maximum frame dimension (supports 4K / ultrawide 8K).
const MAX_HEVC_AV1_HW_DIM: u32 = 8192;

/// Video compression codec for hardware encoding and MP4 output.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum VideoCodec {
    /// Universal compatibility: Discord, phones, browsers, all editors.
    #[default]
    H264,
    /// ~40% smaller clips and buffer at equal quality; unlocks 4K 120–160 FPS on modern GPUs.
    Hevc,
    /// Highest efficiency & sharpest fast motion; requires RTX 40+, RX 7000+, or Intel Arc.
    Av1,
}

impl VideoCodec {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::H264 => "Plays everywhere: Discord, phones, browsers.",
            Self::Hevc => "~40% smaller clips & buffer · supports 4K 120–160 FPS.",
            Self::Av1 => "Smallest files & sharpest motion · needs RTX 40+, RX 7000+, or Arc.",
        }
    }

    #[must_use]
    pub const fn max_hw_dim(self) -> u32 {
        match self {
            Self::H264 => MAX_H264_HW_DIM,
            Self::Hevc | Self::Av1 => MAX_HEVC_AV1_HW_DIM,
        }
    }
}

/// Hardware video encoder codecs detected on the active GPU.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct AvailableCodecs {
    pub h264: bool,
    pub hevc: bool,
    pub av1: bool,
    pub hevc_10bit: bool,
    pub av1_10bit: bool,
}

impl AvailableCodecs {
    #[must_use]
    pub const fn supports(self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => self.h264,
            VideoCodec::Hevc => self.hevc,
            VideoCodec::Av1 => self.av1,
        }
    }

    #[must_use]
    pub const fn supports_10bit(self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::H264 => false,
            VideoCodec::Hevc => self.hevc_10bit,
            VideoCodec::Av1 => self.av1_10bit,
        }
    }
}

/// Smart Bitrate peak headroom tier when Smart Bitrate (Peak-Constrained VBR) is enabled.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SmartBitrateQuality {
    /// Busy moments get up to 1.5x the target bitrate.
    Balanced,
    /// Busy moments get up to 1.7x the target bitrate. The presets use this.
    #[default]
    High,
    /// Busy moments get up to 2.0x the target bitrate for maximum action sharpness.
    VeryHigh,
}

impl SmartBitrateQuality {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Balanced => "Balanced",
            Self::High => "High",
            Self::VeryHigh => "Very high",
        }
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Balanced => "Busy moments get up to 1.5x the bitrate for smaller clips.",
            Self::High => "Busy moments get up to 1.7x the bitrate. The presets use this.",
            Self::VeryHigh => {
                "Busy moments get up to 2.0x the bitrate for sharpest high-motion detail."
            }
        }
    }

    /// Peak bitrate multiplier expressed in tenths (`15` = 1.5x, `17` = 1.7x, `20` = 2.0x).
    #[must_use]
    pub const fn peak_multiplier_tenths(self) -> u32 {
        match self {
            Self::Balanced => 15,
            Self::High => 17,
            Self::VeryHigh => 20,
        }
    }

    /// Hardware MFT quality hint (`1..=100`).
    #[must_use]
    pub const fn encoder_quality(self) -> u8 {
        match self {
            Self::Balanced => 72,
            Self::High => 80,
            Self::VeryHigh => 90,
        }
    }
}

/// Compute a perceptual target video bitrate in Mbps for `(width, height, fps, codec)` so
/// fast-motion gameplay stays sharp across 720p, 1080p, 1440p, 4K, and 30..=160+ FPS.
///
/// Anchored at `24 Mbps` for `1920x1080 @ 60 FPS` H.264 with sub-linear resolution (`^0.85`)
/// and frame-rate (`^0.72`) scaling plus codec efficiency factors (`HEVC 0.72x`, `AV1 0.65x`).
#[must_use]
pub fn recommended_bitrate_mbps(width: u32, height: u32, fps: u32, codec: VideoCodec) -> u32 {
    let pixels = (f64::from(width.max(2)) * f64::from(height.max(2))).max(1.0);
    let res_factor = (pixels / (1920.0 * 1080.0)).powf(0.85);
    let fps_factor = (f64::from(fps.clamp(15, 240)) / 60.0).powf(0.72);
    let codec_factor = match codec {
        VideoCodec::H264 => 1.0,
        VideoCodec::Hevc => 0.72,
        VideoCodec::Av1 => 0.65,
    };
    let raw = 24.0 * res_factor * fps_factor * codec_factor;
    let rounded = if raw < 12.0 {
        raw.round() as u32
    } else {
        ((raw / 2.0).round() as u32) * 2
    };
    rounded.clamp(6, 200)
}

/// Curated one-click recording quality preset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QualityPreset {
    /// 720p · 30 FPS · 8 Mbps
    Low,
    /// 1080p · 60 FPS · 20 Mbps
    Standard,
    /// Native · 60 FPS · 32 Mbps
    High,
    /// Native · 60 FPS · 60 Mbps
    Ultra,
    /// User customized resolution, FPS, bitrate, or smart bitrate settings.
    Custom,
}

impl QualityPreset {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Standard => "Standard",
            Self::High => "High",
            Self::Ultra => "Ultra",
            Self::Custom => "Custom",
        }
    }

    #[must_use]
    pub const fn subtitle(self) -> &'static str {
        match self {
            Self::Low => "720p · 30 FPS · 8 Mbps",
            Self::Standard => "1080p · 60 FPS · 20 Mbps",
            Self::High => "Native · 60 FPS · 32 Mbps",
            Self::Ultra => "Native · 60 FPS · 60 Mbps",
            Self::Custom => "Tailored resolution, FPS & bitrate",
        }
    }
}

/// Lookback threshold (seconds) above which [`BufferStorageMode::DiskLowRam`] is recommended in the UI
/// (3–20 minute buffers or low-RAM PCs).
pub const DISK_CACHE_RECOMMENDED_MIN_LOOKBACK_SECS: u16 = 180;

/// Where completed 2-second replay buffer GOPs are stored while rolling in the background.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BufferStorageMode {
    /// Keep only the live 2s GOP (~3–5 MB) in RAM and spool completed GOPs to a rolling temp cache
    /// on SSD (~45–65 MB total app RAM; recommended for 3–20 min buffers or low-RAM PCs).
    DiskLowRam,
    /// Keep the entire compressed GOP ring in contiguous RAM slabs (strictly 0 B/s idle SSD writes;
    /// default for short lookbacks `<= 60s`).
    #[default]
    RamOnly,
}

impl BufferStorageMode {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::DiskLowRam => "Disk Cache (Low RAM)",
            Self::RamOnly => "RAM Only (0 Disk I/O)",
        }
    }
}

/// Output recording resolution preset (scaled on the GPU, never upscaled).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputResolution {
    /// Record at the exact native resolution of the captured display or window (no scaling).
    #[default]
    Native,
    /// Scale down to 720p while preserving aspect ratio (never upscales smaller displays).
    P720,
    /// Scale down to 1080p while preserving aspect ratio (never upscales smaller displays).
    P1080,
    /// Scale down to 1440p while preserving aspect ratio (never upscales smaller displays).
    P1440,
    /// Scale down to 4K / 2160p while preserving aspect ratio (never upscales smaller displays).
    P2160,
}

impl OutputResolution {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Native => "Native",
            Self::P720 => "720p",
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
            Self::P2160 => "4K",
        }
    }

    #[must_use]
    pub const fn short_edge(self) -> Option<u32> {
        match self {
            Self::Native => None,
            Self::P720 => Some(720),
            Self::P1080 => Some(1080),
            Self::P1440 => Some(1440),
            Self::P2160 => Some(2160),
        }
    }

    /// Resolve the even-aligned `(width, height)` to encode for a specific [`VideoCodec`].
    /// Preserves source aspect ratio (16:9, 16:10, 21:9 ultrawide, portrait), **never upscales**
    /// above native source dimensions, and clamps proportionally within the codec's hardware ceiling.
    #[must_use]
    pub fn resolve_dimensions_for_codec(
        self,
        src_w: u32,
        src_h: u32,
        codec: VideoCodec,
    ) -> (u32, u32) {
        let (base_w, base_h) = if src_w >= 2 && src_h >= 2 {
            (src_w, src_h)
        } else {
            (1920, 1080)
        };
        let src_short = base_w.min(base_h);

        let (mut out_w, mut out_h) = match self.short_edge() {
            None => (round_even_u32(base_w), round_even_u32(base_h)),
            // Never upscale: if the display's native short edge is already <= target, keep Native.
            Some(target_short) if target_short >= src_short => {
                (round_even_u32(base_w), round_even_u32(base_h))
            }
            Some(target_short) => {
                if base_w >= base_h {
                    let h = target_short;
                    let w = round_even_f64(
                        (f64::from(base_w) * f64::from(target_short)) / f64::from(base_h),
                    );
                    (w, h)
                } else {
                    let w = target_short;
                    let h = round_even_f64(
                        (f64::from(base_h) * f64::from(target_short)) / f64::from(base_w),
                    );
                    (w, h)
                }
            }
        };

        let max_hw = codec.max_hw_dim();
        let max_dim = out_w.max(out_h);
        if max_dim > max_hw {
            let scale = f64::from(max_hw) / f64::from(max_dim);
            out_w = round_even_f64(f64::from(out_w) * scale).min(max_hw);
            out_h = round_even_f64(f64::from(out_h) * scale).min(max_hw);
        }

        (out_w.max(2), out_h.max(2))
    }
}

fn round_even_f64(val: f64) -> u32 {
    ((val / 2.0).round().max(1.0) as u32) * 2
}

fn round_even_u32(val: u32) -> u32 {
    (val & !1).max(2)
}

/// Hardware encoder rate-control strategy.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "mode", rename_all = "kebab-case")]
pub enum RateControlMode {
    /// Constant bitrate targeting `bitrate_mbps`.
    Cbr,
    /// Quality-targeted VBR (`quality`: 1..=100, capped by `bitrate_mbps`).
    QualityVbr { quality: u8 },
    /// Unconstrained VBR averaging `bitrate_mbps`.
    Vbr,
}

impl Default for RateControlMode {
    fn default() -> Self {
        Self::QualityVbr { quality: 75 }
    }
}

/// Microphone input activation mode (NVIDIA ShadowPlay style).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MicInputMode {
    #[default]
    Off,
    AlwaysOn,
    PushToTalk,
}

impl MicInputMode {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::AlwaysOn => "Always On",
            Self::PushToTalk => "Push to Talk",
        }
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}

/// Microphone noise suppression strategy (runs in 10 ms / 480-sample 48 kHz frames — matching
/// both RNNoise and Krisp Audio SDK's native frame contract).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NoiseSuppressionMode {
    #[default]
    Off,
    /// Built-in zero-dependency 80 Hz high-pass + smooth RMS voice noise gate.
    NoiseGate,
    /// Pure-Rust Xiph RNNoise neural voice denoiser (`nnnoiseless`, 10 ms / 48 kHz).
    RnNoise,
    /// Planned Krisp Audio SDK native C FFI backend (requires licensed Krisp SDK DLL + `.kef` model).
    Krisp,
}

/// How captured microphone channels map into Wisp's 48 kHz stereo audio pipeline.
///
/// Defaults to [`Self::Mono`] so 1-channel mics, 2-channel XLR audio interfaces with a single
/// active input (e.g. Focusrite Scarlett Solo/2i2 where Input 1 is Left-only and Input 2 is
/// silent), and multi-channel interfaces always play centered in both ears at full volume.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MicChannelMode {
    /// Center microphone audio in both ears (default). Automatically preserves full unity gain
    /// when only one channel of a stereo/multi-channel interface is active, and sums cleanly
    /// without clipping when both channels carry signal.
    #[default]
    Mono,
    /// Isolate Left (`ch 0`) and duplicate to both ears (ignores an unrelated source on Input 2).
    Left,
    /// Isolate Right (`ch 1`) and duplicate to both ears (ignores an unrelated source on Input 1).
    Right,
    /// Preserve raw stereo `[L, R]` microphone channels untouched (for stereo/binaural mics).
    Stereo,
}

impl MicChannelMode {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Mono => "Mono",
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Stereo => "Stereo",
        }
    }
}

/// Screen anchor corner (or custom dragged position) for floating pop-up notifications.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum NotificationPosition {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
    /// User dragged the pop-up notification to a custom virtual-screen position.
    Custom,
}

impl NotificationPosition {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::TopLeft => "Top-Left",
            Self::TopRight => "Top-Right",
            Self::BottomLeft => "Bottom-Left",
            Self::BottomRight => "Bottom-Right",
            Self::Custom => "Custom",
        }
    }
}

/// MP4 audio track layout (NVIDIA ShadowPlay style).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum AudioTrackMode {
    /// Mix System Sounds + Microphone into a single stereo AAC-LC track (universal playback).
    #[default]
    SingleTrack,
    /// Save System Sounds on Track 1 and Microphone on Track 2 for independent video editing.
    SeparateTracks,
    /// Phase 3 (`P3-02`, opt-in Beta): save seven addressable AAC-LC tracks (`MasterMix`,
    /// `DesktopAll`, `Game`, `VoiceChat`, `Browsers`, `Music`, `Microphone`) with
    /// `alternate_group` flags and a `<stem>.audio.json` manifest sidecar for post-save clip
    /// remixing.
    SevenTrackPerApp,
}

/// Decoded RGBA preview image for capture source cards and MP4 clip thumbnails.
#[derive(Clone, Debug)]
pub struct PreviewImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Category of an enumerated capture source (Discord-style Applications vs Entire Screen).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureSourceKind {
    Screen,
    Application,
}

/// Enumerated monitor or open application window with a live preview thumbnail.
#[derive(Clone, Debug)]
pub struct CaptureSourcePreview {
    pub id: String,
    pub kind: CaptureSourceKind,
    pub title: String,
    pub subtitle: String,
    pub target: CaptureTarget,
    pub thumbnail: Option<PreviewImage>,
}

/// Active Windows WASAPI audio device descriptor shared between `replay-audio` and `replay-ui`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// One-click curated microphone DSP presets (`P3-04`).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MicDspPreset {
    /// Neutral flat EQ with safety 80 Hz HPF + Clipguard anti-clip limiter.
    Flat,
    /// Radio / podcast vocal clarity: 85 Hz HPF, gentle low warmth, mud cut, presence & air lift,
    /// 6.5 kHz de-esser, 3.5:1 broadcast compressor, and -1.0 dBFS Clipguard limiter.
    #[default]
    Broadcast,
    /// Crisp competitive callout voice: 100 Hz HPF, low-mid cleanup, upper-mid clarity boost,
    /// 6.5 kHz de-esser, tight 4.0:1 compressor, and -1.0 dBFS Clipguard limiter.
    Presence,
    /// Smooth deep vocal tone: 75 Hz HPF, low-shelf warmth, gentle sibilance & harshness taming,
    /// smooth 2.8:1 compressor, and -1.0 dBFS Clipguard limiter.
    Warmth,
    /// User-customized DSP rack settings.
    Custom,
}

impl MicDspPreset {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Flat => "FLAT",
            Self::Broadcast => "BROADCAST",
            Self::Presence => "PRESENCE",
            Self::Warmth => "WARMTH",
            Self::Custom => "CUSTOM",
        }
    }
}

/// One parametric biquad band inside [`MicDspConfig::eq_bands`].
///
/// Band 0 operates as a Low Shelf, Bands 1..=3 operate as Peaking filters, and Band 4
/// operates as a High Shelf. Setting `gain_db_tenths == 0` bypasses the band completely.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct EqBandConfig {
    /// Center / corner frequency in Hz (`40..=16000`).
    pub freq_hz: u16,
    /// Gain in tenths of a dB (`-120..=120`, i.e., `-12.0..=+12.0 dB`).
    pub gain_db_tenths: i16,
    /// Filter Q factor in hundredths (`30..=400`, i.e., `0.30..=4.00`).
    pub q_hundredths: u16,
}

impl Default for EqBandConfig {
    fn default() -> Self {
        Self {
            freq_hz: 1000,
            gain_db_tenths: 0,
            q_hundredths: 100,
        }
    }
}

impl EqBandConfig {
    #[must_use]
    pub const fn new(freq_hz: u16, gain_db_tenths: i16, q_hundredths: u16) -> Self {
        Self {
            freq_hz,
            gain_db_tenths,
            q_hundredths,
        }
    }
}

/// Default flat 5-band parametric EQ layout (`100 Hz`, `250 Hz`, `1 kHz`, `3.5 kHz`, `10 kHz`).
#[must_use]
pub const fn default_flat_eq_bands() -> [EqBandConfig; 5] {
    [
        EqBandConfig::new(100, 0, 71),
        EqBandConfig::new(250, 0, 120),
        EqBandConfig::new(1000, 0, 100),
        EqBandConfig::new(3500, 0, 110),
        EqBandConfig::new(10000, 0, 71),
    ]
}

/// Built-in pure-Rust microphone DSP effects rack configuration (`P3-04`).
///
/// Runs inline on the 48 kHz / 10 ms microphone frame pipeline right after noise suppression
/// and before live "Hear yourself" sidetone monitoring & AAC encoding. Strictly zero-cost
/// (`0%` CPU, `0` allocations) when `enabled == false`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct MicDspConfig {
    /// Master DSP rack enable toggle (default `false` -> zero overhead / bit-exact bypass).
    pub enabled: bool,
    /// Active curated preset (automatically updated to `Custom` on manual tweaks).
    pub preset: MicDspPreset,
    /// 2nd-order Butterworth High-Pass Filter for desk/fan/plosive rumble removal.
    pub hpf_enabled: bool,
    /// HPF cutoff frequency in Hz (`60..=160`, default `85`).
    pub hpf_cutoff_hz: u16,
    /// Smooth Noise Gate & Expander with configurable threshold, floor, attack, hold, release.
    pub gate_enabled: bool,
    /// Gate opening threshold in dBFS (`-60..=-10`, default `-42`).
    pub gate_threshold_db: i8,
    /// Resting attenuation floor when closed in dB (`-60..=0`, default `-28`).
    pub gate_floor_db: i8,
    /// Gate attack time in milliseconds (`1..=50`, default `4`).
    pub gate_attack_ms: u16,
    /// Gate hold time in milliseconds (`20..=500`, default `140`).
    pub gate_hold_ms: u16,
    /// Gate release time in milliseconds (`20..=500`, default `160`).
    pub gate_release_ms: u16,
    /// 5-Band Parametric Biquad EQ (Low Shelf, 3× Peaking, High Shelf).
    pub eq_enabled: bool,
    /// Five parametric EQ bands (`100 Hz`, `250 Hz`, `1 kHz`, `3.5 kHz`, `10 kHz`).
    pub eq_bands: [EqBandConfig; 5],
    /// Split-band dynamic sibilance reducer (De-Esser).
    pub deesser_enabled: bool,
    /// De-Esser sibilance center frequency in Hz (`4500..=10000`, default `6500`).
    pub deesser_freq_hz: u16,
    /// De-Esser detector threshold in dBFS (`-45..=-5`, default `-24`).
    pub deesser_threshold_db: i8,
    /// Maximum sibilance attenuation in dB (`0..=18`, default `8`).
    pub deesser_max_reduction_db: u8,
    /// Broadcast soft-knee vocal compressor.
    pub compressor_enabled: bool,
    /// Compressor threshold in dBFS (`-40..=0`, default `-18`).
    pub comp_threshold_db: i8,
    /// Compressor ratio in tenths (`10..=100`, i.e., `1.0:1..=10.0:1`, default `35` = `3.5:1`).
    pub comp_ratio_tenths: u8,
    /// Compressor attack time in milliseconds (`1..=80`, default `8`).
    pub comp_attack_ms: u16,
    /// Compressor release time in milliseconds (`20..=600`, default `140`).
    pub comp_release_ms: u16,
    /// Post-compressor makeup gain in tenths of a dB (`0..=180`, default `30` = `+3.0 dB`).
    pub comp_makeup_db_tenths: i16,
    /// "Clipguard-style" 2 ms lookahead soft-knee brickwall anti-clip limiter.
    pub limiter_enabled: bool,
    /// Output ceiling in tenths of a dBFS (`-60..=-1`, default `-10` = `-1.0 dBFS`).
    pub limiter_ceiling_db_tenths: i16,
}

impl Default for MicDspConfig {
    fn default() -> Self {
        let mut cfg = Self::for_preset(MicDspPreset::Broadcast);
        cfg.enabled = false;
        cfg
    }
}

impl MicDspConfig {
    /// Construct a curated DSP rack profile (with `enabled = true`).
    #[must_use]
    pub const fn for_preset(preset: MicDspPreset) -> Self {
        match preset {
            MicDspPreset::Flat => Self {
                enabled: true,
                preset: MicDspPreset::Flat,
                hpf_enabled: true,
                hpf_cutoff_hz: 80,
                gate_enabled: false,
                gate_threshold_db: -42,
                gate_floor_db: -28,
                gate_attack_ms: 4,
                gate_hold_ms: 140,
                gate_release_ms: 160,
                eq_enabled: false,
                eq_bands: default_flat_eq_bands(),
                deesser_enabled: false,
                deesser_freq_hz: 6500,
                deesser_threshold_db: -24,
                deesser_max_reduction_db: 8,
                compressor_enabled: false,
                comp_threshold_db: -18,
                comp_ratio_tenths: 30,
                comp_attack_ms: 8,
                comp_release_ms: 140,
                comp_makeup_db_tenths: 0,
                limiter_enabled: true,
                limiter_ceiling_db_tenths: -10,
            },
            MicDspPreset::Broadcast | MicDspPreset::Custom => Self {
                enabled: true,
                preset: MicDspPreset::Broadcast,
                hpf_enabled: true,
                hpf_cutoff_hz: 85,
                gate_enabled: false,
                gate_threshold_db: -42,
                gate_floor_db: -28,
                gate_attack_ms: 4,
                gate_hold_ms: 140,
                gate_release_ms: 160,
                eq_enabled: true,
                eq_bands: [
                    EqBandConfig::new(100, 20, 71),
                    EqBandConfig::new(250, -25, 120),
                    EqBandConfig::new(1000, 0, 100),
                    EqBandConfig::new(3500, 25, 110),
                    EqBandConfig::new(10000, 15, 71),
                ],
                deesser_enabled: true,
                deesser_freq_hz: 6500,
                deesser_threshold_db: -24,
                deesser_max_reduction_db: 8,
                compressor_enabled: true,
                comp_threshold_db: -18,
                comp_ratio_tenths: 35,
                comp_attack_ms: 8,
                comp_release_ms: 140,
                comp_makeup_db_tenths: 30,
                limiter_enabled: true,
                limiter_ceiling_db_tenths: -10,
            },
            MicDspPreset::Presence => Self {
                enabled: true,
                preset: MicDspPreset::Presence,
                hpf_enabled: true,
                hpf_cutoff_hz: 100,
                gate_enabled: false,
                gate_threshold_db: -42,
                gate_floor_db: -28,
                gate_attack_ms: 4,
                gate_hold_ms: 140,
                gate_release_ms: 160,
                eq_enabled: true,
                eq_bands: [
                    EqBandConfig::new(100, -10, 71),
                    EqBandConfig::new(250, -30, 125),
                    EqBandConfig::new(1000, 5, 100),
                    EqBandConfig::new(3500, 35, 115),
                    EqBandConfig::new(10000, 20, 71),
                ],
                deesser_enabled: true,
                deesser_freq_hz: 6500,
                deesser_threshold_db: -22,
                deesser_max_reduction_db: 9,
                compressor_enabled: true,
                comp_threshold_db: -20,
                comp_ratio_tenths: 40,
                comp_attack_ms: 6,
                comp_release_ms: 120,
                comp_makeup_db_tenths: 40,
                limiter_enabled: true,
                limiter_ceiling_db_tenths: -10,
            },
            MicDspPreset::Warmth => Self {
                enabled: true,
                preset: MicDspPreset::Warmth,
                hpf_enabled: true,
                hpf_cutoff_hz: 75,
                gate_enabled: false,
                gate_threshold_db: -42,
                gate_floor_db: -28,
                gate_attack_ms: 4,
                gate_hold_ms: 140,
                gate_release_ms: 160,
                eq_enabled: true,
                eq_bands: [
                    EqBandConfig::new(100, 30, 71),
                    EqBandConfig::new(250, 10, 110),
                    EqBandConfig::new(1000, 0, 100),
                    EqBandConfig::new(3500, -15, 105),
                    EqBandConfig::new(10000, 5, 71),
                ],
                deesser_enabled: true,
                deesser_freq_hz: 7000,
                deesser_threshold_db: -24,
                deesser_max_reduction_db: 6,
                compressor_enabled: true,
                comp_threshold_db: -16,
                comp_ratio_tenths: 28,
                comp_attack_ms: 10,
                comp_release_ms: 180,
                comp_makeup_db_tenths: 25,
                limiter_enabled: true,
                limiter_ceiling_db_tenths: -10,
            },
        }
    }

    /// Apply a curated [`MicDspPreset`] while preserving master `enabled` and noise-gate settings.
    pub fn apply_preset(&mut self, preset: MicDspPreset) {
        if preset == MicDspPreset::Custom {
            self.preset = MicDspPreset::Custom;
            return;
        }
        let was_enabled = self.enabled;
        let gate = (
            self.gate_enabled,
            self.gate_threshold_db,
            self.gate_floor_db,
            self.gate_attack_ms,
            self.gate_hold_ms,
            self.gate_release_ms,
        );
        *self = Self::for_preset(preset);
        self.enabled = was_enabled;
        self.gate_enabled = gate.0;
        self.gate_threshold_db = gate.1;
        self.gate_floor_db = gate.2;
        self.gate_attack_ms = gate.3;
        self.gate_hold_ms = gate.4;
        self.gate_release_ms = gate.5;
    }

    /// True if the rack is enabled and at least one processing stage is turned on.
    #[must_use]
    pub const fn any_stage_active(&self) -> bool {
        self.enabled
            && (self.hpf_enabled
                || self.gate_enabled
                || self.eq_enabled
                || self.deesser_enabled
                || self.compressor_enabled
                || self.limiter_enabled)
    }

    pub fn validate(&self) -> Result<(), SettingsError> {
        check_range_u32("mic_dsp.hpf_cutoff_hz", self.hpf_cutoff_hz, 60, 160)?;
        check_range_i32(
            "mic_dsp.gate_threshold_db",
            self.gate_threshold_db,
            -60,
            -10,
        )?;
        check_range_i32("mic_dsp.gate_floor_db", self.gate_floor_db, -60, 0)?;
        check_range_u32("mic_dsp.gate_attack_ms", self.gate_attack_ms, 1, 50)?;
        check_range_u32("mic_dsp.gate_hold_ms", self.gate_hold_ms, 20, 500)?;
        check_range_u32("mic_dsp.gate_release_ms", self.gate_release_ms, 20, 500)?;
        for band in self.eq_bands {
            check_range_u32("mic_dsp.eq_bands.freq_hz", band.freq_hz, 40, 16_000)?;
            check_range_i32(
                "mic_dsp.eq_bands.gain_db_tenths",
                band.gain_db_tenths,
                -120,
                120,
            )?;
            check_range_u32("mic_dsp.eq_bands.q_hundredths", band.q_hundredths, 30, 400)?;
        }
        check_range_u32(
            "mic_dsp.deesser_freq_hz",
            self.deesser_freq_hz,
            4_500,
            10_000,
        )?;
        check_range_i32(
            "mic_dsp.deesser_threshold_db",
            self.deesser_threshold_db,
            -45,
            -5,
        )?;
        check_range_u32(
            "mic_dsp.deesser_max_reduction_db",
            self.deesser_max_reduction_db,
            0,
            18,
        )?;
        check_range_i32("mic_dsp.comp_threshold_db", self.comp_threshold_db, -40, 0)?;
        check_range_u32("mic_dsp.comp_ratio_tenths", self.comp_ratio_tenths, 10, 100)?;
        check_range_u32("mic_dsp.comp_attack_ms", self.comp_attack_ms, 1, 80)?;
        check_range_u32("mic_dsp.comp_release_ms", self.comp_release_ms, 20, 600)?;
        check_range_i32(
            "mic_dsp.comp_makeup_db_tenths",
            self.comp_makeup_db_tenths,
            0,
            180,
        )?;
        check_range_i32(
            "mic_dsp.limiter_ceiling_db_tenths",
            self.limiter_ceiling_db_tenths,
            -60,
            -1,
        )?;
        Ok(())
    }
}

/// Sidechain Auto-Ducking configuration (`P3-04`): smoothly lowers desktop/system volume
/// while the microphone is speaking, then recovers gently on release.
///
/// In `SevenTrackPerApp` mode, isolated per-app stems (`Game`, `VoiceChat`, `Browsers`, `Music`,
/// `DesktopAll`) remain clean/unducked for post-save remixing while `MasterMix` receives the
/// ducked blend.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct AutoDuckConfig {
    /// Enable sidechain auto-ducking (default `false` -> zero overhead).
    pub enabled: bool,
    /// Attenuation depth applied to desktop audio while speaking (`3..=24` dB, default `10`).
    pub duck_amount_db: u8,
    /// Microphone speech detection threshold in dBFS (`-50..=-10`, default `-32`).
    pub threshold_db: i8,
    /// Ducking attack time in milliseconds (`5..=200`, default `25`).
    pub attack_ms: u16,
    /// Recovery release time in milliseconds (`50..=1500`, default `350`).
    pub release_ms: u16,
}

impl Default for AutoDuckConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            duck_amount_db: 10,
            threshold_db: -32,
            attack_ms: 25,
            release_ms: 350,
        }
    }
}

impl AutoDuckConfig {
    pub fn validate(&self) -> Result<(), SettingsError> {
        check_range_u32("auto_duck.duck_amount_db", self.duck_amount_db, 3, 24)?;
        check_range_i32("auto_duck.threshold_db", self.threshold_db, -50, -10)?;
        check_range_u32("auto_duck.attack_ms", self.attack_ms, 5, 200)?;
        check_range_u32("auto_duck.release_ms", self.release_ms, 50, 1_500)?;
        Ok(())
    }
}

/// Real-time audio mix controls applied without restarting video capture or dropping the GOP ring.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct AudioMixParams {
    pub system_enabled: bool,
    pub system_volume_pct: u8,
    pub mic_mode: MicInputMode,
    pub mic_ptt_vk: u32,
    pub mic_volume_pct: u8,
    pub mic_boost_pct: u8,
    /// Microphone channel mapping (`Mono` default centers 1-sided interface inputs in both ears).
    pub mic_channel_mode: MicChannelMode,
    pub mic_noise_suppression: NoiseSuppressionMode,
    /// Built-in pure-Rust microphone DSP rack (HPF, Gate, 5-Band EQ, De-Esser, Compressor, Limiter).
    pub mic_dsp: MicDspConfig,
    /// Sidechain auto-ducking of desktop audio triggered by microphone speech.
    pub auto_duck: AutoDuckConfig,
    /// Wave Link-style 6×5 horizontal routing matrix live snapshot (`P3-05`, zero-alloc `Copy`).
    pub routing_matrix: RoutingMatrixLive,
    /// Transient live sidetone monitor ("Hear yourself") for testing mic volume, boost, PTT, and DSP.
    pub mic_monitor: bool,
}

impl Default for AudioMixParams {
    fn default() -> Self {
        Self {
            system_enabled: true,
            system_volume_pct: 100,
            mic_mode: MicInputMode::Off,
            mic_ptt_vk: u32::from(b'V'),
            mic_volume_pct: 100,
            mic_boost_pct: 0,
            mic_channel_mode: MicChannelMode::Mono,
            mic_noise_suppression: NoiseSuppressionMode::Off,
            mic_dsp: MicDspConfig::default(),
            auto_duck: AutoDuckConfig::default(),
            routing_matrix: RoutingMatrixLive::default(),
            mic_monitor: false,
        }
    }
}

impl AudioMixParams {
    /// Convert `system_volume_pct` (0..=100) to linear amplitude gain (`0.0..=1.0`).
    #[must_use]
    pub fn system_gain(self) -> f32 {
        if !self.system_enabled {
            0.0
        } else {
            f32::from(self.system_volume_pct.min(100)) / 100.0
        }
    }

    /// Convert `mic_volume_pct` (0..=100) + `mic_boost_pct` (0..=100, up to +18 dB) to linear gain.
    #[must_use]
    pub fn mic_gain(self) -> f32 {
        let vol = f32::from(self.mic_volume_pct.min(100)) / 100.0;
        if vol <= 0.0 {
            return 0.0;
        }
        let boost_db = (f32::from(self.mic_boost_pct.min(100)) / 100.0) * 18.0;
        vol * 10.0_f32.powf(boost_db / 20.0)
    }
}

/// What display or application window to capture.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", content = "value", rename_all = "kebab-case")]
pub enum CaptureTarget {
    /// Primary Windows monitor.
    PrimaryMonitor,
    /// Zero-based display monitor index.
    MonitorIndex(usize),
    /// First visible top-level window whose title contains this case-insensitive substring.
    WindowTitleContains(String),
    /// Application window matched resiliently across restarts: prefers `title_hint` within
    /// `exe_name` and falls back to the best visible top-level window owned by `exe_name` when
    /// the window title changes between sessions.
    WindowApp {
        exe_name: String,
        #[serde(default)]
        title_hint: String,
    },
}

impl CaptureTarget {
    /// Parse CLI syntax: `"primary"`, `"monitor:<idx>"`, `"window:<substr>"`, or `"app:<exe>"`.
    pub fn parse(raw: &str) -> Result<Self, SettingsError> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("primary") {
            return Ok(Self::PrimaryMonitor);
        }
        if let Some(rest) = trimmed.strip_prefix("monitor:") {
            let idx = rest
                .trim()
                .parse::<usize>()
                .map_err(|_| SettingsError::InvalidTarget(raw.to_string()))?;
            return Ok(Self::MonitorIndex(idx));
        }
        if let Some(rest) = trimmed.strip_prefix("window:") {
            let needle = rest.trim();
            if needle.is_empty() {
                return Err(SettingsError::InvalidTarget(raw.to_string()));
            }
            return Ok(Self::WindowTitleContains(needle.to_string()));
        }
        if let Some(rest) = trimmed.strip_prefix("app:") {
            let exe = rest.trim();
            if exe.is_empty() {
                return Err(SettingsError::InvalidTarget(raw.to_string()));
            }
            return Ok(Self::WindowApp {
                exe_name: exe.to_string(),
                title_hint: String::new(),
            });
        }
        Err(SettingsError::InvalidTarget(raw.to_string()))
    }

    /// True when this target captures a specific application window rather than a display monitor.
    #[must_use]
    pub const fn is_window(&self) -> bool {
        matches!(self, Self::WindowTitleContains(_) | Self::WindowApp { .. })
    }

    /// Validate that window target fields are non-empty.
    pub fn validate(&self) -> Result<(), SettingsError> {
        match self {
            Self::PrimaryMonitor | Self::MonitorIndex(_) => Ok(()),
            Self::WindowTitleContains(needle) => {
                if needle.trim().is_empty() {
                    Err(SettingsError::InvalidTarget("window:".into()))
                } else {
                    Ok(())
                }
            }
            Self::WindowApp {
                exe_name,
                title_hint,
            } => {
                if exe_name.trim().is_empty() && title_hint.trim().is_empty() {
                    Err(SettingsError::InvalidTarget("app:".into()))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Concise human-readable label for status banners, HUD hints, and toasts.
    #[must_use]
    pub fn display_label(&self) -> String {
        match self {
            Self::PrimaryMonitor => "Main monitor".to_string(),
            Self::MonitorIndex(idx) => format!("Monitor {}", idx + 1),
            Self::WindowTitleContains(needle) => needle.trim().to_string(),
            Self::WindowApp {
                exe_name,
                title_hint,
            } => {
                let title = title_hint.trim();
                let exe = exe_name.trim();
                if !title.is_empty() && (title.chars().count() <= 40 || exe.is_empty()) {
                    title.to_string()
                } else if !exe.is_empty() {
                    exe.to_string()
                } else {
                    "Application window".to_string()
                }
            }
        }
    }

    /// Executable basename when this target is bound to an application executable.
    #[must_use]
    pub fn window_exe_name(&self) -> Option<&str> {
        match self {
            Self::WindowApp { exe_name, .. } if !exe_name.trim().is_empty() => {
                Some(exe_name.trim())
            }
            _ => None,
        }
    }
}

/// User-configurable Instant Replay preset shared across all pipeline stages.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ReplaySettings {
    /// Rolling Instant Replay buffer window in seconds (`15..=1200`, up to 20 min, default `60`).
    /// Independent of `AppConfig::long_clip_secs` (which slices the tail of this buffer).
    pub lookback_secs: u16,
    /// Target capture and encode frame rate (`15..=240`, presets up to `160`, default `60`).
    pub fps: u32,
    /// Output recording resolution preset (`Native`, `1440p`, `1080p`, `720p`, `4K` — never upscaled).
    pub resolution: OutputResolution,
    /// Hardware video codec (`H.264`, `HEVC`, or `AV1`).
    pub codec: VideoCodec,
    /// Enable 10-bit HDR (`P010` BT.2020 PQ) capture & encoding (requires `HEVC` or `AV1`).
    pub hdr_10bit: bool,
    /// Target video bitrate in Mbps (`1..=200`, default `32`).
    pub bitrate_mbps: u32,
    /// Smart bitrate: busy moments boost above target bitrate while calm moments use less.
    pub smart_bitrate: bool,
    /// Peak headroom tier when `smart_bitrate` is enabled (`Balanced` 1.5x, `High` 1.7x, `VeryHigh` 2.0x).
    pub smart_bitrate_quality: SmartBitrateQuality,
    /// Legacy/low-level rate-control strategy kept synchronized with `smart_bitrate`.
    pub rate_control: RateControlMode,
    /// IDR keyframe interval in seconds (`1..=4`, default `2`).
    pub gop_secs: u8,
    /// Where completed 2-second GOP chunks live (`DiskLowRam` vs `RamOnly`).
    pub buffer_storage: BufferStorageMode,
    /// Include the Windows mouse pointer in recordings (`GraphicsCaptureSession::SetIsCursorCaptureEnabled`).
    pub capture_cursor: bool,
    /// Optional explicit RAM ceiling for the compressed video GOP ring in MiB (`0` = Auto 1.5x
    /// estimated payload; `64..=16384` = manual cap for benchmarking and memory budgeting).
    pub buffer_max_ram_mb: u32,
}

impl Default for ReplaySettings {
    fn default() -> Self {
        Self {
            lookback_secs: DEFAULT_LOOKBACK_SECS,
            fps: 60,
            resolution: OutputResolution::Native,
            codec: VideoCodec::H264,
            hdr_10bit: false,
            bitrate_mbps: 32,
            smart_bitrate: true,
            smart_bitrate_quality: SmartBitrateQuality::High,
            rate_control: RateControlMode::QualityVbr {
                quality: SmartBitrateQuality::High.encoder_quality(),
            },
            gop_secs: 2,
            buffer_storage: BufferStorageMode::RamOnly,
            capture_cursor: true,
            buffer_max_ram_mb: 0,
        }
    }
}

impl ReplaySettings {
    /// Validate all user-configurable bounds before starting capture/encoding.
    pub fn validate(&self) -> Result<(), SettingsError> {
        check_range_u32(
            "lookback_secs",
            self.lookback_secs,
            u32::from(MIN_LOOKBACK_SECS),
            u32::from(MAX_LOOKBACK_SECS),
        )?;
        check_range_u32("fps", self.fps, 15, 240)?;
        check_range_u32("bitrate_mbps", self.bitrate_mbps, 1, 200)?;
        check_range_u32("gop_secs", self.gop_secs, 1, 4)?;
        if self.buffer_max_ram_mb != 0 {
            check_range_u32("buffer_max_ram_mb", self.buffer_max_ram_mb, 64, 16384)?;
        }
        if let RateControlMode::QualityVbr { quality } = self.rate_control {
            check_range_u32("quality", quality, 1, 100)?;
        }
        Ok(())
    }

    /// Estimated encoded video payload size in MiB for the configured lookback window.
    #[must_use]
    pub fn estimated_ring_payload_mb(&self) -> f64 {
        (f64::from(self.bitrate_mbps) * f64::from(self.lookback_secs)) / 8.0
    }

    /// Effective byte cap applied to [`crate::GopRingBuffer`]: either the user's explicit
    /// `buffer_max_ram_mb` ceiling or the conservative auto 1.5x headroom recommendation.
    #[must_use]
    pub fn effective_video_ring_max_bytes(&self) -> usize {
        if self.buffer_max_ram_mb > 0 {
            usize::try_from(u64::from(self.buffer_max_ram_mb) * 1024 * 1024).unwrap_or(usize::MAX)
        } else {
            crate::GopRingBuffer::recommended_max_bytes(self.lookback_secs, self.bitrate_mbps)
        }
    }

    /// Recommended target bitrate in Mbps for this setting's resolved encode dimensions, FPS,
    /// and codec given the source display/window size `(src_w, src_h)`.
    #[must_use]
    pub fn recommended_bitrate_mbps(&self, src_w: u32, src_h: u32) -> u32 {
        let (out_w, out_h) = self
            .resolution
            .resolve_dimensions_for_codec(src_w, src_h, self.codec);
        recommended_bitrate_mbps(out_w, out_h, self.fps, self.codec)
    }

    /// Detect which curated [`QualityPreset`] matches the current resolution, FPS, bitrate,
    /// and smart-bitrate settings (returns [`QualityPreset::Custom`] if tweaked).
    #[must_use]
    pub fn detect_preset(&self) -> QualityPreset {
        if !self.smart_bitrate || self.smart_bitrate_quality != SmartBitrateQuality::High {
            return QualityPreset::Custom;
        }
        match (self.resolution, self.fps, self.bitrate_mbps) {
            (OutputResolution::P720, 30, 8) => QualityPreset::Low,
            (OutputResolution::P1080, 60, 20) => QualityPreset::Standard,
            (OutputResolution::Native, 60, 32) => QualityPreset::High,
            (OutputResolution::Native, 60, 60) => QualityPreset::Ultra,
            _ => QualityPreset::Custom,
        }
    }

    /// Apply one of the curated [`QualityPreset`] profiles (`Low`, `Standard`, `High`, `Ultra`).
    pub fn apply_preset(&mut self, preset: QualityPreset) {
        match preset {
            QualityPreset::Low => {
                self.resolution = OutputResolution::P720;
                self.fps = 30;
                self.bitrate_mbps = 8;
            }
            QualityPreset::Standard => {
                self.resolution = OutputResolution::P1080;
                self.fps = 60;
                self.bitrate_mbps = 20;
            }
            QualityPreset::High => {
                self.resolution = OutputResolution::Native;
                self.fps = 60;
                self.bitrate_mbps = 32;
            }
            QualityPreset::Ultra => {
                self.resolution = OutputResolution::Native;
                self.fps = 60;
                self.bitrate_mbps = 60;
            }
            QualityPreset::Custom => return,
        }
        self.smart_bitrate = true;
        self.smart_bitrate_quality = SmartBitrateQuality::High;
        self.sync_rate_control_from_smart();
    }

    /// Synchronize legacy `rate_control` from the `smart_bitrate` + `smart_bitrate_quality` toggles.
    pub fn sync_rate_control_from_smart(&mut self) {
        self.rate_control = if self.smart_bitrate {
            RateControlMode::QualityVbr {
                quality: self.smart_bitrate_quality.encoder_quality(),
            }
        } else {
            RateControlMode::Cbr
        };
    }

    /// True when 10-bit HDR (`P010`) encoding is requested and compatible with `self.codec`
    /// (`HEVC` Main10 or `AV1` Main 10-bit; H.264 stays 8-bit SDR).
    #[must_use]
    pub const fn effective_hdr_10bit(&self) -> bool {
        self.hdr_10bit && matches!(self.codec, VideoCodec::Hevc | VideoCodec::Av1)
    }

    /// Effective peak bitrate in bits/sec used by Peak-Constrained Smart Bitrate.
    #[must_use]
    pub fn effective_peak_bitrate_bps(&self) -> u32 {
        let base = u64::from(self.bitrate_mbps.max(1)) * 1_000_000;
        let peak = if self.smart_bitrate {
            (base * u64::from(self.smart_bitrate_quality.peak_multiplier_tenths())) / 10
        } else {
            base
        };
        u32::try_from(peak).unwrap_or(u32::MAX)
    }
}

/// Release channel used by the in-app updater (`Settings -> App Settings`).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateTrack {
    /// Public stable releases distributed via `Wisp-Replay/wisp-replay`.
    Stable,
    /// Public Nightly builds distributed via `Wisp-Replay/wisp-replay` GitHub Pre-releases.
    #[serde(alias = "beta", alias = "preview", alias = "public_preview")]
    Nightly,
}

impl UpdateTrack {
    pub const ALL: &'static [Self] = &[Self::Stable, Self::Nightly];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stable => "Stable",
            Self::Nightly => "Nightly",
        }
    }

    #[must_use]
    pub fn default_for_version(version: &str) -> Self {
        if version.contains("-nightly.") || version.contains("-beta.") {
            Self::Nightly
        } else {
            Self::Stable
        }
    }
}

/// Default update track derived from the compiled application version (`Nightly` for prereleases, else `Stable`).
#[must_use]
pub fn default_update_track() -> UpdateTrack {
    UpdateTrack::default_for_version(crate::APP_VERSION)
}

impl Default for UpdateTrack {
    fn default() -> Self {
        default_update_track()
    }
}

/// Desktop UI appearance preset persisted in `config.toml`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum UiThemePreset {
    /// Crisp high-contrast Obsidian Grid with solid monochrome Rune Icons.
    #[default]
    Obsidian,
    /// Obsidian Grid surfaces with diagonal Rune Icons linear gradients.
    ObsidianPrism,
}

impl UiThemePreset {
    pub const ALL: &'static [Self] = &[Self::Obsidian, Self::ObsidianPrism];

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Obsidian => "OBSIDIAN GRID",
            Self::ObsidianPrism => "OBSIDIAN PRISM",
        }
    }
}

/// Full persistent application configuration stored in `config.toml`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct AppConfig {
    /// Desktop UI appearance preset (`Obsidian` default, `ObsidianPrism` gradient icons).
    pub ui_theme: UiThemePreset,
    pub replay: ReplaySettings,
    pub target: CaptureTarget,
    /// Folder where saved MP4 replay clips are written.
    pub clips_dir: PathBuf,
    /// Global Windows long-clip save hotkey (e.g., `"Ctrl+Shift+F10"`).
    pub save_hotkey: String,
    /// Long-clip save duration in seconds (`15..=lookback_secs`, default `60`), independent of
    /// `replay.lookback_secs` so users can keep a large replay buffer (e.g. 10–20 min) while
    /// saving shorter long clips (e.g. 1–5 min).
    pub long_clip_secs: u16,
    /// Short-clip lookback duration in seconds (`10..=30`, default `15`).
    pub short_clip_secs: u16,
    /// Global Windows short-clip save hotkey (e.g., `"Ctrl+Shift+F9"`).
    pub short_clip_hotkey: String,
    /// Opt-in: clear and reset the replay GOP/audio buffer after manual saves (default `false` so
    /// pressing `SHORT` keeps earlier footage available for `LONG` and pending auto-clips stay safe).
    pub consume_buffer_on_manual_save: bool,
    /// Global Windows continuous recording start/stop toggle hotkey (e.g., `"Ctrl+Shift+F8"`).
    pub record_hotkey: String,
    /// Global Windows overlay toggle hotkey (e.g., `"Alt+X"`, `"Alt+Z"`, `"Ctrl+Shift+O"`).
    pub overlay_hotkey: String,
    /// Global Windows screenshot hotkey (e.g., `"Ctrl+Shift+F11"`).
    pub screenshot_hotkey: String,
    /// Global Windows bookmark timestamp hotkey (e.g., `"Ctrl+Shift+B"`).
    pub bookmark_hotkey: String,
    /// Exclude the floating overlay window from WGC screen capture (`WDA_EXCLUDEFROMCAPTURE`).
    pub exclude_overlay_from_capture: bool,
    /// Show floating screen pop-up notifications when hotkeys trigger or settings update.
    pub notifications_enabled: bool,
    /// Corner preset or custom dragged position for floating pop-up notifications.
    pub notification_position: NotificationPosition,
    /// Saved virtual-screen physical X coordinate when `notification_position == Custom`.
    pub notification_custom_x: Option<i32>,
    /// Saved virtual-screen physical Y coordinate when `notification_position == Custom`.
    pub notification_custom_y: Option<i32>,
    /// Enable verbose `debug` level logging to `%APPDATA%\Wisp\logs\wisp.log`.
    pub debug_logging: bool,
    /// Capture desktop system audio via WASAPI loopback.
    pub capture_desktop_audio: bool,
    /// System sound volume (`0..=100`, default `100`).
    pub system_volume_pct: u8,
    /// Optional explicit WASAPI playback device ID (`None` = Windows Default playback device).
    pub audio_output_device: Option<String>,
    /// Microphone activation mode (`Off`, `AlwaysOn`, or `PushToTalk`).
    pub mic_mode: MicInputMode,
    /// Push-to-Talk key or mouse side button (e.g., `"V"`, `"Mouse4"`, `"Mouse5"`, `"CapsLock"`).
    pub mic_ptt_key: String,
    /// Microphone volume (`0..=100`, default `100`).
    pub mic_volume_pct: u8,
    /// Microphone boost (`0..=100`, up to +18 dB, default `0`).
    pub mic_boost_pct: u8,
    /// Microphone channel mapping (`Mono` default centers 1-sided audio interface inputs in both ears).
    pub mic_channel_mode: MicChannelMode,
    /// Microphone noise suppression mode (`Off`, `NoiseGate`, or future `Krisp` SDK).
    pub mic_noise_suppression: NoiseSuppressionMode,
    /// Built-in pure-Rust microphone DSP effects rack (`P3-04`: HPF, Gate, 5-Band EQ, De-Esser,
    /// Broadcast Compressor, Clipguard-style lookahead limiter). Default off (`0%` CPU).
    pub mic_dsp: MicDspConfig,
    /// Sidechain Auto-Ducking (`P3-04`): dips desktop audio smoothly when the microphone speaks.
    pub auto_duck: AutoDuckConfig,
    /// Wave Link-style 6×5 horizontal routing matrix, 5 submixes & custom app grouping (`P3-05`).
    pub routing_matrix: RoutingMatrixConfig,
    /// Opt-in out-of-process sandboxed VST3 plugin rack (`P3-06`). Default off (`0%` CPU / `0` workers).
    pub vst3_rack: Vst3RackConfig,
    /// Opt-in `127.0.0.1` HTTP JSON + WebSocket control API for Stream Deck / Touch Portal / MIDI (`P3-06`).
    pub remote_control: RemoteControlConfig,
    /// Optional explicit WASAPI microphone device ID (`None` = Windows Default capture device).
    pub audio_mic_device: Option<String>,
    /// AAC audio bitrate in kbps (`96..=320`, default `192`).
    pub audio_bitrate_kbps: u32,
    /// Single mixed audio track vs separate System + Microphone tracks in saved MP4s.
    pub audio_track_mode: AudioTrackMode,
    /// Start Instant Replay buffering automatically when the app launches.
    pub auto_start_replay: bool,
    /// Start minimized to the system tray (zero UI GPU overhead).
    pub start_minimized: bool,
    /// Register in `HKCU\...\Run` to launch minimized automatically when signing into Windows.
    pub launch_on_startup: bool,
    /// Automatically delete oldest non-favourite clips exceeding size or age limits.
    pub retention_enabled: bool,
    /// Maximum clips folder size in GiB before oldest non-favourite clips are removed (`0` = unlimited).
    pub retention_max_gb: u32,
    /// Maximum clip age in days before non-favourite clips are removed (`0` = unlimited).
    pub retention_max_days: u32,
    /// Optional custom directory containing Valorant `.vrf` replay files (Phase 2 COPE analyzer).
    /// When `None`, Wisp auto-discovers `%LOCALAPPDATA%\VALORANT\Saved\Demos`.
    pub valorant_demos_dir: Option<PathBuf>,
    /// Optional saved local Riot PUUID (RFC-4122 UUID, stored locally in `config.toml` ONLY —
    /// never uploaded or exported) that links Trends, Match Breakdown, Aim Trace, Tactical Map,
    /// Replay auto-focus, Clip Sync, and the Live Replay Overlay strictly to this player's agent.
    /// When `None`, Wisp falls back to passively reading Valorant's read-only `ShooterGame.log`.
    pub valorant_puuid: Option<String>,
    /// Global Windows hotkey to toggle the click-through Valorant Replay COPE Overlay (`"Alt+C"`).
    pub cope_overlay_hotkey: String,
    /// Optional global Windows hotkey to toggle microphone mute live (empty = disabled, e.g. `"Ctrl+Shift+M"`).
    pub mic_mute_hotkey: String,
    /// Optional global Windows hotkey to cycle audio routing profiles (`Gaming -> Streaming -> Clean VOD -> Meeting`; empty = disabled).
    pub audio_profile_hotkey: String,
    /// When `true`, the Live COPE Overlay starts in click-through (`WS_EX_TRANSPARENT`) lock mode.
    pub cope_overlay_click_through: bool,
    /// Normal crosshair Aim Trail fade duration in milliseconds (`150..=5000`, default `450`).
    pub aim_trail_duration_ms: u32,
    /// Kill-window Aim Trail persistence in milliseconds before & after kills (`0..=5000`, default `0` = off; e.g. `3000` keeps the trail visible for 3s before and 3s after every kill).
    pub aim_trail_kill_hold_ms: u32,
    /// Zero-injection Valorant live-match auto-clipping settings & per-event toggles (Slice 03).
    pub valorant_auto_clip: ValorantAutoClipConfig,
    /// Optional custom directory containing Counter-Strike 2 `.dem` replay files (Phase 2 COPE).
    /// When `None`, Wisp auto-discovers `<cs2>/game/csgo/replays` and `<cs2>/game/csgo`.
    pub cs2_demos_dir: Option<PathBuf>,
    /// Official Valve Counter-Strike 2 Game State Integration (GSI) auto-clipping settings (Slice 04).
    pub cs2_auto_clip: Cs2AutoClipConfig,
    /// Optional staging/local override for the Wisp browser auth UI (`https://app.wispreplay.com`).
    /// Auth tokens are NEVER stored in `config.toml`.
    pub auth_app_url: Option<String>,
    /// Optional staging/local override for the Wisp JSON API (`https://api.wispreplay.com/v1`).
    /// Auth tokens are NEVER stored in `config.toml`.
    pub auth_api_url: Option<String>,
    /// Target file-size ceiling in MB for 1-click "Copy for Discord" (`5..=500`, default `10`).
    pub discord_share_max_mb: u32,
    /// When `true`, under-cap HEVC/AV1 SDR clips are copied directly without re-encoding to H.264.
    /// Defaults to `false` so every Discord clip plays inline across all Discord desktop/web/mobile clients.
    pub discord_keep_original_codec: bool,
    /// Active update channel (`stable` or `nightly`).
    #[serde(default = "default_update_track")]
    pub update_track: UpdateTrack,
    /// When `true` (default), check GitHub Releases automatically on startup and every 6 hours.
    /// When `false`, update checks run only when clicked manually in Settings -> App.
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    /// Tiered first-party desktop telemetry level (`off`, `minimal` [default], or `full`).
    /// Overridden by `DO_NOT_TRACK=1`, `WISP_TELEMETRY_ENABLED=false`, or `WISP_TELEMETRY`.
    #[serde(default)]
    pub telemetry_level: crate::TelemetryLevel,
}

fn default_auto_check_updates() -> bool {
    true
}

/// Official Valve Counter-Strike 2 Game State Integration (GSI) auto-clipping configuration (Slice 04).
///
/// Strictly VAC-safe: communicates solely through Valve's official `gamestate_integration_wisp.cfg`
/// localhost HTTP JSON webhook on `127.0.0.1` (zero DLL injection, zero process memory access).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct Cs2AutoClipConfig {
    /// Master enable toggle (default `false` opt-in; zero listener / zero overhead when off).
    pub enabled: bool,
    /// Localhost TCP port bound strictly on `127.0.0.1` (`1024..=65535`, default `47392`).
    pub port: u16,
    /// Random hex secret written into `gamestate_integration_wisp.cfg` so local processes cannot spoof events.
    /// Automatically generated via Windows CSPRNG when empty on first enable.
    pub auth_token: String,
    /// Optional custom CS2 install folder override (directory containing `game/csgo/cfg`).
    /// When `None`, Wisp auto-discovers CS2 via Steam Registry + `libraryfolders.vdf`.
    pub custom_cs2_dir: Option<PathBuf>,
    /// Seconds of gameplay included before the triggering event (`4..=60`, default `15`).
    pub pre_sec: u16,
    /// Seconds captured after the last event before flushing (`2..=20`, default `7`).
    pub post_sec: u16,
    /// Maximum extra span (`10..=90`, default `25`) when merging chained kills into one clip.
    pub merge_window_sec: u16,
    /// Allow auto-clipping life-streaks inside Deathmatch mode (default `false` to prevent spam).
    pub clip_deathmatch: bool,
    /// Auto-clip individual solo kills (1K).
    pub kill: bool,
    /// Auto-clip 2K multi-kills in a round.
    pub double_kill: bool,
    /// Auto-clip 3K multi-kills in a round.
    pub triple_kill: bool,
    /// Auto-clip 4K multi-kills in a round.
    pub quadra_kill: bool,
    /// Auto-clip 5K+ Ace rounds.
    pub ace: bool,
    /// Auto-clip any Headshot kill (`round_killhs` delta, even when solo `kill` is off).
    pub headshot: bool,
    /// Auto-clip Knife / Melee kills.
    pub knife_kill: bool,
    /// Auto-clip Zeus x27 (`weapon_taser`) kills.
    pub zeus_kill: bool,
    /// Auto-clip Grenade / Molotov / Incendiary kills.
    pub utility_kill: bool,
    /// Auto-clip rounds where you earn Round MVP (`match_stats.mvps` delta).
    pub mvp: bool,
    /// Auto-clip your own deaths (useful for VOD reviewing mistakes).
    pub death: bool,
}

impl Default for Cs2AutoClipConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_CS2_GSI_PORT,
            auth_token: String::new(),
            custom_cs2_dir: None,
            pre_sec: 15,
            post_sec: 7,
            merge_window_sec: 25,
            clip_deathmatch: false,
            kill: false,
            double_kill: true,
            triple_kill: true,
            quadra_kill: true,
            ace: true,
            headshot: false,
            knife_kill: true,
            zeus_kill: true,
            utility_kill: true,
            mvp: false,
            death: false,
        }
    }
}

impl Cs2AutoClipConfig {
    /// True if at least one CS2 GSI event trigger toggle is enabled.
    #[must_use]
    pub const fn any_event_enabled(&self) -> bool {
        self.kill
            || self.double_kill
            || self.triple_kill
            || self.quadra_kill
            || self.ace
            || self.headshot
            || self.knife_kill
            || self.zeus_kill
            || self.utility_kill
            || self.mvp
            || self.death
    }

    pub fn validate(&self) -> Result<(), SettingsError> {
        check_range_u32(
            "cs2_auto_clip.port",
            self.port,
            u32::from(MIN_CS2_GSI_PORT),
            u32::from(u16::MAX),
        )?;
        check_range_u32("cs2_auto_clip.pre_sec", self.pre_sec, 4, 60)?;
        check_range_u32("cs2_auto_clip.post_sec", self.post_sec, 2, 20)?;
        check_range_u32(
            "cs2_auto_clip.merge_window_sec",
            self.merge_window_sec,
            10,
            90,
        )?;
        Ok(())
    }
}

/// Passive, zero-injection Valorant live-match auto-clipping configuration (Slice 03).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ValorantAutoClipConfig {
    /// Master enable toggle (default `false` opt-in; zero overhead when off).
    pub enabled: bool,
    /// Seconds of gameplay included before the triggering event (`4..=60`, default `15`).
    pub pre_sec: u16,
    /// Seconds captured after the last event before flushing (`2..=20`, default `7`).
    pub post_sec: u16,
    /// Maximum trailing window (`4..=90`, default `12`) to merge chained kills into one clip.
    pub merge_window_sec: u16,
    /// Auto-clip individual solo kills.
    pub kill: bool,
    /// Auto-clip 2K multi-kills.
    pub double_kill: bool,
    /// Auto-clip 3K multi-kills.
    pub triple_kill: bool,
    /// Auto-clip 4K multi-kills.
    pub quadra_kill: bool,
    /// Auto-clip 5K Ace rounds.
    pub ace: bool,
    /// Auto-clip your own deaths (useful for VOD reviewing mistakes).
    pub death: bool,
    /// Auto-clip assists (matched via your `ShooterGame.log` agent portrait in teammate kills).
    pub assist: bool,
    /// Auto-clip Melee / Knife kills.
    pub knife_kill: bool,
    /// Auto-clip Utility / Ability kills.
    pub utility_kill: bool,
}

impl Default for ValorantAutoClipConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            pre_sec: 15,
            post_sec: 7,
            merge_window_sec: 12,
            kill: true,
            double_kill: true,
            triple_kill: true,
            quadra_kill: true,
            ace: true,
            death: false,
            assist: false,
            knife_kill: true,
            utility_kill: true,
        }
    }
}

impl ValorantAutoClipConfig {
    /// True if at least one event trigger toggle is enabled.
    #[must_use]
    pub const fn any_event_enabled(&self) -> bool {
        self.kill
            || self.double_kill
            || self.triple_kill
            || self.quadra_kill
            || self.ace
            || self.death
            || self.assist
            || self.knife_kill
            || self.utility_kill
    }

    pub fn validate(&self) -> Result<(), SettingsError> {
        check_range_u32("valorant_auto_clip.pre_sec", self.pre_sec, 4, 60)?;
        check_range_u32("valorant_auto_clip.post_sec", self.post_sec, 2, 20)?;
        check_range_u32(
            "valorant_auto_clip.merge_window_sec",
            self.merge_window_sec,
            4,
            90,
        )?;
        Ok(())
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            ui_theme: UiThemePreset::default(),
            replay: ReplaySettings::default(),
            target: CaptureTarget::PrimaryMonitor,
            clips_dir: PathBuf::from("clips"),
            save_hotkey: "Ctrl+Shift+F10".to_string(),
            long_clip_secs: DEFAULT_LONG_CLIP_SECS,
            short_clip_secs: DEFAULT_SHORT_CLIP_SECS,
            short_clip_hotkey: "Ctrl+Shift+F9".to_string(),
            consume_buffer_on_manual_save: false,
            record_hotkey: "Ctrl+Shift+F8".to_string(),
            overlay_hotkey: "Alt+X".to_string(),
            screenshot_hotkey: "Ctrl+Shift+F11".to_string(),
            bookmark_hotkey: "Ctrl+Shift+B".to_string(),
            exclude_overlay_from_capture: false,
            notifications_enabled: true,
            notification_position: NotificationPosition::TopRight,
            notification_custom_x: None,
            notification_custom_y: None,
            debug_logging: false,
            capture_desktop_audio: true,
            system_volume_pct: 100,
            audio_output_device: None,
            mic_mode: MicInputMode::Off,
            mic_ptt_key: "V".to_string(),
            mic_volume_pct: 100,
            mic_boost_pct: 0,
            mic_channel_mode: MicChannelMode::Mono,
            mic_noise_suppression: NoiseSuppressionMode::Off,
            mic_dsp: MicDspConfig::default(),
            auto_duck: AutoDuckConfig::default(),
            routing_matrix: RoutingMatrixConfig::default(),
            vst3_rack: Vst3RackConfig::default(),
            remote_control: RemoteControlConfig::default(),
            audio_mic_device: None,
            audio_bitrate_kbps: 192,
            audio_track_mode: AudioTrackMode::SingleTrack,
            auto_start_replay: true,
            start_minimized: false,
            launch_on_startup: false,
            retention_enabled: false,
            retention_max_gb: 50,
            retention_max_days: 30,
            valorant_demos_dir: None,
            valorant_puuid: None,
            cope_overlay_hotkey: "Alt+C".to_string(),
            mic_mute_hotkey: String::new(),
            audio_profile_hotkey: String::new(),
            cope_overlay_click_through: false,
            aim_trail_duration_ms: 450,
            aim_trail_kill_hold_ms: 0,
            valorant_auto_clip: ValorantAutoClipConfig::default(),
            cs2_demos_dir: None,
            cs2_auto_clip: Cs2AutoClipConfig::default(),
            auth_app_url: None,
            auth_api_url: None,
            discord_share_max_mb: DEFAULT_DISCORD_SHARE_MAX_MB,
            discord_keep_original_codec: false,
            update_track: default_update_track(),
            auto_check_updates: true,
            telemetry_level: crate::TelemetryLevel::Minimal,
        }
    }
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), SettingsError> {
        self.replay.validate()?;
        self.target.validate()?;
        self.mic_dsp.validate()?;
        self.auto_duck.validate()?;
        self.routing_matrix.validate()?;
        self.vst3_rack.validate()?;
        self.remote_control.validate()?;
        self.valorant_auto_clip.validate()?;
        self.cs2_auto_clip.validate()?;
        check_range_u32("audio_bitrate_kbps", self.audio_bitrate_kbps, 96, 320)?;
        check_range_u32("system_volume_pct", self.system_volume_pct, 0, 100)?;
        check_range_u32("mic_volume_pct", self.mic_volume_pct, 0, 100)?;
        check_range_u32("mic_boost_pct", self.mic_boost_pct, 0, 100)?;
        check_range_u32(
            "long_clip_secs",
            self.long_clip_secs,
            u32::from(MIN_LONG_CLIP_SECS),
            u32::from(MAX_LONG_CLIP_SECS),
        )?;
        check_range_u32(
            "long_clip_secs",
            self.long_clip_secs,
            u32::from(MIN_LONG_CLIP_SECS),
            u32::from(self.replay.lookback_secs),
        )?;
        check_range_u32(
            "short_clip_secs",
            self.short_clip_secs,
            u32::from(MIN_SHORT_CLIP_SECS),
            u32::from(MAX_SHORT_CLIP_SECS),
        )?;
        check_range_u32("retention_max_gb", self.retention_max_gb, 0, 10_000)?;
        check_range_u32("retention_max_days", self.retention_max_days, 0, 3_650)?;
        check_range_u32(
            "aim_trail_duration_ms",
            self.aim_trail_duration_ms,
            150,
            5_000,
        )?;
        check_range_u32(
            "aim_trail_kill_hold_ms",
            self.aim_trail_kill_hold_ms,
            0,
            5_000,
        )?;
        check_range_u32(
            "discord_share_max_mb",
            self.discord_share_max_mb,
            MIN_DISCORD_SHARE_MAX_MB,
            MAX_DISCORD_SHARE_MAX_MB,
        )?;
        for hotkey in [
            &self.save_hotkey,
            &self.short_clip_hotkey,
            &self.record_hotkey,
            &self.overlay_hotkey,
            &self.screenshot_hotkey,
            &self.bookmark_hotkey,
            &self.cope_overlay_hotkey,
            &self.mic_mute_hotkey,
            &self.audio_profile_hotkey,
        ] {
            if !hotkey.trim().is_empty() {
                parse_hotkey_spec(hotkey)?;
            }
        }
        if self.mic_mode == MicInputMode::PushToTalk
            && parse_ptt_key_vk(&self.mic_ptt_key).is_none()
        {
            return Err(SettingsError::InvalidPttKey(self.mic_ptt_key.clone()));
        }
        Ok(())
    }

    /// Effective long-clip duration clamped safely to `[MIN_LONG_CLIP_SECS, replay.lookback_secs]`.
    #[must_use]
    pub fn effective_long_clip_secs(&self) -> u16 {
        let max_buf = self
            .replay
            .lookback_secs
            .clamp(MIN_LONG_CLIP_SECS, MAX_LONG_CLIP_SECS);
        self.long_clip_secs.clamp(MIN_LONG_CLIP_SECS, max_buf)
    }

    /// Clamp `long_clip_secs` so it never exceeds `replay.lookback_secs` or falls below
    /// `MIN_LONG_CLIP_SECS`.
    pub fn clamp_long_clip_to_buffer(&mut self) {
        self.long_clip_secs = self.effective_long_clip_secs();
    }

    /// Extract live atomic audio mix parameters from this configuration.
    #[must_use]
    pub fn audio_mix_params(&self) -> AudioMixParams {
        AudioMixParams {
            system_enabled: self.capture_desktop_audio,
            system_volume_pct: self.system_volume_pct.min(100),
            mic_mode: self.mic_mode,
            mic_ptt_vk: parse_ptt_key_vk(&self.mic_ptt_key).unwrap_or(u32::from(b'V')),
            mic_volume_pct: self.mic_volume_pct.min(100),
            mic_boost_pct: self.mic_boost_pct.min(100),
            mic_channel_mode: self.mic_channel_mode,
            mic_noise_suppression: self.mic_noise_suppression,
            mic_dsp: self.mic_dsp,
            auto_duck: self.auto_duck,
            routing_matrix: self.routing_matrix.to_live(),
            mic_monitor: false,
        }
    }

    /// True if either desktop system sounds or microphone capture is enabled.
    #[must_use]
    pub fn any_audio_enabled(&self) -> bool {
        self.capture_desktop_audio || self.mic_mode.is_enabled()
    }

    /// Return the normalized lowercase saved Riot PUUID if configured and well-formed.
    #[must_use]
    pub fn normalized_valorant_puuid(&self) -> Option<String> {
        self.valorant_puuid
            .as_deref()
            .and_then(normalize_valorant_puuid)
    }
}

/// Validate and normalize a Riot PUUID (`8-4-4-4-12` lowercase UUID, 36 ASCII characters).
///
/// Accepts surrounding whitespace and uppercase hex digits; returns `None` if malformed.
#[must_use]
pub fn normalize_valorant_puuid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    Some(trimmed.to_ascii_lowercase())
}

/// Compact human-readable preview of a saved Riot PUUID (`a504de2a…dca02`) for narrow UI strips.
#[must_use]
pub fn short_puuid_label(puuid: &str) -> String {
    let t = puuid.trim();
    if t.len() <= 14 {
        t.to_string()
    } else {
        format!("{}…{}", &t[..8], &t[t.len() - 5..])
    }
}

/// Parsed Win32 modifier mask + virtual key code for `RegisterHotKey`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HotkeySpec {
    pub alt: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub win: bool,
    /// Win32 Virtual-Key code (e.g., `0x79` for `VK_F10`).
    pub vk: u32,
}

/// Parse a human-readable hotkey string such as `"Ctrl+Shift+F10"` or `"Alt+F9"`.
pub fn parse_hotkey_spec(raw: &str) -> Result<HotkeySpec, SettingsError> {
    let mut spec = HotkeySpec {
        alt: false,
        ctrl: false,
        shift: false,
        win: false,
        vk: 0,
    };
    let mut has_key = false;
    for part in raw.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "alt" => spec.alt = true,
            "ctrl" | "control" => spec.ctrl = true,
            "shift" => spec.shift = true,
            "win" | "super" => spec.win = true,
            key => {
                if has_key {
                    return Err(SettingsError::InvalidHotkey(raw.to_string()));
                }
                spec.vk =
                    parse_vk(key).ok_or_else(|| SettingsError::InvalidHotkey(raw.to_string()))?;
                has_key = true;
            }
        }
    }
    if !has_key {
        return Err(SettingsError::InvalidHotkey(raw.to_string()));
    }
    Ok(spec)
}

/// Parse a Push-to-Talk key or mouse side button into a Win32 Virtual-Key code for `GetAsyncKeyState`.
#[must_use]
pub fn parse_ptt_key_vk(raw: &str) -> Option<u32> {
    let key = raw.trim().to_ascii_lowercase();
    match key.as_str() {
        "mouse4" | "xbutton1" | "mb4" => Some(0x05),
        "mouse5" | "xbutton2" | "mb5" => Some(0x06),
        "middlemouse" | "mbutton" | "mouse3" => Some(0x04),
        "capslock" | "caps" => Some(0x14),
        "lalt" | "alt" => Some(0xA4),
        "ralt" => Some(0xA5),
        "lctrl" | "ctrl" => Some(0xA2),
        "rctrl" => Some(0xA3),
        "lshift" | "shift" => Some(0xA0),
        "rshift" => Some(0xA1),
        "space" => Some(0x20),
        other => parse_vk(other),
    }
}

fn parse_vk(key: &str) -> Option<u32> {
    if let Some(num) = key.strip_prefix('f')
        && let Ok(n) = num.parse::<u32>()
        && (1..=24).contains(&n)
    {
        return Some(0x6F + n); // VK_F1 = 0x70
    }
    if key.len() == 1 {
        let ch = key.as_bytes()[0].to_ascii_uppercase();
        if ch.is_ascii_alphanumeric() {
            return Some(u32::from(ch));
        }
    }
    match key {
        "tab" => Some(0x09),
        "tilde" | "`" | "grave" => Some(0xC0),
        "printscreen" | "prtsc" | "snapshot" => Some(0x2C),
        "insert" | "ins" => Some(0x2D),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "pause" => Some(0x13),
        "scrolllock" => Some(0x91),
        _ => None,
    }
}

fn check_range_u32(
    field: &'static str,
    actual: impl Into<u32>,
    min: u32,
    max: u32,
) -> Result<(), SettingsError> {
    let actual = actual.into();
    if (min..=max).contains(&actual) {
        Ok(())
    } else {
        Err(SettingsError::OutOfRange {
            field,
            min,
            max,
            actual,
        })
    }
}

fn check_range_i32(
    field: &'static str,
    actual: impl Into<i32>,
    min: i32,
    max: i32,
) -> Result<(), SettingsError> {
    let actual = actual.into();
    if (min..=max).contains(&actual) {
        Ok(())
    } else {
        Err(SettingsError::OutOfRangeSigned {
            field,
            min,
            max,
            actual,
        })
    }
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum SettingsError {
    #[error(
        "invalid capture target `{0}` (expected `primary`, `monitor:<idx>`, or `window:<substr>`)"
    )]
    InvalidTarget(String),
    #[error("invalid hotkey `{0}` (examples: `Ctrl+Shift+F10`, `Alt+F9`, `F9`)")]
    InvalidHotkey(String),
    #[error("invalid push-to-talk key `{0}` (examples: `V`, `T`, `Mouse4`, `Mouse5`, `CapsLock`)")]
    InvalidPttKey(String),
    #[error("setting `{field}`={actual} is outside allowed range {min}..={max}")]
    OutOfRange {
        field: &'static str,
        min: u32,
        max: u32,
        actual: u32,
    },
    #[error("setting `{field}`={actual} is outside allowed range {min}..={max}")]
    OutOfRangeSigned {
        field: &'static str,
        min: i32,
        max: i32,
        actual: i32,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_are_valid_and_60s() {
        let settings = ReplaySettings::default();
        assert_eq!(settings.lookback_secs, 60);
        assert_eq!(settings.fps, 60);
        assert_eq!(settings.bitrate_mbps, 32);
        assert_eq!(settings.validate(), Ok(()));
        assert!((settings.estimated_ring_payload_mb() - 240.0).abs() < f64::EPSILON);
    }

    #[test]
    fn recommended_bitrate_scales_with_resolution_fps_and_codec() {
        assert_eq!(
            recommended_bitrate_mbps(1280, 720, 60, VideoCodec::H264),
            12
        );
        assert_eq!(
            recommended_bitrate_mbps(1920, 1080, 60, VideoCodec::H264),
            24
        );
        assert_eq!(
            recommended_bitrate_mbps(1920, 1080, 160, VideoCodec::H264),
            48
        );
        assert_eq!(
            recommended_bitrate_mbps(2560, 1440, 60, VideoCodec::H264),
            40
        );
        assert_eq!(
            recommended_bitrate_mbps(2560, 1440, 160, VideoCodec::H264),
            80
        );
        assert!(
            recommended_bitrate_mbps(1920, 1080, 160, VideoCodec::Hevc)
                < recommended_bitrate_mbps(1920, 1080, 160, VideoCodec::H264)
        );
        assert!(
            recommended_bitrate_mbps(1920, 1080, 160, VideoCodec::Av1)
                < recommended_bitrate_mbps(1920, 1080, 160, VideoCodec::Hevc)
        );
    }

    #[test]
    fn lookback_range_supports_15s_to_1200s() {
        for secs in [15_u16, 30, 60, 120, 300, 600, 900, 1200] {
            let settings = ReplaySettings {
                lookback_secs: secs,
                ..ReplaySettings::default()
            };
            assert_eq!(settings.validate(), Ok(()));
        }
        for bad in [10_u16, 14, 1201, 1800] {
            let settings = ReplaySettings {
                lookback_secs: bad,
                ..ReplaySettings::default()
            };
            assert!(matches!(
                settings.validate(),
                Err(SettingsError::OutOfRange {
                    field: "lookback_secs",
                    ..
                })
            ));
        }
        assert_eq!(
            ReplaySettings {
                buffer_max_ram_mb: 8192,
                ..ReplaySettings::default()
            }
            .validate(),
            Ok(())
        );
        assert!(
            ReplaySettings {
                buffer_max_ram_mb: 32,
                ..ReplaySettings::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn quality_and_bitrate_bounds_enforced() {
        let bad_quality = ReplaySettings {
            rate_control: RateControlMode::QualityVbr { quality: 0 },
            ..ReplaySettings::default()
        };
        assert!(bad_quality.validate().is_err());

        let bad_bitrate = ReplaySettings {
            bitrate_mbps: 0,
            ..ReplaySettings::default()
        };
        assert!(bad_bitrate.validate().is_err());
    }

    #[test]
    fn capture_target_parsing() {
        assert_eq!(
            CaptureTarget::parse("primary"),
            Ok(CaptureTarget::PrimaryMonitor)
        );
        assert_eq!(
            CaptureTarget::parse("monitor:1"),
            Ok(CaptureTarget::MonitorIndex(1))
        );
        assert_eq!(
            CaptureTarget::parse("window:Valorant"),
            Ok(CaptureTarget::WindowTitleContains("Valorant".into()))
        );
        assert_eq!(
            CaptureTarget::parse("app:chrome.exe"),
            Ok(CaptureTarget::WindowApp {
                exe_name: "chrome.exe".into(),
                title_hint: String::new(),
            })
        );
        assert!(CaptureTarget::parse("window:   ").is_err());
        assert!(CaptureTarget::parse("app:   ").is_err());
        assert!(CaptureTarget::parse("monitor:abc").is_err());

        let app_target = CaptureTarget::WindowApp {
            exe_name: "VALORANT-Win64-Shipping.exe".into(),
            title_hint: "VALORANT".into(),
        };
        assert!(app_target.is_window());
        assert!(app_target.validate().is_ok());
        assert_eq!(app_target.display_label(), "VALORANT");
        assert_eq!(
            app_target.window_exe_name(),
            Some("VALORANT-Win64-Shipping.exe")
        );

        let long_title_target = CaptureTarget::WindowApp {
            exe_name: "chrome.exe".into(),
            title_hint: "A Very Long Browser Tab Title That Changes Frequently Across Sessions"
                .into(),
        };
        assert_eq!(long_title_target.display_label(), "chrome.exe");

        assert!(
            CaptureTarget::WindowApp {
                exe_name: "  ".into(),
                title_hint: String::new(),
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn hotkey_and_ptt_key_parsing() {
        let h = parse_hotkey_spec("Alt+F10").expect("valid hotkey");
        assert!(h.alt && !h.ctrl && !h.shift && !h.win);
        assert_eq!(h.vk, 0x79);

        let h2 = parse_hotkey_spec("Ctrl+Shift+S").expect("valid hotkey");
        assert!(h2.ctrl && h2.shift && !h2.alt);
        assert_eq!(h2.vk, u32::from(b'S'));

        assert_eq!(parse_ptt_key_vk("V"), Some(u32::from(b'V')));
        assert_eq!(parse_ptt_key_vk("Mouse4"), Some(0x05));
        assert_eq!(parse_ptt_key_vk("Mouse5"), Some(0x06));
        assert_eq!(parse_ptt_key_vk("CapsLock"), Some(0x14));
        assert_eq!(parse_ptt_key_vk("NotAKey"), None);

        assert!(parse_hotkey_spec("Alt+").is_err());
        assert!(parse_hotkey_spec("Alt+F99").is_err());

        let ov = parse_hotkey_spec(&AppConfig::default().overlay_hotkey)
            .expect("default overlay hotkey should be valid");
        assert!(ov.alt && ov.vk == u32::from(b'X'));
        assert!(parse_hotkey_spec("Alt+Z").is_ok());
        assert!(parse_hotkey_spec("Ctrl+Shift+O").is_ok());
        assert!(parse_hotkey_spec("Alt+`").is_ok());
        assert!(parse_hotkey_spec("PrintScreen").is_ok());
        assert!(parse_hotkey_spec(&AppConfig::default().short_clip_hotkey).is_ok());
        assert!(parse_hotkey_spec(&AppConfig::default().record_hotkey).is_ok());
        assert!(parse_hotkey_spec(&AppConfig::default().screenshot_hotkey).is_ok());
        assert!(parse_hotkey_spec(&AppConfig::default().bookmark_hotkey).is_ok());
        assert!(parse_hotkey_spec(&AppConfig::default().cope_overlay_hotkey).is_ok());
        let mut hk_cfg = AppConfig::default();
        assert!(hk_cfg.mic_mute_hotkey.is_empty());
        assert!(hk_cfg.audio_profile_hotkey.is_empty());
        assert!(hk_cfg.validate().is_ok());
        hk_cfg.mic_mute_hotkey = "Ctrl+Shift+M".into();
        hk_cfg.audio_profile_hotkey = "Alt+P".into();
        assert!(hk_cfg.validate().is_ok());
        hk_cfg.mic_mute_hotkey = "Alt+F99".into();
        assert!(hk_cfg.validate().is_err());

        // Every keybind can be disabled (empty string) and still validate cleanly.
        let mut disabled_cfg = AppConfig::default();
        disabled_cfg.save_hotkey.clear();
        disabled_cfg.short_clip_hotkey.clear();
        disabled_cfg.record_hotkey.clear();
        disabled_cfg.overlay_hotkey.clear();
        disabled_cfg.screenshot_hotkey.clear();
        disabled_cfg.bookmark_hotkey.clear();
        disabled_cfg.cope_overlay_hotkey.clear();
        disabled_cfg.mic_mute_hotkey.clear();
        disabled_cfg.audio_profile_hotkey.clear();
        assert_eq!(disabled_cfg.validate(), Ok(()));

        let encoded = toml::to_string_pretty(&disabled_cfg).expect("serialize disabled keybinds");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize disabled keybinds");
        assert!(decoded.save_hotkey.is_empty());
        assert!(decoded.overlay_hotkey.is_empty());
        assert_eq!(decoded.validate(), Ok(()));

        // Whitespace-only is also treated as disabled, while malformed non-empty strings fail.
        disabled_cfg.overlay_hotkey = "   ".into();
        assert_eq!(disabled_cfg.validate(), Ok(()));
        disabled_cfg.overlay_hotkey = "Ctrl+".into();
        assert!(disabled_cfg.validate().is_err());
    }

    #[test]
    fn mic_boost_and_volume_gain_scaling() {
        let mut p = AppConfig::default().audio_mix_params();
        assert_eq!(p.mic_channel_mode, MicChannelMode::Mono);
        assert!((p.system_gain() - 1.0).abs() < 0.001);
        assert!((p.mic_gain() - 1.0).abs() < 0.001);
        p.mic_boost_pct = 100;
        assert!(p.mic_gain() > 7.5 && p.mic_gain() < 8.5); // +18 dB ≈ 7.94x
        p.mic_volume_pct = 0;
        assert_eq!(p.mic_gain(), 0.0);
    }

    #[test]
    fn mic_channel_mode_defaults_to_mono_and_roundtrips_json() {
        let parsed: AppConfig = serde_json::from_str("{}").expect("empty config uses defaults");
        assert_eq!(parsed.mic_channel_mode, MicChannelMode::Mono);
        assert_eq!(
            parsed.audio_mix_params().mic_channel_mode,
            MicChannelMode::Mono
        );

        for mode in [
            MicChannelMode::Mono,
            MicChannelMode::Left,
            MicChannelMode::Right,
            MicChannelMode::Stereo,
        ] {
            let cfg = AppConfig {
                mic_channel_mode: mode,
                ..AppConfig::default()
            };
            let json = serde_json::to_string(&cfg).expect("serialize");
            let back: AppConfig = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(back.mic_channel_mode, mode);
            assert_eq!(back.audio_mix_params().mic_channel_mode, mode);
        }
    }

    #[test]
    fn output_resolution_preserves_aspect_ratio_and_never_upscales() {
        // 16:9 1440p display -> downscales cleanly, NEVER upscales 4K above native 1440p
        assert_eq!(
            OutputResolution::Native.resolve_dimensions_for_codec(2560, 1440, VideoCodec::H264),
            (2560, 1440)
        );
        assert_eq!(
            OutputResolution::P720.resolve_dimensions_for_codec(2560, 1440, VideoCodec::H264),
            (1280, 720)
        );
        assert_eq!(
            OutputResolution::P1080.resolve_dimensions_for_codec(2560, 1440, VideoCodec::H264),
            (1920, 1080)
        );
        assert_eq!(
            OutputResolution::P1440.resolve_dimensions_for_codec(2560, 1440, VideoCodec::H264),
            (2560, 1440)
        );
        assert_eq!(
            OutputResolution::P2160.resolve_dimensions_for_codec(2560, 1440, VideoCodec::H264),
            (2560, 1440)
        );

        // 4K display -> all downscale tiers work including 4K native
        assert_eq!(
            OutputResolution::P2160.resolve_dimensions_for_codec(3840, 2160, VideoCodec::H264),
            (3840, 2160)
        );
        assert_eq!(
            OutputResolution::P1440.resolve_dimensions_for_codec(3840, 2160, VideoCodec::H264),
            (2560, 1440)
        );
        assert_eq!(
            OutputResolution::P1080.resolve_dimensions_for_codec(3840, 2160, VideoCodec::H264),
            (1920, 1080)
        );

        // 21:9 ultrawide 3440x1440 -> preserves aspect & never upscales
        assert_eq!(
            OutputResolution::P1080.resolve_dimensions_for_codec(3440, 1440, VideoCodec::H264),
            (2580, 1080)
        );
        assert_eq!(
            OutputResolution::P720.resolve_dimensions_for_codec(3440, 1440, VideoCodec::H264),
            (1720, 720)
        );
        assert_eq!(
            OutputResolution::P2160.resolve_dimensions_for_codec(3440, 1440, VideoCodec::H264),
            (3440, 1440)
        );

        // Super-ultrawide 5120x1440 clamps to 4096 for H.264, keeps full width for HEVC/AV1
        assert_eq!(
            OutputResolution::Native.resolve_dimensions_for_codec(5120, 1440, VideoCodec::H264),
            (4096, 1152)
        );
        assert_eq!(
            OutputResolution::Native.resolve_dimensions_for_codec(5120, 1440, VideoCodec::Hevc),
            (5120, 1440)
        );

        // 16:10 laptop display 2560x1600
        assert_eq!(
            OutputResolution::P1080.resolve_dimensions_for_codec(2560, 1600, VideoCodec::H264),
            (1728, 1080)
        );

        // Portrait monitor 1080x1920
        assert_eq!(
            OutputResolution::P720.resolve_dimensions_for_codec(1080, 1920, VideoCodec::H264),
            (720, 1280)
        );

        // Quality presets & Smart Bitrate peak headroom
        let mut s = ReplaySettings::default();
        assert_eq!(s.detect_preset(), QualityPreset::High);
        assert_eq!(s.effective_peak_bitrate_bps(), 54_400_000); // 32M * 1.7x
        s.apply_preset(QualityPreset::Low);
        assert_eq!(s.detect_preset(), QualityPreset::Low);
        assert_eq!(
            (s.resolution, s.fps, s.bitrate_mbps),
            (OutputResolution::P720, 30, 8)
        );
        s.apply_preset(QualityPreset::Standard);
        assert_eq!(s.detect_preset(), QualityPreset::Standard);
        assert_eq!(
            (s.resolution, s.fps, s.bitrate_mbps),
            (OutputResolution::P1080, 60, 20)
        );
        s.apply_preset(QualityPreset::Ultra);
        assert_eq!(s.detect_preset(), QualityPreset::Ultra);
        assert_eq!(
            (s.resolution, s.fps, s.bitrate_mbps),
            (OutputResolution::Native, 60, 60)
        );
        s.fps = 160;
        assert_eq!(s.detect_preset(), QualityPreset::Custom);
        assert_eq!(s.validate(), Ok(()));
    }

    #[test]
    fn cs2_auto_clip_config_defaults_validation_and_toml_roundtrip() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.cs2_auto_clip.enabled);
        assert_eq!(cfg.cs2_auto_clip.port, DEFAULT_CS2_GSI_PORT);
        assert!(cfg.cs2_auto_clip.any_event_enabled());
        assert_eq!(cfg.validate(), Ok(()));

        cfg.cs2_auto_clip.enabled = true;
        cfg.cs2_auto_clip.port = 48123;
        cfg.cs2_auto_clip.auth_token = "deadbeef01234567".into();
        cfg.cs2_auto_clip.headshot = true;
        cfg.cs2_auto_clip.mvp = true;
        cfg.cs2_auto_clip.clip_deathmatch = true;
        assert_eq!(cfg.validate(), Ok(()));

        let encoded = toml::to_string_pretty(&cfg).expect("serialize AppConfig with CS2");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize AppConfig with CS2");
        assert_eq!(decoded.cs2_auto_clip, cfg.cs2_auto_clip);

        // Privileged port (< 1024) must fail validation.
        cfg.cs2_auto_clip.port = 80;
        assert!(matches!(
            cfg.validate(),
            Err(SettingsError::OutOfRange {
                field: "cs2_auto_clip.port",
                ..
            })
        ));
    }

    #[test]
    fn mic_dsp_and_auto_duck_defaults_presets_validation_and_backwards_compat() {
        let mut cfg = AppConfig::default();
        assert!(!cfg.mic_dsp.enabled);
        assert!(!cfg.mic_dsp.any_stage_active());
        assert!(!cfg.auto_duck.enabled);
        assert_eq!(cfg.validate(), Ok(()));

        // Legacy TOML without `mic_dsp` / `auto_duck` loads cleanly with defaults disabled.
        let legacy: AppConfig = toml::from_str("audio_bitrate_kbps = 192\n").expect("legacy toml");
        assert!(!legacy.mic_dsp.enabled);
        assert!(!legacy.auto_duck.enabled);

        for preset in [
            MicDspPreset::Flat,
            MicDspPreset::Broadcast,
            MicDspPreset::Presence,
            MicDspPreset::Warmth,
        ] {
            cfg.mic_dsp.enabled = true;
            cfg.mic_dsp.apply_preset(preset);
            assert!(cfg.mic_dsp.enabled);
            assert_eq!(cfg.mic_dsp.preset, preset);
            assert!(cfg.mic_dsp.any_stage_active());
            assert_eq!(cfg.validate(), Ok(()));
        }

        cfg.auto_duck.enabled = true;
        cfg.auto_duck.duck_amount_db = 12;
        cfg.auto_duck.threshold_db = -30;
        assert_eq!(cfg.validate(), Ok(()));

        let mix = cfg.audio_mix_params();
        assert_eq!(mix.mic_dsp, cfg.mic_dsp);
        assert_eq!(mix.auto_duck, cfg.auto_duck);

        let encoded = toml::to_string_pretty(&cfg).expect("serialize DSP config");
        let decoded: AppConfig = toml::from_str(&encoded).expect("deserialize DSP config");
        assert_eq!(decoded.mic_dsp, cfg.mic_dsp);
        assert_eq!(decoded.auto_duck, cfg.auto_duck);

        cfg.mic_dsp.eq_bands[0].gain_db_tenths = 200;
        assert!(matches!(
            cfg.validate(),
            Err(SettingsError::OutOfRangeSigned {
                field: "mic_dsp.eq_bands.gain_db_tenths",
                ..
            })
        ));
        cfg.mic_dsp.eq_bands[0].gain_db_tenths = 0;

        cfg.auto_duck.duck_amount_db = 30;
        assert!(matches!(
            cfg.validate(),
            Err(SettingsError::OutOfRange {
                field: "auto_duck.duck_amount_db",
                ..
            })
        ));
    }

    #[test]
    fn buffer_storage_defaults_to_ram_only_for_zero_idle_ssd_writes() {
        assert_eq!(BufferStorageMode::default(), BufferStorageMode::RamOnly);
        let defaults = ReplaySettings::default();
        assert_eq!(defaults.lookback_secs, 60);
        assert_eq!(defaults.buffer_storage, BufferStorageMode::RamOnly);

        // Explicit disk-low-ram configs remain supported via serde.
        let disk_cfg: ReplaySettings =
            toml::from_str("buffer_storage = \"disk-low-ram\"\nlookback_secs = 300\n")
                .expect("deserialize disk-low-ram");
        assert_eq!(disk_cfg.buffer_storage, BufferStorageMode::DiskLowRam);
        assert_eq!(disk_cfg.lookback_secs, 300);
    }

    #[test]
    fn long_clip_length_is_decoupled_and_clamped_against_lookback_secs() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.replay.lookback_secs, 60);
        assert_eq!(cfg.long_clip_secs, 60);
        assert_eq!(cfg.validate(), Ok(()));

        // Large 20-minute replay buffer with independent 2-minute long clip.
        cfg.replay.lookback_secs = 1200;
        cfg.long_clip_secs = 120;
        assert_eq!(cfg.validate(), Ok(()));
        assert_eq!(cfg.effective_long_clip_secs(), 120);

        // Long clip exceeding buffer must fail validation and clamp cleanly.
        cfg.replay.lookback_secs = 90;
        assert!(matches!(
            cfg.validate(),
            Err(SettingsError::OutOfRange {
                field: "long_clip_secs",
                min: 15,
                max: 90,
                actual: 120,
            })
        ));
        assert_eq!(cfg.effective_long_clip_secs(), 90);
        cfg.clamp_long_clip_to_buffer();
        assert_eq!(cfg.long_clip_secs, 90);
        assert_eq!(cfg.validate(), Ok(()));

        // Below minimum (15s) fails validation.
        cfg.long_clip_secs = 10;
        assert!(matches!(
            cfg.validate(),
            Err(SettingsError::OutOfRange {
                field: "long_clip_secs",
                ..
            })
        ));
    }

    #[test]
    fn valorant_puuid_normalizes_validates_and_roundtrips_in_toml() {
        assert_eq!(
            normalize_valorant_puuid("  A504DE2A-5AAC-5B1C-968A-BE06B31DCA02 \n"),
            Some("a504de2a-5aac-5b1c-968a-be06b31dca02".to_string())
        );
        assert_eq!(normalize_valorant_puuid("not-a-uuid"), None);
        assert_eq!(normalize_valorant_puuid(""), None);
        assert_eq!(
            short_puuid_label("a504de2a-5aac-5b1c-968a-be06b31dca02"),
            "a504de2a…dca02"
        );

        let mut cfg = AppConfig::default();
        assert_eq!(cfg.normalized_valorant_puuid(), None);
        cfg.valorant_puuid = Some("A504DE2A-5AAC-5B1C-968A-BE06B31DCA02".to_string());
        let toml = toml::to_string_pretty(&cfg).expect("serialize AppConfig");
        let parsed: AppConfig = toml::from_str(&toml).expect("deserialize AppConfig");
        assert_eq!(
            parsed.normalized_valorant_puuid().as_deref(),
            Some("a504de2a-5aac-5b1c-968a-be06b31dca02")
        );
    }

    #[test]
    fn ui_theme_preset_defaults_to_obsidian_and_roundtrips_toml() {
        let legacy: AppConfig = toml::from_str("").expect("empty legacy config");
        assert_eq!(legacy.ui_theme, UiThemePreset::Obsidian);

        let mut cfg = AppConfig::default();
        assert_eq!(cfg.ui_theme, UiThemePreset::Obsidian);
        cfg.ui_theme = UiThemePreset::ObsidianPrism;
        let toml = toml::to_string_pretty(&cfg).expect("serialize AppConfig");
        let parsed: AppConfig = toml::from_str(&toml).expect("deserialize AppConfig");
        assert_eq!(parsed.ui_theme, UiThemePreset::ObsidianPrism);
    }

    #[test]
    fn audio_track_mode_defaults_to_single_track_and_preserves_opt_in_seven_track() {
        let legacy: AppConfig = toml::from_str("").expect("empty legacy config");
        assert_eq!(legacy.audio_track_mode, AudioTrackMode::SingleTrack);
        assert_eq!(
            AppConfig::default().audio_track_mode,
            AudioTrackMode::SingleTrack
        );

        let opt_in: AppConfig = toml::from_str("audio_track_mode = \"seven-track-per-app\"\n")
            .expect("seven-track config");
        assert_eq!(opt_in.audio_track_mode, AudioTrackMode::SevenTrackPerApp);
    }

    #[test]
    fn update_track_serde_defaults_and_backward_compat() {
        assert_eq!(
            UpdateTrack::default_for_version("0.1.0"),
            UpdateTrack::Stable
        );
        assert_eq!(
            UpdateTrack::default_for_version("0.1.0-nightly.20261227.1"),
            UpdateTrack::Nightly
        );
        assert_eq!(
            UpdateTrack::default_for_version("0.1.0-beta.1"),
            UpdateTrack::Nightly
        );
        assert_eq!(
            UpdateTrack::default_for_version("0.2.0-beta.12"),
            UpdateTrack::Nightly
        );
        assert_eq!(
            UpdateTrack::default_for_version("1.0.0"),
            UpdateTrack::Stable
        );

        // Existing config.toml without `update_track` deserializes cleanly with compiled default.
        let legacy: AppConfig = toml::from_str("").expect("empty legacy config");
        assert_eq!(legacy.update_track, default_update_track());

        // Legacy `beta` and `preview` values continue deserializing to `Nightly`.
        let beta_cfg: AppConfig =
            toml::from_str("update_track = \"beta\"\n").expect("deserialize legacy beta track");
        assert_eq!(beta_cfg.update_track, UpdateTrack::Nightly);
        let preview_cfg: AppConfig = toml::from_str("update_track = \"preview\"\n")
            .expect("deserialize legacy preview track");
        assert_eq!(preview_cfg.update_track, UpdateTrack::Nightly);

        let nightly_cfg: AppConfig =
            toml::from_str("update_track = \"nightly\"\n").expect("deserialize nightly track");
        assert_eq!(nightly_cfg.update_track, UpdateTrack::Nightly);
        let serialized = toml::to_string_pretty(&nightly_cfg).expect("serialize nightly track");
        assert!(serialized.contains("update_track = \"nightly\""));

        let stable_cfg: AppConfig =
            toml::from_str("update_track = \"stable\"\n").expect("deserialize stable track");
        assert_eq!(stable_cfg.update_track, UpdateTrack::Stable);
        let serialized_stable =
            toml::to_string_pretty(&stable_cfg).expect("serialize stable track");
        assert!(serialized_stable.contains("update_track = \"stable\""));
    }
}
