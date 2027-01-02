//! USB4 connection manager: the host software that owns a USB4 domain.
//!
//! It speaks control packets to routers, discovers the tree of hubs and devices, and opens USB 3,
//! DisplayPort and PCIe tunnels through it. It touches no hardware: the host interface sits
//! behind [`ControlTransport`], and the tests bind that to a simulated fabric.
//!
//! Sources: `docs/hw-specs/apple-m1-m6-hardware-paper.md` sections 1.2 and 9, and the public
//! "USB4 Specification" 2.0 (November 2025) and "USB4 Connection Manager Guide" 2.0 of the USB-IF,
//! cited below as "USB4" and "CMG" with their section numbers.
//!
//! Rules the crate keeps:
//! - **PCIe is refused by default.** A PCIe tunnel gives a device DMA. It opens only after
//!   [`Domain::approve_pcie`] names the router's UUID. A UUID is an identifier, not a proof of
//!   identity, so the caller must also put the device behind its own DART domain before it calls
//!   [`Domain::open_pcie`].
//! - **The open tunnels are the only record of use.** Hop IDs, buffers and bandwidth are summed from
//!   them, so a refused request changes nothing and a closed tunnel cannot leak a reservation.
//! - **A tunnel that could not be torn down keeps its reservations** ([`TunnelState::Wedged`]) until a
//!   retry succeeds or its routers are gone.
//!
//! Not here: the host interface rings, lane bonding, time synchronisation (TMU), USB3 Gen T,
//! periodic USB3 bandwidth, DisplayPort bandwidth allocation mode (so no UHBR rates), sleep,
//! Thunderbolt 3 routers and inter-domain links. A link whose second lane is neither bonded nor
//! disabled refuses tunnels.
//!
//! Cost: one control transaction is one request and one reply, one at a time. Discovery is about
//! ten transactions per router and two to five per adapter. Opening a tunnel is about four per hop.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod control;
pub mod domain;
pub mod regs;
pub mod topology;
pub mod tunnel;
pub mod wire;

#[cfg(test)]
mod sim;
#[cfg(test)]
mod tests;

pub use control::{Control, ControlError, ControlStats, ControlTransport, Target, TransportError};
pub use domain::{Change, Detached, Domain, Error, Refusal};
pub use topology::{Adapter, AdapterKind, Router, SkipReason, Skipped, Uuid, Version};
pub use tunnel::{Bandwidth, End, Tunnel, TunnelId, TunnelKind, TunnelState};
pub use wire::{Access, Body, Frame, Notification, Packet, PlugAck, Route, Space, WireError};
