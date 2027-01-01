//! Windows WASAPI dual-source audio capture and 10 ms real-time mixer.
//!
//! Independently captures System Sound (`eRender` loopback using native `GetMixFormat()` +
//! continuously refilled silent render keeper) and Microphone (`eCapture` using native
//! `GetMixFormat()`), applies live volume, +18 dB boost, and `Off / Always On / Push to Talk`
//! gating (supporting keyboard keys and Mouse4/Mouse5 via read-only `GetAsyncKeyState`),
//! emits independent peak dBFS meters, and outputs rock-solid 48 kHz 16-bit stereo PCM
//! chunks on the shared QPC 100-nanosecond timeline.

pub mod dsp;
pub mod process_loopback;
pub mod resampler;
pub mod submix_router;
mod suppress;
pub mod vst3_abi;
pub mod vst3_host;

pub use dsp::{AutoDucker, DspTelemetry, DuckTelemetry, MicDspRack};
pub use process_loopback::{
    AudioTopologyEvent, DesktopAllMode, LoopbackPacket, LoopbackStream,
    MAX_ACTIVE_INTERVALS_PER_CATEGORY, ProcessAudioBackend, ProcessIsolationCoordinator,
    SessionDirectory, WasapiProcessLoopbackBackend, WasapiSessionDirectory, WasapiTopologyWatcher,
    list_running_audio_session_apps,
};
pub use resampler::{
    AlignerStats, ContinuousResampler, QpcStemAligner, STEM_FRAME_HNS, STEM_FRAME_SAMPLES,
    STEM_SAMPLE_RATE, qpc_offset_hns_to_frames,
};
pub use submix_router::PerAppLiveBus;
pub use suppress::{BuiltInNoiseGate, MicSuppressorPipeline, RnNoiseSuppressor};
pub use vst3_abi::{default_vst3_search_dirs, discover_vst3_bundles, resolve_vst3_binary_path};
pub use vst3_host::{
    Vst3SandboxManager, Vst3WorkerSelfTestMode, run_vst3_scan_worker_stdio, run_vst3_worker_stdio,
    scan_vst3_plugins_sandboxed,
};

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use replay_capture::{WinRtGuard, query_qpc_timestamp};
use replay_core::{
    AudioDeviceInfo, AudioMixParams, HNS_PER_SECOND, MIXER_CHANNEL_COUNT, MicChannelMode,
    MicInputMode, MixerChannelId, QpcTimestamp, SUBMIX_BUS_COUNT, SubmixBus, Vst3RackConfig,
    Vst3SlotRuntimeStatus, mix_submix_bus_block,
};
use submix_router::SubmixRenderManager;
use thiserror::Error;
use tracing::{info, warn};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    DEVICE_STATE_ACTIVE, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, eCapture, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_core::{GUID, PCWSTR};

/// Standard PCM output format fed to Media Foundation AAC-LC encoder.
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
pub const AUDIO_BITS_PER_SAMPLE: u16 = 16;
pub const AUDIO_BLOCK_ALIGN: u16 = AUDIO_CHANNELS * (AUDIO_BITS_PER_SAMPLE / 8);

/// Fixed mixer tick interval (10 ms = 480 stereo frames @ 48 kHz).
const MIX_TICK_MS: u64 = 10;
pub(crate) const MIX_TICK_FRAMES: usize = (AUDIO_SAMPLE_RATE as usize) / 100; // 480 frames
const MIX_TICK_HNS: i64 = HNS_PER_SECOND / 100; // 100_000 HNS = 10 ms

const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// One 10 ms chunk of 48 kHz 16-bit signed stereo PCM + independent live peak meters.
///
/// In `SingleTrack` mode, `pcm_bytes` holds the combined System + Mic mix and `mic_pcm_bytes` is `None`.
/// In `SeparateTracks` mode, `pcm_bytes` holds System Sound only and `mic_pcm_bytes` holds Microphone only.
#[derive(Clone, Debug)]
pub struct PcmAudioChunk {
    pub pts_hns: QpcTimestamp,
    pub duration_hns: i64,
    pub pcm_bytes: Vec<u8>,
    pub mic_pcm_bytes: Option<Vec<u8>>,
    /// When `P3-05` routing matrix is enabled in `7-TRACK` mode, holds the custom `ClipMix`-routed
    /// stereo PCM for Track 0 (`MasterMix`) while keeping `pcm_bytes` (`DesktopAll`) and
    /// `mic_pcm_bytes` (`Microphone`) pristine.
    pub master_mix_override_pcm: Option<Vec<u8>>,
    /// System loopback peak level in dBFS (`-96.0`..=`0.0`).
    pub system_peak_db: f32,
    /// Microphone input peak level in dBFS (`-96.0`..=`0.0`), measured even when PTT is released.
    pub mic_peak_db: f32,
    /// Whether the microphone is currently transmitting into the mix (Always On or PTT held).
    pub mic_ptt_active: bool,
    /// Live microphone DSP compressor + Clipguard limiter gain reduction in dB (`<= 0.0`).
    pub mic_comp_gr_db: f32,
    /// Live sidechain auto-ducking attenuation applied to system audio in dB (`<= 0.0`).
    pub system_duck_db: f32,
    /// End-of-block linear auto-ducking gain (`0.0..=1.0`, `1.0` when idle/off) for `MasterMix`.
    pub system_duck_gain: f32,
    /// Live `P3-05` input channel peak meters in dBFS (`[Game, VoiceChat, Browsers, Music, DesktopOther, Mic]`).
    pub mixer_channel_db: [f32; MIXER_CHANNEL_COUNT],
    /// Live `P3-05` output submix peak meters in dBFS (`[ClipMix, MonitorMix, StreamMix, VodMix, VoiceMix]`).
    pub mixer_submix_db: [f32; SUBMIX_BUS_COUNT],
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("Windows WASAPI error in {context}: {source}")]
    Win32 {
        context: &'static str,
        #[source]
        source: windows_core::Error,
    },
    #[error("failed to initialize COM on audio thread: {0}")]
    ComInit(String),
    #[error(
        "unsupported WASAPI mix format: tag={tag}, bits={bits}, channels={channels}, rate={rate}"
    )]
    UnsupportedFormat {
        tag: u16,
        bits: u16,
        channels: u16,
        rate: u32,
    },
    #[error("WASAPI process-loopback activation denied for PID {target_pid} (elevated or PPL)")]
    AccessDenied { target_pid: u32 },
    #[error("WASAPI audio endpoint or process-loopback client was invalidated")]
    DeviceInvalidated,
    #[error("WASAPI process-loopback activation timed out for PID {target_pid}")]
    ActivationTimeout { target_pid: u32 },
}

/// Diagnostic summary of an active Windows WASAPI default endpoint's shared mix format.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioEndpointDiag {
    pub name: String,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub format_label: String,
}

/// Query the active default Windows WASAPI render (`is_capture = false`) or capture
/// (`is_capture = true`) device name and shared mix format for startup & diagnostics logs.
#[must_use]
pub fn default_audio_endpoint_diag(is_capture: bool) -> Option<AudioEndpointDiag> {
    let _com = WinRtGuard::init_mta().ok()?;
    let flow = if is_capture { eCapture } else { eRender };
    // SAFETY: Read-only COM query of default WASAPI endpoint and its shared mix format.
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let dev = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.ok()?;
    let name = read_device_friendly_name(&dev)
        .or_else(|| read_device_id(&dev))
        .unwrap_or_else(|| {
            if is_capture {
                "Default Microphone".into()
            } else {
                "Default Playback Device".into()
            }
        });
    let client: IAudioClient = unsafe { dev.Activate(CLSCTX_ALL, None) }.ok()?;
    let mix_ptr = unsafe { client.GetMixFormat() }.ok()?;
    if mix_ptr.is_null() {
        return None;
    }
    let (sample_rate_hz, channels, bits_per_sample, format_label) = unsafe {
        let wfx = *mix_ptr;
        let fmt_tag = wfx.wFormatTag;
        let label = if fmt_tag == WAVE_FORMAT_IEEE_FLOAT_TAG {
            "IEEE Float".to_string()
        } else if fmt_tag == WAVE_FORMAT_PCM as u16 {
            "PCM".to_string()
        } else if u32::from(fmt_tag) == WAVE_FORMAT_EXTENSIBLE && wfx.cbSize >= 22 {
            let ext = *(mix_ptr as *const WAVEFORMATEXTENSIBLE);
            let sub = ext.SubFormat;
            if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                "IEEE Float (Ext)".to_string()
            } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                "PCM (Ext)".to_string()
            } else {
                "Extensible".to_string()
            }
        } else {
            format!("Tag {fmt_tag}")
        };
        let out = (wfx.nSamplesPerSec, wfx.nChannels, wfx.wBitsPerSample, label);
        CoTaskMemFree(Some(mix_ptr.cast()));
        out
    };
    Some(AudioEndpointDiag {
        name,
        sample_rate_hz,
        channels,
        bits_per_sample,
        format_label,
    })
}

/// Enumerate all active Windows WASAPI playback (render) endpoints for loopback capture.
#[must_use]
pub fn list_playback_devices() -> Vec<AudioDeviceInfo> {
    enumerate_endpoints(eRender)
}

/// Enumerate all active Windows WASAPI microphone / virtual mix (capture) endpoints.
#[must_use]
pub fn list_microphone_devices() -> Vec<AudioDeviceInfo> {
    enumerate_endpoints(eCapture)
}

/// Resolve the friendly name of a selected playback device (or Windows default render endpoint).
#[must_use]
pub fn resolve_playback_device_name(device_id: Option<&str>) -> String {
    resolve_device_name(eRender, device_id, "Default Playback Device")
}

/// Resolve the friendly name of a selected microphone device (or Windows default capture endpoint).
#[must_use]
pub fn resolve_mic_device_name(device_id: Option<&str>) -> String {
    resolve_device_name(eCapture, device_id, "Default Microphone")
}

fn resolve_device_name(flow: EDataFlow, device_id: Option<&str>, fallback: &str) -> String {
    let devices = enumerate_endpoints(flow);
    if let Some(id) = device_id
        && let Some(found) = devices.iter().find(|d| d.id == id)
    {
        return found.name.clone();
    }
    devices
        .into_iter()
        .find(|d| d.is_default)
        .map_or_else(|| fallback.to_string(), |d| d.name)
}

fn enumerate_endpoints(flow: EDataFlow) -> Vec<AudioDeviceInfo> {
    let Ok(_com) = WinRtGuard::init_mta() else {
        return Vec::new();
    };
    // SAFETY: Standard COM activation of `MMDeviceEnumerator`.
    let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
        (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        return Vec::new();
    };

    let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
        .ok()
        .and_then(|d| read_device_id(&d));

    // SAFETY: Enumerates active audio endpoints matching `flow`.
    let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) })
    else {
        return Vec::new();
    };
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    let mut list = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(dev) = (unsafe { collection.Item(idx) }) else {
            continue;
        };
        let Some(id) = read_device_id(&dev) else {
            continue;
        };
        let name = read_device_friendly_name(&dev).unwrap_or_else(|| id.clone());
        let is_default = default_id.as_deref() == Some(id.as_str());
        list.push(AudioDeviceInfo {
            id,
            name,
            is_default,
        });
    }
    list.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.cmp(&b.name))
    });
    list
}

pub(crate) fn read_device_id(dev: &IMMDevice) -> Option<String> {
    // SAFETY: `GetId` allocates a `CoTaskMem` UTF-16 string freed via `CoTaskMemFree`.
    let pwstr = unsafe { dev.GetId() }.ok()?;
    let result = unsafe { pwstr.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(pwstr.0.cast())) };
    result
}

pub(crate) fn read_device_friendly_name(dev: &IMMDevice) -> Option<String> {
    // SAFETY: Read-only property store query for `PKEY_Device_FriendlyName` cleared via `PropVariantClear`.
    let store = unsafe { dev.OpenPropertyStore(STGM_READ) }.ok()?;
    let mut pv = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
    let name = unsafe {
        if pv.Anonymous.Anonymous.vt == VT_LPWSTR {
            let ptr = pv.Anonymous.Anonymous.Anonymous.pwszVal;
            if !ptr.is_null() {
                ptr.to_string().ok()
            } else {
                None
            }
        } else {
            None
        }
    };
    unsafe {
        let _ = PropVariantClear(&mut pv);
    }
    name
}

/// Shared live config & status bridge between the engine/UI and the lazy out-of-process
/// `P3-06` VST3 sandbox supervisor running inside `wasapi-mixer`.
#[derive(Debug, Default)]
pub struct Vst3RuntimeBridge {
    pub config: Mutex<Vst3RackConfig>,
    pub config_rev: AtomicU64,
    pub statuses: Mutex<Vec<Vst3SlotRuntimeStatus>>,
    pub reload_requested: AtomicBool,
}

impl Vst3RuntimeBridge {
    #[must_use]
    pub fn new(initial: Vst3RackConfig) -> Self {
        Self {
            config: Mutex::new(initial),
            config_rev: AtomicU64::new(1),
            statuses: Mutex::new(Vec::new()),
            reload_requested: AtomicBool::new(false),
        }
    }

    pub fn update_config(&self, cfg: Vst3RackConfig) {
        *self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
        self.config_rev.fetch_add(1, Ordering::Release);
    }

    pub fn request_reload(&self) {
        self.reload_requested.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn snapshot_statuses(&self) -> Vec<Vst3SlotRuntimeStatus> {
        self.statuses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

/// Configuration for starting [`WasapiCaptureGuard`].
#[derive(Clone, Debug)]
pub struct AudioCaptureConfig {
    pub open_system_loopback: bool,
    pub output_device_id: Option<String>,
    pub open_microphone: bool,
    pub mic_device_id: Option<String>,
    /// When `true` and both sources are enabled, emit separate System and Mic PCM buffers.
    pub separate_tracks: bool,
    /// When `true` (7-track mode), keep `PcmAudioChunk::pcm_bytes` (`DesktopAll`) raw/unducked so
    /// post-save remix stems stay clean while `system_duck_gain` drives smooth `MasterMix` ducking.
    pub preserve_raw_desktop_pcm: bool,
    /// Optional bridge receiving live per-app stems (`Game`, `VoiceChat`, `Browsers`, `Music`) for
    /// the `P3-05` Wave Link-style routing matrix.
    pub per_app_live_bus: Option<Arc<PerAppLiveBus>>,
    /// Optional live output device IDs for `MonitorMix..=VoiceMix` updated without restarting capture.
    pub submix_endpoints: Option<Arc<Mutex<[Option<String>; SUBMIX_BUS_COUNT]>>>,
    /// Optional opt-in `P3-06` sandboxed VST3 rack config & status bridge (zero overhead when off).
    pub vst3_bridge: Option<Arc<Vst3RuntimeBridge>>,
}

/// Handle to a running background WASAPI dual-source capture & 10 ms mixer thread.
pub struct WasapiCaptureGuard {
    stop: Arc<AtomicBool>,
    active_names: Arc<Mutex<(String, String)>>,
    join: Option<JoinHandle<()>>,
}

impl WasapiCaptureGuard {
    /// Start capturing configured System Sound loopback and/or Microphone sources with live
    /// shared [`AudioMixParams`], initializing the per-thread chunk handler via `make_handler`.
    pub fn start<Init, F>(
        capture_cfg: AudioCaptureConfig,
        live_mix: Arc<Mutex<AudioMixParams>>,
        make_handler: Init,
    ) -> Result<Self, AudioError>
    where
        Init: FnOnce() -> F + Send + 'static,
        F: FnMut(&PcmAudioChunk),
    {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let active_names = Arc::new(Mutex::new((String::new(), String::new())));
        let names_thread = Arc::clone(&active_names);

        let join = thread::Builder::new()
            .name("wasapi-mixer".into())
            .spawn(move || {
                let mut on_chunk = make_handler();
                if let Err(err) = run_wasapi_mixer(
                    capture_cfg,
                    live_mix,
                    names_thread,
                    &stop_thread,
                    &mut on_chunk,
                ) {
                    warn!(error = %err, "WASAPI audio mixer loop exited with error");
                }
            })
            .map_err(|err| AudioError::ComInit(err.to_string()))?;

        Ok(Self {
            stop,
            active_names,
            join: Some(join),
        })
    }

    /// Returns the currently active `(system_device_name, mic_device_name)` (live-updated on
    /// Windows default endpoint hot-switches).
    #[must_use]
    pub fn active_device_names(&self) -> (String, String) {
        self.active_names
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WasapiCaptureGuard {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

/// Decoded native WASAPI engine mix format parameters.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MixFormatInfo {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub block_align: u16,
    pub is_float: bool,
}

pub(crate) fn parse_mix_format(ptr: *const WAVEFORMATEX) -> Result<MixFormatInfo, AudioError> {
    // SAFETY: `ptr` is a valid `WAVEFORMATEX` returned by `IAudioClient::GetMixFormat`.
    let wfx = unsafe { *ptr };
    let tag = wfx.wFormatTag;
    let channels = wfx.nChannels;
    let sample_rate = wfx.nSamplesPerSec;
    let bits_per_sample = wfx.wBitsPerSample;
    let block_align = wfx.nBlockAlign;

    let is_float = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG {
        true
    } else if tag == WAVE_FORMAT_PCM as u16 {
        false
    } else if tag == WAVE_FORMAT_EXTENSIBLE as u16 && wfx.cbSize >= 22 {
        // SAFETY: `WAVE_FORMAT_EXTENSIBLE` with `cbSize >= 22` lays out `WAVEFORMATEXTENSIBLE`.
        let ext = unsafe { *ptr.cast::<WAVEFORMATEXTENSIBLE>() };
        let sub = ext.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            true
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            false
        } else {
            return Err(AudioError::UnsupportedFormat {
                tag,
                bits: bits_per_sample,
                channels,
                rate: sample_rate,
            });
        }
    } else {
        return Err(AudioError::UnsupportedFormat {
            tag,
            bits: bits_per_sample,
            channels,
            rate: sample_rate,
        });
    };

    if channels == 0 || sample_rate == 0 || block_align == 0 {
        return Err(AudioError::UnsupportedFormat {
            tag,
            bits: bits_per_sample,
            channels,
            rate: sample_rate,
        });
    }

    Ok(MixFormatInfo {
        sample_rate,
        channels,
        bits_per_sample,
        block_align,
        is_float,
    })
}

pub(crate) fn select_endpoint(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    device_id: Option<&str>,
) -> Result<IMMDevice, AudioError> {
    if let Some(id) = device_id
        && !id.trim().is_empty()
    {
        let wide: Vec<u16> = OsStr::new(id).encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is NUL-terminated UTF-16 device ID.
        if let Ok(dev) = unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) } {
            return Ok(dev);
        }
        warn!(
            device_id = id,
            "configured audio device not found; falling back to default endpoint"
        );
    }
    // SAFETY: Queries default Windows audio endpoint.
    unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.map_err(|source| {
        AudioError::Win32 {
            context: "IMMDeviceEnumerator::GetDefaultAudioEndpoint",
            source,
        }
    })
}

struct SilentRenderKeeper {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
}

impl SilentRenderKeeper {
    fn start(render_device: &IMMDevice) -> Result<Self, AudioError> {
        // SAFETY: Activates an independent render client on the playback device to clock loopback.
        let client: IAudioClient =
            unsafe { render_device.Activate(CLSCTX_ALL, None) }.map_err(|source| {
                AudioError::Win32 {
                    context: "IMMDevice::Activate(silent keeper)",
                    source,
                }
            })?;
        let mix_fmt = unsafe { client.GetMixFormat() }.map_err(|source| AudioError::Win32 {
            context: "IAudioClient::GetMixFormat(silent keeper)",
            source,
        })?;
        let init_res = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                HNS_PER_SECOND / 10,
                0,
                mix_fmt,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(mix_fmt.cast())) };
        init_res.map_err(|source| AudioError::Win32 {
            context: "IAudioClient::Initialize(silent keeper)",
            source,
        })?;

        let buffer_frames = unsafe { client.GetBufferSize() }.unwrap_or(0);
        let render: IAudioRenderClient =
            unsafe { client.GetService() }.map_err(|source| AudioError::Win32 {
                context: "IAudioClient::GetService(silent keeper)",
                source,
            })?;
        if buffer_frames > 0 && unsafe { render.GetBuffer(buffer_frames) }.is_ok() {
            unsafe {
                let _ = render.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
            }
        }
        unsafe { client.Start() }.map_err(|source| AudioError::Win32 {
            context: "IAudioClient::Start(silent keeper)",
            source,
        })?;

        Ok(Self {
            client,
            render,
            buffer_frames,
        })
    }

    /// Top up the silent render ring so WASAPI never stops clocking loopback on quiet endpoints.
    fn refill(&self) {
        if self.buffer_frames == 0 {
            return;
        }
        // SAFETY: Queries current padding and writes zeroed silence frames.
        let padding = unsafe { self.client.GetCurrentPadding() }.unwrap_or(self.buffer_frames);
        let avail = self.buffer_frames.saturating_sub(padding);
        if avail > 0 && unsafe { self.render.GetBuffer(avail) }.is_ok() {
            unsafe {
                let _ = self
                    .render
                    .ReleaseBuffer(avail, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
            }
        }
    }

    fn stop(&self) {
        // SAFETY: Stops the silent render client cleanly.
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Low-latency shared-mode WASAPI render sink shared by live microphone sidetone
/// testing ("Hear yourself") and live multi-submix output buses (`P3-05`).
pub(crate) struct WasapiRenderSink {
    pub(crate) configured_id: String,
    pub(crate) resolved_id: String,
    pub(crate) device_name: String,
    client: IAudioClient,
    render: IAudioRenderClient,
    format: MixFormatInfo,
    buffer_frames: u32,
}

impl WasapiRenderSink {
    pub(crate) fn open(
        enumerator: &IMMDeviceEnumerator,
        device_id: Option<&str>,
        default_name: &str,
        role: &str,
    ) -> Result<Self, AudioError> {
        let dev = select_endpoint(enumerator, eRender, device_id)?;
        let configured_id = device_id.unwrap_or_default().to_string();
        let resolved_id = read_device_id(&dev).unwrap_or_else(|| configured_id.clone());
        let device_name =
            read_device_friendly_name(&dev).unwrap_or_else(|| default_name.to_string());
        // SAFETY: Activates shared-mode render client on the playback endpoint with native format.
        let client: IAudioClient =
            unsafe { dev.Activate(CLSCTX_ALL, None) }.map_err(|source| AudioError::Win32 {
                context: "IMMDevice::Activate(render sink)",
                source,
            })?;
        let mix_ptr = unsafe { client.GetMixFormat() }.map_err(|source| AudioError::Win32 {
            context: "IAudioClient::GetMixFormat(render sink)",
            source,
        })?;
        let format = parse_mix_format(mix_ptr);
        let init_res = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                (HNS_PER_SECOND * 60) / 1000, // 60 ms low-latency ring
                0,
                mix_ptr,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        let format = format?;
        init_res.map_err(|source| AudioError::Win32 {
            context: "IAudioClient::Initialize(render sink)",
            source,
        })?;

        let buffer_frames = unsafe { client.GetBufferSize() }.unwrap_or(0);
        let render: IAudioRenderClient =
            unsafe { client.GetService() }.map_err(|source| AudioError::Win32 {
                context: "IAudioClient::GetService(render sink)",
                source,
            })?;
        unsafe { client.Start() }.map_err(|source| AudioError::Win32 {
            context: "IAudioClient::Start(render sink)",
            source,
        })?;

        info!(
            role,
            device = %device_name,
            rate = format.sample_rate,
            channels = format.channels,
            "opened live WASAPI render sink"
        );
        Ok(Self {
            configured_id,
            resolved_id,
            device_name,
            client,
            render,
            format,
            buffer_frames,
        })
    }

    /// Push one processed 10 ms 48 kHz stereo block into the render sink.
    /// Returns `false` if the playback endpoint was invalidated.
    pub(crate) fn write_48k_stereo(&self, frames_48k: &[[f32; 2]]) -> bool {
        if self.buffer_frames == 0 || frames_48k.is_empty() {
            return true;
        }
        let Ok(padding) = (unsafe { self.client.GetCurrentPadding() }) else {
            return false;
        };
        // Keep queued render latency under ~35 ms so sidetone and live submixes stay tight.
        let max_queued = (self.format.sample_rate * 35) / 1000;
        if padding > max_queued {
            return true;
        }
        let avail = self.buffer_frames.saturating_sub(padding);
        let want = if self.format.sample_rate == AUDIO_SAMPLE_RATE {
            frames_48k.len() as u32
        } else {
            ((frames_48k.len() as u64 * u64::from(self.format.sample_rate))
                / u64::from(AUDIO_SAMPLE_RATE))
            .max(1) as u32
        };
        let to_write = want.min(avail);
        if to_write == 0 {
            return true;
        }
        // SAFETY: Acquires `to_write` frames from WASAPI render buffer and releases immediately.
        let Ok(ptr) = (unsafe { self.render.GetBuffer(to_write) }) else {
            return false;
        };
        let byte_len = (to_write as usize) * usize::from(self.format.block_align);
        let dst = unsafe { std::slice::from_raw_parts_mut(ptr, byte_len) };
        encode_48k_stereo_f32_to_native(frames_48k, self.format, dst);
        unsafe { self.render.ReleaseBuffer(to_write, 0) }.is_ok()
    }

    pub(crate) fn stop(&self) {
        // SAFETY: Stops WASAPI render client cleanly on shutdown/reconfigure.
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

struct CaptureEndpointState {
    id: String,
    name: String,
    loopback: bool,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    format: MixFormatInfo,
    keeper: Option<SilentRenderKeeper>,
}

fn get_default_device_id(enumerator: &IMMDeviceEnumerator, flow: EDataFlow) -> Option<String> {
    // SAFETY: Queries current default Windows audio endpoint ID.
    let dev = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.ok()?;
    read_device_id(&dev)
}

impl CaptureEndpointState {
    fn open(
        enumerator: &IMMDeviceEnumerator,
        device_id: Option<&str>,
        buffer_duration_hns: i64,
        loopback: bool,
    ) -> Result<Self, AudioError> {
        let (flow, default_name, stream_flags) = if loopback {
            (eRender, "Default Playback", AUDCLNT_STREAMFLAGS_LOOPBACK)
        } else {
            (eCapture, "Default Microphone", 0)
        };
        let dev = select_endpoint(enumerator, flow, device_id)?;
        let id = read_device_id(&dev).unwrap_or_default();
        let name = read_device_friendly_name(&dev).unwrap_or_else(|| default_name.into());
        let keeper = if loopback {
            SilentRenderKeeper::start(&dev).ok()
        } else {
            None
        };

        // SAFETY: Activates `IAudioClient` on selected endpoint with native `GetMixFormat()`.
        let client: IAudioClient =
            unsafe { dev.Activate(CLSCTX_ALL, None) }.map_err(|source| AudioError::Win32 {
                context: if loopback {
                    "IMMDevice::Activate(loopback)"
                } else {
                    "IMMDevice::Activate(mic)"
                },
                source,
            })?;
        let mix_ptr = unsafe { client.GetMixFormat() }.map_err(|source| AudioError::Win32 {
            context: if loopback {
                "IAudioClient::GetMixFormat(loopback)"
            } else {
                "IAudioClient::GetMixFormat(mic)"
            },
            source,
        })?;
        let format = parse_mix_format(mix_ptr);
        let init_res = unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags,
                buffer_duration_hns,
                0,
                mix_ptr,
                None,
            )
        };
        unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
        let format = format?;
        init_res.map_err(|source| AudioError::Win32 {
            context: if loopback {
                "IAudioClient::Initialize(LOOPBACK)"
            } else {
                "IAudioClient::Initialize(mic)"
            },
            source,
        })?;
        let capture: IAudioCaptureClient =
            unsafe { client.GetService() }.map_err(|source| AudioError::Win32 {
                context: if loopback {
                    "IAudioClient::GetService(loopback)"
                } else {
                    "IAudioClient::GetService(mic)"
                },
                source,
            })?;
        unsafe { client.Start() }.map_err(|source| AudioError::Win32 {
            context: if loopback {
                "IAudioClient::Start(loopback)"
            } else {
                "IAudioClient::Start(mic)"
            },
            source,
        })?;

        info!(
            device = %name,
            rate = format.sample_rate,
            channels = format.channels,
            bits = format.bits_per_sample,
            float = format.is_float,
            kind = if loopback { "loopback" } else { "microphone" },
            "opened WASAPI capture endpoint"
        );
        Ok(Self {
            id,
            name,
            loopback,
            client,
            capture,
            format,
            keeper,
        })
    }

    /// Drain all queued WASAPI packets into `queue` (48 kHz stereo `f32` frames), capping backlog
    /// to ~120 ms so latency never grows. Returns `false` if the endpoint was invalidated or lost.
    fn drain_into(&self, queue: &mut VecDeque<[f32; 2]>) -> bool {
        if let Some(ref keeper) = self.keeper {
            keeper.refill();
        }
        const MAX_BACKLOG_FRAMES: usize = MIX_TICK_FRAMES * 12; // 120 ms
        loop {
            // SAFETY: Reads available frames in next WASAPI packet.
            let next = match unsafe { self.capture.GetNextPacketSize() } {
                Ok(n) => n,
                Err(_) => return false,
            };
            if next == 0 {
                break;
            }
            let mut ptr: *mut u8 = std::ptr::null_mut();
            let mut frames = 0_u32;
            let mut flags = 0_u32;
            // SAFETY: Valid stack pointers; balanced with `ReleaseBuffer`.
            if unsafe {
                self.capture
                    .GetBuffer(&mut ptr, &mut frames, &mut flags, None, None)
            }
            .is_err()
            {
                return false;
            }

            let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || ptr.is_null();
            if frames > 0 {
                if is_silent {
                    let out_frames =
                        resampled_frame_count(frames as usize, self.format.sample_rate);
                    for _ in 0..out_frames {
                        queue.push_back([0.0, 0.0]);
                    }
                } else {
                    let raw_len = (frames as usize) * usize::from(self.format.block_align);
                    // SAFETY: Valid native buffer before `ReleaseBuffer`.
                    let raw = unsafe { std::slice::from_raw_parts(ptr, raw_len) };
                    if self.loopback {
                        decode_native_to_48k_stereo_f32(raw, self.format, queue);
                    } else {
                        decode_mic_native_to_48k_stereo_f32(raw, self.format, queue);
                    }
                }
            }

            // SAFETY: Always releases buffer acquired by `GetBuffer`.
            unsafe {
                let _ = self.capture.ReleaseBuffer(frames);
            }
        }
        while queue.len() > MAX_BACKLOG_FRAMES {
            queue.pop_front();
        }
        true
    }

    fn stop(&self) {
        // SAFETY: Stops active capture client and optional keeper.
        unsafe {
            let _ = self.client.Stop();
        }
        if let Some(ref keeper) = self.keeper {
            keeper.stop();
        }
    }
}

fn is_vk_pressed(vk: u32) -> bool {
    if vk == 0 {
        return false;
    }
    // SAFETY: Read-only Win32 key state query (high bit 0x8000 = currently held down); zero hooks.
    let state = unsafe { GetAsyncKeyState(vk as i32) };
    (state as u16 & 0x8000) != 0
}

fn publish_active_names(
    active_names: &Arc<Mutex<(String, String)>>,
    system_ep: Option<&CaptureEndpointState>,
    mic_ep: Option<&CaptureEndpointState>,
) {
    let mut guard = active_names
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.0 = system_ep.map_or_else(String::new, |e| e.name.clone());
    guard.1 = mic_ep.map_or_else(String::new, |e| e.name.clone());
}

fn run_wasapi_mixer<F>(
    cfg: AudioCaptureConfig,
    live_mix: Arc<Mutex<AudioMixParams>>,
    active_names: Arc<Mutex<(String, String)>>,
    stop: &AtomicBool,
    on_chunk: &mut F,
) -> Result<(), AudioError>
where
    F: FnMut(&PcmAudioChunk),
{
    if !cfg.open_system_loopback && !cfg.open_microphone {
        return Ok(());
    }

    let _com = WinRtGuard::init_mta().map_err(|e| AudioError::ComInit(e.to_string()))?;

    // SAFETY: Standard COM activation of `MMDeviceEnumerator`.
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
    }
    .map_err(|source| AudioError::Win32 {
        context: "CoCreateInstance(MMDeviceEnumerator)",
        source,
    })?;

    let buffer_duration_hns = HNS_PER_SECOND / 5; // 200 ms shared buffer

    let mut system_ep = if cfg.open_system_loopback {
        match CaptureEndpointState::open(
            &enumerator,
            cfg.output_device_id.as_deref(),
            buffer_duration_hns,
            true,
        ) {
            Ok(ep) => Some(ep),
            Err(err) => {
                warn!(error = %err, "failed to open WASAPI loopback endpoint");
                None
            }
        }
    } else {
        None
    };

    let mut mic_ep = if cfg.open_microphone {
        match CaptureEndpointState::open(
            &enumerator,
            cfg.mic_device_id.as_deref(),
            buffer_duration_hns,
            false,
        ) {
            Ok(ep) => Some(ep),
            Err(err) => {
                warn!(error = %err, "failed to open WASAPI microphone endpoint");
                None
            }
        }
    } else {
        None
    };

    publish_active_names(&active_names, system_ep.as_ref(), mic_ep.as_ref());

    info!(
        system_device = system_ep.as_ref().map_or("off", |e| e.name.as_str()),
        mic_device = mic_ep.as_ref().map_or("off", |e| e.name.as_str()),
        "started 10 ms dual-source WASAPI audio mixer"
    );

    let mut sys_queue: VecDeque<[f32; 2]> = VecDeque::with_capacity(MIX_TICK_FRAMES * 8);
    let mut mic_queue: VecDeque<[f32; 2]> = VecDeque::with_capacity(MIX_TICK_FRAMES * 8);
    let mut sys_frame_buf: Vec<[f32; 2]> = vec![[0.0, 0.0]; MIX_TICK_FRAMES];
    let mut mic_frame_buf: Vec<[f32; 2]> = vec![[0.0, 0.0]; MIX_TICK_FRAMES];
    let emit_separate = cfg.separate_tracks && cfg.open_system_loopback && cfg.open_microphone;
    let chunk_byte_cap = MIX_TICK_FRAMES * usize::from(AUDIO_BLOCK_ALIGN);
    let mut chunk_scratch = PcmAudioChunk {
        pts_hns: QpcTimestamp::default(),
        duration_hns: MIX_TICK_HNS,
        pcm_bytes: Vec::with_capacity(chunk_byte_cap),
        mic_pcm_bytes: emit_separate.then(|| Vec::with_capacity(chunk_byte_cap)),
        master_mix_override_pcm: None,
        system_peak_db: -96.0,
        mic_peak_db: -96.0,
        mic_ptt_active: false,
        mic_comp_gr_db: 0.0,
        system_duck_db: 0.0,
        system_duck_gain: 1.0,
        mixer_channel_db: [-96.0; MIXER_CHANNEL_COUNT],
        mixer_submix_db: [-96.0; SUBMIX_BUS_COUNT],
    };
    let mut mic_channel_mapper = MicChannelMapper::default();
    let mut suppressor = MicSuppressorPipeline::default();
    let mut dsp_rack = MicDspRack::default();
    let mut auto_ducker = AutoDucker::default();
    let mut prev_clip_duck_gain: f32 = 1.0;
    let mut vst3_mgr = Vst3SandboxManager::new(std::env::current_exe().unwrap_or_default());
    let mut vst3_cfg = Vst3RackConfig::default();
    let mut seen_vst3_rev: u64 = 0;
    let mut submix_mgr = SubmixRenderManager::new();
    let mut app_frame_bufs: Option<Box<[[[f32; 2]; MIX_TICK_FRAMES]; 4]>> = None;
    let mut clip_mix_buf: Option<Box<[[f32; 2]; MIX_TICK_FRAMES]>> = None;
    let mut mic_monitor_sink: Option<WasapiRenderSink> = None;
    let mut monitor_retry_after = Instant::now();

    let tick = Duration::from_millis(MIX_TICK_MS);
    let stream_start_qpc = query_qpc_timestamp().unwrap_or_default().as_hns();
    let mut emitted_frames: u64 = 0;
    let mut last_device_check = Instant::now();

    while !stop.load(Ordering::Relaxed) {
        thread::sleep(tick);

        // Every ~2 seconds, automatically follow Windows default playback/microphone changes
        // (e.g., switching between HyperX headset and Razer speakers) and recover disconnected devices.
        if last_device_check.elapsed() >= Duration::from_secs(2) {
            last_device_check = Instant::now();
            let mut changed = false;
            if cfg.open_system_loopback
                && reconcile_capture_endpoint(
                    &enumerator,
                    cfg.output_device_id.as_deref(),
                    buffer_duration_hns,
                    true,
                    &mut system_ep,
                    &mut sys_queue,
                )
            {
                if let Some(sink) = mic_monitor_sink.take() {
                    sink.stop();
                }
                changed = true;
            }
            if cfg.open_microphone
                && reconcile_capture_endpoint(
                    &enumerator,
                    cfg.mic_device_id.as_deref(),
                    buffer_duration_hns,
                    false,
                    &mut mic_ep,
                    &mut mic_queue,
                )
            {
                mic_channel_mapper.reset();
                changed = true;
            }
            if changed {
                publish_active_names(&active_names, system_ep.as_ref(), mic_ep.as_ref());
            }
        }

        if let Some(ref ep) = system_ep
            && !ep.drain_into(&mut sys_queue)
        {
            warn!(device = %ep.name, "WASAPI loopback endpoint invalidated; will reconnect");
            ep.stop();
            system_ep = None;
            sys_queue.clear();
            publish_active_names(&active_names, system_ep.as_ref(), mic_ep.as_ref());
        }
        if let Some(ref ep) = mic_ep
            && !ep.drain_into(&mut mic_queue)
        {
            warn!(device = %ep.name, "WASAPI microphone endpoint invalidated; will reconnect");
            ep.stop();
            mic_ep = None;
            mic_queue.clear();
            mic_channel_mapper.reset();
            publish_active_names(&active_names, system_ep.as_ref(), mic_ep.as_ref());
        }

        // Lock 48 kHz emission strictly to QPC elapsed time (with a 20 ms jitter cushion so
        // WASAPI's 10 ms capture packets are always queued before pop_front, eliminating micro-gaps
        // and keeping 0.000% A/V clock drift over 60s-180s buffers on Windows' 15.6 ms timer).
        let now_qpc = query_qpc_timestamp().unwrap_or_default().as_hns();
        let elapsed_hns = now_qpc.saturating_sub(stream_start_qpc).max(0) as u128;
        let raw_target_frames =
            ((elapsed_hns * u128::from(AUDIO_SAMPLE_RATE)) / (HNS_PER_SECOND as u128)) as u64;
        let target_frames = raw_target_frames.saturating_sub((MIX_TICK_FRAMES as u64) * 2);

        // If the process stalled for > 500 ms (e.g. sleep/wake), snap forward rather than
        // emitting a huge burst of silence.
        let pending_frames = target_frames.saturating_sub(emitted_frames);
        if pending_frames > u64::from(AUDIO_SAMPLE_RATE) / 2 {
            emitted_frames = target_frames.saturating_sub(MIX_TICK_FRAMES as u64);
        }

        let mix = *live_mix
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref bridge) = cfg.vst3_bridge {
            let reload = bridge.reload_requested.swap(false, Ordering::AcqRel);
            if reload {
                vst3_mgr.reset_and_reload();
            }
            let cur_rev = bridge.config_rev.load(Ordering::Acquire);
            let rev_changed = cur_rev != seen_vst3_rev;
            if rev_changed {
                seen_vst3_rev = cur_rev;
                vst3_cfg = bridge
                    .config
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
            }
            // Strictly non-blocking: only poll `sync_config` when config changed, reloading, or
            // a background worker load is in flight (0 mutex locks/allocs in steady-state ticks!).
            if (reload || rev_changed || vst3_mgr.is_reconciling())
                && vst3_mgr.sync_config(&vst3_cfg)
            {
                *bridge
                    .statuses
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    vst3_mgr.runtime_statuses();
            }
        }
        let sys_gain = mix.system_gain();
        let mic_gain = mix.mic_gain();
        let mic_transmitting = match mix.mic_mode {
            MicInputMode::Off => false,
            MicInputMode::AlwaysOn => true,
            MicInputMode::PushToTalk => is_vk_pressed(mix.mic_ptt_vk),
        };
        let submix_endpoints: [Option<String>; SUBMIX_BUS_COUNT] = if mix.routing_matrix.enabled {
            if let Some(ref bus) = cfg.per_app_live_bus {
                bus.set_active(true);
            }
            cfg.submix_endpoints
                .as_ref()
                .map(|ep| {
                    ep.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone()
                })
                .unwrap_or_else(|| std::array::from_fn(|_| None))
        } else {
            submix_mgr.close_all();
            app_frame_bufs = None;
            clip_mix_buf = None;
            if let Some(ref bus) = cfg.per_app_live_bus {
                bus.set_active(false);
            }
            std::array::from_fn(|_| None)
        };

        // Lazily open/close live "Hear yourself" sidetone sink with zero overhead when off.
        let want_monitor = mix.mic_monitor && cfg.open_microphone && mix.mic_mode.is_enabled();
        if want_monitor {
            if mic_monitor_sink.is_none() && Instant::now() >= monitor_retry_after {
                match WasapiRenderSink::open(
                    &enumerator,
                    cfg.output_device_id.as_deref(),
                    "Default Playback",
                    "mic-monitor",
                ) {
                    Ok(sink) => mic_monitor_sink = Some(sink),
                    Err(err) => {
                        warn!(error = %err, "failed to open live mic monitor playback sink");
                        monitor_retry_after = Instant::now() + Duration::from_secs(2);
                    }
                }
            }
        } else if let Some(sink) = mic_monitor_sink.take() {
            sink.stop();
        }

        while emitted_frames + (MIX_TICK_FRAMES as u64) <= target_frames {
            let chunk_pts_hns = stream_start_qpc
                + ((u128::from(emitted_frames) * (HNS_PER_SECOND as u128))
                    / u128::from(AUDIO_SAMPLE_RATE)) as i64;
            emitted_frames += MIX_TICK_FRAMES as u64;

            // Pull exact 10 ms / 480-frame microphone block, map mono/channel routing before gain
            // so 1-sided stereo/multi-channel audio interfaces (e.g. XLR Input 1 on Left only)
            // center cleanly at full volume in both ears, then run noise suppression + DSP rack.
            for slot in &mut mic_frame_buf {
                *slot = mic_queue.pop_front().unwrap_or([0.0, 0.0]);
            }
            if mix.mic_mode != MicInputMode::Off {
                mic_channel_mapper.process_10ms_48k(mix.mic_channel_mode, &mut mic_frame_buf);
            }
            for slot in &mut mic_frame_buf {
                slot[0] *= mic_gain;
                slot[1] *= mic_gain;
            }
            let dsp_tel = if mix.mic_mode != MicInputMode::Off {
                suppressor.process(mix.mic_noise_suppression, &mut mic_frame_buf);
                dsp_rack.process_10ms_48k(&mix.mic_dsp, &mut mic_frame_buf)
            } else {
                let mut off = mix.mic_dsp;
                off.enabled = false;
                dsp_rack.process_10ms_48k(&off, &mut mic_frame_buf)
            };
            if vst3_mgr.has_live_worker()
                && mix.mic_mode != MicInputMode::Off
                && vst3_mgr.process_channel_block(
                    &vst3_cfg,
                    MixerChannelId::Microphone,
                    &mut mic_frame_buf,
                )
                && let Some(ref bridge) = cfg.vst3_bridge
            {
                *bridge
                    .statuses
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    vst3_mgr.runtime_statuses();
            }

            // Route processed mic frames to live "Hear yourself" sink when active (previews DSP live!).
            if let Some(ref sink) = mic_monitor_sink {
                let ok = if mic_transmitting {
                    sink.write_48k_stereo(&mic_frame_buf)
                } else {
                    static SILENCE_10MS: [[f32; 2]; MIX_TICK_FRAMES] =
                        [[0.0, 0.0]; MIX_TICK_FRAMES];
                    sink.write_48k_stereo(&SILENCE_10MS)
                };
                if !ok {
                    sink.stop();
                    mic_monitor_sink = None;
                    monitor_retry_after = Instant::now() + Duration::from_secs(1);
                }
            }

            // Pull exact 10 ms / 480-frame system loopback block and run sidechain auto-ducking.
            for slot in &mut sys_frame_buf {
                let [sl, sr] = sys_queue.pop_front().unwrap_or([0.0, 0.0]);
                *slot = [sl * sys_gain, sr * sys_gain];
            }
            if vst3_mgr.has_live_worker()
                && cfg.open_system_loopback
                && vst3_mgr.process_channel_block(
                    &vst3_cfg,
                    MixerChannelId::DesktopOther,
                    &mut sys_frame_buf,
                )
                && let Some(ref bridge) = cfg.vst3_bridge
            {
                *bridge
                    .statuses
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    vst3_mgr.runtime_statuses();
            }
            let duck_tel = auto_ducker.process_10ms_48k(
                &mix.auto_duck,
                &mic_frame_buf,
                mic_transmitting && mix.mic_mode != MicInputMode::Off,
                (!cfg.preserve_raw_desktop_pcm).then_some(sys_frame_buf.as_mut_slice()),
            );

            chunk_scratch.pcm_bytes.clear();
            if let Some(ref mut mic_buf) = chunk_scratch.mic_pcm_bytes {
                mic_buf.clear();
            }
            let mut sys_peak = 0.0_f32;
            let mut mic_peak = 0.0_f32;
            let mut mixer_channel_db = [-96.0_f32; MIXER_CHANNEL_COUNT];
            let mut mixer_submix_db = [-96.0_f32; SUBMIX_BUS_COUNT];

            for (&[sl_g, sr_g], &[ml_g, mr_g]) in sys_frame_buf.iter().zip(mic_frame_buf.iter()) {
                sys_peak = sys_peak.max(sl_g.abs()).max(sr_g.abs());
                if mix.mic_mode != MicInputMode::Off {
                    mic_peak = mic_peak.max(ml_g.abs()).max(mr_g.abs());
                }
            }

            if mix.routing_matrix.enabled {
                let app_bufs = app_frame_bufs
                    .get_or_insert_with(|| Box::new([[[0.0, 0.0]; MIX_TICK_FRAMES]; 4]));
                let mut has_app = [false; 4];
                if let Some(ref bus) = cfg.per_app_live_bus {
                    bus.pop_10ms_all(app_bufs, &mut has_app);
                }
                if vst3_mgr.has_live_worker() {
                    let mut vst3_dirty = false;
                    for (ch_idx, ch) in MixerChannelId::GROUPABLE_APP_CHANNELS.iter().enumerate() {
                        if has_app[ch_idx]
                            && vst3_mgr.process_channel_block(&vst3_cfg, *ch, &mut app_bufs[ch_idx])
                        {
                            vst3_dirty = true;
                        }
                    }
                    if vst3_dirty && let Some(ref bridge) = cfg.vst3_bridge {
                        *bridge
                            .statuses
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            vst3_mgr.runtime_statuses();
                    }
                }

                for ch_idx in 0..4 {
                    if has_app[ch_idx] {
                        let mut p = 0.0_f32;
                        for &[l, r] in &app_bufs[ch_idx] {
                            p = p.max(l.abs()).max(r.abs());
                        }
                        mixer_channel_db[ch_idx] = linear_peak_to_db(p);
                    }
                }
                mixer_channel_db[MixerChannelId::DesktopOther.index()] =
                    linear_peak_to_db(sys_peak);
                mixer_channel_db[MixerChannelId::Microphone.index()] = linear_peak_to_db(mic_peak);

                let mic_live_slice: Option<&[[f32; 2]]> = (mic_transmitting
                    && mix.mic_mode != MicInputMode::Off)
                    .then_some(mic_frame_buf.as_slice());
                let channel_refs: [Option<&[[f32; 2]]>; MIXER_CHANNEL_COUNT] = [
                    has_app[0].then_some(app_bufs[0].as_slice()),
                    has_app[1].then_some(app_bufs[1].as_slice()),
                    has_app[2].then_some(app_bufs[2].as_slice()),
                    has_app[3].then_some(app_bufs[3].as_slice()),
                    cfg.open_system_loopback.then_some(sys_frame_buf.as_slice()),
                    mic_live_slice,
                ];

                // Route live WASAPI output submixes (MonitorMix, StreamMix, VodMix, VoiceMix).
                submix_mgr.process_live_outputs(
                    &enumerator,
                    &mix.routing_matrix,
                    &submix_endpoints,
                    system_ep.as_ref().map(|e| e.id.as_str()),
                    &channel_refs,
                    &mut mixer_submix_db,
                );

                // Compute ClipMix (Bus 0): when `DesktopOther` is routed to ClipMix, avoid
                // double-summing isolated app stems on top of DesktopAll! When `DesktopOther`
                // is unrouted (e.g. Streaming / CleanVod / Meeting), synthesize ClipMix cleanly
                // from the routed isolated app stems + Microphone.
                let clip_buf =
                    clip_mix_buf.get_or_insert_with(|| Box::new([[0.0, 0.0]; MIX_TICK_FRAMES]));
                let clip_channels: [Option<&[[f32; 2]]>; MIXER_CHANNEL_COUNT] =
                    if mix.routing_matrix.clip_mix_uses_isolated_stems() {
                        channel_refs
                    } else {
                        [None, None, None, None, channel_refs[4], channel_refs[5]]
                    };
                let clip_peak = mix_submix_bus_block(
                    &mix.routing_matrix,
                    SubmixBus::ClipMix,
                    &clip_channels,
                    false,
                    clip_buf.as_mut_slice(),
                );
                // Apply smooth per-sample ramped auto-ducking attenuation to ClipMix if in
                // `preserve_raw_desktop_pcm` mode and non-mic sources are active.
                if cfg.preserve_raw_desktop_pcm
                    && (prev_clip_duck_gain < 0.999 || duck_tel.end_gain < 0.999)
                {
                    let start_g = prev_clip_duck_gain;
                    let end_g = duck_tel.end_gain;
                    let inv_span = if clip_buf.len() > 1 {
                        1.0 / ((clip_buf.len() - 1) as f32)
                    } else {
                        0.0
                    };
                    let mic_clip_g = mix
                        .routing_matrix
                        .effective_gain(MixerChannelId::Microphone, SubmixBus::ClipMix);
                    for (idx, slot) in clip_buf.iter_mut().enumerate() {
                        let g = start_g + (end_g - start_g) * ((idx as f32) * inv_span);
                        let (ml, mr) = if mic_transmitting && mix.mic_mode != MicInputMode::Off {
                            (
                                mic_frame_buf[idx][0] * mic_clip_g,
                                mic_frame_buf[idx][1] * mic_clip_g,
                            )
                        } else {
                            (0.0, 0.0)
                        };
                        slot[0] = ((slot[0] - ml) * g + ml).clamp(-1.0, 1.0);
                        slot[1] = ((slot[1] - mr) * g + mr).clamp(-1.0, 1.0);
                    }
                }
                prev_clip_duck_gain = duck_tel.end_gain;
                mixer_submix_db[SubmixBus::ClipMix.index()] = linear_peak_to_db(clip_peak);

                if let Some(ref mut mic_buf) = chunk_scratch.mic_pcm_bytes {
                    write_separate_sys_and_mic_pcm(
                        &mut chunk_scratch.pcm_bytes,
                        mic_buf,
                        &sys_frame_buf,
                        &mic_frame_buf,
                        mic_transmitting,
                    );
                    if cfg.preserve_raw_desktop_pcm {
                        write_override_pcm(
                            &mut chunk_scratch.master_mix_override_pcm,
                            chunk_byte_cap,
                            clip_buf.as_slice(),
                        );
                    } else {
                        chunk_scratch.master_mix_override_pcm = None;
                    }
                } else if cfg.preserve_raw_desktop_pcm && cfg.open_system_loopback {
                    // Desktop-only 7-track mode with active routing matrix: keep raw `DesktopAll`
                    // untouched in `pcm_bytes` and send routed `ClipMix` via `master_mix_override_pcm`.
                    write_stereo_f32_as_i16_le(&mut chunk_scratch.pcm_bytes, &sys_frame_buf);
                    write_override_pcm(
                        &mut chunk_scratch.master_mix_override_pcm,
                        chunk_byte_cap,
                        clip_buf.as_slice(),
                    );
                } else {
                    chunk_scratch.master_mix_override_pcm = None;
                    write_stereo_f32_as_i16_le(&mut chunk_scratch.pcm_bytes, clip_buf.as_slice());
                }
            } else {
                prev_clip_duck_gain = duck_tel.end_gain;
                chunk_scratch.master_mix_override_pcm = None;
                if let Some(ref mut mic_buf) = chunk_scratch.mic_pcm_bytes {
                    write_separate_sys_and_mic_pcm(
                        &mut chunk_scratch.pcm_bytes,
                        mic_buf,
                        &sys_frame_buf,
                        &mic_frame_buf,
                        mic_transmitting,
                    );
                } else {
                    for (&[sl_g, sr_g], &[ml_g, mr_g]) in
                        sys_frame_buf.iter().zip(mic_frame_buf.iter())
                    {
                        let (add_l, add_r) = if mic_transmitting {
                            (ml_g, mr_g)
                        } else {
                            (0.0, 0.0)
                        };
                        let out_l = (sl_g + add_l).clamp(-1.0, 1.0);
                        let out_r = (sr_g + add_r).clamp(-1.0, 1.0);
                        chunk_scratch
                            .pcm_bytes
                            .extend_from_slice(&f32_to_i16(out_l).to_le_bytes());
                        chunk_scratch
                            .pcm_bytes
                            .extend_from_slice(&f32_to_i16(out_r).to_le_bytes());
                    }
                }
            }

            if cfg.preserve_raw_desktop_pcm && duck_tel.end_gain < 0.999 {
                sys_peak *= duck_tel.end_gain;
            }

            chunk_scratch.pts_hns = QpcTimestamp::from_hns(chunk_pts_hns);
            chunk_scratch.system_peak_db = linear_peak_to_db(sys_peak);
            chunk_scratch.mic_peak_db = linear_peak_to_db(mic_peak);
            chunk_scratch.mic_ptt_active = mic_transmitting;
            chunk_scratch.mic_comp_gr_db = dsp_tel.gain_reduction_db;
            chunk_scratch.system_duck_db = duck_tel.attenuation_db;
            chunk_scratch.system_duck_gain = duck_tel.end_gain;
            chunk_scratch.mixer_channel_db = mixer_channel_db;
            chunk_scratch.mixer_submix_db = mixer_submix_db;
            on_chunk(&chunk_scratch);
        }
    }

    vst3_mgr.shutdown_worker();
    submix_mgr.close_all();
    if let Some(ref bus) = cfg.per_app_live_bus {
        bus.set_active(false);
    }

    if let Some(sink) = mic_monitor_sink {
        sink.stop();
    }
    if let Some(ep) = system_ep {
        ep.stop();
    }
    if let Some(ep) = mic_ep {
        ep.stop();
    }
    Ok(())
}

pub(crate) fn linear_peak_to_db(peak: f32) -> f32 {
    if peak <= 1e-5 {
        -96.0
    } else {
        (20.0 * peak.log10()).clamp(-96.0, 0.0)
    }
}

fn resampled_frame_count(in_frames: usize, src_rate: u32) -> usize {
    if src_rate == AUDIO_SAMPLE_RATE || src_rate == 0 {
        in_frames
    } else {
        ((in_frames as u64 * u64::from(AUDIO_SAMPLE_RATE)) / u64::from(src_rate)).max(1) as usize
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum MonoChannelDetect {
    #[default]
    Unknown,
    LeftOnly,
    RightOnly,
    Dual,
}

/// Stateful real-time microphone channel mapper (`Mono` / `Left` / `Right` / `Stereo`).
///
/// In [`MicChannelMode::Mono`] (default), detects single-sided 2-channel or multi-channel audio
/// interface inputs (such as XLR interfaces where Input 1 is Left-only and Input 2 is unplugged)
/// on the first active 10 ms speech block, smoothly slews weights to `(1.0, 0.0)` or `(0.0, 1.0)`
/// while maintaining `w_l + w_r == 1.0` at every sample (click-free and clip-free), and latches
/// across speech pauses to prevent gain pumping. Dual-mono and stereo sources use `(0.5, 0.5)` so
/// dual-mono stays at unity 0 dB and two simultaneous inputs never clip.
#[derive(Clone, Copy, Debug)]
pub struct MicChannelMapper {
    detect: MonoChannelDetect,
    w_l: f32,
    dual_dead_right_ticks: u16,
    dual_dead_left_ticks: u16,
}

impl Default for MicChannelMapper {
    fn default() -> Self {
        Self {
            detect: MonoChannelDetect::Unknown,
            w_l: 0.5,
            dual_dead_right_ticks: 0,
            dual_dead_left_ticks: 0,
        }
    }
}

impl MicChannelMapper {
    /// Reset learned channel balance (called when the microphone endpoint changes or reconnects).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Map one 10 ms (`480`-frame @ 48 kHz) stereo microphone block in-place according to `mode`.
    pub fn process_10ms_48k(&mut self, mode: MicChannelMode, frames: &mut [[f32; 2]]) {
        if frames.is_empty() {
            return;
        }
        if mode == MicChannelMode::Stereo {
            self.reset();
            return;
        }

        const ACTIVE_RMS: f32 = 0.001; // -60 dBFS (catches quiet dynamic mics like SM7B before boost)
        const DUAL_ACTIVE_RMS: f32 = 0.003; // -50 dBFS (prevents preamp/room noise floor entering Dual)
        const ONE_SIDED_RATIO: f32 = 0.08; // -22 dB separation between active & silent channel
        const DUAL_DEAD_RMS: f32 = 0.002; // -54 dBFS ceiling for an unplugged/silent channel
        const DUAL_DEAD_RATIO: f32 = 0.04; // -28 dB separation before leaving Dual mode
        const DUAL_DEAD_HOLD_TICKS: u16 = 200; // 2.0 s of active speech before leaving Dual
        const MAX_WEIGHT_STEP: f32 = 1.0 / 240.0; // 5 ms full 0->1 slew (2.5 ms for 0.5->1.0)

        let target_l = match mode {
            MicChannelMode::Left => {
                self.detect = MonoChannelDetect::Unknown;
                self.dual_dead_right_ticks = 0;
                self.dual_dead_left_ticks = 0;
                1.0
            }
            MicChannelMode::Right => {
                self.detect = MonoChannelDetect::Unknown;
                self.dual_dead_right_ticks = 0;
                self.dual_dead_left_ticks = 0;
                0.0
            }
            MicChannelMode::Mono => {
                let (rms_l, rms_r) = block_channel_rms(frames);
                let left_active = rms_l >= ACTIVE_RMS;
                let right_active = rms_r >= ACTIVE_RMS;
                let left_only = left_active && rms_r <= rms_l * ONE_SIDED_RATIO;
                let right_only = right_active && rms_l <= rms_r * ONE_SIDED_RATIO;
                let both_active = rms_l >= DUAL_ACTIVE_RMS
                    && rms_r >= DUAL_ACTIVE_RMS
                    && !left_only
                    && !right_only;

                match self.detect {
                    MonoChannelDetect::Unknown => {
                        if left_only {
                            self.detect = MonoChannelDetect::LeftOnly;
                        } else if right_only {
                            self.detect = MonoChannelDetect::RightOnly;
                        } else if both_active {
                            self.detect = MonoChannelDetect::Dual;
                        }
                    }
                    MonoChannelDetect::LeftOnly => {
                        if both_active {
                            self.detect = MonoChannelDetect::Dual;
                            self.dual_dead_right_ticks = 0;
                            self.dual_dead_left_ticks = 0;
                        } else if right_only {
                            self.detect = MonoChannelDetect::RightOnly;
                        }
                    }
                    MonoChannelDetect::RightOnly => {
                        if both_active {
                            self.detect = MonoChannelDetect::Dual;
                            self.dual_dead_right_ticks = 0;
                            self.dual_dead_left_ticks = 0;
                        } else if left_only {
                            self.detect = MonoChannelDetect::LeftOnly;
                        }
                    }
                    MonoChannelDetect::Dual => {
                        if left_active && rms_r <= DUAL_DEAD_RMS && rms_r <= rms_l * DUAL_DEAD_RATIO
                        {
                            self.dual_dead_right_ticks =
                                self.dual_dead_right_ticks.saturating_add(1);
                            self.dual_dead_left_ticks = 0;
                            if self.dual_dead_right_ticks >= DUAL_DEAD_HOLD_TICKS {
                                self.detect = MonoChannelDetect::LeftOnly;
                                self.dual_dead_right_ticks = 0;
                            }
                        } else if right_active
                            && rms_l <= DUAL_DEAD_RMS
                            && rms_l <= rms_r * DUAL_DEAD_RATIO
                        {
                            self.dual_dead_left_ticks = self.dual_dead_left_ticks.saturating_add(1);
                            self.dual_dead_right_ticks = 0;
                            if self.dual_dead_left_ticks >= DUAL_DEAD_HOLD_TICKS {
                                self.detect = MonoChannelDetect::RightOnly;
                                self.dual_dead_left_ticks = 0;
                            }
                        } else if left_active || right_active {
                            self.dual_dead_right_ticks = 0;
                            self.dual_dead_left_ticks = 0;
                        }
                    }
                }

                match self.detect {
                    MonoChannelDetect::LeftOnly => 1.0,
                    MonoChannelDetect::RightOnly => 0.0,
                    MonoChannelDetect::Unknown | MonoChannelDetect::Dual => 0.5,
                }
            }
            MicChannelMode::Stereo => unreachable!(),
        };

        if (self.w_l - target_l).abs() < 1e-6 {
            self.w_l = target_l;
            if target_l >= 0.999 {
                for slot in frames.iter_mut() {
                    let m = slot[0];
                    *slot = [m, m];
                }
            } else if target_l <= 0.001 {
                for slot in frames.iter_mut() {
                    let m = slot[1];
                    *slot = [m, m];
                }
            } else {
                for slot in frames.iter_mut() {
                    let m = (slot[0] + slot[1]) * 0.5;
                    *slot = [m, m];
                }
            }
        } else {
            for slot in frames.iter_mut() {
                let step = (target_l - self.w_l).clamp(-MAX_WEIGHT_STEP, MAX_WEIGHT_STEP);
                self.w_l += step;
                let w_r = 1.0 - self.w_l;
                let m = (slot[0] * self.w_l + slot[1] * w_r).clamp(-1.0, 1.0);
                *slot = [m, m];
            }
        }
    }
}

fn block_channel_rms(frames: &[[f32; 2]]) -> (f32, f32) {
    let inv_n = 1.0 / (frames.len() as f32);
    // For full 10 ms blocks (>= 128 frames), subtract the block DC mean so a constant ADC DC
    // offset on an unplugged interface input never registers as live speech energy.
    let (mean_l, mean_r) = if frames.len() >= 128 {
        let mut sum_l = 0.0_f32;
        let mut sum_r = 0.0_f32;
        for &[l, r] in frames {
            sum_l += l;
            sum_r += r;
        }
        (sum_l * inv_n, sum_r * inv_n)
    } else {
        (0.0, 0.0)
    };
    let mut energy_l = 0.0_f32;
    let mut energy_r = 0.0_f32;
    for &[l, r] in frames {
        let dl = l - mean_l;
        let dr = r - mean_r;
        energy_l += dl * dl;
        energy_r += dr * dr;
    }
    ((energy_l * inv_n).sqrt(), (energy_r * inv_n).sqrt())
}

fn resample_stereo_to_48k(stereo_f32: &[[f32; 2]], src_rate: u32, out: &mut VecDeque<[f32; 2]>) {
    let in_frames = stereo_f32.len();
    if in_frames == 0 {
        return;
    }
    let out_frames = resampled_frame_count(in_frames, src_rate);
    let ratio = f64::from(src_rate) / f64::from(AUDIO_SAMPLE_RATE);
    let max_idx = (in_frames - 1) as f64;
    for i in 0..out_frames {
        let src_pos = (i as f64 * ratio).min(max_idx);
        let idx0 = src_pos as usize;
        let idx1 = (idx0 + 1).min(in_frames - 1);
        let frac = (src_pos - idx0 as f64) as f32;
        let l = stereo_f32[idx0][0] * (1.0 - frac) + stereo_f32[idx1][0] * frac;
        let r = stereo_f32[idx0][1] * (1.0 - frac) + stereo_f32[idx1][1] * frac;
        out.push_back([l, r]);
    }
}

/// Decode a native WASAPI microphone (`eCapture`) mix-format buffer into 48 kHz stereo `f32`
/// frames appended to `out`.
///
/// Unlike render loopback [`decode_native_to_48k_stereo_f32`], multi-channel (`ch >= 3`) capture
/// devices (such as 4/6/8-channel XLR audio interfaces or 4-channel laptop mic arrays) are NOT
/// passed through a home-theater 5.1/7.1 surround matrix (which would drop channel 3 as LFE).
/// Instead, active even/odd channels are normalized per parity group so every physical input is
/// captured at unity gain without clipping beamforming mic arrays, before [`MicChannelMapper`]
/// centers the result according to the user's selected [`MicChannelMode`].
pub fn decode_mic_native_to_48k_stereo_f32(
    raw: &[u8],
    fmt: MixFormatInfo,
    out: &mut VecDeque<[f32; 2]>,
) {
    let block = usize::from(fmt.block_align);
    let ch = usize::from(fmt.channels);
    if block == 0 || ch == 0 || raw.len() < block {
        return;
    }
    if ch <= 2 {
        decode_native_to_48k_stereo_f32(raw, fmt, out);
        return;
    }

    let in_frames = raw.len() / block;
    let bytes_per_sample = block / ch;
    let direct_48k = fmt.sample_rate == AUDIO_SAMPLE_RATE || in_frames <= 1;
    let mut stereo_f32: Vec<[f32; 2]> = if direct_48k {
        Vec::new()
    } else {
        Vec::with_capacity(in_frames)
    };

    const MAX_CAPTURE_CH: usize = 32;
    let ch_used = ch.min(MAX_CAPTURE_CH);
    let mut ch_peaks = [0.0_f32; MAX_CAPTURE_CH];
    if in_frames >= 2 {
        let mut ch_min = [f32::INFINITY; MAX_CAPTURE_CH];
        let mut ch_max = [f32::NEG_INFINITY; MAX_CAPTURE_CH];
        for f in 0..in_frames {
            let frame_slice = &raw[f * block..(f + 1) * block];
            for c in 0..ch_used {
                let off = c * bytes_per_sample;
                let v = read_sample_f32(&frame_slice[off..off + bytes_per_sample], fmt);
                if v < ch_min[c] {
                    ch_min[c] = v;
                }
                if v > ch_max[c] {
                    ch_max[c] = v;
                }
            }
        }
        for c in 0..ch_used {
            ch_peaks[c] = (ch_max[c] - ch_min[c]) * 0.5;
        }
    } else {
        let frame_slice = &raw[..block];
        for (c, peak) in ch_peaks[..ch_used].iter_mut().enumerate() {
            let off = c * bytes_per_sample;
            *peak = read_sample_f32(&frame_slice[off..off + bytes_per_sample], fmt).abs();
        }
    }

    let mut even_max = 0.0_f32;
    let mut odd_max = 0.0_f32;
    let mut total_even = 0_usize;
    let mut total_odd = 0_usize;
    for (c, &peak) in ch_peaks[..ch_used].iter().enumerate() {
        if c % 2 == 0 {
            total_even += 1;
            even_max = even_max.max(peak);
        } else {
            total_odd += 1;
            odd_max = odd_max.max(peak);
        }
    }

    let even_thresh = (even_max * 0.05).max(1e-4);
    let odd_thresh = (odd_max * 0.05).max(1e-4);
    let mut active_even = 0_usize;
    let mut active_odd = 0_usize;
    for (c, &peak) in ch_peaks[..ch_used].iter().enumerate() {
        if c % 2 == 0 {
            if peak >= even_thresh {
                active_even += 1;
            }
        } else if peak >= odd_thresh {
            active_odd += 1;
        }
    }

    let mut weights = [0.0_f32; MAX_CAPTURE_CH];
    for c in 0..ch_used {
        if c % 2 == 0 {
            weights[c] = if active_even > 0 {
                if ch_peaks[c] >= even_thresh {
                    1.0 / (active_even as f32)
                } else {
                    0.0
                }
            } else if total_even > 0 {
                1.0 / (total_even as f32)
            } else {
                0.0
            };
        } else {
            weights[c] = if active_odd > 0 {
                if ch_peaks[c] >= odd_thresh {
                    1.0 / (active_odd as f32)
                } else {
                    0.0
                }
            } else if total_odd > 0 {
                1.0 / (total_odd as f32)
            } else {
                0.0
            };
        }
    }

    for f in 0..in_frames {
        let frame_slice = &raw[f * block..(f + 1) * block];
        let mut l_acc = 0.0_f32;
        let mut r_acc = 0.0_f32;
        for (c, &w) in weights[..ch_used].iter().enumerate() {
            if w <= 0.0 {
                continue;
            }
            let off = c * bytes_per_sample;
            let s = read_sample_f32(&frame_slice[off..off + bytes_per_sample], fmt) * w;
            if c % 2 == 0 {
                l_acc += s;
            } else {
                r_acc += s;
            }
        }
        let pair = [l_acc.clamp(-1.0, 1.0), r_acc.clamp(-1.0, 1.0)];
        if direct_48k {
            out.push_back(pair);
        } else {
            stereo_f32.push(pair);
        }
    }

    if !direct_48k {
        resample_stereo_to_48k(&stereo_f32, fmt.sample_rate, out);
    }
}

/// Decode a native WASAPI mix-format buffer into 48 kHz stereo `f32` frames appended to `out`.
pub fn decode_native_to_48k_stereo_f32(
    raw: &[u8],
    fmt: MixFormatInfo,
    out: &mut VecDeque<[f32; 2]>,
) {
    let block = usize::from(fmt.block_align);
    let ch = usize::from(fmt.channels);
    if block == 0 || ch == 0 || raw.len() < block {
        return;
    }
    let in_frames = raw.len() / block;
    let bytes_per_sample = block / ch;
    let direct_48k = fmt.sample_rate == AUDIO_SAMPLE_RATE || in_frames <= 1;
    let mut stereo_f32: Vec<[f32; 2]> = if direct_48k {
        Vec::new()
    } else {
        Vec::with_capacity(in_frames)
    };

    for f in 0..in_frames {
        let frame_slice = &raw[f * block..(f + 1) * block];
        let sample = |c: usize| -> f32 {
            let off = c * bytes_per_sample;
            read_sample_f32(&frame_slice[off..off + bytes_per_sample], fmt)
        };

        let (l, r) = match ch {
            1 => {
                let m = sample(0);
                (m, m)
            }
            2 => (sample(0), sample(1)),
            6..=8 => {
                let fl = sample(0);
                let fr = sample(1);
                let fc = sample(2);
                let bl = sample(4);
                let br = sample(5);
                let (sl, sr) = if ch >= 8 {
                    (sample(6), sample(7))
                } else {
                    (0.0, 0.0)
                };
                (
                    (fl + 0.707 * fc + 0.5 * bl + 0.5 * sl).clamp(-1.0, 1.0),
                    (fr + 0.707 * fc + 0.5 * br + 0.5 * sr).clamp(-1.0, 1.0),
                )
            }
            _ => {
                let mut l_acc = sample(0);
                let mut r_acc = sample(1);
                for c in 2..ch {
                    let v = sample(c) * 0.5;
                    if c % 2 == 0 {
                        l_acc += v;
                    } else {
                        r_acc += v;
                    }
                }
                (l_acc.clamp(-1.0, 1.0), r_acc.clamp(-1.0, 1.0))
            }
        };
        if direct_48k {
            out.push_back([l, r]);
        } else {
            stereo_f32.push([l, r]);
        }
    }

    if !direct_48k {
        resample_stereo_to_48k(&stereo_f32, fmt.sample_rate, out);
    }
}

fn read_sample_f32(bytes: &[u8], fmt: MixFormatInfo) -> f32 {
    if fmt.is_float && bytes.len() >= 4 {
        let v = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        return if v.is_finite() {
            v.clamp(-1.0, 1.0)
        } else {
            0.0
        };
    }
    match bytes.len() {
        2 => f32::from(i16::from_le_bytes([bytes[0], bytes[1]])) / 32_768.0,
        3 => {
            let sign = if (bytes[2] & 0x80) != 0 { 0xFF } else { 0x00 };
            let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], sign]);
            (v as f32) / 8_388_608.0
        }
        4 => {
            let v = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            (v as f32) / 2_147_483_648.0
        }
        _ => 0.0,
    }
}

fn reconcile_capture_endpoint(
    enumerator: &IMMDeviceEnumerator,
    configured_id: Option<&str>,
    buffer_duration_hns: i64,
    loopback: bool,
    endpoint: &mut Option<CaptureEndpointState>,
    queue: &mut VecDeque<[f32; 2]>,
) -> bool {
    let flow = if loopback { eRender } else { eCapture };
    let need_reopen = if configured_id.is_none() {
        let cur_default = get_default_device_id(enumerator, flow);
        match (&*endpoint, &cur_default) {
            (Some(ep), Some(def_id)) => ep.id != *def_id,
            (None, Some(_)) => true,
            _ => false,
        }
    } else {
        endpoint.is_none()
    };
    if !need_reopen {
        return false;
    }
    if let Some(old) = endpoint.take() {
        old.stop();
    }
    queue.clear();
    if let Ok(ep) =
        CaptureEndpointState::open(enumerator, configured_id, buffer_duration_hns, loopback)
    {
        let kind = if loopback { "loopback" } else { "microphone" };
        info!(device = %ep.name, kind, "hot-switched WASAPI capture endpoint");
        *endpoint = Some(ep);
        true
    } else {
        false
    }
}

#[inline]
fn write_stereo_f32_as_i16_le(dst: &mut Vec<u8>, frames: &[[f32; 2]]) {
    for &[l, r] in frames {
        dst.extend_from_slice(&f32_to_i16(l).to_le_bytes());
        dst.extend_from_slice(&f32_to_i16(r).to_le_bytes());
    }
}

#[inline]
fn write_override_pcm(override_slot: &mut Option<Vec<u8>>, cap: usize, frames: &[[f32; 2]]) {
    let ov = override_slot.get_or_insert_with(|| Vec::with_capacity(cap));
    ov.clear();
    write_stereo_f32_as_i16_le(ov, frames);
}

#[inline]
fn write_separate_sys_and_mic_pcm(
    sys_dst: &mut Vec<u8>,
    mic_dst: &mut Vec<u8>,
    sys_frames: &[[f32; 2]],
    mic_frames: &[[f32; 2]],
    mic_transmitting: bool,
) {
    for (&[sl_g, sr_g], &[ml_g, mr_g]) in sys_frames.iter().zip(mic_frames.iter()) {
        let (add_l, add_r) = if mic_transmitting {
            (ml_g, mr_g)
        } else {
            (0.0, 0.0)
        };
        sys_dst.extend_from_slice(&f32_to_i16(sl_g).to_le_bytes());
        sys_dst.extend_from_slice(&f32_to_i16(sr_g).to_le_bytes());
        mic_dst.extend_from_slice(&f32_to_i16(add_l).to_le_bytes());
        mic_dst.extend_from_slice(&f32_to_i16(add_r).to_le_bytes());
    }
}

fn f32_to_i16(v: f32) -> i16 {
    (v.clamp(-1.0, 1.0) * 32_767.0).round() as i16
}

/// Encode 48 kHz stereo `f32` frames into a playback endpoint's native WASAPI mix format buffer.
pub fn encode_48k_stereo_f32_to_native(
    frames_48k: &[[f32; 2]],
    fmt: MixFormatInfo,
    dst: &mut [u8],
) {
    let block = usize::from(fmt.block_align);
    let ch = usize::from(fmt.channels);
    if block == 0 || ch == 0 || frames_48k.is_empty() {
        return;
    }
    let out_frames = dst.len() / block;
    if out_frames == 0 {
        return;
    }
    let bytes_per_sample = block / ch;
    let in_len = frames_48k.len();
    let ratio = (in_len as f64) / (out_frames as f64);

    for i in 0..out_frames {
        let src_pos = ((i as f64) * ratio).min((in_len - 1) as f64);
        let idx0 = src_pos as usize;
        let idx1 = (idx0 + 1).min(in_len - 1);
        let frac = (src_pos - idx0 as f64) as f32;
        let l = (frames_48k[idx0][0] * (1.0 - frac) + frames_48k[idx1][0] * frac).clamp(-1.0, 1.0);
        let r = (frames_48k[idx0][1] * (1.0 - frac) + frames_48k[idx1][1] * frac).clamp(-1.0, 1.0);
        let frame_dst = &mut dst[i * block..(i + 1) * block];

        for c in 0..ch {
            let val = match (ch, c) {
                (1, 0) => (l + r) * 0.5,
                (_, 0) => l,
                (_, 1) => r,
                _ => 0.0,
            };
            let slot = &mut frame_dst[c * bytes_per_sample..(c + 1) * bytes_per_sample];
            write_sample_f32(slot, val, fmt);
        }
    }
}

fn write_sample_f32(dst: &mut [u8], val: f32, fmt: MixFormatInfo) {
    let clamped = val.clamp(-1.0, 1.0);
    if fmt.is_float && dst.len() >= 4 {
        dst[..4].copy_from_slice(&clamped.to_le_bytes());
        return;
    }
    match dst.len() {
        2 => dst.copy_from_slice(&f32_to_i16(clamped).to_le_bytes()),
        3 => {
            let v = (clamped * 8_388_607.0).round() as i32;
            let b = v.to_le_bytes();
            dst.copy_from_slice(&b[..3]);
        }
        4 => {
            let v = (clamped * 2_147_483_647.0).round() as i32;
            dst.copy_from_slice(&v.to_le_bytes());
        }
        _ => dst.fill(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_48k_stereo_f32_to_native_float_and_i16() {
        let fmt_f32 = MixFormatInfo {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 32,
            block_align: 8,
            is_float: true,
        };
        let mut buf = [0_u8; 8];
        encode_48k_stereo_f32_to_native(&[[0.25, -0.75]], fmt_f32, &mut buf);
        let l = f32::from_le_bytes(buf[0..4].try_into().unwrap());
        let r = f32::from_le_bytes(buf[4..8].try_into().unwrap());
        assert!((l - 0.25).abs() < 1e-5);
        assert!((r + 0.75).abs() < 1e-5);

        let fmt_i16 = MixFormatInfo {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            block_align: 4,
            is_float: false,
        };
        let mut buf16 = [0_u8; 4];
        encode_48k_stereo_f32_to_native(&[[0.5, -0.5]], fmt_i16, &mut buf16);
        let l16 = i16::from_le_bytes(buf16[0..2].try_into().unwrap());
        let r16 = i16::from_le_bytes(buf16[2..4].try_into().unwrap());
        assert!(l16 > 16_000 && r16 < -16_000);
    }

    #[test]
    fn decodes_32bit_float_48k_stereo_accurately() {
        let fmt = MixFormatInfo {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 32,
            block_align: 8,
            is_float: true,
        };
        let mut raw = Vec::new();
        raw.extend_from_slice(&0.5_f32.to_le_bytes());
        raw.extend_from_slice(&(-0.5_f32).to_le_bytes());

        let mut q = VecDeque::new();
        decode_native_to_48k_stereo_f32(&raw, fmt, &mut q);
        assert_eq!(q.len(), 1);
        assert!((q[0][0] - 0.5).abs() < 1e-5);
        assert!((q[0][1] + 0.5).abs() < 1e-5);
        let db = linear_peak_to_db(0.5);
        assert!((db - (-6.02)).abs() < 0.2);
    }

    #[test]
    fn resamples_44100_to_48000_and_downmixes_5_1_surround() {
        let fmt = MixFormatInfo {
            sample_rate: 44_100,
            channels: 6,
            bits_per_sample: 32,
            block_align: 24,
            is_float: true,
        };
        let mut raw = Vec::new();
        for _ in 0..441 {
            for v in [0.25_f32, 0.25, 0.5, 0.0, 0.0, 0.0] {
                raw.extend_from_slice(&v.to_le_bytes());
            }
        }
        let mut q = VecDeque::new();
        decode_native_to_48k_stereo_f32(&raw, fmt, &mut q);
        assert_eq!(q.len(), 480);
        assert!(q[0][0] > 0.5 && q[0][0] < 0.7);
    }

    fn make_sine_block(freq_hz: f32, amp_l: f32, amp_r: f32, phase_start: usize) -> Vec<[f32; 2]> {
        (0..MIX_TICK_FRAMES)
            .map(|i| {
                let t = (phase_start + i) as f32 / AUDIO_SAMPLE_RATE as f32;
                let s = (2.0 * std::f32::consts::PI * freq_hz * t).sin();
                [s * amp_l, s * amp_r]
            })
            .collect()
    }

    #[test]
    fn mic_mono_centers_one_sided_left_and_right_interfaces_at_full_volume() {
        // Focusrite-style 2ch interface: voice on Input 1 (Left), Input 2 (Right) silent.
        let mut mapper = MicChannelMapper::default();
        let mut block1 = make_sine_block(440.0, 0.5, 0.0, 0);
        mapper.process_10ms_48k(MicChannelMode::Mono, &mut block1);
        for &[l, r] in &block1 {
            assert!((l - r).abs() < 1e-6, "output must be centered mono");
        }
        // After the 2.5 ms ramp, gain reaches exact 0 dB unity (peak ~0.5, NOT 0.25!).
        let peak_b1_tail = block1[240..]
            .iter()
            .map(|f| f[0].abs())
            .fold(0.0_f32, f32::max);
        assert!(
            (peak_b1_tail - 0.5).abs() < 0.01,
            "expected full unity peak 0.5 on left-only input, got {peak_b1_tail}"
        );

        // Pause between words (both channels quiet): weights stay latched with zero pumping.
        let mut pause = vec![[0.0001_f32, 0.0001]; MIX_TICK_FRAMES];
        mapper.process_10ms_48k(MicChannelMode::Mono, &mut pause);
        let mut block2 = make_sine_block(440.0, 0.5, 0.0, MIX_TICK_FRAMES * 2);
        mapper.process_10ms_48k(MicChannelMode::Mono, &mut block2);
        let peak_b2_head = block2[..120]
            .iter()
            .map(|f| f[0].abs())
            .fold(0.0_f32, f32::max);
        assert!(
            (peak_b2_head - 0.5).abs() < 0.01,
            "expected zero gain pumping on speech resume, got {peak_b2_head}"
        );

        // Preamp/room noise floor (~-58 dBFS) on both inputs before speech must NOT lock Dual.
        let mut mapper_noisy = MicChannelMapper::default();
        let mut noise_floor = make_sine_block(180.0, 0.0018, 0.0015, 0);
        mapper_noisy.process_10ms_48k(MicChannelMode::Mono, &mut noise_floor);
        let mut speech = make_sine_block(440.0, 0.35, 0.0015, MIX_TICK_FRAMES);
        mapper_noisy.process_10ms_48k(MicChannelMode::Mono, &mut speech);
        let peak_speech = speech[240..]
            .iter()
            .map(|f| f[0].abs())
            .fold(0.0_f32, f32::max);
        assert!(
            (peak_speech - 0.35).abs() < 0.01,
            "noise floor before speech must not halve unity gain, got {peak_speech}"
        );

        // Right-only interface (mic plugged into Input 2, Input 1 has tiny preamp hiss + DC offset).
        let mut mapper_r = MicChannelMapper::default();
        let mut r_block = make_sine_block(440.0, 0.0002, 0.4, 0);
        for slot in &mut r_block {
            slot[0] += 0.004; // constant DC offset on unplugged Input 1
        }
        mapper_r.process_10ms_48k(MicChannelMode::Mono, &mut r_block);
        let mut r_block2 = make_sine_block(440.0, 0.0002, 0.4, MIX_TICK_FRAMES);
        for slot in &mut r_block2 {
            slot[0] += 0.004;
        }
        mapper_r.process_10ms_48k(MicChannelMode::Mono, &mut r_block2);
        for &[l, r] in &r_block2 {
            assert!((l - r).abs() < 1e-6);
        }
        let peak_r = r_block2.iter().map(|f| f[0].abs()).fold(0.0_f32, f32::max);
        assert!(
            (peak_r - 0.4).abs() < 0.01,
            "expected full unity peak 0.4 on right-only input, got {peak_r}"
        );
    }

    #[test]
    fn mic_mono_preserves_unity_on_dual_mono_and_never_clips_stereo_inputs() {
        let mut mapper = MicChannelMapper::default();
        let mut dual = make_sine_block(440.0, 0.8, 0.8, 0);
        mapper.process_10ms_48k(MicChannelMode::Mono, &mut dual);
        let peak = dual.iter().map(|f| f[0].abs()).fold(0.0_f32, f32::max);
        assert!(
            (peak - 0.8).abs() < 0.01,
            "dual-mono mic must stay at 0.8 unity without clipping, got {peak}"
        );
        for &[l, r] in &dual {
            assert!((l - r).abs() < 1e-6);
        }

        // Brief pause on one channel in Dual mode must NOT pump the other channel by +6 dB.
        for tick in 1..20 {
            let mut one_side_brief = make_sine_block(440.0, 0.4, 0.0, tick * MIX_TICK_FRAMES);
            mapper.process_10ms_48k(MicChannelMode::Mono, &mut one_side_brief);
            let p = one_side_brief
                .iter()
                .map(|f| f[0].abs())
                .fold(0.0_f32, f32::max);
            assert!(
                (p - 0.2).abs() < 0.02,
                "dual mode must not pump during brief single-side speech (got {p})"
            );
        }
    }

    #[test]
    fn mic_channel_modes_left_right_and_stereo_behave_accurately() {
        let mut mapper = MicChannelMapper::default();
        // Left mode isolates Input 1 and ignores loud signal on Input 2.
        let mut b = make_sine_block(440.0, 0.3, 0.9, 0);
        mapper.process_10ms_48k(MicChannelMode::Left, &mut b);
        let mut b2 = make_sine_block(440.0, 0.3, 0.9, MIX_TICK_FRAMES);
        mapper.process_10ms_48k(MicChannelMode::Left, &mut b2);
        let peak_l = b2.iter().map(|f| f[0].abs()).fold(0.0_f32, f32::max);
        assert!((peak_l - 0.3).abs() < 0.01);
        assert!(b2.iter().all(|&[l, r]| (l - r).abs() < 1e-6));

        // Right mode isolates Input 2 and ignores loud signal on Input 1.
        let mut b3 = make_sine_block(440.0, 0.9, 0.25, MIX_TICK_FRAMES * 2);
        mapper.process_10ms_48k(MicChannelMode::Right, &mut b3);
        let mut b4 = make_sine_block(440.0, 0.9, 0.25, MIX_TICK_FRAMES * 3);
        mapper.process_10ms_48k(MicChannelMode::Right, &mut b4);
        let peak_r = b4.iter().map(|f| f[0].abs()).fold(0.0_f32, f32::max);
        assert!((peak_r - 0.25).abs() < 0.01);
        assert!(b4.iter().all(|&[l, r]| (l - r).abs() < 1e-6));

        // Stereo mode passes both channels through untouched.
        let orig = make_sine_block(440.0, 0.6, 0.2, 0);
        let mut stereo = orig.clone();
        mapper.process_10ms_48k(MicChannelMode::Stereo, &mut stereo);
        assert_eq!(stereo, orig);
    }

    #[test]
    fn decode_mic_native_captures_multichannel_interfaces_and_mic_arrays_cleanly() {
        // 6-channel interface with mic plugged into Input 4 (channel index 3 — NOT surround LFE!).
        let fmt6 = MixFormatInfo {
            sample_rate: 48_000,
            channels: 6,
            bits_per_sample: 32,
            block_align: 24,
            is_float: true,
        };
        let mut raw6 = Vec::new();
        for i in 0..MIX_TICK_FRAMES {
            let s = (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / 48_000.0)).sin() * 0.5;
            for v in [0.0_f32, 0.0, 0.0, s, 0.0, 0.0] {
                raw6.extend_from_slice(&v.to_le_bytes());
            }
        }
        let mut q6 = VecDeque::new();
        decode_mic_native_to_48k_stereo_f32(&raw6, fmt6, &mut q6);
        assert_eq!(q6.len(), MIX_TICK_FRAMES);
        let mut buf6: Vec<[f32; 2]> = q6.into_iter().collect();
        let mut mapper = MicChannelMapper::default();
        mapper.process_10ms_48k(MicChannelMode::Mono, &mut buf6);
        let peak6 = buf6[240..]
            .iter()
            .map(|f| f[0].abs())
            .fold(0.0_f32, f32::max);
        assert!(
            (peak6 - 0.5).abs() < 0.01,
            "6ch interface Input 4 (ch 3) must be captured at full unity 0.5, got {peak6}"
        );
        assert!(buf6.iter().all(|&[l, r]| (l - r).abs() < 1e-6));

        // 4-channel laptop beamforming mic array where all 4 channels carry identical signal.
        let fmt4 = MixFormatInfo {
            sample_rate: 48_000,
            channels: 4,
            bits_per_sample: 32,
            block_align: 16,
            is_float: true,
        };
        let mut raw4 = Vec::new();
        for i in 0..MIX_TICK_FRAMES {
            let s = (2.0 * std::f32::consts::PI * 440.0 * (i as f32 / 48_000.0)).sin() * 0.6;
            for _ in 0..4 {
                raw4.extend_from_slice(&s.to_le_bytes());
            }
        }
        let mut q4 = VecDeque::new();
        decode_mic_native_to_48k_stereo_f32(&raw4, fmt4, &mut q4);
        let mut buf4: Vec<[f32; 2]> = q4.into_iter().collect();
        let mut mapper4 = MicChannelMapper::default();
        mapper4.process_10ms_48k(MicChannelMode::Mono, &mut buf4);
        let peak4 = buf4.iter().map(|f| f[0].abs()).fold(0.0_f32, f32::max);
        assert!(
            (peak4 - 0.6).abs() < 0.01,
            "4ch mic array must stay at 0.6 unity without +6 dB clipping, got {peak4}"
        );
    }

    #[test]
    fn mic_mono_plus_built_in_noise_gate_outputs_centered_audio() {
        let mut mapper = MicChannelMapper::default();
        let mut gate = BuiltInNoiseGate::default();
        let mut last_block = Vec::new();
        for tick in 0..6 {
            let mut b = make_sine_block(440.0, 0.25, 0.0, tick * MIX_TICK_FRAMES);
            mapper.process_10ms_48k(MicChannelMode::Mono, &mut b);
            gate.process_10ms_48k(&mut b);
            last_block = b;
        }
        let peak_l = last_block
            .iter()
            .map(|f| f[0].abs())
            .fold(0.0_f32, f32::max);
        let peak_r = last_block
            .iter()
            .map(|f| f[1].abs())
            .fold(0.0_f32, f32::max);
        assert!(peak_l > 0.20, "expected left voice passed, got {peak_l}");
        assert!(
            (peak_l - peak_r).abs() < 1e-5,
            "expected identical centered L/R after gate ({peak_l} vs {peak_r})"
        );
    }
}
