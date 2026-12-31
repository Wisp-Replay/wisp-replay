//! Windows 10/11 zero-copy Windows.Graphics.Capture (`WGC`) + D3D11 capture adapter.
//!
//! All raw COM/WinRT/Win32 `unsafe` calls are isolated in internal modules behind safe RAII types.

mod com;
mod d3d11;
mod nv12;
mod screenshot;
mod sources;
mod targets;
mod telemetry;
mod wgc;

pub use com::WinRtGuard;
pub use d3d11::{AdapterInfo, D3d11Context, Nv12Support, is_monitor_hdr, list_dxgi_adapters};
pub use nv12::{
    DirectYuvRoiStatus, DirectYuvTapStats, GpuColorConverter, LatestFrameSlot, LatestFrameTap,
    PinnedGpuFrame, YuvOutputFormat, texture_dimensions,
};
pub use screenshot::{
    capture_d3d11_texture_rgba, capture_primary_screen_rgba, rgba16f_row_to_srgb_rgb24,
};
pub use sources::{
    ActiveGameCandidate, ActiveGameDetector, MonitorDiagInfo, MonitorInfo,
    detect_active_game_candidate, extract_video_thumbnail, is_process_key_alive,
    list_capture_sources_with_previews, list_monitors_diag_info, list_monitors_info,
    list_visible_app_processes,
};
pub use targets::{ResolvedTarget, resolve_target};
pub use telemetry::{ProcessTelemetry, ResourceSnapshot, query_qpc_timestamp};
pub use wgc::{
    CaptureError, CapturePixelFormat, CaptureSessionGuard, GpuFrameTap, NoopFrameTap, WgcCapturer,
};
