//! Context switch: the callee-saved integer registers and the thread's FPU state (x87, SSE and,
//! where the CPU has it, AVX).
//!
//! The kernel is compiled integer-only, so nothing between two context switches (interrupt
//! handlers included) can touch FPU or vector registers: they need no saving on interrupt entry,
//! only here, where one thread's code stops and another's continues, and around a call into
//! the resident JIT image from an interrupt or fault (`fpu_save`, `fpu_restore`: that code does
//! use them, and what it interrupted gets its registers back) or a run of a guest. The naked
//! functions below are the only places in the kernel image with an FPU-state instruction.
//!
//! On a CPU with XSAVE every core runs with the same `XCR0`: x87 and SSE, and AVX when the CPU
//! has it. Without XSAVE the state is the FXSAVE image alone. Only XSAVE, XSAVEOPT and XRSTOR
//! are used: `kernel_verify` refuses a kernel that holds XSAVES or XRSTORS.

use super::{cpuid, read_cr4, write_cr4, CR4_OSXSAVE};
use core::arch::{asm, naked_asm};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const XCR0_X87_SSE: u32 = 0b011;
const XCR0_AVX: u32 = 0b100;
const HEADER_AT: usize = 512;
/// Where the standard format puts the upper halves of YMM0..15 (CPUID leaf 0xD, sub-leaf 2).
const YMM_HIGH_AT: usize = 576;
const YMM_HIGH_LEN: usize = 256;

/// `SAVE_WITH`: how a core saves and loads FPU state.
const FXSAVE: u32 = 0;
const XSAVE: u32 = 1;
const XSAVEOPT: u32 = 2;

/// What the boot core found and every other core follows; written before any of them starts.
static SAVE_WITH: AtomicU32 = AtomicU32::new(FXSAVE);
/// `XCR0` on every core; 0 without XSAVE.
static XCR0: AtomicU32 = AtomicU32::new(0);

/// An `FXSAVE` image: x87 and SSE, all a guest may use.
#[derive(Clone, Copy)]
#[repr(C, align(16))]
pub struct FxImage(pub [u8; 512]);

impl FxImage {
    /// x87 control word 0x037F and MXCSR 0x1F80 (every exception masked, round to nearest), all
    /// registers empty.
    pub const INIT: Self = {
        let mut image = [0u8; 512];
        image[0] = 0x7F;
        image[1] = 0x03;
        image[24] = 0x80;
        image[25] = 0x1F;
        Self(image)
    };
}

/// One thread's x87, SSE and AVX state, in the standard `XSAVE` layout: the `FXSAVE` image, the
/// header (first word: which components are not in their initial state) and the upper halves of
/// the YMM registers. `XCR0` never enables a component beyond these, so this is the most the
/// hardware writes.
#[repr(C, align(64))]
pub struct FpuState {
    pub fx: FxImage,
    header: [u64; 8],
    ymm_high: [u8; YMM_HIGH_LEN],
}

const _: () = {
    assert!(core::mem::offset_of!(FpuState, header) == HEADER_AT);
    assert!(core::mem::offset_of!(FpuState, ymm_high) == YMM_HIGH_AT);
    assert!(core::mem::size_of::<FpuState>() == YMM_HIGH_AT + YMM_HIGH_LEN);
};

impl FpuState {
    /// What a thread starts with: `FxImage::INIT`, and every component in its initial state.
    pub const INIT: Self = Self { fx: FxImage::INIT, header: [0; 8], ymm_high: [0; YMM_HIGH_LEN] };
}

#[cfg(feature = "selftest")]
impl FpuState {
    /// A state whose vector registers hold `fill(byte index)`: 16 bytes for each XMM register,
    /// then 16 for each YMM register's upper half.
    pub fn with_vectors(fill: impl Fn(usize) -> u8) -> Self {
        let mut state = Self::INIT;
        for i in 0..256 {
            state.fx.0[160 + i] = fill(i);
            state.ymm_high[i] = fill(256 + i);
        }
        state.header[0] = u64::from(xcr0());
        state
    }

    /// The first byte of the vector registers `xcr0` enables that differs from `want`'s.
    pub fn vector_mismatch(&self, want: &Self) -> Option<usize> {
        let high = xcr0() & XCR0_AVX != 0;
        (0..256).find(|&i| self.fx.0[160 + i] != want.fx.0[160 + i]).or_else(|| (0..256).find(|&i| high && self.ymm_high[i] != want.ymm_high[i]).map(|i| 256 + i))
    }
}

static FPU_INIT: FpuState = FpuState::INIT;

/// `XCR0` as every core runs with it; 0 on a CPU without XSAVE.
#[cfg(feature = "selftest")]
pub fn xcr0() -> u32 {
    XCR0.load(Ordering::Relaxed)
}

/// The calling core's `XCR0`.
///
/// # Safety
/// `CR4.OSXSAVE` must be set.
#[cfg(feature = "selftest")]
pub unsafe fn read_xcr0() -> u64 {
    let (lo, hi): (u32, u32);
    asm!("xgetbv", in("ecx") 0, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags));
    u64::from(hi) << 32 | u64::from(lo)
}

/// # Safety
/// `CR4.OSXSAVE` must be set and `value` a combination the CPU supports; no state outside it may
/// be needed until it is enabled again.
unsafe fn write_xcr0(value: u32) {
    asm!("xsetbv", in("ecx") 0, in("eax") value, in("edx") 0, options(nostack, preserves_flags));
}

/// `(XCR0, SAVE_WITH)` for this CPU.
fn probe() -> (u32, u32) {
    let features = cpuid(1, 0).2;
    if features & (1 << 26) == 0 || cpuid(0, 0).0 < 0xD {
        return (0, FXSAVE);
    }
    let supported = cpuid(0xD, 0).0;
    if supported & XCR0_X87_SSE != XCR0_X87_SSE {
        return (0, FXSAVE);
    }
    let (len, at, _, _) = cpuid(0xD, 2);
    let avx = features & (1 << 28) != 0 && supported & XCR0_AVX != 0 && (len as usize, at as usize) == (YMM_HIGH_LEN, YMM_HIGH_AT);
    let save_with = if cpuid(0xD, 1).0 & 1 != 0 { XSAVEOPT } else { XSAVE };
    (if avx { XCR0_X87_SSE | XCR0_AVX } else { XCR0_X87_SSE }, save_with)
}

/// Cores that came up with `CR4.OSXSAVE` set or more than x87 and SSE in `XCR0`: something an
/// older kernel in this one's place would not have expected.
#[cfg(feature = "selftest")]
pub static DIRTY_HANDOVERS: AtomicU32 = AtomicU32::new(0);

/// Switches the calling core's FPU state on, in its initial state. The boot core, which comes
/// first, decides for all of them how it is saved.
pub fn fpu_init(boot_core: bool) {
    if boot_core {
        let (xcr0, save_with) = probe();
        XCR0.store(xcr0, Ordering::Relaxed);
        SAVE_WITH.store(save_with, Ordering::Release);
    }
    let xcr0 = XCR0.load(Ordering::Relaxed);
    if xcr0 != 0 {
        // A thread may continue on any core: one that lacks what the boot core has is not
        // started (`smp::start_ap` reports it).
        if !boot_core && probe().0 != xcr0 {
            super::halt_forever();
        }
        let cr4 = read_cr4();
        // SAFETY: the CPU has XSAVE and `probe` found these components; no thread runs here yet.
        unsafe {
            write_cr4(cr4 | CR4_OSXSAVE);
            #[cfg(feature = "selftest")]
            if cr4 & CR4_OSXSAVE != 0 || read_xcr0() & !u64::from(XCR0_X87_SSE) != 0 {
                DIRTY_HANDOVERS.fetch_add(1, Ordering::Relaxed);
            }
            write_xcr0(xcr0);
        }
    }
    // SAFETY: a valid image, and the instructions that load it were just enabled.
    unsafe { fpu_restore(&FPU_INIT) }
}

/// Leaves the calling core as a kernel that knows only FXSAVE expects it: registers in their
/// initial state, `XCR0` x87 and SSE, `CR4.OSXSAVE` clear. An INIT does not reset `XCR0`, so each
/// core does this before a kexec.
///
/// # Safety
/// Interrupts off, and nothing on this core may switch threads or save FPU state afterwards.
pub unsafe fn fpu_quiesce() {
    if XCR0.load(Ordering::Relaxed) != 0 {
        fpu_restore(&FPU_INIT);
        write_xcr0(XCR0_X87_SSE);
        write_cr4(read_cr4() & !CR4_OSXSAVE);
    }
}

/// Loads an FPU state on the calling core.
///
/// # Safety
/// `state` must be `INIT`, or have been written by `fpu_save` or `switch_context`: XRSTOR faults
/// on a header that names a component `XCR0` lacks. `fpu_init` must have run on this core.
pub unsafe fn fpu_restore(state: *const FpuState) {
    if SAVE_WITH.load(Ordering::Relaxed) == FXSAVE {
        fpu_restore_fx(&raw const (*state).fx)
    } else {
        fpu_restore_xstate(state)
    }
}

/// Saves the calling core's FPU state.
///
/// Not XSAVEOPT: that may leave out what it believes unchanged since the last XRSTOR from the
/// same address, and `state` is often a stack slot that was reused in between.
///
/// # Safety
/// `state` must be writable, but need not be initialised. `fpu_init` must have run on this core.
pub unsafe fn fpu_save(state: *mut FpuState) {
    if SAVE_WITH.load(Ordering::Relaxed) == FXSAVE {
        fpu_save_fx(&raw mut (*state).fx)
    } else {
        // XSAVE writes only part of the header, and XRSTOR faults on garbage in the rest.
        (&raw mut (*state).header).write([0; 8]);
        fpu_save_xstate(state)
    }
}

/// Puts the host's FPU state in `*host` and loads the guest's. The guest runs with AVX off in
/// `XCR0`, whatever it sets in its own `CR4`: it can neither read nor change the host's upper
/// YMM halves, which its image would not carry.
///
/// # Safety
/// As `fpu_save`; interrupts off until `guest_fpu_leave`; `guest` must hold no MXCSR bit the CPU
/// lacks.
pub unsafe fn guest_fpu_enter(host: *mut FpuState, guest: *const FxImage) {
    fpu_save(host);
    if XCR0.load(Ordering::Relaxed) & XCR0_AVX != 0 {
        write_xcr0(XCR0_X87_SSE);
    }
    fpu_restore_fx(guest);
}

/// Undoes `guest_fpu_enter`.
///
/// # Safety
/// `host` must be what `guest_fpu_enter` filled on this core, with interrupts off since.
pub unsafe fn guest_fpu_leave(guest: *mut FxImage, host: *const FpuState) {
    fpu_save_fx(guest);
    let xcr0 = XCR0.load(Ordering::Relaxed);
    if xcr0 & XCR0_AVX != 0 {
        write_xcr0(xcr0);
    }
    fpu_restore(host);
}

#[unsafe(naked)]
unsafe extern "C" fn fpu_restore_fx(image: *const FxImage) {
    naked_asm!("fxrstor64 [rdi]", "ret")
}

#[unsafe(naked)]
unsafe extern "C" fn fpu_save_fx(image: *mut FxImage) {
    naked_asm!("fxsave64 [rdi]", "ret")
}

// The mask in EDX:EAX is all ones: the CPU takes what `XCR0` enables.
#[unsafe(naked)]
unsafe extern "C" fn fpu_restore_xstate(state: *const FpuState) {
    naked_asm!("mov eax, -1", "mov edx, -1", "xrstor64 [rdi]", "ret")
}

#[unsafe(naked)]
unsafe extern "C" fn fpu_save_xstate(state: *mut FpuState) {
    naked_asm!("mov eax, -1", "mov edx, -1", "xsave64 [rdi]", "ret")
}

/// Saves the callee-saved registers of the running thread on its stack and its FPU state in
/// `*prev_fpu`, stores its stack pointer in `*prev_sp`, switches to `next_sp`, loads `*next_fpu`
/// and only then clears `*prev_on_cpu`.
///
/// That order is the SMP handshake: a core that wants to run `prev` waits for `on_cpu` to go
/// false, so it can never pop `prev`'s registers (or load its FPU state) while this core is
/// still saving them.
///
/// Cost: the save and the load add roughly 100 cycles to every switch; they are never run on
/// interrupt entry. XSAVEOPT is right here: a thread's area is written by nothing else, and every
/// switch away from it loads another, so what the CPU leaves out is in the area already.
///
/// # Safety
/// Interrupts off. `next_sp` must be a stack pointer saved by this function or built by
/// `init_stack`; both FPU areas must be valid (`fpu_restore`).
pub unsafe extern "C" fn switch_context(prev_sp: *mut u64, next_sp: u64, prev_on_cpu: *const AtomicBool, prev_fpu: *mut FpuState, next_fpu: *const FpuState) {
    let cpu = super::percpu::cpu_local();
    // The scheduler publishes next.tid before switching. Only the idle thread
    // can hand the core over to Hard-RT or park it for an SMT sibling.
    if cpu.current_tid.load(Ordering::Relaxed) == cpu.idle_tid.load(Ordering::Relaxed) {
        super::vmx::clear_for_idle();
    }
    // SAFETY: the scheduler supplies both contexts with interrupts masked.
    unsafe { switch_context_raw(prev_sp, next_sp, prev_on_cpu, prev_fpu, next_fpu, SAVE_WITH.load(Ordering::Relaxed)) };
}

#[unsafe(naked)]
unsafe extern "C" fn switch_context_raw(prev_sp: *mut u64, next_sp: u64, prev_on_cpu: *const AtomicBool, prev_fpu: *mut FpuState, next_fpu: *const FpuState, save_with: u32) {
    naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "mov r10, rdx",
        "mov eax, -1",
        "mov edx, -1",
        "cmp r9d, {xsave}",
        "je 3f",
        "jb 2f",
        "xsaveopt64 [rcx]",
        "jmp 4f",
        "2:",
        "fxsave64 [rcx]",
        "jmp 4f",
        "3:",
        "xsave64 [rcx]",
        "4:",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "test r9d, r9d",
        "jz 5f",
        "xrstor64 [r8]",
        "jmp 6f",
        "5:",
        "fxrstor64 [r8]",
        "6:",
        "mov byte ptr [r10], 0",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        xsave = const XSAVE,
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
