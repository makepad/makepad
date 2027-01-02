//! Relax's shared low-level back end: RIR ([`rir`], including its vector registers and ops), the
//! register allocator ([`regalloc`]), the host's machine-code emitter (`x64` on x86-64, `arm64` on
//! AArch64: both with the `cross-backends` feature), jump-table lowering ([`switch`]), the C ABI planner ([`cabi`]) and executable
//! memory ([`exec`]), the passes every optimising tier runs ([`passes`]) and the analyses they share ([`analysis`]), with the dominator and block-order ([`dom`]), frame-layout ([`frame`]) and bit-op
//! ([`bitops`]) analyses the emitters run. Front ends: Relax's Rust (relax-codegen optimises
//! it first) and Splash kernels. [`probe`] lets a front end observe compile phases.

#![cfg_attr(relax_unwind, relax(hot))]

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[macro_use]
#[path = "../../print_direct.rs"]
mod _print;

pub mod analysis;
#[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
#[path = "arm64.rs"]
mod arm64_emit;
// Cache metadata needs the CPU predicates even without the emitter.
pub mod arm64 {
    mod features;
    pub use features::*;
    #[cfg(any(target_arch = "aarch64", feature = "cross-backends"))]
    pub use crate::arm64_emit::*;
}
pub mod asm;
pub mod bitops;
pub mod bitset_simd;
#[cfg(feature = "verify")]
pub mod bv;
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
pub mod regalloc;
pub mod remark;
pub mod rir;
// the reference evaluator the optimiser's differential tests check passes against
#[forbid(unsafe_code)]
pub mod rir_eval;
pub mod standalone;
pub mod stats;
pub mod switch;
pub mod tail;
#[cfg(feature = "verify")]
pub mod verify_sem;
mod leb128;
#[cfg(any(test, feature = "cross-backends"))]
pub mod wasm;
#[cfg(any(not(target_arch = "aarch64"), feature = "cross-backends"))]
pub mod x64;

/// This crate's source stamp, folded into relax-compiler's codegen identity.
pub const SRC_STAMP: u128 = relax_session::parse_src_stamp(env!("RELAX_SRC_STAMP"));

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub unsafe fn reset_statics() {
    dbgloc::reset_statics();
    passes::reset_statics();
    rir::reset_statics();
    stats::reset_statics();
}
