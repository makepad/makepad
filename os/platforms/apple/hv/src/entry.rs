//! ARM64 16 KiB Image header, EL2 entry, PIE self-relocation, EL2 exception vectors,
//! guarded MMIO recovery, and coroutine-style guest entry (`hv_enter_guest`).
use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicU32, Ordering};

/// Complete EL1/EL0 guest register frame saved on every Lower-EL trap into EL2
/// (GPRs + exception sysregs + full FP/SIMD `FPCR`/`FPSR`/`q0..q31` context, spec §9.6.2).
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct GuestFrame {
    pub x: [u64; 31],
    pub sp_el0: u64,
    pub elr_el2: u64,
    pub spsr_el2: u64,
    pub esr_el2: u64,
    pub far_el2: u64,
    pub hpfar_el2: u64,
    pub afsr1_el2: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    pub q: [[u64; 2]; 32],
}

impl GuestFrame {
    pub const ZERO: Self = Self {
        x: [0; 31],
        sp_el0: 0,
        elr_el2: 0,
        spsr_el2: 0,
        esr_el2: 0,
        far_el2: 0,
        hpfar_el2: 0,
        afsr1_el2: 0,
        fpcr: 0,
        fpsr: 0,
        q: [[0; 2]; 32],
    };

    #[inline]
    pub fn read_gpr(&self, reg: u8) -> u64 {
        let r = (reg & 0x1f) as usize;
        if r == 31 { 0 } else { self.x[r] }
    }

    #[inline]
    pub fn write_gpr(&mut self, reg: u8, val: u64) {
        let r = (reg & 0x1f) as usize;
        if r < 31 {
            self.x[r] = val;
        }
    }
}

const _: () = assert!(core::mem::size_of::<GuestFrame>() == 40 * 8 + 32 * 16);
const _: () = assert!(core::mem::offset_of!(GuestFrame, fpcr) == 38 * 8);
const _: () = assert!(core::mem::offset_of!(GuestFrame, q) == 40 * 8);

/// Exit reason returned by [`hv_enter_guest`] when a guest trap yields back to the EL2 host loop.
pub const EXIT_YIELD_POLL: u64 = 1;
pub const EXIT_FAULT_PAUSED: u64 = 2;
pub const EXIT_HVC_STOP: u64 = 3;

/// Per-CPU flag set by `hv_el2_sync` when a guarded MMIO/sysreg load or store faults.
/// Indexed by `mpidr_slot()` = `(((mpidr >> 8) & 7) << 3) | (mpidr & 7)` (0..63).
pub static GUARD_FAULT: [AtomicU32; 64] = [const { AtomicU32::new(0) }; 64];

#[inline(always)]
fn mpidr_slot() -> usize {
    let mpidr: u64;
    // SAFETY: read-only affinity ID register.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) mpidr, options(nomem, nostack, preserves_flags)) };
    ((((mpidr >> 8) & 7) << 3) | (mpidr & 7)) as usize
}

global_asm!(
    r#"
    // -------------------------------------------------------------------------
    // 64-byte ARM64 16 KiB Image header (validated by Stage-1 v15 chainload.rs)
    // -------------------------------------------------------------------------
    .section .text.head, "ax"
    .global _hv_image_header
_hv_image_header:
    b       _start                 // +0x00 code0: branch to EL2 entry
    .word   0                      // +0x04 code1
    .quad   0                      // +0x08 text_offset (0, 16 KiB aligned)
    .quad   __hv_image_size        // +0x10 image_size (includes BSS)
    .quad   0x000000000000000c     // +0x18 flags: LE + 16 KiB pages (bits[2:1]=2) + phys_place=1
    .quad   0                      // +0x20 res2
    .quad   0                      // +0x28 res3
    .quad   0                      // +0x30 res4
    .ascii  "ARM\x64"              // +0x38 magic
    .word   0                      // +0x3c res5

    // -------------------------------------------------------------------------
    // EL2 Entry: entered at EL=2, MMU=off, x0 = fdt_pa
    // -------------------------------------------------------------------------
    .section .text._start, "ax"
    .global _start
    .type _start, %function
_start:
    msr     daifset, #0xf
    mov     x19, x0                // preserve fdt_pa
    adrp    x20, __hv_base
    add     x20, x20, :lo12:__hv_base

    // Apply R_AARCH64_RELATIVE (1027) relocations idempotently.
    adrp    x1, __rela_start
    add     x1, x1, :lo12:__rela_start
    adrp    x2, __rela_end
    add     x2, x2, :lo12:__rela_end
    mov     w6, #1027
1:  cmp     x1, x2
    b.hs    2f
    ldp     x3, x4, [x1]
    ldr     x5, [x1, #16]
    add     x1, x1, #24
    cmp     w4, w6
    b.ne    1b
    add     x3, x3, x20
    add     x5, x5, x20
    str     x5, [x3]
    b       1b

    // Zero BSS (including page-table pools, trace rings, and stack).
2:  adrp    x1, __bss_start
    add     x1, x1, :lo12:__bss_start
    adrp    x2, __bss_end
    add     x2, x2, :lo12:__bss_end
3:  cmp     x1, x2
    b.hs    4f
    stp     xzr, xzr, [x1], #16
    b       3b

    // Require EL2; enable FP/SIMD in CPTR_EL2 respecting HCR_EL2.E2H.
4:  mrs     x9, CurrentEL
    ubfx    x9, x9, #2, #2
    cmp     x9, #2
    b.ne    9f

    mrs     x10, hcr_el2
    // Enable VHE (E2H = bit 34) uniformly across M1-M5; RES1 on M4+.
    orr     x10, x10, #(1 << 34)
    orr     x10, x10, #(1 << 31)   // RW = 1 (EL1 is AArch64)
    bic     x10, x10, #(1 << 27)   // TGE = 0 (allow EL1 execution)
    msr     hcr_el2, x10
    isb

    // Switch to EL2 boot stack and install EL2 vectors BEFORE touching SME/IMPDEF sysregs.
    adrp    x1, __stack_top
    add     x1, x1, :lo12:__stack_top
    mov     sp, x1
    msr     tpidr_el2, xzr

    adrp    x4, hv_vectors
    add     x4, x4, :lo12:hv_vectors
    msr     vbar_el2, x4
    isb

    // With E2H=1, CPTR_EL2 uses the EL1 CPACR layout: FPEN[21:20] = 0b11, ZEN[17:16] = 0b11.
    mov     x11, #(3 << 20)
    mrs     x12, id_aa64pfr1_el1
    ubfx    x12, x12, #24, #4      // SME
    cbz     x12, 5f
    orr     x11, x11, #(3 << 24)   // SMEN[25:24] = 0b11
    orr     x11, x11, #(3 << 16)   // ZEN[17:16] = 0b11
5:  msr     cptr_el2, x11
    isb
    cbz     x12, 6f
    // Unlock SME/SME2 streaming mode and FGT traps on M4+ (docs/hw-specs/apple-m4-el2-gxf-sptm.md §2.2).
    mov     x13, #(1 << 30)        // EZT0
    orr     x13, x13, #0xf         // max LEN
    msr     S3_4_C1_C2_6, x13      // SMCR_EL2
    msr     S3_4_C1_C2_5, xzr      // SMPRIMAP_EL2
    mrs     x14, id_aa64mmfr0_el1
    ubfx    x14, x14, #56, #4      // FGT
    cbz     x14, 6f
    mov     x13, #(3 << 54)        // nTPIDR2_EL0[55] | nSMPRI_EL1[54]
    mrs     x14, S3_4_C1_C1_4      // HFGRTR_EL2
    orr     x14, x14, x13
    msr     S3_4_C1_C1_4, x14
    mrs     x14, S3_4_C1_C1_5      // HFGWTR_EL2
    orr     x14, x14, x13
    msr     S3_4_C1_C1_5, x14
    isb

6:  // Copy MPIDR_EL1 -> VMPIDR_EL2 and set Apple SIQ_CFG_EL1 = 2 (normal EL1 IRQ delivery).
    mrs     x13, mpidr_el1
    msr     vmpidr_el2, x13
    mov     x13, #2
    msr     S3_4_C15_C10_4, x13    // SIQ_CFG_EL1 = 2
    isb

    mov     x0, x19                // fdt_pa
    mov     x1, x20                // hv_base
    adrp    x2, __hv_end
    add     x2, x2, :lo12:__hv_end // hv_end
    bl      hv_main
9:  wfe
    b       9b

    // -------------------------------------------------------------------------
    // Secondary CPU EL2 Entry: entered at EL=2, MMU=off, caches=off (via Stage-1
    // v16 trampoline or unlocked RVBAR). Looks up its slot in SECONDARY_BOOT_INFO,
    // configures VHE/SME/VBAR/VMPIDR, enables shared EL2 Stage-1 MMU, and calls
    // `hv_secondary_main(cpu_id)`.
    // -------------------------------------------------------------------------
    .section .text, "ax"
    .global hv_secondary_el2_entry
    .type hv_secondary_el2_entry, %function
hv_secondary_el2_entry:
    msr     daifset, #0xf
    mrs     x9, CurrentEL
    ubfx    x9, x9, #2, #2
    cmp     x9, #2
    b.ne    9f

    mrs     x10, hcr_el2
    orr     x10, x10, #(1 << 34)   // E2H = 1 (VHE)
    orr     x10, x10, #(1 << 31)   // RW = 1 (AArch64 EL1)
    bic     x10, x10, #(1 << 27)   // TGE = 0
    msr     hcr_el2, x10
    isb

    msr     tpidr_el2, xzr
    adrp    x4, hv_vectors
    add     x4, x4, :lo12:hv_vectors
    msr     vbar_el2, x4
    isb

    // Enable FP/SIMD + SME/SME2 + FGT identically to boot CPU `_start`.
    mov     x11, #(3 << 20)
    mrs     x12, id_aa64pfr1_el1
    ubfx    x12, x12, #24, #4
    cbz     x12, 1f
    orr     x11, x11, #(3 << 24)
    orr     x11, x11, #(3 << 16)
1:  msr     cptr_el2, x11
    isb
    cbz     x12, 2f
    mov     x13, #(1 << 30)
    orr     x13, x13, #0xf
    msr     S3_4_C1_C2_6, x13      // SMCR_EL2
    msr     S3_4_C1_C2_5, xzr      // SMPRIMAP_EL2
    mrs     x14, id_aa64mmfr0_el1
    ubfx    x14, x14, #56, #4
    cbz     x14, 2f
    mov     x13, #(3 << 54)
    mrs     x14, S3_4_C1_C1_4      // HFGRTR_EL2
    orr     x14, x14, x13
    msr     S3_4_C1_C1_4, x14
    mrs     x14, S3_4_C1_C1_5      // HFGWTR_EL2
    orr     x14, x14, x13
    msr     S3_4_C1_C1_5, x14
    isb

2:  mrs     x13, mpidr_el1
    msr     vmpidr_el2, x13
    mov     x14, #2
    msr     S3_4_C15_C10_4, x14    // SIQ_CFG_EL1 = 2
    isb

    // Resolve cpu_id by matching (MPIDR_EL1 & 0xffff) in SECONDARY_BOOT_INFO.mpidrs[].
    and     x13, x13, #0xffff
    adrp    x20, {sec_boot_info}
    add     x20, x20, :lo12:{sec_boot_info}
    ldr     x14, [x20, #0x20]      // cpu_count
    mov     x19, #0
3:  cmp     x19, x14
    b.hs    9f
    add     x15, x20, #0x28
    ldr     x16, [x15, x19, lsl #3]
    cmp     x16, x13
    b.eq    4f
    add     x19, x19, #1
    b       3b

4:  add     x15, x20, #0xa8        // stack_tops[0] = 0x28 + 16 * 8
    ldr     x1, [x15, x19, lsl #3]
    cbz     x1, 9f
    mov     sp, x1

    // Enable the boot CPU's EL2 Stage-1 identity MMU (caches ON!).
    ldp     x1, x2, [x20, #0x00]   // el2_mair, el2_tcr
    ldp     x3, x4, [x20, #0x10]   // el2_ttbr0, el2_sctlr
    msr     mair_el2, x1
    msr     tcr_el2, x2
    msr     ttbr0_el2, x3
    isb
    tlbi    alle2
    dsb     sy
    isb
    msr     sctlr_el2, x4
    isb

    mov     x0, x19                // cpu_id
    bl      hv_secondary_main
9:  wfe
    b       9b

    // -------------------------------------------------------------------------
    // EL2 Exception Vectors (2 KiB aligned, 16 slots x 128 bytes)
    // -------------------------------------------------------------------------
    .section .text.vectors, "ax"
    .balign 2048
    .global hv_vectors
hv_vectors:
    // Slots 0..3: Current EL with SP_EL0
    .balign 128
    mov     x10, #0
    b       hv_el2_sync
    .balign 128
    mov     x10, #1
    b       hv_el2_fatal
    .balign 128
    mov     x10, #2
    b       hv_el2_fatal
    .balign 128
    mov     x10, #3
    b       hv_el2_fatal

    // Slots 4..7: Current EL with SP_ELx (normal EL2 Rust execution)
    .balign 128
    mov     x10, #4
    b       hv_el2_sync
    .balign 128
    mov     x10, #5
    b       hv_el2_fatal
    .balign 128
    mov     x10, #6
    b       hv_el2_fatal
    .balign 128
    mov     x10, #7
    b       hv_el2_fatal

    // Slots 8..11: Lower EL using AArch64 (Guest traps!)
    .balign 128
    b       hv_lower_sync
    .balign 128
    b       hv_lower_irq
    .balign 128
    b       hv_lower_fiq
    .balign 128
    b       hv_lower_serror

    // Slots 12..15: Lower EL using AArch32 (not supported on Apple Silicon)
    .balign 128
    mov     x10, #12
    b       hv_el2_fatal
    .balign 128
    mov     x10, #13
    b       hv_el2_fatal
    .balign 128
    mov     x10, #14
    b       hv_el2_fatal
    .balign 128
    mov     x10, #15
    b       hv_el2_fatal

    // EL2 synchronous abort: recover guarded MMIO loads/stores and guarded IMPDEF sysregs cleanly.
hv_el2_sync:
    mrs     x9, elr_el2
    adrp    x11, hv_guard_start
    add     x11, x11, :lo12:hv_guard_start
    cmp     x9, x11
    b.lo    hv_el2_fatal
    adrp    x11, hv_guard_end
    add     x11, x11, :lo12:hv_guard_end
    cmp     x9, x11
    b.hs    hv_el2_fatal
    mrs     x11, esr_el2
    lsr     x11, x11, #26
    cmp     x11, #0x25              // Data abort taken at EL2 (guarded MMIO)
    b.eq    1f
    adrp    x12, hv_sysreg_guard_start
    add     x12, x12, :lo12:hv_sysreg_guard_start
    cmp     x9, x12
    b.lo    hv_el2_fatal
    cmp     x11, #0x00              // UNDEF (locked/unimpl IMPDEF sysreg)
    b.eq    1f
    cmp     x11, #0x18              // Trapped MSR/MRS/SYS
    b.eq    1f
    cmp     x11, #0x3f              // Apple IMPDEF sync trap
    b.ne    hv_el2_fatal
1:  mrs     x12, mpidr_el1
    and     x11, x12, #7
    ubfx    x12, x12, #8, #3
    orr     x11, x11, x12, lsl #3
    adrp    x9, {guard_fault}
    add     x9, x9, :lo12:{guard_fault}
    mov     w12, #1
    str     w12, [x9, x11, lsl #2]
    adrp    x9, hv_guard_skip
    add     x9, x9, :lo12:hv_guard_skip
    msr     elr_el2, x9
    eret

hv_el2_fatal:
    mov     x0, x10
    mrs     x1, esr_el2
    mrs     x2, elr_el2
    mrs     x3, far_el2
    bl      hv_el2_unexpected_exception
1:  wfe
    b       1b

    // -------------------------------------------------------------------------
    // Coroutine-style guest entry:
    //   extern "C" fn hv_enter_guest(frame: *mut GuestFrame, cpu_id: u64) -> u64
    // Saves EL2 callee-saved context on the EL2 stack, stashes [frame_ptr, cpu_id] at [sp+96..+112]
    // using TPIDR_EL2 -> saved_sp, and erets into EL1/EL0.
    // On any Lower-EL trap, saves full GuestFrame, calls `hv_guest_trap(frame, kind, cpu_id)`:
    //   return 0 -> eret straight back to guest (fast path)
    //   return != 0 -> return that exit code directly from `hv_enter_guest`!
    // -------------------------------------------------------------------------
    .section .text, "ax"
    .global hv_enter_guest
    .type hv_enter_guest, %function
hv_enter_guest:
    // Save EL2 callee-saved GPRs (x19..x30) + (GuestFrame*, cpu_id) + callee-saved FP regs (d8..d15) = 176 B.
    stp     x29, x30, [sp, #-176]!
    stp     x19, x20, [sp, #16]
    stp     x21, x22, [sp, #32]
    stp     x23, x24, [sp, #48]
    stp     x25, x26, [sp, #64]
    stp     x27, x28, [sp, #80]
    stp     x0,  x1,  [sp, #96]    // [sp+96]=GuestFrame*, [sp+104]=cpu_id
    stp     d8,  d9,  [sp, #112]
    stp     d10, d11, [sp, #128]
    stp     d12, d13, [sp, #144]
    stp     d14, d15, [sp, #160]

    // Record EL2 return stack pointer in TPIDR_EL2.
    mov     x9, sp
    msr     tpidr_el2, x9

hv_resume_frame:
    // x0 = GuestFrame*
    ldr     x9,  [x0, #31 * 8]     // sp_el0
    ldr     x10, [x0, #32 * 8]     // elr_el2
    ldr     x11, [x0, #33 * 8]     // spsr_el2
    msr     sp_el0, x9
    msr     elr_el2, x10
    msr     spsr_el2, x11

    // Restore full guest FP/SIMD state (FPCR, FPSR, q0..q31) before GPRs.
    ldp     x9,  x10, [x0, #38 * 8]
    msr     fpcr, x9
    msr     fpsr, x10
    add     x9,  x0,  #40 * 8
    ldp     q0,  q1,  [x9], #32
    ldp     q2,  q3,  [x9], #32
    ldp     q4,  q5,  [x9], #32
    ldp     q6,  q7,  [x9], #32
    ldp     q8,  q9,  [x9], #32
    ldp     q10, q11, [x9], #32
    ldp     q12, q13, [x9], #32
    ldp     q14, q15, [x9], #32
    ldp     q16, q17, [x9], #32
    ldp     q18, q19, [x9], #32
    ldp     q20, q21, [x9], #32
    ldp     q22, q23, [x9], #32
    ldp     q24, q25, [x9], #32
    ldp     q26, q27, [x9], #32
    ldp     q28, q29, [x9], #32
    ldp     q30, q31, [x9], #32

    ldp     x2,  x3,  [x0, #2 * 8]
    ldp     x4,  x5,  [x0, #4 * 8]
    ldp     x6,  x7,  [x0, #6 * 8]
    ldp     x8,  x9,  [x0, #8 * 8]
    ldp     x10, x11, [x0, #10 * 8]
    ldp     x12, x13, [x0, #12 * 8]
    ldp     x14, x15, [x0, #14 * 8]
    ldp     x16, x17, [x0, #16 * 8]
    ldp     x18, x19, [x0, #18 * 8]
    ldp     x20, x21, [x0, #20 * 8]
    ldp     x22, x23, [x0, #22 * 8]
    ldp     x24, x25, [x0, #24 * 8]
    ldp     x26, x27, [x0, #26 * 8]
    ldp     x28, x29, [x0, #28 * 8]
    ldr     x30,      [x0, #30 * 8]
    ldp     x0,  x1,  [x0, #0 * 8]
    eret

    // Lower-EL vector stubs: save guest x0/x1 temporarily on EL2 stack, then store all regs
    // directly into GuestFrame* retrieved from [TPIDR_EL2 + 96].
hv_lower_sync:
    stp     x0, x1, [sp, #-16]!
    mov     x1, #0
    b       hv_lower_common
hv_lower_irq:
    stp     x0, x1, [sp, #-16]!
    mov     x1, #1
    b       hv_lower_common
hv_lower_fiq:
    stp     x0, x1, [sp, #-16]!
    mov     x1, #2
    b       hv_lower_common
hv_lower_serror:
    stp     x0, x1, [sp, #-16]!
    mov     x1, #3
    b       hv_lower_common

hv_lower_common:
    // Save x2/x3 too before reading TPIDR_EL2. (x1 holds trap kind; never clobber x1!)
    stp     x2, x3, [sp, #-16]!
    mrs     x2, tpidr_el2
    ldr     x0, [x2, #96]          // GuestFrame*

    // Pop original guest x2/x3 and x0/x1 and store into GuestFrame.
    ldp     x2, x3, [sp], #16
    stp     x2, x3, [x0, #2 * 8]
    ldp     x2, x3, [sp], #16      // x2 = guest x0, x3 = guest x1
    stp     x2, x3, [x0, #0 * 8]

    stp     x4,  x5,  [x0, #4 * 8]
    stp     x6,  x7,  [x0, #6 * 8]
    stp     x8,  x9,  [x0, #8 * 8]
    stp     x10, x11, [x0, #10 * 8]
    stp     x12, x13, [x0, #12 * 8]
    stp     x14, x15, [x0, #14 * 8]
    stp     x16, x17, [x0, #16 * 8]
    stp     x18, x19, [x0, #18 * 8]
    stp     x20, x21, [x0, #20 * 8]
    stp     x22, x23, [x0, #22 * 8]
    stp     x24, x25, [x0, #24 * 8]
    stp     x26, x27, [x0, #26 * 8]
    stp     x28, x29, [x0, #28 * 8]
    str     x30,      [x0, #30 * 8]

    mrs     x9,  sp_el0
    mrs     x10, elr_el2
    mrs     x11, spsr_el2
    mrs     x12, esr_el2
    mrs     x13, far_el2
    mrs     x14, hpfar_el2
    mrs     x15, afsr1_el2
    stp     x9,  x10, [x0, #31 * 8]
    stp     x11, x12, [x0, #33 * 8]
    stp     x13, x14, [x0, #35 * 8]
    str     x15,      [x0, #37 * 8]

    // Preserve full guest FP/SIMD state (FPCR, FPSR, q0..q31) before calling Rust EL2 code.
    mrs     x9,  fpcr
    mrs     x10, fpsr
    stp     x9,  x10, [x0, #38 * 8]
    add     x9,  x0,  #40 * 8
    stp     q0,  q1,  [x9], #32
    stp     q2,  q3,  [x9], #32
    stp     q4,  q5,  [x9], #32
    stp     q6,  q7,  [x9], #32
    stp     q8,  q9,  [x9], #32
    stp     q10, q11, [x9], #32
    stp     q12, q13, [x9], #32
    stp     q14, q15, [x9], #32
    stp     q16, q17, [x9], #32
    stp     q18, q19, [x9], #32
    stp     q20, q21, [x9], #32
    stp     q22, q23, [x9], #32
    stp     q24, q25, [x9], #32
    stp     q26, q27, [x9], #32
    stp     q28, q29, [x9], #32
    stp     q30, q31, [x9], #32

    // Call Rust trap handler: extern "C" fn hv_guest_trap(frame: *mut GuestFrame, kind: u64, cpu_id: u64) -> u64
    mov     x19, x0                // preserve GuestFrame* across C call
    mrs     x9,  tpidr_el2
    ldr     x2,  [x9, #104]        // cpu_id
    bl      hv_guest_trap
    cbnz    x0, hv_exit_to_host

    // Fast path: resume guest immediately!
    mov     x0, x19
    b       hv_resume_frame

hv_exit_to_host:
    // x0 holds non-zero exit code; restore EL2 callee-saved state and return from hv_enter_guest.
    mrs     x9, tpidr_el2
    mov     sp, x9
    ldp     d14, d15, [sp, #160]
    ldp     d12, d13, [sp, #144]
    ldp     d10, d11, [sp, #128]
    ldp     d8,  d9,  [sp, #112]
    ldp     x27, x28, [sp, #80]
    ldp     x25, x26, [sp, #64]
    ldp     x23, x24, [sp, #48]
    ldp     x21, x22, [sp, #32]
    ldp     x19, x20, [sp, #16]
    ldp     x29, x30, [sp], #176
    ret

    // -------------------------------------------------------------------------
    // Guarded MMIO accessors (8/16/32/64-bit) recovered by hv_el2_sync
    // -------------------------------------------------------------------------
    .balign 4
hv_guard_skip:
    mov     x0, #0
    ret
    .balign 4
hv_guard_start:
    .global hv_guard_ld8
hv_guard_ld8:
    ldrb    w0, [x0]
    ret
    .global hv_guard_ld16
hv_guard_ld16:
    ldrh    w0, [x0]
    ret
    .global hv_guard_ld32
hv_guard_ld32:
    ldr     w0, [x0]
    ret
    .global hv_guard_ld64
hv_guard_ld64:
    ldr     x0, [x0]
    ret
    .global hv_guard_st8
hv_guard_st8:
    strb    w1, [x0]
    dsb     sy
    ret
    .global hv_guard_st16
hv_guard_st16:
    strh    w1, [x0]
    dsb     sy
    ret
    .global hv_guard_st32
hv_guard_st32:
    str     w1, [x0]
    dsb     sy
    ret
    .global hv_guard_st64
hv_guard_st64:
    str     x1, [x0]
    dsb     sy
    ret

    // -------------------------------------------------------------------------
    // Guarded hardware sysreg accessors (recovered by hv_el2_sync if locked/unimpl)
    // -------------------------------------------------------------------------
    .macro hv_sr_ro name, reg
    .global hv_mrs_\name
hv_mrs_\name:
    isb
    mrs     x0, \reg
    ret
    .endm

    .macro hv_sr_wo name, reg
    .global hv_msr_\name
hv_msr_\name:
    msr     \reg, x0
    isb
    ret
    .endm

    .macro hv_sr_rw name, reg
    .global hv_mrs_\name
hv_mrs_\name:
    isb
    mrs     x0, \reg
    ret
    .global hv_msr_\name
hv_msr_\name:
    msr     \reg, x0
    isb
    ret
    .endm

hv_sysreg_guard_start:
    // Apple 24 MHz counters & kernel virtual timer (spec §9.5.1, §9.5.2)
    hv_sr_ro kernel_cntvct,  S3_4_C15_C11_7
    hv_sr_ro cntvct_alias,   S3_4_C15_C10_6
    hv_sr_ro kcntv_ctl,      S3_1_C15_C0_5
    hv_sr_ro kcntv_tval,     S3_1_C15_C15_4

    // Core PMU control, status & counters (spec §9.5.1, §9.5.3 Bucket A)
    hv_sr_rw pmcr0,          S3_1_C15_C0_0
    hv_sr_rw pmcr1,          S3_1_C15_C1_0
    hv_sr_rw pmcr2,          S3_1_C15_C2_0
    hv_sr_rw pmcr3,          S3_1_C15_C3_0
    hv_sr_rw pmcr4,          S3_1_C15_C4_0
    hv_sr_rw pmesr0,         S3_1_C15_C5_0
    hv_sr_rw pmesr1,         S3_1_C15_C6_0
    hv_sr_rw pmu_p7,         S3_1_C15_C7_0
    hv_sr_rw pmu_p8,         S3_1_C15_C8_0
    hv_sr_rw pmu_p9,         S3_1_C15_C9_0
    hv_sr_rw pmu_p10,        S3_1_C15_C10_0
    hv_sr_rw pmu_cpc_ctl,    S3_1_C15_C7_2
    hv_sr_rw pmsr,           S3_1_C15_C13_0
    hv_sr_ro ppm_telem,      S3_1_C15_C13_3

    hv_sr_rw pmc0,           S3_2_C15_C0_0
    hv_sr_rw pmc1,           S3_2_C15_C1_0
    hv_sr_rw pmc2,           S3_2_C15_C2_0
    hv_sr_rw pmc3,           S3_2_C15_C3_0
    hv_sr_rw pmc4,           S3_2_C15_C4_0
    hv_sr_rw pmc5,           S3_2_C15_C5_0
    hv_sr_rw pmc6,           S3_2_C15_C6_0
    hv_sr_rw pmc7,           S3_2_C15_C7_0
    hv_sr_rw pmc8,           S3_2_C15_C9_0
    hv_sr_rw pmc9,           S3_2_C15_C10_0
    hv_sr_rw pmc12,          S3_2_C15_C12_0
    hv_sr_rw pmc13,          S3_2_C15_C13_0
    hv_sr_rw pmc14,          S3_2_C15_C14_0
    hv_sr_rw pmc15,          S3_2_C15_C15_0

    // Energy accumulators
    hv_sr_rw core_nrg,       S3_7_C15_C1_1
    hv_sr_rw core_srm_nrg,   S3_7_C15_C3_1

    // Fast IPI
    hv_sr_wo ipi_rr_local,   S3_5_C15_C0_0
    hv_sr_wo ipi_rr_global,  S3_5_C15_C0_1
    hv_sr_rw ipi_sr,         S3_5_C15_C1_1
    hv_sr_rw ipi_cr,         S3_5_C15_C3_1

    // Uncore PMU (UPMCR*, UPMSR, UPMC* — S3_7_C15_C*_4 / _5)
    hv_sr_rw upmc_0_4,       S3_7_C15_C0_4
    hv_sr_rw upmc_1_4,       S3_7_C15_C1_4
    hv_sr_rw upmc_2_4,       S3_7_C15_C2_4
    hv_sr_rw upmc_3_4,       S3_7_C15_C3_4
    hv_sr_rw upmc_4_4,       S3_7_C15_C4_4
    hv_sr_rw upmc_5_4,       S3_7_C15_C5_4
    hv_sr_rw upmc_6_4,       S3_7_C15_C6_4
    hv_sr_rw upmc_7_4,       S3_7_C15_C7_4
    hv_sr_rw upmc_8_4,       S3_7_C15_C8_4
    hv_sr_rw upmc_9_4,       S3_7_C15_C9_4
    hv_sr_rw upmc_10_4,      S3_7_C15_C10_4
    hv_sr_rw upmc_11_4,      S3_7_C15_C11_4
    hv_sr_rw upmc_12_4,      S3_7_C15_C12_4
    hv_sr_rw upmc_13_4,      S3_7_C15_C13_4
    hv_sr_rw upmc_14_4,      S3_7_C15_C14_4
    hv_sr_rw upmc_15_4,      S3_7_C15_C15_4
    hv_sr_rw upmc_0_5,       S3_7_C15_C0_5
    hv_sr_rw upmc_1_5,       S3_7_C15_C1_5
    hv_sr_rw upmc_2_5,       S3_7_C15_C2_5
    hv_sr_rw upmc_3_5,       S3_7_C15_C3_5
    hv_sr_rw upmc_4_5,       S3_7_C15_C4_5
    hv_sr_rw upmc_5_5,       S3_7_C15_C5_5
    hv_sr_rw upmc_6_5,       S3_7_C15_C6_5
    hv_sr_rw upmc_7_5,       S3_7_C15_C7_5
    hv_sr_rw upmc_8_5,       S3_7_C15_C8_5
    hv_sr_rw upmc_9_5,       S3_7_C15_C9_5
    hv_sr_rw upmc_10_5,      S3_7_C15_C10_5
    hv_sr_rw upmc_11_5,      S3_7_C15_C11_5
    hv_sr_rw upmc_12_5,      S3_7_C15_C12_5
    hv_sr_rw upmc_13_5,      S3_7_C15_C13_5
    hv_sr_rw upmc_14_5,      S3_7_C15_C14_5
    hv_sr_rw upmc_15_5,      S3_7_C15_C15_5

    // CTRR bounds, rorgn diagnostic bounds, ACTLR_EL12 & guest EL02 arch timers
    hv_sr_ro ctrr_lower,     S3_0_C11_C0_0
    hv_sr_ro ctrr_upper,     S3_0_C11_C0_1
    hv_sr_ro ctrr_rorgn_lo,  S3_0_C11_C1_2
    hv_sr_ro ctrr_rorgn_hi,  S3_0_C11_C1_3
    hv_sr_rw actlr_el12,     S3_5_C1_C0_1
    hv_sr_rw cntp_tval_el02, S3_5_C14_C2_0
    hv_sr_rw cntp_ctl_el02,  S3_5_C14_C2_1
    hv_sr_rw cntp_cval_el02, S3_5_C14_C2_2
    hv_sr_rw cntv_tval_el02, S3_5_C14_C3_0
    hv_sr_rw cntv_ctl_el02,  S3_5_C14_C3_1
    hv_sr_rw cntv_cval_el02, S3_5_C14_C3_2
hv_guard_end:
"#,
    guard_fault = sym GUARD_FAULT,
    sec_boot_info = sym crate::smp::SECONDARY_BOOT_INFO,
);

extern "C" {
    pub fn hv_enter_guest(frame: *mut GuestFrame, cpu_id: u64) -> u64;
    pub fn hv_secondary_el2_entry() -> !;
    fn hv_guard_ld8(addr: u64) -> u8;
    fn hv_guard_ld16(addr: u64) -> u16;
    fn hv_guard_ld32(addr: u64) -> u32;
    fn hv_guard_ld64(addr: u64) -> u64;
    fn hv_guard_st8(addr: u64, val: u8);
    fn hv_guard_st16(addr: u64, val: u16);
    fn hv_guard_st32(addr: u64, val: u32);
    fn hv_guard_st64(addr: u64, val: u64);

    fn hv_mrs_kernel_cntvct() -> u64;
    fn hv_mrs_cntvct_alias() -> u64;
    fn hv_mrs_kcntv_ctl() -> u64;
    fn hv_mrs_kcntv_tval() -> u64;

    fn hv_mrs_pmcr0() -> u64;
    fn hv_msr_pmcr0(v: u64);
    fn hv_mrs_pmcr1() -> u64;
    fn hv_msr_pmcr1(v: u64);
    fn hv_mrs_pmcr2() -> u64;
    fn hv_msr_pmcr2(v: u64);
    fn hv_mrs_pmcr3() -> u64;
    fn hv_msr_pmcr3(v: u64);
    fn hv_mrs_pmcr4() -> u64;
    fn hv_msr_pmcr4(v: u64);
    fn hv_mrs_pmesr0() -> u64;
    fn hv_msr_pmesr0(v: u64);
    fn hv_mrs_pmesr1() -> u64;
    fn hv_msr_pmesr1(v: u64);
    fn hv_mrs_pmu_p7() -> u64;
    fn hv_msr_pmu_p7(v: u64);
    fn hv_mrs_pmu_p8() -> u64;
    fn hv_msr_pmu_p8(v: u64);
    fn hv_mrs_pmu_p9() -> u64;
    fn hv_msr_pmu_p9(v: u64);
    fn hv_mrs_pmu_p10() -> u64;
    fn hv_msr_pmu_p10(v: u64);
    fn hv_mrs_pmu_cpc_ctl() -> u64;
    fn hv_msr_pmu_cpc_ctl(v: u64);
    fn hv_mrs_pmsr() -> u64;
    fn hv_msr_pmsr(v: u64);
    fn hv_mrs_ppm_telem() -> u64;

    fn hv_mrs_pmc0() -> u64;
    fn hv_msr_pmc0(v: u64);
    fn hv_mrs_pmc1() -> u64;
    fn hv_msr_pmc1(v: u64);
    fn hv_mrs_pmc2() -> u64;
    fn hv_msr_pmc2(v: u64);
    fn hv_mrs_pmc3() -> u64;
    fn hv_msr_pmc3(v: u64);
    fn hv_mrs_pmc4() -> u64;
    fn hv_msr_pmc4(v: u64);
    fn hv_mrs_pmc5() -> u64;
    fn hv_msr_pmc5(v: u64);
    fn hv_mrs_pmc6() -> u64;
    fn hv_msr_pmc6(v: u64);
    fn hv_mrs_pmc7() -> u64;
    fn hv_msr_pmc7(v: u64);
    fn hv_mrs_pmc8() -> u64;
    fn hv_msr_pmc8(v: u64);
    fn hv_mrs_pmc9() -> u64;
    fn hv_msr_pmc9(v: u64);
    fn hv_mrs_pmc12() -> u64;
    fn hv_msr_pmc12(v: u64);
    fn hv_mrs_pmc13() -> u64;
    fn hv_msr_pmc13(v: u64);
    fn hv_mrs_pmc14() -> u64;
    fn hv_msr_pmc14(v: u64);
    fn hv_mrs_pmc15() -> u64;
    fn hv_msr_pmc15(v: u64);

    fn hv_mrs_core_nrg() -> u64;
    fn hv_msr_core_nrg(v: u64);
    fn hv_mrs_core_srm_nrg() -> u64;
    fn hv_msr_core_srm_nrg(v: u64);

    fn hv_msr_ipi_rr_local(v: u64);
    fn hv_msr_ipi_rr_global(v: u64);
    fn hv_mrs_ipi_sr() -> u64;
    fn hv_msr_ipi_sr(v: u64);
    fn hv_mrs_ipi_cr() -> u64;
    fn hv_msr_ipi_cr(v: u64);

    fn hv_mrs_upmc_0_4() -> u64;
    fn hv_msr_upmc_0_4(v: u64);
    fn hv_mrs_upmc_1_4() -> u64;
    fn hv_msr_upmc_1_4(v: u64);
    fn hv_mrs_upmc_2_4() -> u64;
    fn hv_msr_upmc_2_4(v: u64);
    fn hv_mrs_upmc_3_4() -> u64;
    fn hv_msr_upmc_3_4(v: u64);
    fn hv_mrs_upmc_4_4() -> u64;
    fn hv_msr_upmc_4_4(v: u64);
    fn hv_mrs_upmc_5_4() -> u64;
    fn hv_msr_upmc_5_4(v: u64);
    fn hv_mrs_upmc_6_4() -> u64;
    fn hv_msr_upmc_6_4(v: u64);
    fn hv_mrs_upmc_7_4() -> u64;
    fn hv_msr_upmc_7_4(v: u64);
    fn hv_mrs_upmc_8_4() -> u64;
    fn hv_msr_upmc_8_4(v: u64);
    fn hv_mrs_upmc_9_4() -> u64;
    fn hv_msr_upmc_9_4(v: u64);
    fn hv_mrs_upmc_10_4() -> u64;
    fn hv_msr_upmc_10_4(v: u64);
    fn hv_mrs_upmc_11_4() -> u64;
    fn hv_msr_upmc_11_4(v: u64);
    fn hv_mrs_upmc_12_4() -> u64;
    fn hv_msr_upmc_12_4(v: u64);
    fn hv_mrs_upmc_13_4() -> u64;
    fn hv_msr_upmc_13_4(v: u64);
    fn hv_mrs_upmc_14_4() -> u64;
    fn hv_msr_upmc_14_4(v: u64);
    fn hv_mrs_upmc_15_4() -> u64;
    fn hv_msr_upmc_15_4(v: u64);
    fn hv_mrs_upmc_0_5() -> u64;
    fn hv_msr_upmc_0_5(v: u64);
    fn hv_mrs_upmc_1_5() -> u64;
    fn hv_msr_upmc_1_5(v: u64);
    fn hv_mrs_upmc_2_5() -> u64;
    fn hv_msr_upmc_2_5(v: u64);
    fn hv_mrs_upmc_3_5() -> u64;
    fn hv_msr_upmc_3_5(v: u64);
    fn hv_mrs_upmc_4_5() -> u64;
    fn hv_msr_upmc_4_5(v: u64);
    fn hv_mrs_upmc_5_5() -> u64;
    fn hv_msr_upmc_5_5(v: u64);
    fn hv_mrs_upmc_6_5() -> u64;
    fn hv_msr_upmc_6_5(v: u64);
    fn hv_mrs_upmc_7_5() -> u64;
    fn hv_msr_upmc_7_5(v: u64);
    fn hv_mrs_upmc_8_5() -> u64;
    fn hv_msr_upmc_8_5(v: u64);
    fn hv_mrs_upmc_9_5() -> u64;
    fn hv_msr_upmc_9_5(v: u64);
    fn hv_mrs_upmc_10_5() -> u64;
    fn hv_msr_upmc_10_5(v: u64);
    fn hv_mrs_upmc_11_5() -> u64;
    fn hv_msr_upmc_11_5(v: u64);
    fn hv_mrs_upmc_12_5() -> u64;
    fn hv_msr_upmc_12_5(v: u64);
    fn hv_mrs_upmc_13_5() -> u64;
    fn hv_msr_upmc_13_5(v: u64);
    fn hv_mrs_upmc_14_5() -> u64;
    fn hv_msr_upmc_14_5(v: u64);
    fn hv_mrs_upmc_15_5() -> u64;
    fn hv_msr_upmc_15_5(v: u64);

    fn hv_mrs_ctrr_lower() -> u64;
    fn hv_mrs_ctrr_upper() -> u64;
    fn hv_mrs_ctrr_rorgn_lo() -> u64;
    fn hv_mrs_ctrr_rorgn_hi() -> u64;
    fn hv_mrs_actlr_el12() -> u64;
    fn hv_msr_actlr_el12(v: u64);
    fn hv_mrs_cntp_tval_el02() -> u64;
    fn hv_msr_cntp_tval_el02(v: u64);
    fn hv_mrs_cntp_ctl_el02() -> u64;
    fn hv_msr_cntp_ctl_el02(v: u64);
    fn hv_mrs_cntp_cval_el02() -> u64;
    fn hv_msr_cntp_cval_el02(v: u64);
    fn hv_mrs_cntv_tval_el02() -> u64;
    fn hv_msr_cntv_tval_el02(v: u64);
    fn hv_mrs_cntv_ctl_el02() -> u64;
    fn hv_msr_cntv_ctl_el02(v: u64);
    fn hv_mrs_cntv_cval_el02() -> u64;
    fn hv_msr_cntv_cval_el02(v: u64);
}

#[inline]
fn run_guarded_mrs(f: unsafe extern "C" fn() -> u64) -> Option<u64> {
    let slot = mpidr_slot();
    GUARD_FAULT[slot].store(0, Ordering::SeqCst);
    // SAFETY: `f` lives inside `[hv_sysreg_guard_start, hv_guard_end)` recovered by `hv_el2_sync`.
    let v = unsafe { f() };
    (GUARD_FAULT[slot].load(Ordering::SeqCst) == 0).then_some(v)
}

#[inline]
fn run_guarded_msr(f: unsafe extern "C" fn(u64), val: u64) -> bool {
    let slot = mpidr_slot();
    GUARD_FAULT[slot].store(0, Ordering::SeqCst);
    // SAFETY: `f` lives inside `[hv_sysreg_guard_start, hv_guard_end)` recovered by `hv_el2_sync`.
    unsafe { f(val) };
    GUARD_FAULT[slot].load(Ordering::SeqCst) == 0
}

/// Fault-guarded hardware `MRS` for Apple/ARM64 sysreg identified by `SysRegIss::key(op0,op1,crn,crm,op2)`.
/// Returns `None` if unsupported or locked on the current silicon/core class.
pub fn guarded_mrs_key(key: u16) -> Option<u64> {
    use makepad_os_apple_core::apple_hv_s2::SysRegIss;
    const fn k(op0: u8, op1: u8, crn: u8, crm: u8, op2: u8) -> u16 {
        SysRegIss::key(op0, op1, crn, crm, op2)
    }
    let f: unsafe extern "C" fn() -> u64 = match key {
        x if x == k(3, 4, 15, 11, 7) => hv_mrs_kernel_cntvct,
        x if x == k(3, 4, 15, 10, 6) => hv_mrs_cntvct_alias,
        x if x == k(3, 1, 15, 0, 5) => hv_mrs_kcntv_ctl,
        x if x == k(3, 1, 15, 15, 4) => hv_mrs_kcntv_tval,
        x if x == k(3, 1, 15, 0, 0) => hv_mrs_pmcr0,
        x if x == k(3, 1, 15, 1, 0) => hv_mrs_pmcr1,
        x if x == k(3, 1, 15, 2, 0) => hv_mrs_pmcr2,
        x if x == k(3, 1, 15, 3, 0) => hv_mrs_pmcr3,
        x if x == k(3, 1, 15, 4, 0) => hv_mrs_pmcr4,
        x if x == k(3, 1, 15, 5, 0) => hv_mrs_pmesr0,
        x if x == k(3, 1, 15, 6, 0) => hv_mrs_pmesr1,
        x if x == k(3, 1, 15, 7, 0) => hv_mrs_pmu_p7,
        x if x == k(3, 1, 15, 8, 0) => hv_mrs_pmu_p8,
        x if x == k(3, 1, 15, 9, 0) => hv_mrs_pmu_p9,
        x if x == k(3, 1, 15, 10, 0) => hv_mrs_pmu_p10,
        x if x == k(3, 1, 15, 7, 2) => hv_mrs_pmu_cpc_ctl,
        x if x == k(3, 1, 15, 13, 0) => hv_mrs_pmsr,
        x if x == k(3, 1, 15, 13, 3) => hv_mrs_ppm_telem,
        x if x == k(3, 2, 15, 0, 0) => hv_mrs_pmc0,
        x if x == k(3, 2, 15, 1, 0) => hv_mrs_pmc1,
        x if x == k(3, 2, 15, 2, 0) => hv_mrs_pmc2,
        x if x == k(3, 2, 15, 3, 0) => hv_mrs_pmc3,
        x if x == k(3, 2, 15, 4, 0) => hv_mrs_pmc4,
        x if x == k(3, 2, 15, 5, 0) => hv_mrs_pmc5,
        x if x == k(3, 2, 15, 6, 0) => hv_mrs_pmc6,
        x if x == k(3, 2, 15, 7, 0) => hv_mrs_pmc7,
        x if x == k(3, 2, 15, 9, 0) => hv_mrs_pmc8,
        x if x == k(3, 2, 15, 10, 0) => hv_mrs_pmc9,
        x if x == k(3, 2, 15, 12, 0) => hv_mrs_pmc12,
        x if x == k(3, 2, 15, 13, 0) => hv_mrs_pmc13,
        x if x == k(3, 2, 15, 14, 0) => hv_mrs_pmc14,
        x if x == k(3, 2, 15, 15, 0) => hv_mrs_pmc15,
        x if x == k(3, 7, 15, 1, 1) => hv_mrs_core_nrg,
        x if x == k(3, 7, 15, 3, 1) => hv_mrs_core_srm_nrg,
        x if x == k(3, 5, 15, 1, 1) => hv_mrs_ipi_sr,
        x if x == k(3, 5, 15, 3, 1) => hv_mrs_ipi_cr,
        x if x == k(3, 7, 15, 0, 4) => hv_mrs_upmc_0_4,
        x if x == k(3, 7, 15, 1, 4) => hv_mrs_upmc_1_4,
        x if x == k(3, 7, 15, 2, 4) => hv_mrs_upmc_2_4,
        x if x == k(3, 7, 15, 3, 4) => hv_mrs_upmc_3_4,
        x if x == k(3, 7, 15, 4, 4) => hv_mrs_upmc_4_4,
        x if x == k(3, 7, 15, 5, 4) => hv_mrs_upmc_5_4,
        x if x == k(3, 7, 15, 6, 4) => hv_mrs_upmc_6_4,
        x if x == k(3, 7, 15, 7, 4) => hv_mrs_upmc_7_4,
        x if x == k(3, 7, 15, 8, 4) => hv_mrs_upmc_8_4,
        x if x == k(3, 7, 15, 9, 4) => hv_mrs_upmc_9_4,
        x if x == k(3, 7, 15, 10, 4) => hv_mrs_upmc_10_4,
        x if x == k(3, 7, 15, 11, 4) => hv_mrs_upmc_11_4,
        x if x == k(3, 7, 15, 12, 4) => hv_mrs_upmc_12_4,
        x if x == k(3, 7, 15, 13, 4) => hv_mrs_upmc_13_4,
        x if x == k(3, 7, 15, 14, 4) => hv_mrs_upmc_14_4,
        x if x == k(3, 7, 15, 15, 4) => hv_mrs_upmc_15_4,
        x if x == k(3, 7, 15, 0, 5) => hv_mrs_upmc_0_5,
        x if x == k(3, 7, 15, 1, 5) => hv_mrs_upmc_1_5,
        x if x == k(3, 7, 15, 2, 5) => hv_mrs_upmc_2_5,
        x if x == k(3, 7, 15, 3, 5) => hv_mrs_upmc_3_5,
        x if x == k(3, 7, 15, 4, 5) => hv_mrs_upmc_4_5,
        x if x == k(3, 7, 15, 5, 5) => hv_mrs_upmc_5_5,
        x if x == k(3, 7, 15, 6, 5) => hv_mrs_upmc_6_5,
        x if x == k(3, 7, 15, 7, 5) => hv_mrs_upmc_7_5,
        x if x == k(3, 7, 15, 8, 5) => hv_mrs_upmc_8_5,
        x if x == k(3, 7, 15, 9, 5) => hv_mrs_upmc_9_5,
        x if x == k(3, 7, 15, 10, 5) => hv_mrs_upmc_10_5,
        x if x == k(3, 7, 15, 11, 5) => hv_mrs_upmc_11_5,
        x if x == k(3, 7, 15, 12, 5) => hv_mrs_upmc_12_5,
        x if x == k(3, 7, 15, 13, 5) => hv_mrs_upmc_13_5,
        x if x == k(3, 7, 15, 14, 5) => hv_mrs_upmc_14_5,
        x if x == k(3, 7, 15, 15, 5) => hv_mrs_upmc_15_5,
        x if x == k(3, 0, 11, 0, 0) => hv_mrs_ctrr_lower,
        x if x == k(3, 0, 11, 0, 1) => hv_mrs_ctrr_upper,
        x if x == k(3, 0, 11, 1, 2) => hv_mrs_ctrr_rorgn_lo,
        x if x == k(3, 0, 11, 1, 3) => hv_mrs_ctrr_rorgn_hi,
        x if x == k(3, 0, 1, 0, 1) || x == k(3, 5, 1, 0, 1) => hv_mrs_actlr_el12,
        x if x == k(3, 3, 14, 2, 0) || x == k(3, 5, 14, 2, 0) => hv_mrs_cntp_tval_el02,
        x if x == k(3, 3, 14, 2, 1) || x == k(3, 5, 14, 2, 1) => hv_mrs_cntp_ctl_el02,
        x if x == k(3, 3, 14, 2, 2) || x == k(3, 5, 14, 2, 2) => hv_mrs_cntp_cval_el02,
        x if x == k(3, 3, 14, 3, 0) || x == k(3, 5, 14, 3, 0) => hv_mrs_cntv_tval_el02,
        x if x == k(3, 3, 14, 3, 1) || x == k(3, 5, 14, 3, 1) => hv_mrs_cntv_ctl_el02,
        x if x == k(3, 3, 14, 3, 2) || x == k(3, 5, 14, 3, 2) => hv_mrs_cntv_cval_el02,
        _ => return None,
    };
    run_guarded_mrs(f)
}

/// Fault-guarded hardware `MSR` for Apple/ARM64 sysreg identified by `SysRegIss::key(op0,op1,crn,crm,op2)`.
/// Returns `false` if unsupported or locked on the current silicon/core class.
pub fn guarded_msr_key(key: u16, val: u64) -> bool {
    use makepad_os_apple_core::apple_hv_s2::SysRegIss;
    const fn k(op0: u8, op1: u8, crn: u8, crm: u8, op2: u8) -> u16 {
        SysRegIss::key(op0, op1, crn, crm, op2)
    }
    let f: unsafe extern "C" fn(u64) = match key {
        x if x == k(3, 1, 15, 0, 0) => hv_msr_pmcr0,
        x if x == k(3, 1, 15, 1, 0) => hv_msr_pmcr1,
        x if x == k(3, 1, 15, 2, 0) => hv_msr_pmcr2,
        x if x == k(3, 1, 15, 3, 0) => hv_msr_pmcr3,
        x if x == k(3, 1, 15, 4, 0) => hv_msr_pmcr4,
        x if x == k(3, 1, 15, 5, 0) => hv_msr_pmesr0,
        x if x == k(3, 1, 15, 6, 0) => hv_msr_pmesr1,
        x if x == k(3, 1, 15, 7, 0) => hv_msr_pmu_p7,
        x if x == k(3, 1, 15, 8, 0) => hv_msr_pmu_p8,
        x if x == k(3, 1, 15, 9, 0) => hv_msr_pmu_p9,
        x if x == k(3, 1, 15, 10, 0) => hv_msr_pmu_p10,
        x if x == k(3, 1, 15, 7, 2) => hv_msr_pmu_cpc_ctl,
        x if x == k(3, 1, 15, 13, 0) => hv_msr_pmsr,
        x if x == k(3, 2, 15, 0, 0) => hv_msr_pmc0,
        x if x == k(3, 2, 15, 1, 0) => hv_msr_pmc1,
        x if x == k(3, 2, 15, 2, 0) => hv_msr_pmc2,
        x if x == k(3, 2, 15, 3, 0) => hv_msr_pmc3,
        x if x == k(3, 2, 15, 4, 0) => hv_msr_pmc4,
        x if x == k(3, 2, 15, 5, 0) => hv_msr_pmc5,
        x if x == k(3, 2, 15, 6, 0) => hv_msr_pmc6,
        x if x == k(3, 2, 15, 7, 0) => hv_msr_pmc7,
        x if x == k(3, 2, 15, 9, 0) => hv_msr_pmc8,
        x if x == k(3, 2, 15, 10, 0) => hv_msr_pmc9,
        x if x == k(3, 2, 15, 12, 0) => hv_msr_pmc12,
        x if x == k(3, 2, 15, 13, 0) => hv_msr_pmc13,
        x if x == k(3, 2, 15, 14, 0) => hv_msr_pmc14,
        x if x == k(3, 2, 15, 15, 0) => hv_msr_pmc15,
        x if x == k(3, 7, 15, 1, 1) => hv_msr_core_nrg,
        x if x == k(3, 7, 15, 3, 1) => hv_msr_core_srm_nrg,
        x if x == k(3, 5, 15, 0, 0) => hv_msr_ipi_rr_local,
        x if x == k(3, 5, 15, 0, 1) => hv_msr_ipi_rr_global,
        x if x == k(3, 5, 15, 1, 1) => hv_msr_ipi_sr,
        x if x == k(3, 5, 15, 3, 1) => hv_msr_ipi_cr,
        x if x == k(3, 7, 15, 0, 4) => hv_msr_upmc_0_4,
        x if x == k(3, 7, 15, 1, 4) => hv_msr_upmc_1_4,
        x if x == k(3, 7, 15, 2, 4) => hv_msr_upmc_2_4,
        x if x == k(3, 7, 15, 3, 4) => hv_msr_upmc_3_4,
        x if x == k(3, 7, 15, 4, 4) => hv_msr_upmc_4_4,
        x if x == k(3, 7, 15, 5, 4) => hv_msr_upmc_5_4,
        x if x == k(3, 7, 15, 6, 4) => hv_msr_upmc_6_4,
        x if x == k(3, 7, 15, 7, 4) => hv_msr_upmc_7_4,
        x if x == k(3, 7, 15, 8, 4) => hv_msr_upmc_8_4,
        x if x == k(3, 7, 15, 9, 4) => hv_msr_upmc_9_4,
        x if x == k(3, 7, 15, 10, 4) => hv_msr_upmc_10_4,
        x if x == k(3, 7, 15, 11, 4) => hv_msr_upmc_11_4,
        x if x == k(3, 7, 15, 12, 4) => hv_msr_upmc_12_4,
        x if x == k(3, 7, 15, 13, 4) => hv_msr_upmc_13_4,
        x if x == k(3, 7, 15, 14, 4) => hv_msr_upmc_14_4,
        x if x == k(3, 7, 15, 15, 4) => hv_msr_upmc_15_4,
        x if x == k(3, 7, 15, 0, 5) => hv_msr_upmc_0_5,
        x if x == k(3, 7, 15, 1, 5) => hv_msr_upmc_1_5,
        x if x == k(3, 7, 15, 2, 5) => hv_msr_upmc_2_5,
        x if x == k(3, 7, 15, 3, 5) => hv_msr_upmc_3_5,
        x if x == k(3, 7, 15, 4, 5) => hv_msr_upmc_4_5,
        x if x == k(3, 7, 15, 5, 5) => hv_msr_upmc_5_5,
        x if x == k(3, 7, 15, 6, 5) => hv_msr_upmc_6_5,
        x if x == k(3, 7, 15, 7, 5) => hv_msr_upmc_7_5,
        x if x == k(3, 7, 15, 8, 5) => hv_msr_upmc_8_5,
        x if x == k(3, 7, 15, 9, 5) => hv_msr_upmc_9_5,
        x if x == k(3, 7, 15, 10, 5) => hv_msr_upmc_10_5,
        x if x == k(3, 7, 15, 11, 5) => hv_msr_upmc_11_5,
        x if x == k(3, 7, 15, 12, 5) => hv_msr_upmc_12_5,
        x if x == k(3, 7, 15, 13, 5) => hv_msr_upmc_13_5,
        x if x == k(3, 7, 15, 14, 5) => hv_msr_upmc_14_5,
        x if x == k(3, 7, 15, 15, 5) => hv_msr_upmc_15_5,
        x if x == k(3, 0, 1, 0, 1) || x == k(3, 5, 1, 0, 1) => hv_msr_actlr_el12,
        x if x == k(3, 3, 14, 2, 0) || x == k(3, 5, 14, 2, 0) => hv_msr_cntp_tval_el02,
        x if x == k(3, 3, 14, 2, 1) || x == k(3, 5, 14, 2, 1) => hv_msr_cntp_ctl_el02,
        x if x == k(3, 3, 14, 2, 2) || x == k(3, 5, 14, 2, 2) => hv_msr_cntp_cval_el02,
        x if x == k(3, 3, 14, 3, 0) || x == k(3, 5, 14, 3, 0) => hv_msr_cntv_tval_el02,
        x if x == k(3, 3, 14, 3, 1) || x == k(3, 5, 14, 3, 1) => hv_msr_cntv_ctl_el02,
        x if x == k(3, 3, 14, 3, 2) || x == k(3, 5, 14, 3, 2) => hv_msr_cntv_cval_el02,
        _ => return false,
    };
    run_guarded_msr(f, val)
}

/// Performs a fault-guarded read of `width` (1, 2, 4, or 8 bytes) from `addr`.
pub fn guarded_read(addr: u64, width: u8) -> Option<u64> {
    if addr == 0 || (addr & (u64::from(width) - 1)) != 0 {
        return None;
    }
    let slot = mpidr_slot();
    GUARD_FAULT[slot].store(0, Ordering::SeqCst);
    // SAFETY: guarded by `hv_el2_sync` recovery window `[hv_guard_start, hv_guard_end)`.
    let v = unsafe {
        match width {
            1 => u64::from(hv_guard_ld8(addr)),
            2 => u64::from(hv_guard_ld16(addr)),
            4 => u64::from(hv_guard_ld32(addr)),
            8 => hv_guard_ld64(addr),
            _ => return None,
        }
    };
    (GUARD_FAULT[slot].load(Ordering::SeqCst) == 0).then_some(v)
}

/// Performs a fault-guarded write of `width` (1, 2, 4, or 8 bytes) to `addr`.
pub fn guarded_write(addr: u64, width: u8, val: u64) -> bool {
    if addr == 0 || (addr & (u64::from(width) - 1)) != 0 {
        return false;
    }
    let slot = mpidr_slot();
    GUARD_FAULT[slot].store(0, Ordering::SeqCst);
    // SAFETY: guarded by `hv_el2_sync` recovery window `[hv_guard_start, hv_guard_end)`.
    unsafe {
        match width {
            1 => hv_guard_st8(addr, val as u8),
            2 => hv_guard_st16(addr, val as u16),
            4 => hv_guard_st32(addr, val as u32),
            8 => hv_guard_st64(addr, val),
            _ => return false,
        }
    }
    GUARD_FAULT[slot].load(Ordering::SeqCst) == 0
}

#[inline(always)]
pub fn cntpct() -> u64 {
    let v: u64;
    // SAFETY: reading physical counter has no side effects.
    unsafe { asm!("isb", "mrs {}, cntpct_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

#[inline(always)]
pub fn cntfrq() -> u64 {
    let v: u64;
    // SAFETY: reading counter frequency has no side effects.
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

#[inline(always)]
pub fn ctr_el0() -> u64 {
    let v: u64;
    // SAFETY: reading cache type register has no side effects.
    unsafe { asm!("mrs {}, ctr_el0", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

pub fn clean_dcache(start: u64, len: usize) {
    let line = 4usize << ((ctr_el0() >> 16) & 0xf);
    let mut at = (start as usize) & !(line - 1);
    let end = (start as usize).saturating_add(len);
    while at < end {
        // SAFETY: cleaning data cache lines to PoC is architecturally safe.
        unsafe { asm!("dc cvac, {}", in(reg) at, options(nostack, preserves_flags)) };
        at += line;
    }
    // SAFETY: barrier.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

pub fn invalidate_dcache(start: u64, len: usize) {
    let line = 4usize << ((ctr_el0() >> 16) & 0xf);
    let mut at = (start as usize) & !(line - 1);
    let end = (start as usize).saturating_add(len);
    while at < end {
        // SAFETY: callers invalidate only DMA-owned RX buffers.
        unsafe { asm!("dc ivac, {}", in(reg) at, options(nostack, preserves_flags)) };
        at += line;
    }
    // SAFETY: barrier.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}

pub fn clean_invalidate_dcache(start: u64, len: usize) {
    let line = 4usize << ((ctr_el0() >> 16) & 0xf);
    let mut at = (start as usize) & !(line - 1);
    let end = (start as usize).saturating_add(len);
    while at < end {
        // SAFETY: clean+invalidate to PoC before DMA/kexec.
        unsafe { asm!("dc civac, {}", in(reg) at, options(nostack, preserves_flags)) };
        at += line;
    }
    // SAFETY: barrier.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
}
