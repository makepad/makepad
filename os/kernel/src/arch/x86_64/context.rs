//! Context switch: the callee-saved integer registers and the thread's FPU/SSE state.
//!
//! The kernel is compiled integer-only, so nothing between two context switches (interrupt
//! handlers included) can touch FPU or SSE registers: they need no saving on interrupt entry,
//! only here, where one thread's code stops and another's continues, and around a call into
//! the resident JIT image from an interrupt or fault (`fpu_save`, `fpu_restore`: that code does
//! use SSE, and what it interrupted gets its registers back). The three functions below are the
//! only places in the kernel image with an FPU-state instruction, and the build gate
//! (`tools/check_no_simd.sh`) checks exactly that.

use core::arch::naked_asm;
use core::sync::atomic::AtomicBool;

/// One thread's x87/MMX/SSE state, in `FXSAVE` layout.
#[repr(C, align(16))]
pub struct FpuState(pub [u8; 512]);

impl FpuState {
    /// What a thread starts with: x87 control word 0x037F and MXCSR 0x1F80 (every exception
    /// masked, round to nearest), all registers empty.
    pub const INIT: Self = {
        let mut image = [0u8; 512];
        image[0] = 0x7F;
        image[1] = 0x03;
        image[24] = 0x80;
        image[25] = 0x1F;
        Self(image)
    };
}

static FPU_INIT: FpuState = FpuState::INIT;

/// Loads an FPU/SSE state on the calling core.
///
/// # Safety
/// `state` must point to a valid `FXSAVE` image; `CR4.OSFXSR` must be set.
#[unsafe(naked)]
pub unsafe extern "C" fn fpu_restore(state: *const FpuState) {
    naked_asm!("fxrstor64 [rdi]", "ret")
}

/// Saves the calling core's FPU/SSE state.
///
/// # Safety
/// `state` must point to 512 writable bytes, 16-byte aligned; `CR4.OSFXSR` must be set.
#[unsafe(naked)]
pub unsafe extern "C" fn fpu_save(state: *mut FpuState) {
    naked_asm!("fxsave64 [rdi]", "ret")
}

/// Puts the calling core's FPU and SSE registers in their initial state.
pub fn fpu_init() {
    unsafe { fpu_restore(&FPU_INIT) }
}

/// Saves the callee-saved registers of the running thread on its stack and its FPU/SSE state in
/// `*prev_fpu`, stores its stack pointer in `*prev_sp`, switches to `next_sp`, loads `*next_fpu`
/// and only then clears `*prev_on_cpu`.
///
/// That order is the SMP handshake: a core that wants to run `prev` waits for `on_cpu` to go
/// false, so it can never pop `prev`'s registers (or load its FPU state) while this core is
/// still saving them.
///
/// Cost: `FXSAVE` + `FXRSTOR` add roughly 100 cycles to every switch; they are never run on
/// interrupt entry.
///
/// # Safety
/// Interrupts off. `next_sp` must be a stack pointer saved by this function or built by
/// `init_stack`; both FPU areas must be valid and 16-byte aligned.
pub unsafe extern "C" fn switch_context(prev_sp: *mut u64, next_sp: u64, prev_on_cpu: *const AtomicBool, prev_fpu: *mut FpuState, next_fpu: *const FpuState) {
    use core::sync::atomic::Ordering;
    let cpu = super::percpu::cpu_local();
    // The scheduler publishes next.tid before switching. Only the idle thread
    // can hand the core over to Hard-RT or park it for an SMT sibling.
    if cpu.current_tid.load(Ordering::Relaxed) == cpu.idle_tid.load(Ordering::Relaxed) {
        super::vmx::clear_for_idle();
    }
    // SAFETY: the scheduler supplies both contexts with interrupts masked.
    unsafe { switch_context_raw(prev_sp, next_sp, prev_on_cpu, prev_fpu, next_fpu) };
}

#[unsafe(naked)]
unsafe extern "C" fn switch_context_raw(prev_sp: *mut u64, next_sp: u64, prev_on_cpu: *const AtomicBool, prev_fpu: *mut FpuState, next_fpu: *const FpuState) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "fxsave64 [rcx]",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "fxrstor64 [r8]",
        "mov byte ptr [rdx], 0",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
    )
}

/// Where a new thread starts: `switch_context` returns here on the thread's first run.
#[unsafe(naked)]
unsafe extern "C" fn fork_trampoline() {
    naked_asm!(
        "xor ebp, ebp",
        "call {start}",
        "ud2",
        start = sym crate::sched::thread_start,
    )
}

/// Lays out a fresh stack so that the first `switch_context` to it pops six zeroed registers
/// and returns into `fork_trampoline` with the stack 16-byte aligned. Returns the stack pointer
/// to switch to.
///
/// # Safety
/// `stack_top` must be the 16-byte-aligned top of a mapped, writable stack.
pub unsafe fn init_stack(stack_top: u64) -> u64 {
    let sp = (stack_top - 7 * 8) as *mut u64;
    for i in 0..6 {
        sp.add(i).write(0);
    }
    sp.add(6).write(fork_trampoline as *const () as u64);
    sp as u64
}
