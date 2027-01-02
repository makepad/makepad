//! Small std-only primitives with exactly one implementation each.
//!
//! - [`sha256`]: streaming SHA-256 with hardware acceleration where the CPU
//!   has it (content digests, download verification, run identities).
//! - [`file_name`]: what a file or folder name can't be on Windows.
//! - [`netif`]: this machine's IPv4 interfaces and gateway candidates.
//! - TCP connection racing with cancellation on Linux and Apple platforms.
//! - [`reactor`]: one thread that waits for all watched sockets of the process.
//! - [`udp`]: a UDP socket bound with address and port reuse, so several
//!   processes on one machine can listen for the same LAN beacons.
//! - [`process_end`]: how a process ends: its own exit work, the stdio
//!   flushes, then `_exit`, natively and under the JIT alike.
//! - [`blocking`]: a blocking wait that holds no CPU, through the host's hook.
//! - [`once`]: a value computed once whose other askers wait off the CPU.
//! - [`node_label`]: a service URL's host, and a machine name for people
//!   (`node 42`, `this machine`) that never shows a raw address.
//!
//! Nothing here knows about assets, flows, models or any application.

pub mod blocking;
pub mod file_name;
pub mod netif;
pub mod node_label;
pub mod once;
#[cfg(unix)]
mod poll;
pub mod process_end;
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple", target_os = "freebsd", windows))]
pub mod reactor;
pub mod sha256;
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
pub mod tcp;
pub mod udp;
pub mod ui_thread;
