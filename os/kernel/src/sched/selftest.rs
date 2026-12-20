//! Self-tests that need real cores: the scheduler's levels, the futex timeouts, page faults
//! that race, and what a blocked mutex waiter and the flight region leave for a crash report.
//! `policy` has the host tests of the decisions themselves.

use super::futex::{self, futex_wait, futex_wake, FutexWaitResult};
use super::mutex::{self, KMutex, X64MutexBackend};
use super::{os_cores, policy, set_thread_sched, spawn, JoinHandle, BACKGROUND_CORES, CORES};
use crate::arch::x86_64::flight;
use crate::arch::x86_64::percpu::{self, cpu};
use crate::arch::x86_64::time::monotonic_ns;
use crate::mm::{self, vmm};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{CORE_PREF_ANY, CORE_PREF_LITTLE_ONLY, SCHED_CLASS_BACKGROUND, SCHED_CLASS_IDLE, SCHED_CLASS_INTERACTIVE, SCHED_CLASS_NORMAL, SCHED_CLASS_UI};
use makepad_os_core::hal::PageFlags;
use makepad_os_core::lockdep::rank;
use makepad_os_core::slab::MAX_CPUS;
use makepad_os_core::sync::KMutexBackend;
use makepad_os_usb_class::telemetry::CoreTimes;

const MS: u64 = 1_000_000;
const SPINNERS: usize = 2 * MAX_CPUS + 2;

/// Ends the test with the reason when the condition does not hold.
macro_rules! check {
    ($ok:expr, $($why:tt)+) => {
        if !$ok {
            kprintln!("[sched] {}", format_args!($($why)+));
            return false;
        }
    };
}

fn sleep(ns: u64) {
    static WORD: AtomicU32 = AtomicU32::new(0);
    futex_wait(&WORD, 0, Some(ns));
}

fn wait_for(timeout_ns: u64, mut done: impl FnMut() -> bool) -> bool {
    let deadline = monotonic_ns() + timeout_ns;
    while !done() {
        if monotonic_ns() > deadline {
            return false;
        }
        sleep(MS);
    }
    true
}

/// Threads that never sleep, each of a class of its own, and what each got done.
struct Spinners(Vec<JoinHandle>);

static STOP: AtomicU32 = AtomicU32::new(0);
static TURNS: [AtomicU64; SPINNERS] = [const { AtomicU64::new(0) }; SPINNERS];

fn spinner(arg: usize) {
    set_thread_sched((arg >> 16) as u8, CORE_PREF_ANY as u8);
    while STOP.load(Ordering::Relaxed) == 0 {
        TURNS[arg & 0xFFFF].fetch_add(1, Ordering::Relaxed);
        core::hint::spin_loop();
    }
}

impl Spinners {
    fn start(classes: impl Iterator<Item = u32>) -> Self {
        STOP.store(0, Ordering::Relaxed);
        Self(classes.take(SPINNERS).enumerate().filter_map(|(i, class)| {
            TURNS[i].store(0, Ordering::Relaxed);
            spawn(spinner, (class as usize) << 16 | i, None)
        }).collect())
    }

    /// Whether every thread gets on from here within `timeout_ns`.
    fn all_run(&self, timeout_ns: u64) -> bool {
        let before: Vec<u64> = TURNS.iter().take(self.0.len()).map(|t| t.load(Ordering::Relaxed)).collect();
        wait_for(timeout_ns, || before.iter().zip(&TURNS).all(|(&before, t)| t.load(Ordering::Relaxed) != before))
    }
}

impl Drop for Spinners {
    fn drop(&mut self) {
        STOP.store(1, Ordering::Relaxed);
        for thread in self.0.drain(..) {
            thread.join();
        }
    }
}

/// Classes and preferences that do not exist are refused; this thread, which is pinned, stays
/// out of the background whatever it asks for.
fn sched_class_validation_ok() -> bool {
    let running = || CORES[percpu::core_id() as usize].running.load(Ordering::Relaxed);
    check!(set_thread_sched(SCHED_CLASS_IDLE as u8 + 1, 0) == -22 && set_thread_sched(0, CORE_PREF_LITTLE_ONLY as u8 + 1) == -22, "a class or preference that does not exist was taken");
    for (class, level) in [(SCHED_CLASS_IDLE, policy::NORMAL), (SCHED_CLASS_NORMAL, policy::NORMAL), (SCHED_CLASS_INTERACTIVE, policy::INTERACTIVE), (SCHED_CLASS_UI, policy::INTERACTIVE)] {
        check!(set_thread_sched(class as u8, CORE_PREF_ANY as u8) == 0 && running() == level, "class {} of a pinned thread runs at level {}", class, running());
    }
    true
}

/// Two interactive contenders can both yield on a lock whose holder was
/// preempted on this core. Neither contender has a reason to block.
fn sched_yield_reaches_holder_ok() -> bool {
    static DONE: AtomicU32 = AtomicU32::new(0);
    fn holder(_: usize) {
        set_thread_sched(SCHED_CLASS_NORMAL as u8, CORE_PREF_ANY as u8);
        DONE.store(1, Ordering::Release);
    }
    fn contender(_: usize) {
        while DONE.load(Ordering::Acquire) == 0 { super::yield_now(); }
    }

    DONE.store(0, Ordering::Relaxed);
    set_thread_sched(SCHED_CLASS_UI as u8, CORE_PREF_ANY as u8);
    let here = Some(percpu::core_id());
    let Some(peer) = spawn(contender, 0, here) else { return false };
    let holder = spawn(holder, 0, here);
    let deadline = monotonic_ns() + 5 * policy::AGING_NS;
    while holder.is_some() && DONE.load(Ordering::Acquire) == 0 && monotonic_ns() < deadline {
        super::yield_now();
    }
    let progressed = DONE.swap(1, Ordering::AcqRel) != 0;
    peer.join();
    if let Some(thread) = holder { thread.join(); }
    check!(progressed, "two yielding interactive threads starved a normal lock holder");
    true
}

/// Twice as many background threads as cores: never more of them on a CPU than there are slots,
/// none on the boot core, and each gets its turn.
fn sched_background_slots_ok() -> bool {
    let os = os_cores();
    let cap = policy::background_cap(os);
    let threads = Spinners::start((0..2 * os.count_ones()).map(|i| if i % 4 == 0 { SCHED_CLASS_IDLE } else { SCHED_CLASS_BACKGROUND }));
    check!(threads.0.len() as u32 == 2 * os.count_ones(), "{} threads started", threads.0.len());
    check!(threads.all_run(2_000 * MS), "a background thread never ran");
    let mut most = 0;
    for _ in 0..50 {
        let slots = BACKGROUND_CORES.load(Ordering::SeqCst);
        let on_boot_core = policy::is_background(CORES[0].running.load(Ordering::SeqCst));
        check!(slots.count_ones() <= cap, "{} cores run background threads, {} may", slots.count_ones(), cap);
        check!(os == 1 || (slots & 1 == 0 && !on_boot_core), "a background thread runs on the boot core");
        most = most.max(slots.count_ones());
        sleep(MS);
    }
    // A single core runs this thread whenever it looks.
    check!(os == 1 || most == cap, "{} of {} background slots were used", most, cap);
    check!(threads.all_run(2_000 * MS), "a background thread starves");
    drop(threads);
    check!(wait_for(100 * MS, || BACKGROUND_CORES.load(Ordering::SeqCst) == 0), "slots {:#x} were not given back", BACKGROUND_CORES.load(Ordering::SeqCst));
    true
}

const WAKES: usize = 101;
static PING: AtomicU32 = AtomicU32::new(0);
static PONG: AtomicU32 = AtomicU32::new(0);
static PING_NS: AtomicU64 = AtomicU64::new(0);
static LATENCY_NS: [AtomicU64; WAKES] = [const { AtomicU64::new(0) }; WAKES];

fn woken(_: usize) {
    set_thread_sched(SCHED_CLASS_INTERACTIVE as u8, CORE_PREF_ANY as u8);
    PONG.store(0, Ordering::Release);
    for (i, latency) in LATENCY_NS.iter().enumerate() {
        while PING.load(Ordering::Acquire) <= i as u32 {
            futex_wait(&PING, i as u32, None);
        }
        latency.store(monotonic_ns() - PING_NS.load(Ordering::Acquire), Ordering::Relaxed);
        PONG.store(i as u32 + 1, Ordering::Release);
        futex_wake(&PONG, 1);
    }
}

/// Every core busy with threads of `class`: how long an interactive thread waits for a CPU once
/// it is woken. The median is the scheduler's; the host of a virtual machine adds to the rest.
fn wake_latency(class: u32, name: &str) -> bool {
    PING.store(0, Ordering::Relaxed);
    PONG.store(u32::MAX, Ordering::Relaxed);
    let threads = Spinners::start((0..2 * os_cores().count_ones()).map(|_| class));
    check!(threads.all_run(2_000 * MS), "a {} thread never ran", name);
    let Some(thread) = spawn(woken, 0, None) else { return false };
    // It starts as a normal thread, which waits its turn.
    check!(wait_for(2_000 * MS, || PONG.load(Ordering::Acquire) == 0), "the thread to wake never ran");
    for i in 0..WAKES as u32 {
        sleep(MS / 4); // the woken thread sleeps by now, and its core went on with other work
        PING_NS.store(monotonic_ns(), Ordering::Release);
        PING.store(i + 1, Ordering::Release);
        futex_wake(&PING, 1);
        while PONG.load(Ordering::Acquire) <= i {
            futex_wait(&PONG, i, None);
        }
    }
    thread.join();
    let mut ns: Vec<u64> = LATENCY_NS.iter().map(|l| l.load(Ordering::Relaxed)).collect();
    ns.sort_unstable();
    kprintln!("[sched] interactive wake under {} load: median {} us, 90% {} us, worst {} us", name, ns[WAKES / 2] / 1000, ns[WAKES * 9 / 10] / 1000, ns[WAKES - 1] / 1000);
    check!(ns[WAKES / 2] < 200_000, "an interactive thread waits {} us for a CPU", ns[WAKES / 2] / 1000);
    true
}

fn sched_interactive_wake_ok() -> bool {
    wake_latency(SCHED_CLASS_BACKGROUND, "background") && wake_latency(SCHED_CLASS_NORMAL, "normal")
}

/// One interactive thread that never sleeps and more normal ones than cores: the normal ones
/// queued behind it go on elsewhere, and the background thread among them still gets its tick.
fn sched_nothing_starves_ok() -> bool {
    let n = os_cores().count_ones();
    if n < 3 {
        return true;
    }
    let threads = Spinners::start([SCHED_CLASS_UI, SCHED_CLASS_BACKGROUND].into_iter().chain((0..n + 1).map(|_| SCHED_CLASS_NORMAL)));
    check!(threads.0.len() as u32 == n + 3, "{} threads started", threads.0.len());
    for _ in 0..2 {
        check!(threads.all_run(2_000 * MS), "a thread starves");
    }
    true
}

/// A waiter can run on this core and sleep on the same word again
/// before the waking thread resumes. Only the original wait is eligible.
fn futex_wake_snapshot_ok() -> bool {
    static WORD: AtomicU32 = AtomicU32::new(0);
    fn wait_again(_: usize) {
        while WORD.load(Ordering::Acquire) == 0 {
            futex_wait(&WORD, 0, None);
        }
    }

    WORD.store(0, Ordering::Release);
    let Some(waiter) = spawn(wait_again, 0, Some(super::current_core())) else { return false };
    // A pinned waiter starts interactive. Let it preempt this waker.
    set_thread_sched(SCHED_CLASS_NORMAL as u8, CORE_PREF_ANY as u8);
    let mut count = 0;
    let found = wait_for(1_000 * MS, || {
        count = futex_wake(&WORD, 2);
        count != 0
    });
    set_thread_sched(SCHED_CLASS_INTERACTIVE as u8, CORE_PREF_ANY as u8);
    WORD.store(1, Ordering::Release);
    futex_wake(&WORD, 1);
    waiter.join();
    check!(found && count == 1, "one waiter was woken {} times by one wake", count);
    true
}

/// The first interactive waiter stays runnable until its peer runs. The
/// lower-priority waker must have enqueued both before yielding this CPU.
fn futex_broadcast_reaches_peers_ok() -> bool {
    static WORD: AtomicU32 = AtomicU32::new(0);
    static READY: AtomicU32 = AtomicU32::new(0);
    static WOKE: AtomicU32 = AtomicU32::new(0);
    fn wait(_: usize) {
        READY.fetch_add(1, Ordering::Release);
        if futex_wait(&WORD, 0, None) != FutexWaitResult::Woken { return; }
        if WOKE.fetch_add(1, Ordering::AcqRel) == 0 {
            let deadline = monotonic_ns() + 2 * policy::AGING_NS;
            while WOKE.load(Ordering::Acquire) == 1 {
                if monotonic_ns() >= deadline {
                    WOKE.store(3, Ordering::Release);
                    return;
                }
                core::hint::spin_loop();
            }
        }
    }

    WORD.store(0, Ordering::Relaxed);
    READY.store(0, Ordering::Relaxed);
    WOKE.store(0, Ordering::Relaxed);
    let here = Some(super::current_core());
    let Some(first) = spawn(wait, 0, here) else { return false };
    let second = spawn(wait, 0, here);
    set_thread_sched(SCHED_CLASS_NORMAL as u8, CORE_PREF_ANY as u8);
    let ready = second.is_some() && wait_for(1_000 * MS, || READY.load(Ordering::Acquire) == 2);
    WORD.store(1, Ordering::Release);
    let n = futex_wake(&WORD, u32::MAX);
    set_thread_sched(SCHED_CLASS_INTERACTIVE as u8, CORE_PREF_ANY as u8);
    first.join();
    if let Some(thread) = second { thread.join(); }
    check!(ready && n == 2, "expected two pinned waiters, woke {}", n);
    check!(WOKE.load(Ordering::Acquire) == 2, "a runnable waiter kept its peer off the runqueue");
    true
}

static LONG: AtomicU32 = AtomicU32::new(0);
static LONG_WOKEN: AtomicU32 = AtomicU32::new(0);

fn long_waiter(_: usize) {
    if futex_wait(&LONG, 0, Some(60_000 * MS)) == FutexWaitResult::Woken {
        LONG_WOKEN.store(1, Ordering::Release);
    }
}

/// The timer scans each due bucket once and skips those with only later deadlines.
fn futex_expiry_skips_buckets_ok() -> bool {
    let Some(thread) = spawn(long_waiter, 0, None) else { return false };
    sleep(MS);
    let before = (futex::EXPIRY_SCANS.load(Ordering::Relaxed), futex::EXPIRY_LOCKS.load(Ordering::Relaxed));
    for _ in 0..40 {
        static WORD: AtomicU32 = AtomicU32::new(0);
        check!(futex_wait(&WORD, 0, Some(MS / 5)) == FutexWaitResult::TimedOut, "a timed wait did not time out");
    }
    let scans = futex::EXPIRY_SCANS.load(Ordering::Relaxed) - before.0;
    let locks = futex::EXPIRY_LOCKS.load(Ordering::Relaxed) - before.1;
    kprintln!("[futex] {} scans for expired waiters took {} bucket locks", scans, locks);
    check!(scans >= 40 && locks >= 40 && locks <= 4 * scans, "{} scans took {} bucket locks", scans, locks);
    LONG.store(1, Ordering::Release);
    futex_wake(&LONG, 1);
    thread.join();
    check!(LONG_WOKEN.load(Ordering::Acquire) == 1, "the waiter with a late deadline was not woken");
    true
}

const RACE_PAGES: u64 = 64;
static RACE_AT: AtomicU64 = AtomicU64::new(0);
static RACE_READY: AtomicU32 = AtomicU32::new(0);
static RACE_GO: AtomicU32 = AtomicU32::new(0);

/// Writes a byte of its own to each page, all cores at once.
fn race_pages(me: usize) {
    RACE_READY.fetch_add(1, Ordering::AcqRel);
    while RACE_GO.load(Ordering::Acquire) == 0 {
        core::hint::spin_loop();
    }
    let at = RACE_AT.load(Ordering::Acquire);
    for page in 0..RACE_PAGES {
        unsafe { ((at + page * mm::PAGE_SIZE) as *mut u8).add(me).write_volatile(me as u8 + 1) };
    }
}

/// All cores touch the pages at `at` for the first time together. Each page gets one frame: a
/// second one would lose the bytes written to the first.
fn race(at: u64, frames: u64) -> bool {
    let n = percpu::cpu_count();
    let demand = vmm::demand_frames();
    RACE_AT.store(at, Ordering::Release);
    RACE_READY.store(0, Ordering::Release);
    RACE_GO.store(0, Ordering::Release);
    let threads: Vec<_> = (1..n).filter_map(|core| spawn(race_pages, core as usize, Some(core))).collect();
    let ready = wait_for(1_000 * MS, || RACE_READY.load(Ordering::Acquire) as usize == threads.len());
    RACE_GO.store(1, Ordering::Release);
    race_pages(0);
    let started = threads.len();
    for thread in threads {
        thread.join();
    }
    check!(ready && started as u32 == n - 1, "{} of {} cores joined the race", started + 1, n);
    check!(vmm::demand_frames() == demand + frames, "{} frames for {}", vmm::demand_frames() - demand, frames);
    for page in 0..RACE_PAGES {
        for me in 0..n as usize {
            let byte = unsafe { ((at + page * mm::PAGE_SIZE) as *const u8).add(me).read_volatile() };
            check!(byte == me as u8 + 1, "core {} lost its write to page {}", me, page);
        }
    }
    true
}

fn vmm_fault_race_ok() -> bool {
    let rw = PageFlags::READ.union(PageFlags::WRITE);
    let Ok(at) = vmm::vma_reserve_anon(0, RACE_PAGES * mm::PAGE_SIZE, rw, false, false) else { return false };
    let races = vmm::FAULT_RACES.load(Ordering::Relaxed);
    vmm::FAULT_HOLD_MAX_NS.store(0, Ordering::Relaxed);
    let mut free = 0;
    for round in 0..8 {
        check!(race(at, RACE_PAGES), "round {}", round);
        check!(vmm::vma_decommit(at, RACE_PAGES * mm::PAGE_SIZE) == Ok(RACE_PAGES), "the raced pages did not come back");
        if round == 0 {
            free = mm::free_frames(); // what the first round left behind stays: page tables, slabs
        }
    }
    check!(mm::free_frames() == free, "{} frames free after the races, {} before", mm::free_frames(), free);
    let hold_4k = vmm::FAULT_HOLD_MAX_NS.swap(0, Ordering::Relaxed);
    check!(vmm::vma_unmap(at, RACE_PAGES * mm::PAGE_SIZE).is_ok(), "the raced range did not unmap");

    // The same on one 2 MiB code page, through its write alias.
    let Ok(unit) = vmm::wx_reserve_unit(0, mm::PAGE_SIZE, 0) else { return false };
    let code = unit + 2 * vmm::HUGE_SIZE;
    let prot = PageFlags::READ.union(PageFlags::EXEC).union(PageFlags::HUGE_2M);
    check!(vmm::wx_retire_unit(unit, mm::PAGE_SIZE, 0).is_ok() && vmm::vma_reserve(code, vmm::HUGE_SIZE, vmm::VmaKind::JitCode { rw_alias: true }, prot).is_ok(), "no 2 MiB code range");
    check!(race(code + makepad_os_core::abi::WX_ALIAS_DELTA, 512), "2 MiB page");
    check!(vmm::translate(code).is_some_and(|(_, _, huge)| huge) && vmm::vma_release(code).is_ok(), "the raced code page is not one 2 MiB page");
    kprintln!("[vmm] {} frames lost a page-fault race and went back; the lock was held {} us at most for 4 KiB pages, {} us for a 2 MiB one",
        vmm::FAULT_RACES.load(Ordering::Relaxed) - races, hold_4k / 1000, vmm::FAULT_HOLD_MAX_NS.load(Ordering::Relaxed) / 1000);
    true
}

static CONTENDED: KMutex<u32, { rank::KMUTEX_HW_BUS }> = KMutex::new(0);

fn contender(_: usize) {
    *CONTENDED.lock() += 1;
}

/// A thread blocked on a held mutex publishes the rank and the holder where a watchdog finds
/// them, and takes both back once it has the mutex.
fn kmutex_wait_names_its_holder_ok() -> bool {
    let me = X64MutexBackend::current_thread();
    let guard = CONTENDED.lock();
    check!(me != 0 && CONTENDED.owner() == Some(me), "the mutex names {:?} as its holder, not thread {}", CONTENDED.owner(), me);
    let before = *guard;
    let Some(waiter) = spawn(contender, 0, None) else {
        kprintln!("[sched] no memory for the waiter");
        return false;
    };
    let tid = waiter.tid();
    let published = wait_for(2_000 * MS, || mutex::wait_of(tid).is_some());
    let wait = mutex::wait_of(tid);
    let mut report = String::new();
    mutex::write_lock_report(&mut report);
    drop(guard);
    waiter.join();
    check!(published && wait.is_some_and(|w| w.rank == rank::KMUTEX_HW_BUS && w.owner == Some(me)), "the waiter published {:?}", wait);
    let line = alloc::format!("tid={} waits for rank {} held by tid={}", tid, rank::KMUTEX_HW_BUS, me);
    check!(report.contains(&line), "the lock report lacks `{}`:\n{}", line, report);
    check!(mutex::wait_of(tid).is_none() && *CONTENDED.lock() == before + 1 && CONTENDED.owner().is_none(), "the wait outlived the acquisition");
    true
}

/// This boot's flight region reads back whole: the header it wrote, and no fatal claimed.
fn flight_region_reads_back_ok() -> bool {
    match flight::read_back() {
        Some(Ok(report)) => {
            let header = report.header.header;
            check!(header.exec_generation == crate::boot_info().boot_epoch && header.sources == 0, "the region holds {:?}", header);
            check!(report.fatal == makepad_os_core::flight_format::FatalEvidence::None, "a fatal is claimed in a passing boot: {:?}", report.fatal);
            kprintln!("[sched] flight record {} of boot {:#x}, after a {:?} reset", header.generation, header.boot_id, header.reset_cause);
            true
        }
        Some(Err(e)) => {
            kprintln!("[sched] the flight region does not read back: {:?}", e);
            false
        }
        None => {
            kprintln!("[sched] no flight region: the crash-log block is too small or absent");
            crate::boot_info().pstore_phys == 0
        }
    }
}

/// How idle the boot core is while the thread that measures sleeps on it.
pub struct BootCoreIdle(CoreTimes);

impl BootCoreIdle {
    pub fn begin() -> Self {
        Self(cpu(0).account.read(monotonic_ns()))
    }

    /// Prints the share. False when the core was busy half the time or more: something polls.
    pub fn end(self, during: &str) -> bool {
        let now = cpu(0).account.read(monotonic_ns());
        let (idle, busy) = (now.idle_ns - self.0.idle_ns, now.busy_ns - self.0.busy_ns);
        let permille = idle * 1000 / (idle + busy).max(1);
        kprintln!("[sched] core 0 idle {}.{}% of {} ms while {}", permille / 10, permille % 10, (idle + busy) / MS, during);
        permille > 500
    }
}

const TESTS: &[(&str, fn() -> bool)] = &[
    ("sched_class_validation_ok", sched_class_validation_ok),
    ("sched_yield_reaches_holder_ok", sched_yield_reaches_holder_ok),
    ("sched_background_slots_ok", sched_background_slots_ok),
    ("sched_interactive_wake_ok", sched_interactive_wake_ok),
    ("sched_nothing_starves_ok", sched_nothing_starves_ok),
    ("futex_wake_snapshot_ok", futex_wake_snapshot_ok),
    ("futex_broadcast_reaches_peers_ok", futex_broadcast_reaches_peers_ok),
    ("futex_expiry_skips_buckets_ok", futex_expiry_skips_buckets_ok),
    ("vmm_fault_race_ok", vmm_fault_race_ok),
    ("kmutex_wait_names_its_holder_ok", kmutex_wait_names_its_holder_ok),
    ("flight_region_reads_back_ok", flight_region_reads_back_ok),
];

/// Runs every test in order, on the boot thread; false at the first failure.
pub fn run() -> bool {
    TESTS.iter().all(|&(name, test)| {
        let passed = test();
        kprintln!("[{}] {}", if passed { "PASS" } else { "FAIL" }, name);
        passed
    })
}
