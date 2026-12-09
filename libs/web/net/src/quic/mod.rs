//! QUIC v1 for a single-owner network worker. Times are monotonic milliseconds.
pub mod conn;
pub mod crypto;
mod endpoint;
mod frames;
mod params;
pub mod recovery;
mod streams;
mod tls;
pub mod wire;
pub use conn::{Connection, Event};
pub use endpoint::{QuicEndpoint, QuicPair};
pub use makepad_os_net::tls13::{TlsClientConfig, TlsServerConfig};
pub use params::TransportParams;
pub(crate) use std::io::Result;
pub(crate) fn invalid(reason: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, reason)
}
mod ids;
mod space;
#[cfg(test)]
mod tests;
mod tls_hello;
