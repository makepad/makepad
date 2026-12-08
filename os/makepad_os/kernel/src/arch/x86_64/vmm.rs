//! Hardware hypervisor manager (`VmTable`, `ArchVcpu`, guest page-walk & CPUID policy,
//! `GuestRam` VMA lifecycle, and PAL v6 dispatch).
//!
//! Hard invariants:
//! - Hard-RT cores (`CoreRole::HardRt`) are never interrupted (`VEC_HV_SYNC` strictly targets
//!   online `OsJit` cores) and Hard-RT threads are refused from every `vm_*` operation.
//! - Guest physical memory is exclusively kernel-allocated zeroed RAM mapped in 4-level NPT/EPT
//!   and exposed to userspace solely via a non-unmappable `VmaKind::GuestRam` host view.
//! - `vm_destroy` stops all vCPUs, tears down all host `GuestRam` VMAs + page tables, and frees
//!   100% of NPT/EPT and backing RAM frames (0 leaked frames).

use super::percpu::{self, cpu};
use super::{apic, cpuid, idt, phys_addr_bits, svm, vmx, CR0_PG, CR4_PAE, EFER_LMA, KLock};
use crate::mm::vmm::{self as host_vmm, KernelPtMem, HUGE_ORDER, HUGE_SIZE};
use crate::mm::{self, phys_to_virt, PAGE_SIZE};
use crate::sched;
use crate::sched::mutex::KMutex;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::hal::{CoreRole, HalError, PhysAddr};
use makepad_os_core::hv::{
    HvBackendKind, HvCaps, IrqInject, NestedPageTable, NestedPerms, NestedPtFormat, VcpuExitReason, VcpuRegs, VcpuRunState, VcpuSregs, HV_ABI_VERSION, HV_FEAT_HUGE_2M,
    HV_FEAT_NESTED_PAGING, HV_FEAT_NRIPS_OR_DECODE, HV_FEAT_UNRESTRICTED_GUEST, HV_FEAT_VPID_OR_ASID_FLUSH, HV_MAX_MEM_SLOTS, HV_MAX_VCPUS_PER_VM, HV_MAX_VMS,
    VCPU_CTL_CREATE, VCPU_CTL_GET_REGS, VCPU_CTL_GET_SREGS, VCPU_CTL_KICK, VCPU_CTL_QUERY_CAPS, VCPU_CTL_SET_REGS, VCPU_CTL_SET_SREGS,
};
use makepad_os_core::hv_decode::{self, MmioOp};
use makepad_os_core::paging::PTE_ADDR_MASK;
use makepad_os_core::rt::CpuRuntimeState;

/// Maximum bytes allowed in a single `vm_map_mem` slot (4 GiB).
const MAX_MEM_SLOT_BYTES: u64 = 4 << 30;
/// Maximum internal kernel-handled VMEXITs per `run_once` call before returning `Interrupted`.
pub(crate) const MAX_INNER_EXITS: u32 = 256;

/// Backend-agnostic virtual CPU interface implemented by AMD SVM (`svm.rs`) and Intel VMX (`vmx.rs`).
pub trait ArchVcpu: Send {
    fn get_regs(&self) -> VcpuRegs;
    fn set_regs(&mut self, regs: &VcpuRegs) -> Result<(), HalError>;
    fn get_sregs(&self) -> VcpuSregs;
    fn set_sregs(&mut self, sregs: &VcpuSregs) -> Result<(), HalError>;
    fn queue_irq(&mut self, irq: IrqInject) -> Result<(), HalError>;
    fn run_once(&mut self, npt_or_ept_root: PhysAddr, run: &mut VcpuRunState, kick_flag: &AtomicBool) -> Result<(), HalError>;
    /// Called before dropping or when migrating a vCPU off a core.
    fn release_from_core(&mut self);
}

/// Pending userspace completion state shared by SVM and VMX vCPUs.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PendingCompletion {
    None,
    IoIn { size: u8, next_rip: u64 },
    StringIoIn { size: u8, dst_gva: u64, rep: bool, next_rip: u64 },
    MmioRead { op: MmioOp, dst_width: u8, next_rip: u64 },
    Cpuid { leaf: u32, subleaf: u32, next_rip: u64 },
    Rdmsr { next_rip: u64 },
}

/// Small lock-free-friendly IRQ FIFO (4 entries) used both for cross-thread `vm_inject_irq`
/// and per-vCPU queued interrupts.
#[derive(Clone, Copy)]
pub(crate) struct IrqQueue {
    buf: [IrqInject; 4],
    head: u8,
    len: u8,
}

impl IrqQueue {
    pub(crate) const fn new() -> Self {
        Self { buf: [IrqInject { vector: 0, kind: 0, has_error_code: 0, _pad: 0, error_code: 0 }; 4], head: 0, len: 0 }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn push(&mut self, irq: IrqInject) -> Result<(), HalError> {
        if self.len as usize >= self.buf.len() {
            return Err(HalError::NoSpace);
        }
        let idx = (self.head as usize + self.len as usize) % self.buf.len();
        self.buf[idx] = irq;
        self.len += 1;
        Ok(())
    }

    pub(crate) fn peek(&self) -> Option<IrqInject> {
        if self.len == 0 {
            None
        } else {
            Some(self.buf[self.head as usize])
        }
    }

    pub(crate) fn pop(&mut self) -> Option<IrqInject> {
        if self.len == 0 {
            return None;
        }
        let irq = self.buf[self.head as usize];
        self.head = ((self.head as usize + 1) % self.buf.len()) as u8;
        self.len -= 1;
        Some(irq)
    }

    /// Re-inserts an undelivered event (from `exit_int_info` / `IDT_VECTORING_INFO`) at the front.
    pub(crate) fn push_front(&mut self, irq: IrqInject) {
        if self.len as usize >= self.buf.len() {
            return;
        }
        self.head = ((self.head as usize + self.buf.len() - 1) % self.buf.len()) as u8;
        self.buf[self.head as usize] = irq;
        self.len += 1;
    }
}

// ---------------------------------------------------------------------------------------------
// Capability Detection & Per-CPU Bring-Up
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum DetectedBackend {
    None,
    Svm(svm::SvmCaps),
    Vmx(vmx::VmxCaps),
}

fn detect_backend() -> DetectedBackend {
    if let Some(caps) = svm::probe() {
        return DetectedBackend::Svm(caps);
    }
    if let Some(caps) = vmx::probe() {
        return DetectedBackend::Vmx(caps);
    }
    DetectedBackend::None
}

/// Queries hardware virtualization capabilities for `VCPU_CTL_QUERY_CAPS`.
pub fn query_caps() -> HvCaps {
    let pabits = phys_addr_bits();
    match detect_backend() {
        DetectedBackend::Svm(s) => {
            let mut features = HV_FEAT_HUGE_2M;
            if s.has_npt {
                features |= HV_FEAT_NESTED_PAGING;
            }
            if s.has_nrips || s.has_decode_assists {
                features |= HV_FEAT_NRIPS_OR_DECODE;
            }
            if s.has_flush_by_asid {
                features |= HV_FEAT_VPID_OR_ASID_FLUSH;
            }
            HvCaps {
                abi_version: HV_ABI_VERSION,
                backend: HvBackendKind::AmdSvm as u32,
                max_vcpus: HV_MAX_VCPUS_PER_VM as u32,
                max_asid_or_vpid: s.nasid,
                features,
                phys_addr_bits: pabits,
                _pad: 0,
            }
        }
        DetectedBackend::Vmx(v) => {
            let mut features = HV_FEAT_NESTED_PAGING;
            if v.has_ept_2m {
                features |= HV_FEAT_HUGE_2M;
            }
            if v.has_vpid {
                features |= HV_FEAT_VPID_OR_ASID_FLUSH;
            }
            if v.has_unrestricted_guest {
                features |= HV_FEAT_UNRESTRICTED_GUEST;
            }
            HvCaps {
                abi_version: HV_ABI_VERSION,
                backend: HvBackendKind::IntelVmx as u32,
                max_vcpus: HV_MAX_VCPUS_PER_VM as u32,
                max_asid_or_vpid: if v.has_vpid { 0xFFFF } else { 0 },
                features,
                phys_addr_bits: pabits,
                _pad: 0,
            }
        }
        DetectedBackend::None => HvCaps {
            abi_version: HV_ABI_VERSION,
            backend: HvBackendKind::None as u32,
            max_vcpus: 0,
            max_asid_or_vpid: 0,
            features: 0,
            phys_addr_bits: pabits,
            _pad: 0,
        },
    }
}

/// Ensures the calling OsJit core has initialized its permanent SVM HSAVE / Intel VMXON area.
/// Idempotent and safe to call before snapshotting `mm::free_frames()`.
#[cfg(feature = "selftest")]
pub fn ensure_current_cpu_ready() -> Result<(), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    match detect_backend() {
        DetectedBackend::Svm(_) => svm::ensure_cpu_init(),
        DetectedBackend::Vmx(_) => vmx::ensure_cpu_init(),
        DetectedBackend::None => Err(HalError::Unsupported),
    }
}

/// Handles `idt::VEC_HV_SYNC` cross-core hypervisor synchronization IPIs (VMX `VMCLEAR` on
/// migration/teardown, and vCPU wakeup kicks). Runs with interrupts off before EOI.
pub fn service_hv_sync_ipi() {
    vmx::service_hv_sync_ipi();
}

/// Sends `VEC_HV_SYNC` to `target_core` ONLY when it is an online `OsJit` core.
/// Hard-RT cores (`CoreRole::HardRt`) and parked siblings never receive hypervisor IPIs.
pub(crate) fn send_hv_sync_ipi_osjit(target_core: u32) -> bool {
    if target_core >= percpu::cpu_count() {
        return false;
    }
    let c = cpu(target_core);
    if !c.online.load(Ordering::Acquire) || c.role() != CoreRole::OsJit || c.runtime_state() != CpuRuntimeState::OsJit {
        return false;
    }
    apic::send_ipi(target_core, idt::VEC_HV_SYNC);
    true
}

/// True if the calling core is running in Hard-RT role.
pub fn is_rt_thread() -> bool {
    cpu(sched::current_core()).role() == CoreRole::HardRt
}

// ---------------------------------------------------------------------------------------------
// Shared Guest CPUID Policy & Guest Memory / Page-Table Walkers
// ---------------------------------------------------------------------------------------------

/// Enforces MakepadOS hypervisor CPUID safety invariants:
/// - Masks off `XSAVE`, `OSXSAVE`, `AVX`, `FMA`, `F16C`, `AVX2`, `AVX512*`, `AMX*` so guest
///   code stays strictly within x87/SSE2 state saved/restored via `FXSAVE64`/`FXRSTOR64`.
/// - Masks off `SVM`, `VMX`, `MPX`, `PKU`, `OSPKE`, `LA57`, `MTRR` to keep guest flat and safe.
/// - Exposes `HYPERVISOR` bit 31 in leaf `0x1` ECX.
pub(crate) fn sanitize_guest_cpuid(leaf: u32, subleaf: u32, mut eax: u32, mut ebx: u32, mut ecx: u32, mut edx: u32) -> (u32, u32, u32, u32) {
    match leaf {
        0x0000_0001 => {
            // Clear VMX(5), FMA(12), PCID(17), DCA(18), XSAVE(26), OSXSAVE(27), AVX(28), F16C(29).
            const ECX_MASK_OUT: u32 = (1 << 5) | (1 << 12) | (1 << 17) | (1 << 18) | (1 << 26) | (1 << 27) | (1 << 28) | (1 << 29);
            ecx &= !ECX_MASK_OUT;
            ecx |= 1 << 31; // HYPERVISOR present
            // Clear MTRR(12) so guest does not depend on emulated MTRR MSRs.
            edx &= !(1 << 12);
        }
        0x0000_0007 if subleaf == 0 => {
            // Clear AVX2(5), MPX(14), AVX512F(16), DQ(17), IFMA(21), PF(26), ER(27), CD(28), BW(30), VL(31).
            const EBX_MASK_OUT: u32 =
                (1 << 5) | (1 << 14) | (1 << 16) | (1 << 17) | (1 << 21) | (1 << 26) | (1 << 27) | (1 << 28) | (1 << 30) | (1 << 31);
            // Clear AVX512_VBMI(1), PKU(3), OSPKE(4), VBMI2(6), VNNI(11), BITALG(12), VPOPCNTDQ(14), LA57(16).
            const ECX_MASK_OUT: u32 = (1 << 1) | (1 << 3) | (1 << 4) | (1 << 6) | (1 << 11) | (1 << 12) | (1 << 14) | (1 << 16);
            // Clear AVX512_4VNNIW(2), 4FMAPS(3), VP2INTERSECT(8), AMX_BF16(22), AVX512_FP16(23), AMX_TILE(24), AMX_INT8(25).
            const EDX_MASK_OUT: u32 = (1 << 2) | (1 << 3) | (1 << 8) | (1 << 22) | (1 << 23) | (1 << 24) | (1 << 25);
            ebx &= !EBX_MASK_OUT;
            ecx &= !ECX_MASK_OUT;
            edx &= !EDX_MASK_OUT;
        }
        0x0000_0007 if subleaf == 1 => {
            // Clear AVX_VNNI, AVX512_BF16, AVX_IFMA, AVX_NE_CONVERT, AVX10, etc.
            eax = 0;
            ebx = 0;
            ecx = 0;
            edx = 0;
        }
        0x0000_000D => {
            // XSAVE state enumeration: hidden.
            return (0, 0, 0, 0);
        }
        0x8000_0001 => {
            // Clear SVM(2), XOP(11), FMA4(16), TBM(21).
            ecx &= !((1 << 2) | (1 << 11) | (1 << 16) | (1 << 21));
        }
        0x8000_000A => {
            // Hide nested SVM leaf.
            return (0, 0, 0, 0);
        }
        _ => {}
    }
    (eax, ebx, ecx, edx)
}

/// Computes host-safe default CPUID response for `(leaf, subleaf)`.
pub(crate) fn query_sanitized_cpuid(leaf: u32, subleaf: u32) -> (u32, u32, u32, u32) {
    match leaf {
        0x0000_000D | 0x8000_000A => (0, 0, 0, 0),
        0x4000_0000 => {
            // Hypervisor vendor leaf: "MakepadOSHV\0"
            (0x4000_0000, u32::from_le_bytes(*b"Make"), u32::from_le_bytes(*b"padO"), u32::from_le_bytes(*b"SHV\0"))
        }
        _ => {
            let (a, b, c, d) = cpuid(leaf, subleaf);
            sanitize_guest_cpuid(leaf, subleaf, a, b, c, d)
        }
    }
}

/// Reads `dst.len()` bytes from guest physical memory `[gpa, gpa + dst.len())` via NPT/EPT + HHDM.
pub(crate) fn guest_read_phys(npt: &NestedPageTable, mut gpa: u64, dst: &mut [u8]) -> Result<(), HalError> {
    let limit = mm::hhdm_limit();
    let mut off = 0usize;
    while off < dst.len() {
        let page_off = (gpa & (PAGE_SIZE - 1)) as usize;
        let chunk = (dst.len() - off).min(PAGE_SIZE as usize - page_off);
        let (hpa, _, _) = unsafe { npt.translate(&KernelPtMem, gpa) }.ok_or(HalError::NotMapped)?;
        let end_hpa = hpa.0.checked_add(chunk as u64).ok_or(HalError::InvalidArg)?;
        if end_hpa > limit {
            return Err(HalError::InvalidArg);
        }
        unsafe {
            core::ptr::copy_nonoverlapping(phys_to_virt(hpa.0) as *const u8, dst.as_mut_ptr().add(off), chunk);
        }
        gpa = gpa.checked_add(chunk as u64).ok_or(HalError::InvalidArg)?;
        off += chunk;
    }
    Ok(())
}

/// Writes `src` into guest physical memory `[gpa, gpa + src.len())` via NPT/EPT + HHDM,
/// verifying guest write permission on every page.
pub(crate) fn guest_write_phys(npt: &NestedPageTable, mut gpa: u64, src: &[u8]) -> Result<(), HalError> {
    let limit = mm::hhdm_limit();
    let write_bit = match npt.format() {
        NestedPtFormat::AmdNpt => makepad_os_core::paging::PTE_WRITABLE,
        NestedPtFormat::IntelEpt => makepad_os_core::hv::EPT_WRITE,
    };
    let mut off = 0usize;
    while off < src.len() {
        let page_off = (gpa & (PAGE_SIZE - 1)) as usize;
        let chunk = (src.len() - off).min(PAGE_SIZE as usize - page_off);
        let (hpa, flags, _) = unsafe { npt.translate(&KernelPtMem, gpa) }.ok_or(HalError::NotMapped)?;
        if flags & write_bit == 0 {
            return Err(HalError::InvalidArg);
        }
        let end_hpa = hpa.0.checked_add(chunk as u64).ok_or(HalError::InvalidArg)?;
        if end_hpa > limit {
            return Err(HalError::InvalidArg);
        }
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr().add(off), phys_to_virt(hpa.0), chunk);
        }
        gpa = gpa.checked_add(chunk as u64).ok_or(HalError::InvalidArg)?;
        off += chunk;
    }
    Ok(())
}

fn read_guest_u64(npt: &NestedPageTable, gpa: u64) -> Result<u64, HalError> {
    let mut buf = [0u8; 8];
    guest_read_phys(npt, gpa, &mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

fn read_guest_u32(npt: &NestedPageTable, gpa: u64) -> Result<u32, HalError> {
    let mut buf = [0u8; 4];
    guest_read_phys(npt, gpa, &mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

/// Translates a guest virtual address `gva` to a guest physical address using guest `CR0/CR3/CR4/EFER`.
pub(crate) fn translate_guest_va_to_gpa(npt: &NestedPageTable, cr0: u64, cr3: u64, cr4: u64, efer: u64, gva: u64) -> Result<u64, HalError> {
    if cr0 & CR0_PG == 0 {
        return Ok(gva);
    }
    if efer & EFER_LMA != 0 && cr4 & CR4_PAE != 0 {
        // 4-level 64-bit paging
        let top = gva >> 47;
        if top != 0 && top != 0x1_FFFF {
            return Err(HalError::InvalidArg);
        }
        let mut table_gpa = cr3 & PTE_ADDR_MASK;
        for level in (0..4usize).rev() {
            let slot = (gva >> (12 + 9 * level)) & 0x1FF;
            let entry = read_guest_u64(npt, table_gpa + slot * 8)?;
            if entry & 1 == 0 {
                return Err(HalError::NotMapped);
            }
            if level == 0 || (level <= 2 && entry & (1 << 7) != 0) {
                let size = 1u64 << (12 + 9 * level);
                let base = entry & PTE_ADDR_MASK & !(size - 1);
                return Ok(base + (gva & (size - 1)));
            }
            table_gpa = entry & PTE_ADDR_MASK;
        }
        return Err(HalError::NotMapped);
    }
    let gva32 = gva & 0xFFFF_FFFF;
    if cr4 & CR4_PAE != 0 {
        // 32-bit PAE paging (4 PDPTEs -> PD -> PT)
        let pdpt_base = cr3 & 0xFFFF_FFE0;
        let pdpte = read_guest_u64(npt, pdpt_base + ((gva32 >> 30) & 3) * 8)?;
        if pdpte & 1 == 0 {
            return Err(HalError::NotMapped);
        }
        let pd_base = pdpte & PTE_ADDR_MASK;
        let pde = read_guest_u64(npt, pd_base + ((gva32 >> 21) & 0x1FF) * 8)?;
        if pde & 1 == 0 {
            return Err(HalError::NotMapped);
        }
        if pde & (1 << 7) != 0 {
            return Ok((pde & PTE_ADDR_MASK & !(HUGE_SIZE - 1)) + (gva32 & (HUGE_SIZE - 1)));
        }
        let pt_base = pde & PTE_ADDR_MASK;
        let pte = read_guest_u64(npt, pt_base + ((gva32 >> 12) & 0x1FF) * 8)?;
        if pte & 1 == 0 {
            return Err(HalError::NotMapped);
        }
        return Ok((pte & PTE_ADDR_MASK) + (gva32 & 0xFFF));
    }
    // 32-bit legacy 2-level paging (PD -> PT, optional 4 MiB PSE pages)
    let pd_base = cr3 & 0xFFFF_F000;
    let pde = read_guest_u32(npt, pd_base + ((gva32 >> 22) & 0x3FF) * 4)?;
    if pde & 1 == 0 {
        return Err(HalError::NotMapped);
    }
    if cr4 & (1 << 4) != 0 && pde & (1 << 7) != 0 {
        let base = u64::from(pde & 0xFFC0_0000);
        return Ok(base + (gva32 & 0x3F_FFFF));
    }
    let pt_base = u64::from(pde & 0xFFFF_F000);
    let pte = read_guest_u32(npt, pt_base + ((gva32 >> 12) & 0x3FF) * 4)?;
    if pte & 1 == 0 {
        return Err(HalError::NotMapped);
    }
    Ok(u64::from(pte & 0xFFFF_F000) + (gva32 & 0xFFF))
}

/// Fetches up to 15 guest instruction bytes starting at `rip` (handling page boundary crossing).
pub(crate) fn fetch_guest_insn_bytes(npt: &NestedPageTable, cr0: u64, cr3: u64, cr4: u64, efer: u64, rip: u64, out: &mut [u8; 15]) -> Result<usize, HalError> {
    let mut fetched = 0usize;
    while fetched < out.len() {
        let cur_va = rip.wrapping_add(fetched as u64);
        let page_rem = (PAGE_SIZE - (cur_va & (PAGE_SIZE - 1))) as usize;
        let take = (out.len() - fetched).min(page_rem);
        let gpa = match translate_guest_va_to_gpa(npt, cr0, cr3, cr4, efer, cur_va) {
            Ok(g) => g,
            Err(e) => {
                if fetched > 0 {
                    return Ok(fetched);
                }
                return Err(e);
            }
        };
        if let Err(e) = guest_read_phys(npt, gpa, &mut out[fetched..fetched + take]) {
            if fetched > 0 {
                return Ok(fetched);
            }
            return Err(e);
        }
        fetched += take;
    }
    Ok(fetched)
}

/// Applies a completed userspace response (`complete_pending != 0`) to guest registers & RIP.
pub(crate) fn apply_pending_completion(
    pending: &mut PendingCompletion,
    regs: &mut VcpuRegs,
    run: &mut VcpuRunState,
    npt: &NestedPageTable,
    cr0: u64,
    cr3: u64,
    cr4: u64,
    efer: u64,
    is_64bit: bool,
) -> Result<(), HalError> {
    if run.complete_pending == 0 {
        return Ok(());
    }
    run.complete_pending = 0;
    let item = core::mem::replace(pending, PendingCompletion::None);
    match item {
        PendingCompletion::None => Ok(()),
        PendingCompletion::IoIn { size, next_rip } => {
            match size {
                1 => regs.rax = (regs.rax & !0xFF) | (run.data & 0xFF),
                2 => regs.rax = (regs.rax & !0xFFFF) | (run.data & 0xFFFF),
                _ => regs.rax = run.data & 0xFFFF_FFFF,
            }
            regs.rip = next_rip;
            Ok(())
        }
        PendingCompletion::StringIoIn { size, dst_gva, rep, next_rip } => {
            let gpa = translate_guest_va_to_gpa(npt, cr0, cr3, cr4, efer, dst_gva)?;
            let bytes = run.data.to_le_bytes();
            let sz = (size as usize).min(4);
            guest_write_phys(npt, gpa, &bytes[..sz])?;
            let df = (regs.rflags & (1 << 10)) != 0;
            let step = u64::from(size);
            let next_rdi = if df { regs.rdi.wrapping_sub(step) } else { regs.rdi.wrapping_add(step) };
            regs.rdi = if is_64bit { next_rdi } else { next_rdi & 0xFFFF_FFFF };
            if rep {
                let next_rcx = if is_64bit { regs.rcx.wrapping_sub(1) } else { regs.rcx.wrapping_sub(1) & 0xFFFF_FFFF };
                regs.rcx = next_rcx;
                if next_rcx == 0 {
                    regs.rip = next_rip;
                }
            } else {
                regs.rip = next_rip;
            }
            Ok(())
        }
        PendingCompletion::MmioRead { op, dst_width, next_rip } => {
            hv_decode::apply_mmio_read(regs, op, dst_width, run.data);
            regs.rip = next_rip;
            Ok(())
        }
        PendingCompletion::Cpuid { leaf, subleaf, next_rip } => {
            let eax = run.data as u32;
            let ebx = (run.data >> 32) as u32;
            let ecx = run.data_hi as u32;
            let edx = (run.data_hi >> 32) as u32;
            let (a, b, c, d) = sanitize_guest_cpuid(leaf, subleaf, eax, ebx, ecx, edx);
            regs.rax = u64::from(a);
            regs.rbx = u64::from(b);
            regs.rcx = u64::from(c);
            regs.rdx = u64::from(d);
            regs.rip = next_rip;
            Ok(())
        }
        PendingCompletion::Rdmsr { next_rip } => {
            regs.rax = run.data & 0xFFFF_FFFF;
            regs.rdx = run.data >> 32;
            regs.rip = next_rip;
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// VM Table, GuestRam Slot Lifecycle & PAL Dispatch
// ---------------------------------------------------------------------------------------------

const SLOT_FREE: u32 = 0;
const SLOT_ACTIVE: u32 = 1;
const SLOT_DESTROYING: u32 = 2;

#[derive(Clone, Copy)]
struct MemSlot {
    gpa: u64,
    len: u64,
    host_va: u64,
    _flags: u32,
}

struct VmCore {
    vm_id: u32,
    backend: HvBackendKind,
    npt: NestedPageTable,
    mem_slots: [Option<MemSlot>; HV_MAX_MEM_SLOTS],
}

struct VcpuSlot {
    vcpu: KMutex<Option<Box<dyn ArchVcpu>>, { makepad_os_core::lockdep::rank::KMUTEX_HW_BUS }>,
    running_core: AtomicU32,
    kick_flag: AtomicBool,
    user_kicked: AtomicBool,
    irq_inbox: KLock<IrqQueue>,
}

impl VcpuSlot {
    const fn new() -> Self {
        Self {
            vcpu: KMutex::new(None),
            running_core: AtomicU32::new(u32::MAX),
            kick_flag: AtomicBool::new(false),
            user_kicked: AtomicBool::new(false),
            irq_inbox: KLock::new(IrqQueue::new()),
        }
    }

    fn push_inbox_irq(&self, irq: IrqInject) -> Result<(), HalError> {
        self.irq_inbox.lock().push(irq)
    }

    fn pop_inbox_irq(&self) -> Option<IrqInject> {
        self.irq_inbox.lock().pop()
    }

    fn has_inbox_irq(&self) -> bool {
        !self.irq_inbox.lock().is_empty()
    }

    fn clear_inbox(&self) {
        let mut q = self.irq_inbox.lock();
        *q = IrqQueue::new();
    }

    fn kick(&self, from_user: bool) {
        if from_user {
            self.user_kicked.store(true, Ordering::Release);
        }
        self.kick_flag.store(true, Ordering::Release);
        let core = self.running_core.load(Ordering::Acquire);
        if core != u32::MAX && core != sched::current_core() {
            let _ = send_hv_sync_ipi_osjit(core);
        }
    }
}

struct VmSlot {
    state: AtomicU32,
    active_users: AtomicU32,
    npt_root_pa: AtomicU64,
    core: KMutex<Option<VmCore>, { makepad_os_core::lockdep::rank::KMUTEX_LIFECYCLE }>,
    vcpus: [VcpuSlot; HV_MAX_VCPUS_PER_VM],
}

impl VmSlot {
    const fn new() -> Self {
        Self {
            state: AtomicU32::new(SLOT_FREE),
            active_users: AtomicU32::new(0),
            npt_root_pa: AtomicU64::new(0),
            core: KMutex::new(None),
            vcpus: [const { VcpuSlot::new() }; HV_MAX_VCPUS_PER_VM],
        }
    }
}

static VM_TABLE: [VmSlot; HV_MAX_VMS] = [const { VmSlot::new() }; HV_MAX_VMS];

struct VmRef {
    slot: &'static VmSlot,
}

impl Drop for VmRef {
    fn drop(&mut self) {
        self.slot.active_users.fetch_sub(1, Ordering::AcqRel);
    }
}

fn acquire_vm(vm_id: u32) -> Result<VmRef, HalError> {
    if vm_id == 0 || vm_id as usize > HV_MAX_VMS {
        return Err(HalError::NotFound);
    }
    let slot = &VM_TABLE[(vm_id - 1) as usize];
    if slot.state.load(Ordering::Acquire) != SLOT_ACTIVE {
        return Err(HalError::NotFound);
    }
    slot.active_users.fetch_add(1, Ordering::AcqRel);
    if slot.state.load(Ordering::Acquire) != SLOT_ACTIVE {
        slot.active_users.fetch_sub(1, Ordering::AcqRel);
        return Err(HalError::NotFound);
    }
    Ok(VmRef { slot })
}

/// Creates a new isolated VM with an empty 4-level NPT or EPT. Returns VM handle `1..=HV_MAX_VMS`.
pub fn vm_create(flags: u32) -> Result<u32, HalError> {
    if flags != 0 {
        return Err(HalError::InvalidArg);
    }
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    let (backend, format) = match detect_backend() {
        DetectedBackend::Svm(_) => (HvBackendKind::AmdSvm, NestedPtFormat::AmdNpt),
        DetectedBackend::Vmx(_) => (HvBackendKind::IntelVmx, NestedPtFormat::IntelEpt),
        DetectedBackend::None => return Err(HalError::Unsupported),
    };
    let npt = NestedPageTable::new(&mut KernelPtMem, format, phys_addr_bits())?;
    let root_pa = npt.root_pa();

    for (idx, slot) in VM_TABLE.iter().enumerate() {
        if slot.state.compare_exchange(SLOT_FREE, SLOT_DESTROYING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            let vm_id = (idx + 1) as u32;
            for v in &slot.vcpus {
                v.running_core.store(u32::MAX, Ordering::Relaxed);
                v.kick_flag.store(false, Ordering::Relaxed);
                v.user_kicked.store(false, Ordering::Relaxed);
                v.clear_inbox();
                *v.vcpu.lock() = None;
            }
            slot.npt_root_pa.store(root_pa.0, Ordering::Release);
            *slot.core.lock() = Some(VmCore { vm_id, backend, npt, mem_slots: [None; HV_MAX_MEM_SLOTS] });
            slot.state.store(SLOT_ACTIVE, Ordering::Release);
            return Ok(vm_id);
        }
    }

    // No free VM slot: free the allocated NPT/EPT root cleanly.
    let mut npt = npt;
    unsafe { npt.teardown_all(&mut KernelPtMem, |_, _| {}) };
    Err(HalError::NoSpace)
}

/// Allocates zeroed kernel-owned RAM frames for `[gpa, gpa + len)`, maps them in NPT/EPT
/// (using 2 MiB huge pages wherever aligned and available), and exposes them through a
/// non-unmappable `VmaKind::GuestRam { vm_id }` host VMA. Returns `host_va`.
pub fn vm_map_mem(vm_id: u32, gpa: u64, len: u64, flags: u32) -> Result<u64, HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    if len == 0 || len > MAX_MEM_SLOT_BYTES || gpa % PAGE_SIZE != 0 || len % PAGE_SIZE != 0 {
        return Err(HalError::InvalidArg);
    }
    let end = gpa.checked_add(len).ok_or(HalError::InvalidArg)?;
    let perms = NestedPerms::from_vm_mem_flags(flags)?;
    let vm_ref = acquire_vm(vm_id)?;
    let mut core_guard = vm_ref.slot.core.lock();
    let vm = core_guard.as_mut().ok_or(HalError::NotFound)?;

    let max_gpa = 1u64 << vm.npt.phys_addr_bits().min(48);
    if end > max_gpa {
        return Err(HalError::InvalidArg);
    }

    // Verify free memory slot and no overlap with existing slots.
    let mut free_slot_idx = None;
    for (i, s) in vm.mem_slots.iter().enumerate() {
        match s {
            Some(existing) => {
                if gpa < existing.gpa + existing.len && existing.gpa < end {
                    return Err(HalError::AlreadyMapped);
                }
            }
            None if free_slot_idx.is_none() => free_slot_idx = Some(i),
            None => {}
        }
    }
    let slot_idx = free_slot_idx.ok_or(HalError::NoSpace)?;

    let caps = query_caps();
    let allow_2m = (caps.features & HV_FEAT_HUGE_2M) != 0;

    // Allocate backing frames (preferring 2 MiB order-9 frames where aligned).
    let mut frames: Vec<(PhysAddr, bool)> = Vec::new();
    let mut cur = gpa;
    let mut alloc_err = None;
    while cur < end {
        let rem = end - cur;
        let try_huge = allow_2m && cur % HUGE_SIZE == 0 && rem >= HUGE_SIZE;
        let allocated = if try_huge {
            if let Some(pa) = mm::alloc_zeroed_order(HUGE_ORDER) {
                Some((pa, true))
            } else {
                mm::alloc_zeroed_frame().map(|pa| (pa, false))
            }
        } else {
            mm::alloc_zeroed_frame().map(|pa| (pa, false))
        };
        let Some((pa, is_huge)) = allocated else {
            alloc_err = Some(HalError::OutOfMemory);
            break;
        };
        if frames.try_reserve(1).is_err() {
            let _ = mm::free_order(pa, if is_huge { HUGE_ORDER } else { 0 });
            alloc_err = Some(HalError::OutOfMemory);
            break;
        }
        frames.push((pa, is_huge));
        cur += if is_huge { HUGE_SIZE } else { PAGE_SIZE };
    }
    if let Some(e) = alloc_err {
        for (pa, is_huge) in frames {
            let _ = mm::free_order(pa, if is_huge { HUGE_ORDER } else { 0 });
        }
        return Err(e);
    }

    // Map into NPT/EPT.
    let mut mapped_npt = 0usize;
    let mut map_gpa = gpa;
    for &(pa, is_huge) in &frames {
        let res = unsafe {
            if is_huge {
                vm.npt.map_2m(&mut KernelPtMem, map_gpa, pa, perms)
            } else {
                vm.npt.map_4k(&mut KernelPtMem, map_gpa, pa, perms)
            }
        };
        if let Err(e) = res {
            let mut undo_gpa = gpa;
            for &(u_pa, u_huge) in &frames[..mapped_npt] {
                let _ = unsafe { vm.npt.unmap_leaf(&mut KernelPtMem, undo_gpa) };
                let _ = u_pa;
                undo_gpa += if u_huge { HUGE_SIZE } else { PAGE_SIZE };
            }
            for (f_pa, f_huge) in frames {
                let _ = mm::free_order(f_pa, if f_huge { HUGE_ORDER } else { 0 });
            }
            return Err(e);
        }
        mapped_npt += 1;
        map_gpa += if is_huge { HUGE_SIZE } else { PAGE_SIZE };
    }

    // Map the same frames RW-NX into a non-unmappable host GuestRam VMA.
    let host_va = match host_vmm::vma_map_guest_ram(vm.vm_id, gpa, &frames) {
        Ok(va) => va,
        Err(e) => {
            let mut undo_gpa = gpa;
            for &(_, u_huge) in &frames {
                let _ = unsafe { vm.npt.unmap_leaf(&mut KernelPtMem, undo_gpa) };
                undo_gpa += if u_huge { HUGE_SIZE } else { PAGE_SIZE };
            }
            for (f_pa, f_huge) in frames {
                let _ = mm::free_order(f_pa, if f_huge { HUGE_ORDER } else { 0 });
            }
            return Err(e);
        }
    };

    vm.mem_slots[slot_idx] = Some(MemSlot { gpa, len, host_va, _flags: flags });
    Ok(host_va)
}

/// Control plane for vCPU creation, register inspection/update, capability query, and kick.
pub fn vm_vcpu_ctl(vm_id: u32, vcpu_id: u32, op: u32, arg_ptr: *mut u8, arg_len: usize) -> Result<(), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    if op == VCPU_CTL_QUERY_CAPS {
        if arg_ptr.is_null() || arg_len < core::mem::size_of::<HvCaps>() {
            return Err(HalError::InvalidArg);
        }
        let caps = query_caps();
        unsafe { (arg_ptr as *mut HvCaps).write_unaligned(caps) };
        return Ok(());
    }
    if vcpu_id as usize >= HV_MAX_VCPUS_PER_VM {
        return Err(HalError::InvalidArg);
    }
    let vm_ref = acquire_vm(vm_id)?;
    let vslot = &vm_ref.slot.vcpus[vcpu_id as usize];

    match op {
        VCPU_CTL_CREATE => {
            let backend = vm_ref.slot.core.lock().as_ref().ok_or(HalError::NotFound)?.backend;
            let mut guard = vslot.vcpu.lock();
            if guard.is_some() {
                return Err(HalError::AlreadyMapped);
            }
            let boxed: Box<dyn ArchVcpu> = match backend {
                HvBackendKind::AmdSvm => Box::new(svm::SvmVcpu::new(vcpu_id)?),
                HvBackendKind::IntelVmx => Box::new(vmx::VmxVcpu::new(vcpu_id)?),
                _ => return Err(HalError::Unsupported),
            };
            *guard = Some(boxed);
            Ok(())
        }
        VCPU_CTL_GET_REGS => {
            if arg_ptr.is_null() || arg_len < core::mem::size_of::<VcpuRegs>() {
                return Err(HalError::InvalidArg);
            }
            let guard = vslot.vcpu.lock();
            let vcpu = guard.as_ref().ok_or(HalError::NotFound)?;
            let regs = vcpu.get_regs();
            unsafe { (arg_ptr as *mut VcpuRegs).write_unaligned(regs) };
            Ok(())
        }
        VCPU_CTL_SET_REGS => {
            if arg_ptr.is_null() || arg_len < core::mem::size_of::<VcpuRegs>() {
                return Err(HalError::InvalidArg);
            }
            let regs = unsafe { (arg_ptr as *const VcpuRegs).read_unaligned() };
            let mut guard = vslot.vcpu.lock();
            let vcpu = guard.as_mut().ok_or(HalError::NotFound)?;
            vcpu.set_regs(&regs)
        }
        VCPU_CTL_GET_SREGS => {
            if arg_ptr.is_null() || arg_len < core::mem::size_of::<VcpuSregs>() {
                return Err(HalError::InvalidArg);
            }
            let guard = vslot.vcpu.lock();
            let vcpu = guard.as_ref().ok_or(HalError::NotFound)?;
            let sregs = vcpu.get_sregs();
            unsafe { (arg_ptr as *mut VcpuSregs).write_unaligned(sregs) };
            Ok(())
        }
        VCPU_CTL_SET_SREGS => {
            if arg_ptr.is_null() || arg_len < core::mem::size_of::<VcpuSregs>() {
                return Err(HalError::InvalidArg);
            }
            let sregs = unsafe { (arg_ptr as *const VcpuSregs).read_unaligned() };
            let mut guard = vslot.vcpu.lock();
            let vcpu = guard.as_mut().ok_or(HalError::NotFound)?;
            vcpu.set_sregs(&sregs)
        }
        VCPU_CTL_KICK => {
            vslot.kick(true);
            Ok(())
        }
        _ => Err(HalError::InvalidArg),
    }
}

/// Runs `vcpu_id` of `vm_id` on the calling OsJit thread until a userspace-handled exit,
/// kick, or IRQ window.
pub fn vm_vcpu_run(vm_id: u32, vcpu_id: u32, run: &mut VcpuRunState) -> Result<(), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    if vcpu_id as usize >= HV_MAX_VCPUS_PER_VM {
        return Err(HalError::InvalidArg);
    }
    let vm_ref = acquire_vm(vm_id)?;
    let vslot = &vm_ref.slot.vcpus[vcpu_id as usize];
    let npt_root = PhysAddr(vm_ref.slot.npt_root_pa.load(Ordering::Acquire));

    let mut guard = vslot.vcpu.lock();
    let vcpu = guard.as_mut().ok_or(HalError::NotFound)?;

    loop {
        while let Some(irq) = vslot.pop_inbox_irq() {
            let _ = vcpu.queue_irq(irq);
        }
        if vm_ref.slot.state.load(Ordering::Acquire) != SLOT_ACTIVE {
            run.exit_reason = VcpuExitReason::Interrupted as u32;
            return Ok(());
        }
        vslot.running_core.store(sched::current_core(), Ordering::Release);
        let res = vcpu.run_once(npt_root, run, &vslot.kick_flag);
        vslot.running_core.store(u32::MAX, Ordering::Release);
        res?;
        if run.exit_reason == VcpuExitReason::Interrupted as u32 && vslot.has_inbox_irq() && !vslot.user_kicked.swap(false, Ordering::AcqRel) {
            continue;
        }
        return Ok(());
    }
}

/// Queues an external interrupt / NMI / exception on `vcpu_id` and kicks it out of guest mode
/// if currently running on an OsJit core.
pub fn vm_inject_irq(vm_id: u32, vcpu_id: u32, irq: IrqInject) -> Result<(), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    if vcpu_id as usize >= HV_MAX_VCPUS_PER_VM {
        return Err(HalError::InvalidArg);
    }
    if !matches!(irq.kind, 0 | 2 | 3) {
        return Err(HalError::InvalidArg);
    }
    let vm_ref = acquire_vm(vm_id)?;
    let vslot = &vm_ref.slot.vcpus[vcpu_id as usize];
    vslot.push_inbox_irq(irq)?;
    vslot.kick(false);
    Ok(())
}

/// Stops all vCPUs, releases VMCS/VMCB resources, unmaps every `GuestRam` VMA (flushing OsJit
/// TLBs and reclaiming host PT frames), tears down NPT/EPT and frees 100% of backing RAM frames.
pub fn vm_destroy(vm_id: u32) -> Result<(), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    if vm_id == 0 || vm_id as usize > HV_MAX_VMS {
        return Err(HalError::NotFound);
    }
    let slot = &VM_TABLE[(vm_id - 1) as usize];
    if slot.state.compare_exchange(SLOT_ACTIVE, SLOT_DESTROYING, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return Err(HalError::NotFound);
    }

    // Kick all running vCPUs and wait for every active user to leave.
    for v in &slot.vcpus {
        v.kick(true);
    }
    while slot.active_users.load(Ordering::Acquire) != 0 {
        for v in &slot.vcpus {
            v.kick(true);
        }
        sched::yield_now();
        core::hint::spin_loop();
    }

    // Release and drop all vCPUs (VMCLEAR on owning core, free VMCB/VMCS/bitmaps).
    for v in &slot.vcpus {
        v.clear_inbox();
        let mut guard = v.vcpu.lock();
        if let Some(mut vcpu) = guard.take() {
            vcpu.release_from_core();
            drop(vcpu);
        }
    }

    // Take VM core, unmap host GuestRam VMAs, then teardown NPT/EPT & free backing RAM frames.
    let vm_core = slot.core.lock().take();
    slot.npt_root_pa.store(0, Ordering::Release);
    if let Some(mut vm) = vm_core {
        for mem_slot in vm.mem_slots.iter().flatten() {
            let _ = host_vmm::vma_unmap_guest_ram(vm.vm_id, mem_slot.host_va, mem_slot.len);
        }
        if vm.backend == HvBackendKind::IntelVmx {
            vmx::invept_all();
        }
        unsafe {
            vm.npt.teardown_all(&mut KernelPtMem, |pa, is_huge| {
                let _ = mm::free_order(pa, if is_huge { HUGE_ORDER } else { 0 });
            });
        }
    }

    slot.state.store(SLOT_FREE, Ordering::Release);
    Ok(())
}
