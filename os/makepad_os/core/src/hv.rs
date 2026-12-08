//! Hardware hypervisor ABI, AMD VMCB / Intel VMCS layout definitions, and 4-level NPT / EPT
//! page-table walkers.
//!
//! Pure `no_std`, allocation-free, shared identically between the kernel, host unit tests,
//! and the userspace VMM (`os/makepad_os/vmm`).
#![deny(unsafe_code)]

use crate::hal::{HalError, PhysAddr};
use crate::paging::{PageTableMem, PTE_ADDR_MASK, PTE_HUGE, PTE_NX, PTE_PRESENT, PTE_USER, PTE_WRITABLE};

// ---------------------------------------------------------------------------------------------
// Shared Hypervisor ABI (KernelPalTable v6)
// ---------------------------------------------------------------------------------------------

pub const HV_ABI_VERSION: u32 = 1;
pub const HV_MAX_VMS: usize = 16;
pub const HV_MAX_VCPUS_PER_VM: usize = 8;
pub const HV_MAX_MEM_SLOTS: usize = 16;

/// `HvCaps::features` capability bits.
pub const HV_FEAT_NESTED_PAGING: u64 = 1 << 0;
pub const HV_FEAT_HUGE_2M: u64 = 1 << 1;
pub const HV_FEAT_NRIPS_OR_DECODE: u64 = 1 << 2;
pub const HV_FEAT_VPID_OR_ASID_FLUSH: u64 = 1 << 3;
pub const HV_FEAT_UNRESTRICTED_GUEST: u64 = 1 << 4;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HvBackendKind {
    None = 0,
    AmdSvm = 1,
    IntelVmx = 2,
    Arm64El2 = 3,
}

impl HvBackendKind {
    pub const fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::AmdSvm,
            2 => Self::IntelVmx,
            3 => Self::Arm64El2,
            _ => Self::None,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HvCaps {
    pub abi_version: u32,
    pub backend: u32, // HvBackendKind
    pub max_vcpus: u32,
    pub max_asid_or_vpid: u32,
    pub features: u64, // bit 0: NPT/EPT, bit 1: 2MiB huge pages, bit 2: NRIPS/DecodeAssists, bit 3: VPID/FlushByAsid
    pub phys_addr_bits: u32,
    pub _pad: u32,
}
const _: () = assert!(core::mem::size_of::<HvCaps>() == 32);

/// Flags for `vm_map_mem`.
pub const VM_MEM_READ: u32 = 1 << 0;
pub const VM_MEM_WRITE: u32 = 1 << 1;
pub const VM_MEM_EXEC: u32 = 1 << 2;
/// Guest RO (NPT/EPT write bit clear); host RW during load.
pub const VM_MEM_READONLY_ROM: u32 = 1 << 3;
pub const VM_MEM_VALID_MASK: u32 = VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC | VM_MEM_READONLY_ROM;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VcpuRegs {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rsp: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub rflags: u64,
}
const _: () = assert!(core::mem::size_of::<VcpuRegs>() == 144);

impl VcpuRegs {
    /// Reads a GPR by canonical x86_64 register encoding (0=RAX, 1=RCX, 2=RDX, 3=RBX, 4=RSP,
    /// 5=RBP, 6=RSI, 7=RDI, 8..=15=R8..=R15).
    pub const fn get_gpr(&self, reg: u8) -> u64 {
        match reg & 0xF {
            0 => self.rax,
            1 => self.rcx,
            2 => self.rdx,
            3 => self.rbx,
            4 => self.rsp,
            5 => self.rbp,
            6 => self.rsi,
            7 => self.rdi,
            8 => self.r8,
            9 => self.r9,
            10 => self.r10,
            11 => self.r11,
            12 => self.r12,
            13 => self.r13,
            14 => self.r14,
            _ => self.r15,
        }
    }

    /// Writes a GPR by canonical x86_64 register encoding.
    pub fn set_gpr(&mut self, reg: u8, val: u64) {
        match reg & 0xF {
            0 => self.rax = val,
            1 => self.rcx = val,
            2 => self.rdx = val,
            3 => self.rbx = val,
            4 => self.rsp = val,
            5 => self.rbp = val,
            6 => self.rsi = val,
            7 => self.rdi = val,
            8 => self.r8 = val,
            9 => self.r9 = val,
            10 => self.r10 = val,
            11 => self.r11 = val,
            12 => self.r12 = val,
            13 => self.r13 = val,
            14 => self.r14 = val,
            _ => self.r15 = val,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VcpuSegment {
    pub base: u64,
    pub limit: u32,
    pub selector: u16,
    /// Canonical SVM 12-bit segment attribute format; VMX converts on load/store.
    pub attrib: u16,
}
const _: () = assert!(core::mem::size_of::<VcpuSegment>() == 16);

impl VcpuSegment {
    /// Converts canonical SVM 12-bit segment attributes to Intel VMX 32-bit access rights.
    pub const fn to_vmx_ar(self) -> u32 {
        svm_attrib_to_vmx_ar(self.attrib)
    }

    /// Converts Intel VMX 32-bit access rights to canonical SVM 12-bit segment attributes.
    pub const fn from_vmx_ar(base: u64, limit: u32, selector: u16, ar: u32) -> Self {
        Self { base, limit, selector, attrib: vmx_ar_to_svm_attrib(ar) }
    }
}

/// Converts AMD SVM 12-bit segment attributes (`[11:8]=G,D/B,L,AVL`, `[7:0]=P,DPL,S,Type`)
/// into Intel VMX 32-bit access rights (`bit 16 = Unusable`, `[15:12]=G,D/B,L,AVL`, `[7:0]=P,DPL,S,Type`).
pub const fn svm_attrib_to_vmx_ar(attrib: u16) -> u32 {
    if attrib & (1 << 7) == 0 {
        1 << 16 // unusable
    } else {
        let a = attrib as u32;
        (a & 0xFF) | ((a & 0x0F00) << 4)
    }
}

/// Converts Intel VMX 32-bit segment access rights into canonical AMD SVM 12-bit attributes.
pub const fn vmx_ar_to_svm_attrib(ar: u32) -> u16 {
    if ar & (1 << 16) != 0 {
        0
    } else {
        ((ar & 0xFF) | ((ar >> 4) & 0x0F00)) as u16
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VcpuDtable {
    pub base: u64,
    pub limit: u16,
    pub _pad: [u16; 3],
}
const _: () = assert!(core::mem::size_of::<VcpuDtable>() == 16);

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VcpuSregs {
    pub cs: VcpuSegment,
    pub ds: VcpuSegment,
    pub es: VcpuSegment,
    pub fs: VcpuSegment,
    pub gs: VcpuSegment,
    pub ss: VcpuSegment,
    pub tr: VcpuSegment,
    pub ldt: VcpuSegment,
    pub gdt: VcpuDtable,
    pub idt: VcpuDtable,
    pub cr0: u64,
    pub cr2: u64,
    pub cr3: u64,
    pub cr4: u64,
    pub cr8: u64,
    pub efer: u64,
    pub apic_base: u64,
    pub pat: u64,
    pub star: u64,
    pub lstar: u64,
    pub cstar: u64,
    pub sfmask: u64,
    pub kernel_gs_base: u64,
    pub sysenter_cs: u64,
    pub sysenter_esp: u64,
    pub sysenter_eip: u64,
}
const _: () = assert!(core::mem::size_of::<VcpuSregs>() == 288);

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcpuExitReason {
    None = 0,
    IoIn = 1,
    IoOut = 2,
    MmioRead = 3,
    MmioWrite = 4,
    Hlt = 5,
    Cpuid = 6,
    Rdmsr = 7,
    Wrmsr = 8,
    /// Triple fault / invalid guest state.
    Shutdown = 9,
    /// Guest became interruptible after `request_irq_window`.
    IrqWindowOpen = 10,
    /// Host kick / timeslice preemption (resumable immediately).
    Interrupted = 11,
    /// Unexpected VMEXIT code in `raw_exit_code`.
    InternalError = 12,
}

/// Shared in/out struct passed to `vm_vcpu_run`.
///
/// For `IoIn` / `MmioRead` / `Cpuid` / `Rdmsr`, userspace writes the result into `data`
/// (and `data_hi` for `Cpuid`) and calls `vm_vcpu_run` again with `complete_pending = 1`;
/// the kernel writes `data` into the destination register and advances RIP.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VcpuRunState {
    pub exit_reason: u32,       // VcpuExitReason
    pub access_size: u8,        // 1, 2, 4, or 8 bytes for Io*/Mmio*
    pub complete_pending: u8,   // IN: 1 when userspace fulfilled IoIn/MmioRead/Cpuid/Rdmsr
    pub request_irq_window: u8, // IN: 1 if userspace has a queued IRQ waiting for IF=1
    pub ready_for_irq: u8,      // OUT: 1 if guest RFLAGS.IF==1 && !interrupt_shadow
    pub gpa_or_port: u64,       // port (Io*), GPA (Mmio*), MSR index (Rdmsr/Wrmsr), leaf (Cpuid)
    pub data: u64,              // OUT on write / IN on read completion (or eax:ebx on Cpuid)
    pub data_hi: u64,           // Cpuid ecx:edx
    pub raw_exit_code: u64,     // SVM EXITCODE / VMX basic+qual
    pub raw_exit_info1: u64,
    pub raw_exit_info2: u64,
    pub guest_rip: u64,
}
const _: () = assert!(core::mem::size_of::<VcpuRunState>() == 64);

/// `vm_vcpu_ctl` opcodes (keeps `KernelPalTable` compact).
pub const VCPU_CTL_QUERY_CAPS: u32 = 0; // vm_id ignored; arg_ptr = *mut HvCaps
pub const VCPU_CTL_CREATE: u32 = 1; // creates vcpu_id (0..HV_MAX_VCPUS_PER_VM)
pub const VCPU_CTL_GET_REGS: u32 = 2; // arg_ptr = *mut VcpuRegs
pub const VCPU_CTL_SET_REGS: u32 = 3; // arg_ptr = *const VcpuRegs
pub const VCPU_CTL_GET_SREGS: u32 = 4; // arg_ptr = *mut VcpuSregs
pub const VCPU_CTL_SET_SREGS: u32 = 5; // arg_ptr = *const VcpuSregs
pub const VCPU_CTL_KICK: u32 = 6; // wakes a running vCPU out of VMRUN/VMRESUME

pub const IRQ_KIND_INTR: u8 = 0;
pub const IRQ_KIND_NMI: u8 = 2;
pub const IRQ_KIND_EXCEPTION: u8 = 3;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IrqInject {
    pub vector: u8, // 0..=255
    pub kind: u8,   // 0 = External INTR, 2 = NMI, 3 = Exception
    pub has_error_code: u8,
    pub _pad: u8,
    pub error_code: u32,
}
const _: () = assert!(core::mem::size_of::<IrqInject>() == 8);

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
        self.map_leaf(mem, gpa, hpa, perms, false)
    }

    /// Maps one 2 MiB huge guest physical page `gpa -> hpa`. O(3) table walk.
    ///
    /// # Safety
    /// `mem` must own the page-table frames referenced by `self.root_pa`.
    #[allow(unsafe_code)]
    pub unsafe fn map_2m<M: PageTableMem>(&mut self, mem: &mut M, gpa: u64, hpa: PhysAddr, perms: NestedPerms) -> Result<(), HalError> {
        self.map_leaf(mem, gpa, hpa, perms, true)
    }

    #[allow(unsafe_code)]
    unsafe fn map_leaf<M: PageTableMem>(&mut self, mem: &mut M, gpa: u64, hpa: PhysAddr, perms: NestedPerms, huge_2m: bool) -> Result<(), HalError> {
        if self.root_pa.0 == 0 {
            return Err(HalError::InvalidArg);
        }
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
        let leaf_bits = self.encode_leaf(perms, huge_2m)?;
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
    pub unsafe fn unmap_leaf<M: PageTableMem>(&mut self, mem: &mut M, gpa: u64) -> Result<(PhysAddr, bool), HalError> {
        if self.root_pa.0 == 0 || gpa >= self.max_gpa() {
            return Err(HalError::NotMapped);
        }
        let mut table = self.root_pa;
        let mut level = 3usize;
        loop {
            let slot = pt_index(gpa, level);
            let entry = mem.table_ref(table)[slot];
            if !self.entry_present(entry) {
                return Err(HalError::NotMapped);
            }
            if level == 0 || (level == 1 && self.entry_huge(entry)) {
                let is_huge = level == 1;
                let size = if is_huge { SIZE_2M } else { SIZE_4K };
                if gpa % size != 0 {
                    return Err(HalError::UnalignedAddress);
                }
                mem.table_mut(table)[slot] = 0;
                return Ok((PhysAddr(entry & PTE_ADDR_MASK & !(size - 1)), is_huge));
            }
            if level == 2 && self.entry_huge(entry) {
                return Err(HalError::Unsupported);
            }
            table = PhysAddr(entry & PTE_ADDR_MASK);
            level -= 1;
        }
    }

    /// Translates `gpa` to `(hpa, raw_leaf_flags, is_huge)`. O(4) walk.
    ///
    /// # Safety
    /// `mem` must own the page-table frames referenced by `self.root_pa`.
    #[allow(unsafe_code)]
    pub unsafe fn translate<M: PageTableMem>(&self, mem: &M, gpa: u64) -> Option<(PhysAddr, u64, bool)> {
        if self.root_pa.0 == 0 || gpa >= self.max_gpa() {
            return None;
        }
        let mut table = self.root_pa;
        let mut level = 3usize;
        loop {
            let slot = pt_index(gpa, level);
            let entry = mem.table_ref(table)[slot];
            if !self.entry_present(entry) {
                return None;
            }
            if level == 0 || (level < 3 && self.entry_huge(entry)) {
                let size = 1u64 << (12 + 9 * level);
                let base = entry & PTE_ADDR_MASK & !(size - 1);
                return Some((PhysAddr(base + (gpa & (size - 1))), entry & !PTE_ADDR_MASK, level > 0));
            }
            table = PhysAddr(entry & PTE_ADDR_MASK);
            level -= 1;
        }
    }

    /// Recursive post-order teardown: invokes `free_leaf(hpa, is_huge_2m)` for every mapped leaf
    /// backing frame and frees every page-table frame (levels 0..=3, including the root) through
    /// `mem.free_pt_frame`. Guarantees 0 leaked frames on `vm_destroy`.
    ///
    /// # Safety
    /// No vCPU may still be referencing `self.root_pa` (caller must flush NPT/EPT first).
    #[allow(unsafe_code)]
    pub unsafe fn teardown_all<M: PageTableMem>(&mut self, mem: &mut M, mut free_leaf: impl FnMut(PhysAddr, bool)) {
        if self.root_pa.0 == 0 {
            return;
        }
        let root = self.root_pa;
        self.root_pa = PhysAddr(0);
        self.teardown_level(mem, root, 3, &mut free_leaf);
        mem.free_pt_frame(root);
    }

    #[allow(unsafe_code)]
    unsafe fn teardown_level<M: PageTableMem>(&self, mem: &mut M, table: PhysAddr, level: usize, free_leaf: &mut dyn FnMut(PhysAddr, bool)) {
        for slot in 0..512 {
            let entry = mem.table_ref(table)[slot];
            if !self.entry_present(entry) {
                continue;
            }
            mem.table_mut(table)[slot] = 0;
            if level == 0 {
                free_leaf(PhysAddr(entry & PTE_ADDR_MASK), false);
            } else if level == 1 && self.entry_huge(entry) {
                free_leaf(PhysAddr(entry & PTE_ADDR_MASK & !(SIZE_2M - 1)), true);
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
    use core::mem::{offset_of, size_of};
    use std::boxed::Box;
    use std::collections::BTreeSet;
    use std::vec::Vec;

    #[derive(Default)]
    struct MockNestedPtMem {
        frames: Vec<Box<[u64; 512]>>,
        live_pt: BTreeSet<u64>,
    }

    #[allow(unsafe_code)]
    impl PageTableMem for MockNestedPtMem {
        fn alloc_zeroed_pt_frame(&mut self) -> Option<PhysAddr> {
            self.frames.push(Box::new([0; 512]));
            let pa = (self.frames.len() as u64) << 12;
            assert!(self.live_pt.insert(pa));
            Some(PhysAddr(pa))
        }
        fn free_pt_frame(&mut self, pa: PhysAddr) {
            assert!(self.live_pt.remove(&pa.0), "double-free or unknown PT frame {:#x}", pa.0);
        }
        unsafe fn table_mut(&mut self, pa: PhysAddr) -> &mut [u64; 512] {
            assert!(self.live_pt.contains(&pa.0), "use-after-free PT frame {:#x}", pa.0);
            &mut self.frames[(pa.0 >> 12) as usize - 1]
        }
        unsafe fn table_ref(&self, pa: PhysAddr) -> &[u64; 512] {
            assert!(self.live_pt.contains(&pa.0), "use-after-free PT frame {:#x}", pa.0);
            &self.frames[(pa.0 >> 12) as usize - 1]
        }
    }

    #[test]
    fn hv_abi_v6_layout_and_offsets() {
        assert!(KERNEL_PAL_VERSION >= 6);
        assert!(size_of::<KernelPalTable>() >= 688);
        assert!(size_of::<KernelPalTable>() >= 144 + 68 * 8);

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

        // Shared HV structs.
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
            npt.teardown_all(&mut mem, |pa, is_huge| {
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
            ept.teardown_all(&mut mem, |pa, is_huge| {
                assert!(backing_live.remove(&(pa.0, is_huge)), "unexpected freed backing frame {:#x} huge={}", pa.0, is_huge);
            });
        }
        assert!(mem.live_pt.is_empty(), "leaked {} EPT frames", mem.live_pt.len());
        assert!(backing_live.is_empty(), "leaked {} backing frames", backing_live.len());
    }
}
