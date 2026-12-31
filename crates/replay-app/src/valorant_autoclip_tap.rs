//! Passive, zero-injection 1-ROI GPU staging tap for live Valorant auto-clipping (Slice 03).
//!
//! Reads ONLY one tiny sub-rectangle (`LIVE_KILLFEED_NORM`) via
//! `ID3D11DeviceContext::CopySubresourceRegion` into a non-blocking 2-slot ping-pong staging ring
//! mapped strictly with `D3D11_MAP_FLAG_DO_NOT_WAIT`:
//! - Zero extra capture sessions, zero hooks, zero DLL injection, zero process memory reads.
//! - Zero synchronous GPU pipeline stalls on `replay-engine`: slot `i` receives the async
//!   `CopySubresourceRegion` for the current frame while slot `i ^ 1` (already completed from the
//!   previous 200 ms poll) is mapped with `D3D11_MAP_FLAG_DO_NOT_WAIT` (returning `None` cleanly
//!   on `DXGI_ERROR_WAS_STILL_DRAWING`).
//! - In direct-YUV mode (AMD AMF, Intel QSV, scaled, 10-bit HDR), arms a gated 5 Hz
//!   `CopySubresourceRegion` directly into the ping-pong staging slot inside `LatestFrameSlot`
//!   so ZERO full-screen BGRA textures are allocated and ZERO extra copies execute on the other
//!   55–155 frames/sec.
//! - `0 MB` idle VRAM/RAM (`release()`) when disabled or outside a live Valorant match.
//! - Supports SDR (`BGRA8` / `RGBA8`) and 10-bit/FP16 HDR (`R16G16B16A16_FLOAT`) displays.

use replay_capture::{D3d11Context, DirectYuvRoiStatus, LatestFrameSlot};
use replay_triggers::valorant::auto_clip::LIVE_KILLFEED_NORM;
use replay_triggers::valorant::hud_ocr::{NormRect, RgbView};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum TapPipelineMode {
    #[default]
    DirectBgra,
    DirectYuv,
}

#[derive(Default)]
struct RoiStagingSlot {
    textures: [Option<ID3D11Texture2D>; 2],
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    /// Next ping-pong slot index (`0` or `1`) to receive `CopySubresourceRegion`.
    write_idx: usize,
    /// Direct-BGRA mode: `true` iff `write_idx ^ 1` holds an in-flight or completed ROI copy
    /// matching `(width, height, format)`.
    primed: bool,
    /// Direct-YUV mode: `(slot_idx, token)` currently armed or completed in `LatestFrameSlot`.
    direct_yuv_pending: Option<(usize, u64)>,
    next_direct_yuv_token: u64,
    mode: TapPipelineMode,
    rgb_buf: Vec<u8>,
}

enum MapReadOutcome {
    Copied,
    StillDrawing,
    Error,
}

impl RoiStagingSlot {
    fn release(&mut self) {
        self.textures = [None, None];
        self.width = 0;
        self.height = 0;
        self.format = DXGI_FORMAT::default();
        self.write_idx = 0;
        self.primed = false;
        self.direct_yuv_pending = None;
        self.rgb_buf.clear();
        self.rgb_buf.shrink_to_fit();
    }

    fn alloc_token(&mut self) -> u64 {
        self.next_direct_yuv_token = self.next_direct_yuv_token.wrapping_add(1).max(1);
        self.next_direct_yuv_token
    }

    /// Ensure both ping-pong staging textures match `(width, height, format)`.
    /// Returns `Some(reallocated)` on success, resetting `primed` / `direct_yuv_pending` on any
    /// resolution resize or pixel-format switch.
    fn ensure_staging(
        &mut self,
        d3d11: &D3d11Context,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Option<bool> {
        if width == 0 || height == 0 {
            return None;
        }
        let needs_alloc = self.textures[0].is_none()
            || self.textures[1].is_none()
            || self.width != width
            || self.height != height
            || self.format != format;

        if needs_alloc {
            self.textures = [None, None];
            self.write_idx = 0;
            self.primed = false;
            self.direct_yuv_pending = None;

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

            let mut pair: [Option<ID3D11Texture2D>; 2] = [None, None];
            for slot in &mut pair {
                let mut tex_opt: Option<ID3D11Texture2D> = None;
                // SAFETY: Valid CPU-readable D3D11 staging descriptor on our multithread-protected device.
                let ok = unsafe {
                    d3d11
                        .device()
                        .CreateTexture2D(&desc, None, Some(&mut tex_opt))
                }
                .is_ok();
                if !ok || tex_opt.is_none() {
                    self.width = 0;
                    self.height = 0;
                    self.format = DXGI_FORMAT::default();
                    return None;
                }
                *slot = tex_opt;
            }
            self.textures = pair;
            self.width = width;
            self.height = height;
            self.format = format;
            return Some(true);
        }
        Some(false)
    }

    /// Try non-blocking `Map(D3D11_MAP_FLAG_DO_NOT_WAIT)` on `textures[slot_idx]` and unpack into
    /// `self.rgb_buf`, returning `StillDrawing` without blocking when the GPU copy is still in flight.
    fn try_read_slot_nonblocking(
        &mut self,
        d3d11: &D3d11Context,
        slot_idx: usize,
        src_format: DXGI_FORMAT,
    ) -> MapReadOutcome {
        let Some(staging) = self.textures[slot_idx].as_ref().cloned() else {
            return MapReadOutcome::Error;
        };
        let ctx = d3d11.immediate_context();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: `staging` is a CPU-readable staging texture on our multithread-protected device.
        // Using `D3D11_MAP_FLAG_DO_NOT_WAIT` guarantees zero synchronous GPU wait on `replay-engine`.
        // NVIDIA WDDM drivers can lazily refresh their user-mode DMA fence on the first
        // `DO_NOT_WAIT` probe of a freshly copied staging surface (returning a stale
        // `DXGI_ERROR_WAS_STILL_DRAWING` even after the copy already finished); one immediate
        // non-blocking re-probe clears that stale fence while still returning `StillDrawing`
        // without blocking whenever the GPU copy is genuinely in flight.
        let mut map_res = unsafe {
            ctx.Map(
                &staging,
                0,
                D3D11_MAP_READ,
                D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                Some(&mut mapped),
            )
        };
        if let Err(ref err) = map_res
            && err.code() == DXGI_ERROR_WAS_STILL_DRAWING
        {
            // SAFETY: Second probe also uses `D3D11_MAP_FLAG_DO_NOT_WAIT` (never blocks).
            map_res = unsafe {
                ctx.Map(
                    &staging,
                    0,
                    D3D11_MAP_READ,
                    D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
                    Some(&mut mapped),
                )
            };
        }
        if let Err(err) = map_res {
            if err.code() == DXGI_ERROR_WAS_STILL_DRAWING {
                return MapReadOutcome::StillDrawing;
            }
            return MapReadOutcome::Error;
        }

        let w = self.width as usize;
        let h = self.height as usize;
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
        if copied {
            MapReadOutcome::Copied
        } else {
            MapReadOutcome::Error
        }
    }

    /// Direct-BGRA non-blocking ping-pong copy:
    /// - When unprimed (first poll or right after resize/format switch): submits async
    ///   `CopySubresourceRegion` into slot `write_idx`, flips `write_idx`, marks `primed = true`,
    ///   and returns `false`.
    /// - When primed: maps the previously-copied slot `write_idx ^ 1` with
    ///   `D3D11_MAP_FLAG_DO_NOT_WAIT`; on `DXGI_ERROR_WAS_STILL_DRAWING`, flushes and returns
    ///   `false` without stalling or clobbering the pending slot. Once read and unmapped, queues
    ///   the current frame into `write_idx` and flips `write_idx`.
    fn copy_subrect_nonblocking(
        &mut self,
        d3d11: &D3d11Context,
        src: &ID3D11Texture2D,
        src_format: DXGI_FORMAT,
        rect: (u32, u32, u32, u32),
    ) -> bool {
        if self.mode != TapPipelineMode::DirectBgra {
            self.primed = false;
            self.direct_yuv_pending = None;
            self.write_idx = 0;
            self.mode = TapPipelineMode::DirectBgra;
        }
        let (left, top, width, height) = rect;
        if self
            .ensure_staging(d3d11, width, height, src_format)
            .is_none()
        {
            return false;
        }

        let ctx = d3d11.immediate_context();
        let src_box = D3D11_BOX {
            left,
            top,
            front: 0,
            right: left.saturating_add(width),
            bottom: top.saturating_add(height),
            back: 1,
        };

        if !self.primed {
            let Some(write_tex) = self.textures[self.write_idx].as_ref() else {
                return false;
            };
            // SAFETY: `src_box` is clamped to `src` bounds and `write_tex` has exact ROI dims/format.
            unsafe {
                ctx.CopySubresourceRegion(write_tex, 0, 0, 0, 0, src, 0, Some(&src_box));
                ctx.Flush();
            }
            self.write_idx ^= 1;
            self.primed = true;
            return false;
        }

        let read_idx = self.write_idx ^ 1;
        match self.try_read_slot_nonblocking(d3d11, read_idx, src_format) {
            MapReadOutcome::StillDrawing => false,
            MapReadOutcome::Error => {
                self.primed = false;
                false
            }
            MapReadOutcome::Copied => {
                if let Some(write_tex) = self.textures[self.write_idx].as_ref() {
                    // SAFETY: `src_box` is clamped to `src` bounds and `write_tex` matches ROI dims/format.
                    unsafe {
                        ctx.CopySubresourceRegion(write_tex, 0, 0, 0, 0, src, 0, Some(&src_box));
                        ctx.Flush();
                    }
                    self.write_idx ^= 1;
                }
                true
            }
        }
    }

    /// Direct-YUV gated 5 Hz ROI copy:
    /// Arms a one-shot `CopySubresourceRegion` inside `LatestFrameSlot` directly into one slot of
    /// our 2-slot ping-pong staging ring (0 full-screen BGRA textures, 0 copies on the other
    /// 55–155 frames/sec), then reads the completed slot with `D3D11_MAP_FLAG_DO_NOT_WAIT` on the
    /// next 5 Hz poll and immediately arms the opposite ping-pong slot.
    fn sample_direct_yuv_nonblocking(
        &mut self,
        d3d11: &D3d11Context,
        latest_slot: &LatestFrameSlot,
        src_dims: (u32, u32),
        src_format: DXGI_FORMAT,
        rect: (u32, u32, u32, u32),
    ) -> bool {
        if self.mode != TapPipelineMode::DirectYuv {
            self.primed = false;
            self.direct_yuv_pending = None;
            self.write_idx = 0;
            self.mode = TapPipelineMode::DirectYuv;
        }
        let (left, top, width, height) = rect;
        let Some(reallocated) = self.ensure_staging(d3d11, width, height, src_format) else {
            return false;
        };
        if reallocated {
            latest_slot.clear_direct_yuv_roi_copy();
        }

        let src_box = D3D11_BOX {
            left,
            top,
            front: 0,
            right: left.saturating_add(width),
            bottom: top.saturating_add(height),
            back: 1,
        };

        if let Some((slot_idx, expected_token)) = self.direct_yuv_pending {
            match latest_slot.direct_yuv_roi_status() {
                DirectYuvRoiStatus::Pending(tok) if tok == expected_token => {
                    // Waiting for the next WGC frame to arrive; keep the armed request intact.
                    return false;
                }
                DirectYuvRoiStatus::Completed(tok) if tok == expected_token => {
                    match self.try_read_slot_nonblocking(d3d11, slot_idx, src_format) {
                        MapReadOutcome::StillDrawing => return false,
                        MapReadOutcome::Error => {
                            self.direct_yuv_pending = None;
                            latest_slot.clear_direct_yuv_roi_copy();
                            return false;
                        }
                        MapReadOutcome::Copied => {
                            // Arm the opposite ping-pong slot for the next 5 Hz poll.
                            let next_slot = slot_idx ^ 1;
                            self.direct_yuv_pending = None;
                            self.write_idx = next_slot;
                            if let Some(next_tex) = self.textures[next_slot].as_ref().cloned() {
                                let next_tok = self.alloc_token();
                                if latest_slot.request_direct_yuv_roi_copy(
                                    next_tok, next_tex, src_box, src_dims, src_format,
                                ) {
                                    self.direct_yuv_pending = Some((next_slot, next_tok));
                                }
                            }
                            return true;
                        }
                    }
                }
                DirectYuvRoiStatus::SurfaceMismatch(_)
                | DirectYuvRoiStatus::Idle
                | DirectYuvRoiStatus::Pending(_)
                | DirectYuvRoiStatus::Completed(_) => {
                    // Surface resized/reformatted mid-flight or request cleared externally: re-arm.
                    self.direct_yuv_pending = None;
                }
            }
        }

        // Arm the initial (or freshly reallocated) staging slot for the next arriving WGC frame.
        let slot_idx = self.write_idx;
        if let Some(dst_tex) = self.textures[slot_idx].as_ref().cloned() {
            let token = self.alloc_token();
            if latest_slot
                .request_direct_yuv_roi_copy(token, dst_tex, src_box, src_dims, src_format)
            {
                self.direct_yuv_pending = Some((slot_idx, token));
            }
        }
        false
    }

    fn as_view(&self) -> RgbView<'_> {
        RgbView::new(&self.rgb_buf, self.width as usize, self.height as usize)
    }
}

#[inline]
fn is_supported_staging_format(fmt: DXGI_FORMAT) -> bool {
    fmt == DXGI_FORMAT_R16G16B16A16_FLOAT
        || fmt == DXGI_FORMAT_R8G8B8A8_UNORM
        || fmt == DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        || fmt == DXGI_FORMAT_B8G8R8A8_UNORM
        || fmt == DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
}

/// Reusable non-blocking 2-slot ping-pong 1-ROI GPU staging tap (`killfeed`) owned by the replay
/// engine thread.
#[derive(Default)]
pub struct ValorantAutoClipTap {
    killfeed: RoiStagingSlot,
}

impl ValorantAutoClipTap {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Release staging textures & CPU scratch memory (reclaiming 100% of VRAM/RAM when idle).
    pub fn release(&mut self) {
        self.killfeed.release();
    }

    /// Cancel any armed direct-YUV ROI copy in `latest_slot` (e.g. when Valorant loses focus)
    /// without stalling or leaking staging texture references.
    pub fn cancel_pending_direct_yuv(&mut self, latest_slot: &LatestFrameSlot) {
        latest_slot.clear_direct_yuv_roi_copy();
        self.killfeed.direct_yuv_pending = None;
        self.killfeed.primed = false;
    }

    /// Stage the top-right Valorant killfeed ROI (`LIVE_KILLFEED_NORM`) from a live full-frame
    /// BGRA/FP16 WGC texture (Direct-BGRA mode) using non-blocking 2-slot ping-pong staging.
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
        if sw < 640 || sh < 360 || !is_supported_staging_format(src_desc.Format) {
            return None;
        }

        let (vx, vy, vw, vh) = valorant_16_9_viewport(sw, sh);
        let kf_rect = norm_rect_in_viewport(LIVE_KILLFEED_NORM, vx, vy, vw, vh, sw, sh)?;

        if !self
            .killfeed
            .copy_subrect_nonblocking(d3d11, src, src_desc.Format, kf_rect)
        {
            return None;
        }

        Some(self.killfeed.as_view())
    }

    /// Sample the top-right Valorant killfeed ROI (`LIVE_KILLFEED_NORM`) in direct-YUV mode
    /// (AMD AMF, Intel QSV, scaled, 10-bit HDR) via a gated 5 Hz `CopySubresourceRegion` directly
    /// into our 2-slot ping-pong staging ring (0 full-screen BGRA textures, 0 copies on idle frames).
    pub fn sample_killfeed_direct_yuv<'a>(
        &'a mut self,
        d3d11: &D3d11Context,
        latest_slot: &LatestFrameSlot,
    ) -> Option<RgbView<'a>> {
        let (sw, sh, src_format) = latest_slot.direct_yuv_source_info()?;
        if sw < 640 || sh < 360 || !is_supported_staging_format(src_format) {
            return None;
        }

        let (vx, vy, vw, vh) = valorant_16_9_viewport(sw, sh);
        let kf_rect = norm_rect_in_viewport(LIVE_KILLFEED_NORM, vx, vy, vw, vh, sw, sh)?;

        if !self.killfeed.sample_direct_yuv_nonblocking(
            d3d11,
            latest_slot,
            (sw, sh),
            src_format,
            kf_rect,
        ) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use replay_capture::{GpuColorConverter, GpuFrameTap, YuvOutputFormat};
    use replay_core::FrameMeta;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
        D3D11_USAGE_DEFAULT, ID3D11Query,
    };

    fn make_gpu_tex(d3d11: &D3d11Context, w: u32, h: u32, format: DXGI_FORMAT) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        // SAFETY: Valid default-usage D3D11 texture descriptor on our live hardware device.
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .expect("CreateTexture2D");
        }
        tex.expect("texture")
    }

    fn wait_gpu_fence(d3d11: &D3d11Context, query: &ID3D11Query) {
        let ctx = d3d11.immediate_context();
        // SAFETY: Valid `D3D11_QUERY_EVENT` on the same immediate context; spins until GPU completes
        // queued commands with zero wall-clock sleeps.
        unsafe {
            ctx.End(query);
            ctx.Flush();
            let mut done = 0_u32;
            while ctx
                .GetData(
                    query,
                    Some((&mut done as *mut u32).cast()),
                    std::mem::size_of::<u32>() as u32,
                    0,
                )
                .is_err()
                || done == 0
            {
                std::hint::spin_loop();
            }
        }
    }

    #[test]
    fn ping_pong_staging_resize_format_switch_direct_yuv_and_release() {
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        let mut query: Option<ID3D11Query> = None;
        let qdesc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        // SAFETY: Valid `D3D11_QUERY_EVENT` descriptor on our live device.
        unsafe {
            d3d11
                .device()
                .CreateQuery(&qdesc, Some(&mut query))
                .expect("CreateQuery");
        }
        let query = query.expect("event query");

        // 1. Direct-BGRA ping-pong across mid-match resizes & SDR <-> HDR16F format switches.
        let mut tap = ValorantAutoClipTap::new();
        for &(w, h, fmt) in &[
            (1920_u32, 1080_u32, DXGI_FORMAT_B8G8R8A8_UNORM),
            (2560_u32, 1440_u32, DXGI_FORMAT_B8G8R8A8_UNORM),
            (2560_u32, 1440_u32, DXGI_FORMAT_R16G16B16A16_FLOAT),
            (3840_u32, 2160_u32, DXGI_FORMAT_R16G16B16A16_FLOAT),
            (1920_u32, 1080_u32, DXGI_FORMAT_B8G8R8A8_UNORM),
        ] {
            let tex = make_gpu_tex(&d3d11, w, h, fmt);
            // First poll after allocation/resize/format switch primes slot 0 and returns None.
            assert!(tap.sample_killfeed(&d3d11, &tex).is_none());
            assert!(tap.killfeed.primed);
            wait_gpu_fence(&d3d11, &query);
            let view = tap
                .sample_killfeed(&d3d11, &tex)
                .expect("completed ping-pong slot must map non-blockingly");
            let (vx, vy, vw, vh) = valorant_16_9_viewport(w, h);
            let (_, _, rw, rh) =
                norm_rect_in_viewport(LIVE_KILLFEED_NORM, vx, vy, vw, vh, w, h).expect("roi");
            assert_eq!((view.width, view.height), (rw as usize, rh as usize));
        }
        tap.release();
        assert!(tap.killfeed.textures[0].is_none() && tap.killfeed.textures[1].is_none());
        assert!(!tap.killfeed.primed);
        assert_eq!(tap.killfeed.rgb_buf.capacity(), 0);

        // 2. Direct-YUV gated 5 Hz ROI copy: 0 full-screen BGRA copies, 1 ROI copy per armed poll,
        //    clean SurfaceMismatch recovery on mid-match resize, and full release on cancel.
        let (slot, mut frame_tap) = LatestFrameSlot::create(&d3d11).expect("slot");
        let conv = GpuColorConverter::new_scaled_with_format(
            &d3d11,
            1920,
            1080,
            1920,
            1080,
            60,
            6,
            YuvOutputFormat::Nv12,
        )
        .expect("converter");
        slot.enable_direct_yuv_handoff(conv, 2).expect("direct_yuv");

        let tex_1080 = make_gpu_tex(&d3d11, 1920, 1080, DXGI_FORMAT_B8G8R8A8_UNORM);
        let tex_1440 = make_gpu_tex(&d3d11, 2560, 1440, DXGI_FORMAT_B8G8R8A8_UNORM);
        frame_tap.on_frame(
            &tex_1080,
            &FrameMeta {
                width: 1920,
                height: 1080,
                frame_index: 1,
                qpc_hns: replay_core::QpcTimestamp::from_hns(100_000),
            },
        );
        // Arm 1080p ROI copy, then send 8 WGC frames — only the 1st frame should run the ROI copy.
        assert!(tap.sample_killfeed_direct_yuv(&d3d11, &slot).is_none());
        for i in 2..=9_u64 {
            frame_tap.on_frame(
                &tex_1080,
                &FrameMeta {
                    width: 1920,
                    height: 1080,
                    frame_index: i,
                    qpc_hns: replay_core::QpcTimestamp::from_hns(i as i64 * 100_000),
                },
            );
        }
        let stats = slot.direct_yuv_tap_stats();
        assert_eq!(stats.full_bgra_copies, 0);
        assert!(!stats.has_full_bgra_texture);
        assert_eq!(stats.roi_copies, 1);

        wait_gpu_fence(&d3d11, &query);
        let view_1080 = tap
            .sample_killfeed_direct_yuv(&d3d11, &slot)
            .expect("direct-YUV ROI view");
        let (_, _, rw1080, rh1080) =
            norm_rect_in_viewport(LIVE_KILLFEED_NORM, 0, 0, 1920, 1080, 1920, 1080).unwrap();
        assert_eq!(
            (view_1080.width, view_1080.height),
            (rw1080 as usize, rh1080 as usize)
        );

        // Next poll already armed slot 1 at 1080p; suddenly delivering 1440p must report
        // SurfaceMismatch cleanly and recover on the next poll + frame.
        frame_tap.on_frame(
            &tex_1440,
            &FrameMeta {
                width: 2560,
                height: 1440,
                frame_index: 10,
                qpc_hns: replay_core::QpcTimestamp::from_hns(1_000_000),
            },
        );
        assert!(matches!(
            slot.direct_yuv_roi_status(),
            DirectYuvRoiStatus::SurfaceMismatch(_)
        ));
        assert!(tap.sample_killfeed_direct_yuv(&d3d11, &slot).is_none());
        frame_tap.on_frame(
            &tex_1440,
            &FrameMeta {
                width: 2560,
                height: 1440,
                frame_index: 11,
                qpc_hns: replay_core::QpcTimestamp::from_hns(1_100_000),
            },
        );
        wait_gpu_fence(&d3d11, &query);
        let view_1440 = tap
            .sample_killfeed_direct_yuv(&d3d11, &slot)
            .expect("recovered 1440p direct-YUV ROI view");
        let (_, _, rw1440, rh1440) =
            norm_rect_in_viewport(LIVE_KILLFEED_NORM, 0, 0, 2560, 1440, 2560, 1440).unwrap();
        assert_eq!(
            (view_1440.width, view_1440.height),
            (rw1440 as usize, rh1440 as usize)
        );
        assert_eq!(slot.direct_yuv_tap_stats().full_bgra_copies, 0);

        tap.cancel_pending_direct_yuv(&slot);
        tap.release();
        assert_eq!(slot.direct_yuv_roi_status(), DirectYuvRoiStatus::Idle);
        assert!(tap.killfeed.textures[0].is_none() && tap.killfeed.textures[1].is_none());
        assert_eq!(tap.killfeed.rgb_buf.capacity(), 0);
    }
}
