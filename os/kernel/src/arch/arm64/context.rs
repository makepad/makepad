//! Saved at an AAPCS64 call boundary. An asynchronous switch also has the complete
//! vector frame on this thread's committed exception stack.
use core::arch::global_asm;

pub(super) fn is_kernel_thread_mode(spsr: u64) -> bool {
    #[cfg(feature = "board-apple")]
    let current_el = {
        let el: u64;
        // SAFETY: CurrentEL is readable at both kernel entry levels.
        unsafe { core::arch::asm!("mrs {}, CurrentEL", out(reg) el, options(nomem, nostack, preserves_flags)) };
        el
    };
    #[cfg(not(feature = "board-apple"))]
    let current_el = 1 << 2;
    super::hv_pal::kernel_thread_mode(spsr, current_el)
}

#[repr(C)]
pub struct CpuContext {
    pub x19_x30: [u64; 12],
    pub sp: u64,
    pub tpidr_el0: u64,
    pub d8_d15: [u64; 8],
    // EL1t and VHE EL2t use SP_EL0 for demand-paged application stacks. Exceptions always enter
    // with SPSel=1 (SP_EL1 or SP_EL2). Saving SPSel preserves both modes across migration.
    pub(super) sp_el0: u64,
    spsel: u64,
    fpcr: u64,
    fpsr: u64,
}

impl CpuContext {
    pub const EMPTY: Self = Self {
        x19_x30: [0; 12], sp: 0, tpidr_el0: 0, d8_d15: [0; 8],
        sp_el0: 0, spsel: 1, fpcr: 0, fpsr: 0,
    };
}
const _: () = {
    assert!(core::mem::offset_of!(CpuContext, sp) == 96);
    assert!(core::mem::offset_of!(CpuContext, d8_d15) == 112);
    assert!(core::mem::offset_of!(CpuContext, sp_el0) == 176);
    assert!(core::mem::size_of::<CpuContext>() == 208);
};

pub fn init_context(stack_top: u64, trampoline: extern "C" fn() -> !, tpidr_el0: u64) -> CpuContext {
    let mut ctx = CpuContext::EMPTY;
    ctx.sp = stack_top & !15;
    ctx.x19_x30[11] = trampoline as usize as u64;
    ctx.tpidr_el0 = tpidr_el0;
    ctx
}

extern "C" {
    pub fn arm64_switch_context(old: *mut CpuContext, new: *const CpuContext);
    pub fn arm64_call_on_stack(entry: extern "C" fn(*mut u8), arg: *mut u8, top: u64);
}

global_asm!(r#"
    .text
    .balign 4
    .global arm64_switch_context
arm64_switch_context:
    mrs x3, spsel
    msr spsel, #1
    stp x19,x20,[x0,#0]
    stp x21,x22,[x0,#16]
    stp x23,x24,[x0,#32]
    stp x25,x26,[x0,#48]
    stp x27,x28,[x0,#64]
    stp x29,x30,[x0,#80]
    mov x4,sp
    mrs x5,tpidr_el0
    stp x4,x5,[x0,#96]
    stp d8,d9,[x0,#112]
    stp d10,d11,[x0,#128]
    stp d12,d13,[x0,#144]
    stp d14,d15,[x0,#160]
    mrs x2,sp_el0
    stp x2,x3,[x0,#176]
    mrs x2,fpcr
    mrs x3,fpsr
    stp x2,x3,[x0,#192]

    ldp x19,x20,[x1,#0]
    ldp x21,x22,[x1,#16]
    ldp x23,x24,[x1,#32]
    ldp x25,x26,[x1,#48]
    ldp x27,x28,[x1,#64]
    ldp x29,x30,[x1,#80]
    ldp x4,x5,[x1,#96]
    mov sp,x4
    msr tpidr_el0,x5
    ldp d8,d9,[x1,#112]
    ldp d10,d11,[x1,#128]
    ldp d12,d13,[x1,#144]
    ldp d14,d15,[x1,#160]
    ldp x2,x3,[x1,#192]
    msr fpcr,x2
    msr fpsr,x3
    ldp x2,x3,[x1,#176]
    msr sp_el0,x2
    msr spsel,x3
    isb
    ret

    .global arm64_call_on_stack
arm64_call_on_stack:
    stp x29,x30,[sp,#-16]!
    mov x9,x0
    mov x0,x1
    msr sp_el0,x2
    msr spsel,#0
    blr x9
    msr spsel,#1
    ldp x29,x30,[sp],#16
    ret
"#);
