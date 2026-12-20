//! Browser media and negotiated data channels over ICE-lite on a shared UDP port.
//! A camera peer receives H.264 video. A data peer can exchange Opus packets
//! alongside binary SCTP messages on the same checked path, and, once an offer for them is
//! answered, up to four media streams both ways: voice, a share's sound, a camera and a share
//! (Opus and H.264), each in its own slot of the one bundle.
//!
//! Every piece but `calls` is sans-IO: it takes bytes and the time and answers bytes to
//! send and events; the caller owns the socket and the thread.
//!
//! - `stun`: STUN binding requests and answers (RFC 5389), with
//!   MESSAGE-INTEGRITY and FINGERPRINT; what ICE-lite needs (RFC 8445).
//! - `ice`: checked paths, replay detection and nomination shared by ICE-lite peers.
//! - `srtp`: SRTP and SRTCP with AES-128 counter mode and HMAC-SHA1-80
//!   (RFC 3711): key derivation, rollover counter, replay window.
//! - `sdp`: the browser's offer read, and the answer written: the camera's one section, the
//!   phone's voice, or the data channel with the media slots a caller names by MID.
//! - `data`: an ICE-lite, DTLS and SCTP peer for a negotiated binary data channel.
//! - `sctp`: the SCTP responder for WebRTC data channels.
//! - `rtp`: RTP packets in order, H.264 depacketized (RFC 6184: single NAL
//!   units, STAP-A, FU-A) into Annex-B access units, and packetized the same way; the MID
//!   header extension (RFC 8285) written and read.
//! - `rtcp`: sender and receiver reports, SDES, NACK and PLI (RFC 4585), FIR, REMB, written
//!   and read.
//! - `media`: a call's SRTP sessions and its slots: Opus packets and pictures in and out,
//!   each arriving source held to its slot, and protected RTCP feedback.
//! - `media_client`: the test browser's DTLS-independent media endpoint.
//! - `browser` feature: the call test client in `browser.rs` and the data client in `data_browser.rs`.
//! - `dtls12`: fingerprint-pinned DTLS 1.2 for WebRTC data channels, with optional SRTP key export.
//! - `dtls`: the DTLS-SRTP handshake (RFC 5764) over the shared DTLS endpoint,
//!   the peer known by its SDP fingerprint; it gives the SRTP keys.
//! - `peer`: one browser's call put together: its offer answered, its
//!   checks, handshake and packets taken, its pictures and our feedback out.
//! - `calls`: every call on one UDP port, run by one worker thread; the
//!   one piece that does IO.
//! - `browser` (tests, and the `browser` feature): a phone browser's end of
//!   a call, for tests of the apps that take calls.
//!
//! Linux interop tests use OpenSSL as an independent peer. SRTP builds on every
//! platform using the network layer's HMAC-SHA1 and native AES.

#![cfg_attr(not(all(test, target_os = "linux")), forbid(unsafe_code))]

#[cfg(all(target_os = "linux", any(test, feature = "browser")))]
pub mod browser;
#[cfg(target_os = "linux")]
pub mod calls;
#[cfg(target_os = "linux")]
pub use dtls12::camera as dtls;
#[cfg(all(test, target_os = "linux"))]
#[path = "dtls.rs"]
mod openssl_interop;
pub mod data;
#[cfg(all(not(target_arch = "wasm32"), any(test, feature = "browser")))]
pub mod data_browser;
pub mod dtls12;
pub mod ice;
pub mod ice_full;
pub mod mdns;
pub mod media;
#[cfg(all(not(target_arch = "wasm32"), any(test, feature = "browser")))]
pub mod media_client;
#[cfg(target_os = "linux")]
pub mod peer;
pub mod rtcp;
pub mod rtp;
pub mod rtp_mux;
pub mod sctp;
pub mod sdp;
pub mod sdp_jsep;
pub mod srtp;
pub mod stun;
pub mod turn;
mod twcc;

/// Maximum SCTP user message, also advertised in SDP on hosts without a native SCTP stack.
pub const MAX_SCTP_MESSAGE_BYTES: usize = 262_144;

fn wipe(bytes: &mut [u8]) {
    use std::sync::atomic::{compiler_fence, AtomicU8, Ordering};
    for byte in bytes { AtomicU8::from_mut(byte).store(0, Ordering::Release); }
    compiler_fence(Ordering::SeqCst);
}

#[derive(Clone)]
struct Secret<const N: usize>([u8; N]);

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}
