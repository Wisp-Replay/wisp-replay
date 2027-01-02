use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use replay_core::FrameMeta;
use tracing::warn;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEX2D_VPIV,
    D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
    ID3D11DeviceContext, ID3D11Resource, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows_core::{BOOL, Interface};

use crate::d3d11::D3d11Context;
use crate::wgc::{CaptureError, GpuFrameTap};

/// Number of NV12 textures kept in the GPU conversion ring at <= 60 FPS (keeps VRAM minimal).
const NV12_RING_SIZE_DEFAULT: usize = 4;
/// Deeper NV12 ring at high FPS (> 60 FPS, up to 160 FPS) so async hardware MFTs never stall.
const NV12_RING_SIZE_HIGH_FPS: usize = 6;

/// Output YUV 4:2:0 pixel format produced by [`GpuColorConverter`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum YuvOutputFormat {
    /// Standard 8-bit SDR (`DXGI_FORMAT_NV12`, BT.709 studio range).
    #[default]
    Nv12,
    /// 10-bit HDR (`DXGI_FORMAT_P010`, BT.2020 PQ / SMPTE ST 2084 studio range).
    P010,
}

impl YuvOutputFormat {
    const fn dxgi_format(self) -> DXGI_FORMAT {
        match self {
            Self::Nv12 => DXGI_FORMAT_NV12,
            Self::P010 => DXGI_FORMAT_P010,
        }
    }
}

/// Query the actual hardware dimensions `(width, height)` of an `ID3D11Texture2D` via `GetDesc`.
#[must_use]
pub fn texture_dimensions(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` is a valid live `ID3D11Texture2D`; `GetDesc` writes to our stack struct.
    unsafe {
        texture.GetDesc(&mut desc);
    }
    (desc.Width, desc.Height)
}

/// GPU-only BGRA/FP16 -> NV12/P010 color converter and hardware scaler using `ID3D11VideoProcessor`.
///
/// Allocates a fixed ring of NV12 or P010 `ID3D11Texture2D` surfaces once on the shared `ID3D11Device`,
/// caches `ID3D11VideoProcessorInputView`s for the triple-buffered handoff textures (avoiding
/// per-frame COM kernel allocations/frees), scales cleanly in a single GPU pass when output
/// dimensions differ from capture dimensions, and performs zero CPU pixel copies on the hot path.
pub struct GpuColorConverter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    nv12_textures: Vec<ID3D11Texture2D>,
    output_views: Vec<ID3D11VideoProcessorOutputView>,
    /// Cached `(texture_raw_ptr, retained_texture, input_view, tex_width, tex_height)` entries.
    cached_input_views: Vec<(
        usize,
        ID3D11Texture2D,
        ID3D11VideoProcessorInputView,
        u32,
        u32,
    )>,
    input_size: (u32, u32),
    last_input_format: Option<DXGI_FORMAT>,
    next_slot: usize,
    last_converted: Option<(u64, (u32, u32), usize)>,
    output_frame_index: u32,
}

impl GpuColorConverter {
    /// Create a native-resolution GPU BGRA -> NV12 converter targeting `(width, height)`.
    pub fn new(
        d3d11: &D3d11Context,
        width: u32,
        height: u32,
        fps: u32,
    ) -> Result<Self, CaptureError> {
        Self::new_scaled(d3d11, width, height, width, height, fps)
    }

    /// Create a GPU BGRA -> NV12 converter & single-pass hardware scaler from
    /// `(input_width, input_height)` to `(output_width, output_height)` (even NV12 dimensions).
    pub fn new_scaled(
        d3d11: &D3d11Context,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        fps: u32,
    ) -> Result<Self, CaptureError> {
        let ring_size = if fps > 60 {
            NV12_RING_SIZE_HIGH_FPS
        } else {
            NV12_RING_SIZE_DEFAULT
        };
        Self::new_scaled_with_ring_size(
            d3d11,
            input_width,
            input_height,
            output_width,
            output_height,
            fps,
            ring_size,
        )
    }

    /// Create a GPU BGRA -> NV12 converter & single-pass hardware scaler with an explicit NV12
    /// surface ring size (use `1` for synchronous encoders such as Direct NVENC to minimize VRAM
    /// and driver resource registration overhead, or `4..=6` for async MFT encoders).
    pub fn new_scaled_with_ring_size(
        d3d11: &D3d11Context,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        fps: u32,
        ring_size: usize,
    ) -> Result<Self, CaptureError> {
        Self::new_scaled_with_format(
            d3d11,
            input_width,
            input_height,
            output_width,
            output_height,
            fps,
            ring_size,
            YuvOutputFormat::Nv12,
        )
    }

    /// Create a GPU color converter & single-pass hardware scaler targeting either 8-bit SDR
    /// (`NV12`, BT.709) or 10-bit HDR (`P010`, BT.2020 PQ).
    #[allow(clippy::too_many_arguments)]
    pub fn new_scaled_with_format(
        d3d11: &D3d11Context,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        fps: u32,
        ring_size: usize,
        output_format: YuvOutputFormat,
    ) -> Result<Self, CaptureError> {
        let in_w = input_width.max(2);
        let in_h = input_height.max(2);
        let even_w = (output_width & !1).max(2);
        let even_h = (output_height & !1).max(2);
        let ring_size = ring_size.max(1);

        let video_device: ID3D11VideoDevice =
            d3d11
                .device()
                .cast()
                .map_err(|source| CaptureError::Win32 {
                    context: "ID3D11Device::cast::<ID3D11VideoDevice>",
                    source,
                })?;
        let video_context: ID3D11VideoContext =
            d3d11
                .immediate_context()
                .cast()
                .map_err(|source| CaptureError::Win32 {
                    context: "ID3D11DeviceContext::cast::<ID3D11VideoContext>",
                    source,
                })?;

        // Prefer `OPTIMAL_QUALITY` when scaling (crisp 4K -> 1440p/1080p/720p and
        // 1440p -> 1080p/720p downscaling) and `PLAYBACK_NORMAL` for 1:1 color conversion
        // (lower GPU cost at 1440p160), falling back seamlessly if a driver rejects it.
        let is_scaling = in_w != even_w || in_h != even_h;
        let preferred_usage = if is_scaling {
            D3D11_VIDEO_USAGE_OPTIMAL_QUALITY
        } else {
            D3D11_VIDEO_USAGE_PLAYBACK_NORMAL
        };
        let mut content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            },
            OutputWidth: even_w,
            OutputHeight: even_h,
            Usage: preferred_usage,
        };

        // SAFETY: `content_desc` is a valid stack descriptor for progressive 4:2:0 video processing.
        let enumerator = match unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
        {
            Ok(e) => e,
            Err(_) => {
                content_desc.Usage = D3D11_VIDEO_USAGE_PLAYBACK_NORMAL;
                unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }.map_err(
                    |source| CaptureError::Win32 {
                        context: "ID3D11VideoDevice::CreateVideoProcessorEnumerator",
                        source,
                    },
                )?
            }
        };

        // SAFETY: `enumerator` was just created on `video_device`.
        let processor =
            unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }.map_err(|source| {
                CaptureError::Win32 {
                    context: "ID3D11VideoDevice::CreateVideoProcessor",
                    source,
                }
            })?;

        // Set explicit source/destination/target rects and disable driver auto-processing
        // (denoise/dynamic-contrast/edge-enhancement TV filters that blur sharp PC game text/HUD).
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: in_w as i32,
            bottom: in_h as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: even_w as i32,
            bottom: even_h as i32,
        };
        // SAFETY: `processor` belongs to `video_device`/`video_context`; RECTs are valid stack values.
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
        }

        // Configure explicit SDR BT.709 or HDR BT.2020 PQ color space when `ID3D11VideoContext1` is present.
        let (default_in_cs, out_cs) = match output_format {
            YuvOutputFormat::Nv12 => (
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            ),
            YuvOutputFormat::P010 => (
                DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
            ),
        };
        if let Ok(vc1) = video_context.cast::<ID3D11VideoContext1>() {
            // SAFETY: `processor` belongs to `video_device`/`vc1`.
            unsafe {
                vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, default_in_cs);
                vc1.VideoProcessorSetOutputColorSpace1(&processor, out_cs);
            }
        }

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: even_w,
            Height: even_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: output_format.dxgi_format(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };

        let mut nv12_textures = Vec::with_capacity(ring_size);
        let mut output_views = Vec::with_capacity(ring_size);

        for _ in 0..ring_size {
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            // SAFETY: `tex_desc` is a valid default-usage NV12 texture descriptor; output slot is stack memory.
            unsafe {
                d3d11
                    .device()
                    .CreateTexture2D(&tex_desc, None, Some(&mut tex_opt))
            }
            .map_err(|source| CaptureError::Win32 {
                context: "ID3D11Device::CreateTexture2D(NV12)",
                source,
            })?;
            let tex = tex_opt.ok_or(CaptureError::MissingD3d11Device)?;
            let resource: ID3D11Resource = tex.cast().map_err(|source| CaptureError::Win32 {
                context: "ID3D11Texture2D::cast::<ID3D11Resource>",
                source,
            })?;

            let mut view_opt: Option<ID3D11VideoProcessorOutputView> = None;
            // SAFETY: `resource` is a render-target-bound NV12 texture on the same device.
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &resource,
                    &enumerator,
                    &out_view_desc,
                    Some(&mut view_opt),
                )
            }
            .map_err(|source| CaptureError::Win32 {
                context: "ID3D11VideoDevice::CreateVideoProcessorOutputView",
                source,
            })?;
            let view = view_opt.ok_or(CaptureError::MissingD3d11Device)?;

            nv12_textures.push(tex);
            output_views.push(view);
        }

        Ok(Self {
            video_device,
            video_context,
            enumerator,
            processor,
            nv12_textures,
            output_views,
            cached_input_views: Vec::with_capacity(4),
            input_size: (in_w, in_h),
            last_input_format: None,
            next_slot: 0,
            last_converted: None,
            output_frame_index: 0,
        })
    }

    /// Query whether the active GPU's `ID3D11VideoProcessor` supports `format` as an input surface
    /// (e.g. `DXGI_FORMAT_NV12` for direct zero-RGB-roundtrip DXVA scaling).
    #[must_use]
    pub fn supports_input_format(&self, format: DXGI_FORMAT) -> bool {
        // SAFETY: Read-only D3D11 capability query on our live video processor enumerator.
        unsafe { self.enumerator.CheckVideoProcessorFormat(format) }
            .is_ok_and(|flags| (flags & (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32)) != 0)
    }

    fn update_source_rect(&mut self, eff_src: (u32, u32)) {
        if eff_src.0 > 0 && eff_src.1 > 0 && eff_src != self.input_size {
            self.input_size = eff_src;
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: eff_src.0 as i32,
                bottom: eff_src.1 as i32,
            };
            // SAFETY: Updates source scaling rect on our active `ID3D11VideoProcessor`.
            unsafe {
                self.video_context.VideoProcessorSetStreamSourceRect(
                    &self.processor,
                    0,
                    true,
                    Some(&src_rect),
                );
            }
        }
    }

    fn prepare_input_view(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        source_size: Option<(u32, u32)>,
        cache_view: bool,
    ) -> Result<(ID3D11VideoProcessorInputView, (u32, u32)), CaptureError> {
        let key = bgra_texture.as_raw() as usize;
        if cache_view
            && let Some((_, _, view, tex_w, tex_h)) = self
                .cached_input_views
                .iter()
                .find(|(k, _, _, _, _)| *k == key)
                .cloned()
        {
            let eff_src = match source_size {
                Some((cw, ch)) if cw > 0 && ch > 0 => (cw.min(tex_w), ch.min(tex_h)),
                _ => (tex_w, tex_h),
            };
            self.update_source_rect(eff_src);
            return Ok((view, eff_src));
        }

        // Query actual hardware dimensions and format for newly encountered textures.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `bgra_texture` is a valid D3D11 texture; `GetDesc` writes to a stack struct.
        unsafe {
            bgra_texture.GetDesc(&mut desc);
        }
        let eff_src = match source_size {
            Some((cw, ch)) if cw > 0 && ch > 0 => (cw.min(desc.Width), ch.min(desc.Height)),
            _ => (desc.Width, desc.Height),
        };
        self.update_source_rect(eff_src);

        // Automatically match stream input color space to the arriving texture format
        // (scRGB linear FP16 for HDR WGC, PQ RGB10A2, NV12 BT.709, P010 BT.2020 PQ, or sRGB BGRA8).
        if self.last_input_format != Some(desc.Format) {
            self.last_input_format = Some(desc.Format);
            if let Ok(vc1) = self.video_context.cast::<ID3D11VideoContext1>() {
                let in_cs = if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
                } else if desc.Format == DXGI_FORMAT_R10G10B10A2_UNORM {
                    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                } else if desc.Format == DXGI_FORMAT_NV12 {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                } else if desc.Format == DXGI_FORMAT_P010 {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020
                } else {
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                };
                // SAFETY: `self.processor` belongs to `self.video_context`/`vc1`.
                unsafe {
                    vc1.VideoProcessorSetStreamColorSpace1(&self.processor, 0, in_cs);
                }
            }
        }

        let input_res: ID3D11Resource =
            bgra_texture.cast().map_err(|source| CaptureError::Win32 {
                context: "ID3D11Texture2D::cast::<ID3D11Resource>",
                source,
            })?;

        let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };

        let mut in_view_opt: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: `input_res` is a BGRA texture on the same `ID3D11Device`.
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                &input_res,
                &self.enumerator,
                &in_view_desc,
                Some(&mut in_view_opt),
            )
        }
        .map_err(|source| CaptureError::Win32 {
            context: "ID3D11VideoDevice::CreateVideoProcessorInputView",
            source,
        })?;
        let in_view = in_view_opt.ok_or(CaptureError::MissingD3d11Device)?;

        if cache_view {
            // Bound cache to 4 textures so window resizes never retain old BGRA textures.
            if self.cached_input_views.len() >= 4 {
                self.cached_input_views.remove(0);
            }
            self.cached_input_views.push((
                key,
                bgra_texture.clone(),
                in_view.clone(),
                desc.Width,
                desc.Height,
            ));
        }
        Ok((in_view, eff_src))
    }

    /// Convert a BGRA `ID3D11Texture2D` into the next NV12 `ID3D11Texture2D` in the GPU ring.
    pub fn convert_bgra_to_nv12(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, CaptureError> {
        self.convert_bgra_to_nv12_with_source_rect(bgra_texture, None)
            .map(|(tex, _)| tex)
    }

    /// Number of NV12/P010 output textures in this converter's GPU ring.
    #[must_use]
    pub fn slot_count(&self) -> usize {
        self.nv12_textures.len()
    }

    /// Borrow the pre-allocated NV12/P010 output texture at `slot`.
    #[must_use]
    pub fn slot_texture(&self, slot: usize) -> &ID3D11Texture2D {
        &self.nv12_textures[slot]
    }

    /// Drop cached input views (call on WGC pool resize/teardown so old surfaces release promptly).
    pub fn clear_input_view_cache(&mut self) {
        self.cached_input_views.clear();
        self.last_converted = None;
    }

    /// Convert a persistent owned `bgra_texture` into a caller-selected `slot`, caching its
    /// `ID3D11VideoProcessorInputView` across frames.
    pub fn convert_into_slot(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        slot: usize,
        source_size: Option<(u32, u32)>,
    ) -> Result<(ID3D11Texture2D, (u32, u32)), CaptureError> {
        self.convert_into_slot_inner(bgra_texture, slot, source_size, true)
    }

    /// Convert an ephemeral `bgra_texture` (such as a WGC frame-pool surface) into `slot` using a
    /// transient `ID3D11VideoProcessorInputView` that drops immediately after `VideoProcessorBlt`.
    ///
    /// Never retains COM references to `bgra_texture` in `cached_input_views`, preventing WGC
    /// pool texture pinning when `Direct3D11CaptureFrame::Close()` returns the surface to DWM.
    pub fn convert_ephemeral_into_slot(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        slot: usize,
        source_size: Option<(u32, u32)>,
    ) -> Result<(ID3D11Texture2D, (u32, u32)), CaptureError> {
        self.convert_into_slot_inner(bgra_texture, slot, source_size, false)
    }

    fn convert_into_slot_inner(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        slot: usize,
        source_size: Option<(u32, u32)>,
        cache_view: bool,
    ) -> Result<(ID3D11Texture2D, (u32, u32)), CaptureError> {
        let (in_view, eff_src) = self.prepare_input_view(bgra_texture, source_size, cache_view)?;

        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            pInputSurface: ManuallyDrop::new(Some(in_view)),
            ..Default::default()
        }];

        // SAFETY: `processor`, `output_views[slot]`, and `streams[0].pInputSurface` all live on
        // the same multithread-protected D3D11 device.
        let blit_res = unsafe {
            self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.output_views[slot],
                self.output_frame_index,
                &streams,
            )
        };

        // Always release the `ManuallyDrop` input view so COM refcounts never leak.
        // SAFETY: `streams[0].pInputSurface` was initialized above and is never read again.
        unsafe {
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
        }

        blit_res.map_err(|source| CaptureError::Win32 {
            context: "ID3D11VideoContext::VideoProcessorBlt",
            source,
        })?;

        self.output_frame_index = self.output_frame_index.wrapping_add(1);
        Ok((self.nv12_textures[slot].clone(), eff_src))
    }

    fn convert_bgra_to_nv12_with_source_rect(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        source_size: Option<(u32, u32)>,
    ) -> Result<(ID3D11Texture2D, (u32, u32)), CaptureError> {
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.nv12_textures.len();
        self.convert_into_slot(bgra_texture, slot, source_size)
    }

    /// Convert a BGRA `ID3D11Texture2D` into NV12, or reuse the already-converted GPU NV12
    /// surface if `frame_index` matches the previously converted WGC frame (skips redundant
    /// GPU `VideoProcessorBlt` work during static/idle screens, especially at 120–160 FPS).
    pub fn convert_bgra_to_nv12_for_frame(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        frame_index: u64,
    ) -> Result<ID3D11Texture2D, CaptureError> {
        self.convert_bgra_to_nv12_for_frame_with_source_rect(bgra_texture, frame_index, None)
    }

    /// Convert a BGRA `ID3D11Texture2D` into NV12 using an explicit active `source_size`
    /// (clamped to actual `ID3D11Texture2D` dimensions), reusing the cached slot when both
    /// `frame_index` and active source rect match.
    pub fn convert_bgra_to_nv12_for_frame_with_source_rect(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        frame_index: u64,
        source_size: Option<(u32, u32)>,
    ) -> Result<ID3D11Texture2D, CaptureError> {
        let key = bgra_texture.as_raw() as usize;
        let tex_dims = self
            .cached_input_views
            .iter()
            .find(|(k, _, _, _, _)| *k == key)
            .map(|(_, _, _, w, h)| (*w, *h))
            .unwrap_or_else(|| texture_dimensions(bgra_texture));
        let eff_src = match source_size {
            Some((cw, ch)) if cw > 0 && ch > 0 => (cw.min(tex_dims.0), ch.min(tex_dims.1)),
            _ => tex_dims,
        };
        if let Some((last_idx, last_src, last_slot)) = self.last_converted
            && last_idx == frame_index
            && last_src == eff_src
        {
            return Ok(self.nv12_textures[last_slot].clone());
        }
        let slot = self.next_slot;
        let (tex, used_src) =
            self.convert_bgra_to_nv12_with_source_rect(bgra_texture, Some(eff_src))?;
        self.last_converted = Some((frame_index, used_src, slot));
        Ok(tex)
    }
}

/// Thin private wrapper marking free-threaded D3D11 COM interfaces `Send` when accessed
/// on a `SetMultithreadProtected(true)` device under mutex synchronization.
struct SendD3d<T>(T);

// SAFETY: `ID3D11Device`, `ID3D11DeviceContext` (with `ID3D11Multithread::SetMultithreadProtected(true)`),
// and `ID3D11Texture2D` are free-threaded D3D11 COM objects (they do not use WinRT agile proxy stubs);
// all cross-thread access in `LatestFrameInner` is additionally serialized by a `Mutex`.
unsafe impl<T: Interface> Send for SendD3d<T> {}

/// Wrapper marking [`GpuColorConverter`] `Send` when strictly guarded by `LatestFrameInner`'s
/// mutex on a multithread-protected D3D11 device.
struct SendConverter(GpuColorConverter);

// SAFETY: Every field inside `GpuColorConverter` is a free-threaded D3D11 COM interface created on
// a `SetMultithreadProtected(true)` device, and all access is serialized under `LatestFrameInner`.
unsafe impl Send for SendConverter {}

/// Status of a one-shot direct-YUV ROI staging copy requested via
/// [`LatestFrameSlot::request_direct_yuv_roi_copy`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DirectYuvRoiStatus {
    /// No direct-YUV ROI copy has been requested (or the request was cleared).
    #[default]
    Idle,
    /// Request is armed and waiting for the next arriving WGC frame to copy the ROI sub-rect.
    Pending(u64),
    /// WGC executed `CopySubresourceRegion` into the caller's staging texture for this token.
    Completed(u64),
    /// Arriving WGC surface dimensions or format differed from the caller's expected surface
    /// (e.g. mid-match resolution resize or HDR switch); caller should reallocate its staging slot.
    SurfaceMismatch(u64),
}

/// Snapshot of direct-YUV tap GPU copy counters for diagnostics and verification.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DirectYuvTapStats {
    pub full_bgra_copies: u64,
    pub full_bgra_copy_bytes: u64,
    pub roi_copies: u64,
    pub roi_copy_bytes: u64,
    pub has_full_bgra_texture: bool,
}

struct PendingDirectYuvRoiCopy {
    token: u64,
    dst_staging: SendD3d<ID3D11Texture2D>,
    src_box: D3D11_BOX,
    expected_size: (u32, u32),
    expected_format: DXGI_FORMAT,
}

/// Direct single-pass WGC -> NV12/P010 handoff state.
///
/// Eliminates the intermediate full-screen BGRA `CopyResource` and 3 BGRA handoff textures on
/// AMD AMF, Intel QSV, scaled, and HDR pipelines (saving ~19 MB VRAM at 1080p, ~59% GPU memory
/// bandwidth, and ~3× GPU copy+convert time on integrated GPUs).
struct DirectYuvState {
    converter: SendConverter,
    /// Ring of recently encoded NV12/P010 slot indices protected from WGC overwrite while an
    /// asynchronous hardware MFT may still be reading them.
    encoder_protected: VecDeque<usize>,
    protected_depth: usize,
    last_src_size: (u32, u32),
    last_src_format: DXGI_FORMAT,
    last_conversion_us: u64,
    conversion_errors: u64,
    /// Legacy full-frame lazy BGRA copy flag (kept for compatibility; Valorant auto-clip uses
    /// `pending_roi_copy` below so direct-YUV allocates 0 full-screen BGRA textures).
    want_bgra_tap: bool,
    bgra_tap_slot: Option<SendD3d<ID3D11Texture2D>>,
    bgra_tap_size: (u32, u32),
    bgra_tap_format: DXGI_FORMAT,
    /// One-shot gated ROI `CopySubresourceRegion` directly into the consumer's staging texture
    /// (5 Hz Valorant killfeed ROI = 9.3% of screen, 0 full-screen BGRA textures, 0 extra copies
    /// on the other 55–155 frames/sec).
    pending_roi_copy: Option<PendingDirectYuvRoiCopy>,
    roi_copy_status: DirectYuvRoiStatus,
    full_bgra_copies: u64,
    full_bgra_copy_bytes: u64,
    roi_copies: u64,
    roi_copy_bytes: u64,
    /// One-shot native BGRA/FP16 snapshot request for on-demand screenshots in direct-YUV mode
    /// (zero persistent BGRA VRAM while idle).
    one_shot_raw_requested: bool,
    one_shot_raw_result: Option<(SendD3d<ID3D11Texture2D>, FrameMeta)>,
    #[cfg(test)]
    last_frame_ops: Vec<&'static str>,
}

struct LatestFrameInner {
    device: SendD3d<ID3D11Device>,
    context: SendD3d<ID3D11DeviceContext>,
    // Triple-buffered GPU-local handoff textures (BGRA8 SDR or RGBA16F HDR) used in direct-BGRA
    // mode (Direct NVENC native SDR) and during initial startup before `enable_direct_yuv_handoff`
    // drops them to free 100% of BGRA handoff VRAM.
    slots: [Option<SendD3d<ID3D11Texture2D>>; 3],
    slot_size: (u32, u32),
    slot_format: DXGI_FORMAT,
    active_slot: usize,
    pinned_slot: Option<usize>,
    latest_meta: Option<FrameMeta>,
    /// Active single-pass WGC -> NV12/P010 converter when `direct_bgra_active == false`.
    direct_yuv: Option<DirectYuvState>,
    /// Incremented whenever the engine wakes the waiter early (e.g. incoming command/shutdown).
    wake_generation: u64,
}

/// RAII lease pinning one GPU texture slot in [`LatestFrameSlot`] so WGC can never overwrite
/// the surface while `GpuColorConverter` or the hardware encoder is reading from it.
pub struct PinnedGpuFrame {
    texture: ID3D11Texture2D,
    meta: FrameMeta,
    slot_idx: usize,
    preconverted_yuv: bool,
    conversion_us: u64,
    src_tex_size: (u32, u32),
    inner: Arc<Mutex<LatestFrameInner>>,
}

impl PinnedGpuFrame {
    #[must_use]
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    #[must_use]
    pub const fn meta(&self) -> FrameMeta {
        self.meta
    }

    /// True when this pinned surface is already GPU-converted to NV12/P010 directly from WGC
    /// (zero intermediate BGRA `CopyResource` pass).
    #[must_use]
    pub const fn is_preconverted_yuv(&self) -> bool {
        self.preconverted_yuv
    }

    /// Slot index inside the direct YUV ring (used with [`LatestFrameSlot::mark_yuv_slot_encoded`]).
    #[must_use]
    pub const fn slot_idx(&self) -> usize {
        self.slot_idx
    }

    /// CPU submission duration of the direct WGC -> NV12/P010 `VideoProcessorBlt` in microseconds.
    #[must_use]
    pub const fn conversion_duration(&self) -> Duration {
        Duration::from_micros(self.conversion_us)
    }

    /// Actual source WGC texture dimensions observed when this frame was captured/converted.
    #[must_use]
    pub const fn source_texture_size(&self) -> (u32, u32) {
        self.src_tex_size
    }
}

impl Drop for PinnedGpuFrame {
    fn drop(&mut self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.pinned_slot == Some(self.slot_idx) {
            guard.pinned_slot = None;
        }
    }
}

/// Thread-safe handle for reading or awaiting the latest GPU-resident BGRA or direct-YUV texture
/// captured by WGC without stalling the WGC `FrameArrived` callback or performing CPU copies.
#[derive(Clone)]
pub struct LatestFrameSlot {
    inner: Arc<Mutex<LatestFrameInner>>,
    frame_notify: Arc<Condvar>,
}

impl LatestFrameSlot {
    /// Create a paired `(LatestFrameSlot, LatestFrameTap)` bound to `d3d11`.
    pub fn create(d3d11: &D3d11Context) -> Result<(Self, LatestFrameTap), CaptureError> {
        let inner = Arc::new(Mutex::new(LatestFrameInner {
            device: SendD3d(d3d11.device().clone()),
            context: SendD3d(d3d11.immediate_context().clone()),
            slots: [None, None, None],
            slot_size: (0, 0),
            slot_format: DXGI_FORMAT_B8G8R8A8_UNORM,
            active_slot: 0,
            pinned_slot: None,
            latest_meta: None,
            direct_yuv: None,
            wake_generation: 0,
        }));
        let frame_notify = Arc::new(Condvar::new());
        Ok((
            Self {
                inner: Arc::clone(&inner),
                frame_notify: Arc::clone(&frame_notify),
            },
            LatestFrameTap {
                inner,
                frame_notify,
            },
        ))
    }

    /// Switch this handoff slot from 3-texture BGRA `CopyResource` mode to direct single-pass
    /// WGC -> NV12/P010 conversion, immediately releasing all 3 BGRA handoff textures.
    ///
    /// `converter` should be created with `ring_size >= protected_depth + 3` so WGC always has a
    /// guaranteed-free output slot while up to `protected_depth + 1` frames remain in flight in an
    /// asynchronous hardware MFT (`AMDh264Encoder`, Intel QSV, etc.).
    pub fn enable_direct_yuv_handoff(
        &self,
        mut converter: GpuColorConverter,
        protected_depth: usize,
    ) -> Result<(), CaptureError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut last_src_size = guard.slot_size;
        let last_src_format = guard.slot_format;
        let mut last_conversion_us = 0_u64;

        // Seed slot 0 from the initial startup BGRA frame so static desktops encode immediately
        // before dropping the 3 BGRA handoff textures.
        if let (Some(meta), Some(bgra_ref)) = (guard.latest_meta, &guard.slots[guard.active_slot]) {
            let started = Instant::now();
            let (_, eff_src) = converter.convert_ephemeral_into_slot(
                &bgra_ref.0,
                0,
                Some((meta.width, meta.height)),
            )?;
            last_conversion_us = started.elapsed().as_micros() as u64;
            if last_src_size == (0, 0) {
                last_src_size = eff_src;
            }
            converter.clear_input_view_cache();
            guard.active_slot = 0;
        } else {
            guard.active_slot = 0;
        }

        // Release all 3 BGRA handoff textures immediately (~25 MB VRAM saved at 1080p) and flush
        // D3D11 so the driver reclaims the startup BGRA allocations promptly on low-VRAM iGPUs.
        guard.slots = [None, None, None];
        guard.slot_size = (0, 0);
        guard.pinned_slot = None;
        // SAFETY: `Flush` on a multithread-protected immediate context has no unsafe preconditions.
        unsafe {
            guard.context.0.Flush();
        }
        guard.direct_yuv = Some(DirectYuvState {
            converter: SendConverter(converter),
            encoder_protected: VecDeque::with_capacity(protected_depth + 1),
            protected_depth,
            last_src_size,
            last_src_format,
            last_conversion_us,
            conversion_errors: 0,
            want_bgra_tap: false,
            bgra_tap_slot: None,
            bgra_tap_size: (0, 0),
            bgra_tap_format: DXGI_FORMAT_B8G8R8A8_UNORM,
            pending_roi_copy: None,
            roi_copy_status: DirectYuvRoiStatus::Idle,
            full_bgra_copies: 0,
            full_bgra_copy_bytes: 0,
            roi_copies: 0,
            roi_copy_bytes: 0,
            one_shot_raw_requested: false,
            one_shot_raw_result: None,
            #[cfg(test)]
            last_frame_ops: Vec::new(),
        });
        Ok(())
    }

    /// True when this handoff slot is operating in direct single-pass WGC -> NV12/P010 mode
    /// (no persistent full-screen BGRA handoff textures).
    #[must_use]
    pub fn is_direct_yuv(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .direct_yuv
            .is_some()
    }

    /// Latest source WGC surface `(width, height, format)` observed in direct-YUV mode.
    #[must_use]
    pub fn direct_yuv_source_info(&self) -> Option<(u32, u32, DXGI_FORMAT)> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let yuv = guard.direct_yuv.as_ref()?;
        if yuv.last_src_size.0 == 0 || yuv.last_src_size.1 == 0 {
            return None;
        }
        Some((
            yuv.last_src_size.0,
            yuv.last_src_size.1,
            yuv.last_src_format,
        ))
    }

    /// Current status of the direct-YUV gated ROI staging copy request.
    #[must_use]
    pub fn direct_yuv_roi_status(&self) -> DirectYuvRoiStatus {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .direct_yuv
            .as_ref()
            .map_or(DirectYuvRoiStatus::Idle, |y| y.roi_copy_status)
    }

    /// Arm a one-shot gated `CopySubresourceRegion` on the next arriving direct-YUV WGC frame
    /// directly into the caller's staging texture (`dst_staging`), avoiding any full-screen BGRA
    /// allocation or per-frame `CopyResource`.
    pub fn request_direct_yuv_roi_copy(
        &self,
        token: u64,
        dst_staging: ID3D11Texture2D,
        src_box: D3D11_BOX,
        expected_size: (u32, u32),
        expected_format: DXGI_FORMAT,
    ) -> bool {
        if src_box.left >= src_box.right
            || src_box.top >= src_box.bottom
            || src_box.right > expected_size.0
            || src_box.bottom > expected_size.1
        {
            return false;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(ref mut yuv) = guard.direct_yuv else {
            return false;
        };
        yuv.pending_roi_copy = Some(PendingDirectYuvRoiCopy {
            token,
            dst_staging: SendD3d(dst_staging),
            src_box,
            expected_size,
            expected_format,
        });
        yuv.roi_copy_status = DirectYuvRoiStatus::Pending(token);
        true
    }

    /// Cancel any armed direct-YUV ROI staging copy and release the staging texture reference
    /// immediately (guaranteeing 0 B retained VRAM when idle or disabled).
    pub fn clear_direct_yuv_roi_copy(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref mut yuv) = guard.direct_yuv {
            yuv.pending_roi_copy = None;
            yuv.roi_copy_status = DirectYuvRoiStatus::Idle;
        }
    }

    /// Read direct-YUV tap copy counters (full-frame BGRA copies vs gated ROI sub-rect copies).
    #[must_use]
    pub fn direct_yuv_tap_stats(&self) -> DirectYuvTapStats {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .direct_yuv
            .as_ref()
            .map_or_else(DirectYuvTapStats::default, |yuv| DirectYuvTapStats {
                full_bgra_copies: yuv.full_bgra_copies,
                full_bgra_copy_bytes: yuv.full_bgra_copy_bytes,
                roi_copies: yuv.roi_copies,
                roi_copy_bytes: yuv.roi_copy_bytes,
                has_full_bgra_texture: yuv.bgra_tap_slot.is_some(),
            })
    }

    /// Enable or disable the single lazy BGRA snapshot texture in direct-YUV mode (prefer
    /// [`Self::request_direct_yuv_roi_copy`] for low-rate ROI taps so 0 full-screen BGRA textures
    /// are allocated).
    pub fn set_bgra_tap_needed(&self, needed: bool) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref mut yuv) = guard.direct_yuv {
            yuv.want_bgra_tap = needed;
            if !needed {
                yuv.bgra_tap_slot = None;
                yuv.bgra_tap_size = (0, 0);
            }
        }
    }

    /// Record that `slot_idx` was just submitted to the hardware encoder so WGC will not overwrite
    /// it until `protected_depth` newer frames have been submitted.
    pub fn mark_yuv_slot_encoded(&self, slot_idx: usize) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(ref mut yuv) = guard.direct_yuv else {
            return;
        };
        if yuv.protected_depth == 0 {
            return;
        }
        if let Some(pos) = yuv.encoder_protected.iter().position(|&s| s == slot_idx) {
            yuv.encoder_protected.remove(pos);
        }
        yuv.encoder_protected.push_back(slot_idx);
        while yuv.encoder_protected.len() > yuv.protected_depth {
            yuv.encoder_protected.pop_front();
        }
    }

    /// Snapshot the latest GPU BGRA texture and its metadata (or `None` before the first frame
    /// arrives or when direct-YUV mode has no active BGRA tap).
    pub fn latest(&self) -> Result<Option<(ID3D11Texture2D, FrameMeta)>, CaptureError> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(meta) = guard.latest_meta else {
            return Ok(None);
        };
        if let Some(ref yuv) = guard.direct_yuv {
            let Some(ref bgra) = yuv.bgra_tap_slot else {
                return Ok(None);
            };
            return Ok(Some((bgra.0.clone(), meta)));
        }
        let Some(tex_ref) = &guard.slots[guard.active_slot] else {
            return Ok(None);
        };
        Ok(Some((tex_ref.0.clone(), meta)))
    }

    /// Snapshot the latest native-resolution BGRA8/FP16 GPU texture for an on-demand screenshot.
    ///
    /// In direct-YUV mode (where persistent BGRA handoff textures are omitted to save VRAM),
    /// requests a single transient copy on the next arriving WGC frame up to `timeout` so window,
    /// secondary-monitor, and 10-bit HDR screenshots retain native quality with 0 B idle VRAM.
    pub fn capture_raw_frame(
        &self,
        timeout: Duration,
    ) -> Result<Option<(ID3D11Texture2D, FrameMeta)>, CaptureError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(meta) = guard.latest_meta else {
            return Ok(None);
        };
        if let Some(ref mut yuv) = guard.direct_yuv {
            if let Some(ref bgra) = yuv.bgra_tap_slot {
                return Ok(Some((bgra.0.clone(), meta)));
            }
            if timeout.is_zero() {
                return Ok(None);
            }
            yuv.one_shot_raw_result = None;
            yuv.one_shot_raw_requested = true;
            let (mut guard, _) = self
                .frame_notify
                .wait_timeout_while(guard, timeout, |g| {
                    g.direct_yuv.as_ref().is_some_and(|y| {
                        y.one_shot_raw_requested
                            && y.one_shot_raw_result.is_none()
                            && y.bgra_tap_slot.is_none()
                    })
                })
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let latest_meta = guard.latest_meta;
            if let Some(ref mut yuv) = guard.direct_yuv {
                yuv.one_shot_raw_requested = false;
                if let Some((tex, shot_meta)) = yuv.one_shot_raw_result.take() {
                    return Ok(Some((tex.0, shot_meta)));
                }
                if let (Some(bgra), Some(shot_meta)) = (&yuv.bgra_tap_slot, latest_meta) {
                    return Ok(Some((bgra.0.clone(), shot_meta)));
                }
            }
            return Ok(None);
        }
        let Some(tex_ref) = &guard.slots[guard.active_slot] else {
            return Ok(None);
        };
        Ok(Some((tex_ref.0.clone(), meta)))
    }

    /// Pin and return the latest GPU texture slot (either BGRA in direct-BGRA mode or
    /// pre-converted NV12/P010 in direct-YUV mode) so WGC cannot overwrite it until dropped.
    pub fn pin_latest(&self) -> Result<Option<PinnedGpuFrame>, CaptureError> {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(meta) = guard.latest_meta else {
            return Ok(None);
        };
        let slot_idx = guard.active_slot;
        if let Some(ref yuv) = guard.direct_yuv {
            if slot_idx >= yuv.converter.0.slot_count() {
                return Ok(None);
            }
            let texture = yuv.converter.0.slot_texture(slot_idx).clone();
            let conversion_us = yuv.last_conversion_us;
            let src_tex_size = yuv.last_src_size;
            guard.pinned_slot = Some(slot_idx);
            return Ok(Some(PinnedGpuFrame {
                texture,
                meta,
                slot_idx,
                preconverted_yuv: true,
                conversion_us,
                src_tex_size,
                inner: Arc::clone(&self.inner),
            }));
        }
        let Some(texture) = guard.slots[slot_idx].as_ref().map(|t| t.0.clone()) else {
            return Ok(None);
        };
        let src_tex_size = guard.slot_size;
        guard.pinned_slot = Some(slot_idx);
        Ok(Some(PinnedGpuFrame {
            texture,
            meta,
            slot_idx,
            preconverted_yuv: false,
            conversion_us: 0,
            src_tex_size,
            inner: Arc::clone(&self.inner),
        }))
    }

    /// Return `true` immediately if a WGC frame newer than `last_frame_index` is available.
    #[must_use]
    pub fn has_new_frame(&self, last_frame_index: Option<u64>) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .latest_meta
            .is_some_and(|m| Some(m.frame_index) != last_frame_index)
    }

    /// Snapshot the current wakeup generation before checking external command queues so
    /// [`Self::wait_for_new_frame_since_wake`] cannot miss a concurrent [`Self::wake_waiter`] call.
    #[must_use]
    pub fn wake_generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .wake_generation
    }

    /// Block until a WGC frame newer than `last_frame_index` arrives (or `timeout` elapses).
    /// Returns `true` if a newer frame is immediately available.
    #[must_use]
    pub fn wait_for_new_frame(&self, last_frame_index: Option<u64>, timeout: Duration) -> bool {
        let wake_gen = self.wake_generation();
        self.wait_for_new_frame_since_wake(last_frame_index, wake_gen, timeout)
    }

    /// Like [`Self::wait_for_new_frame`], returning immediately without sleeping if
    /// [`Self::wake_waiter`] has fired since `expected_wake_gen` was snapshotted.
    #[must_use]
    pub fn wait_for_new_frame_since_wake(
        &self,
        last_frame_index: Option<u64>,
        expected_wake_gen: u64,
        timeout: Duration,
    ) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard
            .latest_meta
            .is_some_and(|m| Some(m.frame_index) != last_frame_index)
        {
            return true;
        }
        if timeout.is_zero() || guard.wake_generation != expected_wake_gen {
            return false;
        }
        let (guard, _) = self
            .frame_notify
            .wait_timeout_while(guard, timeout, |g| {
                g.wake_generation == expected_wake_gen
                    && g.latest_meta
                        .is_none_or(|m| Some(m.frame_index) == last_frame_index)
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .latest_meta
            .is_some_and(|m| Some(m.frame_index) != last_frame_index)
    }

    /// Wake any thread currently blocked in [`Self::wait_for_new_frame`].
    pub fn wake_waiter(&self) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.wake_generation = guard.wake_generation.wrapping_add(1);
        drop(guard);
        self.frame_notify.notify_all();
    }
}

/// [`GpuFrameTap`] implementation that either performs a direct single-pass GPU BGRA -> NV12/P010
/// conversion (AMD/Intel/scaled/HDR) or a pure GPU-to-GPU `CopyResource` into a triple-buffered
/// BGRA slot (Direct NVENC native SDR), notifying the encoder thread immediately.
pub struct LatestFrameTap {
    inner: Arc<Mutex<LatestFrameInner>>,
    frame_notify: Arc<Condvar>,
}

impl GpuFrameTap for LatestFrameTap {
    fn on_frame(&mut self, texture: &ID3D11Texture2D, meta: &FrameMeta) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` is a valid WGC `ID3D11Texture2D`; `GetDesc` writes to a stack struct.
        unsafe {
            texture.GetDesc(&mut src_desc);
        }
        let dims = (src_desc.Width, src_desc.Height);
        if dims.0 == 0 || dims.1 == 0 {
            return;
        }

        // Single-pass direct WGC -> NV12/P010 path (zero BGRA `CopyResource`, zero 3×BGRA VRAM).
        if guard.direct_yuv.is_some() {
            let active_slot = guard.active_slot;
            let pinned_slot = guard.pinned_slot;
            let device_clone = guard.device.0.clone();
            let context_clone = guard.context.0.clone();
            let yuv = guard.direct_yuv.as_mut().expect("checked is_some");

            if yuv.last_src_size != dims || yuv.last_src_format != src_desc.Format {
                if yuv.last_src_size != (0, 0) {
                    yuv.converter.0.clear_input_view_cache();
                }
                yuv.last_src_size = dims;
                yuv.last_src_format = src_desc.Format;
            }

            let ring_len = yuv.converter.0.slot_count();
            let back_idx = (0..ring_len)
                .find(|&idx| {
                    idx != active_slot
                        && pinned_slot != Some(idx)
                        && !yuv.encoder_protected.contains(&idx)
                })
                .unwrap_or((active_slot + 1) % ring_len);

            let content_size = (
                meta.width.min(dims.0).max(1),
                meta.height.min(dims.1).max(1),
            );
            #[cfg(test)]
            yuv.last_frame_ops.clear();
            let started = Instant::now();
            if let Err(err) =
                yuv.converter
                    .0
                    .convert_ephemeral_into_slot(texture, back_idx, Some(content_size))
            {
                yuv.conversion_errors = yuv.conversion_errors.saturating_add(1);
                if yuv.conversion_errors == 1 || yuv.conversion_errors.is_multiple_of(120) {
                    warn!(
                        error = %err,
                        failures = yuv.conversion_errors,
                        width = dims.0,
                        height = dims.1,
                        "direct-YUV WGC frame conversion failed"
                    );
                }
                return;
            }
            yuv.last_conversion_us = started.elapsed().as_micros() as u64;
            #[cfg(test)]
            yuv.last_frame_ops.push("convert");

            // Gated one-shot ROI sub-rect staging copy (5 Hz Valorant killfeed ROI = 9.3% of
            // screen): runs ONLY on the single WGC frame after `request_direct_yuv_roi_copy`,
            // allocating ZERO full-screen BGRA textures and executing ZERO extra GPU copies on
            // the remaining 55–155 frames/sec.
            if let Some(req) = yuv.pending_roi_copy.take() {
                let fits = dims == req.expected_size
                    && src_desc.Format == req.expected_format
                    && req.src_box.left < req.src_box.right
                    && req.src_box.top < req.src_box.bottom
                    && req.src_box.right <= dims.0
                    && req.src_box.bottom <= dims.1;
                if fits {
                    // SAFETY: `req.src_box` lies strictly within `dims`, `req.dst_staging` matches
                    // `(right - left, bottom - top, src_desc.Format)` on the same multithread-
                    // protected device, and `req` is dropped right after submitting the copy.
                    // The unconditional `Flush()` at the end of this direct-YUV block submits this
                    // copy together with `VideoProcessorBlt` and any optional BGRA copies.
                    unsafe {
                        context_clone.CopySubresourceRegion(
                            &req.dst_staging.0,
                            0,
                            0,
                            0,
                            0,
                            texture,
                            0,
                            Some(&req.src_box),
                        );
                    }
                    #[cfg(test)]
                    yuv.last_frame_ops.push("roi_copy");
                    let roi_w = u64::from(req.src_box.right - req.src_box.left);
                    let roi_h = u64::from(req.src_box.bottom - req.src_box.top);
                    let bpp = if src_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                        8_u64
                    } else {
                        4_u64
                    };
                    yuv.roi_copies = yuv.roi_copies.saturating_add(1);
                    yuv.roi_copy_bytes = yuv.roi_copy_bytes.saturating_add(roi_w * roi_h * bpp);
                    yuv.roi_copy_status = DirectYuvRoiStatus::Completed(req.token);
                } else {
                    yuv.roi_copy_status = DirectYuvRoiStatus::SurfaceMismatch(req.token);
                }
            }

            // Optional lazy 1-slot full-frame BGRA copy (legacy path; unused when gated ROI tap
            // is active).
            if yuv.want_bgra_tap {
                if yuv.bgra_tap_slot.is_none()
                    || yuv.bgra_tap_size != dims
                    || yuv.bgra_tap_format != src_desc.Format
                {
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: dims.0,
                        Height: dims.1,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: src_desc.Format,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                    };
                    let mut tex_opt: Option<ID3D11Texture2D> = None;
                    if unsafe { device_clone.CreateTexture2D(&desc, None, Some(&mut tex_opt)) }
                        .is_ok()
                        && let Some(tex) = tex_opt
                    {
                        yuv.bgra_tap_slot = Some(SendD3d(tex));
                        yuv.bgra_tap_size = dims;
                        yuv.bgra_tap_format = src_desc.Format;
                    }
                }
                if let Some(ref dst_bgra) = yuv.bgra_tap_slot {
                    // SAFETY: Identical dimensions & format on the same multithread-protected device.
                    unsafe {
                        context_clone.CopyResource(&dst_bgra.0, texture);
                    }
                    #[cfg(test)]
                    yuv.last_frame_ops.push("bgra_tap_copy");
                    let bpp = if src_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                        8_u64
                    } else {
                        4_u64
                    };
                    yuv.full_bgra_copies = yuv.full_bgra_copies.saturating_add(1);
                    yuv.full_bgra_copy_bytes = yuv
                        .full_bgra_copy_bytes
                        .saturating_add(u64::from(dims.0) * u64::from(dims.1) * bpp);
                }
            } else if yuv.one_shot_raw_requested {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: dims.0,
                    Height: dims.1,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: src_desc.Format,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex_opt: Option<ID3D11Texture2D> = None;
                if unsafe { device_clone.CreateTexture2D(&desc, None, Some(&mut tex_opt)) }.is_ok()
                    && let Some(tex) = tex_opt
                {
                    // SAFETY: Identical dimensions & format on the same multithread-protected device.
                    unsafe {
                        context_clone.CopyResource(&tex, texture);
                    }
                    #[cfg(test)]
                    yuv.last_frame_ops.push("one_shot_raw_copy");
                    yuv.one_shot_raw_result = Some((SendD3d(tex), *meta));
                }
                yuv.one_shot_raw_requested = false;
            }

            // Submit the queued `VideoProcessorBlt` AND every optional copy (ROI sub-rect,
            // BGRA tap, or one-shot raw screenshot) reading the ephemeral WGC pool texture
            // before `wgc.rs` calls `frame.Close()` to return the surface to DWM. `Flush` is
            // strictly non-blocking on the CPU.
            // SAFETY: `context_clone` is a multithread-protected immediate device context.
            unsafe {
                context_clone.Flush();
            }
            #[cfg(test)]
            yuv.last_frame_ops.push("flush");

            guard.active_slot = back_idx;
            guard.latest_meta = Some(*meta);
            drop(guard);
            self.frame_notify.notify_all();
            return;
        }

        // Reallocate the 3 GPU handoff slots only on initial frame, format switch, or resize.
        if guard.slot_size != dims
            || guard.slot_format != src_desc.Format
            || guard.slots.iter().any(Option::is_none)
        {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: dims.0,
                Height: dims.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: src_desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };

            let mut created: [Option<SendD3d<ID3D11Texture2D>>; 3] = [None, None, None];
            for slot in &mut created {
                let mut tex_opt: Option<ID3D11Texture2D> = None;
                // SAFETY: Valid default-usage GPU texture descriptor matching arriving WGC format.
                if unsafe {
                    guard
                        .device
                        .0
                        .CreateTexture2D(&desc, None, Some(&mut tex_opt))
                }
                .is_err()
                {
                    return;
                }
                let Some(tex) = tex_opt else {
                    return;
                };
                *slot = Some(SendD3d(tex));
            }
            guard.slots = created;
            guard.slot_size = dims;
            guard.slot_format = src_desc.Format;
            guard.active_slot = 0;
            guard.pinned_slot = None;
        }

        // Pick a slot that is neither currently published (`active_slot`) nor actively pinned
        // by the downstream encoder (`pinned_slot`).
        let back_idx = (0..3)
            .find(|&idx| idx != guard.active_slot && guard.pinned_slot != Some(idx))
            .unwrap_or((guard.active_slot + 1) % 3);
        let Some(dst_tex) = guard.slots[back_idx].as_ref().map(|s| s.0.clone()) else {
            return;
        };

        // SAFETY: Both `dst_tex` and `texture` are identical-dimension textures on the same
        // multithread-protected D3D11 device; `CopyResource` runs strictly on the GPU.
        unsafe {
            guard.context.0.CopyResource(&dst_tex, texture);
        }

        guard.active_slot = back_idx;
        guard.latest_meta = Some(*meta);
        drop(guard);
        self.frame_notify.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use replay_core::QpcTimestamp;
    use windows::Win32::Graphics::Direct3D11::{D3D11_CPU_ACCESS_READ, D3D11_USAGE_STAGING};

    use super::*;

    fn create_bgra_texture(d3d11: &D3d11Context, width: u32, height: u32) -> ID3D11Texture2D {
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
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        // SAFETY: Valid BGRA8 default-usage descriptor on our live D3D11 device.
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&desc, None, Some(&mut tex_opt))
        }
        .expect("CreateTexture2D(BGRA)");
        tex_opt.expect("texture")
    }

    fn create_staging_texture(d3d11: &D3d11Context, width: u32, height: u32) -> ID3D11Texture2D {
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
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        // SAFETY: Valid BGRA8 staging descriptor on our live D3D11 device.
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&desc, None, Some(&mut tex_opt))
        }
        .expect("CreateTexture2D(staging)");
        tex_opt.expect("staging texture")
    }

    #[test]
    fn ephemeral_conversion_never_retains_wgc_textures_in_input_view_cache() {
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        let Ok(mut converter) = GpuColorConverter::new_scaled_with_format(
            &d3d11,
            256,
            256,
            256,
            256,
            60,
            2,
            YuvOutputFormat::Nv12,
        ) else {
            return;
        };
        let bgra = create_bgra_texture(&d3d11, 256, 256);

        // Ephemeral conversion (used by direct-YUV WGC handoff) must NOT retain the texture.
        converter
            .convert_ephemeral_into_slot(&bgra, 0, Some((256, 256)))
            .expect("convert_ephemeral_into_slot");
        assert_eq!(
            converter.cached_input_views.len(),
            0,
            "ephemeral WGC conversion must never pin input textures in cached_input_views"
        );

        // Persistent slot conversion (owned handoff ring) still populates the view cache.
        converter
            .convert_into_slot(&bgra, 1, Some((256, 256)))
            .expect("convert_into_slot");
        assert_eq!(converter.cached_input_views.len(), 1);
    }

    #[test]
    fn direct_yuv_flushes_after_roi_and_optional_bgra_copies() {
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        let Ok(converter) = GpuColorConverter::new_scaled_with_format(
            &d3d11,
            256,
            256,
            256,
            256,
            60,
            4,
            YuvOutputFormat::Nv12,
        ) else {
            return;
        };
        let (slot, mut tap) = LatestFrameSlot::create(&d3d11).expect("LatestFrameSlot::create");
        slot.enable_direct_yuv_handoff(converter, 1)
            .expect("enable_direct_yuv_handoff");

        let wgc_tex = create_bgra_texture(&d3d11, 256, 256);
        let roi_staging = create_staging_texture(&d3d11, 64, 64);
        let roi_box = D3D11_BOX {
            left: 32,
            top: 32,
            front: 0,
            right: 96,
            bottom: 96,
            back: 1,
        };

        // 1. Combined ROI copy + persistent BGRA tap copy on the same WGC frame.
        slot.set_bgra_tap_needed(true);
        assert!(slot.request_direct_yuv_roi_copy(
            1,
            roi_staging.clone(),
            roi_box,
            (256, 256),
            DXGI_FORMAT_B8G8R8A8_UNORM,
        ));
        let meta1 = FrameMeta {
            qpc_hns: QpcTimestamp::from_hns(100_000),
            width: 256,
            height: 256,
            frame_index: 1,
        };
        tap.on_frame(&wgc_tex, &meta1);
        assert_eq!(
            slot.direct_yuv_roi_status(),
            DirectYuvRoiStatus::Completed(1)
        );
        assert!(slot.latest().expect("latest").is_some());
        {
            let guard = slot.inner.lock().unwrap();
            let yuv = guard.direct_yuv.as_ref().expect("direct_yuv");
            assert_eq!(yuv.converter.0.cached_input_views.len(), 0);
            assert_eq!(
                yuv.last_frame_ops,
                vec!["convert", "roi_copy", "bgra_tap_copy", "flush"],
                "Flush must run once strictly after both ROI and BGRA tap copies"
            );
        }

        // 2. Combined ROI copy + one-shot raw screenshot copy on the same WGC frame.
        slot.set_bgra_tap_needed(false);
        assert!(slot.request_direct_yuv_roi_copy(
            2,
            roi_staging.clone(),
            roi_box,
            (256, 256),
            DXGI_FORMAT_B8G8R8A8_UNORM,
        ));
        {
            let mut guard = slot.inner.lock().unwrap();
            let yuv = guard.direct_yuv.as_mut().expect("direct_yuv");
            yuv.one_shot_raw_requested = true;
            yuv.one_shot_raw_result = None;
        }
        let meta2 = FrameMeta {
            qpc_hns: QpcTimestamp::from_hns(200_000),
            width: 256,
            height: 256,
            frame_index: 2,
        };
        tap.on_frame(&wgc_tex, &meta2);
        assert_eq!(
            slot.direct_yuv_roi_status(),
            DirectYuvRoiStatus::Completed(2)
        );
        {
            let guard = slot.inner.lock().unwrap();
            let yuv = guard.direct_yuv.as_ref().expect("direct_yuv");
            assert_eq!(yuv.converter.0.cached_input_views.len(), 0);
            assert!(!yuv.one_shot_raw_requested);
            assert!(yuv.one_shot_raw_result.is_some());
            assert_eq!(
                yuv.last_frame_ops,
                vec!["convert", "roi_copy", "one_shot_raw_copy", "flush"],
                "Flush must run once strictly after both ROI and one-shot raw copies"
            );
        }

        // 3. ROI copy alone still flushes once after conversion + ROI copy.
        assert!(slot.request_direct_yuv_roi_copy(
            3,
            roi_staging,
            roi_box,
            (256, 256),
            DXGI_FORMAT_B8G8R8A8_UNORM,
        ));
        let meta3 = FrameMeta {
            qpc_hns: QpcTimestamp::from_hns(300_000),
            width: 256,
            height: 256,
            frame_index: 3,
        };
        tap.on_frame(&wgc_tex, &meta3);
        assert_eq!(
            slot.direct_yuv_roi_status(),
            DirectYuvRoiStatus::Completed(3)
        );
        {
            let guard = slot.inner.lock().unwrap();
            let yuv = guard.direct_yuv.as_ref().expect("direct_yuv");
            assert_eq!(yuv.converter.0.cached_input_views.len(), 0);
            assert_eq!(yuv.last_frame_ops, vec!["convert", "roi_copy", "flush"]);
        }
    }
}
