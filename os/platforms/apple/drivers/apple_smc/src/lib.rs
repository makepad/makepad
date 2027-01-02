//! The Apple Silicon System Management Controller (`apple,smc`) as an RTKit client on
//! endpoint 0x20.
//!
//! The SMC is a key/value store of four-character keys: sensors (`Tp*` CPU, `Tg*` GPU
//! temperatures), fans (`FNum`, `F0Ac`, `F0Tg`), battery and charging (`B0AV`, `CH0C`), and
//! system control (`MBSE`). [`Smc`] reads, writes, describes and enumerates keys, decodes their
//! types, queues the SMC's notifications (power button, lid) and powers the machine off or
//! restarts it. [`battery`] reads the battery and the power source and advises on low charge.
//! Charging policy stays with the firmware: this crate only observes it.
//!
//! The link to the coprocessor is the [`SmcLink`] seam: the kernel binds it to `apple_rtkit`'s
//! endpoint 0x20 and the SMC's shared buffer; the host tests bind it to a mock SMC.
//!
//! Cost: every key access is one request and one reply (the reply is waited for by polling the
//! link); values over 4 bytes go through the shared buffer. Enumeration is one request per key.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod battery;
pub mod key;
pub mod smc;

pub use battery::{BatteryAdvisory, LowBatteryMonitor, LowBatteryPolicy, PowerReading, PowerSource, PowerSourceTracker};
pub use key::{KeyInfo, SmcKey, SmcType, SmcValue};
pub use smc::{Smc, SmcError, SmcEvent, SmcLink};
