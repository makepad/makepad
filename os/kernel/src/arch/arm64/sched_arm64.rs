//! Each CPU dispatches from its permanent boot stack. A thread stays owned by the
//! outgoing CPU until switch_context has saved its last register. A concurrent wake
//! changes its state under the same lock but cannot enqueue a still-running stack.
use super::{context::{self, CpuContext}, core_index, irq, pal_arm64::StackMapping, psci, timer, Arm64, RacyCell, MAX_CPUS};
use core::ops::Bound;
use makepad_os_usb_class::telemetry::CoreAccount;
use alloc::{sync::Arc, boxed::Box, collections::{BTreeMap, BTreeSet, VecDeque}, vec::Vec};
use core::{arch::asm, cell::UnsafeCell, ptr, sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, Ordering}};
use makepad_os_core::{
    arm64::{CoreSnap, effective_prio, may_steal_to_core, pick_os_core_v2},
    abi::*, elf::ElfTlsInfo, hal::{Arch, CoreRole, IrqController},
    rt::{CoreClass, SmtPolicy, RT_CORE_AUTO, RT_STACK_DEFAULT},
    lockdep::{CpuLockObservation, LockWait},
    sync::{rank, RankedIrqSpinLock, LOCK_FLAG_RT_SAFE},
};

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
const _: () = assert!(EFAULT == super::vectors::uaccess::EFAULT);
/// `futex_wait_user`'s bound on re-reading a word that faulted under `SCHED`.
const MAX_UACCESS_RETRIES: usize = 8;
static NEXT_TID: AtomicU64 = AtomicU64::new(1);
// Kernel threads do not consume the resident image's initial tid.
static NEXT_KERNEL: AtomicU64 = AtomicU64::new(1 << 62);
static IDLE: [RacyCell<CpuContext>; MAX_CPUS] = [const { RacyCell::new(CpuContext::EMPTY) }; MAX_CPUS];
static CURRENT: [AtomicPtr<Thread>; MAX_CPUS] = [const { AtomicPtr::new(ptr::null_mut()) }; MAX_CPUS];
static NEED_RESCHED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static VOLUNTARY_YIELD: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static NEXT_DEADLINE_NS: AtomicU64 = AtomicU64::new(u64::MAX);
static SLICE_TID: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static SLICE_START_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static READY: AtomicBool = AtomicBool::new(false);
static ALLOW_BIG_OS: AtomicBool = AtomicBool::new(false);
static RT_JOB: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static RT_EXPIRES: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// Telemetry: each core's busy and idle time, the thread on it (0: none) and whether that
/// thread is Hard-RT. Written by the core's dispatcher only.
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
    #[cfg(not(feature = "board-apple"))]
    defer_preemption: AtomicBool,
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
        let stop = Box::new(AtomicU8::new(0));
        let (stack, guest_fault_stack, tls, tp, id) = match user {
            Some((info, size)) => {
                let stack = StackMapping::new(size, rt)?;
                let guest_fault_stack = if rt { None } else { Some(StackMapping::new(JIT_FAULT_STACK, true)?) };
                let (tls, tp, id) = tls_block(info, &stack, if rt { &*stop as *const _ as u64 } else { 0 })?;
                (Some(stack), guest_fault_stack, tls, tp, id)
            }
            None => (None, None, Vec::new(), 0, NEXT_KERNEL.fetch_add(1, Ordering::Relaxed)),
        };
        Some(Box::new(Self { ctx: UnsafeCell::new(context::init_context(top, trampoline, tp)),
            held_mutex_mask: AtomicU64::new(0),
            lock_wait: LockWait::new(),
            id, entry, arg, stack, _kernel_stack: kernel_stack, guest_fault_stack, _tls: tls, stop, kick: AtomicBool::new(false), rt_faulted: AtomicBool::new(false), rt, budget_ns,
            prio: AtomicU8::new(SCHED_CLASS_NORMAL as u8), core_pref: AtomicU8::new(CORE_PREF_ANY as u8),
            #[cfg(not(feature = "board-apple"))]
            last_user_elr: AtomicU64::new(0),
            #[cfg(not(feature = "board-apple"))]
            defer_preemption: AtomicBool::new(false),
            cpu_ns: AtomicU64::new(0), run_start_ns: AtomicU64::new(0) }))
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

struct Record {
    thread: Box<Thread>,
    pinned: Option<usize>,
    owner: Option<usize>,
    last_core: Option<usize>,
    state: State,
    ready_since_ns: u64,
    yielded: bool,
    detached: bool,
    joining: bool,
    deadline: Option<u64>,
    result: i32,
    name: [u8; NAME_BYTES],
    name_len: usize,
    slab_quota: usize,
    done: Arc<AtomicU32>,
}

struct Scheduler {
    threads: BTreeMap<u64, Record>,
    run: [VecDeque<u64>; MAX_CPUS],
    futex: [VecDeque<u64>; BUCKETS],
    timers: BTreeSet<(u64, u64)>,
}

// RT exit and fault paths update existing records. Normal dispatch can grow the queues.
static SCHED: RankedIrqSpinLock<Scheduler, Arm64, { rank::RUNQ }, LOCK_FLAG_RT_SAFE> = RankedIrqSpinLock::new(Scheduler {
    threads: BTreeMap::new(), run: [const { VecDeque::new() }; MAX_CPUS],
    futex: [const { VecDeque::new() }; BUCKETS], timers: BTreeSet::new(),
});

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "DSB and SEV"))]
fn event() { unsafe { asm!("dsb ishst", "sev", options(nostack)) }; }
fn wait_event() { unsafe { asm!("wfe", options(nostack)) }; }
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
        event();
    }
}

fn os_core(c: usize) -> bool {
    c < MAX_CPUS
        && psci::CPUS[c].online.load(Ordering::Acquire)
        && (matches!(psci::role(c), CoreRole::OsJit)
            || (ALLOW_BIG_OS.load(Ordering::Relaxed) && RT_JOB[c].load(Ordering::Relaxed) == 0))
}

fn is_big_core(c: usize) -> bool { psci::is_big(c) }

pub fn next_deadline_ns() -> u64 { NEXT_DEADLINE_NS.load(Ordering::Acquire) }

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

fn core_timer_deadline(c: usize, now: u64) -> u64 {
    let active = !CURRENT[c].load(Ordering::Acquire).is_null();
    let slice_end = SLICE_START_NS[c].load(Ordering::Acquire).saturating_add(timer::tick_ns());
    let local_cap = if active && slice_end > now { slice_end } else { u64::MAX };
    next_deadline_ns().min(local_cap)
}

impl Scheduler {
    fn refresh_next_deadline(&self) {
        NEXT_DEADLINE_NS.store(self.timers.first().map_or(u64::MAX, |&(end, _)| end), Ordering::Release);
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
            let p = self.threads[id].thread.prio.load(Ordering::Acquire);
            top_prio = top_prio.min(p);
            higher_or_eq_load += usize::from(p <= cand_prio);
        }
        CoreSnap { index: c, big: is_big_core(c), runnable: self.run[c].len() + usize::from(cur.is_some()),
            top_prio, higher_or_eq_load }
    }

    fn should_migrate(&self, c: usize, prio: u8, pref: u8) -> bool {
        if is_big_core(c) {
            pref == CORE_PREF_LITTLE_ONLY as u8 || (pref == CORE_PREF_ANY as u8 && prio >= SCHED_CLASS_BACKGROUND as u8)
        } else {
            pref == CORE_PREF_PREFER_BIG as u8 && (0..MAX_CPUS).any(|b|
                os_core(b) && is_big_core(b) && self.core_snap(b, prio).top_prio > prio)
        }
    }

    fn enqueue(&mut self, id: u64, preferred: Option<usize>) {
        let rec = &self.threads[&id];
        debug_assert!(rec.owner.is_none() && rec.state == State::Ready && !rec.thread.rt);
        let prio = rec.thread.prio.load(Ordering::Acquire);
        let pref = rec.thread.core_pref.load(Ordering::Acquire);
        #[cfg(feature = "board-apple")]
        let is_guest = rec.thread.stack.is_some();
        let c = rec.pinned.or(preferred).unwrap_or_else(|| {
            let cores = (0..MAX_CPUS).filter(|&c| os_core(c)).map(|c| self.core_snap(c, prio));
            pick_os_core_v2(cores, prio, pref).unwrap_or(0)
        });
        self.threads.get_mut(&id).unwrap().ready_since_ns = timer::monotonic_ns();
        self.run[c].push_back(id);
        #[cfg(feature = "board-apple")]
        if is_guest || c != 0 {
            super::apple_cpu_dvfs::mark_core_runnable(c);
        }
        let running = self.running_prio(c);
        let preempt = running.is_some_and(|p| p > prio);
        if preempt { NEED_RESCHED[c].store(true, Ordering::Release); }
        if c != core_index() && (running.is_none() || preempt) {
            send_ipi(c, irq::SGI_RESCHED);
            event();
        }
    }

    fn take(&mut self, c: usize) -> Option<u64> {
        let now = timer::monotonic_ns();
        if let Some((pos, _)) = self.run[c].iter().enumerate().min_by_key(|&(_, id)| {
            let r = &self.threads[id];
            let eff = effective_prio(r.thread.prio.load(Ordering::Acquire), now.saturating_sub(r.ready_since_ns));
            (r.yielded, eff)
        }) {
            let id = self.run[c].remove(pos).unwrap();
            self.threads.get_mut(&id).unwrap().yielded = false;
            return Some(id);
        }
        let thief_big = is_big_core(c);
        let mut best = None;
        let mut best_prio = u8::MAX;
        for other in (0..MAX_CPUS).filter(|&other| other != c && os_core(other)) {
            let donor_big = is_big_core(other);
            let mut loads = [None; SCHED_CLASS_IDLE as usize + 1];
            for (pos, id) in self.run[other].iter().enumerate() {
                let r = &self.threads[id];
                let prio = r.thread.prio.load(Ordering::Acquire);
                let eff = effective_prio(prio, now.saturating_sub(r.ready_since_ns));
                if r.pinned.is_some() || eff >= best_prio { continue; }
                let pref = r.thread.core_pref.load(Ordering::Acquire);
                // Only little thieves taking a big-preferring thread need the donor load.
                let load = if !thief_big && donor_big && pref == CORE_PREF_PREFER_BIG as u8 {
                    *loads[prio as usize].get_or_insert_with(|| self.core_snap(other, prio).higher_or_eq_load)
                } else { 0 };
                if may_steal_to_core(thief_big, donor_big, load, prio, pref) {
                    best = Some((other, pos));
                    best_prio = eff;
                }
            }
        }
        let (other, pos) = best?;
        let id = self.run[other].remove(pos).unwrap();
        self.threads.get_mut(&id).unwrap().yielded = false;
        Some(id)
    }

    fn insert(&mut self, thread: Box<Thread>, pinned: Option<usize>, detached: bool) -> u64 {
        let id = thread.id;
        self.threads.insert(id, Record { thread, pinned, owner: None, last_core: None, state: State::Ready,
            ready_since_ns: 0, yielded: false,
            detached, joining: false, deadline: None, result: 0, name: [0; NAME_BYTES], name_len: 0, slab_quota: 0,
            done: Arc::new(AtomicU32::new(0)) });
        id
    }

    fn wake(&mut self, id: u64, result: i32) {
        let Some(rec) = self.threads.get_mut(&id) else { return };
        let State::Futex(key) = rec.state else { return };
        self.futex[bucket(key)].retain(|&t| t != id);
        let deadline = rec.deadline.take();
        rec.result = result;
        rec.yielded = false;
        rec.state = State::Ready;
        let enqueue = rec.owner.is_none();
        if let Some(end) = deadline {
            self.timers.remove(&(end, id));
            self.refresh_next_deadline();
        }
        if enqueue { self.enqueue(id, None); }
    }

    fn wake_key(&mut self, key: usize, count: u32) -> u32 {
        let mut n = 0;
        while n < count {
            let Some(&id) = self.futex[bucket(key)].iter().find(|id| self.threads[id].state == State::Futex(key)) else { break };
            self.wake(id, 0);
            n += 1;
        }
        n
    }

    fn expire(&mut self) {
        // Each take clears the engine bit it returns; only a fresh interrupt sets it again.
        #[cfg(feature = "board-apple")]
        while let Some(key) = super::apple_aic::media::take_wake() {
            self.wake_key(key, 1);
        }
        let now = timer::monotonic_ns();
        while let Some(&(end, id)) = self.timers.first() {
            if end > now { break; }
            self.wake(id, ETIMEDOUT);
        }
    }
}

pub fn init_bsp() { READY.store(true, Ordering::Release); }

/// The first online OS/JIT core other than core 0, for kernel threads whose bring-up can stall
/// the bus or block for seconds (USB, HDMI): core 0 keeps the Ethernet maintenance responder.
#[cfg(not(feature = "board-apple"))]
pub fn off_boot_core() -> Option<usize> {
    (1..MAX_CPUS).find(|&c| os_core(c) && psci::role(c) == CoreRole::OsJit)
}

pub fn spawn_kernel_thread(entry: Entry, arg: *mut u8, pinned_core: Option<usize>) -> Option<u64> {
    if pinned_core.is_some_and(|c| !os_core(c)) { return None; }
    let t = Thread::new(entry, arg as usize, None, false, 0)?;
    let mut s = SCHED.lock();
    let id = s.insert(t, pinned_core, true);
    s.enqueue(id, None);
    Some(id)
}

pub fn spawn_jit_thread(entry: Entry, arg: *mut u8, size: usize, detached: bool, tls: &ElfTlsInfo) -> Option<u64> {
    spawn_jit_before_publish(entry, arg, size, detached, tls, || {})
}

pub(super) fn spawn_jit_before_publish(entry: Entry, arg: *mut u8, size: usize, detached: bool, tls: &ElfTlsInfo, publish: impl FnOnce()) -> Option<u64> {
    let size = if size == 0 { JIT_STACK_DEFAULT } else { size.clamp(JIT_STACK_MIN, JIT_STACK_MAX) };
    let t = Thread::new(entry, arg as usize, Some((tls, size)), false, 0)?;
    publish();
    let mut s = SCHED.lock();
    let id = s.insert(t, None, detached);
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
    let migrate = {
        let s = SCHED.lock();
        let Some(t) = (unsafe { local().as_ref() }) else { return EINVAL };
        if t.rt { return EINVAL; }
        t.prio.store(class as u8, Ordering::Release);
        t.core_pref.store(core_pref as u8, Ordering::Release);
        s.should_migrate(core_index(), class as u8, core_pref as u8)
    };
    if migrate { yield_now(); }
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

/// A safe point between device polls. Guest calls into the upper half cannot
/// switch stacks directly in after_irq. Honour a pending timer or wake here.
pub fn yield_if_requested() {
    let requested = &NEED_RESCHED[core_index()];
    if requested.load(Ordering::Relaxed) && requested.swap(false, Ordering::Relaxed) {
        yield_now();
        #[cfg(not(feature = "board-apple"))]
        super::boot_prof::finish_deferred_dump();
    }
}

#[cfg_attr(relax, makepad::irq_context)]
pub fn request_resched() { NEED_RESCHED[core_index()].store(true, Ordering::Relaxed); }

/// Keep IRQs running, but defer the switch back to the dispatcher (which takes SCHED)
/// until a bounded emergency reply is enqueued. The pending reschedule stays set.
#[cfg(not(feature = "board-apple"))]
pub(super) fn defer_preemption() -> impl Drop {
    struct Restore(bool, core::marker::PhantomData<*const ()>);
    fn set(value: bool) -> bool {
        with_current(|t| t.is_some_and(|t| t.defer_preemption.swap(value, Ordering::Relaxed)))
    }
    impl Drop for Restore {
        fn drop(&mut self) { set(self.0); }
    }
    Restore(set(true), core::marker::PhantomData)
}

// The AIC calls after_irq only for handled FIQs. Defer the switch until its callback
// has returned and the vector has dropped the CPU-local IRQ depth guard.
#[cfg(feature = "board-apple")]
static FIQ_HANDLED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

#[cfg(feature = "board-apple")]
#[cfg_attr(relax, makepad::irq_context)]
pub fn after_irq(_frame: &mut super::vectors::TrapFrame) {
    FIQ_HANDLED[core_index()].store(true, Ordering::Relaxed);
}

#[cfg(feature = "board-apple")]
#[cfg_attr(relax, makepad::irq_context)]
pub(super) fn finish_fiq(frame: &mut super::vectors::TrapFrame) {
    // Both IRQ classes remain masked from vector entry to this handoff.
    let handled = &FIQ_HANDLED[core_index()];
    if handled.load(Ordering::Relaxed) {
        handled.store(false, Ordering::Relaxed);
        dispatch_after_irq(frame);
    }
}

#[cfg_attr(relax, makepad::irq_context)]
pub(super) fn dispatch_after_irq(frame: &mut super::vectors::TrapFrame) {
    if !READY.load(Ordering::Acquire) { return; }
    let t = local();
    let Some(thread) = (unsafe { t.as_ref() }) else {
        // An idle CPU takes interrupts only outside every lock.
        psci::park_if_requested();
        return;
    };
    #[cfg(not(feature = "board-apple"))]
    if frame.elr >> 48 == 0 {
        thread.last_user_elr.store(frame.elr, Ordering::Relaxed);
    } else if thread.defer_preemption.load(Ordering::Relaxed) {
        return;
    }
    if thread.stack.is_some() && frame.elr >> 48 != 0 {
        let c = core_index();
        if os_core(c) && timer::monotonic_ns() >= next_deadline_ns() {
            for other in 1..MAX_CPUS {
                if other != c && os_core(other) { send_ipi(other, irq::SGI_RESCHED); }
            }
            event();
        }
        return;
    }
    psci::park_if_requested();
    if thread_is_rt() != 0 {
        let exp = RT_EXPIRES[core_index()].load(Ordering::Acquire);
        if exp != 0 && exp <= timer::monotonic_ns() {
            stop_faulted_rt();
        }
        return;
    }
    if unsafe { (*t).kick.swap(false, Ordering::AcqRel) } {
        super::pal_arm64::deliver_kick(frame);
    }
    if NEED_RESCHED[core_index()].swap(false, Ordering::Relaxed) { switch_out(); }
}

/// Called on the committed exception stack with IRQs masked. A fault in RT
/// code ends that job; the A53 maintenance service keeps running.
pub(super) fn stop_faulted_rt() -> ! {
    let t = unsafe { &*local() };
    t.rt_faulted.store(true, Ordering::Release);
    SCHED.lock().threads.get_mut(&t.id).unwrap().state = State::Exiting;
    RT_EXPIRES[core_index()].store(0, Ordering::Release);
    switch_out();
    unreachable!()
}

extern "C" fn trampoline() -> ! {
    let t = unsafe { &*local() };
    rt_kick_watchdog();
    Arm64::enable_irqs();
    if let Some(stack) = &t.stack {
        unsafe { context::arm64_call_on_stack(t.entry, t.arg as *mut u8, stack.hi()) };
    } else {
        (t.entry)(t.arg as *mut u8);
    }
    Arm64::disable_irqs();
    if t.rt { RT_EXPIRES[core_index()].store(0, Ordering::Release); }
    SCHED.lock().threads.get_mut(&t.id).unwrap().state = State::Exiting;
    switch_out();
    unreachable!()
}

fn run(c: usize, id: u64) {
    let mut s = SCHED.lock();
    let r = s.threads.get_mut(&id).unwrap();
    r.owner = Some(c);
    r.last_core = Some(c);
    r.state = State::Running;
    let t = ptr::from_ref(&*r.thread).cast_mut();
    let now = timer::monotonic_ns();
    let is_rt = r.thread.rt;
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
    if !is_rt {
        begin_slice(c, id, now);
        timer::rearm_for_deadline(core_timer_deadline(c, now));
    }
    if let Some(st) = Arm64::lock_state() {
        st.swap_mutex_mask(unsafe { (*t).held_mutex_mask.load(Ordering::Relaxed) });
    }
    CORE_TID[c].store(id, Ordering::Relaxed);
    CORE_RT[c].store(is_rt, Ordering::Relaxed);
    CORE_ACCOUNT[c].switch(now, false);
    unsafe { context::arm64_switch_context(IDLE[c].get(), (*t).ctx.get()) };
    if let Some(st) = Arm64::lock_state() {
        unsafe { (*t).held_mutex_mask.store(st.swap_mutex_mask(0), Ordering::Relaxed) };
    }
    let voluntary = VOLUNTARY_YIELD[c].swap(false, Ordering::Relaxed);
    // Back on the permanent stack. Only now may another CPU resume or free t.
    let mut s = SCHED.lock();
    let r = s.threads.get_mut(&id).unwrap();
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
            r.yielded = voluntary;
            r.state = State::Ready;
            let prio = r.thread.prio.load(Ordering::Acquire);
            let pref = r.thread.core_pref.load(Ordering::Acquire);
            let migrate = r.pinned.is_none() && s.should_migrate(c, prio, pref);
            s.enqueue(id, (!migrate).then_some(c));
        }
        State::Exiting => {
            r.state = State::Done;
            let key = &*r.done as *const _ as usize;
            r.done.store(if r.thread.rt_faulted.load(Ordering::Acquire) { 2 } else { 1 }, Ordering::Release);
            let detached = r.detached;
            s.wake_key(key, u32::MAX);
            if detached {
                dead = s.threads.remove(&id);
            }
        }
        State::Futex(_) => {}
        State::Done => unreachable!(),
    }
    if !is_rt && done >= next_deadline_ns() { s.expire(); }
    drop(s);
    drop(dead);
}

pub fn idle_loop() -> ! {
    let c = core_index();
    CORE_ACCOUNT[c].begin(timer::monotonic_ns());
    loop {
        super::uart8250::try_drain(256);
        psci::park_if_requested();
        let flags = Arm64::disable_irqs();
        let mut s = SCHED.lock();
        s.expire();
        let next = s.take(c);
        drop(s);
        if let Some(id) = next { run(c, id); } else {
            clear_slice(c);
            #[cfg(feature = "board-apple")]
            super::apple_cpu_dvfs::note_core_idle(c, timer::monotonic_ns());
            timer::rearm_for_deadline(next_deadline_ns());
        }
        Arm64::restore_irqs(flags);
        if next.is_none() { wait_event(); }
    }
}

fn bucket(addr: usize) -> usize { ((addr >> 2) ^ (addr >> 12)) % BUCKETS }

pub extern "C" fn futex_wait(addr: *const u32, expected: u32, timeout_ns: i64) -> i32 {
    if addr.is_null() || !addr.is_aligned() || thread_is_rt() != 0 { return EINVAL; }
    let id = thread_current();
    let mut s = SCHED.lock();
    if id == 0 { return EINVAL; }
    if unsafe { (*addr.cast::<AtomicU32>()).load(Ordering::Acquire) } != expected { return EAGAIN; }
    if timeout_ns == 0 { return ETIMEDOUT; }
    let r = s.threads.get_mut(&id).unwrap();
    if r.thread.kick.swap(false, Ordering::AcqRel) { return EINTR; }
    let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    r.state = State::Futex(addr as usize);
    r.deadline = end;
    s.futex[bucket(addr as usize)].push_back(id);
    if let Some(end) = end {
        s.timers.insert((end, id));
        s.refresh_next_deadline();
    }
    let flags = s.unlock_keep_irqs_off();
    if let Some(end) = end { timer::rearm_for_deadline(end.min(next_deadline_ns())); }
    switch_out();
    Arm64::restore_irqs(flags);
    let s = SCHED.lock();
    let r = &s.threads[&id];
    let res = r.result;
    if res == EINTR { r.thread.kick.store(false, Ordering::Release); }
    res
}

pub extern "C" fn futex_wake(addr: *const u32, count: u32) -> u32 {
    if addr.is_null() || !addr.is_aligned() { return 0; }
    SCHED.lock().wake_key(addr as usize, count)
}

/// The guest's `futex_wait`: `futex_wait` on an untrusted lower-half word. The word is read
/// with demand paging before `SCHED` and re-read under it with a no-demand guarded load, so a
/// fault never pages in, panics or reaches `fatal_frame` while `SCHED` is held.
pub extern "C" fn futex_wait_user(addr: *const u32, expected: u32, timeout_ns: i64) -> i32 {
    if addr.is_null() || !addr.is_aligned() || thread_is_rt() != 0 { return EINVAL; }
    if !(addr as u64).checked_add(4).is_some_and(|end| end <= super::vectors::uaccess::VA_LOW_END) { return EFAULT; }
    let id = thread_current();
    if id == 0 { return EINVAL; }
    let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    for _ in 0..MAX_UACCESS_RETRIES {
        // Outside SCHED, IRQs on: a demand-paged word comes in here.
        let cur = match unsafe { super::vectors::uaccess::try_read_user_u32(addr as usize, true) } {
            Ok(v) => v,
            Err(e) => return e,
        };
        if cur != expected { return EAGAIN; }
        let mut s = SCHED.lock();
        match unsafe { super::vectors::uaccess::try_read_user_u32(addr as usize, false) } {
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
        let r = s.threads.get_mut(&id).unwrap();
        if r.thread.kick.swap(false, Ordering::AcqRel) { return EINTR; }
        r.state = State::Futex(addr as usize);
        r.deadline = end;
        s.futex[bucket(addr as usize)].push_back(id);
        if let Some(end) = end {
            s.timers.insert((end, id));
            s.refresh_next_deadline();
        }
        let flags = s.unlock_keep_irqs_off();
        if let Some(end) = end { timer::rearm_for_deadline(end.min(next_deadline_ns())); }
        switch_out();
        Arm64::restore_irqs(flags);
        let s = SCHED.lock();
        let r = &s.threads[&id];
        let res = r.result;
        if res == EINTR { r.thread.kick.store(false, Ordering::Release); }
        return res;
    }
    // Every re-read under SCHED faulted: bounded, the caller sees a spurious wake.
    EAGAIN
}

/// The guest's `futex_wake`: never wakes a key outside the lower half (a kernel futex).
pub extern "C" fn futex_wake_user(addr: *const u32, count: u32) -> u32 {
    if addr.is_null()
        || !addr.is_aligned()
        || (addr as u64).checked_add(4).is_none_or(|end| end > super::vectors::uaccess::VA_LOW_END)
    {
        return 0;
    }
    SCHED.lock().wake_key(addr as usize, count)
}

pub extern "C" fn thread_kick(id: u64) -> i32 {
    let mut s = SCHED.lock();
    let Some(r) = s.threads.get(&id) else { return ESRCH };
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
    if let Some(r) = SCHED.lock().threads.get_mut(&thread_current()) {
        r.name = name;
        r.name_len = n;
    }
}

pub extern "C" fn thread_get_name(id: u64, out: *mut u8, cap: usize) -> usize {
    let (name, len) = {
        let s = SCHED.lock();
        let Some(r) = s.threads.get(&id) else { return 0 };
        (r.name, r.name_len)
    };
    if !out.is_null() { unsafe { ptr::copy_nonoverlapping(name.as_ptr(), out, cap.min(len)) }; }
    len
}

pub extern "C" fn thread_join(id: u64) -> i32 {
    if thread_is_rt() != 0 || id == thread_current() { return EINVAL; }
    let word = {
        let mut s = SCHED.lock();
        let Some(r) = s.threads.get_mut(&id) else { return ESRCH };
        if r.thread.rt || r.detached || r.joining { return EINVAL; }
        r.joining = true;
        &*r.done as *const AtomicU32 as *const u32
    };
    while unsafe { (*word.cast::<AtomicU32>()).load(Ordering::Acquire) } == 0 {
        if futex_wait(word, 0, -1) == EINTR {
            SCHED.lock().threads.get_mut(&id).unwrap().joining = false;
            return EINTR;
        }
    }
    let dead = SCHED.lock().threads.remove(&id);
    drop(dead);
    0
}

pub extern "C" fn thread_detach(id: u64) -> i32 {
    let mut s = SCHED.lock();
    let Some(r) = s.threads.get_mut(&id) else { return ESRCH };
    if r.thread.rt || r.detached || r.joining { return EINVAL; }
    r.detached = true;
    if r.state == State::Done {
        let dead = s.threads.remove(&id);
        drop(s);
        drop(dead);
    }
    0
}

pub fn spawn_rt(cfg: &RtThreadConfig, entry: Entry, arg: *mut u8, tls: &ElfTlsInfo) -> Option<u64> {
    let (policy, class) = cfg.validate().ok()?;
    // The A72s are separate physical cores with no SMT siblings.
    if thread_is_rt() != 0 || policy == SmtPolicy::PairCoRun || class == CoreClass::Little {
        return None;
    }
    let bytes = if cfg.stack_bytes == 0 { RT_STACK_DEFAULT } else { cfg.stack_bytes };
    let t = Thread::new(entry, arg as usize, Some((tls, bytes)), true, cfg.deadline_ns)?;
    let mut s = SCHED.lock();
    let quota: usize = s.threads.values().map(|r| r.slab_quota).sum();
    if cfg.rt_slab_bytes > super::pal_arm64::rt_slab_capacity().saturating_sub(quota) { return None; }
    let c = (1..MAX_CPUS).find(|&c| psci::CPUS[c].online.load(Ordering::Acquire)
        && psci::role(c) == CoreRole::HardRt && (cfg.core_hint == RT_CORE_AUTO || cfg.core_hint as usize == c)
        && !s.threads.values().any(|r| r.thread.rt && r.pinned == Some(c)))?;
    let id = s.insert(t, Some(c), false);
    s.threads.get_mut(&id).unwrap().slab_quota = cfg.rt_slab_bytes;
    RT_JOB[c].store(id, Ordering::Release);
    event();
    Some(id)
}

pub fn rt_worker_loop(c: usize) -> ! {
    CORE_ACCOUNT[c].begin(timer::monotonic_ns());
    loop {
        psci::park_if_requested();
        let id = RT_JOB[c].swap(0, Ordering::AcqRel);
        if id != 0 {
            let flags = Arm64::disable_irqs();
            run(c, id);
            Arm64::restore_irqs(flags);
            continue;
        }
        super::uart8250::try_drain(256);
        if ALLOW_BIG_OS.load(Ordering::Acquire) {
            let flags = Arm64::disable_irqs();
            let mut s = SCHED.lock();
            s.expire();
            let next = s.take(c);
            drop(s);
            if let Some(os_id) = next {
                run(c, os_id);
                Arm64::restore_irqs(flags);
                continue;
            }
            clear_slice(c);
            timer::rearm_for_deadline(next_deadline_ns());
            Arm64::restore_irqs(flags);
        }
        wait_event();
    }
}

pub extern "C" fn rt_thread_stop(id: u64) -> i32 {
    let s = SCHED.lock();
    let Some(r) = s.threads.get(&id).filter(|r| r.thread.rt) else { return ESRCH };
    r.thread.stop.store(1, Ordering::Release);
    0
}

pub extern "C" fn rt_thread_join(id: u64, timeout_ns: i64) -> i32 {
    if thread_is_rt() != 0 { return EINVAL; }
    let done = {
        let s = SCHED.lock();
        let Some(r) = s.threads.get(&id).filter(|r| r.thread.rt) else { return ESRCH };
        Arc::clone(&r.done)
    };
    let deadline = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    loop {
        match done.load(Ordering::Acquire) { 1 => return 0, 2 => return -5, _ => {} }
        let left = deadline.map_or(-1, |d| d.saturating_sub(timer::monotonic_ns()) as i64);
        match futex_wait(done.as_ptr(), 0, left) {
            EAGAIN | 0 => {}
            err => return err,
        }
    }
}

pub extern "C" fn rt_thread_destroy(id: u64) -> i32 {
    if thread_is_rt() != 0 { return EINVAL; }
    let r = rt_thread_stop(id);
    if r != 0 { return r; }
    let r = rt_thread_join(id, -1);
    if r != 0 && r != -5 { return r; }
    let dead = SCHED.lock().threads.remove(&id);
    if dead.is_some() { r } else { ESRCH }
}

pub extern "C" fn rt_kick_watchdog() {
    if let Some(t) = unsafe { local().as_ref() } {
        if t.rt && t.budget_ns != 0 {
            RT_EXPIRES[core_index()].store(timer::monotonic_ns().saturating_add(t.budget_ns), Ordering::Release);
        }
    }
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
        online: u8::from(psci::CPUS[c].online.load(Ordering::Acquire)),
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
    for (slot, (&id, r)) in out.iter_mut().zip(s.threads.range((Bound::Excluded(after), Bound::Unbounded))) {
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

#[cfg_attr(relax, makepad::irq_context)]
pub fn on_tick() -> u64 {
    let c = core_index();
    let now = timer::monotonic_ns();
    #[cfg(feature = "board-apple")]
    super::apple_boot::apple_trace::TRACE.tick(c, now);
    if c == 0 {
        for core in 0..MAX_CPUS {
            let end = RT_EXPIRES[core].load(Ordering::Acquire);
            if end != 0 && end <= now {
                send_ipi(core, irq::SGI_KICK);
            }
        }
    }
    if !READY.load(Ordering::Acquire) || !os_core(c) || thread_is_rt() != 0 { return u64::MAX; }
    let global_deadline = next_deadline_ns();
    let deadline_due = now >= global_deadline;
    let active = !CURRENT[c].load(Ordering::Acquire).is_null();
    #[cfg(feature = "board-apple")]
    super::apple_cpu_dvfs::on_sched_tick(c, active, now);
    let slice_start = SLICE_START_NS[c].load(Ordering::Acquire);
    let tick_ns = timer::tick_ns();
    if deadline_due || (active && now.saturating_sub(slice_start) >= tick_ns) { request_resched(); }
    if deadline_due { event(); }
    let slice_end = slice_start.saturating_add(tick_ns);
    let local_cap = if active && slice_end > now { slice_end } else { u64::MAX };
    global_deadline.min(local_cap)
}

/// Publish the park request before sending IPIs. SEV covers idle workers and an
/// SGI reaches guest code even when it never calls the kernel.
#[cfg(not(feature = "board-apple"))]
pub fn quiesce_for_kexec() -> bool {
    psci::request_park();
    for c in 1..MAX_CPUS {
        if psci::CPUS[c].online.load(Ordering::Acquire) { send_ipi(c, irq::SGI_RESCHED); }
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
        let next = next_deadline_ns();
        writeln!(out, "[threads] now_ms={} ticks={} next_dl_ms={} sched={}", now / MS, timer::ticks(),
            deadline((next != u64::MAX).then_some(next)), if sched.is_some() { "ok" } else { "LOCKED" })?;
        for (c, cpu) in psci::CPUS.iter().enumerate() {
            if irq::core_mpidr(c).is_none() { continue; }
            let model = if is_big_core(c) { "A72" } else { "A53" };
            let last = irq::LAST_IRQ_NS[c].load(Relaxed);
            let age = from_fn(|f| if last == 0 { f.write_str("-") } else { write!(f, "{}", now.saturating_sub(last) / MS) });
            write!(out, "cpu{c} {model} on={} irq_age_ms={age} elr={:#x} lr={:#x} sp={:#x} sgi={}",
                u8::from(cpu.online.load(Relaxed)), irq::LAST_IRQ_ELR[c].load(Relaxed),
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
        for (&id, r) in &s.threads {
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
            writeln!(out, "{}", MutexWaitOf(&t.lock_wait, now_ticks))?;
        }
        Ok(())
    })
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
    for (&id, r) in &s.threads {
        let st = r.state.letter();
        let _ = write!(out, " [{:#x}:{st} own={:?} pin={:?}{}]", id, r.owner, r.pinned, MutexWaitOf(&r.thread.lock_wait, now_ticks));
    }
    let _ = write!(out, " rq=");
    for c in 0..psci::online_count().min(MAX_CPUS) {
        if !s.run[c].is_empty() {
            let _ = write!(out, "{c}:{},", s.run[c].len());
        }
    }
}
