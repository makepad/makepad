//! HTTP/3 and WebTransport on QUIC bidirectional and unidirectional streams.
#![forbid(unsafe_code)]
mod alt_svc;
mod path;
mod session;
pub mod client;
pub mod frame;
pub mod qpack;
pub mod transport;
pub mod webtransport;
pub use alt_svc::{connect_or_fallback, AltSvcCache, Alternative, Fallback};
pub use client::{H3Connection, H3Event};
pub use frame::H3SettingsConfig;
pub use transport::{AltSvcTransport, PageSocketTransport, TlsForHost};
mod error;
mod headers;
mod mapping;
mod static_table;
