#![forbid(unsafe_code)]

//! Blocking browser networking. Run fetches on a network worker.

pub mod font;
pub mod form_data;
mod woff2;
mod chromium_order;
mod dictionary;
mod shared_brotli;
mod structured;
mod url_pattern;
pub use font::{decode_webfont, FontDecodeError, FontFormat, FontLimits};
pub mod client;
pub mod cookies;
pub mod cors;
pub mod decode;
pub mod diag;
pub mod fetch;
mod h2;
pub use h2::H2Profile;
mod hpack;
pub mod http;
pub mod http_cache;
pub use http_cache::CacheStats;
pub mod mime;
mod orb;
pub mod origin;
pub mod predictor;
mod psl;
pub mod replay;
pub mod schemes;
pub mod security_headers;
pub mod storage;
pub mod stream;
pub use stream::{
    AuthStage, AuthorizedHop, BodyWriter, CancelToken, EarlyHints, IncomingBody, OutgoingBody, Replayability, RequestAuthRecord,
    StreamHead, StreamRequest, StreamResponse,
};
mod disk_kv;
pub mod timing;
mod tls_stream;
pub use tls_stream::{reachable_addrs, with_initiator, with_lookup, with_peer_spaces, AddressSpace, LocalNetworkBlocked};
pub mod url;
pub mod ws;

pub use ws::{WsLimits, WsError, WsHandshakeRequest, WsHandshakeResponse, WsMessage, WsEvent, WsCmd,
    WsStream, WsTransport, SocketWsTransport, WsConnection};

pub use client::{
    ClientDisplay, compute_referrer, is_potentially_trustworthy, ClientProfile, ReferrerPolicy, RequestDestination,
    UaClientHints, WireProfile, BROWSER_USER_AGENT, CHROMIUM_MAJOR_VERSION, CHROMIUM_USER_AGENT, SAFARI_ACCEPT_LANGUAGE, SAFARI_USER_AGENT,
};
pub use timing::{HttpProtocol, NetTiming, ResponseMetadata};
pub use orb::blocks_script_mime;
pub use cookies::{CookieInfo, CookieJar, CookieLimits, CookieRejectReason, CookieSetOutcome, HstsStore, SameSite, SharedCookieJar};
pub use cors::{
    is_cors_safelisted_request_header, is_cors_safelisted_response_header,
    is_no_cors_safelisted_request_header, CredentialsMode, RequestMode,
};
pub use fetch::{
    AddressSpaces, is_bad_port, is_blocked_port, is_forbidden_method, is_forbidden_request_header,
    is_forbidden_response_header, normalize_method, FetchClient, FetchMetadata, FetchRequest,
    DetailedFetchResponse, FetchResponse, RedirectMode, SharedFetchClient,
};
pub use form_data::{
    extract_multipart_boundary, parse_form_data, serialize_multipart, FormDataEntry, FormDataValue,
};
pub use http::{
    has_nosniff, is_valid_header_name, is_valid_header_value, lowercase, normalize_header_value,
    parse_content_length, split_header_values, ConnectionHint, Headers, MockTransport, NetTransport,
    NetworkContext, PreconnectOutcome, ProfiledSocketTransport, RawHttpRequest, RawHttpResponse, SocketTransport, TcpTransport,
};
pub use mime::MimeType;
pub use origin::{Origin, PublicSuffixList};
pub use psl::registrable_domain;
pub use schemes::BlobRegistry;
pub use security_headers::{
    check_corp, check_frame_embedding, check_iframe_coep_adherence,
    CrossOriginEmbedderPolicy, CrossOriginOpenerPolicy, CrossOriginResourcePolicy,
    CspFrameAncestors, FrameAncestorSource, XFrameOptions,
};
#[doc(hidden)]
pub use disk_kv::DiskKvStore;
pub use storage::{KvOp, KvStore, MemoryKvStore};
pub use url::{Host, Url, UrlError, UrlSearchParams};

use std::fmt;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct NetLimits {
    pub max_head_bytes: usize,
    pub max_headers: usize,
    pub max_body_bytes: usize,
    pub max_decompressed_bytes: usize,
    pub max_redirects: usize,
    /// For the name lookup, the TCP connect and the TLS handshake together.
    pub connect_timeout: Duration,
    /// From the request sent whole to the whole response head.
    pub header_timeout: Duration,
    /// The longest a transfer may stand still. One that keeps moving has no time limit.
    pub idle_progress_timeout: Duration,
}

impl Default for NetLimits {
    fn default() -> Self {
        Self {
            max_head_bytes: 256 * 1024,
            max_headers: 256,
            max_body_bytes: 64 * 1024 * 1024,
            max_decompressed_bytes: 64 * 1024 * 1024,
            max_redirects: 20,
            connect_timeout: Duration::from_secs(30),
            // Longer than the 100 s or less that common proxies wait for an origin, so that their
            // answer, or an event stream's keepalive, still arrives.
            header_timeout: Duration::from_secs(120),
            idle_progress_timeout: Duration::from_secs(120),
        }
    }
}

#[derive(Debug)]
pub enum NetError {
    Url(UrlError),
    Io(std::io::Error),
    InvalidHttp(&'static str),
    Aborted,
    PrematureEof,
    InvalidEncoding,
    UnsupportedEncoding,
    InvalidDataUrl,
    UnsupportedScheme,
    BlobNotFound,
    HeadersTooLarge,
    ResponseTooLarge,
    TooManyRedirects,
    Cors,
    NoMockRoute,
    /// The response head arrived and passed every check; its body could not be decoded.
    /// `fetch()` still resolves with the head, and every other load fails with the cause.
    BrokenBody(Box<fetch::FetchResponse>, Box<NetError>),
    /// The connection ended before the body reached its `Content-Length`: the
    /// head and what arrived of the body. Fetch turns this into `BrokenBody`.
    Truncated(Box<RawHttpResponse>),
}

impl NetError {
    /// Fan out one failure to sibling streams, preserving the I/O error kind.
    pub(crate) fn for_observer(&self) -> Self {
        use NetError::*;
        match self {
            Io(e) => Io(std::io::Error::new(e.kind(), e.to_string())),
            Url(e) => Url(e.clone()),
            InvalidHttp(reason) => InvalidHttp(reason),
            Aborted => Aborted,
            PrematureEof => PrematureEof,
            InvalidEncoding => InvalidEncoding,
            UnsupportedEncoding => UnsupportedEncoding,
            InvalidDataUrl => InvalidDataUrl,
            UnsupportedScheme => UnsupportedScheme,
            BlobNotFound => BlobNotFound,
            HeadersTooLarge => HeadersTooLarge,
            ResponseTooLarge => ResponseTooLarge,
            TooManyRedirects => TooManyRedirects,
            Cors => Cors,
            NoMockRoute => NoMockRoute,
            BrokenBody(head, cause) => BrokenBody(head.clone(), Box::new(cause.for_observer())),
            Truncated(partial) => Truncated(partial.clone()),
        }
    }
}

impl From<UrlError> for NetError {
    fn from(error: UrlError) -> Self {
        Self::Url(error)
    }
}
impl From<std::io::Error> for NetError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}
impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(f),
            Self::Url(err) => err.fmt(f),
            Self::BrokenBody(_, cause) => cause.fmt(f),
            Self::InvalidHttp(reason) => write!(f, "invalid HTTP: {reason}"),
            Self::Truncated(_) => std::io::Error::from(std::io::ErrorKind::UnexpectedEof).fmt(f),
            other => write!(f, "{other:?}"),
        }
    }
}
impl std::error::Error for NetError {}

pub mod quic;
pub mod h3;
/// Page sockets apply the active profile's transport security policy before
/// handing a request to the connection pool. A local redirect sends the new
/// URL back through Fetch's origin, credential and redirect checks.
pub struct PageSocketTransport(pub H2Profile);

impl PageSocketTransport {
    fn upgrade(network: Option<&http_cache::ProfileNetwork>, url: &Url) -> Option<Headers> {
        let target = network?.hsts.upgrade(url, makepad_civil_time::now_secs())?;
        Some(vec![("Location".into(), target.as_str().into()), ("Cache-Control".into(), "no-store".into())])
    }

    fn observe(network: Option<&http_cache::ProfileNetwork>, url: &Url, headers: &Headers) {
        if let Some(network) = network {
            if let Err(e) = network.hsts.observe(url, headers, makepad_civil_time::now_secs()) {
                eprintln!("HSTS policy update failed: {e}");
            }
        }
    }

    fn timed(&self, req: &RawHttpRequest, limits: &NetLimits, on_chunk: Option<&mut dyn FnMut(&[u8])>, cancel: Option<&CancelToken>)
        -> Result<(RawHttpResponse, ResponseMetadata), NetError> {
        let profile = http_cache::ProfileNetwork::current();
        if let Some(headers) = Self::upgrade(profile.as_deref(), &req.url) {
            let mut response = RawHttpResponse::new(307, []);
            response.headers = headers;
            return Ok((response, ResponseMetadata::default()));
        }
        let transport = ProfiledSocketTransport(self.0);
        let result = match (on_chunk, cancel) {
            (Some(callback), _) => transport.round_trip_streaming(req, limits, callback),
            (None, Some(cancel)) => transport.round_trip_cancellable(req, limits, cancel),
            (None, None) => transport.round_trip_with_metadata(req, limits),
        }?;
        Self::observe(profile.as_deref(), &req.url, &result.0.headers);
        Ok(result)
    }
}

impl NetTransport for PageSocketTransport {
    fn warm_connection(&self, url: &Url, hint: ConnectionHint, limits: &NetLimits, cancel: &CancelToken) -> Result<(), NetError> {
        let target = http_cache::ProfileNetwork::current().and_then(|network| network.hsts.upgrade(url, makepad_civil_time::now_secs()));
        ProfiledSocketTransport(self.0).warm_connection(target.as_ref().unwrap_or(url), hint, limits, cancel)
    }

    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        self.round_trip_with_metadata(req, limits).map(|(res, _)| res)
    }

    http::measured_methods!(self => self);

    fn round_trip_stream(&self, req: StreamRequest, cancel: CancelToken) -> Result<StreamResponse, NetError> {
        if cancel.is_cancelled() { return Err(NetError::Aborted); }
        let profile = http_cache::ProfileNetwork::current();
        if let Some(headers) = Self::upgrade(profile.as_deref(), &req.url) {
            let head = StreamHead { status: 307, status_text: None, headers, peer_ip: None };
            return Ok(StreamResponse { head, body: IncomingBody::new(cancel, || Ok(stream::Frame::End(Vec::new()))) });
        }
        let url = req.url.clone();
        let response = ProfiledSocketTransport(self.0).round_trip_stream(req, cancel)?;
        Self::observe(profile.as_deref(), &url, &response.head.headers);
        Ok(response)
    }
}
