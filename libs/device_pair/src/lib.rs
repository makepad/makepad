//! Pairing a device on the local network, shared by the device's server and the clients
//! that connect to it: admitting clients ([`pin`]), the pairing URI ([`uri`]) and its QR
//! code ([`qr`]), and mDNS service discovery ([`discover`]).
//!
//! # Which pairing to use
//!
//! - **The client scanned the QR code:** it has the device's certificate fingerprint. It
//!   must check it ([`uri::PairUri::matches_cert`]) and only then prove it knows the PIN
//!   ([`pin::PinSession`]). Without that check, an attacker who is sent the proof recovers
//!   the PIN offline.
//! - **No QR code:** both screens show a 6-digit code bound to the certificate each side
//!   saw, and the person at the device compares them and allows the request
//!   ([`pin::SasSession`], [`pin::SasPending`]). No password is typed or can be guessed.

#![forbid(unsafe_code)]

#[cfg(not(target_arch = "wasm32"))]
pub mod discover;
#[cfg(not(target_arch = "wasm32"))]
pub mod pin;
pub mod qr;
pub mod uri;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairError {
    BadPin,
    /// A nonce or nonce commitment is malformed, or does not match.
    BadNonce,
    BadFingerprint,
    BadUri,
    /// The payload does not fit the QR code.
    TooLong,
    /// The operating system gave no randomness.
    Random,
    /// Too many pairing requests are waiting for an answer.
    TooManyPending,
    /// The registry file is not a registry.
    BadRegistry,
    Io(std::io::ErrorKind),
}

impl std::fmt::Display for PairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PairError::BadPin => f.write_str("the PIN is not 6 digits"),
            PairError::BadNonce => f.write_str("the pairing nonce or commitment is not valid"),
            PairError::BadFingerprint => f.write_str("the certificate fingerprint is not valid hex"),
            PairError::BadUri => f.write_str("not a valid pairing URI"),
            PairError::TooLong => f.write_str("too long for the pairing QR code"),
            PairError::Random => f.write_str("no operating system randomness"),
            PairError::TooManyPending => f.write_str("too many pairing requests are waiting"),
            PairError::BadRegistry => f.write_str("the paired-client registry file is malformed"),
            PairError::Io(kind) => write!(f, "paired-client registry file: {kind}"),
        }
    }
}

impl std::error::Error for PairError {}

/// `text` as `len` lowercase hex digits, if that is what it is (either case).
fn lower_hex(text: &str, len: std::ops::RangeInclusive<usize>) -> Option<String> {
    (len.contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())).then(|| text.to_ascii_lowercase())
}
