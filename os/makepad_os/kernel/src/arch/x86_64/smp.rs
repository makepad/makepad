//! SMP bring-up: MADT -> core roles -> real-mode trampoline at 0x8000 -> INIT, SIPI, SIPI ->
//! every core on the kernel's tables, with the boot identity map gone before RT work starts.
//!
//! Every started core comes up as an OsJit core. Hard-RT threads are created and destroyed at
//! run time (`sched::rt`), each on a core it takes from the OS for as long as it lives, with
//! its SMT siblings parked, co-running or left to the OS as its `SmtPolicy` says. With SMT off
//! for the whole machine (`BOOT_FLAG_DISABLE_SMT`) only one logical CPU of each physical core
//! is ever started.

use super::percpu::{self, cpu, CPU_LOCALS};
use super::{apic, cpuid, gdt, idt, init_cpu_state, reload_cr3, time};
use crate::mm::{self, vmm};
use crate::sched;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use makepad_os_core::abi::{BootInfo, BOOT_FLAG_DISABLE_SMT, BOOT_FLAG_KVM, BOOT_FLAG_NO_LOW_PAGES, PHYS_AP_MAILBOX, PHYS_AP_TRAMPOLINE, PHYS_LOW_RESERVED_END};
use makepad_os_core::acpi::{self, MadtInfo};
use makepad_os_core::hal::CoreRole;
use makepad_os_core::rt::{plan_boot_cores, smt_split, CoreClass, CpuRuntimeState};
use makepad_os_core::slab::MAX_CPUS;

pub const PREEMPT_TICK_MS: u64 = 4;
const AP_STACK_SIZE: usize = 64 << 10;

// The AP trampoline: 16-bit real mode -> 32-bit protected mode -> 64-bit long mode, assembled
// position-dependent for physical 0x8000. It reads its parameters from the mailbox at 0x8F00
// and never writes memory once paging is on: the identity map it runs from is read+execute.
// The GDT descriptors already carry the Accessed bit for the same reason (loading a segment
// would otherwise write it).
global_asm!(
    r#"
    .pushsection .rodata.ap_trampoline, "a"
    .balign 16
    .global ap_trampoline_start
    .global ap_trampoline_end
    .code16
ap_trampoline_start:
    cli
    cld
    xorw %ax, %ax
    movw %ax, %ds
    inb $0x92, %al
    orb $0x02, %al
    andb $0xFE, %al
    outb %al, $0x92
    lgdtl ap_tramp_gdt_ptr - ap_trampoline_start + 0x8000
    movl %cr0, %eax
    orl $1, %eax
    movl %eax, %cr0
    ljmpl $0x08, $(ap_tramp_pm32 - ap_trampoline_start + 0x8000)
    .code32
ap_tramp_pm32:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movl %cr4, %eax
    orl $0xA0, %eax
    movl %eax, %cr4
    movl 0x8F00, %eax
    movl %eax, %cr3
    movl $0xC0000080, %ecx
    rdmsr
    orl $0x900, %eax
    wrmsr
    movl $0x80010033, %eax
    movl %eax, %cr0
    ljmpl $0x18, $(ap_tramp_lm64 - ap_trampoline_start + 0x8000)
    .code64
ap_tramp_lm64:
    movq 0x8F08, %rsp
    movq 0x8F18, %rdi
    movq 0x8F10, %rax
    xorl %ebp, %ebp
    pushq $0
    jmpq *%rax
    .balign 8
ap_tramp_gdt:
    .quad 0
    .quad 0x00CF9B000000FFFF
    .quad 0x00CF93000000FFFF
    .quad 0x00AF9B000000FFFF
ap_tramp_gdt_ptr:
    .word 31
    .long ap_tramp_gdt - ap_trampoline_start + 0x8000
ap_trampoline_end:
    .code64
    .popsection
"#,
    options(att_syntax)
);

extern "C" {
    static ap_trampoline_start: u8;
    static ap_trampoline_end: u8;
}

/// What the trampoline reads, at physical 0x8F00.
#[repr(C)]
struct ApBootMailbox {
    pml4_phys: u64,    // +0x00 (only the low 32 bits are loaded: the PML4 is below 4 GiB)
    ap_stack_top: u64, // +0x08
    ap_entry_va: u64,  // +0x10
    ap_core_id: u64,   // +0x18
    ap_ready: u32,     // +0x20
}

static BARRIER_RELEASED: AtomicBool = AtomicBool::new(false);
static SMP_READY_COUNT: AtomicU32 = AtomicU32::new(0);
static SMP_DONE: AtomicBool = AtomicBool::new(false);

/// True once every core runs on the final page tables: from here on TLB shootdowns are sent.
pub fn smp_done() -> bool {
    SMP_DONE.load(Ordering::Acquire)
}

fn mailbox() -> *mut ApBootMailbox {
    mm::phys_to_virt(PHYS_AP_MAILBOX) as *mut ApBootMailbox
}

fn read_madt(bi: &BootInfo) -> Option<MadtInfo> {
    if bi.acpi_rsdp_phys == 0 {
        return None;
    }
    unsafe { acpi::parse_madt_from_rsdp(bi.acpi_rsdp_phys, super::acpi_reader()) }.ok()
}

/// Logical CPUs that were found and deliberately not started (SMT off for the whole machine),
/// by APIC id; `cpu_topology` reports them as `DisabledSmt`.
static DISABLED_APIC: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];
static DISABLED_COUNT: AtomicU32 = AtomicU32::new(0);
/// `smt_shift()` as bring-up measured it on the boot core.
static SMT_SHIFT: AtomicU32 = AtomicU32::new(0);
/// The low pages may hold the AP and kexec trampolines. Set once during bring-up.
static LOW_PAGES_OK: AtomicBool = AtomicBool::new(false);

/// How many logical CPUs were left down because SMT is off.
#[cfg(feature = "selftest")]
pub fn parked_count() -> u32 {
    DISABLED_COUNT.load(Ordering::Acquire)
}

/// `(apic_id, phys_core_id, smt_idx)` of each logical CPU left down because SMT is off.
pub fn disabled_cpus() -> impl Iterator<Item = (u32, u32, u8)> {
    let shift = SMT_SHIFT.load(Ordering::Acquire);
    DISABLED_APIC[..DISABLED_COUNT.load(Ordering::Acquire) as usize].iter().map(move |a| {
        let apic = a.load(Ordering::Relaxed);
        let (phys, smt) = smt_split(apic, shift);
        (apic, phys, smt)
    })
}

/// False on a machine whose firmware would not give the kernel `[0x8000, 0xA000)`: no other
/// core was started there, and a kexec (whose trampoline lives in the same pages) is refused.
pub fn low_pages_ok() -> bool {
    LOW_PAGES_OK.load(Ordering::Acquire)
}

/// The kernel's own check before it writes a trampoline to low memory: the loader must not
/// have flagged the pages, and the memory map must show all of them as RAM handed to the
/// kernel. (The `makepad-kvm` monitor keeps them reserved for exactly this.)
fn low_pages_usable(bi: &BootInfo) -> bool {
    if bi.boot_flags & BOOT_FLAG_NO_LOW_PAGES != 0 {
        return false;
    }
    if bi.boot_flags & BOOT_FLAG_KVM != 0 {
        return true;
    }
    makepad_os_core::uefi_map::range_is_kernel_ram(mm::memory_map(bi), PHYS_AP_TRAMPOLINE, PHYS_LOW_RESERVED_END)
}

/// How many low bits of an APIC id number the threads of one core: CPUID leaf 0xB, level 0.
/// 0 when the CPU has no such leaf or one thread per core: then no two CPUs share a core.
pub fn smt_shift() -> u32 {
    if cpuid(0, 0).0 < 0xB {
        return 0;
    }
    let (eax, ebx, ecx, _) = cpuid(0xB, 0);
    // Level 0 must be the SMT level (type 1) and report at least one logical CPU.
    if ebx & 0xFFFF == 0 || (ecx >> 8) & 0xFF != 1 {
        return 0;
    }
    eax & 0x1F
}

/// This CPU's class from CPUID leaf 0x1A on a hybrid part (Intel P-core: Big, E-core:
/// Little); `Any` on every other CPU.
fn detect_core_class() -> u8 {
    const HYBRID: u32 = 1 << 15;
    if cpuid(0, 0).0 < 0x1A || cpuid(7, 0).3 & HYBRID == 0 {
        return CoreClass::Any as u8;
    }
    match cpuid(0x1A, 0).0 >> 24 {
        0x20 => CoreClass::Little as u8,
        0x40 => CoreClass::Big as u8,
        _ => CoreClass::Any as u8,
    }
}

/// Starts every other enabled core from the MADT; all of them, the boot core included, run
/// the OS and the JIT until a Hard-RT thread takes one (`sched::rt`). With SMT off for the
/// whole machine (`BOOT_FLAG_DISABLE_SMT`) one logical CPU per physical core is started.
pub fn bring_up(bi: &BootInfo) {
    let bsp_apic = apic::local_apic_id();
    let madt = read_madt(bi);
    if let Some(m) = &madt {
        for io in &m.ioapics[..m.ioapic_count] {
            match apic::init_ioapic(u64::from(io.phys_addr), io.gsi_base) {
                Ok(pins) => kprintln!("[smp] ioapic at {:#x}: {} pins from interrupt {}, all masked", io.phys_addr, pins, io.gsi_base),
                Err(e) => kprintln!("[smp] ioapic at {:#x} not mapped: {:?}", io.phys_addr, e),
            }
        }
    }
    if apic::device_irq_target().is_none() {
        kprintln!("[smp] warning: the boot core's APIC id is {}; no device interrupt can name it, so none is routed", bsp_apic);
    }

    let low_pages = low_pages_usable(bi);
    LOW_PAGES_OK.store(low_pages, Ordering::Release);
    let shift = smt_shift();
    SMT_SHIFT.store(shift, Ordering::Release);
    let smt_off = bi.boot_flags & BOOT_FLAG_DISABLE_SMT != 0;
    let enabled = madt.as_ref().map_or(&[][..], |m| &m.cpus[..m.cpu_count]).iter().filter(|c| c.enabled).map(|c| c.apic_id);
    let plan = if low_pages {
        plan_boot_cores(bsp_apic, enabled, shift, smt_off)
    } else {
        kprintln!(
            "[smp] the low pages at {:#x} are not the kernel's ({}): no other core is started and kexec is refused",
            PHYS_AP_TRAMPOLINE,
            if bi.boot_flags & BOOT_FLAG_NO_LOW_PAGES != 0 { "the loader could not allocate them" } else { "the memory map does not list them as RAM" }
        );
        plan_boot_cores(bsp_apic, core::iter::empty(), 0, false)
    };
    for (i, &(position, apic)) in plan.disabled[..plan.disabled_count].iter().enumerate() {
        DISABLED_APIC[i].store(apic, Ordering::Relaxed);
        kprintln!("[smp] cpu {} (apic {}) not started: SMT is off (smt=off)", position, apic);
    }
    DISABLED_COUNT.store(plan.disabled_count as u32, Ordering::Release);
    if plan.dropped != 0 {
        kprintln!("[smp] {} CPUs beyond the {} this kernel runs are not started", plan.dropped, MAX_CPUS);
    }

    // Core ids: the boot core is 0, the others follow in MADT order. Every core starts OsJit.
    let count = plan.count as u32;
    for core in 0..plan.count {
        let c = &CPU_LOCALS[core];
        if core != 0 {
            c.apic_id.store(plan.apic[core], Ordering::Relaxed);
            c.core_id.store(core as u32, Ordering::Relaxed);
        }
        c.phys_core_id.store(plan.phys[core], Ordering::Relaxed);
        c.smt_idx.store(plan.smt_idx[core], Ordering::Relaxed);
        c.role.store(CoreRole::OsJit as u8, Ordering::Relaxed);
        c.runtime_state.store(CpuRuntimeState::OsJit as u8, Ordering::Relaxed);
    }
    CPU_LOCALS[0].core_class.store(detect_core_class(), Ordering::Relaxed);
    percpu::set_cpu_count(count);

    if count > 1 {
        // Copy the trampoline to its fixed low page, through the direct map.
        let (start, end) = (&raw const ap_trampoline_start as usize, &raw const ap_trampoline_end as usize);
        assert!(end - start <= (PHYS_AP_MAILBOX - PHYS_AP_TRAMPOLINE) as usize, "AP trampoline overruns its mailbox");
        unsafe { core::ptr::copy_nonoverlapping(start as *const u8, mm::phys_to_virt(PHYS_AP_TRAMPOLINE), end - start) };
    }

    let mut started = 1u32;
    for core in 1..count {
        if start_ap(bi, core) {
            started += 1;
        } else {
            kprintln!("[smp] core {} (apic {}) did not start", core, cpu(core).apic_id.load(Ordering::Relaxed));
        }
    }

    // Drop the boot identity map. Every started AP is spinning at the barrier in kernel text,
    // so none of them still runs from low memory.
    vmm::drop_identity_map();
    BARRIER_RELEASED.store(true, Ordering::Release);
    while SMP_READY_COUNT.load(Ordering::Acquire) != started - 1 {
        core::hint::spin_loop();
    }
    SMP_DONE.store(true, Ordering::Release);
    for core in 0..count {
        let c = cpu(core);
        kprintln!(
            "[smp] core {} apic {} phys {} smt {} class {} {}",
            core,
            c.apic_id.load(Ordering::Relaxed),
            c.phys_core_id.load(Ordering::Relaxed),
            c.smt_idx.load(Ordering::Relaxed),
            c.core_class.load(Ordering::Relaxed),
            if c.online.load(Ordering::Acquire) { "OsJit" } else { "down" }
        );
    }
    if plan.disabled_count == 0 {
        kprintln!("[smp] {} of {} cores online, all OsJit, identity map dropped", started, count);
    } else {
        kprintln!("[smp] {} of {} cores online, all OsJit, {} SMT siblings disabled, identity map dropped", started, count, plan.disabled_count);
    }
}

fn start_ap(bi: &BootInfo, core: u32) -> bool {
    let c = cpu(core);
    let apic_id = c.apic_id.load(Ordering::Relaxed);
    let (Some(stack), Some(ist1), Some(ist2)) =
        (vmm::alloc_kstack(AP_STACK_SIZE), vmm::alloc_kstack(gdt::FAULT_STACK_SIZE), vmm::alloc_kstack(gdt::NMI_STACK_SIZE))
    else {
        return false;
    };
    c.kernel_stack_top.store(stack, Ordering::Relaxed);
    c.fault_stack_top.store(ist1, Ordering::Relaxed);
    c.nmi_stack_top.store(ist2, Ordering::Relaxed);

    unsafe {
        mailbox().write_volatile(ApBootMailbox {
            pml4_phys: bi.pml4_phys,
            ap_stack_top: stack,
            ap_entry_va: ap_rust_entry as *const () as u64,
            ap_core_id: u64::from(core),
            ap_ready: 0,
        });
    }
    let ready = || unsafe { (&raw const (*mailbox()).ap_ready).read_volatile() != 0 };
    let wait_ready = |ms: u64| {
        let deadline = time::monotonic_ns() + ms * 1_000_000;
        while time::monotonic_ns() < deadline {
            if ready() {
                return true;
            }
            core::hint::spin_loop();
        }
        ready()
    };

    let page = (PHYS_AP_TRAMPOLINE >> 12) as u8;
    apic::send_init(apic_id);
    time::delay_us(10_000);
    apic::send_startup(apic_id, page);
    if wait_ready(100) {
        return true;
    }
    apic::send_startup(apic_id, page);
    wait_ready(400)
}

/// First Rust code of an application processor, on its own stack, still on the trampoline's
/// GDT and with interrupts off.
extern "C" fn ap_rust_entry(core_id: u64) -> ! {
    let core = core_id as u32;
    let c = cpu(core);
    init_cpu_state();
    unsafe {
        gdt::init(
            core,
            c.kernel_stack_top.load(Ordering::Relaxed),
            c.fault_stack_top.load(Ordering::Relaxed),
            c.nmi_stack_top.load(Ordering::Relaxed),
        );
    }
    idt::load();
    percpu::install(core, c.apic_id.load(Ordering::Relaxed));
    apic::init_local();
    c.online.store(true, Ordering::Release);
    unsafe { (&raw mut (*mailbox()).ap_ready).write_volatile(1) };

    while !BARRIER_RELEASED.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    reload_cr3(); // forget the identity map on this core too
    SMP_READY_COUNT.fetch_add(1, Ordering::AcqRel);

    // Every core starts as an OsJit core; a Hard-RT thread takes one later through its idle
    // loop (`sched::rt`), and gives it back.
    c.core_class.store(detect_core_class(), Ordering::Relaxed);
    sched::init_ap(core);
    apic::timer_start_periodic(PREEMPT_TICK_MS);
    sched::ap_idle_loop()
}
