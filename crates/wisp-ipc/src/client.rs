//! Synchronous loopback TCP client for companion processes talking to `wisp.exe`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::Duration;

use crate::{
    ClipSidecar, ClipSummary, CompanionAction, CompanionEnvelopeReq, CompanionEvent,
    CompanionRequest, CompanionResponse, DaemonEndpointFile, ErrorCode, InstallFlavor, IpcError,
    PROTOCOL_VERSION, read_json_frame, write_json_frame,
};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3);

/// Handshake metadata returned by [`CompanionClient::hello`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DaemonHello {
    pub protocol_version: u32,
    pub app_version: String,
    pub install_flavor: InstallFlavor,
    pub pid: u32,
    pub capabilities: Vec<String>,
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

    /// Execute one authenticated request-response exchange.
    pub fn request(&self, request: CompanionRequest) -> Result<CompanionResponse, IpcError> {
        let mut stream = TcpStream::connect_timeout(&self.addr, self.timeout)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        let env = CompanionEnvelopeReq {
            token: self.token.clone(),
            request,
        };
        write_json_frame(&mut stream, &env)?;
        let resp: CompanionResponse = read_json_frame(&mut stream)?;
        if let CompanionResponse::Error { code, message } = resp {
            return Err(IpcError::Protocol { code, message });
        }
        Ok(resp)
    }

    /// Negotiate protocol version and retrieve daemon capabilities.
    pub fn hello(
        &self,
        client_id: impl Into<String>,
        client_version: impl Into<String>,
    ) -> Result<DaemonHello, IpcError> {
        match self.request(CompanionRequest::Hello {
            client_id: client_id.into(),
            client_version: client_version.into(),
            protocol_version: PROTOCOL_VERSION,
            pid: Some(std::process::id()),
        })? {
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

    /// Ping the daemon and return `(pid, protocol_version)`.
    pub fn ping(&self) -> Result<(u32, u32), IpcError> {
        match self.request(CompanionRequest::Ping)? {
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

    /// Notify the daemon that this companion started cleanly and is ready.
    pub fn report_ready(
        &self,
        client_id: impl Into<String>,
        client_version: impl Into<String>,
    ) -> Result<(), IpcError> {
        match self.request(CompanionRequest::ReportReady {
            client_id: client_id.into(),
            client_version: client_version.into(),
            pid: std::process::id(),
        })? {
            CompanionResponse::Ok => Ok(()),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected response to report-ready: {other:?}"),
            }),
        }
    }

    /// List clips in Wisp's active clip directory.
    pub fn list_clips(
        &self,
        limit: Option<usize>,
        offset: Option<usize>,
    ) -> Result<(Vec<ClipSummary>, usize), IpcError> {
        match self.request(CompanionRequest::ListClips { limit, offset })? {
            CompanionResponse::ClipList { clips, total } => Ok((clips, total)),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected response to list-clips: {other:?}"),
            }),
        }
    }

    /// Fetch `<clip>.wisp.json` metadata for a clip ID or path.
    pub fn get_clip_meta(
        &self,
        clip_id_or_path: impl Into<String>,
    ) -> Result<(PathBuf, ClipSidecar), IpcError> {
        match self.request(CompanionRequest::GetClipMeta {
            clip_id_or_path: clip_id_or_path.into(),
        })? {
            CompanionResponse::ClipMeta { clip_path, sidecar } => Ok((clip_path, *sidecar)),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected response to get-clip-meta: {other:?}"),
            }),
        }
    }

    /// Seek Wisp's clip player to `time_ms` inside `clip_path`.
    pub fn open_clip_at(
        &self,
        clip_path: PathBuf,
        time_ms: u64,
        autoplay: bool,
    ) -> Result<(), IpcError> {
        match self.request(CompanionRequest::OpenClipAt {
            clip_path,
            time_ms,
            autoplay,
        })? {
            CompanionResponse::Ok => Ok(()),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected response to open-clip-at: {other:?}"),
            }),
        }
    }

    /// Ask Wisp to save a manual clip from the replay buffer.
    pub fn trigger_manual_clip(
        &self,
        duration_sec: Option<u32>,
        tag: Option<String>,
    ) -> Result<bool, IpcError> {
        match self.request(CompanionRequest::TriggerManualClip { duration_sec, tag })? {
            CompanionResponse::ClipTriggered { queued } => Ok(queued),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected response to trigger-manual-clip: {other:?}"),
            }),
        }
    }

    /// Publish a live playhead scrub tick from the player window.
    pub fn publish_playhead(
        &self,
        clip_id: impl Into<String>,
        clip_path: PathBuf,
        position_ms: u64,
        playing: bool,
    ) -> Result<(), IpcError> {
        match self.request(CompanionRequest::PublishPlayhead {
            clip_id: clip_id.into(),
            clip_path,
            position_ms,
            playing,
        })? {
            CompanionResponse::Ok => Ok(()),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected response to publish-playhead: {other:?}"),
            }),
        }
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
        match self.request(CompanionRequest::LaunchCompanion {
            extension_id: extension_id.into(),
            action,
            clip_path,
            clip_id,
            time_ms,
        })? {
            CompanionResponse::Ok => Ok(()),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected response to launch-companion: {other:?}"),
            }),
        }
    }

    /// Open a persistent event stream subscription (`ClipSaved`, `PlayheadTick`, `ShutdownRequested`, etc.).
    pub fn subscribe_events(&self, filter: Vec<String>) -> Result<CompanionEventStream, IpcError> {
        let mut stream = TcpStream::connect_timeout(&self.addr, self.timeout)?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        let env = CompanionEnvelopeReq {
            token: self.token.clone(),
            request: CompanionRequest::SubscribeEvents { filter },
        };
        write_json_frame(&mut stream, &env)?;
        match read_json_frame::<_, CompanionResponse>(&mut stream)? {
            CompanionResponse::Subscribed { .. } => {
                stream.set_read_timeout(None)?;
                Ok(CompanionEventStream { stream })
            }
            CompanionResponse::Error { code, message } => Err(IpcError::Protocol { code, message }),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected response to subscribe-events: {other:?}"),
            }),
        }
    }
}

/// Active TCP stream receiving pushed [`CompanionEvent`] frames from the Wisp daemon.
pub struct CompanionEventStream {
    stream: TcpStream,
}

impl CompanionEventStream {
    /// Set an optional read timeout for [`Self::next_event`].
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> Result<(), IpcError> {
        Ok(self.stream.set_read_timeout(timeout)?)
    }

    /// Block until the next `(seq, CompanionEvent)` frame arrives from the daemon.
    pub fn next_event(&mut self) -> Result<(u64, CompanionEvent), IpcError> {
        match read_json_frame::<_, CompanionResponse>(&mut self.stream)? {
            CompanionResponse::Event { seq, event } => Ok((seq, event)),
            CompanionResponse::Error { code, message } => Err(IpcError::Protocol { code, message }),
            other => Err(IpcError::Protocol {
                code: ErrorCode::Internal,
                message: format!("unexpected frame on event stream: {other:?}"),
            }),
        }
    }
}
