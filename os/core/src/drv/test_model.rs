//! Deterministic hardware models for host tests: scripted registers, clocks that step, freeze
//! or jump back, recorded cache maintenance, a DMA pool that refuses wrong frees, interrupt
//! lines that clear or wedge, and thermal sensors that spike or go missing.
//!
//! The production contracts run unchanged against these models, so a driver's logic and the
//! Wave 1 rules are tested with the same code that runs on hardware. Everything is
//! allocation-free and single-threaded (`Cell`), and every trace is reproducible.
#![forbid(unsafe_code)]

use super::dma::{CacheOps, DmaRange};
use super::irq::Progress;
use super::power::{SensorSource, SensorValidity, ThermalReading};
use super::{Clock, Mmio};
use core::cell::Cell;

/// Writes the register log keeps; older writes are counted but not kept.
pub const MMIO_LOG: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Settle {
    Never,
    /// The register reads `value` once `reads` more reads have happened.
    After { reads: u32, value: u32 },
}

/// `N` 32-bit registers at offsets `0, 4, ..`, with write-one-to-clear and read-to-clear bits,
/// registers that converge after a number of reads, and a log of writes in order.
pub struct MockMmio<const N: usize> {
    regs: [Cell<u32>; N],
    w1c: [Cell<u32>; N],
    read_clear: [Cell<u32>; N],
    settle: [Cell<Settle>; N],
    reads: [Cell<u32>; N],
    log: [Cell<(u32, u32)>; MMIO_LOG],
    writes: Cell<usize>,
}

impl<const N: usize> Default for MockMmio<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> MockMmio<N> {
    pub const fn new() -> Self {
        Self {
            regs: [const { Cell::new(0) }; N],
            w1c: [const { Cell::new(0) }; N],
            read_clear: [const { Cell::new(0) }; N],
            settle: [const { Cell::new(Settle::Never) }; N],
            reads: [const { Cell::new(0) }; N],
            log: [const { Cell::new((0, 0)) }; MMIO_LOG],
            writes: Cell::new(0),
        }
    }

    fn index(off: u32) -> usize {
        let index = off as usize / 4;
        assert!(off % 4 == 0 && index < N, "register {off:#x} outside the {N}-register model");
        index
    }

    /// Sets what the register holds, as the device would, without logging a write.
    pub fn set(&self, off: u32, value: u32) {
        self.regs[Self::index(off)].set(value);
    }

    /// The register's value, without the side effects of a read.
    pub fn peek(&self, off: u32) -> u32 {
        self.regs[Self::index(off)].get()
    }

    /// Bits in `mask` clear when written with one and ignore writes of zero.
    pub fn set_w1c(&self, off: u32, mask: u32) {
        self.w1c[Self::index(off)].set(mask);
    }

    /// Bits in `mask` clear when the register is read.
    pub fn set_read_clear(&self, off: u32, mask: u32) {
        self.read_clear[Self::index(off)].set(mask);
    }

    /// The register reads `value` once `reads` more reads have happened (a device converging).
    pub fn settle_after(&self, off: u32, reads: u32, value: u32) {
        self.settle[Self::index(off)].set(Settle::After { reads, value });
    }

    pub fn reads(&self, off: u32) -> u32 {
        self.reads[Self::index(off)].get()
    }

    pub fn write_count(&self) -> usize {
        self.writes.get()
    }

    /// The kept writes, oldest first, as `(offset, value)`.
    pub fn write_log(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let count = self.writes.get();
        let kept = count.min(MMIO_LOG);
        (count - kept..count).map(move |i| self.log[i % MMIO_LOG].get())
    }
}

impl<const N: usize> Mmio for MockMmio<N> {
    fn r8(&self, off: u32) -> u8 {
        (self.r32(off & !3) >> ((off & 3) * 8)) as u8
    }

    fn r16(&self, off: u32) -> u16 {
        (self.r32(off & !3) >> ((off & 2) * 8)) as u16
    }

    fn r32(&self, off: u32) -> u32 {
        let i = Self::index(off);
        self.reads[i].set(self.reads[i].get() + 1);
        if let Settle::After { reads, value } = self.settle[i].get() {
            if reads == 0 {
                self.regs[i].set(value);
                self.settle[i].set(Settle::Never);
            } else {
                self.settle[i].set(Settle::After { reads: reads - 1, value });
            }
        }
        let value = self.regs[i].get();
        self.regs[i].set(value & !self.read_clear[i].get());
        value
    }

    fn w8(&self, off: u32, v: u8) {
        let shift = (off & 3) * 8;
        self.w32(off & !3, (self.peek(off & !3) & !(0xFF << shift)) | u32::from(v) << shift)
    }

    fn w16(&self, off: u32, v: u16) {
        let shift = (off & 2) * 8;
        self.w32(off & !3, (self.peek(off & !3) & !(0xFFFF << shift)) | u32::from(v) << shift)
    }

    fn w32(&self, off: u32, v: u32) {
        let i = Self::index(off);
        let w1c = self.w1c[i].get();
        let old = self.regs[i].get();
        self.regs[i].set((old & w1c & !v) | (v & !w1c));
        let n = self.writes.get();
        self.log[n % MMIO_LOG].set((off, v));
        self.writes.set(n + 1);
    }
}

/// A monotonic clock that advances only when told, steps on every reading (time passing
/// inside a poll), freezes (a stalled counter), or jumps back (a non-monotonic source).
pub struct MockClock {
    now: Cell<u64>,
    step: Cell<u64>,
    frozen: Cell<bool>,
    waits: Cell<u64>,
}

impl MockClock {
    pub const fn new(start_ns: u64) -> Self {
        Self::stepping(start_ns, 0)
    }

    /// Every reading advances the clock by `step_ns` after returning.
    pub const fn stepping(start_ns: u64, step_ns: u64) -> Self {
        Self { now: Cell::new(start_ns), step: Cell::new(step_ns), frozen: Cell::new(false), waits: Cell::new(0) }
    }

    pub fn advance(&self, ns: u64) {
        if !self.frozen.get() {
            self.now.set(self.now.get() + ns);
        }
    }

    /// Sets the time outright, backwards included.
    pub fn set(&self, ns: u64) {
        self.now.set(ns);
    }

    pub fn freeze(&self) {
        self.frozen.set(true);
    }

    pub fn thaw(&self) {
        self.frozen.set(false);
    }

    /// The time, without the step a reading takes.
    pub fn peek(&self) -> u64 {
        self.now.get()
    }

    pub fn waits(&self) -> u64 {
        self.waits.get()
    }
}

impl Clock for MockClock {
    fn now_ns(&self) -> u64 {
        let now = self.now.get();
        self.advance(self.step.get());
        now
    }

    fn wait(&self, ns: u64) {
        self.waits.set(self.waits.get() + 1);
        self.advance(ns);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CacheOp {
    Clean,
    Invalidate,
    CleanInvalidate,
    Barrier,
    WcFlush,
}

/// Records each cache maintenance operation in order; `N` are kept, the rest counted.
pub struct RecordingCache<const N: usize = 32> {
    ops: [(CacheOp, DmaRange); N],
    len: usize,
    dropped: usize,
}

impl<const N: usize> Default for RecordingCache<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> RecordingCache<N> {
    pub const fn new() -> Self {
        Self { ops: [(CacheOp::Barrier, DmaRange { bus: 0, len: 0 }); N], len: 0, dropped: 0 }
    }

    pub fn ops(&self) -> &[(CacheOp, DmaRange)] {
        &self.ops[..self.len]
    }

    pub fn dropped(&self) -> usize {
        self.dropped
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.dropped = 0;
    }

    fn record(&mut self, op: CacheOp, range: DmaRange) {
        if self.len < N {
            self.ops[self.len] = (op, range);
            self.len += 1;
        } else {
            self.dropped += 1;
        }
    }
}

impl<const N: usize> CacheOps for RecordingCache<N> {
    fn clean(&mut self, range: DmaRange) {
        self.record(CacheOp::Clean, range);
    }

    fn invalidate(&mut self, range: DmaRange) {
        self.record(CacheOp::Invalidate, range);
    }

    fn clean_invalidate(&mut self, range: DmaRange) {
        self.record(CacheOp::CleanInvalidate, range);
    }

    fn barrier(&mut self) {
        self.record(CacheOp::Barrier, DmaRange { bus: 0, len: 0 });
    }

    fn wc_flush(&mut self) {
        self.record(CacheOp::WcFlush, DmaRange { bus: 0, len: 0 });
    }
}

/// A bump allocator over device-visible memory that tracks what was handed back. A free of a
/// range it never gave out, or of one already freed, panics: the test caught a wrong release.
pub struct MockDmaPool<const N: usize> {
    base: u64,
    end: u64,
    granule: u64,
    next: u64,
    given: [DmaRange; N],
    freed: [bool; N],
    count: usize,
}

impl<const N: usize> MockDmaPool<N> {
    pub const fn new(base: u64, len: u64, granule: u64) -> Self {
        Self { base, end: base + len, granule, next: base, given: [DmaRange { bus: 0, len: 0 }; N], freed: [false; N], count: 0 }
    }

    /// `len` bytes rounded up to the granule, or `None` when the pool or its ledger is full.
    pub fn alloc(&mut self, len: u64) -> Option<DmaRange> {
        let len = len.div_ceil(self.granule) * self.granule;
        if self.count == N || self.end - self.next < len {
            return None;
        }
        let range = DmaRange { bus: self.next, len };
        self.next += len;
        self.given[self.count] = range;
        self.count += 1;
        Some(range)
    }

    pub fn free(&mut self, range: DmaRange) {
        let i = self.given[..self.count].iter().position(|g| *g == range).unwrap_or_else(|| panic!("{range:?} was never allocated"));
        assert!(!self.freed[i], "{range:?} freed twice");
        self.freed[i] = true;
    }

    pub fn is_freed(&self, range: DmaRange) -> bool {
        self.given[..self.count].iter().zip(&self.freed).any(|(g, &freed)| *g == range && freed)
    }

    /// Ranges handed out and not yet freed.
    pub fn outstanding(&self) -> usize {
        self.freed[..self.count].iter().filter(|&&freed| !freed).count()
    }

    pub const fn base(&self) -> u64 {
        self.base
    }
}

/// A device's interrupt cause: completions the producer has published and the service has not
/// taken. A wedged line keeps interrupting with nothing behind it.
pub struct LineModel {
    pending: Cell<u32>,
    wedged: bool,
}

impl LineModel {
    pub const fn healthy() -> Self {
        Self { pending: Cell::new(0), wedged: false }
    }

    pub const fn wedged() -> Self {
        Self { pending: Cell::new(0), wedged: true }
    }

    /// The device publishes `n` completions.
    pub fn produce(&self, n: u32) {
        if !self.wedged {
            self.pending.set(self.pending.get() + n);
        }
    }

    /// Whether the line is still asserted: a level line with work behind it, or a wedged one.
    pub fn asserted(&self) -> bool {
        self.wedged || self.pending.get() > 0
    }

    /// The bottom half drains what is there and says whether the wakeup was useful.
    pub fn service(&self) -> Progress {
        match self.pending.replace(0) {
            0 => Progress::Empty,
            n => Progress::Useful(n),
        }
    }
}

/// A thermal sensor whose value and validity a test scripts.
pub struct SensorModel {
    source: SensorSource,
    millicelsius: Cell<i32>,
    valid: Cell<SensorValidity>,
}

impl SensorModel {
    /// A sensor that has not produced a conversion yet.
    pub const fn uninitialized(source: SensorSource) -> Self {
        Self { source, millicelsius: Cell::new(0), valid: Cell::new(SensorValidity::Uninitialized) }
    }

    pub fn set(&self, millicelsius: i32) {
        self.millicelsius.set(millicelsius);
        self.valid.set(SensorValidity::Valid);
    }

    /// The sensor stops converting, disappears or reports a fault; its last value stays in
    /// the register, as hardware leaves it.
    pub fn lose(&self, validity: SensorValidity) {
        self.valid.set(validity);
    }

    pub fn read(&self, now_ns: u64) -> ThermalReading {
        ThermalReading { millicelsius: self.millicelsius.get(), valid: self.valid.get(), source: self.source, sampled_at_ns: now_ns }
    }
}

/// A spike: `base` rising linearly to `peak` over `ramp` steps, holding for `hold`, then falling
/// back over another `ramp`.
pub const fn spike_profile(step: u32, base: i32, peak: i32, ramp: u32, hold: u32) -> i32 {
    let ramp = if ramp == 0 { 1 } else { ramp };
    let rise = peak - base;
    if step < ramp {
        base + rise * step as i32 / ramp as i32
    } else if step < ramp + hold {
        peak
    } else if step < 2 * ramp + hold {
        peak - rise * (step - ramp - hold) as i32 / ramp as i32
    } else {
        base
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::drv::deadline::{poll_until, Deadline, DriverError, Operation, OperationKind, RegisterId, Step};
    use crate::drv::dma::{CachePolicy, DmaDirection, DmaError, DmaLedger, DmaOutstanding, DmaState, PeerBar, PeerRingContract, RingError, RingFence, RingGeometry, RingMemory, RingParty, RingSide};
    use crate::drv::irq::{DropReason, IrqClaim, IrqRegistry, RouteId, StormPolicy, StormState};
    use crate::drv::lifecycle::{ActiveToken, DriverLifecycle, DriverState, ResetScope};
    use crate::drv::mailbox::{EndpointClass, EndpointId, EndpointSpec, MailboxScheduler, TurnReason};
    use crate::drv::power::{DomainSpec, DomainState, OperatingPoint, PerfVote, PerfVotes, PowerDomainGraph, SwitchOutcome, ThermalBand, ThermalGovernor, ThermalPolicy};
    use crate::drv::resources::*;
    use crate::timer::{HwTimerLimits, TimerProgram, TimerQueue};

    const US: u64 = 1_000;
    const MS: u64 = 1_000_000;
    const NIC: DeviceId = DeviceId(0x10);
    const GPU: DeviceId = DeviceId(0x20);
    const PMP: DeviceId = DeviceId(0x30);
    const LIMITS: HwTimerLimits = HwTimerLimits { min_ns: 2 * US, max_ns: 10_000 * MS };

    fn attach(life: &DriverLifecycle) -> ActiveToken {
        life.activate(life.probe_passed(life.begin_probe().unwrap()).unwrap()).unwrap()
    }

    #[test]
    fn models_behave_like_the_hardware_they_stand_for() {
        let regs = MockMmio::<8>::new();
        regs.set(0x4, 0b1011);
        regs.set_w1c(0x4, u32::MAX);
        regs.w32(0x4, 0b0001);
        assert_eq!(regs.peek(0x4), 0b1010, "write-one-to-clear clears only the written ones");
        regs.set(0x8, 0x1F0);
        regs.set_read_clear(0x8, 0xF0);
        assert_eq!((regs.r32(0x8), regs.r32(0x8)), (0x1F0, 0x100), "the read clears its bits after returning them");
        regs.settle_after(0xC, 3, 1);
        assert_eq!([regs.r32(0xC), regs.r32(0xC), regs.r32(0xC), regs.r32(0xC)], [0, 0, 0, 1]);
        assert_eq!(regs.reads(0xC), 4);
        regs.w16(0x12, 0xBEEF);
        assert_eq!((regs.peek(0x10), regs.r8(0x13)), (0xBEEF_0000, 0xBE));
        for i in 0..70 {
            regs.w32(0x18, i);
        }
        assert_eq!((regs.write_count(), regs.write_log().count()), (72, MMIO_LOG));
        assert_eq!(regs.write_log().last(), Some((0x18, 69)));

        let clock = MockClock::stepping(100, 10);
        assert_eq!((clock.now_ns(), clock.now_ns()), (100, 110));
        clock.wait(5);
        clock.freeze();
        assert_eq!((clock.now_ns(), clock.now_ns(), clock.waits()), (125, 125, 1), "a frozen counter reads the same forever");
        clock.thaw();
        clock.set(7);
        assert_eq!(clock.peek(), 7);

        let mut pool = MockDmaPool::<4>::new(0x8000_0000, 0x4000, 0x1000);
        let a = pool.alloc(1).unwrap();
        let b = pool.alloc(0x1800).unwrap();
        assert_eq!((a, b.len, pool.alloc(0x2000)), (DmaRange { bus: 0x8000_0000, len: 0x1000 }, 0x2000, None));
        pool.free(a);
        assert!(pool.is_freed(a) && !pool.is_freed(b) && pool.outstanding() == 1);

        let line = LineModel::healthy();
        line.produce(3);
        assert!(line.asserted());
        assert_eq!((line.service(), line.service()), (Progress::Useful(3), Progress::Empty));
        let stuck = LineModel::wedged();
        stuck.produce(5);
        assert!(stuck.asserted() && stuck.service() == Progress::Empty, "a wedged line interrupts with nothing behind it");
        assert_eq!([0, 2, 4, 5, 7, 9, 11].map(|s| spike_profile(s, 40_000, 100_000, 4, 2)), [40_000, 70_000, 100_000, 100_000, 85_000, 55_000, 40_000]);
    }

    #[test]
    fn every_device_declares_its_progress_and_idle_polling_is_explained() {
        let root_mmio = [MmioRegion { base: 0xF000_0000, len: 0x1000, width: AccessWidth::Bits32, sharing: Sharing::Exclusive }];
        let nic_mmio = [MmioRegion { base: 0xF010_0000, len: 0x2_0000, width: AccessWidth::Bits64, sharing: Sharing::Exclusive }];
        let msi = [IrqSpec { controller: 2, source: 64, trigger: Trigger::Message, sharing: Sharing::Exclusive }];
        let usb_irq = [IrqSpec { controller: 1, source: 105, trigger: Trigger::Level, sharing: Sharing::Exclusive }];
        let gpu_irq = [IrqSpec { controller: 1, source: 77, trigger: Trigger::Level, sharing: Sharing::Exclusive }];
        let nic_dma = DmaWindow { bus_base: 0, len: 1 << 40, address_bits: 40, coherency: DmaCoherency::Coherent, isolation: DmaIsolation::IsolatedRequester };
        let poll = |reason, interval_ns, idle| PollingContract { reason, interval_ns, max_service_ns: 2 * interval_ns, cost: CpuCost::Measured { ppm: 30 }, idle };
        let desc = |id, parent, mmio, irqs, progress| DeviceDesc { id: DeviceId(id), parent, mmio, irqs, dma: None, power: &[], progress };
        let mut board = [
            desc(1, None, &root_mmio[..], &[][..], ProgressContract::Synchronous),
            desc(0x10, Some(DeviceId(1)), &nic_mmio[..], &msi[..], ProgressContract::Interrupt { irq: 0, max_service_ns: 100 * US }),
            desc(3, None, &[][..], &[][..], ProgressContract::Polling(poll(PollReason::HardwareMandated, 10 * MS, IdlePolling::ContinuesWhenIdle))),
            desc(4, Some(DeviceId(1)), &[][..], &usb_irq[..], ProgressContract::Polling(poll(PollReason::UnqualifiedRoute, 8 * MS, IdlePolling::ContinuesWhenIdle))),
            desc(0x20, Some(DeviceId(1)), &[][..], &gpu_irq[..], ProgressContract::Adaptive { irq: 0, max_service_ns: 50 * US, poll: poll(PollReason::LatencyReservation, 20 * US, IdlePolling::StopsWhenIdle) }),
        ];
        board[1].dma = Some(nic_dma);
        let order = validate_topology::<8>(&board, &[]).unwrap();
        assert_eq!(order.as_slice(), &[0, 1, 2, 3, 4], "the root complex probes before what sits behind it");
        let census = idle_census(&board);
        assert_eq!(census, IdleCensus { interrupt_driven: 2, synchronous: 1, idle_pollers: 2, idle_wakeups_per_s: 100 + 125, idle_cpu_ppm: 60 });

        // A poll nobody measured, or one that names no reason because a line exists, never attaches.
        board[2].progress = ProgressContract::Polling(PollingContract { cost: CpuCost::Unmeasured, ..poll(PollReason::HardwareMandated, 10 * MS, IdlePolling::ContinuesWhenIdle) });
        assert_eq!(validate_topology::<8>(&board, &[]), Err(TopologyError::Progress { device: DeviceId(3), fault: ProgressFault::UnmeasuredPolling }));
        board[2].progress = ProgressContract::Synchronous;
        board[3].progress = ProgressContract::Polling(poll(PollReason::NoInterruptLine, 8 * MS, IdlePolling::ContinuesWhenIdle));
        assert_eq!(validate_topology::<8>(&board, &[]), Err(TopologyError::Progress { device: DeviceId(4), fault: ProgressFault::PollingDespiteInterrupt }));
    }

    #[test]
    fn blocking_waits_carry_absolute_deadlines_and_program_one_shots() {
        let regs = MockMmio::<4>::new();
        let clock = MockClock::stepping(5 * MS, US);
        let mut timers = TimerQueue::<8>::new();
        assert_eq!(timers.program(clock.peek(), LIMITS), TimerProgram::Idle, "nothing armed: no tick at all");

        // The reset completes after ten reads, well inside its absolute deadline.
        regs.settle_after(0x4, 10, 1);
        let start = clock.peek();
        let mut reset = Operation { device: NIC, generation: Generation(1), kind: OperationKind::Reset, deadline: Deadline::new(start, 100 * US, 10_000) };
        let wake = timers.arm(start + 100 * US, 1).unwrap();
        assert_eq!(timers.program(start, LIMITS), TimerProgram::OneShot { at_ns: start + 100 * US, interval_ns: 100 * US });
        let status = |regs: &MockMmio<4>| match regs.r32(0x4) { 1 => Step::Ready(()), s => Step::Pending { status: u64::from(s) } };
        assert_eq!(poll_until(&mut reset, || clock.now_ns(), RegisterId(0x4), 1, || Ok(status(&regs)), || clock.wait(US)), Ok(()));
        assert!(timers.cancel(wake) && timers.program(clock.peek(), LIMITS) == TimerProgram::Idle);

        // A device that never answers ends exactly at the deadline with its register story.
        regs.set(0x4, 0x80);
        let start = clock.peek();
        let mut flush = Operation { device: NIC, generation: Generation(1), kind: OperationKind::Flush, deadline: Deadline::new(start, 50 * US, 10_000) };
        let result = poll_until(&mut flush, || clock.now_ns(), RegisterId(0x4), 1, || Ok(status(&regs)), || clock.wait(US));
        let Err(DriverError::Timeout { kind: OperationKind::Flush, actual: Some(0x80), frozen_clock: false, elapsed_ns, .. }) = result else { panic!("{result:?}") };
        assert!(elapsed_ns >= 50 * US);

        // A frozen counter cannot hold the wait open: the iteration budget ends it.
        clock.freeze();
        let mut stuck = Operation { device: NIC, generation: Generation(1), kind: OperationKind::Command, deadline: Deadline::new(clock.peek(), 50 * US, 64) };
        let result = poll_until(&mut stuck, || clock.now_ns(), RegisterId(0x4), 1, || Ok(status(&regs)), || clock.wait(US));
        assert!(matches!(result, Err(DriverError::Timeout { frozen_clock: true, .. })), "{result:?}");
    }

    #[test]
    fn late_irqs_after_unregister_and_removal_never_reach_a_new_owner() {
        const ROUTE: RouteId = RouteId(2);
        const RAW: u32 = 0x0C00 | 66; // a GICv2 IAR: source CPU bits above the interrupt id
        let policy = StormPolicy { window_ns: MS, max_arrivals: 64, max_empty: 16, mask_after: 3 };
        let irqs = IrqRegistry::<4>::new();
        let dma = DmaLedger::<4>::new();
        let life = DriverLifecycle::new(NIC, 2);
        let line = LineModel::healthy();
        let active = attach(&life);
        irqs.register(ROUTE, NIC, active.generation(), Trigger::Level, policy).unwrap();

        line.produce(4);
        let IrqClaim::Deliver { token, owner: NIC, generation: Generation(1) } = irqs.claim(ROUTE, RAW, 10 * US) else { panic!("delivered") };
        // The device is removed while its handler still runs: retirement waits for that handler.
        let stop = life.begin_quiesce(active).unwrap();
        assert!(irqs.retire_device(NIC, Generation(1)).is_err(), "a handler is still in flight");
        let IrqClaim::Dropped { token: late, reason: DropReason::Late } = irqs.claim(ROUTE, RAW, 20 * US) else { panic!("late") };
        assert_eq!(irqs.finish_dropped(late).raw(), RAW, "a dropped claim is still acknowledged at the controller");
        assert_eq!(irqs.complete(token, line.service(), 30 * US).eoi.raw(), RAW, "the raw acknowledgement goes back untouched");
        let irq_retired = irqs.retire_device(NIC, Generation(1)).unwrap();
        life.finish_quiesce(stop, dma.retire(NIC, Generation(1)).unwrap(), irq_retired).unwrap();

        // The next attachment reuses the route under a new generation; only its own events reach it.
        let active = attach(&life);
        irqs.register(ROUTE, NIC, active.generation(), Trigger::Level, policy).unwrap();
        line.produce(1);
        let IrqClaim::Deliver { token, generation: Generation(2), .. } = irqs.claim(ROUTE, RAW, 40 * US) else { panic!("delivered to generation 2") };
        let _ = irqs.complete(token, line.service(), 41 * US);
        let diag = irqs.diagnostics(ROUTE).unwrap();
        assert_eq!((diag.generation, diag.late, diag.outstanding, diag.state), (Generation(2), 0, 0, StormState::Normal));
        let IrqClaim::Dropped { token, reason: DropReason::Spurious } = irqs.claim(RouteId(9), 1023, 50 * US) else { panic!("spurious") };
        assert_eq!((irqs.finish_dropped(token).raw(), irqs.spurious()), (1023, 1));
    }

    #[test]
    fn uncertain_teardown_quarantines_dma_until_a_platform_reset() {
        let window = DmaWindow { bus_base: 0x8000_0000, len: 1 << 20, address_bits: 32, coherency: DmaCoherency::NonCoherent, isolation: DmaIsolation::IsolatedStream };
        let mut pool = MockDmaPool::<8>::new(0x8000_0000, 1 << 20, 0x1000);
        let mut ledger = DmaLedger::<8>::new();
        let mut cache = RecordingCache::<16>::new();
        let regs = MockMmio::<4>::new();
        let clock = MockClock::stepping(0, 5 * US);
        let irqs = IrqRegistry::<2>::new();
        let life = DriverLifecycle::new(NIC, 2);
        let active = attach(&life);

        let (rx, tx) = (pool.alloc(0x2000).unwrap(), pool.alloc(0x1000).unwrap());
        let rx_lease = ledger.grant(NIC, active.generation(), &window, rx, DmaDirection::DeviceToHost, CachePolicy::NonCoherentWriteBack, 64).unwrap();
        let tx_lease = ledger.grant(NIC, active.generation(), &window, tx, DmaDirection::HostToDevice, CachePolicy::NonCoherentWriteBack, 64).unwrap();
        for lease in [&rx_lease, &tx_lease] {
            let evidence = ledger.prepare_for_device(lease, &mut cache).unwrap();
            ledger.hand_to_device(lease, evidence).unwrap();
        }
        const FENCE: DmaRange = DmaRange { bus: 0, len: 0 };
        assert_eq!(cache.ops(), &[(CacheOp::CleanInvalidate, rx), (CacheOp::Barrier, FENCE), (CacheOp::Clean, tx), (CacheOp::Barrier, FENCE)]);

        // The queue-disable bit never reads back: the drain times out and ownership is uncertain.
        let stop = life.begin_quiesce(active).unwrap();
        regs.set(0x8, 1);
        let mut drain = Operation { device: NIC, generation: Generation(1), kind: OperationKind::Quiesce, deadline: Deadline::new(clock.peek(), 200 * US, 1_000) };
        let drained = poll_until(&mut drain, || clock.now_ns(), RegisterId(0x8), 0, || Ok(match regs.r32(0x8) { 0 => Step::Ready(()), s => Step::Pending { status: u64::from(s) } }), || ());
        assert!(matches!(drained, Err(DriverError::Timeout { kind: OperationKind::Quiesce, .. })));
        life.quiesce_timed_out(stop).unwrap();
        assert_eq!(ledger.quarantine(NIC, Generation(1)), 2);

        // Nothing goes back to the allocator, whatever the driver asks.
        let (tx_lease, refused) = ledger.release(tx_lease).unwrap_err();
        assert_eq!(refused, DmaError::WrongState { state: DmaState::Quarantined });
        assert_eq!(ledger.retire(NIC, Generation(1)), Err(DmaOutstanding { cpu_owned: 0, device_owned: 0, quarantined: 2 }));
        assert_eq!((pool.outstanding(), ledger.quarantined_bytes(NIC)), (2, 0x3000));
        let (state, _) = life.state();
        assert_eq!(state, DriverState::Failed);

        // Only a reset of the device's domain releases the memory, and the old handles go stale.
        let reset = life.begin_reset(Generation(1), ResetScope::Function).unwrap();
        let dma_retired = ledger.clear_after_reset(&reset, |range| pool.free(range)).unwrap();
        assert!(pool.is_freed(rx) && pool.is_freed(tx) && pool.outstanding() == 0);
        assert_eq!((ledger.state(&rx_lease), ledger.state(&tx_lease)), (None, None));
        let init = life.finish_reset(reset, dma_retired, irqs.retire_device(NIC, Generation(1)).unwrap()).unwrap();
        let active = life.activate(init).unwrap();
        assert!(life.is_current(&active) && active.generation() == Generation(2));
    }

    #[test]
    fn firmware_acks_survive_a_bulk_flood() {
        let mut mailbox = MailboxScheduler::<4>::new(8, 2);
        let spec = |id, class, reply_capacity, max_service_gap_ns| EndpointSpec {
            id: EndpointId(id), class, owner: PMP, generation: Generation(1), reply_capacity, reply_timeout_ns: 2 * MS, max_service_gap_ns,
        };
        let pmp = mailbox.register(spec(0x20, EndpointClass::MandatoryReply, 2, 20 * MS), 0).unwrap();
        let bulk = mailbox.register(spec(0x30, EndpointClass::Bulk, 0, 50 * MS), 0).unwrap();

        // The bulk endpoint floods RX and takes every TX slot it is allowed.
        mailbox.rx_ready(&bulk, 100_000, 0).unwrap();
        let mut bulk_tx = 0;
        while mailbox.reserve_tx(&bulk).is_ok() {
            bulk_tx += 1;
        }
        assert_eq!(bulk_tx, 6, "two slots stay reserved for mandatory replies");

        let mut now = 0;
        let mut answered = 0;
        for turn in 0..2_000u32 {
            now += 10 * US;
            if turn % 50 == 0 {
                mailbox.rx_ready(&pmp, 1, now).unwrap();
                let ticket = mailbox.request_reply(&pmp, now).unwrap();
                let next = mailbox.next_turn(now).unwrap();
                assert_eq!((next.endpoint, next.class, next.reason), (EndpointId(0x20), EndpointClass::MandatoryReply, TurnReason::Reply), "turn {turn}");
                let slot = mailbox.reserve_tx(&pmp).unwrap();
                mailbox.reply_sent(ticket, now).unwrap();
                mailbox.tx_done(slot);
                mailbox.serviced(&pmp, 1, now).unwrap();
                answered += 1;
            } else {
                let next = mailbox.next_turn(now).unwrap();
                assert_eq!((next.endpoint, next.reason), (EndpointId(0x30), TurnReason::Rx));
                mailbox.serviced(&bulk, 50, now).unwrap();
            }
            assert_eq!(mailbox.check(now), None, "no obligation is ever overdue");
        }
        assert_eq!(answered, 40);
        // With a reply outstanding the timer is programmed for its deadline, not for a tick.
        mailbox.rx_ready(&pmp, 1, now).unwrap();
        let _ticket = mailbox.request_reply(&pmp, now).unwrap();
        assert_eq!(mailbox.next_obligation(), Some(now + 2 * MS));
    }

    #[test]
    fn peer_rings_drop_stale_frames_across_a_gpu_reset() {
        let gpu_life = DriverLifecycle::new(GPU, 2);
        let gpu = attach(&gpu_life);
        let nic_window = DmaWindow { bus_base: 0, len: 1 << 48, address_bits: 48, coherency: DmaCoherency::Coherent, isolation: DmaIsolation::IsolatedRequester };
        let bar = PeerBar { device: GPU, generation: gpu.generation(), bar: 1, bus_base: 0x60_0000_0000, len: 256 << 20 };
        let ring = RingGeometry { base: 0x60_0000_0000, entry_bytes: 64, entries: 1024 };
        let contract = PeerRingContract {
            producer: RingParty::Device { device: NIC, generation: Generation(1), window: nic_window },
            consumer: RingParty::Device { device: GPU, generation: gpu.generation(), window: nic_window },
            memory: RingMemory::PeerBar(bar),
            ring,
        };
        let mut lease = contract.validate().unwrap();
        let span = lease.produce(1000, Generation(1)).unwrap();
        assert_eq!((span.first, span.count), (0, 1000));
        assert_eq!(lease.produce(25, Generation(1)), Err(RingError::Full { free: 24 }));
        let fence = lease.fence();
        assert_eq!(lease.observe(RingFence { consumed: 600, ..fence }), Ok(0));

        // The GPU resets: frames it had not consumed are dropped, its old fences are refused.
        let reset = gpu_life.begin_reset(gpu.generation(), ResetScope::Engine).unwrap();
        assert_eq!(lease.rebind(RingSide::Consumer, reset.generation()), 400);
        assert_eq!(lease.observe(fence), Err(RingError::StaleEpoch { current: 1, presented: 0 }));
        assert_eq!(lease.consume(1, gpu.generation()), Err(RingError::StaleConsumer { current: Generation(2), presented: Generation(1) }));
        assert_eq!(lease.free_entries(), 1024);
    }

    #[test]
    fn thermal_spike_throttles_votes_and_a_missing_sensor_never_reads_zero() {
        const SOC: PowerDomainId = PowerDomainId(1);
        const GFX: PowerDomainId = PowerDomainId(2);
        let mut domains = PowerDomainGraph::<4>::new(&[DomainSpec { id: SOC, parents: [None, None] }, DomainSpec { id: GFX, parents: [Some(SOC), None] }]).unwrap();
        let (gfx_lease, on) = domains.acquire(GFX, GPU, Generation(1)).unwrap();
        assert_eq!(on.as_slice(), &[SOC, GFX], "parents first");
        for &domain in on.as_slice() {
            assert_eq!(domains.confirm(domain, SwitchOutcome::On), Ok(DomainState::On));
        }

        let mut votes = PerfVotes::<4>::new();
        votes.vote(PerfVote { owner: GPU, generation: Generation(1), domain: GFX, minimum: Some(OperatingPoint(3)), preferred: OperatingPoint(9), until_ns: u64::MAX }).unwrap();
        let policy = ThermalPolicy {
            warm_mc: 70_000, throttle_mc: 85_000, emergency_mc: 100_000, hysteresis_mc: 5_000, max_age_ns: 50 * MS,
            warm_cap: None, throttle_cap: OperatingPoint(4), emergency_cap: OperatingPoint(0),
        };
        let mut governor = ThermalGovernor::new(policy).unwrap();
        let sensor = SensorModel::uninitialized(SensorSource::Gpu);

        // Before the first conversion the sensor's zero is not a temperature: no boost.
        let first = governor.update(sensor.read(0), 0);
        assert_eq!((sensor.read(0).temperature(), first.band), (None, ThermalBand::Throttle));
        let mut bands = [ThermalBand::Nominal; 12];
        let mut guarantees_withdrawn = false;
        for (step, band) in bands.iter_mut().enumerate() {
            let now = (step as u64 + 1) * MS;
            sensor.set(spike_profile(step as u32, 60_000, 104_000, 4, 2));
            let decision = governor.update(sensor.read(now), now);
            *band = decision.band;
            guarantees_withdrawn |= decision.withdraw_guarantees;
            let target = votes.effective(GFX, now, decision.cap).target;
            assert!(decision.cap.is_none_or(|cap| target <= cap), "the thermal cap overrides every vote");
        }
        use ThermalBand::*;
        // Down from the unmeasured Throttle one band at a time, straight up to Emergency on the
        // spike, and back down only past each band's hysteresis.
        assert_eq!(bands, [Warm, Warm, Warm, Throttle, Emergency, Emergency, Emergency, Throttle, Throttle, Warm, Nominal, Nominal]);
        assert!(guarantees_withdrawn);

        // The sensor drops out: the governor holds a safe band instead of reading 0 °C.
        sensor.lose(SensorValidity::Absent);
        assert_eq!(governor.update(sensor.read(20 * MS), 20 * MS).band, Throttle);
        assert_eq!(domains.release(gfx_lease).unwrap().as_slice(), &[GFX, SOC], "children off before parents");
    }
}
