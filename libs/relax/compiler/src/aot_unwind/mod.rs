#![forbid(unsafe_code)]

//! Hosted Relax unwind tables. The linker supplies text-relative offsets. Only the
//! walker knows the loaded text address. No pointers or fixups occur on the wire.

mod encode;
mod format;
#[cfg(feature = "cross-backends")]
pub(crate) mod trampoline;
mod walker;

pub use encode::{encode, Function};
pub(crate) use encode::encode_placed;
pub use format::{Action, Arch, CallSite, FrameKind, FrameUnwindInfo, UnwindError, UnwindTable};
pub use walker::{unwind, walk, CleanupResult, PanicKind, Pc, Phase, RegState, StackMemory, Stop, UnwindOutcome};

#[cfg(all(test, feature = "cross-backends"))]
mod tests;
