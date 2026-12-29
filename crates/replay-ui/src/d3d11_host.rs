//! Native Windows Direct3D 11 + `winit` + `egui-winit` renderer host for the standalone
//! Settings & Library desktop app window (`--app-window`).
//!
//! Replaces `eframe` / OpenGL (`nvoglv64.dll` ~46 MB PrivWS + `glow`/`glutin`/`image`) with a
//! lean pure-D3D11 2D pipeline (zero depth/stencil/MSAA buffers, zero OpenGL driver load,
//! zero idle CPU spin when static or minimized).

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use egui::epaint::{ClippedPrimitive, ImageData, ImageDelta, Primitive, Vertex};
use egui::{
    Context, TextureFilter, TextureId, TextureOptions, TextureWrapMode, ViewportCommand, ViewportId,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use replay_core::SharedGpuTextureFrame;
use thiserror::Error;
use windows::Win32::Foundation::{HANDLE, HWND, RECT, S_OK};
use windows::Win32::Graphics::Direct3D::D3D_SRV_DIMENSION_TEXTURE2D;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_INDEX_BUFFER, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BIND_VERTEX_BUFFER, D3D11_BLEND_DESC, D3D11_BLEND_INV_DEST_ALPHA,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BOX, D3D11_BUFFER_DESC,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_INPUT_ELEMENT_DESC,
    D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEX2D_SRV, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE_ADDRESS_MIRROR,
    D3D11_TEXTURE_ADDRESS_WRAP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_VIEWPORT, D3D11CreateDevice, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R32_UINT,
    DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_MWA_NO_ALT_ENTER,
    DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_DISCARD,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGIKeyedMutex, IDXGISwapChain1,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SetWindowPos,
};
use windows_core::{BOOL, HRESULT, Interface, PCSTR};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::window::{Icon, ResizeDirection, Window, WindowAttributes, WindowId};

/// Errors produced by the native D3D11 `egui` window host.
#[derive(Debug, Error)]
pub enum UiHostError {
    #[error("failed to initialize window event loop: {0}")]
    EventLoop(String),
    #[error("failed to create D3D11 UI window: {0}")]
    Window(String),
    #[error("D3D11 renderer error in {context}: {detail}")]
    D3d11 {
        context: &'static str,
        detail: String,
    },
}

/// Reserved egui [`TextureId`] rendered directly from the active zero-copy DXGI shared GPU
/// video frame in [`D3d11EguiRenderer`] (opaque RGB sampling with `IDXGIKeyedMutex`).
pub const SHARED_VIDEO_TEXTURE_ID: TextureId = TextureId::User(0x5753_5056);

/// Application trait hosted inside the native D3D11 `egui` window.
pub trait D3d11EguiApp {
    fn clear_color(&self) -> [f32; 4] {
        [9.0 / 255.0, 9.0 / 255.0, 11.0 / 255.0, 1.0]
    }
    fn update(&mut self, ctx: &Context);
    /// Optional zero-copy DXGI shared GPU video frame bound to [`SHARED_VIDEO_TEXTURE_ID`].
    fn shared_video_frame(&self) -> Option<SharedGpuTextureFrame> {
        None
    }
    /// Called if the UI D3D11 device cannot open the shared GPU handle (e.g. WARP/multi-GPU)
    /// so the app falls back seamlessly to CPU preview frames.
    fn on_shared_video_failed(&mut self) {}
    fn should_exit(&self) -> bool {
        false
    }
    fn on_exit(&mut self) {}
}

/// Window creation options for [`run_d3d11_window`].
pub struct WindowConfig {
    pub title: String,
    pub width: f64,
    pub height: f64,
    pub min_width: f64,
    pub min_height: f64,
    pub icon_rgba: Vec<u8>,
    pub icon_width: u32,
    pub icon_height: u32,
}

#[derive(Debug)]
enum UserEvent {
    RequestRepaint(Duration),
}

/// Launch a native Direct3D 11 `egui` desktop window (zero OpenGL).
pub fn run_d3d11_window<F, A>(config: WindowConfig, init_app: F) -> Result<(), UiHostError>
where
    F: FnOnce(&Context, Arc<dyn Fn() + Send + Sync>) -> A,
    A: D3d11EguiApp,
{
    let event_loop = EventLoop::<UserEvent>::with_user_event()
        .build()
        .map_err(|e| UiHostError::EventLoop(e.to_string()))?;
    let proxy = event_loop.create_proxy();

    let in_frame = Arc::new(AtomicBool::new(false));
    let in_frame_cb = Arc::clone(&in_frame);
    let egui_ctx = Context::default();
    let repaint_proxy = proxy.clone();
    egui_ctx.set_request_repaint_callback(move |info| {
        // Calls inside `egui_ctx.run(...)` are already honored with exact delay via
        // `full_output.viewport_output[ROOT].repaint_delay` — posting an immediate user event
        // here would defeat `request_repaint_after(...)` and spin at full VSync FPS!
        if !in_frame_cb.load(Ordering::Acquire) {
            let _ = repaint_proxy.send_event(UserEvent::RequestRepaint(info.delay));
        }
    });

    let wake_proxy = proxy.clone();
    let wake_ctx = egui_ctx.clone();
    let wake_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        wake_ctx.request_repaint();
        let _ = wake_proxy.send_event(UserEvent::RequestRepaint(Duration::ZERO));
    });

    let app = init_app(&egui_ctx, wake_fn);

    let mut host = D3d11WindowHost {
        config,
        egui_ctx,
        proxy,
        in_frame,
        app,
        window: None,
        egui_state: None,
        renderer: None,
        next_repaint_at: Some(Instant::now()),
        exited: false,
        startup_err: None,
        is_maximized: false,
        restore_rect: None,
    };

    event_loop
        .run_app(&mut host)
        .map_err(|e| UiHostError::EventLoop(e.to_string()))?;

    if !host.exited {
        host.app.on_exit();
    }
    if let Some(err) = host.startup_err {
        return Err(err);
    }
    Ok(())
}

struct D3d11WindowHost<A: D3d11EguiApp> {
    config: WindowConfig,
    egui_ctx: Context,
    proxy: EventLoopProxy<UserEvent>,
    in_frame: Arc<AtomicBool>,
    app: A,
    window: Option<Arc<Window>>,
    egui_state: Option<egui_winit::State>,
    renderer: Option<D3d11EguiRenderer>,
    next_repaint_at: Option<Instant>,
    exited: bool,
    startup_err: Option<UiHostError>,
    is_maximized: bool,
    restore_rect: Option<RECT>,
}

impl<A: D3d11EguiApp> D3d11WindowHost<A> {
    fn schedule_repaint(&mut self, delay: Duration) {
        let target = if delay.is_zero() {
            Instant::now()
        } else if delay > Duration::from_secs(3600) {
            return;
        } else {
            Instant::now() + delay
        };
        self.next_repaint_at = Some(match self.next_repaint_at {
            Some(prev) => prev.min(target),
            None => target,
        });
    }

    fn finish_and_exit(&mut self, event_loop: &ActiveEventLoop) {
        if !self.exited {
            self.exited = true;
            self.app.on_exit();
        }
        event_loop.exit();
    }

    fn render_frame(&mut self, event_loop: &ActiveEventLoop) {
        if self.app.should_exit() {
            self.finish_and_exit(event_loop);
            return;
        }
        let Some(window) = self.window.clone() else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 || window.is_minimized().unwrap_or(false) {
            // Minimized: stay idle without touching D3D11.
            self.next_repaint_at = None;
            return;
        }

        self.next_repaint_at = None;
        let mut raw_input = {
            let Some(egui_state) = self.egui_state.as_mut() else {
                return;
            };
            egui_state.take_egui_input(&window)
        };
        if let Some(vp_info) = raw_input.viewports.get_mut(&ViewportId::ROOT) {
            vp_info.maximized = Some(self.is_maximized);
        }
        // In immediate-mode egui, pointer release (`.clicked()`) and key presses mutate app state
        // *after* widgets drawn earlier in the same frame already rendered. Schedule 1 immediate
        // settle frame so every toggle/button updates cleanly even on 0 Hz idle tabs (paused Clip
        // Player, Settings), while staying true 0% CPU once settled.
        let needs_post_input_settle = raw_input.events.iter().any(|ev| {
            matches!(
                ev,
                egui::Event::PointerButton { pressed: false, .. }
                    | egui::Event::Key { pressed: true, .. }
            )
        });
        self.in_frame.store(true, Ordering::Release);
        let full_output = self.egui_ctx.run(raw_input, |ctx| {
            self.app.update(ctx);
        });
        self.in_frame.store(false, Ordering::Release);

        if let Some(egui_state) = self.egui_state.as_mut() {
            egui_state.handle_platform_output(&window, full_output.platform_output);
        }

        // Handle root viewport commands (frameless drag, resize, maximize/restore, minimize, close).
        let mut close_requested = false;
        let mut next_delay = None;
        if let Some(vp) = full_output.viewport_output.get(&ViewportId::ROOT) {
            for cmd in &vp.commands {
                match cmd {
                    ViewportCommand::Close => close_requested = true,
                    ViewportCommand::Focus => window.focus_window(),
                    ViewportCommand::Minimized(m) => window.set_minimized(*m),
                    ViewportCommand::Maximized(want_max) => {
                        self.apply_maximized(&window, *want_max);
                    }
                    ViewportCommand::StartDrag => {
                        if self.is_maximized {
                            self.apply_maximized(&window, false);
                        }
                        let _ = window.drag_window();
                    }
                    ViewportCommand::BeginResize(dir) => {
                        if !self.is_maximized {
                            let _ = window.drag_resize_window(to_winit_resize_dir(*dir));
                        }
                    }
                    ViewportCommand::Title(t) => window.set_title(t),
                    _ => {}
                }
            }
            if vp.repaint_delay < Duration::from_secs(3600) {
                next_delay = Some(vp.repaint_delay);
            }
        }
        if let Some(delay) = next_delay {
            self.schedule_repaint(delay);
        }
        if needs_post_input_settle {
            self.schedule_repaint(Duration::ZERO);
        }
        if close_requested {
            self.finish_and_exit(event_loop);
            return;
        }

        let primitives = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        let clear_color = self.app.clear_color();
        let shared_video = self.app.shared_video_frame();
        let mut shared_video_status = SharedVideoRenderStatus::Ok;
        let render_res = match self.renderer.as_mut() {
            Some(renderer) => renderer.render(
                size,
                full_output.pixels_per_point,
                clear_color,
                &full_output.textures_delta,
                &primitives,
                shared_video,
                &mut shared_video_status,
            ),
            None => return,
        };
        match shared_video_status {
            SharedVideoRenderStatus::Ok => {}
            SharedVideoRenderStatus::RetrySoon => {
                self.schedule_repaint(Duration::from_millis(8));
            }
            SharedVideoRenderStatus::Failed => {
                self.app.on_shared_video_failed();
                self.schedule_repaint(Duration::ZERO);
            }
        }
        if let Err(err) = render_res {
            // If D3D11 device was removed/reset (e.g. driver update), recreate renderer cleanly.
            if let Ok(hwnd) = extract_hwnd(&window)
                && let Ok(rebuilt) = D3d11EguiRenderer::new(hwnd, size)
            {
                self.renderer = Some(rebuilt);
                let _ = self
                    .proxy
                    .send_event(UserEvent::RequestRepaint(Duration::ZERO));
            } else {
                self.startup_err = Some(err);
                self.finish_and_exit(event_loop);
            }
        }
    }
}

impl<A: D3d11EguiApp> ApplicationHandler<UserEvent> for D3d11WindowHost<A> {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let mut attrs = WindowAttributes::default()
            .with_title(self.config.title.clone())
            .with_inner_size(LogicalSize::new(self.config.width, self.config.height))
            .with_min_inner_size(LogicalSize::new(
                self.config.min_width,
                self.config.min_height,
            ))
            .with_resizable(true)
            .with_decorations(false);
        if let Ok(icon) = Icon::from_rgba(
            self.config.icon_rgba.clone(),
            self.config.icon_width,
            self.config.icon_height,
        ) {
            attrs = attrs.with_window_icon(Some(icon));
        }

        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                self.startup_err = Some(UiHostError::Window(err.to_string()));
                self.finish_and_exit(event_loop);
                return;
            }
        };

        let hwnd = match extract_hwnd(&window) {
            Ok(h) => h,
            Err(err) => {
                self.startup_err = Some(err);
                self.finish_and_exit(event_loop);
                return;
            }
        };

        window.set_title(&self.config.title);
        configure_frameless_dwm_chrome(hwnd, false);
        clamp_and_center_to_work_area(hwnd, &window);

        let renderer = match D3d11EguiRenderer::new(hwnd, window.inner_size()) {
            Ok(r) => r,
            Err(err) => {
                self.startup_err = Some(err);
                self.finish_and_exit(event_loop);
                return;
            }
        };

        let egui_state = egui_winit::State::new(
            self.egui_ctx.clone(),
            ViewportId::ROOT,
            event_loop,
            Some(window.scale_factor() as f32),
            Some(winit::window::Theme::Dark),
            Some(8192),
        );

        window.request_redraw();
        self.window = Some(window);
        self.egui_state = Some(egui_state);
        self.renderer = Some(renderer);
        self.next_repaint_at = Some(Instant::now());
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        if self.app.should_exit() {
            self.finish_and_exit(event_loop);
            return;
        }
        match event {
            UserEvent::RequestRepaint(delay) => {
                self.schedule_repaint(delay);
                if delay.is_zero()
                    && let Some(ref window) = self.window
                {
                    window.request_redraw();
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match &event {
            WindowEvent::CloseRequested => {
                self.finish_and_exit(event_loop);
                return;
            }
            WindowEvent::Resized(new_size) => {
                if new_size.width > 0
                    && new_size.height > 0
                    && let Some(ref mut renderer) = self.renderer
                {
                    let _ = renderer.resize(*new_size);
                }
            }
            WindowEvent::RedrawRequested => {
                self.render_frame(event_loop);
                return;
            }
            _ => {}
        }

        let should_repaint = if let (Some(window), Some(egui_state)) =
            (self.window.as_ref(), self.egui_state.as_mut())
        {
            let resp = egui_state.on_window_event(window, &event);
            if resp.repaint {
                window.request_redraw();
            }
            resp.repaint
        } else {
            false
        };
        if should_repaint {
            self.schedule_repaint(Duration::ZERO);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.exited {
            return;
        }
        if self.app.should_exit() {
            self.finish_and_exit(event_loop);
            return;
        }
        match self.next_repaint_at {
            Some(when) if when <= Instant::now() => {
                self.next_repaint_at = None;
                if let Some(ref window) = self.window {
                    window.request_redraw();
                }
                event_loop.set_control_flow(ControlFlow::Wait);
            }
            Some(when) => {
                event_loop.set_control_flow(ControlFlow::WaitUntil(when));
            }
            None => {
                event_loop.set_control_flow(ControlFlow::Wait);
            }
        }
    }
}

fn extract_hwnd(window: &Window) -> Result<HWND, UiHostError> {
    let handle = window
        .window_handle()
        .map_err(|e| UiHostError::Window(e.to_string()))?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Ok(HWND(win32.hwnd.get() as *mut c_void)),
        other => Err(UiHostError::Window(format!(
            "expected Win32 HWND, got {other:?}"
        ))),
    }
}

fn to_winit_resize_dir(dir: egui::ResizeDirection) -> ResizeDirection {
    match dir {
        egui::ResizeDirection::North => ResizeDirection::North,
        egui::ResizeDirection::South => ResizeDirection::South,
        egui::ResizeDirection::East => ResizeDirection::East,
        egui::ResizeDirection::West => ResizeDirection::West,
        egui::ResizeDirection::NorthEast => ResizeDirection::NorthEast,
        egui::ResizeDirection::NorthWest => ResizeDirection::NorthWest,
        egui::ResizeDirection::SouthEast => ResizeDirection::SouthEast,
        egui::ResizeDirection::SouthWest => ResizeDirection::SouthWest,
    }
}

impl<A: D3d11EguiApp> D3d11WindowHost<A> {
    fn apply_maximized(&mut self, window: &Window, want_max: bool) {
        if self.is_maximized == want_max {
            return;
        }
        let Ok(hwnd) = extract_hwnd(window) else {
            return;
        };
        if want_max {
            let mut cur = RECT::default();
            // SAFETY: Reads current physical window bounds before expanding to monitor work area.
            if unsafe { GetWindowRect(hwnd, &mut cur) }.is_ok() {
                self.restore_rect = Some(cur);
            }
            if let Some(work) = monitor_work_area(hwnd) {
                let w = (work.right - work.left).max(640);
                let h = (work.bottom - work.top).max(480);
                // SAFETY: Positions frameless window cleanly inside `rcWork` without covering taskbar.
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        work.left,
                        work.top,
                        w,
                        h,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                }
                self.is_maximized = true;
                configure_frameless_dwm_chrome(hwnd, true);
                window.request_redraw();
            }
        } else {
            if let Some(r) = self.restore_rect.take() {
                let w = (r.right - r.left).max(640);
                let h = (r.bottom - r.top).max(480);
                // SAFETY: Restores previous physical window position and dimensions.
                unsafe {
                    let _ = SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        w,
                        h,
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                }
            }
            self.is_maximized = false;
            configure_frameless_dwm_chrome(hwnd, false);
            window.request_redraw();
        }
    }
}

fn monitor_work_area(hwnd: HWND) -> Option<RECT> {
    // SAFETY: Standard Win32 monitor work-area query (`MONITORINFO.cbSize` initialized).
    unsafe {
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            Some(mi.rcWork)
        } else {
            None
        }
    }
}

fn clamp_and_center_to_work_area(hwnd: HWND, window: &Window) {
    let Some(work) = monitor_work_area(hwnd) else {
        return;
    };
    let work_w = (work.right - work.left).max(640);
    let work_h = (work.bottom - work.top).max(480);
    let cur = window.outer_size();
    let max_w = (work_w - 32).max(640) as u32;
    let max_h = (work_h - 32).max(480) as u32;
    let target_w = cur.width.min(max_w);
    let target_h = cur.height.min(max_h);
    if target_w != cur.width || target_h != cur.height {
        let _ = window.request_inner_size(PhysicalSize::new(target_w, target_h));
    }
    let x = work.left + (work_w - target_w as i32) / 2;
    let y = work.top + (work_h - target_h as i32) / 2;
    window.set_outer_position(PhysicalPosition::new(x, y));
}

fn configure_frameless_dwm_chrome(hwnd: HWND, maximized: bool) {
    let dark: BOOL = BOOL(1);
    let corner: DWM_WINDOW_CORNER_PREFERENCE = if maximized {
        DWMWCP_DONOTROUND
    } else {
        DWMWCP_ROUND
    };
    // Subtle obsidian-grid outer border (`COLORREF` = `0x00BBGGRR` for `#2E2E3E`).
    let border_col: u32 = 0x003E_2E2E;
    // SAFETY: Standard Windows 10/11 DWM attributes; unsupported builds safely ignore/return err.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of::<BOOL>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corner).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&raw const border_col).cast(),
            size_of::<u32>() as u32,
        );
    }
}

// ── Native Direct3D 11 egui 2D Renderer ──────────────────────────────────────────────────────

/// Exact gamma-space premultiplied-alpha HLSL shader matching `egui_glow` 0.32 pixel-for-pixel.
const EGUI_HLSL: &str = r#"
cbuffer ScreenUniform : register(b0) {
    float2 u_screen_size;
    float2 _pad;
};

struct VsIn {
    float2 pos   : POSITION;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

struct PsIn {
    float4 pos   : SV_POSITION;
    float2 uv    : TEXCOORD0;
    float4 color : COLOR0;
};

PsIn vs_main(VsIn inp) {
    PsIn o;
    o.pos = float4(
        2.0 * inp.pos.x / u_screen_size.x - 1.0,
        1.0 - 2.0 * inp.pos.y / u_screen_size.y,
        0.0,
        1.0
    );
    o.uv = inp.uv;
    o.color = inp.color;
    return o;
}

Texture2D tex0 : register(t0);
SamplerState samp0 : register(s0);

float4 ps_main(PsIn inp) : SV_TARGET {
    return inp.color * tex0.Sample(samp0, inp.uv);
}

float4 ps_video(PsIn inp) : SV_TARGET {
    float3 rgb = tex0.Sample(samp0, inp.uv).rgb;
    return float4(rgb * inp.color.rgb, inp.color.a);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct ScreenConstant {
    screen_size: [f32; 2],
    _pad: [f32; 2],
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct SamplerKey {
    magnification: TextureFilter,
    minification: TextureFilter,
    wrap_mode: TextureWrapMode,
}

impl From<TextureOptions> for SamplerKey {
    fn from(o: TextureOptions) -> Self {
        Self {
            magnification: o.magnification,
            minification: o.minification,
            wrap_mode: o.wrap_mode,
        }
    }
}

struct D3dTexture {
    texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
    sampler_key: SamplerKey,
    width: u32,
    height: u32,
}

struct DrawBatch {
    clip_rect: RECT,
    texture_id: TextureId,
    index_count: u32,
    start_index: u32,
    base_vertex: i32,
}

struct SharedVideoResource {
    _texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    srv: ID3D11ShaderResourceView,
}

const HR_WAIT_ABANDONED: HRESULT = HRESULT(0x0000_0080);
const HR_WAIT_TIMEOUT: HRESULT = HRESULT(0x0000_0102);
const SHARED_VIDEO_MAX_CONSECUTIVE_TIMEOUTS: u32 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SharedVideoRenderStatus {
    Ok,
    /// Transient `WAIT_TIMEOUT` while the producer briefly held the keyed mutex; schedule a
    /// prompt repaint so even a paused frame never stays blank.
    RetrySoon,
    /// Unrecoverable shared-video failure (`OpenSharedResource`, `ReleaseSync`, `WAIT_ABANDONED`,
    /// device error, or repeated timeouts); switch the active player session to CPU fallback.
    Failed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeyedMutexAcquire {
    Acquired,
    Timeout,
    Abandoned,
    Error(HRESULT),
}

fn classify_acquire_hr(hr: HRESULT) -> KeyedMutexAcquire {
    if hr == S_OK {
        KeyedMutexAcquire::Acquired
    } else if hr == HR_WAIT_TIMEOUT {
        KeyedMutexAcquire::Timeout
    } else if hr == HR_WAIT_ABANDONED {
        KeyedMutexAcquire::Abandoned
    } else {
        KeyedMutexAcquire::Error(hr)
    }
}

/// Strictly acquire a DXGI keyed mutex, classifying raw `HRESULT` so positive non-`S_OK` codes
/// (`WAIT_TIMEOUT`, `WAIT_ABANDONED`) are never mistaken for successful acquisition.
fn acquire_keyed_mutex(mutex: &IDXGIKeyedMutex, key: u64, timeout_ms: u32) -> KeyedMutexAcquire {
    // SAFETY: Standard COM vtable invocation on a live `IDXGIKeyedMutex`.
    let hr = unsafe {
        (windows_core::Interface::vtable(mutex).AcquireSync)(
            windows_core::Interface::as_raw(mutex),
            key,
            timeout_ms,
        )
    };
    classify_acquire_hr(hr)
}

/// Strictly release a DXGI keyed mutex, verifying raw `HRESULT == S_OK`.
fn release_keyed_mutex(mutex: &IDXGIKeyedMutex, key: u64) -> Result<(), HRESULT> {
    // SAFETY: Standard COM vtable invocation on a live `IDXGIKeyedMutex`.
    let hr = unsafe {
        (windows_core::Interface::vtable(mutex).ReleaseSync)(
            windows_core::Interface::as_raw(mutex),
            key,
        )
    };
    if hr == S_OK { Ok(()) } else { Err(hr) }
}

/// Execute a shared-video keyed-mutex acquire -> draw -> release cycle, updating consecutive
/// timeout state and returning the resulting render status.
///
/// Any `ReleaseSync(0)` failure, `WAIT_ABANDONED`, error HRESULT, or sustained `WAIT_TIMEOUT`
/// escalates to [`SharedVideoRenderStatus::Failed`] so the host evicts the shared texture cache
/// and falls back cleanly to CPU RGBA frames.
fn run_shared_video_sync<FAcq, FDraw, FRel>(
    consecutive_timeouts: &mut u32,
    acquire: FAcq,
    draw: FDraw,
    release: FRel,
) -> SharedVideoRenderStatus
where
    FAcq: FnOnce() -> KeyedMutexAcquire,
    FDraw: FnOnce(),
    FRel: FnOnce() -> Result<(), HRESULT>,
{
    match acquire() {
        KeyedMutexAcquire::Acquired => {
            draw();
            match release() {
                Ok(()) => {
                    *consecutive_timeouts = 0;
                    SharedVideoRenderStatus::Ok
                }
                Err(_) => {
                    *consecutive_timeouts = 0;
                    SharedVideoRenderStatus::Failed
                }
            }
        }
        KeyedMutexAcquire::Timeout => {
            *consecutive_timeouts = consecutive_timeouts.saturating_add(1);
            if *consecutive_timeouts >= SHARED_VIDEO_MAX_CONSECUTIVE_TIMEOUTS {
                *consecutive_timeouts = 0;
                SharedVideoRenderStatus::Failed
            } else {
                SharedVideoRenderStatus::RetrySoon
            }
        }
        KeyedMutexAcquire::Abandoned | KeyedMutexAcquire::Error(_) => {
            *consecutive_timeouts = 0;
            SharedVideoRenderStatus::Failed
        }
    }
}

struct D3d11EguiRenderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    rtv: Option<ID3D11RenderTargetView>,
    size: PhysicalSize<u32>,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    ps_video: ID3D11PixelShader,
    input_layout: ID3D11InputLayout,
    blend_state: ID3D11BlendState,
    rasterizer_state: ID3D11RasterizerState,
    constant_buffer: ID3D11Buffer,
    vertex_buffer: Option<(ID3D11Buffer, usize)>,
    index_buffer: Option<(ID3D11Buffer, usize)>,
    textures: HashMap<TextureId, D3dTexture>,
    shared_video_session_id: Option<u64>,
    shared_video_cache: HashMap<u64, SharedVideoResource>,
    shared_video_consecutive_timeouts: u32,
    samplers: HashMap<SamplerKey, ID3D11SamplerState>,
    default_sampler: ID3D11SamplerState,
    cpu_vertices: Vec<Vertex>,
    cpu_indices: Vec<u32>,
    cpu_batches: Vec<DrawBatch>,
}

impl D3d11EguiRenderer {
    fn new(hwnd: HWND, initial_size: PhysicalSize<u32>) -> Result<Self, UiHostError> {
        let (device, context) = create_d3d11_ui_device()?;

        let dxgi_device: IDXGIDevice = device.cast().map_err(|e| d3d_err("cast IDXGIDevice", e))?;
        let adapter = unsafe { dxgi_device.GetAdapter() }
            .map_err(|e| d3d_err("IDXGIDevice::GetAdapter", e))?;
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }
            .map_err(|e| d3d_err("IDXGIAdapter::GetParent::<IDXGIFactory2>", e))?;

        let width = initial_size.width.max(1);
        let height = initial_size.height.max(1);

        let swap_chain = create_swap_chain(&factory, &device, hwnd, width, height)?;
        unsafe {
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        }

        let rtv = create_backbuffer_rtv(&device, &swap_chain)?;

        let vs_blob = compile_hlsl(EGUI_HLSL, "vs_main", "vs_4_0")?;
        let ps_blob = compile_hlsl(EGUI_HLSL, "ps_main", "ps_4_0")?;
        let ps_video_blob = compile_hlsl(EGUI_HLSL, "ps_video", "ps_4_0")?;

        let vs_bytes = blob_bytes(&vs_blob);
        let ps_bytes = blob_bytes(&ps_blob);
        let ps_video_bytes = blob_bytes(&ps_video_blob);

        let mut vs_opt: Option<ID3D11VertexShader> = None;
        // SAFETY: Compiled valid DXBC vertex shader bytecode.
        unsafe { device.CreateVertexShader(vs_bytes, None, Some(&mut vs_opt)) }
            .map_err(|e| d3d_err("CreateVertexShader", e))?;
        let vs = vs_opt.ok_or_else(|| d3d_msg("CreateVertexShader", "null vertex shader"))?;

        let mut ps_opt: Option<ID3D11PixelShader> = None;
        // SAFETY: Compiled valid DXBC pixel shader bytecode.
        unsafe { device.CreatePixelShader(ps_bytes, None, Some(&mut ps_opt)) }
            .map_err(|e| d3d_err("CreatePixelShader", e))?;
        let ps = ps_opt.ok_or_else(|| d3d_msg("CreatePixelShader", "null pixel shader"))?;

        let mut ps_video_opt: Option<ID3D11PixelShader> = None;
        // SAFETY: Compiled valid DXBC opaque-video pixel shader bytecode.
        unsafe { device.CreatePixelShader(ps_video_bytes, None, Some(&mut ps_video_opt)) }
            .map_err(|e| d3d_err("CreatePixelShader(video)", e))?;
        let ps_video = ps_video_opt
            .ok_or_else(|| d3d_msg("CreatePixelShader(video)", "null video pixel shader"))?;

        let input_elems = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"POSITION".as_ptr().cast()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"TEXCOORD".as_ptr().cast()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                InputSlot: 0,
                AlignedByteOffset: 8,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(c"COLOR".as_ptr().cast()),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                InputSlot: 0,
                AlignedByteOffset: 16,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                InstanceDataStepRate: 0,
            },
        ];
        let mut layout_opt: Option<ID3D11InputLayout> = None;
        // SAFETY: Layout matches `egui::epaint::Vertex` (20 bytes) and `VsIn` in `EGUI_HLSL`.
        unsafe { device.CreateInputLayout(&input_elems, vs_bytes, Some(&mut layout_opt)) }
            .map_err(|e| d3d_err("CreateInputLayout", e))?;
        let input_layout =
            layout_opt.ok_or_else(|| d3d_msg("CreateInputLayout", "null input layout"))?;

        // Premultiplied alpha blend matching `egui_glow` (`ONE, INV_SRC_ALPHA, INV_DST_ALPHA, ONE`).
        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: BOOL(1),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_INV_DEST_ALPHA,
            DestBlendAlpha: D3D11_BLEND_ONE,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend_opt: Option<ID3D11BlendState> = None;
        unsafe { device.CreateBlendState(&blend_desc, Some(&mut blend_opt)) }
            .map_err(|e| d3d_err("CreateBlendState", e))?;
        let blend_state =
            blend_opt.ok_or_else(|| d3d_msg("CreateBlendState", "null blend state"))?;

        let rast_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            FrontCounterClockwise: BOOL(0),
            DepthBias: 0,
            DepthBiasClamp: 0.0,
            SlopeScaledDepthBias: 0.0,
            DepthClipEnable: BOOL(0),
            ScissorEnable: BOOL(1),
            MultisampleEnable: BOOL(0),
            AntialiasedLineEnable: BOOL(0),
        };
        let mut rast_opt: Option<ID3D11RasterizerState> = None;
        unsafe { device.CreateRasterizerState(&rast_desc, Some(&mut rast_opt)) }
            .map_err(|e| d3d_err("CreateRasterizerState", e))?;
        let rasterizer_state =
            rast_opt.ok_or_else(|| d3d_msg("CreateRasterizerState", "null rasterizer state"))?;

        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<ScreenConstant>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let mut cb_opt: Option<ID3D11Buffer> = None;
        unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut cb_opt)) }
            .map_err(|e| d3d_err("CreateBuffer(constant)", e))?;
        let constant_buffer =
            cb_opt.ok_or_else(|| d3d_msg("CreateBuffer(constant)", "null constant buffer"))?;

        let default_key = SamplerKey::from(TextureOptions::LINEAR);
        let default_sampler = create_sampler(&device, default_key)?;
        let mut samplers = HashMap::new();
        samplers.insert(default_key, default_sampler.clone());

        Ok(Self {
            device,
            context,
            swap_chain,
            rtv: Some(rtv),
            size: PhysicalSize::new(width, height),
            vs,
            ps,
            ps_video,
            input_layout,
            blend_state,
            rasterizer_state,
            constant_buffer,
            vertex_buffer: None,
            index_buffer: None,
            textures: HashMap::new(),
            shared_video_session_id: None,
            shared_video_cache: HashMap::new(),
            shared_video_consecutive_timeouts: 0,
            samplers,
            default_sampler,
            cpu_vertices: Vec::with_capacity(4096),
            cpu_indices: Vec::with_capacity(8192),
            cpu_batches: Vec::with_capacity(128),
        })
    }

    fn resize(&mut self, new_size: PhysicalSize<u32>) -> Result<(), UiHostError> {
        let w = new_size.width.max(1);
        let h = new_size.height.max(1);
        if self.size.width == w && self.size.height == h && self.rtv.is_some() {
            return Ok(());
        }
        // Release all references to backbuffer before `ResizeBuffers`.
        unsafe {
            self.context.OMSetRenderTargets(None, None);
        }
        self.rtv = None;

        unsafe {
            self.swap_chain
                .ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
        }
        .map_err(|e| d3d_err("IDXGISwapChain::ResizeBuffers", e))?;

        let rtv = create_backbuffer_rtv(&self.device, &self.swap_chain)?;
        self.rtv = Some(rtv);
        self.size = PhysicalSize::new(w, h);
        Ok(())
    }

    fn apply_textures_delta(&mut self, delta: &egui::TexturesDelta) -> Result<(), UiHostError> {
        for (id, img_delta) in &delta.set {
            self.upload_texture(*id, img_delta)?;
        }
        for id in &delta.free {
            self.textures.remove(id);
        }
        Ok(())
    }

    fn upload_texture(&mut self, id: TextureId, delta: &ImageDelta) -> Result<(), UiHostError> {
        upload_texture_into(
            &self.device,
            &self.context,
            &mut self.samplers,
            &mut self.textures,
            id,
            delta,
        )
    }

    fn ensure_dynamic_buffers(
        &mut self,
        vertex_count: usize,
        index_count: usize,
    ) -> Result<(), UiHostError> {
        let need_vb = self
            .vertex_buffer
            .as_ref()
            .is_none_or(|(_, cap)| *cap < vertex_count);
        if need_vb {
            let new_cap = vertex_count.next_power_of_two().max(4096);
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: (new_cap * size_of::<Vertex>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut buf_opt: Option<ID3D11Buffer> = None;
            unsafe { self.device.CreateBuffer(&desc, None, Some(&mut buf_opt)) }
                .map_err(|e| d3d_err("CreateBuffer(VB)", e))?;
            self.vertex_buffer = Some((
                buf_opt.ok_or_else(|| d3d_msg("CreateBuffer(VB)", "null VB"))?,
                new_cap,
            ));
        }

        let need_ib = self
            .index_buffer
            .as_ref()
            .is_none_or(|(_, cap)| *cap < index_count);
        if need_ib {
            let new_cap = index_count.next_power_of_two().max(8192);
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: (new_cap * size_of::<u32>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_INDEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut buf_opt: Option<ID3D11Buffer> = None;
            unsafe { self.device.CreateBuffer(&desc, None, Some(&mut buf_opt)) }
                .map_err(|e| d3d_err("CreateBuffer(IB)", e))?;
            self.index_buffer = Some((
                buf_opt.ok_or_else(|| d3d_msg("CreateBuffer(IB)", "null IB"))?,
                new_cap,
            ));
        }
        Ok(())
    }

    fn invalidate_shared_video_cache(&mut self) {
        self.shared_video_session_id = None;
        self.shared_video_cache.clear();
        self.shared_video_consecutive_timeouts = 0;
    }

    fn prepare_shared_video(
        &mut self,
        frame: Option<SharedGpuTextureFrame>,
    ) -> Result<Option<u64>, ()> {
        let Some(f) = frame else {
            self.invalidate_shared_video_cache();
            return Ok(None);
        };
        if f.shared_handle == 0 || f.resource_id == 0 {
            return Err(());
        }
        if self.shared_video_session_id != Some(f.session_id) {
            self.shared_video_cache.clear();
            self.shared_video_session_id = Some(f.session_id);
            self.shared_video_consecutive_timeouts = 0;
        }
        if !self.shared_video_cache.contains_key(&f.resource_id) {
            if self.shared_video_cache.len() >= 6 {
                self.shared_video_cache.clear();
            }
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            // SAFETY: `f.shared_handle` is a live DXGI shared resource handle from `player.rs`.
            unsafe {
                self.device
                    .OpenSharedResource(HANDLE(f.shared_handle as *mut c_void), &mut tex_opt)
            }
            .map_err(|_| ())?;
            let texture = tex_opt.ok_or(())?;
            let mutex: IDXGIKeyedMutex = texture.cast().map_err(|_| ())?;
            let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
            // Passing `None` for SRV desc inherits the exact texture format (`B8G8R8A8`/`B8G8R8X8`).
            unsafe {
                self.device
                    .CreateShaderResourceView(&texture, None, Some(&mut srv_opt))
            }
            .map_err(|_| ())?;
            let srv = srv_opt.ok_or(())?;
            self.shared_video_cache.insert(
                f.resource_id,
                SharedVideoResource {
                    _texture: texture,
                    mutex,
                    srv,
                },
            );
        }
        Ok(Some(f.resource_id))
    }

    #[allow(clippy::too_many_arguments)]
    fn render(
        &mut self,
        window_size: PhysicalSize<u32>,
        pixels_per_point: f32,
        clear_color: [f32; 4],
        textures_delta: &egui::TexturesDelta,
        primitives: &[ClippedPrimitive],
        shared_video: Option<SharedGpuTextureFrame>,
        shared_video_status: &mut SharedVideoRenderStatus,
    ) -> Result<(), UiHostError> {
        self.resize(window_size)?;
        self.apply_textures_delta(textures_delta)?;
        let active_shared_resource_id = match self.prepare_shared_video(shared_video) {
            Ok(id) => id,
            Err(()) => {
                self.invalidate_shared_video_cache();
                *shared_video_status = SharedVideoRenderStatus::Failed;
                None
            }
        };

        let Some(rtv) = self.rtv.clone() else {
            return Ok(());
        };
        let phys_w = self.size.width as f32;
        let phys_h = self.size.height as f32;
        let ppp = pixels_per_point.max(0.5);

        // Flatten all visible meshes into one contiguous vertex + index upload per frame.
        self.cpu_vertices.clear();
        self.cpu_indices.clear();
        self.cpu_batches.clear();
        for ClippedPrimitive {
            clip_rect,
            primitive,
        } in primitives
        {
            let Primitive::Mesh(mesh) = primitive else {
                continue;
            };
            if mesh.vertices.is_empty() || mesh.indices.is_empty() {
                continue;
            }
            let left = (clip_rect.min.x * ppp).round().clamp(0.0, phys_w) as i32;
            let top = (clip_rect.min.y * ppp).round().clamp(0.0, phys_h) as i32;
            let right = (clip_rect.max.x * ppp).round().clamp(0.0, phys_w) as i32;
            let bottom = (clip_rect.max.y * ppp).round().clamp(0.0, phys_h) as i32;
            if right <= left || bottom <= top {
                continue;
            }

            let base_vertex = self.cpu_vertices.len() as i32;
            let start_index = self.cpu_indices.len() as u32;
            self.cpu_vertices.extend_from_slice(&mesh.vertices);
            self.cpu_indices.extend_from_slice(&mesh.indices);
            self.cpu_batches.push(DrawBatch {
                clip_rect: RECT {
                    left,
                    top,
                    right,
                    bottom,
                },
                texture_id: mesh.texture_id,
                index_count: mesh.indices.len() as u32,
                start_index,
                base_vertex,
            });
        }

        // Update screen-size uniform buffer.
        let screen_const = ScreenConstant {
            screen_size: [phys_w / ppp, phys_h / ppp],
            _pad: [0.0, 0.0],
        };
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(
                    &self.constant_buffer,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut mapped),
                )
                .map_err(|e| d3d_err("Map(CB)", e))?;
            ptr::copy_nonoverlapping(
                (&raw const screen_const).cast::<u8>(),
                mapped.pData.cast::<u8>(),
                size_of::<ScreenConstant>(),
            );
            self.context.Unmap(&self.constant_buffer, 0);
        }

        // Bind render target and clear background.
        let rtvs = [Some(rtv.clone())];
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: phys_w,
            Height: phys_h,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        unsafe {
            self.context.OMSetRenderTargets(Some(&rtvs), None);
            self.context.ClearRenderTargetView(&rtv, &clear_color);
            self.context.RSSetViewports(Some(&[viewport]));
        }

        let mut shared_video_errored = false;
        if !self.cpu_batches.is_empty() {
            self.ensure_dynamic_buffers(self.cpu_vertices.len(), self.cpu_indices.len())?;
            let (vb, _) = self.vertex_buffer.as_ref().expect("VB initialized");
            let (ib, _) = self.index_buffer.as_ref().expect("IB initialized");

            unsafe {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(vb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                    .map_err(|e| d3d_err("Map(VB)", e))?;
                ptr::copy_nonoverlapping(
                    self.cpu_vertices.as_ptr(),
                    mapped.pData.cast::<Vertex>(),
                    self.cpu_vertices.len(),
                );
                self.context.Unmap(vb, 0);

                let mut mapped_ib = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(ib, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_ib))
                    .map_err(|e| d3d_err("Map(IB)", e))?;
                ptr::copy_nonoverlapping(
                    self.cpu_indices.as_ptr(),
                    mapped_ib.pData.cast::<u32>(),
                    self.cpu_indices.len(),
                );
                self.context.Unmap(ib, 0);

                let stride = size_of::<Vertex>() as u32;
                let offset = 0_u32;
                self.context.IASetInputLayout(&self.input_layout);
                self.context.IASetVertexBuffers(
                    0,
                    1,
                    Some(&Some(vb.clone())),
                    Some(&stride),
                    Some(&offset),
                );
                self.context.IASetIndexBuffer(ib, DXGI_FORMAT_R32_UINT, 0);
                self.context
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

                self.context.VSSetShader(&self.vs, None);
                self.context
                    .VSSetConstantBuffers(0, Some(&[Some(self.constant_buffer.clone())]));
                self.context.PSSetShader(&self.ps, None);
                self.context.RSSetState(&self.rasterizer_state);
                self.context
                    .OMSetBlendState(&self.blend_state, Some(&[0.0; 4]), 0xFFFF_FFFF);

                for batch in &self.cpu_batches {
                    if batch.texture_id == SHARED_VIDEO_TEXTURE_ID {
                        if shared_video_errored {
                            continue;
                        }
                        if let Some(res_id) = active_shared_resource_id
                            && let Some(shared) = self.shared_video_cache.get(&res_id)
                        {
                            let status = run_shared_video_sync(
                                &mut self.shared_video_consecutive_timeouts,
                                || acquire_keyed_mutex(&shared.mutex, 0, 50),
                                || {
                                    self.context.RSSetScissorRects(Some(&[batch.clip_rect]));
                                    self.context.PSSetShader(&self.ps_video, None);
                                    self.context
                                        .PSSetShaderResources(0, Some(&[Some(shared.srv.clone())]));
                                    self.context.PSSetSamplers(
                                        0,
                                        Some(&[Some(self.default_sampler.clone())]),
                                    );
                                    self.context.DrawIndexed(
                                        batch.index_count,
                                        batch.start_index,
                                        batch.base_vertex,
                                    );
                                    self.context.PSSetShaderResources(0, Some(&[None]));
                                    self.context.PSSetShader(&self.ps, None);
                                },
                                || release_keyed_mutex(&shared.mutex, 0),
                            );
                            match status {
                                SharedVideoRenderStatus::Ok => {}
                                SharedVideoRenderStatus::RetrySoon => {
                                    if *shared_video_status == SharedVideoRenderStatus::Ok {
                                        *shared_video_status = SharedVideoRenderStatus::RetrySoon;
                                    }
                                }
                                SharedVideoRenderStatus::Failed => {
                                    shared_video_errored = true;
                                    *shared_video_status = SharedVideoRenderStatus::Failed;
                                }
                            }
                        }
                        continue;
                    }
                    let Some(tex) = self.textures.get(&batch.texture_id) else {
                        continue;
                    };
                    let sampler = self
                        .samplers
                        .get(&tex.sampler_key)
                        .unwrap_or(&self.default_sampler);
                    self.context.RSSetScissorRects(Some(&[batch.clip_rect]));
                    self.context
                        .PSSetShaderResources(0, Some(&[Some(tex.srv.clone())]));
                    self.context
                        .PSSetSamplers(0, Some(&[Some(sampler.clone())]));
                    self.context.DrawIndexed(
                        batch.index_count,
                        batch.start_index,
                        batch.base_vertex,
                    );
                }
            }
        }
        if shared_video_errored {
            self.invalidate_shared_video_cache();
        }

        // Present with VSync (1) so UI stays tear-free and never spins GPU.
        let hr = unsafe { self.swap_chain.Present(1, Default::default()) };
        if hr.is_err() && (hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET) {
            return Err(d3d_msg(
                "IDXGISwapChain::Present",
                format!("device lost: {hr:?}"),
            ));
        }
        Ok(())
    }
}

fn create_d3d11_ui_device() -> Result<(ID3D11Device, ID3D11DeviceContext), UiHostError> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut device_opt: Option<ID3D11Device> = None;
    let mut ctx_opt: Option<ID3D11DeviceContext> = None;

    let res = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device_opt),
            None,
            Some(&mut ctx_opt),
        )
    };
    if res.is_err() {
        // Fallback to WARP software rasterizer if no hardware D3D11 adapter is exposed (e.g. RDP).
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                None,
                Some(&mut ctx_opt),
            )
        }
        .map_err(|e| d3d_err("D3D11CreateDevice(WARP)", e))?;
    }
    let device = device_opt.ok_or_else(|| d3d_msg("D3D11CreateDevice", "null device"))?;
    let context = ctx_opt.ok_or_else(|| d3d_msg("D3D11CreateDevice", "null context"))?;
    Ok((device, context))
}

fn create_swap_chain(
    factory: &IDXGIFactory2,
    device: &ID3D11Device,
    hwnd: HWND,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain1, UiHostError> {
    let mut desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        Stereo: BOOL(0),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };

    match unsafe { factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) } {
        Ok(sc) => Ok(sc),
        Err(_) => {
            desc.SwapEffect = DXGI_SWAP_EFFECT_DISCARD;
            unsafe { factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) }
                .map_err(|e| d3d_err("CreateSwapChainForHwnd", e))
        }
    }
}

fn create_backbuffer_rtv(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain1,
) -> Result<ID3D11RenderTargetView, UiHostError> {
    let backbuffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0) }
        .map_err(|e| d3d_err("IDXGISwapChain::GetBuffer(0)", e))?;
    let mut rtv_opt: Option<ID3D11RenderTargetView> = None;
    unsafe { device.CreateRenderTargetView(&backbuffer, None, Some(&mut rtv_opt)) }
        .map_err(|e| d3d_err("CreateRenderTargetView", e))?;
    rtv_opt.ok_or_else(|| d3d_msg("CreateRenderTargetView", "null RTV"))
}

fn create_sampler(
    device: &ID3D11Device,
    key: SamplerKey,
) -> Result<ID3D11SamplerState, UiHostError> {
    let filter = match (key.minification, key.magnification) {
        (TextureFilter::Nearest, TextureFilter::Nearest) => D3D11_FILTER_MIN_MAG_MIP_POINT,
        _ => D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    };
    let addr = match key.wrap_mode {
        TextureWrapMode::ClampToEdge => D3D11_TEXTURE_ADDRESS_CLAMP,
        TextureWrapMode::Repeat => D3D11_TEXTURE_ADDRESS_WRAP,
        TextureWrapMode::MirroredRepeat => D3D11_TEXTURE_ADDRESS_MIRROR,
    };
    let desc = D3D11_SAMPLER_DESC {
        Filter: filter,
        AddressU: addr,
        AddressV: addr,
        AddressW: addr,
        MipLODBias: 0.0,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        BorderColor: [0.0; 4],
        MinLOD: 0.0,
        MaxLOD: f32::MAX,
    };
    let mut samp_opt: Option<ID3D11SamplerState> = None;
    unsafe { device.CreateSamplerState(&desc, Some(&mut samp_opt)) }
        .map_err(|e| d3d_err("CreateSamplerState", e))?;
    samp_opt.ok_or_else(|| d3d_msg("CreateSamplerState", "null sampler"))
}

fn compile_hlsl(source: &str, entry: &str, target: &str) -> Result<ID3DBlob, UiHostError> {
    let entry_z = format!("{entry}\0");
    let target_z = format!("{target}\0");
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: `source` bytes and NUL-terminated ASCII entry/target strings are valid for the call.
    let res = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            PCSTR(entry_z.as_ptr()),
            PCSTR(target_z.as_ptr()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(err) = res {
        let msg = errors
            .as_ref()
            .map(|b| String::from_utf8_lossy(blob_bytes(b)).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| err.to_string());
        return Err(d3d_msg("D3DCompile", msg));
    }
    code.ok_or_else(|| d3d_msg("D3DCompile", "null shader blob"))
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe {
        let ptr = blob.GetBufferPointer() as *const u8;
        let len = blob.GetBufferSize();
        if ptr.is_null() || len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(ptr, len)
        }
    }
}

fn upload_texture_into(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    samplers: &mut HashMap<SamplerKey, ID3D11SamplerState>,
    textures: &mut HashMap<TextureId, D3dTexture>,
    id: TextureId,
    delta: &ImageDelta,
) -> Result<(), UiHostError> {
    let (w, h, rgba_bytes) = image_data_as_rgba8_slice(&delta.image);
    if w == 0 || h == 0 {
        return Ok(());
    }
    let expected_len = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    if rgba_bytes.len() < expected_len {
        return Err(d3d_msg(
            "upload_texture",
            format!(
                "image buffer len {} smaller than {}x{} RGBA8 ({expected_len})",
                rgba_bytes.len(),
                w,
                h
            ),
        ));
    }
    let sampler_key = SamplerKey::from(delta.options);
    if let std::collections::hash_map::Entry::Vacant(entry) = samplers.entry(sampler_key) {
        let samp = create_sampler(device, sampler_key)?;
        entry.insert(samp);
    }

    if let Some([x, y]) = delta.pos
        && let Some(existing) = textures.get_mut(&id)
        && (x as u32) + w <= existing.width
        && (y as u32) + h <= existing.height
    {
        let dst_box = D3D11_BOX {
            left: x as u32,
            top: y as u32,
            front: 0,
            right: (x as u32) + w,
            bottom: (y as u32) + h,
            back: 1,
        };
        // SAFETY: Sub-box fits strictly within `existing.texture` and `rgba_bytes` has at least `w * h * 4` bytes.
        unsafe {
            context.UpdateSubresource(
                &existing.texture,
                0,
                Some(&dst_box),
                rgba_bytes.as_ptr().cast(),
                w * 4,
                0,
            );
        }
        existing.sampler_key = sampler_key;
        return Ok(());
    }

    // Reuse the existing GPU texture + SRV in place on full-frame updates of the same dimensions
    // (e.g., 30 FPS clip playback frames via `TextureHandle::set`) to avoid per-frame D3D11
    // `CreateTexture2D` / `CreateShaderResourceView` allocation churn.
    if delta.pos.is_none()
        && let Some(existing) = textures.get_mut(&id)
        && existing.width == w
        && existing.height == h
    {
        // SAFETY: `rgba_bytes` has at least `w * h * 4` bytes matching `existing.texture`'s exact
        // dimensions and `DXGI_FORMAT_R8G8B8A8_UNORM` format.
        unsafe {
            context.UpdateSubresource(
                &existing.texture,
                0,
                None,
                rgba_bytes.as_ptr().cast(),
                w * 4,
                0,
            );
        }
        existing.sampler_key = sampler_key;
        return Ok(());
    }

    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init_data = D3D11_SUBRESOURCE_DATA {
        pSysMem: rgba_bytes.as_ptr().cast(),
        SysMemPitch: w * 4,
        SysMemSlicePitch: 0,
    };
    let mut tex_opt: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&tex_desc, Some(&init_data), Some(&mut tex_opt)) }
        .map_err(|e| d3d_err("CreateTexture2D(egui)", e))?;
    let texture = tex_opt.ok_or_else(|| d3d_msg("CreateTexture2D(egui)", "null texture"))?;

    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
    unsafe { device.CreateShaderResourceView(&texture, Some(&srv_desc), Some(&mut srv_opt)) }
        .map_err(|e| d3d_err("CreateShaderResourceView(egui)", e))?;
    let srv = srv_opt.ok_or_else(|| d3d_msg("CreateShaderResourceView(egui)", "null srv"))?;

    textures.insert(
        id,
        D3dTexture {
            texture,
            srv,
            sampler_key,
            width: w,
            height: h,
        },
    );
    Ok(())
}

fn image_data_as_rgba8_slice(image: &ImageData) -> (u32, u32, &[u8]) {
    match image {
        ImageData::Color(color) => {
            let [w, h] = color.size;
            (w as u32, h as u32, color.as_raw())
        }
    }
}

fn d3d_err(context: &'static str, err: windows_core::Error) -> UiHostError {
    UiHostError::D3d11 {
        context,
        detail: err.to_string(),
    }
}

fn d3d_msg(context: &'static str, detail: impl Into<String>) -> UiHostError {
    UiHostError::D3d11 {
        context,
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_egui_hlsl_vertex_and_pixel_shaders_and_creates_d3d11_device() {
        let vs = compile_hlsl(EGUI_HLSL, "vs_main", "vs_4_0").expect("compile vs_4_0");
        let ps = compile_hlsl(EGUI_HLSL, "ps_main", "ps_4_0").expect("compile ps_4_0");
        assert!(!blob_bytes(&vs).is_empty());
        assert!(!blob_bytes(&ps).is_empty());

        let (device, _ctx) = create_d3d11_ui_device().expect("D3D11 UI device");
        let mut vs_obj = None;
        unsafe {
            device
                .CreateVertexShader(blob_bytes(&vs), None, Some(&mut vs_obj))
                .expect("CreateVertexShader");
        }
        assert!(vs_obj.is_some());
    }

    #[test]
    fn image_data_as_rgba8_slice_is_zero_copy_and_upload_reuses_same_size_texture() {
        let color = egui::ColorImage::from_rgba_unmultiplied(
            [4, 2],
            &[
                10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255, 130, 140,
                150, 255, 160, 170, 180, 255, 190, 200, 210, 255, 220, 230, 240, 255,
            ],
        );
        let expected_ptr = color.as_raw().as_ptr();
        let img = ImageData::Color(std::sync::Arc::new(color));
        let (w, h, bytes) = image_data_as_rgba8_slice(&img);
        assert_eq!((w, h), (4, 2));
        assert_eq!(bytes.as_ptr(), expected_ptr);
        assert_eq!(&bytes[0..4], &[10, 20, 30, 255]);

        let (device, ctx) = create_d3d11_ui_device().expect("D3D11 UI device");
        let mut samplers = HashMap::new();
        let mut textures = HashMap::new();
        let id = TextureId::Managed(42);

        let delta1 = ImageDelta::full(img, egui::TextureOptions::LINEAR);
        upload_texture_into(&device, &ctx, &mut samplers, &mut textures, id, &delta1)
            .expect("initial upload");
        let tex_ptr_1 = textures[&id].texture.as_raw();
        let srv_ptr_1 = textures[&id].srv.as_raw();

        // Full-frame replacement with identical dimensions must update in place with zero realloc.
        let color2 = egui::ColorImage::from_rgba_unmultiplied([4, 2], &[99_u8; 4 * 2 * 4]);
        let delta2 = ImageDelta::full(color2, egui::TextureOptions::LINEAR);
        upload_texture_into(&device, &ctx, &mut samplers, &mut textures, id, &delta2)
            .expect("same-size replace");
        assert_eq!(textures[&id].texture.as_raw(), tex_ptr_1);
        assert_eq!(textures[&id].srv.as_raw(), srv_ptr_1);

        // Changing dimensions must recreate the GPU texture with the new size.
        let color3 = egui::ColorImage::from_rgba_unmultiplied([8, 4], &[77_u8; 8 * 4 * 4]);
        let delta3 = ImageDelta::full(color3, egui::TextureOptions::LINEAR);
        upload_texture_into(&device, &ctx, &mut samplers, &mut textures, id, &delta3)
            .expect("resized replace");
        assert_eq!((textures[&id].width, textures[&id].height), (8, 4));
    }

    #[test]
    fn shared_video_sync_escalates_release_failure_abandoned_error_and_repeated_timeouts() {
        let e_fail = HRESULT(0x8000_4005u32 as i32);
        let mut timeouts = 0_u32;

        // 1. ReleaseSync failure after draw must immediately escalate to Failed (CPU fallback).
        let mut drew = false;
        let st = run_shared_video_sync(
            &mut timeouts,
            || KeyedMutexAcquire::Acquired,
            || drew = true,
            || Err(e_fail),
        );
        assert!(drew);
        assert_eq!(st, SharedVideoRenderStatus::Failed);
        assert_eq!(timeouts, 0);

        // 2. Transient timeouts return RetrySoon up to threshold, then escalate to Failed.
        let mut drew_on_timeout = false;
        for expected in [
            SharedVideoRenderStatus::RetrySoon,
            SharedVideoRenderStatus::RetrySoon,
            SharedVideoRenderStatus::Failed,
        ] {
            let st = run_shared_video_sync(
                &mut timeouts,
                || KeyedMutexAcquire::Timeout,
                || drew_on_timeout = true,
                || Ok(()),
            );
            assert_eq!(st, expected);
        }
        assert!(!drew_on_timeout);
        assert_eq!(timeouts, 0);

        // 3. Recovery after a single timeout resets consecutive timeout count.
        assert_eq!(
            run_shared_video_sync(
                &mut timeouts,
                || KeyedMutexAcquire::Timeout,
                || {},
                || Ok(()),
            ),
            SharedVideoRenderStatus::RetrySoon
        );
        assert_eq!(timeouts, 1);
        assert_eq!(
            run_shared_video_sync(
                &mut timeouts,
                || KeyedMutexAcquire::Acquired,
                || {},
                || Ok(()),
            ),
            SharedVideoRenderStatus::Ok
        );
        assert_eq!(timeouts, 0);

        // 4. WAIT_ABANDONED and device errors immediately fail without drawing or releasing.
        for acq in [
            KeyedMutexAcquire::Abandoned,
            KeyedMutexAcquire::Error(DXGI_ERROR_DEVICE_REMOVED),
        ] {
            let mut drew = false;
            let mut released = false;
            let st = run_shared_video_sync(
                &mut timeouts,
                || acq,
                || drew = true,
                || {
                    released = true;
                    Ok(())
                },
            );
            assert!(!drew);
            assert!(!released);
            assert_eq!(st, SharedVideoRenderStatus::Failed);
        }
    }

    #[test]
    fn keyed_mutex_helpers_enforce_exact_s_ok_on_real_d3d11_shared_texture() {
        use windows::Win32::Graphics::Direct3D11::D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
        use windows::Win32::Graphics::Dxgi::IDXGIResource;

        let Ok((dev_a, _ctx_a)) = create_d3d11_ui_device() else {
            return;
        };
        let Ok((dev_b, _ctx_b)) = create_d3d11_ui_device() else {
            return;
        };

        let desc = D3D11_TEXTURE2D_DESC {
            Width: 16,
            Height: 16,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
        };
        let is_software_device = |dev: &ID3D11Device| -> bool {
            dev.cast::<IDXGIDevice>()
                .ok()
                .and_then(|dxgi| unsafe { dxgi.GetAdapter().ok() })
                .and_then(|adapter| unsafe { adapter.GetDesc().ok() })
                .is_some_and(|desc| desc.VendorId == 0x1414)
        };
        let software = is_software_device(&dev_a) || is_software_device(&dev_b);

        let mut tex_a_opt: Option<ID3D11Texture2D> = None;
        let create_res = unsafe { dev_a.CreateTexture2D(&desc, None, Some(&mut tex_a_opt)) };
        if let Err(err) = create_res {
            if software {
                return;
            }
            panic!("CreateTexture2D(shared) failed on hardware GPU: {err}");
        }
        let tex_a = tex_a_opt.expect("tex_a");
        let mutex_a: IDXGIKeyedMutex = tex_a.cast().expect("mutex_a");
        let res_a: IDXGIResource = tex_a.cast().expect("res_a");
        let handle = match unsafe { res_a.GetSharedHandle() } {
            Ok(h) => h,
            Err(err) if software => {
                let _ = err;
                return;
            }
            Err(err) => panic!("GetSharedHandle failed on hardware GPU: {err}"),
        };

        let mut tex_b_opt: Option<ID3D11Texture2D> = None;
        if let Err(err) = unsafe { dev_b.OpenSharedResource(handle, &mut tex_b_opt) } {
            if software {
                return;
            }
            panic!("OpenSharedResource failed on hardware GPU: {err}");
        }
        let mutex_b: IDXGIKeyedMutex = tex_b_opt.expect("tex_b").cast().expect("mutex_b");

        // Unacquired ReleaseSync(0) must fail strictly.
        assert!(release_keyed_mutex(&mutex_a, 0).is_err());

        // Device A acquires key 0; Device B must see Timeout (not Acquired or Error).
        assert_eq!(
            acquire_keyed_mutex(&mutex_a, 0, 50),
            KeyedMutexAcquire::Acquired
        );
        assert_eq!(
            acquire_keyed_mutex(&mutex_b, 0, 5),
            KeyedMutexAcquire::Timeout
        );
        assert_eq!(release_keyed_mutex(&mutex_a, 0), Ok(()));

        // Now Device B acquires and releases cleanly.
        assert_eq!(
            acquire_keyed_mutex(&mutex_b, 0, 50),
            KeyedMutexAcquire::Acquired
        );
        assert_eq!(release_keyed_mutex(&mutex_b, 0), Ok(()));
    }
}
