//! First instructions after iBoot, and the exception vectors.
//!
//! iBoot enters `_start`, the first byte of `__TEXT_BOOT_EXEC` (`kcep`; the raw image's byte 0
//! branches there), with `x0` = `boot_args`. Nothing is assumed about the
//! translation regime: `_start` uses only PC-relative addressing, writes no translation or
//! system-control register, and stores only into this image's own `__DATA`:
//! 1. mask DAIF and keep `x0`;
//! 2. find the runtime base with `adr` and refuse a base that is not 4 KiB aligned (the Rust
//!    code addresses data with `adrp`);
//! 3. apply every `R_AARCH64_RELATIVE` entry: `*(base + r_offset) = base + r_addend`, which is
//!    idempotent, so a second entry into the same image is harmless;
//! 4. allow FP/SIMD at the current EL when it traps (CPACR_EL1.FPEN, or CPTR_EL2 for EL2 in
//!    either E2H layout), writing only when the value changes;
//! 5. switch to the file-backed stack;
//! 6. at EL2 or EL1, point VBAR at `stage1_io_vectors` (dart_hw.rs), keeping the firmware's
//!    value, so no instruction of Rust runs under iBoot's vectors;
//! 7. call `stage1_main(boot_args, base, end, old_vbar)` (`old_vbar` 0 above EL2).
//!
//! `mkp_stage1_vectors` (16 entries of 128 bytes in `__TEXT_EXEC`) resets the stack and reports
//! the exception through `stage1_exception(kind)`; `stage1_io_vectors` recovers a faulting
//! guarded MMIO access and forwards everything else there.
use core::arch::global_asm;
use core::sync::atomic::AtomicU64;

/// Writable physical-address secondary-CPU EL2 entry trampoline cell (in `__DATA`, outside CTRR).
/// Zero at cold boot so the boot CPU executes Stage-1 unchanged; Stage-2 (`apple_hv` / MakepadOS)
/// writes its EL2 secondary entry PA here (`dc civac; dsb sy`) before pulsing PMGR `CPU_START`.
#[no_mangle]
pub static STAGE1_SECONDARY_ENTRY_PA: AtomicU64 = AtomicU64::new(0);

extern "C" {
    /// Resident EL2 secondary park loop in `__TEXT_BOOT_EXEC` for zero-reboot Stage-2 self-hotload.
    pub fn stage1_secondary_park() -> !;
}

/// Returns `(STAGE1_SECONDARY_ENTRY_PA_addr, stage1_secondary_park_addr)` in physical coordinates.
pub fn secondary_handoff_pas() -> (u64, u64) {
    (
        (&STAGE1_SECONDARY_ENTRY_PA as *const AtomicU64) as u64,
        (stage1_secondary_park as *const () as u64),
    )
}

global_asm!(
    r#"
    .section .text._start, "ax"
    .global _start
    .type _start, %function
_start:
    msr daifset, #0xf
    // Secondary-CPU locked-RVBAR trampoline: zero at cold boot (boot CPU path 100% unchanged).
    // When Stage-2 publishes a non-zero PA here (`dc civac; dsb sy`) and pulses `CPU_START`,
    // waking secondaries branch straight to Stage-2 in EL2 with MMU=off and zero stack/data writes.
    adr x9, STAGE1_SECONDARY_ENTRY_PA
    ldr x10, [x9]
    cbz x10, 0f
    br x10
0:  mov x19, x0
    adr x20, __stage1_base
    tst x20, #0xfff
    b.ne 9f

    adr x1, __rela_start
    adr x2, __rela_end
    mov w6, #1027
1:  cmp x1, x2
    b.hs 2f
    ldp x3, x4, [x1]
    ldr x5, [x1, #16]
    add x1, x1, #24
    cmp w4, w6
    b.ne 1b
    add x3, x3, x20
    add x5, x5, x20
    str x5, [x3]
    b 1b

2:  mrs x9, CurrentEL
    ubfx x9, x9, #2, #2
    cmp x9, #2
    b.ne 4f
    mrs x10, cptr_el2
    mov x11, x10
    mrs x12, hcr_el2
    tbz x12, #34, 3f
    orr x11, x11, #(3 << 20)
    b 5f
3:  bic x11, x11, #(1 << 10)
    b 5f
4:  cmp x9, #1
    b.ne 6f
    mrs x10, cpacr_el1
    orr x11, x10, #(3 << 20)
    cmp x10, x11
    b.eq 6f
    msr cpacr_el1, x11
    b 6f
5:  cmp x10, x11
    b.eq 6f
    msr cptr_el2, x11
6:  isb

    adrp x1, __stack_top
    add x1, x1, :lo12:__stack_top
    mov sp, x1

    mov x3, xzr
    adr x4, stage1_io_vectors
    cmp x9, #2
    b.ne 7f
    mrs x3, vbar_el2
    msr vbar_el2, x4
    isb
    b 8f
7:  cmp x9, #1
    b.ne 8f
    mrs x3, vbar_el1
    msr vbar_el1, x4
    isb
8:  mov x0, x19
    mov x1, x20
    adr x2, __stage1_end
    bl stage1_main
9:  wfe
    b 9b

    // Resident secondary EL2 park loop in `__TEXT_BOOT_EXEC` (permanently reserved across Stage-2
    // self-hotloads): clears optional `*x0` ack byte once safely inside Stage-1, disables EL2
    // Stage-2/Stage-1 MMU & caches, and polls `STAGE1_SECONDARY_ENTRY_PA` in `wfe`.
    .global stage1_secondary_park
    .type stage1_secondary_park, %function
stage1_secondary_park:
    msr daifset, #0xf
    cbz x0, 10f
    stlrb wzr, [x0]
    dsb sy
    sev
10: mrs x9, hcr_el2
    bic x9, x9, #1
    msr hcr_el2, x9
    mrs x9, sctlr_el2
    bic x9, x9, #1
    bic x9, x9, #(1 << 2)
    msr sctlr_el2, x9
    dsb sy
    ic iallu
    dsb sy
    isb
    adr x9, STAGE1_SECONDARY_ENTRY_PA
11: ldr x10, [x9]
    cbz x10, 12f
    br x10
12: wfe
    b 11b

    .section .text.vectors, "ax"
    .balign 2048
    .global mkp_stage1_vectors
mkp_stage1_vectors:
    .irp kind, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15
    .balign 128
    mov x0, #\kind
    b mkp_stage1_vector_common
    .endr
mkp_stage1_vector_common:
    adrp x1, __stack_top
    add x1, x1, :lo12:__stack_top
    mov sp, x1
    bl stage1_exception
8:  wfe
    b 8b
"#
);
