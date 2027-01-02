//! The preemptive scheduler of the OsJit cores: on each core one FIFO per level (`policy`), a
//! tick at most 4 ms apart, and work stealing among OsJit cores only. A core a Hard-RT thread
//! has claimed (`rt`: draining, Hard-RT or a parked SMT sibling) has no runnable thread, is
//! never a steal victim or a wake-up target, and its idle thread hands it over to `rt` and
//! takes it back.
//!
//! A thread that becomes ready goes to an idle core when there is one, else to the core whose
//! thread matters least, which is interrupted at once unless its thread matters more.

pub mod futex;
pub mod mutex;
mod policy;
pub mod rt;
#[cfg(feature = "selftest")]
pub mod selftest;
pub mod thread;

use crate::arch::x86_64::context::switch_context;
use crate::arch::x86_64::idt::VEC_RESCHEDULE;
use crate::arch::x86_64::percpu::{self, cpu, cpu_local};
use crate::arch::x86_64::time::monotonic_ns;
#[cfg(feature = "selftest")]
use crate::arch::x86_64::rdmsr;
use crate::arch::x86_64::{apic, cli, cpu_power, halt_forever, sti, watchdog, wrmsr, RankedKLock, MSR_FS_BASE};
use crate::arch::CurrentArch;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::abi::{PalThreadStat, CORE_PREF_LITTLE_ONLY, CORE_PREF_PREFER_BIG, PAL_CORE_CLASS_BIG, PAL_CORE_CLASS_HARD_RT, PAL_CORE_CLASS_LITTLE,
    PAL_CORE_CLASS_UNKNOWN, PAL_THREAD_BLOCKED, PAL_THREAD_EXITING, PAL_THREAD_RUNNABLE, PAL_THREAD_RUNNING, SCHED_CLASS_BACKGROUND, SCHED_CLASS_IDLE,
    SCHED_CLASS_INTERACTIVE, SCHED_CLASS_NORMAL, SCHED_CLASS_UI};
use makepad_os_core::elf::ElfTlsInfo;
use makepad_os_core::flight_format::FatalRecord;
use makepad_os_core::hal::{Arch, CoreRole};
use makepad_os_core::lockdep::{self, rank, IrqDepthGuard};
use makepad_os_core::rt::{CoreClass, CpuRuntimeState};
use makepad_os_core::slab::MAX_CPUS;
use makepad_os_core::sync::begin_thread_exit;
use mutex::KMutex;
use policy::{is_background, CoreLoad, Dispatch, INTERACTIVE, LEVELS, NORMAL, NOTHING};
use thread::{Thread, AFFINITY_ANY, LIFE_DETACHED, LIFE_ENDED, LIFE_JOINABLE, LIFE_ZOMBIE, STATE_BLOCKED, STATE_BLOCKING, STATE_DEAD, STATE_READY, STATE_RUNNING, THREAD_NAME_MAX};

// SAFETY: exactly one scheduler is linked, paired with the USB registry's Rust declaration.
#[unsafe(no_mangle)]
pub static MAKEPAD_OS_MUTEX_CHECKS: makepad_os_core::sync::MutexChecks =
    makepad_os_core::sync::MutexChecks::new::<mutex::X64MutexBackend>();

/// An intrusive FIFO of ready threads.
struct ThreadList {
    head: *mut Thread,
    tail: *mut Thread,
    len: usize,
}

// The raw links are owned by the queue's lock.
unsafe impl Send for ThreadList {}

impl ThreadList {
    const fn new() -> Self {
        Self { head: core::ptr::null_mut(), tail: core::ptr::null_mut(), len: 0 }
    }

    fn push(&mut self, t: *mut Thread) {
        unsafe {
            *(*t).next.get() = core::ptr::null_mut();
            if self.tail.is_null() {
                self.head = t;
            } else {
                *(*self.tail).next.get() = t;
            }
        }
        self.tail = t;
        self.len += 1;
    }

    /// Removes and returns the first thread `ok` accepts.
    #[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "walks one runqueue: one node per ready thread"))]
    fn take(&mut self, ok: impl Fn(&Thread) -> bool) -> Option<*mut Thread> {
        let mut prev: *mut Thread = core::ptr::null_mut();
        let mut cur = self.head;
        while !cur.is_null() {
            let next = unsafe { *(*cur).next.get() };
            if ok(unsafe { &*cur }) {
                if prev.is_null() {
                    self.head = next;
                } else {
                    unsafe { *(*prev).next.get() = next };
                }
                if self.tail == cur {
                    self.tail = prev;
                }
                self.len -= 1;
                return Some(cur);
            }
            prev = cur;
            cur = next;
        }
        None
    }

    /// How long the first thread has waited.
    fn waited_ns(&self, now: u64) -> Option<u64> {
        unsafe { self.head.as_ref() }.map(|t| now.saturating_sub(t.ready_ns.load(Ordering::Relaxed)))
    }
}

/// One core's ready threads, a FIFO per level.
struct RunQueue {
    levels: [ThreadList; LEVELS],
    /// When this core last gave a turn to an overdue queue (`policy::AGING_NS`).
    aged_ns: u64,
}

impl RunQueue {
    const fn new() -> Self {
        Self { levels: [const { ThreadList::new() }; LEVELS], aged_ns: 0 }
    }

    fn push(&mut self, t: *mut Thread) {
        let level = unsafe { (*t).level.load(Ordering::Relaxed) };
        self.levels[level as usize].push(t);
    }

    fn waiting(&self) -> u64 {
        policy::pack_waiting(self.levels.each_ref().map(|list| list.len))
    }

    /// Removes and returns the thread to run next.
    fn take_best(&mut self, now: u64, dispatch: Dispatch, slot: &mut BackgroundSlot, ok: impl Fn(&Thread) -> bool) -> Option<*mut Thread> {
        let waited = self.levels.each_ref().map(|list| list.waited_ns(now));
        for (level, aged) in dispatch.picks(waited, now.saturating_sub(self.aged_ns)) {
            if waited[level as usize].is_none() || !slot.allows(level) {
                continue;
            }
            if let Some(t) = self.levels[level as usize].take(&ok) {
                if aged {
                    self.aged_ns = now;
                }
                return Some(t);
            }
        }
        None
    }
}

/// What other cores read of a core without taking its lock.
#[repr(align(64))]
struct CoreState {
    /// Threads in its queue by level (`policy::pack_waiting`), stored under the queue's lock.
    waiting: AtomicU64,
    /// The level of the thread on it, `NOTHING` while it is idle. Stored by the core itself.
    running: AtomicU8,
}

static RUNQ: [RankedKLock<RunQueue, { rank::RUNQ }>; MAX_CPUS] = [const { RankedKLock::new(RunQueue::new()) }; MAX_CPUS];
static CORES: [CoreState; MAX_CPUS] = [const { CoreState { waiting: AtomicU64::new(0), running: AtomicU8::new(NOTHING) } }; MAX_CPUS];
/// Bit per core that has nothing to run and that no waker has given a thread yet.
static IDLE_CORES: AtomicU64 = AtomicU64::new(0);
/// Bit per core that runs a background thread, or is choosing one (`policy::claim_background`).
static BACKGROUND_CORES: AtomicU64 = AtomicU64::new(0);
/// Bit per other logical CPU of the same physical core. Set at start-up.
static SMT_SIBLINGS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static CURRENT: [AtomicPtr<Thread>; MAX_CPUS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];
static IDLE: [AtomicPtr<Thread>; MAX_CPUS] = [const { AtomicPtr::new(core::ptr::null_mut()) }; MAX_CPUS];
static NEXT_TID: AtomicU64 = AtomicU64::new(1);
static NEXT_SPAWN_CORE: AtomicU32 = AtomicU32::new(0);
/// Bit per core that has ever run a thread other than its idle thread.
static THREAD_CORES: AtomicU64 = AtomicU64::new(0);
static CONTEXT_SWITCHES: AtomicU64 = AtomicU64::new(0);

fn init_core(core: u32) {
    let idle = Box::leak(Thread::new_idle(NEXT_TID.fetch_add(1, Ordering::Relaxed), core));
    let c = cpu(core);
    c.idle_tid.store(idle.tid, Ordering::Relaxed);
    c.current_tid.store(idle.tid, Ordering::Relaxed);
    let phys = c.phys_core_id.load(Ordering::Relaxed);
    for other in (0..percpu::cpu_count()).filter(|&other| other != core && cpu(other).phys_core_id.load(Ordering::Relaxed) == phys) {
        SMT_SIBLINGS[core as usize].fetch_or(1 << other, Ordering::Relaxed);
        SMT_SIBLINGS[other as usize].fetch_or(1 << core, Ordering::Relaxed);
    }
    IDLE[core as usize].store(idle, Ordering::Release);
    CURRENT[core as usize].store(idle, Ordering::Release);
}

/// Turns the boot core's boot context into its idle thread.
pub fn init_bsp() {
    init_core(0);
}

/// Same for an application processor, called on that processor.
pub fn init_ap(core: u32) {
    init_core(core);
}

#[cfg(feature = "selftest")]
pub fn thread_cores() -> u64 {
    THREAD_CORES.load(Ordering::Acquire)
}

#[cfg(feature = "selftest")]
pub fn context_switches() -> u64 {
    CONTEXT_SWITCHES.load(Ordering::Relaxed)
}

/// The running thread. Only meaningful while the caller cannot migrate: interrupts off.
pub(crate) fn current_ptr() -> *mut Thread {
    CURRENT[percpu::core_id() as usize].load(Ordering::Relaxed)
}

/// The running thread's own stack, for a fatal path's backtrace: `None` before the scheduler
/// runs here or for a thread on its core's boot stack. Interrupts off.
pub fn current_stack() -> Option<core::ops::Range<u64>> {
    percpu::core_id_checked()?;
    // SAFETY: CURRENT names the thread running here, which cannot leave with interrupts off.
    unsafe { current_ptr().as_ref() }.and_then(|t| t.stack_range())
}

/// What this CPU's scheduler and lock validator know about the thread it runs, for that thread's
/// fatal record: only observed fields, with interrupts off.
pub fn record_local_state(r: &mut FatalRecord) {
    // SAFETY: CURRENT names the thread running here, which cannot leave with interrupts off.
    if let Some(t) = unsafe { current_ptr().as_ref() } {
        r.cpu_state.thread = Some(t.tid);
        r.sched.effective_priority = Some(u32::from(t.level.load(Ordering::Relaxed)));
        r.sched.ready_ns = Some(t.ready_ns.load(Ordering::Relaxed)).filter(|&ns| ns != 0);
        if let Some(wait) = mutex::wait_of(t.tid) {
            r.lock.awaited_rank = Some(wait.rank);
            r.lock.owner = wait.owner;
            r.lock.wait_start_ns = Some(ticks_ago_ns(wait.since_ticks));
        }
    }
    if let Some(st) = CurrentArch::lock_state() {
        let o = st.observe();
        r.lock.held_spin_mask = Some(o.held_spin_mask);
        r.lock.held_mutex_mask = Some(o.held_mutex_mask);
        if let Some((rank, since)) = o.waiting_spin {
            r.lock.awaited_rank = Some(rank);
            r.lock.owner = None;
            r.lock.wait_start_ns = Some(ticks_ago_ns(since));
        }
    }
}

/// The monotonic time of the timestamp counter value `then`.
fn ticks_ago_ns(then: u64) -> u64 {
    monotonic_ns().saturating_sub(crate::arch::x86_64::time::ticks_to_ns(CurrentArch::read_timestamp_ticks().saturating_sub(then)))
}

/// The core the caller runs on right now (it may move right after, unless pinned).
pub fn current_core() -> u32 {
    let saved = CurrentArch::disable_irqs();
    let core = percpu::core_id();
    CurrentArch::restore_irqs(saved);
    core
}

/// Sets the running thread's TLS base (`FS_BASE`); it follows the thread across cores.
#[cfg(feature = "selftest")]
pub fn set_tls_base(base: u64) {
    let saved = CurrentArch::disable_irqs();
    unsafe {
        (*current_ptr()).tls_base.store(base, Ordering::Relaxed);
        wrmsr(MSR_FS_BASE, base);
    }
    CurrentArch::restore_irqs(saved);
}

#[cfg(feature = "selftest")]
pub fn tls_base() -> u64 {
    rdmsr(MSR_FS_BASE)
}

/// Keeps the caller on its core and on the CPU until `preempt_enable`.
pub fn preempt_disable() {
    let saved = CurrentArch::disable_irqs();
    cpu_local().preempt_count.fetch_add(1, Ordering::Relaxed);
    CurrentArch::restore_irqs(saved);
}

pub fn preempt_enable() {
    let saved = CurrentArch::disable_irqs();
    cpu_local().preempt_count.fetch_sub(1, Ordering::Relaxed);
    CurrentArch::restore_irqs(saved);
}

/// Does `core` run OS and JIT threads right now: online, and neither claimed nor held by a
/// Hard-RT thread?
fn is_osjit_online(core: u32) -> bool {
    let c = cpu(core);
    c.online.load(Ordering::Acquire) && matches!(c.role(), CoreRole::OsJit) && matches!(c.runtime_state(), CpuRuntimeState::OsJit)
}

/// Bit per core that runs OS and JIT threads right now.
fn os_cores() -> u64 {
    (0..percpu::cpu_count()).filter(|&core| is_osjit_online(core)).fold(0, |mask, core| mask | 1 << core)
}

/// Runs `f` on `core`'s queue, then publishes what waits there.
fn with_queue<R>(core: u32, f: impl FnOnce(&mut RunQueue) -> R) -> R {
    let mut q = RUNQ[core as usize].lock();
    let result = f(&mut q);
    CORES[core as usize].waiting.store(q.waiting(), Ordering::SeqCst);
    result
}

/// Takes one of the machine's background slots for the calling core, which keeps it until
/// `settle_background`. False when it may run no background thread now.
#[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "mask retry: each failed exchange means another core took or gave back its slot"))]
fn claim_background(core: u32) -> bool {
    let os_cores = os_cores();
    let mut running = BACKGROUND_CORES.load(Ordering::Relaxed);
    loop {
        let Some(claimed) = policy::claim_background(running, core, os_cores) else { return false };
        if claimed == running {
            return true; // only this core changes its own bit
        }
        match BACKGROUND_CORES.compare_exchange_weak(running, claimed, Ordering::SeqCst, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(now) => running = now,
        }
    }
}

/// Gives the calling core's background slot back unless the thread it goes on with needs it.
fn settle_background(core: u32, level: u8) {
    if !is_background(level) && BACKGROUND_CORES.load(Ordering::Relaxed) & 1 << core != 0 {
        BACKGROUND_CORES.fetch_and(!(1 << core), Ordering::SeqCst);
    }
}

/// The answer to "may this core run a background thread": asked once per choice, and only when
/// one is in question.
struct BackgroundSlot {
    core: u32,
    held: Option<bool>,
}

impl BackgroundSlot {
    fn allows(&mut self, level: u8) -> bool {
        !is_background(level) || *self.held.get_or_insert_with(|| claim_background(self.core))
    }
}

/// Pushes a ready thread on `preferred`'s runqueue, or, when a Hard-RT thread has claimed that
/// core, on another OsJit core's. The state is checked under the queue's lock, and `rt` sets it
/// before it drains the queue under the same lock, so no thread is left on a claimed core.
/// Returns the core whose queue took it. From then on the thread may run, end and be freed.
fn push_ready(t: *mut Thread, preferred: u32) -> u32 {
    let push_if = |core: u32, or_offline: bool| {
        with_queue(core, |q| {
            let open = is_osjit_online(core) || (or_offline && !cpu(core).online.load(Ordering::Acquire));
            if open {
                q.push(t);
            }
            open
        })
    };
    if push_if(preferred, true) {
        return preferred;
    }
    let n = percpu::cpu_count();
    let start = NEXT_SPAWN_CORE.fetch_add(1, Ordering::Relaxed) % n.max(1);
    for core in (0..n).map(|i| (start + i) % n).filter(|&core| core != preferred) {
        if push_if(core, false) {
            return core;
        }
    }
    // The boot core is never claimed.
    with_queue(0, |q| q.push(t));
    0
}

/// Tells `core` about a thread of `level` just queued there, unless what it runs matters more.
fn notify(core: u32, level: u8) {
    let running = CORES[core as usize].running.load(Ordering::SeqCst);
    if core != current_core() {
        if level <= running {
            apic::send_ipi(core, VEC_RESCHEDULE);
        }
    } else if level < running && running != NOTHING && cpu_local().lock_state.irq_depth.load(Ordering::Relaxed) == 0 {
        // The caller gives way as soon as it can be interrupted. (An interrupt's handler and
        // the idle loop look at the queue by themselves.)
        apic::send_ipi(core, VEC_RESCHEDULE);
    }
}

/// The cores of the kind a thread prefers; none on a CPU that has one kind.
fn preferred_cores(core_pref: u8) -> u64 {
    let class = match u32::from(core_pref) {
        CORE_PREF_PREFER_BIG => CoreClass::Big,
        CORE_PREF_LITTLE_ONLY => CoreClass::Little,
        _ => return 0,
    };
    (0..percpu::cpu_count()).filter(|&core| cpu(core).core_class.load(Ordering::Relaxed) == class as u8).fold(0, |mask, core| mask | 1 << core)
}

/// Takes an idle core for a thread of `level`: no other waker gives that core a thread until it
/// has looked for work again. `None` when none is idle, or none may run such a thread.
fn claim_idle(level: u8, last: u32, core_pref: u8) -> Option<u32> {
    let mut idle = IDLE_CORES.load(Ordering::SeqCst);
    if idle == 0 {
        return None;
    }
    let mut allowed = u64::MAX;
    if is_background(level) {
        allowed = os_cores();
        if BACKGROUND_CORES.load(Ordering::Relaxed).count_ones() >= policy::background_cap(allowed) {
            return None;
        }
        allowed = policy::background_cores(allowed);
    }
    let preferred = preferred_cores(core_pref);
    for _ in 0..MAX_CPUS {
        let core = policy::pick_idle(idle & allowed, preferred, last, |core| SMT_SIBLINGS[core as usize].load(Ordering::Relaxed) & !idle != 0)?;
        let before = IDLE_CORES.fetch_and(!(1 << core), Ordering::SeqCst);
        if before & 1 << core != 0 {
            return Some(core);
        }
        idle = before; // another waker was first
    }
    None
}

/// The busy core, not one of `except`, on which a thread of `level` gets its turn soonest.
fn pick_busy(level: u8, last: u32, except: u64) -> Option<CoreLoad> {
    let mut targets = os_cores();
    if is_background(level) {
        targets = policy::background_targets(BACKGROUND_CORES.load(Ordering::Relaxed), targets);
    }
    let loads = policy::cores(targets & !except).map(|core| {
        let state = &CORES[core as usize];
        let waiting = state.waiting.load(Ordering::Relaxed);
        CoreLoad { core, running: state.running.load(Ordering::Relaxed).min(policy::first_waiting(waiting)), waiting: policy::waiting_up_to(waiting, level) }
    });
    policy::pick_busy(loads, last)
}

/// Queues a thread that became ready just now.
fn enqueue(t: *mut Thread) {
    unsafe { (*t).ready_ns.store(monotonic_ns(), Ordering::Relaxed) };
    place(t);
}

/// Queues a ready thread and tells the core that takes it: its pinned core, else an idle one,
/// else the one whose thread matters least.
///
/// Cost: with a core idle, one load per core of a hybrid CPU and one exchange; with none, three
/// loads per core.
fn place(t: *mut Thread) {
    let thread = unsafe { &*t };
    let (level, last, core_pref) = (thread.level.load(Ordering::Relaxed), thread.last_core.load(Ordering::Relaxed), thread.core_pref.load(Ordering::Relaxed));
    if thread.affinity != AFFINITY_ANY {
        notify(push_ready(t, thread.affinity), level);
    } else if let Some(core) = claim_idle(level, last, core_pref) {
        notify(push_ready(t, core), level);
    } else {
        let target = pick_busy(level, last, 0).map_or(last, |c| c.core);
        notify(push_ready(t, target), level);
        // A core that ran out of work after this one looked did not see the thread: it looks
        // through the queues again.
        if let Some(core) = claim_idle(level, last, core_pref) {
            apic::send_ipi(core, VEC_RESCHEDULE);
        }
    }
}

/// Moves the most important thread that waits on `core` behind one of level `behind` to a core
/// where it waits behind less, if there is one. A busy core does this each tick, so that work
/// queued behind a long interactive stretch goes on elsewhere. Returns whether a thread moved.
fn move_waiting(core: u32, behind: u8) -> bool {
    let Some(level) = policy::waiting_behind(CORES[core as usize].waiting.load(Ordering::Relaxed), behind) else { return false };
    let Some(to) = pick_busy(level, core, 1 << core).filter(|to| to.running > behind) else { return false };
    let Some(t) = with_queue(core, |q| q.levels[level as usize].take(|t| t.affinity == AFFINITY_ANY)) else { return false };
    notify(push_ready(t, to.core), level);
    true
}

/// Moves a stranded background/idle thread off a core that is not allowed to run it onto an
/// eligible background target (even if targets are running NORMAL, so aging can progress it).
fn move_stranded_background(core: u32) -> bool {
    let Some(level) = policy::waiting_behind(CORES[core as usize].waiting.load(Ordering::Relaxed), NORMAL) else { return false };
    let Some(to) = pick_busy(level, core, 1 << core) else { return false };
    let Some(t) = with_queue(core, |q| q.levels[level as usize].take(|t| t.affinity == AFFINITY_ANY)) else { return false };
    notify(push_ready(t, to.core), level);
    true
}

/// Pure read-only check of whether `core` may claim or keep a background slot (never mutates `BACKGROUND_CORES`).
fn may_run_background(core: u32) -> bool {
    policy::claim_background(BACKGROUND_CORES.load(Ordering::SeqCst), core, os_cores()).is_some()
}

/// Moves every queued thread of `core`, which a Hard-RT thread has claimed, to OsJit cores.
/// Called on `core` itself, by its idle thread, with interrupts off.
pub(crate) fn drain_runqueue(core: u32) {
    loop {
        let Some(t) = with_queue(core, |q| q.levels.iter_mut().find_map(|list| list.take(|_| true))) else { return };
        place(t);
    }
}

/// The next thread for `core` comes from its own queue. A free core can also take
/// the most important unpinned thread from elsewhere, looking at its own
/// queue first and then at its neighbours' in turn. A thread still on a CPU elsewhere is left
/// where it is: no core ever waits for another core's context switch while holding its own.
fn take_next(core: u32, prev: *const Thread, dispatch: Dispatch) -> Option<*mut Thread> {
    if cpu(core).runtime_state() != CpuRuntimeState::OsJit {
        return None; // claimed by a Hard-RT thread: only its idle thread runs here
    }
    let now = monotonic_ns();
    let mut slot = BackgroundSlot { core, held: None };
    let own = |pick, slot: &mut BackgroundSlot| {
        with_queue(core, |q| q.take_best(now, pick, slot, |t| !t.on_cpu.load(Ordering::Acquire) || core::ptr::eq(t, prev)))
    };
    if !matches!(dispatch, Dispatch::Free) {
        return own(dispatch, &mut slot);
    }
    let n = percpu::cpu_count();
    for level in INTERACTIVE..=policy::IDLE {
        for from in (0..n).map(|i| (core + i) % n) {
            if policy::waiting_at(CORES[from as usize].waiting.load(Ordering::SeqCst), level) == 0 || !slot.allows(level) {
                continue;
            }
            let found = if from == core {
                own(Dispatch::Preempt(level), &mut slot)
            } else if is_osjit_online(from) {
                with_queue(from, |q| q.levels[level as usize].take(|t| t.affinity == AFFINITY_ANY && !t.on_cpu.load(Ordering::Acquire)))
            } else {
                None
            };
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

/// Picks what this core runs next and switches to it. Interrupts must be off. Returns whether
/// it switched (and, by now, switched back). A thread that is `yielding` gives way to any other,
/// one that is interrupted only to its own level and more important ones.
///
/// What happens to the running thread depends on its state:
/// * `RUNNING` (preempted or yielding): stays ready at the back of this core's queue.
/// * `BLOCKING`: goes to sleep, unless a wake-up already cancelled that.
/// * `DEAD`: is left behind for its joiner.
fn schedule(yielding: bool) -> bool {
    let core = percpu::core_id();
    let prev_ptr = CURRENT[core as usize].load(Ordering::Relaxed);
    let idle_ptr = IDLE[core as usize].load(Ordering::Relaxed);
    if prev_ptr.is_null() {
        return false; // this core has no scheduler yet
    }
    let prev = unsafe { &*prev_ptr };
    let level = prev.level.load(Ordering::Relaxed);
    let next_ptr = match prev.state.load(Ordering::Acquire) {
        STATE_BLOCKING => {
            if prev.state.compare_exchange(STATE_BLOCKING, STATE_BLOCKED, Ordering::AcqRel, Ordering::Acquire).is_err() {
                return false; // woken before it slept
            }
            take_next(core, prev_ptr, Dispatch::Free).unwrap_or(idle_ptr)
        }
        STATE_DEAD => take_next(core, prev_ptr, Dispatch::Free).unwrap_or(idle_ptr),
        // A Hard-RT thread claimed this core (its idle thread takes over, which hands the core
        // to `rt`), or a background thread may not run here: it moves to another OsJit core.
        _ if !prev.is_idle && (cpu(core).runtime_state() != CpuRuntimeState::OsJit || (is_background(level) && !claim_background(core))) => {
            settle_background(core, NOTHING);
            prev.state.store(STATE_READY, Ordering::Release);
            enqueue(prev_ptr);
            take_next(core, prev_ptr, Dispatch::Free).unwrap_or(idle_ptr)
        }
        _ => {
            let dispatch = if prev.is_idle { Dispatch::Free } else if yielding { Dispatch::Yield } else { Dispatch::Preempt(level) };
            let Some(next) = take_next(core, prev_ptr, dispatch) else {
                settle_background(core, level);
                return false;
            };
            if !prev.is_idle {
                prev.state.store(STATE_READY, Ordering::Release);
                let next_level = unsafe { (*next).level.load(Ordering::Relaxed) };
                if next_level < level && IDLE_CORES.load(Ordering::Relaxed) != 0 {
                    settle_background(core, next_level);
                    enqueue(prev_ptr); // pushed aside while another core has nothing to do
                } else {
                    prev.ready_ns.store(monotonic_ns(), Ordering::Relaxed);
                    with_queue(core, |q| q.push(prev_ptr));
                }
            }
            next
        }
    };
    let next = unsafe { &*next_ptr };
    let next_level = next.level.load(Ordering::Relaxed);
    settle_background(core, next_level);
    if next_ptr == prev_ptr {
        // Put to sleep and woken again before this core found anything else to run.
        prev.state.store(STATE_RUNNING, Ordering::Release);
        return false;
    }
    // The handshake with `switch_context`: a thread's registers are complete only once the core
    // it ran on has cleared `on_cpu`. `take_next` already skipped threads that still have it set.
    assert!(!next.on_cpu.load(Ordering::Acquire), "scheduled an active thread {}", next.tid);
    next.on_cpu.store(true, Ordering::Relaxed);
    next.state.store(STATE_RUNNING, Ordering::Release);
    next.last_core.store(core, Ordering::Relaxed);
    CURRENT[core as usize].store(next_ptr, Ordering::Relaxed);
    CORES[core as usize].running.store(next_level, Ordering::SeqCst);
    let now = monotonic_ns();
    prev.clock.stop(now);
    next.clock.start(now);
    cpu_local().account.switch(now, next.is_idle);
    cpu_local().current_tid.store(next.tid, Ordering::Relaxed);
    if !next.is_idle {
        THREAD_CORES.fetch_or(1 << core, Ordering::Relaxed);
        if IDLE_CORES.load(Ordering::Relaxed) & 1 << core != 0 {
            IDLE_CORES.fetch_and(!(1 << core), Ordering::SeqCst);
        }
    }
    CONTEXT_SWITCHES.fetch_add(1, Ordering::Relaxed);
    let tls = next.tls_base.load(Ordering::Relaxed);
    if tls != prev.tls_base.load(Ordering::Relaxed) {
        unsafe { wrmsr(MSR_FS_BASE, tls) };
    }
    if let Some(st) = CurrentArch::lock_state() {
        let prev_mask = st.swap_mutex_mask(next.held_mutex_mask.load(Ordering::Relaxed));
        prev.held_mutex_mask.store(prev_mask, Ordering::Relaxed);
    }
    unsafe { switch_context(prev.sp.get(), *next.sp.get(), &prev.on_cpu, prev.fpu.get(), next.fpu.get()) };
    // Running again, perhaps on another core, with interrupts still off.
    true
}

/// Gives this core to another ready thread. An overdue queue gets a turn even
/// when two interactive threads are yielding to let a lock holder make progress.
pub fn yield_now() {
    let saved = CurrentArch::disable_irqs();
    schedule(true);
    CurrentArch::restore_irqs(saved);
}

/// The level of a `SCHED_CLASS_*`. The interface and what the user waits for share one: they
/// hand work to each other, and neither may hold the other up.
fn level_of_class(class: u8) -> Option<u8> {
    match u32::from(class) {
        SCHED_CLASS_UI | SCHED_CLASS_INTERACTIVE => Some(INTERACTIVE),
        SCHED_CLASS_NORMAL => Some(NORMAL),
        SCHED_CLASS_BACKGROUND => Some(policy::BACKGROUND),
        SCHED_CLASS_IDLE => Some(policy::IDLE),
        _ => None,
    }
}

/// Sets the running thread's class (`SCHED_CLASS_*`) and the kind of core it prefers
/// (`CORE_PREF_*`, which orders the idle cores of a hybrid CPU and forbids none). 0, or
/// `-EINVAL` for a value that does not exist. Takes effect before it returns: a thread that now
/// ranks below one waiting here, or may not stay on this core, is off it meanwhile.
///
/// A pinned thread is never in the background: it could not be moved to a core that has room.
pub fn set_thread_sched(class: u8, core_pref: u8) -> i32 {
    const EINVAL: i32 = 22;
    let Some(level) = level_of_class(class).filter(|_| u32::from(core_pref) <= CORE_PREF_LITTLE_ONLY) else { return -EINVAL };
    let saved = CurrentArch::disable_irqs();
    let t = unsafe { &*current_ptr() };
    // A Hard-RT thread runs on its core's idle thread, and has no class.
    if !t.is_idle {
        let level = if t.affinity == AFFINITY_ANY { level } else { level.min(NORMAL) };
        t.level.store(level, Ordering::Relaxed);
        t.core_pref.store(core_pref, Ordering::Relaxed);
        CORES[percpu::core_id() as usize].running.store(level, Ordering::SeqCst);
        schedule(false);
    }
    CurrentArch::restore_irqs(saved);
    0
}

/// Sleeps until `wake`. The caller has set its state to `BLOCKING` and has interrupts off, so
/// no wake-up can fall between its decision to sleep and the switch.
pub(crate) fn park_current() {
    schedule(false);
}

/// Marks the running thread as about to sleep. Interrupts must be off.
pub(crate) fn prepare_to_block() -> *const Thread {
    let t = current_ptr();
    unsafe { (*t).state.store(STATE_BLOCKING, Ordering::Release) };
    t
}

/// Wakes a thread that is going to sleep or asleep; anything else is left alone.
#[cfg_attr(relax, makepad::allow_effect(unbounded_loop, reason = "state retry: each failed exchange means another core moved the thread on"))]
pub(crate) fn wake(t: *const Thread) {
    let thread = unsafe { &*t };
    loop {
        match thread.state.load(Ordering::Acquire) {
            STATE_BLOCKING => {
                if thread.state.compare_exchange(STATE_BLOCKING, STATE_RUNNING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    return;
                }
            }
            STATE_BLOCKED => {
                if thread.state.compare_exchange(STATE_BLOCKED, STATE_READY, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    enqueue(t as *mut Thread);
                    return;
                }
            }
            _ => return,
        }
    }
}

/// The preemption tick of an OsJit core (a Hard-RT core's timer stays masked).
pub fn on_timer_tick() {
    // A masked core draining a pending interrupt cannot take ownership of
    // the expiry scan since it cannot arm the next deadline.
    if !cpu_local().timer_enabled.load(Ordering::Relaxed) {
        return;
    }
    {
        let _irq = IrqDepthGuard::<CurrentArch>::enter();
        watchdog::check_from_tick();
        let now = monotonic_ns();
        cpu_power::sample_clock(now);
        crate::executive::timer::expire(now);
        let next = crate::executive::timer::fold(futex::expire_timeouts(), now);
        // schedule() can switch away from this stack indefinitely.
        apic::timer_rearm_for_deadline(next);
    }
    if cpu_local().preempt_count.load(Ordering::Relaxed) == 0 {
        schedule(false);
        let core = percpu::core_id();
        move_waiting(core, CORES[core as usize].running.load(Ordering::Relaxed));
    }
}

/// Another core queued a thread here or handed off a timer before RT entry.
pub fn on_reschedule_ipi() {
    apic::timer_arm_earlier_deadline(futex::next_deadline_ns());
    if cpu_local().preempt_count.load(Ordering::Relaxed) == 0 {
        schedule(false);
    }
}

/// What a core runs when it has nothing to run.
pub fn idle_loop() -> ! {
    let core = percpu::core_id();
    cpu(core).account.begin(monotonic_ns());
    loop {
        if cpu(core).runtime_state() == CpuRuntimeState::OsJit {
            // A deadline can wake a thread mid-drain. Idle is never queued,
            // so switching away with the ring's consumer guard would stall
            // the console until the CPU next goes idle. Keep IRQs flowing.
            preempt_disable();
            sti();
            crate::dev::console::try_drain_serial(256);
            preempt_enable();
        }
        cli();
        if cpu(core).runtime_state() != CpuRuntimeState::OsJit {
            // Claimed by a Hard-RT thread: runs it, or parks, until it is given back.
            settle_background(core, NOTHING);
            IDLE_CORES.fetch_and(!(1 << core), Ordering::SeqCst);
            rt::run_claimed_core(core);
            continue;
        }
        // Offered before it looks for work: whoever queues a thread after this core looked
        // finds the offer, and sends an interrupt.
        IDLE_CORES.fetch_or(1 << core, Ordering::SeqCst);
        if schedule(false) {
            continue;
        }
        // Read under the lock: a push this does not see finds this core idle and interrupts it.
        let waiting = with_queue(core, |q| q.waiting());
        if policy::waiting_up_to(waiting, NORMAL) != 0 || (waiting != 0 && (may_run_background(core) || move_stranded_background(core))) {
            // A queued thread is still leaving another core: look again in a moment.
            sti();
            core::hint::spin_loop();
            continue;
        }
        cpu_power::idle_wait(&CORES[core as usize].waiting, waiting);
    }
}

/// The idle loop of an application processor.
pub fn ap_idle_loop() -> ! {
    idle_loop()
}

/// First code of every new thread, entered from `fork_trampoline` inside the `schedule` that
/// switched to it: interrupts are still off.
pub extern "C" fn thread_start() -> ! {
    let t = unsafe { &*current_ptr() };
    sti();
    match &t.jit {
        Some(jit) => (jit.entry)(jit.arg),
        None => (t.entry)(t.arg),
    }
    exit_current()
}

fn exit_current() -> ! {
    let saved = CurrentArch::disable_irqs();
    let t_ptr = current_ptr();
    let t = unsafe { &*t_ptr };
    CurrentArch::restore_irqs(saved);
    t.exited.store(1, Ordering::Release);
    futex::futex_wake(&t.exited, u32::MAX);
    // Mask IRQs before publishing LIFE_ENDED. A detacher can then use Thread::next
    // immediately, with no chance of preemption putting us back on a runqueue.
    let zombie = begin_thread_exit::<CurrentArch>(t.jit.as_ref().map(|jit| &jit.life), LIFE_JOINABLE, LIFE_ENDED);
    t.state.store(STATE_DEAD, Ordering::Release);
    if zombie {
        if let Some(jit) = &t.jit {
            jit.life.store(LIFE_ZOMBIE, Ordering::Release);
        }
        push_zombie(t_ptr);
    }
    schedule(false);
    halt_forever() // a dead thread is never switched to again
}

pub struct JoinHandle(*mut Thread);

impl JoinHandle {
    pub fn tid(&self) -> u64 {
        unsafe { (*self.0).tid }
    }

    /// Waits for the thread to finish, then frees it and its stack.
    #[cfg(feature = "selftest")]
    pub fn join(self) {
        let t = unsafe { &*self.0 };
        while t.exited.load(Ordering::Acquire) == 0 {
            futex::futex_wait(&t.exited, 0, None);
        }
        while !t.is_finished() {
            yield_now();
            core::hint::spin_loop();
        }
        drop(unsafe { Box::from_raw(self.0) });
    }
}

/// Starts a thread on an OsJit core: the given one (pinned there), or any (spread round-robin,
/// free to be stolen). `None` when the core is not an online OsJit core or memory ran out.
///
/// A pinned thread starts as an interactive one: no other core can run it, so a busy thread that
/// ranks above it on its own core would keep it from running at all.
pub fn spawn(entry: fn(usize), arg: usize, pinned_core: Option<u32>) -> Option<JoinHandle> {
    let (affinity, core) = match pinned_core {
        Some(core) => {
            if core >= percpu::cpu_count() || !is_osjit_online(core) {
                return None;
            }
            (core, core)
        }
        None => {
            let osjit = (0..percpu::cpu_count()).filter(|&c| is_osjit_online(c)).count() as u32;
            let nth = NEXT_SPAWN_CORE.fetch_add(1, Ordering::Relaxed) % osjit.max(1);
            let core = (0..percpu::cpu_count()).filter(|&c| is_osjit_online(c)).nth(nth as usize).unwrap_or(0);
            (AFFINITY_ANY, core)
        }
    };
    let t = Box::into_raw(Thread::new(NEXT_TID.fetch_add(1, Ordering::Relaxed), entry, arg, affinity, core)?);
    enqueue(t);
    Some(JoinHandle(t))
}

// ---------------------------------------------------------------------------------------------
// Threads of the resident JIT image
// ---------------------------------------------------------------------------------------------

/// A pointer in the thread table. The table's lock guards every use of it.
struct ThreadRef(*mut Thread);
unsafe impl Send for ThreadRef {}

/// Every live JIT thread by its id. A thread leaves the table when its joiner takes it or the
/// reaper frees it; whoever finds a thread here uses it only while holding the lock, so a
/// thread is never used after it is freed. Its growth runs with IRQs enabled.
static JIT_THREADS: KMutex<ThreadTable, { rank::KMUTEX_LIFECYCLE }> = KMutex::new(ThreadTable(Vec::new()));

/// Sorted by id. Ids only go up, so a new thread goes at the end or close to it.
struct ThreadTable(Vec<(u64, ThreadRef)>);

impl ThreadTable {
    /// The first entry with an id of `tid` or above.
    fn at(&self, tid: u64) -> usize {
        self.0.partition_point(|&(t, _)| t < tid)
    }

    fn get(&self, tid: u64) -> Option<*mut Thread> {
        self.0.get(self.at(tid)).filter(|e| e.0 == tid).map(|e| e.1 .0)
    }

    fn insert(&mut self, tid: u64, t: *mut Thread) -> bool {
        if self.0.try_reserve(1).is_err() {
            return false;
        }
        self.0.insert(self.at(tid), (tid, ThreadRef(t)));
        true
    }

    fn remove(&mut self, tid: u64) {
        let i = self.at(tid);
        if self.0.get(i).is_some_and(|e| e.0 == tid) {
            self.0.remove(i);
        }
    }
}
/// Ended, detached JIT threads waiting to be freed: a lock-free stack through `Thread::next`.
static ZOMBIES: AtomicPtr<Thread> = AtomicPtr::new(core::ptr::null_mut());

fn can_access_threads() -> bool {
    lockdep::can_acquire_mutex_now::<CurrentArch>(rank::KMUTEX_LIFECYCLE)
}

fn push_zombie(t: *mut Thread) {
    let mut head = ZOMBIES.load(Ordering::Acquire);
    loop {
        unsafe { *(*t).next.get() = head };
        match ZOMBIES.compare_exchange_weak(head, t, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return,
            Err(now) => head = now,
        }
    }
}

/// Frees every ended, detached JIT thread that has left its CPU: its stacks, its table entry
/// and its control block. Called when a JIT thread is started, joined or detached, so zombies
/// never outnumber the threads that end between two such calls.
///
/// Cost: O(zombies); each one two reservation removals and its frames' return.
pub fn reap_zombies() {
    if !can_access_threads() {
        return;
    }
    let mut list = ZOMBIES.swap(core::ptr::null_mut(), Ordering::AcqRel);
    while !list.is_null() {
        let t = list;
        list = unsafe { *(*t).next.get() };
        if unsafe { (*t).is_finished() } {
            JIT_THREADS.lock().remove(unsafe { (*t).tid });
            drop(unsafe { Box::from_raw(t) });
        } else {
            push_zombie(t); // still on its way off its CPU: the next call frees it
        }
    }
}

/// Starts a thread of the resident JIT image on an OsJit core: `entry(arg)` on a demand-paged
/// stack with the image's thread-local block behind `FS_BASE` (see `Thread::new_jit`). Returns
/// its id, or `None` when memory or reservations ran out.
pub fn spawn_jit(entry: extern "C" fn(*mut u8), arg: *mut u8, stack_size: usize, tls: &ElfTlsInfo, canary: u64, detached: bool) -> Option<u64> {
    if !can_access_threads() {
        return None;
    }
    reap_zombies();
    let osjit = (0..percpu::cpu_count()).filter(|&c| is_osjit_online(c)).count() as u32;
    let nth = NEXT_SPAWN_CORE.fetch_add(1, Ordering::Relaxed) % osjit.max(1);
    let core = (0..percpu::cpu_count()).filter(|&c| is_osjit_online(c)).nth(nth as usize).unwrap_or(0);
    let tid = NEXT_TID.fetch_add(1, Ordering::Relaxed);
    let life = if detached { LIFE_DETACHED } else { LIFE_JOINABLE };
    let t = Box::into_raw(Thread::new_jit(tid, entry, arg, stack_size, tls, canary, life, core)?);
    if !JIT_THREADS.lock().insert(tid, t) {
        // SAFETY: nobody else has seen the thread, and it never ran.
        drop(unsafe { Box::from_raw(t) });
        return None;
    }
    enqueue(t);
    Some(tid)
}

/// The running thread's time on a CPU.
pub fn current_cpu_ns() -> u64 {
    let saved = CurrentArch::disable_irqs();
    let ns = unsafe { (*current_ptr()).clock.at(monotonic_ns()) };
    CurrentArch::restore_irqs(saved);
    ns
}

/// Records the live JIT threads with a tid above `after`, in tid order, and returns how many.
/// The table is locked for no longer than filling `out` takes. 0 when it cannot be locked here.
pub fn jit_thread_stats(after: u64, out: &mut [PalThreadStat]) -> usize {
    if !can_access_threads() {
        return 0;
    }
    let table = JIT_THREADS.lock();
    let now = monotonic_ns();
    let mut n = 0;
    for (slot, &(tid, ref thread)) in out.iter_mut().zip(&table.0[table.at(after.saturating_add(1))..]) {
        // A thread in the table is not freed while the lock is held.
        let t = unsafe { &*thread.0 };
        let core = t.last_core.load(Ordering::Relaxed);
        let on_cpu = t.on_cpu.load(Ordering::Acquire);
        *slot = PalThreadStat {
            tid,
            cpu_ns: t.clock.at(now),
            core_id: core,
            state: match t.state.load(Ordering::Acquire) {
                STATE_DEAD => PAL_THREAD_EXITING,
                STATE_BLOCKED => PAL_THREAD_BLOCKED,
                STATE_READY if !on_cpu => PAL_THREAD_RUNNABLE,
                _ => PAL_THREAD_RUNNING,
            },
            core_class: pal_core_class(cpu(core)),
            ..PalThreadStat::default()
        };
        if let Some(jit) = &t.jit {
            let (name, len) = *jit.name.lock();
            slot.set_name(&name[..len]);
        }
        n += 1;
    }
    n
}

/// `PAL_CORE_CLASS_*` of a core as it is used right now.
pub fn pal_core_class(c: &percpu::CpuLocal) -> u8 {
    if c.role() == CoreRole::HardRt {
        return PAL_CORE_CLASS_HARD_RT;
    }
    match CoreClass::from_u8(c.core_class.load(Ordering::Relaxed)) {
        Some(CoreClass::Big) => PAL_CORE_CLASS_BIG,
        Some(CoreClass::Little) => PAL_CORE_CLASS_LITTLE,
        _ => PAL_CORE_CLASS_UNKNOWN,
    }
}

/// Why a call that names a JIT thread by id did nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TidError {
    /// No such thread (it never was, or it was joined or freed).
    NoSuchThread,
    /// The thread is detached, or it is the caller itself.
    NotJoinable,
}

/// Waits for JIT thread `tid` to end, then frees it. A thread is joined once.
pub fn join_by_tid(tid: u64) -> Result<(), TidError> {
    if !can_access_threads() {
        return Err(TidError::NotJoinable);
    }
    reap_zombies();
    let saved = CurrentArch::disable_irqs();
    let me = current_ptr();
    CurrentArch::restore_irqs(saved);
    let t = {
        let mut table = JIT_THREADS.lock();
        let t = table.get(tid).ok_or(TidError::NoSuchThread)?;
        let life = unsafe { (*t).jit.as_ref().map_or(LIFE_DETACHED, |jit| jit.life.load(Ordering::Acquire)) };
        if t == me || life == LIFE_DETACHED || life == LIFE_ZOMBIE {
            return Err(TidError::NotJoinable);
        }
        // Out of the table: from here on the thread is this joiner's alone.
        table.remove(tid);
        t
    };
    let thread = unsafe { &*t };
    while thread.exited.load(Ordering::Acquire) == 0 {
        futex::futex_wait(&thread.exited, 0, None);
    }
    while !thread.is_finished() {
        yield_now();
        core::hint::spin_loop();
    }
    drop(unsafe { Box::from_raw(t) });
    Ok(())
}

/// Nobody will join JIT thread `tid`: it is freed when it ends (now, if it already has).
pub fn detach_by_tid(tid: u64) -> Result<(), TidError> {
    if !can_access_threads() {
        return Err(TidError::NotJoinable);
    }
    let ended = {
        let table = JIT_THREADS.lock();
        let t = table.get(tid).ok_or(TidError::NoSuchThread)?;
        let jit = unsafe { (*t).jit.as_ref() }.ok_or(TidError::NoSuchThread)?;
        match jit.life.compare_exchange(LIFE_JOINABLE, LIFE_DETACHED, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => None,
            Err(LIFE_ENDED) => {
                jit.life.store(LIFE_ZOMBIE, Ordering::Release);
                Some(t)
            }
            Err(_) => return Err(TidError::NotJoinable),
        }
    };
    if let Some(t) = ended {
        push_zombie(t);
    }
    reap_zombies();
    Ok(())
}

/// Asks for the image's fault hook to run on JIT thread `tid` with `FAULT_VEC_KICK`, as soon
/// as that thread is next interrupted in the image's code; a thread asleep on a futex through
/// the PAL is woken for it. The only interrupt this sends goes to the OsJit core the thread is
/// on: a Hard-RT core is never involved.
pub fn kick_by_tid(tid: u64) -> Result<(), TidError> {
    if !can_access_threads() {
        return Err(TidError::NotJoinable);
    }
    let table = JIT_THREADS.lock();
    let t = table.get(tid).ok_or(TidError::NoSuchThread)?;
    let thread = unsafe { &*t };
    let jit = thread.jit.as_ref().ok_or(TidError::NoSuchThread)?;
    // The PAL publishes wait_addr before take_kick(). If our swap follows
    // that swap we see its address, otherwise take_kick sees the kick.
    jit.kick_pending.swap(true, Ordering::AcqRel);
    let addr = jit.wait_addr.load(Ordering::Acquire);
    if addr != 0 {
        // Everyone asleep on that word wakes and looks again; futex users expect that.
        futex::futex_wake_addr(addr as usize, u32::MAX);
    } else if thread.on_cpu.load(Ordering::Acquire) {
        let core = thread.last_core.load(Ordering::Relaxed);
        if core != current_core() && is_osjit_online(core) {
            apic::send_ipi(core, VEC_RESCHEDULE);
        }
    }
    Ok(())
}

/// Takes the running JIT thread's pending kick, if it has one. Interrupts off.
pub(crate) fn take_kick() -> bool {
    let t = unsafe { &*current_ptr() };
    t.jit.as_ref().is_some_and(|jit| jit.kick_pending.swap(false, Ordering::AcqRel))
}

/// The running thread's id.
pub fn current_tid() -> u64 {
    let saved = CurrentArch::disable_irqs();
    let tid = unsafe { (*current_ptr()).tid };
    CurrentArch::restore_irqs(saved);
    tid
}

/// Runs `f` on the running thread's JIT state; `None` on a kernel thread. The thread cannot
/// end under its own feet, so no lock is needed.
pub fn with_current_jit<R>(f: impl FnOnce(&thread::JitThread) -> R) -> Option<R> {
    let saved = CurrentArch::disable_irqs();
    let t = current_ptr();
    CurrentArch::restore_irqs(saved);
    unsafe { (*t).jit.as_ref() }.map(f)
}

/// Runs `f` on JIT thread `tid` under the table's lock (keep it short); `None` if there is no
/// such thread.
pub fn with_jit_thread<R>(tid: u64, f: impl FnOnce(&thread::JitThread) -> R) -> Option<R> {
    if !can_access_threads() {
        return None;
    }
    let table = JIT_THREADS.lock();
    let t = table.get(tid)?;
    unsafe { (*t).jit.as_ref() }.map(f)
}

/// Names the running JIT thread (cut to `THREAD_NAME_MAX` bytes).
pub fn set_current_name(name: &[u8]) {
    with_current_jit(|jit| {
        let mut slot = jit.name.lock();
        let len = name.len().min(THREAD_NAME_MAX);
        slot.0[..len].copy_from_slice(&name[..len]);
        slot.1 = len;
    });
}
