//! Clean-room Apple Silicon M1–M5 EL2 SMP bring-up, per-CPU state, spinlocks, and guest
//! `CPU_START` secondary launch interception (spec §§4.3, 9.4.2 & 9.6.4).
use crate::{
    adt_live::{LivePlatformMap, MAX_CPUS},
    entry::{self, GuestFrame, EXIT_FAULT_PAUSED, EXIT_HVC_STOP, EXIT_YIELD_POLL},
    hv_log,
    mmu_el2::El2MmuConfig,
    sptm::SPTM,
    watch::{self, KernelCntvState, SyncCell, SysRegShadow},
};
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Simple non-reentrant EL2 spinlock protecting shared hypervisor state (SPTM, vUART, trace ring).
pub struct El2Lock(AtomicBool);

impl El2Lock {
    pub const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    #[inline]
    pub fn lock(&self) -> El2LockGuard<'_> {
        while self
            .0
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.0.load(Ordering::Relaxed) {
                core::hint::spin_loop();
            }
        }
        El2LockGuard { lock: self }
    }
}

pub struct El2LockGuard<'a> {
    lock: &'a El2Lock,
}

impl Drop for El2LockGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.0.store(false, Ordering::Release);
    }
}

/// Serializes shared `SPTM`/`TXM`, `VuartState`, and shared MMIO shadow mutations across cores.
pub static SPTM_LOCK: El2Lock = El2Lock::new();
/// Leaf lock serializing hot-pluggable Stage-2 `WatchTable` mutations and trap lookups across cores.
/// Lock order: `SPTM_LOCK` -> `WATCH_LOCK` (never calls `hv_log!` or acquires any other lock).
pub static WATCH_LOCK: El2Lock = El2Lock::new();
/// Serializes multi-producer console & trace-ring appends across cores.
pub static TRACE_LOCK: El2Lock = El2Lock::new();
/// Set by the boot CPU on guest pause/reset/reload so secondary cores park cleanly back in EL2 `wfe`.
pub static SMP_STOP_ALL: AtomicBool = AtomicBool::new(false);
/// Set by the boot CPU right before self-hotload (`exec_self_kexec`) so secondaries return to
/// Stage-1 v16's resident `stage1_secondary_park` loop outside `apple_hv` RAM.
pub static SMP_PARK_FOR_KEXEC: AtomicBool = AtomicBool::new(false);
static STAGE1_ENTRY_CELL_PA: AtomicU64 = AtomicU64::new(0);
static STAGE1_PARK_PA: AtomicU64 = AtomicU64::new(0);

/// Per-CPU EL2 state exclusively owned by core `cpu_id` (cache-line aligned to prevent false sharing).
#[repr(C, align(64))]
pub struct PerCpu {
    pub el2_online: AtomicBool,
    pub guest_started: AtomicBool,
    pub launch_pending: AtomicBool,
    pub ipi_queued: AtomicBool,
    pub ipi_pending: AtomicBool,
    pub mpidr: AtomicU64,
    pub kernel_cntv: KernelCntvState,
    pub kernel_cntkctl: u64,
    pub slice_deadline: u64,
    pub pmcr0_guest_cnt: u64,
    pub pmcr0_paused: bool,
    pub pmcr0_shadow_fallback: u64,
    pub pmc_saved_imode: u64,
    pub pmc_pending: bool,
    pub upmc_pending: bool,
    pub sprr_regs: [u64; 3],
    pub clpc_regs: [u64; 32],
    pub s36_c15_c0: [u64; 2],
    pub sysreg_shadows: [SysRegShadow; 64],
    pub guest_frame: GuestFrame,
}

impl PerCpu {
    const DEFAULT_SPRR: [u64; 3] = [0x2010_0020_3010_0000, 0x2020_a506_f020_f0e0, 0];

    pub const fn new() -> Self {
        Self {
            el2_online: AtomicBool::new(false),
            guest_started: AtomicBool::new(false),
            launch_pending: AtomicBool::new(false),
            ipi_queued: AtomicBool::new(false),
            ipi_pending: AtomicBool::new(false),
            mpidr: AtomicU64::new(0),
            kernel_cntv: KernelCntvState::new(),
            kernel_cntkctl: 0,
            slice_deadline: 0,
            pmcr0_guest_cnt: 0,
            pmcr0_paused: false,
            pmcr0_shadow_fallback: 0,
            pmc_saved_imode: 0x4 << 8,
            pmc_pending: false,
            upmc_pending: false,
            sprr_regs: Self::DEFAULT_SPRR,
            clpc_regs: [0; 32],
            s36_c15_c0: [0; 2],
            sysreg_shadows: [SysRegShadow::EMPTY; 64],
            guest_frame: GuestFrame::ZERO,
        }
    }

    pub fn reset_per_boot(&mut self) {
        self.guest_started.store(false, Ordering::Release);
        self.launch_pending.store(false, Ordering::Release);
        self.ipi_queued.store(false, Ordering::Release);
        self.ipi_pending.store(false, Ordering::Release);
        self.kernel_cntv = KernelCntvState::new();
        self.kernel_cntkctl = 0;
        self.slice_deadline = 0;
        self.pmcr0_guest_cnt = 0;
        self.pmcr0_paused = false;
        self.pmcr0_shadow_fallback = 0;
        self.pmc_saved_imode = 0x4 << 8;
        self.pmc_pending = false;
        self.upmc_pending = false;
        self.sprr_regs = Self::DEFAULT_SPRR;
        self.clpc_regs = [0; 32];
        self.s36_c15_c0 = [0; 2];
        self.sysreg_shadows = [SysRegShadow::EMPTY; 64];
    }

    pub fn sysreg_shadow_read(&self, key: u16) -> u64 {
        let ck = watch::canonical_sysreg_key(key);
        if let Some(s) = self.sysreg_shadows.iter().find(|s| s.valid && s.key == ck) {
            return s.val;
        }
        // SIQ_CFG_EL1 (`S3_4_C15_C10_4`) defaults to 2 (normal EL1 IRQ delivery, spec §2.2).
        if ck == makepad_os_apple_core::apple_hv_s2::SysRegIss::key(3, 4, 15, 10, 4) {
            return 2;
        }
        0
    }

    pub fn sysreg_shadow_write(&mut self, key: u16, val: u64) {
        let ck = watch::canonical_sysreg_key(key);
        if let Some(s) = self.sysreg_shadows.iter_mut().find(|s| s.valid && s.key == ck) {
            s.val = val;
            return;
        }
        if let Some(s) = self.sysreg_shadows.iter_mut().find(|s| !s.valid) {
            *s = SysRegShadow { key: ck, val, valid: true };
        }
    }
}

pub static PER_CPU: [SyncCell<PerCpu>; MAX_CPUS] = [const { SyncCell::new(PerCpu::new()) }; MAX_CPUS];

#[inline]
pub fn pcpu_ref(cpu_id: usize) -> &'static PerCpu {
    let idx = cpu_id.min(MAX_CPUS - 1);
    // SAFETY: `PER_CPU` is statically allocated; atomic fields are safe to read cross-core.
    unsafe { &*PER_CPU[idx].get() }
}

/// Returns mutable access to `PER_CPU[cpu_id]`.
///
/// # Safety
/// Caller MUST execute on core `cpu_id` (or before secondaries are launched into guest mode).
#[inline]
pub unsafe fn pcpu_mut(cpu_id: usize) -> &'static mut PerCpu {
    let idx = cpu_id.min(MAX_CPUS - 1);
    &mut *PER_CPU[idx].get()
}

/// Per-secondary 32 KiB EL2 stacks in `.bss` (16 KiB aligned).
#[repr(C, align(16384))]
struct SecondaryStacks([[u8; 32768]; MAX_CPUS]);
static SECONDARY_STACKS: SyncCell<SecondaryStacks> = SyncCell::new(SecondaryStacks([[0; 32768]; MAX_CPUS]));

/// Physical-address boot handoff block read by `hv_secondary_el2_entry` with MMU & caches OFF.
#[repr(C, align(64))]
pub struct SecondaryBootInfo {
    pub el2_mair: u64,
    pub el2_tcr: u64,
    pub el2_ttbr0: u64,
    pub el2_sctlr: u64,
    pub cpu_count: u64,
    pub mpidrs: [u64; MAX_CPUS],
    pub stack_tops: [u64; MAX_CPUS],
}

const _: () = assert!(core::mem::offset_of!(SecondaryBootInfo, el2_mair) == 0x00);
const _: () = assert!(core::mem::offset_of!(SecondaryBootInfo, el2_tcr) == 0x08);
const _: () = assert!(core::mem::offset_of!(SecondaryBootInfo, el2_ttbr0) == 0x10);
const _: () = assert!(core::mem::offset_of!(SecondaryBootInfo, el2_sctlr) == 0x18);
const _: () = assert!(core::mem::offset_of!(SecondaryBootInfo, cpu_count) == 0x20);
const _: () = assert!(core::mem::offset_of!(SecondaryBootInfo, mpidrs) == 0x28);
const _: () = assert!(core::mem::offset_of!(SecondaryBootInfo, stack_tops) == 0xa8);
const _: () = assert!(core::mem::offset_of!(SecondaryBootInfo, stack_tops) == 0x28 + MAX_CPUS * 8);

#[no_mangle]
pub static SECONDARY_BOOT_INFO: SyncCell<SecondaryBootInfo> = SyncCell::new(SecondaryBootInfo {
    el2_mair: 0,
    el2_tcr: 0,
    el2_ttbr0: 0,
    el2_sctlr: 0,
    cpu_count: 0,
    mpidrs: [0; MAX_CPUS],
    stack_tops: [0; MAX_CPUS],
});

/// Snapshot of guest `EL12` + `EL2` state captured when XNU writes PMGR `CPU_START` (spec §9.4.2).
#[derive(Clone, Copy)]
struct SecondaryGuestLaunch {
    ttbr0_el12: u64,
    ttbr1_el12: u64,
    tcr_el12: u64,
    mair_el12: u64,
    amair_el12: u64,
    contextidr_el12: u64,
    cpacr_el12: u64,
    vbar_el12: u64,
    sctlr_el12: u64,
    hcr_el2: u64,
    vtcr_el2: u64,
    vttbr_el2: u64,
    mdcr_el2: u64,
    actlr_el2: u64,
    cnthctl_el2: u64,
    cntvoff_el2: u64,
    kernel_entry: u64,
    bootargs_va: u64,
    bootstrap_va: u64,
}

impl SecondaryGuestLaunch {
    const ZERO: Self = Self {
        ttbr0_el12: 0,
        ttbr1_el12: 0,
        tcr_el12: 0,
        mair_el12: 0,
        amair_el12: 0,
        contextidr_el12: 0,
        cpacr_el12: 0,
        vbar_el12: 0,
        sctlr_el12: 0,
        hcr_el2: 0,
        vtcr_el2: 0,
        vttbr_el2: 0,
        mdcr_el2: 0,
        actlr_el2: 0,
        cnthctl_el2: 0,
        cntvoff_el2: 0,
        kernel_entry: 0,
        bootargs_va: 0,
        bootstrap_va: 0,
    };
}

static GUEST_LAUNCH: SyncCell<SecondaryGuestLaunch> = SyncCell::new(SecondaryGuestLaunch::ZERO);

/// Resolves a target hardware affinity `(aff1 << 8) | aff0` to its `cpu_id` slot in `PER_CPU`.
pub fn cpu_id_for_aff(live: &LivePlatformMap, aff16: u64) -> Option<usize> {
    let want = aff16 & 0xffff;
    for i in 0..live.cpu_count.min(MAX_CPUS) {
        if (live.cpus[i].mpidr & 0xffff) == want {
            return Some(i);
        }
    }
    None
}

/// Resets per-boot state across all CPUs and parks any running secondaries back into EL2 `wfe`.
pub fn reset_all_cpus_per_boot(live: &LivePlatformMap) {
    SMP_STOP_ALL.store(true, Ordering::Release);
    // SAFETY: wake any secondary waiting in `wfe`.
    unsafe { asm!("dsb sy", "sev", options(nostack)) };
    // Wait briefly for any running secondary cores to exit guest mode cleanly.
    let deadline = entry::cntpct().saturating_add(entry::cntfrq() / 20);
    while entry::cntpct() < deadline {
        let any_running = (0..live.cpu_count.min(MAX_CPUS))
            .any(|i| i != live.boot_cpu_idx && pcpu_ref(i).guest_started.load(Ordering::Acquire));
        if !any_running {
            break;
        }
        core::hint::spin_loop();
    }
    for i in 0..MAX_CPUS {
        // SAFETY: secondaries are parked in `wfe` (or offline) with `launch_pending == false`.
        unsafe { pcpu_mut(i).reset_per_boot() };
    }
    SMP_STOP_ALL.store(false, Ordering::Release);
}

/// Hands all online secondary CPUs back to Stage-1 v16's resident `stage1_secondary_park` loop
/// prior to `exec_self_kexec` so the replacement `apple_hv` image can overwrite our RAM safely.
pub fn park_secondaries_for_kexec(live: &LivePlatformMap) {
    reset_all_cpus_per_boot(live);
    let cell = STAGE1_ENTRY_CELL_PA.load(Ordering::Acquire);
    let park = STAGE1_PARK_PA.load(Ordering::Acquire);
    if cell == 0 || park == 0 {
        return;
    }
    // SAFETY: Stage-1 v16 writable trampoline cell; cleared and cleaned to PoC before parking cores.
    unsafe { core::ptr::write_volatile(cell as *mut u64, 0) };
    entry::clean_invalidate_dcache(cell, 8);
    SMP_PARK_FOR_KEXEC.store(true, Ordering::Release);
    // SAFETY: wake parked EL2 secondaries so they jump into Stage-1's resident park loop.
    unsafe { asm!("dsb sy", "sev", options(nostack)) };
    let deadline = entry::cntpct().saturating_add(entry::cntfrq() / 20);
    while entry::cntpct() < deadline {
        let any_in_hv = (0..live.cpu_count.min(MAX_CPUS))
            .any(|i| i != live.boot_cpu_idx && pcpu_ref(i).el2_online.load(Ordering::Acquire));
        if !any_in_hv {
            break;
        }
        core::hint::spin_loop();
    }
}

/// Wakes all physical secondary CPUs into EL2 and parks them in our `wfe` launch loop.
///
/// Supports both:
/// 1. Stage-1 v16+ locked-`RVBAR` secondary EL2 trampoline (`stage1_sec_entry_pa != 0`), and
/// 2. Unlocked `RVBAR` direct programming (M1–M3 / unlocked hardware).
///
/// Returns `(woken_count, total_secondaries)`.
pub fn wake_secondaries_at_boot(
    live: &LivePlatformMap,
    mmu_cfg: El2MmuConfig,
    hv_base: u64,
    hv_end: u64,
    stage1_sec_entry_pa: u64,
    stage1_sec_park_pa: u64,
) -> (usize, usize) {
    STAGE1_ENTRY_CELL_PA.store(stage1_sec_entry_pa, Ordering::Release);
    STAGE1_PARK_PA.store(stage1_sec_park_pa, Ordering::Release);
    let boot_idx = live.boot_cpu_idx.min(MAX_CPUS - 1);
    let mut boot_mpidr = 0u64;
    // SAFETY: read-only affinity register.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) boot_mpidr, options(nomem, nostack, preserves_flags)) };
    pcpu_ref(boot_idx).mpidr.store(boot_mpidr, Ordering::Release);
    pcpu_ref(boot_idx).el2_online.store(true, Ordering::Release);

    let total_sec = live.cpu_count.saturating_sub(1);
    if total_sec == 0 || live.cpu_start_base == 0 {
        return (0, total_sec);
    }

    let entry_pa = entry::hv_secondary_el2_entry as *const () as u64;
    // Populate `SECONDARY_BOOT_INFO` and clean all code/rodata + handoff tables to PoC so
    // waking secondaries (running with MMU & caches OFF!) read exact bytes from DRAM (§9.6.4).
    // SAFETY: single boot-CPU initialization before any secondary core is released.
    unsafe {
        let info = &mut *SECONDARY_BOOT_INFO.get();
        info.el2_mair = mmu_cfg.mair;
        info.el2_tcr = mmu_cfg.tcr;
        info.el2_ttbr0 = mmu_cfg.ttbr0;
        info.el2_sctlr = mmu_cfg.sctlr;
        info.cpu_count = live.cpu_count.min(MAX_CPUS) as u64;
        let stacks = &(*SECONDARY_STACKS.get()).0;
        for i in 0..live.cpu_count.min(MAX_CPUS) {
            info.mpidrs[i] = live.cpus[i].mpidr & 0xffff;
            info.stack_tops[i] = (stacks[i].as_ptr() as u64) + (stacks[i].len() as u64);
        }
    }
    entry::clean_invalidate_dcache(
        SECONDARY_BOOT_INFO.get() as u64,
        core::mem::size_of::<SecondaryBootInfo>(),
    );
    if hv_end > hv_base {
        entry::clean_invalidate_dcache(hv_base, (hv_end - hv_base) as usize);
    }

    let use_trampoline = stage1_sec_entry_pa != 0;
    if use_trampoline {
        // SAFETY: Stage-1 v16+ advertised writable `STAGE1_SECONDARY_ENTRY_PA` cell in FDT `/chosen`.
        unsafe { core::ptr::write_volatile(stage1_sec_entry_pa as *mut u64, entry_pa) };
        entry::clean_invalidate_dcache(stage1_sec_entry_pa, 8);
        // Wake any cores already parked in `stage1_secondary_park` from an earlier self-hotload.
        // SAFETY: broadcast wake event.
        unsafe { asm!("dsb sy", "sev", options(nostack)) };
        let repark_wait = entry::cntpct().saturating_add(entry::cntfrq() / 500); // 2 ms
        while entry::cntpct() < repark_wait {
            let all_up = (0..live.cpu_count.min(MAX_CPUS))
                .all(|i| pcpu_ref(i).el2_online.load(Ordering::Acquire));
            if all_up {
                break;
            }
            core::hint::spin_loop();
        }
    }

    let mut woken = 0usize;
    let mut locked_skipped = 0usize;
    let timeout_ticks = entry::cntfrq() / 20; // 50 ms per core

    for i in 0..live.cpu_count.min(MAX_CPUS) {
        if i == boot_idx {
            continue;
        }
        if pcpu_ref(i).el2_online.load(Ordering::Acquire) {
            woken += 1;
            continue;
        }
        let cpu = live.cpus[i];
        if !use_trampoline {
            if cpu.impl_reg_pa == 0 {
                locked_skipped += 1;
                continue;
            }
            let Some(orig) = entry::guarded_read(cpu.impl_reg_pa, 8) else {
                locked_skipped += 1;
                continue;
            };
            if (orig & 1) != 0 {
                locked_skipped += 1;
                continue;
            }
            let _ = entry::guarded_write(cpu.impl_reg_pa, 8, entry_pa);
            let check = entry::guarded_read(cpu.impl_reg_pa, 8).unwrap_or(0);
            if (check & 0x0000_ffff_ffff_f000) != (entry_pa & 0x0000_ffff_ffff_f000) {
                locked_skipped += 1;
                continue;
            }
        }

        let core = (cpu.mpidr & 0xff) as u32;
        let cluster = ((cpu.mpidr >> 8) & 0x7) as u64;
        let die = ((cpu.mpidr >> 11) & 0xf) as u64;
        let start_base = live.cpu_start_base + die * 0x20_0000_0000;
        let _ = entry::guarded_write(start_base + 0x04, 4, u64::from(cpu.core_mask));
        // SAFETY: ordering core enable mask before cluster start pulse.
        unsafe { asm!("dsb sy", options(nostack)) };
        let _ = entry::guarded_write(start_base + 0x08 + 4 * cluster, 4, 1u64 << core);
        // SAFETY: wake core.
        unsafe { asm!("dsb sy", "sev", options(nostack)) };

        let t0 = entry::cntpct();
        while !pcpu_ref(i).el2_online.load(Ordering::Acquire) {
            if entry::cntpct().wrapping_sub(t0) >= timeout_ticks {
                break;
            }
            core::hint::spin_loop();
        }
        if pcpu_ref(i).el2_online.load(Ordering::Acquire) {
            woken += 1;
        }
    }

    hv_log!(
        "[smp] EL2 secondaries online: {}/{} (boot=cpu{} mode={} locked_skip={} cpu_start={:#x})",
        woken,
        total_sec,
        boot_idx,
        if use_trampoline { "stage1-trampoline" } else { "rvbar" },
        locked_skipped,
        live.cpu_start_base
    );
    (woken, total_sec)
}

/// Intercepts guest writes to PMGR `CPU_START + 0x08 + 4 * cluster`, snapshots the initiating
/// core's live `EL12` + `EL2` state, and dispatches each requested secondary core into XNU!
pub fn handle_guest_cpu_start(live: &LivePlatformMap, cluster: u32, core_bitmask: u32) {
    let (ttbr0, ttbr1, tcr, mair, amair, ctxidr, cpacr, vbar, sctlr): (
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
        u64,
    );
    let (hcr, vtcr, vttbr, mdcr, actlr, cnthctl, cntvoff): (u64, u64, u64, u64, u64, u64, u64);
    // SAFETY: VHE `E2H=1` active; capturing live guest EL12 + EL2 registers on initiating CPU.
    unsafe {
        asm!(
            "mrs {ttbr0}, S3_5_C2_C0_0",
            "mrs {ttbr1}, S3_5_C2_C0_1",
            "mrs {tcr},   S3_5_C2_C0_2",
            "mrs {mair},  S3_5_C10_C2_0",
            "mrs {amair}, S3_5_C10_C3_0",
            "mrs {ctx},   S3_5_C13_C0_1",
            "mrs {cpacr}, S3_5_C1_C0_2",
            "mrs {vbar},  S3_5_C12_C0_0",
            "mrs {sctlr}, S3_5_C1_C0_0",
            ttbr0 = out(reg) ttbr0,
            ttbr1 = out(reg) ttbr1,
            tcr = out(reg) tcr,
            mair = out(reg) mair,
            amair = out(reg) amair,
            ctx = out(reg) ctxidr,
            cpacr = out(reg) cpacr,
            vbar = out(reg) vbar,
            sctlr = out(reg) sctlr,
            options(nomem, nostack),
        );
        asm!(
            "mrs {hcr},     hcr_el2",
            "mrs {vtcr},    vtcr_el2",
            "mrs {vttbr},   vttbr_el2",
            "mrs {mdcr},    mdcr_el2",
            "mrs {actlr},   actlr_el2",
            "mrs {cnthctl}, cnthctl_el2",
            "mrs {cntvoff}, cntvoff_el2",
            hcr = out(reg) hcr,
            vtcr = out(reg) vtcr,
            vttbr = out(reg) vttbr,
            mdcr = out(reg) mdcr,
            actlr = out(reg) actlr,
            cnthctl = out(reg) cnthctl,
            cntvoff = out(reg) cntvoff,
            options(nomem, nostack),
        );
    }

    let (kernel_entry, bootargs_va, bootstrap_va) = {
        let _g = SPTM_LOCK.lock();
        // SAFETY: protected by `SPTM_LOCK`.
        let st = unsafe { &*SPTM.get() };
        (st.kernel_entry, st.bootargs_va, st.bootstrap_va)
    };
    if kernel_entry == 0 {
        return;
    }

    // SAFETY: written under `SPTM_LOCK` before releasing any secondary via `launch_pending` (Release).
    {
        let _g = SPTM_LOCK.lock();
        unsafe {
            *GUEST_LAUNCH.get() = SecondaryGuestLaunch {
                ttbr0_el12: ttbr0,
                ttbr1_el12: ttbr1,
                tcr_el12: tcr,
                mair_el12: mair,
                amair_el12: amair,
                contextidr_el12: ctxidr,
                cpacr_el12: cpacr,
                vbar_el12: vbar,
                sctlr_el12: sctlr,
                hcr_el2: hcr & !(1u64 << 6), // clear VF for fresh secondary entry
                vtcr_el2: vtcr,
                vttbr_el2: vttbr,
                mdcr_el2: mdcr,
                actlr_el2: actlr,
                cnthctl_el2: cnthctl,
                cntvoff_el2: cntvoff,
                kernel_entry,
                bootargs_va,
                bootstrap_va,
            };
        }
    }

    for core in 0..32u32 {
        if (core_bitmask & (1u32 << core)) == 0 {
            continue;
        }
        let aff = (u64::from(cluster) << 8) | u64::from(core);
        let Some(cpu_id) = cpu_id_for_aff(live, aff) else { continue };
        if cpu_id == live.boot_cpu_idx {
            continue;
        }
        let p = pcpu_ref(cpu_id);
        if p.guest_started.load(Ordering::Acquire) {
            continue;
        }
        if !p.el2_online.load(Ordering::Acquire) {
            hv_log!(
                "[smp] guest requested cpu{} (cluster={} core={}) but EL2 secondary not awake!",
                cpu_id,
                cluster,
                core
            );
            continue;
        }
        p.launch_pending.store(true, Ordering::Release);
        // SAFETY: publish launch snapshot and wake parked EL2 secondary.
        unsafe { asm!("dsb sy", "sev", options(nostack)) };
        hv_log!("[smp] launched guest cpu{} (cluster={} core={})", cpu_id, cluster, core);
    }
}

/// Rust EL2 entry point for every secondary CPU woken by `hv_secondary_el2_entry`.
#[no_mangle]
pub extern "C" fn hv_secondary_main(cpu_id: usize) -> ! {
    let id = cpu_id.min(MAX_CPUS - 1);
    let mut mpidr = 0u64;
    // SAFETY: read-only affinity register.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)) };
    // SAFETY: exclusive per-core owner of `PER_CPU[id]`.
    let p = unsafe { pcpu_mut(id) };
    p.mpidr.store(mpidr, Ordering::Release);
    p.el2_online.store(true, Ordering::Release);
    // SAFETY: notify boot CPU that this secondary core is online in EL2.
    unsafe { asm!("dsb sy", "sev", options(nostack)) };

    loop {
        while !p.launch_pending.load(Ordering::Acquire) {
            if SMP_PARK_FOR_KEXEC.load(Ordering::Acquire) {
                let park_pa = STAGE1_PARK_PA.load(Ordering::Acquire);
                if park_pa != 0 {
                    let ack_pa = (&p.el2_online as *const AtomicBool) as u64;
                    // SAFETY: jumps into Stage-1 v16's permanently-reserved `__TEXT_BOOT_EXEC`
                    // park loop which clears `el2_online` once safely outside `apple_hv` RAM.
                    unsafe {
                        asm!(
                            "br x1",
                            in("x0") ack_pa,
                            in("x1") park_pa,
                            options(noreturn),
                        );
                    }
                }
            }
            // SAFETY: low-power wait for guest `CPU_START` release.
            unsafe { asm!("wfe", options(nomem, nostack, preserves_flags)) };
        }
        p.launch_pending.store(false, Ordering::Release);
        if SMP_STOP_ALL.load(Ordering::Acquire) || SMP_PARK_FOR_KEXEC.load(Ordering::Acquire) {
            continue;
        }

        // Snapshot published with Release prior to `launch_pending = true`.
        // SAFETY: read-only copy of boot CPU's captured `SecondaryGuestLaunch`.
        let launch = unsafe { *GUEST_LAUNCH.get() };

        p.kernel_cntv = KernelCntvState::new();
        p.kernel_cntkctl = 0;
        p.pmcr0_guest_cnt = 0;
        p.pmcr0_paused = false;
        p.pmcr0_shadow_fallback = 0;
        p.pmc_saved_imode = 0x4 << 8;
        p.pmc_pending = false;
        p.upmc_pending = false;
        p.ipi_queued.store(false, Ordering::Release);
        p.ipi_pending.store(false, Ordering::Release);
        p.sprr_regs = PerCpu::DEFAULT_SPRR;
        p.clpc_regs = [0; 32];
        p.s36_c15_c0 = [0; 2];
        p.sysreg_shadows = [SysRegShadow::EMPTY; 64];

        // Program identical EL2 + guest EL12 state as the boot CPU (§9.4.2 & §9.6.4).
        // SAFETY: executing at EL2 with VHE `E2H=1` enabled on this secondary core.
        unsafe {
            asm!(
                "msr vtcr_el2,    {vtcr}",
                "msr vttbr_el2,   {vttbr}",
                "msr mdcr_el2,    {mdcr}",
                "msr actlr_el2,   {actlr}",
                "msr cnthctl_el2, {cnthctl}",
                "msr cntvoff_el2, {cntvoff}",
                "msr hcr_el2,     {hcr}",
                "isb",
                vtcr = in(reg) launch.vtcr_el2,
                vttbr = in(reg) launch.vttbr_el2,
                mdcr = in(reg) launch.mdcr_el2,
                actlr = in(reg) launch.actlr_el2,
                cnthctl = in(reg) launch.cnthctl_el2,
                cntvoff = in(reg) launch.cntvoff_el2,
                hcr = in(reg) launch.hcr_el2,
                options(nostack),
            );
            asm!(
                "msr S3_5_C10_C2_0, {mair}",
                "msr S3_5_C10_C3_0, {amair}",
                "msr S3_5_C13_C0_1, {ctx}",
                "msr S3_5_C12_C0_0, {vbar}",
                "msr S3_5_C1_C0_2,  {cpacr}",
                "msr S3_5_C2_C0_2,  {tcr}",
                "msr S3_5_C2_C0_0,  {ttbr0}",
                "msr S3_5_C2_C0_1,  {ttbr1}",
                "msr S3_5_C14_C1_0, xzr",
                "msr S3_5_C14_C2_1, xzr",
                "msr S3_5_C14_C3_1, xzr",
                "msr S3_5_C15_C1_3, {tmr_ena}",
                "msr sp_el1,        xzr",
                "isb",
                "dsb ishst",
                "tlbi vmalls12e1is",
                "dsb ish",
                "isb",
                "msr S3_5_C1_C0_0,  {sctlr}",
                "isb",
                mair = in(reg) launch.mair_el12,
                amair = in(reg) launch.amair_el12,
                ctx = in(reg) launch.contextidr_el12,
                vbar = in(reg) launch.vbar_el12,
                cpacr = in(reg) launch.cpacr_el12,
                tcr = in(reg) launch.tcr_el12,
                ttbr0 = in(reg) launch.ttbr0_el12,
                ttbr1 = in(reg) launch.ttbr1_el12,
                tmr_ena = in(reg) 3u64,
                sctlr = in(reg) launch.sctlr_el12,
                options(nostack),
            );
        }

        // Cold secondary XNU entry contract: x0=1 (is_secondary), x1=bootargs, x2=bootstrap, x3=0.
        p.guest_frame = GuestFrame::ZERO;
        p.guest_frame.x[0] = 1;
        p.guest_frame.x[1] = launch.bootargs_va;
        p.guest_frame.x[2] = launch.bootstrap_va;
        p.guest_frame.x[3] = 0;
        p.guest_frame.elr_el2 = launch.kernel_entry;
        p.guest_frame.spsr_el2 = 0x3c5;
        p.guest_started.store(true, Ordering::Release);

        while !SMP_STOP_ALL.load(Ordering::Acquire) {
            watch::begin_guest_slice_us_cpu(id, 10_000); // 10 ms heartbeat slice on secondaries
            // SAFETY: per-CPU `guest_frame` exclusively owned by core `id`.
            let exit = unsafe { entry::hv_enter_guest(&mut p.guest_frame, id as u64) };
            watch::end_guest_slice_cpu(id);
            match exit {
                EXIT_YIELD_POLL => {}
                EXIT_HVC_STOP | EXIT_FAULT_PAUSED | _ => {
                    hv_log!(
                        "[smp] cpu{} guest stopped (exit={}) pc={:#x} esr={:#x} far={:#x}",
                        id,
                        exit,
                        p.guest_frame.elr_el2,
                        p.guest_frame.esr_el2,
                        p.guest_frame.far_el2
                    );
                    break;
                }
            }
        }
        p.guest_started.store(false, Ordering::Release);
    }
}
