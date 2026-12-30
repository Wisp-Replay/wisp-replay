use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

use crate::d3d11::D3d11Context;
use crate::wgc::CaptureError;

/// Copy a live GPU BGRA `ID3D11Texture2D` frame into CPU-accessible packed RGBA8 pixels.
///
/// Allocates a transient staging texture only when invoked (0% GPU/CPU overhead during normal
/// replay buffering) so screenshots capture borderless games cleanly at native resolution.
pub fn capture_d3d11_texture_rgba(
    d3d11: &D3d11Context,
    src: &ID3D11Texture2D,
) -> Result<(u32, u32, Vec<u8>), CaptureError> {
    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `src` is a valid live `ID3D11Texture2D`; `GetDesc` writes to a stack struct.
    unsafe {
        src.GetDesc(&mut src_desc);
    }
    let width = src_desc.Width;
    let height = src_desc.Height;
    if width == 0 || height == 0 {
        return Err(CaptureError::ScreenshotFailed("zero-dimension texture"));
    }

    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: src_desc.Format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut staging_opt: Option<ID3D11Texture2D> = None;
    // SAFETY: Valid D3D11 staging texture descriptor on our multithread-protected device.
    unsafe {
        d3d11
            .device()
            .CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))
    }
    .map_err(|source| CaptureError::Win32 {
        context: "CreateTexture2D(staging screenshot)",
        source,
    })?;
    let staging = staging_opt.ok_or(CaptureError::ScreenshotFailed(
        "null staging screenshot texture",
    ))?;

    let ctx = d3d11.immediate_context();
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: `staging` matches `src` dimensions/format; `CopyResource` + `Map` read BGRA rows
    // synchronously and immediately `Unmap`.
    unsafe {
        ctx.CopyResource(&staging, src);
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|source| CaptureError::Win32 {
                context: "ID3D11DeviceContext::Map(staging screenshot)",
                source,
            })?;
    }

    let mut rgba = vec![0_u8; (width as usize) * (height as usize) * 4];
    let row_pitch = mapped.RowPitch as usize;
    let src_base = mapped.pData as *const u8;
    let is_fp16 = src_desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
    let min_row_bytes = (width as usize) * if is_fp16 { 8 } else { 4 };
    if !src_base.is_null() && row_pitch >= min_row_bytes {
        for y in 0..(height as usize) {
            // SAFETY: Mapped staging surface holds at least `height * row_pitch` readable bytes.
            let src_row =
                unsafe { std::slice::from_raw_parts(src_base.add(y * row_pitch), min_row_bytes) };
            let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
            if is_fp16 {
                rgba16f_row_to_srgb_rgba8(src_row, dst_row);
            } else {
                bgra_row_to_rgba(src_row, dst_row);
            }
        }
    }

    // SAFETY: Always unmap the staging texture before returning.
    unsafe {
        ctx.Unmap(&staging, 0);
    }

    Ok((width, height, rgba))
}

/// Fallback full-screen GDI snapshot of the primary display used when Instant Replay is stopped.
pub fn capture_primary_screen_rgba() -> Result<(u32, u32, Vec<u8>), CaptureError> {
    // SAFETY: Standard Win32 GDI screen BitBlt into a 32-bit top-down DIB section.
    unsafe {
        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        if w <= 0 || h <= 0 {
            return Err(CaptureError::ScreenshotFailed(
                "invalid primary screen size",
            ));
        }
        let width = w as u32;
        let height = h as u32;

        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return Err(CaptureError::ScreenshotFailed("GetDC(desktop) failed"));
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            let _ = ReleaseDC(None, screen_dc);
            return Err(CaptureError::ScreenshotFailed(
                "CreateCompatibleDC(screenshot) failed",
            ));
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits_ptr: *mut c_void = ptr::null_mut();
        let dib = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0);
        let Ok(hbmp) = dib else {
            let _ = DeleteDC(mem_dc);
            let _ = ReleaseDC(None, screen_dc);
            return Err(CaptureError::ScreenshotFailed(
                "CreateDIBSection(screenshot) failed",
            ));
        };

        let old = SelectObject(mem_dc, hbmp.into());
        let blit_ok = BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), 0, 0, SRCCOPY).is_ok();
        let _ = GdiFlush();

        let mut rgba = vec![0_u8; (width as usize) * (height as usize) * 4];
        if blit_ok && !bits_ptr.is_null() {
            let src = std::slice::from_raw_parts(bits_ptr as *const u8, rgba.len());
            bgra_row_to_rgba(src, &mut rgba);
        }

        let _ = SelectObject(mem_dc, old);
        let _ = DeleteObject(hbmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = ReleaseDC(None, screen_dc);

        if !blit_ok {
            return Err(CaptureError::ScreenshotFailed(
                "BitBlt(primary screenshot) failed",
            ));
        }
        Ok((width, height, rgba))
    }
}

fn bgra_row_to_rgba(src_bgra: &[u8], dst_rgba: &mut [u8]) {
    for (s, d) in src_bgra
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst_rgba.as_chunks_mut::<4>().0.iter_mut())
    {
        d[0] = s[2];
        d[1] = s[1];
        d[2] = s[0];
        d[3] = 255;
    }
}

/// Convert IEEE 754 binary16 (half-precision float) bits to `f32`.
fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from((bits >> 15) & 1) << 31;
    let exp = u32::from((bits >> 10) & 0x1F);
    let frac = u32::from(bits & 0x03FF);
    if exp == 0 {
        if frac == 0 {
            return f32::from_bits(sign);
        }
        let val = (frac as f32) * (2.0_f32).powi(-24);
        return if sign != 0 { -val } else { val };
    }
    if exp == 31 {
        return f32::from_bits(sign | 0x7F80_0000 | (frac << 13));
    }
    let f32_exp = (exp + 112) << 23;
    f32::from_bits(sign | f32_exp | (frac << 13))
}

#[inline]
fn linear_scrgb_to_srgb_u8(v: f32) -> u8 {
    // Smooth C1 shoulder Reinhard tone-map for bright HDR highlights (> 0.8 linear, SDR white = 1.0),
    // strictly monotonic across [0.0, +inf) before standard sRGB OETF into 8-bit PNG.
    let clamped = if v.is_finite() { v.max(0.0) } else { 0.0 };
    let mapped = if clamped <= 0.8 {
        clamped
    } else {
        // At 0.8 -> 0.8 (slope 1.0), at 1.0 -> 0.9, asymptotically -> 1.0.
        1.0 - (0.04 / (clamped - 0.6))
    }
    .clamp(0.0, 1.0);
    let srgb = if mapped <= 0.003_130_8 {
        mapped * 12.92
    } else {
        1.055 * mapped.powf(1.0 / 2.4) - 0.055
    };
    (srgb * 255.0).round().clamp(0.0, 255.0) as u8
}

const F16_TO_SRGB_LUT_LEN: usize = 65_536;

static F16_TO_SRGB_LUT: OnceLock<Box<[u8; F16_TO_SRGB_LUT_LEN]>> = OnceLock::new();

#[inline]
fn f16_to_srgb_lut() -> &'static [u8; F16_TO_SRGB_LUT_LEN] {
    F16_TO_SRGB_LUT.get_or_init(|| {
        Box::new(std::array::from_fn(|bits| {
            linear_scrgb_to_srgb_u8(f16_to_f32(bits as u16))
        }))
    })
}

fn rgba16f_row_to_srgb_rgba8(src_fp16: &[u8], dst_rgba: &mut [u8]) {
    let lut = f16_to_srgb_lut();
    for (s, d) in src_fp16
        .as_chunks::<8>()
        .0
        .iter()
        .zip(dst_rgba.as_chunks_mut::<4>().0.iter_mut())
    {
        d[0] = lut[usize::from(u16::from_le_bytes([s[0], s[1]]))];
        d[1] = lut[usize::from(u16::from_le_bytes([s[2], s[3]]))];
        d[2] = lut[usize::from(u16::from_le_bytes([s[4], s[5]]))];
        d[3] = 255;
    }
}

/// Convert one row of linear `DXGI_FORMAT_R16G16B16A16_FLOAT` (scRGB) pixels into packed 8-bit
/// sRGB RGB24 using the monotonic C1 HDR shoulder tone-map.
pub fn rgba16f_row_to_srgb_rgb24(src_fp16: &[u8], dst_rgb: &mut [u8]) {
    let lut = f16_to_srgb_lut();
    for (s, d) in src_fp16
        .as_chunks::<8>()
        .0
        .iter()
        .zip(dst_rgb.as_chunks_mut::<3>().0.iter_mut())
    {
        d[0] = lut[usize::from(u16::from_le_bytes([s[0], s[1]]))];
        d[1] = lut[usize::from(u16::from_le_bytes([s[2], s[3]]))];
        d[2] = lut[usize::from(u16::from_le_bytes([s[4], s[5]]))];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_lut_matches_scalar_for_every_bit_pattern() {
        let lut = f16_to_srgb_lut();
        for bits in 0..=u16::MAX {
            let expected = linear_scrgb_to_srgb_u8(f16_to_f32(bits));
            assert_eq!(lut[usize::from(bits)], expected, "bits=0x{bits:04x}");
        }
    }

    #[test]
    fn f16_rgb24_handles_odd_width_and_padded_row_pitch() {
        let width = 3;
        let row_pitch = width * 8 + 5;
        let pixels = [
            [0x0000_u16, 0x3c00, 0x7bff, 0xffff],
            [0x0400, 0x3555, 0x7e00, 0x0000],
            [0xfc00, 0x0001, 0x7d00, 0x8000],
        ];
        let mut src = vec![0xa5_u8; row_pitch];
        for (pixel, channels) in pixels.iter().enumerate() {
            for (channel, &bits) in channels.iter().enumerate() {
                src[pixel * 8 + channel * 2..pixel * 8 + channel * 2 + 2]
                    .copy_from_slice(&bits.to_le_bytes());
            }
        }
        let mut dst = vec![0_u8; width * 3];
        rgba16f_row_to_srgb_rgb24(&src, &mut dst);

        let mut expected = Vec::with_capacity(width * 3);
        for channels in pixels {
            for &bits in &channels[..3] {
                expected.push(linear_scrgb_to_srgb_u8(f16_to_f32(bits)));
            }
        }
        assert_eq!(dst, expected);
    }
}
