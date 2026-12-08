//! The preemptive scheduler of the OsJit cores: one FIFO runqueue per core, a 4 ms tick, and
//! work stealing among OsJit cores only. A core a Hard-RT thread has claimed (`rt`: draining,
//! Hard-RT or a parked SMT sibling) has no runnable thread, is never a steal victim or a
//! wake-up target, and its idle thread hands it over to `rt` and takes it back.

pub mod futex;
pub mod mutex;
pub mod rt;
pub mod thread;

use crate::arch::x86_64::context::switch_context;
use crate::arch::x86_64::idt::VEC_RESCHEDULE;
use crate::arch::x86_64::percpu::{self, cpu, cpu_local};
#[cfg(feature = "selftest")]
use crate::arch::x86_64::rdmsr;
use crate::arch::x86_64::{apic, cli, halt_forever, sti, sti_hlt, watchdog, wrmsr, KLock, MSR_FS_BASE};
use crate::arch::CurrentArch;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::elf::ElfTlsInfo;
use makepad_os_core::hal::{Arch, CoreRole};
use makepad_os_core::rt::CpuRuntimeState;
use makepad_os_core::slab::MAX_CPUS;
use thread::{Thread, AFFINITY_ANY, LIFE_DETACHED, LIFE_ENDED, LIFE_JOINABLE, LIFE_ZOMBIE, STATE_BLOCKED, STATE_BLOCKING, STATE_DEAD, STATE_READY, STATE_RUNNING, THREAD_NAME_MAX};

/// An intrusive FIFO of ready threads.
struct RunQueue {
    head: *mut Thread,
    tail: *mut Thread,
    len: usize,
}

// The raw links are owned by the queue's lock.
unsafe impl Send for RunQueue {}

impl RunQueue {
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
}

static RUNQ: [KLock<RunQueue>; MAX_CPUS] = [const { KLock::new(RunQueue::new()) }; MAX_CPUS];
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
    c.online.load(Ordering::Acquire) && c.role() == CoreRole::OsJit && c.runtime_state() == CpuRuntimeState::OsJit
}

/// Pushes a ready thread on `preferred`'s runqueue, or, when a Hard-RT thread has claimed that
/// core, on another OsJit core's. The state is checked under the queue's lock, and `rt` sets it
/// before it drains the queue under the same lock, so no thread is left on a claimed core.
/// Returns the core whose queue took it.
fn push_ready(t: *mut Thread, preferred: u32) -> u32 {
    {
        let mut q = RUNQ[preferred as usize].lock();
        if is_osjit_online(preferred) || !cpu(preferred).online.load(Ordering::Acquire) {
            q.push(t);
            return preferred;
        }
    }
    let n = percpu::cpu_count();
    let start = NEXT_SPAWN_CORE.fetch_add(1, Ordering::Relaxed) % n.max(1);
    for core in (0..n).map(|i| (start + i) % n).filter(|&c| c != preferred) {
        let mut q = RUNQ[core as usize].lock();
        if is_osjit_online(core) {
            q.push(t);
            return core;
        }
    }
    // The boot core is never claimed.
    RUNQ[0].lock().push(t);
    0
}

/// Puts a ready thread on a runqueue (its pinned core, else the core it last ran on; another
/// OsJit core when that one is claimed) and tells that core.
fn enqueue(t: *mut Thread) {
    let thread = unsafe { &*t };
    let preferred = if thread.affinity != AFFINITY_ANY { thread.affinity } else { thread.last_core.load(Ordering::Relaxed) };
    let target = push_ready(t, preferred);
    if target != current_core() {
        apic::send_ipi(target, VEC_RESCHEDULE);
    }
}

/// Moves every queued thread of `core`, which a Hard-RT thread has claimed, to OsJit cores.
/// Called on `core` itself, by its idle thread, with interrupts off.
pub(crate) fn drain_runqueue(core: u32) {
    loop {
        let Some(t) = RUNQ[core as usize].lock().take(|_| true) else { return };
        let target = push_ready(t, core);
        apic::send_ipi(target, VEC_RESCHEDULE);
    }
}

/// The next thread for `core`: from its own queue, or (with `steal`) an unpinned one from
/// another OsJit core's queue. A thread still on a CPU elsewhere is left where it is: no core
/// ever waits for another core's context switch while holding its own.
fn take_next(core: u32, prev: *const Thread, steal: bool) -> Option<*mut Thread> {
    if cpu(core).runtime_state() != CpuRuntimeState::OsJit {
        return None; // claimed by a Hard-RT thread: only its idle thread runs here
    }
    let local = RUNQ[core as usize].lock().take(|t| !t.on_cpu.load(Ordering::Acquire) || core::ptr::eq(t, prev));
    if local.is_some() || !steal {
        return local;
    }
    (0..percpu::cpu_count())
        .filter(|&victim| victim != core && is_osjit_online(victim))
        .find_map(|victim| RUNQ[victim as usize].lock().take(|t| t.affinity == AFFINITY_ANY && !t.on_cpu.load(Ordering::Acquire)))
}

/// Picks what this core runs next and switches to it. Interrupts must be off.
///
/// What happens to the running thread depends on its state:
/// * `RUNNING` (preempted or yielding): stays ready at the back of this core's queue.
/// * `BLOCKING`: goes to sleep, unless a wake-up already cancelled that.
/// * `DEAD`: is left behind for its joiner.
pub fn schedule() {
    let core = percpu::core_id();
    let prev_ptr = CURRENT[core as usize].load(Ordering::Relaxed);
    let idle_ptr = IDLE[core as usize].load(Ordering::Relaxed);
    if prev_ptr.is_null() {
        return; // this core has no scheduler yet
    }
    let prev = unsafe { &*prev_ptr };
    let next_ptr = match prev.state.load(Ordering::Acquire) {
        STATE_BLOCKING => {
            if prev.state.compare_exchange(STATE_BLOCKING, STATE_BLOCKED, Ordering::AcqRel, Ordering::Acquire).is_err() {
                return; // woken before it slept
            }
            take_next(core, prev_ptr, true).unwrap_or(idle_ptr)
        }
        STATE_DEAD => take_next(core, prev_ptr, true).unwrap_or(idle_ptr),
        // A Hard-RT thread claimed this core: the running thread moves to an OsJit core and the
        // idle thread takes over, which hands the core to `rt`.
        _ if !prev.is_idle && cpu(core).runtime_state() != CpuRuntimeState::OsJit => {
            prev.state.store(STATE_READY, Ordering::Release);
            let target = push_ready(prev_ptr, core);
            apic::send_ipi(target, VEC_RESCHEDULE);
            idle_ptr
        }
        _ => {
            let Some(next) = take_next(core, prev_ptr, prev.is_idle) else { return };
            if !prev.is_idle {
                prev.state.store(STATE_READY, Ordering::Release);
                RUNQ[core as usize].lock().push(prev_ptr);
            }
            next
        }
    };
    let next = unsafe { &*next_ptr };
    if next_ptr == prev_ptr {
        // Put to sleep and woken again before this core found anything else to run.
        prev.state.store(STATE_RUNNING, Ordering::Release);
        return;
    }
    // The handshake with `switch_context`: a thread's registers are complete only once the core
    // it ran on has cleared `on_cpu`. `take_next` already skipped threads that still have it set.
    while next.on_cpu.load(Ordering::Acquire) {
        CurrentArch::pause();
    }
    next.on_cpu.store(true, Ordering::Relaxed);
    next.state.store(STATE_RUNNING, Ordering::Release);
    next.last_core.store(core, Ordering::Relaxed);
    CURRENT[core as usize].store(next_ptr, Ordering::Relaxed);
    cpu_local().current_tid.store(next.tid, Ordering::Relaxed);
    if !next.is_idle {
        THREAD_CORES.fetch_or(1 << core, Ordering::Relaxed);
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
}

/// Gives the CPU to another ready thread of this core, if there is one.
pub fn yield_now() {
    let saved = CurrentArch::disable_irqs();
    schedule();
    CurrentArch::restore_irqs(saved);
}

/// Sleeps until `wake`. The caller has set its state to `BLOCKING` and has interrupts off, so
/// no wake-up can fall between its decision to sleep and the switch.
pub(crate) fn park_current() {
    schedule();
}

/// Marks the running thread as about to sleep. Interrupts must be off.
pub(crate) fn prepare_to_block() -> *const Thread {
    let t = current_ptr();
    unsafe { (*t).state.store(STATE_BLOCKING, Ordering::Release) };
    t
}

/// Wakes a thread that is going to sleep or asleep; anything else is left alone.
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
    watchdog::check_from_tick();
    futex::expire_timeouts();
    retry_kicks();
    if cpu_local().preempt_count.load(Ordering::Relaxed) == 0 {
        schedule();
    }
}

/// Another core queued a thread here.
pub fn on_reschedule_ipi() {
    if cpu_local().preempt_count.load(Ordering::Relaxed) == 0 {
        schedule();
    }
}

/// What a core runs when it has nothing to run.
pub fn idle_loop() -> ! {
    let core = percpu::core_id();
    loop {
        if cpu(core).runtime_state() == CpuRuntimeState::OsJit {
            sti();
            crate::dev::console::try_drain_serial(256);
        }
        cli();
        if cpu(core).runtime_state() != CpuRuntimeState::OsJit {
            // Claimed by a Hard-RT thread: runs it, or parks, until it is given back.
            rt::run_claimed_core(core);
            continue;
        }
        schedule();
        if RUNQ[core as usize].lock().len != 0 {
            // A queued thread is still leaving another core: look again in a moment.
            sti();
            core::hint::spin_loop();
            continue;
        }
        sti_hlt();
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
    // A JIT thread nobody joins hands itself to the reaper; a joinable one waits for its joiner
    // (who may detach it later: `detach_by_tid` then hands it over).
    let zombie = t.jit.as_ref().is_some_and(|jit| jit.life.compare_exchange(LIFE_JOINABLE, LIFE_ENDED, Ordering::AcqRel, Ordering::Acquire).is_err());
    cli();
    t.state.store(STATE_DEAD, Ordering::Release);
    if zombie {
        if let Some(jit) = &t.jit {
            jit.life.store(LIFE_ZOMBIE, Ordering::Release);
        }
        push_zombie(t_ptr);
    }
    schedule();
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
/// thread is never used after it is freed. Lock order: this lock, then a runqueue's.
static JIT_THREADS: KLock<BTreeMap<u64, ThreadRef>> = KLock::new(BTreeMap::new());
/// Ended, detached JIT threads waiting to be freed: a lock-free stack through `Thread::next`.
static ZOMBIES: AtomicPtr<Thread> = AtomicPtr::new(core::ptr::null_mut());
/// JIT threads whose kick has not reached them yet; the tick looks at the table only while
/// this is non-zero.
static KICKS_PENDING: AtomicU32 = AtomicU32::new(0);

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
    let mut list = ZOMBIES.swap(core::ptr::null_mut(), Ordering::AcqRel);
    while !list.is_null() {
        let t = list;
        list = unsafe { *(*t).next.get() };
        if unsafe { (*t).is_finished() } {
            JIT_THREADS.lock().remove(&unsafe { (*t).tid });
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
    reap_zombies();
    let osjit = (0..percpu::cpu_count()).filter(|&c| is_osjit_online(c)).count() as u32;
    let nth = NEXT_SPAWN_CORE.fetch_add(1, Ordering::Relaxed) % osjit.max(1);
    let core = (0..percpu::cpu_count()).filter(|&c| is_osjit_online(c)).nth(nth as usize).unwrap_or(0);
    let tid = NEXT_TID.fetch_add(1, Ordering::Relaxed);
    let life = if detached { LIFE_DETACHED } else { LIFE_JOINABLE };
    let t = Box::into_raw(Thread::new_jit(tid, entry, arg, stack_size, tls, canary, life, core)?);
    JIT_THREADS.lock().insert(tid, ThreadRef(t));
    enqueue(t);
    Some(tid)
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
    reap_zombies();
    let saved = CurrentArch::disable_irqs();
    let me = current_ptr();
    CurrentArch::restore_irqs(saved);
    let t = {
        let mut table = JIT_THREADS.lock();
        let t = table.get(&tid).map(|r| r.0).ok_or(TidError::NoSuchThread)?;
        let life = unsafe { (*t).jit.as_ref().map_or(LIFE_DETACHED, |jit| jit.life.load(Ordering::Acquire)) };
        if t == me || life == LIFE_DETACHED || life == LIFE_ZOMBIE {
            return Err(TidError::NotJoinable);
        }
        // Out of the table: from here on the thread is this joiner's alone.
        table.remove(&tid);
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
    let ended = {
        let table = JIT_THREADS.lock();
        let t = table.get(&tid).map(|r| r.0).ok_or(TidError::NoSuchThread)?;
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
    let table = JIT_THREADS.lock();
    let t = table.get(&tid).map(|r| r.0).ok_or(TidError::NoSuchThread)?;
    let thread = unsafe { &*t };
    let jit = thread.jit.as_ref().ok_or(TidError::NoSuchThread)?;
    if !jit.kick_pending.swap(true, Ordering::AcqRel) {
        KICKS_PENDING.fetch_add(1, Ordering::AcqRel);
    }
    deliver_kick(thread);
    Ok(())
}

/// Nudges a thread with a pending kick towards its hook: out of its futex sleep, or off to
/// the interrupt path of the core it runs on.
fn deliver_kick(thread: &Thread) {
    let Some(jit) = &thread.jit else { return };
    let addr = jit.wait_addr.load(Ordering::Acquire);
    if addr != 0 {
        // Everyone asleep on that word wakes and looks again; futex users expect that.
        futex::futex_wake_addr(addr as usize, u32::MAX);
    } else if thread.on_cpu.load(Ordering::Acquire) {
        let core = thread.last_core.load(Ordering::Relaxed);
        if core != percpu::core_id() && is_osjit_online(core) {
            apic::send_ipi(core, VEC_RESCHEDULE);
        }
    }
}

/// From the timer tick: a kick that found its thread between deciding to sleep and sleeping
/// is delivered again. Nothing is looked at while no kick is pending.
fn retry_kicks() {
    if KICKS_PENDING.load(Ordering::Acquire) == 0 {
        return;
    }
    let Some(table) = JIT_THREADS.try_lock() else { return };
    for r in table.values() {
        let thread = unsafe { &*r.0 };
        if thread.jit.as_ref().is_some_and(|jit| jit.kick_pending.load(Ordering::Acquire) && jit.wait_addr.load(Ordering::Acquire) != 0) {
            deliver_kick(thread);
        }
    }
}

/// Takes the running JIT thread's pending kick, if it has one. Interrupts off.
pub(crate) fn take_kick() -> bool {
    let t = unsafe { &*current_ptr() };
    let taken = t.jit.as_ref().is_some_and(|jit| jit.kick_pending.swap(false, Ordering::AcqRel));
    if taken {
        KICKS_PENDING.fetch_sub(1, Ordering::AcqRel);
    }
    taken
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
    let table = JIT_THREADS.lock();
    let t = table.get(&tid)?.0;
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
