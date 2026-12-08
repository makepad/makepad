//! Hard-RT threads and the CPU topology they are placed on: the types the kernel and the JIT
//! image share (`RtThreadConfig`, `CpuTopoEntry`), and the pure planners behind them.
//!
//! * `plan_boot_cores` decides which logical CPUs the kernel starts and which core id each one
//!   gets. Every started CPU comes up as an OsJit core; with SMT disabled for the whole machine
//!   (`SmtPolicy::DisableGlobal`, the `BOOT_FLAG_DISABLE_SMT` boot flag) only one logical CPU
//!   per physical core is started and the others are reported as `CpuRuntimeState::DisabledSmt`.
//! * `select_rt_cores` resolves an `RtThreadConfig` against a topology snapshot: the core (or
//!   SMT pair) a Hard-RT thread takes and the SMT siblings it parks.
//!
//! Neither allocates; both run in the kernel, in the KVM monitor and in host unit tests.

use crate::slab::MAX_CPUS;

/// What happens to the other logical CPUs of the physical core a Hard-RT thread takes.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmtPolicy {
    /// Default for hard-RT: park/MWAIT/HLT the SMT sibling while the RT thread owns the core,
    /// giving exclusive L1/L2/execution ports; wake sibling back to OsJit on destroy.
    ParkSibling = 0,
    /// Boot/system-wide policy: never bring up any SMT siblings (deterministic appliance).
    DisableGlobal = 1,
    /// Allocate BOTH threads of one physical SMT pair to a cooperating 2-thread RT group
    /// (e.g. producer + consumer sharing hot L1/L2 with zero cross-core cache bouncing).
    PairCoRun = 2,
    /// Soft-RT: allow the SMT sibling to keep running OsJit threads for max throughput.
    AllowOsSibling = 3,
}

impl SmtPolicy {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::ParkSibling),
            1 => Some(Self::DisableGlobal),
            2 => Some(Self::PairCoRun),
            3 => Some(Self::AllowOsSibling),
            _ => None,
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreClass {
    Any = 0,
    Big = 1,    // e.g. RK3399 Cortex-A72, Intel P-core
    Little = 2, // e.g. RK3399 Cortex-A53, Intel E-core
}

impl CoreClass {
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Any),
            1 => Some(Self::Big),
            2 => Some(Self::Little),
            _ => None,
        }
    }
}

/// What a logical CPU does right now.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CpuRuntimeState {
    /// The preemptive scheduler runs OS and JIT threads on it.
    OsJit = 0,
    /// Claimed by a Hard-RT spawn: its threads move to other OsJit cores before the handoff.
    Draining = 1,
    /// Runs one Hard-RT thread: no tick, no runqueue, no IPI.
    HardRt = 2,
    /// The SMT sibling of a Hard-RT core, halted until that RT thread is destroyed.
    ParkedSibling = 3,
    /// An SMT sibling that was never started (SMT disabled for the whole machine).
    DisabledSmt = 4,
}

impl CpuRuntimeState {
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Draining,
            2 => Self::HardRt,
            3 => Self::ParkedSibling,
            4 => Self::DisabledSmt,
            _ => Self::OsJit,
        }
    }
}

/// The thread never receives an IPI while it runs (always true on x86-64; the flag states it).
pub const RT_FLAG_NO_IPI: u16 = 1 << 0;
/// Arm the safety watchdog with `deadline_ns`; the thread calls `rt_kick_watchdog` in time.
pub const RT_FLAG_WATCHDOG: u16 = 1 << 1;
/// The entry was compiled ahead at O3 and verified; nothing is compiled on the RT core.
pub const RT_FLAG_VERIFY_O3: u16 = 1 << 2;
const RT_FLAGS_KNOWN: u16 = RT_FLAG_NO_IPI | RT_FLAG_WATCHDOG | RT_FLAG_VERIFY_O3;

/// `core_hint` that lets the kernel choose the core.
pub const RT_CORE_AUTO: u32 = u32::MAX;
/// The pre-committed stack of a Hard-RT thread when `stack_bytes` is 0.
pub const RT_STACK_DEFAULT: usize = 64 << 10;
/// `CpuLocal::rt_paired_sibling` and `RtSelection::partner` when there is none.
pub const RT_NO_CORE: u32 = u32::MAX;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtThreadConfig {
    pub smt_policy: u8,       // SmtPolicy
    pub core_class: u8,       // CoreClass
    pub flags: u16,           // RT_FLAG_*
    pub core_hint: u32,       // u32::MAX = auto-select
    pub deadline_ns: u64,     // 0 = watchdog off
    pub stack_bytes: usize,   // pre-committed, locked, zero page faults (0 = default 64 KiB)
    pub rt_slab_bytes: usize, // pre-committed PoolKind::HardRt arena quota
}

impl RtThreadConfig {
    /// A config with `policy`, any core class, the kernel's choice of core, no watchdog, the
    /// default stack and no slab quota.
    pub const fn new(policy: SmtPolicy) -> Self {
        Self { smt_policy: policy as u8, core_class: CoreClass::Any as u8, flags: RT_FLAG_NO_IPI, core_hint: RT_CORE_AUTO, deadline_ns: 0, stack_bytes: 0, rt_slab_bytes: 0 }
    }

    /// Checks every field and gives back the typed policy and class. A watchdog flag needs a
    /// deadline (and a deadline without the flag arms it too: 0 is the only "off").
    pub fn validate(&self) -> Result<(SmtPolicy, CoreClass), RtError> {
        let policy = SmtPolicy::from_u8(self.smt_policy).ok_or(RtError::InvalidConfig)?;
        let class = CoreClass::from_u8(self.core_class).ok_or(RtError::InvalidConfig)?;
        if self.flags & !RT_FLAGS_KNOWN != 0 || (self.flags & RT_FLAG_WATCHDOG != 0 && self.deadline_ns == 0) {
            return Err(RtError::InvalidConfig);
        }
        if self.core_hint != RT_CORE_AUTO && self.core_hint as usize >= MAX_CPUS {
            return Err(RtError::InvalidConfig);
        }
        Ok((policy, class))
    }

    /// The stack to pre-commit: `stack_bytes` (or the default) in whole pages of `page`.
    pub fn stack_size(&self, page: usize) -> usize {
        let bytes = if self.stack_bytes == 0 { RT_STACK_DEFAULT } else { self.stack_bytes };
        bytes.div_ceil(page).max(1) * page
    }
}

impl Default for RtThreadConfig {
    fn default() -> Self {
        Self::new(SmtPolicy::ParkSibling)
    }
}

/// One logical CPU as `cpu_topology` reports it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuTopoEntry {
    pub core_id: u32,
    pub phys_core_id: u32,
    pub apic_id: u32,
    pub smt_idx: u8,
    pub core_class: u8,
    pub state: u8, // CpuRuntimeState
    pub online: u8,
}

impl CpuTopoEntry {
    pub fn runtime_state(&self) -> CpuRuntimeState {
        CpuRuntimeState::from_u8(self.state)
    }
    fn is_free(&self) -> bool {
        self.online != 0 && self.runtime_state() == CpuRuntimeState::OsJit
    }
}

/// Why a Hard-RT request was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtError {
    /// A field of the config is out of range, or the call does not fit its policy.
    InvalidConfig,
    /// No core (or pair) that fits is free right now.
    Busy,
    /// The machine has no SMT pair for `PairCoRun`.
    NoSmtPair,
    /// `DisableGlobal` was asked for while SMT siblings are online.
    SmtActive,
    /// No memory for the RT stack or the slab quota.
    NoMemory,
    /// No live RT thread has this handle.
    NoSuchThread,
    /// `rt_thread_join` ran out of time.
    TimedOut,
    /// The RT thread was stopped by a safety trap; its core is gone until the next boot.
    Faulted,
}

impl RtError {
    /// The negative errno the PAL returns.
    pub const fn errno(self) -> i32 {
        match self {
            Self::InvalidConfig => -22, // EINVAL
            Self::Busy => -16,          // EBUSY
            Self::NoSmtPair => -19,     // ENODEV
            Self::SmtActive => -1,      // EPERM
            Self::NoMemory => -12,      // ENOMEM
            Self::NoSuchThread => -3,   // ESRCH
            Self::TimedOut => -110,     // ETIMEDOUT
            Self::Faulted => -5,        // EIO
        }
    }
}

/// `(phys_core_id, smt_idx)` of an APIC id whose low `smt_shift` bits number the threads of a
/// core (CPUID leaf 0xB, level 0).
pub const fn smt_split(apic_id: u32, smt_shift: u32) -> (u32, u8) {
    let shift = if smt_shift > 31 { 31 } else { smt_shift };
    (apic_id >> shift, (apic_id & ((1u32 << shift) - 1)) as u8)
}

/// Which logical CPU becomes which core at boot.
#[derive(Clone, Copy, Debug)]
pub struct BootCorePlan {
    /// APIC ids by core id: the boot core is 0, the others follow in MADT order.
    pub apic: [u32; MAX_CPUS],
    pub phys: [u32; MAX_CPUS],
    pub smt_idx: [u8; MAX_CPUS],
    pub count: usize,
    /// `(position among the enabled CPUs, APIC id)` of each CPU left down because SMT is
    /// disabled for the whole machine.
    pub disabled: [(u32, u32); MAX_CPUS],
    pub disabled_count: usize,
    /// Enabled CPUs left out because the core table is full.
    pub dropped: usize,
}

/// Plans the cores from the enabled CPUs' APIC ids in MADT order. Every CPU is started, except
/// with `disable_smt`: then the first CPU seen of each physical core is (the boot core always
/// counts first for its own), and the others are listed in `disabled`.
///
/// Cost: O(n^2) in the enabled CPUs for the physical-core lookup, n <= 64.
pub fn plan_boot_cores(bsp_apic: u32, enabled: impl Iterator<Item = u32>, smt_shift: u32, disable_smt: bool) -> BootCorePlan {
    let mut plan = BootCorePlan { apic: [0; MAX_CPUS], phys: [0; MAX_CPUS], smt_idx: [0; MAX_CPUS], count: 1, disabled: [(0, 0); MAX_CPUS], disabled_count: 0, dropped: 0 };
    let (bsp_phys, bsp_smt) = smt_split(bsp_apic, smt_shift);
    plan.apic[0] = bsp_apic;
    plan.phys[0] = bsp_phys;
    plan.smt_idx[0] = bsp_smt;
    for (position, apic) in enabled.enumerate().filter(|&(_, apic)| apic != bsp_apic) {
        let (phys, smt) = smt_split(apic, smt_shift);
        if disable_smt && plan.phys[..plan.count].contains(&phys) {
            if plan.disabled_count < MAX_CPUS {
                plan.disabled[plan.disabled_count] = (position as u32, apic);
                plan.disabled_count += 1;
            }
            continue;
        }
        if plan.count < MAX_CPUS {
            plan.apic[plan.count] = apic;
            plan.phys[plan.count] = phys;
            plan.smt_idx[plan.count] = smt;
            plan.count += 1;
        } else {
            plan.dropped += 1;
        }
    }
    plan
}

/// The most logical CPUs one `select_rt_cores` parks (every other thread of one physical core).
pub const MAX_PARKED: usize = 8;

/// The cores one Hard-RT spawn takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtSelection {
    /// The core the (first) RT thread runs on.
    pub primary: u32,
    /// `PairCoRun`: the core the second thread runs on, on the same physical core.
    pub partner: u32,
    /// SMT siblings that are parked while the RT thread(s) run.
    pub parked: [u32; MAX_PARKED],
    pub parked_count: usize,
}

impl RtSelection {
    pub fn parked(&self) -> &[u32] {
        &self.parked[..self.parked_count]
    }
}

fn class_fits(e: &CpuTopoEntry, class: CoreClass) -> bool {
    // A CPU that does not know its class (`Any`) fits every request: the machine is uniform.
    class == CoreClass::Any || e.core_class == class as u8 || e.core_class == CoreClass::Any as u8
}

/// The online logical CPUs on `e`'s physical core, other than `e`.
fn siblings<'a>(topo: &'a [CpuTopoEntry], e: &CpuTopoEntry) -> impl Iterator<Item = &'a CpuTopoEntry> + 'a {
    let (phys, core) = (e.phys_core_id, e.core_id);
    topo.iter().filter(move |o| o.online != 0 && o.phys_core_id == phys && o.core_id != core)
}

/// Thread 1 of `e`'s physical core, when it is online.
fn smt_pair_of<'a>(topo: &'a [CpuTopoEntry], e: &CpuTopoEntry) -> Option<&'a CpuTopoEntry> {
    siblings(topo, e).find(|s| s.smt_idx == 1)
}

/// Resolves `cfg` against a topology snapshot. `pair` is a `rt_thread_spawn_pair` request (it
/// needs `PairCoRun`; a single spawn must not ask for it). Core 0, the boot core, is never
/// taken and never parked: it serves every device interrupt. Among the cores that fit, the
/// highest core id wins, so the low cores stay with the OS.
///
/// Cost: O(n^2) in the topology entries, n <= 64.
pub fn select_rt_cores(topo: &[CpuTopoEntry], cfg: &RtThreadConfig, pair: bool) -> Result<RtSelection, RtError> {
    let (policy, class) = cfg.validate()?;
    if pair != (policy == SmtPolicy::PairCoRun) {
        return Err(RtError::InvalidConfig);
    }
    let hinted = |e: &CpuTopoEntry| cfg.core_hint == RT_CORE_AUTO || e.core_id == cfg.core_hint;
    let candidate = |e: &CpuTopoEntry| e.core_id != 0 && e.is_free() && class_fits(e, class) && hinted(e);
    let mut sel = RtSelection { primary: RT_NO_CORE, partner: RT_NO_CORE, parked: [RT_NO_CORE; MAX_PARKED], parked_count: 0 };
    let mut by_id: [Option<&CpuTopoEntry>; MAX_CPUS] = [None; MAX_CPUS];
    for e in topo.iter().filter(|e| (e.core_id as usize) < MAX_CPUS) {
        by_id[e.core_id as usize] = Some(e);
    }
    let descending = || by_id.iter().rev().flatten().copied();
    match policy {
        SmtPolicy::AllowOsSibling => {
            let e = descending().find(|e| candidate(e)).ok_or(RtError::Busy)?;
            sel.primary = e.core_id;
        }
        SmtPolicy::DisableGlobal => {
            if topo.iter().any(|e| e.online != 0 && siblings(topo, e).next().is_some()) {
                return Err(RtError::SmtActive);
            }
            let e = descending().find(|e| candidate(e)).ok_or(RtError::Busy)?;
            sel.primary = e.core_id;
        }
        SmtPolicy::ParkSibling => {
            // Every online sibling must be free to park, and none may be the boot core.
            let parkable = |e: &CpuTopoEntry| siblings(topo, e).all(|s| s.core_id != 0 && s.is_free()) && siblings(topo, e).count() <= MAX_PARKED;
            let e = descending().find(|e| candidate(e) && parkable(e)).ok_or(RtError::Busy)?;
            sel.primary = e.core_id;
            for s in siblings(topo, e) {
                sel.parked[sel.parked_count] = s.core_id;
                sel.parked_count += 1;
            }
        }
        SmtPolicy::PairCoRun => {
            // A physical core with thread 0 and thread 1 online, neither of them the boot core.
            let pair_of = |e: &CpuTopoEntry| smt_pair_of(topo, e);
            let has_pair = topo.iter().any(|e| e.online != 0 && e.smt_idx == 0 && pair_of(e).is_some() && e.core_id != 0 && pair_of(e).is_some_and(|s| s.core_id != 0));
            if !has_pair {
                return Err(RtError::NoSmtPair);
            }
            let fits = |e: &CpuTopoEntry| {
                e.smt_idx == 0
                    && candidate(e)
                    && pair_of(e).is_some_and(|s| s.core_id != 0 && s.is_free() && class_fits(s, class))
                    && siblings(topo, e).filter(|s| s.smt_idx > 1).all(|s| s.core_id != 0 && s.is_free())
                    && siblings(topo, e).count() <= MAX_PARKED + 1
            };
            let e = descending().find(|e| fits(e)).ok_or(RtError::Busy)?;
            sel.primary = e.core_id;
            sel.partner = pair_of(e).map_or(RT_NO_CORE, |s| s.core_id);
            for s in siblings(topo, e).filter(|s| s.smt_idx > 1) {
                sel.parked[sel.parked_count] = s.core_id;
                sel.parked_count += 1;
            }
        }
    }
    Ok(sel)
}

/// A handle names one core's RT session: `generation << 16 | (core + 1)`, never 0.
pub const fn rt_handle(core: u32, generation: u64) -> u64 {
    generation << 16 | (core as u64 + 1)
}

/// The core a handle names, if it can name one.
pub const fn rt_handle_core(handle: u64) -> Option<u32> {
    let low = (handle & 0xFFFF) as u32;
    if low == 0 || low as usize > MAX_CPUS || handle >> 16 == 0 {
        None
    } else {
        Some(low - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine of `phys` physical cores of `threads` threads each, APIC ids adjacent.
    fn machine(phys: u32, threads: u32) -> ([CpuTopoEntry; MAX_CPUS], usize) {
        let shift = threads.trailing_zeros();
        let plan = plan_boot_cores(0, 0..phys * threads, shift, false);
        let mut topo = [CpuTopoEntry::default(); MAX_CPUS];
        for core in 0..plan.count {
            topo[core] = CpuTopoEntry { core_id: core as u32, phys_core_id: plan.phys[core], apic_id: plan.apic[core], smt_idx: plan.smt_idx[core], core_class: 0, state: 0, online: 1 };
        }
        (topo, plan.count)
    }

    fn cfg(policy: SmtPolicy) -> RtThreadConfig {
        RtThreadConfig::new(policy)
    }

    #[test]
    fn layout_and_handles() {
        use core::mem::{align_of, offset_of, size_of};
        assert_eq!(size_of::<RtThreadConfig>(), 32, "the config is ABI: 1+1+2+4+8+8+8");
        assert_eq!((offset_of!(RtThreadConfig, core_hint), offset_of!(RtThreadConfig, deadline_ns), offset_of!(RtThreadConfig, stack_bytes), offset_of!(RtThreadConfig, rt_slab_bytes)), (4, 8, 16, 24));
        assert_eq!((size_of::<CpuTopoEntry>(), align_of::<CpuTopoEntry>()), (16, 4));
        assert_eq!((offset_of!(CpuTopoEntry, smt_idx), offset_of!(CpuTopoEntry, state), offset_of!(CpuTopoEntry, online)), (12, 14, 15));
        let h = rt_handle(5, 7);
        assert_ne!(h, 0);
        assert_eq!(rt_handle_core(h), Some(5));
        assert_eq!(rt_handle_core(0), None, "0 is no handle");
        assert_eq!(rt_handle_core(6), None, "a handle has a generation");
        assert_eq!(rt_handle_core(1 << 16 | (MAX_CPUS as u64 + 1)), None, "beyond the core table");
        for state in [CpuRuntimeState::OsJit, CpuRuntimeState::Draining, CpuRuntimeState::HardRt, CpuRuntimeState::ParkedSibling, CpuRuntimeState::DisabledSmt] {
            assert_eq!(CpuRuntimeState::from_u8(state as u8), state);
        }
        assert_eq!(RtThreadConfig::default().smt_policy, SmtPolicy::ParkSibling as u8, "parking the sibling is the default");
        assert_eq!(cfg(SmtPolicy::ParkSibling).stack_size(4096), RT_STACK_DEFAULT);
        assert_eq!(RtThreadConfig { stack_bytes: 5000, ..cfg(SmtPolicy::ParkSibling) }.stack_size(4096), 8192, "whole pages");
    }

    #[test]
    fn invalid_config_is_rejected() {
        let (topo, n) = machine(4, 2);
        let t = &topo[..n];
        let bad = [
            RtThreadConfig { smt_policy: 4, ..cfg(SmtPolicy::ParkSibling) },
            RtThreadConfig { core_class: 3, ..cfg(SmtPolicy::ParkSibling) },
            RtThreadConfig { flags: 1 << 9, ..cfg(SmtPolicy::ParkSibling) },
            RtThreadConfig { flags: RT_FLAG_WATCHDOG, deadline_ns: 0, ..cfg(SmtPolicy::ParkSibling) },
            RtThreadConfig { core_hint: MAX_CPUS as u32, ..cfg(SmtPolicy::ParkSibling) },
        ];
        for c in bad {
            assert_eq!(select_rt_cores(t, &c, false), Err(RtError::InvalidConfig), "{c:?}");
        }
        assert_eq!(select_rt_cores(t, &cfg(SmtPolicy::PairCoRun), false), Err(RtError::InvalidConfig), "a single spawn cannot co-run a pair");
        assert_eq!(select_rt_cores(t, &cfg(SmtPolicy::ParkSibling), true), Err(RtError::InvalidConfig), "a pair spawn needs PairCoRun");
        let ok = RtThreadConfig { flags: RT_FLAG_WATCHDOG | RT_FLAG_NO_IPI | RT_FLAG_VERIFY_O3, deadline_ns: 1_000_000, ..cfg(SmtPolicy::ParkSibling) };
        assert!(select_rt_cores(t, &ok, false).is_ok());
        assert_eq!(RtError::InvalidConfig.errno(), -22);
        assert_eq!(RtError::TimedOut.errno(), -110);
    }

    #[test]
    fn boot_plan_smt_siblings_and_disable_global() {
        // 2 physical cores of 2 threads: everything starts.
        let plan = plan_boot_cores(0, [0, 1, 2, 3].into_iter(), 1, false);
        assert_eq!((plan.count, plan.disabled_count), (4, 0));
        assert_eq!((&plan.phys[..4], &plan.smt_idx[..4]), (&[0, 0, 1, 1][..], &[0, 1, 0, 1][..]), "adjacent APIC ids share a core");
        // SMT off: one thread per physical core.
        let plan = plan_boot_cores(0, [0, 1, 2, 3].into_iter(), 1, true);
        assert_eq!((plan.count, &plan.apic[..2]), (2, &[0, 2][..]));
        assert_eq!(&plan.disabled[..plan.disabled_count], &[(1, 1), (3, 3)], "(position, apic) of each sibling left down");
        // The split order firmware also uses (all thread 0s, then all thread 1s).
        let split: [u32; 8] = [0, 2, 4, 6, 1, 3, 5, 7];
        let plan = plan_boot_cores(0, split.iter().copied(), 1, true);
        assert_eq!((plan.count, &plan.apic[..4], plan.disabled_count), (4, &[0, 2, 4, 6][..], 4));
        // A boot core that is thread 1 keeps its physical core: its thread 0 is the one left down.
        let plan = plan_boot_cores(1, [0, 1, 2, 3].into_iter(), 1, true);
        assert_eq!((plan.count, &plan.apic[..2], &plan.disabled[..plan.disabled_count]), (2, &[1, 2][..], &[(0, 0), (3, 3)][..]));
        // Without SMT nothing is ever left down.
        let plan = plan_boot_cores(0, 0..16u32, 0, true);
        assert_eq!((plan.count, plan.disabled_count, plan.smt_idx[15], plan.phys[15]), (16, 0, 0, 15));
        // The table fills.
        let plan = plan_boot_cores(0, 0..70u32, 0, false);
        assert_eq!((plan.count, plan.dropped), (MAX_CPUS, 70 - MAX_CPUS));
    }

    #[test]
    fn park_sibling_finds_and_parks_the_sibling() {
        let (topo, n) = machine(2, 2); // cores 0,1 on phys 0; cores 2,3 on phys 1
        let sel = select_rt_cores(&topo[..n], &cfg(SmtPolicy::ParkSibling), false).unwrap();
        assert_eq!((sel.primary, sel.parked()), (3, &[2][..]), "the highest core, its sibling parked");
        // Core 1's sibling is the boot core: never parked, so core 1 is never a ParkSibling core.
        let mut t = topo;
        t[2].state = CpuRuntimeState::HardRt as u8;
        assert_eq!(select_rt_cores(&t[..n], &cfg(SmtPolicy::ParkSibling), false), Err(RtError::Busy));
        assert_eq!(select_rt_cores(&t[..n], &RtThreadConfig { core_hint: 1, ..cfg(SmtPolicy::ParkSibling) }, false), Err(RtError::Busy));
        // A sibling that is busy elsewhere blocks parking; an offline one needs no parking.
        let mut t = topo;
        t[2].online = 0;
        let sel = select_rt_cores(&t[..n], &cfg(SmtPolicy::ParkSibling), false).unwrap();
        assert_eq!((sel.primary, sel.parked_count), (3, 0));
        // No SMT: nothing to park.
        let (topo, n) = machine(4, 1);
        let sel = select_rt_cores(&topo[..n], &cfg(SmtPolicy::ParkSibling), false).unwrap();
        assert_eq!((sel.primary, sel.parked_count), (3, 0));
        // A single core machine has nothing but the boot core.
        let (topo, _) = machine(1, 1);
        assert_eq!(select_rt_cores(&topo[..1], &cfg(SmtPolicy::ParkSibling), false), Err(RtError::Busy));
    }

    #[test]
    fn pair_co_run_takes_both_threads_of_one_core() {
        let (topo, n) = machine(3, 2);
        let sel = select_rt_cores(&topo[..n], &cfg(SmtPolicy::PairCoRun), true).unwrap();
        assert_eq!((sel.primary, sel.partner, sel.parked_count), (4, 5, 0));
        assert_eq!(topo[sel.primary as usize].phys_core_id, topo[sel.partner as usize].phys_core_id);
        // Busy: the next pair down.
        let mut t = topo;
        t[5].state = CpuRuntimeState::HardRt as u8;
        let sel = select_rt_cores(&t[..n], &cfg(SmtPolicy::PairCoRun), true).unwrap();
        assert_eq!((sel.primary, sel.partner), (2, 3));
        // The boot core's pair is never taken.
        t[3].state = CpuRuntimeState::ParkedSibling as u8;
        assert_eq!(select_rt_cores(&t[..n], &cfg(SmtPolicy::PairCoRun), true), Err(RtError::Busy));
        // No SMT at all, or only the boot core's pair: there is no pair to give.
        let (topo, n) = machine(4, 1);
        assert_eq!(select_rt_cores(&topo[..n], &cfg(SmtPolicy::PairCoRun), true), Err(RtError::NoSmtPair));
        let (topo, n) = machine(1, 2);
        assert_eq!(select_rt_cores(&topo[..n], &cfg(SmtPolicy::PairCoRun), true), Err(RtError::NoSmtPair));
        // 4-way SMT: threads 2 and 3 are parked beside the pair.
        let (topo, n) = machine(2, 4);
        let sel = select_rt_cores(&topo[..n], &cfg(SmtPolicy::PairCoRun), true).unwrap();
        assert_eq!((sel.primary, sel.partner, sel.parked()), (4, 5, &[6, 7][..]));
    }

    #[test]
    fn allow_os_sibling_and_disable_global() {
        let (topo, n) = machine(2, 2);
        let sel = select_rt_cores(&topo[..n], &cfg(SmtPolicy::AllowOsSibling), false).unwrap();
        assert_eq!((sel.primary, sel.parked_count), (3, 0), "the sibling keeps running OsJit");
        // Core 1 shares the boot core's physical core: AllowOsSibling may take it.
        let sel = select_rt_cores(&topo[..n], &RtThreadConfig { core_hint: 1, ..cfg(SmtPolicy::AllowOsSibling) }, false).unwrap();
        assert_eq!(sel.primary, 1);
        assert_eq!(select_rt_cores(&topo[..n], &RtThreadConfig { core_hint: 0, ..cfg(SmtPolicy::AllowOsSibling) }, false), Err(RtError::Busy), "never the boot core");
        // DisableGlobal refuses while siblings are online.
        assert_eq!(select_rt_cores(&topo[..n], &cfg(SmtPolicy::DisableGlobal), false), Err(RtError::SmtActive));
        // A machine booted with SMT off: one thread per physical core online, the rest disabled.
        let plan = plan_boot_cores(0, 0..8u32, 1, true);
        let mut topo = [CpuTopoEntry::default(); MAX_CPUS];
        for core in 0..plan.count {
            topo[core] = CpuTopoEntry { core_id: core as u32, phys_core_id: plan.phys[core], apic_id: plan.apic[core], smt_idx: plan.smt_idx[core], core_class: 0, state: 0, online: 1 };
        }
        for (i, &(_, apic)) in plan.disabled[..plan.disabled_count].iter().enumerate() {
            let (phys, smt) = smt_split(apic, 1);
            topo[plan.count + i] = CpuTopoEntry { core_id: (plan.count + i) as u32, phys_core_id: phys, apic_id: apic, smt_idx: smt, core_class: 0, state: CpuRuntimeState::DisabledSmt as u8, online: 0 };
        }
        let n = plan.count + plan.disabled_count;
        let sel = select_rt_cores(&topo[..n], &cfg(SmtPolicy::DisableGlobal), false).unwrap();
        assert_eq!((sel.primary, sel.parked_count), (3, 0));
        assert!(topo[..n].iter().filter(|e| e.online == 0).all(|e| e.runtime_state() == CpuRuntimeState::DisabledSmt && e.smt_idx == 1));
        assert_eq!(select_rt_cores(&topo[..n], &cfg(SmtPolicy::PairCoRun), true), Err(RtError::NoSmtPair));
    }

    #[test]
    fn core_class_filtering() {
        // A big.LITTLE machine: cores 0..3 little, 4..5 big, no SMT.
        let (mut topo, n) = machine(6, 1);
        for e in &mut topo[..n] {
            e.core_class = if e.core_id >= 4 { CoreClass::Big as u8 } else { CoreClass::Little as u8 };
        }
        let big = RtThreadConfig { core_class: CoreClass::Big as u8, ..cfg(SmtPolicy::ParkSibling) };
        let little = RtThreadConfig { core_class: CoreClass::Little as u8, ..cfg(SmtPolicy::ParkSibling) };
        assert_eq!(select_rt_cores(&topo[..n], &big, false).unwrap().primary, 5);
        assert_eq!(select_rt_cores(&topo[..n], &little, false).unwrap().primary, 3);
        topo[4].state = CpuRuntimeState::HardRt as u8;
        topo[5].state = CpuRuntimeState::HardRt as u8;
        assert_eq!(select_rt_cores(&topo[..n], &big, false), Err(RtError::Busy), "no big core left: a little one is not taken instead");
        // A machine that does not know its classes fits every request.
        let (topo, n) = machine(2, 1);
        assert_eq!(select_rt_cores(&topo[..n], &big, false).unwrap().primary, 1);
    }
}
