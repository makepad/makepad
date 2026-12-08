//! Relax's shared low-level back end: RIR ([`rir`], including its vector registers and ops), the
//! register allocator ([`regalloc`]), the host's machine-code emitter (`x64` on x86-64, `arm64` on
//! AArch64: both with the `cross-backends` feature), jump-table lowering ([`switch`]), the C ABI planner ([`cabi`]) and executable
//! memory ([`exec`]), the passes every optimising tier runs ([`passes`]), with the dominator and block-order ([`dom`]), frame-layout ([`frame`]) and bit-op
//! ([`bitops`]) analyses the emitters run. Front ends: Relax's Rust (relax-codegen optimises
//! it first) and Splash kernels. [`probe`] lets a front end observe compile phases.

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[macro_use]
#[path = "../../print_direct.rs"]
mod _print;

#[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
pub mod arm64;
pub mod asm;
pub mod bitops;
pub mod cabi;
pub mod dbgloc;
pub mod dom;
pub mod exec;
pub(crate) mod fast_emit;
pub mod frame;
pub mod legal;
pub mod merge;
pub mod pair256;
pub mod passes;
pub mod probe;
pub mod profile;
pub mod regalloc;
pub mod remark;
pub mod rir;
pub mod standalone;
pub mod stats;
pub mod switch;
pub mod tail;
pub mod wasm;
#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
pub mod x64;

// This crate's source stamp (build.rs, libs/relax/self_stamp.rs): relax-compiler folds it into the codegen identity.
include!(concat!(env!("OUT_DIR"), "/src_stamp.rs"));

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub unsafe fn reset_statics() {
    dbgloc::reset_statics();
    passes::reset_statics();
    rir::reset_statics();
    stats::reset_statics();
}
