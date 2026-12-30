use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use replay_capture::{AdapterInfo, D3d11Context};
use replay_core::{
    AvailableCodecs, AvcCodecConfig, EncodedVideoPacket, QpcTimestamp, RateControlMode,
    ReplaySettings, VideoCodec, VideoCodecConfig, contains_av1_keyframe, contains_hevc_keyframe,
    contains_idr_nal, extract_av1_sequence_header, extract_hevc_vps_sps_pps, extract_sps_pps,
};
use thiserror::Error;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{E_NOTIMPL, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQuality,
    CODECAPI_AVEncCommonQualityVsSpeed, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult, IMFAttributes, IMFDXGIDeviceManager,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTrackedSample, IMFTransform, MEError,
    METransformDrainComplete, METransformHaveOutput, METransformNeedInput, MF_E_INVALIDMEDIATYPE,
    MF_E_NO_EVENTS_AVAILABLE, MF_E_SHUTDOWN, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_EVENT_FLAG_NO_WAIT, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_MT_TRANSFER_FUNCTION,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_VIDEO_PRIMARIES, MF_MT_YUV_MATRIX, MF_SA_D3D11_AWARE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFCreateTrackedSample, MFMediaType_Video, MFNominalRange_16_235,
    MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFSampleExtension_DecodeTimestamp,
    MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_DRAIN, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnum2, MFTEnumEx,
    MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoFormat_P010, MFVideoInterlace_Progressive, MFVideoPrimaries_BT709,
    MFVideoPrimaries_BT2020, MFVideoTransFunc_709, MFVideoTransFunc_2084,
    MFVideoTransferMatrix_BT709, MFVideoTransferMatrix_BT2020_10, eAVEncAV1VProfile_Main_420_8,
    eAVEncAV1VProfile_Main_420_10, eAVEncCommonRateControlMode_CBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR, eAVEncCommonRateControlMode_Quality,
    eAVEncCommonRateControlMode_UnconstrainedVBR, eAVEncH264VProfile_High,
    eAVEncH265VProfile_Main_420_8, eAVEncH265VProfile_Main_420_10,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4, VariantClear,
};
use windows_core::Interface;

/// Exact-bps rate-control & offline-quality override for on-demand clip export
/// (e.g., Discord `< 10 MB` shrinking), bypassing integer-Mbps `ReplaySettings` ceilings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EncodeRateControlOverride {
    /// Target average video bitrate in bits/sec (supports down to `150_000` bps).
    pub avg_bitrate_bps: u32,
    /// Hard peak video bitrate ceiling in bits/sec (`>= avg_bitrate_bps`).
    pub max_bitrate_bps: u32,
    /// VBV / CPB buffer size in bits (`vbvBufferSize` / `CODECAPI_AVEncCommonBufferSize`).
    pub vbv_buffer_bps: u32,
    /// Keyframe interval in frames (`0` = derive from `settings.fps * settings.gop_secs`).
    pub gop_frames: u32,
    /// Force strict CBR instead of Peak-Constrained VBR (used on overshoot retry passes).
    pub strict_cbr: bool,
    /// Enable offline quality tuning (NVENC P5 + HIGH_QUALITY + 2-pass quarter-res + spatial AQ,
    /// zero B-frames & zero lookahead).
    pub offline_quality: bool,
}

/// Reports which `ICodecAPI` rate-control properties were accepted by a hardware MFT encoder.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RateControlAcceptance {
    pub rate_control_mode_accepted: bool,
    pub mean_bitrate_accepted: bool,
    pub max_bitrate_accepted: bool,
    pub buffer_size_accepted: bool,
    pub zero_b_frames_accepted: bool,
}

#[derive(Debug, Error)]
pub enum EncodeError {
    #[error(
        "no Media Foundation hardware {codec} encoder MFT found on this GPU (CPU software fallback disabled)"
    )]
    NoHardwareEncoderFoundFor { codec: &'static str },
    #[error(
        "no Media Foundation hardware H.264 encoder MFT found (CPU software fallback disabled)"
    )]
    NoHardwareEncoderFound,
    #[error("hardware encoder did not emit codec sequence headers (SPS/PPS/VPS/AV1 SeqHdr)")]
    MissingSequenceHeader,
    #[error("encoder timed out waiting for hardware MFT input/drain event")]
    Timeout,
    #[error("hardware encoding cancelled")]
    Cancelled,
    #[error(
        "{encoder} rejected {width}x{height} @ {fps} FPS (exceeds GPU {codec} level limit — lower FPS/resolution or switch video format)"
    )]
    UnsupportedFormat {
        encoder: String,
        codec: &'static str,
        width: u32,
        height: u32,
        fps: u32,
    },
    #[error("Direct NVENC error in {call}: {detail}")]
    Nvenc { call: &'static str, detail: String },
    #[error("pure-Rust AAC encoder error: {0}")]
    Aac(String),
    #[error("Windows Media Foundation error in {context}: {source}")]
    Win32 {
        context: &'static str,
        #[source]
        source: windows_core::Error,
    },
}

/// Narrow internal video encoder seam (allows direct NVENC/AMF backends later without
/// changing capture, ring-buffer, or muxer code).
pub trait VideoEncoder {
    /// Human-readable hardware encoder name (e.g., `"NVIDIA H.264 Encoder MFT"`).
    fn encoder_name(&self) -> &str;

    /// Return the negotiated multi-codec config (`H.264`, `HEVC`, or `AV1`) once available
    /// so live ring-buffer flushes work without stopping the running hardware encoder.
    fn video_codec_config(&self) -> Option<VideoCodecConfig>;

    /// Return the negotiated H.264 AVC config when encoding H.264.
    fn codec_config(&self) -> Option<AvcCodecConfig> {
        match self.video_codec_config() {
            Some(VideoCodecConfig::Avc(c)) => Some(c),
            _ => None,
        }
    }

    /// Request that the next submitted frame be encoded as an IDR/IRAP keyframe (e.g., right
    /// after consuming/resetting the replay ring buffer so fresh recording resumes immediately).
    fn request_keyframe(&mut self) {}

    /// Submit one GPU-resident NV12 `ID3D11Texture2D` frame for hardware encoding.
    fn submit_texture(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        pts_hns: QpcTimestamp,
        duration_hns: i64,
    ) -> Result<(), EncodeError>;

    /// Drain any compressed video packets ready so far into `out`.
    fn drain_packets(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), EncodeError>;

    /// Flush any pipelined in-flight frames into `out` without ending the stream (used right
    /// before snapping a live replay clip so the final captured frame is always included).
    fn flush_pending(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), EncodeError> {
        self.drain_packets(out)
    }

    /// Signal end-of-stream, drain all buffered hardware encoder packets, and return the AVC config.
    fn finish(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<AvcCodecConfig, EncodeError>;
}

/// RAII guard for Media Foundation platform initialization (`MFStartup` / `MFShutdown`).
pub struct MfGuard;

impl MfGuard {
    pub fn startup() -> Result<Self, EncodeError> {
        // SAFETY: `MFStartup` initializes Media Foundation refcount for the process; paired with `MFShutdown` on drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.map_err(|source| {
            EncodeError::Win32 {
                context: "MFStartup",
                source,
            }
        })?;
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: Balances the `MFStartup` call made in `MfGuard::startup`.
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Classified GPU vendor behind a hardware video encoder backend or MFT.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HardwareVendor {
    Nvidia,
    Amd,
    Intel,
    Other,
}

impl HardwareVendor {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA NVENC",
            Self::Amd => "AMD AMF",
            Self::Intel => "Intel QSV",
            Self::Other => "Hardware MFT",
        }
    }

    /// Classify the GPU vendor of a DXGI [`AdapterInfo`] using its PCI vendor ID first,
    /// falling back to name matching for virtual or non-standard adapters.
    #[must_use]
    pub fn from_adapter_info(adapter: &AdapterInfo) -> Self {
        match adapter.vendor_id {
            0x10DE => Self::Nvidia,
            0x1002 | 0x1022 => Self::Amd,
            0x8086 => Self::Intel,
            _ => detect_hardware_vendor(&adapter.name),
        }
    }
}

/// Classify an encoder MFT or DXGI adapter name into its GPU vendor (`AMD AMF`, `Intel QSV`, `NVIDIA NVENC`).
#[must_use]
pub fn detect_hardware_vendor(name: &str) -> HardwareVendor {
    let lower = name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("nvenc") || lower.contains("geforce") {
        HardwareVendor::Nvidia
    } else if lower.contains("amd") || lower.contains("radeon") || lower.contains("amf") {
        HardwareVendor::Amd
    } else if lower.contains("intel") || lower.contains("quick sync") || lower.contains("qsv") {
        HardwareVendor::Intel
    } else {
        HardwareVendor::Other
    }
}

/// Enumerate every registered Windows Media Foundation hardware video encoder MFT for `codec`,
/// returning `(friendly_name, vendor, adapter_luid)` for diagnostics and AMD/Intel parity probes.
#[must_use]
pub fn list_hardware_video_mfts(codec: VideoCodec) -> Vec<(String, HardwareVendor, u64)> {
    let Ok(_mf) = MfGuard::startup() else {
        return Vec::new();
    };
    let Ok(activates) = enumerate_hardware_video_mfts(codec, None) else {
        return Vec::new();
    };
    activates
        .into_iter()
        .map(|act| {
            let name = read_friendly_name(&act);
            let vendor = detect_hardware_vendor(&name);
            // SAFETY: Read-only attribute lookup on `IMFActivate`.
            let luid = unsafe { act.GetUINT64(&MFT_ENUM_ADAPTER_LUID) }.unwrap_or(0);
            (name, vendor, luid)
        })
        .collect()
}

/// Probe which hardware video encoder MFTs (`H.264`, `HEVC`, `AV1`, plus 10-bit P010 support)
/// are registered on the machine (preferring the adapter matching `target_luid` when available).
#[must_use]
pub fn probe_hardware_video_codecs(target_luid: u64) -> AvailableCodecs {
    probe_hardware_video_codecs_inner(target_luid, HardwareVendor::Other)
}

/// Probe which hardware video encoder MFTs are registered for a specific DXGI adapter,
/// filtering by both `MFT_ENUM_ADAPTER_LUID` (`MFTEnum2`) and PCI vendor so hybrid/Optimus
/// systems do not attribute another GPU's MFT codecs to the active adapter.
#[must_use]
pub fn probe_hardware_video_codecs_for_adapter(adapter: &AdapterInfo) -> AvailableCodecs {
    probe_hardware_video_codecs_inner(adapter.luid, HardwareVendor::from_adapter_info(adapter))
}

fn probe_hardware_video_codecs_inner(
    target_luid: u64,
    target_vendor: HardwareVendor,
) -> AvailableCodecs {
    let Ok(_mf) = MfGuard::startup() else {
        return AvailableCodecs::default();
    };
    let has_codec = |codec: VideoCodec| {
        (target_luid != 0
            && !collect_ranked_mft_candidates(codec, None, target_luid, target_vendor, true)
                .unwrap_or_default()
                .is_empty())
            || !collect_ranked_mft_candidates(codec, None, target_luid, target_vendor, false)
                .unwrap_or_default()
                .is_empty()
    };
    let h264 = has_codec(VideoCodec::H264);
    let hevc = has_codec(VideoCodec::Hevc);
    let av1 = has_codec(VideoCodec::Av1);
    let hevc_10bit = hevc && mft_advertises_p010(VideoCodec::Hevc, target_luid, target_vendor);
    let av1_10bit = av1 && mft_advertises_p010(VideoCodec::Av1, target_luid, target_vendor);
    AvailableCodecs {
        h264,
        hevc,
        av1,
        hevc_10bit,
        av1_10bit,
    }
}

fn mft_advertises_p010(codec: VideoCodec, target_luid: u64, target_vendor: HardwareVendor) -> bool {
    if target_luid != 0
        && !collect_ranked_mft_candidates(
            codec,
            Some(MFVideoFormat_P010),
            target_luid,
            target_vendor,
            true,
        )
        .unwrap_or_default()
        .is_empty()
    {
        return true;
    }
    !collect_ranked_mft_candidates(
        codec,
        Some(MFVideoFormat_P010),
        target_luid,
        target_vendor,
        false,
    )
    .unwrap_or_default()
    .is_empty()
}

/// COM allocator callback invoked by Media Foundation's [`IMFTrackedSample`] strictly AFTER
/// the downstream hardware MFT releases its final reference to an input `IMFSample` and its
/// attached DXGI surface buffer.
#[windows_core::implement(IMFAsyncCallback)]
struct TrackedSurfaceReturnCallback {
    slot_idx: usize,
    free_slots: Arc<Mutex<VecDeque<usize>>>,
}

impl IMFAsyncCallback_Impl for TrackedSurfaceReturnCallback_Impl {
    fn GetParameters(&self, _pdwflags: *mut u32, _pdwqueue: *mut u32) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(
        &self,
        _pasyncresult: windows_core::Ref<'_, IMFAsyncResult>,
    ) -> windows_core::Result<()> {
        let mut guard = self
            .free_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.push_back(self.slot_idx);
        Ok(())
    }
}

/// Release-tracked D3D11 input texture pool for asynchronous Media Foundation hardware MFTs.
///
/// Guarantees a GPU texture is NEVER written by a subsequent frame while an async AMD AMF,
/// Intel QSV, or NVIDIA MFT still retains an earlier `IMFSample` referencing that texture:
/// each submitted frame is copied into an idle pool slot wrapped in `MFCreateTrackedSample()`,
/// and that slot only returns to `free_slots` when Media Foundation invokes
/// [`TrackedSurfaceReturnCallback`] on final sample release.
struct TrackedInputSurfacePool {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    max_surfaces: usize,
    textures: Vec<ID3D11Texture2D>,
    free_slots: Arc<Mutex<VecDeque<usize>>>,
}

impl TrackedInputSurfacePool {
    const DEFAULT_MAX_SURFACES: usize = 16;

    fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
        max_surfaces: usize,
    ) -> Self {
        Self {
            device,
            context,
            width,
            height,
            format,
            max_surfaces: max_surfaces.max(1),
            textures: Vec::new(),
            free_slots: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    fn try_acquire_slot(&mut self) -> Result<Option<usize>, EncodeError> {
        {
            let mut free = self
                .free_slots
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(idx) = free.pop_front() {
                return Ok(Some(idx));
            }
        }
        if self.textures.len() >= self.max_surfaces {
            return Ok(None);
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.width,
            Height: self.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: self.format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        // SAFETY: Valid D3D11 device & texture descriptor for NV12/P010 encoder input slot.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex_opt)) }.map_err(
            |source| EncodeError::Win32 {
                context: "ID3D11Device::CreateTexture2D(mf_tracked_input_pool)",
                source,
            },
        )?;
        let tex = tex_opt.ok_or(EncodeError::NoHardwareEncoderFound)?;
        let idx = self.textures.len();
        self.textures.push(tex);
        Ok(Some(idx))
    }

    fn release_slot_unused(&self, slot_idx: usize) {
        let mut free = self
            .free_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        free.push_back(slot_idx);
    }

    /// Copy `src_texture[0..width, 0..height]` into the guaranteed-idle pool texture `slot_idx`
    /// and wrap it in a release-tracked `IMFSample` (`MFCreateTrackedSample`).
    fn copy_and_wrap_tracked_sample(
        &self,
        slot_idx: usize,
        src_texture: &ID3D11Texture2D,
        pts_hns: QpcTimestamp,
        duration_hns: i64,
    ) -> Result<IMFSample, EncodeError> {
        let dst_tex = &self.textures[slot_idx];
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `GetDesc` reads immutable texture metadata.
        unsafe { src_texture.GetDesc(&mut src_desc) };
        if src_desc.Format != self.format
            || src_desc.Width < self.width
            || src_desc.Height < self.height
        {
            self.release_slot_unused(slot_idx);
            return Err(EncodeError::UnsupportedFormat {
                encoder: "Media Foundation tracked input pool".into(),
                codec: "NV12/P010",
                width: src_desc.Width,
                height: src_desc.Height,
                fps: 0,
            });
        }

        let copy_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: self.width,
            bottom: self.height,
            back: 1,
        };
        // SAFETY: Validated `src_desc` format and bounds cover `[0..width, 0..height]` and
        // `dst_tex` has exact dimensions `width × height` with matching format and zero active MFT refs.
        unsafe {
            self.context.CopySubresourceRegion(
                dst_tex,
                0,
                0,
                0,
                0,
                src_texture,
                0,
                Some(&copy_box),
            );
        }

        let build_sample = || -> Result<IMFSample, EncodeError> {
            // SAFETY: Allocates an MF-tracked sample (`mfplat.dll`, already delay-loaded).
            let tracked: IMFTrackedSample =
                unsafe { MFCreateTrackedSample() }.map_err(|source| EncodeError::Win32 {
                    context: "MFCreateTrackedSample",
                    source,
                })?;
            let sample: IMFSample = tracked.cast().map_err(|source| EncodeError::Win32 {
                context: "IMFTrackedSample::cast::<IMFSample>",
                source,
            })?;
            attach_dxgi_surface_to_sample(&sample, dst_tex, pts_hns, duration_hns)?;
            let callback: IMFAsyncCallback = TrackedSurfaceReturnCallback {
                slot_idx,
                free_slots: Arc::clone(&self.free_slots),
            }
            .into();
            // SAFETY: Registers release notification; once this succeeds, dropping all external
            // `IMFSample` references triggers `TrackedSurfaceReturnCallback::Invoke`.
            unsafe { tracked.SetAllocator(&callback, None) }.map_err(|source| {
                EncodeError::Win32 {
                    context: "IMFTrackedSample::SetAllocator",
                    source,
                }
            })?;
            Ok(sample)
        };

        match build_sample() {
            Ok(sample) => Ok(sample),
            Err(err) => {
                self.release_slot_unused(slot_idx);
                Err(err)
            }
        }
    }

    #[cfg(test)]
    fn allocated_count(&self) -> usize {
        self.textures.len()
    }

    #[cfg(test)]
    fn free_count(&self) -> usize {
        self.free_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[cfg(test)]
    fn slot_texture_ptr(&self, slot_idx: usize) -> usize {
        self.textures[slot_idx].as_raw() as usize
    }
}

/// Free-threaded wrapper for COM interfaces guarded by [`AsyncMftEventState`]'s mutex.
struct SendCom<T>(T);

// SAFETY: `IMFMediaEventGenerator` and our `AsyncMftEventCallback` (`IMFAsyncCallback`) are
// free-threaded COM objects accessed strictly under `AsyncMftEventState`'s mutex or via MF's
// thread-safe `BeginGetEvent`/`EndGetEvent` API.
unsafe impl<T: Interface> Send for SendCom<T> {}

#[derive(Default)]
struct AsyncMftEventInner {
    event_gen: Option<SendCom<IMFMediaEventGenerator>>,
    callback: Option<SendCom<IMFAsyncCallback>>,
    pending_input_requests: usize,
    pending_output_events: usize,
    drain_complete: bool,
    stopping: bool,
    closed: bool,
    fatal_error: Option<windows_core::Error>,
}

/// Event-driven state shared between [`MfHardwareVideoEncoder`] and MF's async work-queue
/// callback (`IMFMediaEventGenerator::BeginGetEvent`).
///
/// Reuses one pre-allocated `IMFAsyncCallback` on MF's standard work queue (`GetParameters ->
/// E_NOTIMPL`, per Microsoft's `BeginGetEvent` contract) — zero heap allocations per event, zero
/// `sleep(1ms)` 15.6 ms timer-tick stalls, and lock-free `has_pending_output()` checks when idle.
struct AsyncMftEventState {
    inner: Mutex<AsyncMftEventInner>,
    cvar: Condvar,
    have_output_count: AtomicUsize,
    drain_complete_flag: AtomicBool,
}

impl AsyncMftEventState {
    fn new(event_gen: IMFMediaEventGenerator) -> Arc<Self> {
        let state = Arc::new(Self {
            inner: Mutex::new(AsyncMftEventInner {
                event_gen: Some(SendCom(event_gen)),
                ..AsyncMftEventInner::default()
            }),
            cvar: Condvar::new(),
            have_output_count: AtomicUsize::new(0),
            drain_complete_flag: AtomicBool::new(false),
        });
        let cb: IMFAsyncCallback = AsyncMftEventCallback {
            state: Arc::clone(&state),
        }
        .into();
        state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .callback = Some(SendCom(cb));
        state
    }

    fn arm_next(self: &Arc<Self>, eg: &IMFMediaEventGenerator) -> windows_core::Result<()> {
        let cb = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stopping || guard.closed {
                return Ok(());
            }
            guard.callback.as_ref().map(|c| c.0.clone())
        };
        let Some(cb) = cb else {
            return Ok(());
        };
        // SAFETY: Registers the reused `cb` to receive the next MFT event with zero allocations.
        unsafe { eg.BeginGetEvent(&cb, None) }
    }

    fn mark_stopping_and_detach(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.stopping = true;
        guard.closed = true;
        guard.event_gen = None;
        guard.callback = None;
        self.cvar.notify_all();
    }
}

#[windows_core::implement(IMFAsyncCallback)]
struct AsyncMftEventCallback {
    state: Arc<AsyncMftEventState>,
}

impl IMFAsyncCallback_Impl for AsyncMftEventCallback_Impl {
    fn GetParameters(&self, _pdwflags: *mut u32, _pdwqueue: *mut u32) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Invoke(
        &self,
        pasyncresult: windows_core::Ref<'_, IMFAsyncResult>,
    ) -> windows_core::Result<()> {
        let eg = {
            let guard = self
                .state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.stopping || guard.closed {
                return Ok(());
            }
            guard.event_gen.as_ref().map(|g| g.0.clone())
        };
        let Some(eg) = eg else {
            return Ok(());
        };

        // SAFETY: Completes the pending `BeginGetEvent` call without holding our Rust lock.
        let event = match unsafe { eg.EndGetEvent(pasyncresult.as_ref()) } {
            Ok(ev) => ev,
            Err(err) => {
                let mut guard = self
                    .state
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.closed = true;
                if !guard.stopping && err.code() != MF_E_SHUTDOWN {
                    guard.fatal_error = Some(err);
                }
                self.state.cvar.notify_all();
                return Ok(());
            }
        };

        // SAFETY: Read-only event type query on the completed `IMFMediaEvent`.
        let ev_type = unsafe { event.GetType() }.unwrap_or(0);
        let mut should_rearm = true;

        {
            let mut guard = self
                .state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if ev_type == METransformNeedInput.0 as u32 {
                guard.pending_input_requests = guard.pending_input_requests.saturating_add(1);
                self.state.cvar.notify_all();
            } else if ev_type == METransformHaveOutput.0 as u32 {
                guard.pending_output_events = guard.pending_output_events.saturating_add(1);
                self.state.have_output_count.fetch_add(1, Ordering::Release);
                self.state.cvar.notify_all();
            } else if ev_type == METransformDrainComplete.0 as u32 {
                guard.drain_complete = true;
                self.state
                    .drain_complete_flag
                    .store(true, Ordering::Release);
                should_rearm = false;
                self.state.cvar.notify_all();
            } else if ev_type == MEError.0 as u32 {
                let status = unsafe { event.GetStatus() }
                    .err()
                    .unwrap_or_else(|| windows_core::Error::from(MF_E_SHUTDOWN));
                guard.fatal_error = Some(status);
                guard.closed = true;
                should_rearm = false;
                self.state.cvar.notify_all();
            } else {
                debug!(event_type = ev_type, "ignoring auxiliary MFT event");
            }
            if guard.stopping || guard.closed {
                should_rearm = false;
            }
        }

        if should_rearm && let Err(err) = self.state.arm_next(&eg) {
            let mut guard = self
                .state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.closed = true;
            if !guard.stopping && err.code() != MF_E_SHUTDOWN {
                guard.fatal_error = Some(err);
            }
            self.state.cvar.notify_all();
        }
        Ok(())
    }
}

/// Returns `true` for integrated GPUs (AMD Radeon Vega/RDNA APUs, Intel UHD/Iris Xe) whose
/// small dedicated VRAM carve-out (`<= 1024 MB`) is backed by shared system RAM.
#[must_use]
pub fn is_integrated_gpu(adapter: &AdapterInfo) -> bool {
    !adapter.is_software
        && adapter.dedicated_vram_mb <= 1024
        && adapter.shared_system_mem_mb > adapter.dedicated_vram_mb
}

/// Choose `CODECAPI_AVEncCommonQualityVsSpeed` for live Instant Replay on Media Foundation MFTs.
///
/// AMD AMF's MFT maps `>= 67` to `QUALITY` (heavier VCN + shader pre-analysis), `34..=66` to
/// `BALANCED`, and `0..=33` to `SPEED`. On integrated GPUs sharing DDR4/LPDDR bandwidth with
/// games, `33` avoids GPU 3D/VCN contention; on discrete GPUs, `50` stays in `BALANCED` while
/// keeping 20+ Mbps clips crisp.
#[must_use]
pub const fn select_live_mft_quality_vs_speed(fps: u32, integrated_gpu: bool) -> u32 {
    if integrated_gpu {
        33
    } else if fps > 120 {
        45
    } else {
        50
    }
}

/// Decide whether `CODECAPI_AVLowLatencyMode` should be enabled on live Media Foundation MFTs.
///
/// Always enabled when the driver refuses `DefaultBPictureCount == 0` (to preserve `ctts`-free
/// sync), and also enabled on integrated GPUs and AMD AMF MFTs to disable multi-frame lookahead
/// buffering and shader pre-analysis queues that inflate GPU 3D usage and shared-memory footprint.
#[must_use]
pub const fn should_enable_live_mft_low_latency(
    zero_b_frames_accepted: bool,
    integrated_gpu: bool,
    vendor: HardwareVendor,
) -> bool {
    !zero_b_frames_accepted || integrated_gpu || matches!(vendor, HardwareVendor::Amd)
}

/// GPU-agnostic Windows Media Foundation hardware video encoder MFT supporting
/// **H.264**, **HEVC (H.265)**, and **AV1** across NVIDIA NVENC / AMD AMF / Intel QSV.
pub struct MfHardwareVideoEncoder {
    activate: IMFActivate,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    /// Event-driven `BeginGetEvent` + `Condvar` state for async hardware MFTs (replaces
    /// `NO_WAIT` + `sleep(1ms)` polling). `None` for synchronous MFTs or fallback polling.
    async_events: Option<Arc<AsyncMftEventState>>,
    /// On-demand `IMFTrackedSample` input pool allocated strictly when `rc_override.is_some()`
    /// (offline export / Discord shrink). Boxed so live background Instant Replay capture
    /// (`rc_override = None`) incurs only an 8-byte null pointer (`0 B` extra VRAM, `0` GPU copies).
    input_pool: Option<Box<TrackedInputSurfacePool>>,
    _device_manager: IMFDXGIDeviceManager,
    encoder_name: String,
    codec: VideoCodec,
    hdr_10bit: bool,
    width: u32,
    height: u32,
    fps: u32,
    input_stream_id: u32,
    output_stream_id: u32,
    mft_provides_output_samples: bool,
    output_buffer_min_size: u32,
    /// Reusable output sample/buffer when the hardware MFT does not provide its own samples.
    reusable_out_sample: Option<IMFSample>,
    pending_input_requests: usize,
    output_queue: VecDeque<EncodedVideoPacket>,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    av1_seq_hdr: Option<Vec<u8>>,
    rc_acceptance: RateControlAcceptance,
    shutdown_done: bool,
    /// Dropped last so `MFShutdown()` runs strictly after all MF COM objects are released.
    _mf_guard: MfGuard,
}

impl MfHardwareVideoEncoder {
    /// Discover, activate, and configure the hardware video MFT (`settings.codec`) bound to `d3d11`.
    pub fn new(
        d3d11: &D3d11Context,
        width: u32,
        height: u32,
        settings: &ReplaySettings,
    ) -> Result<Self, EncodeError> {
        Self::new_with_rate_control(d3d11, width, height, settings, None)
    }

    /// Discover, activate, and configure the hardware video MFT with an optional exact-bps
    /// rate-control override. Configures `ICodecAPI` both before `SetOutputType` (for Intel QSV
    /// / AMD AMF MFTs that lock RC mode on output-type negotiation) and after `SetInputType`.
    pub fn new_with_rate_control(
        d3d11: &D3d11Context,
        width: u32,
        height: u32,
        settings: &ReplaySettings,
        rc_override: Option<EncodeRateControlOverride>,
    ) -> Result<Self, EncodeError> {
        let codec = settings.codec;
        let _mf_guard = MfGuard::startup()?;

        let mut reset_token = 0_u32;
        let mut manager_opt: Option<IMFDXGIDeviceManager> = None;
        // SAFETY: Stack pointers for `reset_token` and `manager_opt`.
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager_opt) }.map_err(
            |source| EncodeError::Win32 {
                context: "MFCreateDXGIDeviceManager",
                source,
            },
        )?;
        let device_manager = manager_opt.ok_or(EncodeError::NoHardwareEncoderFound)?;

        // SAFETY: `d3d11.device()` is a valid multithread-protected `ID3D11Device`.
        unsafe { device_manager.ResetDevice(d3d11.device(), reset_token) }.map_err(|source| {
            EncodeError::Win32 {
                context: "IMFDXGIDeviceManager::ResetDevice",
                source,
            }
        })?;

        let adapter = d3d11.adapter_info();
        let target_luid = adapter.luid;
        let target_vendor = HardwareVendor::from_adapter_info(adapter);
        let integrated_gpu = is_integrated_gpu(adapter);

        // Stage 1: Prefer adapter-scoped `MFTEnum2(MFT_ENUM_ADAPTER_LUID)` so hybrid/Optimus
        // systems select the exact MFT bound to `d3d11`'s adapter.
        // Stage 2: Fall back to `MFTEnumEx` filtered by DXGI vendor when a driver does not bind
        // `MFT_ENUM_ADAPTER_LUID` (common on AMD AMF and older Intel QSV drivers) or when the
        // first enumerated MFT fails activation (e.g., broken NVIDIA MFT returning `0x8000FFFF`).
        let mut last_err: Option<EncodeError> = None;
        for luid_scoped in [true, false] {
            if luid_scoped && target_luid == 0 {
                continue;
            }
            let candidates = match collect_ranked_mft_candidates(
                codec,
                None,
                target_luid,
                target_vendor,
                luid_scoped,
            ) {
                Ok(list) => list,
                Err(err) => {
                    if !luid_scoped && last_err.is_none() {
                        last_err = Some(err);
                    }
                    continue;
                }
            };
            for candidate in candidates {
                let cand_name = candidate.friendly_name.clone();
                let cand_vendor = candidate.vendor;
                let cand_luid = candidate.luid;
                match Self::try_init_mft_candidate(
                    candidate.activate,
                    cand_name.clone(),
                    cand_vendor,
                    d3d11,
                    device_manager.clone(),
                    width,
                    height,
                    settings,
                    rc_override,
                    integrated_gpu,
                ) {
                    Ok(encoder) => return Ok(encoder),
                    Err(err) => {
                        warn!(
                            encoder = %cand_name,
                            vendor = cand_vendor.label(),
                            adapter = %adapter.name,
                            luid = format_args!("{cand_luid:#018x}"),
                            luid_scoped,
                            error = %err,
                            "Media Foundation hardware MFT candidate failed to initialize; trying next candidate"
                        );
                        last_err = Some(err);
                    }
                }
            }
        }

        Err(last_err.unwrap_or(EncodeError::NoHardwareEncoderFoundFor {
            codec: codec.label(),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn try_init_mft_candidate(
        activate: IMFActivate,
        encoder_name: String,
        vendor: HardwareVendor,
        d3d11: &D3d11Context,
        device_manager: IMFDXGIDeviceManager,
        width: u32,
        height: u32,
        settings: &ReplaySettings,
        rc_override: Option<EncodeRateControlOverride>,
        integrated_gpu: bool,
    ) -> Result<Self, EncodeError> {
        let codec = settings.codec;
        let hdr_10bit = settings.effective_hdr_10bit();

        // SAFETY: Activates the enumerated Media Foundation hardware transform.
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.map_err(|source| EncodeError::Win32 {
                context: "IMFActivate::ActivateObject::<IMFTransform>",
                source,
            })?;

        // Ensure `ShutdownObject` runs if any post-activation setup step fails so a failed
        // candidate never leaks COM/driver state before trying the next MFT.
        struct ActivateRollback<'a> {
            activate: &'a IMFActivate,
            armed: bool,
        }
        impl Drop for ActivateRollback<'_> {
            fn drop(&mut self) {
                if self.armed {
                    // SAFETY: Releases the partially initialized transform instance.
                    unsafe {
                        let _ = self.activate.ShutdownObject();
                    }
                }
            }
        }
        let mut rollback = ActivateRollback {
            activate: &activate,
            armed: true,
        };

        // Check async & D3D11-awareness attributes and unlock async hardware MFTs.
        let mut is_async = false;
        let mut d3d11_aware = false;
        // SAFETY: `GetAttributes` returns the transform's attribute store.
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            // SAFETY: Read-only attribute checks and async unlock.
            unsafe {
                is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
                d3d11_aware = attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
                if is_async {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .map_err(|source| EncodeError::Win32 {
                            context: "IMFAttributes::SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK)",
                            source,
                        })?;
                }
            }
        }

        // Bind our shared D3D11 device manager for zero-copy GPU texture input.
        // SAFETY: Per MF spec, `MFT_MESSAGE_SET_D3D_MANAGER` passes the raw `IUnknown*` of `IMFDXGIDeviceManager`.
        unsafe {
            transform.ProcessMessage(
                MFT_MESSAGE_SET_D3D_MANAGER,
                device_manager.as_raw() as usize,
            )
        }
        .map_err(|source| EncodeError::Win32 {
            context: "IMFTransform::ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER)",
            source,
        })?;

        let (input_stream_id, output_stream_id) = resolve_stream_ids(&transform)?;

        // Pre-configure rate-control `ICodecAPI` before `SetOutputType` so Intel QSV / AMD AMF
        // MFTs that lock rate-control mode on output-type negotiation honor the exact override.
        if rc_override.is_some() {
            let _ = configure_codec_api(&transform, settings, rc_override, integrated_gpu, vendor);
        }

        // Media Foundation encoders require setting the OUTPUT type before the INPUT type.
        // Try full profile + color-metadata type first; if an AMD AMF / Intel QSV driver rejects
        // strict optional tags with `MF_E_INVALIDMEDIATYPE`, retry with a minimal universal type.
        let avg_bitrate_bps_override = rc_override.map(|ov| ov.avg_bitrate_bps.max(100_000));
        let output_type = build_video_output_type(
            codec,
            width,
            height,
            settings,
            hdr_10bit,
            true,
            avg_bitrate_bps_override,
        )?;
        let set_out_res = unsafe { transform.SetOutputType(output_stream_id, &output_type, 0) };
        let set_out_res = match set_out_res {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_INVALIDMEDIATYPE => {
                debug!(
                    encoder = %encoder_name,
                    codec = codec.label(),
                    "retrying SetOutputType with minimal media type for AMD/Intel MFT compatibility"
                );
                let minimal_out = build_video_output_type(
                    codec,
                    width,
                    height,
                    settings,
                    hdr_10bit,
                    false,
                    avg_bitrate_bps_override,
                )?;
                unsafe { transform.SetOutputType(output_stream_id, &minimal_out, 0) }
            }
            Err(err) => Err(err),
        };
        set_out_res.map_err(|source| {
            if source.code() == MF_E_INVALIDMEDIATYPE {
                EncodeError::UnsupportedFormat {
                    encoder: encoder_name.clone(),
                    codec: codec.label(),
                    width,
                    height,
                    fps: settings.fps,
                }
            } else {
                EncodeError::Win32 {
                    context: "IMFTransform::SetOutputType",
                    source,
                }
            }
        })?;

        let input_type = build_video_input_type(width, height, settings.fps, hdr_10bit, true)?;
        let set_in_res = unsafe { transform.SetInputType(input_stream_id, &input_type, 0) };
        let set_in_res = match set_in_res {
            Ok(()) => Ok(()),
            Err(err) if err.code() == MF_E_INVALIDMEDIATYPE => {
                debug!(
                    encoder = %encoder_name,
                    "retrying SetInputType without optional color tags for AMD/Intel MFT compatibility"
                );
                let minimal_in =
                    build_video_input_type(width, height, settings.fps, hdr_10bit, false)?;
                unsafe { transform.SetInputType(input_stream_id, &minimal_in, 0) }
            }
            Err(err) => Err(err),
        };
        set_in_res.map_err(|source| {
            if source.code() == MF_E_INVALIDMEDIATYPE {
                EncodeError::UnsupportedFormat {
                    encoder: encoder_name.clone(),
                    codec: codec.label(),
                    width,
                    height,
                    fps: settings.fps,
                }
            } else {
                EncodeError::Win32 {
                    context: if hdr_10bit {
                        "IMFTransform::SetInputType(P010)"
                    } else {
                        "IMFTransform::SetInputType(NV12)"
                    },
                    source,
                }
            }
        })?;

        let rc_acceptance =
            configure_codec_api(&transform, settings, rc_override, integrated_gpu, vendor);

        // Try reading sequence headers up front from the negotiated output type (also scanned from keyframes).
        let seq = read_sequence_header_from_mft(&transform, output_stream_id, codec);

        let (mft_provides_output_samples, output_buffer_min_size) =
            query_output_stream_requirements(&transform, output_stream_id, width, height)?;

        let event_gen = if is_async {
            Some(
                transform
                    .cast::<IMFMediaEventGenerator>()
                    .map_err(|source| EncodeError::Win32 {
                        context: "IMFTransform::cast::<IMFMediaEventGenerator>",
                        source,
                    })?,
            )
        } else {
            None
        };

        // Start streaming. Arm event-driven `BeginGetEvent` BEFORE `START_OF_STREAM` so initial
        // `METransformNeedInput` events are delivered immediately to our Condvar without polling.
        // SAFETY: Valid MFT lifecycle messages after input/output media types are set.
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|source| EncodeError::Win32 {
                    context: "MFT_MESSAGE_NOTIFY_BEGIN_STREAMING",
                    source,
                })?;
        }

        let async_events = if let Some(ref eg) = event_gen {
            let state = AsyncMftEventState::new(eg.clone());
            match state.arm_next(eg) {
                Ok(()) => Some(state),
                Err(err) => {
                    debug!(
                        encoder = %encoder_name,
                        error = %err,
                        "BeginGetEvent unavailable; falling back to non-blocking GetEvent polling"
                    );
                    state.mark_stopping_and_detach();
                    None
                }
            }
        } else {
            None
        };

        if let Err(source) =
            unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0) }
        {
            if let Some(ref state) = async_events {
                state.mark_stopping_and_detach();
            }
            return Err(EncodeError::Win32 {
                context: "MFT_MESSAGE_NOTIFY_START_OF_STREAM",
                source,
            });
        }

        let live_q_vs_speed = select_live_mft_quality_vs_speed(settings.fps, integrated_gpu);
        let live_low_latency = should_enable_live_mft_low_latency(
            rc_acceptance.zero_b_frames_accepted,
            integrated_gpu,
            vendor,
        );
        info!(
            encoder = %encoder_name,
            codec = codec.label(),
            is_async,
            event_driven = async_events.is_some(),
            d3d11_aware,
            integrated_gpu,
            quality_vs_speed = live_q_vs_speed,
            low_latency = live_low_latency,
            mft_provides_output_samples,
            width,
            height,
            fps = settings.fps,
            bitrate_mbps = settings.bitrate_mbps,
            smart_bitrate = settings.smart_bitrate,
            smart_tier = settings.smart_bitrate_quality.label(),
            gop_frames = settings.fps.saturating_mul(u32::from(settings.gop_secs)),
            "initialized Media Foundation hardware video encoder"
        );

        let display_name = if hdr_10bit {
            format!("{encoder_name} (10-bit HDR P010)")
        } else {
            encoder_name
        };

        let input_pool = rc_override.map(|_| {
            Box::new(TrackedInputSurfacePool::new(
                d3d11.device().clone(),
                d3d11.immediate_context().clone(),
                width,
                height,
                if hdr_10bit {
                    DXGI_FORMAT_P010
                } else {
                    DXGI_FORMAT_NV12
                },
                TrackedInputSurfacePool::DEFAULT_MAX_SURFACES,
            ))
        });

        let mf_guard = MfGuard::startup()?;
        rollback.armed = false;
        drop(rollback);

        Ok(Self {
            activate,
            transform,
            event_gen,
            async_events,
            input_pool,
            _device_manager: device_manager,
            encoder_name: display_name,
            codec,
            hdr_10bit,
            width,
            height,
            fps: settings.fps,
            input_stream_id,
            output_stream_id,
            mft_provides_output_samples,
            output_buffer_min_size,
            reusable_out_sample: None,
            pending_input_requests: 0,
            output_queue: VecDeque::new(),
            vps: seq.vps,
            sps: seq.sps,
            pps: seq.pps,
            av1_seq_hdr: seq.av1_seq_hdr,
            rc_acceptance,
            shutdown_done: false,
            _mf_guard: mf_guard,
        })
    }

    /// Return which rate-control properties this MFT confirmed accepting during setup.
    #[must_use]
    pub const fn rate_control_acceptance(&self) -> RateControlAcceptance {
        self.rc_acceptance
    }

    /// Lock-free check whether encoded output packets or MFT output events are waiting to drain.
    #[must_use]
    pub fn has_pending_output(&self) -> bool {
        if !self.output_queue.is_empty() {
            return true;
        }
        if let Some(ref state) = self.async_events {
            state.have_output_count.load(Ordering::Acquire) > 0
                || state.drain_complete_flag.load(Ordering::Acquire)
        } else {
            self.event_gen.is_some()
        }
    }

    fn drain_ready_async_outputs(
        &mut self,
        state: &Arc<AsyncMftEventState>,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<bool, EncodeError> {
        const MAX_PUMP_EVENTS: usize = 256;
        if state.have_output_count.load(Ordering::Acquire) == 0
            && !state.drain_complete_flag.load(Ordering::Acquire)
        {
            return Ok(false);
        }
        for _ in 0..MAX_PUMP_EVENTS {
            if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(EncodeError::Cancelled);
            }
            let take_output = {
                let mut guard = state
                    .inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(err) = guard.fatal_error.clone() {
                    return Err(EncodeError::Win32 {
                        context: "IMFMediaEventGenerator::BeginGetEvent",
                        source: err,
                    });
                }
                if guard.pending_output_events > 0 {
                    guard.pending_output_events -= 1;
                    state.have_output_count.fetch_sub(1, Ordering::AcqRel);
                    true
                } else {
                    false
                }
            };
            if !take_output {
                break;
            }
            let _ = self.pull_one_output_sample()?;
        }
        Ok(state.drain_complete_flag.load(Ordering::Acquire))
    }

    fn pump_async_events_nonblocking(
        &mut self,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<bool, EncodeError> {
        if let Some(state) = self.async_events.clone() {
            return self.drain_ready_async_outputs(&state, cancel_flag);
        }
        const MAX_PUMP_EVENTS: usize = 256;
        let Some(event_gen) = self.event_gen.clone() else {
            return Ok(false);
        };
        let pump_deadline = Instant::now() + Duration::from_millis(250);
        let mut saw_drain_complete = false;
        for _ in 0..MAX_PUMP_EVENTS {
            if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(EncodeError::Cancelled);
            }
            if Instant::now() >= pump_deadline {
                break;
            }
            // SAFETY: Non-blocking poll on async MFT event generator.
            match unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    if self.handle_event(&event)? {
                        saw_drain_complete = true;
                    }
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(source) => {
                    return Err(EncodeError::Win32 {
                        context: "IMFMediaEventGenerator::GetEvent(NO_WAIT)",
                        source,
                    });
                }
            }
        }
        Ok(saw_drain_complete)
    }

    fn wait_and_consume_input_request(
        &mut self,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<(), EncodeError> {
        if let Some(state) = self.async_events.clone() {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    return Err(EncodeError::Cancelled);
                }
                let mut pull_output = false;
                {
                    let mut guard = state
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(err) = guard.fatal_error.clone() {
                        return Err(EncodeError::Win32 {
                            context: "IMFMediaEventGenerator::BeginGetEvent",
                            source: err,
                        });
                    }
                    if guard.pending_input_requests > 0 {
                        guard.pending_input_requests -= 1;
                        return Ok(());
                    }
                    if guard.pending_output_events > 0 {
                        guard.pending_output_events -= 1;
                        state.have_output_count.fetch_sub(1, Ordering::AcqRel);
                        pull_output = true;
                    } else {
                        if guard.closed {
                            return Err(EncodeError::Timeout);
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            return Err(EncodeError::Timeout);
                        }
                        let wait_slice = if cancel_flag.is_some() {
                            rem.min(Duration::from_millis(25))
                        } else {
                            rem
                        };
                        let (_guard, _) = state
                            .cvar
                            .wait_timeout(guard, wait_slice)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                }
                if pull_output {
                    let _ = self.pull_one_output_sample()?;
                }
            }
        }

        let Some(event_gen) = self.event_gen.clone() else {
            return Ok(());
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.pending_input_requests == 0 {
            if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(EncodeError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(EncodeError::Timeout);
            }
            // SAFETY: Fallback non-blocking poll when `BeginGetEvent` is unavailable.
            match unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let _ = self.handle_event(&event)?;
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(source) => {
                    return Err(EncodeError::Win32 {
                        context: "IMFMediaEventGenerator::GetEvent(wait_input)",
                        source,
                    });
                }
            }
        }
        self.pending_input_requests = self.pending_input_requests.saturating_sub(1);
        Ok(())
    }

    fn acquire_tracked_input_slot(
        &mut self,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<usize, EncodeError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(ref mut pool) = self.input_pool
                && let Some(slot_idx) = pool.try_acquire_slot()?
            {
                return Ok(slot_idx);
            }
            if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(EncodeError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(EncodeError::Timeout);
            }
            // Pump pending MFT outputs so the hardware encoder releases retained earlier input
            // samples back into `input_pool`.
            if self.event_gen.is_some() {
                let _ = self.pump_async_events_nonblocking(cancel_flag)?;
            } else {
                while self.pull_one_output_sample()? {}
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Submit one GPU-resident NV12/P010 `ID3D11Texture2D` frame with optional cancellation check.
    ///
    /// On export encoders (`input_pool.is_some()`), copies into an `IMFTrackedSample`-owned pool
    /// slot so async MFTs can retain samples arbitrarily long without overwrite races. On live
    /// daemon capture (`input_pool.is_none()`), wraps the caller's capture ring texture directly
    /// with zero extra VRAM or GPU copy overhead.
    pub fn submit_texture_with_cancel(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        pts_hns: QpcTimestamp,
        duration_hns: i64,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<(), EncodeError> {
        if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(EncodeError::Cancelled);
        }
        if self.event_gen.is_some() {
            self.pump_async_events_nonblocking(cancel_flag)?;
            self.wait_and_consume_input_request(cancel_flag)?;
        }

        let sample = if self.input_pool.is_some() {
            let slot_idx = self.acquire_tracked_input_slot(cancel_flag)?;
            self.input_pool
                .as_ref()
                .expect("checked is_some")
                .copy_and_wrap_tracked_sample(slot_idx, nv12_texture, pts_hns, duration_hns)?
        } else {
            // Zero-copy live daemon path using caller's pre-allocated converter ring texture.
            let sample = unsafe { MFCreateSample() }.map_err(|source| EncodeError::Win32 {
                context: "MFCreateSample(input)",
                source,
            })?;
            attach_dxgi_surface_to_sample(&sample, nv12_texture, pts_hns, duration_hns)?;
            sample
        };

        // SAFETY: `sample` wraps a valid DXGI surface buffer on the device registered in
        // `IMFDXGIDeviceManager`.
        unsafe {
            self.transform
                .ProcessInput(self.input_stream_id, &sample, 0)
                .map_err(|source| EncodeError::Win32 {
                    context: "IMFTransform::ProcessInput",
                    source,
                })?;
        }
        drop(sample);

        if self.event_gen.is_some() {
            self.pump_async_events_nonblocking(cancel_flag)?;
        } else {
            while self.pull_one_output_sample()? {}
        }
        Ok(())
    }

    /// Signal end-of-stream and drain all buffered packets with bounded non-blocking polling and
    /// optional cancellation support.
    pub fn finish_with_cancel(
        &mut self,
        out: &mut Vec<EncodedVideoPacket>,
        cancel_flag: Option<&AtomicBool>,
    ) -> Result<AvcCodecConfig, EncodeError> {
        // SAFETY: Standard Media Foundation end-of-stream and drain sequence.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }

        if let Some(state) = self.async_events.clone() {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut drain_complete = false;
            loop {
                if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    self.shutdown_mft();
                    return Err(EncodeError::Cancelled);
                }
                let mut pull_output = false;
                {
                    let mut guard = state
                        .inner
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(err) = guard.fatal_error.clone() {
                        self.shutdown_mft();
                        return Err(EncodeError::Win32 {
                            context: "IMFMediaEventGenerator::BeginGetEvent(drain)",
                            source: err,
                        });
                    }
                    if guard.pending_output_events > 0 {
                        guard.pending_output_events -= 1;
                        state.have_output_count.fetch_sub(1, Ordering::AcqRel);
                        pull_output = true;
                    } else if guard.drain_complete {
                        drain_complete = true;
                        break;
                    } else if guard.closed {
                        break;
                    } else {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        if rem.is_zero() {
                            break;
                        }
                        let wait_slice = if cancel_flag.is_some() {
                            rem.min(Duration::from_millis(25))
                        } else {
                            rem
                        };
                        let (_guard, _) = state
                            .cvar
                            .wait_timeout(guard, wait_slice)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                }
                if pull_output {
                    let _ = self.pull_one_output_sample()?;
                }
            }
            if !drain_complete {
                self.shutdown_mft();
                return Err(EncodeError::Timeout);
            }
        } else if let Some(event_gen) = self.event_gen.clone() {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut drain_complete = false;
            loop {
                if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
                    self.shutdown_mft();
                    return Err(EncodeError::Cancelled);
                }
                if Instant::now() >= deadline {
                    break;
                }
                // SAFETY: Non-blocking drain poll enforces both cancel and deadline on every loop.
                match unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                    Ok(event) => {
                        if self.handle_event(&event)? {
                            drain_complete = true;
                            break;
                        }
                    }
                    Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(source) => {
                        self.shutdown_mft();
                        return Err(EncodeError::Win32 {
                            context: "IMFMediaEventGenerator::GetEvent(drain)",
                            source,
                        });
                    }
                }
            }
            if !drain_complete {
                self.shutdown_mft();
                return Err(EncodeError::Timeout);
            }
        } else {
            while self.pull_one_output_sample()? {}
        }

        out.extend(self.output_queue.drain(..));

        let need_seq = match self.codec {
            VideoCodec::Av1 => self.av1_seq_hdr.is_none(),
            VideoCodec::H264 | VideoCodec::Hevc => self.sps.is_none() || self.pps.is_none(),
        };
        if need_seq {
            self.refresh_sequence_headers();
        }

        let (sps, pps) = match self.codec {
            VideoCodec::Av1 => {
                if self.av1_seq_hdr.is_none() {
                    return Err(EncodeError::MissingSequenceHeader);
                }
                (Vec::new(), Vec::new())
            }
            VideoCodec::H264 | VideoCodec::Hevc => (
                self.sps.clone().ok_or(EncodeError::MissingSequenceHeader)?,
                self.pps.clone().ok_or(EncodeError::MissingSequenceHeader)?,
            ),
        };

        self.shutdown_mft();

        Ok(AvcCodecConfig {
            width: self.width,
            height: self.height,
            fps: self.fps,
            sps,
            pps,
        })
    }

    fn handle_event(
        &mut self,
        event: &windows::Win32::Media::MediaFoundation::IMFMediaEvent,
    ) -> Result<bool, EncodeError> {
        // SAFETY: `GetType` reads the event's MF_EVENT_TYPE code.
        let ev_type = unsafe { event.GetType() }.map_err(|source| EncodeError::Win32 {
            context: "IMFMediaEvent::GetType",
            source,
        })?;
        if ev_type == METransformNeedInput.0 as u32 {
            self.pending_input_requests += 1;
        } else if ev_type == METransformHaveOutput.0 as u32 {
            self.pull_one_output_sample()?;
        } else if ev_type == METransformDrainComplete.0 as u32 {
            return Ok(true);
        } else {
            debug!(event_type = ev_type, "ignoring auxiliary MFT event");
        }
        Ok(false)
    }

    fn pull_one_output_sample(&mut self) -> Result<bool, EncodeError> {
        for _attempt in 0..3 {
            let allocated_sample = if self.mft_provides_output_samples {
                None
            } else if let Some(sample) = self.reusable_out_sample.take() {
                if let Ok(buf) = unsafe { sample.GetBufferByIndex(0) } {
                    let _ = unsafe { buf.SetCurrentLength(0) };
                }
                Some(sample)
            } else {
                // SAFETY: Allocates one persistent output sample + memory buffer reused across frames.
                let sample = unsafe { MFCreateSample() }.map_err(|source| EncodeError::Win32 {
                    context: "MFCreateSample(output)",
                    source,
                })?;
                let buffer = unsafe { MFCreateMemoryBuffer(self.output_buffer_min_size) }.map_err(
                    |source| EncodeError::Win32 {
                        context: "MFCreateMemoryBuffer",
                        source,
                    },
                )?;
                unsafe { sample.AddBuffer(&buffer) }.map_err(|source| EncodeError::Win32 {
                    context: "IMFSample::AddBuffer(output)",
                    source,
                })?;
                Some(sample)
            };

            let mut output_bufs = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_stream_id,
                pSample: ManuallyDrop::new(allocated_sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0_u32;

            // SAFETY: `output_bufs` points to a valid stack `MFT_OUTPUT_DATA_BUFFER` array.
            let res = unsafe {
                self.transform
                    .ProcessOutput(0, &mut output_bufs, &mut status)
            };

            // Always reclaim `ManuallyDrop` fields so COM objects never leak regardless of return code.
            // SAFETY: Both fields were initialized above and `output_bufs` is dropped right after.
            let sample_opt = unsafe { ManuallyDrop::take(&mut output_bufs[0].pSample) };
            let _events_opt = unsafe { ManuallyDrop::take(&mut output_bufs[0].pEvents) };

            match res {
                Ok(()) => {
                    if let Some(sample) = sample_opt {
                        let ingest = self.ingest_encoded_sample(&sample);
                        if !self.mft_provides_output_samples {
                            self.reusable_out_sample = Some(sample);
                        }
                        ingest?;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    if !self.mft_provides_output_samples {
                        self.reusable_out_sample = sample_opt;
                    }
                    return Ok(false);
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.reusable_out_sample = None;
                    // Re-negotiate output media type when the hardware MFT signals stream change
                    // (common on first keyframe with updated SPS/PPS sequence header), then
                    // immediately loop to pull the waiting output sample.
                    // SAFETY: `GetOutputAvailableType(0)` + `SetOutputType` follows MF stream-change contract.
                    unsafe {
                        if let Ok(new_type) = self
                            .transform
                            .GetOutputAvailableType(self.output_stream_id, 0)
                        {
                            self.transform
                                .SetOutputType(self.output_stream_id, &new_type, 0)
                                .map_err(|source| EncodeError::Win32 {
                                    context: "IMFTransform::SetOutputType(stream_change)",
                                    source,
                                })?;
                        }
                    }
                    if let Ok((provides, min_size)) = query_output_stream_requirements(
                        &self.transform,
                        self.output_stream_id,
                        self.width,
                        self.height,
                    ) {
                        self.mft_provides_output_samples = provides;
                        self.output_buffer_min_size = min_size;
                    }
                    self.refresh_sequence_headers();
                    continue;
                }
                Err(source) => {
                    return Err(EncodeError::Win32 {
                        context: "IMFTransform::ProcessOutput",
                        source,
                    });
                }
            }
        }
        Ok(false)
    }

    fn ingest_encoded_sample(&mut self, sample: &IMFSample) -> Result<(), EncodeError> {
        // SAFETY: Reads immutable compressed sample metadata and locks the contiguous output buffer.
        let pts_hns = unsafe { sample.GetSampleTime() }.unwrap_or(0);
        let duration_hns = unsafe { sample.GetSampleDuration() }
            .unwrap_or(replay_core::HNS_PER_SECOND / i64::from(self.fps.max(1)));
        let dts_hns = unsafe { sample.GetUINT64(&MFSampleExtension_DecodeTimestamp) }
            .map(|v| v as i64)
            .unwrap_or(pts_hns);
        let clean_point =
            unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;

        // Fast path: 99%+ of encoded MFT samples contain exactly 1 buffer, so `GetBufferByIndex(0)`
        // avoids `ConvertToContiguousBuffer`'s extra allocation/copy check on every compressed frame.
        let buffer = match unsafe { sample.GetBufferCount() } {
            Ok(1) => {
                unsafe { sample.GetBufferByIndex(0) }.map_err(|source| EncodeError::Win32 {
                    context: "IMFSample::GetBufferByIndex(0)",
                    source,
                })?
            }
            _ => unsafe { sample.ConvertToContiguousBuffer() }.map_err(|source| {
                EncodeError::Win32 {
                    context: "IMFSample::ConvertToContiguousBuffer",
                    source,
                }
            })?,
        };

        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut current_len = 0_u32;
        // SAFETY: `Lock` returns a valid readable pointer of length `current_len` until `Unlock`.
        unsafe { buffer.Lock(&mut ptr, None, Some(&mut current_len)) }.map_err(|source| {
            EncodeError::Win32 {
                context: "IMFMediaBuffer::Lock",
                source,
            }
        })?;

        let bytes: Arc<[u8]> = if !ptr.is_null() && current_len > 0 {
            // SAFETY: Valid locked buffer slice of `current_len` bytes before `Unlock`.
            let slice = unsafe { std::slice::from_raw_parts(ptr, current_len as usize) };
            Arc::from(slice)
        } else {
            Arc::from([])
        };

        // SAFETY: Always balance `Lock` with `Unlock`.
        unsafe {
            let _ = buffer.Unlock();
        }

        if bytes.is_empty() {
            return Ok(());
        }

        match self.codec {
            VideoCodec::H264 => {
                if self.sps.is_none() || self.pps.is_none() {
                    let (found_sps, found_pps) = extract_sps_pps(&bytes);
                    if self.sps.is_none() {
                        self.sps = found_sps;
                    }
                    if self.pps.is_none() {
                        self.pps = found_pps;
                    }
                }
            }
            VideoCodec::Hevc => {
                if self.vps.is_none() || self.sps.is_none() || self.pps.is_none() {
                    let (found_vps, found_sps, found_pps) = extract_hevc_vps_sps_pps(&bytes);
                    if self.vps.is_none() {
                        self.vps = found_vps;
                    }
                    if self.sps.is_none() {
                        self.sps = found_sps;
                    }
                    if self.pps.is_none() {
                        self.pps = found_pps;
                    }
                }
            }
            VideoCodec::Av1 => {
                if self.av1_seq_hdr.is_none() {
                    self.av1_seq_hdr = extract_av1_sequence_header(&bytes);
                }
            }
        }

        let is_keyframe = clean_point
            || match self.codec {
                VideoCodec::H264 => contains_idr_nal(&bytes),
                VideoCodec::Hevc => contains_hevc_keyframe(&bytes),
                VideoCodec::Av1 => contains_av1_keyframe(&bytes),
            };
        self.output_queue.push_back(EncodedVideoPacket {
            pts_hns: QpcTimestamp::from_hns(pts_hns),
            dts_hns: QpcTimestamp::from_hns(dts_hns),
            duration_hns,
            is_keyframe,
            data: bytes,
        });
        Ok(())
    }

    fn refresh_sequence_headers(&mut self) {
        let hdrs =
            read_sequence_header_from_mft(&self.transform, self.output_stream_id, self.codec);
        if self.vps.is_none() {
            self.vps = hdrs.vps;
        }
        if self.sps.is_none() {
            self.sps = hdrs.sps;
        }
        if self.pps.is_none() {
            self.pps = hdrs.pps;
        }
        if self.av1_seq_hdr.is_none() {
            self.av1_seq_hdr = hdrs.av1_seq_hdr;
        }
    }

    fn shutdown_mft(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        if let Some(ref state) = self.async_events {
            state.mark_stopping_and_detach();
        }
        // SAFETY: Releasing a hardware MFT requires `IMFActivate::ShutdownObject` so NVENC/AMF/QSV
        // hardware encoder sessions are returned cleanly to the driver.
        unsafe {
            let _ = self.activate.ShutdownObject();
        }
    }
}

impl VideoEncoder for MfHardwareVideoEncoder {
    fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    fn video_codec_config(&self) -> Option<VideoCodecConfig> {
        crate::build_video_codec_config(crate::VideoCodecConfigFields {
            codec: self.codec,
            width: self.width,
            height: self.height,
            fps: self.fps,
            hdr_10bit: self.hdr_10bit,
            vps: self.vps.as_deref(),
            sps: self.sps.as_deref(),
            pps: self.pps.as_deref(),
            av1_seq_hdr: self.av1_seq_hdr.as_deref(),
        })
    }

    fn request_keyframe(&mut self) {
        if let Ok(codec) = self.transform.cast::<ICodecAPI>() {
            set_codec_u32(
                &codec,
                &CODECAPI_AVEncVideoForceKeyFrame,
                1,
                "ForceKeyFrame",
            );
        }
    }

    fn submit_texture(
        &mut self,
        nv12_texture: &ID3D11Texture2D,
        pts_hns: QpcTimestamp,
        duration_hns: i64,
    ) -> Result<(), EncodeError> {
        self.submit_texture_with_cancel(nv12_texture, pts_hns, duration_hns, None)
    }

    fn drain_packets(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), EncodeError> {
        if self.event_gen.is_some() {
            self.pump_async_events_nonblocking(None)?;
        } else {
            while self.pull_one_output_sample()? {}
        }
        out.extend(self.output_queue.drain(..));
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<AvcCodecConfig, EncodeError> {
        self.finish_with_cancel(out, None)
    }
}

impl Drop for MfHardwareVideoEncoder {
    fn drop(&mut self) {
        self.shutdown_mft();
    }
}

fn codec_mf_subtype(codec: VideoCodec) -> windows_core::GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

fn attach_dxgi_surface_to_sample(
    sample: &IMFSample,
    texture: &ID3D11Texture2D,
    pts_hns: QpcTimestamp,
    duration_hns: i64,
) -> Result<(), EncodeError> {
    // SAFETY: `texture` lives on the device registered in `IMFDXGIDeviceManager`.
    let surface_buffer =
        unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }.map_err(
            |source| EncodeError::Win32 {
                context: "MFCreateDXGISurfaceBuffer",
                source,
            },
        )?;
    unsafe {
        sample
            .AddBuffer(&surface_buffer)
            .map_err(|source| EncodeError::Win32 {
                context: "IMFSample::AddBuffer(input)",
                source,
            })?;
        sample
            .SetSampleTime(pts_hns.as_hns())
            .map_err(|source| EncodeError::Win32 {
                context: "IMFSample::SetSampleTime",
                source,
            })?;
        sample
            .SetSampleDuration(duration_hns)
            .map_err(|source| EncodeError::Win32 {
                context: "IMFSample::SetSampleDuration",
                source,
            })?;
    }
    Ok(())
}

fn query_output_stream_requirements(
    transform: &IMFTransform,
    output_stream_id: u32,
    width: u32,
    height: u32,
) -> Result<(bool, u32), EncodeError> {
    // SAFETY: Query output stream allocation flags and minimum buffer size from the MFT.
    let info = unsafe { transform.GetOutputStreamInfo(output_stream_id) }.map_err(|source| {
        EncodeError::Win32 {
            context: "IMFTransform::GetOutputStreamInfo",
            source,
        }
    })?;
    let mask =
        (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
    let provides = (info.dwFlags & mask) != 0;
    let floor_bytes = (width.saturating_mul(height) / 2).max(512 * 1024);
    Ok((provides, info.cbSize.max(floor_bytes)))
}

/// Safely take ownership of `MFTEnumEx` / `MFTEnum2` `IMFActivate` pointers and free the COM buffer.
unsafe fn take_mft_activates(
    activates_ptr: *mut Option<IMFActivate>,
    count: u32,
) -> Vec<IMFActivate> {
    if activates_ptr.is_null() || count == 0 {
        if !activates_ptr.is_null() {
            // SAFETY: Allocated by `MFTEnumEx` / `MFTEnum2`.
            unsafe { CoTaskMemFree(Some(activates_ptr.cast())) };
        }
        return Vec::new();
    }
    let mut activates: Vec<IMFActivate> = Vec::with_capacity(count as usize);
    // SAFETY: Caller guarantees `activates_ptr` points to `count` initialized `Option<IMFActivate>`.
    unsafe {
        let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
        for slot in slice {
            if let Some(act) = slot.take() {
                activates.push(act);
            }
        }
        CoTaskMemFree(Some(activates_ptr.cast()));
    }
    activates
}

fn enumerate_hardware_video_mfts(
    codec: VideoCodec,
    input_subtype: Option<windows_core::GUID>,
) -> Result<Vec<IMFActivate>, EncodeError> {
    let input_info = input_subtype.map(|guid_subtype| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: guid_subtype,
    });
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec_mf_subtype(codec),
    };

    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0_u32;

    // SAFETY: `MFTEnumEx` writes a `CoTaskMemAlloc`-allocated array of `count` `IMFActivate` pointers.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            input_info.as_ref().map(std::ptr::from_ref),
            Some(&output_info),
            &mut activates_ptr,
            &mut count,
        )
    }
    .map_err(|source| EncodeError::Win32 {
        context: "MFTEnumEx(HARDWARE VIDEO)",
        source,
    })?;

    // SAFETY: `activates_ptr` and `count` were just populated by `MFTEnumEx`.
    Ok(unsafe { take_mft_activates(activates_ptr, count) })
}

fn enumerate_hardware_video_mfts_for_luid(
    codec: VideoCodec,
    input_subtype: Option<windows_core::GUID>,
    target_luid: u64,
) -> Result<Vec<IMFActivate>, EncodeError> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    // SAFETY: Allocates a 1-entry Media Foundation attribute store for `MFT_ENUM_ADAPTER_LUID`.
    unsafe { MFCreateAttributes(&mut attrs_opt, 1) }.map_err(|source| EncodeError::Win32 {
        context: "MFCreateAttributes(MFT_ENUM_ADAPTER_LUID)",
        source,
    })?;
    let attrs = attrs_opt.ok_or(EncodeError::NoHardwareEncoderFound)?;
    // SAFETY: Sets the target DXGI adapter LUID filter attribute.
    unsafe { attrs.SetUINT64(&MFT_ENUM_ADAPTER_LUID, target_luid) }.map_err(|source| {
        EncodeError::Win32 {
            context: "IMFAttributes::SetUINT64(MFT_ENUM_ADAPTER_LUID)",
            source,
        }
    })?;

    let input_info = input_subtype.map(|guid_subtype| MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: guid_subtype,
    });
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec_mf_subtype(codec),
    };

    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0_u32;

    // SAFETY: `MFTEnum2` writes a `CoTaskMemAlloc`-allocated array of `count` `IMFActivate` pointers
    // filtered to `target_luid`.
    unsafe {
        MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            input_info.as_ref().map(std::ptr::from_ref),
            Some(&output_info),
            &attrs,
            &mut activates_ptr,
            &mut count,
        )
    }
    .map_err(|source| EncodeError::Win32 {
        context: "MFTEnum2(HARDWARE VIDEO)",
        source,
    })?;

    // SAFETY: `activates_ptr` and `count` were just populated by `MFTEnum2`.
    Ok(unsafe { take_mft_activates(activates_ptr, count) })
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct MftCandidateMeta {
    index: usize,
    vendor: HardwareVendor,
    luid: u64,
}

struct RankedMftCandidate {
    activate: IMFActivate,
    friendly_name: String,
    vendor: HardwareVendor,
    luid: u64,
}

/// Filter and rank hardware MFT candidates for a specific D3D11 adapter:
/// 1. Drop MFTs whose known vendor conflicts with the active D3D11 adapter's known vendor so
///    hybrid/Optimus laptops (e.g., Intel UHD display + NVIDIA dGPU) never activate a mismatched
///    vendor MFT (`NVIDIA H.264 Encoder MFT` throwing `0x8000FFFF` on an Intel D3D11 device).
/// 2. Prefer exact `MFT_ENUM_ADAPTER_LUID == target_luid` matches first.
/// 3. Next prefer exact vendor matches over generic `HardwareVendor::Other` entries.
/// 4. Preserve Windows' sorted merit order as the final tie-breaker.
fn rank_mft_candidates(
    candidates: &[MftCandidateMeta],
    target_luid: u64,
    target_vendor: HardwareVendor,
) -> Vec<usize> {
    let mut ranked: Vec<&MftCandidateMeta> = candidates
        .iter()
        .filter(|c| {
            target_vendor == HardwareVendor::Other
                || c.vendor == HardwareVendor::Other
                || c.vendor == target_vendor
        })
        .collect();
    ranked.sort_by_key(|c| {
        let luid_mismatch = !(target_luid != 0 && c.luid == target_luid);
        let vendor_mismatch =
            !(target_vendor != HardwareVendor::Other && c.vendor == target_vendor);
        (luid_mismatch, vendor_mismatch, c.index)
    });
    ranked.into_iter().map(|c| c.index).collect()
}

fn collect_ranked_mft_candidates(
    codec: VideoCodec,
    input_subtype: Option<windows_core::GUID>,
    target_luid: u64,
    target_vendor: HardwareVendor,
    luid_scoped: bool,
) -> Result<Vec<RankedMftCandidate>, EncodeError> {
    let activates = if luid_scoped {
        enumerate_hardware_video_mfts_for_luid(codec, input_subtype, target_luid)?
    } else {
        enumerate_hardware_video_mfts(codec, input_subtype)?
    };
    if activates.is_empty() {
        return Ok(Vec::new());
    }

    let mut entries: Vec<Option<RankedMftCandidate>> = Vec::with_capacity(activates.len());
    let mut metas: Vec<MftCandidateMeta> = Vec::with_capacity(activates.len());
    for (index, activate) in activates.into_iter().enumerate() {
        let friendly_name = read_friendly_name(&activate);
        let vendor = detect_hardware_vendor(&friendly_name);
        // SAFETY: Read-only attribute lookup on `IMFActivate`.
        let luid = unsafe { activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID) }.unwrap_or(0);
        metas.push(MftCandidateMeta {
            index,
            vendor,
            luid,
        });
        entries.push(Some(RankedMftCandidate {
            activate,
            friendly_name,
            vendor,
            luid,
        }));
    }

    let order = rank_mft_candidates(&metas, target_luid, target_vendor);
    let mut out = Vec::with_capacity(order.len());
    for idx in order {
        if let Some(cand) = entries[idx].take() {
            out.push(cand);
        }
    }
    Ok(out)
}

fn read_friendly_name(activate: &IMFActivate) -> String {
    // SAFETY: Standard two-step MF string length + buffer read.
    let Ok(len) = (unsafe { activate.GetStringLength(&MFT_FRIENDLY_NAME_Attribute) }) else {
        return "Unknown Hardware H.264 MFT".into();
    };
    let mut buf = vec![0_u16; (len as usize) + 1];
    if unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, None) }.is_ok() {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        return String::from_utf16_lossy(&buf[..end]).trim().to_string();
    }
    "Unknown Hardware H.264 MFT".into()
}

fn resolve_stream_ids(transform: &IMFTransform) -> Result<(u32, u32), EncodeError> {
    let mut in_ids = [0_u32; 1];
    let mut out_ids = [0_u32; 1];
    // SAFETY: `GetStreamIDs` writes single input/output IDs or returns `E_NOTIMPL` (meaning 0, 0).
    match unsafe { transform.GetStreamIDs(&mut in_ids, &mut out_ids) } {
        Ok(()) => Ok((in_ids[0], out_ids[0])),
        Err(err) if err.code() == E_NOTIMPL => Ok((0, 0)),
        Err(source) => Err(EncodeError::Win32 {
            context: "IMFTransform::GetStreamIDs",
            source,
        }),
    }
}

fn pack_u64(high: u32, low: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

fn build_video_media_type(
    subtype: windows_core::GUID,
    size: (u32, u32),
    fps: u32,
    hdr_10bit: bool,
    include_optional_tags: bool,
    output_params: Option<(u32, u32)>,
    set_context: &'static str,
) -> Result<IMFMediaType, EncodeError> {
    let create_context = if output_params.is_some() {
        "MFCreateMediaType(output)"
    } else {
        "MFCreateMediaType(input)"
    };
    // SAFETY: `MFCreateMediaType` + attribute setters write to an owned `IMFMediaType`.
    let mt = unsafe { MFCreateMediaType() }.map_err(|source| EncodeError::Win32 {
        context: create_context,
        source,
    })?;
    let (primaries, matrix) = if hdr_10bit {
        (
            MFVideoPrimaries_BT2020.0 as u32,
            MFVideoTransferMatrix_BT2020_10.0 as u32,
        )
    } else {
        (
            MFVideoPrimaries_BT709.0 as u32,
            MFVideoTransferMatrix_BT709.0 as u32,
        )
    };
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .and_then(|()| mt.SetGUID(&MF_MT_SUBTYPE, &subtype))
            .and_then(|()| {
                if let Some((bitrate_bps, _)) = output_params {
                    mt.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)
                } else {
                    Ok(())
                }
            })
            .and_then(|()| {
                mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            })
            .and_then(|()| mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(size.0, size.1)))
            .and_then(|()| mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1)))
            .and_then(|()| mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1)))
            .and_then(|()| {
                if let Some((_, profile)) = output_params
                    && (include_optional_tags || hdr_10bit)
                {
                    mt.SetUINT32(&MF_MT_MPEG2_PROFILE, profile)
                } else {
                    Ok(())
                }
            })
            .and_then(|()| {
                if include_optional_tags {
                    mt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, primaries)
                        .and_then(|()| mt.SetUINT32(&MF_MT_YUV_MATRIX, matrix))
                        .and_then(|()| {
                            mt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
                        })
                        .and_then(|()| {
                            let transfer = if hdr_10bit {
                                MFVideoTransFunc_2084.0 as u32
                            } else {
                                MFVideoTransFunc_709.0 as u32
                            };
                            mt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, transfer)
                        })
                } else {
                    Ok(())
                }
            })
    }
    .map_err(|source| EncodeError::Win32 {
        context: set_context,
        source,
    })?;
    Ok(mt)
}

fn build_video_output_type(
    codec: VideoCodec,
    width: u32,
    height: u32,
    settings: &ReplaySettings,
    hdr_10bit: bool,
    include_optional_tags: bool,
    avg_bitrate_bps_override: Option<u32>,
) -> Result<IMFMediaType, EncodeError> {
    let bitrate_bps =
        avg_bitrate_bps_override.unwrap_or_else(|| settings.bitrate_mbps.saturating_mul(1_000_000));
    let profile: u32 = match (codec, hdr_10bit) {
        (VideoCodec::H264, _) => eAVEncH264VProfile_High.0 as u32,
        (VideoCodec::Hevc, true) => eAVEncH265VProfile_Main_420_10.0 as u32,
        (VideoCodec::Hevc, false) => eAVEncH265VProfile_Main_420_8.0 as u32,
        (VideoCodec::Av1, true) => eAVEncAV1VProfile_Main_420_10.0 as u32,
        (VideoCodec::Av1, false) => eAVEncAV1VProfile_Main_420_8.0 as u32,
    };
    build_video_media_type(
        codec_mf_subtype(codec),
        (width, height),
        settings.fps,
        hdr_10bit,
        include_optional_tags,
        Some((bitrate_bps, profile)),
        "IMFMediaType::Set*(video output)",
    )
}

fn build_video_input_type(
    width: u32,
    height: u32,
    fps: u32,
    hdr_10bit: bool,
    include_optional_tags: bool,
) -> Result<IMFMediaType, EncodeError> {
    let (subtype, context) = if hdr_10bit {
        (MFVideoFormat_P010, "IMFMediaType::Set*(P010 input)")
    } else {
        (MFVideoFormat_NV12, "IMFMediaType::Set*(NV12 input)")
    };
    build_video_media_type(
        subtype,
        (width, height),
        fps,
        hdr_10bit,
        include_optional_tags,
        None,
        context,
    )
}

fn variant_u32(val: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: val },
            }),
        },
    }
}

fn variant_bool(val: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: VARIANT_BOOL::from(val),
                },
            }),
        },
    }
}

fn set_codec_u32(codec: &ICodecAPI, key: &windows_core::GUID, val: u32, name: &str) -> bool {
    let v = variant_u32(val);
    // SAFETY: `v` is a scalar `VT_UI4` `VARIANT` with no heap allocations.
    if let Err(err) = unsafe { codec.SetValue(key, &v) } {
        debug!(property = name, value = val, error = %err, "ICodecAPI property unsupported by MFT");
        return false;
    }
    true
}

fn verify_codec_u32(codec: &ICodecAPI, key: &windows_core::GUID, expected: u32) -> bool {
    // SAFETY: `GetValue` returns an owned `VARIANT` which we clear before dropping.
    let Ok(mut got) = (unsafe { codec.GetValue(key) }) else {
        return false;
    };
    let ok = unsafe {
        got.Anonymous.Anonymous.vt == VT_UI4 && got.Anonymous.Anonymous.Anonymous.ulVal == expected
    };
    unsafe {
        let _ = VariantClear(&mut got);
    }
    ok
}

fn set_codec_bool(codec: &ICodecAPI, key: &windows_core::GUID, val: bool, name: &str) -> bool {
    let v = variant_bool(val);
    // SAFETY: `v` is a scalar `VT_BOOL` `VARIANT` with no heap allocations.
    if let Err(err) = unsafe { codec.SetValue(key, &v) } {
        debug!(property = name, value = val, error = %err, "ICodecAPI property unsupported by MFT");
        return false;
    }
    true
}

fn configure_codec_api(
    transform: &IMFTransform,
    settings: &ReplaySettings,
    rc_override: Option<EncodeRateControlOverride>,
    integrated_gpu: bool,
    vendor: HardwareVendor,
) -> RateControlAcceptance {
    let Ok(codec) = transform.cast::<ICodecAPI>() else {
        warn!("hardware MFT does not expose ICodecAPI; using media-type defaults");
        return RateControlAcceptance::default();
    };

    let default_gop = settings
        .fps
        .saturating_mul(u32::from(settings.gop_secs))
        .max(1);
    let gop_frames = rc_override
        .and_then(|ov| (ov.gop_frames > 0).then_some(ov.gop_frames))
        .unwrap_or(default_gop);

    let mut acc = RateControlAcceptance::default();
    if let Some(ov) = rc_override {
        let avg_bps = ov.avg_bitrate_bps.max(100_000);
        let max_bps = if ov.strict_cbr {
            avg_bps
        } else {
            ov.max_bitrate_bps.max(avg_bps)
        };
        let vbv_bytes = (ov.vbv_buffer_bps.max(avg_bps / 4) / 8).max(16_384);
        let rc_mode = if ov.strict_cbr {
            eAVEncCommonRateControlMode_CBR.0 as u32
        } else {
            eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32
        };

        let rc_set = set_codec_u32(
            &codec,
            &CODECAPI_AVEncCommonRateControlMode,
            rc_mode,
            "RateControlMode(Override)",
        );
        acc.rate_control_mode_accepted =
            rc_set && verify_codec_u32(&codec, &CODECAPI_AVEncCommonRateControlMode, rc_mode);
        acc.mean_bitrate_accepted = set_codec_u32(
            &codec,
            &CODECAPI_AVEncCommonMeanBitRate,
            avg_bps,
            "MeanBitRate(Override)",
        );
        acc.max_bitrate_accepted = set_codec_u32(
            &codec,
            &CODECAPI_AVEncCommonMaxBitRate,
            max_bps,
            "MaxBitRate(Override)",
        );
        acc.buffer_size_accepted =
            set_codec_u32(
                &codec,
                &CODECAPI_AVEncCommonBufferSize,
                vbv_bytes,
                "BufferSize(Override)",
            ) && verify_codec_u32(&codec, &CODECAPI_AVEncCommonBufferSize, vbv_bytes);
        // Guarantee zero B-frames so `replay-mux` (`ctts`-free) keeps exact PTS/DTS sync.
        // Only disable LowLatencyMode when the MFT explicitly confirms `DefaultBPictureCount == 0`.
        let b_set = set_codec_u32(
            &codec,
            &CODECAPI_AVEncMPVDefaultBPictureCount,
            0,
            "DefaultBPictureCount(0)",
        );
        acc.zero_b_frames_accepted =
            b_set && verify_codec_u32(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
        let _ = set_codec_u32(&codec, &CODECAPI_AVEncMPVGOPSize, gop_frames, "MPVGOPSize");
        let use_low_latency = !ov.offline_quality || !acc.zero_b_frames_accepted;
        let _ = set_codec_bool(
            &codec,
            &CODECAPI_AVLowLatencyMode,
            use_low_latency,
            "LowLatencyMode",
        );
        return acc;
    }

    let bitrate_bps = settings.bitrate_mbps.saturating_mul(1_000_000);
    let peak_bitrate_bps = settings.effective_peak_bitrate_bps();

    if settings.smart_bitrate {
        // Smart Bitrate: Peak-Constrained VBR boosts busy motion scenes up to 1.5x / 1.7x / 2.0x
        // while keeping calm scenes lean so clip sizes stay predictable.
        if !set_codec_u32(
            &codec,
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32,
            "RateControlMode(PeakConstrainedVBR)",
        ) {
            let _ = set_codec_u32(
                &codec,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_Quality.0 as u32,
                "RateControlMode(Quality)",
            );
        }
        acc.rate_control_mode_accepted = true;
        acc.mean_bitrate_accepted = set_codec_u32(
            &codec,
            &CODECAPI_AVEncCommonMeanBitRate,
            bitrate_bps,
            "MeanBitRate",
        );
        acc.max_bitrate_accepted = set_codec_u32(
            &codec,
            &CODECAPI_AVEncCommonMaxBitRate,
            peak_bitrate_bps,
            "MaxBitRate",
        );
        let _ = set_codec_u32(
            &codec,
            &CODECAPI_AVEncCommonQuality,
            u32::from(settings.smart_bitrate_quality.encoder_quality()),
            "Quality",
        );
        let vbv_bytes = (peak_bitrate_bps.saturating_mul(2) / 8).max(65_536);
        acc.buffer_size_accepted = set_codec_u32(
            &codec,
            &CODECAPI_AVEncCommonBufferSize,
            vbv_bytes,
            "BufferSize(SmartVBR)",
        );
    } else {
        match settings.rate_control {
            RateControlMode::Vbr => {
                acc.rate_control_mode_accepted = set_codec_u32(
                    &codec,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_UnconstrainedVBR.0 as u32,
                    "RateControlMode(VBR)",
                );
                acc.mean_bitrate_accepted = set_codec_u32(
                    &codec,
                    &CODECAPI_AVEncCommonMeanBitRate,
                    bitrate_bps,
                    "MeanBitRate",
                );
                let vbv_bytes = (bitrate_bps.saturating_mul(2) / 8).max(65_536);
                acc.buffer_size_accepted = set_codec_u32(
                    &codec,
                    &CODECAPI_AVEncCommonBufferSize,
                    vbv_bytes,
                    "BufferSize(VBR)",
                );
            }
            RateControlMode::Cbr | RateControlMode::QualityVbr { .. } => {
                acc.rate_control_mode_accepted = set_codec_u32(
                    &codec,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_CBR.0 as u32,
                    "RateControlMode(CBR)",
                );
                acc.mean_bitrate_accepted = set_codec_u32(
                    &codec,
                    &CODECAPI_AVEncCommonMeanBitRate,
                    bitrate_bps,
                    "MeanBitRate",
                );
                let vbv_bytes = (bitrate_bps / 8).max(65_536);
                acc.buffer_size_accepted = set_codec_u32(
                    &codec,
                    &CODECAPI_AVEncCommonBufferSize,
                    vbv_bytes,
                    "BufferSize(CBR)",
                );
            }
        }
    }

    let q_vs_speed = select_live_mft_quality_vs_speed(settings.fps, integrated_gpu);
    let _ = set_codec_u32(
        &codec,
        &CODECAPI_AVEncCommonQualityVsSpeed,
        q_vs_speed,
        "QualityVsSpeed",
    );
    let _ = set_codec_u32(&codec, &CODECAPI_AVEncMPVGOPSize, gop_frames, "MPVGOPSize");
    // Enforce zero B-frames (`ctts`-free lossless trimming) and enable LowLatencyMode on
    // integrated GPUs / AMD AMF MFTs (or whenever `DefaultBPictureCount == 0` is not confirmed)
    // to prevent deep multi-frame lookahead/pre-analysis queues from hogging iGPU 3D/VCN & RAM.
    let b_set = set_codec_u32(
        &codec,
        &CODECAPI_AVEncMPVDefaultBPictureCount,
        0,
        "DefaultBPictureCount(0)",
    );
    acc.zero_b_frames_accepted =
        b_set && verify_codec_u32(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
    let enable_low_latency =
        should_enable_live_mft_low_latency(acc.zero_b_frames_accepted, integrated_gpu, vendor);
    let _ = set_codec_bool(
        &codec,
        &CODECAPI_AVLowLatencyMode,
        enable_low_latency,
        "LowLatencyMode",
    );
    acc
}

#[derive(Default)]
struct SequenceHeaders {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    av1_seq_hdr: Option<Vec<u8>>,
}

fn read_sequence_header_from_mft(
    transform: &IMFTransform,
    output_stream_id: u32,
    codec: VideoCodec,
) -> SequenceHeaders {
    // SAFETY: Read-only query of `MF_MT_MPEG_SEQUENCE_HEADER` blob on current output type.
    let Ok(cur_type) = (unsafe { transform.GetOutputCurrentType(output_stream_id) }) else {
        return SequenceHeaders::default();
    };
    let Ok(blob_len) = (unsafe { cur_type.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }) else {
        return SequenceHeaders::default();
    };
    if blob_len == 0 {
        return SequenceHeaders::default();
    }
    let mut buf = vec![0_u8; blob_len as usize];
    if unsafe { cur_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None) }.is_err() {
        return SequenceHeaders::default();
    }
    match codec {
        VideoCodec::H264 => {
            let (sps, pps) = extract_sps_pps(&buf);
            SequenceHeaders {
                sps,
                pps,
                ..SequenceHeaders::default()
            }
        }
        VideoCodec::Hevc => {
            let (vps, sps, pps) = extract_hevc_vps_sps_pps(&buf);
            SequenceHeaders {
                vps,
                sps,
                pps,
                av1_seq_hdr: None,
            }
        }
        VideoCodec::Av1 => SequenceHeaders {
            av1_seq_hdr: extract_av1_sequence_header(&buf),
            ..SequenceHeaders::default()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_core::HNS_PER_SECOND;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    #[test]
    fn classifies_amd_intel_and_nvidia_encoder_names() {
        assert_eq!(
            detect_hardware_vendor("AMD H.264 Hardware MFT Encoder"),
            HardwareVendor::Amd
        );
        assert_eq!(
            detect_hardware_vendor("Intel® Quick Sync Video H.264 Encoder MFT"),
            HardwareVendor::Intel
        );
        assert_eq!(
            detect_hardware_vendor("NVIDIA H.264 Encoder MFT"),
            HardwareVendor::Nvidia
        );
    }

    #[test]
    fn igpu_and_amd_mft_select_low_overhead_live_presets() {
        let amd_igpu = AdapterInfo {
            index: 0,
            name: "AMD Radeon(TM) Graphics".into(),
            luid: 0x124cb,
            vendor_id: 0x1002,
            device_id: 0x1638,
            dedicated_vram_mb: 495,
            shared_system_mem_mb: 7869,
            driver_version: Some("31.0.21925.1001".into()),
            is_software: false,
            owns_target_output: true,
        };
        let dgpu = AdapterInfo {
            index: 0,
            name: "NVIDIA GeForce RTX 3090".into(),
            luid: 0x15223,
            vendor_id: 0x10DE,
            device_id: 0x2204,
            dedicated_vram_mb: 24326,
            shared_system_mem_mb: 16384,
            driver_version: None,
            is_software: false,
            owns_target_output: true,
        };
        let software = AdapterInfo {
            is_software: true,
            dedicated_vram_mb: 0,
            shared_system_mem_mb: 7869,
            ..amd_igpu.clone()
        };
        assert!(is_integrated_gpu(&amd_igpu));
        assert!(!is_integrated_gpu(&dgpu));
        assert!(!is_integrated_gpu(&software));

        assert_eq!(select_live_mft_quality_vs_speed(60, true), 33);
        assert_eq!(select_live_mft_quality_vs_speed(60, false), 50);
        assert_eq!(select_live_mft_quality_vs_speed(144, false), 45);

        assert!(should_enable_live_mft_low_latency(
            true,
            true,
            HardwareVendor::Intel
        ));
        assert!(should_enable_live_mft_low_latency(
            true,
            false,
            HardwareVendor::Amd
        ));
        assert!(should_enable_live_mft_low_latency(
            false,
            false,
            HardwareVendor::Intel
        ));
        assert!(!should_enable_live_mft_low_latency(
            true,
            false,
            HardwareVendor::Intel
        ));
    }

    #[test]
    fn optimus_mft_ranking_skips_mismatched_vendor_and_prefers_exact_luid() {
        // Hybrid Intel UHD + NVIDIA RTX laptop where `MFTEnumEx` returns NVIDIA MFT first with LUID 0.
        let optimus_list = [
            MftCandidateMeta {
                index: 0,
                vendor: HardwareVendor::Nvidia,
                luid: 0,
            },
            MftCandidateMeta {
                index: 1,
                vendor: HardwareVendor::Intel,
                luid: 0,
            },
            MftCandidateMeta {
                index: 2,
                vendor: HardwareVendor::Intel,
                luid: 0x135dd,
            },
        ];
        // On Intel UHD (`0x135dd`), NVIDIA MFT is excluded and the exact-LUID Intel MFT wins first,
        // with the LUID-0 Intel MFT kept as fallback.
        assert_eq!(
            rank_mft_candidates(&optimus_list, 0x135dd, HardwareVendor::Intel),
            vec![2, 1]
        );
        // When all MFTs report LUID 0, Intel QSV MFTs are still tried in order without NVIDIA.
        let zero_luid_list = [
            MftCandidateMeta {
                index: 0,
                vendor: HardwareVendor::Nvidia,
                luid: 0,
            },
            MftCandidateMeta {
                index: 1,
                vendor: HardwareVendor::Intel,
                luid: 0,
            },
            MftCandidateMeta {
                index: 2,
                vendor: HardwareVendor::Intel,
                luid: 0,
            },
        ];
        assert_eq!(
            rank_mft_candidates(&zero_luid_list, 0x135dd, HardwareVendor::Intel),
            vec![1, 2]
        );
        // On AMD iGPU + NVIDIA dGPU, only AMD (and unknown/generic) MFTs remain eligible.
        let amd_nvidia = [
            MftCandidateMeta {
                index: 0,
                vendor: HardwareVendor::Nvidia,
                luid: 0,
            },
            MftCandidateMeta {
                index: 1,
                vendor: HardwareVendor::Other,
                luid: 0,
            },
            MftCandidateMeta {
                index: 2,
                vendor: HardwareVendor::Amd,
                luid: 0,
            },
        ];
        assert_eq!(
            rank_mft_candidates(&amd_nvidia, 0x124cb, HardwareVendor::Amd),
            vec![2, 1]
        );
        // Unknown adapter vendor preserves all candidates in Windows merit order.
        assert_eq!(
            rank_mft_candidates(&zero_luid_list, 0x9999, HardwareVendor::Other),
            vec![0, 1, 2]
        );

        let intel_adapter = AdapterInfo {
            index: 0,
            name: "Intel(R) UHD Graphics".into(),
            luid: 0x135dd,
            vendor_id: 0x8086,
            device_id: 0x9BC4,
            dedicated_vram_mb: 128,
            shared_system_mem_mb: 12203,
            driver_version: None,
            is_software: false,
            owns_target_output: true,
        };
        assert_eq!(
            HardwareVendor::from_adapter_info(&intel_adapter),
            HardwareVendor::Intel
        );
        assert!(is_integrated_gpu(&intel_adapter));
    }

    #[test]
    fn mf_hardware_mft_parity_path_encodes_h264_and_hevc() {
        let _gpu_guard = crate::GPU_ENCODER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = replay_capture::WinRtGuard::init_mta();
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        let codecs = probe_hardware_video_codecs(d3d11.adapter_info().luid);
        if !codecs.h264 {
            return;
        }
        let width = 1280_u32;
        let height = 720_u32;
        let pixels = vec![128_u8; (width * height * 4) as usize];
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex_opt))
                .expect("CreateTexture2D");
        }
        let bgra = tex_opt.expect("bgra");
        let mut conv = replay_capture::GpuColorConverter::new(&d3d11, width, height, 60)
            .expect("GpuColorConverter");

        let settings = ReplaySettings {
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_mbps: 10,
            smart_bitrate: true,
            ..Default::default()
        };
        let mut enc = MfHardwareVideoEncoder::new(&d3d11, width, height, &settings)
            .expect("MF hardware H.264 MFT init");
        assert!(
            enc.input_pool.is_none(),
            "live daemon MF encoder must not allocate export tracked surface pool (0 B daemon overhead)"
        );
        let dur = HNS_PER_SECOND / 60;
        let mut pkts = Vec::new();
        for i in 0..5_i64 {
            let nv12 = conv
                .convert_bgra_to_nv12_for_frame(&bgra, i as u64)
                .expect("convert NV12");
            enc.submit_texture(&nv12, QpcTimestamp::from_hns(i * dur), dur)
                .expect("submit MF H.264");
            enc.drain_packets(&mut pkts).expect("drain MF H.264");
        }
        let avc = enc.finish(&mut pkts).expect("finish MF H.264");
        assert!(!avc.sps.is_empty());
        assert!(!avc.pps.is_empty());
        assert!(!pkts.is_empty());
        assert!(pkts.iter().any(|p| p.is_keyframe));
    }

    #[test]
    fn tracked_surface_pool_never_reuses_held_samples_until_released() {
        let _gpu_guard = crate::GPU_ENCODER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = replay_capture::WinRtGuard::init_mta();
        let Ok(_mf) = MfGuard::startup() else {
            return;
        };
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        let w = 128_u32;
        let h = 128_u32;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut src_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&desc, None, Some(&mut src_opt))
                .expect("CreateTexture2D(NV12 src)");
        }
        let src_nv12 = src_opt.expect("src nv12");

        // Simulate an async MFT retaining 6 input samples simultaneously (> old 4-slot ring!).
        let mut pool = TrackedInputSurfacePool::new(
            d3d11.device().clone(),
            d3d11.immediate_context().clone(),
            w,
            h,
            DXGI_FORMAT_NV12,
            6,
        );
        let mut held_samples: Vec<IMFSample> = Vec::new();
        let mut leased_slots: Vec<usize> = Vec::new();
        let mut leased_ptrs = std::collections::HashSet::new();

        for i in 0..6_i64 {
            let slot = pool
                .try_acquire_slot()
                .expect("acquire slot")
                .expect("slot available");
            leased_slots.push(slot);
            leased_ptrs.insert(pool.slot_texture_ptr(slot));
            let sample = pool
                .copy_and_wrap_tracked_sample(slot, &src_nv12, QpcTimestamp::from_hns(i * 100), 100)
                .expect("wrap tracked sample");
            held_samples.push(sample);
        }

        // Every held sample must own a distinct D3D11 texture, and pool must refuse reuse while full.
        assert_eq!(pool.allocated_count(), 6);
        assert_eq!(leased_ptrs.len(), 6);
        assert_eq!(pool.free_count(), 0);
        assert!(
            pool.try_acquire_slot()
                .expect("acquire when full")
                .is_none(),
            "pool must never overwrite an in-flight surface while all slots are held"
        );

        // Releasing sample 0 must notify `TrackedSurfaceReturnCallback` and return ONLY slot 0.
        let expected_returned_slot = leased_slots[0];
        drop(held_samples.remove(0));
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while pool.free_count() == 0 && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            pool.free_count(),
            1,
            "MFCreateTrackedSample must invoke allocator callback on sample release"
        );
        let reused = pool
            .try_acquire_slot()
            .expect("reacquire")
            .expect("released slot must be available");
        assert_eq!(reused, expected_returned_slot);
        pool.release_slot_unused(reused);

        // Releasing all remaining held samples returns every slot cleanly.
        held_samples.clear();
        let wait_all = Instant::now() + Duration::from_secs(2);
        while pool.free_count() < 6 && Instant::now() < wait_all {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(pool.free_count(), 6);
    }
}
