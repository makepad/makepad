//! MakepadOS's network stack, in pure Rust with no dependencies.
//!
//! - `tcp`: TCP and UDP over IPv4 on Ethernet and Wi-Fi, sans-IO: frames in, frames out, a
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
//!
//! Without the `std` feature the crate is `no_std` with `alloc`, and has `crypto`, `dhcp` and the
//! `wifi_*` modules, which a kernel can use before any domain runs.
#![cfg_attr(not(feature = "std"), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(all(test, not(feature = "std")))]
extern crate std;

#[cfg(feature = "std")]
pub mod aead_ext;
pub mod crypto;
pub mod dhcp;
#[cfg(feature = "std")]
pub mod dns;
#[cfg(feature = "std")]
pub mod hash_ext;
#[cfg(feature = "std")]
pub mod ml_dsa;
#[cfg(feature = "std")]
pub mod ml_kem768;
#[cfg(feature = "std")]
pub mod p384;
#[cfg(feature = "std")]
pub mod roots;
#[cfg(feature = "std")]
pub mod roots_bin;
#[cfg(feature = "std")]
pub mod rsa;
#[cfg(feature = "std")]
pub mod sntp;
#[cfg(feature = "std")]
pub mod tcp;
#[cfg(feature = "std")]
pub mod tls13;
#[cfg(feature = "std")]
pub mod tls13_verify;
pub mod wifi_ccmp;
pub mod wifi_mac;
pub mod wifi_sae;
pub mod wifi_wpa;
#[cfg(feature = "std")]
pub mod wireguard;
#[cfg(feature = "std")]
pub mod x509;

#[cfg(feature = "std")]
pub use tcp::{NetConfig, NetStack};
