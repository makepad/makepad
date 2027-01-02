//! A native Makepad app's own UI in a browser, live.
//!
//! The app's web client is one packed bundle ([`bundle`], [`pack`]), compiled when a browser
//! first asks for it or its sources changed ([`builder`], [`compiler`]). A browser gets it, and
//! then a live link to the app, over one of two paths:
//!
//! 1. the local network: [`server`] serves a small page, the bundle and a WebSocket over HTTPS,
//!    with a certificate the machine signs itself ([`tls`]), or over plain HTTP;
//! 2. anywhere: [`rtc`] answers a single-use link over a peer-to-peer WebRTC data channel. A
//!    public page only carries two sealed notes, to open the way ([`knock`]).
//!
//! Both end in the same [`session::Session`], so the app writes one session handler.
#![cfg(not(target_arch = "wasm32"))]

pub mod bundle;
pub mod builder;
pub mod compiler;
pub mod host;
pub mod invite;
pub mod knock;
pub mod pack;
pub mod proof;
pub mod rtc;
pub mod server;
pub mod session;
pub mod tls;

#[cfg(test)]
mod tests;
