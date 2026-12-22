pub const HV_ABI_VERSION: u32 = 2;
pub const HV_MAX_VMS: usize = 16;
pub const HV_MAX_VCPUS_PER_VM: usize = 32;
pub const HV_MAX_MEM_SLOTS: usize = 16;

/// Maximum size of a single guest memory slot. The kernel's GuestRam arena spans 4 TiB.
/// Set MAKEPAD_OS_HV_MAX_MEM_SLOT_GIB when building the kernel and host together.
pub const HV_MAX_MEM_SLOT_BYTES: u64 = match option_env!("MAKEPAD_OS_HV_MAX_MEM_SLOT_GIB") {
    None => 64 << 30,
    Some(gib) => {
        let digits = gib.as_bytes();
        let mut size = 0u64;
        let mut i = 0;
        while i < digits.len() {
            let digit = digits[i];
            assert!(digit >= b'0' && digit <= b'9', "MAKEPAD_OS_HV_MAX_MEM_SLOT_GIB must be decimal");
            size = size * 10 + (digit - b'0') as u64;
            assert!(size <= 4096, "MAKEPAD_OS_HV_MAX_MEM_SLOT_GIB exceeds the GuestRam arena");
            i += 1;
        }
        assert!(size > 0, "MAKEPAD_OS_HV_MAX_MEM_SLOT_GIB must be positive");
        size << 30
    }
};

/// `HvCaps::features` capability bits.
pub const HV_FEAT_NESTED_PAGING: u64 = 1 << 0;
pub const HV_FEAT_HUGE_2M: u64 = 1 << 1;
pub const HV_FEAT_NRIPS_OR_DECODE: u64 = 1 << 2;
pub const HV_FEAT_VPID_OR_ASID_FLUSH: u64 = 1 << 3;
pub const HV_FEAT_UNRESTRICTED_GUEST: u64 = 1 << 4;
/// Exclusive host frames importable into a guest BAR (one PAL page each).
pub const HV_FEAT_SHARED_FRAME: u64 = 1 << 5;
/// PCI assignment is available for individual devices passing PCI_QUERY.
pub const HV_FEAT_PCI_ASSIGN: u64 = 1 << 6;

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
    pub features: u64, // HV_FEAT_*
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

// Kernel emulation and host devices can access the same guest bytes concurrently.
// Both views use aligned atomic words, even for an unaligned or sub-word access.
#[cfg(target_has_atomic = "64")]
pub use guest_ram::{guest_ram_fill, guest_ram_read, guest_ram_write};

#[cfg(target_has_atomic = "64")]
mod guest_ram {
    use core::ops::Range;
    use core::sync::atomic::{AtomicU64, Ordering};

    fn visit(words: &[AtomicU64], offset: usize, len: usize, mut f: impl FnMut(&AtomicU64, Range<usize>, Range<usize>)) {
        let capacity = core::mem::size_of_val(words);
        assert!(offset <= capacity && len <= capacity - offset);
        let mut done = 0;
        while done < len {
            let at = offset + done;
            let start = at % 8;
            let count = (8 - start).min(len - done);
            f(&words[at / 8], start..start + count, done..done + count);
            done += count;
        }
    }

    /// Reads a checked guest RAM range. An aligned virtqueue index needs just one load.
    pub fn guest_ram_read(words: &[AtomicU64], offset: usize, dst: &mut [u8]) {
        visit(words, offset, dst.len(), |word, bytes, chunk| {
            dst[chunk].copy_from_slice(&word.load(Ordering::Acquire).to_ne_bytes()[bytes]);
        });
    }

    fn store(word: &AtomicU64, bytes: Range<usize>, src: &[u8]) {
        if src.len() == 8 {
            let mut value = [0; 8];
            value.copy_from_slice(src);
            word.store(u64::from_ne_bytes(value), Ordering::Release);
            return;
        }
        // A concurrent writer may update a different field in the same word.
        let mut old = word.load(Ordering::Relaxed);
        loop {
            let mut value = old.to_ne_bytes();
            value[bytes.clone()].copy_from_slice(src);
            match word.compare_exchange_weak(old, u64::from_ne_bytes(value), Ordering::Release, Ordering::Relaxed) {
                Ok(_) => return,
                Err(current) => old = current,
            }
        }
    }

    /// Writes a checked guest RAM range, preserving adjacent fields in partial words.
    pub fn guest_ram_write(words: &[AtomicU64], offset: usize, src: &[u8]) {
        visit(words, offset, src.len(), |word, bytes, chunk| store(word, bytes, &src[chunk]));
    }

    /// Fills a checked guest RAM range without allocating an intermediate buffer.
    pub fn guest_ram_fill(words: &[AtomicU64], offset: usize, len: usize, byte: u8) {
        let pattern = [byte; 8];
        visit(words, offset, len, |word, bytes, chunk| store(word, bytes, &pattern[..chunk.len()]));
    }
}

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
    /// arm64 `HVC` (`ESR_EL2.EC` 0x16), an SMCCC call such as PSCI. `gpa_or_port` is X0 (the
    /// function id), `data` X1, `data_hi` X2, `raw_exit_info1` X3 and `raw_exit_code` ESR_EL2.
    /// The PC is already past the call; a completion writes `data` to X0.
    Hvc = 13,
    /// arm64 `SMC` trapped by `HCR_EL2.TSC` (`ESR_EL2.EC` 0x17). As `Hvc`.
    Smc = 14,
    /// arm64 trapped `MRS`/`MSR` (`ESR_EL2.EC` 0x18), such as the GICv3 CPU interface
    /// `ICC_*_EL1`. `gpa_or_port` is [`sysreg_key`], `raw_exit_code` ESR_EL2 (bit 0 set for a
    /// read) and `access_size` 8. A write carries the value in `data` and the PC is past it; a
    /// read waits for a completion that writes `data` to its register and steps past it.
    SysRegTrap = 15,
    /// arm64: the guest's virtual timer (`CNTV`, PPI 27) fired while `VCPU_ARM64_VTIMER_MASKED`
    /// was clear. `data` is `CNTV_CTL_EL0`, `data_hi` `CNTV_CVAL_EL0`.
    VtimerActivated = 16,
}

impl VcpuExitReason {
    pub const fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0 => Self::None,
            1 => Self::IoIn,
            2 => Self::IoOut,
            3 => Self::MmioRead,
            4 => Self::MmioWrite,
            5 => Self::Hlt,
            6 => Self::Cpuid,
            7 => Self::Rdmsr,
            8 => Self::Wrmsr,
            9 => Self::Shutdown,
            10 => Self::IrqWindowOpen,
            11 => Self::Interrupted,
            12 => Self::InternalError,
            13 => Self::Hvc,
            14 => Self::Smc,
            15 => Self::SysRegTrap,
            16 => Self::VtimerActivated,
            _ => return None,
        })
    }
}

/// Shared in/out struct passed to `vm_vcpu_run`.
///
/// For `IoIn` / `MmioRead` / `Cpuid` / `Rdmsr`, userspace writes the result into `data`
/// (and `data_hi` for `Cpuid`) and calls `vm_vcpu_run` again with `complete_pending = 1`;
/// the kernel writes `data` into the destination register and advances RIP.
///
/// On arm64 (`HvBackendKind::Arm64El2`) the interrupt controller is the VMM's: `request_irq_window`
/// carries the `VCPU_ARM64_*` bits for this entry, `ready_for_irq` is `PSTATE.I` clear, and a
/// `Hlt` (`WFI`) exit reports `CNTV_CTL_EL0` in `data` and `CNTV_CVAL_EL0` in `data_hi`: the
/// guest's virtual counter is the physical one (`CNTVOFF_EL2` is 0).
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
pub const VCPU_CTL_GET_XSTATE: u32 = 7; // arg_ptr = *mut VcpuXstate
pub const VCPU_CTL_SET_XSTATE: u32 = 8; // arg_ptr = *const VcpuXstate
pub const VCPU_CTL_GET_REGS_ARM64: u32 = 9; // arg_ptr = *mut VcpuRegsArm64
pub const VCPU_CTL_SET_REGS_ARM64: u32 = 10; // arg_ptr = *const VcpuRegsArm64

/// VM operations under HV_FEAT_SHARED_FRAME. Use vcpu_id 0 and one HvSharedFrame.
/// ALLOC returns a pinned zeroed frame. Keep the VM alive until the host and
/// device have both released their views. IMPORT takes the returned record with
/// ipa set and maps one WB, RW, XN leaf. REVOKE takes just ipa and len and
/// synchronously invalidates the entire range on all CPUs. FREE takes the
/// original record and requires both Stage-2 and device mappings to be gone.
pub const VCPU_CTL_ALLOC_FRAME: u32 = 11;
pub const VCPU_CTL_IMPORT_FRAME: u32 = 12;
pub const VCPU_CTL_REVOKE_FRAMES: u32 = 13;
pub const VCPU_CTL_FREE_FRAME: u32 = 14;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HvSharedFrame {
    pub token: u64,
    pub host_va: u64,
    pub pa: u64,
    pub ipa: u64,
    pub len: u64,
}
const _: () = assert!(core::mem::size_of::<HvSharedFrame>() == 40);

/// All PCI operations use vcpu_id zero. QUERY takes the host index in
/// HvPciInfo (vm_id zero) and is read-only. CLAIM only accepts an unstarted
/// private VM with its final RAM layout. The result names the guest BARs,
/// a host-allocated vector prefix and an opaque token bound to this VM.
pub const VCPU_CTL_PCI_QUERY: u32 = 15;
pub const VCPU_CTL_PCI_CLAIM: u32 = 16;
/// Use HvPciCtl with the returned token. COMMAND controls MEM and MASTER
/// only. WAIT blocks a device worker and returns a bit per signalled slot.
/// RELEASE stops the waiter and only succeeds after complete device reset,
/// CPU and IOMMU invalidation, and detach. No guest MSI address crosses PAL.
pub const VCPU_CTL_PCI_COMMAND: u32 = 17;
pub const VCPU_CTL_PCI_WAIT: u32 = 18;
pub const VCPU_CTL_PCI_RELEASE: u32 = 19;
pub const HV_PCI_IRQ_BITS: usize = u32::BITS as usize;
/// Only a failed CLAIM with this explicit disposition proves that no
/// device operation was issued. An absent or lost response proves nothing.
pub const HV_PCI_UNTOUCHED: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HvPciInfo {
    pub index: u32,
    pub subsystem: u32,
    pub token: u64,
    pub vectors: u32,
    pub disposition: u32,
    pub device: crate::pci::PciDeviceDesc,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HvPciCtl {
    pub token: u64,
    pub value: u32,
    pub _pad: u32,
}

const _: () = {
    assert!(core::mem::size_of::<HvPciInfo>() == 208);
    assert!(core::mem::size_of::<HvPciCtl>() == 16);
};

/// arm64 `VcpuRunState::request_irq_window` bits, set by the VMM for each entry.
/// The virtual IRQ line (`HCR_EL2.VI`): the VMM's interrupt controller has an IRQ for this vCPU.
pub const VCPU_ARM64_VIRQ: u8 = 1 << 0;
/// The guest's virtual timer interrupt is in flight in the VMM, so its firing does not exit.
pub const VCPU_ARM64_VTIMER_MASKED: u8 = 1 << 1;

/// `MPIDR_EL1` of arm64 vCPU `id` (bit 31 is RES1): 16 cores per Aff1 cluster, like KVM's, so
/// `ICC_SGI1R_EL1`'s 16-bit target list reaches every core.
pub const fn vcpu_mpidr(id: u32) -> u64 {
    (1 << 31) | ((id as u64 >> 4) << 8) | (id as u64 & 15)
}

/// A trapped system register's `S<op0>_<op1>_C<crn>_C<crm>_<op2>` encoding as
/// `(op0 << 14) | (op1 << 11) | (crn << 7) | (crm << 3) | op2`.
pub const fn sysreg_key(op0: u8, op1: u8, crn: u8, crm: u8, op2: u8) -> u16 {
    ((op0 as u16) << 14) | ((op1 as u16) << 11) | ((crn as u16) << 7) | ((crm as u16) << 3) | op2 as u16
}

/// The register state of an arm64 vCPU: general registers, the EL1 system registers a guest
/// kernel owns, its virtual timer and its FP/SIMD registers. `pc` is `ELR_EL2` and `pstate`
/// `SPSR_EL2` while the guest is out; `mpidr_el1` is what the guest reads as `MPIDR_EL1`.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VcpuRegsArm64 {
    pub x: [u64; 31],
    pub sp_el0: u64,
    pub pc: u64,
    pub pstate: u64,
    pub sp_el1: u64,
    pub elr_el1: u64,
    pub spsr_el1: u64,
    pub sctlr_el1: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
    pub tcr_el1: u64,
    pub mair_el1: u64,
    pub amair_el1: u64,
    pub vbar_el1: u64,
    pub contextidr_el1: u64,
    pub cpacr_el1: u64,
    pub esr_el1: u64,
    pub far_el1: u64,
    pub afsr0_el1: u64,
    pub afsr1_el1: u64,
    pub par_el1: u64,
    pub tpidr_el0: u64,
    pub tpidrro_el0: u64,
    pub tpidr_el1: u64,
    pub cntkctl_el1: u64,
    pub cntv_ctl_el0: u64,
    pub cntv_cval_el0: u64,
    pub csselr_el1: u64,
    pub mdscr_el1: u64,
    pub mpidr_el1: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    pub q: [[u64; 2]; 32],
}
const _: () = assert!(core::mem::size_of::<VcpuRegsArm64>() == 1008);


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

/// Extended state of a quiescent vCPU. The first `pending_len` entries include
/// both queued and newly injected events, in delivery order.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VcpuXstate {
    pub fxsave: [u8; 512],
    pub dr6: u64,
    pub dr7: u64,
    pub interrupt_shadow: u8,
    pub pending_len: u8,
    pub _pad: [u8; 6],
    pub pending: [IrqInject; 8],
}
const _: () = assert!(core::mem::size_of::<VcpuXstate>() == 600);

impl Default for VcpuXstate {
    fn default() -> Self {
        Self {
            fxsave: [0; 512],
            dr6: 0,
            dr7: 0,
            interrupt_shadow: 0,
            pending_len: 0,
            _pad: [0; 6],
            pending: [IrqInject::default(); 8],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::offset_of;

    #[cfg(target_has_atomic = "64")]
    #[test]
    fn atomic_guest_ranges_preserve_neighbors_at_word_boundaries() {
        use core::sync::atomic::AtomicU64;
        let words = [const { AtomicU64::new(0) }; 3];
        let mut expected = [0; 24];
        let mut actual = [0; 24];
        for offset in 0..=24 {
            for len in 0..=24 - offset {
                let end = offset + len;
                let pattern = [len as u8; 24];
                guest_ram_write(&words, offset, &pattern[..len]);
                expected[offset..end].copy_from_slice(&pattern[..len]);
                guest_ram_read(&words, 0, &mut actual);
                assert_eq!(actual, expected);
                guest_ram_fill(&words, offset, len, 0xa5);
                expected[offset..end].fill(0xa5);
                guest_ram_read(&words, offset, &mut actual[offset..end]);
                assert_eq!(actual, expected);
                guest_ram_read(&words, 0, &mut actual);
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn v2_caps_and_vcpu_records_have_fixed_offsets() {
        assert_eq!(HV_ABI_VERSION, 2);
        assert_eq!(HV_MAX_VCPUS_PER_VM, 32);
        assert_eq!(offset_of!(HvCaps, max_vcpus), 8);
        assert_eq!(offset_of!(HvCaps, features), 16);
        assert_eq!(offset_of!(VcpuRegs, rip), 128);
        assert_eq!(offset_of!(VcpuSregs, cr0), 160);
        assert_eq!(offset_of!(VcpuRunState, gpa_or_port), 8);
        assert_eq!(offset_of!(VcpuRunState, guest_rip), 56);
        assert_eq!(offset_of!(IrqInject, error_code), 4);
    }

    #[test]
    fn xstate_control_layout() {
        assert_eq!((VCPU_CTL_GET_XSTATE, VCPU_CTL_SET_XSTATE), (7, 8));
        assert_eq!(core::mem::size_of::<VcpuXstate>(), 600);
        assert_eq!(offset_of!(VcpuXstate, fxsave), 0);
        assert_eq!(offset_of!(VcpuXstate, dr6), 512);
        assert_eq!(offset_of!(VcpuXstate, dr7), 520);
        assert_eq!(offset_of!(VcpuXstate, interrupt_shadow), 528);
        assert_eq!(offset_of!(VcpuXstate, pending_len), 529);
        assert_eq!(offset_of!(VcpuXstate, _pad), 530);
        assert_eq!(offset_of!(VcpuXstate, pending), 536);
    }

    #[test]
    fn arm64_exits_registers_and_affinity() {
        for v in 0..=16 {
            assert_eq!(VcpuExitReason::from_u32(v).map(|r| r as u32), Some(v));
        }
        assert_eq!(VcpuExitReason::from_u32(17), None);
        assert_eq!((VCPU_CTL_GET_REGS_ARM64, VCPU_CTL_SET_REGS_ARM64), (9, 10));
        assert_eq!(offset_of!(VcpuRegsArm64, sp_el0), 248);
        assert_eq!(offset_of!(VcpuRegsArm64, pc), 256);
        assert_eq!(offset_of!(VcpuRegsArm64, pstate), 264);
        assert_eq!(offset_of!(VcpuRegsArm64, sctlr_el1), 296);
        assert_eq!(offset_of!(VcpuRegsArm64, cntv_ctl_el0), 440);
        assert_eq!(offset_of!(VcpuRegsArm64, mpidr_el1), 472);
        assert_eq!(offset_of!(VcpuRegsArm64, fpcr), 480);
        assert_eq!(offset_of!(VcpuRegsArm64, q), 496);
        assert_eq!((vcpu_mpidr(0), vcpu_mpidr(17)), (0x8000_0000, 0x8000_0101));
        // ICC_IAR1_EL1 is S3_0_C12_C12_0.
        assert_eq!(sysreg_key(3, 0, 12, 12, 0), 0xc660);
    }
}
