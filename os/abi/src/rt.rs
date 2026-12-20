/// Maximum number of logical CPUs addressable by the kernel.
pub const MAX_CPUS: usize = 64;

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
    pub fn is_free(&self) -> bool {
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
