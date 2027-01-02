//! Hardware hypervisor manager (`VmTable`, `ArchVcpu`, guest page-walk & CPUID policy,
//! `GuestRam` VMA lifecycle, and PAL v15 dispatch).
//!
//! Hard invariants:
//! - Hard-RT cores (`CoreRole::HardRt`) are never interrupted (`VEC_HV_SYNC` strictly targets
//!   online `OsJit` cores) and Hard-RT threads are refused from every `vm_*` operation.
//! - Guest physical memory is exclusively kernel-allocated zeroed RAM mapped in 4-level NPT/EPT
//!   and exposed via a GuestRam view until freeze. Clones have only the nested mapping.
//! - A template owns its backing frames until the last clone releases it. Clones free only
//!   private pages and their own page tables.
//! - A `VM_MEM_DEMAND` slot starts as read-only views of one permanent zero block, borrowed as a
//!   template's pages are. The first write to a page gives the VM its own, a discard takes it back.
//! - Host-visible BAR pages belong to one live VM. They never enter a template
//!   or a RAM view, and stay pinned until every cached guest mapping is retired.

mod frames;
mod assigned;
pub(crate) mod events;

use super::context::{fpu_save, FpuState};
use super::percpu::{self, cpu};
use super::time::monotonic_ns;
use super::{apic, cpuid, idt, phys_addr_bits, rdmsr, read_cr4, svm, vmx, write_cr4, wrmsr, CR0_PG, CR0_WP, CR4_PAE, CR4_VMXE, EFER_LMA, EFER_SVME, RankedKLock, MSR_EFER, MSR_VM_HSAVE_PA};
use crate::mm::vmm::{self as host_vmm, KernelPtMem, HUGE_ORDER, HUGE_SIZE};
use crate::mm::{self, phys_to_virt, FrameClass, PAGE_SIZE};
use crate::sched;
use crate::sched::mutex::KMutex;
pub(crate) use events::IrqQueue;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::hal::{CoreRole, HalError, PhysAddr};
use makepad_os_core::hv::{
    is_mmio_frame, is_shared_frame, shared_frame_bar, HvSharedFrame, HV_FEAT_SHARED_FRAME,
    VCPU_CTL_ALLOC_FRAME, VCPU_CTL_FREE_FRAME, VCPU_CTL_IMPORT_FRAME, VCPU_CTL_REVOKE_FRAMES,
    demand_ram, HvMemRange, HvRamStats, HV_DISCARD_MAX, HV_FEAT_DEMAND_RAM, VCPU_CTL_DISCARD_RAM, VCPU_CTL_RAM_STATS,
    guest_ram_read, guest_ram_write, xstate_format_known, NPT_EPT_READONLY, NPT_EPT_SHARED, VcpuXstate, VCPU_CTL_GET_XSTATE, VCPU_CTL_SET_XSTATE,
    HvBackendKind, HvCaps, IrqInject, NestedPageTable, NestedPerms, NestedPtFormat, VcpuExitReason, VcpuRegs, VcpuRunState, VcpuSregs, HV_ABI_VERSION, HV_FEAT_HUGE_2M,
    HV_FEAT_NESTED_PAGING, HV_FEAT_NRIPS_OR_DECODE, HV_FEAT_UNRESTRICTED_GUEST, HV_FEAT_VPID_OR_ASID_FLUSH, HV_MAX_MEM_SLOTS, HV_MAX_MEM_SLOT_BYTES, HV_MAX_VCPUS_PER_VM, HV_MAX_VMS,
    VCPU_CTL_CREATE, VCPU_CTL_GET_REGS, VCPU_CTL_GET_SREGS, VCPU_CTL_KICK, VCPU_CTL_QUERY_CAPS, VCPU_CTL_SET_REGS, VCPU_CTL_SET_SREGS,
};
use makepad_os_core::hv_decode::{self, CodeSize, MmioOp, StringInsn, StringKind, StringMem, StringNext, StringPage, StringRead};
use makepad_os_core::paging::{PTE_ADDR_MASK, PTE_USER, PTE_WRITABLE};
use makepad_os_core::rt::MAX_CPUS;
use makepad_os_core::safe_hw::poll_bounded;

// Match the RT handoff budget. Even a stopped clock cannot hold teardown open.
const DRAIN_NS: u64 = 2_000_000_000;
const DRAIN_ITERS: u32 = 10_000_000;

fn wait_for_vm<T>(mut step: impl FnMut() -> Option<T>) -> Result<T, HalError> {
    if let Some(value) = step() { return Ok(value); }
    poll_bounded(monotonic_ns, DRAIN_NS, DRAIN_ITERS, || Ok(step()), sched::yield_now).map_err(|_| HalError::Io)
}

/// Maximum internal kernel-handled VMEXITs per `run_once` call before returning `Interrupted`.
pub(crate) const MAX_INNER_EXITS: u32 = 256;

/// Backend-agnostic virtual CPU interface implemented by AMD SVM (`svm.rs`) and Intel VMX (`vmx.rs`).
pub(crate) trait ArchVcpu: Send {
    fn get_regs(&self) -> VcpuRegs;
    fn set_regs(&mut self, regs: &VcpuRegs) -> Result<(), HalError>;
    fn get_sregs(&self) -> VcpuSregs;
    fn set_sregs(&mut self, sregs: &VcpuSregs) -> Result<(), HalError>;
    fn get_xstate(&self) -> VcpuXstate;
    fn set_xstate(&mut self, state: &VcpuXstate) -> Result<(), HalError>;
    fn pending_irqs(&mut self) -> &mut IrqQueue;
    fn run_once(&mut self, npt: NestedPageTable, run: &mut VcpuRunState, ctx: &VcpuRunContext<'_>) -> Result<(), HalError>;
    /// Called before dropping or when migrating a vCPU off a core.
    fn release_from_core(&mut self) -> Result<(), HalError>;
}

/// Pending userspace completion state shared by SVM and VMX vCPUs.
#[derive(Clone, Copy, Debug)]
pub(crate) enum PendingCompletion {
    None,
    IoIn { size: u8, next_rip: u64 },
    String { width: u8, read: StringRead },
    MmioRead { op: MmioOp, dst_width: u8, next_rip: u64 },
    Cpuid { leaf: u32, subleaf: u32, next_rip: u64 },
    Rdmsr { next_rip: u64 },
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
    let pins = if shared_frame_bar(0, pabits).is_some() { HV_FEAT_SHARED_FRAME } else { 0 };
    match detect_backend() {
        DetectedBackend::Svm(s) => {
            let mut features = HV_FEAT_HUGE_2M;
            if s.has_npt {
                features |= HV_FEAT_NESTED_PAGING | HV_FEAT_DEMAND_RAM | pins | assigned::FEATURE;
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
            let mut features = HV_FEAT_NESTED_PAGING | HV_FEAT_DEMAND_RAM | pins | assigned::FEATURE;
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

// A generation lets concurrent destroys and BAR revocations share one
// all-context invalidation per logical processor.
static TLB_GENERATION: AtomicU64 = AtomicU64::new(0);
static TLB_FLUSHED: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Caller is pinned or has interrupts masked. Failed invalidations remain
/// pending and must succeed before the next VMX entry on this CPU.
pub(super) fn sync_ept_pinned(core: u32) -> Result<(), HalError> {
    let generation = TLB_GENERATION.load(Ordering::Acquire);
    let flushed = &TLB_FLUSHED[core as usize];
    if flushed.load(Ordering::Relaxed) < generation {
        let c = cpu(core);
        if c.hv_enabled.load(Ordering::Acquire) {
            if c.hv_host_vmcb_pa.load(Ordering::Acquire) != 0 {
                // SVM has no GPA invalidation instruction. Retire this CPU's
                // entire ASID namespace before acknowledging. assign_asid_pinned
                // requests an ASID or global flush before reusing any tag.
                c.hv_asid_gen.fetch_add(1, Ordering::AcqRel);
            } else {
                vmx::invept_all()?;
            }
        }
        flushed.fetch_max(generation, Ordering::Release);
    }
    Ok(())
}

/// Publish before recycling the root or releasing any pin. BAR revocation
/// waits for every eligible core. A parked core observes the changed
/// generation before its next hardware entry.
fn flush_nested_osjit(wait: bool) -> Result<(), HalError> {
    let generation = TLB_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let mut pending = 0u64;
    sched::preempt_disable();
    let me = percpu::core_id();
    let local = sync_ept_pinned(me);
    for core in 0..percpu::cpu_count() {
        if core != me && cpu(core).hv_enabled.load(Ordering::Acquire) && send_hv_sync_ipi_osjit(core) {
            pending |= 1u64 << core;
        }
    }
    sched::preempt_enable();
    if !wait { return Ok(()); }
    local?;
    wait_for_vm(|| {
        while pending != 0 {
            let core = pending.trailing_zeros();
            let c = cpu(core);
            // A parked core cannot enter a guest. VMX checks this global
            // generation on entry and SVM checks the VM's own generation.
            if TLB_FLUSHED[core as usize].load(Ordering::Acquire) < generation
                && c.online.load(Ordering::Acquire) && c.role() == CoreRole::OsJit && c.runtime_state.accepts_vmcs() {
                return None;
            }
            pending &= pending - 1;
        }
        Some(())
    })
}

/// Handles `idt::VEC_HV_SYNC` IPIs (VMX `VMCLEAR`, EPT invalidation and vCPU kicks).
/// Runs with interrupts off before EOI.
pub fn service_hv_sync_ipi() {
    vmx::service_hv_sync_ipi();
    let _ = sync_ept_pinned(percpu::core_id());
}

/// Sends `VEC_HV_SYNC` to `target_core` ONLY when it is an online `OsJit` core.
/// Hard-RT cores (`CoreRole::HardRt`) and parked siblings never receive hypervisor IPIs.
pub(crate) fn send_hv_sync_ipi_osjit(target_core: u32) -> bool {
    if target_core >= percpu::cpu_count() {
        return false;
    }
    let c = cpu(target_core);
    if !c.online.load(Ordering::Acquire) || c.role() != CoreRole::OsJit || !c.runtime_state.accepts_vmcs() {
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

impl makepad_os_core::paging::AtomicPageTableMem for KernelPtMem {
    unsafe fn table_atomic(&self, pa: PhysAddr) -> &[AtomicU64; 512] {
        // SAFETY: the caller keeps this page-aligned PT frame alive and all
        // concurrent walkers access published slots as atomic words.
        unsafe { &*phys_to_virt(pa.0).cast::<[AtomicU64; 512]>() }
    }
}

/// A vCPU pin or a PAL memory pin keeps all the tables and the template alive.
/// Only ordinary RAM is writable through this path. BAR withdrawal excludes
/// all walkers and no reachable backing can be recycled under a pin.
fn writable_page(vm: &VmSlot, npt: &NestedPageTable, page: u64) -> Result<Option<PhysAddr>, HalError> {
    let write = match npt.format() {
        NestedPtFormat::AmdNpt => makepad_os_core::paging::PTE_WRITABLE,
        NestedPtFormat::IntelEpt => makepad_os_core::hv::EPT_WRITE,
    };
    loop {
        // SAFETY: the pin covers this walk, the copy, and both CAS operations.
        let (old, flags, huge) = unsafe { npt.translate(&KernelPtMem, page) }.ok_or(HalError::NotMapped)?;
        // The GPU and host share these through AtomicU32, never through an
        // overlapping AtomicU64 RAM window or a CoW fault.
        if is_shared_frame(flags) || is_mmio_frame(flags) { return Err(HalError::NotMapped); }
        if flags & write != 0 {
            // A sibling may have won the race after this vCPU took a write fault.
            return Ok(Some(old));
        }
        if flags & (NPT_EPT_SHARED | NPT_EPT_READONLY) != NPT_EPT_SHARED {
            return Ok(None);
        }
        if huge {
            // SAFETY: splitting retains every frame, permission and ownership bit.
            unsafe { npt.split_2m(&mut KernelPtMem, page)? };
            continue;
        }

        let new = mm::alloc_order_for(FrameClass::Guest, 0).ok_or(HalError::OutOfMemory)?;
        // SAFETY: the shared source is immutable, the new frame still private.
        unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(old.0), phys_to_virt(new.0), PAGE_SIZE as usize) };
        let replacement = new.0 | (flags & !NPT_EPT_SHARED) | write;
        // Hold off guest entry across publication. Multiple publishers may
        // proceed together. None holds a VM lock or waits for another writer.
        vm.publishers.fetch_add(1, Ordering::SeqCst);
        // A running third vCPU could otherwise walk the new writable leaf
        // before a sibling loses its cached translation to the old frame.
        if let Err(e) = vm.drain_guests() {
            vm.publishers.fetch_sub(1, Ordering::SeqCst);
            mm::free_order(new, 0)?;
            return Err(e);
        }
        // SAFETY: the page and old entry came from the pinned 4 KiB walk.
        let won = unsafe { npt.replace_leaf_4k(&KernelPtMem, page, old.0 | flags, replacement) }.is_ok();
        if won {
            vm.npt_generation.fetch_add(1, Ordering::SeqCst);
            vm.resident_pages.fetch_add(1, Ordering::Relaxed);
        }
        vm.publishers.fetch_sub(1, Ordering::SeqCst);
        if won {
            return Ok(Some(new));
        }
        mm::free_order(new, 0)?;
    }
}

/// The words of a guest RAM page.
///
/// # Safety
/// `hpa` is a RAM page mapped by a VM that stays pinned for `'a`.
unsafe fn page_words<'a>(hpa: PhysAddr) -> Result<&'a [AtomicU64], HalError> {
    let end_hpa = hpa.0.checked_add(PAGE_SIZE).ok_or(HalError::InvalidArg)?;
    if end_hpa > mm::hhdm_limit() {
        return Err(HalError::InvalidArg);
    }
    // SAFETY: the mapped page is aligned, initialized and wholly in the HHDM.
    // All host aliases (including the PAL window) use aligned atomic words.
    Ok(unsafe { core::slice::from_raw_parts(phys_to_virt(hpa.0).cast::<AtomicU64>(), PAGE_SIZE as usize / 8) })
}

/// Visit each translated guest page while the VM is pinned. All host writers,
/// including string I/O completion, resolve CoW through the same page walk.
fn guest_pages(
    npt: &NestedPageTable,
    mut gpa: u64,
    len: usize,
    writer: Option<&VmSlot>,
    mut visit: impl FnMut(&[AtomicU64], usize, core::ops::Range<usize>),
) -> Result<(), HalError> {
    gpa.checked_add(len as u64).ok_or(HalError::InvalidArg)?;
    let mut off = 0usize;
    while off < len {
        let page_off = (gpa & (PAGE_SIZE - 1)) as usize;
        let chunk = (len - off).min(PAGE_SIZE as usize - page_off);
        let page = gpa - page_off as u64;
        let hpa = if let Some(vm) = writer {
            writable_page(vm, npt, page)?.ok_or(HalError::InvalidArg)?
        } else {
            // SAFETY: a concurrent CoW leaves the immutable old frame live.
            let (pa, flags, _) = unsafe { npt.translate(&KernelPtMem, page) }.ok_or(HalError::NotMapped)?;
            if is_shared_frame(flags) || is_mmio_frame(flags) { return Err(HalError::NotMapped); }
            pa
        };
        // SAFETY: the page came from this VM's tables, and the pin outlives the visit.
        let words = unsafe { page_words(hpa) }?;
        visit(words, page_off, off..off + chunk);
        gpa += chunk as u64;
        off += chunk;
    }
    Ok(())
}

fn guest_read_phys(npt: &NestedPageTable, gpa: u64, dst: &mut [u8]) -> Result<(), HalError> {
    guest_pages(npt, gpa, dst.len(), None, |words, offset, range| guest_ram_read(words, offset, &mut dst[range]))
}

fn guest_write_phys(vm: &VmSlot, npt: &NestedPageTable, gpa: u64, src: &[u8]) -> Result<(), HalError> {
    guest_pages(npt, gpa, src.len(), Some(vm), |words, offset, range| guest_ram_write(words, offset, &src[range]))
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
/// Also returns the `PTE_WRITABLE` and `PTE_USER` bits that all levels of the walk allow.
fn translate_guest_va_to_gpa(npt: &NestedPageTable, sregs: &VcpuSregs, gva: u64) -> Result<(u64, u64), HalError> {
    let VcpuSregs { cr0, cr3, cr4, efer, .. } = *sregs;
    let mut rights = PTE_WRITABLE | PTE_USER;
    if cr0 & CR0_PG == 0 {
        return Ok((gva, rights));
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
            rights &= entry;
            if level == 0 || (level <= 2 && entry & (1 << 7) != 0) {
                let size = 1u64 << (12 + 9 * level);
                let base = entry & PTE_ADDR_MASK & !(size - 1);
                return Ok((base + (gva & (size - 1)), rights));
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
        // A PDPTE has neither bit here.
        rights &= pde;
        if pde & (1 << 7) != 0 {
            return Ok(((pde & PTE_ADDR_MASK & !(HUGE_SIZE - 1)) + (gva32 & (HUGE_SIZE - 1)), rights));
        }
        let pt_base = pde & PTE_ADDR_MASK;
        let pte = read_guest_u64(npt, pt_base + ((gva32 >> 12) & 0x1FF) * 8)?;
        if pte & 1 == 0 {
            return Err(HalError::NotMapped);
        }
        return Ok(((pte & PTE_ADDR_MASK) + (gva32 & 0xFFF), rights & pte));
    }
    // 32-bit legacy 2-level paging (PD -> PT, optional 4 MiB PSE pages)
    let pd_base = cr3 & 0xFFFF_F000;
    let pde = read_guest_u32(npt, pd_base + ((gva32 >> 22) & 0x3FF) * 4)?;
    if pde & 1 == 0 {
        return Err(HalError::NotMapped);
    }
    rights &= u64::from(pde);
    if cr4 & (1 << 4) != 0 && pde & (1 << 7) != 0 {
        let base = u64::from(pde & 0xFFC0_0000);
        return Ok((base + (gva32 & 0x3F_FFFF), rights));
    }
    let pt_base = u64::from(pde & 0xFFFF_F000);
    let pte = read_guest_u32(npt, pt_base + ((gva32 >> 12) & 0x3FF) * 4)?;
    if pte & 1 == 0 {
        return Err(HalError::NotMapped);
    }
    Ok((u64::from(pte & 0xFFFF_F000) + (gva32 & 0xFFF), rights & u64::from(pte)))
}

/// Fetches up to 15 guest instruction bytes starting at `rip` (handling page boundary crossing).
/// Outside 64-bit mode RIP is an offset in CS, and linear addresses are 32 bits wide.
pub(crate) fn fetch_guest_insn_bytes(npt: &NestedPageTable, sregs: &VcpuSregs, rip: u64, out: &mut [u8; 15]) -> Result<usize, HalError> {
    let code = CodeSize::of(sregs);
    let cs_base = if code == CodeSize::Bits64 { 0 } else { sregs.cs.base };
    let mut fetched = 0usize;
    while fetched < out.len() {
        let cur_va = code.linear(cs_base, rip.wrapping_add(fetched as u64));
        let page_rem = (PAGE_SIZE - (cur_va & (PAGE_SIZE - 1))) as usize;
        let take = (out.len() - fetched).min(page_rem);
        // The processor has already checked the right to run it.
        let gpa = match translate_guest_va_to_gpa(npt, sregs, cur_va) {
            Ok((gpa, _)) => gpa,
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

/// Guest memory for string instructions. The vCPU pin keeps the tables and every page for `'a`.
struct StringGuest<'a> {
    npt: &'a NestedPageTable,
    vm: &'a VmSlot,
}

impl<'a> StringMem for StringGuest<'a> {
    type Ram = &'a [AtomicU64];

    fn page(&mut self, gpa: u64, write: bool) -> Result<StringPage<Self::Ram>, HalError> {
        let page = gpa & !(PAGE_SIZE - 1);
        // SAFETY: the pin keeps the tables alive.
        let Some((mut hpa, flags, _)) = (unsafe { self.npt.translate(&KernelPtMem, page) }) else {
            return Ok(StringPage::Mmio);
        };
        if is_shared_frame(flags) || is_mmio_frame(flags) { return Err(HalError::NotMapped); }
        if write {
            // A read-only slot drops the write, as it does for `MOV`.
            let Some(own) = writable_page(self.vm, self.npt, page)? else { return Ok(StringPage::Rom) };
            hpa = own;
        }
        // SAFETY: a RAM page of the pinned VM. A concurrent CoW leaves the old frame live.
        Ok(StringPage::Ram(unsafe { page_words(hpa) }?))
    }

    fn read_ram(&mut self, page: Self::Ram, offset: usize, dst: &mut [u8]) {
        guest_ram_read(page, offset, dst);
    }

    fn write_ram(&mut self, page: Self::Ram, offset: usize, src: &[u8]) {
        guest_ram_write(page, offset, src);
    }
}

/// Runs one iteration of the string instruction at `regs.rip`, and stores what the VMM has to do
/// in `run` and `pending`.
pub(crate) fn begin_string(
    insn: StringInsn,
    pending: &mut PendingCompletion,
    regs: &mut VcpuRegs,
    sregs: &VcpuSregs,
    cpl: u8,
    run: &mut VcpuRunState,
    npt: &NestedPageTable,
    ctx: &VcpuRunContext<'_>,
) -> Result<StringNext, HalError> {
    // The guest's own rights: the exit checked at most one side of a copy, and nothing for a port.
    // `StringGuest::page` checks the nested tables.
    let mut walk = |linear, write| {
        let (gpa, rights) = translate_guest_va_to_gpa(npt, sregs, linear)?;
        let user = cpl == 3;
        let writable = rights & PTE_WRITABLE != 0 || !user && sregs.cr0 & CR0_WP == 0;
        if user && rights & PTE_USER == 0 || write && !writable {
            return Err(HalError::NotMapped);
        }
        Ok(gpa)
    };
    let next = insn.begin(regs, sregs, &mut walk, &mut StringGuest { npt, vm: ctx.vm })?;
    string_exit(insn.width(), next, pending, run);
    Ok(next)
}

/// True when `run` now holds an exit.
fn string_exit(width: u8, next: StringNext, pending: &mut PendingCompletion, run: &mut VcpuRunState) -> bool {
    let (reason, gpa_or_port, data) = match next {
        StringNext::Resume => return false,
        StringNext::Write { reason, gpa_or_port, data } => (reason, gpa_or_port, data),
        StringNext::Read { reason, gpa_or_port, read } => {
            *pending = PendingCompletion::String { width, read };
            (reason, gpa_or_port, 0)
        }
    };
    run.exit_reason = reason as u32;
    run.access_size = width;
    run.gpa_or_port = gpa_or_port;
    run.data = data;
    true
}

/// Fetches and decodes the string instruction at `rip`.
pub(crate) fn fetch_string(npt: &NestedPageTable, sregs: &VcpuSregs, rip: u64) -> Result<StringInsn, HalError> {
    let mut insn = [0u8; 15];
    let avail = fetch_guest_insn_bytes(npt, sregs, rip, &mut insn)?;
    hv_decode::decode_string(&insn[..avail], CodeSize::of(sregs))
}

/// Whether a memory exit may run `insn`. Such an exit checked no right to use a port, and another
/// vCPU can change the code after it. A port exit has checked it.
pub(crate) fn string_after_memory_exit(insn: &StringInsn, cpl: u8, rflags: u64) -> bool {
    let iopl = (rflags >> 12 & 3) as u8;
    !matches!(insn.kind(), StringKind::Ins | StringKind::Outs) || cpl <= iopl
}

/// Applies a completed userspace response (`complete_pending != 0`) to guest registers & RIP.
/// True when the instruction needs a second exit, which `run` then holds. After an error the
/// response is still pending, in `run` as well: the next entry tries it again.
pub(crate) fn apply_pending_completion(
    pending: &mut PendingCompletion,
    regs: &mut VcpuRegs,
    run: &mut VcpuRunState,
    npt: &NestedPageTable,
    ctx: &VcpuRunContext<'_>,
) -> Result<bool, HalError> {
    if run.complete_pending == 0 {
        return Ok(false);
    }
    let mut string = None;
    match *pending {
        PendingCompletion::None => {}
        PendingCompletion::IoIn { size, next_rip } => {
            match size {
                1 => regs.rax = (regs.rax & !0xFF) | (run.data & 0xFF),
                2 => regs.rax = (regs.rax & !0xFFFF) | (run.data & 0xFFFF),
                _ => regs.rax = run.data & 0xFFFF_FFFF,
            }
            regs.rip = next_rip;
        }
        PendingCompletion::String { width, read } => {
            string = Some((width, read.complete(regs, &mut StringGuest { npt, vm: ctx.vm }, run.data)?));
        }
        PendingCompletion::MmioRead { op, dst_width, next_rip } => {
            hv_decode::apply_mmio_read(regs, op, dst_width, run.data);
            regs.rip = next_rip;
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
        }
        PendingCompletion::Rdmsr { next_rip } => {
            regs.rax = run.data & 0xFFFF_FFFF;
            regs.rdx = run.data >> 32;
            regs.rip = next_rip;
        }
    }
    *pending = PendingCompletion::None;
    run.complete_pending = 0;
    Ok(string.is_some_and(|(width, next)| string_exit(width, next, pending, run)))
}

// ---------------------------------------------------------------------------------------------
// VM Table, GuestRam Slot Lifecycle & PAL Dispatch
// ---------------------------------------------------------------------------------------------

const SLOT_FREE: u32 = 0;
const SLOT_ACTIVE: u32 = 1;
const SLOT_DESTROYING: u32 = 2;
const SLOT_TEMPLATE: u32 = 3;
const SLOT_DYING: u32 = 4;
/// Destroyed, with a vCPU, walker or VMCS that would not let go: the reaper finishes it.
const SLOT_ORPHANED: u32 = 5;

#[derive(Clone, Copy)]
struct MemSlot {
    gpa: u64,
    len: u64,
    host_va: Option<u64>,
    demand: bool,
}

struct VmCore {
    vm_id: u32,
    parent: Option<&'static VmSlot>,
    backend: HvBackendKind,
    npt: NestedPageTable,
    mem_slots: [Option<MemSlot>; HV_MAX_MEM_SLOTS],
    frames: frames::Frames,
    assigned: Option<Box<crate::dev::pci::passthrough::Device>>,
}

/// Guest entry, IRQ injection and lifetime pins only write the target vCPU's cache lines.
#[repr(align(64))]
struct VcpuSlot {
    active_users: AtomicU32,
    vcpu: KMutex<Option<Box<dyn ArchVcpu>>, { makepad_os_core::lockdep::rank::KMUTEX_HW_BUS }>,
    running_core: AtomicU32,
    in_run: AtomicBool,
    kick_flag: AtomicBool,
    irq_inbox: RankedKLock<IrqQueue, { makepad_os_core::lockdep::rank::IRQ_DEV }>,
}

impl VcpuSlot {
    const fn new() -> Self {
        Self {
            active_users: AtomicU32::new(0),
            vcpu: KMutex::new(None),
            running_core: AtomicU32::new(u32::MAX),
            in_run: AtomicBool::new(false),
            kick_flag: AtomicBool::new(false),
            irq_inbox: RankedKLock::new(IrqQueue::new()),
        }
    }

    fn push_inbox_irq(&self, irq: IrqInject) -> Result<(), HalError> {
        let mut inbox = self.irq_inbox.lock();
        inbox.push(irq)?;
        // The inbox lock covers both the drain and publication of in_run.
        if self.in_run.load(Ordering::Acquire) {
            drop(inbox);
            self.kick();
        }
        Ok(())
    }

    fn enter(&self, vcpu: &mut dyn ArchVcpu) -> Result<(), HalError> {
        let mut inbox = self.irq_inbox.lock();
        while let Some(irq) = inbox.peek() {
            match vcpu.pending_irqs().push(irq) {
                Ok(()) => { let _ = inbox.pop(); }
                Err(HalError::NoSpace) => break,
                Err(e) => return Err(e),
            }
        }
        self.in_run.store(true, Ordering::Release);
        Ok(())
    }

    fn clear_inbox(&self) {
        let mut q = self.irq_inbox.lock();
        *q = IrqQueue::new();
    }

    fn kick(&self) {
        self.kick_flag.store(true, Ordering::SeqCst);
        let core = self.running_core.load(Ordering::SeqCst);
        if core != u32::MAX && core != sched::current_core() {
            let _ = send_hv_sync_ipi_osjit(core);
        }
    }
}

pub(crate) struct VcpuRunContext<'a> {
    vm: &'a VmSlot,
    cpu: &'a VcpuSlot,
}

impl VcpuRunContext<'_> {
    // Called with preemption and interrupts disabled immediately before each
    // hardware entry. Publication precedes both generation and kick checks.
    pub(crate) fn enter_guest(&self) -> (bool, u64) {
        let core = percpu::core_id();
        self.cpu.running_core.store(core, Ordering::SeqCst);
        // Admission precedes the generation read. A publisher either sees
        // this running core and drains it, or we observe its new generation.
        let kicked = self.kicked();
        (kicked, self.vm.npt_generation.load(Ordering::SeqCst))
    }

    pub(crate) fn kicked(&self) -> bool {
        self.cpu.kick_flag.swap(false, Ordering::SeqCst) || self.vm.publishers.load(Ordering::SeqCst) != 0
    }

    pub(crate) fn leave_guest(&self) {
        self.cpu.running_core.store(u32::MAX, Ordering::SeqCst);
    }

    /// A fetch from untouched demand RAM, which executes only in 4 KiB pages. True to run the
    /// instruction again, also when a sibling's split came first.
    pub(crate) fn handle_fetch_fault(&self, npt: &NestedPageTable, gpa: u64) -> Result<bool, HalError> {
        // SAFETY: the vCPU pin keeps the tables alive. The split keeps every frame.
        let split = unsafe { npt.split_for_fetch(&mut KernelPtMem, gpa & !(PAGE_SIZE - 1)) }?;
        // The next entry flushes, here and on a sibling with the old leaf cached. Until then the
        // sibling reads the same zeroes through it.
        if split { self.vm.npt_generation.fetch_add(1, Ordering::SeqCst); }
        Ok(split)
    }

    pub(crate) fn handle_write_fault(&self, npt: &NestedPageTable, gpa: u64) -> Result<bool, HalError> {
        Ok(writable_page(self.vm, npt, gpa & !(PAGE_SIZE - 1))?.is_some())
    }
}

struct VmSlot {
    state: AtomicU32,
    mapping: AtomicU32,
    /// Once the device is withdrawn, never let this guest execute again.
    retirement: AtomicU32,
    memory_users: AtomicU32,
    clones: AtomicU32,
    publishers: AtomicU32,
    npt_generation: AtomicU64,
    /// 4 KiB pages of RAM that go back to the host with this VM.
    resident_pages: AtomicU64,
    ept: AtomicBool,
    phys_bits: AtomicU32,
    npt_root_pa: AtomicU64,
    core: KMutex<Option<VmCore>, { makepad_os_core::lockdep::rank::KMUTEX_LIFECYCLE }>,
    vcpus: [VcpuSlot; HV_MAX_VCPUS_PER_VM],
}

impl VmSlot {
    const fn new() -> Self {
        Self {
            state: AtomicU32::new(SLOT_FREE),
            mapping: AtomicU32::new(MAP_IDLE),
            retirement: AtomicU32::new(assigned::RUNNABLE),
            memory_users: AtomicU32::new(0),
            clones: AtomicU32::new(0),
            publishers: AtomicU32::new(0),
            npt_generation: AtomicU64::new(0),
            resident_pages: AtomicU64::new(0),
            ept: AtomicBool::new(false),
            phys_bits: AtomicU32::new(0),
            npt_root_pa: AtomicU64::new(0),
            core: KMutex::new(None),
            vcpus: [const { VcpuSlot::new() }; HV_MAX_VCPUS_PER_VM],
        }
    }

    // Root metadata is immutable from publication until every pin drains.
    // Avoid serializing CPUID instructions on each PAL memory access and run.
    fn nested_table(&self) -> NestedPageTable {
        let root = PhysAddr(self.npt_root_pa.load(Ordering::Relaxed));
        let format = if self.ept.load(Ordering::Relaxed) { NestedPtFormat::IntelEpt } else { NestedPtFormat::AmdNpt };
        NestedPageTable::from_raw(root, format, self.phys_bits.load(Ordering::Relaxed))
    }

    fn drain_guests(&self) -> Result<(), HalError> {
        // running_core covers only actual pinned guest entry, never a fault
        // handler. Two simultaneous faults therefore cannot wait on each other.
        let mut running = 0u32;
        for (i, cpu) in self.vcpus.iter().enumerate() {
            if cpu.running_core.load(Ordering::SeqCst) != u32::MAX {
                running |= 1 << i;
                cpu.kick();
            }
        }
        if running == 0 { return Ok(()); }
        wait_for_vm(|| {
            while running != 0 {
                let cpu = &self.vcpus[running.trailing_zeros() as usize];
                if cpu.running_core.load(Ordering::SeqCst) != u32::MAX {
                    return None;
                }
                running &= running - 1;
            }
            Some(())
        })
    }

    fn has_users(&self) -> bool {
        self.memory_users.load(Ordering::SeqCst) != 0
            || self.vcpus.iter().any(|v| v.active_users.load(Ordering::SeqCst) != 0)
    }
}

static VM_TABLE: [VmSlot; HV_MAX_VMS] = [const { VmSlot::new() }; HV_MAX_VMS];

struct VcpuRef {
    slot: &'static VmSlot,
    vcpu: &'static VcpuSlot,
}

impl Drop for VcpuRef {
    fn drop(&mut self) {
        self.vcpu.active_users.fetch_sub(1, Ordering::Release);
    }
}

fn vm_slot(vm_id: u32) -> Result<&'static VmSlot, HalError> {
    if vm_id == 0 || vm_id as usize > HV_MAX_VMS {
        return Err(HalError::NotFound);
    }
    Ok(&VM_TABLE[(vm_id - 1) as usize])
}

fn acquire_vcpu(vm_id: u32, vcpu_id: u32) -> Result<VcpuRef, HalError> {
    let slot = vm_slot(vm_id)?;
    let vcpu = slot.vcpus.get(vcpu_id as usize).ok_or(HalError::InvalidArg)?;
    // Paired with vm_destroy: either it sees the pin, or this caller sees the closed slot.
    vcpu.active_users.fetch_add(1, Ordering::SeqCst);
    let pin = VcpuRef { slot, vcpu };
    if slot.state.load(Ordering::SeqCst) != SLOT_ACTIVE {
        return Err(HalError::NotFound);
    }
    Ok(pin)
}

const MAP_IDLE: u32 = 0;
const MAP_ALLOCATING: u32 = 1;
const MAP_EXCLUSIVE: u32 = 2;

/// Pin the VM against destroy/freeze throughout allocation and publication.
/// Only the PTE edits and their rollback exclude walkers and vCPUs.
struct MappingGuard(&'static VmSlot);

impl MappingGuard {
    fn begin(slot: &'static VmSlot) -> Result<Self, HalError> {
        slot.mapping.compare_exchange(MAP_IDLE, MAP_ALLOCATING, Ordering::SeqCst, Ordering::Acquire)
            .map_err(|_| HalError::AlreadyMapped)?;
        let guard = Self(slot);
        if slot.state.load(Ordering::SeqCst) != SLOT_ACTIVE {
            return Err(HalError::NotFound);
        }
        Ok(guard)
    }

    fn exclude_walkers(&self) -> Result<(), HalError> {
        let slot = self.0;
        slot.mapping.store(MAP_EXCLUSIVE, Ordering::SeqCst);
        let mut index = 0;
        wait_for_vm(|| {
            while let Some(v) = slot.vcpus.get(index) {
                if v.vcpu.try_lock().is_none() {
                    v.kick();
                    return None;
                }
                index += 1;
            }
            (slot.memory_users.load(Ordering::SeqCst) == 0).then_some(())
        })
    }
}

impl Drop for MappingGuard {
    fn drop(&mut self) {
        self.0.mapping.store(MAP_IDLE, Ordering::SeqCst);
    }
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
    install_vm(|vm_id| {
        let npt = NestedPageTable::new(&mut KernelPtMem, format, phys_addr_bits())?;
        Ok(VmCore { vm_id, parent: None, backend, npt, mem_slots: [None; HV_MAX_MEM_SLOTS], frames: frames::Frames::default(), assigned: None })
    })
}

/// Reserve a slot before allocating tables. Publish only the complete VM,
/// including its inherited mappings and reference on the template.
fn install_vm(build: impl FnOnce(u32) -> Result<VmCore, HalError>) -> Result<u32, HalError> {
    // Its page tables come out of the kernel's own frames, so a guest has to be welcome at all.
    if !mm::admits(FrameClass::Guest, 1) { return Err(HalError::OutOfMemory); }
    let claim = || VM_TABLE.iter().enumerate().find(|(_, slot)| {
        slot.state.compare_exchange(SLOT_FREE, SLOT_DESTROYING, Ordering::AcqRel, Ordering::Acquire).is_ok()
    });
    let (index, slot) = claim().or_else(|| {
        reap_orphans();
        claim()
    }).ok_or(HalError::NoSpace)?;
    let vm_id = (index + 1) as u32;
    let vm = match build(vm_id) {
        Ok(vm) => vm,
        Err(e) => {
            slot.state.store(SLOT_FREE, Ordering::Release);
            return Err(e);
        }
    };
    for v in &slot.vcpus {
        v.kick_flag.store(false, Ordering::Relaxed);
    }
    slot.retirement.store(assigned::RUNNABLE, Ordering::Relaxed);
    slot.npt_root_pa.store(vm.npt.root_pa().0, Ordering::Relaxed);
    slot.phys_bits.store(vm.npt.phys_addr_bits(), Ordering::Relaxed);
    slot.ept.store(vm.backend == HvBackendKind::IntelVmx, Ordering::Relaxed);
    slot.npt_generation.store(0, Ordering::Relaxed);
    slot.resident_pages.store(0, Ordering::Relaxed);
    *slot.core.lock() = Some(vm);
    slot.state.store(SLOT_ACTIVE, Ordering::SeqCst);
    Ok(vm_id)
}

pub(crate) struct MemoryPin(&'static VmSlot);

impl Drop for MemoryPin {
    fn drop(&mut self) {
        self.0.memory_users.fetch_sub(1, Ordering::Release);
    }
}

impl MemoryPin {
    fn acquire(vm_id: u32, write: bool) -> Result<(Self, NestedPageTable), HalError> {
        if is_rt_thread() {
            return Err(HalError::Unsupported);
        }
        let slot = vm_slot(vm_id)?;
        wait_for_vm(|| {
            // Paired with freeze, destroy and MappingGuard. Once admitted, a
            // walk never locks the lifecycle mutex, even when it faults.
            slot.memory_users.fetch_add(1, Ordering::SeqCst);
            let pin = Self(slot);
            match slot.state.load(Ordering::SeqCst) {
                SLOT_ACTIVE => {}
                SLOT_TEMPLATE if !write => {}
                _ => return Some(Err(HalError::NotFound)),
            }
            if slot.mapping.load(Ordering::SeqCst) == MAP_EXCLUSIVE {
                return None;
            }
            Some(Ok((pin, slot.nested_table())))
        })?
    }
}

pub fn vm_mem_read(vm_id: u32, gpa: u64, dst: &mut [u8]) -> Result<(), HalError> {
    let (_pin, npt) = MemoryPin::acquire(vm_id, false)?;
    guest_read_phys(&npt, gpa, dst)
}

pub fn vm_mem_write(vm_id: u32, gpa: u64, src: &[u8]) -> Result<(), HalError> {
    let (pin, npt) = MemoryPin::acquire(vm_id, true)?;
    guest_write_phys(pin.0, &npt, gpa, src)
}

#[cfg(feature = "selftest")]
pub fn vm_map_mem(vm_id: u32, gpa: u64, len: u64, flags: u32) -> Result<u64, HalError> {
    vm_map_mem_pinned(vm_id, gpa, len, flags).map(|(va, _pin)| va)
}

/// Allocates zeroed kernel-owned RAM frames for `[gpa, gpa + len)`, maps them in NPT/EPT
/// (using 2 MiB huge pages wherever aligned and available), and exposes them through a
/// non-unmappable `VmaKind::GuestRam { vm_id }` host VMA. Retain the returned
/// pin through the PAL copy of the address to the caller. A `VM_MEM_DEMAND` slot takes only
/// page tables, has no host VMA and returns address 0.
pub(crate) fn vm_map_mem_pinned(vm_id: u32, gpa: u64, len: u64, flags: u32) -> Result<(u64, MemoryPin), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    if len == 0 || len > HV_MAX_MEM_SLOT_BYTES || gpa % PAGE_SIZE != 0 || len % PAGE_SIZE != 0 {
        return Err(HalError::InvalidArg);
    }
    let end = gpa.checked_add(len).ok_or(HalError::InvalidArg)?;
    let perms = NestedPerms::from_vm_mem_flags(flags)?;
    let demand = demand_ram(flags)?;
    let slot = vm_slot(vm_id)?;
    let mapping = MappingGuard::begin(slot)?;
    let core_guard = slot.core.lock();
    let vm = core_guard.as_ref().ok_or(HalError::NotFound)?;

    if vm.assigned.is_some() || slot.retirement.load(Ordering::Acquire) != assigned::RUNNABLE { return Err(HalError::AlreadyMapped); }
    if vm.parent.is_some() {
        // A clone never acquires a second, host-writable alias.
        return Err(HalError::Unsupported);
    }
    let max_gpa = 1u64 << vm.npt.phys_addr_bits().min(48);
    if end > max_gpa {
        return Err(HalError::InvalidArg);
    }
    // A pin fixes the location of BAR4. Do not move it under an existing
    // mapping, even if a new RAM slot starts above the whole BAR.
    if !vm.frames.is_empty() && end > vm.frame_bar()?.start {
        return Err(HalError::AlreadyMapped);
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
    drop(core_guard);

    let caps = query_caps();
    let allow_2m = (caps.features & HV_FEAT_HUGE_2M) != 0;
    if demand {
        if caps.features & HV_FEAT_DEMAND_RAM == 0 { return Err(HalError::Unsupported); }
        let zero = zero_block()?;
        mapping.exclude_walkers()?;
        let mut core_guard = slot.core.lock();
        let vm = core_guard.as_mut().ok_or(HalError::NotFound)?;
        map_zero_range(&mut vm.npt, gpa..end, zero, allow_2m, perms.exec)?;
        vm.mem_slots[slot_idx] = Some(MemSlot { gpa, len, host_va: None, demand });
        slot.memory_users.fetch_add(1, Ordering::SeqCst);
        return Ok((0, MemoryPin(slot)));
    }

    // Allocate backing frames (preferring 2 MiB order-9 frames where aligned).
    let mut frames: Vec<(PhysAddr, bool)> = Vec::new();
    let mut cur = gpa;
    let mut alloc_err = None;
    while cur < end {
        let rem = end - cur;
        let try_huge = allow_2m && cur % HUGE_SIZE == 0 && rem >= HUGE_SIZE;
        let allocated = if try_huge {
            if let Some(pa) = mm::alloc_zeroed_order_for(FrameClass::Guest, HUGE_ORDER) {
                Some((pa, true))
            } else {
                mm::alloc_zeroed_order_for(FrameClass::Guest, 0).map(|pa| (pa, false))
            }
        } else {
            mm::alloc_zeroed_order_for(FrameClass::Guest, 0).map(|pa| (pa, false))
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
    if let Some(e) = alloc_err.or_else(|| mapping.exclude_walkers().err()) {
        for (pa, is_huge) in frames {
            let _ = mm::free_order(pa, if is_huge { HUGE_ORDER } else { 0 });
        }
        return Err(e);
    }

    // Map into NPT/EPT.
    let mut core_guard = slot.core.lock();
    let vm = core_guard.as_mut().ok_or(HalError::NotFound)?;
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

    vm.mem_slots[slot_idx] = Some(MemSlot { gpa, len, host_va: Some(host_va), demand });
    slot.resident_pages.fetch_add(len / PAGE_SIZE, Ordering::Relaxed);
    // Publish the read pin before reopening the mapping gate.
    slot.memory_users.fetch_add(1, Ordering::SeqCst);
    Ok((host_va, MemoryPin(slot)))
}

/// The 2 MiB of zeroes behind all untouched demand RAM. The kernel's own and never freed, so no
/// VM's reclaim or discard has to look for the last user.
static ZERO_BLOCK: AtomicU64 = AtomicU64::new(0);

fn zero_block() -> Result<PhysAddr, HalError> {
    let old = ZERO_BLOCK.load(Ordering::Acquire);
    if old != 0 { return Ok(PhysAddr(old)); }
    let new = mm::alloc_zeroed_order_for(FrameClass::Guest, HUGE_ORDER).ok_or(HalError::OutOfMemory)?;
    match ZERO_BLOCK.compare_exchange(0, new.0, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Ok(new),
        Err(won) => {
            mm::free_order(new, HUGE_ORDER)?;
            Ok(PhysAddr(won))
        }
    }
}

/// Maps untouched demand RAM, all of `range` or nothing.
fn map_zero_range(npt: &mut NestedPageTable, range: core::ops::Range<u64>, zero: PhysAddr, allow_2m: bool, exec: bool) -> Result<(), HalError> {
    let mut at = range.start;
    while at < range.end {
        let huge = allow_2m && at % HUGE_SIZE == 0 && range.end - at >= HUGE_SIZE;
        // SAFETY: the caller excludes every walker, and nothing writes to the zero block.
        if let Err(e) = unsafe { npt.map_zero(&mut KernelPtMem, at, zero, huge, exec) } {
            let mut undo = range.start;
            while undo < at {
                // SAFETY: as above. These leaves were made here, and the block is not the VM's.
                let Ok((_, huge)) = (unsafe { npt.unmap_leaf(&mut KernelPtMem, undo) }) else { break };
                undo += if huge { HUGE_SIZE } else { PAGE_SIZE };
            }
            return Err(e);
        }
        at += if huge { HUGE_SIZE } else { PAGE_SIZE };
    }
    Ok(())
}

/// Whether `demand` slots cover all of `range`, which may cross from one into the next.
fn in_demand_ram(slots: &[Option<MemSlot>], range: &HvMemRange) -> bool {
    let Some(end) = range.gpa.checked_add(range.len) else { return false };
    if range.len == 0 || (range.gpa | range.len) % PAGE_SIZE != 0 { return false; }
    let mut at = range.gpa;
    while at < end {
        let Some(slot) = slots.iter().flatten().find(|s| s.demand && at.wrapping_sub(s.gpa) < s.len) else { return false };
        at = slot.gpa + slot.len;
    }
    true
}

/// Keeps the ranges off the stack of every other control operation. They are not allocated: a
/// discard has to work when memory has run out.
#[inline(never)]
fn discard_user_ranges(slot: &'static VmSlot, src: *const HvMemRange, count: usize) -> Result<(), HalError> {
    let mut ranges = [HvMemRange::default(); HV_DISCARD_MAX];
    let ranges = ranges.get_mut(..count).ok_or(HalError::InvalidArg)?;
    for (i, range) in ranges.iter_mut().enumerate() {
        // SAFETY: the record holds only integers. uaccess handles unaligned, faultable memory.
        *range = unsafe { crate::pal::read_user(src.wrapping_add(i)) }.map_err(|_| HalError::InvalidArg)?;
    }
    discard_ram(slot, ranges)
}

/// Takes back the pages of `ranges` the VM owns. Every range is checked before any changes.
fn discard_ram(slot: &'static VmSlot, ranges: &[HvMemRange]) -> Result<(), HalError> {
    let mapping = wait_for_vm(|| match MappingGuard::begin(slot) {
        Err(HalError::AlreadyMapped) => None,
        other => Some(other),
    })??;
    {
        let guard = slot.core.lock();
        let vm = guard.as_ref().ok_or(HalError::NotFound)?;
        // An assigned device reaches RAM past these tables.
        if vm.assigned.is_some() || slot.retirement.load(Ordering::Acquire) != assigned::RUNNABLE { return Err(HalError::AlreadyMapped); }
        if !ranges.iter().all(|r| in_demand_ram(&vm.mem_slots, r)) { return Err(HalError::InvalidArg); }
    }
    let zero = zero_block()?;
    mapping.exclude_walkers()?;
    let sync = || {
        slot.npt_generation.fetch_add(1, Ordering::SeqCst);
        flush_nested_osjit(true)
    };
    let mut freed = 0;
    let mut result = Ok(());
    // SAFETY: every vCPU and PAL walker has left the tree and the gate stays closed until this
    // returns. Demand slots hold private pages only as 4 KiB leaves.
    unsafe {
        slot.nested_table().discard_private(&mut KernelPtMem, ranges, zero, sync, |pa| {
            freed += 1;
            if let Err(e) = mm::free_order(pa, 0) { result = Err(e); }
        })?;
    }
    slot.resident_pages.fetch_sub(freed, Ordering::Relaxed);
    result
}

// FXRSTOR raises #GP for unsupported MXCSR bits. The image's own mask
// comes from the caller, so consult the local processor instead.
fn valid_mxcsr(state: &VcpuXstate) -> bool {
    let mut host = FpuState::INIT;
    // SAFETY: the area is writable and this core runs threads.
    unsafe { fpu_save(&mut host) };
    let mask = u32::from_le_bytes(host.fx.0[28..32].try_into().unwrap());
    let mask = if mask == 0 { 0xffbf } else { mask };
    let mxcsr = u32::from_le_bytes(state.fxsave[24..28].try_into().unwrap());
    mxcsr & !mask == 0
}

/// Serialize frame controls against other mappers, without taking a vCPU
/// lock. The lifetime pin also covers faultable copies of the ABI record.
fn frame_ctl(slot: &'static VmSlot, op: u32, arg: *mut HvSharedFrame) -> Result<(), HalError> {
    let frame = if op == VCPU_CTL_ALLOC_FRAME {
        HvSharedFrame::default()
    } else {
        // SAFETY: integer-only ABI record, faultable copy with no locks held.
        unsafe { crate::pal::read_user(arg) }.map_err(|_| HalError::InvalidArg)?
    };
    let mapping = wait_for_vm(|| match MappingGuard::begin(slot) {
        Err(HalError::AlreadyMapped) => None,
        other => Some(other),
    })??;
    let bar = {
        let guard = slot.core.lock();
        let vm = guard.as_ref().ok_or(HalError::NotFound)?;
        if vm.assigned.is_some() || slot.retirement.load(Ordering::Acquire) != assigned::RUNNABLE { return Err(HalError::AlreadyMapped); }
        vm.frame_bar()?
    };
    let release = |pa| mm::free_order(pa, 0);
    match op {
        VCPU_CTL_ALLOC_FRAME => {
            let pa = mm::alloc_zeroed_order_for(FrameClass::Guest, 0).ok_or(HalError::OutOfMemory)?;
            let result = slot.core.lock().as_mut().ok_or(HalError::NotFound)
                .and_then(|vm| vm.frames.insert(pa, vm.npt.phys_addr_bits(), mm::hhdm_limit()));
            let pin = match result {
                Ok(pin) => pin,
                Err(e) => { release(pa)?; return Err(e); }
            };
            // SAFETY: the pin consists of five initialized integers. No
            // mutex spans the copy, and no other mapper may consume the pin.
            if unsafe { crate::pal::write_user(arg, &pin) }.is_err() {
                slot.core.lock().as_mut().ok_or(HalError::NotFound)?.frames.free(pin, release)?;
                return Err(HalError::InvalidArg);
            }
            Ok(())
        }
        VCPU_CTL_IMPORT_FRAME => {
            let mut guard = slot.core.lock();
            let vm = guard.as_mut().ok_or(HalError::NotFound)?;
            vm.frames.import(&bar, frame, |pa| {
                // SAFETY: the ledger verified this VM owns the unmapped pin.
                // MappingGuard serializes publication, and live walks see
                // either a vacant slot or the fully initialized branch.
                unsafe { vm.npt.import_shared_frame(&mut KernelPtMem, frame.ipa, pa) }
            })
        }
        VCPU_CTL_REVOKE_FRAMES => {
            if frame.token != 0 || frame.host_va != 0 || frame.pa != 0 { return Err(HalError::InvalidArg); }
            frames::check_range(&bar, frame.ipa, frame.len)?;
            mapping.exclude_walkers()?;
            // Take the ledger out for the duration of the broadcast. The
            // mapping gate excludes all other users without holding a mutex
            // across a remote CPU wait, including on the rollback path.
            let mut pins = core::mem::take(&mut slot.core.lock().as_mut().ok_or(HalError::NotFound)?.frames);
            let sync = || {
                slot.npt_generation.fetch_add(1, Ordering::SeqCst);
                flush_nested_osjit(true)
            };
            // SAFETY: every vCPU and PAL walker has left the tree and the
            // gate remains closed until invalidation or restoration completes.
            let result = unsafe {
                slot.nested_table().revoke_shared_frames(&mut KernelPtMem, frame.ipa, frame.len, sync, |pa| pins.revoked(pa))
            };
            slot.core.lock().as_mut().ok_or(HalError::NotFound)?.frames = pins;
            result
        }
        VCPU_CTL_FREE_FRAME => slot.core.lock().as_mut().ok_or(HalError::NotFound)?.frames.free(frame, release),
        _ => Err(HalError::InvalidArg),
    }
}

/// Control plane for vCPU creation, register inspection/update, capability query, shared frames and kick.
pub fn vm_vcpu_ctl(vm_id: u32, vcpu_id: u32, op: u32, arg_ptr: *mut u8, arg_len: usize) -> Result<(), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    if let Some(size) = assigned::size(op) {
        if vcpu_id != 0 || arg_len != size || !super::uaccess::user_range_ok(arg_ptr as usize, size) {
            return Err(HalError::InvalidArg);
        }
        return assigned::control(vm_id, op, arg_ptr);
    }
    let required = match op {
        VCPU_CTL_QUERY_CAPS => core::mem::size_of::<HvCaps>(),
        VCPU_CTL_GET_REGS | VCPU_CTL_SET_REGS => core::mem::size_of::<VcpuRegs>(),
        VCPU_CTL_GET_SREGS | VCPU_CTL_SET_SREGS => core::mem::size_of::<VcpuSregs>(),
        VCPU_CTL_GET_XSTATE | VCPU_CTL_SET_XSTATE => core::mem::size_of::<VcpuXstate>(),
        VCPU_CTL_ALLOC_FRAME | VCPU_CTL_IMPORT_FRAME | VCPU_CTL_REVOKE_FRAMES | VCPU_CTL_FREE_FRAME => {
            let size = core::mem::size_of::<HvSharedFrame>();
            if vcpu_id != 0 || arg_len != size { return Err(HalError::InvalidArg); }
            size
        }
        VCPU_CTL_DISCARD_RAM => {
            let size = core::mem::size_of::<HvMemRange>();
            if vcpu_id != 0 || arg_len == 0 || arg_len % size != 0 || arg_len / size > HV_DISCARD_MAX { return Err(HalError::InvalidArg); }
            arg_len
        }
        VCPU_CTL_RAM_STATS => {
            let size = core::mem::size_of::<HvRamStats>();
            if vcpu_id != 0 || arg_len != size { return Err(HalError::InvalidArg); }
            size
        }
        VCPU_CTL_CREATE | VCPU_CTL_KICK => 0,
        _ => return Err(HalError::InvalidArg),
    };
    if required > arg_len || (required != 0 && !super::uaccess::user_range_ok(arg_ptr as usize, required)) {
        return Err(HalError::InvalidArg);
    }
    // SAFETY for the copies below: the ABI records contain only integers and
    // explicit padding. uaccess handles unaligned, faultable caller memory.
    if op == VCPU_CTL_QUERY_CAPS {
        return unsafe { crate::pal::write_user(arg_ptr.cast(), &query_caps()) }.map_err(|_| HalError::InvalidArg);
    }
    let vm_ref = acquire_vcpu(vm_id, vcpu_id)?;
    let vslot = vm_ref.vcpu;

    match op {
        VCPU_CTL_ALLOC_FRAME | VCPU_CTL_IMPORT_FRAME | VCPU_CTL_REVOKE_FRAMES | VCPU_CTL_FREE_FRAME =>
            frame_ctl(vm_ref.slot, op, arg_ptr.cast()),
        VCPU_CTL_DISCARD_RAM => discard_user_ranges(vm_ref.slot, arg_ptr.cast(), arg_len / core::mem::size_of::<HvMemRange>()),
        VCPU_CTL_RAM_STATS => {
            let configured_bytes = vm_ref.slot.core.lock().as_ref().ok_or(HalError::NotFound)?.mem_slots.iter().flatten().map(|s| s.len).sum();
            let stats = HvRamStats { configured_bytes, resident_bytes: vm_ref.slot.resident_pages.load(Ordering::Relaxed) * PAGE_SIZE };
            unsafe { crate::pal::write_user(arg_ptr.cast(), &stats) }.map_err(|_| HalError::InvalidArg)
        }
        VCPU_CTL_CREATE => {
            let _mapping = wait_for_vm(|| match MappingGuard::begin(vm_ref.slot) {
                Err(HalError::AlreadyMapped) => None,
                other => Some(other),
            })??;
            if vm_ref.slot.retirement.load(Ordering::Acquire) != assigned::RUNNABLE { return Err(HalError::NotFound); }
            let backend = vm_ref.slot.core.lock().as_ref().ok_or(HalError::NotFound)?.backend;
            let mut guard = vslot.vcpu.lock();
            if guard.is_some() {
                return Err(HalError::AlreadyMapped);
            }
            let boxed: Box<dyn ArchVcpu> = match backend {
                HvBackendKind::AmdSvm => mm::try_box(svm::SvmVcpu::new(vcpu_id)?).map_err(|_| HalError::OutOfMemory)?,
                HvBackendKind::IntelVmx => mm::try_box(vmx::VmxVcpu::new(vcpu_id)?).map_err(|_| HalError::OutOfMemory)?,
                _ => return Err(HalError::Unsupported),
            };
            *guard = Some(boxed);
            Ok(())
        }
        VCPU_CTL_GET_REGS => {
            let regs = vslot.vcpu.lock().as_ref().ok_or(HalError::NotFound)?.get_regs();
            unsafe { crate::pal::write_user(arg_ptr.cast(), &regs) }.map_err(|_| HalError::InvalidArg)
        }
        VCPU_CTL_SET_REGS => {
            let regs = unsafe { crate::pal::read_user(arg_ptr.cast::<VcpuRegs>()) }.map_err(|_| HalError::InvalidArg)?;
            let mut guard = vslot.vcpu.lock();
            let vcpu = guard.as_mut().ok_or(HalError::NotFound)?;
            vcpu.set_regs(&regs)
        }
        VCPU_CTL_GET_SREGS => {
            let sregs = vslot.vcpu.lock().as_ref().ok_or(HalError::NotFound)?.get_sregs();
            unsafe { crate::pal::write_user(arg_ptr.cast(), &sregs) }.map_err(|_| HalError::InvalidArg)
        }
        VCPU_CTL_SET_SREGS => {
            let sregs = unsafe { crate::pal::read_user(arg_ptr.cast::<VcpuSregs>()) }.map_err(|_| HalError::InvalidArg)?;
            let mut guard = vslot.vcpu.lock();
            let vcpu = guard.as_mut().ok_or(HalError::NotFound)?;
            vcpu.set_sregs(&sregs)
        }
        VCPU_CTL_GET_XSTATE | VCPU_CTL_SET_XSTATE => {
            let ptr = arg_ptr.cast::<VcpuXstate>();
            if op == VCPU_CTL_GET_XSTATE {
                let mut guard = vslot.vcpu.lock();
                let vcpu = guard.as_deref_mut().ok_or(HalError::NotFound)?;
                let mut state = vcpu.get_xstate();
                let mut queued = *vcpu.pending_irqs();
                let mut inbox = *vslot.irq_inbox.lock();
                // The record holds 8. With both FIFOs full and more ahead of them, the vCPU has
                // to run on before it can be saved.
                if queued.len() + inbox.len() > state.pending.len() { return Err(HalError::NoSpace); }
                while let Some(irq) = queued.pop().or_else(|| inbox.pop()) {
                    state.pending[state.pending_len as usize] = irq;
                    state.pending_len += 1;
                }
                drop(guard);
                unsafe { crate::pal::write_user(ptr, &state) }.map_err(|_| HalError::InvalidArg)?;
            } else {
                let state = unsafe { crate::pal::read_user(ptr) }.map_err(|_| HalError::InvalidArg)?;
                let pending = state.pending.get(..state.pending_len as usize).ok_or(HalError::InvalidArg)?;
                // A record in a layout this kernel does not know may hold state it would drop.
                if !xstate_format_known(&state) || state.dr6 >> 32 != 0 || state.dr7 >> 32 != 0 || !valid_mxcsr(&state) {
                    return Err(HalError::InvalidArg);
                }
                let mut queued = IrqQueue::new();
                let mut inbox = IrqQueue::new();
                for &irq in pending {
                    if !matches!(irq.kind, 0 | 2 | 3) || irq.has_error_code > 1 {
                        return Err(HalError::InvalidArg);
                    }
                    if queued.push(irq).is_err() {
                        inbox.push(irq)?;
                    }
                }
                let mut guard = vslot.vcpu.lock();
                let vcpu = guard.as_deref_mut().ok_or(HalError::NotFound)?;
                let mut target = vslot.irq_inbox.lock();
                vcpu.set_xstate(&state)?;
                *vcpu.pending_irqs() = queued;
                *target = inbox;
            }
            Ok(())
        }
        VCPU_CTL_KICK => {
            vslot.kick();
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
    let vm_ref = acquire_vcpu(vm_id, vcpu_id)?;
    let vslot = vm_ref.vcpu;

    // A mapper synchronizes with earlier runs by acquiring each vCPU mutex.
    let mut guard = wait_for_vm(|| {
        let guard = vslot.vcpu.try_lock()?;
        (vm_ref.slot.mapping.load(Ordering::SeqCst) != MAP_EXCLUSIVE).then_some(guard)
    })?;
    let vcpu = guard.as_deref_mut().ok_or(HalError::NotFound)?;
    if vm_ref.slot.retirement.load(Ordering::Acquire) != assigned::RUNNABLE { return Err(HalError::NotFound); }
    if vm_ref.slot.state.load(Ordering::Acquire) != SLOT_ACTIVE {
        run.exit_reason = VcpuExitReason::Interrupted as u32;
        return Ok(());
    }
    vslot.enter(vcpu)?;
    let ctx = VcpuRunContext { vm: vm_ref.slot, cpu: vslot };
    let result = vcpu.run_once(vm_ref.slot.nested_table(), run, &ctx);
    vslot.in_run.store(false, Ordering::Release);
    if result == Err(HalError::OutOfMemory) {
        // This includes allocation failure during a string input completion, whose
        // value stays pending in `run` and in the vCPU. Leave RIP on the faulting
        // instruction and fail just this guest.
        run.exit_reason = VcpuExitReason::InternalError as u32;
        run.raw_exit_code = u64::from_le_bytes(*b"COW_OOM\0");
        run.guest_rip = vcpu.get_regs().rip;
        return Ok(());
    }
    result
}

/// Queues an external interrupt / NMI / exception on `vcpu_id` and kicks it out of guest mode
/// if currently running on an OsJit core.
pub fn vm_inject_irq(vm_id: u32, vcpu_id: u32, irq: IrqInject) -> Result<(), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    if !matches!(irq.kind, 0 | 2 | 3) {
        return Err(HalError::InvalidArg);
    }
    let vm_ref = acquire_vcpu(vm_id, vcpu_id)?;
    vm_ref.vcpu.push_inbox_irq(irq)
}

#[derive(Clone, Copy)]
enum CloseMode {
    Freeze,
    Destroy,
}

enum CloseError {
    /// Nothing changed: the VM is in use in a way its owner has to end first.
    Refused(HalError),
    /// The VM is closed for good, but somebody inside did not leave in time.
    NotDrained(HalError),
}

/// Close admission before checking pins. A refused close, and a freeze that
/// did not drain, leave the complete VM available for retry. A destroy that
/// did not drain passes to the reaper: its caller has given the VM up.
fn close_vm(slot: &VmSlot, mode: CloseMode) -> Result<(), CloseError> {
    slot.state.compare_exchange(SLOT_ACTIVE, SLOT_DESTROYING, Ordering::SeqCst, Ordering::Acquire)
        .map_err(|_| CloseError::Refused(HalError::NotFound))?;
    let result = (|| {
        if slot.mapping.load(Ordering::SeqCst) != MAP_IDLE {
            return Err(HalError::AlreadyMapped);
        }
        // A live assignment must be handed back before close. Refusing
        // close cannot leave a kick pending on a future vCPU.
        let owns_pins = {
            let guard = slot.core.lock();
            let vm = guard.as_ref().ok_or(HalError::NotFound)?;
            let retirement = slot.retirement.load(Ordering::Acquire);
            if vm.assigned.is_some() || retirement == assigned::RETAIN
                || matches!(mode, CloseMode::Freeze) && retirement != assigned::RUNNABLE {
                return Err(HalError::AlreadyMapped);
            }
            !vm.frames.is_empty()
        };
        if matches!(mode, CloseMode::Freeze) && (owns_pins || slot.has_users()) {
            return Err(HalError::AlreadyMapped);
        }
        Ok(())
    })();
    let result = result.map_err(CloseError::Refused).and_then(|()| retire_vcpus(slot).map_err(CloseError::NotDrained));
    match (&result, mode) {
        (Ok(()), _) => {}
        (Err(CloseError::NotDrained(_)), CloseMode::Destroy) => slot.state.store(SLOT_ORPHANED, Ordering::SeqCst),
        (Err(_), _) => slot.state.store(SLOT_ACTIVE, Ordering::SeqCst),
    }
    result
}

/// With admission closed, waits for whoever is still inside and lets go of every vCPU and host
/// view. Do not hold the lifecycle lock while draining the vCPU users or remote VMCS owners. A
/// failure keeps everything not yet released, and this can be called again.
fn retire_vcpus(slot: &VmSlot) -> Result<(), HalError> {
    // An idle vCPU of a VM that stays, after all, keeps no stale kick.
    for v in slot.vcpus.iter().filter(|v| v.active_users.load(Ordering::SeqCst) != 0) {
        v.kick();
    }
    wait_for_vm(|| (!slot.has_users()).then_some(()))?;
    // Every VMCS must be clear before any vCPU or mapping is retired.
    for v in &slot.vcpus {
        if let Some(vcpu) = v.vcpu.lock().as_mut() {
            vcpu.release_from_core()?;
        }
    }
    let owns_pins = !slot.core.lock().as_ref().ok_or(HalError::NotFound)?.frames.is_empty();
    if owns_pins {
        // No vCPU or walker can enter again before these tables are
        // destroyed. A failed broadcast preserves every mapping for retry.
        slot.npt_generation.fetch_add(1, Ordering::SeqCst);
        flush_nested_osjit(true)?;
    }
    slot.core.lock().as_mut().ok_or(HalError::NotFound)?.detach_host_views()?;
    for v in &slot.vcpus {
        v.clear_inbox();
        drop(v.vcpu.lock().take());
    }
    Ok(())
}

/// Between two attempts of the reaper at the VMs it owns.
const REAP_INTERVAL_NS: u64 = 1_000_000_000;
static REAPER_STARTED: AtomicBool = AtomicBool::new(false);
/// Changes with every VM the reaper is given, which wakes it.
static REAPER_WORK: AtomicU32 = AtomicU32::new(0);

/// One attempt at every orphaned VM. True when none is left.
fn reap_orphans() -> bool {
    let mut left = false;
    for (index, slot) in VM_TABLE.iter().enumerate() {
        if slot.state.compare_exchange(SLOT_ORPHANED, SLOT_DESTROYING, Ordering::SeqCst, Ordering::Acquire).is_err() {
            continue;
        }
        match retire_vcpus(slot) {
            Ok(()) => {
                let result = reclaim(slot);
                kprintln!("[hv] VM {} reaped: its slot and memory are free again ({:?})", index + 1, result);
            }
            Err(_) => {
                slot.state.store(SLOT_ORPHANED, Ordering::SeqCst);
                left = true;
            }
        }
    }
    !left
}

fn reaper(_: usize) {
    loop {
        let work = REAPER_WORK.load(Ordering::Acquire);
        let retry = if reap_orphans() { None } else { Some(REAP_INTERVAL_NS) };
        sched::futex::futex_wait(&REAPER_WORK, work, retry);
    }
}

fn wake_reaper() {
    REAPER_WORK.fetch_add(1, Ordering::Release);
    if !REAPER_STARTED.swap(true, Ordering::AcqRel) && sched::spawn(reaper, 0, None).is_none() {
        // No memory for a thread: the next VM that finds no slot free does its work.
        REAPER_STARTED.store(false, Ordering::Release);
    }
    sched::futex::futex_wake(&REAPER_WORK, 1);
}

pub fn vm_freeze(vm_id: u32) -> Result<u32, HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    let slot = vm_slot(vm_id)?;
    close_vm(slot, CloseMode::Freeze).map_err(|(CloseError::Refused(e) | CloseError::NotDrained(e))| e)?;
    if slot.ept.load(Ordering::Relaxed) {
        let _ = flush_nested_osjit(false);
    }
    slot.state.store(SLOT_TEMPLATE, Ordering::SeqCst);
    Ok(vm_id)
}

pub fn vm_clone(template_id: u32) -> Result<u32, HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    let parent = vm_slot(template_id)?;
    install_vm(|vm_id| {
        let (backend, mem_slots) = {
            let guard = parent.core.lock();
            if parent.state.load(Ordering::Acquire) != SLOT_TEMPLATE {
                return Err(HalError::NotFound);
            }
            let template = guard.as_ref().ok_or(HalError::NotFound)?;
            parent.clones.fetch_add(1, Ordering::Relaxed);
            (template.backend, template.mem_slots)
        };
        // SAFETY: the clone reference keeps the immutable source tree live.
        // Copying large trees may proceed concurrently, outside lifecycle locks.
        match unsafe { parent.nested_table().clone_shared(&mut KernelPtMem) } {
            Ok(npt) => Ok(VmCore { vm_id, parent: Some(parent), backend, npt, mem_slots, frames: frames::Frames::default(), assigned: None }),
            Err(e) => {
                if release_clone(parent) {
                    reclaim(parent)?;
                }
                Err(e)
            }
        }
    })
}

pub fn vm_template_drop(template_id: u32) -> Result<(), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    let slot = vm_slot(template_id)?;
    {
        let _guard = slot.core.lock();
        slot.state.compare_exchange(SLOT_TEMPLATE, SLOT_DYING, Ordering::SeqCst, Ordering::Acquire)
            .map_err(|_| HalError::NotFound)?;
        // Reject a concurrent reader before releasing the template handle.
        // No new pin can then delay reclamation by the last clone.
        if slot.memory_users.load(Ordering::SeqCst) != 0 {
            slot.state.store(SLOT_TEMPLATE, Ordering::SeqCst);
            return Err(HalError::AlreadyMapped);
        }
        if slot.clones.load(Ordering::Relaxed) != 0 {
            return Ok(());
        }
    }
    reclaim(slot)
}

// Serialize the last clone with owner drop, so exactly one takes responsibility
// for reclamation. Never hold two lifecycle locks, even for nested templates.
fn release_clone(parent: &VmSlot) -> bool {
    let _guard = parent.core.lock();
    parent.clones.fetch_sub(1, Ordering::Relaxed) == 1 && parent.state.load(Ordering::Acquire) == SLOT_DYING
}

impl VmCore {
    fn frame_bar(&self) -> Result<core::ops::Range<u64>, HalError> {
        let ram_end = self.mem_slots.iter().flatten().map(|s| s.gpa + s.len).max().unwrap_or(0);
        shared_frame_bar(ram_end, self.npt.phys_addr_bits()).ok_or(HalError::Unsupported)
    }

    fn detach_host_views(&mut self) -> Result<(), HalError> {
        for mem in self.mem_slots.iter_mut().flatten() {
            if let Some(va) = mem.host_va {
                host_vmm::vma_unmap_guest_ram(self.vm_id, va, mem.len)?;
                mem.host_va = None;
            }
        }
        Ok(())
    }
}

fn reclaim(mut slot: &'static VmSlot) -> Result<(), HalError> {
    let mut result = Ok(());
    loop {
        let mut vm = slot.core.lock().take().ok_or(HalError::NotFound)?;
        slot.npt_root_pa.store(0, Ordering::Release);
        if vm.backend == HvBackendKind::IntelVmx && vm.frames.is_empty() {
            let _ = flush_nested_osjit(false);
        }
        // SAFETY: admission is closed, all pins have drained and no clone
        // borrows from this root. Shared leaves belong to an ancestor or
        // to the ledger drained below, never to the page table itself.
        unsafe {
            vm.npt.teardown_all(&mut KernelPtMem, |pa, huge, flags| {
                if !is_mmio_frame(flags) && flags & NPT_EPT_SHARED == 0 {
                    let _ = mm::free_order(pa, if huge { HUGE_ORDER } else { 0 });
                }
            });
        }
        for pa in vm.frames.into_pages() {
            // Even a reported allocator error cannot strand the remaining
            // pins or the clone's reference on its parent.
            if let Err(e) = mm::free_order(pa, 0) { result = Err(e); }
        }
        slot.state.store(SLOT_FREE, Ordering::Release);
        let Some(parent) = vm.parent else { break };
        if !release_clone(parent) {
            break;
        }
        slot = parent;
    }
    result
}

pub fn vm_destroy(vm_id: u32) -> Result<(), HalError> {
    if is_rt_thread() {
        return Err(HalError::Unsupported);
    }
    let slot = vm_slot(vm_id)?;
    match close_vm(slot, CloseMode::Destroy) {
        Ok(()) => reclaim(slot),
        Err(CloseError::Refused(e)) => Err(e),
        Err(CloseError::NotDrained(e)) => {
            // The handle is dead either way, and the caller has nothing left to retry with.
            kprintln!("[hv] VM {} did not let go of its vCPUs ({:?}): the reaper finishes its destruction", vm_id, e);
            wake_reaper();
            Ok(())
        }
    }
}

/// Leaves SVM / VMX mode on the calling core before kexec hands memory to the next kernel, so no
/// stale HSAVE / VMXON physical address survives into the next epoch. The boot core, the last to
/// leave, also ends the steady-state watch, which the next kernel would not renew.
pub fn quiesce_this_core() {
    if percpu::core_id() == 0 {
        super::watchdog::end_steady_for_handoff();
    }
    let efer = rdmsr(MSR_EFER);
    if efer & EFER_SVME != 0 {
        // SAFETY: Called with interrupts masked at kexec quiesce when no VMRUN is active.
        unsafe {
            wrmsr(MSR_VM_HSAVE_PA, 0);
            wrmsr(MSR_EFER, efer & !EFER_SVME);
        }
    }
    let cr4 = read_cr4();
    if cr4 & CR4_VMXE != 0 {
        // SAFETY: Called with interrupts masked at kexec quiesce after all vCPUs are stopped.
        unsafe {
            core::arch::asm!("vmxoff", options(nostack));
            write_cr4(cr4 & !CR4_VMXE);
        }
    }
}
