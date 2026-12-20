//! The guest's interrupt controllers and timers.
//!
//! * [`IoApic`] at `0xFEC0_0000`: 24 redirection entries (GSI 0..23), edge and level
//!   triggering with remote IRR, EOI by broadcast or by its EOI register.
//! * [`Lapic`] per vCPU at `0xFEE0_0000` and as x2APIC MSRs `0x800..0x83F`: IRR/ISR/TMR,
//!   TPR/PPR priority arbitration, EOI, the LVT timer (one-shot and periodic) and IPIs.
//! * [`Pic8259`] at `0x20`/`0xA0`: the registers only. Linux finds it, masks it and runs every
//!   interrupt through the IOAPIC, so it never delivers.
//! * [`Pit`] at `0x40..0x43` and `0x61`: channel 0 ticks GSI 2 (IRQ 0 by the MADT override),
//!   channel 2 is what Linux calibrates the TSC against.
//! * The ACPI PM timer at `0x608`: 3.579545 MHz, 32 bits.
//!
//! Everything is sans-IO: time comes in as `now_ns`, and [`IrqChip::next_deadline`] says when
//! the run loop must call [`IrqChip::tick`] again.

use crate::snapshot::{save_count, state_fields, SaveState, SnapError, StateReader};

pub const IOAPIC_PINS: usize = 24;
/// The LAPIC timer counts at 1 GHz before its divider.
pub const LAPIC_TIMER_HZ: u64 = 1_000_000_000;
pub const PIT_HZ: u64 = 1_193_182;
pub const PM_TIMER_HZ: u64 = 3_579_545;
pub const PM_TIMER_PORT: u16 = 0x608;
pub const PIT_GSI: u32 = 2;

const NS_PER_S: u128 = 1_000_000_000;

fn ticks(elapsed_ns: u64, hz: u64) -> u64 {
    (u128::from(elapsed_ns) * u128::from(hz) / NS_PER_S) as u64
}

fn ticks_to_ns(ticks: u64, hz: u64) -> u64 {
    (u128::from(ticks) * NS_PER_S / u128::from(hz)).min(u128::from(u64::MAX)) as u64
}

// ---- IOAPIC ----

const REDIR_MASKED: u64 = 1 << 16;
const REDIR_LEVEL: u64 = 1 << 15;
const REDIR_REMOTE_IRR: u64 = 1 << 14;
const REDIR_LOGICAL: u64 = 1 << 11;
/// Bits the guest may not write: delivery status and remote IRR.
const REDIR_RO: u64 = (1 << 12) | REDIR_REMOTE_IRR;

/// One interrupt on its way to local APICs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApicMessage {
    pub vector: u8,
    /// Delivery mode (`0` fixed, `1` lowest priority, `4` NMI, `5` INIT, `6` SIPI).
    pub mode: u8,
    pub logical: bool,
    pub dest: u32,
    pub level: bool,
    /// Destination shorthand (`0` none, `1` self, `2` all, `3` all but self).
    pub shorthand: u8,
}

pub struct IoApic {
    id: u32,
    select: u32,
    redir: [u64; IOAPIC_PINS],
    lines: u32,
}

impl Default for IoApic {
    fn default() -> Self {
        Self::new()
    }
}

impl IoApic {
    pub fn new() -> Self {
        Self { id: 0, select: 0, redir: [REDIR_MASKED; IOAPIC_PINS], lines: 0 }
    }

    pub fn redir(&self, pin: usize) -> u64 {
        self.redir.get(pin).copied().unwrap_or(0)
    }

    fn message(&self, pin: usize) -> ApicMessage {
        let e = self.redir[pin];
        ApicMessage { vector: e as u8, mode: ((e >> 8) & 7) as u8, logical: e & REDIR_LOGICAL != 0, dest: (e >> 56) as u32, level: e & REDIR_LEVEL != 0, shorthand: 0 }
    }

    /// Delivers `pin` if it should fire now; marks a level interrupt in service.
    fn try_fire(&mut self, pin: usize, edge: bool, out: &mut Vec<ApicMessage>) {
        let e = self.redir[pin];
        if e & REDIR_MASKED != 0 {
            return;
        }
        if e & REDIR_LEVEL != 0 {
            if self.lines & (1 << pin) != 0 && e & REDIR_REMOTE_IRR == 0 {
                self.redir[pin] |= REDIR_REMOTE_IRR;
                out.push(self.message(pin));
            }
        } else if edge {
            out.push(self.message(pin));
        }
    }

    /// Sets the level of input `gsi`; a rising edge (or an asserted level) fires.
    pub fn set_irq(&mut self, gsi: u32, level: bool, out: &mut Vec<ApicMessage>) {
        let pin = gsi as usize;
        if pin >= IOAPIC_PINS {
            return;
        }
        let was = self.lines & (1 << pin) != 0;
        if level {
            self.lines |= 1 << pin;
        } else {
            self.lines &= !(1 << pin);
        }
        if level {
            self.try_fire(pin, !was, out);
        }
    }

    /// An EOI for `vector` (broadcast by a LAPIC or written to the EOI register): ends the
    /// level interrupts in service on it, and fires again those whose line is still up.
    pub fn eoi(&mut self, vector: u8, out: &mut Vec<ApicMessage>) {
        for pin in 0..IOAPIC_PINS {
            if self.redir[pin] & REDIR_REMOTE_IRR != 0 && self.redir[pin] as u8 == vector {
                self.redir[pin] &= !REDIR_REMOTE_IRR;
                self.try_fire(pin, false, out);
            }
        }
    }

    pub fn mmio_read(&self, offset: u64) -> u32 {
        match offset {
            0x00 => self.select,
            0x10 => match self.select {
                0 => self.id << 24,
                1 => ((IOAPIC_PINS as u32 - 1) << 16) | 0x20,
                2 => self.id << 24,
                r @ 0x10..=0x3F => {
                    let e = self.redir[((r - 0x10) / 2) as usize];
                    if r % 2 == 0 { e as u32 } else { (e >> 32) as u32 }
                }
                _ => 0,
            },
            _ => 0,
        }
    }

    pub fn mmio_write(&mut self, offset: u64, value: u32, out: &mut Vec<ApicMessage>) {
        match offset {
            0x00 => self.select = value & 0xFF,
            0x10 => match self.select {
                0 => self.id = (value >> 24) & 0x0F,
                r @ 0x10..=0x3F => {
                    let pin = ((r - 0x10) / 2) as usize;
                    let old = self.redir[pin];
                    let new = if r % 2 == 0 { (old & !0xFFFF_FFFF) | u64::from(value) } else { (old & 0xFFFF_FFFF) | (u64::from(value) << 32) };
                    self.redir[pin] = (new & !REDIR_RO) | (old & REDIR_RO);
                    // Unmasking an asserted level line fires it.
                    self.try_fire(pin, false, out);
                }
                _ => {}
            },
            0x40 => self.eoi(value as u8, out),
            _ => {}
        }
    }
}

// ---- local APIC ----

pub const LAPIC_ID: u64 = 0x020;
pub const LAPIC_VERSION: u64 = 0x030;
pub const LAPIC_TPR: u64 = 0x080;
pub const LAPIC_PPR: u64 = 0x0A0;
pub const LAPIC_EOI: u64 = 0x0B0;
pub const LAPIC_LDR: u64 = 0x0D0;
pub const LAPIC_DFR: u64 = 0x0E0;
pub const LAPIC_SVR: u64 = 0x0F0;
pub const LAPIC_ISR: u64 = 0x100;
pub const LAPIC_TMR: u64 = 0x180;
pub const LAPIC_IRR: u64 = 0x200;
pub const LAPIC_ESR: u64 = 0x280;
pub const LAPIC_ICR_LO: u64 = 0x300;
pub const LAPIC_ICR_HI: u64 = 0x310;
pub const LAPIC_LVT_TIMER: u64 = 0x320;
pub const LAPIC_LVT_LINT0: u64 = 0x350;
pub const LAPIC_LVT_ERROR: u64 = 0x370;
pub const LAPIC_TIMER_ICR: u64 = 0x380;
pub const LAPIC_TIMER_CCR: u64 = 0x390;
pub const LAPIC_TIMER_DCR: u64 = 0x3E0;
pub const LAPIC_SELF_IPI: u64 = 0x3F0;
pub const X2APIC_MSR_BASE: u32 = 0x800;
pub const X2APIC_MSR_END: u32 = 0x83F;

const LVT_MASKED: u32 = 1 << 16;
const LVT_PERIODIC: u32 = 1 << 17;
const SVR_ENABLE: u32 = 1 << 8;
/// LVT registers: CMCI, timer, thermal, perf, LINT0, LINT1, error.
const LVT_OFFSETS: [u64; 7] = [0x2F0, 0x320, 0x330, 0x340, 0x350, 0x360, 0x370];

pub struct Lapic {
    id: u32,
    x2apic: bool,
    irr: [u32; 8],
    isr: [u32; 8],
    tmr: [u32; 8],
    tpr: u32,
    svr: u32,
    ldr: u32,
    dfr: u32,
    esr: u32,
    icr: u64,
    lvt: [u32; 7],
    timer_icr: u32,
    timer_dcr: u32,
    timer_start_ns: u64,
    /// When the armed timer fires next.
    timer_deadline_ns: Option<u64>,
    pub nmi_pending: bool,
}

fn bit_get(regs: &[u32; 8], v: u8) -> bool {
    regs[usize::from(v >> 5)] & (1 << (v & 31)) != 0
}

fn bit_set(regs: &mut [u32; 8], v: u8, on: bool) {
    let (word, bit) = (usize::from(v >> 5), 1u32 << (v & 31));
    if on {
        regs[word] |= bit;
    } else {
        regs[word] &= !bit;
    }
}

fn highest(regs: &[u32; 8]) -> Option<u8> {
    (0..8).rev().find(|&w| regs[w] != 0).map(|w| (w as u32 * 32 + 31 - regs[w].leading_zeros()) as u8)
}

impl Lapic {
    pub fn new(id: u32) -> Self {
        Self {
            id,
            x2apic: false,
            irr: [0; 8],
            isr: [0; 8],
            tmr: [0; 8],
            tpr: 0,
            svr: 0xFF,
            ldr: 0,
            dfr: 0xFFFF_FFFF,
            esr: 0,
            icr: 0,
            lvt: [LVT_MASKED; 7],
            timer_icr: 0,
            timer_dcr: 0,
            timer_start_ns: 0,
            timer_deadline_ns: None,
            nmi_pending: false,
        }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    pub fn x2apic(&self) -> bool {
        self.x2apic
    }

    /// `IA32_APIC_BASE.EXTD` changed.
    pub fn set_x2apic(&mut self, on: bool) {
        self.x2apic = on;
    }

    fn enabled(&self) -> bool {
        self.svr & SVR_ENABLE != 0
    }

    /// Accepts a fixed interrupt into IRR (`level`: its EOI goes back to the IOAPIC).
    pub fn accept(&mut self, vector: u8, level: bool) {
        if vector < 16 {
            self.esr |= 1 << 6; // illegal vector received
            return;
        }
        bit_set(&mut self.irr, vector, true);
        bit_set(&mut self.tmr, vector, level);
    }

    fn ppr(&self) -> u32 {
        let isrv = highest(&self.isr).map_or(0, u32::from);
        if self.tpr & 0xF0 >= isrv & 0xF0 { self.tpr & 0xFF } else { isrv & 0xF0 }
    }

    /// The highest requested vector whose priority class beats the processor priority.
    pub fn next_pending_irq(&self) -> Option<u8> {
        let v = highest(&self.irr)?;
        (self.enabled() && u32::from(v) & 0xF0 > self.ppr() & 0xF0).then_some(v)
    }

    /// The vCPU took `vector`: IRR -> ISR.
    pub fn ack_irq(&mut self, vector: u8) {
        bit_set(&mut self.irr, vector, false);
        bit_set(&mut self.isr, vector, true);
    }

    /// Ends the highest interrupt in service; returns its vector if it was level-triggered
    /// (the IOAPIC must hear of it).
    pub fn eoi(&mut self) -> Option<u8> {
        let v = highest(&self.isr)?;
        bit_set(&mut self.isr, v, false);
        bit_get(&self.tmr, v).then_some(v)
    }

    fn timer_divisor(&self) -> u64 {
        let v = (self.timer_dcr & 3) | ((self.timer_dcr >> 1) & 4);
        if v == 7 { 1 } else { 2 << v }
    }

    fn timer_period_ns(&self) -> u64 {
        ticks_to_ns(u64::from(self.timer_icr) * self.timer_divisor(), LAPIC_TIMER_HZ)
    }

    fn arm_timer(&mut self, now_ns: u64) {
        self.timer_start_ns = now_ns;
        self.timer_deadline_ns = (self.timer_icr != 0).then(|| now_ns.saturating_add(self.timer_period_ns().max(1)));
    }

    fn timer_ccr(&self, now_ns: u64) -> u32 {
        if self.timer_icr == 0 || (self.timer_deadline_ns.is_none() && self.lvt[1] & LVT_PERIODIC == 0) {
            return 0;
        }
        let elapsed = ticks(now_ns.saturating_sub(self.timer_start_ns), LAPIC_TIMER_HZ) / self.timer_divisor();
        let icr = u64::from(self.timer_icr);
        let done = if self.lvt[1] & LVT_PERIODIC != 0 { elapsed % icr } else { elapsed.min(icr) };
        (icr - done) as u32
    }

    /// Fires the timer if its deadline passed (periodic timers re-arm, missed periods
    /// coalesce into one interrupt).
    pub fn tick(&mut self, now_ns: u64) {
        let Some(deadline) = self.timer_deadline_ns else { return };
        if now_ns < deadline {
            return;
        }
        let lvt = self.lvt[1];
        if lvt & LVT_MASKED == 0 && self.enabled() {
            self.accept(lvt as u8, false);
        }
        if lvt & LVT_PERIODIC != 0 {
            let period = self.timer_period_ns().max(1);
            self.timer_deadline_ns = Some(now_ns.saturating_add(period - (now_ns - deadline) % period));
        } else {
            self.timer_deadline_ns = None;
        }
    }

    pub fn timer_deadline(&self) -> Option<u64> {
        self.timer_deadline_ns
    }

    fn ldr_value(&self) -> u32 {
        if self.x2apic { ((self.id >> 4) << 16) | (1 << (self.id & 0xF)) } else { self.ldr }
    }

    /// Whether a logical destination names this APIC.
    fn matches_logical(&self, dest: u32) -> bool {
        let ldr = self.ldr_value();
        if self.x2apic {
            ldr >> 16 == dest >> 16 && ldr & dest & 0xFFFF != 0
        } else {
            (ldr >> 24) & dest & 0xFF != 0
        }
    }

    /// Whether a physical destination names this APIC.
    fn matches_physical(&self, dest: u32) -> bool {
        dest == self.id || (!self.x2apic && dest == 0xFF) || (self.x2apic && dest == u32::MAX)
    }

    /// Reads a register at its xAPIC offset.
    pub fn read(&self, offset: u64, now_ns: u64) -> u32 {
        match offset {
            LAPIC_ID => if self.x2apic { self.id } else { self.id << 24 },
            LAPIC_VERSION => 0x0006_0014,
            LAPIC_TPR => self.tpr,
            LAPIC_PPR => self.ppr(),
            LAPIC_LDR => self.ldr_value(),
            LAPIC_DFR => self.dfr,
            LAPIC_SVR => self.svr,
            0x100..=0x170 => self.isr[((offset - LAPIC_ISR) >> 4) as usize],
            0x180..=0x1F0 => self.tmr[((offset - LAPIC_TMR) >> 4) as usize],
            0x200..=0x270 => self.irr[((offset - LAPIC_IRR) >> 4) as usize],
            LAPIC_ESR => self.esr,
            LAPIC_ICR_LO => self.icr as u32,
            LAPIC_ICR_HI => (self.icr >> 32) as u32,
            LAPIC_TIMER_ICR => self.timer_icr,
            LAPIC_TIMER_CCR => self.timer_ccr(now_ns),
            LAPIC_TIMER_DCR => self.timer_dcr,
            _ => LVT_OFFSETS.iter().position(|&o| o == offset).map_or(0, |i| self.lvt[i]),
        }
    }

    /// Writes a register at its xAPIC offset. What the write starts outside this APIC (an
    /// EOI for the IOAPIC, an IPI) is returned.
    pub fn write(&mut self, offset: u64, value: u32, now_ns: u64) -> LapicEffect {
        match offset {
            LAPIC_ID if !self.x2apic => self.id = value >> 24,
            LAPIC_TPR => self.tpr = value & 0xFF,
            LAPIC_EOI => return self.eoi().map_or(LapicEffect::None, LapicEffect::LevelEoi),
            LAPIC_LDR if !self.x2apic => self.ldr = value & 0xFF00_0000,
            LAPIC_DFR if !self.x2apic => self.dfr = value | 0x0FFF_FFFF,
            LAPIC_SVR => {
                self.svr = value & 0x13FF;
                if !self.enabled() {
                    self.lvt.iter_mut().for_each(|l| *l |= LVT_MASKED);
                }
            }
            LAPIC_ESR => self.esr = 0,
            LAPIC_ICR_HI if !self.x2apic => self.icr = (self.icr & 0xFFFF_FFFF) | (u64::from(value) << 32),
            LAPIC_ICR_LO => {
                self.icr = (self.icr & !0xFFFF_FFFF) | u64::from(value & !(1 << 12));
                return LapicEffect::Ipi(self.icr_message());
            }
            LAPIC_TIMER_ICR => {
                self.timer_icr = value;
                self.arm_timer(now_ns);
            }
            LAPIC_TIMER_DCR => self.timer_dcr = value & 0xB,
            LAPIC_SELF_IPI if self.x2apic => self.accept(value as u8, false),
            _ => {
                if let Some(i) = LVT_OFFSETS.iter().position(|&o| o == offset) {
                    let was_periodic = self.lvt[i] & LVT_PERIODIC != 0;
                    self.lvt[i] = if self.enabled() { value } else { value | LVT_MASKED };
                    if i == 1 && was_periodic != (value & LVT_PERIODIC != 0) {
                        self.arm_timer(now_ns);
                    }
                }
            }
        }
        LapicEffect::None
    }

    fn icr_message(&self) -> ApicMessage {
        let lo = self.icr as u32;
        let dest = if self.x2apic { (self.icr >> 32) as u32 } else { (self.icr >> 56) as u32 };
        ApicMessage { vector: lo as u8, mode: ((lo >> 8) & 7) as u8, logical: lo & (1 << 11) != 0, dest, level: false, shorthand: ((lo >> 18) & 3) as u8 }
    }

    /// An x2APIC MSR read (`None`: not an x2APIC register, or x2APIC is off: #GP).
    pub fn msr_read(&self, msr: u32, now_ns: u64) -> Option<u64> {
        if !self.x2apic || !(X2APIC_MSR_BASE..=X2APIC_MSR_END).contains(&msr) {
            return None;
        }
        Some(self.read_wide(u64::from(msr - X2APIC_MSR_BASE) << 4, now_ns))
    }

    /// Reads a register as an MSR holds it: the interrupt command in one piece.
    fn read_wide(&self, offset: u64, now_ns: u64) -> u64 {
        if offset == LAPIC_ICR_LO { self.icr } else { u64::from(self.read(offset, now_ns)) }
    }

    fn write_wide(&mut self, offset: u64, value: u64, now_ns: u64) -> LapicEffect {
        if offset == LAPIC_ICR_LO {
            self.icr = value & !(1 << 12);
            return LapicEffect::Ipi(self.icr_message());
        }
        self.write(offset, value as u32, now_ns)
    }

    /// An x2APIC MSR write (`None`: #GP).
    pub fn msr_write(&mut self, msr: u32, value: u64, now_ns: u64) -> Option<LapicEffect> {
        if !self.x2apic || !(X2APIC_MSR_BASE..=X2APIC_MSR_END).contains(&msr) {
            return None;
        }
        Some(self.write_wide(u64::from(msr - X2APIC_MSR_BASE) << 4, value, now_ns))
    }
}

/// What a LAPIC register write starts elsewhere.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LapicEffect {
    None,
    /// A level-triggered interrupt ended: the IOAPIC must clear its remote IRR.
    LevelEoi(u8),
    Ipi(ApicMessage),
}

// ---- 8259A PIC ----

#[derive(Clone, Copy, Debug, Default)]
struct PicChip {
    imr: u8,
    isr: u8,
    vector_base: u8,
    init_step: u8,
    icw4: bool,
    read_isr: bool,
    elcr: u8,
}

/// The two cascaded 8259As, as registers: init words, masks, OCW3 reads, ELCR.
#[derive(Default)]
pub struct Pic8259 {
    chips: [PicChip; 2],
}

impl Pic8259 {
    pub fn handles(port: u16) -> bool {
        matches!(port, 0x20 | 0x21 | 0xA0 | 0xA1 | 0x4D0 | 0x4D1)
    }

    fn chip(port: u16) -> usize {
        usize::from(port == 0xA0 || port == 0xA1 || port == 0x4D1)
    }

    pub fn read(&self, port: u16) -> u8 {
        let c = &self.chips[Self::chip(port)];
        match port {
            0x4D0 | 0x4D1 => c.elcr,
            0x20 | 0xA0 if c.read_isr => c.isr,
            0x20 | 0xA0 => 0, // IRR: nothing ever pends here
            _ => c.imr,
        }
    }

    pub fn write(&mut self, port: u16, value: u8) {
        let c = &mut self.chips[Self::chip(port)];
        match port {
            0x4D0 | 0x4D1 => c.elcr = value,
            0x20 | 0xA0 if value & 0x10 != 0 => {
                // ICW1: start initialisation.
                *c = PicChip { init_step: 1, icw4: value & 1 != 0, elcr: c.elcr, ..PicChip::default() };
            }
            0x20 | 0xA0 if value & 0x08 != 0 => c.read_isr = value & 3 == 3,
            0x20 | 0xA0 => {
                // OCW2: an EOI ends the highest in service.
                if value & 0x20 != 0 && c.isr != 0 {
                    c.isr &= !(1 << c.isr.trailing_zeros());
                }
            }
            _ => match c.init_step {
                1 => {
                    c.vector_base = value & 0xF8;
                    c.init_step = 2;
                }
                2 => c.init_step = if c.icw4 { 3 } else { 0 },
                3 => c.init_step = 0,
                _ => c.imr = value,
            },
        }
    }

    pub fn vector_base(&self, chip: usize) -> u8 {
        self.chips[chip & 1].vector_base
    }
}

// ---- 8254 PIT ----

#[derive(Clone, Copy, Debug, Default)]
struct PitChannel {
    mode: u8,
    access: u8,
    reload: u32,
    load_ns: u64,
    latch: Option<u16>,
    write_hi_next: bool,
    read_hi_next: bool,
    loaded: bool,
}

impl PitChannel {
    fn reload(&self) -> u64 {
        if self.reload == 0 { 0x1_0000 } else { u64::from(self.reload) }
    }

    fn periodic(&self) -> bool {
        matches!(self.mode, 2 | 3 | 6 | 7)
    }

    fn elapsed(&self, now_ns: u64) -> u64 {
        ticks(now_ns.saturating_sub(self.load_ns), PIT_HZ)
    }

    fn count(&self, now_ns: u64) -> u16 {
        let (reload, elapsed) = (self.reload(), self.elapsed(now_ns));
        let left = if self.periodic() { reload - elapsed % reload } else { reload.wrapping_sub(elapsed) & 0xFFFF };
        left as u16
    }

    fn out(&self, now_ns: u64) -> bool {
        self.loaded && if self.periodic() { self.elapsed(now_ns) % self.reload() < self.reload() / 2 } else { self.elapsed(now_ns) >= self.reload() }
    }
}

/// Channels 0 and 2 of an 8254 (channel 1, DRAM refresh, reads as idle).
#[derive(Default)]
pub struct Pit {
    channels: [PitChannel; 3],
    port61: u8,
    /// When channel 0 raises GSI 2 next.
    irq_deadline_ns: Option<u64>,
}

impl Pit {
    pub fn handles(port: u16) -> bool {
        matches!(port, 0x40..=0x43 | 0x61)
    }

    pub fn read(&mut self, port: u16, now_ns: u64) -> u8 {
        if port == 0x61 {
            return (self.port61 & 0x0F) | u8::from(self.channels[2].out(now_ns)) << 5;
        }
        let Some(ch) = self.channels.get_mut(usize::from(port - 0x40)) else { return 0xFF };
        let value = ch.latch.unwrap_or_else(|| ch.count(now_ns));
        let byte = match ch.access {
            1 => value as u8,
            2 => (value >> 8) as u8,
            _ => {
                let hi = ch.read_hi_next;
                ch.read_hi_next = !hi;
                if hi { (value >> 8) as u8 } else { value as u8 }
            }
        };
        if ch.access != 3 || !ch.read_hi_next {
            ch.latch = None;
        }
        byte
    }

    pub fn write(&mut self, port: u16, value: u8, now_ns: u64) {
        match port {
            0x61 => self.port61 = value & 0x0F,
            0x43 => {
                let index = usize::from(value >> 6);
                let Some(ch) = self.channels.get_mut(index) else { return };
                let access = (value >> 4) & 3;
                if access == 0 {
                    ch.latch = Some(ch.count(now_ns));
                    ch.read_hi_next = false;
                } else {
                    *ch = PitChannel { mode: (value >> 1) & 7, access, ..PitChannel::default() };
                    if index == 0 {
                        self.irq_deadline_ns = None;
                    }
                }
            }
            0x40..=0x42 => {
                let index = usize::from(port - 0x40);
                let ch = &mut self.channels[index];
                ch.reload = match ch.access {
                    1 => u32::from(value),
                    2 => u32::from(value) << 8,
                    _ if ch.write_hi_next => (ch.reload & 0xFF) | (u32::from(value) << 8),
                    _ => u32::from(value),
                };
                let complete = ch.access != 3 || ch.write_hi_next;
                if ch.access == 3 {
                    ch.write_hi_next = !ch.write_hi_next;
                }
                if complete {
                    ch.load_ns = now_ns;
                    ch.loaded = true;
                    if index == 0 {
                        self.irq_deadline_ns = Some(now_ns.saturating_add(ticks_to_ns(ch.reload(), PIT_HZ).max(1)));
                    }
                }
            }
            _ => {}
        }
    }

    /// `true` when channel 0 reached its terminal count since the last call (missed periods
    /// coalesce into one edge).
    pub fn tick(&mut self, now_ns: u64) -> bool {
        let Some(deadline) = self.irq_deadline_ns.filter(|&d| now_ns >= d) else { return false };
        let ch = &self.channels[0];
        self.irq_deadline_ns = ch.periodic().then(|| {
            let period = ticks_to_ns(ch.reload(), PIT_HZ).max(1);
            now_ns.saturating_add(period - (now_ns - deadline) % period)
        });
        true
    }

    pub fn deadline(&self) -> Option<u64> {
        self.irq_deadline_ns
    }
}

// ---- the whole chip set ----

/// Every interrupt controller and timer of the machine.
pub struct IrqChip {
    pub pic: Pic8259,
    pub ioapic: IoApic,
    pub lapics: Vec<Lapic>,
    pub pit: Pit,
    /// INIT and SIPI messages for the machine to act on: `(vcpu, mode, vector)`.
    pub startup: Vec<(usize, u8, u8)>,
}

impl IrqChip {
    pub fn new(vcpus: usize) -> Self {
        let lapics = (0..vcpus).map(|id| Lapic::new(id as u32)).collect();
        Self { pic: Pic8259::default(), ioapic: IoApic::new(), lapics, pit: Pit::default(), startup: Vec::new() }
    }

    fn deliver(&mut self, messages: Vec<ApicMessage>, from: Option<usize>) {
        for m in messages {
            let targets: Vec<usize> = (0..self.lapics.len())
                .filter(|&i| match m.shorthand {
                    1 => Some(i) == from,
                    2 => true,
                    3 => Some(i) != from,
                    _ if m.logical => self.lapics[i].matches_logical(m.dest),
                    _ => self.lapics[i].matches_physical(m.dest),
                })
                .collect();
            // Lowest priority: one target is enough.
            let targets = if m.mode == 1 { &targets[..targets.len().min(1)] } else { &targets[..] };
            for &i in targets {
                match m.mode {
                    0 | 1 => self.lapics[i].accept(m.vector, m.level),
                    4 => self.lapics[i].nmi_pending = true,
                    5 | 6 => self.startup.push((i, m.mode, m.vector)),
                    _ => {}
                }
            }
        }
    }

    /// Sets the level of input `gsi` (edge entries fire on the rising edge).
    pub fn set_irq_line(&mut self, gsi: u32, level: bool) {
        let mut out = Vec::new();
        self.ioapic.set_irq(gsi, level, &mut out);
        self.deliver(out, None);
    }

    /// A device signalled a new event on `gsi`: an edge entry fires even if the line was
    /// already up; a level entry sees its line asserted.
    pub fn pulse_irq(&mut self, gsi: u32) {
        if self.ioapic.redir(gsi as usize) & REDIR_LEVEL == 0 {
            self.set_irq_line(gsi, false);
        }
        self.set_irq_line(gsi, true);
    }

    pub fn next_pending_irq(&self, vcpu: usize) -> Option<u8> {
        self.lapics.get(vcpu)?.next_pending_irq()
    }

    pub fn ack_irq(&mut self, vcpu: usize, vector: u8) {
        if let Some(lapic) = self.lapics.get_mut(vcpu) {
            lapic.ack_irq(vector);
        }
    }

    fn apply(&mut self, vcpu: usize, effect: LapicEffect) {
        match effect {
            LapicEffect::None => {}
            LapicEffect::LevelEoi(vector) => {
                let mut out = Vec::new();
                self.ioapic.eoi(vector, &mut out);
                self.deliver(out, None);
            }
            LapicEffect::Ipi(m) => self.deliver(vec![m], Some(vcpu)),
        }
    }

    pub fn eoi(&mut self, vcpu: usize) {
        if let Some(vector) = self.lapics.get_mut(vcpu).and_then(Lapic::eoi) {
            self.apply(vcpu, LapicEffect::LevelEoi(vector));
        }
    }

    pub fn lapic_read(&self, vcpu: usize, offset: u64, now_ns: u64) -> u32 {
        self.lapics.get(vcpu).filter(|l| !l.x2apic()).map_or(0, |l| l.read(offset & 0xFF0, now_ns))
    }

    pub fn lapic_write(&mut self, vcpu: usize, offset: u64, value: u32, now_ns: u64) {
        let Some(lapic) = self.lapics.get_mut(vcpu).filter(|l| !l.x2apic()) else { return };
        let effect = lapic.write(offset & 0xFF0, value, now_ns);
        self.apply(vcpu, effect);
    }

    pub fn x2apic_msr_read(&self, vcpu: usize, msr: u32, now_ns: u64) -> Option<u64> {
        self.lapics.get(vcpu)?.msr_read(msr, now_ns)
    }

    pub fn x2apic_msr_write(&mut self, vcpu: usize, msr: u32, value: u64, now_ns: u64) -> bool {
        let Some(effect) = self.lapics.get_mut(vcpu).and_then(|l| l.msr_write(msr, value, now_ns)) else { return false };
        self.apply(vcpu, effect);
        true
    }

    /// A register behind a synthetic MSR, which works whether or not x2APIC is on.
    pub fn synthetic_read(&self, vcpu: usize, offset: u64, now_ns: u64) -> u64 {
        self.lapics.get(vcpu).map_or(0, |l| l.read_wide(offset, now_ns))
    }

    pub fn synthetic_write(&mut self, vcpu: usize, offset: u64, value: u64, now_ns: u64) {
        if let Some(lapic) = self.lapics.get_mut(vcpu) {
            let effect = lapic.write_wide(offset, value, now_ns);
            self.apply(vcpu, effect);
        }
    }

    pub fn ioapic_read(&self, offset: u64) -> u32 {
        self.ioapic.mmio_read(offset)
    }

    pub fn ioapic_write(&mut self, offset: u64, value: u32) {
        let mut out = Vec::new();
        self.ioapic.mmio_write(offset, value, &mut out);
        self.deliver(out, None);
    }

    /// Whether `port` is the PIC's, the PIT's or the PM timer's.
    pub fn handles_port(port: u16) -> bool {
        Pic8259::handles(port) || Pit::handles(port) || (PM_TIMER_PORT..PM_TIMER_PORT + 4).contains(&port)
    }

    pub fn pio_read(&mut self, port: u16, size: u8, now_ns: u64) -> u32 {
        if (PM_TIMER_PORT..PM_TIMER_PORT + 4).contains(&port) {
            let value = ticks(now_ns, PM_TIMER_HZ) as u32;
            let shift = 8 * u32::from(port - PM_TIMER_PORT);
            return value >> shift & if size >= 4 { u32::MAX } else { (1 << (8 * u32::from(size))) - 1 };
        }
        if Pit::handles(port) {
            return u32::from(self.pit.read(port, now_ns));
        }
        u32::from(self.pic.read(port))
    }

    pub fn pio_write(&mut self, port: u16, value: u32, now_ns: u64) {
        if Pit::handles(port) {
            self.pit.write(port, value as u8, now_ns);
        } else if Pic8259::handles(port) {
            self.pic.write(port, value as u8);
        }
    }

    /// Advances the timers to `now_ns`, raising what fired.
    pub fn tick(&mut self, now_ns: u64) {
        if self.pit.tick(now_ns) {
            self.pulse_irq(PIT_GSI);
            self.set_irq_line(PIT_GSI, false);
        }
        self.lapics.iter_mut().for_each(|l| l.tick(now_ns));
    }

    /// The earliest time a timer fires.
    pub fn next_deadline(&self) -> Option<u64> {
        self.lapics.iter().filter_map(Lapic::timer_deadline).chain(self.pit.deadline()).min()
    }
}

state_fields!(IoApic { id, select, redir, lines });
state_fields!(Lapic {
    id, x2apic, irr, isr, tmr, tpr, svr, ldr, dfr, esr, icr, lvt, timer_icr,
    timer_dcr, timer_start_ns, timer_deadline_ns, nmi_pending,
});
state_fields!(PicChip { imr, isr, vector_base, init_step, icw4, read_isr, elcr });
state_fields!(Pic8259 { chips });
state_fields!(PitChannel { mode, access, reload, load_ns, latch, write_hi_next, read_hi_next, loaded });
state_fields!(Pit { channels, port61, irq_deadline_ns });

impl SaveState for IrqChip {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        self.pic.save(out)?;
        self.ioapic.save(out)?;
        save_count(out, self.lapics.len())?;
        for lapic in &self.lapics {
            lapic.save(out)?;
        }
        self.pit.save(out)?;
        save_count(out, self.startup.len())?;
        for &(target, mode, vector) in &self.startup {
            u8::try_from(target).map_err(|_| SnapError::Invalid)?.save(out)?;
            mode.save(out)?;
            vector.save(out)?;
        }
        Ok(())
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.pic.load(r)?;
        self.ioapic.load(r)?;
        if r.count(self.lapics.len())? != self.lapics.len() {
            return Err(SnapError::Layout);
        }
        for lapic in &mut self.lapics {
            lapic.load(r)?;
        }
        self.pit.load(r)?;
        // A single IOAPIC EOI may dispatch every pin to every LAPIC before
        // the bus folds the resulting startup messages into its latches.
        let count = r.count(IOAPIC_PINS * self.lapics.len())?;
        self.startup.clear();
        for _ in 0..count {
            let target = usize::from(r.read::<u8>()?);
            let mode = r.read()?;
            if target >= self.lapics.len() || !matches!(mode, 5 | 6) {
                return Err(SnapError::Invalid);
            }
            self.startup.push((target, mode, r.read()?));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_restores_interrupts_timers_and_pending_startup() {
        let mut chip = IrqChip::new(2);
        chip.pio_write(0x21, 0xFE, 0);
        chip.pio_write(0xA0, 0x11, 0);
        chip.ioapic_write(0, 0x10);
        chip.ioapic_write(0x10, 0x45 | REDIR_LEVEL as u32);
        chip.set_irq_line(0, true);
        chip.ack_irq(0, 0x45);
        chip.lapic_write(1, LAPIC_SVR, 0x1FF, 0);
        chip.lapic_write(1, LAPIC_LVT_TIMER, LVT_PERIODIC | 0x61, 0);
        chip.lapic_write(1, LAPIC_TIMER_ICR, 400, 50);
        chip.lapics[1].nmi_pending = true;
        chip.pio_write(0x43, 0x34, 50);
        chip.pio_write(0x40, 32, 50);
        chip.pio_write(0x40, 0, 50);
        chip.pio_write(0x43, 0, 60);
        chip.startup.push((1, 6, 9));
        let mut restored = IrqChip::new(2);
        crate::snapshot::round_trip(&chip, &mut restored);
        assert_eq!(restored.startup, chip.startup);
        assert_eq!(restored.next_deadline(), Some(850));
        restored.tick(850);
        assert_eq!(restored.next_pending_irq(1), Some(0x61));
        assert_eq!(restored.next_deadline(), Some(1650));
    }

    #[test]
    fn irqchip_ioapic_lapic_priority_and_eoi() {
        let mut chip = IrqChip::new(2);
        let now = 1_000;
        // Software-enable both LAPICs.
        for vcpu in 0..2 {
            chip.lapic_write(vcpu, LAPIC_SVR, SVR_ENABLE | 0xFF, now);
        }
        let route = |chip: &mut IrqChip, gsi: u32, low: u32, dest: u32| {
            chip.ioapic_write(0x00, 0x10 + 2 * gsi);
            chip.ioapic_write(0x10, low);
            chip.ioapic_write(0x00, 0x11 + 2 * gsi);
            chip.ioapic_write(0x10, dest << 24);
        };
        // GSI 5 -> vector 0x45 (level), GSI 1 -> vector 0x41 (edge), both to APIC 0.
        route(&mut chip, 5, 0x45 | REDIR_LEVEL as u32, 0);
        route(&mut chip, 1, 0x41, 0);
        chip.ioapic_write(0x00, 0x10 + 10);
        assert_eq!(chip.ioapic_read(0x10), 0x45 | REDIR_LEVEL as u32, "redirection entry reads back");
        chip.ioapic_write(0x00, 1);
        assert_eq!(chip.ioapic_read(0x10), 0x0017_0020, "24 pins, version 0x20");

        // Line up -> 0x45 pending on vCPU 0 only.
        chip.set_irq_line(5, true);
        assert_eq!(chip.next_pending_irq(0), Some(0x45));
        assert_eq!(chip.next_pending_irq(1), None, "routed to APIC 0 only");
        chip.ack_irq(0, 0x45);
        assert_eq!(chip.lapic_read(0, LAPIC_ISR + 0x20, now), 1 << 5, "0x45 in service");
        assert_eq!(chip.ioapic.redir(5) & REDIR_REMOTE_IRR, REDIR_REMOTE_IRR, "remote IRR set while in service");

        // 0x41 is in the same priority class as 0x45: held back until the EOI.
        chip.set_irq_line(1, true);
        assert_eq!(chip.lapic_read(0, LAPIC_IRR + 0x20, now), 1 << 1, "0x41 requested");
        assert_eq!(chip.next_pending_irq(0), None, "lower vector blocked by ISR");
        assert_eq!(chip.lapic_read(0, LAPIC_PPR, now), 0x40, "PPR follows ISR");
        chip.set_irq_line(5, false);
        chip.lapic_write(0, LAPIC_EOI, 0, now);
        assert_eq!(chip.lapic_read(0, LAPIC_ISR + 0x20, now), 0, "EOI clears ISR");
        assert_eq!(chip.ioapic.redir(5) & REDIR_REMOTE_IRR, 0, "level EOI reached the IOAPIC");
        assert_eq!(chip.next_pending_irq(0), Some(0x41), "EOI unlocks the lower vector");
        chip.ack_irq(0, 0x41);
        chip.eoi(0);

        // Both pending at once: the higher vector goes first; TPR holds back lower classes.
        chip.set_irq_line(1, false);
        chip.set_irq_line(1, true);
        chip.set_irq_line(5, true);
        assert_eq!(chip.next_pending_irq(0), Some(0x45), "priority arbitration");
        chip.lapic_write(0, LAPIC_TPR, 0x50, now);
        assert_eq!(chip.next_pending_irq(0), None, "TPR 0x50 masks class 4");
        chip.lapic_write(0, LAPIC_TPR, 0, now);

        // A level line still up after EOI fires again.
        chip.ack_irq(0, 0x45);
        chip.eoi(0);
        assert_eq!(chip.next_pending_irq(0), Some(0x45), "asserted level line re-fires after EOI");

        // LVT timer: one-shot fires at its deadline, not before; periodic re-arms.
        let lapic = &mut chip.lapics[1];
        lapic.write(LAPIC_TIMER_DCR, 0xB, now); // divide by 1
        lapic.write(LAPIC_LVT_TIMER, 0x30, now);
        lapic.write(LAPIC_TIMER_ICR, 10_000, now);
        assert_eq!(chip.next_deadline(), Some(now + 10_000), "deadline = ICR ticks at 1 GHz");
        assert_eq!(chip.lapic_read(1, LAPIC_TIMER_CCR, now + 4_000), 6_000, "current count runs down");
        chip.tick(now + 9_999);
        assert_eq!(chip.next_pending_irq(1), None, "not before the deadline");
        chip.tick(now + 10_000);
        assert_eq!(chip.next_pending_irq(1), Some(0x30), "LVT timer fired at the deadline");
        assert_eq!(chip.lapics[1].timer_deadline(), None, "one-shot disarms");
        chip.ack_irq(1, 0x30);
        chip.eoi(1);
        chip.lapic_write(1, LAPIC_LVT_TIMER, 0x31 | LVT_PERIODIC, now + 20_000);
        chip.lapic_write(1, LAPIC_TIMER_ICR, 1_000, now + 20_000);
        chip.tick(now + 23_500);
        assert_eq!(chip.next_pending_irq(1), Some(0x31), "periodic timer fired");
        assert_eq!(chip.lapics[1].timer_deadline(), Some(now + 24_000), "missed periods coalesce, next on the period grid");

        // A fixed IPI from vCPU 1 to APIC 0, and INIT/SIPI collected for the machine.
        chip.lapic_write(1, LAPIC_ICR_HI, 0, now);
        chip.lapic_write(1, LAPIC_ICR_LO, 0x60, now);
        assert_eq!(chip.lapic_read(0, LAPIC_IRR + 0x30, now), 1, "IPI vector 0x60 reached APIC 0");
        chip.lapic_write(0, LAPIC_ICR_HI, 1 << 24, now);
        chip.lapic_write(0, LAPIC_ICR_LO, 0x500, now);
        chip.lapic_write(0, LAPIC_ICR_LO, 0x600 | 0x9A, now);
        assert_eq!(chip.startup, vec![(1, 5, 0), (1, 6, 0x9A)], "INIT then SIPI to APIC 1");
    }
}
