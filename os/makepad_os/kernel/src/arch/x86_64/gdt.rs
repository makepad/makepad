//! Per-CPU 64-bit GDT and TSS. Selectors: 0x08 kernel code, 0x10 kernel data, 0x18 TSS.
//! IST1 is the 64 KiB fault stack (#DF, #GP, #PF); IST2 the 16 KiB NMI/watchdog stack.

use super::RacyCell;
use core::arch::asm;
use makepad_os_core::slab::MAX_CPUS;

pub const KERNEL_CS: u16 = 0x08;
pub const KERNEL_DS: u16 = 0x10;
pub const TSS_SEL: u16 = 0x18;
pub const FAULT_STACK_SIZE: usize = 64 << 10;
pub const NMI_STACK_SIZE: usize = 16 << 10;

#[repr(C, packed(4))]
struct Tss {
    reserved0: u32,
    rsp: [u64; 3],
    reserved1: u64,
    ist: [u64; 7],
    reserved2: u64,
    reserved3: u16,
    iomap_base: u16,
}
const _: () = assert!(core::mem::size_of::<Tss>() == 104);

#[repr(C, align(64))]
struct CpuTables {
    gdt: [u64; 5],
    tss: Tss,
}

impl CpuTables {
    const fn new() -> Self {
        Self { gdt: [0; 5], tss: Tss { reserved0: 0, rsp: [0; 3], reserved1: 0, ist: [0; 7], reserved2: 0, reserved3: 0, iomap_base: 104 } }
    }
}

static TABLES: [RacyCell<CpuTables>; MAX_CPUS] = [const { RacyCell::new(CpuTables::new()) }; MAX_CPUS];

#[repr(C, align(16))]
struct Stack<const N: usize>([u8; N]);

// The boot core's interrupt stacks: needed before there is a frame allocator.
static BSP_FAULT_STACK: RacyCell<Stack<FAULT_STACK_SIZE>> = RacyCell::new(Stack([0; FAULT_STACK_SIZE]));
static BSP_NMI_STACK: RacyCell<Stack<NMI_STACK_SIZE>> = RacyCell::new(Stack([0; NMI_STACK_SIZE]));

pub fn bsp_fault_stack_top() -> u64 {
    BSP_FAULT_STACK.get() as u64 + FAULT_STACK_SIZE as u64
}

pub fn bsp_nmi_stack_top() -> u64 {
    BSP_NMI_STACK.get() as u64 + NMI_STACK_SIZE as u64
}

/// Read-only `(base, limit)` descriptor for `core_id`'s GDT (used by VMX host-state setup).
pub fn gdt_desc(core_id: u32) -> (u64, u16) {
    let t = unsafe { &*TABLES[core_id as usize].get() };
    (t.gdt.as_ptr() as u64, (core::mem::size_of::<[u64; 5]>() - 1) as u16)
}

/// Read-only `(base, limit)` descriptor for `core_id`'s TSS (used by VMX host-state setup).
pub fn tss_desc(core_id: u32) -> (u64, u16) {
    let t = unsafe { &*TABLES[core_id as usize].get() };
    (&raw const t.tss as u64, (core::mem::size_of::<Tss>() - 1) as u16)
}

/// Reloads `core_id`'s GDTR base and limit (Intel VM-exit resets the host GDTR limit to 0xFFFF).
pub fn reload_gdtr(core_id: u32) {
    let (base, limit) = gdt_desc(core_id);
    let ptr = DescriptorPointer { limit, base };
    unsafe { asm!("lgdt [{}]", in(reg) &ptr, options(readonly, nostack, preserves_flags)) }
}

#[repr(C, packed)]
struct DescriptorPointer {
    limit: u16,
    base: u64,
}

/// Builds and loads this core's GDT and TSS, reloads every segment register and the task
/// register. FS and GS are loaded with the null selector, which clears their bases: the caller
/// installs `GS_BASE` after this, never before.
///
/// # Safety
/// Once per core, with interrupts off, on that core. The stacks must be mapped.
pub unsafe fn init(core_id: u32, rsp0: u64, ist1_top: u64, ist2_top: u64) {
    let t = &mut *TABLES[core_id as usize].get();
    t.tss.rsp[0] = rsp0;
    t.tss.ist[0] = ist1_top;
    t.tss.ist[1] = ist2_top;
    let tss_base = &raw const t.tss as u64;
    let tss_limit = core::mem::size_of::<Tss>() as u64 - 1;
    t.gdt[0] = 0;
    t.gdt[1] = 0x00AF_9A00_0000_FFFF; // 64-bit code, ring 0
    t.gdt[2] = 0x00CF_9200_0000_FFFF; // data, ring 0
    // 16-byte available 64-bit TSS descriptor (type 0x9); `ltr` marks it busy.
    t.gdt[3] = tss_limit | (tss_base & 0xFF_FFFF) << 16 | 0x89 << 40 | ((tss_base >> 24) & 0xFF) << 56;
    t.gdt[4] = tss_base >> 32;

    let ptr = DescriptorPointer { limit: (core::mem::size_of::<[u64; 5]>() - 1) as u16, base: t.gdt.as_ptr() as u64 };
    asm!(
        "lgdt [{ptr}]",
        // Far return to reload CS.
        "push {cs}",
        "lea {tmp}, [rip + 2f]",
        "push {tmp}",
        ".byte 0x48, 0xCB", // retfq
        "2:",
        "mov ds, {ds:x}",
        "mov es, {ds:x}",
        "mov ss, {ds:x}",
        "mov fs, {zero:x}",
        "mov gs, {zero:x}",
        "ltr {tr:x}",
        ptr = in(reg) &ptr,
        cs = const KERNEL_CS as u64,
        tmp = out(reg) _,
        ds = in(reg) KERNEL_DS as u64,
        zero = in(reg) 0u64,
        tr = in(reg) TSS_SEL as u64,
        options(preserves_flags),
    );
}
