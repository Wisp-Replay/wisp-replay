use std::collections::VecDeque;
use std::ffi::{CStr, c_int, c_void};
use std::ptr::NonNull;
use std::sync::Arc;

use replay_capture::D3d11Context;
use replay_core::{
    AvailableCodecs, AvcCodecConfig, EncodedVideoPacket, QpcTimestamp, RateControlMode,
    ReplaySettings, VideoCodec, VideoCodecConfig, contains_av1_keyframe, contains_hevc_keyframe,
    contains_idr_nal, extract_av1_sequence_header, extract_hevc_vps_sps_pps, extract_sps_pps,
};
use rusty_nvenc::ApiVersion;
use rusty_nvenc::abi::{
    self, GUID, NV_ENC_BUFFER_FORMAT, NV_ENC_CAPS, NV_ENC_CAPS_PARAM, NV_ENC_CONFIG,
    NV_ENC_CONFIG_AV1, NV_ENC_CONFIG_H264, NV_ENC_CONFIG_H264_VUI_PARAMETERS, NV_ENC_CONFIG_HEVC,
    NV_ENC_CREATE_BITSTREAM_BUFFER, NV_ENC_INITIALIZE_PARAMS, NV_ENC_LOCK_BITSTREAM,
    NV_ENC_MAP_INPUT_RESOURCE, NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS, NV_ENC_OUTPUT_PTR,
    NV_ENC_PIC_PARAMS, NV_ENC_PIC_PARAMS_AV1, NV_ENC_PRESET_CONFIG, NV_ENC_RC_PARAMS,
    NV_ENC_REGISTER_RESOURCE, NV_ENC_REGISTERED_PTR, NV_ENC_SEQUENCE_PARAM_PAYLOAD,
    NV_ENCODE_API_FUNCTION_LIST, NVENCSTATUS, NvEncodeAPICreateInstanceFn,
    NvEncodeAPIGetMaxSupportedVersionFn, Zeroed,
};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_core::{Interface, PCSTR, PCWSTR};

use crate::mf::{EncodeError, EncodeRateControlOverride, VideoEncoder};

/// Maximum number of D3D11 textures kept registered simultaneously with NVENC.
/// Double-buffered BGRA uses 2 slots; scaled NV12 ring uses 4-6 slots; 8 handles dynamic resizes cleanly.
const MAX_REGISTERED_TEXTURES: usize = 8;

/// Dynamically loaded `nvEncodeAPI64.dll` from `%windir%\System32` plus its resolved function table.
struct NvencLibrary {
    max_api_version: ApiVersion,
    fns: Box<NV_ENCODE_API_FUNCTION_LIST>,
    module: HMODULE,
}

impl NvencLibrary {
    fn load() -> Result<Self, EncodeError> {
        let wide: Vec<u16> = "nvEncodeAPI64.dll"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 string; `LOAD_LIBRARY_SEARCH_SYSTEM32`
        // restricts loading strictly to System32 (never CWD or app dir).
        let module = unsafe {
            LoadLibraryExW(
                PCWSTR::from_raw(wide.as_ptr()),
                None,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        }
        .map_err(|err| EncodeError::Nvenc {
            call: "LoadLibraryExW(nvEncodeAPI64.dll)",
            detail: err.to_string(),
        })?;

        let load_res =
            (|| -> Result<(ApiVersion, Box<NV_ENCODE_API_FUNCTION_LIST>), EncodeError> {
                // SAFETY: `module` is a live loaded handle and export names are ASCII NUL-terminated.
                let get_max_raw = unsafe {
                    GetProcAddress(
                        module,
                        PCSTR::from_raw(c"NvEncodeAPIGetMaxSupportedVersion".as_ptr().cast()),
                    )
                }
                .ok_or_else(|| EncodeError::Nvenc {
                    call: "GetProcAddress(NvEncodeAPIGetMaxSupportedVersion)",
                    detail: "missing NVENC export".into(),
                })?;
                let create_raw = unsafe {
                    GetProcAddress(
                        module,
                        PCSTR::from_raw(c"NvEncodeAPICreateInstance".as_ptr().cast()),
                    )
                }
                .ok_or_else(|| EncodeError::Nvenc {
                    call: "GetProcAddress(NvEncodeAPICreateInstance)",
                    detail: "missing NVENC export".into(),
                })?;

                // SAFETY: Exported NVENC driver entry points match the ABI-proven `extern "system"` types.
                let get_max: NvEncodeAPIGetMaxSupportedVersionFn =
                    unsafe { std::mem::transmute(get_max_raw) };
                let create: NvEncodeAPICreateInstanceFn =
                    unsafe { std::mem::transmute(create_raw) };

                let mut raw_ver = 0_u32;
                // SAFETY: Writes a single `u32` into our live stack local.
                let ver_status = unsafe { get_max(&mut raw_ver) };
                if ver_status != abi::NV_ENC_SUCCESS {
                    return Err(nvenc_status_err(
                        "NvEncodeAPIGetMaxSupportedVersion",
                        ver_status,
                        None,
                    ));
                }
                let max_api_version = ApiVersion::from_driver(raw_ver);
                if max_api_version < ApiVersion::REQUIRED {
                    return Err(EncodeError::Nvenc {
                        call: "NvEncodeAPIGetMaxSupportedVersion",
                        detail: format!(
                            "NVIDIA driver NVENC API {max_api_version} is older than required {}",
                            ApiVersion::REQUIRED
                        ),
                    });
                }

                let mut fns = Box::new(NV_ENCODE_API_FUNCTION_LIST::ZERO);
                fns.version = abi::NV_ENCODE_API_FUNCTION_LIST_VER;
                // SAFETY: `fns` has exact MSVC-proven layout with version set and reserved fields zeroed.
                let create_status = unsafe { create(&mut *fns) };
                if create_status != abi::NV_ENC_SUCCESS {
                    return Err(nvenc_status_err(
                        "NvEncodeAPICreateInstance",
                        create_status,
                        None,
                    ));
                }

                validate_function_table(&fns)?;
                Ok((max_api_version, fns))
            })();

        match load_res {
            Ok((max_api_version, fns)) => Ok(Self {
                max_api_version,
                fns,
                module,
            }),
            Err(err) => {
                // SAFETY: `module` was just opened by `LoadLibraryExW` and is not stored anywhere.
                unsafe {
                    let _ = FreeLibrary(module);
                }
                Err(err)
            }
        }
    }
}

impl Drop for NvencLibrary {
    fn drop(&mut self) {
        // SAFETY: `self.module` was returned by `LoadLibraryExW` and all NVENC sessions using
        // `self.fns` have already been destroyed before `NvencLibrary` drops.
        unsafe {
            let _ = FreeLibrary(self.module);
        }
    }
}

fn validate_function_table(fns: &NV_ENCODE_API_FUNCTION_LIST) -> Result<(), EncodeError> {
    macro_rules! require_fn {
        ($($name:ident),* $(,)?) => {
            $(if fns.$name.is_none() {
                return Err(EncodeError::Nvenc {
                    call: "NvEncodeAPICreateInstance",
                    detail: format!("driver function table missing {}", stringify!($name)),
                });
            })*
        };
    }
    require_fn!(
        nvEncOpenEncodeSessionEx,
        nvEncGetEncodeGUIDCount,
        nvEncGetEncodeGUIDs,
        nvEncGetInputFormatCount,
        nvEncGetInputFormats,
        nvEncGetEncodeCaps,
        nvEncGetEncodePresetConfigEx,
        nvEncInitializeEncoder,
        nvEncCreateBitstreamBuffer,
        nvEncDestroyBitstreamBuffer,
        nvEncEncodePicture,
        nvEncLockBitstream,
        nvEncUnlockBitstream,
        nvEncGetSequenceParams,
        nvEncRegisterResource,
        nvEncUnregisterResource,
        nvEncMapInputResource,
        nvEncUnmapInputResource,
        nvEncDestroyEncoder,
    );
    Ok(())
}

/// RAII wrapper for an open NVENC D3D11 session handle so early `?` returns never leak sessions,
/// and the D3D11 device + DLL always outlive `nvEncDestroyEncoder`.
struct RawNvencSession {
    handle: NonNull<c_void>,
    /// Declared after `handle` so Rust drops `_d3d11_device` and `lib` AFTER `Drop::drop` runs
    /// `nvEncDestroyEncoder`.
    _d3d11_device: ID3D11Device,
    lib: NvencLibrary,
}

impl RawNvencSession {
    fn open(d3d11: &D3d11Context) -> Result<Self, EncodeError> {
        let lib = NvencLibrary::load()?;
        let open_fn = lib.fns.nvEncOpenEncodeSessionEx.unwrap();
        let destroy_fn = lib.fns.nvEncDestroyEncoder.unwrap();

        let mut params = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS::ZERO;
        params.version = abi::NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
        params.deviceType = abi::NV_ENC_DEVICE_TYPE_DIRECTX;
        params.device = d3d11.device().as_raw();
        params.apiVersion = abi::NVENCAPI_VERSION;

        let mut encoder_ptr: *mut c_void = std::ptr::null_mut();
        // SAFETY: `d3d11.device()` is a valid multithread-protected `ID3D11Device*`; `params`
        // has ABI-proven layout with version set and reserved fields zeroed.
        let status = unsafe { open_fn(&mut params, &mut encoder_ptr) };
        match (status == abi::NV_ENC_SUCCESS, NonNull::new(encoder_ptr)) {
            (true, Some(handle)) => Ok(Self {
                handle,
                _d3d11_device: d3d11.device().clone(),
                lib,
            }),
            (_, maybe_handle) => {
                // Per NVENC spec, destroy any non-null handle even if open returned an error.
                if let Some(h) = maybe_handle {
                    // SAFETY: Driver returned `h` from `nvEncOpenEncodeSessionEx`.
                    unsafe {
                        let _ = destroy_fn(h.as_ptr());
                    }
                }
                let reported = if status == abi::NV_ENC_SUCCESS {
                    abi::NV_ENC_ERR_GENERIC
                } else {
                    status
                };
                Err(nvenc_status_err("nvEncOpenEncodeSessionEx", reported, None))
            }
        }
    }

    fn probe_codecs(&self) -> Result<AvailableCodecs, EncodeError> {
        let guids = self.supported_encode_guids()?;
        let hevc = guids.contains(&abi::NV_ENC_CODEC_HEVC_GUID);
        let av1 = guids.contains(&abi::NV_ENC_CODEC_AV1_GUID);
        Ok(AvailableCodecs {
            h264: guids.contains(&abi::NV_ENC_CODEC_H264_GUID),
            hevc,
            av1,
            hevc_10bit: hevc && session_supports_10bit(self, abi::NV_ENC_CODEC_HEVC_GUID),
            av1_10bit: av1 && session_supports_10bit(self, abi::NV_ENC_CODEC_AV1_GUID),
        })
    }

    #[inline]
    fn ptr(&self) -> *mut c_void {
        self.handle.as_ptr()
    }

    #[inline]
    fn fns(&self) -> &NV_ENCODE_API_FUNCTION_LIST {
        &self.lib.fns
    }

    fn last_error_string(&self) -> Option<String> {
        let get_err = self.fns().nvEncGetLastErrorString?;
        // SAFETY: `self.ptr()` is an active NVENC session handle.
        let raw = unsafe { get_err(self.ptr()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: Driver returns a NUL-terminated string valid until next session call.
        let text = unsafe { CStr::from_ptr(raw) }.to_string_lossy();
        let trimmed = text.trim();
        let valid = trimmed.len() >= 4
            && !trimmed.eq_ignore_ascii_case("success.")
            && trimmed.chars().all(|c| c == ' ' || c.is_ascii_graphic());
        valid.then(|| trimmed.to_owned())
    }

    fn check(&self, call: &'static str, status: NVENCSTATUS) -> Result<(), EncodeError> {
        if status == abi::NV_ENC_SUCCESS {
            Ok(())
        } else {
            Err(nvenc_status_err(call, status, self.last_error_string()))
        }
    }

    fn supported_encode_guids(&self) -> Result<Vec<GUID>, EncodeError> {
        let get_count = self.fns().nvEncGetEncodeGUIDCount.unwrap();
        let get_guids = self.fns().nvEncGetEncodeGUIDs.unwrap();
        let mut count = 0_u32;
        // SAFETY: Live session handle and valid stack `u32` pointer.
        self.check("nvEncGetEncodeGUIDCount", unsafe {
            get_count(self.ptr(), &mut count)
        })?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut guids = vec![GUID::ZERO; count as usize];
        let mut written = 0_u32;
        // SAFETY: `guids` has room for `count` GUIDs; `written` is a live stack `u32`.
        self.check("nvEncGetEncodeGUIDs", unsafe {
            get_guids(self.ptr(), guids.as_mut_ptr(), count, &mut written)
        })?;
        guids.truncate((written as usize).min(guids.len()));
        Ok(guids)
    }

    fn supported_input_formats(
        &self,
        codec_guid: GUID,
    ) -> Result<Vec<NV_ENC_BUFFER_FORMAT>, EncodeError> {
        let get_count = self.fns().nvEncGetInputFormatCount.unwrap();
        let get_fmts = self.fns().nvEncGetInputFormats.unwrap();
        let mut count = 0_u32;
        // SAFETY: Live session handle and valid stack `u32` pointer.
        self.check("nvEncGetInputFormatCount", unsafe {
            get_count(self.ptr(), codec_guid, &mut count)
        })?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut fmts = vec![NV_ENC_BUFFER_FORMAT::ZERO; count as usize];
        let mut written = 0_u32;
        // SAFETY: `fmts` has room for `count` formats; `written` is a live stack `u32`.
        self.check("nvEncGetInputFormats", unsafe {
            get_fmts(
                self.ptr(),
                codec_guid,
                fmts.as_mut_ptr(),
                count,
                &mut written,
            )
        })?;
        fmts.truncate((written as usize).min(fmts.len()));
        Ok(fmts)
    }

    fn get_cap(&self, codec_guid: GUID, cap: NV_ENC_CAPS) -> Result<i32, EncodeError> {
        let get_caps = self.fns().nvEncGetEncodeCaps.unwrap();
        let mut param = NV_ENC_CAPS_PARAM::ZERO;
        param.version = abi::NV_ENC_CAPS_PARAM_VER;
        param.capsToQuery = cap;
        let mut val: c_int = 0;
        // SAFETY: Live session handle and valid stack structs.
        self.check("nvEncGetEncodeCaps", unsafe {
            get_caps(self.ptr(), codec_guid, &mut param, &mut val)
        })?;
        Ok(val)
    }
}

impl Drop for RawNvencSession {
    fn drop(&mut self) {
        if let Some(destroy_fn) = self.fns().nvEncDestroyEncoder {
            // SAFETY: `self.handle` is a live NVENC session handle destroyed exactly once here,
            // before `_d3d11_device` and `lib` are dropped.
            unsafe {
                let _ = destroy_fn(self.handle.as_ptr());
            }
        }
    }
}

struct RegisteredTexture {
    key: usize,
    _texture: ID3D11Texture2D,
    registered: NV_ENC_REGISTERED_PTR,
    format: NV_ENC_BUFFER_FORMAT,
}

fn session_supports_10bit(session: &RawNvencSession, codec_guid: GUID) -> bool {
    let cap_ok = session
        .get_cap(codec_guid, abi::NV_ENC_CAPS_SUPPORT_10BIT_ENCODE)
        .unwrap_or(0)
        != 0;
    if !cap_ok {
        return false;
    }
    session
        .supported_input_formats(codec_guid)
        .is_ok_and(|fmts| fmts.contains(&abi::NV_ENC_BUFFER_FORMAT_YUV420_10BIT))
}

/// Probe hardware codecs (`H.264`, `HEVC`, `AV1`, plus 10-bit HDR `P010` support) directly via
/// `nvEncodeAPI64.dll` on `d3d11`.
///
/// Returns `None` on non-NVIDIA GPUs, missing/old NVIDIA drivers (< NVENC API 12.1), or if the
/// D3D11 adapter is not an NVENC-capable NVIDIA GPU so callers fall back to Media Foundation.
#[must_use]
pub fn probe_direct_nvenc_codecs(d3d11: &D3d11Context) -> Option<AvailableCodecs> {
    let session = RawNvencSession::open(d3d11).ok()?;
    let codecs = session.probe_codecs().ok()?;
    debug!(
        api = %session.lib.max_api_version,
        h264 = codecs.h264,
        hevc = codecs.hevc,
        av1 = codecs.av1,
        hevc_10bit = codecs.hevc_10bit,
        av1_10bit = codecs.av1_10bit,
        "probed Direct NVENC hardware codecs"
    );
    Some(codecs)
}

/// Direct NVIDIA NVENC hardware encoder (`nvEncodeAPI64.dll`) operating directly on our
/// existing `ID3D11Device` with zero CUDA context, zero Media Foundation video MFT overhead,
/// and zero-copy D3D11 texture registration (`NV_ENC_BUFFER_FORMAT_ARGB` native BGRA or
/// `NV_ENC_BUFFER_FORMAT_NV12` scaled input).
pub struct DirectNvencEncoder {
    /// Declared first so `DirectNvencEncoder::drop` runs before `session` drops.
    encoder_name: String,
    codec: VideoCodec,
    hdr_10bit: bool,
    available_codecs: AvailableCodecs,
    width: u32,
    height: u32,
    fps: u32,
    supports_argb: bool,
    bitstream_buffer: NV_ENC_OUTPUT_PTR,
    registered_textures: Vec<RegisteredTexture>,
    pic_params: Box<NV_ENC_PIC_PARAMS>,
    lock_params: Box<NV_ENC_LOCK_BITSTREAM>,
    av1_tiles: Option<(u32, u32)>,
    frame_idx: u32,
    force_next_idr: bool,
    unflushed: bool,
    eos_sent: bool,
    output_queue: VecDeque<EncodedVideoPacket>,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    av1_seq_hdr: Option<Vec<u8>>,
    /// Session handle + retained `ID3D11Device` + loaded `nvEncodeAPI64.dll` (drops LAST).
    session: RawNvencSession,
}

impl DirectNvencEncoder {
    /// Open and initialize a Direct NVENC D3D11 hardware session on `d3d11` for `settings.codec`.
    ///
    /// Pass `prefer_direct_bgra = true` when recording at native resolution without GPU scaling
    /// so [`DirectNvencEncoder::accepts_bgra_directly`] can bypass `ID3D11VideoProcessor` entirely.
    pub fn new(
        d3d11: &D3d11Context,
        width: u32,
        height: u32,
        prefer_direct_bgra: bool,
        settings: &ReplaySettings,
    ) -> Result<Self, EncodeError> {
        Self::new_with_rate_control(d3d11, width, height, prefer_direct_bgra, settings, None)
    }

    /// Open and initialize a Direct NVENC D3D11 hardware session with an optional exact-bps
    /// rate-control & offline-quality override (bypasses integer-Mbps `ReplaySettings` ceilings).
    pub fn new_with_rate_control(
        d3d11: &D3d11Context,
        width: u32,
        height: u32,
        prefer_direct_bgra: bool,
        settings: &ReplaySettings,
        rc_override: Option<EncodeRateControlOverride>,
    ) -> Result<Self, EncodeError> {
        let codec = settings.codec;
        if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(EncodeError::Nvenc {
                call: "DirectNvencEncoder::new",
                detail: format!("dimensions {width}x{height} must be even and >= 2"),
            });
        }

        let session = RawNvencSession::open(d3d11)?;
        let codec_guid = codec_to_nvenc_guid(codec);
        let available_codecs = session.probe_codecs()?;
        if !available_codecs.supports(codec) {
            return Err(EncodeError::NoHardwareEncoderFoundFor {
                codec: codec.label(),
            });
        }
        let hdr_10bit = settings.effective_hdr_10bit();
        if hdr_10bit && !available_codecs.supports_10bit(codec) {
            return Err(EncodeError::UnsupportedFormat {
                encoder: format!("Direct NVENC {} 10-bit HDR", codec.label()),
                codec: codec.label(),
                width,
                height,
                fps: settings.fps,
            });
        }

        // Verify hardware min/max resolution caps for the selected codec.
        let min_w = session
            .get_cap(codec_guid, abi::NV_ENC_CAPS_WIDTH_MIN)
            .unwrap_or(64)
            .max(2) as u32;
        let max_w = session
            .get_cap(codec_guid, abi::NV_ENC_CAPS_WIDTH_MAX)
            .unwrap_or(4096)
            .max(min_w as i32) as u32;
        let min_h = session
            .get_cap(codec_guid, abi::NV_ENC_CAPS_HEIGHT_MIN)
            .unwrap_or(64)
            .max(2) as u32;
        let max_h = session
            .get_cap(codec_guid, abi::NV_ENC_CAPS_HEIGHT_MAX)
            .unwrap_or(4096)
            .max(min_h as i32) as u32;
        if width < min_w || width > max_w || height < min_h || height > max_h {
            return Err(EncodeError::UnsupportedFormat {
                encoder: format!("Direct NVENC {}", codec.label()),
                codec: codec.label(),
                width,
                height,
                fps: settings.fps,
            });
        }

        let input_fmts = session.supported_input_formats(codec_guid)?;
        let supports_argb = !hdr_10bit && input_fmts.contains(&abi::NV_ENC_BUFFER_FORMAT_ARGB);
        let supports_nv12 = input_fmts.contains(&abi::NV_ENC_BUFFER_FORMAT_NV12);
        let supports_p010 = input_fmts.contains(&abi::NV_ENC_BUFFER_FORMAT_YUV420_10BIT);
        if hdr_10bit && !supports_p010 {
            return Err(EncodeError::Nvenc {
                call: "nvEncGetInputFormats",
                detail: "NVENC does not advertise YUV420_10BIT (P010) input for this codec".into(),
            });
        }
        if !hdr_10bit && !supports_argb && !supports_nv12 {
            return Err(EncodeError::Nvenc {
                call: "nvEncGetInputFormats",
                detail: "NVENC supports neither ARGB nor NV12 input for this codec".into(),
            });
        }

        let offline_hq = rc_override.is_some_and(|ov| ov.offline_quality);
        let (preset_guid, tuning) = if offline_hq {
            (
                abi::NV_ENC_PRESET_P5_GUID,
                abi::NV_ENC_TUNING_INFO_HIGH_QUALITY,
            )
        } else {
            (
                abi::NV_ENC_PRESET_P4_GUID,
                abi::NV_ENC_TUNING_INFO_LOW_LATENCY,
            )
        };

        let mut preset_cfg = Box::new(NV_ENC_PRESET_CONFIG::ZERO);
        preset_cfg.version = abi::NV_ENC_PRESET_CONFIG_VER;
        preset_cfg.presetCfg.version = abi::NV_ENC_CONFIG_VER;

        let get_preset = session.fns().nvEncGetEncodePresetConfigEx.unwrap();
        let (active_preset, active_tuning) = {
            // SAFETY: `preset_cfg` has ABI-proven layout and both version fields populated.
            let st = unsafe {
                get_preset(
                    session.ptr(),
                    codec_guid,
                    preset_guid,
                    tuning,
                    &mut *preset_cfg,
                )
            };
            if st == abi::NV_ENC_SUCCESS {
                (preset_guid, tuning)
            } else if offline_hq {
                debug!(
                    status = st.0,
                    "NVENC P5/HIGH_QUALITY preset unsupported on this GPU; falling back to P4/LOW_LATENCY"
                );
                *preset_cfg = NV_ENC_PRESET_CONFIG::ZERO;
                preset_cfg.version = abi::NV_ENC_PRESET_CONFIG_VER;
                preset_cfg.presetCfg.version = abi::NV_ENC_CONFIG_VER;
                session.check("nvEncGetEncodePresetConfigEx", unsafe {
                    get_preset(
                        session.ptr(),
                        codec_guid,
                        abi::NV_ENC_PRESET_P4_GUID,
                        abi::NV_ENC_TUNING_INFO_LOW_LATENCY,
                        &mut *preset_cfg,
                    )
                })?;
                (
                    abi::NV_ENC_PRESET_P4_GUID,
                    abi::NV_ENC_TUNING_INFO_LOW_LATENCY,
                )
            } else {
                return Err(nvenc_status_err(
                    "nvEncGetEncodePresetConfigEx",
                    st,
                    session.last_error_string(),
                ));
            }
        };

        let mut encode_config = Box::new(preset_cfg.presetCfg);
        configure_nvenc_config(&mut encode_config, codec, settings, rc_override);

        let mut init_params = Box::new(NV_ENC_INITIALIZE_PARAMS::ZERO);
        init_params.version = abi::NV_ENC_INITIALIZE_PARAMS_VER;
        init_params.encodeGUID = codec_guid;
        init_params.presetGUID = active_preset;
        init_params.tuningInfo = active_tuning;
        init_params.encodeWidth = width;
        init_params.encodeHeight = height;
        init_params.darWidth = width;
        init_params.darHeight = height;
        // Keep max dimensions exact (`width x height`) because `ActivePipeline` recreates the
        // encoder on resolution changes; inflating to 2x allocates 4x VRAM & driver commit!
        init_params.maxEncodeWidth = width;
        init_params.maxEncodeHeight = height;
        init_params.frameRateNum = settings.fps.max(1);
        init_params.frameRateDen = 1;
        // Synchronous D3D11 encoding: zero driver event threads, zero reorder latency.
        init_params.enableEncodeAsync = 0;
        init_params.enablePTD = 1;
        init_params.encodeConfig = &mut *encode_config;

        let init_fn = session.fns().nvEncInitializeEncoder.unwrap();
        // SAFETY: `init_params` and `encode_config` are live boxed structs with ABI-proven layout.
        let init_status = unsafe { init_fn(session.ptr(), &mut *init_params) };
        if init_status != abi::NV_ENC_SUCCESS
            && encode_config.rcParams.multiPass != abi::NV_ENC_MULTI_PASS_DISABLED
        {
            debug!(
                status = init_status.0,
                "NVENC offline 2-pass/AQ rejected by driver; retrying with single-pass"
            );
            encode_config.rcParams.multiPass = abi::NV_ENC_MULTI_PASS_DISABLED;
            let mut rc_bits = encode_config.rcParams.bitfields;
            rc_bits = NV_ENC_RC_PARAMS::enableAQ.insert(rc_bits, 0);
            rc_bits = NV_ENC_RC_PARAMS::aqStrength.insert(rc_bits, 0);
            encode_config.rcParams.bitfields = rc_bits;
            init_params.encodeConfig = &mut *encode_config;
            session.check("nvEncInitializeEncoder", unsafe {
                init_fn(session.ptr(), &mut *init_params)
            })?;
        } else {
            session.check("nvEncInitializeEncoder", init_status)?;
        }

        // AV1 requires restating the driver-settled tile layout on every `NV_ENC_PIC_PARAMS`.
        let av1_tiles = (codec == VideoCodec::Av1).then(|| {
            // SAFETY: Union holds `av1Config` because codec is AV1 and union was zero-initialized.
            let av1 = unsafe { encode_config.encodeCodecConfig.av1Config };
            (av1.numTileColumns, av1.numTileRows)
        });

        let create_bs = session.fns().nvEncCreateBitstreamBuffer.unwrap();
        let mut bs_params = NV_ENC_CREATE_BITSTREAM_BUFFER::ZERO;
        bs_params.version = abi::NV_ENC_CREATE_BITSTREAM_BUFFER_VER;
        // SAFETY: Live initialized session and valid stack `NV_ENC_CREATE_BITSTREAM_BUFFER`.
        session.check("nvEncCreateBitstreamBuffer", unsafe {
            create_bs(session.ptr(), &mut bs_params)
        })?;
        if bs_params.bitstreamBuffer.is_null() {
            return Err(EncodeError::Nvenc {
                call: "nvEncCreateBitstreamBuffer",
                detail: "driver returned null bitstream buffer".into(),
            });
        }

        let mut pic_params = Box::new(NV_ENC_PIC_PARAMS::ZERO);
        pic_params.version = abi::NV_ENC_PIC_PARAMS_VER;
        pic_params.inputWidth = width;
        pic_params.inputHeight = height;
        pic_params.pictureStruct = abi::NV_ENC_PIC_STRUCT_FRAME;
        if let Some((cols, rows)) = av1_tiles {
            let mut av1_pic = NV_ENC_PIC_PARAMS_AV1::ZERO;
            av1_pic.numTileColumns = cols;
            av1_pic.numTileRows = rows;
            pic_params.codecPicParams.av1PicParams = av1_pic;
        }

        let mut lock_params = Box::new(NV_ENC_LOCK_BITSTREAM::ZERO);
        lock_params.version = abi::NV_ENC_LOCK_BITSTREAM_VER;

        let mode_label = if hdr_10bit {
            "10-bit HDR P010"
        } else if prefer_direct_bgra && supports_argb {
            "Zero-Copy BGRA"
        } else {
            "Zero-Copy D3D11 NV12"
        };
        let encoder_name = format!("Direct NVENC {} ({mode_label})", codec.label());
        let max_api_version = session.lib.max_api_version;

        let mut encoder = Self {
            encoder_name,
            codec,
            hdr_10bit,
            available_codecs,
            width,
            height,
            fps: settings.fps.max(1),
            supports_argb,
            bitstream_buffer: bs_params.bitstreamBuffer,
            registered_textures: Vec::with_capacity(MAX_REGISTERED_TEXTURES),
            pic_params,
            lock_params,
            av1_tiles,
            frame_idx: 0,
            force_next_idr: false,
            unflushed: false,
            eos_sent: false,
            output_queue: VecDeque::with_capacity(8),
            vps: None,
            sps: None,
            pps: None,
            av1_seq_hdr: None,
            session,
        };

        // Pre-fetch codec sequence header right after init so clip flushes work immediately.
        encoder.try_fetch_sequence_params();

        info!(
            encoder = %encoder.encoder_name,
            nvenc_api = %max_api_version,
            width,
            height,
            fps = settings.fps,
            bitrate_mbps = settings.bitrate_mbps,
            smart_bitrate = settings.smart_bitrate,
            supports_argb,
            has_seq_hdr = encoder.video_codec_config().is_some(),
            "initialized Direct NVENC D3D11 hardware video encoder"
        );

        Ok(encoder)
    }

    /// True when this NVENC session supports direct `DXGI_FORMAT_B8G8R8A8_UNORM` (`ARGB`)
    /// D3D11 textures without requiring `ID3D11VideoProcessor` BGRA -> NV12 conversion.
    #[must_use]
    pub const fn accepts_bgra_directly(&self) -> bool {
        self.supports_argb
    }

    /// Hardware codecs (`H.264`, `HEVC`, `AV1`) discovered during this session's initialization
    /// (avoids opening a redundant probe session on startup).
    #[must_use]
    pub const fn available_codecs(&self) -> AvailableCodecs {
        self.available_codecs
    }

    fn try_fetch_sequence_params(&mut self) {
        let Some(get_seq) = self.session.fns().nvEncGetSequenceParams else {
            return;
        };
        let mut buf = vec![0_u8; abi::NV_MAX_SEQ_HDR_LEN as usize];
        let mut out_size = 0_u32;
        let mut payload = NV_ENC_SEQUENCE_PARAM_PAYLOAD::ZERO;
        payload.version = abi::NV_ENC_SEQUENCE_PARAM_PAYLOAD_VER;
        payload.inBufferSize = abi::NV_MAX_SEQ_HDR_LEN;
        payload.spsppsBuffer = buf.as_mut_ptr().cast();
        payload.outSPSPPSPayloadSize = &mut out_size;
        // SAFETY: `buf` has `NV_MAX_SEQ_HDR_LEN` writable bytes and `out_size` is a live `u32`.
        let status = unsafe { get_seq(self.session.ptr(), &mut payload) };
        if status != abi::NV_ENC_SUCCESS || out_size == 0 {
            debug!(
                status = status.0,
                "nvEncGetSequenceParams deferred until first keyframe"
            );
            return;
        }
        buf.truncate((out_size as usize).min(buf.len()));
        self.ingest_sequence_headers(&buf);
    }

    fn ingest_sequence_headers(&mut self, bytes: &[u8]) {
        match self.codec {
            VideoCodec::H264 => {
                if self.sps.is_none() || self.pps.is_none() {
                    let (found_sps, found_pps) = extract_sps_pps(bytes);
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
                    let (found_vps, found_sps, found_pps) = extract_hevc_vps_sps_pps(bytes);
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
                    self.av1_seq_hdr = extract_av1_sequence_header(bytes);
                }
            }
        }
    }

    fn register_or_get_texture(
        &mut self,
        texture: &ID3D11Texture2D,
    ) -> Result<(NV_ENC_REGISTERED_PTR, NV_ENC_BUFFER_FORMAT), EncodeError> {
        let key = texture.as_raw() as usize;
        if let Some(entry) = self.registered_textures.iter().find(|e| e.key == key) {
            return Ok((entry.registered, entry.format));
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` is a valid `ID3D11Texture2D`; `GetDesc` writes to our stack struct.
        unsafe {
            texture.GetDesc(&mut desc);
        }
        if desc.Width != self.width || desc.Height != self.height {
            return Err(EncodeError::Nvenc {
                call: "nvEncRegisterResource",
                detail: format!(
                    "input texture {}x{} does not match encoder {}x{}",
                    desc.Width, desc.Height, self.width, self.height
                ),
            });
        }

        let buffer_format = if desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM {
            if !self.supports_argb {
                return Err(EncodeError::Nvenc {
                    call: "nvEncRegisterResource",
                    detail: "Direct NVENC session does not support ARGB/BGRA input".into(),
                });
            }
            abi::NV_ENC_BUFFER_FORMAT_ARGB
        } else if desc.Format == DXGI_FORMAT_NV12 {
            abi::NV_ENC_BUFFER_FORMAT_NV12
        } else if desc.Format == DXGI_FORMAT_P010 {
            abi::NV_ENC_BUFFER_FORMAT_YUV420_10BIT
        } else {
            return Err(EncodeError::Nvenc {
                call: "nvEncRegisterResource",
                detail: format!("unsupported DXGI texture format {:?}", desc.Format),
            });
        };

        // Keep cache bounded so window resizes or recreated pools release old D3D11 textures cleanly.
        if self.registered_textures.len() >= MAX_REGISTERED_TEXTURES {
            let evicted = self.registered_textures.remove(0);
            if let Some(unreg) = self.session.fns().nvEncUnregisterResource {
                // SAFETY: Evicted texture is no longer mapped (synchronous unmap after every frame).
                unsafe {
                    let _ = unreg(self.session.ptr(), evicted.registered);
                }
            }
        }

        let register_fn = self.session.fns().nvEncRegisterResource.unwrap();
        let mut reg = NV_ENC_REGISTER_RESOURCE::ZERO;
        reg.version = abi::NV_ENC_REGISTER_RESOURCE_VER;
        reg.resourceType = abi::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
        reg.width = self.width;
        reg.height = self.height;
        reg.pitch = 0; // DirectX resources ignore pitch.
        reg.resourceToRegister = texture.as_raw();
        reg.bufferFormat = buffer_format;
        reg.bufferUsage = abi::NV_ENC_INPUT_IMAGE;

        // SAFETY: `texture` lives on the exact `ID3D11Device` this session opened on and is kept
        // alive in `self.registered_textures` until unregistered.
        self.session.check("nvEncRegisterResource", unsafe {
            register_fn(self.session.ptr(), &mut reg)
        })?;
        if reg.registeredResource.is_null() {
            return Err(EncodeError::Nvenc {
                call: "nvEncRegisterResource",
                detail: "driver returned null registered resource handle".into(),
            });
        }

        self.registered_textures.push(RegisteredTexture {
            key,
            _texture: texture.clone(),
            registered: reg.registeredResource,
            format: buffer_format,
        });
        Ok((reg.registeredResource, buffer_format))
    }

    fn send_eos(&mut self) {
        if self.eos_sent || !self.unflushed {
            return;
        }
        self.eos_sent = true;
        if let Some(encode_fn) = self.session.fns().nvEncEncodePicture {
            let mut eos_pic = Box::new(NV_ENC_PIC_PARAMS::ZERO);
            eos_pic.version = abi::NV_ENC_PIC_PARAMS_VER;
            eos_pic.encodePicFlags = abi::NV_ENC_PIC_FLAG_EOS.0;
            // SAFETY: Standard NVENC EOS flush call (null input/output pointers as required).
            let status = unsafe { encode_fn(self.session.ptr(), &mut *eos_pic) };
            if status != abi::NV_ENC_SUCCESS {
                warn!(
                    status = status.0,
                    "Direct NVENC EOS flush returned non-success"
                );
            }
        }
        self.unflushed = false;
    }

    fn release_resources(&mut self) {
        // NVENC requires flushing before destroying bitstream buffers or unregistering resources.
        self.send_eos();

        if !self.bitstream_buffer.is_null() {
            if let Some(destroy_bs) = self.session.fns().nvEncDestroyBitstreamBuffer {
                // SAFETY: Bitstream buffer is unlocked and session is flushed.
                unsafe {
                    let _ = destroy_bs(self.session.ptr(), self.bitstream_buffer);
                }
            }
            self.bitstream_buffer = std::ptr::null_mut();
        }

        if let Some(unreg) = self.session.fns().nvEncUnregisterResource {
            for entry in self.registered_textures.drain(..) {
                // SAFETY: No texture is mapped when `release_resources` runs.
                unsafe {
                    let _ = unreg(self.session.ptr(), entry.registered);
                }
            }
        } else {
            self.registered_textures.clear();
        }
    }
}

impl VideoEncoder for DirectNvencEncoder {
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
        self.force_next_idr = true;
    }

    fn submit_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_hns: QpcTimestamp,
        duration_hns: i64,
    ) -> Result<(), EncodeError> {
        let (registered_res, reg_fmt) = self.register_or_get_texture(texture)?;

        let map_fn = self.session.fns().nvEncMapInputResource.unwrap();
        let unmap_fn = self.session.fns().nvEncUnmapInputResource.unwrap();
        let encode_fn = self.session.fns().nvEncEncodePicture.unwrap();
        let lock_fn = self.session.fns().nvEncLockBitstream.unwrap();
        let unlock_fn = self.session.fns().nvEncUnlockBitstream.unwrap();

        let mut map_params = NV_ENC_MAP_INPUT_RESOURCE::ZERO;
        map_params.version = abi::NV_ENC_MAP_INPUT_RESOURCE_VER;
        map_params.registeredResource = registered_res;
        // SAFETY: `registered_res` was registered on this session and is kept alive by `self.registered_textures`.
        self.session.check("nvEncMapInputResource", unsafe {
            map_fn(self.session.ptr(), &mut map_params)
        })?;
        let mapped_input = map_params.mappedResource;
        if mapped_input.is_null() {
            return Err(EncodeError::Nvenc {
                call: "nvEncMapInputResource",
                detail: "driver returned null mapped input pointer".into(),
            });
        }
        let mapped_fmt = if map_params.mappedBufferFmt != abi::NV_ENC_BUFFER_FORMAT_UNDEFINED {
            map_params.mappedBufferFmt
        } else {
            reg_fmt
        };

        // Ensure `nvEncUnmapInputResource` always runs before returning.
        let encode_and_read = (|| -> Result<(), EncodeError> {
            self.pic_params.inputPitch = 0;
            let force_idr = self.frame_idx == 0 || std::mem::take(&mut self.force_next_idr);
            self.pic_params.encodePicFlags = if force_idr {
                abi::NV_ENC_PIC_FLAG_FORCEIDR.0 | abi::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS.0
            } else {
                0
            };
            self.pic_params.frameIdx = self.frame_idx;
            self.pic_params.inputTimeStamp = pts_hns.as_hns() as u64;
            self.pic_params.inputDuration = duration_hns.max(0) as u64;
            self.pic_params.inputBuffer = mapped_input;
            self.pic_params.outputBitstream = self.bitstream_buffer;
            self.pic_params.bufferFmt = mapped_fmt;
            self.pic_params.pictureStruct = abi::NV_ENC_PIC_STRUCT_FRAME;
            self.pic_params.pictureType = abi::NV_ENC_PIC_TYPE_UNKNOWN;
            if let Some((cols, rows)) = self.av1_tiles {
                let mut av1_pic = NV_ENC_PIC_PARAMS_AV1::ZERO;
                av1_pic.numTileColumns = cols;
                av1_pic.numTileRows = rows;
                self.pic_params.codecPicParams.av1PicParams = av1_pic;
            }

            self.unflushed = true;
            // SAFETY: Mapped D3D11 input surface and allocated bitstream buffer both belong to `self.session`.
            let enc_status = unsafe { encode_fn(self.session.ptr(), &mut *self.pic_params) };
            self.frame_idx = self.frame_idx.wrapping_add(1);

            if enc_status == abi::NV_ENC_ERR_NEED_MORE_INPUT {
                return Ok(());
            }
            self.session.check("nvEncEncodePicture", enc_status)?;

            self.lock_params.version = abi::NV_ENC_LOCK_BITSTREAM_VER;
            self.lock_params.bitfields = 0; // Blocking synchronous lock (zero-latency).
            self.lock_params.outputBitstream = self.bitstream_buffer;
            self.lock_params.bitstreamBufferPtr = std::ptr::null_mut();
            self.lock_params.bitstreamSizeInBytes = 0;

            // SAFETY: `self.bitstream_buffer` just received synchronous output from `nvEncEncodePicture`.
            self.session.check("nvEncLockBitstream", unsafe {
                lock_fn(self.session.ptr(), &mut *self.lock_params)
            })?;

            let out_size = self.lock_params.bitstreamSizeInBytes as usize;
            let out_ptr = self.lock_params.bitstreamBufferPtr.cast::<u8>();
            let out_pts = self.lock_params.outputTimeStamp as i64;
            let out_dur = if self.lock_params.outputDuration > 0 {
                self.lock_params.outputDuration as i64
            } else {
                duration_hns
            };
            let pic_type = self.lock_params.pictureType;

            let bytes: Arc<[u8]> = if !out_ptr.is_null() && out_size > 0 {
                // SAFETY: Driver guarantees `out_ptr` is readable for `out_size` bytes until `nvEncUnlockBitstream`.
                let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_size) };
                Arc::from(slice)
            } else {
                Arc::from([])
            };

            // SAFETY: Always pair `nvEncLockBitstream` with `nvEncUnlockBitstream`.
            let unlock_status = unsafe { unlock_fn(self.session.ptr(), self.bitstream_buffer) };
            self.session.check("nvEncUnlockBitstream", unlock_status)?;

            if !bytes.is_empty() {
                self.ingest_sequence_headers(&bytes);
                let is_keyframe = pic_type == abi::NV_ENC_PIC_TYPE_IDR
                    || (self.codec == VideoCodec::Av1 && pic_type == abi::NV_ENC_PIC_TYPE_I)
                    || match self.codec {
                        VideoCodec::H264 => contains_idr_nal(&bytes),
                        VideoCodec::Hevc => contains_hevc_keyframe(&bytes),
                        VideoCodec::Av1 => contains_av1_keyframe(&bytes),
                    };
                let ts = QpcTimestamp::from_hns(out_pts);
                self.output_queue.push_back(EncodedVideoPacket {
                    pts_hns: ts,
                    dts_hns: ts, // Zero B-frames (`frameIntervalP = 1`), so DTS == PTS.
                    duration_hns: out_dur,
                    is_keyframe,
                    data: bytes,
                });
            }
            Ok(())
        })();

        // SAFETY: Always unmap the input resource so D3D11/WGC can safely reuse the surface.
        let unmap_status = unsafe { unmap_fn(self.session.ptr(), mapped_input) };
        encode_and_read?;
        self.session
            .check("nvEncUnmapInputResource", unmap_status)?;
        Ok(())
    }

    fn drain_packets(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), EncodeError> {
        out.extend(self.output_queue.drain(..));
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<AvcCodecConfig, EncodeError> {
        self.send_eos();
        out.extend(self.output_queue.drain(..));
        let need_seq = match self.codec {
            VideoCodec::Av1 => self.av1_seq_hdr.is_none(),
            VideoCodec::H264 | VideoCodec::Hevc => self.sps.is_none() || self.pps.is_none(),
        };
        if need_seq {
            self.try_fetch_sequence_params();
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
        self.release_resources();
        Ok(AvcCodecConfig {
            width: self.width,
            height: self.height,
            fps: self.fps,
            sps,
            pps,
        })
    }
}

impl Drop for DirectNvencEncoder {
    fn drop(&mut self) {
        self.release_resources();
    }
}

fn codec_to_nvenc_guid(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => abi::NV_ENC_CODEC_H264_GUID,
        VideoCodec::Hevc => abi::NV_ENC_CODEC_HEVC_GUID,
        VideoCodec::Av1 => abi::NV_ENC_CODEC_AV1_GUID,
    }
}

fn bt709_studio_vui() -> NV_ENC_CONFIG_H264_VUI_PARAMETERS {
    let mut vui = NV_ENC_CONFIG_H264_VUI_PARAMETERS::ZERO;
    vui.videoSignalTypePresentFlag = 1;
    vui.videoFormat = abi::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
    vui.videoFullRangeFlag = 0; // Studio range (16..235) matching BT.709 video pipelines.
    vui.colourDescriptionPresentFlag = 1;
    vui.colourPrimaries = abi::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
    vui.transferCharacteristics = abi::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
    vui.colourMatrix = abi::NV_ENC_VUI_MATRIX_COEFFS_BT709;
    vui
}

fn bt2020_pq_studio_vui() -> NV_ENC_CONFIG_H264_VUI_PARAMETERS {
    let mut vui = NV_ENC_CONFIG_H264_VUI_PARAMETERS::ZERO;
    vui.videoSignalTypePresentFlag = 1;
    vui.videoFormat = abi::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
    vui.videoFullRangeFlag = 0; // Studio range (64..940) for 10-bit PQ HDR.
    vui.colourDescriptionPresentFlag = 1;
    vui.colourPrimaries = abi::NV_ENC_VUI_COLOR_PRIMARIES(9); // ITU-R BT.2020
    vui.transferCharacteristics = abi::NV_ENC_VUI_TRANSFER_CHARACTERISTIC(16); // SMPTE ST 2084 PQ
    vui.colourMatrix = abi::NV_ENC_VUI_MATRIX_COEFFS(9); // BT.2020 non-constant luminance
    vui
}

fn configure_nvenc_config(
    config: &mut NV_ENC_CONFIG,
    codec: VideoCodec,
    settings: &ReplaySettings,
    rc_override: Option<EncodeRateControlOverride>,
) {
    config.version = abi::NV_ENC_CONFIG_VER;
    let default_gop = settings
        .fps
        .saturating_mul(u32::from(settings.gop_secs))
        .max(1);
    let gop_frames = rc_override
        .and_then(|ov| (ov.gop_frames > 0).then_some(ov.gop_frames))
        .unwrap_or(default_gop);
    config.gopLength = gop_frames;
    // IPPP low-latency GOP (zero B-frames) => instant synchronous output, DTS == PTS, clean GOP cuts,
    // and strict `ctts`-free MP4 timestamp alignment.
    config.frameIntervalP = 1;
    config.frameFieldMode = abi::NV_ENC_PARAMS_FRAME_FIELD_MODE_FRAME;

    let rc = &mut config.rcParams;
    rc.version = abi::NV_ENC_RC_PARAMS_VER;
    rc.targetQuality = 0;
    rc.targetQualityLSB = 0;
    // Never enable lookahead on the synchronous single-bitstream-buffer encoder (causes NEED_MORE_INPUT drops).
    rc.lookaheadDepth = 0;

    if let Some(ov) = rc_override {
        let avg_bps = ov.avg_bitrate_bps.max(100_000);
        let max_bps = ov.max_bitrate_bps.max(avg_bps);
        let vbv_bps = ov.vbv_buffer_bps.max(avg_bps / 4).max(100_000);

        rc.multiPass = if ov.offline_quality {
            abi::NV_ENC_TWO_PASS_QUARTER_RESOLUTION
        } else {
            abi::NV_ENC_MULTI_PASS_DISABLED
        };

        let mut rc_bits = rc.bitfields;
        rc_bits = NV_ENC_RC_PARAMS::enableLookahead.insert(rc_bits, 0);
        rc_bits = NV_ENC_RC_PARAMS::zeroReorderDelay.insert(rc_bits, 1);
        rc_bits = NV_ENC_RC_PARAMS::strictGOPTarget.insert(rc_bits, u32::from(ov.strict_cbr));
        if ov.offline_quality {
            rc_bits = NV_ENC_RC_PARAMS::enableAQ.insert(rc_bits, 1);
            rc_bits = NV_ENC_RC_PARAMS::aqStrength.insert(rc_bits, 8);
        } else {
            rc_bits = NV_ENC_RC_PARAMS::enableAQ.insert(rc_bits, 0);
            rc_bits = NV_ENC_RC_PARAMS::aqStrength.insert(rc_bits, 0);
        }
        rc.bitfields = rc_bits;

        rc.rateControlMode = if ov.strict_cbr {
            abi::NV_ENC_PARAMS_RC_CBR
        } else {
            abi::NV_ENC_PARAMS_RC_VBR
        };
        rc.averageBitRate = avg_bps;
        rc.maxBitRate = if ov.strict_cbr { avg_bps } else { max_bps };
        rc.vbvBufferSize = vbv_bps;
        rc.vbvInitialDelay = vbv_bps;
    } else {
        // Configure live capture rate control (Smart Bitrate Peak-Constrained VBR vs VBR/CBR).
        let bitrate_bps = settings.bitrate_mbps.saturating_mul(1_000_000).max(500_000);
        let peak_bitrate_bps = settings.effective_peak_bitrate_bps().max(bitrate_bps);
        // Single-pass low-latency without CUDA Spatial AQ avoids NVIDIA's extra compute shader
        // pre-pass (`nvgpucomp64.dll` JIT + ~27 MB VRAM & ~7.4 MB PrivWS) while keeping instant
        // zero-delay output and full Smart Bitrate VBR headroom.
        rc.multiPass = abi::NV_ENC_MULTI_PASS_DISABLED;

        let mut rc_bits = rc.bitfields;
        rc_bits = NV_ENC_RC_PARAMS::enableLookahead.insert(rc_bits, 0);
        rc_bits = NV_ENC_RC_PARAMS::zeroReorderDelay.insert(rc_bits, 1);
        rc_bits = NV_ENC_RC_PARAMS::enableAQ.insert(rc_bits, 0);
        rc_bits = NV_ENC_RC_PARAMS::aqStrength.insert(rc_bits, 0);
        rc.bitfields = rc_bits;

        if settings.smart_bitrate {
            rc.rateControlMode = abi::NV_ENC_PARAMS_RC_VBR;
            rc.averageBitRate = bitrate_bps;
            rc.maxBitRate = peak_bitrate_bps;
            rc.vbvBufferSize = peak_bitrate_bps;
            rc.vbvInitialDelay = peak_bitrate_bps;
        } else {
            match settings.rate_control {
                RateControlMode::Vbr => {
                    rc.rateControlMode = abi::NV_ENC_PARAMS_RC_VBR;
                    rc.averageBitRate = bitrate_bps;
                    rc.maxBitRate = bitrate_bps.saturating_mul(3) / 2;
                    rc.vbvBufferSize = bitrate_bps;
                    rc.vbvInitialDelay = bitrate_bps;
                }
                RateControlMode::Cbr | RateControlMode::QualityVbr { .. } => {
                    rc.rateControlMode = abi::NV_ENC_PARAMS_RC_CBR;
                    rc.averageBitRate = bitrate_bps;
                    rc.maxBitRate = bitrate_bps;
                    rc.vbvBufferSize = (bitrate_bps / 2).max(1_000_000);
                    rc.vbvInitialDelay = (bitrate_bps / 2).max(1_000_000);
                }
            }
        }
    }

    match codec {
        VideoCodec::H264 => {
            config.profileGUID = abi::NV_ENC_H264_PROFILE_HIGH_GUID;
            // SAFETY: Union was initialized by `nvEncGetEncodePresetConfigEx` for H.264.
            let mut h264 = unsafe { config.encodeCodecConfig.h264Config };
            h264.idrPeriod = gop_frames;
            h264.chromaFormatIDC = 1;
            let mut bits = h264.bitfields;
            bits = NV_ENC_CONFIG_H264::repeatSPSPPS.insert(bits, 1);
            bits = NV_ENC_CONFIG_H264::disableSPSPPS.insert(bits, 0);
            // Explicitly disable filler NAL insertion so size-targeted CBR/VBR never wastes bytes.
            bits = NV_ENC_CONFIG_H264::enableFillerDataInsertion.insert(bits, 0);
            h264.bitfields = bits;
            h264.h264VUIParameters = bt709_studio_vui();
            config.encodeCodecConfig.h264Config = h264;
        }
        VideoCodec::Hevc => {
            let hdr_10bit = settings.effective_hdr_10bit();
            config.profileGUID = if hdr_10bit {
                abi::NV_ENC_HEVC_PROFILE_MAIN10_GUID
            } else {
                abi::NV_ENC_HEVC_PROFILE_MAIN_GUID
            };
            // SAFETY: Union was initialized by `nvEncGetEncodePresetConfigEx` for HEVC.
            let mut hevc = unsafe { config.encodeCodecConfig.hevcConfig };
            hevc.idrPeriod = gop_frames;
            let mut bits = hevc.bitfields;
            bits = NV_ENC_CONFIG_HEVC::repeatSPSPPS.insert(bits, 1);
            bits = NV_ENC_CONFIG_HEVC::disableSPSPPS.insert(bits, 0);
            bits = NV_ENC_CONFIG_HEVC::chromaFormatIDC.insert(bits, 1);
            bits =
                NV_ENC_CONFIG_HEVC::pixelBitDepthMinus8.insert(bits, if hdr_10bit { 2 } else { 0 });
            hevc.bitfields = bits;
            hevc.hevcVUIParameters = if hdr_10bit {
                bt2020_pq_studio_vui()
            } else {
                bt709_studio_vui()
            };
            config.encodeCodecConfig.hevcConfig = hevc;
        }
        VideoCodec::Av1 => {
            let hdr_10bit = settings.effective_hdr_10bit();
            config.profileGUID = abi::NV_ENC_AV1_PROFILE_MAIN_GUID;
            // SAFETY: Union was initialized by `nvEncGetEncodePresetConfigEx` for AV1.
            let mut av1 = unsafe { config.encodeCodecConfig.av1Config };
            av1.idrPeriod = gop_frames;
            let mut bits = av1.bitfields;
            bits = NV_ENC_CONFIG_AV1::repeatSeqHdr.insert(bits, 1);
            bits = NV_ENC_CONFIG_AV1::disableSeqHdr.insert(bits, 0);
            // Low-overhead OBUs with size fields (matches ISO BMFF / MP4 `av01` samples).
            bits = NV_ENC_CONFIG_AV1::outputAnnexBFormat.insert(bits, 0);
            bits = NV_ENC_CONFIG_AV1::chromaFormatIDC.insert(bits, 1);
            let depth_m8 = if hdr_10bit { 2 } else { 0 };
            bits = NV_ENC_CONFIG_AV1::inputPixelBitDepthMinus8.insert(bits, depth_m8);
            bits = NV_ENC_CONFIG_AV1::pixelBitDepthMinus8.insert(bits, depth_m8);
            av1.bitfields = bits;
            if hdr_10bit {
                av1.colorPrimaries = abi::NV_ENC_VUI_COLOR_PRIMARIES(9);
                av1.transferCharacteristics = abi::NV_ENC_VUI_TRANSFER_CHARACTERISTIC(16);
                av1.matrixCoefficients = abi::NV_ENC_VUI_MATRIX_COEFFS(9);
            } else {
                av1.colorPrimaries = abi::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
                av1.transferCharacteristics = abi::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
                av1.matrixCoefficients = abi::NV_ENC_VUI_MATRIX_COEFFS_BT709;
            }
            av1.colorRange = 0; // Studio range matching BT.709 / BT.2020 PQ.
            config.encodeCodecConfig.av1Config = av1;
        }
    }
}

fn nvenc_status_name(status: NVENCSTATUS) -> &'static str {
    match status {
        abi::NV_ENC_SUCCESS => "NV_ENC_SUCCESS",
        abi::NV_ENC_ERR_NO_ENCODE_DEVICE => "NV_ENC_ERR_NO_ENCODE_DEVICE",
        abi::NV_ENC_ERR_UNSUPPORTED_DEVICE => "NV_ENC_ERR_UNSUPPORTED_DEVICE",
        abi::NV_ENC_ERR_INVALID_ENCODERDEVICE => "NV_ENC_ERR_INVALID_ENCODERDEVICE",
        abi::NV_ENC_ERR_INVALID_DEVICE => "NV_ENC_ERR_INVALID_DEVICE",
        abi::NV_ENC_ERR_DEVICE_NOT_EXIST => "NV_ENC_ERR_DEVICE_NOT_EXIST",
        abi::NV_ENC_ERR_INVALID_PTR => "NV_ENC_ERR_INVALID_PTR",
        abi::NV_ENC_ERR_INVALID_EVENT => "NV_ENC_ERR_INVALID_EVENT",
        abi::NV_ENC_ERR_INVALID_PARAM => "NV_ENC_ERR_INVALID_PARAM",
        abi::NV_ENC_ERR_INVALID_CALL => "NV_ENC_ERR_INVALID_CALL",
        abi::NV_ENC_ERR_OUT_OF_MEMORY => "NV_ENC_ERR_OUT_OF_MEMORY",
        abi::NV_ENC_ERR_ENCODER_NOT_INITIALIZED => "NV_ENC_ERR_ENCODER_NOT_INITIALIZED",
        abi::NV_ENC_ERR_UNSUPPORTED_PARAM => "NV_ENC_ERR_UNSUPPORTED_PARAM",
        abi::NV_ENC_ERR_LOCK_BUSY => "NV_ENC_ERR_LOCK_BUSY",
        abi::NV_ENC_ERR_NOT_ENOUGH_BUFFER => "NV_ENC_ERR_NOT_ENOUGH_BUFFER",
        abi::NV_ENC_ERR_INVALID_VERSION => "NV_ENC_ERR_INVALID_VERSION",
        abi::NV_ENC_ERR_MAP_FAILED => "NV_ENC_ERR_MAP_FAILED",
        abi::NV_ENC_ERR_NEED_MORE_INPUT => "NV_ENC_ERR_NEED_MORE_INPUT",
        abi::NV_ENC_ERR_ENCODER_BUSY => "NV_ENC_ERR_ENCODER_BUSY",
        abi::NV_ENC_ERR_EVENT_NOT_REGISTERD => "NV_ENC_ERR_EVENT_NOT_REGISTERD",
        abi::NV_ENC_ERR_GENERIC => "NV_ENC_ERR_GENERIC",
        abi::NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY => "NV_ENC_ERR_INCOMPATIBLE_CLIENT_KEY",
        abi::NV_ENC_ERR_UNIMPLEMENTED => "NV_ENC_ERR_UNIMPLEMENTED",
        abi::NV_ENC_ERR_RESOURCE_REGISTER_FAILED => "NV_ENC_ERR_RESOURCE_REGISTER_FAILED",
        abi::NV_ENC_ERR_RESOURCE_NOT_REGISTERED => "NV_ENC_ERR_RESOURCE_NOT_REGISTERED",
        abi::NV_ENC_ERR_RESOURCE_NOT_MAPPED => "NV_ENC_ERR_RESOURCE_NOT_MAPPED",
        abi::NV_ENC_ERR_NEED_MORE_OUTPUT => "NV_ENC_ERR_NEED_MORE_OUTPUT",
        _ => "NV_ENC_ERR_UNKNOWN",
    }
}

fn nvenc_status_err(
    call: &'static str,
    status: NVENCSTATUS,
    driver_msg: Option<String>,
) -> EncodeError {
    let name = nvenc_status_name(status);
    let detail = match driver_msg {
        Some(msg) => format!("{name} ({}): {msg}", status.0),
        None => format!("{name} ({})", status.0),
    };
    EncodeError::Nvenc { call, detail }
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_core::HNS_PER_SECOND;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    fn make_bgra_test_texture(d3d11: &D3d11Context, width: u32, height: u32) -> ID3D11Texture2D {
        let mut pixels = vec![0_u8; (width * height * 4) as usize];
        for y in 0..height {
            for x in 0..width {
                let idx = ((y * width + x) * 4) as usize;
                pixels[idx] = ((x * 255) / width.max(1)) as u8; // B
                pixels[idx + 1] = ((y * 255) / height.max(1)) as u8; // G
                pixels[idx + 2] = (((x + y) * 127) / (width + height).max(1)) as u8; // R
                pixels[idx + 3] = 255; // A
            }
        }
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
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        // SAFETY: Valid stack descriptor and initialized BGRA pixel buffer matching `width * 4` pitch.
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&desc, Some(&init_data), Some(&mut tex_opt))
                .expect("CreateTexture2D(BGRA test)");
        }
        tex_opt.expect("non-null test texture")
    }

    #[test]
    fn direct_nvenc_d3d11_zero_copy_bgra_and_scaled_nv12_smoke() {
        let _gpu_guard = crate::GPU_ENCODER_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _com = replay_capture::WinRtGuard::init_mta();
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        let Some(codecs) = probe_direct_nvenc_codecs(&d3d11) else {
            // Non-NVIDIA host: gracefully skip hardware NVENC test.
            return;
        };
        assert!(codecs.h264, "NVIDIA NVENC should advertise H.264");

        let width = 1280;
        let height = 720;
        let bgra = make_bgra_test_texture(&d3d11, width, height);
        let frame_dur = HNS_PER_SECOND / 60;

        // 1. Test Direct NVENC H.264 with Zero-Copy BGRA input (zero VideoProcessor, zero NV12).
        {
            let settings = ReplaySettings {
                codec: VideoCodec::H264,
                fps: 60,
                bitrate_mbps: 12,
                smart_bitrate: true,
                ..Default::default()
            };
            let mut enc = crate::HardwareVideoEncoder::new(&d3d11, width, height, true, &settings)
                .expect("HardwareVideoEncoder H.264 init");
            assert!(
                enc.is_direct_nvenc(),
                "NVIDIA GPU should select Direct NVENC"
            );
            assert!(
                enc.accepts_bgra_directly(),
                "NVENC H.264 on D3D11 should accept BGRA (ARGB) textures directly"
            );
            assert!(enc.encoder_name().contains("Zero-Copy BGRA"));

            let mut packets = Vec::new();
            for i in 0..5_i64 {
                enc.submit_texture(&bgra, QpcTimestamp::from_hns(i * frame_dur), frame_dur)
                    .expect("submit H.264 BGRA frame");
                enc.drain_packets(&mut packets).expect("drain H.264");
            }
            let avc = enc.finish(&mut packets).expect("finish H.264");
            assert!(!avc.sps.is_empty(), "H.264 SPS must be present");
            assert!(!avc.pps.is_empty(), "H.264 PPS must be present");
            assert_eq!(
                packets.len(),
                5,
                "zero-delay IPPP should emit 1 packet per frame"
            );
            assert!(packets[0].is_keyframe, "frame 0 must be an IDR keyframe");
            assert!(packets.iter().all(|p| !p.data.is_empty()));
        }

        // 2. Test Direct NVENC HEVC with Zero-Copy BGRA input (if GPU supports HEVC).
        if codecs.hevc {
            let settings = ReplaySettings {
                codec: VideoCodec::Hevc,
                fps: 60,
                bitrate_mbps: 12,
                smart_bitrate: true,
                ..Default::default()
            };
            let mut enc = DirectNvencEncoder::new(&d3d11, width, height, true, &settings)
                .expect("Direct NVENC HEVC init");
            assert!(
                enc.accepts_bgra_directly(),
                "NVENC HEVC on D3D11 should accept BGRA (ARGB) textures directly"
            );
            let mut packets = Vec::new();
            for i in 0..5_i64 {
                enc.submit_texture(&bgra, QpcTimestamp::from_hns(i * frame_dur), frame_dur)
                    .expect("submit HEVC BGRA frame");
                enc.drain_packets(&mut packets).expect("drain HEVC");
            }
            let cfg = enc
                .video_codec_config()
                .expect("HEVC VPS/SPS/PPS config must be available");
            match cfg {
                VideoCodecConfig::Hevc(h) => {
                    assert!(!h.vps.is_empty());
                    assert!(!h.sps.is_empty());
                    assert!(!h.pps.is_empty());
                }
                other => panic!("expected Hevc config, got {other:?}"),
            }
            assert_eq!(packets.len(), 5);
            assert!(
                packets[0].is_keyframe,
                "HEVC frame 0 must be an IRAP keyframe"
            );
        }

        // 3. Test Direct NVENC H.264 with Scaled NV12 input (1920x1080 -> 1280x720 via GpuColorConverter).
        {
            let bgra_1080p = make_bgra_test_texture(&d3d11, 1920, 1080);
            let mut converter = replay_capture::GpuColorConverter::new_scaled(
                &d3d11, 1920, 1080, width, height, 60,
            )
            .expect("GpuColorConverter::new_scaled");
            let settings = ReplaySettings {
                codec: VideoCodec::H264,
                fps: 60,
                bitrate_mbps: 12,
                smart_bitrate: false,
                ..Default::default()
            };
            let mut enc = DirectNvencEncoder::new(&d3d11, width, height, false, &settings)
                .expect("Direct NVENC H.264 scaled NV12 init");
            assert!(enc.encoder_name().contains("NV12"));

            let mut packets = Vec::new();
            for i in 0..4_i64 {
                let nv12 = converter
                    .convert_bgra_to_nv12_for_frame(&bgra_1080p, i as u64)
                    .expect("convert BGRA -> NV12");
                enc.submit_texture(&nv12, QpcTimestamp::from_hns(i * frame_dur), frame_dur)
                    .expect("submit H.264 NV12 frame");
                enc.drain_packets(&mut packets).expect("drain H.264 NV12");
            }
            let avc = enc.finish(&mut packets).expect("finish H.264 NV12");
            assert!(!avc.sps.is_empty());
            assert!(!avc.pps.is_empty());
            assert_eq!(packets.len(), 4);
            assert!(packets[0].is_keyframe);
        }

        // 4. Test Direct NVENC H.264 Zero-Copy BGRA at 1920x1080 @ 160 FPS (high-refresh gaming).
        {
            let bgra_1080p = make_bgra_test_texture(&d3d11, 1920, 1080);
            let settings = ReplaySettings {
                codec: VideoCodec::H264,
                fps: 160,
                bitrate_mbps: 20,
                smart_bitrate: true,
                ..Default::default()
            };
            let mut enc = DirectNvencEncoder::new(&d3d11, 1920, 1080, true, &settings)
                .expect("Direct NVENC 1080p160 init");
            let dur_160 = HNS_PER_SECOND / 160;
            let mut packets = Vec::new();
            for i in 0..3_i64 {
                enc.submit_texture(&bgra_1080p, QpcTimestamp::from_hns(i * dur_160), dur_160)
                    .expect("submit 1080p160 BGRA frame");
                enc.drain_packets(&mut packets).expect("drain 1080p160");
            }
            let avc = enc.finish(&mut packets).expect("finish 1080p160");
            assert!(!avc.sps.is_empty());
            assert_eq!(packets.len(), 3);
            assert!(packets[0].is_keyframe);
        }

        // 5. Test Direct NVENC HEVC 10-bit HDR (P010 BT.2020 PQ) via GpuColorConverter(P010).
        if codecs.hevc_10bit && d3d11.nv12_support().is_hdr_p010_ready() {
            let mut converter = replay_capture::GpuColorConverter::new_scaled_with_format(
                &d3d11,
                width,
                height,
                width,
                height,
                60,
                1,
                replay_capture::YuvOutputFormat::P010,
            )
            .expect("GpuColorConverter P010");
            let settings = ReplaySettings {
                codec: VideoCodec::Hevc,
                hdr_10bit: true,
                fps: 60,
                bitrate_mbps: 20,
                smart_bitrate: true,
                ..Default::default()
            };
            let mut enc = DirectNvencEncoder::new(&d3d11, width, height, false, &settings)
                .expect("Direct NVENC HEVC 10-bit HDR init");
            assert!(enc.encoder_name().contains("10-bit HDR P010"));

            let mut packets = Vec::new();
            for i in 0..4_i64 {
                let p010 = converter
                    .convert_bgra_to_nv12_for_frame(&bgra, i as u64)
                    .expect("convert -> P010");
                enc.submit_texture(&p010, QpcTimestamp::from_hns(i * frame_dur), frame_dur)
                    .expect("submit HEVC 10-bit P010 frame");
                enc.drain_packets(&mut packets).expect("drain HEVC 10-bit");
            }
            let cfg = enc
                .video_codec_config()
                .expect("HEVC Main10 VPS/SPS/PPS config must be available");
            assert!(cfg.is_hdr_10bit(), "HEVC 10-bit config must set hdr_10bit");
            assert_eq!(packets.len(), 4);
            assert!(packets[0].is_keyframe);
        }
    }
}
