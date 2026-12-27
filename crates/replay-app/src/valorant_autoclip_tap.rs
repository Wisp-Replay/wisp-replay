//! Passive, zero-injection 1-ROI GPU staging tap for live Valorant auto-clipping (Slice 03).
//!
//! Reads ONLY one tiny sub-rectangle (`LIVE_KILLFEED_NORM`) via
//! `ID3D11DeviceContext::CopySubresourceRegion` directly from Wisp's already-captured WGC
//! `ID3D11Texture2D` frame (`ActivePipeline::latest_slot`):
//! - Zero extra capture sessions, zero hooks, zero DLL injection, zero process memory reads.
//! - `< 0.7 MB` staging VRAM at 1080p while active; `0 MB` (`release()`) when disabled or
//!   outside a live Valorant match.
//! - Supports SDR (`BGRA8` / `RGBA8`) and 10-bit/FP16 HDR (`R16G16B16A16_FLOAT`) displays.

use replay_capture::D3d11Context;
use replay_triggers::valorant::auto_clip::LIVE_KILLFEED_NORM;
use replay_triggers::valorant::hud_ocr::{NormRect, RgbView};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_SAMPLE_DESC,
};

#[derive(Default)]
struct RoiStagingSlot {
    texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    rgb_buf: Vec<u8>,
}

impl RoiStagingSlot {
    fn release(&mut self) {
        self.texture = None;
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT::default();
        self.rgb_buf.clear();
        self.rgb_buf.shrink_to_fit();
    }

    fn ensure_staging(
        &mut self,
        d3d11: &D3d11Context,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Option<&ID3D11Texture2D> {
        if width == 0 || height == 0 {
            return None;
        }
        let needs_alloc = self.texture.is_none()
            || self.width != width
            || self.height != height
            || self.format != format;

        if needs_alloc {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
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
            // SAFETY: Valid CPU-readable D3D11 staging descriptor on our multithread-protected device.
            let ok = unsafe {
                d3d11
                    .device()
                    .CreateTexture2D(&desc, None, Some(&mut tex_opt))
            }
            .is_ok();
            if !ok {
                return None;
            }
            self.texture = tex_opt;
            self.width = width;
            self.height = height;
            self.format = format;
        }
        self.texture.as_ref()
    }

    fn copy_subrect(
        &mut self,
        d3d11: &D3d11Context,
        src: &ID3D11Texture2D,
        src_format: DXGI_FORMAT,
        rect: (u32, u32, u32, u32),
    ) -> bool {
        let (left, top, width, height) = rect;
        let Some(staging) = self
            .ensure_staging(d3d11, width, height, src_format)
            .cloned()
        else {
            return false;
        };

        let ctx = d3d11.immediate_context();
        let src_box = D3D11_BOX {
            left,
            top,
            front: 0,
            right: left.saturating_add(width),
            bottom: top.saturating_add(height),
            back: 1,
        };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `src_box` is clamped to `src` bounds, `staging` has exact `(width, height, src_format)`,
        // and we always `Unmap` before returning.
        unsafe {
            ctx.CopySubresourceRegion(&staging, 0, 0, 0, 0, src, 0, Some(&src_box));
            if ctx
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .is_err()
            {
                return false;
            }
        }

        let w = width as usize;
        let h = height as usize;
        self.rgb_buf.resize(w * h * 3, 0);
        let row_pitch = mapped.RowPitch as usize;
        let src_base = mapped.pData as *const u8;

        let is_fp16 = src_format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        let is_rgba = src_format == DXGI_FORMAT_R8G8B8A8_UNORM
            || src_format == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB;
        let is_bgra = src_format == DXGI_FORMAT_B8G8R8A8_UNORM
            || src_format == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB;

        let min_row_bytes = w * if is_fp16 { 8 } else { 4 };
        let copied =
            !src_base.is_null() && row_pitch >= min_row_bytes && (is_fp16 || is_rgba || is_bgra);

        if copied {
            for y in 0..h {
                // SAFETY: Mapped staging surface holds at least `h * row_pitch` readable bytes.
                let src_row = unsafe {
                    std::slice::from_raw_parts(src_base.add(y * row_pitch), min_row_bytes)
                };
                let dst_row = &mut self.rgb_buf[y * w * 3..(y + 1) * w * 3];
                if is_fp16 {
                    replay_capture::rgba16f_row_to_srgb_rgb24(src_row, dst_row);
                } else if is_rgba {
                    for (s, d) in src_row
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
                    {
                        d[0] = s[0];
                        d[1] = s[1];
                        d[2] = s[2];
                    }
                } else {
                    for (s, d) in src_row
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(dst_row.as_chunks_mut::<3>().0.iter_mut())
                    {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                    }
                }
            }
        }

        // SAFETY: Always unmap our staging texture immediately after copying pixels.
        unsafe {
            ctx.Unmap(&staging, 0);
        }
        copied
    }

    fn as_view(&self) -> RgbView<'_> {
        RgbView::new(&self.rgb_buf, self.width as usize, self.height as usize)
    }
}

/// Reusable 1-ROI GPU staging tap (`killfeed`) owned by the replay engine thread.
#[derive(Default)]
pub struct ValorantAutoClipTap {
    killfeed: RoiStagingSlot,
}

impl ValorantAutoClipTap {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Release staging texture & CPU scratch memory (reclaiming 100% of VRAM/RAM when idle).
    pub fn release(&mut self) {
        self.killfeed.release();
    }

    /// Stage the top-right Valorant killfeed ROI (`LIVE_KILLFEED_NORM`) from the live WGC texture.
    pub fn sample_killfeed<'a>(
        &'a mut self,
        d3d11: &D3d11Context,
        src: &ID3D11Texture2D,
    ) -> Option<RgbView<'a>> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `src` is a live `ID3D11Texture2D` from `LatestFrameSlot`.
        unsafe {
            src.GetDesc(&mut src_desc);
        }
        let sw = src_desc.Width;
        let sh = src_desc.Height;
        if sw < 640 || sh < 360 {
            return None;
        }

        let (vx, vy, vw, vh) = valorant_16_9_viewport(sw, sh);
        let kf_rect = norm_rect_in_viewport(LIVE_KILLFEED_NORM, vx, vy, vw, vh, sw, sh)?;

        if !self
            .killfeed
            .copy_subrect(d3d11, src, src_desc.Format, kf_rect)
        {
            return None;
        }

        Some(self.killfeed.as_view())
    }
}

/// Passive, zero-injection check returning `true` iff Valorant currently owns the foreground window.
/// Uses strictly `GetForegroundWindow` + `PROCESS_QUERY_LIMITED_INFORMATION` (zero VM access).
#[must_use]
pub fn is_valorant_foreground() -> bool {
    crate::win32_util::is_valorant_foreground()
}

/// Resolve Valorant's active 16:9 viewport inside the captured surface (handles 21:9/32:9 pillarboxes).
fn valorant_16_9_viewport(sw: u32, sh: u32) -> (u32, u32, u32, u32) {
    // Valorant caps aspect ratio at 16:9 with black pillars on ultrawide displays.
    if sw.saturating_mul(9) > sh.saturating_mul(16).saturating_add(sh) {
        let vw = (sh.saturating_mul(16) / 9).min(sw);
        let vx = (sw - vw) / 2;
        (vx, 0, vw, sh)
    } else {
        (0, 0, sw, sh)
    }
}

fn norm_rect_in_viewport(
    rect: NormRect,
    vx: u32,
    vy: u32,
    vw: u32,
    vh: u32,
    max_w: u32,
    max_h: u32,
) -> Option<(u32, u32, u32, u32)> {
    let (rx0, ry0, rx1, ry1) = rect.to_pixels(vw as usize, vh as usize);
    let left = vx.saturating_add(rx0 as u32).min(max_w.saturating_sub(1));
    let top = vy.saturating_add(ry0 as u32).min(max_h.saturating_sub(1));
    let right = vx.saturating_add(rx1 as u32).min(max_w);
    let bottom = vy.saturating_add(ry1 as u32).min(max_h);
    let w = right.saturating_sub(left);
    let h = bottom.saturating_sub(top);
    if w < 16 || h < 16 {
        None
    } else {
        Some((left, top, w, h))
    }
}
