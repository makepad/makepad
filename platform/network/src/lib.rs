// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod at_rest;
pub mod backend;
// The blocking client is a native socket API; wasm uses the async web backend.
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod blocking_http;
pub mod digest;
pub mod sha3;
pub mod mlkem;
pub mod p256_verify;
#[cfg(target_arch = "wasm32")]
pub mod wasm_random;
#[cfg(target_arch = "wasm32")]
pub use wasm_random::os_random;
#[cfg(not(target_arch = "wasm32"))]
pub use tls::os_random;
// Fleet credentials, the TLS front and the LAN bind rule (tools/fleet-identity.md).
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod fleet;
// The embedded TCP server is native-only; browsers cannot listen on sockets.
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod http_server;
// May this process touch the local network (macOS Local Network privacy): the one rule.
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod lan;
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod netconfig;
// MAKEPAD_NET_AUDIT=1: every socket this process holds, logged (lan.rs).
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod socket_audit;
// In-flight requests and the unread queue for `makepad inspect <pid> net` (std clock: native only).
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod ledger;
#[cfg(target_arch = "wasm32")]
pub mod ledger {
    use crate::types::{HttpRequest, NetworkResponse};
    use makepad_live_id::LiveId;
    use std::sync::Arc;
    pub struct Ledger;
    impl Ledger {
        pub(crate) fn new() -> Arc<Self> { Arc::new(Ledger) }
        pub(crate) fn http_started(&self, _id: LiveId, _request: &HttpRequest) {}
        pub(crate) fn emitted(&self, _event: &NetworkResponse) {}
        pub(crate) fn polled(&self, _event: Option<&NetworkResponse>) {}
        pub(crate) fn ended(&self, _id: LiveId, _what: &str) {}
    }
    pub fn report() -> String { "net: not recorded on the web\n".to_string() }
}
// The blocking TCP websocket is native-only; wasm uses backend::web.
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod plain_web_socket;
// Peer-to-peer reach: self-address discovery, router port mapping, hole punching, address words.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod p2p;
#[cfg(all(not(target_arch = "wasm32"), any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod makepad_os_tls;
#[cfg(all(target_arch = "wasm32", any(makepad_os, feature = "pure-rust-tls", feature = "makepados")))]
pub mod makepad_os_tls {
    pub fn aes128_gcm_backend() -> Option<makepad_os_net::crypto::Aes128GcmBackend> { None }
}
pub mod runtime;
pub mod socket_stream;
// TLS server and pinned identities (native only).
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod tls;
// The remote tunnel's protocol and authentication.
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod tunnel;
// TCP parsing helpers expose native socket deadlines alongside pure parsers.
#[allow(clippy::disallowed_types, clippy::disallowed_methods)]
pub mod utils;
pub mod web_socket_parser;

// The types, channels, UI signals and runtime handle ABI that a crate built by
// another compiler shares with this one live in makepad-network-api.
pub use makepad_network_api::{mpsc, runtime_handle, types, ui_signal};

pub const HTTP_BODY_LIMIT_ERROR: &str = "response body exceeds configured limit";

pub use crate::at_rest::{at_rest_protection, exclude_from_backups, protect_at_rest, unprotect_at_rest, Protection};
pub use crate::backend::{EventSink, NetworkBackend, UnsupportedBackend};
pub use crate::http_server::{
    start_http_server, start_http_server_with, HttpListenerOptions, HttpServer, HttpServerRequest,
    HttpServerResponse, HttpServerResponseSender, HttpServerThread, HttpStream,
};
pub use crate::runtime::{NetworkConfig, NetworkRuntime};
pub use crate::runtime_handle::{
    HttpServerHeadersView, HttpServerResponseBuffers, NetworkHttpReplyHandle, NetworkHttpServer,
    NetworkHttpServerEvent, NetworkHttpServerHandle, NetworkHttpServerHeaders,
    NetworkRuntimeHandle, NetworkRuntimeService, NetworkServerWsHandle, NetworkSocket,
    NetworkSocketHandle, ServerWsSendKind,
};
pub use crate::socket_stream::SocketStream;
pub use crate::types::{
    HttpError, HttpMethod, HttpProgress, HttpRequest, HttpResponse, NetworkError, NetworkResponse,
    SplitUrl, WebSocketMessage, WebSocketTransport, WsMessage, WsSend,
};
pub use crate::ui_signal::{
    install_ui_waker, to_ui_bounded, to_ui_oneshot, wake_ui_loop, FromUIReceiver, FromUISender,
    ReceiverAlreadyTaken, SignalFromUI, SignalToUI, ToUIOneshotReceiver, ToUIOneshotSender,
    ToUIReceiver, ToUISender, UiWaker,
};
pub use crate::utils::{clone_tcp, HttpServerHeaders};
pub use crate::web_socket_parser::{
    ServerWebSocketError, ServerWebSocketMessage, ServerWebSocketMessageFormat,
    ServerWebSocketMessageHeader, WebSocketError, WebSocketMessage as ParsedWebSocketMessage,
    WebSocketMessageFormat, WebSocketMessageHeader, WebSocketParser,
    SERVER_WEB_SOCKET_PING_MESSAGE, SERVER_WEB_SOCKET_PONG_MESSAGE,
};
pub use makepad_error_log;

#[cfg(target_os = "android")]
pub use crate::backend::{
    clear_platform_socket_factory as clear_android_socket_stream_factory_shim,
    register_platform_socket_factory as register_android_socket_stream_factory_shim,
    PlatformSocketFactory as AndroidSocketStreamFactory,
    PlatformSocketStream as AndroidSocketStream,
    register_platform_crypto as register_android_crypto, PlatformCrypto as AndroidCrypto,
    PlatformTlsServer as AndroidTlsServer, PlatformTlsSession as AndroidTlsSession,
};

#[cfg(target_arch = "wasm32")]
pub use crate::backend::web::{
    clear_platform_backend as clear_wasm_backend_shim,
    register_platform_backend as register_wasm_backend_shim,
};
