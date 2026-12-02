//! The commands over what the runtime records: each module answers for the runtime module of its
//! name (relax_compiler::inspect), which keeps the recording hooks, rings and tables.

pub(crate) mod codever;
pub(crate) mod counters;
pub(crate) mod engine_req;
pub(crate) mod events;
pub(crate) mod flightrec;
pub(crate) mod heap;
pub(crate) mod mem;
pub(crate) mod probes;
pub(crate) mod pstream;
pub(crate) mod reliability;
pub(crate) mod remarks;
pub(crate) mod tierlog;
pub(crate) mod timeline;

/// What these modules hold of a run, as a fresh process has it (`run_end`).
pub(crate) unsafe fn reset_statics() {
    heap::reset_statics();
}
