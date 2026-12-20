//! The OS layer of the live image runtime (jit.rs): one module per concern, each choosing its
//! Linux / macOS / Windows half in one place at its top. jit.rs and the rest of the compiler
//! name no OS API; everything they need from the system goes through these small interfaces.
//!
//! - [`mem`]: the unit's reservation (code + data), committed pages, zeroed read-write memory,
//!   code writes (W^X / icache), compiler stack segments.
//! - [`fault`]: hardware faults in program code (signals / vectored exceptions) handed to the
//!   runtime's portable policy (`jit::on_fault`) as a [`fault::Fault`], the per-thread fault
//!   stack.
//! - [`thread`]: thread ids, names, stack bounds, the watchdog's interrupt, priorities, fork hooks.
//! - [`sample`]: the tier-up sampler's per-thread sources.
//! - [`tls`]: the OS key holding each thread's thread-local block and the fast path JIT code
//!   reads it through.
//! - [`proc`]: foreign symbols and libraries, power state, process arguments, private files.
//! - `implib`: the DLL and export for each symbol in a COFF import library.
//! - `progsig` (unix): the program's signal handlers, run on program threads outside compiles.
//! - `progexc` (Windows): the program's exception handlers, run on program threads outside compiles.

// explicit paths: the file is also loaded through #[path] by the bring-up driver, where nested
// modules would otherwise resolve next to it (the Win32 declarations are not here: relax_session::win32)
#[path = "os/fault.rs"]
pub mod fault;
// read on Windows only (proc.rs `find_imported`); its tests run everywhere
#[cfg(any(windows, test))]
#[path = "os/implib.rs"]
pub(crate) mod implib;
// MakepadOS's kernel-served part (code memory): os/makepados.rs
#[cfg(all(feature = "makepados", makepad_os, target_os = "linux"))]
#[path = "os/makepados.rs"]
pub(crate) mod makepados;
// In the guest the PAL supplies these symbols. The host test executable
// uses the same system TLS libraries as a native compiler build.
#[cfg(all(feature = "makepados", target_os = "linux", test))]
#[link(name = "ssl")]
#[link(name = "crypto")]
extern "C" {}
#[path = "os/mem.rs"]
pub mod mem;
#[path = "os/proc.rs"]
pub mod proc;
#[cfg(windows)]
#[path = "os/progexc.rs"]
pub(crate) mod progexc;
#[cfg(unix)]
#[path = "os/progsig.rs"]
pub(crate) mod progsig;
#[path = "os/sample.rs"]
pub mod sample;
#[path = "os/thread.rs"]
pub mod thread;
#[path = "os/tls.rs"]
pub mod tls;
#[cfg(windows)]
pub(crate) use relax_session::win32;

/// While it lives, the calling thread runs the program's code and its handlers may run there.
#[cfg(unix)]
pub(crate) use progsig::program_thread;
#[cfg(windows)]
pub(crate) use progexc::{program_thread, ProgramThread};

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub(crate) unsafe fn reset_statics() {
    fault::reset_statics();
    #[cfg(unix)]
    progsig::reset_statics();
    #[cfg(windows)]
    progexc::reset_statics();
    proc::reset_statics();
    tls::reset_statics();
}
