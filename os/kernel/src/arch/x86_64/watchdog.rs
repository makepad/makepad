//! Safety watchdogs:
//! 1. Per-core Hard-RT watchdog: an OsJit core's timer tick checks each Hard-RT core's TSC
//!    deadline and sends the one IPI an RT core ever gets only on miss.
//! 2. System return-to-Linux failsafe watchdog (`watchdog_secs=<N>` in `makepados.net`):
//!    counts down on the monotonic TSC AND, when an AMD FCH/EFCH SP5100 TCO hardware watchdog
//!    (`PCI 1022:790b` rev `>= 0x51`) is present, arms the silicon watchdog (+15 s grace past
//!    the software timer so `pstore` flushes cleanly first, while hardware still recovers a
//!    wedged CPU). Fed by authenticated/valid OTA commands and active Desklink traffic.
//! 3. A self-update trial is judged by a progress supervisor (`policy::health`) instead: the
//!    resident must commit before an absolute ceiling, the watchdogs are renewed only while the
//!    supervisor says so, and host traffic cannot extend a trial that is failing.
//! 4. From the app's first frame on, the same supervisor watches the running machine: the
//!    watchdogs are renewed only while every OS core takes its timer tick and the UI loop turns.
//!    A stall that lasts ends in a crash capture and a reset; one that stops the ticks
//!    themselves is left to the hardware watchdog.

use super::idt::VEC_WATCHDOG;
use super::percpu::{self, cpu};
#[cfg(not(feature = "selftest"))]
use super::halt_forever;
use super::{apic, cli, flight, hardware_reboot, rdtsc, sp5100::Command, time, RankedKLock};
use makepad_os_core::lockdep::rank;
use core::fmt::Write;
use core::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use makepad_os_core::flight_format::{Evidence, FatalCause, RecoveryAction};
use makepad_os_core::hal::{CoreRole, PageFlags, RtFaultReason, SafetyWatchdog};
use makepad_os_core::policy::health::{Diagnosis, HealthContract, HealthState, Heartbeat, HeartbeatCell, SubsystemId, Supervisor, Verdict};
use makepad_os_core::slab::MAX_CPUS;

/// The subsystems the kernel supervises and names in its fatal records.
pub mod subsystem {
    use makepad_os_core::policy::health::SubsystemId;
    /// The kernel itself: a panic or CPU exception no narrower owner claims.
    pub const KERNEL: SubsystemId = SubsystemId(1);
    /// Hard-RT threads and their per-core deadlines.
    pub const RT: SubsystemId = SubsystemId(2);
    /// The resident JIT image. A trial's boot obligation is its commit.
    pub const RESIDENT: SubsystemId = SubsystemId(3);
    /// OTA commands and DeskLink traffic, which keep the return-to-Linux failsafe from expiring.
    pub const HOST_LINK: SubsystemId = SubsystemId(4);
    /// The desktop's loop, which looks for input at least every few seconds.
    pub const UI: SubsystemId = SubsystemId(5);
    /// The persistent store and the locks around it.
    pub const STORE: SubsystemId = SubsystemId(6);
}

static DEADLINE_TSC: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static TIMEOUT_TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

// --- System return-to-Linux failsafe watchdog ---
struct SystemWatchdog {
    ticks: u64,
    secs: u16,
    mmio: u64,
    /// Judges the outstanding self-update trial, or the running machine after the app's first
    /// frame: while it is set, only its decisions renew the watchdogs.
    supervisor: Option<Supervisor<3>>,
    /// The last missed obligation logged, so each one is logged once.
    logged: Option<Diagnosis>,
}

static LOCK: RankedKLock<SystemWatchdog, { rank::IRQ_DEV }> =
    RankedKLock::new(SystemWatchdog { ticks: 0, secs: 0, mmio: 0, supervisor: None, logged: None });
static SYSTEM_DEADLINE_TSC: AtomicU64 = AtomicU64::new(0);
/// Who renews the watchdogs, for the lock-free checks of the tick and the feeds. Written under
/// `LOCK`, together with `SystemWatchdog::supervisor`.
static WATCH: AtomicU8 = AtomicU8::new(Watch::Failsafe as u8);

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Watch {
    /// Host traffic, or nobody when nothing is armed.
    Failsafe,
    /// The supervisor of a self-update trial.
    Trial,
    /// The supervisor of the running machine.
    Steady,
}

fn watching(watch: Watch) -> bool {
    WATCH.load(Ordering::Acquire) == watch as u8
}

/// When the tick next evaluates the supervisor.
static NEXT_EVAL_NS: AtomicU64 = AtomicU64::new(0);
const EVAL_INTERVAL_NS: u64 = 100_000_000;
/// The resident's heartbeat. Its writers are the trial start and the commit, both serialized
/// by the self-update lock.
static RESIDENT_HEALTH: HeartbeatCell = HeartbeatCell::new(subsystem::RESIDENT);
static RESIDENT_GENERATION: AtomicU64 = AtomicU64::new(0);

/// The steady-state deadline, renewed at every healthy evaluation.
const STEADY_SECS: u16 = 30;
/// How long a subsystem of the running machine may owe a sign of life. With the three recovery
/// tiers after it, a stall reaches the crash capture just before `STEADY_SECS`.
const STEADY_GAP_NS: u64 = 20_000_000_000;
const STEADY_TIER_NS: u64 = 3_000_000_000;
/// When the UI loop last looked for input without waiting; 0 while it owes no look, because it
/// never did or because its input is read by a thread that waits for it.
static UI_POLLED_NS: AtomicU64 = AtomicU64::new(0);

const PCI_VENDOR_AMD: u16 = 0x1022;
const PCI_DEVICE_FCH_SMBUS: u16 = 0x790B;
const EFCH_MIN_REV: u8 = 0x51;
/// Modern AMD FCH/EFCH (Zen/AM4/AM5) TCO watchdog MMIO register block.
const EFCH_WDT_PHYS: u64 = 0xFEB0_0000;
const EFCH_WDT_CONTROL: u64 = 0x00;
const EFCH_WDT_COUNT: u64 = 0x04;
/// Extra hardware grace seconds beyond the software TSC timeout so `pstore` records cleanly
/// before silicon forces a hard reset.
const HW_GRACE_SECS: u32 = 15;

pub struct X64Watchdog;

impl SafetyWatchdog for X64Watchdog {
    fn arm_deadline_ns(&self, core_id: u32, timeout_ns: u64) {
        let ticks = time::ns_to_ticks(timeout_ns).max(1);
        TIMEOUT_TICKS[core_id as usize].store(ticks, Ordering::Release);
        DEADLINE_TSC[core_id as usize].store(rdtsc() + ticks, Ordering::Release);
    }

    fn kick(&self, core_id: u32) {
        let ticks = TIMEOUT_TICKS[core_id as usize].load(Ordering::Acquire);
        if ticks != 0 && DEADLINE_TSC[core_id as usize].load(Ordering::Acquire) != 0 {
            DEADLINE_TSC[core_id as usize].store(rdtsc() + ticks, Ordering::Release);
        }
    }

    fn disarm(&self, core_id: u32) {
        DEADLINE_TSC[core_id as usize].store(0, Ordering::Release);
    }

    /// Stops this core for good, with the reason on the serial line and in the crash log. A
    /// self-test build ends the run as failed; a production build leaves the other cores up.
    fn trigger_safe_stop(&self, reason: RtFaultReason) -> ! {
        let cause = match reason {
            RtFaultReason::WatchdogDeadlineMissed => FatalCause::WorkerStall,
            RtFaultReason::BlockingLockInRtMode => FatalCause::LockStall,
            RtFaultReason::PageFaultInRtMode | RtFaultReason::StackOverflowInRtMode => FatalCause::CpuException,
            RtFaultReason::None | RtFaultReason::HeapAllocInRtMode | RtFaultReason::JitCompileInRtMode => FatalCause::Panic,
        };
        flight::publish_fatal(cause, subsystem::RT, |r| {
            crate::sched::record_local_state(r);
            r.action = RecoveryAction::None;
        });
        crate::record_fatal(|w| {
            let _ = writeln!(w, "[SAFE-STOP] core={} reason={:?}", percpu::core_id(), reason);
            crate::sched::mutex::write_lock_report(w);
        });
        #[cfg(feature = "selftest")]
        crate::dev::qemu_exit::exit(false);
        #[cfg(not(feature = "selftest"))]
        halt_forever()
    }
}

/// Probe outside LOCK. No MMIO accesses until we own the watchdog.
fn map_sp5100() -> Option<u64> {
    let count = crate::dev::pci::count();
    let has_efch = (0..count).any(|i| {
        crate::dev::pci::info(i).is_ok_and(|d| {
            d.vendor_id == PCI_VENDOR_AMD && d.device_id == PCI_DEVICE_FCH_SMBUS && d.rev_id >= EFCH_MIN_REV
        })
    });
    if !has_efch {
        return None;
    }
    crate::mm::vmm::map_mmio(EFCH_WDT_PHYS, 4096, PageFlags::CACHE_UC).ok()
}

impl SystemWatchdog {
    fn issue(&mut self, command: Command) -> bool {
        if self.mmio == 0 {
            return false;
        }
        // SAFETY: permanently mapped, aligned SP5100 registers. LOCK covers
        // the read, count write, control write and posted-write readback.
        unsafe {
            let ctrl = (self.mmio + EFCH_WDT_CONTROL) as *mut u32;
            let arm = matches!(command, Command::Arm);
            let Some(value) = command.control(ctrl.read_volatile()) else { return false };
            if arm {
                let seconds = (u32::from(self.secs) + HW_GRACE_SECS).min(0xFFFF);
                ((self.mmio + EFCH_WDT_COUNT) as *mut u32).write_volatile(seconds);
            }
            ctrl.write_volatile(value);
            let _ = ctrl.read_volatile();
        }
        true
    }
}

impl SystemWatchdog {
    fn supervise(&mut self, watch: Watch, supervisor: Option<Supervisor<3>>) {
        (self.supervisor, self.logged) = (supervisor, None);
        NEXT_EVAL_NS.store(0, Ordering::Relaxed);
        WATCH.store(watch as u8, Ordering::Release);
    }

    fn disarm(&mut self) {
        SYSTEM_DEADLINE_TSC.store(0, Ordering::Release);
        (self.ticks, self.secs) = (0, 0);
        self.supervise(Watch::Failsafe, None);
        self.issue(Command::Disarm);
    }

    /// Starts both timers over at `secs`. True when the machine has a hardware watchdog.
    fn arm(&mut self, secs: u16) -> bool {
        self.ticks = time::ns_to_ticks(u64::from(secs) * 1_000_000_000).max(1);
        self.secs = secs;
        SYSTEM_DEADLINE_TSC.store(rdtsc().saturating_add(self.ticks), Ordering::Release);
        self.issue(Command::Arm)
    }
}

pub fn system_disarm() {
    LOCK.lock().disarm();
}

/// The watchdog with its hardware found, if the machine has it.
fn probed() -> impl core::ops::DerefMut<Target = SystemWatchdog> {
    let mapped = LOCK.lock().mmio;
    let va = if mapped == 0 { map_sp5100().unwrap_or(0) } else { mapped };
    let mut state = LOCK.lock();
    if state.mmio == 0 {
        state.mmio = va;
    }
    state
}

/// Arms the system-level return-to-Linux failsafe watchdog (`secs == 0` disables it).
pub fn system_arm(secs: u16) {
    if secs == 0 {
        system_disarm();
        return;
    }
    let hw_active = {
        let mut state = probed();
        state.supervise(Watch::Failsafe, None);
        state.arm(secs)
    };
    if hw_active {
        let hw_secs = (u32::from(secs) + HW_GRACE_SECS).min(0xFFFF);
        kprintln!("[watchdog] return-to-Linux failsafe armed: {}s (hw=sp5100_tco {}s at {:#x})", secs, hw_secs, EFCH_WDT_PHYS);
    } else {
        kprintln!("[watchdog] return-to-Linux failsafe armed: {}s (sw-tsc)", secs);
        log_no_hardware();
    }
}

fn log_no_hardware() {
    kprintln!("[watchdog] this machine has no hardware watchdog the kernel can drive: a hang that stops every core's timer needs a manual reset");
}

/// The app has drawn: from here on the running machine is watched instead of its boot. Does
/// nothing when it already is.
pub fn system_steady() {
    if watching(Watch::Steady) {
        return;
    }
    let mut supervisor = Supervisor::steady();
    // A store that is slow (a scrub, a large update) is named in the log and never resets the
    // machine by itself: when the UI needs what it holds, the UI stalls too.
    for (owner, required) in [(subsystem::KERNEL, true), (subsystem::UI, true), (subsystem::STORE, false)] {
        let contract = HealthContract { startup_deadline_ns: 0, maximum_service_gap_ns: None, recovery_budget_ns: STEADY_TIER_NS, required_for_boot: false, required_for_runtime: required };
        supervisor.register(owner, contract).expect("three subsystems in a fresh supervisor");
    }
    let hw_active = {
        let mut state = probed();
        state.supervise(Watch::Steady, Some(supervisor));
        state.arm(STEADY_SECS)
    };
    kprintln!("[watchdog] steady state: cores, UI and store watched, reset after {}s of stall ({})", STEADY_SECS,
        if hw_active { "hw=sp5100_tco behind it" } else { "sw-tsc only" });
    if !hw_active {
        log_no_hardware();
    }
}

/// The app exited or failed: its loop owes nothing until another one looks for input.
pub fn ui_gone() {
    UI_POLLED_NS.store(0, Ordering::Release);
}

/// The UI side asked for input. A look that does not wait is the desktop's loop turning; one
/// that waits is a reader thread, whose silence says nothing.
pub fn ui_polled(timeout_ns: i64) {
    UI_POLLED_NS.store(if timeout_ns == 0 { time::monotonic_ns() } else { 0 }, Ordering::Release);
}

/// This kernel is about to hand the machine to the next one, which knows nothing of the
/// steady-state watch. A trial's timers stay: they are the outgoing kernel's hold on it.
pub(super) fn end_steady_for_handoff() {
    if watching(Watch::Steady) {
        LOCK.lock().disarm();
    }
}

/// What the running machine owes: `since` is the oldest sign of life still outstanding.
fn owed(owner: SubsystemId, since: Option<u64>) -> Heartbeat {
    Heartbeat {
        owner, generation: 0, state: HealthState::Running, accepted: 1, completed: u64::from(since.is_none()), last_progress_ns: 0,
        oldest_due_ns: since.map(|at| at.saturating_add(STEADY_GAP_NS)),
    }
}

fn steady_heartbeats() -> [Heartbeat; 3] {
    // A core's timer deadline is `u64::MAX` while its tick is masked (Hard-RT, parked).
    let oldest_tick = (0..percpu::cpu_count()).map(cpu)
        .filter(|c| c.online.load(Ordering::Acquire))
        .map(|c| c.timer_deadline_ns.load(Ordering::Relaxed)).min();
    let ui = UI_POLLED_NS.load(Ordering::Acquire);
    [
        owed(subsystem::KERNEL, oldest_tick),
        owed(subsystem::UI, (ui != 0).then_some(ui)),
        owed(subsystem::STORE, crate::sched::mutex::oldest_wait_ns(rank::KMUTEX_STORAGE)),
    ]
}

/// Host traffic proves the host is still there: it renews the return-to-Linux failsafe. While a
/// supervisor judges a trial or the running machine it renews nothing. A feed queued before disarm must
/// recheck the software state under LOCK.
pub fn system_feed() {
    if SYSTEM_DEADLINE_TSC.load(Ordering::Acquire) == 0 || !watching(Watch::Failsafe) {
        return;
    }
    let mut state = LOCK.lock();
    if state.supervisor.is_none() {
        state.renew();
    }
}

impl SystemWatchdog {
    fn renew(&mut self) {
        if self.ticks != 0 && SYSTEM_DEADLINE_TSC.load(Ordering::Acquire) != 0 {
            SYSTEM_DEADLINE_TSC.store(rdtsc().saturating_add(self.ticks), Ordering::Release);
            self.issue(Command::Feed);
        }
    }
}

fn publish_resident(state: HealthState, now_ns: u64, due_ns: Option<u64>) {
    let completed = u64::from(state.is_serving());
    RESIDENT_HEALTH.publish(&Heartbeat {
        owner: subsystem::RESIDENT,
        generation: RESIDENT_GENERATION.load(Ordering::Relaxed),
        state,
        accepted: 1,
        completed,
        last_progress_ns: now_ns,
        oldest_due_ns: due_ns.filter(|_| completed == 0),
    });
}

/// Starts judging a self-update trial: the resident must commit within `budget_ms`, an absolute
/// ceiling nothing renews. The failsafe's timers stay armed for `budget_ms` as the backstop
/// should the supervisor itself stop being evaluated. Called with the self-update lock held.
pub fn trial_begin(budget_ms: u32) {
    let now = time::monotonic_ns();
    let ceiling = now.saturating_add(u64::from(budget_ms) * 1_000_000);
    let mut supervisor = Supervisor::trial(ceiling);
    let contract = HealthContract { startup_deadline_ns: ceiling, maximum_service_gap_ns: None, recovery_budget_ns: 0, required_for_boot: true, required_for_runtime: false };
    supervisor.register(subsystem::RESIDENT, contract).expect("one subsystem in a fresh trial supervisor");
    RESIDENT_GENERATION.fetch_add(1, Ordering::Relaxed);
    publish_resident(HealthState::Starting, now, Some(ceiling));
    system_arm(budget_ms.div_ceil(1000).clamp(1, u32::from(u16::MAX)) as u16);
    let mut state = LOCK.lock();
    state.supervise(Watch::Trial, Some(supervisor));
}

/// The resident passed its health gate and the commit is durable. Called with the self-update
/// lock held, before `trial_end`.
pub fn trial_committed() {
    publish_resident(HealthState::Idle, time::monotonic_ns(), None);
}

/// The trial is over (committed, or its jump failed): the failsafe policy that follows is the
/// caller's to arm.
pub fn trial_end() {
    LOCK.lock().supervise(Watch::Failsafe, None);
}

/// One evaluation of the supervisor, at most every `EVAL_INTERVAL_NS`, from the tick.
fn evaluate(now_ns: u64, watch: Watch) {
    let next = NEXT_EVAL_NS.load(Ordering::Relaxed);
    if now_ns < next || NEXT_EVAL_NS.compare_exchange(next, now_ns + EVAL_INTERVAL_NS, Ordering::AcqRel, Ordering::Relaxed).is_err() {
        return;
    }
    let (resident, steady);
    let heartbeats = if watch == Watch::Trial {
        resident = RESIDENT_HEALTH.read();
        resident.as_slice()
    } else {
        steady = steady_heartbeats();
        &steady[..]
    };
    let Some(mut state) = LOCK.try_lock() else { return };
    // The watch may have changed hands since the tick looked.
    if !watching(watch) { return }
    let Some(supervisor) = state.supervisor.as_mut() else { return };
    let decision = supervisor.evaluate(now_ns, heartbeats);
    let fresh = decision.diagnosis.filter(|d| state.logged.is_none_or(|l| (l.subsystem, l.symptom) != (d.subsystem, d.symptom)));
    state.logged = decision.diagnosis;
    if decision.feed_watchdog {
        state.renew();
    }
    if decision.verdict == Verdict::TrialPassed {
        state.supervise(Watch::Failsafe, None);
    }
    drop(state);
    if let Some(d) = fresh {
        kprintln!("[health] {:?} {:?}: root {:?}, recovery owner {:?}{}", d.subsystem, d.symptom, d.root, d.owner, if d.required { " (required)" } else { "" });
    }
    match decision.verdict {
        Verdict::TrialPassed => kprintln!("[health] trial passed: every boot obligation is met"),
        Verdict::TrialFailed => trigger_supervised_reset(watch, decision.diagnosis),
        Verdict::Reset => trigger_supervised_reset(watch, decision.diagnosis),
        _ => {}
    }
}

/// The trial missed its ceiling or a boot obligation, or the running machine stalled past every
/// recovery tier: record why and reset now. After a failed trial the known-good kernel boots and
/// rolls the journal back. No later traffic or backstop timer is waited for.
#[cfg_attr(relax, makepad::allow_effect(indirect_open, unbounded_loop, reason = "fatal path that never returns: it takes the console and resets the machine"))]
fn trigger_supervised_reset(watch: Watch, diagnosis: Option<Diagnosis>) -> ! {
    cli();
    crate::dev::console::fatal_begin();
    let (cause, action, what, unknown) = match watch {
        Watch::Trial => (FatalCause::BootTrialFailed, RecoveryAction::Rollback, "trial failed; rolling back", subsystem::RESIDENT),
        Watch::Steady | Watch::Failsafe => (FatalCause::WatchdogExpiry, RecoveryAction::MachineReset, "the running machine stalled; resetting", subsystem::KERNEL),
    };
    let owner = diagnosis.map_or(unknown, |d| d.subsystem);
    flight::publish_fatal(cause, owner, |r| {
        r.evidence = Evidence::Inferred;
        r.action = action;
    });
    crate::record_fatal(|w| {
        let _ = match diagnosis {
            Some(d) => writeln!(w, "[WATCHDOG] {what}: {:?} {:?}, root {:?}", d.subsystem, d.symptom, d.root),
            None => writeln!(w, "[WATCHDOG] {what}"),
        };
        crate::sched::mutex::write_lock_report(w);
    });
    flight::note(flight::Event::Watchdog, 0, u64::from(owner.0), 0);
    crate::capture_crash(cause);
    #[cfg(feature = "selftest")]
    crate::dev::qemu_exit::exit(false);
    #[cfg(not(feature = "selftest"))]
    hardware_reboot()
}

#[cfg(feature = "selftest")]
pub fn is_armed(core_id: u32) -> bool {
    DEADLINE_TSC[core_id as usize].load(Ordering::Acquire) != 0
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, unbounded_loop, reason = "fatal path that never returns: it takes the console and resets the machine"))]
fn trigger_system_reboot(secs: u16) -> ! {
    cli();
    crate::dev::console::fatal_begin();
    // Under a supervisor only its decisions renew the deadline: expiry means it stopped running.
    let (owner, what) = if watching(Watch::Failsafe) { (subsystem::HOST_LINK, "return-to-Linux failsafe") } else { (subsystem::KERNEL, "health supervisor's deadline") };
    flight::publish_fatal(FatalCause::WatchdogExpiry, owner, |r| {
        r.evidence = Evidence::Inferred;
        r.action = RecoveryAction::MachineReset;
    });
    crate::record_fatal(|w| {
        let _ = writeln!(w, "[WATCHDOG] {what} expired after {}s; rebooting", secs);
        crate::sched::mutex::write_lock_report(w);
    });
    flight::note(flight::Event::Watchdog, u32::from(secs), u64::from(owner.0), 0);
    crate::capture_crash(FatalCause::WatchdogExpiry);
    hardware_reboot()
}

/// Called from an OsJit core's timer tick: an RT core that missed its deadline gets the
/// watchdog IPI, once; an outstanding trial or the running machine is judged by its supervisor;
/// and an expired system watchdog records to `pstore` and reboots immediately.
pub fn check_from_tick() {
    for watch in [Watch::Trial, Watch::Steady] {
        if watching(watch) {
            evaluate(time::monotonic_ns(), watch);
        }
    }
    let now = rdtsc();
    for core in 0..percpu::cpu_count() {
        if cpu(core).role() != CoreRole::HardRt {
            continue;
        }
        let deadline = DEADLINE_TSC[core as usize].load(Ordering::Acquire);
        if deadline != 0 && now > deadline && DEADLINE_TSC[core as usize].compare_exchange(deadline, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            apic::send_ipi(core, VEC_WATCHDOG);
        }
    }
    let sys_deadline = SYSTEM_DEADLINE_TSC.load(Ordering::Acquire);
    if sys_deadline != 0 && now > sys_deadline {
        let state = LOCK.lock();
        if SYSTEM_DEADLINE_TSC.compare_exchange(sys_deadline, 0, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
            let secs = state.secs;
            drop(state);
            trigger_system_reboot(secs);
        }
    }
}
