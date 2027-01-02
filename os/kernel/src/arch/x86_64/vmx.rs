//! Intel VT-x (VMX + 4-level EPT) symmetric hypervisor backend.
//!
//! Strictly integer-only in kernel `.text`: FPU/SSE context swaps delegate exclusively to
//! `crate::arch::x86_64::context::{guest_fpu_enter, guest_fpu_leave}` so `tools/check_no_simd.sh` passes
//! with 0 violations.

#[path = "vmx_policy.rs"]
mod policy;
use policy::CLEAR_BUSY;

use super::context::{guest_fpu_enter, guest_fpu_leave, FpuState, FxImage};
use super::percpu::{self, cpu, cpu_local};
use super::vmm::{
    apply_pending_completion, begin_string, fetch_guest_insn_bytes, fetch_string, string_after_memory_exit, query_sanitized_cpuid, send_hv_sync_ipi_osjit, events, ArchVcpu, IrqQueue,
    PendingCompletion, VcpuRunContext, MAX_INNER_EXITS,
};
use super::{
    cpuid, gdt, idt, rdmsr, read_cr0, read_cr3, read_cr4, write_cr0, write_cr4, wrmsr, CR0_PE, CR0_PG, CR4_PAE, CR4_VMXE, EFER_LMA, EFER_LME,
    MSR_CSTAR, MSR_EFER, MSR_FMASK, MSR_FS_BASE, MSR_GS_BASE, MSR_IA32_FEATURE_CONTROL, MSR_IA32_MISC_ENABLE, MSR_IA32_SYSENTER_CS, MSR_IA32_SYSENTER_EIP, MSR_IA32_SYSENTER_ESP,
    MSR_IA32_VMX_BASIC, MSR_IA32_VMX_CR0_FIXED0, MSR_IA32_VMX_CR0_FIXED1, MSR_IA32_VMX_CR4_FIXED0, MSR_IA32_VMX_CR4_FIXED1, MSR_IA32_VMX_ENTRY_CTLS, MSR_IA32_VMX_EPT_VPID_CAP,
    MSR_IA32_VMX_EXIT_CTLS, MSR_IA32_VMX_PINBASED_CTLS, MSR_IA32_VMX_PROCBASED_CTLS, MSR_IA32_VMX_PROCBASED_CTLS2, MSR_IA32_VMX_TRUE_ENTRY_CTLS, MSR_IA32_VMX_TRUE_EXIT_CTLS,
    MSR_IA32_VMX_TRUE_PINBASED_CTLS, MSR_IA32_VMX_TRUE_PROCBASED_CTLS, MSR_KERNEL_GS_BASE, MSR_LSTAR, MSR_PAT, MSR_STAR, RFLAGS_IF, X64,
};
use crate::mm::{self, phys_to_virt};
use crate::sched;
use core::arch::{asm, naked_asm};
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use makepad_os_core::safe_hw::{poll_bounded, PollError};
use makepad_os_core::rt::MAX_CPUS;
use makepad_os_core::hal::{Arch, HalError, PhysAddr};
use makepad_os_core::hv::{
    vmcs, IrqInject, NestedPageTable, VcpuDtable, VcpuExitReason, VcpuRegs, VcpuRunState, VcpuSegment, VcpuSregs, VcpuXstate, GUEST_DEFAULT_APIC_BASE, GUEST_DEFAULT_PAT,
    IRQ_KIND_INTR,
};
use makepad_os_core::hv_decode::{self, CodeSize, MmioOp, StringInsn, StringNext};

const FEATURE_CTRL_LOCK: u64 = 1 << 0;
const FEATURE_CTRL_VMXON_OUTSIDE_SMX: u64 = 1 << 2;
const MSR_TSC: u32 = 0x10;
const ENTRY_LOAD_DEBUG_CONTROLS: u32 = 1 << 2;
const EXIT_SAVE_DEBUG_CONTROLS: u32 = 1 << 2;
// Intel SDM Vol. 3, Appendix C.
const EXIT_REASON_EXCEPTION_NMI: u32 = 0;
const EXIT_REASON_INVD: u32 = 13;
const RFLAGS_TF: u64 = 1 << 8;
/// The single-step bit of the pending debug exceptions.
const PENDING_DBG_BS: u64 = 1 << 14;

static NEXT_VPID: AtomicU64 = AtomicU64::new(0);
static VPID_EPOCH: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];

#[derive(Clone, Copy, Debug)]
pub struct VmxCaps {
    pub vmcs_revision_id: u32,
    pub has_true_ctls: bool,
    pub has_ept_2m: bool,
    pub has_vpid: bool,
    pub has_unrestricted_guest: bool,
    pub has_rdtscp: bool,
    pub has_invept_single: bool,
}

/// Probes CPUID and VMX capability MSRs for usable Intel VT-x with 4-level EPT.
pub fn probe() -> Option<VmxCaps> {
    if cpuid(1, 0).2 & (1 << 5) == 0 {
        return None;
    }
    let feat = rdmsr(MSR_IA32_FEATURE_CONTROL);
    if (feat & FEATURE_CTRL_LOCK != 0) && (feat & FEATURE_CTRL_VMXON_OUTSIDE_SMX == 0) {
        return None;
    }
    let basic = rdmsr(MSR_IA32_VMX_BASIC);
    let vmcs_revision_id = (basic & 0x7FFF_FFFF) as u32;
    let has_true_ctls = basic & (1 << 55) != 0;

    let proc_msr = if has_true_ctls { MSR_IA32_VMX_TRUE_PROCBASED_CTLS } else { MSR_IA32_VMX_PROCBASED_CTLS };
    let proc_allowed1 = (rdmsr(proc_msr) >> 32) as u32;
    if proc_allowed1 & vmcs::PROC_ACTIVATE_SECONDARY_CTLS == 0 {
        return None;
    }
    let proc2_allowed1 = (rdmsr(MSR_IA32_VMX_PROCBASED_CTLS2) >> 32) as u32;
    if proc2_allowed1 & vmcs::PROC2_ENABLE_EPT == 0 {
        return None;
    }
    let ept_cap = rdmsr(MSR_IA32_VMX_EPT_VPID_CAP);
    // Four-level WB EPT and all-context INVEPT for safe root frame reuse.
    let required = (1 << 6) | (1 << 14) | (1 << 20) | (1 << 26);
    if ept_cap & required != required {
        return None;
    }

    Some(VmxCaps {
        vmcs_revision_id,
        has_true_ctls,
        has_ept_2m: ept_cap & (1 << 16) != 0,
        // Enabling VPID requires INVVPID and the all-context invalidation type.
        has_vpid: proc2_allowed1 & vmcs::PROC2_ENABLE_VPID != 0 && ept_cap & (1 << 32) != 0 && ept_cap & (1 << 42) != 0,
        has_unrestricted_guest: proc2_allowed1 & vmcs::PROC2_UNRESTRICTED_GUEST != 0,
        has_rdtscp: proc2_allowed1 & vmcs::PROC2_ENABLE_RDTSCP != 0,
        has_invept_single: ept_cap & (1 << 25) != 0,
    })
}

fn adjust_ctls(desired: u32, msr: u32) -> u32 {
    let cap = rdmsr(msr);
    let allowed0 = cap as u32;
    let allowed1 = (cap >> 32) as u32;
    (desired | allowed0) & allowed1
}

#[inline]
unsafe fn vmxon(pa: u64) -> Result<(), HalError> {
    let err: u8;
    asm!("vmxon [{}]", "setna {err}", in(reg) &pa, err = out(reg_byte) err, options(nostack));
    if err == 0 { Ok(()) } else { Err(HalError::Io) }
}

#[inline]
unsafe fn vmclear(pa: u64) -> Result<(), HalError> {
    let err: u8;
    asm!("vmclear [{}]", "setna {err}", in(reg) &pa, err = out(reg_byte) err, options(nostack));
    if err == 0 { Ok(()) } else { Err(HalError::Io) }
}

#[inline]
unsafe fn vmptrld(pa: u64) -> Result<(), HalError> {
    let err: u8;
    asm!("vmptrld [{}]", "setna {err}", in(reg) &pa, err = out(reg_byte) err, options(nostack));
    if err == 0 { Ok(()) } else { Err(HalError::Io) }
}

#[inline]
unsafe fn vmread(field: u64) -> u64 {
    let val: u64;
    asm!("vmread {}, {}", out(reg) val, in(reg) field, options(nomem, nostack));
    val
}

#[inline]
unsafe fn vmwrite(field: u64, val: u64) -> Result<(), HalError> {
    let err: u8;
    asm!("vmwrite {f}, {v}", "setna {err}", f = in(reg) field, v = in(reg) val, err = out(reg_byte) err, options(nomem, nostack));
    if err == 0 { Ok(()) } else { Err(HalError::Io) }
}

fn invept_pinned(eptp: Option<u64>) -> Result<(), HalError> {
    let kind = if eptp.is_some() { 1u64 } else { 2u64 };
    let desc = [eptp.unwrap_or(0), 0];
    let err: u8;
    // SAFETY: VMX is active on this pinned core and probe verified the requested type.
    unsafe {
        asm!("invept {}, [{}]", "setna {err}", in(reg) kind, in(reg) &desc, err = out(reg_byte) err, options(nostack));
    }
    if err == 0 { Ok(()) } else { Err(HalError::Io) }
}

/// VMX translations are CPU-local. Flush before using *any* VPID of a
/// different epoch here, even when resuming an old guest after wrap.
fn sync_vpid_epoch(core: u32, epoch: u64) -> Result<(), HalError> {
    let local = &VPID_EPOCH[core as usize];
    if local.load(Ordering::Relaxed) != epoch {
        let desc = [0u64; 2];
        let err: u8;
        // SAFETY: pinned in VMX operation and probe verified INVVPID type 2.
        unsafe {
            asm!("invvpid {}, [{}]", "setna {err}", in(reg) 2u64, in(reg) &desc, err = out(reg_byte) err, options(nostack));
        }
        if err != 0 {
            return Err(HalError::Io);
        }
        local.store(epoch, Ordering::Relaxed);
    }
    Ok(())
}

/// The caller is pinned in VMX operation, or handling its sync IPI.
pub(super) fn invept_all() -> Result<(), HalError> {
    probe().ok_or(HalError::Unsupported)?;
    invept_pinned(None)
}

/// Enables VMX (`VMXON`) on the calling core. Idempotent.
#[cfg(feature = "selftest")]
pub fn ensure_cpu_init() -> Result<(), HalError> {
    let caps = probe().ok_or(HalError::Unsupported)?;
    sched::preempt_disable();
    let res = init_current_cpu_pinned(caps);
    sched::preempt_enable();
    res
}

fn init_current_cpu_pinned(caps: VmxCaps) -> Result<(), HalError> {
    let cpu = cpu_local();
    if cpu.hv_enabled.load(Ordering::Acquire) {
        return Ok(());
    }
    let feat = rdmsr(MSR_IA32_FEATURE_CONTROL);
    if feat & FEATURE_CTRL_LOCK == 0 {
        unsafe { wrmsr(MSR_IA32_FEATURE_CONTROL, feat | FEATURE_CTRL_LOCK | FEATURE_CTRL_VMXON_OUTSIDE_SMX) };
    } else if feat & FEATURE_CTRL_VMXON_OUTSIDE_SMX == 0 {
        return Err(HalError::Unsupported);
    }

    let cr0_fixed0 = rdmsr(MSR_IA32_VMX_CR0_FIXED0);
    let cr0_fixed1 = rdmsr(MSR_IA32_VMX_CR0_FIXED1);
    let cr4_fixed0 = rdmsr(MSR_IA32_VMX_CR4_FIXED0);
    let cr4_fixed1 = rdmsr(MSR_IA32_VMX_CR4_FIXED1);

    unsafe {
        write_cr0((read_cr0() | cr0_fixed0) & cr0_fixed1);
        write_cr4(((read_cr4() | CR4_VMXE) | cr4_fixed0) & cr4_fixed1);
    }

    let vmxon_pa = mm::alloc_zeroed_frame().ok_or(HalError::OutOfMemory)?;
    unsafe {
        (phys_to_virt(vmxon_pa.0) as *mut u32).write(caps.vmcs_revision_id);
    }
    if let Err(e) = unsafe { vmxon(vmxon_pa.0) } {
        let _ = mm::free_order(vmxon_pa, 0);
        return Err(e);
    }
    cpu.hv_host_area_pa.store(vmxon_pa.0, Ordering::Release);
    cpu.hv_enabled.store(true, Ordering::Release);
    Ok(())
}

/// Call with IRQs off. A core retains at most one active VMCS, even if a
/// different vCPU runs on the same core before the original vCPU migrates.
fn clear_local(pa: u64) -> Result<(), HalError> {
    let cpu = cpu_local();
    let owner = &cpu.runtime_state.active_vmcs_pa;
    if pa != 0 && owner.load(Ordering::Relaxed) == pa {
        if !cpu.hv_enabled.load(Ordering::Acquire) {
            return Err(HalError::Io);
        }
        // SAFETY: this core loaded the VMCS and retains ownership until success.
        unsafe { vmclear(pa) }?;
        owner.store(0, Ordering::Release);
    }
    Ok(())
}

pub(super) fn clear_for_idle() {
    let pa = cpu_local().runtime_state.active_vmcs_pa.load(Ordering::Relaxed);
    // On failure the published owner still blocks RT handoff and migration.
    if pa != 0 && clear_local(pa).is_err() {
        kprintln!("[vmx] VMCLEAR failed at idle handoff");
    }
}

/// Called from VEC_HV_SYNC and by another sender while waiting, with IRQs off.
pub fn service_hv_sync_ipi() {
    let mailbox = &cpu_local().hv_pending_vmclear_pa;
    let Some(pa) = policy::claim_clear(mailbox) else { return };
    // A failed clear leaves the owner published. The sender checks both
    // ownership and completion before migrating or freeing the VMCS.
    let _ = clear_local(pa);
    mailbox.store(0, Ordering::Release);
}

/// Guest GPRs saved/restored across `VMLAUNCH` / `VMRESUME` (RSP lives in VMCS `GUEST_RSP`).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VmxGprs {
    rax: u64, // +0x00
    rbx: u64, // +0x08
    rcx: u64, // +0x10
    rdx: u64, // +0x18
    rsi: u64, // +0x20
    rdi: u64, // +0x28
    rbp: u64, // +0x30
    r8: u64,  // +0x38
    r9: u64,  // +0x40
    r10: u64, // +0x48
    r11: u64, // +0x50
    r12: u64, // +0x58
    r13: u64, // +0x60
    r14: u64, // +0x68
    r15: u64, // +0x70
}

const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(VmxGprs, rax) == 0x00);
    assert!(offset_of!(VmxGprs, rdi) == 0x28);
    assert!(offset_of!(VmxGprs, r15) == 0x70);
};

/// Integer-only VMX world switch. Returns `0` on VM-exit, `1` on VM-entry failure.
///
/// # Safety
/// Must run with interrupts and preemption disabled, with this vCPU's VMCS active via `VMPTRLD`
/// and `HOST_RIP` set to `vmx_vmexit_stub`.
#[unsafe(naked)]
unsafe extern "C" fn vmx_vmenter(gprs: *mut VmxGprs, launched: u64) -> u64 {
    naked_asm!(
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "push rdi", // [rsp] = gprs ptr
        // Store current RSP into VMCS HOST_RSP (0x6C14)
        "mov rax, 0x6C14",
        "vmwrite rax, rsp",
        "test rsi, rsi",
        "mov rax, [rdi + 0x00]",
        "mov rbx, [rdi + 0x08]",
        "mov rcx, [rdi + 0x10]",
        "mov rdx, [rdi + 0x18]",
        "mov rsi, [rdi + 0x20]",
        "mov rbp, [rdi + 0x30]",
        "mov r8,  [rdi + 0x38]",
        "mov r9,  [rdi + 0x40]",
        "mov r10, [rdi + 0x48]",
        "mov r11, [rdi + 0x50]",
        "mov r12, [rdi + 0x58]",
        "mov r13, [rdi + 0x60]",
        "mov r14, [rdi + 0x68]",
        "mov r15, [rdi + 0x70]",
        "mov rdi, [rdi + 0x28]",
        "jz 2f",
        "vmresume",
        "jmp 3f",
        "2:",
        "vmlaunch",
        "3:",
        "pop rdi",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "mov eax, 1",
        "ret",
    )
}

#[unsafe(naked)]
unsafe extern "C" fn vmx_vmexit_stub() {
    naked_asm!(
        "xchg rdi, [rsp]", // rdi = gprs ptr, [rsp] = guest rdi
        "mov [rdi + 0x00], rax",
        "mov [rdi + 0x08], rbx",
        "mov [rdi + 0x10], rcx",
        "mov [rdi + 0x18], rdx",
        "mov [rdi + 0x20], rsi",
        "pop rax",
        "mov [rdi + 0x28], rax",
        "mov [rdi + 0x30], rbp",
        "mov [rdi + 0x38], r8",
        "mov [rdi + 0x40], r9",
        "mov [rdi + 0x48], r10",
        "mov [rdi + 0x50], r11",
        "mov [rdi + 0x58], r12",
        "mov [rdi + 0x60], r13",
        "mov [rdi + 0x68], r14",
        "mov [rdi + 0x70], r15",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "xor eax, eax",
        "ret",
    )
}

fn msr_bitmap_allow(bmp: &mut [u8; 4096], msr: u32, allow_read: bool, allow_write: bool) {
    let (rd_base, wr_base, idx) = match msr {
        0x0000_0000..=0x0000_1FFF => (0x000usize, 0x800usize, msr as usize),
        0xC000_0000..=0xC000_1FFF => (0x400usize, 0xC00usize, (msr & 0x1FFF) as usize),
        _ => return,
    };
    let byte = idx / 8;
    let bit = 1u8 << (idx % 8);
    if allow_read {
        bmp[rd_base + byte] &= !bit;
    }
    if allow_write {
        bmp[wr_base + byte] &= !bit;
    }
}

pub struct VmxVcpu {
    caps: VmxCaps,
    vmcs_pa: PhysAddr,
    msr_bitmap_pa: PhysAddr,
    vpid: u16,
    vpid_epoch: u64,
    loaded_core: AtomicU32,
    launched: bool,
    gprs: VmxGprs,
    regs_cache: VcpuRegs,
    sregs_cache: VcpuSregs,
    sregs_dirty: bool,
    regs_dirty: bool,
    xstate_dirty: bool,
    guest_fpu: FxImage,
    guest_dr6: u64,
    guest_dr7: u64,
    interrupt_shadow: u8,
    seen_npt_gen: u64,
    pending_irqs: IrqQueue,
    pending_completion: PendingCompletion,
}

impl VmxVcpu {
    pub fn new(_vcpu_id: u32) -> Result<Self, HalError> {
        let caps = probe().ok_or(HalError::Unsupported)?;
        let vmcs_pa = mm::alloc_zeroed_frame().ok_or(HalError::OutOfMemory)?;
        let Some(msr_bitmap_pa) = mm::alloc_zeroed_frame() else {
            let _ = mm::free_order(vmcs_pa, 0);
            return Err(HalError::OutOfMemory);
        };

        unsafe {
            (phys_to_virt(vmcs_pa.0) as *mut u32).write(caps.vmcs_revision_id);
        }

        // Intercept all MSRs by default, pass through safe guest-owned MSRs.
        let bmp = unsafe { &mut *(phys_to_virt(msr_bitmap_pa.0) as *mut [u8; 4096]) };
        bmp.fill(0xFF);
        for msr in [
            MSR_FS_BASE,
            MSR_GS_BASE,
            MSR_KERNEL_GS_BASE,
            MSR_STAR,
            MSR_LSTAR,
            MSR_CSTAR,
            MSR_FMASK,
            MSR_IA32_SYSENTER_CS,
            MSR_IA32_SYSENTER_ESP,
            MSR_IA32_SYSENTER_EIP,
        ] {
            msr_bitmap_allow(bmp, msr, true, true);
        }
        msr_bitmap_allow(bmp, MSR_TSC, true, false);

        let (vpid, vpid_epoch) = if caps.has_vpid {
            policy::vpid_epoch(NEXT_VPID.fetch_add(1, Ordering::Relaxed))
        } else {
            (0, 0)
        };

        let regs_cache = VcpuRegs { rflags: 0x2, ..VcpuRegs::default() };
        let sregs_cache = VcpuSregs {
            cr0: 0x0000_0010,
            apic_base: GUEST_DEFAULT_APIC_BASE,
            pat: GUEST_DEFAULT_PAT,
            ..VcpuSregs::default()
        };

        Ok(Self {
            caps,
            vmcs_pa,
            msr_bitmap_pa,
            vpid,
            vpid_epoch,
            loaded_core: AtomicU32::new(u32::MAX),
            launched: false,
            gprs: VmxGprs::default(),
            regs_cache,
            sregs_cache,
            sregs_dirty: true,
            regs_dirty: true,
            xstate_dirty: true,
            guest_fpu: FxImage::INIT,
            guest_dr6: 0xFFFF_0FF0,
            guest_dr7: 0x0400,
            interrupt_shadow: 0,
            seen_npt_gen: 0,
            pending_irqs: IrqQueue::new(),
            pending_completion: PendingCompletion::None,
        })
    }

    /// Caller is pinned and owns the vCPU mutex. One deadline covers both
    /// mailbox contention and acknowledgement. Failure preserves loaded_core.
    fn remote_vmclear(&mut self, target_core: u32) -> Result<(), HalError> {
        let pa = self.vmcs_pa.0;
        if target_core == percpu::core_id() {
            let flags = X64::disable_irqs();
            let result = clear_local(pa);
            X64::restore_irqs(flags);
            result?;
        } else {
            let target = cpu(target_core);
            let owner = &target.runtime_state.active_vmcs_pa;
            let mailbox = &target.hv_pending_vmclear_pa;
            let mut posted = false;
            let result = poll_bounded(super::time::monotonic_ns, 1_000_000_000, 10_000_000, || {
                let pending = mailbox.load(Ordering::Acquire);
                if pending == pa || pending == (pa | CLEAR_BUSY) {
                    return Ok(None);
                }
                if owner.load(Ordering::Acquire) != pa {
                    // Also covers eviction by a context switch to idle.
                    return Ok(Some(()));
                }
                if posted {
                    return Err(PollError::BusFault);
                }
                if mailbox.compare_exchange(0, pa, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    posted = true;
                    if !send_hv_sync_ipi_osjit(target_core) {
                        return Err(PollError::BusFault);
                    }
                }
                Ok(None)
            }, || {
                let flags = X64::disable_irqs();
                service_hv_sync_ipi();
                X64::spin_wait_hook();
                X64::restore_irqs(flags);
                core::hint::spin_loop();
            });
            if result.is_err() {
                if posted {
                    let _ = mailbox.compare_exchange(pa, 0, Ordering::AcqRel, Ordering::Acquire);
                }
                return Err(HalError::Io);
            }
        }
        self.loaded_core.store(u32::MAX, Ordering::Release);
        self.launched = false;
        Ok(())
    }

    /// Handle a local eviction without trusting stale loaded_core/launched
    /// state. Do not displace another VMCS until VMCLEAR has succeeded.
    fn load_vmcs_pinned(&mut self, eptp: u64) -> Result<(), HalError> {
        let cpu = cpu_local();
        let cur_core = cpu.id();
        super::vmm::sync_ept_pinned(cur_core)?;
        let prev = self.loaded_core.load(Ordering::Acquire);
        if prev != u32::MAX && prev != cur_core {
            self.remote_vmclear(prev)?;
        }
        let owner = &cpu.runtime_state.active_vmcs_pa;
        let pa = self.vmcs_pa.0;
        if !cpu.runtime_state.accepts_vmcs() {
            return Err(HalError::Io);
        }
        if owner.load(Ordering::Acquire) != pa {
            let flags = X64::disable_irqs();
            let result = (|| {
                clear_local(owner.load(Ordering::Relaxed))?;
                if self.caps.has_vpid {
                    sync_vpid_epoch(cur_core, self.vpid_epoch)?;
                }
                // SAFETY: the previous owner released this frame, the local
                // register is empty and no IPI may interleave the load.
                unsafe {
                    vmclear(pa)?;
                    vmptrld(pa)?;
                }
                owner.store(pa, Ordering::Release);
                self.loaded_core.store(cur_core, Ordering::Release);
                self.launched = false;
                Ok::<_, HalError>(())
            })();
            X64::restore_irqs(flags);
            result?;
        }

        if !self.launched {
            self.write_controls(eptp)?;
            self.seen_npt_gen = 0;
            self.sregs_dirty = true;
            self.regs_dirty = true;
            self.xstate_dirty = true;
        } else {
            unsafe { vmwrite(vmcs::EPT_POINTER, eptp) }?;
        }
        self.write_host_state(cur_core)?;
        Ok(())
    }

    fn write_controls(&self, eptp: u64) -> Result<(), HalError> {
        let pin_msr = if self.caps.has_true_ctls { MSR_IA32_VMX_TRUE_PINBASED_CTLS } else { MSR_IA32_VMX_PINBASED_CTLS };
        let proc_msr = if self.caps.has_true_ctls { MSR_IA32_VMX_TRUE_PROCBASED_CTLS } else { MSR_IA32_VMX_PROCBASED_CTLS };
        let exit_msr = if self.caps.has_true_ctls { MSR_IA32_VMX_TRUE_EXIT_CTLS } else { MSR_IA32_VMX_EXIT_CTLS };
        let entry_msr = if self.caps.has_true_ctls { MSR_IA32_VMX_TRUE_ENTRY_CTLS } else { MSR_IA32_VMX_ENTRY_CTLS };

        let pin = adjust_ctls(vmcs::PIN_EXT_INT_EXITING | vmcs::PIN_NMI_EXITING, pin_msr);
        let proc = adjust_ctls(
            vmcs::PROC_HLT_EXITING | vmcs::PROC_UNCONDITIONAL_IO_EXITING | vmcs::PROC_USE_MSR_BITMAPS | vmcs::PROC_ACTIVATE_SECONDARY_CTLS,
            proc_msr,
        );
        let mut proc2_want = vmcs::PROC2_ENABLE_EPT;
        if self.caps.has_rdtscp {
            proc2_want |= vmcs::PROC2_ENABLE_RDTSCP;
        }
        if self.caps.has_vpid {
            proc2_want |= vmcs::PROC2_ENABLE_VPID;
        }
        if self.caps.has_unrestricted_guest {
            proc2_want |= vmcs::PROC2_UNRESTRICTED_GUEST;
        }
        let proc2 = adjust_ctls(proc2_want, MSR_IA32_VMX_PROCBASED_CTLS2);
        let exit_ctls = adjust_ctls(
            vmcs::EXIT_HOST_ADDR_SPACE_SIZE
                | EXIT_SAVE_DEBUG_CONTROLS
                | vmcs::EXIT_SAVE_IA32_PAT
                | vmcs::EXIT_LOAD_IA32_PAT
                | vmcs::EXIT_SAVE_IA32_EFER
                | vmcs::EXIT_LOAD_IA32_EFER,
            exit_msr,
        );
        let entry_ctls = adjust_ctls(ENTRY_LOAD_DEBUG_CONTROLS | vmcs::ENTRY_LOAD_IA32_PAT | vmcs::ENTRY_LOAD_IA32_EFER, entry_msr);

        unsafe {
            vmwrite(vmcs::PIN_BASED_CTLS, u64::from(pin))?;
            vmwrite(vmcs::PROC_BASED_CTLS, u64::from(proc))?;
            vmwrite(vmcs::PROC_BASED_CTLS2, u64::from(proc2))?;
            vmwrite(vmcs::VM_EXIT_CTLS, u64::from(exit_ctls))?;
            vmwrite(vmcs::VM_ENTRY_CTLS, u64::from(entry_ctls))?;
            vmwrite(vmcs::EXCEPTION_BITMAP, u64::from(events::EXCEPTION_INTERCEPTS))?;
            vmwrite(vmcs::CR3_TARGET_COUNT, 0)?;
            vmwrite(vmcs::VM_EXIT_MSR_STORE_COUNT, 0)?;
            vmwrite(vmcs::VM_EXIT_MSR_LOAD_COUNT, 0)?;
            vmwrite(vmcs::VM_ENTRY_MSR_LOAD_COUNT, 0)?;
            vmwrite(vmcs::MSR_BITMAP, self.msr_bitmap_pa.0)?;
            vmwrite(vmcs::EPT_POINTER, eptp)?;
            vmwrite(vmcs::VMCS_LINK_PTR, u64::MAX)?;
            vmwrite(vmcs::GUEST_ACTIVITY_STATE, 0)?;
            vmwrite(vmcs::GUEST_PENDING_DBG_EXCEPTIONS, 0)?;
            vmwrite(vmcs::GUEST_IA32_DEBUGCTL, 0)?;
            if self.caps.has_vpid {
                vmwrite(vmcs::VPID, u64::from(self.vpid))?;
            }
        }
        Ok(())
    }

    fn write_host_state(&self, core_id: u32) -> Result<(), HalError> {
        let (gdt_base, _) = gdt::gdt_desc(core_id);
        let (tss_base, _) = gdt::tss_desc(core_id);
        let (idt_base, _) = idt::idt_desc();
        unsafe {
            vmwrite(vmcs::HOST_CS_SEL, u64::from(gdt::KERNEL_CS))?;
            vmwrite(vmcs::HOST_DS_SEL, u64::from(gdt::KERNEL_DS))?;
            vmwrite(vmcs::HOST_ES_SEL, u64::from(gdt::KERNEL_DS))?;
            vmwrite(vmcs::HOST_SS_SEL, u64::from(gdt::KERNEL_DS))?;
            vmwrite(vmcs::HOST_FS_SEL, 0)?;
            vmwrite(vmcs::HOST_GS_SEL, 0)?;
            vmwrite(vmcs::HOST_TR_SEL, u64::from(gdt::TSS_SEL))?;
            vmwrite(vmcs::HOST_CR0, read_cr0())?;
            vmwrite(vmcs::HOST_CR3, read_cr3())?;
            vmwrite(vmcs::HOST_CR4, read_cr4())?;
            vmwrite(vmcs::HOST_FS_BASE, rdmsr(MSR_FS_BASE))?;
            vmwrite(vmcs::HOST_GS_BASE, rdmsr(MSR_GS_BASE))?;
            vmwrite(vmcs::HOST_TR_BASE, tss_base)?;
            vmwrite(vmcs::HOST_GDTR_BASE, gdt_base)?;
            vmwrite(vmcs::HOST_IDTR_BASE, idt_base)?;
            vmwrite(vmcs::HOST_IA32_PAT, rdmsr(MSR_PAT))?;
            vmwrite(vmcs::HOST_IA32_EFER, rdmsr(MSR_EFER))?;
            vmwrite(vmcs::HOST_SYSENTER_CS, rdmsr(MSR_IA32_SYSENTER_CS))?;
            vmwrite(vmcs::HOST_SYSENTER_ESP, rdmsr(MSR_IA32_SYSENTER_ESP))?;
            vmwrite(vmcs::HOST_SYSENTER_EIP, rdmsr(MSR_IA32_SYSENTER_EIP))?;
            vmwrite(vmcs::HOST_RIP, vmx_vmexit_stub as *const () as u64)?;
        }
        Ok(())
    }

    fn write_seg(sel_f: u64, lim_f: u64, ar_f: u64, base_f: u64, seg: VcpuSegment) -> Result<(), HalError> {
        unsafe {
            vmwrite(sel_f, u64::from(seg.selector))?;
            vmwrite(lim_f, u64::from(seg.limit))?;
            vmwrite(ar_f, u64::from(seg.to_vmx_ar()))?;
            vmwrite(base_f, seg.base)?;
        }
        Ok(())
    }

    fn read_seg(sel_f: u64, lim_f: u64, ar_f: u64, base_f: u64) -> VcpuSegment {
        unsafe {
            VcpuSegment::from_vmx_ar(vmread(base_f), vmread(lim_f) as u32, vmread(sel_f) as u16, vmread(ar_f) as u32)
        }
    }

    fn flush_guest_state_to_vmcs(&mut self) -> Result<(), HalError> {
        if self.sregs_dirty {
            let s = self.sregs_cache;
            Self::write_seg(vmcs::GUEST_CS_SEL, vmcs::GUEST_CS_LIMIT, vmcs::GUEST_CS_AR, vmcs::GUEST_CS_BASE, s.cs)?;
            Self::write_seg(vmcs::GUEST_DS_SEL, vmcs::GUEST_DS_LIMIT, vmcs::GUEST_DS_AR, vmcs::GUEST_DS_BASE, s.ds)?;
            Self::write_seg(vmcs::GUEST_ES_SEL, vmcs::GUEST_ES_LIMIT, vmcs::GUEST_ES_AR, vmcs::GUEST_ES_BASE, s.es)?;
            Self::write_seg(vmcs::GUEST_FS_SEL, vmcs::GUEST_FS_LIMIT, vmcs::GUEST_FS_AR, vmcs::GUEST_FS_BASE, s.fs)?;
            Self::write_seg(vmcs::GUEST_GS_SEL, vmcs::GUEST_GS_LIMIT, vmcs::GUEST_GS_AR, vmcs::GUEST_GS_BASE, s.gs)?;
            Self::write_seg(vmcs::GUEST_SS_SEL, vmcs::GUEST_SS_LIMIT, vmcs::GUEST_SS_AR, vmcs::GUEST_SS_BASE, s.ss)?;
            Self::write_seg(vmcs::GUEST_TR_SEL, vmcs::GUEST_TR_LIMIT, vmcs::GUEST_TR_AR, vmcs::GUEST_TR_BASE, s.tr)?;
            Self::write_seg(vmcs::GUEST_LDTR_SEL, vmcs::GUEST_LDTR_LIMIT, vmcs::GUEST_LDTR_AR, vmcs::GUEST_LDTR_BASE, s.ldt)?;

            let cr0_fixed0 = rdmsr(MSR_IA32_VMX_CR0_FIXED0);
            let cr0_fixed1 = rdmsr(MSR_IA32_VMX_CR0_FIXED1);
            let cr4_fixed0 = rdmsr(MSR_IA32_VMX_CR4_FIXED0);
            let cr4_fixed1 = rdmsr(MSR_IA32_VMX_CR4_FIXED1);

            let eff_cr0_f0 = if self.caps.has_unrestricted_guest { cr0_fixed0 & !(CR0_PE | CR0_PG) } else { cr0_fixed0 };
            let guest_cr0 = (s.cr0 | eff_cr0_f0) & cr0_fixed1;
            let guest_cr4 = ((s.cr4 | CR4_VMXE) | cr4_fixed0) & cr4_fixed1;
            let mut efer = s.efer;
            if (s.cr0 & CR0_PG != 0) && (s.cr4 & CR4_PAE != 0) && (efer & EFER_LME != 0) {
                efer |= EFER_LMA;
            }
            let ia32e_guest = (efer & EFER_LMA != 0) && (s.cr0 & CR0_PG != 0);
            let entry_msr = if self.caps.has_true_ctls { MSR_IA32_VMX_TRUE_ENTRY_CTLS } else { MSR_IA32_VMX_ENTRY_CTLS };
            let mut entry_want = ENTRY_LOAD_DEBUG_CONTROLS | vmcs::ENTRY_LOAD_IA32_PAT | vmcs::ENTRY_LOAD_IA32_EFER;
            if ia32e_guest {
                entry_want |= vmcs::ENTRY_IA32E_MODE_GUEST;
            }
            let entry_ctls = adjust_ctls(entry_want, entry_msr);

            unsafe {
                vmwrite(vmcs::GUEST_GDTR_BASE, s.gdt.base)?;
                vmwrite(vmcs::GUEST_GDTR_LIMIT, u64::from(s.gdt.limit))?;
                vmwrite(vmcs::GUEST_IDTR_BASE, s.idt.base)?;
                vmwrite(vmcs::GUEST_IDTR_LIMIT, u64::from(s.idt.limit))?;
                vmwrite(vmcs::GUEST_CR0, guest_cr0)?;
                vmwrite(vmcs::GUEST_CR3, s.cr3)?;
                vmwrite(vmcs::GUEST_CR4, guest_cr4)?;
                vmwrite(vmcs::CR0_GUEST_HOST_MASK, 0)?;
                vmwrite(vmcs::CR0_READ_SHADOW, s.cr0)?;
                vmwrite(vmcs::CR4_GUEST_HOST_MASK, CR4_VMXE)?;
                vmwrite(vmcs::CR4_READ_SHADOW, s.cr4 & !CR4_VMXE)?;
                vmwrite(vmcs::GUEST_IA32_EFER, efer)?;
                vmwrite(vmcs::GUEST_IA32_PAT, if s.pat == 0 { GUEST_DEFAULT_PAT } else { s.pat })?;
                vmwrite(vmcs::GUEST_SYSENTER_CS, s.sysenter_cs)?;
                vmwrite(vmcs::GUEST_SYSENTER_ESP, s.sysenter_esp)?;
                vmwrite(vmcs::GUEST_SYSENTER_EIP, s.sysenter_eip)?;
                vmwrite(vmcs::VM_ENTRY_CTLS, u64::from(entry_ctls))?;
            }
            self.sregs_dirty = false;
        }

        if self.regs_dirty {
            self.gprs = VmxGprs {
                rax: self.regs_cache.rax,
                rbx: self.regs_cache.rbx,
                rcx: self.regs_cache.rcx,
                rdx: self.regs_cache.rdx,
                rsi: self.regs_cache.rsi,
                rdi: self.regs_cache.rdi,
                rbp: self.regs_cache.rbp,
                r8: self.regs_cache.r8,
                r9: self.regs_cache.r9,
                r10: self.regs_cache.r10,
                r11: self.regs_cache.r11,
                r12: self.regs_cache.r12,
                r13: self.regs_cache.r13,
                r14: self.regs_cache.r14,
                r15: self.regs_cache.r15,
            };
            unsafe {
                vmwrite(vmcs::GUEST_RSP, self.regs_cache.rsp)?;
                vmwrite(vmcs::GUEST_RIP, self.regs_cache.rip)?;
                vmwrite(vmcs::GUEST_RFLAGS, self.regs_cache.rflags | 0x2)?;
            }
            self.regs_dirty = false;
        }

        if self.xstate_dirty {
            unsafe {
                vmwrite(vmcs::GUEST_DR7, self.guest_dr7)?;
                vmwrite(vmcs::GUEST_INTERRUPTIBILITY, u64::from(self.interrupt_shadow))?;
            }
            self.xstate_dirty = false;
        }
        Ok(())
    }

    fn sync_guest_state_from_vmcs(&mut self) {
        self.regs_cache = VcpuRegs {
            rax: self.gprs.rax,
            rbx: self.gprs.rbx,
            rcx: self.gprs.rcx,
            rdx: self.gprs.rdx,
            rsi: self.gprs.rsi,
            rdi: self.gprs.rdi,
            rsp: unsafe { vmread(vmcs::GUEST_RSP) },
            rbp: self.gprs.rbp,
            r8: self.gprs.r8,
            r9: self.gprs.r9,
            r10: self.gprs.r10,
            r11: self.gprs.r11,
            r12: self.gprs.r12,
            r13: self.gprs.r13,
            r14: self.gprs.r14,
            r15: self.gprs.r15,
            rip: unsafe { vmread(vmcs::GUEST_RIP) },
            rflags: unsafe { vmread(vmcs::GUEST_RFLAGS) },
        };
        self.sregs_cache.cs = Self::read_seg(vmcs::GUEST_CS_SEL, vmcs::GUEST_CS_LIMIT, vmcs::GUEST_CS_AR, vmcs::GUEST_CS_BASE);
        self.sregs_cache.ds = Self::read_seg(vmcs::GUEST_DS_SEL, vmcs::GUEST_DS_LIMIT, vmcs::GUEST_DS_AR, vmcs::GUEST_DS_BASE);
        self.sregs_cache.es = Self::read_seg(vmcs::GUEST_ES_SEL, vmcs::GUEST_ES_LIMIT, vmcs::GUEST_ES_AR, vmcs::GUEST_ES_BASE);
        self.sregs_cache.fs = Self::read_seg(vmcs::GUEST_FS_SEL, vmcs::GUEST_FS_LIMIT, vmcs::GUEST_FS_AR, vmcs::GUEST_FS_BASE);
        self.sregs_cache.gs = Self::read_seg(vmcs::GUEST_GS_SEL, vmcs::GUEST_GS_LIMIT, vmcs::GUEST_GS_AR, vmcs::GUEST_GS_BASE);
        self.sregs_cache.ss = Self::read_seg(vmcs::GUEST_SS_SEL, vmcs::GUEST_SS_LIMIT, vmcs::GUEST_SS_AR, vmcs::GUEST_SS_BASE);
        self.sregs_cache.tr = Self::read_seg(vmcs::GUEST_TR_SEL, vmcs::GUEST_TR_LIMIT, vmcs::GUEST_TR_AR, vmcs::GUEST_TR_BASE);
        self.sregs_cache.ldt = Self::read_seg(vmcs::GUEST_LDTR_SEL, vmcs::GUEST_LDTR_LIMIT, vmcs::GUEST_LDTR_AR, vmcs::GUEST_LDTR_BASE);
        unsafe {
            self.sregs_cache.gdt = VcpuDtable { base: vmread(vmcs::GUEST_GDTR_BASE), limit: vmread(vmcs::GUEST_GDTR_LIMIT) as u16, _pad: [0; 3] };
            self.sregs_cache.idt = VcpuDtable { base: vmread(vmcs::GUEST_IDTR_BASE), limit: vmread(vmcs::GUEST_IDTR_LIMIT) as u16, _pad: [0; 3] };
            self.sregs_cache.cr0 = vmread(vmcs::GUEST_CR0);
            self.sregs_cache.cr3 = vmread(vmcs::GUEST_CR3);
            self.sregs_cache.cr4 = vmread(vmcs::GUEST_CR4) & !CR4_VMXE;
            self.sregs_cache.efer = vmread(vmcs::GUEST_IA32_EFER);
            self.sregs_cache.pat = vmread(vmcs::GUEST_IA32_PAT);
            self.sregs_cache.sysenter_cs = vmread(vmcs::GUEST_SYSENTER_CS);
            self.sregs_cache.sysenter_esp = vmread(vmcs::GUEST_SYSENTER_ESP);
            self.sregs_cache.sysenter_eip = vmread(vmcs::GUEST_SYSENTER_EIP);
            self.guest_dr7 = vmread(vmcs::GUEST_DR7);
            self.interrupt_shadow = vmread(vmcs::GUEST_INTERRUPTIBILITY) as u8;
        }
    }

    fn set_irq_window_exiting(&self, enable: bool) -> Result<(), HalError> {
        let mut proc = unsafe { vmread(vmcs::PROC_BASED_CTLS) } as u32;
        if enable {
            proc |= vmcs::PROC_INTERRUPT_WINDOW_EXITING;
        } else {
            proc &= !vmcs::PROC_INTERRUPT_WINDOW_EXITING;
        }
        unsafe { vmwrite(vmcs::PROC_BASED_CTLS, u64::from(proc)) }
    }

    fn guest_ready_for_irq(&self) -> bool {
        self.regs_cache.rflags & RFLAGS_IF != 0 && self.interrupt_shadow & 0b11 == 0
    }

    fn prepare_entry_vmcs(&mut self, generation: u64, eptp: u64, request_irq_window: bool) -> Result<bool, HalError> {
        if self.seen_npt_gen != generation {
            // Fall back to an all-context flush only on CPUs lacking type 1.
            invept_pinned(self.caps.has_invept_single.then_some(eptp))?;
            self.seen_npt_gen = generation;
        }
        let ready = self.guest_ready_for_irq();
        unsafe { vmwrite(vmcs::VM_ENTRY_INTR_INFO, 0) }?;

        if let Some(irq) = self.pending_irqs.peek() {
            let can_inject = if irq.kind == IRQ_KIND_INTR { ready } else { true };
            if can_inject {
                let _ = self.pending_irqs.pop();
                let info = u64::from(irq.vector)
                    | ((u64::from(irq.kind) & 0x7) << 8)
                    | ((u64::from(irq.has_error_code) & 1) << 11)
                    | (1u64 << 31);
                unsafe {
                    vmwrite(vmcs::VM_ENTRY_INTR_INFO, info)?;
                    if irq.has_error_code != 0 {
                        vmwrite(vmcs::VM_ENTRY_EXCEPTION_ERR, u64::from(irq.error_code))?;
                    }
                }
                self.set_irq_window_exiting(false)?;
                return Ok(false);
            }
            self.set_irq_window_exiting(true)?;
            return Ok(false);
        }

        if request_irq_window {
            if ready {
                self.set_irq_window_exiting(false)?;
                return Ok(true);
            }
            self.set_irq_window_exiting(true)?;
        } else {
            self.set_irq_window_exiting(false)?;
        }
        Ok(false)
    }

    fn requeue_undelivered_event_vmcs(&mut self) {
        let info = unsafe { vmread(vmcs::IDT_VECTORING_INFO) };
        if info & (1u64 << 31) != 0 {
            let has_err = ((info >> 11) & 1) as u8;
            let err_code = if has_err != 0 { unsafe { vmread(vmcs::IDT_VECTORING_ERR) as u32 } } else { 0 };
            self.pending_irqs.requeue(IrqInject {
                vector: (info & 0xFF) as u8,
                kind: ((info >> 8) & 0x7) as u8,
                has_error_code: has_err,
                _pad: 0,
                error_code: err_code,
            });
        }
    }

    /// Stores what an emulated instruction, or one iteration of it, did.
    fn finish_insn(&mut self, regs: &VcpuRegs, run: &mut VcpuRunState) {
        self.regs_cache = *regs;
        self.regs_dirty = true;
        // Completing the intercepted instruction ends any preceding STI/MOV SS shadow.
        if self.interrupt_shadow & 0b11 != 0 {
            self.interrupt_shadow &= !0b11;
            self.xstate_dirty = true;
        }
        run.ready_for_irq = u8::from(self.guest_ready_for_irq() && self.pending_irqs.is_empty());
    }

    /// One iteration of a string instruction. True when `run` holds an exit.
    fn run_string(&mut self, insn: StringInsn, ept: &NestedPageTable, run: &mut VcpuRunState, ctx: &VcpuRunContext<'_>) -> Result<bool, HalError> {
        let (mut regs, cpl) = (self.regs_cache, self.cpl());
        let next = begin_string(insn, &mut self.pending_completion, &mut regs, &self.sregs_cache, cpl, run, ept, ctx)?;
        // A read has done nothing yet: `run_once` finishes it with the value.
        if !matches!(next, StringNext::Read { .. }) {
            self.finish_insn(&regs, run);
        }
        Ok(next != StringNext::Resume)
    }

    /// The DPL of SS is the CPL under VMX.
    fn cpl(&self) -> u8 {
        (self.sregs_cache.ss.attrib >> 5 & 3) as u8
    }

    fn guest_is_64bit(&self) -> bool {
        (self.sregs_cache.efer & EFER_LMA != 0) && (self.sregs_cache.cs.attrib & (1 << 9) != 0)
    }
}

impl Drop for VmxVcpu {
    fn drop(&mut self) {
        if self.release_from_core().is_err() {
            // No page may be recycled while hardware could still own it.
            kprintln!("[vmx] quarantining uncleared VMCS and MSR bitmap");
            return;
        }
        let _ = mm::free_order(self.msr_bitmap_pa, 0);
        let _ = mm::free_order(self.vmcs_pa, 0);
    }
}

impl ArchVcpu for VmxVcpu {
    fn get_regs(&self) -> VcpuRegs {
        self.regs_cache
    }

    fn set_regs(&mut self, regs: &VcpuRegs) -> Result<(), HalError> {
        self.pending_completion = PendingCompletion::None;
        self.regs_cache = *regs;
        self.regs_cache.rflags |= 0x2;
        self.regs_dirty = true;
        Ok(())
    }

    fn get_sregs(&self) -> VcpuSregs {
        self.sregs_cache
    }

    fn set_sregs(&mut self, sregs: &VcpuSregs) -> Result<(), HalError> {
        if !policy::valid_msr_addresses(sregs.kernel_gs_base, sregs.lstar, sregs.cstar, sregs.sfmask) {
            return Err(HalError::InvalidArg);
        }
        self.sregs_cache = *sregs;
        if self.sregs_cache.apic_base == 0 {
            self.sregs_cache.apic_base = GUEST_DEFAULT_APIC_BASE;
        }
        if self.sregs_cache.pat == 0 {
            self.sregs_cache.pat = GUEST_DEFAULT_PAT;
        }
        self.sregs_dirty = true;
        Ok(())
    }

    fn get_xstate(&self) -> VcpuXstate {
        VcpuXstate {
            fxsave: self.guest_fpu.0,
            dr6: self.guest_dr6,
            dr7: self.guest_dr7,
            interrupt_shadow: self.interrupt_shadow,
            ..VcpuXstate::default()
        }
    }

    fn set_xstate(&mut self, state: &VcpuXstate) -> Result<(), HalError> {
        // STI and MOV SS blocking are mutually exclusive. Preserve NMI blocking too.
        let shadow = state.interrupt_shadow;
        if shadow & !0b1011 != 0 || shadow & 3 == 3 {
            return Err(HalError::InvalidArg);
        }
        self.guest_fpu.0 = state.fxsave;
        self.guest_dr6 = state.dr6;
        self.guest_dr7 = state.dr7;
        self.interrupt_shadow = shadow;
        self.xstate_dirty = true;
        Ok(())
    }

    fn pending_irqs(&mut self) -> &mut IrqQueue {
        &mut self.pending_irqs
    }

    fn run_once(&mut self, ept: NestedPageTable, run: &mut VcpuRunState, ctx: &VcpuRunContext<'_>) -> Result<(), HalError> {
        if run.complete_pending != 0 {
            let mut regs = self.regs_cache;
            let mut pending = self.pending_completion;
            let exits = apply_pending_completion(&mut pending, &mut regs, run, &ept, ctx);
            self.pending_completion = pending;
            let exits = exits?;
            self.finish_insn(&regs, run);
            if exits {
                // The destination of a copy between two devices.
                run.guest_rip = regs.rip;
                return Ok(());
            }
        }

        for _ in 0..MAX_INNER_EXITS {
            sched::preempt_disable();
            if let Err(e) = init_current_cpu_pinned(self.caps) {
                sched::preempt_enable();
                return Err(e);
            }
            if let Err(e) = self.load_vmcs_pinned(ept.eptp()) {
                sched::preempt_enable();
                return Err(e);
            }
            if let Err(e) = self.flush_guest_state_to_vmcs() {
                sched::preempt_enable();
                return Err(e);
            }

            // Publish only after migration, with IRQs masked so a racing IPI forces VM exit.
            let flags = X64::disable_irqs();
            let (kicked, generation) = ctx.enter_guest();
            let window = if kicked { Ok(false) } else { self.prepare_entry_vmcs(generation, ept.eptp(), run.request_irq_window != 0) };
            if kicked || !matches!(window, Ok(false)) {
                ctx.leave_guest();
                X64::restore_irqs(flags);
                sched::preempt_enable();
                window?;
                run.ready_for_irq = u8::from(self.guest_ready_for_irq() && self.pending_irqs.is_empty());
                run.exit_reason = if kicked { VcpuExitReason::Interrupted } else { VcpuExitReason::IrqWindowOpen } as u32;
                run.guest_rip = self.regs_cache.rip;
                return Ok(());
            }

            let cur_core = cpu_local().id();
            // Save host MSRs not in VMCS host state & swap guest FPU/MSRs with interrupts off.
            let host_kgs = rdmsr(MSR_KERNEL_GS_BASE);
            let host_star = rdmsr(MSR_STAR);
            let host_lstar = rdmsr(MSR_LSTAR);
            let host_cstar = rdmsr(MSR_CSTAR);
            let host_fmask = rdmsr(MSR_FMASK);

            let mut host_fpu = MaybeUninit::<FpuState>::uninit();
            let entry_failed = unsafe {
                wrmsr(MSR_KERNEL_GS_BASE, self.sregs_cache.kernel_gs_base);
                wrmsr(MSR_STAR, self.sregs_cache.star);
                wrmsr(MSR_LSTAR, self.sregs_cache.lstar);
                wrmsr(MSR_CSTAR, self.sregs_cache.cstar);
                wrmsr(MSR_FMASK, self.sregs_cache.sfmask);

                // DR6 has no VMCS field. Switch it while pinned with interrupts masked.
                // SET_XSTATE rejects reserved upper bits before this MOV to DR6.
                let host_dr6: u64;
                asm!("mov {}, dr6", "mov dr6, {}", out(reg) host_dr6, in(reg) self.guest_dr6, options(nostack, preserves_flags));
                guest_fpu_enter(host_fpu.as_mut_ptr(), &self.guest_fpu);
                let fail = vmx_vmenter(&mut self.gprs, u64::from(self.launched));
                guest_fpu_leave(&mut self.guest_fpu, host_fpu.as_ptr());
                asm!("mov {}, dr6", "mov dr6, {}", out(reg) self.guest_dr6, in(reg) host_dr6, options(nostack, preserves_flags));

                // Intel VM-exit resets GDTR and IDTR limits to 0xFFFF: restore immediately.
                gdt::reload_gdtr(cur_core);
                idt::load();

                self.sregs_cache.kernel_gs_base = rdmsr(MSR_KERNEL_GS_BASE);
                self.sregs_cache.star = rdmsr(MSR_STAR);
                self.sregs_cache.lstar = rdmsr(MSR_LSTAR);
                self.sregs_cache.cstar = rdmsr(MSR_CSTAR);
                self.sregs_cache.sfmask = rdmsr(MSR_FMASK);

                wrmsr(MSR_KERNEL_GS_BASE, host_kgs);
                wrmsr(MSR_STAR, host_star);
                wrmsr(MSR_LSTAR, host_lstar);
                wrmsr(MSR_CSTAR, host_cstar);
                wrmsr(MSR_FMASK, host_fmask);
                fail
            };
            ctx.leave_guest();

            if entry_failed != 0 {
                let instr_err = unsafe { vmread(vmcs::VM_INSTR_ERROR) };
                X64::restore_irqs(flags);
                sched::preempt_enable();
                run.exit_reason = VcpuExitReason::Shutdown as u32;
                run.raw_exit_code = instr_err;
                run.guest_rip = self.regs_cache.rip;
                return Ok(());
            }

            self.launched = true;
            self.requeue_undelivered_event_vmcs();
            self.sync_guest_state_from_vmcs();

            let raw_reason = unsafe { vmread(vmcs::EXIT_REASON) };
            let basic_reason = (raw_reason & 0xFFFF) as u32;
            let exit_qual = unsafe { vmread(vmcs::EXIT_QUALIFICATION) };
            let gpa = unsafe { vmread(vmcs::GUEST_PHYSICAL_ADDR) };
            let insn_len = unsafe { vmread(vmcs::EXIT_INSN_LEN) };
            let ready_for_irq = self.guest_ready_for_irq() && self.pending_irqs.is_empty();

            if basic_reason == 0 && policy::host_nmi(raw_reason, unsafe { vmread(vmcs::EXIT_INTR_INFO) }) {
                // SAFETY: the host MSRs, FPU and descriptor tables are restored.
                // Deliver through the host NMI gate on the exiting CPU. IRET
                // also clears the NMI blocking established on VM exit.
                unsafe { asm!("int 2") };
                X64::restore_irqs(flags);
                sched::preempt_enable();
                run.exit_reason = VcpuExitReason::Interrupted as u32;
                run.guest_rip = self.regs_cache.rip;
                return Ok(());
            }

            let intercepted = if basic_reason == EXIT_REASON_EXCEPTION_NMI {
                let event = events::intercepted_exception(unsafe { vmread(vmcs::EXIT_INTR_INFO) }, unsafe { vmread(vmcs::EXIT_INTR_ERR) } as u32);
                // An entry with TF set and STI or MOV SS blocking is refused unless the
                // single step is marked pending, which this kind of exit does not do.
                if self.regs_cache.rflags & RFLAGS_TF != 0 && self.interrupt_shadow & 0b11 != 0 {
                    // SAFETY: this VMCS is current here, before preemption is enabled.
                    let marked = unsafe { vmwrite(vmcs::GUEST_PENDING_DBG_EXCEPTIONS, vmread(vmcs::GUEST_PENDING_DBG_EXCEPTIONS) | PENDING_DBG_BS) };
                    debug_assert!(marked.is_ok());
                }
                event
            } else {
                None
            };

            // Re-enable host interrupts (services any pending physical IRQ cleanly!) and preemption.
            X64::restore_irqs(flags);
            sched::preempt_enable();

            let rip = self.regs_cache.rip;
            run.raw_exit_code = raw_reason;
            run.raw_exit_info1 = exit_qual;
            run.raw_exit_info2 = gpa;
            run.guest_rip = rip;
            run.ready_for_irq = u8::from(ready_for_irq);

            // Handle VM-entry failure bit 31.
            if raw_reason & (1u64 << 31) != 0 {
                run.exit_reason = VcpuExitReason::Shutdown as u32;
                return Ok(());
            }

            match basic_reason {
                vmcs::EXIT_REASON_EXTERNAL_INTERRUPT => {
                    sched::yield_now();
                    if ctx.kicked() {
                        run.exit_reason = VcpuExitReason::Interrupted as u32;
                        return Ok(());
                    }
                    continue;
                }
                vmcs::EXIT_REASON_INTERRUPT_WINDOW => {
                    if !self.pending_irqs.is_empty() {
                        continue;
                    }
                    run.exit_reason = VcpuExitReason::IrqWindowOpen as u32;
                    run.ready_for_irq = 1;
                    return Ok(());
                }
                vmcs::EXIT_REASON_CPUID => {
                    let leaf = self.regs_cache.rax as u32;
                    let subleaf = self.regs_cache.rcx as u32;
                    let (a, b, c, d) = query_sanitized_cpuid(leaf, subleaf);
                    let next_rip = rip.wrapping_add(if insn_len != 0 { insn_len } else { 2 });
                    run.exit_reason = VcpuExitReason::Cpuid as u32;
                    run.gpa_or_port = u64::from(leaf);
                    run.data = u64::from(a) | (u64::from(b) << 32);
                    run.data_hi = u64::from(c) | (u64::from(d) << 32);
                    self.pending_completion = PendingCompletion::Cpuid { leaf, subleaf, next_rip };
                    return Ok(());
                }
                EXIT_REASON_EXCEPTION_NMI if intercepted.is_some() => {
                    let Some((event, int1)) = intercepted else { continue };
                    if event.vector == events::VEC_DB {
                        self.guest_dr6 = events::dr6_on_debug(self.guest_dr6, exit_qual);
                        self.guest_dr7 = events::dr7_on_debug(self.guest_dr7);
                        self.xstate_dirty = true;
                    }
                    if int1 {
                        self.regs_cache.rip = rip.wrapping_add(insn_len);
                        self.regs_dirty = true;
                        self.interrupt_shadow &= !0b11;
                    }
                    self.pending_irqs.raise(event);
                    continue;
                }
                EXIT_REASON_INVD => {
                    // Skipped: it would throw away modified lines of the host as well, and a
                    // guest may not count on any line being lost.
                    self.regs_cache.rip = rip.wrapping_add(insn_len);
                    self.regs_dirty = true;
                    if self.interrupt_shadow & 0b11 != 0 {
                        self.interrupt_shadow &= !0b11;
                        self.xstate_dirty = true;
                    }
                    continue;
                }
                vmcs::EXIT_REASON_HLT => {
                    self.regs_cache.rip = rip.wrapping_add(if insn_len != 0 { insn_len } else { 1 });
                    self.regs_dirty = true;
                    // Completing HLT ends any preceding STI/MOV SS shadow (e.g. `sti; hlt`).
                    if self.interrupt_shadow & 0b11 != 0 {
                        self.interrupt_shadow &= !0b11;
                        self.xstate_dirty = true;
                    }
                    run.ready_for_irq = u8::from(self.guest_ready_for_irq() && self.pending_irqs.is_empty());
                    run.exit_reason = VcpuExitReason::Hlt as u32;
                    return Ok(());
                }
                vmcs::EXIT_REASON_IO_INSTRUCTION => {
                    let size: u8 = match exit_qual & 0x7 {
                        0 => 1,
                        1 => 2,
                        _ => 4,
                    };
                    let is_in = exit_qual & (1 << 3) != 0;
                    let is_str = exit_qual & (1 << 4) != 0;
                    let port = (exit_qual >> 16) & 0xFFFF;
                    let next_rip = rip.wrapping_add(insn_len);
                    run.access_size = size;
                    run.gpa_or_port = port;

                    if is_str {
                        let done = fetch_string(&ept, &self.sregs_cache, rip).and_then(|insn| self.run_string(insn, &ept, run, ctx));
                        match done {
                            Ok(true) => return Ok(()),
                            Ok(false) => continue,
                            Err(_) => {
                                run.exit_reason = VcpuExitReason::InternalError as u32;
                                return Ok(());
                            }
                        }
                    }

                    if is_in {
                        run.exit_reason = VcpuExitReason::IoIn as u32;
                        self.pending_completion = PendingCompletion::IoIn { size, next_rip };
                    } else {
                        let mask = match size {
                            1 => 0xFF,
                            2 => 0xFFFF,
                            _ => 0xFFFF_FFFF,
                        };
                        run.data = self.regs_cache.rax & mask;
                        run.exit_reason = VcpuExitReason::IoOut as u32;
                        self.regs_cache.rip = next_rip;
                        self.regs_dirty = true;
                    }
                    return Ok(());
                }
                vmcs::EXIT_REASON_MSR_READ | vmcs::EXIT_REASON_MSR_WRITE => {
                    let is_write = basic_reason == vmcs::EXIT_REASON_MSR_WRITE;
                    let msr = self.regs_cache.rcx as u32;
                    let next_rip = rip.wrapping_add(if insn_len != 0 { insn_len } else { 2 });
                    match msr {
                        MSR_EFER => {
                            if is_write {
                                let val = (self.regs_cache.rax & 0xFFFF_FFFF) | ((self.regs_cache.rdx & 0xFFFF_FFFF) << 32);
                                self.sregs_cache.efer = val;
                                self.sregs_dirty = true;
                            } else {
                                let val = self.sregs_cache.efer;
                                self.regs_cache.rax = val & 0xFFFF_FFFF;
                                self.regs_cache.rdx = val >> 32;
                            }
                            self.regs_cache.rip = next_rip;
                            self.regs_dirty = true;
                            continue;
                        }
                        MSR_PAT => {
                            if is_write {
                                let val = (self.regs_cache.rax & 0xFFFF_FFFF) | ((self.regs_cache.rdx & 0xFFFF_FFFF) << 32);
                                self.sregs_cache.pat = val;
                                self.sregs_dirty = true;
                            } else {
                                let val = self.sregs_cache.pat;
                                self.regs_cache.rax = val & 0xFFFF_FFFF;
                                self.regs_cache.rdx = val >> 32;
                            }
                            self.regs_cache.rip = next_rip;
                            self.regs_dirty = true;
                            continue;
                        }
                        MSR_IA32_MISC_ENABLE => {
                            if !is_write {
                                self.regs_cache.rax = 1;
                                self.regs_cache.rdx = 0;
                            }
                            self.regs_cache.rip = next_rip;
                            self.regs_dirty = true;
                            continue;
                        }
                        _ => {
                            run.gpa_or_port = u64::from(msr);
                            if is_write {
                                run.data = (self.regs_cache.rax & 0xFFFF_FFFF) | ((self.regs_cache.rdx & 0xFFFF_FFFF) << 32);
                                run.exit_reason = VcpuExitReason::Wrmsr as u32;
                                self.regs_cache.rip = next_rip;
                                self.regs_dirty = true;
                            } else {
                                run.exit_reason = VcpuExitReason::Rdmsr as u32;
                                self.pending_completion = PendingCompletion::Rdmsr { next_rip };
                            }
                            return Ok(());
                        }
                    }
                }
                vmcs::EXIT_REASON_EPT_VIOLATION => {
                    let ept_present = (exit_qual & 0b111_000) != 0;
                    let is_write = (exit_qual & 0b10) != 0;
                    if ept_present && is_write && ctx.handle_write_fault(&ept, gpa)? {
                        // Retry the same instruction, including guest page-walk A/D updates.
                        continue;
                    }
                    if ept_present && exit_qual & 0b100 != 0 && ctx.handle_fetch_fault(&ept, gpa)? {
                        continue;
                    }
                    let mut insn = [0u8; 15];
                    let Ok(avail) = fetch_guest_insn_bytes(&ept, &self.sregs_cache, rip, &mut insn) else {
                        run.exit_reason = VcpuExitReason::InternalError as u32;
                        return Ok(());
                    };
                    // The element's own addresses decide between RAM, ROM and MMIO: only one of
                    // the two sides faulted. A mapped page faults here only for a ROM write.
                    if let Ok(string) = hv_decode::decode_string(&insn[..avail], CodeSize::of(&self.sregs_cache)) {
                        if (!ept_present || is_write) && string_after_memory_exit(&string, self.cpl(), self.regs_cache.rflags) {
                            match self.run_string(string, &ept, run, ctx) {
                                Ok(true) => return Ok(()),
                                Ok(false) => continue,
                                Err(_) => {}
                            }
                        }
                        run.exit_reason = VcpuExitReason::InternalError as u32;
                        return Ok(());
                    }
                    let is_64 = self.guest_is_64bit();
                    let Ok((decoded, dst_width)) = hv_decode::decode_mmio_with_dst_width(&insn[..avail], is_64) else {
                        run.exit_reason = VcpuExitReason::InternalError as u32;
                        return Ok(());
                    };
                    let next_rip = rip.wrapping_add(u64::from(decoded.insn_len));

                    // Write to present read-only ROM page: ignore cleanly and advance RIP.
                    if ept_present && is_write {
                        self.regs_cache.rip = next_rip;
                        self.regs_dirty = true;
                        continue;
                    }
                    if ept_present {
                        run.exit_reason = VcpuExitReason::InternalError as u32;
                        return Ok(());
                    }

                    run.gpa_or_port = gpa;
                    match decoded.op {
                        MmioOp::Read { size, .. } => {
                            run.exit_reason = VcpuExitReason::MmioRead as u32;
                            run.access_size = size;
                            self.pending_completion = PendingCompletion::MmioRead { op: decoded.op, dst_width, next_rip };
                        }
                        MmioOp::Write { size, .. } => {
                            run.exit_reason = VcpuExitReason::MmioWrite as u32;
                            run.access_size = size;
                            run.data = hv_decode::eval_mmio_write(&self.regs_cache, decoded.op);
                            self.regs_cache.rip = next_rip;
                            self.regs_dirty = true;
                        }
                    }
                    return Ok(());
                }
                vmcs::EXIT_REASON_TRIPLE_FAULT | vmcs::EXIT_REASON_INVALID_GUEST_STATE => {
                    run.exit_reason = VcpuExitReason::Shutdown as u32;
                    return Ok(());
                }
                _ => {
                    run.exit_reason = VcpuExitReason::InternalError as u32;
                    return Ok(());
                }
            }
        }

        run.exit_reason = VcpuExitReason::Interrupted as u32;
        run.guest_rip = self.regs_cache.rip;
        Ok(())
    }

    fn release_from_core(&mut self) -> Result<(), HalError> {
        let prev = self.loaded_core.load(Ordering::Acquire);
        if prev != u32::MAX {
            sched::preempt_disable();
            let result = self.remote_vmclear(prev);
            sched::preempt_enable();
            result?;
        }
        Ok(())
    }
}
