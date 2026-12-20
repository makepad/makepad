//! Passive t8132 discovery and a mock ANE. No MMIO or descriptor emission.
//! Hardware facts and outstanding verification items are in docs/hw-specs/apple-m4-ane.md.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

pub mod dart_group;
pub mod device;
pub mod layout;
pub mod sram;
pub mod topology;

pub use dart_group::{MockMmioBus, TripleTradGroup};
pub use device::{AneError, AneTransport, H16gLiveTransport, MockAneTransport};
pub use topology::AneTopology;
