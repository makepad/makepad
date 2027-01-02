//! Hardware hypervisor ABI, AMD VMCB / Intel VMCS layout definitions, and 4-level NPT / EPT
//! page-table walkers.
//!
//! Pure `no_std`, shared by the kernel, host unit tests and userspace VMM.
//! The optional PCI assignment helpers require `alloc`.
#![deny(unsafe_code)]

use crate::hal::{HalError, PhysAddr};
use crate::paging::{AtomicPageTableMem, Leaf, PageTableMem, PTE_ADDR_MASK, PTE_HUGE, PTE_NX, PTE_PRESENT, PTE_USER, PTE_WRITABLE};
use core::sync::atomic::Ordering;

// ---------------------------------------------------------------------------------------------
// Shared Hypervisor ABI (KernelPalTable v6)
// ---------------------------------------------------------------------------------------------

pub use makepad_os_abi::hv::*;

#[cfg(any(test, feature = "alloc"))]
mod pci;
#[cfg(any(test, feature = "alloc"))]
pub use pci::NestedRange;

/// `vm_map_mem`: back this writable RAM slot page by page, as it is first written. Untouched
/// pages read as zero and cost no RAM. The slot has no host view (the returned address is 0),
/// so the host uses `vm_mem_read` and `vm_mem_write`. Needs [`HV_FEAT_DEMAND_RAM`].
pub const VM_MEM_DEMAND: u32 = 1 << 4;
/// Every flag `vm_map_mem` takes, [`VM_MEM_DEMAND`] included.
pub const VM_MEM_VALID_MASK: u32 = makepad_os_abi::hv::VM_MEM_VALID_MASK | VM_MEM_DEMAND;
const _: () = assert!(makepad_os_abi::hv::VM_MEM_VALID_MASK & VM_MEM_DEMAND == 0);

/// `HvCaps::features`: [`VM_MEM_DEMAND`], [`VCPU_CTL_DISCARD_RAM`] and [`VCPU_CTL_RAM_STATS`].
pub const HV_FEAT_DEMAND_RAM: u64 = 1 << 7;
const _: () = assert!(HV_FEAT_DEMAND_RAM > HV_FEAT_PCI_ASSIGN);

/// VM operation, `vcpu_id` 0: takes 1 to [`HV_DISCARD_MAX`] [`HvMemRange`]s whose contents the
/// guest gave up. Every range must be aligned to the PAL page and lie in [`VM_MEM_DEMAND`]
/// slots, or nothing changes. The VM's own pages go back to the host and read as zero again.
/// Pages still borrowed from a template cost the VM nothing and stay as they are.
pub const VCPU_CTL_DISCARD_RAM: u32 = 20;
/// VM operation, `vcpu_id` 0: writes one [`HvRamStats`].
pub const VCPU_CTL_RAM_STATS: u32 = 21;
const _: () = assert!(VCPU_CTL_DISCARD_RAM > VCPU_CTL_PCI_RELEASE);
/// One invalidation of the guest's translations covers this many ranges, the most Linux
/// reports free at a time.
pub const HV_DISCARD_MAX: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HvMemRange {
    pub gpa: u64,
    pub len: u64,
}
const _: () = assert!(core::mem::size_of::<HvMemRange>() == 16);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HvRamStats {
    /// The size of all RAM slots.
    pub configured_bytes: u64,
    /// The physical RAM only this VM holds. A clone does not count its template's pages.
    pub resident_bytes: u64,
}
const _: () = assert!(core::mem::size_of::<HvRamStats>() == 16);

/// Whether `flags` ask for demand RAM. Only plain writable RAM can be.
pub const fn demand_ram(flags: u32) -> Result<bool, HalError> {
    if flags & VM_MEM_DEMAND == 0 {
        return Ok(false);
    }
    if flags & (VM_MEM_READ | VM_MEM_WRITE | VM_MEM_READONLY_ROM) != VM_MEM_READ | VM_MEM_WRITE {
        return Err(HalError::InvalidArg);
    }
    Ok(true)
}

/// Size and alignment of virtio-gpu's host-visible PCI BAR.
pub const SHARED_FRAME_BAR_SIZE: u64 = 1 << 32;

/// Complete high PCI window, beyond RAM and with at least one aligned BAR.
pub fn shared_frame_aperture(ram_end: u64, phys_bits: u32) -> Option<core::ops::Range<u64>> {
    let limit = 1u64.checked_shl(phys_bits)?;
    let start = ram_end.max(2 * SHARED_FRAME_BAR_SIZE).checked_next_multiple_of(SHARED_FRAME_BAR_SIZE)?;
    (limit.saturating_sub(start) >= SHARED_FRAME_BAR_SIZE).then_some(start..limit)
}

/// x86 uses four-level nested paging and pins the BAR at the first slot.
/// The guest PCI allocator and kernel import controls must agree on this range.
pub fn shared_frame_bar(ram_end: u64, phys_bits: u32) -> Option<core::ops::Range<u64>> {
    if !(32..=52).contains(&phys_bits) { return None; }
    let start = shared_frame_aperture(ram_end, phys_bits.min(48))?.start;
    Some(start..start + SHARED_FRAME_BAR_SIZE)
}

// ---------------------------------------------------------------------------------------------
// AMD-V SVM VMCB Layout (AMD APM Vol 2 Appendix B)
// ---------------------------------------------------------------------------------------------

pub const SVM_INTERCEPT_INTR: u32 = 1 << 0;
pub const SVM_INTERCEPT_NMI: u32 = 1 << 1;
pub const SVM_INTERCEPT_SMI: u32 = 1 << 2;
pub const SVM_INTERCEPT_INIT: u32 = 1 << 3;
pub const SVM_INTERCEPT_VINTR: u32 = 1 << 4;
pub const SVM_INTERCEPT_CPUID: u32 = 1 << 18;
pub const SVM_INTERCEPT_HLT: u32 = 1 << 24;
pub const SVM_INTERCEPT_IOIO_PROT: u32 = 1 << 27;
pub const SVM_INTERCEPT_MSR_PROT: u32 = 1 << 28;
pub const SVM_INTERCEPT_SHUTDOWN: u32 = 1 << 31;

pub const SVM_INTERCEPT2_VMRUN: u32 = 1 << 0;
pub const SVM_INTERCEPT2_VMMCALL: u32 = 1 << 1;
pub const SVM_INTERCEPT2_VMLOAD: u32 = 1 << 2;
pub const SVM_INTERCEPT2_VMSAVE: u32 = 1 << 3;
pub const SVM_INTERCEPT2_STGI: u32 = 1 << 4;
pub const SVM_INTERCEPT2_CLGI: u32 = 1 << 5;
pub const SVM_INTERCEPT2_SKINIT: u32 = 1 << 6;

pub const SVM_V_TPR_MASK: u64 = 0xFF;
pub const SVM_V_IRQ_BIT: u64 = 1 << 8;
pub const SVM_V_IGN_TPR_BIT: u64 = 1 << 20;
pub const SVM_V_INTR_MASKING_BIT: u64 = 1 << 24;
pub const SVM_V_INTR_VECTOR_SHIFT: u32 = 32;

pub const SVM_TLB_CTRL_NONE: u8 = 0;
pub const SVM_TLB_CTRL_FLUSH_ALL: u8 = 1;
pub const SVM_TLB_CTRL_FLUSH_ASID: u8 = 3;
pub const SVM_TLB_CTRL_FLUSH_ASID_NON_GLOBAL: u8 = 7;

pub const SVM_EXIT_INTR: u64 = 0x60;
pub const SVM_EXIT_NMI: u64 = 0x61;
pub const SVM_EXIT_SMI: u64 = 0x62;
pub const SVM_EXIT_INIT: u64 = 0x63;
pub const SVM_EXIT_VINTR: u64 = 0x64;
pub const SVM_EXIT_CPUID: u64 = 0x72;
pub const SVM_EXIT_HLT: u64 = 0x78;
pub const SVM_EXIT_IOIO: u64 = 0x7B;
pub const SVM_EXIT_MSR: u64 = 0x7C;
pub const SVM_EXIT_SHUTDOWN: u64 = 0x7F;
pub const SVM_EXIT_VMRUN: u64 = 0x80;
pub const SVM_EXIT_VMMCALL: u64 = 0x81;
pub const SVM_EXIT_NPF: u64 = 0x400;
pub const SVM_EXIT_INVALID: u64 = u64::MAX;

/// Default guest PAT matching Linux / reset x86_64 PAT (`WB, WT, UC-, UC`).
pub const GUEST_DEFAULT_PAT: u64 = 0x0007_0406_0007_0406;
/// Default guest APIC base (`0xFEE0_0000` | BSP | APIC global enable).
pub const GUEST_DEFAULT_APIC_BASE: u64 = 0xFEE0_0900;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VmcbSeg {
    pub selector: u16,
    pub attrib: u16,
    pub limit: u32,
    pub base: u64,
}
const _: () = assert!(core::mem::size_of::<VmcbSeg>() == 16);

impl From<VcpuSegment> for VmcbSeg {
    fn from(s: VcpuSegment) -> Self {
        Self { selector: s.selector, attrib: s.attrib, limit: s.limit, base: s.base }
    }
}

impl From<VmcbSeg> for VcpuSegment {
    fn from(s: VmcbSeg) -> Self {
        Self { base: s.base, limit: s.limit, selector: s.selector, attrib: s.attrib }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VmcbControlArea {
    pub intercept_cr_rw: u32,      // 0x000
    pub intercept_dr_rw: u32,      // 0x004
    pub intercept_exceptions: u32, // 0x008
    pub intercept_misc1: u32,      // 0x00C
    pub intercept_misc2: u32,      // 0x010
    pub intercept_misc3: u32,      // 0x014
    pub _reserved0: [u8; 0x24],    // 0x018..0x03C
    pub pause_filter_thresh: u16,  // 0x03C
    pub pause_filter_count: u16,   // 0x03E
    pub iopm_base_pa: u64,         // 0x040
    pub msrpm_base_pa: u64,        // 0x048
    pub tsc_offset: i64,           // 0x050
    pub guest_asid: u32,           // 0x058
    pub tlb_control: u8,           // 0x05C
    pub _reserved1: [u8; 3],       // 0x05D..0x060
    pub v_intr_ctrl: u64,          // 0x060 (v_tpr, v_irq, v_intr_prio, v_ign_tpr, v_intr_masking, v_intr_vector)
    pub interrupt_shadow: u64,     // 0x068
    pub exit_code: u64,            // 0x070
    pub exit_info1: u64,           // 0x078
    pub exit_info2: u64,           // 0x080
    pub exit_int_info: u64,        // 0x088
    pub np_enable: u64,            // 0x090
    pub avic_apic_bar: u64,        // 0x098
    pub ghcb_pa: u64,              // 0x0A0
    pub event_inj: u64,            // 0x0A8
    pub n_cr3: u64,                // 0x0B0
    pub lbr_virt_enable: u64,      // 0x0B8
    pub vmcb_clean: u32,           // 0x0C0
    pub _reserved2: u32,           // 0x0C4
    pub nrip: u64,                 // 0x0C8
    pub guest_ins_len: u8,         // 0x0D0
    pub guest_ins_bytes: [u8; 15], // 0x0D1..0x0E0
    pub _reserved3: [u8; 0x320],   // 0x0E0..0x400
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct VmcbSaveArea {
    pub es: VmcbSeg,             // 0x400
    pub cs: VmcbSeg,             // 0x410
    pub ss: VmcbSeg,             // 0x420
    pub ds: VmcbSeg,             // 0x430
    pub fs: VmcbSeg,             // 0x440
    pub gs: VmcbSeg,             // 0x450
    pub gdtr: VmcbSeg,           // 0x460
    pub ldtr: VmcbSeg,           // 0x470
    pub idtr: VmcbSeg,           // 0x480
    pub tr: VmcbSeg,             // 0x490
    pub _reserved0: [u8; 0x2B],  // 0x4A0..0x4CB
    pub cpl: u8,                 // 0x4CB
    pub _reserved1: u32,         // 0x4CC..0x4D0
    pub efer: u64,               // 0x4D0
    pub _reserved2: [u8; 0x70],  // 0x4D8..0x548
    pub cr4: u64,                // 0x548
    pub cr3: u64,                // 0x550
    pub cr0: u64,                // 0x558
    pub dr7: u64,                // 0x560
    pub dr6: u64,                // 0x568
    pub rflags: u64,             // 0x570
    pub rip: u64,                // 0x578
    pub _reserved3: [u8; 0x58],  // 0x580..0x5D8
    pub rsp: u64,                // 0x5D8
    pub _reserved4: [u8; 0x18],  // 0x5E0..0x5F8
    pub rax: u64,                // 0x5F8
    pub star: u64,               // 0x600
    pub lstar: u64,              // 0x608
    pub cstar: u64,              // 0x610
    pub sfmask: u64,             // 0x618
    pub kernel_gs_base: u64,     // 0x620
    pub sysenter_cs: u64,        // 0x628
    pub sysenter_esp: u64,       // 0x630
    pub sysenter_eip: u64,       // 0x638
    pub cr2: u64,                // 0x640
    pub _reserved5: [u8; 0x20],  // 0x648..0x668
    pub g_pat: u64,              // 0x668
    pub dbgctl: u64,             // 0x670
    pub br_from: u64,            // 0x678
    pub br_to: u64,              // 0x680
    pub last_excp_from: u64,     // 0x688
    pub last_excp_to: u64,       // 0x690
    pub _reserved6: [u8; 0x968], // 0x698..0x1000
}

#[repr(C, align(4096))]
#[derive(Clone, Copy)]
pub struct Vmcb {
    pub ctrl: VmcbControlArea,
    pub save: VmcbSaveArea,
}

// VMCB clean bits (AMD APM Vol 2, 15.15 "VMCB State Caching"): a set bit lets VMRUN take that
// group of fields from the core's cache instead of from memory.
/// Intercept vectors, TSC offset and pause filter.
pub const SVM_CLEAN_INTERCEPTS: u32 = 1 << 0;
/// The addresses of the I/O and MSR permission maps.
pub const SVM_CLEAN_PERMISSION_MAPS: u32 = 1 << 1;
pub const SVM_CLEAN_ASID: u32 = 1 << 2;
/// Virtual interrupt control, V_TPR included.
pub const SVM_CLEAN_VINTR: u32 = 1 << 3;
/// Nested CR3 and the guest PAT.
pub const SVM_CLEAN_NESTED_PAGING: u32 = 1 << 4;
/// CR0, CR3, CR4 and EFER.
pub const SVM_CLEAN_CONTROL_REGS: u32 = 1 << 5;
/// DR6 and DR7.
pub const SVM_CLEAN_DEBUG_REGS: u32 = 1 << 6;
/// GDTR and IDTR.
pub const SVM_CLEAN_TABLES: u32 = 1 << 7;
/// CS, DS, SS, ES and the CPL.
pub const SVM_CLEAN_SEGMENTS: u32 = 1 << 8;
pub const SVM_CLEAN_CR2: u32 = 1 << 9;
/// Every group above. LBR, AVIC and CET state (bits 10 to 12) is unused and never called clean.
pub const SVM_CLEAN_ALL: u32 = (1 << 10) - 1;
/// What VMRUN always reads: RIP, RSP, RAX, RFLAGS, the interrupt shadow, event injection and TLB
/// control. FS, GS, TR, LDTR and the syscall MSRs go through VMLOAD, which caches nothing either.
pub const SVM_CLEAN_NOT_CACHED: u32 = 0;

/// The groups of one VMCB that the core it last ran on may still have cached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VmcbCache {
    core: u32,
    clean: u32,
}

impl VmcbCache {
    /// Cached nowhere: a new VMCB, or one whose page may have been another's.
    pub const EMPTY: Self = Self { core: u32::MAX, clean: 0 };

    /// The host wrote fields of `groups`.
    pub fn wrote(&mut self, groups: u32) {
        self.clean &= !groups;
    }

    /// The clean bits for a VMRUN on `core`. Another core may hold an older copy of this VMCB, so
    /// a move makes every group dirty, also a move back.
    pub fn enter(&mut self, core: u32) -> u32 {
        if self.core != core {
            *self = Self { core, clean: 0 };
        }
        self.clean
    }

    /// The guest left: its state is in the cache and the VMCB alike, unless VMRUN refused it.
    pub fn exited(&mut self, ran: bool) {
        self.clean = if ran { SVM_CLEAN_ALL } else { 0 };
    }
}

impl Vmcb {
    /// The clean-bit groups in which `self` differs from `old`.
    pub fn changed_groups(&self, old: &Self) -> u32 {
        let (c, oc, s, os) = (&self.ctrl, &old.ctrl, &self.save, &old.save);
        let intercepts = |c: &VmcbControlArea| (
            [c.intercept_cr_rw, c.intercept_dr_rw, c.intercept_exceptions, c.intercept_misc1, c.intercept_misc2, c.intercept_misc3],
            c.tsc_offset, c.pause_filter_thresh, c.pause_filter_count,
        );
        [
            (SVM_CLEAN_INTERCEPTS, intercepts(c) != intercepts(oc)),
            (SVM_CLEAN_PERMISSION_MAPS, (c.iopm_base_pa, c.msrpm_base_pa) != (oc.iopm_base_pa, oc.msrpm_base_pa)),
            (SVM_CLEAN_ASID, c.guest_asid != oc.guest_asid),
            (SVM_CLEAN_VINTR, c.v_intr_ctrl != oc.v_intr_ctrl),
            (SVM_CLEAN_NESTED_PAGING, (c.np_enable, c.n_cr3, s.g_pat) != (oc.np_enable, oc.n_cr3, os.g_pat)),
            (SVM_CLEAN_CONTROL_REGS, (s.cr0, s.cr3, s.cr4, s.efer) != (os.cr0, os.cr3, os.cr4, os.efer)),
            (SVM_CLEAN_DEBUG_REGS, (s.dr6, s.dr7) != (os.dr6, os.dr7)),
            (SVM_CLEAN_TABLES, (s.gdtr, s.idtr) != (os.gdtr, os.idtr)),
            (SVM_CLEAN_SEGMENTS, (s.cs, s.ds, s.ss, s.es, s.cpl) != (os.cs, os.ds, os.ss, os.es, os.cpl)),
            (SVM_CLEAN_CR2, s.cr2 != os.cr2),
        ].iter().filter(|(_, changed)| *changed).fold(0, |groups, (group, _)| groups | group)
    }
}

/// The layout of a `VcpuXstate`, named by the first byte after `pending_len` (the others stay 0).
/// 0 is an FXSAVE image, all a guest has: it runs with `XCR0` = x87 and SSE. Every record written
/// so far says 0; one that carries more takes a new number and is refused by whoever lacks it.
pub const XSTATE_FORMAT_FXSAVE: u8 = 0;

pub fn xstate_format_known(state: &VcpuXstate) -> bool {
    state._pad == [XSTATE_FORMAT_FXSAVE, 0, 0, 0, 0, 0]
}

const _: () = {
    use core::mem::{offset_of, size_of};
    assert!(size_of::<VmcbControlArea>() == 0x400);
    assert!(size_of::<VmcbSaveArea>() == 0xC00);
    assert!(size_of::<Vmcb>() == 4096);
    assert!(offset_of!(Vmcb, ctrl) == 0x000);
    assert!(offset_of!(Vmcb, save) == 0x400);
    assert!(offset_of!(VmcbControlArea, intercept_cr_rw) == 0x000);
    assert!(offset_of!(VmcbControlArea, intercept_misc1) == 0x00C);
    assert!(offset_of!(VmcbControlArea, intercept_misc2) == 0x010);
    assert!(offset_of!(VmcbControlArea, iopm_base_pa) == 0x040);
    assert!(offset_of!(VmcbControlArea, msrpm_base_pa) == 0x048);
    assert!(offset_of!(VmcbControlArea, tsc_offset) == 0x050);
    assert!(offset_of!(VmcbControlArea, guest_asid) == 0x058);
    assert!(offset_of!(VmcbControlArea, tlb_control) == 0x05C);
    assert!(offset_of!(VmcbControlArea, v_intr_ctrl) == 0x060);
    assert!(offset_of!(VmcbControlArea, interrupt_shadow) == 0x068);
    assert!(offset_of!(VmcbControlArea, exit_code) == 0x070);
    assert!(offset_of!(VmcbControlArea, exit_info1) == 0x078);
    assert!(offset_of!(VmcbControlArea, exit_info2) == 0x080);
    assert!(offset_of!(VmcbControlArea, exit_int_info) == 0x088);
    assert!(offset_of!(VmcbControlArea, np_enable) == 0x090);
    assert!(offset_of!(VmcbControlArea, event_inj) == 0x0A8);
    assert!(offset_of!(VmcbControlArea, n_cr3) == 0x0B0);
    assert!(offset_of!(VmcbControlArea, vmcb_clean) == 0x0C0);
    assert!(offset_of!(VmcbControlArea, nrip) == 0x0C8);
    assert!(offset_of!(VmcbControlArea, guest_ins_len) == 0x0D0);
    assert!(offset_of!(VmcbControlArea, guest_ins_bytes) == 0x0D1);
    assert!(0x400 + offset_of!(VmcbSaveArea, es) == 0x400);
    assert!(0x400 + offset_of!(VmcbSaveArea, cs) == 0x410);
    assert!(0x400 + offset_of!(VmcbSaveArea, tr) == 0x490);
    assert!(0x400 + offset_of!(VmcbSaveArea, cpl) == 0x4CB);
    assert!(0x400 + offset_of!(VmcbSaveArea, efer) == 0x4D0);
    assert!(0x400 + offset_of!(VmcbSaveArea, cr4) == 0x548);
    assert!(0x400 + offset_of!(VmcbSaveArea, cr3) == 0x550);
    assert!(0x400 + offset_of!(VmcbSaveArea, cr0) == 0x558);
    assert!(0x400 + offset_of!(VmcbSaveArea, dr7) == 0x560);
    assert!(0x400 + offset_of!(VmcbSaveArea, dr6) == 0x568);
    assert!(0x400 + offset_of!(VmcbSaveArea, rflags) == 0x570);
    assert!(0x400 + offset_of!(VmcbSaveArea, rip) == 0x578);
    assert!(0x400 + offset_of!(VmcbSaveArea, rsp) == 0x5D8);
    assert!(0x400 + offset_of!(VmcbSaveArea, rax) == 0x5F8);
    assert!(0x400 + offset_of!(VmcbSaveArea, star) == 0x600);
    assert!(0x400 + offset_of!(VmcbSaveArea, cr2) == 0x640);
    assert!(0x400 + offset_of!(VmcbSaveArea, g_pat) == 0x668);
};

// ---------------------------------------------------------------------------------------------
// Intel VT-x VMCS Field Encodings & Controls (Intel SDM Vol 3B Appendix B)
// ---------------------------------------------------------------------------------------------

pub mod vmcs {
    // 16-bit Control
    pub const VPID: u64 = 0x0000;

    // 16-bit Guest-State
    pub const GUEST_ES_SEL: u64 = 0x0800;
    pub const GUEST_CS_SEL: u64 = 0x0802;
    pub const GUEST_SS_SEL: u64 = 0x0804;
    pub const GUEST_DS_SEL: u64 = 0x0806;
    pub const GUEST_FS_SEL: u64 = 0x0808;
    pub const GUEST_GS_SEL: u64 = 0x080A;
    pub const GUEST_LDTR_SEL: u64 = 0x080C;
    pub const GUEST_TR_SEL: u64 = 0x080E;

    // 16-bit Host-State
    pub const HOST_ES_SEL: u64 = 0x0C00;
    pub const HOST_CS_SEL: u64 = 0x0C02;
    pub const HOST_SS_SEL: u64 = 0x0C04;
    pub const HOST_DS_SEL: u64 = 0x0C06;
    pub const HOST_FS_SEL: u64 = 0x0C08;
    pub const HOST_GS_SEL: u64 = 0x0C0A;
    pub const HOST_TR_SEL: u64 = 0x0C0C;

    // 64-bit Control
    pub const IO_BITMAP_A: u64 = 0x2000;
    pub const IO_BITMAP_B: u64 = 0x2002;
    pub const MSR_BITMAP: u64 = 0x2004;
    pub const TSC_OFFSET: u64 = 0x2010;
    pub const EPT_POINTER: u64 = 0x201A;

    // 64-bit Read-Only Data
    pub const GUEST_PHYSICAL_ADDR: u64 = 0x2400;

    // 64-bit Guest-State
    pub const VMCS_LINK_PTR: u64 = 0x2800;
    pub const GUEST_IA32_DEBUGCTL: u64 = 0x2802;
    pub const GUEST_IA32_PAT: u64 = 0x2804;
    pub const GUEST_IA32_EFER: u64 = 0x2806;

    // 64-bit Host-State
    pub const HOST_IA32_PAT: u64 = 0x2C00;
    pub const HOST_IA32_EFER: u64 = 0x2C02;

    // 32-bit Control
    pub const PIN_BASED_CTLS: u64 = 0x4000;
    pub const PROC_BASED_CTLS: u64 = 0x4002;
    pub const EXCEPTION_BITMAP: u64 = 0x4004;
    pub const PF_ERROR_MASK: u64 = 0x4006;
    pub const PF_ERROR_MATCH: u64 = 0x4008;
    pub const CR3_TARGET_COUNT: u64 = 0x400A;
    pub const VM_EXIT_CTLS: u64 = 0x400C;
    pub const VM_EXIT_MSR_STORE_COUNT: u64 = 0x400E;
    pub const VM_EXIT_MSR_LOAD_COUNT: u64 = 0x4010;
    pub const VM_ENTRY_CTLS: u64 = 0x4012;
    pub const VM_ENTRY_MSR_LOAD_COUNT: u64 = 0x4014;
    pub const VM_ENTRY_INTR_INFO: u64 = 0x4016;
    pub const VM_ENTRY_EXCEPTION_ERR: u64 = 0x4018;
    pub const VM_ENTRY_INSN_LEN: u64 = 0x401A;
    pub const PROC_BASED_CTLS2: u64 = 0x401E;

    // 32-bit Read-Only Data
    pub const VM_INSTR_ERROR: u64 = 0x4400;
    pub const EXIT_REASON: u64 = 0x4402;
    pub const EXIT_INTR_INFO: u64 = 0x4404;
    pub const EXIT_INTR_ERR: u64 = 0x4406;
    pub const IDT_VECTORING_INFO: u64 = 0x4408;
    pub const IDT_VECTORING_ERR: u64 = 0x440A;
    pub const EXIT_INSN_LEN: u64 = 0x440C;
    pub const EXIT_INSN_INFO: u64 = 0x440E;

    // 32-bit Guest-State
    pub const GUEST_ES_LIMIT: u64 = 0x4800;
    pub const GUEST_CS_LIMIT: u64 = 0x4802;
    pub const GUEST_SS_LIMIT: u64 = 0x4804;
    pub const GUEST_DS_LIMIT: u64 = 0x4806;
    pub const GUEST_FS_LIMIT: u64 = 0x4808;
    pub const GUEST_GS_LIMIT: u64 = 0x480A;
    pub const GUEST_LDTR_LIMIT: u64 = 0x480C;
    pub const GUEST_TR_LIMIT: u64 = 0x480E;
    pub const GUEST_GDTR_LIMIT: u64 = 0x4810;
    pub const GUEST_IDTR_LIMIT: u64 = 0x4812;
    pub const GUEST_ES_AR: u64 = 0x4814;
    pub const GUEST_CS_AR: u64 = 0x4816;
    pub const GUEST_SS_AR: u64 = 0x4818;
    pub const GUEST_DS_AR: u64 = 0x481A;
    pub const GUEST_FS_AR: u64 = 0x481C;
    pub const GUEST_GS_AR: u64 = 0x481E;
    pub const GUEST_LDTR_AR: u64 = 0x4820;
    pub const GUEST_TR_AR: u64 = 0x4822;
    pub const GUEST_INTERRUPTIBILITY: u64 = 0x4824;
    pub const GUEST_ACTIVITY_STATE: u64 = 0x4826;
    pub const GUEST_SYSENTER_CS: u64 = 0x482A;

    // 32-bit Host-State
    pub const HOST_SYSENTER_CS: u64 = 0x4C00;

    // Natural-Width Control
    pub const CR0_GUEST_HOST_MASK: u64 = 0x6000;
    pub const CR4_GUEST_HOST_MASK: u64 = 0x6002;
    pub const CR0_READ_SHADOW: u64 = 0x6004;
    pub const CR4_READ_SHADOW: u64 = 0x6006;

    // Natural-Width Read-Only Data
    pub const EXIT_QUALIFICATION: u64 = 0x6400;
    pub const GUEST_LINEAR_ADDR: u64 = 0x640A;

    // Natural-Width Guest-State
    pub const GUEST_CR0: u64 = 0x6800;
    pub const GUEST_CR3: u64 = 0x6802;
    pub const GUEST_CR4: u64 = 0x6804;
    pub const GUEST_ES_BASE: u64 = 0x6806;
    pub const GUEST_CS_BASE: u64 = 0x6808;
    pub const GUEST_SS_BASE: u64 = 0x680A;
    pub const GUEST_DS_BASE: u64 = 0x680C;
    pub const GUEST_FS_BASE: u64 = 0x680E;
    pub const GUEST_GS_BASE: u64 = 0x6810;
    pub const GUEST_LDTR_BASE: u64 = 0x6812;
    pub const GUEST_TR_BASE: u64 = 0x6814;
    pub const GUEST_GDTR_BASE: u64 = 0x6816;
    pub const GUEST_IDTR_BASE: u64 = 0x6818;
    pub const GUEST_DR7: u64 = 0x681A;
    pub const GUEST_RSP: u64 = 0x681C;
    pub const GUEST_RIP: u64 = 0x681E;
    pub const GUEST_RFLAGS: u64 = 0x6820;
    pub const GUEST_PENDING_DBG_EXCEPTIONS: u64 = 0x6822;
    pub const GUEST_SYSENTER_ESP: u64 = 0x6824;
    pub const GUEST_SYSENTER_EIP: u64 = 0x6826;

    // Natural-Width Host-State
    pub const HOST_CR0: u64 = 0x6C00;
    pub const HOST_CR3: u64 = 0x6C02;
    pub const HOST_CR4: u64 = 0x6C04;
    pub const HOST_FS_BASE: u64 = 0x6C06;
    pub const HOST_GS_BASE: u64 = 0x6C08;
    pub const HOST_TR_BASE: u64 = 0x6C0A;
    pub const HOST_GDTR_BASE: u64 = 0x6C0C;
    pub const HOST_IDTR_BASE: u64 = 0x6C0E;
    pub const HOST_SYSENTER_ESP: u64 = 0x6C10;
    pub const HOST_SYSENTER_EIP: u64 = 0x6C12;
    pub const HOST_RSP: u64 = 0x6C14;
    pub const HOST_RIP: u64 = 0x6C16;

    // Control bits
    pub const PIN_EXT_INT_EXITING: u32 = 1 << 0;
    pub const PIN_NMI_EXITING: u32 = 1 << 3;

    pub const PROC_INTERRUPT_WINDOW_EXITING: u32 = 1 << 2;
    pub const PROC_HLT_EXITING: u32 = 1 << 7;
    pub const PROC_UNCONDITIONAL_IO_EXITING: u32 = 1 << 24;
    pub const PROC_USE_MSR_BITMAPS: u32 = 1 << 28;
    pub const PROC_ACTIVATE_SECONDARY_CTLS: u32 = 1 << 31;

    pub const PROC2_ENABLE_EPT: u32 = 1 << 1;
    pub const PROC2_ENABLE_RDTSCP: u32 = 1 << 3;
    pub const PROC2_ENABLE_VPID: u32 = 1 << 5;
    pub const PROC2_UNRESTRICTED_GUEST: u32 = 1 << 7;

    pub const EXIT_HOST_ADDR_SPACE_SIZE: u32 = 1 << 9;
    pub const EXIT_SAVE_IA32_PAT: u32 = 1 << 18;
    pub const EXIT_LOAD_IA32_PAT: u32 = 1 << 19;
    pub const EXIT_SAVE_IA32_EFER: u32 = 1 << 20;
    pub const EXIT_LOAD_IA32_EFER: u32 = 1 << 21;

    pub const ENTRY_IA32E_MODE_GUEST: u32 = 1 << 9;
    pub const ENTRY_LOAD_IA32_PAT: u32 = 1 << 14;
    pub const ENTRY_LOAD_IA32_EFER: u32 = 1 << 15;

    // Basic VM-Exit reasons
    pub const EXIT_REASON_EXTERNAL_INTERRUPT: u32 = 1;
    pub const EXIT_REASON_TRIPLE_FAULT: u32 = 2;
    pub const EXIT_REASON_INTERRUPT_WINDOW: u32 = 7;
    pub const EXIT_REASON_CPUID: u32 = 10;
    pub const EXIT_REASON_HLT: u32 = 12;
    pub const EXIT_REASON_VMCALL: u32 = 18;
    pub const EXIT_REASON_CR_ACCESS: u32 = 28;
    pub const EXIT_REASON_IO_INSTRUCTION: u32 = 30;
    pub const EXIT_REASON_MSR_READ: u32 = 31;
    pub const EXIT_REASON_MSR_WRITE: u32 = 32;
    pub const EXIT_REASON_INVALID_GUEST_STATE: u32 = 33;
    pub const EXIT_REASON_EPT_VIOLATION: u32 = 48;
    pub const EXIT_REASON_EPT_MISCONFIG: u32 = 49;
}

// ---------------------------------------------------------------------------------------------
// 4-Level Nested Page Tables (AMD NPT & Intel EPT)
// ---------------------------------------------------------------------------------------------

pub const EPT_READ: u64 = 1 << 0;
pub const EPT_WRITE: u64 = 1 << 1;
pub const EPT_EXEC: u64 = 1 << 2;
pub const EPT_MT_WB: u64 = 6 << 3;
pub const EPT_IPAT: u64 = 1 << 6;
pub const EPT_HUGE: u64 = 1 << 7;
pub const EPT_PRESENT_MASK: u64 = EPT_READ | EPT_WRITE | EPT_EXEC;

// AMD APM Vol. 2, long-mode leaf formats (5-21, 5-25) and Intel SDM Vol. 3C,
// EPT leaf formats (29-5, 29-7) leave bits 52 and 53 available to software.
/// The nested tree does not own this frame. Read-only leaves borrow from a
/// template, writable leaves refer to shared pins or assigned MMIO.
pub const NPT_EPT_SHARED: u64 = 1 << 52;
/// A read-only template page was immutable even before sharing (e.g. ROM).
/// The otherwise unused writable + shared + readonly encoding denotes MMIO.
pub const NPT_EPT_READONLY: u64 = 1 << 53;
/// A 2 MiB leaf of untouched demand RAM whose 4 KiB pages may execute. The leaf itself may not:
/// splitting a live huge page that is in an instruction TLB raises a machine check on older Intel
/// cores (iTLB multihit). `split_2m` turns the bit into the right to execute.
pub const NPT_EPT_EXEC_4K: u64 = 1 << 54;
const _: () = assert!((NPT_EPT_SHARED | NPT_EPT_READONLY | NPT_EPT_EXEC_4K) & (PTE_ADDR_MASK | PTE_NX) == 0);
const _: () = assert!(PTE_WRITABLE == EPT_WRITE && PTE_HUGE == EPT_HUGE);

const fn is_external_frame(flags: u64) -> bool {
    flags & (NPT_EPT_SHARED | PTE_WRITABLE) == (NPT_EPT_SHARED | PTE_WRITABLE)
}

pub const fn is_shared_frame(flags: u64) -> bool {
    is_external_frame(flags) && flags & NPT_EPT_READONLY == 0
}

pub const fn is_mmio_frame(flags: u64) -> bool {
    is_external_frame(flags) && flags & NPT_EPT_READONLY != 0
}

/// Where `discard_private` keeps a leaf's present bits: 54..=56, ignored by hardware in an entry
/// that is not present.
const WITHDRAWN_SHIFT: u32 = 54;
const SIZE_4K: u64 = 1 << 12;
const SIZE_2M: u64 = 1 << 21;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NestedPtFormat {
    /// AMD Nested Page Tables: x86_64 4-level PTEs with bit 2 (`USER`) ALWAYS set.
    AmdNpt,
    /// Intel Extended Page Tables: non-leaf `R|W|X`, leaf `R/W/X | MT=WB (6<<3) | IPAT (1<<6)`.
    IntelEpt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NestedPerms {
    pub read: bool,
    pub write: bool,
    pub exec: bool,
}

impl NestedPerms {
    pub const RWX: Self = Self { read: true, write: true, exec: true };
    pub const RX: Self = Self { read: true, write: false, exec: true };
    pub const RW: Self = Self { read: true, write: true, exec: false };
    pub const RO: Self = Self { read: true, write: false, exec: false };

    /// Converts `vm_map_mem` flags into guest NPT/EPT permissions.
    /// `VM_MEM_READONLY_ROM` always clears guest write permission.
    pub const fn from_vm_mem_flags(flags: u32) -> Result<Self, HalError> {
        if flags & !VM_MEM_VALID_MASK != 0 {
            return Err(HalError::InvalidArg);
        }
        let read = flags & VM_MEM_READ != 0;
        let write = (flags & VM_MEM_WRITE != 0) && (flags & VM_MEM_READONLY_ROM == 0);
        let exec = flags & VM_MEM_EXEC != 0;
        if !read && !write && !exec {
            return Err(HalError::InvalidArg);
        }
        if write && !read {
            return Err(HalError::InvalidArg);
        }
        Ok(Self { read, write, exec })
    }
}

const fn pt_index(gpa: u64, level: usize) -> usize {
    ((gpa >> (12 + 9 * level)) & 0x1FF) as usize
}

/// 4-level guest-physical to host-physical page table supporting both AMD NPT and Intel EPT.
pub struct NestedPageTable {
    root_pa: PhysAddr,
    format: NestedPtFormat,
    phys_addr_bits: u32,
}

impl NestedPageTable {
    /// Allocates a fresh, zeroed 4-level root table (PML4 / EPT PML4).
    pub fn new<M: PageTableMem>(mem: &mut M, format: NestedPtFormat, phys_addr_bits: u32) -> Result<Self, HalError> {
        if !(32..=52).contains(&phys_addr_bits) {
            return Err(HalError::InvalidArg);
        }
        let root_pa = mem.alloc_zeroed_pt_frame().ok_or(HalError::OutOfMemory)?;
        Ok(Self { root_pa, format, phys_addr_bits })
    }

    pub const fn from_raw(root_pa: PhysAddr, format: NestedPtFormat, phys_addr_bits: u32) -> Self {
        Self { root_pa, format, phys_addr_bits }
    }

    pub const fn root_pa(&self) -> PhysAddr {
        self.root_pa
    }

    pub const fn format(&self) -> NestedPtFormat {
        self.format
    }

    pub const fn phys_addr_bits(&self) -> u32 {
        self.phys_addr_bits
    }

    /// AMD VMCB `n_cr3` value.
    pub const fn ncr3(&self) -> u64 {
        self.root_pa.0 & !0xFFF
    }

    /// Intel VMCS `EPT_POINTER`: 4-level page walk (`3 << 3`) + WB page-walk cache (`6`).
    pub const fn eptp(&self) -> u64 {
        (self.root_pa.0 & !0xFFF) | (3 << 3) | 6
    }

    const fn max_gpa(&self) -> u64 {
        // 4-level NPT/EPT covers at most 48 bits of GPA (512 * 512 * 512 * 512 * 4 KiB).
        let bits = if self.phys_addr_bits < 48 { self.phys_addr_bits } else { 48 };
        1u64 << bits
    }

    const fn non_leaf_bits(&self) -> u64 {
        match self.format {
            // AMD APM Vol 2 §15.25.5: all guest accesses are user-mode in NPT -> PTE_USER MUST be set.
            NestedPtFormat::AmdNpt => PTE_PRESENT | PTE_WRITABLE | PTE_USER,
            NestedPtFormat::IntelEpt => EPT_READ | EPT_WRITE | EPT_EXEC,
        }
    }

    fn encode_leaf(&self, perms: NestedPerms, huge_2m: bool) -> Result<u64, HalError> {
        match self.format {
            NestedPtFormat::AmdNpt => {
                if !perms.read {
                    return Err(HalError::InvalidArg);
                }
                let mut e = PTE_PRESENT | PTE_USER;
                if perms.write {
                    e |= PTE_WRITABLE;
                }
                if !perms.exec {
                    e |= PTE_NX;
                }
                if huge_2m {
                    e |= PTE_HUGE;
                }
                Ok(e)
            }
            NestedPtFormat::IntelEpt => {
                if (!perms.read && !perms.write && !perms.exec) || (perms.write && !perms.read) {
                    return Err(HalError::InvalidArg);
                }
                let mut e = EPT_MT_WB | EPT_IPAT;
                if perms.read {
                    e |= EPT_READ;
                }
                if perms.write {
                    e |= EPT_WRITE;
                }
                if perms.exec {
                    e |= EPT_EXEC;
                }
                if huge_2m {
                    e |= EPT_HUGE;
                }
                Ok(e)
            }
        }
    }

    const fn entry_present(&self, entry: u64) -> bool {
        match self.format {
            NestedPtFormat::AmdNpt => entry & PTE_PRESENT != 0,
            NestedPtFormat::IntelEpt => entry & EPT_PRESENT_MASK != 0,
        }
    }

    const fn entry_huge(&self, entry: u64) -> bool {
        match self.format {
            NestedPtFormat::AmdNpt => entry & PTE_HUGE != 0,
            NestedPtFormat::IntelEpt => entry & EPT_HUGE != 0,
        }
    }

    /// Maps one 4 KiB guest physical page `gpa -> hpa`. O(4) table walk.
    ///
    /// # Safety
    /// `mem` must own the page-table frames referenced by `self.root_pa`.
    #[allow(unsafe_code)]
    pub unsafe fn map_4k<M: PageTableMem>(&mut self, mem: &mut M, gpa: u64, hpa: PhysAddr, perms: NestedPerms) -> Result<(), HalError> {
        self.map_leaf(mem, gpa, hpa, self.encode_leaf(perms, false)?, |_| Ok(()))
    }

    /// Publish an absent WB, RW, non-executable leaf. Build every missing
    /// table privately, then publish the whole branch with one release CAS.
    /// A guest walking another part of the tree need not exit on each import.
    ///
    /// # Safety
    /// Keep all published tables and frames alive. The caller must own the
    /// pin exclusively and serialize imports with revocation and teardown.
    #[allow(unsafe_code)]
    pub unsafe fn import_shared_frame<M: AtomicPageTableMem>(&self, mem: &mut M, gpa: u64, hpa: PhysAddr) -> Result<(), HalError> {
        if self.root_pa.0 == 0 || gpa >= self.max_gpa() || gpa % SIZE_4K != 0 || hpa.0 == 0
            || hpa.0 & !PTE_ADDR_MASK != 0 || hpa.0 >= 1u64.checked_shl(self.phys_addr_bits).ok_or(HalError::InvalidArg)? {
            return Err(HalError::InvalidArg);
        }
        let leaf = hpa.0 | self.encode_leaf(NestedPerms::RW, false)? | NPT_EPT_SHARED;
        let mut table = self.root_pa;
        let mut level = 3;
        while level > 0 {
            // SAFETY: the live branch is stable and all walkers use atomic slots.
            let entry = unsafe { mem.table_atomic(table) }[pt_index(gpa, level)].load(Ordering::Acquire);
            if entry == 0 { break; }
            if !self.entry_present(entry) || self.entry_huge(entry) { return Err(HalError::AlreadyMapped); }
            table = PhysAddr(entry & PTE_ADDR_MASK);
            level -= 1;
        }
        let mut branch = leaf;
        let mut fresh = [PhysAddr(0); 3];
        for i in 0..level {
            let Some(frame) = mem.alloc_zeroed_pt_frame() else {
                for &page in &fresh[..i] { mem.free_pt_frame(page); }
                return Err(HalError::OutOfMemory);
            };
            // SAFETY: each new page is exclusively ours until the CAS succeeds.
            unsafe { mem.table_mut(frame)[pt_index(gpa, i)] = branch; }
            fresh[i] = frame;
            branch = frame.0 | self.non_leaf_bits();
        }
        // SAFETY: the parent stays live through the attempt. A failed CAS
        // leaves every freshly allocated table unreachable by other walkers.
        let slot = &unsafe { mem.table_atomic(table) }[pt_index(gpa, level)];
        if slot.compare_exchange(0, branch, Ordering::Release, Ordering::Relaxed).is_err() {
            for &page in &fresh[..level] { mem.free_pt_frame(page); }
            return Err(HalError::AlreadyMapped);
        }
        Ok(())
    }

    /// Withdraw a whole sequence of pins as one transaction. Nonpresent
    /// entries retain their address until the synchronous shootdown succeeds,
    /// so rollback and release need no heap space even under memory pressure.
    ///
    /// # Safety
    /// All hardware and software walkers must be excluded until return, and
    /// the shootdown callback must exclude stale translations on every CPU.
    #[allow(unsafe_code)]
    pub unsafe fn revoke_shared_frames<M: AtomicPageTableMem>(&mut self, mem: &mut M, gpa: u64, len: u64,
        shootdown: impl FnOnce() -> Result<(), HalError>, mut release: impl FnMut(PhysAddr)) -> Result<(), HalError> {
        let end = gpa.checked_add(len).filter(|&n| n <= self.max_gpa()).ok_or(HalError::InvalidArg)?;
        if len == 0 || (gpa | len) % SIZE_4K != 0 { return Err(HalError::InvalidArg); }
        let pages = (gpa..end).step_by(SIZE_4K as usize);
        for at in pages.clone() {
            // SAFETY: validate the entire unchanged tree before withdrawing any leaf.
            let leaf = unsafe { self.find_leaf(mem, at) }.ok_or(HalError::NotMapped)?;
            if leaf.level != 0 || !is_shared_frame(leaf.entry) { return Err(HalError::NotMapped); }
        }
        let mask = match self.format {
            NestedPtFormat::AmdNpt => PTE_PRESENT,
            NestedPtFormat::IntelEpt => EPT_READ | EPT_WRITE,
        };
        let mut visit = |f: &mut dyn FnMut(&mut u64)| {
            for at in pages.clone() {
                // SAFETY: the first pass proved the three parents are live.
                // Only terminal entries change and no walker can interleave.
                let mut table = self.root_pa;
                for level in (1..=3).rev() {
                    let entry = unsafe { mem.table_ref(table) }[pt_index(at, level)];
                    table = PhysAddr(entry & PTE_ADDR_MASK);
                }
                f(&mut unsafe { mem.table_mut(table) }[pt_index(at, 0)]);
            }
        };
        visit(&mut |entry| *entry &= !mask);
        if let Err(e) = shootdown() {
            visit(&mut |entry| *entry |= mask);
            return Err(e);
        }
        visit(&mut |entry| {
            let pa = PhysAddr(*entry & PTE_ADDR_MASK);
            *entry = 0;
            release(pa);
        });
        Ok(())
    }

    /// Maps one 2 MiB huge guest physical page `gpa -> hpa`. O(3) table walk.
    ///
    /// # Safety
    /// `mem` must own the page-table frames referenced by `self.root_pa`.
    #[allow(unsafe_code)]
    pub unsafe fn map_2m<M: PageTableMem>(&mut self, mem: &mut M, gpa: u64, hpa: PhysAddr, perms: NestedPerms) -> Result<(), HalError> {
        self.map_leaf(mem, gpa, hpa, self.encode_leaf(perms, true)?, |_| Ok(()))
    }

    /// Maps one page of untouched demand RAM: a read-only view of `zero`, which holds only
    /// zeroes and is never freed. The first write takes the copy-on-write path of a clone, the
    /// first fetch from a huge page `split_for_fetch`.
    ///
    /// # Safety
    /// As for `map_4k`. Nothing may ever write to `zero`.
    #[allow(unsafe_code)]
    pub unsafe fn map_zero<M: PageTableMem>(&mut self, mem: &mut M, gpa: u64, zero: PhysAddr, huge_2m: bool, exec: bool) -> Result<(), HalError> {
        let later = if huge_2m && exec { NPT_EPT_EXEC_4K } else { 0 };
        let leaf = self.encode_leaf(NestedPerms { read: true, write: false, exec: exec && !huge_2m }, huge_2m)? | NPT_EPT_SHARED | later;
        // SAFETY: the caller's.
        unsafe { self.map_leaf(mem, gpa, zero, leaf, |_| Ok(())) }
    }

    /// Takes the VM's own 4 KiB pages out of `ranges` and maps `zero` there again. `release`
    /// gets each page once no translation to it is left. Template pages, zero pages and gaps
    /// stay as they are. Leaves keep their address until the shootdown succeeds, so this
    /// allocates nothing, and a failed shootdown restores every page.
    ///
    /// # Safety
    /// As for `revoke_shared_frames`. The ranges are page-aligned guest RAM without private
    /// huge leaves. `zero` is as for `map_zero`.
    #[allow(unsafe_code)]
    pub unsafe fn discard_private<M: AtomicPageTableMem>(&mut self, mem: &mut M, ranges: &[HvMemRange], zero: PhysAddr,
        shootdown: impl FnOnce() -> Result<(), HalError>, mut release: impl FnMut(PhysAddr)) -> Result<(), HalError> {
        if ranges.iter().any(|r| (r.gpa | r.len) % SIZE_4K != 0 || r.gpa.checked_add(r.len).is_none_or(|end| end > self.max_gpa())) {
            return Err(HalError::InvalidArg);
        }
        let mask = match self.format {
            NestedPtFormat::AmdNpt => PTE_PRESENT,
            NestedPtFormat::IntelEpt => EPT_PRESENT_MASK,
        };
        // Only for the length of this call. A private leaf never has this bit.
        const WITHDRAWN: u64 = NPT_EPT_READONLY;
        let non_leaf = self.non_leaf_bits();
        let mut visit = |f: &mut dyn FnMut(&mut u64)| {
            for r in ranges {
                let mut at = r.gpa;
                'pages: while at < r.gpa + r.len {
                    let mut table = self.root_pa;
                    for level in (1..=3).rev() {
                        // SAFETY: the tree is live and nobody else walks it.
                        let entry = unsafe { mem.table_ref(table) }[pt_index(at, level)];
                        if entry & non_leaf != non_leaf || self.entry_huge(entry) {
                            // A gap or a shared huge page: go to the next entry of this table.
                            let size = 1u64 << (12 + 9 * level);
                            at = (at | (size - 1)) + 1;
                            continue 'pages;
                        }
                        table = PhysAddr(entry & PTE_ADDR_MASK);
                    }
                    // SAFETY: as above, and `table` is a last-level table of this tree.
                    f(&mut unsafe { mem.table_mut(table) }[pt_index(at, 0)]);
                    at += SIZE_4K;
                }
            }
        };
        let mut withdrawn = 0usize;
        visit(&mut |entry| {
            if *entry & mask != 0 && *entry & (NPT_EPT_SHARED | NPT_EPT_READONLY | PTE_WRITABLE) == PTE_WRITABLE {
                // The present bits move aside, so a rollback brings back the same rights.
                *entry = (*entry & !mask) | ((*entry & mask) << WITHDRAWN_SHIFT) | WITHDRAWN;
                withdrawn += 1;
            }
        });
        if withdrawn == 0 { return Ok(()); }
        let restore = |entry: u64| (entry & !(WITHDRAWN | mask << WITHDRAWN_SHIFT)) | ((entry >> WITHDRAWN_SHIFT) & mask);
        let gone = |entry: u64| entry & mask == 0 && entry & WITHDRAWN != 0;
        if let Err(e) = shootdown() {
            visit(&mut |entry| if gone(*entry) { *entry = restore(*entry) });
            return Err(e);
        }
        visit(&mut |entry| if gone(*entry) {
            let old = restore(*entry);
            *entry = zero.0 | (old & !(PTE_ADDR_MASK | PTE_WRITABLE)) | NPT_EPT_SHARED;
            release(PhysAddr(old & PTE_ADDR_MASK));
        });
        Ok(())
    }

    #[allow(unsafe_code)]
    unsafe fn map_leaf<M: PageTableMem>(&mut self, mem: &mut M, gpa: u64, hpa: PhysAddr, leaf_bits: u64,
        record: impl FnOnce(&[(PhysAddr, usize, PhysAddr)]) -> Result<(), HalError>) -> Result<(), HalError> {
        if self.root_pa.0 == 0 {
            return Err(HalError::InvalidArg);
        }
        let huge_2m = self.entry_huge(leaf_bits);
        let size = if huge_2m { SIZE_2M } else { SIZE_4K };
        if gpa % size != 0 || hpa.0 % size != 0 {
            return Err(HalError::UnalignedAddress);
        }
        if gpa.checked_add(size).is_none_or(|end| end > self.max_gpa()) {
            return Err(HalError::InvalidArg);
        }
        if hpa.0 & !PTE_ADDR_MASK != 0 {
            return Err(HalError::InvalidArg);
        }
        let non_leaf_bits = self.non_leaf_bits();
        let leaf_level = if huge_2m { 1 } else { 0 };

        let mut table = self.root_pa;
        let mut level = 3usize;
        // Track any fresh intermediate tables allocated during this call so OOM cleans them up.
        let mut created: [(PhysAddr, usize, PhysAddr); 3] = [(PhysAddr(0), 0, PhysAddr(0)); 3];
        let mut created_n = 0usize;

        while level > leaf_level {
            let slot = pt_index(gpa, level);
            let entry = mem.table_ref(table)[slot];
            if !self.entry_present(entry) {
                if entry != 0 {
                    Self::rollback_created(mem, &created[..created_n]);
                    return Err(HalError::AlreadyMapped);
                }
                let Some(frame) = mem.alloc_zeroed_pt_frame() else {
                    Self::rollback_created(mem, &created[..created_n]);
                    return Err(HalError::OutOfMemory);
                };
                mem.table_mut(table)[slot] = frame.0 | non_leaf_bits;
                created[created_n] = (table, slot, frame);
                created_n += 1;
                table = frame;
            } else if level < 3 && self.entry_huge(entry) {
                Self::rollback_created(mem, &created[..created_n]);
                return Err(HalError::AlreadyMapped);
            } else {
                table = PhysAddr(entry & PTE_ADDR_MASK);
            }
            level -= 1;
        }

        let slot = pt_index(gpa, leaf_level);
        if mem.table_ref(table)[slot] != 0 {
            Self::rollback_created(mem, &created[..created_n]);
            return Err(HalError::AlreadyMapped);
        }
        if created_n != 0 {
            if let Err(e) = record(&created[..created_n]) {
                Self::rollback_created(mem, &created[..created_n]);
                return Err(e);
            }
        }
        mem.table_mut(table)[slot] = hpa.0 | leaf_bits;
        Ok(())
    }

    #[allow(unsafe_code)]
    unsafe fn rollback_created<M: PageTableMem>(mem: &mut M, created: &[(PhysAddr, usize, PhysAddr)]) {
        for &(parent, slot, frame) in created.iter().rev() {
            mem.table_mut(parent)[slot] = 0;
            mem.free_pt_frame(frame);
        }
    }

    /// Unmaps one 4 KiB or 2 MiB leaf at `gpa`, returning `(hpa, is_huge_2m)` without freeing
    /// intermediate tables. Used for rollback during failed multi-page `vm_map_mem`.
    ///
    /// # Safety
    /// `mem` must own the page-table frames referenced by `self.root_pa`.
    #[allow(unsafe_code)]
    pub unsafe fn unmap_leaf<M: AtomicPageTableMem>(&mut self, mem: &mut M, gpa: u64) -> Result<(PhysAddr, bool), HalError> {
        let leaf = self.find_leaf(mem, gpa).ok_or(HalError::NotMapped)?;
        if is_external_frame(leaf.entry) { return Err(HalError::AlreadyMapped); }
        if leaf.level > 1 {
            return Err(HalError::Unsupported);
        }
        let size = if leaf.level == 1 { SIZE_2M } else { SIZE_4K };
        if gpa % size != 0 {
            return Err(HalError::UnalignedAddress);
        }
        mem.table_mut(leaf.table)[leaf.slot] = 0;
        Ok((PhysAddr(leaf.entry & PTE_ADDR_MASK & !(size - 1)), leaf.level == 1))
    }

    #[allow(unsafe_code)]
    unsafe fn find_leaf<M: AtomicPageTableMem>(&self, mem: &M, gpa: u64) -> Option<Leaf> {
        if self.root_pa.0 == 0 || gpa >= self.max_gpa() {
            return None;
        }
        let mut table = self.root_pa;
        let mut level = 3usize;
        loop {
            let slot = pt_index(gpa, level);
            // Pairs with publication of the initialized PT or private data page.
            let entry = mem.table_atomic(table)[slot].load(Ordering::Acquire);
            if !self.entry_present(entry) {
                return None;
            }
            if level == 0 || (level < 3 && self.entry_huge(entry)) {
                return Some(Leaf { table, slot, level, entry });
            }
            table = PhysAddr(entry & PTE_ADDR_MASK);
            level -= 1;
        }
    }

    /// Translates `gpa` to `(hpa, raw_leaf_flags, is_huge)`. O(4) walk.
    ///
    /// # Safety
    /// Keep the tables and backing frames alive. Only atomic publication,
    /// splits and replacements may run concurrently. A walk can finish on
    /// the old frame or encounter a slot before an import is published.
    #[allow(unsafe_code)]
    pub unsafe fn translate<M: AtomicPageTableMem>(&self, mem: &M, gpa: u64) -> Option<(PhysAddr, u64, bool)> {
        let leaf = self.find_leaf(mem, gpa)?;
        let size = 1u64 << (12 + 9 * leaf.level);
        let base = leaf.entry & PTE_ADDR_MASK & !(size - 1);
        Some((PhysAddr(base + (gpa & (size - 1))), leaf.entry & !PTE_ADDR_MASK, leaf.level > 0))
    }

    fn shared_leaf(entry: u64) -> u64 {
        let readonly = if entry & (PTE_WRITABLE | NPT_EPT_SHARED) == 0 { NPT_EPT_READONLY } else { 0 };
        (entry & !PTE_WRITABLE) | NPT_EPT_SHARED | readonly
    }

    /// Protect a range of whole leaves. Reject holes or partial huge leaves
    /// before changing permissions. `shared_bit` is zero or `NPT_EPT_SHARED`.
    ///
    /// # Safety
    /// The caller has exclusive access, accounts for backing ownership and
    /// invalidates any cached translations before resuming the guest.
    #[allow(unsafe_code)]
    pub unsafe fn protect_range<M: AtomicPageTableMem>(&mut self, mem: &mut M, gpa: u64, len: u64,
        perms: NestedPerms, shared_bit: u64) -> Result<(), HalError> {
        let end = gpa.checked_add(len).ok_or(HalError::InvalidArg)?;
        if len == 0 || end > self.max_gpa() || (shared_bit != 0 && (shared_bit != NPT_EPT_SHARED || perms.write)) {
            return Err(HalError::InvalidArg);
        }
        let mask = match self.format {
            NestedPtFormat::AmdNpt => PTE_PRESENT | PTE_WRITABLE | PTE_USER | PTE_NX,
            NestedPtFormat::IntelEpt => EPT_PRESENT_MASK,
        };
        let bits = self.encode_leaf(perms, false)? & mask;
        for apply in [false, true] {
            let mut addr = gpa;
            while addr < end {
                let leaf = self.find_leaf(mem, addr).ok_or(HalError::NotMapped)?;
                if is_external_frame(leaf.entry) { return Err(HalError::AlreadyMapped); }
                let size = 1u64 << (12 + 9 * leaf.level);
                if addr % size != 0 || size > end - addr {
                    return Err(HalError::UnalignedAddress);
                }
                if apply {
                    let entry = if shared_bit != 0 {
                        Self::shared_leaf(leaf.entry)
                    } else {
                        leaf.entry & !(NPT_EPT_SHARED | NPT_EPT_READONLY)
                    };
                    mem.table_mut(leaf.table)[leaf.slot] = (entry & !mask) | bits;
                }
                addr += size;
            }
        }
        Ok(())
    }

    /// Copy only the paging structures of a frozen template. Shared leaves
    /// retain their size and physical address. Failure frees the partial tree.
    ///
    /// # Safety
    /// `mem` owns the tables. The template's immutable backing frames must
    /// outlive the returned clone.
    #[allow(unsafe_code)]
    pub unsafe fn clone_shared<M: AtomicPageTableMem>(&self, mem: &mut M) -> Result<Self, HalError> {
        if self.root_pa.0 == 0 {
            return Err(HalError::InvalidArg);
        }
        let mut clone = Self::new(mem, self.format, self.phys_addr_bits)?;
        if let Err(e) = self.clone_level(mem, self.root_pa, clone.root_pa, 3) {
            clone.teardown_all(mem, |_, _, _| {});
            return Err(e);
        }
        Ok(clone)
    }

    #[allow(unsafe_code)]
    unsafe fn clone_level<M: AtomicPageTableMem>(&self, mem: &mut M, src: PhysAddr, dst: PhysAddr, level: usize) -> Result<(), HalError> {
        for slot in 0..512 {
            let entry = mem.table_atomic(src)[slot].load(Ordering::Acquire);
            if !self.entry_present(entry) {
                continue;
            }
            if level == 0 || (level == 1 && self.entry_huge(entry)) {
                // Neither shared pins nor assigned BARs can be inherited.
                if is_external_frame(entry) { return Err(HalError::AlreadyMapped); }
                mem.table_mut(dst)[slot] = Self::shared_leaf(entry);
            } else {
                if self.entry_huge(entry) {
                    return Err(HalError::Unsupported);
                }
                let child = mem.alloc_zeroed_pt_frame().ok_or(HalError::OutOfMemory)?;
                // Link before descending so rollback always reaches every allocation.
                mem.table_mut(dst)[slot] = child.0 | self.non_leaf_bits();
                self.clone_level(mem, PhysAddr(entry & PTE_ADDR_MASK), child, level - 1)?;
            }
        }
        Ok(())
    }

    /// Publish a private PT for the 2 MiB leaf containing `gpa`. A concurrent
    /// split is success. A hardware access-bit update causes a fresh attempt.
    ///
    /// # Safety
    /// As for `translate`. Backing storage must remain owned as a single 2 MiB
    /// extent by the template. The caller handles translation invalidation.
    #[allow(unsafe_code)]
    pub unsafe fn split_2m<M: AtomicPageTableMem>(&self, mem: &mut M, gpa: u64) -> Result<(), HalError> {
        loop {
            let leaf = self.find_leaf(mem, gpa).ok_or(HalError::NotMapped)?;
            if is_mmio_frame(leaf.entry) { return Err(HalError::AlreadyMapped); }
            match leaf.level {
                0 => return Ok(()),
                1 => {}
                _ => return Err(HalError::Unsupported),
            }
            let pt = mem.alloc_zeroed_pt_frame().ok_or(HalError::OutOfMemory)?;
            let base = leaf.entry & PTE_ADDR_MASK & !(SIZE_2M - 1);
            let mut flags = leaf.entry & !(PTE_ADDR_MASK | PTE_HUGE | NPT_EPT_EXEC_4K);
            if leaf.entry & NPT_EPT_EXEC_4K != 0 {
                match self.format {
                    NestedPtFormat::AmdNpt => flags &= !PTE_NX,
                    NestedPtFormat::IntelEpt => flags |= EPT_EXEC,
                }
            }
            for (i, pte) in mem.table_mut(pt).iter_mut().enumerate() {
                *pte = (base + i as u64 * SIZE_4K) | flags;
            }
            let pde = &mem.table_atomic(leaf.table)[leaf.slot];
            if pde.compare_exchange(leaf.entry, pt.0 | self.non_leaf_bits(), Ordering::AcqRel, Ordering::Acquire).is_ok() {
                return Ok(());
            }
            mem.free_pt_frame(pt);
        }
    }

    /// After a fetch fault at `gpa`: whether the guest may run it again. Splits a huge leaf that
    /// executes only in 4 KiB pages. A leaf that executes by now was split by a sibling.
    ///
    /// # Safety
    /// As for `split_2m`.
    #[allow(unsafe_code)]
    pub unsafe fn split_for_fetch<M: AtomicPageTableMem>(&self, mem: &mut M, gpa: u64) -> Result<bool, HalError> {
        let Some(leaf) = self.find_leaf(mem, gpa) else { return Ok(false) };
        if leaf.entry & NPT_EPT_EXEC_4K != 0 {
            self.split_2m(mem, gpa)?;
            return Ok(true);
        }
        Ok(match self.format {
            NestedPtFormat::AmdNpt => leaf.entry & PTE_NX == 0,
            NestedPtFormat::IntelEpt => leaf.entry & EPT_EXEC != 0,
        })
    }

    /// Atomically replace one 4 KiB leaf. On loss return the winning raw entry
    /// (zero for a missing mapping) so the caller can discard its private copy.
    ///
    /// # Safety
    /// As for `translate`. `new` must be a valid raw leaf with initialized
    /// backing. The winner must invalidate stale translations before use.
    #[allow(unsafe_code)]
    pub unsafe fn replace_leaf_4k<M: AtomicPageTableMem>(&self, mem: &M, gpa: u64, expected: u64, new: u64) -> Result<(), u64> {
        let leaf = self.find_leaf(mem, gpa).ok_or(0u64)?;
        if leaf.level != 0 || is_external_frame(leaf.entry) || is_external_frame(new) {
            return Err(leaf.entry);
        }
        mem.table_atomic(leaf.table)[leaf.slot]
            .compare_exchange(expected, new, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
    }

    /// Post-order teardown visits every mapped leaf with `(hpa, is_huge_2m,
    /// flags)` and frees every table including the root. The callback must
    /// leave shared backing frames, pins and MMIO to their respective owners.
    ///
    /// # Safety
    /// No vCPU may still be referencing `self.root_pa` (caller must flush NPT/EPT first).
    #[allow(unsafe_code)]
    pub unsafe fn teardown_all<M: PageTableMem>(&mut self, mem: &mut M, mut free_leaf: impl FnMut(PhysAddr, bool, u64)) {
        if self.root_pa.0 == 0 {
            return;
        }
        let root = self.root_pa;
        self.root_pa = PhysAddr(0);
        self.teardown_level(mem, root, 3, &mut free_leaf);
        mem.free_pt_frame(root);
    }

    #[allow(unsafe_code)]
    unsafe fn teardown_level<M: PageTableMem>(&self, mem: &mut M, table: PhysAddr, level: usize, free_leaf: &mut dyn FnMut(PhysAddr, bool, u64)) {
        for slot in 0..512 {
            let entry = mem.table_ref(table)[slot];
            if !self.entry_present(entry) {
                continue;
            }
            mem.table_mut(table)[slot] = 0;
            if level == 0 {
                free_leaf(PhysAddr(entry & PTE_ADDR_MASK), false, entry & !PTE_ADDR_MASK);
            } else if level == 1 && self.entry_huge(entry) {
                free_leaf(PhysAddr(entry & PTE_ADDR_MASK & !(SIZE_2M - 1)), true, entry & !PTE_ADDR_MASK);
            } else {
                let child = PhysAddr(entry & PTE_ADDR_MASK);
                self.teardown_level(mem, child, level - 1, free_leaf);
                mem.free_pt_frame(child);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{KernelPalTable, KERNEL_PAL_VERSION};
    use core::cell::UnsafeCell;
    use core::mem::{offset_of, size_of};
    use core::sync::atomic::AtomicU64;
    use std::boxed::Box;
    use std::collections::BTreeSet;
    use std::vec::Vec;

    #[derive(Default)]
    struct MockNestedPtMem {
        frames: Vec<Box<UnsafeCell<[u64; 512]>>>,
        live_pt: BTreeSet<u64>,
        fail_after: Option<usize>,
        set_accessed_on_alloc: Option<Leaf>,
    }

    #[allow(unsafe_code)]
    impl PageTableMem for MockNestedPtMem {
        fn alloc_zeroed_pt_frame(&mut self) -> Option<PhysAddr> {
            if self.fail_after == Some(self.frames.len()) {
                return None;
            }
            if let Some(leaf) = self.set_accessed_on_alloc.take() {
                // Simulate the NPT walker setting A between the split's load and CAS.
                // SAFETY: the test supplies a live PD slot using the atomic view.
                unsafe { self.table_atomic(leaf.table)[leaf.slot].fetch_or(1 << 5, Ordering::Relaxed) };
            }
            self.frames.push(Box::new(UnsafeCell::new([0; 512])));
            let pa = (self.frames.len() as u64) << 12;
            assert!(self.live_pt.insert(pa));
            Some(PhysAddr(pa))
        }
        fn free_pt_frame(&mut self, pa: PhysAddr) {
            assert!(self.live_pt.remove(&pa.0), "double-free or unknown PT frame {:#x}", pa.0);
        }
        unsafe fn table_mut(&mut self, pa: PhysAddr) -> &mut [u64; 512] {
            assert!(self.live_pt.contains(&pa.0), "use-after-free PT frame {:#x}", pa.0);
            self.frames[(pa.0 >> 12) as usize - 1].get_mut()
        }
        unsafe fn table_ref(&self, pa: PhysAddr) -> &[u64; 512] {
            assert!(self.live_pt.contains(&pa.0), "use-after-free PT frame {:#x}", pa.0);
            &*self.frames[(pa.0 >> 12) as usize - 1].get()
        }
    }

    #[allow(unsafe_code)]
    impl AtomicPageTableMem for MockNestedPtMem {
        unsafe fn table_atomic(&self, pa: PhysAddr) -> &[AtomicU64; 512] {
            assert!(self.live_pt.contains(&pa.0), "use-after-free PT frame {:#x}", pa.0);
            // SAFETY: the cell is live, aligned and initialized. Plain accesses
            // are confined to construction, quiescent inspection and teardown.
            &*self.frames[(pa.0 >> 12) as usize - 1].get().cast::<[AtomicU64; 512]>()
        }
    }

    #[allow(unsafe_code)]
    fn zeroed_vmcb() -> Box<Vmcb> {
        // SAFETY: a VMCB holds integers only.
        unsafe { Box::new(core::mem::zeroed()) }
    }

    #[test]
    fn vmcb_cache_follows_writes_cores_and_refused_entries() {
        let mut cache = VmcbCache::EMPTY;
        assert_eq!(cache.enter(0), 0, "never ran");
        cache.exited(true);
        assert_eq!(cache.enter(0), SVM_CLEAN_ALL);
        cache.wrote(SVM_CLEAN_NOT_CACHED);
        assert_eq!(cache.enter(0), SVM_CLEAN_ALL);
        cache.wrote(SVM_CLEAN_VINTR);
        cache.wrote(SVM_CLEAN_ASID | SVM_CLEAN_CR2);
        assert_eq!(cache.enter(0), SVM_CLEAN_ALL & !(SVM_CLEAN_VINTR | SVM_CLEAN_ASID | SVM_CLEAN_CR2));
        cache.exited(true);
        // Core 0's copy is stale once core 1 ran the guest.
        assert_eq!(cache.enter(1), 0);
        cache.exited(true);
        assert_eq!(cache.enter(0), 0);
        cache.exited(false);
        assert_eq!(cache.enter(0), 0, "VMRUN refused the state");
    }

    #[test]
    fn vmcb_changed_groups_names_each_cached_field() {
        let old = zeroed_vmcb();
        let seg = VmcbSeg { base: 1, ..VmcbSeg::default() };
        let cases: &[(u32, &dyn Fn(&mut Vmcb))] = &[
            (SVM_CLEAN_INTERCEPTS, &|v| v.ctrl.intercept_misc1 = 1),
            (SVM_CLEAN_INTERCEPTS, &|v| v.ctrl.intercept_misc2 = 1),
            (SVM_CLEAN_INTERCEPTS, &|v| v.ctrl.tsc_offset = 1),
            (SVM_CLEAN_PERMISSION_MAPS, &|v| v.ctrl.iopm_base_pa = 1),
            (SVM_CLEAN_PERMISSION_MAPS, &|v| v.ctrl.msrpm_base_pa = 1),
            (SVM_CLEAN_ASID, &|v| v.ctrl.guest_asid = 1),
            (SVM_CLEAN_VINTR, &|v| v.ctrl.v_intr_ctrl = 1),
            (SVM_CLEAN_NESTED_PAGING, &|v| v.ctrl.n_cr3 = 1),
            (SVM_CLEAN_NESTED_PAGING, &|v| v.save.g_pat = 1),
            (SVM_CLEAN_CONTROL_REGS, &|v| v.save.cr0 = 1),
            (SVM_CLEAN_CONTROL_REGS, &|v| v.save.cr3 = 1),
            (SVM_CLEAN_CONTROL_REGS, &|v| v.save.cr4 = 1),
            (SVM_CLEAN_CONTROL_REGS, &|v| v.save.efer = 1),
            (SVM_CLEAN_DEBUG_REGS, &|v| v.save.dr6 = 1),
            (SVM_CLEAN_DEBUG_REGS, &|v| v.save.dr7 = 1),
            (SVM_CLEAN_TABLES, &|v| v.save.gdtr = seg),
            (SVM_CLEAN_TABLES, &|v| v.save.idtr = seg),
            (SVM_CLEAN_SEGMENTS, &|v| v.save.cs = seg),
            (SVM_CLEAN_SEGMENTS, &|v| v.save.ds = seg),
            (SVM_CLEAN_SEGMENTS, &|v| v.save.es = seg),
            (SVM_CLEAN_SEGMENTS, &|v| v.save.ss = seg),
            (SVM_CLEAN_SEGMENTS, &|v| v.save.cpl = 1),
            (SVM_CLEAN_CR2, &|v| v.save.cr2 = 1),
            (SVM_CLEAN_NOT_CACHED, &|v| {
                (v.save.rip, v.save.rsp, v.save.rax, v.save.rflags) = (1, 1, 1, 1);
                (v.ctrl.interrupt_shadow, v.ctrl.event_inj, v.ctrl.tlb_control, v.ctrl.vmcb_clean) = (1, 1, 1, 1);
                (v.save.fs, v.save.gs, v.save.tr, v.save.ldtr, v.save.star) = (seg, seg, seg, seg, 1);
            }),
        ];
        let mut seen = 0;
        for (i, (group, write)) in cases.iter().enumerate() {
            let mut new = old.clone();
            write(&mut new);
            assert_eq!(new.changed_groups(&old), *group, "case {i}");
            seen |= group;
        }
        assert_eq!(seen, SVM_CLEAN_ALL);
    }

    #[test]
    fn only_the_fxsave_record_is_known() {
        let mut state = VcpuXstate::default();
        assert!(xstate_format_known(&state), "what every kernel and snapshot so far wrote");
        for byte in 0..state._pad.len() {
            state._pad[byte] = 1;
            assert!(!xstate_format_known(&state), "byte {byte}");
            state._pad[byte] = 0;
        }
    }

    #[test]
    fn hv_abi_v6_layout_and_offsets() {
        assert!(KERNEL_PAL_VERSION >= 18, "later PAL versions only append");
        assert!(size_of::<KernelPalTable>() >= 144 + 123 * 8);

        // Slots 0..=60 stay byte-identical to v1..v5.
        assert_eq!(offset_of!(KernelPalTable, wx_reserve_unit), 144);
        assert_eq!(offset_of!(KernelPalTable, rt_core_ipi_count), 144 + 39 * 8);
        assert_eq!(offset_of!(KernelPalTable, ota_patch_wait), 144 + 41 * 8);
        assert_eq!(offset_of!(KernelPalTable, wall_clock_secs), 144 + 44 * 8);
        assert_eq!(offset_of!(KernelPalTable, dma_free), 144 + 53 * 8);
        assert_eq!(offset_of!(KernelPalTable, cpu_topology), 144 + 60 * 8);

        // Version 6 strictly appends slots 61..=67.
        assert_eq!(offset_of!(KernelPalTable, vm_create), 144 + 61 * 8);
        assert_eq!(offset_of!(KernelPalTable, vm_map_mem), 144 + 62 * 8);
        assert_eq!(offset_of!(KernelPalTable, vm_vcpu_ctl), 144 + 63 * 8);
        assert_eq!(offset_of!(KernelPalTable, vm_vcpu_run), 144 + 64 * 8);
        assert_eq!(offset_of!(KernelPalTable, vm_inject_irq), 144 + 65 * 8);
        assert_eq!(offset_of!(KernelPalTable, vm_destroy), 144 + 66 * 8);
        assert_eq!(offset_of!(KernelPalTable, store_write_ext), 144 + 67 * 8);

        assert_eq!(offset_of!(KernelPalTable, vm_freeze), 144 + 109 * 8);
        assert_eq!(offset_of!(KernelPalTable, vm_clone), 144 + 110 * 8);
        assert_eq!(offset_of!(KernelPalTable, vm_template_drop), 144 + 111 * 8);
        assert_eq!(offset_of!(KernelPalTable, vm_mem_read), 144 + 112 * 8);
        assert_eq!(offset_of!(KernelPalTable, vm_mem_write), 144 + 113 * 8);

        // Shared HV structs.
        assert_eq!(HV_ABI_VERSION, 2);
        assert_eq!((VCPU_CTL_GET_XSTATE, VCPU_CTL_SET_XSTATE), (7, 8));
        assert_eq!(size_of::<VcpuXstate>(), 600);
        assert_eq!(offset_of!(VcpuXstate, fxsave), 0);
        assert_eq!(offset_of!(VcpuXstate, dr6), 512);
        assert_eq!(offset_of!(VcpuXstate, dr7), 520);
        assert_eq!(offset_of!(VcpuXstate, interrupt_shadow), 528);
        assert_eq!(offset_of!(VcpuXstate, pending_len), 529);
        assert_eq!(offset_of!(VcpuXstate, pending), 536);
        assert_eq!(size_of::<HvCaps>(), 32);
        assert_eq!(size_of::<VcpuRegs>(), 144);
        assert_eq!(size_of::<VcpuSegment>(), 16);
        assert_eq!(size_of::<VcpuDtable>(), 16);
        assert_eq!(size_of::<VcpuSregs>(), 288);
        assert_eq!(size_of::<VcpuRunState>(), 64);
        assert_eq!(size_of::<IrqInject>(), 8);

        // AMD VMCB layout and critical hardware offsets.
        assert_eq!(size_of::<Vmcb>(), 4096);
        assert_eq!(offset_of!(Vmcb, save), 0x400);
        assert_eq!(offset_of!(Vmcb, ctrl) + offset_of!(VmcbControlArea, iopm_base_pa), 0x040);
        assert_eq!(offset_of!(Vmcb, ctrl) + offset_of!(VmcbControlArea, msrpm_base_pa), 0x048);
        assert_eq!(offset_of!(Vmcb, ctrl) + offset_of!(VmcbControlArea, guest_asid), 0x058);
        assert_eq!(offset_of!(Vmcb, ctrl) + offset_of!(VmcbControlArea, np_enable), 0x090);
        assert_eq!(offset_of!(Vmcb, ctrl) + offset_of!(VmcbControlArea, n_cr3), 0x0B0);
        assert_eq!(offset_of!(Vmcb, ctrl) + offset_of!(VmcbControlArea, nrip), 0x0C8);
        assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSaveArea, efer), 0x4D0);
        assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSaveArea, rip), 0x578);
        assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSaveArea, rsp), 0x5D8);
        assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSaveArea, rax), 0x5F8);
        assert_eq!(offset_of!(Vmcb, save) + offset_of!(VmcbSaveArea, g_pat), 0x668);

        // SVM <-> VMX segment attribute conversion round-trip.
        assert_eq!(svm_attrib_to_vmx_ar(0x0A9B), 0xA09B);
        assert_eq!(vmx_ar_to_svm_attrib(0xA09B), 0x0A9B);
        assert_eq!(svm_attrib_to_vmx_ar(0x0C93), 0xC093);
        assert_eq!(vmx_ar_to_svm_attrib(0xC093), 0x0C93);
        assert_eq!(svm_attrib_to_vmx_ar(0x008B), 0x008B);
        assert_eq!(svm_attrib_to_vmx_ar(0x0000), 1 << 16);
        assert_eq!(vmx_ar_to_svm_attrib(1 << 16), 0);
    }

    #[test]
    fn shared_bar_follows_high_ram_and_fits_nested_paging() {
        let bar = SHARED_FRAME_BAR_SIZE;
        assert_eq!(shared_frame_aperture(0, 40), Some(2 * bar..1 << 40));
        assert_eq!(shared_frame_bar(2 * bar, 40), Some(2 * bar..3 * bar));
        assert_eq!(shared_frame_bar(2 * bar + SIZE_4K, 34), Some(3 * bar..4 * bar));
        assert_eq!(shared_frame_bar(3 * bar + SIZE_4K, 34), None);
        assert_eq!(shared_frame_bar((1 << 48) - bar, 52), Some((1 << 48) - bar..1 << 48));
        assert_eq!(shared_frame_bar((1 << 48) - bar + 1, 52), None);
        assert_eq!(shared_frame_aperture(u64::MAX, 48), None);
        assert_eq!(shared_frame_aperture(0, 64), None);
        assert_eq!(shared_frame_bar(0, 33), None);
    }

    #[test]
    #[allow(unsafe_code)]
    fn shared_frame_publication_rolls_back_each_missing_level() {
        for format in [NestedPtFormat::AmdNpt, NestedPtFormat::IntelEpt] {
            for fail in 1..=3 {
                let mut mem = MockNestedPtMem { fail_after: Some(fail), ..Default::default() };
                let mut pt = NestedPageTable::new(&mut mem, format, 40).unwrap();
                let gpa = shared_frame_bar(0, 40).unwrap().start;
                let pa = PhysAddr(0x20_0000);
                // SAFETY: all tables belong to this isolated mock tree.
                unsafe {
                    for (at, addr) in [(gpa + 1, pa.0), (1 << 40, pa.0), (gpa, 0), (gpa, pa.0 + 1), (gpa, 1 << 40)] {
                        assert_eq!(pt.import_shared_frame(&mut mem, at, PhysAddr(addr)), Err(HalError::InvalidArg));
                    }
                    assert_eq!(pt.import_shared_frame(&mut mem, gpa, pa), Err(HalError::OutOfMemory));
                    assert_eq!(pt.translate(&mem, gpa), None);
                    assert_eq!(mem.live_pt.len(), 1);
                    mem.fail_after = None;
                    pt.import_shared_frame(&mut mem, gpa, pa).unwrap();
                    assert_eq!(pt.import_shared_frame(&mut mem, gpa, PhysAddr(pa.0 + SIZE_4K)), Err(HalError::AlreadyMapped));
                    assert_eq!(mem.live_pt.len(), 4);
                    let mut pins = Vec::new();
                    pt.teardown_all(&mut mem, |p, huge, flags| {
                        assert!(!huge && is_shared_frame(flags));
                        pins.push(p);
                    });
                    assert_eq!(pins, [pa]);
                    assert!(mem.live_pt.is_empty());
                }
            }
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn shared_frame_revoke_is_atomic_across_tables_and_failed_shootdown() {
        for format in [NestedPtFormat::AmdNpt, NestedPtFormat::IntelEpt] {
            let mut mem = MockNestedPtMem::default();
            let mut pt = NestedPageTable::new(&mut mem, format, 40).unwrap();
            let a = shared_frame_bar(0, 40).unwrap().start + SIZE_2M - SIZE_4K;
            let b = a + SIZE_4K;
            let flags = NPT_EPT_SHARED | match format {
                NestedPtFormat::AmdNpt => PTE_PRESENT | PTE_USER | PTE_WRITABLE | PTE_NX,
                NestedPtFormat::IntelEpt => EPT_READ | EPT_WRITE | EPT_MT_WB | EPT_IPAT,
            };
            let first = PhysAddr(0x50_0000);
            let second = PhysAddr(0x60_0000);
            // SAFETY: the mock has exclusive ownership, with no live walkers.
            unsafe {
                pt.map_2m(&mut mem, 0, PhysAddr(SIZE_2M), NestedPerms::RWX).unwrap();
                pt.map_4k(&mut mem, b + SIZE_4K, PhysAddr(0x70_0000), NestedPerms::RW).unwrap();
                assert_eq!(pt.import_shared_frame(&mut mem, SIZE_4K, first), Err(HalError::AlreadyMapped));
                pt.import_shared_frame(&mut mem, a, first).unwrap();
                assert_eq!(pt.revoke_shared_frames(&mut mem, a, 2 * SIZE_4K, || panic!(), |_| panic!()), Err(HalError::NotMapped));
                pt.import_shared_frame(&mut mem, b, second).unwrap();
                assert_eq!(pt.translate(&mem, a), Some((first, flags, false)));
                assert_eq!(pt.translate(&mem, b), Some((second, flags, false)));
                assert_eq!(pt.protect_range(&mut mem, a, SIZE_4K, NestedPerms::RWX, 0), Err(HalError::AlreadyMapped));
                assert_eq!(pt.unmap_leaf(&mut mem, a), Err(HalError::AlreadyMapped));
                assert_eq!(pt.replace_leaf_4k(&mem, a, first.0 | flags, 0), Err(first.0 | flags));
                let table_count = mem.live_pt.len();
                assert!(matches!(pt.clone_shared(&mut mem), Err(HalError::AlreadyMapped)));
                assert_eq!(mem.live_pt.len(), table_count);
                for (at, len) in [(a, 0), (a + 1, SIZE_4K), (a, 1), (a, u64::MAX)] {
                    assert_eq!(pt.revoke_shared_frames(&mut mem, at, len, || panic!(), |_| panic!()), Err(HalError::InvalidArg));
                }
                assert_eq!(pt.revoke_shared_frames(&mut mem, a, 3 * SIZE_4K, || panic!(), |_| panic!()), Err(HalError::NotMapped));
                assert_eq!(pt.revoke_shared_frames(&mut mem, a, 2 * SIZE_4K, || Err(HalError::Io), |_| panic!()), Err(HalError::Io));
                assert_eq!(pt.translate(&mem, a), Some((first, flags, false)));
                assert_eq!(pt.translate(&mem, b), Some((second, flags, false)));
                let mut released = Vec::new();
                let ready = core::cell::Cell::new(false);
                pt.revoke_shared_frames(&mut mem, a, 2 * SIZE_4K, || { ready.set(true); Ok(()) }, |pa| {
                    assert!(ready.get());
                    released.push(pa);
                }).unwrap();
                assert_eq!(released, [first, second]);
                assert_eq!(pt.translate(&mem, a), None);
                assert_eq!(pt.translate(&mem, b), None);
                assert_eq!(pt.translate(&mem, b + SIZE_4K).unwrap().0, PhysAddr(0x70_0000));
                assert_eq!(pt.revoke_shared_frames(&mut mem, a, SIZE_4K, || panic!(), |_| panic!()), Err(HalError::NotMapped));
                pt.import_shared_frame(&mut mem, a, second).unwrap();
                assert_eq!(pt.translate(&mem, a), Some((second, flags, false)));
                pt.teardown_all(&mut mem, |_, _, _| {});
                assert!(mem.live_pt.is_empty());
            }
        }
    }

    #[test]
    fn demand_ram_is_plain_writable_ram() {
        let rw = VM_MEM_READ | VM_MEM_WRITE;
        assert_eq!(demand_ram(rw), Ok(false));
        assert_eq!(demand_ram(rw | VM_MEM_READONLY_ROM), Ok(false));
        assert_eq!(demand_ram(rw | VM_MEM_EXEC | VM_MEM_DEMAND), Ok(true));
        assert_eq!(NestedPerms::from_vm_mem_flags(rw | VM_MEM_DEMAND), Ok(NestedPerms::RW));
        for bad in [0, VM_MEM_READ, VM_MEM_WRITE, rw | VM_MEM_READONLY_ROM] {
            assert_eq!(demand_ram(bad | VM_MEM_DEMAND), Err(HalError::InvalidArg));
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn discard_takes_only_private_pages_and_failed_shootdown_restores_them() {
        for format in [NestedPtFormat::AmdNpt, NestedPtFormat::IntelEpt] {
            let mut mem = MockNestedPtMem::default();
            let mut pt = NestedPageTable::new(&mut mem, format, 40).unwrap();
            let zero = PhysAddr(8 * SIZE_2M);
            let range = |gpa, len| HvMemRange { gpa, len };
            // SAFETY: the mock has exclusive ownership, with no live walkers.
            unsafe {
                // Untouched RAM on both sides of a 2 MiB boundary, a template page and a gap.
                pt.map_zero(&mut mem, 0, zero, true, true).unwrap();
                pt.map_zero(&mut mem, SIZE_2M, zero, false, true).unwrap();
                pt.map_4k(&mut mem, SIZE_2M + SIZE_4K, PhysAddr(0x50_0000), NestedPerms::RWX).unwrap();
                pt.protect_range(&mut mem, SIZE_2M + SIZE_4K, SIZE_4K, NestedPerms::RX, NPT_EPT_SHARED).unwrap();
                assert_eq!(pt.map_zero(&mut mem, 0, zero, true, true), Err(HalError::AlreadyMapped));
                let whole = [range(0, 2 * SIZE_2M)];
                pt.discard_private(&mut mem, &whole, zero, || panic!(), |_| panic!()).unwrap();
                let untouched = pt.translate(&mem, SIZE_2M).unwrap();
                assert_eq!((untouched.0, untouched.1 & (NPT_EPT_SHARED | PTE_WRITABLE)), (zero, NPT_EPT_SHARED));

                // A huge view never executes, in a clone neither. Its pages do once it is split.
                let small = pt.encode_leaf(NestedPerms::RX, false).unwrap() | NPT_EPT_SHARED;
                let huge = pt.encode_leaf(NestedPerms::RO, true).unwrap() | NPT_EPT_SHARED | NPT_EPT_EXEC_4K;
                assert_eq!((untouched.1, pt.translate(&mem, 0)), (small, Some((zero, huge, true))));
                let mut clone = pt.clone_shared(&mut mem).unwrap();
                assert_eq!(clone.translate(&mem, 0), Some((zero, huge, true)));
                for _ in 0..2 { assert_eq!(clone.split_for_fetch(&mut mem, SIZE_4K), Ok(true)); }
                assert_eq!(clone.translate(&mem, SIZE_4K), Some((PhysAddr(zero.0 + SIZE_4K), small, false)));
                clone.teardown_all(&mut mem, |_, _, _| {});
                assert_eq!(pt.split_for_fetch(&mut mem, SIZE_2M + 2 * SIZE_4K), Ok(false));
                pt.map_zero(&mut mem, 2 * SIZE_2M, zero, true, false).unwrap();
                assert_eq!(pt.split_for_fetch(&mut mem, 2 * SIZE_2M), Ok(false));
                pt.split_2m(&mut mem, 2 * SIZE_2M).unwrap();
                assert_eq!(pt.split_for_fetch(&mut mem, 2 * SIZE_2M), Ok(false));

                // What the copy-on-write path does.
                let first = SIZE_2M - SIZE_4K;
                pt.split_2m(&mut mem, first).unwrap();
                let mut private = Vec::new();
                for (gpa, pa) in [(first, 0x60_0000), (SIZE_2M, 0x70_0000)] {
                    let (old, flags, _) = pt.translate(&mem, gpa).unwrap();
                    let new = pa | (flags & !NPT_EPT_SHARED) | PTE_WRITABLE;
                    pt.replace_leaf_4k(&mem, gpa, old.0 | flags, new).unwrap();
                    private.push(pt.translate(&mem, gpa).unwrap());
                }
                for bad in [range(1, SIZE_4K), range(0, 1), range(u64::MAX - SIZE_4K + 1, SIZE_4K), range(0, 2 << 40)] {
                    assert_eq!(pt.discard_private(&mut mem, &[whole[0], bad], zero, || panic!(), |_| panic!()), Err(HalError::InvalidArg));
                }
                assert_eq!(pt.discard_private(&mut mem, &whole, zero, || Err(HalError::Io), |_| panic!()), Err(HalError::Io));
                assert_eq!([first, SIZE_2M].map(|gpa| pt.translate(&mem, gpa).unwrap()), private[..]);

                let tables = mem.live_pt.clone();
                let flushed = core::cell::Cell::new(0);
                let mut freed = Vec::new();
                // The second range names a page of the first again.
                pt.discard_private(&mut mem, &[whole[0], range(first, SIZE_4K)], zero, || { flushed.set(flushed.get() + 1); Ok(()) }, |pa| {
                    assert_eq!(flushed.get(), 1);
                    freed.push(pa.0);
                }).unwrap();
                assert_eq!(freed, [0x60_0000, 0x70_0000]);
                assert_eq!(pt.translate(&mem, SIZE_2M), Some(untouched));
                assert_eq!(pt.translate(&mem, first).unwrap(), (zero, untouched.1, false));
                assert_eq!(pt.translate(&mem, SIZE_2M + SIZE_4K).unwrap().0, PhysAddr(0x50_0000));
                assert_eq!(pt.translate(&mem, SIZE_2M + 2 * SIZE_4K), None);
                assert_eq!(mem.live_pt, tables);

                // Untouched RAM costs a clone nothing and stays writable on demand.
                let mut clone = pt.clone_shared(&mut mem).unwrap();
                assert_eq!(clone.translate(&mem, SIZE_2M), Some(untouched));
                clone.teardown_all(&mut mem, |_, _, flags| assert_ne!(flags & NPT_EPT_SHARED, 0));
                pt.teardown_all(&mut mem, |_, _, flags| assert_ne!(flags & NPT_EPT_SHARED, 0));
                assert!(mem.live_pt.is_empty());
            }
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn assigned_bar_cache_types_traps_and_synchronous_revocation() {
        let gpa = (8 << 30) + SIZE_2M - SIZE_4K;
        let hpa = (12 << 30) + SIZE_2M - SIZE_4K;
        let len = SIZE_2M + 2 * SIZE_4K;
        let gap_end = len + SIZE_4K;
        let ranges = [
            NestedRange { gpa, hpa: PhysAddr(hpa), len },
            NestedRange { gpa: gpa + gap_end, hpa: PhysAddr(hpa + gap_end), len: 2 * SIZE_4K },
        ];
        for format in [NestedPtFormat::AmdNpt, NestedPtFormat::IntelEpt] {
            let mut mem = MockNestedPtMem::default();
            let mut pt = NestedPageTable::new(&mut mem, format, 40).unwrap();
            let (access, ad) = match format {
                NestedPtFormat::AmdNpt => (PTE_PRESENT | PTE_WRITABLE | PTE_USER | PTE_NX
                    | crate::paging::PTE_PCD | crate::paging::PTE_PWT, 3 << 5),
                NestedPtFormat::IntelEpt => (EPT_READ | EPT_WRITE | EPT_IPAT, 3 << 8),
            };
            let flags = access | NPT_EPT_SHARED | NPT_EPT_READONLY;
            assert!(is_mmio_frame(flags) && !is_shared_frame(flags));
            let mut flushes = 0;
            // SAFETY: synthetic device addresses and all table pages are
            // exclusively controlled by this test, with no live walkers.
            unsafe {
                pt.map_mmio_ranges(&mut mem, &ranges, true, || { flushes += 1; Ok(()) }).unwrap();
                assert_eq!(flushes, 1);
                for off in [0, SIZE_4K, SIZE_2M, len - 1, gap_end, gap_end + SIZE_4K] {
                    let huge = (SIZE_4K..SIZE_4K + SIZE_2M).contains(&off);
                    let bits = if huge { flags | PTE_HUGE } else { flags };
                    assert_eq!(pt.translate(&mem, gpa + off), Some((PhysAddr(hpa + off), bits, huge)));
                }
                for off in [len, gap_end - 1, gap_end + 2 * SIZE_4K] {
                    assert_eq!(pt.translate(&mem, gpa + off), None);
                }
                assert_eq!(pt.map_4k(&mut mem, gpa, PhysAddr(SIZE_2M), NestedPerms::RW), Err(HalError::AlreadyMapped));
                assert_eq!(pt.import_shared_frame(&mut mem, gpa, PhysAddr(SIZE_2M)), Err(HalError::AlreadyMapped));
                assert_eq!(pt.revoke_shared_frames(&mut mem, gpa, SIZE_4K, || panic!(), |_| panic!()), Err(HalError::NotMapped));
                assert_eq!(pt.private_ram_ranges(&mem, gpa, len), Err(HalError::InvalidArg));
                assert_eq!(pt.protect_range(&mut mem, gpa, len, NestedPerms::RWX, 0), Err(HalError::AlreadyMapped));
                assert_eq!(pt.split_2m(&mut mem, gpa + SIZE_4K), Err(HalError::AlreadyMapped));
                assert_eq!(pt.unmap_leaf(&mut mem, gpa), Err(HalError::AlreadyMapped));
                assert_eq!(pt.replace_leaf_4k(&mem, gpa, hpa | flags, 0), Err(hpa | flags));
                let live = mem.live_pt.clone();
                assert!(matches!(pt.clone_shared(&mut mem), Err(HalError::AlreadyMapped)));
                assert_eq!(mem.live_pt, live);

                let mut wrong = ranges;
                wrong[1].hpa.0 += SIZE_4K;
                assert_eq!(pt.revoke_mmio_ranges(&mut mem, &wrong, || panic!()), Err(HalError::NotMapped));
                let partial = NestedRange { gpa: gpa + SIZE_4K, hpa: PhysAddr(hpa + SIZE_4K), len: SIZE_4K };
                assert_eq!(pt.revoke_mmio_ranges(&mut mem, &[partial], || panic!()), Err(HalError::UnalignedAddress));
                let huge = pt.find_leaf(&mem, gpa + SIZE_4K).unwrap();
                mem.table_mut(huge.table)[huge.slot] |= ad;
                assert_eq!(pt.revoke_mmio_ranges(&mut mem, &ranges, || Err(HalError::Io)), Err(HalError::Io));
                assert_eq!(mem.live_pt, live);
                assert_eq!(pt.translate(&mem, gpa), Some((PhysAddr(hpa), flags, false)));
                assert_eq!(pt.translate(&mem, partial.gpa), Some((partial.hpa, flags | PTE_HUGE | ad, true)));
                assert_eq!(pt.translate(&mem, ranges[1].gpa), Some((ranges[1].hpa, flags, false)));
                pt.revoke_mmio_ranges(&mut mem, &ranges, || { flushes += 1; Ok(()) }).unwrap();
                assert_eq!(flushes, 2);
                assert_eq!(mem.live_pt.len(), 1);
                assert_eq!(pt.translate(&mem, gpa), None);
                assert_eq!(pt.translate(&mem, partial.gpa), None);
                assert_eq!(pt.translate(&mem, ranges[1].gpa), None);

                pt.map_mmio_ranges(&mut mem, &ranges, false, || Ok(())).unwrap();
                assert_eq!(pt.translate(&mem, partial.gpa), Some((partial.hpa, flags, false)));
                let mut devices = 0;
                pt.teardown_all(&mut mem, |_, huge, bits| {
                    assert!(!huge && is_mmio_frame(bits) && bits & NPT_EPT_SHARED != 0);
                    devices += 1;
                });
                assert_eq!(devices, 516);
                assert!(mem.live_pt.is_empty());
            }
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn assigned_bar_overlap_and_failed_publication_leave_original_tree() {
        let first = NestedRange { gpa: 8 << 30, hpa: PhysAddr(16 << 30), len: SIZE_2M };
        let second = NestedRange { gpa: 9 << 30, hpa: PhysAddr(17 << 30), len: SIZE_4K };
        for format in [NestedPtFormat::AmdNpt, NestedPtFormat::IntelEpt] {
            let mut mem = MockNestedPtMem::default();
            let mut pt = NestedPageTable::new(&mut mem, format, 40).unwrap();
            // SAFETY: only this test has access to the mock tables and backing.
            unsafe {
                pt.map_2m(&mut mem, 0, PhysAddr(2 * SIZE_2M), NestedPerms::RWX).unwrap();
                pt.import_shared_frame(&mut mem, SIZE_2M, PhysAddr(4 * SIZE_2M)).unwrap();
                let live = mem.live_pt.clone();
                for bad in [
                    NestedRange { len: 0, ..second },
                    NestedRange { gpa: 1 << 40, ..second },
                    NestedRange { hpa: PhysAddr(1 << 40), ..second },
                    NestedRange { hpa: PhysAddr(0), ..second },
                    NestedRange { hpa: PhysAddr(1), ..second },
                    NestedRange { gpa: u64::MAX - SIZE_4K + 1, ..second },
                    NestedRange { hpa: PhysAddr(u64::MAX - SIZE_4K + 1), ..second },
                ] {
                    assert_eq!(pt.map_mmio_ranges(&mut mem, &[first, bad], true, || panic!()), Err(HalError::InvalidArg));
                }
                for bad in [
                    NestedRange { gpa: SIZE_4K, ..second },
                    NestedRange { gpa: SIZE_2M, ..second },
                    NestedRange { hpa: PhysAddr(2 * SIZE_2M + SIZE_4K), ..second },
                    NestedRange { hpa: PhysAddr(4 * SIZE_2M), ..second },
                    NestedRange { hpa: pt.root_pa(), ..second },
                    NestedRange { gpa: first.gpa + SIZE_4K, ..second },
                    NestedRange { hpa: PhysAddr(first.hpa.0 + SIZE_4K), ..second },
                ] {
                    assert_eq!(pt.map_mmio_ranges(&mut mem, &[first, bad], true, || panic!()), Err(HalError::AlreadyMapped));
                }
                // First range needs a PD, second a separate PD and PT.
                for remaining in 0..3 {
                    mem.fail_after = Some(mem.frames.len() + remaining);
                    assert_eq!(pt.map_mmio_ranges(&mut mem, &[first, second], true, || panic!()), Err(HalError::OutOfMemory));
                    assert_eq!(mem.live_pt, live);
                    assert_eq!(pt.translate(&mem, first.gpa), None);
                    assert_eq!(pt.translate(&mem, second.gpa), None);
                }
                mem.fail_after = None;
                pt.map_4k(&mut mem, first.gpa, PhysAddr(6 * SIZE_2M), NestedPerms::RW).unwrap();
                pt.unmap_leaf(&mut mem, first.gpa).unwrap();
                let with_empty_pt = mem.live_pt.clone();
                assert_eq!(pt.map_mmio_ranges(&mut mem, &[first, second], true, || Err(HalError::Io)), Err(HalError::Io));
                assert_eq!(mem.live_pt, with_empty_pt);
                assert_eq!(pt.translate(&mem, first.gpa), None);
                assert_eq!(pt.translate(&mem, second.gpa), None);
                pt.map_mmio_ranges(&mut mem, &[first, second], true, || Ok(())).unwrap();
                assert!(!pt.translate(&mem, first.gpa).unwrap().2);
                pt.revoke_mmio_ranges(&mut mem, &[first, second], || Ok(())).unwrap();
                assert_eq!(mem.live_pt, live);
                assert_eq!(pt.translate(&mem, 0).unwrap().0, PhysAddr(2 * SIZE_2M));
                assert!(is_shared_frame(pt.translate(&mem, SIZE_2M).unwrap().1));
                pt.teardown_all(&mut mem, |_, _, bits| assert!(!is_mmio_frame(bits)));
                assert!(mem.live_pt.is_empty());
            }
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn private_dma_runs_require_complete_non_aliased_writable_ram() {
        let ram = 8 * SIZE_2M;
        let tail = SIZE_2M + SIZE_4K;
        let len = tail + SIZE_4K;
        for format in [NestedPtFormat::AmdNpt, NestedPtFormat::IntelEpt] {
            let mut mem = MockNestedPtMem::default();
            let mut pt = NestedPageTable::new(&mut mem, format, 40).unwrap();
            // SAFETY: all simulated translations remain inside the owned mock tree.
            unsafe {
                pt.map_2m(&mut mem, 0, PhysAddr(ram), NestedPerms::RWX).unwrap();
                pt.map_4k(&mut mem, tail, PhysAddr(6 * SIZE_2M), NestedPerms::RW).unwrap();
                assert_eq!(pt.private_ram_ranges(&mem, 0, len), Err(HalError::NotMapped));
                assert_eq!(pt.private_ram_ranges(&mem, SIZE_4K, SIZE_4K), Err(HalError::UnalignedAddress));
                pt.map_4k(&mut mem, SIZE_2M, PhysAddr(ram + SIZE_2M), NestedPerms::RW).unwrap();
                let huge = pt.find_leaf(&mem, 0).unwrap();
                let ad = if format == NestedPtFormat::AmdNpt { 3 << 5 } else { 3 << 8 };
                mem.table_mut(huge.table)[huge.slot] |= ad;
                assert_eq!(pt.private_ram_ranges(&mem, 0, len).unwrap(), [
                    NestedRange { gpa: 0, hpa: PhysAddr(ram), len: tail },
                    NestedRange { gpa: tail, hpa: PhysAddr(6 * SIZE_2M), len: SIZE_4K },
                ]);
                pt.map_4k(&mut mem, len, PhysAddr(ram + SIZE_4K), NestedPerms::RW).unwrap();
                assert_eq!(pt.private_ram_ranges(&mem, 0, len), Err(HalError::AlreadyMapped));
                assert_eq!(pt.private_ram_ranges(&mem, 0, len + SIZE_4K), Err(HalError::AlreadyMapped));
                pt.unmap_leaf(&mut mem, len).unwrap();
                pt.map_4k(&mut mem, len, pt.root_pa(), NestedPerms::RW).unwrap();
                assert_eq!(pt.private_ram_ranges(&mem, len, SIZE_4K), Err(HalError::AlreadyMapped));
                pt.unmap_leaf(&mut mem, len).unwrap();
                pt.import_shared_frame(&mut mem, len, PhysAddr(12 * SIZE_2M)).unwrap();
                assert_eq!(pt.private_ram_ranges(&mem, len, SIZE_4K), Err(HalError::InvalidArg));
                pt.protect_range(&mut mem, tail, SIZE_4K, NestedPerms::RO, 0).unwrap();
                assert_eq!(pt.private_ram_ranges(&mem, 0, len), Err(HalError::InvalidArg));
                pt.protect_range(&mut mem, 0, SIZE_2M, NestedPerms::RX, NPT_EPT_SHARED).unwrap();
                assert_eq!(pt.private_ram_ranges(&mem, 0, SIZE_2M), Err(HalError::InvalidArg));
                pt.teardown_all(&mut mem, |_, _, _| {});
                assert!(mem.live_pt.is_empty());
            }
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn nested_protect_whole_leaves_only() {
        for format in [NestedPtFormat::AmdNpt, NestedPtFormat::IntelEpt] {
            let mut mem = MockNestedPtMem::default();
            let mut pt = NestedPageTable::new(&mut mem, format, 48).unwrap();
            let small = SIZE_2M - SIZE_4K;
            unsafe {
                pt.map_4k(&mut mem, small, PhysAddr(0x10_0000), NestedPerms::RWX).unwrap();
                pt.map_2m(&mut mem, SIZE_2M, PhysAddr(0x40_0000), NestedPerms::RWX).unwrap();
                let before = pt.translate(&mem, small).unwrap();
                assert_eq!(pt.protect_range(&mut mem, small, 2 * SIZE_4K, NestedPerms::RX, NPT_EPT_SHARED),
                    Err(HalError::UnalignedAddress));
                assert_eq!(pt.translate(&mem, small), Some(before));
                let len = SIZE_4K + SIZE_2M;
                assert_eq!(pt.protect_range(&mut mem, small, len + SIZE_4K, NestedPerms::RX, NPT_EPT_SHARED),
                    Err(HalError::NotMapped));
                assert_eq!(pt.translate(&mem, small), Some(before));
                pt.protect_range(&mut mem, small, len, NestedPerms::RX, NPT_EPT_SHARED).unwrap();
                let flags = pt.encode_leaf(NestedPerms::RX, false).unwrap() | NPT_EPT_SHARED;
                assert_eq!(pt.translate(&mem, small + 3), Some((PhysAddr(0x10_0003), flags, false)));
                assert_eq!(pt.translate(&mem, SIZE_2M + 9), Some((PhysAddr(0x40_0009), flags | PTE_HUGE, true)));
                pt.protect_range(&mut mem, small, len, NestedPerms::RWX, 0).unwrap();
                assert_eq!(pt.translate(&mem, small), Some(before));
                pt.teardown_all(&mut mem, |_, _, flags| assert_eq!(flags & NPT_EPT_SHARED, 0));
            }
            assert!(mem.live_pt.is_empty());
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn nested_clone_split_and_replace_race() {
        for format in [NestedPtFormat::AmdNpt, NestedPtFormat::IntelEpt] {
            let mut mem = MockNestedPtMem::default();
            let mut template = NestedPageTable::new(&mut mem, format, 48).unwrap();
            let base = 0x40_0000;
            let gpa = 0x1a_4000;
            unsafe {
                template.map_2m(&mut mem, 0, PhysAddr(base), NestedPerms::RW).unwrap();
                template.map_4k(&mut mem, SIZE_2M, PhysAddr(0x80_0000), NestedPerms::RX).unwrap();
                let mut clone = template.clone_shared(&mut mem).unwrap();
                let (rom, flags, huge) = clone.translate(&mem, SIZE_2M).unwrap();
                assert_eq!((rom, huge), (PhysAddr(0x80_0000), false));
                assert_eq!(flags, template.encode_leaf(NestedPerms::RX, false).unwrap() | NPT_EPT_SHARED | NPT_EPT_READONLY);
                let shared = template.encode_leaf(NestedPerms::RO, false).unwrap() | NPT_EPT_SHARED;
                let before = clone.translate(&mem, gpa + 37).unwrap();
                assert_eq!(before, (PhysAddr(base + gpa + 37), shared | PTE_HUGE, true));
                mem.fail_after = Some(mem.frames.len());
                assert_eq!(clone.split_2m(&mut mem, gpa), Err(HalError::OutOfMemory));
                assert_eq!(clone.translate(&mem, gpa + 37), Some(before));
                mem.fail_after = None;
                let count = mem.live_pt.len();
                clone.split_2m(&mut mem, gpa + 37).unwrap();
                clone.split_2m(&mut mem, gpa).unwrap();
                assert_eq!(mem.live_pt.len(), count + 1);
                for i in 0..512 {
                    let offset = i * SIZE_4K + 37;
                    assert_eq!(clone.translate(&mem, offset), Some((PhysAddr(base + offset), shared, false)));
                }

                let original = (base + gpa) | shared;
                let private = template.encode_leaf(NestedPerms::RW, false).unwrap();
                let winner = 0x90_0000 | private;
                assert_eq!(clone.replace_leaf_4k(&mem, gpa, original, winner), Ok(()));
                assert_eq!(clone.replace_leaf_4k(&mem, gpa, original, 0x91_0000 | private), Err(winner));
                assert_eq!(clone.translate(&mem, gpa), Some((PhysAddr(0x90_0000), private, false)));
                assert_eq!(template.translate(&mem, gpa), Some((PhysAddr(base + gpa), private | PTE_HUGE, true)));

                // Freezing a clone again must preserve the difference between
                // inherited CoW RAM, newly private RAM and immutable ROM.
                let mut next = clone.clone_shared(&mut mem).unwrap();
                assert_eq!(next.translate(&mem, 0), Some((PhysAddr(base), shared, false)));
                assert_eq!(next.translate(&mem, gpa), Some((PhysAddr(0x90_0000), shared, false)));
                assert_eq!(next.translate(&mem, SIZE_2M), Some((rom, flags, huge)));
                next.teardown_all(&mut mem, |_, _, bits| assert_ne!(bits & NPT_EPT_SHARED, 0));
                clone.teardown_all(&mut mem, |_, _, _| {});
                template.teardown_all(&mut mem, |_, _, _| {});
            }
            assert!(mem.live_pt.is_empty());
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn npt_split_reclaims_lost_cas_and_preserves_accessed() {
        let mut mem = MockNestedPtMem::default();
        let mut template = NestedPageTable::new(&mut mem, NestedPtFormat::AmdNpt, 48).unwrap();
        unsafe {
            template.map_2m(&mut mem, 0, PhysAddr(0x40_0000), NestedPerms::RWX).unwrap();
            let mut clone = template.clone_shared(&mut mem).unwrap();
            let frames = mem.frames.len();
            mem.set_accessed_on_alloc = clone.find_leaf(&mem, 0);
            clone.split_2m(&mut mem, 0).unwrap();
            assert_eq!(mem.frames.len(), frames + 2);
            assert_eq!(mem.live_pt.len(), frames + 1);
            let flags = clone.encode_leaf(NestedPerms::RX, false).unwrap() | NPT_EPT_SHARED | (1 << 5);
            assert_eq!(clone.translate(&mem, SIZE_4K), Some((PhysAddr(0x40_1000), flags, false)));
            clone.teardown_all(&mut mem, |_, _, _| {});
            template.teardown_all(&mut mem, |_, _, _| {});
        }
        assert!(mem.live_pt.is_empty());
    }

    #[test]
    #[allow(unsafe_code)]
    fn nested_clone_teardown_and_allocation_rollback() {
        for format in [NestedPtFormat::AmdNpt, NestedPtFormat::IntelEpt] {
            for template_first in [false, true] {
                for private in [false, true] {
                    let mut mem = MockNestedPtMem::default();
                    let mut template = NestedPageTable::new(&mut mem, format, 48).unwrap();
                    let mut live = BTreeSet::from([(0x40_0000, true), (0x80_0000, false)]);
                    unsafe {
                        template.map_2m(&mut mem, 0, PhysAddr(0x40_0000), NestedPerms::RWX).unwrap();
                        template.map_4k(&mut mem, SIZE_2M, PhysAddr(0x80_0000), NestedPerms::RO).unwrap();
                        let original_tables = mem.live_pt.clone();
                        for budget in 0..original_tables.len() {
                            mem.fail_after = Some(mem.frames.len() + budget);
                            assert!(matches!(template.clone_shared(&mut mem), Err(HalError::OutOfMemory)));
                            assert_eq!(mem.live_pt, original_tables);
                        }
                        mem.fail_after = None;
                        let mut a = template.clone_shared(&mut mem).unwrap();
                        let mut b = template.clone_shared(&mut mem).unwrap();
                        // An early template drop must defer every backing free until both clones retire.
                        let mut deferred = BTreeSet::new();
                        if template_first {
                            template.teardown_all(&mut mem, |pa, huge, flags| {
                                assert_eq!(flags & NPT_EPT_SHARED, 0);
                                assert!(deferred.insert((pa.0, huge)));
                            });
                            assert_eq!(deferred, live);
                        }
                        if private {
                            a.split_2m(&mut mem, 0).unwrap();
                            let (pa, flags, _) = a.translate(&mem, 0).unwrap();
                            let new = 0x90_0000 | a.encode_leaf(NestedPerms::RWX, false).unwrap();
                            assert!(live.insert((new & PTE_ADDR_MASK, false)));
                            a.replace_leaf_4k(&mem, 0, pa.0 | flags, new).unwrap();
                        }
                        for pt in [&mut a, &mut b] {
                            pt.teardown_all(&mut mem, |pa, huge, flags| {
                                if flags & NPT_EPT_SHARED == 0 {
                                    assert!(live.remove(&(pa.0, huge)));
                                }
                            });
                            assert_eq!(live.len(), 2);
                        }
                        if template_first {
                            for frame in deferred {
                                assert!(live.remove(&frame));
                            }
                        } else {
                            template.teardown_all(&mut mem, |pa, huge, flags| {
                                assert_eq!(flags & NPT_EPT_SHARED, 0);
                                assert!(live.remove(&(pa.0, huge)));
                            });
                        }
                    }
                    assert!(live.is_empty());
                    assert!(mem.live_pt.is_empty());
                }
            }
        }
    }

    #[test]
    #[allow(unsafe_code)]
    fn npt_4level_map_huge_translate_teardown() {
        let mut mem = MockNestedPtMem::default();
        let mut npt = NestedPageTable::new(&mut mem, NestedPtFormat::AmdNpt, 48).unwrap();

        let hpa_4k = PhysAddr(0x0012_3000);
        let hpa_ro = PhysAddr(0x0012_4000);
        let hpa_2m = PhysAddr(0x0040_0000);
        let mut backing_live: BTreeSet<(u64, bool)> = BTreeSet::new();
        backing_live.insert((hpa_4k.0, false));
        backing_live.insert((hpa_ro.0, false));
        backing_live.insert((hpa_2m.0, true));

        unsafe {
            npt.map_4k(&mut mem, 0x0000_7000, hpa_4k, NestedPerms::RWX).unwrap();
            npt.map_4k(&mut mem, 0x0000_8000, hpa_ro, NestedPerms::from_vm_mem_flags(VM_MEM_READ | VM_MEM_WRITE | VM_MEM_READONLY_ROM).unwrap())
                .unwrap();
            npt.map_2m(&mut mem, 0x0020_0000, hpa_2m, NestedPerms::RWX).unwrap();

            // Verify PTE_USER (bit 2) is set at EVERY level from PML4 down to leaf!
            let pml4e = mem.table_ref(npt.root_pa())[0];
            assert_ne!(pml4e & PTE_USER, 0, "PML4E must have USER bit set");
            let pdpt = PhysAddr(pml4e & PTE_ADDR_MASK);
            let pdpte = mem.table_ref(pdpt)[0];
            assert_ne!(pdpte & PTE_USER, 0, "PDPTE must have USER bit set");
            let pd = PhysAddr(pdpte & PTE_ADDR_MASK);
            let pde_pt = mem.table_ref(pd)[0];
            assert_ne!(pde_pt & PTE_USER, 0, "non-leaf PDE must have USER bit set");
            let pde_2m = mem.table_ref(pd)[1];
            assert_eq!(pde_2m & (PTE_PRESENT | PTE_WRITABLE | PTE_USER | PTE_HUGE | PTE_NX), PTE_PRESENT | PTE_WRITABLE | PTE_USER | PTE_HUGE);

            // Translate 4 KiB RWX, 4 KiB RO ROM, and 2 MiB huge page.
            let (pa, flags, huge) = npt.translate(&mem, 0x0000_7345).unwrap();
            assert_eq!((pa, huge), (PhysAddr(0x0012_3345), false));
            assert_eq!(flags, PTE_PRESENT | PTE_WRITABLE | PTE_USER);

            let (pa_ro, flags_ro, huge_ro) = npt.translate(&mem, 0x0000_8ABC).unwrap();
            assert_eq!((pa_ro, huge_ro), (PhysAddr(0x0012_4ABC), false));
            assert_eq!(flags_ro, PTE_PRESENT | PTE_USER | PTE_NX, "RO ROM clears W and sets NX");

            let (pa_2m, flags_2m, huge_2m) = npt.translate(&mem, 0x0031_2345).unwrap();
            assert_eq!((pa_2m, huge_2m), (PhysAddr(0x0051_2345), true));
            assert_eq!(flags_2m, PTE_PRESENT | PTE_WRITABLE | PTE_USER | PTE_HUGE);

            // Unmapped GPA returns None.
            assert_eq!(npt.translate(&mem, 0xD000_0000), None);

            // Overlaps & invalid arguments fail cleanly.
            assert_eq!(npt.map_4k(&mut mem, 0x0000_7000, PhysAddr(0x9000), NestedPerms::RWX), Err(HalError::AlreadyMapped));
            assert_eq!(npt.map_4k(&mut mem, 0x0020_1000, PhysAddr(0x9000), NestedPerms::RWX), Err(HalError::AlreadyMapped));
            assert_eq!(npt.map_2m(&mut mem, 0x0000_0000, PhysAddr(0x60_0000), NestedPerms::RWX), Err(HalError::AlreadyMapped));
            assert_eq!(npt.map_4k(&mut mem, 0x0000_7001, PhysAddr(0x9000), NestedPerms::RWX), Err(HalError::UnalignedAddress));
            assert_eq!(npt.map_2m(&mut mem, 0x0010_0000, PhysAddr(0x60_0000), NestedPerms::RWX), Err(HalError::UnalignedAddress));
            assert_eq!(npt.map_4k(&mut mem, 1u64 << 48, PhysAddr(0x9000), NestedPerms::RWX), Err(HalError::InvalidArg));

            // Teardown frees 100% of PT frames and backing frames.
            npt.teardown_all(&mut mem, |pa, is_huge, _| {
                assert!(backing_live.remove(&(pa.0, is_huge)), "unexpected freed backing frame {:#x} huge={}", pa.0, is_huge);
            });
        }
        assert!(mem.live_pt.is_empty(), "leaked {} NPT frames", mem.live_pt.len());
        assert!(backing_live.is_empty(), "leaked {} backing frames", backing_live.len());
    }

    #[test]
    #[allow(unsafe_code)]
    fn ept_4level_map_huge_translate_teardown() {
        let mut mem = MockNestedPtMem::default();
        let mut ept = NestedPageTable::new(&mut mem, NestedPtFormat::IntelEpt, 46).unwrap();

        assert_eq!(ept.eptp(), (ept.root_pa().0 & !0xFFF) | (3 << 3) | 6);

        let hpa_4k = PhysAddr(0x0080_1000);
        let hpa_rom = PhysAddr(0x0080_2000);
        let hpa_2m = PhysAddr(0x00A0_0000);
        let mut backing_live: BTreeSet<(u64, bool)> = BTreeSet::new();
        backing_live.insert((hpa_4k.0, false));
        backing_live.insert((hpa_rom.0, false));
        backing_live.insert((hpa_2m.0, true));

        unsafe {
            ept.map_4k(&mut mem, 0x0001_0000, hpa_4k, NestedPerms::RWX).unwrap();
            ept.map_4k(
                &mut mem,
                0x0001_1000,
                hpa_rom,
                NestedPerms::from_vm_mem_flags(VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC | VM_MEM_READONLY_ROM).unwrap(),
            )
            .unwrap();
            ept.map_2m(&mut mem, 0x0040_0000, hpa_2m, NestedPerms::RWX).unwrap();

            // Non-leaves have R|W|X (0b111) only (no MT/IPAT/PS).
            let pml4e = mem.table_ref(ept.root_pa())[0];
            assert_eq!(pml4e & !PTE_ADDR_MASK, EPT_READ | EPT_WRITE | EPT_EXEC);
            let pdpt = PhysAddr(pml4e & PTE_ADDR_MASK);
            let pdpte = mem.table_ref(pdpt)[0];
            assert_eq!(pdpte & !PTE_ADDR_MASK, EPT_READ | EPT_WRITE | EPT_EXEC);
            let pd = PhysAddr(pdpte & PTE_ADDR_MASK);
            let pde_pt = mem.table_ref(pd)[0];
            assert_eq!(pde_pt & !PTE_ADDR_MASK, EPT_READ | EPT_WRITE | EPT_EXEC);

            // Leaf entries have WB (6<<3) | IPAT (1<<6) and exact R/W/X bits.
            let (pa, flags, huge) = ept.translate(&mem, 0x0001_0789).unwrap();
            assert_eq!((pa, huge), (PhysAddr(0x0080_1789), false));
            assert_eq!(flags, EPT_READ | EPT_WRITE | EPT_EXEC | EPT_MT_WB | EPT_IPAT);

            let (pa_rom, flags_rom, huge_rom) = ept.translate(&mem, 0x0001_1004).unwrap();
            assert_eq!((pa_rom, huge_rom), (PhysAddr(0x0080_2004), false));
            assert_eq!(flags_rom, EPT_READ | EPT_EXEC | EPT_MT_WB | EPT_IPAT, "RO ROM clears EPT_WRITE");

            let (pa_2m, flags_2m, huge_2m) = ept.translate(&mem, 0x0055_4321).unwrap();
            assert_eq!((pa_2m, huge_2m), (PhysAddr(0x00B5_4321), true));
            assert_eq!(flags_2m, EPT_READ | EPT_WRITE | EPT_EXEC | EPT_MT_WB | EPT_IPAT | EPT_HUGE);

            // Bounds (phys_addr_bits = 46) and overlaps rejected.
            assert_eq!(ept.map_4k(&mut mem, 1u64 << 46, PhysAddr(0x9000), NestedPerms::RWX), Err(HalError::InvalidArg));
            assert_eq!(ept.map_4k(&mut mem, 0x0040_2000, PhysAddr(0x9000), NestedPerms::RWX), Err(HalError::AlreadyMapped));

            // Teardown returns 0 leaked frames.
            ept.teardown_all(&mut mem, |pa, is_huge, _| {
                assert!(backing_live.remove(&(pa.0, is_huge)), "unexpected freed backing frame {:#x} huge={}", pa.0, is_huge);
            });
        }
        assert!(mem.live_pt.is_empty(), "leaked {} EPT frames", mem.live_pt.len());
        assert!(backing_live.is_empty(), "leaked {} backing frames", backing_live.len());
    }
}
