//! The unwinder a resident image runs: a crate of its own that `compile_resident_o3` compiles
//! into the image, on `core` alone. It reads the image's `mkp_unwind` table and enters landing
//! pads through the trampolines (`trampoline.rs`).
//!
//! The panic payload belongs to the program's std, which keeps it for its catch. The image
//! supplies `__mkp_unwind_abort` (what ends it when a panic cannot be unwound).
#![no_std]
#![feature(thread_local)]
#![deny(unsafe_op_in_unsafe_fn)]

mod format;
mod walker;

use core::cell::{Cell, UnsafeCell};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicUsize, Ordering};
pub use format::{Action, Arch, FrameUnwindInfo, UnwindTable};
pub use walker::{walk, PanicKind, Pc, Phase, RegState, StackMemory, Stop, UnwindOutcome};

/// The trampolines' register block, at a call: `pc` is its return address.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Registers {
    pub pc: u64,
    pub fp: u64,
    pub sp: u64,
    pub lr: u64,
    pub gpr: [u64; 10],
    pub fpr: [u64; 8],
}

impl Registers {
    const ZERO: Self = Self { pc: 0, fp: 0, sp: 0, lr: 0, gpr: [0; 10], fpr: [0; 8] };

    fn state(&self) -> RegState {
        RegState { pc: Pc::ReturnAddress(self.pc), fp: self.fp, sp: self.sp, lr: self.lr, gpr: self.gpr, fpr: self.fpr }
    }

    fn of(regs: &RegState) -> Self {
        let (Pc::Instruction(pc) | Pc::ReturnAddress(pc)) = regs.pc;
        Self { pc, fp: regs.fp, sp: regs.sp, lr: regs.lr, gpr: regs.gpr, fpr: regs.fpr }
    }
}

/// What takes a panic on past the image's own frames (code the image compiled at run time).
/// It gets the registers of the first frame it owns.
pub type Boundary = unsafe extern "C-unwind" fn(*const Registers) -> !;

extern "C-unwind" {
    fn __mkp_begin_unwind() -> !;
    fn __mkp_land(regs: *const Registers) -> !;
    fn __mkp_try(f: unsafe extern "C-unwind" fn(*mut u8), data: *mut u8) -> u64;
}

extern "C" {
    fn __mkp_unwind_abort(why: *const u8, len: usize) -> !;
    static __jit_image_start: u8;
    static __start_mkp_unwind: u8;
    static __stop_mkp_unwind: u8;
}

static BOUNDARY: AtomicUsize = AtomicUsize::new(0);

/// The landing registers: `__mkp_land` reads them after the stack that computed them is cut.
struct Landing(UnsafeCell<Registers>);

#[thread_local]
static LANDING: Landing = Landing(UnsafeCell::new(Registers::ZERO));
/// Panics this thread has started and not caught, with `IN_HOOK`.
#[thread_local]
static PANICS: Cell<u64> = Cell::new(0);
/// The bit of `PANICS` that says this thread is in the panic hook. It is part of the state a catch
/// or a recovery point puts back, so one that cuts the hook away ends it.
const IN_HOOK: u64 = 1 << 63;
/// The FP of the frame whose cleanup this thread runs, 0 for none.
#[thread_local]
static CLEANING: Cell<u64> = Cell::new(0);
/// `CLEANING` as the panic now unwinding found it: the frame whose cleanup started that panic, 0
/// for none. The panic's own cleanups set `CLEANING` below that frame, and past a boundary only
/// this still names it.
#[thread_local]
static OUTER: Cell<u64> = Cell::new(0);

fn abort(why: &'static str) -> ! {
    // SAFETY: the image's own abort takes the bytes of a static string.
    unsafe { __mkp_unwind_abort(why.as_ptr(), why.len()) }
}

fn abort_outcome(outcome: UnwindOutcome) -> ! {
    abort(match outcome {
        UnwindOutcome::AbortDoublePanic => "panic in a destructor during cleanup",
        UnwindOutcome::AbortNounwind => "panic in a function that cannot unwind",
        UnwindOutcome::HostBoundary(_) => "panic left the image's frames",
        _ => "corrupt stack while unwinding",
    })
}

struct Stack;

impl StackMemory for Stack {
    fn read_u64(&self, address: u64) -> Option<u64> {
        if address == 0 || address % 8 != 0 { return None; }
        // SAFETY: the walk reads the frame records and spill slots of this thread's suspended
        // frames, which the table places.
        Some(unsafe { (address as *const u64).read_volatile() })
    }
}

/// Ends one leg of the walk from `regs`: in the next landing pad, or in what owns the frames
/// past the image.
fn advance(regs: RegState, phase: Phase) -> Stop {
    let base = &raw const __jit_image_start as u64;
    let start = &raw const __start_mkp_unwind;
    let len = &raw const __stop_mkp_unwind as usize - start as usize;
    // SAFETY: the linker bounds the image's own read-only table with these two symbols.
    let bytes = unsafe { core::slice::from_raw_parts(start, len) };
    let Ok(table) = UnwindTable::linked(bytes) else { abort("the image has no unwind table") };
    walk(&table, base, &Stack, regs, PanicKind::Rust, phase)
}

fn execute(regs: RegState) -> ! {
    let (landing, cleaning) = match advance(regs, Phase::Execute) {
        Stop::Cleanup { landing, .. } => (landing, landing.fp),
        Stop::Done(UnwindOutcome::Caught(landing)) => (landing, 0),
        Stop::Done(outcome @ UnwindOutcome::HostBoundary(next)) => {
            let hook = BOUNDARY.load(Ordering::Acquire);
            if hook == 0 { abort_outcome(outcome); }
            // this leg's cleanups are done. One past the boundary may still be running, and the
            // panic must not leave it.
            CLEANING.set(OUTER.get());
            // SAFETY: only `__mkp_set_unwind_boundary` stores a nonzero value: a `Boundary`.
            unsafe { core::mem::transmute::<usize, Boundary>(hook)(&Registers::of(&next)) }
        }
        Stop::Done(outcome) => abort_outcome(outcome),
    };
    CLEANING.set(cleaning);
    let regs = LANDING.0.get();
    // SAFETY: the block is this thread's own. The walk gave the pad's address and the
    // registers its frame had at the call it lands from.
    unsafe {
        regs.write(Registers::of(&landing));
        __mkp_land(regs)
    }
}

/// Unwinds from the frame `regs` describes. `__mkp_begin_unwind` passes its caller's. Code past a
/// boundary passes the image frame that called it.
///
/// # Safety
/// `regs` holds the registers of a suspended frame of this thread, at its call.
#[no_mangle]
pub unsafe extern "C-unwind" fn __mkp_unwind_from(regs: *const Registers) -> ! {
    // SAFETY: the caller's contract.
    let regs = unsafe { (*regs).state() };
    // nothing drops unless the panic has somewhere to go
    let cleaning = match CLEANING.get() { 0 => None, fp => Some(fp) };
    match advance(regs, Phase::Search { cleaning }) {
        Stop::Done(UnwindOutcome::Caught(_)) => {}
        Stop::Done(UnwindOutcome::HostBoundary(_)) if BOUNDARY.load(Ordering::Acquire) != 0 => {}
        Stop::Done(outcome) => abort_outcome(outcome),
        Stop::Cleanup { .. } => abort("corrupt stack while unwinding"),
    }
    OUTER.set(CLEANING.get());
    execute(regs)
}

/// The end of a cleanup pad.
///
/// # Safety
/// `regs` holds the registers of the pad's frame, at its call of the resume trampoline.
#[no_mangle]
pub unsafe extern "C-unwind" fn __mkp_unwind_continue(regs: *const Registers) -> ! {
    // SAFETY: the caller's contract.
    execute(unsafe { (*regs).state() })
}

/// Sets what takes panics past the image's frames.
#[no_mangle]
pub extern "C" fn __mkp_set_unwind_boundary(boundary: Boundary) {
    BOUNDARY.store(boundary as usize, Ordering::Release);
}

/// What a panic changes on its thread. A catch keeps it from before what it runs, and puts it
/// back when that panicked.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct UnwindState {
    /// The FP of the frame whose cleanup runs, 0 for none.
    pub cleaning: u64,
    /// `cleaning` as the panic now unwinding found it.
    pub outer: u64,
    /// The panics started and not caught. Code past the boundary adds one for a panic of its own
    /// before that enters the image's frames. The top bit: the thread is in the panic hook.
    pub panics: u64,
}

/// The calling thread's state.
#[no_mangle]
pub extern "C" fn __mkp_unwind_state() -> UnwindState {
    UnwindState { cleaning: CLEANING.get(), outer: OUTER.get(), panics: PANICS.get() }
}

#[no_mangle]
pub extern "C" fn __mkp_set_unwind_state(state: UnwindState) {
    CLEANING.set(state.cleaning);
    OUTER.set(state.outer);
    PANICS.set(state.panics);
}

struct Call {
    f: fn(*mut u8),
    data: *mut u8,
}

unsafe extern "C-unwind" fn call(call: *mut u8) {
    // SAFETY: `__mkp_catch_panic` passes its own `Call`, which outlives this.
    let call = unsafe { &*call.cast::<Call>() };
    (call.f)(call.data)
}

/// `intrinsics_rt::catch_panic`: runs `f(data)`, 1 if it panicked. A catch in a destructor that a
/// panic runs leaves that panic going.
#[no_mangle]
pub extern "C-unwind" fn __mkp_catch_panic(f: fn(*mut u8), data: *mut u8, _caught: bool) -> u64 {
    let state = __mkp_unwind_state();
    let mut slot = Call { f, data };
    // SAFETY: `call` reads the slot it is given.
    let panicked = unsafe { __mkp_try(call, (&raw mut slot).cast()) };
    if panicked != 0 { __mkp_set_unwind_state(state); }
    panicked
}

/// `intrinsics_rt::panicking`.
#[no_mangle]
pub extern "C" fn __mkp_panicking() -> u64 {
    u64::from(PANICS.get() != 0)
}

/// `intrinsics_rt::rethrow`: the next panic was reported already. This runtime reports none.
#[no_mangle]
pub extern "C" fn __mkp_rethrow() {}

/// The pad of a function that must not unwind.
#[no_mangle]
pub extern "C" fn __mkp_cannot_unwind() -> ! {
    abort("panic in a function that cannot unwind")
}

/// The panic handler of a program without its own: core's hook, then the unwind.
#[no_mangle]
pub fn __mkp_panic(info: &PanicInfo<'_>) -> ! {
    if PANICS.get() & IN_HOOK != 0 { abort("panic in the panic hook"); }
    PANICS.set(PANICS.get() + 1);
    if let Some(hook) = core::panicking::hook_fn() {
        PANICS.set(PANICS.get() | IN_HOOK);
        hook(info);
        PANICS.set(PANICS.get() & !IN_HOOK);
    }
    // SAFETY: the trampoline takes no arguments, and captures this frame.
    unsafe { __mkp_begin_unwind() }
}
