//! Retained network service boundary for clients built by another compiler.
//!
//! The runtime and its Arc stay with the creator. Callbacks borrow views only
//! for the duration of a call; collections are reconstructed by their owner.

use crate::{
    HttpMethod, HttpRequest, HttpResponse, NetworkError, NetworkResponse, WebSocketTransport,
    WsMessage,
};
use makepad_live_id::LiveId;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::io;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::sync::Arc;
use std::time::Duration;

#[repr(C)]
pub struct NetworkHeaderView<'a> {
    pub name: &'a str,
    pub value: &'a str,
}

fn header_views(headers: &BTreeMap<String, Vec<String>>) -> Vec<NetworkHeaderView<'_>> {
    headers
        .iter()
        .flat_map(|(name, values)| {
            values
                .iter()
                .map(move |value| NetworkHeaderView { name, value })
        })
        .collect()
}

fn owned_headers(headers: &[NetworkHeaderView<'_>]) -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for header in headers {
        out.entry(header.name.to_owned())
            .or_default()
            .push(header.value.to_owned());
    }
    out
}

#[repr(C)]
pub struct NetworkRequestView<'a> {
    pub metadata_id: LiveId,
    pub url: &'a str,
    pub method: &'a str,
    pub headers: &'a [NetworkHeaderView<'a>],
    pub ignore_ssl_cert: bool,
    pub is_streaming: bool,
    pub max_response_body_bytes: u64,
    pub has_body: bool,
    pub body: &'a [u8],
    /// 0 = automatic, 1 = plain TCP, 2 = platform backend.
    pub websocket_transport: u8,
}

impl NetworkRequestView<'_> {
    fn to_owned(&self) -> HttpRequest {
        HttpRequest {
            metadata_id: self.metadata_id,
            url: self.url.to_owned(),
            method: match self.method {
                "GET" => HttpMethod::GET,
                "HEAD" => HttpMethod::HEAD,
                "POST" => HttpMethod::POST,
                "PUT" => HttpMethod::PUT,
                "DELETE" => HttpMethod::DELETE,
                "CONNECT" => HttpMethod::CONNECT,
                "OPTIONS" => HttpMethod::OPTIONS,
                "TRACE" => HttpMethod::TRACE,
                "PATCH" => HttpMethod::PATCH,
                _ => unreachable!("invalid network method"),
            },
            headers: owned_headers(self.headers),
            ignore_ssl_cert: self.ignore_ssl_cert,
            is_streaming: self.is_streaming,
            max_response_body_bytes: self.max_response_body_bytes,
            body: self.has_body.then(|| self.body.to_vec()),
            websocket_transport: match self.websocket_transport {
                0 => WebSocketTransport::Auto,
                1 => WebSocketTransport::PlainTcp,
                2 => WebSocketTransport::Platform,
                _ => unreachable!("invalid websocket transport"),
            },
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum NetworkResponseKind {
    HttpResponse,
    HttpStreamChunk,
    HttpStreamComplete,
    HttpError,
    HttpProgress,
    WsOpened,
    WsBinary,
    WsText,
    WsClosed,
    WsError,
}

#[repr(C)]
pub struct NetworkResponseView<'a> {
    pub kind: NetworkResponseKind,
    pub id: LiveId,
    pub metadata_id: LiveId,
    pub status_code: u16,
    pub headers: &'a [NetworkHeaderView<'a>],
    pub has_body: bool,
    pub body: &'a [u8],
    pub message: &'a str,
    pub loaded: u64,
    pub total: u64,
}

impl NetworkResponseView<'_> {
    pub fn to_owned(&self) -> NetworkResponse {
        use NetworkResponseKind as K;
        let response = || HttpResponse {
            metadata_id: self.metadata_id,
            status_code: self.status_code,
            headers: owned_headers(self.headers),
            body: self.has_body.then(|| Arc::from(self.body)),
        };
        match self.kind {
            K::HttpResponse => NetworkResponse::HttpResponse {
                request_id: self.id,
                response: response(),
            },
            K::HttpStreamChunk => NetworkResponse::HttpStreamChunk {
                request_id: self.id,
                response: response(),
            },
            K::HttpStreamComplete => NetworkResponse::HttpStreamComplete {
                request_id: self.id,
                response: response(),
            },
            K::HttpError => NetworkResponse::HttpError {
                request_id: self.id,
                error: crate::HttpError {
                    metadata_id: self.metadata_id,
                    message: self.message.to_owned(),
                },
            },
            K::HttpProgress => NetworkResponse::HttpProgress {
                request_id: self.id,
                progress: crate::HttpProgress {
                    loaded: self.loaded,
                    total: self.total,
                },
            },
            K::WsOpened => NetworkResponse::WsOpened { socket_id: self.id },
            K::WsBinary => NetworkResponse::WsMessage {
                socket_id: self.id,
                message: WsMessage::Binary(self.body.to_vec()),
            },
            K::WsText => NetworkResponse::WsMessage {
                socket_id: self.id,
                message: WsMessage::Text(self.message.to_owned()),
            },
            K::WsClosed => NetworkResponse::WsClosed { socket_id: self.id },
            K::WsError => NetworkResponse::WsError {
                socket_id: self.id,
                message: self.message.to_owned(),
            },
        }
    }
}

impl NetworkResponse {
    /// Visit a borrowed representation without transferring Rust-owned values.
    pub fn with_view<R>(&self, f: impl FnOnce(&NetworkResponseView<'_>) -> R) -> R {
        use NetworkResponseKind as K;
        let mut headers = Vec::new();
        let mut view = NetworkResponseView {
            kind: K::WsOpened,
            id: LiveId::empty(),
            metadata_id: LiveId::empty(),
            status_code: 0,
            headers: &[],
            has_body: false,
            body: &[],
            message: "",
            loaded: 0,
            total: 0,
        };
        match self {
            Self::HttpResponse {
                request_id,
                response,
            }
            | Self::HttpStreamChunk {
                request_id,
                response,
            }
            | Self::HttpStreamComplete {
                request_id,
                response,
            } => {
                view.kind = match self {
                    Self::HttpResponse { .. } => K::HttpResponse,
                    Self::HttpStreamChunk { .. } => K::HttpStreamChunk,
                    _ => K::HttpStreamComplete,
                };
                view.id = *request_id;
                view.metadata_id = response.metadata_id;
                view.status_code = response.status_code;
                headers.extend(header_views(&response.headers));
                view.headers = &headers;
                view.has_body = response.body.is_some();
                view.body = response.body.as_deref().unwrap_or_default();
            }
            Self::HttpError { request_id, error } => {
                view.kind = K::HttpError;
                view.id = *request_id;
                view.metadata_id = error.metadata_id;
                view.message = &error.message;
            }
            Self::HttpProgress {
                request_id,
                progress,
            } => {
                view.kind = K::HttpProgress;
                view.id = *request_id;
                view.loaded = progress.loaded;
                view.total = progress.total;
            }
            Self::WsOpened { socket_id } => {
                view.kind = K::WsOpened;
                view.id = *socket_id;
            }
            Self::WsClosed { socket_id } => {
                view.kind = K::WsClosed;
                view.id = *socket_id;
            }
            Self::WsError { socket_id, message } => {
                view.kind = K::WsError;
                view.id = *socket_id;
                view.message = message;
            }
            Self::WsMessage { socket_id, message } => {
                view.id = *socket_id;
                match message {
                    WsMessage::Binary(data) => {
                        view.kind = K::WsBinary;
                        view.body = data;
                    }
                    WsMessage::Text(text) => {
                        view.kind = K::WsText;
                        view.message = text;
                    }
                }
            }
        }
        f(&view)
    }
}

/// Host/runtime implementation bridged across the `#[repr(C)]` [`NetworkRuntimeHandle`] ABI.
pub trait NetworkRuntimeService: 'static {
    fn http_start(&self, request_id: LiveId, request: HttpRequest) -> Result<(), NetworkError>;
    fn ws_open(&self, socket_id: LiveId, request: HttpRequest) -> Result<(), NetworkError>;
    fn try_recv(&self) -> Option<NetworkResponse>;

    fn check_url(&self, _site: &str, _url: &str) -> std::io::Result<()> {
        Ok(())
    }

    fn start_http_server(
        &self,
        _listen_address: &str,
        _post_max_size: u64,
    ) -> Result<NetworkHttpServerHandle, String> {
        Err("http server is not supported by this network runtime".to_string())
    }

    fn connect_socket(
        &self,
        _host: &str,
        _port: &str,
        _use_tls: bool,
        _ignore_ssl_cert: bool,
    ) -> std::io::Result<NetworkSocketHandle> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "socket stream is not supported by this network runtime",
        ))
    }
}

pub trait NetworkSocket: std::io::Read + std::io::Write + Send + Sized + 'static {
    fn into_tls(self, host: &str, ignore_ssl_cert: bool) -> std::io::Result<Self>;
    fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> std::io::Result<()>;
    fn set_write_timeout(&self, timeout: Option<std::time::Duration>) -> std::io::Result<()>;
    fn shutdown(&mut self);
}

pub trait NetworkHttpServer: 'static {
    fn try_recv(&self) -> Option<NetworkHttpServerEvent>;
    fn local_addr(&self) -> Option<String> {
        None
    }
}

/// `io::ErrorKind` as one byte, so a kind survives the C boundary: a socket
/// reader tells a timeout (`WouldBlock`, `TimedOut`, `Interrupted`) from an end.
/// A kind without a code here travels as `Other`, its message intact.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IoErrorKindCode {
    Other = 0,
    NotFound = 1,
    PermissionDenied = 2,
    ConnectionRefused = 3,
    ConnectionReset = 4,
    ConnectionAborted = 5,
    NotConnected = 6,
    AddrInUse = 7,
    AddrNotAvailable = 8,
    BrokenPipe = 9,
    AlreadyExists = 10,
    WouldBlock = 11,
    InvalidInput = 12,
    InvalidData = 13,
    TimedOut = 14,
    WriteZero = 15,
    Interrupted = 16,
    Unsupported = 17,
    UnexpectedEof = 18,
    OutOfMemory = 19,
    HostUnreachable = 20,
    NetworkUnreachable = 21,
    NetworkDown = 22,
}

impl IoErrorKindCode {
    const ALL: [(Self, io::ErrorKind); 23] = [
        (Self::Other, io::ErrorKind::Other),
        (Self::NotFound, io::ErrorKind::NotFound),
        (Self::PermissionDenied, io::ErrorKind::PermissionDenied),
        (Self::ConnectionRefused, io::ErrorKind::ConnectionRefused),
        (Self::ConnectionReset, io::ErrorKind::ConnectionReset),
        (Self::ConnectionAborted, io::ErrorKind::ConnectionAborted),
        (Self::NotConnected, io::ErrorKind::NotConnected),
        (Self::AddrInUse, io::ErrorKind::AddrInUse),
        (Self::AddrNotAvailable, io::ErrorKind::AddrNotAvailable),
        (Self::BrokenPipe, io::ErrorKind::BrokenPipe),
        (Self::AlreadyExists, io::ErrorKind::AlreadyExists),
        (Self::WouldBlock, io::ErrorKind::WouldBlock),
        (Self::InvalidInput, io::ErrorKind::InvalidInput),
        (Self::InvalidData, io::ErrorKind::InvalidData),
        (Self::TimedOut, io::ErrorKind::TimedOut),
        (Self::WriteZero, io::ErrorKind::WriteZero),
        (Self::Interrupted, io::ErrorKind::Interrupted),
        (Self::Unsupported, io::ErrorKind::Unsupported),
        (Self::UnexpectedEof, io::ErrorKind::UnexpectedEof),
        (Self::OutOfMemory, io::ErrorKind::OutOfMemory),
        (Self::HostUnreachable, io::ErrorKind::HostUnreachable),
        (Self::NetworkUnreachable, io::ErrorKind::NetworkUnreachable),
        (Self::NetworkDown, io::ErrorKind::NetworkDown),
    ];

    pub fn from_kind(kind: io::ErrorKind) -> Self {
        Self::ALL
            .iter()
            .find(|(_, k)| *k == kind)
            .map_or(Self::Other, |(code, _)| *code)
    }

    pub fn to_kind(self) -> io::ErrorKind {
        Self::ALL[self as usize].1
    }

    /// A byte from the other side; one this side does not know is `Other`.
    fn from_u8(code: u8) -> Self {
        Self::ALL
            .get(code as usize)
            .map_or(Self::Other, |(code, _)| *code)
    }
}

// Views use Rust slice spelling for pointer/length pairs, as do the VM's
// existing C-shaped interfaces. They never contain owned Rust containers.
// Text handed straight to a callback travels as a (pointer, length) pair.
type ErrorSink = unsafe extern "C-unwind" fn(*mut c_void, *const u8, usize);
type IoErrorSink =
    unsafe extern "C-unwind" fn(*mut c_void, u8 /* IoErrorKindCode */, *const u8, usize);
type ResponseSink = unsafe extern "C-unwind" fn(*mut c_void, &NetworkResponseView<'_>);
type HttpServerEventSink =
    unsafe extern "C-unwind" fn(*mut c_void, &NetworkHttpServerEventView<'_>);

/// The text of a (pointer, length) pair one of this module's safe callers made from a `&str`.
unsafe fn text<'a>(ptr: *const u8, len: usize) -> &'a str {
    std::str::from_utf8(std::slice::from_raw_parts(ptr, len)).expect("network text is UTF-8")
}

unsafe fn emit_error(out: *mut c_void, sink: ErrorSink, message: &str) {
    sink(out, message.as_ptr(), message.len());
}

unsafe fn emit_io_error(out: *mut c_void, sink: IoErrorSink, err: &io::Error) {
    let message = err.to_string();
    sink(
        out,
        IoErrorKindCode::from_kind(err.kind()) as u8,
        message.as_ptr(),
        message.len(),
    );
}

/// `out` is a `*mut String`.
unsafe extern "C-unwind" fn string_sink(out: *mut c_void, message: *const u8, len: usize) {
    *(out as *mut String) = text(message, len).to_owned();
}

/// `out` is a `*mut Option<io::Error>`.
unsafe extern "C-unwind" fn io_error_sink(
    out: *mut c_void,
    kind: u8,
    message: *const u8,
    len: usize,
) {
    *(out as *mut Option<io::Error>) = Some(io::Error::new(
        IoErrorKindCode::from_u8(kind).to_kind(),
        text(message, len).to_owned(),
    ));
}

fn taken_io_error(error: Option<io::Error>) -> io::Error {
    error.unwrap_or_else(|| io::Error::other("network call failed without an error"))
}

/// Owns one strong runtime reference, released by the runtime's compiler.
/// Its callbacks and context are private so safe code cannot forge ownership.
#[repr(C)]
pub struct NetworkRuntimeHandle {
    context: *const c_void,
    retain: unsafe extern "C-unwind" fn(*const c_void),
    release: unsafe extern "C-unwind" fn(*const c_void),
    request: unsafe extern "C-unwind" fn(
        *const c_void,
        bool,
        LiveId,
        &NetworkRequestView<'_>,
        *mut c_void,
        ErrorSink,
    ) -> bool,
    receive: unsafe extern "C-unwind" fn(*const c_void, *mut c_void, ResponseSink) -> bool,
    check_url: unsafe extern "C-unwind" fn(
        *const c_void,
        *const u8,
        usize,
        *const u8,
        usize,
        *mut c_void,
        ErrorSink,
    ) -> bool,
    start_http_server: unsafe extern "C-unwind" fn(
        *const c_void,
        *const u8,
        usize,
        u64,
        *mut MaybeUninit<NetworkHttpServerHandle>,
        *mut c_void,
        ErrorSink,
    ) -> bool,
    connect_socket: unsafe extern "C-unwind" fn(
        *const c_void,
        *const u8,
        usize,
        *const u8,
        usize,
        bool,
        bool,
        *mut MaybeUninit<NetworkSocketHandle>,
        *mut c_void,
        IoErrorSink,
    ) -> bool,
}

unsafe extern "C-unwind" fn runtime_retain<T: NetworkRuntimeService>(p: *const c_void) {
    Arc::increment_strong_count(p as *const T);
}

unsafe extern "C-unwind" fn runtime_release<T: NetworkRuntimeService>(p: *const c_void) {
    Arc::decrement_strong_count(p as *const T);
}

unsafe extern "C-unwind" fn runtime_request<T: NetworkRuntimeService>(
    p: *const c_void,
    ws: bool,
    id: LiveId,
    view: &NetworkRequestView<'_>,
    out: *mut c_void,
    error: ErrorSink,
) -> bool {
    let runtime = &*(p as *const T);
    let result = if ws {
        runtime.ws_open(id, view.to_owned())
    } else {
        runtime.http_start(id, view.to_owned())
    };
    match result {
        Ok(()) => true,
        Err(err) => {
            emit_error(out, error, &err.to_string());
            false
        }
    }
}

unsafe extern "C-unwind" fn runtime_receive<T: NetworkRuntimeService>(
    p: *const c_void,
    out: *mut c_void,
    sink: ResponseSink,
) -> bool {
    if let Some(response) = (&*(p as *const T)).try_recv() {
        response.with_view(|view| sink(out, view));
        true
    } else {
        false
    }
}

unsafe extern "C-unwind" fn runtime_check_url<T: NetworkRuntimeService>(
    p: *const c_void,
    site: *const u8,
    site_len: usize,
    url: *const u8,
    url_len: usize,
    out: *mut c_void,
    error: ErrorSink,
) -> bool {
    match (&*(p as *const T)).check_url(text(site, site_len), text(url, url_len)) {
        Ok(()) => true,
        Err(err) => {
            emit_error(out, error, &err.to_string());
            false
        }
    }
}

unsafe extern "C-unwind" fn runtime_start_http_server<T: NetworkRuntimeService>(
    p: *const c_void,
    listen: *const u8,
    listen_len: usize,
    post_max_size: u64,
    out_handle: *mut MaybeUninit<NetworkHttpServerHandle>,
    out: *mut c_void,
    error: ErrorSink,
) -> bool {
    match (&*(p as *const T)).start_http_server(text(listen, listen_len), post_max_size) {
        Ok(handle) => {
            (*out_handle).write(handle);
            true
        }
        Err(message) => {
            emit_error(out, error, &message);
            false
        }
    }
}

unsafe extern "C-unwind" fn runtime_connect_socket<T: NetworkRuntimeService>(
    p: *const c_void,
    host: *const u8,
    host_len: usize,
    port: *const u8,
    port_len: usize,
    use_tls: bool,
    ignore_ssl_cert: bool,
    out_handle: *mut MaybeUninit<NetworkSocketHandle>,
    out: *mut c_void,
    error: IoErrorSink,
) -> bool {
    let runtime = &*(p as *const T);
    match runtime.connect_socket(
        text(host, host_len),
        text(port, port_len),
        use_tls,
        ignore_ssl_cert,
    ) {
        Ok(handle) => {
            (*out_handle).write(handle);
            true
        }
        Err(err) => {
            emit_io_error(out, error, &err);
            false
        }
    }
}

/// The callbacks are compiled with `T`, by the compiler that owns the runtime.
impl<T: NetworkRuntimeService> From<Arc<T>> for NetworkRuntimeHandle {
    fn from(runtime: Arc<T>) -> Self {
        Self {
            context: Arc::into_raw(runtime) as *const c_void,
            retain: runtime_retain::<T>,
            release: runtime_release::<T>,
            request: runtime_request::<T>,
            receive: runtime_receive::<T>,
            check_url: runtime_check_url::<T>,
            start_http_server: runtime_start_http_server::<T>,
            connect_socket: runtime_connect_socket::<T>,
        }
    }
}

impl Clone for NetworkRuntimeHandle {
    fn clone(&self) -> Self {
        // Every field is named, so a new one cannot be left out of the copy.
        let Self {
            context,
            retain,
            release,
            request,
            receive,
            check_url,
            start_http_server,
            connect_socket,
        } = self;
        unsafe {
            (retain)(*context);
        }
        Self {
            context: *context,
            retain: *retain,
            release: *release,
            request: *request,
            receive: *receive,
            check_url: *check_url,
            start_http_server: *start_http_server,
            connect_socket: *connect_socket,
        }
    }
}

impl Drop for NetworkRuntimeHandle {
    fn drop(&mut self) {
        unsafe {
            (self.release)(self.context);
        }
    }
}

impl NetworkRuntimeHandle {
    fn start(&self, ws: bool, id: LiveId, request: HttpRequest) -> Result<(), String> {
        let headers = header_views(&request.headers);
        let view = NetworkRequestView {
            metadata_id: request.metadata_id,
            url: &request.url,
            method: request.method.as_str(),
            headers: &headers,
            ignore_ssl_cert: request.ignore_ssl_cert,
            is_streaming: request.is_streaming,
            max_response_body_bytes: request.max_response_body_bytes,
            has_body: request.body.is_some(),
            body: request.body.as_deref().unwrap_or_default(),
            websocket_transport: match request.websocket_transport {
                WebSocketTransport::Auto => 0,
                WebSocketTransport::PlainTcp => 1,
                WebSocketTransport::Platform => 2,
            },
        };
        let mut message = String::new();
        if unsafe {
            (self.request)(
                self.context,
                ws,
                id,
                &view,
                &mut message as *mut String as *mut c_void,
                string_sink,
            )
        } {
            Ok(())
        } else {
            Err(message)
        }
    }

    pub fn http_start(&self, id: LiveId, request: HttpRequest) -> Result<(), String> {
        self.start(false, id, request)
    }
    pub fn ws_open(&self, id: LiveId, request: HttpRequest) -> Result<(), String> {
        self.start(true, id, request)
    }

    pub fn try_recv(&self) -> Option<NetworkResponse> {
        unsafe extern "C-unwind" fn receive(out: *mut c_void, view: &NetworkResponseView<'_>) {
            *(out as *mut Option<NetworkResponse>) = Some(view.to_owned());
        }
        let mut response = None;
        unsafe {
            (self.receive)(
                self.context,
                &mut response as *mut Option<NetworkResponse> as *mut c_void,
                receive,
            );
        }
        response
    }

    /// May `site` reach `url` (the runtime's local-network rule)?
    pub fn check_url(&self, site: &str, url: &str) -> Result<(), String> {
        let mut message = String::new();
        if unsafe {
            (self.check_url)(
                self.context,
                site.as_ptr(),
                site.len(),
                url.as_ptr(),
                url.len(),
                &mut message as *mut String as *mut c_void,
                string_sink,
            )
        } {
            Ok(())
        } else {
            Err(message)
        }
    }

    pub fn start_http_server(
        &self,
        listen_address: &str,
        post_max_size: u64,
    ) -> Result<NetworkHttpServerHandle, String> {
        let mut handle = MaybeUninit::<NetworkHttpServerHandle>::uninit();
        let mut message = String::new();
        if unsafe {
            (self.start_http_server)(
                self.context,
                listen_address.as_ptr(),
                listen_address.len(),
                post_max_size,
                &mut handle,
                &mut message as *mut String as *mut c_void,
                string_sink,
            )
        } {
            // The callback writes the handle on every `true` return.
            Ok(unsafe { handle.assume_init() })
        } else {
            Err(message)
        }
    }

    pub fn connect_socket(
        &self,
        host: &str,
        port: &str,
        use_tls: bool,
        ignore_ssl_cert: bool,
    ) -> std::io::Result<NetworkSocketHandle> {
        let mut handle = MaybeUninit::<NetworkSocketHandle>::uninit();
        let mut error: Option<io::Error> = None;
        if unsafe {
            (self.connect_socket)(
                self.context,
                host.as_ptr(),
                host.len(),
                port.as_ptr(),
                port.len(),
                use_tls,
                ignore_ssl_cert,
                &mut handle,
                &mut error as *mut Option<io::Error> as *mut c_void,
                io_error_sink,
            )
        } {
            // The callback writes the handle on every `true` return.
            Ok(unsafe { handle.assume_init() })
        } else {
            Err(taken_io_error(error))
        }
    }
}

/// Owns one socket of the runtime's compiler: the callbacks read, write and
/// free it there. Neither Copy nor Clone; dropping the handle drops the socket.
#[repr(C)]
pub struct NetworkSocketHandle {
    context: *mut c_void,
    drop_fn: unsafe extern "C-unwind" fn(*mut c_void),
    read_fn: unsafe extern "C-unwind" fn(
        *mut c_void,
        *mut u8,
        usize,
        *mut usize,
        *mut c_void,
        IoErrorSink,
    ) -> bool,
    write_fn: unsafe extern "C-unwind" fn(
        *mut c_void,
        *const u8,
        usize,
        *mut usize,
        *mut c_void,
        IoErrorSink,
    ) -> bool,
    flush_fn: unsafe extern "C-unwind" fn(*mut c_void, *mut c_void, IoErrorSink) -> bool,
    into_tls_fn: unsafe extern "C-unwind" fn(
        *mut c_void,
        *const u8,
        usize,
        bool,
        *mut *mut c_void,
        *mut c_void,
        IoErrorSink,
    ) -> bool,
    set_timeout_fn: unsafe extern "C-unwind" fn(
        *mut c_void,
        bool, /* is_write */
        bool, /* has_timeout */
        u64,  /* secs */
        u32,  /* nanos */
        *mut c_void,
        IoErrorSink,
    ) -> bool,
    shutdown_fn: unsafe extern "C-unwind" fn(*mut c_void),
}
// The socket is `Send` (a `NetworkSocket` bound) and the handle is its only owner.
unsafe impl Send for NetworkSocketHandle {}

unsafe extern "C-unwind" fn socket_drop<S: NetworkSocket>(p: *mut c_void) {
    drop(Box::from_raw(p as *mut S));
}

unsafe extern "C-unwind" fn socket_read<S: NetworkSocket>(
    p: *mut c_void,
    buf: *mut u8,
    len: usize,
    read: *mut usize,
    out: *mut c_void,
    error: IoErrorSink,
) -> bool {
    match (&mut *(p as *mut S)).read(std::slice::from_raw_parts_mut(buf, len)) {
        Ok(n) => {
            *read = n;
            true
        }
        Err(err) => {
            emit_io_error(out, error, &err);
            false
        }
    }
}

unsafe extern "C-unwind" fn socket_write<S: NetworkSocket>(
    p: *mut c_void,
    buf: *const u8,
    len: usize,
    written: *mut usize,
    out: *mut c_void,
    error: IoErrorSink,
) -> bool {
    match (&mut *(p as *mut S)).write(std::slice::from_raw_parts(buf, len)) {
        Ok(n) => {
            *written = n;
            true
        }
        Err(err) => {
            emit_io_error(out, error, &err);
            false
        }
    }
}

unsafe extern "C-unwind" fn socket_flush<S: NetworkSocket>(
    p: *mut c_void,
    out: *mut c_void,
    error: IoErrorSink,
) -> bool {
    match (&mut *(p as *mut S)).flush() {
        Ok(()) => true,
        Err(err) => {
            emit_io_error(out, error, &err);
            false
        }
    }
}

/// Takes the socket whatever the outcome: on `true` the upgraded socket is in
/// `new_context`, on `false` (or an unwind) the socket is gone.
unsafe extern "C-unwind" fn socket_into_tls<S: NetworkSocket>(
    p: *mut c_void,
    host: *const u8,
    host_len: usize,
    ignore_ssl_cert: bool,
    new_context: *mut *mut c_void,
    out: *mut c_void,
    error: IoErrorSink,
) -> bool {
    let socket = *Box::from_raw(p as *mut S);
    match socket.into_tls(text(host, host_len), ignore_ssl_cert) {
        Ok(socket) => {
            *new_context = Box::into_raw(Box::new(socket)) as *mut c_void;
            true
        }
        Err(err) => {
            emit_io_error(out, error, &err);
            false
        }
    }
}

unsafe extern "C-unwind" fn socket_set_timeout<S: NetworkSocket>(
    p: *mut c_void,
    is_write: bool,
    has_timeout: bool,
    secs: u64,
    nanos: u32,
    out: *mut c_void,
    error: IoErrorSink,
) -> bool {
    let socket = &*(p as *const S);
    let timeout = has_timeout.then(|| Duration::new(secs, nanos));
    let result = if is_write {
        socket.set_write_timeout(timeout)
    } else {
        socket.set_read_timeout(timeout)
    };
    match result {
        Ok(()) => true,
        Err(err) => {
            emit_io_error(out, error, &err);
            false
        }
    }
}

unsafe extern "C-unwind" fn socket_shutdown<S: NetworkSocket>(p: *mut c_void) {
    (&mut *(p as *mut S)).shutdown();
}

impl NetworkSocketHandle {
    /// The callbacks are compiled with `S`, by the compiler that owns the socket.
    pub fn new<S: NetworkSocket>(socket: S) -> Self {
        Self {
            context: Box::into_raw(Box::new(socket)) as *mut c_void,
            drop_fn: socket_drop::<S>,
            read_fn: socket_read::<S>,
            write_fn: socket_write::<S>,
            flush_fn: socket_flush::<S>,
            into_tls_fn: socket_into_tls::<S>,
            set_timeout_fn: socket_set_timeout::<S>,
            shutdown_fn: socket_shutdown::<S>,
        }
    }

    pub fn into_tls(self, host: &str, ignore_ssl_cert: bool) -> std::io::Result<Self> {
        // The callback takes the socket, so this handle must not free it again.
        let this = ManuallyDrop::new(self);
        let mut context = std::ptr::null_mut();
        let mut error: Option<io::Error> = None;
        if unsafe {
            (this.into_tls_fn)(
                this.context,
                host.as_ptr(),
                host.len(),
                ignore_ssl_cert,
                &mut context,
                &mut error as *mut Option<io::Error> as *mut c_void,
                io_error_sink,
            )
        } {
            Ok(Self {
                context,
                drop_fn: this.drop_fn,
                read_fn: this.read_fn,
                write_fn: this.write_fn,
                flush_fn: this.flush_fn,
                into_tls_fn: this.into_tls_fn,
                set_timeout_fn: this.set_timeout_fn,
                shutdown_fn: this.shutdown_fn,
            })
        } else {
            Err(taken_io_error(error))
        }
    }

    fn set_timeout(&self, is_write: bool, timeout: Option<Duration>) -> io::Result<()> {
        let mut error: Option<io::Error> = None;
        if unsafe {
            (self.set_timeout_fn)(
                self.context,
                is_write,
                timeout.is_some(),
                timeout.map_or(0, |t| t.as_secs()),
                timeout.map_or(0, |t| t.subsec_nanos()),
                &mut error as *mut Option<io::Error> as *mut c_void,
                io_error_sink,
            )
        } {
            Ok(())
        } else {
            Err(taken_io_error(error))
        }
    }

    pub fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> std::io::Result<()> {
        self.set_timeout(false, timeout)
    }

    pub fn set_write_timeout(&self, timeout: Option<std::time::Duration>) -> std::io::Result<()> {
        self.set_timeout(true, timeout)
    }

    pub fn shutdown(&mut self) {
        unsafe { (self.shutdown_fn)(self.context) }
    }
}

impl Drop for NetworkSocketHandle {
    fn drop(&mut self) {
        unsafe { (self.drop_fn)(self.context) }
    }
}

impl io::Read for NetworkSocketHandle {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut read = 0;
        let mut error: Option<io::Error> = None;
        if unsafe {
            (self.read_fn)(
                self.context,
                buf.as_mut_ptr(),
                buf.len(),
                &mut read,
                &mut error as *mut Option<io::Error> as *mut c_void,
                io_error_sink,
            )
        } {
            Ok(read)
        } else {
            Err(taken_io_error(error))
        }
    }
}

impl io::Write for NetworkSocketHandle {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut written = 0;
        let mut error: Option<io::Error> = None;
        if unsafe {
            (self.write_fn)(
                self.context,
                buf.as_ptr(),
                buf.len(),
                &mut written,
                &mut error as *mut Option<io::Error> as *mut c_void,
                io_error_sink,
            )
        } {
            Ok(written)
        } else {
            Err(taken_io_error(error))
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut error: Option<io::Error> = None;
        if unsafe {
            (self.flush_fn)(
                self.context,
                &mut error as *mut Option<io::Error> as *mut c_void,
                io_error_sink,
            )
        } {
            Ok(())
        } else {
            Err(taken_io_error(error))
        }
    }
}

/// Scalar fields of server headers. Lines are supplied separately by their
/// owner, so no slice of Rust Strings crosses a compiler boundary.
#[repr(C)]
pub struct HttpServerHeadersView<'a> {
    pub addr_text: &'a str,
    pub verb: &'a str,
    pub path: &'a str,
    pub path_no_slash: &'a str,
    pub has_search: bool,
    pub search: &'a str,
    pub has_content_length: bool,
    pub content_length: u64,
    pub has_accept_encoding: bool,
    pub accept_encoding: &'a str,
    pub has_sec_websocket_key: bool,
    pub sec_websocket_key: &'a str,
}

/// Owns one global-allocator byte allocation. Fields are private and the value
/// is neither Copy nor Clone: moving transfers ownership, dropping frees it.
#[repr(C)]
pub struct NetworkOwnedBytes {
    ptr: *mut u8,
    len: usize,
    capacity: usize,
}
impl NetworkOwnedBytes {
    #[inline]
    fn new(bytes: Vec<u8>) -> Self {
        let mut bytes = std::mem::ManuallyDrop::new(bytes);
        Self {
            ptr: bytes.as_mut_ptr(),
            len: bytes.len(),
            capacity: bytes.capacity(),
        }
    }
    #[inline]
    fn into_vec(self) -> Vec<u8> {
        let this = std::mem::ManuallyDrop::new(self);
        // Both sides use the process global allocator (as for VM byte buffers).
        unsafe { Vec::from_raw_parts(this.ptr, this.len, this.capacity) }
    }
}
impl Drop for NetworkOwnedBytes {
    fn drop(&mut self) {
        unsafe { drop(Vec::from_raw_parts(self.ptr, self.len, self.capacity)) }
    }
}

/// Transfer of a byte-backed server response without passing String/Vec layouts.
/// The private header allocation always contains UTF-8, established by `new`.
/// If a receiver does not consume this value, its fields free both allocations.
#[repr(C)]
pub struct HttpServerResponseBuffers {
    header: NetworkOwnedBytes,
    body: NetworkOwnedBytes,
}
impl HttpServerResponseBuffers {
    #[inline]
    pub fn new(header: String, body: Vec<u8>) -> Self {
        Self {
            header: NetworkOwnedBytes::new(header.into_bytes()),
            body: NetworkOwnedBytes::new(body),
        }
    }
    /// The header and body, each moved out once.
    #[inline]
    pub fn into_parts(self) -> (String, Vec<u8>) {
        let Self { header, body } = self;
        // Only a String can initialize the private header; ownership moves once.
        let header = unsafe { String::from_utf8_unchecked(header.into_vec()) };
        (header, body.into_vec())
    }
}

/// Answers one HTTP request of a server on the other side: `send` hands the
/// response over, a drop without it leaves the request unanswered.
#[repr(C)]
pub struct NetworkHttpReplyHandle {
    context: *mut c_void,
    send_fn: unsafe extern "C-unwind" fn(*mut c_void, HttpServerResponseBuffers),
    drop_fn: unsafe extern "C-unwind" fn(*mut c_void),
}
// The closure is `Send` (a bound of `new`) and the handle is its only owner.
unsafe impl Send for NetworkHttpReplyHandle {}

impl NetworkHttpReplyHandle {
    pub fn new<F: FnOnce(HttpServerResponseBuffers) + Send + 'static>(send: F) -> Self {
        unsafe extern "C-unwind" fn send_shim<F: FnOnce(HttpServerResponseBuffers)>(
            p: *mut c_void,
            response: HttpServerResponseBuffers,
        ) {
            (*Box::from_raw(p as *mut F))(response);
        }
        unsafe extern "C-unwind" fn drop_shim<F>(p: *mut c_void) {
            drop(Box::from_raw(p as *mut F));
        }
        Self {
            context: Box::into_raw(Box::new(send)) as *mut c_void,
            send_fn: send_shim::<F>,
            drop_fn: drop_shim::<F>,
        }
    }

    pub fn send(self, response: HttpServerResponseBuffers) {
        // The callback takes the closure, so this handle must not free it again.
        let this = ManuallyDrop::new(self);
        unsafe { (this.send_fn)(this.context, response) }
    }
}

impl Drop for NetworkHttpReplyHandle {
    fn drop(&mut self) {
        unsafe { (self.drop_fn)(self.context) }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerWsSendKind {
    Binary = 0,
    Text = 1,
    Close = 2,
}

/// Sends on one upgraded connection of a server on the other side.
#[repr(C)]
pub struct NetworkServerWsHandle {
    context: *mut c_void,
    send_fn: unsafe extern "C-unwind" fn(*mut c_void, ServerWsSendKind, *const u8, usize) -> bool,
    drop_fn: unsafe extern "C-unwind" fn(*mut c_void),
}
// The closure is `Send` (a bound of `new`) and the handle is its only owner.
unsafe impl Send for NetworkServerWsHandle {}

impl NetworkServerWsHandle {
    /// `send` gets the kind and its bytes (UTF-8 for `Text`, none for `Close`)
    /// and says whether the connection took them.
    pub fn new<F: FnMut(ServerWsSendKind, &[u8]) -> bool + Send + 'static>(send: F) -> Self {
        unsafe extern "C-unwind" fn send_shim<F: FnMut(ServerWsSendKind, &[u8]) -> bool>(
            p: *mut c_void,
            kind: ServerWsSendKind,
            bytes: *const u8,
            len: usize,
        ) -> bool {
            (*(p as *mut F))(kind, std::slice::from_raw_parts(bytes, len))
        }
        unsafe extern "C-unwind" fn drop_shim<F>(p: *mut c_void) {
            drop(Box::from_raw(p as *mut F));
        }
        Self {
            context: Box::into_raw(Box::new(send)) as *mut c_void,
            send_fn: send_shim::<F>,
            drop_fn: drop_shim::<F>,
        }
    }

    fn send(&mut self, kind: ServerWsSendKind, bytes: &[u8]) -> bool {
        unsafe { (self.send_fn)(self.context, kind, bytes.as_ptr(), bytes.len()) }
    }

    pub fn send_binary(&mut self, bytes: &[u8]) -> bool {
        self.send(ServerWsSendKind::Binary, bytes)
    }

    pub fn send_text(&mut self, text: &str) -> bool {
        self.send(ServerWsSendKind::Text, text.as_bytes())
    }

    pub fn close(&mut self) -> bool {
        self.send(ServerWsSendKind::Close, &[])
    }
}

impl Drop for NetworkServerWsHandle {
    fn drop(&mut self) {
        unsafe { (self.drop_fn)(self.context) }
    }
}

/// A server request's headers as their receiver owns them.
#[derive(Clone, Debug)]
pub struct NetworkHttpServerHeaders {
    pub addr_text: String,
    pub lines: Vec<String>,
    pub verb: String,
    pub path: String,
    pub path_no_slash: String,
    pub search: Option<String>,
    pub content_length: Option<u64>,
    pub accept_encoding: Option<String>,
    pub sec_websocket_key: Option<String>,
}

impl NetworkHttpServerHeaders {
    #[inline]
    pub fn view(&self) -> HttpServerHeadersView<'_> {
        HttpServerHeadersView {
            addr_text: &self.addr_text,
            verb: &self.verb,
            path: &self.path,
            path_no_slash: &self.path_no_slash,
            has_search: self.search.is_some(),
            search: self.search.as_deref().unwrap_or_default(),
            has_content_length: self.content_length.is_some(),
            content_length: self.content_length.unwrap_or_default(),
            has_accept_encoding: self.accept_encoding.is_some(),
            accept_encoding: self.accept_encoding.as_deref().unwrap_or_default(),
            has_sec_websocket_key: self.sec_websocket_key.is_some(),
            sec_websocket_key: self.sec_websocket_key.as_deref().unwrap_or_default(),
        }
    }
}

pub enum NetworkHttpServerEvent {
    ConnectWebSocket {
        web_socket_id: u64,
        headers: NetworkHttpServerHeaders,
        sender: NetworkServerWsHandle,
    },
    DisconnectWebSocket {
        web_socket_id: u64,
    },
    BinaryMessage {
        web_socket_id: u64,
        data: Vec<u8>,
    },
    TextMessage {
        web_socket_id: u64,
        string: String,
    },
    Get {
        headers: NetworkHttpServerHeaders,
        reply: NetworkHttpReplyHandle,
    },
    Post {
        headers: NetworkHttpServerHeaders,
        body: Vec<u8>,
        reply: NetworkHttpReplyHandle,
    },
}

#[repr(u8)]
#[derive(Clone, Copy)]
enum NetworkHttpServerEventKind {
    ConnectWebSocket,
    DisconnectWebSocket,
    BinaryMessage,
    TextMessage,
    Get,
    Post,
}

#[repr(C)]
struct NetworkLineView<'a> {
    text: &'a str,
}

/// One server event, lent for the length of a callback. The header fields are
/// borrowed and copied by the receiver; what is owned (`reply`, `sender`,
/// `bytes`: a message, a text or a POST body) sits in slots the receiver moves
/// out of, null where the kind has none. The receiver sets `taken` once it
/// has moved every slot of the kind out; until then they stay the sender's.
#[repr(C)]
struct NetworkHttpServerEventView<'a> {
    kind: NetworkHttpServerEventKind,
    web_socket_id: u64,
    headers: HttpServerHeadersView<'a>,
    lines: &'a [NetworkLineView<'a>],
    reply: *mut ManuallyDrop<NetworkHttpReplyHandle>,
    sender: *mut ManuallyDrop<NetworkServerWsHandle>,
    bytes: *mut ManuallyDrop<NetworkOwnedBytes>,
    taken: *mut bool,
}

/// The owned parts of an event while its view is out. Dropped without `taken`
/// (the receiver returned early or unwound), it frees each part; with it, the
/// receiver owns them. Either way each part is dropped exactly once.
struct EventTransfer {
    reply: Option<ManuallyDrop<NetworkHttpReplyHandle>>,
    sender: Option<ManuallyDrop<NetworkServerWsHandle>>,
    bytes: Option<ManuallyDrop<NetworkOwnedBytes>>,
    taken: bool,
}

impl Drop for EventTransfer {
    fn drop(&mut self) {
        if self.taken {
            return;
        }
        unsafe {
            if let Some(reply) = &mut self.reply {
                ManuallyDrop::drop(reply);
            }
            if let Some(sender) = &mut self.sender {
                ManuallyDrop::drop(sender);
            }
            if let Some(bytes) = &mut self.bytes {
                ManuallyDrop::drop(bytes);
            }
        }
    }
}

fn slot<T>(slot: &mut Option<ManuallyDrop<T>>) -> *mut ManuallyDrop<T> {
    slot.as_mut()
        .map_or(std::ptr::null_mut(), |slot| slot as *mut ManuallyDrop<T>)
}

impl NetworkHttpServerEventView<'_> {
    fn owned_headers(&self) -> NetworkHttpServerHeaders {
        let h = &self.headers;
        NetworkHttpServerHeaders {
            addr_text: h.addr_text.to_owned(),
            lines: self.lines.iter().map(|line| line.text.to_owned()).collect(),
            verb: h.verb.to_owned(),
            path: h.path.to_owned(),
            path_no_slash: h.path_no_slash.to_owned(),
            search: h.has_search.then(|| h.search.to_owned()),
            content_length: h.has_content_length.then_some(h.content_length),
            accept_encoding: h.has_accept_encoding.then(|| h.accept_encoding.to_owned()),
            sec_websocket_key: h
                .has_sec_websocket_key
                .then(|| h.sec_websocket_key.to_owned()),
        }
    }

    /// Everything that can allocate (and so unwind) runs before the first slot
    /// is moved out; from there to `taken` nothing can fail, so the slots change
    /// owner together.
    unsafe fn to_owned(&self) -> NetworkHttpServerEvent {
        use NetworkHttpServerEvent as E;
        use NetworkHttpServerEventKind as K;
        let web_socket_id = self.web_socket_id;
        let headers = match self.kind {
            K::ConnectWebSocket | K::Get | K::Post => Some(self.owned_headers()),
            K::DisconnectWebSocket | K::BinaryMessage | K::TextMessage => None,
        };
        // Called first in its arm, and only by a kind that built them above.
        let headers = move || headers.expect("event kind carries headers");
        let bytes = || ManuallyDrop::into_inner(self.bytes.read()).into_vec();
        let reply = || ManuallyDrop::into_inner(self.reply.read());
        let event = match self.kind {
            K::ConnectWebSocket => E::ConnectWebSocket {
                web_socket_id,
                headers: headers(),
                sender: ManuallyDrop::into_inner(self.sender.read()),
            },
            K::DisconnectWebSocket => E::DisconnectWebSocket { web_socket_id },
            K::BinaryMessage => E::BinaryMessage {
                web_socket_id,
                data: bytes(),
            },
            // The sender made these bytes from a String.
            K::TextMessage => E::TextMessage {
                web_socket_id,
                string: String::from_utf8_unchecked(bytes()),
            },
            K::Get => E::Get {
                headers: headers(),
                reply: reply(),
            },
            K::Post => E::Post {
                headers: headers(),
                body: bytes(),
                reply: reply(),
            },
        };
        *self.taken = true;
        event
    }
}

/// Owns one running HTTP server of the runtime's compiler; dropping the handle
/// drops (and so stops) the server there.
#[repr(C)]
pub struct NetworkHttpServerHandle {
    context: *mut c_void,
    drop_fn: unsafe extern "C-unwind" fn(*mut c_void),
    try_recv_fn: unsafe extern "C-unwind" fn(*mut c_void, *mut c_void, HttpServerEventSink) -> bool,
    local_addr_fn: unsafe extern "C-unwind" fn(*mut c_void, *mut c_void, ErrorSink) -> bool,
}

unsafe extern "C-unwind" fn http_server_drop<S: NetworkHttpServer>(p: *mut c_void) {
    drop(Box::from_raw(p as *mut S));
}

unsafe extern "C-unwind" fn try_recv_shim<S: NetworkHttpServer>(
    p: *mut c_void,
    out: *mut c_void,
    sink: HttpServerEventSink,
) -> bool {
    use NetworkHttpServerEvent as E;
    use NetworkHttpServerEventKind as K;
    let Some(event) = (&*(p as *const S)).try_recv() else {
        return false;
    };
    let (kind, web_socket_id, headers, reply, sender, bytes) = match event {
        E::ConnectWebSocket {
            web_socket_id,
            headers,
            sender,
        } => (
            K::ConnectWebSocket,
            web_socket_id,
            Some(headers),
            None,
            Some(sender),
            None,
        ),
        E::DisconnectWebSocket { web_socket_id } => {
            (K::DisconnectWebSocket, web_socket_id, None, None, None, None)
        }
        E::BinaryMessage {
            web_socket_id,
            data,
        } => (K::BinaryMessage, web_socket_id, None, None, None, Some(data)),
        E::TextMessage {
            web_socket_id,
            string,
        } => (
            K::TextMessage,
            web_socket_id,
            None,
            None,
            None,
            Some(string.into_bytes()),
        ),
        E::Get { headers, reply } => (K::Get, 0, Some(headers), Some(reply), None, None),
        E::Post {
            headers,
            body,
            reply,
        } => (K::Post, 0, Some(headers), Some(reply), None, Some(body)),
    };
    // From here the guard owns the parts: an unwind below frees each once.
    let mut transfer = EventTransfer {
        reply: reply.map(ManuallyDrop::new),
        sender: sender.map(ManuallyDrop::new),
        bytes: bytes.map(|bytes| ManuallyDrop::new(NetworkOwnedBytes::new(bytes))),
        taken: false,
    };
    let lines: Vec<NetworkLineView<'_>> = headers
        .iter()
        .flat_map(|headers| &headers.lines)
        .map(|line| NetworkLineView { text: line })
        .collect();
    let view = NetworkHttpServerEventView {
        kind,
        web_socket_id,
        headers: match &headers {
            Some(headers) => headers.view(),
            None => HttpServerHeadersView {
                addr_text: "",
                verb: "",
                path: "",
                path_no_slash: "",
                has_search: false,
                search: "",
                has_content_length: false,
                content_length: 0,
                has_accept_encoding: false,
                accept_encoding: "",
                has_sec_websocket_key: false,
                sec_websocket_key: "",
            },
        },
        lines: &lines,
        reply: slot(&mut transfer.reply),
        sender: slot(&mut transfer.sender),
        bytes: slot(&mut transfer.bytes),
        taken: &mut transfer.taken,
    };
    sink(out, &view);
    true
}

unsafe extern "C-unwind" fn http_server_local_addr<S: NetworkHttpServer>(
    p: *mut c_void,
    out: *mut c_void,
    sink: ErrorSink,
) -> bool {
    match (&*(p as *const S)).local_addr() {
        Some(addr) => {
            sink(out, addr.as_ptr(), addr.len());
            true
        }
        None => false,
    }
}

impl NetworkHttpServerHandle {
    /// The callbacks are compiled with `S`, by the compiler that owns the server.
    pub fn new<S: NetworkHttpServer>(server: S) -> Self {
        Self {
            context: Box::into_raw(Box::new(server)) as *mut c_void,
            drop_fn: http_server_drop::<S>,
            try_recv_fn: try_recv_shim::<S>,
            local_addr_fn: http_server_local_addr::<S>,
        }
    }

    pub fn try_recv(&self) -> Option<NetworkHttpServerEvent> {
        unsafe extern "C-unwind" fn receive(
            out: *mut c_void,
            view: &NetworkHttpServerEventView<'_>,
        ) {
            let event = view.to_owned();
            *(out as *mut Option<NetworkHttpServerEvent>) = Some(event);
        }
        let mut event = None;
        unsafe {
            (self.try_recv_fn)(
                self.context,
                &mut event as *mut Option<NetworkHttpServerEvent> as *mut c_void,
                receive,
            );
        }
        event
    }

    /// The listener's bound address (its port too when it asked for port zero).
    pub fn local_addr(&self) -> Option<String> {
        let mut addr = String::new();
        unsafe {
            (self.local_addr_fn)(
                self.context,
                &mut addr as *mut String as *mut c_void,
                string_sink,
            )
        }
        .then_some(addr)
    }
}

impl Drop for NetworkHttpServerHandle {
    fn drop(&mut self) {
        unsafe { (self.drop_fn)(self.context) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    struct TestSocket {
        reads: Vec<io::Result<Vec<u8>>>,
        log: Arc<Mutex<Vec<String>>>,
        drops: Arc<AtomicUsize>,
    }

    impl Read for TestSocket {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let bytes = self.reads.remove(0)?;
            buf[..bytes.len()].copy_from_slice(&bytes);
            Ok(bytes.len())
        }
    }

    impl Write for TestSocket {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.log
                .lock()
                .unwrap()
                .push(format!("write {}", String::from_utf8_lossy(buf)));
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "flush refused"))
        }
    }

    impl NetworkSocket for TestSocket {
        fn into_tls(mut self, host: &str, ignore_ssl_cert: bool) -> io::Result<Self> {
            if host == "refuse" {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "bad handshake"));
            }
            self.log
                .lock()
                .unwrap()
                .push(format!("tls {host} {ignore_ssl_cert}"));
            self.reads = vec![Ok(b"secure".to_vec())];
            Ok(self)
        }
        fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.log.lock().unwrap().push(format!("read timeout {timeout:?}"));
            Ok(())
        }
        fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
            self.log.lock().unwrap().push(format!("write timeout {timeout:?}"));
            Ok(())
        }
        fn shutdown(&mut self) {
            self.log.lock().unwrap().push("shutdown".to_string());
        }
    }

    impl Drop for TestSocket {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn io_error_kind_roundtrip_preserves_would_block_and_timeout() {
        for (code, kind) in IoErrorKindCode::ALL {
            assert_eq!(code as usize, IoErrorKindCode::from_kind(kind) as usize, "table order {kind:?}");
            assert_eq!(IoErrorKindCode::from_u8(code as u8).to_kind(), kind, "code {code:?}");
        }
        assert_eq!(IoErrorKindCode::from_u8(200).to_kind(), io::ErrorKind::Other, "unknown code");

        let log = Arc::new(Mutex::new(Vec::new()));
        let drops = Arc::new(AtomicUsize::new(0));
        let socket = |reads| TestSocket {
            reads,
            log: log.clone(),
            drops: drops.clone(),
        };
        let mut handle = NetworkSocketHandle::new(socket(vec![
            Err(io::Error::new(io::ErrorKind::WouldBlock, "no data yet")),
            Err(io::Error::new(io::ErrorKind::TimedOut, "read timed out")),
            Err(io::Error::new(io::ErrorKind::Interrupted, "signal")),
            Ok(b"plain".to_vec()),
        ]));
        let mut buf = [0u8; 16];
        for (kind, message) in [
            (io::ErrorKind::WouldBlock, "no data yet"),
            (io::ErrorKind::TimedOut, "read timed out"),
            (io::ErrorKind::Interrupted, "signal"),
        ] {
            let err = handle.read(&mut buf).unwrap_err();
            assert_eq!(err.kind(), kind, "read error kind");
            assert_eq!(err.to_string(), message, "read error message");
        }
        assert_eq!(handle.read(&mut buf).unwrap(), 5);
        assert_eq!(&buf[..5], b"plain", "read bytes");
        assert_eq!(handle.write(b"hi").unwrap(), 2);
        assert_eq!(handle.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe, "flush error kind");
        handle.set_read_timeout(Some(Duration::new(1, 500))).unwrap();
        handle.set_write_timeout(None).unwrap();

        let mut handle = handle.into_tls("example.com", true).unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 0, "an upgrade keeps the socket");
        assert_eq!(handle.read(&mut buf).unwrap(), 6);
        assert_eq!(&buf[..6], b"secure", "reads come from the upgraded socket");
        handle.shutdown();
        let err = handle.into_tls("refuse", false).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "upgrade error kind");
        assert_eq!(drops.load(Ordering::SeqCst), 1, "a refused upgrade drops the socket once");
        drop(NetworkSocketHandle::new(socket(Vec::new())));
        assert_eq!(drops.load(Ordering::SeqCst), 2, "a dropped handle drops its socket once");
        assert_eq!(
            *log.lock().unwrap(),
            [
                "write hi",
                "read timeout Some(1.0000005s)",
                "write timeout None",
                "tls example.com true",
                "shutdown",
            ]
        );
    }

    struct TestService;
    impl NetworkRuntimeService for TestService {
        fn http_start(&self, _id: LiveId, _request: HttpRequest) -> Result<(), NetworkError> {
            Err(NetworkError::Unsupported("test"))
        }
        fn ws_open(&self, _id: LiveId, _request: HttpRequest) -> Result<(), NetworkError> {
            Ok(())
        }
        fn try_recv(&self) -> Option<NetworkResponse> {
            None
        }
    }

    struct Counted(Arc<AtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct TestServer {
        events: Mutex<Vec<NetworkHttpServerEvent>>,
    }
    impl NetworkHttpServer for TestServer {
        fn try_recv(&self) -> Option<NetworkHttpServerEvent> {
            let mut events = self.events.lock().unwrap();
            (!events.is_empty()).then(|| events.remove(0))
        }
        fn local_addr(&self) -> Option<String> {
            Some("127.0.0.1:8080".to_string())
        }
    }

    #[test]
    fn runtime_handle_defaults_and_http_server_events_move_each_part_once() {
        let handle: NetworkRuntimeHandle = Arc::new(TestService).into();
        let handle = handle.clone();
        let request = || HttpRequest::new("https://example.com".to_string(), HttpMethod::GET);
        assert_eq!(
            handle.http_start(LiveId(1), request()).unwrap_err(),
            "unsupported network backend: test"
        );
        handle.ws_open(LiveId(2), request()).unwrap();
        assert!(handle.try_recv().is_none());
        handle.check_url("site", "https://example.com").unwrap();
        assert!(handle.start_http_server("127.0.0.1:0", 1).is_err(), "default http server");
        let err = handle.connect_socket("host", "1", false, false).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "default socket");

        let headers = NetworkHttpServerHeaders {
            addr_text: "127.0.0.1:1".to_string(),
            lines: vec!["POST /a?b HTTP/1.1".to_string(), "Host: x".to_string()],
            verb: "POST".to_string(),
            path: "/a".to_string(),
            path_no_slash: "a".to_string(),
            search: Some("b".to_string()),
            content_length: Some(4),
            accept_encoding: None,
            sec_websocket_key: Some("key".to_string()),
        };
        let drops = Arc::new(AtomicUsize::new(0));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let reply = || {
            let (counted, sent) = (Counted(drops.clone()), sent.clone());
            NetworkHttpReplyHandle::new(move |response: HttpServerResponseBuffers| {
                let _counted = counted;
                sent.lock().unwrap().push(response.into_parts());
            })
        };
        let ws = {
            let (counted, sent) = (Counted(drops.clone()), sent.clone());
            NetworkServerWsHandle::new(move |kind, bytes: &[u8]| {
                let _counted = &counted;
                sent.lock().unwrap().push((format!("{kind:?}"), bytes.to_vec()));
                kind != ServerWsSendKind::Close
            })
        };
        let server = NetworkHttpServerHandle::new(TestServer {
            events: Mutex::new(vec![
                NetworkHttpServerEvent::Get { headers: headers.clone(), reply: reply() },
                NetworkHttpServerEvent::Post { headers: headers.clone(), body: b"body".to_vec(), reply: reply() },
                NetworkHttpServerEvent::ConnectWebSocket { web_socket_id: 7, headers: headers.clone(), sender: ws },
                NetworkHttpServerEvent::BinaryMessage { web_socket_id: 7, data: vec![1, 2] },
                NetworkHttpServerEvent::TextMessage { web_socket_id: 7, string: "text".to_string() },
                NetworkHttpServerEvent::DisconnectWebSocket { web_socket_id: 7 },
                // Never received: the server's drop frees it.
                NetworkHttpServerEvent::Get { headers: headers.clone(), reply: reply() },
            ]),
        });
        assert_eq!(server.local_addr().as_deref(), Some("127.0.0.1:8080"));

        let Some(NetworkHttpServerEvent::Get { headers: got, reply }) = server.try_recv() else {
            panic!("expected Get");
        };
        assert_eq!(format!("{got:?}"), format!("{headers:?}"), "headers cross whole");
        drop(reply);
        assert_eq!(drops.load(Ordering::SeqCst), 1, "an unanswered reply is dropped once");

        let Some(NetworkHttpServerEvent::Post { body, reply, .. }) = server.try_recv() else {
            panic!("expected Post");
        };
        assert_eq!(body, b"body");
        reply.send(HttpServerResponseBuffers::new("H".to_string(), b"B".to_vec()));
        assert_eq!(drops.load(Ordering::SeqCst), 2, "a sent reply is dropped once");

        let Some(NetworkHttpServerEvent::ConnectWebSocket { web_socket_id: 7, mut sender, .. }) = server.try_recv() else {
            panic!("expected ConnectWebSocket");
        };
        assert!(sender.send_binary(&[9]) && sender.send_text("t") && !sender.close(), "ws send results");
        drop(sender);
        assert_eq!(drops.load(Ordering::SeqCst), 3, "a ws sender is dropped once");

        assert!(matches!(server.try_recv(), Some(NetworkHttpServerEvent::BinaryMessage { web_socket_id: 7, data }) if data == [1, 2]));
        assert!(matches!(server.try_recv(), Some(NetworkHttpServerEvent::TextMessage { web_socket_id: 7, string }) if string == "text"));
        assert!(matches!(server.try_recv(), Some(NetworkHttpServerEvent::DisconnectWebSocket { web_socket_id: 7 })));
        drop(server);
        assert_eq!(drops.load(Ordering::SeqCst), 4, "the server frees an event nobody received");
        assert_eq!(
            *sent.lock().unwrap(),
            [
                ("H".to_string(), b"B".to_vec()),
                ("Binary".to_string(), vec![9]),
                ("Text".to_string(), b"t".to_vec()),
                ("Close".to_string(), Vec::new()),
            ]
        );
    }
}
