//! Carriers: what a connection runs over. Each produces a `FrameReader`, a writer and a shutdown
//! function; the handshake and everything above are the same for all of them.

#[cfg(not(target_arch = "wasm32"))]
pub mod tcp;
pub use makepad_remote_core::carrier::{loopback, stdio, unix, Carrier};
