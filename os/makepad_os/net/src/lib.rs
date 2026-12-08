//! MakepadOS's network stack, in pure Rust with no dependencies.
//!
//! - `tcp`: TCP and UDP over IPv4 on one Ethernet link, sans-IO: frames in, frames out, a
//!   socket API that never blocks (`NetStack`);
//! - `crypto`: SHA-256, HMAC, HKDF, AES-128-GCM, X25519, P-256 (ECDH, RFC 6979 ECDSA) and the
//!   X.509 the TLS layer needs, constant-time where secrets are involved, integer code only;
//! - `tls13`: TLS 1.3 client and server (RFC 8446) and a TLS 1.2
//!   `ECDHE-ECDSA-AES128-GCM-SHA256` server arm, sans-IO (`TlsConn`), and a stream over any
//!   `Read + Write` (`TlsStream`).
//!
//! On the device the same three files are compiled by the resident JIT from the store as the
//! `makepad_net` domain (`domain/main.rs` is that crate's root), which serves the C library's
//! sockets; on a host they are this library, tested here.
#![forbid(unsafe_code)]

pub mod crypto;
pub mod tcp;
pub mod tls13;

pub use tcp::{NetConfig, NetStack};
