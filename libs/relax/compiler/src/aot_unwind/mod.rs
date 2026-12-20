#![forbid(unsafe_code)]

//! Hosted Relax unwind tables. The linker supplies text-relative offsets. Only the
//! walker knows the loaded text address. No pointers or fixups occur on the wire.

mod encode;
mod format;
mod walker;

pub use encode::{encode, Function};
pub use format::{Action, Arch, CallSite, FrameKind, FrameUnwindInfo, UnwindError, UnwindTable};
pub use walker::{unwind, CleanupResult, PanicKind, Pc, RegState, StackMemory, UnwindOutcome};

#[cfg(test)]
mod tests;
