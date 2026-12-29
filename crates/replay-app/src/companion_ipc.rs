//! Loopback JSON companion IPC server (`wisp-ipc` protocol v1) running alongside the
//! background recorder daemon's internal TOML control listener.
//!
//! Exposes clip metadata (`<clip>.wisp.json` with QPC clock anchors), real-time event streaming
//! (`ClipSaved`, `GameSessionStarted/Ended`, `PlayheadTick`, `PrepareUpdate`, `ShutdownRequested`),
//! and generic extension manifest discovery (`%LOCALAPPDATA%\Wisp\extensions\<id>.json`) with
//! zero hardcoded proprietary references.

use std::collections::BTreeMap;
use std::fs;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, UNIX_EPOCH};

use replay_capture::query_qpc_timestamp;
use replay_core::{EngineCommand, EngineHandle, LibraryMetadata, ReplayTrigger};
use tracing::{debug, info, warn};
use wisp_ipc::{
    ClipClockMeta, ClipSidecar, ClipSummary, CompanionAction, CompanionEnvelopeReq, CompanionEvent,
    CompanionRequest, CompanionResponse, ErrorCode, InstallFlavor, PROTOCOL_VERSION,
    clip_sidecar_path, constant_time_eq, discover_extensions, read_json_frame, read_sidecar,
    write_json_frame,
};

/// Callback invoked when a companion asks Wisp to open or seek a clip in its player UI.
pub type CompanionOpenClipFn = Arc<dyn Fn(PathBuf, u64, bool) + Send + Sync>;

struct Subscriber {
    filter: Vec<String>,
    stream: TcpStream,
}

#[derive(Clone, Debug)]
struct ReadyCompanion {
    #[allow(dead_code)]
    client_version: String,
    pid: u32,
}

#[derive(Default)]
struct BusInner {
    subscribers: Vec<Subscriber>,
    ready_companions: BTreeMap<String, ReadyCompanion>,
}

/// Cloneable thread-safe event broker and ready-companion registry shared between the recorder
/// engine, maintenance lifecycle hooks, and the companion IPC server.
///
/// Publishing events is an O(1) lock check with zero serialization overhead when no companions
/// are subscribed.
#[derive(Clone, Default)]
pub struct CompanionEventBus {
    seq: Arc<AtomicU64>,
    inner: Arc<Mutex<BusInner>>,
}

impl CompanionEventBus {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Broadcast an event to all matching live subscribers, pruning any disconnected sockets.
    pub fn publish(&self, event: CompanionEvent) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.subscribers.is_empty() {
            return;
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let topic = event.topic_name();
        let frame = CompanionResponse::Event { seq, event };
        guard.subscribers.retain_mut(|sub| {
            let matches = sub.filter.is_empty() || sub.filter.iter().any(|f| f == topic);
            if !matches {
                return true;
            }
            write_json_frame(&mut sub.stream, &frame).is_ok()
        });
    }

    /// Register a healthy companion process (`ReportReady`) so maintenance updates can include
    /// it in coordinated graceful shutdown and PID tracking.
    pub fn register_ready(&self, client_id: String, client_version: String, pid: u32) {
        if client_id.trim().is_empty() || pid == 0 {
            return;
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.ready_companions.insert(
            client_id,
            ReadyCompanion {
                client_version,
                pid,
            },
        );
    }

    /// Check whether a companion with `extension_id` is currently registered as ready.
    #[must_use]
    pub fn is_companion_registered(&self, extension_id: &str) -> bool {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.ready_companions.contains_key(extension_id)
    }

    /// Return deduplicated OS PIDs of registered companions for coordinated upgrade shutdown.
    #[must_use]
    pub fn tracked_companion_pids(&self) -> Vec<u32> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut pids: Vec<u32> = guard.ready_companions.values().map(|c| c.pid).collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// Notify connected companions of Phase-1 maintenance update preparation.
    pub fn broadcast_prepare_update(&self, request_id: u64, reason: &str) {
        self.publish(CompanionEvent::PrepareUpdate {
            request_id,
            reason: reason.to_string(),
        });
    }

    /// Notify connected companions to exit cleanly before atomic binary replacement.
    pub fn broadcast_shutdown(&self, reason: &str) {
        self.publish(CompanionEvent::ShutdownRequested {
            reason: reason.to_string(),
        });
    }

    fn add_subscriber(&self, filter: Vec<String>, stream: TcpStream) {
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.subscribers.push(Subscriber { filter, stream });
    }
}

/// Default `%LOCALAPPDATA%\Wisp\extensions` directory for generic companion manifests.
#[must_use]
pub fn default_extensions_dir() -> PathBuf {
    if let Some(mut dir) = dirs::data_local_dir() {
        dir.push("Wisp");
        dir.push("extensions");
        return dir;
    }
    PathBuf::from("extensions")
}

/// Running loopback JSON companion server bound to `127.0.0.1:<ephemeral_port>`.
pub struct CompanionServerGuard {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl CompanionServerGuard {
    pub fn start(
        token: String,
        install_flavor: InstallFlavor,
        handle: EngineHandle,
        bus: CompanionEventBus,
        on_open_clip: Option<CompanionOpenClipFn>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("companion IPC bind failed: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("companion IPC local_addr failed: {e}"))?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let join = thread::Builder::new()
            .name("wisp-companion-ipc".into())
            .spawn(move || {
                debug!(port = addr.port(), "companion JSON IPC server listening");
                for stream_res in listener.incoming() {
                    if stop_bg.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream_res else {
                        continue;
                    };
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

                    let req: CompanionEnvelopeReq = match read_json_frame(&mut stream) {
                        Ok(r) => r,
                        Err(_) => continue,
                    };
                    if !constant_time_eq(req.token.as_bytes(), token.as_bytes()) {
                        let _ = write_json_frame(
                            &mut stream,
                            &CompanionResponse::Error {
                                code: ErrorCode::Unauthorized,
                                message: "unauthorized".into(),
                            },
                        );
                        continue;
                    }

                    if let CompanionRequest::SubscribeEvents { filter } = req.request {
                        if write_json_frame(
                            &mut stream,
                            &CompanionResponse::Subscribed {
                                protocol_version: PROTOCOL_VERSION,
                            },
                        )
                        .is_ok()
                        {
                            bus.add_subscriber(filter, stream);
                        }
                        continue;
                    }

                    let resp = handle_companion_request(
                        &handle,
                        &bus,
                        install_flavor,
                        on_open_clip.as_ref(),
                        req.request,
                    );
                    if let Err(err) = write_json_frame(&mut stream, &resp) {
                        warn!(error = %err, "failed to write companion IPC response");
                    }
                }
            })
            .map_err(|e| format!("failed to spawn companion IPC thread: {e}"))?;

        Ok(Self {
            addr,
            stop,
            join: Some(join),
        })
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

impl Drop for CompanionServerGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

fn handle_companion_request(
    handle: &EngineHandle,
    bus: &CompanionEventBus,
    install_flavor: InstallFlavor,
    on_open_clip: Option<&CompanionOpenClipFn>,
    req: CompanionRequest,
) -> CompanionResponse {
    match req {
        CompanionRequest::Hello {
            client_id,
            client_version,
            protocol_version,
            pid,
        } => {
            if protocol_version != 0 && protocol_version > PROTOCOL_VERSION {
                return CompanionResponse::Error {
                    code: ErrorCode::ProtocolMismatch,
                    message: format!(
                        "companion requested protocol v{protocol_version}, daemon supports v{PROTOCOL_VERSION}"
                    ),
                };
            }
            if let Some(pid) = pid
                && pid != 0
            {
                bus.register_ready(client_id, client_version, pid);
            }
            CompanionResponse::HelloAck {
                protocol_version: PROTOCOL_VERSION,
                app_version: replay_core::APP_VERSION.to_string(),
                install_flavor,
                pid: std::process::id(),
                capabilities: vec![
                    "clips".into(),
                    "sidecar-qpc".into(),
                    "events".into(),
                    "playhead".into(),
                    "extensions".into(),
                    "maintenance-lifecycle".into(),
                ],
            }
        }
        CompanionRequest::Ping => CompanionResponse::Pong {
            pid: std::process::id(),
            protocol_version: PROTOCOL_VERSION,
        },
        CompanionRequest::ReportReady {
            client_id,
            client_version,
            pid,
        } => {
            info!(
                client_id = %client_id,
                client_version = %client_version,
                pid,
                "registered ready companion extension"
            );
            bus.register_ready(client_id, client_version, pid);
            CompanionResponse::Ok
        }
        CompanionRequest::ListClips { limit, offset } => {
            let cfg = handle.config();
            let (clips, total) = scan_clips_for_ipc(&cfg.clips_dir, limit, offset);
            CompanionResponse::ClipList { clips, total }
        }
        CompanionRequest::GetClipMeta { clip_id_or_path } => {
            let cfg = handle.config();
            match resolve_clip_meta(&cfg.clips_dir, &clip_id_or_path) {
                Ok((clip_path, sidecar)) => CompanionResponse::ClipMeta {
                    clip_path,
                    sidecar: Box::new(sidecar),
                },
                Err(msg) => CompanionResponse::Error {
                    code: ErrorCode::NotFound,
                    message: msg,
                },
            }
        }
        CompanionRequest::SubscribeEvents { .. } => CompanionResponse::Error {
            code: ErrorCode::Internal,
            message: "subscribe-events handled out-of-band".into(),
        },
        CompanionRequest::OpenClipAt {
            clip_path,
            time_ms,
            autoplay,
        } => {
            if let Some(cb) = on_open_clip {
                cb(clip_path, time_ms, autoplay);
            }
            CompanionResponse::Ok
        }
        CompanionRequest::TriggerManualClip { duration_sec, tag } => {
            let cfg = handle.config();
            let pre_sec = duration_sec
                .map(|s| s.clamp(5, 1200) as u16)
                .unwrap_or_else(|| cfg.replay.lookback_secs.clamp(5, 1200));
            let qpc = query_qpc_timestamp().unwrap_or_default();
            let mut event_tags = Vec::new();
            if let Some(t) = tag.filter(|s| !s.trim().is_empty()) {
                event_tags.push(t);
            }
            let queued = handle
                .send(EngineCommand::TriggerSave(ReplayTrigger {
                    trigger_qpc_hns: qpc,
                    label: "companion".into(),
                    pre_sec,
                    post_sec: 0,
                    game: None,
                    game_exe: None,
                    game_mode: None,
                    map_name: None,
                    event_tags,
                    match_id: None,
                    round: None,
                    merge_key: None,
                    local_agent: None,
                }))
                .is_ok();
            CompanionResponse::ClipTriggered { queued }
        }
        CompanionRequest::PublishPlayhead {
            clip_id,
            clip_path,
            position_ms,
            playing,
        } => {
            bus.publish(CompanionEvent::PlayheadTick {
                clip_id,
                clip_path,
                position_ms,
                playing,
            });
            CompanionResponse::Ok
        }
        CompanionRequest::LaunchCompanion {
            extension_id,
            action,
            clip_path,
            clip_id,
            time_ms,
        } => match dispatch_or_spawn_companion(
            bus,
            &default_extensions_dir(),
            &extension_id,
            action,
            clip_path,
            clip_id,
            time_ms,
        ) {
            Ok(()) => CompanionResponse::Ok,
            Err((code, message)) => CompanionResponse::Error { code, message },
        },
    }
}

pub(crate) fn dispatch_companion_by_capability(
    bus: &CompanionEventBus,
    capability: &str,
    action: CompanionAction,
    clip_path: Option<PathBuf>,
    clip_id: Option<String>,
    time_ms: Option<u64>,
) {
    let ext_dir = default_extensions_dir();
    let extensions = discover_extensions(&ext_dir, PROTOCOL_VERSION);
    if let Some(ext) = extensions
        .into_iter()
        .find(|e| e.protocol_compatible && e.manifest.has_capability(capability))
    {
        let _ = dispatch_or_spawn_companion(
            bus,
            &ext_dir,
            &ext.manifest.id,
            action,
            clip_path,
            clip_id,
            time_ms,
        );
    }
}

pub(crate) fn dispatch_or_spawn_companion(
    bus: &CompanionEventBus,
    extensions_dir: &Path,
    extension_id: &str,
    action: CompanionAction,
    clip_path: Option<PathBuf>,
    clip_id: Option<String>,
    time_ms: Option<u64>,
) -> Result<(), (ErrorCode, String)> {
    // Always notify live subscribers first (handles already-running companions with <1ms latency).
    bus.publish(CompanionEvent::CompanionActionRequested {
        extension_id: extension_id.to_string(),
        action: action.clone(),
        clip_path: clip_path.clone(),
        clip_id: clip_id.clone(),
        time_ms,
    });
    if bus.is_companion_registered(extension_id) {
        return Ok(());
    }
    let extensions = discover_extensions(extensions_dir, PROTOCOL_VERSION);
    let Some(ext) = extensions
        .into_iter()
        .find(|e| e.manifest.id == extension_id)
    else {
        return Err((
            ErrorCode::NotFound,
            format!("extension '{extension_id}' is not installed"),
        ));
    };
    if !ext.protocol_compatible {
        return Err((
            ErrorCode::ProtocolMismatch,
            format!(
                "extension '{}' requires wisp-ipc protocol >= {} (daemon is v{})",
                ext.manifest.display_name, ext.manifest.min_protocol, PROTOCOL_VERSION
            ),
        ));
    }
    if !ext.manifest.executable_path.is_file() {
        return Err((
            ErrorCode::NotFound,
            format!(
                "extension executable '{}' is missing",
                ext.manifest.executable_path.display()
            ),
        ));
    }
    let mut cmd = Command::new(&ext.manifest.executable_path);
    cmd.args(&ext.manifest.default_args);
    cmd.arg("--ipc-action").arg(action.as_str());
    if let Some(ref p) = clip_path {
        cmd.arg("--clip-path").arg(p);
    }
    if let Some(ref id) = clip_id {
        cmd.arg("--clip-id").arg(id);
    }
    if let Some(ms) = time_ms {
        cmd.arg("--time-ms").arg(ms.to_string());
    }
    cmd.spawn().map_err(|e| {
        (
            ErrorCode::Internal,
            format!(
                "failed to launch extension '{}': {e}",
                ext.manifest.display_name
            ),
        )
    })?;
    Ok(())
}

fn scan_clips_for_ipc(
    clips_dir: &Path,
    limit: Option<usize>,
    offset: Option<usize>,
) -> (Vec<ClipSummary>, usize) {
    let Ok(entries) = fs::read_dir(clips_dir) else {
        return (Vec::new(), 0);
    };
    let lib_meta = LibraryMetadata::try_load(clips_dir).unwrap_or_default();
    let mut items: Vec<(i64, ClipSummary)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_mp4 = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
        if !is_mp4 {
            continue;
        }
        let Some(filename) = path.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };
        let clip_id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| filename.clone());
        let meta = entry.metadata().ok();
        let size_bytes = meta.as_ref().map_or(0, fs::Metadata::len);
        let mtime_ms = meta
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64);

        let sidecar_path = clip_sidecar_path(&path);
        let sidecar = sidecar_path
            .is_file()
            .then(|| read_sidecar(&sidecar_path).ok())
            .flatten();
        let lib_clip = lib_meta.clips.get(&filename);

        let recorded_utc_ms = sidecar
            .as_ref()
            .and_then(|s| s.recorded_utc_ms.or(s.clock.clip_start_unix_ms))
            .or_else(|| lib_clip.and_then(|c| c.clip_start_unix_ms))
            .or(mtime_ms);
        let duration_ms = sidecar.as_ref().map_or(0, |s| s.duration_ms);
        let game = sidecar
            .as_ref()
            .and_then(|s| s.game.clone())
            .or_else(|| lib_clip.and_then(|c| c.game.clone()));
        let tags = sidecar
            .as_ref()
            .map(|s| s.tags.clone())
            .filter(|t| !t.is_empty())
            .or_else(|| lib_clip.map(|c| c.tags.clone()))
            .unwrap_or_default();

        items.push((
            recorded_utc_ms.unwrap_or(0),
            ClipSummary {
                clip_id,
                filename,
                clip_path: path,
                sidecar_path: sidecar.as_ref().map(|_| sidecar_path),
                game,
                recorded_utc_ms,
                duration_ms,
                size_bytes,
                tags,
            },
        ));
    }

    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.filename.cmp(&b.1.filename)));
    let total = items.len();
    let start = offset.unwrap_or(0).min(total);
    let end = match limit {
        Some(lim) => start.saturating_add(lim).min(total),
        None => total,
    };
    let page = items
        .into_iter()
        .skip(start)
        .take(end - start)
        .map(|(_, s)| s)
        .collect();
    (page, total)
}

fn resolve_clip_meta(
    clips_dir: &Path,
    clip_id_or_path: &str,
) -> Result<(PathBuf, ClipSidecar), String> {
    let candidate = PathBuf::from(clip_id_or_path);
    let clip_path = if candidate.is_absolute() && candidate.is_file() {
        candidate
    } else {
        // Reject path traversal when resolving by clip ID / filename inside `clips_dir`.
        if clip_id_or_path.contains("..")
            || clip_id_or_path.contains('/')
            || clip_id_or_path.contains('\\')
        {
            return Err("invalid clip identifier".into());
        }
        let direct = clips_dir.join(clip_id_or_path);
        if direct.is_file() {
            direct
        } else {
            let with_mp4 = clips_dir.join(format!("{clip_id_or_path}.mp4"));
            if with_mp4.is_file() {
                with_mp4
            } else {
                return Err(format!("clip '{clip_id_or_path}' not found"));
            }
        }
    };

    let sidecar_path = clip_sidecar_path(&clip_path);
    if sidecar_path.is_file()
        && let Ok(sidecar) = read_sidecar(&sidecar_path)
    {
        return Ok((clip_path, sidecar));
    }

    // Synthesize a minimal open sidecar for legacy clips saved before `<clip>.wisp.json`.
    let filename = clip_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let clip_id = clip_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| filename.clone());
    let size_bytes = fs::metadata(&clip_path).ok().map(|m| m.len());
    let lib_meta = clip_path
        .parent()
        .and_then(|dir| LibraryMetadata::try_load(dir).ok())
        .unwrap_or_default();
    let lib_clip = lib_meta.clips.get(&filename);

    let sidecar = ClipSidecar {
        clip_id,
        filename,
        game: lib_clip.and_then(|c| c.game.clone()),
        game_mode: lib_clip.and_then(|c| c.game_mode.clone()),
        map_name: lib_clip.and_then(|c| c.map_name.clone()),
        recorded_utc_ms: lib_clip.and_then(|c| c.clip_start_unix_ms),
        size_bytes,
        tags: lib_clip.map(|c| c.tags.clone()).unwrap_or_default(),
        match_id: lib_clip.and_then(|c| c.match_id.clone()),
        round: lib_clip.and_then(|c| c.round),
        local_agent: lib_clip.and_then(|c| c.local_agent.clone()),
        clock: ClipClockMeta {
            clip_start_unix_ms: lib_clip.and_then(|c| c.clip_start_unix_ms),
            ..ClipClockMeta::default()
        },
        ..ClipSidecar::default()
    };
    Ok((clip_path, sidecar))
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_core::{AppConfig, EngineStatus};
    use std::sync::mpsc;
    use std::time::SystemTime;
    use wisp_ipc::{CompanionClient, write_sidecar_atomic};

    fn test_handle(clips_dir: PathBuf) -> EngineHandle {
        let cfg = AppConfig {
            clips_dir,
            ..AppConfig::default()
        };
        let (tx, _rx) = mpsc::sync_channel(8);
        let status = Arc::new(Mutex::new(EngineStatus::default()));
        let config = Arc::new(Mutex::new(cfg));
        EngineHandle::new(tx, status, config)
    }

    fn unique_tmp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "wisp_companion_ipc_{tag}_{}_{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn companion_server_serves_clips_events_and_tracks_ready_pids() {
        let dir = unique_tmp_dir("e2e");
        let clip_path = dir.join("match_01.mp4");
        fs::write(&clip_path, b"fake-mp4-bytes").unwrap();
        let sidecar = ClipSidecar {
            clip_id: "match_01".into(),
            filename: "match_01.mp4".into(),
            duration_ms: 20_000,
            clock: ClipClockMeta {
                clip_start_qpc: Some(42_000_000),
                qpc_freq: Some(10_000_000),
                clip_start_unix_ms: Some(1_765_000_000_000),
                fps_nom: Some(60),
                vfr_drop_flag: Some(false),
                resolution: Some([1920, 1080]),
            },
            ..ClipSidecar::default()
        };
        write_sidecar_atomic(&clip_sidecar_path(&clip_path), &sidecar).unwrap();

        let bus = CompanionEventBus::new();
        let handle = test_handle(dir.clone());
        let token = "0123456789abcdef0123456789abcdef".to_string();
        let mut server = CompanionServerGuard::start(
            token.clone(),
            InstallFlavor::Oss,
            handle,
            bus.clone(),
            None,
        )
        .expect("start companion server");

        // Reject wrong bearer token cleanly.
        let bad_client = CompanionClient::new(server.port(), "wrong-token".into());
        assert!(bad_client.ping().is_err());

        let client = CompanionClient::new(server.port(), token);
        let hello = client.hello("example-companion", "0.2.0").expect("hello");
        assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
        assert_eq!(hello.install_flavor, InstallFlavor::Oss);

        client
            .report_ready("example-companion", "0.2.0")
            .expect("report ready");
        assert!(bus.tracked_companion_pids().contains(&std::process::id()));

        let (clips, total) = client.list_clips(Some(10), Some(0)).expect("list clips");
        assert_eq!(total, 1);
        assert_eq!(clips[0].clip_id, "match_01");

        let (resolved, meta) = client.get_clip_meta("match_01").expect("get clip meta");
        assert_eq!(resolved, clip_path);
        assert_eq!(meta.clock.clip_start_qpc, Some(42_000_000));
        assert_eq!(meta.clock.resolution, Some([1920, 1080]));

        let mut events = client
            .subscribe_events(vec!["playhead-tick".into(), "shutdown-requested".into()])
            .expect("subscribe");
        events
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        client
            .publish_playhead("match_01", clip_path.clone(), 4_500, true)
            .expect("publish playhead");
        let (_, ev1) = events.next_event().expect("playhead event");
        assert_eq!(ev1.topic_name(), "playhead-tick");

        bus.broadcast_shutdown("upgrade");
        let (_, ev2) = events.next_event().expect("shutdown event");
        assert_eq!(ev2.topic_name(), "shutdown-requested");

        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }
}
