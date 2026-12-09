// this webserver is serving our site. Why? WHYYY. Because it was fun to write. And MUCH faster and MUCH simpler than anything else imaginable.

use crate::utils::*;
pub use crate::web_socket_parser::{
    WebSocketMessage, WebSocketMessageFormat, WebSocketMessageHeader, WebSocketParser,
    SERVER_WEB_SOCKET_PING_MESSAGE, SERVER_WEB_SOCKET_PONG_MESSAGE,
};
use std::io::prelude::*;
use std::fs::File;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, mpsc::RecvTimeoutError, Arc, Mutex};
use std::time::{Duration, Instant};

/// Sockets whose peer vanished (a client retry storm timing out and
/// abandoning connects, a NAT dropping the flow) used to pin their
/// per-connection thread FOREVER in a blocking read — thousands of leaked
/// threads eventually slow `thread::spawn` on the ACCEPT loop itself, the
/// listen backlog fills, and new SYNs get dropped: the service looks dead
/// from outside while established flows stay fine. Bound every socket wait.
const API_CONNECTION_TIMEOUT: Duration = Duration::from_secs(60);

/// File responses get their size-at-32-KiB/s budget plus a short scheduling
/// grace period. Small files get 60 seconds; even huge files get at most an
/// hour, so slow readers remain bounded without truncating ordinary shards.
const MIN_STATIC_WRITE_RATE: u64 = 32 * 1024;
const MIN_STATIC_WRITE_TIMEOUT: Duration = Duration::from_secs(60);
const STATIC_WRITE_TIMEOUT_SLACK_SECS: u64 = 30;
const MAX_STATIC_WRITE_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// Concurrent connection threads (process-wide). Over the cap, new
/// connections are shed with an inline 503 — cheap and honest — instead of
/// growing the thread pile.
const MAX_CONNS: usize = 256;
const MAX_CONNS_PER_IP: usize = 16;
const MAX_CONNS_PER_TRUSTED_PROXY: usize = 128;
const MAX_IN_FLIGHT_BODIES_PER_IP: usize = 2;
const MAX_IN_FLIGHT_BODY_BYTES: usize = 32 * 1024 * 1024;
static ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);

struct ConnGuard;
impl ConnGuard {
    fn try_acquire() -> Option<ConnGuard> {
        let prev = ACTIVE_CONNS.fetch_add(1, Ordering::SeqCst);
        if prev >= MAX_CONNS {
            ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(ConnGuard)
    }
}
impl Drop for ConnGuard {
    fn drop(&mut self) {
        ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
    }
}

struct IpConnGuard {
    counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl IpConnGuard {
    fn try_acquire(counts: Arc<Mutex<HashMap<IpAddr, usize>>>, ip: IpAddr) -> Option<Self> {
        Self::try_acquire_with_limit(counts, ip, MAX_CONNS_PER_IP)
    }

    fn try_acquire_with_limit(
        counts: Arc<Mutex<HashMap<IpAddr, usize>>>,
        ip: IpAddr,
        limit: usize,
    ) -> Option<Self> {
        let ip = normalize_client_ip(ip);
        let mut locked = counts.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let count = locked.entry(ip).or_default();
        if *count >= limit {
            return None;
        }
        *count += 1;
        drop(locked);
        Some(Self { counts, ip })
    }
}

impl Drop for IpConnGuard {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = counts.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

pub fn normalize_client_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => IpAddr::V4(ip),
            None => IpAddr::V6(Ipv6Addr::from(u128::from(ip) & (!0u128 << 64))),
        },
    }
}

struct BodyBudgetGuard {
    used: Arc<AtomicUsize>,
    bytes: usize,
}

impl BodyBudgetGuard {
    fn try_acquire(used: Arc<AtomicUsize>, bytes: usize, limit: usize) -> Option<Self> {
        let mut current = used.load(Ordering::Acquire);
        loop {
            let next = current.checked_add(bytes)?;
            if next > limit {
                return None;
            }
            match used.compare_exchange_weak(current, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Some(Self { used, bytes }),
                Err(changed) => current = changed,
            }
        }
    }
}

impl Drop for BodyBudgetGuard {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}


/// The deadline-aware stream used while a connection carries HTTP. A plain
/// socket can subsequently be split for the WebSocket reader and writer.
pub trait HttpStream: Read + Write + Send + 'static {
    fn peer_addr(&self) -> std::io::Result<SocketAddr>;
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()>;
    /// Ends the response: no more bytes follow (TLS: close_notify first). The read side stays open.
    fn finish_write(&mut self);
    /// Reads transport bytes to throw away (TLS: ciphertext, not decrypted).
    fn discard(&mut self, buf: &mut [u8]) -> std::io::Result<usize>;
    fn close(&mut self);
    fn into_tcp(self) -> Result<TcpStream, Self> where Self: Sized;
}

impl HttpStream for TcpStream {
    fn peer_addr(&self) -> std::io::Result<SocketAddr> { TcpStream::peer_addr(self) }
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }
    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        TcpStream::set_write_timeout(self, timeout)
    }
    fn finish_write(&mut self) { let _ = self.shutdown(Shutdown::Write); }
    fn discard(&mut self, buf: &mut [u8]) -> std::io::Result<usize> { Read::read(self, buf) }
    fn close(&mut self) { let _ = self.shutdown(Shutdown::Both); }
    fn into_tcp(self) -> Result<TcpStream, Self> { Ok(self) }
}

#[cfg(not(target_arch = "wasm32"))]
impl HttpStream for crate::tls::TlsStream {
    fn peer_addr(&self) -> std::io::Result<SocketAddr> { Self::peer_addr(self) }
    fn set_read_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        Self::set_read_timeout(self, timeout)
    }
    fn set_write_timeout(&self, timeout: Option<Duration>) -> std::io::Result<()> {
        Self::set_write_timeout(self, timeout)
    }
    fn finish_write(&mut self) { Self::finish_write(self); }
    fn discard(&mut self, buf: &mut [u8]) -> std::io::Result<usize> { Self::discard(self, buf) }
    fn close(&mut self) { self.shutdown(); }
    fn into_tcp(self) -> Result<TcpStream, Self> { Err(self) }
}

/// Transport and admission belong to the listener so several listeners can
/// dispatch to one application's request channel.
#[derive(Clone, Default)]
pub struct HttpListenerOptions {
    #[cfg(not(target_arch = "wasm32"))]
    pub tls: Option<Arc<crate::tls::TlsServer>>,
    pub admit_peer: Option<fn(IpAddr) -> bool>,
}

#[derive(Clone)]
pub struct HttpServer {
    pub listen_address: SocketAddr,
    pub request: mpsc::Sender<HttpServerRequest>,
    pub post_max_size: u64,
    /// Exact-path POST limits checked before the request body is allocated.
    /// The smallest matching limit wins over `post_max_size`.
    pub post_max_size_overrides: Vec<(String, u64)>,
    /// Dispatch POST headers first, allowing the application to reserve a
    /// bounded worker/queue slot before any declared body buffer is allocated.
    pub pre_admit_posts: bool,
    /// Resolves the client identity used by the per-IP connection cap. It is
    /// called only when `trusted_proxy` accepts the socket peer.
    pub client_ip_resolver: Option<fn(&HttpServerHeaders) -> IpAddr>,
    /// Identifies peers allowed to supply the headers consumed by
    /// `client_ip_resolver`. Trusted proxy hops use a separate pre-header cap;
    /// after the header is read, the ordinary cap is charged to the resolved
    /// client instead.
    pub trusted_proxy: Option<fn(IpAddr) -> bool>,
    /// Returns the comma-separated methods accepted for a known request path.
    /// Unsupported methods are rejected before application dispatch (and, for
    /// POST, before the declared body is allocated or read). Returning `None`
    /// leaves unknown paths to the application. Configuring a method policy
    /// disables WebSocket upgrades; servers with WebSocket routes leave it
    /// unset and enforce any route policy in the application.
    pub allowed_methods: Option<fn(&str) -> Option<&'static str>>,
}

#[derive(Clone)]
pub struct HttpServerResponse {
    pub header: String,
    pub body: Vec<u8>,
    payload: HttpServerResponsePayload,
}

#[derive(Clone)]
enum HttpServerResponsePayload {
    Bytes,
    File(Arc<Mutex<HttpServerFileResponse>>),
}

impl Default for HttpServerResponsePayload {
    fn default() -> Self {
        Self::Bytes
    }
}

struct HttpServerFileResponse {
    file: File,
    offset: u64,
    len: u64,
}

impl HttpServerResponse {
    pub fn new(header: String, body: Vec<u8>) -> Self {
        Self { header, body, payload: HttpServerResponsePayload::Bytes }
    }

    /// Builds a response whose already-open file region is streamed by the
    /// connection thread. The response owns the descriptor, including across
    /// channel send failures, and closes it automatically when dropped.
    pub fn from_file(header: String, file: File, offset: u64, len: u64) -> Self {
        Self {
            header,
            body: Vec::new(),
            payload: HttpServerResponsePayload::File(Arc::new(Mutex::new(HttpServerFileResponse {
                file,
                offset,
                len,
            }))),
        }
    }

    /// Stream an existing file region and a small in-memory trailer on the connection thread.
    pub fn from_file_with_suffix(header: String, file: File, offset: u64, len: u64, suffix: Vec<u8>) -> Self {
        let mut response = Self::from_file(header, file, offset, len);
        response.body = suffix;
        response
    }
}

pub type HttpServerResponseSender = mpsc::Sender<HttpServerResponse>;

struct ReadThenGuard(Option<Box<dyn FnOnce(Result<Vec<u8>, ()>) + Send>>);

impl ReadThenGuard {
    fn deliver(mut self, body: Vec<u8>) {
        if let Some(f) = self.0.take() {
            f(Ok(body));
        }
    }
}

impl Drop for ReadThenGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f(Err(()));
        }
    }
}

enum PostAdmission {
    Read,
    ReadThen(ReadThenGuard),
    Respond(HttpServerResponse),
}

/// A body whose allocation and socket read are waiting on application-level
/// admission. `receive` belongs in a bounded upload/I/O stage; compute workers
/// should only receive the completed `Vec<u8>`.
pub struct HttpServerPendingBody {
    pub content_length: usize,
    deadline: Instant,
    admission: Option<mpsc::SyncSender<PostAdmission>>,
    body: mpsc::Receiver<Result<Vec<u8>, ()>>,
}

impl HttpServerPendingBody {
    /// The instant at which the connection stops waiting for this request's
    /// response and answers 504 itself. A response must reach the response
    /// sender with time left to write it, or it is not written.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn receive(mut self) -> Result<Vec<u8>, ()> {
        self.admission.take().ok_or(())?.send(PostAdmission::Read).map_err(|_| ())?;
        self.body.recv().map_err(|_| ())?
    }

    /// Admits the body without waiting for the socket. Calls `f` exactly once with
    /// `Ok(body)` when the declared length arrives, or `Err(())` if admission or
    /// reading fails (including a timeout or a body budget refusal).
    ///
    /// The connection thread normally runs `f`. If admission is still queued when
    /// the connection gives up, the thread dropping the queue runs `f` (normally
    /// the connection thread dropping its receiver). If the receiver is already
    /// gone, the caller runs `f` before this method returns. In all cases `f`
    /// must not block. Send the reply through the request's response sender.
    pub fn read_then(self, f: impl FnOnce(Result<Vec<u8>, ()>) + Send + 'static) {
        let guard = ReadThenGuard(Some(Box::new(f)));
        if let Some(admission) = self.admission {
            let _ = admission.send(PostAdmission::ReadThen(guard));
        }
    }

    pub fn reject(mut self, response: HttpServerResponse) {
        if let Some(admission) = self.admission.take() {
            let _ = admission.send(PostAdmission::Respond(response));
        }
    }
}

/// An outgoing message on an upgraded connection. Close ends the connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebSocketOut {
    Binary(Vec<u8>),
    /// A binary message whose guard counts it until the connection's write thread has written
    /// it or dropped it (connection closed): a sender reads the count to bound what it queues
    /// for a slow reader.
    TrackedBinary(Vec<u8>, WsInFlight),
    Text(String),
    Close,
}

/// Counts one queued [`WebSocketOut::TrackedBinary`] on a shared counter: made by the sender
/// (+1), dropped by the write thread once the message is written or discarded (-1). A clone
/// counts once more. Two guards are equal when they count on the same counter.
#[derive(Debug)]
pub struct WsInFlight(Arc<AtomicUsize>);

impl WsInFlight {
    pub fn new(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(counter.clone())
    }
}

impl Clone for WsInFlight {
    fn clone(&self) -> Self {
        Self::new(&self.0)
    }
}

impl Drop for WsInFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl PartialEq for WsInFlight {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for WsInFlight {}

/// A websocket write that makes no progress for this long ends the connection: a reader that
/// stopped reading must not hold its writer (and everything queued for it) forever.
const WEB_SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

pub enum HttpServerRequest {
    ConnectWebSocket {
        web_socket_id: u64,
        headers: HttpServerHeaders,
        response_sender: mpsc::Sender<WebSocketOut>,
    },
    DisconnectWebSocket {
        web_socket_id: u64,
    },
    BinaryMessage {
        web_socket_id: u64,
        response_sender: mpsc::Sender<WebSocketOut>,
        data: Vec<u8>,
    },
    TextMessage {
        web_socket_id: u64,
        response_sender: mpsc::Sender<WebSocketOut>,
        string: String,
    },
    Get {
        headers: HttpServerHeaders,
        response_sender: HttpServerResponseSender,
    },
    Post {
        headers: HttpServerHeaders,
        body: Vec<u8>,
        response: HttpServerResponseSender,
    },
    PostPending {
        headers: HttpServerHeaders,
        body: HttpServerPendingBody,
        response: HttpServerResponseSender,
    },
}

/// A running server's accept loop. [`HttpServerThread::stop`] ends it: the listening socket
/// closes, connections already accepted run to their own end, and the request channel closes
/// once the last of them is done (a consumer's `recv` loop then ends by itself).
pub struct HttpServerThread {
    thread: std::thread::JoinHandle<()>,
    stop: Arc<AtomicBool>,
    bound: SocketAddr,
}

impl HttpServerThread {
    /// The listener's bound address, including the port assigned when binding to port zero.
    pub fn local_addr(&self) -> SocketAddr {
        self.bound
    }

    /// Ends the accept loop: sets the stop flag and wakes `accept` with a connection of its own,
    /// which the loop drops unanswered. Returns at once; [`HttpServerThread::join`] waits.
    pub fn stop(&self) {
        if !self.stop.swap(true, Ordering::AcqRel) {
            let _ = TcpStream::connect(dial_addr(self.bound));
        }
    }

    pub fn join(self) -> std::thread::Result<()> {
        self.thread.join()
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }
}

pub fn start_http_server(http_server: HttpServer) -> Option<HttpServerThread> {
    start_http_server_with(http_server, HttpListenerOptions::default())
}

pub fn start_http_server_with(http_server: HttpServer, options: HttpListenerOptions) -> Option<HttpServerThread> {
    let listener = if let Ok(listener) = TcpListener::bind(http_server.listen_address) {
        listener
    } else {
        println!("Cannot bind http server port");
        return None;
    };
    let bound = listener.local_addr().ok()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();

    let ip_connections = Arc::new(Mutex::new(HashMap::new()));
    let body_ip_connections = Arc::new(Mutex::new(HashMap::new()));
    let in_flight_body_bytes = Arc::new(AtomicUsize::new(0));
    // A configured per-request limit must be possible to admit. The shared
    // budget remains the ordinary floor, but grows for servers that explicitly
    // opt an endpoint into larger bodies.
    let body_budget_limit = usize::try_from(
        http_server
            .post_max_size_overrides
            .iter()
            .map(|(_, limit)| *limit)
            .chain(std::iter::once(http_server.post_max_size))
            .max()
            .unwrap_or(0),
    )
    .unwrap_or(usize::MAX)
    .max(MAX_IN_FLIGHT_BODY_BYTES);
    let listen_thread = {
        std::thread::spawn(move || {
            #[cfg(not(target_arch = "wasm32"))]
            let encrypted = options.tls.is_some();
            #[cfg(target_arch = "wasm32")]
            let encrypted = false;
            let failed_handshakes = Arc::new(AtomicU64::new(0));
            let mut unadmitted = 0u64;
            let mut last_unadmitted = None;
            let mut over_cap = 0u64;
            let mut last_summary = Instant::now();
            let mut connection_counter = 0u64;
            for tcp_stream in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let tcp_stream = if let Ok(tcp_stream) = tcp_stream {
                    tcp_stream
                } else {
                    println!("Incoming stream failure");
                    continue;
                };
                if (encrypted || options.admit_peer.is_some()) && last_summary.elapsed() >= Duration::from_secs(60) {
                    if let Some(ip) = last_unadmitted.take() {
                        println!("refused {unadmitted} connections from unadmitted peers since the last summary; last {ip}");
                        unadmitted = 0;
                    }
                    if over_cap != 0 {
                        println!("closed {over_cap} TLS connections over the connection caps since the last summary");
                        over_cap = 0;
                    }
                    let failures = failed_handshakes.swap(0, Ordering::Relaxed);
                    if failures != 0 { println!("{failures} TLS handshakes failed since the last summary"); }
                    last_summary = Instant::now();
                }
                let peer = tcp_stream.peer_addr();
                // Admission judges the peer's full address; the connection
                // caps below count IPv6 peers per /64 (`normalize_client_ip`).
                if let (Some(admit), Ok(address)) = (options.admit_peer, &peer) {
                    let ip = address.ip().to_canonical();
                    if !admit(ip) {
                        unadmitted += 1;
                        last_unadmitted = Some(ip);
                        continue;
                    }
                }
                connection_counter += 1;
                // Shed inline. Sending a TLS client a 503 would require a handshake.
                let mut shed = |tcp| {
                    if encrypted { over_cap += 1; } else { refuse_without_waiting(tcp, 503); }
                };
                let Some(guard) = ConnGuard::try_acquire() else {
                    shed(tcp_stream);
                    continue;
                };
                let peer_ip = match peer {
                    Ok(address) => address.ip(),
                    Err(_) => {
                        if !encrypted { refuse_without_waiting(tcp_stream, 400); }
                        continue;
                    }
                };
                let trusted_peer = http_server.trusted_proxy.is_some_and(|trusted| trusted(peer_ip));
                // A process on this machine is not a remote client: the window
                // manager's hosted apps all reach its server over loopback, and
                // the per-address cap of 16 shed the 17th app with a 503.
                let peer_limit = if trusted_peer || normalize_client_ip(peer_ip).is_loopback() {
                    MAX_CONNS_PER_TRUSTED_PROXY
                } else {
                    MAX_CONNS_PER_IP
                };
                let Some(peer_guard) = IpConnGuard::try_acquire_with_limit(
                    ip_connections.clone(),
                    peer_ip,
                    peer_limit,
                ) else {
                    shed(tcp_stream);
                    continue;
                };
                let connection = HttpConnection {
                    server: http_server.clone(),
                    peer_guard,
                    trusted_peer,
                    id: connection_counter,
                    body_budget_limit,
                    in_flight_body_bytes: in_flight_body_bytes.clone(),
                    body_ip_connections: body_ip_connections.clone(),
                };
                #[cfg(not(target_arch = "wasm32"))]
                let tls = options.tls.as_ref().map(|tls| (tls.clone(), failed_handshakes.clone()));
                let _read_thread = std::thread::spawn(move || {
                    let _guard = guard;
                    let deadline = Instant::now() + API_CONNECTION_TIMEOUT;
                    #[cfg(not(target_arch = "wasm32"))]
                    if let Some((tls, failures)) = tls {
                        match tls.accept_until(tcp_stream, deadline) {
                            Ok(stream) => connection.serve(stream, deadline),
                            Err(_) => { failures.fetch_add(1, Ordering::Relaxed); }
                        }
                        return;
                    }
                    connection.serve(tcp_stream, deadline);
                });
            }
        })
    };
    Some(HttpServerThread { thread: listen_thread, stop, bound })
}

/// An error answer from the accept thread, which never waits on a peer: the
/// socket takes the short reply at once or it is dropped.
fn refuse_without_waiting(tcp_stream: TcpStream, code: u16) {
    if tcp_stream.set_nonblocking(true).is_ok() {
        http_error_out(tcp_stream, code);
    }
}

struct HttpConnection {
    server: HttpServer,
    peer_guard: IpConnGuard,
    trusted_peer: bool,
    id: u64,
    in_flight_body_bytes: Arc<AtomicUsize>,
    body_budget_limit: usize,
    body_ip_connections: Arc<Mutex<HashMap<IpAddr, usize>>>,
}

impl HttpConnection {
    fn serve<S: HttpStream>(self, mut tcp_stream: S, deadline: Instant) {
        let head = match HttpServerHeaders::from_tcp_stream_until(
            &mut tcp_stream,
            deadline,
        ) {
            Ok(head) => head,
            Err(error) => {
                return http_error_out_until(
                    tcp_stream,
                    error.status(),
                    None,
                    deadline,
                )
            }
        };
        // Whatever arrived in the same segment as the headers is
        // already off the socket and has to be handed onward.
        let (headers, body_prefix) = head;
        let client_ip = if self.trusted_peer {
            self.server
                .client_ip_resolver
                .map(|resolve| resolve(&headers))
                .unwrap_or(self.peer_guard.ip)
        } else {
            self.peer_guard.ip
        };
        let client_ip = normalize_client_ip(client_ip);
        let _ip_guard = if self.trusted_peer {
            let ip_connections = self.peer_guard.counts.clone();
            drop(self.peer_guard);
            let Some(client_guard) = IpConnGuard::try_acquire(ip_connections, client_ip) else {
                return http_error_out_until(
                    tcp_stream,
                    503,
                    None,
                    deadline,
                );
            };
            client_guard
        } else {
            self.peer_guard
        };

        let allow = self.server
            .allowed_methods
            .and_then(|allowed_methods| allowed_methods(&headers.path));
        if let Some(allow) = allow {
            if !allow.split(',').any(|method| method.trim() == headers.verb) {
                return http_error_out_until(tcp_stream, 405, Some(allow), deadline);
            }
        } else if self.server.allowed_methods.is_none() && !matches!(
            headers.verb.as_str(),
            "GET" | "HEAD" | "POST" | "OPTIONS"
        ) {
            return http_error_out_until(
                tcp_stream,
                405,
                Some("GET, HEAD, POST, OPTIONS"),
                deadline,
            );
        }
        let is_websocket_upgrade = headers.verb == "GET"
            && headers.sec_websocket_key.is_some()
            && headers
                .header("Upgrade")
                .is_some_and(|value| value.eq_ignore_ascii_case("websocket"));
        if is_websocket_upgrade {
            if self.server.allowed_methods.is_some() {
                return http_error_out_until(tcp_stream, 404, None, deadline);
            }
            return match tcp_stream.into_tcp() {
                Ok(tcp) => handle_web_socket(self.server, tcp, headers, body_prefix, self.id, deadline),
                Err(stream) => http_error_out_until(stream, 501, None, deadline),
            };
        }
        if headers.verb == "POST" {
            return handle_post(
                self.server,
                tcp_stream,
                headers,
                body_prefix,
                deadline,
                self.in_flight_body_bytes,
                self.body_budget_limit,
                self.body_ip_connections,
                client_ip,
            );
        }
        handle_get(self.server, tcp_stream, headers, deadline)
    }
}

fn handle_post<S: HttpStream>(
    http_server: HttpServer,
    mut tcp_stream: S,
    headers: HttpServerHeaders,
    body_prefix: Vec<u8>,
    deadline: Instant,
    in_flight_body_bytes: Arc<AtomicUsize>,
    body_budget_limit: usize,
    body_ip_connections: Arc<Mutex<HashMap<IpAddr, usize>>>,
    client_ip: IpAddr,
) {
    let is_static = !headers.path.starts_with("/api/");
    // we have to have a content-length or bust
    let Some(content_length) = headers.content_length else {
        return http_error_out_until(tcp_stream, 411, None, deadline);
    };
    let path_limit = http_server
        .post_max_size_overrides
        .iter()
        .filter(|(path, _)| path == &headers.path)
        .map(|(_, limit)| *limit)
        .min()
        .unwrap_or(http_server.post_max_size);
    if content_length > path_limit {
        return http_error_out_until(tcp_stream, 413, None, deadline);
    }
    let Ok(bytes_total) = usize::try_from(content_length) else {
        return http_error_out_until(tcp_stream, 413, None, deadline);
    };
    if body_prefix.len() > bytes_total {
        return http_error_out_until(tcp_stream, 400, None, deadline);
    }
    if headers
        .lines
        .iter()
        .skip(1)
        .filter_map(|line| split_header_line(line, "Content-Encoding"))
        .any(|value| !value.eq_ignore_ascii_case("identity"))
    {
        return http_error_out_until(tcp_stream, 415, None, deadline);
    }

    let Some(body_ip_guard) = IpConnGuard::try_acquire_with_limit(
        body_ip_connections,
        client_ip,
        MAX_IN_FLIGHT_BODIES_PER_IP,
    ) else {
        return http_error_out_until(tcp_stream, 503, None, deadline);
    };

    let (tx_socket, rx_socket) = mpsc::channel::<HttpServerResponse>();
    let mut pending_body_sender = None;
    let mut read_then = None;
    if http_server.pre_admit_posts {
        let (admission_sender, admission_receiver) = mpsc::sync_channel(1);
        let (body_sender, body_receiver) = mpsc::sync_channel(1);
        if http_server
            .request
            .send(HttpServerRequest::PostPending {
                headers: headers.clone(),
                body: HttpServerPendingBody {
                    content_length: bytes_total,
                    deadline,
                    admission: Some(admission_sender),
                    body: body_receiver,
                },
                response: tx_socket.clone(),
            })
            .is_err()
        {
            return http_error_out_until(tcp_stream, 500, None, deadline);
        }
        let Some(remaining) = remaining(deadline) else {
            return http_error_out_until(tcp_stream, 408, None, deadline);
        };
        match admission_receiver.recv_timeout(remaining) {
            Ok(PostAdmission::Read) => pending_body_sender = Some(body_sender),
            Ok(PostAdmission::ReadThen(guard)) => read_then = Some(guard),
            Ok(PostAdmission::Respond(response)) => {
                write_response(&mut tcp_stream, response, false, deadline, is_static);
                close_after_response(tcp_stream, deadline);
                return;
            }
            Err(_) => return http_error_out_until(tcp_stream, 503, None, deadline),
        }
    }

    let Some(_body_budget) = BodyBudgetGuard::try_acquire(
        in_flight_body_bytes,
        bytes_total,
        body_budget_limit,
    ) else {
        if let Some(sender) = pending_body_sender {
            let _ = sender.send(Err(()));
        }
        return http_error_out_until(tcp_stream, 503, None, deadline);
    };
    // Body bytes that came in with the headers are already read; reading them
    // from the socket again would block until the peer or the timeout gives up.
    let mut body = body_prefix;
    if let Err(code) = read_post_body(&mut tcp_stream, &mut body, bytes_total, deadline) {
        if let Some(sender) = pending_body_sender {
            let _ = sender.send(Err(()));
        }
        return http_error_out_until(tcp_stream, code, None, deadline);
    }

    drop(body_ip_guard);

    if let Some(sender) = pending_body_sender {
        if sender.send(Ok(body)).is_err() {
            return http_error_out_until(tcp_stream, 500, None, deadline);
        }
    } else if let Some(guard) = read_then {
        guard.deliver(body);
    } else if http_server
        .request
        .send(HttpServerRequest::Post { headers, body, response: tx_socket })
        .is_err()
    {
        return http_error_out_until(tcp_stream, 500, None, deadline);
    }

    let Some(wait) = remaining(deadline) else {
        return http_error_out_until(tcp_stream, 504, None, deadline);
    };
    match rx_socket.recv_timeout(wait) {
        Ok(response) => write_response(&mut tcp_stream, response, false, deadline, is_static),
        Err(_) => return http_error_out_until(tcp_stream, 504, None, deadline),
    }
    tcp_stream.close();
}

/// The first size of a POST body buffer; it doubles from there.
const FIRST_BODY_BUFFER: usize = 64 * 1024;

/// Reads the rest of a body of `total` bytes onto `body`, which holds what
/// arrived with the headers (no more than `total`). The buffer grows with the
/// bytes received, so a declared length alone allocates nothing large. On
/// failure, the HTTP status to answer with.
fn read_post_body<S: HttpStream>(
    tcp_stream: &mut S,
    body: &mut Vec<u8>,
    total: usize,
    deadline: Instant,
) -> Result<(), u16> {
    let mut filled = body.len();
    while filled < total {
        if filled == body.len() {
            let len = filled.saturating_mul(2).max(FIRST_BODY_BUFFER).min(total);
            body.reserve_exact(len - filled);
            body.resize(len, 0);
        }
        let Some(remaining) = remaining(deadline) else {
            return Err(408);
        };
        if tcp_stream.set_read_timeout(Some(remaining)).is_err() {
            return Err(400);
        }
        match tcp_stream.read(&mut body[filled..]) {
            Ok(0) => return Err(400),
            Ok(bytes_read) => filled += bytes_read,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) => return Err(408),
            Err(_) => return Err(400),
        }
    }
    Ok(())
}

fn handle_web_socket(
    http_server: HttpServer,
    mut tcp_stream: TcpStream,
    headers: HttpServerHeaders,
    body_prefix: Vec<u8>,
    web_socket_id: u64,
    deadline: Instant,
) {
    // Low-latency control traffic (e.g. studio Tick messages) benefits from
    // disabling Nagle on loopback websocket links.
    let _ = tcp_stream.set_nodelay(true);
    let upgrade_response =
        WebSocketParser::create_upgrade_response(headers.sec_websocket_key.as_ref().unwrap());

    if !write_bytes_to_tcp_stream_until(&mut tcp_stream, upgrade_response.as_bytes(), deadline) {
        let _ = tcp_stream.shutdown(Shutdown::Both);
        return;
    }
    // A websocket idles legitimately (the write thread pings it); the
    // accept-time socket timeout would kill it, so clear it after the bounded
    // HTTP upgrade has completed.
    let _ = tcp_stream.set_read_timeout(None);
    let _ = tcp_stream.set_write_timeout(None);

    let mut write_tcp_stream = crate::clone_tcp(&tcp_stream).unwrap();
    let _ = write_tcp_stream.set_nodelay(true);
    // Without it a stalled peer could hold the writer for ever; the session still works, so
    // say so and go on.
    if let Err(err) = write_tcp_stream.set_write_timeout(Some(WEB_SOCKET_WRITE_TIMEOUT)) {
        eprintln!("websocket: cannot set the {WEB_SOCKET_WRITE_TIMEOUT:?} write timeout: {err}");
    }
    let (tx_socket, rx_socket) = mpsc::channel::<WebSocketOut>();

    // Writes until Close, a failed or stalled write, or every sender gone. Leaving drops
    // `rx_socket`, which discards whatever is still queued (and its `WsInFlight` counts).
    let _write_thread = std::thread::spawn(move || {
        loop {
            match rx_socket.recv_timeout(Duration::from_millis(2000)) {
                Ok(message) => {
                    let (format, data) = match &message {
                        WebSocketOut::Binary(bytes) | WebSocketOut::TrackedBinary(bytes, _) => {
                            (WebSocketMessageFormat::Binary, bytes.as_slice())
                        }
                        WebSocketOut::Text(text) => (WebSocketMessageFormat::Text, text.as_bytes()),
                        WebSocketOut::Close => break,
                    };
                    let header = WebSocketMessageHeader::from_len(data.len(), format, false);
                    // `..._no_error` returns true when the write failed.
                    if write_bytes_to_tcp_stream_no_error(&mut write_tcp_stream, header.as_slice())
                        || write_bytes_to_tcp_stream_no_error(&mut write_tcp_stream, data)
                    {
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if write_bytes_to_tcp_stream_no_error(&mut write_tcp_stream, &SERVER_WEB_SOCKET_PING_MESSAGE) {
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        let _ = write_tcp_stream.shutdown(Shutdown::Both);
        drop(rx_socket);
    });

    if http_server
        .request
        .send(HttpServerRequest::ConnectWebSocket {
            headers,
            web_socket_id,
            response_sender: tx_socket.clone(),
        })
        .is_err()
    {
        let _ = tcp_stream.shutdown(Shutdown::Both);
        return;
    };

    let mut web_socket = WebSocketParser::new();
    // A client may pipeline its first frames into the same segment as the
    // upgrade request; those bytes came off the socket with the headers and
    // must be parsed before we block waiting for more.
    let mut pending = body_prefix;
    loop {
        let mut data = [0u8; 65535];
        let pipelined;
        let read = if pending.is_empty() {
            tcp_stream.read(&mut data)
        } else {
            pipelined = std::mem::take(&mut pending);
            data[..pipelined.len()].copy_from_slice(&pipelined);
            Ok(pipelined.len())
        };
        match read {
            Ok(n) => {
                if n == 0 {
                    let _ = tcp_stream.shutdown(Shutdown::Both);
                    let _ = tx_socket.send(WebSocketOut::Close);
                    break;
                }
                web_socket.parse(&data[0..n], |result| match result {
                    Ok(WebSocketMessage::Ping(_)) => {
                        let _ = tx_socket.send(WebSocketOut::Binary(SERVER_WEB_SOCKET_PONG_MESSAGE.to_vec()));
                    }
                    Ok(WebSocketMessage::Pong(_)) => {}
                    Ok(WebSocketMessage::Text(text)) => {
                        if http_server
                            .request
                            .send(HttpServerRequest::TextMessage {
                                web_socket_id,
                                response_sender: tx_socket.clone(),
                                string: text.into(),
                            })
                            .is_err()
                        {
                            eprintln!("Websocket message deserialize error");
                            let _ = tcp_stream.shutdown(Shutdown::Both);
                            let _ = tx_socket.send(WebSocketOut::Close);
                        };
                    }
                    Ok(WebSocketMessage::Binary(data)) => {
                        if http_server
                            .request
                            .send(HttpServerRequest::BinaryMessage {
                                web_socket_id,
                                response_sender: tx_socket.clone(),
                                data: std::mem::take(data),
                            })
                            .is_err()
                        {
                            eprintln!("Websocket message deserialize error");
                            let _ = tcp_stream.shutdown(Shutdown::Both);
                            let _ = tx_socket.send(WebSocketOut::Close);
                        };
                    }
                    Ok(WebSocketMessage::Close) => {
                        let _ = tcp_stream.shutdown(Shutdown::Both);
                    }
                    Err(e) => {
                        eprintln!("Websocket error {:?}", e);
                        let _ = tcp_stream.shutdown(Shutdown::Both);
                        let _ = tx_socket.send(WebSocketOut::Close);
                    }
                });
            }
            Err(_) => {
                println!("Websocket closed");
                let _ = tcp_stream.shutdown(Shutdown::Both);
                let _ = tx_socket.send(WebSocketOut::Close);
                break;
            }
        }
    }

    let _ = http_server
        .request
        .send(HttpServerRequest::DisconnectWebSocket { web_socket_id });
}

fn handle_get<S: HttpStream>(
    http_server: HttpServer,
    mut tcp_stream: S,
    headers: HttpServerHeaders,
    deadline: Instant,
) {
    // send our channel the post
    let is_static = !headers.path.starts_with("/api/");
    let suppress_body = headers.verb == "HEAD";
    let (tx_socket, rx_socket) = mpsc::channel::<HttpServerResponse>();
    if http_server
        .request
        .send(HttpServerRequest::Get {
            headers,
            response_sender: tx_socket,
        })
        .is_err()
    {
        return http_error_out_until(tcp_stream, 500, None, deadline);
    };

    let Some(wait) = remaining(deadline) else {
        return http_error_out_until(tcp_stream, 504, None, deadline);
    };
    match rx_socket.recv_timeout(wait) {
        Ok(response) => {
            write_response(&mut tcp_stream, response, suppress_body, deadline, is_static)
        }
        Err(_) => return http_error_out_until(tcp_stream, 504, None, deadline),
    }
    tcp_stream.close();
}

fn write_response<S: HttpStream>(
    tcp_stream: &mut S,
    response: HttpServerResponse,
    suppress_body: bool,
    deadline: Instant,
    is_static: bool,
) {
    let response_len = is_static.then(|| match &response.payload {
        HttpServerResponsePayload::File(file_response) => file_response
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len.saturating_add(response.body.len() as u64),
        HttpServerResponsePayload::Bytes => response.body.len() as u64,
    });
    let write_deadline = response_write_deadline(Instant::now(), deadline, response_len);
    if !write_bytes_until(tcp_stream, response.header.as_bytes(), write_deadline) {
        return;
    }
    if suppress_body {
        return;
    }
    if let HttpServerResponsePayload::File(file_response) = &response.payload {
        let mut file_response = file_response
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let offset = file_response.offset;
        let len = file_response.len;
        if file_response.file.seek(std::io::SeekFrom::Start(offset)).is_ok() {
            let mut left = len;
            let mut buffer = [0u8; 64 * 1024];
            while left > 0 {
                let amount = left.min(buffer.len() as u64) as usize;
                let Ok(read) = file_response.file.read(&mut buffer[..amount]) else { break };
                if read == 0 || !write_bytes_until(tcp_stream, &buffer[..read], write_deadline) {
                    break;
                }
                left -= read as u64;
            }
            if left == 0 {
                let _ = write_bytes_until(tcp_stream, &response.body, write_deadline);
            }
        }
    } else {
        let _ = write_bytes_until(tcp_stream, &response.body, write_deadline);
    }
}

fn response_write_deadline(
    now: Instant,
    request_deadline: Instant,
    file_len: Option<u64>,
) -> Instant {
    let Some(file_len) = file_len else { return request_deadline };
    now + static_write_timeout(file_len)
}

fn static_write_timeout(response_len: u64) -> Duration {
    let transfer_seconds =
        response_len.saturating_add(MIN_STATIC_WRITE_RATE - 1) / MIN_STATIC_WRITE_RATE;
    let seconds = transfer_seconds.saturating_add(STATIC_WRITE_TIMEOUT_SLACK_SECS);
    Duration::from_secs(seconds).clamp(MIN_STATIC_WRITE_TIMEOUT, MAX_STATIC_WRITE_TIMEOUT)
}

fn remaining(deadline: Instant) -> Option<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|duration| !duration.is_zero())
}

fn write_bytes_until<S: HttpStream>(tcp_stream: &mut S, bytes: &[u8], deadline: Instant) -> bool {
    write_bytes_to_tcp_stream_until(tcp_stream, bytes, deadline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn ws_in_flight_counts_queued_tracked_messages_until_written_or_discarded() {
        let counter = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel::<WebSocketOut>();
        for i in 0..5u8 {
            tx.send(WebSocketOut::TrackedBinary(vec![i], WsInFlight::new(&counter))).unwrap();
        }
        assert_eq!(counter.load(Ordering::Acquire), 5, "each queued message counts once");
        // Written: the writer drops the message after the write.
        let first = rx.recv().unwrap();
        let copy = first.clone();
        assert_eq!(counter.load(Ordering::Acquire), 6, "a clone counts too");
        assert_eq!(copy, first, "same counter, same bytes");
        let other = Arc::new(AtomicUsize::new(0));
        assert_ne!(first, WebSocketOut::TrackedBinary(vec![0], WsInFlight::new(&other)), "equality is by counter");
        assert_eq!(other.load(Ordering::Acquire), 0, "a dropped guard gives its count back");
        drop((first, copy));
        assert_eq!(counter.load(Ordering::Acquire), 4);
        // The write thread leaving drops its receiver: everything still queued is discarded.
        drop(rx);
        assert_eq!(counter.load(Ordering::Acquire), 0, "a closed connection releases its backlog at once");
        // A send after that fails and hands the message (and its count) straight back.
        assert!(tx.send(WebSocketOut::TrackedBinary(vec![9], WsInFlight::new(&counter))).is_err());
        assert_eq!(counter.load(Ordering::Acquire), 0);
    }

    fn test_listener(bind: &str, options: HttpListenerOptions) -> (HttpServerThread, mpsc::Receiver<HttpServerRequest>) {
        let (request, requests) = mpsc::channel();
        let server = HttpServer {
            listen_address: bind.parse().unwrap(),
            request,
            post_max_size: 32,
            post_max_size_overrides: Vec::new(),
            pre_admit_posts: true,
            client_ip_resolver: None,
            trusted_proxy: None,
            allowed_methods: None,
        };
        (start_http_server_with(server, options).unwrap(), requests)
    }

    fn read_closed_tcp(mut tcp: TcpStream) -> Vec<u8> {
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut received = Vec::new();
        if let Err(e) = tcp.read_to_end(&mut received) {
            assert!(matches!(e.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted), "expected EOF or reset, received {e}");
        }
        received
    }

    fn check_ok_response(client: &mut impl Read, sender: HttpServerResponseSender) {
        let header = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n";
        sender.send(HttpServerResponse::new(header.into(), b"ok".to_vec())).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, format!("{header}ok"), "response includes its status and whole body");
    }

    #[test]
    fn pending_body_read_then_runs_on_the_connection_thread() {
        use std::thread;

        let observe_read = |body: HttpServerPendingBody| {
            let (record, calls) = mpsc::channel();
            body.read_then(move |result| record.send((thread::current().id(), result)).unwrap());
            calls
        };

        let (server, requests) = test_listener("127.0.0.1:0", HttpListenerOptions::default());
        let wait = Duration::from_secs(5);
        for complete in [true, false] {
            let t0 = Instant::now();
            let mut client = TcpStream::connect(server.local_addr()).unwrap();
            client.set_read_timeout(Some(wait)).unwrap();
            client.write_all(b"POST /body HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nab").unwrap();
            let HttpServerRequest::PostPending { body, response, .. } = requests.recv_timeout(wait).unwrap() else {
                panic!("expected POST admission");
            };
            assert!(
                t0 + API_CONNECTION_TIMEOUT <= body.deadline(),
                "the pending POST deadline allows the full connection timeout from the start of the client connection"
            );
            assert!(
                body.deadline() <= Instant::now() + API_CONNECTION_TIMEOUT,
                "the pending POST deadline is at most one connection timeout after the dispatcher receives the request"
            );
            let dispatcher = thread::current().id();
            let calls = observe_read(body);
            assert_eq!(calls.try_recv(), Err(mpsc::TryRecvError::Empty), "read_then returned with half the body outstanding");

            if complete {
                client.write_all(b"cd").unwrap();
            } else {
                client.shutdown(Shutdown::Write).unwrap();
            }
            let (reader, result) = calls.recv_timeout(wait).unwrap();
            assert_ne!(reader, dispatcher, "the connection thread delivers the result");
            if complete {
                assert_eq!(result.unwrap(), b"abcd", "deliver the complete body in order");
                check_ok_response(&mut client, response);
            } else {
                assert_eq!(result, Err(()), "EOF before the declared length fails the read");
            }
            assert_eq!(calls.recv_timeout(wait), Err(RecvTimeoutError::Disconnected), "exactly one callback per body");
        }
        server.stop();
        server.join().unwrap();

        let pending = || {
            let (admission, receiver) = mpsc::sync_channel(1);
            let (_, body) = mpsc::sync_channel(1);
            (HttpServerPendingBody { content_length: 4, deadline: Instant::now(), admission: Some(admission), body }, receiver)
        };

        // An expired admission deadline drops the receiver with its message still queued.
        let (body, receiver) = pending();
        let calls = observe_read(body);
        assert_eq!(calls.try_recv(), Err(mpsc::TryRecvError::Empty), "the queue still owns the callback");
        let dropper = thread::spawn(move || drop(receiver));
        let drop_thread = dropper.thread().id();
        dropper.join().unwrap();
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), [(drop_thread, Err(()))], "dropping the queue reports failure once");

        let (body, receiver) = pending();
        drop(receiver);
        let calls = observe_read(body);
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), [(thread::current().id(), Err(()))], "a failed send reports failure once before returning");
    }

    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    #[test]
    fn http_server_serves_over_tls() {
        use crate::tls::{fingerprint, generate_p256, TlsIdentity, TlsServer};
        let id = TlsIdentity::in_memory(generate_p256().unwrap(), "HTTP test", None).unwrap();
        let pin = id.fingerprint;
        let options = HttpListenerOptions { tls: Some(Arc::new(TlsServer::new(id).unwrap())), ..Default::default() };
        let (server, requests) = test_listener("127.0.0.1:0", options);
        let address = server.local_addr();
        let wait = Duration::from_secs(5);
        let connect = || {
            let (client, leaf) = crate::SocketStream::connect_capture("127.0.0.1", &address.port().to_string()).unwrap();
            assert_eq!(fingerprint(&leaf), pin, "authenticate the server before sending HTTP");
            client.set_read_timeout(Some(wait)).unwrap();
            client
        };
        let mut get = connect();
        get.write_all(b"GET /hello HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let HttpServerRequest::Get { headers, response_sender } = requests.recv_timeout(wait).unwrap() else { panic!("expected TLS GET") };
        assert_eq!(headers.path, "/hello", "TLS GET dispatches the requested path");
        check_ok_response(&mut get, response_sender);

        for prefix in [3, 5] {
            let mut post = connect();
            let payload = b"hello";
            let mut head = b"POST /body HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\n".to_vec();
            head.extend_from_slice(&payload[..prefix]);
            post.write_all(&head).unwrap();
            let HttpServerRequest::PostPending { body, response, .. } = requests.recv_timeout(wait).unwrap() else { panic!("expected POST admission") };
            post.write_all(&payload[prefix..]).unwrap();
            assert_eq!(body.receive().unwrap(), payload, "deliver the prefix and remaining POST body exactly once");
            check_ok_response(&mut post, response);
        }

        {
            let mut post = connect();
            post.write_all(b"POST /body HTTP/1.1\r\nHost: localhost\r\nContent-Length: 64\r\n\r\n").unwrap();
            post.write_all(&[0u8; 64]).expect("TLS client can send the oversized body after its headers");
            let mut reply = String::new();
            post.read_to_string(&mut reply).expect("TLS client reads the early response to a clean EOF");
            assert!(reply.starts_with("HTTP/1.1 413 Content Too Large\r\n"), "TLS client receives the 413: {reply}");
        }

        let mut plain = TcpStream::connect(address).unwrap();
        plain.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let _ = plain.shutdown(Shutdown::Write);
        assert!(!read_closed_tcp(plain).windows(5).any(|w| w == b"HTTP/"), "plain HTTP on a TLS port gets no HTTP bytes");

        let mut upgrade = connect();
        upgrade.write_all(b"GET /ws HTTP/1.1\r\nUpgrade: websocket\r\nSec-WebSocket-Key: test\r\n\r\n").unwrap();
        let mut reply = String::new();
        upgrade.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 501 Not Implemented\r\n"), "TLS WebSocket upgrade should get 501: {reply}");
        assert!(matches!(requests.try_recv(), Err(mpsc::TryRecvError::Empty)), "rejected connections never reached dispatch");
        server.stop();
        server.join().unwrap();
    }

    #[test]
    fn listener_closes_unadmitted_peers_unread() {
        let refuse = HttpListenerOptions { admit_peer: Some(|ip| !ip.is_loopback()), ..Default::default() };
        let (server, requests) = test_listener("127.0.0.1:0", refuse);
        let silent = TcpStream::connect(server.local_addr()).unwrap();
        assert!(read_closed_tcp(silent).is_empty(), "refuse a silent peer before reading or writing");
        assert!(matches!(requests.try_recv(), Err(mpsc::TryRecvError::Empty)), "unadmitted peer was never dispatched");
        server.stop();
        server.join().unwrap();

        // A /64-masked ::1 would no longer pass this admission policy.
        let admit = HttpListenerOptions { admit_peer: Some(|ip| ip.is_loopback()), ..Default::default() };
        let (server, requests) = test_listener("[::1]:0", admit);
        let mut get = TcpStream::connect(server.local_addr()).unwrap();
        let wait = Duration::from_secs(5);
        get.set_read_timeout(Some(wait)).unwrap();
        get.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let HttpServerRequest::Get { response_sender, .. } = requests.recv_timeout(wait).unwrap() else { panic!("expected admitted GET") };
        check_ok_response(&mut get, response_sender);
        server.stop();
        server.join().unwrap();
    }

    #[test]
    fn http_server_local_addr_reports_ephemeral_port() {
        let (request, requests) = mpsc::channel();
        let server = start_http_server(HttpServer {
            listen_address: "127.0.0.1:0".parse().unwrap(),
            request,
            post_max_size: 0,
            post_max_size_overrides: Vec::new(),
            pre_admit_posts: false,
            client_ip_resolver: None,
            trusted_proxy: None,
            allowed_methods: None,
        }).unwrap();
        let address = server.local_addr();
        assert!(address.ip().is_loopback());
        assert_ne!(address.port(), 0, "listener did not report the assigned port");
        let limit = Duration::from_millis(750);
        let mut client = TcpStream::connect_timeout(&address, limit).unwrap();
        client.set_read_timeout(Some(limit)).unwrap();
        client.write_all(b"GET /port HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let incoming = requests.recv_timeout(limit);
        server.stop();
        server.join().unwrap();
        let HttpServerRequest::Get { headers, response_sender } = incoming.unwrap() else {
            panic!("expected GET on the reported port");
        };
        assert_eq!(headers.path, "/port");
        let header = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n";
        response_sender.send(HttpServerResponse::new(header.into(), b"ok".to_vec())).unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert_eq!(response, format!("{header}ok"));
    }

    #[test]
    fn incremental_post_does_not_preallocate_unreceived_bytes() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let sent: Vec<u8> = (0..200_000u32).map(|n| n as u8).collect();
        // (declared length, whether the whole body arrives)
        for (total, whole) in [(1usize << 30, false), (sent.len(), true)] {
            let mut client = TcpStream::connect(address).unwrap();
            let (mut stream, _) = listener.accept().unwrap();
            let payload = sent.clone();
            let writer = std::thread::spawn(move || client.write_all(&payload[10..]).unwrap());
            let mut body = sent[..10].to_vec();
            let result = read_post_body(&mut stream, &mut body, total, Instant::now() + Duration::from_secs(5));
            writer.join().unwrap();
            if whole {
                assert_eq!(result, Ok(()));
                assert_eq!(body, sent, "prefix and the rest, exactly once");
            } else {
                assert_eq!(result, Err(400), "the peer left early");
                assert!(body.capacity() <= 4 * sent.len(), "allocated {} of a declared {total}", body.capacity());
                assert_eq!(body[..sent.len()], sent[..]);
            }
        }
    }

    #[test]
    fn aggregate_body_budget_is_bounded_and_released() {
        let used = Arc::new(AtomicUsize::new(0));
        let first = BodyBudgetGuard::try_acquire(used.clone(), 7, 10).unwrap();
        assert!(BodyBudgetGuard::try_acquire(used.clone(), 4, 10).is_none());
        let second = BodyBudgetGuard::try_acquire(used.clone(), 3, 10).unwrap();
        assert_eq!(used.load(Ordering::Acquire), 10);
        drop((first, second));
        assert_eq!(used.load(Ordering::Acquire), 0);
    }

    #[test]
    fn per_ip_cap_groups_ipv6_by_64_and_releases_entries() {
        let counts = Arc::new(Mutex::new(HashMap::new()));
        let first: IpAddr = "2001:db8::1".parse().unwrap();
        let same_64: IpAddr = "2001:db8::ffff".parse().unwrap();
        let mut guards = Vec::new();
        for _ in 0..MAX_CONNS_PER_IP {
            guards.push(IpConnGuard::try_acquire(counts.clone(), first).unwrap());
        }
        assert!(IpConnGuard::try_acquire(counts.clone(), same_64).is_none());
        drop(guards);
        assert!(counts.lock().unwrap().is_empty());
    }

    #[test]
    fn ipv4_mapped_clients_keep_their_ipv4_identity() {
        assert_eq!(
            normalize_client_ip("::ffff:192.0.2.1".parse().unwrap()),
            "192.0.2.1".parse::<IpAddr>().unwrap(),
        );
        assert_ne!(
            normalize_client_ip("::ffff:192.0.2.1".parse().unwrap()),
            normalize_client_ip("::ffff:198.51.100.2".parse().unwrap()),
        );
    }

    #[test]
    fn file_response_payload_is_raii_owned_on_drop_and_failed_send() {
        let path = std::env::temp_dir().join(format!(
            "makepad-http-file-response-{}-{}",
            std::process::id(),
            // a test thread is named by its path (`a::b::c`): no colons in a Windows file name
            std::thread::current().name().unwrap_or("test").replace(':', "_")
        ));
        fs::write(&path, b"fixture").unwrap();
        let response = HttpServerResponse::from_file(String::new(), File::open(&path).unwrap(), 0, 7);
        let HttpServerResponsePayload::File(payload) = &response.payload else { unreachable!() };
        let owned = Arc::downgrade(payload);
        drop(response);
        assert!(owned.upgrade().is_none());

        let response = HttpServerResponse::from_file(String::new(), File::open(&path).unwrap(), 0, 7);
        let HttpServerResponsePayload::File(payload) = &response.payload else { unreachable!() };
        let owned = Arc::downgrade(payload);
        let (sender, receiver) = mpsc::channel();
        drop(receiver);
        drop(sender.send(response));
        assert!(owned.upgrade().is_none());

        let response = HttpServerResponse::from_file(String::new(), File::open(&path).unwrap(), 0, 7);
        let HttpServerResponsePayload::File(payload) = &response.payload else { unreachable!() };
        let owned = Arc::downgrade(payload);
        let (admission, rejected) = mpsc::sync_channel(1);
        let (_body_sender, body) = mpsc::sync_channel(1);
        drop(rejected);
        HttpServerPendingBody {
            content_length: 7,
            deadline: Instant::now(),
            admission: Some(admission),
            body,
        }
        .reject(response);
        assert!(owned.upgrade().is_none());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn expired_get_returns_gateway_timeout() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let listen_address = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(listen_address).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let (headers, _) = HttpServerHeaders::from_tcp_stream(&mut stream).unwrap();
        let (request, _unanswered_requests) = mpsc::channel();
        let server = HttpServer {
            listen_address,
            request,
            post_max_size: 0,
            post_max_size_overrides: Vec::new(),
            pre_admit_posts: false,
            client_ip_resolver: None,
            trusted_proxy: None,
            allowed_methods: None,
        };

        handle_get(server, stream, headers, Instant::now());
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 504 Gateway Timeout\r\n"),
            "an expired GET must deliver its 504 before closing the connection, received {response:?}"
        );
    }

    #[test]
    fn range_write_deadline_has_slack_and_stalled_peers_remain_capped() {
        let now = Instant::now();
        let api_deadline = now + API_CONNECTION_TIMEOUT;
        assert_eq!(response_write_deadline(now, api_deadline, None), api_deadline);
        assert_eq!(static_write_timeout(1), MIN_STATIC_WRITE_TIMEOUT);
        let range_len = 64 * 1024 * 1024;
        let timeout = static_write_timeout(range_len);
        assert_eq!(timeout, Duration::from_secs(2_078));
        assert_eq!(
            response_write_deadline(now, api_deadline, Some(range_len)),
            now + timeout
        );
        let transfer_at_50_kib_per_second =
            Duration::from_secs_f64(range_len as f64 / (50 * 1024) as f64);
        assert!(timeout > transfer_at_50_kib_per_second);
        assert_eq!(static_write_timeout(u64::MAX), MAX_STATIC_WRITE_TIMEOUT);
    }
}
