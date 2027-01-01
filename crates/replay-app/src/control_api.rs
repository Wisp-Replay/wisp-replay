//! Zero-dependency opt-in `127.0.0.1` HTTP JSON + RFC 6455 WebSocket Control API (`P3-06`)
//! for Stream Deck, Touch Portal, MIDI bridges, and local automation scripts.
//!
//! Security & lightweight hardening:
//! - Strictly bound to `127.0.0.1:<port>` (never LAN-exposed), unstarted when off (`0` sockets).
//! - **Fail-closed header-only auth**: requires a non-empty Windows CSPRNG bearer token checked in
//!   constant time via `Authorization: Bearer <token>` or `X-Wisp-Token: <token>`; URL query
//!   tokens (`?token=`) are rejected to prevent accidental URL/history/Referer/log leakage.
//! - **DNS-rebinding & cross-origin defense**: validates `Host` against loopback (`127.0.0.1`,
//!   `localhost`, `[::1]`) and rejects non-loopback `Origin` headers on `POST /api/v1/action` and
//!   `GET /api/v1/ws`.
//! - **Bounded concurrency, worker pool, & coalesced state cache**: caps total concurrent
//!   connections at `32` (and WS clients at `16`) using a bounded lazy worker pool with
//!   non-blocking `503` overload rejection, enforces a strict monotonic total HTTP request
//!   deadline against Slowloris peers, supports HTTP/1.1 `keep-alive`, sets `TCP_NODELAY` with
//!   single-write coalesced frames, and pushes event-driven WebSocket updates via `Condvar`
//!   instead of polling timeouts.

use std::collections::{HashMap, VecDeque};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use base64::Engine as _;
use replay_core::{
    AppConfig, EngineStatus, RemoteControlAction, RemoteControlConfig, RemoteControlStatus,
    constant_time_eq, parse_remote_control_action_json,
};
use serde::Serialize;
use tracing::{debug, info, warn};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 64 * 1024;
const MAX_WS_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_CONCURRENT_CONNS: usize = 32;
const MAX_WS_CLIENTS: usize = 16;
/// Reserve at least 4 connection slots for non-keep-alive bursts under heavy concurrency.
const KEEP_ALIVE_HEADROOM_SLOTS: usize = 4;
/// Strict monotonic wall-clock deadline to receive a complete HTTP request (headers + body).
const HTTP_TOTAL_REQUEST_DEADLINE: Duration = Duration::from_secs(2);
/// Per-`read()` timeout slice while reading HTTP headers/body or waiting idle on keep-alive.
const HTTP_READ_SLICE_TIMEOUT: Duration = Duration::from_millis(100);
/// Idle wait between consecutive requests on a persistent HTTP/1.1 keep-alive connection.
const HTTP_KEEP_ALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum sequential HTTP requests served on a single keep-alive TCP connection.
const HTTP_KEEP_ALIVE_MAX_REQUESTS: usize = 1000;
/// Write timeout for normal HTTP JSON responses on loopback.
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
/// Short write timeout for HTTP error responses (e.g. `408`/`400`) so stalled peers cannot
/// delay worker slot release.
const HTTP_ERROR_WRITE_TIMEOUT: Duration = Duration::from_millis(200);
/// Idle timeout after which unused pool worker threads retire cleanly back to 0 background workers.
const WORKER_IDLE_RETIRE_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum wall-clock time to finish reading a single WebSocket frame once its first byte arrives.
const WS_FRAME_READ_DEADLINE: Duration = Duration::from_secs(2);
/// Idle read slice between WebSocket frames so frozen non-closing peers still release promptly on
/// server shutdown or writer eviction (Winsock `shutdown(SD_BOTH)` alone does not unblock `recv()`
/// when the remote peer keeps the socket open). Decoupled from outbound WS push latency.
const WS_READ_IDLE_TIMEOUT: Duration = Duration::from_millis(250);
/// Bounded write timeout for loopback WebSocket frames so a stalled non-reading peer is evicted
/// promptly without delaying healthy subscribers or server shutdown.
const WS_WRITE_TIMEOUT: Duration = Duration::from_millis(300);
/// Maximum queued direct replies (`ack`/`error`/`pong`) per WebSocket session before evicting a
/// flooded or non-reading client.
const MAX_WS_OUTBOUND_QUEUE: usize = 16;
const WS_METER_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

const HTTP_503_OVERLOADED_BODY: &str =
    r#"{"ok":false,"error":"too many concurrent control connections"}"#;
const _: () = assert!(HTTP_503_OVERLOADED_BODY.len() == 62);
const HTTP_503_OVERLOADED_RESPONSE: &[u8] = b"HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: 62\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{\"ok\":false,\"error\":\"too many concurrent control connections\"}";

/// Generate a cryptographically random 128-bit hex token using Windows CSPRNG (`BCryptGenRandom`).
/// Fails closed if the OS CSPRNG returns an error (never falls back to predictable time/PID values).
pub fn generate_control_api_token() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    // SAFETY: Standard Windows CNG system-preferred CSPRNG fill into stack buffer.
    let status = unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    status
        .ok()
        .map_err(|e| format!("Windows CSPRNG (BCryptGenRandom) failed: {e}"))?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    Ok(out)
}

/// Sanitized JSON state snapshot returned by `GET /api/v1/status` and pushed over `/api/v1/ws`.
/// Never includes secret tokens.
#[derive(Clone, Debug, Serialize)]
pub struct ControlApiSnapshot {
    pub app: &'static str,
    pub version: &'static str,
    pub protocol: u32,
    pub engine_state: String,
    pub buffered_secs: f64,
    pub target_lookback_secs: u16,
    pub system_volume_pct: u8,
    pub mic_volume_pct: u8,
    pub mic_muted: bool,
    pub mic_mode: String,
    pub mic_dsp_enabled: bool,
    pub mic_dsp_preset: String,
    pub auto_duck_enabled: bool,
    pub system_audio_db: f32,
    pub mic_audio_db: f32,
    pub mic_comp_gr_db: f32,
    pub system_duck_db: f32,
    pub routing_matrix_enabled: bool,
    pub active_profile: String,
    pub mixer_channel_db: [f32; 6],
    pub mixer_submix_db: [f32; 5],
    pub bus_muted: [bool; 5],
    pub bus_volume_pct: [u8; 5],
    pub vst3_enabled: bool,
    pub vst3_slots: Vec<replay_core::Vst3SlotRuntimeStatus>,
}

impl ControlApiSnapshot {
    #[must_use]
    pub fn from_live(status: &EngineStatus, cfg: &AppConfig) -> Self {
        let state_label = match &status.state {
            replay_core::EngineState::Stopped => "stopped".to_string(),
            replay_core::EngineState::Starting => "starting".to_string(),
            replay_core::EngineState::Running => "running".to_string(),
            replay_core::EngineState::WaitingForTarget(target) => format!("waiting:{target}"),
            replay_core::EngineState::Error(e) => format!("error:{e}"),
        };
        Self {
            app: "wisp",
            version: replay_core::APP_VERSION,
            protocol: 1,
            engine_state: state_label,
            buffered_secs: status.buffered_secs,
            target_lookback_secs: status.target_lookback_secs,
            system_volume_pct: cfg.system_volume_pct,
            mic_volume_pct: cfg.mic_volume_pct,
            mic_muted: !cfg.mic_mode.is_enabled(),
            mic_mode: format!("{:?}", cfg.mic_mode),
            mic_dsp_enabled: cfg.mic_dsp.enabled,
            mic_dsp_preset: format!("{:?}", cfg.mic_dsp.preset),
            auto_duck_enabled: cfg.auto_duck.enabled,
            system_audio_db: status.system_audio_db,
            mic_audio_db: status.mic_audio_db,
            mic_comp_gr_db: status.mic_comp_gr_db,
            system_duck_db: status.system_duck_db,
            routing_matrix_enabled: cfg.routing_matrix.enabled,
            active_profile: format!("{:?}", cfg.routing_matrix.active_profile),
            mixer_channel_db: status.mixer_channel_db,
            mixer_submix_db: status.mixer_submix_db,
            bus_muted: std::array::from_fn(|i| cfg.routing_matrix.buses[i].muted),
            bus_volume_pct: std::array::from_fn(|i| cfg.routing_matrix.buses[i].master_volume_pct),
            vst3_enabled: cfg.vst3_rack.enabled,
            vst3_slots: status.vst3_slots.clone(),
        }
    }
}

/// Callback pair connecting [`ControlApiServer`] to the engine daemon (or deterministic test harness).
pub struct ControlApiCallbacks {
    pub on_get_snapshot: Arc<dyn Fn() -> ControlApiSnapshot + Send + Sync>,
    pub on_action: Arc<dyn Fn(RemoteControlAction) -> Result<String, String> + Send + Sync>,
    pub on_ws_count_changed: Arc<dyn Fn(usize) + Send + Sync>,
}

#[derive(Clone, Copy)]
struct ServerLimits {
    max_conns: usize,
    max_ws_clients: usize,
    request_deadline: Duration,
    keep_alive_idle: Duration,
    keep_alive_max_requests: usize,
    ws_write_timeout: Duration,
    ws_frame_read_deadline: Duration,
    ws_meter_refresh: Duration,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_conns: MAX_CONCURRENT_CONNS,
            max_ws_clients: MAX_WS_CLIENTS,
            request_deadline: HTTP_TOTAL_REQUEST_DEADLINE,
            keep_alive_idle: HTTP_KEEP_ALIVE_IDLE_TIMEOUT,
            keep_alive_max_requests: HTTP_KEEP_ALIVE_MAX_REQUESTS,
            ws_write_timeout: WS_WRITE_TIMEOUT,
            ws_frame_read_deadline: WS_FRAME_READ_DEADLINE,
            ws_meter_refresh: WS_METER_REFRESH_INTERVAL,
        }
    }
}

#[derive(Clone)]
struct CachedState {
    rev: u64,
    status_json: Arc<String>,
    http_status_body: Arc<String>,
    ws_state_frame: Arc<Vec<u8>>,
}

struct CoalescedStateCache {
    built_rev: u64,
    built_at: Instant,
    entry: Option<CachedState>,
}

impl CoalescedStateCache {
    fn new() -> Self {
        Self {
            built_rev: 0,
            built_at: Instant::now() - Duration::from_secs(10),
            entry: None,
        }
    }
}

enum WsOutbound {
    Preframed {
        bytes: Vec<u8>,
        ack_rev: Option<u64>,
    },
}

struct WsSessionState {
    closed: bool,
    command_in_flight: bool,
    pending_state_rev: u64,
    outbound: VecDeque<WsOutbound>,
    close_code: Option<u16>,
}

struct WsSessionSignal {
    id: u64,
    closed: AtomicBool,
    mu: Mutex<WsSessionState>,
    cv: Condvar,
    shutdown_stream: TcpStream,
}

struct WsSessionRegistry {
    closed: bool,
    next_id: u64,
    sessions: Vec<Arc<WsSessionSignal>>,
}

struct ServerShared {
    bound_port: u16,
    token: String,
    health_body: String,
    limits: ServerLimits,
    callbacks: ControlApiCallbacks,
    stop: AtomicBool,
    ws_clients: AtomicUsize,
    state_rev: AtomicU64,
    state_cache: Mutex<CoalescedStateCache>,
    ws_sessions: Mutex<WsSessionRegistry>,
}

impl ServerShared {
    fn bump_state_rev_raw(&self) -> u64 {
        self.state_rev.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn notify_ws_sessions(&self, rev: u64, exclude_id: Option<u64>) {
        // Clone the tiny session list (<= 16 Arcs) and drop the registry lock BEFORE touching any
        // per-session mutex so no two locks are ever held simultaneously.
        let targets: Vec<Arc<WsSessionSignal>> = {
            let reg = self
                .ws_sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if reg.sessions.is_empty() {
                return;
            }
            reg.sessions.clone()
        };
        for sess in targets {
            if exclude_id == Some(sess.id) {
                continue;
            }
            let mut st = sess.mu.lock().unwrap_or_else(PoisonError::into_inner);
            if rev > st.pending_state_rev {
                st.pending_state_rev = rev;
            }
            sess.cv.notify_one();
        }
    }

    fn bump_state_rev(&self) -> u64 {
        let next = self.bump_state_rev_raw();
        self.notify_ws_sessions(next, None);
        next
    }

    fn register_ws_session(&self, shutdown_stream: TcpStream) -> Option<Arc<WsSessionSignal>> {
        let mut reg = self
            .ws_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if reg.closed || self.stop.load(Ordering::Acquire) {
            return None;
        }
        let id = reg.next_id;
        reg.next_id = reg.next_id.wrapping_add(1).max(1);
        let sig = Arc::new(WsSessionSignal {
            id,
            closed: AtomicBool::new(false),
            mu: Mutex::new(WsSessionState {
                closed: false,
                command_in_flight: false,
                pending_state_rev: 0,
                outbound: VecDeque::with_capacity(4),
                close_code: None,
            }),
            cv: Condvar::new(),
            shutdown_stream,
        });
        reg.sessions.push(Arc::clone(&sig));
        Some(sig)
    }

    fn unregister_ws_session(&self, id: u64) {
        let mut reg = self
            .ws_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pos) = reg.sessions.iter().position(|s| s.id == id) {
            reg.sessions.swap_remove(pos);
        }
    }

    fn begin_ws_shutdown(&self) {
        let sessions: Vec<Arc<WsSessionSignal>> = {
            let mut reg = self
                .ws_sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            reg.closed = true;
            std::mem::take(&mut reg.sessions)
        };
        for sess in sessions {
            sess.closed.store(true, Ordering::Release);
            {
                let mut st = sess.mu.lock().unwrap_or_else(PoisonError::into_inner);
                st.closed = true;
                st.outbound.clear();
                sess.cv.notify_one();
            }
            let _ = sess.shutdown_stream.shutdown(Shutdown::Both);
        }
    }

    /// Return a coalesced snapshot shared across HTTP `GET /api/v1/status` and all connected
    /// WebSocket clients, re-serializing only when `state_rev` changed or the throttled meter
    /// refresh interval elapsed.
    fn get_coalesced_state(&self, force_refresh: bool) -> CachedState {
        let mut cache = self
            .state_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let cur_rev = self.state_rev.load(Ordering::Acquire);
        let stale = force_refresh
            || cache.entry.is_none()
            || cache.built_rev != cur_rev
            || cache.built_at.elapsed() >= self.limits.ws_meter_refresh;
        if stale {
            let snap = (self.callbacks.on_get_snapshot)();
            let status_json = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
            let mut http_body = String::with_capacity(status_json.len() + 24);
            http_body.push_str(r#"{"ok":true,"status":"#);
            http_body.push_str(&status_json);
            http_body.push('}');

            let mut ws_raw = String::with_capacity(status_json.len() + 48);
            {
                use std::fmt::Write as _;
                let _ = write!(
                    ws_raw,
                    r#"{{"event":"state","rev":{cur_rev},"status":{status_json}}}"#
                );
            }
            let ws_json = bound_outbound_ws_json(ws_raw, "state", Some(cur_rev), None);
            let mut ws_frame = Vec::with_capacity(ws_json.len() + 4);
            let _ = encode_ws_frame_into(&mut ws_frame, 0x1, ws_json.as_bytes());

            cache.built_rev = cur_rev;
            cache.built_at = Instant::now();
            cache.entry = Some(CachedState {
                rev: cur_rev,
                status_json: Arc::new(status_json),
                http_status_body: Arc::new(http_body),
                ws_state_frame: Arc::new(ws_frame),
            });
        }
        cache
            .entry
            .as_ref()
            .expect("coalesced state cache populated")
            .clone()
    }
}

struct ConnPoolState {
    closed: bool,
    pending: VecDeque<TcpStream>,
    busy_workers: usize,
    spawned_workers: usize,
    active_streams: Vec<(u64, TcpStream)>,
    next_conn_id: u64,
    next_worker_id: u64,
}

struct ConnPool {
    max_conns: usize,
    shared: Arc<ServerShared>,
    state: Mutex<ConnPoolState>,
    available: Condvar,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl ConnPool {
    fn new(shared: Arc<ServerShared>) -> Arc<Self> {
        let cap = shared.limits.max_conns.max(1);
        Arc::new(Self {
            max_conns: cap,
            shared,
            state: Mutex::new(ConnPoolState {
                closed: false,
                pending: VecDeque::with_capacity(cap),
                busy_workers: 0,
                spawned_workers: 0,
                active_streams: Vec::with_capacity(cap),
                next_conn_id: 1,
                next_worker_id: 1,
            }),
            available: Condvar::new(),
            workers: Mutex::new(Vec::with_capacity(cap)),
        })
    }

    fn dispatch(self: &Arc<Self>, stream: TcpStream) -> Result<(), TcpStream> {
        let worker_id = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.closed {
                return Ok(());
            }
            let in_flight = st.pending.len().saturating_add(st.busy_workers);
            if in_flight >= self.max_conns {
                return Err(stream);
            }
            st.pending.push_back(stream);
            let idle_workers = st.spawned_workers.saturating_sub(st.busy_workers);
            let should_spawn =
                st.pending.len() > idle_workers && st.spawned_workers < self.max_conns;
            let id = if should_spawn {
                st.spawned_workers += 1;
                let id = st.next_worker_id;
                st.next_worker_id = st.next_worker_id.wrapping_add(1).max(1);
                Some(id)
            } else {
                None
            };
            self.available.notify_one();
            id
        };

        if let Some(id) = worker_id {
            let pool = Arc::clone(self);
            match thread::Builder::new()
                .name(format!("wisp-ctrl-worker-{id}"))
                .spawn(move || run_conn_worker(pool))
            {
                Ok(handle) => {
                    let mut workers = self.workers.lock().unwrap_or_else(PoisonError::into_inner);
                    workers.retain(|h| !h.is_finished());
                    workers.push(handle);
                }
                Err(err) => {
                    warn!(error = %err, "failed to spawn Control API worker thread");
                    let orphaned = {
                        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                        st.spawned_workers = st.spawned_workers.saturating_sub(1);
                        if st.spawned_workers == 0 {
                            st.pending.pop_back()
                        } else {
                            None
                        }
                    };
                    if let Some(s) = orphaned {
                        reject_overloaded(s);
                    }
                }
            }
        }
        Ok(())
    }

    /// Allow HTTP/1.1 keep-alive only when sufficient free slots remain so idle persistent
    /// connections cannot starve incoming bursts under load.
    fn should_allow_keep_alive(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.closed {
            return false;
        }
        let in_flight = st.pending.len().saturating_add(st.busy_workers);
        let headroom = KEEP_ALIVE_HEADROOM_SLOTS.min(self.max_conns / 2);
        in_flight <= self.max_conns.saturating_sub(headroom)
    }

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
    fn spawned_workers(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .spawned_workers
    }
}

struct WorkerLifetimeGuard<'a> {
    pool: &'a ConnPool,
    disarmed: bool,
}

impl WorkerLifetimeGuard<'_> {
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for WorkerLifetimeGuard<'_> {
    fn drop(&mut self) {
        if self.disarmed {
            return;
        }
        let orphaned: Vec<TcpStream> = {
            let mut st = self
                .pool
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            st.spawned_workers = st.spawned_workers.saturating_sub(1);
            if st.spawned_workers == 0 && !st.closed {
                st.pending.drain(..).collect()
            } else {
                Vec::new()
            }
        };
        for stream in orphaned {
            reject_overloaded(stream);
        }
    }
}

struct BusyWorkerGuard<'a> {
    pool: &'a ConnPool,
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
    pool: &'a ConnPool,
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

fn reject_overloaded(mut stream: TcpStream) {
    // Non-blocking best-effort 503 so connection floods never block accept().
    let _ = stream.set_nodelay(true);
    let _ = stream.set_nonblocking(true);
    let _ = stream.write(HTTP_503_OVERLOADED_RESPONSE);
    // Drain already-buffered request bytes (bounded, non-blocking) and half-close writes before
    // dropping so Windows Winsock sends a clean FIN rather than a TCP RST that wipes the 503.
    let mut drain = [0_u8; 4096];
    for _ in 0..4 {
        match stream.read(&mut drain) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    let _ = stream.shutdown(Shutdown::Write);
}

fn run_conn_worker(pool: Arc<ConnPool>) {
    let mut lifetime_guard = WorkerLifetimeGuard {
        pool: &pool,
        disarmed: false,
    };
    let mut bufs = WorkerBuffers::new();

    loop {
        let (stream, conn_id) = {
            let mut st = pool.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if st.closed {
                    return;
                }
                if let Some(stream) = st.pending.pop_front() {
                    st.busy_workers += 1;
                    let conn_id = st.next_conn_id;
                    st.next_conn_id = st.next_conn_id.wrapping_add(1).max(1);
                    if let Ok(cloned) = stream.try_clone() {
                        st.active_streams.push((conn_id, cloned));
                    }
                    break (stream, conn_id);
                }
                let (next_st, timeout_res) = pool
                    .available
                    .wait_timeout(st, WORKER_IDLE_RETIRE_TIMEOUT)
                    .unwrap_or_else(PoisonError::into_inner);
                st = next_st;
                if timeout_res.timed_out() && st.pending.is_empty() && !st.closed {
                    st.spawned_workers = st.spawned_workers.saturating_sub(1);
                    lifetime_guard.disarm();
                    return;
                }
            }
        };

        let _busy_guard = BusyWorkerGuard { pool: &pool };
        let _stream_guard = ActiveStreamGuard {
            pool: &pool,
            conn_id,
        };
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            handle_connection(stream, &pool, &mut bufs);
        }));
        if outcome.is_err() {
            warn!("Control API worker recovered from unexpected panic while handling connection");
        }
        bufs.shrink_if_oversized();
    }
}

struct WorkerBuffers {
    raw: Vec<u8>,
    write: Vec<u8>,
    body: String,
    chunk: [u8; 4096],
}

impl WorkerBuffers {
    fn new() -> Self {
        Self {
            raw: Vec::with_capacity(4096),
            write: Vec::with_capacity(4096),
            body: String::with_capacity(2048),
            chunk: [0_u8; 4096],
        }
    }

    fn shrink_if_oversized(&mut self) {
        if self.raw.capacity() > 16 * 1024 {
            self.raw.clear();
            self.raw.shrink_to(4096);
        }
        if self.write.capacity() > 16 * 1024 {
            self.write.clear();
            self.write.shrink_to(4096);
        }
        if self.body.capacity() > 16 * 1024 {
            self.body.clear();
            self.body.shrink_to(2048);
        }
    }
}

/// Running loopback HTTP JSON + WebSocket control server. Dropping cleanly closes the listener
/// and terminates all active client threads.
pub struct ControlApiServer {
    addr: SocketAddr,
    port_cfg: u16,
    shared: Arc<ServerShared>,
    pool: Arc<ConnPool>,
    listener_exited: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl ControlApiServer {
    pub fn start(
        cfg: &RemoteControlConfig,
        callbacks: ControlApiCallbacks,
    ) -> Result<Self, RemoteControlStatus> {
        Self::start_with_limits(cfg, callbacks, ServerLimits::default())
    }

    fn start_with_limits(
        cfg: &RemoteControlConfig,
        callbacks: ControlApiCallbacks,
        limits: ServerLimits,
    ) -> Result<Self, RemoteControlStatus> {
        let token = cfg.auth_token.trim().to_string();
        if token.is_empty() {
            return Err(RemoteControlStatus::Error {
                detail: "Control API requires a non-empty auth_token (fail-closed)".into(),
            });
        }
        let bind_addr = SocketAddr::from(([127, 0, 0, 1], cfg.port));
        let listener = match TcpListener::bind(bind_addr) {
            Ok(l) => l,
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                return Err(RemoteControlStatus::PortInUse { port: cfg.port });
            }
            Err(err) => {
                return Err(RemoteControlStatus::Error {
                    detail: format!("bind 127.0.0.1:{} failed: {err}", cfg.port),
                });
            }
        };
        let addr = listener
            .local_addr()
            .map_err(|err| RemoteControlStatus::Error {
                detail: format!("local_addr failed: {err}"),
            })?;

        let health_body = serde_json::json!({
            "ok": true,
            "app": "wisp",
            "version": replay_core::APP_VERSION,
            "protocol": 1,
            "auth_required": true,
        })
        .to_string();

        let shared = Arc::new(ServerShared {
            bound_port: addr.port(),
            token,
            health_body,
            limits,
            callbacks,
            stop: AtomicBool::new(false),
            ws_clients: AtomicUsize::new(0),
            state_rev: AtomicU64::new(1),
            state_cache: Mutex::new(CoalescedStateCache::new()),
            ws_sessions: Mutex::new(WsSessionRegistry {
                closed: false,
                next_id: 1,
                sessions: Vec::with_capacity(limits.max_ws_clients.min(MAX_WS_CLIENTS)),
            }),
        });
        let pool = ConnPool::new(Arc::clone(&shared));
        let listener_exited = Arc::new(AtomicBool::new(false));
        let shared_bg = Arc::clone(&shared);
        let pool_bg = Arc::clone(&pool);
        let exited_bg = Arc::clone(&listener_exited);

        info!(
            port = addr.port(),
            "started localhost Control API (HTTP + WebSocket, loopback-only, fail-closed auth)"
        );

        let join = thread::Builder::new()
            .name("wisp-control-api".into())
            .spawn(move || {
                let _ = listener.set_nonblocking(false);
                for incoming in listener.incoming() {
                    if shared_bg.stop.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        continue;
                    };
                    if shared_bg.stop.load(Ordering::Acquire) {
                        break;
                    }
                    let _ = stream.set_nodelay(true);
                    if let Err(excess_stream) = pool_bg.dispatch(stream)
                        && !shared_bg.stop.load(Ordering::Acquire)
                    {
                        reject_overloaded(excess_stream);
                    }
                }
                exited_bg.store(true, Ordering::Release);
                drop(listener);
                shared_bg.begin_ws_shutdown();
                pool_bg.shutdown_and_join();
            })
            .map_err(|err| RemoteControlStatus::Error {
                detail: format!("spawn control API thread failed: {err}"),
            })?;

        Ok(Self {
            addr,
            port_cfg: cfg.port,
            shared,
            pool,
            listener_exited,
            join: Some(join),
        })
    }

    #[cfg(test)]
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[cfg(test)]
    fn spawned_workers(&self) -> usize {
        self.pool.spawned_workers()
    }

    #[must_use]
    pub fn matches_config(&self, cfg: &RemoteControlConfig) -> bool {
        self.port_cfg == cfg.port && self.shared.token == cfg.auth_token.trim()
    }

    /// Notify connected WebSocket subscribers that engine/config state changed.
    pub fn notify_state_changed(&self) {
        self.shared.bump_state_rev();
    }

    #[must_use]
    pub fn ws_client_count(&self) -> usize {
        self.shared.ws_clients.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn status(&self) -> RemoteControlStatus {
        RemoteControlStatus::Listening {
            port: self.addr.port(),
            ws_clients: self.ws_client_count(),
        }
    }

    fn stop_inner(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.begin_ws_shutdown();
        self.pool.begin_shutdown();
        if let Some(j) = self.join.take() {
            if !self.listener_exited.load(Ordering::Acquire) {
                let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
            }
            let _ = j.join();
        }
    }
}

impl Drop for ControlApiServer {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

struct ParsedHttpRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct HttpParseError {
    status: u16,
    reason: &'static str,
    detail: &'static str,
}

fn is_rfc7230_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn is_single_occurrence_security_header(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "origin"
            | "authorization"
            | "x-wisp-token"
            | "content-length"
            | "upgrade"
            | "sec-websocket-key"
            | "sec-websocket-version"
    )
}

fn header_has_token_ci(value: &str, expected: &str) -> bool {
    value
        .split(',')
        .any(|tok| tok.trim().eq_ignore_ascii_case(expected))
}

/// Validate RFC 6455 Section 4.1 `Sec-WebSocket-Key`: standard Base64 encoding of exact 16 bytes.
fn is_valid_websocket_key(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.len() != 24 {
        return false;
    }
    base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .is_ok_and(|bytes| bytes.len() == 16)
}

enum ReadHttpOutcome {
    Request(ParsedHttpRequest),
    CloseQuietly,
    Error(HttpParseError),
}

fn read_http_request(
    stream: &mut TcpStream,
    bufs: &mut WorkerBuffers,
    stop: &AtomicBool,
    request_deadline_dur: Duration,
    idle_wait_dur: Option<Duration>,
    current_timeout: &mut Option<Duration>,
) -> ReadHttpOutcome {
    bufs.raw.clear();

    // For subsequent requests on a keep-alive connection, wait up to `idle_wait_dur` for the
    // first byte. Clean EOF or idle expiry closes the connection quietly without a 408 error.
    let deadline = if let Some(idle_dur) = idle_wait_dur {
        let idle_deadline = Instant::now() + idle_dur;
        loop {
            if stop.load(Ordering::Acquire) {
                return ReadHttpOutcome::CloseQuietly;
            }
            let Some(remaining) = idle_deadline.checked_duration_since(Instant::now()) else {
                return ReadHttpOutcome::CloseQuietly;
            };
            if remaining.is_zero() {
                return ReadHttpOutcome::CloseQuietly;
            }
            let slice = remaining
                .min(HTTP_READ_SLICE_TIMEOUT)
                .max(Duration::from_millis(1));
            if *current_timeout != Some(slice) {
                let _ = stream.set_read_timeout(Some(slice));
                *current_timeout = Some(slice);
            }
            match stream.read(&mut bufs.chunk) {
                Ok(0) => return ReadHttpOutcome::CloseQuietly,
                Ok(n) => {
                    bufs.raw.extend_from_slice(&bufs.chunk[..n]);
                    break Instant::now() + request_deadline_dur;
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(_) => return ReadHttpOutcome::CloseQuietly,
            }
        }
    } else {
        Instant::now() + request_deadline_dur
    };

    let mut scan_from = 0usize;
    let header_end = loop {
        if let Some(rel_pos) = bufs.raw[scan_from..]
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
        {
            let pos = scan_from + rel_pos;
            if pos > MAX_HTTP_HEADER_BYTES {
                return ReadHttpOutcome::Error(HttpParseError {
                    status: 431,
                    reason: "Request Header Fields Too Large",
                    detail: "HTTP headers exceed 16 KiB limit",
                });
            }
            break pos;
        }
        if bufs.raw.len() > MAX_HTTP_HEADER_BYTES {
            return ReadHttpOutcome::Error(HttpParseError {
                status: 431,
                reason: "Request Header Fields Too Large",
                detail: "HTTP headers exceed 16 KiB limit",
            });
        }
        scan_from = bufs.raw.len().saturating_sub(3);

        if stop.load(Ordering::Acquire) {
            return ReadHttpOutcome::CloseQuietly;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return ReadHttpOutcome::Error(HttpParseError {
                status: 408,
                reason: "Request Timeout",
                detail: "HTTP request timed out before complete headers",
            });
        };
        if remaining.is_zero() {
            return ReadHttpOutcome::Error(HttpParseError {
                status: 408,
                reason: "Request Timeout",
                detail: "HTTP request timed out before complete headers",
            });
        }
        let slice = remaining
            .min(HTTP_READ_SLICE_TIMEOUT)
            .max(Duration::from_millis(1));
        if *current_timeout != Some(slice) {
            let _ = stream.set_read_timeout(Some(slice));
            *current_timeout = Some(slice);
        }

        let n = match stream.read(&mut bufs.chunk) {
            Ok(0) => {
                if bufs.raw.is_empty() {
                    return ReadHttpOutcome::CloseQuietly;
                }
                return ReadHttpOutcome::Error(HttpParseError {
                    status: 400,
                    reason: "Bad Request",
                    detail: "unexpected EOF before HTTP headers",
                });
            }
            Ok(n) => n,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => {
                if bufs.raw.is_empty() {
                    return ReadHttpOutcome::CloseQuietly;
                }
                return ReadHttpOutcome::Error(HttpParseError {
                    status: 400,
                    reason: "Bad Request",
                    detail: "connection read failed before complete HTTP headers",
                });
            }
        };
        bufs.raw.extend_from_slice(&bufs.chunk[..n]);
    };

    let (method, path, headers, content_len) = match parse_http_head(&bufs.raw[..header_end]) {
        Ok(v) => v,
        Err(err) => return ReadHttpOutcome::Error(err),
    };

    let body_start = header_end + 4;
    let Some(expected_total) = body_start.checked_add(content_len) else {
        return ReadHttpOutcome::Error(HttpParseError {
            status: 413,
            reason: "Payload Too Large",
            detail: "request body exceeds 64 KiB limit",
        });
    };
    if bufs.raw.len() > expected_total {
        return ReadHttpOutcome::Error(HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "request body contains unexpected bytes beyond Content-Length",
        });
    }
    while bufs.raw.len() < expected_total {
        if stop.load(Ordering::Acquire) {
            return ReadHttpOutcome::CloseQuietly;
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return ReadHttpOutcome::Error(HttpParseError {
                status: 408,
                reason: "Request Timeout",
                detail: "HTTP request timed out before complete body",
            });
        };
        if remaining.is_zero() {
            return ReadHttpOutcome::Error(HttpParseError {
                status: 408,
                reason: "Request Timeout",
                detail: "HTTP request timed out before complete body",
            });
        }
        let slice = remaining
            .min(HTTP_READ_SLICE_TIMEOUT)
            .max(Duration::from_millis(1));
        if *current_timeout != Some(slice) {
            let _ = stream.set_read_timeout(Some(slice));
            *current_timeout = Some(slice);
        }

        let rem = expected_total - bufs.raw.len();
        let to_read = rem.min(bufs.chunk.len());
        let n = match stream.read(&mut bufs.chunk[..to_read]) {
            Ok(0) => {
                return ReadHttpOutcome::Error(HttpParseError {
                    status: 400,
                    reason: "Bad Request",
                    detail: "unexpected EOF before Content-Length bytes received",
                });
            }
            Ok(n) => n,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => {
                return ReadHttpOutcome::Error(HttpParseError {
                    status: 400,
                    reason: "Bad Request",
                    detail: "truncated request body",
                });
            }
        };
        bufs.raw.extend_from_slice(&bufs.chunk[..n]);
    }
    if method == "GET" && content_len > 0 {
        return ReadHttpOutcome::Error(HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "GET requests must not include a request body",
        });
    }

    let body = if content_len == 0 {
        Vec::new()
    } else {
        bufs.raw[body_start..expected_total].to_vec()
    };

    ReadHttpOutcome::Request(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn parse_http_head(
    head_bytes: &[u8],
) -> Result<(String, String, HashMap<String, String>, usize), HttpParseError> {
    let head_str = std::str::from_utf8(head_bytes).map_err(|_| HttpParseError {
        status: 400,
        reason: "Bad Request",
        detail: "HTTP headers must be valid UTF-8",
    })?;
    let mut lines = head_str.split("\r\n");
    let req_line = lines.next().ok_or(HttpParseError {
        status: 400,
        reason: "Bad Request",
        detail: "missing HTTP request line",
    })?;
    let mut parts = req_line.split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "malformed HTTP/1.1 request line",
        });
    };
    if method.is_empty() || target.is_empty() || version.is_empty() {
        return Err(HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "malformed HTTP/1.1 request line",
        });
    }

    if !is_rfc7230_token(method) {
        return Err(HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "invalid HTTP method token",
        });
    }
    if version != "HTTP/1.1" {
        return Err(HttpParseError {
            status: 505,
            reason: "HTTP Version Not Supported",
            detail: "only HTTP/1.1 is supported",
        });
    }
    if !matches!(method, "GET" | "POST") {
        return Err(HttpParseError {
            status: 405,
            reason: "Method Not Allowed",
            detail: "only GET and POST methods are supported",
        });
    }
    if !target.starts_with('/') || target.bytes().any(|b| b < 0x21 || b == 0x7F) {
        return Err(HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "invalid origin-form request target",
        });
    }

    let path = match target.split_once('?') {
        Some((p, _)) => p.to_string(),
        None => target.to_string(),
    };

    let mut headers: HashMap<String, String> = HashMap::new();
    for line in lines {
        if line.is_empty() || line.starts_with(' ') || line.starts_with('\t') {
            return Err(HttpParseError {
                status: 400,
                reason: "Bad Request",
                detail: "obsolete folded or empty header line rejected",
            });
        }
        let Some((raw_k, raw_v)) = line.split_once(':') else {
            return Err(HttpParseError {
                status: 400,
                reason: "Bad Request",
                detail: "malformed HTTP header missing colon",
            });
        };
        if raw_k.ends_with([' ', '\t']) || !is_rfc7230_token(raw_k) {
            return Err(HttpParseError {
                status: 400,
                reason: "Bad Request",
                detail: "invalid HTTP header name",
            });
        }
        let key = raw_k.to_ascii_lowercase();
        let val = raw_v.trim();
        if val.bytes().any(|b| b < 0x20 && b != b'\t' || b == 0x7F) {
            return Err(HttpParseError {
                status: 400,
                reason: "Bad Request",
                detail: "invalid control character in HTTP header value",
            });
        }
        if key == "transfer-encoding" {
            return Err(HttpParseError {
                status: 501,
                reason: "Not Implemented",
                detail: "Transfer-Encoding is not supported; use explicit Content-Length",
            });
        }
        if let Some(prev) = headers.get_mut(&key) {
            if is_single_occurrence_security_header(&key) {
                return Err(HttpParseError {
                    status: 400,
                    reason: "Bad Request",
                    detail: "duplicate security-sensitive or framing HTTP header rejected",
                });
            }
            prev.push_str(", ");
            prev.push_str(val);
        } else {
            headers.insert(key, val.to_string());
        }
    }

    let content_len = if let Some(cl_raw) = headers.get("content-length") {
        if cl_raw.is_empty() || !cl_raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(HttpParseError {
                status: 400,
                reason: "Bad Request",
                detail: "invalid Content-Length header",
            });
        }
        let parsed = cl_raw.parse::<usize>().map_err(|_| HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "Content-Length integer overflow",
        })?;
        if parsed > MAX_HTTP_BODY_BYTES {
            return Err(HttpParseError {
                status: 413,
                reason: "Payload Too Large",
                detail: "request body exceeds 64 KiB limit",
            });
        }
        parsed
    } else {
        0
    };

    Ok((method.to_string(), path, headers, content_len))
}

/// DNS-rebinding defense: require `Host` to be strictly loopback (`127.0.0.1`, `localhost`, or
/// `[::1]`) matching `bound_port` whenever a port is supplied.
#[must_use]
fn is_valid_loopback_host(host_opt: Option<&str>, bound_port: u16) -> bool {
    let Some(raw) = host_opt else {
        return false;
    };
    let h = raw.trim().to_ascii_lowercase();
    let p = bound_port.to_string();
    h == "127.0.0.1"
        || h == "localhost"
        || h == "[::1]"
        || h == format!("127.0.0.1:{p}")
        || h == format!("localhost:{p}")
        || h == format!("[::1]:{p}")
}

/// Cross-site request defense: allow absent `Origin` (CLI / Stream Deck / MIDI bridges) or
/// strictly loopback HTTP(S) origins (`127.0.0.1`, `localhost`, `[::1]`).
#[must_use]
fn is_valid_loopback_origin(origin_opt: Option<&str>) -> bool {
    let Some(raw) = origin_opt else {
        return true;
    };
    let o = raw.trim().to_ascii_lowercase();
    let Some(rest) = o
        .strip_prefix("http://")
        .or_else(|| o.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if let Some(tail) = authority.strip_prefix("[::1]") {
        return tail.is_empty() || (tail.starts_with(':') && tail[1..].parse::<u16>().is_ok());
    }
    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if host != "127.0.0.1" && host != "localhost" {
        return false;
    }
    port_opt.is_none_or(|p| p.parse::<u16>().is_ok())
}

/// Fail-closed constant-time header-only token verification (`empty expected_token` ALWAYS returns
/// `false`). URL query parameters are intentionally NOT accepted to prevent URL/Referer/log leaks.
#[must_use]
fn verify_auth(expected_token: &str, req: &ParsedHttpRequest) -> bool {
    let expected = expected_token.trim();
    if expected.is_empty() {
        return false;
    }
    if let Some(auth) = req.headers.get("authorization")
        && let Some(bearer) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        && constant_time_eq(bearer.trim().as_bytes(), expected.as_bytes())
    {
        return true;
    }
    if let Some(hdr) = req.headers.get("x-wisp-token")
        && constant_time_eq(hdr.trim().as_bytes(), expected.as_bytes())
    {
        return true;
    }
    false
}

#[derive(Clone, Copy)]
enum KeepAliveHeader {
    Close,
    KeepAlive {
        idle_secs: u64,
        remaining_reqs: usize,
    },
}

fn write_http_json_with_headers(
    stream: &mut TcpStream,
    write_buf: &mut Vec<u8>,
    status_code: u16,
    reason: &str,
    extra_headers: &str,
    body_json: &str,
    keep_alive: KeepAliveHeader,
) -> io::Result<()> {
    write_buf.clear();
    let _ = write!(
        write_buf,
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n{extra_headers}",
        body_json.len()
    );
    match keep_alive {
        KeepAliveHeader::KeepAlive {
            idle_secs,
            remaining_reqs,
        } => {
            let _ = write!(
                write_buf,
                "Connection: keep-alive\r\nKeep-Alive: timeout={idle_secs}, max={remaining_reqs}\r\n\r\n"
            );
        }
        KeepAliveHeader::Close => {
            write_buf.extend_from_slice(b"Connection: close\r\n\r\n");
        }
    }
    write_buf.extend_from_slice(body_json.as_bytes());
    stream.write_all(write_buf)
}

fn close_http_stream_gracefully(stream: &mut TcpStream) {
    // Non-blocking drain of any already-buffered unread bytes + write-side FIN prevents Windows
    // Winsock from emitting a TCP RST that wipes an error response (`400`/`413`/`431`/`408`).
    let _ = stream.set_nonblocking(true);
    let mut drain = [0_u8; 4096];
    for _ in 0..4 {
        match stream.read(&mut drain) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    let _ = stream.shutdown(Shutdown::Write);
}

fn write_http_error_and_close(
    stream: &mut TcpStream,
    write_buf: &mut Vec<u8>,
    status_code: u16,
    reason: &str,
    extra_headers: &str,
    body_json: &str,
) {
    let _ = stream.set_write_timeout(Some(HTTP_ERROR_WRITE_TIMEOUT));
    let _ = write_http_json_with_headers(
        stream,
        write_buf,
        status_code,
        reason,
        extra_headers,
        body_json,
        KeepAliveHeader::Close,
    );
    close_http_stream_gracefully(stream);
}

struct WsClientSlotGuard<'a> {
    shared: &'a ServerShared,
    notified_connect: bool,
}

impl Drop for WsClientSlotGuard<'_> {
    fn drop(&mut self) {
        let after = self
            .shared
            .ws_clients
            .fetch_sub(1, Ordering::AcqRel)
            .saturating_sub(1);
        if self.notified_connect {
            (self.shared.callbacks.on_ws_count_changed)(after);
            debug!(
                ws_clients = after,
                "localhost Control API WebSocket disconnected"
            );
        }
    }
}

fn handle_connection(mut stream: TcpStream, pool: &ConnPool, bufs: &mut WorkerBuffers) {
    let shared = &pool.shared;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(HTTP_WRITE_TIMEOUT));

    let max_reqs = shared.limits.keep_alive_max_requests.max(1);
    let idle_secs = shared.limits.keep_alive_idle.as_secs().max(1);
    let mut read_timeout: Option<Duration> = None;

    for req_index in 0..max_reqs {
        if shared.stop.load(Ordering::Acquire) {
            return;
        }
        let idle_wait = if req_index == 0 {
            None
        } else {
            Some(shared.limits.keep_alive_idle)
        };
        let req = match read_http_request(
            &mut stream,
            bufs,
            &shared.stop,
            shared.limits.request_deadline,
            idle_wait,
            &mut read_timeout,
        ) {
            ReadHttpOutcome::Request(r) => r,
            ReadHttpOutcome::CloseQuietly => return,
            ReadHttpOutcome::Error(err) => {
                let extra = if err.status == 405 {
                    "Allow: GET, POST\r\n"
                } else {
                    ""
                };
                let body = serde_json::json!({
                    "ok": false,
                    "error": err.detail,
                })
                .to_string();
                write_http_error_and_close(
                    &mut stream,
                    &mut bufs.write,
                    err.status,
                    err.reason,
                    extra,
                    &body,
                );
                return;
            }
        };

        // Enforce Host header loopback check on every request (DNS-rebinding defense).
        if !is_valid_loopback_host(
            req.headers.get("host").map(String::as_str),
            shared.bound_port,
        ) {
            write_http_error_and_close(
                &mut stream,
                &mut bufs.write,
                403,
                "Forbidden",
                "",
                r#"{"ok":false,"error":"forbidden: Host header must be loopback"}"#,
            );
            return;
        }

        let client_wants_close = req
            .headers
            .get("connection")
            .is_some_and(|v| header_has_token_ci(v, "close"));
        let remaining_reqs = max_reqs.saturating_sub(req_index + 1);
        let can_keep_alive = !client_wants_close
            && remaining_reqs > 0
            && !shared.stop.load(Ordering::Acquire)
            && pool.should_allow_keep_alive();
        let ka_hdr = if can_keep_alive {
            KeepAliveHeader::KeepAlive {
                idle_secs,
                remaining_reqs,
            }
        } else {
            KeepAliveHeader::Close
        };

        if req.method == "GET" && req.path == "/api/v1/health" {
            if write_http_json_with_headers(
                &mut stream,
                &mut bufs.write,
                200,
                "OK",
                "",
                &shared.health_body,
                ka_hdr,
            )
            .is_err()
                || !can_keep_alive
            {
                close_http_stream_gracefully(&mut stream);
                return;
            }
            continue;
        }

        // Reject cross-site browser Origin headers on mutating HTTP actions and WebSocket upgrades.
        let requires_origin_check = (req.method == "POST" && req.path == "/api/v1/action")
            || (req.method == "GET" && req.path == "/api/v1/ws");
        if requires_origin_check
            && !is_valid_loopback_origin(req.headers.get("origin").map(String::as_str))
        {
            write_http_error_and_close(
                &mut stream,
                &mut bufs.write,
                403,
                "Forbidden",
                "",
                r#"{"ok":false,"error":"forbidden: cross-origin browser requests are blocked"}"#,
            );
            return;
        }

        if !verify_auth(&shared.token, &req) {
            write_http_error_and_close(
                &mut stream,
                &mut bufs.write,
                401,
                "Unauthorized",
                "",
                r#"{"ok":false,"error":"unauthorized: supply Authorization: Bearer <token> or X-Wisp-Token header (query tokens are rejected)"}"#,
            );
            return;
        }

        // Strict RFC 6455 WebSocket upgrade on `GET /api/v1/ws`
        if req.method == "GET" && req.path == "/api/v1/ws" {
            let has_ws_upgrade = req
                .headers
                .get("upgrade")
                .is_some_and(|v| header_has_token_ci(v, "websocket"));
            let has_conn_upgrade = req
                .headers
                .get("connection")
                .is_some_and(|v| header_has_token_ci(v, "upgrade"));
            if !has_ws_upgrade || !has_conn_upgrade {
                write_http_error_and_close(
                    &mut stream,
                    &mut bufs.write,
                    400,
                    "Bad Request",
                    "",
                    r#"{"ok":false,"error":"invalid WebSocket handshake: require Upgrade: websocket and Connection: Upgrade"}"#,
                );
                return;
            }
            match req.headers.get("sec-websocket-version").map(String::as_str) {
                Some("13") => {}
                _ => {
                    write_http_error_and_close(
                        &mut stream,
                        &mut bufs.write,
                        426,
                        "Upgrade Required",
                        "Sec-WebSocket-Version: 13\r\n",
                        r#"{"ok":false,"error":"unsupported WebSocket version; require Sec-WebSocket-Version: 13"}"#,
                    );
                    return;
                }
            }
            let Some(ws_key) = req
                .headers
                .get("sec-websocket-key")
                .filter(|k| is_valid_websocket_key(k))
            else {
                write_http_error_and_close(
                    &mut stream,
                    &mut bufs.write,
                    400,
                    "Bad Request",
                    "",
                    r#"{"ok":false,"error":"invalid Sec-WebSocket-Key (must be 16-byte base64 nonce)"}"#,
                );
                return;
            };

            let prev_ws = shared.ws_clients.fetch_add(1, Ordering::AcqRel);
            if prev_ws >= shared.limits.max_ws_clients {
                shared.ws_clients.fetch_sub(1, Ordering::AcqRel);
                write_http_error_and_close(
                    &mut stream,
                    &mut bufs.write,
                    503,
                    "Service Unavailable",
                    "",
                    r#"{"ok":false,"error":"maximum concurrent WebSocket clients reached"}"#,
                );
                return;
            }
            let mut ws_guard = WsClientSlotGuard {
                shared,
                notified_connect: false,
            };
            let accept = compute_websocket_accept(ws_key.trim());
            bufs.write.clear();
            let _ = write!(
                bufs.write,
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            );
            if stream.write_all(&bufs.write).is_err() {
                return;
            }
            let count = prev_ws + 1;
            ws_guard.notified_connect = true;
            (shared.callbacks.on_ws_count_changed)(count);
            debug!(
                ws_clients = count,
                "localhost Control API WebSocket connected"
            );

            run_websocket_session(stream, shared);
            drop(ws_guard);
            return;
        }

        match (req.method.as_str(), req.path.as_str()) {
            ("GET", "/api/v1/status") => {
                let cached = shared.get_coalesced_state(false);
                if write_http_json_with_headers(
                    &mut stream,
                    &mut bufs.write,
                    200,
                    "OK",
                    "",
                    &cached.http_status_body,
                    ka_hdr,
                )
                .is_err()
                    || !can_keep_alive
                {
                    close_http_stream_gracefully(&mut stream);
                    return;
                }
            }
            ("POST", "/api/v1/action") => {
                let action: RemoteControlAction = match parse_remote_control_action_json(&req.body)
                {
                    Ok(a) => a,
                    Err(err) => {
                        let body = serde_json::json!({
                            "ok": false,
                            "error": err,
                        })
                        .to_string();
                        write_http_error_and_close(
                            &mut stream,
                            &mut bufs.write,
                            400,
                            "Bad Request",
                            "",
                            &body,
                        );
                        return;
                    }
                };
                match (shared.callbacks.on_action)(action) {
                    Ok(effect) => {
                        let next_rev = shared.bump_state_rev_raw();
                        let cached = shared.get_coalesced_state(true);
                        shared.notify_ws_sessions(cached.rev.max(next_rev), None);

                        bufs.body.clear();
                        let effect_json =
                            serde_json::to_string(&effect).unwrap_or_else(|_| "\"\"".to_string());
                        bufs.body.push_str(r#"{"effect":"#);
                        bufs.body.push_str(&effect_json);
                        bufs.body.push_str(r#","ok":true,"status":"#);
                        bufs.body.push_str(&cached.status_json);
                        bufs.body.push('}');

                        if write_http_json_with_headers(
                            &mut stream,
                            &mut bufs.write,
                            200,
                            "OK",
                            "",
                            &bufs.body,
                            ka_hdr,
                        )
                        .is_err()
                            || !can_keep_alive
                        {
                            close_http_stream_gracefully(&mut stream);
                            return;
                        }
                    }
                    Err(err) => {
                        let is_busy = err.contains("queue busy");
                        let body = serde_json::json!({
                            "ok": false,
                            "error": err,
                        })
                        .to_string();
                        if is_busy {
                            write_http_error_and_close(
                                &mut stream,
                                &mut bufs.write,
                                503,
                                "Service Unavailable",
                                "Retry-After: 1\r\n",
                                &body,
                            );
                        } else {
                            write_http_error_and_close(
                                &mut stream,
                                &mut bufs.write,
                                400,
                                "Bad Request",
                                "",
                                &body,
                            );
                        }
                        return;
                    }
                }
            }
            _ => {
                write_http_error_and_close(
                    &mut stream,
                    &mut bufs.write,
                    404,
                    "Not Found",
                    "",
                    r#"{"ok":false,"error":"unknown endpoint; use GET /api/v1/health, GET /api/v1/status, POST /api/v1/action, or GET /api/v1/ws"}"#,
                );
                return;
            }
        }
    }
}

// ── Minimal Pure-Rust RFC 6455 WebSocket & RFC 3174 SHA-1 ───────────────────────────────────

/// Compute the exact RFC 6455 `Sec-WebSocket-Accept` header value for `client_key`.
#[must_use]
pub fn compute_websocket_accept(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_GUID.len());
    input.extend_from_slice(client_key.as_bytes());
    input.extend_from_slice(WS_GUID.as_bytes());
    let digest = sha1_digest(&input);
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// Pure-Rust RFC 3174 SHA-1 digest used exclusively for the RFC 6455 WebSocket handshake.
#[must_use]
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity((data.len() + 9 + 63) & !63);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0_u32; 80];
    for chunk in padded.as_chunks::<64>().0 {
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999_u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1_u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6_u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0_u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// Guarantee every outbound WebSocket JSON frame (`state`, `ack`, `error`) remains strictly
/// `<= MAX_WS_PAYLOAD_BYTES` and valid JSON, degrading gracefully to a compact truncated envelope
/// if an oversized snapshot or error ever exceeds the frame cap.
fn bound_outbound_ws_json(raw: String, event: &str, rev: Option<u64>, ok: Option<bool>) -> String {
    if raw.len() <= MAX_WS_PAYLOAD_BYTES {
        return raw;
    }
    let mut obj = serde_json::Map::new();
    obj.insert("event".into(), serde_json::Value::String(event.to_string()));
    if let Some(ok_val) = ok {
        obj.insert("ok".into(), serde_json::Value::Bool(ok_val));
    }
    if let Some(r) = rev {
        obj.insert("rev".into(), serde_json::Value::from(r));
    }
    obj.insert("truncated".into(), serde_json::Value::Bool(true));
    obj.insert(
        "error".into(),
        serde_json::Value::String("response exceeded max WebSocket frame size".into()),
    );
    serde_json::Value::Object(obj).to_string()
}

fn encode_ws_frame_into(out: &mut Vec<u8>, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let op = opcode & 0x0F;
    if op >= 0x8 && payload.len() > 125 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "outbound WebSocket control frame exceeds 125-byte RFC 6455 limit",
        ));
    }
    if payload.len() > MAX_WS_PAYLOAD_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "outbound WebSocket frame exceeds MAX_WS_PAYLOAD_BYTES",
        ));
    }
    let len = payload.len();
    out.clear();
    out.reserve(10 + len);
    out.push(0x80 | op);
    if len <= 125 {
        out.push(len as u8);
    } else if len <= 65_535 {
        out.push(126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(payload);
    Ok(())
}

fn write_ws_frame_with_buf(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    opcode: u8,
    payload: &[u8],
) -> io::Result<()> {
    encode_ws_frame_into(buf, opcode, payload)?;
    stream.write_all(buf)
}

#[cfg(test)]
fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> io::Result<()> {
    let mut frame = Vec::with_capacity(10 + payload.len().min(MAX_WS_PAYLOAD_BYTES));
    write_ws_frame_with_buf(stream, &mut frame, opcode, payload)
}

const WS_CLOSE_NORMAL: u16 = 1000;
const WS_CLOSE_PROTOCOL_ERROR: u16 = 1002;
const WS_CLOSE_UNSUPPORTED_DATA: u16 = 1003;
const WS_CLOSE_INVALID_PAYLOAD: u16 = 1007;
const WS_CLOSE_MESSAGE_TOO_BIG: u16 = 1009;

/// RFC 6455 Section 7.4.1 valid received Close status codes.
fn is_valid_rfc6455_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1011 | 3000..=4999)
}

#[derive(Debug)]
enum WsFrameError {
    Protocol { code: u16, reason: &'static str },
    Io(io::Error),
}

/// Drain bounded unread bytes from a closing WebSocket stream after the writer has sent its Close
/// frame and half-closed writes. Prevents Windows Winsock TCP RST (`WSAECONNRESET` 10054) from
/// racing ahead of the peer reading our Close frame.
fn drain_ws_unread_for_clean_close(stream: &mut TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
    let deadline = Instant::now() + Duration::from_millis(50);
    let mut drain = [0_u8; 512];
    let mut drained = 0usize;
    while drained < 4096 && Instant::now() < deadline {
        match stream.read(&mut drain) {
            Ok(0) => break,
            Ok(n) => drained += n,
            Err(_) => break,
        }
    }
}

fn read_exact_until(
    stream: &mut TcpStream,
    mut buf: &mut [u8],
    stop: &AtomicBool,
    session_closed: &AtomicBool,
    deadline: Instant,
    current_timeout: &mut Option<Duration>,
) -> io::Result<()> {
    while !buf.is_empty() {
        if stop.load(Ordering::Acquire) || session_closed.load(Ordering::Acquire) {
            return Err(io::Error::new(
                ErrorKind::ConnectionAborted,
                "WebSocket session closing",
            ));
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "WebSocket frame read deadline exceeded",
            ));
        };
        if remaining.is_zero() {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "WebSocket frame read deadline exceeded",
            ));
        }
        let slice = remaining
            .min(HTTP_READ_SLICE_TIMEOUT)
            .max(Duration::from_millis(1));
        if *current_timeout != Some(slice) {
            let _ = stream.set_read_timeout(Some(slice));
            *current_timeout = Some(slice);
        }
        match stream.read(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF mid-WebSocket frame",
                ));
            }
            Ok(n) => buf = &mut buf[n..],
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

/// Server-side WebSocket frame reader: completely decoupled from outbound state pushes, waits
/// between frames with `WS_READ_IDLE_TIMEOUT` so frozen non-closing peers exit promptly on server
/// stop or writer eviction, then enforces a strict monotonic `frame_deadline` once the first byte
/// of a frame arrives.
fn read_ws_frame_server(
    stream: &mut TcpStream,
    stop: &AtomicBool,
    session_closed: &AtomicBool,
    frame_deadline: Duration,
    payload_buf: &mut Vec<u8>,
) -> Result<(u8, usize), WsFrameError> {
    let mut current_timeout = Some(WS_READ_IDLE_TIMEOUT);
    let _ = stream.set_read_timeout(current_timeout);
    let mut b0 = [0_u8; 1];
    loop {
        if stop.load(Ordering::Acquire) || session_closed.load(Ordering::Acquire) {
            return Err(WsFrameError::Io(io::Error::new(
                ErrorKind::ConnectionAborted,
                "WebSocket session closing",
            )));
        }
        match stream.read(&mut b0) {
            Ok(0) => {
                return Err(WsFrameError::Io(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "WebSocket peer closed connection",
                )));
            }
            Ok(_) => break,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => return Err(WsFrameError::Io(err)),
        }
    }

    let deadline = Instant::now() + frame_deadline;
    let mut b1 = [0_u8; 1];
    read_exact_until(
        stream,
        &mut b1,
        stop,
        session_closed,
        deadline,
        &mut current_timeout,
    )
    .map_err(WsFrameError::Io)?;

    let fin = (b0[0] & 0x80) != 0;
    let rsv = b0[0] & 0x70;
    let opcode = b0[0] & 0x0F;
    let masked = (b1[0] & 0x80) != 0;

    // No WebSocket extensions are negotiated; RFC 6455 Section 5.2 mandates RSV1-3 == 0.
    if rsv != 0 {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_PROTOCOL_ERROR,
            reason: "non-zero WebSocket RSV bits without negotiated extension",
        });
    }
    if !masked {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_PROTOCOL_ERROR,
            reason: "client WebSocket frames must be masked per RFC 6455",
        });
    }
    if opcode == 0x0 || !fin {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_PROTOCOL_ERROR,
            reason: "fragmented or continuation WebSocket frames are not supported",
        });
    }
    match opcode {
        0x1 | 0x8 | 0x9 | 0xA => {}
        0x2 => {
            return Err(WsFrameError::Protocol {
                code: WS_CLOSE_UNSUPPORTED_DATA,
                reason: "binary WebSocket frames are unsupported; send UTF-8 JSON text frames",
            });
        }
        _ => {
            return Err(WsFrameError::Protocol {
                code: WS_CLOSE_PROTOCOL_ERROR,
                reason: "reserved or unsupported WebSocket opcode",
            });
        }
    }

    let mut len = u64::from(b1[0] & 0x7F);
    if len == 126 {
        let mut ext = [0_u8; 2];
        read_exact_until(
            stream,
            &mut ext,
            stop,
            session_closed,
            deadline,
            &mut current_timeout,
        )
        .map_err(WsFrameError::Io)?;
        len = u64::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        let mut ext = [0_u8; 8];
        read_exact_until(
            stream,
            &mut ext,
            stop,
            session_closed,
            deadline,
            &mut current_timeout,
        )
        .map_err(WsFrameError::Io)?;
        len = u64::from_be_bytes(ext);
    }
    if opcode >= 0x8 && len > 125 {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_PROTOCOL_ERROR,
            reason: "WebSocket control frame exceeds 125-byte RFC 6455 limit",
        });
    }
    if len > MAX_WS_PAYLOAD_BYTES as u64 {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_MESSAGE_TOO_BIG,
            reason: "websocket frame exceeds max size",
        });
    }
    let mut mask_key = [0_u8; 4];
    read_exact_until(
        stream,
        &mut mask_key,
        stop,
        session_closed,
        deadline,
        &mut current_timeout,
    )
    .map_err(WsFrameError::Io)?;

    let payload_len = len as usize;
    payload_buf.clear();
    payload_buf.resize(payload_len, 0);
    if payload_len > 0 {
        read_exact_until(
            stream,
            payload_buf,
            stop,
            session_closed,
            deadline,
            &mut current_timeout,
        )
        .map_err(WsFrameError::Io)?;
        for (i, b) in payload_buf.iter_mut().enumerate() {
            *b ^= mask_key[i & 3];
        }
    }

    if opcode == 0x1 && std::str::from_utf8(payload_buf).is_err() {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_INVALID_PAYLOAD,
            reason: "WebSocket text frame payload is not valid UTF-8",
        });
    }
    if opcode == 0x8 {
        if payload_buf.len() == 1 {
            return Err(WsFrameError::Protocol {
                code: WS_CLOSE_PROTOCOL_ERROR,
                reason: "WebSocket Close frame payload length 1 is invalid per RFC 6455",
            });
        }
        if payload_buf.len() >= 2 {
            let close_code = u16::from_be_bytes([payload_buf[0], payload_buf[1]]);
            if !is_valid_rfc6455_close_code(close_code) {
                return Err(WsFrameError::Protocol {
                    code: WS_CLOSE_PROTOCOL_ERROR,
                    reason: "WebSocket Close frame carries an invalid RFC 6455 status code",
                });
            }
            if std::str::from_utf8(&payload_buf[2..]).is_err() {
                return Err(WsFrameError::Protocol {
                    code: WS_CLOSE_INVALID_PAYLOAD,
                    reason: "WebSocket Close frame reason is not valid UTF-8",
                });
            }
        }
    }
    Ok((opcode, payload_len))
}

#[cfg(test)]
fn read_ws_frame(
    stream: &mut TcpStream,
    require_masked: bool,
) -> Result<Option<(u8, Vec<u8>)>, WsFrameError> {
    let mut b2 = [0_u8; 2];
    match stream.read_exact(&mut b2) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            return Ok(None);
        }
        Err(e) => return Err(WsFrameError::Io(e)),
    }
    let fin = (b2[0] & 0x80) != 0;
    let rsv = b2[0] & 0x70;
    let opcode = b2[0] & 0x0F;
    let masked = (b2[1] & 0x80) != 0;

    if rsv != 0 {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_PROTOCOL_ERROR,
            reason: "non-zero WebSocket RSV bits without negotiated extension",
        });
    }
    if require_masked && !masked {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_PROTOCOL_ERROR,
            reason: "client WebSocket frames must be masked per RFC 6455",
        });
    }
    if opcode == 0x0 || !fin {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_PROTOCOL_ERROR,
            reason: "fragmented or continuation WebSocket frames are not supported",
        });
    }
    match opcode {
        0x1 | 0x8 | 0x9 | 0xA => {}
        0x2 => {
            return Err(WsFrameError::Protocol {
                code: WS_CLOSE_UNSUPPORTED_DATA,
                reason: "binary WebSocket frames are unsupported; send UTF-8 JSON text frames",
            });
        }
        _ => {
            return Err(WsFrameError::Protocol {
                code: WS_CLOSE_PROTOCOL_ERROR,
                reason: "reserved or unsupported WebSocket opcode",
            });
        }
    }

    let mut len = u64::from(b2[1] & 0x7F);
    if len == 126 {
        let mut ext = [0_u8; 2];
        stream.read_exact(&mut ext).map_err(WsFrameError::Io)?;
        len = u64::from(u16::from_be_bytes(ext));
    } else if len == 127 {
        let mut ext = [0_u8; 8];
        stream.read_exact(&mut ext).map_err(WsFrameError::Io)?;
        len = u64::from_be_bytes(ext);
    }
    if opcode >= 0x8 && len > 125 {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_PROTOCOL_ERROR,
            reason: "WebSocket control frame exceeds 125-byte RFC 6455 limit",
        });
    }
    if len > MAX_WS_PAYLOAD_BYTES as u64 {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_MESSAGE_TOO_BIG,
            reason: "websocket frame exceeds max size",
        });
    }
    let mask_key = if masked {
        let mut k = [0_u8; 4];
        stream.read_exact(&mut k).map_err(WsFrameError::Io)?;
        Some(k)
    } else {
        None
    };
    let mut payload = vec![0_u8; len as usize];
    if !payload.is_empty() {
        stream.read_exact(&mut payload).map_err(WsFrameError::Io)?;
    }
    if let Some(k) = mask_key {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= k[i & 3];
        }
    }
    if opcode == 0x1 && std::str::from_utf8(&payload).is_err() {
        return Err(WsFrameError::Protocol {
            code: WS_CLOSE_INVALID_PAYLOAD,
            reason: "WebSocket text frame payload is not valid UTF-8",
        });
    }
    if opcode == 0x8 {
        if payload.len() == 1 {
            return Err(WsFrameError::Protocol {
                code: WS_CLOSE_PROTOCOL_ERROR,
                reason: "WebSocket Close frame payload length 1 is invalid per RFC 6455",
            });
        }
        if payload.len() >= 2 {
            let close_code = u16::from_be_bytes([payload[0], payload[1]]);
            if !is_valid_rfc6455_close_code(close_code) {
                return Err(WsFrameError::Protocol {
                    code: WS_CLOSE_PROTOCOL_ERROR,
                    reason: "WebSocket Close frame carries an invalid RFC 6455 status code",
                });
            }
            if std::str::from_utf8(&payload[2..]).is_err() {
                return Err(WsFrameError::Protocol {
                    code: WS_CLOSE_INVALID_PAYLOAD,
                    reason: "WebSocket Close frame reason is not valid UTF-8",
                });
            }
        }
    }
    Ok(Some((opcode, payload)))
}

struct WsSessionRegistrationGuard<'a> {
    shared: &'a ServerShared,
    session_id: u64,
}

impl Drop for WsSessionRegistrationGuard<'_> {
    fn drop(&mut self) {
        self.shared.unregister_ws_session(self.session_id);
    }
}

fn abort_ws_session(session: &WsSessionSignal) {
    session.closed.store(true, Ordering::Release);
    {
        let mut st = session.mu.lock().unwrap_or_else(PoisonError::into_inner);
        st.closed = true;
        st.outbound.clear();
        session.cv.notify_one();
    }
    let _ = session.shutdown_stream.shutdown(Shutdown::Both);
}

struct WsWriterJoinGuard<'a> {
    session: &'a WsSessionSignal,
    join: Option<JoinHandle<()>>,
}

impl Drop for WsWriterJoinGuard<'_> {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            abort_ws_session(self.session);
            let _ = join.join();
        }
    }
}

fn run_websocket_writer(
    mut write_stream: TcpStream,
    shared: Arc<ServerShared>,
    session: Arc<WsSessionSignal>,
) {
    let _ = write_stream.set_nodelay(true);
    let _ = write_stream.set_write_timeout(Some(shared.limits.ws_write_timeout));

    // Push initial coalesced state immediately so Stream Deck / Touch Portal icons populate on connect.
    let initial = shared.get_coalesced_state(false);
    if write_stream.write_all(&initial.ws_state_frame).is_err() {
        abort_ws_session(&session);
        return;
    }
    let mut last_sent_rev = initial.rev;
    let mut last_sent_frame = initial.ws_state_frame;
    let meter_interval = shared.limits.ws_meter_refresh;
    let mut next_meter_at = Instant::now() + meter_interval;
    let mut close_scratch = Vec::with_capacity(8);

    enum WriterAction {
        SendDirect {
            bytes: Vec<u8>,
            ack_rev: Option<u64>,
        },
        PushState,
        MeterTick,
        SendClose(u16),
        Exit,
    }

    loop {
        let action = {
            let mut st = session.mu.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                if shared.stop.load(Ordering::Acquire) {
                    break WriterAction::Exit;
                }
                if let Some(WsOutbound::Preframed { bytes, ack_rev }) = st.outbound.pop_front() {
                    break WriterAction::SendDirect { bytes, ack_rev };
                }
                if let Some(code) = st.close_code.take() {
                    st.closed = true;
                    break WriterAction::SendClose(code);
                }
                if st.closed {
                    break WriterAction::Exit;
                }
                if !st.command_in_flight {
                    if st.pending_state_rev > last_sent_rev {
                        break WriterAction::PushState;
                    }
                    let now = Instant::now();
                    if now >= next_meter_at {
                        break WriterAction::MeterTick;
                    }
                    let wait_dur = next_meter_at.saturating_duration_since(now);
                    let (next_st, _) = session
                        .cv
                        .wait_timeout(st, wait_dur)
                        .unwrap_or_else(PoisonError::into_inner);
                    st = next_st;
                } else {
                    st = session.cv.wait(st).unwrap_or_else(PoisonError::into_inner);
                }
            }
        };

        match action {
            WriterAction::SendDirect { bytes, ack_rev } => {
                if write_stream.write_all(&bytes).is_err() {
                    abort_ws_session(&session);
                    return;
                }
                if let Some(rev) = ack_rev {
                    last_sent_rev = last_sent_rev.max(rev);
                    next_meter_at = Instant::now() + meter_interval;
                }
            }
            WriterAction::PushState => {
                let cached = shared.get_coalesced_state(false);
                if cached.rev != last_sent_rev
                    || !Arc::ptr_eq(&cached.ws_state_frame, &last_sent_frame)
                {
                    if write_stream.write_all(&cached.ws_state_frame).is_err() {
                        abort_ws_session(&session);
                        return;
                    }
                    last_sent_rev = cached.rev;
                    last_sent_frame = cached.ws_state_frame;
                }
                next_meter_at = Instant::now() + meter_interval;
            }
            WriterAction::MeterTick => {
                next_meter_at = Instant::now() + meter_interval;
                let cached = shared.get_coalesced_state(false);
                if cached.rev != last_sent_rev
                    || !Arc::ptr_eq(&cached.ws_state_frame, &last_sent_frame)
                {
                    if write_stream.write_all(&cached.ws_state_frame).is_err() {
                        abort_ws_session(&session);
                        return;
                    }
                    last_sent_rev = cached.rev;
                    last_sent_frame = cached.ws_state_frame;
                }
            }
            WriterAction::SendClose(code) => {
                let _ = write_ws_frame_with_buf(
                    &mut write_stream,
                    &mut close_scratch,
                    0x8,
                    &code.to_be_bytes(),
                );
                let _ = write_stream.shutdown(Shutdown::Write);
                return;
            }
            WriterAction::Exit => {
                return;
            }
        }
    }
}

fn enqueue_ws_outbound(session: &WsSessionSignal, item: WsOutbound) -> bool {
    let mut st = session.mu.lock().unwrap_or_else(PoisonError::into_inner);
    if st.closed || st.outbound.len() >= MAX_WS_OUTBOUND_QUEUE {
        session.closed.store(true, Ordering::Release);
        st.closed = true;
        st.outbound.clear();
        session.cv.notify_one();
        return false;
    }
    st.outbound.push_back(item);
    session.cv.notify_one();
    true
}

fn run_websocket_session(mut read_stream: TcpStream, shared: &Arc<ServerShared>) {
    let _ = read_stream.set_nodelay(true);
    let Ok(write_stream) = read_stream.try_clone() else {
        return;
    };
    let Ok(shutdown_stream) = read_stream.try_clone() else {
        return;
    };
    let Some(session) = shared.register_ws_session(shutdown_stream) else {
        return;
    };
    let _reg_guard = WsSessionRegistrationGuard {
        shared,
        session_id: session.id,
    };

    let writer_shared = Arc::clone(shared);
    let writer_session = Arc::clone(&session);
    let Ok(writer_join) = thread::Builder::new()
        .name(format!("wisp-ctrl-ws-tx-{}", session.id))
        .spawn(move || {
            let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                run_websocket_writer(write_stream, writer_shared, writer_session);
            }));
        })
    else {
        return;
    };
    let mut writer_guard = WsWriterJoinGuard {
        session: &session,
        join: Some(writer_join),
    };

    let mut payload_buf = Vec::with_capacity(256);
    let mut graceful_close_code: Option<u16> = None;

    while !shared.stop.load(Ordering::Acquire) && !session.closed.load(Ordering::Acquire) {
        match read_ws_frame_server(
            &mut read_stream,
            &shared.stop,
            &session.closed,
            shared.limits.ws_frame_read_deadline,
            &mut payload_buf,
        ) {
            Ok((0x1, _)) => {
                {
                    let mut st = session.mu.lock().unwrap_or_else(PoisonError::into_inner);
                    if st.closed {
                        break;
                    }
                    st.command_in_flight = true;
                }
                let action_res = parse_remote_control_action_json(&payload_buf)
                    .and_then(|action| (shared.callbacks.on_action)(action));

                match action_res {
                    Ok(effect) => {
                        let next_rev = shared.bump_state_rev_raw();
                        let cached = shared.get_coalesced_state(true);
                        let ack_rev = cached.rev.max(next_rev);
                        let effect_json =
                            serde_json::to_string(&effect).unwrap_or_else(|_| "\"\"".to_string());
                        let mut raw_ack = String::with_capacity(
                            cached.status_json.len() + effect_json.len() + 64,
                        );
                        {
                            use std::fmt::Write as _;
                            let _ = write!(
                                raw_ack,
                                r#"{{"effect":{effect_json},"event":"ack","ok":true,"rev":{ack_rev},"status":{}}}"#,
                                cached.status_json
                            );
                        }
                        let ack_json =
                            bound_outbound_ws_json(raw_ack, "ack", Some(ack_rev), Some(true));
                        let mut frame = Vec::with_capacity(ack_json.len() + 4);
                        let _ = encode_ws_frame_into(&mut frame, 0x1, ack_json.as_bytes());

                        let queued = {
                            let mut st = session.mu.lock().unwrap_or_else(PoisonError::into_inner);
                            st.command_in_flight = false;
                            if st.closed || st.outbound.len() >= MAX_WS_OUTBOUND_QUEUE {
                                session.closed.store(true, Ordering::Release);
                                st.closed = true;
                                st.outbound.clear();
                                session.cv.notify_one();
                                false
                            } else {
                                st.outbound.push_back(WsOutbound::Preframed {
                                    bytes: frame,
                                    ack_rev: Some(ack_rev),
                                });
                                session.cv.notify_one();
                                true
                            }
                        };
                        // Wake all OTHER connected WS clients with the already-cached frame.
                        shared.notify_ws_sessions(ack_rev, Some(session.id));
                        if !queued {
                            break;
                        }
                    }
                    Err(err) => {
                        let raw_err = serde_json::json!({
                            "event": "error",
                            "ok": false,
                            "error": err,
                        })
                        .to_string();
                        let err_json = bound_outbound_ws_json(raw_err, "error", None, Some(false));
                        let mut frame = Vec::with_capacity(err_json.len() + 4);
                        let _ = encode_ws_frame_into(&mut frame, 0x1, err_json.as_bytes());
                        let queued = {
                            let mut st = session.mu.lock().unwrap_or_else(PoisonError::into_inner);
                            st.command_in_flight = false;
                            if st.closed || st.outbound.len() >= MAX_WS_OUTBOUND_QUEUE {
                                session.closed.store(true, Ordering::Release);
                                st.closed = true;
                                st.outbound.clear();
                                session.cv.notify_one();
                                false
                            } else {
                                st.outbound.push_back(WsOutbound::Preframed {
                                    bytes: frame,
                                    ack_rev: None,
                                });
                                session.cv.notify_one();
                                true
                            }
                        };
                        if !queued {
                            break;
                        }
                    }
                }
            }
            Ok((0x9, _)) => {
                let mut frame = Vec::with_capacity(2 + payload_buf.len());
                if encode_ws_frame_into(&mut frame, 0xA, &payload_buf).is_err()
                    || !enqueue_ws_outbound(
                        &session,
                        WsOutbound::Preframed {
                            bytes: frame,
                            ack_rev: None,
                        },
                    )
                {
                    break;
                }
            }
            Ok((0xA, _)) => {}
            Ok((0x8, _)) => {
                graceful_close_code = Some(WS_CLOSE_NORMAL);
                break;
            }
            Ok(_) => {
                graceful_close_code = Some(WS_CLOSE_PROTOCOL_ERROR);
                break;
            }
            Err(WsFrameError::Protocol { code, reason }) => {
                warn!(
                    code,
                    reason, "closing WebSocket session on RFC 6455 protocol violation"
                );
                graceful_close_code = Some(code);
                break;
            }
            Err(WsFrameError::Io(err)) => {
                if !shared.stop.load(Ordering::Acquire) {
                    debug!(error = %err, "control API WebSocket read ended");
                }
                break;
            }
        }
    }

    if let Some(code) = graceful_close_code {
        session.closed.store(true, Ordering::Release);
        {
            let mut st = session.mu.lock().unwrap_or_else(PoisonError::into_inner);
            st.command_in_flight = false;
            st.close_code = Some(code);
            st.closed = true;
            session.cv.notify_one();
        }
        // Wait for writer to emit the Close frame + half-close writes before draining unread bytes.
        if let Some(join) = writer_guard.join.take() {
            let _ = join.join();
        }
        drain_ws_unread_for_clean_close(&mut read_stream);
    } else {
        drop(writer_guard);
    }
}

/// Shared holder keeping the live localhost Control API server synchronized with `AppConfig`.
pub struct ControlApiRuntime {
    server: Option<ControlApiServer>,
}

impl ControlApiRuntime {
    #[must_use]
    pub const fn new() -> Self {
        Self { server: None }
    }

    pub fn stop(&mut self) {
        self.server = None;
    }

    /// Notify connected WebSocket subscribers that engine/config state changed.
    pub fn notify_state_changed(&self) {
        if let Some(ref srv) = self.server {
            srv.notify_state_changed();
        }
    }

    /// Synchronize server lifecycle with `cfg.remote_control`, auto-generating a non-empty CSPRNG
    /// token when enabled (fail-closed). Token generation and config mutation commit ONLY if
    /// listener startup succeeds so failed binds never persist a new token or report listening.
    pub fn sync(
        &mut self,
        cfg: &mut RemoteControlConfig,
        make_callbacks: impl FnOnce() -> ControlApiCallbacks,
    ) -> (RemoteControlStatus, bool) {
        if !cfg.enabled {
            self.server = None;
            return (RemoteControlStatus::Disabled, false);
        }
        let mut candidate = cfg.clone();
        let mut generated_token = false;
        if candidate.auth_token.trim().is_empty() {
            match generate_control_api_token() {
                Ok(tok) => {
                    candidate.auth_token = tok;
                    generated_token = true;
                }
                Err(detail) => {
                    self.server = None;
                    return (RemoteControlStatus::Error { detail }, false);
                }
            }
        }
        if let Some(ref srv) = self.server
            && srv.matches_config(&candidate)
        {
            srv.notify_state_changed();
            return (srv.status(), false);
        }
        self.server = None;
        match ControlApiServer::start(&candidate, make_callbacks()) {
            Ok(srv) => {
                if generated_token {
                    cfg.auth_token = candidate.auth_token;
                }
                let st = srv.status();
                self.server = Some(srv);
                (st, generated_token)
            }
            Err(err_status) => (err_status, false),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use replay_core::{AudioProfilePreset, apply_remote_control_action_with_runtime};

    #[test]
    fn rfc6455_websocket_accept_matches_official_spec_vector() {
        assert_eq!(
            compute_websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn empty_token_fails_closed_at_start_and_verify() {
        let rc = RemoteControlConfig {
            enabled: true,
            port: 0,
            auth_token: String::new(),
            allow_clip_save: true,
        };
        let res = ControlApiServer::start(
            &rc,
            ControlApiCallbacks {
                on_get_snapshot: Arc::new(|| {
                    ControlApiSnapshot::from_live(&EngineStatus::default(), &AppConfig::default())
                }),
                on_action: Arc::new(|_| Ok("ok".into())),
                on_ws_count_changed: Arc::new(|_| {}),
            },
        );
        assert!(matches!(res, Err(RemoteControlStatus::Error { .. })));

        let dummy_req = ParsedHttpRequest {
            method: "GET".into(),
            path: "/api/v1/status".into(),
            headers: HashMap::new(),
            body: Vec::new(),
        };
        assert!(!verify_auth("", &dummy_req));
        assert!(!verify_auth("   ", &dummy_req));
    }

    #[test]
    fn host_and_origin_validation_blocks_dns_rebinding_and_cross_site_requests() {
        assert!(is_valid_loopback_host(Some("127.0.0.1:47921"), 47921));
        assert!(is_valid_loopback_host(Some("localhost:47921"), 47921));
        assert!(is_valid_loopback_host(Some("[::1]:47921"), 47921));
        assert!(is_valid_loopback_host(Some("127.0.0.1"), 47921));
        assert!(!is_valid_loopback_host(None, 47921));
        assert!(!is_valid_loopback_host(
            Some("evil.attacker.com:47921"),
            47921
        ));
        assert!(!is_valid_loopback_host(Some("127.0.0.1:9999"), 47921));
        assert!(!is_valid_loopback_host(Some("127.0.0.1.evil.com"), 47921));

        assert!(is_valid_loopback_origin(None));
        assert!(is_valid_loopback_origin(Some("http://127.0.0.1:47921")));
        assert!(is_valid_loopback_origin(Some("http://localhost:3000")));
        assert!(is_valid_loopback_origin(Some("https://[::1]:8443")));
        assert!(!is_valid_loopback_origin(Some("https://evil.example")));
        assert!(!is_valid_loopback_origin(Some("http://localhost.evil.com")));
        assert!(!is_valid_loopback_origin(Some("null")));
    }

    fn spawn_test_server(token: &str) -> (ControlApiServer, Arc<Mutex<AppConfig>>) {
        let shared_cfg = Arc::new(Mutex::new(AppConfig::default()));
        let shared_st = Arc::new(Mutex::new(EngineStatus::default()));
        let cfg_snap = Arc::clone(&shared_cfg);
        let st_snap = Arc::clone(&shared_st);
        let cfg_act = Arc::clone(&shared_cfg);

        let rc = RemoteControlConfig {
            enabled: true,
            port: 0,
            auth_token: token.to_string(),
            allow_clip_save: true,
        };
        let srv = ControlApiServer::start(
            &rc,
            ControlApiCallbacks {
                on_get_snapshot: Arc::new(move || {
                    let c = cfg_snap.lock().unwrap().clone();
                    let s = st_snap.lock().unwrap().clone();
                    ControlApiSnapshot::from_live(&s, &c)
                }),
                on_action: Arc::new(move |act| {
                    let mut c = cfg_act.lock().unwrap();
                    let eff = apply_remote_control_action_with_runtime(&mut c, None, &act)?;
                    Ok(format!("{eff:?}"))
                }),
                on_ws_count_changed: Arc::new(|_| {}),
            },
        )
        .expect("start control api server");
        (srv, shared_cfg)
    }

    fn http_roundtrip(addr: SocketAddr, raw_req: &str) -> String {
        let mut s = TcpStream::connect(addr).expect("connect");
        let _ = s.set_nodelay(true);
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(raw_req.as_bytes()).unwrap();
        let mut raw = Vec::with_capacity(1024);
        let mut buf = [0_u8; 2048];
        let header_end = loop {
            let n = s.read(&mut buf).unwrap_or(0);
            if n == 0 {
                return String::from_utf8_lossy(&raw).into_owned();
            }
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let head = String::from_utf8_lossy(&raw[..header_end]);
        let content_len = head
            .split("\r\n")
            .skip(1)
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let total = header_end + 4 + content_len;
        while raw.len() < total {
            let n = s.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&raw[..raw.len().min(total)]).into_owned()
    }

    #[test]
    fn http_health_auth_host_origin_and_action_end_to_end() {
        let (srv, shared_cfg) = spawn_test_server("secret-token-123");
        let addr = srv.addr();
        let port = addr.port();

        // 1. DNS-rebinding Host rejected with 403.
        let bad_host = http_roundtrip(
            addr,
            "GET /api/v1/health HTTP/1.1\r\nHost: evil.attacker.com\r\n\r\n",
        );
        assert!(bad_host.starts_with("HTTP/1.1 403 Forbidden"));

        // 2. Unauthenticated /health succeeds with valid loopback Host.
        let health = http_roundtrip(
            addr,
            &format!("GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(health.starts_with("HTTP/1.1 200 OK"));
        assert!(health.contains("\"auth_required\":true"));

        // 3. Cross-site Origin on POST /api/v1/action blocked with 403 even with valid token.
        let payload = r#"{"cmd":"toggle_mic_mute"}"#;
        let bad_origin = http_roundtrip(
            addr,
            &format!(
                "POST /api/v1/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer secret-token-123\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            ),
        );
        assert!(bad_origin.starts_with("HTTP/1.1 403 Forbidden"));

        // 4. Unauthenticated /status returns 401.
        let unauth = http_roundtrip(
            addr,
            &format!("GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(unauth.starts_with("HTTP/1.1 401 Unauthorized"));

        // 5. Authenticated /status returns 200 JSON without leaking the token.
        let ok_status = http_roundtrip(
            addr,
            &format!(
                "GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer secret-token-123\r\n\r\n"
            ),
        );
        assert!(ok_status.starts_with("HTTP/1.1 200 OK"));
        assert!(!ok_status.contains("secret-token-123"));

        // 6. POST /api/v1/action mutates routing profile live.
        let prof = r#"{"cmd":"set_routing_profile","profile":"clean-vod"}"#;
        let post_req = format!(
            "POST /api/v1/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Wisp-Token: secret-token-123\r\nContent-Length: {}\r\n\r\n{prof}",
            prof.len()
        );
        let post_resp = http_roundtrip(addr, &post_req);
        assert!(post_resp.starts_with("HTTP/1.1 200 OK"));
        assert_eq!(
            shared_cfg.lock().unwrap().routing_matrix.active_profile,
            AudioProfilePreset::CleanVod
        );
    }

    fn write_masked_client_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) {
        let mask = [0x12_u8, 0x34, 0x56, 0x78];
        let mut frame = Vec::with_capacity(6 + payload.len());
        frame.push(0x80 | (opcode & 0x0F));
        assert!(payload.len() <= 125);
        frame.push(0x80 | (payload.len() as u8));
        frame.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }
        stream.write_all(&frame).unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn websocket_handshake_origin_guard_command_and_ping_pong_end_to_end() {
        let (srv, shared_cfg) = spawn_test_server("ws-tok");
        let port = srv.addr().port();

        // Cross-origin WebSocket upgrade must be rejected with 403.
        let bad_ws = http_roundtrip(
            srv.addr(),
            &format!(
                "GET /api/v1/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer ws-tok\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
        );
        assert!(bad_ws.starts_with("HTTP/1.1 403 Forbidden"));

        // Query-string token auth (`?token=`) must be rejected with 401 on WS and HTTP endpoints.
        let qtok_ws = http_roundtrip(
            srv.addr(),
            &format!(
                "GET /api/v1/ws?token=ws-tok HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
        );
        assert!(qtok_ws.starts_with("HTTP/1.1 401 Unauthorized"));

        let mut s = TcpStream::connect(srv.addr()).expect("ws connect");
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

        let upgrade = format!(
            "GET /api/v1/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer ws-tok\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        s.write_all(upgrade.as_bytes()).unwrap();

        let mut hdr = Vec::new();
        let mut b = [0_u8; 1];
        while !hdr.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).unwrap();
            hdr.push(b[0]);
        }
        let hdr_str = String::from_utf8(hdr).unwrap();
        assert!(hdr_str.starts_with("HTTP/1.1 101 Switching Protocols"));
        assert!(hdr_str.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));

        // 1. Initial coalesced `state` frame pushed immediately on connect.
        let (op0, body0) = read_ws_frame(&mut s, false)
            .unwrap()
            .expect("initial state frame");
        assert_eq!(op0, 0x1);
        assert!(String::from_utf8_lossy(&body0).contains("\"event\":\"state\""));

        // 2. Send masked command to toggle mic mute.
        write_masked_client_ws_frame(&mut s, 0x1, br#"{"cmd":"toggle_mic_mute"}"#);
        let (op1, body1) = read_ws_frame(&mut s, false).unwrap().expect("ack frame");
        assert_eq!(op1, 0x1);
        assert!(String::from_utf8_lossy(&body1).contains("\"event\":\"ack\""));
        assert!(shared_cfg.lock().unwrap().mic_mode.is_enabled());

        // 3. Ping -> Pong echo.
        write_masked_client_ws_frame(&mut s, 0x9, b"ping42");
        let (op2, body2) = read_ws_frame(&mut s, false).unwrap().expect("pong frame");
        assert_eq!(op2, 0xA);
        assert_eq!(body2, b"ping42");

        // 4. Clean close frame.
        write_masked_client_ws_frame(&mut s, 0x8, &[]);
        let _ = read_ws_frame(&mut s, false);
    }

    #[test]
    fn malformed_http_smuggling_and_bad_ws_handshakes_are_rejected_end_to_end() {
        let (srv, _cfg) = spawn_test_server("strict-tok");
        let addr = srv.addr();
        let port = addr.port();

        // 1. HTTP/1.0 rejected (505)
        let r_ver = http_roundtrip(
            addr,
            &format!("GET /api/v1/health HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(r_ver.starts_with("HTTP/1.1 505 HTTP Version Not Supported"));

        // 2. Unsupported method PUT rejected (405)
        let r_method = http_roundtrip(
            addr,
            &format!("PUT /api/v1/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
        );
        assert!(r_method.starts_with("HTTP/1.1 405 Method Not Allowed"));

        // 3. Transfer-Encoding rejected (501)
        let r_te = http_roundtrip(
            addr,
            &format!(
                "POST /api/v1/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer strict-tok\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
            ),
        );
        assert!(r_te.starts_with("HTTP/1.1 501 Not Implemented"));

        // 4. Duplicate security / framing headers rejected (400)
        let r_dup_host = http_roundtrip(
            addr,
            &format!(
                "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: evil.example\r\n\r\n"
            ),
        );
        assert!(r_dup_host.starts_with("HTTP/1.1 400 Bad Request"));

        let r_dup_cl = http_roundtrip(
            addr,
            &format!(
                "POST /api/v1/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer strict-tok\r\nContent-Length: 2\r\nContent-Length: 4\r\n\r\n{{}}"
            ),
        );
        assert!(r_dup_cl.starts_with("HTTP/1.1 400 Bad Request"));

        // 5. Extra trailing bytes beyond Content-Length rejected (400)
        let r_extra = http_roundtrip(
            addr,
            &format!(
                "POST /api/v1/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer strict-tok\r\nContent-Length: 2\r\n\r\n{{}}SMUGGLED"
            ),
        );
        assert!(r_extra.starts_with("HTTP/1.1 400 Bad Request"));

        // 6. Query-token auth on POST /api/v1/action rejected (401)
        let body = r#"{"cmd":"toggle_mic_mute"}"#;
        let r_qtok_post = http_roundtrip(
            addr,
            &format!(
                "POST /api/v1/action?token=strict-tok HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(r_qtok_post.starts_with("HTTP/1.1 401 Unauthorized"));

        // 7. WebSocket handshake missing Connection: Upgrade -> 400
        let r_ws_conn = http_roundtrip(
            addr,
            &format!(
                "GET /api/v1/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer strict-tok\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
        );
        assert!(r_ws_conn.starts_with("HTTP/1.1 400 Bad Request"));

        // 8. WebSocket handshake wrong version -> 426
        let r_ws_ver = http_roundtrip(
            addr,
            &format!(
                "GET /api/v1/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer strict-tok\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 8\r\n\r\n"
            ),
        );
        assert!(r_ws_ver.starts_with("HTTP/1.1 426 Upgrade Required"));

        // 9. WebSocket handshake malformed key (not 16-byte base64) -> 400
        let r_ws_key = http_roundtrip(
            addr,
            &format!(
                "GET /api/v1/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer strict-tok\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: not-a-valid-key\r\nSec-WebSocket-Version: 13\r\n\r\n"
            ),
        );
        assert!(r_ws_key.starts_with("HTTP/1.1 400 Bad Request"));
    }

    #[test]
    fn sync_failure_does_not_mutate_token_or_report_listening_on_port_in_use() {
        let blocker = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).expect("bind port");
        let busy_port = blocker.local_addr().unwrap().port();

        let mut runtime = ControlApiRuntime::new();
        let mut cfg = RemoteControlConfig {
            enabled: true,
            port: busy_port,
            auth_token: String::new(),
            allow_clip_save: true,
        };
        let (status, token_generated) = runtime.sync(&mut cfg, || ControlApiCallbacks {
            on_get_snapshot: Arc::new(|| {
                ControlApiSnapshot::from_live(&EngineStatus::default(), &AppConfig::default())
            }),
            on_action: Arc::new(|_| Ok("ok".into())),
            on_ws_count_changed: Arc::new(|_| {}),
        });
        assert_eq!(status, RemoteControlStatus::PortInUse { port: busy_port });
        assert!(!token_generated);
        assert!(cfg.auth_token.is_empty());
        assert!(runtime.server.is_none());
        drop(blocker);
    }

    #[test]
    fn busy_action_queue_returns_503_with_retry_after() {
        let rc = RemoteControlConfig {
            enabled: true,
            port: 0,
            auth_token: "busy-tok".into(),
            allow_clip_save: true,
        };
        let srv = ControlApiServer::start(
            &rc,
            ControlApiCallbacks {
                on_get_snapshot: Arc::new(|| {
                    ControlApiSnapshot::from_live(&EngineStatus::default(), &AppConfig::default())
                }),
                on_action: Arc::new(|_| Err("engine command queue busy; retry shortly".into())),
                on_ws_count_changed: Arc::new(|_| {}),
            },
        )
        .expect("start server");
        let port = srv.addr().port();
        let body = r#"{"cmd":"toggle_mic_mute"}"#;
        let resp = http_roundtrip(
            srv.addr(),
            &format!(
                "POST /api/v1/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer busy-tok\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert!(resp.starts_with("HTTP/1.1 503 Service Unavailable"));
        assert!(resp.contains("Retry-After: 1"));
    }

    fn start_test_ws_server(auth_token: &str) -> ControlApiServer {
        let rc = RemoteControlConfig {
            enabled: true,
            port: 0,
            auth_token: auth_token.into(),
            allow_clip_save: true,
        };
        ControlApiServer::start(
            &rc,
            ControlApiCallbacks {
                on_get_snapshot: Arc::new(|| {
                    ControlApiSnapshot::from_live(&EngineStatus::default(), &AppConfig::default())
                }),
                on_action: Arc::new(|_| Ok("ok".into())),
                on_ws_count_changed: Arc::new(|_| {}),
            },
        )
        .expect("start server")
    }

    fn connect_ws_and_drain_initial(addr: SocketAddr, auth_token: &str, label: &str) -> TcpStream {
        let mut s = TcpStream::connect(addr).expect("connect");
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
        let port = addr.port();
        let req = format!(
            "GET /api/v1/ws HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {auth_token}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut hs = Vec::new();
        let mut b = [0_u8; 1];
        while !hs.ends_with(b"\r\n\r\n") {
            s.read_exact(&mut b).unwrap();
            hs.push(b[0]);
        }
        assert!(
            String::from_utf8_lossy(&hs).starts_with("HTTP/1.1 101"),
            "{label}: handshake must succeed first"
        );
        // Drain initial state push frame.
        let (op0, _) = read_ws_frame(&mut s, false)
            .unwrap()
            .expect("initial state frame");
        assert_eq!(op0, 0x1);
        s
    }

    fn send_raw_and_expect_ws_close(
        s: &mut TcpStream,
        raw: &[u8],
        expected_close_code: u16,
        label: &str,
    ) {
        s.write_all(raw).unwrap();
        s.flush().unwrap();

        // Server MUST reply with a Close frame containing the RFC 6455 close code.
        let (close_op, close_payload) = read_ws_frame(s, false)
            .unwrap_or_else(|e| panic!("{label}: expected close frame, got {e:?}"))
            .unwrap_or_else(|| panic!("{label}: timed out waiting for close frame"));
        assert_eq!(close_op, 0x8, "{label}: expected Close opcode 0x8");
        assert!(
            close_payload.len() >= 2,
            "{label}: Close frame must carry 2-byte status code"
        );
        let got_code = u16::from_be_bytes([close_payload[0], close_payload[1]]);
        assert_eq!(
            got_code, expected_close_code,
            "{label}: unexpected RFC 6455 close code"
        );
    }

    #[test]
    fn websocket_rejects_rsv_bits_fragmented_continuation_binary_and_reserved_opcodes_end_to_end() {
        let srv = start_test_ws_server("ws-strict-tok");

        let cases: &[(&str, [u8; 2], bool, u16)] = &[
            ("RSV1 set", [0xC1, 0x80], true, WS_CLOSE_PROTOCOL_ERROR),
            ("RSV2 set", [0xA1, 0x80], true, WS_CLOSE_PROTOCOL_ERROR),
            ("RSV3 set", [0x91, 0x80], true, WS_CLOSE_PROTOCOL_ERROR),
            (
                "fragmented text (FIN=0)",
                [0x01, 0x80],
                true,
                WS_CLOSE_PROTOCOL_ERROR,
            ),
            (
                "continuation opcode",
                [0x80, 0x80],
                true,
                WS_CLOSE_PROTOCOL_ERROR,
            ),
            (
                "binary data opcode",
                [0x82, 0x80],
                true,
                WS_CLOSE_UNSUPPORTED_DATA,
            ),
            (
                "reserved opcode 0x3",
                [0x83, 0x80],
                true,
                WS_CLOSE_PROTOCOL_ERROR,
            ),
            (
                "unmasked client frame",
                [0x81, 0x00],
                false,
                WS_CLOSE_PROTOCOL_ERROR,
            ),
        ];

        for &(label, hdr, has_mask, expected_close_code) in cases {
            let mut s = connect_ws_and_drain_initial(srv.addr(), "ws-strict-tok", label);
            // Send the malformed/unsupported client frame.
            let mut raw = Vec::from(hdr);
            if has_mask {
                raw.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
            }
            send_raw_and_expect_ws_close(&mut s, &raw, expected_close_code, label);
        }
    }

    #[test]
    fn websocket_validates_close_payload_and_bounds_outbound_frames() {
        // 1. Outbound JSON bounding + write_ws_frame cap enforcement.
        let huge = format!(
            "{{\"event\":\"state\",\"pad\":\"{}\"}}",
            "A".repeat(128 * 1024)
        );
        let bounded = bound_outbound_ws_json(huge, "state", Some(42), None);
        assert!(bounded.len() <= MAX_WS_PAYLOAD_BYTES);
        let parsed: serde_json::Value = serde_json::from_str(&bounded).unwrap();
        assert_eq!(parsed["event"], "state");
        assert_eq!(parsed["rev"], 42);
        assert_eq!(parsed["truncated"], true);

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let _server = listener.accept().unwrap();
        let oversized = vec![b'x'; MAX_WS_PAYLOAD_BYTES + 1];
        let err = write_ws_frame(&mut client, 0x1, &oversized)
            .expect_err("write_ws_frame must reject payloads > MAX_WS_PAYLOAD_BYTES");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        // 2. End-to-end Close payload length/code/UTF-8 & Text UTF-8 validation.
        let srv = start_test_ws_server("ws-close-tok");

        let close_cases: &[(&str, u8, &[u8], u16)] = &[
            ("Close len=1", 0x8, &[0x03], WS_CLOSE_PROTOCOL_ERROR),
            (
                "Close reserved code 1005",
                0x8,
                &1005_u16.to_be_bytes(),
                WS_CLOSE_PROTOCOL_ERROR,
            ),
            (
                "Close invalid code 999",
                0x8,
                &999_u16.to_be_bytes(),
                WS_CLOSE_PROTOCOL_ERROR,
            ),
            (
                "Close invalid UTF-8 reason",
                0x8,
                &[0x03, 0xE8, 0xFF, 0xFE],
                WS_CLOSE_INVALID_PAYLOAD,
            ),
            (
                "Text invalid UTF-8",
                0x1,
                &[0xFF, 0xFE, 0xFD],
                WS_CLOSE_INVALID_PAYLOAD,
            ),
            (
                "Valid Close 1000",
                0x8,
                &[0x03, 0xE8, b'o', b'k'],
                WS_CLOSE_NORMAL,
            ),
        ];

        for &(label, opcode, payload, expected_code) in close_cases {
            let mut s = connect_ws_and_drain_initial(srv.addr(), "ws-close-tok", label);
            let mask = [0x11_u8, 0x22, 0x33, 0x44];
            let mut raw = vec![0x80 | opcode, 0x80 | (payload.len() as u8)];
            raw.extend_from_slice(&mask);
            for (idx, &byte) in payload.iter().enumerate() {
                raw.push(byte ^ mask[idx & 3]);
            }
            send_raw_and_expect_ws_close(&mut s, &raw, expected_code, label);
        }
    }

    fn read_http_response(stream: &mut TcpStream) -> io::Result<(u16, bool, Vec<u8>)> {
        let mut raw = Vec::with_capacity(2048);
        let mut buf = [0_u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF reading HTTP response headers",
                ));
            }
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
        };
        let head = std::str::from_utf8(&raw[..header_end])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut lines = head.split("\r\n");
        let status_line = lines.next().unwrap_or("");
        let status_code = status_line
            .split_ascii_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let mut content_len = 0usize;
        let mut close_conn = false;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    content_len = v.trim().parse::<usize>().unwrap_or(0);
                } else if k.eq_ignore_ascii_case("connection") && header_has_token_ci(v, "close") {
                    close_conn = true;
                }
            }
        }
        let body_start = header_end + 4;
        while raw.len() < body_start + content_len {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF reading HTTP response body",
                ));
            }
            raw.extend_from_slice(&buf[..n]);
        }
        Ok((
            status_code,
            close_conn,
            raw[body_start..body_start + content_len].to_vec(),
        ))
    }

    #[test]
    fn websocket_instant_push_coalesces_snapshots_and_skips_double_snapshot_on_command() {
        let snap_calls = Arc::new(AtomicUsize::new(0));
        let snap_calls_cb = Arc::clone(&snap_calls);
        let shared_cfg = Arc::new(Mutex::new(AppConfig::default()));
        let cfg_act = Arc::clone(&shared_cfg);
        let rc = RemoteControlConfig {
            enabled: true,
            port: 0,
            auth_token: "push-tok".into(),
            allow_clip_save: true,
        };
        let limits = ServerLimits {
            ws_meter_refresh: Duration::from_secs(10),
            ..ServerLimits::default()
        };
        let srv = ControlApiServer::start_with_limits(
            &rc,
            ControlApiCallbacks {
                on_get_snapshot: Arc::new(move || {
                    snap_calls_cb.fetch_add(1, Ordering::AcqRel);
                    ControlApiSnapshot::from_live(&EngineStatus::default(), &AppConfig::default())
                }),
                on_action: Arc::new(move |act| {
                    let mut c = cfg_act.lock().unwrap();
                    let eff = apply_remote_control_action_with_runtime(&mut c, None, &act)?;
                    Ok(format!("{eff:?}"))
                }),
                on_ws_count_changed: Arc::new(|_| {}),
            },
            limits,
        )
        .expect("start server");

        let mut clients: Vec<TcpStream> = (0..4)
            .map(|i| {
                let s = connect_ws_and_drain_initial(srv.addr(), "push-tok", &format!("ws-{i}"));
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
                s
            })
            .collect();

        // 1. Event-driven Condvar push delivers immediately (far below the old 120 ms read poll)
        //    and shares a single coalesced snapshot across all subscribers per revision.
        let snap_before = snap_calls.load(Ordering::Acquire);
        let mut expected_rev = 1u64;
        for _ in 0..6 {
            expected_rev += 1;
            let t0 = Instant::now();
            srv.notify_state_changed();
            for c in &mut clients {
                let (op, body) = read_ws_frame(c, false)
                    .expect("read pushed frame")
                    .expect("pushed frame before timeout");
                assert_eq!(op, 0x1);
                let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(v["event"], "state");
                assert_eq!(v["rev"], expected_rev);
            }
            assert!(
                t0.elapsed() < Duration::from_millis(80),
                "WS push took {:?}, expected event-driven delivery well below 120 ms poll",
                t0.elapsed()
            );
        }
        let snaps_used = snap_calls.load(Ordering::Acquire) - snap_before;
        assert!(
            snaps_used <= 8,
            "expected coalesced snapshots across 4 clients x 6 pushes, got {snaps_used}"
        );

        // 2. A WS command must invoke `on_get_snapshot()` only ONCE (sharing it between the
        //    sender's `ack` and the broadcast `state` frame for all other subscribers).
        let cmd_snaps_before = snap_calls.load(Ordering::Acquire);
        expected_rev += 1;
        write_masked_client_ws_frame(&mut clients[0], 0x1, br#"{"cmd":"toggle_mic_mute"}"#);
        let (ack_op, ack_body) = read_ws_frame(&mut clients[0], false)
            .expect("read ack")
            .expect("ack frame");
        assert_eq!(ack_op, 0x1);
        let ack_val: serde_json::Value = serde_json::from_slice(&ack_body).unwrap();
        assert_eq!(ack_val["event"], "ack");
        assert_eq!(ack_val["ok"], true);
        assert_eq!(ack_val["rev"], expected_rev);

        for c in &mut clients[1..] {
            let (op, body) = read_ws_frame(c, false)
                .expect("read peer state push")
                .expect("peer state frame");
            assert_eq!(op, 0x1);
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["event"], "state");
            assert_eq!(v["rev"], expected_rev);
        }
        assert_eq!(
            snap_calls.load(Ordering::Acquire) - cmd_snaps_before,
            1,
            "WS command should serialize snapshot exactly once across ack + peer broadcasts"
        );
    }

    #[test]
    fn http_keep_alive_reuses_connection_and_worker_pool_and_honors_close() {
        let snap_calls = Arc::new(AtomicUsize::new(0));
        let snap_calls_cb = Arc::clone(&snap_calls);
        let shared_cfg = Arc::new(Mutex::new(AppConfig::default()));
        let cfg_act = Arc::clone(&shared_cfg);
        let rc = RemoteControlConfig {
            enabled: true,
            port: 0,
            auth_token: "ka-tok".into(),
            allow_clip_save: true,
        };
        let srv = ControlApiServer::start_with_limits(
            &rc,
            ControlApiCallbacks {
                on_get_snapshot: Arc::new(move || {
                    snap_calls_cb.fetch_add(1, Ordering::AcqRel);
                    ControlApiSnapshot::from_live(&EngineStatus::default(), &AppConfig::default())
                }),
                on_action: Arc::new(move |act| {
                    let mut c = cfg_act.lock().unwrap();
                    let eff = apply_remote_control_action_with_runtime(&mut c, None, &act)?;
                    Ok(format!("{eff:?}"))
                }),
                on_ws_count_changed: Arc::new(|_| {}),
            },
            ServerLimits {
                ws_meter_refresh: Duration::from_secs(10),
                ..ServerLimits::default()
            },
        )
        .expect("start server");

        let addr = srv.addr();
        let port = addr.port();
        let mut s = TcpStream::connect(addr).expect("connect");
        let _ = s.set_nodelay(true);
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));

        let status_req = format!(
            "GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer ka-tok\r\n\r\n"
        );
        for _ in 0..5 {
            s.write_all(status_req.as_bytes()).unwrap();
            let (code, close_conn, body) = read_http_response(&mut s).expect("keep-alive status");
            assert_eq!(code, 200);
            assert!(!close_conn, "HTTP/1.1 status should stay keep-alive");
            assert!(String::from_utf8_lossy(&body).contains("\"ok\":true"));
        }
        assert_eq!(
            snap_calls.load(Ordering::Acquire),
            1,
            "consecutive GET /api/v1/status calls should reuse coalesced state cache"
        );

        let action_body = r#"{"cmd":"toggle_mic_mute"}"#;
        let action_req = format!(
            "POST /api/v1/action HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer ka-tok\r\nContent-Length: {}\r\n\r\n{action_body}",
            action_body.len()
        );
        for _ in 0..3 {
            s.write_all(action_req.as_bytes()).unwrap();
            let (code, close_conn, body) = read_http_response(&mut s).expect("keep-alive action");
            assert_eq!(code, 200);
            assert!(!close_conn, "HTTP/1.1 action should stay keep-alive");
            assert!(String::from_utf8_lossy(&body).contains("\"ok\":true"));
        }
        assert!(
            srv.spawned_workers() <= 2,
            "worker pool should reuse threads instead of spawning per request (got {})",
            srv.spawned_workers()
        );

        // Explicit `Connection: close` closes cleanly after sending the response.
        let close_req = format!(
            "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        s.write_all(close_req.as_bytes()).unwrap();
        let (code, close_conn, _) = read_http_response(&mut s).expect("explicit close");
        assert_eq!(code, 200);
        assert!(close_conn);
        let mut eof_probe = [0_u8; 1];
        assert_eq!(s.read(&mut eof_probe).unwrap_or(0), 0);
        drop(srv);

        // Bounded `keep_alive_max_requests` closes cleanly on the final allowed request.
        let srv_cap = ControlApiServer::start_with_limits(
            &rc,
            ControlApiCallbacks {
                on_get_snapshot: Arc::new(|| {
                    ControlApiSnapshot::from_live(&EngineStatus::default(), &AppConfig::default())
                }),
                on_action: Arc::new(|_| Ok("ok".into())),
                on_ws_count_changed: Arc::new(|_| {}),
            },
            ServerLimits {
                keep_alive_max_requests: 2,
                ..ServerLimits::default()
            },
        )
        .expect("start capped server");
        let cap_port = srv_cap.addr().port();
        let mut sc = TcpStream::connect(srv_cap.addr()).expect("connect capped");
        let _ = sc.set_nodelay(true);
        let _ = sc.set_read_timeout(Some(Duration::from_secs(2)));
        let health_req =
            format!("GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{cap_port}\r\n\r\n");

        sc.write_all(health_req.as_bytes()).unwrap();
        let (c1, close1, _) = read_http_response(&mut sc).expect("cap req 1");
        assert_eq!(c1, 200);
        assert!(!close1);

        sc.write_all(health_req.as_bytes()).unwrap();
        let (c2, close2, _) = read_http_response(&mut sc).expect("cap req 2");
        assert_eq!(c2, 200);
        assert!(close2);
        assert_eq!(sc.read(&mut eof_probe).unwrap_or(0), 0);
    }

    #[test]
    fn slowloris_total_request_deadline_evicts_trickle_peers_and_recovers_slots() {
        let rc = RemoteControlConfig {
            enabled: true,
            port: 0,
            auth_token: "slow-tok".into(),
            allow_clip_save: true,
        };
        let srv = ControlApiServer::start_with_limits(
            &rc,
            ControlApiCallbacks {
                on_get_snapshot: Arc::new(|| {
                    ControlApiSnapshot::from_live(&EngineStatus::default(), &AppConfig::default())
                }),
                on_action: Arc::new(|_| Ok("ok".into())),
                on_ws_count_changed: Arc::new(|_| {}),
            },
            ServerLimits {
                max_conns: 4,
                request_deadline: Duration::from_millis(250),
                ..ServerLimits::default()
            },
        )
        .expect("start slowloris test server");

        let addr = srv.addr();
        let port = addr.port();
        let stop_attackers = Arc::new(AtomicBool::new(false));
        let got_408_count = Arc::new(AtomicUsize::new(0));
        let mut attackers = Vec::with_capacity(4);

        // Saturate all 4 slots with trickle peers sending 1 byte every 60 ms (faster than the
        // 100 ms per-read slice so ONLY the monotonic total request deadline can evict them).
        let ready = Arc::new(std::sync::Barrier::new(5));
        for _ in 0..4 {
            let stop_flag = Arc::clone(&stop_attackers);
            let got_408 = Arc::clone(&got_408_count);
            let b = Arc::clone(&ready);
            attackers.push(thread::spawn(move || {
                let mut s = TcpStream::connect(addr).expect("slowloris connect");
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = s.set_write_timeout(Some(Duration::from_millis(250)));
                let _ = s.write_all(b"G");
                b.wait();
                for &byte in b"ET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nX-Slow: aaaaaaaaaa"
                {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(60));
                    // Check for a buffered 408 response before writing another byte (writing into
                    // a closed server socket on Windows elicits a TCP RST that wipes unread bytes).
                    let _ = s.set_nonblocking(true);
                    let mut peek_buf = [0_u8; 1];
                    let peer_replied = s.peek(&mut peek_buf).is_ok();
                    let _ = s.set_nonblocking(false);
                    if peer_replied || s.write_all(&[byte]).is_err() {
                        break;
                    }
                }
                let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                if let Ok((408, _, _)) = read_http_response(&mut s) {
                    got_408.fetch_add(1, Ordering::AcqRel);
                }
            }));
        }
        ready.wait();

        let health_req = format!(
            "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        );
        let probe_start = Instant::now();
        let mut saw_503 = false;
        let mut saw_200 = false;
        while probe_start.elapsed() < Duration::from_secs(2) {
            if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
                let _ = s.set_nodelay(true);
                let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
                if s.write_all(health_req.as_bytes()).is_ok() {
                    match read_http_response(&mut s) {
                        Ok((503, _, _)) => saw_503 = true,
                        Ok((200, _, _)) => {
                            saw_200 = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
            thread::sleep(Duration::from_millis(20));
        }

        stop_attackers.store(true, Ordering::Release);
        for h in attackers {
            let _ = h.join();
        }
        assert!(
            saw_200,
            "legitimate request must succeed once Slowloris total deadline evicts trickle peers (saw_503={saw_503})"
        );
        assert!(
            got_408_count.load(Ordering::Acquire) >= 1,
            "evicted Slowloris peers should receive 408 Request Timeout"
        );

        // Fragmented 1-byte-at-a-time valid HTTP request and WS frame still succeed within deadline.
        let mut frag_http = TcpStream::connect(addr).unwrap();
        let _ = frag_http.set_nodelay(true);
        let _ = frag_http.set_read_timeout(Some(Duration::from_secs(2)));
        let valid_req = format!(
            "GET /api/v1/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer slow-tok\r\nConnection: close\r\n\r\n"
        );
        for &b in valid_req.as_bytes() {
            frag_http.write_all(&[b]).unwrap();
        }
        let (code, _, _) = read_http_response(&mut frag_http).expect("fragmented HTTP 200");
        assert_eq!(code, 200);

        let mut frag_ws = connect_ws_and_drain_initial(addr, "slow-tok", "frag-ws");
        let _ = frag_ws.set_nodelay(true);
        let payload = br#"{"cmd":"toggle_mic_mute"}"#;
        let mask = [0x12_u8, 0x34, 0x56, 0x78];
        let mut raw = vec![0x81, 0x80 | (payload.len() as u8)];
        raw.extend_from_slice(&mask);
        for (i, &b) in payload.iter().enumerate() {
            raw.push(b ^ mask[i & 3]);
        }
        for &b in &raw {
            frag_ws.write_all(&[b]).unwrap();
        }
        let (op, body) = read_ws_frame(&mut frag_ws, false)
            .expect("fragmented WS frame")
            .expect("fragmented WS ack");
        assert_eq!(op, 0x1);
        assert!(String::from_utf8_lossy(&body).contains("\"event\":\"ack\""));
    }

    #[test]
    fn stalled_and_dropped_ws_clients_do_not_block_healthy_subscribers_and_evict_cleanly() {
        let ws_count_updates = Arc::new(AtomicUsize::new(0));
        let ws_count_cb = Arc::clone(&ws_count_updates);
        let rc = RemoteControlConfig {
            enabled: true,
            port: 0,
            auth_token: "stalled-tok".into(),
            allow_clip_save: true,
        };
        // ~31 KiB snapshot (safely under 64 KiB WS cap) ensures a non-reading peer fills its
        // loopback TCP send buffer quickly and triggers write-timeout eviction.
        let padded_slot = replay_core::Vst3SlotRuntimeStatus {
            display_name: "p".repeat(30_000),
            ..replay_core::Vst3SlotRuntimeStatus::default()
        };
        let srv = ControlApiServer::start_with_limits(
            &rc,
            ControlApiCallbacks {
                on_get_snapshot: Arc::new(move || {
                    let mut snap = ControlApiSnapshot::from_live(
                        &EngineStatus::default(),
                        &AppConfig::default(),
                    );
                    snap.vst3_slots.push(padded_slot.clone());
                    snap
                }),
                on_action: Arc::new(|_| Ok("ok".into())),
                on_ws_count_changed: Arc::new(move |n| {
                    ws_count_cb.store(n, Ordering::Release);
                }),
            },
            ServerLimits {
                ws_write_timeout: Duration::from_millis(120),
                ws_meter_refresh: Duration::from_secs(10),
                ..ServerLimits::default()
            },
        )
        .expect("start stalled ws test server");

        let addr = srv.addr();
        let _stalled = connect_ws_and_drain_initial(addr, "stalled-tok", "stalled-ws");
        let dropped = connect_ws_and_drain_initial(addr, "stalled-tok", "dropped-ws");

        let stop_readers = Arc::new(AtomicBool::new(false));
        let mut healthy_revs = Vec::new();
        let mut reader_handles = Vec::new();
        for idx in 0..2 {
            let mut s =
                connect_ws_and_drain_initial(addr, "stalled-tok", &format!("healthy-{idx}"));
            let _ = s.set_nodelay(true);
            let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
            let rev_seen = Arc::new(AtomicU64::new(1));
            let rev_bg = Arc::clone(&rev_seen);
            let stop_bg = Arc::clone(&stop_readers);
            healthy_revs.push(rev_seen);
            reader_handles.push(thread::spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match read_ws_frame(&mut s, false) {
                        Ok(Some((0x1, payload))) => {
                            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&payload)
                                && let Some(r) = v.get("rev").and_then(|x| x.as_u64())
                            {
                                rev_bg.fetch_max(r, Ordering::AcqRel);
                            }
                        }
                        Ok(None) => {}
                        _ => break,
                    }
                }
            }));
        }

        // Drop the abrupt client immediately; then drive pushes until the stalled client's socket
        // buffer saturates and its writer/reader pair evicts cleanly.
        drop(dropped);
        let mut latest_rev = 1u64;
        let deadline = Instant::now() + Duration::from_secs(5);
        while srv.ws_client_count() > 2 && Instant::now() < deadline {
            latest_rev += 1;
            srv.notify_state_changed();
            thread::sleep(Duration::from_millis(8));
        }
        assert_eq!(
            srv.ws_client_count(),
            2,
            "abruptly dropped and send-buffer-stalled WS clients must be evicted cleanly"
        );
        assert_eq!(ws_count_updates.load(Ordering::Acquire), 2);

        // One final push proves both healthy subscribers remained unaffected throughout.
        latest_rev += 1;
        srv.notify_state_changed();
        let wait_healthy = Instant::now() + Duration::from_secs(1);
        while healthy_revs
            .iter()
            .any(|r| r.load(Ordering::Acquire) < latest_rev)
            && Instant::now() < wait_healthy
        {
            thread::sleep(Duration::from_millis(5));
        }
        stop_readers.store(true, Ordering::Release);
        for h in reader_handles {
            let _ = h.join();
        }
        for (idx, r) in healthy_revs.iter().enumerate() {
            assert!(
                r.load(Ordering::Acquire) >= latest_rev,
                "healthy client {idx} missed final rev ({}/{latest_rev})",
                r.load(Ordering::Acquire)
            );
        }
    }

    #[test]
    fn server_shutdown_is_prompt_with_idle_keep_alive_and_stalled_ws_clients() {
        let srv = start_test_ws_server("stop-tok");
        let addr = srv.addr();
        let port = addr.port();

        // 1. Open idle HTTP/1.1 keep-alive connection (keeps socket open without sending req #2).
        let mut ka_idle = TcpStream::connect(addr).expect("ka connect");
        let _ = ka_idle.set_nodelay(true);
        let _ = ka_idle.set_read_timeout(Some(Duration::from_secs(2)));
        let req = format!("GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        ka_idle.write_all(req.as_bytes()).unwrap();
        let (code, close_conn, _) = read_http_response(&mut ka_idle).expect("ka health");
        assert_eq!(code, 200);
        assert!(!close_conn);

        // 2. Open partial HTTP connection stuck mid-header.
        let mut partial_http = TcpStream::connect(addr).expect("partial connect");
        let _ = partial_http.set_nodelay(true);
        partial_http.write_all(b"GET /api/v1/").unwrap();

        // 3. Open stalled WebSocket client that never reads or closes.
        let _stalled_ws = connect_ws_and_drain_initial(addr, "stop-tok", "stalled-stop-ws");
        assert_eq!(srv.ws_client_count(), 1);

        // Drop the server WHILE all 3 peer sockets remain open.
        let stop_start = Instant::now();
        drop(srv);
        let stop_elapsed = stop_start.elapsed();
        assert!(
            stop_elapsed < Duration::from_millis(500),
            "server shutdown took {stop_elapsed:?}, expected < 500 ms with open idle/stalled peers"
        );
        drop((ka_idle, partial_http, _stalled_ws));
    }
}
