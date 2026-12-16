use super::pricing::{Meter, Screened};
use super::*;
use crate::{
    ToolOutput,
    contract::RunningTask,
    embedded::{HandCalls, OwnedToolContext},
    runtime::ToolRuntime,
};
use nanocode_sync::{Sink, SinkExt, Stream, StreamExt};
use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode_executor::{TcpListener, TcpStream};
use nanocode_io::{AsyncRead, AsyncWrite};
use nanocode_sync::{Atom, Signal, Slot};
use nanocode_sync::{mpsc, watch};
use nanocode_websocket::{IntoClientRequest, Message, WebSocketStream};

#[derive(Clone, Copy)]
pub struct SocketPolicy {
    pub max_frame_bytes: usize,
    pub request_timeout: Duration,
}

impl SocketPolicy {
    #[must_use]
    pub fn runner() -> Self {
        Self {
            max_frame_bytes: nanocode_websocket::WebSocketConfig::default().message_bytes_max,
            request_timeout: crate::attachment::HEARTBEAT_INTERVAL * 2,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SocketShutdown {
    token: Arc<Signal>,
    reason: Arc<Atom<Option<&'static str>>>,
}

impl SocketShutdown {
    pub(crate) fn close(&self) {
        self.token.fire();
    }

    pub(crate) fn reject(&self, reason: &'static str) {
        self.reason.set(Some(reason));
        self.token.fire();
    }

    pub(crate) fn revoke(&self) {
        self.reject(nanocode_tool_host::attachment::ATTACHMENT_REVOKED_REASON);
    }
}

use super::RemoteFrame as Frame;

struct FireOnDrop(Arc<Signal>);

impl Drop for FireOnDrop {
    fn drop(&mut self) {
        self.0.fire();
    }
}

pub struct SocketTransport {
    client: RemoteClient,
    closed: Arc<watch::Sender<Option<String>>>,
    definitions: Vec<ToolDefinition>,
    name: Option<String>,
    workspace: Option<String>,
    runtime_id: Option<String>,
    environment: Option<HandEnvironment>,
    capabilities: Vec<HandCapability>,
    tools_only: bool,
    version: Option<String>,
    host: Option<HandHostInfo>,
    shutdown: SocketShutdown,
    _shutdown: FireOnDrop,
}

#[must_use]
pub fn local_environment() -> HandEnvironment {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    HandEnvironment {
        platform: Some(platform.to_owned()),
        os_version: nanocode_home::shell::os_version()
            .filter(|version| !version.is_empty())
            .map(str::to_owned),
        shell: std::env::var_os("SHELL")
            .map(PathBuf::from)
            .and_then(|shell| {
                shell
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .or_else(|| Some(nanocode_home::shell::default_shell_name().to_owned())),
        git_repository: None,
        git_status: None,
    }
}

#[must_use]
pub fn local_host_info() -> HandHostInfo {
    HandHostInfo {
        os_name: Some(std::env::consts::OS.to_owned()),
        kernel: nanocode_home::shell::os_version()
            .filter(|version| !version.is_empty())
            .map(str::to_owned),
        architecture: Some(std::env::consts::ARCH.to_owned()),
        cpu_cores: std::thread::available_parallelism()
            .ok()
            .and_then(|cores| u32::try_from(cores.get()).ok()),
        ..HandHostInfo::default()
    }
}

pub(super) fn error(value: impl std::fmt::Display) -> CodeModeHostError {
    CodeModeHostError::new(value.to_string())
}

pub(super) fn validate_policy(policy: SocketPolicy) -> Result<(), CodeModeHostError> {
    if policy.max_frame_bytes == 0 || policy.request_timeout.is_zero() {
        return Err(error(
            "max_frame_bytes and request_timeout must be positive",
        ));
    }
    if nanocode_platform::now()
        .checked_add(policy.request_timeout)
        .is_none()
    {
        return Err(error("request_timeout exceeds the clock range"));
    }
    if (policy.request_timeout / 2).is_zero() {
        return Err(error(
            "request_timeout must be at least 2ns so the heartbeat can ping every half request_timeout",
        ));
    }
    Ok(())
}

struct Liveness {
    origin: nanocode_platform::Instant,
    last_inbound_us: AtomicU64,
    probe_us: AtomicU64,
    heard: Signal,
    close_code: AtomicU16,
}

impl Liveness {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            origin: nanocode_platform::now(),
            last_inbound_us: AtomicU64::new(0),
            probe_us: AtomicU64::new(0),
            heard: Signal::new(),
            close_code: AtomicU16::new(0),
        })
    }
    fn close_code(&self) -> Option<u16> {
        Some(self.close_code.load(Ordering::Relaxed)).filter(|code| *code != 0)
    }
    fn elapsed_us(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_micros()).unwrap_or(u64::MAX)
    }
    fn touch(&self) {
        self.last_inbound_us
            .store(self.elapsed_us(), Ordering::Relaxed);
    }
    fn probe_sent(&self, started_us: u64) {
        if self.probe_us.load(Ordering::Relaxed) <= self.last_inbound_us.load(Ordering::Relaxed) {
            self.probe_us.store(started_us, Ordering::Relaxed);
        }
    }
    fn unanswered_probe_age(&self) -> Option<Duration> {
        let probe = self.probe_us.load(Ordering::Relaxed);
        (probe > self.last_inbound_us.load(Ordering::Relaxed))
            .then(|| Duration::from_micros(self.elapsed_us().saturating_sub(probe)))
    }
    async fn watch(&self, window: Duration) {
        loop {
            match self.unanswered_probe_age() {
                Some(age) if age >= window => return,
                Some(age) => nanocode_platform::sleep(window - age).await,
                None => nanocode_platform::sleep(window).await,
            }
        }
    }
}

const UNRESPONSIVE: &str =
    "remote peer did not answer a WebSocket heartbeat ping within half of request_timeout";

async fn read_live_batch<S: Stream<Item = Result<Message, nanocode_websocket::Error>> + Unpin>(
    socket: &mut S,
    liveness: &Liveness,
    decoder: Option<&mut WireDecoder>,
    watchdog: std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
) -> Result<Option<Vec<String>>, CodeModeHostError> {
    nanocode_sync::select! {
        texts = read_frames(socket, liveness, decoder) => texts,
        () = watchdog => Err(error(UNRESPONSIVE)),
    }
}

const READ_BUFFER_BYTES: usize = 128 * 1024;

fn config(policy: SocketPolicy) -> nanocode_websocket::WebSocketConfig {
    nanocode_websocket::WebSocketConfig::default()
        .read_buffer_bytes(READ_BUFFER_BYTES)
        .message_bytes_max(policy.max_frame_bytes)
        .frame_bytes_max(policy.max_frame_bytes)
}

pub(super) type DialedSocket = WebSocketStream<nanocode_websocket::MaybeTlsStream<TcpStream>>;

pub(super) enum Dial {
    Rejected(CodeModeHostError, Option<u16>),
    Failed(CodeModeHostError),
}

async fn connect(
    target: crate::attachment::AttachmentTarget,
    policy: SocketPolicy,
) -> Result<(DialedSocket, bool), CodeModeHostError> {
    dial_staged(&target, &nanocode_http::types::HeaderMap::new(), policy)
        .await
        .map(|(socket, _, _, zstd)| (socket, zstd))
        .map_err(|failure| match failure {
            Dial::Rejected(error, _) | Dial::Failed(error) => error,
        })
}

pub(super) fn request_headers(
    pairs: &[(String, String)],
) -> Result<nanocode_http::types::HeaderMap, CodeModeHostError> {
    let mut headers = nanocode_http::types::HeaderMap::new();
    for (name, value) in pairs {
        let header = nanocode_http::types::HeaderName::from_bytes(name.as_bytes())
            .map_err(|issue| error(format!("invalid hand header name {name:?}: {issue}")))?;
        let reserved = [
            nanocode_http::types::header::AUTHORIZATION,
            nanocode_http::types::header::CONNECTION,
            nanocode_http::types::header::HOST,
            nanocode_http::types::header::UPGRADE,
        ]
        .contains(&header)
            || header.as_str().starts_with("sec-websocket-");
        if reserved {
            return Err(error(format!(
                "hand header {name:?} is set by the WebSocket upgrade or the runner credential"
            )));
        }
        let value = nanocode_http::types::HeaderValue::from_str(value)
            .map_err(|issue| error(format!("invalid value for hand header {name:?}: {issue}")))?;
        headers.append(header, value);
    }
    Ok(headers)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DialStages {
    pub trust: Duration,
    pub dns: Duration,
    pub tcp: Duration,
    pub tls: Duration,
    pub upgrade: Duration,
}

impl DialStages {
    #[must_use]
    pub fn total(&self) -> Duration {
        self.trust + self.dns + self.tcp + self.tls + self.upgrade
    }
}

pub(super) async fn dial_staged(
    target: &crate::attachment::AttachmentTarget,
    headers: &nanocode_http::types::HeaderMap,
    policy: SocketPolicy,
) -> Result<(DialedSocket, DialStages, Option<String>, bool), Dial> {
    validate_policy(policy).map_err(|issue| Dial::Rejected(issue, None))?;
    nanocode_tls::install_default_rustls_crypto_provider();
    let mut request = target
        .endpoint()
        .as_str()
        .into_client_request()
        .map_err(|issue| Dial::Rejected(error(issue), None))?;
    let mut bearer =
        nanocode_http::types::HeaderValue::from_str(&format!("Bearer {}", target.bearer()))
            .map_err(|issue| Dial::Rejected(error(issue), None))?;
    bearer.set_sensitive(true);
    for (name, value) in headers {
        request.headers_mut().append(name, value.clone());
    }
    request
        .headers_mut()
        .insert(nanocode_http::types::header::AUTHORIZATION, bearer);
    request.headers_mut().insert(
        WIRE_HEADER,
        nanocode_http::types::HeaderValue::from_static(WIRE_ZSTD_STREAM),
    );
    let mut stages = DialStages::default();
    let mut stage = nanocode_platform::now();
    let mut lap = |at: &mut Duration| {
        let now = nanocode_platform::now();
        *at = now - stage;
        stage = now;
    };
    let offered = request
        .headers()
        .get(crate::remote::CATALOG_HEADER)
        .cloned();
    let secure = request.uri().scheme_str() == Some("wss");
    let tls = if secure {
        Some(
            nanocode_tls::native_client_config()
                .await
                .map_err(|issue| Dial::Failed(error(issue)))?,
        )
    } else {
        None
    };
    lap(&mut stages.trust);
    let uri = request.uri().clone();
    let host = uri
        .host()
        .ok_or_else(|| Dial::Rejected(error("the brain URL has no host"), None))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_owned();
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let socket = nanocode_platform::timeout(policy.request_timeout, async {
        let addresses = nanocode_executor::lookup_host((host.as_str(), port))
            .await
            .map_err(|issue| Dial::Failed(error(format!("resolving {host}: {issue}"))))?
            .collect::<Vec<_>>();
        lap(&mut stages.dns);
        let tcp = TcpStream::connect(addresses.as_slice())
            .await
            .map_err(|issue| {
                Dial::Failed(error(format!("connecting to {host}:{port}: {issue}")))
            })?;
        tcp.set_nodelay(true)
            .map_err(|issue| Dial::Failed(error(issue)))?;
        lap(&mut stages.tcp);
        let stream = match tls {
            Some(tls) => {
                let name = nanocode_tls::rustls::pki_types::ServerName::try_from(host.clone())
                    .map_err(|issue| Dial::Rejected(error(issue), None))?;
                let stream = nanocode_tls::connect(tls, name, tcp)
                    .await
                    .map_err(|issue| Dial::Failed(error(format!("TLS with {host}: {issue}"))))?;
                nanocode_websocket::MaybeTlsStream::Rustls(stream)
            }
            None => nanocode_websocket::MaybeTlsStream::Plain(tcp),
        };
        lap(&mut stages.tls);
        let (socket, response) =
            nanocode_websocket::client_async_with_config(request, stream, Some(config(policy)))
                .await
                .map_err(rejection)?;
        let zstd = negotiate_wire(
            response
                .headers()
                .get(WIRE_HEADER)
                .and_then(|value| value.to_str().ok()),
        ) == Some(WIRE_ZSTD_STREAM);
        let held = offered
            .filter(|offered| {
                response.headers().get(crate::remote::CATALOG_HEADER) == Some(offered)
            })
            .and_then(|held| held.to_str().ok().map(str::to_owned));
        lap(&mut stages.upgrade);
        Ok((socket, held, zstd))
    })
    .await
    .map_err(|issue| Dial::Failed(error(issue)))??;
    let (socket, held, zstd) = socket;
    nanocode_trace::debug!(
        trust_ms = stages.trust.as_millis(),
        dns_ms = stages.dns.as_millis(),
        tcp_ms = stages.tcp.as_millis(),
        tls_ms = stages.tls.as_millis(),
        upgrade_ms = stages.upgrade.as_millis(),
        zstd,
        "dialed the brain"
    );
    Ok((socket, stages, held, zstd))
}

fn rejection(issue: nanocode_websocket::Error) -> Dial {
    match issue {
        nanocode_websocket::Error::Http(response)
            if matches!(response.status().as_u16(), 401 | 403 | 410 | 426) =>
        {
            Dial::Rejected(
                error(format!(
                    "brain rejected the runner credential with HTTP {}",
                    response.status()
                )),
                Some(response.status().as_u16()),
            )
        }
        issue => Dial::Failed(error(issue)),
    }
}

async fn accept(
    listener: &TcpListener,
    bearer: &str,
    policy: SocketPolicy,
) -> Result<(WebSocketStream<TcpStream>, bool), CodeModeHostError> {
    validate_policy(policy)?;
    if !listener.local_addr().map_err(error)?.ip().is_loopback() {
        return Err(error(
            "plaintext runner listeners require loopback; use a TLS proxy for remote access",
        ));
    }
    let (stream, _) = listener.accept().await.map_err(error)?;
    handshake(stream, bearer, policy).await
}

async fn handshake(
    stream: TcpStream,
    bearer: &str,
    policy: SocketPolicy,
) -> Result<(WebSocketStream<TcpStream>, bool), CodeModeHostError> {
    validate_policy(policy)?;
    if bearer.is_empty() {
        return Err(error(
            "runner authentication failed: runner bearer must not be empty",
        ));
    }
    stream.set_nodelay(true).map_err(error)?;
    let refused = AtomicBool::new(false);
    let zstd = AtomicBool::new(false);
    let authenticate = |request: &nanocode_websocket::server::Request,
                        mut response: nanocode_websocket::server::Response| {
        let header = request
            .headers()
            .get(nanocode_http::types::header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "));
        let protocol = request
            .headers()
            .get(nanocode_http::types::header::SEC_WEBSOCKET_PROTOCOL)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| {
                let mut values = value.split(',').map(str::trim);
                (values.next() == Some("bearer"))
                    .then(|| values.next())
                    .flatten()
            });
        if protocol.is_some() {
            response.headers_mut().insert(
                nanocode_http::types::header::SEC_WEBSOCKET_PROTOCOL,
                nanocode_http::types::HeaderValue::from_static("bearer"),
            );
        }
        if header.or(protocol) == Some(bearer) {
            if negotiate_wire(
                request
                    .headers()
                    .get(WIRE_HEADER)
                    .and_then(|value| value.to_str().ok()),
            ) == Some(WIRE_ZSTD_STREAM)
            {
                response.headers_mut().insert(
                    WIRE_HEADER,
                    nanocode_http::types::HeaderValue::from_static(WIRE_ZSTD_STREAM),
                );
                zstd.store(true, Ordering::Relaxed);
            }
            Ok(response)
        } else if header.is_none() && protocol.is_some() {
            refused.store(true, Ordering::Relaxed);
            Ok(response)
        } else {
            let mut rejection =
                nanocode_websocket::server::ErrorResponse::new(Some(REFUSED_CREDENTIAL.into()));
            *rejection.status_mut() = nanocode_http::types::StatusCode::UNAUTHORIZED;
            Err(rejection)
        }
    };
    let mut socket = nanocode_platform::timeout(
        policy.request_timeout,
        nanocode_websocket::accept_hdr_async_with_config(
            stream,
            authenticate,
            Some(config(policy)),
        ),
    )
    .await
    .map_err(|issue| error(format!("runner WebSocket upgrade: {issue}")))?
    .map_err(|issue| match &issue {
        nanocode_websocket::Error::Http(response)
            if response.status() == nanocode_http::types::StatusCode::UNAUTHORIZED =>
        {
            error(format!("runner authentication failed: {issue}"))
        }
        _ => error(format!("runner WebSocket upgrade: {issue}")),
    })?;
    if refused.load(Ordering::Relaxed) {
        let close = nanocode_websocket::CloseFrame {
            code: nanocode_websocket::CloseCode::Policy,
            reason: REFUSED_CREDENTIAL.into(),
        };
        let _ = nanocode_platform::timeout(policy.request_timeout, socket.close(Some(close))).await;
        return Err(error(format!(
            "runner authentication failed: {REFUSED_CREDENTIAL} (WebSocket close code {})",
            nanocode_websocket::CloseCode::Policy
        )));
    }
    Ok((socket, zstd.load(Ordering::Relaxed)))
}

const REFUSED_CREDENTIAL: &str = "invalid runner credential";

async fn read_frames<S: Stream<Item = Result<Message, nanocode_websocket::Error>> + Unpin>(
    socket: &mut S,
    liveness: &Liveness,
    mut decoder: Option<&mut WireDecoder>,
) -> Result<Option<Vec<String>>, CodeModeHostError> {
    while let Some(message) = socket.next().await {
        let message = message.map_err(error)?;
        liveness.touch();
        match message {
            Message::Binary(bytes) => {
                let Some(decoder) = decoder.as_deref_mut() else {
                    return Err(error(
                        "remote code mode received unexpected WebSocket frame type",
                    ));
                };
                liveness.heard.fire();
                let frames = decoder.decode(&bytes)?;
                if !frames.is_empty() {
                    return Ok(Some(frames));
                }
            }
            Message::Text(text) => {
                if decoder.is_some() {
                    return Err(error(
                        "remote code mode received unexpected WebSocket frame type",
                    ));
                }
                liveness.heard.fire();
                return Ok(Some(vec![text.into()]));
            }
            Message::Close(frame) => {
                if let Some(frame) = &frame {
                    liveness
                        .close_code
                        .store(u16::from(frame.code), Ordering::Relaxed);
                }
                return match frame.filter(|frame| !frame.reason.is_empty()) {
                    Some(frame) => Err(error(frame.reason.as_str())),
                    None => Ok(None),
                };
            }
            Message::Ping(_) => liveness.heard.fire(),
            Message::Pong(_) => {}
            _ => {
                return Err(error(
                    "remote code mode received unexpected WebSocket frame type",
                ));
            }
        }
    }
    Ok(None)
}

async fn write<S: Sink<Message, Error = nanocode_websocket::Error> + Unpin>(
    socket: &mut S,
    text: String,
    encoder: Option<&mut WireEncoder>,
    policy: SocketPolicy,
) -> Result<(), CodeModeHostError> {
    let chunk_limit = policy.max_frame_bytes.min(WIRE_CHUNK_BYTES_MAX);
    nanocode_platform::timeout(policy.request_timeout, async {
        match encoder {
            Some(encoder) => {
                for bytes in encoder.encode_one_chunks(&text, chunk_limit) {
                    socket.feed(Message::Binary(bytes)).await?;
                }
                socket.flush().await
            }
            None => socket.send(Message::text(text)).await,
        }
    })
    .await
    .map_err(|_| error("remote write deadline elapsed"))?
    .map_err(error)
}

async fn write_all<
    S: Sink<Message, Error = nanocode_websocket::Error> + Unpin,
    T: nanocode_code_mode::remote::wire::WireText,
>(
    socket: &mut S,
    frames: &mut Vec<T>,
    encoder: Option<&mut WireEncoder>,
    policy: SocketPolicy,
) -> Result<(), CodeModeHostError> {
    let chunk_limit = policy.max_frame_bytes.min(WIRE_CHUNK_BYTES_MAX);
    let result = nanocode_platform::timeout(policy.request_timeout, async {
        match encoder {
            Some(encoder) => {
                for bytes in encoder.encode_batch_chunks(frames, chunk_limit) {
                    socket.feed(Message::Binary(bytes)).await?;
                }
            }
            None => {
                for frame in frames.iter() {
                    socket
                        .feed(Message::text(frame.as_wire_str().to_owned()))
                        .await?;
                }
            }
        }
        socket.flush().await
    })
    .await
    .map_err(|_| error("remote write deadline elapsed"))?
    .map_err(error);
    frames.clear();
    result
}

struct Writer(nanocode_executor::JoinHandle<Result<(), CodeModeHostError>>);
impl Drop for Writer {
    fn drop(&mut self) {
        self.0.abort();
    }
}
fn writer<
    S: Sink<Message, Error = nanocode_websocket::Error> + Unpin + Send + 'static,
    T: nanocode_code_mode::remote::wire::WireText + Send + Sync + 'static,
>(
    mut sink: S,
    policy: SocketPolicy,
    liveness: Arc<Liveness>,
    reason: Arc<Atom<Option<&'static str>>>,
    mut encoder: Option<WireEncoder>,
) -> (mpsc::UnboundedSender<T>, Writer) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task = nanocode_platform::spawn_task(async move {
        let period = policy.request_timeout / 2;
        let mut heartbeat =
            nanocode_platform::interval_at(nanocode_platform::now() + period, period);
        heartbeat.set_missed_tick_behavior(nanocode_platform::MissedTickBehavior::Delay);
        let mut frames = Vec::with_capacity(16);
        loop {
            nanocode_sync::select! {
                _ = heartbeat.tick() => {
                    let started_us = liveness.elapsed_us();
                    nanocode_platform::timeout(policy.request_timeout, sink.send(Message::Ping(Default::default())))
                        .await
                        .map_err(|_| error("remote write deadline elapsed"))?
                        .map_err(error)?;
                    liveness.probe_sent(started_us);
                }
                frame = rx.recv() => match frame {
                    Some(frame) => {
                        frames.push(frame);
                        while let Ok(frame) = rx.try_recv() {
                            frames.push(frame);
                        }
                        write_all(&mut sink, &mut frames, encoder.as_mut(), policy).await?;
                    }
                    None => {
                        let reason = *reason.get();
                        let close = reason.map(|reason| nanocode_websocket::CloseFrame {
                            code: nanocode_websocket::CloseCode::Policy,
                            reason: reason.into(),
                        });
                        nanocode_platform::timeout(policy.request_timeout, sink.send(Message::Close(close)))
                            .await
                            .map_err(|_| error("remote write deadline elapsed"))?
                            .map_err(error)?;
                        return Ok(());
                    }
                },
            }
        }
    });
    (tx, Writer(task))
}

impl SocketTransport {
    pub async fn connect(
        target: crate::attachment::AttachmentTarget,
        policy: SocketPolicy,
    ) -> Result<Self, CodeModeHostError> {
        let (socket, zstd) = connect(target, policy).await?;
        Self::start(
            socket,
            None,
            zstd.then(|| WireDecoder::new(policy.max_frame_bytes)),
            policy,
            Some(policy.request_timeout),
        )
        .await
    }
    pub async fn accept(
        listener: &TcpListener,
        bearer: &str,
        policy: SocketPolicy,
    ) -> Result<Self, CodeModeHostError> {
        let (socket, zstd) = accept(listener, bearer, policy).await?;
        Self::start(
            socket,
            None,
            zstd.then(|| WireDecoder::new(policy.max_frame_bytes)),
            policy,
            Some(policy.request_timeout),
        )
        .await
    }
    pub(crate) async fn established<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        socket: WebSocketStream<S>,
        catalog: String,
        decoder: Option<WireDecoder>,
        policy: SocketPolicy,
        operation_timeout: Option<Duration>,
    ) -> Result<Self, CodeModeHostError> {
        validate_policy(policy)?;
        Self::start(socket, Some(catalog), decoder, policy, operation_timeout).await
    }
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.definitions.clone()
    }
    pub(crate) fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }
    pub(crate) fn closed(&self) -> watch::Receiver<Option<String>> {
        self.closed.subscribe()
    }
    pub(crate) fn runtime_id(&self) -> Option<&str> {
        self.runtime_id.as_deref()
    }
    pub(crate) fn shutdown_handle(&self) -> SocketShutdown {
        self.shutdown.clone()
    }
    pub fn into_host(self) -> RemoteCodeModeHost {
        let catalog = RemoteCatalog {
            definitions: self.definitions(),
            name: self.name.clone(),
            workspace: self.workspace.clone(),
            runtime_id: self.runtime_id.clone(),
            max_frame_bytes: None,
            resumable: false,
            tool_selection: false,
            cancels_calls: false,
            caches_local_tools: false,
            job_notices: false,
            environment: self.environment.clone(),
            capabilities: self.capabilities.clone(),
            tools_only: self.tools_only,
            version: self.version.clone(),
            host: self.host.clone(),
        };
        RemoteCodeModeHost::new(self, catalog.definitions.clone()).described(&catalog)
    }

    async fn start<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
        mut socket: WebSocketStream<S>,
        catalog: Option<String>,
        mut decoder: Option<WireDecoder>,
        policy: SocketPolicy,
        operation_timeout: Option<Duration>,
    ) -> Result<Self, CodeModeHostError> {
        let liveness = Liveness::new();
        let mut buffered = Vec::new();
        let RemoteCatalog {
            definitions,
            name,
            workspace,
            runtime_id,
            max_frame_bytes,
            resumable: _,
            tool_selection,
            cancels_calls: _,
            caches_local_tools,
            job_notices: _,
            environment,
            capabilities,
            tools_only,
            version,
            host,
        } = match catalog {
            Some(text) => RemoteCatalog::decode(&text, policy.max_frame_bytes)?,
            None => {
                let mut frames = nanocode_platform::timeout(
                    policy.request_timeout,
                    read_frames(&mut socket, &liveness, decoder.as_mut()),
                )
                .await
                .map_err(error)??
                .ok_or_else(|| error(NO_CATALOG))?;
                let first = frames.remove(0);
                buffered = frames;
                RemoteCatalog::decode(&first, policy.max_frame_bytes)?
            }
        };
        crate::host::validate_public_tool_catalog_names(
            definitions.iter().map(ToolDefinition::name),
        )
        .map_err(|issue| {
            error(format!(
                "runner published an invalid code mode catalog: {issue}"
            ))
        })?;
        let (sink, mut socket) = socket.split();
        let shutdown = SocketShutdown {
            token: Arc::new(Signal::new()),
            reason: Arc::default(),
        };
        let encoder = decoder.is_some().then(WireEncoder::new);
        let (wire, mut writer) = writer(
            sink,
            policy,
            Arc::clone(&liveness),
            Arc::clone(&shutdown.reason),
            encoder,
        );
        let (rx_tx, rx_rx) = mpsc::unbounded_channel::<Result<String, CodeModeHostError>>();
        for text in buffered {
            let _ = rx_tx.send(Ok(text));
        }
        let stopped_reader = Arc::clone(&shutdown.token);
        let liveness_reader = Arc::clone(&liveness);
        let window = policy.request_timeout / 2;
        let (close_tx, close_rx) = nanocode_sync::oneshot::channel::<()>();
        let reader_task = nanocode_platform::spawn_task(async move {
            let watchdog = liveness_reader.watch(window);
            let mut watchdog = std::pin::pin!(watchdog);
            let mut close_rx = close_rx;
            loop {
                let received = nanocode_sync::select! {
                    () = stopped_reader.wait() => Received::Stopped,
                    _ = &mut close_rx => {
                        let _ = (&mut writer.0).await;
                        return;
                    }
                    result = &mut writer.0 => Received::Written(result),
                    frames = read_frames(&mut socket, &liveness_reader, decoder.as_mut()) => Received::Frames(frames),
                    () = watchdog.as_mut() => Received::Unresponsive,
                };
                match received {
                    Received::Stopped => {
                        let _ = rx_tx.send(Err(error(LOCAL_CLOSED)));
                        return;
                    }
                    Received::Written(result) => {
                        let issue = match result {
                            Ok(Ok(())) => error(LOCAL_CLOSED),
                            Ok(Err(issue)) => issue,
                            Err(issue) => error(issue),
                        };
                        let _ = rx_tx.send(Err(issue));
                        return;
                    }
                    Received::Frames(Ok(Some(frames))) => {
                        for frame in frames {
                            if rx_tx.send(Ok(frame)).is_err() {
                                return;
                            }
                        }
                    }
                    Received::Frames(Ok(None)) => {
                        let _ = rx_tx.send(Err(error(PEER_CLOSED)));
                        return;
                    }
                    Received::Frames(Err(issue)) => {
                        let _ =
                            rx_tx.send(Err(error(format!("runner connection failed: {issue}"))));
                        return;
                    }
                    Received::Unresponsive => {
                        let _ = rx_tx.send(Err(error(format!(
                            "runner connection failed: {UNRESPONSIVE}"
                        ))));
                        return;
                    }
                }
            }
        });
        let (client, driver) = RemoteClient::new(
            SocketLink {
                rx: Slot::new(Some(rx_rx)),
                pending_error: Slot::new(None),
                close_tx: Slot::new(Some(close_tx)),
                reader_task: Slot::new(Some(reader_task)),
                wire: Atom::new(Some(wire)),
                tool_selection,
                caches_local_tools,
                max_frame_bytes: max_frame_bytes.map_or(policy.max_frame_bytes, |peer| {
                    peer.min(policy.max_frame_bytes)
                }),
            },
            operation_timeout,
        );
        let closed = Arc::new(watch::channel(None).0);
        let published = Arc::clone(&closed);
        nanocode_platform::spawn_task(async move {
            let message = driver.await;
            published.send_replace(Some(message));
        });
        Ok(Self {
            client,
            closed,
            definitions,
            name,
            workspace,
            runtime_id,
            environment,
            capabilities,
            tools_only,
            version,
            host,
            _shutdown: FireOnDrop(Arc::clone(&shutdown.token)),
            shutdown,
        })
    }
}

struct SocketRxGuard<'a> {
    slot: &'a Slot<mpsc::UnboundedReceiver<Result<String, CodeModeHostError>>>,
    rx: Option<mpsc::UnboundedReceiver<Result<String, CodeModeHostError>>>,
}

impl Drop for SocketRxGuard<'_> {
    fn drop(&mut self) {
        if let Some(rx) = self.rx.take() {
            self.slot.put(rx);
        }
    }
}

struct SocketLink {
    rx: Slot<mpsc::UnboundedReceiver<Result<String, CodeModeHostError>>>,
    pending_error: Slot<CodeModeHostError>,
    close_tx: Slot<nanocode_sync::oneshot::Sender<()>>,
    reader_task: Slot<nanocode_executor::JoinHandle<()>>,
    wire: Atom<Option<mpsc::UnboundedSender<String>>>,
    max_frame_bytes: usize,
    tool_selection: bool,
    caches_local_tools: bool,
}

impl Drop for SocketLink {
    fn drop(&mut self) {
        if let Some(task) = self.reader_task.take() {
            task.abort();
        }
    }
}

enum Received {
    Stopped,
    Written(Result<Result<(), CodeModeHostError>, nanocode_executor::JoinError>),
    Frames(Result<Option<Vec<String>>, CodeModeHostError>),
    Unresponsive,
}

impl SocketLink {
    async fn receive_texts(&self) -> Result<Vec<String>, CodeModeHostError> {
        if let Some(issue) = self.pending_error.take() {
            return Err(issue);
        }
        let rx = self.rx.take().ok_or_else(|| error(LOCAL_CLOSED))?;
        let mut guard = SocketRxGuard {
            slot: &self.rx,
            rx: Some(rx),
        };
        let rx = guard.rx.as_mut().expect("receiver is held");
        let first = match rx.recv().await {
            Some(Ok(text)) => text,
            Some(Err(issue)) => return Err(issue),
            None => return Err(error(PEER_CLOSED)),
        };
        let mut frames = vec![first];
        while let Ok(item) = rx.try_recv() {
            match item {
                Ok(text) => frames.push(text),
                Err(issue) => {
                    self.pending_error.put(issue);
                    break;
                }
            }
        }
        Ok(frames)
    }
}

impl RemoteLink for SocketLink {
    fn supports_tool_selection(&self) -> bool {
        self.tool_selection
    }
    fn caches_local_tools(&self) -> bool {
        self.caches_local_tools
    }
    fn send(
        &self,
        frames: Vec<Frame>,
        delivery: RemoteDelivery,
    ) -> HostFuture<'_, Result<(), CodeModeHostError>> {
        self.send_encoded(
            frames.into_iter().map(|frame| (frame, None)).collect(),
            delivery,
        )
    }

    fn send_encoded(
        &self,
        frames: Vec<(Frame, Option<String>)>,
        _delivery: RemoteDelivery,
    ) -> HostFuture<'_, Result<(), CodeModeHostError>> {
        let sent = frames
            .into_iter()
            .map(|(frame, text)| text.map_or_else(|| frame.encode(self.max_frame_bytes), Ok))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|issue| CodeModeHostError::unsent(issue.message()))
            .and_then(|texts| match &*self.wire.get() {
                Some(wire) => texts.into_iter().enumerate().try_for_each(|(index, text)| {
                    wire.send(text).map_err(|issue| {
                        if index == 0 {
                            CodeModeHostError::unsent(issue.to_string())
                        } else {
                            error(issue)
                        }
                    })
                }),
                None => Err(CodeModeHostError::unsent(LOCAL_CLOSED)),
            });
        Box::pin(std::future::ready(sent))
    }

    fn max_frame_bytes(&self) -> Option<usize> {
        Some(self.max_frame_bytes)
    }

    fn receive(&self) -> HostFuture<'_, Result<Vec<Frame>, CodeModeHostError>> {
        Box::pin(async move {
            let texts = self.receive_texts().await?;
            let mut frames = Vec::with_capacity(texts.len());
            for text in texts {
                frames.push(Frame::decode(&text, self.max_frame_bytes)?);
            }
            Ok(frames)
        })
    }

    fn receive_raw(&self) -> Option<HostFuture<'_, Result<Vec<String>, CodeModeHostError>>> {
        Some(Box::pin(self.receive_texts()))
    }

    fn close<'a>(&'a self, _reason: &'a str) -> HostFuture<'a, ()> {
        Box::pin(async move {
            self.wire.set(None);
            if let Some(tx) = self.close_tx.take() {
                let _ = tx.send(());
            }
            if let Some(task) = self.reader_task.take() {
                let _ = task.await;
            }
        })
    }
}

impl RemoteTransport for SocketTransport {
    fn supports_tool_selection(&self) -> bool {
        self.client.supports_tool_selection()
    }
    fn request<'a>(
        &'a self,
        operation: RemoteOperation,
        tools: Vec<Arc<dyn Tool>>,
        observer: Option<&'a mut dyn CodeModeObserver>,
    ) -> HostFuture<'a, Result<Option<CodeModeExecution>, CodeModeHostError>> {
        self.client.request(operation, tools, observer)
    }
    fn call(&self, operation: RemoteOperation) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        self.client.call(operation)
    }
    fn call_output(
        &self,
        operation: RemoteOperation,
        barrier: Option<Arc<dyn RemoteBarrier>>,
    ) -> HostFuture<'_, Result<ToolOutput, CodeModeHostError>> {
        self.client.call_output(operation, barrier)
    }
    fn route_hands(&self, hands: Arc<dyn HandCalls>) {
        self.client.route_hands(hands);
    }
    fn notify(&self, operation: RemoteOperation) -> Result<(), CodeModeHostError> {
        self.client.notify(operation)
    }
    fn detach_turn(
        &self,
        session_id: &str,
        factory: &mut (dyn FnMut(&str) -> Box<dyn CodeModeObserver> + Send),
    ) -> Result<(), CodeModeHostError> {
        self.client.detach_turn(session_id, factory)
    }
}

struct NativeHost {
    workspace: PathBuf,
    tools: crate::Tools,
}

impl HandHost for NativeHost {
    fn definitions(&self) -> HostFuture<'_, Vec<ToolDefinition>> {
        Box::pin(async move {
            let runtime =
                ToolRuntime::new_with_tools(self.workspace.clone(), Vec::new(), &self.tools);
            let definitions = runtime.registered_code_mode_definitions();
            runtime.control().cancel().await;
            definitions
        })
    }

    fn workspace(&self) -> Option<String> {
        Some(self.workspace.display().to_string())
    }

    fn environment(&self) -> Option<HandEnvironment> {
        Some(HandEnvironment {
            git_repository: Some(
                self.workspace
                    .ancestors()
                    .any(|directory| directory.join(".git").exists()),
            ),
            ..local_environment()
        })
    }

    fn selects_tools(&self) -> bool {
        !self.tools.has_dynamic_providers()
    }

    fn open(
        &self,
        session_id: &str,
        excluded: Vec<String>,
        brain: HandBrain,
    ) -> Result<Arc<dyn HandSession>, CodeModeHostError> {
        let hands = brain.hand_calls();
        let tools = self
            .tools
            .clone()
            .excluding_code_tools(excluded)
            .into_builder()
            .provider(BrainProvider(brain))
            .hand_calls(hands)
            .build()
            .map_err(error)?;
        Ok(Arc::new(NativeSession {
            runtime: Arc::new(ToolRuntime::new_with_tools(
                self.workspace.clone(),
                Vec::new(),
                &tools,
            )),
            session_id: Arc::from(session_id),
        }))
    }

    fn end_turn<'a>(
        &'a self,
        session_id: &'a str,
        turn_id: &'a str,
        hook_event_name: &'a str,
    ) -> HostFuture<'a, ()> {
        let tools: Vec<Arc<dyn crate::Tool>> = self.tools.registered_tools().cloned().collect();
        Box::pin(async move {
            for tool in tools {
                if let Err(issue) = tool.end_turn(session_id, turn_id, hook_event_name).await {
                    nanocode_trace::warn!(%issue, tool = tool.definition().name(), "hand tool turn cleanup failed; not retried");
                }
            }
        })
    }

    fn spawn(&self, task: HostFuture<'static, ()>) {
        nanocode_platform::spawn_task(task);
    }

    fn peer(&self, operation: PeerOperation) -> HostFuture<'_, Result<Value, CodeModeHostError>> {
        let workspace = self.workspace.clone();
        Box::pin(async move { super::peer::execute_peer(&workspace, operation).await })
    }
}

fn with_notices(mut output: ToolOutput, notices: Vec<String>) -> ToolOutput {
    if notices.is_empty() {
        return output;
    }
    let mut content = match std::mem::replace(
        &mut output.output,
        crate::contract::ToolOutputBody::Content(Vec::new()),
    ) {
        crate::contract::ToolOutputBody::Text(text) => {
            vec![crate::contract::ToolOutputContent::InputText { text }]
        }
        crate::contract::ToolOutputBody::Content(content) => content,
    };
    content.extend(
        notices
            .into_iter()
            .map(|text| crate::contract::ToolOutputContent::InputText { text }),
    );
    output.output = crate::contract::ToolOutputBody::Content(content);
    output
}

struct NativeSession {
    runtime: Arc<ToolRuntime>,
    session_id: Arc<str>,
}

impl HandSession for NativeSession {
    fn execute<'a>(
        &'a self,
        source: &'a str,
        context: OwnedToolContext,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(
            self.runtime
                .execute_code_owned_with_updates(source, context, observer),
        )
    }

    fn wait<'a>(
        &'a self,
        input: &'a str,
        context: OwnedToolContext,
        observer: &'a mut dyn CodeModeObserver,
    ) -> HostFuture<'a, Result<CodeModeExecution, CodeModeHostError>> {
        Box::pin(async move {
            self.runtime
                .wait_for_code_with_updates(input, context.as_context(), observer)
                .await
        })
    }

    fn call<'a>(
        &'a self,
        name: &'a str,
        input: Value,
        context: OwnedToolContext,
    ) -> HostFuture<'a, ToolOutput> {
        Box::pin(async move {
            let context = context.as_context();
            let output = self.runtime.execute_nested_tool(name, input, context).await;
            if context.call_id().contains("/code-") {
                return output;
            }
            with_notices(output, self.runtime.session_notices(context.session_id()))
        })
    }

    fn cancel<'a>(&'a self, observer: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()> {
        Box::pin(async move { self.runtime.control().cancel_with_updates(observer).await })
    }

    fn cancel_turn<'a>(&'a self, observer: &'a mut dyn CodeModeObserver) -> HostFuture<'a, ()> {
        Box::pin(async move {
            self.runtime
                .control()
                .cancel_turn_with_updates(observer)
                .await
        })
    }

    fn detach_turn<'a>(&'a self, observers: DetachedObservers<'a>) -> HostFuture<'a, ()> {
        Box::pin(async move {
            self.runtime
                .control()
                .detach_turn_with_updates(observers)
                .await
        })
    }

    fn begin_turn(&self) {
        self.runtime.control().begin_turn();
    }

    fn preempt(&self) -> HostFuture<'_, ()> {
        Box::pin(async move { self.runtime.control().preempt_turn().await })
    }

    fn settle_preempt(&self) {
        self.runtime.control().settle_preempt();
    }

    fn running_tasks(&self) -> Vec<RunningTask> {
        self.runtime.running_tasks()
    }

    fn notices<'a>(
        &'a self,
        session_id: &'a str,
        wait: Duration,
    ) -> HostFuture<'a, crate::embedded::JobNotices> {
        Box::pin(async move {
            let notices = self.runtime.session_notices(session_id);
            if notices.is_empty() && self.runtime.session_busy(session_id) {
                nanocode_sync::select! {
                    () = self.runtime.session_notice(session_id) => {}
                    () = nanocode_platform::sleep(wait) => {}
                }
                return crate::embedded::JobNotices {
                    notices: self.runtime.session_notices(session_id),
                    busy: self.runtime.session_busy(session_id),
                };
            }
            crate::embedded::JobNotices {
                busy: self.runtime.session_busy(session_id),
                notices,
            }
        })
    }

    fn close(&self) -> HostFuture<'_, ()> {
        Box::pin(async move {
            self.runtime.control().cancel().await;
            self.runtime.close_session(&self.session_id).await;
        })
    }
}

struct BrainProvider(HandBrain);

impl crate::runtime::DynamicToolProvider for BrainProvider {
    fn start(&self) {}
    fn direct_tools(&self) -> Vec<Arc<dyn Tool>> {
        Vec::new()
    }
    fn available_definitions(&self) -> Vec<ToolDefinition> {
        self.0.definitions()
    }
    fn execute<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        name: &'life1 str,
        input: Value,
        context: ToolContext<'life2>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Option<ToolOutput>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            let output: Option<ToolOutput> = { self.0.execute(name, input, context).await };
            output
        })
    }
}

pub(super) fn hand_core(
    workspace: PathBuf,
    tools: crate::Tools,
    options: ExecutorOptions,
    activity: HandActivity,
) -> HandCore {
    let (core, driver) =
        HandCore::new(Arc::new(NativeHost { workspace, tools }), options, activity);
    nanocode_platform::spawn_task(driver);
    core
}

pub(super) fn serving(tools: &crate::Tools) -> HandActivity {
    HandActivity::new(tools.registered_tools().map(Arc::downgrade).collect())
}

const fn policy_options(policy: SocketPolicy) -> ExecutorOptions {
    ExecutorOptions {
        name: None,
        runtime_id: None,
        callback_timeout: Some(policy.request_timeout),
        callback_hold: None,
        device: None,
        tools_only: false,
        environment: None,
        moves: false,
        version: None,
        host_info: None,
    }
}
pub async fn serve_connect(
    target: crate::attachment::AttachmentTarget,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
) -> Result<(), CodeModeHostError> {
    serve_connect_with(target, workspace, tools, policy, policy_options(policy)).await
}
pub async fn serve_accept(
    listener: &TcpListener,
    bearer: &str,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
) -> Result<(), CodeModeHostError> {
    let (socket, zstd) = accept(listener, bearer, policy).await?;
    serve_once(
        socket,
        workspace,
        tools,
        policy,
        policy_options(policy),
        HandActivity::default(),
        None,
        zstd,
        || {},
    )
    .await
}
pub async fn serve_connect_with(
    target: crate::attachment::AttachmentTarget,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
    options: ExecutorOptions,
) -> Result<(), CodeModeHostError> {
    let (socket, zstd) = connect(target, policy).await?;
    serve_once(
        socket,
        workspace,
        tools,
        policy,
        options,
        HandActivity::default(),
        None,
        zstd,
        || {},
    )
    .await
}
pub async fn serve_stream(
    stream: TcpStream,
    bearer: &str,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
    options: ExecutorOptions,
) -> Result<(), CodeModeHostError> {
    serve_tracked_stream(
        stream,
        bearer,
        workspace,
        tools,
        policy,
        options,
        HandActivity::default(),
        None,
        || {},
    )
    .await
}
#[expect(
    clippy::too_many_arguments,
    reason = "the listener's per-connection state"
)]
pub(super) async fn serve_tracked_stream(
    stream: TcpStream,
    bearer: &str,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
    options: ExecutorOptions,
    activity: HandActivity,
    meter: Option<Arc<Meter>>,
    heard: impl FnOnce() + Send,
) -> Result<(), CodeModeHostError> {
    let (socket, zstd) = handshake(stream, bearer, policy).await?;
    serve_once(
        socket, workspace, tools, policy, options, activity, meter, zstd, heard,
    )
    .await
}

#[expect(clippy::too_many_arguments, reason = "one connection's state")]
async fn serve_once<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    socket: WebSocketStream<S>,
    workspace: &Path,
    tools: crate::Tools,
    policy: SocketPolicy,
    options: ExecutorOptions,
    activity: HandActivity,
    meter: Option<Arc<Meter>>,
    zstd: bool,
    heard: impl FnOnce() + Send,
) -> Result<(), CodeModeHostError> {
    let core = hand_core(workspace.to_owned(), tools, options, activity);
    let served = serve(
        socket,
        &core,
        policy,
        meter,
        Role::Current,
        None,
        zstd,
        heard,
        || {},
    )
    .await;
    core.reset().await;
    served.result
}

pub(super) struct Served {
    pub(super) result: Result<(), CodeModeHostError>,
    pub(super) close_code: Option<u16>,
    pub(super) heard: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Current,
    Standby,
}

const LEAVE_CLOSE: Duration = Duration::from_secs(2);

#[expect(clippy::too_many_arguments, reason = "one connection's state")]
pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    socket: WebSocketStream<S>,
    core: &HandCore,
    policy: SocketPolicy,
    meter: Option<Arc<Meter>>,
    role: Role,
    held: Option<String>,
    zstd: bool,
    heard: impl FnOnce() + Send,
    moved: impl FnOnce() + Send,
) -> Served {
    let liveness = Liveness::new();
    let result = serve_link(
        socket, core, policy, meter, &liveness, role, held, zstd, heard, moved,
    )
    .await;
    Served {
        result,
        close_code: liveness.close_code(),
        heard: liveness.heard.is_fired(),
    }
}

#[expect(clippy::too_many_arguments, reason = "one connection's state")]
async fn serve_link<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut socket: WebSocketStream<S>,
    core: &HandCore,
    policy: SocketPolicy,
    meter: Option<Arc<Meter>>,
    liveness: &Arc<Liveness>,
    role: Role,
    held: Option<String>,
    zstd: bool,
    heard: impl FnOnce() + Send,
    moved: impl FnOnce() + Send,
) -> Result<(), CodeModeHostError> {
    let mut heard = Some(heard);
    let mut moved = Some(moved);
    let mut moving = false;
    let mut encoder = zstd.then(WireEncoder::new);
    let mut decoder = zstd.then(|| WireDecoder::new(policy.max_frame_bytes));
    let catalog = core.held_catalog(policy.max_frame_bytes, held).await?;
    let catalog = match &meter {
        Some(meter) => meter.catalog(catalog),
        None => catalog,
    };
    write(&mut socket, catalog, encoder.as_mut(), policy).await?;
    let (sink, mut socket) = socket.split();
    let watchdog = liveness.watch(policy.request_timeout / 2);
    let mut watchdog = std::pin::pin!(watchdog);
    let (wire, mut writer) =
        writer::<_, Arc<String>>(sink, policy, Arc::clone(liveness), Arc::default(), encoder);
    let answers = wire.clone();
    let mut connection = match &meter {
        Some(meter) => {
            let (metered, mut frames) = mpsc::unbounded_channel::<String>();
            let meter = Arc::clone(meter);
            nanocode_platform::spawn_task(async move {
                while let Some(frame) = frames.recv().await {
                    if wire.send(Arc::new(meter.stamp(frame))).is_err() {
                        return;
                    }
                }
            });
            match role {
                Role::Current => core.connect(metered, policy.max_frame_bytes),
                Role::Standby => core.standby(metered, policy.max_frame_bytes),
            }
        }
        None => match role {
            Role::Current => core.connect_shared(wire, policy.max_frame_bytes),
            Role::Standby => core.standby_shared(wire, policy.max_frame_bytes),
        },
    };
    let mut open = true;
    let result = async {
        loop {
            nanocode_sync::select! {
                result = &mut writer.0 => return result.map_err(error)?.map(|()| false),
                () = liveness.heard.wait(), if heard.is_some() => {
                    if role == Role::Standby {
                        core.promote(connection.id);
                    }
                    if let Some(heard) = heard.take() {
                        heard();
                    }
                },
                hint = &mut connection.moved, if moved.is_some() => {
                    if let (Ok(()), Some(moved)) = (hint, moved.take()) {
                        moving = true;
                        moved();
                    }
                },
                failed = &mut connection.failed, if open => match failed {
                    Ok(issue) => return Err(issue),
                    Err(_) if moving => return Ok(true),
                    Err(_) => open = false,
                },
                texts = read_live_batch(&mut socket, liveness, decoder.as_mut(), watchdog.as_mut()) => {
                    let Some(texts) = texts? else { return Ok(false); };
                    for text in texts {
                        if let Some(meter) = &meter
                            && let Screened::Answer(answer) = meter.screen(&text)
                        {
                            let _ = answers.send(Arc::new(answer));
                            continue;
                        }
                        core.receive(connection.id, serde_json::from_str(&text).map_err(error)?);
                    }
                },
            }
        }
    }
    .await;
    core.closed(connection.id).await;
    let left = result?;
    if left {
        drop(answers);
        let _ = nanocode_platform::timeout(LEAVE_CLOSE, &mut writer.0).await;
    }
    Ok(())
}
