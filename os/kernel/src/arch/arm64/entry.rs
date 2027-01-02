//! arm64 entry: the 64-byte Linux `Image` header, the drop from EL2 to EL1 (Apple Silicon stays
//! at EL2 as the VHE host instead), FP/SIMD, BSS, the early page tables, the MMU, and the jump
//! into the higher half; plus the trampoline PSCI starts the secondary cores at.
//!
//! Linux Image boot protocol (U-Boot or m1n1): entered at EL2 or EL1 with the MMU and data
//! cache off and `x0` holding the physical device tree address. Rockchip needs a 4 KiB-aligned
//! load below 4 GiB. Apple needs a 16 KiB-aligned load; its independent table setup and
//! high FDT window live in `apple_boot`. Everything before the MMU is on runs from its
//! physical address with only PC-relative addressing, written in assembly so no compiled code
//! touches memory while it is Device-nGnRnE.
//!
//! Rockchip early translation tables (all in BSS, built by the boot core):
//! * TTBR0, identity: the 2 MiB blocks holding the kernel (read+execute, so the MMU-on
//!   instruction stream continues) and the device tree (read-only), below 4 GiB.
//! * TTBR1: the kernel at `VA_KERNEL_BASE` in 4 KiB pages: code read+execute, constants
//!   read-only, data and BSS read+write, never executable. The direct map, device windows and
//!   DMA aliases are added to the same root later (`mmu`).

use super::mmu::{BootTables, BOOT_TABLES, OFF_L0_HI, OFF_L0_LO, OFF_L1_KERNEL, OFF_L1_LO, OFF_L2_KERNEL, OFF_L2_LO, OFF_L3_KERNEL};
use super::{RacyCell, MAX_CPUS};
use core::arch::global_asm;
use makepad_os_core::arm64::{PteFlags, MAIR_EL1_VALUE, SCTLR_EL1_MMU_OFF, SCTLR_EL1_MMU_ON};

pub const STACK_SIZE: usize = 64 << 10;
/// Boot CPU stack size: sized generously for early bring-up, one deep call chain through the board's
/// boot, its drivers' probes and `AppleVideoPipeline::open`.
pub const BOOT_STACK_SIZE: usize = 256 << 10;

// Apple builds guards in its own 16 KiB bootstrap tables.
const GUARD: usize = if cfg!(feature = "board-apple") { 0 } else { 4096 };
const STACK_STRIDE: usize = STACK_SIZE + GUARD;

#[repr(C, align(4096))]
pub struct Stacks<const N: usize>(pub [[u8; STACK_STRIDE]; N]);

#[repr(C, align(4096))]
pub struct BootStack(pub [u8; BOOT_STACK_SIZE + GUARD]);

// Apple M4 starts secondary cores on frame-allocated stacks (`apple_smp.rs`), so it needs no static PSCI slots.
const SECONDARY_STACK_SLOTS: usize = if cfg!(feature = "board-apple") { 0 } else { MAX_CPUS };

/// The boot core's stack.
pub static BOOT_STACK: RacyCell<BootStack> = RacyCell::new(BootStack([0; BOOT_STACK_SIZE + GUARD]));
/// One stack per core slot; slot `i` runs on `SECONDARY_STACKS[i]`.
pub static SECONDARY_STACKS: RacyCell<Stacks<SECONDARY_STACK_SLOTS>> = RacyCell::new(Stacks([[0; STACK_STRIDE]; SECONDARY_STACK_SLOTS]));

const _: () = assert!(core::mem::size_of::<BootTables>() == OFF_L3_KERNEL + 8 * 4096);

global_asm!(
    r#"
    // ---- shared sequences ----------------------------------------------------------------
    // EL2 -> EL1: AArch64 EL1, EL1 timer access, no FP or GIC system-register traps, the
    // MMU off at EL1, every exception masked.
    //
    // Apple Silicon instead stays at EL2 as the VHE host (`HCR_EL2.E2H` and `.TGE`), so the
    // kernel can run guests: under `E2H` its EL1 register names reach the EL2 registers, and
    // it runs in the EL2&0 regime exactly as it would in EL1&0. From here on `HCR_EL2.TGE` in
    // x1 says which: set, the core stays.
    .macro MKP_DROP_TO_EL1 boot=0
        mrs x0, CurrentEL
        .if ({board_apple} || {board_rk3566}) && \boot
        // Keep the incoming level across the register setup and MMU switch.
        ubfx x23, x0, #2, #2
        .endif
        cmp x0, #(2 << 2)
        b.ne 99f
        // RW=1 (AArch64 EL1), preserve APK/API if set, clear TGE and EL2/S2 traps.
        // On CPUs without FEAT_E2H0 (Apple M4 / ARMv9.2+), E2H (bit 34) is RES1 and stays 1.
        mrs x0, hcr_el2
        and x0, x0, #(3 << 40)
        orr x0, x0, #(1 << 31)
        .if {board_apple}
        orr x0, x0, #(1 << 34)
        orr x0, x0, #(1 << 27)
        .endif
        msr hcr_el2, x0
        isb
        mrs x1, hcr_el2
        .if {board_apple}
        // Match the secondary reset path before the first guest switch.
        mrs x2, mpidr_el1
        msr vmpidr_el2, x2
        // TGE without VHE would leave the EL1 names on EL1's registers: drop after all.
        tbz x1, #27, 90f
        tbnz x1, #34, 90f
        bic x1, x1, #(1 << 27)
        msr hcr_el2, x1
        isb
    90:
        .endif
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
        // On Apple Silicon (MIDR implementer 0x61), iBoot leaves VM_TMR_FIQ_ENA_EL2 = 0,
        // which blocks EL1 physical/virtual timer FIQs after dropping to EL1.
        mrs x0, midr_el1
        ubfx x0, x0, #24, #8
        cmp x0, #0x61
        b.ne 91f
        mov x0, #3
        .if {board_apple}
        // A host that stays ticks on the EL2 timers (CNTHP, CNTHV), whose FIQs need no gate.
        // The EL1 timers are a guest's: stopped, and their FIQs gated off until a world
        // switch opens them for the guest it enters.
        tbz x1, #27, 89f
        msr S3_5_C14_C2_1, xzr          // CNTP_CTL_EL02
        msr S3_5_C14_C3_1, xzr          // CNTV_CTL_EL02
        mov x0, #0
    89:
        .endif
        msr S3_5_C15_C1_3, x0
        tbz x1, #34, 91f
        mov x0, #2
        msr S3_4_C15_C10_4, x0
        isb
    91: ldr x0, ={sctlr_off}
        tbz x1, #34, 93f
        msr S3_5_C1_C0_0, x0
        b 92f
    93: msr sctlr_el1, x0
    92: .if {board_apple} && \boot
        bl mkp_apple_read_ro_ranges
        .endif
        .if {board_apple}
        mrs x1, hcr_el2
        tbz x1, #27, 88f
        // Stay: the host's debug and PMU registers untrapped (MDCR_EL2.HPMN kept), PAN clear
        // and SP_EL2 selected, as the exception return below would leave EL1h.
        mrs x0, mdcr_el2
        and x0, x0, #0x1f
        msr mdcr_el2, x0
        msr S3_0_C4_C2_3, xzr
        msr spsel, #1
        isb
        b 99f
    88:
        .endif
        mov x0, #0x3c5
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

    // x21 = physical address of the boot tables. Turns the MMU on; execution continues at
    // the same (identity-mapped) physical address.
    .macro MKP_MMU_ON
        ldr x0, ={mair}
        msr mair_el1, x0
        ldr x0, ={tcr}
        mrs x1, id_aa64mmfr0_el1
        and x1, x1, #7
        cmp x1, #5
        mov x2, #5
        csel x1, x2, x1, hi
        bfi x0, x1, #32, #3
        msr tcr_el1, x0
        add x0, x21, #({l0_lo} >> 12), lsl #12
        msr ttbr0_el1, x0
        add x0, x21, #({l0_hi} >> 12), lsl #12
        msr ttbr1_el1, x0
        isb
        tlbi vmalle1
        dsb nsh
        isb
        ldr x0, ={sctlr_on}
        msr sctlr_el1, x0
        isb
        ic iallu
        dsb nsh
        isb
    .endm

    // dc ivac over [x0, x1): drops cache lines over memory written with the MMU off.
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

    // x4 = physical address, x5 = block attributes: the identity 2 MiB block holding it
    // (below 4 GiB only).
    .macro MKP_ID_BLOCK
        lsr x6, x4, #32
        cbnz x6, 96f
        lsr x6, x4, #30
        add x7, x21, #({l2_lo} >> 12), lsl #12
        add x7, x7, x6, lsl #12
        ubfx x6, x4, #21, #9
        lsr x8, x4, #21
        lsl x8, x8, #21
        orr x8, x8, x5
        orr x8, x8, #1
        str x8, [x7, x6, lsl #3]
    96:
    .endm

    // ---- the Image header ----------------------------------------------------------------
    .pushsection .head.text, "ax"
    .global _head
_head:
    b _start                    // code0: the loader jumps to offset 0
    .long 0                     // code1
    .quad {text_offset}         // text_offset
    .quad __image_size          // image_size, BSS included
    .quad {image_flags}         // little-endian, image granule, anywhere
    .quad {image_pal}           // res2: the PAL version, for an update to check
    .quad 0                     // res3
    .quad 0                     // res4
    .long 0x644d5241            // magic "ARM\x64"
    .long 0                     // res5
    .popsection

    // ---- boot core -----------------------------------------------------------------------
    .pushsection .text._start, "ax"
    .global _start
_start:
    mov x19, x0                 // device tree, physical
    adr x20, _head              // where the loader put us
    MKP_DROP_TO_EL1 boot=1
    cbz x19, .Lbad_boot_address
    tst x19, #7
    b.ne .Lbad_boot_address
    .if {board_apple}
    bl mkp_apple_root
    mov x22, x0
    cbz x22, .Lbad_boot_address
    tst x20, #0x3fff
    b.ne .Lbad_boot_address
    b .Lprepare_bss
    .else
    // ADRP and TTBR0 require a 4 KiB-aligned Image wholly below 4 GiB.
    // Reject an invalid handoff before the first store through a calculated address.
    tst x20, #0xfff
    b.ne .Lbad_boot_address
    ldr x9, =__image_size
    mov x10, #0x100000000
    sub x9, x10, x9
    cmp x20, x9
    b.hi .Lbad_boot_address
    cmp x19, x10
    b.hs .Lbad_boot_address
    .endif
.Lprepare_bss:
    msr tpidr_el1, xzr

    adrp x21, {tables}
    add x21, x21, :lo12:{tables}

    // BSS: drop stale lines, zero it, build the tables, drop the lines again.
    adrp x0, __bss_start
    add x0, x0, :lo12:__bss_start
    adrp x1, __bss_end
    add x1, x1, :lo12:__bss_end
    MKP_INVAL_RANGE
    adrp x0, __bss_start
    add x0, x0, :lo12:__bss_start
    adrp x1, __bss_end
    add x1, x1, :lo12:__bss_end
1:  cmp x0, x1
    b.hs 2f
    stp xzr, xzr, [x0], #16
    b 1b
2:
    .if {board_apple}
    bl mkp_apple_tables
    b 8f
    .else
    // TTBR0: l0[0] -> l1; l1[0..4] -> the four 1 GiB level-2 tables.
    add x1, x21, #({l1_lo} >> 12), lsl #12
    orr x1, x1, #3
    str x1, [x21, #{l0_lo}]
    mov x2, #0
3:  add x1, x21, #({l2_lo} >> 12), lsl #12
    add x1, x1, x2, lsl #12
    orr x1, x1, #3
    add x3, x21, #({l1_lo} >> 12), lsl #12
    str x1, [x3, x2, lsl #3]
    add x2, x2, #1
    cmp x2, #4
    b.lo 3b

    // The device tree: two read-only blocks (it may cross a 2 MiB boundary).
    cbz x19, 4f
    ldr x5, ={ro_attrs}
    mov x4, x19
    MKP_ID_BLOCK
    add x4, x19, #512, lsl #12
    MKP_ID_BLOCK
4:
    // The kernel: read+execute blocks over [load address, + image size).
    ldr x5, ={rx_attrs}
    ldr x9, =__image_size
    add x9, x9, x20
    mov x4, x20
5:  MKP_ID_BLOCK
    add x4, x4, #512, lsl #12
    lsr x4, x4, #21
    lsl x4, x4, #21
    cmp x4, x9
    b.lo 5b

    // TTBR1: l0[511] -> l1k; l1k[510] -> l2k; l2k[0..8] -> l3k[0..8].
    add x1, x21, #({l1_k} >> 12), lsl #12
    orr x1, x1, #3
    add x3, x21, #({l0_hi} >> 12), lsl #12
    str x1, [x3, #(511 * 8)]
    add x1, x21, #({l2_k} >> 12), lsl #12
    orr x1, x1, #3
    add x3, x21, #({l1_k} >> 12), lsl #12
    str x1, [x3, #(510 * 8)]
    mov x2, #0
6:  add x1, x21, #({l3_k} >> 12), lsl #12
    add x1, x1, x2, lsl #12
    orr x1, x1, #3
    add x3, x21, #({l2_k} >> 12), lsl #12
    str x1, [x3, x2, lsl #3]
    add x2, x2, #1
    cmp x2, #8
    b.lo 6b

    // The kernel's pages, by section: code RX, constants RO, data and BSS RW.
    ldr x10, =__kernel_start
    ldr x7, =__text_end
    ldr x8, =__rodata_end
    ldr x9, =__kernel_end
    ldr x13, ={rx_attrs}
    ldr x14, ={ro_attrs}
    ldr x15, ={rw_attrs}
    mov x11, x20
    add x12, x21, #({l3_k} >> 12), lsl #12
7:  cmp x10, x9
    b.hs .Lstack_guards
    mov x16, x15
    cmp x10, x8
    csel x16, x14, x16, lo
    cmp x10, x7
    csel x16, x13, x16, lo
    orr x16, x16, x11
    orr x16, x16, #3
    str x16, [x12], #8
    add x10, x10, #4096
    add x11, x11, #4096
    b 7b
.Lstack_guards:
    // The L3 tables are contiguous. Clear the first leaf of each stack
    // slot while the MMU is still off, before any SP can use these pages.
    add x12, x21, #({l3_k} >> 12), lsl #12
    ldr x10, =__kernel_start
    ldr x11, ={boot_stack}
    sub x11, x11, x10
    lsr x11, x11, #12
    str xzr, [x12, x11, lsl #3]
    ldr x11, ={sec_stacks}
    sub x11, x11, x10
    lsr x11, x11, #12
    mov x13, #{max_cpus}
9:  str xzr, [x12, x11, lsl #3]
    add x11, x11, #({stack_size} >> 12)
    subs x13, x13, #1
    b.ne 9b
    dsb ishst
    .endif
8:
    adrp x0, __bss_start
    add x0, x0, :lo12:__bss_start
    adrp x1, __bss_end
    add x1, x1, :lo12:__bss_end
    MKP_INVAL_RANGE

    .if {board_apple}
    b mkp_apple_mmu_on
    .else
    MKP_MMU_ON
    ldr x0, =.Lmkp_boot_high
    br x0
    .endif
.global mkp_boot_high
mkp_boot_high:
.Lmkp_boot_high:  // Higher half from here on.
    ldr x0, ={boot_stack}
    ldr x1, ={boot_stack_size}
    add x0, x0, x1
    mov sp, x0
    .if {board_apple}
    ldr x0, =mkp_apple_vectors
    .else
    ldr x0, =makepad_arm64_vectors
    .endif
    msr vbar_el1, x0
    isb
    mov x0, x19
    mov x1, x20
    .if {board_apple} || {board_rk3566}
    mov x2, x23
    .endif
    .if {board_virt}
    b arm64_virt_boot
    .else
    b {main}
    .endif
.Lbad_boot_address:
10: wfi
    b 10b
    .ltorg

    // ---- secondary cores: PSCI CPU_ON(entry = physical address of this, context = slot) ----
    .global _secondary_start
_secondary_start:
    mov x19, x0
    MKP_DROP_TO_EL1
    adrp x21, {tables}
    add x21, x21, :lo12:{tables}
    MKP_MMU_ON
    ldr x0, =.Lmkp_secondary_high
    br x0
.Lmkp_secondary_high:
    ldr x0, ={sec_stacks}
    ldr x1, ={stack_size}
    add x2, x19, #1
    mul x1, x1, x2
    add x0, x0, x1
    mov sp, x0
    ldr x0, =makepad_arm64_vectors
    msr vbar_el1, x0
    msr tpidr_el1, x19
    isb
    mov x0, x19
    bl {secondary_main}
12: wfi
    b 12b
    .ltorg
    .popsection
"#,
    board_virt = const cfg!(feature = "board-virt") as u8,
    board_apple = const cfg!(feature = "board-apple") as u8,
    board_rk3566 = const cfg!(feature = "board-rk3566") as u8,
    image_pal = const makepad_os_core::arm64::image_pal_word(makepad_os_core::abi::KERNEL_PAL_VERSION),
    // The RK3566 loader's own load address: one that ignores "anywhere" and moves the Image to the
    // DRAM base plus this still clears the secure firmware's mailbox and `ramoops` below 2 MiB.
    text_offset = const if cfg!(feature = "board-rk3566") { 0x28_0000 } else { 0 },
    image_flags = const if cfg!(feature = "board-apple") { 0xc } else { 0xa },
    sctlr_off = const SCTLR_EL1_MMU_OFF,
    sctlr_on = const SCTLR_EL1_MMU_ON,
    mair = const MAIR_EL1_VALUE,
    tcr = const makepad_os_core::arm64::tcr_el1(0),
    rx_attrs = const PteFlags::KernelRx.attrs(),
    ro_attrs = const PteFlags::KernelRo.attrs(),
    rw_attrs = const PteFlags::KernelRw.attrs(),
    l0_lo = const OFF_L0_LO,
    l1_lo = const OFF_L1_LO,
    l2_lo = const OFF_L2_LO,
    l0_hi = const OFF_L0_HI,
    l1_k = const OFF_L1_KERNEL,
    l2_k = const OFF_L2_KERNEL,
    l3_k = const OFF_L3_KERNEL,
    tables = sym BOOT_TABLES,
    boot_stack = sym BOOT_STACK,
    boot_stack_size = const BOOT_STACK_SIZE + GUARD,
    max_cpus = const MAX_CPUS,
    sec_stacks = sym SECONDARY_STACKS,
    stack_size = const STACK_STRIDE,
    main = sym arm64_main,
    secondary_main = sym super::psci::arm64_secondary_main,
);

extern "C" {
    /// The secondary-core trampoline above (its link-time, higher-half address).
    pub fn _secondary_start();
    static _head: u8;
}

/// The kernel's link-time start (`_head`).
#[cfg(not(feature = "board-apple"))]
pub fn kernel_link_base() -> u64 {
    // SAFETY: only the address is taken.
    core::ptr::addr_of!(_head) as u64
}

extern "C" fn arm64_main(dtb_pa: u64, kernel_pa: u64, #[cfg(any(feature = "board-apple", feature = "board-rk3566"))] entry_el: u64) -> ! {
    #[cfg(feature = "board-apple")]
    { super::apple_boot::boot(dtb_pa, kernel_pa, entry_el) }
    #[cfg(all(feature = "board-rpi5", not(any(feature = "board-apple", feature = "board-rk3399"))))]
    { super::board::rpi5::boot(dtb_pa, kernel_pa) }
    #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
    { super::rk3399_boot::boot(dtb_pa, kernel_pa) }
    #[cfg(feature = "board-rk3566")]
    { super::board::rk3566::boot(dtb_pa, kernel_pa, entry_el) }
}
