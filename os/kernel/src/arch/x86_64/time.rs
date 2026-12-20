//! Time: the TSC as the monotonic clock, calibrated together with the local APIC timer against
//! the first reference clock the machine has: the HPET, PIT channel 2, or the ACPI
//! power-management timer.
//!
//! Every wait on a reference is bounded, so a machine without one (or with one that stands
//! still) boots anyway: the next source is asked, and with none the rate is a guess the boot
//! line names. When a second source answers, the two are compared; more than 1 % apart is
//! logged and the earlier source in the order above is kept.

use super::{apic, cpuid, inb, inl, outb, rdtsc, RacyCell};
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use makepad_os_core::abi::BootInfo;
use makepad_os_core::acpi::{self, HPET_MAX_PERIOD_FS, PM_TIMER_HZ};
use makepad_os_core::hal::PageFlags;

const PIT_HZ: u64 = 1_193_182;
const WINDOW_MS: u64 = 10;
const WINDOW_NS: u64 = WINDOW_MS * 1_000_000;
const PIT_TICKS: u16 = (PIT_HZ * WINDOW_MS / 1000) as u16; // 11932
/// Reads of port 0x61 one PIT window may take before the PIT is called absent.
pub const PIT_WAIT_READS: u32 = 200_000;
/// A free-running counter that has not moved after this many reads is not running.
const COUNTER_ALIVE_READS: u32 = 1_000;
/// TSC ticks one window on a counter may take: under a second on any CPU this runs on.
const COUNTER_TSC_CAP: u64 = 1 << 32;

const HPET_GCAP: u64 = 0x00;
const HPET_CONF: u64 = 0x10;
const HPET_CONF_ENABLE: u32 = 1;
const HPET_COUNTER: u64 = 0xF0;

/// What the TSC was calibrated against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Source {
    None = 0,
    Hpet = 1,
    Pit = 2,
    PmTimer = 3,
}

impl Source {
    pub const fn name(self) -> &'static str {
        match self {
            Source::None => "guess",
            Source::Hpet => "hpet",
            Source::Pit => "pit",
            Source::PmTimer => "pm-timer",
        }
    }
}

/// A free-running reference counter.
#[derive(Clone, Copy)]
enum Counter {
    /// The HPET main counter at virtual address `va`, one tick every `period_fs` femtoseconds.
    Hpet { va: u64, period_fs: u32 },
    /// The ACPI PM timer at an I/O port, `bits` wide (24 or 32).
    PmTimer { port: u16, bits: u32 },
}

/// Ticks from `from` to `to` on a counter `bits` wide that may have wrapped once.
pub fn counter_delta(from: u32, to: u32, bits: u32) -> u32 {
    let mask = if bits >= 32 { u32::MAX } else { (1 << bits) - 1 };
    to.wrapping_sub(from) & mask
}

pub fn hpet_ticks_to_ns(ticks: u32, period_fs: u32) -> u64 {
    u64::from(ticks) * u64::from(period_fs) / 1_000_000
}

pub fn pm_ticks_to_ns(ticks: u32) -> u64 {
    u64::from(ticks) * 1_000_000_000 / PM_TIMER_HZ
}

/// The TSC rate in kHz when `tsc_ticks` passed in `ref_ns` of a reference clock.
pub fn khz_of(tsc_ticks: u64, ref_ns: u64) -> u64 {
    (u128::from(tsc_ticks) * 1_000_000 / u128::from(ref_ns.max(1))) as u64
}

/// Two rates at most 1 % of the larger apart.
pub fn within_1pct(a: u64, b: u64) -> bool {
    u128::from(a.abs_diff(b)) * 100 <= u128::from(a.max(b))
}

impl Counter {
    fn read(self) -> u32 {
        match self {
            Counter::Hpet { va, .. } => unsafe { ((va + HPET_COUNTER) as *const u32).read_volatile() },
            Counter::PmTimer { port, .. } => inl(port),
        }
    }

    fn delta(self, from: u32, to: u32) -> u32 {
        match self {
            Counter::Hpet { .. } => counter_delta(from, to, 32),
            Counter::PmTimer { bits, .. } => counter_delta(from, to, bits),
        }
    }

    fn ns(self, ticks: u32) -> u64 {
        match self {
            Counter::Hpet { period_fs, .. } => hpet_ticks_to_ns(ticks, period_fs),
            Counter::PmTimer { .. } => pm_ticks_to_ns(ticks),
        }
    }

    fn ticks_in_window(self) -> u32 {
        match self {
            Counter::Hpet { period_fs, .. } => (WINDOW_NS * 1_000_000 / u64::from(period_fs)) as u32,
            Counter::PmTimer { .. } => (WINDOW_NS * PM_TIMER_HZ / 1_000_000_000) as u32,
        }
    }

    /// A reading and the TSC at it: the tightest of three, so an interruption between the two
    /// reads does not skew the pair.
    fn sample(self) -> (u32, u64) {
        let mut best = (0, 0, u64::MAX);
        for _ in 0..3 {
            let before = rdtsc();
            let value = self.read();
            let width = rdtsc() - before;
            if width < best.2 {
                best = (value, before + width / 2, width);
            }
        }
        (best.0, best.1)
    }
}

/// What one window on a reference clock saw.
#[derive(Clone, Copy)]
struct Window {
    tsc: u64,
    ref_ns: u64,
    /// Local APIC timer ticks, and the TSC ticks they took.
    lapic: u64,
    lapic_tsc: u64,
}

impl Window {
    fn khz(&self) -> u64 {
        khz_of(self.tsc, self.ref_ns).max(1)
    }
}

static TSC_KHZ: AtomicU64 = AtomicU64::new(0);
static LAPIC_TICKS_PER_MS: AtomicU64 = AtomicU64::new(0);
static BOOT_TSC: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds per TSC tick as a 32.32 fixed-point number.
static NS_PER_TICK_FP: AtomicU64 = AtomicU64::new(0);
static SOURCE: AtomicU8 = AtomicU8::new(Source::None as u8);
/// The HPET and the PM timer, when the machine has them. Written once by `calibrate` on the
/// boot core before any other core or thread exists.
static COUNTERS: RacyCell<[Option<Counter>; 2]> = RacyCell::new([None; 2]);

/// Marks "time zero" for `monotonic_ns`. Called first thing at boot.
pub fn mark_boot() {
    BOOT_TSC.store(rdtsc(), Ordering::Relaxed);
}

fn counter_of(source: Source) -> Option<Counter> {
    let counters = unsafe { *COUNTERS.get() };
    match source {
        Source::Hpet => counters[0],
        Source::PmTimer => counters[1],
        _ => None,
    }
}

/// Maps the HPET, checks its tick length and starts its counter if the firmware left it
/// stopped. Nothing else of it is touched: no comparator, no interrupt routing.
fn hpet_counter(phys: u64) -> Option<Counter> {
    let va = crate::mm::vmm::map_mmio(phys, 4096, PageFlags::CACHE_UC).ok()?;
    let period_fs = unsafe { ((va + HPET_GCAP + 4) as *const u32).read_volatile() };
    if period_fs == 0 || period_fs > HPET_MAX_PERIOD_FS {
        return None;
    }
    let conf = (va + HPET_CONF) as *mut u32;
    unsafe {
        let value = conf.read_volatile();
        if value & HPET_CONF_ENABLE == 0 {
            conf.write_volatile(value | HPET_CONF_ENABLE);
        }
    }
    Some(Counter::Hpet { va, period_fs })
}

/// One window of about `WINDOW_MS` on a free-running counter, or `None` when it does not run.
fn measure_counter(counter: Counter, with_lapic: bool) -> Option<Window> {
    let target = counter.ticks_in_window();
    if with_lapic {
        apic::timer_start_calibration();
    }
    let lapic_at = |on: bool| (if on { apic::timer_elapsed_since_calibration_start() } else { 0 }, rdtsc());
    let (c0, t0) = counter.sample();
    let l0 = lapic_at(with_lapic);
    let mut reads = 0u32;
    loop {
        let moved = counter.delta(c0, counter.read());
        if moved >= target {
            break;
        }
        reads += 1;
        if (reads == COUNTER_ALIVE_READS && moved == 0) || rdtsc().wrapping_sub(t0) > COUNTER_TSC_CAP {
            if with_lapic {
                apic::timer_mask();
            }
            return None;
        }
    }
    let l1 = lapic_at(with_lapic);
    let (c1, t1) = counter.sample();
    if with_lapic {
        apic::timer_mask();
    }
    Some(Window { tsc: t1.wrapping_sub(t0), ref_ns: counter.ns(counter.delta(c0, c1)), lapic: l1.0.wrapping_sub(l0.0), lapic_tsc: l1.1.wrapping_sub(l0.1) })
}

/// One PIT channel-2 one-shot of `PIT_TICKS`, or `None` when its output never rose within
/// `PIT_WAIT_READS` reads of the port.
fn measure_pit(with_lapic: bool) -> Option<Window> {
    // Gate low and speaker off first: a kernel started by kexec inherits whatever the previous
    // epoch left in port 0x61, and the counter must be reloaded from a stopped state.
    outb(0x61, inb(0x61) & 0xFC);
    outb(0x43, 0xB0); // channel 2, lobyte/hibyte, mode 0 (interrupt on terminal count), binary
    outb(0x42, PIT_TICKS as u8);
    outb(0x42, (PIT_TICKS >> 8) as u8);
    if with_lapic {
        apic::timer_start_calibration();
    }
    let gate = inb(0x61) & 0xFC;
    outb(0x61, gate | 0x01); // gate high: counting starts
    let t0 = rdtsc();
    let mut reads = 0u32;
    while inb(0x61) & 0x20 == 0 {
        reads += 1;
        if reads > PIT_WAIT_READS {
            break;
        }
    }
    let tsc = rdtsc() - t0;
    let lapic = if with_lapic { apic::timer_elapsed_since_calibration_start() } else { 0 };
    if with_lapic {
        apic::timer_mask();
    }
    outb(0x61, gate);
    // An output that was high at the first look counted nothing: a floating port reads 0xFF.
    (reads != 0 && reads <= PIT_WAIT_READS).then_some(Window { tsc, ref_ns: u64::from(PIT_TICKS) * 1_000_000_000 / PIT_HZ, lapic, lapic_tsc: tsc })
}

fn measure(source: Source, with_lapic: bool) -> Option<Window> {
    match source {
        Source::Pit => measure_pit(with_lapic),
        Source::Hpet | Source::PmTimer => measure_counter(counter_of(source)?, with_lapic),
        Source::None => None,
    }
}

/// The run with the lower rate of two: an interruption (a hypervisor descheduling the vCPU)
/// can only make a run look faster. A source that did not answer is not asked twice.
fn best_of_two(source: Source, with_lapic: bool) -> Option<Window> {
    let first = measure(source, with_lapic)?;
    Some(match measure(source, with_lapic) {
        Some(second) if second.khz() < first.khz() => second,
        _ => first,
    })
}

/// Calibrates the TSC and the local APIC timer, and notes the firmware's reset register on
/// the way (it sits in the same table as the PM timer).
pub fn calibrate(bi: &BootInfo) {
    let mut counters = [None; 2];
    if bi.acpi_rsdp_phys != 0 {
        let reader = super::acpi_reader();
        if let Ok(hpet) = unsafe { acpi::parse_hpet_from_rsdp(bi.acpi_rsdp_phys, reader) } {
            counters[0] = hpet_counter(hpet.phys_addr);
        }
        if let Ok(fadt) = unsafe { acpi::parse_fadt_from_rsdp(bi.acpi_rsdp_phys, reader) } {
            if fadt.pm_timer_port != 0 {
                counters[1] = Some(Counter::PmTimer { port: fadt.pm_timer_port, bits: if fadt.pm_timer_32bit { 32 } else { 24 } });
            }
            if let Some((register, value)) = fadt.reset {
                super::set_acpi_reset(register, value);
            }
        }
    }
    unsafe { *COUNTERS.get() = counters };

    let mut primary: Option<(Source, Window)> = None;
    let mut check: Option<(Source, Window)> = None;
    for source in [Source::Hpet, Source::Pit, Source::PmTimer] {
        if primary.is_none() {
            primary = best_of_two(source, true).map(|w| (source, w));
        } else if let Some(w) = measure(source, false) {
            check = Some((source, w));
            break;
        }
    }
    let Some((source, window)) = primary else {
        // No reference clock: assume 2.4 GHz and a 1 GHz APIC bus so the kernel still runs,
        // with skewed clocks.
        TSC_KHZ.store(2_400_000, Ordering::Release);
        LAPIC_TICKS_PER_MS.store(62_500, Ordering::Release);
        NS_PER_TICK_FP.store((1_000_000u64 << 32) / 2_400_000, Ordering::Release);
        kprintln!("[time] warning: no reference clock answered (HPET, PIT, PM timer): the TSC rate is a guess");
        return;
    };
    let tsc_khz = window.khz();
    TSC_KHZ.store(tsc_khz, Ordering::Release);
    LAPIC_TICKS_PER_MS.store(((u128::from(window.lapic) * u128::from(tsc_khz) / u128::from(window.lapic_tsc.max(1))) as u64).max(1), Ordering::Release);
    NS_PER_TICK_FP.store((1_000_000u64 << 32) / tsc_khz, Ordering::Release);
    SOURCE.store(source as u8, Ordering::Release);

    if let Some((other, mut seen)) = check {
        if !within_1pct(tsc_khz, seen.khz()) {
            // One more look before calling it a disagreement: a single run can be interrupted.
            if let Some(again) = measure(other, false).filter(|w| within_1pct(tsc_khz, w.khz())) {
                seen = again;
            }
        }
        if within_1pct(tsc_khz, seen.khz()) {
            kprintln!("[time] {} agrees with {}: {} kHz", other.name(), source.name(), seen.khz());
        } else {
            kprintln!(
                "[time] warning: {} measures {} kHz and {} measures {} kHz, more than 1 % apart; {} is kept",
                source.name(),
                tsc_khz,
                other.name(),
                seen.khz(),
                source.name()
            );
        }
    }
}

pub fn tsc_khz() -> u64 {
    TSC_KHZ.load(Ordering::Acquire)
}

/// The reference clock the TSC rate came from: `hpet`, `pit`, `pm-timer`, or `guess`.
pub fn tsc_source() -> &'static str {
    source().name()
}

pub fn source() -> Source {
    match SOURCE.load(Ordering::Acquire) {
        1 => Source::Hpet,
        2 => Source::Pit,
        3 => Source::PmTimer,
        _ => Source::None,
    }
}

/// CPUID 0x8000_0007 EDX bit 8: the TSC runs at one rate in every power state. Without it the
/// monotonic clock can drift when a core changes frequency or sleeps deeply.
pub fn tsc_invariant() -> bool {
    cpuid(0x8000_0000, 0).0 >= 0x8000_0007 && cpuid(0x8000_0007, 0).3 & (1 << 8) != 0
}

/// Measures the TSC rate against `source` again, in kHz, leaving the local APIC timer alone.
/// `None` when the machine does not have that source or it did not answer.
#[cfg(feature = "selftest")]
pub fn remeasure_khz(source: Source) -> Option<u64> {
    use makepad_os_core::hal::Arch;
    let saved = super::X64::disable_irqs();
    let khz = measure(source, false).map(|w| w.khz());
    super::X64::restore_irqs(saved);
    khz
}

pub fn lapic_ticks_per_ms() -> u64 {
    LAPIC_TICKS_PER_MS.load(Ordering::Acquire)
}

pub fn ticks_to_ns(ticks: u64) -> u64 {
    ((u128::from(ticks) * u128::from(NS_PER_TICK_FP.load(Ordering::Acquire))) >> 32) as u64
}

pub fn ns_to_ticks(ns: u64) -> u64 {
    (u128::from(ns) * u128::from(tsc_khz()) / 1_000_000) as u64
}

/// Nanoseconds since `mark_boot`. Before calibration it returns 0.
pub fn monotonic_ns() -> u64 {
    ticks_to_ns(rdtsc().wrapping_sub(BOOT_TSC.load(Ordering::Relaxed)))
}

/// A stalled TSC exhausts the iteration budget instead of trapping the caller.
/// The normal end of a delay is the expiry of its single monotonic deadline.
pub fn delay_ns(ns: u64) -> bool {
    use makepad_os_core::safe_hw::{poll_bounded, PollError};
    // A PAUSE plus a clock read takes much longer than one nanosecond.
    let budget = ns.clamp(1_000, u64::from(u32::MAX)) as u32;
    matches!(poll_bounded::<()>(
        monotonic_ns, ns, budget, || Ok(None),
        || {
            crate::mm::vmm::service_shootdown();
            core::hint::spin_loop();
        },
    ), Err(PollError::Timeout))
}

/// Busy-waits. Needs a calibrated TSC.
pub fn delay_us(us: u64) {
    assert!(delay_ns(us.saturating_mul(1000)), "TSC stopped during hardware delay");
}

/// Polled TPM and NVMe clocks. If the TSC stops, expire the pending command
/// (the longest supported ready timeout is 255 half-seconds). Each new
/// transaction uses a fresh clock, and shutdown never relies on a futex.
#[derive(Default)]
pub struct SpinClock(core::cell::Cell<u64>);

impl makepad_os_core::drv::Clock for SpinClock {
    fn now_ns(&self) -> u64 {
        monotonic_ns().saturating_add(self.0.get())
    }

    fn wait(&self, ns: u64) {
        if !delay_ns(ns) {
            self.0.set(self.0.get().saturating_add(128_000_000_000));
        }
    }
}
