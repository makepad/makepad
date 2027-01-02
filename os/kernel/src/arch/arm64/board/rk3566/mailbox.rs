//! The servo loop's way between two cores.
#![forbid(unsafe_code)]

pub use makepad_os_core::handoff::{Mailbox, Publisher, Subscriber};
