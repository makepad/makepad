//! GICv2 distributor and CPU interface for one CPU: 16 SGIs, 16 PPIs and
//! 64 SPIs. A level-sensitive interrupt stays pending while its line is high,
//! so EOI of an interrupt whose device still asserts it re-pends it at once.
//! Combined EOI mode only: `GICC_EOIR` drops priority and deactivates.
use crate::SoftVmError;

pub const NUM_IRQS: usize = 96;
pub const SPURIOUS_IRQ: u32 = 1023;
const WORDS: usize = NUM_IRQS / 32;
/// Priority and target arrays are backed to the next power of two, so a
/// register index masked with `BACKING - 1` stays in bounds on every path.
const BACKING: usize = 128;
const SGI_MASK: u32 = 0xffff;
const ICFGR_SGI: u32 = 0xaaaa_aaaa;
const ICFGR_SPI_MASK: u32 = 0xaaaa_aaaa;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GicV2State {
    pub gicd_ctlr: u32,
    pub gicc_ctlr: u32,
    pub pmr: u8,
    pub bpr: u8,
    pub enabled: [u32; WORDS],
    pub sw_pending: [u32; WORDS],
    pub line_level: [u32; WORDS],
    pub active: [u32; WORDS],
    pub priority: [u8; NUM_IRQS],
    pub targets: [u8; NUM_IRQS],
    pub icfgr: [u32; 6],
}

impl GicV2State {
    fn reset() -> Self {
        Self {
            gicd_ctlr: 0,
            gicc_ctlr: 0,
            pmr: 0,
            bpr: 0,
            enabled: [SGI_MASK, 0, 0],
            sw_pending: [0; WORDS],
            line_level: [0; WORDS],
            active: [0; WORDS],
            priority: [0; NUM_IRQS],
            targets: [1; NUM_IRQS],
            icfgr: [ICFGR_SGI, 0, 0, 0, 0, 0],
        }
    }

    fn validate(&self) -> Result<(), SoftVmError> {
        let fixed = self.enabled[0] & SGI_MASK == SGI_MASK
            && self.targets[..32].iter().all(|&t| t == 1)
            && self.icfgr[..2] == [ICFGR_SGI, 0]
            && self.icfgr[2..].iter().all(|&c| c & !ICFGR_SPI_MASK == 0)
            && self.targets[32..].iter().all(|&t| t <= 1)
            && self.bpr <= 7
            && self.gicd_ctlr <= 1
            && self.gicc_ctlr <= 1;
        if fixed {
            Ok(())
        } else {
            Err(SoftVmError::InvalidSnapshot("GICv2 state"))
        }
    }
}

fn bit(bits: &[u32; WORDS], id: usize) -> bool {
    (bits[id / 32] >> (id % 32)) & 1 != 0
}

fn set_bit(bits: &mut [u32; WORDS], id: usize, on: bool) {
    if on {
        bits[id / 32] |= 1 << (id % 32);
    } else {
        bits[id / 32] &= !(1 << (id % 32));
    }
}

pub struct GicV2 {
    gicd_ctlr: u32,
    gicc_ctlr: u32,
    pmr: u8,
    bpr: u8,
    enabled: [u32; WORDS],
    sw_pending: [u32; WORDS],
    line_level: [u32; WORDS],
    active: [u32; WORDS],
    priority: [u8; BACKING],
    targets: [u8; BACKING],
    icfgr: [u32; 6],
}

fn backed(values: &[u8; NUM_IRQS]) -> [u8; BACKING] {
    let mut out = [0; BACKING];
    out[..NUM_IRQS].copy_from_slice(values);
    out
}

impl Default for GicV2 {
    fn default() -> Self {
        Self::new()
    }
}

impl GicV2 {
    pub fn new() -> Self {
        let mut gic = Self {
            gicd_ctlr: 0,
            gicc_ctlr: 0,
            pmr: 0,
            bpr: 0,
            enabled: [0; WORDS],
            sw_pending: [0; WORDS],
            line_level: [0; WORDS],
            active: [0; WORDS],
            priority: [0; BACKING],
            targets: [0; BACKING],
            icfgr: [0; 6],
        };
        gic.load(&GicV2State::reset());
        gic
    }

    fn load(&mut self, s: &GicV2State) {
        (self.gicd_ctlr, self.gicc_ctlr, self.pmr, self.bpr) = (s.gicd_ctlr, s.gicc_ctlr, s.pmr, s.bpr);
        (self.enabled, self.sw_pending, self.line_level, self.active) = (s.enabled, s.sw_pending, s.line_level, s.active);
        (self.priority, self.targets, self.icfgr) = (backed(&s.priority), backed(&s.targets), s.icfgr);
    }

    pub fn snapshot(&self) -> GicV2State {
        let mut priority = [0; NUM_IRQS];
        let mut targets = [0; NUM_IRQS];
        priority.copy_from_slice(&self.priority[..NUM_IRQS]);
        targets.copy_from_slice(&self.targets[..NUM_IRQS]);
        GicV2State {
            gicd_ctlr: self.gicd_ctlr,
            gicc_ctlr: self.gicc_ctlr,
            pmr: self.pmr,
            bpr: self.bpr,
            enabled: self.enabled,
            sw_pending: self.sw_pending,
            line_level: self.line_level,
            active: self.active,
            priority,
            targets,
            icfgr: self.icfgr,
        }
    }

    pub fn restore(&mut self, state: GicV2State) -> Result<(), SoftVmError> {
        state.validate()?;
        self.load(&state);
        Ok(())
    }

    pub fn is_edge(&self, id: usize) -> bool {
        id < NUM_IRQS && (self.icfgr[id / 16] >> (2 * (id % 16) + 1)) & 1 != 0
    }

    pub fn is_pending(&self, id: usize) -> bool {
        id < NUM_IRQS && (bit(&self.sw_pending, id) || (!self.is_edge(id) && bit(&self.line_level, id)))
    }

    pub fn is_active(&self, id: usize) -> bool {
        id < NUM_IRQS && bit(&self.active, id)
    }

    /// Drives a device line. Edge-triggered interrupts latch on a rising edge.
    pub fn set_irq_level(&mut self, id: u32, high: bool) {
        let id = id as usize;
        if id >= NUM_IRQS {
            return;
        }
        let rising = high && !bit(&self.line_level, id);
        set_bit(&mut self.line_level, id, high);
        if rising && self.is_edge(id) {
            set_bit(&mut self.sw_pending, id, true);
        }
    }

    /// Edge-triggered flags of interrupts `32 * n .. 32 * n + 32` (the odd ICFGR bits).
    fn edge_word(&self, n: usize) -> u32 {
        let compress = |cfg: u32| {
            let mut x = (cfg >> 1) & 0x5555_5555;
            x = (x | (x >> 1)) & 0x3333_3333;
            x = (x | (x >> 2)) & 0x0f0f_0f0f;
            x = (x | (x >> 4)) & 0x00ff_00ff;
            (x | (x >> 8)) & 0x0000_ffff
        };
        compress(self.icfgr[2 * n]) | (compress(self.icfgr[2 * n + 1]) << 16)
    }

    fn pending_word(&self, n: usize) -> u32 {
        self.sw_pending[n] | (self.line_level[n] & !self.edge_word(n))
    }

    /// The highest priority enabled, pending, inactive interrupt routed to CPU 0.
    fn hppi(&self) -> Option<(usize, u8)> {
        if self.gicd_ctlr & 1 == 0 {
            return None;
        }
        let mut best: Option<(usize, u8)> = None;
        for n in 0..WORDS {
            let mut candidates = self.enabled[n] & self.pending_word(n) & !self.active[n];
            while candidates != 0 {
                let id = n * 32 + candidates.trailing_zeros() as usize;
                candidates &= candidates - 1;
                if id >= 32 && self.targets[id & (BACKING - 1)] & 1 == 0 {
                    continue;
                }
                let prio = self.priority[id & (BACKING - 1)];
                if best.is_none_or(|(_, p)| prio < p) {
                    best = Some((id, prio));
                }
            }
        }
        best
    }

    pub fn running_priority(&self) -> u8 {
        let mut running = 0xff;
        for n in 0..WORDS {
            let mut active = self.active[n];
            while active != 0 {
                running = running.min(self.priority[(n * 32 + active.trailing_zeros() as usize) & (BACKING - 1)]);
                active &= active - 1;
            }
        }
        running
    }

    fn group(&self, prio: u8) -> u32 {
        u32::from(prio) & (0xff << (u32::from(self.bpr) + 1))
    }

    /// A pending interrupt of priority `prio` passes the priority mask and
    /// preempts the running priority (by group priority under BPR).
    fn preempts(&self, prio: u8) -> bool {
        let running = self.running_priority();
        prio < self.pmr && (running == 0xff || self.group(prio) < self.group(running))
    }

    /// An interrupt is signalled to the CPU, whatever PSTATE.I says.
    pub fn irq_pending(&self) -> bool {
        if self.gicc_ctlr & 1 == 0 {
            return false;
        }
        self.hppi().is_some_and(|(_, prio)| self.preempts(prio))
    }

    /// Whether interrupt `id` would be signalled to the CPU as soon as it is
    /// pending: both interfaces and the ID enabled, the ID inactive and routed
    /// to CPU 0, and its priority unmasked and able to preempt.
    pub fn can_signal_irq(&self, id: u32) -> bool {
        let id = id as usize;
        if self.gicd_ctlr & 1 == 0 || self.gicc_ctlr & 1 == 0 || id >= NUM_IRQS {
            return false;
        }
        let routed = id < 32 || self.targets[id & (BACKING - 1)] & 1 != 0;
        bit(&self.enabled, id) && !bit(&self.active, id) && routed && self.preempts(self.priority[id & (BACKING - 1)])
    }

    /// `GICC_HPPIR`: the highest priority pending interrupt, or 1023.
    pub fn hppir(&self) -> u32 {
        self.hppi().map_or(SPURIOUS_IRQ, |(id, _)| id as u32)
    }

    /// `GICC_IAR`: acknowledges the signalled interrupt.
    pub fn acknowledge(&mut self) -> u32 {
        if !self.irq_pending() {
            return SPURIOUS_IRQ;
        }
        let Some((id, _)) = self.hppi() else { return SPURIOUS_IRQ };
        set_bit(&mut self.active, id, true);
        set_bit(&mut self.sw_pending, id, false);
        id as u32
    }

    /// `GICC_EOIR`: drops priority and deactivates. A level line still high re-pends.
    pub fn end_of_interrupt(&mut self, value: u64) {
        let id = (value & 0x3ff) as usize;
        if id < NUM_IRQS {
            set_bit(&mut self.active, id, false);
        }
    }

    fn dist_byte(&self, off: u64) -> u8 {
        let i = (off & 0x3ff) as usize;
        match off {
            0x400..=0x7ff if i < NUM_IRQS => self.priority[i & (BACKING - 1)],
            0x800..=0xbff if i < NUM_IRQS => self.targets[i & (BACKING - 1)],
            0xf10..=0xf2f => u8::from(bit(&self.sw_pending, (off & 15) as usize)),
            _ => 0,
        }
    }

    fn set_dist_byte(&mut self, off: u64, value: u8) {
        let i = (off & 0x3ff) as usize;
        match off {
            0x400..=0x7ff if i < NUM_IRQS => self.priority[i & (BACKING - 1)] = value,
            // Only CPU 0 exists: the other target bits are RAZ/WI.
            0x800..=0xbff if (32..NUM_IRQS).contains(&i) => self.targets[i & (BACKING - 1)] = value & 1,
            0xf10..=0xf1f if value & 1 != 0 => set_bit(&mut self.sw_pending, (off & 15) as usize, false),
            0xf20..=0xf2f if value & 1 != 0 => set_bit(&mut self.sw_pending, (off & 15) as usize, true),
            _ => {}
        }
    }

    fn byte_register(off: u64) -> bool {
        matches!(off, 0x400..=0xbff | 0xf10..=0xf2f)
    }

    pub fn read_dist(&mut self, off: u64, size: usize) -> u64 {
        if !matches!(size, 1 | 2 | 4 | 8) {
            return 0;
        }
        if Self::byte_register(off) {
            // Byte registers take byte, halfword and word accesses; a doubleword reads as zero.
            if !matches!(size, 1 | 2 | 4) {
                return 0;
            }
            return (0..size as u64).fold(0, |acc, i| acc | (u64::from(self.dist_byte(off + i)) << (8 * i)));
        }
        if size != 4 || off & 3 != 0 {
            return 0;
        }
        let n = ((off & 0x7f) / 4) as usize;
        u64::from(match off {
            0x000 => self.gicd_ctlr,
            0x004 => 0x2,
            0x008 => 0x0200_043b,
            0x100..=0x1ff if n < WORDS => self.enabled[n],
            0x200..=0x2ff if n < WORDS => self.pending_word(n),
            0x300..=0x3ff if n < WORDS => self.active[n],
            0xc00..=0xc17 => self.icfgr[((off - 0xc00) / 4) as usize],
            0xfe8 => 0x20,
            _ => 0,
        })
    }

    pub fn write_dist(&mut self, off: u64, size: usize, value: u64) {
        if !matches!(size, 1 | 2 | 4 | 8) {
            return;
        }
        if Self::byte_register(off) {
            // A doubleword write to a byte register is ignored.
            if matches!(size, 1 | 2 | 4) {
                for i in 0..size as u64 {
                    self.set_dist_byte(off + i, (value >> (8 * i)) as u8);
                }
            }
            return;
        }
        if size != 4 || off & 3 != 0 {
            return;
        }
        let v = value as u32;
        let n = ((off & 0x7f) / 4) as usize;
        let sgi = if n == 0 { SGI_MASK } else { 0 };
        match off {
            0x000 => self.gicd_ctlr = v & 1,
            0x100..=0x17f if n < WORDS => self.enabled[n] |= v | sgi,
            0x180..=0x1ff if n < WORDS => self.enabled[n] = (self.enabled[n] & !v) | sgi,
            0x200..=0x27f if n < WORDS => self.sw_pending[n] |= v & !sgi,
            0x280..=0x2ff if n < WORDS => self.sw_pending[n] &= !(v & !sgi),
            0x300..=0x37f if n < WORDS => self.active[n] |= v,
            0x380..=0x3ff if n < WORDS => self.active[n] &= !v,
            0xc08..=0xc17 => self.icfgr[((off - 0xc00) / 4) as usize] = v & ICFGR_SPI_MASK,
            0xf00 => {
                let filter = (v >> 24) & 3;
                if (filter == 0 && (v >> 16) & 1 != 0) || filter == 2 {
                    set_bit(&mut self.sw_pending, (v & 15) as usize, true);
                }
            }
            _ => {}
        }
    }

    pub fn read_cpu(&mut self, off: u64, size: usize) -> u64 {
        if size != 4 || off & 3 != 0 {
            return 0;
        }
        u64::from(match off {
            0x000 => self.gicc_ctlr,
            0x004 => u32::from(self.pmr),
            0x008 => u32::from(self.bpr),
            0x00c => self.acknowledge(),
            0x014 => u32::from(self.running_priority()),
            0x018 => self.hppir(),
            0x0fc => 0x0002_043b,
            _ => 0,
        })
    }

    pub fn write_cpu(&mut self, off: u64, size: usize, value: u64) {
        if size != 4 || off & 3 != 0 {
            return;
        }
        match off {
            // EnableGrp1 only: split EOI (EOImodeNS) is not offered, so GICC_DIR is ignored.
            0x000 => self.gicc_ctlr = value as u32 & 1,
            0x004 => self.pmr = value as u8,
            0x008 => self.bpr = value as u8 & 7,
            0x010 => self.end_of_interrupt(value),
            _ => {}
        }
    }
}
