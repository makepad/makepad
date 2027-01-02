//! The exception vector table (`VBAR_EL1`): 16 entries of 128 bytes, 2 KiB aligned. Every
//! entry saves the whole interrupted context (general registers, `SP_EL0`, `ELR`, `SPSR`,
//! `ESR`, `FAR`, FP/SIMD state) as a `TrapFrame` on the current stack and calls `arm64_trap`,
//! which dispatches interrupts and reports synchronous faults. A guarded kernel stack without room
//! for the frame is left untouched: the frame goes on the core's emergency stack and the kernel
//! stops with a report. At VHE EL2 the EL1 names
//! for VBAR, ELR, SPSR, ESR and FAR access the host EL2 registers, including on hook return.

use super::{irq, pal_arm64, uart8250};
use core::arch::global_asm;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use makepad_os_core::abi::{FaultContext, PalFaultAction, FAULT_VEC_BREAKPOINT, FAULT_VEC_KICK};

#[path = "jit_trace.rs"]
mod jit_trace;

static JIT_TEXT: jit_trace::JitText = jit_trace::JitText::new();

pub(super) fn publish_jit_text(segments: &[makepad_os_core::elf::ElfSegment]) {
    JIT_TEXT.publish(segments);
}

/// The platform FIQ dispatcher, null until one registers.
static FIQ_HANDLER: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the platform FIQ dispatcher (Apple Silicon AIC timer & fast-IPI FIQs).
#[cfg(feature = "board-apple")]
pub fn register_fiq_handler(f: fn(&mut TrapFrame)) {
    FIQ_HANDLER.store(f as *mut (), Ordering::Release);
}

/// Installs the full kernel exception vector table (`makepad_arm64_vectors`) into `VBAR_EL1`.
#[cfg(feature = "board-apple")]
pub fn install() {
    extern "C" {
        static makepad_arm64_vectors: u8;
    }
    // SAFETY: `makepad_arm64_vectors` is 2 KiB-aligned kernel text in the permanent high half.
    unsafe {
        core::arch::asm!(
            "msr vbar_el1, {}",
            "isb",
            in(reg) core::ptr::addr_of!(makepad_arm64_vectors),
            options(nostack),
        );
    }
}

/// Bit index of `STACK_SIZE`; set in every valid guarded kernel stack VA and clear in its guard.
const STACK_SHIFT: u32 = super::entry::STACK_SIZE.trailing_zeros();
const _: () = assert!(super::entry::STACK_SIZE.is_power_of_two() && FRAME_SIZE < super::entry::STACK_SIZE && STACK_SHIFT < 44);
/// Enough for the fatal report, which walks and prints on it.
const EMERGENCY_STACK_SIZE: usize = 32 << 10;
const _: () = assert!(EMERGENCY_STACK_SIZE != super::entry::STACK_SIZE);
/// The top of each core's emergency stack, 0 until the core has one.
static EMERGENCY_STACK: [AtomicU64; super::MAX_CPUS] = [const { AtomicU64::new(0) }; super::MAX_CPUS];

/// Gives core `c` the stack it reports an overflow on. It is never freed.
pub(super) fn prepare_emergency_stack(c: usize) {
    if EMERGENCY_STACK[c].load(Ordering::Relaxed) != 0 { return; }
    let mut stack = alloc::vec::Vec::<u128>::new();
    if stack.try_reserve_exact(EMERGENCY_STACK_SIZE / 16).is_err() {
        kprintln!("[stack] cpu{} has no emergency stack: a kernel stack overflow there goes unreported", c);
        return;
    }
    let base = stack.leak().as_ptr() as u64;
    // Emergency stacks must never lie in the guarded-stack nibble (0xffff_e...), else a nested
    // fault while printing a report would re-enter mkp_stack_overflow.
    debug_assert_ne!((base >> 44) & 0xf, 0xe);
    if (base >> 44) & 0xf == 0xe {
        kprintln!("[stack] cpu{} emergency stack {:#x} unexpectedly in guarded nibble", c, base);
        return;
    }
    EMERGENCY_STACK[c].store(base + EMERGENCY_STACK_SIZE as u64, Ordering::Relaxed);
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

pub const SAVED_FAULT_FRAME_SIZE: usize = 912;
const _: () = assert!(core::mem::size_of::<SavedFaultFrame>() == SAVED_FAULT_FRAME_SIZE);
const _: () = assert!(
    core::mem::offset_of!(SavedFaultFrame, trap) == 0
        && core::mem::offset_of!(SavedFaultFrame, ctx) == 816
        && core::mem::offset_of!(SavedFaultFrame, hook) == 888
        && core::mem::offset_of!(SavedFaultFrame, kind) == 896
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

/// Guarded user-memory access. Only the listed user loads or stores of each routine may fault:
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

    // One user-side instruction of a copy: its exact offset goes into the routine's fault table.
    .macro MKP_USER name, insn:vararg
.Lmkp_user_\@:
    \insn
    .pushsection .rodata.\name, "a"
    .word .Lmkp_user_\@ - \name
    .popsection
    .endm
    // A kernel-side instruction: a fault in it is a kernel bug and stays fatal.
    .macro MKP_KERNEL name, insn:vararg
    \insn
    .endm

    // x0 = dst, x1 = src, x2 = len. `load` and `store` name the side each instruction is on,
    // `user` the register holding the user pointer. Bytes run up to a 16-byte boundary of the
    // user pointer, so each user access is naturally aligned and lies within one page.
    .macro MKP_COPY name, load, store, user
    .pushsection .rodata.\name, "a"
    .balign 4
    .global \name\()_pcs
\name\()_pcs:
    .popsection
    .balign 16
    .global \name
\name:
    neg x3, \user
    and x3, x3, #15
    cmp x3, x2
    csel x3, x3, x2, lo
    sub x2, x2, x3
    cbz x3, 3f
2:  \load \name, ldrb w4, [x1], #1
    \store \name, strb w4, [x0], #1
    subs x3, x3, #1
    b.ne 2b
3:  subs x2, x2, #32
    b.lo 5f
4:  \load \name, ldp x4, x5, [x1], #16
    \load \name, ldp x6, x7, [x1], #16
    \store \name, stp x4, x5, [x0], #16
    \store \name, stp x6, x7, [x0], #16
    subs x2, x2, #32
    b.hs 4b
    // x2 is the rest minus 32: its low five bits are the rest.
5:  tbz x2, #4, 6f
    \load \name, ldp x4, x5, [x1], #16
    \store \name, stp x4, x5, [x0], #16
6:  tbz x2, #3, 7f
    \load \name, ldr x4, [x1], #8
    \store \name, str x4, [x0], #8
7:  tbz x2, #2, 8f
    \load \name, ldr w4, [x1], #4
    \store \name, str w4, [x0], #4
8:  tbz x2, #1, 9f
    \load \name, ldrh w4, [x1], #2
    \store \name, strh w4, [x0], #2
9:  tbz x2, #0, 10f
    \load \name, ldrb w4, [x1], #1
    \store \name, strb w4, [x0], #1
10: mov w0, #0
    ret
    .global \name\()_fixup_pc
\name\()_fixup_pc:
    mov w0, #{efault}
    ret
    .pushsection .rodata.\name, "a"
    .global \name\()_pcs_end
\name\()_pcs_end:
    .popsection
    .endm

    MKP_COPY __mkp_uaccess_copy_from_user, MKP_USER, MKP_KERNEL, x1
    MKP_COPY __mkp_uaccess_copy_to_user, MKP_KERNEL, MKP_USER, x0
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
        fn __mkp_uaccess_copy_from_user_fixup_pc();
        fn __mkp_uaccess_copy_to_user_fixup_pc();
        static __mkp_uaccess_copy_from_user_pcs: u32;
        static __mkp_uaccess_copy_from_user_pcs_end: u32;
        static __mkp_uaccess_copy_to_user_pcs: u32;
        static __mkp_uaccess_copy_to_user_pcs_end: u32;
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
        // SAFETY: the routines fault only on their listed user load, which the vectors fix up.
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
        // SAFETY: only the listed user loads may fault, and the vectors fix them up.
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
        // SAFETY: only the listed user stores may fault, and the vectors fix them up.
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

    type CopyFn = unsafe extern "C" fn(*mut u8, *const u8, usize) -> i32;

    /// The exact offsets of the user loads in the copy from user memory.
    fn from_user_pcs() -> &'static [u32] {
        // SAFETY: the assembler emits the table between these two labels, read-only.
        unsafe { table(&raw const __mkp_uaccess_copy_from_user_pcs, &raw const __mkp_uaccess_copy_from_user_pcs_end) }
    }

    /// The exact offsets of the user stores in the copy to user memory.
    fn to_user_pcs() -> &'static [u32] {
        // SAFETY: as in `from_user_pcs`.
        unsafe { table(&raw const __mkp_uaccess_copy_to_user_pcs, &raw const __mkp_uaccess_copy_to_user_pcs_end) }
    }

    /// # Safety
    /// `start..end` must be one immutable table of words.
    unsafe fn table(start: *const u32, end: *const u32) -> &'static [u32] {
        // SAFETY: the caller's.
        unsafe { core::slice::from_raw_parts(start, end.offset_from(start) as usize) }
    }

    /// Whether `elr` is one of the user accesses `pcs` lists for `copy`.
    fn is_user_access(copy: CopyFn, pcs: &[u32], elr: u64) -> bool {
        elr.checked_sub(copy as usize as u64).is_some_and(|at| pcs.iter().any(|&pc| u64::from(pc) == at))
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
        if !wnr && is_user_access(__mkp_uaccess_copy_from_user, from_user_pcs(), elr) {
            return Some(pc(__mkp_uaccess_copy_from_user_fixup_pc));
        }
        if wnr && is_user_access(__mkp_uaccess_copy_to_user, to_user_pcs(), elr) {
            return Some(pc(__mkp_uaccess_copy_to_user_fixup_pc));
        }
        None
    }

    /// Runs the assembled copy routines one instruction at a time, so that a test can fault any
    /// access of either side.
    #[cfg(test)]
    mod tests {
        use super::*;

        const TRANSLATION_L3: u64 = 0x07;
        const PERMISSION_L3: u64 = 0x0F;
        const ROUTINES: [(CopyFn, bool); 2] = [(__mkp_uaccess_copy_from_user, false), (__mkp_uaccess_copy_to_user, true)];

        fn abort(dfsc: u64, write: bool) -> u64 {
            EC_DATA_ABORT_CURR_EL << 26 | if write { ISS_WNR } else { 0 } | dfsc
        }

        #[derive(Clone, Copy, Debug)]
        struct Access { pc: u64, addr: u64, len: u64, store: bool, user: bool }

        /// Steps `copy(dst, src, len)`. `faults` decides each access before it happens; one that
        /// faults goes where the vectors send it. `Err` is an access the lookup leaves fatal.
        fn run(copy: CopyFn, to_user: bool, dst: *mut u8, src: *const u8, len: usize, mut faults: impl FnMut(&Access) -> bool) -> Result<i32, Access> {
            let mut x = [0u64; 32];
            (x[0], x[1], x[2]) = (dst as u64, src as u64, len as u64);
            let mut pc = copy as usize as u64;
            let (mut zero, mut carry) = (false, false);
            loop {
                // SAFETY: `pc` stays inside the routine, which ends at a `ret`.
                let op = unsafe { (pc as *const u32).read() };
                let (d, n, m) = ((op & 31) as usize, (op >> 5 & 31) as usize, (op >> 16 & 31) as usize);
                let branch = |bits: u32, at: u32| pc.wrapping_add_signed((((op >> at) as i64) << (64 - bits) >> (64 - bits)) * 4);
                let mut next = pc + 4;
                // Post-indexed loads and stores: (register count, bytes each, load, step).
                let mem = if op & 0x3FA0_0C00 == 0x3800_0400 {
                    let size = 1u64 << (op >> 30);
                    assert_eq!(u64::from(op >> 12 & 0x1FF), size, "step of {op:#x}");
                    Some((1, size, op >> 22 & 1 == 1))
                } else if op & 0xFF80_0000 == 0xA880_0000 {
                    assert_eq!(op >> 15 & 0x7F, 2, "step of {op:#x}");
                    Some((2, 8, op >> 22 & 1 == 1))
                } else {
                    None
                };
                if let Some((count, size, load)) = mem {
                    let access = Access { pc, addr: x[n], len: count * size, store: !load, user: load != to_user };
                    assert_eq!(n, usize::from(load), "base register at {pc:#x}");
                    if faults(&access) {
                        let esr = abort(TRANSLATION_L3, access.store);
                        assert_eq!(lookup_fixup_no_demand(pc, esr, access.addr), None);
                        pc = lookup_fixup_demand(pc, esr, access.addr).ok_or(access)?;
                        continue;
                    }
                    for (i, r) in [d, (op >> 10 & 31) as usize].into_iter().take(count as usize).enumerate() {
                        let at = (x[n] + i as u64 * size) as *mut u8;
                        let mut bytes = x[r].to_le_bytes();
                        // SAFETY: the test's buffers cover the whole copy.
                        unsafe {
                            if load {
                                bytes = [0; 8];
                                core::ptr::copy_nonoverlapping(at, bytes.as_mut_ptr(), size as usize);
                                x[r] = u64::from_le_bytes(bytes);
                            } else {
                                core::ptr::copy_nonoverlapping(bytes.as_ptr(), at, size as usize);
                            }
                        }
                    }
                    x[n] += access.len;
                } else if op == 0xD65F_03C0 {
                    return Ok(x[0] as u32 as i32);
                } else if op & 0xFFE0_FC00 == 0xCB00_0000 {
                    x[d] = x[n].wrapping_sub(x[m]); // sub, neg
                } else if op & 0xFFE0_FC1F == 0xEB00_001F {
                    (zero, carry) = (x[n] == x[m], x[n] >= x[m]); // cmp
                } else if op & 0xFFC0_0000 == 0xF100_0000 {
                    let imm = u64::from(op >> 10 & 0xFFF);
                    (zero, carry) = (x[n] == imm, x[n] >= imm); // subs
                    x[d] = x[n].wrapping_sub(imm);
                } else if op & 0xFFFF_FC00 == 0x9240_0C00 {
                    x[d] = x[n] & 15;
                } else if op & 0xFFE0_FC00 == 0x9A80_3000 {
                    x[d] = if carry { x[m] } else { x[n] }; // csel lo
                } else if op & 0xFF00_0000 == 0xB400_0000 {
                    if x[d] == 0 { next = branch(19, 5) }
                } else if op & 0xFF00_0010 == 0x5400_0000 {
                    let taken = match op & 15 { 1 => !zero, 2 => carry, 3 => !carry, c => panic!("condition {c}") };
                    if taken { next = branch(19, 5) }
                } else if op & 0xFF00_0000 == 0x3600_0000 {
                    if x[d] >> (op >> 19 & 31) & 1 == 0 { next = branch(14, 5) }
                } else if op & 0xFFE0_0000 == 0x5280_0000 {
                    x[d] = u64::from(op >> 5 & 0xFFFF);
                } else if op & 0xFFE0_0000 == 0x1280_0000 {
                    x[d] = u64::from(!(op >> 5 & 0xFFFF)); // movn
                } else {
                    panic!("instruction {op:#010x} at {pc:#x}");
                }
                pc = next;
            }
        }

        #[repr(align(16))]
        struct Buf([u8; 160]);

        fn pattern() -> Buf {
            Buf(core::array::from_fn(|i| i as u8 ^ 0xA5))
        }

        #[test]
        fn every_user_access_is_listed_and_no_kernel_access_is() {
            for (copy, to_user) in ROUTINES {
                let start = copy as usize as u64;
                let (pcs, fixup) = if to_user {
                    (to_user_pcs(), pc(__mkp_uaccess_copy_to_user_fixup_pc))
                } else {
                    (from_user_pcs(), pc(__mkp_uaccess_copy_from_user_fixup_pc))
                };
                assert_eq!(pcs.len(), 8);
                // Bit 27 set and bit 25 clear: the load and store encodings.
                let mut listed = 0;
                for at in (start..fixup).step_by(4) {
                    // SAFETY: the routine's own code.
                    let op = unsafe { (at as *const u32).read() };
                    let base = op >> 5 & 31;
                    let user = op & 0x0A00_0000 == 0x0800_0000 && base == u32::from(!to_user);
                    listed += usize::from(user);
                    for far in [0x1000, VA_LOW_END - 1, VA_HHDM_BASE, VA_DMA_BASE] {
                        for dfsc in [TRANSLATION_L3, PERMISSION_L3] {
                            assert_eq!(lookup_fixup_demand(at, abort(dfsc, to_user), far), user.then_some(fixup), "{at:#x}");
                        }
                        assert_eq!(lookup_fixup_demand(at, abort(TRANSLATION_L3, !to_user), far), None, "the other direction");
                        assert_eq!(lookup_fixup_demand(at, abort(0x21, to_user), far), None, "an alignment fault");
                        assert_eq!(lookup_fixup_demand(at, abort(0x10, to_user), far), None, "an external abort");
                        assert_eq!(lookup_fixup_demand(at, abort(TRANSLATION_L3, to_user) ^ 1 << 26, far), None, "a lower-level abort");
                    }
                    for far in [VA_LOW_END, VA_MMIO_BASE, u64::MAX] {
                        assert_eq!(lookup_fixup_demand(at, abort(TRANSLATION_L3, to_user), far), None, "outside guest memory");
                    }
                    assert_eq!(lookup_fixup_demand(at + 1, abort(TRANSLATION_L3, to_user), 0x1000), None);
                }
                assert_eq!(listed, pcs.len());
            }
        }

        /// Every user alignment and length, then a fault in each access the copy makes.
        #[test]
        fn faults_in_every_phase_are_contained() {
            let from = pattern();
            for (copy, to_user) in ROUTINES {
                let mut faulted = std::collections::BTreeSet::new();
                for (user_at, kernel_at) in (0..16).flat_map(|u| [(u, 0), (u, 5)]) {
                    let (dst_at, src_at) = if to_user { (user_at, kernel_at) } else { (kernel_at, user_at) };
                    for len in 0..=70 {
                        let src = &from.0[src_at..src_at + len];
                        let mut to = Buf([0; 160]);
                        let user_base = if to_user { to.0[dst_at..].as_ptr() } else { src.as_ptr() } as u64;
                        let mut accesses = std::vec::Vec::new();
                        let done = run(copy, to_user, to.0[dst_at..].as_mut_ptr(), src.as_ptr(), len, |a| { accesses.push(*a); false });
                        assert_eq!(done.unwrap(), 0);
                        assert_eq!(&to.0[dst_at..dst_at + len], src);
                        assert!(to.0[..dst_at].iter().chain(&to.0[dst_at + len..]).all(|&b| b == 0), "wrote outside the copy");
                        for a in accesses.iter().filter(|a| a.user) {
                            assert_eq!(a.addr % a.len, 0, "a user access is aligned, so it stays in one page: {a:?}");
                        }
                        for (i, a) in accesses.iter().enumerate() {
                            let (mut to, mut seen) = (Buf([0; 160]), 0);
                            let end = run(copy, to_user, to.0[dst_at..].as_mut_ptr(), src.as_ptr(), len, |_| { seen += 1; seen == i + 1 });
                            if a.user {
                                assert_eq!(end.unwrap(), EFAULT, "{a:?}");
                                faulted.insert(a.pc);
                            } else {
                                assert_eq!(end.unwrap_err().pc, a.pc, "a kernel fault stays fatal");
                            }
                            // A prefix may be written, and nothing else. No pattern byte used is zero.
                            let wrote = to.0[dst_at..dst_at + len].iter().take_while(|&&b| b != 0).count();
                            assert_eq!(to.0[dst_at..dst_at + wrote], src[..wrote]);
                            assert!(to.0[dst_at + wrote..].iter().all(|&b| b == 0));
                            if to_user && a.user {
                                assert_eq!(wrote as u64, a.addr - user_base, "every byte below the fault arrived");
                            }
                        }
                    }
                }
                assert_eq!(faulted.len(), 8, "a fault reached every listed access");
            }
        }

        #[test]
        fn wrappers_check_the_range_and_copy() {
            let from = pattern();
            let mut to = [0u8; 77];
            // SAFETY: both ranges are this test's own memory.
            unsafe {
                assert_eq!(try_copy_from_user(&mut to, from.0[3..].as_ptr() as usize), Ok(()));
                assert_eq!(to[..], from.0[3..80]);
                assert_eq!(try_copy_to_user(to.as_mut_ptr() as usize, &from.0[9..86]), Ok(()));
                assert_eq!(to[..], from.0[9..86]);
                assert_eq!(try_copy_from_user(&mut to, VA_LOW_END as usize - 76), Err(EFAULT));
                assert_eq!(to, [0; 77]);
                assert_eq!(try_copy_to_user(0, &to), Err(EFAULT));
                assert_eq!((try_copy_from_user(&mut [], 0), try_copy_to_user(0, &[])), (Ok(()), Ok(())));
            }
        }
    }
}

global_asm!(
    r#"
    .macro MKP_VENTRY kind
        .balign 0x80
        // Guarded kernel stacks live in 0xffff_e000_0000_0000..0xffff_f000_0000_0000 with stride
        // 2 * STACK_SIZE: mapped upper half has bit STACK_SHIFT == 1, unmapped guard lower half
        // has bit STACK_SHIFT == 0. Test SP - FRAME_SIZE via reversible SP/x0 arithmetic so all
        // 64 bits of x0 survive every trap without touching any system register (CONTEXTIDR_EL1
        // is only 32-bit in ARMv8-A and would truncate x0[63:32]).
        sub sp, sp, #{frame}
        add sp, sp, x0
        sub x0, sp, x0
        tbnz x0, #{stack_shift}, 2f
        tbz x0, #47, 2f
        tbz x0, #46, 2f
        tbz x0, #45, 2f
        tbnz x0, #44, 2f
        // Guarded kernel stack overflow: recover full 64-bit x0 and interrupted SP, then switch
        // to the per-core emergency stack. TPIDRRO_EL0 is a full 64-bit register.
        sub x0, sp, x0
        sub sp, sp, x0
        add sp, sp, #{frame}
        msr tpidrro_el0, x0
        mov x0, sp
        mov sp, x1
        mov x1, #\kind
        bfi x0, x1, #0, #4
        b mkp_stack_overflow
2:      sub x0, sp, x0
        sub sp, sp, x0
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

mkp_stack_overflow:
    // Fatal-only path (never returns): x0 = (interrupted SP & !15) | kind, sp = orig x1,
    // TPIDRRO_EL0 = full 64-bit orig x0. TPIDR_EL0 is not saved in TrapFrame and safe here.
    msr tpidr_el0, x0
    mrs x0, tpidr_el1
    adrp x1, {emergency}
    add x1, x1, :lo12:{emergency}
    ldr x1, [x1, x0, lsl #3]
    cbnz x1, 8f
9:  wfe
    b 9b
8:  mov x0, sp
    mov sp, x1
    sub sp, sp, #{frame}
    mrs x1, tpidrro_el0
    stp x1, x0, [sp, #0]
    mrs x1, tpidr_el0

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

    // Entered by `eret` from `redirect_to_fault_hook` in thread mode (SP = SP_EL0 = x0 = the
    // `SavedFaultFrame` on the thread's guest fault stack) with IRQs and FIQs enabled, and
    // the exception stack unwound. The hook runs like guest code: preemptible, free to block or fault again.
    .balign 16
    .global mkp_arm64_fault_trampoline
mkp_arm64_fault_trampoline:
    mov x19, x0
    mov x29, xzr
    add x0, x19, #816
    ldr x1, [x19, #888]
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
    stack_shift = const STACK_SHIFT,
    trap = sym arm64_trap,
    emergency = sym EMERGENCY_STACK,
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
/// AArch64, 3 lower EL AArch32) times 4, plus 0 synchronous, 1 IRQ, 2 FIQ, 3 SError. A frame that
/// did not fit its stack has the stack pointer it interrupted in the bits above.
extern "C" fn arm64_trap(frame: &mut TrapFrame, kind: u64) {
    if kind >> 4 != 0 { fatal_frame_at("kernel stack overflow", frame, kind & 15, kind & !15); }
    match kind & 3 {
        1 => irq::handle_irq(frame),
        0 => {
            #[cfg(feature = "board-apple")]
            if let Some(fixup) = super::apple_boot::apple_hw::lookup_guard_fixup(frame.elr, frame.esr) {
                frame.elr = fixup;
                return;
            }
            if frame.elr >> 48 == 0 && super::sched_arm64::thread_is_rt() != 0 {
                super::sched_arm64::stop_faulted_rt();
            }
            // Before any page-in: a no-demand user read under a lock never reaches `REGIONS`.
            if let Some(fixup) = uaccess::lookup_fixup_no_demand(frame.elr, frame.esr, frame.far) {
                frame.elr = fixup;
                return;
            }
            match pal_arm64::demand_page(frame) {
                pal_arm64::PageIn::Mapped => return super::sched_arm64::leave_fault(frame),
                pal_arm64::PageIn::StoreFill(req) => {
                    if super::store_mmap::fill(frame, req) { return super::sched_arm64::leave_fault(frame); }
                }
                pal_arm64::PageIn::Unbacked(_) | pal_arm64::PageIn::NotMapped => {}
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
            let guard = irq::enter_irq(frame);
            let handler = FIQ_HANDLER.load(Ordering::Acquire);
            if !handler.is_null() {
                // SAFETY: only non-null values written by `register_fiq_handler` as `fn(&mut TrapFrame)`.
                let f: fn(&mut TrapFrame) = unsafe { core::mem::transmute(handler) };
                f(frame);
                drop(guard);
                #[cfg(feature = "board-apple")]
                super::sched_arm64::finish_fiq(frame);
                return;
            }
            fatal_frame("FIQ", frame, kind)
        }
        _ => fatal_frame("SError", frame, kind),
    }
}

/// Bytes above a frame's stack pointer a frame-pointer walk may visit.
#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
const CRASH_WALK_WINDOW: u64 = 1 << 20;

/// Keeps the faulting CPU's registers and frame-pointer chain for the crash slot the fatal path
/// writes (`crash_harvest`). Each frame record is read only after the MMU confirms it is mapped.
#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
fn stage_crash_detail(frame: &TrapFrame, kind: u64, handler_sp: u64) {
    use makepad_os_core::crash_slot::{CrashArch, CrashDetail, CrashReason};
    let reason = if kind & 3 == 0 { CrashReason::SyncFault } else { CrashReason::IrqFault };
    let mut d = CrashDetail::new(CrashArch::Aarch64, reason, super::core_index() as u32, super::timer::monotonic_ns());
    // Thread mode runs on SP_EL0.
    let sp = if super::context::is_kernel_thread_mode(frame.spsr) { frame.sp_el0 } else { handler_sp };
    (d.pc, d.sp, d.lr, d.fp) = (Some(frame.elr), Some(sp), Some(frame.x[30]), Some(frame.x[29]));
    (d.fault_addr, d.syndrome, d.flags, d.vector) = (Some(frame.far), Some(frame.esr), Some(frame.spsr), Some(kind));
    d.set_gprs(&frame.x);
    d.walk_frame_pointers(frame.x[29], sp..sp.saturating_add(CRASH_WALK_WINDOW), |at| {
        if at >= uaccess::VA_LOW_END {
            return read_kernel_word(at);
        }
        if !mapped_el1(at) {
            return None;
        }
        // SAFETY: a fixed-up load: a translation lost since the probe reads as `Err`.
        let word = |off: u64| unsafe { uaccess::try_read_user_u32((at + off) as usize, false).ok().map(u64::from) };
        Some(word(0)? | word(4)? << 32)
    });
    crate::crash_harvest::stage_detail(&d);
}

/// An aligned word of the kernel's upper half that the MMU maps readable at EL1, for a fatal
/// path's frame walk; `None` anywhere else, the lower half included.
#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
pub(in crate::arch::arm64) fn read_kernel_word(at: u64) -> Option<u64> {
    if at >> 48 != 0xffff || at % 8 != 0 || !mapped_el1(at) {
        return None;
    }
    // SAFETY: the probe found this aligned kernel word mapped readable at EL1, and the fatal
    // path that asks runs with this core's interrupts masked.
    Some(unsafe { core::ptr::read_volatile(at as *const u64) })
}

/// Whether the MMU maps `at` readable at EL1 right now.
#[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
fn mapped_el1(at: u64) -> bool {
    let par: u64;
    // SAFETY: an address translation probe: it reads no memory and changes only PAR_EL1.
    unsafe { core::arch::asm!("at s1e1r, {addr}", "isb", "mrs {par}, par_el1", addr = in(reg) at, par = out(reg) par, options(nostack)) };
    par & 1 == 0
}

fn fatal_frame(what: &str, frame: &TrapFrame, kind: u64) -> ! {
    // The frame sits right below the interrupted stack pointer.
    fatal_frame_at(what, frame, kind, frame as *const TrapFrame as u64 + FRAME_SIZE as u64)
}

/// `handler_sp`: the interrupted `SP_EL1`.
fn fatal_frame_at(what: &str, frame: &TrapFrame, kind: u64, handler_sp: u64) -> ! {
    let ec = frame.esr >> 26;
    let iss = frame.esr & 0x1FF_FFFF;
    #[cfg(any(feature = "board-apple", feature = "board-rk3399"))]
    stage_crash_detail(frame, kind, handler_sp);
    uart8250::fatal(|w| {
        let (tid, stack) = super::sched_arm64::fault_task();
        let _ = writeln!(
            w,
            "[FAULT] {} on core {}: {} ({}{}) ESR={:#x} FAR={:#x} ELR={:#x} SPSR={:#x} vector={} tid={} SP={:#x}",
            what,
            super::core_index(),
            ec_name(ec),
            fault_status(iss),
            if matches!(ec, 0x24 | 0x25) && iss & (1 << 6) != 0 { ", write" } else { "" },
            frame.esr,
            frame.far,
            frame.elr,
            frame.spsr,
            kind,
            tid,
            handler_sp
        );
        let _ = writeln!(w, "  x0={:#x} x1={:#x} x2={:#x} x29(fp)={:#x} x30(lr)={:#x}", frame.x[0], frame.x[1], frame.x[2], frame.x[29], frame.x[30]);
        // Only a synchronous thread exception can identify a guest frame here.
        if kind != 0 || !super::context::is_kernel_thread_mode(frame.spsr) { return; }
        let Some(stack) = stack else { return };
        JIT_TEXT.report(w, stack, frame.sp_el0, frame.x[29], frame.elr, |fp| {
            // SAFETY: interrupts are masked and report checked this entire
            // 16-byte aligned record in the stopped thread's regular stack.
            // It fits one page. Probe the translation before any actual load.
            let par: u64;
            unsafe {
                core::arch::asm!("at s1e1r, {addr}", "isb", "mrs {par}, par_el1",
                    addr = in(reg) fp, par = out(reg) par, options(nostack));
            }
            if par & 1 != 0 { return None; }
            // SAFETY: these four words are inside that record. No-demand
            // fixups also cover a lost translation without touching REGIONS.
            let word = |off: u64| unsafe {
                uaccess::try_read_user_u32((fp + off) as usize, false).ok().map(u64::from)
            };
            Some((word(0)? | word(4)? << 32, word(8)? | word(12)? << 32))
        });
    })
}
