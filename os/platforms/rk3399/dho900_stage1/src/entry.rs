//! Physical entry runs stackless until translations and the higher-half stack exist.
use core::arch::global_asm;
use dho900_stage1::{MMIO_START, TRUSTZONE_BASE, TRUSTZONE_END};
use makepad_os_core::arm64::{
    self, PteFlags, DESC_AP_RO, DESC_TABLE_OR_PAGE, DESC_VALID, IMAGE_FLAGS_4K_ANYWHERE, MAIR_EL1_VALUE,
    SCTLR_EL1_MMU_OFF, SCTLR_EL1_MMU_ON,
};

#[repr(C, align(4096))]
struct Stage1Tables {
    // L0, L1, then four consecutive L2 pages indexed by PA >> 21.
    low: [[u64; 512]; 6],
    // L0, L1, L2, L3.
    high: [[u64; 512]; 4],
}
static mut TABLES: Stage1Tables = Stage1Tables {
    low: [[0; 512]; 6],
    high: [[0; 512]; 4],
};

#[repr(C, align(16))]
struct Stack([u8; 65536]);
static mut STAGE1_STACK: Stack = Stack([0; 65536]);

// At levels 0..2 a table link has no leaf permissions. Bit 7 is ignored in
// a 4 KiB table link. Mark links RO for the shared leaf-descriptor W^X check.
const LINK: u64 = DESC_VALID | DESC_TABLE_OR_PAGE | DESC_AP_RO;
const _: () = assert!(!arm64::desc_is_wx(LINK));
const _: () = assert!(core::mem::size_of::<Stage1Tables>() == 10 * 4096);

global_asm!(r#"
    .macro MKP_DROP_TO_EL1
        mrs x0, CurrentEL
        cmp x0, #(2 << 2)
        b.ne 99f
        // RW=1 (AArch64 EL1), preserve APK/API if set, clear TGE and EL2/S2 traps.
        // On CPUs without FEAT_E2H0 (Apple M4 / ARMv9.2+), E2H (bit 34) is RES1 and stays 1.
        mrs x0, hcr_el2
        and x0, x0, #(3 << 40)
        orr x0, x0, #(1 << 31)
        msr hcr_el2, x0
        isb
        mrs x1, hcr_el2
        msr cntvoff_el2, xzr
        tbz x1, #34, 96f
        // E2H == 1 (VHE layout)
        mov x0, #0xc03
        msr cnthctl_el2, x0
        mov x0, #(3 << 20)
        mrs x2, id_aa64pfr1_el1
        ubfx x2, x2, #24, #4
        cbz x2, 95f
        orr x0, x0, #(3 << 24)
    95: msr cptr_el2, x0
        b 97f
    96: // E2H == 0 (non-VHE layout)
        mov x0, #3
        msr cnthctl_el2, x0
        mov x0, #0x33ff
        msr cptr_el2, x0
    97: // HSTR_EL2 is UNDEFINED on AArch64-only EL1 CPUs (Apple Silicon).
        mrs x0, id_aa64pfr0_el1
        ubfx x2, x0, #4, #4
        cmp x2, #2
        b.ne 94f
        msr hstr_el2, xzr
    94: ubfx x0, x0, #24, #4
        cbz x0, 98f
        mrs x0, S3_4_C12_C9_5
        orr x0, x0, #0xf
        msr S3_4_C12_C9_5, x0
        isb
    98: msr vttbr_el2, xzr
        ldr x0, ={sctlr_off}
        tbz x1, #34, 93f
        msr S3_5_C1_C0_0, x0
        b 92f
    93: msr sctlr_el1, x0
    92: mov x0, #0x3c5
        msr spsr_el2, x0
        adr x0, 99f
        msr elr_el2, x0
        isb
        eret
    99:
        ldr x0, ={sctlr_off}
        msr sctlr_el1, x0
        mov x0, #(3 << 20)
        msr cpacr_el1, x0
        msr daifset, #0xf
        isb
    .endm

    .macro MKP_INVAL_RANGE
        mrs x3, ctr_el0
        ubfx x3, x3, #16, #4
        mov x4, #4
        lsl x4, x4, x3
        sub x5, x4, #1
        bic x0, x0, x5
    97:
        dc ivac, x0
        add x0, x0, x4
        cmp x0, x1
        b.lo 97b
        dsb sy
    .endm


    .pushsection .head.text,"ax"
    .global _head
_head:
    b _start
    .long 0
    .quad 0
    .quad __image_size
    .quad {image_flags}
    .quad 0, 0, 0
    .long 0x644d5241
    .long 0
    .popsection

    .pushsection .text._start,"ax"
    .global _start
_start:
    mov x19, x0
    adr x20, _head
    msr daifset, #0xf
    mrs x0, mpidr_el1
    ubfx x1, x0, #32, #8
    cbnz x1, .Lpark
    tst x0, #0xffffff
    b.ne .Lpark
    MKP_DROP_TO_EL1

    // Reject loads crossing an unmapped/device block before touching BSS.
    tst x20, #0xfff
    b.ne .Lpark
    lsr x0, x20, #32
    cbnz x0, .Lpark
    ldr x0, =__image_size
    add x22, x20, x0
    ldr x0, ={mmio}
    cmp x22, x0
    b.hi .Lpark
    ldr x0, ={tz_end}
    cmp x20, x0
    b.hs .Lbss
    ldr x0, ={tz_base}
    cmp x22, x0
    b.hi .Lpark

.Lbss:
    adrp x23, __bss_start
    add x23, x23, :lo12:__bss_start
    adrp x24, __bss_end
    add x24, x24, :lo12:__bss_end
    mov x0, x23
    mov x1, x24
    MKP_INVAL_RANGE
    mov x0, x23
.Lzero:
    stp xzr, xzr, [x0], #16
    cmp x0, x24
    b.lo .Lzero
    dsb sy

    adrp x21, {tables}
    add x21, x21, :lo12:{tables}
    add x1, x21, #4096
    add x0, x1, #{link}
    str x0, [x21]
    add x2, x21, #(2 * 4096)
    add x0, x2, #{link}
    mov x3, #0
.Llink_low:
    str x0, [x1, x3, lsl #3]
    add x0, x0, #4096
    add x3, x3, #1
    cmp x3, #4
    b.lo .Llink_low

    // The RX identity alias covers whole 2 MiB blocks, including the block
    // containing the last byte. Rust excludes precisely these blocks from writes.
    lsr x6, x20, #21
    sub x7, x22, #1
    lsr x7, x7, #21
    ldr x9, ={block_rw}
    ldr x10, ={block_rx}
    ldr x11, ={block_device}
    mov x3, #0
.Lidentity:
    lsl x4, x3, #21
    cmp x3, #{first_device}
    csel x5, x11, x9, hs
    cmp x3, x6
    b.lo .Lblock
    cmp x3, x7
    csel x5, x10, x5, ls
.Lblock:
    orr x5, x4, x5
    cmp x3, #{first_tz}
    b.lo .Lstore
    cmp x3, #{end_tz}
    csel x5, xzr, x5, lo
.Lstore:
    str x5, [x2, x3, lsl #3]
    add x3, x3, #1
    cmp x3, #2048
    b.lo .Lidentity

    add x2, x21, #(6 * 4096)
    add x3, x2, #4096
    add x4, x3, #4096
    add x5, x4, #4096
    add x0, x3, #{link}
    str x0, [x2, #(511*8)]
    add x0, x4, #{link}
    str x0, [x3, #(510*8)]
    add x0, x5, #{link}
    str x0, [x4]
    ldr x6, =__kernel_start
    ldr x7, =__text_end
    ldr x8, =__rodata_end
    ldr x9, ={page_rx}
    ldr x10, ={page_ro}
    ldr x11, ={page_rw}
    mov x12, x20
.Lhigh_pages:
    cmp x6, x8
    csel x0, x10, x11, lo
    cmp x6, x7
    csel x0, x9, x0, lo
    orr x0, x0, x12
    str x0, [x5], #8
    add x6, x6, #4096
    add x12, x12, #4096
    cmp x12, x22
    b.lo .Lhigh_pages

    dsb sy
    mov x0, x23
    mov x1, x24
    MKP_INVAL_RANGE
    ldr x0, ={mair}
    msr mair_el1, x0
    ldr x0, ={tcr}
    mrs x1, id_aa64mmfr0_el1
    and x1, x1, #0xf
    mov x2, #5
    cmp x1, x2
    csel x1, x2, x1, hi
    bfi x0, x1, #32, #3
    msr tcr_el1, x0
    msr ttbr0_el1, x21
    add x0, x21, #(6 * 4096)
    msr ttbr1_el1, x0
    isb
    tlbi vmalle1
    dsb sy
    isb
    ldr x0, ={sctlr_on}
    msr sctlr_el1, x0
    isb
    ic iallu
    dsb sy
    isb
    ldr x0, =.Lhigh
    br x0
.Lhigh:
    ldr x0, ={stack}
    add sp, x0, #65536
    mov x0, x19
    mov x1, x20
    b {main}
.Lpark:
    wfi
    b .Lpark
    .ltorg
    .popsection

    .pushsection .text.stage1_trampoline,"ax"
    .balign 16
    .global stage1_kexec_trampoline
stage1_kexec_trampoline:
    mrs x4, sctlr_el1
    bic x4, x4, #1
    bic x4, x4, #4
    dsb sy
    msr sctlr_el1, x4
    isb
    tlbi vmalle1
    dsb sy
    ic iallu
    dsb sy
    isb
    mov x8, x0
    mov x0, x1
    mov x1, xzr
    mov x2, xzr
    mov x3, xzr
    br x8
    .popsection
"#,
    image_flags = const IMAGE_FLAGS_4K_ANYWHERE,
    sctlr_off = const SCTLR_EL1_MMU_OFF,
    sctlr_on = const SCTLR_EL1_MMU_ON,
    mair = const MAIR_EL1_VALUE,
    tcr = const arm64::tcr_el1(0),
    link = const LINK,
    mmio = const MMIO_START,
    tz_base = const TRUSTZONE_BASE,
    tz_end = const TRUSTZONE_END,
    first_device = const MMIO_START >> 21,
    first_tz = const TRUSTZONE_BASE >> 21,
    end_tz = const TRUSTZONE_END >> 21,
    block_rw = const arm64::block_desc(0, PteFlags::KernelRw),
    block_rx = const arm64::block_desc(0, PteFlags::KernelRx),
    block_device = const arm64::block_desc(0, PteFlags::DeviceMmio),
    page_rx = const arm64::page_desc(0, PteFlags::KernelRx),
    page_ro = const arm64::page_desc(0, PteFlags::KernelRo),
    page_rw = const arm64::page_desc(0, PteFlags::KernelRw),
    tables = sym TABLES,
    stack = sym STAGE1_STACK,
    main = sym super::stage1_main,
);
