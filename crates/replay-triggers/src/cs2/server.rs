//! Zero-dependency, zero-busy-wait localhost HTTP/1.1 receiver for Valve's official
//! Counter-Strike 2 Game State Integration (GSI).
//!
//! Strictly binds to `127.0.0.1:<port>`, authenticates every JSON POST against Wisp's persisted
//! CSPRNG token, manages `gamestate_integration_wisp.cfg` cleanly, and sleeps at 0.00% CPU while
//! idle using a blocking `TcpListener` unblocked deterministically on shutdown via self-connect.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use replay_core::{Cs2AutoClipConfig, Cs2GsiStatus, QpcTimestamp, constant_time_eq};
use serde_json::Value;
use tracing::{debug, info, warn};

use super::gsi::{Cs2AutoClipDirective, Cs2GsiTracker, Cs2LiveContext, GsiPayload};
use super::steam::{discover_cs2_install_dir, ensure_gsi_cfg, remove_gsi_cfg};

/// Maximum accepted HTTP request size (`512 KiB`; normal CS2 GSI payloads are `2–8 KiB`).
const MAX_HTTP_REQUEST_BYTES: usize = 512 * 1024;
/// Per-connection read/write timeout so stalled local clients can never hang the listener thread.
const HTTP_IO_TIMEOUT: Duration = Duration::from_millis(1000);
/// If no CS2 heartbeat arrives for 45 seconds (GSI heartbeat is 15s), transition status back to `Ready`.
const CONNECTED_STALE_TIMEOUT: Duration = Duration::from_secs(45);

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

/// Running localhost CS2 GSI listener owned by Wisp's background replay engine.
pub struct Cs2GsiServer {
    port: u16,
    auth_token: String,
    custom_cs2_dir: Option<PathBuf>,
    managed_cs2_root: Option<PathBuf>,
    addr: Option<SocketAddr>,
    stop: Arc<AtomicBool>,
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

        let join = listener.map(|listener| {
            let stop_bg = Arc::clone(&stop);
            let shared_bg = Arc::clone(&shared);
            let expected_token = auth_token.clone();
            thread::Builder::new()
                .name("cs2-gsi-listener".into())
                .spawn(move || {
                    run_listener_loop(
                        listener,
                        bound_port,
                        expected_token,
                        clock,
                        stop_bg,
                        shared_bg,
                    );
                })
                .expect("failed to spawn cs2-gsi-listener thread")
        });

        Self {
            port: bound_port,
            auth_token,
            custom_cs2_dir,
            managed_cs2_root,
            addr,
            stop,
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
        let mut st = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.config = cfg;
        st.lookback_secs = lookback_secs;
    }

    /// Bound loopback socket address (useful in tests using ephemeral port `0`).
    #[must_use]
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.addr
    }

    /// Current live GSI status (automatically falls back to `Ready` if CS2 stops sending heartbeats).
    #[must_use]
    pub fn status(&self) -> Cs2GsiStatus {
        let mut st = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let st = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let mut st = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.directives.drain(..).collect()
    }

    /// Stop the listener thread cleanly; optionally remove `gamestate_integration_wisp.cfg`.
    pub fn stop(mut self, remove_cfg: bool) {
        self.stop_inner(remove_cfg);
    }

    fn stop_inner(&mut self, remove_cfg: bool) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(addr) = self.addr {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(120));
        }
        if let Some(j) = self.join.take() {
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

fn run_listener_loop(
    listener: TcpListener,
    bound_port: u16,
    expected_token: String,
    clock: Cs2QpcClock,
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedState>>,
) {
    let initial_lookback = shared
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .lookback_secs;
    let mut tracker = Cs2GsiTracker::new(initial_lookback);

    info!(port = bound_port, "CS2 GSI localhost listener started");

    for incoming in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(mut stream) = incoming else {
            continue;
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Some(body) = read_http_json_request(&mut stream, &expected_token) else {
            continue;
        };
        let Some(payload) = GsiPayload::from_json(&body) else {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            continue;
        };
        let now_qpc = clock();

        let (cfg, lookback) = {
            let st = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (st.config.clone(), st.lookback_secs)
        };
        tracker.set_buffer_lookback_secs(lookback);
        let directives = tracker.observe(&cfg, &payload, now_qpc);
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
            let mut st = shared
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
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
        let _ =
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    }

    if let Some(flush_dir) = tracker.flush_active_clip() {
        let mut st = shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.directives.push_back(flush_dir);
    }
    debug!(
        port = bound_port,
        "CS2 GSI localhost listener stopped cleanly"
    );
}

/// Read one HTTP/1.1 POST request with JSON body, validate `auth.token`, and send error
/// responses (`413 Payload Too Large`, `400 Bad Request`, or `403 Forbidden`) on failure.
/// On success, returns the parsed JSON body while leaving `200 OK` to the caller so state updates
/// commit before closing the connection.
pub(crate) fn read_http_json_request(
    stream: &mut TcpStream,
    expected_token: &str,
) -> Option<Value> {
    let _ = stream.set_read_timeout(Some(HTTP_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(HTTP_IO_TIMEOUT));

    let mut raw: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 8192];
    let mut header_end: Option<usize> = None;
    let mut content_length: Option<usize> = None;

    loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > MAX_HTTP_REQUEST_BYTES {
            let _ = stream.write_all(
                b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return None;
        }

        if header_end.is_none()
            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
        {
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
                let _ = stream.write_all(
                    b"HTTP/1.1 413 Payload Too Large\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return None;
            };
            if expects_continue && raw.len() < total_len {
                let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            }
            header_end = Some(hdr_end);
            content_length = Some(body_len);
        }

        if let (Some(start), Some(len)) = (header_end, content_length)
            && let Some(end) = start.checked_add(len)
            && raw.len() >= end
        {
            let body = &raw[start..end];
            let Ok(val) = serde_json::from_slice::<Value>(body) else {
                let _ = stream.write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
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
                let _ = stream.write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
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

    fn post_raw(addr: SocketAddr, req_chunks: &[&[u8]]) -> String {
        let mut s = TcpStream::connect(addr).expect("connect to GSI server");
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

    #[test]
    fn localhost_server_authenticates_handles_fragmented_http_and_emits_directives() {
        let now_secs = Arc::new(AtomicI64::new(100));
        let clock_ref = Arc::clone(&now_secs);
        let clock: Cs2QpcClock = Arc::new(move || {
            QpcTimestamp::from_hns(clock_ref.load(Ordering::SeqCst) * HNS_PER_SECOND)
        });

        let cfg = Cs2AutoClipConfig {
            enabled: true,
            port: 0, // ephemeral test port
            auth_token: "test_token_42".into(),
            kill: true,
            ..Default::default()
        };
        let server = Cs2GsiServer::start(cfg, 60, clock, false);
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

        // Give the listener thread a tiny window to push directives into the shared queue.
        let mut dirs = Vec::new();
        for _ in 0..20 {
            dirs.extend(server.drain_directives());
            if dirs.len() >= 2 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(dirs.len(), 2);
        assert!(
            matches!(&dirs[0], Cs2AutoClipDirective::AddBookmark { label, .. } if label.contains("AK-47 [HS]"))
        );
        assert!(
            matches!(&dirs[1], Cs2AutoClipDirective::UpsertClip { trigger, .. } if trigger.label == "cs2-kill" && trigger.game.as_deref() == Some("CS2"))
        );

        server.stop(false);
    }
}
