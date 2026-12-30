//! Native Windows in-app MP4 clip video & audio preview player (`IMFSourceReader` + WASAPI).
//!
//! Runs strictly inside the short-lived `--app-window` child process only while the user is
//! previewing or trimming a clip in Library — zero FFmpeg dependencies and zero background
//! daemon overhead (and `mfreadwrite.dll`/`mfplat.dll` are delay-loaded).

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use replay_capture::D3d11Context;
use replay_core::{
    ClipPlayerSession, HNS_PER_SECOND, LiveMixMeterSnapshot, PlayerSnapshot, PreviewImage,
    RemixMasterSettings, RemixMixConfig, RemixTrackGain, SharedGpuTextureFrame, UiWakeFn,
};
use replay_encode::MfGuard;
use replay_mux::probe_mp4_duration_secs;
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_OK};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, IDXGIKeyedMutex, IDXGIResource,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFSourceReader,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
    MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_PD_DURATION,
    MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ANY_STREAM, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_MEDIASOURCE, MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED,
    MF_SOURCE_READERF_ENDOFSTREAM, MFAudioFormat_PCM, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateSourceReaderFromURL, MFMediaType_Audio,
    MFMediaType_Video, MFVideoFormat_RGB32,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Variant::{VT_I8, VT_UI8};
use windows_core::{HRESULT, Interface, PCWSTR};

use crate::clip_remix::StreamingLiveMixStems;
use replay_export::transcode::seek_reader_hns;

/// Maximum decoded width on the hardware DXVA path (preserves native 720p/1080p/1440p/4K).
const MAX_HW_PREVIEW_WIDTH: u32 = 3840;
/// Maximum preview width on the CPU readback fallback path (preserves native 720p/1080p/1440p
/// without 720p downscaling blur while capping extreme 4K+ software readback cost).
const MAX_PREVIEW_WIDTH: u32 = 2560;
const PLAYER_AUDIO_SR: u32 = 48_000;
const PLAYER_AUDIO_CH: u16 = 2;
/// Upper bound on recycled RGBA frame buffer capacity kept across frames (`32 MiB`, well above
/// `2560x1440` RGBA8 = `14.7 MiB` while preventing oversized transient buffers from sticking).
const MAX_RECYCLED_RGBA_BYTES: usize = 32 * 1024 * 1024;
static NEXT_SHARED_GPU_ID: AtomicU64 = AtomicU64::new(1);

fn next_shared_gpu_id() -> u64 {
    NEXT_SHARED_GPU_ID.fetch_add(1, Ordering::Relaxed)
}

const HR_WAIT_ABANDONED: HRESULT = HRESULT(0x0000_0080);
const HR_WAIT_TIMEOUT: HRESULT = HRESULT(0x0000_0102);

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

/// Strictly acquire a DXGI keyed mutex, verifying raw `HRESULT == S_OK`.
///
/// `IDXGIKeyedMutex::AcquireSync` returns `WAIT_TIMEOUT` (`0x00000102`) and `WAIT_ABANDONED`
/// (`0x00000080`), both positive HRESULTs that `windows::core::Result::is_ok()` treats as
/// `Ok(())`. Classifying the raw HRESULT ensures non-`S_OK` outcomes never touch the texture or
/// call `ReleaseSync`.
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

fn is_dxgi_device_lost(hr: HRESULT) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED || hr == DXGI_ERROR_DEVICE_RESET
}

struct SharedPlayerState {
    path: PathBuf,
    duration_secs: f64,
    position_secs: f64,
    width: u32,
    height: u32,
    is_playing: bool,
    has_audio: bool,
    volume: f32,
    muted: bool,
    playback_speed: f32,
    loop_range: Option<(f64, f64)>,
    live_mix_config: Option<RemixMixConfig>,
    live_mix_meters: LiveMixMeterSnapshot,
    pending_seek: Option<f64>,
    stop: bool,
    error: Option<String>,
    frame_seq: u64,
    latest_frame_pts_secs: f64,
    latest_frame: Option<PreviewImage>,
    shared_gpu_enabled: bool,
    force_redecode_paused_frame: bool,
    latest_shared_gpu: Option<SharedGpuTextureFrame>,
    recycled_rgba: Option<Vec<u8>>,
}

/// Active native Windows preview player session. Dropping immediately stops playback and releases
/// all Media Foundation & WASAPI handles.
pub struct NativeClipPlayer {
    state: Arc<Mutex<SharedPlayerState>>,
    cvar: Arc<Condvar>,
    join: Option<JoinHandle<()>>,
}

/// Open an MP4 clip in the native Windows Media Foundation + WASAPI preview player.
/// Decodes and publishes frame 0 immediately so the UI shows a crisp initial video frame.
pub fn open_native_clip_player(
    path: &Path,
    wake: Option<UiWakeFn>,
) -> Result<Box<dyn ClipPlayerSession>, String> {
    if !path.is_file() {
        return Err(format!("clip file not found: {}", path.display()));
    }
    let fallback_dur = probe_mp4_duration_secs(path).unwrap_or(0.0);
    let state = Arc::new(Mutex::new(SharedPlayerState {
        path: path.to_path_buf(),
        duration_secs: fallback_dur,
        position_secs: 0.0,
        width: 0,
        height: 0,
        is_playing: false,
        has_audio: false,
        volume: 0.85,
        muted: false,
        playback_speed: 1.0,
        loop_range: None,
        live_mix_config: None,
        live_mix_meters: LiveMixMeterSnapshot::default(),
        pending_seek: None,
        stop: false,
        error: None,
        frame_seq: 0,
        latest_frame_pts_secs: 0.0,
        latest_frame: None,
        shared_gpu_enabled: false,
        force_redecode_paused_frame: false,
        latest_shared_gpu: None,
        recycled_rgba: None,
    }));
    let cvar = Arc::new(Condvar::new());

    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let st_bg = Arc::clone(&state);
    let cv_bg = Arc::clone(&cvar);
    let path_bg = path.to_path_buf();

    let join = thread::Builder::new()
        .name("clip-player".into())
        .spawn(move || {
            run_player_thread(path_bg, st_bg, cv_bg, wake, ready_tx);
        })
        .map_err(|e| format!("failed to spawn clip-player thread: {e}"))?;

    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok(Box::new(NativeClipPlayer {
            state,
            cvar,
            join: Some(join),
        })),
        Ok(Err(err)) => {
            let _ = join.join();
            Err(err)
        }
        Err(_) => {
            {
                let mut g = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                g.stop = true;
            }
            cvar.notify_all();
            let _ = join.join();
            Err("timed out opening clip preview player".into())
        }
    }
}

impl ClipPlayerSession for NativeClipPlayer {
    fn snapshot(&self) -> PlayerSnapshot {
        let g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        PlayerSnapshot {
            path: g.path.clone(),
            duration_secs: g.duration_secs,
            position_secs: g.position_secs,
            width: g.width,
            height: g.height,
            is_playing: g.is_playing,
            has_audio: g.has_audio,
            volume: g.volume,
            muted: g.muted,
            playback_speed: g.playback_speed,
            error: g.error.clone(),
            frame_seq: g.frame_seq,
        }
    }

    fn take_latest_frame(&self, last_seen_seq: u64) -> Option<(u64, f64, PreviewImage)> {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.frame_seq > last_seen_seq {
            let pts = g.latest_frame_pts_secs;
            g.latest_frame.take().map(|img| (g.frame_seq, pts, img))
        } else {
            None
        }
    }

    fn set_shared_gpu_enabled(&self, enabled: bool) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let had_shared = g.latest_shared_gpu.take().is_some();
        g.shared_gpu_enabled = enabled;
        if !enabled && (had_shared || g.latest_frame.is_none()) && !g.is_playing {
            // If the UI fell back to CPU preview frames while paused, force an immediate
            // re-decode at the current timestamp so the paused viewport never goes black.
            g.force_redecode_paused_frame = true;
            if g.pending_seek.is_none() {
                g.pending_seek = Some(g.position_secs);
            }
        }
        self.cvar.notify_all();
    }

    fn latest_shared_gpu_frame(
        &self,
        last_seen_seq: u64,
    ) -> Option<(u64, f64, SharedGpuTextureFrame)> {
        let g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.frame_seq > last_seen_seq {
            let pts = g.latest_frame_pts_secs;
            g.latest_shared_gpu.map(|f| (g.frame_seq, pts, f))
        } else {
            None
        }
    }

    fn recycle_frame_buffer(&self, rgba: Vec<u8>) {
        if rgba.capacity() == 0 || rgba.capacity() > MAX_RECYCLED_RGBA_BYTES {
            return;
        }
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.recycled_rgba = Some(rgba);
    }

    fn set_playing(&self, playing: bool) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // If resuming from EOF, rewind cleanly to start (or loop start).
        if playing && g.duration_secs > 0.2 && g.position_secs >= g.duration_secs - 0.15 {
            let start = g.loop_range.map_or(0.0, |(s, _)| s);
            g.pending_seek = Some(start);
        }
        g.is_playing = playing;
        self.cvar.notify_all();
    }

    fn seek(&self, secs: f64) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let max_t = g.duration_secs.max(0.0);
        g.pending_seek = Some(secs.clamp(0.0, max_t));
        self.cvar.notify_all();
    }

    fn set_volume(&self, volume: f32) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.volume = volume.clamp(0.0, 1.0);
    }

    fn set_muted(&self, muted: bool) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.muted = muted;
    }

    fn set_loop_range(&self, range: Option<(f64, f64)>) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.loop_range = range;
        self.cvar.notify_all();
    }

    fn set_playback_speed(&self, speed: f32) {
        let mut g = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.playback_speed = speed.clamp(0.25, 2.0);
        self.cvar.notify_all();
    }

    fn set_live_mix_gains(&self, gains: Option<Vec<RemixTrackGain>>) {
        self.set_live_mix_config(gains.map(|tracks| RemixMixConfig {
            tracks,
            master: RemixMasterSettings::default(),
        }));
    }

    fn set_live_mix_config(&self, config: Option<RemixMixConfig>) {
        {
            let mut g = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if config.is_none() {
                g.live_mix_meters = LiveMixMeterSnapshot::default();
            }
            g.live_mix_config = config;
        }
        self.cvar.notify_all();
    }

    fn live_mix_meters(&self) -> LiveMixMeterSnapshot {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_mix_meters
            .clone()
    }
}

impl Drop for NativeClipPlayer {
    fn drop(&mut self) {
        {
            let mut g = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            g.stop = true;
            g.is_playing = false;
        }
        self.cvar.notify_all();
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

pub(crate) struct ComMtaGuard {
    should_uninit: bool,
}

impl ComMtaGuard {
    pub(crate) fn enter() -> Self {
        // SAFETY: Standard per-thread COM MTA initialization balanced in `Drop`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok() && hr != RPC_E_CHANGED_MODE,
        }
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balances `CoInitializeEx` on this thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub(crate) struct WasapiAudioOut {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    started: bool,
}

impl WasapiAudioOut {
    pub(crate) fn open() -> Result<Self, String> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator): {e}"))?;
        let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .map_err(|e| format!("GetDefaultAudioEndpoint(eRender): {e}"))?;
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
            .map_err(|e| format!("IMMDevice::Activate(IAudioClient): {e}"))?;

        let wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: PLAYER_AUDIO_CH,
            nSamplesPerSec: PLAYER_AUDIO_SR,
            nAvgBytesPerSec: PLAYER_AUDIO_SR * u32::from(PLAYER_AUDIO_CH) * 4,
            nBlockAlign: PLAYER_AUDIO_CH * 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        // 120 ms shared-mode buffer: glitch-free 48 kHz AAC & live-mix playback with tight A/V sync.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                1_200_000, // 120 ms in 100ns HNS ticks
                0,
                &wfx,
                None,
            )
        }
        .map_err(|e| format!("IAudioClient::Initialize: {e}"))?;
        let buffer_frames = unsafe { client.GetBufferSize() }
            .map_err(|e| format!("IAudioClient::GetBufferSize: {e}"))?;
        let render: IAudioRenderClient = unsafe { client.GetService() }
            .map_err(|e| format!("IAudioClient::GetService(IAudioRenderClient): {e}"))?;
        Ok(Self {
            client,
            render,
            buffer_frames,
            started: false,
        })
    }

    pub(crate) fn ensure_started(&mut self) {
        if !self.started && unsafe { self.client.Start() }.is_ok() {
            self.started = true;
        }
    }

    pub(crate) fn available_frames(&self) -> Option<u32> {
        let padding = unsafe { self.client.GetCurrentPadding() }.ok()?;
        Some(self.buffer_frames.saturating_sub(padding))
    }

    fn pause_and_reset(&mut self) {
        if self.started {
            unsafe {
                let _ = self.client.Stop();
            }
            self.started = false;
        }
        unsafe {
            let _ = self.client.Reset();
        }
    }

    /// Write an exact slice of stereo `f32` frames to the WASAPI render buffer without starting
    /// playback (call [`Self::ensure_started`] after pre-fill).
    pub(crate) fn write_stereo_f32_exact(&mut self, frames: &[[f32; 2]]) -> bool {
        if frames.is_empty() {
            return true;
        }
        let n = frames.len() as u32;
        let Ok(dst_ptr) = (unsafe { self.render.GetBuffer(n) }) else {
            return false;
        };
        // SAFETY: `GetBuffer(n)` returned space for `n` stereo `f32` frames (`n * 2` samples).
        let dst_slice = unsafe {
            std::slice::from_raw_parts_mut(
                dst_ptr.cast::<f32>(),
                frames.len() * usize::from(PLAYER_AUDIO_CH),
            )
        };
        for (i, &[l, r]) in frames.iter().enumerate() {
            dst_slice[i * 2] = l.clamp(-1.0, 1.0);
            dst_slice[i * 2 + 1] = r.clamp(-1.0, 1.0);
        }
        unsafe { self.render.ReleaseBuffer(n, 0) }.is_ok()
    }

    fn write_stereo_f32(&mut self, frames: &[[f32; 2]]) {
        if frames.is_empty() {
            return;
        }
        let Some(avail) = self.available_frames() else {
            return;
        };
        let to_write = (frames.len() as u32).min(avail);
        if to_write == 0 {
            self.ensure_started();
            return;
        }
        if self.write_stereo_f32_exact(&frames[..(to_write as usize)]) {
            self.ensure_started();
        }
    }

    fn write_pcm_i16(&mut self, pcm_bytes: &[u8], volume: f32, muted: bool) {
        let frame_bytes = usize::from(PLAYER_AUDIO_CH) * 2;
        if pcm_bytes.len() < frame_bytes {
            return;
        }

        let total_frames = (pcm_bytes.len() / frame_bytes) as u32;
        let Ok(padding) = (unsafe { self.client.GetCurrentPadding() }) else {
            return;
        };
        let avail = self.buffer_frames.saturating_sub(padding);
        let to_write = total_frames.min(avail);
        if to_write == 0 {
            self.ensure_started();
            return;
        }

        let Ok(dst_ptr) = (unsafe { self.render.GetBuffer(to_write) }) else {
            return;
        };
        let sample_count = (to_write as usize) * usize::from(PLAYER_AUDIO_CH);
        let dst_slice =
            unsafe { std::slice::from_raw_parts_mut(dst_ptr.cast::<f32>(), sample_count) };
        if muted || volume <= 0.001 {
            dst_slice.fill(0.0);
        } else {
            let scale = volume.clamp(0.0, 1.0) / 32768.0;
            let byte_len = (to_write as usize) * frame_bytes;
            for (src_pair, dst_sample) in pcm_bytes[..byte_len]
                .as_chunks::<2>()
                .0
                .iter()
                .zip(dst_slice.iter_mut())
            {
                let s = i16::from_le_bytes([src_pair[0], src_pair[1]]);
                *dst_sample = (f32::from(s) * scale).clamp(-1.0, 1.0);
            }
        }
        unsafe {
            let _ = self.render.ReleaseBuffer(to_write, 0);
        }
        self.ensure_started();
    }
}

impl Drop for WasapiAudioOut {
    fn drop(&mut self) {
        self.pause_and_reset();
    }
}

fn run_player_thread(
    path: PathBuf,
    state: Arc<Mutex<SharedPlayerState>>,
    cvar: Arc<Condvar>,
    wake: Option<UiWakeFn>,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
) {
    let _com = ComMtaGuard::enter();
    crate::win32_util::disable_background_timer_throttling();
    let hr_timer = crate::win32_util::HighResWaitableTimer::new();
    let _mf = match MfGuard::startup() {
        Ok(g) => g,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("MFStartup(player): {err}")));
            return;
        }
    };

    let mut opened = match open_source_reader(&path) {
        Ok(v) => v,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };
    let video_stream_idx = opened.video_stream_idx;
    let audio_stream_idx = opened.audio_stream_idx;

    let mut audio_out = audio_stream_idx.and_then(|_| WasapiAudioOut::open().ok());
    let has_audio = audio_stream_idx.is_some();

    {
        let mut g = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if opened.duration_secs > 0.0 {
            g.duration_secs = opened.duration_secs;
        }
        g.width = opened.native_w;
        g.height = opened.native_h;
        g.has_audio = has_audio;
    }

    let mut staging_cache = DxvaStagingCache::default();
    let mut shared_gpu_ring = DxvaSharedGpuRing::new();
    let mut last_video_pts_hns: Option<i64> = None;
    let mut audio_needs_resync = false;

    // Decode & publish frame 0 immediately before signaling ready.
    if let Ok(Some((pts_s, decoded))) = decode_video_frame_at_or_after(
        &opened.reader,
        video_stream_idx,
        0,
        opened.out_w,
        opened.out_h,
        opened.stride,
        opened.hw_d3d11.as_ref(),
        false,
        &mut shared_gpu_ring,
        &mut staging_cache,
    ) {
        last_video_pts_hns = Some((pts_s * (HNS_PER_SECOND as f64)).round() as i64);
        publish_decoded_frame(&state, &wake, pts_s, decoded);
    }
    let _ = ready_tx.send(Ok(()));

    enum LiveMixCache {
        Inactive,
        Loading(std::sync::mpsc::Receiver<Result<StreamingLiveMixStems, String>>),
        Ready(StreamingLiveMixStems),
        Failed,
    }

    let mut play_anchor: Option<(Instant, f64)> = None;
    let mut was_playing = false;
    let mut last_published_pts: f64 = -1.0;
    let mut last_speed: f32 = 1.0;
    let mut mix_cache = LiveMixCache::Inactive;
    let mut mix_cursor: Option<usize> = None;
    let mut mix_f32_buf: Vec<[f32; 2]> = Vec::with_capacity(1024);
    let mut pcm_buf: Vec<u8> = Vec::with_capacity(8192);

    loop {
        let (
            stop,
            is_playing,
            pending_seek,
            force_redecode,
            loop_range,
            volume,
            muted,
            playback_speed,
            live_mix_config,
        ) = {
            let mut g = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !g.stop
                && !g.is_playing
                && g.pending_seek.is_none()
                && !g.force_redecode_paused_frame
                && !(g.live_mix_config.is_some() && matches!(mix_cache, LiveMixCache::Inactive))
                && !(g.live_mix_config.is_none() && !matches!(mix_cache, LiveMixCache::Inactive))
            {
                if was_playing {
                    was_playing = false;
                    play_anchor = None;
                    mix_cursor = None;
                    g.live_mix_meters = LiveMixMeterSnapshot::default();
                    if let Some(ref mut a) = audio_out {
                        a.pause_and_reset();
                    }
                }
                g = cvar
                    .wait(g)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            let force_redecode = std::mem::take(&mut g.force_redecode_paused_frame);
            let pending_seek = g
                .pending_seek
                .take()
                .or_else(|| force_redecode.then_some(g.position_secs));
            (
                g.stop,
                g.is_playing,
                pending_seek,
                force_redecode,
                g.loop_range,
                g.volume,
                g.muted,
                g.playback_speed.clamp(0.25, 2.0),
                g.live_mix_config.clone(),
            )
        };

        if (playback_speed - last_speed).abs() > 0.005 {
            play_anchor = None;
            mix_cursor = None;
            if (playback_speed - 1.0).abs() > 0.02
                && let Some(ref mut a) = audio_out
            {
                a.pause_and_reset();
            }
            last_speed = playback_speed;
        }

        if stop {
            break;
        }

        // Synchronize lazily decoded isolated stems with whether the Audio Mixer panel is open.
        if live_mix_config.is_some() {
            match &mix_cache {
                LiveMixCache::Inactive => {
                    let (tx, rx) = std::sync::mpsc::channel();
                    let decode_path = path.clone();
                    let _ = thread::Builder::new()
                        .name("clip-mix-open".into())
                        .spawn(move || {
                            let _ = tx.send(StreamingLiveMixStems::open(&decode_path));
                        });
                    mix_cache = LiveMixCache::Loading(rx);
                    if let Ok(mut g) = state.lock() {
                        g.live_mix_meters.loading = true;
                    }
                }
                LiveMixCache::Loading(rx) => match rx.try_recv() {
                    Ok(Ok(stems)) => {
                        mix_cache = LiveMixCache::Ready(stems);
                        mix_cursor = None;
                        if let Ok(mut g) = state.lock() {
                            g.live_mix_meters.loading = false;
                        }
                    }
                    Ok(Err(err)) => {
                        warn!(error = %err, "live multi-track mix decode failed; keeping default audio");
                        mix_cache = LiveMixCache::Failed;
                        if let Ok(mut g) = state.lock() {
                            g.live_mix_meters.loading = false;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        mix_cache = LiveMixCache::Failed;
                        if let Ok(mut g) = state.lock() {
                            g.live_mix_meters.loading = false;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                },
                LiveMixCache::Ready(_) | LiveMixCache::Failed => {}
            }
        } else if !matches!(mix_cache, LiveMixCache::Inactive) {
            mix_cache = LiveMixCache::Inactive;
            mix_cursor = None;
        }

        // Handle seek requests (coalesced to newest position).
        if let Some(target_secs) = pending_seek {
            if let Some(ref mut a) = audio_out {
                a.pause_and_reset();
            }
            play_anchor = None;
            mix_cursor = None;
            last_published_pts = -1.0;
            let target_hns = (target_secs.max(0.0) * (HNS_PER_SECOND as f64)).round() as i64;
            // Skip redundant sub-4 ms no-op seeks while scrubbing (unless forcing a fallback re-decode).
            if !is_playing
                && !force_redecode
                && let Some(prev_hns) = last_video_pts_hns
                && target_hns.abs_diff(prev_hns) <= 40_000
            {
                continue;
            }
            // Fast forward-step path during frame-by-frame scrubbing: when advancing forward by
            // <= 1.5 s from the current decoded position, decode straight forward (~1 ms/frame)
            // instead of rewinding up to 2 s back to the preceding IDR keyframe!
            let fast_forward_step = !is_playing
                && !force_redecode
                && last_video_pts_hns
                    .is_some_and(|prev| target_hns > prev && target_hns - prev <= 15_000_000);
            let seek_ok = if fast_forward_step {
                true
            } else {
                match seek_reader_hns(&opened.reader, target_hns) {
                    Ok(()) => true,
                    Err(err) => {
                        debug!(error = %err, target_secs, "SetCurrentPosition failed");
                        false
                    }
                }
            };
            if seek_ok {
                let want_shared_gpu = !shared_gpu_ring.is_disabled()
                    && state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .shared_gpu_enabled;
                if !want_shared_gpu {
                    refill_recycled_rgba(&state, &mut staging_cache);
                }
                let decoded_seek = decode_video_frame_at_or_after(
                    &opened.reader,
                    video_stream_idx,
                    target_hns,
                    opened.out_w,
                    opened.out_h,
                    opened.stride,
                    opened.hw_d3d11.as_ref(),
                    want_shared_gpu,
                    &mut shared_gpu_ring,
                    &mut staging_cache,
                );
                if want_shared_gpu {
                    sync_disabled_shared_gpu_state(&state, &shared_gpu_ring);
                }
                if let Ok(Some((pts_s, decoded))) = decoded_seek {
                    let landed_hns = (pts_s * (HNS_PER_SECOND as f64)).round() as i64;
                    last_video_pts_hns = Some(landed_hns);
                    if is_playing {
                        if let Some(aud_idx) = audio_stream_idx {
                            drain_audio_stream_to_pts(&opened.reader, aud_idx, landed_hns);
                        }
                        audio_needs_resync = false;
                        play_anchor = Some((Instant::now(), pts_s));
                    } else {
                        // Defer audio catch-up until playback resumes so paused scrubbing stays instant.
                        audio_needs_resync = audio_stream_idx.is_some();
                    }
                    publish_decoded_frame(&state, &wake, pts_s, decoded);
                    last_published_pts = pts_s;
                }
            }
            continue;
        }

        if !is_playing {
            if was_playing {
                was_playing = false;
                play_anchor = None;
                mix_cursor = None;
                if let Some(ref mut a) = audio_out {
                    a.pause_and_reset();
                }
            }
            continue;
        }
        if audio_needs_resync {
            if let (Some(aud_idx), Some(cur_hns)) = (audio_stream_idx, last_video_pts_hns) {
                drain_audio_stream_to_pts(&opened.reader, aud_idx, cur_hns);
            }
            audio_needs_resync = false;
        }
        was_playing = true;

        // Read next video or audio sample in presentation order.
        let mut actual_stream = 0_u32;
        let mut flags = 0_u32;
        let mut ts_hns = 0_i64;
        let mut sample_opt: Option<IMFSample> = None;

        let read_res = unsafe {
            opened.reader.ReadSample(
                MF_SOURCE_READER_ANY_STREAM.0 as u32,
                0,
                Some(&mut actual_stream),
                Some(&mut flags),
                Some(&mut ts_hns),
                Some(&mut sample_opt),
            )
        };

        if let Err(err) = read_res {
            warn!(error = %err, "IMFSourceReader::ReadSample failed");
            let mut g = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            g.is_playing = false;
            g.error = Some(format!("Playback decode error: {err}"));
            if let Some(ref w) = wake {
                w();
            }
            continue;
        }

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            if let Some(ref mut a) = audio_out {
                a.pause_and_reset();
            }
            play_anchor = None;
            mix_cursor = None;
            last_published_pts = -1.0;
            let mut g = state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((start_s, _)) = g.loop_range {
                g.pending_seek = Some(start_s);
            } else {
                g.is_playing = false;
                g.position_secs = g.duration_secs;
            }
            if let Some(ref w) = wake {
                w();
            }
            continue;
        }

        let Some(sample) = sample_opt else {
            continue;
        };

        if actual_stream == video_stream_idx {
            let pts_secs = (ts_hns.max(0) as f64) / (HNS_PER_SECOND as f64);
            last_video_pts_hns = Some(ts_hns.max(0));

            // Check trimmer loop-range end bound.
            if let Some((loop_start, loop_end)) = loop_range
                && pts_secs >= loop_end
            {
                if let Some(ref mut a) = audio_out {
                    a.pause_and_reset();
                }
                play_anchor = None;
                mix_cursor = None;
                last_published_pts = -1.0;
                let mut g = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                g.pending_seek = Some(loop_start);
                continue;
            }

            // Refresh output dimensions/stride ONLY when Media Foundation explicitly signals change.
            if (flags & (MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32)) != 0
                && let Ok((nw, nh, ns)) =
                    read_video_format_metrics(&opened.reader, video_stream_idx)
                && nw > 0
                && nh > 0
            {
                opened.out_w = nw;
                opened.out_h = nh;
                opened.stride = ns;
            }

            // Pace frame presentation to real wall clock scaled by `playback_speed` using a
            // high-resolution waitable timer so 120–160 FPS playback avoids 15.6 ms sleep jitter
            // while staying responsive (<= 8 ms wake slice) to seek/pause/speed/stop commands.
            let (anchor_inst, anchor_pts) = *play_anchor.get_or_insert((Instant::now(), pts_secs));
            let target_delta = pts_secs - anchor_pts;
            let wall_delta = target_delta / f64::from(playback_speed);
            let mut lateness_secs = 0.0_f64;
            if wall_delta > 0.0 && wall_delta < 4.0 {
                let target_time = anchor_inst + Duration::from_secs_f64(wall_delta);
                loop {
                    let now = Instant::now();
                    if now >= target_time {
                        lateness_secs = now.saturating_duration_since(target_time).as_secs_f64();
                        break;
                    }
                    let rem = target_time.saturating_duration_since(now);
                    if rem <= Duration::from_micros(250) {
                        break;
                    }
                    {
                        let g = state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if g.stop
                            || !g.is_playing
                            || g.pending_seek.is_some()
                            || (g.playback_speed - playback_speed).abs() > 0.005
                        {
                            break;
                        }
                    }
                    hr_timer.sleep(rem.min(Duration::from_millis(8)));
                }
            } else if wall_delta.abs() >= 4.0 {
                play_anchor = Some((Instant::now(), pts_secs));
            }

            // Publish every decoded frame at full native clip cadence (60 / 120 / 144 / 160 FPS).
            // Only skip a frame copy if decode genuinely falls > 25 ms behind real-time audio so
            // slow fallback decoders catch up cleanly without stalling playback.
            let should_publish = last_published_pts < 0.0
                || pts_secs < last_published_pts
                || lateness_secs < 0.025
                || (pts_secs - last_published_pts) >= 0.016 * f64::from(playback_speed);
            if should_publish {
                let want_shared_gpu = !shared_gpu_ring.is_disabled()
                    && state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .shared_gpu_enabled;
                if !want_shared_gpu {
                    refill_recycled_rgba(&state, &mut staging_cache);
                }
                let decoded_frame = sample_to_decoded_frame(
                    &sample,
                    opened.out_w,
                    opened.out_h,
                    opened.stride,
                    opened.hw_d3d11.as_ref(),
                    want_shared_gpu,
                    &mut shared_gpu_ring,
                    &mut staging_cache,
                );
                if want_shared_gpu {
                    sync_disabled_shared_gpu_state(&state, &shared_gpu_ring);
                }
                if let Some(decoded) = decoded_frame {
                    publish_decoded_frame(&state, &wake, pts_secs, decoded);
                    last_published_pts = pts_secs;
                }
            }
        } else if Some(actual_stream) == audio_stream_idx
            && (playback_speed - 1.0).abs() <= 0.02
            && let Some(ref mut out) = audio_out
            && read_sample_contiguous_bytes_into(&sample, &mut pcm_buf)
        {
            let pcm = pcm_buf.as_slice();
            if let Some(ref mix_cfg) = live_mix_config {
                if mix_cfg.master.bypass_original {
                    // Instant A/B bypass: audition untouched Track 0 (`MasterMix`) while keeping
                    // the master L/R VU meters alive for accurate loudness comparison.
                    out.write_pcm_i16(pcm, volume, muted);
                    let mut pk_l = 0.0_f32;
                    let mut pk_r = 0.0_f32;
                    for frame in pcm.as_chunks::<4>().0 {
                        let l =
                            (f32::from(i16::from_le_bytes([frame[0], frame[1]])) / 32768.0).abs();
                        let r =
                            (f32::from(i16::from_le_bytes([frame[2], frame[3]])) / 32768.0).abs();
                        pk_l = pk_l.max(l);
                        pk_r = pk_r.max(r);
                    }
                    let to_db = |v: f32| if v <= 1e-6 { -120.0 } else { 20.0 * v.log10() };
                    let mut g = state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    g.live_mix_meters = LiveMixMeterSnapshot {
                        tracks: Vec::new(),
                        master_left_db: to_db(pk_l),
                        master_right_db: to_db(pk_r),
                        limiter_gr_db: 0.0,
                        duck_atten_db: 0.0,
                        loading: matches!(mix_cache, LiveMixCache::Loading(_)),
                    };
                } else {
                    // If user has custom mutes/solos/levels/FX active while stem decode finishes,
                    // wait briefly so a muted track never leaks unmuted Track 0 audio on start.
                    let has_custom_edits = mix_cfg.has_custom_edits();
                    if let LiveMixCache::Loading(ref rx) = mix_cache
                        && (has_custom_edits || mix_cursor.is_none())
                    {
                        match rx.recv_timeout(Duration::from_millis(2_000)) {
                            Ok(Ok(stems)) => {
                                mix_cache = LiveMixCache::Ready(stems);
                                mix_cursor = None;
                            }
                            Ok(Err(err)) => {
                                warn!(error = %err, "live multi-track mix decode failed; keeping default audio");
                                mix_cache = LiveMixCache::Failed;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                                mix_cache = LiveMixCache::Failed;
                            }
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        }
                    }
                    if let LiveMixCache::Ready(ref mut stems) = mix_cache {
                        let n_frames = pcm.len() / (usize::from(PLAYER_AUDIO_CH) * 2);
                        if n_frames > 0 {
                            let ts_frame = ((ts_hns.max(0) as f64 / (HNS_PER_SECOND as f64))
                                * f64::from(PLAYER_AUDIO_SR))
                            .round() as usize;
                            let start_frame = match mix_cursor {
                                Some(cur) if cur.abs_diff(ts_frame) <= 1_920 => cur,
                                _ => ts_frame,
                            };
                            mix_cursor = Some(start_frame + n_frames);
                            mix_f32_buf.resize(n_frames, [0.0, 0.0]);
                            let meters = stems.render_block_with_config(
                                start_frame,
                                mix_cfg,
                                volume,
                                muted,
                                &mut mix_f32_buf,
                            );
                            out.write_stereo_f32(&mix_f32_buf);
                            let mut g = state
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            g.live_mix_meters = meters;
                        }
                    } else {
                        out.write_pcm_i16(pcm, volume, muted);
                    }
                }
            } else {
                out.write_pcm_i16(pcm, volume, muted);
            }
        }
    }
}

struct OpenedPlayerReader {
    reader: IMFSourceReader,
    /// Keeps the D3D11 hardware decode device & DXGI device manager alive as long as `reader`.
    hw_d3d11: Option<D3d11Context>,
    _hw_dxgi_mgr: Option<IMFDXGIDeviceManager>,
    video_stream_idx: u32,
    audio_stream_idx: Option<u32>,
    native_w: u32,
    native_h: u32,
    out_w: u32,
    out_h: u32,
    stride: i32,
    duration_secs: f64,
}

#[derive(Default)]
struct PreviewConvertScratch {
    x_map_dims: (u32, u32),
    x_map: Vec<usize>,
    rgba_buf: Vec<u8>,
}

#[derive(Default)]
struct DxvaStagingCache {
    tex: Option<(ID3D11Texture2D, u32, u32)>,
    scratch: PreviewConvertScratch,
}

fn refill_recycled_rgba(state: &Arc<Mutex<SharedPlayerState>>, cache: &mut DxvaStagingCache) {
    if cache.scratch.rgba_buf.capacity() == 0 {
        let mut g = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(buf) = g.recycled_rgba.take() {
            cache.scratch.rgba_buf = buf;
        }
    }
}

fn init_dxva_device_manager() -> Option<(D3d11Context, IMFDXGIDeviceManager)> {
    let d3d11 = D3d11Context::new_for_monitor(None).ok()?;
    let mut reset_token = 0_u32;
    let mut mgr_opt: Option<IMFDXGIDeviceManager> = None;
    unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut mgr_opt) }.ok()?;
    let mgr = mgr_opt?;
    unsafe { mgr.ResetDevice(d3d11.device(), reset_token) }.ok()?;
    Some((d3d11, mgr))
}

enum DecodedPlayerFrame {
    SharedGpu(SharedGpuTextureFrame),
    CpuRgba(PreviewImage),
}

struct SharedGpuSlot {
    tex: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    resource_id: u64,
    shared_handle: usize,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    timeout_strikes: u8,
}

const SHARED_GPU_RING_SLOTS: usize = 3;
/// Consecutive keyed-mutex or shared-resource failures before disabling zero-copy shared GPU
/// output for the remainder of this playback session and staying on native-resolution CPU RGBA.
const SHARED_GPU_MAX_CONSECUTIVE_FAILURES: u32 = 2;
/// Number of `WAIT_TIMEOUT` occurrences on the same slot before retiring that slot so a leaked
/// consumer lock can never wedge a ring entry on future wraps.
const SHARED_GPU_SLOT_MAX_TIMEOUT_STRIKES: u8 = 2;

fn create_shared_gpu_slot(
    d3d11: &D3d11Context,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Option<SharedGpuSlot> {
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
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
    };
    let mut tex_opt: Option<ID3D11Texture2D> = None;
    unsafe {
        d3d11
            .device()
            .CreateTexture2D(&desc, None, Some(&mut tex_opt))
    }
    .ok()?;
    let tex = tex_opt?;
    let dxgi_res: IDXGIResource = tex.cast().ok()?;
    let handle = unsafe { dxgi_res.GetSharedHandle() }.ok()?;
    if handle.is_invalid() || handle.0.is_null() {
        return None;
    }
    let mutex: IDXGIKeyedMutex = tex.cast().ok()?;
    Some(SharedGpuSlot {
        tex,
        mutex,
        resource_id: next_shared_gpu_id(),
        shared_handle: handle.0 as usize,
        width,
        height,
        format,
        timeout_strikes: 0,
    })
}

fn sync_disabled_shared_gpu_state(
    state: &Arc<Mutex<SharedPlayerState>>,
    shared_gpu_ring: &DxvaSharedGpuRing,
) {
    if shared_gpu_ring.is_disabled() {
        let mut g = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.shared_gpu_enabled {
            g.shared_gpu_enabled = false;
            g.latest_shared_gpu = None;
        }
    }
}

struct DxvaSharedGpuRing {
    session_id: u64,
    slots: [Option<SharedGpuSlot>; SHARED_GPU_RING_SLOTS],
    /// Keeps replaced or retired slots alive until session drop so an in-flight UI
    /// `OpenSharedResource` never races with a mid-stream resolution change or slot retirement.
    retired: Vec<SharedGpuSlot>,
    next_slot: usize,
    generation: u64,
    consecutive_failures: u32,
    disabled: bool,
}

impl DxvaSharedGpuRing {
    fn new() -> Self {
        Self {
            session_id: next_shared_gpu_id(),
            slots: [None, None, None],
            retired: Vec::new(),
            next_slot: 0,
            generation: 0,
            consecutive_failures: 0,
            disabled: false,
        }
    }

    fn is_disabled(&self) -> bool {
        self.disabled
    }

    fn push_retired(&mut self, old: SharedGpuSlot) {
        if self.retired.len() >= 6 {
            self.retired.remove(0);
        }
        self.retired.push(old);
    }

    fn retire_slot(&mut self, slot_idx: usize) {
        if let Some(old) = self.slots[slot_idx].take() {
            self.push_retired(old);
        }
    }

    fn record_failure(&mut self, slot_idx: usize, retire_slot: bool, fatal: bool) {
        if retire_slot {
            self.retire_slot(slot_idx);
        }
        self.next_slot = (slot_idx + 1) % SHARED_GPU_RING_SLOTS;
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if fatal || self.consecutive_failures >= SHARED_GPU_MAX_CONSECUTIVE_FAILURES {
            self.disabled = true;
        }
    }

    fn copy_sample(
        &mut self,
        sample: &IMFSample,
        fallback_w: u32,
        fallback_h: u32,
        d3d11: &D3d11Context,
    ) -> Option<SharedGpuTextureFrame> {
        if self.disabled {
            return None;
        }
        let media_buf = unsafe { sample.GetBufferByIndex(0) }.ok()?;
        let dxgi_buf: IMFDXGIBuffer = media_buf.cast().ok()?;
        let mut src_tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            dxgi_buf.GetResource(
                &ID3D11Texture2D::IID,
                (&mut src_tex_opt as *mut Option<ID3D11Texture2D>).cast(),
            )
        }
        .ok()?;
        let src_tex = src_tex_opt?;
        let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
        self.copy_texture_with_sync(
            &src_tex,
            subresource,
            fallback_w,
            fallback_h,
            d3d11,
            |mutex| acquire_keyed_mutex(mutex, 0, 50),
            |mutex| release_keyed_mutex(mutex, 0),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn copy_texture_with_sync<FAcq, FRel>(
        &mut self,
        src_tex: &ID3D11Texture2D,
        subresource: u32,
        fallback_w: u32,
        fallback_h: u32,
        d3d11: &D3d11Context,
        acquire_fn: FAcq,
        release_fn: FRel,
    ) -> Option<SharedGpuTextureFrame>
    where
        FAcq: FnOnce(&IDXGIKeyedMutex) -> KeyedMutexAcquire,
        FRel: FnOnce(&IDXGIKeyedMutex) -> Result<(), HRESULT>,
    {
        if self.disabled {
            return None;
        }

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut src_desc) };
        if src_desc.Width == 0 || src_desc.Height == 0 {
            return None;
        }
        if src_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && src_desc.Format != DXGI_FORMAT_B8G8R8X8_UNORM
        {
            return None;
        }
        let eff_w = if fallback_w > 0 {
            fallback_w.min(src_desc.Width)
        } else {
            src_desc.Width
        };
        let eff_h = if fallback_h > 0 {
            fallback_h.min(src_desc.Height)
        } else {
            src_desc.Height
        };

        let slot_idx = self.next_slot % SHARED_GPU_RING_SLOTS;
        let need_new = match self.slots[slot_idx].as_ref() {
            Some(s) => s.width != eff_w || s.height != eff_h || s.format != src_desc.Format,
            None => true,
        };
        if need_new {
            let Some(new_slot) = create_shared_gpu_slot(d3d11, eff_w, eff_h, src_desc.Format)
            else {
                warn!(
                    slot_idx,
                    width = eff_w,
                    height = eff_h,
                    "failed to allocate DXGI shared keyed-mutex slot; falling back to CPU frame"
                );
                self.record_failure(slot_idx, true, false);
                return None;
            };
            if let Some(old) = self.slots[slot_idx].replace(new_slot) {
                self.push_retired(old);
            }
        }

        // Key 0 is the steady ready state; acquire with strict `S_OK` verification, GPU-copy exact
        // active rect, and strictly verify `ReleaseSync(0) == S_OK` before publishing the frame.
        let (acquire_res, resource_id) = {
            let slot = self.slots[slot_idx].as_ref()?;
            (acquire_fn(&slot.mutex), slot.resource_id)
        };
        match acquire_res {
            KeyedMutexAcquire::Acquired => {}
            KeyedMutexAcquire::Timeout => {
                let strikes = {
                    let slot = self.slots[slot_idx].as_mut()?;
                    slot.timeout_strikes = slot.timeout_strikes.saturating_add(1);
                    slot.timeout_strikes
                };
                let retire = strikes >= SHARED_GPU_SLOT_MAX_TIMEOUT_STRIKES;
                warn!(
                    slot_idx,
                    resource_id,
                    strikes,
                    retire,
                    "shared GPU producer AcquireSync(0) timed out; falling back to CPU frame"
                );
                self.record_failure(slot_idx, retire, false);
                return None;
            }
            KeyedMutexAcquire::Abandoned => {
                warn!(
                    slot_idx,
                    resource_id,
                    "shared GPU producer AcquireSync(0) returned WAIT_ABANDONED; retiring slot and falling back to CPU frame"
                );
                self.record_failure(slot_idx, true, false);
                return None;
            }
            KeyedMutexAcquire::Error(hr) => {
                warn!(
                    slot_idx,
                    resource_id,
                    hr = ?hr,
                    "shared GPU producer AcquireSync(0) failed; retiring slot and falling back to CPU frame"
                );
                self.record_failure(slot_idx, true, is_dxgi_device_lost(hr));
                return None;
            }
        }

        let copy_box = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: eff_w,
            bottom: eff_h,
            back: 1,
        };
        let (release_res, shared_handle) = {
            let slot = self.slots[slot_idx].as_ref()?;
            unsafe {
                d3d11.immediate_context().CopySubresourceRegion(
                    &slot.tex,
                    0,
                    0,
                    0,
                    0,
                    src_tex,
                    subresource,
                    Some(&copy_box),
                );
            }
            (release_fn(&slot.mutex), slot.shared_handle)
        };

        if let Err(hr) = release_res {
            warn!(
                slot_idx,
                resource_id,
                hr = ?hr,
                "shared GPU producer ReleaseSync(0) failed; retiring poisoned slot without publishing"
            );
            self.record_failure(slot_idx, true, is_dxgi_device_lost(hr));
            return None;
        }

        if let Some(slot) = self.slots[slot_idx].as_mut() {
            slot.timeout_strikes = 0;
        }
        self.consecutive_failures = 0;
        self.next_slot = (slot_idx + 1) % SHARED_GPU_RING_SLOTS;
        self.generation = self.generation.wrapping_add(1);
        Some(SharedGpuTextureFrame {
            session_id: self.session_id,
            resource_id,
            shared_handle,
            width: eff_w,
            height: eff_h,
            generation: self.generation,
        })
    }
}

fn compute_preview_dims_with_cap(w: u32, h: u32, max_width: u32) -> (u32, u32) {
    if w <= max_width || w == 0 || h == 0 {
        return (w, h);
    }
    let scale = (max_width as f64) / (w as f64);
    let dst_w = max_width & !1;
    let dst_h = (((h as f64 * scale).round() as u32).max(2) + 1) & !1;
    (dst_w, dst_h)
}

fn compute_preview_dims(w: u32, h: u32) -> (u32, u32) {
    compute_preview_dims_with_cap(w, h, MAX_PREVIEW_WIDTH)
}

fn publish_decoded_frame(
    state: &Arc<Mutex<SharedPlayerState>>,
    wake: &Option<UiWakeFn>,
    pts_secs: f64,
    frame: DecodedPlayerFrame,
) {
    {
        let mut g = state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let clamped = pts_secs.clamp(0.0, g.duration_secs.max(pts_secs));
        g.position_secs = clamped;
        g.latest_frame_pts_secs = clamped;
        match frame {
            DecodedPlayerFrame::SharedGpu(gpu) => {
                g.latest_shared_gpu = Some(gpu);
                if let Some(dropped) = g.latest_frame.take()
                    && dropped.rgba.capacity() <= MAX_RECYCLED_RGBA_BYTES
                {
                    g.recycled_rgba = Some(dropped.rgba);
                }
            }
            DecodedPlayerFrame::CpuRgba(img) => {
                g.latest_shared_gpu = None;
                if let Some(dropped) = g.latest_frame.replace(img)
                    && dropped.rgba.capacity() <= MAX_RECYCLED_RGBA_BYTES
                {
                    g.recycled_rgba = Some(dropped.rgba);
                }
            }
        }
        g.frame_seq = g.frame_seq.wrapping_add(1);
    }
    if let Some(cb) = wake {
        cb();
    }
}

fn open_source_reader(path: &Path) -> Result<OpenedPlayerReader, String> {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy();
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
    let wide: Vec<u16> = OsStr::new(clean).encode_wide().chain(Some(0)).collect();

    // Prefer Hardware DXVA/D3D11 NVDEC decoding + GPU NV12->RGB32 + GPU downscaling (~1-2% CPU!).
    if let Some((d3d11, dxgi_mgr)) = init_dxva_device_manager() {
        match open_source_reader_inner(&wide, Some((d3d11, dxgi_mgr))) {
            Ok(opened) => {
                info!(
                    native = format_args!("{}x{}", opened.native_w, opened.native_h),
                    preview = format_args!("{}x{}", opened.out_w, opened.out_h),
                    "opened clip player with DXVA/D3D11 hardware video decode"
                );
                return Ok(opened);
            }
            Err(err) => {
                debug!(
                    error = %err,
                    "DXVA hardware clip player setup fell back to standard MF video processing"
                );
            }
        }
    }

    open_source_reader_inner(&wide, None)
}

fn open_source_reader_inner(
    wide_path: &[u16],
    hw: Option<(D3d11Context, IMFDXGIDeviceManager)>,
) -> Result<OpenedPlayerReader, String> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    let cap = if hw.is_some() { 3 } else { 1 };
    unsafe { MFCreateAttributes(&mut attrs_opt, cap) }
        .map_err(|e| format!("MFCreateAttributes(player): {e}"))?;
    let attrs = attrs_opt.ok_or_else(|| "null IMFAttributes".to_string())?;
    let use_hw = hw.is_some();
    if let Some((_, ref dxgi_mgr)) = hw {
        unsafe {
            let _ = attrs.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, dxgi_mgr);
            let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
        }
    } else {
        unsafe {
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        }
    }

    let reader = unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide_path.as_ptr()), &attrs) }
        .map_err(|e| format!("MFCreateSourceReaderFromURL failed: {e}"))?;

    // Discover concrete stream indices BEFORE modifying selections. Microsoft's MP4 Media Source
    // (`mfmp4srcsnk.dll`) reverses the `moov` `trak` list, placing MP4 Track 0 (Video) last and
    // MP4 Audio Track 0 (`MasterMix` / `SystemSound`) at the last audio index (`audio_indices.last()`),
    // while `MF_SOURCE_READER_FIRST_AUDIO_STREAM` points to `stream[0]` (`Microphone`).
    let (actual_video_idx, primary_audio_idx) = discover_primary_streams(&reader)?;

    // Explicitly deselect every stream first so secondary audio tracks never leak into `ANY_STREAM`.
    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
    }

    let (native_w, native_h) = read_native_video_size(&reader, actual_video_idx).unwrap_or((0, 0));
    let (target_w, target_h) = compute_preview_dims_with_cap(
        native_w,
        native_h,
        if use_hw {
            MAX_HW_PREVIEW_WIDTH
        } else {
            MAX_PREVIEW_WIDTH
        },
    );

    // Configure video stream -> RGB32 (hardware DXVA NVDEC + GPU NV12->RGB32 + GPU scaling when active).
    let mut configured = false;
    if use_hw
        && target_w > 0
        && target_h > 0
        && target_w < native_w
        && let Ok(scaled_mt) = unsafe { MFCreateMediaType() }
    {
        let packed = ((target_w as u64) << 32) | (target_h as u64);
        let set_res = unsafe {
            scaled_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|()| scaled_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32))
                .and_then(|()| scaled_mt.SetUINT64(&MF_MT_FRAME_SIZE, packed))
                .and_then(|()| reader.SetCurrentMediaType(actual_video_idx, None, &scaled_mt))
        };
        if set_res.is_ok() {
            configured = true;
        }
    }
    if !configured {
        let video_mt = unsafe { MFCreateMediaType() }
            .map_err(|e| format!("MFCreateMediaType(video RGB32): {e}"))?;
        unsafe {
            video_mt
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|()| video_mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32))
                .map_err(|e| format!("IMFMediaType::SetGUID(RGB32): {e}"))?;
            reader
                .SetCurrentMediaType(actual_video_idx, None, &video_mt)
                .map_err(|e| format!("IMFSourceReader::SetCurrentMediaType(RGB32): {e}"))?;
        }
    }
    unsafe {
        reader
            .SetStreamSelection(actual_video_idx, true)
            .map_err(|e| format!("SetStreamSelection(video): {e}"))?;
    }

    let (out_w, out_h, stride) = read_video_format_metrics(&reader, actual_video_idx)?;
    let (final_native_w, final_native_h) = if native_w > 0 && native_h > 0 {
        (native_w, native_h)
    } else {
        (out_w, out_h)
    };

    // Configure ONLY the primary audio stream (`MasterMix` / `SystemSound`) -> 16-bit 48 kHz PCM.
    let audio_stream_idx =
        primary_audio_idx.filter(|&aud_idx| configure_pcm_audio_stream(&reader, aud_idx).is_ok());

    let duration_secs = read_duration_secs(&reader).unwrap_or(0.0);
    let (hw_d3d11, _hw_dxgi_mgr) = match hw {
        Some((d, m)) => (Some(d), Some(m)),
        None => (None, None),
    };

    Ok(OpenedPlayerReader {
        reader,
        hw_d3d11,
        _hw_dxgi_mgr,
        video_stream_idx: actual_video_idx,
        audio_stream_idx,
        native_w: final_native_w,
        native_h: final_native_h,
        out_w,
        out_h,
        stride,
        duration_secs,
    })
}

fn discover_primary_streams(reader: &IMFSourceReader) -> Result<(u32, Option<u32>), String> {
    let mut video_indices: Vec<u32> = Vec::new();
    let mut audio_indices: Vec<u32> = Vec::new();
    let mut mf_default_audio: Option<u32> = None;

    for idx in 0..32_u32 {
        let Ok(mt) = (unsafe { reader.GetNativeMediaType(idx, 0) }) else {
            break;
        };
        let Ok(major) = (unsafe { mt.GetGUID(&MF_MT_MAJOR_TYPE) }) else {
            continue;
        };
        if major == MFMediaType_Video {
            video_indices.push(idx);
        } else if major == MFMediaType_Audio {
            audio_indices.push(idx);
            if mf_default_audio.is_none()
                && unsafe { reader.GetStreamSelection(idx) }.is_ok_and(|b| b.as_bool())
            {
                mf_default_audio = Some(idx);
            }
        }
    }

    let video_idx = video_indices
        .first()
        .copied()
        .ok_or_else(|| "no video stream found in clip".to_string())?;

    let audio_idx = if audio_indices.len() <= 1 {
        audio_indices.first().copied()
    } else if audio_indices
        .last()
        .is_some_and(|&last_a| video_idx > last_a)
    {
        // Microsoft's MP4 Media Source reverses `moov` track order (video last, audio Track 0
        // `MasterMix` immediately preceding video). Picking `audio_indices.last()` selects
        // `MasterMix` / `SystemSound` reliably on both new clips and earlier multi-track clips.
        audio_indices.last().copied()
    } else {
        mf_default_audio.or_else(|| audio_indices.first().copied())
    };

    Ok((video_idx, audio_idx))
}

fn read_native_video_size(reader: &IMFSourceReader, stream_idx: u32) -> Option<(u32, u32)> {
    let mt = unsafe { reader.GetNativeMediaType(stream_idx, 0) }.ok()?;
    let packed = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let w = (packed >> 32) as u32;
    let h = (packed & 0xFFFF_FFFF) as u32;
    (w > 0 && h > 0).then_some((w, h))
}

fn configure_pcm_audio_stream(reader: &IMFSourceReader, aud_idx: u32) -> Result<(), String> {
    let mt: IMFMediaType =
        unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType(PCM): {e}"))?;
    let block_align = u32::from(PLAYER_AUDIO_CH) * 2;
    unsafe {
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
            .and_then(|()| mt.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, PLAYER_AUDIO_SR))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(PLAYER_AUDIO_CH)))
            .and_then(|()| mt.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align))
            .and_then(|()| {
                mt.SetUINT32(
                    &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                    PLAYER_AUDIO_SR * block_align,
                )
            })
            .map_err(|e| format!("Set audio PCM media type attrs: {e}"))?;
        reader
            .SetCurrentMediaType(aud_idx, None, &mt)
            .map_err(|e| format!("SetCurrentMediaType(PCM): {e}"))?;
        reader
            .SetStreamSelection(aud_idx, true)
            .map_err(|e| format!("SetStreamSelection(audio): {e}"))?;
    }
    Ok(())
}

fn read_video_format_metrics(
    reader: &IMFSourceReader,
    stream_idx: u32,
) -> Result<(u32, u32, i32), String> {
    let cur = unsafe { reader.GetCurrentMediaType(stream_idx) }
        .map_err(|e| format!("GetCurrentMediaType(video): {e}"))?;
    let packed = unsafe { cur.GetUINT64(&MF_MT_FRAME_SIZE) }
        .map_err(|e| format!("GetUINT64(MF_MT_FRAME_SIZE): {e}"))?;
    let w = (packed >> 32) as u32;
    let h = (packed & 0xFFFF_FFFF) as u32;
    let default_stride = unsafe { cur.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
        .map(|v| v as i32)
        .unwrap_or((w * 4) as i32);
    Ok((w, h, default_stride))
}

fn read_duration_secs(reader: &IMFSourceReader) -> Option<f64> {
    let mut pv = unsafe {
        reader.GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
    }
    .ok()?;
    let hns = unsafe {
        let vt = pv.Anonymous.Anonymous.vt;
        if vt == VT_UI8 {
            Some(pv.Anonymous.Anonymous.Anonymous.uhVal as i64)
        } else if vt == VT_I8 {
            Some(pv.Anonymous.Anonymous.Anonymous.hVal)
        } else {
            None
        }
    };
    unsafe {
        let _ = PropVariantClear(&mut pv);
    }
    hns.filter(|&v| v > 0)
        .map(|v| (v as f64) / (HNS_PER_SECOND as f64))
}

/// Decode forward on the video stream from the seek keyframe until reaching `target_hns`,
/// converting ONLY the landed frame to RGBA so scrubbing inside a 2-second 60–160 FPS GOP is
/// both fast and frame-accurate.
#[allow(clippy::too_many_arguments)]
fn decode_video_frame_at_or_after(
    reader: &IMFSourceReader,
    video_stream_idx: u32,
    target_hns: i64,
    width: u32,
    height: u32,
    stride: i32,
    hw_d3d11: Option<&D3d11Context>,
    want_shared_gpu: bool,
    shared_gpu_ring: &mut DxvaSharedGpuRing,
    staging_cache: &mut DxvaStagingCache,
) -> Result<Option<(f64, DecodedPlayerFrame)>, String> {
    let mut last_sample: Option<(i64, IMFSample)> = None;
    let tolerance_hns = 80_000_i64; // 8 ms (~half a 60 FPS frame for frame-accurate scrubbing)
    for _ in 0..400 {
        let mut flags = 0_u32;
        let mut ts_hns = 0_i64;
        let mut sample_opt: Option<IMFSample> = None;
        unsafe {
            reader.ReadSample(
                video_stream_idx,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts_hns),
                Some(&mut sample_opt),
            )
        }
        .map_err(|e| format!("ReadSample(seek): {e}"))?;

        if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            continue;
        };
        let reached = target_hns <= 0 || ts_hns + tolerance_hns >= target_hns;
        last_sample = Some((ts_hns, sample));
        if reached {
            break;
        }
    }
    let Some((ts_hns, sample)) = last_sample else {
        return Ok(None);
    };
    let Some(decoded) = sample_to_decoded_frame(
        &sample,
        width,
        height,
        stride,
        hw_d3d11,
        want_shared_gpu,
        shared_gpu_ring,
        staging_cache,
    ) else {
        return Ok(None);
    };
    let pts_s = (ts_hns.max(0) as f64) / (HNS_PER_SECOND as f64);
    Ok(Some((pts_s, decoded)))
}

/// Discard stale post-keyframe audio packets before `landed_video_hns` after a seek so resumed
/// playback starts with audio and video tightly synchronized to the exact landed frame PTS.
fn drain_audio_stream_to_pts(
    reader: &IMFSourceReader,
    audio_stream_idx: u32,
    landed_video_hns: i64,
) {
    if landed_video_hns <= 0 {
        return;
    }
    let tolerance_hns = 250_000_i64; // 25 ms (roughly one 21.3 ms 48 kHz AAC frame)
    for _ in 0..320 {
        let mut flags = 0_u32;
        let mut ts_hns = 0_i64;
        let mut sample_opt: Option<IMFSample> = None;
        let res = unsafe {
            reader.ReadSample(
                audio_stream_idx,
                0,
                None,
                Some(&mut flags),
                Some(&mut ts_hns),
                Some(&mut sample_opt),
            )
        };
        if res.is_err() || (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
            break;
        }
        if ts_hns + tolerance_hns >= landed_video_hns {
            break;
        }
    }
}

/// Convert a decoded Media Foundation RGB32 sample either to a zero-copy DXGI shared GPU texture
/// (`want_shared_gpu == true` with hardware DXVA decode) or to an RGBA [`PreviewImage`] fallback.
#[allow(clippy::too_many_arguments)]
fn sample_to_decoded_frame(
    sample: &IMFSample,
    width: u32,
    height: u32,
    stride: i32,
    hw_d3d11: Option<&D3d11Context>,
    want_shared_gpu: bool,
    shared_gpu_ring: &mut DxvaSharedGpuRing,
    staging_cache: &mut DxvaStagingCache,
) -> Option<DecodedPlayerFrame> {
    if want_shared_gpu
        && let Some(d3d11) = hw_d3d11
        && let Some(gpu) = shared_gpu_ring.copy_sample(sample, width, height, d3d11)
    {
        return Some(DecodedPlayerFrame::SharedGpu(gpu));
    }
    sample_to_preview(sample, width, height, stride, hw_d3d11, staging_cache)
        .map(DecodedPlayerFrame::CpuRgba)
}

/// Convert a decoded Media Foundation RGB32 sample to an RGBA [`PreviewImage`].
/// Uses a single cached `D3D11_USAGE_STAGING` texture when the sample is GPU-backed (`IMFDXGIBuffer`)
/// to avoid per-frame MF staging allocations, falling back cleanly to `ConvertToContiguousBuffer`.
fn sample_to_preview(
    sample: &IMFSample,
    width: u32,
    height: u32,
    stride: i32,
    hw_d3d11: Option<&D3d11Context>,
    staging_cache: &mut DxvaStagingCache,
) -> Option<PreviewImage> {
    if let Some(d3d11) = hw_d3d11
        && let Some(img) =
            sample_dxgi_texture_to_preview(sample, width, height, d3d11, staging_cache)
    {
        return Some(img);
    }
    sample_rgb32_to_preview(sample, width, height, stride, staging_cache)
}

fn sample_dxgi_texture_to_preview(
    sample: &IMFSample,
    fallback_w: u32,
    fallback_h: u32,
    d3d11: &D3d11Context,
    cache: &mut DxvaStagingCache,
) -> Option<PreviewImage> {
    let media_buf = unsafe { sample.GetBufferByIndex(0) }.ok()?;
    let dxgi_buf: IMFDXGIBuffer = media_buf.cast().ok()?;
    let mut src_tex_opt: Option<ID3D11Texture2D> = None;
    unsafe {
        dxgi_buf.GetResource(
            &ID3D11Texture2D::IID,
            (&mut src_tex_opt as *mut Option<ID3D11Texture2D>).cast(),
        )
    }
    .ok()?;
    let src_tex = src_tex_opt?;
    let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);

    let mut src_desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { src_tex.GetDesc(&mut src_desc) };
    let tex_w = src_desc.Width;
    let tex_h = src_desc.Height;
    if tex_w == 0 || tex_h == 0 {
        return None;
    }
    let eff_w = if fallback_w > 0 {
        fallback_w.min(tex_w)
    } else {
        tex_w
    };
    let eff_h = if fallback_h > 0 {
        fallback_h.min(tex_h)
    } else {
        tex_h
    };

    let need_new = match cache.tex {
        Some((_, cw, ch)) => cw != tex_w || ch != tex_h,
        None => true,
    };
    if need_new {
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: tex_w,
            Height: tex_h,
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
        let mut st_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&staging_desc, None, Some(&mut st_opt))
        }
        .ok()?;
        cache.tex = Some((st_opt?, tex_w, tex_h));
    }
    let (staging, _, _) = cache.tex.as_ref()?;
    unsafe {
        d3d11.immediate_context().CopySubresourceRegion(
            staging,
            0,
            0,
            0,
            0,
            &src_tex,
            subresource,
            None,
        );
    }

    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        d3d11
            .immediate_context()
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
    }
    .ok()?;
    if mapped.pData.is_null() {
        unsafe { d3d11.immediate_context().Unmap(staging, 0) };
        return None;
    }

    let row_pitch = mapped.RowPitch as usize;
    let total_bytes = row_pitch.saturating_mul(eff_h as usize);
    let src_bytes = unsafe { std::slice::from_raw_parts(mapped.pData.cast::<u8>(), total_bytes) };
    let img = bgra_buffer_to_preview_with_scratch(
        src_bytes,
        eff_w,
        eff_h,
        row_pitch,
        false,
        &mut cache.scratch,
    );
    unsafe { d3d11.immediate_context().Unmap(staging, 0) };
    Some(img)
}

fn bgra_buffer_to_preview_with_scratch(
    bytes: &[u8],
    width: u32,
    height: u32,
    abs_stride: usize,
    bottom_up: bool,
    scratch: &mut PreviewConvertScratch,
) -> PreviewImage {
    let (dst_w, dst_h) = compute_preview_dims(width, height);
    let total_bytes = (dst_w as usize) * (dst_h as usize) * 4;
    let mut rgba = std::mem::take(&mut scratch.rgba_buf);
    if rgba.len() < total_bytes {
        rgba.resize(total_bytes, 0);
    } else {
        rgba.truncate(total_bytes);
    }

    if dst_w != width
        && (scratch.x_map_dims != (width, dst_w) || scratch.x_map.len() != dst_w as usize)
    {
        scratch.x_map.clear();
        scratch.x_map.reserve(dst_w as usize);
        for dx in 0..dst_w as usize {
            let sx = (dx * (width as usize)) / (dst_w as usize);
            scratch.x_map.push(sx * 4);
        }
        scratch.x_map_dims = (width, dst_w);
    }

    let dst_row_bytes = (dst_w as usize) * 4;
    let src_row_bytes = (width as usize) * 4;
    for dy in 0..dst_h as usize {
        let sy_logical = (dy * (height as usize)) / (dst_h as usize);
        let sy = if bottom_up {
            (height as usize - 1).saturating_sub(sy_logical)
        } else {
            sy_logical
        };
        let row = &bytes[sy * abs_stride..sy * abs_stride + src_row_bytes];
        let dst_row = &mut rgba[dy * dst_row_bytes..(dy + 1) * dst_row_bytes];
        if dst_w == width {
            for (s, d) in row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
        } else {
            for (&sx_off, d) in scratch
                .x_map
                .iter()
                .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
            {
                let s = &row[sx_off..sx_off + 4];
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
        }
    }
    PreviewImage {
        width: dst_w,
        height: dst_h,
        rgba,
    }
}

fn read_sample_contiguous_bytes_into(sample: &IMFSample, out: &mut Vec<u8>) -> bool {
    out.clear();
    let Ok(buf) = (unsafe { sample.ConvertToContiguousBuffer() }) else {
        return false;
    };
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut len = 0_u32;
    if unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }.is_err() {
        return false;
    }
    if !ptr.is_null() && len > 0 {
        let slice = unsafe { std::slice::from_raw_parts(ptr, len as usize) };
        out.extend_from_slice(slice);
    }
    unsafe {
        let _ = buf.Unlock();
    }
    !out.is_empty()
}

#[cfg(test)]
fn read_sample_contiguous_bytes(sample: &IMFSample) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    read_sample_contiguous_bytes_into(sample, &mut out).then_some(out)
}

fn sample_rgb32_to_preview(
    sample: &IMFSample,
    width: u32,
    height: u32,
    stride: i32,
    cache: &mut DxvaStagingCache,
) -> Option<PreviewImage> {
    if width == 0 || height == 0 {
        return None;
    }
    let buf = unsafe { sample.ConvertToContiguousBuffer() }.ok()?;
    let mut ptr: *mut u8 = std::ptr::null_mut();
    let mut len = 0_u32;
    unsafe { buf.Lock(&mut ptr, None, Some(&mut len)) }.ok()?;
    if ptr.is_null() || len == 0 {
        unsafe {
            let _ = buf.Unlock();
        }
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len as usize) };

    let abs_stride = stride.unsigned_abs().max(width * 4) as usize;
    let bottom_up = stride < 0;
    let needed = abs_stride.saturating_mul(height as usize);
    if bytes.len() < needed {
        unsafe {
            let _ = buf.Unlock();
        }
        return None;
    }

    let img = bgra_buffer_to_preview_with_scratch(
        bytes,
        width,
        height,
        abs_stride,
        bottom_up,
        &mut cache.scratch,
    );
    unsafe {
        let _ = buf.Unlock();
    }
    Some(img)
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_capture::D3d11Context;
    use replay_core::{QpcTimestamp, ReplaySettings, VideoCodec};
    use replay_encode::{HardwareVideoEncoder, VideoEncoder};
    use replay_mux::write_video_av_mp4_tracks_file;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    #[test]
    fn bgra_preview_scratch_matches_reference_and_reuses_recycled_buffer() {
        let mut scratch = PreviewConvertScratch::default();

        // 1. Native 1:1 top-down + buffer reuse across frames.
        let src_1to1 = vec![
            10, 20, 30, 0, 40, 50, 60, 0, // row 0 (BGRA)
            70, 80, 90, 0, 100, 110, 120, 0, // row 1 (BGRA)
        ];
        let img1 = bgra_buffer_to_preview_with_scratch(&src_1to1, 2, 2, 8, false, &mut scratch);
        assert_eq!((img1.width, img1.height), (2, 2));
        assert_eq!(
            img1.rgba,
            vec![
                30, 20, 10, 255, 60, 50, 40, 255, // row 0 (RGBA)
                90, 80, 70, 255, 120, 110, 100, 255, // row 1 (RGBA)
            ]
        );
        let recycled_ptr = img1.rgba.as_ptr();
        scratch.rgba_buf = img1.rgba;

        let img2 = bgra_buffer_to_preview_with_scratch(&src_1to1, 2, 2, 8, true, &mut scratch);
        assert_eq!(
            img2.rgba.as_ptr(),
            recycled_ptr,
            "same-size recycled RGBA buffer should be reused with zero reallocation"
        );
        assert_eq!(
            img2.rgba,
            vec![
                90, 80, 70, 255, 120, 110, 100, 255, // bottom-up flips row 1 first
                30, 20, 10, 255, 60, 50, 40, 255,
            ]
        );

        // 2. Downscaled path (> MAX_PREVIEW_WIDTH = 2560): verify cached x_map matches exact
        // integer formula pixel-for-pixel across rows.
        let (w, h) = (MAX_PREVIEW_WIDTH + 640, 4_u32);
        let stride = (w as usize) * 4 + 16; // include row padding
        let mut wide = vec![0_u8; stride * (h as usize)];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                wide[off] = (x & 0xFF) as u8;
                wide[off + 1] = ((x >> 4) & 0xFF) as u8;
                wide[off + 2] = (y * 50 + (x % 37)) as u8;
                wide[off + 3] = 0;
            }
        }
        let scaled = bgra_buffer_to_preview_with_scratch(&wide, w, h, stride, false, &mut scratch);
        let (dst_w, dst_h) = compute_preview_dims(w, h);
        assert_eq!((scaled.width, scaled.height), (dst_w, dst_h));
        assert_eq!(scratch.x_map_dims, (w, dst_w));
        assert_eq!(scratch.x_map.len(), dst_w as usize);
        for dy in 0..dst_h as usize {
            let sy = (dy * (h as usize)) / (dst_h as usize);
            for dx in 0..dst_w as usize {
                let sx = (dx * (w as usize)) / (dst_w as usize);
                let s = &wide[sy * stride + sx * 4..sy * stride + sx * 4 + 4];
                let d = &scaled.rgba[(dy * dst_w as usize + dx) * 4..][..4];
                assert_eq!(d, &[s[2], s[1], s[0], 255]);
            }
        }
    }

    fn encode_solid_test_h264(
        d3d11: &D3d11Context,
        w: u32,
        h: u32,
        bgra_px: [u8; 4],
    ) -> Option<(
        replay_core::VideoCodecConfig,
        Vec<replay_core::EncodedVideoPacket>,
    )> {
        let mut pixels = vec![0_u8; (w * h * 4) as usize];
        for px in pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&bgra_px);
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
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
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11
                .device()
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex_opt))
                .expect("CreateTexture2D");
        }
        let bgra = tex_opt.expect("bgra");
        let mut conv = replay_capture::GpuColorConverter::new(d3d11, w, h, 30).expect("conv");
        let settings = ReplaySettings {
            codec: VideoCodec::H264,
            fps: 30,
            bitrate_mbps: 4,
            gop_secs: 1,
            ..Default::default()
        };
        let mut enc = HardwareVideoEncoder::new(d3d11, w, h, false, &settings).ok()?;
        let dur = HNS_PER_SECOND / 30;
        let mut pkts = Vec::new();
        for i in 0..30_i64 {
            let nv12 = conv
                .convert_bgra_to_nv12_for_frame(&bgra, i as u64)
                .expect("nv12");
            enc.submit_texture(&nv12, QpcTimestamp::from_hns(i * dur), dur)
                .expect("submit");
            enc.drain_packets(&mut pkts).expect("drain");
        }
        let _ = enc.finish(&mut pkts);
        let vcfg = enc.video_codec_config()?;
        Some((vcfg, pkts))
    }

    #[test]
    fn native_clip_player_decodes_real_encoded_mp4_and_seeks() {
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        let (w, h) = (640_u32, 360_u32);
        let Some((vcfg, pkts)) = encode_solid_test_h264(&d3d11, w, h, [200, 120, 60, 255]) else {
            return;
        };
        let mp4_path = std::env::temp_dir().join(format!(
            "clipping_vid_app_player_test_{}.mp4",
            std::process::id()
        ));
        write_video_av_mp4_tracks_file(&mp4_path, &vcfg, &pkts, &[]).expect("mux");

        let session = open_native_clip_player(&mp4_path, None).expect("open native clip player");
        let snap = session.snapshot();
        assert_eq!(snap.width, w);
        assert_eq!(snap.height, h);
        assert!(snap.duration_secs >= 0.8, "duration={}", snap.duration_secs);
        let (seq, _pts, frame) = session.take_latest_frame(0).expect("frame 0 decoded");
        assert!(seq >= 1);
        assert_eq!(frame.width, w);
        assert_eq!(frame.height, h);
        assert_eq!(frame.rgba.len(), (w * h * 4) as usize);

        // Seek to 0.5s and verify a new frame arrives cleanly.
        session.seek(0.5);
        let start = Instant::now();
        let mut got_seek = false;
        while start.elapsed() < Duration::from_secs(2) {
            if let Some((seq2, _pts2, _)) = session.take_latest_frame(seq)
                && seq2 > seq
            {
                got_seek = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            got_seek,
            "seeking should decode and emit a fresh video frame"
        );

        drop(session);
        let _ = std::fs::remove_file(&mp4_path);
    }

    #[test]
    #[ignore = "requires local developer 1080p clip fixture"]
    fn dxva_hardware_player_opens_local_1080p_clip_if_present() {
        let clip = PathBuf::from(
            r"C:\Users\Jabilee\Videos\Clipping-Vid-App\wisp_20261209_223932_valorant-3k.mp4",
        );
        assert!(
            clip.is_file(),
            "missing local 1080p clip fixture: {}",
            clip.display()
        );
        let _com = ComMtaGuard::enter();
        let _mf = MfGuard::startup().expect("MFStartup");
        let opened = open_source_reader(&clip).expect("open_source_reader");
        eprintln!(
            "DXVA CHECK: hw={} native={}x{} out={}x{} stride={}",
            opened.hw_d3d11.is_some(),
            opened.native_w,
            opened.native_h,
            opened.out_w,
            opened.out_h,
            opened.stride
        );
        let mut cache = DxvaStagingCache::default();
        let mut flags = 0_u32;
        let mut ts = 0_i64;
        let mut sample_opt: Option<IMFSample> = None;
        unsafe {
            opened
                .reader
                .ReadSample(
                    opened.video_stream_idx,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample_opt),
                )
                .expect("ReadSample");
        }
        let sample = sample_opt.expect("frame 0 sample");
        let dxgi_hit = opened.hw_d3d11.as_ref().is_some_and(|d| {
            sample_dxgi_texture_to_preview(&sample, opened.out_w, opened.out_h, d, &mut cache)
                .is_some()
        });
        eprintln!("DXVA CHECK: dxgi_buf_hit={dxgi_hit}");
        assert!(
            opened.hw_d3d11.is_some(),
            "expected hardware DXVA reader on RTX GPU"
        );
        assert!(
            opened.out_w <= MAX_PREVIEW_WIDTH,
            "expected GPU-scaled preview width <= {MAX_PREVIEW_WIDTH}, got {}",
            opened.out_w
        );
    }

    #[test]
    fn seven_track_mp4_selects_master_mix_in_both_windows_mf_and_wisp_player() {
        let Ok(d3d11) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        let Some((vcfg, v_pkts)) = encode_solid_test_h264(&d3d11, 640, 360, [128, 128, 128, 128])
        else {
            return;
        };

        // Encode 1.0s loud 440 Hz tone on MasterMix / DesktopAll / Game, and pure silence on Mic.
        let encode_tone = |amp: f32| {
            let mut aenc = replay_encode::NativeAacEncoder::new(48_000, 2, 192).expect("aac");
            let acfg = aenc.codec_config();
            let mut pkts = Vec::new();
            let frame_hns = (1024 * HNS_PER_SECOND) / 48_000;
            let mut pcm = Vec::with_capacity(1024 * 4);
            for f in 0..47_i64 {
                pcm.clear();
                for s in 0..1024_usize {
                    let t = (f as usize * 1024 + s) as f32 / 48_000.0;
                    let v = ((2.0 * std::f32::consts::PI * 440.0 * t).sin() * amp * 32767.0) as i16;
                    pcm.extend_from_slice(&v.to_le_bytes());
                    pcm.extend_from_slice(&v.to_le_bytes());
                }
                aenc.encode_pcm(
                    &pcm,
                    QpcTimestamp::from_hns(f * frame_hns),
                    frame_hns,
                    &mut pkts,
                )
                .expect("encode_pcm");
            }
            aenc.finish(&mut pkts).expect("finish");
            (acfg, pkts)
        };
        let (acfg, loud_pkts) = encode_tone(0.45);
        let (_, silent_pkts) = encode_tone(0.0);

        let mp4_path = std::env::temp_dir().join(format!(
            "wisp_7t_mf_default_test_{}.mp4",
            std::process::id()
        ));
        write_video_av_mp4_tracks_file(
            &mp4_path,
            &vcfg,
            &v_pkts,
            &[
                replay_mux::NamedAudioTrackInput {
                    label: "MasterMix",
                    config: &acfg,
                    packets: &loud_pkts,
                },
                replay_mux::NamedAudioTrackInput {
                    label: "DesktopAll",
                    config: &acfg,
                    packets: &loud_pkts,
                },
                replay_mux::NamedAudioTrackInput {
                    label: "Game",
                    config: &acfg,
                    packets: &loud_pkts,
                },
                replay_mux::NamedAudioTrackInput {
                    label: "VoiceChat",
                    config: &acfg,
                    packets: &silent_pkts,
                },
                replay_mux::NamedAudioTrackInput {
                    label: "Browsers",
                    config: &acfg,
                    packets: &silent_pkts,
                },
                replay_mux::NamedAudioTrackInput {
                    label: "Music",
                    config: &acfg,
                    packets: &silent_pkts,
                },
                replay_mux::NamedAudioTrackInput {
                    label: "Microphone",
                    config: &acfg,
                    packets: &silent_pkts,
                },
            ],
        )
        .expect("mux 7-track mp4");

        let _com = ComMtaGuard::enter();
        let _mf = MfGuard::startup().expect("MFStartup");

        // 1. Verify raw Windows Media Foundation (used by Windows Media Player / Movies & TV)
        //    auto-selects stream[6] (`MasterMix`), NOT stream[0] (`Microphone`).
        let wide: Vec<u16> = OsStr::new(&mp4_path).encode_wide().chain(Some(0)).collect();
        let raw_reader = unsafe { MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), None) }
            .expect("raw MFCreateSourceReaderFromURL");
        assert!(
            !unsafe { raw_reader.GetStreamSelection(0) }
                .expect("sel 0")
                .as_bool(),
            "Windows MF must NOT default-select stream[0] (Microphone)"
        );
        assert!(
            unsafe { raw_reader.GetStreamSelection(6) }
                .expect("sel 6")
                .as_bool(),
            "Windows MF MUST default-select stream[6] (MasterMix)"
        );

        // 2. Verify Wisp's own `open_source_reader` selects `MasterMix` (`stream[6]`) and decodes
        //    loud audio (> -15 dBFS) instead of silent `Microphone` (-96 dBFS).
        let opened = open_source_reader(&mp4_path).expect("open_source_reader");
        let aud_idx = opened.audio_stream_idx.expect("audio stream selected");
        assert_eq!(aud_idx, 6, "player must select MasterMix (stream[6])");

        let mut sum_sq = 0.0_f64;
        let mut n = 0.0_f64;
        for _ in 0..80 {
            let mut actual = 0_u32;
            let mut flags = 0_u32;
            let mut samp: Option<IMFSample> = None;
            if unsafe {
                opened.reader.ReadSample(
                    MF_SOURCE_READER_ANY_STREAM.0 as u32,
                    0,
                    Some(&mut actual),
                    Some(&mut flags),
                    None,
                    Some(&mut samp),
                )
            }
            .is_err()
                || (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0
            {
                break;
            }
            if actual == aud_idx
                && let Some(ref s) = samp
                && let Some(pcm) = read_sample_contiguous_bytes(s)
            {
                for pair in pcm.as_chunks::<2>().0 {
                    let v = f64::from(i16::from_le_bytes([pair[0], pair[1]])) / 32768.0;
                    sum_sq += v * v;
                    n += 1.0;
                }
            }
        }
        assert!(n > 10_000.0, "expected decoded PCM samples from MasterMix");
        let rms_db = 20.0 * (sum_sq / n).sqrt().log10();
        assert!(
            rms_db > -15.0,
            "expected loud MasterMix tone (> -15 dBFS), got {rms_db:.1} dBFS"
        );

        let _ = std::fs::remove_file(&mp4_path);
    }

    #[test]
    fn shared_gpu_zero_copy_player_opens_across_d3d11_devices_and_recovers_on_paused_fallback() {
        use std::ffi::c_void;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Graphics::Direct3D11::ID3D11ShaderResourceView;

        let Ok(d3d11_enc) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        // Simulate a completely separate UI D3D11 device (like `D3d11EguiRenderer`).
        let Ok(d3d11_ui) = D3d11Context::new_for_monitor(None) else {
            return;
        };

        // Encode a real 1920x1080 @ 160 FPS H.264 clip (80 frames = 0.5s) with a distinct BGRA color.
        let (w, h, fps) = (1920_u32, 1080_u32, 160_u32);
        let src_bgra = [210_u8, 110, 40, 255]; // B=210, G=110, R=40
        let mut pixels = vec![0_u8; (w * h * 4) as usize];
        for px in pixels.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&src_bgra);
        }
        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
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
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut bgra_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11_enc
                .device()
                .CreateTexture2D(&tex_desc, Some(&init), Some(&mut bgra_opt))
                .expect("CreateTexture2D(1080p)");
        }
        let bgra = bgra_opt.expect("bgra 1080p");
        let settings = ReplaySettings {
            codec: VideoCodec::H264,
            fps,
            bitrate_mbps: 24,
            gop_secs: 1,
            ..Default::default()
        };
        let Ok(mut enc) = HardwareVideoEncoder::new(&d3d11_enc, w, h, true, &settings) else {
            return;
        };
        let mut conv = replay_capture::GpuColorConverter::new(&d3d11_enc, w, h, fps).expect("conv");
        let dur = HNS_PER_SECOND / i64::from(fps);
        let mut pkts = Vec::new();
        for i in 0..80_i64 {
            let inp = if enc.accepts_bgra_directly() {
                bgra.clone()
            } else {
                conv.convert_bgra_to_nv12_for_frame(&bgra, i as u64)
                    .expect("nv12")
            };
            enc.submit_texture(&inp, QpcTimestamp::from_hns(i * dur), dur)
                .expect("submit 1080p160");
            enc.drain_packets(&mut pkts).expect("drain");
        }
        let _ = enc.finish(&mut pkts);
        let Some(vcfg) = enc.video_codec_config() else {
            return;
        };

        let mp4_path = std::env::temp_dir().join(format!(
            "wisp_shared_gpu_1080p160_test_{}.mp4",
            std::process::id()
        ));
        write_video_av_mp4_tracks_file(&mp4_path, &vcfg, &pkts, &[]).expect("mux 1080p160");

        let session = open_native_clip_player(&mp4_path, None).expect("open player");
        let (seq0, _pts0, frame0) = session.take_latest_frame(0).expect("initial frame 0");
        assert_eq!(
            (frame0.width, frame0.height),
            (w, h),
            "initial frame must preserve full native 1080p resolution (no 720p cap)"
        );

        // Enable zero-copy shared GPU path, start playback, and count published GPU frames.
        session.set_shared_gpu_enabled(true);
        session.set_playing(true);

        let mut last_seq = seq0;
        let mut shared_frames_seen = 0_u32;
        let mut last_gpu: Option<SharedGpuTextureFrame> = None;
        let play_start = Instant::now();
        while play_start.elapsed() < Duration::from_millis(450) {
            if let Some((seq, _pts, gpu)) = session.latest_shared_gpu_frame(last_seq) {
                assert_eq!(
                    (gpu.width, gpu.height),
                    (w, h),
                    "shared GPU frame must be native 1080p"
                );
                assert_ne!(gpu.session_id, 0);
                assert_ne!(gpu.resource_id, 0);
                assert_ne!(gpu.shared_handle, 0);
                last_seq = seq;
                last_gpu = Some(gpu);
                shared_frames_seen += 1;
            }
            thread::sleep(Duration::from_millis(2));
        }

        // Pause while holding the last shared GPU frame.
        session.set_playing(false);
        thread::sleep(Duration::from_millis(30));
        if let Some((seq, _pts, gpu)) = session.latest_shared_gpu_frame(last_seq) {
            last_seq = seq;
            last_gpu = Some(gpu);
            shared_frames_seen += 1;
        }

        if let Some(gpu) = last_gpu {
            // Must publish well above the old 30 FPS throttle (0.45s @ 30 FPS <= 13 frames).
            assert!(
                shared_frames_seen >= 20,
                "expected high-FPS zero-copy GPU delivery (>30 FPS), got {shared_frames_seen} frames in 450 ms"
            );

            // Open the shared handle on our independent UI D3D11 device, verify SRV + KeyedMutex + actual pixel color!
            let mut opened_tex_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                d3d11_ui.device().OpenSharedResource(
                    HANDLE(gpu.shared_handle as *mut c_void),
                    &mut opened_tex_opt,
                )
            }
            .expect("UI D3D11 device must open DXGI shared handle");
            let opened_tex = opened_tex_opt.expect("opened shared texture");
            let ui_mutex: IDXGIKeyedMutex = opened_tex.cast().expect("IDXGIKeyedMutex");
            let mut srv_opt: Option<ID3D11ShaderResourceView> = None;
            unsafe {
                d3d11_ui
                    .device()
                    .CreateShaderResourceView(&opened_tex, None, Some(&mut srv_opt))
            }
            .expect("CreateShaderResourceView on shared texture");
            assert!(srv_opt.is_some());

            let mut opened_desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { opened_tex.GetDesc(&mut opened_desc) };
            assert_eq!((opened_desc.Width, opened_desc.Height), (w, h));
            eprintln!(
                "SHARED GPU CHECK: frames={shared_frames_seen} fmt={:?} size={}x{}",
                opened_desc.Format, opened_desc.Width, opened_desc.Height
            );

            // Read center pixel via staging texture on `d3d11_ui` under KeyedMutex to prove GPU coherence!
            let stg_desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: opened_desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut stg_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                d3d11_ui
                    .device()
                    .CreateTexture2D(&stg_desc, None, Some(&mut stg_opt))
            }
            .expect("CreateTexture2D(staging)");
            let stg = stg_opt.expect("staging");
            assert_eq!(
                acquire_keyed_mutex(&ui_mutex, 0, 200),
                KeyedMutexAcquire::Acquired,
                "UI device must acquire DXGI keyed mutex with exact S_OK"
            );
            unsafe {
                d3d11_ui.immediate_context().CopyResource(&stg, &opened_tex);
            }
            release_keyed_mutex(&ui_mutex, 0).expect("ReleaseSync(0) must return S_OK");
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            unsafe {
                d3d11_ui
                    .immediate_context()
                    .Map(&stg, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            }
            .expect("Map(staging)");
            let row_pitch = mapped.RowPitch as usize;
            let center_off = (h as usize / 2) * row_pitch + (w as usize / 2) * 4;
            let px = unsafe {
                let base = mapped.pData.cast::<u8>();
                [
                    *base.add(center_off),
                    *base.add(center_off + 1),
                    *base.add(center_off + 2),
                ]
            };
            unsafe { d3d11_ui.immediate_context().Unmap(&stg, 0) };
            assert!(
                px[0].abs_diff(src_bgra[0]) <= 20
                    && px[1].abs_diff(src_bgra[1]) <= 20
                    && px[2].abs_diff(src_bgra[2]) <= 20,
                "cross-device shared GPU texture pixel {:?} drifted from encoded BGRA {:?}",
                px,
                &src_bgra[..3]
            );

            // Simulate `on_shared_video_failed()` while PAUSED: player MUST immediately re-decode
            // the current paused frame onto CPU RGBA so the viewport never stays black.
            session.set_shared_gpu_enabled(false);
            let fb_start = Instant::now();
            let mut recovered = None;
            while fb_start.elapsed() < Duration::from_secs(2) {
                if let Some((seq, _pts, img)) = session.take_latest_frame(last_seq) {
                    recovered = Some((seq, img));
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
            let (rec_seq, rec_img) =
                recovered.expect("paused fallback to CPU RGBA must immediately republish a frame");
            assert!(rec_seq > last_seq);
            assert_eq!((rec_img.width, rec_img.height), (w, h));
        }

        drop(session);
        let _ = std::fs::remove_file(&mp4_path);
    }

    #[test]
    fn classify_acquire_hr_distinguishes_s_ok_timeout_abandoned_and_errors() {
        assert_eq!(classify_acquire_hr(S_OK), KeyedMutexAcquire::Acquired);
        assert_eq!(
            classify_acquire_hr(HR_WAIT_TIMEOUT),
            KeyedMutexAcquire::Timeout
        );
        assert_eq!(
            classify_acquire_hr(HR_WAIT_ABANDONED),
            KeyedMutexAcquire::Abandoned
        );
        assert_eq!(
            classify_acquire_hr(DXGI_ERROR_DEVICE_REMOVED),
            KeyedMutexAcquire::Error(DXGI_ERROR_DEVICE_REMOVED)
        );
        let e_fail = HRESULT(0x8000_4005u32 as i32);
        assert_eq!(
            classify_acquire_hr(e_fail),
            KeyedMutexAcquire::Error(e_fail)
        );
    }

    #[test]
    fn dxva_shared_gpu_ring_retires_poisoned_slots_on_release_and_acquire_failures() {
        use std::ffi::c_void;
        use windows::Win32::Foundation::HANDLE;

        let Ok(d3d11_prod) = D3d11Context::new_for_monitor(None) else {
            return;
        };
        let Ok(d3d11_ui) = D3d11Context::new_for_monitor(None) else {
            return;
        };

        let tex_desc = D3D11_TEXTURE2D_DESC {
            Width: 64,
            Height: 64,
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
            MiscFlags: 0,
        };
        let mut src_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11_prod
                .device()
                .CreateTexture2D(&tex_desc, None, Some(&mut src_opt))
                .expect("CreateTexture2D(src)");
        }
        let src_tex = src_opt.expect("src_tex");
        let e_fail = HRESULT(0x8000_4005u32 as i32);

        // 1. Producer ReleaseSync(0) failure must NEVER publish the frame, must retire the
        //    poisoned slot immediately, and must advance to the next healthy slot.
        let mut ring = DxvaSharedGpuRing::new();
        let failed = ring.copy_texture_with_sync(
            &src_tex,
            0,
            64,
            64,
            &d3d11_prod,
            |m| acquire_keyed_mutex(m, 0, 50),
            |_m| Err(e_fail),
        );
        assert!(
            failed.is_none(),
            "failed ReleaseSync(0) must not publish a SharedGpuTextureFrame"
        );
        assert!(
            ring.slots[0].is_none(),
            "poisoned slot 0 must be removed from the active ring"
        );
        assert_eq!(
            ring.retired.len(),
            1,
            "poisoned slot 0 must be kept alive in retired until session drop"
        );
        assert_eq!(ring.next_slot, 1);
        assert_eq!(ring.generation, 0);
        assert!(!ring.is_disabled());

        // Next healthy slot succeeds and resets consecutive failure count.
        let ok1 = ring
            .copy_texture_with_sync(
                &src_tex,
                0,
                64,
                64,
                &d3d11_prod,
                |m| acquire_keyed_mutex(m, 0, 50),
                |m| release_keyed_mutex(m, 0),
            )
            .expect("slot 1 healthy copy");
        assert_eq!(ok1.generation, 1);
        assert_eq!(ring.consecutive_failures, 0);

        // 2. Real cross-device keyed-mutex checks:
        //    - Releasing an unacquired keyed mutex must fail strictly (`Err`).
        //    - Holding key 0 on `d3d11_ui` causes real `WAIT_TIMEOUT` on `d3d11_prod`, advancing
        //      past the stuck slot and retiring it on its second timeout strike.
        let mut opened_opt: Option<ID3D11Texture2D> = None;
        unsafe {
            d3d11_ui
                .device()
                .OpenSharedResource(HANDLE(ok1.shared_handle as *mut c_void), &mut opened_opt)
        }
        .expect("UI OpenSharedResource");
        let ui_mutex: IDXGIKeyedMutex = opened_opt.expect("opened").cast().expect("keyed mutex");
        assert!(
            release_keyed_mutex(&ui_mutex, 0).is_err(),
            "ReleaseSync(0) on an unacquired keyed mutex must fail strictly"
        );
        assert_eq!(
            acquire_keyed_mutex(&ui_mutex, 0, 50),
            KeyedMutexAcquire::Acquired
        );
        // Point producer at slot 1 (currently held by UI device).
        ring.next_slot = 1;
        let timed_out_1 = ring.copy_texture_with_sync(
            &src_tex,
            0,
            64,
            64,
            &d3d11_prod,
            |m| acquire_keyed_mutex(m, 0, 5),
            |m| release_keyed_mutex(m, 0),
        );
        assert!(timed_out_1.is_none());
        assert_eq!(ring.next_slot, 2);
        assert_eq!(
            ring.slots[1].as_ref().map(|s| s.timeout_strikes),
            Some(1),
            "first timeout increments slot strike without immediate retirement"
        );

        // Healthy frame on slot 2 resets ring-wide consecutive_failures, then hitting stuck slot 1
        // a second time must STILL retire slot 1!
        let _ok2 = ring
            .copy_texture_with_sync(
                &src_tex,
                0,
                64,
                64,
                &d3d11_prod,
                |m| acquire_keyed_mutex(m, 0, 50),
                |m| release_keyed_mutex(m, 0),
            )
            .expect("slot 2 healthy copy");
        ring.next_slot = 1;
        let timed_out_2 = ring.copy_texture_with_sync(
            &src_tex,
            0,
            64,
            64,
            &d3d11_prod,
            |m| acquire_keyed_mutex(m, 0, 5),
            |m| release_keyed_mutex(m, 0),
        );
        assert!(timed_out_2.is_none());
        assert!(
            ring.slots[1].is_none(),
            "stuck slot 1 must be retired on second timeout strike"
        );
        release_keyed_mutex(&ui_mutex, 0).expect("release held UI mutex");

        // 3. Two consecutive ReleaseSync failures disable the ring permanently for the session.
        let mut ring2 = DxvaSharedGpuRing::new();
        assert!(
            ring2
                .copy_texture_with_sync(
                    &src_tex,
                    0,
                    64,
                    64,
                    &d3d11_prod,
                    |m| acquire_keyed_mutex(m, 0, 50),
                    |_m| Err(e_fail),
                )
                .is_none()
        );
        assert!(!ring2.is_disabled());
        assert!(
            ring2
                .copy_texture_with_sync(
                    &src_tex,
                    0,
                    64,
                    64,
                    &d3d11_prod,
                    |m| acquire_keyed_mutex(m, 0, 50),
                    |_m| Err(e_fail),
                )
                .is_none()
        );
        assert!(
            ring2.is_disabled(),
            "repeated ReleaseSync failures must disable shared GPU ring for CPU fallback"
        );

        // 4. Device-lost HRESULT on ReleaseSync immediately disables the ring on first failure.
        let mut ring3 = DxvaSharedGpuRing::new();
        assert!(
            ring3
                .copy_texture_with_sync(
                    &src_tex,
                    0,
                    64,
                    64,
                    &d3d11_prod,
                    |m| acquire_keyed_mutex(m, 0, 50),
                    |_m| Err(DXGI_ERROR_DEVICE_REMOVED),
                )
                .is_none()
        );
        assert!(
            ring3.is_disabled(),
            "DXGI_ERROR_DEVICE_REMOVED must immediately disable shared GPU ring"
        );

        // 5. WAIT_ABANDONED on AcquireSync immediately retires the slot without calling ReleaseSync.
        let mut ring4 = DxvaSharedGpuRing::new();
        let mut release_called = false;
        assert!(
            ring4
                .copy_texture_with_sync(
                    &src_tex,
                    0,
                    64,
                    64,
                    &d3d11_prod,
                    |_m| KeyedMutexAcquire::Abandoned,
                    |_m| {
                        release_called = true;
                        Ok(())
                    },
                )
                .is_none()
        );
        assert!(!release_called);
        assert!(ring4.slots[0].is_none());
        assert_eq!(ring4.retired.len(), 1);
    }
}
