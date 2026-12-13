// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors.

//! WebTransport sessions for the game protocol, a rustora addition that OpenRA does not have
//! (`docs/webtransport-protocol.md`). A session carries the OpenRA byte stream on one bidirectional stream, which
//! server and client use like a TCP socket through an in-memory pipe, and the compact batches of
//! [`crate::compact`] as datagrams. The sessions run on a tokio runtime with threads of its own.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use wtransport::endpoint::endpoint_side::Server;
use wtransport::quinn;
use wtransport::tls::Sha256Digest;
use wtransport::{ClientConfig, Connection, Endpoint, Identity, RecvStream, SendStream, ServerConfig};

use crate::stream::{ByteStream, PipeEnd, pipe};

/// Self-signed certificates are valid for 13 days, within the 14 days that browsers accept for a certificate given
/// by its hash, and get replaced after 12 days. Sessions that started before keep running.
const CERTIFICATE_DAYS: u32 = 13;
const CERTIFICATE_RENEWAL: Duration = Duration::from_secs(12 * 24 * 3600);
/// How often a server checks whether the certificate files changed, which a certificate authority's client renews.
const CERTIFICATE_FILE_CHECK: Duration = Duration::from_secs(600);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const KEEP_ALIVE: Duration = Duration::from_secs(5);
/// How long a new session may take to open its stream.
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a closed stream waits for the peer to close the session, so the last data still arrives.
const LINGER: Duration = Duration::from_secs(3);
const READ_BUFFER: usize = 16384;
/// The most bytes of datagrams that QUIC queues for sending, instead of 1 MiB. Beyond that it drops the oldest ones.
/// Each batch of the game protocol repeats what older batches carried, so old queued datagrams would only delay the
/// newest one. The queue holds one batch of 4 datagrams of the largest size.
const DATAGRAM_SEND_BUFFER: usize = 8192;
/// The path of the sessions for asset downloads. Sessions on any other path carry the game protocol.
pub const ASSET_PATH: &str = "/assets";
/// The path prefix of relay sessions: `/relay/<host>:<port>` asks the server to connect the session's stream to the
/// game server at `<host>:<port>` over TCP.
pub const RELAY_PATH: &str = "/relay/";
/// The longest request on a stream of an asset session.
const MAX_ASSET_REQUEST: usize = 1024;
/// How many written chunks of an asset response wait at most for the stream, which blocks further writes.
const ASSET_QUEUE: usize = 2;
/// How long an asset session without a running download and a response write may wait at most.
const ASSET_IDLE: Duration = Duration::from_secs(30);
/// How long a finished asset response may take at most until the client has acknowledged all of it. QUIC buffers
/// the response, so the last write returns long before a slow client has it.
const ASSET_DELIVERY: Duration = Duration::from_secs(15 * 60);

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("WebTransport")
            .enable_all()
            .build()
            .expect("the WebTransport runtime starts")
    })
}

/// A SHA-256 certificate hash as 64 lowercase hex digits, the form of the handshake field.
pub fn hash_to_hex(hash: &Sha256Digest) -> String {
    let bytes: &[u8; 32] = hash.as_ref();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hash_from_hex(hex: &str) -> Option<Sha256Digest> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut bytes = [0u8; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(Sha256Digest::new(bytes))
}

/// Sends the datagrams of a session.
#[derive(Clone)]
pub struct DatagramLink {
    connection: Connection,
}

impl DatagramLink {
    /// Sends `data`; false if the session is closed or `data` is larger than [`DatagramLink::max_size`].
    pub fn send(&self, data: Vec<u8>) -> bool {
        self.connection.send_datagram(data).is_ok()
    }

    /// The largest datagram the session can send now, 0 if it cannot send datagrams.
    pub fn max_size(&self) -> usize {
        self.connection.max_datagram_size().unwrap_or(0)
    }

    /// The estimated round trip time of the session.
    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }
}

/// An established session: the OpenRA byte stream, the sender of datagrams and the address of the peer.
pub struct Session {
    pub stream: PipeEnd,
    pub datagrams: DatagramLink,
    pub remote: SocketAddr,
}

/// Connects the streams of `connection` to a pipe and hands received datagrams to `on_datagram`. Returns the end of
/// the pipe for the protocol. Closing the pipe closes the session, and the end of the session closes the pipe.
fn bridge(
    connection: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    on_datagram: impl Fn(Vec<u8>) + Send + 'static,
) -> std::io::Result<PipeEnd> {
    let (local, remote) = pipe();
    let mut to_pipe = remote.try_clone_stream()?;
    let mut from_pipe = remote;
    let closer = connection.clone();
    runtime().spawn(async move {
        let mut buf = vec![0u8; READ_BUFFER];
        while let Ok(Some(n)) = recv.read(&mut buf).await {
            if to_pipe.write_all(&buf[..n]).is_err() {
                break;
            }
        }
        to_pipe.shutdown_stream();
    });
    let (outgoing, mut queue) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::Builder::new().name("WebTransport send".into()).spawn(move || {
        let mut buf = vec![0u8; READ_BUFFER];
        while let Ok(n @ 1..) = from_pipe.read(&mut buf) {
            if outgoing.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    })?;
    runtime().spawn(async move {
        while let Some(data) = queue.recv().await {
            if send.write_all(&data).await.is_err() {
                break;
            }
        }
        let _ = send.finish().await;
        let _ = tokio::time::timeout(LINGER, closer.closed()).await;
        closer.close(0u32.into(), b"");
    });
    runtime().spawn(async move {
        while let Ok(datagram) = connection.receive_datagram().await {
            on_datagram(datagram.payload().to_vec());
        }
    });
    Ok(local)
}

/// The certificate of a server.
#[derive(Clone, Debug)]
pub enum Certificate {
    /// A self-signed certificate, replaced before it expires. Clients pin it by its hash.
    SelfSigned,
    /// PEM files of a certificate chain that a certificate authority signed, and of its private key.
    Files { certificate: PathBuf, key: PathBuf },
}

/// Receives the sessions of a [`ServerEndpoint`]. Each session gets a number, which its datagrams carry.
pub trait SessionHandler: Send + Sync + 'static {
    fn session(&self, id: u64, session: Session);
    fn datagram(&self, id: u64, data: Vec<u8>);

    /// Whether sessions on [`ASSET_PATH`] get accepted. Without, they get the HTTP status 404.
    fn serves_assets(&self) -> bool {
        false
    }

    /// A stream of an asset session: the request text from `remote` and the writer of the response. It runs on the
    /// runtime, so it hands blocking work to a thread of its own.
    fn asset_request(&self, _remote: SocketAddr, _request: String, _response: AssetResponse) {}

    /// Opens the upstream connection of a relay session from `remote` to `target`, the text after [`RELAY_PATH`].
    /// It runs on a blocking thread of the runtime, so it may wait for the network.
    fn open_relay(&self, _remote: SocketAddr, _target: &str) -> Result<Box<dyn ByteStream>, RelayRefusal> {
        Err(RelayRefusal::Denied)
    }

    /// Serves an accepted relay session. By default it connects the stream and the upstream connection both ways and
    /// drops the datagrams.
    fn relay(&self, session: RelaySession) {
        if let Err(e) = splice(Box::new(session.stream), session.upstream) {
            log::warn!(target: "server", "Relay session from {} failed: {e}", session.remote);
        }
    }
}

/// An accepted relay session: the stream and datagrams of the client and the upstream connection of
/// [`SessionHandler::open_relay`].
pub struct RelaySession {
    pub stream: PipeEnd,
    pub datagrams: DatagramLink,
    /// The datagrams from the client.
    pub received: std::sync::mpsc::Receiver<Vec<u8>>,
    pub upstream: Box<dyn ByteStream>,
    pub remote: SocketAddr,
}

/// Why a server does not relay a session; it answers the session request with the HTTP status in brackets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayRefusal {
    /// The target is not allowed, or the server relays nothing (403).
    Denied,
    /// The client or the server has too many relays (429).
    Busy,
    /// The target did not accept the connection (404).
    Unreachable,
}

/// The response side of an asset request stream. A write blocks while the stream is behind, so the response never
/// queues more than a few chunks. Dropping it finishes the stream. Writing must not happen on the runtime.
pub struct AssetResponse {
    chunks: tokio::sync::mpsc::Sender<Vec<u8>>,
}

impl Write for AssetResponse {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.chunks
            .blocking_send(buf.to_vec())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reads the request of an asset stream up to its end: UTF-8 text of at most [`MAX_ASSET_REQUEST`] bytes.
async fn read_asset_request(recv: &mut RecvStream) -> Option<String> {
    let mut request = Vec::new();
    let mut buf = [0u8; 256];
    while let Some(n) = recv.read(&mut buf).await.ok()? {
        request.extend_from_slice(&buf[..n]);
        if request.len() > MAX_ASSET_REQUEST {
            return None;
        }
    }
    String::from_utf8(request).ok()
}

/// Serves one stream of an asset session: reads the request, hands it to `handler` and sends what the handler writes.
/// A write that waits longer than [`ASSET_IDLE`] resets the stream. It returns when the client has acknowledged the
/// whole response, so that the session stays open until then.
async fn serve_asset_stream(mut send: SendStream, mut recv: RecvStream, remote: SocketAddr, handler: Arc<dyn SessionHandler>) {
    let Ok(Some(request)) = tokio::time::timeout(STREAM_TIMEOUT, read_asset_request(&mut recv)).await else {
        let _ = send.reset(1u32.into());
        return;
    };
    let (chunks, mut queue) = tokio::sync::mpsc::channel(ASSET_QUEUE);
    handler.asset_request(remote, request, AssetResponse { chunks });
    while let Some(chunk) = queue.recv().await {
        if !matches!(tokio::time::timeout(ASSET_IDLE, send.write_all(&chunk)).await, Ok(Ok(()))) {
            let _ = send.reset(1u32.into());
            return;
        }
    }
    if matches!(tokio::time::timeout(ASSET_IDLE, send.finish()).await, Ok(Ok(()))) {
        let _ = tokio::time::timeout(ASSET_DELIVERY, send.quic_stream().stopped()).await;
    }
}

/// Accepts the streams of an asset session until the peer closes it. The session ends when it has had no stream
/// for [`ASSET_IDLE`].
async fn serve_assets(connection: Connection, remote: SocketAddr, handler: Arc<dyn SessionHandler>) {
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        match tokio::time::timeout(ASSET_IDLE, connection.accept_bi()).await {
            Ok(Ok((send, recv))) => {
                let (handler, active) = (handler.clone(), active.clone());
                active.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    serve_asset_stream(send, recv, remote, handler).await;
                    active.fetch_sub(1, Ordering::Relaxed);
                });
            }
            Ok(Err(_)) => return,
            Err(_) if active.load(Ordering::Relaxed) == 0 => {
                connection.close(0u32.into(), b"idle");
                return;
            }
            Err(_) => {}
        }
    }
}

async fn make_identity(certificate: &Certificate) -> Result<Identity, String> {
    match certificate {
        Certificate::SelfSigned => Identity::self_signed_builder()
            .subject_alt_names(["localhost"])
            .from_now_utc()
            .validity_days(CERTIFICATE_DAYS)
            .build()
            .map_err(|e| e.to_string()),
        Certificate::Files { certificate, key } => Identity::load_pemfiles(certificate, key)
            .await
            .map_err(|e| format!("{}: {e}", certificate.display())),
    }
}

/// The QUIC transport settings of both sides: the keep-alive, the idle timeout and the datagram send queue.
fn transport_config() -> Result<Arc<quinn::TransportConfig>, String> {
    let idle_timeout = quinn::IdleTimeout::try_from(IDLE_TIMEOUT).map_err(|e| e.to_string())?;
    let mut transport = quinn::TransportConfig::default();
    transport
        .keep_alive_interval(Some(KEEP_ALIVE))
        .max_idle_timeout(Some(idle_timeout))
        .datagram_send_buffer_size(DATAGRAM_SEND_BUFFER);
    Ok(Arc::new(transport))
}

fn server_config(port: u16, identity: &Identity) -> Result<ServerConfig, String> {
    let mut config = ServerConfig::builder()
        .with_bind_default(port)
        .with_identity(identity.clone_identity())
        .build();
    config.quic_config_mut().transport_config(transport_config()?);
    Ok(config)
}

/// The hex hash of the certificate of a self-signed identity, `None` for a certificate from files.
fn pinned_hash(certificate: &Certificate, identity: &Identity) -> Option<String> {
    match certificate {
        Certificate::SelfSigned => identity.certificate_chain().as_slice().first().map(|c| hash_to_hex(&c.hash())),
        Certificate::Files { .. } => None,
    }
}

/// Copies `from` to `to` until `from` ends or a write fails, then closes both.
fn copy_until_end(mut from: Box<dyn ByteStream>, mut to: Box<dyn ByteStream>) {
    let _ = std::io::copy(&mut from, &mut to);
    to.shutdown_stream();
    from.shutdown_stream();
}

/// Connects `a` and `b` both ways on two threads, until either ends.
fn splice(a: Box<dyn ByteStream>, b: Box<dyn ByteStream>) -> std::io::Result<()> {
    let (a2, b2) = (a.try_clone_stream()?, b.try_clone_stream()?);
    std::thread::Builder::new()
        .name("Relay up".into())
        .spawn(move || copy_until_end(a, b2))?;
    std::thread::Builder::new()
        .name("Relay down".into())
        .spawn(move || copy_until_end(b, a2))?;
    Ok(())
}

/// Serves a relay session to `target`: opens the upstream connection through `handler`, accepts the session and
/// hands it to [`SessionHandler::relay`].
async fn serve_relay(request: wtransport::endpoint::SessionRequest, remote: SocketAddr, target: String, handler: Arc<dyn SessionHandler>) {
    let opener = handler.clone();
    let opened = tokio::task::spawn_blocking(move || opener.open_relay(remote, &target)).await;
    let upstream = match opened {
        Ok(Ok(upstream)) => upstream,
        Ok(Err(RelayRefusal::Busy)) => return request.too_many_requests().await,
        Ok(Err(RelayRefusal::Unreachable)) => return request.not_found().await,
        Ok(Err(RelayRefusal::Denied)) | Err(_) => return request.forbidden().await,
    };
    let Ok(connection) = request.accept().await else {
        upstream.shutdown_stream();
        return;
    };
    let Ok(Ok((send, recv))) = tokio::time::timeout(STREAM_TIMEOUT, connection.accept_bi()).await else {
        upstream.shutdown_stream();
        connection.close(0u32.into(), b"no stream");
        return;
    };
    let (datagrams, received) = std::sync::mpsc::channel();
    let stream = match bridge(connection.clone(), send, recv, move |d| drop(datagrams.send(d))) {
        Ok(stream) => stream,
        Err(e) => {
            log::warn!(target: "server", "Relay session from {remote} failed: {e}");
            upstream.shutdown_stream();
            connection.close(0u32.into(), b"");
            return;
        }
    };
    let datagrams = DatagramLink { connection };
    let session = RelaySession {
        stream,
        datagrams,
        received,
        upstream,
        remote,
    };
    tokio::task::spawn_blocking(move || handler.relay(session));
}

/// Accepts one session from any origin, so that web clients from other sites can connect. A session on
/// [`ASSET_PATH`] serves asset requests, one on [`RELAY_PATH`] is a relay, any other waits for its stream of the game
/// protocol.
async fn accept_session(incoming: wtransport::endpoint::IncomingSession, id: u64, handler: Arc<dyn SessionHandler>) {
    let Ok(request) = incoming.await else {
        return;
    };
    let remote = canonical(request.remote_address());
    if let Some(target) = request.path().strip_prefix(RELAY_PATH).map(str::to_string) {
        serve_relay(request, remote, target, handler).await;
        return;
    }
    let assets = request.path() == ASSET_PATH;
    if assets && !handler.serves_assets() {
        request.not_found().await;
        return;
    }
    let Ok(connection) = request.accept().await else {
        return;
    };
    if assets {
        serve_assets(connection, remote, handler).await;
        return;
    }
    let Ok(Ok((send, recv))) = tokio::time::timeout(STREAM_TIMEOUT, connection.accept_bi()).await else {
        connection.close(0u32.into(), b"no stream");
        return;
    };
    let datagram_handler = handler.clone();
    let stream = match bridge(connection.clone(), send, recv, move |data| datagram_handler.datagram(id, data)) {
        Ok(stream) => stream,
        Err(e) => {
            log::warn!(target: "server", "WebTransport session from {remote} failed: {e}");
            connection.close(0u32.into(), b"");
            return;
        }
    };
    let datagrams = DatagramLink { connection };
    handler.session(id, Session { stream, datagrams, remote });
}

/// The modification times of `files`, `None` for a file that cannot be read.
fn modified(files: &[PathBuf]) -> Vec<Option<std::time::SystemTime>> {
    files.iter().map(|f| std::fs::metadata(f).and_then(|m| m.modified()).ok()).collect()
}

/// `remote` with an IPv4-mapped IPv6 address as IPv4, the way the dual-stack UDP socket reports IPv4 peers.
fn canonical(remote: SocketAddr) -> SocketAddr {
    SocketAddr::new(remote.ip().to_canonical(), remote.port())
}

/// The WebTransport side of a server: accepts sessions on the UDP port with the number of the TCP port.
pub struct ServerEndpoint {
    endpoint: Arc<Endpoint<Server>>,
    handler: Arc<RwLock<Arc<dyn SessionHandler>>>,
    hash: Arc<Mutex<Option<String>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ServerEndpoint {
    /// Opens UDP `port` on all addresses and hands the sessions to `handler`.
    pub fn start(port: u16, certificate: Certificate, handler: Arc<dyn SessionHandler>) -> Result<ServerEndpoint, String> {
        let _guard = runtime().enter();
        let identity = runtime().block_on(make_identity(&certificate))?;
        let endpoint = Arc::new(Endpoint::server(server_config(port, &identity)?).map_err(|e| e.to_string())?);
        let hash = Arc::new(Mutex::new(pinned_hash(&certificate, &identity)));
        let next_id = Arc::new(AtomicU64::new(1));
        let accepting = endpoint.clone();
        let handler = Arc::new(RwLock::new(handler));
        let current = handler.clone();
        let mut tasks = vec![runtime().spawn(async move {
            loop {
                let incoming = accepting.accept().await;
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                let handler = current.read().unwrap_or_else(|e| e.into_inner()).clone();
                tokio::spawn(accept_session(incoming, id, handler));
            }
        })];
        if let Certificate::Files { certificate: chain, key } = &certificate {
            let (reloading, files) = (endpoint.clone(), [chain.clone(), key.clone()]);
            let certificate = certificate.clone();
            tasks.push(runtime().spawn(async move {
                let mut loaded = modified(&files);
                loop {
                    tokio::time::sleep(CERTIFICATE_FILE_CHECK).await;
                    let current = modified(&files);
                    if current == loaded {
                        continue;
                    }
                    let reloaded = make_identity(&certificate)
                        .await
                        .and_then(|i| reloading.reload_config(server_config(port, &i)?, false).map_err(|e| e.to_string()));
                    match reloaded {
                        Ok(()) => {
                            loaded = current;
                            log::info!(target: "server", "Reloaded the WebTransport certificate");
                        }
                        Err(e) => log::warn!(target: "server", "Reloading the WebTransport certificate failed: {e}"),
                    }
                }
            }));
        }
        if matches!(certificate, Certificate::SelfSigned) {
            let (renewing, hash) = (endpoint.clone(), hash.clone());
            tasks.push(runtime().spawn(async move {
                loop {
                    tokio::time::sleep(CERTIFICATE_RENEWAL).await;
                    let renewed = make_identity(&certificate).await.and_then(|i| {
                        renewing.reload_config(server_config(port, &i)?, false).map_err(|e| e.to_string())?;
                        Ok(i)
                    });
                    match renewed {
                        Ok(i) => *hash.lock().unwrap_or_else(|e| e.into_inner()) = pinned_hash(&certificate, &i),
                        Err(e) => log::warn!(target: "server", "Renewing the WebTransport certificate failed: {e}"),
                    }
                }
            }));
        }
        Ok(ServerEndpoint {
            endpoint,
            handler,
            hash,
            tasks,
        })
    }

    /// Hands the sessions that start from now on to `handler`. Running sessions keep their handler.
    pub fn set_handler(&self, handler: Arc<dyn SessionHandler>) {
        *self.handler.write().unwrap_or_else(|e| e.into_inner()) = handler;
    }

    /// The UDP port of the endpoint.
    pub fn local_port(&self) -> Option<u16> {
        self.endpoint.local_addr().ok().map(|a| a.port())
    }

    /// The hex SHA-256 hash of the current self-signed certificate, `None` for a certificate from files.
    pub fn certificate_hash(&self) -> Option<String> {
        self.hash.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Closes all sessions and waits a moment for them to end, so the next Server object can open the port again.
impl Drop for ServerEndpoint {
    fn drop(&mut self) {
        for t in self.tasks.drain(..) {
            t.abort();
        }
        self.endpoint.close(0u32.into(), b"server closed");
        let endpoint = self.endpoint.clone();
        let _ = runtime().block_on(async move { tokio::time::timeout(LINGER, endpoint.wait_idle()).await });
    }
}

fn client_config(certificate_hash: Option<&str>) -> Result<ClientConfig, String> {
    let builder = ClientConfig::builder().with_bind_default();
    let builder = match certificate_hash {
        Some(hex) => {
            let hash = hash_from_hex(hex).ok_or_else(|| format!("invalid certificate hash {hex}"))?;
            builder.with_server_certificate_hashes([hash])
        }
        None => builder.with_native_certs(),
    };
    let mut config = builder.build();
    config.quic_config_mut().transport_config(transport_config()?);
    Ok(config)
}

fn session_url(host: &str, port: u16, path: &str) -> String {
    if host.contains(':') {
        format!("https://[{host}]:{port}{path}")
    } else {
        format!("https://{host}:{port}{path}")
    }
}

/// Sends `request` on a new stream of an asset session with the server at `host` and `port` and returns the whole
/// response. The certificate check works like in [`connect`].
pub fn request_asset(host: &str, port: u16, certificate_hash: Option<&str>, request: &str, timeout: Duration) -> Result<Vec<u8>, String> {
    let config = client_config(certificate_hash)?;
    let url = session_url(host, port, ASSET_PATH);
    let _guard = runtime().enter();
    runtime().block_on(async move {
        let exchange = async {
            let endpoint = Endpoint::client(config).map_err(|e| e.to_string())?;
            let connection = endpoint.connect(&url).await.map_err(|e| e.to_string())?;
            let (mut send, mut recv) = connection
                .open_bi()
                .await
                .map_err(|e| e.to_string())?
                .await
                .map_err(|e| e.to_string())?;
            send.write_all(request.as_bytes()).await.map_err(|e| e.to_string())?;
            send.finish().await.map_err(|e| e.to_string())?;
            let mut response = Vec::new();
            let mut buf = vec![0u8; READ_BUFFER];
            while let Some(n) = recv.read(&mut buf).await.map_err(|e| e.to_string())? {
                response.extend_from_slice(&buf[..n]);
            }
            connection.close(0u32.into(), b"");
            Ok::<_, String>(response)
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| format!("no asset response from {url} within {} s", timeout.as_secs()))?
    })
}

/// Connects to the server at `host` and `port`, opens the stream and hands received datagrams to `on_datagram`. The
/// client pins the certificate by `certificate_hash` (hex) or, without one, checks it against the system's certificate
/// authorities and `host`.
pub fn connect(
    host: &str,
    port: u16,
    certificate_hash: Option<&str>,
    timeout: Duration,
    on_datagram: impl Fn(Vec<u8>) + Send + 'static,
) -> Result<Session, String> {
    connect_path(host, port, "/", certificate_hash, timeout, on_datagram)
}

/// [`connect`] to a relay server at `host` and `port` for the game server at `target` (`ip:port`), see
/// [`RELAY_PATH`].
pub fn connect_relay(
    host: &str,
    port: u16,
    target: &str,
    certificate_hash: Option<&str>,
    timeout: Duration,
    on_datagram: impl Fn(Vec<u8>) + Send + 'static,
) -> Result<Session, String> {
    connect_path(host, port, &format!("{RELAY_PATH}{target}"), certificate_hash, timeout, on_datagram)
}

/// [`connect`] with the session on `path`.
fn connect_path(
    host: &str,
    port: u16,
    path: &str,
    certificate_hash: Option<&str>,
    timeout: Duration,
    on_datagram: impl Fn(Vec<u8>) + Send + 'static,
) -> Result<Session, String> {
    let config = client_config(certificate_hash)?;
    let url = session_url(host, port, path);
    let _guard = runtime().enter();
    runtime().block_on(async move {
        let established = async {
            let endpoint = Endpoint::client(config).map_err(|e| e.to_string())?;
            let connection = endpoint.connect(&url).await.map_err(|e| e.to_string())?;
            let (send, recv) = connection
                .open_bi()
                .await
                .map_err(|e| e.to_string())?
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((connection, send, recv))
        };
        let (connection, send, recv) = tokio::time::timeout(timeout, established)
            .await
            .map_err(|_| format!("no WebTransport session with {url} within {} s", timeout.as_secs()))??;
        let remote = connection.remote_address();
        let stream = bridge(connection.clone(), send, recv, on_datagram).map_err(|e| e.to_string())?;
        Ok(Session {
            stream,
            datagrams: DatagramLink { connection },
            remote,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{Sender, channel};

    struct Handler(Mutex<Sender<Session>>, Mutex<Sender<Vec<u8>>>);

    impl SessionHandler for Handler {
        fn session(&self, _id: u64, session: Session) {
            let _ = self.0.lock().unwrap().send(session);
        }
        fn datagram(&self, _id: u64, data: Vec<u8>) {
            let _ = self.1.lock().unwrap().send(data);
        }
    }

    #[test]
    fn hashes_round_trip_as_hex() {
        let hash = Sha256Digest::new([0xab; 32]);
        assert_eq!(hash_from_hex(&hash_to_hex(&hash)), Some(hash));
        assert_eq!(hash_from_hex("xyz"), None);
    }

    #[test]
    fn a_session_carries_the_stream_and_datagrams() {
        let (sessions, server_sessions) = channel();
        let (datagrams, server_datagrams) = channel();
        let handler = Arc::new(Handler(Mutex::new(sessions), Mutex::new(datagrams)));
        let endpoint = ServerEndpoint::start(0, Certificate::SelfSigned, handler).unwrap();
        let port = endpoint.endpoint.local_addr().unwrap().port();
        let hash = endpoint.certificate_hash().unwrap();
        let (client_datagrams, received) = channel();
        let mut client = connect("127.0.0.1", port, Some(&hash), Duration::from_secs(5), move |d| {
            let _ = client_datagrams.send(d);
        })
        .unwrap();
        client.stream.write_all(b"hello").unwrap();
        let mut server = server_sessions.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut buf = [0u8; 5];
        server.stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        server.stream.write_all(b"world").unwrap();
        client.stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"world");
        assert!(client.datagrams.max_size() > 1000);
        assert!(client.datagrams.send(vec![1, 2, 3]));
        assert_eq!(server_datagrams.recv_timeout(Duration::from_secs(5)).unwrap(), [1, 2, 3]);
        assert!(server.datagrams.send(vec![4]));
        assert_eq!(received.recv_timeout(Duration::from_secs(5)).unwrap(), [4]);
        client.stream.shutdown_stream();
        assert_eq!(server.stream.read(&mut buf).unwrap(), 0);
        let wrong = "00".repeat(32);
        assert!(connect("127.0.0.1", port, Some(&wrong), Duration::from_secs(5), |_| {}).is_err());
        assert!(request_asset("127.0.0.1", port, Some(&hash), "https://example.com/", Duration::from_secs(5)).is_err());
    }

    /// Relays to the one address it allows.
    struct Relaying(String);

    impl SessionHandler for Relaying {
        fn session(&self, _id: u64, _session: Session) {}
        fn datagram(&self, _id: u64, _data: Vec<u8>) {}
        fn open_relay(&self, _remote: SocketAddr, target: &str) -> Result<Box<dyn ByteStream>, RelayRefusal> {
            if target != self.0 {
                return Err(RelayRefusal::Denied);
            }
            std::net::TcpStream::connect(target)
                .map(|s| Box::new(s) as Box<dyn ByteStream>)
                .map_err(|_| RelayRefusal::Unreachable)
        }
    }

    #[test]
    fn a_relay_session_carries_the_stream_to_an_allowed_tcp_server() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let target = listener.local_addr().unwrap().to_string();
        let handler = Arc::new(Relaying(target.clone()));
        let endpoint = ServerEndpoint::start(0, Certificate::SelfSigned, handler).unwrap();
        let port = endpoint.local_port().unwrap();
        let hash = endpoint.certificate_hash().unwrap();
        let timeout = Duration::from_secs(5);
        let relay = |target: &str| connect_path("127.0.0.1", port, &format!("{RELAY_PATH}{target}"), Some(&hash), timeout, |_| {});
        let mut client = relay(&target).unwrap();
        client.stream.write_all(b"hello").unwrap();
        let (mut upstream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 5];
        upstream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"hello");
        upstream.write_all(b"world").unwrap();
        client.stream.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"world");
        drop(upstream);
        assert_eq!(client.stream.read(&mut buf).unwrap(), 0);
        assert!(relay("127.0.0.1:9").is_err());
        let (sessions, _) = channel();
        let (datagrams, _) = channel();
        endpoint.set_handler(Arc::new(Handler(Mutex::new(sessions), Mutex::new(datagrams))));
        assert!(relay(&target).is_err());
    }
}
