//! GIC-400 and the two BCM2712 MSI-X bridges. Register and routing contract in
//! docs/hw-specs/rpi5-bcm2712-soc.md §4.2 and rpi5-rp1-io.md §3.

use makepad_os_core::{
    arm64::TIMER_PPI_INTID, drv::Mmio, dtb::DtbView, hal::{HalError, IrqController},
};

const CTLR: u32 = 0;
const TYPER: u32 = 0x004;
const ISENABLER: u32 = 0x100;
const ICENABLER: u32 = 0x180;
const ICPENDR: u32 = 0x280;
const ICACTIVER: u32 = 0x380;
const IPRIORITYR: u32 = 0x400;
const ITARGETSR: u32 = 0x800;
const ICFGR: u32 = 0xc00;
const SGIR: u32 = 0xf00;
const PMR: u32 = 0x004;
const BPR: u32 = 0x008;
const IAR: u32 = 0x00c;
const EOIR: u32 = 0x010;
const PRIORITIES: u32 = 0xa0a0_a0a0;
const SPECIAL: u32 = 1020;

pub struct GicV2Controller<M> {
    pub dist: M,
    pub cpu: M,
    pub target_mask: fn(usize) -> Option<u8>,
}

impl<M: Mmio> GicV2Controller<M> {
    pub fn lines(&self) -> u32 {
        (32 * ((self.dist.r32(TYPER) & 31) + 1)).min(SPECIAL)
    }

    fn boot_target(&self) -> u8 {
        let mask = self.dist.r8(ITARGETSR);
        if mask == 0 { 1 } else { mask }
    }

    /// Once on the BSP. EL3 owns the security partition. Leave every SPI
    /// masked until its device has installed a handler.
    fn init_distributor(&self) {
        self.dist.w32(CTLR, 0);
        let lines = self.lines();
        let targets = u32::from_ne_bytes([self.boot_target(); 4]);
        for id in (32..lines).step_by(32) {
            let offset = id / 32 * 4;
            let mask = u32::MAX >> (32 - (lines - id).min(32));
            self.dist.w32(ICENABLER + offset, mask);
            self.dist.w32(ICPENDR + offset, mask);
            self.dist.w32(ICACTIVER + offset, mask);
        }
        for id in (32..lines).step_by(4) {
            self.dist.w32(IPRIORITYR + id, PRIORITIES);
            self.dist.w32(ITARGETSR + id, targets);
        }
        for id in (32..lines).step_by(16) {
            self.dist.w32(ICFGR + id / 16 * 4, 0);
        }
        self.dist.w32(CTLR, 1);
    }

    /// Set up a masked SPI. Configuration words are shared, so the BSP
    /// performs this before any secondary starts.
    pub fn route_spi(&self, id: u32, targets: u8, priority: u8, edge: bool) -> Result<(), HalError> {
        if id < 32 || id >= self.lines() || targets == 0 { return Err(HalError::InvalidArg); }
        self.dist.w8(ITARGETSR + id, targets);
        self.dist.w8(IPRIORITYR + id, priority);
        let off = ICFGR + id / 16 * 4;
        let bit = 2 << (id % 16 * 2);
        let cfg = self.dist.r32(off);
        self.dist.w32(off, if edge { cfg | bit } else { cfg & !bit });
        Ok(())
    }

    /// # Safety
    /// Must run with IRQs masked on the core owning this banked interface.
    pub unsafe fn init_cpu(&self) -> Result<(), HalError> {
        self.cpu.w32(CTLR, 0);
        self.dist.w32(ICENABLER, 0xffff_0000);
        self.dist.w32(ICPENDR, 0xffff_0000);
        self.dist.w32(ICACTIVER, u32::MAX);
        self.dist.w32(ISENABLER, 0xffff);
        for i in (0..32).step_by(4) {
            self.dist.w32(IPRIORITYR + i, PRIORITIES);
        }
        self.cpu.w32(PMR, 0xf0);
        self.cpu.w32(BPR, 0);
        self.cpu.w32(CTLR, 1);
        self.enable(TIMER_PPI_INTID);
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        // SAFETY: publish GIC state before enabling IRQ exceptions.
        unsafe { core::arch::asm!("dsb sy", "isb", options(nostack, preserves_flags)) }
        Ok(())
    }

    pub fn send_sgi(&self, mask: u8, vector: u8) {
        if mask == 0 || vector > 15 { return; }
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        // SAFETY: the target must see the sender's stores before taking the SGI.
        unsafe { core::arch::asm!("dsb ishst", options(nostack, preserves_flags)) }
        self.dist.w32(SGIR, (u32::from(mask) << 16) | u32::from(vector));
    }
}

impl<M: Mmio> IrqController for GicV2Controller<M> {
    unsafe fn init(&self) -> Result<(), HalError> {
        self.init_distributor();
        // SAFETY: BSP owns the controller and has IRQs masked at entry.
        unsafe { self.init_cpu() }
    }

    /// The acknowledgement is an opaque token. Only dispatch masks it to
    /// the INTID, leaving the originating CPU bits intact for EOIR.
    fn ack(&self) -> Option<u32> {
        let raw = self.cpu.r32(IAR);
        (raw & 0x3ff < SPECIAL).then_some(raw)
    }
    fn eoi(&self, raw: u32) {
        #[cfg(all(target_arch = "aarch64", target_os = "none"))]
        // SAFETY: finish servicing the device before deactivating its IRQ.
        unsafe { core::arch::asm!("dsb sy", options(nostack, preserves_flags)) }
        self.cpu.w32(EOIR, raw);
    }
    fn enable(&self, id: u32) {
        if id < self.lines() {
            self.dist.w32(ISENABLER + id / 32 * 4, 1 << (id % 32));
        }
    }
    fn disable(&self, id: u32) {
        if id < self.lines() {
            self.dist.w32(ICENABLER + id / 32 * 4, 1 << (id % 32));
        }
    }
    fn send_ipi(&self, slot: u32, vector: u8) {
        if let Some(mask) = (self.target_mask)(slot as usize) {
            self.send_sgi(mask, vector);
        }
    }
}

const DOORBELL: u64 = 0x0000_00ff_ffff_f000;
const CFG_HOST: u32 = 0x20;
const MASK_HOST: u32 = 0x40;
const MASK_VPU: u32 = 0x60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mip {
    pub pa: u64,
    base_id: u32,
    data_offset: u32,
    usable: u64,
}

pub const MIP0: Mip = Mip { pa: 0x10_0013_0000, base_id: 160, data_offset: 0, usable: u64::MAX };
pub const MIP1: Mip = Mip { pa: 0x10_0013_1000, base_id: 279, data_offset: 8, usable: 0xff };

impl Mip {
    /// One GIC SPI range: parent phandle, interrupt specifier, vector count.
    fn with_range(mut self, bytes: &[u8], parent: Option<u32>) -> Option<Self> {
        let mut cells = bytes.as_chunks::<4>().0.iter().copied().map(u32::from_be_bytes);
        if bytes.len() != 20 || cells.next() != parent || cells.next()? != 0 { return None; }
        self.base_id = cells.next()?.checked_add(32)?;
        let flags = cells.next()?;
        let count = cells.next()?;
        if flags & 15 != 1 || count == 0 || count > self.usable.count_ones() || self.base_id.checked_add(count)? > SPECIAL {
            return None;
        }
        self.usable = u64::MAX >> (64 - count);
        Some(self)
    }

    fn exclude(&mut self, id: u32) {
        if let Some(bit) = id.checked_sub(self.base_id).and_then(|n| 1u64.checked_shl(n)) {
            self.usable &= !bit;
        }
    }

    /// Use explicit DT routing where present. V3D has priority over the
    /// provisional MIP1 assignment on revisions where they overlap.
    pub fn discover(dtb: &DtbView) -> [Option<Self>; 2] {
        let mut bridges = [None; 2];
        let parent = dtb.find_by_compatible("arm,gic-400").and_then(|n| n.phandle());
        dtb.find_node(|node| {
            if !node.is_compatible("brcm,bcm2712-mip") || !node.is_enabled() { return false; }
            let Some((pa, len)) = node.reg_translated(0) else { return false };
            let Some((index, bridge)) = [MIP0, MIP1].into_iter().enumerate().find(|(_, m)| m.pa == pa) else { return false };
            if len < 0xc0 { return false; }
            let Some(range) = node.prop("msi-ranges") else { return false };
            let Some(mut bridge) = bridge.with_range(range.value, parent) else { return false };
            if let Some(offset) = node.prop("msi-offset") {
                let Some(data) = offset.as_u32() else { return false };
                if data.checked_add(bridge.usable.count_ones() - 1).is_none() { return false; }
                bridge.data_offset = data;
            }
            bridges[index] = Some(bridge);
            false
        });
        dtb.find_node(|node| {
            if matches!(node.name, "gpu" | "v3d") && node.is_enabled() {
                for id in dtb.interrupts(node).filter_map(|irq| irq.gic_intid()) {
                    for mip in bridges.iter_mut().flatten() { mip.exclude(id); }
                }
            }
            false
        });
        bridges
    }

    /// PCIe MSI-X address, data and corresponding GIC INTID.
    pub fn message(&self, vector: u32) -> Option<(u64, u32, u32)> {
        if self.usable & 1u64.checked_shl(vector)? == 0 { return None; }
        Some((DOORBELL, self.data_offset.checked_add(vector)?, self.base_id + vector))
    }

    /// Set up the bridge with only the requested vectors unmasked, and
    /// keep the GIC lines themselves disabled until the drivers are ready.
    pub fn configure(&self, regs: &impl Mmio, gic: &GicV2Controller<impl Mmio>, unmask: u64) -> Result<(), HalError> {
        if unmask & !self.usable != 0 { return Err(HalError::InvalidArg); }
        for off in [0, 0x10] {
            regs.w32(MASK_HOST + off, u32::MAX);
            regs.w32(MASK_VPU + off, u32::MAX);
        }
        let targets = gic.boot_target();
        for vector in 0..64 {
            if let Some((_, _, id)) = self.message(vector) {
                gic.route_spi(id, targets, 0xa0, true)?;
            }
        }
        for (off, shift) in [(0, 0), (0x10, 32)] {
            regs.w32(CFG_HOST + off, (self.usable >> shift) as u32);
            regs.w32(MASK_HOST + off, !(unmask >> shift) as u32);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    struct Registers {
        words: RefCell<[u32; 1024]>,
        writes: RefCell<Vec<(u32, u32)>>,
    }

    impl Registers {
        fn new() -> Self {
            Self { words: RefCell::new([0; 1024]), writes: RefCell::new(Vec::new()) }
        }
    }

    impl Mmio for Registers {
        fn r8(&self, off: u32) -> u8 { (self.r32(off & !3) >> (off % 4 * 8)) as u8 }
        fn r16(&self, _: u32) -> u16 { unreachable!() }
        fn r32(&self, off: u32) -> u32 {
            assert_eq!(off % 4, 0);
            self.words.borrow()[off as usize / 4]
        }
        fn w8(&self, off: u32, byte: u8) {
            let shift = off % 4 * 8;
            let word = self.r32(off & !3);
            self.w32(off & !3, (word & !(255 << shift)) | (u32::from(byte) << shift));
        }
        fn w16(&self, _: u32, _: u16) { unreachable!() }
        fn w32(&self, off: u32, value: u32) {
            assert_eq!(off % 4, 0);
            self.writes.borrow_mut().push((off, value));
            self.words.borrow_mut()[off as usize / 4] = value;
        }
    }

    fn controller() -> GicV2Controller<Registers> {
        let dist = Registers::new();
        dist.w32(0x004, 9); // 320 INTIDs.
        dist.w32(0x800, 4);
        GicV2Controller {
            dist, cpu: Registers::new(),
            target_mask: |slot| [4, 1, 8, 2].get(slot).copied(),
        }
    }

    #[test]
    fn distributor_initializes_every_spi_and_keeps_private_state_banked() {
        let gic = controller();
        let d = &gic.dist;
        d.w32(0xc08, u32::MAX);
        d.writes.borrow_mut().clear();
        // SAFETY: the exclusively owned mock has no real interrupts.
        unsafe { gic.init().unwrap() };
        assert_eq!(gic.lines(), 320);
        assert_eq!(d.writes.borrow()[0], (0, 0));
        assert_eq!(d.r32(0), 1);
        for id in (32..320).step_by(32) {
            for base in [0x180, 0x280, 0x380] {
                assert_eq!(d.r32(base + id / 8), u32::MAX);
            }
        }
        for id in 32..320 {
            assert_eq!(d.r8(0x800 + id), 4);
            assert_eq!(d.r8(0x400 + id), 0xa0);
            assert_eq!(d.r32(0xc00 + 4 * (id / 16)), 0);
        }
        assert_eq!(d.r32(0x800 + 320), 0);
        assert_eq!(d.r32(0x800), 4);
        assert_eq!(d.r32(0x180), 0xffff_0000);
        assert_eq!(d.r32(0x280), 0xffff_0000);
        assert!(d.writes.borrow().contains(&(0x100, 0xffff)));
        assert_eq!(d.r32(0x100), 1 << 30);
        assert_eq!(gic.cpu.writes.borrow().as_slice(), &[(0, 0), (4, 0xf0), (8, 0), (0, 1)]);

        d.writes.borrow_mut().clear();
        // SAFETY: simulate the same initialization on an idle secondary.
        unsafe { gic.init_cpu().unwrap() };
        assert!(d.writes.borrow().iter().all(|&(off, _)| {
            matches!(off, 0x100 | 0x180 | 0x280 | 0x380 | 0x400..=0x41c)
        }));
        assert_eq!(d.r32(0x41c), 0xa0a0_a0a0);
        assert_eq!(d.r32(0x100), 1 << 30);
    }

    #[test]
    fn spi_configuration_changes_one_line_and_bounds_registers() {
        let gic = controller();
        let d = &gic.dist;
        d.w32(4, 31);
        gic.init_distributor();
        assert_eq!(gic.lines(), 1020);
        assert_eq!(d.r32(0x1fc), 0x0fff_ffff);
        assert_eq!(d.r32(0x800 + 1020), 0);
        gic.route_spi(161, 0b110, 0x90, true).unwrap();
        gic.route_spi(162, 1, 0x80, true).unwrap();
        assert_eq!(d.r32(0x8a0), 0x0401_0604);
        assert_eq!(d.r32(0x4a0), 0xa080_90a0);
        assert_eq!(d.r32(0xc28), 0x28);
        gic.route_spi(161, 1, 0x90, false).unwrap();
        assert_eq!(d.r32(0xc28), 0x20);
        gic.enable(162);
        gic.disable(161);
        assert_eq!(d.r32(0x114), 4);
        assert_eq!(d.r32(0x194), 2);
        d.writes.borrow_mut().clear();
        gic.enable(1020);
        gic.disable(u32::MAX);
        assert_eq!(gic.route_spi(30, 1, 0, true), Err(HalError::InvalidArg));
        assert_eq!(gic.route_spi(1020, 1, 0, true), Err(HalError::InvalidArg));
        assert!(d.writes.borrow().is_empty());
    }

    #[test]
    fn sgi_uses_target_list_and_eoi_retains_source_cpu() {
        let gic = controller();
        gic.send_ipi(2, 1);
        assert_eq!(gic.dist.r32(0xf00), 0x8_0001);
        gic.send_sgi(0x0b, 15);
        gic.send_ipi(4, 1);
        gic.send_sgi(1, 16);
        gic.send_sgi(0, 1);
        assert_eq!(gic.dist.r32(0xf00), 0xb_000f);
        for cpu in 0..8 {
            let token = (cpu << 10) | 1;
            gic.cpu.w32(0x0c, token);
            let raw = gic.ack().unwrap();
            assert_eq!(raw & 0x3ff, 1);
            gic.eoi(raw);
            assert_eq!(gic.cpu.r32(0x10), token);
        }
        for id in 1020..=1023 {
            gic.cpu.w32(0x0c, (3 << 10) | id);
            assert_eq!(gic.ack(), None);
        }
    }

    #[test]
    fn mip0_configures_both_banks_and_routes_msix_messages() {
        let gic = controller();
        let regs = Registers::new();
        MIP0.configure(&regs, &gic, (1 << 6) | (1 << 36)).unwrap();
        assert_eq!(regs.r32(0x20), u32::MAX);
        assert_eq!(regs.r32(0x30), u32::MAX);
        assert_eq!(regs.r32(0x40), !(1 << 6));
        assert_eq!(regs.r32(0x50), !(1 << 4));
        assert_eq!(regs.r32(0x60), u32::MAX);
        assert_eq!(regs.r32(0x70), u32::MAX);
        for off in [0xc28, 0xc2c, 0xc30, 0xc34] { assert_eq!(gic.dist.r32(off), 0xaaaa_aaaa); }
        assert_eq!(MIP0.message(6), Some((0xff_ffff_f000, 6, 166)));
        assert_eq!(MIP0.message(63), Some((0xff_ffff_f000, 63, 223)));
        assert_eq!(MIP0.message(64), None);
    }

    #[test]
    fn mip1_excludes_gpu_spis_and_keeps_offset() {
        let gic = controller();
        let regs = Registers::new();
        let mut mip = MIP1;
        mip.exclude(281);
        mip.exclude(282);
        mip.exclude(160);
        assert_eq!(mip.message(0), Some((0xff_ffff_f000, 8, 279)));
        assert_eq!(mip.message(7), Some((0xff_ffff_f000, 15, 286)));
        assert_eq!(mip.message(2), None);
        assert_eq!(mip.message(8), None);
        assert_eq!(mip.configure(&regs, &gic, 4), Err(HalError::InvalidArg));
        assert!(regs.writes.borrow().is_empty());
        mip.configure(&regs, &gic, 0x80).unwrap();
        assert_eq!(regs.r32(0x20), 0xf3);
        assert_eq!(regs.r32(0x30), 0);
        assert_eq!(regs.r32(0x40), !0x80);
        assert_eq!(regs.r32(0x50), u32::MAX);
        assert_eq!(gic.dist.r32(0xc44), 0x2a82_8000);
    }

    #[test]
    fn mip_range_requires_rising_spi_and_bounded_vector_count() {
        let range = |kind, spi, flags, n| [3u32, kind, spi, flags, n].into_iter().flat_map(u32::to_be_bytes).collect::<Vec<_>>();
        let bytes = range(0, 252, 1, 4);
        let bridge = MIP1.with_range(&bytes, Some(3)).unwrap();
        assert_eq!(bridge.message(3), Some((0xff_ffff_f000, 11, 287)));
        assert_eq!(bridge.message(4), None);
        assert_eq!(MIP1.with_range(&bytes, Some(1)), None);
        assert_eq!(MIP1.with_range(&bytes[..19], Some(3)), None);
        for bad in [range(1, 3, 1, 4), range(0, 247, 4, 8), range(0, 247, 1, 9), range(0, u32::MAX, 1, 8)] {
            assert_eq!(MIP1.with_range(&bad, Some(3)), None);
        }
    }
}
