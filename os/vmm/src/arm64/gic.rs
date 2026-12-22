//! The emulated GICv3: a distributor, one redistributor per vCPU and the `ICC_*_EL1` CPU
//! interface a hypervisor traps to the VMM. Group 1, 32 private interrupts per CPU and 32 SPIs
//! (`GICD_TYPER.ITLinesNumber` = 1), EOImode 0 and no nested IRQs. Pulses latch pending.
//! Level-sensitive SPIs remain asserted until the guest acknowledges the device.
//!
//! On a CPU where a guest's `ICC_*_EL1` access does not trap, the same interrupts are served by
//! a GICv2 ([`v2`]), whose CPU interface is memory-mapped.

use super::{cpu_index, mpidr};
use crate::snapshot::{save_count, state_fields, SaveState, SnapError, StateReader};
use makepad_os_core::arm64::GICR_TYPER_LAST;

mod v2;
pub use v2::{discover, GICC_SIZE, GICD_V2_SIZE, MAX_CPUS as GICV2_MAX_CPUS};

/// The interrupt controller architecture a guest sees.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum Version {
    /// Memory-mapped distributor and CPU interface: no system registers.
    V2 = 2,
    #[default]
    V3 = 3,
}

impl Version {
    pub fn from_u32(n: u32) -> Option<Self> {
        [Self::V2, Self::V3].into_iter().find(|&v| v as u32 == n)
    }
}

/// The virtual timer's PPI, interrupt id 27.
pub const VTIMER: u32 = 27;
/// Bytes of the distributor's frame.
pub const GICD_SIZE: u64 = 0x1_0000;
/// Bytes of each vCPU's redistributor: its RD and SGI frames.
pub const GICR_STRIDE: u64 = 0x2_0000;
/// `GICD_PIDR2` and `GICR_PIDR2`: architecture revision 3 (GICv3).
const PIDR2_GICV3: u64 = 0x30;
const PIDR2: u64 = 0xffe8;

struct Lines {
    group: u32,
    enabled: u32,
    pending: u32,
    active: u32,
    priority: [u8; 32],
    /// `ICFGR`: two bits per interrupt, the upper one set for edge-triggered. A driver reads
    /// back the trigger it wrote; delivery does not depend on it.
    config: [u32; 2],
}

impl Default for Lines {
    fn default() -> Self {
        Self { group: 0, enabled: 0, pending: 0, active: 0, priority: [0xa0; 32], config: [0; 2] }
    }
}

impl Lines {
    fn access(&mut self, offset: u64, size: usize, write: Option<u64>) -> u64 {
        if let 0x400..=0x41f = offset {
            let i = offset as usize - 0x400;
            let Some(priority) = self.priority.get_mut(i..i + size) else { return 0 };
            if let Some(value) = write {
                priority.copy_from_slice(&value.to_le_bytes()[..size]);
            }
            let mut bytes = [0; 8];
            bytes[..size].copy_from_slice(priority);
            return u64::from_le_bytes(bytes);
        }
        if let 0xc00 | 0xc04 = offset {
            let config = &mut self.config[(offset as usize - 0xc00) / 4];
            if let Some(value) = write {
                *config = value as u32 & 0xaaaa_aaaa;
            }
            return *config as u64;
        }
        let reg = match offset {
            0x080 => &mut self.group,
            0x100 | 0x180 => &mut self.enabled,
            0x200 | 0x280 => &mut self.pending,
            0x300 | 0x380 => &mut self.active,
            _ => return 0,
        };
        if let Some(value) = write {
            if offset == 0x80 {
                *reg = value as u32;
            } else if offset & 0x80 != 0 {
                *reg &= !(value as u32);
            } else {
                *reg |= value as u32;
            }
        }
        *reg as u64
    }

    fn ready(&self, levels: u32) -> u32 {
        self.group & self.enabled & (self.pending | levels) & !self.active
    }
}

#[derive(Default)]
struct Interface {
    lines: Lines,
    pmr: u8,
    enabled: bool,
    running: Option<u32>,
    /// GICv2: the CPUs, as a mask, whose SGI of each id is pending here.
    sources: [u8; 16],
}

impl Interface {
    fn new(version: Version) -> Self {
        let mut new = Self::default();
        new.lines.group = version.reset_group();
        new
    }
}

impl Version {
    /// `IGROUPR` out of reset. The GICv2 has no Security Extensions, so no groups to choose.
    fn reset_group(self) -> u32 {
        match self {
            Self::V2 => !0,
            Self::V3 => 0,
        }
    }
}

pub struct Gic {
    version: Version,
    gicd: u64,
    /// The redistributors, or the GICv2's CPU interface.
    gicr: u64,
    control: u32,
    spi: Lines,
    /// Each SPI's `IROUTER`, or its `ITARGETSR` CPU mask.
    route: [u64; 32],
    cpu: Vec<Interface>,
    /// Live device outputs, independent of the distributor pending latch.
    levels: u32,
}

state_fields!(Lines { group, enabled, pending, active, priority, config });
state_fields!(Interface { lines, pmr, enabled, running, sources });

impl SaveState for Gic {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        // An external level-sensitive bus owns resources outside this template.
        if self.levels != 0 {
            return Err(SnapError::Busy);
        }
        self.control.save(out)?;
        self.spi.save(out)?;
        self.route.save(out)?;
        save_count(out, self.cpu.len())?;
        for cpu in &self.cpu {
            cpu.save(out)?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        if self.levels != 0 {
            return Err(SnapError::Busy);
        }
        self.control.load(r)?;
        self.spi.load(r)?;
        self.route.load(r)?;
        if self.control & !0x13 != 0 {
            return Err(SnapError::Invalid);
        }
        if r.read::<u32>()? as usize != self.cpu.len() {
            return Err(SnapError::Layout);
        }
        for cpu in &mut self.cpu {
            cpu.load(r)?;
            if cpu.running.is_some_and(|irq| irq >= 64) {
                return Err(SnapError::Invalid);
            }
        }
        Ok(())
    }
}

/// What a trapped `ICC_*_EL1` access asks of the VMM.
#[derive(Debug, PartialEq, Eq)]
pub enum Effect {
    /// The register's value; a read completes with it.
    Value(u64),
    /// The guest deactivated the virtual timer's interrupt, so it may fire again.
    TimerEoi,
    /// An `ICC_SGI1R_EL1` write: pass it to [`Gic::sgi`].
    SendSgi(u64),
}

impl Gic {
    /// A GICv3: `cpus` redistributors from `gicr`, after a distributor at `gicd`.
    pub fn new(cpus: usize, gicd: u64, gicr: u64) -> Self {
        Self::with_version(Version::V3, cpus, gicd, gicr)
    }

    /// A GICv2 for up to [`GICV2_MAX_CPUS`]: a distributor at `gicd` and every CPU's own view of
    /// the CPU interface at `gicc`.
    pub fn new_v2(cpus: usize, gicd: u64, gicc: u64) -> Self {
        assert!(cpus <= GICV2_MAX_CPUS);
        Self::with_version(Version::V2, cpus, gicd, gicc)
    }

    fn with_version(version: Version, cpus: usize, gicd: u64, gicr: u64) -> Self {
        Self {
            version, gicd, gicr, control: 0, route: [0; 32],
            spi: Lines { group: version.reset_group(), ..Lines::default() },
            cpu: (0..cpus).map(|_| Interface::new(version)).collect(),
            levels: 0,
        }
    }

    pub fn version(&self) -> Version { self.version }

    /// Publish peripheral line changes after device processing. No device
    /// code runs under the SMP interrupt controller lock.
    pub(crate) fn set_levels(&mut self, levels: u32) {
        self.levels = levels;
    }

    /// An access by vCPU `id`. The GICv2 banks registers per CPU; the GICv3 has one view.
    pub fn mmio_from(&mut self, id: usize, addr: u64, size: usize, write: Option<u64>) -> Option<u64> {
        match self.version {
            Version::V2 => self.mmio_v2(id, addr, size, write),
            Version::V3 => self.mmio(addr, size, write),
        }
    }

    /// A GICv3 distributor or redistributor access.
    pub fn mmio(&mut self, addr: u64, size: usize, write: Option<u64>) -> Option<u64> {
        let offset = addr.wrapping_sub(self.gicd);
        if offset < GICD_SIZE {
            return Some(match offset {
                0 => {
                    if let Some(val) = write { self.control = val as u32 & 0x13; }
                    self.control as u64
                }
                4 => 1,
                0x204 | 0x284 if write.is_none() => u64::from(self.spi.pending | self.levels),
                0x084..=0x384 => self.spi.access(offset - 4, size, write),
                0x420..=0x43f => self.spi.access(offset - 32, size, write),
                0xc08 | 0xc0c => self.spi.access(offset - 8, size, write),
                0x6100..=0x61ff => {
                    let dest = &mut self.route[((offset - 0x6100) / 8) as usize];
                    if let Some(val) = write { *dest = val; }
                    *dest
                }
                PIDR2 => PIDR2_GICV3,
                _ => 0,
            });
        }
        let offset = addr.wrapping_sub(self.gicr);
        if offset / GICR_STRIDE >= self.cpu.len() as u64 {
            return None;
        }
        let index = (offset / GICR_STRIDE) as usize;
        let last = index + 1 == self.cpu.len();
        let cpu = self.cpu.get_mut(index)?;
        let typer = mpidr(index) << 32 | (index as u64) << 8 | if last { GICR_TYPER_LAST } else { 0 };
        Some(match offset % GICR_STRIDE {
            8 => typer,
            12 => typer >> 32,
            PIDR2 => PIDR2_GICV3,
            reg @ 0x1_0000.. => cpu.lines.access(reg - 0x1_0000, size, write),
            _ => 0, // WAKER always awake
        })
    }

    /// Latches SPI `irq` as pending. Returns the vCPU it is routed to.
    pub fn pulse(&mut self, irq: u32) -> Option<usize> {
        let bit = irq.checked_sub(32)? as usize;
        let route = *self.route.get(bit)?;
        let target = match self.version {
            // Pending without a target too: `ITARGETSR` may name one later.
            Version::V2 => route.trailing_zeros() as usize,
            Version::V3 => cpu_index(route)?,
        };
        self.spi.pending |= 1 << bit;
        (target < self.cpu.len()).then_some(target)
    }

    /// vCPU `id`'s virtual timer fired.
    pub fn timer(&mut self, id: usize) {
        self.cpu[id].lines.pending |= 1 << VTIMER;
    }

    /// vCPU `id`'s virtual timer interrupt is pending or active: the timer stays masked until
    /// the guest deactivates it.
    pub fn timer_in_flight(&self, id: usize) -> bool {
        let lines = &self.cpu[id].lines;
        (lines.pending | lines.active) & (1 << VTIMER) != 0
    }

    pub fn power_off(&mut self, id: usize) {
        if let Some(irq) = self.cpu[id].running {
            self.bank(id, irq).active &= !(1 << (irq % 32));
        }
        self.cpu[id] = Interface::new(self.version);
    }

    /// Delivers an `ICC_SGI1R_EL1` write from vCPU `source`, calling `kick` for each target.
    pub fn sgi(&mut self, source: usize, request: u64, mut kick: impl FnMut(usize)) {
        let irq = (request >> 24) & 15;
        let broadcast = request & (1 << 40) != 0;
        let base = ((request >> 16) & 255) as usize * 16;
        for (id, cpu) in self.cpu.iter_mut().enumerate() {
            let selected = if broadcast {
                id != source
            } else {
                request & 0x00ff_f0ff_0000_0000 == 0 &&
                    (base..base + 16).contains(&id) && request & (1 << (id - base)) != 0
            };
            if selected {
                cpu.lines.pending |= 1 << irq;
                kick(id);
            }
        }
    }

    /// The interrupt vCPU `id` would take now: its virtual IRQ line.
    pub fn pending(&self, id: usize) -> Option<u32> {
        let cpu = &self.cpu[id];
        if self.control & 3 == 0 || !cpu.enabled || cpu.running.is_some() {
            return None;
        }
        let mut best = None;
        let mut priority = cpu.pmr;
        for (base, bank) in [(0, &cpu.lines), (32, &self.spi)] {
            let mut bits = bank.ready(if base == 0 { 0 } else { self.levels });
            while bits != 0 {
                let i = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if bank.priority[i] < priority && (base == 0 || self.routed(i, id)) {
                    best = Some(base + i as u32);
                    priority = bank.priority[i];
                }
            }
        }
        best
    }

    /// SPI `32 + i` goes to vCPU `id`.
    fn routed(&self, i: usize, id: usize) -> bool {
        match self.version {
            Version::V2 => self.route[i] >> id & 1 != 0,
            Version::V3 => self.route[i] == mpidr(id),
        }
    }

    /// vCPU `id` takes its highest-priority pending interrupt: `IAR`'s interrupt id, or 1023.
    fn acknowledge(&mut self, id: usize) -> u32 {
        let Some(irq) = self.pending(id) else { return 1023 };
        self.cpu[id].running = Some(irq);
        let bank = self.bank(id, irq);
        bank.pending &= !(1 << (irq % 32));
        bank.active |= 1 << (irq % 32);
        irq
    }

    /// `EOIR` with EOImode 0: whether vCPU `id` was running `irq`, now deactivated.
    fn end(&mut self, id: usize, irq: u32) -> bool {
        let running = self.cpu[id].running == Some(irq);
        if running {
            self.cpu[id].running = None;
            self.bank(id, irq).active &= !(1 << (irq % 32));
        }
        running
    }

    fn bank(&mut self, id: usize, irq: u32) -> &mut Lines {
        if irq < 32 { &mut self.cpu[id].lines } else { &mut self.spi }
    }

    /// Emulate the ICC registers accessed by board-virt's and Linux's GICv3 drivers
    /// (EOImode 0, no nested IRQs). The ESR carries op0/op2/op1/CRn/Rt/CRm/DIR.
    pub fn sysreg(&mut self, id: usize, esr: u64, value: u64) -> Option<Effect> {
        let read = esr & 1 != 0;
        if esr >> 20 & 3 != 3 || esr >> 14 & 7 != 0 { return None; }
        let key = (esr >> 10 & 15, esr >> 1 & 15, esr >> 17 & 7);
        let result = match key {
            (12, 12, 5) => 1, // SRE
            (4, 6, 0) => {
                if !read { self.cpu[id].pmr = value as u8; }
                self.cpu[id].pmr as u64
            }
            (12, 12, 3 | 4) => 0, // BPR1, CTLR
            (12, 12, 7) => {
                if !read { self.cpu[id].enabled = value & 1 != 0; }
                self.cpu[id].enabled as u64
            }
            (12, 12, 0) if read => u64::from(self.acknowledge(id)),
            (12, 12, 1) if !read => {
                if self.end(id, value as u32) && value as u32 == VTIMER { return Some(Effect::TimerEoi); }
                0
            }
            (12, 11, 5) if !read => return Some(Effect::SendSgi(value)),
            _ => return None,
        };
        Some(Effect::Value(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_os_core::arm64::icc_sgi1r;

    const GICD: u64 = 0x0800_0000;
    const GICR: u64 = 0x080a_0000;

    #[test]
    fn gic_sgi_crosses_affinity_groups() {
        let mut gic = Gic::new(18, GICD, GICR);
        let mut targets = Vec::new();
        let request = icc_sgi1r(mpidr(17), 3).unwrap();
        gic.sgi(0, request, |id| targets.push(id));
        assert_eq!(targets, [17]);
        assert_eq!(cpu_index(0x101), Some(17));
        assert_eq!(cpu_index(0x10), None);
    }

    #[test]
    fn gic_routes_spi_sgi_and_private_timer_until_eoi() {
        let mut gic = Gic::new(2, GICD, GICR);
        let rd = GICR + 0x2_0000;
        assert_eq!(gic.mmio(rd + 8, 8, None), Some(0x1_0000_0110));
        assert_eq!(gic.mmio(rd + 0x2_0000, 4, None), None);
        let sgi = rd + 0x1_0000;
        let sys = |n: u64, m: u64, op: u64| (0x18 << 26) | (3 << 20) | (op << 17) | (n << 10) | (m << 1);
        let iar = sys(12, 12, 0) | 1;
        let eoi = sys(12, 12, 1);
        for id in 0..2 {
            gic.sysreg(id, sys(4, 6, 0), 0xf0);
            gic.sysreg(id, sys(12, 12, 7), 1);
        }
        gic.mmio(GICD, 4, Some(0x12));
        gic.mmio(GICD + 0x84, 4, Some(0xffff_ffff));
        gic.mmio(GICD + 0x6100 + 5 * 8, 8, Some(1));
        assert_eq!(gic.pulse(37), Some(1));
        assert_eq!(gic.pending(1), None);
        gic.mmio(GICD + 0x104, 4, Some(1 << 5));
        assert_eq!(gic.pending(0), None);
        assert_eq!(gic.pending(1), Some(37));
        gic.mmio(sgi + 0x80, 4, Some(0xffff_ffff));
        gic.mmio(sgi + 0x100, 4, Some((1 << VTIMER) | 1));
        gic.mmio(sgi + 0x400 + u64::from(VTIMER), 1, Some(0x80));
        assert!(!gic.timer_in_flight(1));
        gic.timer(1);
        assert!(gic.timer_in_flight(1) && !gic.timer_in_flight(0));
        assert_eq!(gic.sysreg(1, iar, 0), Some(Effect::Value(27)));
        assert_eq!(gic.pending(1), None);
        assert!(gic.timer_in_flight(1));
        assert_eq!(gic.sysreg(1, eoi, 27), Some(Effect::TimerEoi));
        assert!(!gic.timer_in_flight(1));
        assert_eq!(gic.sysreg(1, iar, 0), Some(Effect::Value(37)));
        gic.sysreg(1, eoi, 37);
        let request = icc_sgi1r(1, 0).unwrap();
        assert_eq!(gic.sysreg(0, sys(12, 11, 5), request), Some(Effect::SendSgi(request)));
        let mut targets = Vec::new();
        gic.sgi(0, request, |id| targets.push(id));
        assert_eq!(targets, [1]);
        assert_eq!(gic.sysreg(1, iar, 0), Some(Effect::Value(0)));
        gic.sysreg(1, eoi, 0);
        assert_eq!(gic.sysreg(1, iar, 0), Some(Effect::Value(1023)));
        gic.timer(1);
        gic.power_off(1);
        assert_eq!(gic.mmio(sgi + 0x200, 4, None), Some(0));
        assert_eq!(gic.pending(1), None);
    }

    #[test]
    fn gic_identifies_as_gicv3_and_ignores_other_registers() {
        let mut gic = Gic::new(2, GICD, GICR);
        // Linux probes PIDR2 of the distributor and of each redistributor's RD frame.
        assert_eq!(gic.mmio(GICD + 0xffe8, 4, None), Some(0x30));
        assert_eq!(gic.mmio(GICR + 0xffe8, 4, None), Some(0x30));
        assert_eq!(gic.mmio(GICR + 0x2_ffe8, 4, None), Some(0x30));
        assert_eq!(gic.mmio(GICD + 4, 4, None), Some(1));
        // GICR_WAKER reads awake; GICD_CTLR keeps ARE_NS and both group enables only.
        assert_eq!(gic.mmio(GICR + 0x14, 4, Some(0)), Some(0));
        assert_eq!(gic.mmio(GICD, 4, Some(0xffff_ffff)), Some(0x13));
        // A driver refuses a trigger that does not read back: an SPI's, then a PPI's.
        for config in [GICD + 0xc08, GICR + 0x1_0c04] {
            assert_eq!(gic.mmio(config, 4, None), Some(0));
            assert_eq!(gic.mmio(config, 4, Some(0xffff_ffff)), Some(0xaaaa_aaaa));
            assert_eq!(gic.mmio(config, 4, Some(8)), Some(8));
            assert_eq!(gic.mmio(config, 4, None), Some(8));
        }
        // Between the distributor and the redistributors, and past the last one, is not the GIC.
        assert_eq!(gic.mmio(GICD + GICD_SIZE, 4, None), None);
        assert_eq!(gic.mmio(GICR + 2 * GICR_STRIDE, 4, None), None);
        // Group 0 and other op1 encodings are not emulated.
        let igrpen0 = (0x18 << 26) | (3 << 20) | (6 << 17) | (12 << 10) | (12 << 1);
        assert_eq!(gic.sysreg(0, igrpen0, 1), None);
        assert_eq!(gic.sysreg(0, igrpen0 | (1 << 14), 1), None);
    }
}
