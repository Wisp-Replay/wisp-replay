use replay_core::{AdapterCandidate, select_hardware_adapter};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Multithread, ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
    DXGI_FORMAT_P010, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_RATIONAL,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIAdapter,
    IDXGIAdapter1, IDXGIAdapter3, IDXGIDevice, IDXGIFactory1, IDXGIOutput6,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
use windows_core::Interface;

use crate::wgc::CaptureError;

/// Metadata describing a hardware or software DXGI adapter.
#[derive(Clone, Debug)]
pub struct AdapterInfo {
    pub index: u32,
    pub name: String,
    pub luid: u64,
    pub vendor_id: u32,
    pub device_id: u32,
    pub dedicated_vram_mb: u64,
    pub shared_system_mem_mb: u64,
    /// Exact User-Mode Driver (`UMD`) version formatted as `a.b.c.d` via `IDXGIAdapter::CheckInterfaceSupport`.
    pub driver_version: Option<String>,
    pub is_software: bool,
    pub owns_target_output: bool,
}

fn query_umd_driver_version(adapter: &IDXGIAdapter1) -> Option<String> {
    // SAFETY: `CheckInterfaceSupport` with `IDXGIDevice::IID` queries the UMD version into a stack `i64`.
    let raw = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.ok()? as u64;
    if raw == 0 {
        return None;
    }
    let a = (raw >> 48) & 0xFFFF;
    let b = (raw >> 32) & 0xFFFF;
    let c = (raw >> 16) & 0xFFFF;
    let d = raw & 0xFFFF;
    Some(format!("{a}.{b}.{c}.{d}"))
}

/// Result of probing GPU-side BGRA/FP16 -> NV12/P010 video processor readiness.
#[derive(Clone, Copy, Debug)]
pub struct Nv12Support {
    pub video_device_available: bool,
    pub bgra_input_supported: bool,
    pub nv12_output_supported: bool,
    pub fp16_input_supported: bool,
    pub p010_output_supported: bool,
}

impl Nv12Support {
    #[must_use]
    pub const fn is_ready(self) -> bool {
        self.video_device_available && self.bgra_input_supported && self.nv12_output_supported
    }

    #[must_use]
    pub const fn is_hdr_p010_ready(self) -> bool {
        self.video_device_available && self.p010_output_supported
    }
}

/// Detect whether the target monitor (or any connected monitor when `None`) currently has Windows
/// HDR enabled (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`) via `IDXGIOutput6::GetDesc1`.
#[must_use]
pub fn is_monitor_hdr(target_monitor: Option<HMONITOR>) -> bool {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return false;
    };
    let mut adapter_idx = 0_u32;
    loop {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_idx) }) else {
            break;
        };
        let mut out_idx = 0_u32;
        loop {
            let Ok(output) = (unsafe { adapter.EnumOutputs(out_idx) }) else {
                break;
            };
            if let Ok(out6) = output.cast::<IDXGIOutput6>()
                && let Ok(desc1) = unsafe { out6.GetDesc1() }
            {
                let matches = target_monitor.is_none_or(|m| desc1.Monitor == m);
                if matches {
                    if desc1.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
                        return true;
                    }
                    if target_monitor.is_some() {
                        return false;
                    }
                }
            }
            out_idx += 1;
        }
        adapter_idx += 1;
    }
    false
}

/// Enumerate all DXGI hardware & software display adapters on the machine (used by Diagnostics).
#[must_use]
pub fn list_dxgi_adapters() -> Vec<AdapterInfo> {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut index = 0_u32;
    loop {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let name = utf16_z_to_string(&desc.Description);
            let luid =
                ((desc.AdapterLuid.HighPart as u64) << 32) | u64::from(desc.AdapterLuid.LowPart);
            let is_software = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            out.push(AdapterInfo {
                index,
                name,
                luid,
                vendor_id: desc.VendorId,
                device_id: desc.DeviceId,
                dedicated_vram_mb: (desc.DedicatedVideoMemory as u64) / (1024 * 1024),
                shared_system_mem_mb: (desc.SharedSystemMemory as u64) / (1024 * 1024),
                driver_version: query_umd_driver_version(&adapter),
                is_software,
                owns_target_output: false,
            });
        }
        index += 1;
    }
    out
}

/// Shared D3D11 + DXGI + WinRT Direct3D11 GPU context for zero-copy WGC capture.
pub struct D3d11Context {
    device: ID3D11Device,
    immediate_context: ID3D11DeviceContext,
    winrt_device: IDirect3DDevice,
    adapter3: Option<IDXGIAdapter3>,
    adapter_info: AdapterInfo,
    nv12_support: Nv12Support,
}

impl D3d11Context {
    /// Enumerate DXGI adapters, pick the real hardware GPU owning `target_monitor`
    /// (rejecting WARP and virtual display adapters), create the D3D11 device with
    /// `BGRA_SUPPORT | VIDEO_SUPPORT` and multithread protection, and probe NV12 readiness.
    pub fn new_for_monitor(target_monitor: Option<HMONITOR>) -> Result<Self, CaptureError> {
        // SAFETY: `CreateDXGIFactory1` has no aliasing preconditions and returns an owned COM interface.
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|source| CaptureError::Win32 {
                context: "CreateDXGIFactory1",
                source,
            })?;

        let mut adapters: Vec<IDXGIAdapter1> = Vec::new();
        let mut candidates: Vec<AdapterCandidate> = Vec::new();

        let mut index = 0_u32;
        loop {
            // SAFETY: `EnumAdapters1` returns `DXGI_ERROR_NOT_FOUND` once all adapters are visited.
            let adapter = match unsafe { factory.EnumAdapters1(index) } {
                Ok(a) => a,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(source) => {
                    return Err(CaptureError::Win32 {
                        context: "IDXGIFactory1::EnumAdapters1",
                        source,
                    });
                }
            };

            // SAFETY: `GetDesc1` reads immutable adapter metadata into a stack struct.
            let desc = unsafe { adapter.GetDesc1() }.map_err(|source| CaptureError::Win32 {
                context: "IDXGIAdapter1::GetDesc1",
                source,
            })?;

            let name = utf16_z_to_string(&desc.Description);
            let luid =
                ((desc.AdapterLuid.HighPart as u64) << 32) | u64::from(desc.AdapterLuid.LowPart);
            let is_software = (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            let owns_target_output =
                target_monitor.is_some_and(|m| adapter_owns_monitor(&adapter, m));

            candidates.push(AdapterCandidate {
                index,
                name,
                luid,
                dedicated_video_memory: desc.DedicatedVideoMemory as u64,
                is_software,
                owns_target_output,
            });
            adapters.push(adapter);
            index += 1;
        }

        let selected = select_hardware_adapter(&candidates)?;
        let selected_adapter1 = &adapters[selected.index as usize];
        let adapter_base: IDXGIAdapter =
            selected_adapter1
                .cast()
                .map_err(|source| CaptureError::Win32 {
                    context: "IDXGIAdapter1::cast::<IDXGIAdapter>",
                    source,
                })?;
        let adapter3 = selected_adapter1.cast::<IDXGIAdapter3>().ok();

        let selected_desc = unsafe { selected_adapter1.GetDesc1() }.ok();
        let adapter_info = AdapterInfo {
            index: selected.index,
            name: selected.name.clone(),
            luid: selected.luid,
            vendor_id: selected_desc.map_or(0, |d| d.VendorId),
            device_id: selected_desc.map_or(0, |d| d.DeviceId),
            dedicated_vram_mb: selected.dedicated_video_memory / (1024 * 1024),
            shared_system_mem_mb: selected_desc
                .map_or(0, |d| (d.SharedSystemMemory as u64) / (1024 * 1024)),
            driver_version: query_umd_driver_version(selected_adapter1),
            is_software: false,
            owns_target_output: selected.owns_target_output,
        };

        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        let mut device_opt: Option<ID3D11Device> = None;
        let mut ctx_opt: Option<ID3D11DeviceContext> = None;

        // SAFETY: Passing an explicit `IDXGIAdapter` requires `D3D_DRIVER_TYPE_UNKNOWN`.
        // Output pointers point to valid stack `Option`s initialized to `None`.
        unsafe {
            D3D11CreateDevice(
                &adapter_base,
                D3D_DRIVER_TYPE_UNKNOWN,
                Default::default(),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut ctx_opt),
            )
        }
        .map_err(|source| CaptureError::Win32 {
            context: "D3D11CreateDevice(BGRA_SUPPORT | VIDEO_SUPPORT)",
            source,
        })?;

        let device = device_opt.ok_or(CaptureError::MissingD3d11Device)?;
        let immediate_context = ctx_opt.ok_or(CaptureError::MissingD3d11Device)?;

        // Enable multithread protection because WGC `CreateFreeThreaded` delivers callbacks on
        // WinRT threadpool threads while future stages share the same D3D11 device.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            // SAFETY: Valid `ID3D11Multithread` interface queried from `device`.
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let dxgi_device: IDXGIDevice = device.cast().map_err(|source| CaptureError::Win32 {
            context: "ID3D11Device::cast::<IDXGIDevice>",
            source,
        })?;

        // SAFETY: `dxgi_device` is a valid COM pointer; WinRT returns an `IInspectable`
        // implementing `IDirect3DDevice`.
        let inspectable =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }.map_err(|source| {
                CaptureError::Win32 {
                    context: "CreateDirect3D11DeviceFromDXGIDevice",
                    source,
                }
            })?;
        let winrt_device: IDirect3DDevice =
            inspectable.cast().map_err(|source| CaptureError::Win32 {
                context: "IInspectable::cast::<IDirect3DDevice>",
                source,
            })?;

        let nv12_support = probe_nv12_video_processor(&device);

        Ok(Self {
            device,
            immediate_context,
            winrt_device,
            adapter3,
            adapter_info,
            nv12_support,
        })
    }

    #[must_use]
    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    #[must_use]
    pub fn immediate_context(&self) -> &ID3D11DeviceContext {
        &self.immediate_context
    }

    #[must_use]
    pub fn winrt_device(&self) -> &IDirect3DDevice {
        &self.winrt_device
    }

    #[must_use]
    pub fn adapter3(&self) -> Option<&IDXGIAdapter3> {
        self.adapter3.as_ref()
    }

    #[must_use]
    pub fn adapter_info(&self) -> &AdapterInfo {
        &self.adapter_info
    }

    #[must_use]
    pub const fn nv12_support(&self) -> Nv12Support {
        self.nv12_support
    }
}

fn adapter_owns_monitor(adapter: &IDXGIAdapter1, target: HMONITOR) -> bool {
    let mut output_idx = 0_u32;
    loop {
        // SAFETY: `EnumOutputs` returns `DXGI_ERROR_NOT_FOUND` once all outputs are visited.
        let output = match unsafe { adapter.EnumOutputs(output_idx) } {
            Ok(o) => o,
            Err(_) => return false,
        };
        // SAFETY: `GetDesc` reads immutable output descriptor into a stack struct.
        if let Ok(desc) = unsafe { output.GetDesc() }
            && desc.Monitor == target
        {
            return true;
        }
        output_idx += 1;
    }
}

fn probe_nv12_video_processor(device: &ID3D11Device) -> Nv12Support {
    let Ok(video_device) = device.cast::<ID3D11VideoDevice>() else {
        return Nv12Support {
            video_device_available: false,
            bgra_input_supported: false,
            nv12_output_supported: false,
            fp16_input_supported: false,
            p010_output_supported: false,
        };
    };

    let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
        InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
        InputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        InputWidth: 1920,
        InputHeight: 1080,
        OutputFrameRate: DXGI_RATIONAL {
            Numerator: 60,
            Denominator: 1,
        },
        OutputWidth: 1920,
        OutputHeight: 1080,
        Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    };

    // SAFETY: `content_desc` is a valid stack struct describing a standard 1080p60 progressive video stream.
    let Ok(enumerator) = (unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) })
    else {
        return Nv12Support {
            video_device_available: true,
            bgra_input_supported: false,
            nv12_output_supported: false,
            fp16_input_supported: false,
            p010_output_supported: false,
        };
    };

    // SAFETY: `CheckVideoProcessorFormat` queries read-only GPU format capabilities.
    let bgra_flags =
        unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }.unwrap_or(0);
    let nv12_flags = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12) }.unwrap_or(0);
    let fp16_flags =
        unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_R16G16B16A16_FLOAT) }
            .unwrap_or(0);
    let p010_flags = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_P010) }.unwrap_or(0);

    Nv12Support {
        video_device_available: true,
        bgra_input_supported: (bgra_flags & (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32))
            != 0,
        nv12_output_supported: (nv12_flags
            & (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32))
            != 0,
        fp16_input_supported: (fp16_flags & (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32))
            != 0,
        p010_output_supported: (p010_flags
            & (D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32))
            != 0,
    }
}

fn utf16_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}
