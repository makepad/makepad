//! RP1 MSI-X, docs/hw-specs/rpi5-rp1-io.md §3 and rpi5-bcm2712-soc.md §4.2.
//! The board owns MIP and GIC setup. Service the peripheral before IACK,
//! then write the original IAR to the GIC end-of-interrupt register.

use makepad_os_core::drv::{Clock, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::pci::{self, ConfigAccess};
use crate::pcie::RootPort;
use crate::rp1::{Alias, Irq, APBS_CLR, APBS_SET, ETH_CFG, PCIE_APBS};
use crate::dsb;

const ENABLE: u32 = 1;
const TEST: u32 = 1 << 1;
const IACK: u32 = 1 << 2;
const IACK_EN: u32 = 1 << 3;
const MASK: u32 = ENABLE | IACK_EN | TEST;

/// ETH_CFG.INTE, RP1 datasheet §7.1: the MAC's interrupt passes this enable, clear after
/// reset, before it reaches its vector.
const ETH_INTE: u32 = ETH_CFG + 0x20;
const ETH_INTE_MAC: u32 = 1;
const PROOF_NS: u64 = 10_000_000;

fn cfg(irq: Irq) -> u32 { PCIE_APBS + 8 + 4 * irq as u32 }

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    Polling,
    Msix,
}

/// MIP message data and GIC SPI numbers are separate numbering spaces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Route {
    pub doorbell: u64,
    pub data_base: u32,
    pub spi_base: u16,
}

impl Route {
    pub const MIP0: Self = Self { doorbell: 0x0000_00ff_ffff_f000, data_base: 0, spi_base: 128 };

    pub fn spi(self, irq: Irq) -> Option<u16> {
        self.spi_base.checked_add(irq as u16).filter(|&spi| spi < 1020 - 32)
    }

    pub fn intid(self, irq: Irq) -> Option<u16> {
        Some(self.spi(irq)? + 32)
    }

    /// The source behind a GIC interrupt.
    pub fn source(self, intid: u32) -> Option<Irq> {
        let index = intid.checked_sub(u32::from(self.spi_base) + 32)?;
        Irq::from_index(u8::try_from(index).ok()?)
    }
}

pub struct Rp1Msix<M> {
    bar1: M,
    route: Option<Route>,
    enabled: u64,
}

impl<M: Mmio> Rp1Msix<M> {
    /// Quiesce firmware routing before polling. No BAR0 or MIP access needed.
    pub fn polling(bar1: M) -> Self {
        let mut msix = Self { bar1, route: None, enabled: 0 };
        msix.stop();
        msix
    }

    /// Back to polling: no source raises a message any more.
    pub fn stop(&mut self) {
        for irq in Irq::ALL {
            self.bar1.w32(cfg(irq) + APBS_CLR, MASK);
        }
        dsb();
        self.route = None;
        self.enabled = 0;
    }

    /// Sends a test message for an enabled source and waits until the interrupt handler has seen
    /// it. Whether the firmware left the path from the doorbell to the MIP open is not
    /// documented, so a silent path falls back to polling.
    pub fn prove(&mut self, irq: Irq, clock: &impl Clock, seen: impl Fn() -> bool) -> bool {
        let sent = self.test(irq);
        let start = clock.now_ns();
        while sent && !seen() && clock.now_ns().wrapping_sub(start) < PROOF_NS {
            clock.wait(10_000);
        }
        let proven = sent && seen();
        if proven { self.acknowledge(irq); } else { self.stop(); }
        proven
    }

    /// Set up a fresh table before routing any peripheral. The BAR0 mapping
    /// starts at the BAR base, including any prefix before the table. On
    /// failure APBS sources stay disabled and polling remains available.
    pub fn install(
        &mut self, root: &mut RootPort<impl Mmio>, bar0: &impl Mmio, bar0_len: u32, route: Route,
    ) -> Result<(), HalError> {
        let last = Irq::VbusCtrl;
        if self.route.is_some() || route.doorbell == 0 || route.doorbell & 3 != 0
            || route.intid(last).is_none() || route.data_base.checked_add(last as u32).is_none()
        {
            return Err(HalError::InvalidArg);
        }
        let ep = root.rp1_config()?;
        let cap = u16::from(pci::find_cap(&ep, pci::PCI_CAP_ID_MSIX));
        if cap == 0 || cap > 0xf4 {
            return Err(HalError::NotFound);
        }
        let header = ep.try_read32(cap)?;
        let table = ep.try_read32(cap + 4)?;
        let count = ((header >> 16) & 0x7ff) + 1;
        if table & 7 != 0 || count < Irq::ALL.len() as u32
            || table.checked_add(count * pci::MSIX_ENTRY_LEN).is_none_or(|end| end > bar0_len)
        {
            return Err(HalError::Unsupported);
        }
        let masked = u32::from(pci::MSIX_CTRL_FUNCTION_MASK) << 16;
        let enabled = u32::from(pci::MSIX_CTRL_ENABLE) << 16;
        ep.try_write32(cap, header | masked)?;
        if ep.try_read32(cap)? & masked == 0 {
            return Err(HalError::Io);
        }
        let command = ep.read16(pci::PCI_COMMAND);
        let bits = pci::PCI_CMD_MEM_SPACE | pci::PCI_CMD_BUS_MASTER | pci::PCI_CMD_INTX_DISABLE;
        if command == u16::MAX {
            return Err(HalError::Io);
        }
        ep.try_write32(pci::PCI_COMMAND, u32::from(command | bits))?;
        let after = ep.read16(pci::PCI_COMMAND);
        if after == u16::MAX || after & bits != bits {
            return Err(HalError::Io);
        }
        for n in 0..count {
            let at = table + n * pci::MSIX_ENTRY_LEN;
            bar0.w32(at + pci::MSIX_ENTRY_VECTOR_CTRL, pci::MSIX_ENTRY_CTRL_MASKED);
            if n < Irq::ALL.len() as u32 {
                bar0.w64(at + pci::MSIX_ENTRY_ADDR_LO, route.doorbell);
                bar0.w32(at + pci::MSIX_ENTRY_DATA, route.data_base + n);
                bar0.w32(at + pci::MSIX_ENTRY_VECTOR_CTRL, 0);
            }
        }
        // Flush posted table writes before clearing the function mask.
        if bar0.r32(table + pci::MSIX_ENTRY_VECTOR_CTRL) & pci::MSIX_ENTRY_CTRL_MASKED != 0 {
            return Err(HalError::Io);
        }
        dsb();
        ep.try_write32(cap, (header | enabled) & !masked)?;
        if ep.try_read32(cap)? & (masked | enabled) != enabled {
            return Err(HalError::Io);
        }
        self.route = Some(route);
        Ok(())
    }

    pub fn mode(&self) -> Mode {
        if self.route.is_some() { Mode::Msix } else { Mode::Polling }
    }

    /// Enable after the board routes the corresponding MIP vector and GIC SPI.
    pub fn enable(&mut self, irq: Irq) -> bool {
        if self.route.is_none() {
            return false;
        }
        self.enabled |= 1 << irq as u8;
        if let (Irq::Eth, Some(set)) = (irq, Alias::Set.offset(ETH_INTE)) {
            self.bar1.w32(set, ETH_INTE_MAC);
        }
        self.bar1.w32(cfg(irq) + APBS_SET, ENABLE | if irq.is_level() { IACK_EN } else { 0 });
        dsb();
        true
    }

    pub fn disable(&mut self, irq: Irq) {
        self.bar1.w32(cfg(irq) + APBS_CLR, MASK);
        dsb();
        self.enabled &= !(1 << irq as u8);
    }

    pub fn test(&self, irq: Irq) -> bool {
        if self.enabled & (1 << irq as u8) == 0 {
            return false;
        }
        self.bar1.w32(cfg(irq) + APBS_SET, TEST);
        dsb();
        self.bar1.w32(cfg(irq) + APBS_CLR, TEST);
        true
    }

    pub fn acknowledge(&self, irq: Irq) {
        if irq.is_level() && self.enabled & (1 << irq as u8) != 0 {
            dsb();
            self.bar1.w32(cfg(irq) + APBS_SET, IACK);
            dsb();
        }
    }

    pub fn dispatch(&self, intid: u16, service: impl FnOnce(Irq)) -> bool {
        let Some(irq) = self.route.and_then(|route| route.source(intid.into())) else { return false };
        if self.enabled & (1 << irq as u8) == 0 {
            return false;
        }
        service(irq);
        self.acknowledge(irq);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Regs, Timer};
    use crate::pcie::Port;

    fn endpoint() -> Regs {
        let regs = Regs::default();
        regs.set(0x4068, 0x30);
        regs.set(0x8000, 0x0001_1de4);
        regs.set(0x8004, 1 << 20);
        regs.masks.borrow_mut().insert(0x8004, 0xffff);
        regs.set(0x8034, 0x40);
        regs.set(0x8040, 0x6005);
        regs.set(0x8060, (63 << 16) | 0x11);
        regs.set(0x8064, 0x800);
        regs
    }

    #[test]
    fn programs_mip_data_masks_unused_entries_and_rearms_after_service() {
        let regs = endpoint();
        let mut rc = RootPort::new(Port::Pcie2, &regs);
        let table = Regs::default();
        let apb = Regs::default();
        let mut msix = Rp1Msix::polling(&apb);
        assert_eq!(msix.mode(), Mode::Polling);
        assert!(!msix.enable(Irq::Eth));
        assert!(!msix.test(Irq::Eth));
        assert!(!msix.dispatch(166, |_| panic!()));
        assert_eq!(apb.writes.borrow().len(), 61);
        assert_eq!(apb.r32(0x10_8c20), 11);
        msix.install(&mut rc, &table, 0x4000, Route::MIP0).unwrap();
        assert_eq!(msix.mode(), Mode::Msix);
        assert_eq!(regs.r16(0x8004), 0x406);
        assert_eq!(regs.r16(0x8062), 0x803f);
        assert_eq!(Route::MIP0.spi(Irq::Eth), Some(134));
        assert_eq!(Route::MIP0.intid(Irq::Eth), Some(166));
        for n in 0..61 {
            let at = 0x800 + n * 16;
            assert_eq!(table.r32(at), 0xffff_f000);
            assert_eq!(table.r32(at + 4), 0xff);
            assert_eq!(table.r32(at + 8), n);
            assert_eq!(table.r32(at + 12), 0);
        }
        assert_eq!(table.r32(0x800 + 61 * 16 + 12), 1);
        assert_eq!(table.r32(0x800 + 63 * 16 + 12), 1);
        assert!(!msix.dispatch(166, |_| panic!()));
        assert!(msix.enable(Irq::Eth));
        assert_eq!(apb.r32(0x10_8820), 9);
        assert_eq!(apb.r32(0x10_6020), 1, "the MAC's own enable, by its atomic alias");
        assert!(msix.test(Irq::Eth));
        assert_eq!(apb.r32(0x10_8820), 2);
        assert!(msix.dispatch(166, |irq| {
            assert_eq!(irq, Irq::Eth);
            apb.w32(0x10_0020, 7);
        }));
        assert!(apb.writes.borrow().ends_with(&[(0x10_0020, 7), (0x10_8820, 4)]));
        msix.disable(Irq::Eth);
        assert!(!msix.dispatch(166, |_| panic!()));
        assert!(msix.enable(Irq::UsbHost1));
        assert!(msix.dispatch(195, |irq| assert_eq!(irq, Irq::UsbHost1)));
        assert_eq!(apb.writes.borrow().last(), Some(&(0x10_8894, 1)));
        assert!(!msix.dispatch(159, |_| panic!()));
        assert!(!msix.dispatch(221, |_| panic!()));
    }

    #[test]
    fn every_source_has_its_mip0_spi_and_back() {
        for irq in Irq::ALL {
            let intid = 160 + irq as u16;
            assert_eq!(Route::MIP0.intid(irq), Some(intid));
            assert_eq!(Route::MIP0.source(intid.into()), Some(irq));
        }
        for intid in [0, 32, 159, 221, 160 + 256, u32::MAX] {
            assert_eq!(Route::MIP0.source(intid), None);
        }
    }

    #[test]
    fn a_silent_path_goes_back_to_polling() {
        for arrives in [true, false] {
            let regs = endpoint();
            let mut rc = RootPort::new(Port::Pcie2, &regs);
            let (table, apb, clock) = (Regs::default(), Regs::default(), Timer::default());
            let mut msix = Rp1Msix::polling(&apb);
            assert!(!msix.prove(Irq::Eth, &clock, || true), "not installed");
            msix.install(&mut rc, &table, 0x4000, Route::MIP0).unwrap();
            assert!(msix.enable(Irq::Eth));
            let seen = || arrives && clock.now_ns() >= 50_000;
            assert_eq!(msix.prove(Irq::Eth, &clock, seen), arrives);
            assert_eq!(msix.mode(), if arrives { Mode::Msix } else { Mode::Polling });
            assert!(clock.now_ns() <= PROOF_NS);
            let last = *apb.writes.borrow().last().unwrap();
            assert_eq!(last, if arrives { (0x10_8820, IACK) } else { (cfg(Irq::VbusCtrl) + APBS_CLR, MASK) });
            assert_eq!(msix.enable(Irq::Eth), arrives);
        }
    }

    #[test]
    fn invalid_capabilities_leave_polling_available() {
        for (off, value) in [(0x8034, 0), (0x8040, 0x4005), (0x8060, 0x11),
                             (0x8064, 1), (0x8064, 0x3f00), (0x8064, 0xffff_fff8)] {
            let regs = endpoint();
            regs.set(off, value);
            let mut rc = RootPort::new(Port::Pcie2, &regs);
            let table = Regs::default();
            let mut msix = Rp1Msix::polling(Regs::default());
            assert!(msix.install(&mut rc, &table, 0x4000, Route::MIP0).is_err());
            assert_eq!(msix.mode(), Mode::Polling);
            assert!(table.writes.borrow().is_empty());
        }
    }

    #[test]
    fn custom_spi_and_message_bases_do_not_leak_into_each_other() {
        let mut rc = RootPort::new(Port::Pcie2, endpoint());
        let table = Regs::default();
        let mut msix = Rp1Msix::polling(Regs::default());
        let mut route = Route { spi_base: u16::MAX, data_base: 8, ..Route::MIP0 };
        assert_eq!(msix.install(&mut rc, &table, 0x4000, route), Err(HalError::InvalidArg));
        route.spi_base = 192;
        msix.install(&mut rc, &table, 0x4000, route).unwrap();
        assert_eq!(table.r32(0x800 + 60 * 16 + 8), 68);
        assert!(msix.enable(Irq::VbusCtrl));
        assert!(msix.dispatch(284, |irq| assert_eq!(irq, Irq::VbusCtrl)));
    }
}
