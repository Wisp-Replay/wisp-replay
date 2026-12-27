use std::mem::ManuallyDrop;
use std::sync::{Arc, Mutex};

use replay_core::FrameMeta;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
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

/// GPU-only BGRA/FP16 -> NV12/P010 color converter and hardware scaler using `ID3D11VideoProcessor`.
///
/// Allocates a fixed ring of NV12 or P010 `ID3D11Texture2D` surfaces once on the shared `ID3D11Device`,
/// caches `ID3D11VideoProcessorInputView`s for the double-buffered handoff textures (avoiding
/// per-frame COM kernel allocations/frees), scales cleanly in a single GPU pass when output
/// dimensions differ from capture dimensions, and performs zero CPU pixel copies on the hot path.
pub struct GpuColorConverter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    nv12_textures: Vec<ID3D11Texture2D>,
    output_views: Vec<ID3D11VideoProcessorOutputView>,
    /// Cached `(texture_raw_ptr, retained_texture, input_view)` entries (typically 2 entries).
    cached_input_views: Vec<(usize, ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    input_size: (u32, u32),
    last_input_format: Option<DXGI_FORMAT>,
    next_slot: usize,
    last_converted: Option<(u64, usize)>,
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

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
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
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        // SAFETY: `content_desc` is a valid stack descriptor for progressive 4:2:0 video processing.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
            .map_err(|source| CaptureError::Win32 {
                context: "ID3D11VideoDevice::CreateVideoProcessorEnumerator",
                source,
            })?;

        // SAFETY: `enumerator` was just created on `video_device`.
        let processor =
            unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }.map_err(|source| {
                CaptureError::Win32 {
                    context: "ID3D11VideoDevice::CreateVideoProcessor",
                    source,
                }
            })?;

        // Set explicit source/destination/target rects so GPU scaling works consistently across
        // NVIDIA, AMD, and Intel drivers whenever output resolution differs from capture size.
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

    fn get_or_create_input_view(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, CaptureError> {
        let key = bgra_texture.as_raw() as usize;
        if let Some((_, _, view)) = self.cached_input_views.iter().find(|(k, _, _)| *k == key) {
            return Ok(view.clone());
        }

        // If a captured window resized dynamically, update the video processor's source rect
        // once when the new BGRA handoff texture is first encountered.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `bgra_texture` is a valid D3D11 texture; `GetDesc` writes to a stack struct.
        unsafe {
            bgra_texture.GetDesc(&mut desc);
        }
        if desc.Width > 0 && desc.Height > 0 && (desc.Width, desc.Height) != self.input_size {
            self.input_size = (desc.Width, desc.Height);
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: desc.Width as i32,
                bottom: desc.Height as i32,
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

        // Bound cache to 4 textures so window resizes never retain old BGRA textures.
        if self.cached_input_views.len() >= 4 {
            self.cached_input_views.remove(0);
        }
        self.cached_input_views
            .push((key, bgra_texture.clone(), in_view.clone()));
        Ok(in_view)
    }

    /// Convert a BGRA `ID3D11Texture2D` into the next NV12 `ID3D11Texture2D` in the GPU ring.
    pub fn convert_bgra_to_nv12(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, CaptureError> {
        let in_view = self.get_or_create_input_view(bgra_texture)?;

        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.nv12_textures.len();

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
        Ok(self.nv12_textures[slot].clone())
    }

    /// Convert a BGRA `ID3D11Texture2D` into NV12, or reuse the already-converted GPU NV12
    /// surface if `frame_index` matches the previously converted WGC frame (skips redundant
    /// GPU `VideoProcessorBlt` work during static/idle screens, especially at 120–160 FPS).
    pub fn convert_bgra_to_nv12_for_frame(
        &mut self,
        bgra_texture: &ID3D11Texture2D,
        frame_index: u64,
    ) -> Result<ID3D11Texture2D, CaptureError> {
        if let Some((last_idx, last_slot)) = self.last_converted
            && last_idx == frame_index
        {
            return Ok(self.nv12_textures[last_slot].clone());
        }
        let slot = self.next_slot;
        let tex = self.convert_bgra_to_nv12(bgra_texture)?;
        self.last_converted = Some((frame_index, slot));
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

struct LatestFrameInner {
    device: SendD3d<ID3D11Device>,
    context: SendD3d<ID3D11DeviceContext>,
    // Two alternating GPU-local handoff textures (BGRA8 SDR or RGBA16F HDR) so the encoder
    // thread can safely read the committed slot while WGC copies the next arriving frame.
    slots: [Option<SendD3d<ID3D11Texture2D>>; 2],
    slot_size: (u32, u32),
    slot_format: DXGI_FORMAT,
    active_slot: usize,
    latest_meta: Option<FrameMeta>,
}

/// Thread-safe handle for reading the latest GPU-resident BGRA texture captured by WGC
/// without stalling the WGC `FrameArrived` callback or performing CPU copies.
#[derive(Clone)]
pub struct LatestFrameSlot {
    inner: Arc<Mutex<LatestFrameInner>>,
}

impl LatestFrameSlot {
    /// Create a paired `(LatestFrameSlot, LatestFrameTap)` bound to `d3d11`.
    pub fn create(d3d11: &D3d11Context) -> Result<(Self, LatestFrameTap), CaptureError> {
        let inner = Arc::new(Mutex::new(LatestFrameInner {
            device: SendD3d(d3d11.device().clone()),
            context: SendD3d(d3d11.immediate_context().clone()),
            slots: [None, None],
            slot_size: (0, 0),
            slot_format: DXGI_FORMAT_B8G8R8A8_UNORM,
            active_slot: 0,
            latest_meta: None,
        }));
        Ok((
            Self {
                inner: Arc::clone(&inner),
            },
            LatestFrameTap { inner },
        ))
    }

    /// Snapshot the latest GPU BGRA texture and its metadata (or `None` before the first frame arrives).
    pub fn latest(&self) -> Result<Option<(ID3D11Texture2D, FrameMeta)>, CaptureError> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(meta) = guard.latest_meta else {
            return Ok(None);
        };
        let Some(tex_ref) = &guard.slots[guard.active_slot] else {
            return Ok(None);
        };
        Ok(Some((tex_ref.0.clone(), meta)))
    }
}

/// [`GpuFrameTap`] implementation that performs a pure GPU-to-GPU `CopyResource` into a
/// double-buffered BGRA texture slot and returns immediately so WGC never stalls.
pub struct LatestFrameTap {
    inner: Arc<Mutex<LatestFrameInner>>,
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

        // Reallocate the 2 GPU handoff slots only on initial frame, format switch, or resize.
        if guard.slot_size != dims
            || guard.slot_format != src_desc.Format
            || guard.slots[0].is_none()
            || guard.slots[1].is_none()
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

            let mut created: [Option<SendD3d<ID3D11Texture2D>>; 2] = [None, None];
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
        }

        let back_idx = 1 - guard.active_slot;
        let Some(dst_tex) = guard.slots[back_idx].as_ref().map(|s| s.0.clone()) else {
            return;
        };

        // SAFETY: Both `dst_tex` and `texture` are identical-dimension BGRA textures on the
        // same multithread-protected D3D11 device; `CopyResource` runs strictly on the GPU.
        unsafe {
            guard.context.0.CopyResource(&dst_tex, texture);
        }

        guard.active_slot = back_idx;
        guard.latest_meta = Some(*meta);
    }
}
