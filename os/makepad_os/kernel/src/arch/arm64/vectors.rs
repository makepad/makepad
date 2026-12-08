//! The exception vector table (`VBAR_EL1`): 16 entries of 128 bytes, 2 KiB aligned. Every
//! entry saves the whole interrupted context (general registers, `SP_EL0`, `ELR`, `SPSR`,
//! `ESR`, `FAR`, FP/SIMD state) as a `TrapFrame` on the current stack and calls `arm64_trap`,
//! which dispatches interrupts to the GIC and reports synchronous faults.

use super::{irq, pal_arm64, uart8250};
use core::arch::global_asm;

/// The saved context. The layout is the assembly's below.
#[repr(C)]
pub struct TrapFrame {
    pub x: [u64; 31],
    pub sp_el0: u64,
    pub elr: u64,
    pub spsr: u64,
    pub esr: u64,
    pub far: u64,
    pub fpcr: u64,
    pub fpsr: u64,
    pub q: [u128; 32],
}

pub const FRAME_SIZE: usize = 816;
const _: () = assert!(core::mem::size_of::<TrapFrame>() == FRAME_SIZE);
const _: () = assert!(core::mem::offset_of!(TrapFrame, fpcr) == 288 && core::mem::offset_of!(TrapFrame, q) == 304);

global_asm!(
    r#"
    .macro MKP_VENTRY kind
        .balign 0x80
        sub sp, sp, #{frame}
        stp x0, x1, [sp, #0]
        mov x1, #\kind
        b mkp_vector_common
    .endm

    .pushsection .text.vectors, "ax"
    .balign 2048
    .global makepad_arm64_vectors
makepad_arm64_vectors:
    MKP_VENTRY 0
    MKP_VENTRY 1
    MKP_VENTRY 2
    MKP_VENTRY 3
    MKP_VENTRY 4
    MKP_VENTRY 5
    MKP_VENTRY 6
    MKP_VENTRY 7
    MKP_VENTRY 8
    MKP_VENTRY 9
    MKP_VENTRY 10
    MKP_VENTRY 11
    MKP_VENTRY 12
    MKP_VENTRY 13
    MKP_VENTRY 14
    MKP_VENTRY 15

mkp_vector_common:
    stp x2, x3, [sp, #16]
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
    str x30, [sp, #240]
    mrs x2, sp_el0
    str x2, [sp, #248]
    mrs x2, elr_el1
    mrs x3, spsr_el1
    stp x2, x3, [sp, #256]
    mrs x2, esr_el1
    mrs x3, far_el1
    stp x2, x3, [sp, #272]
    mrs x2, fpcr
    mrs x3, fpsr
    stp x2, x3, [sp, #288]
    stp q0, q1, [sp, #304]
    stp q2, q3, [sp, #336]
    stp q4, q5, [sp, #368]
    stp q6, q7, [sp, #400]
    stp q8, q9, [sp, #432]
    stp q10, q11, [sp, #464]
    stp q12, q13, [sp, #496]
    stp q14, q15, [sp, #528]
    stp q16, q17, [sp, #560]
    stp q18, q19, [sp, #592]
    stp q20, q21, [sp, #624]
    stp q22, q23, [sp, #656]
    stp q24, q25, [sp, #688]
    stp q26, q27, [sp, #720]
    stp q28, q29, [sp, #752]
    stp q30, q31, [sp, #784]
    mov x0, sp
    bl {trap}
    ldp q0, q1, [sp, #304]
    ldp q2, q3, [sp, #336]
    ldp q4, q5, [sp, #368]
    ldp q6, q7, [sp, #400]
    ldp q8, q9, [sp, #432]
    ldp q10, q11, [sp, #464]
    ldp q12, q13, [sp, #496]
    ldp q14, q15, [sp, #528]
    ldp q16, q17, [sp, #560]
    ldp q18, q19, [sp, #592]
    ldp q20, q21, [sp, #624]
    ldp q22, q23, [sp, #656]
    ldp q24, q25, [sp, #688]
    ldp q26, q27, [sp, #720]
    ldp q28, q29, [sp, #752]
    ldp q30, q31, [sp, #784]
    ldp x2, x3, [sp, #288]
    msr fpcr, x2
    msr fpsr, x3
    ldp x2, x3, [sp, #256]
    msr elr_el1, x2
    msr spsr_el1, x3
    ldr x2, [sp, #248]
    msr sp_el0, x2
    ldp x0, x1, [sp, #0]
    ldp x2, x3, [sp, #16]
    ldp x4, x5, [sp, #32]
    ldp x6, x7, [sp, #48]
    ldp x8, x9, [sp, #64]
    ldp x10, x11, [sp, #80]
    ldp x12, x13, [sp, #96]
    ldp x14, x15, [sp, #112]
    ldp x16, x17, [sp, #128]
    ldp x18, x19, [sp, #144]
    ldp x20, x21, [sp, #160]
    ldp x22, x23, [sp, #176]
    ldp x24, x25, [sp, #192]
    ldp x26, x27, [sp, #208]
    ldp x28, x29, [sp, #224]
    ldr x30, [sp, #240]
    add sp, sp, #{frame}
    eret
    .popsection
"#,
    frame = const FRAME_SIZE,
    trap = sym arm64_trap,
);

/// Exception classes (`ESR_EL1.EC`) this kernel names.
pub fn ec_name(ec: u64) -> &'static str {
    match ec {
        0x00 => "unknown instruction",
        0x01 => "WFI/WFE trap",
        0x07 => "FP/SIMD access trap",
        0x0E => "illegal execution state",
        0x15 => "SVC",
        0x18 => "system register trap",
        0x20 => "instruction abort (lower EL)",
        0x21 => "instruction abort",
        0x22 => "PC alignment fault",
        0x24 => "data abort (lower EL)",
        0x25 => "data abort",
        0x26 => "SP alignment fault",
        0x2F => "SError",
        0x3C => "BRK",
        _ => "other",
    }
}

/// Fault status (`ESR.ISS.DFSC/IFSC`) of an abort, for the report.
fn fault_status(iss: u64) -> &'static str {
    match iss & 0x3F {
        0x04..=0x07 => "translation fault",
        0x09..=0x0B => "access flag fault",
        0x0D..=0x0F => "permission fault",
        0x21 => "alignment fault",
        0x10 => "synchronous external abort",
        _ => "",
    }
}

/// `kind`: entry group (0 current EL with SP_EL0, 1 current EL with SP_ELx, 2 lower EL
/// AArch64, 3 lower EL AArch32) times 4, plus 0 synchronous, 1 IRQ, 2 FIQ, 3 SError.
extern "C" fn arm64_trap(frame: &mut TrapFrame, kind: u64) {
    match kind & 3 {
        1 => irq::handle_irq(frame),
        0 => {
            if frame.elr >> 48 == 0 && super::sched_arm64::thread_is_rt() != 0 {
                super::sched_arm64::stop_faulted_rt();
            }
            if pal_arm64::try_fault_hook(frame) {
                return;
            }
            fatal_frame("synchronous exception", frame, kind)
        }
        2 => fatal_frame("FIQ", frame, kind),
        _ => fatal_frame("SError", frame, kind),
    }
}

fn fatal_frame(what: &str, frame: &TrapFrame, kind: u64) -> ! {
    let ec = frame.esr >> 26;
    let iss = frame.esr & 0x1FF_FFFF;
    uart8250::fatal(|w| {
        let _ = writeln!(
            w,
            "[FAULT] {} on core {}: {} ({}{}) ESR={:#x} FAR={:#x} ELR={:#x} SPSR={:#x} vector={}",
            what,
            super::core_index(),
            ec_name(ec),
            fault_status(iss),
            if matches!(ec, 0x24 | 0x25) && iss & (1 << 6) != 0 { ", write" } else { "" },
            frame.esr,
            frame.far,
            frame.elr,
            frame.spsr,
            kind
        );
        let _ = writeln!(w, "  x0={:#x} x1={:#x} x2={:#x} x29(fp)={:#x} x30(lr)={:#x}", frame.x[0], frame.x[1], frame.x[2], frame.x[29], frame.x[30]);
    })
}
