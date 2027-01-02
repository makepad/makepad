//! Lock-free accounting behind the PAL's telemetry entries, shared by both architectures and
//! tested on the host. Schedulers write with interrupts off; readers never stop them.

use core::sync::atomic::{fence, AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::PalThreadStat;

/// Cumulative, sampled independently. Only the local dispatcher writes.
/// Keep adjacent cores' hot counters on separate cache lines.
#[repr(align(128))]
pub struct DispatchActivity {
    ready: [AtomicU64; 4],
    idle_empty: AtomicU64,
    idle_ran: AtomicU64,
}

impl DispatchActivity {
    pub const fn new() -> Self {
        Self { ready: [const { AtomicU64::new(0) }; 4], idle_empty: AtomicU64::new(0), idle_ran: AtomicU64::new(0) }
    }

    /// Enqueue to dispatch, including new, preempted and yielding threads.
    pub fn dispatched(&self, ready_ns: u64) {
        let bin = match ready_ns {
            0..200_000 => 0,
            200_000..1_000_000 => 1,
            1_000_000..4_000_000 => 2,
            _ => 3,
        };
        add(&self.ready[bin], 1);
    }

    /// First normal scheduling decision after an idle wait. A latched event
    /// can return immediately, and a wake can create work on a different CPU.
    pub fn idle_return(&self, ran: bool) {
        add(if ran { &self.idle_ran } else { &self.idle_empty }, 1);
    }

    pub fn idle_empty(&self) -> u64 { self.idle_empty.load(Ordering::Relaxed) }

    pub fn report(cores: &[Self], out: &mut dyn core::fmt::Write) -> core::fmt::Result {
        let (mut empty, mut ran, mut ready) = (0u64, 0u64, [0u64; 4]);
        for cpu in cores {
            empty = empty.wrapping_add(cpu.idle_empty.load(Ordering::Relaxed));
            ran = ran.wrapping_add(cpu.idle_ran.load(Ordering::Relaxed));
            for (sum, count) in ready.iter_mut().zip(&cpu.ready) {
                *sum = sum.wrapping_add(count.load(Ordering::Relaxed));
            }
        }
        let [fast, short, slow, late] = ready;
        writeln!(out, "idle_empty={empty} idle_ran={ran} ready_lt200us={fast} ready_200us_1ms={short} ready_1ms_4ms={slow} ready_ge4ms={late}")
    }
}

/// One core's busy and idle time. Only the core itself writes, so a sequence count is enough
/// to give a reader on another core one consistent set of values.
pub struct CoreAccount {
    seq: AtomicU32,
    busy_ns: AtomicU64,
    idle_ns: AtomicU64,
    ctx_switches: AtomicU64,
    /// 0 until the core's scheduler starts.
    last_switch_ns: AtomicU64,
    idle: AtomicBool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreTimes {
    pub busy_ns: u64,
    pub idle_ns: u64,
    pub ctx_switches: u64,
}

fn add(word: &AtomicU64, n: u64) {
    word.store(word.load(Ordering::Relaxed).wrapping_add(n), Ordering::Relaxed);
}

#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
impl CoreAccount {
    pub const fn new() -> Self {
        Self { seq: AtomicU32::new(0), busy_ns: AtomicU64::new(0), idle_ns: AtomicU64::new(0),
            ctx_switches: AtomicU64::new(0), last_switch_ns: AtomicU64::new(0), idle: AtomicBool::new(true) }
    }

    fn write(&self, f: impl FnOnce()) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        f();
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// The core's scheduler runs from `now`, idle. Later calls change nothing.
    pub fn begin(&self, now: u64) {
        if self.last_switch_ns.load(Ordering::Relaxed) == 0 {
            self.write(|| self.last_switch_ns.store(now.max(1), Ordering::Relaxed));
        }
    }

    /// Books the time since the last switch and starts an interval that is idle or not.
    pub fn switch(&self, now: u64, next_idle: bool) {
        self.write(|| {
            let last = self.last_switch_ns.load(Ordering::Relaxed);
            if last != 0 {
                let into = if self.idle.load(Ordering::Relaxed) { &self.idle_ns } else { &self.busy_ns };
                add(into, now.saturating_sub(last));
            }
            add(&self.ctx_switches, 1);
            self.last_switch_ns.store(now.max(1), Ordering::Relaxed);
            self.idle.store(next_idle, Ordering::Relaxed);
        });
    }

    /// The totals as of `now`, including the interval still open.
    #[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "seqlock reader retry: not called by the writing core inside an interrupt"))]
    pub fn read(&self, now: u64) -> CoreTimes {
        loop {
            let seq = self.seq.load(Ordering::Acquire);
            if seq & 1 == 0 {
                let mut times = CoreTimes {
                    busy_ns: self.busy_ns.load(Ordering::Relaxed),
                    idle_ns: self.idle_ns.load(Ordering::Relaxed),
                    ctx_switches: self.ctx_switches.load(Ordering::Relaxed),
                };
                let last = self.last_switch_ns.load(Ordering::Relaxed);
                let idle = self.idle.load(Ordering::Relaxed);
                fence(Ordering::Acquire);
                if self.seq.load(Ordering::Relaxed) == seq {
                    if last != 0 {
                        *if idle { &mut times.idle_ns } else { &mut times.busy_ns } += now.saturating_sub(last);
                    }
                    return times;
                }
            }
            core::hint::spin_loop();
        }
    }
}

/// One thread's time on a CPU. Written by the core that switches it, read by anyone.
pub struct ThreadClock {
    cpu_ns: AtomicU64,
    /// 0 while the thread is off its CPU.
    run_start_ns: AtomicU64,
}

#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
impl ThreadClock {
    pub const fn new() -> Self {
        Self { cpu_ns: AtomicU64::new(0), run_start_ns: AtomicU64::new(0) }
    }

    pub fn start(&self, now: u64) {
        self.run_start_ns.store(now.max(1), Ordering::Relaxed);
    }

    /// A reader between the two stores sees too little for a moment, never time counted twice.
    pub fn stop(&self, now: u64) {
        let start = self.run_start_ns.load(Ordering::Relaxed);
        if start != 0 {
            self.run_start_ns.store(0, Ordering::Relaxed);
            add(&self.cpu_ns, now.saturating_sub(start));
        }
    }

    pub fn at(&self, now: u64) -> u64 {
        let total = self.cpu_ns.load(Ordering::Relaxed);
        let start = self.run_start_ns.load(Ordering::Relaxed);
        total.saturating_add(if start == 0 { 0 } else { now.saturating_sub(start) })
    }
}

/// Cumulative transfer counters: reads or receives, and writes or sends.
pub struct IoCounters {
    pub read_bytes: AtomicU64,
    pub write_bytes: AtomicU64,
    pub read_ops: AtomicU64,
    pub write_ops: AtomicU64,
}

#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
impl IoCounters {
    pub const fn new() -> Self {
        Self { read_bytes: AtomicU64::new(0), write_bytes: AtomicU64::new(0), read_ops: AtomicU64::new(0), write_ops: AtomicU64::new(0) }
    }

    pub fn note_read(&self, bytes: usize) {
        self.read_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.read_ops.fetch_add(1, Ordering::Relaxed);
    }

    pub fn note_write(&self, bytes: usize) {
        self.write_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.write_ops.fetch_add(1, Ordering::Relaxed);
    }
}

/// Blocks moved between the store and its device.
pub static STORE_IO: IoCounters = IoCounters::new();
/// The image's raw Ethernet frames.
pub static NET_IO: IoCounters = IoCounters::new();

pub const SENSOR_PERIOD_NS: u64 = 250_000_000;

/// A temperature read at most once per `SENSOR_PERIOD_NS`, so a slow sensor never stalls the
/// callers in between. `i32::MIN` means there is none.
pub struct CachedMilliC {
    value: AtomicI32,
    read_at_ns: AtomicU64,
}

impl CachedMilliC {
    pub const fn new() -> Self {
        Self { value: AtomicI32::new(i32::MIN), read_at_ns: AtomicU64::new(0) }
    }

    pub fn get(&self, now: u64, sensor: impl FnOnce() -> Option<i32>) -> i32 {
        let last = self.read_at_ns.load(Ordering::Relaxed);
        if (last == 0 || now.saturating_sub(last) >= SENSOR_PERIOD_NS)
            && self.read_at_ns.compare_exchange(last, now.max(1), Ordering::Relaxed, Ordering::Relaxed).is_ok()
        {
            self.value.store(sensor().unwrap_or(i32::MIN), Ordering::Relaxed);
        }
        self.value.load(Ordering::Relaxed)
    }
}

/// Threads copied per hold of a thread table's lock.
pub const THREAD_BATCH: usize = 16;

/// Lists a tid-ordered thread table in batches, so that neither an allocation nor a long hold
/// is needed for any number of threads. `fill(after, batch)` takes the table's lock and records
/// the threads with a tid above `after`, in order; `write(index, records)` runs unlocked and
/// returns whether the caller's buffer took them. At most `cap` records are written; returns
/// how many threads there are, or 0 when a write failed.
pub fn list_threads(
    cap: usize,
    mut fill: impl FnMut(u64, &mut [PalThreadStat]) -> usize,
    mut write: impl FnMut(usize, &[PalThreadStat]) -> bool,
) -> usize {
    let (mut total, mut after) = (0usize, 0u64);
    loop {
        let mut batch = [PalThreadStat::default(); THREAD_BATCH];
        let n = fill(after, &mut batch).min(THREAD_BATCH);
        if n == 0 {
            return total;
        }
        after = batch[n - 1].tid;
        if total < cap && !write(total, &batch[..n.min(cap - total)]) {
            return 0;
        }
        total += n;
        if n < THREAD_BATCH {
            return total;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_delay_and_idle_returns_accumulate_across_cores() {
        let cores = [DispatchActivity::new(), DispatchActivity::new()];
        for (i, ns) in [0, 199_999, 200_000, 999_999, 1_000_000, 3_999_999, 4_000_000, u64::MAX].into_iter().enumerate() {
            cores[i % 2].dispatched(ns);
        }
        cores[0].idle_return(false);
        cores[0].idle_return(false);
        cores[1].idle_return(true);
        assert_eq!([cores[0].idle_empty(), cores[1].idle_empty()], [2, 0]);
        for _ in 0..2 {
            let mut out = String::new();
            DispatchActivity::report(&cores, &mut out).unwrap();
            assert_eq!(out, "idle_empty=2 idle_ran=1 ready_lt200us=2 ready_200us_1ms=2 ready_1ms_4ms=2 ready_ge4ms=2\n");
        }
    }

    #[test]
    fn a_core_books_each_interval_once() {
        let core = CoreAccount::new();
        assert_eq!(core.read(500), CoreTimes::default(), "nothing before the scheduler starts");
        core.begin(1_000);
        core.begin(9_000);
        assert_eq!(core.read(1_400), CoreTimes { busy_ns: 0, idle_ns: 400, ctx_switches: 0 });
        core.switch(1_500, false);
        assert_eq!(core.read(1_800), CoreTimes { busy_ns: 300, idle_ns: 500, ctx_switches: 1 });
        core.switch(2_000, false);
        core.switch(2_250, true);
        assert_eq!(core.read(3_000), CoreTimes { busy_ns: 750, idle_ns: 1_250, ctx_switches: 3 });
        assert_eq!(core.read(2_000).idle_ns, 500, "a reader's earlier clock adds nothing");
    }

    #[test]
    fn a_thread_clock_counts_only_time_on_a_cpu() {
        let clock = ThreadClock::new();
        clock.stop(50);
        clock.start(100);
        assert_eq!(clock.at(160), 60);
        clock.stop(200);
        assert_eq!(clock.at(900), 100);
        clock.start(1_000);
        assert_eq!(clock.at(1_010), 110);
    }

    #[test]
    fn a_sensor_is_read_once_per_period() {
        let temp = CachedMilliC::new();
        assert_eq!(temp.get(10, || Some(41_000)), 41_000);
        assert_eq!(temp.get(10 + SENSOR_PERIOD_NS - 1, || panic!("still fresh")), 41_000);
        assert_eq!(temp.get(10 + SENSOR_PERIOD_NS, || None), i32::MIN);
    }

    #[test]
    fn thread_listing_is_bounded_by_the_buffer_and_counts_every_thread() {
        let tids: [u64; 2 * THREAD_BATCH + 3] = core::array::from_fn(|i| 3 * i as u64 + 1);
        let fill = |after: u64, batch: &mut [PalThreadStat]| {
            let rest = tids.iter().filter(|&&t| t > after).take(batch.len());
            rest.zip(batch).map(|(&tid, slot)| slot.tid = tid).count()
        };
        for cap in [0, 1, THREAD_BATCH, THREAD_BATCH + 1, tids.len(), tids.len() + 8] {
            let mut out = [0u64; 64];
            let mut written = 0;
            let total = list_threads(cap, fill, |at, records| {
                assert!(at + records.len() <= cap, "never past the caller's buffer");
                for (i, r) in records.iter().enumerate() {
                    out[at + i] = r.tid;
                }
                written += records.len();
                true
            });
            assert_eq!(total, tids.len());
            assert_eq!(written, cap.min(tids.len()));
            assert_eq!(out[..written], tids[..written], "cap {cap}");
        }
        assert_eq!(list_threads(8, fill, |_, _| false), 0, "a faulting buffer");
    }
}
