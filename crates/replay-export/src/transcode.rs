//! Shared zero-FFmpeg Windows hardware video transcode engine:
//!
//! **DXVA / Media Foundation Decode (hardware DXVA preferred; SDR-only MF CPU decode fallback;
//! PQ HDR strictly requires GPU `P010` + HLSL BT.2390 tone-map)
//! -> Owned Single-Slice GPU Copy (zero 1088-row padding leak)
//! -> Optional HDR `P010` BT.2390 Tone-Map / Optional `FrameCompositor` Hook
//! -> `ID3D11VideoProcessor` Single-Pass Scale (`NV12 -> NV12` or `BGRA -> NV12`)
//! -> Strictly Hardware-Only Direct NVENC (offline P5 HQ 2-pass + AQ) / MF HW MFT H.264 Encode
//!    (CPU software encoding strictly disabled)
//! -> Early-Abort Overshoot Projection -> `replay-mux` Fast-Start MP4 -> Empirical CBR Retry.**

use std::ffi::OsStr;
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use replay_capture::{D3d11Context, GpuColorConverter, YuvOutputFormat};
use replay_core::{EncodedVideoPacket, HNS_PER_SECOND, QpcTimestamp, ReplaySettings, VideoCodec};
use replay_encode::{EncodeError, EncodeRateControlOverride, HardwareVideoEncoder, VideoEncoder};
use replay_mux::{
    Mp4ProbeInfo, PreparedAudioTrack, write_encoded_video_with_prepared_audio_mp4_file,
};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFSample, IMFSourceReader,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_D3D_MANAGER, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
    MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateSourceReaderFromURL,
    MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup, MFVideoFormat_ARGB32,
    MFVideoFormat_NV12, MFVideoFormat_P010, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Variant::VT_I8;
use windows_core::{GUID, Interface, PCWSTR};

use crate::hdr_tonemap::HdrP010ToneMapper;
use crate::planner::{
    FpsDecimator, TranscodePlan, check_early_overshoot_projection, plan_discord_transcode,
    plan_retry_after_overshoot,
};

/// Optional per-frame GPU compositor hook (allows MALD/Aim Trail burn-in or Phase 4 overlays to
/// share the exact same hardware transcode + size-targeted Discord shrink pipeline).
pub trait FrameCompositor {
    /// Modify the SDR `BGRA8` frame texture (`width × height`) in-place on `d3d11` at source
    /// clip timestamp `source_pts_secs`.
    fn composite_bgra(
        &mut self,
        d3d11: &D3d11Context,
        bgra_tex: &ID3D11Texture2D,
        width: u32,
        height: u32,
        source_pts_secs: f64,
        frame_index: u64,
    ) -> Result<(), String>;
}

/// Summary of a completed hardware-shrunk MP4 transcode pass.
#[derive(Clone, Debug)]
pub struct HardwareShrinkSummary {
    pub bytes_written: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub avg_bitrate_bps: u32,
    pub encoder_name: String,
    pub attempts: u32,
    pub hdr_tonemapped: bool,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DecodePixelMode {
    DxvaP010,
    DxvaNv12,
    DxvaBgra,
    SwBgra,
}

enum PassResult {
    Completed {
        bytes_written: u64,
        encoder_name: String,
        hdr_tonemapped: bool,
        mf_rc_unverified: bool,
    },
    EarlyOvershoot {
        projected_total_bytes: u64,
    },
    NeedBgraFallback,
    NeedLowLatencyFallback,
}

/// Hardware-transcode `src_path[start_secs..end_secs]` to an H.264 MP4 strictly under `max_mb`
/// using pre-prepared `audio_tracks`, verifying on-disk file size and retrying in strict CBR
/// (up to 2 retries) if VBR overshoots.
#[allow(clippy::too_many_arguments)]
pub fn transcode_mp4_to_size_cap(
    src_path: &Path,
    out_path: &Path,
    probe: &Mp4ProbeInfo,
    start_secs: f64,
    end_secs: f64,
    audio_tracks: &[PreparedAudioTrack],
    audio_payload_bytes: u64,
    max_mb: u32,
    mut compositor: Option<&mut dyn FrameCompositor>,
    progress_pct: &AtomicU32,
    cancel_flag: &AtomicBool,
) -> Result<HardwareShrinkSummary, String> {
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("Export cancelled.".into());
    }

    let span_secs = (end_secs - start_secs).max(0.5);
    let has_audio = !audio_tracks.is_empty();
    let mut plan = plan_discord_transcode(
        probe.width,
        probe.height,
        probe.fps,
        &probe.video_fourcc,
        probe.video_bitrate_bps,
        span_secs,
        audio_payload_bytes,
        has_audio,
        max_mb,
        1.0,
        false,
    )
    .map_err(|e| {
        let max_m = (e.max_supported_secs / 60.0).floor() as u32;
        let max_s = (e.max_supported_secs % 60.0).round() as u32;
        format!(
            "Clip is too long ({:.1}s) to fit under {} MB (max ~{max_m}:{max_s:02}) — trim it shorter or choose a higher size cap.",
            e.duration_secs, e.max_mb
        )
    })?;

    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_inited = com_hr.is_ok();
    if com_hr.is_err() && com_hr != RPC_E_CHANGED_MODE {
        return Err(format!("CoInitializeEx(transcode): {com_hr:?}"));
    }
    if let Err(err) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) } {
        if com_inited {
            unsafe { CoUninitialize() };
        }
        return Err(format!("MFStartup(transcode): {err}"));
    }

    let result = (|| -> Result<HardwareShrinkSummary, String> {
        let d3d11 = D3d11Context::new_for_monitor(None).map_err(|e| format!("D3D11 init: {e}"))?;
        let mut last_actual_bytes = 0_u64;
        let mut force_bgra_fallback = false;
        let mut force_low_latency = false;

        for attempt in 1..=3_u32 {
            if cancel_flag.load(Ordering::Relaxed) {
                return Err("Export cancelled.".into());
            }
            let pass_res = loop {
                let res = run_single_transcode_pass(
                    &d3d11,
                    src_path,
                    out_path,
                    probe,
                    start_secs,
                    end_secs,
                    span_secs,
                    audio_tracks,
                    audio_payload_bytes,
                    &plan,
                    compositor.as_deref_mut(),
                    attempt,
                    force_bgra_fallback,
                    force_low_latency,
                    progress_pct,
                    cancel_flag,
                )?;
                match res {
                    PassResult::NeedBgraFallback if !force_bgra_fallback => {
                        force_bgra_fallback = true;
                    }
                    PassResult::NeedLowLatencyFallback if !force_low_latency => {
                        force_low_latency = true;
                        let _ = std::fs::remove_file(out_path);
                    }
                    other => break other,
                }
            };

            match pass_res {
                PassResult::NeedBgraFallback => {
                    return Err("Decoder did not produce readable video frames".into());
                }
                PassResult::NeedLowLatencyFallback => {
                    return Err(
                        "Hardware encoder emitted out-of-order B-frame timestamps even in low-latency mode"
                            .into(),
                    );
                }
                PassResult::Completed {
                    bytes_written,
                    encoder_name,
                    hdr_tonemapped,
                    mf_rc_unverified,
                } => {
                    // Always check actual on-disk file size, not just the muxer's counter.
                    let disk_bytes = std::fs::metadata(out_path)
                        .map(|m| m.len())
                        .unwrap_or(bytes_written);
                    last_actual_bytes = disk_bytes;
                    if disk_bytes <= plan.hard_cap_bytes {
                        info!(
                            src = %src_path.display(),
                            out = %out_path.display(),
                            disk_bytes,
                            hard_cap = plan.hard_cap_bytes,
                            res = format!("{}x{}@{}", plan.width, plan.height, plan.fps),
                            avg_kbps = plan.avg_bitrate_bps / 1_000,
                            attempt,
                            encoder = %encoder_name,
                            hdr_tonemapped,
                            "hardware shrink landed strictly under Discord cap"
                        );
                        return Ok(HardwareShrinkSummary {
                            bytes_written: disk_bytes,
                            width: plan.width,
                            height: plan.height,
                            fps: plan.fps,
                            avg_bitrate_bps: plan.avg_bitrate_bps,
                            encoder_name,
                            attempts: attempt,
                            hdr_tonemapped,
                        });
                    }

                    warn!(
                        attempt,
                        disk_bytes,
                        hard_cap = plan.hard_cap_bytes,
                        prev_kbps = plan.avg_bitrate_bps / 1_000,
                        mf_rc_unverified,
                        "hardware shrink overshot cap; computing strict-CBR retry"
                    );
                    let _ = std::fs::remove_file(out_path);
                    if attempt == 3 {
                        break;
                    }
                    let adjusted_bytes = if mf_rc_unverified {
                        ((disk_bytes as f64) * 1.04).round() as u64
                    } else {
                        disk_bytes
                    };
                    plan = plan_retry_after_overshoot(
                        &plan,
                        probe.width,
                        probe.height,
                        probe.fps,
                        adjusted_bytes,
                        audio_payload_bytes,
                        span_secs,
                        has_audio,
                        max_mb,
                    )
                    .map_err(|e| {
                        let max_m = (e.max_supported_secs / 60.0).floor() as u32;
                        let max_s = (e.max_supported_secs % 60.0).round() as u32;
                        format!(
                            "Clip cannot fit under {} MB even after strict-CBR retry (max ~{max_m}:{max_s:02}) — trim shorter or choose a larger cap.",
                            e.max_mb
                        )
                    })?;
                }
                PassResult::EarlyOvershoot {
                    projected_total_bytes,
                } => {
                    warn!(
                        attempt,
                        projected_total_bytes,
                        hard_cap = plan.hard_cap_bytes,
                        "early overshoot projection triggered; restarting in strict CBR"
                    );
                    last_actual_bytes = projected_total_bytes;
                    let _ = std::fs::remove_file(out_path);
                    if attempt == 3 {
                        break;
                    }
                    plan = plan_retry_after_overshoot(
                        &plan,
                        probe.width,
                        probe.height,
                        probe.fps,
                        projected_total_bytes,
                        audio_payload_bytes,
                        span_secs,
                        has_audio,
                        max_mb,
                    )
                    .map_err(|e| {
                        format!(
                            "Clip is too long to fit under {} MB cleanly — trim shorter or pick a larger cap.",
                            e.max_mb
                        )
                    })?;
                }
            }
        }

        let _ = std::fs::remove_file(out_path);
        Err(format!(
            "Could not shrink clip strictly under {} MB (best attempt {:.2} MB) — trim slightly shorter or select a higher cap.",
            max_mb,
            last_actual_bytes as f64 / 1_000_000.0
        ))
    })();

    unsafe {
        let _ = MFShutdown();
        if com_inited {
            CoUninitialize();
        }
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn run_single_transcode_pass<'a, 'b>(
    d3d11: &D3d11Context,
    src_path: &Path,
    out_path: &Path,
    probe: &Mp4ProbeInfo,
    start_secs: f64,
    end_secs: f64,
    span_secs: f64,
    audio_tracks: &[PreparedAudioTrack],
    audio_payload_bytes: u64,
    plan: &TranscodePlan,
    mut compositor: Option<&'a mut (dyn FrameCompositor + 'b)>,
    attempt: u32,
    force_bgra_fallback: bool,
    force_low_latency: bool,
    progress_pct: &AtomicU32,
    cancel_flag: &AtomicBool,
) -> Result<PassResult, String> {
    let wide_src: Vec<u16> = OsStr::new(src_path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let needs_bgra_for_compositor = compositor.is_some();
    let prefer_hdr_p010 = probe.is_pq_hdr();

    let (reader, _dxgi_mgr, decode_mode) = open_transcode_source_reader(
        &wide_src,
        d3d11,
        prefer_hdr_p010,
        needs_bgra_for_compositor || force_bgra_fallback,
    )?;
    let vid_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    let (raw_w, raw_h, mut stride) = read_video_geometry(&reader, vid_idx)?;
    let mut coded_h = raw_h;
    // Use exact display size from MP4 `moov` when smaller than coded/padded decoder size (e.g. 1080 vs 1088).
    let mut src_w = if probe.width >= 2 && probe.width < raw_w {
        probe.width
    } else {
        raw_w
    };
    let mut src_h = if probe.height >= 2 && probe.height < raw_h {
        probe.height
    } else {
        raw_h
    };
    let copy_w = (src_w & !1).max(2);
    let copy_h = (src_h & !1).max(2);

    // Seek to the preceding keyframe before `start_secs` and drop frames until exact `start_secs`.
    if start_secs > 0.05 {
        let seek_hns = (start_secs * HNS_PER_SECOND as f64).round() as i64;
        let _ = seek_reader_hns(&reader, seek_hns);
    }

    let enc_settings = ReplaySettings {
        fps: plan.fps.clamp(15, 120),
        bitrate_mbps: plan.avg_bitrate_bps.div_ceil(1_000_000).clamp(1, 200),
        codec: VideoCodec::H264,
        hdr_10bit: false,
        smart_bitrate: !plan.strict_cbr,
        ..ReplaySettings::default()
    };
    let rc_override = EncodeRateControlOverride {
        avg_bitrate_bps: plan.avg_bitrate_bps,
        max_bitrate_bps: plan.max_bitrate_bps,
        vbv_buffer_bps: plan.vbv_buffer_bps,
        gop_frames: plan.gop_frames,
        strict_cbr: plan.strict_cbr,
        offline_quality: !force_low_latency,
    };

    let want_direct_bgra = (decode_mode == DecodePixelMode::DxvaP010
        || needs_bgra_for_compositor
        || decode_mode == DecodePixelMode::DxvaBgra
        || decode_mode == DecodePixelMode::SwBgra)
        && (decode_mode == DecodePixelMode::DxvaP010
            || (copy_w == plan.width && copy_h == plan.height));

    let mut encoder = HardwareVideoEncoder::new_with_rate_control(
        d3d11,
        plan.width,
        plan.height,
        want_direct_bgra,
        &enc_settings,
        Some(rc_override),
    )
    .map_err(|e| format!("Hardware H.264 encoder init: {e}"))?;
    let encoder_name = encoder.encoder_name().to_string();
    let rc_acc = encoder.rate_control_acceptance();
    let mf_rc_unverified = !encoder.is_direct_nvenc()
        && (!rc_acc.buffer_size_accepted || !rc_acc.rate_control_mode_accepted);
    // Both Direct NVENC (synchronous) and `MfHardwareVideoEncoder` (which copies into its own
    // `IMFTrackedSample`-managed pool inside `submit_texture_cancelable`) safely consume a single
    // caller-owned scratch surface without async MFT overwrite races.
    let ring_slots = 1_usize;

    // Set up optional HDR P010 -> SDR BGRA tone-mapper (renders directly at target `plan.width × plan.height`).
    // `open_transcode_source_reader` already guarantees `DecodePixelMode::DxvaP010` when
    // `probe.is_pq_hdr()` is true, refusing un-tonemapped SDR fallbacks.
    let hdr_tonemapper = if probe.is_pq_hdr() {
        Some(
            HdrP010ToneMapper::new(d3d11, copy_w, copy_h, plan.width, plan.height).map_err(
                |err| {
                    format!(
                        "10-bit PQ HDR GPU tone-mapper initialization failed ({err}); refusing to export washed-out un-tonemapped SDR."
                    )
                },
            )?,
        )
    } else {
        None
    };

    // Set up GPU scaler/converter (`ID3D11VideoProcessor`) when scaling or converting BGRA -> NV12.
    let (conv_in_w, conv_in_h) = if hdr_tonemapper.is_some() {
        (plan.width, plan.height)
    } else {
        (copy_w, copy_h)
    };
    let need_scaler = match decode_mode {
        DecodePixelMode::DxvaNv12 => copy_w != plan.width || copy_h != plan.height,
        DecodePixelMode::DxvaP010 => !encoder.accepts_bgra_directly(),
        DecodePixelMode::DxvaBgra | DecodePixelMode::SwBgra => {
            copy_w != plan.width || copy_h != plan.height || !encoder.accepts_bgra_directly()
        }
    };
    let mut converter = if need_scaler {
        Some(
            GpuColorConverter::new_scaled_with_format(
                d3d11,
                conv_in_w,
                conv_in_h,
                plan.width,
                plan.height,
                plan.fps,
                ring_slots,
                YuvOutputFormat::Nv12,
            )
            .map_err(|e| format!("GPU VideoProcessor scaler init: {e}"))?,
        )
    } else {
        None
    };

    // Verify GPU VideoProcessor accepts `NV12` input before attempting direct NV12->NV12 scaling.
    if decode_mode == DecodePixelMode::DxvaNv12
        && let Some(ref conv) = converter
        && !conv.supports_input_format(DXGI_FORMAT_NV12)
    {
        debug!("GPU VideoProcessor does not advertise NV12 input; falling back to BGRA decode");
        return Ok(PassResult::NeedBgraFallback);
    }

    // Owned single-slice GPU copy textures (eliminates DXVA Texture2DArray slice/padding bugs).
    // Async Media Foundation surface ownership is guaranteed inside `MfHardwareVideoEncoder`
    // via `MFCreateTrackedSample` + `IMFTrackedSample::SetAllocator` release notifications.
    let owned_nv12: Option<ID3D11Texture2D> = if decode_mode == DecodePixelMode::DxvaNv12 {
        Some(create_owned_gpu_tex(
            d3d11,
            copy_w,
            copy_h,
            DXGI_FORMAT_NV12,
        )?)
    } else {
        None
    };
    // Skip allocating `owned_bgra` on the HDR `DxvaP010` path because `hdr_tonemapper` owns
    // its rendered SDR `BGRA8` output surface (even when a `FrameCompositor` is active).
    let owned_bgra: Option<ID3D11Texture2D> = if hdr_tonemapper.is_none()
        && (decode_mode == DecodePixelMode::DxvaBgra
            || decode_mode == DecodePixelMode::SwBgra
            || needs_bgra_for_compositor)
    {
        Some(create_owned_gpu_tex(
            d3d11,
            copy_w,
            copy_h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        )?)
    } else {
        None
    };

    let mut decimator = FpsDecimator::new(probe.fps, plan.fps);
    let mut sw_bgra_buf: Vec<u8> = Vec::new();
    let mut encoded_packets: Vec<EncodedVideoPacket> =
        Vec::with_capacity((span_secs * f64::from(plan.fps)).ceil() as usize + 16);
    let mut scratch: Vec<EncodedVideoPacket> = Vec::with_capacity(8);
    let mut encoded_video_bytes = 0_u64;
    let mut frame_index = 0_u64;
    // Anchor output PTS to requested `start_secs` (not the first decoded frame) so audio prepared
    // from `start_secs` never drifts ahead of video on VFR captures or post-seek gaps.
    let base_pts_hns = (start_secs * HNS_PER_SECOND as f64).round() as i64;
    let mut last_submitted_rel_hns: Option<i64> = None;
    let mut last_output_pts_hns: Option<i64> = None;
    let nominal_dur_hns = (HNS_PER_SECOND / i64::from(plan.fps.max(1))).max(1);
    let mut hdr_tonemapped_any = false;
    // Retain only the immediately-preceding pre-roll frame before `start_secs` so if a hardware
    // trim starts inside a VFR gap (`first_rel_hns > 15 ms`), we emit the frame visibly on screen
    // at `t = 0` and place the first in-range frame at its exact `first_rel_hns` offset (0-ms A/V sync!).
    let mut pending_preroll: Option<(IMFSample, f64)> = None;

    // Encode one decoded sample at `rel_hns` (returning `Ok(Some(early_result))` to abort pass).
    let mut submit_decoded_sample = |sample: &IMFSample,
                                     rel_hns: i64,
                                     pts_secs: f64,
                                     src_w: u32,
                                     src_h: u32,
                                     coded_h: u32,
                                     stride: i32,
                                     frame_index: &mut u64,
                                     encoded_video_bytes: &mut u64|
     -> Result<Option<PassResult>, String> {
        let cur_frame = *frame_index;
        // Prepare GPU frame texture for this frame (strictly copying display box `[0..copy_w, 0..copy_h]`).
        let submit_tex: ID3D11Texture2D = if let Some(ref tm) = hdr_tonemapper {
            copy_p010_hdr_sample_or_err(
                sample,
                d3d11,
                tm.p010_input_texture(),
                copy_w,
                copy_h,
                cur_frame,
            )?;
            hdr_tonemapped_any = true;
            let sdr_bgra = tm.tonemap_to_bgra(d3d11);
            if let Some(ref mut comp) = compositor {
                comp.composite_bgra(
                    d3d11,
                    &sdr_bgra,
                    plan.width,
                    plan.height,
                    pts_secs,
                    cur_frame,
                )?;
            }
            if let Some(ref mut conv) = converter {
                conv.convert_bgra_to_nv12_for_frame(&sdr_bgra, cur_frame)
                    .map_err(|e| format!("GPU HDR->SDR NV12 convert: {e}"))?
            } else {
                sdr_bgra
            }
        } else if let Some(ref nv12_dst) = owned_nv12 {
            if !try_gpu_copy_sample_slice(sample, d3d11, nv12_dst, DXGI_FORMAT_NV12, copy_w, copy_h)
            {
                debug!(
                    frame = cur_frame,
                    "DXVA NV12 sample lacked readable GPU texture; restarting pass via BGRA fallback"
                );
                return Ok(Some(PassResult::NeedBgraFallback));
            }
            if let Some(ref mut conv) = converter {
                conv.convert_bgra_to_nv12_for_frame(nv12_dst, cur_frame)
                    .map_err(|e| format!("GPU NV12->NV12 scale: {e}"))?
            } else {
                nv12_dst.clone()
            }
        } else if let Some(ref bgra_dst) = owned_bgra {
            copy_bgra_sample_or_err(
                sample,
                d3d11,
                bgra_dst,
                src_w,
                src_h,
                coded_h,
                stride,
                copy_w,
                copy_h,
                &mut sw_bgra_buf,
                cur_frame,
            )?;
            if let Some(ref mut comp) = compositor {
                comp.composite_bgra(d3d11, bgra_dst, copy_w, copy_h, pts_secs, cur_frame)?;
            }
            if let Some(ref mut conv) = converter {
                conv.convert_bgra_to_nv12_for_frame(bgra_dst, cur_frame)
                    .map_err(|e| format!("GPU BGRA->NV12 convert/scale: {e}"))?
            } else {
                bgra_dst.clone()
            }
        } else {
            return Err("No active GPU frame texture configured".into());
        };

        encoder
            .submit_texture_cancelable(
                &submit_tex,
                QpcTimestamp::from_hns(rel_hns),
                nominal_dur_hns,
                cancel_flag,
            )
            .map_err(|e| match e {
                EncodeError::Cancelled => "Export cancelled.".to_string(),
                other => format!("HW encode submit: {other}"),
            })?;
        scratch.clear();
        encoder
            .drain_packets(&mut scratch)
            .map_err(|e| format!("HW encode drain: {e}"))?;
        for pkt in &scratch {
            let p_hns = pkt.pts_hns.as_hns();
            if !encoder.is_direct_nvenc()
                && let Some(prev_pts) = last_output_pts_hns
                && p_hns < prev_pts
            {
                warn!(
                    prev_pts,
                    cur_pts = p_hns,
                    encoder = %encoder_name,
                    "MF hardware encoder emitted out-of-order B-frame timestamps; retrying in low-latency mode"
                );
                return Ok(Some(PassResult::NeedLowLatencyFallback));
            }
            last_output_pts_hns = Some(p_hns);
            *encoded_video_bytes = encoded_video_bytes.saturating_add(pkt.data.len() as u64);
        }
        encoded_packets.append(&mut scratch);
        *frame_index += 1;
        Ok(None)
    };

    loop {
        if cancel_flag.load(Ordering::Relaxed) {
            return Err("Export cancelled.".into());
        }

        let mut flags = 0_u32;
        let mut ts_hns = 0_i64;
        let mut sample_opt: Option<IMFSample> = None;
        unsafe {
            reader
                .ReadSample(
                    vid_idx,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts_hns),
                    Some(&mut sample_opt),
                )
                .map_err(|e| format!("ReadSample(transcode): {e}"))?;
        }
        if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0
            && let Ok((nw, nh, ns)) = read_video_geometry(&reader, vid_idx)
        {
            coded_h = nh;
            src_w = nw.min(probe.width.max(2));
            src_h = nh.min(probe.height.max(2));
            stride = ns;
        }
        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            continue;
        };

        let pts_secs = ts_hns as f64 / HNS_PER_SECOND as f64;
        // Drop pre-roll frames decoded between the preceding keyframe and exact `start_secs`,
        // holding only the most recent pre-roll frame in case `start_secs` falls in a VFR gap.
        if pts_secs + 0.004 < start_secs {
            if frame_index == 0 {
                pending_preroll = Some((sample, pts_secs));
            }
            continue;
        }
        // Strict exclusive OUT boundary: never include a frame beginning at or after `end_secs`.
        if pts_secs >= end_secs - 0.0005 {
            break;
        }

        let mut rel_hns = ts_hns.saturating_sub(base_pts_hns).max(0);
        // If this is the very first in-range frame and it lands after a VFR gap (> 15 ms),
        // emit the held pre-roll frame at `rel_hns = 0` so the frame on screen at `start_secs`
        // bridges the gap and `sample` presents at its exact `rel_hns` in 0-ms A/V sync.
        if frame_index == 0
            && let Some((preroll_sample, _)) = pending_preroll.take()
            && rel_hns > nominal_dur_hns.max(150_000)
            && decimator.should_emit(0)
        {
            last_submitted_rel_hns = Some(0);
            if let Some(early) = submit_decoded_sample(
                &preroll_sample,
                0,
                start_secs,
                src_w,
                src_h,
                coded_h,
                stride,
                &mut frame_index,
                &mut encoded_video_bytes,
            )? {
                return Ok(early);
            }
        }
        if let Some(prev) = last_submitted_rel_hns
            && rel_hns <= prev
        {
            rel_hns = prev + 1;
        }
        if !decimator.should_emit(rel_hns) {
            continue;
        }
        last_submitted_rel_hns = Some(rel_hns);

        if let Some(early) = submit_decoded_sample(
            &sample,
            rel_hns,
            pts_secs,
            src_w,
            src_h,
            coded_h,
            stride,
            &mut frame_index,
            &mut encoded_video_bytes,
        )? {
            return Ok(early);
        }

        let elapsed_secs = (pts_secs - start_secs).max(0.0);

        // Early-abort check on Pass 1/2: if projected final file size exceeds hard cap by > 2%
        // after 30% of frames, abort this pass immediately and restart in strict CBR.
        if attempt < 3
            && frame_index.is_multiple_of(15)
            && let Some(projected_total_bytes) = check_early_overshoot_projection(
                elapsed_secs,
                span_secs,
                encoded_video_bytes,
                audio_payload_bytes,
                plan.estimated_overhead_bytes,
                plan.hard_cap_bytes,
            )
        {
            return Ok(PassResult::EarlyOvershoot {
                projected_total_bytes,
            });
        }

        let pct = 12 + ((elapsed_secs / span_secs).clamp(0.0, 1.0) * 80.0) as u32;
        progress_pct.fetch_max(pct.min(92), Ordering::Relaxed);
    }

    // If the entire `[start_secs .. end_secs]` selection landed inside a VFR gap after a real
    // pre-roll frame (no new frames arrived before `end_secs`), emit that held pre-roll frame at
    // `rel_hns = 0` so static VFR segments export cleanly instead of failing with 0 frames.
    if frame_index == 0
        && let Some((preroll_sample, _)) = pending_preroll.take()
        && let Some(early) = submit_decoded_sample(
            &preroll_sample,
            0,
            start_secs,
            src_w,
            src_h,
            coded_h,
            stride,
            &mut frame_index,
            &mut encoded_video_bytes,
        )?
    {
        return Ok(early);
    }

    drop(submit_decoded_sample);
    drop(pending_preroll);

    if cancel_flag.load(Ordering::Relaxed) {
        return Err("Export cancelled.".into());
    }
    if frame_index == 0 {
        return Err("No video frames decoded in selected clip range".into());
    }

    scratch.clear();
    let fallback_avc = encoder
        .finish_cancelable(&mut scratch, cancel_flag)
        .map_err(|e| match e {
            EncodeError::Cancelled => "Export cancelled.".to_string(),
            other => format!("HW encode finish: {other}"),
        })?;
    for pkt in &scratch {
        let p_hns = pkt.pts_hns.as_hns();
        if !encoder.is_direct_nvenc()
            && let Some(prev_pts) = last_output_pts_hns
            && p_hns < prev_pts
        {
            warn!(
                prev_pts,
                cur_pts = p_hns,
                encoder = %encoder_name,
                "MF hardware encoder emitted out-of-order B-frame timestamps during finish; retrying in low-latency mode"
            );
            return Ok(PassResult::NeedLowLatencyFallback);
        }
        last_output_pts_hns = Some(p_hns);
    }
    encoded_packets.append(&mut scratch);

    // Extend (or cap) the final emitted frame's duration so it covers the exact remaining
    // selection window `[last_pts .. span_hns]` — preserving full coverage for both single-frame
    // gap-only and multi-frame gap-ending VFR cuts without ever leaking past OUT.
    let span_hns = ((end_secs - start_secs).max(0.05) * HNS_PER_SECOND as f64).round() as i64;
    if let Some(last) = encoded_packets.last_mut() {
        let remaining_hns = span_hns.saturating_sub(last.pts_hns.as_hns());
        last.duration_hns = if remaining_hns > 0 {
            remaining_hns.max(10_000)
        } else {
            10_000
        };
    }
    let video_cfg = encoder
        .video_codec_config()
        .unwrap_or(replay_core::VideoCodecConfig::Avc(fallback_avc));

    progress_pct.fetch_max(95, Ordering::Relaxed);
    if cancel_flag.load(Ordering::Relaxed) {
        return Err("Export cancelled.".into());
    }

    let summary = write_encoded_video_with_prepared_audio_mp4_file(
        out_path,
        &video_cfg,
        &encoded_packets,
        audio_tracks,
    )
    .map_err(|e| format!("MP4 mux failed: {e}"))?;

    Ok(PassResult::Completed {
        bytes_written: summary.bytes_written,
        encoder_name,
        hdr_tonemapped: hdr_tonemapped_any,
        mf_rc_unverified,
    })
}

fn create_owned_gpu_tex(
    d3d11: &D3d11Context,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D, String> {
    let bind_flags = if format == DXGI_FORMAT_B8G8R8A8_UNORM {
        (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32
    } else {
        // NV12 textures used as VideoProcessor input / NVENC input need default usage (0 or SRV).
        0
    };
    let desc = D3D11_TEXTURE2D_DESC {
        Width: (width & !1).max(2),
        Height: (height & !1).max(2),
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind_flags,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut opt: Option<ID3D11Texture2D> = None;
    unsafe { d3d11.device().CreateTexture2D(&desc, None, Some(&mut opt)) }
        .map_err(|e| format!("CreateTexture2D({format:?} {width}x{height}): {e}"))?;
    opt.ok_or_else(|| "null owned GPU texture".to_string())
}

/// Copy a DXVA `P010` HDR sample slice onto `dst_tex`, returning an explicit error on ANY frame
/// (`frame_index == 0` OR mid-stream `frame_index > 0`) rather than silently dropping HDR frames.
fn copy_p010_hdr_sample_or_err(
    sample: &IMFSample,
    d3d11: &D3d11Context,
    dst_tex: &ID3D11Texture2D,
    copy_w: u32,
    copy_h: u32,
    frame_index: u64,
) -> Result<(), String> {
    if try_gpu_copy_sample_slice(sample, d3d11, dst_tex, DXGI_FORMAT_P010, copy_w, copy_h) {
        Ok(())
    } else {
        Err(format!(
            "DXVA P010 HDR frame {frame_index} lacked a readable GPU texture; refusing to export truncated or un-tonemapped HDR video."
        ))
    }
}

/// Extract a DXVA GPU surface from `sample`, read its exact `GetSubresourceIndex()` slice, and
/// copy the even-aligned display box `[0..copy_w, 0..copy_h]` into our owned single-slice texture.
pub fn try_gpu_copy_sample_slice(
    sample: &IMFSample,
    d3d11: &D3d11Context,
    dst_tex: &ID3D11Texture2D,
    expected_fmt: DXGI_FORMAT,
    copy_w: u32,
    copy_h: u32,
) -> bool {
    let Ok(media_buf) = (unsafe { sample.GetBufferByIndex(0) }) else {
        return false;
    };
    let Ok(dxgi_buf) = media_buf.cast::<IMFDXGIBuffer>() else {
        return false;
    };
    let mut src_tex_opt: Option<ID3D11Texture2D> = None;
    if unsafe {
        dxgi_buf.GetResource(
            &ID3D11Texture2D::IID,
            (&mut src_tex_opt as *mut Option<ID3D11Texture2D>).cast(),
        )
    }
    .is_err()
    {
        return false;
    }
    let Some(src_tex) = src_tex_opt else {
        return false;
    };
    let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut desc) };
    if desc.Format != expected_fmt || desc.Width < copy_w || desc.Height < copy_h {
        return false;
    }
    let box_rect = D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: copy_w & !1,
        bottom: copy_h & !1,
        back: 1,
    };
    unsafe {
        d3d11.immediate_context().CopySubresourceRegion(
            dst_tex,
            0,
            0,
            0,
            0,
            &src_tex,
            subresource,
            Some(&box_rect),
        );
    }
    true
}

fn open_transcode_source_reader(
    wide_src: &[u16],
    d3d11: &D3d11Context,
    prefer_hdr_p010: bool,
    force_bgra: bool,
) -> Result<
    (
        IMFSourceReader,
        Option<IMFDXGIDeviceManager>,
        DecodePixelMode,
    ),
    String,
> {
    let vid_idx = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

    let mut reset_token = 0_u32;
    let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
    if unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt) }.is_ok()
        && let Some(dxgi_mgr) = mgr_opt
        && unsafe { dxgi_mgr.ResetDevice(d3d11.device(), reset_token) }.is_ok()
    {
        // 1. HDR clips: request raw DXVA `P010` WITHOUT MF video processing so our HLSL BT.2390
        //    shader receives untouched 10-bit PQ samples. Refuse un-tonemapped fallbacks.
        if prefer_hdr_p010 {
            if let Ok(reader) = open_dxva_reader_with_attrs(wide_src, &dxgi_mgr, false)
                && configure_reader_subtype(&reader, vid_idx, &MFVideoFormat_P010).is_ok()
            {
                return Ok((reader, Some(dxgi_mgr), DecodePixelMode::DxvaP010));
            }
            return Err(
                "10-bit PQ HDR hardware decoding (DXVA P010) is unavailable on this GPU/decoder; refusing to export washed-out un-tonemapped SDR."
                    .into(),
            );
        }

        // 2. SDR pure-shrink (no BGRA compositor): prefer native DXVA `NV12` (zero RGB roundtrip).
        if !force_bgra
            && !prefer_hdr_p010
            && let Ok(reader) = open_dxva_reader_with_attrs(wide_src, &dxgi_mgr, false)
            && configure_reader_subtype(&reader, vid_idx, &MFVideoFormat_NV12).is_ok()
        {
            return Ok((reader, Some(dxgi_mgr), DecodePixelMode::DxvaNv12));
        }

        // 3. DXVA with GPU NV12->ARGB32 video processing (required for BGRA overlays or fallback).
        //    Request `MFVideoFormat_ARGB32` strictly so the DXVA surface matches `B8G8R8A8_UNORM`
        //    for zero-readback GPU copy (`RGB32` yields `B8G8R8X8_UNORM` and forces CPU readback).
        if let Ok(reader) = open_dxva_reader_with_attrs(wide_src, &dxgi_mgr, true)
            && configure_reader_subtype(&reader, vid_idx, &MFVideoFormat_ARGB32).is_ok()
        {
            return Ok((reader, Some(dxgi_mgr), DecodePixelMode::DxvaBgra));
        }
    }

    if prefer_hdr_p010 {
        return Err(
            "10-bit PQ HDR hardware decoding (DXVA P010) is unavailable on this GPU/decoder; refusing to export washed-out un-tonemapped SDR."
                .into(),
        );
    }

    // 4. SDR-only Windows Media Foundation decode fallback (`RGB32`/`ARGB32`) when DXVA decode
    //    rejects a clip's codec profile/dimensions. Encoding remains strictly hardware-only.
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs_opt, 1) }
        .map_err(|e| format!("MFCreateAttributes(sw): {e}"))?;
    let attrs = attrs_opt.ok_or_else(|| "null IMFAttributes".to_string())?;
    unsafe {
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
    }
    let reader = unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide_src.as_ptr()), &attrs) }
        .map_err(|e| format!("MFCreateSourceReaderFromURL(sw): {e}"))?;
    if configure_reader_subtype(&reader, vid_idx, &MFVideoFormat_ARGB32).is_err() {
        configure_reader_subtype(&reader, vid_idx, &MFVideoFormat_RGB32)?;
    }
    Ok((reader, None, DecodePixelMode::SwBgra))
}

fn open_dxva_reader_with_attrs(
    wide_src: &[u16],
    dxgi_mgr: &IMFDXGIDeviceManager,
    enable_adv_vp: bool,
) -> Result<IMFSourceReader, String> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs_opt, 3) }
        .map_err(|e| format!("MFCreateAttributes(dxva): {e}"))?;
    let attrs = attrs_opt.ok_or_else(|| "null dxva attrs".to_string())?;
    unsafe {
        let _ = attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, dxgi_mgr);
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
        if enable_adv_vp {
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
        }
    }
    unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide_src.as_ptr()), &attrs) }
        .map_err(|e| format!("MFCreateSourceReaderFromURL(dxva): {e}"))
}

fn configure_reader_subtype(
    reader: &IMFSourceReader,
    vid_idx: u32,
    subtype: &GUID,
) -> Result<(), String> {
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType: {e}"))?;
    unsafe {
        // Explicitly deselect all non-video streams first so unread audio samples never accumulate
        // in Media Foundation's internal reader queues during video-only transcode.
        reader
            .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
            .and_then(|()| mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video))
            .and_then(|()| mt.SetGUID(&MF_MT_SUBTYPE, subtype))
            .and_then(|()| reader.SetCurrentMediaType(vid_idx, None, &mt))
            .and_then(|()| reader.SetStreamSelection(vid_idx, true))
    }
    .map_err(|e| format!("SetCurrentMediaType({subtype:?}): {e}"))
}

fn read_video_geometry(reader: &IMFSourceReader, vid_idx: u32) -> Result<(u32, u32, i32), String> {
    let mt = unsafe { reader.GetCurrentMediaType(vid_idx) }
        .map_err(|e| format!("GetCurrentMediaType: {e}"))?;
    let packed = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map_err(|e| format!("GetUINT64(MF_MT_FRAME_SIZE): {e}"))?;
    let w = (packed >> 32) as u32;
    let h = (packed & 0xFFFF_FFFF) as u32;
    let stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|u| u as i32)
        .unwrap_or((w * 4) as i32);
    if w < 2 || h < 2 {
        return Err(format!("invalid video dimensions {w}x{h}"));
    }
    Ok((w, h, stride))
}

pub fn seek_reader_hns(reader: &IMFSourceReader, pos_hns: i64) -> Result<(), String> {
    let mut pv = PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { hVal: pos_hns },
            }),
        },
    };
    let res = unsafe { reader.SetCurrentPosition(&GUID::zeroed(), &pv) };
    unsafe {
        let _ = PropVariantClear(&mut pv);
    }
    res.map_err(|e| format!("SetCurrentPosition: {e}"))
}

/// Copy an SDR BGRA decoded sample into `bgra_dst` via GPU copy or top-down RGB32 CPU readback.
/// Fails explicitly if both paths fail so unreadable frames are never silently skipped or frozen.
#[allow(clippy::too_many_arguments)]
fn copy_bgra_sample_or_err(
    sample: &IMFSample,
    d3d11: &D3d11Context,
    bgra_dst: &ID3D11Texture2D,
    src_w: u32,
    src_h: u32,
    coded_h: u32,
    stride: i32,
    copy_w: u32,
    copy_h: u32,
    sw_bgra_buf: &mut Vec<u8>,
    frame_index: u64,
) -> Result<(), String> {
    let gpu_ok = try_gpu_copy_sample_slice(
        sample,
        d3d11,
        bgra_dst,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        copy_w,
        copy_h,
    );
    if !gpu_ok {
        let need = (copy_w as usize) * (copy_h as usize) * 4;
        if sw_bgra_buf.len() != need {
            sw_bgra_buf.resize(need, 0);
        }
        if !copy_sample_rgb32_to_topdown_bgra(
            sample,
            src_w,
            src_h,
            coded_h,
            stride,
            copy_w,
            copy_h,
            sw_bgra_buf,
        ) {
            return Err(format!(
                "Failed to read BGRA video frame {frame_index} from Media Foundation (both GPU copy and CPU RGB32 fallback failed)."
            ));
        }
        unsafe {
            d3d11.immediate_context().UpdateSubresource(
                bgra_dst,
                0,
                None,
                sw_bgra_buf.as_ptr().cast(),
                copy_w * 4,
                0,
            );
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn copy_sample_rgb32_to_topdown_bgra(
    sample: &IMFSample,
    src_w: u32,
    src_h: u32,
    coded_h: u32,
    stride: i32,
    dst_w: u32,
    dst_h: u32,
    dst: &mut [u8],
) -> bool {
    let Ok(buf) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
        return false;
    };
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut len = 0_u32;
    if unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }.is_err() {
        return false;
    }
    let ok = if !ptr.is_null() && len > 0 {
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        let abs_stride = stride.unsigned_abs().max(src_w * 4) as usize;
        let bottom_up = stride < 0;
        let copy_h = dst_h.min(src_h) as usize;
        let total_rows_in_buf = (bytes.len() / abs_stride).max(copy_h);
        let flip_base_h = (coded_h.max(src_h) as usize).min(total_rows_in_buf);
        let copy_row_bytes = (dst_w.min(src_w) as usize) * 4;
        let dst_row_bytes = (dst_w as usize) * 4;
        if bytes.len() >= abs_stride.saturating_mul(copy_h) {
            for y in 0..copy_h {
                let sy = if bottom_up {
                    flip_base_h.saturating_sub(1).saturating_sub(y)
                } else {
                    y
                };
                let s_off = sy * abs_stride;
                let d_off = y * dst_row_bytes;
                if s_off + copy_row_bytes > bytes.len() {
                    break;
                }
                dst[d_off..d_off + copy_row_bytes]
                    .copy_from_slice(&bytes[s_off..s_off + copy_row_bytes]);
                for px in dst[d_off..d_off + copy_row_bytes].as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
            true
        } else {
            false
        }
    } else {
        false
    };
    unsafe {
        let _ = buf.Unlock();
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::MediaFoundation::{MFCreateDXGISurfaceBuffer, MFCreateSample};

    #[test]
    fn p010_hdr_copy_errors_on_mid_stream_failure_after_initial_success() {
        let _com = replay_capture::WinRtGuard::init_mta();
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        if unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.is_err() {
            return;
        }

        let w = 128_u32;
        let h = 128_u32;
        let Ok(src_p010) = create_owned_gpu_tex(&d3d11, w, h, DXGI_FORMAT_P010) else {
            unsafe {
                let _ = MFShutdown();
            }
            return;
        };
        let dst_p010 = create_owned_gpu_tex(&d3d11, w, h, DXGI_FORMAT_P010).expect("dst p010");

        // Frame 0: valid DXVA P010 GPU sample succeeds.
        let good_sample = unsafe { MFCreateSample() }.expect("good sample");
        let dxgi_buf =
            unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &src_p010, 0, false) }
                .expect("dxgi buffer");
        unsafe { good_sample.AddBuffer(&dxgi_buf) }.expect("add buffer");
        copy_p010_hdr_sample_or_err(&good_sample, &d3d11, &dst_p010, w, h, 0)
            .expect("initial P010 frame must succeed");

        // Frame 3 (mid-stream after successful initial frames): sample missing a GPU P010 buffer
        // MUST return `Err` instead of silently skipping frames and publishing truncated HDR video!
        let bad_sample = unsafe { MFCreateSample() }.expect("empty mid-stream sample");
        let err = copy_p010_hdr_sample_or_err(&bad_sample, &d3d11, &dst_p010, w, h, 3)
            .expect_err("mid-stream P010 GPU copy failure must error explicitly");
        assert!(err.contains("frame 3"), "unexpected error: {err}");

        drop(good_sample);
        drop(bad_sample);
        unsafe {
            let _ = MFShutdown();
        }
    }

    #[test]
    fn bgra_copy_errors_when_both_gpu_and_cpu_readback_fail() {
        let _com = replay_capture::WinRtGuard::init_mta();
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        if unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) }.is_err() {
            return;
        }

        let w = 64_u32;
        let h = 64_u32;
        let dst_bgra =
            create_owned_gpu_tex(&d3d11, w, h, DXGI_FORMAT_B8G8R8A8_UNORM).expect("dst bgra");
        let empty_sample = unsafe { MFCreateSample() }.expect("empty sample");
        let mut sw_buf = Vec::new();
        let err = copy_bgra_sample_or_err(
            &empty_sample,
            &d3d11,
            &dst_bgra,
            w,
            h,
            h,
            (w * 4) as i32,
            w,
            h,
            &mut sw_buf,
            7,
        )
        .expect_err("unreadable BGRA sample must fail explicitly instead of silently skipping");
        assert!(err.contains("frame 7"), "unexpected error: {err}");

        drop(empty_sample);
        unsafe {
            let _ = MFShutdown();
        }
    }
}
