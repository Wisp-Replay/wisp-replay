//! Zero-dependency loopback IPC connecting the ultra-lightweight resident background recorder
//! daemon (zero OpenGL / zero `eframe`) to the on-demand Settings & Clips desktop app window.
//!
//! Uses length-prefixed UTF-8 frames over `127.0.0.1:<ephemeral_port>` authenticated by a
//! per-session random 128-bit token persisted in `%APPDATA%\Wisp\daemon.ipc`.
//!
//! Internal daemon ↔ UI traffic uses a persistent `TCP_NODELAY` connection with coalesced
//! length+payload JSON frames and revision-gated snapshot deltas. The daemon auto-detects wire
//! format per request (leading `{` => JSON, otherwise TOML) and replies in the matching format so
//! `wisp-maintenance` and legacy TOML clients remain 100% backward compatible.
//!
//! Closing the Settings & Clips window terminates the UI child process completely, immediately
//! returning 100% of D3D11/UI/thumbnail RAM back to Windows.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use replay_core::{
    AppConfig, EngineCommand, EngineHandle, EngineStatus, MaintenanceShutdownResponse,
    NotificationPosition, ToastMessage, UpdateTrack, UpdaterStatusSnapshot,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use wisp_ipc::{InstallFlavor, PROTOCOL_VERSION};

use crate::companion_ipc::{CompanionEventBus, CompanionServerGuard};

const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONCURRENT_IPC_CONNECTIONS: usize = 16;
const IPC_CONNECT_TIMEOUT: Duration = Duration::from_millis(400);
const IPC_READ_SLICE: Duration = Duration::from_millis(200);
const IPC_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
const IPC_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
// Keep a small margin below the server's 2-second idle timeout without recycling on the
// unfocused UI poll interval (1.5 seconds).
const IPC_CLIENT_RECYCLE_IDLE: Duration = Duration::from_millis(1800);
const IPC_FIRE_AND_FORGET_CAP: usize = 64;

/// On-disk rendezvous file written by the background daemon so the on-demand Settings & Clips
/// window, native maintenance helper, and external companion extensions can connect securely.
pub use wisp_ipc::DaemonEndpointFile as IpcEndpointFile;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WireFormat {
    Json,
    Toml,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct IpcEnvelopeReq {
    token: String,
    request: IpcRequest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum IpcRequest {
    GetSnapshot,
    GetSnapshotDelta {
        #[serde(default)]
        config_rev: u64,
        #[serde(default)]
        updater_rev: u64,
        #[serde(default)]
        telemetry_rev: u64,
    },
    Command {
        cmd: EngineCommand,
    },
    ShowToast {
        toast: ToastMessage,
    },
    SyncToastSettings {
        enabled: bool,
        position: NotificationPosition,
        custom_x: Option<i32>,
        custom_y: Option<i32>,
        exclude_from_capture: bool,
    },
    ShowMinimalHud,
    SetCaptureExcluded {
        excluded: bool,
    },
    LaunchCompanion {
        extension_id: String,
        action: String,
        #[serde(default)]
        clip_path: Option<PathBuf>,
        #[serde(default)]
        time_ms: Option<u64>,
    },
    CheckForUpdates {
        #[serde(default)]
        track: Option<UpdateTrack>,
    },
    StartUpdateDownload,
    CancelUpdateDownload,
    RecordTelemetryAction {
        kind: String,
    },
    Ping,
    PrepareMaintenanceShutdown {
        request_id: u64,
        target_dir: PathBuf,
        reason: String,
    },
    CommitMaintenanceShutdown {
        request_id: u64,
    },
    CancelMaintenanceShutdown {
        request_id: u64,
    },
    QueryMaintenanceStatus {
        request_id: u64,
    },
}

impl IpcRequest {
    /// Returns `true` ONLY for strictly read-only, side-effect-free requests that may safely be
    /// retried automatically on a fresh socket if a cached persistent connection hits EOF/reset
    /// after bytes were written. Mutating requests MUST NEVER be retried post-write.
    #[must_use]
    pub const fn is_idempotent_read(&self) -> bool {
        matches!(
            self,
            Self::GetSnapshot
                | Self::GetSnapshotDelta { .. }
                | Self::Ping
                | Self::QueryMaintenanceStatus { .. }
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "res", rename_all = "kebab-case")]
pub enum IpcResponse {
    Ok,
    Pong {
        pid: u32,
    },
    Snapshot {
        status: Box<EngineStatus>,
        config: Box<AppConfig>,
        #[serde(default)]
        updater: Box<UpdaterStatusSnapshot>,
        #[serde(default)]
        telemetry: Box<replay_core::TelemetryStatusSnapshot>,
        quit_requested: bool,
        switch_tab: Option<String>,
    },
    SnapshotDelta {
        status: Box<EngineStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<Box<AppConfig>>,
        #[serde(default)]
        config_rev: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updater: Option<Box<UpdaterStatusSnapshot>>,
        #[serde(default)]
        updater_rev: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        telemetry: Option<Box<replay_core::TelemetryStatusSnapshot>>,
        #[serde(default)]
        telemetry_rev: u64,
        quit_requested: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        switch_tab: Option<String>,
    },
    MaintenanceShutdown {
        response: MaintenanceShutdownResponse,
        #[serde(default)]
        lease_id: u64,
        daemon_pid: u32,
        #[serde(default)]
        child_pids: Vec<u32>,
    },
    MaintenanceStatus {
        state: String,
    },
    Error {
        message: String,
    },
}

#[must_use]
pub fn default_ipc_endpoint_path() -> PathBuf {
    if let Some(mut dir) = dirs::config_dir() {
        dir.push("Wisp");
        dir.push("daemon.ipc");
        return dir;
    }
    PathBuf::from("daemon.ipc")
}

fn generate_session_token() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    // SAFETY: Standard Windows CSPRNG filling a 128-bit session token buffer (`M18`: fail hard).
    let status = unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.is_err() {
        return Err(format!(
            "OS cryptographic RNG (BCryptGenRandom) failed: {status:?}"
        ));
    }
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

fn detect_wire_format(payload: &[u8]) -> WireFormat {
    match payload.iter().find(|b| !b.is_ascii_whitespace()) {
        Some(b'{') => WireFormat::Json,
        _ => WireFormat::Toml,
    }
}

fn encode_frame<T: Serialize>(msg: &T, format: WireFormat) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(512);
    buf.extend_from_slice(&[0_u8; 4]);
    match format {
        WireFormat::Json => {
            serde_json::to_writer(&mut buf, msg).map_err(|e| format!("ipc encode: {e}"))?;
        }
        WireFormat::Toml => {
            let payload = toml::to_string(msg).map_err(|e| format!("ipc encode: {e}"))?;
            buf.extend_from_slice(payload.as_bytes());
        }
    }
    let payload_len = buf.len() - 4;
    if payload_len == 0 || payload_len > MAX_FRAME_BYTES {
        return Err("ipc frame too large".into());
    }
    buf[..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    Ok(buf)
}

fn write_frame_with_format<T: Serialize>(
    stream: &mut TcpStream,
    msg: &T,
    format: WireFormat,
) -> Result<(), String> {
    let frame = encode_frame(msg, format)?;
    stream
        .write_all(&frame)
        .map_err(|e| format!("ipc write: {e}"))
}

fn decode_frame_auto<T: for<'de> Deserialize<'de>>(buf: &[u8]) -> Result<(T, WireFormat), String> {
    let format = detect_wire_format(buf);
    let val = match format {
        WireFormat::Json => {
            serde_json::from_slice(buf).map_err(|e| format!("ipc json decode: {e}"))?
        }
        WireFormat::Toml => {
            let text = std::str::from_utf8(buf).map_err(|e| format!("ipc utf8: {e}"))?;
            toml::from_str(text).map_err(|e| format!("ipc decode: {e}"))?
        }
    };
    Ok((val, format))
}

fn read_frame_client<T: for<'de> Deserialize<'de>>(stream: &mut TcpStream) -> Result<T, String> {
    let mut len_hdr = [0_u8; 4];
    stream
        .read_exact(&mut len_hdr)
        .map_err(|e| format!("ipc read len: {e}"))?;
    let len = u32::from_le_bytes(len_hdr) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(format!("invalid ipc frame length {len}"));
    }
    let mut buf = vec![0_u8; len];
    stream
        .read_exact(&mut buf)
        .map_err(|e| format!("ipc read body: {e}"))?;
    decode_frame_auto(&buf).map(|(val, _)| val)
}

enum ServerReadOutcome<T> {
    Frame(T, WireFormat),
    Closed,
    Error(String),
}

fn read_exact_sliced(
    stream: &mut TcpStream,
    buf: &mut [u8],
    stop: &AtomicBool,
    deadline: Instant,
    allow_clean_eof: bool,
) -> Result<bool, String> {
    let mut filled = 0;
    while filled < buf.len() {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("ipc read idle timeout".into());
        }
        let _ = stream.set_read_timeout(Some(rem.min(IPC_READ_SLICE)));
        match stream.read(&mut buf[filled..]) {
            Ok(0) => {
                if allow_clean_eof && filled == 0 {
                    return Ok(false);
                }
                return Err("ipc peer closed connection mid-frame".into());
            }
            Ok(n) => {
                filled += n;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                continue;
            }
            Err(e) => return Err(format!("ipc read: {e}")),
        }
    }
    Ok(true)
}

fn read_frame_server<T: for<'de> Deserialize<'de>>(
    stream: &mut TcpStream,
    stop: &AtomicBool,
    idle_timeout: Duration,
) -> ServerReadOutcome<T> {
    let deadline = Instant::now() + idle_timeout;
    let mut len_hdr = [0_u8; 4];
    match read_exact_sliced(stream, &mut len_hdr, stop, deadline, true) {
        Ok(false) => return ServerReadOutcome::Closed,
        Ok(true) => {}
        Err(e) => return ServerReadOutcome::Error(e),
    }
    let len = u32::from_le_bytes(len_hdr) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return ServerReadOutcome::Error(format!("invalid ipc frame length {len}"));
    }
    let mut buf = vec![0_u8; len];
    match read_exact_sliced(stream, &mut buf, stop, deadline, false) {
        Ok(false) => return ServerReadOutcome::Closed,
        Ok(true) => {}
        Err(e) => return ServerReadOutcome::Error(e),
    }
    match decode_frame_auto(&buf) {
        Ok((val, fmt)) => ServerReadOutcome::Frame(val, fmt),
        Err(e) => ServerReadOutcome::Error(e),
    }
}

fn configure_client_stream(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(IPC_IDLE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_WRITE_TIMEOUT));
}

/// Checks whether a cached persistent socket has already been closed by the peer BEFORE any
/// request bytes are written. Only used for non-idempotent requests so a dead idle socket can be
/// replaced cleanly without ever risking post-write retries.
fn is_cached_stream_closed_before_write(stream: &TcpStream) -> bool {
    let mut probe = [0_u8; 1];
    if stream.set_nonblocking(true).is_err() {
        return false;
    }
    let closed = match stream.peek(&mut probe) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) if e.kind() == ErrorKind::WouldBlock => false,
        Err(_) => true,
    };
    let _ = stream.set_nonblocking(false);
    closed
}

/// Tracks monotonically increasing revisions for slow-changing snapshot blobs (`AppConfig`,
/// `UpdaterStatusSnapshot`, `TelemetryStatusSnapshot`) so 100 ms `GetSnapshotDelta` polls omit
/// unchanged payloads.
#[derive(Default)]
struct SnapshotRevisionCache {
    config: Option<AppConfig>,
    config_rev: u64,
    updater: Option<UpdaterStatusSnapshot>,
    updater_rev: u64,
    telemetry: Option<replay_core::TelemetryStatusSnapshot>,
    telemetry_rev: u64,
}

struct SnapshotDeltaBlobs {
    config: Option<Box<AppConfig>>,
    config_rev: u64,
    updater: Option<Box<UpdaterStatusSnapshot>>,
    updater_rev: u64,
    telemetry: Option<Box<replay_core::TelemetryStatusSnapshot>>,
    telemetry_rev: u64,
}

impl SnapshotRevisionCache {
    fn resolve_delta(
        &mut self,
        cfg: AppConfig,
        upd: UpdaterStatusSnapshot,
        tel: replay_core::TelemetryStatusSnapshot,
        client_config_rev: u64,
        client_updater_rev: u64,
        client_telemetry_rev: u64,
    ) -> SnapshotDeltaBlobs {
        if self.config.as_ref() != Some(&cfg) {
            self.config_rev = self.config_rev.wrapping_add(1).max(1);
            self.config = Some(cfg.clone());
        }
        if self.updater.as_ref() != Some(&upd) {
            self.updater_rev = self.updater_rev.wrapping_add(1).max(1);
            self.updater = Some(upd.clone());
        }
        if self.telemetry.as_ref() != Some(&tel) {
            self.telemetry_rev = self.telemetry_rev.wrapping_add(1).max(1);
            self.telemetry = Some(tel.clone());
        }

        let config = if client_config_rev != 0 && client_config_rev == self.config_rev {
            None
        } else {
            Some(Box::new(cfg))
        };
        let updater = if client_updater_rev != 0 && client_updater_rev == self.updater_rev {
            None
        } else {
            Some(Box::new(upd))
        };
        let telemetry = if client_telemetry_rev != 0 && client_telemetry_rev == self.telemetry_rev {
            None
        } else {
            Some(Box::new(tel))
        };

        SnapshotDeltaBlobs {
            config,
            config_rev: self.config_rev,
            updater,
            updater_rev: self.updater_rev,
            telemetry,
            telemetry_rev: self.telemetry_rev,
        }
    }
}

struct WorkerSlotGuard {
    workers: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for WorkerSlotGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.workers;
        let mut active = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = active.saturating_sub(1);
        cvar.notify_all();
    }
}

/// Callback updating toast placement and capture exclusion from the Settings App Window.
pub type IpcSyncToastFn =
    Arc<dyn Fn(bool, NotificationPosition, Option<i32>, Option<i32>, bool) + Send + Sync>;

/// Callback launching or messaging a companion extension over `wisp-ipc`.
pub type IpcLaunchCompanionFn =
    Arc<dyn Fn(String, wisp_ipc::CompanionAction, Option<PathBuf>, Option<u64>) + Send + Sync>;

/// Callback negotiating Phase-1 maintenance shutdown (`caller_hint`, `target_dir`, `reason`) ->
/// `(verdict, daemon_lease_id, tracked_child_pids)` (`H23`, `M32`, Findings 4 & 9).
pub type IpcMaintenancePrepareFn =
    Arc<dyn Fn(u64, &Path, &str) -> (MaintenanceShutdownResponse, u64, Vec<u32>) + Send + Sync>;

/// Callback reversibly reserving Phase-2 commit BEFORE delivering IPC ack (`Finding 4`).
pub type IpcMaintenanceBeginCommitFn = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// Callback finalizing Phase-2 commit ONLY AFTER IPC ack write+flush succeeded (`Finding 4`).
pub type IpcMaintenanceFinalizeCommitFn = Arc<dyn Fn(u64) -> bool + Send + Sync>;

/// Callback atomically aborting an undelivered Phase-2 commit or Phase-1 prepare (`Finding 4`).
pub type IpcMaintenanceCancelFn = Arc<dyn Fn(u64) + Send + Sync>;

/// Callback querying authoritative lease status for lost-reply recovery (`Finding 4`).
pub type IpcMaintenanceStatusFn = Arc<dyn Fn(u64) -> &'static str + Send + Sync>;

/// Daemon-side callbacks handled by the loopback IPC server.
pub struct IpcServerCallbacks {
    pub on_show_toast: Arc<dyn Fn(ToastMessage) + Send + Sync>,
    pub on_sync_toast_settings: IpcSyncToastFn,
    pub on_show_minimal_hud: Arc<dyn Fn() + Send + Sync>,
    pub on_set_capture_excluded: Arc<dyn Fn(bool) + Send + Sync>,
    pub on_launch_companion: IpcLaunchCompanionFn,
    pub on_check_updates: Arc<dyn Fn(Option<UpdateTrack>) + Send + Sync>,
    pub on_start_update_download: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    pub on_cancel_update_download: Arc<dyn Fn() + Send + Sync>,
    pub on_telemetry_action: Arc<dyn Fn(&str) + Send + Sync>,
    pub on_prepare_maintenance_shutdown: IpcMaintenancePrepareFn,
    pub on_begin_commit_maintenance_shutdown: IpcMaintenanceBeginCommitFn,
    pub on_finalize_commit_maintenance_shutdown: IpcMaintenanceFinalizeCommitFn,
    pub on_cancel_maintenance_shutdown: IpcMaintenanceCancelFn,
    pub on_query_maintenance_status: IpcMaintenanceStatusFn,
    pub on_quit: Arc<dyn Fn() + Send + Sync>,
}

/// Running loopback IPC server owned by the resident background recorder daemon.
pub struct IpcServerGuard {
    addr: SocketAddr,
    endpoint_path: Option<PathBuf>,
    stop: Arc<AtomicBool>,
    pending_switch_tab: Arc<Mutex<Option<String>>>,
    active_workers: Arc<(Mutex<usize>, Condvar)>,
    companion: Option<CompanionServerGuard>,
    join: Option<JoinHandle<()>>,
}

impl IpcServerGuard {
    pub fn start(
        handle: EngineHandle,
        callbacks: IpcServerCallbacks,
        companion_bus: CompanionEventBus,
    ) -> Result<Self, String> {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("IPC bind failed: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("IPC local_addr failed: {e}"))?;
        let token = generate_session_token()?;
        let install_flavor = InstallFlavor::Oss;
        let companion = CompanionServerGuard::start(
            token.clone(),
            install_flavor,
            handle.clone(),
            companion_bus,
            None,
        )?;
        let companion_port = companion.port();
        let endpoint_path = default_ipc_endpoint_path();
        if let Some(parent) = endpoint_path.parent() {
            wisp_install_common::paths::create_private_dir(parent, false)
                .map_err(|e| format!("IPC config dir creation failed: {e}"))?;
        }
        let install_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_string_lossy().into_owned()));
        let ep = IpcEndpointFile {
            port: addr.port(),
            token: token.clone(),
            pid: std::process::id(),
            install_dir,
            protocol_version: PROTOCOL_VERSION,
            companion_port: Some(companion_port),
            app_version: Some(replay_core::APP_VERSION.to_string()),
            install_flavor,
        };
        let text = toml::to_string_pretty(&ep)
            .map_err(|e| format!("IPC endpoint serialize failed: {e}"))?;
        // Write `daemon.ipc` with mandatory owner-only DACL applied BEFORE atomic publish (`H26`).
        wisp_install_common::paths::write_private_file_atomic(&endpoint_path, text.as_bytes())
            .map_err(|e| format!("IPC endpoint persist failed: {e}"))?;

        info!(
            port = addr.port(),
            companion_port,
            protocol_version = PROTOCOL_VERSION,
            "started local IPC daemon bridge"
        );

        Self::start_with_listener(
            listener,
            addr,
            handle,
            callbacks,
            token,
            Some(endpoint_path),
            Some(companion),
        )
    }

    #[cfg(test)]
    fn start_ephemeral(
        handle: EngineHandle,
        callbacks: IpcServerCallbacks,
        token: String,
    ) -> Result<Self, String> {
        let listener =
            TcpListener::bind("127.0.0.1:0").map_err(|e| format!("IPC bind failed: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("IPC local_addr failed: {e}"))?;
        Self::start_with_listener(listener, addr, handle, callbacks, token, None, None)
    }

    fn start_with_listener(
        listener: TcpListener,
        addr: SocketAddr,
        handle: EngineHandle,
        callbacks: IpcServerCallbacks,
        token: String,
        endpoint_path: Option<PathBuf>,
        companion: Option<CompanionServerGuard>,
    ) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let pending_switch_tab: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let tab_bg = Arc::clone(&pending_switch_tab);
        let active_workers = Arc::new((Mutex::new(0_usize), Condvar::new()));
        let workers_bg = Arc::clone(&active_workers);
        let rev_cache = Arc::new(Mutex::new(SnapshotRevisionCache::default()));
        let callbacks = Arc::new(callbacks);
        let token = Arc::new(token);

        let join = thread::Builder::new()
            .name("ipc-daemon".into())
            .spawn(move || {
                let _ = listener.set_nonblocking(false);
                for incoming in listener.incoming() {
                    if stop_bg.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        continue;
                    };

                    let slot_guard = {
                        let (lock, _) = &*workers_bg;
                        let mut active = lock
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if *active >= MAX_CONCURRENT_IPC_CONNECTIONS {
                            warn!(
                                max_connections = MAX_CONCURRENT_IPC_CONNECTIONS,
                                "IPC server at concurrent connection limit; dropping excess peer"
                            );
                            drop(stream);
                            continue;
                        }
                        *active += 1;
                        WorkerSlotGuard {
                            workers: Arc::clone(&workers_bg),
                        }
                    };

                    let handle_w = handle.clone();
                    let callbacks_w = Arc::clone(&callbacks);
                    let tab_w = Arc::clone(&tab_bg);
                    let rev_w = Arc::clone(&rev_cache);
                    let token_w = Arc::clone(&token);
                    let stop_w = Arc::clone(&stop_bg);

                    if let Err(err) =
                        thread::Builder::new()
                            .name("ipc-client".into())
                            .spawn(move || {
                                let _guard = slot_guard;
                                serve_ipc_connection(
                                    stream,
                                    &handle_w,
                                    &callbacks_w,
                                    &tab_w,
                                    &rev_w,
                                    &token_w,
                                    &stop_w,
                                );
                            })
                    {
                        warn!(error = %err, "failed to spawn IPC client worker thread");
                    }
                }
            })
            .map_err(|e| format!("failed to spawn IPC server thread: {e}"))?;

        Ok(Self {
            addr,
            endpoint_path,
            stop,
            pending_switch_tab,
            active_workers,
            companion,
            join: Some(join),
        })
    }

    #[cfg(test)]
    fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Ask an already-open Settings & Clips App Window to switch directly to `tab`
    /// (`"audio"`, `"video"`, `"general"`, or `"clips"`).
    pub fn request_app_window_tab(&self, tab: &str) {
        *self
            .pending_switch_tab
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tab.to_string());
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut c) = self.companion.take() {
            c.stop();
        }
        // Unblock `listener.incoming()` cleanly with a quick self-connect.
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        // Wait for active client workers to exit cleanly (each uses 200 ms read slices).
        let (lock, cvar) = &*self.active_workers;
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut active = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *active > 0 {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                warn!(
                    remaining_workers = *active,
                    "IPC server shutdown timed out waiting for client workers"
                );
                break;
            }
            let (guard, _) = cvar
                .wait_timeout(active, rem)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            active = guard;
        }
        if let Some(ref ep) = self.endpoint_path {
            let _ = fs::remove_file(ep);
        }
    }
}

impl Drop for IpcServerGuard {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn serve_ipc_connection(
    mut stream: TcpStream,
    handle: &EngineHandle,
    callbacks: &IpcServerCallbacks,
    pending_switch_tab: &Arc<Mutex<Option<String>>>,
    rev_cache: &Arc<Mutex<SnapshotRevisionCache>>,
    token: &str,
    stop: &AtomicBool,
) {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(IPC_WRITE_TIMEOUT));

    while !stop.load(Ordering::Acquire) {
        let (req, wire_format): (IpcEnvelopeReq, WireFormat) =
            match read_frame_server(&mut stream, stop, IPC_IDLE_TIMEOUT) {
                ServerReadOutcome::Frame(r, fmt) => (r, fmt),
                ServerReadOutcome::Closed => break,
                ServerReadOutcome::Error(err) => {
                    debug!(error = %err, "closing IPC client connection");
                    break;
                }
            };

        if !wisp_install_common::manifest::constant_time_eq(req.token.as_bytes(), token.as_bytes())
        {
            if let Err(err) = write_frame_with_format(
                &mut stream,
                &IpcResponse::Error {
                    message: "unauthorized".into(),
                },
                wire_format,
            ) {
                warn!(error = %err, "failed to send unauthorized IPC response");
            }
            break;
        }

        let (resp, post_action) = handle_ipc_request_with_revs(
            handle,
            callbacks,
            pending_switch_tab,
            rev_cache,
            req.request,
        );
        let write_res = write_frame_with_format(&mut stream, &resp, wire_format)
            .and_then(|()| stream.flush().map_err(|e| format!("ipc flush: {e}")));
        let write_ok = match write_res {
            Ok(()) => true,
            Err(err) => {
                warn!(error = %err, "failed to send IPC response");
                false
            }
        };

        match post_action {
            PostWriteAction::None => {
                if !write_ok {
                    break;
                }
            }
            PostWriteAction::CancelOnWriteFailure(req_id) => {
                if !write_ok {
                    drop(stream);
                    warn!(
                        request_id = req_id,
                        "failed delivering PrepareMaintenanceShutdown response; cancelling lease"
                    );
                    (callbacks.on_cancel_maintenance_shutdown)(req_id);
                    break;
                }
            }
            PostWriteAction::QuitOnWriteSuccessOrCancel(lease_id) => {
                drop(stream);
                if write_ok {
                    if (callbacks.on_finalize_commit_maintenance_shutdown)(lease_id) {
                        (callbacks.on_quit)();
                    } else {
                        warn!(
                            lease_id,
                            "maintenance shutdown lease expired before finalization; aborting quit"
                        );
                        (callbacks.on_cancel_maintenance_shutdown)(lease_id);
                    }
                } else {
                    warn!(
                        lease_id,
                        "failed delivering CommitMaintenanceShutdown ack; atomically aborting reversible commit and restoring replay"
                    );
                    (callbacks.on_cancel_maintenance_shutdown)(lease_id);
                }
                break;
            }
        }
    }
}

enum PostWriteAction {
    None,
    CancelOnWriteFailure(u64),
    QuitOnWriteSuccessOrCancel(u64),
}

#[cfg(test)]
fn handle_ipc_request(
    handle: &EngineHandle,
    callbacks: &IpcServerCallbacks,
    pending_switch_tab: &Arc<Mutex<Option<String>>>,
    req: IpcRequest,
) -> (IpcResponse, PostWriteAction) {
    let rev_cache = Arc::new(Mutex::new(SnapshotRevisionCache::default()));
    handle_ipc_request_with_revs(handle, callbacks, pending_switch_tab, &rev_cache, req)
}

fn handle_ipc_request_with_revs(
    handle: &EngineHandle,
    callbacks: &IpcServerCallbacks,
    pending_switch_tab: &Arc<Mutex<Option<String>>>,
    rev_cache: &Arc<Mutex<SnapshotRevisionCache>>,
    req: IpcRequest,
) -> (IpcResponse, PostWriteAction) {
    let resp = match req {
        IpcRequest::GetSnapshot => {
            let switch_tab = pending_switch_tab
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            IpcResponse::Snapshot {
                status: Box::new(handle.status()),
                config: Box::new(handle.config()),
                updater: Box::new(handle.updater()),
                telemetry: Box::new(handle.telemetry()),
                quit_requested: handle.is_quit_requested(),
                switch_tab,
            }
        }
        IpcRequest::GetSnapshotDelta {
            config_rev,
            updater_rev,
            telemetry_rev,
        } => {
            let switch_tab = pending_switch_tab
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            let status = Box::new(handle.status());
            let quit_requested = handle.is_quit_requested();
            let blobs = {
                let mut cache = rev_cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                cache.resolve_delta(
                    handle.config(),
                    handle.updater(),
                    handle.telemetry(),
                    config_rev,
                    updater_rev,
                    telemetry_rev,
                )
            };
            IpcResponse::SnapshotDelta {
                status,
                config: blobs.config,
                config_rev: blobs.config_rev,
                updater: blobs.updater,
                updater_rev: blobs.updater_rev,
                telemetry: blobs.telemetry,
                telemetry_rev: blobs.telemetry_rev,
                quit_requested,
                switch_tab,
            }
        }
        IpcRequest::Command { cmd } => {
            if matches!(
                cmd,
                EngineCommand::PrepareMaintenanceShutdown { .. }
                    | EngineCommand::CommitMaintenanceShutdown { .. }
                    | EngineCommand::CancelMaintenanceShutdown { .. }
                    | EngineCommand::Shutdown
            ) {
                IpcResponse::Error {
                    message: "shutdown and maintenance commands require dedicated 2-phase IPC ops"
                        .into(),
                }
            } else {
                match handle.try_send(cmd) {
                    Ok(()) => IpcResponse::Ok,
                    Err(e) => IpcResponse::Error { message: e },
                }
            }
        }
        IpcRequest::ShowToast { toast } => {
            (callbacks.on_show_toast)(toast);
            IpcResponse::Ok
        }
        IpcRequest::SyncToastSettings {
            enabled,
            position,
            custom_x,
            custom_y,
            exclude_from_capture,
        } => {
            (callbacks.on_sync_toast_settings)(
                enabled,
                position,
                custom_x,
                custom_y,
                exclude_from_capture,
            );
            IpcResponse::Ok
        }
        IpcRequest::ShowMinimalHud => {
            (callbacks.on_show_minimal_hud)();
            IpcResponse::Ok
        }
        IpcRequest::SetCaptureExcluded { excluded } => {
            (callbacks.on_set_capture_excluded)(excluded);
            IpcResponse::Ok
        }
        IpcRequest::LaunchCompanion {
            extension_id,
            action,
            clip_path,
            time_ms,
        } => {
            (callbacks.on_launch_companion)(
                extension_id,
                wisp_ipc::CompanionAction::parse(&action),
                clip_path,
                time_ms,
            );
            IpcResponse::Ok
        }
        IpcRequest::CheckForUpdates { track } => {
            (callbacks.on_check_updates)(track);
            IpcResponse::Ok
        }
        IpcRequest::StartUpdateDownload => match (callbacks.on_start_update_download)() {
            Ok(()) => IpcResponse::Ok,
            Err(message) => IpcResponse::Error { message },
        },
        IpcRequest::CancelUpdateDownload => {
            (callbacks.on_cancel_update_download)();
            IpcResponse::Ok
        }
        IpcRequest::RecordTelemetryAction { kind } => {
            (callbacks.on_telemetry_action)(&kind);
            IpcResponse::Ok
        }
        IpcRequest::Ping => IpcResponse::Pong {
            pid: std::process::id(),
        },
        IpcRequest::PrepareMaintenanceShutdown {
            request_id,
            target_dir,
            reason,
        } => {
            let (response, lease_id, child_pids) =
                (callbacks.on_prepare_maintenance_shutdown)(request_id, &target_dir, &reason);
            let post = if response == MaintenanceShutdownResponse::Accepted && lease_id != 0 {
                PostWriteAction::CancelOnWriteFailure(lease_id)
            } else {
                PostWriteAction::None
            };
            return (
                IpcResponse::MaintenanceShutdown {
                    response,
                    lease_id,
                    daemon_pid: std::process::id(),
                    child_pids,
                },
                post,
            );
        }
        IpcRequest::CommitMaintenanceShutdown { request_id } => {
            // Reversibly reserve commit BEFORE delivering reply (`Finding 4`).
            if (callbacks.on_begin_commit_maintenance_shutdown)(request_id) {
                return (
                    IpcResponse::Ok,
                    PostWriteAction::QuitOnWriteSuccessOrCancel(request_id),
                );
            }
            IpcResponse::Error {
                message: "maintenance shutdown lease expired or not owned".into(),
            }
        }
        IpcRequest::CancelMaintenanceShutdown { request_id } => {
            (callbacks.on_cancel_maintenance_shutdown)(request_id);
            IpcResponse::Ok
        }
        IpcRequest::QueryMaintenanceStatus { request_id } => IpcResponse::MaintenanceStatus {
            state: (callbacks.on_query_maintenance_status)(request_id).to_string(),
        },
    };
    (resp, PostWriteAction::None)
}

/// Parsed revision-gated daemon snapshot delta returned by [`IpcSession::snapshot_delta`].
pub struct IpcSnapshotDelta {
    pub status: EngineStatus,
    pub config: Option<AppConfig>,
    pub config_rev: u64,
    pub updater: Option<UpdaterStatusSnapshot>,
    pub updater_rev: u64,
    pub telemetry: Option<replay_core::TelemetryStatusSnapshot>,
    pub telemetry_rev: u64,
    pub quit_requested: bool,
    pub switch_tab: Option<String>,
}

/// Lightweight loopback IPC client used by the on-demand Settings & Clips App Window process.
#[derive(Clone)]
pub struct IpcClient {
    addr: SocketAddr,
    token: String,
}

impl IpcClient {
    #[cfg(test)]
    fn from_addr(addr: SocketAddr, token: String) -> Self {
        Self { addr, token }
    }

    pub fn connect_default() -> Result<Self, String> {
        let path = default_ipc_endpoint_path();
        let text = fs::read_to_string(&path)
            .map_err(|e| format!("Cannot locate running Wisp daemon ({e})"))?;
        let ep: IpcEndpointFile =
            toml::from_str(&text).map_err(|e| format!("Invalid daemon.ipc file: {e}"))?;
        let addr: SocketAddr = format!("127.0.0.1:{}", ep.port)
            .parse()
            .map_err(|e| format!("Invalid IPC port: {e}"))?;
        let client = Self {
            addr,
            token: ep.token,
        };
        // Verify daemon is alive immediately.
        match client.call(IpcRequest::Ping)? {
            IpcResponse::Pong { .. } => Ok(client),
            IpcResponse::Error { message } => Err(message),
            _ => Err("unexpected response for Ping".into()),
        }
    }

    #[must_use]
    pub fn session(&self) -> IpcSession {
        IpcSession {
            addr: self.addr,
            token: self.token.clone(),
            stream: None,
            last_used: Instant::now(),
        }
    }

    pub fn call(&self, request: IpcRequest) -> Result<IpcResponse, String> {
        let mut stream = TcpStream::connect_timeout(&self.addr, IPC_CONNECT_TIMEOUT)
            .map_err(|e| format!("IPC connect failed: {e}"))?;
        configure_client_stream(&stream);
        write_frame_with_format(
            &mut stream,
            &IpcEnvelopeReq {
                token: self.token.clone(),
                request,
            },
            WireFormat::Json,
        )?;
        read_frame_client(&mut stream)
    }
}

/// Persistent `TCP_NODELAY` JSON IPC session that reuses a single loopback socket across calls.
///
/// Reconnects cleanly on EOF/reset and strictly restricts post-write automatic retries to
/// idempotent read/poll requests (`GetSnapshot`, `GetSnapshotDelta`, `Ping`,
/// `QueryMaintenanceStatus`); mutating commands are NEVER retried after bytes have been written.
pub struct IpcSession {
    addr: SocketAddr,
    token: String,
    stream: Option<TcpStream>,
    last_used: Instant,
}

impl IpcSession {
    fn connect_fresh(&self) -> Result<TcpStream, String> {
        let stream = TcpStream::connect_timeout(&self.addr, IPC_CONNECT_TIMEOUT)
            .map_err(|e| format!("IPC connect failed: {e}"))?;
        configure_client_stream(&stream);
        Ok(stream)
    }

    pub fn call(&mut self, request: IpcRequest) -> Result<IpcResponse, String> {
        self.call_inner(request, None)
    }

    fn call_inner(
        &mut self,
        request: IpcRequest,
        reconnect_request: Option<IpcRequest>,
    ) -> Result<IpcResponse, String> {
        let idempotent = request.is_idempotent_read();

        // Proactively recycle an idle socket approaching the daemon's idle timeout before writing
        // any bytes so mutating commands do not collide with a server-initiated idle close.
        if self.stream.is_some() && self.last_used.elapsed() >= IPC_CLIENT_RECYCLE_IDLE {
            self.stream = None;
        }
        if !idempotent
            && let Some(ref stream) = self.stream
            && is_cached_stream_closed_before_write(stream)
        {
            self.stream = None;
        }

        let had_existing = self.stream.is_some();
        let initial_req = if !had_existing {
            reconnect_request.as_ref().unwrap_or(&request)
        } else {
            &request
        };
        let frame = encode_frame(
            &IpcEnvelopeReq {
                token: self.token.clone(),
                request: initial_req.clone(),
            },
            WireFormat::Json,
        )?;

        if self.stream.is_none() {
            self.stream = Some(self.connect_fresh()?);
        }

        let first_attempt = {
            let stream = self.stream.as_mut().expect("stream connected");
            stream
                .write_all(&frame)
                .map_err(|e| format!("ipc write: {e}"))
                .and_then(|()| read_frame_client(stream))
        };

        match first_attempt {
            Ok(resp) => {
                self.last_used = Instant::now();
                Ok(resp)
            }
            Err(first_err) => {
                // Drop the broken/stale socket unconditionally.
                self.stream = None;
                // Strictly allow a single reconnect+retry ONLY if we reused a cached socket AND
                // the request is a side-effect-free idempotent read/poll.
                if had_existing && idempotent {
                    let retry_frame = if let Some(ref retry_req) = reconnect_request {
                        encode_frame(
                            &IpcEnvelopeReq {
                                token: self.token.clone(),
                                request: retry_req.clone(),
                            },
                            WireFormat::Json,
                        )?
                    } else {
                        frame
                    };
                    let mut fresh = self.connect_fresh()?;
                    fresh
                        .write_all(&retry_frame)
                        .map_err(|e| format!("ipc write: {e}"))?;
                    let resp = read_frame_client(&mut fresh)?;
                    self.stream = Some(fresh);
                    self.last_used = Instant::now();
                    Ok(resp)
                } else {
                    Err(first_err)
                }
            }
        }
    }

    pub fn snapshot_delta(
        &mut self,
        config_rev: u64,
        updater_rev: u64,
        telemetry_rev: u64,
    ) -> Result<IpcSnapshotDelta, String> {
        let req = IpcRequest::GetSnapshotDelta {
            config_rev,
            updater_rev,
            telemetry_rev,
        };
        // On any fresh or reconnected socket, force full blobs (revs = 0) so we can never hold
        // stale state across a daemon restart whose revisions start back at 1.
        let full_req = IpcRequest::GetSnapshotDelta {
            config_rev: 0,
            updater_rev: 0,
            telemetry_rev: 0,
        };
        let resp = self.call_inner(req, Some(full_req))?;

        match resp {
            IpcResponse::SnapshotDelta {
                status,
                config,
                config_rev,
                updater,
                updater_rev,
                telemetry,
                telemetry_rev,
                quit_requested,
                switch_tab,
            } => Ok(IpcSnapshotDelta {
                status: *status,
                config: config.map(|c| *c),
                config_rev,
                updater: updater.map(|u| *u),
                updater_rev,
                telemetry: telemetry.map(|t| *t),
                telemetry_rev,
                quit_requested,
                switch_tab,
            }),
            IpcResponse::Snapshot {
                status,
                config,
                updater,
                telemetry,
                quit_requested,
                switch_tab,
            } => Ok(IpcSnapshotDelta {
                status: *status,
                config: Some(*config),
                config_rev: 0,
                updater: Some(*updater),
                updater_rev: 0,
                telemetry: Some(*telemetry),
                telemetry_rev: 0,
                quit_requested,
                switch_tab,
            }),
            IpcResponse::Error { message } => Err(message),
            IpcResponse::Ok
            | IpcResponse::Pong { .. }
            | IpcResponse::MaintenanceShutdown { .. }
            | IpcResponse::MaintenanceStatus { .. } => {
                Err("unexpected response for GetSnapshotDelta".into())
            }
        }
    }

    pub fn send_command(&mut self, cmd: EngineCommand) -> Result<(), String> {
        match self.call(IpcRequest::Command { cmd })? {
            IpcResponse::Ok | IpcResponse::Snapshot { .. } | IpcResponse::SnapshotDelta { .. } => {
                Ok(())
            }
            IpcResponse::Pong { .. }
            | IpcResponse::MaintenanceShutdown { .. }
            | IpcResponse::MaintenanceStatus { .. } => {
                Err("unexpected response for Command".into())
            }
            IpcResponse::Error { message } => Err(message),
        }
    }
}

/// Non-blocking fire-and-forget UI callback sender backed by [`IpcClientBridge`].
///
/// Enqueues UI callbacks onto a bounded channel serviced asynchronously over a persistent
/// `TCP_NODELAY` JSON connection so the egui UI thread never freezes on loopback socket I/O.
#[derive(Clone)]
pub struct IpcBridgeSender {
    tx: mpsc::SyncSender<Option<IpcRequest>>,
}

impl IpcBridgeSender {
    /// Non-blocking fire-and-forget send. Never blocks the calling UI thread even if the daemon
    /// socket is closed, slow, or saturated.
    pub fn send(&self, request: IpcRequest) {
        match self.tx.try_send(Some(request)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                warn!("IPC fire-and-forget queue full; dropping UI callback");
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                debug!("IPC bridge stopped; dropping fire-and-forget UI callback");
            }
        }
    }
}

/// Runs inside the on-demand Settings & Clips App Window process to mirror live daemon status
/// & config into a local [`EngineHandle`] and forward UI commands and fire-and-forget callbacks
/// back to the daemon over persistent `TCP_NODELAY` JSON IPC connections.
pub struct IpcClientBridge {
    stop: Arc<AtomicBool>,
    cmd_tx: mpsc::SyncSender<EngineCommand>,
    fire_tx: mpsc::SyncSender<Option<IpcRequest>>,
    join: Option<JoinHandle<()>>,
    fire_join: Option<JoinHandle<()>>,
}

impl IpcClientBridge {
    pub fn spawn(
        client: IpcClient,
        requested_tab_slot: Arc<Mutex<Option<String>>>,
        poll_interval_ms: Arc<AtomicU32>,
    ) -> Result<(EngineHandle, Self), String> {
        let mut session = client.session();
        let init = session.snapshot_delta(0, 0, 0)?;
        let init_config = init
            .config
            .ok_or_else(|| "initial GetSnapshotDelta omitted config".to_string())?;
        let init_updater = init.updater.unwrap_or_default();
        let init_telemetry = init.telemetry.unwrap_or_default();
        let mut config_rev = init.config_rev;
        let mut updater_rev = init.updater_rev;
        let mut telemetry_rev = init.telemetry_rev;
        let mut updater_busy = init_updater.is_busy();

        let (tx, rx) = mpsc::sync_channel::<EngineCommand>(replay_core::ENGINE_COMMAND_QUEUE_CAP);
        let cmd_tx_stop = tx.clone();
        let status = Arc::new(Mutex::new(init.status));
        let config = Arc::new(Mutex::new(init_config));
        let handle = EngineHandle::new(tx, Arc::clone(&status), Arc::clone(&config));
        handle.set_updater(init_updater);
        handle.set_telemetry(init_telemetry);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle_bg = handle.clone();
        let status_bg = Arc::clone(&status);
        let config_bg = Arc::clone(&config);

        let (fire_tx, fire_rx) = mpsc::sync_channel::<Option<IpcRequest>>(IPC_FIRE_AND_FORGET_CAP);
        let stop_fire = Arc::clone(&stop);
        let mut fire_session = client.session();
        let fire_join = thread::Builder::new()
            .name("ipc-ui-dispatch".into())
            .spawn(move || {
                while let Ok(Some(req)) = fire_rx.recv() {
                    if stop_fire.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Err(err) = fire_session.call(req) {
                        debug!(error = %err, "IPC fire-and-forget request failed");
                    }
                }
            })
            .map_err(|e| format!("failed to spawn IPC fire-and-forget thread: {e}"))?;

        let join = thread::Builder::new()
            .name("ipc-ui-bridge".into())
            .spawn(move || {
                let mut consecutive_errors = 0_u32;
                let dispatch_cmd = |session: &mut IpcSession, cmd: EngineCommand| -> (bool, bool) {
                    if matches!(cmd, EngineCommand::Shutdown) {
                        stop_bg.store(true, Ordering::SeqCst);
                        return (true, false);
                    }
                    let pending_config = match cmd {
                        EngineCommand::ApplyConfig(ref boxed) => Some((**boxed).clone()),
                        _ => None,
                    };
                    match session.send_command(cmd) {
                        Ok(()) => {
                            if let Some(cfg) = pending_config {
                                *config_bg
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
                            }
                            (false, false)
                        }
                        Err(err) => {
                            warn!(error = %err, "IPC command send failed");
                            // The daemon may have accepted or rejected the command while the
                            // response was lost. Force the next delta to reconcile all state.
                            (false, pending_config.is_some())
                        }
                    }
                };
                while !stop_bg.load(Ordering::SeqCst) {
                    // Drain any outgoing UI commands immediately.
                    let mut had_cmd = false;
                    while let Ok(cmd) = rx.try_recv() {
                        had_cmd = true;
                        let (should_stop, config_failed) = dispatch_cmd(&mut session, cmd);
                        if config_failed {
                            config_rev = 0;
                        }
                        if should_stop {
                            break;
                        }
                    }
                    if stop_bg.load(Ordering::SeqCst) {
                        break;
                    }

                    match session.snapshot_delta(config_rev, updater_rev, telemetry_rev) {
                        Ok(IpcSnapshotDelta {
                            status: st,
                            config: maybe_cfg,
                            config_rev: next_cfg_rev,
                            updater: maybe_upd,
                            updater_rev: next_upd_rev,
                            telemetry: maybe_tel,
                            telemetry_rev: next_tel_rev,
                            quit_requested: quit_req,
                            switch_tab,
                        }) => {
                            consecutive_errors = 0;
                            config_rev = next_cfg_rev;
                            updater_rev = next_upd_rev;
                            telemetry_rev = next_tel_rev;

                            let updater_changed = if let Some(upd) = maybe_upd {
                                updater_busy = upd.is_busy();
                                let changed = handle_bg.updater() != upd;
                                if changed {
                                    handle_bg.set_updater(upd);
                                }
                                changed
                            } else {
                                false
                            };
                            let telemetry_changed = if let Some(tel) = maybe_tel {
                                let changed = handle_bg.telemetry() != tel;
                                if changed {
                                    handle_bg.set_telemetry(tel);
                                }
                                changed
                            } else {
                                false
                            };
                            let wake_needed = {
                                let mut prev_st = status_bg
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                let clip_changed =
                                    prev_st.last_saved_clip.as_ref().map(|c| &c.path)
                                        != st.last_saved_clip.as_ref().map(|c| &c.path);
                                let shot_changed =
                                    prev_st.last_screenshot.as_ref().map(|s| &s.path)
                                        != st.last_screenshot.as_ref().map(|s| &s.path);
                                let state_changed = prev_st.state != st.state
                                    || prev_st.replay_buffering != st.replay_buffering
                                    || prev_st.is_recording != st.is_recording
                                    || prev_st.recording_starting != st.recording_starting;
                                let cs2_changed = prev_st.cs2_gsi_status != st.cs2_gsi_status;
                                *prev_st = st;
                                clip_changed
                                    || shot_changed
                                    || state_changed
                                    || cs2_changed
                                    || updater_changed
                                    || telemetry_changed
                            };
                            if let Some(cfg) = maybe_cfg {
                                *config_bg
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
                            }
                            if let Some(tab) = switch_tab {
                                *requested_tab_slot
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(tab);
                                handle_bg.trigger_wake();
                            } else if wake_needed {
                                handle_bg.trigger_wake();
                            }
                            if quit_req {
                                debug!(
                                    "daemon requested shutdown; closing Settings & Clips window"
                                );
                                handle_bg.request_quit();
                                break;
                            }
                            if updater_busy {
                                // Smooth progress bar updates while downloading/verifying updates.
                                poll_interval_ms.store(200, Ordering::Relaxed);
                            }
                        }
                        Err(_) => {
                            // Reset cached revisions so the next successful connection re-syncs
                            // full config/updater/telemetry state.
                            config_rev = 0;
                            updater_rev = 0;
                            telemetry_rev = 0;
                            consecutive_errors += 1;
                            if consecutive_errors >= 2 {
                                debug!("lost connection to background daemon; closing App Window");
                                handle_bg.request_quit();
                                break;
                            }
                        }
                    }

                    // Adaptive poll period set by the UI (100 ms on live Audio meters, 1000-1500 ms
                    // on static/minimized views); probes faster (250 ms) after a disconnect error
                    // so quitting from the tray closes the UI window promptly.
                    let wait_ms = if consecutive_errors > 0 {
                        250
                    } else {
                        u64::from(poll_interval_ms.load(Ordering::Relaxed).clamp(100, 2000))
                    };
                    if !had_cmd && let Ok(cmd) = rx.recv_timeout(Duration::from_millis(wait_ms)) {
                        let (should_stop, config_failed) = dispatch_cmd(&mut session, cmd);
                        if config_failed {
                            config_rev = 0;
                        }
                        if should_stop {
                            break;
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn IPC bridge thread: {e}"))?;

        Ok((
            handle,
            Self {
                stop,
                cmd_tx: cmd_tx_stop,
                fire_tx,
                join: Some(join),
                fire_join: Some(fire_join),
            },
        ))
    }

    /// Returns a cloneable non-blocking fire-and-forget sender for UI callbacks.
    #[must_use]
    pub fn sender(&self) -> IpcBridgeSender {
        IpcBridgeSender {
            tx: self.fire_tx.clone(),
        }
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cmd_tx.try_send(EngineCommand::Shutdown);
        let _ = self.fire_tx.try_send(None);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        if let Some(j) = self.fire_join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for IpcClientBridge {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_core::{QpcTimestamp, ReplayTrigger, ToastTone};
    use std::sync::atomic::AtomicUsize;

    fn noop_callbacks() -> IpcServerCallbacks {
        IpcServerCallbacks {
            on_show_toast: Arc::new(|_| {}),
            on_sync_toast_settings: Arc::new(|_, _, _, _, _| {}),
            on_show_minimal_hud: Arc::new(|| {}),
            on_set_capture_excluded: Arc::new(|_| {}),
            on_launch_companion: Arc::new(|_, _, _, _| {}),
            on_check_updates: Arc::new(|_| {}),
            on_start_update_download: Arc::new(|| Ok(())),
            on_cancel_update_download: Arc::new(|| {}),
            on_telemetry_action: Arc::new(|_| {}),
            on_prepare_maintenance_shutdown: Arc::new(|_, _, _| {
                (MaintenanceShutdownResponse::Busy, 0, Vec::new())
            }),
            on_begin_commit_maintenance_shutdown: Arc::new(|_| false),
            on_finalize_commit_maintenance_shutdown: Arc::new(|_| false),
            on_cancel_maintenance_shutdown: Arc::new(|_| {}),
            on_query_maintenance_status: Arc::new(|_| "none"),
            on_quit: Arc::new(|| {}),
        }
    }

    #[test]
    fn ipc_envelope_roundtrip_toml() {
        let req = IpcEnvelopeReq {
            token: "abc123".into(),
            request: IpcRequest::Command {
                cmd: EngineCommand::TriggerSave(ReplayTrigger::short_clip(
                    QpcTimestamp::from_hns(42_000_000),
                    15,
                )),
            },
        };
        let encoded = toml::to_string(&req).expect("serialize req");
        let decoded: IpcEnvelopeReq = toml::from_str(&encoded).expect("deserialize req");
        assert_eq!(decoded.token, "abc123");

        let toast_req = IpcEnvelopeReq {
            token: "abc123".into(),
            request: IpcRequest::ShowToast {
                toast: ToastMessage::simple(ToastTone::Success, "SAVED", "15.0s", "clip.mp4"),
            },
        };
        let t_enc = toml::to_string(&toast_req).expect("serialize toast");
        let _t_dec: IpcEnvelopeReq = toml::from_str(&t_enc).expect("deserialize toast");

        let status = EngineStatus {
            cs2_gsi_status: replay_core::Cs2GsiStatus::Connected {
                port: 47392,
                map: "Mirage".into(),
                mode: "Competitive".into(),
                round: 5,
                phase: "live".into(),
            },
            ..EngineStatus::default()
        };
        let updater = UpdaterStatusSnapshot {
            phase: replay_core::UpdaterPhase::Downloading {
                version: "0.2.0".into(),
                bytes_downloaded: 12_345,
                total_bytes: Some(50_000),
            },
            release: Some(replay_core::AvailableUpdateInfo {
                version: "0.2.0".into(),
                tag_name: "v0.2.0".into(),
                track: UpdateTrack::Stable,
                items: vec![replay_core::ReleaseNoteItem {
                    badge: "New".into(),
                    categories: vec!["new".into()],
                    text: "In-app updater".into(),
                }],
                ..replay_core::AvailableUpdateInfo::default()
            }),
            ..UpdaterStatusSnapshot::default()
        };
        let snap = IpcResponse::Snapshot {
            status: Box::new(status),
            config: Box::new(AppConfig::default()),
            updater: Box::new(updater),
            telemetry: Box::new(replay_core::TelemetryStatusSnapshot::default()),
            quit_requested: false,
            switch_tab: Some("clips".into()),
        };
        let s_enc = toml::to_string(&snap).expect("serialize snap");
        let s_dec: IpcResponse = toml::from_str(&s_enc).expect("deserialize snap");
        assert!(matches!(
            s_dec,
            IpcResponse::Snapshot { status, updater, .. }
                if matches!(status.cs2_gsi_status, replay_core::Cs2GsiStatus::Connected { round: 5, .. })
                    && matches!(updater.phase, replay_core::UpdaterPhase::Downloading { bytes_downloaded: 12_345, .. })
        ));

        let upd_req = IpcEnvelopeReq {
            token: "abc123".into(),
            request: IpcRequest::CheckForUpdates {
                track: Some(UpdateTrack::Nightly),
            },
        };
        let u_enc = toml::to_string(&upd_req).expect("serialize update req");
        let u_dec: IpcEnvelopeReq = toml::from_str(&u_enc).expect("deserialize update req");
        assert!(matches!(
            u_dec.request,
            IpcRequest::CheckForUpdates {
                track: Some(UpdateTrack::Nightly)
            }
        ));

        let comp_req = IpcEnvelopeReq {
            token: "abc123".into(),
            request: IpcRequest::LaunchCompanion {
                extension_id: "example".into(),
                action: "toggle-overlay".into(),
                clip_path: Some(PathBuf::from("clip.mp4")),
                time_ms: Some(12_345),
            },
        };
        let c_enc = toml::to_string(&comp_req).expect("serialize companion req");
        let _c_dec: IpcEnvelopeReq = toml::from_str(&c_enc).expect("deserialize companion req");
    }

    #[test]
    fn ipc_legacy_toml_client_and_persistent_json_client_coexist() {
        let (tx, _rx) = mpsc::sync_channel::<EngineCommand>(8);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        let token = "test-token-dual-wire-format".to_string();
        let server = IpcServerGuard::start_ephemeral(handle, noop_callbacks(), token.clone())
            .expect("start ephemeral server");

        // 1. Legacy TOML client (like `wisp-maintenance`): sends TOML and MUST receive valid TOML.
        let mut toml_stream = TcpStream::connect(server.addr()).expect("connect toml client");
        configure_client_stream(&toml_stream);
        write_frame_with_format(
            &mut toml_stream,
            &IpcEnvelopeReq {
                token: token.clone(),
                request: IpcRequest::Ping,
            },
            WireFormat::Toml,
        )
        .expect("write toml ping");
        let mut len_hdr = [0_u8; 4];
        toml_stream.read_exact(&mut len_hdr).expect("read toml len");
        let len = u32::from_le_bytes(len_hdr) as usize;
        let mut raw_body = vec![0_u8; len];
        toml_stream
            .read_exact(&mut raw_body)
            .expect("read toml body");
        assert_eq!(
            detect_wire_format(&raw_body),
            WireFormat::Toml,
            "TOML client MUST receive a TOML response"
        );
        let toml_text = std::str::from_utf8(&raw_body).expect("utf8 toml");
        let toml_resp: IpcResponse = toml::from_str(toml_text).expect("parse toml Pong");
        assert!(matches!(toml_resp, IpcResponse::Pong { pid } if pid == std::process::id()));

        // Legacy TOML `GetSnapshot` must remain 100% compatible too.
        write_frame_with_format(
            &mut toml_stream,
            &IpcEnvelopeReq {
                token: token.clone(),
                request: IpcRequest::GetSnapshot,
            },
            WireFormat::Toml,
        )
        .expect("write toml snapshot");
        toml_stream.read_exact(&mut len_hdr).expect("read snap len");
        let snap_len = u32::from_le_bytes(len_hdr) as usize;
        let mut snap_body = vec![0_u8; snap_len];
        toml_stream
            .read_exact(&mut snap_body)
            .expect("read snap body");
        assert_eq!(detect_wire_format(&snap_body), WireFormat::Toml);
        let snap_resp: IpcResponse =
            toml::from_str(std::str::from_utf8(&snap_body).unwrap()).expect("parse toml snapshot");
        assert!(matches!(snap_resp, IpcResponse::Snapshot { .. }));
        drop(toml_stream);

        // 2. Modern persistent JSON client (`IpcSession`) talking to the same server.
        let client = IpcClient::from_addr(server.addr(), token);
        let mut session = client.session();
        for _ in 0..5 {
            let resp = session.call(IpcRequest::Ping).expect("json ping");
            assert!(matches!(resp, IpcResponse::Pong { pid } if pid == std::process::id()));
        }
        let full_snap = session
            .call(IpcRequest::GetSnapshot)
            .expect("json snapshot");
        assert!(matches!(full_snap, IpcResponse::Snapshot { .. }));

        server.stop();
    }

    #[test]
    fn ipc_snapshot_delta_omits_unchanged_blobs_and_resends_on_rev_change() {
        let (tx, _rx) = mpsc::sync_channel::<EngineCommand>(8);
        let cfg_arc = Arc::new(Mutex::new(AppConfig::default()));
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::clone(&cfg_arc),
        );
        let token = "test-token-delta".to_string();
        let server =
            IpcServerGuard::start_ephemeral(handle.clone(), noop_callbacks(), token.clone())
                .expect("start ephemeral server");

        let mut session = IpcClient::from_addr(server.addr(), token).session();

        // Initial poll with rev=0 must return all 3 blobs + non-zero revs.
        let d1 = session.snapshot_delta(0, 0, 0).expect("delta 1");
        assert!(d1.config.is_some());
        assert!(d1.updater.is_some());
        assert!(d1.telemetry.is_some());
        assert_ne!(d1.config_rev, 0);
        assert_ne!(d1.updater_rev, 0);
        assert_ne!(d1.telemetry_rev, 0);

        // Unchanged poll with matching revs must omit all 3 blobs.
        let d2 = session
            .snapshot_delta(d1.config_rev, d1.updater_rev, d1.telemetry_rev)
            .expect("delta 2");
        assert!(d2.config.is_none(), "unchanged config must be omitted");
        assert!(d2.updater.is_none(), "unchanged updater must be omitted");
        assert!(
            d2.telemetry.is_none(),
            "unchanged telemetry must be omitted"
        );
        assert_eq!(d2.config_rev, d1.config_rev);
        assert_eq!(d2.updater_rev, d1.updater_rev);
        assert_eq!(d2.telemetry_rev, d1.telemetry_rev);

        // Mutate config only -> ONLY config is resent with bumped rev.
        {
            let mut c = cfg_arc.lock().unwrap();
            c.replay.fps = if c.replay.fps == 60 { 120 } else { 60 };
        }
        let d3 = session
            .snapshot_delta(d2.config_rev, d2.updater_rev, d2.telemetry_rev)
            .expect("delta 3");
        assert!(d3.config.is_some(), "changed config must be resent");
        assert_ne!(d3.config_rev, d2.config_rev);
        assert!(d3.updater.is_none());
        assert!(d3.telemetry.is_none());

        // Mutate updater only -> ONLY updater is resent with bumped rev.
        handle.set_updater(UpdaterStatusSnapshot {
            phase: replay_core::UpdaterPhase::Checking,
            ..UpdaterStatusSnapshot::default()
        });
        let d4 = session
            .snapshot_delta(d3.config_rev, d3.updater_rev, d3.telemetry_rev)
            .expect("delta 4");
        assert!(d4.config.is_none());
        assert!(d4.updater.is_some(), "changed updater must be resent");
        assert_ne!(d4.updater_rev, d3.updater_rev);
        assert!(d4.telemetry.is_none());

        // Mutate telemetry only -> ONLY telemetry is resent with bumped rev.
        let mut next_tel = handle.telemetry();
        next_tel.events_sent += 1;
        handle.set_telemetry(next_tel);
        let d5 = session
            .snapshot_delta(d4.config_rev, d4.updater_rev, d4.telemetry_rev)
            .expect("delta 5");
        assert!(d5.config.is_none());
        assert!(d5.updater.is_none());
        assert!(d5.telemetry.is_some(), "changed telemetry must be resent");
        assert_ne!(d5.telemetry_rev, d4.telemetry_rev);

        server.stop();
    }

    #[test]
    fn ipc_session_never_retries_non_idempotent_post_write_but_recovers_idempotent_reads() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let addr = listener.local_addr().expect("mock addr");
        let token = "test-token-idempotency".to_string();
        let non_idempotent_hits = Arc::new(AtomicUsize::new(0));
        let ping_hits = Arc::new(AtomicUsize::new(0));
        let non_idempotent_bg = Arc::clone(&non_idempotent_hits);
        let ping_bg = Arc::clone(&ping_hits);

        let mock = thread::spawn(move || {
            // Connection 1: answer 1st Ping (establishing a cached persistent socket), then read
            // ShowToast (non-idempotent) and drop the socket without replying!
            let (mut s1, _) = listener.accept().expect("accept 1");
            configure_client_stream(&s1);
            let req1: IpcEnvelopeReq = read_frame_client(&mut s1).expect("read ping 1");
            assert!(matches!(req1.request, IpcRequest::Ping));
            ping_bg.fetch_add(1, Ordering::SeqCst);
            write_frame_with_format(&mut s1, &IpcResponse::Pong { pid: 1 }, WireFormat::Json)
                .expect("write pong 1");

            let req2: IpcEnvelopeReq = read_frame_client(&mut s1).expect("read show toast");
            assert!(matches!(req2.request, IpcRequest::ShowToast { .. }));
            non_idempotent_bg.fetch_add(1, Ordering::SeqCst);
            // Drop without replying -> client MUST NOT retry ShowToast!
            drop(s1);

            // Connection 2: answer Ping (re-establishing a cached socket), then immediately drop
            // on the NEXT Ping so the client MUST automatically reconnect to Connection 3!
            let (mut s2, _) = listener.accept().expect("accept 2");
            configure_client_stream(&s2);
            let req3: IpcEnvelopeReq = read_frame_client(&mut s2).expect("read ping 2");
            assert!(matches!(req3.request, IpcRequest::Ping));
            ping_bg.fetch_add(1, Ordering::SeqCst);
            write_frame_with_format(&mut s2, &IpcResponse::Pong { pid: 2 }, WireFormat::Json)
                .expect("write pong 2");
            let req4: IpcEnvelopeReq = read_frame_client(&mut s2).expect("read ping 3 (drop)");
            assert!(matches!(req4.request, IpcRequest::Ping));
            ping_bg.fetch_add(1, Ordering::SeqCst);
            drop(s2);

            // Connection 3: receives the automatic idempotent retry of Ping and replies.
            let (mut s3, _) = listener.accept().expect("accept 3");
            configure_client_stream(&s3);
            let req5: IpcEnvelopeReq = read_frame_client(&mut s3).expect("read ping 3 retry");
            assert!(matches!(req5.request, IpcRequest::Ping));
            ping_bg.fetch_add(1, Ordering::SeqCst);
            write_frame_with_format(&mut s3, &IpcResponse::Pong { pid: 3 }, WireFormat::Json)
                .expect("write pong 3");
        });

        let mut session = IpcClient::from_addr(addr, token).session();

        // Warm persistent socket.
        assert!(matches!(
            session.call(IpcRequest::Ping),
            Ok(IpcResponse::Pong { pid: 1 })
        ));

        // Non-idempotent post-write drop MUST return Err and NEVER retry.
        let toast_res = session.call(IpcRequest::ShowToast {
            toast: ToastMessage::simple(ToastTone::Info, "TEST", "0s", ""),
        });
        assert!(
            toast_res.is_err(),
            "non-idempotent request must fail on post-write EOF"
        );
        assert_eq!(
            non_idempotent_hits.load(Ordering::SeqCst),
            1,
            "non-idempotent request MUST NOT be retried after bytes were written"
        );

        // Re-warm persistent socket on Connection 2.
        assert!(matches!(
            session.call(IpcRequest::Ping),
            Ok(IpcResponse::Pong { pid: 2 })
        ));

        // Idempotent Ping on Connection 2 hits post-write EOF -> auto-reconnects to Connection 3!
        let recovered = session
            .call(IpcRequest::Ping)
            .expect("idempotent Ping must recover via reconnect");
        assert!(matches!(recovered, IpcResponse::Pong { pid: 3 }));
        assert_eq!(ping_hits.load(Ordering::SeqCst), 4);

        mock.join().expect("mock server exited cleanly");
    }

    #[test]
    fn ipc_stalled_peer_does_not_block_valid_ping_and_server_shuts_down_promptly() {
        let (tx, _rx) = mpsc::sync_channel::<EngineCommand>(8);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        let token = "test-token-hol".to_string();
        let server = IpcServerGuard::start_ephemeral(handle, noop_callbacks(), token.clone())
            .expect("start ephemeral server");

        // Open 2 silent/stalled peers (never sending any bytes) plus 1 idle persistent JSON client.
        let _stalled_1 = TcpStream::connect(server.addr()).expect("stalled 1");
        let _stalled_2 = TcpStream::connect(server.addr()).expect("stalled 2");
        let mut persistent = IpcClient::from_addr(server.addr(), token.clone()).session();
        assert!(matches!(
            persistent.call(IpcRequest::Ping),
            Ok(IpcResponse::Pong { .. })
        ));
        thread::sleep(Duration::from_millis(25));

        // A valid Ping from another client MUST complete quickly (no 2s head-of-line stall!).
        let client = IpcClient::from_addr(server.addr(), token);
        let t_ping = Instant::now();
        let pong = client
            .call(IpcRequest::Ping)
            .expect("ping alongside stalled peers");
        let ping_elapsed = t_ping.elapsed();
        assert!(matches!(pong, IpcResponse::Pong { pid } if pid == std::process::id()));
        assert!(
            ping_elapsed < Duration::from_millis(250),
            "valid Ping took {ping_elapsed:?} behind stalled peers (head-of-line stall!)"
        );

        // Prompt Windows shutdown even while stalled peers and idle persistent client remain open!
        let t_stop = Instant::now();
        server.stop();
        let stop_elapsed = t_stop.elapsed();
        assert!(
            stop_elapsed < Duration::from_millis(900),
            "server.stop() took {stop_elapsed:?} with stalled/idle peers connected"
        );
    }

    #[test]
    fn ipc_bridge_fire_and_forget_never_blocks_ui_thread_on_closed_port() {
        let closed_listener = TcpListener::bind("127.0.0.1:0").expect("bind temp");
        let closed_addr = closed_listener.local_addr().expect("addr");
        drop(closed_listener);

        let (fire_tx, fire_rx) = mpsc::sync_channel::<Option<IpcRequest>>(IPC_FIRE_AND_FORGET_CAP);
        let sender = IpcBridgeSender {
            tx: fire_tx.clone(),
        };
        let mut session = IpcClient::from_addr(closed_addr, "dead".into()).session();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            while let Ok(Some(req)) = fire_rx.recv() {
                if stop_bg.load(Ordering::SeqCst) {
                    break;
                }
                let _ = session.call(req);
            }
        });

        let t0 = Instant::now();
        for _ in 0..4 {
            sender.send(IpcRequest::ShowToast {
                toast: ToastMessage::simple(ToastTone::Info, "TEST", "0s", ""),
            });
        }
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(10),
            "fire-and-forget enqueue blocked UI thread for {elapsed:?}"
        );

        stop.store(true, Ordering::SeqCst);
        let _ = fire_tx.try_send(None);
        let _ = worker.join();
    }

    #[test]
    fn ipc_command_dispatch_never_blocks_when_engine_queue_is_saturated() {
        let (tx, _rx) = mpsc::sync_channel::<EngineCommand>(2);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        let switch_tab = Arc::new(Mutex::new(None));
        let callbacks = noop_callbacks();

        // Fill the 2-slot queue via IPC.
        assert!(matches!(
            handle_ipc_request(
                &handle,
                &callbacks,
                &switch_tab,
                IpcRequest::Command {
                    cmd: EngineCommand::ReloadVst3,
                },
            )
            .0,
            IpcResponse::Ok
        ));
        assert!(matches!(
            handle_ipc_request(
                &handle,
                &callbacks,
                &switch_tab,
                IpcRequest::Command {
                    cmd: EngineCommand::ReloadVst3,
                },
            )
            .0,
            IpcResponse::Ok
        ));

        // Third command MUST return an immediate error without blocking IPC.
        let t0 = std::time::Instant::now();
        let (saturated_resp, _) = handle_ipc_request(
            &handle,
            &callbacks,
            &switch_tab,
            IpcRequest::Command {
                cmd: EngineCommand::CaptureScreenshot,
            },
        );
        assert!(t0.elapsed() < Duration::from_millis(100));
        assert!(matches!(
            saturated_resp,
            IpcResponse::Error { ref message } if message.contains("engine command queue busy")
        ));

        // Generic `EngineCommand::Shutdown` over IPC MUST remain rejected (`Finding 9`).
        let (shut_resp, _) = handle_ipc_request(
            &handle,
            &callbacks,
            &switch_tab,
            IpcRequest::Command {
                cmd: EngineCommand::Shutdown,
            },
        );
        assert!(matches!(shut_resp, IpcResponse::Error { .. }));
        assert!(!handle.is_shutdown_requested());
    }

    #[test]
    fn round4_finding4_and_9_ipc_rejects_generic_shutdown_issues_unique_leases_and_recovers_commit_failure()
     {
        let (tx, rx) = mpsc::sync_channel(replay_core::ENGINE_COMMAND_QUEUE_CAP);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        let gate = Arc::new(Mutex::new(crate::updater::ChildWindowGate::default()));
        let quit_called = Arc::new(AtomicBool::new(false));
        let pending_tab = Arc::new(Mutex::new(None));

        let callbacks = IpcServerCallbacks {
            on_prepare_maintenance_shutdown: {
                let h = handle.clone();
                let g = Arc::clone(&gate);
                Arc::new(move |hint, _, _| {
                    let (resp, lease_id) =
                        h.prepare_maintenance_shutdown_lease(hint, Duration::from_secs(2));
                    if resp == MaintenanceShutdownResponse::Accepted && lease_id != 0 {
                        let _ = g
                            .lock()
                            .unwrap()
                            .lock_and_collect_live(Path::new("C:\\Wisp\\wisp.exe"));
                        (resp, lease_id, Vec::new())
                    } else {
                        (resp, 0, Vec::new())
                    }
                })
            },
            on_begin_commit_maintenance_shutdown: {
                let h = handle.clone();
                let g = Arc::clone(&gate);
                Arc::new(move |lease_id| {
                    if h.begin_commit_maintenance_shutdown(lease_id) {
                        g.lock().unwrap().refresh_commit_grace();
                        true
                    } else {
                        false
                    }
                })
            },
            on_finalize_commit_maintenance_shutdown: {
                let h = handle.clone();
                let g = Arc::clone(&gate);
                Arc::new(move |lease_id| {
                    if h.finalize_commit_maintenance_shutdown(lease_id) {
                        g.lock().unwrap().commit();
                        true
                    } else {
                        g.lock().unwrap().unlock();
                        false
                    }
                })
            },
            on_cancel_maintenance_shutdown: {
                let h = handle.clone();
                let g = Arc::clone(&gate);
                Arc::new(move |lease_id| {
                    if h.cancel_maintenance_shutdown(lease_id) {
                        g.lock().unwrap().unlock();
                    }
                })
            },
            on_query_maintenance_status: {
                let h = handle.clone();
                Arc::new(move |lease_id| h.query_maintenance_status(lease_id))
            },
            on_quit: {
                let q = Arc::clone(&quit_called);
                Arc::new(move || q.store(true, Ordering::SeqCst))
            },
            ..noop_callbacks()
        };

        // 1. Generic `EngineCommand::Shutdown` via `IpcRequest::Command` MUST be rejected (`Finding 9`)!
        let (resp_shut, _) = handle_ipc_request(
            &handle,
            &callbacks,
            &pending_tab,
            IpcRequest::Command {
                cmd: EngineCommand::Shutdown,
            },
        );
        assert!(matches!(resp_shut, IpcResponse::Error { .. }));

        // 2. Spawn fake engine responder for two sequential prepares with identical caller hint `1`.
        let h_bg = handle.clone();
        let worker = thread::spawn(move || {
            let mut cancel_count = 0usize;
            for _ in 0..2 {
                let EngineCommand::PrepareMaintenanceShutdown { seq, request_id } =
                    rx.recv_timeout(Duration::from_secs(2)).unwrap()
                else {
                    panic!("expected PrepareMaintenanceShutdown");
                };
                h_bg.set_maintenance_locked(true);
                assert!(h_bg.complete_maintenance_prepare(
                    seq,
                    request_id,
                    MaintenanceShutdownResponse::Accepted
                ));
                let next = rx.recv_timeout(Duration::from_secs(2)).unwrap();
                if matches!(next, EngineCommand::CancelMaintenanceShutdown { request_id: got } if got == request_id)
                {
                    cancel_count += 1;
                } else {
                    panic!("expected CancelMaintenanceShutdown for aborted commit, got {next:?}");
                }
            }
            cancel_count
        });

        let (prep1, _) = handle_ipc_request(
            &handle,
            &callbacks,
            &pending_tab,
            IpcRequest::PrepareMaintenanceShutdown {
                request_id: 1,
                target_dir: PathBuf::from("C:\\Wisp"),
                reason: "test".into(),
            },
        );
        let IpcResponse::MaintenanceShutdown {
            response: MaintenanceShutdownResponse::Accepted,
            lease_id: lease1,
            ..
        } = prep1
        else {
            panic!("expected Accepted prepare1");
        };
        assert_ne!(lease1, 0);

        // Commit begins reversibly (`PostWriteAction::QuitOnWriteSuccessOrCancel`) -> simulate write failure!
        let (commit1, post1) = handle_ipc_request(
            &handle,
            &callbacks,
            &pending_tab,
            IpcRequest::CommitMaintenanceShutdown { request_id: lease1 },
        );
        assert!(matches!(commit1, IpcResponse::Ok));
        assert!(matches!(post1, PostWriteAction::QuitOnWriteSuccessOrCancel(id) if id == lease1));
        assert_eq!(handle.query_maintenance_status(lease1), "committing");
        // Write/flush failure cancels `lease1`, unlocking handle & child gate without quitting!
        (callbacks.on_cancel_maintenance_shutdown)(lease1);
        assert!(!handle.is_maintenance_locked());
        assert!(!quit_called.load(Ordering::SeqCst));
        assert_eq!(handle.query_maintenance_status(lease1), "none");

        // Second prepare with identical caller hint `1` MUST get a DIFFERENT daemon-generated lease ID!
        let (prep2, _) = handle_ipc_request(
            &handle,
            &callbacks,
            &pending_tab,
            IpcRequest::PrepareMaintenanceShutdown {
                request_id: 1,
                target_dir: PathBuf::from("C:\\Wisp"),
                reason: "test2".into(),
            },
        );
        let IpcResponse::MaintenanceShutdown {
            response: MaintenanceShutdownResponse::Accepted,
            lease_id: lease2,
            ..
        } = prep2
        else {
            panic!("expected Accepted prepare2");
        };
        assert_ne!(lease2, 0);
        assert_ne!(
            lease1, lease2,
            "daemon lease IDs must never collide across requests"
        );
        (callbacks.on_cancel_maintenance_shutdown)(lease2);

        assert_eq!(worker.join().unwrap(), 2);
    }
}
