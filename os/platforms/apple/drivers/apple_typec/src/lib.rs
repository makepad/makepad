//! Read-only observer of the USB-C port controller on Apple Silicon.
//!
//! [`PortObserver`] reads the controller's status registers and reduces them to one
//! [`PortState`]. Firmware negotiates power and alternate modes; this crate only reports the
//! result. No trait or type here can write a register, so it cannot issue a controller command,
//! swap a role or enter a mode.
//!
//! Sources: docs/hw-specs/apple-m1-m6-hardware-paper.md sections 1.2 and 8.2, and for field
//! values the Texas Instruments manual SLVUAN1A, tables 1-1, 3-4, 3-30, 3-58, 3-60, 3-64 and 3-65.
//! The manual describes TPS65981/2/6. Its use for an Apple part is provisional until a probe on
//! that chip agrees, which [`Observation::evidence`] reports. The bit positions stay private to
//! `regs`, so a probe result can correct them without changing this API.
//!
//! A failed, malformed or contradictory read is [`PortState::Disconnected`] with a [`Fault`].
//! A partner whose mode has no documented meaning is [`PortState::Unknown`]. USB4 is in that
//! group: its bits are not documented for these parts.
//!
//! Cost: one observation is eight register reads, without allocation or waiting. Call it on the
//! controller's interrupt, not per frame.
#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate std;

mod chip;
mod observer;
mod regs;
mod state;
#[cfg(test)]
mod tests;
mod transport;

pub use chip::Evidence;
pub use observer::{Fault, Observation, PortObserver, Refusal};
pub use regs::{
    CableGeneration, CableSpeed, Connection, DataRole, DataStatus, DpStatus, Mode, Orientation,
    PortRegisters, PowerRole, PowerStatus, Register, Status, ThunderboltStatus, TypeCCurrent, Vbus,
};
pub use state::{Contradiction, DpRole, PinAssignment, PortState, UnknownReason};
pub use transport::{Bus, I2cReadBus, I2cTransport, PortTransport, TransportError, MAX_REGISTER_LEN};
