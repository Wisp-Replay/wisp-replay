//! Hardware video encoding (Direct NVENC D3D11 zero-copy backend with automatic Windows Media
//! Foundation hardware MFT fallback for AMD AMF / Intel QSV) and AAC audio encoding.
//!
//! Keeps encoder selection behind [`VideoEncoder`] and [`HardwareVideoEncoder`] so capture,
//! GOP ring buffering, and MP4 muxing remain backend-agnostic.

mod aac;
mod mf;
mod nvenc;

#[cfg(test)]
pub(crate) static GPU_ENCODER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

use std::sync::atomic::AtomicBool;

use replay_capture::D3d11Context;
use replay_core::{
    Av1CodecConfig, AvailableCodecs, AvcCodecConfig, EncodedVideoPacket, HevcCodecConfig,
    QpcTimestamp, ReplaySettings, VideoCodec, VideoCodecConfig,
};
use tracing::{debug, info};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

pub use aac::{DecodedAacFrame, NativeAacDecoder, NativeAacEncoder, clamp_aac_bitrate_kbps};
pub use mf::{
    EncodeError, EncodeRateControlOverride, HardwareVendor, MfGuard, MfHardwareVideoEncoder,
    RateControlAcceptance, VideoEncoder, detect_hardware_vendor, list_hardware_video_mfts,
    probe_hardware_video_codecs, probe_hardware_video_codecs_for_adapter,
};
pub use nvenc::{DirectNvencEncoder, probe_direct_nvenc_codecs};

pub(crate) struct VideoCodecConfigFields<'a> {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub hdr_10bit: bool,
    pub vps: Option<&'a [u8]>,
    pub sps: Option<&'a [u8]>,
    pub pps: Option<&'a [u8]>,
    pub av1_seq_hdr: Option<&'a [u8]>,
}

pub(crate) fn build_video_codec_config(f: VideoCodecConfigFields<'_>) -> Option<VideoCodecConfig> {
    match f.codec {
        VideoCodec::H264 => Some(VideoCodecConfig::Avc(AvcCodecConfig {
            width: f.width,
            height: f.height,
            fps: f.fps,
            sps: f.sps?.to_vec(),
            pps: f.pps?.to_vec(),
        })),
        VideoCodec::Hevc => Some(VideoCodecConfig::Hevc(HevcCodecConfig {
            width: f.width,
            height: f.height,
            fps: f.fps,
            hdr_10bit: f.hdr_10bit,
            vps: f.vps?.to_vec(),
            sps: f.sps?.to_vec(),
            pps: f.pps?.to_vec(),
        })),
        VideoCodec::Av1 => Some(VideoCodecConfig::Av1(Av1CodecConfig {
            width: f.width,
            height: f.height,
            fps: f.fps,
            hdr_10bit: f.hdr_10bit,
            seq_header_obu: f.av1_seq_hdr?.to_vec(),
        })),
    }
}

/// Unified hardware video encoder that prefers Direct NVENC (`nvEncodeAPI64.dll` + zero-copy
/// D3D11 interop) on NVIDIA GPUs and seamlessly falls back to Media Foundation hardware MFTs
/// on AMD AMF, Intel QSV, or unsupported driver configurations.
pub enum HardwareVideoEncoder {
    DirectNvenc(Box<DirectNvencEncoder>),
    MediaFoundation(Box<MfHardwareVideoEncoder>),
}

impl HardwareVideoEncoder {
    /// Open the best hardware video encoder available on `d3d11` for `settings.codec`.
    ///
    /// Pass `prefer_direct_bgra = true` when recording at native resolution (no scaling) so
    /// Direct NVENC can consume WGC's `B8G8R8A8_UNORM` textures directly with zero color-convert
    /// pass or NV12 surface ring.
    pub fn new(
        d3d11: &D3d11Context,
        width: u32,
        height: u32,
        prefer_direct_bgra: bool,
        settings: &ReplaySettings,
    ) -> Result<Self, EncodeError> {
        Self::new_with_rate_control(d3d11, width, height, prefer_direct_bgra, settings, None)
    }

    /// Open the best hardware video encoder available on `d3d11` with an optional exact-bps
    /// rate-control & offline-quality override (used by on-demand Discord / clip export to target
    /// sub-Mbps bitrates accurately without touching integer-Mbps `ReplaySettings`).
    pub fn new_with_rate_control(
        d3d11: &D3d11Context,
        width: u32,
        height: u32,
        prefer_direct_bgra: bool,
        settings: &ReplaySettings,
        rate_control_override: Option<EncodeRateControlOverride>,
    ) -> Result<Self, EncodeError> {
        let adapter_vendor = HardwareVendor::from_adapter_info(d3d11.adapter_info());
        if matches!(adapter_vendor, HardwareVendor::Amd | HardwareVendor::Intel) {
            debug!(
                adapter = %d3d11.adapter_info().name,
                vendor = adapter_vendor.label(),
                codec = settings.codec.label(),
                "skipping Direct NVENC on non-NVIDIA adapter; using Media Foundation hardware MFT"
            );
            let mf = MfHardwareVideoEncoder::new_with_rate_control(
                d3d11,
                width,
                height,
                settings,
                rate_control_override,
            )?;
            return Ok(Self::MediaFoundation(Box::new(mf)));
        }

        match DirectNvencEncoder::new_with_rate_control(
            d3d11,
            width,
            height,
            prefer_direct_bgra,
            settings,
            rate_control_override,
        ) {
            Ok(nv) => Ok(Self::DirectNvenc(Box::new(nv))),
            Err(nv_err) => {
                info!(
                    reason = %nv_err,
                    codec = settings.codec.label(),
                    "Direct NVENC unavailable for this device/config; falling back to Media Foundation hardware MFT"
                );
                let mf = MfHardwareVideoEncoder::new_with_rate_control(
                    d3d11,
                    width,
                    height,
                    settings,
                    rate_control_override,
                )?;
                Ok(Self::MediaFoundation(Box::new(mf)))
            }
        }
    }

    /// Report which rate-control properties were accepted by the underlying hardware encoder.
    #[must_use]
    pub fn rate_control_acceptance(&self) -> RateControlAcceptance {
        match self {
            Self::DirectNvenc(_) => RateControlAcceptance {
                rate_control_mode_accepted: true,
                mean_bitrate_accepted: true,
                max_bitrate_accepted: true,
                buffer_size_accepted: true,
                zero_b_frames_accepted: true,
            },
            Self::MediaFoundation(enc) => enc.rate_control_acceptance(),
        }
    }

    /// True when this encoder accepts WGC's native `DXGI_FORMAT_B8G8R8A8_UNORM` textures directly
    /// without needing `ID3D11VideoProcessor` BGRA -> NV12 conversion.
    #[must_use]
    pub fn accepts_bgra_directly(&self) -> bool {
        match self {
            Self::DirectNvenc(enc) => enc.accepts_bgra_directly(),
            Self::MediaFoundation(_) => false,
        }
    }

    /// True when running directly on NVIDIA `nvEncodeAPI64.dll` (bypassing Media Foundation video MFT).
    #[must_use]
    pub const fn is_direct_nvenc(&self) -> bool {
        matches!(self, Self::DirectNvenc(_))
    }

    /// Stable backend identifier suitable for structured diagnostics.
    #[must_use]
    pub const fn backend_label(&self) -> &'static str {
        match self {
            Self::DirectNvenc(_) => "direct_nvenc",
            Self::MediaFoundation(_) => "media_foundation_mft",
        }
    }

    /// Stable reason code when Direct NVENC failed and Media Foundation was selected.
    #[must_use]
    pub const fn fallback_reason_code(&self) -> Option<&'static str> {
        match self {
            Self::DirectNvenc(_) => None,
            Self::MediaFoundation(_) => Some("direct_nvenc_unavailable"),
        }
    }

    /// True when the encoder finishes each frame synchronously before returning from
    /// [`VideoEncoder::submit_texture`], allowing a single-slot NV12 surface instead of a 4-6 slot ring.
    #[must_use]
    pub const fn prefers_single_nv12_slot(&self) -> bool {
        matches!(self, Self::DirectNvenc(_))
    }

    /// True when the encoder has compressed packets or async output events waiting to drain.
    #[must_use]
    pub fn has_pending_output(&self) -> bool {
        match self {
            Self::DirectNvenc(enc) => enc.has_pending_output(),
            Self::MediaFoundation(enc) => enc.has_pending_output(),
        }
    }

    /// Return hardware codecs probed during encoder startup (when available without a second probe).
    #[must_use]
    pub fn available_codecs(&self) -> Option<AvailableCodecs> {
        match self {
            Self::DirectNvenc(enc) => Some(enc.available_codecs()),
            Self::MediaFoundation(_) => None,
        }
    }

    /// Submit one texture with bounded cancelable MF event waits (Direct NVENC is synchronous).
    pub fn submit_texture_cancelable(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_hns: QpcTimestamp,
        duration_hns: i64,
        cancel_flag: &AtomicBool,
    ) -> Result<(), EncodeError> {
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(EncodeError::Cancelled);
        }
        match self {
            Self::DirectNvenc(enc) => enc.submit_texture(texture, pts_hns, duration_hns),
            Self::MediaFoundation(enc) => {
                enc.submit_texture_with_cancel(texture, pts_hns, duration_hns, Some(cancel_flag))
            }
        }
    }

    /// Finish encoding with bounded cancelable MF drain waits.
    pub fn finish_cancelable(
        &mut self,
        out: &mut Vec<EncodedVideoPacket>,
        cancel_flag: &AtomicBool,
    ) -> Result<AvcCodecConfig, EncodeError> {
        if cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(EncodeError::Cancelled);
        }
        match self {
            Self::DirectNvenc(enc) => enc.finish(out),
            Self::MediaFoundation(enc) => enc.finish_with_cancel(out, Some(cancel_flag)),
        }
    }
}

impl VideoEncoder for HardwareVideoEncoder {
    fn encoder_name(&self) -> &str {
        match self {
            Self::DirectNvenc(enc) => enc.encoder_name(),
            Self::MediaFoundation(enc) => enc.encoder_name(),
        }
    }

    fn video_codec_config(&self) -> Option<VideoCodecConfig> {
        match self {
            Self::DirectNvenc(enc) => enc.video_codec_config(),
            Self::MediaFoundation(enc) => enc.video_codec_config(),
        }
    }

    fn request_keyframe(&mut self) {
        match self {
            Self::DirectNvenc(enc) => enc.request_keyframe(),
            Self::MediaFoundation(enc) => enc.request_keyframe(),
        }
    }

    fn submit_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_hns: QpcTimestamp,
        duration_hns: i64,
    ) -> Result<(), EncodeError> {
        match self {
            Self::DirectNvenc(enc) => enc.submit_texture(texture, pts_hns, duration_hns),
            Self::MediaFoundation(enc) => enc.submit_texture(texture, pts_hns, duration_hns),
        }
    }

    fn drain_packets(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), EncodeError> {
        match self {
            Self::DirectNvenc(enc) => enc.drain_packets(out),
            Self::MediaFoundation(enc) => enc.drain_packets(out),
        }
    }

    fn flush_pending(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), EncodeError> {
        match self {
            Self::DirectNvenc(enc) => enc.flush_pending(out),
            Self::MediaFoundation(enc) => enc.flush_pending(out),
        }
    }

    fn finish(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<AvcCodecConfig, EncodeError> {
        match self {
            Self::DirectNvenc(enc) => enc.finish(out),
            Self::MediaFoundation(enc) => enc.finish(out),
        }
    }
}
