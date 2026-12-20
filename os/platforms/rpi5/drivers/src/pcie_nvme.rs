//! External FFC controller, docs/hw-specs/rpi5-bcm2712-soc.md §4.5.
//! Keep PCIe1's outbound BAR translation separate from its inbound queue/PRP mapping.

use makepad_os_core::drv::{Clock, DmaAlloc, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::nvme;
use makepad_os_core::pci::{self, ConfigAccess};
use crate::dma::{Mapped, NvmeDma};
use crate::pcie::{ColdLink, RootPort, Window};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Rpi5NvmeProbe {
    pub bar0: Window,
    pub vendor: u16,
    pub device: u16,
    inbound: Window,
}

impl Rpi5NvmeProbe {
    /// Requires exclusive handoff of the endpoint. Size BAR0 with decode
    /// disabled. Keep a warm assignment intact, even on an unsupported SSD.
    pub fn discover(
        root: &mut RootPort<impl Mmio>, ranges: &[Window], dma: Window,
        cold: Option<ColdLink>, clock: &impl Clock,
    ) -> Result<Self, HalError> {
        if let Some(c) = cold {
            let out = c.outbound;
            if !ranges.iter().any(|r| r.bus_to_cpu(out.bus, out.len) == Some(out.cpu)) {
                return Err(HalError::NotMapped);
            }
        }
        let trained = root.prepare_external(dma, cold, clock)?;
        let cfg = root.config(1, 0, 0)?;
        let id = cfg.try_read32(pci::PCI_VENDOR_ID)?;
        let vendor = id as u16;
        if matches!(vendor, 0 | 0xffff) || cfg.try_read32(pci::PCI_CLASS_REV)? >> 8 != 0x010802 {
            return Err(HalError::NotFound);
        }
        let low = cfg.try_read32(pci::PCI_BAR0)?;
        if !matches!(low & 7, 0 | 4) {
            return Err(HalError::Unsupported);
        }
        let old_cmd = cfg.read16(pci::PCI_COMMAND);
        let traffic = pci::PCI_CMD_MEM_SPACE | pci::PCI_CMD_BUS_MASTER;
        if old_cmd == u16::MAX {
            return Err(HalError::Io);
        }
        cfg.try_write32(pci::PCI_COMMAND, u32::from(old_cmd & !traffic))?;
        let mapping = (|| {
            if cfg.read16(pci::PCI_COMMAND) & traffic != 0 {
                return Err(HalError::Io);
            }
            let (bar, _) = pci::probe_bar(&cfg, 0);
            if bar.size <= u64::from(nvme::reg::DOORBELLS) || !bar.size.is_power_of_two() {
                return Err(HalError::Unsupported);
            }
            if !trained {
                return Window::bar(ranges, bar.phys, bar.size);
            }
            let out = cold.ok_or(HalError::InvalidArg)?.outbound;
            let bus = out.bus.max(bar.size).checked_next_multiple_of(bar.size).ok_or(HalError::NoSpace)?;
            let mapping = Window::bar(&[out], bus, bar.size)?;
            let wide = bar.flags & pci::PCI_BAR_64BIT != 0;
            if bus > u32::MAX as u64 && (!wide || bar.flags & pci::PCI_BAR_PREFETCH == 0) {
                return Err(HalError::Unsupported);
            }
            if wide {
                cfg.try_write32(pci::PCI_BAR0 + 4, (bus >> 32) as u32)?;
            }
            cfg.try_write32(pci::PCI_BAR0, bus as u32 | (low & 15))?;
            if cfg.try_read32(pci::PCI_BAR0)? & !15 != bus as u32
                || wide && cfg.try_read32(pci::PCI_BAR0 + 4)? != (bus >> 32) as u32
            {
                return Err(HalError::Io);
            }
            Ok(mapping)
        })();
        if mapping.is_err() && !trained {
            cfg.try_write32(pci::PCI_COMMAND, u32::from(old_cmd))?;
        }
        let bar0 = mapping?;
        if !pci::enable_traffic(&cfg, true, true) {
            return Err(HalError::Io);
        }
        Ok(Self { bar0, vendor, device: (id >> 16) as u16, inbound: dma })
    }

    /// The backing pool exposes CPU physical, page-aligned NormalNcDma pages.
    pub fn dma<A: DmaAlloc>(&self, pool: A) -> NvmeDma<A> {
        NvmeDma { pool, window: self.inbound }
    }

    pub fn dma_addr(&self, pa: u64, len: u64) -> Option<u64> {
        self.inbound.cpu_to_bus(pa, len)
    }

    /// Translate caller-owned page frames without allocating or modifying the
    /// original list. Pass controller.prp_list() and reusable bus-address scratch.
    pub fn build_prps(
        &self, pages: &[u64], first_offset: u32, scratch: &mut [u64], list: &Mapped<impl DmaMem, u64>,
    ) -> Result<(u64, u64), HalError> {
        let bus = scratch.get_mut(..pages.len()).ok_or(HalError::NoSpace)?;
        for (&pa, slot) in pages.iter().zip(bus.iter_mut()) {
            *slot = self.dma_addr(pa, nvme::PAGE_SIZE as u64).ok_or(HalError::NotMapped)?;
        }
        nvme::build_prps(bus, first_offset, list)
    }

    /// Map bar0.cpu for bar0.len bytes as Device memory before calling.
    pub fn start<M: Mmio, A: DmaAlloc>(
        &self, mmio: M, dma: &mut NvmeDma<A>, clock: &impl Clock,
    ) -> Result<nvme::Controller<M, NvmeDma<A>>, HalError> {
        if dma.window != self.inbound || nvme::bar_len_needed(mmio.r64(nvme::reg::CAP)) > self.bar0.len {
            return Err(HalError::NotMapped);
        }
        nvme::Controller::start(mmio, dma, clock)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{Buffer, Pool, Regs, Timer};
    use crate::pcie::{Perst, Port};
    use core::cell::RefCell;
    use nvme::reg;

    const OUT: Window = Window { cpu: 0x1b_0120_0000, bus: 0x8000_0000, len: 0x40_0000 };
    const DMA: Window = Window { cpu: 0x10_0000, bus: 0x08_0000_0000, len: 0x10_0000 };
    // Synthetic board settings. These are not defaults for silicon.
    const COLD: ColdLink = ColdLink {
        perst: Perst { offset: 0x9210, bit: 3, release_high: false },
        bar2_size_code: 5, scb0_size_code: 6, outbound: OUT, timeout_ns: 2_000_000,
    };

    fn ssd(warm: bool) -> Regs {
        let regs = Regs::default();
        regs.set(0x8000, 0x5678_1234);
        regs.set(0x8008, 0x0108_0201);
        regs.set(0x8010, 4);
        regs.masks.borrow_mut().insert(0x8010, 0xffff_c000);
        regs.set(0x9210, 0x18);
        if warm {
            regs.set(0x4068, 0x30);
            regs.set(0x4034, 5);
            regs.set(0x4038, 8);
            regs.set(0x40ac, 0x10_0001);
            regs.set(0x8004, 7);
            regs.set(0x8010, 0x8000_8004);
        }
        regs
    }

    struct Training<'a>(&'a Regs, Timer);

    impl Clock for Training<'_> {
        fn now_ns(&self) -> u64 { self.1.now_ns() }
        fn wait(&self, ns: u64) {
            if self.now_ns() < 100_000_000 {
                assert!(self.0.writes.borrow().is_empty());
                self.1.wait(ns / 2); // The clock may wake early.
                if ns == 1 { self.1.wait(1); }
            } else {
                assert_eq!(self.0.r32(0x9210), 0x10);
                self.1.wait(ns);
                self.0.set(0x4068, 0xb0);
            }
        }
    }

    #[test]
    fn cold_link_maps_window_bridge_and_64_bit_bar_in_order() {
        let regs = ssd(false);
        let mut rc = RootPort::new(Port::Pcie1, &regs);
        let clock = Training(&regs, Timer::default());
        let probe = Rpi5NvmeProbe::discover(&mut rc, &[OUT], DMA, Some(COLD), &clock).unwrap();
        assert_eq!(clock.now_ns(), 101_000_000);
        assert_eq!(regs.writes.borrow()[0], (0x9210, 0x10));
        assert_eq!(regs.r64(0x400c), OUT.bus);
        assert_eq!(regs.r32(0x4070), 0x0150_0120);
        assert_eq!(regs.r32(0x4080), 0x1b);
        assert_eq!(regs.r32(0x4084), 0x1b);
        assert_eq!(regs.r64(0x4034), DMA.bus | 5);
        assert_eq!(regs.r64(0x40ac), DMA.cpu | 1);
        assert_eq!(regs.r32(0x4008), 6 << 27 | 0x3000);
        assert_eq!(regs.r32(0x18), 0x0001_0100);
        assert_eq!(regs.r32(0x20), 0x8030_8000);
        assert_eq!(regs.r32(4), 6);
        assert_eq!(regs.r32(0x8004), 6);
        assert_eq!(regs.r64(0x8010), OUT.bus | 4);
        assert_eq!(probe.bar0, Window { len: 0x4000, ..OUT });
    }

    #[test]
    fn high_prefetchable_window_and_32_bit_bar_rules() {
        let high = Window { cpu: 0x18_0000_0000, bus: 0x04_0000_0000, len: 0x20_0000 };
        for (window, flags) in [(high, 12), (high, 0), (OUT, 0)] {
            let regs = ssd(false);
            regs.set(0x8010, flags);
            let mut rc = RootPort::new(Port::Pcie1, &regs);
            let clock = Training(&regs, Timer::default());
            let cold = ColdLink { outbound: window, ..COLD };
            let result = Rpi5NvmeProbe::discover(&mut rc, &[window], DMA, Some(cold), &clock);
            if window == high && flags == 0 {
                assert_eq!(result, Err(HalError::Unsupported));
                assert_eq!(regs.r32(0x8004), 0);
                continue;
            }
            assert_eq!(result.unwrap().bar0.cpu, window.cpu);
            if window == high {
                assert_eq!(regs.r32(0x24), 0x0011_0001);
                assert_eq!(regs.r32(0x28), 4);
                assert_eq!(regs.r32(0x2c), 4);
                assert_eq!(regs.r64(0x8010), high.bus | 12);
            } else {
                assert!(!regs.writes.borrow().iter().any(|&(off, _)| off == 0x8014));
            }
        }
    }

    #[test]
    fn cold_timeout_and_invalid_windows_never_touch_endpoint() {
        let regs = ssd(false);
        let mut rc = RootPort::new(Port::Pcie1, &regs);
        let clock = Timer::default();
        assert_eq!(rc.prepare_external(DMA, None, &clock), Err(HalError::NotFound));
        let bad = ColdLink { perst: Perst { offset: 0x8004, ..COLD.perst }, ..COLD };
        assert_eq!(rc.prepare_external(DMA, Some(bad), &clock), Err(HalError::InvalidArg));
        assert_eq!(Rpi5NvmeProbe::discover(&mut rc, &[], DMA, Some(COLD), &clock), Err(HalError::NotMapped));
        assert!(regs.writes.borrow().is_empty());
        assert_eq!(rc.prepare_external(DMA, Some(COLD), &clock), Err(HalError::Io));
        assert_eq!(clock.now_ns(), 102_000_000);
        assert_eq!(&*regs.writes.borrow(), &[(0x9210, 0x10)]);
    }

    #[test]
    fn failed_window_readback_keeps_bus_master_off() {
        let regs = ssd(false);
        regs.masks.borrow_mut().insert(0x4080, 0);
        let mut rc = RootPort::new(Port::Pcie1, &regs);
        let clock = Training(&regs, Timer::default());
        assert_eq!(rc.prepare_external(DMA, Some(COLD), &clock), Err(HalError::Io));
        assert_eq!(regs.r32(4), 0);
        assert!(!regs.writes.borrow().iter().any(|&(off, _)| off == 0x9000));
    }

    #[test]
    fn identity_dma_preserves_the_page_address_and_checks_the_end() {
        let regs = ssd(true);
        regs.set(0x4038, 0);
        regs.set(0x40ac, 1);
        let mut rc = RootPort::new(Port::Pcie1, &regs);
        let identity = Window { cpu: 0, bus: 0, len: 1 << 36 };
        let probe = Rpi5NvmeProbe::discover(&mut rc, &[OUT], identity, None, &Timer::default()).unwrap();
        let mut dma = probe.dma(Pool::new(identity.len - 4096));
        let page = dma.alloc(4096, false).unwrap();
        assert_eq!(page.bus(), identity.len - 4096);
        assert_eq!(probe.dma_addr(page.bus(), 4097), None);
        dma.free(page);
        assert!(matches!(dma.alloc(4096, false), Err(HalError::NotMapped)));
    }

    #[test]
    fn warm_handoff_keeps_assignment_and_rejects_mismatches() {
        let regs = ssd(true);
        let mut rc = RootPort::new(Port::Pcie1, &regs);
        let clock = Timer::default();
        let other = Window { bus: 0, ..DMA };
        assert_eq!(Rpi5NvmeProbe::discover(&mut rc, &[OUT], other, None, &clock), Err(HalError::NotMapped));
        assert!(regs.writes.borrow().is_empty());
        regs.set(0x8008, 0x0108_0100);
        assert_eq!(Rpi5NvmeProbe::discover(&mut rc, &[OUT], DMA, None, &clock), Err(HalError::NotFound));
        assert!(regs.writes.borrow().iter().all(|&(off, _)| off == 0x9000));
        regs.set(0x8008, 0x0108_0200);
        assert_eq!(Rpi5NvmeProbe::discover(&mut rc, &[], DMA, None, &clock), Err(HalError::NotMapped));
        assert_eq!(regs.r32(0x8004), 7);
        let probe = Rpi5NvmeProbe::discover(&mut rc, &[OUT], DMA, Some(COLD), &clock).unwrap();
        assert_eq!(probe.bar0.cpu, OUT.cpu + 0x8000);
        assert_eq!(probe.vendor, 0x1234);
        assert_eq!(regs.r64(0x8010), 0x8000_8004);
        assert_eq!(regs.r32(0x8004), 7);
        assert!(regs.writes.borrow().iter().all(|&(off, _)| (0x8000..=0x9000).contains(&off)));
        assert_eq!(clock.now_ns(), 0);
        let mut dma = probe.dma(Pool::new(DMA.cpu));
        let bar = Regs::default();
        bar.set(4, 15); // Doorbell stride exceeds the BAR.
        assert_eq!(probe.start(bar, &mut dma, &clock).err(), Some(HalError::NotMapped));
        assert!(dma.into_inner().buffers.is_empty());
    }

    struct Shared<'a>(&'a RefCell<Pool>);

    impl DmaAlloc for Shared<'_> {
        type Buf = Buffer;
        fn alloc(&mut self, size: usize, low: bool) -> Result<Buffer, HalError> {
            self.0.borrow_mut().alloc(size, low)
        }
        fn free(&mut self, buf: Buffer) { self.0.borrow_mut().free(buf); }
    }

    /// Complete core's admin commands from device-visible queue addresses.
    struct Admin<'a>(&'a RefCell<Pool>, Regs);

    impl Mmio for Admin<'_> {
        fn r8(&self, _: u32) -> u8 { unreachable!() }
        fn r16(&self, _: u32) -> u16 { unreachable!() }
        fn w8(&self, _: u32, _: u8) { unreachable!() }
        fn w16(&self, _: u32, _: u16) { unreachable!() }
        fn r32(&self, off: u32) -> u32 { self.1.r32(off) }
        fn w32(&self, off: u32, value: u32) {
            self.1.w32(off, value);
            if off == reg::CC {
                self.1.set(reg::CSTS, value & 1);
            }
            if off == reg::DOORBELLS {
                let pool = self.0.borrow();
                let bus = |i: usize| DMA.bus + pool.buffers[i].bus() - DMA.cpu;
                assert_eq!(self.r64(reg::ASQ), bus(0));
                assert_eq!(self.r64(reg::ACQ), bus(1));
                let at = (value as usize - 1) * nvme::SQE_LEN;
                let command = pool.buffers[0].r32(at);
                let pointer = pool.buffers[0].r64(at + 24);
                match command as u8 {
                    nvme::ADMIN_IDENTIFY => assert_eq!(pointer, bus(4)),
                    nvme::ADMIN_CREATE_CQ => assert_eq!(pointer, bus(3)),
                    nvme::ADMIN_CREATE_SQ => assert_eq!(pointer, bus(2)),
                    nvme::ADMIN_SET_FEATURES => assert_eq!(pointer, 0),
                    _ => panic!("unexpected admin command"),
                }
                pool.buffers[1].w32((value as usize - 1) * nvme::CQE_LEN + 12, 1 << 16 | command >> 16);
            }
        }
    }

    #[test]
    fn core_admin_and_prps_use_pcie1_dma_ranges() {
        let mut rc = RootPort::new(Port::Pcie1, ssd(true));
        let clock = Timer::default();
        let probe = Rpi5NvmeProbe::discover(&mut rc, &[OUT], DMA, None, &clock).unwrap();
        let pool = RefCell::new(Pool::new(DMA.cpu));
        let mut dma = probe.dma(Shared(&pool));
        let bar = Admin(&pool, Regs::default());
        bar.1.set(reg::CAP, 63);
        bar.1.set(reg::CAP + 4, 1 << 5);
        let ctl = probe.start(&bar, &mut dma, &clock).unwrap();
        assert!(ctl.is_live());
        assert_eq!(bar.r32(reg::DOORBELLS), 4);
        let list = ctl.prp_list();
        let mut scratch = [0; 3];
        let pages = [DMA.cpu + 0x8000, DMA.cpu + 0x9000, DMA.cpu + 0xa000];
        let prps = probe.build_prps(&pages, 4, &mut scratch, list).unwrap();
        assert_eq!(prps, (DMA.bus + 0x8004, DMA.bus + 0x5000));
        assert_eq!(list.r64(0), DMA.bus + 0x9000);
        assert_eq!(list.r64(8), DMA.bus + 0xa000);
        assert_eq!(probe.build_prps(&[0], 0, &mut scratch, list), Err(HalError::NotMapped));
        assert_eq!(probe.build_prps(&pages, 0, &mut [], list), Err(HalError::NoSpace));
        assert!(ctl.release(&mut dma, &clock));
        assert_eq!(pool.borrow().freed.len(), 6);
    }
}
