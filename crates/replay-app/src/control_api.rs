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
//! - **Bounded concurrency & coalesced state cache**: caps total concurrent connections at `32`
//!   (and WS clients at `16`) and shares one revision-keyed serialized snapshot across all WS
//!   clients instead of 5 Hz per-client JSON string-diffing.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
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
const WS_METER_REFRESH_INTERVAL: Duration = Duration::from_millis(500);
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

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

struct CoalescedStateCache {
    built_rev: u64,
    built_at: Instant,
    frame_json: Arc<String>,
}

impl CoalescedStateCache {
    fn new() -> Self {
        Self {
            built_rev: 0,
            built_at: Instant::now() - Duration::from_secs(10),
            frame_json: Arc::new(String::new()),
        }
    }
}

struct ServerShared {
    bound_port: u16,
    token: String,
    callbacks: ControlApiCallbacks,
    stop: AtomicBool,
    active_conns: AtomicUsize,
    ws_clients: AtomicUsize,
    state_rev: AtomicU64,
    state_cache: Mutex<CoalescedStateCache>,
}

impl ServerShared {
    fn bump_state_rev(&self) -> u64 {
        self.state_rev.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Return a coalesced serialized `{"event":"state",...}` JSON frame shared across all
    /// connected WebSocket clients, re-serializing only when `state_rev` changed or the
    /// throttled meter refresh interval elapsed.
    fn get_coalesced_ws_state(&self, force_refresh: bool) -> (u64, Arc<String>) {
        let cur_rev = self.state_rev.load(Ordering::Acquire);
        let mut cache = self
            .state_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let stale = force_refresh
            || cache.frame_json.is_empty()
            || cache.built_rev != cur_rev
            || cache.built_at.elapsed() >= WS_METER_REFRESH_INTERVAL;
        if stale {
            let snap = (self.callbacks.on_get_snapshot)();
            let raw = serde_json::json!({
                "event": "state",
                "rev": cur_rev,
                "status": snap,
            })
            .to_string();
            let json = bound_outbound_ws_json(raw, "state", Some(cur_rev), None);
            cache.built_rev = cur_rev;
            cache.built_at = Instant::now();
            cache.frame_json = Arc::new(json);
        }
        (cache.built_rev, Arc::clone(&cache.frame_json))
    }
}

struct ConnSlotGuard {
    shared: Arc<ServerShared>,
}

impl Drop for ConnSlotGuard {
    fn drop(&mut self) {
        self.shared.active_conns.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Running loopback HTTP JSON + WebSocket control server. Dropping cleanly closes the listener
/// and terminates all active client threads.
pub struct ControlApiServer {
    addr: SocketAddr,
    port_cfg: u16,
    shared: Arc<ServerShared>,
    join: Option<JoinHandle<()>>,
}

impl ControlApiServer {
    pub fn start(
        cfg: &RemoteControlConfig,
        callbacks: ControlApiCallbacks,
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

        let shared = Arc::new(ServerShared {
            bound_port: addr.port(),
            token,
            callbacks,
            stop: AtomicBool::new(false),
            active_conns: AtomicUsize::new(0),
            ws_clients: AtomicUsize::new(0),
            state_rev: AtomicU64::new(1),
            state_cache: Mutex::new(CoalescedStateCache::new()),
        });
        let shared_bg = Arc::clone(&shared);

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
                    let Ok(mut stream) = incoming else {
                        continue;
                    };
                    // Enforce strict global connection cap before spawning any handler thread.
                    let prev = shared_bg.active_conns.fetch_add(1, Ordering::AcqRel);
                    if prev >= MAX_CONCURRENT_CONNS {
                        shared_bg.active_conns.fetch_sub(1, Ordering::AcqRel);
                        let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
                        write_http_json(
                            &mut stream,
                            503,
                            "Service Unavailable",
                            r#"{"ok":false,"error":"too many concurrent control connections"}"#,
                        );
                        continue;
                    }
                    let guard = ConnSlotGuard {
                        shared: Arc::clone(&shared_bg),
                    };
                    let _ = thread::Builder::new()
                        .name("wisp-ctrl-conn".into())
                        .spawn(move || {
                            let _conn_guard = guard;
                            handle_connection(stream, &_conn_guard.shared);
                        });
                }
            })
            .map_err(|err| RemoteControlStatus::Error {
                detail: format!("spawn control API thread failed: {err}"),
            })?;

        Ok(Self {
            addr,
            port_cfg: cfg.port,
            shared,
            join: Some(join),
        })
    }

    #[cfg(test)]
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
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
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(100));
        if let Some(j) = self.join.take() {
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

fn read_http_request(stream: &mut TcpStream) -> Result<ParsedHttpRequest, HttpParseError> {
    let mut raw = Vec::with_capacity(1024);
    let mut byte = [0_u8; 512];
    let header_end = loop {
        let n = stream.read(&mut byte).map_err(|_| HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "connection read failed before complete HTTP headers",
        })?;
        if n == 0 {
            return Err(HttpParseError {
                status: 400,
                reason: "Bad Request",
                detail: "unexpected EOF before HTTP headers",
            });
        }
        raw.extend_from_slice(&byte[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if raw.len() > MAX_HTTP_HEADER_BYTES {
            return Err(HttpParseError {
                status: 431,
                reason: "Request Header Fields Too Large",
                detail: "HTTP headers exceed 16 KiB limit",
            });
        }
    };

    let head_str = std::str::from_utf8(&raw[..header_end]).map_err(|_| HttpParseError {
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
    let parts: Vec<&str> = req_line.split(' ').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "malformed HTTP/1.1 request line",
        });
    }
    let method = parts[0];
    let target = parts[1];
    let version = parts[2];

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

    let mut body = raw[(header_end + 4)..].to_vec();
    if body.len() > content_len {
        return Err(HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "request body contains unexpected bytes beyond Content-Length",
        });
    }
    while body.len() < content_len {
        let rem = content_len - body.len();
        let mut chunk = vec![0_u8; rem.min(4096)];
        let n = stream.read(&mut chunk).map_err(|_| HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "truncated request body",
        })?;
        if n == 0 {
            return Err(HttpParseError {
                status: 400,
                reason: "Bad Request",
                detail: "unexpected EOF before Content-Length bytes received",
            });
        }
        body.extend_from_slice(&chunk[..n]);
    }
    if method == "GET" && content_len > 0 {
        return Err(HttpParseError {
            status: 400,
            reason: "Bad Request",
            detail: "GET requests must not include a request body",
        });
    }

    Ok(ParsedHttpRequest {
        method: method.to_string(),
        path,
        headers,
        body,
    })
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

fn write_http_json_with_headers(
    stream: &mut TcpStream,
    status_code: u16,
    reason: &str,
    extra_headers: &str,
    body_json: &str,
) {
    let resp = format!(
        "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n{extra_headers}Connection: close\r\n\r\n{body_json}",
        body_json.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn write_http_json(stream: &mut TcpStream, status_code: u16, reason: &str, body_json: &str) {
    write_http_json_with_headers(stream, status_code, reason, "", body_json);
}

fn handle_connection(mut stream: TcpStream, shared: &ServerShared) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
    let req = match read_http_request(&mut stream) {
        Ok(r) => r,
        Err(err) => {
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
            write_http_json_with_headers(&mut stream, err.status, err.reason, extra, &body);
            return;
        }
    };

    // Enforce Host header loopback check on every request (DNS-rebinding defense).
    if !is_valid_loopback_host(
        req.headers.get("host").map(String::as_str),
        shared.bound_port,
    ) {
        write_http_json(
            &mut stream,
            403,
            "Forbidden",
            r#"{"ok":false,"error":"forbidden: Host header must be loopback"}"#,
        );
        return;
    }

    if req.method == "GET" && req.path == "/api/v1/health" {
        let body = serde_json::json!({
            "ok": true,
            "app": "wisp",
            "version": replay_core::APP_VERSION,
            "protocol": 1,
            "auth_required": true,
        })
        .to_string();
        write_http_json(&mut stream, 200, "OK", &body);
        return;
    }

    // Reject cross-site browser Origin headers on mutating HTTP actions and WebSocket upgrades.
    let requires_origin_check = (req.method == "POST" && req.path == "/api/v1/action")
        || (req.method == "GET" && req.path == "/api/v1/ws");
    if requires_origin_check
        && !is_valid_loopback_origin(req.headers.get("origin").map(String::as_str))
    {
        write_http_json(
            &mut stream,
            403,
            "Forbidden",
            r#"{"ok":false,"error":"forbidden: cross-origin browser requests are blocked"}"#,
        );
        return;
    }

    if !verify_auth(&shared.token, &req) {
        write_http_json(
            &mut stream,
            401,
            "Unauthorized",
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
            write_http_json(
                &mut stream,
                400,
                "Bad Request",
                r#"{"ok":false,"error":"invalid WebSocket handshake: require Upgrade: websocket and Connection: Upgrade"}"#,
            );
            return;
        }
        match req.headers.get("sec-websocket-version").map(String::as_str) {
            Some("13") => {}
            _ => {
                write_http_json_with_headers(
                    &mut stream,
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
            write_http_json(
                &mut stream,
                400,
                "Bad Request",
                r#"{"ok":false,"error":"invalid Sec-WebSocket-Key (must be 16-byte base64 nonce)"}"#,
            );
            return;
        };

        let prev_ws = shared.ws_clients.fetch_add(1, Ordering::AcqRel);
        if prev_ws >= MAX_WS_CLIENTS {
            shared.ws_clients.fetch_sub(1, Ordering::AcqRel);
            write_http_json(
                &mut stream,
                503,
                "Service Unavailable",
                r#"{"ok":false,"error":"maximum concurrent WebSocket clients reached"}"#,
            );
            return;
        }
        let accept = compute_websocket_accept(ws_key.trim());
        let handshake = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        if stream.write_all(handshake.as_bytes()).is_err() || stream.flush().is_err() {
            shared.ws_clients.fetch_sub(1, Ordering::AcqRel);
            return;
        }
        let count = prev_ws + 1;
        (shared.callbacks.on_ws_count_changed)(count);
        debug!(
            ws_clients = count,
            "localhost Control API WebSocket connected"
        );

        run_websocket_session(stream, shared);

        let after = shared
            .ws_clients
            .fetch_sub(1, Ordering::AcqRel)
            .saturating_sub(1);
        (shared.callbacks.on_ws_count_changed)(after);
        debug!(
            ws_clients = after,
            "localhost Control API WebSocket disconnected"
        );
        return;
    }

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/v1/status") => {
            let snap = (shared.callbacks.on_get_snapshot)();
            let body = serde_json::json!({
                "ok": true,
                "status": snap,
            })
            .to_string();
            write_http_json(&mut stream, 200, "OK", &body);
        }
        ("POST", "/api/v1/action") => {
            let action: RemoteControlAction = match parse_remote_control_action_json(&req.body) {
                Ok(a) => a,
                Err(err) => {
                    let body = serde_json::json!({
                        "ok": false,
                        "error": err,
                    })
                    .to_string();
                    write_http_json(&mut stream, 400, "Bad Request", &body);
                    return;
                }
            };
            match (shared.callbacks.on_action)(action) {
                Ok(effect) => {
                    shared.bump_state_rev();
                    let snap = (shared.callbacks.on_get_snapshot)();
                    let body = serde_json::json!({
                        "ok": true,
                        "effect": effect,
                        "status": snap,
                    })
                    .to_string();
                    write_http_json(&mut stream, 200, "OK", &body);
                }
                Err(err) => {
                    let is_busy = err.contains("queue busy");
                    let body = serde_json::json!({
                        "ok": false,
                        "error": err,
                    })
                    .to_string();
                    if is_busy {
                        write_http_json_with_headers(
                            &mut stream,
                            503,
                            "Service Unavailable",
                            "Retry-After: 1\r\n",
                            &body,
                        );
                    } else {
                        write_http_json(&mut stream, 400, "Bad Request", &body);
                    }
                }
            }
        }
        _ => {
            write_http_json(
                &mut stream,
                404,
                "Not Found",
                r#"{"ok":false,"error":"unknown endpoint; use GET /api/v1/health, GET /api/v1/status, POST /api/v1/action, or GET /api/v1/ws"}"#,
            );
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

fn write_ws_frame(stream: &mut TcpStream, opcode: u8, payload: &[u8]) -> io::Result<()> {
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
    if len <= 125 {
        let mut frame = Vec::with_capacity(2 + len);
        frame.push(0x80 | op);
        frame.push(len as u8);
        frame.extend_from_slice(payload);
        stream.write_all(&frame)?;
        return stream.flush();
    }
    let mut hdr = Vec::with_capacity(10);
    hdr.push(0x80 | op);
    if len <= 65_535 {
        hdr.push(126);
        hdr.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        hdr.push(127);
        hdr.extend_from_slice(&(len as u64).to_be_bytes());
    }
    stream.write_all(&hdr)?;
    stream.write_all(payload)?;
    stream.flush()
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

/// Write an RFC 6455 Close frame and perform a graceful half-close + bounded unread-buffer drain.
///
/// On Windows Winsock, closing a TCP socket while unread bytes remain in its receive buffer (such
/// as mask key or payload bytes following a rejected 2-byte frame header) emits an immediate TCP
/// RST (`WSAECONNRESET` 10054) that can race ahead of the peer reading our Close frame.
fn close_ws_stream_gracefully(stream: &mut TcpStream, code: u16) {
    let _ = write_ws_frame(stream, 0x8, &code.to_be_bytes());
    let _ = stream.shutdown(std::net::Shutdown::Write);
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

    // No WebSocket extensions are negotiated; RFC 6455 Section 5.2 mandates RSV1-3 == 0.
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
    // Reject continuation frames and fragmented frames (only complete single-frame control & JSON
    // text messages are accepted on the Control API).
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
    if len as usize > MAX_WS_PAYLOAD_BYTES {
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

fn run_websocket_session(mut stream: TcpStream, shared: &ServerShared) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(120)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));

    // Push initial coalesced state immediately so Stream Deck / Touch Portal icons populate on connect.
    let (mut last_sent_rev, mut last_sent_frame) = shared.get_coalesced_ws_state(false);
    if write_ws_frame(&mut stream, 0x1, last_sent_frame.as_bytes()).is_err() {
        return;
    }
    let mut last_meter_check = Instant::now();

    while !shared.stop.load(Ordering::Acquire) {
        match read_ws_frame(&mut stream, true) {
            Ok(Some((0x1, payload))) => {
                let reply = match parse_remote_control_action_json(&payload)
                    .and_then(|action| (shared.callbacks.on_action)(action))
                {
                    Ok(effect) => {
                        let next_rev = shared.bump_state_rev();
                        let (rev, frame) = shared.get_coalesced_ws_state(true);
                        last_sent_rev = rev.max(next_rev);
                        last_sent_frame = frame;
                        last_meter_check = Instant::now();
                        let snap = (shared.callbacks.on_get_snapshot)();
                        let raw_ack = serde_json::json!({
                            "event": "ack",
                            "ok": true,
                            "effect": effect,
                            "rev": last_sent_rev,
                            "status": snap,
                        })
                        .to_string();
                        bound_outbound_ws_json(raw_ack, "ack", Some(last_sent_rev), Some(true))
                    }
                    Err(err) => {
                        let raw_err = serde_json::json!({
                            "event": "error",
                            "ok": false,
                            "error": err,
                        })
                        .to_string();
                        bound_outbound_ws_json(raw_err, "error", None, Some(false))
                    }
                };
                if write_ws_frame(&mut stream, 0x1, reply.as_bytes()).is_err() {
                    break;
                }
            }
            Ok(Some((0x9, payload))) => {
                if write_ws_frame(&mut stream, 0xA, &payload).is_err() {
                    break;
                }
            }
            Ok(Some((0xA, _))) | Ok(None) => {}
            Ok(Some((0x8, _))) => {
                close_ws_stream_gracefully(&mut stream, WS_CLOSE_NORMAL);
                break;
            }
            Ok(Some(_)) => {
                close_ws_stream_gracefully(&mut stream, WS_CLOSE_PROTOCOL_ERROR);
                break;
            }
            Err(WsFrameError::Protocol { code, reason }) => {
                warn!(
                    code,
                    reason, "closing WebSocket session on RFC 6455 protocol violation"
                );
                close_ws_stream_gracefully(&mut stream, code);
                break;
            }
            Err(WsFrameError::Io(err)) => {
                warn!(error = %err, "control API WebSocket read ended");
                break;
            }
        }

        // Push immediately on revision change or coalesce meter updates across all WS clients at 2 Hz.
        let cur_rev = shared.state_rev.load(Ordering::Acquire);
        if cur_rev != last_sent_rev || last_meter_check.elapsed() >= WS_METER_REFRESH_INTERVAL {
            last_meter_check = Instant::now();
            let (rev, frame) = shared.get_coalesced_ws_state(false);
            if rev != last_sent_rev || !Arc::ptr_eq(&frame, &last_sent_frame) {
                if write_ws_frame(&mut stream, 0x1, frame.as_bytes()).is_err() {
                    break;
                }
                last_sent_rev = rev;
                last_sent_frame = frame;
            }
        }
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
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        s.write_all(raw_req.as_bytes()).unwrap();
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        resp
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
}
