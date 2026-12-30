//! Reusable zero-injection DirectComposition + Flip-Model MPO presenter for Wisp's native Win32
//! overlays (`cope_overlay.rs`, `hud.rs`, `toast.rs`).
//!
//! Uses `WS_EX_NOREDIRECTIONBITMAP` + `IDCompositionDevice` + `DXGI_SWAP_EFFECT_FLIP_DISCARD` +
//! `DXGI_ALPHA_MODE_PREMULTIPLIED` so Windows 10/11 DWM composites overlays directly on a hardware
//! Multi-Plane Overlay (MPO) plane over Windows 11 Fullscreen Optimizations (FSO) and Windowed
//! Fullscreen games — with **zero** DLL injection, **zero** GDI redirection bitmap overhead, and
//! **`0 MB` GPU/VRAM while hidden** (lazy init on first paint, full teardown via [`Self::release`]
//! on hide/dismiss).

use tracing::warn;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_SINGLETHREADED, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGISwapChain1,
};
use windows_core::Interface;

struct ActiveDComp {
    // Declared in strict reverse COM dependency order so Rust's top-down drop releases visual &
    // target before the DirectComposition device, swapchain, and D3D11 device.
    visual: IDCompositionVisual,
    target: IDCompositionTarget,
    dcomp_device: IDCompositionDevice,
    swap_chain: IDXGISwapChain1,
    context: ID3D11DeviceContext,
    _device: ID3D11Device,
    width: u32,
    height: u32,
    needs_commit: bool,
}

impl ActiveDComp {
    fn create(hwnd: HWND, width: u32, height: u32) -> Result<Self, String> {
        let levels = [
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_SINGLETHREADED;

        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        // SAFETY: Standard D3D11 device creation on the overlay's dedicated thread; falls back to
        // WARP software rasterizer if hardware device creation fails (e.g. RDP/headless).
        let created = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut context_opt),
            )
        };
        if created.is_err() {
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    windows::Win32::Foundation::HMODULE::default(),
                    flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device_opt),
                    None,
                    Some(&mut context_opt),
                )
            }
            .map_err(|e| format!("D3D11CreateDevice(DComp): {e}"))?;
        }

        let device =
            device_opt.ok_or_else(|| "D3D11CreateDevice returned null device".to_string())?;
        let context =
            context_opt.ok_or_else(|| "D3D11CreateDevice returned null context".to_string())?;

        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| format!("ID3D11Device -> IDXGIDevice: {e}"))?;
        // SAFETY: Queries adapter and parent `IDXGIFactory2` from our newly created DXGI device.
        let factory: IDXGIFactory2 = unsafe {
            let adapter = dxgi_device
                .GetAdapter()
                .map_err(|e| format!("IDXGIDevice::GetAdapter: {e}"))?;
            adapter
                .GetParent()
                .map_err(|e| format!("IDXGIAdapter::GetParent(IDXGIFactory2): {e}"))?
        };

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: 0,
        };

        // SAFETY: Creates a Flip-Model premultiplied-alpha composition swapchain bound to our own
        // `WS_EX_NOREDIRECTIONBITMAP` HWND via a single pure `IDCompositionVisual` (MPO-eligible).
        let (swap_chain, dcomp_device, target, visual) = unsafe {
            let sc = factory
                .CreateSwapChainForComposition(&device, &desc, None)
                .map_err(|e| format!("CreateSwapChainForComposition: {e}"))?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)
                .map_err(|e| format!("DCompositionCreateDevice: {e}"))?;
            let target = dcomp
                .CreateTargetForHwnd(hwnd, true)
                .map_err(|e| format!("CreateTargetForHwnd: {e}"))?;
            let visual = dcomp
                .CreateVisual()
                .map_err(|e| format!("CreateVisual: {e}"))?;
            visual
                .SetContent(&sc)
                .map_err(|e| format!("IDCompositionVisual::SetContent: {e}"))?;
            target
                .SetRoot(&visual)
                .map_err(|e| format!("IDCompositionTarget::SetRoot: {e}"))?;
            (sc, dcomp, target, visual)
        };

        Ok(Self {
            visual,
            target,
            dcomp_device,
            swap_chain,
            context,
            _device: device,
            width: width.max(1),
            height: height.max(1),
            needs_commit: true,
        })
    }

    fn upload_and_present(
        &mut self,
        width: u32,
        height: u32,
        premul_bgra: &[u8],
    ) -> Result<(), String> {
        let w = width.max(1);
        let h = height.max(1);

        // SAFETY: Resizes swapchain if client DPI/dimensions changed, uploads premultiplied BGRA
        // pixels straight into backbuffer 0, presents non-blocking (`SyncInterval = 0`), and
        // commits + waits on initial bind or resize so DWM atomically receives a populated
        // MPO-eligible visual before the overlay HWND becomes visible.
        unsafe {
            if w != self.width || h != self.height {
                self.swap_chain
                    .ResizeBuffers(2, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))
                    .map_err(|e| format!("IDXGISwapChain1::ResizeBuffers: {e}"))?;
                self.width = w;
                self.height = h;
                self.needs_commit = true;
            }

            let backbuf: ID3D11Texture2D = self
                .swap_chain
                .GetBuffer(0)
                .map_err(|e| format!("IDXGISwapChain1::GetBuffer(0): {e}"))?;
            self.context.UpdateSubresource(
                &backbuf,
                0,
                None,
                premul_bgra.as_ptr().cast(),
                w * 4,
                0,
            );
            self.swap_chain
                .Present(0, DXGI_PRESENT(0))
                .ok()
                .map_err(|e| format!("IDXGISwapChain1::Present: {e}"))?;
            if self.needs_commit {
                self.dcomp_device
                    .Commit()
                    .map_err(|e| format!("IDCompositionDevice::Commit: {e}"))?;
                let _ = self.dcomp_device.WaitForCommitCompletion();
                self.needs_commit = false;
            }
        }
        Ok(())
    }

    fn teardown(self) {
        // SAFETY: Explicitly detaches visual & drops `IDCompositionTarget` BEFORE committing so DWM
        // immediately releases the HWND composition slot (preventing
        // `DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED` on rapid overlay hide -> re-show toggles).
        let Self {
            visual,
            target,
            dcomp_device,
            swap_chain,
            context,
            _device,
            ..
        } = self;
        unsafe {
            let _ = target.SetRoot(None);
            let _ = visual.SetContent(None);
        }
        drop(visual);
        drop(target);
        unsafe {
            let _ = dcomp_device.Commit();
            let _ = dcomp_device.WaitForCommitCompletion();
        }
        drop(dcomp_device);
        drop(swap_chain);
        drop(context);
        drop(_device);
    }
}

/// Thread-local lazy DirectComposition presenter for a single `WS_EX_NOREDIRECTIONBITMAP` overlay.
///
/// Holds **zero** GPU resources until the first paint while visible, and reclaims 100% of VRAM and
/// D3D11/DComp objects the moment [`Self::release`] is called on hide/dismiss.
#[derive(Default)]
pub struct DCompPresenter {
    active: Option<ActiveDComp>,
    premul_scratch: Vec<u8>,
}

impl DCompPresenter {
    /// Upload a top-down 32-bit GDI/BGRA DIB buffer (`len == width * height * 4`) to the DirectComposition
    /// Flip-Model swapchain with uniform `window_alpha` (`0..=255`), handling GDI's zeroed alpha byte
    /// via exact premultiplication.
    ///
    /// Automatically recovers once from GPU driver reset / `DXGI_ERROR_DEVICE_REMOVED`.
    pub fn present_bgra(
        &mut self,
        hwnd: HWND,
        bgra_opaque: &[u8],
        width: u32,
        height: u32,
        window_alpha: u8,
    ) -> bool {
        let expected = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if width == 0 || height == 0 || bgra_opaque.len() < expected {
            return false;
        }

        premultiply_opaque_bgra(
            &bgra_opaque[..expected],
            window_alpha,
            &mut self.premul_scratch,
        );

        present_premul_slice(
            &mut self.active,
            hwnd,
            &self.premul_scratch,
            width,
            height,
            "present",
        )
    }

    /// Upload an already-premultiplied per-pixel transparent BGRA buffer (`len == width * height * 4`)
    /// directly to the DirectComposition Flip-Model swapchain (`DXGI_ALPHA_MODE_PREMULTIPLIED`),
    /// leaving `alpha == 0` pixels 100% transparent over the underlying game viewport.
    #[cfg(test)]
    pub fn present_premultiplied_bgra(
        &mut self,
        hwnd: HWND,
        premul_bgra: &[u8],
        width: u32,
        height: u32,
    ) -> bool {
        present_premul_slice(
            &mut self.active,
            hwnd,
            premul_bgra,
            width,
            height,
            "premul present",
        )
    }

    /// Release all DirectComposition / DXGI / D3D11 resources (`0 MB` idle VRAM when overlay is hidden).
    pub fn release(&mut self) {
        if let Some(active) = self.active.take() {
            active.teardown();
        }
        self.premul_scratch.clear();
        self.premul_scratch.shrink_to_fit();
    }
}

fn present_premul_slice(
    active: &mut Option<ActiveDComp>,
    hwnd: HWND,
    premul_bgra: &[u8],
    width: u32,
    height: u32,
    label: &str,
) -> bool {
    let expected = (width as usize)
        .saturating_mul(height as usize)
        .saturating_mul(4);
    if width == 0 || height == 0 || premul_bgra.len() < expected {
        return false;
    }
    let slice = &premul_bgra[..expected];

    for attempt in 0..2 {
        if active.is_none() {
            match ActiveDComp::create(hwnd, width, height) {
                Ok(a) => *active = Some(a),
                Err(err) => {
                    if attempt == 0 {
                        warn!(error = %err, "DirectComposition init failed");
                    }
                    return false;
                }
            }
        }
        let present_err = active
            .as_mut()
            .and_then(|a| a.upload_and_present(width, height, slice).err());
        match present_err {
            None => return true,
            Some(err) => {
                warn!(error = %err, attempt, "DirectComposition {label} failed; recreating device");
                if let Some(old) = active.take() {
                    old.teardown();
                }
            }
        }
    }
    false
}

/// Convert opaque GDI BGRA pixels (whose byte 3 is zeroed by Win32 GDI) into exact premultiplied
/// BGRA for `DXGI_ALPHA_MODE_PREMULTIPLIED` at uniform `alpha` (`0..=255`).
fn premultiply_opaque_bgra(src: &[u8], alpha: u8, dst: &mut Vec<u8>) {
    dst.resize(src.len(), 0);
    if alpha == 255 {
        for (s, d) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0.iter_mut())
        {
            d[0] = s[0];
            d[1] = s[1];
            d[2] = s[2];
            d[3] = 255;
        }
        return;
    }
    if alpha == 0 {
        dst.fill(0);
        return;
    }
    let a = u32::from(alpha);
    for (s, d) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0.iter_mut())
    {
        d[0] = ((u32::from(s[0]) * a + 127) / 255) as u8;
        d[1] = ((u32::from(s[1]) * a + 127) / 255) as u8;
        d[2] = ((u32::from(s[2]) * a + 127) / 255) as u8;
        d[3] = alpha;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiply_sets_alpha_and_scales_channels_accurately() {
        let src = [200_u8, 100, 50, 0, 255, 0, 128, 0];
        let mut dst = Vec::new();

        premultiply_opaque_bgra(&src, 255, &mut dst);
        assert_eq!(dst, [200, 100, 50, 255, 255, 0, 128, 255]);

        premultiply_opaque_bgra(&src, 128, &mut dst);
        assert_eq!(dst[3], 128);
        assert_eq!(dst[0], 100); // 200 * 128 / 255 = 100.39 -> 100
        assert_eq!(dst[1], 50); // 100 * 128 / 255 = 50.19 -> 50
        assert_eq!(dst[2], 25); // 50 * 128 / 255 = 25.09 -> 25
        assert_eq!(dst[4], 128);

        premultiply_opaque_bgra(&src, 0, &mut dst);
        assert_eq!(dst, [0; 8]);
    }

    #[test]
    fn dcomp_presenter_creates_resizes_releases_and_rebinds_cleanly() {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WNDCLASSW,
            WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        use windows_core::PCWSTR;

        unsafe extern "system" fn test_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let cls: Vec<u16> = OsStr::new("WispDCompTestWnd")
            .encode_wide()
            .chain(Some(0))
            .collect();
        // SAFETY: Creates a hidden test HWND strictly to validate DirectComposition MPO lifecycle.
        unsafe {
            let hinst = GetModuleHandleW(None).ok().map(Into::into);
            let wc = WNDCLASSW {
                lpfnWndProc: Some(test_wnd_proc),
                hInstance: hinst.unwrap_or_default(),
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP,
                PCWSTR(cls.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                128,
                64,
                None,
                None,
                hinst,
                None,
            )
            .expect("create hidden WS_EX_NOREDIRECTIONBITMAP test window");

            let mut presenter = DCompPresenter::default();
            let frame1 = vec![0x44_u8; 128 * 64 * 4];
            assert!(presenter.present_bgra(hwnd, &frame1, 128, 64, 238));

            // Resize in-place (simulates DPI scale change across monitors)
            let frame2 = vec![0x88_u8; 256 * 96 * 4];
            assert!(presenter.present_bgra(hwnd, &frame2, 256, 96, 200));

            // Full hide teardown (`0 MB` idle VRAM)
            presenter.release();
            assert!(presenter.active.is_none());

            // Immediate re-show on the SAME HWND (must not hit WINDOW_ALREADY_COMPOSED!)
            assert!(presenter.present_bgra(hwnd, &frame1, 128, 64, 242));

            presenter.release();
            let _ = DestroyWindow(hwnd);

            // Also verify WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOREDIRECTIONBITMAP
            // click-through transparent DirectComposition window (`WispAimTrailOverlay`).
            use windows::Win32::UI::WindowsAndMessaging::{WS_EX_LAYERED, WS_EX_TRANSPARENT};
            let trail_hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOREDIRECTIONBITMAP,
                PCWSTR(cls.as_ptr()),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                128,
                64,
                None,
                None,
                hinst,
                None,
            )
            .expect("create hidden click-through WS_EX_LAYERED|WS_EX_TRANSPARENT|WS_EX_NOREDIRECTIONBITMAP test window");
            let premul = vec![0_u8; 128 * 64 * 4];
            assert!(presenter.present_premultiplied_bgra(trail_hwnd, &premul, 128, 64));
            presenter.release();
            let _ = DestroyWindow(trail_hwnd);
        }
    }
}
