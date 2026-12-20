//! Apple Silicon PCIe: the `apcie` root complex of M1..M5 SoCs (`106b:100c` root ports) and the
//! endpoints behind it (Broadcom Wi-Fi/Bluetooth and Ethernet, Realtek 10 GbE, ASMedia xHCI).
//!
//! - [`ecam`]: 32-bit-only configuration access that never clears RW1C status bits by accident,
//!   gated to ports whose link is up, and the outbound (`ranges`) BAR allocator.
//! - [`rc`]: root-complex and per-port bring-up (cold PERST#/LTSSM training, or iBoot's already
//!   trained link kept as it is), bus numbering, 16 KiB-aligned BARs and 1 MiB bridge windows,
//!   `RID2SID` stream binding, MSI routing and teardown.
//! - [`dma`]: the DART bridge that turns a physical DMA allocator into one handing endpoints
//!   16 KiB-aligned IOVAs, with the page at 0 and the MSI doorbell kept unmapped.
//!
//! The logic is written against core's `Mmio`/`DmaAlloc`/`Clock` seams, so host tests run it on
//! mock register files and walk the DART tables in mock DMA memory as the hardware does.
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod dma;
pub mod ecam;
pub mod gen4;
pub mod gpio;
pub mod rc;
pub mod regs;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_m4;

pub use dma::{ApplePciDmaAlloc, ApplePciDmaBuf, DartDomain, IovaPool, SharedDart};
pub use ecam::{AppleEcam, OutboundAllocator, PcieRange};
pub use gen4::{apply_tunables_rw, RcGen, Tunable32};
pub use gpio::T8101Gpio;
pub use rc::{ApplePciBar, ApplePciEndpoint, ApplePcie, PcieConfig, PciePlatform, PortState};
