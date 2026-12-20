//! Generic Timer on the decoupled virtual clock: one 24 MHz tick per eight
//! retired instructions, coarse idle advance in whole milliseconds, and a
//! forward-only wall-clock anchor. The comparator registers live on `Cpu`.
use crate::{
    bus::{TIMER_PHYS_IRQ, TIMER_VIRT_IRQ},
    cpu::Cpu,
    dev::GicV2,
    SoftVmError,
};

pub const CNTFRQ_HZ: u64 = 24_000_000;
pub const INSNS_PER_TICK_SHIFT: u32 = 3;
pub const IDLE_QUANTUM_TICKS: u64 = 24_000;

/// Rounds an idle advance up to whole milliseconds of virtual time.
pub fn quantize_idle_ticks(ticks: u64) -> u64 {
    if ticks == 0 {
        0
    } else {
        ticks.div_ceil(IDLE_QUANTUM_TICKS).saturating_mul(IDLE_QUANTUM_TICKS)
    }
}

/// Virtual ticks to nanoseconds, saturating at `u64::MAX` for far-future deadlines.
pub fn ticks_to_ns_sat(ticks: u64) -> u64 {
    let ns = u128::from(ticks) * 1_000_000_000 / u128::from(CNTFRQ_HZ);
    ns.min(u128::from(u64::MAX)) as u64
}

/// `(ctl & 3) == 1`: enabled and not masked.
fn armed(ctl: u64) -> bool {
    ctl & 3 == 1
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GenericTimer {
    pub wall_epoch_ns: u64,
    pub wall_anchor_ticks: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenericTimerState {
    pub virtual_ticks: u64,
    pub insn_tick_rem: u8,
    pub cntv_ctl_el0: u64,
    pub cntv_cval_el0: u64,
    pub cntp_ctl_el0: u64,
    pub cntp_cval_el0: u64,
    pub cntkctl_el1: u64,
    pub wall_epoch_ns: u64,
    pub wall_anchor_ticks: u64,
}

impl GenericTimer {
    fn comparators(cpu: &Cpu) -> [(u64, u64); 2] {
        [(cpu.cntv_ctl_el0, cpu.cntv_cval_el0), (cpu.cntp_ctl_el0, cpu.cntp_cval_el0)]
    }

    pub fn virt_irq_asserted(&self, cpu: &Cpu) -> bool {
        armed(cpu.cntv_ctl_el0) && cpu.virtual_ticks >= cpu.cntv_cval_el0
    }

    pub fn phys_irq_asserted(&self, cpu: &Cpu) -> bool {
        armed(cpu.cntp_ctl_el0) && cpu.virtual_ticks >= cpu.cntp_cval_el0
    }

    /// Instructions until the nearest armed comparator that has not fired yet.
    /// Fired comparators are left out, so the result is never zero.
    pub fn insns_until_next_deadline(&self, cpu: &Cpu) -> Option<u64> {
        let now = cpu.virtual_ticks;
        let rem = u64::from(cpu.insn_tick_rem);
        Self::comparators(cpu)
            .into_iter()
            .filter(|&(ctl, cval)| armed(ctl) && cval > now)
            .map(|(_, cval)| (cval - now).saturating_mul(1 << INSNS_PER_TICK_SHIFT).saturating_sub(rem).max(1))
            .min()
    }

    /// Virtual nanoseconds until the nearest armed comparator fires (0 if one
    /// has), whatever the GIC would do with its interrupt.
    pub fn next_wake_in_ns(&self, cpu: &Cpu) -> Option<u64> {
        let now = cpu.virtual_ticks;
        Self::comparators(cpu)
            .into_iter()
            .filter(|&(ctl, _)| armed(ctl))
            .map(|(_, cval)| ticks_to_ns_sat(cval.saturating_sub(now)))
            .min()
    }

    /// The wake-up for a CPU in WFI with nothing signalled: virtual nanoseconds
    /// until the nearest armed comparator that has not fired yet and whose PPI
    /// the GIC would signal. A fired comparator the GIC holds back, or a PPI it
    /// cannot deliver, never wakes the CPU, so it gives no deadline.
    pub fn next_deliverable_wake_in_ns(&self, cpu: &Cpu, gic: &GicV2) -> Option<u64> {
        let now = cpu.virtual_ticks;
        let [(vctl, vcval), (pctl, pcval)] = Self::comparators(cpu);
        [(vctl, vcval, TIMER_VIRT_IRQ), (pctl, pcval, TIMER_PHYS_IRQ)]
            .into_iter()
            .filter(|&(ctl, cval, irq)| armed(ctl) && cval > now && gic.can_signal_irq(irq))
            .map(|(_, cval, _)| ticks_to_ns_sat(cval - now))
            .min()
    }

    pub fn set_wall_clock(&mut self, epoch_ns: u64, virtual_ticks: u64) {
        self.wall_epoch_ns = epoch_ns;
        self.wall_anchor_ticks = virtual_ticks;
    }

    /// Re-anchors only when the host clock is ahead, so guest time never steps back.
    pub fn sync_wall_clock_forward(&mut self, epoch_ns: u64, virtual_ticks: u64) {
        if epoch_ns > self.virtual_wall_ns(virtual_ticks) {
            self.set_wall_clock(epoch_ns, virtual_ticks);
        }
    }

    pub fn virtual_wall_ns(&self, virtual_ticks: u64) -> u64 {
        let elapsed = virtual_ticks.saturating_sub(self.wall_anchor_ticks);
        self.wall_epoch_ns.saturating_add(ticks_to_ns_sat(elapsed))
    }

    pub fn snapshot(&self, cpu: &Cpu) -> GenericTimerState {
        GenericTimerState {
            virtual_ticks: cpu.virtual_ticks,
            insn_tick_rem: cpu.insn_tick_rem,
            cntv_ctl_el0: cpu.cntv_ctl_el0,
            cntv_cval_el0: cpu.cntv_cval_el0,
            cntp_ctl_el0: cpu.cntp_ctl_el0,
            cntp_cval_el0: cpu.cntp_cval_el0,
            cntkctl_el1: cpu.cntkctl_el1,
            wall_epoch_ns: self.wall_epoch_ns,
            wall_anchor_ticks: self.wall_anchor_ticks,
        }
    }

    pub fn restore(&mut self, cpu: &mut Cpu, state: &GenericTimerState) -> Result<(), SoftVmError> {
        if state.insn_tick_rem >= 1 << INSNS_PER_TICK_SHIFT || (state.cntv_ctl_el0 | state.cntp_ctl_el0) & !3 != 0 {
            return Err(SoftVmError::InvalidSnapshot("timer state"));
        }
        cpu.virtual_ticks = state.virtual_ticks;
        cpu.insn_tick_rem = state.insn_tick_rem;
        cpu.cntv_ctl_el0 = state.cntv_ctl_el0;
        cpu.cntv_cval_el0 = state.cntv_cval_el0;
        cpu.cntp_ctl_el0 = state.cntp_ctl_el0;
        cpu.cntp_cval_el0 = state.cntp_cval_el0;
        cpu.cntkctl_el1 = state.cntkctl_el1;
        self.set_wall_clock(state.wall_epoch_ns, state.wall_anchor_ticks);
        Ok(())
    }
}
