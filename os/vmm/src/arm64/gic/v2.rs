//! The GICv2: a distributor and a memory-mapped CPU interface, for a CPU whose guests cannot
//! use the `ICC_*_EL1` system registers. No Security Extensions, EOImode 0 only.
//!
//! The distributor banks the first 32 interrupts per CPU, and the CPU interface is at the same
//! address for each of them, so every access needs the vCPU that made it.

use super::{Gic, Version};
use crate::boot_linux_arm64::boot_regs;
use crate::guest_mem::GuestMemory;
use crate::{HypervisorBackend, VmmError};
use makepad_os_core::hv::{sysreg_key, VcpuExitReason, VcpuRunState};

/// `GICD_ITARGETSR` and `GICD_SGIR` name CPUs in 8 bits.
pub const MAX_CPUS: usize = 8;
pub const GICD_V2_SIZE: u64 = 0x1000;
/// The CPU interface with its second page, `GICC_DIR`.
pub const GICC_SIZE: u64 = 0x2000;
/// `GICD_IIDR` and `GICC_IIDR`: implementer Arm; architecture version 2 in the latter.
const GICD_IIDR: u64 = 0x43b;
const GICC_IIDR: u64 = 0x2_043b;
/// `GICD_ICPIDR2`: architecture revision 2.
const PIDR2_GICV2: u64 = 0x20;
/// SGIs are edge-triggered and only `GICD_SGIR` makes them pending.
const SGIS: u64 = 0xffff;
const SGI_CONFIG: u64 = 0xaaaa_aaaa;

impl Gic {
    pub(super) fn mmio_v2(&mut self, id: usize, addr: u64, size: usize, write: Option<u64>) -> Option<u64> {
        let offset = addr.wrapping_sub(self.gicd);
        if offset < GICD_V2_SIZE {
            return Some(self.distributor(id, offset, size, write));
        }
        let offset = addr.wrapping_sub(self.gicr);
        (offset < GICC_SIZE).then(|| self.cpu_interface(id, offset, write))
    }

    fn distributor(&mut self, id: usize, offset: u64, size: usize, write: Option<u64>) -> u64 {
        match offset {
            0x000 => {
                if let Some(value) = write { self.control = value as u32 & 1; }
                u64::from(self.control)
            }
            0x004 => 1 | (self.cpu.len() as u64 - 1) << 5,
            0x008 => GICD_IIDR,
            0x080..=0x0ff => 0, // no Security Extensions
            0x200 | 0x280 => self.cpu[id].lines.access(offset, size, write.map(|value| value & !SGIS)),
            0x204 | 0x284 if write.is_none() => u64::from(self.spi.pending | self.levels),
            0x100 | 0x180 | 0x300 | 0x380 | 0x400..=0x41f => self.cpu[id].lines.access(offset, size, write),
            0x104..=0x384 => self.spi.access(offset - 4, size, write),
            0x420..=0x43f => self.spi.access(offset - 32, size, write),
            // The private interrupts' targets read as the CPU that asks: how a driver learns its bit.
            0x800..=0x81f => (0..size.min(4)).fold(0, |value, i| value | 1 << (id + 8 * i)),
            0x820..=0x83f => self.targets(offset as usize - 0x820, size, write),
            0xc00 => SGI_CONFIG,
            0xc04 => self.cpu[id].lines.access(offset, size, write),
            0xc08 | 0xc0c => self.spi.access(offset - 8, size, write),
            0xf00 => {
                if let Some(value) = write { self.send(id, value); }
                0
            }
            0xfe8 => PIDR2_GICV2,
            _ => 0,
        }
    }

    /// `GICD_ITARGETSR` of the SPIs from `32 + first`, one byte each.
    fn targets(&mut self, first: usize, size: usize, write: Option<u64>) -> u64 {
        let cpus = (1u64 << self.cpu.len()) - 1;
        let Some(routes) = self.route.get_mut(first..first + size) else { return 0 };
        routes.iter_mut().enumerate().fold(0, |all, (i, route)| {
            if let Some(value) = write { *route = value >> (8 * i) & cpus; }
            all | *route << (8 * i)
        })
    }

    /// `GICD_SGIR`: an SGI to a list of CPUs, to all others, or to vCPU `source` itself.
    fn send(&mut self, source: usize, request: u64) {
        let irq = request as usize & 15;
        let targets = match request >> 24 & 3 {
            0 => request >> 16 & 0xff,
            1 => !(1 << source),
            2 => 1 << source,
            _ => 0,
        };
        for (id, cpu) in self.cpu.iter_mut().enumerate() {
            if targets >> id & 1 != 0 {
                cpu.sources[irq] |= 1 << source;
                cpu.lines.pending |= 1 << irq;
            }
        }
    }

    fn cpu_interface(&mut self, id: usize, offset: u64, write: Option<u64>) -> u64 {
        match (offset, write) {
            (0x00, _) => {
                if let Some(value) = write { self.cpu[id].enabled = value & 1 != 0; }
                u64::from(self.cpu[id].enabled)
            }
            (0x04, _) => {
                if let Some(value) = write { self.cpu[id].pmr = value as u8; }
                u64::from(self.cpu[id].pmr)
            }
            (0x0c, None) => {
                let irq = self.acknowledge(id);
                let Some(sources) = self.cpu[id].sources.get_mut(irq as usize) else { return u64::from(irq) };
                // An SGI is acknowledged once for each CPU that sent it.
                let source = sources.trailing_zeros() & 7;
                *sources &= !(1 << source);
                if *sources != 0 { self.cpu[id].lines.pending |= 1 << irq; }
                u64::from(irq | source << 10)
            }
            (0x10, Some(value)) => {
                self.end(id, value as u32 & 0x3ff);
                0
            }
            (0x14, None) => match self.cpu[id].running {
                Some(irq) => u64::from(self.bank(id, irq).priority[irq as usize % 32]),
                None => 0xff,
            },
            (0x18, None) => {
                let irq = self.pending(id).unwrap_or(1023);
                let source = self.cpu[id].sources.get(irq as usize).map_or(0, |sources| sources.trailing_zeros() & 7);
                u64::from(irq | source << 10)
            }
            (0xfc, None) => GICC_IIDR,
            _ => 0, // no binary point or active priorities: interrupts do not nest
        }
    }
}

/// `MRS X1, ID_AA64PFR0_EL1`; `HVC #0`; `B .`
const READ_PFR0: [u32; 3] = [0xd520_0001 | (sysreg_key(3, 0, 0, 4, 0) as u32) << 5, 0xd400_0002, 0x1400_0000];

/// Asks the CPU which GIC its guests have: Linux tests `ID_AA64PFR0_EL1.GIC` before it looks at
/// the device tree, and uses the system registers wherever the field is set. The hypervisor
/// clears it when guests cannot use them, so vCPU 0 reads it here, from the last page of `ram`,
/// before it boots. The caller sets the vCPU's registers afterwards.
pub fn discover<B: HypervisorBackend + ?Sized>(hv: &mut B, mem: &mut GuestMemory, ram: std::ops::Range<u64>) -> Result<Version, VmmError> {
    let code = ram.end - 4096;
    let bytes = READ_PFR0.map(u32::to_le_bytes);
    mem.write_bytes(code, bytes.as_flattened())?;
    hv.set_regs_arm64(0, &boot_regs(0, code, 0))?;
    let mut run = VcpuRunState::default();
    // A host interrupt ends an entry early; the read itself needs one undisturbed entry.
    for _ in 0..1000 {
        hv.run(0, &mut run)?;
        match VcpuExitReason::from_u32(run.exit_reason) {
            Some(VcpuExitReason::Interrupted) => run = VcpuRunState::default(),
            Some(VcpuExitReason::Hvc) => {
                mem.fill(code, 4096, 0)?;
                return Ok(if run.data >> 24 & 0xf == 0 { Version::V2 } else { Version::V3 });
            }
            _ => break,
        }
    }
    Err(VmmError::Config("the guest could not read its ID registers"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64::gic::VTIMER;
    use crate::snapshot::round_trip;

    const GICD: u64 = 0x0800_0000;
    const GICC: u64 = 0x0801_0000;

    /// A GIC as Linux sets it up: distributor and CPU interfaces on, everything unmasked.
    fn running(cpus: usize) -> Gic {
        let mut gic = Gic::new_v2(cpus, GICD, GICC);
        for id in 0..cpus {
            gic.mmio_from(id, GICD + 0x100, 4, Some(0xffff_ffff));
            gic.mmio_from(id, GICC + 4, 4, Some(0xf0));
            gic.mmio_from(id, GICC, 4, Some(1));
        }
        gic.mmio_from(0, GICD, 4, Some(1));
        gic
    }

    fn read(gic: &mut Gic, id: usize, addr: u64) -> u64 { gic.mmio_from(id, addr, 4, None).unwrap() }
    fn iar(gic: &mut Gic, id: usize) -> u64 { read(gic, id, GICC + 0xc) }
    fn eoi(gic: &mut Gic, id: usize, value: u64) { gic.mmio_from(id, GICC + 0x10, 4, Some(value)); }

    #[test]
    fn gicv2_identifies_itself_and_banks_the_cpu_mask() {
        let mut gic = Gic::new_v2(4, GICD, GICC);
        assert_eq!(read(&mut gic, 0, GICD + 4), 0x61); // 64 interrupts, 4 CPUs
        assert_eq!(read(&mut gic, 0, GICD + 0xfe8), 0x20);
        assert_eq!(read(&mut gic, 0, GICC + 0xfc) & 0xf_0fff, 0x2_043b);
        for id in 0..4 {
            assert_eq!(read(&mut gic, id, GICD + 0x800), 0x0101_0101 << id);
            assert_eq!(gic.mmio_from(id, GICD + 0x803, 1, None), Some(1 << id));
        }
        // SPI targets keep the CPUs there are, by word or byte.
        assert_eq!(gic.mmio_from(0, GICD + 0x820, 4, Some(0xff01_0204)), Some(0x0f01_0204));
        assert_eq!(gic.mmio_from(0, GICD + 0x821, 1, Some(8)), Some(8));
        assert_eq!(read(&mut gic, 0, GICD + 0x820), 0x0f01_0804);
        // Triggers read back as written, SGIs always edge; groups do not exist.
        assert_eq!(gic.mmio_from(0, GICD + 0xc00, 4, Some(0)), Some(0xaaaa_aaaa));
        for config in [GICD + 0xc04, GICD + 0xc08, GICD + 0xc0c] {
            gic.mmio_from(1, config, 4, Some(8));
            assert_eq!(read(&mut gic, 1, config), 8);
        }
        assert_eq!(read(&mut gic, 0, GICD + 0xc04), 0);
        assert_eq!(gic.mmio_from(0, GICD + 0x80, 4, Some(!0)), Some(0));
        assert_eq!(gic.mmio_from(0, GICD + GICD_V2_SIZE, 4, None), None);
        assert_eq!(gic.mmio_from(0, GICC + GICC_SIZE, 4, None), None);
    }

    #[test]
    fn gicv2_delivers_an_spi_to_its_target_until_eoi() {
        let mut gic = running(2);
        assert_eq!(gic.pulse(37), None);
        gic.mmio_from(0, GICD + 0x820 + 5, 1, Some(2));
        assert_eq!(gic.pending(1), None); // disabled
        gic.mmio_from(0, GICD + 0x104, 4, Some(1 << 5));
        assert_eq!((gic.pending(0), gic.pending(1)), (None, Some(37)));
        assert_eq!(read(&mut gic, 1, GICC + 0x18), 37);
        assert_eq!(read(&mut gic, 0, GICD + 0x204), 1 << 5);
        assert_eq!((iar(&mut gic, 0), iar(&mut gic, 1)), (1023, 37));
        assert_eq!((read(&mut gic, 0, GICD + 0x204), read(&mut gic, 0, GICD + 0x304)), (0, 1 << 5));
        assert_eq!(read(&mut gic, 1, GICC + 0x14), 0xa0);
        // Again while active: latched, taken after the EOI.
        assert_eq!(gic.pulse(37), Some(1));
        assert_eq!(gic.pending(1), None);
        eoi(&mut gic, 0, 37);
        assert_eq!(gic.pending(1), None);
        eoi(&mut gic, 1, 37);
        assert_eq!(iar(&mut gic, 1), 37);
        eoi(&mut gic, 1, 37);
        assert_eq!((iar(&mut gic, 1), read(&mut gic, 1, GICC + 0x14)), (1023, 0xff));
        // Disabling, the priority mask and both enables hold it back.
        gic.pulse(37);
        for (addr, off, on) in [(GICD, 0, 1), (GICC, 0, 1), (GICC + 4, 0xa0, 0xf0)] {
            gic.mmio_from(1, addr, 4, Some(off));
            assert_eq!(gic.pending(1), None);
            gic.mmio_from(1, addr, 4, Some(on));
            assert_eq!(gic.pending(1), Some(37));
        }
        gic.mmio_from(0, GICD + 0x184, 4, Some(1 << 5));
        assert_eq!(gic.pending(1), None);
        gic.mmio_from(0, GICD + 0x104, 4, Some(1 << 5));
        gic.mmio_from(0, GICD + 0x284, 4, Some(1 << 5));
        assert_eq!(gic.pending(1), None);
        // A level-sensitive line stays pending until the device lowers it.
        gic.set_levels(1 << 5);
        assert_eq!(iar(&mut gic, 1), 37);
        eoi(&mut gic, 1, 37);
        assert_eq!(gic.pending(1), Some(37));
        gic.set_levels(0);
        assert_eq!(gic.pending(1), None);
    }

    #[test]
    fn gicv2_sgis_carry_their_source_and_reach_the_filtered_cpus() {
        let mut gic = running(3);
        let sgi = |gic: &mut Gic, from, value| { gic.mmio_from(from, GICD + 0xf00, 4, Some(value)); };
        sgi(&mut gic, 0, 2 << 16 | 3);
        sgi(&mut gic, 2, 2 << 16 | 3);
        assert_eq!([0, 1, 2].map(|id| gic.pending(id)), [None, Some(3), None]);
        // One acknowledge per sender.
        assert_eq!(iar(&mut gic, 1), 3);
        eoi(&mut gic, 1, 3);
        assert_eq!(iar(&mut gic, 1), 2 << 10 | 3);
        eoi(&mut gic, 1, 2 << 10 | 3);
        assert_eq!(iar(&mut gic, 1), 1023);
        // All others, then only itself.
        sgi(&mut gic, 1, 1 << 24 | 1);
        assert_eq!([0, 1, 2].map(|id| gic.pending(id)), [Some(1), None, Some(1)]);
        sgi(&mut gic, 1, 2 << 24 | 2);
        assert_eq!(iar(&mut gic, 1), 1 << 10 | 2);
        // Only SGIR makes an SGI pending.
        gic.mmio_from(0, GICD + 0x280, 4, Some(!0));
        assert_eq!(gic.pending(0), Some(1));
        gic.mmio_from(0, GICD + 0x200, 4, Some(1 << 9));
        assert_eq!(read(&mut gic, 0, GICD + 0x200), 2);
        let mut copy = Gic::new_v2(3, GICD, GICC);
        round_trip(&gic, &mut copy);
        assert_eq!(iar(&mut copy, 2), 1 << 10 | 1);
        gic.power_off(1);
        assert_eq!((gic.pending(1), read(&mut gic, 1, GICC)), (None, 0));
        gic.mmio_from(1, GICC, 4, Some(1));
        gic.mmio_from(1, GICC + 4, 4, Some(0xf0));
        gic.mmio_from(1, GICD + 0x100, 4, Some(1 << 4));
        sgi(&mut gic, 0, 2 << 16 | 4);
        assert_eq!(iar(&mut gic, 1), 4);
    }

    #[test]
    fn gicv2_timer_stays_in_flight_until_eoi() {
        let mut gic = running(2);
        gic.timer(1);
        assert_eq!((gic.pending(0), gic.pending(1)), (None, Some(VTIMER)));
        assert_eq!(iar(&mut gic, 1), u64::from(VTIMER));
        assert!(gic.timer_in_flight(1));
        eoi(&mut gic, 1, u64::from(VTIMER));
        assert!(!gic.timer_in_flight(1));
    }
}
