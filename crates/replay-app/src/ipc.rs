//! Zero-dependency loopback IPC connecting the ultra-lightweight resident background recorder
//! daemon (zero OpenGL / zero `eframe`) to the on-demand Settings & Clips desktop app window.
//!
//! Uses length-prefixed UTF-8 TOML frames over `127.0.0.1:<ephemeral_port>` authenticated by a
//! per-session random 128-bit token persisted in `%APPDATA%\Wisp\daemon.ipc`.
//! Closing the Settings & Clips window terminates the UI child process completely, immediately
//! returning 100% of D3D11/UI/thumbnail RAM back to Windows.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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

/// On-disk rendezvous file written by the background daemon so the on-demand Settings & Clips
/// window, native maintenance helper, and external companion extensions can connect securely.
pub use wisp_ipc::DaemonEndpointFile as IpcEndpointFile;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct IpcEnvelopeReq {
    token: String,
    request: IpcRequest,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum IpcRequest {
    GetSnapshot,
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

fn write_frame<T: Serialize>(stream: &mut TcpStream, msg: &T) -> Result<(), String> {
    let payload = toml::to_string(msg).map_err(|e| format!("ipc encode: {e}"))?;
    let bytes = payload.as_bytes();
    if bytes.len() > MAX_FRAME_BYTES {
        return Err("ipc frame too large".into());
    }
    let len_hdr = (bytes.len() as u32).to_le_bytes();
    stream
        .write_all(&len_hdr)
        .and_then(|()| stream.write_all(bytes))
        .map_err(|e| format!("ipc write: {e}"))
}

fn read_frame<T: for<'de> Deserialize<'de>>(stream: &mut TcpStream) -> Result<T, String> {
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
    let text = String::from_utf8(buf).map_err(|e| format!("ipc utf8: {e}"))?;
    toml::from_str(&text).map_err(|e| format!("ipc decode: {e}"))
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
    endpoint_path: PathBuf,
    stop: Arc<AtomicBool>,
    pending_switch_tab: Arc<Mutex<Option<String>>>,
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

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let pending_switch_tab: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let tab_bg = Arc::clone(&pending_switch_tab);

        info!(
            port = addr.port(),
            companion_port,
            protocol_version = PROTOCOL_VERSION,
            "started local IPC daemon bridge"
        );

        let join = thread::Builder::new()
            .name("ipc-daemon".into())
            .spawn(move || {
                let _ = listener.set_nonblocking(false);
                for incoming in listener.incoming() {
                    if stop_bg.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = incoming else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let req: IpcEnvelopeReq = match read_frame(&mut stream) {
                        Ok(r) => r,
                        Err(_) => continue,
                    };
                    if !wisp_install_common::manifest::constant_time_eq(
                        req.token.as_bytes(),
                        token.as_bytes(),
                    ) {
                        if let Err(err) = write_frame(
                            &mut stream,
                            &IpcResponse::Error {
                                message: "unauthorized".into(),
                            },
                        ) {
                            warn!(error = %err, "failed to send unauthorized IPC response");
                        }
                        continue;
                    }
                    let (resp, post_action) =
                        handle_ipc_request(&handle, &callbacks, &tab_bg, req.request);
                    let write_res = write_frame(&mut stream, &resp)
                        .and_then(|()| stream.flush().map_err(|e| format!("ipc flush: {e}")));
                    let write_ok = match write_res {
                        Ok(()) => true,
                        Err(err) => {
                            warn!(error = %err, "failed to send IPC response");
                            false
                        }
                    };
                    drop(stream);
                    match post_action {
                        PostWriteAction::None => {}
                        PostWriteAction::CancelOnWriteFailure(req_id) => {
                            if !write_ok {
                                warn!(
                                    request_id = req_id,
                                    "failed delivering PrepareMaintenanceShutdown response; cancelling lease"
                                );
                                (callbacks.on_cancel_maintenance_shutdown)(req_id);
                            }
                        }
                        PostWriteAction::QuitOnWriteSuccessOrCancel(lease_id) => {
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
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn IPC server thread: {e}"))?;

        Ok(Self {
            addr,
            endpoint_path,
            stop,
            pending_switch_tab,
            companion: Some(companion),
            join: Some(join),
        })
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
        let _ = fs::remove_file(&self.endpoint_path);
    }
}

impl Drop for IpcServerGuard {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

enum PostWriteAction {
    None,
    CancelOnWriteFailure(u64),
    QuitOnWriteSuccessOrCancel(u64),
}

fn handle_ipc_request(
    handle: &EngineHandle,
    callbacks: &IpcServerCallbacks,
    pending_switch_tab: &Arc<Mutex<Option<String>>>,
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

/// Parsed daemon snapshot returned by [`IpcClient::snapshot`].
pub struct IpcSnapshot {
    pub status: EngineStatus,
    pub config: AppConfig,
    pub updater: UpdaterStatusSnapshot,
    pub telemetry: replay_core::TelemetryStatusSnapshot,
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
        let _ = client.snapshot()?;
        Ok(client)
    }

    pub fn call(&self, request: IpcRequest) -> Result<IpcResponse, String> {
        let mut stream = TcpStream::connect_timeout(&self.addr, Duration::from_millis(400))
            .map_err(|e| format!("IPC connect failed: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        write_frame(
            &mut stream,
            &IpcEnvelopeReq {
                token: self.token.clone(),
                request,
            },
        )?;
        read_frame(&mut stream)
    }

    pub fn snapshot(&self) -> Result<IpcSnapshot, String> {
        match self.call(IpcRequest::GetSnapshot)? {
            IpcResponse::Snapshot {
                status,
                config,
                updater,
                telemetry,
                quit_requested,
                switch_tab,
            } => Ok(IpcSnapshot {
                status: *status,
                config: *config,
                updater: *updater,
                telemetry: *telemetry,
                quit_requested,
                switch_tab,
            }),
            IpcResponse::Error { message } => Err(message),
            IpcResponse::Ok
            | IpcResponse::Pong { .. }
            | IpcResponse::MaintenanceShutdown { .. }
            | IpcResponse::MaintenanceStatus { .. } => {
                Err("unexpected response for GetSnapshot".into())
            }
        }
    }

    pub fn send_command(&self, cmd: EngineCommand) -> Result<(), String> {
        match self.call(IpcRequest::Command { cmd })? {
            IpcResponse::Ok | IpcResponse::Snapshot { .. } => Ok(()),
            IpcResponse::Pong { .. }
            | IpcResponse::MaintenanceShutdown { .. }
            | IpcResponse::MaintenanceStatus { .. } => {
                Err("unexpected response for Command".into())
            }
            IpcResponse::Error { message } => Err(message),
        }
    }
}

/// Runs inside the on-demand Settings & Clips App Window process to mirror live daemon status
/// & config into a local [`EngineHandle`] and forward UI commands back to the daemon over IPC.
pub struct IpcClientBridge {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl IpcClientBridge {
    pub fn spawn(
        client: IpcClient,
        requested_tab_slot: Arc<Mutex<Option<String>>>,
        poll_interval_ms: Arc<AtomicU32>,
    ) -> Result<(EngineHandle, Self), String> {
        let init = client.snapshot()?;
        let (tx, rx) = mpsc::sync_channel::<EngineCommand>(replay_core::ENGINE_COMMAND_QUEUE_CAP);
        let status = Arc::new(Mutex::new(init.status));
        let config = Arc::new(Mutex::new(init.config));
        let handle = EngineHandle::new(tx, Arc::clone(&status), Arc::clone(&config));
        handle.set_updater(init.updater);
        handle.set_telemetry(init.telemetry);

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle_bg = handle.clone();
        let status_bg = Arc::clone(&status);
        let config_bg = Arc::clone(&config);

        let join = thread::Builder::new()
            .name("ipc-ui-bridge".into())
            .spawn(move || {
                let mut consecutive_errors = 0_u32;
                let dispatch_cmd = |cmd: EngineCommand| -> bool {
                    if matches!(cmd, EngineCommand::Shutdown) {
                        stop_bg.store(true, Ordering::SeqCst);
                        return true;
                    }
                    if let EngineCommand::ApplyConfig(ref boxed) = cmd {
                        *config_bg
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) = (**boxed).clone();
                    }
                    if let Err(err) = client.send_command(cmd) {
                        warn!(error = %err, "IPC command send failed");
                    }
                    false
                };
                while !stop_bg.load(Ordering::SeqCst) {
                    // Drain any outgoing UI commands immediately.
                    let mut had_cmd = false;
                    while let Ok(cmd) = rx.try_recv() {
                        had_cmd = true;
                        if dispatch_cmd(cmd) {
                            break;
                        }
                    }
                    if stop_bg.load(Ordering::SeqCst) {
                        break;
                    }

                    match client.snapshot() {
                        Ok(IpcSnapshot {
                            status: st,
                            config: cfg,
                            updater: upd,
                            telemetry: tel,
                            quit_requested: quit_req,
                            switch_tab,
                        }) => {
                            consecutive_errors = 0;
                            let updater_busy = upd.is_busy();
                            let updater_changed = handle_bg.updater() != upd;
                            if updater_changed {
                                handle_bg.set_updater(upd);
                            }
                            let telemetry_changed = handle_bg.telemetry() != tel;
                            if telemetry_changed {
                                handle_bg.set_telemetry(tel);
                            }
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
                            *config_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = cfg;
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
                    if !had_cmd
                        && let Ok(cmd) = rx.recv_timeout(Duration::from_millis(wait_ms))
                        && dispatch_cmd(cmd)
                    {
                        break;
                    }
                }
            })
            .map_err(|e| format!("failed to spawn IPC bridge thread: {e}"))?;

        Ok((
            handle,
            Self {
                stop,
                join: Some(join),
            },
        ))
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(j) = self.join.take() {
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
    fn ipc_command_dispatch_never_blocks_when_engine_queue_is_saturated() {
        let (tx, _rx) = mpsc::sync_channel::<EngineCommand>(2);
        let handle = EngineHandle::new(
            tx,
            Arc::new(Mutex::new(EngineStatus::default())),
            Arc::new(Mutex::new(AppConfig::default())),
        );
        let switch_tab = Arc::new(Mutex::new(None));
        let callbacks = IpcServerCallbacks {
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
        };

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
            on_show_toast: Arc::new(|_| {}),
            on_sync_toast_settings: Arc::new(|_, _, _, _, _| {}),
            on_show_minimal_hud: Arc::new(|| {}),
            on_set_capture_excluded: Arc::new(|_| {}),
            on_launch_companion: Arc::new(|_, _, _, _| {}),
            on_check_updates: Arc::new(|_| {}),
            on_start_update_download: Arc::new(|| Ok(())),
            on_cancel_update_download: Arc::new(|| {}),
            on_telemetry_action: Arc::new(|_| {}),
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
