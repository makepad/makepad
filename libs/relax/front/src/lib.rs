//! Relax's front end: parsing, the crate graph and name resolution (program), macro expansion (macros, preload,
//! derive, builtins, fmtmac, macro_reg) and immutable Rust source contexts (source_context). Builds on relax-base.
//! The layers below are re-exported, so every module of Relax is `crate::<module>` in each layer.

#![recursion_limit = "4096"]

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[macro_use]
#[path = "../../print_vfs.rs"]
mod _print;

pub use relax_base::*;

pub mod lit;
pub mod item_hints;
pub mod builtin_attrs;
pub mod parser;
mod delims;
pub mod program;
pub mod def_collector;
pub mod assoc;
pub mod macros;
pub mod macro_check;
pub mod preload;
pub mod crate_image;
pub mod collected;
#[path = "codedb_reader.rs"]
pub mod codedb_front;
pub mod builtins;
pub mod crates;
pub mod unitgraph;
pub mod native;
pub mod native_stub;
pub mod macro_reg;
pub mod census;
pub mod surface;
pub mod bitflags_native;
pub mod source_context;
pub mod rs_index;
pub mod rs_outline;

pub mod parse_work;
pub mod load_profile;
pub mod exec_profile;

pub mod diagnostics;
pub mod source;
pub mod origin_table;
pub mod compact_toks;

pub mod lang_items;
pub mod target_features;
pub mod feature_tables;
pub mod features;

/// This crate's source stamp, folded into relax-compiler's codegen identity.
pub const SRC_STAMP: u128 = relax_session::parse_src_stamp(env!("RELAX_SRC_STAMP"));

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub unsafe fn reset_statics() {
    builtins::reset_statics();
    crates::reset_statics();
    exec_profile::reset_statics();
    load_profile::reset_statics();
    macro_reg::reset_statics();
    macros::reset_statics();
    native::reset_statics();
    parser::reset_statics();
    preload::reset_statics();
    program::reset_statics();
    source::reset_statics();
    source_context::reset_statics();
    unitgraph::reset_statics();
}
