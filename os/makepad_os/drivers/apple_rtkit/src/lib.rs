//! Apple RTKit coprocessors (SMC, ANS2 NVMe, DCP, SEP, ...) on M1..M5: the 128-bit ASCv4 and M3
//! mailboxes and the RTKit management protocol on endpoint 0.
//!
//! [`mailbox`] moves 128-bit messages (a 64-bit payload and an endpoint number); [`rtkit`]
//! runs the boot handshake (`HELLO` / `HELLO_REPLY`, `EPMAP` / `EPMAP_REPLY`, `STARTEP`,
//! `IOP_PWR_STATE`, `AP_PWR_STATE`), serves the system endpoints (crash log, syslog, debug,
//! ioreport, oslog) and their buffer requests through a [`BufferProvider`] (the kernel's DART
//! IOVA allocator), and routes application endpoint messages (`0x20..`) to their clients.
//!
//! Cost: one message is two 64-bit register accesses each way; `poll` handles at most one
//! message, so it never blocks the caller for longer than that.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod mailbox;
pub mod mmio;
pub mod rtkit;

pub use mailbox::{Mailbox, MailboxKind, MboxMsg};
pub use mmio::MmioBus;
pub use rtkit::{BootState, BufferProvider, Rtkit, RtkitError, RtkitEvent};
