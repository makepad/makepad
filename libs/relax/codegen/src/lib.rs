//! Relax's middle end on RIR (relax-backend owns RIR, register allocation and machine code).
//! [`opt`] is the O1/O3 optimiser, [`loops`] and [`ranges`] its loop and range passes,
//! [`interp`] the threaded interpreter tier, [`native`] Relax's entry into the back end, and
//! [`fncost`], [`warm`] and [`exec_census`] the compile profilers.

#![cfg_attr(any(relax, relax_unwind), relax(hot))]

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[macro_use]
#[path = "../../print_direct.rs"]
mod _print;

pub mod fncost;
pub mod interp;
pub mod exec_census;
pub mod warm;
pub mod loops;
pub mod vectorize;
pub mod native;
pub mod opt;
pub mod ranges;
pub mod version;
pub mod web32;
#[cfg(test)]
mod pass_oracle_tests;
#[cfg(all(test, target_arch = "aarch64"))]
mod interp_oracle_tests;

/// One objective from middle-end optimization through switch lowering.
pub use relax_backend::switch::SwitchObjective as OptObjective;

/// This crate's source stamp, folded into relax-compiler's codegen identity.
pub const SRC_STAMP: u128 = relax_session::parse_src_stamp(env!("RELAX_SRC_STAMP"));

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub unsafe fn reset_statics() {
    exec_census::reset_statics();
    fncost::reset_statics();
    interp::reset_statics();
    loops::reset_statics();
    opt::reset_statics();
    warm::reset_statics();
    web32::reset_statics();
}
