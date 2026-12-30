//! Loopback JSON companion IPC server (`wisp-ipc` protocol v1) running alongside the
//! background recorder daemon's internal TOML control listener.
//!
//! Exposes clip metadata (`<clip>.wisp.json` with QPC clock anchors), real-time event streaming
//! (`ClipSaved`, `GameSessionStarted/Ended`, `PlayheadTick`, `PrepareUpdate`, `ShutdownRequested`),
//! and generic extension manifest discovery (`%LOCALAPPDATA%\Wisp\extensions\<id>.json`) with
//! zero hardcoded proprietary references.

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufReader, ErrorKind, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

use replay_capture::query_qpc_timestamp;
use replay_core::{EngineCommand, EngineHandle, LibraryMetadata, ReplayTrigger};
use tracing::{debug, info, warn};
use wisp_ipc::{
    ClipClockMeta, ClipSidecar, ClipSummary, CompanionAction, CompanionEnvelopeReq, CompanionEvent,
    CompanionRequest, CompanionResponse, ErrorCode, InstallFlavor, IpcError, PROTOCOL_VERSION,
    constant_time_eq, discover_extensions, encode_json_frame, find_clip_sidecar_path,
    read_json_frame, read_sidecar, write_json_frame,
};

/// Callback invoked when a companion asks Wisp to open or seek a clip in its player UI.
pub type CompanionOpenClipFn = Arc<dyn Fn(PathBuf, u64, bool) + Send + Sync>;

/// Per-subscriber bounded channel capacity (frame count). Paired with
/// `DEFAULT_SUBSCRIBER_QUEUE_MAX_BYTES`, this absorbs dense bursts of small playhead ticks for
/// healthy subscribers while strictly bounding memory and disconnecting genuinely stalled peers
/// without ever blocking `publish()`.
const DEFAULT_SUBSCRIBER_QUEUE_CAPACITY: usize = 16_384;

/// Per-subscriber bounded byte budget (2 MiB, matching `MAX_FRAME_BYTES`) so large payloads
/// (e.g. `ClipSaved`) cannot grow unboundedly in RAM and stalled peers are pruned promptly.
const DEFAULT_SUBSCRIBER_QUEUE_MAX_BYTES: usize = 2 * 1024 * 1024;

/// Bounded socket write timeout for subscriber writer threads.
const SUBSCRIBER_WRITE_TIMEOUT: Duration = Duration::from_millis(500);

/// Maximum coalesced bytes written in a single syscall when a subscriber queue already has a burst.
const SUBSCRIBER_BATCH_MAX_BYTES: usize = 64 * 1024;

/// Maximum grace period during bus shutdown for healthy subscribers to drain queued lifecycle
/// frames (`PrepareUpdate` / `ShutdownRequested`) before forcibly closing stalled sockets.
const SUBSCRIBER_SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);

/// Idle read timeout for persistent authenticated RPC connections.
const RPC_IDLE_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Write timeout for RPC responses.
const RPC_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Buffered reader capacity per persistent RPC connection.
const RPC_READ_BUF_BYTES: usize = 8 * 1024;

/// Hard cap on concurrent RPC connections so a misbehaving local process cannot spawn unbounded threads.
const MAX_CONCURRENT_RPC_CONNS: usize = 64;

struct Subscriber {
    filter: Vec<String>,
    tx: Option<SyncSender<Arc<[u8]>>>,
    queued_bytes: Arc<AtomicUsize>,
    shutdown_stream: Option<TcpStream>,
    finished: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Subscriber {
    fn matches_topic(&self, topic: &str) -> bool {
        self.filter.is_empty() || self.filter.iter().any(|f| f == topic)
    }
}

struct RetiredWriter {
    shutdown_stream: Option<TcpStream>,
    finished: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

#[derive(Clone, Debug)]
struct ReadyCompanion {
    #[allow(dead_code)]
    client_version: String,
    pid: u32,
}

struct BusInner {
    subscribers: Vec<Subscriber>,
    retired_writers: Vec<RetiredWriter>,
    ready_companions: BTreeMap<String, ReadyCompanion>,
    queue_capacity: usize,
    queue_max_bytes: usize,
}

struct BusState {
    seq: AtomicU64,
    inner: Mutex<BusInner>,
    writer_done_mu: Mutex<()>,
    writer_done_cv: Condvar,
}

impl BusState {
    fn new(queue_capacity: usize, queue_max_bytes: usize) -> Self {
        Self {
            seq: AtomicU64::new(0),
            inner: Mutex::new(BusInner {
                subscribers: Vec::new(),
                retired_writers: Vec::new(),
                ready_companions: BTreeMap::new(),
                queue_capacity: queue_capacity.max(1),
                queue_max_bytes: queue_max_bytes.max(1024),
            }),
            writer_done_mu: Mutex::new(()),
            writer_done_cv: Condvar::new(),
        }
    }

    fn take_finished_retired(guard: &mut BusInner) -> Vec<JoinHandle<()>> {
        let mut finished_joins = Vec::new();
        let mut idx = 0;
        while idx < guard.retired_writers.len() {
            if guard.retired_writers[idx].finished.load(Ordering::Acquire) {
                let mut retired = guard.retired_writers.swap_remove(idx);
                if let Some(join) = retired.join.take() {
                    finished_joins.push(join);
                }
            } else {
                idx += 1;
            }
        }
        finished_joins
    }

    fn shutdown_subscribers(&self) {
        let (active, retired) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let active = std::mem::take(&mut guard.subscribers);
            let retired = std::mem::take(&mut guard.retired_writers);
            (active, retired)
        };

        if active.is_empty() && retired.is_empty() {
            return;
        }

        // Drop all SyncSenders first so healthy subscriber writer threads drain queued frames
        // (including `PrepareUpdate` and `ShutdownRequested`) cleanly before closing the socket.
        let mut pending: Vec<RetiredWriter> = Vec::with_capacity(active.len() + retired.len());
        for mut sub in active {
            drop(sub.tx.take());
            pending.push(RetiredWriter {
                shutdown_stream: sub.shutdown_stream.take(),
                finished: sub.finished,
                join: sub.join.take(),
            });
        }
        for writer in retired {
            if let Some(ref stream) = writer.shutdown_stream {
                let _ = stream.shutdown(Shutdown::Both);
            }
            pending.push(writer);
        }

        let deadline = Instant::now() + SUBSCRIBER_SHUTDOWN_DRAIN_TIMEOUT;
        {
            let mut wait_guard = self
                .writer_done_mu
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            while !pending.iter().all(|w| w.finished.load(Ordering::Acquire)) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next_guard, _) = self
                    .writer_done_cv
                    .wait_timeout(wait_guard, remaining)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                wait_guard = next_guard;
            }
        }

        // Forcibly unblock any stalled subscriber writer sockets that did not drain in time.
        for writer in &pending {
            if !writer.finished.load(Ordering::Acquire)
                && let Some(ref stream) = writer.shutdown_stream
            {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }

        for mut writer in pending {
            if let Some(join) = writer.join.take() {
                let _ = join.join();
            }
        }
    }
}

impl Drop for BusState {
    fn drop(&mut self) {
        self.shutdown_subscribers();
    }
}

fn subscriber_writer_loop(
    mut stream: TcpStream,
    initial_ack_frame: Vec<u8>,
    rx: Receiver<Arc<[u8]>>,
    queued_bytes: Arc<AtomicUsize>,
    finished: Arc<AtomicBool>,
    state: Arc<BusState>,
) {
    struct FinishGuard {
        finished: Arc<AtomicBool>,
        state: Arc<BusState>,
    }

    impl Drop for FinishGuard {
        fn drop(&mut self) {
            self.finished.store(true, Ordering::Release);
            {
                let _guard = self
                    .state
                    .writer_done_mu
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            self.state.writer_done_cv.notify_all();
        }
    }

    let _finish_guard = FinishGuard { finished, state };

    // Always transmit `Subscribed` before any queued event frames. Because the subscriber was
    // already registered in `BusInner` before this thread started, no event published after the
    // client receives `Subscribed` can ever be missed.
    if stream.write_all(&initial_ack_frame).is_err() || stream.flush().is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        return;
    }

    let mut batch: Vec<u8> = Vec::new();

    while let Ok(first) = rx.recv() {
        queued_bytes.fetch_sub(first.len(), Ordering::AcqRel);
        // Write single frames immediately (zero extra copy, zero coalescing delay).
        // When a burst is already queued, coalesce consecutive frames up to 64 KiB into one syscall.
        match rx.try_recv() {
            Err(TryRecvError::Empty) => {
                if stream.write_all(&first).is_err() {
                    break;
                }
            }
            Err(TryRecvError::Disconnected) => {
                let _ = stream.write_all(&first);
                break;
            }
            Ok(second) => {
                queued_bytes.fetch_sub(second.len(), Ordering::AcqRel);
                batch.clear();
                batch.extend_from_slice(&first);
                batch.extend_from_slice(&second);
                let mut disconnected = false;
                while batch.len() < SUBSCRIBER_BATCH_MAX_BYTES {
                    match rx.try_recv() {
                        Ok(next) => {
                            queued_bytes.fetch_sub(next.len(), Ordering::AcqRel);
                            batch.extend_from_slice(&next);
                        }
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            disconnected = true;
                            break;
                        }
                    }
                }
                if stream.write_all(&batch).is_err() {
                    break;
                }
                if disconnected {
                    break;
                }
            }
        }
    }

    let _ = stream.flush();
    let _ = stream.shutdown(Shutdown::Both);
}

/// Cloneable thread-safe event broker and ready-companion registry shared between the recorder
/// engine, maintenance lifecycle hooks, and the companion IPC server.
///
/// Publishing events is an O(1) lock check with zero serialization overhead when no matching
/// companions are subscribed. When subscribers are present, the JSON length-prefixed frame is
/// encoded once into an `Arc<[u8]>` and enqueued non-blockingly (`try_send`) to per-subscriber
/// bounded writer threads, immediately disconnecting any stalled or dead subscriber without ever
/// blocking the caller.
#[derive(Clone)]
pub struct CompanionEventBus {
    state: Arc<BusState>,
}

impl Default for CompanionEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl CompanionEventBus {
    #[must_use]
    pub fn new() -> Self {
        Self::with_subscriber_limits(
            DEFAULT_SUBSCRIBER_QUEUE_CAPACITY,
            DEFAULT_SUBSCRIBER_QUEUE_MAX_BYTES,
        )
    }

    #[must_use]
    pub(crate) fn with_subscriber_limits(queue_capacity: usize, queue_max_bytes: usize) -> Self {
        Self {
            state: Arc::new(BusState::new(queue_capacity, queue_max_bytes)),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn subscriber_count(&self) -> usize {
        self.state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .subscribers
            .len()
    }

    /// Broadcast an event non-blockingly to all matching live subscribers, serializing the frame
    /// once and immediately pruning any stalled or disconnected subscribers.
    pub fn publish(&self, event: CompanionEvent) {
        let mut streams_to_abort: Vec<TcpStream> = Vec::new();
        let finished_joins: Vec<JoinHandle<()>>;

        {
            let mut guard = self
                .state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            finished_joins = BusState::take_finished_retired(&mut guard);

            if guard.subscribers.is_empty() {
                drop(guard);
                for join in finished_joins {
                    let _ = join.join();
                }
                return;
            }

            let topic = event.topic_name();
            if !guard.subscribers.iter().any(|s| s.matches_topic(topic)) {
                drop(guard);
                for join in finished_joins {
                    let _ = join.join();
                }
                return;
            }

            let seq = self.state.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let frame = CompanionResponse::Event { seq, event };
            let encoded: Arc<[u8]> = match encode_json_frame(&frame) {
                Ok(bytes) => Arc::from(bytes),
                Err(err) => {
                    warn!(error = %err, "failed to encode companion event frame");
                    drop(guard);
                    for join in finished_joins {
                        let _ = join.join();
                    }
                    return;
                }
            };

            let queue_max_bytes = guard.queue_max_bytes;
            let frame_len = encoded.len();
            let mut pruned: Vec<RetiredWriter> = Vec::new();
            let mut idx = 0;
            while idx < guard.subscribers.len() {
                if !guard.subscribers[idx].matches_topic(topic) {
                    idx += 1;
                    continue;
                }
                let sub_ref = &guard.subscribers[idx];
                let prev_bytes = sub_ref.queued_bytes.fetch_add(frame_len, Ordering::AcqRel);
                let send_res = if prev_bytes.saturating_add(frame_len) > queue_max_bytes {
                    sub_ref.queued_bytes.fetch_sub(frame_len, Ordering::AcqRel);
                    Err(TrySendError::Full(()))
                } else {
                    match sub_ref.tx.as_ref() {
                        Some(tx) => match tx.try_send(Arc::clone(&encoded)) {
                            Ok(()) => Ok(()),
                            Err(TrySendError::Full(_)) => {
                                sub_ref.queued_bytes.fetch_sub(frame_len, Ordering::AcqRel);
                                Err(TrySendError::Full(()))
                            }
                            Err(TrySendError::Disconnected(_)) => {
                                sub_ref.queued_bytes.fetch_sub(frame_len, Ordering::AcqRel);
                                Err(TrySendError::Disconnected(()))
                            }
                        },
                        None => {
                            sub_ref.queued_bytes.fetch_sub(frame_len, Ordering::AcqRel);
                            Err(TrySendError::Disconnected(()))
                        }
                    }
                };
                match send_res {
                    Ok(()) => {
                        idx += 1;
                    }
                    Err(err) => {
                        if matches!(err, TrySendError::Full(())) {
                            debug!(
                                topic,
                                "disconnecting stalled companion subscriber after queue overflow"
                            );
                        }
                        let mut sub = guard.subscribers.remove(idx);
                        drop(sub.tx.take());
                        if let Some(stream) = sub.shutdown_stream.take() {
                            streams_to_abort.push(stream);
                        }
                        pruned.push(RetiredWriter {
                            shutdown_stream: None,
                            finished: sub.finished,
                            join: sub.join.take(),
                        });
                    }
                }
            }
            guard.retired_writers.extend(pruned);
        }

        // Abort stalled sockets and reap already-exited writer threads outside the mutex.
        for stream in streams_to_abort {
            let _ = stream.shutdown(Shutdown::Both);
        }
        for join in finished_joins {
            let _ = join.join();
        }
    }

    /// Register a healthy companion process (`ReportReady`) so maintenance updates can include
    /// it in coordinated graceful shutdown and PID tracking.
    pub fn register_ready(&self, client_id: String, client_version: String, pid: u32) {
        if client_id.trim().is_empty() || pid == 0 {
            return;
        }
        let mut guard = self
            .state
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
            .state
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.ready_companions.contains_key(extension_id)
    }

    /// Return deduplicated OS PIDs of registered companions for coordinated upgrade shutdown.
    #[must_use]
    pub fn tracked_companion_pids(&self) -> Vec<u32> {
        let guard = self
            .state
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

    /// Drain queued frames for healthy subscribers, close all subscriber streams, and join
    /// every subscriber writer thread cleanly.
    pub fn shutdown(&self) {
        self.state.shutdown_subscribers();
    }

    fn add_subscriber(&self, filter: Vec<String>, stream: TcpStream, initial_ack_frame: Vec<u8>) {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(Some(SUBSCRIBER_WRITE_TIMEOUT));

        let Ok(shutdown_stream) = stream.try_clone() else {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        };

        let queue_capacity = {
            let guard = self
                .state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.queue_capacity
        };
        let (tx, rx) = mpsc::sync_channel::<Arc<[u8]>>(queue_capacity);
        let queued_bytes = Arc::new(AtomicUsize::new(0));
        let queued_bytes_bg = Arc::clone(&queued_bytes);
        let finished = Arc::new(AtomicBool::new(false));
        let finished_bg = Arc::clone(&finished);
        let state_bg = Arc::clone(&self.state);

        // Register the subscriber BEFORE spawning the writer thread that sends `Subscribed`, so
        // by the time the client's `subscribe_events()` returns, it is guaranteed to receive every
        // subsequently published event without missing an early publish.
        let finished_joins = {
            let mut guard = self
                .state
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let joins = BusState::take_finished_retired(&mut guard);
            let join = match thread::Builder::new()
                .name("wisp-companion-sub".into())
                .spawn(move || {
                    subscriber_writer_loop(
                        stream,
                        initial_ack_frame,
                        rx,
                        queued_bytes_bg,
                        finished_bg,
                        state_bg,
                    );
                }) {
                Ok(handle) => handle,
                Err(err) => {
                    warn!(error = %err, "failed to spawn companion subscriber writer thread");
                    drop(guard);
                    let _ = shutdown_stream.shutdown(Shutdown::Both);
                    for j in joins {
                        let _ = j.join();
                    }
                    return;
                }
            };
            guard.subscribers.push(Subscriber {
                filter,
                tx: Some(tx),
                queued_bytes,
                shutdown_stream: Some(shutdown_stream),
                finished,
                join: Some(join),
            });
            joins
        };
        for j in finished_joins {
            let _ = j.join();
        }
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

struct ActiveConn {
    shutdown_stream: TcpStream,
    upgraded_to_sub: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

fn reap_finished_conns(conns: &Mutex<Vec<ActiveConn>>) -> usize {
    let finished_joins: Vec<JoinHandle<()>>;
    let active_len: usize;
    {
        let mut guard = conns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut joins = Vec::new();
        let mut idx = 0;
        while idx < guard.len() {
            if guard[idx].finished.load(Ordering::Acquire) {
                let mut conn = guard.swap_remove(idx);
                if let Some(j) = conn.join.take() {
                    joins.push(j);
                }
            } else {
                idx += 1;
            }
        }
        finished_joins = joins;
        active_len = guard.len();
    }
    for j in finished_joins {
        let _ = j.join();
    }
    active_len
}

#[allow(clippy::too_many_arguments)]
fn handle_client_connection(
    stream: TcpStream,
    token: &str,
    install_flavor: InstallFlavor,
    handle: &EngineHandle,
    bus: &CompanionEventBus,
    on_open_clip: Option<&CompanionOpenClipFn>,
    stop: &AtomicBool,
    upgraded_to_sub: &AtomicBool,
    finished: Arc<AtomicBool>,
) {
    struct ConnFinishGuard(Arc<AtomicBool>);
    impl Drop for ConnFinishGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    let _finish_guard = ConnFinishGuard(finished);

    let mut reader = BufReader::with_capacity(RPC_READ_BUF_BYTES, stream);
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let req: CompanionEnvelopeReq = match read_json_frame(&mut reader) {
            Ok(r) => r,
            Err(IpcError::Io(ref err))
                if matches!(
                    err.kind(),
                    ErrorKind::UnexpectedEof
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::TimedOut
                        | ErrorKind::WouldBlock
                ) =>
            {
                break;
            }
            Err(err) => {
                debug!(error = %err, "closing companion IPC connection after frame error");
                break;
            }
        };
        if !constant_time_eq(req.token.as_bytes(), token.as_bytes()) {
            let _ = write_json_frame(
                reader.get_mut(),
                &CompanionResponse::Error {
                    code: ErrorCode::Unauthorized,
                    message: "unauthorized".into(),
                },
            );
            break;
        }

        if let CompanionRequest::SubscribeEvents { filter } = req.request {
            upgraded_to_sub.store(true, Ordering::Release);
            if let Ok(ack_frame) = encode_json_frame(&CompanionResponse::Subscribed {
                protocol_version: PROTOCOL_VERSION,
            }) {
                let raw_stream = reader.into_inner();
                bus.add_subscriber(filter, raw_stream, ack_frame);
            }
            break;
        }

        let resp = handle_companion_request(handle, bus, install_flavor, on_open_clip, req.request);
        if let Err(err) = write_json_frame(reader.get_mut(), &resp) {
            warn!(error = %err, "failed to write companion IPC response");
            break;
        }
    }
}

/// Running loopback JSON companion server bound to `127.0.0.1:<ephemeral_port>`.
pub struct CompanionServerGuard {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    bus: CompanionEventBus,
    active_conns: Arc<Mutex<Vec<ActiveConn>>>,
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
        let active_conns: Arc<Mutex<Vec<ActiveConn>>> = Arc::new(Mutex::new(Vec::new()));
        let active_conns_bg = Arc::clone(&active_conns);
        let bus_bg = bus.clone();
        let token_arc: Arc<str> = Arc::from(token);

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
                    let _ = stream.set_nodelay(true);
                    let _ = stream.set_read_timeout(Some(RPC_IDLE_READ_TIMEOUT));
                    let _ = stream.set_write_timeout(Some(RPC_WRITE_TIMEOUT));

                    let active_count = reap_finished_conns(&active_conns_bg);
                    if active_count >= MAX_CONCURRENT_RPC_CONNS {
                        warn!(
                            limit = MAX_CONCURRENT_RPC_CONNS,
                            "rejecting companion IPC connection: concurrent limit reached"
                        );
                        let _ = write_json_frame(
                            &mut stream,
                            &CompanionResponse::Error {
                                code: ErrorCode::Busy,
                                message: "too many concurrent companion IPC connections".into(),
                            },
                        );
                        continue;
                    }

                    let Ok(shutdown_stream) = stream.try_clone() else {
                        continue;
                    };
                    let upgraded_to_sub = Arc::new(AtomicBool::new(false));
                    let finished = Arc::new(AtomicBool::new(false));

                    let token_conn = Arc::clone(&token_arc);
                    let handle_conn = handle.clone();
                    let bus_conn = bus_bg.clone();
                    let on_open_clip_conn = on_open_clip.clone();
                    let stop_conn = Arc::clone(&stop_bg);
                    let upgraded_conn = Arc::clone(&upgraded_to_sub);
                    let finished_conn = Arc::clone(&finished);

                    match thread::Builder::new()
                        .name("wisp-companion-conn".into())
                        .spawn(move || {
                            handle_client_connection(
                                stream,
                                &token_conn,
                                install_flavor,
                                &handle_conn,
                                &bus_conn,
                                on_open_clip_conn.as_ref(),
                                &stop_conn,
                                &upgraded_conn,
                                finished_conn,
                            );
                        }) {
                        Ok(conn_join) => {
                            let mut guard = active_conns_bg
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            guard.push(ActiveConn {
                                shutdown_stream,
                                upgraded_to_sub,
                                finished,
                                join: Some(conn_join),
                            });
                        }
                        Err(err) => {
                            warn!(error = %err, "failed to spawn companion IPC connection thread");
                            let _ = shutdown_stream.shutdown(Shutdown::Both);
                        }
                    }
                }
            })
            .map_err(|e| format!("failed to spawn companion IPC thread: {e}"))?;

        Ok(Self {
            addr,
            stop,
            bus,
            active_conns,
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

        // Unblock and join all active RPC connection handler threads cleanly.
        let conns = {
            let mut guard = self
                .active_conns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        for conn in &conns {
            if !conn.upgraded_to_sub.load(Ordering::Acquire)
                && !conn.finished.load(Ordering::Acquire)
            {
                let _ = conn.shutdown_stream.shutdown(Shutdown::Both);
            }
        }
        for mut conn in conns {
            if let Some(j) = conn.join.take() {
                let _ = j.join();
            }
        }

        // Drain queued lifecycle events (`PrepareUpdate` / `ShutdownRequested`) and join writer threads.
        self.bus.shutdown();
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

        let sidecar_path = find_clip_sidecar_path(&path);
        let sidecar = sidecar_path.as_deref().and_then(|sp| read_sidecar(sp).ok());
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
                sidecar_path: sidecar.as_ref().and(sidecar_path),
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

    if let Some(sidecar_path) = find_clip_sidecar_path(&clip_path)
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
        write_sidecar_atomic(&wisp_ipc::clip_sidecar_path(&clip_path), &sidecar).unwrap();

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

    #[test]
    fn nonblocking_publish_prunes_stalled_subscriber_without_blocking_healthy_sibling() {
        let dir = unique_tmp_dir("stalled");
        let bus = CompanionEventBus::new();
        let handle = test_handle(dir.clone());
        let token = "11112222333344445555666677778888".to_string();
        let mut server = CompanionServerGuard::start(
            token.clone(),
            InstallFlavor::Oss,
            handle,
            bus.clone(),
            None,
        )
        .expect("start server");

        let client =
            CompanionClient::new(server.port(), token).with_timeout(Duration::from_secs(3));
        // Stalled subscriber: never reads from its TCP stream.
        let _stalled = client
            .subscribe_events(vec!["playhead-tick".into()])
            .expect("subscribe stalled");

        // Healthy sibling subscriber: reads every event and verifies strict ordering.
        let mut healthy = client
            .subscribe_events(vec!["playhead-tick".into()])
            .expect("subscribe healthy");
        healthy
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();

        assert_eq!(bus.subscriber_count(), 2);

        // 8 batches x 64 frames x ~8 KiB = ~4 MiB total:
        // - Healthy sibling stays under 512 KiB in-flight (batch-paced via channel, zero sleeps).
        // - Stalled subscriber never reads, so loopback TCP buffers + 2 MiB queue budget overflow.
        const BATCHES: usize = 8;
        const BATCH_SIZE: usize = 64;
        const TOTAL_EVENTS: usize = BATCHES * BATCH_SIZE;
        let (ack_tx, ack_rx) = mpsc::channel::<usize>();

        let reader = thread::spawn(move || {
            let mut prev_seq = 0_u64;
            for expected in 0..TOTAL_EVENTS {
                let (seq, ev) = healthy.next_event().expect("healthy event");
                assert!(seq > prev_seq, "out-of-order seq {seq} <= {prev_seq}");
                prev_seq = seq;
                match ev {
                    CompanionEvent::PlayheadTick { position_ms, .. } => {
                        assert_eq!(position_ms, expected as u64);
                    }
                    other => panic!("unexpected event: {other:?}"),
                }
                if (expected + 1) % BATCH_SIZE == 0 {
                    let _ = ack_tx.send(expected + 1);
                }
            }
        });

        let padded_path = PathBuf::from(format!("C:\\Clips\\{}.mp4", "a".repeat(8_000)));
        let mut max_publish_ms = 0_u128;
        for batch in 0..BATCHES {
            for offset in 0..BATCH_SIZE {
                let idx = batch * BATCH_SIZE + offset;
                let t0 = Instant::now();
                bus.publish(CompanionEvent::PlayheadTick {
                    clip_id: "stalled-test".into(),
                    clip_path: padded_path.clone(),
                    position_ms: idx as u64,
                    playing: true,
                });
                max_publish_ms = max_publish_ms.max(t0.elapsed().as_millis());
            }
            let acked = ack_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("healthy sibling drained batch");
            assert_eq!(acked, (batch + 1) * BATCH_SIZE);
        }

        reader.join().expect("healthy reader received all events");
        assert!(
            max_publish_ms < 200,
            "publish() must stay non-blocking under a stalled subscriber (max was {max_publish_ms} ms)"
        );
        assert_eq!(
            bus.subscriber_count(),
            1,
            "stalled subscriber should be pruned after queue overflow"
        );

        server.stop();
        drop(_stalled);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn persistent_session_and_legacy_client_interoperate_concurrently() {
        let dir = unique_tmp_dir("session");
        let bus = CompanionEventBus::new();
        let handle = test_handle(dir.clone());
        let token = "abcdef0123456789abcdef0123456789".to_string();
        let mut server =
            CompanionServerGuard::start(token.clone(), InstallFlavor::Oss, handle, bus, None)
                .expect("start server");

        let client =
            CompanionClient::new(server.port(), token).with_timeout(Duration::from_secs(3));
        let mut session = client.connect_session().expect("connect session");

        let hello = session.hello("persistent-ext", "0.1.0").expect("hello");
        assert_eq!(hello.protocol_version, PROTOCOL_VERSION);

        // While `session` stays open and idle between requests, a legacy one-shot client must not block.
        let (legacy_pid, legacy_proto) = client.ping().expect("legacy ping");
        assert_eq!(legacy_pid, std::process::id());
        assert_eq!(legacy_proto, PROTOCOL_VERSION);

        for _ in 0..25 {
            let (pid, proto) = session.ping().expect("persistent ping");
            assert_eq!(pid, std::process::id());
            assert_eq!(proto, PROTOCOL_VERSION);
        }

        let bad_client = CompanionClient::new(server.port(), "wrong-token".into())
            .with_timeout(Duration::from_secs(2));
        let mut bad_session = bad_client.connect_session().expect("connect bad session");
        assert!(bad_session.ping().is_err());

        server.stop();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn server_stop_drains_lifecycle_events_to_healthy_subscribers() {
        let dir = unique_tmp_dir("drain");
        let bus = CompanionEventBus::new();
        let handle = test_handle(dir.clone());
        let token = "99998888777766665555444433332222".to_string();
        let mut server = CompanionServerGuard::start(
            token.clone(),
            InstallFlavor::Oss,
            handle,
            bus.clone(),
            None,
        )
        .expect("start server");

        let client =
            CompanionClient::new(server.port(), token).with_timeout(Duration::from_secs(3));
        let mut events = client
            .subscribe_events(vec!["prepare-update".into(), "shutdown-requested".into()])
            .expect("subscribe lifecycle");
        events
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        // Broadcast both lifecycle frames and immediately stop the server without sleeping.
        bus.broadcast_prepare_update(7, "upgrade");
        bus.broadcast_shutdown("upgrade");
        server.stop();

        let (seq1, ev1) = events.next_event().expect("prepare-update drained");
        assert_eq!(
            ev1,
            CompanionEvent::PrepareUpdate {
                request_id: 7,
                reason: "upgrade".into(),
            }
        );
        let (seq2, ev2) = events.next_event().expect("shutdown-requested drained");
        assert!(seq2 > seq1);
        assert_eq!(
            ev2,
            CompanionEvent::ShutdownRequested {
                reason: "upgrade".into(),
            }
        );
        // After draining final frames, the server closes the stream cleanly.
        assert!(events.next_event().is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
