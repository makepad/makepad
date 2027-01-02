//! Each CPU dispatches from its permanent boot stack. A thread stays owned by the
//! outgoing CPU until switch_context has saved its last register. A concurrent wake
//! changes its state under the same lock but cannot enqueue a still-running stack.
use super::{context::{self, CpuContext}, core_index, irq, pal_arm64::StackMapping, psci, timer, vectors, Arm64, RacyCell, MAX_CPUS};
use super::mm_heap::try_box;
use super::run_queue::{cpu_indices, RtSlot, RunQueues};
use makepad_os_usb_class::telemetry::{CoreAccount, DispatchActivity};
use alloc::{boxed::Box, collections::VecDeque, vec::Vec};
use core::{arch::asm, cell::UnsafeCell, ptr, sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, Ordering}};
use makepad_os_core::{
    flight_ring::LatencyBins,
    arm64::{CoreSnap, RtCore, RtPhase, SwitchPoint, effective_prio, may_steal_to_core, pick_os_core_v2, pick_ready_thread, ready_preempts, reuse_idle_cpu, should_promote_to_big},
    abi::*, elf::ElfTlsInfo, hal::{Arch, CoreRole, IrqController},
    rt::{CoreClass, SmtPolicy, RT_CORE_AUTO, RT_STACK_DEFAULT},
    lockdep::{CpuLockObservation, LockWait},
    sync::{rank, RankedIrqGuard, RankedIrqSpinLock, LOCK_FLAG_NO_ALLOC, LOCK_FLAG_RT_SAFE},
    timer::{dispatch_pass, next_compare_ns, CoreLoad, HousekeepingWake, IdleWait, RtWatchdog, TimerOwner},
};

mod threads;
use threads::{Linked, ThreadTable, Timers, WaitLinks, WaitQueue};

type Entry = extern "C" fn(*mut u8);

pub struct Arm64MutexBackend;
impl makepad_os_core::sync::KMutexBackend for Arm64MutexBackend {
    type Arch = Arm64;

    fn wait(word: &AtomicU32, expected: u32) {
        if thread_current() == 0 { Arm64::pause(); } else { futex_wait(word.as_ptr(), expected, -1); }
    }
    fn wake_one(word: &AtomicU32) { futex_wake(word.as_ptr(), 1); }
    /// Thread ids start at 1; 0 is the dispatcher, which owns no thread.
    fn current_thread() -> u64 { thread_current() }
    fn note_wait_begin(rank: u8, owner: u64) {
        with_current(|t| if let Some(t) = t { t.lock_wait.begin(rank, owner, Arm64::read_timestamp_ticks()) });
    }
    fn note_wait_end(_rank: u8) {
        with_current(|t| if let Some(t) = t { t.lock_wait.end() });
    }
}

// SAFETY: exactly one scheduler is linked, paired with the USB registry's Rust declaration.
#[unsafe(no_mangle)]
pub static MAKEPAD_OS_MUTEX_CHECKS: makepad_os_core::sync::MutexChecks =
    makepad_os_core::sync::MutexChecks::new::<Arm64MutexBackend>();

pub type KMutex<T, const RANK: u8> = makepad_os_core::sync::KMutex<T, Arm64MutexBackend, RANK>;
#[cfg(not(feature = "board-apple"))]
pub type KMutexGuard<'a, T, const RANK: u8> = makepad_os_core::sync::KMutexGuard<'a, T, Arm64MutexBackend, RANK>;
const BUCKETS: usize = 64;
const NAME_BYTES: usize = 32;
const ESRCH: i32 = -3;
const EINTR: i32 = -4;
const EAGAIN: i32 = -11;
const EINVAL: i32 = -22;
const EFAULT: i32 = -14;
const ETIMEDOUT: i32 = -110;
const _: () = assert!(EFAULT == vectors::uaccess::EFAULT);
/// `futex_wait_user`'s bound on re-reading a word that faulted under `SCHED`.
const MAX_UACCESS_RETRIES: usize = 8;
static NEXT_TID: AtomicU64 = AtomicU64::new(1);
// Kernel threads do not consume the resident image's initial tid.
static NEXT_KERNEL: AtomicU64 = AtomicU64::new(PAL_TID_KERNEL_BIT);
static IDLE: [RacyCell<CpuContext>; MAX_CPUS] = [const { RacyCell::new(CpuContext::EMPTY) }; MAX_CPUS];
static CURRENT: [AtomicPtr<Thread>; MAX_CPUS] = [const { AtomicPtr::new(ptr::null_mut()) }; MAX_CPUS];
static NEED_RESCHED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static VOLUNTARY_YIELD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// The earliest timed wait and the core that serves it. Changes only under `SCHED`.
static DEADLINE: TimerOwner = TimerOwner::new();
/// The core has to read `DEADLINE` again: set before the interrupt that says so.
static TIMER_HINT: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static SLICE_TID: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static SLICE_START_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static READY: AtomicBool = AtomicBool::new(false);
static ALLOW_BIG_OS: AtomicBool = AtomicBool::new(false);
static RT_JOB: [RtSlot; MAX_CPUS] = [const { RtSlot::new() }; MAX_CPUS];
static RT_CORE: [RtCore; MAX_CPUS] = [const { RtCore::new() }; MAX_CPUS];
static RT_WATCHDOG: [RtWatchdog; MAX_CPUS] = [const { RtWatchdog::new() }; MAX_CPUS];
/// The longest core 0 goes without its timer interrupt. It backs up the Hard-RT watchdogs, and the
/// wake drains what a core that may not touch the console left in its ring.
#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
const BOOT_CORE_IDLE_NS: u64 = 1_000_000_000;
/// This board feeds its watchdog from core 0's timer, and its console says neither when it has
/// text left nor when the UART got a key: core 0 keeps the tick.
#[cfg(not(any(feature = "board-apple", feature = "board-rk3399")))]
const BOOT_CORE_IDLE_NS: u64 = makepad_os_core::timer::DEFAULT_TICK_NS;
static HOUSEKEEPING: HousekeepingWake = HousekeepingWake::new();
/// Telemetry: each core's busy and idle time, the thread on it (0: none) and whether that
/// thread is Hard-RT. Written by the core's dispatcher only.
static ACTIVITY: [DispatchActivity; MAX_CPUS] = [const { DispatchActivity::new() }; MAX_CPUS];
static WAKES: [WakeLatency; MAX_CPUS] = [const { WakeLatency { ipi: LatencyBins::new(), timer: LatencyBins::new() } }; MAX_CPUS];
static CORE_ACCOUNT: [CoreAccount; MAX_CPUS] = [const { CoreAccount::new() }; MAX_CPUS];
static CORE_TID: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static CORE_RT: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

struct Thread {
    ctx: UnsafeCell<CpuContext>,
    held_mutex_mask: AtomicU64,
    /// The contended mutex this thread is blocked on, for stall reports.
    lock_wait: LockWait,
    id: u64,
    entry: Entry,
    arg: usize,
    stack: Option<StackMapping>,
    /// The `SP_EL1` stack: kernel traps, PAL calls and context switches.
    _kernel_stack: Vec<u128>,
    /// Where a non-RT guest thread's fault hook runs (`redirect_to_fault_hook`): pre-committed,
    /// below `VA_LOW_END`, with an unmapped guard below it and out of reach of `vm_unmap`.
    guest_fault_stack: Option<StackMapping>,
    _tls: Vec<u8>,
    stop: Box<AtomicU8>,
    kick: AtomicBool,
    rt_faulted: AtomicBool,
    rt: bool,
    budget_ns: u64,
    prio: AtomicU8,
    core_pref: AtomicU8,
    cpu_ns: AtomicU64,
    run_start_ns: AtomicU64,
    #[cfg(not(feature = "board-apple"))]
    last_user_elr: AtomicU64,
    /// Nested `defer_preemption` guards.
    preempt_off: AtomicU32,
}

// Only the owning CPU touches ctx until it clears owner under SCHED.
unsafe impl Sync for Thread {}

fn zero_vec<T: Default + Clone>(len: usize) -> Option<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).ok()?;
    v.resize(len, T::default());
    Some(v)
}

fn tls_block(info: &ElfTlsInfo, stack: &StackMapping, stop: u64) -> Option<(Vec<u8>, u64, u64)> {
    let layout = makepad_os_core::arm64_tls::Layout::new(info)?;
    let mut bytes = zero_vec::<u8>(layout.bytes)?;
    let template = if info.filesz == 0 { &[][..] } else {
        // The ELF parser verified that the entire template lies in a file-backed PT_LOAD.
        unsafe { core::slice::from_raw_parts(info.vaddr as *const u8, info.filesz as usize) }
    };
    let id = NEXT_TID.fetch_add(1, Ordering::Relaxed);
    let canary = (timer::counter() ^ id.rotate_left(21)) & !0xff;
    let tp = layout.initialize(&mut bytes, template, id, stack.lo()..stack.hi(), canary, stop)?;
    Some((bytes, tp, id))
}

impl Thread {
    fn new(entry: Entry, arg: usize, user: Option<(&ElfTlsInfo, usize)>, rt: bool, budget_ns: u64) -> Option<Box<Self>> {
        let mut kernel_stack = zero_vec::<u128>(super::entry::STACK_SIZE / 16)?;
        let top = kernel_stack.as_mut_ptr() as u64 + (kernel_stack.len() * 16) as u64;
        let stop = try_box(AtomicU8::new(0)).ok()?;
        let (stack, guest_fault_stack, tls, tp, id) = match user {
            Some((info, size)) => {
                let stack = StackMapping::new(size, rt)?;
                let guest_fault_stack = if rt { None } else { Some(StackMapping::new(JIT_FAULT_STACK, true)?) };
                let (tls, tp, id) = tls_block(info, &stack, if rt { &*stop as *const _ as u64 } else { 0 })?;
                (Some(stack), guest_fault_stack, tls, tp, id)
            }
            None => (None, None, Vec::new(), 0, NEXT_KERNEL.fetch_add(1, Ordering::Relaxed)),
        };
        try_box(Self { ctx: UnsafeCell::new(context::init_context(top, trampoline, tp)),
            held_mutex_mask: AtomicU64::new(0),
            lock_wait: LockWait::new(),
            id, entry, arg, stack, _kernel_stack: kernel_stack, guest_fault_stack, _tls: tls, stop, kick: AtomicBool::new(false), rt_faulted: AtomicBool::new(false), rt, budget_ns,
            prio: AtomicU8::new(SCHED_CLASS_NORMAL as u8), core_pref: AtomicU8::new(CORE_PREF_ANY as u8),
            #[cfg(not(feature = "board-apple"))]
            last_user_elr: AtomicU64::new(0),
            preempt_off: AtomicU32::new(0),
            cpu_ns: AtomicU64::new(0), run_start_ns: AtomicU64::new(0) }).ok()
    }

    fn cpu_ns_at(&self, now: u64) -> u64 {
        let acc = self.cpu_ns.load(Ordering::Relaxed);
        let start = self.run_start_ns.load(Ordering::Relaxed);
        acc.saturating_add(if start == 0 { 0 } else { now.saturating_sub(start) })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State { Ready, Running, Futex(usize), Exiting, Done }

impl State {
    fn letter(self) -> &'static str {
        match self {
            Self::Ready => "R",
            Self::Running => "X",
            Self::Futex(_) => "F",
            Self::Exiting => "E",
            Self::Done => "D",
        }
    }
}

/// What made a thread ready, where the scoreboard times it until the thread runs.
#[derive(Clone, Copy, Default)]
enum Wake {
    /// Queued behind other work, or for the CPU that queued it.
    #[default]
    Queued,
    /// Another CPU was sent an IPI for it.
    Ipi,
    /// Its wait timed out: when it was due.
    Timer(u64),
}

/// Wake to run on one CPU, by what woke the thread. `ACTIVITY` counts every dispatch instead.
#[repr(align(128))]
struct WakeLatency {
    ipi: LatencyBins,
    timer: LatencyBins,
}

struct Record {
    thread: Box<Thread>,
    pinned: Option<usize>,
    owner: Option<usize>,
    last_core: Option<usize>,
    state: State,
    ready_since_ns: u64,
    wake: Wake,
    detached: bool,
    joining: bool,
    deadline: Option<u64>,
    result: i32,
    name: [u8; NAME_BYTES],
    name_len: usize,
    slab_quota: usize,
    /// How the thread ended: 1, or 2 for a Hard-RT thread that faulted. 0 while it lives. Its
    /// address is the futex key joiners wait on.
    ended: u32,
    links: WaitLinks,
}

impl Record {
    fn new(thread: Box<Thread>, pinned: Option<usize>, detached: bool) -> Option<Box<Self>> {
        try_box(Self { thread, pinned, owner: None, last_core: None, state: State::Ready,
            ready_since_ns: 0, wake: Wake::Queued,
            detached, joining: false, deadline: None, result: 0, name: [0; NAME_BYTES], name_len: 0, slab_quota: 0,
            ended: 0, links: WaitLinks::default() }).ok()
    }

    fn join_key(&self) -> usize { ptr::from_ref(&self.ended) as usize }
}

impl Linked for Record {
    fn links(&self) -> &WaitLinks { &self.links }
    fn links_mut(&mut self) -> &mut WaitLinks { &mut self.links }
}

struct Scheduler {
    threads: ThreadTable<Record>,
    /// Places in `threads` and in every queue that spawns hold and have not used yet.
    reserved: usize,
    run: RunQueues<MAX_CPUS>,
    yielded: [Option<u64>; MAX_CPUS],
    futex: [WaitQueue; BUCKETS],
    timers: Timers,
    /// Idle cores sent an interrupt to steal, until they have looked.
    nudged: u64,
}

/// Interrupts and Hard-RT exits take it, and the heap's locks rank behind it: nothing allocates
/// or frees while it is held.
const SCHED_FLAGS: u8 = LOCK_FLAG_NO_ALLOC | LOCK_FLAG_RT_SAFE;
type SchedGuard<'a> = RankedIrqGuard<'a, Scheduler, Arm64, { rank::RUNQ }, SCHED_FLAGS>;
static SCHED: RankedIrqSpinLock<Scheduler, Arm64, { rank::RUNQ }, SCHED_FLAGS> = RankedIrqSpinLock::new(Scheduler {
    threads: ThreadTable::new(), reserved: 0, run: RunQueues::new(), yielded: [None; MAX_CPUS],
    futex: [const { WaitQueue::new() }; BUCKETS], timers: Timers::new(), nudged: 0,
});

/// The cores whose queue holds every thread there is room for. Changes only under `SCHED`. Core
/// 0's is made with the first thread, which is before any core dispatches.
static QUEUED_CORES: AtomicU64 = AtomicU64::new(1);

/// Storage the scheduler lacks, for so many threads.
enum Shortage { Threads(usize), Queue(usize, usize) }

/// Storage made for it with `SCHED` free, or what that replaced.
enum Storage { Threads(ThreadTable<Record>), Queue(usize, VecDeque<u64>) }

impl Shortage {
    fn fill(self) -> Option<Storage> {
        let roomy = |threads: usize| threads.next_power_of_two().max(16);
        Some(match self {
            Self::Threads(n) => Storage::Threads(ThreadTable::with_room(roomy(n))?),
            Self::Queue(c, n) => {
                let mut queue = VecDeque::new();
                queue.try_reserve_exact(roomy(n)).ok()?;
                Storage::Queue(c, queue)
            }
        })
    }
}

/// Runs `then` under `SCHED` once `threads` more fit the table and the queues of `cores`.
/// `None` when out of memory.
fn with_room<T>(threads: usize, cores: impl Fn() -> u64, then: impl FnOnce(&mut Scheduler) -> T) -> Option<T> {
    let mut storage = None;
    loop {
        // Freed after `SCHED` is.
        let replaced;
        let shortage = {
            let mut s = SCHED.lock();
            replaced = storage.take().map(|new| s.adopt(new));
            match s.shortage(threads, cores()) {
                Some(shortage) => shortage,
                None => return Some(then(&mut s)),
            }
        };
        drop(replaced);
        storage = Some(shortage.fill()?);
    }
}

/// A place for one more thread. Holding it, publishing the thread cannot fail.
struct Place(());

impl Place {
    fn reserve() -> Option<Self> {
        with_room(1, || QUEUED_CORES.load(Ordering::Relaxed), |s| s.reserved += 1)?;
        Some(Self(()))
    }
}

impl Drop for Place {
    fn drop(&mut self) { SCHED.lock().reserved -= 1; }
}

/// A thread with everything it needs to run, before anyone can see it.
struct Spawn { record: Box<Record>, place: Place }

impl Spawn {
    fn new(thread: Box<Thread>, pinned: Option<usize>, detached: bool) -> Option<Self> {
        Some(Self { record: Record::new(thread, pinned, detached)?, place: Place::reserve()? })
    }
}

#[cfg(not(feature = "board-apple"))]
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "DSB and SEV"))]
fn event() { unsafe { asm!("dsb ishst", "sev", options(nostack)) }; }
/// Taking and releasing `SCHED` leaves an event on the RK3566's cores, so a `wfe` after it never
/// sleeps. Their `wfi` keeps the core's state, which Apple's does not.
const IDLE_WAIT: IdleWait = if cfg!(feature = "board-rk3566") { IdleWait::Interrupt } else { IdleWait::Event };
#[cfg(not(feature = "board-rk3566"))]
fn idle_wait() { unsafe { asm!("wfe", options(nostack)) }; }
#[cfg(feature = "board-rk3566")]
fn idle_wait() {
    // SAFETY: waits. A pending interrupt ends it also while masked. Every write is done before.
    unsafe { asm!("dsb sy", "wfi", options(nostack)) };
}
fn send_ipi(core: usize, vector: u8) {
    if let Some(gic) = irq::gic() {
        gic.send_ipi(core as u32, vector);
    } else {
        #[cfg(feature = "board-apple")]
        let _ = super::apple_aic::send_ipi_slot(core, vector);
    }
}
#[cfg(not(feature = "board-apple"))]
pub fn enable_big_cores_for_os(enable: bool) {
    ALLOW_BIG_OS.store(enable, Ordering::Release);
    if enable {
        for c in psci::online_cpus().filter(|&c| psci::role(c) == CoreRole::HardRt) { send_ipi(c, irq::SGI_RESCHED); }
    }
}

fn accepts_os_work(c: usize) -> bool {
    QUEUED_CORES.load(Ordering::Relaxed) & 1 << c != 0 && (matches!(psci::role(c), CoreRole::OsJit)
        || (ALLOW_BIG_OS.load(Ordering::Relaxed) && RT_CORE[c].phase() == RtPhase::OsJit))
}

fn os_core(c: usize) -> bool { psci::is_online(c) && accepts_os_work(c) }

fn os_cores() -> impl Iterator<Item = usize> {
    psci::online_cpus().filter(|&c| accepts_os_work(c))
}

fn is_big_core(c: usize) -> bool { psci::is_big(c) }

/// Where core `c` stands between OS threads and a Hard-RT job.
pub fn rt_phase(c: usize) -> RtPhase { RT_CORE.get(c).map_or(RtPhase::OsJit, RtCore::phase) }

fn begin_slice(c: usize, id: u64, now: u64) {
    let prev_tid = SLICE_TID[c].load(Ordering::Relaxed);
    let prev_start = SLICE_START_NS[c].load(Ordering::Relaxed);
    if prev_tid != id || now.saturating_sub(prev_start) >= timer::tick_ns() {
        SLICE_TID[c].store(id, Ordering::Relaxed);
        SLICE_START_NS[c].store(now, Ordering::Release);
    }
}

fn clear_slice(c: usize) {
    SLICE_TID[c].store(0, Ordering::Relaxed);
    SLICE_START_NS[c].store(0, Ordering::Release);
}

/// Programs this core's timer for everything the core itself has to look at. Interrupts are masked.
fn program_timer(c: usize, now: u64) {
    // SAFETY: only this core changes its CURRENT, and it owns the thread there.
    let load = match unsafe { CURRENT[c].load(Ordering::Acquire).as_ref() } {
        Some(t) if t.rt => CoreLoad::Rt { watchdog_ns: RT_WATCHDOG[c].deadline_ns(),
            retry: RT_WATCHDOG[c].expired() || psci::kexec_park_requested() },
        Some(_) => CoreLoad::Busy { slice_end_ns: SLICE_START_NS[c].load(Ordering::Relaxed).saturating_add(timer::tick_ns()) },
        None => CoreLoad::Idle { wake_ns: idle_wake_ns(now) },
    };
    let compare = next_compare_ns(now, timer::tick_ns(), DEADLINE.deadline_for(c), load);
    // One look at the clock for both: a wake that came due since `now` keeps its pending interrupt.
    let now = timer::monotonic_ns();
    let compare = if c == 0 { HOUSEKEEPING.fold(now, BOOT_CORE_IDLE_NS, compare) } else { Some(compare) };
    if let Some(at) = compare { timer::program(at, now); }
}

/// What an idle core wakes up for by itself, besides core 0's `HOUSEKEEPING`.
fn idle_wake_ns(_now: u64) -> u64 {
    #[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
    if super::uart8250::pending() { return _now.saturating_add(timer::tick_ns()); }
    u64::MAX
}

/// Makes `core` program its timer from `DEADLINE` again, whatever it runs.
fn hint_timer(core: usize) {
    TIMER_HINT[core].store(true, Ordering::Release);
    send_ipi(core, irq::SGI_KICK);
}

/// Core `c` goes offline. A core that failed with `SCHED` held also ends up here, so this only
/// tries: a due wait is then served by core 0's next look at it.
pub(super) fn leave_timer(c: usize) {
    if let Some(_s) = SCHED.try_lock() {
        if let Some(owner) = DEADLINE.hand_over(c) { hint_timer(owner); }
    }
}

/// Gives a core that goes online a queue with room for every thread. Out of memory, the core runs
/// no OS threads.
pub(super) fn prepare_core(c: usize) {
    let queued = with_room(0, || 1 << c, |_| QUEUED_CORES.fetch_or(1 << c, Ordering::Relaxed));
    if queued.is_none() { kprintln!("[sched] cpu{} has no memory for a run queue: it runs no OS threads", c); }
}

impl Scheduler {
    /// A thread of this core waits until `end`. The caller programs the timer before it unmasks.
    fn add_timer(&mut self, end: u64, id: u64) {
        self.timers.insert(&mut self.threads, end, id);
        let c = core_index();
        if let Some(owner) = DEADLINE.inserted(end, c, os_core(c)) { hint_timer(owner); }
    }

    /// What `more` threads lack beside the present and the promised ones, in the table or in the
    /// queues of `cores`. Timer and device interrupts queue threads and cannot make room then.
    fn shortage(&self, more: usize, cores: u64) -> Option<Shortage> {
        let threads = self.threads.len() + self.reserved + more;
        if self.threads.room() < threads { return Some(Shortage::Threads(threads)); }
        cpu_indices(cores).find(|&c| self.run[c].capacity() < threads).map(|c| Shortage::Queue(c, threads))
    }

    /// Moves into new storage. Returns what is left for the caller to free without `SCHED`.
    fn adopt(&mut self, new: Storage) -> Storage {
        match new {
            Storage::Threads(table) => Storage::Threads(self.threads.move_into(table)),
            Storage::Queue(c, queue) => Storage::Queue(c, self.run.move_into(c, queue)),
        }
    }

    fn running_prio(&self, c: usize) -> Option<u8> {
        // CURRENT and the lifetime of the boxed thread are protected by SCHED.
        unsafe { CURRENT[c].load(Ordering::Acquire).as_ref() }.map(|t| t.prio.load(Ordering::Acquire))
    }

    fn core_snap(&self, c: usize, cand_prio: u8) -> CoreSnap {
        let cur = self.running_prio(c);
        let mut top_prio = cur.unwrap_or(u8::MAX);
        let mut higher_or_eq_load = usize::from(cur.is_some_and(|p| p <= cand_prio));
        for id in &self.run[c] {
            let p = self.threads[*id].thread.prio.load(Ordering::Acquire);
            top_prio = top_prio.min(p);
            higher_or_eq_load += usize::from(p <= cand_prio);
        }
        CoreSnap { index: c, big: is_big_core(c), runnable: self.run[c].len() + usize::from(cur.is_some()),
            top_prio, higher_or_eq_load }
    }

    fn should_migrate(&self, c: usize, prio: u8, pref: u8, preempted_at: Option<u64>) -> bool {
        if is_big_core(c) {
            (pref == CORE_PREF_LITTLE_ONLY as u8 || (pref == CORE_PREF_ANY as u8 && prio >= SCHED_CLASS_BACKGROUND as u8))
                && os_cores().any(|l| !is_big_core(l))
        } else {
            let used_slice = preempted_at.is_some_and(|end|
                end.saturating_sub(SLICE_START_NS[c].load(Ordering::Relaxed)) >= timer::tick_ns());
            let big = os_cores().filter(|&b| is_big_core(b)).map(|b| self.core_snap(b, prio));
            should_promote_to_big(big, prio, pref, used_slice)
        }
    }

    fn enqueue(&mut self, id: u64, preferred: Option<usize>) {
        self.threads[id].ready_since_ns = timer::monotonic_ns();
        if self.place(id, preferred) {
            let wake = &mut self.threads[id].wake;
            if let Wake::Queued = wake { *wake = Wake::Ipi; }
        }
    }

    /// Queues a ready thread on a CPU. True: that CPU was sent an IPI for it.
    fn place(&mut self, id: u64, preferred: Option<usize>) -> bool {
        let rec = &self.threads[id];
        debug_assert!(rec.owner.is_none() && rec.state == State::Ready && !rec.thread.rt);
        let prio = rec.thread.prio.load(Ordering::Acquire);
        let pref = rec.thread.core_pref.load(Ordering::Acquire);
        let pinned = rec.pinned.is_some();
        let timed = matches!(rec.wake, Wake::Timer(_));
        #[cfg(feature = "board-apple")]
        let is_guest = rec.thread.stack.is_some();
        let c = rec.pinned.or(preferred).or_else(|| {
            rec.last_core.filter(|&c| os_core(c) && self.run[c].is_empty()
                && CURRENT[c].load(Ordering::Relaxed).is_null() && reuse_idle_cpu(c, is_big_core(c), prio, pref))
        }).unwrap_or_else(|| {
            let cores = os_cores().map(|c| self.core_snap(c, prio));
            pick_os_core_v2(cores, prio, pref).unwrap_or(0)
        });
        self.run.push(c, id);
        #[cfg(feature = "board-apple")]
        if is_guest || c != 0 {
            super::apple_cpu_dvfs::mark_core_runnable(c);
        }
        let running = self.running_prio(c);
        let preempt = running.is_some_and(|p| ready_preempts(p, prio, timed));
        if preempt { NEED_RESCHED[c].store(true, Ordering::Release); }
        let ipi = c != core_index() && (running.is_none() || preempt);
        if ipi { send_ipi(c, irq::SGI_RESCHED); }
        let waits = self.run[c].len() > 1 || (running.is_some() && !preempt);
        if waits && !pinned { self.nudge_thief(c, prio, pref); }
        ipi
    }

    /// A thread waits behind others on `donor`. Idle cores do not look around by themselves, so
    /// one that may take it is woken to.
    fn nudge_thief(&mut self, donor: usize, prio: u8, pref: u8) {
        let donor_big = is_big_core(donor);
        let load = if pref == CORE_PREF_PREFER_BIG as u8 { self.core_snap(donor, prio).higher_or_eq_load } else {
            self.run[donor].len() + usize::from(!CURRENT[donor].load(Ordering::Relaxed).is_null())
        };
        let thief = os_cores().filter(|&t| t != donor && self.nudged & 1 << t == 0 && self.run[t].is_empty()
            && CURRENT[t].load(Ordering::Relaxed).is_null()
            && may_steal_to_core(is_big_core(t), donor_big, load, prio, pref)).min_by_key(|&t| t == 0);
        if let Some(t) = thief {
            self.nudged |= 1 << t;
            // An idle core that queues this from an interrupt looks when that returns.
            if t != core_index() { send_ipi(t, irq::SGI_RESCHED); }
        }
    }

    /// The next thread for core `c`, whose dispatcher asks on its own stack.
    fn next(&mut self, c: usize, waited: bool) -> Option<u64> {
        if psci::role(c) != CoreRole::HardRt { return self.select(c, waited); }
        if RT_CORE[c].phase() == RtPhase::Draining {
            self.evacuate(c);
            RT_CORE[c].evacuated(self.run[c].is_empty());
        }
        RT_JOB[c].select(|| ALLOW_BIG_OS.load(Ordering::Acquire).then(|| self.select(c, waited)).flatten())
    }

    /// Moves the threads queued on `c` to cores that take some. None of them is pinned, and their
    /// wait age is kept.
    fn evacuate(&mut self, c: usize) {
        self.yielded[c] = None;
        while let Some(ready) = self.run.remove(c, 0) { self.place(ready, None); }
    }

    fn select(&mut self, c: usize, waited: bool) -> Option<u64> {
        self.nudged &= !(1 << c);
        self.expire();
        let next = self.take(c);
        if waited { ACTIVITY[c].idle_return(next.is_some()); }
        next
    }

    fn take(&mut self, c: usize) -> Option<u64> {
        if self.run.is_empty() { return None; }
        let now = timer::monotonic_ns();
        let ready = self.run[c].iter().map(|id| {
            let r = &self.threads[*id];
            let eff = effective_prio(r.thread.prio.load(Ordering::Acquire), now.saturating_sub(r.ready_since_ns));
            (*id, eff)
        });
        if let Some(pos) = pick_ready_thread(&mut self.yielded[c], ready) {
            return self.run.remove(c, pos);
        }
        let thief_big = is_big_core(c);
        let mut best = None;
        let mut best_prio = u8::MAX;
        for other in self.run.ready_cpus().filter(|&other| other != c && os_core(other)) {
            let donor_big = is_big_core(other);
            let mut loads = [None; SCHED_CLASS_IDLE as usize + 1];
            for (pos, id) in self.run[other].iter().enumerate() {
                let r = &self.threads[*id];
                let prio = r.thread.prio.load(Ordering::Acquire);
                let eff = effective_prio(prio, now.saturating_sub(r.ready_since_ns));
                if r.pinned.is_some() || eff >= best_prio { continue; }
                let pref = r.thread.core_pref.load(Ordering::Acquire);
                let load = if !thief_big && donor_big {
                    if pref == CORE_PREF_PREFER_BIG as u8 {
                        *loads[prio as usize].get_or_insert_with(|| self.core_snap(other, prio).higher_or_eq_load)
                    } else {
                        self.run[other].len() + usize::from(!CURRENT[other].load(Ordering::Relaxed).is_null())
                    }
                } else { 0 };
                if may_steal_to_core(thief_big, donor_big, load, prio, pref) {
                    best = Some((other, pos));
                    best_prio = eff;
                }
            }
        }
        let (other, pos) = best?;
        let id = self.run.remove(other, pos).unwrap();
        if self.yielded[other] == Some(id) { self.yielded[other] = None; }
        Some(id)
    }

    fn insert(&mut self, spawn: Spawn) -> u64 {
        let Spawn { record, place } = spawn;
        // The thread takes the place that `place` would give back.
        core::mem::forget(place);
        self.reserved -= 1;
        let id = record.thread.id;
        self.threads.insert(id, record);
        id
    }

    /// Thread `id`, which holds no wait, waits on `key` until `end`.
    fn add_waiter(&mut self, id: u64, key: usize, end: Option<u64>) {
        let rec = &mut self.threads[id];
        rec.state = State::Futex(key);
        rec.deadline = end;
        self.futex[bucket(key)].push(&mut self.threads, id);
        if let Some(end) = end { self.add_timer(end, id); }
    }

    fn wake(&mut self, id: u64, result: i32) {
        let Some(rec) = self.threads.get(id) else { return };
        let State::Futex(key) = rec.state else { return };
        self.complete_wait(id, key, result);
    }

    fn complete_wait(&mut self, id: u64, key: usize, result: i32) {
        self.futex[bucket(key)].remove(&mut self.threads, id);
        let rec = &mut self.threads[id];
        let timed = rec.deadline.take().is_some();
        rec.result = result;
        rec.state = State::Ready;
        let enqueue = rec.owner.is_none();
        if timed {
            self.timers.remove(&mut self.threads, id);
            DEADLINE.removed(self.timers.first(&self.threads).map_or(u64::MAX, |(end, _)| end));
        }
        if enqueue { self.enqueue(id, None); }
    }

    /// Ends up to `count` waits on `key` with `result`, longest first. Returns how many.
    fn wake_key(&mut self, key: usize, count: u32, result: i32) -> u32 {
        let mut woken = 0;
        let mut waiter = self.futex[bucket(key)].first();
        while let Some(id) = waiter.filter(|_| woken < count) {
            waiter = WaitQueue::next(&self.threads, id);
            // Other keys share the bucket.
            if self.threads[id].state == State::Futex(key) {
                self.complete_wait(id, key, result);
                woken += 1;
            }
        }
        woken
    }

    /// Completes every wait that is due. Also from interrupts: whoever holds `SCHED`, or a lock of
    /// the allocator behind it, has them masked.
    fn expire(&mut self) {
        // Each take clears the engine bit it returns; only a fresh interrupt sets it again.
        #[cfg(feature = "board-apple")]
        while let Some(key) = super::apple_aic::media::take_wake() {
            self.wake_key(key, 1, 0);
        }
        let now = timer::monotonic_ns();
        while let Some((end, id)) = self.timers.first(&self.threads) {
            if end > now { break; }
            if let Some(rec) = self.threads.get_mut(id) { rec.wake = Wake::Timer(end); }
            self.wake(id, ETIMEDOUT);
        }
    }
}

pub fn init_bsp() { READY.store(true, Ordering::Release); }

/// The first online OS/JIT core other than core 0, for kernel threads whose bring-up can stall
/// the bus or block for seconds (USB, HDMI): core 0 keeps the Ethernet maintenance responder.
#[cfg(not(feature = "board-apple"))]
pub fn off_boot_core() -> Option<usize> {
    psci::online_cpus().find(|&c| c != 0 && psci::role(c) == CoreRole::OsJit)
}

pub fn spawn_kernel_thread(entry: Entry, arg: *mut u8, pinned_core: Option<usize>) -> Option<u64> {
    let t = Thread::new(entry, arg as usize, None, false, 0)?;
    let spawn = Spawn::new(t, pinned_core, true)?;
    let mut s = SCHED.lock();
    if pinned_core.is_some_and(|c| !os_core(c)) { return None; }
    let id = s.insert(spawn);
    s.enqueue(id, None);
    Some(id)
}

pub fn spawn_jit_thread(entry: Entry, arg: *mut u8, size: usize, detached: bool, tls: &ElfTlsInfo) -> Option<u64> {
    spawn_jit_before_publish(entry, arg, size, detached, tls, || {})
}

pub(super) fn spawn_jit_before_publish(entry: Entry, arg: *mut u8, size: usize, detached: bool, tls: &ElfTlsInfo, publish: impl FnOnce()) -> Option<u64> {
    let size = if size == 0 { JIT_STACK_DEFAULT } else { size.clamp(JIT_STACK_MIN, JIT_STACK_MAX) };
    let t = Thread::new(entry, arg as usize, Some((tls, size)), false, 0)?;
    let spawn = Spawn::new(t, None, detached)?;
    publish();
    let mut s = SCHED.lock();
    let id = s.insert(spawn);
    s.enqueue(id, None);
    Some(id)
}

fn local() -> *mut Thread { CURRENT[core_index()].load(Ordering::Acquire) }
// Mask local IRQs across core_index(), CURRENT[core] load, and field read so an unpinned
// kernel worker cannot migrate onto another core between the lookup and dereference.
fn with_current<T>(f: impl FnOnce(Option<&Thread>) -> T) -> T {
    let flags = Arm64::disable_irqs();
    let out = f(unsafe { local().as_ref() });
    Arm64::restore_irqs(flags);
    out
}
pub(super) fn held_sleep_locks() -> u64 {
    // The dispatcher saves and restores this mask with the thread on migration.
    let saved = Arm64::disable_irqs();
    let mask = super::LOCK_STATE[core_index()].held_mutex_mask.load(Ordering::Relaxed);
    Arm64::restore_irqs(saved);
    mask
}
pub extern "C" fn thread_current() -> u64 {
    with_current(|t| t.map_or(0, |t| t.id))
}

/// Fatal reporting runs with interrupts masked. The dispatcher owns the
/// thread and its regular stack until it switches out and clears CURRENT.
pub(super) fn fault_task() -> (u64, Option<core::ops::Range<u64>>) {
    if core_index() >= MAX_CPUS { return (0, None); }
    with_current(|t| match t {
        Some(t) => (t.id, t.stack.as_ref().map(|s| s.lo()..s.hi())),
        None => (0, None),
    })
}

pub extern "C" fn thread_is_rt() -> u32 {
    with_current(|t| t.is_some_and(|t| t.rt) as u32)
}

/// `(lo, hi)` of the current thread's guest fault stack; `None` for kernel and RT threads.
pub(super) fn current_fault_stack() -> Option<(u64, u64)> {
    with_current(|t| t?.guest_fault_stack.as_ref().map(|s| (s.lo(), s.hi())))
}

pub extern "C" fn thread_set_sched(class: u32, core_pref: u32) -> i32 {
    if class > SCHED_CLASS_IDLE || core_pref > CORE_PREF_LITTLE_ONLY { return EINVAL; }
    let s = SCHED.lock();
    let Some(t) = (unsafe { local().as_ref() }) else { return EINVAL };
    if t.rt { return EINVAL; }
    t.prio.store(class as u8, Ordering::Release);
    t.core_pref.store(core_pref as u8, Ordering::Release);
    if s.threads[t.id].pinned.is_none() && s.should_migrate(core_index(), class as u8, core_pref as u8, None) {
        let flags = s.unlock_keep_irqs_off();
        psci::park_if_requested();
        switch_out();
        Arm64::restore_irqs(flags);
    }
    0
}

pub extern "C" fn thread_current_cpu() -> u32 {
    let flags = Arm64::disable_irqs();
    let c = core_index();
    let cpu = c as u32 | (u32::from(is_big_core(c)) << 16);
    Arm64::restore_irqs(flags);
    cpu
}

pub extern "C" fn thread_cpu_ns() -> u64 {
    with_current(|t| t.map_or(0, |t| t.cpu_ns_at(timer::monotonic_ns())))
}

// IRQs are masked from selection of these per-CPU addresses through the switch.
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "the context switch is assembly"))]
fn switch_out() {
    let c = core_index();
    let t = local();
    unsafe { context::arm64_switch_context((*t).ctx.get(), IDLE[c].get()) };
}

pub extern "C" fn yield_now() {
    if local().is_null() || thread_is_rt() != 0 { return; }
    psci::park_if_requested();
    let flags = Arm64::disable_irqs();
    VOLUNTARY_YIELD[core_index()].store(true, Ordering::Relaxed);
    switch_out();
    Arm64::restore_irqs(flags);
}

/// Leaves the core when that was asked for and the thread holds nothing others need. Interrupts
/// are masked, `irqs_on`: they were not in the caller. True: another thread may have run. A
/// refusal keeps the request, and the busy core's tick with it.
fn switch_if_due(irqs_on: bool) -> bool {
    let c = core_index();
    let requested = &NEED_RESCHED[c];
    if !requested.load(Ordering::Relaxed) && !psci::kexec_park_requested() { return false; }
    // SAFETY: this core's thread, which cannot leave it with interrupts masked.
    let t = unsafe { local().as_ref() };
    let point = SwitchPoint {
        thread: t.is_some(),
        rt: t.is_some_and(|t| t.rt),
        preempt_off: t.map_or(0, |t| t.preempt_off.load(Ordering::Relaxed)),
        held_mutexes: super::LOCK_STATE[c].held_mutex_mask.load(Ordering::Relaxed),
        irqs_on,
    };
    if !point.may_switch() { return false; }
    psci::park_if_requested();
    if !requested.swap(false, Ordering::Relaxed) { return false; }
    switch_out();
    true
}

/// A safe point between device polls. Guest calls into the upper half cannot
/// switch stacks directly in after_irq. Honour a pending timer or wake here.
pub fn yield_if_requested() {
    let flags = Arm64::disable_irqs();
    let _switched = switch_if_due(Arm64::spsr_irqs_enabled(flags as u64));
    Arm64::restore_irqs(flags);
    #[cfg(not(feature = "board-apple"))]
    if _switched { super::boot_prof::finish_deferred_dump(); }
}

/// The outermost PAL call of this thread is over: it is on its kernel stack, holds nothing and
/// has interrupts masked. `irqs_on`: the guest runs with them on. Looks at everything an
/// interrupt inside the call had to leave alone.
pub(super) fn leave_pal(irqs_on: bool) {
    // SAFETY: as in `switch_if_due`.
    let Some(t) = (unsafe { local().as_ref() }) else { return };
    if t.rt {
        if RT_WATCHDOG[core_index()].expired() { stop_faulted_rt(); }
        if irqs_on { psci::park_if_requested(); }
        return;
    }
    switch_if_due(irqs_on);
    // Only an interrupt has the frame a kick rewrites. This one is taken in the veneer's tail or
    // in the guest, either way with the guest's frame.
    if t.kick.load(Ordering::Acquire) { send_ipi(core_index(), irq::SGI_KICK); }
}

/// A fault was served and `frame` goes straight back to the guest, past the PAL's exit. The
/// fault may have run with interrupts on, and they had to leave their requests.
pub(super) fn leave_fault(frame: &mut vectors::TrapFrame) {
    if frame.elr >> 48 == 0 && Arm64::spsr_irqs_enabled(frame.spsr) && !local().is_null() { resume_thread(frame); }
}

#[cfg_attr(relax, makepad::irq_context)]
pub fn request_resched() { NEED_RESCHED[core_index()].store(true, Ordering::Relaxed); }

/// Keep IRQs running, but defer the switch back to the dispatcher (which takes SCHED)
/// until a bounded emergency reply is enqueued. The last guard dropped looks at what
/// was asked for meanwhile.
#[cfg(not(feature = "board-apple"))]
pub(super) fn defer_preemption() -> impl Drop {
    struct Restore(bool, core::marker::PhantomData<*const ()>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if self.0 && with_current(|t| t.is_some_and(|t| t.preempt_off.fetch_sub(1, Ordering::Relaxed) == 1)) {
                yield_if_requested();
            }
        }
    }
    let counted = with_current(|t| t.map(|t| t.preempt_off.fetch_add(1, Ordering::Relaxed)).is_some());
    Restore(counted, core::marker::PhantomData)
}

// The AIC calls after_irq only for handled FIQs. Defer the switch until its callback
// has returned and the vector has dropped the CPU-local IRQ depth guard.
#[cfg(feature = "board-apple")]
static FIQ_HANDLED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

#[cfg(feature = "board-apple")]
#[cfg_attr(relax, makepad::irq_context)]
pub fn after_irq(_frame: &mut vectors::TrapFrame) {
    FIQ_HANDLED[core_index()].store(true, Ordering::Relaxed);
}

#[cfg(feature = "board-apple")]
#[cfg_attr(relax, makepad::irq_context)]
pub(super) fn finish_fiq(frame: &mut vectors::TrapFrame) {
    // Both IRQ classes remain masked from vector entry to this handoff.
    let handled = &FIQ_HANDLED[core_index()];
    if handled.load(Ordering::Relaxed) {
        handled.store(false, Ordering::Relaxed);
        dispatch_after_irq(frame);
    }
}

#[cfg_attr(relax, makepad::irq_context)]
pub(super) fn dispatch_after_irq(frame: &mut vectors::TrapFrame) {
    if !READY.load(Ordering::Acquire) { return; }
    let c = core_index();
    // Before any early return. Clearing first keeps a hint that comes while this one is served.
    if TIMER_HINT[c].load(Ordering::Relaxed) && TIMER_HINT[c].swap(false, Ordering::Acquire) {
        program_timer(c, timer::monotonic_ns());
    }
    let Some(thread) = (unsafe { local().as_ref() }) else {
        // An idle CPU takes interrupts only outside every lock.
        psci::park_if_requested();
        return;
    };
    super::pal_arm64::finish_tail(frame);
    #[cfg(not(feature = "board-apple"))]
    if frame.elr >> 48 == 0 { thread.last_user_elr.store(frame.elr, Ordering::Relaxed); }
    // Expiry sticks here, wherever the thread is, and ends its access to actuators at once.
    let expired = thread.rt && RT_WATCHDOG[c].poll(timer::monotonic_ns());
    if frame.elr >> 48 != 0 && (thread.stack.is_some() || thread.preempt_off.load(Ordering::Relaxed) != 0) {
        // Declined: `leave_pal`, `leave_fault` or the last `defer_preemption` guard looks again.
        // Until then a busy core keeps its tick, and a Hard-RT core with a stop pending gets one.
        if thread.rt { program_timer(c, timer::monotonic_ns()); }
        return;
    }
    if expired { stop_faulted_rt(); }
    resume_thread(frame);
}

/// Serves what is pending for this core's thread before `frame`, which is preemptible, resumes.
/// Interrupts are masked.
fn resume_thread(frame: &mut vectors::TrapFrame) {
    psci::park_if_requested();
    let t = unsafe { &*local() };
    if t.rt { return; }
    if frame.elr >> 48 == 0 && t.kick.swap(false, Ordering::AcqRel) {
        super::pal_arm64::deliver_kick(frame);
    }
    if NEED_RESCHED[core_index()].swap(false, Ordering::Relaxed) { switch_out(); }
}

/// Called on the committed exception stack with IRQs masked. A fault in RT
/// code ends that job; the A53 maintenance service keeps running.
pub(super) fn stop_faulted_rt() -> ! {
    let t = unsafe { &*local() };
    t.rt_faulted.store(true, Ordering::Release);
    SCHED.lock().threads[t.id].state = State::Exiting;
    switch_out();
    unreachable!()
}

extern "C" fn trampoline() -> ! {
    let t = unsafe { &*local() };
    Arm64::enable_irqs();
    if let Some(stack) = &t.stack {
        unsafe { context::arm64_call_on_stack(t.entry, t.arg as *mut u8, stack.hi()) };
    } else {
        (t.entry)(t.arg as *mut u8);
    }
    Arm64::disable_irqs();
    SCHED.lock().threads[t.id].state = State::Exiting;
    switch_out();
    unreachable!()
}

// Keep selection and publication indivisible to placement on other CPUs.
fn run(c: usize, id: u64, mut s: SchedGuard<'_>) {
    let r = &mut s.threads[id];
    r.owner = Some(c);
    r.last_core = Some(c);
    r.state = State::Running;
    let t = ptr::from_ref(&*r.thread).cast_mut();
    let now = timer::monotonic_ns();
    let is_rt = r.thread.rt;
    let ready_since = r.ready_since_ns;
    let wake = core::mem::take(&mut r.wake);
    #[cfg(feature = "board-apple")]
    let is_work = r.thread.stack.is_some() || c != 0;
    r.thread.run_start_ns.store(now, Ordering::Relaxed);
    CURRENT[c].store(t, Ordering::Release);
    NEED_RESCHED[c].store(false, Ordering::Relaxed);
    drop(s);
    #[cfg(feature = "board-apple")]
    super::apple_boot::apple_trace::TRACE.dispatch(c, now);
    #[cfg(feature = "board-apple")]
    if is_work {
        super::apple_cpu_dvfs::note_core_busy(c, now);
    }
    if is_rt {
        let started = RT_CORE[c].start();
        debug_assert!(started, "a Hard-RT job on a core that still runs OS threads");
        // SAFETY: `t` is this core's until the switch back below.
        RT_WATCHDOG[c].kick(now, unsafe { (*t).budget_ns });
    } else {
        ACTIVITY[c].dispatched(now.saturating_sub(ready_since));
        match wake {
            Wake::Queued => {}
            Wake::Ipi => WAKES[c].ipi.record(now.saturating_sub(ready_since)),
            Wake::Timer(due) => WAKES[c].timer.record(now.saturating_sub(due)),
        }
        begin_slice(c, id, now);
    }
    // A Hard-RT core's own timer guards the thread before its first instruction.
    program_timer(c, now);
    if let Some(st) = Arm64::lock_state() {
        st.swap_mutex_mask(unsafe { (*t).held_mutex_mask.load(Ordering::Relaxed) });
    }
    CORE_TID[c].store(id, Ordering::Relaxed);
    CORE_RT[c].store(is_rt, Ordering::Relaxed);
    CORE_ACCOUNT[c].switch(now, false);
    // SAFETY: `t` is this core's until the switch back.
    unsafe {
        context::arm64_switch_context(IDLE[c].get(), (*t).ctx.get());
    }
    if let Some(st) = Arm64::lock_state() {
        unsafe { (*t).held_mutex_mask.store(st.swap_mutex_mask(0), Ordering::Relaxed) };
    }
    let voluntary = VOLUNTARY_YIELD[c].swap(false, Ordering::Relaxed);
    // Back on the permanent stack. Only now may another CPU resume or free t.
    let mut s = SCHED.lock();
    let r = &mut s.threads[id];
    let done = timer::monotonic_ns();
    CORE_ACCOUNT[c].switch(done, true);
    CORE_TID[c].store(0, Ordering::Relaxed);
    CORE_RT[c].store(false, Ordering::Relaxed);
    let start = r.thread.run_start_ns.swap(0, Ordering::Relaxed);
    if start != 0 { r.thread.cpu_ns.fetch_add(done.saturating_sub(start), Ordering::Relaxed); }
    let mut dead = None;
    r.owner = None;
    CURRENT[c].store(ptr::null_mut(), Ordering::Release);
    match r.state {
        State::Running | State::Ready => {
            let preempted = r.state == State::Running && !voluntary;
            r.state = State::Ready;
            let prio = r.thread.prio.load(Ordering::Acquire);
            let pref = r.thread.core_pref.load(Ordering::Acquire);
            let migrate = r.pinned.is_none()
                && (!os_core(c) || s.should_migrate(c, prio, pref, preempted.then_some(done)));
            if voluntary && !migrate { s.yielded[c] = Some(id); }
            s.enqueue(id, (!migrate).then_some(c));
        }
        State::Exiting => {
            if is_rt { finish_rt(c, id); }
            r.state = State::Done;
            r.ended = if r.thread.rt_faulted.load(Ordering::Acquire) { 2 } else { 1 };
            let (key, ended, detached) = (r.join_key(), r.ended, r.detached);
            s.wake_key(key, u32::MAX, ended as i32);
            if detached {
                dead = s.threads.remove(id);
            }
        }
        State::Futex(_) => {}
        State::Done => unreachable!(),
    }
    if !is_rt && done >= DEADLINE.deadline_ns() { s.expire(); }
    drop(s);
    drop(dead);
}

/// The job's thread is off core `c` and its stack, under `SCHED`. The core is back before the
/// job's owner can hear of the end.
fn finish_rt(c: usize, id: u64) {
    RT_JOB[c].finish(id);
    RT_CORE[c].quiesce();
    RT_CORE[c].rejoin(|| {
        RT_WATCHDOG[c].disarm();
        NEED_RESCHED[c].store(false, Ordering::Relaxed);
        clear_slice(c);
    });
}

pub fn idle_loop() -> ! { dispatch_loop(core_index()) }

/// A core Hard-RT jobs may take. It runs OS threads between them when `ALLOW_BIG_OS` says so.
pub fn rt_worker_loop(c: usize) -> ! { dispatch_loop(c) }

fn dispatch_loop(c: usize) -> ! {
    vectors::prepare_emergency_stack(c);
    CORE_ACCOUNT[c].begin(timer::monotonic_ns());
    let mut waited = false;
    loop {
        super::uart8250::try_drain(256);
        psci::park_if_requested();
        let ran = dispatch_pass(IDLE_WAIT, Arm64::disable_irqs, || {
            let mut s = SCHED.lock();
            if let Some(id) = s.next(c, waited) {
                run(c, id, s);
                return Some(());
            }
            // CURRENT is null under this hold, so whoever queues a thread here after it sends an IPI.
            drop(s);
            go_idle(c);
            None
        }, Arm64::restore_irqs, idle_wait);
        waited = ran.is_none();
    }
}

/// Core `c` found nothing to run and is about to wait.
fn go_idle(c: usize) {
    clear_slice(c);
    NEED_RESCHED[c].store(false, Ordering::Relaxed);
    let now = timer::monotonic_ns();
    #[cfg(feature = "board-apple")]
    super::apple_cpu_dvfs::note_core_idle(c, now);
    program_timer(c, now);
}

fn bucket(addr: usize) -> usize { ((addr >> 2) ^ (addr >> 12)) % BUCKETS }

/// Leaves the core after the thread registered its wait under `s`. This core programs its timer
/// before anything else can interrupt it: the wait may have made it the owner of `DEADLINE`.
fn block(s: SchedGuard<'_>) {
    let flags = s.unlock_keep_irqs_off();
    program_timer(core_index(), timer::monotonic_ns());
    switch_out();
    Arm64::restore_irqs(flags);
}

/// An interrupt left wakes in `apple_aic::media`. Each one interrupts the core it is for.
#[cfg(feature = "board-apple")]
#[cfg_attr(relax, makepad::irq_context)]
pub fn deliver_device_wakes() { SCHED.lock().expire(); }

/// Blocks `id`, this core's thread, on `key` until a wake, a kick or `end`: the wait's result.
fn wait_on(mut s: SchedGuard<'_>, id: u64, key: usize, end: Option<u64>) -> i32 {
    if s.threads[id].thread.kick.swap(false, Ordering::AcqRel) { return EINTR; }
    s.add_waiter(id, key, end);
    block(s);
    let s = SCHED.lock();
    let r = &s.threads[id];
    if r.result == EINTR { r.thread.kick.store(false, Ordering::Release); }
    r.result
}

pub extern "C" fn futex_wait(addr: *const u32, expected: u32, timeout_ns: i64) -> i32 {
    if addr.is_null() || !addr.is_aligned() || thread_is_rt() != 0 { return EINVAL; }
    let id = thread_current();
    let s = SCHED.lock();
    if id == 0 { return EINVAL; }
    if unsafe { (*addr.cast::<AtomicU32>()).load(Ordering::Acquire) } != expected { return EAGAIN; }
    if timeout_ns == 0 { return ETIMEDOUT; }
    let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    wait_on(s, id, addr as usize, end)
}

pub extern "C" fn futex_wake(addr: *const u32, count: u32) -> u32 {
    if addr.is_null() || !addr.is_aligned() { return 0; }
    SCHED.lock().wake_key(addr as usize, count, 0)
}

/// The guest's `futex_wait`: `futex_wait` on an untrusted lower-half word. The word is read
/// with demand paging before `SCHED` and re-read under it with a no-demand guarded load, so a
/// fault never pages in, panics or reaches `fatal_frame` while `SCHED` is held.
pub extern "C" fn futex_wait_user(addr: *const u32, expected: u32, timeout_ns: i64) -> i32 {
    if addr.is_null() || !addr.is_aligned() || thread_is_rt() != 0 { return EINVAL; }
    if !(addr as u64).checked_add(4).is_some_and(|end| end <= vectors::uaccess::VA_LOW_END) { return EFAULT; }
    let id = thread_current();
    if id == 0 { return EINVAL; }
    let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    for _ in 0..MAX_UACCESS_RETRIES {
        // Outside SCHED, IRQs on: a demand-paged word comes in here.
        let cur = match unsafe { vectors::uaccess::try_read_user_u32(addr as usize, true) } {
            Ok(v) => v,
            Err(e) => return e,
        };
        if cur != expected { return EAGAIN; }
        let s = SCHED.lock();
        match unsafe { vectors::uaccess::try_read_user_u32(addr as usize, false) } {
            Ok(v) if v != expected => return EAGAIN,
            Err(_) => {
                // Unmapped again since the first read: page it in outside the lock.
                drop(s);
                if let Some(deadline) = end {
                    if timer::monotonic_ns() >= deadline { return ETIMEDOUT; }
                }
                continue;
            }
            Ok(_) => {}
        }
        if timeout_ns == 0 || end.is_some_and(|d| timer::monotonic_ns() >= d) { return ETIMEDOUT; }
        return wait_on(s, id, addr as usize, end);
    }
    // Every re-read under SCHED faulted: bounded, the caller sees a spurious wake.
    EAGAIN
}

/// The guest's `futex_wake`: never wakes a key outside the lower half (a kernel futex).
pub extern "C" fn futex_wake_user(addr: *const u32, count: u32) -> u32 {
    if addr.is_null()
        || !addr.is_aligned()
        || (addr as u64).checked_add(4).is_none_or(|end| end > vectors::uaccess::VA_LOW_END)
    {
        return 0;
    }
    SCHED.lock().wake_key(addr as usize, count, 0)
}

pub extern "C" fn thread_kick(id: u64) -> i32 {
    let mut s = SCHED.lock();
    let Some(r) = s.threads.get(id) else { return ESRCH };
    if r.thread.rt || matches!(r.state, State::Exiting | State::Done) { return EINVAL; }
    r.thread.kick.store(true, Ordering::Release);
    if let Some(c) = r.owner { send_ipi(c, irq::SGI_KICK); }
    s.wake(id, EINTR);
    0
}

pub extern "C" fn thread_set_name(p: *const u8, len: usize) {
    if p.is_null() { return; }
    let n = len.min(NAME_BYTES);
    let mut name = [0; NAME_BYTES];
    unsafe { ptr::copy_nonoverlapping(p, name.as_mut_ptr(), n) };
    if let Some(r) = SCHED.lock().threads.get_mut(thread_current()) {
        r.name = name;
        r.name_len = n;
    }
}

pub extern "C" fn thread_get_name(id: u64, out: *mut u8, cap: usize) -> usize {
    let (name, len) = {
        let s = SCHED.lock();
        let Some(r) = s.threads.get(id) else { return 0 };
        (r.name, r.name_len)
    };
    if !out.is_null() { unsafe { ptr::copy_nonoverlapping(name.as_ptr(), out, cap.min(len)) }; }
    len
}

/// Waits until thread `id` ends: how it did (`Record::ended`), or why the wait stopped first. The
/// answer comes with the wake, so the record may be gone by then.
fn wait_ended(id: u64, end: Option<u64>) -> Result<u32, i32> {
    let me = thread_current();
    let s = SCHED.lock();
    let r = s.threads.get(id).ok_or(ESRCH)?;
    if r.ended != 0 { return Ok(r.ended); }
    if me == 0 { return Err(EINVAL); }
    if end.is_some_and(|end| timer::monotonic_ns() >= end) { return Err(ETIMEDOUT); }
    let key = r.join_key();
    match wait_on(s, me, key, end) {
        ended @ 1.. => Ok(ended as u32),
        err => Err(err),
    }
}

pub extern "C" fn thread_join(id: u64) -> i32 {
    if thread_is_rt() != 0 || id == thread_current() { return EINVAL; }
    {
        let mut s = SCHED.lock();
        let Some(r) = s.threads.get_mut(id) else { return ESRCH };
        if r.thread.rt || r.detached || r.joining { return EINVAL; }
        r.joining = true;
    }
    // `joining` keeps the record until this thread takes it.
    if let Err(err) = wait_ended(id, None) {
        SCHED.lock().threads[id].joining = false;
        return err;
    }
    let dead = SCHED.lock().threads.remove(id);
    drop(dead);
    0
}

pub extern "C" fn thread_detach(id: u64) -> i32 {
    let mut s = SCHED.lock();
    let Some(r) = s.threads.get_mut(id) else { return ESRCH };
    if r.thread.rt || r.detached || r.joining { return EINVAL; }
    r.detached = true;
    if r.state == State::Done {
        let dead = s.threads.remove(id);
        drop(s);
        drop(dead);
    }
    0
}

pub fn spawn_rt(cfg: &RtThreadConfig, entry: Entry, arg: *mut u8, tls: &ElfTlsInfo) -> Option<u64> {
    admit_rt(cfg, entry, arg, tls, CoreRole::HardRt)
}

/// Like `spawn_rt`, on an OS core, which is a Hard-RT core from then on. It becomes one only
/// once the job has it, so no other job can get it, and a refusal leaves it as it was.
#[cfg(feature = "board-rk3566")]
pub fn spawn_rt_taking(cfg: &RtThreadConfig, entry: Entry, arg: *mut u8, tls: &ElfTlsInfo) -> Option<u64> {
    admit_rt(cfg, entry, arg, tls, CoreRole::OsJit)
}

fn admit_rt(cfg: &RtThreadConfig, entry: Entry, arg: *mut u8, tls: &ElfTlsInfo, from: CoreRole) -> Option<u64> {
    let (policy, class) = cfg.validate().ok()?;
    // The A72s are separate physical cores with no SMT siblings.
    if thread_is_rt() != 0 || policy == SmtPolicy::PairCoRun || class == CoreClass::Little {
        return None;
    }
    let bytes = if cfg.stack_bytes == 0 { RT_STACK_DEFAULT } else { cfg.stack_bytes };
    let t = Thread::new(entry, arg as usize, Some((tls, bytes)), true, cfg.deadline_ns)?;
    let mut spawn = Spawn::new(t, None, false)?;
    spawn.record.slab_quota = cfg.rt_slab_bytes;
    let mut s = SCHED.lock();
    let quota: usize = s.threads.iter().map(|(_, r)| r.slab_quota).sum();
    if cfg.rt_slab_bytes > super::pal_arm64::rt_slab_capacity().saturating_sub(quota) { return None; }
    let c = psci::online_cpus().find(|&c| {
        psci::role(c) == from && (cfg.core_hint == RT_CORE_AUTO || cfg.core_hint as usize == c)
            && RT_CORE[c].drain(c, s.threads.iter().any(|(_, r)| r.pinned == Some(c))).is_ok()
    })?;
    // The core's dispatcher reads its role under the scheduler's lock.
    if from == CoreRole::OsJit { psci::CPUS[c].role.store(CoreRole::HardRt as u8, Ordering::Release); }
    spawn.record.pinned = Some(c);
    let id = s.insert(spawn);
    RT_JOB[c].reserve(id, &NEED_RESCHED[c]);
    if let Some(owner) = DEADLINE.hand_over(c) { hint_timer(owner); }
    // The active borrower's stack still belongs to this CPU, which reports itself evacuated
    // when that thread is gone too.
    s.evacuate(c);
    send_ipi(c, irq::SGI_RESCHED);
    Some(id)
}

pub extern "C" fn rt_thread_stop(id: u64) -> i32 {
    let s = SCHED.lock();
    let Some(r) = s.threads.get(id).filter(|r| r.thread.rt) else { return ESRCH };
    r.thread.stop.store(1, Ordering::Release);
    0
}

pub extern "C" fn rt_thread_join(id: u64, timeout_ns: i64) -> i32 {
    if thread_is_rt() != 0 { return EINVAL; }
    if !SCHED.lock().threads.get(id).is_some_and(|r| r.thread.rt) { return ESRCH; }
    let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    match wait_ended(id, end) {
        Ok(1) => 0,
        Ok(_) => -5,
        Err(err) => err,
    }
}

pub extern "C" fn rt_thread_destroy(id: u64) -> i32 {
    if thread_is_rt() != 0 { return EINVAL; }
    let r = rt_thread_stop(id);
    if r != 0 { return r; }
    let r = rt_thread_join(id, -1);
    if r != 0 && r != -5 { return r; }
    let dead = SCHED.lock().threads.remove(id);
    if dead.is_some() { r } else { ESRCH }
}

/// The thread is healthy: its own core's timer moves on before it fires.
pub extern "C" fn rt_kick_watchdog() {
    let flags = Arm64::disable_irqs();
    if let Some(t) = unsafe { local().as_ref() }.filter(|t| t.rt) {
        let (c, now) = (core_index(), timer::monotonic_ns());
        if RT_WATCHDOG[c].kick(now, t.budget_ns) { program_timer(c, now); }
    }
    Arm64::restore_irqs(flags);
}

/// Whether the calling thread may command an actuator. A Hard-RT thread needs a running
/// watchdog: from the moment it expires, before the thread itself is stopped, nothing goes out.
pub(super) fn may_actuate() -> bool {
    with_current(|t| t.is_none_or(|t| !t.rt || (t.budget_ns != 0 && !RT_WATCHDOG[core_index()].expired())))
}

/// How often each running core came back from its idle wait to find nothing to run.
#[cfg(feature = "board-rk3566")]
pub(super) fn idle_empty_by_core() -> impl Iterator<Item = u64> { psci::online_cpus().map(|c| ACTIVITY[c].idle_empty()) }

/// How often core 0 came back from its idle wait, and what its threads waited for a core.
#[cfg(feature = "board-rk3566")]
pub(super) fn boot_core_activity(out: &mut dyn core::fmt::Write) -> core::fmt::Result {
    DispatchActivity::report(&ACTIVITY[..1], out)
}

/// One signed maintenance reply. Sample between scheduler updates without
/// taking SCHED or traversing thread records during the network pass. All counts are since boot:
/// a reader takes two replies and their uptimes. `wake_*_us` are `LATENCY_BOUNDS_US`'s bins,
/// `idle_cs` each online CPU's idle time in hundredths of a second, and `media_irqs` the video
/// and GPU interrupts with the wakes they made. A reply's last line is whole when it ends in a
/// newline: the Apple reply has room for 512 bytes.
#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
pub(super) fn activity_snapshot(buf: &mut [u8]) -> usize {
    use makepad_os_usb_class::telemetry::NET_IO;
    makepad_os_core::arm64::format_snapshot(buf, |out| {
        writeln!(out, "uptime_ns={} tid={} cpu_ns={} net_waits={} rx_frames={} tx_frames={}",
            timer::monotonic_ns(), thread_current(), thread_cpu_ns(), super::raw_net::SERVICE_WAITS.load(Ordering::Relaxed),
            NET_IO.read_ops.load(Ordering::Relaxed), NET_IO.write_ops.load(Ordering::Relaxed))?;
        DispatchActivity::report(&ACTIVITY, out)?;
        out.write_str("wake_ipi_us=")?;
        LatencyBins::write_sum(WAKES.iter().map(|w| &w.ipi), out)?;
        out.write_str(" wake_timer_us=")?;
        LatencyBins::write_sum(WAKES.iter().map(|w| &w.timer), out)?;
        out.write_str("\nidle_cs=")?;
        let now = timer::monotonic_ns();
        for (i, c) in psci::online_cpus().enumerate() {
            write!(out, "{}{}", if i == 0 { "" } else { "," }, CORE_ACCOUNT[c].read(now).idle_ns / 10_000_000)?;
        }
        #[cfg(feature = "board-apple")]
        {
            let (irqs, wakes) = super::apple_aic::media::totals();
            write!(out, " media_irqs={irqs},{wakes}")?;
        }
        out.write_str("\n")
    })
}

/// Core `c` for the PAL, without the fields only the board knows. Takes no lock.
pub fn core_stat(c: usize) -> PalCoreStat {
    let times = CORE_ACCOUNT[c].read(timer::monotonic_ns());
    let core_class = if CORE_RT[c].load(Ordering::Relaxed) { PAL_CORE_CLASS_HARD_RT }
        else { pal_core_class(c) };
    PalCoreStat {
        core_id: c as u32,
        phys_core_id: c as u32,
        core_class,
        online: u8::from(psci::is_online(c)),
        temp_mc: i32::MIN,
        busy_ns: times.busy_ns,
        idle_ns: times.idle_ns,
        ctx_switches: times.ctx_switches,
        current_tid: CORE_TID[c].load(Ordering::Relaxed),
        ..PalCoreStat::default()
    }
}

fn pal_core_class(c: usize) -> u8 {
    if is_big_core(c) { PAL_CORE_CLASS_BIG } else { PAL_CORE_CLASS_LITTLE }
}

/// Records the threads with an id above `after`, in id order, and returns how many. `SCHED` is
/// held for no longer than filling `out` takes.
pub fn thread_stats(after: u64, out: &mut [PalThreadStat]) -> usize {
    let s = SCHED.lock();
    let now = timer::monotonic_ns();
    let mut n = 0;
    for (slot, (id, r)) in out.iter_mut().zip(s.threads.after(after)) {
        let t = &r.thread;
        let core = r.owner.or(r.pinned).or(r.last_core);
        *slot = PalThreadStat {
            tid: id,
            cpu_ns: t.cpu_ns_at(now),
            core_id: core.map_or(u32::MAX, |c| c as u32),
            state: match r.state {
                State::Exiting | State::Done => PAL_THREAD_EXITING,
                State::Futex(_) => PAL_THREAD_BLOCKED,
                State::Ready if r.owner.is_none() => PAL_THREAD_RUNNABLE,
                State::Ready | State::Running => PAL_THREAD_RUNNING,
            },
            core_class: match core {
                Some(_) if t.rt => PAL_CORE_CLASS_HARD_RT,
                Some(c) => pal_core_class(c),
                None => PAL_CORE_CLASS_UNKNOWN,
            },
            is_rt: u8::from(t.rt),
            prio: t.prio.load(Ordering::Acquire),
            ..PalThreadStat::default()
        };
        slot.set_name(&r.name[..r.name_len]);
        n += 1;
    }
    n
}

/// This core's timer interrupt: serves what is due and programs the next one.
#[cfg_attr(relax, makepad::irq_context)]
pub fn on_tick() {
    let c = core_index();
    let now = timer::monotonic_ns();
    #[cfg(feature = "board-apple")]
    super::apple_boot::apple_trace::TRACE.tick(c, now);
    if !READY.load(Ordering::Acquire) {
        // The boot code still counts on a period.
        timer::arm_oneshot_ns(timer::tick_ns());
        return;
    }
    if c == 0 {
        HOUSEKEEPING.serve(now, BOOT_CORE_IDLE_NS);
        // The backup. Each of these cores also has its own timer armed for this.
        for core in psci::online_cpus().filter(|&core| RT_WATCHDOG[core].due(now)) { send_ipi(core, irq::SGI_KICK); }
    }
    // SAFETY: this core's thread, which cannot leave it inside the interrupt.
    let current = unsafe { local().as_ref() };
    // `dispatch_after_irq` stops an overdue Hard-RT thread.
    if !current.is_some_and(|t| t.rt) {
        // Here, not in the dispatcher: the interrupted PAL call may take long.
        if now >= DEADLINE.deadline_ns() { SCHED.lock().expire(); }
        let active = current.is_some();
        #[cfg(feature = "board-apple")]
        super::apple_cpu_dvfs::on_sched_tick(c, active, now);
        if active {
            if now.saturating_sub(SLICE_START_NS[c].load(Ordering::Acquire)) >= timer::tick_ns() { request_resched(); }
            // Only a dispatcher drains the console, and an idle one sleeps.
            #[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
            if super::uart8250::pending() {
                if let Some(idle) = os_cores().find(|&i| CURRENT[i].load(Ordering::Relaxed).is_null()) { send_ipi(idle, irq::SGI_KICK); }
            }
        }
    }
    program_timer(c, now);
}

/// Publish the park request before sending IPIs. An SGI ends every idle wait and reaches guest
/// code even when it never calls the kernel. SEV covers a core stopped in `uart8250::fatal`.
#[cfg(not(feature = "board-apple"))]
pub fn quiesce_for_kexec() -> bool {
    psci::request_park();
    for c in psci::online_cpus() {
        if c != 0 { send_ipi(c, irq::SGI_RESCHED); }
    }
    event();
    psci::wait_for_offline()
}

/// The IRQ samples remain available even if a CPU stopped with SCHED held.
#[cfg(not(feature = "board-apple"))]
pub fn dump_threads_to(buf: &mut [u8]) -> usize {
    use core::fmt::from_fn;
    use makepad_os_core::safe_hw::poll_bounded;
    use Ordering::Relaxed;
    const MS: u64 = 1_000_000;
    // Keep the lock-free samples available even if the counter has stalled.
    let sched = poll_bounded(timer::monotonic_ns, 5 * MS, 500_000,
        || Ok(SCHED.try_lock()), core::hint::spin_loop).ok();
    let now = timer::monotonic_ns();
    let now_ticks = Arm64::read_timestamp_ticks();
    let deadline = |end: Option<u64>| from_fn(move |f| match end {
        Some(ns) if ns < now => write!(f, "-{}", (now - ns) / MS),
        Some(ns) => write!(f, "+{}", (ns - now) / MS),
        None => f.write_str("-"),
    });
    makepad_os_core::arm64::format_snapshot(buf, |out| {
        let next = DEADLINE.deadline_ns();
        writeln!(out, "[threads] now_ms={} ticks={} next_dl_ms={} sched={}", now / MS, timer::ticks(),
            deadline((next != u64::MAX).then_some(next)), if sched.is_some() { "ok" } else { "LOCKED" })?;
        for c in 0..MAX_CPUS {
            if irq::core_mpidr(c).is_none() { continue; }
            let model = if is_big_core(c) { "A72" } else { "A53" };
            let last = irq::LAST_IRQ_NS[c].load(Relaxed);
            let age = from_fn(|f| if last == 0 { f.write_str("-") } else { write!(f, "{}", now.saturating_sub(last) / MS) });
            write!(out, "cpu{c} {model} on={} irq_age_ms={age} elr={:#x} lr={:#x} sp={:#x} sgi={}",
                u8::from(psci::is_online(c)), irq::LAST_IRQ_ELR[c].load(Relaxed),
                irq::LAST_IRQ_LR[c].load(Relaxed), irq::LAST_IRQ_SP[c].load(Relaxed), irq::sgi_count(c))?;
            if let Some(s) = &sched {
                // SAFETY: SCHED pins CURRENT and the lifetime of its thread.
                let cur = unsafe { CURRENT[c].load(Ordering::Acquire).as_ref() };
                write!(out, " rq={} cur={:#x} rt={}", s.run[c].len(), cur.map_or(0, |t| t.id),
                    u8::from(cur.is_some_and(|t| t.rt)))?;
            }
            writeln!(out, " {}", CpuLocks(super::LOCK_STATE[c].observe(), now_ticks))?;
        }
        let Some(s) = &sched else { return Ok(()) };
        for (id, r) in s.threads.iter() {
            let t = &r.thread;
            let (elr, lr, sp) = match r.owner {
                Some(c) if irq::LAST_IRQ_NS[c].load(Relaxed) >= t.run_start_ns.load(Relaxed) =>
                    (irq::LAST_IRQ_ELR[c].load(Relaxed), irq::LAST_IRQ_LR[c].load(Relaxed), irq::LAST_IRQ_SP[c].load(Relaxed)),
                // No interrupt in this slice yet. Never attribute a previous occupant's PC to this thread.
                Some(_) => (t.last_user_elr.load(Relaxed), 0, 0),
                None => {
                    // SAFETY: the dispatcher clears owner after saving ctx. SCHED prevents another run.
                    let ctx = unsafe { &*t.ctx.get() };
                    (t.last_user_elr.load(Relaxed), ctx.x19_x30[11], ctx.sp_el0)
                }
            };
            write!(out, "tid={id:#x} name=")?;
            if r.name_len == 0 { out.write_str("-")?; }
            for chunk in r.name[..r.name_len].utf8_chunks() {
                for ch in chunk.valid().chars() {
                    out.write_char(if ch.is_control() { '?' } else { ch })?;
                }
                if !chunk.invalid().is_empty() { out.write_str("�")?; }
            }
            let core = from_fn(|f| match r.owner { Some(c) => write!(f, "{c}"), None => f.write_str("-") });
            let wait = from_fn(|f| match r.state { State::Futex(addr) => write!(f, "{addr:#x}"), _ => f.write_str("-") });
            write!(out, " st={} core={core} prio={}/{} cpu_ms={} elr={elr:#x} lr={lr:#x} sp={sp:#x} wait={wait} dl_ms={}",
                r.state.letter(), t.prio.load(Relaxed), t.core_pref.load(Relaxed), t.cpu_ns_at(now) / MS, deadline(r.deadline))?;
            if let Some(c) = r.owner.filter(|_| sp != 0) { write!(out, "{}", Callers(irq::LAST_IRQ_FP[c].load(Relaxed)))?; }
            writeln!(out, "{}", MutexWaitOf(&t.lock_wait, now_ticks))?;
        }
        Ok(())
    })
}

/// ` bt=<return address>,..` along the frame records from the frame pointer of a running thread's
/// last interrupt. The thread runs on, so the innermost ones may be of a later moment.
#[cfg(not(feature = "board-apple"))]
struct Callers(u64);

#[cfg(not(feature = "board-apple"))]
impl core::fmt::Display for Callers {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        const MOST: usize = 24;
        let word = |at: u64| {
            // SAFETY: the read copies guest memory, and an unmapped or absent page is an error.
            let half = |at: u64| unsafe { vectors::uaccess::try_read_user_u32(at as usize, false) }.ok().map(u64::from);
            Some(half(at)? | half(at + 4)? << 32)
        };
        let mut fp = self.0;
        for i in 0..MOST {
            if fp == 0 || fp & 15 != 0 { break; }
            let (Some(next), Some(lr)) = (word(fp), word(fp + 8)) else { break };
            write!(f, "{}{lr:#x}", if i == 0 { " bt=" } else { "," })?;
            // Callers' records are further up the stack.
            if next <= fp { break; }
            fp = next;
        }
        Ok(())
    }
}

fn ticks_ms(ticks: u64) -> u64 {
    makepad_os_core::arm64::ticks_to_ns(ticks, timer::freq_hz()) / 1_000_000
}

/// Ranks as a list (`105,120`), from bit `b` = rank `base + b`.
struct Ranks(u64, u8);

impl core::fmt::Display for Ranks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.0 == 0 {
            return f.write_str("-");
        }
        let mut sep = "";
        for bit in (0..64).filter(|b| self.0 >> b & 1 != 0) {
            write!(f, "{sep}{}", u32::from(self.1) + bit)?;
            sep = ",";
        }
        Ok(())
    }
}

/// A CPU's held and awaited lock ranks, against the counter value `now`.
struct CpuLocks(CpuLockObservation, u64);

impl core::fmt::Display for CpuLocks {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let (o, now) = (&self.0, self.1);
        write!(f, "spin={} mutex={}", Ranks(o.held_spin_mask, 0), Ranks(o.held_mutex_mask, rank::KMUTEX_MIN))?;
        if let Some((rank, since)) = o.waiting_spin {
            write!(f, " spinning_for={rank} {}ms", ticks_ms(now.saturating_sub(since)))?;
        }
        if o.legacy_spin_depth != 0 || o.irq_depth != 0 {
            write!(f, " legacy={} irq={}", o.legacy_spin_depth, o.irq_depth)?;
        }
        Ok(())
    }
}

/// ` mutex=<rank> owner=<tid> <age>ms` while the thread is blocked on a contended mutex.
struct MutexWaitOf<'a>(&'a LockWait, u64);

impl core::fmt::Display for MutexWaitOf<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let Some(wait) = self.0.observe() else { return Ok(()) };
        write!(f, " mutex={}", wait.rank)?;
        match wait.owner {
            Some(owner) => write!(f, " owner={owner:#x}")?,
            None => f.write_str(" owner=?")?,
        }
        write!(f, " {}ms", ticks_ms(self.1.saturating_sub(wait.since_ticks)))
    }
}

/// The calling CPU's lock ranks and its thread's mutex wait, for a fatal report on this CPU.
pub fn write_local_locks(out: &mut dyn core::fmt::Write) {
    let now = Arm64::read_timestamp_ticks();
    let c = core_index();
    if c >= MAX_CPUS { return; }
    let _ = write!(out, "[locks] cpu{c} {}", CpuLocks(super::LOCK_STATE[c].observe(), now));
    with_current(|t| if let Some(t) = t { let _ = write!(out, " tid={:#x}{}", t.id, MutexWaitOf(&t.lock_wait, now)); });
    let _ = writeln!(out);
}

/// Formats a bounded one-line scheduler snapshot for stall diagnostics without holding `SCHED`
/// across any I/O.
#[cfg(feature = "board-apple")]
pub fn diag_summary(out: &mut dyn core::fmt::Write) {
    let s = SCHED.lock();
    let _ = write!(out, "ticks={} online={} threads={}", timer::ticks(), psci::online_count(), s.threads.len());
    let now_ticks = Arm64::read_timestamp_ticks();
    for (id, r) in s.threads.iter() {
        let st = r.state.letter();
        let _ = write!(out, " [{:#x}:{st} own={:?} pin={:?}{}]", id, r.owner, r.pinned, MutexWaitOf(&r.thread.lock_wait, now_ticks));
    }
    let _ = write!(out, " rq=");
    for c in psci::online_cpus() {
        if !s.run[c].is_empty() {
            let _ = write!(out, "{c}:{},", s.run[c].len());
        }
    }
    drop(s);
    super::apple_boot::apple_trace::write_recent(out);
}
