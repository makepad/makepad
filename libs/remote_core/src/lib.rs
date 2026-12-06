//! makepad-remote-core: the local core of makepad-remote, the one remote protocol of makepad apps
//! and Relax. It has no network stack below it, so a crate that only serves or asks a local
//! endpoint (the HAL) does not rebuild when the network code changes.
//!
//! Layers, bottom up: [`frame`] (length-prefixed frames), [`conn`] (channels with credit flow
//! control and priorities over any carrier), [`hello`] (version and capability handshake on
//! channel 0), [`endpoint`] (the service registry a process serves), the services ([`cmd`],
//! [`watch`], [`stream`], with the replay [`ring`] behind the last two) and the local
//! [`carrier`]s (Unix socket, stdio, loopback). makepad-remote adds the TCP carrier with TLS,
//! the clients and the command line on top, and re-exports every module here under its old path.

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

pub mod carrier;
pub mod cmd;
pub mod conn;
pub mod discovery;
pub mod endpoint;
pub mod frame;
pub mod hello;
pub mod params;
pub mod procs;
pub mod program;
pub mod ring;
pub mod stream;
pub mod watch;
#[doc(hidden)]
pub mod served;
mod os;

pub use cmd::{json_str, now_ms, Out, Req};
pub use conn::{Channel, ChannelTx, Conn, Event, Hooks};
pub use discovery::{parse_startup_line, startup_line};
pub use endpoint::Endpoint;
pub use served::{asked_cpu_ns, charge_served, own_thread, runtime_cpu_ns, runtime_waited_ns, served_count, served_cpu_ns};
