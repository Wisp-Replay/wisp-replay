use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use replay_core::{
    AdapterSelectionError, CaptureStats, CaptureSummary, FrameMeta, FramePacer, HNS_PER_SECOND,
    MAX_RETAINED_INTERVALS, PaceDecision, QpcTimestamp,
};
use thiserror::Error;
use tracing::{debug, warn};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::IsWindow;
use windows_core::{AgileReference, IInspectable, Interface, Ref};

use crate::d3d11::D3d11Context;
use crate::targets::ResolvedTarget;
use crate::telemetry::query_qpc_timestamp;

/// Read-only GPU frame-tap observer seam for zero-copy downstream processing
/// (Slice 02 hardware encoder input, and Phase 2 throttled read-only GPU ROI detection).
pub trait GpuFrameTap: Send + 'static {
    /// Invoked on the WGC capture callback thread for every paced/accepted frame.
    /// Implementations must NOT stall the callback or perform synchronous CPU texture readback.
    fn on_frame(&mut self, texture: &ID3D11Texture2D, meta: &FrameMeta);
}

/// Zero-cost default frame tap used when no downstream consumer or Phase 2 detector is attached.
#[derive(Debug, Default)]
pub struct NoopFrameTap;

impl GpuFrameTap for NoopFrameTap {
    #[inline]
    fn on_frame(&mut self, _texture: &ID3D11Texture2D, _meta: &FrameMeta) {}
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("capture target not found: {0}")]
    TargetNotFound(String),
    #[error(transparent)]
    AdapterSelection(#[from] AdapterSelectionError),
    #[error("D3D11CreateDevice succeeded but returned a null device or context")]
    MissingD3d11Device,
    #[error("invalid QPC clock reading")]
    InvalidQpcClock,
    #[error("Windows.Graphics.Capture is not supported on this OS build")]
    WgcUnsupported,
    #[error("screenshot capture failed: {0}")]
    ScreenshotFailed(&'static str),
    #[error("Windows API error in {context}: {source}")]
    Win32 {
        context: &'static str,
        #[source]
        source: windows_core::Error,
    },
}

struct SharedCaptureState<T: GpuFrameTap> {
    pacer: FramePacer,
    stats: CaptureStats,
    tap: T,
    last_size: SizeInt32,
    qpc_offset_hns: Option<i64>,
    next_frame_index: u64,
}

/// Active WGC capture session guard. Calling [`stop`] (or dropping) closes the WGC session
/// and frame pool cleanly before returning final statistics.
pub struct CaptureSessionGuard<T: GpuFrameTap> {
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    frame_arrived_token: i64,
    item_closed_token: Option<i64>,
    target_closed: Arc<AtomicBool>,
    target_hwnd: Option<isize>,
    started_at: Instant,
    initial_size: SizeInt32,
    state: Arc<Mutex<SharedCaptureState<T>>>,
    closed: bool,
}

impl<T: GpuFrameTap> CaptureSessionGuard<T> {
    #[must_use]
    pub fn initial_size(&self) -> (u32, u32) {
        (
            self.initial_size.Width.max(0) as u32,
            self.initial_size.Height.max(0) as u32,
        )
    }

    /// Returns `true` once the captured window or display item has been closed/destroyed by Windows
    /// (`GraphicsCaptureItem::Closed` or `!IsWindow(hwnd)`).
    #[must_use]
    pub fn is_target_closed(&self) -> bool {
        if self.target_closed.load(Ordering::Acquire) {
            return true;
        }
        if let Some(raw_hwnd) = self.target_hwnd {
            let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
            // SAFETY: `IsWindow` safely inspects whether a Win32 HWND handle is still valid.
            if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
                self.target_closed.store(true, Ordering::Release);
                return true;
            }
        }
        false
    }

    /// Snapshot live telemetry counters without stopping capture.
    #[must_use]
    pub fn live_counts(&self) -> (u64, u64, u64, u64) {
        match self.state.lock() {
            Ok(guard) => (
                guard.stats.arrived_frames(),
                guard.stats.accepted_frames(),
                guard.stats.paced_skipped_frames(),
                guard.stats.dropped_frames(),
            ),
            Err(_) => (0, 0, 0, 0),
        }
    }

    /// Snapshot the full bounded pacing summary without stopping capture, computing percentiles
    /// outside the WGC state mutex.
    #[must_use]
    pub fn live_summary(&self) -> CaptureSummary {
        let mut scratch = Vec::with_capacity(MAX_RETAINED_INTERVALS);
        self.live_summary_with_scratch(&mut scratch)
    }

    /// Snapshot the full bounded pacing summary without stopping capture, reusing `scratch` and
    /// computing percentiles outside the WGC state mutex.
    #[must_use]
    pub fn live_summary_with_scratch(&self, scratch: &mut Vec<f64>) -> CaptureSummary {
        let elapsed_secs = self.started_at.elapsed().as_secs_f64();
        scratch.clear();
        if scratch.capacity() < MAX_RETAINED_INTERVALS {
            scratch.reserve(MAX_RETAINED_INTERVALS);
        }
        let counters = {
            let guard = match self.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.stats.snapshot_into(scratch)
        };
        counters.summarize(elapsed_secs, scratch)
    }

    /// Stop capture cleanly, close WinRT handles, and return the aggregated summary.
    pub fn stop(mut self) -> CaptureSummary {
        self.close_handles();
        self.live_summary()
    }

    fn close_handles(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        if let Some(tok) = self.item_closed_token.take() {
            let _ = self.item.RemoveClosed(tok);
        }
        let _ = self.frame_pool.RemoveFrameArrived(self.frame_arrived_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

impl<T: GpuFrameTap> Drop for CaptureSessionGuard<T> {
    fn drop(&mut self) {
        self.close_handles();
    }
}

/// Pixel format requested from Windows.Graphics.Capture (`Direct3D11CaptureFramePool`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CapturePixelFormat {
    /// Standard 8-bit SDR `B8G8R8A8_UNORM`.
    #[default]
    Bgra8,
    /// Linear scRGB 16-bit floating-point HDR (`R16G16B16A16_FLOAT`) for 10-bit `P010` pipelines.
    Rgba16Float,
}

impl CapturePixelFormat {
    const fn to_directx(self) -> DirectXPixelFormat {
        match self {
            Self::Bgra8 => DirectXPixelFormat::B8G8R8A8UIntNormalized,
            Self::Rgba16Float => DirectXPixelFormat::R16G16B16A16Float,
        }
    }
}

/// Compute the Win11 24H2+ `IGraphicsCaptureSession5::SetMinUpdateInterval` hint (in 100 ns HNS)
/// for `target_fps`, returning `None` when DWM's native ~60 Hz pacing should be left untouched.
///
/// - `<= 30 FPS`: 25 ms (`250_000` HNS) so DWM skips excess 60/75/144/240 Hz compositions before
///   copying into WGC pool textures (aliasing-safe: 60 -> 30, 75 -> 37.5, 144 -> 36 Hz).
/// - `31..=60 FPS`: `None` (native Win11 DWM ~60 Hz pacing).
/// - `> 60 FPS`: 45% of the target frame interval, clamped to `[2.0 ms, 10.0 ms]`.
///   Because `0.45 * T < T / 2`, any monitor with refresh rate `R >= target_fps` (period `P <= T`)
///   satisfies `ceil(M / P) * P < M + P < 0.90 * T < T`, guaranteeing DWM never aliases below
///   `target_fps` while suppressing sub-frame (1 ms) hardware-cursor / duplicate-timestamp wakes
///   that flood WGC on Windows 11 24H2/26H2.
#[must_use]
pub(crate) fn desired_min_update_interval_hns(target_fps: u32) -> Option<i64> {
    if target_fps <= 30 {
        Some(250_000)
    } else if target_fps <= 60 {
        None
    } else {
        let target_interval_hns = HNS_PER_SECOND / i64::from(target_fps);
        Some(((target_interval_hns * 45) / 100).clamp(20_000, 100_000))
    }
}

/// Ensures `Direct3D11CaptureFrame::Close()` always executes on every loop exit path so WGC
/// returns frame-pool buffers promptly after extracted D3D11 textures drop.
struct CaptureFrameCloseGuard(Direct3D11CaptureFrame);

impl Drop for CaptureFrameCloseGuard {
    fn drop(&mut self) {
        let _ = self.0.Close();
    }
}

/// Entry point for creating zero-copy Windows.Graphics.Capture sessions.
pub struct WgcCapturer;

impl WgcCapturer {
    /// Start a free-threaded WGC capture session targeting `resolved_target` on `d3d11`
    /// with mouse cursor capture enabled by default.
    pub fn start<T: GpuFrameTap>(
        d3d11: &D3d11Context,
        resolved_target: &ResolvedTarget,
        target_fps: u32,
        expected_duration_secs: u64,
        tap: T,
    ) -> Result<CaptureSessionGuard<T>, CaptureError> {
        Self::start_with_options(
            d3d11,
            resolved_target,
            target_fps,
            expected_duration_secs,
            true,
            CapturePixelFormat::Bgra8,
            tap,
        )
    }

    /// Start a free-threaded WGC capture session with explicit cursor toggle and SDR/HDR format.
    pub fn start_with_options<T: GpuFrameTap>(
        d3d11: &D3d11Context,
        resolved_target: &ResolvedTarget,
        target_fps: u32,
        expected_duration_secs: u64,
        capture_cursor: bool,
        pixel_format: CapturePixelFormat,
        tap: T,
    ) -> Result<CaptureSessionGuard<T>, CaptureError> {
        let supported =
            GraphicsCaptureSession::IsSupported().map_err(|source| CaptureError::Win32 {
                context: "GraphicsCaptureSession::IsSupported",
                source,
            })?;
        if !supported {
            return Err(CaptureError::WgcUnsupported);
        }

        let item = create_capture_item(resolved_target)?;
        let target_hwnd = match *resolved_target {
            ResolvedTarget::Window { hwnd, .. } => Some(hwnd.0 as isize),
            ResolvedTarget::Monitor { .. } => None,
        };
        let target_closed = Arc::new(AtomicBool::new(false));
        let target_closed_for_cb = Arc::clone(&target_closed);
        let closed_handler = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
            move |_sender: Ref<GraphicsCaptureItem>, _args: Ref<IInspectable>| {
                target_closed_for_cb.store(true, Ordering::Release);
                Ok(())
            },
        );
        let item_closed_token = match item.Closed(&closed_handler) {
            Ok(tok) => Some(tok),
            Err(err) => {
                warn!(
                    error = %err,
                    "GraphicsCaptureItem::Closed subscription unavailable; relying on Win32 HWND liveness check"
                );
                None
            }
        };
        let initial_size = item.Size().map_err(|source| CaptureError::Win32 {
            context: "GraphicsCaptureItem::Size",
            source,
        })?;

        let dx_format = pixel_format.to_directx();
        let pool_buffers: i32 = if target_fps > 60 { 4 } else { 2 };
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            d3d11.winrt_device(),
            dx_format,
            pool_buffers,
            initial_size,
        )
        .map_err(|source| CaptureError::Win32 {
            context: "Direct3D11CaptureFramePool::CreateFreeThreaded",
            source,
        })?;

        let session =
            frame_pool
                .CreateCaptureSession(&item)
                .map_err(|source| CaptureError::Win32 {
                    context: "Direct3D11CaptureFramePool::CreateCaptureSession",
                    source,
                })?;

        // Best-effort hide the yellow Windows capture border (IGraphicsCaptureSession3:
        // Windows 11 22000+ / Windows Server 2022 20348+ only; Win10 22H2 19045.x renders a border).
        if let Err(err) = session.SetIsBorderRequired(false) {
            debug!(error = %err, "SetIsBorderRequired(false) unavailable; continuing");
        }
        // Best-effort control mouse pointer visibility in captured frames (Win10 2004+ / Win11).
        if let Err(err) = session.SetIsCursorCaptureEnabled(capture_cursor) {
            debug!(
                error = %err,
                capture_cursor,
                "SetIsCursorCaptureEnabled unavailable; continuing"
            );
        }
        if let Some(duration) = desired_min_update_interval_hns(target_fps) {
            let min_update_interval = TimeSpan { duration };
            if let Err(err) = session.SetMinUpdateInterval(min_update_interval) {
                debug!(
                    error = %err,
                    target_fps,
                    duration_hns = duration,
                    "SetMinUpdateInterval unavailable (pre-Win11 24H2); continuing"
                );
            }
        }

        let expected_frames = (expected_duration_secs as usize).saturating_mul(target_fps as usize);
        let state = Arc::new(Mutex::new(SharedCaptureState {
            pacer: FramePacer::new(target_fps),
            stats: CaptureStats::with_capacity(expected_frames.min(100_000)),
            tap,
            last_size: initial_size,
            qpc_offset_hns: None,
            next_frame_index: 0,
        }));

        let winrt_device_for_cb: AgileReference<IDirect3DDevice> =
            AgileReference::new(d3d11.winrt_device()).map_err(|source| CaptureError::Win32 {
                context: "AgileReference::new(IDirect3DDevice)",
                source,
            })?;
        let state_for_cb = Arc::clone(&state);

        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(
            move |sender: Ref<Direct3D11CaptureFramePool>, _args: Ref<IInspectable>| {
                let Some(pool) = sender.as_ref() else {
                    return Ok(());
                };
                // Drain every coalesced frame waiting in the WGC pool (bounded to 8) so high-refresh
                // 165–360 Hz displays never back up the frame pool and stall DWM capture.
                for _ in 0..8 {
                    let frame = match pool.TryGetNextFrame() {
                        Ok(f) => CaptureFrameCloseGuard(f),
                        Err(_) => break,
                    };

                    let content_size = match frame.0.ContentSize() {
                        Ok(sz) => sz,
                        Err(_) => {
                            if let Ok(mut guard) = state_for_cb.lock() {
                                guard.stats.record_dropped();
                            }
                            continue;
                        }
                    };

                    let sys_rel_hns = frame
                        .0
                        .SystemRelativeTime()
                        .map(|t| t.duration)
                        .unwrap_or_default();

                    let Ok(mut guard) = state_for_cb.lock() else {
                        return Ok(());
                    };

                    // Align WinRT `SystemRelativeTime` onto the shared QPC 100ns monotonic baseline once.
                    let qpc_hns = match guard.qpc_offset_hns {
                        Some(offset) => QpcTimestamp::from_hns(sys_rel_hns.saturating_add(offset)),
                        None => {
                            let now_qpc = query_qpc_timestamp()
                                .map(|q| q.as_hns())
                                .unwrap_or(sys_rel_hns);
                            let offset = now_qpc.saturating_sub(sys_rel_hns);
                            guard.qpc_offset_hns = Some(offset);
                            QpcTimestamp::from_hns(now_qpc)
                        }
                    };

                    // Resize frame pool if the captured window/display dimensions changed.
                    let needs_recreate = content_size.Width != guard.last_size.Width
                        || content_size.Height != guard.last_size.Height;
                    if needs_recreate && content_size.Width > 0 && content_size.Height > 0 {
                        match winrt_device_for_cb.resolve() {
                            Ok(dev) => {
                                if let Err(err) =
                                    pool.Recreate(&dev, dx_format, pool_buffers, content_size)
                                {
                                    warn!(error = %err, "WGC frame pool Recreate failed");
                                    guard.stats.record_dropped();
                                } else {
                                    guard.last_size = content_size;
                                    guard.stats.record_recreate();
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "AgileReference::resolve failed during Recreate");
                                guard.stats.record_dropped();
                            }
                        }
                    }

                    match guard.pacer.evaluate(qpc_hns) {
                        PaceDecision::Accept => {
                            let surface = match frame.0.Surface() {
                                Ok(s) => s,
                                Err(_) => {
                                    guard.stats.record_dropped();
                                    continue;
                                }
                            };
                            let access: IDirect3DDxgiInterfaceAccess = match surface.cast() {
                                Ok(a) => a,
                                Err(_) => {
                                    guard.stats.record_dropped();
                                    continue;
                                }
                            };
                            // SAFETY: WGC surface backs an `ID3D11Texture2D` on our D3D11 device;
                            // `GetInterface` increments COM refcount and returns an owned texture handle.
                            let texture = match unsafe { access.GetInterface::<ID3D11Texture2D>() }
                            {
                                Ok(tex) => tex,
                                Err(_) => {
                                    guard.stats.record_dropped();
                                    continue;
                                }
                            };

                            let meta = FrameMeta {
                                qpc_hns,
                                width: content_size.Width.max(0) as u32,
                                height: content_size.Height.max(0) as u32,
                                frame_index: guard.next_frame_index,
                            };
                            guard.next_frame_index += 1;
                            guard.stats.record_accepted(qpc_hns);
                            guard.tap.on_frame(&texture, &meta);
                            // `texture`, `access`, and `surface` drop at the end of this arm;
                            // `guard` then releases the state lock before `CaptureFrameCloseGuard`
                            // calls `Direct3D11CaptureFrame::Close()` to return the pool slot.
                        }
                        PaceDecision::SkipExcess => {
                            guard.stats.record_paced_skip();
                        }
                        PaceDecision::NonMonotonic => {
                            guard.stats.record_non_monotonic();
                        }
                    }
                }

                Ok(())
            },
        );

        let frame_arrived_token =
            frame_pool
                .FrameArrived(&handler)
                .map_err(|source| CaptureError::Win32 {
                    context: "Direct3D11CaptureFramePool::FrameArrived",
                    source,
                })?;

        let started_at = Instant::now();
        session
            .StartCapture()
            .map_err(|source| CaptureError::Win32 {
                context: "GraphicsCaptureSession::StartCapture",
                source,
            })?;

        Ok(CaptureSessionGuard {
            frame_pool,
            session,
            item,
            frame_arrived_token,
            item_closed_token,
            target_closed,
            target_hwnd,
            started_at,
            initial_size,
            state,
            closed: false,
        })
    }
}

fn create_capture_item(target: &ResolvedTarget) -> Result<GraphicsCaptureItem, CaptureError> {
    let interop = windows_core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|source| CaptureError::Win32 {
            context: "factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>",
            source,
        })?;

    match *target {
        ResolvedTarget::Monitor { hmonitor, .. } => {
            // SAFETY: `hmonitor` was resolved by Win32 monitor enumeration and is valid.
            unsafe { interop.CreateForMonitor(hmonitor) }.map_err(|source| CaptureError::Win32 {
                context: "IGraphicsCaptureItemInterop::CreateForMonitor",
                source,
            })
        }
        ResolvedTarget::Window { hwnd, .. } => {
            // SAFETY: `hwnd` was resolved by Win32 `EnumWindows` and is visible.
            unsafe { interop.CreateForWindow(hwnd) }.map_err(|source| CaptureError::Win32 {
                context: "IGraphicsCaptureItemInterop::CreateForWindow",
                source,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_update_interval_prevents_aliasing_and_sub_2ms_cursor_flood() {
        // <= 30 FPS hints 25 ms; 31..=60 FPS leaves native Win11 DWM ~60 Hz pacing untouched.
        assert_eq!(desired_min_update_interval_hns(15), Some(250_000));
        assert_eq!(desired_min_update_interval_hns(30), Some(250_000));
        assert_eq!(desired_min_update_interval_hns(48), None);
        assert_eq!(desired_min_update_interval_hns(60), None);

        // High-refresh targets (> 60 FPS) must suppress sub-2 ms cursor/duplicate wakes while
        // never aliasing any monitor with refresh >= target_fps below target_fps.
        for target_fps in [90_u32, 120, 144, 160, 240] {
            let interval_hns = desired_min_update_interval_hns(target_fps)
                .expect(">60 FPS targets require explicit MinUpdateInterval");
            assert!(
                (20_000..=100_000).contains(&interval_hns),
                "target_fps={target_fps} produced out-of-range interval {interval_hns} HNS"
            );

            for monitor_hz in [90_u32, 120, 144, 165, 180, 240, 360, 480] {
                if monitor_hz < target_fps {
                    continue;
                }
                let monitor_period_hns = HNS_PER_SECOND / i64::from(monitor_hz);
                // Smallest integer multiple of monitor_period >= interval_hns.
                let stride = ((interval_hns + monitor_period_hns - 1) / monitor_period_hns).max(1);
                let delivered_hz = f64::from(monitor_hz) / (stride as f64);
                assert!(
                    delivered_hz >= f64::from(target_fps),
                    "target_fps={target_fps} on {monitor_hz} Hz aliased to {delivered_hz:.2} Hz (interval={interval_hns} HNS)"
                );

                // Verify FramePacer still locks onto target_fps from the DWM-gated cadence.
                let mut pacer = FramePacer::new(target_fps);
                let step_hns = monitor_period_hns * stride;
                let total_ticks = ((HNS_PER_SECOND * 5) / step_hns).max(1);
                let mut accepted = 0_u32;
                for i in 0..total_ticks {
                    if pacer.evaluate(QpcTimestamp::from_hns(i * step_hns)) == PaceDecision::Accept
                    {
                        accepted += 1;
                    }
                }
                let paced_fps = f64::from(accepted) / 5.0;
                assert!(
                    paced_fps >= f64::from(target_fps) * 0.94,
                    "FramePacer dropped too low for target={target_fps} on {monitor_hz} Hz (delivered={delivered_hz:.1} Hz, paced={paced_fps:.1} FPS)"
                );
            }
        }
    }
}
