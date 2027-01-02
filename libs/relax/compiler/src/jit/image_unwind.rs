//! The JIT's side of a Relax-built resident's unwinder (`aot_unwind/runtime.rs`, `cfg(relax_unwind)`):
//! that one walks the image's frames over the image's table, unwind.rs the frames of the code the
//! image compiled at run time, and each hands a panic that leaves its frames to the other. On `core`
//! alone, so that aot_resident.rs's tests run it in an image of their own.

/// The unwinder's register block: a frame at its call, whose return address is `pc`.
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Registers {
    pub pc: u64,
    pub fp: u64,
    pub sp: u64,
    pub lr: u64,
    /// x19..x28, or rbx and r12..r15
    pub gpr: [u64; 10],
    /// d8..d15
    pub fpr: [u64; 8],
}

/// The unwinder's state of a thread. A recovery point keeps it from before what it runs, and puts
/// it back when that did not return: the frames cut away can have been unwinding.
#[derive(Clone, Copy, PartialEq)]
#[repr(C)]
pub struct UnwindState {
    pub cleaning: u64,
    pub outer: u64,
    /// The panics not caught, and in the top bit whether the thread is in the panic hook.
    pub panics: u64,
}

extern "C-unwind" {
    /// Goes on with this thread's panic in the image frame `regs` describes.
    pub fn __mkp_unwind_from(regs: *const Registers) -> !;
}

extern "C" {
    /// Sets what takes a panic that leaves the image's frames, at the first frame that is not one.
    pub fn __mkp_set_unwind_boundary(boundary: unsafe extern "C-unwind" fn(*const Registers) -> !);
    pub fn __mkp_unwind_state() -> UnwindState;
    pub fn __mkp_set_unwind_state(state: UnwindState);
    /// The image's end of a panic that cannot go on. It runs no code of the JIT's and waits for no
    /// other thread.
    fn __mkp_unwind_abort(why: *const u8, len: usize) -> !;
}

pub fn abort(why: &'static str) -> ! {
    // SAFETY: the bytes of a static string.
    unsafe { __mkp_unwind_abort(why.as_ptr(), why.len()) }
}

/// From the native raise's stub to its call's return address, two instructions: `mov x29, sp; bl`,
/// or `mov rbp, rsp` and a `call rel32`, which have one encoding length each. (A label there would
/// split the function for Mach-O's linker.) aot_resident.rs's image runs the stub itself.
const RAISE_RETURN: u64 = if cfg!(target_arch = "aarch64") { 4 + 4 } else { 3 + 5 };

impl Registers {
    /// For the frame of the native raise's stub (unwind.rs), the image frame it stands in for a JIT
    /// callee of: where a panic of JIT code goes on. None for another frame.
    ///
    /// # Safety
    /// These are registers the image's unwinder gave its boundary.
    pub unsafe fn past_raise_stub(&self, stub: u64) -> Option<Self> {
        if self.pc != stub + RAISE_RETURN || self.fp == 0 || self.fp & 7 != 0 { return None; }
        let record = self.fp as *const u64;
        // SAFETY: the stub's fp is the address of the frame record it was entered at.
        let (fp, pc) = unsafe { (*record, *record.add(1)) };
        Some(Self { pc, fp, sp: self.fp + 16, lr: pc, ..*self })
    }

    /// Whether the JIT's unwinder can take a panic over in this frame: it is JIT code's (`jit` of its
    /// return address), on a thread with a recovery point (`recovery`, its sp) above it. Any other
    /// frame is one no unwinder has. Handed on, its panic would come back here, or find
    /// no JIT state on its thread.
    pub fn in_jit_call(&self, recovery: u64, jit: impl FnOnce(u64) -> bool) -> bool {
        self.pc != 0 && self.sp < recovery && jit(self.pc)
    }

    /// As a panic trampoline's register block (unwind.rs's walk), without the argument registers.
    pub fn block<const N: usize>(&self) -> [u64; N] {
        const { assert!(N >= if cfg!(target_arch = "aarch64") { 20 } else { 7 }) }
        let mut block = [0; N];
        (block[0], block[1]) = (self.fp, self.pc);
        #[cfg(target_arch = "aarch64")]
        {
            block[2..12].copy_from_slice(&self.gpr);
            block[12..20].copy_from_slice(&self.fpr);
        }
        #[cfg(not(target_arch = "aarch64"))]
        block[2..7].copy_from_slice(&self.gpr[..5]);
        block
    }
}
