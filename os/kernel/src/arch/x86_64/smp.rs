//! SMP bring-up: MADT -> core roles -> real-mode trampoline at 0x8000 -> INIT, SIPI, SIPI ->
//! every core on the kernel's tables, with the boot identity map gone before RT work starts.
//!
//! Every started core comes up as an OsJit core. Hard-RT threads are created and destroyed at
//! run time (`sched::rt`), each on a core it takes from the OS for as long as it lives, with
//! its SMT siblings parked, co-running or left to the OS as its `SmtPolicy` says. With SMT off
//! for the whole machine (`BOOT_FLAG_DISABLE_SMT`) only one logical CPU of each physical core
//! is ever started.

use super::percpu::{self, cpu, CPU_LOCALS};
use super::{apic, cpu_power, cpuid, gdt, idt, init_core_state, reload_cr3, time};
use crate::mm::{self, vmm};
use crate::sched;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use makepad_os_core::abi::{BootInfo, BOOT_FLAG_DISABLE_SMT, BOOT_FLAG_KVM, BOOT_FLAG_NO_LOW_PAGES, PHYS_AP_MAILBOX, PHYS_AP_TRAMPOLINE, PHYS_LOW_RESERVED_END};
use makepad_os_core::acpi::{self, MadtInfo};
use makepad_os_core::hal::CoreRole;
use makepad_os_core::rt::{plan_boot_cores, smt_split, CoreClass, CpuRuntimeState};
use makepad_os_core::safe_hw::poll_bounded;
use makepad_os_core::slab::MAX_CPUS;

const AP_STACK_SIZE: usize = 64 << 10;

// The AP trampoline: 16-bit real mode -> 32-bit protected mode -> 64-bit long mode, assembled
// position-dependent for physical 0x8000. It reads its parameters from the mailbox at 0x8F00
// and never writes memory once paging is on: the identity map it runs from is read+execute.
// The GDT descriptors already carry the Accessed bit for the same reason (loading a segment
// would otherwise write it).
//
// The 16-bit real-mode (0x8000..0x8026) and 32-bit protected-mode (0x8026..0x8060) preamble is
// stored as a documented, self-tested machine-code constant (matching `kexec.rs`'s trampoline
// pattern) so Relax's 64-bit assembler stays strictly 64-bit while assembling the `.code64`
// tail (`ap_tramp_lm64` + GDT + GDTR) natively.
#[allow(dead_code)]
pub(crate) const AP_TRAMPOLINE_16_32: [u8; 96] = [
    // .code16 @ 0x8000..0x8026 (38 bytes)
    0xFA,                                           // cli
    0xFC,                                           // cld
    0x31, 0xC0,                                     // xorw %ax, %ax
    0x8E, 0xD8,                                     // movw %ax, %ds
    0xE4, 0x92,                                     // inb $0x92, %al
    0x0C, 0x02,                                     // orb $0x02, %al
    0x24, 0xFE,                                     // andb $0xFE, %al
    0xE6, 0x92,                                     // outb %al, $0x92
    0x66, 0x0F, 0x01, 0x16, 0xA0, 0x80,             // lgdtl ap_tramp_gdt_ptr (0x80A0)
    0x0F, 0x20, 0xC0,                               // movl %cr0, %eax
    0x66, 0x83, 0xC8, 0x01,                         // orl $1, %eax
    0x0F, 0x22, 0xC0,                               // movl %eax, %cr0
    0x66, 0xEA, 0x26, 0x80, 0x00, 0x00, 0x08, 0x00, // ljmpl $0x08, $0x8026 (ap_tramp_pm32)
    // .code32 @ 0x8026..0x8060 (58 bytes)
    0x66, 0xB8, 0x10, 0x00,                         // movw $0x10, %ax
    0x8E, 0xD8,                                     // movw %ax, %ds
    0x8E, 0xC0,                                     // movw %ax, %es
    0x8E, 0xD0,                                     // movw %ax, %ss
    0x0F, 0x20, 0xE0,                               // movl %cr4, %eax
    0x0D, 0xA0, 0x00, 0x00, 0x00,                   // orl $0xA0, %eax
    0x0F, 0x22, 0xE0,                               // movl %eax, %cr4
    0xA1, 0x00, 0x8F, 0x00, 0x00,                   // movl 0x8F00, %eax (ApBootMailbox::pml4_phys)
    0x0F, 0x22, 0xD8,                               // movl %eax, %cr3
    0xB9, 0x80, 0x00, 0x00, 0xC0,                   // movl $0xC0000080, %ecx
    0x0F, 0x32,                                     // rdmsr
    0x0D, 0x00, 0x09, 0x00, 0x00,                   // orl $0x900, %eax
    0x0F, 0x30,                                     // wrmsr
    0xB8, 0x33, 0x00, 0x01, 0x80,                   // movl $0x80010033, %eax
    0x0F, 0x22, 0xC0,                               // movl %eax, %cr0
    0xEA, 0x60, 0x80, 0x00, 0x00, 0x18, 0x00,       // ljmpl $0x18, $0x8060 (ap_tramp_lm64)
];

/// Expected byte length of the `.code64` tail (`ap_tramp_lm64..ap_trampoline_end`), placing
/// `ap_tramp_gdt` at `0x8080` and `ap_tramp_gdt_ptr` at `0x80A0`.
const AP_TRAMPOLINE_64_TAIL_LEN: usize = 70;

global_asm!(
    r#"
    .pushsection .rodata.ap_trampoline, "a"
    .balign 16
    .global ap_tramp_lm64
    .global ap_trampoline_end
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
    .long ap_tramp_gdt - ap_tramp_lm64 + 0x8060
ap_trampoline_end:
    .popsection
"#,
    options(att_syntax)
);

extern "C" {
    static ap_tramp_lm64: u8;
    static ap_trampoline_end: u8;
}

/// What the trampoline reads, at physical 0x8F00.
#[repr(C)]
struct ApBootMailbox {
    pml4_phys: u64,    // +0x00 (only the low 32 bits are loaded: the PML4 is below 4 GiB)
    ap_stack_top: u64, // +0x08
    ap_entry_va: u64,  // +0x10
    ap_core_id: u64,   // +0x18
}

const _: () = {
    assert!(PHYS_AP_TRAMPOLINE == 0x8000);
    assert!(PHYS_AP_MAILBOX == 0x8F00);
    assert!(core::mem::offset_of!(ApBootMailbox, pml4_phys) == 0x00);
    assert!(core::mem::offset_of!(ApBootMailbox, ap_stack_top) == 0x08);
    assert!(core::mem::offset_of!(ApBootMailbox, ap_entry_va) == 0x10);
    assert!(core::mem::offset_of!(ApBootMailbox, ap_core_id) == 0x18);
};

// The BSP publishes the trampoline inputs before SIPI. Only that AP's release
// of online acknowledges that it is now in high memory and done with the slot.
static MAILBOX_OWNER: AtomicU32 = AtomicU32::new(0);
static BARRIER_RELEASED: AtomicBool = AtomicBool::new(false);
/// Cores that left the boot barrier on the final page tables, by core id.
static SMP_READY: AtomicU64 = AtomicU64::new(0);
static SMP_DONE: AtomicBool = AtomicBool::new(false);

/// True once every core runs on the final page tables: from here on TLB shootdowns are sent.
pub fn smp_done() -> bool {
    SMP_DONE.load(Ordering::Acquire)
}

static SHUTDOWN_HALT: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_PARKED_MASK: AtomicU64 = AtomicU64::new(0);

pub fn shutdown_halt_requested() -> bool {
    SHUTDOWN_HALT.load(Ordering::Acquire)
}

/// Halts the calling core permanently in kernel text (no CR3 switch or low-memory stub).
pub fn park_this_core_forever() -> ! {
    super::cli();
    apic::timer_mask();
    if let Some(id) = percpu::core_id_checked() {
        if id < 64 {
            SHUTDOWN_PARKED_MASK.fetch_or(1u64 << id, Ordering::AcqRel);
        }
    }
    super::halt_forever()
}

/// Parks every other online core (OsJit, ParkedSibling, and HardRt) before `dev::quiesce()`.
/// Works from any calling core (not only core 0). Returns `(parked, expected)`.
pub fn park_other_cores_for_halt(timeout_ns: u64) -> (u32, u32) {
    if !smp_done() {
        return (0, 0);
    }
    let me = percpu::core_id();
    SHUTDOWN_HALT.store(true, Ordering::Release);
    let mut expected_mask = 0u64;
    for core in 0..percpu::cpu_count() {
        if core == me {
            continue;
        }
        let c = cpu(core);
        if !c.online.load(Ordering::Acquire) {
            continue;
        }
        if core < 64 {
            expected_mask |= 1u64 << core;
        }
        // Ask Hard-RT loops to stop cooperatively AND send VEC_HALT to every other online core
        // (Hard-RT cores run with IF=1; already-halted/faulted cores bound out cleanly).
        c.rt_stop_requested.store(true, Ordering::Release);
        apic::send_ipi(core, idt::VEC_HALT);
    }
    let expected = expected_mask.count_ones();
    if expected == 0 {
        return (0, 0);
    }
    let parked = || SHUTDOWN_PARKED_MASK.load(Ordering::Acquire) & expected_mask;
    let _ = poll_bounded(
        time::monotonic_ns, timeout_ns, u32::MAX, || Ok((parked() == expected_mask).then_some(())),
        || {
            vmm::service_shootdown();
            core::hint::spin_loop();
        },
    );
    (parked().count_ones(), expected)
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
        apic::set_overrides(&m.isos[..m.iso_count]);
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
        // Copy the 16/32-bit preamble + natively assembled 64-bit tail to its fixed low page.
        let (tail_start, tail_end) = (&raw const ap_tramp_lm64 as usize, &raw const ap_trampoline_end as usize);
        let tail_len = tail_end - tail_start;
        assert_eq!(tail_len, AP_TRAMPOLINE_64_TAIL_LEN, "AP trampoline 64-bit tail layout shifted");
        let total = AP_TRAMPOLINE_16_32.len() + tail_len;
        assert!(total <= (PHYS_AP_MAILBOX - PHYS_AP_TRAMPOLINE) as usize, "AP trampoline overruns its mailbox");
        unsafe {
            let dst = mm::phys_to_virt(PHYS_AP_TRAMPOLINE);
            core::ptr::copy_nonoverlapping(AP_TRAMPOLINE_16_32.as_ptr(), dst, AP_TRAMPOLINE_16_32.len());
            core::ptr::copy_nonoverlapping(tail_start as *const u8, dst.add(AP_TRAMPOLINE_16_32.len()), tail_len);
        }
    }

    let mut waiting = 0u64;
    for core in 1..count {
        match start_ap(bi, core) {
            ApStart::Online => waiting |= 1 << core,
            ApStart::NoMemory => kprintln!("[smp] core {} (apic {}) did not start: no memory for its stacks", core, cpu(core).apic_id.load(Ordering::Relaxed)),
            ApStart::Silent => {
                // The low page and the mailbox stay with a core that may yet run from them:
                // nobody else is started through them, and no kexec trampoline goes there.
                LOW_PAGES_OK.store(false, Ordering::Release);
                kprintln!("[smp] core {} (apic {}) did not answer its start-up and was put back to INIT; no further core is started and kexec is refused",
                    core, cpu(core).apic_id.load(Ordering::Relaxed));
                break;
            }
        }
    }

    // Drop the boot identity map. Every started AP is spinning at the barrier in kernel text,
    // so none of them still runs from low memory.
    vmm::drop_identity_map();
    BARRIER_RELEASED.store(true, Ordering::Release);
    let _ = poll_bounded(
        time::monotonic_ns, 1_000_000_000, u32::MAX,
        || Ok((SMP_READY.load(Ordering::Acquire) == waiting).then_some(())),
        core::hint::spin_loop,
    );
    // A core still on the boot tables could use mappings nobody will tell it are gone.
    let stuck = waiting & !SMP_READY.load(Ordering::Acquire);
    for core in (1..count).filter(|core| stuck >> core & 1 != 0) {
        kprintln!("[smp] core {} never left the boot barrier and was put back to INIT", core);
        stop_ap(core);
    }
    let started = 1 + (waiting & !stuck).count_ones();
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
    if started < count {
        kprintln!("[smp] DEGRADED: {} of {} cores did not come up; the machine runs on the others", count - started, count);
    }
    if plan.disabled_count == 0 {
        kprintln!("[smp] {} of {} cores online, all OsJit, identity map dropped", started, count);
    } else {
        kprintln!("[smp] {} of {} cores online, all OsJit, {} SMT siblings disabled, identity map dropped", started, count, plan.disabled_count);
    }
}

enum ApStart {
    Online,
    NoMemory,
    /// It never said it left the trampoline.
    Silent,
}

/// Puts a core that went wrong during bring-up back into its wait for a start-up IPI, where it
/// executes nothing. Its stacks stay allocated: it may have been using them until now.
fn stop_ap(core: u32) {
    apic::send_init(cpu(core).apic_id.load(Ordering::Relaxed));
    time::delay_us(10_000);
    cpu(core).online.store(false, Ordering::Release);
}

fn start_ap(bi: &BootInfo, core: u32) -> ApStart {
    let c = cpu(core);
    let apic_id = c.apic_id.load(Ordering::Relaxed);
    let Some(stack) = vmm::alloc_kstack(AP_STACK_SIZE) else { return ApStart::NoMemory };
    if !gdt::prepare_ap_stacks(core) {
        vmm::free_kstack(stack, AP_STACK_SIZE);
        return ApStart::NoMemory;
    }
    c.kernel_stack_top.store(stack, Ordering::Relaxed);

    // SAFETY: the previous AP acknowledged leaving the trampoline. No AP
    // writes to this mailbox and the new one cannot read it until SIPI.
    unsafe {
        mailbox().write_volatile(ApBootMailbox {
            pml4_phys: bi.pml4_phys,
            ap_stack_top: stack,
            ap_entry_va: ap_rust_entry as *const () as u64,
            ap_core_id: u64::from(core),
        });
    }
    MAILBOX_OWNER.store(core, Ordering::Release);
    let page = (PHYS_AP_TRAMPOLINE >> 12) as u8;
    apic::send_init(apic_id);
    time::delay_us(10_000);
    let start = time::monotonic_ns();
    apic::send_startup(apic_id, page);
    let mut retried = false;
    let ready = poll_bounded(
        time::monotonic_ns, 500_000_000, u32::MAX,
        || {
            if c.online.load(Ordering::Acquire) {
                return Ok(Some(()));
            }
            if !retried && time::monotonic_ns().wrapping_sub(start) >= 100_000_000 {
                retried = true;
                apic::send_startup(apic_id, page);
            }
            Ok(None)
        },
        core::hint::spin_loop,
    );
    if ready.is_err() && !c.online.load(Ordering::Acquire) {
        // Should it reach the kernel before INIT stops it, it finds itself disowned and halts.
        MAILBOX_OWNER.store(0, Ordering::Release);
        stop_ap(core);
        return ApStart::Silent;
    }
    ApStart::Online
}

/// First Rust code of an application processor, on its own stack, still on the trampoline's
/// GDT and with interrupts off.
extern "C" fn ap_rust_entry(core_id: u64) -> ! {
    let core = core_id as u32;
    if MAILBOX_OWNER.load(Ordering::Acquire) != core || core == 0 {
        super::halt_forever();
    }
    let c = cpu(core);
    init_core_state(false);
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
    if apic::local_apic_id() != c.apic_id.load(Ordering::Relaxed) {
        super::halt_forever();
    }
    c.online.store(true, Ordering::Release);

    // Later APs each get a full INIT/SIPI window. A processor waiting here
    // cannot run the scheduler until the BSP has removed the identity map.
    if poll_bounded(
        time::monotonic_ns, u64::from(percpu::cpu_count()) * 1_000_000_000, u32::MAX,
        || Ok(BARRIER_RELEASED.load(Ordering::Acquire).then_some(())),
        core::hint::spin_loop,
    ).is_err() {
        // The boot core stops this one when it gets to the barrier without its answer.
        super::halt_forever();
    }
    reload_cr3(); // forget the identity map on this core too
    SMP_READY.fetch_or(1 << core, Ordering::AcqRel);

    // Every core starts as an OsJit core; a Hard-RT thread takes one later through its idle
    // loop (`sched::rt`), and gives it back.
    c.core_class.store(detect_core_class(), Ordering::Relaxed);
    cpu_power::init_ap();
    sched::init_ap(core);
    apic::timer_enable_oneshot(sched::futex::next_deadline_ns());
    sched::ap_idle_loop()
}
