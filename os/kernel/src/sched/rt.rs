//! Hard-RT threads, created and destroyed at run time. Every core boots as an OsJit core; a
//! Hard-RT thread takes one (or, `PairCoRun`, both threads of one SMT pair) for as long as it
//! lives and gives it back when it is destroyed.
//!
//! The life of one thread, per `RtThreadConfig`:
//!
//! 1. `spawn` pre-commits the thread's stack (every page present: no page fault in RT mode)
//!    and its slab quota, resolves the config against the topology (`select_rt_cores`) and,
//!    under the manager's lock, claims the cores: `OsJit -> Draining`, with the state each one
//!    is to reach (`HardRt`, or `ParkedSibling` for an SMT sibling `ParkSibling` parks).
//! 2. A claimed core stops taking threads at once (`sched::push_ready`); the thread it runs
//!    moves to an OsJit core at its next `schedule`, which the spawner's reschedule IPI forces,
//!    and its idle thread drains its runqueue and calls `run_claimed_core`.
//! 3. `run_hard_rt` masks the tick, leaves the shootdown set (role `HardRt`), arms the
//!    watchdog when the config has a deadline, enters RT mode and runs `entry(arg)` on the
//!    pre-committed stack. No IPI is ever sent to it: stop is one atomic flag the thread polls
//!    (`rt_should_stop`), the watchdog is kicked by a store. `park_sibling` masks the tick and
//!    halts until it is released.
//! 4. `stop` sets the flag; `join` waits for the entry to return and the core to pass a
//!    quiescent state; `destroy` stops and joins if needed, takes the core back to OsJit
//!    (tick on, TLB flushed, back in the shootdown set), frees the stack and the quota, and
//!    wakes the siblings it parked.
//!
//! Between its entry's return and its destroy, a Hard-RT core still advances `rt_tick` (so
//! OsJit cores can wait for it to pass a quiescent state without an IPI) and runs jobs posted
//! to its lock-free mailbox (the self-tests' RT-mode probes).
//!
//! Code on a core in RT mode must not allocate from the OsJit heap, block, compile or page
//! fault. Each of those is a trap: `rt_fault_trap` records it and stops the core safely.

use crate::arch::x86_64::idt::VEC_RESCHEDULE;
use crate::arch::x86_64::percpu::{self, cpu, cpu_local};
use crate::arch::x86_64::smp;
use crate::arch::x86_64::watchdog::X64Watchdog;
use crate::arch::x86_64::{apic, cli, cpu_power, rdmsr, reload_cr3, sti, sti_hlt, wrmsr, RankedKLock, MSR_FS_BASE};
use crate::arch::x86_64::time::monotonic_ns;
use crate::dev::serial::RawWriter;
use crate::kexec;
use crate::mm::{self, heap, vmm};
use core::fmt::Write;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use makepad_os_core::abi::{JIT_TCB_CANARY, JIT_TCB_RT_STOP, JIT_TCB_SELF, JIT_TCB_SIZE, JIT_TCB_STACK_HI, JIT_TCB_STACK_LO, JIT_TCB_TID};
use makepad_os_core::elf::ElfTlsInfo;
use makepad_os_core::hal::{CoreRole, RtFaultReason, SafetyWatchdog};
use makepad_os_core::lockdep::rank;
use makepad_os_core::rt::{rt_handle, rt_handle_core, select_rt_cores, CpuRuntimeState, CpuTopoEntry, RtError, RtThreadConfig, RT_NO_CORE};
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::slab::MAX_CPUS;

/// A mailbox job that has not returned after this long is stopped by the watchdog.
const RT_JOB_DEADLINE_NS: u64 = 250_000_000;
/// Handoffs normally take a tick plus a shootdown. Allow several watchdog
/// periods for a busy machine, with a second bound for a stopped clock.
const HANDOFF_NS: u64 = 8 * RT_JOB_DEADLINE_NS;
const HANDOFF_ITERS: u32 = 64_000_000;

const MB_EMPTY: u32 = 0;
#[cfg(feature = "selftest")]
const MB_FILLING: u32 = 1;
const MB_POSTED: u32 = 2;
const MB_RUNNING: u32 = 3;
const MB_DONE: u32 = 4;

/// One job slot per RT core: posted by an OsJit core, taken by the RT core, no lock, no IPI.
struct RtMailbox {
    state: AtomicU32,
    entry: AtomicUsize,
    arg: AtomicUsize,
}

static RT_MAILBOX: [RtMailbox; MAX_CPUS] = [const { RtMailbox { state: AtomicU32::new(MB_EMPTY), entry: AtomicUsize::new(0), arg: AtomicUsize::new(0) } }; MAX_CPUS];

/// The RT manager's record of one core. Written by the spawner under `MANAGER` before the core
/// is claimed (the state store publishes it), read by the core itself.
struct RtCore {
    /// The live RT thread's handle on its own core; 0 on every other core.
    handle: AtomicU64,
    /// `CpuRuntimeState` a claimed core goes to.
    target: AtomicU8,
    entry: AtomicUsize,
    arg: AtomicUsize,
    /// The pre-committed stack: its top and size, and where the entry's stack starts (below
    /// the thread-local block, when there is one).
    stack_top: AtomicU64,
    stack_size: AtomicUsize,
    entry_sp: AtomicU64,
    /// The thread pointer (`FS_BASE`) the entry runs with; 0 for none.
    tls_tp: AtomicU64,
    deadline_ns: AtomicU64,
    slab_quota: AtomicUsize,
    /// Only after every core is ready may any entry touch its stack or argument.
    start: AtomicBool,
    /// The entry returned.
    exited: AtomicBool,
    /// Destroy: the core goes back to OsJit (a parked sibling: wakes up).
    release: AtomicBool,
    /// A destroy is under way; a second one is refused.
    destroying: AtomicBool,
    /// A safety trap stopped the core for good.
    dead: AtomicBool,
    /// Counts taken when the entry starts, and what it took while it ran.
    ipi_at_start: AtomicU64,
    ipis: AtomicU64,
    faults: AtomicU64,
    ticks: AtomicU64,
}

impl RtCore {
    const fn new() -> Self {
        Self {
            handle: AtomicU64::new(0),
            target: AtomicU8::new(CpuRuntimeState::OsJit as u8),
            entry: AtomicUsize::new(0),
            arg: AtomicUsize::new(0),
            stack_top: AtomicU64::new(0),
            stack_size: AtomicUsize::new(0),
            entry_sp: AtomicU64::new(0),
            tls_tp: AtomicU64::new(0),
            deadline_ns: AtomicU64::new(0),
            slab_quota: AtomicUsize::new(0),
            start: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            release: AtomicBool::new(false),
            destroying: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            ipi_at_start: AtomicU64::new(0),
            ipis: AtomicU64::new(0),
            faults: AtomicU64::new(0),
            ticks: AtomicU64::new(0),
        }
    }
}

static RT_CORES: [RtCore; MAX_CPUS] = [const { RtCore::new() }; MAX_CPUS];
/// Serialises the decisions: which cores a spawn claims, and the end of a destroy.
static MANAGER: RankedKLock<(), { rank::RT_MANAGER }> = RankedKLock::new(());
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
/// Bytes of the Hard-RT slab pool promised to live RT threads.
static SLAB_QUOTA_USED: AtomicUsize = AtomicUsize::new(0);

/// One thread of a spawn.
#[derive(Clone, Copy)]
pub struct RtEntry {
    pub entry: extern "C" fn(*mut u8),
    pub arg: *mut u8,
}

/// The image's thread-local template and stack-protector canary, for an RT thread of the JIT
/// image: its stack gets the same block and TCB a JIT thread has (`Thread::new_jit`).
#[derive(Clone, Copy)]
pub struct RtTls<'a> {
    pub tls: &'a ElfTlsInfo,
    pub canary: u64,
}

// ---------------------------------------------------------------------------------------------
// Topology
// ---------------------------------------------------------------------------------------------

/// One entry per logical CPU: the started cores by core id, then the CPUs left down because
/// SMT is off (`DisabledSmt`, ids after the last core). Fills what `out` holds and returns how
/// many there are in all.
pub fn cpu_topology(out: &mut [CpuTopoEntry]) -> usize {
    let n = percpu::cpu_count();
    let mut total = 0usize;
    for core in 0..n {
        let c = cpu(core);
        let e = CpuTopoEntry {
            core_id: core,
            phys_core_id: c.phys_core_id.load(Ordering::Relaxed),
            apic_id: c.apic_id.load(Ordering::Relaxed),
            smt_idx: c.smt_idx.load(Ordering::Relaxed),
            core_class: c.core_class.load(Ordering::Relaxed),
            state: c.runtime_state.load(Ordering::Acquire),
            online: u8::from(c.online.load(Ordering::Acquire)),
        };
        if let Some(slot) = out.get_mut(total) {
            *slot = e;
        }
        total += 1;
    }
    for (apic, phys, smt) in smp::disabled_cpus() {
        let e = CpuTopoEntry { core_id: total as u32, phys_core_id: phys, apic_id: apic, smt_idx: smt, core_class: 0, state: CpuRuntimeState::DisabledSmt as u8, online: 0 };
        if let Some(slot) = out.get_mut(total) {
            *slot = e;
        }
        total += 1;
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Spawn
// ---------------------------------------------------------------------------------------------

/// Bytes on top of an RT stack for the image's thread-local block and TCB.
fn tls_area(tls: &ElfTlsInfo) -> u64 {
    let align = tls.align.max(64);
    let block = (tls.vaddr + tls.memsz).next_multiple_of(tls.align.max(1)) - tls.vaddr;
    (block + JIT_TCB_SIZE as u64 + align).next_multiple_of(mm::PAGE_SIZE)
}

/// Lays the thread-local block and the TCB at the top of a fresh RT stack, as `Thread::new_jit`
/// does. Returns `(thread pointer, entry stack pointer)`.
fn init_tls(top: u64, size: u64, t: &RtTls, handle: u64, stop_word: u64) -> (u64, u64) {
    let align = t.tls.align.max(64);
    let block = (t.tls.vaddr + t.tls.memsz).next_multiple_of(t.tls.align.max(1)) - t.tls.vaddr;
    let tp = (top - JIT_TCB_SIZE as u64) & !(align - 1);
    let stack_hi = (tp - block) & !0xFFF;
    unsafe {
        if t.tls.filesz != 0 {
            core::ptr::copy_nonoverlapping(t.tls.vaddr as *const u8, (tp - block) as *mut u8, t.tls.filesz as usize);
        }
        let tcb = tp as *mut u8;
        (tcb.add(JIT_TCB_SELF) as *mut u64).write(tp);
        (tcb.add(0x10) as *mut u64).write(tp);
        (tcb.add(JIT_TCB_CANARY) as *mut u64).write(t.canary);
        (tcb.add(JIT_TCB_TID) as *mut u64).write(handle);
        (tcb.add(JIT_TCB_STACK_LO) as *mut u64).write(top - size);
        (tcb.add(JIT_TCB_STACK_HI) as *mut u64).write(stack_hi);
        (tcb.add(JIT_TCB_RT_STOP) as *mut u64).write(stop_word);
    }
    (tp, stack_hi)
}

fn reserve_slab_quota(bytes: usize) -> Result<(), RtError> {
    if bytes == 0 {
        return Ok(());
    }
    let cap = heap::RT_RESERVE_PAGES * mm::PAGE_SIZE as usize;
    let mut used = SLAB_QUOTA_USED.load(Ordering::Acquire);
    loop {
        let sum = used.checked_add(bytes).filter(|&sum| sum <= cap).ok_or(RtError::NoMemory)?;
        match SLAB_QUOTA_USED.compare_exchange_weak(used, sum, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Ok(()),
            Err(now) => used = now,
        }
    }
}

fn release_slab_quota(bytes: usize) {
    SLAB_QUOTA_USED.fetch_sub(bytes, Ordering::AcqRel);
}

/// A core can resume scheduling before destroy finishes with its stack and
/// quota. Keep its slot reserved until the manager retires the old handle.
fn snapshot(topo: &mut [CpuTopoEntry; MAX_CPUS]) -> usize {
    let n = cpu_topology(topo).min(MAX_CPUS);
    for e in &mut topo[..n] {
        if e.is_free() && RT_CORES[e.core_id as usize].handle.load(Ordering::Acquire) != 0 {
            e.state = CpuRuntimeState::Draining as u8;
        }
    }
    n
}

/// Makes the claimed `core` look at its state now: a reschedule IPI (it is still an OsJit core
/// here), or a yield when the caller runs on it.
fn kick_claimed(core: u32) {
    if core == super::current_core() {
        super::yield_now();
    } else {
        apic::send_ipi(core, VEC_RESCHEDULE);
    }
}

/// Wait from an OsJit thread. A stopped RT core cannot acknowledge a handoff.
fn wait_for_rt<T>(core: u32, timeout_ns: u64, mut check: impl FnMut() -> Option<T>) -> Result<T, RtError> {
    let ctl = &RT_CORES[core as usize];
    let mut step = || {
        if ctl.dead.load(Ordering::Acquire) {
            Some(Err(RtError::Faulted))
        } else {
            check().map(Ok)
        }
    };
    if let Some(result) = step() {
        return result;
    }
    poll_bounded(monotonic_ns, timeout_ns, HANDOFF_ITERS, || Ok(step()), || {
        super::yield_now();
        core::hint::spin_loop();
    }).unwrap_or(Err(RtError::TimedOut))
}

fn wait_state(core: u32, want: CpuRuntimeState) -> Result<(), RtError> {
    wait_for_rt(core, HANDOFF_NS, || (cpu(core).runtime_state() == want).then_some(()))
}

/// Creates one Hard-RT thread (`entries` of 1) or a co-running pair (`entries` of 2, policy
/// `PairCoRun`) and returns once every thread runs and every sibling is parked: the handles,
/// the second 0 for a single thread. Called from an OsJit thread.
///
/// Cost on the caller: one stack (and TLS block) of frames per thread, zeroed and mapped; one
/// topology scan; one reschedule IPI per claimed core; then a yield loop until the cores are
/// handed over (one drain of each core's runqueue and one empty TLB shootdown round each).
pub fn spawn(cfg: &RtThreadConfig, entries: &[RtEntry], tls: Option<RtTls>) -> Result<[u64; 2], RtError> {
    if entries.is_empty() || entries.len() > 2 {
        return Err(RtError::InvalidConfig);
    }
    cfg.validate()?;
    if !smp::smp_done() || cpu(super::current_core()).role() == CoreRole::HardRt {
        return Err(RtError::Busy);
    }
    let pair = entries.len() == 2;
    let stack_size = cfg.stack_size(mm::PAGE_SIZE as usize) as u64;
    let total = stack_size + tls.as_ref().map_or(0, |t| tls_area(t.tls));
    let mut stacks = [0u64; 2];
    let free_stacks = |stacks: &[u64; 2]| {
        for &top in stacks.iter().filter(|&&top| top != 0) {
            vmm::free_kstack(top, total as usize);
        }
    };
    for slot in stacks.iter_mut().take(entries.len()) {
        match vmm::alloc_kstack(total as usize) {
            Some(top) => *slot = top,
            None => {
                free_stacks(&stacks);
                return Err(RtError::NoMemory);
            }
        }
    }
    let quota = cfg.rt_slab_bytes * entries.len();
    if let Err(e) = reserve_slab_quota(quota) {
        free_stacks(&stacks);
        return Err(e);
    }

    let mut handles = [0u64; 2];
    let mut claimed = [RT_NO_CORE; 2 + makepad_os_core::rt::MAX_PARKED];
    let mut claimed_count = 0;
    {
        let _manager = MANAGER.lock();
        let mut topo = [CpuTopoEntry::default(); MAX_CPUS];
        let n = snapshot(&mut topo);
        let sel = match select_rt_cores(&topo[..n], cfg, pair) {
            Ok(sel) => sel,
            Err(e) => {
                drop(_manager);
                release_slab_quota(quota);
                free_stacks(&stacks);
                return Err(e);
            }
        };
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
        let cores = [sel.primary, sel.partner];
        for (i, e) in entries.iter().enumerate() {
            let core = cores[i];
            let handle = rt_handle(core, generation);
            let (ctl, c) = (&RT_CORES[core as usize], cpu(core));
            let (tp, sp) = match &tls {
                Some(t) => init_tls(stacks[i], total, t, handle, &c.rt_stop_requested as *const AtomicBool as u64),
                None => (0, stacks[i]),
            };
            ctl.entry.store(e.entry as usize, Ordering::Relaxed);
            ctl.arg.store(e.arg as usize, Ordering::Relaxed);
            ctl.stack_top.store(stacks[i], Ordering::Relaxed);
            ctl.stack_size.store(total as usize, Ordering::Relaxed);
            ctl.entry_sp.store(sp, Ordering::Relaxed);
            ctl.tls_tp.store(tp, Ordering::Relaxed);
            ctl.deadline_ns.store(cfg.deadline_ns, Ordering::Relaxed);
            ctl.slab_quota.store(cfg.rt_slab_bytes, Ordering::Relaxed);
            for flag in [&ctl.start, &ctl.exited, &ctl.release, &ctl.destroying, &ctl.dead] {
                flag.store(false, Ordering::Relaxed);
            }
            ctl.target.store(CpuRuntimeState::HardRt as u8, Ordering::Relaxed);
            ctl.handle.store(handle, Ordering::Relaxed);
            c.rt_stop_requested.store(false, Ordering::Relaxed);
            c.rt_owner_handle.store(handle, Ordering::Relaxed);
            c.rt_paired_sibling.store(if pair { cores[1 - i] } else { RT_NO_CORE }, Ordering::Relaxed);
            handles[i] = handle;
            claimed[claimed_count] = core;
            claimed_count += 1;
        }
        for &core in sel.parked() {
            let ctl = &RT_CORES[core as usize];
            ctl.release.store(false, Ordering::Relaxed);
            ctl.target.store(CpuRuntimeState::ParkedSibling as u8, Ordering::Relaxed);
            cpu(core).rt_owner_handle.store(handles[0], Ordering::Relaxed);
            claimed[claimed_count] = core;
            claimed_count += 1;
        }
        // The claim: from here on no thread is queued on these cores.
        for &core in &claimed[..claimed_count] {
            cpu(core).runtime_state.store(CpuRuntimeState::Draining as u8, Ordering::Release);
        }
    }
    let claimed = &claimed[..claimed_count];
    for &core in claimed {
        kick_claimed(core);
    }
    let ready = claimed.iter().try_for_each(|&core| {
        let want = CpuRuntimeState::from_u8(RT_CORES[core as usize].target.load(Ordering::Relaxed));
        wait_state(core, want)
    });
    // Commit the group together. On failure a late core sees release and
    // never loads the caller's argument, TLS or stack pointer.
    let _manager = MANAGER.lock();
    if ready.is_err() || claimed.iter().any(|&core| RT_CORES[core as usize].release.load(Ordering::Acquire)) {
        for &core in claimed {
            let ctl = &RT_CORES[core as usize];
            ctl.release.store(true, Ordering::Release);
            ctl.handle.store(0, Ordering::Release);
            if cpu(core).runtime_state() == CpuRuntimeState::ParkedSibling {
                apic::send_ipi(core, VEC_RESCHEDULE);
            }
        }
        drop(_manager);
        release_slab_quota(quota);
        free_stacks(&stacks);
        return Err(ready.err().unwrap_or(RtError::TimedOut));
    }
    for &core in &claimed[..entries.len()] {
        RT_CORES[core as usize].start.store(true, Ordering::Release);
    }
    Ok(handles)
}

// ---------------------------------------------------------------------------------------------
// The claimed core's side
// ---------------------------------------------------------------------------------------------

/// Called by a claimed core's idle thread, with interrupts off: moves its queued threads away,
/// then runs its RT thread or parks, and returns once the core is an OsJit core again.
pub(crate) fn run_claimed_core(core: u32) {
    super::drain_runqueue(core);
    match CpuRuntimeState::from_u8(RT_CORES[core as usize].target.load(Ordering::Acquire)) {
        CpuRuntimeState::HardRt => run_hard_rt(core),
        CpuRuntimeState::ParkedSibling => park_sibling(core),
        _ => cpu(core).runtime_state.store(CpuRuntimeState::OsJit as u8, Ordering::Release),
    }
}

/// Runs `entry(arg)` on the stack below `sp`, and comes back on the caller's stack.
///
/// # Safety
/// `sp` is the 16-byte aligned top of a mapped stack nobody else uses.
unsafe fn call_on_stack(sp: u64, entry: usize, arg: usize) {
    core::arch::asm!(
        "mov r12, rsp",
        "mov rsp, {sp}",
        "call {entry}",
        "mov rsp, r12",
        sp = in(reg) sp,
        entry = in(reg) entry,
        in("rdi") arg,
        out("r12") _,
        clobber_abi("C"),
    );
}

/// After this returns every TLB shootdown that could still have named this core is done, and
/// every later one sees the role it has now: the shootdown lock orders the role change against
/// every request. The empty request costs each OsJit core one IPI.
fn settle_shootdowns() {
    vmm::flush_tlb_range_non_rt(0, 0);
}

fn hand_off_timer(core: u32) {
    apic::timer_mask();
    // A thread sleeping on this CPU may have shortened only its local tick.
    // The boot core always stays available to pick up that deadline.
    if core != 0 && super::futex::next_deadline_ns() != u64::MAX {
        apic::send_ipi(0, VEC_RESCHEDULE);
    }
}

fn run_hard_rt(core: u32) {
    let (c, ctl) = (cpu(core), &RT_CORES[core as usize]);
    hand_off_timer(core);
    c.role.store(CoreRole::HardRt as u8, Ordering::SeqCst);
    settle_shootdowns();
    // An interrupt already pending at the local APIC is taken now, before the counts start.
    sti();
    for _ in 0..64 {
        core::hint::spin_loop();
    }
    cli();
    cpu_power::set_hard_rt(true);
    ctl.ipi_at_start.store(c.ipi_received.load(Ordering::Acquire), Ordering::Release);
    c.runtime_state.store(CpuRuntimeState::HardRt as u8, Ordering::Release);
    let start = poll_bounded(monotonic_ns, HANDOFF_NS, HANDOFF_ITERS, || {
        if ctl.start.load(Ordering::Acquire) {
            Ok(Some(true))
        } else if ctl.release.load(Ordering::Acquire) {
            Ok(Some(false))
        } else {
            Ok(None)
        }
    }, core::hint::spin_loop).unwrap_or_else(|_| {
        // Arbitrate timeout against a concurrent commit by the spawning core.
        let _manager = MANAGER.lock();
        let start = ctl.start.load(Ordering::Acquire);
        if !start {
            ctl.release.store(true, Ordering::Release);
        }
        start
    });
    if start {
        run_entry(core);
    }

    // Back to the OS: into the shootdown set first, then forget whatever the TLB kept while
    // the core was out of it, then the tick.
    c.role.store(CoreRole::OsJit as u8, Ordering::SeqCst);
    settle_shootdowns();
    reload_cr3();
    cpu_power::set_hard_rt(false);
    c.rt_stop_requested.store(false, Ordering::Relaxed);
    c.rt_paired_sibling.store(RT_NO_CORE, Ordering::Relaxed);
    c.rt_owner_handle.store(0, Ordering::Relaxed);
    apic::timer_enable_oneshot(super::futex::next_deadline_ns());
    c.runtime_state.store(CpuRuntimeState::OsJit as u8, Ordering::Release);
}

fn run_entry(core: u32) {
    let (c, ctl) = (cpu(core), &RT_CORES[core as usize]);
    let ipi0 = ctl.ipi_at_start.load(Ordering::Acquire);
    let faults0 = c.rt_fault_count.load(Ordering::Acquire);
    let tick0 = c.rt_tick.load(Ordering::Acquire);
    let fs_saved = rdmsr(MSR_FS_BASE);
    let tp = ctl.tls_tp.load(Ordering::Relaxed);
    if tp != 0 {
        unsafe { wrmsr(MSR_FS_BASE, tp) };
    }
    let deadline = ctl.deadline_ns.load(Ordering::Relaxed);
    if deadline != 0 {
        X64Watchdog.arm_deadline_ns(core, deadline);
    }
    c.in_rt_mode.store(true, Ordering::Release);
    c.account.switch(monotonic_ns(), false);
    // Interrupts on: the watchdog can reach the core. Nothing else is ever sent to it.
    sti();
    unsafe { call_on_stack(ctl.entry_sp.load(Ordering::Relaxed), ctl.entry.load(Ordering::Relaxed), ctl.arg.load(Ordering::Relaxed)) };
    cli();
    c.account.switch(monotonic_ns(), true);
    c.in_rt_mode.store(false, Ordering::Release);
    X64Watchdog.disarm(core);
    unsafe { wrmsr(MSR_FS_BASE, fs_saved) };
    ctl.ipis.store(c.ipi_received.load(Ordering::Acquire) - ipi0, Ordering::Relaxed);
    ctl.faults.store(c.rt_fault_count.load(Ordering::Acquire) - faults0, Ordering::Relaxed);
    ctl.ticks.store(c.rt_tick.load(Ordering::Acquire) - tick0, Ordering::Relaxed);
    // The entry has dropped its references and returned to the idle stack.
    // Publish this quiescent state before exit so even a zero-time join sees it.
    c.rt_tick.fetch_add(1, Ordering::Release);
    ctl.exited.store(true, Ordering::Release);
    sti();
    serve_until_released(core);
    cli();
}

/// The Hard-RT core between its entry's return and its destroy: quiescent states, kexec parking
/// and mailbox jobs, no tick, no IPI.
fn serve_until_released(core: u32) {
    let (c, ctl, mailbox) = (cpu(core), &RT_CORES[core as usize], &RT_MAILBOX[core as usize]);
    loop {
        c.rt_tick.fetch_add(1, Ordering::Release); // quiescent state: no job, no kernel reference held
        if kexec::park_requested() {
            cli();
            kexec::on_halt_ipi();
            sti(); // the BSP cancelled the rendezvous
        }
        if ctl.release.load(Ordering::Acquire) {
            return;
        }
        if mailbox.state.compare_exchange(MB_POSTED, MB_RUNNING, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            let entry: fn(usize) = unsafe { core::mem::transmute(mailbox.entry.load(Ordering::Acquire)) };
            X64Watchdog.arm_deadline_ns(core, RT_JOB_DEADLINE_NS);
            entry(mailbox.arg.load(Ordering::Acquire));
            X64Watchdog.disarm(core);
            mailbox.state.store(MB_DONE, Ordering::Release);
        }
        core::hint::spin_loop();
    }
}

/// The SMT sibling of a Hard-RT core: no tick, halted until its RT thread is destroyed. Its
/// role stays OsJit, so TLB shootdowns and the kexec halt still reach it (and keep its TLB
/// right); the wake-up is a reschedule IPI after `release`.
fn park_sibling(core: u32) {
    let (c, ctl) = (cpu(core), &RT_CORES[core as usize]);
    hand_off_timer(core);
    c.runtime_state.store(CpuRuntimeState::ParkedSibling as u8, Ordering::Release);
    while !ctl.release.swap(false, Ordering::AcqRel) {
        sti_hlt();
        cli();
    }
    reload_cr3();
    c.rt_owner_handle.store(0, Ordering::Relaxed);
    apic::timer_enable_oneshot(super::futex::next_deadline_ns());
    c.runtime_state.store(CpuRuntimeState::OsJit as u8, Ordering::Release);
}

// ---------------------------------------------------------------------------------------------
// From the running RT thread
// ---------------------------------------------------------------------------------------------

/// Polled by a running Hard-RT thread of the kernel: true once `stop` (or a kexec) asked it to
/// return. Each call is a quiescent state (`rt_tick`). One load and one add; no IPI ever. (A
/// thread of the JIT image polls the byte its TCB names at `JIT_TCB_RT_STOP` instead; the only
/// kernel RT threads are the self-tests'.)
#[cfg(feature = "selftest")]
#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
pub fn rt_should_stop() -> bool {
    let c = cpu_local();
    c.rt_tick.fetch_add(1, Ordering::Release);
    c.rt_stop_requested.load(Ordering::Acquire) || kexec::park_requested()
}

/// A running RT thread tells the watchdog it is alive and gets a fresh deadline.
#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
pub fn kick_watchdog() {
    X64Watchdog.kick(percpu::core_id());
}

// ---------------------------------------------------------------------------------------------
// Stop, join, destroy
// ---------------------------------------------------------------------------------------------

/// The core of the live RT thread `handle`.
fn lookup(handle: u64) -> Result<u32, RtError> {
    let core = rt_handle_core(handle).filter(|&core| core < percpu::cpu_count()).ok_or(RtError::NoSuchThread)?;
    let ctl = &RT_CORES[core as usize];
    if !ctl.start.load(Ordering::Acquire) || ctl.handle.load(Ordering::Acquire) != handle {
        return Err(RtError::NoSuchThread);
    }
    Ok(core)
}

/// Asks RT thread `handle` to return: one store it polls. No IPI.
pub fn stop(handle: u64) -> Result<(), RtError> {
    let core = lookup(handle)?;
    cpu(core).rt_stop_requested.store(true, Ordering::Release);
    Ok(())
}

/// Waits until RT thread `handle`'s entry has returned and its core passed a quiescent state
/// after that. `timeout_ns` negative: no limit. Called from an OsJit thread.
pub fn join(handle: u64, timeout_ns: i64) -> Result<(), RtError> {
    let core = lookup(handle)?;
    if cpu(super::current_core()).role() == CoreRole::HardRt {
        return Err(RtError::InvalidConfig);
    }
    let ctl = &RT_CORES[core as usize];
    let timeout = u64::try_from(timeout_ns).ok();
    // Only the PAL's explicit no-limit wait may renew its polling budget.
    loop {
        let result = wait_for_rt(core, timeout.unwrap_or(HANDOFF_NS), || {
            (ctl.exited.load(Ordering::Acquire) || ctl.handle.load(Ordering::Acquire) != handle).then_some(())
        });
        if timeout.is_none() && result == Err(RtError::TimedOut) {
            continue;
        }
        result?;
        return lookup(handle).map(|_| ());
    }
}

/// Ends RT thread `handle` (stopping and joining it first if it still runs), frees its stack
/// and quota, gives its core back to the OS and wakes every sibling it parked. Called from an
/// OsJit thread; returns once every one of those cores runs OsJit threads again.
///
/// A timeout leaves the handle and stack intact for retry. A faulted core
/// never acknowledges leaving its stack, so quarantine that stack until reboot.
pub fn destroy(handle: u64) -> Result<(), RtError> {
    if cpu(super::current_core()).role() == CoreRole::HardRt {
        return Err(RtError::InvalidConfig);
    }
    let _manager = MANAGER.lock();
    let core = lookup(handle)?;
    let ctl = &RT_CORES[core as usize];
    if ctl.destroying.swap(true, Ordering::AcqRel) {
        return Err(RtError::NoSuchThread);
    }
    drop(_manager);
    let retry = |e| {
        ctl.destroying.store(false, Ordering::Release);
        e
    };
    let joined = if ctl.release.load(Ordering::Acquire) {
        // A previous attempt already observed quiescence and requested release.
        Ok(())
    } else {
        cpu(core).rt_stop_requested.store(true, Ordering::Release);
        join(handle, HANDOFF_NS as i64)
    }.and_then(|_| {
        ctl.release.store(true, Ordering::Release);
        wait_state(core, CpuRuntimeState::OsJit)
    });
    if let Some(e) = joined.err().filter(|&e| e != RtError::Faulted) {
        return Err(retry(e));
    }

    let n = percpu::cpu_count();
    let mut parked = 0u64;
    for s in (0..n).filter(|&s| s != core && cpu(s).rt_owner_handle.load(Ordering::Acquire) == handle && cpu(s).runtime_state() == CpuRuntimeState::ParkedSibling) {
        parked |= 1 << s;
        RT_CORES[s as usize].release.store(true, Ordering::Release);
        apic::send_ipi(s, VEC_RESCHEDULE);
    }
    for s in (0..n).filter(|&s| parked & (1 << s) != 0) {
        wait_state(s, CpuRuntimeState::OsJit).map_err(retry)?;
    }
    if joined.is_ok() {
        vmm::free_kstack(ctl.stack_top.load(Ordering::Relaxed), ctl.stack_size.load(Ordering::Relaxed));
        release_slab_quota(ctl.slab_quota.swap(0, Ordering::AcqRel));
    }
    let _manager = MANAGER.lock();
    for s in 0..n {
        if cpu(s).rt_paired_sibling.load(Ordering::Relaxed) == core {
            cpu(s).rt_paired_sibling.store(RT_NO_CORE, Ordering::Relaxed);
        }
    }
    ctl.handle.store(0, Ordering::Release);
    joined
}

/// Returns once the RT core has passed a quiescent state after this call began: whatever it
/// could still have been using when the caller unpublished it is no longer in use. Zero IPIs.
#[cfg(feature = "selftest")]
pub fn wait_rt_quiescent_state(rt_core: u32) -> u64 {
    let tick = &cpu(rt_core).rt_tick;
    let t0 = tick.load(Ordering::Acquire);
    wait_for_rt(rt_core, HANDOFF_NS, || {
        let now = tick.load(Ordering::Acquire);
        (now != t0).then_some(now)
    }).expect("RT core failed to reach quiescence")
}

/// Interrupts the cores running Hard-RT threads have taken while they ran them.
pub fn rt_core_ipi_count() -> u64 {
    (0..percpu::cpu_count())
        .filter(|&core| cpu(core).runtime_state() == CpuRuntimeState::HardRt)
        .map(|core| cpu(core).ipi_received.load(Ordering::Relaxed).saturating_sub(RT_CORES[core as usize].ipi_at_start.load(Ordering::Acquire)))
        .sum()
}

/// What a joined RT thread did while its entry ran.
#[cfg(feature = "selftest")]
#[derive(Clone, Copy, Debug)]
pub struct RtStats {
    pub core: u32,
    /// Interrupts the core took.
    pub ipis: u64,
    /// RT-mode traps it hit (an OsJit allocation, a block, a compile).
    pub faults: u64,
    /// Quiescent states it passed (`rt_should_stop` calls).
    pub ticks: u64,
}

#[cfg(feature = "selftest")]
pub fn stats(handle: u64) -> Option<RtStats> {
    let core = lookup(handle).ok()?;
    let ctl = &RT_CORES[core as usize];
    ctl.exited.load(Ordering::Acquire).then(|| RtStats {
        core,
        ipis: ctl.ipis.load(Ordering::Relaxed),
        faults: ctl.faults.load(Ordering::Relaxed),
        ticks: ctl.ticks.load(Ordering::Relaxed),
    })
}

// ---------------------------------------------------------------------------------------------
// The mailbox (self-tests)
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "selftest")]
/// Posts a job to a Hard-RT core; it runs once the core's RT entry has returned. False when
/// `core` is not an online RT core or its slot is still taken.
#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
pub fn rt_dispatch(core: u32, entry: fn(usize), arg: usize) -> bool {
    if core >= percpu::cpu_count() || cpu(core).role() != CoreRole::HardRt || !cpu(core).online.load(Ordering::Acquire) {
        return false;
    }
    let mailbox = &RT_MAILBOX[core as usize];
    if mailbox.state.compare_exchange(MB_EMPTY, MB_FILLING, Ordering::AcqRel, Ordering::Relaxed).is_err() {
        return false;
    }
    mailbox.entry.store(entry as usize, Ordering::Release);
    mailbox.arg.store(arg, Ordering::Release);
    mailbox.state.store(MB_POSTED, Ordering::Release);
    true
}

#[cfg(feature = "selftest")]
/// Waits for the job posted to `core` to return and frees the slot.
pub fn rt_wait_done(core: u32) {
    let mailbox = &RT_MAILBOX[core as usize];
    wait_for_rt(core, HANDOFF_NS, || mailbox.state.compare_exchange(MB_DONE, MB_EMPTY, Ordering::AcqRel, Ordering::Relaxed).ok())
        .expect("RT mailbox job failed to return");
}

// ---------------------------------------------------------------------------------------------
// RT-mode traps
// ---------------------------------------------------------------------------------------------

#[cfg_attr(relax, makepad::no_alloc)]
#[cfg_attr(relax, makepad::no_lock)]
#[cfg_attr(relax, makepad::bounded_loop)]
fn record(reason: RtFaultReason) {
    let cpu = cpu_local();
    cpu.rt_last_reason.store(reason as u32, Ordering::Release);
    cpu.rt_fault_count.fetch_add(1, Ordering::AcqRel);
}

/// An RT-mode rule was broken on this core. Normally that stops the core; inside
/// `rt_try_trap` it is recorded and the offending call returns its failure.
pub fn rt_fault_trap(reason: RtFaultReason) {
    if cpu_local().rt_fault_hook_active.load(Ordering::Acquire) {
        record(reason);
        return;
    }
    rt_fault_safe_stop(reason)
}

/// Stops this core for good: reason on the serial line and in the crash log, then the
/// watchdog's safe stop. A join of the RT thread it ran answers `Faulted`.
#[cfg_attr(relax, makepad::allow_effect(indirect_open, unbounded_loop, reason = "fatal path that never returns: it reports on the serial line and halts the core"))]
pub fn rt_fault_safe_stop(reason: RtFaultReason) -> ! {
    cli();
    record(reason);
    let core = percpu::core_id();
    if cpu(core).role() == CoreRole::HardRt {
        RT_CORES[core as usize].dead.store(true, Ordering::Release);
    }
    let _ = writeln!(RawWriter, "[RT-FAULT] core={} reason={:?}", core, reason);
    X64Watchdog.trigger_safe_stop(reason)
}

#[cfg(feature = "selftest")]
/// Runs `f` with RT-mode traps recorded instead of fatal. Returns the reason of the last trap
/// `f` hit, as its `RtFaultReason` number, or `None` when it hit none.
pub fn rt_try_trap(f: impl FnOnce()) -> Option<u32> {
    let cpu = cpu_local();
    let before = cpu.rt_fault_count.load(Ordering::Acquire);
    cpu.rt_fault_hook_active.store(true, Ordering::Release);
    f();
    cpu.rt_fault_hook_active.store(false, Ordering::Release);
    (cpu.rt_fault_count.load(Ordering::Acquire) != before).then(|| cpu.rt_last_reason.load(Ordering::Acquire))
}

#[cfg(feature = "selftest")]
/// Where a lazily compiled function's first call lands. Compiling takes locks, memory and
/// time, so on a core in RT mode it is a trap: RT code is compiled ahead. True when the
/// compile may go ahead.
pub fn jit_lazy_compile_trap_stub() -> bool {
    if cpu_local().in_rt_mode.load(Ordering::Acquire) {
        rt_fault_trap(RtFaultReason::JitCompileInRtMode);
        return false;
    }
    true
}
