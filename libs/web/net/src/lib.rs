#![forbid(unsafe_code)]

//! Blocking browser networking. Run fetches on a network worker.

pub mod font;
mod woff2;
pub use font::{decode_webfont, FontDecodeError, FontFormat, FontLimits};
pub mod client;
pub mod cookies;
pub mod cors;
pub mod decode;
pub mod fetch;
mod h2;
mod hpack;
pub mod http;
pub mod origin;
mod psl;
pub mod schemes;
pub mod storage;
pub mod url;
pub mod ws;

pub use ws::{WsLimits, WsError, WsHandshakeRequest, WsHandshakeResponse, WsMessage, WsEvent, WsCmd,
    WsStream, WsTransport, SocketWsTransport, WsConnection};

pub use client::{
    compute_referrer, is_potentially_trustworthy, ClientProfile, ReferrerPolicy, RequestDestination,
    SAFARI_ACCEPT_LANGUAGE, SAFARI_USER_AGENT,
};
pub use cookies::{CookieJar, CookieLimits, SameSite, SharedCookieJar};
pub use cors::{CredentialsMode, RequestMode};
pub use fetch::{FetchClient, FetchMetadata, FetchRequest, FetchResponse, SharedFetchClient};
pub use http::{Headers, MockTransport, NetTransport, RawHttpRequest, RawHttpResponse, SocketTransport};
pub use origin::{Origin, PublicSuffixList};
pub use schemes::BlobRegistry;
pub use storage::{KvStore, MemoryKvStore};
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
