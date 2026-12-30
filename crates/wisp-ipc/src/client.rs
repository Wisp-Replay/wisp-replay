//! Synchronous loopback TCP client for companion processes talking to `wisp.exe`.

use std::io::{BufReader, ErrorKind, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

use crate::{
    ClipSidecar, ClipSummary, CompanionAction, CompanionEnvelopeReq, CompanionEvent,
    CompanionRequest, CompanionResponse, DaemonEndpointFile, ErrorCode, InstallFlavor, IpcError,
    PROTOCOL_VERSION, encode_json_frame, read_json_frame, write_json_frame,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);
const RPC_READ_BUF_BYTES: usize = 8 * 1024;
const EVENT_READ_BUF_BYTES: usize = 16 * 1024;

/// Handshake metadata returned by [`CompanionClient::hello`] and [`CompanionSession::hello`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonHello {
    pub protocol_version: u32,
    pub app_version: String,
    pub install_flavor: InstallFlavor,
    pub pid: u32,
    pub capabilities: Vec<String>,
}

fn connect_stream(addr: SocketAddr, timeout: Duration) -> Result<TcpStream, IpcError> {
    let stream = TcpStream::connect_timeout(&addr, timeout)?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(stream)
}

fn is_retryable_disconnect(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::UnexpectedEof
            | ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
    )
}

fn unwrap_error_response(resp: CompanionResponse) -> Result<CompanionResponse, IpcError> {
    if let CompanionResponse::Error { code, message } = resp {
        return Err(IpcError::Protocol { code, message });
    }
    Ok(resp)
}

fn parse_hello_ack(resp: CompanionResponse) -> Result<DaemonHello, IpcError> {
    match resp {
        CompanionResponse::HelloAck {
            protocol_version,
            app_version,
            install_flavor,
            pid,
            capabilities,
        } => Ok(DaemonHello {
            protocol_version,
            app_version,
            install_flavor,
            pid,
            capabilities,
        }),
        other => Err(IpcError::Protocol {
            code: ErrorCode::Internal,
            message: format!("unexpected response to hello: {other:?}"),
        }),
    }
}

fn parse_pong(resp: CompanionResponse) -> Result<(u32, u32), IpcError> {
    match resp {
        CompanionResponse::Pong {
            pid,
            protocol_version,
        } => Ok((pid, protocol_version)),
        other => Err(IpcError::Protocol {
            code: ErrorCode::Internal,
            message: format!("unexpected response to ping: {other:?}"),
        }),
    }
}

fn parse_ok(op: &str, resp: CompanionResponse) -> Result<(), IpcError> {
    match resp {
        CompanionResponse::Ok => Ok(()),
        other => Err(IpcError::Protocol {
            code: ErrorCode::Internal,
            message: format!("unexpected response to {op}: {other:?}"),
        }),
    }
}

fn parse_clip_list(resp: CompanionResponse) -> Result<(Vec<ClipSummary>, usize), IpcError> {
    match resp {
        CompanionResponse::ClipList { clips, total } => Ok((clips, total)),
        other => Err(IpcError::Protocol {
            code: ErrorCode::Internal,
            message: format!("unexpected response to list-clips: {other:?}"),
        }),
    }
}

fn parse_clip_meta(resp: CompanionResponse) -> Result<(PathBuf, ClipSidecar), IpcError> {
    match resp {
        CompanionResponse::ClipMeta { clip_path, sidecar } => Ok((clip_path, *sidecar)),
        other => Err(IpcError::Protocol {
            code: ErrorCode::Internal,
            message: format!("unexpected response to get-clip-meta: {other:?}"),
        }),
    }
}

fn parse_clip_triggered(resp: CompanionResponse) -> Result<bool, IpcError> {
    match resp {
        CompanionResponse::ClipTriggered { queued } => Ok(queued),
        other => Err(IpcError::Protocol {
            code: ErrorCode::Internal,
            message: format!("unexpected response to trigger-manual-clip: {other:?}"),
        }),
    }
}

/// Lightweight loopback client targeting Wisp's companion JSON port.
#[derive(Clone, Debug)]
pub struct CompanionClient {
    addr: SocketAddr,
    token: String,
    timeout: Duration,
}

impl CompanionClient {
    /// Construct a client from a parsed `daemon.ipc` file.
    pub fn from_endpoint(ep: &DaemonEndpointFile) -> Result<Self, IpcError> {
        let port = ep.companion_port.ok_or_else(|| {
            IpcError::Validation("daemon.ipc does not advertise companion_port".into())
        })?;
        Ok(Self::new(port, ep.token.clone()))
    }

    /// Construct a client directly from loopback `port` and bearer `token`.
    #[must_use]
    pub fn new(port: u16, token: String) -> Self {
        Self {
            addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            token,
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Override connect/read/write timeout for request-response RPC calls.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Open a persistent authenticated RPC session that reuses one `TCP_NODELAY` connection
    /// across multiple sequential requests and transparently reconnects after EOF/server restart.
    pub fn connect_session(&self) -> Result<CompanionSession, IpcError> {
        CompanionSession::connect(self.addr, self.token.clone(), self.timeout)
    }

    /// Execute one authenticated request-response exchange over a fresh TCP connection.
    pub fn request(&self, request: CompanionRequest) -> Result<CompanionResponse, IpcError> {
        let stream = connect_stream(self.addr, self.timeout)?;
        let mut reader = BufReader::with_capacity(RPC_READ_BUF_BYTES, stream);
        let env = CompanionEnvelopeReq {
            token: self.token.clone(),
            request,
        };
        write_json_frame(reader.get_mut(), &env)?;
        let resp: CompanionResponse = read_json_frame(&mut reader)?;
        unwrap_error_response(resp)
    }

    /// Negotiate protocol version and retrieve daemon capabilities.
    pub fn hello(
        &self,
        client_id: impl Into<String>,
        client_version: impl Into<String>,
    ) -> Result<DaemonHello, IpcError> {
        parse_hello_ack(self.request(CompanionRequest::Hello {
            client_id: client_id.into(),
            client_version: client_version.into(),
            protocol_version: PROTOCOL_VERSION,
            pid: Some(std::process::id()),
        })?)
    }

    /// Ping the daemon and return `(pid, protocol_version)`.
    pub fn ping(&self) -> Result<(u32, u32), IpcError> {
        parse_pong(self.request(CompanionRequest::Ping)?)
    }

    /// Notify the daemon that this companion started cleanly and is ready.
    pub fn report_ready(
        &self,
        client_id: impl Into<String>,
        client_version: impl Into<String>,
    ) -> Result<(), IpcError> {
        parse_ok(
            "report-ready",
            self.request(CompanionRequest::ReportReady {
                client_id: client_id.into(),
                client_version: client_version.into(),
                pid: std::process::id(),
            })?,
        )
    }

    /// List clips in Wisp's active clip directory.
    pub fn list_clips(
        &self,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<(Vec<ClipSummary>, usize), IpcError> {
        parse_clip_list(self.request(CompanionRequest::ListClips { limit, offset })?)
    }

    /// Fetch `<clip>.wisp.json` metadata for a clip ID or path.
    pub fn get_clip_meta(
        &self,
        clip_id_or_path: impl Into<String>,
    ) -> Result<(PathBuf, ClipSidecar), IpcError> {
        parse_clip_meta(self.request(CompanionRequest::GetClipMeta {
            clip_id_or_path: clip_id_or_path.into(),
        })?)
    }

    /// Seek Wisp's clip player to `time_ms` inside `clip_path`.
    pub fn open_clip_at(
        &self,
        clip_path: PathBuf,
        time_ms: u64,
        autoplay: bool,
    ) -> Result<(), IpcError> {
        parse_ok(
            "open-clip-at",
            self.request(CompanionRequest::OpenClipAt {
                clip_path,
                time_ms,
                autoplay,
            })?,
        )
    }

    /// Ask Wisp to save a manual clip from the replay buffer.
    pub fn trigger_manual_clip(
        &self,
        duration_sec: Option<u32>,
        tag: Option<String>,
    ) -> Result<bool, IpcError> {
        parse_clip_triggered(
            self.request(CompanionRequest::TriggerManualClip { duration_sec, tag })?,
        )
    }

    /// Publish a live playhead scrub tick from the player window.
    pub fn publish_playhead(
        &self,
        clip_id: impl Into<String>,
        clip_path: PathBuf,
        position_ms: u64,
        playing: bool,
    ) -> Result<(), IpcError> {
        parse_ok(
            "publish-playhead",
            self.request(CompanionRequest::PublishPlayhead {
                clip_id: clip_id.into(),
                clip_path,
                position_ms,
                playing,
            })?,
        )
    }

    /// Request a companion action dispatch.
    pub fn launch_companion(
        &self,
        extension_id: impl Into<String>,
        action: CompanionAction,
        clip_path: Option<PathBuf>,
        clip_id: Option<String>,
        time_ms: Option<u64>,
    ) -> Result<(), IpcError> {
        parse_ok(
            "launch-companion",
            self.request(CompanionRequest::LaunchCompanion {
                extension_id: extension_id.into(),
                action,
                clip_path,
                clip_id,
                time_ms,
            })?,
        )
    }

    /// Open a persistent event stream subscription (`ClipSaved`, `PlayheadTick`, `ShutdownRequested`, etc.).
    pub fn subscribe_events(&self, filter: Vec<String>) -> Result<CompanionEventStream, IpcError> {
        let stream = connect_stream(self.addr, self.timeout)?;
        let mut reader = BufReader::with_capacity(EVENT_READ_BUF_BYTES, stream);
        let env = CompanionEnvelopeReq {
            token: self.token.clone(),
            request: CompanionRequest::SubscribeEvents { filter },
        };
        write_json_frame(reader.get_mut(), &env)?;
        match read_json_frame::<_, CompanionResponse>(&mut reader)? {
            CompanionResponse::Subscribed { .. } => {
                reader.get_ref().set_read_timeout(None)?;
                Ok(CompanionEventStream { reader })
            }
            CompanionResponse::Error { code, message } => Err(IpcError::Protocol { code, message }),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected response to subscribe-events: {other:?}"),
            }),
        }
    }
}

/// Persistent authenticated loopback RPC session that reuses a single `TCP_NODELAY` connection
/// across sequential requests and transparently reconnects once on EOF/reset.
#[derive(Debug)]
pub struct CompanionSession {
    addr: SocketAddr,
    token: String,
    timeout: Duration,
    reader: Option<BufReader<TcpStream>>,
}

impl CompanionSession {
    fn connect(addr: SocketAddr, token: String, timeout: Duration) -> Result<Self, IpcError> {
        let stream = connect_stream(addr, timeout)?;
        Ok(Self {
            addr,
            token,
            timeout,
            reader: Some(BufReader::with_capacity(RPC_READ_BUF_BYTES, stream)),
        })
    }

    /// Override connect/read/write timeout for subsequent requests on this session.
    pub fn set_timeout(&mut self, timeout: Duration) -> Result<(), IpcError> {
        self.timeout = timeout;
        if let Some(ref reader) = self.reader {
            reader.get_ref().set_read_timeout(Some(timeout))?;
            reader.get_ref().set_write_timeout(Some(timeout))?;
        }
        Ok(())
    }

    fn exchange_once(&mut self, encoded_frame: &[u8]) -> Result<CompanionResponse, IpcError> {
        let reader = match self.reader.as_mut() {
            Some(r) => r,
            None => {
                let stream = connect_stream(self.addr, self.timeout)?;
                self.reader
                    .insert(BufReader::with_capacity(RPC_READ_BUF_BYTES, stream))
            }
        };
        let send_and_recv = (|| -> Result<CompanionResponse, IpcError> {
            let writer = reader.get_mut();
            writer.write_all(encoded_frame)?;
            writer.flush()?;
            read_json_frame(reader)
        })();

        match send_and_recv {
            Ok(resp) => {
                if matches!(
                    resp,
                    CompanionResponse::Error {
                        code: ErrorCode::Unauthorized,
                        ..
                    }
                ) {
                    self.reader = None;
                }
                Ok(resp)
            }
            Err(err) => {
                self.reader = None;
                Err(err)
            }
        }
    }

    /// Execute one authenticated request-response exchange, reusing the open TCP connection when
    /// available and transparently reconnecting once if a reused connection hits EOF/reset.
    pub fn request(&mut self, request: CompanionRequest) -> Result<CompanionResponse, IpcError> {
        let env = CompanionEnvelopeReq {
            token: self.token.clone(),
            request,
        };
        let encoded_frame = encode_json_frame(&env)?;
        let was_reused = self.reader.is_some();

        match self.exchange_once(&encoded_frame) {
            Ok(resp) => unwrap_error_response(resp),
            Err(IpcError::Io(ref io_err)) if was_reused && is_retryable_disconnect(io_err) => {
                let resp = self.exchange_once(&encoded_frame)?;
                unwrap_error_response(resp)
            }
            Err(err) => Err(err),
        }
    }

    /// Negotiate protocol version and retrieve daemon capabilities.
    pub fn hello(
        &mut self,
        client_id: impl Into<String>,
        client_version: impl Into<String>,
    ) -> Result<DaemonHello, IpcError> {
        parse_hello_ack(self.request(CompanionRequest::Hello {
            client_id: client_id.into(),
            client_version: client_version.into(),
            protocol_version: PROTOCOL_VERSION,
            pid: Some(std::process::id()),
        })?)
    }

    /// Ping the daemon and return `(pid, protocol_version)`.
    pub fn ping(&mut self) -> Result<(u32, u32), IpcError> {
        parse_pong(self.request(CompanionRequest::Ping)?)
    }

    /// Notify the daemon that this companion started cleanly and is ready.
    pub fn report_ready(
        &mut self,
        client_id: impl Into<String>,
        client_version: impl Into<String>,
    ) -> Result<(), IpcError> {
        parse_ok(
            "report-ready",
            self.request(CompanionRequest::ReportReady {
                client_id: client_id.into(),
                client_version: client_version.into(),
                pid: std::process::id(),
            })?,
        )
    }

    /// List clips in Wisp's active clip directory.
    pub fn list_clips(
        &mut self,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<(Vec<ClipSummary>, usize), IpcError> {
        parse_clip_list(self.request(CompanionRequest::ListClips { limit, offset })?)
    }

    /// Fetch `<clip>.wisp.json` metadata for a clip ID or path.
    pub fn get_clip_meta(
        &mut self,
        clip_id_or_path: impl Into<String>,
    ) -> Result<(PathBuf, ClipSidecar), IpcError> {
        parse_clip_meta(self.request(CompanionRequest::GetClipMeta {
            clip_id_or_path: clip_id_or_path.into(),
        })?)
    }

    /// Seek Wisp's clip player to `time_ms` inside `clip_path`.
    pub fn open_clip_at(
        &mut self,
        clip_path: PathBuf,
        time_ms: u64,
        autoplay: bool,
    ) -> Result<(), IpcError> {
        parse_ok(
            "open-clip-at",
            self.request(CompanionRequest::OpenClipAt {
                clip_path,
                time_ms,
                autoplay,
            })?,
        )
    }

    /// Ask Wisp to save a manual clip from the replay buffer.
    pub fn trigger_manual_clip(
        &mut self,
        duration_sec: Option<u32>,
        tag: Option<String>,
    ) -> Result<bool, IpcError> {
        parse_clip_triggered(
            self.request(CompanionRequest::TriggerManualClip { duration_sec, tag })?,
        )
    }

    /// Publish a live playhead scrub tick from the player window.
    pub fn publish_playhead(
        &mut self,
        clip_id: impl Into<String>,
        clip_path: PathBuf,
        position_ms: u64,
        playing: bool,
    ) -> Result<(), IpcError> {
        parse_ok(
            "publish-playhead",
            self.request(CompanionRequest::PublishPlayhead {
                clip_id: clip_id.into(),
                clip_path,
                position_ms,
                playing,
            })?,
        )
    }

    /// Request a companion action dispatch.
    pub fn launch_companion(
        &mut self,
        extension_id: impl Into<String>,
        action: CompanionAction,
        clip_path: Option<PathBuf>,
        clip_id: Option<String>,
        time_ms: Option<u64>,
    ) -> Result<(), IpcError> {
        parse_ok(
            "launch-companion",
            self.request(CompanionRequest::LaunchCompanion {
                extension_id: extension_id.into(),
                action,
                clip_path,
                clip_id,
                time_ms,
            })?,
        )
    }
}

/// Active TCP stream receiving pushed [`CompanionEvent`] frames from the Wisp daemon.
pub struct CompanionEventStream {
    reader: BufReader<TcpStream>,
}

impl CompanionEventStream {
    /// Set an optional read timeout for [`Self::next_event`].
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), IpcError> {
        Ok(self.reader.get_ref().set_read_timeout(timeout)?)
    }

    /// Block until the next `(seq, CompanionEvent)` frame arrives from the daemon.
    pub fn next_event(&mut self) -> Result<(u64, CompanionEvent), IpcError> {
        match read_json_frame::<_, CompanionResponse>(&mut self.reader)? {
            CompanionResponse::Event { seq, event } => Ok((seq, event)),
            CompanionResponse::Error { code, message } => Err(IpcError::Protocol { code, message }),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected frame on event stream: {other:?}"),
            }),
        }
    }
}
