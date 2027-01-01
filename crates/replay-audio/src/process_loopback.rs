//! Windows WASAPI Application Process Loopback (`P3-01`), multi-endpoint session directory,
//! event-driven topology watcher, and deterministic [`ProcessIsolationCoordinator`].
//!
//! Anti-cheat compliance: strictly Windows Audio Session APIs (`mmdevapi.dll`),
//! `CreateToolhelp32Snapshot`, and `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` +
//! `GetProcessTimes`. Zero DLL injection, zero `PROCESS_VM_READ`, zero `ReadProcessMemory`,
//! and zero virtual audio drivers.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem::{ManuallyDrop, size_of};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use replay_core::{
    AudioSessionRecord, AudioSessionState, AudioTrackCategory, CaptureManifest,
    CategoryManifestEntry, CategoryPolicy, EndpointMetadata, HNS_PER_MILLISECOND, HNS_PER_SECOND,
    LoopbackMode, ObservedInterval, OsEvidence, ProcessIdentity, SourceConfidence, StemFrame,
    StemFrameFlags, normalize_exe_name, resolve_category_plan,
};
use tracing::{debug, warn};
use windows::Win32::Foundation::{
    CloseHandle, E_ACCESSDENIED, E_FAIL, ERROR_ACCESS_DENIED, FILETIME, HANDLE, PROPERTYKEY,
    RPC_E_CHANGED_MODE, S_OK, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, AudioSessionStateActive, AudioSessionStateExpired,
    AudioSessionStateInactive, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
    IAudioSessionControl, IAudioSessionControl2, IAudioSessionManager2, IAudioSessionNotification,
    IAudioSessionNotification_Impl, IMMDeviceEnumerator, IMMNotificationClient,
    IMMNotificationClient_Impl, MMDeviceEnumerator, PROCESS_LOOPBACK_MODE,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, eCommunications, eConsole, eRender,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, IAgileObject, IAgileObject_Impl,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW, SetEvent,
    WaitForMultipleObjects,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows_core::{IUnknown, Interface, PCWSTR, PWSTR, implement, w};

use crate::resampler::{QpcStemAligner, STEM_FRAME_HNS, STEM_SAMPLE_RATE};
use crate::{
    AudioError, MixFormatInfo, parse_mix_format, read_device_friendly_name, read_device_id,
};

/// 200 ms WASAPI ring buffer protects against Windows's default 15.625 ms timer quantum without
/// adding capture latency (`EVENTCALLBACK` wakes immediately when each 10 ms packet arrives).
const PROCESS_LOOPBACK_BUFFER_HNS: i64 = 2_000_000;
/// Bounded per-stream packet queue (`64` x 10 ms = 640 ms) so memory stays strictly O(1).
const STREAM_PACKET_CHANNEL_CAP: usize = 64;
/// Bounded event channel capacity for `IMMNotificationClient` / `IAudioSessionNotification`.
const TOPOLOGY_EVENT_CHANNEL_CAP: usize = 128;
/// Hard cap on retained [`ObservedInterval`] entries per audio category (`4,096 * 16 B = 64 KiB`
/// max) so multi-hour daemon sessions never accumulate unbounded manifest history.
pub const MAX_ACTIVE_INTERVALS_PER_CATEGORY: usize = 4_096;
/// Rolling retention window for `active_intervals`: covers max `1,200 s` lookback plus a `60 s`
/// safety margin (`21 minutes`).
const ACTIVE_INTERVAL_RETENTION_HNS: i64 = (1_200 + 60) * HNS_PER_SECOND;
/// Hysteresis window for time-based pruning during `poll_and_emit` so expired intervals are
/// dropped in occasional batches rather than shifting the vector on every burst.
const ACTIVE_INTERVAL_EXPIRY_HYSTERESIS_HNS: i64 = 30 * HNS_PER_SECOND;
/// Amortized batch size dropped when `active_intervals` reaches [`MAX_ACTIVE_INTERVALS_PER_CATEGORY`].
const ACTIVE_INTERVAL_PRUNE_BATCH: usize = 256;

/// Raw 48 kHz stereo `f32` packet drained from a [`LoopbackStream`].
#[derive(Clone, Debug, PartialEq)]
pub struct LoopbackPacket {
    pub pts_qpc_hns: i64,
    pub frames: Vec<[f32; 2]>,
    pub silent_frame_count: usize,
    pub is_silent: bool,
    pub is_discontinuity: bool,
    pub is_timestamp_error: bool,
}

/// Lightweight POD notification emitted by Windows COM audio topology callbacks.
/// Callbacks never re-enter COM synchronously; they push these events onto a bounded channel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioTopologyEvent {
    DefaultRenderDeviceChanged {
        role: &'static str,
        device_id: String,
    },
    DeviceStateChanged {
        device_id: String,
        state: u32,
    },
    DeviceAdded {
        device_id: String,
    },
    DeviceRemoved {
        device_id: String,
    },
    SessionCreated {
        endpoint_id: String,
    },
}

/// Narrow stream abstraction returned by [`ProcessAudioBackend::open_process_tree`].
pub trait LoopbackStream: Send {
    fn target_pid(&self) -> u32;
    fn mode(&self) -> LoopbackMode;
    /// Non-blockingly drain all queued packets into `out`.
    /// Returns `Err(AudioError::DeviceInvalidated)` if the OS invalidated the stream.
    fn drain_packets(&mut self, out: &mut Vec<LoopbackPacket>) -> Result<(), AudioError>;
    /// Total packets dropped by this stream's bounded internal queue due to saturation.
    fn dropped_packets(&self) -> u64 {
        0
    }
    fn stop(&mut self);
}

/// Narrow backend seam enabling deterministic unit/integration tests without real hardware.
pub trait ProcessAudioBackend: Send {
    fn open_process_tree(
        &mut self,
        target_pid: u32,
        mode: LoopbackMode,
    ) -> Result<Box<dyn LoopbackStream>, AudioError>;
}

/// Coordinated snapshot returned by [`SessionDirectory::snapshot_reconcile_inputs`].
#[derive(Clone, Debug, Default)]
pub struct ReconcileSnapshot {
    pub processes: Vec<ProcessIdentity>,
    pub sessions: Vec<AudioSessionRecord>,
    pub endpoints: Option<Vec<EndpointMetadata>>,
}

/// Narrow session & process directory seam enabling deterministic lifecycle/policy tests.
pub trait SessionDirectory: Send {
    fn snapshot_os(&self) -> OsEvidence;
    fn snapshot_endpoints(&self) -> Result<Vec<EndpointMetadata>, AudioError>;
    fn snapshot_processes(&self) -> Result<Vec<ProcessIdentity>, AudioError>;
    fn snapshot_active_sessions(&self) -> Result<Vec<AudioSessionRecord>, AudioError>;

    /// Snapshot active audio sessions using an already-captured process snapshot so reconcile loops
    /// do not invoke `snapshot_processes()` twice per tick.
    fn snapshot_active_sessions_with_processes(
        &self,
        _processes: &[ProcessIdentity],
    ) -> Result<Vec<AudioSessionRecord>, AudioError> {
        self.snapshot_active_sessions()
    }

    /// Snapshot process identities, active audio sessions, and render endpoints in one coordinated
    /// pass so reconcile loops avoid duplicate ToolHelp and COM endpoint enumerations.
    fn snapshot_reconcile_inputs(&self) -> Result<ReconcileSnapshot, AudioError> {
        let processes = self.snapshot_processes()?;
        let sessions = self.snapshot_active_sessions_with_processes(&processes)?;
        let endpoints = self.snapshot_endpoints().ok();
        Ok(ReconcileSnapshot {
            processes,
            sessions,
            endpoints,
        })
    }

    /// Invalidate any cached audio endpoint metadata (e.g. after a device hot-plug or default
    /// endpoint change notification).
    fn invalidate_endpoint_cache(&self) {}
}

// ============================================================================
// Private Windows COM / Win32 RAII Adapter
// ============================================================================

struct ComMtaGuard {
    should_uninit: bool,
}

impl ComMtaGuard {
    fn enter() -> Result<Self, AudioError> {
        // SAFETY: Initializes COM in MTA on the calling worker thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized COM in another apartment; do not uninitialize.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(AudioError::ComInit(format!(
                "CoInitializeEx(MTA) failed: 0x{:08X}",
                hr.0 as u32
            )))
        }
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            // SAFETY: Balanced with `CoInitializeEx` on this same thread.
            unsafe { CoUninitialize() };
        }
    }
}

/// RAII Win32 kernel `HANDLE` guard closing on drop.
struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: `self.0` is an exclusively owned valid Win32 handle.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Thread-safe handle wrapper specifically for a Win32 Event signaled across threads (`SetEvent`).
struct SignalEvent {
    raw: isize,
}

impl SignalEvent {
    fn new(manual_reset: bool) -> Result<Self, AudioError> {
        // SAFETY: Creates an unnamed Win32 event object.
        let handle =
            unsafe { CreateEventW(None, manual_reset, false, None) }.map_err(|source| {
                AudioError::Win32 {
                    context: "CreateEventW",
                    source,
                }
            })?;
        Ok(Self {
            raw: handle.0 as isize,
        })
    }

    fn as_handle(&self) -> HANDLE {
        HANDLE(self.raw as *mut core::ffi::c_void)
    }

    fn signal(&self) {
        // SAFETY: Win32 `SetEvent` is explicitly thread-safe on a live event handle.
        unsafe {
            let _ = SetEvent(self.as_handle());
        }
    }
}

impl Drop for SignalEvent {
    fn drop(&mut self) {
        let h = self.as_handle();
        if !h.is_invalid() {
            // SAFETY: Exclusively owned event handle destroyed only after worker thread joins.
            unsafe {
                let _ = CloseHandle(h);
            }
        }
    }
}

/// Agile COM completion handler for `ActivateAudioInterfaceAsync`.
///
/// Implements `IAgileObject` so Windows's work-queue thread invokes `ActivateCompleted` directly
/// without apartment marshaling deadlocks. Signals completion via `Condvar` only; the caller's
/// MTA thread retrieves `IAudioClient` via `GetActivateResult` after wakeup (avoiding sending
/// `!Send` COM interfaces across threads).
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivationWaiter {
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl IAgileObject_Impl for ActivationWaiter_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationWaiter_Impl {
    fn ActivateCompleted(
        &self,
        _activateoperation: windows_core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        let (lock, cv) = &*self.done;
        if let Ok(mut guard) = lock.lock() {
            *guard = true;
            cv.notify_all();
        }
        Ok(())
    }
}

fn to_win32_loopback_mode(mode: LoopbackMode) -> PROCESS_LOOPBACK_MODE {
    match mode {
        LoopbackMode::IncludeProcessTree => PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
        LoopbackMode::ExcludeProcessTree => PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    }
}

fn explicit_f32_48k_stereo_wfx() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
        nChannels: 2,
        nSamplesPerSec: STEM_SAMPLE_RATE,
        nAvgBytesPerSec: STEM_SAMPLE_RATE * 2 * 4,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

/// Activate `IAudioClient` on `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` for `target_pid`.
/// Must be called on an MTA thread.
fn activate_process_loopback_client(
    target_pid: u32,
    mode: LoopbackMode,
) -> Result<IAudioClient, AudioError> {
    let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: target_pid,
                ProcessLoopbackMode: to_win32_loopback_mode(mode),
            },
        },
    };

    // SAFETY: `ManuallyDrop` prevents `windows-0.101`'s `Drop for PROPVARIANT` (`PropVariantClear`)
    // from calling `CoTaskMemFree` on the stack-allocated `activation_params` pointer, which would
    // otherwise raise `0xC0000374` (`STATUS_HEAP_CORRUPTION`). Both `activation_params` and `prop`
    // remain pinned on the stack until `ActivateAudioInterfaceAsync` completes below.
    let prop = ManuallyDrop::new(PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_BLOB,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 {
                    blob: BLOB {
                        cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                        pBlobData: (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS)
                            .cast::<u8>(),
                    },
                },
            }),
        },
    });

    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationWaiter {
        done: Arc::clone(&done),
    }
    .into();

    // SAFETY: `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` is a valid static PCWSTR, `prop` points to
    // live stack memory for the duration of the synchronous wait below, and `handler` implements
    // `IAgileObject`.
    let op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop),
            &handler,
        )
    }
    .map_err(|source| {
        if source.code() == E_ACCESSDENIED {
            AudioError::AccessDenied { target_pid }
        } else {
            AudioError::Win32 {
                context: "ActivateAudioInterfaceAsync(PROCESS_LOOPBACK)",
                source,
            }
        }
    })?;

    let (lock, cv) = &*done;
    let guard = lock
        .lock()
        .map_err(|_| AudioError::ComInit("activation mutex poisoned".to_string()))?;
    let (_guard, wait_res) = cv
        .wait_timeout_while(guard, Duration::from_secs(5), |completed| !*completed)
        .map_err(|_| AudioError::ComInit("activation condvar poisoned".to_string()))?;
    if wait_res.timed_out() {
        return Err(AudioError::ActivationTimeout { target_pid });
    }

    let mut activate_hr = E_FAIL;
    let mut unknown: Option<IUnknown> = None;
    // SAFETY: Activation completed; retrieve the result on this same MTA thread.
    unsafe { op.GetActivateResult(&mut activate_hr, &mut unknown) }.map_err(|source| {
        AudioError::Win32 {
            context: "IActivateAudioInterfaceAsyncOperation::GetActivateResult",
            source,
        }
    })?;
    if activate_hr == E_ACCESSDENIED {
        return Err(AudioError::AccessDenied { target_pid });
    }
    if activate_hr == AUDCLNT_E_DEVICE_INVALIDATED || activate_hr == AUDCLNT_E_SERVICE_NOT_RUNNING {
        return Err(AudioError::DeviceInvalidated);
    }
    if activate_hr.is_err() {
        return Err(AudioError::Win32 {
            context: "ActivateAudioInterfaceAsync result HRESULT",
            source: windows_core::Error::from_hresult(activate_hr),
        });
    }
    unknown
        .ok_or_else(|| {
            AudioError::ComInit("GetActivateResult returned null interface".to_string())
        })?
        .cast::<IAudioClient>()
        .map_err(|source| AudioError::Win32 {
            context: "IUnknown::cast::<IAudioClient>",
            source,
        })
}

enum StreamMessage {
    Packet(LoopbackPacket),
    Invalidated,
}

/// Non-blocking bounded enqueue for WASAPI capture packets. When the consumer falls behind and
/// `tx` is full, drops the incoming packet without blocking the audio thread, increments
/// `dropped_packets`, and sets `pending_discontinuity = true` so the next accepted packet flags
/// `is_discontinuity = true` for `QpcStemAligner` gap telemetry.
fn enqueue_loopback_packet(
    tx: &mpsc::SyncSender<StreamMessage>,
    mut pkt: LoopbackPacket,
    pending_discontinuity: &mut bool,
    dropped_packets: &std::sync::atomic::AtomicU64,
) {
    if *pending_discontinuity {
        pkt.is_discontinuity = true;
    }
    match tx.try_send(StreamMessage::Packet(pkt)) {
        Ok(()) => {
            *pending_discontinuity = false;
        }
        Err(mpsc::TrySendError::Full(_)) => {
            dropped_packets.fetch_add(1, Ordering::Relaxed);
            *pending_discontinuity = true;
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {}
    }
}

/// Active event-driven Windows WASAPI Process Loopback stream owned by a dedicated MTA thread.
pub struct WasapiProcessLoopbackStream {
    target_pid: u32,
    mode: LoopbackMode,
    rx: Receiver<StreamMessage>,
    stop_flag: Arc<AtomicBool>,
    invalidated_flag: Arc<AtomicBool>,
    dropped_packets: Arc<std::sync::atomic::AtomicU64>,
    stop_event: Arc<SignalEvent>,
    join: Option<JoinHandle<()>>,
}

impl WasapiProcessLoopbackStream {
    /// Total packets dropped due to consumer backpressure on this bounded stream queue.
    #[must_use]
    pub fn dropped_packets(&self) -> u64 {
        self.dropped_packets.load(Ordering::Relaxed)
    }

    fn open(target_pid: u32, mode: LoopbackMode) -> Result<Self, AudioError> {
        let (tx, rx) = mpsc::sync_channel::<StreamMessage>(STREAM_PACKET_CHANNEL_CAP);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), AudioError>>(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let invalidated_flag = Arc::new(AtomicBool::new(false));
        let dropped_packets = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let stop_event = Arc::new(SignalEvent::new(true)?);

        let worker_stop_flag = Arc::clone(&stop_flag);
        let worker_invalidated = Arc::clone(&invalidated_flag);
        let worker_dropped = Arc::clone(&dropped_packets);
        let worker_stop_event = Arc::clone(&stop_event);

        let join = thread::Builder::new()
            .name(format!("wisp-proc-loopback-{target_pid}"))
            .spawn(move || {
                let _com = match ComMtaGuard::enter() {
                    Ok(g) => g,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                let client = match activate_process_loopback_client(target_pid, mode) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                // Note: `GetMixFormat()` returns `E_NOTIMPL` on `VAD\Process_Loopback`; always
                // initialize with an explicit 48 kHz stereo float32 `WAVEFORMATEX`.
                let wfx = explicit_f32_48k_stereo_wfx();
                // SAFETY: Valid shared-mode loopback initialization with explicit WAVEFORMATEX.
                if let Err(source) = unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        PROCESS_LOOPBACK_BUFFER_HNS,
                        0,
                        &wfx,
                        None,
                    )
                } {
                    let err = if source.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        AudioError::DeviceInvalidated
                    } else {
                        AudioError::Win32 {
                            context: "IAudioClient::Initialize(PROCESS_LOOPBACK|EVENTCALLBACK)",
                            source,
                        }
                    };
                    let _ = init_tx.send(Err(err));
                    return;
                }

                let audio_event = match SignalEvent::new(false) {
                    Ok(ev) => ev,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                // SAFETY: Valid Win32 auto-reset event handle; lives until after `client.Stop()`.
                if let Err(source) = unsafe { client.SetEventHandle(audio_event.as_handle()) } {
                    let _ = init_tx.send(Err(AudioError::Win32 {
                        context: "IAudioClient::SetEventHandle(PROCESS_LOOPBACK)",
                        source,
                    }));
                    return;
                }
                // SAFETY: Retrieves capture service from initialized loopback client.
                let capture: IAudioCaptureClient = match unsafe { client.GetService() } {
                    Ok(c) => c,
                    Err(source) => {
                        let _ = init_tx.send(Err(AudioError::Win32 {
                            context: "IAudioClient::GetService(IAudioCaptureClient)",
                            source,
                        }));
                        return;
                    }
                };
                // SAFETY: Starts process-loopback capture.
                if let Err(source) = unsafe { client.Start() } {
                    let _ = init_tx.send(Err(AudioError::Win32 {
                        context: "IAudioClient::Start(PROCESS_LOOPBACK)",
                        source,
                    }));
                    return;
                }

                let _ = init_tx.send(Ok(()));

                let wait_handles = [audio_event.as_handle(), worker_stop_event.as_handle()];
                let mut pending_drop_discontinuity = false;
                while !worker_stop_flag.load(Ordering::Acquire) {
                    // Drain all pending packets before waiting again.
                    loop {
                        // SAFETY: Queries next packet length on active capture client.
                        let next_frames = match unsafe { capture.GetNextPacketSize() } {
                            Ok(n) => n,
                            Err(e) => {
                                let code = e.code();
                                if code == AUDCLNT_E_DEVICE_INVALIDATED
                                    || code == AUDCLNT_E_SERVICE_NOT_RUNNING
                                {
                                    worker_invalidated.store(true, Ordering::Release);
                                    let _ = tx.try_send(StreamMessage::Invalidated);
                                    worker_stop_flag.store(true, Ordering::Release);
                                }
                                break;
                            }
                        };
                        if next_frames == 0 {
                            break;
                        }
                        let mut ptr: *mut u8 = std::ptr::null_mut();
                        let mut frames = 0_u32;
                        let mut flags = 0_u32;
                        let mut dev_pos = 0_u64;
                        let mut qpc_pos = 0_u64;
                        // SAFETY: Valid stack out-pointers; balanced with `ReleaseBuffer`.
                        let res = unsafe {
                            capture.GetBuffer(
                                &mut ptr,
                                &mut frames,
                                &mut flags,
                                Some(&mut dev_pos),
                                Some(&mut qpc_pos),
                            )
                        };
                        if let Err(e) = res {
                            let code = e.code();
                            if code == AUDCLNT_E_DEVICE_INVALIDATED
                                || code == AUDCLNT_E_SERVICE_NOT_RUNNING
                            {
                                worker_invalidated.store(true, Ordering::Release);
                                let _ = tx.try_send(StreamMessage::Invalidated);
                                worker_stop_flag.store(true, Ordering::Release);
                            }
                            break;
                        }

                        let is_silent =
                            (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || ptr.is_null();
                        let is_discontinuity =
                            (flags & (AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)) != 0;
                        let is_timestamp_error =
                            (flags & (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32)) != 0
                                || qpc_pos == 0;

                        let samples = if !is_silent && frames > 0 {
                            // SAFETY: Initialized as 48 kHz 2-ch float32 (`8` bytes/frame);
                            // `ptr` is valid until `ReleaseBuffer`.
                            let raw = unsafe {
                                std::slice::from_raw_parts(ptr.cast::<f32>(), (frames as usize) * 2)
                            };
                            let mut out = Vec::with_capacity(frames as usize);
                            for pair in raw.as_chunks::<2>().0 {
                                let l = if pair[0].is_finite() {
                                    pair[0].clamp(-1.0, 1.0)
                                } else {
                                    0.0
                                };
                                let r = if pair[1].is_finite() {
                                    pair[1].clamp(-1.0, 1.0)
                                } else {
                                    0.0
                                };
                                out.push([l, r]);
                            }
                            out
                        } else {
                            Vec::new()
                        };

                        // SAFETY: Releases the buffer acquired by `GetBuffer` above.
                        unsafe {
                            let _ = capture.ReleaseBuffer(frames);
                        }

                        let pkt = LoopbackPacket {
                            pts_qpc_hns: qpc_pos as i64,
                            frames: samples,
                            silent_frame_count: frames as usize,
                            is_silent,
                            is_discontinuity,
                            is_timestamp_error,
                        };
                        // Non-blocking bounded enqueue: drops incoming packet if saturated,
                        // counts drops, and propagates `is_discontinuity` to the next packet.
                        enqueue_loopback_packet(
                            &tx,
                            pkt,
                            &mut pending_drop_discontinuity,
                            &worker_dropped,
                        );
                    }

                    if worker_stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    // SAFETY: Both event handles remain alive until thread exits.
                    let wait = unsafe { WaitForMultipleObjects(&wait_handles, false, 50) };
                    if wait.0 == WAIT_OBJECT_0.0 + 1 {
                        break;
                    }
                }

                // SAFETY: Stops loopback streaming before releasing COM handles.
                unsafe {
                    let _ = client.Stop();
                }
            })
            .map_err(|e| AudioError::ComInit(format!("spawn loopback thread: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                target_pid,
                mode,
                rx,
                stop_flag,
                invalidated_flag,
                dropped_packets,
                stop_event,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(AudioError::ComInit(
                    "loopback worker exited before initialization completed".to_string(),
                ))
            }
        }
    }
}

impl LoopbackStream for WasapiProcessLoopbackStream {
    fn target_pid(&self) -> u32 {
        self.target_pid
    }

    fn mode(&self) -> LoopbackMode {
        self.mode
    }

    fn drain_packets(&mut self, out: &mut Vec<LoopbackPacket>) -> Result<(), AudioError> {
        loop {
            match self.rx.try_recv() {
                Ok(StreamMessage::Packet(pkt)) => out.push(pkt),
                Ok(StreamMessage::Invalidated) => return Err(AudioError::DeviceInvalidated),
                Err(TryRecvError::Empty) => {
                    // Lossless fallback: even if the bounded packet channel was full when
                    // `AUDCLNT_E_DEVICE_INVALIDATED` fired, the atomic flag guarantees recovery.
                    if self.invalidated_flag.load(Ordering::Acquire) {
                        return Err(AudioError::DeviceInvalidated);
                    }
                    return Ok(());
                }
                Err(TryRecvError::Disconnected) => return Err(AudioError::DeviceInvalidated),
            }
        }
    }

    fn dropped_packets(&self) -> u64 {
        self.dropped_packets.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.stop_event.signal();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WasapiProcessLoopbackStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Production Windows [`ProcessAudioBackend`] opening real `VAD\Process_Loopback` streams.
#[derive(Default)]
pub struct WasapiProcessLoopbackBackend;

impl ProcessAudioBackend for WasapiProcessLoopbackBackend {
    fn open_process_tree(
        &mut self,
        target_pid: u32,
        mode: LoopbackMode,
    ) -> Result<Box<dyn LoopbackStream>, AudioError> {
        let stream = WasapiProcessLoopbackStream::open(target_pid, mode)?;
        Ok(Box::new(stream))
    }
}

// ============================================================================
// Multi-Endpoint Session Directory & Non-Reentrant COM Topology Watcher
// ============================================================================

fn read_reg_string(subkey: PCWSTR, value: PCWSTR) -> String {
    let mut bytes = 0_u32;
    // SAFETY: Queries required byte size of registry string.
    let res = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey,
            value,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
    };
    if res.is_err() || bytes < 2 {
        return String::new();
    }
    let mut buf = vec![0_u16; (bytes as usize) / 2 + 1];
    let mut out_bytes = (buf.len() * 2) as u32;
    // SAFETY: Reads UTF-16 string into sufficiently sized stack/heap buffer.
    let res = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey,
            value,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut out_bytes),
        )
    };
    if res.is_err() {
        return String::new();
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn read_reg_dword(subkey: PCWSTR, value: PCWSTR) -> u32 {
    let mut data = 0_u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: Reads a single DWORD value from HKLM.
    let res = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey,
            value,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if res.is_ok() { data } else { 0 }
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

const MAX_PROCESS_METADATA_CACHE_ENTRIES: usize = 4096;
const MAX_ENDPOINT_FORMAT_CACHE_ENTRIES: usize = 64;
/// Refresh cached endpoint friendly names and mix formats at least once every 30 passes (~30 s at
/// 1 Hz steady state) so device renames or sample-rate changes can never stay stale permanently.
const ENDPOINT_METADATA_REFRESH_TICKS: u64 = 30;
const MAX_ANCESTOR_WALK_DEPTH: usize = 16;
const ACCESS_DENIED_CHAIN_RECHECK_TICKS: u8 = 10;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProcessProbeResult {
    Alive(u64),
    AccessDenied,
    Exited,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CachedEndpointInfo {
    name: String,
    fmt: MixFormatInfo,
    cached_at_pass: u64,
}

/// Bounded per-endpoint metadata cache (`name` + native `MixFormatInfo`) with a periodic refresh
/// TTL (`ENDPOINT_METADATA_REFRESH_TICKS`), immediate invalidation when active endpoint IDs/count
/// or default render roles change, and immediate invalidation on COM query failures.
#[derive(Debug, Default)]
struct EndpointMetadataCache {
    pass: u64,
    last_default_console: String,
    last_default_comms: String,
    last_endpoint_ids: BTreeSet<String>,
    entries: HashMap<String, CachedEndpointInfo>,
}

impl EndpointMetadataCache {
    fn invalidate_all(&mut self) {
        self.entries.clear();
        self.last_default_console.clear();
        self.last_default_comms.clear();
        self.last_endpoint_ids.clear();
    }

    fn invalidate_endpoint(&mut self, id: &str) {
        if !id.is_empty() {
            self.entries.remove(id);
        }
    }

    fn begin_pass(
        &mut self,
        default_console: &str,
        default_comms: &str,
        active_ids: &BTreeSet<String>,
        force_invalidate: bool,
    ) -> u64 {
        self.pass = self.pass.saturating_add(1);
        let topology_changed = force_invalidate
            || self.last_default_console != default_console
            || self.last_default_comms != default_comms
            || self.last_endpoint_ids != *active_ids;
        if topology_changed {
            self.entries.clear();
            self.last_default_console.clear();
            self.last_default_console.push_str(default_console);
            self.last_default_comms.clear();
            self.last_default_comms.push_str(default_comms);
            self.last_endpoint_ids.clone_from(active_ids);
        }
        self.pass
    }

    fn resolve_with<FQuery>(
        &mut self,
        id: &str,
        current_pass: u64,
        query: FQuery,
    ) -> CachedEndpointInfo
    where
        FQuery: FnOnce() -> (String, MixFormatInfo, bool),
    {
        if !id.is_empty()
            && let Some(cached) = self.entries.get(id)
            && current_pass.saturating_sub(cached.cached_at_pass) < ENDPOINT_METADATA_REFRESH_TICKS
        {
            return cached.clone();
        }

        let (name, fmt, query_ok) = query();
        let entry = CachedEndpointInfo {
            name,
            fmt,
            cached_at_pass: current_pass,
        };
        if query_ok && !id.is_empty() && entry.fmt.sample_rate > 0 {
            if self.entries.len() >= MAX_ENDPOINT_FORMAT_CACHE_ENTRIES
                && !self.entries.contains_key(id)
                && let Some(evict) = self.entries.keys().next().cloned()
            {
                self.entries.remove(&evict);
            }
            self.entries.insert(id.to_string(), entry.clone());
        } else if !id.is_empty() {
            self.entries.remove(id);
        }
        entry
    }

    fn retain_active(&mut self, active_ids: &BTreeSet<String>) {
        self.entries.retain(|id, _| active_ids.contains(id));
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CachedProcessMetadata {
    creation_time_100ns: u64,
    access_denied: bool,
    denied_ticks_remaining: u8,
    exe_name: Option<String>,
    exe_path: Option<String>,
    parent_pid: Option<u32>,
    parent_known: bool,
    parent_absent_at_snapshot: bool,
    last_seen_gen: u64,
}

/// Bounded per-PID metadata cache validated by `(pid, creation_time_100ns)` so steady-state
/// reconciles skip repeated `QueryFullProcessImageNameW` and full-system ToolHelp scans while
/// remaining strictly PID-reuse safe and access-denied/PPL resilient.
#[derive(Debug, Default)]
struct ProcessMetadataCache {
    generation: u64,
    entries: HashMap<u32, CachedProcessMetadata>,
}

impl ProcessMetadataCache {
    fn begin_snapshot(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.generation
    }

    fn enforce_capacity(&mut self, pid: u32, gen_tag: u64) {
        if !self.entries.contains_key(&pid)
            && self.entries.len() >= MAX_PROCESS_METADATA_CACHE_ENTRIES
            && let Some(&evict_pid) = self
                .entries
                .iter()
                .find(|(_, v)| v.last_seen_gen != gen_tag)
                .or_else(|| self.entries.iter().next())
                .map(|(k, _)| k)
        {
            self.entries.remove(&evict_pid);
        }
    }

    fn resolve_with<H, FOpen, FPath>(
        &mut self,
        pid: u32,
        snapshot_gen: Option<u64>,
        open_and_time: FOpen,
        query_path: FPath,
    ) -> (u64, Option<String>)
    where
        FOpen: FnOnce(u32) -> Option<(H, u64)>,
        FPath: FnOnce(&H) -> Option<String>,
    {
        if pid == 0 {
            return (0, None);
        }
        let Some((handle, creation_time_100ns)) = open_and_time(pid) else {
            // Access denied / PPL / exited: clear any stale PID entry so PID reuse never leaks
            // an old path.
            self.entries.remove(&pid);
            return (0, None);
        };

        let gen_tag = snapshot_gen.unwrap_or(self.generation);
        if creation_time_100ns != 0
            && let Some(cached) = self.entries.get_mut(&pid)
            && !cached.access_denied
            && cached.creation_time_100ns == creation_time_100ns
        {
            cached.last_seen_gen = gen_tag;
            return (creation_time_100ns, cached.exe_path.clone());
        }

        let exe_path = query_path(&handle);
        if creation_time_100ns != 0 {
            self.enforce_capacity(pid, gen_tag);
            self.entries.insert(
                pid,
                CachedProcessMetadata {
                    creation_time_100ns,
                    access_denied: false,
                    denied_ticks_remaining: 0,
                    exe_name: None,
                    exe_path: exe_path.clone(),
                    parent_pid: None,
                    parent_known: false,
                    parent_absent_at_snapshot: false,
                    last_seen_gen: gen_tag,
                },
            );
        } else {
            self.entries.remove(&pid);
        }
        (creation_time_100ns, exe_path)
    }

    fn record_topology(
        &mut self,
        pid: u32,
        creation_time_100ns: u64,
        exe_name: String,
        parent_pid: Option<u32>,
        parent_absent_at_snapshot: bool,
        snapshot_gen: u64,
    ) {
        if creation_time_100ns != 0 {
            if let Some(entry) = self.entries.get_mut(&pid)
                && !entry.access_denied
                && entry.creation_time_100ns == creation_time_100ns
            {
                entry.exe_name = Some(exe_name);
                entry.parent_pid = parent_pid;
                entry.parent_known = true;
                entry.parent_absent_at_snapshot = parent_absent_at_snapshot;
                entry.last_seen_gen = snapshot_gen;
            }
        } else if pid != 0 {
            // Access-denied / PPL process (e.g. `services.exe`, `svchost.exe`, or anti-cheat
            // protected game): record ToolHelp topology with a bounded recheck TTL so steady-state
            // ticks avoid repeating full ToolHelp snapshots while still catching exits immediately.
            self.enforce_capacity(pid, snapshot_gen);
            self.entries.insert(
                pid,
                CachedProcessMetadata {
                    creation_time_100ns: 0,
                    access_denied: true,
                    denied_ticks_remaining: ACCESS_DENIED_CHAIN_RECHECK_TICKS,
                    exe_name: Some(exe_name),
                    exe_path: None,
                    parent_pid,
                    parent_known: true,
                    parent_absent_at_snapshot,
                    last_seen_gen: snapshot_gen,
                },
            );
        }
    }

    /// Validate that every `needed_pid` and its cached ancestor chain are still alive with
    /// unchanged `(pid, creation_time_100ns)` without invoking `CreateToolhelp32Snapshot`.
    fn try_resolve_cached_chains<FProbe>(
        &mut self,
        needed_pids: &[u32],
        mut probe: FProbe,
    ) -> Option<HashMap<u32, ProcessIdentity>>
    where
        FProbe: FnMut(u32) -> ProcessProbeResult,
    {
        let mut resolved: HashMap<u32, ProcessIdentity> =
            HashMap::with_capacity(needed_pids.len() * 2);
        let mut verified_absent_or_newer: HashMap<u32, ProcessProbeResult> = HashMap::new();

        for &start_pid in needed_pids {
            if start_pid == 0 {
                continue;
            }
            let mut cur_pid = start_pid;
            let mut visited: BTreeSet<u32> = BTreeSet::new();
            for _ in 0..MAX_ANCESTOR_WALK_DEPTH {
                if !visited.insert(cur_pid) {
                    break;
                }
                if let Some(existing) = resolved.get(&cur_pid) {
                    if let Some(ppid) = existing.parent_pid {
                        cur_pid = ppid;
                        continue;
                    }
                    break;
                }
                let cached = self.entries.get(&cur_pid).cloned()?;
                if !cached.parent_known {
                    return None;
                }
                let status = probe(cur_pid);
                if cached.access_denied {
                    if status != ProcessProbeResult::AccessDenied
                        || cached.denied_ticks_remaining == 0
                    {
                        self.entries.remove(&cur_pid);
                        return None;
                    }
                    if let Some(entry) = self.entries.get_mut(&cur_pid) {
                        entry.denied_ticks_remaining =
                            entry.denied_ticks_remaining.saturating_sub(1);
                    }
                } else {
                    if cached.creation_time_100ns == 0
                        || status != ProcessProbeResult::Alive(cached.creation_time_100ns)
                    {
                        self.entries.remove(&cur_pid);
                        return None;
                    }
                }

                let exe_name = cached
                    .exe_name
                    .clone()
                    .or_else(|| cached.exe_path.as_deref().map(normalize_exe_name))?;
                resolved.insert(
                    cur_pid,
                    ProcessIdentity {
                        pid: cur_pid,
                        creation_time_100ns: cached.creation_time_100ns,
                        exe_name,
                        exe_path: cached.exe_path.clone(),
                        parent_pid: cached.parent_pid,
                    },
                );

                let Some(ppid) = cached.parent_pid else {
                    break;
                };
                if self.entries.contains_key(&ppid) {
                    cur_pid = ppid;
                    continue;
                }
                if cached.parent_absent_at_snapshot {
                    // Confirm parent PID is still absent or was reused after child creation.
                    let parent_status = *verified_absent_or_newer
                        .entry(ppid)
                        .or_insert_with(|| probe(ppid));
                    match parent_status {
                        ProcessProbeResult::Exited => break,
                        ProcessProbeResult::Alive(pc)
                            if cached.creation_time_100ns != 0
                                && pc > cached.creation_time_100ns =>
                        {
                            break;
                        }
                        _ => return None,
                    }
                }
                return None;
            }
        }

        Some(resolved)
    }

    fn prune_unseen(&mut self, snapshot_gen: u64) {
        self.entries.retain(|_, v| v.last_seen_gen == snapshot_gen);
    }

    fn prune_not_in_live_map(&mut self, live_pids: &HashMap<u32, (Option<u32>, String)>) {
        self.entries.retain(|pid, _| live_pids.contains_key(pid));
    }
}

fn open_limited_process_and_time(pid: u32) -> Option<(OwnedHandle, u64)> {
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return None;
    }
    // SAFETY: Requests strictly `PROCESS_QUERY_LIMITED_INFORMATION` (anti-cheat safe).
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let guard = OwnedHandle(handle);

    let mut exit_code = 0_u32;
    // SAFETY: Valid owned process handle; reject exited zombie handles still in the table.
    if unsafe { GetExitCodeProcess(guard.0, &mut exit_code) }.is_err() || exit_code != STILL_ACTIVE
    {
        return None;
    }

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: Valid owned process handle and stack `FILETIME` outputs.
    let created =
        if unsafe { GetProcessTimes(guard.0, &mut creation, &mut exit, &mut kernel, &mut user) }
            .is_ok()
        {
            filetime_to_u64(creation)
        } else {
            0
        };
    Some((guard, created))
}

fn probe_live_process(pid: u32) -> ProcessProbeResult {
    const STILL_ACTIVE: u32 = 259;
    if pid == 0 {
        return ProcessProbeResult::Exited;
    }
    // SAFETY: Strictly read-only `PROCESS_QUERY_LIMITED_INFORMATION` handle.
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => h,
        Err(err) => {
            if err.code() == ERROR_ACCESS_DENIED.to_hresult() || err.code() == E_ACCESSDENIED {
                return ProcessProbeResult::AccessDenied;
            }
            return ProcessProbeResult::Exited;
        }
    };
    let guard = OwnedHandle(handle);

    let mut exit_code = 0_u32;
    if unsafe { GetExitCodeProcess(guard.0, &mut exit_code) }.is_err() || exit_code != STILL_ACTIVE
    {
        return ProcessProbeResult::Exited;
    }

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(guard.0, &mut creation, &mut exit, &mut kernel, &mut user) }.is_ok()
    {
        let created = filetime_to_u64(creation);
        if created != 0 {
            return ProcessProbeResult::Alive(created);
        }
    }
    ProcessProbeResult::AccessDenied
}

fn query_full_process_image_name(guard: &OwnedHandle) -> Option<String> {
    let mut path_buf = [0_u16; 1024];
    let mut path_len = path_buf.len() as u32;
    // SAFETY: Valid owned process handle and mutable stack UTF-16 buffer.
    unsafe {
        QueryFullProcessImageNameW(
            guard.0,
            PROCESS_NAME_WIN32,
            PWSTR(path_buf.as_mut_ptr()),
            &mut path_len,
        )
    }
    .ok()?;
    Some(String::from_utf16_lossy(&path_buf[..path_len as usize]))
}

fn snapshot_toolhelp_process_table() -> Result<HashMap<u32, (Option<u32>, String)>, AudioError> {
    // SAFETY: Creates process snapshot via ToolHelp (zero memory reads).
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(|source| {
        AudioError::Win32 {
            context: "CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS)",
            source,
        }
    })?;
    let guard = OwnedHandle(snap);

    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut table = HashMap::with_capacity(512);

    // SAFETY: `dwSize` initialized; iterates ToolHelp snapshot entries.
    if unsafe { Process32FirstW(guard.0, &mut entry) }.is_ok() {
        loop {
            let nul = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let exe_name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
            let pid = entry.th32ProcessID;
            let parent_pid = if entry.th32ParentProcessID == 0 {
                None
            } else {
                Some(entry.th32ParentProcessID)
            };
            table.insert(pid, (parent_pid, exe_name));

            // SAFETY: Advances to next snapshot entry until `ERROR_NO_MORE_FILES`.
            if unsafe { Process32NextW(guard.0, &mut entry) }.is_err() {
                break;
            }
        }
    }
    Ok(table)
}

struct RawAudioSession {
    endpoint_id: String,
    endpoint_name: String,
    pid: u32,
    state: AudioSessionState,
    is_system_sounds: bool,
}

/// Production Windows [`SessionDirectory`] enumerating all active `eRender` endpoints,
/// `IAudioSessionManager2` sessions, and process trees via `CreateToolhelp32Snapshot` +
/// `PROCESS_QUERY_LIMITED_INFORMATION`.
#[derive(Default)]
pub struct WasapiSessionDirectory {
    metadata_cache: Mutex<ProcessMetadataCache>,
    endpoint_cache: Mutex<EndpointMetadataCache>,
}

impl WasapiSessionDirectory {
    /// Create a new [`WasapiSessionDirectory`] with empty per-PID and endpoint-format caches.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clear cached endpoint friendly names and mix formats so the next snapshot re-queries COM.
    pub fn invalidate_endpoint_cache(&self) {
        self.endpoint_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .invalidate_all();
    }

    /// Current process PID helper for configuring [`CategoryPolicy::self_pid`].
    #[must_use]
    pub fn current_pid() -> u32 {
        // SAFETY: Stateless Win32 kernel call.
        unsafe { GetCurrentProcessId() }
    }

    fn query_cached_metadata(&self, pid: u32) -> (u64, Option<String>) {
        let mut cache = self
            .metadata_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.resolve_with(
            pid,
            None,
            open_limited_process_and_time,
            query_full_process_image_name,
        )
    }

    fn enumerate_endpoints_and_raw_sessions(
        &self,
        include_sessions: bool,
    ) -> Result<(Vec<EndpointMetadata>, Vec<RawAudioSession>), AudioError> {
        let _com = ComMtaGuard::enter()?;
        // SAFETY: Creates standard Windows audio device enumerator in MTA.
        let enumerator: IMMDeviceEnumerator =
            match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                Ok(e) => e,
                Err(source) => {
                    self.invalidate_endpoint_cache();
                    return Err(AudioError::Win32 {
                        context: "CoCreateInstance(MMDeviceEnumerator)",
                        source,
                    });
                }
            };

        // SAFETY: Queries default render endpoint roles.
        let default_console = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }
            .ok()
            .and_then(|d| read_device_id(&d))
            .unwrap_or_default();
        let default_comms = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eCommunications) }
            .ok()
            .and_then(|d| read_device_id(&d))
            .unwrap_or_default();

        // SAFETY: Enumerates all active `eRender` endpoints (covers dual-endpoint headsets).
        let collection =
            match unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) } {
                Ok(c) => c,
                Err(source) => {
                    self.invalidate_endpoint_cache();
                    return Err(AudioError::Win32 {
                        context: "IMMDeviceEnumerator::EnumAudioEndpoints(eRender)",
                        source,
                    });
                }
            };
        // SAFETY: Queries count on valid `IMMDeviceCollection`.
        let (count, mut had_query_failure) = match unsafe { collection.GetCount() } {
            Ok(c) => (c, false),
            Err(_) => (0, true),
        };
        let mut devices = Vec::with_capacity(count as usize);
        let mut active_ids: BTreeSet<String> = BTreeSet::new();
        for i in 0..count {
            // SAFETY: `i < count` within valid collection.
            let Ok(dev) = (unsafe { collection.Item(i) }) else {
                had_query_failure = true;
                continue;
            };
            let id = match read_device_id(&dev) {
                Some(id) if !id.is_empty() => {
                    active_ids.insert(id.clone());
                    id
                }
                _ => {
                    had_query_failure = true;
                    String::new()
                }
            };
            devices.push((dev, id));
        }

        let mut endpoints = Vec::with_capacity(devices.len());
        let mut raw_sessions = Vec::new();
        let mut ep_cache = self
            .endpoint_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let current_pass = ep_cache.begin_pass(
            &default_console,
            &default_comms,
            &active_ids,
            had_query_failure,
        );

        for (dev, id) in devices {
            let info = ep_cache.resolve_with(&id, current_pass, || {
                let name_opt = read_device_friendly_name(&dev);
                let mut queried = MixFormatInfo {
                    sample_rate: 0,
                    channels: 0,
                    bits_per_sample: 0,
                    block_align: 0,
                    is_float: false,
                };
                let mut fmt_ok = false;
                // SAFETY: Activates `IAudioClient` on cold start, topology change, or TTL expiry
                // to inspect native mix format.
                if let Ok(client) = unsafe { dev.Activate::<IAudioClient>(CLSCTX_ALL, None) }
                    && let Ok(ptr) = unsafe { client.GetMixFormat() }
                {
                    if let Ok(parsed) = parse_mix_format(ptr) {
                        queried = parsed;
                        fmt_ok = queried.sample_rate > 0;
                    }
                    // SAFETY: Frees COM-allocated WAVEFORMATEX returned by `GetMixFormat`.
                    unsafe { CoTaskMemFree(Some(ptr.cast())) };
                }
                let name_ok = name_opt.is_some();
                (name_opt.unwrap_or_default(), queried, name_ok && fmt_ok)
            });

            if include_sessions {
                // SAFETY: Activates `IAudioSessionManager2` on this active render endpoint.
                match unsafe { dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }
                    .and_then(|mgr| unsafe { mgr.GetSessionEnumerator() })
                {
                    Ok(sess_enum) => {
                        let sess_count = match unsafe { sess_enum.GetCount() } {
                            Ok(c) => c,
                            Err(_) => {
                                ep_cache.invalidate_endpoint(&id);
                                0
                            }
                        };
                        for s in 0..sess_count {
                            let Ok(ctrl) = (unsafe { sess_enum.GetSession(s) }) else {
                                continue;
                            };
                            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                                continue;
                            };
                            // SAFETY: Queries session state, owner PID, and system-sounds flag.
                            let raw_state =
                                unsafe { ctrl.GetState() }.unwrap_or(AudioSessionStateInactive);
                            let state = if raw_state == AudioSessionStateActive {
                                AudioSessionState::Active
                            } else if raw_state == AudioSessionStateExpired {
                                AudioSessionState::Expired
                            } else {
                                AudioSessionState::Inactive
                            };
                            let pid = unsafe { ctrl2.GetProcessId() }.unwrap_or(0);
                            let is_system_sounds = unsafe { ctrl2.IsSystemSoundsSession() } == S_OK;
                            raw_sessions.push(RawAudioSession {
                                endpoint_id: id.clone(),
                                endpoint_name: info.name.clone(),
                                pid,
                                state,
                                is_system_sounds,
                            });
                        }
                    }
                    Err(_) => {
                        ep_cache.invalidate_endpoint(&id);
                    }
                }
            }

            endpoints.push(EndpointMetadata {
                is_default_console: !default_console.is_empty() && id == default_console,
                is_default_comms: !default_comms.is_empty() && id == default_comms,
                id,
                name: info.name,
                sample_rate: info.fmt.sample_rate,
                channels: info.fmt.channels,
                bits_per_sample: info.fmt.bits_per_sample,
                is_float: info.fmt.is_float,
                driver_info: None,
            });
        }
        if had_query_failure {
            ep_cache.invalidate_all();
        } else {
            ep_cache.retain_active(&active_ids);
        }
        Ok((endpoints, raw_sessions))
    }
}

impl SessionDirectory for WasapiSessionDirectory {
    fn snapshot_os(&self) -> OsEvidence {
        let key = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
        OsEvidence {
            product_name: read_reg_string(key, w!("ProductName")),
            display_version: read_reg_string(key, w!("DisplayVersion")),
            build_number: read_reg_string(key, w!("CurrentBuildNumber")),
            ubr: read_reg_dword(key, w!("UBR")),
            arch: std::env::consts::ARCH.to_string(),
        }
    }

    fn snapshot_endpoints(&self) -> Result<Vec<EndpointMetadata>, AudioError> {
        self.enumerate_endpoints_and_raw_sessions(false)
            .map(|(endpoints, _)| endpoints)
    }

    fn snapshot_processes(&self) -> Result<Vec<ProcessIdentity>, AudioError> {
        let table = snapshot_toolhelp_process_table()?;
        let mut out = Vec::with_capacity(table.len());

        let mut cache = self
            .metadata_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snapshot_gen = cache.begin_snapshot();

        for (&pid, (parent_pid, exe_name)) in &table {
            let (creation_time_100ns, exe_path) = cache.resolve_with(
                pid,
                Some(snapshot_gen),
                open_limited_process_and_time,
                query_full_process_image_name,
            );
            let parent_absent = parent_pid.is_some_and(|pp| !table.contains_key(&pp));
            cache.record_topology(
                pid,
                creation_time_100ns,
                exe_name.clone(),
                *parent_pid,
                parent_absent,
                snapshot_gen,
            );
            out.push(ProcessIdentity {
                pid,
                creation_time_100ns,
                exe_name: exe_name.clone(),
                exe_path,
                parent_pid: *parent_pid,
            });
        }
        cache.prune_unseen(snapshot_gen);
        Ok(out)
    }

    fn snapshot_active_sessions(&self) -> Result<Vec<AudioSessionRecord>, AudioError> {
        self.snapshot_reconcile_inputs().map(|snap| snap.sessions)
    }

    fn snapshot_active_sessions_with_processes(
        &self,
        processes: &[ProcessIdentity],
    ) -> Result<Vec<AudioSessionRecord>, AudioError> {
        let (_, raw_sessions) = self.enumerate_endpoints_and_raw_sessions(true)?;
        let proc_map: HashMap<u32, &ProcessIdentity> =
            processes.iter().map(|p| (p.pid, p)).collect();
        let mut sessions = Vec::with_capacity(raw_sessions.len());

        for raw in raw_sessions {
            let process = proc_map.get(&raw.pid).copied().cloned().unwrap_or_else(|| {
                let (creation_time_100ns, exe_path) = self.query_cached_metadata(raw.pid);
                let exe_name = exe_path
                    .as_deref()
                    .map(normalize_exe_name)
                    .unwrap_or_else(|| format!("pid-{}", raw.pid));
                ProcessIdentity {
                    pid: raw.pid,
                    creation_time_100ns,
                    exe_name,
                    exe_path,
                    parent_pid: None,
                }
            });
            let is_uwp_host = process.normalized_exe_name() == "applicationframehost.exe";
            sessions.push(AudioSessionRecord {
                endpoint_id: raw.endpoint_id,
                endpoint_name: raw.endpoint_name,
                process,
                state: raw.state,
                is_system_sounds: raw.is_system_sounds,
                is_uwp_host,
            });
        }
        Ok(sessions)
    }

    fn snapshot_reconcile_inputs(&self) -> Result<ReconcileSnapshot, AudioError> {
        let (endpoints, raw_sessions) = self.enumerate_endpoints_and_raw_sessions(true)?;
        // Only ACTIVE non-system sessions participate in ancestor-chain routing; inactive/expired
        // sessions frequently reference already-exited PIDs and do not need ToolHelp walks.
        let mut active_pids: Vec<u32> = Vec::new();
        let mut seen_active: BTreeSet<u32> = BTreeSet::new();
        for raw in &raw_sessions {
            if raw.state == AudioSessionState::Active
                && !raw.is_system_sounds
                && raw.pid != 0
                && seen_active.insert(raw.pid)
            {
                active_pids.push(raw.pid);
            }
        }

        let resolved_map: HashMap<u32, ProcessIdentity> = if active_pids.is_empty() {
            HashMap::new()
        } else {
            let fast_hit = {
                let mut cache = self
                    .metadata_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.try_resolve_cached_chains(&active_pids, probe_live_process)
            };
            if let Some(map) = fast_hit {
                map
            } else {
                // Slow path: run ToolHelp once and resolve metadata strictly for active session
                // PIDs plus their ancestor chains (never touching hundreds of unrelated PIDs).
                let table = snapshot_toolhelp_process_table()?;
                let mut chain_pids: BTreeSet<u32> = BTreeSet::new();
                for &start_pid in &active_pids {
                    let mut cur = start_pid;
                    for _ in 0..MAX_ANCESTOR_WALK_DEPTH {
                        if !chain_pids.insert(cur) {
                            break;
                        }
                        if let Some((Some(ppid), _)) = table.get(&cur) {
                            cur = *ppid;
                        } else {
                            break;
                        }
                    }
                }

                let mut cache = self
                    .metadata_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let snapshot_gen = cache.begin_snapshot();
                cache.prune_not_in_live_map(&table);

                let mut map = HashMap::with_capacity(chain_pids.len());
                for pid in chain_pids {
                    let (creation_time_100ns, exe_path) = cache.resolve_with(
                        pid,
                        Some(snapshot_gen),
                        open_limited_process_and_time,
                        query_full_process_image_name,
                    );
                    if let Some((parent_pid, exe_name)) = table.get(&pid) {
                        let parent_absent = parent_pid.is_some_and(|pp| !table.contains_key(&pp));
                        cache.record_topology(
                            pid,
                            creation_time_100ns,
                            exe_name.clone(),
                            *parent_pid,
                            parent_absent,
                            snapshot_gen,
                        );
                        map.insert(
                            pid,
                            ProcessIdentity {
                                pid,
                                creation_time_100ns,
                                exe_name: exe_name.clone(),
                                exe_path,
                                parent_pid: *parent_pid,
                            },
                        );
                    } else {
                        let exe_name = exe_path
                            .as_deref()
                            .map(normalize_exe_name)
                            .unwrap_or_else(|| format!("pid-{pid}"));
                        map.insert(
                            pid,
                            ProcessIdentity {
                                pid,
                                creation_time_100ns,
                                exe_name,
                                exe_path,
                                parent_pid: None,
                            },
                        );
                    }
                }
                map
            }
        };

        let mut sessions = Vec::with_capacity(raw_sessions.len());
        for raw in raw_sessions {
            let process = resolved_map.get(&raw.pid).cloned().unwrap_or_else(|| {
                let (creation_time_100ns, exe_path) = if raw.is_system_sounds || raw.pid == 0 {
                    (0, None)
                } else {
                    self.query_cached_metadata(raw.pid)
                };
                let exe_name = exe_path
                    .as_deref()
                    .map(normalize_exe_name)
                    .unwrap_or_else(|| format!("pid-{}", raw.pid));
                ProcessIdentity {
                    pid: raw.pid,
                    creation_time_100ns,
                    exe_name,
                    exe_path,
                    parent_pid: None,
                }
            });
            let is_uwp_host = process.normalized_exe_name() == "applicationframehost.exe";
            sessions.push(AudioSessionRecord {
                endpoint_id: raw.endpoint_id,
                endpoint_name: raw.endpoint_name,
                process,
                state: raw.state,
                is_system_sounds: raw.is_system_sounds,
                is_uwp_host,
            });
        }

        let processes: Vec<ProcessIdentity> = resolved_map.into_values().collect();
        Ok(ReconcileSnapshot {
            processes,
            sessions,
            endpoints: Some(endpoints),
        })
    }

    fn invalidate_endpoint_cache(&self) {
        Self::invalidate_endpoint_cache(self);
    }
}

/// Enumerate deduplicated non-system processes that currently hold an active or inactive Windows
/// audio render session across all active endpoints, returning `(normalized_exe_name, is_active)`.
#[must_use]
pub fn list_running_audio_session_apps() -> Vec<(String, bool)> {
    let self_pid = WasapiSessionDirectory::current_pid();
    let dir = WasapiSessionDirectory::new();
    let Ok(processes) = dir.snapshot_processes() else {
        return Vec::new();
    };
    let Ok(sessions) = dir.snapshot_active_sessions_with_processes(&processes) else {
        return Vec::new();
    };
    let mut by_exe: HashMap<String, bool> = HashMap::new();
    for s in sessions {
        if s.is_system_sounds || s.process.pid == 0 || s.process.pid == self_pid {
            continue;
        }
        let exe = s.process.normalized_exe_name();
        if exe.is_empty() || exe.starts_with("pid-") || exe == "audiodg.exe" {
            continue;
        }
        let is_active = s.state == AudioSessionState::Active;
        by_exe
            .entry(exe)
            .and_modify(|cur| *cur |= is_active)
            .or_insert(is_active);
    }
    let mut out: Vec<(String, bool)> = by_exe.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

#[implement(IMMNotificationClient, IAgileObject)]
struct DeviceNotificationSink {
    tx: SyncSender<AudioTopologyEvent>,
}

impl IAgileObject_Impl for DeviceNotificationSink_Impl {}

impl IMMNotificationClient_Impl for DeviceNotificationSink_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        dwnewstate: DEVICE_STATE,
    ) -> windows_core::Result<()> {
        let device_id = unsafe { pwstrdeviceid.to_string() }.unwrap_or_default();
        let _ = self.tx.try_send(AudioTopologyEvent::DeviceStateChanged {
            device_id,
            state: dwnewstate.0,
        });
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        let device_id = unsafe { pwstrdeviceid.to_string() }.unwrap_or_default();
        let _ = self
            .tx
            .try_send(AudioTopologyEvent::DeviceAdded { device_id });
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> windows_core::Result<()> {
        let device_id = unsafe { pwstrdeviceid.to_string() }.unwrap_or_default();
        let _ = self
            .tx
            .try_send(AudioTopologyEvent::DeviceRemoved { device_id });
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows_core::Result<()> {
        if flow == eRender {
            let role_label = if role == eConsole {
                "console"
            } else if role == eCommunications {
                "communications"
            } else {
                "multimedia"
            };
            let device_id = unsafe { pwstrdefaultdeviceid.to_string() }.unwrap_or_default();
            let _ = self
                .tx
                .try_send(AudioTopologyEvent::DefaultRenderDeviceChanged {
                    role: role_label,
                    device_id,
                });
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows_core::Result<()> {
        Ok(())
    }
}

#[implement(IAudioSessionNotification, IAgileObject)]
struct SessionCreatedSink {
    endpoint_id: String,
    tx: SyncSender<AudioTopologyEvent>,
}

impl IAgileObject_Impl for SessionCreatedSink_Impl {}

impl IAudioSessionNotification_Impl for SessionCreatedSink_Impl {
    fn OnSessionCreated(
        &self,
        _newsession: windows_core::Ref<IAudioSessionControl>,
    ) -> windows_core::Result<()> {
        let _ = self.tx.try_send(AudioTopologyEvent::SessionCreated {
            endpoint_id: self.endpoint_id.clone(),
        });
        Ok(())
    }
}

/// Event-driven Windows COM subscription handle watching default-device changes, endpoint
/// additions/removals, and newly created audio sessions across all active `eRender` endpoints.
///
/// Consumes ~0% CPU while idle (blocks on a Win32 stop event) and unregisters cleanly on `Drop`.
pub struct WasapiTopologyWatcher {
    rx: Receiver<AudioTopologyEvent>,
    stop_event: Arc<SignalEvent>,
    join: Option<JoinHandle<()>>,
}

impl WasapiTopologyWatcher {
    /// Start watching active `eRender` endpoints and audio session creation events.
    pub fn start() -> Result<Self, AudioError> {
        let (tx, rx) = mpsc::sync_channel::<AudioTopologyEvent>(TOPOLOGY_EVENT_CHANNEL_CAP);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), AudioError>>(1);
        let stop_event = Arc::new(SignalEvent::new(true)?);
        let worker_stop = Arc::clone(&stop_event);

        let join = thread::Builder::new()
            .name("wisp-audio-topology".to_string())
            .spawn(move || {
                let _com = match ComMtaGuard::enter() {
                    Ok(g) => g,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                // SAFETY: Instantiates `MMDeviceEnumerator` in MTA.
                let enumerator: IMMDeviceEnumerator =
                    match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                        Ok(e) => e,
                        Err(source) => {
                            let _ = init_tx.send(Err(AudioError::Win32 {
                                context: "CoCreateInstance(MMDeviceEnumerator watcher)",
                                source,
                            }));
                            return;
                        }
                    };

                let dev_sink: IMMNotificationClient =
                    DeviceNotificationSink { tx: tx.clone() }.into();
                // SAFETY: Registers agile non-reentrant notification callback; unregistered before exit.
                if let Err(source) =
                    unsafe { enumerator.RegisterEndpointNotificationCallback(&dev_sink) }
                {
                    let _ = init_tx.send(Err(AudioError::Win32 {
                        context: "IMMDeviceEnumerator::RegisterEndpointNotificationCallback",
                        source,
                    }));
                    return;
                }

                // Subscribe to `IAudioSessionNotification` on every currently active `eRender` endpoint.
                let mut session_subs: Vec<(IAudioSessionManager2, IAudioSessionNotification)> =
                    Vec::new();
                if let Ok(coll) =
                    unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
                {
                    let count = unsafe { coll.GetCount() }.unwrap_or(0);
                    for i in 0..count {
                        if let Ok(dev) = unsafe { coll.Item(i) } {
                            let endpoint_id = read_device_id(&dev).unwrap_or_default();
                            if let Ok(mgr) =
                                unsafe { dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }
                            {
                                let sink: IAudioSessionNotification = SessionCreatedSink {
                                    endpoint_id,
                                    tx: tx.clone(),
                                }
                                .into();
                                // Trigger initial session enumerator creation (Windows requires calling
                                // `GetSessionEnumerator` once so `OnSessionCreated` fires reliably).
                                let _ = unsafe { mgr.GetSessionEnumerator() };
                                if unsafe { mgr.RegisterSessionNotification(&sink) }.is_ok() {
                                    session_subs.push((mgr, sink));
                                }
                            }
                        }
                    }
                }

                let _ = init_tx.send(Ok(()));

                // Sleep with 0% CPU until `stop_event` is signaled.
                let handles = [worker_stop.as_handle()];
                // SAFETY: Valid Win32 event handle kept alive until after join.
                unsafe {
                    let _ = WaitForMultipleObjects(&handles, false, u32::MAX);
                }

                for (mgr, sink) in session_subs {
                    // SAFETY: Balanced with `RegisterSessionNotification`.
                    unsafe {
                        let _ = mgr.UnregisterSessionNotification(&sink);
                    }
                }
                // SAFETY: Balanced with `RegisterEndpointNotificationCallback`.
                unsafe {
                    let _ = enumerator.UnregisterEndpointNotificationCallback(&dev_sink);
                }
            })
            .map_err(|e| AudioError::ComInit(format!("spawn topology watcher: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                rx,
                stop_event,
                join: Some(join),
            }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = join.join();
                Err(AudioError::ComInit(
                    "topology watcher thread exited before init".to_string(),
                ))
            }
        }
    }

    /// Non-blockingly drain all pending topology events.
    pub fn drain_events(&self, out: &mut Vec<AudioTopologyEvent>) {
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
    }
}

impl Drop for WasapiTopologyWatcher {
    fn drop(&mut self) {
        self.stop_event.signal();
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

// ============================================================================
// Pure-Rust Lifecycle & Mixing Coordinator (Generic over Backend + Directory)
// ============================================================================

/// Configuration for `DesktopAll` aggregate loopback capture inside [`ProcessIsolationCoordinator`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopAllMode {
    /// Do not open a `DesktopAll` stream (`0` overhead when unused).
    Disabled,
    /// Open `ExcludeProcessTree(self_pid)` so Wisp's own sidetone / preview never loops back.
    ExcludeSelfProcessTree { self_pid: u32 },
}

struct ActiveRootStream {
    stream: Box<dyn LoopbackStream>,
    aligner: QpcStemAligner,
    packet_scratch: Vec<LoopbackPacket>,
}

/// Coordinates lazy per-category process-loopback activation, root reconciliation, restart and
/// device-invalidation recovery, QPC-aligned 10 ms stem summation, and immutable [`CaptureManifest`]
/// telemetry.
pub struct ProcessIsolationCoordinator<B: ProcessAudioBackend, D: SessionDirectory> {
    backend: B,
    directory: D,
    policy: CategoryPolicy,
    enabled_categories: BTreeSet<AudioTrackCategory>,
    desktop_all_mode: DesktopAllMode,
    origin_qpc_hns: i64,
    active_roots: BTreeMap<(AudioTrackCategory, u32), ActiveRootStream>,
    desktop_stream: Option<ActiveRootStream>,
    /// Last active root set per category (used to detect live PID restarts cleanly).
    last_roots_by_category: BTreeMap<AudioTrackCategory, BTreeSet<u32>>,
    /// Timestamp when a category lost its previous root(s), for recovery-latency telemetry.
    category_lost_at_qpc: BTreeMap<AudioTrackCategory, i64>,
    /// Cumulative counters carried forward from retired/reopened streams.
    retired_dropped_packets: u64,
    retired_discontinuities: u64,
    retired_timestamp_errors: u64,
    retired_qpc_gaps_bridged: u64,
    manifest: CaptureManifest,
    /// Reusable per-poll scratch buffers (eliminates per-10ms-tick `BTreeMap`/`Vec` churn).
    ready_scratch: Vec<StemFrame>,
    cat_accum_scratch: Vec<StemFrame>,
    cat_merge_scratch: Vec<StemFrame>,
    invalidated_scratch: Vec<(AudioTrackCategory, u32)>,
}

impl<B: ProcessAudioBackend, D: SessionDirectory> ProcessIsolationCoordinator<B, D> {
    /// Create a new coordinator anchored at shared QPC timestamp `origin_qpc_hns`.
    /// No audio streams are opened until [`Self::reconcile`] runs for enabled active categories.
    pub fn new(
        backend: B,
        directory: D,
        policy: CategoryPolicy,
        enabled_categories: BTreeSet<AudioTrackCategory>,
        desktop_all_mode: DesktopAllMode,
        origin_qpc_hns: i64,
    ) -> Self {
        let os = directory.snapshot_os();
        let endpoints = directory.snapshot_endpoints().unwrap_or_default();
        let manifest = CaptureManifest {
            os,
            endpoints,
            ..CaptureManifest::default()
        };
        Self {
            backend,
            directory,
            policy,
            enabled_categories,
            desktop_all_mode,
            origin_qpc_hns,
            active_roots: BTreeMap::new(),
            desktop_stream: None,
            last_roots_by_category: BTreeMap::new(),
            category_lost_at_qpc: BTreeMap::new(),
            retired_dropped_packets: 0,
            retired_discontinuities: 0,
            retired_timestamp_errors: 0,
            retired_qpc_gaps_bridged: 0,
            manifest,
            ready_scratch: Vec::with_capacity(16),
            cat_accum_scratch: Vec::with_capacity(16),
            cat_merge_scratch: Vec::with_capacity(16),
            invalidated_scratch: Vec::with_capacity(4),
        }
    }

    fn retire_stream_telemetry(&mut self, active: &ActiveRootStream) {
        self.retired_dropped_packets = self
            .retired_dropped_packets
            .saturating_add(active.stream.dropped_packets());
        let s = active.aligner.stats();
        self.retired_discontinuities = self
            .retired_discontinuities
            .saturating_add(s.discontinuity_count);
        self.retired_timestamp_errors = self
            .retired_timestamp_errors
            .saturating_add(s.timestamp_error_count);
        self.retired_qpc_gaps_bridged = self
            .retired_qpc_gaps_bridged
            .saturating_add(s.qpc_gap_bridged_count);
        if s.max_qpc_gap_ms > self.manifest.telemetry.max_qpc_gap_ms {
            self.manifest.telemetry.max_qpc_gap_ms = s.max_qpc_gap_ms;
        }
    }

    #[must_use]
    pub fn active_stream_count(&self) -> usize {
        self.active_roots.len() + usize::from(self.desktop_stream.is_some())
    }

    #[must_use]
    pub const fn manifest(&self) -> &CaptureManifest {
        &self.manifest
    }

    #[must_use]
    pub const fn policy(&self) -> &CategoryPolicy {
        &self.policy
    }

    pub fn policy_mut(&mut self) -> &mut CategoryPolicy {
        &mut self.policy
    }

    /// Invalidate cached audio endpoint metadata in the backing [`SessionDirectory`].
    pub fn invalidate_endpoint_cache(&self) {
        self.directory.invalidate_endpoint_cache();
    }

    /// Reconcile live active audio sessions and process trees against enabled categories.
    ///
    /// Lazily opens `ProcessAudioBackend` streams only for enabled categories with active disjoint
    /// roots, tears down exited/disabled roots, handles `E_ACCESSDENIED` cleanly as
    /// `SourceConfidence::Unavailable`, and records restart recovery telemetry.
    pub fn reconcile(&mut self, now_qpc_hns: i64) -> Result<(), AudioError> {
        let ReconcileSnapshot {
            processes,
            sessions,
            endpoints,
        } = self.directory.snapshot_reconcile_inputs()?;
        if let Some(endpoints) = endpoints {
            self.manifest.endpoints = endpoints;
        }

        let plan = resolve_category_plan(
            &processes,
            &sessions,
            &self.policy,
            &self.enabled_categories,
        );
        self.manifest.uncategorized_in_desktop |= plan.uncategorized_in_desktop;
        for exe in &plan.uncategorized_processes {
            if !self.manifest.uncategorized_processes.contains(exe) {
                self.manifest.uncategorized_processes.push(exe.clone());
            }
        }
        self.manifest.uncategorized_processes.sort();

        // Manage optional self-excluded `DesktopAll` stream.
        if self
            .enabled_categories
            .contains(&AudioTrackCategory::DesktopAll)
            && let DesktopAllMode::ExcludeSelfProcessTree { self_pid } = self.desktop_all_mode
        {
            if self.desktop_stream.is_none() {
                match self
                    .backend
                    .open_process_tree(self_pid, LoopbackMode::ExcludeProcessTree)
                {
                    Ok(stream) => {
                        let mut aligner = QpcStemAligner::new(
                            AudioTrackCategory::DesktopAll,
                            self.origin_qpc_hns,
                        );
                        // Advance aligner cursor in O(1) to `now_qpc_hns - 60 ms` so late opens
                        // neither backfill old ticks nor allocate gigabytes after long uptime.
                        aligner.advance_to_qpc(now_qpc_hns.saturating_sub(6 * STEM_FRAME_HNS));
                        self.desktop_stream = Some(ActiveRootStream {
                            stream,
                            aligner,
                            packet_scratch: Vec::with_capacity(16),
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to open self-excluded DesktopAll stream");
                        self.manifest.categories.insert(
                            AudioTrackCategory::DesktopAll,
                            CategoryManifestEntry {
                                category: AudioTrackCategory::DesktopAll,
                                root_pids: Vec::new(),
                                processes: Vec::new(),
                                confidence: SourceConfidence::Unavailable {
                                    reason: err.to_string(),
                                },
                                active_intervals: Vec::new(),
                            },
                        );
                    }
                }
            }
        } else if let Some(mut desktop) = self.desktop_stream.take() {
            self.retire_stream_telemetry(&desktop);
            desktop.stream.stop();
        }

        // Build desired `(category, root_pid)` set.
        let mut desired: BTreeSet<(AudioTrackCategory, u32)> = BTreeSet::new();
        for (cat, target) in &plan.targets {
            for &pid in &target.root_pids {
                desired.insert((*cat, pid));
            }
        }

        // Close any active streams no longer in `desired`.
        let stale_keys: Vec<(AudioTrackCategory, u32)> = self
            .active_roots
            .keys()
            .copied()
            .filter(|k| !desired.contains(k))
            .collect();
        for key in stale_keys {
            if let Some(mut active) = self.active_roots.remove(&key) {
                self.retire_stream_telemetry(&active);
                active.stream.stop();
            }
            // Only mark the category as lost if NO sibling root streams remain active in `key.0`.
            if !self.active_roots.keys().any(|&(c, _)| c == key.0) {
                self.category_lost_at_qpc
                    .entry(key.0)
                    .or_insert(now_qpc_hns);
            }
        }

        // Open newly required roots lazily and update manifest entries.
        for (&cat, target) in &plan.targets {
            let new_pid_set: BTreeSet<u32> = target.root_pids.iter().copied().collect();
            let prev_pid_set = self.last_roots_by_category.get(&cat);
            let had_lost_root = self.category_lost_at_qpc.contains_key(&cat);
            let is_restart = had_lost_root
                || prev_pid_set.is_some_and(|prev| {
                    !prev.is_empty() && prev.is_disjoint(&new_pid_set) && !new_pid_set.is_empty()
                });

            let mut open_failures: Vec<String> = Vec::new();
            let mut opened_any_new = false;

            for &root_pid in &target.root_pids {
                if self.active_roots.contains_key(&(cat, root_pid)) {
                    continue;
                }
                match self
                    .backend
                    .open_process_tree(root_pid, LoopbackMode::IncludeProcessTree)
                {
                    Ok(stream) => {
                        let mut aligner = QpcStemAligner::new(cat, self.origin_qpc_hns);
                        aligner.advance_to_qpc(now_qpc_hns.saturating_sub(6 * STEM_FRAME_HNS));
                        self.active_roots.insert(
                            (cat, root_pid),
                            ActiveRootStream {
                                stream,
                                aligner,
                                packet_scratch: Vec::with_capacity(16),
                            },
                        );
                        opened_any_new = true;
                        debug!(category = ?cat, root_pid, "opened WASAPI process loopback root");
                    }
                    Err(err) => {
                        warn!(category = ?cat, root_pid, error = %err, "process loopback open failed");
                        open_failures.push(format!("PID {root_pid}: {err}"));
                    }
                }
            }

            if is_restart && opened_any_new {
                self.manifest.telemetry.restarts_recovered += 1;
                if let Some(lost_at) = self.category_lost_at_qpc.remove(&cat) {
                    let rec_ms =
                        ((now_qpc_hns - lost_at).max(0) as f64) / (HNS_PER_MILLISECOND as f64);
                    if rec_ms > self.manifest.telemetry.max_recovery_ms {
                        self.manifest.telemetry.max_recovery_ms = rec_ms;
                    }
                }
            } else if opened_any_new {
                self.category_lost_at_qpc.remove(&cat);
            }

            if !new_pid_set.is_empty() {
                self.last_roots_by_category.insert(cat, new_pid_set);
            }

            let confidence = if !open_failures.is_empty()
                && !target
                    .root_pids
                    .iter()
                    .any(|pid| self.active_roots.contains_key(&(cat, *pid)))
            {
                SourceConfidence::Unavailable {
                    reason: open_failures.join("; "),
                }
            } else {
                target.confidence.clone()
            };

            self.manifest
                .categories
                .entry(cat)
                .and_modify(|entry| {
                    entry.root_pids = target.root_pids.clone();
                    entry.processes = target.matched_processes.clone();
                    entry.confidence = confidence.clone();
                })
                .or_insert_with(|| CategoryManifestEntry {
                    category: cat,
                    root_pids: target.root_pids.clone(),
                    processes: target.matched_processes.clone(),
                    confidence,
                    active_intervals: Vec::new(),
                });
        }

        // Expire old `active_intervals` outside the rolling 21-minute window during 1 Hz reconcile
        // so even idle/silent categories reclaim stale interval history cleanly.
        for entry in self.manifest.categories.values_mut() {
            prune_active_intervals(&mut entry.active_intervals, now_qpc_hns, false, false);
        }

        Ok(())
    }

    /// Drain all active process-loopback streams, recover any invalidated streams automatically,
    /// align packets onto the shared 10 ms QPC grid, sum multi-root categories, and append ready
    /// [`StemFrame`]s up to `emit_until_qpc_hns` into `out`.
    pub fn poll_and_emit(&mut self, emit_until_qpc_hns: i64, out: &mut Vec<StemFrame>) {
        // 1. Drain optional `DesktopAll` stream first.
        if let Some(mut desktop) = self.desktop_stream.take() {
            desktop.packet_scratch.clear();
            let drain_res = desktop.stream.drain_packets(&mut desktop.packet_scratch);
            for pkt in &desktop.packet_scratch {
                desktop.aligner.push_packet(
                    pkt.pts_qpc_hns,
                    &pkt.frames,
                    pkt.silent_frame_count,
                    pkt.is_silent,
                    pkt.is_discontinuity,
                    pkt.is_timestamp_error,
                );
            }
            let desktop_out_start = out.len();
            desktop.aligner.drain_ready(emit_until_qpc_hns, out);
            self.record_aligner_telemetry(desktop.aligner.stats());
            for frame in &out[desktop_out_start..] {
                self.record_single_interval(frame);
            }

            if matches!(drain_res, Err(AudioError::DeviceInvalidated)) {
                self.manifest.telemetry.invalidation_count =
                    self.manifest.telemetry.invalidation_count.saturating_add(1);
                self.retired_dropped_packets = self
                    .retired_dropped_packets
                    .saturating_add(desktop.stream.dropped_packets());
                desktop.stream.stop();
                let pid = desktop.stream.target_pid();
                let mode = desktop.stream.mode();
                if let Ok(reopened) = self.backend.open_process_tree(pid, mode) {
                    self.manifest.telemetry.device_swaps_recovered += 1;
                    desktop.stream = reopened;
                    self.desktop_stream = Some(desktop);
                }
            } else {
                self.desktop_stream = Some(desktop);
            }
        }

        // 2. Drain every active per-category root stream and accumulate by `(category, pts_qpc_hns)`.
        // `self.active_roots` is a `BTreeMap<(AudioTrackCategory, u32), _>`, so all roots for a
        // category are visited contiguously in canonical category order, and each aligner emits
        // frames in strictly ascending `pts_qpc_hns` order — avoiding per-tick `BTreeMap` allocs.
        self.invalidated_scratch.clear();
        self.cat_accum_scratch.clear();
        let per_cat_out_start = out.len();
        let mut current_cat: Option<AudioTrackCategory> = None;

        for (&(cat, root_pid), active) in &mut self.active_roots {
            if current_cat != Some(cat) {
                if !self.cat_accum_scratch.is_empty() {
                    out.append(&mut self.cat_accum_scratch);
                }
                current_cat = Some(cat);
            }

            active.packet_scratch.clear();
            let drain_res = active.stream.drain_packets(&mut active.packet_scratch);
            for pkt in &active.packet_scratch {
                active.aligner.push_packet(
                    pkt.pts_qpc_hns,
                    &pkt.frames,
                    pkt.silent_frame_count,
                    pkt.is_silent,
                    pkt.is_discontinuity,
                    pkt.is_timestamp_error,
                );
            }

            if self.cat_accum_scratch.is_empty() {
                active
                    .aligner
                    .drain_ready(emit_until_qpc_hns, &mut self.cat_accum_scratch);
            } else {
                self.ready_scratch.clear();
                active
                    .aligner
                    .drain_ready(emit_until_qpc_hns, &mut self.ready_scratch);
                merge_sorted_category_frames(
                    &mut self.cat_accum_scratch,
                    &mut self.ready_scratch,
                    &mut self.cat_merge_scratch,
                );
            }

            if matches!(drain_res, Err(AudioError::DeviceInvalidated)) {
                self.invalidated_scratch.push((cat, root_pid));
            }
        }
        if !self.cat_accum_scratch.is_empty() {
            out.append(&mut self.cat_accum_scratch);
        }

        // Sync cumulative telemetry across retired streams, desktop_stream, and active aligners.
        let mut total_disc = self.retired_discontinuities;
        let mut total_ts_err = self.retired_timestamp_errors;
        let mut total_gaps = self.retired_qpc_gaps_bridged;
        let mut total_drops = self.retired_dropped_packets;
        let mut max_gap = self.manifest.telemetry.max_qpc_gap_ms;
        for active in self.desktop_stream.iter().chain(self.active_roots.values()) {
            let s = active.aligner.stats();
            total_disc = total_disc.saturating_add(s.discontinuity_count);
            total_ts_err = total_ts_err.saturating_add(s.timestamp_error_count);
            total_gaps = total_gaps.saturating_add(s.qpc_gap_bridged_count);
            total_drops = total_drops.saturating_add(active.stream.dropped_packets());
            if s.max_qpc_gap_ms > max_gap {
                max_gap = s.max_qpc_gap_ms;
            }
        }
        self.manifest.telemetry.dropped_packets =
            self.manifest.telemetry.dropped_packets.max(total_drops);
        self.manifest.telemetry.discontinuity_count =
            self.manifest.telemetry.discontinuity_count.max(total_disc);
        self.manifest.telemetry.timestamp_error_count = self
            .manifest
            .telemetry
            .timestamp_error_count
            .max(total_ts_err);
        self.manifest.telemetry.qpc_gap_bridged_count = self
            .manifest
            .telemetry
            .qpc_gap_bridged_count
            .max(total_gaps);
        self.manifest.telemetry.max_qpc_gap_ms = max_gap;

        // 3. Re-open any invalidated roots immediately (device-swap recovery).
        for idx in 0..self.invalidated_scratch.len() {
            let (cat, root_pid) = self.invalidated_scratch[idx];
            self.manifest.telemetry.invalidation_count =
                self.manifest.telemetry.invalidation_count.saturating_add(1);
            if let Some(mut old) = self.active_roots.remove(&(cat, root_pid)) {
                self.retired_dropped_packets = self
                    .retired_dropped_packets
                    .saturating_add(old.stream.dropped_packets());
                old.stream.stop();
                match self
                    .backend
                    .open_process_tree(root_pid, LoopbackMode::IncludeProcessTree)
                {
                    Ok(reopened) => {
                        self.manifest.telemetry.device_swaps_recovered += 1;
                        old.stream = reopened;
                        self.active_roots.insert((cat, root_pid), old);
                        debug!(category = ?cat, root_pid, "reopened invalidated process loopback stream");
                    }
                    Err(err) => {
                        warn!(category = ?cat, root_pid, error = %err, "failed to reopen invalidated stream");
                        if let Some(entry) = self.manifest.categories.get_mut(&cat) {
                            entry.confidence = SourceConfidence::Unavailable {
                                reason: err.to_string(),
                            };
                        }
                    }
                }
            }
        }
        self.invalidated_scratch.clear();

        // 4. Record active intervals for newly emitted per-category frames.
        for frame in &out[per_cat_out_start..] {
            self.record_single_interval(frame);
        }
    }

    fn record_aligner_telemetry(&mut self, stats: crate::resampler::AlignerStats) {
        self.manifest.telemetry.discontinuity_count = self
            .manifest
            .telemetry
            .discontinuity_count
            .max(stats.discontinuity_count);
        self.manifest.telemetry.timestamp_error_count = self
            .manifest
            .telemetry
            .timestamp_error_count
            .max(stats.timestamp_error_count);
        self.manifest.telemetry.qpc_gap_bridged_count = self
            .manifest
            .telemetry
            .qpc_gap_bridged_count
            .max(stats.qpc_gap_bridged_count);
        if stats.max_qpc_gap_ms > self.manifest.telemetry.max_qpc_gap_ms {
            self.manifest.telemetry.max_qpc_gap_ms = stats.max_qpc_gap_ms;
        }
    }

    fn record_single_interval(&mut self, frame: &StemFrame) {
        if frame.flags.contains(StemFrameFlags::SILENT) {
            return;
        }
        let start = frame.pts_qpc_hns;
        let end = frame.pts_qpc_hns + frame.duration_hns;
        let entry = self
            .manifest
            .categories
            .entry(frame.category)
            .or_insert_with(|| CategoryManifestEntry {
                category: frame.category,
                root_pids: Vec::new(),
                processes: Vec::new(),
                confidence: SourceConfidence::IsolatedVerified,
                active_intervals: Vec::new(),
            });
        if let Some(last) = entry.active_intervals.last_mut()
            && start <= last.end_qpc_hns + STEM_FRAME_HNS
        {
            last.end_qpc_hns = last.end_qpc_hns.max(end);
        } else {
            prune_active_intervals(&mut entry.active_intervals, end, true, true);
            entry.active_intervals.push(ObservedInterval {
                start_qpc_hns: start,
                end_qpc_hns: end,
            });
        }
    }

    /// Cleanly stop and release every active stream (zero lingering threads/handles).
    pub fn stop_all(&mut self) {
        for (_, mut active) in std::mem::take(&mut self.active_roots) {
            active.stream.stop();
        }
        if let Some(mut desktop) = self.desktop_stream.take() {
            desktop.stream.stop();
        }
    }
}

impl<B: ProcessAudioBackend, D: SessionDirectory> Drop for ProcessIsolationCoordinator<B, D> {
    fn drop(&mut self) {
        self.stop_all();
    }
}

fn prune_active_intervals(
    intervals: &mut Vec<ObservedInterval>,
    newest_end_qpc_hns: i64,
    enforce_cap_for_push: bool,
    use_expiry_hysteresis: bool,
) {
    if intervals.is_empty() {
        return;
    }
    let cutoff = newest_end_qpc_hns.saturating_sub(ACTIVE_INTERVAL_RETENTION_HNS);
    let cap = if enforce_cap_for_push {
        MAX_ACTIVE_INTERVALS_PER_CATEGORY.saturating_sub(1)
    } else {
        MAX_ACTIVE_INTERVALS_PER_CATEGORY
    };
    let should_expire_by_time = if !use_expiry_hysteresis || intervals.len() > cap {
        intervals[0].end_qpc_hns < cutoff
    } else {
        intervals[0].end_qpc_hns < cutoff.saturating_sub(ACTIVE_INTERVAL_EXPIRY_HYSTERESIS_HNS)
    };
    if should_expire_by_time {
        let expired = intervals.partition_point(|iv| iv.end_qpc_hns < cutoff);
        if expired > 0 {
            intervals.drain(..expired);
        }
    }
    if intervals.len() > cap {
        let target_len = MAX_ACTIVE_INTERVALS_PER_CATEGORY
            .saturating_sub(ACTIVE_INTERVAL_PRUNE_BATCH)
            .min(cap);
        let drop_count = intervals.len().saturating_sub(target_len);
        if drop_count > 0 {
            intervals.drain(..drop_count);
        }
    }
}

fn merge_stem_frame(acc: &mut StemFrame, frame: StemFrame) {
    let acc_silent = acc.flags.contains(StemFrameFlags::SILENT);
    let frame_silent = frame.flags.contains(StemFrameFlags::SILENT);
    let merged_flags = acc.flags.union(frame.flags);

    if frame_silent {
        // Incoming root is silent: skip the 480-sample addition loop and preserve borrowed silence.
        acc.flags = if acc_silent {
            merged_flags
        } else {
            merged_flags.without(StemFrameFlags::SILENT)
        };
        return;
    }

    if acc_silent {
        // Accumulator held zero-alloc borrowed silence while incoming root is active: move directly.
        acc.pcm_48k_stereo_f32 = frame.pcm_48k_stereo_f32;
        acc.flags = merged_flags.without(StemFrameFlags::SILENT);
        return;
    }

    for (dst, src) in acc
        .pcm_48k_stereo_f32
        .to_mut()
        .iter_mut()
        .zip(frame.pcm_48k_stereo_f32.iter())
    {
        dst[0] = (dst[0] + src[0]).clamp(-1.0, 1.0);
        dst[1] = (dst[1] + src[1]).clamp(-1.0, 1.0);
    }
    acc.flags = merged_flags.without(StemFrameFlags::SILENT);
}

fn merge_sorted_category_frames(
    accum: &mut Vec<StemFrame>,
    incoming: &mut Vec<StemFrame>,
    scratch: &mut Vec<StemFrame>,
) {
    if incoming.is_empty() {
        return;
    }
    if accum.is_empty() {
        std::mem::swap(accum, incoming);
        return;
    }
    // Fast path (steady state): both roots emitted identical contiguous QPC tick grids.
    if accum.len() == incoming.len()
        && accum[0].pts_qpc_hns == incoming[0].pts_qpc_hns
        && accum[accum.len() - 1].pts_qpc_hns == incoming[incoming.len() - 1].pts_qpc_hns
        && accum
            .iter()
            .zip(incoming.iter())
            .all(|(a, b)| a.pts_qpc_hns == b.pts_qpc_hns)
    {
        for (acc, frame) in accum.iter_mut().zip(incoming.drain(..)) {
            merge_stem_frame(acc, frame);
        }
        return;
    }

    // General O(M + N) sorted merge when a sibling root joined mid-session with an offset grid.
    scratch.clear();
    scratch.reserve(accum.len().max(incoming.len()));
    {
        let mut a_iter = accum.drain(..).peekable();
        let mut b_iter = incoming.drain(..).peekable();
        loop {
            match (a_iter.peek(), b_iter.peek()) {
                (Some(a), Some(b)) => match a.pts_qpc_hns.cmp(&b.pts_qpc_hns) {
                    std::cmp::Ordering::Less => {
                        if let Some(item) = a_iter.next() {
                            scratch.push(item);
                        }
                    }
                    std::cmp::Ordering::Greater => {
                        if let Some(item) = b_iter.next() {
                            scratch.push(item);
                        }
                    }
                    std::cmp::Ordering::Equal => {
                        if let (Some(mut acc), Some(frame)) = (a_iter.next(), b_iter.next()) {
                            merge_stem_frame(&mut acc, frame);
                            scratch.push(acc);
                        }
                    }
                },
                (Some(_), None) => {
                    scratch.extend(a_iter);
                    break;
                }
                (None, Some(_)) => {
                    scratch.extend(b_iter);
                    break;
                }
                (None, None) => break,
            }
        }
    }
    std::mem::swap(accum, scratch);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resampler::{STEM_FRAME_SAMPLES, measure_tone};
    use std::f64::consts::TAU;

    fn sine_block(hz: f64, amp: f64, start_sample: usize, count: usize) -> Vec<[f32; 2]> {
        (0..count)
            .map(|i| {
                let s = (amp
                    * (TAU * hz * ((start_sample + i) as f64) / f64::from(STEM_SAMPLE_RATE)).sin())
                    as f32;
                [s, s]
            })
            .collect()
    }

    type MockQueueMap = Arc<Mutex<HashMap<u32, Vec<Result<LoopbackPacket, AudioError>>>>>;

    #[derive(Clone)]
    struct MockWorld {
        processes: Arc<Mutex<Vec<ProcessIdentity>>>,
        sessions: Arc<Mutex<Vec<AudioSessionRecord>>>,
        queues: MockQueueMap,
        denied_pids: Arc<Mutex<BTreeSet<u32>>>,
        opened_calls: Arc<Mutex<Vec<(u32, LoopbackMode)>>>,
    }

    impl MockWorld {
        fn new() -> Self {
            Self {
                processes: Arc::new(Mutex::new(Vec::new())),
                sessions: Arc::new(Mutex::new(Vec::new())),
                queues: Arc::new(Mutex::new(HashMap::new())),
                denied_pids: Arc::new(Mutex::new(BTreeSet::new())),
                opened_calls: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn push_packet(&self, pid: u32, pkt: LoopbackPacket) {
            self.queues
                .lock()
                .unwrap()
                .entry(pid)
                .or_default()
                .push(Ok(pkt));
        }

        fn push_invalidation(&self, pid: u32) {
            self.queues
                .lock()
                .unwrap()
                .entry(pid)
                .or_default()
                .push(Err(AudioError::DeviceInvalidated));
        }
    }

    struct MockStream {
        pid: u32,
        mode: LoopbackMode,
        queues: MockQueueMap,
        stopped: bool,
    }

    impl LoopbackStream for MockStream {
        fn target_pid(&self) -> u32 {
            self.pid
        }

        fn mode(&self) -> LoopbackMode {
            self.mode
        }

        fn drain_packets(&mut self, out: &mut Vec<LoopbackPacket>) -> Result<(), AudioError> {
            let mut map = self.queues.lock().unwrap();
            let Some(list) = map.get_mut(&self.pid) else {
                return Ok(());
            };
            for item in std::mem::take(list) {
                out.push(item?);
            }
            Ok(())
        }

        fn stop(&mut self) {
            self.stopped = true;
        }
    }

    struct MockBackend(MockWorld);

    impl ProcessAudioBackend for MockBackend {
        fn open_process_tree(
            &mut self,
            target_pid: u32,
            mode: LoopbackMode,
        ) -> Result<Box<dyn LoopbackStream>, AudioError> {
            self.0.opened_calls.lock().unwrap().push((target_pid, mode));
            if self.0.denied_pids.lock().unwrap().contains(&target_pid) {
                return Err(AudioError::AccessDenied { target_pid });
            }
            Ok(Box::new(MockStream {
                pid: target_pid,
                mode,
                queues: Arc::clone(&self.0.queues),
                stopped: false,
            }))
        }
    }

    struct MockDirectory(MockWorld);

    impl SessionDirectory for MockDirectory {
        fn snapshot_os(&self) -> OsEvidence {
            OsEvidence {
                product_name: "Windows Synthetic Test".to_string(),
                display_version: "24H2".to_string(),
                build_number: "26100".to_string(),
                ubr: 1,
                arch: "x86_64".to_string(),
            }
        }

        fn snapshot_endpoints(&self) -> Result<Vec<EndpointMetadata>, AudioError> {
            Ok(vec![EndpointMetadata {
                id: "{ep-a}".to_string(),
                name: "Test Headset Game".to_string(),
                sample_rate: 48_000,
                channels: 2,
                bits_per_sample: 32,
                is_float: true,
                is_default_console: true,
                is_default_comms: false,
                driver_info: Some("Synthetic Test Driver".to_string()),
            }])
        }

        fn snapshot_processes(&self) -> Result<Vec<ProcessIdentity>, AudioError> {
            Ok(self.0.processes.lock().unwrap().clone())
        }

        fn snapshot_active_sessions(&self) -> Result<Vec<AudioSessionRecord>, AudioError> {
            Ok(self.0.sessions.lock().unwrap().clone())
        }
    }

    fn mk_proc(pid: u32, ppid: Option<u32>, exe: &str, created: u64) -> ProcessIdentity {
        ProcessIdentity {
            pid,
            creation_time_100ns: created,
            exe_name: exe.to_string(),
            exe_path: Some(format!("C:\\Test\\{exe}")),
            parent_pid: ppid,
        }
    }

    fn mk_sess(proc: ProcessIdentity) -> AudioSessionRecord {
        AudioSessionRecord {
            endpoint_id: "{ep-a}".to_string(),
            endpoint_name: "Test Headset Game".to_string(),
            process: proc,
            state: AudioSessionState::Active,
            is_system_sounds: false,
            is_uwp_host: false,
        }
    }

    #[test]
    fn coordinator_zero_allocation_when_disabled_or_idle() {
        let world = MockWorld::new();
        let origin = 1_000_000_000_i64;
        let mut coord = ProcessIsolationCoordinator::new(
            MockBackend(world.clone()),
            MockDirectory(world.clone()),
            CategoryPolicy::default(),
            BTreeSet::new(), // All categories disabled
            DesktopAllMode::Disabled,
            origin,
        );
        let game = mk_proc(10, None, "cs2.exe", 10);
        *world.processes.lock().unwrap() = vec![game.clone()];
        *world.sessions.lock().unwrap() = vec![mk_sess(game)];

        coord.reconcile(origin).expect("reconcile");
        assert_eq!(coord.active_stream_count(), 0);
        assert!(world.opened_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn coordinator_isolates_four_apps_recovers_restart_and_invalidation_and_sums_multi_browser() {
        let world = MockWorld::new();
        let origin = 10_000_000_000_i64;
        let mut enabled: BTreeSet<AudioTrackCategory> = AudioTrackCategory::ISOLATED_APP_CATEGORIES
            .into_iter()
            .collect();
        enabled.insert(AudioTrackCategory::DesktopAll);

        let policy = CategoryPolicy {
            self_pid: Some(9000),
            ..CategoryPolicy::default()
        };
        let mut coord = ProcessIsolationCoordinator::new(
            MockBackend(world.clone()),
            MockDirectory(world.clone()),
            policy,
            enabled,
            DesktopAllMode::ExcludeSelfProcessTree { self_pid: 9000 },
            origin,
        );

        let game = mk_proc(10, None, "VALORANT-Win64-Shipping.exe", 100);
        let chat_v1 = mk_proc(11, None, "Discord.exe", 110);
        let chrome = mk_proc(12, None, "chrome.exe", 120);
        let firefox = mk_proc(13, None, "firefox.exe", 125);
        let music = mk_proc(14, None, "Spotify.exe", 130);
        let uncat = mk_proc(15, None, "soundboard.exe", 135);

        *world.processes.lock().unwrap() = vec![
            game.clone(),
            chat_v1.clone(),
            chrome.clone(),
            firefox.clone(),
            music.clone(),
            uncat.clone(),
        ];
        *world.sessions.lock().unwrap() = vec![
            mk_sess(game.clone()),
            mk_sess(chat_v1),
            mk_sess(chrome.clone()),
            mk_sess(firefox.clone()),
            mk_sess(music.clone()),
            mk_sess(uncat.clone()),
        ];

        coord.reconcile(origin).expect("initial reconcile");
        // 1 Game + 1 Chat + 2 Browsers (Chrome+Firefox) + 1 Music + 1 DesktopAll(self-excluded) = 6.
        assert_eq!(coord.active_stream_count(), 6);
        assert!(coord.manifest().uncategorized_in_desktop);
        assert_eq!(
            coord.manifest().uncategorized_processes,
            vec!["soundboard.exe"]
        );

        // Push 10 ticks (100 ms) of distinct tones: Game=430Hz, Chat=710Hz, Chrome=1010Hz,
        // Firefox=1210Hz, Music=1490Hz.
        for t in 0..10_usize {
            let pts = origin + (t as i64) * STEM_FRAME_HNS;
            let sample_off = t * STEM_FRAME_SAMPLES;
            for &(pid, hz) in &[
                (10_u32, 430.0),
                (11, 710.0),
                (12, 1010.0),
                (13, 1210.0),
                (14, 1490.0),
            ] {
                world.push_packet(
                    pid,
                    LoopbackPacket {
                        pts_qpc_hns: pts,
                        frames: sine_block(hz, 0.25, sample_off, STEM_FRAME_SAMPLES),
                        silent_frame_count: STEM_FRAME_SAMPLES,
                        is_silent: false,
                        is_discontinuity: false,
                        is_timestamp_error: false,
                    },
                );
            }
        }
        let mut emitted = Vec::new();
        coord.poll_and_emit(origin + 10 * STEM_FRAME_HNS, &mut emitted);

        let collect_cat = |frames: &[StemFrame], cat: AudioTrackCategory| -> Vec<[f32; 2]> {
            frames
                .iter()
                .filter(|f| f.category == cat)
                .flat_map(|f| f.pcm_48k_stereo_f32.iter().copied())
                .collect()
        };

        let game_pcm = collect_cat(&emitted, AudioTrackCategory::Game);
        assert_eq!(game_pcm.len(), 4800);
        assert!((measure_tone(&game_pcm, 430.0) - 0.25).abs() < 0.005);
        assert!(measure_tone(&game_pcm, 710.0) < 0.001);

        // Multi-app Browsers stem must contain BOTH Chrome (1010 Hz) and Firefox (1210 Hz), zero Chat.
        let web_pcm = collect_cat(&emitted, AudioTrackCategory::Browsers);
        assert!((measure_tone(&web_pcm, 1010.0) - 0.25).abs() < 0.005);
        assert!((measure_tone(&web_pcm, 1210.0) - 0.25).abs() < 0.005);
        assert!(measure_tone(&web_pcm, 710.0) < 0.001);

        // Simulate Discord exit + restart (`11` -> `21`) AND device invalidation on Game (`10`).
        let chat_v2 = mk_proc(21, None, "Discord.exe", 500);
        *world.processes.lock().unwrap() = vec![
            game.clone(),
            chat_v2.clone(),
            chrome.clone(),
            firefox.clone(),
            music.clone(),
            uncat.clone(),
        ];
        *world.sessions.lock().unwrap() = vec![
            mk_sess(game),
            mk_sess(chat_v2),
            mk_sess(chrome),
            mk_sess(firefox),
            mk_sess(music),
            mk_sess(uncat),
        ];
        coord
            .reconcile(origin + 12 * STEM_FRAME_HNS)
            .expect("restart reconcile");
        assert_eq!(coord.manifest().telemetry.restarts_recovered, 1);

        // Trigger endpoint invalidation on Game PID 10 -> coordinator must reopen transparently.
        world.push_invalidation(10);
        emitted.clear();
        coord.poll_and_emit(origin + 13 * STEM_FRAME_HNS, &mut emitted);
        assert_eq!(coord.manifest().telemetry.device_swaps_recovered, 1);
        assert_eq!(coord.active_stream_count(), 6);

        coord.stop_all();
        assert_eq!(coord.active_stream_count(), 0);
    }

    #[test]
    fn coordinator_degrades_gracefully_on_access_denied_ppl_process() {
        let world = MockWorld::new();
        let origin = 500_000_000_i64;
        world.denied_pids.lock().unwrap().insert(777);

        let val = mk_proc(777, None, "VALORANT-Win64-Shipping.exe", 100);
        *world.processes.lock().unwrap() = vec![val.clone()];
        *world.sessions.lock().unwrap() = vec![mk_sess(val)];

        let mut enabled = BTreeSet::new();
        enabled.insert(AudioTrackCategory::Game);

        let mut coord = ProcessIsolationCoordinator::new(
            MockBackend(world.clone()),
            MockDirectory(world),
            CategoryPolicy::default(),
            enabled,
            DesktopAllMode::Disabled,
            origin,
        );
        coord
            .reconcile(origin)
            .expect("reconcile must not crash on E_ACCESSDENIED");
        assert_eq!(coord.active_stream_count(), 0);
        assert!(matches!(
            coord.manifest().categories[&AudioTrackCategory::Game].confidence,
            SourceConfidence::Unavailable { .. }
        ));
    }

    #[test]
    fn host_session_directory_readonly_smoke_test() {
        // Safe read-only OS/process/endpoint inventory test on the Windows build machine.
        // Never plays audio, opens a mic, or modifies audio routing.
        let dir = WasapiSessionDirectory::new();
        let os = dir.snapshot_os();
        assert!(!os.build_number.is_empty(), "OS build should be populated");
        let procs = dir.snapshot_processes().expect("ToolHelp process snapshot");
        let my_pid = WasapiSessionDirectory::current_pid();
        assert!(
            procs
                .iter()
                .any(|p| p.pid == my_pid && p.creation_time_100ns > 0),
            "current process PID {my_pid} should have non-zero creation_time_100ns via PROCESS_QUERY_LIMITED_INFORMATION"
        );
        let _endpoints = dir.snapshot_endpoints().expect("WASAPI endpoint inventory");
        let _sessions = dir
            .snapshot_active_sessions()
            .expect("WASAPI multi-endpoint session inventory");
    }

    #[test]
    fn host_topology_watcher_starts_and_stops_cleanly() {
        let watcher = WasapiTopologyWatcher::start().expect("start topology watcher");
        let mut events = Vec::new();
        watcher.drain_events(&mut events);
        drop(watcher);
    }

    #[test]
    fn host_process_loopback_activates_silent_self_process_without_heap_corruption() {
        // Exercises the real `ManuallyDrop<PROPVARIANT>` + `ActivateAudioInterfaceAsync` +
        // `IAgileObject` + explicit 48 kHz f32 `EVENTCALLBACK` path on the silent test process.
        // Zero audio is rendered, zero microphones are opened, and zero system routing changes.
        let mut backend = WasapiProcessLoopbackBackend;
        let my_pid = WasapiSessionDirectory::current_pid();
        let mut stream = backend
            .open_process_tree(my_pid, LoopbackMode::IncludeProcessTree)
            .expect("process loopback activation on silent self PID should succeed");
        thread::sleep(Duration::from_millis(35));
        let mut packets = Vec::new();
        stream
            .drain_packets(&mut packets)
            .expect("drain_packets should succeed on active stream");
        for pkt in &packets {
            if !pkt.is_timestamp_error {
                assert!(pkt.pts_qpc_hns > 0, "valid QPC timestamp must be positive");
            }
            for &[l, r] in &pkt.frames {
                assert!(
                    l.abs() < 1e-6 && r.abs() < 1e-6,
                    "silent self PID must emit silence"
                );
            }
        }
        stream.stop();
    }

    #[test]
    fn loopback_try_send_drop_marks_next_packet_discontinuity_and_tracks_drops() {
        let (tx, rx) = mpsc::sync_channel::<StreamMessage>(2);
        let dropped = std::sync::atomic::AtomicU64::new(0);
        let mut pending_disc = false;

        let make_pkt = |pts: i64| LoopbackPacket {
            pts_qpc_hns: pts,
            frames: vec![[0.1_f32, 0.1_f32]; 48],
            silent_frame_count: 48,
            is_silent: false,
            is_discontinuity: false,
            is_timestamp_error: false,
        };

        // Fill capacity (2), then saturate with 2 overflow packets (must drop non-blockingly).
        enqueue_loopback_packet(&tx, make_pkt(100), &mut pending_disc, &dropped);
        enqueue_loopback_packet(&tx, make_pkt(200), &mut pending_disc, &dropped);
        enqueue_loopback_packet(&tx, make_pkt(300), &mut pending_disc, &dropped);
        enqueue_loopback_packet(&tx, make_pkt(400), &mut pending_disc, &dropped);
        assert_eq!(dropped.load(Ordering::Relaxed), 2);
        assert!(pending_disc);

        // Drain 1 slot and enqueue next packet: it MUST carry `is_discontinuity = true`!
        let _ = rx.try_recv().unwrap();
        enqueue_loopback_packet(&tx, make_pkt(500), &mut pending_disc, &dropped);
        assert!(!pending_disc);
        let _ = rx.try_recv().unwrap(); // pts 200
        match rx.try_recv().unwrap() {
            StreamMessage::Packet(pkt) => {
                assert_eq!(pkt.pts_qpc_hns, 500);
                assert!(
                    pkt.is_discontinuity,
                    "first packet after bounded try_send drop must carry discontinuity flag"
                );
            }
            StreamMessage::Invalidated => panic!("unexpected invalidated"),
        }
    }

    #[test]
    fn loopback_invalidation_flag_survives_full_packet_channel() {
        let (tx, rx) = mpsc::sync_channel::<StreamMessage>(1);
        let dropped = std::sync::atomic::AtomicU64::new(0);
        let mut pending_disc = false;
        enqueue_loopback_packet(
            &tx,
            LoopbackPacket {
                pts_qpc_hns: 100,
                frames: Vec::new(),
                silent_frame_count: 48,
                is_silent: true,
                is_discontinuity: false,
                is_timestamp_error: false,
            },
            &mut pending_disc,
            &dropped,
        );
        // Channel is now 100% full, so `try_send(Invalidated)` fails, but atomic flag persists.
        let invalidated_flag = Arc::new(AtomicBool::new(true));
        assert!(tx.try_send(StreamMessage::Invalidated).is_err());

        let mut stream = WasapiProcessLoopbackStream {
            target_pid: 42,
            mode: LoopbackMode::IncludeProcessTree,
            rx,
            stop_flag: Arc::new(AtomicBool::new(false)),
            invalidated_flag,
            dropped_packets: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            stop_event: Arc::new(SignalEvent::new(true).unwrap()),
            join: None,
        };
        let mut out = Vec::new();
        let res = stream.drain_packets(&mut out);
        assert_eq!(out.len(), 1);
        assert!(matches!(res, Err(AudioError::DeviceInvalidated)));
        assert_eq!(stream.dropped_packets(), 0);
    }

    #[test]
    fn coordinator_accumulates_dropped_packets_monotonically_across_invalidation() {
        struct DropReportingStream {
            pid: u32,
            drops: u64,
            invalidate_once: bool,
        }
        impl LoopbackStream for DropReportingStream {
            fn target_pid(&self) -> u32 {
                self.pid
            }
            fn mode(&self) -> LoopbackMode {
                LoopbackMode::IncludeProcessTree
            }
            fn drain_packets(&mut self, _out: &mut Vec<LoopbackPacket>) -> Result<(), AudioError> {
                if self.invalidate_once {
                    self.invalidate_once = false;
                    Err(AudioError::DeviceInvalidated)
                } else {
                    Ok(())
                }
            }
            fn dropped_packets(&self) -> u64 {
                self.drops
            }
            fn stop(&mut self) {}
        }

        struct DropBackend {
            opens: usize,
        }
        impl ProcessAudioBackend for DropBackend {
            fn open_process_tree(
                &mut self,
                target_pid: u32,
                _mode: LoopbackMode,
            ) -> Result<Box<dyn LoopbackStream>, AudioError> {
                self.opens += 1;
                match self.opens {
                    1 => Ok(Box::new(DropReportingStream {
                        pid: target_pid,
                        drops: 7,
                        invalidate_once: true,
                    })),
                    2 => Ok(Box::new(DropReportingStream {
                        pid: target_pid,
                        drops: 4,
                        invalidate_once: true,
                    })),
                    _ => Err(AudioError::DeviceInvalidated),
                }
            }
        }

        let world = MockWorld::new();
        let proc = mk_proc(500, Some(1), "discord.exe", 1);
        world.processes.lock().unwrap().push(proc.clone());
        world.sessions.lock().unwrap().push(mk_sess(proc));
        let mut enabled = BTreeSet::new();
        enabled.insert(AudioTrackCategory::VoiceChat);
        let mut coord = ProcessIsolationCoordinator::new(
            DropBackend { opens: 0 },
            MockDirectory(world),
            CategoryPolicy::default(),
            enabled,
            DesktopAllMode::Disabled,
            0,
        );
        coord.reconcile(0).unwrap();

        let mut frames = Vec::new();
        // First poll sees 7 drops + invalidation #1 -> reopens stream cleanly.
        coord.poll_and_emit(10 * STEM_FRAME_HNS, &mut frames);
        assert_eq!(coord.manifest().telemetry.invalidation_count, 1);
        assert_eq!(coord.manifest().telemetry.device_swaps_recovered, 1);
        assert_eq!(coord.manifest().telemetry.dropped_packets, 7);

        // Second poll sees 4 more drops + invalidation #2 where reopen fails -> invalidation_count
        // still increments monotonically to 2 while device_swaps_recovered stays 1.
        coord.poll_and_emit(20 * STEM_FRAME_HNS, &mut frames);
        assert_eq!(coord.manifest().telemetry.invalidation_count, 2);
        assert_eq!(coord.manifest().telemetry.device_swaps_recovered, 1);
        assert_eq!(coord.manifest().telemetry.dropped_packets, 11);
    }

    #[test]
    fn reconcile_passes_single_process_snapshot_to_session_directory() {
        struct CountingDirectory {
            world: MockWorld,
            proc_calls: Arc<std::sync::atomic::AtomicUsize>,
            with_proc_calls: Arc<std::sync::atomic::AtomicUsize>,
            plain_session_calls: Arc<std::sync::atomic::AtomicUsize>,
        }

        impl SessionDirectory for CountingDirectory {
            fn snapshot_os(&self) -> OsEvidence {
                MockDirectory(self.world.clone()).snapshot_os()
            }

            fn snapshot_endpoints(&self) -> Result<Vec<EndpointMetadata>, AudioError> {
                MockDirectory(self.world.clone()).snapshot_endpoints()
            }

            fn snapshot_processes(&self) -> Result<Vec<ProcessIdentity>, AudioError> {
                self.proc_calls.fetch_add(1, Ordering::Relaxed);
                MockDirectory(self.world.clone()).snapshot_processes()
            }

            fn snapshot_active_sessions(&self) -> Result<Vec<AudioSessionRecord>, AudioError> {
                self.plain_session_calls.fetch_add(1, Ordering::Relaxed);
                MockDirectory(self.world.clone()).snapshot_active_sessions()
            }

            fn snapshot_active_sessions_with_processes(
                &self,
                processes: &[ProcessIdentity],
            ) -> Result<Vec<AudioSessionRecord>, AudioError> {
                self.with_proc_calls.fetch_add(1, Ordering::Relaxed);
                assert!(!processes.is_empty());
                MockDirectory(self.world.clone()).snapshot_active_sessions()
            }
        }

        let world = MockWorld::new();
        let game = mk_proc(42, None, "cs2.exe", 100);
        *world.processes.lock().unwrap() = vec![game.clone()];
        *world.sessions.lock().unwrap() = vec![mk_sess(game)];

        let proc_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let with_proc_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let plain_session_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut enabled = BTreeSet::new();
        enabled.insert(AudioTrackCategory::Game);

        let mut coord = ProcessIsolationCoordinator::new(
            MockBackend(world.clone()),
            CountingDirectory {
                world,
                proc_calls: Arc::clone(&proc_calls),
                with_proc_calls: Arc::clone(&with_proc_calls),
                plain_session_calls: Arc::clone(&plain_session_calls),
            },
            CategoryPolicy::default(),
            enabled,
            DesktopAllMode::Disabled,
            0,
        );

        coord.reconcile(0).expect("reconcile 1");
        coord.reconcile(10_000_000).expect("reconcile 2");
        assert_eq!(proc_calls.load(Ordering::Relaxed), 2);
        assert_eq!(with_proc_calls.load(Ordering::Relaxed), 2);
        assert_eq!(plain_session_calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn process_metadata_cache_handles_hits_pid_reuse_eviction_and_access_denied_transitions() {
        let mut cache = ProcessMetadataCache::default();
        let mut path_queries = 0usize;

        // Snapshot 1: populate PID 100 (normal) and PID 200 (normal).
        let gen1 = cache.begin_snapshot();
        let (t1, p1) = cache.resolve_with(
            100,
            Some(gen1),
            |_| Some(((), 1_000_u64)),
            |_| {
                path_queries += 1;
                Some("C:\\Games\\game_v1.exe".into())
            },
        );
        assert_eq!((t1, p1.as_deref()), (1_000, Some("C:\\Games\\game_v1.exe")));
        cache.record_topology(100, 1_000, "game_v1.exe".into(), None, false, gen1);

        let _ = cache.resolve_with(
            200,
            Some(gen1),
            |_| Some(((), 2_000_u64)),
            |_| {
                path_queries += 1;
                Some("C:\\Apps\\discord.exe".into())
            },
        );
        cache.record_topology(200, 2_000, "discord.exe".into(), None, false, gen1);
        assert_eq!(path_queries, 2);

        // Snapshot 2: PID 100 unchanged (cache hit, 0 path queries), PID 200 exited (pruned).
        let gen2 = cache.begin_snapshot();
        let (t1_hit, p1_hit) = cache.resolve_with(
            100,
            Some(gen2),
            |_| Some(((), 1_000_u64)),
            |_| {
                path_queries += 1;
                Some("SHOULD_NOT_BE_QUERIED".into())
            },
        );
        assert_eq!(
            (t1_hit, p1_hit.as_deref()),
            (1_000, Some("C:\\Games\\game_v1.exe"))
        );
        assert_eq!(path_queries, 2);
        cache.prune_unseen(gen2);
        assert!(cache.entries.contains_key(&100));
        assert!(!cache.entries.contains_key(&200));

        // Fast chain validation succeeds while PID 100 has matching creation_time_100ns.
        let hit_map = cache
            .try_resolve_cached_chains(&[100], |_| ProcessProbeResult::Alive(1_000))
            .expect("cached chain hit");
        assert_eq!(hit_map[&100].exe_name, "game_v1.exe");

        // PID reuse (same PID 100, different creation_time_100ns) must invalidate cached chain and
        // re-query path on next resolve.
        assert!(
            cache
                .try_resolve_cached_chains(&[100], |_| ProcessProbeResult::Alive(9_999))
                .is_none()
        );
        assert!(!cache.entries.contains_key(&100));

        let gen3 = cache.begin_snapshot();
        let (t1_reused, p1_reused) = cache.resolve_with(
            100,
            Some(gen3),
            |_| Some(((), 9_999_u64)),
            |_| {
                path_queries += 1;
                Some("C:\\Games\\game_v2.exe".into())
            },
        );
        assert_eq!(
            (t1_reused, p1_reused.as_deref()),
            (9_999, Some("C:\\Games\\game_v2.exe"))
        );
        assert_eq!(path_queries, 3);

        // Access-denied / PPL transition on PID 100 must clear the old path immediately and return
        // `(0, None)` without leaking `game_v2.exe`.
        let gen4 = cache.begin_snapshot();
        let (t_denied, p_denied) = cache.resolve_with(
            100,
            Some(gen4),
            |_| Option::<((), u64)>::None,
            |_| {
                path_queries += 1;
                Some("UNREACHABLE".into())
            },
        );
        assert_eq!((t_denied, p_denied), (0, None));
        assert!(!cache.entries.contains_key(&100));

        // Recording PPL ToolHelp topology allows bounded fast-chain hits while access remains
        // denied, then invalidates immediately on exit or TTL expiration.
        cache.record_topology(
            100,
            0,
            "VALORANT-Win64-Shipping.exe".into(),
            None,
            false,
            gen4,
        );
        let ppl_hit = cache
            .try_resolve_cached_chains(&[100], |_| ProcessProbeResult::AccessDenied)
            .expect("PPL chain should hit while still access-denied");
        assert_eq!(ppl_hit[&100].exe_name, "VALORANT-Win64-Shipping.exe");
        assert_eq!(ppl_hit[&100].exe_path, None);
        assert!(
            cache
                .try_resolve_cached_chains(&[100], |_| ProcessProbeResult::Exited)
                .is_none()
        );
        assert!(!cache.entries.contains_key(&100));

        // Cache strictly honors `MAX_PROCESS_METADATA_CACHE_ENTRIES` capacity cap.
        let gen5 = cache.begin_snapshot();
        for pid in 1..=(MAX_PROCESS_METADATA_CACHE_ENTRIES as u32 + 16) {
            let _ = cache.resolve_with(
                pid,
                Some(gen5),
                |p| Some(((), u64::from(p) + 10)),
                |_| Some("C:\\Test\\proc.exe".into()),
            );
        }
        assert!(cache.entries.len() <= MAX_PROCESS_METADATA_CACHE_ENTRIES);
    }

    #[test]
    fn endpoint_metadata_cache_enforces_ttl_and_invalidates_on_topology_default_and_query_failures()
    {
        let fmt_48k = MixFormatInfo {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 32,
            block_align: 8,
            is_float: true,
        };
        let fmt_96k = MixFormatInfo {
            sample_rate: 96_000,
            channels: 2,
            bits_per_sample: 32,
            block_align: 8,
            is_float: true,
        };
        let fmt_empty = MixFormatInfo {
            sample_rate: 0,
            channels: 0,
            bits_per_sample: 0,
            block_align: 0,
            is_float: false,
        };

        let mut cache = EndpointMetadataCache::default();
        let mut queries = 0usize;
        let ids_a: BTreeSet<String> = ["ep-1".to_string()].into_iter().collect();

        // 1. Cold pass queries COM once; next `ENDPOINT_METADATA_REFRESH_TICKS - 1` passes hit.
        let pass1 = cache.begin_pass("ep-1", "ep-1", &ids_a, false);
        let first = cache.resolve_with("ep-1", pass1, || {
            queries += 1;
            ("Headset v1".to_string(), fmt_48k, true)
        });
        assert_eq!(first.name, "Headset v1");
        assert_eq!(first.fmt, fmt_48k);
        assert_eq!(queries, 1);

        for _ in 1..ENDPOINT_METADATA_REFRESH_TICKS {
            let pass = cache.begin_pass("ep-1", "ep-1", &ids_a, false);
            let hit = cache.resolve_with("ep-1", pass, || {
                queries += 1;
                ("SHOULD_NOT_QUERY".to_string(), fmt_96k, true)
            });
            assert_eq!(hit.name, "Headset v1");
            assert_eq!(hit.fmt, fmt_48k);
        }
        assert_eq!(queries, 1);

        // 2. TTL expiry on the 30th steady-state pass refreshes device rename + sample-rate change.
        let ttl_pass = cache.begin_pass("ep-1", "ep-1", &ids_a, false);
        let refreshed = cache.resolve_with("ep-1", ttl_pass, || {
            queries += 1;
            ("Headset Renamed".to_string(), fmt_96k, true)
        });
        assert_eq!(refreshed.name, "Headset Renamed");
        assert_eq!(refreshed.fmt, fmt_96k);
        assert_eq!(queries, 2);

        // 3. Hot-plug (endpoint IDs/count change) invalidates immediately before TTL expires.
        let ids_ab: BTreeSet<String> = ["ep-1".to_string(), "ep-2".to_string()]
            .into_iter()
            .collect();
        let plug_pass = cache.begin_pass("ep-1", "ep-1", &ids_ab, false);
        let ep1_after_plug = cache.resolve_with("ep-1", plug_pass, || {
            queries += 1;
            ("Headset After Plug".to_string(), fmt_48k, true)
        });
        let ep2_after_plug = cache.resolve_with("ep-2", plug_pass, || {
            queries += 1;
            ("USB DAC".to_string(), fmt_96k, true)
        });
        assert_eq!(ep1_after_plug.name, "Headset After Plug");
        assert_eq!(ep2_after_plug.name, "USB DAC");
        assert_eq!(queries, 4);

        // 4. Default render device switch (console or comms) invalidates immediately.
        let switch_pass = cache.begin_pass("ep-2", "ep-1", &ids_ab, false);
        let ep1_after_switch = cache.resolve_with("ep-1", switch_pass, || {
            queries += 1;
            ("Headset Switched".to_string(), fmt_48k, true)
        });
        assert_eq!(ep1_after_switch.name, "Headset Switched");
        assert_eq!(queries, 5);

        let comms_switch_pass = cache.begin_pass("ep-2", "ep-2", &ids_ab, false);
        let _ = cache.resolve_with("ep-1", comms_switch_pass, || {
            queries += 1;
            ("Headset Comms Switched".to_string(), fmt_48k, true)
        });
        assert_eq!(queries, 6);

        // 5. Force-invalidate on enumeration failure clears cache immediately; failed metadata
        // query (`query_ok = false` or `sample_rate = 0`) is never cached and purges stale entry.
        let err_pass = cache.begin_pass("ep-2", "ep-2", &ids_ab, true);
        let failed = cache.resolve_with("ep-1", err_pass, || {
            queries += 1;
            ("".to_string(), fmt_empty, false)
        });
        assert_eq!(failed.fmt.sample_rate, 0);
        assert!(!cache.entries.contains_key("ep-1"));
        assert_eq!(queries, 7);

        // Next pass immediately re-queries the failed endpoint instead of serving stale metadata.
        let recover_pass = cache.begin_pass("ep-2", "ep-2", &ids_ab, false);
        let recovered = cache.resolve_with("ep-1", recover_pass, || {
            queries += 1;
            ("Headset Recovered".to_string(), fmt_48k, true)
        });
        assert_eq!(recovered.name, "Headset Recovered");
        assert_eq!(queries, 8);

        // Explicit per-endpoint invalidation (e.g. session-manager activation failure) forces a
        // fresh query on the next pass while leaving healthy sibling entries cached.
        let _ = cache.resolve_with("ep-2", recover_pass, || {
            queries += 1;
            ("USB DAC Stable".to_string(), fmt_96k, true)
        });
        assert_eq!(queries, 9);
        cache.invalidate_endpoint("ep-1");
        let after_ep_inv = cache.begin_pass("ep-2", "ep-2", &ids_ab, false);
        let _ = cache.resolve_with("ep-1", after_ep_inv, || {
            queries += 1;
            ("Headset Requeried".to_string(), fmt_48k, true)
        });
        let ep2_hit = cache.resolve_with("ep-2", after_ep_inv, || {
            queries += 1;
            ("SHOULD_NOT_QUERY".to_string(), fmt_48k, true)
        });
        assert_eq!(ep2_hit.name, "USB DAC Stable");
        assert_eq!(queries, 10);

        // Explicit full invalidation (e.g. topology watcher event) forces refresh on all endpoints.
        cache.invalidate_all();
        let after_full_inv = cache.begin_pass("ep-2", "ep-2", &ids_ab, false);
        let _ = cache.resolve_with("ep-2", after_full_inv, || {
            queries += 1;
            ("USB DAC Refreshed".to_string(), fmt_96k, true)
        });
        assert_eq!(queries, 11);
    }

    #[test]
    fn coordinator_active_intervals_bound_multi_hour_bursts_and_coalesce() {
        let world = MockWorld::new();
        let origin = 1_000_000_000_i64;
        let game = mk_proc(1001, Some(4), "valorant-win64-shipping.exe", 10);
        *world.processes.lock().unwrap() = vec![game.clone()];
        *world.sessions.lock().unwrap() = vec![mk_sess(game)];

        let mut enabled = BTreeSet::new();
        enabled.insert(AudioTrackCategory::Game);
        let mut coord = ProcessIsolationCoordinator::new(
            MockBackend(world.clone()),
            MockDirectory(world.clone()),
            CategoryPolicy::default(),
            enabled,
            DesktopAllMode::Disabled,
            origin,
        );
        coord.reconcile(origin).unwrap();

        let loud = vec![[0.25_f32, -0.25_f32]; STEM_FRAME_SAMPLES];
        let mut out = Vec::with_capacity(64);

        // 1. Two adjacent 10 ms ticks must coalesce into a single 20 ms interval.
        world.push_packet(
            1001,
            LoopbackPacket {
                pts_qpc_hns: origin,
                frames: loud.clone(),
                silent_frame_count: STEM_FRAME_SAMPLES,
                is_silent: false,
                is_discontinuity: false,
                is_timestamp_error: false,
            },
        );
        world.push_packet(
            1001,
            LoopbackPacket {
                pts_qpc_hns: origin + STEM_FRAME_HNS,
                frames: loud.clone(),
                silent_frame_count: STEM_FRAME_SAMPLES,
                is_silent: false,
                is_discontinuity: false,
                is_timestamp_error: false,
            },
        );
        coord.poll_and_emit(origin + 2 * STEM_FRAME_HNS, &mut out);
        let intervals = &coord.manifest().categories[&AudioTrackCategory::Game].active_intervals;
        assert_eq!(intervals.len(), 1);
        assert_eq!(intervals[0].start_qpc_hns, origin);
        assert_eq!(intervals[0].end_qpc_hns, origin + 2 * STEM_FRAME_HNS);

        // 2. Push 5,000 disjoint bursts (spaced 30 ms apart so they cannot coalesce):
        // must stay strictly <= MAX_ACTIVE_INTERVALS_PER_CATEGORY and keep the newest burst.
        let bursts = 5_000_i64;
        let mut last_burst_start = origin;
        for b in 1..=bursts {
            let pts = origin + (b * 3 + 2) * STEM_FRAME_HNS;
            last_burst_start = pts;
            world.push_packet(
                1001,
                LoopbackPacket {
                    pts_qpc_hns: pts,
                    frames: loud.clone(),
                    silent_frame_count: STEM_FRAME_SAMPLES,
                    is_silent: false,
                    is_discontinuity: false,
                    is_timestamp_error: false,
                },
            );
            out.clear();
            coord.poll_and_emit(pts + STEM_FRAME_HNS, &mut out);
        }
        let intervals = &coord.manifest().categories[&AudioTrackCategory::Game].active_intervals;
        assert!(
            intervals.len() <= MAX_ACTIVE_INTERVALS_PER_CATEGORY,
            "active_intervals grew past hard cap: {}",
            intervals.len()
        );
        assert!(intervals.len() >= MAX_ACTIVE_INTERVALS_PER_CATEGORY - ACTIVE_INTERVAL_PRUNE_BATCH);
        assert_eq!(intervals.last().unwrap().start_qpc_hns, last_burst_start);

        // 3. Reconciling > 21 minutes later expires stale intervals outside retention window.
        let far_future = last_burst_start + ACTIVE_INTERVAL_RETENTION_HNS + 10 * HNS_PER_SECOND;
        coord.reconcile(far_future).unwrap();
        assert!(
            coord.manifest().categories[&AudioTrackCategory::Game]
                .active_intervals
                .is_empty(),
            "stale intervals older than rolling retention horizon should expire on reconcile"
        );
    }

    #[test]
    fn coordinator_multi_root_mixed_silent_and_active_summing_preserves_accuracy_and_cow() {
        let world = MockWorld::new();
        let origin = 2_000_000_000_i64;
        let r1 = mk_proc(3001, Some(4), "chrome.exe", 10);
        let r2 = mk_proc(3002, Some(4), "firefox.exe", 11);
        *world.processes.lock().unwrap() = vec![r1.clone(), r2.clone()];
        *world.sessions.lock().unwrap() = vec![mk_sess(r1), mk_sess(r2)];

        let mut enabled = BTreeSet::new();
        enabled.insert(AudioTrackCategory::Browsers);
        let mut coord = ProcessIsolationCoordinator::new(
            MockBackend(world.clone()),
            MockDirectory(world.clone()),
            CategoryPolicy::default(),
            enabled,
            DesktopAllMode::Disabled,
            origin,
        );
        coord.reconcile(origin).unwrap();

        let silent_pkt = |pts: i64| LoopbackPacket {
            pts_qpc_hns: pts,
            frames: Vec::new(),
            silent_frame_count: STEM_FRAME_SAMPLES,
            is_silent: true,
            is_discontinuity: false,
            is_timestamp_error: false,
        };
        let tone_pkt = |pts: i64, sample: [f32; 2]| LoopbackPacket {
            pts_qpc_hns: pts,
            frames: vec![sample; STEM_FRAME_SAMPLES],
            silent_frame_count: STEM_FRAME_SAMPLES,
            is_silent: false,
            is_discontinuity: false,
            is_timestamp_error: false,
        };

        // Tick 0: root 1 silent, root 2 active [0.3, -0.4]
        world.push_packet(3001, silent_pkt(origin));
        world.push_packet(3002, tone_pkt(origin, [0.3, -0.4]));
        // Tick 1: root 1 active [0.25, -0.5], root 2 silent
        world.push_packet(3001, tone_pkt(origin + STEM_FRAME_HNS, [0.25, -0.5]));
        world.push_packet(3002, silent_pkt(origin + STEM_FRAME_HNS));
        // Tick 2: both active [0.6, -0.7] + [0.6, 0.2] -> clamped [1.0, -0.5]
        world.push_packet(3001, tone_pkt(origin + 2 * STEM_FRAME_HNS, [0.6, -0.7]));
        world.push_packet(3002, tone_pkt(origin + 2 * STEM_FRAME_HNS, [0.6, 0.2]));
        // Tick 3: both silent -> Cow::Borrowed static silence + SILENT flag
        world.push_packet(3001, silent_pkt(origin + 3 * STEM_FRAME_HNS));
        world.push_packet(3002, silent_pkt(origin + 3 * STEM_FRAME_HNS));

        let mut out = Vec::new();
        coord.poll_and_emit(origin + 4 * STEM_FRAME_HNS, &mut out);
        assert_eq!(out.len(), 4);

        assert!(!out[0].flags.contains(StemFrameFlags::SILENT));
        assert_eq!(out[0].pcm_48k_stereo_f32[0], [0.3, -0.4]);

        assert!(!out[1].flags.contains(StemFrameFlags::SILENT));
        assert_eq!(out[1].pcm_48k_stereo_f32[0], [0.25, -0.5]);

        assert!(!out[2].flags.contains(StemFrameFlags::SILENT));
        assert!((out[2].pcm_48k_stereo_f32[0][0] - 1.0).abs() < 1e-6);
        assert!((out[2].pcm_48k_stereo_f32[0][1] + 0.5).abs() < 1e-6);

        assert!(out[3].flags.contains(StemFrameFlags::SILENT));
        assert!(matches!(
            out[3].pcm_48k_stereo_f32,
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(out[3].pcm_48k_stereo_f32[0], [0.0, 0.0]);
    }
}
