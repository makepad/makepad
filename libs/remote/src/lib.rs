//! makepad-remote: the one remote protocol of makepad apps and Relax (relax_network/DESIGN.md).
//!
//! Layers, bottom up: [`frame`] (length-prefixed frames), [`conn`] (channels with credit flow
//! control and priorities over any carrier), [`hello`] (version and capability handshake on
//! channel 0), [`endpoint`] (the service registry a process serves), the services ([`cmd`],
//! [`watch`], [`stream`], with the replay [`ring`] behind the last two), the [`carrier`]s
//! (Unix socket, stdio, TCP with TLS), the blocking client ([`link`]) and the command line
//! front end for an app's remote commands ([`app`], with the `frames` service records in [`frames`]). The CI bridge of the
//! same name is built from `main.rs` and keeps its own wire until it moves onto this one.

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

// Diagnostics never panic: std's print macros panic when a write fails (ENOSPC on the session
// log in a full tmpfs /tmp aborted a fleet run inside a lazy compile, 2026-10-23), so in this
// crate every print is a write whose error is dropped. Test builds keep std's captured macros.
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprintln {
    () => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_all(b"\n"); }};
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_fmt(format_args!("{}\n", format_args!($($t)+))); }};
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! eprint {
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stderr().write_fmt(format_args!($($t)+)); }};
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! println {
    () => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_all(b"\n"); }};
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_fmt(format_args!("{}\n", format_args!($($t)+))); }};
}
#[cfg(not(test))]
#[allow(unused_macros)]
macro_rules! print {
    ($($t:tt)+) => {{ use ::std::io::Write as _; let _ = ::std::io::stdout().write_fmt(format_args!($($t)+)); }};
}

pub mod app;
pub mod ask;
pub mod audio;
pub mod carrier;
pub mod frames;
pub mod group;
pub mod jit;
pub mod hosts;
pub mod hub;
pub mod hot;
pub mod lines;
pub mod pair;
pub mod peer;
pub mod link;
pub mod mcp;
pub mod relay;
pub mod snapshot;

// the local core (frames, connections, the endpoint, its services and local carriers), under
// the paths it had in this crate
pub use makepad_remote_core::{cmd, conn, discovery, endpoint, frame, hello, params, procs, program, ring, stream, watch};
pub(crate) use makepad_remote_core::served;

#[cfg(all(test, unix))]
mod tests;
#[cfg(all(test, unix))]
mod hub_tests;

pub use cmd::{json_str, now_ms, Out, Req};
pub use conn::{Channel, ChannelTx, Conn, Event, Hooks};
pub use discovery::{parse_startup_line, startup_line};
pub use endpoint::Endpoint;
pub use peer::{PeerEndpoint, PeerIdentity, PeerService};
pub use link::Client;
pub use served::{asked_cpu_ns, charge_served, own_thread, runtime_cpu_ns, runtime_waited_ns, served_count, served_cpu_ns};
