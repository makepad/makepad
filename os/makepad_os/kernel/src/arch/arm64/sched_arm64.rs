//! Each CPU dispatches from its permanent boot stack. A thread stays owned by the
//! outgoing CPU until switch_context has saved its last register. A concurrent wake
//! changes its state under the same lock but cannot enqueue a still-running stack.
use super::{context::{self, CpuContext}, core_index, irq, pal_arm64::StackMapping, psci, timer, Arm64, RacyCell, MAX_CPUS};
use alloc::{sync::Arc, boxed::Box, collections::{BTreeMap, BTreeSet, VecDeque}, vec::Vec};
use core::{arch::asm, cell::UnsafeCell, ptr, sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, Ordering}};
use makepad_os_core::{
    abi::*, elf::ElfTlsInfo, hal::{Arch, CoreRole, IrqController},
    rt::{CoreClass, SmtPolicy, RT_CORE_AUTO, RT_STACK_DEFAULT}, sync::IrqSpinLock,
};

type Entry = extern "C" fn(*mut u8);
const BUCKETS: usize = 64;
const NAME_BYTES: usize = 32;
const ESRCH: i32 = -3;
const EINTR: i32 = -4;
const EAGAIN: i32 = -11;
const EINVAL: i32 = -22;
const ETIMEDOUT: i32 = -110;
static NEXT_TID: AtomicU64 = AtomicU64::new(1);
// Kernel threads do not consume the resident image's initial tid.
static NEXT_KERNEL: AtomicU64 = AtomicU64::new(1 << 62);
static IDLE: [RacyCell<CpuContext>; MAX_CPUS] = [const { RacyCell::new(CpuContext::EMPTY) }; MAX_CPUS];
static CURRENT: [AtomicPtr<Thread>; MAX_CPUS] = [const { AtomicPtr::new(ptr::null_mut()) }; MAX_CPUS];
static NEED_RESCHED: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
static READY: AtomicBool = AtomicBool::new(false);
static RT_JOB: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static RT_EXPIRES: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

struct Thread {
    ctx: UnsafeCell<CpuContext>,
    id: u64,
    entry: Entry,
    arg: usize,
    stack: Option<StackMapping>,
    _fault_stack: Vec<u128>,
    _tls: Vec<u8>,
    stop: Box<AtomicU8>,
    kick: AtomicBool,
    preempt_count: AtomicU32,
    rt_faulted: AtomicBool,
    rt: bool,
    budget_ns: u64,
}

// Only the CPU owning this thread (or its dispatcher after switching off it) touches ctx.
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
        let mut fault = zero_vec::<u128>(if user.is_some() { JIT_FAULT_STACK / 16 } else { super::entry::STACK_SIZE / 16 })?;
        let top = fault.as_mut_ptr() as u64 + (fault.len() * 16) as u64;
        let stop = Box::new(AtomicU8::new(0));
        let (stack, tls, tp, id) = match user {
            Some((info, size)) => {
                let stack = StackMapping::new(size, rt)?;
                let (tls, tp, id) = tls_block(info, &stack, if rt { &*stop as *const _ as u64 } else { 0 })?;
                (Some(stack), tls, tp, id)
            }
            None => (None, Vec::new(), 0, NEXT_KERNEL.fetch_add(1, Ordering::Relaxed)),
        };
        Some(Box::new(Self { ctx: UnsafeCell::new(context::init_context(top, trampoline, tp)),
            id, entry, arg, stack, _fault_stack: fault, _tls: tls, stop, kick: AtomicBool::new(false), preempt_count: AtomicU32::new(0), rt_faulted: AtomicBool::new(false), rt, budget_ns }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State { Ready, Running, Futex(usize), Exiting, Done }

struct Record {
    thread: Box<Thread>,
    pinned: Option<usize>,
    owner: Option<usize>,
    state: State,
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

static SCHED: IrqSpinLock<Scheduler, Arm64> = IrqSpinLock::new(Scheduler {
    threads: BTreeMap::new(), run: [const { VecDeque::new() }; MAX_CPUS],
    futex: [const { VecDeque::new() }; BUCKETS], timers: BTreeSet::new(),
});

fn event() { unsafe { asm!("dsb ishst", "sev", options(nostack)) }; }
fn wait_event() { unsafe { asm!("wfe", options(nostack)) }; }
fn os_core(c: usize) -> bool {
    c < MAX_CPUS && psci::CPUS[c].online.load(Ordering::Acquire) && psci::role(c) == CoreRole::OsJit
}

impl Scheduler {
    fn enqueue(&mut self, id: u64, preferred: Option<usize>) {
        let rec = &self.threads[&id];
        debug_assert!(rec.owner.is_none() && rec.state == State::Ready && !rec.thread.rt);
        let c = rec.pinned.or(preferred).unwrap_or_else(|| {
            (0..MAX_CPUS).filter(|&c| os_core(c)).min_by_key(|&c| {
                self.run[c].len() + usize::from(!CURRENT[c].load(Ordering::Relaxed).is_null())
            }).unwrap_or(0)
        });
        self.run[c].push_back(id);
        if c != core_index() {
            if let Some(gic) = irq::gic() { gic.send_ipi(c as u32, irq::SGI_RESCHED); }
        }
        if c != core_index() { event(); }
    }

    fn take(&mut self, c: usize) -> Option<u64> {
        if let Some(id) = self.run[c].pop_front() { return Some(id); }
        for other in 0..MAX_CPUS {
            if c != other && os_core(other) {
                if let Some(i) = self.run[other].iter().rposition(|id| self.threads[id].pinned.is_none()) {
                    return self.run[other].remove(i);
                }
            }
        }
        None
    }

    fn insert(&mut self, thread: Box<Thread>, pinned: Option<usize>, detached: bool) -> u64 {
        let id = thread.id;
        self.threads.insert(id, Record { thread, pinned, owner: None, state: State::Ready,
            detached, joining: false, deadline: None, result: 0, name: [0; NAME_BYTES], name_len: 0, slab_quota: 0,
            done: Arc::new(AtomicU32::new(0)) });
        id
    }

    fn wake(&mut self, id: u64, result: i32) {
        let Some(rec) = self.threads.get_mut(&id) else { return };
        let State::Futex(key) = rec.state else { return };
        self.futex[bucket(key)].retain(|&t| t != id);
        if let Some(end) = rec.deadline.take() { self.timers.remove(&(end, id)); }
        rec.result = result;
        rec.state = State::Ready;
        if rec.owner.is_none() { self.enqueue(id, None); }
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
        let now = timer::monotonic_ns();
        while let Some(&(end, id)) = self.timers.first() {
            if end > now { break; }
            self.wake(id, ETIMEDOUT);
        }
    }
}

pub fn init_bsp() { READY.store(true, Ordering::Release); }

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
pub extern "C" fn thread_current() -> u64 {
    // IRQ preemption may resume us on another core, always as the same live thread.
    unsafe { local().as_ref().map_or(0, |t| t.id) }
}
pub extern "C" fn thread_is_rt() -> u32 { (psci::role(core_index()) == CoreRole::HardRt) as u32 }

// IRQs are masked from selection of these per-CPU addresses through the switch.
fn switch_out() {
    let c = core_index();
    let t = local();
    unsafe { context::arm64_switch_context((*t).ctx.get(), IDLE[c].get()) };
}

pub extern "C" fn yield_now() {
    if local().is_null() || thread_is_rt() != 0 { return; }
    let flags = Arm64::disable_irqs();
    switch_out();
    Arm64::restore_irqs(flags);
}

/// The network pump checks once per poll. A timer or reschedule IPI requests a
/// dispatcher pass, avoiding a context switch for every empty GMAC descriptor.
pub fn yield_if_requested() {
    if NEED_RESCHED[core_index()].swap(false, Ordering::Relaxed) { yield_now(); }
}

pub fn request_resched() { NEED_RESCHED[core_index()].store(true, Ordering::Relaxed); }

/// Kernel drivers and the allocator use ticket locks shared with the pager. Kernel
/// workers enter this guard around such calls. It follows the thread over an explicit
/// yield. The PAL veneers provide the same exclusion on every guest-to-kernel call.
pub struct CriticalSection(*const Thread);
impl Drop for CriticalSection {
    fn drop(&mut self) {
        if let Some(t) = unsafe { self.0.as_ref() } { t.preempt_count.fetch_sub(1, Ordering::Release); }
    }
}
pub fn critical_section() -> CriticalSection {
    let t = local();
    if let Some(t) = unsafe { t.as_ref() } { t.preempt_count.fetch_add(1, Ordering::AcqRel); }
    CriticalSection(t)
}

pub fn after_irq(frame: &mut super::vectors::TrapFrame) {
    if !READY.load(Ordering::Acquire) { return; }
    let t = local();
    let Some(thread) = (unsafe { t.as_ref() }) else { return };
    if thread.preempt_count.load(Ordering::Acquire) != 0 || (thread.stack.is_some() && frame.elr >> 48 != 0) { return; }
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
    r.state = State::Running;
    let t = ptr::from_ref(&*r.thread).cast_mut();
    CURRENT[c].store(t, Ordering::Release);
    drop(s);
    unsafe { context::arm64_switch_context(IDLE[c].get(), (*t).ctx.get()) };
    // Back on the permanent stack. Only now may another CPU resume or free t.
    let mut s = SCHED.lock();
    let r = s.threads.get_mut(&id).unwrap();
    r.owner = None;
    CURRENT[c].store(ptr::null_mut(), Ordering::Release);
    match r.state {
        State::Running | State::Ready => {
            r.state = State::Ready;
            s.enqueue(id, Some(c));
        }
        State::Exiting => {
            r.state = State::Done;
            let key = &*r.done as *const _ as usize;
            r.done.store(if r.thread.rt_faulted.load(Ordering::Acquire) { 2 } else { 1 }, Ordering::Release);
            let detached = r.detached;
            s.wake_key(key, u32::MAX);
            if detached {
                let dead = s.threads.remove(&id);
                drop(s);
                drop(dead);
            }
        }
        State::Futex(_) => {}
        State::Done => unreachable!(),
    }
}

pub fn idle_loop() -> ! {
    let c = core_index();
    loop {
        psci::park_if_requested();
        let flags = Arm64::disable_irqs();
        let mut s = SCHED.lock();
        s.expire();
        let next = s.take(c);
        drop(s);
        if let Some(id) = next { run(c, id); }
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
    if r.thread.kick.load(Ordering::Acquire) { return EINTR; }
    let end = u64::try_from(timeout_ns).ok().map(|ns| timer::monotonic_ns().saturating_add(ns));
    r.state = State::Futex(addr as usize);
    r.deadline = end;
    s.futex[bucket(addr as usize)].push_back(id);
    if let Some(end) = end { s.timers.insert((end, id)); }
    let flags = s.unlock_keep_irqs_off();
    switch_out();
    Arm64::restore_irqs(flags);
    SCHED.lock().threads[&id].result
}

pub extern "C" fn futex_wake(addr: *const u32, count: u32) -> u32 {
    if addr.is_null() || !addr.is_aligned() { return 0; }
    SCHED.lock().wake_key(addr as usize, count)
}

pub extern "C" fn thread_kick(id: u64) -> i32 {
    let mut s = SCHED.lock();
    let Some(r) = s.threads.get(&id) else { return ESRCH };
    if r.thread.rt || matches!(r.state, State::Exiting | State::Done) { return EINVAL; }
    r.thread.kick.store(true, Ordering::Release);
    if let (Some(c), Some(gic)) = (r.owner, irq::gic()) { gic.send_ipi(c as u32, irq::SGI_KICK); }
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
    loop {
        psci::park_if_requested();
        let id = RT_JOB[c].swap(0, Ordering::AcqRel);
        if id == 0 { wait_event(); continue; }
        let flags = Arm64::disable_irqs();
        run(c, id);
        Arm64::restore_irqs(flags);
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

pub fn on_tick() {
    request_resched();
    if core_index() != 0 { return; }
    let now = timer::monotonic_ns();
    for (c, exp) in RT_EXPIRES.iter().enumerate() {
        let end = exp.load(Ordering::Acquire);
        if end != 0 && end <= now {
            if let Some(gic) = irq::gic() { gic.send_ipi(c as u32, irq::SGI_KICK); }
        }
    }
}

/// Publish the park request before sending IPIs. SEV covers idle workers and an
/// SGI reaches guest code even when it never calls the kernel.
pub fn quiesce_for_kexec() -> bool {
    psci::request_park();
    if let Some(gic) = irq::gic() {
        for c in 1..MAX_CPUS {
            if psci::CPUS[c].online.load(Ordering::Acquire) { gic.send_ipi(c as u32, irq::SGI_RESCHED); }
        }
    }
    event();
    psci::wait_for_offline()
}
