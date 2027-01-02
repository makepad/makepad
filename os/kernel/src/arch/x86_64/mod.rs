//! x86_64: CPU primitives, the `Arch` implementation and early CPU state.

// (`mmx` is not a `target_feature` value this rustc knows, so it cannot be tested here; the
// target has it off together with SSE, and the build gate disassembles the kernel to prove it.)
#[cfg(any(target_feature = "sse", target_feature = "sse2", target_feature = "avx"))]
compile_error!("MakepadOS x86_64 kernel MUST compile integer-only (-mmx,-sse,-sse2,+soft-float) so IRQ handlers never corrupt SIMD/FPU state");

pub mod acpi_power;
pub mod apic;
pub mod context;
pub mod cpu_power;
mod dmar;
pub mod flight;
pub mod gdt;
pub mod idt;
mod interrupt_policy;
pub mod iommu;
pub mod percpu;
pub mod rtc;
pub mod smp;
mod sp5100;
pub mod svm;
pub mod time;
pub mod uaccess;
pub mod vmm;
pub mod vmx;
pub mod watchdog;

use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use makepad_os_core::acpi::{AcpiGas, GAS_SPACE_IO, GAS_SPACE_MEMORY};
use makepad_os_core::hal::{Arch, PageFlags, VirtAddr};
use makepad_os_core::paging::IA32_PAT_MAKEPADOS;

pub const MSR_APIC_BASE: u32 = 0x1B;
pub const MSR_IA32_FEATURE_CONTROL: u32 = 0x3A;
pub const MSR_IA32_SYSENTER_CS: u32 = 0x174;
pub const MSR_IA32_SYSENTER_ESP: u32 = 0x175;
pub const MSR_IA32_SYSENTER_EIP: u32 = 0x176;
pub const MSR_IA32_MISC_ENABLE: u32 = 0x1A0;
pub const MSR_PAT: u32 = 0x277;
pub const MSR_IA32_VMX_BASIC: u32 = 0x480;
pub const MSR_IA32_VMX_PINBASED_CTLS: u32 = 0x481;
pub const MSR_IA32_VMX_PROCBASED_CTLS: u32 = 0x482;
pub const MSR_IA32_VMX_EXIT_CTLS: u32 = 0x483;
pub const MSR_IA32_VMX_ENTRY_CTLS: u32 = 0x484;
pub const MSR_IA32_VMX_CR0_FIXED0: u32 = 0x486;
pub const MSR_IA32_VMX_CR0_FIXED1: u32 = 0x487;
pub const MSR_IA32_VMX_CR4_FIXED0: u32 = 0x488;
pub const MSR_IA32_VMX_CR4_FIXED1: u32 = 0x489;
pub const MSR_IA32_VMX_PROCBASED_CTLS2: u32 = 0x48B;
pub const MSR_IA32_VMX_EPT_VPID_CAP: u32 = 0x48C;
pub const MSR_IA32_VMX_TRUE_PINBASED_CTLS: u32 = 0x48D;
pub const MSR_IA32_VMX_TRUE_PROCBASED_CTLS: u32 = 0x48E;
pub const MSR_IA32_VMX_TRUE_EXIT_CTLS: u32 = 0x48F;
pub const MSR_IA32_VMX_TRUE_ENTRY_CTLS: u32 = 0x490;
pub const MSR_EFER: u32 = 0xC000_0080;
pub const MSR_STAR: u32 = 0xC000_0081;
pub const MSR_LSTAR: u32 = 0xC000_0082;
pub const MSR_CSTAR: u32 = 0xC000_0083;
pub const MSR_FMASK: u32 = 0xC000_0084;
pub const MSR_FS_BASE: u32 = 0xC000_0100;
pub const MSR_GS_BASE: u32 = 0xC000_0101;
pub const MSR_KERNEL_GS_BASE: u32 = 0xC000_0102;
pub const MSR_VM_CR: u32 = 0xC001_0114;
pub const MSR_VM_HSAVE_PA: u32 = 0xC001_0117;
pub const EFER_LME: u64 = 1 << 8;
pub const EFER_LMA: u64 = 1 << 10;
pub const EFER_NXE: u64 = 1 << 11;
pub const EFER_SVME: u64 = 1 << 12;
pub const CR0_PE: u64 = 1 << 0;
pub const CR0_MP: u64 = 1 << 1;
pub const CR0_EM: u64 = 1 << 2;
pub const CR0_TS: u64 = 1 << 3;
pub const CR0_NE: u64 = 1 << 5;
pub const CR0_WP: u64 = 1 << 16;
pub const CR0_PG: u64 = 1 << 31;
pub const CR4_PAE: u64 = 1 << 5;
pub const CR4_PGE: u64 = 1 << 7;
pub const CR4_OSFXSR: u64 = 1 << 9;
pub const CR4_OSXMMEXCPT: u64 = 1 << 10;
pub const CR4_VMXE: u64 = 1 << 13;
pub const CR4_OSXSAVE: u64 = 1 << 18;
pub const RFLAGS_IF: u64 = 1 << 9;

/// The kernel's interrupt-safe lock.
pub type KLock<T> = makepad_os_core::sync::IrqSpinLock<T, X64>;

pub type RankedKLock<T, const RANK: u8, const FLAGS: u8 = { makepad_os_core::sync::LOCK_FLAG_NO_ALLOC }> =
    makepad_os_core::sync::RankedIrqSpinLock<T, X64, RANK, FLAGS>;

/// A `static` cell for state that has its own access rule (one core, or boot-time only).
pub struct RacyCell<T>(UnsafeCell<T>);
unsafe impl<T> Sync for RacyCell<T> {}
impl<T> RacyCell<T> {
    pub const fn new(v: T) -> Self {
        Self(UnsafeCell::new(v))
    }
    pub fn get(&self) -> *mut T {
        self.0.get()
    }
}

#[inline]
pub fn outb(port: u16, value: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack, preserves_flags)) }
}

#[inline]
pub fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack, preserves_flags)) }
    value
}

#[inline]
pub fn inl(port: u16) -> u32 {
    let value: u32;
    unsafe { asm!("in eax, dx", in("dx") port, out("eax") value, options(nomem, nostack, preserves_flags)) }
    value
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one RDMSR"))]
#[inline]
pub fn rdmsr(msr: u32) -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdmsr", in("ecx") msr, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)) }
    u64::from(hi) << 32 | u64::from(lo)
}

/// # Safety
/// Writing a model-specific register changes CPU behaviour.
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one WRMSR"))]
#[inline]
pub unsafe fn wrmsr(msr: u32, value: u64) {
    asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nomem, nostack, preserves_flags))
}

#[inline]
pub fn read_cr0() -> u64 {
    let v: u64;
    unsafe { asm!("mov {}, cr0", out(reg) v, options(nomem, nostack, preserves_flags)) }
    v
}

#[inline]
pub fn read_cr2() -> u64 {
    let v: u64;
    unsafe { asm!("mov {}, cr2", out(reg) v, options(nomem, nostack, preserves_flags)) }
    v
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one MOV from CR3"))]
#[inline]
pub fn read_cr3() -> u64 {
    let v: u64;
    unsafe { asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags)) }
    v
}

/// # Safety
/// Changes memory protection behaviour.
#[inline]
pub unsafe fn write_cr0(v: u64) {
    asm!("mov cr0, {}", in(reg) v, options(nomem, nostack, preserves_flags))
}

#[inline]
pub fn read_cr4() -> u64 {
    let v: u64;
    unsafe { asm!("mov {}, cr4", out(reg) v, options(nomem, nostack, preserves_flags)) }
    v
}

/// # Safety
/// The new value must keep every feature the running code relies on.
#[inline]
pub unsafe fn write_cr4(v: u64) {
    asm!("mov cr4, {}", in(reg) v, options(nomem, nostack, preserves_flags))
}

/// # Safety
/// `v` must be the physical address of a valid PML4 that maps the running code.
#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one MOV to CR3"))]
#[inline]
pub unsafe fn write_cr3(v: u64) {
    asm!("mov cr3, {}", in(reg) v, options(nostack, preserves_flags))
}

/// Reloads CR3: drops every non-global TLB entry of this core.
pub fn reload_cr3() {
    unsafe { write_cr3(read_cr3()) }
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one INVLPG"))]
#[inline]
pub fn invlpg(va: u64) {
    unsafe { asm!("invlpg [{}]", in(reg) va, options(nostack, preserves_flags)) }
}

pub fn cpuid(leaf: u32, subleaf: u32) -> (u32, u32, u32, u32) {
    let (a, c, d): (u32, u32, u32);
    let b: u64;
    unsafe {
        // rbx is reserved by the compiler: park it in a scratch register around CPUID.
        asm!(
            "mov {tmp}, rbx",
            "cpuid",
            "xchg {tmp}, rbx",
            tmp = out(reg) b,
            inout("eax") leaf => a,
            inout("ecx") subleaf => c,
            out("edx") d,
            options(nomem, nostack, preserves_flags),
        )
    }
    (a, b as u32, c, d)
}

/// Bits of physical address this CPU has (CPUID 0x8000_0008 EAX[7:0]), 36 when the leaf is
/// missing. The loader asks the same question the same way.
pub fn phys_addr_bits() -> u32 {
    if cpuid(0x8000_0000, 0).0 >= 0x8000_0008 {
        cpuid(0x8000_0008, 0).0 & 0xFF
    } else {
        36
    }
}

/// The cache-line size `CLFLUSH` works in (CPUID.1:EBX[15:8] × 8), 64 when CPUID reports
/// nothing usable.
pub fn clflush_line_size() -> usize {
    let n = ((cpuid(1, 0).1 >> 8) & 0xFF) as usize * 8;
    if n >= 16 && n.is_power_of_two() {
        n
    } else {
        64
    }
}

/// Orders every earlier store, write-combining buffers included, before any later one.
#[inline]
pub fn sfence() {
    unsafe { asm!("sfence", options(nostack, preserves_flags)) }
}

/// Orders every earlier load and store before any later one (and completes `CLFLUSH`es).
#[inline]
pub fn mfence() {
    unsafe { asm!("mfence", options(nostack, preserves_flags)) }
}

/// Writes back and evicts every cache line that holds a byte of `[va, va + len)` from every
/// core's caches (CLFLUSH is broadcast by the coherence protocol: no IPI, a Hard-RT core is
/// never interrupted). Follow it with `mfence` before relying on the eviction. Integer-only:
/// no FPU or vector register is touched.
pub fn clflush_range(va: u64, len: usize) {
    if len == 0 {
        return;
    }
    let step = clflush_line_size() as u64;
    let end = va.saturating_add(len as u64);
    let mut p = va & !(step - 1);
    while p < end {
        unsafe { asm!("clflush [{}]", in(reg) p, options(nostack, preserves_flags)) };
        p = p.saturating_add(step);
    }
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one RDTSC"))]
#[inline]
pub fn rdtsc() -> u64 {
    let (lo, hi): (u32, u32);
    unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)) }
    u64::from(hi) << 32 | u64::from(lo)
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "PUSHFQ into a register"))]
#[inline]
pub fn rflags() -> u64 {
    let f: u64;
    unsafe { asm!("pushfq", "pop {}", out(reg) f, options(nomem, preserves_flags)) }
    f
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one CLI"))]
#[inline]
pub fn cli() {
    // Keep CPU-local memory accesses on the masked side of the interrupt boundary.
    unsafe { asm!("cli", options(nostack)) }
}

#[cfg_attr(relax, makepad::allow_effect(indirect_open, reason = "one STI"))]
#[inline]
pub fn sti() {
    unsafe { asm!("sti", options(nostack)) }
}

/// Enables interrupts and halts in one step: an interrupt that arrives between the two cannot
/// be lost, because `sti` takes effect only after the next instruction.
#[inline]
pub fn sti_hlt() {
    unsafe { asm!("sti", "hlt", options(nomem, nostack)) }
}

pub fn halt_forever() -> ! {
    loop {
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) }
    }
}

#[cfg(feature = "selftest")]
pub fn read_cs() -> u16 {
    let v: u16;
    unsafe { asm!("mov {0:x}, cs", out(reg) v, options(nomem, nostack, preserves_flags)) }
    v
}

#[cfg(feature = "selftest")]
pub fn read_tr() -> u16 {
    let v: u16;
    unsafe { asm!("str {0:x}", out(reg) v, options(nomem, nostack, preserves_flags)) }
    v
}

pub struct X64;

impl Arch for X64 {
    const PAGE_SIZE: usize = 4096;
    const PAGE_SHIFT: usize = 12;

    fn read_timestamp_ticks() -> u64 {
        rdtsc()
    }
    #[inline(always)]
    fn spin_wait_hook() {
        crate::mm::vmm::service_shootdown_if_pending();
    }
    #[inline(always)]
    fn lock_state() -> Option<&'static makepad_os_core::lockdep::LockCheckState> {
        percpu::try_cpu_local().map(|c| &c.lock_state)
    }
    #[inline(always)]
    fn in_rt_mode() -> bool {
        percpu::try_cpu_local().is_some_and(|c| c.in_rt_mode.load(Ordering::Acquire))
    }
    fn pause() {
        core::hint::spin_loop()
    }
    fn halt() {
        unsafe { asm!("hlt", options(nomem, nostack)) }
    }
    fn disable_irqs() -> usize {
        let f = rflags();
        cli();
        f as usize
    }
    fn restore_irqs(saved: usize) {
        if saved as u64 & RFLAGS_IF != 0 {
            sti();
        }
    }
    fn enable_irqs() {
        sti()
    }
    fn local_core_id() -> u32 {
        percpu::core_id()
    }
    unsafe fn tlb_invalidate_page(va: VirtAddr) {
        invlpg(va.0)
    }
    unsafe fn icache_sync_range(_va: VirtAddr, _len: usize) {
        // x86 keeps the instruction cache coherent with stores; CPUID serialises the pipeline
        // so no stale decoded instruction survives a patch.
        cpuid(0, 0);
    }
}

/// The control state every core must run with: write protection honoured in ring 0, no-execute
/// enabled, the PAT the page-table encoder assumes, and the FPU and SSE switched on for the code
/// the kernel hosts, with AVX where the CPU has it (the kernel itself stays integer-only;
/// `switch_context` carries each thread's FPU state). Loaders set most of it too; setting it
/// again is harmless, and an AP comes out of its trampoline without the PAT.
pub fn init_cpu_state() {
    init_core_state(true)
}

/// `init_cpu_state` for any core; the boot core goes first (`context::fpu_init`).
fn init_core_state(boot_core: bool) {
    unsafe {
        let efer = rdmsr(MSR_EFER);
        if efer & EFER_NXE == 0 {
            wrmsr(MSR_EFER, efer | EFER_NXE);
        }
        if rdmsr(MSR_PAT) != IA32_PAT_MAKEPADOS {
            wrmsr(MSR_PAT, IA32_PAT_MAKEPADOS);
        }
        // PE | MP | ET | NE | WP | PG, as every loader hands over; no x87 emulation and no
        // lazy-switch trap, so FPU and SSE instructions simply run.
        let cr0 = read_cr0();
        let want = (cr0 | CR0_WP | CR0_MP | CR0_NE) & !(CR0_EM | CR0_TS);
        if want != cr0 {
            write_cr0(want);
        }
        // Global pages on (a kexec switches them off to flush the old kernel's translations);
        // FXSAVE/FXRSTOR and SSE on, with SIMD exceptions delivered as #XM.
        let cr4 = read_cr4();
        let want = cr4 | CR4_PGE | CR4_OSFXSR | CR4_OSXMMEXCPT;
        if want != cr4 {
            write_cr4(want);
        }
    }
    context::fpu_init(boot_core);
}

/// Reads firmware tables only where the direct map covers the entire span.
pub fn acpi_reader() -> impl Fn(u64, usize) -> Option<&'static [u8]> + Copy {
    |phys: u64, len: usize| {
        // SAFETY: all leaves were checked and stay in the immutable direct map.
        crate::mm::directly_mapped(phys, len as u64).then(|| unsafe { core::slice::from_raw_parts(crate::mm::phys_to_virt(phys) as *const u8, len) })
    }
}

const RESET_BY_PORT: u32 = 1 << 8;
const RESET_BY_MEMORY: u32 = 2 << 8;
/// The firmware's reset register (ACPI FADT): how to reach it and the byte to write, 0 when
/// the firmware names none; and its port number or mapped address.
static ACPI_RESET_HOW: AtomicU32 = AtomicU32::new(0);
static ACPI_RESET_AT: AtomicU64 = AtomicU64::new(0);

/// Notes the reset register the firmware names, so `hardware_reboot` tries it first. A
/// register in memory is mapped now: the reset path must not need the allocator.
pub fn set_acpi_reset(register: AcpiGas, value: u8) {
    let (how, at) = match register.space {
        GAS_SPACE_IO if (1..=0xFFFF).contains(&register.address) => (RESET_BY_PORT, register.address),
        GAS_SPACE_MEMORY if register.address != 0 => match crate::mm::vmm::map_mmio(register.address, 1, PageFlags::CACHE_UC) {
            Ok(va) => (RESET_BY_MEMORY, va),
            Err(_) => return,
        },
        _ => return,
    };
    ACPI_RESET_AT.store(at, Ordering::Relaxed);
    ACPI_RESET_HOW.store(how | u32::from(value), Ordering::Release);
}

/// Resets the machine: the firmware's reset register when it names one, then the PCI reset
/// register, then the keyboard controller, then a triple fault. A crashed production kernel
/// calls this so a remote box comes back by itself.
pub fn hardware_reboot() -> ! {
    cli();
    let (how, at) = (ACPI_RESET_HOW.load(Ordering::Acquire), ACPI_RESET_AT.load(Ordering::Relaxed));
    if how != 0 {
        match how & !0xFF {
            RESET_BY_PORT => outb(at as u16, how as u8),
            _ => unsafe { (at as *mut u8).write_volatile(how as u8) },
        }
        for _ in 0..100_000 {
            core::hint::spin_loop();
        }
    }
    outb(0xCF9, 0x02);
    outb(0xCF9, 0x06);
    for _ in 0..100_000 {
        core::hint::spin_loop();
    }
    outb(0x64, 0xFE);
    for _ in 0..100_000 {
        core::hint::spin_loop();
    }
    // Still here: load an empty IDT and trap. With no handler reachable the CPU triple-faults.
    let null_idt = [0u16; 5];
    unsafe { asm!("lidt [{}]", "int3", in(reg) &null_idt, options(nostack)) }
    halt_forever()
}
