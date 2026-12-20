//! MakepadOS Intel PCIe Ethernet NIC driver crate (`igc` 2.5GbE I225/I226 + `e1000e` 1GbE
//! 82574L and 82577/82579/I217/I218/I219 PCH).
//!
//! Pure safe Rust (`#![no_std]`, `#![deny(unsafe_code)]`), zero external dependencies, zero
//! floating-point operations. Hardware registers, DMA buffers, and time are injected through
//! `makepad_os_core::drv::{Mmio, DmaMem, DmaAlloc, Clock}`.
#![cfg_attr(not(test), no_std)]
#![deny(unsafe_code)]

pub mod e1000e;
pub mod igc;
pub mod regs;
#[cfg(test)]
mod tests;

use core::sync::atomic::{AtomicU8, Ordering};
use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;

pub const VENDOR_INTEL: u16 = 0x8086;
/// 256 TX + 256 RX descriptors (4 KiB per ring, 128-byte aligned).
pub const RING_LEN: usize = 256;
/// 2048-byte DMA packet buffers (1518-byte max Ethernet frame + headroom).
pub const BUF_BYTES: usize = 2048;
/// IEEE 802.3 minimum Ethernet payload before FCS.
pub const MIN_FRAME: usize = 60;
/// Maximum Ethernet frame accepted/transmitted before hardware FCS.
pub const MAX_FRAME: usize = 1518;

/// Minimum BAR0 MMIO window required by both `igc` and `e1000e` (128 KiB).
pub const MIN_BAR0_LEN: u64 = 0x20000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntelFamily {
    /// I225 / I226 2.5GbE (Q0 regs at 0xC000/0xE000, EICR/EIMS, SW_FW_SYNC, advanced descriptors).
    Igc,
    /// Discrete PCIe 82574L (QEMU `-device e1000e`; supports MSI-X, EERD at 0x0014, SWSM at 0x5B50).
    E1000eDiscrete,
    /// Integrated PCH 82577/82579/I217/I218/I219 (single MSI, EXTCNF_CTRL at 0x0F00, RAL0 from NVM/BIOS).
    E1000ePch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntelDeviceSpec {
    pub device_id: u16,
    pub family: IntelFamily,
    pub name: &'static str,
    pub min_bar0_len: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LinkStatus {
    pub up: bool,
    pub full_duplex: bool,
    pub speed_mbps: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IrqEvents {
    pub rx: bool,
    pub tx: bool,
    pub link_change: bool,
}

impl IrqEvents {
    fn take(events: &AtomicU8) -> Self {
        let bits = events.swap(0, Ordering::AcqRel);
        Self {
            rx: bits & regs::EVT_RX != 0,
            tx: bits & regs::EVT_TX != 0,
            link_change: bits & regs::EVT_LINK != 0,
        }
    }
}

const fn spec(device_id: u16, family: IntelFamily, name: &'static str) -> IntelDeviceSpec {
    IntelDeviceSpec { device_id, family, name, min_bar0_len: MIN_BAR0_LEN }
}

/// Supported Intel PCIe Ethernet controllers (mirrors `driver.toml`).
pub const DEVICES: &[IntelDeviceSpec] = &[
    // Intel igc 2.5GbE (I225 / I226)
    spec(0x15F2, IntelFamily::Igc, "Intel I225-LM"),
    spec(0x15F3, IntelFamily::Igc, "Intel I225-V"),
    spec(0x0D9F, IntelFamily::Igc, "Intel I225-IT"),
    spec(0x3100, IntelFamily::Igc, "Intel I225-K"),
    spec(0x3101, IntelFamily::Igc, "Intel I225-K2"),
    spec(0x5502, IntelFamily::Igc, "Intel I225-LMvP"),
    spec(0x5503, IntelFamily::Igc, "Intel I225-LMvP"),
    spec(0x125B, IntelFamily::Igc, "Intel I226-LM"),
    spec(0x125C, IntelFamily::Igc, "Intel I226-V"),
    spec(0x125D, IntelFamily::Igc, "Intel I226-IT"),
    // Intel e1000e 1GbE Discrete (82574L — also QEMU `-device e1000e`)
    spec(0x10D3, IntelFamily::E1000eDiscrete, "Intel 82574L"),
    // Intel e1000e 1GbE Integrated PCH (82577 / 82578 / 82579 / I217 / I218 / I219)
    spec(0x10EA, IntelFamily::E1000ePch, "Intel 82577LM"),
    spec(0x10EF, IntelFamily::E1000ePch, "Intel 82578DM"),
    spec(0x1502, IntelFamily::E1000ePch, "Intel 82579LM"),
    spec(0x1503, IntelFamily::E1000ePch, "Intel 82579V"),
    spec(0x153A, IntelFamily::E1000ePch, "Intel I217-LM"),
    spec(0x153B, IntelFamily::E1000ePch, "Intel I217-V"),
    spec(0x155A, IntelFamily::E1000ePch, "Intel I218-LM"),
    spec(0x1559, IntelFamily::E1000ePch, "Intel I218-V"),
    spec(0x15A0, IntelFamily::E1000ePch, "Intel I218-LM"),
    spec(0x15A1, IntelFamily::E1000ePch, "Intel I218-V"),
    spec(0x15A2, IntelFamily::E1000ePch, "Intel I218-LM"),
    spec(0x15A3, IntelFamily::E1000ePch, "Intel I218-V"),
    spec(0x156F, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x1570, IntelFamily::E1000ePch, "Intel I219-V"),
    spec(0x15B7, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x15B8, IntelFamily::E1000ePch, "Intel I219-V"),
    spec(0x15D7, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x15D8, IntelFamily::E1000ePch, "Intel I219-V"),
    spec(0x15E3, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x0D4C, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x0D4D, IntelFamily::E1000ePch, "Intel I219-V"),
    spec(0x0D4E, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x0D4F, IntelFamily::E1000ePch, "Intel I219-V"),
    spec(0x15FB, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x15FC, IntelFamily::E1000ePch, "Intel I219-V"),
    spec(0x1A1C, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x1A1D, IntelFamily::E1000ePch, "Intel I219-V"),
    spec(0x1A1E, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x1A1F, IntelFamily::E1000ePch, "Intel I219-V"),
    spec(0x550A, IntelFamily::E1000ePch, "Intel I219-LM"),
    spec(0x550B, IntelFamily::E1000ePch, "Intel I219-V"),
];

/// Looks up a supported Intel PCIe Ethernet controller by PCI vendor and device ID.
pub fn lookup_device(vendor: u16, device: u16) -> Option<&'static IntelDeviceSpec> {
    if vendor != VENDOR_INTEL {
        return None;
    }
    DEVICES.iter().find(|spec| spec.device_id == device)
}

pub enum IntelNic<M: Mmio, B: DmaMem> {
    Igc(igc::IgcNic<M, B>),
    E1000e(e1000e::E1000eNic<M, B>),
}

impl<M: Mmio, B: DmaMem> IntelNic<M, B> {
    pub fn start<A: DmaAlloc<Buf = B>>(
        spec: &'static IntelDeviceSpec,
        mmio: M,
        dma: &mut A,
        clock: &dyn Clock,
    ) -> Result<Self, HalError> {
        match spec.family {
            IntelFamily::Igc => igc::IgcNic::start(mmio, dma, clock).map(Self::Igc),
            IntelFamily::E1000eDiscrete | IntelFamily::E1000ePch => {
                e1000e::E1000eNic::start(spec.family, mmio, dma, clock).map(Self::E1000e)
            }
        }
    }

    pub fn mac(&self) -> [u8; 6] {
        match self {
            Self::Igc(nic) => nic.mac(),
            Self::E1000e(nic) => nic.mac(),
        }
    }

    pub fn link(&self) -> LinkStatus {
        match self {
            Self::Igc(nic) => nic.link(),
            Self::E1000e(nic) => nic.link(),
        }
    }

    pub fn send(&mut self, frame: &[u8]) -> bool {
        match self {
            Self::Igc(nic) => nic.send(frame),
            Self::E1000e(nic) => nic.send(frame),
        }
    }

    pub fn recv(&mut self, out: &mut [u8]) -> Option<usize> {
        match self {
            Self::Igc(nic) => nic.recv(out),
            Self::E1000e(nic) => nic.recv(out),
        }
    }

    pub fn tx_idle(&mut self) -> bool {
        match self {
            Self::Igc(nic) => nic.tx_idle(),
            Self::E1000e(nic) => nic.tx_idle(),
        }
    }

    pub fn take_events(&self) -> IrqEvents {
        match self {
            Self::Igc(nic) => nic.take_events(),
            Self::E1000e(nic) => nic.take_events(),
        }
    }

    /// Consume the events already acknowledged by `recv`. A second MMIO
    /// acknowledge after its final ring check could swallow a new arrival.
    pub fn take_latched_events(&self) -> IrqEvents {
        match self {
            Self::Igc(nic) => nic.take_latched_events(),
            Self::E1000e(nic) => nic.take_latched_events(),
        }
    }

    pub fn rx_bad(&self) -> u64 {
        match self {
            Self::Igc(nic) => nic.rx_bad(),
            Self::E1000e(nic) => nic.rx_bad(),
        }
    }

    pub fn stop(&mut self, clock: &dyn Clock) {
        match self {
            Self::Igc(nic) => nic.stop(clock),
            Self::E1000e(nic) => nic.stop(clock),
        }
    }

    /// Static lock-free kexec quiesce (disables RX/TX/IRQs via BAR0 MMIO alone).
    pub fn halt(family: IntelFamily, mmio: &M, clock: &dyn Clock) {
        match family {
            IntelFamily::Igc => igc::halt(mmio, clock),
            IntelFamily::E1000eDiscrete | IntelFamily::E1000ePch => {
                e1000e::halt(family, mmio, clock)
            }
        }
    }
}
