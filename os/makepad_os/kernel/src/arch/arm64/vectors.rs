//! The exception vector table (`VBAR_EL1`): 16 entries of 128 bytes, 2 KiB aligned. Every
//! entry saves the whole interrupted context (general registers, `SP_EL0`, `ELR`, `SPSR`,
//! `ESR`, `FAR`, FP/SIMD state) as a `TrapFrame` on the current stack and calls `arm64_trap`,
//! which dispatches interrupts to the GIC and reports synchronous faults.

use super::{irq, pal_arm64, uart8250};
use core::arch::global_asm;
use core::sync::atomic::{AtomicPtr, Ordering};
use makepad_os_core::abi::{FaultContext, PalFaultAction, FAULT_VEC_BREAKPOINT, FAULT_VEC_KICK};

/// The platform FIQ dispatcher, null until one registers.
static FIQ_HANDLER: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the platform FIQ dispatcher (Apple Silicon AIC timer & fast-IPI FIQs).
pub fn register_fiq_handler(f: fn(&mut TrapFrame)) {
    FIQ_HANDLER.store(f as *mut (), Ordering::Release);
}

/// The saved context. The layout is the assembly's below.
#[repr(C)]
#[derive(Clone, Copy)]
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

/// Stack a guest fault hook keeps free below its `SavedFaultFrame` on the guest fault stack.
pub const FAULT_STACK_HEADROOM: u64 = 16 << 10;

/// What `pal_arm64::redirect_to_fault_hook` writes on a thread's guest fault stack: the
/// interrupted context, the hook's `FaultContext`, the hook and the trap kind.
/// `mkp_arm64_fault_trampoline` runs the hook on it and restores `trap` with `eret`.
#[repr(C, align(16))]
pub struct SavedFaultFrame {
    pub trap: TrapFrame,
    pub ctx: FaultContext,
    pub hook: u64,
    pub kind: u64,
}

pub const SAVED_FAULT_FRAME_SIZE: usize = 896;
const _: () = assert!(core::mem::size_of::<SavedFaultFrame>() == SAVED_FAULT_FRAME_SIZE);
const _: () = assert!(
    core::mem::offset_of!(SavedFaultFrame, trap) == 0
        && core::mem::offset_of!(SavedFaultFrame, ctx) == 816
        && core::mem::offset_of!(SavedFaultFrame, hook) == 880
        && core::mem::offset_of!(SavedFaultFrame, kind) == 888
);

extern "C" {
    fn mkp_arm64_fault_trampoline();
}

/// Where `redirect_to_fault_hook` sends a guest thread to run its fault hook.
pub fn fault_trampoline_pc() -> u64 {
    (mkp_arm64_fault_trampoline as unsafe extern "C" fn()) as usize as u64
}

/// Applies the hook's `PalFaultAction` to the saved context, on `SP_EL1` with IRQs and FIQs
/// masked; the trampoline then restores `saved.trap`.
extern "C" fn finish_fault_trampoline(saved: *mut SavedFaultFrame, action: u32) {
    // SAFETY: the trampoline passes the frame `redirect_to_fault_hook` wrote on this thread's
    // guest fault stack, which the hook returned to.
    let saved = unsafe { &mut *saved };
    const RETRY: u32 = PalFaultAction::Retry as u32;
    const IGNORE: u32 = PalFaultAction::Ignore as u32;
    const RESUME: u32 = PalFaultAction::Resume as u32;
    match action {
        RETRY => {}
        IGNORE => {
            if saved.ctx.vector == FAULT_VEC_BREAKPOINT {
                saved.trap.elr += 4;
            }
        }
        RESUME => {
            saved.trap.sp_el0 = saved.ctx.rsp;
            saved.trap.elr = saved.ctx.rip;
            saved.trap.x[29] = saved.ctx.rbp;
            saved.trap.x[0] = saved.ctx.rdi;
            saved.trap.x[1] = saved.ctx.rsi;
        }
        // `Die`, or an action this kernel does not know. A kick the image refuses is ignored.
        _ if saved.ctx.vector == FAULT_VEC_KICK => {}
        _ => fatal_frame("synchronous exception", &saved.trap, saved.kind),
    }
}

/// Guarded user-memory access. Only the labelled user load or store of each routine may fault:
/// the vectors send such a fault to the routine's fixup, which returns a negative errno.
pub mod uaccess {
    use core::arch::global_asm;

    pub const EFAULT: i32 = -14;
    pub const EAGAIN_FAULT: i32 = -11;
    /// End of the TTBR0 lower half (48-bit VA). Futex words must live here.
    pub const VA_LOW_END: u64 = 1u64 << 48;
    use makepad_os_core::abi::{VA_DMA_BASE, VA_HHDM_BASE, VA_MMIO_BASE};
    const _: () = assert!(VA_LOW_END == 1u64 << 48 && VA_LOW_END < VA_HHDM_BASE);
    const _: () = assert!(VA_HHDM_BASE < VA_DMA_BASE && VA_DMA_BASE < VA_MMIO_BASE);

    pub fn user_range_ok(addr: usize, len: usize) -> bool {
        addr != 0 && (addr as u64).checked_add(len as u64).is_some_and(|end| end <= VA_LOW_END)
    }

    fn high_ram_pa(base: u64, end: u64) -> Option<(u64, u64)> {
        if base >= VA_HHDM_BASE && end <= VA_DMA_BASE {
            Some((base - VA_HHDM_BASE, end - VA_HHDM_BASE))
        } else if base >= VA_DMA_BASE && end <= VA_MMIO_BASE {
            Some((base - VA_DMA_BASE, end - VA_DMA_BASE))
        } else {
            None
        }
    }

    fn guest_high_range_ok(addr: usize, len: usize) -> bool {
        (addr as u64).checked_add(len as u64).and_then(|end| high_ram_pa(addr as u64, end)).is_some()
    }

    /// A single TTBR0, HHDM or Normal-NC DMA window. EL1t buffer ownership
    /// is a separate precondition of the copy operations.
    pub fn guest_range_ok(addr: usize, len: usize) -> bool {
        user_range_ok(addr, len) || guest_high_range_ok(addr, len)
    }

    /// Detect virtual overlap and physical aliases between the two RAM windows.
    fn ranges_overlap(a: usize, a_len: usize, b: usize, b_len: usize) -> bool {
        if a_len == 0 || b_len == 0 { return false; }
        let (a, b) = (a as u64, b as u64);
        let Some(a_end) = a.checked_add(a_len as u64) else { return true };
        let Some(b_end) = b.checked_add(b_len as u64) else { return true };
        if a < b_end && b < a_end { return true; }
        if let (Some((a_pa, a_end)), Some((b_pa, b_end))) = (high_ram_pa(a, a_end), high_ram_pa(b, b_end)) {
            return a_pa < b_end && b_pa < a_end;
        }
        false
    }
    const EC_DATA_ABORT_CURR_EL: u64 = 0x25;
    const ISS_WNR: u64 = 1 << 6;

    global_asm!(
        r#"
    .pushsection .text.uaccess, "ax"
    .balign 16
    .global __mkp_uaccess_u32_demand
__mkp_uaccess_u32_demand:
    .global __mkp_uaccess_u32_load_pc
__mkp_uaccess_u32_load_pc:
    ldar w2, [x0]
    str w2, [x1]
    mov w0, #0
    ret
    .global __mkp_uaccess_u32_fixup_pc
__mkp_uaccess_u32_fixup_pc:
    mov w0, #{efault}
    ret

    .balign 16
    .global __mkp_uaccess_u32_nodemand
__mkp_uaccess_u32_nodemand:
    .global __mkp_uaccess_u32_nodemand_load_pc
__mkp_uaccess_u32_nodemand_load_pc:
    ldar w2, [x0]
    str w2, [x1]
    mov w0, #0
    ret
    .global __mkp_uaccess_u32_nodemand_fixup_pc
__mkp_uaccess_u32_nodemand_fixup_pc:
    mov w0, #{eagain}
    ret

    .balign 16
    .global __mkp_uaccess_copy_from_user
__mkp_uaccess_copy_from_user:
    cbz x2, 2f
1:
    .global __mkp_uaccess_copy_from_user_load_pc
__mkp_uaccess_copy_from_user_load_pc:
    ldrb w3, [x1], #1
    strb w3, [x0], #1
    subs x2, x2, #1
    b.ne 1b
2:  mov w0, #0
    ret
    .global __mkp_uaccess_copy_from_user_fixup_pc
__mkp_uaccess_copy_from_user_fixup_pc:
    mov w0, #{efault}
    ret

    .balign 16
    .global __mkp_uaccess_copy_to_user
__mkp_uaccess_copy_to_user:
    cbz x2, 2f
1:  ldrb w3, [x1], #1
    .global __mkp_uaccess_copy_to_user_store_pc
__mkp_uaccess_copy_to_user_store_pc:
    strb w3, [x0], #1
    subs x2, x2, #1
    b.ne 1b
2:  mov w0, #0
    ret
    .global __mkp_uaccess_copy_to_user_fixup_pc
__mkp_uaccess_copy_to_user_fixup_pc:
    mov w0, #{efault}
    ret
    .popsection
"#,
        efault = const EFAULT,
        eagain = const EAGAIN_FAULT,
    );

    extern "C" {
        fn __mkp_uaccess_u32_demand(addr: usize, out: *mut u32) -> i32;
        fn __mkp_uaccess_u32_nodemand(addr: usize, out: *mut u32) -> i32;
        fn __mkp_uaccess_copy_from_user(dst: *mut u8, user_src: *const u8, len: usize) -> i32;
        fn __mkp_uaccess_copy_to_user(user_dst: *mut u8, src: *const u8, len: usize) -> i32;
        fn __mkp_uaccess_u32_load_pc();
        fn __mkp_uaccess_u32_fixup_pc();
        fn __mkp_uaccess_u32_nodemand_load_pc();
        fn __mkp_uaccess_u32_nodemand_fixup_pc();
        fn __mkp_uaccess_copy_from_user_load_pc();
        fn __mkp_uaccess_copy_from_user_fixup_pc();
        fn __mkp_uaccess_copy_to_user_store_pc();
        fn __mkp_uaccess_copy_to_user_fixup_pc();
    }

    /// Reads a 4-byte aligned user-space u32 safely.
    /// - `allow_demand_page = true`: called BEFORE holding any spinlock (IRQs ON). Demand faults
    ///   resolve via `page_in`; truly unmapped/PROT_NONE addresses jump to the fixup: `Err(EFAULT)`.
    /// - `allow_demand_page = false`: called INSIDE a futex bucket/sched lock (IRQs OFF). ANY
    ///   translation/permission fault jumps immediately to the fixup: `Err(EAGAIN_FAULT)`, WITHOUT
    ///   acquiring VMM/REGIONS and WITHOUT panicking.
    ///
    /// # Safety
    /// `addr` must name guest memory: the fixup covers faults, not aliasing or races.
    pub unsafe fn try_read_user_u32(addr: usize, allow_demand_page: bool) -> Result<u32, i32> {
        if addr & 3 != 0 || !user_range_ok(addr, 4) {
            return Err(EFAULT);
        }
        let mut val = 0u32;
        // SAFETY: the routines fault only on their labelled user load, which the vectors fix up.
        let rc = unsafe {
            if allow_demand_page {
                __mkp_uaccess_u32_demand(addr, &mut val)
            } else {
                __mkp_uaccess_u32_nodemand(addr, &mut val)
            }
        };
        if rc == 0 { Ok(val) } else { Err(rc) }
    }

    /// Copies `dst.len()` bytes from user address `user_src`; a fault zeroes `dst`: `Err(EFAULT)`.
    ///
    /// # Safety
    /// As [`try_read_user_u32`] with demand paging allowed: no spinlock may be held.
    #[allow(dead_code)]
    pub unsafe fn try_copy_from_user(dst: &mut [u8], user_src: usize) -> Result<(), i32> {
        if dst.is_empty() {
            return Ok(());
        }
        if !user_range_ok(user_src, dst.len()) {
            dst.fill(0);
            return Err(EFAULT);
        }
        // SAFETY: only the labelled user load may fault, and the vectors fix it up.
        if unsafe { __mkp_uaccess_copy_from_user(dst.as_mut_ptr(), user_src as *const u8, dst.len()) } != 0 {
            dst.fill(0);
            return Err(EFAULT);
        }
        Ok(())
    }

    /// Copies `src` to user address `user_dst`: `Err(EFAULT)` on a fault (a prefix may be written).
    ///
    /// # Safety
    /// As [`try_read_user_u32`] with demand paging allowed: no spinlock may be held.
    #[allow(dead_code)]
    pub unsafe fn try_copy_to_user(user_dst: usize, src: &[u8]) -> Result<(), i32> {
        if src.is_empty() {
            return Ok(());
        }
        if !user_range_ok(user_dst, src.len()) {
            return Err(EFAULT);
        }
        // SAFETY: only the labelled user store may fault, and the vectors fix it up.
        if unsafe { __mkp_uaccess_copy_to_user(user_dst as *mut u8, src.as_ptr(), src.len()) } != 0 {
            return Err(EFAULT);
        }
        Ok(())
    }

    /// Copies a guest buffer and clears the destination on fault.
    ///
    /// # Safety
    /// The EL1t caller owns the source bytes for the copy, including in the shared
    /// direct map. They must be distinct from kernel internals and free of
    /// conflicting Rust borrows. Hold no lock incompatible with page-in or REGIONS.
    pub unsafe fn try_copy_from_guest(dst: &mut [u8], guest_src: usize) -> Result<(), i32> {
        if dst.is_empty() { return Ok(()); }
        if !guest_range_ok(guest_src, dst.len())
            || ranges_overlap(guest_src, dst.len(), dst.as_ptr() as usize, dst.len())
            || unsafe { __mkp_uaccess_copy_from_user(dst.as_mut_ptr(), guest_src as *const u8, dst.len()) } != 0
        {
            dst.fill(0);
            return Err(EFAULT);
        }
        Ok(())
    }

    /// Copies to a guest buffer. A fault can leave a written prefix.
    ///
    /// # Safety
    /// The EL1t caller exclusively owns the destination bytes, including in the
    /// shared direct map. They must be distinct from kernel internals and free of
    /// conflicting Rust borrows. Hold no lock incompatible with page-in or REGIONS.
    pub unsafe fn try_copy_to_guest(guest_dst: usize, src: &[u8]) -> Result<(), i32> {
        if src.is_empty() { return Ok(()); }
        if !guest_range_ok(guest_dst, src.len())
            || ranges_overlap(guest_dst, src.len(), src.as_ptr() as usize, src.len())
            || unsafe { __mkp_uaccess_copy_to_user(guest_dst as *mut u8, src.as_ptr(), src.len()) } != 0
        {
            return Err(EFAULT);
        }
        Ok(())
    }

    /// The address of an assembly label.
    fn pc(label: unsafe extern "C" fn()) -> u64 {
        label as usize as u64
    }

    /// L0..L3 translation, access-flag and permission faults (`0x08`/`0x0C`: the ARMv8.2+ L0 codes).
    fn is_page_dfsc(dfsc: u64) -> bool {
        matches!(dfsc, 0x04..=0x0F)
    }

    fn page_abort_wnr(esr: u64) -> Option<bool> {
        (esr >> 26 == EC_DATA_ABORT_CURR_EL && is_page_dfsc(esr & 0x3F)).then_some(esr & ISS_WNR != 0)
    }

    fn guest_buf_far_ok(far: u64) -> bool {
        far < VA_LOW_END || (VA_HHDM_BASE..VA_MMIO_BASE).contains(&far)
    }

    pub fn lookup_fixup_no_demand(elr: u64, esr: u64, far: u64) -> Option<u64> {
        let wnr = page_abort_wnr(esr)?;
        (far < VA_LOW_END && elr == pc(__mkp_uaccess_u32_nodemand_load_pc) && !wnr)
            .then_some(pc(__mkp_uaccess_u32_nodemand_fixup_pc))
    }

    pub fn lookup_fixup_demand(elr: u64, esr: u64, far: u64) -> Option<u64> {
        let wnr = page_abort_wnr(esr)?;
        if elr == pc(__mkp_uaccess_u32_load_pc) && !wnr && far < VA_LOW_END {
            return Some(pc(__mkp_uaccess_u32_fixup_pc));
        }
        if !guest_buf_far_ok(far) { return None; }
        if elr == pc(__mkp_uaccess_copy_from_user_load_pc) && !wnr {
            return Some(pc(__mkp_uaccess_copy_from_user_fixup_pc));
        }
        if elr == pc(__mkp_uaccess_copy_to_user_store_pc) && wnr {
            return Some(pc(__mkp_uaccess_copy_to_user_fixup_pc));
        }
        None
    }
}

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

    // Entered by `eret` from `redirect_to_fault_hook` in EL1t (SP = SP_EL0 = x0 = the
    // `SavedFaultFrame` on the thread's guest fault stack) with IRQs and FIQs enabled, and
    // SP_EL1 unwound. The hook runs like guest code: preemptible, free to block or fault again.
    .balign 16
    .global mkp_arm64_fault_trampoline
mkp_arm64_fault_trampoline:
    mov x19, x0
    mov x29, xzr
    add x0, x19, #816
    ldr x1, [x19, #880]
    blr x1
    msr daifset, #3
    msr spsel, #1
    mov w1, w0
    mov x0, x19
    bl {finish_fault}
    ldp q0, q1, [x19, #304]
    ldp q2, q3, [x19, #336]
    ldp q4, q5, [x19, #368]
    ldp q6, q7, [x19, #400]
    ldp q8, q9, [x19, #432]
    ldp q10, q11, [x19, #464]
    ldp q12, q13, [x19, #496]
    ldp q14, q15, [x19, #528]
    ldp q16, q17, [x19, #560]
    ldp q18, q19, [x19, #592]
    ldp q20, q21, [x19, #624]
    ldp q22, q23, [x19, #656]
    ldp q24, q25, [x19, #688]
    ldp q26, q27, [x19, #720]
    ldp q28, q29, [x19, #752]
    ldp q30, q31, [x19, #784]
    ldp x2, x3, [x19, #288]
    msr fpcr, x2
    msr fpsr, x3
    ldp x2, x3, [x19, #256]
    msr elr_el1, x2
    msr spsr_el1, x3
    ldr x2, [x19, #248]
    msr sp_el0, x2
    ldp x0, x1, [x19, #0]
    ldp x2, x3, [x19, #16]
    ldp x4, x5, [x19, #32]
    ldp x6, x7, [x19, #48]
    ldp x8, x9, [x19, #64]
    ldp x10, x11, [x19, #80]
    ldp x12, x13, [x19, #96]
    ldp x14, x15, [x19, #112]
    ldp x16, x17, [x19, #128]
    ldp x20, x21, [x19, #160]
    ldp x22, x23, [x19, #176]
    ldp x24, x25, [x19, #192]
    ldp x26, x27, [x19, #208]
    ldp x28, x29, [x19, #224]
    ldr x30, [x19, #240]
    ldp x18, x19, [x19, #144]
    eret
    .popsection
"#,
    frame = const FRAME_SIZE,
    trap = sym arm64_trap,
    finish_fault = sym finish_fault_trampoline,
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
            // Before any page-in: a no-demand user read under a lock never reaches `REGIONS`.
            if let Some(fixup) = uaccess::lookup_fixup_no_demand(frame.elr, frame.esr, frame.far) {
                frame.elr = fixup;
                return;
            }
            match pal_arm64::demand_page(frame) {
                pal_arm64::PageIn::Mapped => return,
                pal_arm64::PageIn::StoreFill(req) => {
                    if super::store_mmap::fill(frame, req) { return; }
                }
                pal_arm64::PageIn::NotMapped => {}
            }
            let _irq = makepad_os_core::lockdep::IrqDepthGuard::<super::Arm64>::enter();
            if pal_arm64::redirect_to_hook(frame, kind) {
                return;
            }
            if let Some(fixup) = uaccess::lookup_fixup_demand(frame.elr, frame.esr, frame.far) {
                frame.elr = fixup;
                return;
            }
            fatal_frame("synchronous exception", frame, kind)
        }
        2 => {
            let handler = FIQ_HANDLER.load(Ordering::Acquire);
            if !handler.is_null() {
                // SAFETY: only non-null values written by `register_fiq_handler` as `fn(&mut TrapFrame)`.
                let f: fn(&mut TrapFrame) = unsafe { core::mem::transmute(handler) };
                f(frame);
                return;
            }
            fatal_frame("FIQ", frame, kind)
        }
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
