//! The Apple Silicon EL2 world switch behind [`hv_pal`](super::hv_pal): a host that kept EL2
//! with VHE (`HCR_EL2.E2H` and `.TGE` set) runs its guests at EL1 on 16 KiB Stage-2 tables.
//!
//! Under VHE the EL1 registers are not the host's, so a guest's go straight into them through
//! the `_EL12`/`_EL02` aliases. The registers the host shares with EL1 (`TPIDR_EL1`, the EL0
//! thread registers, `SP_EL0`, `SP_EL1`, `PAR_EL1`, `CSSELR_EL1`, `MDSCR_EL1`) and the EL2
//! controls an entry changes are saved around each run. Apple specifics: the guest timer FIQ is
//! gated by `VM_TMR_FIQ_ENA_EL2`, and a trapped implementation-defined register arrives as
//! `EC 0x3f` with the `EC 0x18` syndrome in `AFSR1_EL2`.
//!
//! Apple AIC has no ICH_HCR_EL2 (docs/hw-specs/apple-m4-el2-gxf-sptm.md). A software GICv3
//! needs ICC_* accesses to trap, as EC 0x18 or the Apple syndrome above. `hv_pal`'s probe guest
//! measures that once per boot, and guests get a GICv2 where the accesses are undefined at EL1.

use super::hv_pal::{El2Port, Entry, GuestRam, Table, VECTOR_IRQ, VECTOR_SYNC};
use super::pal_arm64::PageOwner;
use super::{apple_aic, core_index, irq, mm_heap, mmu};
use core::arch::{asm, global_asm};
use core::mem::offset_of;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use makepad_os_apple_core::apple_hv_s2::parange_to_bits;
use makepad_os_core::abi::VA_HHDM_BASE;
use makepad_os_core::hv::{guest_ram_read, guest_ram_write, sysreg_key, VcpuRegsArm64, HV_MAX_VCPUS_PER_VM, HV_MAX_VMS};

const HCR_TGE: u64 = 1 << 27;
const HCR_E2H: u64 = 1 << 34;
/// `CPTR_EL2` in its `E2H` layout: SVE (`ZEN`), FP/SIMD (`FPEN`) and SME (`SMEN`) access.
const CPTR_ZEN: u64 = 3 << 16;
const CPTR_FPEN: u64 = 3 << 20;
const CPTR_SMEN: u64 = 3 << 24;
/// `CNTHCTL_EL2.EL1PTEN` (`E2H` layout): EL1 may use the physical timer, which is the host's.
const CNTHCTL_EL1PTEN: u64 = 1 << 11;
/// `MDCR_EL2.TDE` routes debug exceptions to EL2; `TPMCR`, `TPM`, `TDA`, `TDOSA` and `TDRA`
/// trap the PMU and debug registers, which the switch does not carry.
const MDCR_TDE: u64 = 1 << 8;
const MDCR_GUEST_TRAPS: u64 = (1 << 5) | (1 << 6) | (1 << 9) | (1 << 10) | (1 << 11);
/// `VM_TMR_FIQ_ENA_EL2`: the guest's virtual (`ENA_V`) and physical (`ENA_P`) timer FIQs.
const VM_TMR_ENA_V: u64 = 1 << 0;
const VM_TMR_ENA_P: u64 = 1 << 1;
/// Apple's `EC` for a trapped implementation-defined register, and the `ISS` that says the
/// `MRS`/`MSR` syndrome is in `AFSR1_EL2`.
const EC_APPLE_IMPDEF: u64 = 0x3f;
const ISS_APPLE_SYSREG: u64 = 0x20;
const EC_SYSREG: u64 = 0x18;
const ESR_IL: u64 = 1 << 25;
const ISS: u64 = 0x1ff_ffff;

/// The EL2 port. It exists only on a boot that kept EL2 with VHE on a CPU with a 16 KiB
/// Stage-2 granule.
#[derive(Clone, Copy)]
pub struct AppleEl2Port {
    pa_bits: u8,
}

/// A vCPU's kick state, shared with `kick` on other cores.
struct VcpuKick {
    pending: AtomicBool,
    /// The core running the guest, plus one; 0 outside `enter`.
    core: AtomicUsize,
}

static KICKS: [[VcpuKick; HV_MAX_VCPUS_PER_VM]; HV_MAX_VMS] =
    [const { [const { VcpuKick { pending: AtomicBool::new(false), core: AtomicUsize::new(0) } }; HV_MAX_VCPUS_PER_VM] }; HV_MAX_VMS];

fn kick_state(vm_id: u32, vcpu_id: u32) -> Option<&'static VcpuKick> {
    KICKS.get((vm_id as usize).checked_sub(1)?)?.get(vcpu_id as usize)
}

macro_rules! read_sysreg {
    ($reg:literal) => {{
        let value: u64;
        // SAFETY: a system register read with no side effects.
        unsafe { asm!(concat!("mrs {}, ", $reg), out(reg) value, options(nomem, nostack, preserves_flags)) };
        value
    }};
}

/// One entry's inputs, its exit, and the host state `mkp_el2_run` restores. The assembly
/// reaches every field by its offset.
#[repr(C)]
#[derive(Default)]
struct Switch {
    /// `*mut VcpuRegsArm64`.
    regs: u64,
    hcr: u64,
    vttbr: u64,
    vtcr: u64,
    cptr: u64,
    cnthctl: u64,
    mdcr: u64,
    vm_tmr: u64,
    vector: u64,
    esr: u64,
    far: u64,
    hpfar: u64,
    afsr1: u64,
    host_sp: u64,
    host_spsel: u64,
    host_pan: u64,
    host_hcr: u64,
    host_vbar: u64,
    host_cptr: u64,
    host_cnthctl: u64,
    host_mdcr: u64,
    host_vm_tmr: u64,
    host_tpidr_el2: u64,
    host_tpidr_el1: u64,
    host_tpidr_el0: u64,
    host_tpidrro_el0: u64,
    host_sp_el0: u64,
    host_sp_el1: u64,
    host_par: u64,
    host_csselr: u64,
    host_mdscr: u64,
    host_elr: u64,
    host_spsr: u64,
    host_fpcr: u64,
    host_fpsr: u64,
    host_vttbr: u64,
    host_vtcr: u64,
    host_vmpidr: u64,
    host_vpidr: u64,
    host_cntvoff: u64,
    host_x18: u64,
    /// X19..X30.
    host_x: [u64; 12],
    /// D8..D15.
    host_d: [u64; 8],
}

extern "C" {
    /// Enters the guest `sw.regs` and returns once it traps to EL2.
    fn mkp_el2_run(sw: *mut Switch);
}

impl AppleEl2Port {
    fn flush_tlb(self, vmid: u32) {
        // SAFETY: with interrupts masked, `VTTBR_EL2` names the VMID for the broadcast
        // invalidate of its Stage-1 and Stage-2 entries, then gets its value back.
        unsafe {
            asm!(
                "mrs {daif}, daif",
                "msr daifset, #0xf",
                "dsb ishst",
                "mrs {old}, vttbr_el2",
                "msr vttbr_el2, {vttbr}",
                "isb",
                // TLBI VMALLS12E1IS
                "sys #4, c8, c3, #6",
                "dsb ish",
                "msr vttbr_el2, {old}",
                "isb",
                "msr daif, {daif}",
                daif = out(reg) _,
                old = out(reg) _,
                vttbr = in(reg) u64::from(vmid) << 48,
                options(nostack, preserves_flags),
            );
        }
    }

    /// The port, when this boot is at EL2 with VHE and the CPU has a 16 KiB Stage-2 granule.
    pub fn probe() -> Option<Self> {
        if read_sysreg!("CurrentEL") >> 2 & 3 != 2 {
            return None;
        }
        // Only now is `HCR_EL2` readable.
        if read_sysreg!("hcr_el2") & (HCR_E2H | HCR_TGE) != HCR_E2H | HCR_TGE {
            return None;
        }
        // A hardware GIC would require programming ICH_HCR_EL2.TALL0/TALL1/TC
        // around entry to prevent guest accesses bypassing the software GIC.
        if (read_sysreg!("id_aa64pfr0_el1") >> 24) & 0xf != 0 {
            return None;
        }
        let mmfr0 = read_sysreg!("id_aa64mmfr0_el1");
        let stage2_16k = match mmfr0 >> 32 & 0xf {
            // `TGran16_2` 0: as at stage 1 (`TGran16`).
            0 => mmfr0 >> 20 & 0xf != 0,
            2 | 3 => true,
            _ => false,
        };
        stage2_16k.then(|| Self { pa_bits: parange_to_bits(mmfr0 & 0xf) })
    }
}

fn ram_words(ram: &GuestRam) -> &[AtomicU64] {
    // SAFETY: alloc_ram zeroed the whole page-aligned direct mapping. The
    // hypervisor pins its allocation during this borrow. Live host accesses
    // use aligned atomic words, including partial writes beside guest fields.
    unsafe { core::slice::from_raw_parts(ram.host_va as *const AtomicU64, ram.len as usize / 8) }
}

impl El2Port for AppleEl2Port {
    fn probe() -> Option<Self> {
        AppleEl2Port::probe()
    }

    fn pa_bits(self) -> u8 {
        self.pa_bits
    }

    /// Tables are kernel heap pages, which on Apple are always in the direct map.
    fn table_pa(self, table: &Table) -> u64 {
        table as *const Table as u64 - VA_HHDM_BASE
    }

    fn alloc_ram(self, len: u64) -> Option<GuestRam> {
        let bytes = usize::try_from(len).ok()?;
        let order = mm_heap::order_for(bytes, mm_heap::PAGE);
        let pa = mm_heap::alloc_frames(order)?;
        PageOwner::GuestVm.mapped(1 << order);
        let host_va = mmu::phys_to_virt(pa);
        // SAFETY: the buddy allocator just handed out these frames, at least `len` bytes.
        unsafe { mm_heap::zero_frames(pa, bytes) };
        Some(GuestRam { pa, host_va, len })
    }

    fn free_ram(self, ram: GuestRam) {
        let order = mm_heap::order_for(ram.len as usize, mm_heap::PAGE);
        mm_heap::free_frames(ram.pa, order);
        PageOwner::GuestVm.freed(1 << order);
    }

    fn ram_read(self, ram: &GuestRam, offset: u64, dst: &mut [u8]) {
        guest_ram_read(ram_words(ram), offset as usize, dst);
    }

    fn ram_write(self, ram: &GuestRam, offset: u64, src: &[u8]) {
        guest_ram_write(ram_words(ram), offset as usize, src);
    }

    fn copy_ram(self, dst: &GuestRam, dst_offset: u64, src: &GuestRam, src_offset: u64, len: u64) {
        // SAFETY: hv_pal copies one aligned page from an immutable snapshot into
        // a fresh allocation before publishing its descriptor.
        unsafe {
            core::ptr::copy_nonoverlapping((src.host_va + src_offset) as *const u8,
                (dst.host_va + dst_offset) as *mut u8, len as usize);
        }
    }

    fn clean_ram(self, ram: &GuestRam, offset: u64, len: u64) {
        mmu::dcache_clean_range(ram.host_va + offset, len as usize);
        mmu::icache_invalidate_all();
    }

    fn id_reg(self, key: u16) -> u64 {
        const PFR0: u16 = sysreg_key(3, 0, 0, 4, 0);
        const PFR1: u16 = sysreg_key(3, 0, 0, 4, 1);
        const DFR0: u16 = sysreg_key(3, 0, 0, 5, 0);
        const ISAR0: u16 = sysreg_key(3, 0, 0, 6, 0);
        const ISAR1: u16 = sysreg_key(3, 0, 0, 6, 1);
        const ISAR2: u16 = sysreg_key(3, 0, 0, 6, 2);
        const MMFR0: u16 = sysreg_key(3, 0, 0, 7, 0);
        const MMFR1: u16 = sysreg_key(3, 0, 0, 7, 1);
        const MMFR2: u16 = sysreg_key(3, 0, 0, 7, 2);
        match key {
            PFR0 => read_sysreg!("id_aa64pfr0_el1"),
            PFR1 => read_sysreg!("id_aa64pfr1_el1"),
            DFR0 => read_sysreg!("id_aa64dfr0_el1"),
            ISAR0 => read_sysreg!("id_aa64isar0_el1"),
            ISAR1 => read_sysreg!("id_aa64isar1_el1"),
            ISAR2 => read_sysreg!("S3_0_C0_C6_2"),
            MMFR0 => read_sysreg!("id_aa64mmfr0_el1"),
            MMFR1 => read_sysreg!("id_aa64mmfr1_el1"),
            MMFR2 => read_sysreg!("id_aa64mmfr2_el1"),
            _ => 0,
        }
    }

    fn enter(self, regs: &mut VcpuRegsArm64, entry: &Entry) -> [u64; 4] {
        let Some(kick) = kick_state(entry.vm_id, entry.vcpu_id) else { return [0; 4] };
        let vm_tmr = read_sysreg!("S3_5_C15_C1_3") & !(VM_TMR_ENA_V | VM_TMR_ENA_P);
        let mut sw = Switch {
            regs: regs as *mut VcpuRegsArm64 as u64,
            hcr: entry.hcr | HCR_E2H,
            vttbr: entry.vttbr,
            vtcr: entry.vtcr,
            cptr: read_sysreg!("cptr_el2") & !(CPTR_ZEN | CPTR_SMEN) | CPTR_FPEN,
            cnthctl: read_sysreg!("cnthctl_el2") & !CNTHCTL_EL1PTEN,
            mdcr: read_sysreg!("S3_4_C1_C1_1") & !MDCR_TDE | MDCR_GUEST_TRAPS,
            vm_tmr: if entry.vtimer_masked { vm_tmr } else { vm_tmr | VM_TMR_ENA_V },
            ..Switch::default()
        };
        let daif: u64;
        // SAFETY: masks interrupts on this core until the restore below. A kick IPI that
        // arrives after the check stays pending and is taken to EL2 as soon as the guest runs.
        unsafe { asm!("mrs {}, daif", "msr daifset, #0xf", out(reg) daif, options(nostack, preserves_flags)) };
        kick.core.store(core_index() + 1, Ordering::SeqCst);
        let entered = !kick.pending.swap(false, Ordering::SeqCst);
        if entered {
            // SAFETY: `probe` found EL2 with VHE. `sw` and `*regs` outlive the call; the Stage-2
            // tables `vttbr` names are published by the barrier; `mkp_el2_run` restores every host
            // register it changes, and X18..X30, D8..D15 and SP.
            unsafe {
                asm!("dsb ish", options(nostack, preserves_flags));
                mkp_el2_run(&mut sw);
            }
        }
        kick.core.store(0, Ordering::SeqCst);
        // SAFETY: restores this core's interrupt mask from before the entry.
        unsafe { asm!("msr daif, {}", in(reg) daif, options(nostack, preserves_flags)) };
        if !entered {
            return [VECTOR_IRQ, 0, 0, 0];
        }
        let mut esr = sw.esr;
        if sw.vector == VECTOR_SYNC && esr >> 26 & 0x3f == EC_APPLE_IMPDEF && esr & ISS == ISS_APPLE_SYSREG {
            esr = EC_SYSREG << 26 | ESR_IL | sw.afsr1 & ISS;
        }
        [sw.vector, esr, sw.far, sw.hpfar]
    }

    fn kick(self, vm_id: u32, vcpu_id: u32) {
        let Some(kick) = kick_state(vm_id, vcpu_id) else { return };
        kick.pending.store(true, Ordering::SeqCst);
        if let Some(core) = kick.core.load(Ordering::SeqCst).checked_sub(1) {
            apple_aic::send_ipi_slot(core, irq::SGI_KICK);
        }
    }

    fn fence_tables(self) {
        // SAFETY: a barrier. Table walkers of the inner shareable domain observe all stores
        // before it ahead of any store after it.
        unsafe { asm!("dsb ishst", options(nostack, preserves_flags)) };
    }

    fn write_desc(self, entry: &mut u64, desc: u64) {
        // SAFETY: an aligned entry, borrowed exclusively. Walkers can read it throughout, so the
        // store may be neither split nor elided.
        unsafe { core::ptr::write_volatile(entry, desc) };
    }

    fn replace_leaf(self, vmid: u32, leaf: &mut u64, desc: u64) {
        // SAFETY: the lifecycle lock excludes other writers. Walkers can see
        // this aligned entry throughout, so neither store may be elided.
        unsafe {
            core::ptr::write_volatile(leaf, 0);
            self.flush_tlb(vmid);
            core::ptr::write_volatile(leaf, desc);
            asm!("dsb ishst", options(nostack, preserves_flags));
        }
    }

    fn flush_vmid(self, vmid: u32) {
        self.flush_tlb(vmid);
        // A kick that came after its vCPU's last exit must not reach the next VM with this id.
        for kick in (vmid as usize).checked_sub(1).and_then(|vm| KICKS.get(vm)).into_iter().flatten() {
            kick.pending.store(false, Ordering::SeqCst);
        }
    }
}

// `mkp_el2_run(sw)`, entered with DAIF masked. It saves the host's callee-saved and shared
// registers in `sw`, loads the guest's EL2 controls and EL1 state and `ERET`s. Every exit
// comes through `mkp_el2_guest_vectors`, which pushes the guest's X0/X1 on `SP_EL2` and finds
// `sw` again in `TPIDR_EL2`. The guest timer is masked (`CNTV_CTL.IMASK`) while the host runs,
// so a pending guest timer cannot fire into it; the saved value is the guest's own.
global_asm!(
    r#"
    .text
    .balign 4
    .global mkp_el2_run
mkp_el2_run:
    str x18, [x0, #{h_x18}]
    stp x19, x20, [x0, #{h_x_x19}]
    stp x21, x22, [x0, #{h_x_x21}]
    stp x23, x24, [x0, #{h_x_x23}]
    stp x25, x26, [x0, #{h_x_x25}]
    stp x27, x28, [x0, #{h_x_x27}]
    stp x29, x30, [x0, #{h_x_x29}]
    stp d8, d9, [x0, #{h_d_d8}]
    stp d10, d11, [x0, #{h_d_d10}]
    stp d12, d13, [x0, #{h_d_d12}]
    stp d14, d15, [x0, #{h_d_d14}]
    mov x1, sp
    str x1, [x0, #{h_sp}]
    mrs x1, spsel
    str x1, [x0, #{h_spsel}]
    // A PAL call can arrive in EL2t. Access to SP_EL0 requires SPSel=1.
    msr spsel, #1
    mrs x1, S3_0_C4_C2_3
    str x1, [x0, #{h_pan}]
    mrs x1, hcr_el2
    str x1, [x0, #{h_hcr}]
    mrs x1, vbar_el2
    str x1, [x0, #{h_vbar}]
    mrs x1, cptr_el2
    str x1, [x0, #{h_cptr}]
    mrs x1, cnthctl_el2
    str x1, [x0, #{h_cnthctl}]
    mrs x1, S3_4_C1_C1_1
    str x1, [x0, #{h_mdcr}]
    mrs x1, S3_5_C15_C1_3
    str x1, [x0, #{h_vm_tmr}]
    mrs x1, tpidr_el2
    str x1, [x0, #{h_tpidr_el2}]
    mrs x1, tpidr_el1
    str x1, [x0, #{h_tpidr_el1}]
    mrs x1, tpidr_el0
    str x1, [x0, #{h_tpidr_el0}]
    mrs x1, tpidrro_el0
    str x1, [x0, #{h_tpidrro_el0}]
    mrs x1, sp_el0
    str x1, [x0, #{h_sp_el0}]
    mrs x1, sp_el1
    str x1, [x0, #{h_sp_el1}]
    mrs x1, par_el1
    str x1, [x0, #{h_par}]
    mrs x1, csselr_el1
    str x1, [x0, #{h_csselr}]
    mrs x1, mdscr_el1
    str x1, [x0, #{h_mdscr}]
    mrs x1, elr_el2
    str x1, [x0, #{h_elr}]
    mrs x1, spsr_el2
    str x1, [x0, #{h_spsr}]
    mrs x1, fpcr
    str x1, [x0, #{h_fpcr}]
    mrs x1, fpsr
    str x1, [x0, #{h_fpsr}]
    mrs x1, vttbr_el2
    str x1, [x0, #{h_vttbr}]
    mrs x1, vtcr_el2
    str x1, [x0, #{h_vtcr}]
    mrs x1, vmpidr_el2
    str x1, [x0, #{h_vmpidr}]
    mrs x1, vpidr_el2
    str x1, [x0, #{h_vpidr}]
    mrs x1, cntvoff_el2
    str x1, [x0, #{h_cntvoff}]

    // The guest's EL2 controls. The virtual counter is the physical one.
    msr tpidr_el2, x0
    ldr x1, [x0, #{vttbr}]
    msr vttbr_el2, x1
    ldr x1, [x0, #{vtcr}]
    msr vtcr_el2, x1
    ldr x1, [x0, #{cptr}]
    msr cptr_el2, x1
    ldr x1, [x0, #{cnthctl}]
    msr cnthctl_el2, x1
    ldr x1, [x0, #{mdcr}]
    msr S3_4_C1_C1_1, x1
    msr cntvoff_el2, xzr
    mrs x1, midr_el1
    msr vpidr_el2, x1

    // The guest's EL1 state, through the EL12/EL02 aliases where VHE redirects the plain names.
    ldr x1, [x0, #{regs}]
    ldr x2, [x1, #{r_mpidr}]
    msr vmpidr_el2, x2
    ldr x2, [x1, #{r_pc}]
    msr elr_el2, x2
    ldr x2, [x1, #{r_pstate}]
    msr spsr_el2, x2
    ldr x2, [x1, #{r_sp_el0}]
    msr sp_el0, x2
    ldr x2, [x1, #{r_sp_el1}]
    msr sp_el1, x2
    ldr x2, [x1, #{r_elr_el1}]
    msr S3_5_C4_C0_1, x2
    ldr x2, [x1, #{r_spsr_el1}]
    msr S3_5_C4_C0_0, x2
    ldr x2, [x1, #{r_sctlr}]
    msr S3_5_C1_C0_0, x2
    ldr x2, [x1, #{r_ttbr0}]
    msr S3_5_C2_C0_0, x2
    ldr x2, [x1, #{r_ttbr1}]
    msr S3_5_C2_C0_1, x2
    ldr x2, [x1, #{r_tcr}]
    msr S3_5_C2_C0_2, x2
    ldr x2, [x1, #{r_mair}]
    msr S3_5_C10_C2_0, x2
    ldr x2, [x1, #{r_amair}]
    msr S3_5_C10_C3_0, x2
    ldr x2, [x1, #{r_vbar}]
    msr S3_5_C12_C0_0, x2
    ldr x2, [x1, #{r_contextidr}]
    msr S3_5_C13_C0_1, x2
    ldr x2, [x1, #{r_cpacr}]
    msr S3_5_C1_C0_2, x2
    ldr x2, [x1, #{r_esr}]
    msr S3_5_C5_C2_0, x2
    ldr x2, [x1, #{r_far}]
    msr S3_5_C6_C0_0, x2
    ldr x2, [x1, #{r_afsr0}]
    msr S3_5_C5_C1_0, x2
    ldr x2, [x1, #{r_afsr1}]
    msr S3_5_C5_C1_1, x2
    ldr x2, [x1, #{r_par}]
    msr par_el1, x2
    ldr x2, [x1, #{r_tpidr_el0}]
    msr tpidr_el0, x2
    ldr x2, [x1, #{r_tpidrro_el0}]
    msr tpidrro_el0, x2
    ldr x2, [x1, #{r_tpidr_el1}]
    msr tpidr_el1, x2
    ldr x2, [x1, #{r_cntkctl}]
    msr S3_5_C14_C1_0, x2
    ldr x2, [x1, #{r_cntv_cval}]
    msr S3_5_C14_C3_2, x2
    ldr x2, [x1, #{r_cntv_ctl}]
    msr S3_5_C14_C3_1, x2
    ldr x2, [x1, #{r_csselr}]
    msr csselr_el1, x2
    ldr x2, [x1, #{r_mdscr}]
    msr mdscr_el1, x2
    ldr x2, [x1, #{r_fpcr}]
    msr fpcr, x2
    ldr x2, [x1, #{r_fpsr}]
    msr fpsr, x2
    add x2, x1, #{r_q}
    ldp q0, q1, [x2, #0]
    ldp q2, q3, [x2, #32]
    ldp q4, q5, [x2, #64]
    ldp q6, q7, [x2, #96]
    ldp q8, q9, [x2, #128]
    ldp q10, q11, [x2, #160]
    ldp q12, q13, [x2, #192]
    ldp q14, q15, [x2, #224]
    ldp q16, q17, [x2, #256]
    ldp q18, q19, [x2, #288]
    ldp q20, q21, [x2, #320]
    ldp q22, q23, [x2, #352]
    ldp q24, q25, [x2, #384]
    ldp q26, q27, [x2, #416]
    ldp q28, q29, [x2, #448]
    ldp q30, q31, [x2, #480]

    // Last the guest's timer gate, vectors and HCR (TGE clear), then its general registers.
    ldr x2, [x0, #{vm_tmr}]
    msr S3_5_C15_C1_3, x2
    adr x2, mkp_el2_guest_vectors
    msr vbar_el2, x2
    ldr x2, [x0, #{hcr}]
    msr hcr_el2, x2
    isb
    ldp x2, x3, [x1, #16]
    ldp x4, x5, [x1, #32]
    ldp x6, x7, [x1, #48]
    ldp x8, x9, [x1, #64]
    ldp x10, x11, [x1, #80]
    ldp x12, x13, [x1, #96]
    ldp x14, x15, [x1, #112]
    ldp x16, x17, [x1, #128]
    ldp x18, x19, [x1, #144]
    ldp x20, x21, [x1, #160]
    ldp x22, x23, [x1, #176]
    ldp x24, x25, [x1, #192]
    ldp x26, x27, [x1, #208]
    ldp x28, x29, [x1, #224]
    ldr x30, [x1, #240]
    ldp x0, x1, [x1, #0]
    eret

    // Exceptions from the current EL cannot happen with DAIF masked in straight-line code:
    // stop. Every exception from the guest exits with its vector offset in X0.
    .balign 2048
mkp_el2_guest_vectors:
    .rept 8
1:  b 1b
    .balign 128
    .endr
    .irp code, 0x400, 0x480, 0x500, 0x580, 0x600, 0x680, 0x700, 0x780
    stp x0, x1, [sp, #-16]!
    mov x0, #\code
    b mkp_el2_exit
    .balign 128
    .endr

mkp_el2_exit:
    mrs x1, tpidr_el2
    str x0, [x1, #{vector}]
    ldr x1, [x1, #{regs}]
    stp x2, x3, [x1, #16]
    stp x4, x5, [x1, #32]
    stp x6, x7, [x1, #48]
    stp x8, x9, [x1, #64]
    stp x10, x11, [x1, #80]
    stp x12, x13, [x1, #96]
    stp x14, x15, [x1, #112]
    stp x16, x17, [x1, #128]
    stp x18, x19, [x1, #144]
    stp x20, x21, [x1, #160]
    stp x22, x23, [x1, #176]
    stp x24, x25, [x1, #192]
    stp x26, x27, [x1, #208]
    stp x28, x29, [x1, #224]
    str x30, [x1, #240]
    ldp x2, x3, [sp], #16
    stp x2, x3, [x1, #0]
    mrs x0, tpidr_el2
    mrs x2, esr_el2
    str x2, [x0, #{esr}]
    mrs x2, far_el2
    str x2, [x0, #{far}]
    mrs x2, hpfar_el2
    str x2, [x0, #{hpfar}]
    mrs x2, S3_4_C5_C1_1
    str x2, [x0, #{afsr1}]

    mrs x2, elr_el2
    str x2, [x1, #{r_pc}]
    mrs x2, spsr_el2
    str x2, [x1, #{r_pstate}]
    mrs x2, sp_el0
    str x2, [x1, #{r_sp_el0}]
    mrs x2, sp_el1
    str x2, [x1, #{r_sp_el1}]
    mrs x2, S3_5_C4_C0_1
    str x2, [x1, #{r_elr_el1}]
    mrs x2, S3_5_C4_C0_0
    str x2, [x1, #{r_spsr_el1}]
    mrs x2, S3_5_C1_C0_0
    str x2, [x1, #{r_sctlr}]
    mrs x2, S3_5_C2_C0_0
    str x2, [x1, #{r_ttbr0}]
    mrs x2, S3_5_C2_C0_1
    str x2, [x1, #{r_ttbr1}]
    mrs x2, S3_5_C2_C0_2
    str x2, [x1, #{r_tcr}]
    mrs x2, S3_5_C10_C2_0
    str x2, [x1, #{r_mair}]
    mrs x2, S3_5_C10_C3_0
    str x2, [x1, #{r_amair}]
    mrs x2, S3_5_C12_C0_0
    str x2, [x1, #{r_vbar}]
    mrs x2, S3_5_C13_C0_1
    str x2, [x1, #{r_contextidr}]
    mrs x2, S3_5_C1_C0_2
    str x2, [x1, #{r_cpacr}]
    mrs x2, S3_5_C5_C2_0
    str x2, [x1, #{r_esr}]
    mrs x2, S3_5_C6_C0_0
    str x2, [x1, #{r_far}]
    mrs x2, S3_5_C5_C1_0
    str x2, [x1, #{r_afsr0}]
    mrs x2, S3_5_C5_C1_1
    str x2, [x1, #{r_afsr1}]
    mrs x2, par_el1
    str x2, [x1, #{r_par}]
    mrs x2, tpidr_el0
    str x2, [x1, #{r_tpidr_el0}]
    mrs x2, tpidrro_el0
    str x2, [x1, #{r_tpidrro_el0}]
    mrs x2, tpidr_el1
    str x2, [x1, #{r_tpidr_el1}]
    mrs x2, S3_5_C14_C1_0
    str x2, [x1, #{r_cntkctl}]
    mrs x2, S3_5_C14_C3_2
    str x2, [x1, #{r_cntv_cval}]
    mrs x2, S3_5_C14_C3_1
    str x2, [x1, #{r_cntv_ctl}]
    orr x2, x2, #2
    msr S3_5_C14_C3_1, x2
    mrs x2, csselr_el1
    str x2, [x1, #{r_csselr}]
    mrs x2, mdscr_el1
    str x2, [x1, #{r_mdscr}]
    mrs x2, fpcr
    str x2, [x1, #{r_fpcr}]
    mrs x2, fpsr
    str x2, [x1, #{r_fpsr}]
    add x2, x1, #{r_q}
    stp q0, q1, [x2, #0]
    stp q2, q3, [x2, #32]
    stp q4, q5, [x2, #64]
    stp q6, q7, [x2, #96]
    stp q8, q9, [x2, #128]
    stp q10, q11, [x2, #160]
    stp q12, q13, [x2, #192]
    stp q14, q15, [x2, #224]
    stp q16, q17, [x2, #256]
    stp q18, q19, [x2, #288]
    stp q20, q21, [x2, #320]
    stp q22, q23, [x2, #352]
    stp q24, q25, [x2, #384]
    stp q26, q27, [x2, #416]
    stp q28, q29, [x2, #448]
    stp q30, q31, [x2, #480]

    // A lower-EL data permission fault outside a table walk leaves HPFAR
    // unknown. Translate FAR through the still-live guest Stage 1 (TGE=0).
    // The guest PAR is saved above and the host PAR restored below.
    ldr x2, [x0, #{vector}]
    cmp x2, #0x400
    b.ne 4f
    ldr x2, [x0, #{esr}]
    ubfx x3, x2, #26, #6
    cmp x3, #0x24
    b.ne 4f
    tbnz x2, #7, 4f
    and x3, x2, #0x3c
    cmp x3, #0xc
    b.ne 4f
    ldr x2, [x0, #{far}]
    at s1e1r, x2
    isb
    mrs x2, par_el1
    tst x2, #1
    ubfx x2, x2, #12, #36
    lsl x2, x2, #4
    csinv x2, x2, xzr, eq
    str x2, [x0, #{hpfar}]
4:
    // The host again: HCR (TGE set) and vectors first.
    ldr x2, [x0, #{h_hcr}]
    msr hcr_el2, x2
    ldr x2, [x0, #{h_vbar}]
    msr vbar_el2, x2
    isb
    ldr x2, [x0, #{h_cptr}]
    msr cptr_el2, x2
    ldr x2, [x0, #{h_cnthctl}]
    msr cnthctl_el2, x2
    ldr x2, [x0, #{h_mdcr}]
    msr S3_4_C1_C1_1, x2
    ldr x2, [x0, #{h_vm_tmr}]
    msr S3_5_C15_C1_3, x2
    ldr x2, [x0, #{h_tpidr_el1}]
    msr tpidr_el1, x2
    ldr x2, [x0, #{h_tpidr_el0}]
    msr tpidr_el0, x2
    ldr x2, [x0, #{h_tpidrro_el0}]
    msr tpidrro_el0, x2
    ldr x2, [x0, #{h_sp_el0}]
    msr sp_el0, x2
    ldr x2, [x0, #{h_sp_el1}]
    msr sp_el1, x2
    ldr x2, [x0, #{h_par}]
    msr par_el1, x2
    ldr x2, [x0, #{h_csselr}]
    msr csselr_el1, x2
    ldr x2, [x0, #{h_mdscr}]
    msr mdscr_el1, x2
    ldr x2, [x0, #{h_elr}]
    msr elr_el2, x2
    ldr x2, [x0, #{h_spsr}]
    msr spsr_el2, x2
    ldr x2, [x0, #{h_fpcr}]
    msr fpcr, x2
    ldr x2, [x0, #{h_fpsr}]
    msr fpsr, x2
    ldr x2, [x0, #{h_vttbr}]
    msr vttbr_el2, x2
    ldr x2, [x0, #{h_vtcr}]
    msr vtcr_el2, x2
    ldr x2, [x0, #{h_vmpidr}]
    msr vmpidr_el2, x2
    ldr x2, [x0, #{h_vpidr}]
    msr vpidr_el2, x2
    ldr x2, [x0, #{h_cntvoff}]
    msr cntvoff_el2, x2
    ldr x2, [x0, #{h_pan}]
    msr S3_0_C4_C2_3, x2
    ldr x2, [x0, #{h_tpidr_el2}]
    msr tpidr_el2, x2
    ldp d8, d9, [x0, #{h_d_d8}]
    ldp d10, d11, [x0, #{h_d_d10}]
    ldp d12, d13, [x0, #{h_d_d12}]
    ldp d14, d15, [x0, #{h_d_d14}]
    ldr x2, [x0, #{h_spsel}]
    msr spsel, x2
    ldr x2, [x0, #{h_sp}]
    mov sp, x2
    isb
    ldr x18, [x0, #{h_x18}]
    ldp x19, x20, [x0, #{h_x_x19}]
    ldp x21, x22, [x0, #{h_x_x21}]
    ldp x23, x24, [x0, #{h_x_x23}]
    ldp x25, x26, [x0, #{h_x_x25}]
    ldp x27, x28, [x0, #{h_x_x27}]
    ldp x29, x30, [x0, #{h_x_x29}]
    ret
"#,
    regs = const offset_of!(Switch, regs),
    hcr = const offset_of!(Switch, hcr),
    vttbr = const offset_of!(Switch, vttbr),
    vtcr = const offset_of!(Switch, vtcr),
    cptr = const offset_of!(Switch, cptr),
    cnthctl = const offset_of!(Switch, cnthctl),
    mdcr = const offset_of!(Switch, mdcr),
    vm_tmr = const offset_of!(Switch, vm_tmr),
    vector = const offset_of!(Switch, vector),
    esr = const offset_of!(Switch, esr),
    far = const offset_of!(Switch, far),
    hpfar = const offset_of!(Switch, hpfar),
    afsr1 = const offset_of!(Switch, afsr1),
    h_sp = const offset_of!(Switch, host_sp),
    h_spsel = const offset_of!(Switch, host_spsel),
    h_pan = const offset_of!(Switch, host_pan),
    h_hcr = const offset_of!(Switch, host_hcr),
    h_vbar = const offset_of!(Switch, host_vbar),
    h_cptr = const offset_of!(Switch, host_cptr),
    h_cnthctl = const offset_of!(Switch, host_cnthctl),
    h_mdcr = const offset_of!(Switch, host_mdcr),
    h_vm_tmr = const offset_of!(Switch, host_vm_tmr),
    h_tpidr_el2 = const offset_of!(Switch, host_tpidr_el2),
    h_tpidr_el1 = const offset_of!(Switch, host_tpidr_el1),
    h_tpidr_el0 = const offset_of!(Switch, host_tpidr_el0),
    h_tpidrro_el0 = const offset_of!(Switch, host_tpidrro_el0),
    h_sp_el0 = const offset_of!(Switch, host_sp_el0),
    h_sp_el1 = const offset_of!(Switch, host_sp_el1),
    h_par = const offset_of!(Switch, host_par),
    h_csselr = const offset_of!(Switch, host_csselr),
    h_mdscr = const offset_of!(Switch, host_mdscr),
    h_elr = const offset_of!(Switch, host_elr),
    h_spsr = const offset_of!(Switch, host_spsr),
    h_fpcr = const offset_of!(Switch, host_fpcr),
    h_fpsr = const offset_of!(Switch, host_fpsr),
    h_vttbr = const offset_of!(Switch, host_vttbr),
    h_vtcr = const offset_of!(Switch, host_vtcr),
    h_vmpidr = const offset_of!(Switch, host_vmpidr),
    h_vpidr = const offset_of!(Switch, host_vpidr),
    h_cntvoff = const offset_of!(Switch, host_cntvoff),
    h_x18 = const offset_of!(Switch, host_x18),
    h_x_x19 = const offset_of!(Switch, host_x),
    h_x_x21 = const offset_of!(Switch, host_x) + 16,
    h_x_x23 = const offset_of!(Switch, host_x) + 32,
    h_x_x25 = const offset_of!(Switch, host_x) + 48,
    h_x_x27 = const offset_of!(Switch, host_x) + 64,
    h_x_x29 = const offset_of!(Switch, host_x) + 80,
    h_d_d8 = const offset_of!(Switch, host_d),
    h_d_d10 = const offset_of!(Switch, host_d) + 16,
    h_d_d12 = const offset_of!(Switch, host_d) + 32,
    h_d_d14 = const offset_of!(Switch, host_d) + 48,
    r_pc = const offset_of!(VcpuRegsArm64, pc),
    r_pstate = const offset_of!(VcpuRegsArm64, pstate),
    r_sp_el0 = const offset_of!(VcpuRegsArm64, sp_el0),
    r_sp_el1 = const offset_of!(VcpuRegsArm64, sp_el1),
    r_elr_el1 = const offset_of!(VcpuRegsArm64, elr_el1),
    r_spsr_el1 = const offset_of!(VcpuRegsArm64, spsr_el1),
    r_sctlr = const offset_of!(VcpuRegsArm64, sctlr_el1),
    r_ttbr0 = const offset_of!(VcpuRegsArm64, ttbr0_el1),
    r_ttbr1 = const offset_of!(VcpuRegsArm64, ttbr1_el1),
    r_tcr = const offset_of!(VcpuRegsArm64, tcr_el1),
    r_mair = const offset_of!(VcpuRegsArm64, mair_el1),
    r_amair = const offset_of!(VcpuRegsArm64, amair_el1),
    r_vbar = const offset_of!(VcpuRegsArm64, vbar_el1),
    r_contextidr = const offset_of!(VcpuRegsArm64, contextidr_el1),
    r_cpacr = const offset_of!(VcpuRegsArm64, cpacr_el1),
    r_esr = const offset_of!(VcpuRegsArm64, esr_el1),
    r_far = const offset_of!(VcpuRegsArm64, far_el1),
    r_afsr0 = const offset_of!(VcpuRegsArm64, afsr0_el1),
    r_afsr1 = const offset_of!(VcpuRegsArm64, afsr1_el1),
    r_par = const offset_of!(VcpuRegsArm64, par_el1),
    r_tpidr_el0 = const offset_of!(VcpuRegsArm64, tpidr_el0),
    r_tpidrro_el0 = const offset_of!(VcpuRegsArm64, tpidrro_el0),
    r_tpidr_el1 = const offset_of!(VcpuRegsArm64, tpidr_el1),
    r_cntkctl = const offset_of!(VcpuRegsArm64, cntkctl_el1),
    r_cntv_ctl = const offset_of!(VcpuRegsArm64, cntv_ctl_el0),
    r_cntv_cval = const offset_of!(VcpuRegsArm64, cntv_cval_el0),
    r_csselr = const offset_of!(VcpuRegsArm64, csselr_el1),
    r_mdscr = const offset_of!(VcpuRegsArm64, mdscr_el1),
    r_mpidr = const offset_of!(VcpuRegsArm64, mpidr_el1),
    r_fpcr = const offset_of!(VcpuRegsArm64, fpcr),
    r_fpsr = const offset_of!(VcpuRegsArm64, fpsr),
    r_q = const offset_of!(VcpuRegsArm64, q),
);

// The general registers sit at the front, X0..X30 at 8-byte steps, as the assembly assumes.
const _: () = assert!(offset_of!(VcpuRegsArm64, x) == 0 && offset_of!(VcpuRegsArm64, q) % 16 == 0);
const _: () = assert!(offset_of!(Switch, host_d) + 64 <= 504);
