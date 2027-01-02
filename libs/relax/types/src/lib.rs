//! Relax's type layer: interned types (types), signatures and impls (tcx), type checking (typeck), layouts,
//! constant evaluation, the borrow checker, definition-owned body queries and stable type hashes. Builds on relax-front.
//! The layers below are re-exported, so every module of Relax is `crate::<module>` in each layer.

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[macro_use]
#[path = "../../print_vfs.rs"]
mod _print;

pub use relax_front::*;

#[cfg(test)]
#[path = "../../../../platform/src/test_alloc.rs"]
mod test_alloc;
/// The test binary's children (tests run alone in their own process), a few at once.
#[cfg(test)]
mod test_child;
pub mod types;
pub mod instance;
pub mod consts;
pub mod const_eval;
pub mod tcx;
#[path = "codedb_reader.rs"]
pub mod codedb_types;
pub mod type_queries;
pub mod typeck;
pub mod layout;
pub mod const_fold;
pub mod cycle;
pub mod borrowck;
/// Per-owner body-check side effects, merged before the crate-wide passes read their sinks.
pub mod body_facts;
pub mod effects;
pub mod contracts;
pub mod lint;
pub mod lint_table;
pub mod lint_levels;
pub mod ast_visit;
pub mod lint_pass;
pub mod lint_unreachable;
pub mod lint_liveness;
pub mod lint_early;
pub mod lint_dead;
pub mod lint_imports;
pub mod lint_late;
pub mod lint_late2;
pub mod significant_drop;
pub mod lint_tail_drop;
pub mod lint_recursion;
pub mod lint_nonlocal;
pub mod item_checks;
pub mod proc_macro_harness;
pub mod privacy_types;
pub mod gat_bounds;
pub mod feature_gate;
pub mod transmute;
pub mod wfcheck;
pub mod unsafety;
pub mod pattern_analysis;
pub mod stable;
pub mod mir;

/// A process-unique number for test scratch names (a clock alone collides between parallel tests).
#[cfg(test)]
pub(crate) fn unique_test_id() -> u128 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    (nanos << 20) | NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) as u128
}

#[cfg(test)]
mod lang_item_tests;
#[cfg(test)]
mod global_allocator_tests;
pub mod infer;

#[cfg(test)]
mod fnhdr_tests;
#[cfg(test)]
mod rejected_shape_tests;

#[cfg(test)]
mod token_source_tests;
pub mod expr_use;
pub mod upvar;
pub mod region_scope;

pub mod next_solver;

/// A name no two tests of this process share (pid and clock alone collide under parallel test threads).
#[cfg(test)]
pub(crate) fn unique_test_suffix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!("{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

/// This crate's source stamp, folded into relax-compiler's codegen identity.
pub const SRC_STAMP: u128 = relax_session::parse_src_stamp(env!("RELAX_SRC_STAMP"));

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub unsafe fn reset_statics() {
    body_facts::reset_statics();
    borrowck::reset_statics();
    layout::reset_statics();
    lint::reset_statics();
    lint_dead::reset_statics();
    lint_imports::reset_statics();
    lint_levels::reset_statics();
    next_solver::reset_statics();
    tcx::reset_statics();
    type_queries::reset_statics();
    typeck::reset_statics();
    unsafety::reset_statics();
}
