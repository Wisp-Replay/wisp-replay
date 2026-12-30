//! Zero-dependency, zero-busy-wait localhost HTTP/1.1 receiver for Valve's official
//! Counter-Strike 2 Game State Integration (GSI).
//!
//! Strictly binds to `127.0.0.1:<port>`, authenticates every JSON POST against Wisp's persisted
//! CSPRNG token, manages `gamestate_integration_wisp.cfg` cleanly, and sleeps at 0.00% CPU while
//! idle. Accepted connections are dispatched to a bounded concurrent reader worker pool with a
//! strict total request read deadline so slow, partial, or trickle clients cannot head-of-line
//! block valid GSI traffic, while parsed authenticated payloads are funneled over a bounded
//! channel to a single ordered state-tracker consumer.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use replay_core::{Cs2AutoClipConfig, Cs2GsiStatus, QpcTimestamp, constant_time_eq};
use serde_json::Value;
use tracing::{debug, info, warn};

use super::gsi::{Cs2AutoClipDirective, Cs2GsiTracker, Cs2LiveContext, GsiPayload};
use super::steam::{discover_cs2_install_dir, ensure_gsi_cfg, remove_gsi_cfg};

/// Maximum accepted HTTP request size (`512 KiB`; normal CS2 GSI payloads are `2–8 KiB`).
const MAX_HTTP_REQUEST_BYTES: usize = 512 * 1024;
/// Maximum concurrent HTTP reader workers servicing accepted loopback connections.
const MAX_CONCURRENT_READERS: usize = 16;
/// Bounded queue depth between authenticated reader workers and the single state-tracker consumer.
const PAYLOAD_CHANNEL_CAPACITY: usize = 64;
/// Strict total wall-clock deadline to read and parse a single HTTP request so trickle slow-loris
/// clients cannot hold a reader slot indefinitely.
const HTTP_TOTAL_READ_DEADLINE: Duration = Duration::from_millis(1000);
/// Per-`read()` timeout slice used alongside `Shutdown::Both` to guarantee prompt exit on stop.
const HTTP_READ_SLICE_TIMEOUT: Duration = Duration::from_millis(100);
/// Write timeout for short HTTP responses.
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_millis(100);
/// Reader worker stack size (256 KiB is ample for HTTP header + JSON parsing).
const READER_WORKER_STACK_BYTES: usize = 256 * 1024;
/// If no CS2 heartbeat arrives for 45 seconds (GSI heartbeat is 15s), transition status back to `Ready`.
const CONNECTED_STALE_TIMEOUT: Duration = Duration::from_secs(45);

const HTTP_200_OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const HTTP_400_BAD_REQUEST: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const HTTP_403_FORBIDDEN: &[u8] =
    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const HTTP_413_TOO_LARGE: &[u8] =
    b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
const HTTP_503_OVERLOADED: &[u8] =
    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

/// Clock provider returning Wisp's shared monotonic QPC 100ns timestamp.
pub type Cs2QpcClock = Arc<dyn Fn() -> QpcTimestamp + Send + Sync>;

struct SharedState {
    config: Cs2AutoClipConfig,
    lookback_secs: u16,
    status: Cs2GsiStatus,
    live_ctx: Option<Cs2LiveContext>,
    last_packet_at: Option<Instant>,
    ready_status: Cs2GsiStatus,
    directives: VecDeque<Cs2AutoClipDirective>,
}

struct ParsedGsiRequest {
    payload: GsiPayload,
    stream: TcpStream,
}

struct ReaderPoolState {
    closed: bool,
    pending: VecDeque<TcpStream>,
    busy_workers: usize,
    spawned_workers: usize,
    active_streams: Vec<(u64, TcpStream)>,
    next_conn_id: u64,
}

struct ReaderPool {
    max_readers: usize,
    read_deadline: Duration,
    expected_token: Arc<str>,
    stop: Arc<AtomicBool>,
    state: Mutex<ReaderPoolState>,
    available: Condvar,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl ReaderPool {
    fn new(
        max_readers: usize,
        read_deadline: Duration,
        expected_token: String,
        stop: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let cap = max_readers.max(1);
        Arc::new(Self {
            max_readers: cap,
            read_deadline,
            expected_token: Arc::from(expected_token),
            stop,
            state: Mutex::new(ReaderPoolState {
                closed: false,
                pending: VecDeque::with_capacity(cap),
                busy_workers: 0,
                spawned_workers: 0,
                active_streams: Vec::with_capacity(cap),
                next_conn_id: 1,
            }),
            available: Condvar::new(),
            workers: Mutex::new(Vec::with_capacity(cap)),
        })
    }

    /// Dispatch an accepted connection into the bounded reader pool.
    ///
    /// Returns `Err(stream)` if all `max_readers` slots are currently occupied so the listener
    /// can immediately reject excess connections without blocking `accept()`.
    fn dispatch(
        self: &Arc<Self>,
        stream: TcpStream,
        payload_tx: &SyncSender<ParsedGsiRequest>,
    ) -> Result<(), TcpStream> {
        let worker_idx = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.closed {
                return Ok(());
            }
            let in_flight = st.pending.len().saturating_add(st.busy_workers);
            if in_flight >= self.max_readers {
                return Err(stream);
            }
            st.pending.push_back(stream);
            let idle_workers = st.spawned_workers.saturating_sub(st.busy_workers);
            let should_spawn =
                st.pending.len() > idle_workers && st.spawned_workers < self.max_readers;
            let idx = if should_spawn {
                st.spawned_workers += 1;
                Some(st.spawned_workers)
            } else {
                None
            };
            self.available.notify_one();
            idx
        };

        if let Some(idx) = worker_idx {
            let pool = Arc::clone(self);
            let tx = payload_tx.clone();
            match thread::Builder::new()
                .name(format!("cs2-gsi-reader-{idx}"))
                .stack_size(READER_WORKER_STACK_BYTES)
                .spawn(move || run_reader_worker(pool, tx))
            {
                Ok(handle) => {
                    self.workers
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(handle);
                }
                Err(err) => {
                    warn!(error = %err, "failed to spawn CS2 GSI reader worker");
                    let orphaned = {
                        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                        st.spawned_workers = st.spawned_workers.saturating_sub(1);
                        if st.spawned_workers == 0 {
                            st.pending.pop_back()
                        } else {
                            None
                        }
                    };
                    if let Some(orphaned_stream) = orphaned {
                        reject_overloaded(orphaned_stream);
                    }
                }
            }
        }

        Ok(())
    }

    /// Mark the pool closed, immediately shut down any sockets blocked in `read()`, and wake
    /// all parked worker threads. Idempotent and safe to call from `Cs2GsiServer::stop_inner`.
    fn begin_shutdown(&self) {
        let to_close: Vec<TcpStream> = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.closed = true;
            st.pending.clear();
            st.active_streams.drain(..).map(|(_, s)| s).collect()
        };
        for stream in to_close {
            let _ = stream.shutdown(Shutdown::Both);
        }
        self.available.notify_all();
    }

    /// Shut down the pool and join every spawned reader worker thread.
    /// Must be called only after the listener thread stops calling `dispatch()`.
    fn shutdown_and_join(&self) {
        self.begin_shutdown();
        let handles: Vec<JoinHandle<()>> = {
            let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *workers)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }

    #[cfg(test)]
    fn in_flight(&self) -> usize {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.pending.len().saturating_add(st.busy_workers)
    }
}

struct BusyWorkerGuard<'a> {
    pool: &'a ReaderPool,
}

impl Drop for BusyWorkerGuard<'_> {
    fn drop(&mut self) {
        let mut st = self
            .pool
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        st.busy_workers = st.busy_workers.saturating_sub(1);
    }
}

struct ActiveStreamGuard<'a> {
    pool: &'a ReaderPool,
    conn_id: u64,
}

impl Drop for ActiveStreamGuard<'_> {
    fn drop(&mut self) {
        let mut st = self
            .pool
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pos) = st
            .active_streams
            .iter()
            .position(|(id, _)| *id == self.conn_id)
        {
            st.active_streams.swap_remove(pos);
        }
    }
}

/// Running localhost CS2 GSI listener owned by Wisp's background replay engine.
pub struct Cs2GsiServer {
    port: u16,
    auth_token: String,
    custom_cs2_dir: Option<PathBuf>,
    managed_cs2_root: Option<PathBuf>,
    addr: Option<SocketAddr>,
    stop: Arc<AtomicBool>,
    pool: Option<Arc<ReaderPool>>,
    shared: Arc<Mutex<SharedState>>,
    join: Option<JoinHandle<()>>,
}

impl Cs2GsiServer {
    /// Start a CS2 GSI server on `127.0.0.1:<cfg.port>`, installing `gamestate_integration_wisp.cfg`
    /// into the discovered (or overridden) CS2 installation directory.
    ///
    /// Pass `sync_cfg = false` in loopback tests to skip touching any local Steam installation.
    pub fn start(
        cfg: Cs2AutoClipConfig,
        lookback_secs: u16,
        clock: Cs2QpcClock,
        sync_cfg: bool,
    ) -> Self {
        Self::start_inner(
            cfg,
            lookback_secs,
            clock,
            sync_cfg,
            MAX_CONCURRENT_READERS,
            HTTP_TOTAL_READ_DEADLINE,
        )
    }

    #[cfg(test)]
    fn start_with_limits(
        cfg: Cs2AutoClipConfig,
        lookback_secs: u16,
        clock: Cs2QpcClock,
        max_readers: usize,
        read_deadline: Duration,
    ) -> Self {
        Self::start_inner(cfg, lookback_secs, clock, false, max_readers, read_deadline)
    }

    fn start_inner(
        cfg: Cs2AutoClipConfig,
        lookback_secs: u16,
        clock: Cs2QpcClock,
        sync_cfg: bool,
        max_readers: usize,
        read_deadline: Duration,
    ) -> Self {
        let port = cfg.port;
        let auth_token = cfg.auth_token.clone();
        let custom_cs2_dir = cfg.custom_cs2_dir.clone();

        let (managed_cs2_root, cfg_status) = if sync_cfg {
            match discover_cs2_install_dir(custom_cs2_dir.as_deref()) {
                None => (None, Cs2GsiStatus::GameNotFound),
                Some(root) => match ensure_gsi_cfg(&root, port, &auth_token) {
                    Ok(outcome) => {
                        info!(
                            path = %outcome.path().display(),
                            needs_restart = outcome.needs_restart(),
                            port,
                            "synced Valve CS2 GSI configuration"
                        );
                        (
                            Some(root),
                            Cs2GsiStatus::Ready {
                                port,
                                cfg_installed: true,
                                needs_restart: outcome.needs_restart(),
                            },
                        )
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to write CS2 GSI cfg");
                        (
                            Some(root),
                            Cs2GsiStatus::ConfigWriteFailed {
                                detail: err.to_string(),
                            },
                        )
                    }
                },
            }
        } else {
            (
                None,
                Cs2GsiStatus::Ready {
                    port,
                    cfg_installed: false,
                    needs_restart: false,
                },
            )
        };

        let listener = match TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => Some(l),
            Err(err) => {
                warn!(port, error = %err, "CS2 GSI failed to bind 127.0.0.1");
                None
            }
        };

        let addr = listener.as_ref().and_then(|l| l.local_addr().ok());
        let bound_port = addr.map_or(port, |a| a.port());

        let initial_status = match (listener.is_some(), cfg_status) {
            (false, _) => Cs2GsiStatus::PortInUse { port },
            (
                true,
                Cs2GsiStatus::Ready {
                    cfg_installed,
                    needs_restart,
                    ..
                },
            ) => Cs2GsiStatus::Ready {
                port: bound_port,
                cfg_installed,
                needs_restart,
            },
            (true, other) => other,
        };

        let shared = Arc::new(Mutex::new(SharedState {
            config: cfg,
            lookback_secs,
            status: initial_status.clone(),
            live_ctx: None,
            last_packet_at: None,
            ready_status: initial_status,
            directives: VecDeque::new(),
        }));
        let stop = Arc::new(AtomicBool::new(false));

        let (pool, join) = if let Some(listener) = listener {
            let pool = ReaderPool::new(
                max_readers,
                read_deadline,
                auth_token.clone(),
                Arc::clone(&stop),
            );
            let pool_bg = Arc::clone(&pool);
            let stop_bg = Arc::clone(&stop);
            let shared_bg = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name("cs2-gsi-listener".into())
                .spawn(move || {
                    run_listener_loop(listener, bound_port, clock, stop_bg, pool_bg, shared_bg);
                })
                .expect("failed to spawn cs2-gsi-listener thread");
            (Some(pool), Some(handle))
        } else {
            (None, None)
        };

        Self {
            port: bound_port,
            auth_token,
            custom_cs2_dir,
            managed_cs2_root,
            addr,
            stop,
            pool,
            shared,
            join,
        }
    }

    /// True when the listener socket & `.cfg` file must be rebuilt for `next_cfg`.
    #[must_use]
    pub fn needs_restart_for(&self, next_cfg: &Cs2AutoClipConfig) -> bool {
        self.port != next_cfg.port
            || self.auth_token != next_cfg.auth_token
            || self.custom_cs2_dir != next_cfg.custom_cs2_dir
    }

    /// Hot-reload event toggles & clip window parameters without restarting the TCP listener.
    pub fn update_config(&self, cfg: Cs2AutoClipConfig, lookback_secs: u16) {
        let mut st = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        st.config = cfg;
        st.lookback_secs = lookback_secs;
    }

    /// Bound loopback socket address (useful in tests using ephemeral port `0`).
    #[must_use]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.addr
    }

    #[cfg(test)]
    fn in_flight_readers(&self) -> usize {
        self.pool.as_ref().map_or(0, |p| p.in_flight())
    }

    /// Current live GSI status (automatically falls back to `Ready` if CS2 stops sending heartbeats).
    #[must_use]
    pub fn status(&self) -> Cs2GsiStatus {
        let mut st = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(last) = st.last_packet_at
            && last.elapsed() >= CONNECTED_STALE_TIMEOUT
            && matches!(st.status, Cs2GsiStatus::Connected { .. })
        {
            st.status = st.ready_status.clone();
            st.live_ctx = None;
            st.last_packet_at = None;
        }
        st.status.clone()
    }

    /// Snapshot of the live CS2 match context while actively connected.
    #[must_use]
    pub fn live_context(&self) -> Option<Cs2LiveContext> {
        let st = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        if st
            .last_packet_at
            .is_some_and(|t| t.elapsed() < CONNECTED_STALE_TIMEOUT)
        {
            st.live_ctx.clone()
        } else {
            None
        }
    }

    /// Drain all queued auto-clip directives produced since the previous poll.
    pub fn drain_directives(&self) -> Vec<Cs2AutoClipDirective> {
        let mut st = self.shared.lock().unwrap_or_else(PoisonError::into_inner);
        st.directives.drain(..).collect()
    }

    /// Stop the listener thread cleanly; optionally remove `gamestate_integration_wisp.cfg`.
    pub fn stop(mut self, remove_cfg: bool) {
        self.stop_inner(remove_cfg);
    }

    fn stop_inner(&mut self, remove_cfg: bool) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(ref pool) = self.pool {
            pool.begin_shutdown();
        }
        if let Some(j) = self.join.take() {
            if let Some(addr) = self.addr {
                let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(120));
            }
            let _ = j.join();
        }
        if remove_cfg && let Some(ref root) = self.managed_cs2_root {
            match remove_gsi_cfg(root) {
                Ok(true) => info!("removed Valve CS2 GSI cfg after disabling auto-clipping"),
                Ok(false) => {}
                Err(err) => warn!(error = %err, "failed to remove CS2 GSI cfg"),
            }
        }
    }
}

impl Drop for Cs2GsiServer {
    fn drop(&mut self) {
        self.stop_inner(false);
    }
}

fn reject_overloaded(mut stream: TcpStream) {
    // Non-blocking best-effort 503 so overload floods can never stall the accept loop.
    let _ = stream.set_nodelay(true);
    let _ = stream.set_nonblocking(true);
    let _ = stream.write(HTTP_503_OVERLOADED);
}

fn run_listener_loop(
    listener: TcpListener,
    bound_port: u16,
    clock: Cs2QpcClock,
    stop: Arc<AtomicBool>,
    pool: Arc<ReaderPool>,
    shared: Arc<Mutex<SharedState>>,
) {
    let (payload_tx, payload_rx) = mpsc::sync_channel::<ParsedGsiRequest>(PAYLOAD_CHANNEL_CAPACITY);
    let consumer_shared = Arc::clone(&shared);
    let consumer_join = thread::Builder::new()
        .name("cs2-gsi-consumer".into())
        .spawn(move || run_consumer_loop(payload_rx, bound_port, clock, consumer_shared))
        .expect("failed to spawn cs2-gsi-consumer thread");

    info!(port = bound_port, "CS2 GSI localhost listener started");

    for incoming in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = incoming else {
            continue;
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let _ = stream.set_nodelay(true);
        if let Err(excess_stream) = pool.dispatch(stream, &payload_tx)
            && !stop.load(Ordering::SeqCst)
        {
            debug!(
                port = bound_port,
                "CS2 GSI reader pool saturated; rejecting excess connection with 503"
            );
            reject_overloaded(excess_stream);
        }
    }

    // Drop the listener socket and our sender clone, join every reader worker so all remaining
    // sender clones drop, and finally join the ordered consumer so active clips flush cleanly.
    drop(listener);
    drop(payload_tx);
    pool.shutdown_and_join();
    let _ = consumer_join.join();
    debug!(
        port = bound_port,
        "CS2 GSI localhost listener stopped cleanly"
    );
}

fn run_reader_worker(pool: Arc<ReaderPool>, payload_tx: SyncSender<ParsedGsiRequest>) {
    loop {
        let (mut stream, conn_id) = {
            let mut st = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if st.closed {
                    return;
                }
                if let Some(stream) = st.pending.pop_front() {
                    st.busy_workers += 1;
                    let conn_id = st.next_conn_id;
                    st.next_conn_id = st.next_conn_id.wrapping_add(1);
                    if let Ok(cloned) = stream.try_clone() {
                        st.active_streams.push((conn_id, cloned));
                    }
                    break (stream, conn_id);
                }
                st = pool
                    .available
                    .wait(st)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };

        let _busy_guard = BusyWorkerGuard { pool: &pool };
        let stream_guard = ActiveStreamGuard {
            pool: &pool,
            conn_id,
        };
        let parsed_json = read_http_json_request(
            &mut stream,
            &pool.expected_token,
            pool.read_deadline,
            &pool.stop,
        );
        // Drop the cloned socket handle as soon as reading finishes.
        drop(stream_guard);

        let Some(body) = parsed_json else {
            continue;
        };
        let Some(payload) = GsiPayload::from_json(&body) else {
            let _ = stream.set_write_timeout(Some(HTTP_WRITE_TIMEOUT));
            let _ = stream.write_all(HTTP_200_OK);
            continue;
        };
        match payload_tx.try_send(ParsedGsiRequest { payload, stream }) {
            Ok(()) => {}
            Err(TrySendError::Full(req)) => {
                debug!("CS2 GSI payload channel saturated; rejecting request with 503");
                reject_overloaded(req.stream);
            }
            Err(TrySendError::Disconnected(_)) => return,
        }
    }
}

fn run_consumer_loop(
    rx: Receiver<ParsedGsiRequest>,
    bound_port: u16,
    clock: Cs2QpcClock,
    shared: Arc<Mutex<SharedState>>,
) {
    let initial_lookback = shared
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .lookback_secs;
    let mut tracker = Cs2GsiTracker::new(initial_lookback);

    while let Ok(mut req) = rx.recv() {
        let now_qpc = clock();
        let (cfg, lookback) = {
            let st = shared.lock().unwrap_or_else(PoisonError::into_inner);
            (st.config.clone(), st.lookback_secs)
        };
        tracker.set_buffer_lookback_secs(lookback);
        let directives = tracker.observe(&cfg, &req.payload, now_qpc);
        let live_ctx = tracker.live_context().cloned();

        let conn_status = match &live_ctx {
            Some(ctx) => Cs2GsiStatus::Connected {
                port: bound_port,
                map: ctx.map_name.clone(),
                mode: ctx.mode_name.clone(),
                round: ctx.round_number,
                phase: ctx.phase.clone(),
            },
            None => Cs2GsiStatus::Connected {
                port: bound_port,
                map: String::new(),
                mode: String::new(),
                round: 0,
                phase: "menu".into(),
            },
        };

        {
            let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
            st.status = conn_status;
            st.live_ctx = live_ctx;
            st.last_packet_at = Some(Instant::now());
            if !directives.is_empty() {
                debug!(
                    count = directives.len(),
                    "CS2 GSI emitted auto-clip directives"
                );
                st.directives.extend(directives);
            }
        }

        let _ = req.stream.set_write_timeout(Some(HTTP_WRITE_TIMEOUT));
        let _ = req.stream.write_all(HTTP_200_OK);
    }

    if let Some(flush_dir) = tracker.flush_active_clip() {
        let mut st = shared.lock().unwrap_or_else(PoisonError::into_inner);
        st.directives.push_back(flush_dir);
    }
}

/// Read one HTTP/1.1 POST request with JSON body within a strict total wall-clock `read_deadline`,
/// validate `auth.token`, and send error responses (`413 Payload Too Large`, `400 Bad Request`,
/// or `403 Forbidden`) on failure.
///
/// On success, returns the parsed JSON body while leaving `200 OK` to the ordered state-tracker
/// consumer so state updates commit before closing the connection.
pub(crate) fn read_http_json_request(
    stream: &mut TcpStream,
    expected_token: &str,
    read_deadline: Duration,
    stop: &AtomicBool,
) -> Option<Value> {
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(HTTP_WRITE_TIMEOUT));

    let deadline = Instant::now() + read_deadline;
    let mut current_timeout = read_deadline
        .min(HTTP_READ_SLICE_TIMEOUT)
        .max(Duration::from_millis(1));
    let _ = stream.set_read_timeout(Some(current_timeout));

    let mut raw: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 8192];
    let mut header_end: Option<usize> = None;
    let mut content_length: Option<usize> = None;

    loop {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        let remaining = deadline.checked_duration_since(Instant::now())?;
        if remaining.is_zero() {
            return None;
        }
        if remaining < current_timeout {
            current_timeout = remaining;
            let _ = stream.set_read_timeout(Some(current_timeout));
        }

        let n = match stream.read(&mut chunk) {
            Ok(0) => return None,
            Ok(n) => n,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => return None,
        };

        let prev_len = raw.len();
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > MAX_HTTP_REQUEST_BYTES {
            let _ = stream.write_all(HTTP_413_TOO_LARGE);
            return None;
        }

        if header_end.is_none() {
            let scan_start = prev_len.saturating_sub(3);
            if let Some(rel_pos) = raw[scan_start..].windows(4).position(|w| w == b"\r\n\r\n") {
                let pos = scan_start + rel_pos;
                let head = std::str::from_utf8(&raw[..pos]).ok()?;
                let mut cl: Option<usize> = None;
                let mut expects_continue = false;
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim();
                        let val = v.trim();
                        if key.eq_ignore_ascii_case("content-length") {
                            cl = val.parse::<usize>().ok();
                        } else if key.eq_ignore_ascii_case("expect")
                            && val.eq_ignore_ascii_case("100-continue")
                        {
                            expects_continue = true;
                        }
                    }
                }
                let body_len = cl?;
                let hdr_end = pos.checked_add(4)?;
                let Some(total_len) = hdr_end
                    .checked_add(body_len)
                    .filter(|&n| n <= MAX_HTTP_REQUEST_BYTES)
                else {
                    let _ = stream.write_all(HTTP_413_TOO_LARGE);
                    return None;
                };
                if expects_continue && raw.len() < total_len {
                    let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                header_end = Some(hdr_end);
                content_length = Some(body_len);
            }
        }

        if let (Some(start), Some(len)) = (header_end, content_length)
            && let Some(end) = start.checked_add(len)
            && raw.len() >= end
        {
            let body = &raw[start..end];
            let Ok(val) = serde_json::from_slice::<Value>(body) else {
                let _ = stream.write_all(HTTP_400_BAD_REQUEST);
                return None;
            };
            let provided_token = val
                .get("auth")
                .and_then(|a| a.get("token"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !expected_token.is_empty()
                && !constant_time_eq(provided_token.as_bytes(), expected_token.as_bytes())
            {
                let _ = stream.write_all(HTTP_403_FORBIDDEN);
                return None;
            }
            return Some(val);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_core::HNS_PER_SECOND;
    use std::sync::atomic::AtomicI64;

    const TEST_TOKEN: &str = "test_token_42";

    fn test_clock(initial_secs: i64) -> (Arc<AtomicI64>, Cs2QpcClock) {
        let now_secs = Arc::new(AtomicI64::new(initial_secs));
        let clock_ref = Arc::clone(&now_secs);
        let clock: Cs2QpcClock = Arc::new(move || {
            QpcTimestamp::from_hns(clock_ref.load(Ordering::SeqCst) * HNS_PER_SECOND)
        });
        (now_secs, clock)
    }

    fn test_cfg() -> Cs2AutoClipConfig {
        Cs2AutoClipConfig {
            enabled: true,
            port: 0, // ephemeral test port
            auth_token: TEST_TOKEN.into(),
            kill: true,
            ..Default::default()
        }
    }

    fn build_post(body: &[u8]) -> Vec<u8> {
        let mut req = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(body);
        req
    }

    fn post_raw(addr: SocketAddr, req_chunks: &[&[u8]]) -> String {
        let mut s = TcpStream::connect(addr).expect("connect to GSI server");
        let _ = s.set_nodelay(true);
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        for (i, chunk) in req_chunks.iter().enumerate() {
            s.write_all(chunk).unwrap();
            if i + 1 < req_chunks.len() {
                thread::sleep(Duration::from_millis(25));
            }
        }
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        resp
    }

    fn open_partial_client(addr: SocketAddr) -> TcpStream {
        let mut s = TcpStream::connect(addr).expect("connect partial client");
        let _ = s.set_nodelay(true);
        s.write_all(
            b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 4096\r\n\r\n{\"auth\":",
        )
        .expect("write partial request");
        s.flush().expect("flush partial request");
        s
    }

    fn wait_for_in_flight(server: &Cs2GsiServer, target: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if server.in_flight_readers() == target {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        panic!(
            "timed out waiting for in_flight_readers == {target} (observed {})",
            server.in_flight_readers()
        );
    }

    #[test]
    fn localhost_server_authenticates_handles_fragmented_http_and_emits_directives() {
        let (now_secs, clock) = test_clock(100);
        let server = Cs2GsiServer::start(test_cfg(), 60, clock, false);
        let addr = server.local_addr().expect("ephemeral port bound");

        // 1. Unauthorized request must be rejected with 403 Forbidden and emit zero directives.
        let bad_body = br#"{"auth":{"token":"wrong"},"provider":{"steamid":"1"}}"#;
        let bad_hdr = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n",
            bad_body.len()
        );
        let resp_bad = post_raw(addr, &[bad_hdr.as_bytes(), bad_body]);
        assert!(resp_bad.starts_with("HTTP/1.1 403 Forbidden"));
        assert!(server.drain_directives().is_empty());

        // 2. Fragmented authenticated baseline payload (0 kills) -> 200 OK & Connected status.
        let base_body = br#"{"auth":{"token":"test_token_42"},"provider":{"steamid":"76561198000000001"},"map":{"name":"de_mirage","mode":"competitive","phase":"live","round":2},"round":{"phase":"live"},"player":{"steamid":"76561198000000001","state":{"health":100,"round_kills":0,"round_killhs":0},"weapons":{"w0":{"name":"weapon_ak47","type":"Rifle","state":"active"}},"match_stats":{"kills":3,"deaths":1,"mvps":0}}}"#;
        let base_hdr = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            base_body.len()
        );
        let split = base_body.len() / 2;
        let resp_base = post_raw(
            addr,
            &[
                base_hdr.as_bytes(),
                &base_body[..split],
                &base_body[split..],
            ],
        );
        assert!(resp_base.starts_with("HTTP/1.1 200 OK"));
        assert!(matches!(
            server.status(),
            Cs2GsiStatus::Connected { ref map, round: 3, .. } if map == "Mirage"
        ));

        // 3. Authenticated headshot kill payload -> emits bookmark + clip trigger.
        now_secs.store(108, Ordering::SeqCst);
        let kill_body = br#"{"auth":{"token":"test_token_42"},"provider":{"steamid":"76561198000000001"},"map":{"name":"de_mirage","mode":"competitive","phase":"live","round":2},"round":{"phase":"live"},"player":{"steamid":"76561198000000001","state":{"health":100,"round_kills":1,"round_killhs":1},"weapons":{"w0":{"name":"weapon_ak47","type":"Rifle","state":"active"}},"match_stats":{"kills":4,"deaths":1,"mvps":0}}}"#;
        let kill_hdr = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n",
            kill_body.len()
        );
        let resp_kill = post_raw(addr, &[kill_hdr.as_bytes(), kill_body]);
        assert!(resp_kill.starts_with("HTTP/1.1 200 OK"));

        let dirs = server.drain_directives();
        assert_eq!(dirs.len(), 2);
        assert!(
            matches!(&dirs[0], Cs2AutoClipDirective::AddBookmark { label, .. } if label.contains("AK-47 [HS]"))
        );
        assert!(
            matches!(&dirs[1], Cs2AutoClipDirective::UpsertClip { trigger, .. } if trigger.label == "cs2-kill" && trigger.game.as_deref() == Some("CS2"))
        );

        server.stop(false);
    }

    #[test]
    fn valid_post_is_not_blocked_by_stalled_partial_client() {
        let (_now_secs, clock) = test_clock(100);
        // Use a long 5s read deadline so any head-of-line blocking would immediately fail the 1s
        // timeout check below.
        let server =
            Cs2GsiServer::start_with_limits(test_cfg(), 60, clock, 4, Duration::from_secs(5));
        let addr = server.local_addr().expect("ephemeral port bound");

        let stalled = open_partial_client(addr);
        wait_for_in_flight(&server, 1, Duration::from_secs(1));

        let body = br#"{"auth":{"token":"test_token_42"},"provider":{"steamid":"76561198000000001"},"map":{"name":"de_inferno","mode":"competitive","phase":"live","round":4},"round":{"phase":"live"},"player":{"steamid":"76561198000000001","state":{"health":100,"round_kills":0,"round_killhs":0}}}"#;
        let req = build_post(body);

        let t0 = Instant::now();
        let mut s = TcpStream::connect(addr).expect("connect valid client");
        let _ = s.set_nodelay(true);
        s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        s.write_all(&req).unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).unwrap();
        let elapsed = t0.elapsed();

        assert!(resp.starts_with("HTTP/1.1 200 OK"), "got response: {resp}");
        assert!(
            elapsed < Duration::from_secs(1),
            "valid POST stalled behind partial client ({elapsed:?})"
        );
        assert!(matches!(
            server.status(),
            Cs2GsiStatus::Connected { ref map, round: 5, .. } if map == "Inferno"
        ));
        assert_eq!(server.in_flight_readers(), 1);

        server.stop(false);
        drop(stalled);
    }

    #[test]
    fn bounded_reader_cap_rejects_excess_and_total_deadline_evicts_trickle_client() {
        let (_now_secs, clock) = test_clock(100);
        let server =
            Cs2GsiServer::start_with_limits(test_cfg(), 60, clock, 2, Duration::from_millis(250));
        let addr = server.local_addr().expect("ephemeral port bound");

        // Saturate both reader slots with stalled clients.
        let stalled_a = open_partial_client(addr);
        let stalled_b = open_partial_client(addr);
        wait_for_in_flight(&server, 2, Duration::from_secs(1));

        // 3rd concurrent connection must be rejected immediately with 503 Service Unavailable.
        let body = br#"{"auth":{"token":"test_token_42"},"provider":{"steamid":"1"}}"#;
        let req = build_post(body);
        let mut excess = TcpStream::connect(addr).expect("connect excess client");
        let _ = excess.set_nodelay(true);
        excess
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let _ = excess.write_all(&req);
        let mut resp_503 = String::new();
        let _ = excess.read_to_string(&mut resp_503);
        assert!(
            resp_503.starts_with("HTTP/1.1 503 Service Unavailable"),
            "expected 503 when pool is full, got: {resp_503:?}"
        );

        // Wait for the 250ms total deadline to reclaim both stalled slots.
        wait_for_in_flight(&server, 0, Duration::from_secs(2));
        drop(stalled_a);
        drop(stalled_b);

        // Now verify a trickle slow-loris client (1 byte every 40ms, continuously resetting any
        // per-read idle timeout) is still evicted by the 250ms total wall-clock deadline.
        let mut trickle = TcpStream::connect(addr).expect("connect trickle client");
        let _ = trickle.set_nodelay(true);
        trickle
            .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 1024\r\n\r\n")
            .unwrap();
        wait_for_in_flight(&server, 1, Duration::from_secs(1));

        let trickle_handle = thread::spawn(move || {
            for _ in 0..40 {
                thread::sleep(Duration::from_millis(40));
                if trickle.write_all(b" ").is_err() {
                    break;
                }
            }
        });
        wait_for_in_flight(&server, 0, Duration::from_secs(2));

        // After eviction, normal authenticated requests succeed immediately.
        let resp_ok = post_raw(addr, &[&req]);
        assert!(resp_ok.starts_with("HTTP/1.1 200 OK"));

        server.stop(false);
        let _ = trickle_handle.join();
    }

    #[test]
    fn dropped_and_truncated_connections_do_not_corrupt_tracker_state() {
        let (now_secs, clock) = test_clock(200);
        let server = Cs2GsiServer::start(test_cfg(), 60, clock, false);
        let addr = server.local_addr().expect("ephemeral port bound");

        let base_body = br#"{"auth":{"token":"test_token_42"},"provider":{"steamid":"76561198000000001"},"map":{"name":"de_ancient","mode":"competitive","phase":"live","round":6},"round":{"phase":"live"},"player":{"steamid":"76561198000000001","state":{"health":100,"round_kills":0,"round_killhs":0},"weapons":{"w0":{"name":"weapon_awp","type":"SniperRifle","state":"active"}},"match_stats":{"kills":5,"deaths":2,"mvps":1}}}"#;
        let resp_base = post_raw(addr, &[&build_post(base_body)]);
        assert!(resp_base.starts_with("HTTP/1.1 200 OK"));

        // Interleave dropped, truncated, malformed JSON, wrong token, and oversized requests.
        {
            let mut s = TcpStream::connect(addr).unwrap();
            let _ = s.write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1");
        }
        {
            let mut s = TcpStream::connect(addr).unwrap();
            let _ = s.write_all(b"POST / HTTP/1.1\r\nContent-Length: 500\r\n\r\n{\"truncated\":");
        }
        let resp_400 = post_raw(
            addr,
            &[b"POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\n{not_json!"],
        );
        assert!(resp_400.starts_with("HTTP/1.1 400 Bad Request"));
        let resp_413 = post_raw(
            addr,
            &[b"POST / HTTP/1.1\r\nContent-Length: 9999999\r\n\r\n"],
        );
        assert!(resp_413.starts_with("HTTP/1.1 413 Payload Too Large"));
        assert!(server.drain_directives().is_empty());

        // Subsequent valid kill payload must transition cleanly from the preserved baseline.
        now_secs.store(205, Ordering::SeqCst);
        let kill_body = br#"{"auth":{"token":"test_token_42"},"provider":{"steamid":"76561198000000001"},"map":{"name":"de_ancient","mode":"competitive","phase":"live","round":6},"round":{"phase":"live"},"player":{"steamid":"76561198000000001","state":{"health":100,"round_kills":1,"round_killhs":0},"weapons":{"w0":{"name":"weapon_awp","type":"SniperRifle","state":"active"}},"match_stats":{"kills":6,"deaths":2,"mvps":1}}}"#;
        let resp_kill = post_raw(addr, &[&build_post(kill_body)]);
        assert!(resp_kill.starts_with("HTTP/1.1 200 OK"));

        let dirs = server.drain_directives();
        assert_eq!(dirs.len(), 2);
        assert!(
            matches!(&dirs[0], Cs2AutoClipDirective::AddBookmark { label, .. } if label.contains("AWP"))
        );
        assert!(
            matches!(&dirs[1], Cs2AutoClipDirective::UpsertClip { trigger, .. } if trigger.label == "cs2-kill")
        );

        server.stop(false);
    }

    #[test]
    fn stop_completes_promptly_with_stalled_clients_connected() {
        let (_now_secs, clock) = test_clock(100);
        // 30-second read deadline ensures shutdown MUST actively interrupt blocked readers rather
        // than waiting for socket timeouts to expire.
        let server =
            Cs2GsiServer::start_with_limits(test_cfg(), 60, clock, 4, Duration::from_secs(30));
        let addr = server.local_addr().expect("ephemeral port bound");

        let stalled = vec![
            open_partial_client(addr),
            open_partial_client(addr),
            open_partial_client(addr),
        ];
        wait_for_in_flight(&server, 3, Duration::from_secs(1));

        let t0 = Instant::now();
        server.stop(false);
        let elapsed = t0.elapsed();

        assert!(
            elapsed < Duration::from_secs(2),
            "server.stop() waited on stalled clients ({elapsed:?})"
        );
        drop(stalled);
    }
}
