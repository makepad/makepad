//! The arm64 hypervisor behind the PAL `vm_*` slots: VMs, their guest RAM and 16 KiB Stage-2
//! tables, vCPU state, and the translation of EL2 exits into the portable `VcpuRunState`.
//! Everything that needs EL2 or raw memory is behind [`El2Port`]; the rest is safe code that
//! runs in host tests. Stage-2 descriptors and `ESR_EL2` decoding are the Apple hypervisor's.
//!
//! A vCPU is a [`VcpuRegsArm64`] (`VCPU_CTL_GET_REGS_ARM64`); the x86-shaped `VcpuRegs` maps
//! GPR `n < 16` to `Xn`, `rip` to the PC and `rflags` to `PSTATE`. The interrupt controller is
//! the VMM's: it raises the virtual IRQ line and holds off the guest timer per entry through
//! `VcpuRunState::request_irq_window` (`VCPU_ARM64_VIRQ`, `VCPU_ARM64_VTIMER_MASKED`).
//! Exits are `Hvc`/`Smc` (SMCCC calls such as PSCI), `SysRegTrap` (the GICv3 CPU interface and
//! any other trapped register), MMIO, `Hlt` for `WFI` and `VtimerActivated`. The ID registers
//! are answered here, with the features the world switch does not carry hidden. Whether the
//! CPU traps the GICv3 CPU interface at all is measured by a guest of its own ([`IccProbe`]):
//! where it does not, `ID_AA64PFR0_EL1.GIC` reads 0 and the VMM offers a GICv2.
//!
//! Snapshots: `freeze` turns a quiescent VM into a template under the same handle, and each
//! `clone_vm` maps the template's RAM read-only in 16 KiB pages. The first write to a page,
//! by the guest (a Stage-2 permission fault) or through `mem_write`, gives the clone its own
//! copy. Each 16 KiB mapping pins its backing allocation independently, including
//! through nested snapshots. A dropped template releases its handle immediately.
//!
//! Demand RAM (`VM_MEM_DEMAND`) starts as holes: no page and no Stage-2 leaf. The first access of
//! the guest (a translation fault) or the first `mem_write` fills one, `mem_read` finds zeroes
//! there, snapshots keep it a hole, and `discard` makes a page of the VM's own a hole again.
//!
//! One lock guards the [`Hypervisor`], and every VM's kicks and exits need it. The PAL therefore
//! allocates and zeroes guest RAM without it ([`NewRam`], [`NewPages`]) and publishes it under it.
//!
//! A guest with its MMU or caches off reads past the caches, where the host's writes may still
//! be. A vCPU the host gave its registers finds all RAM cleaned at its first such entry. After
//! that the kernel cleans what `mem_write` writes, so the guest's own exits cost no cleaning. A
//! host that writes through its view to a guest in that state has to use `mem_write` instead.
#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use alloc::sync::Arc;
use makepad_os_apple_core::apple_hv_s2::{
    decode_esr_el2, faulting_ipa, s2_l3_index, s2_l3_page_desc, vtcr_el2_16k, DataAbortIss, EsrEl2, S2MemAttr, S2PagePool,
    S2Perm, Stage2Tables, SysRegIss,
};
use makepad_os_apple_core::apple_silicon::{BLOCK_SIZE_32M, ENTRIES_PER_16K_TABLE, PAGE_SIZE_16K};
use makepad_os_core::abi::VA_HHDM_BASE;
use makepad_os_core::arm64::SCTLR_EL1_MMU_OFF;
use makepad_os_core::hv::*;

const ENOENT: i32 = 2;
const ENOMEM: i32 = 12;
const EEXIST: i32 = 17;
const EBUSY: i32 = 16;
const EINVAL: i32 = 22;
const ENOSPC: i32 = 28;
const ENOSYS: i32 = 38;

const PAGE: u64 = PAGE_SIZE_16K as u64;
const BLOCK: u64 = BLOCK_SIZE_32M;
/// `Stage2Tables` starts its walk at level 1, which needs at least 37 bits of IPA.
const MIN_IPA_BITS: u8 = 37;
const MAX_IPA_BITS: u8 = 42;

/// Stage-2 on; FIQ, IRQ and SError taken to EL2; `WFI`, `WFE` and `SMC` trapped; the ID
/// registers, implementation-defined and auxiliary control registers and RAS error records
/// trapped; EL1 is AArch64. Pointer authentication stays trapped (its keys are not switched)
/// and hidden. The port adds `E2H` as the host needs it.
pub const GUEST_HCR_EL2: u64 = (1 << 0) | (1 << 1) | (1 << 3) | (1 << 4) | (1 << 5) | (1 << 13) | (1 << 14) | (1 << 18)
    | (1 << 19) | (1 << 20) | (1 << 21) | (1 << 31) | (1 << 36);
/// `HCR_EL2.VI`: the virtual IRQ line.
pub const HCR_VI: u64 = 1 << 7;
/// A new vCPU starts in EL1h with D, A, I and F masked.
const RESET_PSTATE: u64 = 0x3c5;
const PSTATE_I: u64 = 1 << 7;
/// `SCTLR_EL1.M` and `.C`: with either clear the guest reads RAM past the caches.
const SCTLR_MMU_AND_CACHES: u64 = (1 << 0) | (1 << 2);
/// `CNTV_CTL_EL0` `ENABLE | ISTATUS` with `IMASK` clear: the timer is asserting its interrupt.
const CNTV_FIRING: u64 = 0b101;

/// The vector table offset an exit from a lower EL using AArch64 was taken through.
pub const VECTOR_SYNC: u64 = 0x400;
pub const VECTOR_IRQ: u64 = 0x480;
pub const VECTOR_FIQ: u64 = 0x500;

/// What [`El2Port::enter`] returns as `HPFAR_EL2` for a Stage-2 permission fault whose IPA
/// it could not find.
pub const HPFAR_UNKNOWN: u64 = u64::MAX;

/// `SPSR_ELx.M` of thread mode (`SP_EL0`) at EL1 and at EL2.
const SPSR_EL1T: u64 = 0x04;
const SPSR_EL2T: u64 = 0x08;

/// Whether an exception came from a thread on `SP_EL0` at the kernel's own level, as the
/// resident image runs: EL1t, or EL2t on Apple Silicon, where the kernel keeps EL2 as the VHE
/// host. A guest's EL1 leaves through the world switch's vectors, never the kernel's, so the
/// kernel's vectors only ever see the one level it runs at.
pub const fn kernel_thread_mode(spsr: u64, current_el: u64) -> bool {
    matches!(current_el, SPSR_EL1T | SPSR_EL2T) && spsr & 0x1f == current_el
}

#[derive(Clone, Copy)]
#[repr(C, align(16384))]
pub struct Table([u64; ENTRIES_PER_16K_TABLE]);

static EMPTY_TABLE: Table = Table([0; ENTRIES_PER_16K_TABLE]);

/// Physically contiguous, zeroed, `PAGE`-aligned guest RAM and its non-executable host view.
#[derive(Clone, Copy)]
pub struct GuestRam {
    pub pa: u64,
    pub host_va: u64,
    pub len: u64,
}

/// One guest entry: what `enter` loads besides the vCPU's registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub vm_id: u32,
    pub vcpu_id: u32,
    pub vttbr: u64,
    pub vtcr: u64,
    /// [`GUEST_HCR_EL2`], with [`HCR_VI`] while the VMM raises the virtual IRQ line.
    pub hcr: u64,
    /// The VMM still has the last guest timer interrupt in flight: the timer must not fire.
    pub vtimer_masked: bool,
}

/// What needs EL2 and the memory system. A port exists only when this boot kept a way back into
/// EL2 and the CPU has a 16 KiB Stage-2 granule.
pub trait El2Port: Copy {
    /// The port of this boot, if it runs where guests can.
    fn probe() -> Option<Self>;
    fn pa_bits(self) -> u8;
    fn table_pa(self, table: &Table) -> u64;
    fn alloc_ram(self, len: u64) -> Option<GuestRam>;
    fn free_ram(self, ram: GuestRam);
    fn ram_read(self, ram: &GuestRam, offset: u64, dst: &mut [u8]);
    fn ram_write(self, ram: &GuestRam, offset: u64, src: &[u8]);
    /// Copies `len` bytes of `src` from `src_offset` to `dst` at `dst_offset`.
    fn copy_ram(self, dst: &GuestRam, dst_offset: u64, src: &GuestRam, src_offset: u64, len: u64);
    /// Writes back and invalidates `len` bytes of `ram` from `offset` to the point of coherency
    /// and invalidates the instruction caches, so a guest running with its MMU or caches off
    /// sees what the host wrote.
    fn clean_ram(self, ram: &GuestRam, offset: u64, len: u64);
    /// The host's value of the ID register `key` (`op0` 3, `op1` 0, `CRn` 0).
    fn id_reg(self, key: u16) -> u64;
    /// Runs the guest until it traps to EL2 and returns `[vector offset, ESR_EL2, FAR_EL2,
    /// HPFAR_EL2]`. Returns `[VECTOR_IRQ, 0, 0, 0]` without entering when a `kick` is pending.
    /// The hardware leaves `HPFAR_EL2` unknown on a Stage-2 permission fault outside a Stage-1
    /// table walk: there the port finds the IPA itself, through the guest's Stage 1, and returns
    /// it in `HPFAR_EL2`'s format, or [`HPFAR_UNKNOWN`].
    fn enter(self, regs: &mut VcpuRegsArm64, entry: &Entry) -> [u64; 4];
    /// Makes the current `enter` of this vCPU exit, or the next one return at once.
    fn kick(self, vm_id: u32, vcpu_id: u32);
    /// Makes all stores so far, such as a new table's entries, visible to every core's table
    /// walker before any later store.
    fn fence_tables(self);
    /// One whole store to an entry that other cores may be walking. It orders nothing.
    fn write_desc(self, entry: &mut u64, desc: u64);
    /// Break before make. Retires all translations for this VMID on every
    /// core, including leaves cleared before this call, without losing kicks.
    fn replace_leaf(self, vmid: u32, leaf: &mut u64, desc: u64);
    /// Retires all translations and pending kicks before reuse of a VMID.
    fn flush_vmid(self, vmid: u32);
}

/// A board without a world switch: the type has no values.
#[cfg(any(test, not(feature = "board-apple")))]
#[derive(Clone, Copy)]
pub enum NoEl2 {}

#[cfg(any(test, not(feature = "board-apple")))]
impl El2Port for NoEl2 {
    fn probe() -> Option<Self> { None }
    fn pa_bits(self) -> u8 { match self {} }
    fn table_pa(self, _: &Table) -> u64 { match self {} }
    fn alloc_ram(self, _: u64) -> Option<GuestRam> { match self {} }
    fn free_ram(self, _: GuestRam) { match self {} }
    fn ram_read(self, _: &GuestRam, _: u64, _: &mut [u8]) { match self {} }
    fn ram_write(self, _: &GuestRam, _: u64, _: &[u8]) { match self {} }
    fn copy_ram(self, _: &GuestRam, _: u64, _: &GuestRam, _: u64, _: u64) { match self {} }
    fn clean_ram(self, _: &GuestRam, _: u64, _: u64) { match self {} }
    fn id_reg(self, _: u16) -> u64 { match self {} }
    fn enter(self, _: &mut VcpuRegsArm64, _: &Entry) -> [u64; 4] { match self {} }
    fn kick(self, _: u32, _: u32) { match self {} }
    fn fence_tables(self) { match self {} }
    fn write_desc(self, _: &mut u64, _: u64) { match self {} }
    fn replace_leaf(self, _: u32, _: &mut u64, _: u64) { match self {} }
    fn flush_vmid(self, _: u32) { match self {} }
}

/// The 4-bit ID register fields `shifts`, as a mask.
const fn fields(shifts: &[u32]) -> u64 {
    let mut mask = 0;
    let mut i = 0;
    while i < shifts.len() {
        mask |= 0xf << shifts[i];
        i += 1;
    }
    mask
}

const PFR0: u16 = sysreg_key(3, 0, 0, 4, 0);
/// `ID_AA64PFR0_EL1.GIC`: the system register interface of a GICv3.
const PFR0_GIC_SHIFT: u32 = 24;

/// The ID registers a guest reads from the host, each as `(key, the fields it keeps, the
/// fields it sets)`. Every other register in the ID space reads as zero: AArch32, SVE, SME,
/// the FP8 and debug feature extensions and newer memory-model extensions are hidden.
pub const GUEST_ID_REGS: [(u16, u64, u64); 9] = [
    // ID_AA64PFR0_EL1: EL0, EL1, FP, AdvSIMD, DIT, CSV2, CSV3. No EL2, EL3, RAS, SVE, MPAM,
    // AMU or RME. GIC is [`guest_id_reg`]'s.
    (PFR0, fields(&[0, 4, 16, 20, 48, 56, 60]), 0),
    // ID_AA64PFR1_EL1: BT and SSBS. No MTE, SME, NMI or GCS.
    (sysreg_key(3, 0, 0, 4, 1), fields(&[0, 4]), 0),
    // ID_AA64DFR0_EL1: the debug architecture and its breakpoints (`MDCR_EL2` traps their
    // registers to the VMM). No PMU, SPE, trace or BRBE.
    (sysreg_key(3, 0, 0, 5, 0), fields(&[0, 12, 20, 28, 36]), 0),
    (sysreg_key(3, 0, 0, 6, 0), u64::MAX, 0),
    // ID_AA64ISAR1_EL1 without pointer authentication or LS64.
    (sysreg_key(3, 0, 0, 6, 1), !fields(&[4, 8, 24, 28, 60]), 0),
    // ID_AA64ISAR2_EL1 without WFxT, QARMA3 pointer authentication, MOPS (needs `HCRX_EL2`) or
    // the 128-bit system register instructions.
    (sysreg_key(3, 0, 0, 6, 2), !fields(&[0, 8, 12, 16, 32, 36]), 0),
    // ID_AA64MMFR0_EL1 without fine-grained traps.
    (sysreg_key(3, 0, 0, 7, 0), !fields(&[56]), 0),
    // ID_AA64MMFR1_EL1 without VHE, LORegions, stage-2 XN control, TWED or HCRX.
    (sysreg_key(3, 0, 0, 7, 1), !fields(&[8, 16, 28, 32, 40]), 0),
    // ID_AA64MMFR2_EL1 without nested virtualization, FWB or EVT.
    (sysreg_key(3, 0, 0, 7, 2), !fields(&[24, 40, 56]), 0),
];

/// What the guest reads from the ID register `key`. Linux uses `ICC_*_EL1` wherever PFR0 has a
/// GIC, whatever its device tree says, so the field is set only when those accesses trap.
fn guest_id_reg(port: impl El2Port, icc_trap: bool, key: u16) -> u64 {
    let gic = if key == PFR0 && icc_trap { 1 << PFR0_GIC_SHIFT } else { 0 };
    GUEST_ID_REGS.iter().find(|r| r.0 == key).map_or(0, |&(key, keep, set)| port.id_reg(key) & keep | set | gic)
}

/// The GICv3 CPU interface as Linux uses it, each `(ICC_*_EL1, read)`: SRE, CTLR, BPR1, PMR,
/// IGRPEN1, IAR1, EOIR1, SGI1R and PMR back. The writes are zero (EOIR1's is 1023, no
/// interrupt), so they change nothing on a CPU that carries them out.
const ICC_ACCESSES: [(u16, bool); 9] = [
    (sysreg_key(3, 0, 12, 12, 5), true),
    (sysreg_key(3, 0, 12, 12, 4), true),
    (sysreg_key(3, 0, 12, 12, 3), false),
    (sysreg_key(3, 0, 4, 6, 0), false),
    (sysreg_key(3, 0, 12, 12, 7), false),
    (sysreg_key(3, 0, 12, 12, 0), true),
    (ICC_EOIR1, false),
    (sysreg_key(3, 0, 12, 11, 5), false),
    (sysreg_key(3, 0, 4, 6, 0), true),
];
const ICC_EOIR1: u16 = sysreg_key(3, 0, 12, 12, 1);
const ICC_ALL: u16 = (1 << ICC_ACCESSES.len()) - 1;

/// Where the probe guest's page is, and its EL1 vectors in it.
const PROBE_GPA: u64 = 0x4000_0000;
const PROBE_VECTORS: usize = 0x800;
/// Its `HVC` immediates: all accesses done, or an exception it did not expect.
const PROBE_DONE: u32 = 0;
const PROBE_LOST: u32 = 1;

const fn mrs(rt: u32, key: u16) -> u32 { 0xd520_0000 | (key as u32) << 5 | rt }
const fn msr(key: u16, rt: u32) -> u32 { 0xd500_0000 | (key as u32) << 5 | rt }
const fn hvc(imm: u32) -> u32 { 0xd400_0002 | imm << 5 }

/// The probe guest: X3 is the access's bit, X1 collects the bits that were undefined at EL1 and
/// X2 the last such `ESR_EL1`. X0 is 1023. Its vectors for a synchronous exception at EL1h step
/// over the access; every other one gives up.
fn icc_probe_code() -> Vec<u32> {
    const ESR_EL1: u16 = sysreg_key(3, 0, 5, 2, 0);
    const ELR_EL1: u16 = sysreg_key(3, 0, 4, 0, 1);
    const HANG: u32 = 0x1400_0000; // B .
    const ERET: u32 = 0xd69f_03e0;
    let mut code = alloc::vec![HANG; (PROBE_VECTORS + 0x800) / 4];
    for (i, (key, read)) in ICC_ACCESSES.into_iter().enumerate() {
        code[2 * i] = 0xd280_0003 | 1 << i << 5; // MOVZ X3, #(1 << i)
        code[2 * i + 1] = if read { mrs(5, key) } else { msr(key, if key == ICC_EOIR1 { 0 } else { 31 }) };
    }
    code[2 * ICC_ACCESSES.len()] = hvc(PROBE_DONE);
    for vector in code[PROBE_VECTORS / 4..].chunks_exact_mut(0x80 / 4) {
        vector[0] = hvc(PROBE_LOST);
    }
    code[(PROBE_VECTORS + 0x200) / 4..][..6].copy_from_slice(&[
        mrs(2, ESR_EL1),
        0xaa03_0021, // ORR X1, X1, X3
        mrs(4, ELR_EL1),
        0x9100_1084, // ADD X4, X4, #4
        msr(ELR_EL1, 4),
        ERET,
    ]);
    code
}

/// What each of [`ICC_ACCESSES`] did in a guest on this CPU: trapped to EL2, was undefined at
/// EL1, or neither (the CPU carried it out). The masks have one bit per access.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IccProbe {
    /// The host's `ID_AA64PFR0_EL1.GIC`.
    pub pfr0_gic: u8,
    pub trapped: u16,
    pub undef: u16,
    /// `ESR_EL1` of the last undefined access.
    pub esr: u64,
    /// The guest got through all of them.
    pub done: bool,
}

impl IccProbe {
    /// The VMM can emulate a GICv3: it sees every access.
    pub fn icc_trap(&self) -> bool {
        self.done && self.trapped == ICC_ALL && self.undef == 0
    }
}

impl core::fmt::Display for IccProbe {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "icc_trap={} pfr0_gic={} trapped={:#x} undef={:#x} esr={:#x} done={} guest_gic=v{}",
            self.icc_trap(), self.pfr0_gic, self.trapped, self.undef, self.esr, self.done, if self.icc_trap() { 3 } else { 2 })
    }
}

/// An `MRS` of the trapped ID register space (`HCR_EL2.TID3`).
fn is_id_reg(sys: &SysRegIss) -> bool {
    sys.is_read && sys.op0 == 3 && sys.op1 == 0 && sys.crn == 0 && (1..=7).contains(&sys.crm)
}

/// Table pages with stable addresses. `reserve` allocates ahead so that mapping cannot fail.
struct Pool<P> {
    port: P,
    pages: Vec<Vec<Table>>,
    used: usize,
}

impl<P: El2Port> Pool<P> {
    fn reserve(&mut self, spare: usize) -> Result<(), i32> {
        while self.pages.len() - self.used < spare {
            let mut page = Vec::new();
            page.try_reserve_exact(1).map_err(|_| ENOMEM)?;
            // Copied from static to heap: a table on the way there is a quarter of a kernel stack.
            page.extend_from_slice(core::slice::from_ref(&EMPTY_TABLE));
            self.pages.try_reserve(1).map_err(|_| ENOMEM)?;
            self.pages.push(page);
        }
        Ok(())
    }
}

impl<P: El2Port> S2PagePool for Pool<P> {
    fn alloc_zeroed(&mut self) -> Option<usize> {
        (self.used < self.pages.len()).then(|| {
            self.used += 1;
            self.used - 1
        })
    }
    fn table_pa(&self, idx: usize) -> u64 { self.port.table_pa(&self.pages[idx][0]) }
    fn pa_to_idx(&self, pa: u64) -> Option<usize> { (0..self.used).find(|&i| self.table_pa(i) == pa) }
    fn table(&self, idx: usize) -> &[u64; ENTRIES_PER_16K_TABLE] { &self.pages[idx][0].0 }
    fn table_mut(&mut self, idx: usize) -> &mut [u64; ENTRIES_PER_16K_TABLE] { &mut self.pages[idx][0].0 }
    fn publish(&mut self, idx: usize, slot: usize, desc: u64) {
        self.port.fence_tables();
        self.port.write_desc(&mut self.pages[idx][0].0[slot], desc);
    }
}

/// A trapped access waiting for userspace's `data`.
#[derive(Clone, Copy)]
enum Completion {
    Mmio { reg: u8, width: u8, sign_extend: bool, sf64: bool },
    SysReg { reg: u8 },
    /// An `HVC` or `SMC`, already stepped past: `data` is the result in X0.
    Call,
}

struct Vcpu {
    regs: VcpuRegsArm64,
    pending: Option<Completion>,
}

/// What a trap leaves the vCPU to do.
enum Next {
    /// Handled here: the guest runs on.
    Guest,
    /// An exit for userspace.
    Exit(VcpuExitReason),
    /// The guest wrote a page its VM shares with a template, at this IPA: the VM copies it,
    /// then the guest runs the write again. Or it touched demand RAM without a page.
    Share(u64),
}

/// Guest RAM as a run found it. Slots are never unmapped while their VM lives.
#[derive(Clone, Copy)]
struct RamRange {
    gpa: u64,
    len: u64,
    writable: bool,
    demand: bool,
}

/// What a translation fault at `ipa` means if the VM has RAM there: a hole to fill, or a page
/// between break and make.
fn ram_fault(ram: &[Option<RamRange>], ipa: u64) -> Option<Next> {
    let range = ram.iter().flatten().find(|r| ipa.wrapping_sub(r.gpa) < r.len)?;
    Some(if range.demand { Next::Share(ipa) } else { Next::Guest })
}

impl Vcpu {
    fn new(vcpu_id: u32) -> Self {
        let regs = VcpuRegsArm64 {
            pstate: RESET_PSTATE,
            sctlr_el1: SCTLR_EL1_MMU_OFF,
            mpidr_el1: vcpu_mpidr(vcpu_id),
            ..VcpuRegsArm64::default()
        };
        Self { regs, pending: None }
    }

    /// Register 31 in a load, store or `MRS`/`MSR` is the zero register.
    fn reg(&self, reg: u8) -> u64 {
        self.regs.x.get(reg as usize).copied().unwrap_or(0)
    }

    fn set_reg(&mut self, reg: u8, value: u64) {
        if let Some(x) = self.regs.x.get_mut(reg as usize) {
            *x = value;
        }
    }

    fn advance(&mut self) {
        self.regs.pc = self.regs.pc.wrapping_add(4);
    }

    fn vtimer_firing(&self) -> bool {
        self.regs.cntv_ctl_el0 & 0b111 == CNTV_FIRING
    }

    fn complete(&mut self, run: &mut VcpuRunState) {
        if core::mem::take(&mut run.complete_pending) == 0 {
            return;
        }
        match self.pending.take() {
            None => return,
            Some(Completion::Call) => {
                self.set_reg(0, run.data);
                return;
            }
            Some(Completion::SysReg { reg }) => self.set_reg(reg, run.data),
            Some(Completion::Mmio { reg, width, sign_extend, sf64 }) => {
                let shift = 64 - 8 * u32::from(width);
                let mut value = if sign_extend { ((run.data << shift) as i64 >> shift) as u64 } else { run.data << shift >> shift };
                if !sf64 {
                    value &= u64::from(u32::MAX);
                }
                self.set_reg(reg, value);
            }
        }
        self.advance();
    }

    /// Clears what an exit reports and records where the guest stopped.
    fn begin_exit(&mut self, run: &mut VcpuRunState) {
        // A read userspace did not complete is retried by the guest, not completed later.
        self.pending = None;
        run.guest_rip = self.regs.pc;
        run.access_size = 0;
        run.gpa_or_port = 0;
        run.data = 0;
        run.data_hi = 0;
        run.raw_exit_code = 0;
        run.raw_exit_info1 = 0;
        run.raw_exit_info2 = 0;
    }

    /// Fills `run` for one trap and says what comes next. `ram` is the VM's RAM.
    fn exit(&mut self, port: impl El2Port, icc_trap: bool, [vector, esr, far, hpfar]: [u64; 4], ram: &[Option<RamRange>], vtimer_masked: bool, run: &mut VcpuRunState) -> Next {
        self.begin_exit(run);
        run.raw_exit_code = if vector == VECTOR_SYNC { esr } else { vector };
        match vector {
            VECTOR_SYNC => {}
            VECTOR_IRQ | VECTOR_FIQ if self.vtimer_firing() && !vtimer_masked => {
                run.data = self.regs.cntv_ctl_el0;
                run.data_hi = self.regs.cntv_cval_el0;
                return Next::Exit(VcpuExitReason::VtimerActivated);
            }
            VECTOR_IRQ | VECTOR_FIQ => return Next::Exit(VcpuExitReason::Interrupted),
            _ => return Next::Exit(VcpuExitReason::InternalError),
        }
        let trap = decode_esr_el2(esr);
        if let EsrEl2::InstrAbortLowerEl { ifsc: 4..=7, .. } = trap {
            if let Some(next) = ram_fault(ram, faulting_ipa(hpfar, far)) { return next; }
        }
        Next::Exit(match trap {
            EsrEl2::WfiWfe { is_wfe: true } => {
                self.advance();
                VcpuExitReason::Interrupted
            }
            EsrEl2::WfiWfe { is_wfe: false } => {
                self.advance();
                run.data = self.regs.cntv_ctl_el0;
                run.data_hi = self.regs.cntv_cval_el0;
                VcpuExitReason::Hlt
            }
            // `ELR_EL2` is already past an `HVC`, but still on a trapped `SMC`.
            call @ (EsrEl2::Hvc64 { .. } | EsrEl2::Smc64 { .. }) => {
                let smc = matches!(call, EsrEl2::Smc64 { .. });
                if smc {
                    self.advance();
                }
                run.gpa_or_port = self.regs.x[0];
                run.data = self.regs.x[1];
                run.data_hi = self.regs.x[2];
                run.raw_exit_info1 = self.regs.x[3];
                self.pending = Some(Completion::Call);
                if smc { VcpuExitReason::Smc } else { VcpuExitReason::Hvc }
            }
            EsrEl2::SysReg(sys) if is_id_reg(&sys) => {
                self.set_reg(sys.rt, guest_id_reg(port, icc_trap, sys.reg_key()));
                self.advance();
                return Next::Guest;
            }
            EsrEl2::SysReg(sys) => {
                run.gpa_or_port = u64::from(sys.reg_key());
                run.access_size = 8;
                if sys.is_read {
                    self.pending = Some(Completion::SysReg { reg: sys.rt });
                } else {
                    run.data = self.reg(sys.rt);
                    self.advance();
                }
                VcpuExitReason::SysRegTrap
            }
            EsrEl2::DataAbortLowerEl(abort) => return self.data_abort(abort, far, hpfar, ram, run),
            _ => {
                run.raw_exit_info1 = far;
                run.raw_exit_info2 = hpfar;
                VcpuExitReason::InternalError
            }
        })
    }

    /// A permission fault on writable RAM is a write to a shared page, and a translation fault
    /// inside RAM meets a hole or a page between break and make: none leaves the hypervisor. Outside
    /// RAM, a translation fault on an access the syndrome describes is MMIO. Anything else stops
    /// at the instruction: without `ISV` there is no register or width.
    fn data_abort(&mut self, abort: DataAbortIss, far: u64, hpfar: u64, ram: &[Option<RamRange>], run: &mut VcpuRunState) -> Next {
        let ipa = faulting_ipa(hpfar, far);
        let writable = || ram.iter().flatten().any(|r| ipa.wrapping_sub(r.gpa) < r.len && r.writable);
        match abort.dfsc & 0x3c {
            0x0c if abort.is_write && !abort.cache_maint && hpfar != HPFAR_UNKNOWN && writable() => return Next::Share(ipa),
            0x04 => if let Some(next) = ram_fault(ram, ipa) { return next },
            _ => {}
        }
        let translation_fault = abort.dfsc & 0x3c == 0x04;
        if !abort.isv || abort.s1ptw || abort.cache_maint || !translation_fault {
            run.raw_exit_info1 = far;
            run.raw_exit_info2 = hpfar;
            return Next::Exit(VcpuExitReason::InternalError);
        }
        run.gpa_or_port = ipa;
        run.access_size = abort.width;
        Next::Exit(if abort.is_write {
            run.data = self.reg(abort.srt) & (u64::MAX >> (64 - 8 * u32::from(abort.width)));
            self.advance();
            VcpuExitReason::MmioWrite
        } else {
            self.pending = Some(Completion::Mmio { reg: abort.srt, width: abort.width, sign_extend: abort.sign_extend, sf64: abort.sf64 });
            VcpuExitReason::MmioRead
        })
    }
}

/// `PSTATE` may select only AArch64 EL0t, EL1t or EL1h: anything else would let `ERET` leave
/// the guest at the host's exception level.
fn guest_pstate(pstate: u64) -> bool {
    matches!(pstate & 0x1f, 0x0 | 0x4 | 0x5)
}

struct VcpuSlot {
    created: bool,
    /// `None` while a `Run` holds it.
    vcpu: Option<Box<Vcpu>>,
    kicked: bool,
    /// The host may have written RAM since this vCPU last saw all of it cleaned.
    unclean: bool,
    /// It last started with its MMU or caches off.
    uncached: bool,
}

impl VcpuSlot {
    const EMPTY: Self = Self { created: false, vcpu: None, kicked: false, unclean: true, uncached: false };

    fn running(&self) -> bool {
        self.created && self.vcpu.is_none()
    }

    fn idle(&mut self) -> Result<&mut Vcpu, i32> {
        if self.running() {
            return Err(EBUSY);
        }
        self.vcpu.as_deref_mut().ok_or(ENOENT)
    }
}

/// The buddy allocator must get the original order back. Adjacent pages from
/// map_mem pin one contiguous allocation. Each CoW copy owns one page.
struct Allocation<P: El2Port> {
    port: P,
    ram: GuestRam,
}

impl<P: El2Port> Allocation<P> {
    fn new(port: P, len: u64) -> Result<Arc<Self>, i32> {
        port.alloc_ram(len).map(|ram| Arc::new(Self { port, ram })).ok_or(ENOMEM)
    }
}

impl<P: El2Port> Drop for Allocation<P> {
    fn drop(&mut self) {
        self.port.free_ram(self.ram);
    }
}

/// A `map_mem` call whose arguments fit its VM.
pub struct MapPlan<P: El2Port> {
    port: P,
    vm_id: u32,
    range: RamRange,
    exec: bool,
}

/// Zeroed RAM for a [`MapPlan`], not yet the guest's. Demand RAM has no backing yet.
pub struct NewRam<P: El2Port> {
    plan: MapPlan<P>,
    backing: Option<Arc<Allocation<P>>>,
    frames: Vec<Frame<P>>,
}

impl<P: El2Port> MapPlan<P> {
    /// Allocates and zeroes. Takes as long as the RAM is large and needs no lock.
    pub fn back(self) -> Result<NewRam<P>, i32> {
        let count = (self.range.len / PAGE) as usize;
        let mut frames = Vec::new();
        frames.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        let backing = if self.range.demand { None } else { Some(Allocation::new(self.port, self.range.len)?) };
        frames.resize_with(count, || Frame { backing: backing.clone(), shared: false });
        Ok(NewRam { plan: self, backing, frames })
    }
}

/// Fresh, zeroed pages for holes and copies of shared ones.
pub struct NewPages<P: El2Port>(Vec<Arc<Allocation<P>>>);

impl<P: El2Port> NewPages<P> {
    pub fn new(port: P, count: usize) -> Result<Self, i32> {
        let mut pages = Vec::new();
        pages.try_reserve_exact(count).map_err(|_| ENOMEM)?;
        for _ in 0..count { pages.push(Allocation::new(port, PAGE)?); }
        Ok(Self(pages))
    }

    /// More than were asked for are needed when the guest or its snapshots changed meanwhile.
    fn take(&mut self, port: P) -> Result<Arc<Allocation<P>>, i32> {
        self.0.pop().map_or_else(|| Allocation::new(port, PAGE), Ok)
    }
}

struct Frame<P: El2Port> {
    /// `None` in demand RAM the VM has not touched.
    backing: Option<Arc<Allocation<P>>>,
    /// The backing is a template's.
    shared: bool,
}

impl<P: El2Port> Frame<P> {
    const HOLE: Self = Self { backing: None, shared: false };

    fn private(&self) -> bool { self.backing.is_some() && !self.shared }

    /// The RAM behind this frame and where `slot_offset` is in it.
    fn ram(&self, slot_offset: u64) -> Option<(&GuestRam, u64)> {
        let ram = &self.backing.as_ref()?.ram;
        Some((ram, if ram.len == PAGE { slot_offset % PAGE } else { slot_offset }))
    }
}

struct MemSlot<P: El2Port> {
    range: RamRange,
    exec: bool,
    frames: Vec<Frame<P>>,
}

impl<P: El2Port> MemSlot<P> {
    fn shared_copy(&self) -> Result<Self, i32> {
        let mut frames = Vec::new();
        frames.try_reserve_exact(self.frames.len()).map_err(|_| ENOMEM)?;
        frames.extend(self.frames.iter().map(|f| Frame { backing: f.backing.clone(), shared: f.backing.is_some() }));
        Ok(Self { range: self.range, exec: self.exec, frames })
    }
}

struct Vm<P: El2Port> {
    pool: Pool<P>,
    tables: Stage2Tables,
    template: bool,
    mem: [Option<MemSlot<P>>; HV_MAX_MEM_SLOTS],
    // The host pin is indexed by token. A Stage-2 import holds a second
    // reference, indexed by IPA with its stable L3 table index for revoke.
    pins: BTreeMap<u64, Arc<Allocation<P>>>,
    imports: BTreeMap<u64, (Arc<Allocation<P>>, usize)>,
    /// Pages of guest RAM that go back to the host with this VM.
    resident: u64,
    vcpus: [VcpuSlot; HV_MAX_VCPUS_PER_VM],
}

impl<P: El2Port> Vm<P> {
    fn new(port: P, bits: u8) -> Result<Box<Self>, i32> {
        let mut pool = Pool { port, pages: Vec::new(), used: 0 };
        pool.reserve(1)?;
        let tables = Stage2Tables::new(&mut pool, bits).map_err(|_| ENOMEM)?;
        Ok(Box::new(Self {
            pool,
            tables,
            template: false,
            mem: [const { None }; HV_MAX_MEM_SLOTS],
            pins: BTreeMap::new(),
            imports: BTreeMap::new(),
            resident: 0,
            vcpus: [const { VcpuSlot::EMPTY }; HV_MAX_VCPUS_PER_VM],
        }))
    }

    /// Build off to the side. A failed reservation leaves the source usable
    /// and drops any references already acquired for the new page tables.
    fn snapshot(&self, template: bool) -> Result<Box<Self>, i32> {
        let mut next = Self::new(self.pool.port, self.tables.ipa_bits())?;
        next.template = template;
        for (i, slot) in self.mem.iter().enumerate() {
            let Some(slot) = slot else { continue };
            let start = slot.range.gpa;
            let last = start + slot.range.len - 1;
            // Blocks with nothing but holes need no table.
            let (mut blocks, mut seen) = (0, u64::MAX);
            for (i, _) in slot.frames.iter().enumerate().filter(|(_, f)| f.backing.is_some()) {
                let block = (start + i as u64 * PAGE) / BLOCK;
                blocks += u64::from(core::mem::replace(&mut seen, block) != block);
            }
            next.pool.reserve(((last >> 36) - (start >> 36) + 1 + blocks) as usize)?;
            next.mem[i] = Some(slot.shared_copy()?);
            next.share(i)?;
        }
        Ok(next)
    }

    /// `gpa`, `ram.pa` and `ram.len` are `PAGE`-aligned and the range is free.
    fn map(&mut self, gpa: u64, ram: GuestRam, perm: S2Perm, exec: bool) -> Result<(), i32> {
        let end = gpa + ram.len;
        let level2 = (((end - 1) >> 36) - (gpa >> 36) + 1) as usize;
        // Blocks need no table; only the two ends do when `gpa` and `pa` are congruent.
        let level3 = if gpa % BLOCK == ram.pa % BLOCK { 2 } else { (((end - 1) / BLOCK) - (gpa / BLOCK) + 1) as usize };
        self.pool.reserve(level2 + level3)?;
        let port = self.pool.port;
        // The zeroes of the RAM come before any leaf that maps it.
        port.fence_tables();
        let mut at = 0;
        while at < ram.len {
            let (ipa, pa) = (gpa + at, ram.pa + at);
            // Reuse an empty L3 left by revoked imports. Replacing a valid
            // table descriptor with a block would require break-before-make.
            if ipa % BLOCK == 0 && pa % BLOCK == 0 && ram.len - at >= BLOCK
                && self.tables.raw_leaf_desc(&self.pool, ipa).is_none() {
                self.tables.map_block_32m(&mut self.pool, ipa, pa, S2MemAttr::NormalWb, perm, exec).map_err(|_| EINVAL)?;
                at += BLOCK;
                continue;
            }
            let table = self.tables.split_block_to_pages(&mut self.pool, ipa).map_err(|_| EINVAL)?;
            let stop = ram.len.min(at + BLOCK - ipa % BLOCK);
            while at < stop {
                let leaf = &mut self.pool.table_mut(table)[s2_l3_index(gpa + at)];
                port.write_desc(leaf, s2_l3_page_desc(ram.pa + at, S2MemAttr::NormalWb, perm, exec));
                at += PAGE;
            }
        }
        port.fence_tables();
        Ok(())
    }

    /// Map a shared slot as read-only 16 KiB leaves, even for aligned 32 MiB spans.
    fn share(&mut self, index: usize) -> Result<(), i32> {
        let slot = self.mem[index].as_ref().ok_or(ENOENT)?;
        let (mut table, mut block) = (0, u64::MAX);
        for (i, frame) in slot.frames.iter().enumerate() {
            let offset = i as u64 * PAGE;
            let ipa = slot.range.gpa + offset;
            let Some((ram, at)) = frame.ram(offset) else { continue };
            if core::mem::replace(&mut block, ipa / BLOCK) != ipa / BLOCK {
                table = self.tables.split_block_to_pages(&mut self.pool, ipa).map_err(|_| EINVAL)?;
            }
            let pa = ram.pa + at;
            self.pool.table_mut(table)[s2_l3_index(ipa)] = s2_l3_page_desc(pa, S2MemAttr::NormalWb, S2Perm::ReadOnly, slot.exec);
        }
        Ok(())
    }

    /// The memory slot a new mapping of `range` takes.
    fn free_slot(&self, range: RamRange) -> Result<usize, i32> {
        let end = range.gpa + range.len;
        if self.imports.range(range.gpa..end).next().is_some()
            || self.mem.iter().flatten().any(|s| range.gpa < s.range.gpa + s.range.len && s.range.gpa < end) {
            return Err(EEXIST);
        }
        self.mem.iter().position(Option::is_none).ok_or(ENOSPC)
    }

    /// The pages of `[gpa, gpa + len)` that a write has to copy or fill first.
    fn missing_pages(&self, gpa: u64, len: usize) -> Result<usize, i32> {
        let (mut done, mut missing) = (0, 0);
        while done < len as u64 {
            let ipa = gpa.checked_add(done).ok_or(EINVAL)?;
            let (index, offset) = self.locate(ipa)?;
            let slot = self.mem[index].as_ref().ok_or(ENOENT)?;
            missing += usize::from(!slot.frames[(offset / PAGE) as usize].private());
            done += PAGE - ipa % PAGE;
        }
        Ok(missing)
    }

    fn locate(&self, ipa: u64) -> Result<(usize, u64), i32> {
        self.mem.iter().enumerate().find_map(|(i, slot)| {
            let r = slot.as_ref()?.range;
            let offset = ipa.wrapping_sub(r.gpa);
            (offset < r.len).then_some((i, offset))
        }).ok_or(ENOENT)
    }

    fn exclusive_pin(&self, frame: HvSharedFrame) -> Result<&Arc<Allocation<P>>, i32> {
        let pin = self.pins.get(&frame.token).ok_or(ENOENT)?;
        if (frame.pa, frame.host_va, frame.len) != (pin.ram.pa, pin.ram.host_va, PAGE) { return Err(EINVAL); }
        // Only the lifecycle lock holder can take or release a reference.
        if Arc::strong_count(pin) != 1 { return Err(EBUSY); }
        Ok(pin)
    }

    /// The lifecycle lock serializes writers, including two vCPUs faulting on
    /// the same leaf. The later one just retries the instruction.
    fn make_private(&mut self, vm_id: u32, ipa: u64, pages: &mut NewPages<P>) -> Result<(), i32> {
        let (index, offset) = self.locate(ipa)?;
        let slot = self.mem[index].as_mut().ok_or(ENOENT)?;
        let frame = &mut slot.frames[(offset / PAGE) as usize];
        if frame.private() { return Ok(()); }
        let port = self.pool.port;
        // A hole may lie where the VM has no table yet.
        if frame.backing.is_none() { self.pool.reserve(2)?; }
        let table = self.tables.split_block_to_pages(&mut self.pool, ipa).map_err(|_| EINVAL)?;
        let backing = pages.take(port)?;
        let ram = backing.ram;
        if let Some((old, at)) = frame.ram(offset & !(PAGE - 1)) { port.copy_ram(&ram, 0, old, at, PAGE); }
        port.clean_ram(&ram, 0, PAGE);
        let perm = if slot.range.writable { S2Perm::ReadWrite } else { S2Perm::ReadOnly };
        let desc = s2_l3_page_desc(ram.pa, S2MemAttr::NormalWb, perm, slot.exec);
        // Break before make. All remote translations must retire before the
        // old allocation loses this page's reference.
        let leaf = &mut self.pool.table_mut(table)[s2_l3_index(ipa)];
        port.replace_leaf(vm_id, leaf, desc);
        *frame = Frame { backing: Some(backing), shared: false };
        self.resident += 1;
        Ok(())
    }

    /// Calls `f` with each page in `ranges` the VM owns alone and the place of its leaf, a table
    /// and an index. Such a page has a leaf, so blocks without an L3 table are passed over.
    fn private_pages(&mut self, ranges: &[HvMemRange], mut f: impl FnMut(&mut Pool<P>, (usize, usize), &mut Frame<P>)) {
        for range in ranges {
            for slot in self.mem.iter_mut().flatten() {
                let mut at = range.gpa.max(slot.range.gpa);
                let end = (range.gpa + range.len).min(slot.range.gpa + slot.range.len);
                while at < end {
                    let stop = end.min((at / BLOCK + 1) * BLOCK);
                    if let Some(table) = self.tables.l3_table(&self.pool, at) {
                        let frames = &mut slot.frames[((at - slot.range.gpa) / PAGE) as usize..((stop - slot.range.gpa) / PAGE) as usize];
                        for (i, frame) in frames.iter_mut().enumerate().filter(|(_, f)| f.private()) {
                            f(&mut self.pool, (table, s2_l3_index(at) + i), frame);
                        }
                    }
                    at = stop;
                }
            }
        }
    }

    /// Whether demand slots cover all of `range`, which may cross from one into the next.
    fn in_demand_ram(&self, range: HvMemRange) -> bool {
        let Some(end) = range.gpa.checked_add(range.len) else { return false };
        if range.len == 0 || (range.gpa | range.len) % PAGE != 0 { return false; }
        let mut at = range.gpa;
        while at < end {
            let Some(slot) = self.mem.iter().flatten().map(|s| s.range).find(|r| r.demand && at.wrapping_sub(r.gpa) < r.len) else { return false };
            at = slot.gpa + slot.len;
        }
        true
    }

    /// Calls f once per 16 KiB span, with offsets in the backing and request. A hole has no RAM.
    fn walk_ram(&self, gpa: u64, len: usize, mut f: impl FnMut(Option<(&GuestRam, u64)>, usize, usize)) -> Result<(), i32> {
        let mut done = 0;
        while done < len {
            let at = gpa.checked_add(done as u64).ok_or(EINVAL)?;
            let (index, offset) = self.locate(at)?;
            let slot = self.mem[index].as_ref().ok_or(ENOENT)?;
            let frame = &slot.frames[(offset / PAGE) as usize];
            let n = (PAGE - offset % PAGE).min((len - done) as u64) as usize;
            f(frame.ram(offset), done, n);
            done += n;
        }
        Ok(())
    }
}

/// One vCPU taken out of its VM, so the guest runs without the hypervisor's lock.
pub struct Run<P: El2Port> {
    port: P,
    vm_id: u32,
    vcpu_id: u32,
    vcpu: Box<Vcpu>,
    kicked: bool,
    vttbr: u64,
    vtcr: u64,
    icc_trap: bool,
    /// The VM's RAM, when this entry has to clean it.
    clean: Vec<Arc<Allocation<P>>>,
    ram: [Option<RamRange>; HV_MAX_MEM_SLOTS],
}

impl<P: El2Port> Run<P> {
    /// Runs the guest until an exit for userspace. `run.request_irq_window` carries this
    /// entry's `VCPU_ARM64_*` bits. `cow` is [`Hypervisor::cow`], under its lock.
    pub fn enter(&mut self, run: &mut VcpuRunState, mut cow: impl FnMut(u64, NewPages<P>) -> Result<(), i32>) -> Result<(), i32> {
        let flags = run.request_irq_window;
        let entry = Entry {
            vm_id: self.vm_id,
            vcpu_id: self.vcpu_id,
            vttbr: self.vttbr,
            vtcr: self.vtcr,
            hcr: GUEST_HCR_EL2 | if flags & VCPU_ARM64_VIRQ != 0 { HCR_VI } else { 0 },
            vtimer_masked: flags & VCPU_ARM64_VTIMER_MASKED != 0,
        };
        let vcpu = &mut *self.vcpu;
        let reason = if self.kicked {
            vcpu.begin_exit(run);
            VcpuExitReason::Interrupted
        } else {
            for ram in self.clean.drain(..) {
                self.port.clean_ram(&ram.ram, 0, ram.ram.len);
            }
            loop {
                let trap = self.port.enter(&mut vcpu.regs, &entry);
                match vcpu.exit(self.port, self.icc_trap, trap, &self.ram, entry.vtimer_masked, run) {
                    Next::Guest => {}
                    Next::Exit(reason) => break reason,
                    Next::Share(ipa) => cow(ipa, NewPages::new(self.port, 1)?)?,
                }
            }
        };
        run.exit_reason = reason as u32;
        run.ready_for_irq = u8::from(vcpu.regs.pstate & PSTATE_I == 0);
        Ok(())
    }
}

pub struct Hypervisor<P: El2Port> {
    port: Option<P>,
    probed: bool,
    /// [`IccProbe::icc_trap`] of this CPU.
    icc_trap: bool,
    last_token: u64,
    vms: [Option<Box<Vm<P>>>; HV_MAX_VMS],
}

impl<P: El2Port> Hypervisor<P> {
    pub const fn new(port: Option<P>) -> Self {
        Self { port, probed: false, icc_trap: false, last_token: 0, vms: [const { None }; HV_MAX_VMS] }
    }

    /// Looks for EL2 once: without a port, the first call asks `P::probe` and later ones keep
    /// its answer. The call that finds a port also measures its GICv3 traps, for the log.
    pub fn probe(&mut self) -> Option<IccProbe> {
        if core::mem::replace(&mut self.probed, true) || self.port.is_some() {
            return None;
        }
        self.port = P::probe();
        self.available().ok()?;
        Some(self.probe_icc())
    }

    /// Runs the probe guest. A guest that cannot run or finish leaves the GICv2, which needs
    /// nothing from the CPU.
    fn probe_icc(&mut self) -> IccProbe {
        let mut found = IccProbe::default();
        if let Ok(vm_id) = self.create(0) {
            let _ = self.run_icc_probe(vm_id, &mut found);
            // No vCPU is out, so the VM goes.
            let _ = self.destroy(vm_id);
        }
        self.icc_trap = found.icc_trap();
        found
    }

    fn run_icc_probe(&mut self, vm_id: u32, found: &mut IccProbe) -> Result<(), i32> {
        let (port, _) = self.available()?;
        found.pfr0_gic = (port.id_reg(PFR0) >> PFR0_GIC_SHIFT) as u8 & 15;
        self.map_mem(vm_id, PROBE_GPA, PAGE, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC)?;
        for (i, word) in icc_probe_code().into_iter().enumerate() {
            self.mem_write(vm_id, PROBE_GPA + 4 * i as u64, &word.to_le_bytes(), &mut NewPages(Vec::new()))?;
        }
        self.create_vcpu(vm_id, 0)?;
        let mut regs = self.get_regs_arm64(vm_id, 0)?;
        regs.pc = PROBE_GPA;
        regs.vbar_el1 = PROBE_GPA + PROBE_VECTORS as u64;
        regs.x[0] = 1023;
        self.set_regs_arm64(vm_id, 0, &regs)?;
        let mut run = VcpuRunState::default();
        // One exit per access at most, and room for host interrupts in between.
        for _ in 0..1000 {
            let mut cpu = self.start_run(vm_id, 0, &mut run)?;
            let entered = cpu.enter(&mut run, |_, _| Err(EINVAL));
            self.finish_run(cpu);
            entered?;
            match VcpuExitReason::from_u32(run.exit_reason) {
                Some(VcpuExitReason::Interrupted) => {}
                Some(VcpuExitReason::SysRegTrap) => {
                    let access = (run.gpa_or_port as u16, run.raw_exit_code & 1 != 0);
                    let i = ICC_ACCESSES.iter().position(|&a| a == access).ok_or(EINVAL)?;
                    found.trapped |= 1 << i;
                    run.complete_pending = u8::from(access.1);
                    run.data = 0;
                }
                Some(VcpuExitReason::Hvc) => {
                    (found.undef, found.esr) = (run.data as u16, run.data_hi);
                    found.done = run.raw_exit_code as u32 & 0xffff == PROBE_DONE;
                    return Ok(());
                }
                _ => return Err(EINVAL),
            }
        }
        Err(EBUSY)
    }

    /// The port and the IPA width it allows, or `ENOSYS`.
    pub fn available(&self) -> Result<(P, u8), i32> {
        let port = self.port.ok_or(ENOSYS)?;
        let bits = port.pa_bits().min(MAX_IPA_BITS);
        if bits < MIN_IPA_BITS {
            return Err(ENOSYS);
        }
        Ok((port, bits))
    }

    pub fn caps(&self) -> HvCaps {
        let mut caps = HvCaps { abi_version: HV_ABI_VERSION, backend: HvBackendKind::None as u32, ..HvCaps::default() };
        if let Ok((_, bits)) = self.available() {
            caps.backend = HvBackendKind::Arm64El2 as u32;
            caps.max_vcpus = HV_MAX_VCPUS_PER_VM as u32;
            caps.max_asid_or_vpid = HV_MAX_VMS as u32;
            caps.features = HV_FEAT_NESTED_PAGING | HV_FEAT_VPID_OR_ASID_FLUSH | HV_FEAT_SHARED_FRAME | HV_FEAT_DEMAND_RAM;
            caps.phys_addr_bits = u32::from(bits);
        }
        caps
    }

    fn lookup(&mut self, vm_id: u32) -> Result<&mut Vm<P>, i32> {
        self.available()?;
        let index = (vm_id as usize).checked_sub(1).ok_or(ENOENT)?;
        self.vms.get_mut(index).and_then(|vm| vm.as_deref_mut()).ok_or(ENOENT)
    }

    fn vm(&mut self, vm_id: u32) -> Result<&mut Vm<P>, i32> {
        self.lookup(vm_id).and_then(|vm| if vm.template { Err(ENOENT) } else { Ok(vm) })
    }

    fn vcpu(&mut self, vm_id: u32, vcpu_id: u32) -> Result<&mut VcpuSlot, i32> {
        self.vm(vm_id)?.vcpus.get_mut(vcpu_id as usize).ok_or(EINVAL)
    }

    /// Handles are `1..=HV_MAX_VMS`; a VM's handle is also its VMID.
    pub fn create(&mut self, flags: u32) -> Result<u32, i32> {
        let (port, bits) = self.available()?;
        if flags != 0 {
            return Err(EINVAL);
        }
        let index = self.vms.iter().position(Option::is_none).ok_or(ENOSPC)?;
        self.vms[index] = Some(Vm::new(port, bits)?);
        Ok(index as u32 + 1)
    }

    /// Consumes the VM in place. The ABI requires all host views to have
    /// been released. No vCPU state is part of a memory template.
    pub fn freeze(&mut self, vm_id: u32) -> Result<u32, i32> {
        let vm = self.vm(vm_id)?;
        // A pending MMIO, system-register or PSCI result lives outside the
        // register file. The VMM must complete it before saving the registers.
        if !vm.pins.is_empty() || vm.vcpus.iter().any(|slot| {
            slot.running() || slot.vcpu.as_ref().is_some_and(|cpu| cpu.pending.is_some())
        }) {
            return Err(EBUSY);
        }
        let template = vm.snapshot(true)?;
        vm.pool.port.flush_vmid(vm_id);
        self.vms[vm_id as usize - 1] = Some(template);
        Ok(vm_id)
    }

    pub fn clone_vm(&mut self, template_id: u32) -> Result<u32, i32> {
        self.available()?;
        let index = self.vms.iter().position(Option::is_none).ok_or(ENOSPC)?;
        let template = self.lookup(template_id)?;
        if !template.template { return Err(ENOENT); }
        let vm = template.snapshot(false)?;
        self.vms[index] = Some(vm);
        Ok(index as u32 + 1)
    }

    pub fn template_drop(&mut self, template_id: u32) -> Result<(), i32> {
        // Templates are never run. Freeze already retired the old VMID.
        if !self.lookup(template_id)?.template { return Err(ENOENT); }
        self.vms[template_id as usize - 1] = None;
        Ok(())
    }

    /// Gives the VM its own copy, in `page`, of the shared page at `ipa`, or `page` for a hole.
    pub fn cow(&mut self, vm_id: u32, ipa: u64, mut page: NewPages<P>) -> Result<(), i32> {
        self.vm(vm_id)?.make_private(vm_id, ipa, &mut page)
    }

    /// Only fresh buddy RAM is eligible. A host-supplied physical address
    /// can never introduce device memory or another VM's page into Stage-2.
    pub fn alloc_frame(&mut self, vm_id: u32) -> Result<HvSharedFrame, i32> {
        let token = self.last_token.checked_add(1).ok_or(ENOSPC)?;
        let vm = self.vm(vm_id)?;
        let port = vm.pool.port;
        let ram = port.alloc_ram(PAGE).ok_or(ENOMEM)?;
        let pin = Allocation { port, ram };
        if ram.len != PAGE || ram.pa == 0 || ram.pa % PAGE != 0
            || ram.pa > (1u64 << vm.tables.ipa_bits()) - PAGE || ram.host_va != VA_HHDM_BASE + ram.pa {
            return Err(EINVAL);
        }
        vm.pins.insert(token, Arc::new(pin));
        self.last_token = token;
        Ok(HvSharedFrame { token, host_va: ram.host_va, pa: ram.pa, ipa: 0, len: PAGE })
    }

    pub fn import_frame(&mut self, vm_id: u32, frame: HvSharedFrame) -> Result<(), i32> {
        let vm = self.vm(vm_id)?;
        let pin = vm.exclusive_pin(frame)?.clone();
        let ipa = frame.ipa;
        if ipa % PAGE != 0 || ipa >= 1u64 << vm.tables.ipa_bits() { return Err(EINVAL); }
        if vm.locate(ipa).is_ok() || vm.imports.contains_key(&ipa) { return Err(EEXIST); }
        vm.pool.reserve(2)?;
        let table = vm.tables.split_block_to_pages(&mut vm.pool, ipa).map_err(|_| EINVAL)?;
        let port = vm.pool.port;
        let leaf = &mut vm.pool.table_mut(table)[s2_l3_index(ipa)];
        if *leaf != 0 { return Err(EEXIST); }
        let desc = s2_l3_page_desc(pin.ram.pa, S2MemAttr::NormalWb, S2Perm::ReadWrite, false);
        vm.imports.insert(ipa, (pin, table));
        if vm.vcpus.iter().any(VcpuSlot::running) {
            port.replace_leaf(vm_id, leaf, desc);
        } else {
            // Entry publishes new mappings with DSB ISH.
            port.write_desc(leaf, desc);
        }
        Ok(())
    }

    pub fn revoke_frames(&mut self, vm_id: u32, ipa: u64, len: u64) -> Result<(), i32> {
        let vm = self.vm(vm_id)?;
        if len == 0 || (ipa | len) % PAGE != 0 { return Err(EINVAL); }
        let end = ipa.checked_add(len).filter(|&end| end <= 1u64 << vm.tables.ipa_bits()).ok_or(EINVAL)?;
        // Validate the entire range before clearing any leaf. Every import
        // occupies a distinct aligned IPA and holds its L3 until revoke.
        if vm.imports.range(ipa..end).count() as u64 != len / PAGE { return Err(ENOENT); }
        let port = vm.pool.port;
        for (&at, &(_, table)) in vm.imports.range(ipa..end) {
            let leaf = &mut vm.pool.table_mut(table)[s2_l3_index(at)];
            if at == end - PAGE {
                // One broadcast for the batch. Apple uses DSB ISHST,
                // VMALLS12E1IS, DSB ISH, ISB under the target VTTBR.
                port.replace_leaf(vm_id, leaf, 0);
            } else {
                port.write_desc(leaf, 0);
            }
        }
        for at in (ipa..end).step_by(PAGE as usize) { vm.imports.remove(&at); }
        Ok(())
    }

    pub fn free_frame(&mut self, vm_id: u32, frame: HvSharedFrame) -> Result<(), i32> {
        let vm = self.vm(vm_id)?;
        vm.exclusive_pin(frame)?;
        vm.pins.remove(&frame.token);
        Ok(())
    }

    /// `VCPU_CTL_DISCARD_RAM`: checks every range, then turns the VM's own pages there into holes.
    pub fn discard(&mut self, vm_id: u32, ranges: &[HvMemRange]) -> Result<(), i32> {
        let vm = self.vm(vm_id)?;
        if !ranges.iter().all(|&range| vm.in_demand_ram(range)) { return Err(EINVAL); }
        let port = vm.pool.port;
        let mut last: Option<(usize, usize)> = None;
        vm.private_pages(ranges, |pool, leaf, _| {
            // A page may be named twice.
            if last == Some(leaf) || pool.table(leaf.0)[leaf.1] == 0 { return; }
            // One broadcast at the last leaf retires those cleared before it.
            if let Some((table, index)) = last.replace(leaf) { port.write_desc(&mut pool.table_mut(table)[index], 0); }
        });
        let Some((table, index)) = last else { return Ok(()) };
        port.replace_leaf(vm_id, &mut vm.pool.table_mut(table)[index], 0);
        // No translation is left: the pages can go.
        let mut freed = 0;
        vm.private_pages(ranges, |_, _, frame| {
            *frame = Frame::HOLE;
            freed += 1;
        });
        vm.resident -= freed;
        Ok(())
    }

    /// `VCPU_CTL_RAM_STATS`.
    pub fn ram_stats(&mut self, vm_id: u32) -> Result<HvRamStats, i32> {
        let vm = self.vm(vm_id)?;
        Ok(HvRamStats { configured_bytes: vm.mem.iter().flatten().map(|s| s.range.len).sum(), resident_bytes: vm.resident * PAGE })
    }

    /// `map_mem` in one step, for a caller nothing waits for.
    pub fn map_mem(&mut self, vm_id: u32, gpa: u64, len: u64, flags: u32) -> Result<u64, i32> {
        let ram = self.plan_map(vm_id, gpa, len, flags)?.back()?;
        self.map_new(ram)
    }

    /// Checks a `map_mem` call. `gpa` is 16 KiB-aligned; a `len` of 4 KiB pages that ends inside
    /// a 16 KiB page gives the guest the rest of that page as more zeroed RAM.
    pub fn plan_map(&mut self, vm_id: u32, gpa: u64, len: u64, flags: u32) -> Result<MapPlan<P>, i32> {
        let (port, bits) = self.available()?;
        let vm = self.vm(vm_id)?;
        if flags == 0 || flags & !VM_MEM_VALID_MASK != 0 {
            return Err(EINVAL);
        }
        if len == 0 || len > HV_MAX_MEM_SLOT_BYTES || len % 4096 != 0 || gpa % PAGE != 0 {
            return Err(EINVAL);
        }
        let len = len.checked_next_multiple_of(PAGE).ok_or(EINVAL)?;
        gpa.checked_add(len).filter(|&end| end <= 1 << bits).ok_or(EINVAL)?;
        let writable = flags & VM_MEM_WRITE != 0 && flags & VM_MEM_READONLY_ROM == 0;
        let demand = demand_ram(flags).map_err(|_| EINVAL)?;
        let range = RamRange { gpa, len, writable, demand };
        vm.free_slot(range)?;
        Ok(MapPlan { port, vm_id, range, exec: flags & VM_MEM_EXEC != 0 })
    }

    /// Makes the RAM the guest's. Returns the host view, 0 for demand RAM, which has none. The
    /// VM may have changed since the plan.
    pub fn map_new(&mut self, new: NewRam<P>) -> Result<u64, i32> {
        let NewRam { plan: MapPlan { vm_id, range, exec, .. }, backing, frames } = new;
        let vm = self.vm(vm_id)?;
        let index = vm.free_slot(range)?;
        let mut host_va = 0;
        if let Some(backing) = backing {
            let perm = if range.writable { S2Perm::ReadWrite } else { S2Perm::ReadOnly };
            // A failure here is the table reservation, before the first descriptor.
            vm.map(range.gpa, backing.ram, perm, exec)?;
            vm.resident += range.len / PAGE;
            host_va = backing.ram.host_va;
        }
        vm.mem[index] = Some(MemSlot { range, exec, frames });
        // The zeroes may be in the caches still.
        for slot in &mut vm.vcpus { slot.unclean = true; }
        Ok(host_va)
    }

    pub fn mem_read(&mut self, vm_id: u32, gpa: u64, dst: &mut [u8]) -> Result<(), i32> {
        let (port, _) = self.available()?;
        self.lookup(vm_id)?.walk_ram(gpa, dst.len(), |ram, at, n| match ram {
            Some((ram, offset)) => port.ram_read(ram, offset, &mut dst[at..at + n]),
            None => dst[at..at + n].fill(0),
        })
    }

    /// The port and how many new pages `mem_write` of `len` bytes needs for copies.
    pub fn plan_write(&mut self, vm_id: u32, gpa: u64, len: usize) -> Result<(P, usize), i32> {
        let (port, _) = self.available()?;
        Ok((port, self.vm(vm_id)?.missing_pages(gpa, len)?))
    }

    /// Writes all of `src` or, if part of the range has no RAM, nothing.
    pub fn mem_write(&mut self, vm_id: u32, gpa: u64, src: &[u8], pages: &mut NewPages<P>) -> Result<(), i32> {
        let (port, _) = self.available()?;
        let vm = self.vm(vm_id)?;
        vm.missing_pages(gpa, src.len())?;
        // Resolve every CoW before changing any bytes, even on allocation failure.
        let mut done = 0;
        while done < src.len() {
            let ipa = gpa + done as u64;
            vm.make_private(vm_id, ipa, pages)?;
            done += (PAGE - ipa % PAGE) as usize;
        }
        let uncached = vm.vcpus.iter().any(|slot| slot.uncached);
        vm.walk_ram(gpa, src.len(), |ram, at, n| {
            let Some((ram, offset)) = ram else { return };
            port.ram_write(ram, offset, &src[at..at + n]);
            if uncached { port.clean_ram(ram, offset, n as u64); }
        })
    }

    /// The vCPU starts in EL1h at PC 0 with its MMU off and `MPIDR_EL1` [`vcpu_mpidr`]`(vcpu_id)`.
    pub fn create_vcpu(&mut self, vm_id: u32, vcpu_id: u32) -> Result<(), i32> {
        let slot = self.vcpu(vm_id, vcpu_id)?;
        if slot.created {
            return Err(EEXIST);
        }
        slot.vcpu = Some(Box::new(Vcpu::new(vcpu_id)));
        slot.created = true;
        Ok(())
    }

    pub fn get_regs(&mut self, vm_id: u32, vcpu_id: u32) -> Result<VcpuRegs, i32> {
        let regs = &self.vcpu(vm_id, vcpu_id)?.idle()?.regs;
        let mut out = VcpuRegs { rip: regs.pc, rflags: regs.pstate, ..VcpuRegs::default() };
        for n in 0..16 {
            out.set_gpr(n, regs.x[n as usize]);
        }
        Ok(out)
    }

    pub fn set_regs(&mut self, vm_id: u32, vcpu_id: u32, regs: &VcpuRegs) -> Result<(), i32> {
        let slot = self.vcpu(vm_id, vcpu_id)?;
        let vcpu = slot.idle()?;
        if !guest_pstate(regs.rflags) {
            return Err(EINVAL);
        }
        for n in 0..16 {
            vcpu.regs.x[n as usize] = regs.get_gpr(n);
        }
        vcpu.regs.pc = regs.rip;
        vcpu.regs.pstate = regs.rflags;
        vcpu.pending = None;
        slot.unclean = true;
        Ok(())
    }

    pub fn get_regs_arm64(&mut self, vm_id: u32, vcpu_id: u32) -> Result<VcpuRegsArm64, i32> {
        Ok(self.vcpu(vm_id, vcpu_id)?.idle()?.regs)
    }

    /// Replaces the whole vCPU state; an exit still waiting for its completion is dropped.
    pub fn set_regs_arm64(&mut self, vm_id: u32, vcpu_id: u32, regs: &VcpuRegsArm64) -> Result<(), i32> {
        let slot = self.vcpu(vm_id, vcpu_id)?;
        let vcpu = slot.idle()?;
        // The FDT, PSCI and GIC all route by the affinity of this slot.
        if !guest_pstate(regs.pstate) || regs.mpidr_el1 != vcpu_mpidr(vcpu_id) {
            return Err(EINVAL);
        }
        vcpu.regs = *regs;
        vcpu.pending = None;
        slot.unclean = true;
        Ok(())
    }

    pub fn kick(&mut self, vm_id: u32, vcpu_id: u32) -> Result<(), i32> {
        let (port, _) = self.available()?;
        let slot = self.vcpu(vm_id, vcpu_id)?;
        if !slot.created {
            return Err(ENOENT);
        }
        slot.kicked = true;
        if slot.running() {
            port.kick(vm_id, vcpu_id);
        }
        Ok(())
    }

    /// Applies a completed access in `run` and takes the vCPU. Give it back with `finish_run`.
    pub fn start_run(&mut self, vm_id: u32, vcpu_id: u32, run: &mut VcpuRunState) -> Result<Run<P>, i32> {
        let (port, bits) = self.available()?;
        let icc_trap = self.icc_trap;
        let vm = self.vm(vm_id)?;
        let root = vm.tables.root_pa(&vm.pool);
        let vtcr = vtcr_el2_16k(bits, port.pa_bits()).map_err(|_| ENOSYS)?;
        let mut clean = Vec::new();
        let slot = vm.vcpus.get(vcpu_id as usize).ok_or(EINVAL)?;
        if slot.running() {
            return Err(EBUSY);
        }
        let uncached = slot.vcpu.as_ref().ok_or(ENOENT)?.regs.sctlr_el1 & SCTLR_MMU_AND_CACHES != SCTLR_MMU_AND_CACHES;
        if uncached && slot.unclean {
            for slot in vm.mem.iter().flatten() {
                // A concurrent CoW may replace a page while this run cleans it.
                let mut linear = false;
                for backing in slot.frames.iter().filter_map(|f| f.backing.as_ref()) {
                    if backing.ram.len > PAGE && core::mem::replace(&mut linear, true) { continue; }
                    clean.try_reserve(1).map_err(|_| ENOMEM)?;
                    clean.push(backing.clone());
                }
            }
        }
        let slot = &mut vm.vcpus[vcpu_id as usize];
        let mut vcpu = slot.vcpu.take().ok_or(ENOENT)?;
        vcpu.complete(run);
        slot.uncached = uncached;
        slot.unclean &= !uncached;
        Ok(Run {
            port,
            vm_id,
            vcpu_id,
            vcpu,
            kicked: core::mem::take(&mut slot.kicked),
            vttbr: root | u64::from(vm_id) << 48,
            vtcr,
            icc_trap,
            clean,
            ram: core::array::from_fn(|i| vm.mem[i].as_ref().map(|s| s.range)),
        })
    }

    pub fn finish_run(&mut self, run: Run<P>) {
        // `destroy` refuses while a vCPU is out, so the slot is still there.
        let Ok(slot) = self.vcpu(run.vm_id, run.vcpu_id) else { return };
        slot.vcpu = Some(run.vcpu);
        // A kick kept it out of the guest.
        slot.unclean |= !run.clean.is_empty();
    }

    /// Frees the VM. With a vCPU still in the guest, kicks it and returns `EBUSY`.
    pub fn destroy(&mut self, vm_id: u32) -> Result<(), i32> {
        let (port, _) = self.available()?;
        let vm = self.vm(vm_id)?;
        let mut busy = false;
        for (vcpu_id, slot) in vm.vcpus.iter_mut().enumerate() {
            if slot.running() {
                busy = true;
                slot.kicked = true;
                port.kick(vm_id, vcpu_id as u32);
            }
        }
        if busy {
            return Err(EBUSY);
        }
        // No translation may survive into frames that are about to be reused.
        port.flush_vmid(vm_id);
        self.vms[vm_id as usize - 1] = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;
    use core::cell::{Cell, RefCell};

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Shootdown(u32),
        Free(u64),
    }

    #[derive(Default)]
    struct Mock {
        ram: RefCell<BTreeMap<u64, Vec<u8>>>,
        next_pa: Cell<u64>,
        traps: RefCell<VecDeque<[u64; 4]>>,
        last_entry: Cell<Option<Entry>>,
        entries: Cell<usize>,
        cleaned: Cell<usize>,
        kicks: Cell<usize>,
        flushed: Cell<u32>,
        events: RefCell<Vec<Event>>,
        /// Entries that point to a table, each written right after a fence.
        tables: Cell<usize>,
        fenced: Cell<bool>,
        small_pa: bool,
        fail_alloc: Cell<bool>,
        /// Runs the guest's code instead of the scripted traps.
        silicon: Cell<Option<Silicon>>,
    }

    /// What a CPU does with a guest's `ICC_*_EL1` access.
    #[derive(Clone, Copy, PartialEq)]
    enum Silicon {
        Traps,
        Undefined,
        /// Undefined but for the priority mask, which it carries out.
        Native,
    }

    /// The few instructions of the probe guest, on `ram` from [`PROBE_GPA`].
    fn interpret(ram: &[u8], regs: &mut VcpuRegsArm64, silicon: Silicon) -> [u64; 4] {
        loop {
            let at = (regs.pc - PROBE_GPA) as usize;
            let word = u32::from_le_bytes(ram[at..at + 4].try_into().unwrap());
            let (rt, key, read) = (word as usize & 31, (word >> 5) as u16, word >> 21 & 1);
            regs.pc += 4;
            match word {
                w if w >> 22 == 0xd500_0000 >> 22 => match (key >> 7 & 15, key >> 3 & 15, key & 7) {
                    (5, 2, 0) if read == 1 => regs.x[rt] = regs.esr_el1,
                    (4, 0, 1) if read == 1 => regs.x[rt] = regs.elr_el1,
                    (4, 0, 1) => regs.elr_el1 = regs.x[rt],
                    (4, 6, 0) if silicon == Silicon::Native => {}
                    (crn, crm, op2) if silicon == Silicon::Traps => {
                        regs.pc -= 4;
                        return sysreg(read == 1, [3, 0, u64::from(crn), u64::from(crm), u64::from(op2)], rt as u64);
                    }
                    _ => {
                        (regs.elr_el1, regs.esr_el1, regs.spsr_el1) = (regs.pc - 4, 1 << 25, regs.pstate);
                        regs.pc = regs.vbar_el1 + 0x200;
                    }
                },
                w if w & 0xffe0_001f == 0xd280_0003 => regs.x[3] = u64::from(w >> 5 & 0xffff),
                0xaa03_0021 => regs.x[1] |= regs.x[3],
                0x9100_1084 => regs.x[4] += 4,
                0xd69f_03e0 => regs.pc = regs.elr_el1,
                w if w & 0xffe0_001f == 0xd400_0002 => return sync(0x16, u64::from(w >> 5 & 0xffff)),
                w => panic!("{w:#x} at {at:#x}"),
            }
        }
    }

    impl El2Port for &Mock {
        fn probe() -> Option<Self> { None }
        fn pa_bits(self) -> u8 { if self.small_pa { 36 } else { 40 } }
        fn table_pa(self, table: &Table) -> u64 { table as *const Table as u64 }
        fn alloc_ram(self, len: u64) -> Option<GuestRam> {
            if len > 1 << 30 || self.fail_alloc.get() {
                return None;
            }
            let pa = (1 << 32) + self.next_pa.get();
            self.next_pa.set(self.next_pa.get() + len.next_multiple_of(BLOCK));
            self.ram.borrow_mut().insert(pa, alloc::vec![0; len as usize]);
            Some(GuestRam { pa, host_va: VA_HHDM_BASE + pa, len })
        }
        fn free_ram(self, ram: GuestRam) {
            self.ram.borrow_mut().remove(&ram.pa).expect("freed once");
            self.events.borrow_mut().push(Event::Free(ram.pa));
        }
        fn ram_read(self, ram: &GuestRam, offset: u64, dst: &mut [u8]) {
            dst.copy_from_slice(&self.ram.borrow()[&ram.pa][offset as usize..][..dst.len()]);
        }
        fn ram_write(self, ram: &GuestRam, offset: u64, src: &[u8]) {
            self.ram.borrow_mut().get_mut(&ram.pa).unwrap()[offset as usize..][..src.len()].copy_from_slice(src);
        }
        fn copy_ram(self, dst: &GuestRam, at: u64, src: &GuestRam, offset: u64, len: u64) {
            let mut copy = alloc::vec![0; len as usize];
            self.ram_read(src, offset, &mut copy);
            self.ram_write(dst, at, &copy);
        }
        fn fence_tables(self) { self.fenced.set(true); }
        fn write_desc(self, entry: &mut u64, desc: u64) {
            let fenced = self.fenced.take();
            // Only a leaf has an access flag.
            if desc & 1 != 0 && desc & 1 << 10 == 0 {
                assert!(fenced && *entry == 0);
                self.tables.set(self.tables.get() + 1);
            }
            *entry = desc;
        }
        fn replace_leaf(self, vmid: u32, leaf: &mut u64, desc: u64) {
            if desc == 0 {
                assert_eq!(S2Perm::from_bits((*leaf >> 6) as u8), S2Perm::ReadWrite);
            } else if *leaf != 0 {
                assert_eq!(S2Perm::from_bits((*leaf >> 6) as u8), S2Perm::ReadOnly);
            }
            *leaf = 0;
            self.events.borrow_mut().push(Event::Shootdown(vmid));
            self.flushed.set(vmid);
            *leaf = desc;
        }
        fn clean_ram(self, ram: &GuestRam, offset: u64, len: u64) {
            assert!(offset + len <= self.ram.borrow()[&ram.pa].len() as u64);
            self.cleaned.set(self.cleaned.get() + 1);
        }
        /// Every field of every ID register reads as 0xf.
        fn id_reg(self, _: u16) -> u64 { u64::MAX }
        fn enter(self, regs: &mut VcpuRegsArm64, entry: &Entry) -> [u64; 4] {
            self.entries.set(self.entries.get() + 1);
            self.last_entry.set(Some(*entry));
            if let Some(silicon) = self.silicon.get() {
                // Every other entry meets a host interrupt first.
                if self.entries.get() % 2 == 1 { return [VECTOR_IRQ, 0, 0, 0]; }
                return interpret(self.ram.borrow().values().next().unwrap(), regs, silicon);
            }
            self.traps.borrow_mut().pop_front().expect("a scripted trap")
        }
        fn kick(self, _: u32, _: u32) { self.kicks.set(self.kicks.get() + 1); }
        fn flush_vmid(self, vmid: u32) {
            self.events.borrow_mut().push(Event::Shootdown(vmid));
            self.flushed.set(vmid);
        }
    }

    const RWX: u32 = VM_MEM_READ | VM_MEM_WRITE | VM_MEM_EXEC;

    fn sync(ec: u64, iss: u64) -> [u64; 4] {
        [VECTOR_SYNC, (ec << 26) | (1 << 25) | iss, 0, 0]
    }

    /// `MRS`/`MSR` of `S<op0>_<op1>_C<crn>_C<crm>_<op2>` with `Xrt`.
    fn sysreg(read: bool, [op0, op1, crn, crm, op2]: [u64; 5], rt: u64) -> [u64; 4] {
        sync(0x18, (op0 << 20) | (op2 << 17) | (op1 << 14) | (crn << 10) | (rt << 5) | (crm << 1) | u64::from(read))
    }

    /// A data abort at IPA `0x900_0004`: `sas` is log2 of the width.
    fn abort(write: bool, sas: u64, srt: u64, flags: u64, dfsc: u64) -> [u64; 4] {
        let iss = (1 << 24) | (sas << 22) | (srt << 16) | flags | (u64::from(write) << 6) | dfsc;
        [VECTOR_SYNC, (0x24 << 26) | iss, 0xffff_0000_0000_0004, (0x900_0000u64 >> 12) << 4]
    }

    /// As the PAL does it.
    fn write(hv: &mut Hypervisor<&Mock>, vm_id: u32, gpa: u64, src: &[u8]) -> Result<(), i32> {
        let (port, pages) = hv.plan_write(vm_id, gpa, src.len())?;
        hv.mem_write(vm_id, gpa, src, &mut NewPages::new(port, pages)?)
    }

    fn step<'a>(hv: &mut Hypervisor<&'a Mock>, run: &mut VcpuRunState) -> u32 {
        let mut cpu = hv.start_run(1, 0, run).unwrap();
        cpu.enter(run, |ipa, page| hv.cow(1, ipa, page)).unwrap();
        hv.finish_run(cpu);
        run.exit_reason
    }

    /// A VM with vCPU 0, its MMU and caches on so runs clean nothing.
    fn booted(mock: &Mock) -> Hypervisor<&Mock> {
        let mut hv = Hypervisor::new(Some(mock));
        hv.create(0).unwrap();
        hv.create_vcpu(1, 0).unwrap();
        let mut regs = hv.get_regs_arm64(1, 0).unwrap();
        regs.sctlr_el1 |= SCTLR_MMU_AND_CACHES;
        hv.set_regs_arm64(1, 0, &regs).unwrap();
        hv
    }

    #[test]
    fn only_aarch64_threads_at_the_current_kernel_level_use_sp_el0() {
        for el in [0, 4, 8, 12] {
            for mode in 0..32 {
                assert_eq!(kernel_thread_mode(0xf000_03c0 | mode, el), mode == el && (el == 4 || el == 8));
            }
        }
        assert!(!guest_pstate(8));
    }

    #[test]
    fn freeze_requires_quiescence_and_consumes_only_the_vm() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        assert_eq!(hv.clone_vm(1), Err(ENOENT));
        assert_eq!(hv.template_drop(1), Err(ENOENT));
        let cpu = hv.start_run(1, 0, &mut VcpuRunState::default()).unwrap();
        assert_eq!(hv.freeze(1), Err(EBUSY));
        hv.finish_run(cpu);
        assert_eq!(hv.freeze(1), Ok(1));
        assert_eq!(mock.flushed.get(), 1);
        assert_eq!(hv.freeze(1), Err(ENOENT));
        assert_eq!(hv.create_vcpu(1, 0), Err(ENOENT));
        assert_eq!(hv.map_mem(1, 0, PAGE, RWX), Err(ENOENT));
        assert_eq!(write(&mut hv, 1, 0, &[1]), Err(ENOENT));
        assert_eq!(hv.destroy(1), Err(ENOENT));
        let clone = hv.clone_vm(1).unwrap();
        assert_eq!(hv.get_regs(clone, 0), Err(ENOENT));
        hv.create_vcpu(clone, 0).unwrap();
        hv.template_drop(1).unwrap();
        assert_eq!(hv.template_drop(1), Err(ENOENT));
        assert_eq!(hv.clone_vm(1), Err(ENOENT));
        assert_eq!(hv.create(0), Ok(1));
        hv.destroy(clone).unwrap();
    }

    #[test]
    fn pending_secondary_exit_must_finish_before_a_register_snapshot() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        hv.create_vcpu(1, 17).unwrap();
        let mut run = VcpuRunState::default();
        mock.traps.borrow_mut().push_back(abort(false, 2, 7, 0, 7));
        let mut cpu = hv.start_run(1, 17, &mut run).unwrap();
        cpu.enter(&mut run, |_, _| panic!("unexpected CoW")).unwrap();
        hv.finish_run(cpu);
        assert_eq!(run.exit_reason, VcpuExitReason::MmioRead as u32);
        assert_eq!(hv.freeze(1), Err(EBUSY));
        // A kick drains this load without executing a second guest instruction.
        hv.kick(1, 17).unwrap();
        run.complete_pending = 1;
        run.data = 0x1234_5678;
        let mut cpu = hv.start_run(1, 17, &mut run).unwrap();
        cpu.enter(&mut run, |_, _| panic!("unexpected CoW")).unwrap();
        hv.finish_run(cpu);
        assert_eq!((run.complete_pending, run.exit_reason, mock.entries.get()), (0, VcpuExitReason::Interrupted as u32, 1));
        let saved = hv.get_regs_arm64(1, 17).unwrap();
        assert_eq!((saved.pc, saved.x[7]), (4, 0x1234_5678));
        assert_eq!(hv.get_regs_arm64(1, 0).unwrap().x[7], 0);
        hv.freeze(1).unwrap();
        hv.template_drop(1).unwrap();
    }

    #[test]
    fn smp_clones_preserve_timer_and_simd_state_and_share_one_private_leaf_per_vm() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        hv.create_vcpu(1, 17).unwrap();
        let base = 0x900_0000;
        hv.map_mem(1, base, 2 * PAGE, RWX).unwrap();
        write(&mut hv, 1, base + 4, b"old").unwrap();
        let ids = [0, 17];
        let saved = ids.map(|id| {
            let mut r = hv.get_regs_arm64(1, id).unwrap();
            r.sctlr_el1 |= SCTLR_MMU_AND_CACHES;
            r.pc = base + PAGE + 4 * u64::from(id);
            r.x[30] = r.pc + 4;
            r.cntkctl_el1 = 2;
            r.cntv_ctl_el0 = if id == 0 { 1 } else { CNTV_FIRING };
            r.cntv_cval_el0 = 0x1234_0000 + u64::from(id);
            r.q[31] = [r.x[30], r.cntv_cval_el0];
            r.fpcr = 0x0300_0000;
            r.fpsr = 8;
            hv.set_regs_arm64(1, id, &r).unwrap();
            hv.get_regs_arm64(1, id).unwrap()
        });
        hv.freeze(1).unwrap();
        let a = hv.clone_vm(1).unwrap();
        let b = hv.clone_vm(1).unwrap();
        for vm in [a, b] {
            for (i, id) in ids.into_iter().enumerate() {
                hv.create_vcpu(vm, id).unwrap();
                assert_eq!(hv.set_regs_arm64(vm, id, &saved[1 - i]), Err(EINVAL));
                hv.set_regs_arm64(vm, id, &saved[i]).unwrap();
                assert_eq!(hv.get_regs_arm64(vm, id), Ok(saved[i]));
            }
        }
        // Both vCPUs entered with the read-only leaf. Resolving their two
        // write faults must not lose the first writer's bytes.
        let mut run = VcpuRunState::default();
        let mut first = hv.start_run(a, 0, &mut run).unwrap();
        let mut second = hv.start_run(a, 17, &mut run).unwrap();
        let fault = abort(true, 2, 0, 0, 0xf);
        mock.traps.borrow_mut().extend([fault, [VECTOR_IRQ, 0, 0, 0], fault, [VECTOR_FIQ, 0, 0, 0]]);
        first.enter(&mut run, |ipa, page| hv.cow(a, ipa, page)).unwrap();
        assert_eq!(run.exit_reason, VcpuExitReason::Interrupted as u32);
        write(&mut hv, a, base + 4, b"new").unwrap();
        second.enter(&mut run, |ipa, page| hv.cow(a, ipa, page)).unwrap();
        assert_eq!((run.exit_reason, run.data_hi), (VcpuExitReason::VtimerActivated as u32, saved[1].cntv_cval_el0));
        hv.finish_run(second);
        hv.finish_run(first);
        assert_eq!(mock.ram.borrow().len(), 2);
        let mut buf = [0; 3];
        for (vm, data) in [(a, b"new"), (b, b"old"), (1, b"old")] {
            hv.mem_read(vm, base + 4, &mut buf).unwrap();
            assert_eq!(&buf, data);
        }
        hv.template_drop(1).unwrap();
        hv.destroy(a).unwrap();
        hv.destroy(b).unwrap();
        assert!(mock.ram.borrow().is_empty());
    }

    #[test]
    fn shared_frames_require_exclusive_owned_ram_and_reject_overlaps() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        assert_ne!(hv.caps().features & HV_FEAT_SHARED_FRAME, 0);
        hv.create(0).unwrap();
        mock.fail_alloc.set(true);
        assert_eq!(hv.alloc_frame(1), Err(ENOMEM));
        mock.fail_alloc.set(false);
        for offset in [4096, (1 << 40) - (1 << 32)] {
            mock.next_pa.set(offset);
            assert_eq!(hv.alloc_frame(1), Err(EINVAL));
            assert!(mock.ram.borrow().is_empty());
        }
        mock.next_pa.set(0);
        hv.map_mem(1, 0, PAGE, RWX).unwrap();
        let a = HvSharedFrame { ipa: BLOCK, ..hv.alloc_frame(1).unwrap() };
        let b = HvSharedFrame { ipa: BLOCK, ..hv.alloc_frame(1).unwrap() };
        assert_eq!(hv.freeze(1), Err(EBUSY));
        assert_eq!(hv.import_frame(2, a), Err(ENOENT));
        assert_eq!(hv.free_frame(2, a), Err(ENOENT));
        for bad in [
            HvSharedFrame { ipa: BLOCK + 4096, ..a }, HvSharedFrame { ipa: 1 << 40, ..a },
            HvSharedFrame { len: 4096, ..a }, HvSharedFrame { host_va: a.host_va + 4096, ..a },
            HvSharedFrame { pa: b.pa, ..a }, HvSharedFrame { pa: 0, ..a }, HvSharedFrame { token: b.token, ..a },
        ] {
            assert_eq!(hv.import_frame(1, bad), Err(EINVAL));
        }
        assert_eq!(hv.import_frame(1, HvSharedFrame { ipa: 0, ..a }), Err(EEXIST));
        hv.import_frame(1, a).unwrap();
        assert_eq!(hv.import_frame(1, b), Err(EEXIST));
        assert_eq!(hv.import_frame(1, HvSharedFrame { ipa: 2 * BLOCK, ..a }), Err(EBUSY));
        assert_eq!(hv.map_mem(1, BLOCK - PAGE, PAGE * 2, RWX), Err(EEXIST));
        assert_eq!(hv.free_frame(1, a), Err(EBUSY));
        assert_eq!(write(&mut hv, 1, BLOCK, &[0]), Err(ENOENT));
        let vm = hv.vm(1).unwrap();
        let leaf = vm.tables.translate(&vm.pool, BLOCK + 7).unwrap();
        assert_eq!((leaf.pa, leaf.attr, leaf.perm, leaf.exec), (a.pa + 7, S2MemAttr::NormalWb, S2Perm::ReadWrite, false));
        hv.revoke_frames(1, BLOCK, PAGE).unwrap();
        hv.free_frame(1, a).unwrap();
        hv.free_frame(1, b).unwrap();
        assert_eq!(hv.free_frame(1, a), Err(ENOENT));
        hv.freeze(1).unwrap();
        hv.template_drop(1).unwrap();
        assert!(mock.ram.borrow().is_empty());
    }

    #[test]
    fn revoke_is_all_or_nothing_and_broadcasts_before_unpin() {
        use Event::{Free, Shootdown};
        let mock = Mock::default();
        let mut hv = booted(&mock);
        let a = HvSharedFrame { ipa: BLOCK - PAGE, ..hv.alloc_frame(1).unwrap() };
        let b = HvSharedFrame { ipa: BLOCK, ..hv.alloc_frame(1).unwrap() };
        hv.import_frame(1, a).unwrap();
        hv.import_frame(1, b).unwrap();
        let cpu = hv.start_run(1, 0, &mut VcpuRunState::default()).unwrap();
        for (start, len) in [(4096, PAGE), (a.ipa, 0), (a.ipa, 4096), (0u64.wrapping_sub(PAGE), PAGE)] {
            assert_eq!(hv.revoke_frames(1, start, len), Err(EINVAL));
        }
        assert_eq!(hv.revoke_frames(1, a.ipa, 3 * PAGE), Err(ENOENT));
        let vm = hv.vm(1).unwrap();
        for frame in [a, b] { assert_eq!(vm.tables.translate(&vm.pool, frame.ipa).unwrap().pa, frame.pa); }
        assert!(mock.events.borrow().is_empty());
        hv.revoke_frames(1, a.ipa, 2 * PAGE).unwrap();
        let vm = hv.vm(1).unwrap();
        for frame in [a, b] { assert!(vm.tables.translate(&vm.pool, frame.ipa).is_none()); }
        assert_eq!(hv.revoke_frames(1, a.ipa, PAGE), Err(ENOENT));
        hv.free_frame(1, a).unwrap();
        assert_eq!(&*mock.events.borrow(), &[Shootdown(1), Free(a.pa)]);
        hv.finish_run(cpu);
        hv.import_frame(1, b).unwrap();
        hv.destroy(1).unwrap();
        assert_eq!(&*mock.events.borrow(), &[Shootdown(1), Free(a.pa), Shootdown(1), Free(b.pa)]);
        mock.next_pa.set(b.pa - (1 << 32));
        assert_eq!(hv.create(0), Ok(1));
        let next = hv.alloc_frame(1).unwrap();
        assert_eq!(next.pa, b.pa);
        assert_ne!(next.token, b.token);
        assert_eq!(hv.import_frame(1, b), Err(ENOENT));
        hv.free_frame(1, next).unwrap();
        assert!(mock.ram.borrow().is_empty());
    }

    #[test]
    fn block_snapshot_splits_and_host_writes_isolate_each_page_across_generations() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        let pa = hv.map_mem(1, 0, BLOCK, RWX).unwrap() - VA_HHDM_BASE;
        hv.map_mem(1, BLOCK, PAGE, VM_MEM_READ | VM_MEM_READONLY_ROM).unwrap();
        write(&mut hv, 1, PAGE - 1, b"ab").unwrap();
        hv.freeze(1).unwrap();
        let a = hv.clone_vm(1).unwrap();
        let b = hv.clone_vm(1).unwrap();
        let leaf = |hv: &Hypervisor<&Mock>, id: u32, at| {
            let vm = hv.vms[id as usize - 1].as_ref().unwrap();
            vm.tables.translate(&vm.pool, at).unwrap()
        };
        for id in [1, a, b] {
            let page = leaf(&hv, id, PAGE);
            assert_eq!((page.pa, page.is_block_32m, page.perm, page.exec), (pa + PAGE, false, S2Perm::ReadOnly, true));
        }
        assert_eq!(mock.ram.borrow().len(), 2);
        write(&mut hv, a, PAGE - 1, b"cd").unwrap();
        assert_eq!(mock.ram.borrow().len(), 4);
        assert_eq!(leaf(&hv, a, 0).perm, S2Perm::ReadWrite);
        assert_ne!(leaf(&hv, a, PAGE).pa, pa + PAGE);
        assert_eq!(leaf(&hv, a, PAGE * 2).pa, pa + PAGE * 2);
        write(&mut hv, a, BLOCK, &[55]).unwrap();
        let rom = leaf(&hv, a, BLOCK);
        assert_eq!((rom.perm, rom.exec), (S2Perm::ReadOnly, false));
        assert_ne!(rom.pa, leaf(&hv, b, BLOCK).pa);
        let mut buf = [0; 2];
        for id in [1, b] {
            hv.mem_read(id, PAGE - 1, &mut buf).unwrap();
            assert_eq!(&buf, b"ab");
        }
        hv.freeze(a).unwrap();
        let nested = hv.clone_vm(a).unwrap();
        hv.template_drop(a).unwrap();
        hv.template_drop(1).unwrap();
        hv.destroy(b).unwrap();
        assert_eq!(mock.ram.borrow().len(), 4);
        hv.mem_read(nested, PAGE - 1, &mut buf).unwrap();
        assert_eq!(&buf, b"cd");
        write(&mut hv, nested, PAGE, b"x").unwrap();
        assert_eq!(mock.ram.borrow().len(), 4);
        hv.destroy(nested).unwrap();
        assert!(mock.ram.borrow().is_empty());
    }

    #[test]
    fn demand_ram_takes_a_page_per_write_and_none_per_host_read() {
        const DEMAND: u32 = RWX | VM_MEM_DEMAND;
        let mock = Mock::default();
        let mut hv = booted(&mock);
        assert_ne!(hv.caps().features & HV_FEAT_DEMAND_RAM, 0);
        for bad in [VM_MEM_READ, VM_MEM_READ | VM_MEM_WRITE | VM_MEM_READONLY_ROM] {
            assert_eq!(hv.map_mem(1, 0, PAGE, bad | VM_MEM_DEMAND), Err(EINVAL));
        }
        let base = 0x900_0000;
        let len = 2 * BLOCK;
        assert_eq!(hv.map_mem(1, base, len, DEMAND), Ok(0));
        let mut buf = [9; 5];
        hv.mem_read(1, base + PAGE - 2, &mut buf).unwrap();
        assert_eq!((buf, mock.ram.borrow().len()), ([0; 5], 0));
        assert_eq!(hv.ram_stats(1), Ok(HvRamStats { configured_bytes: len, resident_bytes: 0 }));

        // A write over a page boundary takes two pages, or changes nothing.
        mock.fail_alloc.set(true);
        assert_eq!(write(&mut hv, 1, base + 3 * PAGE - 1, b"ab"), Err(ENOMEM));
        mock.fail_alloc.set(false);
        write(&mut hv, 1, base + 3 * PAGE - 1, b"ab").unwrap();
        write(&mut hv, 1, base + 3 * PAGE, b"b").unwrap();
        assert_eq!((mock.ram.borrow().len(), hv.ram_stats(1).unwrap().resident_bytes), (2, 2 * PAGE));

        // The guest's load, store, table walk, cache maintenance and fetch each fill a hole and
        // run again. Without memory the run fails and the guest stays on its instruction.
        let mut run = VcpuRunState::default();
        let at = |mut trap: [u64; 4], page: u64| { trap[3] = ((base + page * PAGE) >> 12) << 4; trap };
        mock.fail_alloc.set(true);
        mock.traps.borrow_mut().push_back(at(abort(true, 2, 0, 0, 7), 8));
        let mut cpu = hv.start_run(1, 0, &mut run).unwrap();
        assert_eq!(cpu.enter(&mut run, |ipa, page| hv.cow(1, ipa, page)), Err(ENOMEM));
        hv.finish_run(cpu);
        assert_eq!((hv.get_regs(1, 0).unwrap().rip, mock.ram.borrow().len()), (0, 2));
        mock.fail_alloc.set(false);
        let s1ptw = abort(false, 2, 0, 1 << 7, 6);
        let cache = abort(true, 2, 0, 1 << 8, 7);
        mock.traps.borrow_mut().extend([at(abort(false, 2, 0, 0, 7), 4), at(abort(true, 2, 0, 0, 7), 5), at(s1ptw, 6), at(cache, 7),
            at(sync(0x20, 5), 2048), at(abort(true, 2, 0, 0, 7), 5), [VECTOR_IRQ, 0, 0, 0]]);
        assert_eq!(step(&mut hv, &mut run), VcpuExitReason::Interrupted as u32);
        assert_eq!((mock.ram.borrow().len(), hv.ram_stats(1).unwrap().resident_bytes), (7, 7 * PAGE));
        let vm = hv.vm(1).unwrap();
        let leaf = vm.tables.translate(&vm.pool, base + 5 * PAGE).unwrap();
        assert_eq!((leaf.perm, leaf.exec), (S2Perm::ReadWrite, true));
        assert!(vm.tables.translate(&vm.pool, base + 8 * PAGE).is_none());
        hv.destroy(1).unwrap();
        assert!(mock.ram.borrow().is_empty());
    }

    #[test]
    fn tables_reach_a_running_guest_after_a_fence_and_discard_adds_none() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        let far = 1 << 36;
        hv.map_mem(1, far - BLOCK, 3 * BLOCK, RWX | VM_MEM_DEMAND).unwrap();
        let cpu = hv.start_run(1, 0, &mut VcpuRunState::default()).unwrap();
        // The mock refuses a table that no fence precedes. Nothing else may write one.
        let tables = |hv: &mut Hypervisor<_>| {
            let vm = hv.vm(1).unwrap();
            assert_eq!(vm.pool.used, 1 + mock.tables.get());
            mock.tables.get()
        };
        let before = tables(&mut hv);
        write(&mut hv, 1, far, b"a").unwrap();
        assert_eq!(tables(&mut hv), before + 2);
        write(&mut hv, 1, far + PAGE, b"b").unwrap();
        assert_eq!(tables(&mut hv), before + 2);
        write(&mut hv, 1, far - PAGE, b"c").unwrap();
        let after = tables(&mut hv);
        assert!(after > before + 2);
        // The last block never had a table and gets none.
        hv.discard(1, &[HvMemRange { gpa: far - BLOCK, len: 3 * BLOCK }]).unwrap();
        assert_eq!((tables(&mut hv), hv.ram_stats(1).unwrap().resident_bytes), (after, 0));
        hv.finish_run(cpu);
        hv.destroy(1).unwrap();
        assert!(mock.ram.borrow().is_empty());
    }

    #[test]
    fn demand_holes_survive_snapshots_and_discard_spares_template_pages() {
        const DEMAND: u32 = RWX | VM_MEM_DEMAND;
        let mock = Mock::default();
        let mut hv = booted(&mock);
        let range = |gpa, len| HvMemRange { gpa, len };
        // Two demand slots side by side, eager RAM behind them.
        hv.map_mem(1, 0, BLOCK, DEMAND).unwrap();
        hv.map_mem(1, BLOCK, BLOCK, DEMAND).unwrap();
        hv.map_mem(1, 2 * BLOCK, PAGE, RWX).unwrap();
        write(&mut hv, 1, 0, b"old").unwrap();
        hv.freeze(1).unwrap();
        assert_eq!(hv.discard(1, &[range(0, PAGE)]), Err(ENOENT));
        assert_eq!(hv.ram_stats(1), Err(ENOENT));
        let id = hv.clone_vm(1).unwrap();
        assert_eq!(hv.ram_stats(id), Ok(HvRamStats { configured_bytes: 2 * BLOCK + PAGE, resident_bytes: 0 }));
        assert_eq!(mock.ram.borrow().len(), 2);
        let mut buf = [9; 3];
        hv.mem_read(id, BLOCK - 1, &mut buf).unwrap();
        assert_eq!((buf, mock.ram.borrow().len()), ([0; 3], 2));

        write(&mut hv, id, PAGE, b"new").unwrap();
        write(&mut hv, id, BLOCK - 1, b"new").unwrap();
        write(&mut hv, id, 2 * BLOCK, b"new").unwrap();
        assert_eq!(hv.ram_stats(id).unwrap().resident_bytes, 4 * PAGE);
        mock.events.borrow_mut().clear();
        for bad in [range(0, 0), range(4096, PAGE), range(0, 4096), range(2 * BLOCK, PAGE), range(BLOCK, BLOCK + PAGE),
            range(4 * BLOCK, PAGE), range(u64::MAX - PAGE + 1, PAGE), range(0, u64::MAX - PAGE + 1)] {
            assert_eq!(hv.discard(id, &[range(0, BLOCK), bad]), Err(EINVAL));
        }
        // Nothing of the VM's own: no shootdown.
        hv.discard(id, &[range(0, PAGE), range(2 * PAGE, PAGE)]).unwrap();
        assert!(mock.events.borrow().is_empty());
        let vcpu = hv.create_vcpu(id, 0).map(|()| hv.start_run(id, 0, &mut VcpuRunState::default()).unwrap()).unwrap();
        hv.discard(id, &[range(0, 2 * BLOCK), range(PAGE, PAGE)]).unwrap();
        // The entry cleaning RAM for an uncached guest still holds the pages it found.
        assert!(matches!(mock.events.borrow()[..], [Event::Shootdown(vm)] if vm == id));
        hv.finish_run(vcpu);
        assert!(matches!(mock.events.borrow()[..], [_, Event::Free(_), Event::Free(_), Event::Free(_)]));
        assert_eq!((hv.ram_stats(id).unwrap().resident_bytes, mock.ram.borrow().len()), (PAGE, 3));
        for (gpa, want) in [(0, b"old"), (PAGE, &[0; 3]), (BLOCK - 1, &[0; 3]), (2 * BLOCK, b"new")] {
            hv.mem_read(id, gpa, &mut buf).unwrap();
            assert_eq!(&buf, want);
        }
        // A discarded page can be written again, and a second snapshot keeps the holes.
        write(&mut hv, id, PAGE, b"x").unwrap();
        hv.freeze(id).unwrap();
        let next = hv.clone_vm(id).unwrap();
        assert_eq!(mock.ram.borrow().len(), 4);
        hv.template_drop(1).unwrap();
        hv.template_drop(id).unwrap();
        hv.mem_read(next, PAGE, &mut buf).unwrap();
        assert_eq!(&buf, b"x\0\0");
        hv.destroy(next).unwrap();
        assert!(mock.ram.borrow().is_empty());
    }

    #[test]
    fn permission_fault_retries_the_same_store_without_an_mmio_exit() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        let base = 0x900_0000;
        hv.map_mem(1, base, 2 * PAGE, RWX).unwrap();
        write(&mut hv, 1, base + 4, b"old").unwrap();
        hv.freeze(1).unwrap();
        let id = hv.clone_vm(1).unwrap();
        hv.create_vcpu(id, 0).unwrap();
        let mut run = VcpuRunState::default();
        let mut fault = abort(true, 2, 0, 0, 0xf);
        fault[1] &= !(1 << 24); // ISV is optional for CoW.
        let mut unknown = fault;
        unknown[3] = HPFAR_UNKNOWN;
        for trap in [unknown, abort(false, 2, 0, 0, 0xf), abort(true, 2, 0, 1 << 8, 0xf)] {
            mock.traps.borrow_mut().push_back(trap);
            let mut cpu = hv.start_run(id, 0, &mut run).unwrap();
            cpu.enter(&mut run, |_, _| panic!("unexpected CoW")).unwrap();
            hv.finish_run(cpu);
            assert_eq!(run.exit_reason, VcpuExitReason::InternalError as u32);
        }
        mock.fail_alloc.set(true);
        assert_eq!(write(&mut hv, id, base, b"x"), Err(ENOMEM));
        mock.traps.borrow_mut().push_back(fault);
        let mut cpu = hv.start_run(id, 0, &mut run).unwrap();
        assert_eq!(cpu.enter(&mut run, |ipa, page| hv.cow(id, ipa, page)), Err(ENOMEM));
        hv.finish_run(cpu);
        mock.fail_alloc.set(false);
        assert_eq!(mock.ram.borrow().len(), 1);
        // A second vCPU may have seen the same stale leaf, or the break-before-make gap.
        mock.traps.borrow_mut().extend([fault, fault, abort(true, 2, 0, 0, 7), [VECTOR_IRQ, 0, 0, 0]]);
        let mut cpu = hv.start_run(id, 0, &mut run).unwrap();
        cpu.enter(&mut run, |ipa, page| hv.cow(id, ipa, page)).unwrap();
        hv.finish_run(cpu);
        assert_eq!((run.exit_reason, hv.get_regs(id, 0).unwrap().rip), (VcpuExitReason::Interrupted as u32, 0));
        assert_eq!((mock.flushed.get(), mock.ram.borrow().len()), (id, 2));
        let vm = hv.vm(id).unwrap();
        let page = vm.tables.translate(&vm.pool, base).unwrap();
        assert_eq!((page.perm, page.exec), (S2Perm::ReadWrite, true));
        assert_eq!(vm.tables.translate(&vm.pool, base + PAGE).unwrap().perm, S2Perm::ReadOnly);
        assert_eq!(&mock.ram.borrow()[&page.pa][4..7], b"old");
        mock.ram.borrow_mut().get_mut(&page.pa).unwrap()[4..7].copy_from_slice(b"new");
        let mut buf = [0; 3];
        hv.mem_read(1, base + 4, &mut buf).unwrap();
        assert_eq!(&buf, b"old");
        hv.mem_read(id, base + 4, &mut buf).unwrap();
        assert_eq!(&buf, b"new");
        hv.destroy(id).unwrap();
        assert_eq!(mock.ram.borrow().len(), 1);
        hv.template_drop(1).unwrap();
        assert!(mock.ram.borrow().is_empty());
    }

    #[test]
    fn without_el2_every_call_is_enosys() {
        let mut hv = Hypervisor::<NoEl2>::new(None);
        hv.probe();
        let caps = hv.caps();
        assert_eq!((caps.abi_version, caps.backend, caps.max_vcpus), (HV_ABI_VERSION, HvBackendKind::None as u32, 0));
        assert_eq!(hv.create(0), Err(ENOSYS));
        assert_eq!(hv.map_mem(1, 0, PAGE, RWX), Err(ENOSYS));
        assert_eq!(hv.create_vcpu(1, 0), Err(ENOSYS));
        assert_eq!(hv.get_regs_arm64(1, 0), Err(ENOSYS));
        assert_eq!(hv.start_run(1, 0, &mut VcpuRunState::default()).err(), Some(ENOSYS));
        assert_eq!(hv.destroy(1), Err(ENOSYS));
        assert_eq!(hv.freeze(1), Err(ENOSYS));
        assert_eq!(hv.clone_vm(1), Err(ENOSYS));
        assert_eq!(hv.template_drop(1), Err(ENOSYS));
        let mock = Mock { small_pa: true, ..Mock::default() };
        assert_eq!(Hypervisor::new(Some(&mock)).create(0), Err(ENOSYS));
    }

    #[test]
    fn maps_guest_ram_in_blocks_and_pages_and_frees_it() {
        let mock = Mock::default();
        let mut hv = Hypervisor::new(Some(&mock));
        hv.probe();
        assert_eq!(hv.caps().backend, HvBackendKind::Arm64El2 as u32);
        assert_eq!(hv.create(0), Ok(1));

        // Two blocks, then a page tail; a second slot that cannot use blocks.
        let len = 2 * BLOCK + 3 * PAGE;
        let va = hv.map_mem(1, BLOCK, len, RWX).unwrap();
        let rom = 8 * BLOCK + PAGE;
        hv.map_mem(1, rom, BLOCK, VM_MEM_READ | VM_MEM_READONLY_ROM).unwrap();
        // 12 KiB rounds up to one 16 KiB page.
        hv.map_mem(1, 1 << 36, 3 * 4096, VM_MEM_READ | VM_MEM_WRITE).unwrap();
        let vm = hv.vms[0].as_ref().unwrap();
        let at = |ipa| vm.tables.translate(&vm.pool, ipa);
        let first = at(BLOCK + 0x123).unwrap();
        assert_eq!((first.pa, first.is_block_32m, first.perm, first.exec), (va - VA_HHDM_BASE + 0x123, true, S2Perm::ReadWrite, true));
        let tail = at(BLOCK + len - 1).unwrap();
        assert_eq!((tail.pa, tail.is_block_32m), (va - VA_HHDM_BASE + len - 1, false));
        assert!(at(BLOCK - 1).is_none() && at(BLOCK + len).is_none());
        let read_only = at(rom + BLOCK - 1).unwrap();
        assert_eq!((read_only.perm, read_only.exec, read_only.is_block_32m), (S2Perm::ReadOnly, false, false));
        assert!(at(rom + BLOCK).is_none() && at((1 << 36) + PAGE - 1).is_some());

        assert_eq!(hv.map_mem(1, BLOCK + len - PAGE, PAGE, RWX), Err(EEXIST));
        assert_eq!(hv.map_mem(1, 4096, PAGE, RWX), Err(EINVAL));
        assert_eq!(hv.map_mem(1, 0, 100, RWX), Err(EINVAL));
        assert_eq!(hv.map_mem(1, 0, PAGE, 1 << 7), Err(EINVAL));
        assert_eq!(hv.map_mem(1, (1 << 40) - PAGE, 2 * PAGE, RWX), Err(EINVAL));
        assert_eq!(hv.map_mem(1, 1 << 38, 2 << 30, RWX), Err(ENOMEM));
        assert_eq!(hv.map_mem(2, 0, PAGE, RWX), Err(ENOENT));

        write(&mut hv, 1, BLOCK + 4094, &[1, 2, 3, 4]).unwrap();
        let mut got = [0; 4];
        hv.mem_read(1, BLOCK + 4094, &mut got).unwrap();
        assert_eq!(got, [1, 2, 3, 4]);
        assert_eq!(write(&mut hv, 1, BLOCK + len - 2, &[9; 4]), Err(ENOENT));
        hv.mem_read(1, BLOCK + len - 2, &mut got[..2]).unwrap();
        assert_eq!(got[..2], [0, 0]);

        // A vCPU fresh from reset runs with its MMU off: every slot is cleaned before entry.
        hv.create_vcpu(1, 0).unwrap();
        mock.traps.borrow_mut().push_back([VECTOR_IRQ, 0, 0, 0]);
        step(&mut hv, &mut VcpuRunState::default());
        assert_eq!(mock.cleaned.get(), 3);

        assert_eq!(hv.destroy(1), Ok(()));
        assert_eq!((mock.flushed.get(), mock.ram.borrow().len()), (1, 0));
        assert_eq!(hv.destroy(1), Err(ENOENT));
    }

    #[test]
    fn vm_and_vcpu_slots_are_bounded_and_a_running_vcpu_is_exclusive() {
        let mock = Mock::default();
        let mut hv = Hypervisor::new(Some(&mock));
        assert_eq!(hv.create(1), Err(EINVAL));
        for id in 1..=HV_MAX_VMS as u32 {
            assert_eq!(hv.create(0), Ok(id));
        }
        assert_eq!(hv.create(0), Err(ENOSPC));
        assert_eq!(hv.create_vcpu(0, 0), Err(ENOENT));
        assert_eq!(hv.create_vcpu(17, 0), Err(ENOENT));
        assert_eq!(hv.create_vcpu(1, HV_MAX_VCPUS_PER_VM as u32), Err(EINVAL));
        assert_eq!(hv.create_vcpu(1, 31), Ok(()));
        assert_eq!(hv.create_vcpu(1, 0), Ok(()));
        assert_eq!(hv.create_vcpu(1, 0), Err(EEXIST));
        assert_eq!(hv.get_regs(1, 1), Err(ENOENT));
        assert_eq!(hv.kick(1, 1), Err(ENOENT));
        assert_eq!((hv.kick(1, 31), mock.kicks.get()), (Ok(()), 0));

        let mut run = VcpuRunState::default();
        let cpu = hv.start_run(1, 0, &mut run).unwrap();
        assert_eq!(hv.start_run(1, 0, &mut run).err(), Some(EBUSY));
        assert_eq!(hv.get_regs_arm64(1, 0), Err(EBUSY));
        assert_eq!(hv.set_regs_arm64(1, 0, &VcpuRegsArm64::default()), Err(EBUSY));
        assert_eq!(hv.destroy(1), Err(EBUSY));
        assert_eq!(mock.kicks.get(), 1);
        hv.finish_run(cpu);
        // The kick is still pending, so the guest is not entered.
        assert_eq!(step(&mut hv, &mut run), VcpuExitReason::Interrupted as u32);
        assert_eq!(mock.entries.get(), 0);
        assert_eq!(hv.destroy(1), Ok(()));
        assert_eq!(hv.create(0), Ok(1));
    }

    #[test]
    fn a_guest_with_its_caches_off_pays_for_host_writes_only() {
        let mock = Mock::default();
        let mut hv = Hypervisor::new(Some(&mock));
        let mut run = VcpuRunState::default();
        hv.create(0).unwrap();
        hv.create_vcpu(1, 0).unwrap();
        hv.map_mem(1, 0, 4 * PAGE, RWX).unwrap();
        write(&mut hv, 1, 0, &[1; 64]).unwrap();
        assert_eq!(mock.cleaned.get(), 0, "no vCPU reads past the caches yet");
        // A run that a kick ends before the guest leaves the cleaning to the next one.
        hv.kick(1, 0).unwrap();
        step(&mut hv, &mut run);
        assert_eq!(mock.cleaned.get(), 0);
        let mut exits = |hv: &mut Hypervisor<&Mock>, n: usize| for _ in 0..n {
            mock.traps.borrow_mut().push_back([VECTOR_IRQ, 0, 0, 0]);
            step(hv, &mut run);
        };
        exits(&mut hv, 100);
        assert_eq!(mock.cleaned.get(), 1, "one slot, cleaned once");
        write(&mut hv, 1, PAGE - 4, &[2; 8]).unwrap();
        assert_eq!(mock.cleaned.get(), 3, "the two pieces the host wrote");
        exits(&mut hv, 10);
        assert_eq!(mock.cleaned.get(), 3);
        // New RAM and new registers start over.
        hv.map_mem(1, BLOCK, PAGE, RWX).unwrap();
        exits(&mut hv, 10);
        assert_eq!(mock.cleaned.get(), 5);
        let mut regs = hv.get_regs_arm64(1, 0).unwrap();
        hv.set_regs_arm64(1, 0, &regs).unwrap();
        exits(&mut hv, 10);
        assert_eq!(mock.cleaned.get(), 7);
        // With its caches on it costs nothing, and nor do the host's writes.
        regs.sctlr_el1 |= SCTLR_MMU_AND_CACHES;
        hv.set_regs_arm64(1, 0, &regs).unwrap();
        exits(&mut hv, 10);
        write(&mut hv, 1, 0, &[3; 8]).unwrap();
        assert_eq!(mock.cleaned.get(), 7);
    }

    #[test]
    fn ram_made_without_the_lock_is_checked_again_when_it_is_mapped() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        let first = hv.plan_map(1, 0, PAGE, RWX).unwrap().back().unwrap();
        let second = hv.plan_map(1, 0, 2 * PAGE, RWX).unwrap().back().unwrap();
        let orphan = hv.plan_map(1, BLOCK, PAGE, RWX).unwrap().back().unwrap();
        assert_eq!(mock.ram.borrow().len(), 3);
        hv.map_new(first).unwrap();
        assert_eq!(hv.map_new(second), Err(EEXIST));
        hv.destroy(1).unwrap();
        assert_eq!(hv.map_new(orphan), Err(ENOENT));
        assert!(mock.ram.borrow().is_empty(), "refused RAM goes back");
        // Pages for copies nobody needs any more go back too.
        drop(NewPages::new(&mock, 3).unwrap());
        assert!(mock.ram.borrow().is_empty());
    }

    #[test]
    fn vcpu_reset_state_registers_and_entry_flags() {
        let mock = Mock::default();
        let mut hv = Hypervisor::new(Some(&mock));
        hv.create(0).unwrap();
        hv.create_vcpu(1, 17).unwrap();
        let reset = hv.get_regs_arm64(1, 17).unwrap();
        assert_eq!((reset.pc, reset.pstate, reset.sctlr_el1, reset.mpidr_el1), (0, RESET_PSTATE, SCTLR_EL1_MMU_OFF, 0x8000_0101));

        // The x86-shaped record reaches X0..X15, the PC and PSTATE.
        hv.create_vcpu(1, 0).unwrap();
        let mut regs = hv.get_regs(1, 0).unwrap();
        for n in 0..16 {
            regs.set_gpr(n, 100 + u64::from(n));
        }
        regs.rip = 0x8000;
        regs.rflags = 0x5;
        hv.set_regs(1, 0, &regs).unwrap();
        assert_eq!(hv.get_regs(1, 0), Ok(regs));
        let full = hv.get_regs_arm64(1, 0).unwrap();
        assert_eq!((full.x[15], full.x[16], full.pc, full.pstate), (115, 0, 0x8000, 0x5));
        for escape in [0x9, 0xd, 0x10, 0x1] {
            assert_eq!(hv.set_regs(1, 0, &VcpuRegs { rflags: escape, ..regs }), Err(EINVAL));
            assert_eq!(hv.set_regs_arm64(1, 0, &VcpuRegsArm64 { pstate: escape, ..full }), Err(EINVAL));
        }

        // The whole state round-trips.
        let mut full = VcpuRegsArm64 { pc: 0x4008_0000, pstate: 0x3c5, sctlr_el1: 0x30d0_1805, mpidr_el1: vcpu_mpidr(0), ..full };
        full.x[30] = 0xdead;
        full.q[31] = [1, 2];
        (full.ttbr1_el1, full.vbar_el1, full.cntv_ctl_el0, full.fpcr) = (0x1000, 0xffff_8000_0001_0800, 1, 0x0300_0000);
        hv.set_regs_arm64(1, 0, &full).unwrap();
        assert_eq!(hv.get_regs_arm64(1, 0), Ok(full));

        // The VMM's interrupt lines ride on each entry.
        let mut run = VcpuRunState { request_irq_window: VCPU_ARM64_VIRQ | VCPU_ARM64_VTIMER_MASKED, ..VcpuRunState::default() };
        mock.traps.borrow_mut().push_back([VECTOR_IRQ, 0, 0, 0]);
        assert_eq!(step(&mut hv, &mut run), VcpuExitReason::Interrupted as u32);
        let entry = mock.last_entry.get().unwrap();
        assert_eq!((entry.vm_id, entry.vcpu_id, entry.vttbr >> 48, entry.hcr, entry.vtimer_masked), (1, 0, 1, GUEST_HCR_EL2 | HCR_VI, true));
        assert_eq!(entry.vttbr & ((1 << 48) - 1), hv.vms[0].as_ref().unwrap().tables.root_pa(&hv.vms[0].as_ref().unwrap().pool));
        assert_eq!((run.ready_for_irq, mock.cleaned.get()), (0, 0));
        run.request_irq_window = 0;
        mock.traps.borrow_mut().push_back([VECTOR_FIQ, 0, 0, 0]);
        step(&mut hv, &mut run);
        assert_eq!((mock.last_entry.get().unwrap().hcr, mock.last_entry.get().unwrap().vtimer_masked), (GUEST_HCR_EL2, false));
    }

    #[test]
    fn decodes_exits_and_completes_reads() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        let mut regs = hv.get_regs(1, 0).unwrap();
        regs.set_gpr(0, 0x8400_0000);
        regs.set_gpr(1, 7);
        regs.set_gpr(2, 8);
        regs.set_gpr(3, 0x1122_3344_5566_7788);
        regs.rip = 0x1000;
        hv.set_regs(1, 0, &regs).unwrap();
        let mut run = VcpuRunState::default();
        let go = |hv: &mut Hypervisor<&Mock>, run: &mut VcpuRunState, trap| {
            mock.traps.borrow_mut().push_back(trap);
            let reason = step(hv, run);
            (reason, hv.get_regs(1, 0).unwrap())
        };

        // Stores: the value is cut to the access width; X31 stores zero.
        for (sas, value) in [(0, 0x88), (1, 0x7788), (2, 0x5566_7788), (3, 0x1122_3344_5566_7788)] {
            let pc = hv.get_regs(1, 0).unwrap().rip;
            let (reason, after) = go(&mut hv, &mut run, abort(true, sas, 3, 0, 0x07));
            assert_eq!((reason, run.access_size, run.data), (VcpuExitReason::MmioWrite as u32, 1 << sas, value));
            assert_eq!((run.gpa_or_port, run.guest_rip, after.rip), (0x900_0004, pc, pc + 4));
        }
        go(&mut hv, &mut run, abort(true, 3, 31, 0, 0x05));
        assert_eq!(run.data, 0);

        // Loads wait for the completion: LDRSB X3, LDRSH W3, LDR W3, and a load to XZR.
        for (sas, flags, srt, data, value) in [
            (0, (1 << 21) | (1 << 15), 3, 0x80, 0xffff_ffff_ffff_ff80),
            (1, 1 << 21, 3, 0x8000, 0xffff_8000),
            (2, 0, 3, 0x1_2345_6789, 0x2345_6789),
            (3, 1 << 15, 31, 5, 0x2345_6789),
        ] {
            let pc = hv.get_regs(1, 0).unwrap().rip;
            let (reason, after) = go(&mut hv, &mut run, abort(false, sas, srt, flags, 0x06));
            assert_eq!((reason, after.rip), (VcpuExitReason::MmioRead as u32, pc));
            run.complete_pending = 1;
            run.data = data;
            let mut cpu = hv.start_run(1, 0, &mut run).unwrap();
            assert_eq!(run.complete_pending, 0);
            mock.traps.borrow_mut().push_back([VECTOR_FIQ, 0, 0, 0]);
            cpu.enter(&mut run, |ipa, page| hv.cow(1, ipa, page)).unwrap();
            hv.finish_run(cpu);
            let done = hv.get_regs(1, 0).unwrap();
            assert_eq!((done.get_gpr(3), done.rip, run.exit_reason), (value, pc + 4, VcpuExitReason::Interrupted as u32));
        }

        // Permission fault, no syndrome, a fault on the guest's own table walk, an instruction
        // abort and SVE use.
        let pc = hv.get_regs(1, 0).unwrap().rip;
        let mut no_isv = abort(true, 2, 3, 0, 0x07);
        no_isv[1] &= !(1 << 24);
        for trap in [abort(true, 2, 3, 0, 0x0f), no_isv, abort(false, 2, 3, 1 << 7, 0x07), sync(0x20, 0x07), sync(0x19, 0)] {
            let (reason, after) = go(&mut hv, &mut run, trap);
            assert_eq!((reason, after.rip, run.raw_exit_code), (VcpuExitReason::InternalError as u32, pc, trap[1]));
        }
        let (reason, _) = go(&mut hv, &mut run, [0x580, 0, 0, 0]);
        assert_eq!((reason, run.raw_exit_code), (VcpuExitReason::InternalError as u32, 0x580));

        // WFE steps over; WFI is a halt that reports the guest timer.
        let (reason, after) = go(&mut hv, &mut run, sync(0x01, 1));
        assert_eq!((reason, after.rip), (VcpuExitReason::Interrupted as u32, pc + 4));
        let mut full = hv.get_regs_arm64(1, 0).unwrap();
        (full.cntv_ctl_el0, full.cntv_cval_el0) = (1, 0x1234_5678);
        hv.set_regs_arm64(1, 0, &full).unwrap();
        let (reason, after) = go(&mut hv, &mut run, sync(0x01, 0));
        assert_eq!((reason, after.rip, run.data, run.data_hi), (VcpuExitReason::Hlt as u32, pc + 8, 1, 0x1234_5678));

        // HVC (PC already past it) and SMC (stepped over here) carry X0..X3; a completion
        // writes X0.
        let (reason, after) = go(&mut hv, &mut run, sync(0x16, 0));
        assert_eq!((reason, after.rip), (VcpuExitReason::Hvc as u32, pc + 8));
        assert_eq!((run.gpa_or_port, run.data, run.data_hi, run.raw_exit_info1), (0x8400_0000, 7, 8, 0x2345_6789));
        assert_eq!(run.raw_exit_code, (0x16 << 26) | (1 << 25));
        run.complete_pending = 1;
        run.data = 0x1_0000;
        let (reason, after) = go(&mut hv, &mut run, sync(0x17, 0));
        assert_eq!((reason, after.get_gpr(0), after.rip), (VcpuExitReason::Smc as u32, 0x1_0000, pc + 12));
        assert_eq!(run.gpa_or_port, 0x1_0000);
        // Without a completion X0 keeps the function id.
        let (_, after) = go(&mut hv, &mut run, [VECTOR_IRQ, 0, 0, 0]);
        assert_eq!((after.get_gpr(0), after.rip), (0x1_0000, pc + 12));

        // MSR ICC_SGI1R_EL1, x3, then MRS x5, ICC_IAR1_EL1.
        let (reason, after) = go(&mut hv, &mut run, sysreg(false, [3, 0, 12, 11, 5], 3));
        assert_eq!((reason, run.data, run.access_size, after.rip), (VcpuExitReason::SysRegTrap as u32, 0x2345_6789, 8, pc + 16));
        assert_eq!((run.gpa_or_port, run.raw_exit_code & 1), (u64::from(sysreg_key(3, 0, 12, 11, 5)), 0));
        let (reason, after) = go(&mut hv, &mut run, sysreg(true, [3, 0, 12, 12, 0], 5));
        assert_eq!((reason, after.rip, run.gpa_or_port, run.raw_exit_code & 1), (VcpuExitReason::SysRegTrap as u32, pc + 16, 0xc660, 1));
        run.complete_pending = 1;
        run.data = 27;
        go(&mut hv, &mut run, [VECTOR_IRQ, 0, 0, 0]);
        let done = hv.get_regs(1, 0).unwrap();
        assert_eq!((done.get_gpr(5), done.rip), (27, pc + 20));

        // An ID register read is answered here and the guest runs on to the next exit.
        let entries = mock.entries.get();
        mock.traps.borrow_mut().extend([sysreg(true, [3, 0, 0, 4, 0], 6), sysreg(true, [3, 0, 0, 4, 1], 7)]);
        let (reason, after) = go(&mut hv, &mut run, [VECTOR_IRQ, 0, 0, 0]);
        assert_eq!((reason, mock.entries.get() - entries, after.rip), (VcpuExitReason::Interrupted as u32, 3, pc + 28));
        let full = hv.get_regs_arm64(1, 0).unwrap();
        assert_eq!((full.x[6], full.x[7]), (0xff0f_0000_00ff_00ff, 0xff));
    }

    #[test]
    fn guest_timer_exits_unless_the_vmm_holds_it() {
        let mock = Mock::default();
        let mut hv = booted(&mock);
        let mut regs = hv.get_regs_arm64(1, 0).unwrap();
        (regs.cntv_ctl_el0, regs.cntv_cval_el0) = (0b101, 500);
        hv.set_regs_arm64(1, 0, &regs).unwrap();
        let mut run = VcpuRunState::default();
        mock.traps.borrow_mut().push_back([VECTOR_FIQ, 0, 0, 0]);
        assert_eq!(step(&mut hv, &mut run), VcpuExitReason::VtimerActivated as u32);
        assert_eq!((run.data, run.data_hi, run.raw_exit_code), (0b101, 500, VECTOR_FIQ));
        run.request_irq_window = VCPU_ARM64_VTIMER_MASKED;
        mock.traps.borrow_mut().push_back([VECTOR_FIQ, 0, 0, 0]);
        assert_eq!(step(&mut hv, &mut run), VcpuExitReason::Interrupted as u32);
        // Masked by the guest itself: no interrupt to deliver.
        regs.cntv_ctl_el0 = 0b111;
        hv.set_regs_arm64(1, 0, &regs).unwrap();
        run.request_irq_window = 0;
        mock.traps.borrow_mut().push_back([VECTOR_IRQ, 0, 0, 0]);
        assert_eq!(step(&mut hv, &mut run), VcpuExitReason::Interrupted as u32);
    }

    #[test]
    fn the_icc_probe_tells_a_trap_from_an_undefined_instruction() {
        let undef = 1 << 25;
        let pmr = 1 << 3 | 1 << 8;
        for (silicon, trapped, undefined, esr) in [
            (Silicon::Traps, ICC_ALL, 0, 0),
            (Silicon::Undefined, 0, ICC_ALL, undef),
            (Silicon::Native, 0, ICC_ALL & !pmr, undef),
        ] {
            let mock = Mock::default();
            mock.silicon.set(Some(silicon));
            let mut hv = Hypervisor::new(Some(&mock));
            let found = hv.probe_icc();
            assert_eq!(found, IccProbe { pfr0_gic: 15, trapped, undef: undefined, esr, done: true });
            assert_eq!((found.icc_trap(), hv.icc_trap), (silicon == Silicon::Traps, silicon == Silicon::Traps));
            // The probe leaves no VM, RAM or translation behind.
            assert!(mock.ram.borrow().is_empty() && hv.vms.iter().all(Option::is_none));
            assert_eq!(mock.flushed.get(), 1);
        }
        let all = IccProbe { trapped: ICC_ALL, done: true, ..IccProbe::default() };
        assert_eq!(alloc::format!("{all}"), "icc_trap=true pfr0_gic=0 trapped=0x1ff undef=0x0 esr=0x0 done=true guest_gic=v3");
        // A guest that never runs undisturbed, stops elsewhere or has no RAM: the GICv2.
        let mock = Mock::default();
        mock.traps.borrow_mut().extend([[VECTOR_IRQ, 0, 0, 0]; 1000]);
        assert_eq!(Hypervisor::new(Some(&mock)).probe_icc(), IccProbe { pfr0_gic: 15, ..IccProbe::default() });
        mock.traps.borrow_mut().push_back(sync(0x16, u64::from(PROBE_LOST)));
        assert!(!Hypervisor::new(Some(&mock)).probe_icc().done);
        mock.fail_alloc.set(true);
        assert!(!Hypervisor::new(Some(&mock)).probe_icc().icc_trap());
    }

    #[test]
    fn id_registers_hide_what_the_world_switch_does_not_carry() {
        let mock = Mock::default();
        let id = |op1, crm, op2| guest_id_reg(&mock, true, sysreg_key(3, op1, 0, crm, op2));
        // PFR0: EL0, EL1, FP, AdvSIMD, DIT, CSV2 and CSV3 kept, GIC 1 if ICC_* traps, the rest gone.
        assert_eq!(id(0, 4, 0), 0xff0f_0000_01ff_00ff);
        assert_eq!(guest_id_reg(&mock, false, PFR0), 0xff0f_0000_00ff_00ff);
        assert_eq!(id(0, 4, 1), 0xff);
        assert_eq!(id(0, 5, 0), 0x0000_00f0_f0f0_f00f);
        assert_eq!(id(0, 6, 0), u64::MAX);
        assert_eq!(id(0, 6, 1), 0x0fff_ffff_00ff_f00f);
        assert_eq!(id(0, 6, 2), 0xffff_ff00_fff0_00f0);
        assert_eq!(id(0, 7, 0), 0xf0ff_ffff_ffff_ffff);
        assert_eq!(id(0, 7, 1), 0xffff_f0f0_0ff0_f0ff);
        assert_eq!(id(0, 7, 2), 0xf0ff_f0ff_f0ff_ffff);
        // SVE, SME, the AArch32 registers and unallocated encodings read as zero.
        for (crm, op2) in [(4, 4), (4, 5), (4, 2), (5, 1), (7, 3), (1, 0), (3, 0), (6, 3)] {
            assert_eq!(id(0, crm, op2), 0);
        }
        assert!(is_id_reg(&SysRegIss { op0: 3, op1: 0, crn: 0, crm: 4, op2: 0, rt: 0, is_read: true }));
        assert!(!is_id_reg(&SysRegIss { op0: 3, op1: 0, crn: 0, crm: 0, op2: 5, rt: 0, is_read: true }));
        assert!(!is_id_reg(&SysRegIss { op0: 3, op1: 0, crn: 0, crm: 4, op2: 0, rt: 0, is_read: false }));
    }
}
