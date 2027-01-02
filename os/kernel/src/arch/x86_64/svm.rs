//! AMD-V (SVM + 4-level NPT) hypervisor backend.
//!
//! Strictly integer-only in kernel `.text`: FPU/SSE context swaps delegate exclusively to
//! `crate::arch::x86_64::context::{guest_fpu_enter, guest_fpu_leave}` so `tools/check_no_simd.sh` passes
//! with 0 violations.

use super::context::{guest_fpu_enter, guest_fpu_leave, FpuState, FxImage};
use super::percpu::cpu_local;
use super::vmm::{
    apply_pending_completion, begin_string, fetch_guest_insn_bytes, fetch_string, string_after_memory_exit, query_sanitized_cpuid, events, ArchVcpu, IrqQueue, PendingCompletion, VcpuRunContext,
    MAX_INNER_EXITS,
};
use super::{
    cpuid, rdmsr, wrmsr, CR0_PG, CR4_PAE, EFER_LMA, EFER_LME, EFER_SVME, MSR_CSTAR, MSR_EFER, MSR_FMASK, MSR_FS_BASE, MSR_GS_BASE, MSR_IA32_MISC_ENABLE,
    MSR_IA32_SYSENTER_CS, MSR_IA32_SYSENTER_EIP, MSR_IA32_SYSENTER_ESP, MSR_KERNEL_GS_BASE, MSR_LSTAR, MSR_PAT, MSR_STAR, MSR_VM_CR, MSR_VM_HSAVE_PA, RFLAGS_IF, X64,
};
use crate::mm::{self, phys_to_virt};
use crate::sched;
use core::arch::naked_asm;
use core::mem::MaybeUninit;
use core::sync::atomic::Ordering;
use makepad_os_core::hal::{Arch, HalError, PhysAddr};
use makepad_os_core::hv::{
    IrqInject, NestedPageTable, VcpuDtable, VcpuExitReason, VcpuRegs, VcpuRunState, VcpuSegment, VcpuSregs, VcpuXstate, Vmcb, VmcbSeg, GUEST_DEFAULT_APIC_BASE,
    GUEST_DEFAULT_PAT, IRQ_KIND_INTR, SVM_EXIT_CPUID, SVM_EXIT_HLT, SVM_EXIT_INTR, SVM_EXIT_INVALID, SVM_EXIT_IOIO, SVM_EXIT_MSR, SVM_EXIT_NMI, SVM_EXIT_NPF, SVM_EXIT_SHUTDOWN,
    SVM_EXIT_VINTR, SVM_INTERCEPT2_CLGI, SVM_INTERCEPT2_SKINIT, SVM_INTERCEPT2_STGI, SVM_INTERCEPT2_VMLOAD, SVM_INTERCEPT2_VMMCALL, SVM_INTERCEPT2_VMRUN, SVM_INTERCEPT2_VMSAVE,
    SVM_INTERCEPT_CPUID, SVM_INTERCEPT_HLT, SVM_INTERCEPT_INIT, SVM_INTERCEPT_INTR, SVM_INTERCEPT_IOIO_PROT, SVM_INTERCEPT_MSR_PROT, SVM_INTERCEPT_NMI, SVM_INTERCEPT_SHUTDOWN,
    SVM_INTERCEPT_VINTR, SVM_TLB_CTRL_FLUSH_ALL, SVM_TLB_CTRL_FLUSH_ASID, SVM_TLB_CTRL_NONE, SVM_V_IGN_TPR_BIT, SVM_V_INTR_MASKING_BIT, SVM_V_IRQ_BIT,
    SVM_V_TPR_MASK, VmcbCache, SVM_CLEAN_ALL, SVM_CLEAN_ASID, SVM_CLEAN_CONTROL_REGS, SVM_CLEAN_CR2, SVM_CLEAN_DEBUG_REGS, SVM_CLEAN_INTERCEPTS,
    SVM_CLEAN_NESTED_PAGING, SVM_CLEAN_NOT_CACHED, SVM_CLEAN_SEGMENTS, SVM_CLEAN_TABLES, SVM_CLEAN_VINTR,
};
use makepad_os_core::hv_decode::{self, CodeSize, MmioOp, StringInsn, StringNext};

const VM_CR_SVMDIS: u64 = 1 << 4;
/// XSETBV leaves the guest, as it always does under VMX: a guest is told it has no XSAVE, and
/// with AVX enabled it would reach the host's upper YMM halves.
const SVM_INTERCEPT2_XSETBV: u32 = 1 << 13;
const MSR_TSC: u32 = 0x10;
const IOPM_ORDER: usize = 2; // 16 KiB contiguous (covers 12 KiB AMD IOPM)
const MSRPM_ORDER: usize = 1; // 8 KiB contiguous (AMD MSRPM)

#[derive(Clone, Copy, Debug)]
pub struct SvmCaps {
    pub nasid: u32,
    pub has_npt: bool,
    pub has_nrips: bool,
    pub has_vmcb_clean: bool,
    pub has_flush_by_asid: bool,
    pub has_decode_assists: bool,
}

/// Probes CPUID and `MSR_VM_CR` for usable AMD-V SVM with Nested Paging.
pub fn probe() -> Option<SvmCaps> {
    if cpuid(0x8000_0000, 0).0 < 0x8000_000A {
        return None;
    }
    if cpuid(0x8000_0001, 0).2 & (1 << 2) == 0 {
        return None;
    }
    let (_, ebx, _, edx) = cpuid(0x8000_000A, 0);
    let nasid = ebx;
    let has_npt = edx & (1 << 0) != 0;
    if nasid < 2 || !has_npt {
        return None;
    }
    if rdmsr(MSR_VM_CR) & VM_CR_SVMDIS != 0 {
        return None;
    }
    Some(SvmCaps {
        nasid,
        has_npt,
        has_nrips: edx & (1 << 3) != 0,
        has_vmcb_clean: edx & (1 << 5) != 0,
        has_flush_by_asid: edx & (1 << 6) != 0,
        has_decode_assists: edx & (1 << 7) != 0,
    })
}

/// Enables SVM on the calling core (`EFER.SVME`, `MSR_VM_HSAVE_PA`, host `VMSAVE` buffer).
/// Idempotent.
#[cfg(feature = "selftest")]
pub fn ensure_cpu_init() -> Result<(), HalError> {
    if probe().is_none() {
        return Err(HalError::Unsupported);
    }
    sched::preempt_disable();
    let res = init_current_cpu_pinned();
    sched::preempt_enable();
    res
}

fn init_current_cpu_pinned() -> Result<(), HalError> {
    let cpu = cpu_local();
    if cpu.hv_enabled.load(Ordering::Acquire) {
        return Ok(());
    }
    let hsave_pa = mm::alloc_zeroed_frame().ok_or(HalError::OutOfMemory)?;
    let Some(host_vmcb_pa) = mm::alloc_zeroed_frame() else {
        let _ = mm::free_order(hsave_pa, 0);
        return Err(HalError::OutOfMemory);
    };
    unsafe {
        wrmsr(MSR_EFER, rdmsr(MSR_EFER) | EFER_SVME);
        wrmsr(MSR_VM_HSAVE_PA, hsave_pa.0);
    }
    cpu.hv_host_area_pa.store(hsave_pa.0, Ordering::Release);
    cpu.hv_host_vmcb_pa.store(host_vmcb_pa.0, Ordering::Release);
    cpu.hv_enabled.store(true, Ordering::Release);
    Ok(())
}

/// Guest GPRs saved/restored across `VMRUN` (RAX and RSP live inside the VMCB save area).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SvmGprs {
    rbx: u64, // +0x00
    rcx: u64, // +0x08
    rdx: u64, // +0x10
    rsi: u64, // +0x18
    rdi: u64, // +0x20
    rbp: u64, // +0x28
    r8: u64,  // +0x30
    r9: u64,  // +0x38
    r10: u64, // +0x40
    r11: u64, // +0x48
    r12: u64, // +0x50
    r13: u64, // +0x58
    r14: u64, // +0x60
    r15: u64, // +0x68
}

const _: () = {
    use core::mem::offset_of;
    assert!(offset_of!(SvmGprs, rbx) == 0x00);
    assert!(offset_of!(SvmGprs, rcx) == 0x08);
    assert!(offset_of!(SvmGprs, rdx) == 0x10);
    assert!(offset_of!(SvmGprs, rsi) == 0x18);
    assert!(offset_of!(SvmGprs, rdi) == 0x20);
    assert!(offset_of!(SvmGprs, rbp) == 0x28);
    assert!(offset_of!(SvmGprs, r8) == 0x30);
    assert!(offset_of!(SvmGprs, r15) == 0x68);
};

/// Integer-only world switch into AMD-V guest mode and back on `#VMEXIT`.
///
/// # Safety
/// Must run with preemption disabled on an SVM-initialized core; `guest_vmcb_pa` and
/// `host_vmcb_pa` must be 4 KiB-aligned valid physical addresses; `gprs` must be valid.
#[unsafe(naked)]
unsafe extern "C" fn svm_vmenter(guest_vmcb_pa: u64, host_vmcb_pa: u64, gprs: *mut SvmGprs) {
    naked_asm!(
        "push rbx",
        "push rbp",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "pushfq",
        "push rdi", // [rsp + 16] = guest_vmcb_pa
        "push rsi", // [rsp + 8]  = host_vmcb_pa
        "push rdx", // [rsp + 0]  = gprs ptr
        "clgi",
        "sti", // ensure physical RFLAGS.IF=1 for V_INTR_MASKING (GIF=0 keeps IRQs masked)
        "mov rax, rsi",
        "vmsave rax", // save host FS/GS/TR/LDTR/KERNEL_GS_BASE/STAR/LSTAR/CSTAR/SFMASK/SYSENTER
        "mov rax, rdi",
        "vmload rax", // load guest extra state
        // Load guest GPRs from [rdx] (keep rax = guest_vmcb_pa)
        "mov rbx, [rdx + 0x00]",
        "mov rcx, [rdx + 0x08]",
        "mov rsi, [rdx + 0x18]",
        "mov rdi, [rdx + 0x20]",
        "mov rbp, [rdx + 0x28]",
        "mov r8,  [rdx + 0x30]",
        "mov r9,  [rdx + 0x38]",
        "mov r10, [rdx + 0x40]",
        "mov r11, [rdx + 0x48]",
        "mov r12, [rdx + 0x50]",
        "mov r13, [rdx + 0x58]",
        "mov r14, [rdx + 0x60]",
        "mov r15, [rdx + 0x68]",
        "mov rdx, [rdx + 0x10]",
        "vmrun rax",
        // Save guest GPRs back to gprs ptr at [rsp + 0]
        "mov rax, [rsp + 0]",
        "mov [rax + 0x00], rbx",
        "mov [rax + 0x08], rcx",
        "mov [rax + 0x10], rdx",
        "mov [rax + 0x18], rsi",
        "mov [rax + 0x20], rdi",
        "mov [rax + 0x28], rbp",
        "mov [rax + 0x30], r8",
        "mov [rax + 0x38], r9",
        "mov [rax + 0x40], r10",
        "mov [rax + 0x48], r11",
        "mov [rax + 0x50], r12",
        "mov [rax + 0x58], r13",
        "mov [rax + 0x60], r14",
        "mov [rax + 0x68], r15",
        "mov rax, [rsp + 16]",
        "vmsave rax", // save guest extra state
        "mov rax, [rsp + 8]",
        "vmload rax", // restore host FS/GS/TR/LDTR/KERNEL_GS_BASE/STAR/...
        "add rsp, 24",
        "popfq", // restore host RFLAGS while GIF=0
        "stgi",  // restore GIF, keeping host IF clear until leave_guest
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbp",
        "pop rbx",
        "ret",
    )
}

/// Clears read/write intercept bits in the 8 KiB AMD MSRPM for a safe guest-owned MSR.
fn msrpm_allow(msrpm: &mut [u8; 8192], msr: u32, allow_read: bool, allow_write: bool) {
    let base_off = match msr {
        0x0000_0000..=0x0000_1FFF => 0x0000usize,
        0xC000_0000..=0xC000_1FFF => 0x0800usize,
        0xC001_0000..=0xC001_1FFF => 0x1000usize,
        _ => return,
    };
    let idx = (msr & 0x1FFF) as usize;
    let byte = base_off + (idx / 4);
    let shift = (idx % 4) * 2;
    if allow_read {
        msrpm[byte] &= !(1u8 << shift);
    }
    if allow_write {
        msrpm[byte] &= !(1u8 << (shift + 1));
    }
}

pub struct SvmVcpu {
    caps: SvmCaps,
    vmcb_pa: PhysAddr,
    vmcb_cache: VmcbCache,
    /// The VMCB as the last exit left it: every entry checks its clean bits against it.
    #[cfg(feature = "selftest")]
    vmcb_at_exit: PhysAddr,
    iopm_pa: PhysAddr,
    msrpm_pa: PhysAddr,
    gprs: SvmGprs,
    guest_fpu: FxImage,
    guest_apic_base: u64,
    asid: u32,
    asid_gen: u64,
    asid_core: u32,
    seen_npt_gen: u64,
    pending_irqs: IrqQueue,
    pending_completion: PendingCompletion,
}

impl SvmVcpu {
    pub fn new(_vcpu_id: u32) -> Result<Self, HalError> {
        let caps = probe().ok_or(HalError::Unsupported)?;
        let vmcb_pa = mm::alloc_zeroed_frame().ok_or(HalError::OutOfMemory)?;
        let Some(iopm_pa) = mm::alloc_zeroed_order(IOPM_ORDER) else {
            let _ = mm::free_order(vmcb_pa, 0);
            return Err(HalError::OutOfMemory);
        };
        let Some(msrpm_pa) = mm::alloc_zeroed_order(MSRPM_ORDER) else {
            let _ = mm::free_order(iopm_pa, IOPM_ORDER);
            let _ = mm::free_order(vmcb_pa, 0);
            return Err(HalError::OutOfMemory);
        };

        #[cfg(feature = "selftest")]
        let Some(vmcb_at_exit) = mm::alloc_zeroed_frame() else {
            let _ = mm::free_order(msrpm_pa, MSRPM_ORDER);
            let _ = mm::free_order(iopm_pa, IOPM_ORDER);
            let _ = mm::free_order(vmcb_pa, 0);
            return Err(HalError::OutOfMemory);
        };

        // Intercept all 65536 I/O ports (12 KiB of 0xFF).
        unsafe {
            core::ptr::write_bytes(phys_to_virt(iopm_pa.0), 0xFF, 12 * 1024);
        }
        // Intercept all MSRs by default, then pass through safe guest-owned MSRs.
        let msrpm = unsafe { &mut *(phys_to_virt(msrpm_pa.0) as *mut [u8; 8192]) };
        msrpm.fill(0xFF);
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
            msrpm_allow(msrpm, msr, true, true);
        }
        msrpm_allow(msrpm, MSR_TSC, true, false);

        let mut vcpu = Self {
            caps,
            vmcb_pa,
            vmcb_cache: VmcbCache::EMPTY,
            #[cfg(feature = "selftest")]
            vmcb_at_exit,
            iopm_pa,
            msrpm_pa,
            gprs: SvmGprs::default(),
            guest_fpu: FxImage::INIT,
            guest_apic_base: GUEST_DEFAULT_APIC_BASE,
            asid: 0,
            asid_gen: 0,
            asid_core: u32::MAX,
            seen_npt_gen: 0,
            pending_irqs: IrqQueue::new(),
            pending_completion: PendingCompletion::None,
        };
        vcpu.init_vmcb();
        Ok(vcpu)
    }

    fn vmcb(&self) -> &Vmcb {
        unsafe { &*(phys_to_virt(self.vmcb_pa.0) as *const Vmcb) }
    }

    /// The VMCB, to write fields of `groups` (`SVM_CLEAN_*`). A cached field written under another
    /// group's name keeps its old value in the guest.
    fn vmcb_mut(&mut self, groups: u32) -> &mut Vmcb {
        self.vmcb_cache.wrote(groups);
        unsafe { &mut *(phys_to_virt(self.vmcb_pa.0) as *mut Vmcb) }
    }

    fn init_vmcb(&mut self) {
        let iopm_pa = self.iopm_pa.0;
        let msrpm_pa = self.msrpm_pa.0;
        let vmcb = self.vmcb_mut(SVM_CLEAN_ALL);
        vmcb.ctrl.intercept_exceptions = events::EXCEPTION_INTERCEPTS;
        vmcb.ctrl.intercept_misc1 = SVM_INTERCEPT_INTR
            | SVM_INTERCEPT_NMI
            | SVM_INTERCEPT_INIT
            | SVM_INTERCEPT_CPUID
            | SVM_INTERCEPT_HLT
            | events::SVM_INTERCEPT_INVD
            | SVM_INTERCEPT_IOIO_PROT
            | SVM_INTERCEPT_MSR_PROT
            | SVM_INTERCEPT_SHUTDOWN;
        vmcb.ctrl.intercept_misc2 = SVM_INTERCEPT2_VMRUN
            | SVM_INTERCEPT2_VMMCALL
            | SVM_INTERCEPT2_VMLOAD
            | SVM_INTERCEPT2_VMSAVE
            | SVM_INTERCEPT2_STGI
            | SVM_INTERCEPT2_CLGI
            | SVM_INTERCEPT2_SKINIT
            | SVM_INTERCEPT2_XSETBV;
        vmcb.ctrl.iopm_base_pa = iopm_pa;
        vmcb.ctrl.msrpm_base_pa = msrpm_pa;
        vmcb.ctrl.guest_asid = 1;
        vmcb.ctrl.v_intr_ctrl = SVM_V_INTR_MASKING_BIT;
        vmcb.ctrl.np_enable = 1;

        vmcb.save.efer = EFER_SVME; // AMD SVM consistency check requires SVME=1 in VMCB
        vmcb.save.cr0 = 0x0000_0010; // ET=1
        vmcb.save.dr6 = 0xFFFF_0FF0;
        vmcb.save.dr7 = 0x0400;
        vmcb.save.rflags = 0x2;
        vmcb.save.g_pat = GUEST_DEFAULT_PAT;
    }

    fn assign_asid_pinned(&mut self) -> u8 {
        let cpu = cpu_local();
        let cur_core = cpu.id();
        let gen = cpu.hv_asid_gen.load(Ordering::Relaxed);
        if self.asid_core == cur_core && self.asid_gen == gen && self.asid >= 1 && self.asid < self.caps.nasid {
            return SVM_TLB_CTRL_NONE;
        }
        let next = cpu.hv_next_asid.fetch_add(1, Ordering::Relaxed);
        if next >= self.caps.nasid {
            cpu.hv_next_asid.store(2, Ordering::Relaxed);
            let new_gen = cpu.hv_asid_gen.fetch_add(1, Ordering::Relaxed) + 1;
            self.asid = 1;
            self.asid_gen = new_gen;
            self.asid_core = cur_core;
            SVM_TLB_CTRL_FLUSH_ALL
        } else {
            self.asid = next;
            self.asid_gen = gen;
            self.asid_core = cur_core;
            if self.caps.has_flush_by_asid {
                SVM_TLB_CTRL_FLUSH_ASID
            } else {
                SVM_TLB_CTRL_FLUSH_ALL
            }
        }
    }

    fn guest_is_64bit(&self) -> bool {
        let vmcb = self.vmcb();
        (vmcb.save.efer & EFER_LMA != 0) && (vmcb.save.cs.attrib & (1 << 9) != 0)
    }

    /// Writes the registers back and leaves `pending_completion` alone.
    fn store_regs(&mut self, regs: &VcpuRegs) {
        self.gprs = SvmGprs {
            rbx: regs.rbx,
            rcx: regs.rcx,
            rdx: regs.rdx,
            rsi: regs.rsi,
            rdi: regs.rdi,
            rbp: regs.rbp,
            r8: regs.r8,
            r9: regs.r9,
            r10: regs.r10,
            r11: regs.r11,
            r12: regs.r12,
            r13: regs.r13,
            r14: regs.r14,
            r15: regs.r15,
        };
        let vmcb = self.vmcb_mut(SVM_CLEAN_NOT_CACHED);
        vmcb.save.rax = regs.rax;
        vmcb.save.rsp = regs.rsp;
        vmcb.save.rip = regs.rip;
        vmcb.save.rflags = regs.rflags | 0x2;
    }

    /// Stores what an emulated instruction, or one iteration of it, did.
    fn finish_insn(&mut self, regs: &VcpuRegs, run: &mut VcpuRunState) {
        self.store_regs(regs);
        // Completing the intercepted instruction ends any preceding STI/MOV SS shadow.
        self.vmcb_mut(SVM_CLEAN_NOT_CACHED).ctrl.interrupt_shadow &= !1;
        run.ready_for_irq = u8::from(self.guest_ready_for_irq() && self.pending_irqs.is_empty());
    }

    /// One iteration of a string instruction. True when `run` holds an exit.
    fn run_string(&mut self, insn: StringInsn, npt: &NestedPageTable, run: &mut VcpuRunState, ctx: &VcpuRunContext<'_>) -> Result<bool, HalError> {
        let mut regs = self.get_regs();
        let sregs = self.get_sregs();
        let cpl = self.vmcb().save.cpl;
        let next = begin_string(insn, &mut self.pending_completion, &mut regs, &sregs, cpl, run, npt, ctx)?;
        // A read has done nothing yet: `run_once` finishes it with the value.
        if !matches!(next, StringNext::Read { .. }) {
            self.finish_insn(&regs, run);
        }
        Ok(next != StringNext::Resume)
    }

    fn guest_ready_for_irq(&self) -> bool {
        let vmcb = self.vmcb();
        (vmcb.save.rflags & RFLAGS_IF != 0) && (vmcb.ctrl.interrupt_shadow & 1 == 0)
    }

    /// Asks for an exit as soon as the guest can take an interrupt, or stops asking. Writes only
    /// what changes: both groups stay clean from one entry to the next.
    fn set_irq_window(&mut self, wanted: bool) {
        let ctrl = &self.vmcb().ctrl;
        let (mut intercepts, mut vintr) = (ctrl.intercept_misc1 & !SVM_INTERCEPT_VINTR, ctrl.v_intr_ctrl & SVM_V_TPR_MASK | SVM_V_INTR_MASKING_BIT);
        if wanted {
            intercepts |= SVM_INTERCEPT_VINTR;
            vintr |= SVM_V_IRQ_BIT | SVM_V_IGN_TPR_BIT;
        }
        let (new_intercepts, new_vintr) = (ctrl.intercept_misc1 != intercepts, ctrl.v_intr_ctrl != vintr);
        if new_intercepts {
            self.vmcb_mut(SVM_CLEAN_INTERCEPTS).ctrl.intercept_misc1 = intercepts;
        }
        if new_vintr {
            self.vmcb_mut(SVM_CLEAN_VINTR).ctrl.v_intr_ctrl = vintr;
        }
    }

    fn prepare_event_injection(&mut self, request_irq_window: bool) -> bool {
        let ready = self.guest_ready_for_irq();
        self.vmcb_mut(SVM_CLEAN_NOT_CACHED).ctrl.event_inj = 0;

        if let Some(irq) = self.pending_irqs.peek() {
            let can_inject = if irq.kind == IRQ_KIND_INTR { ready } else { true };
            if can_inject {
                let _ = self.pending_irqs.pop();
                let ev = (u64::from(irq.vector))
                    | ((u64::from(irq.kind) & 0x7) << 8)
                    | ((u64::from(irq.has_error_code) & 1) << 11)
                    | (1u64 << 31)
                    | (u64::from(irq.error_code) << 32);
                self.vmcb_mut(SVM_CLEAN_NOT_CACHED).ctrl.event_inj = ev;
            }
            // Otherwise wait for IF=1 && !interrupt_shadow via VINTR intercept.
            self.set_irq_window(!can_inject);
            return false;
        }

        self.set_irq_window(request_irq_window && !ready);
        request_irq_window && ready
    }

    fn requeue_undelivered_event(&mut self) {
        let info = self.vmcb().ctrl.exit_int_info;
        if info & (1u64 << 31) != 0 {
            let irq = IrqInject {
                vector: (info & 0xFF) as u8,
                kind: ((info >> 8) & 0x7) as u8,
                has_error_code: ((info >> 11) & 1) as u8,
                _pad: 0,
                error_code: (info >> 32) as u32,
            };
            self.pending_irqs.requeue(irq);
        }
    }
}

impl Drop for SvmVcpu {
    fn drop(&mut self) {
        let _ = mm::free_order(self.msrpm_pa, MSRPM_ORDER);
        let _ = mm::free_order(self.iopm_pa, IOPM_ORDER);
        let _ = mm::free_order(self.vmcb_pa, 0);
        #[cfg(feature = "selftest")]
        let _ = mm::free_order(self.vmcb_at_exit, 0);
    }
}

impl ArchVcpu for SvmVcpu {
    fn get_regs(&self) -> VcpuRegs {
        let vmcb = self.vmcb();
        VcpuRegs {
            rax: vmcb.save.rax,
            rbx: self.gprs.rbx,
            rcx: self.gprs.rcx,
            rdx: self.gprs.rdx,
            rsi: self.gprs.rsi,
            rdi: self.gprs.rdi,
            rsp: vmcb.save.rsp,
            rbp: self.gprs.rbp,
            r8: self.gprs.r8,
            r9: self.gprs.r9,
            r10: self.gprs.r10,
            r11: self.gprs.r11,
            r12: self.gprs.r12,
            r13: self.gprs.r13,
            r14: self.gprs.r14,
            r15: self.gprs.r15,
            rip: vmcb.save.rip,
            rflags: vmcb.save.rflags,
        }
    }

    fn set_regs(&mut self, regs: &VcpuRegs) -> Result<(), HalError> {
        self.pending_completion = PendingCompletion::None;
        self.store_regs(regs);
        Ok(())
    }

    fn get_sregs(&self) -> VcpuSregs {
        let vmcb = self.vmcb();
        VcpuSregs {
            cs: VcpuSegment::from(vmcb.save.cs),
            ds: VcpuSegment::from(vmcb.save.ds),
            es: VcpuSegment::from(vmcb.save.es),
            fs: VcpuSegment::from(vmcb.save.fs),
            gs: VcpuSegment::from(vmcb.save.gs),
            ss: VcpuSegment::from(vmcb.save.ss),
            tr: VcpuSegment::from(vmcb.save.tr),
            ldt: VcpuSegment::from(vmcb.save.ldtr),
            gdt: VcpuDtable { base: vmcb.save.gdtr.base, limit: vmcb.save.gdtr.limit as u16, _pad: [0; 3] },
            idt: VcpuDtable { base: vmcb.save.idtr.base, limit: vmcb.save.idtr.limit as u16, _pad: [0; 3] },
            cr0: vmcb.save.cr0,
            cr2: vmcb.save.cr2,
            cr3: vmcb.save.cr3,
            cr4: vmcb.save.cr4,
            cr8: vmcb.ctrl.v_intr_ctrl & SVM_V_TPR_MASK & 0xF,
            efer: vmcb.save.efer & !EFER_SVME,
            apic_base: self.guest_apic_base,
            pat: vmcb.save.g_pat,
            star: vmcb.save.star,
            lstar: vmcb.save.lstar,
            cstar: vmcb.save.cstar,
            sfmask: vmcb.save.sfmask,
            kernel_gs_base: vmcb.save.kernel_gs_base,
            sysenter_cs: vmcb.save.sysenter_cs,
            sysenter_esp: vmcb.save.sysenter_esp,
            sysenter_eip: vmcb.save.sysenter_eip,
        }
    }

    fn set_sregs(&mut self, sregs: &VcpuSregs) -> Result<(), HalError> {
        self.guest_apic_base = if sregs.apic_base == 0 { GUEST_DEFAULT_APIC_BASE } else { sregs.apic_base };
        let vmcb = self.vmcb_mut(
            SVM_CLEAN_SEGMENTS | SVM_CLEAN_TABLES | SVM_CLEAN_CONTROL_REGS | SVM_CLEAN_CR2 | SVM_CLEAN_NESTED_PAGING | SVM_CLEAN_VINTR,
        );
        // The guest's CR8 is V_TPR: it moves to and from it without an exit.
        vmcb.ctrl.v_intr_ctrl = vmcb.ctrl.v_intr_ctrl & !SVM_V_TPR_MASK | sregs.cr8 & 0xF;
        vmcb.save.cs = VmcbSeg::from(sregs.cs);
        vmcb.save.ds = VmcbSeg::from(sregs.ds);
        vmcb.save.es = VmcbSeg::from(sregs.es);
        vmcb.save.fs = VmcbSeg::from(sregs.fs);
        vmcb.save.gs = VmcbSeg::from(sregs.gs);
        vmcb.save.ss = VmcbSeg::from(sregs.ss);
        vmcb.save.tr = VmcbSeg::from(sregs.tr);
        vmcb.save.ldtr = VmcbSeg::from(sregs.ldt);
        vmcb.save.gdtr = VmcbSeg { selector: 0, attrib: 0, limit: u32::from(sregs.gdt.limit), base: sregs.gdt.base };
        vmcb.save.idtr = VmcbSeg { selector: 0, attrib: 0, limit: u32::from(sregs.idt.limit), base: sregs.idt.base };
        vmcb.save.cpl = ((sregs.cs.attrib >> 5) & 0x3) as u8;
        vmcb.save.cr0 = sregs.cr0;
        vmcb.save.cr2 = sregs.cr2;
        vmcb.save.cr3 = sregs.cr3;
        vmcb.save.cr4 = sregs.cr4;
        let mut efer = (sregs.efer & !EFER_SVME) | EFER_SVME;
        if (sregs.cr0 & CR0_PG != 0) && (sregs.cr4 & CR4_PAE != 0) && (efer & EFER_LME != 0) {
            efer |= EFER_LMA;
        }
        vmcb.save.efer = efer;
        vmcb.save.g_pat = if sregs.pat == 0 { GUEST_DEFAULT_PAT } else { sregs.pat };
        vmcb.save.star = sregs.star;
        vmcb.save.lstar = sregs.lstar;
        vmcb.save.cstar = sregs.cstar;
        vmcb.save.sfmask = sregs.sfmask;
        vmcb.save.kernel_gs_base = sregs.kernel_gs_base;
        vmcb.save.sysenter_cs = sregs.sysenter_cs;
        vmcb.save.sysenter_esp = sregs.sysenter_esp;
        vmcb.save.sysenter_eip = sregs.sysenter_eip;
        Ok(())
    }

    fn get_xstate(&self) -> VcpuXstate {
        let vmcb = self.vmcb();
        VcpuXstate {
            fxsave: self.guest_fpu.0,
            dr6: vmcb.save.dr6,
            dr7: vmcb.save.dr7,
            interrupt_shadow: (vmcb.ctrl.interrupt_shadow & 1) as u8,
            ..VcpuXstate::default()
        }
    }

    fn set_xstate(&mut self, state: &VcpuXstate) -> Result<(), HalError> {
        if state.interrupt_shadow > 1 {
            return Err(HalError::InvalidArg);
        }
        self.guest_fpu.0 = state.fxsave;
        let vmcb = self.vmcb_mut(SVM_CLEAN_DEBUG_REGS);
        vmcb.save.dr6 = state.dr6;
        vmcb.save.dr7 = state.dr7;
        vmcb.ctrl.interrupt_shadow = u64::from(state.interrupt_shadow);
        Ok(())
    }

    fn pending_irqs(&mut self) -> &mut IrqQueue {
        &mut self.pending_irqs
    }

    fn run_once(&mut self, npt: NestedPageTable, run: &mut VcpuRunState, ctx: &VcpuRunContext<'_>) -> Result<(), HalError> {
        // Apply pending userspace read/CPUID/RDMSR completion before re-entering guest.
        if run.complete_pending != 0 {
            let mut regs = self.get_regs();
            let mut pending = self.pending_completion;
            let exits = apply_pending_completion(&mut pending, &mut regs, run, &npt, ctx);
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
            if let Err(e) = init_current_cpu_pinned() {
                sched::preempt_enable();
                return Err(e);
            }

            // A kick after publication must stay pending through CLGI until VMRUN.
            let flags = X64::disable_irqs();
            let (kicked, generation) = ctx.enter_guest();
            if kicked || self.prepare_event_injection(run.request_irq_window != 0) {
                ctx.leave_guest();
                X64::restore_irqs(flags);
                sched::preempt_enable();
                run.exit_reason = if kicked { VcpuExitReason::Interrupted } else { VcpuExitReason::IrqWindowOpen } as u32;
                run.ready_for_irq = u8::from(self.guest_ready_for_irq() && self.pending_irqs.is_empty());
                run.guest_rip = self.vmcb().save.rip;
                return Ok(());
            }

            let mut tlb_ctrl = self.assign_asid_pinned();
            if self.seen_npt_gen != generation {
                // Preserve a stronger flush on ASID rollover or migration.
                if tlb_ctrl == SVM_TLB_CTRL_NONE {
                    tlb_ctrl = if self.caps.has_flush_by_asid { SVM_TLB_CTRL_FLUSH_ASID } else { SVM_TLB_CTRL_FLUSH_ALL };
                }
                self.seen_npt_gen = generation;
            }
            let host_vmcb_pa = cpu_local().hv_host_vmcb_pa.load(Ordering::Acquire);
            let guest_vmcb_pa = self.vmcb_pa.0;
            {
                let (asid, n_cr3) = (self.asid, npt.ncr3());
                if self.vmcb().ctrl.n_cr3 != n_cr3 {
                    self.vmcb_mut(SVM_CLEAN_NESTED_PAGING).ctrl.n_cr3 = n_cr3;
                }
                if self.vmcb().ctrl.guest_asid != asid {
                    self.vmcb_mut(SVM_CLEAN_ASID).ctrl.guest_asid = asid;
                }
                let clean = self.vmcb_cache.enter(cpu_local().id());
                #[cfg(feature = "selftest")]
                {
                    // SAFETY: this vCPU's own frame, written as a VMCB after every exit.
                    let old = unsafe { &*(phys_to_virt(self.vmcb_at_exit.0) as *const Vmcb) };
                    let stale = clean & self.vmcb().changed_groups(old);
                    assert!(stale == 0, "VMCB groups {stale:#x} changed but are marked clean ({clean:#x})");
                }
                let clean = if self.caps.has_vmcb_clean { clean } else { 0 };
                let vmcb = self.vmcb_mut(SVM_CLEAN_NOT_CACHED);
                vmcb.ctrl.tlb_control = tlb_ctrl;
                vmcb.ctrl.vmcb_clean = clean;
            }

            let mut host_fpu = MaybeUninit::<FpuState>::uninit();
            unsafe {
                guest_fpu_enter(host_fpu.as_mut_ptr(), &self.guest_fpu);
                svm_vmenter(guest_vmcb_pa, host_vmcb_pa, &mut self.gprs);
                guest_fpu_leave(&mut self.guest_fpu, host_fpu.as_ptr());
            }
            self.vmcb_cache.exited(self.vmcb().ctrl.exit_code != SVM_EXIT_INVALID);
            #[cfg(feature = "selftest")]
            // SAFETY: two distinct frames of this vCPU, one VMCB each.
            unsafe {
                core::ptr::copy_nonoverlapping(phys_to_virt(guest_vmcb_pa), phys_to_virt(self.vmcb_at_exit.0), mm::PAGE_SIZE as usize);
            }
            ctx.leave_guest();
            X64::restore_irqs(flags);
            sched::preempt_enable();

            self.requeue_undelivered_event();

            let (exit_code, info1, info2, nrip, rip) = {
                let vmcb = self.vmcb();
                (vmcb.ctrl.exit_code, vmcb.ctrl.exit_info1, vmcb.ctrl.exit_info2, vmcb.ctrl.nrip, vmcb.save.rip)
            };
            run.raw_exit_code = exit_code;
            run.raw_exit_info1 = info1;
            run.raw_exit_info2 = info2;
            run.guest_rip = rip;
            run.ready_for_irq = u8::from(self.guest_ready_for_irq() && self.pending_irqs.is_empty());

            match exit_code {
                SVM_EXIT_INTR | SVM_EXIT_NMI => {
                    // Pending host IRQs ran on restoring IF.
                    sched::yield_now();
                    if ctx.kicked() {
                        run.exit_reason = VcpuExitReason::Interrupted as u32;
                        return Ok(());
                    }
                    continue;
                }
                SVM_EXIT_VINTR => {
                    self.set_irq_window(false);
                    if !self.pending_irqs.is_empty() {
                        // Loop immediately so prepare_event_injection delivers our queued IRQ!
                        continue;
                    }
                    run.exit_reason = VcpuExitReason::IrqWindowOpen as u32;
                    run.ready_for_irq = 1;
                    return Ok(());
                }
                SVM_EXIT_CPUID => {
                    let leaf = self.vmcb().save.rax as u32;
                    let subleaf = self.gprs.rcx as u32;
                    let (a, b, c, d) = query_sanitized_cpuid(leaf, subleaf);
                    let next_rip = if self.caps.has_nrips && nrip != 0 { nrip } else { rip.wrapping_add(2) };
                    run.exit_reason = VcpuExitReason::Cpuid as u32;
                    run.gpa_or_port = u64::from(leaf);
                    run.data = u64::from(a) | (u64::from(b) << 32);
                    run.data_hi = u64::from(c) | (u64::from(d) << 32);
                    self.pending_completion = PendingCompletion::Cpuid { leaf, subleaf, next_rip };
                    return Ok(());
                }
                events::SVM_EXIT_DB => {
                    // The exit left the cause in the guest's DR6.
                    let dr7 = events::dr7_on_debug(self.vmcb().save.dr7);
                    self.vmcb_mut(SVM_CLEAN_DEBUG_REGS).save.dr7 = dr7;
                    self.pending_irqs.raise(events::exception(events::VEC_DB, None));
                    continue;
                }
                events::SVM_EXIT_AC => {
                    self.pending_irqs.raise(events::exception(events::VEC_AC, Some(info1 as u32)));
                    continue;
                }
                events::SVM_EXIT_INVD => {
                    // Skipped: it would throw away modified lines of the host as well, and a
                    // guest may not count on any line being lost.
                    let next_rip = if self.caps.has_nrips && nrip != 0 { nrip } else { rip.wrapping_add(2) };
                    let vmcb = self.vmcb_mut(SVM_CLEAN_NOT_CACHED);
                    vmcb.save.rip = next_rip;
                    vmcb.ctrl.interrupt_shadow &= !1;
                    continue;
                }
                SVM_EXIT_HLT => {
                    let next_rip = if self.caps.has_nrips && nrip != 0 { nrip } else { rip.wrapping_add(1) };
                    let vmcb = self.vmcb_mut(SVM_CLEAN_NOT_CACHED);
                    vmcb.save.rip = next_rip;
                    // Completing HLT ends any preceding STI/MOV SS shadow (e.g. `sti; hlt`).
                    vmcb.ctrl.interrupt_shadow &= !1;
                    run.ready_for_irq = u8::from(self.guest_ready_for_irq() && self.pending_irqs.is_empty());
                    run.exit_reason = VcpuExitReason::Hlt as u32;
                    return Ok(());
                }
                SVM_EXIT_IOIO => {
                    let is_in = info1 & 1 != 0;
                    let is_str = info1 & (1 << 2) != 0;
                    let size: u8 = if info1 & (1 << 4) != 0 {
                        1
                    } else if info1 & (1 << 5) != 0 {
                        2
                    } else {
                        4
                    };
                    let port = ((info1 >> 16) & 0xFFFF) as u64;
                    let next_rip = info2;
                    run.access_size = size;
                    run.gpa_or_port = port;

                    if is_str {
                        let done = fetch_string(&npt, &self.get_sregs(), rip).and_then(|insn| self.run_string(insn, &npt, run, ctx));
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
                        run.data = self.vmcb().save.rax & mask;
                        run.exit_reason = VcpuExitReason::IoOut as u32;
                        self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rip = next_rip;
                    }
                    return Ok(());
                }
                SVM_EXIT_MSR => {
                    let is_write = info1 & 1 != 0;
                    let msr = self.gprs.rcx as u32;
                    let next_rip = if self.caps.has_nrips && nrip != 0 { nrip } else { rip.wrapping_add(2) };
                    match msr {
                        MSR_EFER => {
                            if is_write {
                                let val = (self.vmcb().save.rax & 0xFFFF_FFFF) | ((self.gprs.rdx & 0xFFFF_FFFF) << 32);
                                // Hide SVME from guest while preserving it in VMCB for AMD hardware.
                                self.vmcb_mut(SVM_CLEAN_CONTROL_REGS).save.efer = (val & !EFER_SVME) | EFER_SVME;
                            } else {
                                let val = self.vmcb().save.efer & !EFER_SVME;
                                self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rax = val & 0xFFFF_FFFF;
                                self.gprs.rdx = val >> 32;
                            }
                            self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rip = next_rip;
                            continue;
                        }
                        MSR_PAT => {
                            if is_write {
                                let val = (self.vmcb().save.rax & 0xFFFF_FFFF) | ((self.gprs.rdx & 0xFFFF_FFFF) << 32);
                                self.vmcb_mut(SVM_CLEAN_NESTED_PAGING).save.g_pat = val;
                            } else {
                                let val = self.vmcb().save.g_pat;
                                self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rax = val & 0xFFFF_FFFF;
                                self.gprs.rdx = val >> 32;
                            }
                            self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rip = next_rip;
                            continue;
                        }
                        MSR_IA32_MISC_ENABLE => {
                            if !is_write {
                                self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rax = 1; // fast-strings enable
                                self.gprs.rdx = 0;
                            }
                            self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rip = next_rip;
                            continue;
                        }
                        _ => {
                            run.gpa_or_port = u64::from(msr);
                            if is_write {
                                run.data = (self.vmcb().save.rax & 0xFFFF_FFFF) | ((self.gprs.rdx & 0xFFFF_FFFF) << 32);
                                run.exit_reason = VcpuExitReason::Wrmsr as u32;
                                self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rip = next_rip;
                            } else {
                                run.exit_reason = VcpuExitReason::Rdmsr as u32;
                                self.pending_completion = PendingCompletion::Rdmsr { next_rip };
                            }
                            return Ok(());
                        }
                    }
                }
                SVM_EXIT_NPF => {
                    let gpa = info2;
                    let present = info1 & 1 != 0;
                    let is_write = info1 & 2 != 0;
                    if present && is_write && ctx.handle_write_fault(&npt, gpa)? {
                        // Retry the same instruction, including guest page-walk A/D updates.
                        continue;
                    }
                    // EXITINFO1 has a page fault's error code: bit 4 is an instruction fetch.
                    if present && info1 & 1 << 4 != 0 && ctx.handle_fetch_fault(&npt, gpa)? {
                        continue;
                    }

                    // Fetch guest instruction bytes (DecodeAssists first, else page-walk fallback).
                    let mut insn = [0u8; 15];
                    let insn_avail = {
                        let ctrl = &self.vmcb().ctrl;
                        if self.caps.has_decode_assists && ctrl.guest_ins_len > 0 && ctrl.guest_ins_len <= 15 {
                            let n = ctrl.guest_ins_len as usize;
                            insn[..n].copy_from_slice(&ctrl.guest_ins_bytes[..n]);
                            Ok(n)
                        } else {
                            fetch_guest_insn_bytes(&npt, &self.get_sregs(), rip, &mut insn)
                        }
                    };
                    let Ok(avail) = insn_avail else {
                        run.exit_reason = VcpuExitReason::InternalError as u32;
                        return Ok(());
                    };
                    // The element's own addresses decide between RAM, ROM and MMIO: only one of
                    // the two sides faulted. A mapped page faults here only for a ROM write.
                    if let Ok(string) = hv_decode::decode_string(&insn[..avail], CodeSize::of(&self.get_sregs())) {
                        let (cpl, rflags) = (self.vmcb().save.cpl, self.vmcb().save.rflags);
                        if (!present || is_write) && string_after_memory_exit(&string, cpl, rflags) {
                            match self.run_string(string, &npt, run, ctx) {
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

                    // Write to present read-only ROM slot: ignore cleanly and advance RIP.
                    if present && is_write {
                        self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rip = next_rip;
                        continue;
                    }
                    if present {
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
                            let regs = self.get_regs();
                            run.exit_reason = VcpuExitReason::MmioWrite as u32;
                            run.access_size = size;
                            run.data = hv_decode::eval_mmio_write(&regs, decoded.op);
                            self.vmcb_mut(SVM_CLEAN_NOT_CACHED).save.rip = next_rip;
                        }
                    }
                    return Ok(());
                }
                SVM_EXIT_SHUTDOWN | SVM_EXIT_INVALID => {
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
        run.guest_rip = self.vmcb().save.rip;
        Ok(())
    }

    fn release_from_core(&mut self) -> Result<(), HalError> {
        self.asid_core = u32::MAX;
        self.asid_gen = 0;
        self.asid = 0;
        self.vmcb_cache = VmcbCache::EMPTY;
        Ok(())
    }
}
