//! Per-CPU state, reached through `IA32_GS_BASE`. `IA32_FS_BASE` is left alone: it belongs to
//! the Relax thread-local fast path (`fs:[off]`).

use super::{rdmsr, wrmsr, MSR_GS_BASE};
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use makepad_os_core::hal::CoreRole;
use makepad_os_core::lockdep::LockCheckState;
use makepad_os_core::rt::CpuRuntimeState;
use makepad_os_core::slab::MAX_CPUS;
use makepad_os_usb_class::telemetry::CoreAccount;

/// The RT topology snapshot excludes a core that still owns a VMCS. A claim
/// can race the snapshot, so the switch to idle also clears any late owner.
pub struct CpuRuntime {
    state: AtomicU8,
    pub active_vmcs_pa: AtomicU64,
}

impl CpuRuntime {
    pub fn load(&self, order: Ordering) -> u8 {
        let state = self.state.load(order);
        if state == CpuRuntimeState::OsJit as u8 && self.active_vmcs_pa.load(Ordering::Acquire) != 0 {
            return CpuRuntimeState::Draining as u8;
        }
        state
    }

    pub fn store(&self, state: u8, order: Ordering) {
        self.state.store(state, order);
    }

    pub fn accepts_vmcs(&self) -> bool {
        self.state.load(Ordering::Acquire) == CpuRuntimeState::OsJit as u8
    }
}

/// One core's kernel state. Every field is atomic so the table can be a plain shared `static`;
/// most are written by their own core only.
#[repr(C, align(64))]
pub struct CpuLocal {
    /// Address of this struct: `gs:[0]`, so `cpu_local()` is one load.
    pub self_ptr: AtomicU64,
    pub core_id: AtomicU32,
    pub apic_id: AtomicU32,
    pub role: AtomicU8,
    pub online: AtomicBool,
    pub in_rt_mode: AtomicBool,
    pub rt_fault_hook_active: AtomicBool,
    pub preempt_count: AtomicU32,
    pub rt_last_reason: AtomicU32,
    pub rt_tick: AtomicU64,
    pub rt_fault_count: AtomicU64,
    pub ipi_received: AtomicU64,
    pub tlb_shootdown_count: AtomicU64,
    /// Busy and idle time and context switches, written by this core only.
    pub account: CoreAccount,
    pub current_tid: AtomicU64,
    pub idle_tid: AtomicU64,
    pub kernel_stack_top: AtomicU64,
    pub fault_stack_top: AtomicU64,
    pub nmi_stack_top: AtomicU64,
    pub df_stack_top: AtomicU64,
    pub mc_stack_top: AtomicU64,
    pub irq_stack_top: AtomicU64,
    pub fault_probe_rip: AtomicU64,
    pub fault_probe_cr2: AtomicU64,
    pub fault_probe_err: AtomicU64,
    pub fault_probe_vec: AtomicU64,
    // --- topology and the Hard-RT state machine (`sched::rt`) ---
    /// `apic_id >> smt_shift`: the logical CPUs of one physical core share it.
    pub phys_core_id: AtomicU32,
    /// This CPU's thread number within its physical core.
    pub smt_idx: AtomicU8,
    /// `CoreClass` as CPUID reports it (`Any` on a CPU that is not hybrid).
    pub core_class: AtomicU8,
    /// `CpuRuntimeState`. Only `OsJit` cores take threads, steals and wake-ups.
    pub runtime_state: CpuRuntime,
    /// Set by `rt_thread_stop`; the RT thread polls it (`rt_should_stop`). Never an IPI.
    pub rt_stop_requested: AtomicBool,
    /// The RT session that holds this core (its own thread, or the one it is parked for); 0
    /// when none.
    pub rt_owner_handle: AtomicU64,
    /// `PairCoRun`: the core that runs the other thread of the pair; `u32::MAX` when none.
    pub rt_paired_sibling: AtomicU32,
    // --- x86_64 hardware hypervisor state (`arch::x86_64::{svm, vmx, vmm}`) ---
    pub hv_enabled: AtomicBool,
    pub hv_pending_vmclear_pa: AtomicU64,
    pub hv_asid_gen: AtomicU64,
    pub hv_next_asid: AtomicU32,
    pub hv_host_area_pa: AtomicU64,
    pub hv_host_vmcb_pa: AtomicU64,
    pub lock_state: LockCheckState,
    /// Written only by this CPU with interrupts disabled.
    pub timer_enabled: AtomicBool,
    pub timer_deadline_ns: AtomicU64,
}

impl CpuLocal {
    const fn new() -> Self {
        Self {
            self_ptr: AtomicU64::new(0),
            core_id: AtomicU32::new(0),
            apic_id: AtomicU32::new(0),
            role: AtomicU8::new(CoreRole::OsJit as u8),
            online: AtomicBool::new(false),
            in_rt_mode: AtomicBool::new(false),
            rt_fault_hook_active: AtomicBool::new(false),
            preempt_count: AtomicU32::new(0),
            rt_last_reason: AtomicU32::new(0),
            rt_tick: AtomicU64::new(0),
            rt_fault_count: AtomicU64::new(0),
            ipi_received: AtomicU64::new(0),
            tlb_shootdown_count: AtomicU64::new(0),
            account: CoreAccount::new(),
            current_tid: AtomicU64::new(0),
            idle_tid: AtomicU64::new(0),
            kernel_stack_top: AtomicU64::new(0),
            fault_stack_top: AtomicU64::new(0),
            nmi_stack_top: AtomicU64::new(0),
            df_stack_top: AtomicU64::new(0),
            mc_stack_top: AtomicU64::new(0),
            irq_stack_top: AtomicU64::new(0),
            fault_probe_rip: AtomicU64::new(0),
            fault_probe_cr2: AtomicU64::new(0),
            fault_probe_err: AtomicU64::new(0),
            fault_probe_vec: AtomicU64::new(0),
            phys_core_id: AtomicU32::new(0),
            smt_idx: AtomicU8::new(0),
            core_class: AtomicU8::new(0),
            runtime_state: CpuRuntime { state: AtomicU8::new(CpuRuntimeState::OsJit as u8), active_vmcs_pa: AtomicU64::new(0) },
            rt_stop_requested: AtomicBool::new(false),
            rt_owner_handle: AtomicU64::new(0),
            rt_paired_sibling: AtomicU32::new(u32::MAX),
            hv_enabled: AtomicBool::new(false),
            hv_pending_vmclear_pa: AtomicU64::new(0),
            hv_asid_gen: AtomicU64::new(1),
            hv_next_asid: AtomicU32::new(1),
            hv_host_area_pa: AtomicU64::new(0),
            hv_host_vmcb_pa: AtomicU64::new(0),
            lock_state: LockCheckState::new(),
            timer_enabled: AtomicBool::new(false),
            timer_deadline_ns: AtomicU64::new(u64::MAX),
        }
    }

    pub fn role(&self) -> CoreRole {
        CoreRole::from_u8(self.role.load(Ordering::Relaxed))
    }

    pub fn id(&self) -> u32 {
        self.core_id.load(Ordering::Relaxed)
    }

    pub fn runtime_state(&self) -> CpuRuntimeState {
        let state = CpuRuntimeState::from_u8(self.runtime_state.state.load(Ordering::Acquire));
        // A failed VMCLEAR on the way to idle must never let the idle thread
        // acknowledge an RT handoff. The manager bounds and unwinds the wait.
        if matches!(state, CpuRuntimeState::Draining) && self.runtime_state.active_vmcs_pa.load(Ordering::Acquire) != 0
            && self.current_tid.load(Ordering::Relaxed) == self.idle_tid.load(Ordering::Relaxed) {
            return CpuRuntimeState::OsJit;
        }
        state
    }
}

pub static CPU_LOCALS: [CpuLocal; MAX_CPUS] = [const { CpuLocal::new() }; MAX_CPUS];

static BSP_READY: AtomicBool = AtomicBool::new(false);
static CPU_COUNT: AtomicU32 = AtomicU32::new(1);

/// Points this core's `GS_BASE` at its `CpuLocal`. Call after the segment registers were
/// reloaded: loading a null selector into GS clears the base.
pub fn install(core_id: u32, apic_id: u32) {
    let cpu = &CPU_LOCALS[core_id as usize];
    let addr = cpu as *const CpuLocal as u64;
    cpu.self_ptr.store(addr, Ordering::Relaxed);
    cpu.core_id.store(core_id, Ordering::Relaxed);
    cpu.apic_id.store(apic_id, Ordering::Relaxed);
    unsafe { wrmsr(MSR_GS_BASE, addr) };
    if core_id == 0 {
        makepad_os_core::sync::install_rt_mode_hook(x64_in_rt_mode);
        BSP_READY.store(true, Ordering::Release);
    }
}

/// False only in the first moments of boot, before the boot core installed its `GS_BASE`.
/// This is the cheap check for paths that only run once every core is up (the heap, the
/// scheduler); a fault handler asks `ready_here`.
pub fn ready() -> bool {
    BSP_READY.load(Ordering::Acquire)
}

/// Has the calling core installed its own `GS_BASE`? An application processor that faults
/// between its trampoline and `install` has not, and `cpu_local()` there would read through a
/// null base. One `rdmsr`: for fault and fatal paths only.
pub fn ready_here() -> bool {
    ready() && rdmsr(MSR_GS_BASE) != 0
}

/// Once all CPUs are online their GS bases are installed. During bring-up an AP
/// can take an exception before install(), so check this core's GS_BASE first.
#[inline(always)]
pub fn try_cpu_local() -> Option<&'static CpuLocal> {
    if super::smp::smp_done() || ready_here() {
        Some(cpu_local())
    } else {
        None
    }
}

fn x64_in_rt_mode() -> bool {
    try_cpu_local().is_some_and(|c| c.in_rt_mode.load(Ordering::Acquire))
}

/// The calling core's id, if it has its per-CPU state yet.
pub fn core_id_checked() -> Option<u32> {
    ready_here().then(|| cpu_local().id())
}

/// Once every CPU has installed GS_BASE, obtain the local ID without reading an MSR.
#[inline(always)]
pub fn try_cpu_id() -> Option<usize> {
    if !super::smp::smp_done() {
        return None;
    }
    let id = cpu_local().id() as usize;
    (id < MAX_CPUS).then_some(id)
}

#[inline]
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one GS-relative load"))]
pub fn cpu_local() -> &'static CpuLocal {
    let ptr: u64;
    unsafe {
        asm!("mov {}, gs:[0]", out(reg) ptr, options(nostack, preserves_flags, readonly));
        &*(ptr as *const CpuLocal)
    }
}

pub fn cpu(core_id: u32) -> &'static CpuLocal {
    &CPU_LOCALS[core_id as usize]
}

pub fn core_id() -> u32 {
    if ready() {
        cpu_local().id()
    } else {
        0
    }
}

#[cfg(feature = "selftest")]
pub fn gs_base() -> u64 {
    rdmsr(MSR_GS_BASE)
}

pub fn cpu_count() -> u32 {
    CPU_COUNT.load(Ordering::Acquire)
}

pub fn set_cpu_count(n: u32) {
    CPU_COUNT.store(n, Ordering::Release);
}
