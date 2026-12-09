#![forbid(unsafe_code)]

//! Blocking browser networking. Run fetches on a network worker.

pub mod font;
pub mod form_data;
mod woff2;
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
pub mod origin;
mod psl;
pub mod schemes;
pub mod storage;
mod disk_kv;
pub mod timing;
mod tls_stream;
pub mod url;
pub mod ws;

pub use ws::{WsLimits, WsError, WsHandshakeRequest, WsHandshakeResponse, WsMessage, WsEvent, WsCmd,
    WsStream, WsTransport, SocketWsTransport, WsConnection};

pub use client::{
    compute_referrer, is_potentially_trustworthy, ClientProfile, ReferrerPolicy, RequestDestination,
    WireProfile, CHROMIUM_MAJOR_VERSION, CHROMIUM_USER_AGENT, SAFARI_ACCEPT_LANGUAGE, SAFARI_USER_AGENT,
};
pub use timing::{HttpProtocol, NetTiming};
pub use cookies::{CookieInfo, CookieJar, CookieLimits, CookieRejectReason, CookieSetOutcome, SameSite, SharedCookieJar};
pub use cors::{
    is_cors_safelisted_request_header, is_cors_safelisted_response_header,
    is_no_cors_safelisted_request_header, CredentialsMode, RequestMode,
};
pub use fetch::{
    is_bad_port, is_blocked_port, is_forbidden_method, is_forbidden_request_header,
    is_forbidden_response_header, normalize_method, FetchClient, FetchMetadata, FetchRequest,
    DetailedFetchResponse, FetchResponse, RedirectMode, SharedFetchClient,
};
pub use form_data::{
    extract_multipart_boundary, parse_form_data, serialize_multipart, FormDataEntry, FormDataValue,
};
pub use http::{
    has_nosniff, is_valid_header_name, is_valid_header_value, normalize_header_value,
    parse_content_length, split_header_values, Headers, MockTransport, NetTransport,
    RawHttpRequest, RawHttpResponse, ProfiledSocketTransport, SocketTransport, TcpTransport,
};
pub use mime::MimeType;
pub use origin::{Origin, PublicSuffixList};
pub use schemes::BlobRegistry;
pub use disk_kv::DiskKvStore;
pub use storage::{KvOp, KvStore, MemoryKvStore};
pub use url::{Host, Url, UrlError, UrlSearchParams};

use std::fmt;

#[derive(Clone, Debug)]
pub struct NetLimits {
    pub max_head_bytes: usize,
    pub max_headers: usize,
    pub max_body_bytes: usize,
    pub max_decompressed_bytes: usize,
    pub max_redirects: usize,
}

impl Default for NetLimits {
    fn default() -> Self {
        Self {
            max_head_bytes: 64 * 1024,
            max_headers: 256,
            max_body_bytes: 64 * 1024 * 1024,
            max_decompressed_bytes: 64 * 1024 * 1024,
            max_redirects: 20,
        }
    }
}

#[derive(Debug)]
pub enum NetError {
    Url(UrlError),
    Io(std::io::Error),
    InvalidHttp(&'static str),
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
            Self::InvalidHttp(reason) => write!(f, "invalid HTTP: {reason}"),
            other => write!(f, "{other:?}"),
        }
    }
}
impl std::error::Error for NetError {}

pub mod quic;
pub mod h3;
