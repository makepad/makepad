//! Relax's base: what every phase shares and nothing above it -- hashing (fxhash, sip), memory accounting (memstat,
//! zone_alloc), clocks, concurrent containers (conc, arena), the lexer and syntax tree (lexer, ast), cfg, the
//! manifests (toml, resolve), the git read path and source mounts (git, gitstore, vfs, inflate)
//! and the proc-macro token model (pm, pm_tokens).
//! The layers below are re-exported, so every module of Relax is `crate::<module>` in each layer.

#![recursion_limit = "1024"]

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

#[macro_use]
#[path = "../../print_vfs.rs"]
mod _print;

/// `test_point!("name")`: a place where a test can hold the thread (test_points.rs). Which of the
/// two is this crate's to say, not the caller's: outside tests it is no code at all.
#[cfg(any(test, feature = "test-points"))]
#[macro_export]
macro_rules! test_point {
    ($name:literal) => { $crate::test_points::reach($name) };
}
#[cfg(not(any(test, feature = "test-points")))]
#[macro_export]
macro_rules! test_point {
    ($name:literal) => {};
}
#[cfg(any(test, feature = "test-points"))]
pub mod test_points;

pub mod fxhash;
pub mod memstat;
pub use relax_session::{memo_local, options, sip, Session};
pub mod conc;
pub mod lockfree;
pub mod pool;
pub mod query;
pub mod preempt;
pub mod stack;
pub mod sstack;
pub mod arena;
pub mod json;
pub mod diag;
pub use relax_lex::lexer;
pub use relax_lex::skip_body;
pub use relax_lex::packed;
pub mod ast;
pub mod toml;
pub mod inflate;
pub mod lz4;
pub mod git;
pub mod gitstore;
pub mod vfs;
pub mod packsrc;
pub mod progress;
pub mod run_state;
pub mod run_threads;
pub mod boot_stats;
pub mod dirs;
pub use relax_lex::tokens as pm_tokens;
pub mod pm;
pub mod host;
pub mod progenv;
pub mod compile_time;
pub mod zone_alloc;
pub mod clock;
pub mod relaxed;
pub mod srchash;
pub mod thread_local_mac;
pub mod tokbuf;
pub mod cfg;
pub mod registry;
pub mod resolve;
pub mod unit_cache;
pub mod sha256;
pub mod std_digest;
pub mod tar;
pub mod image;
pub mod why;
pub mod waits;
pub mod hints;
pub mod effects;
pub mod contracts;
pub mod range_domain;

pub mod scc;

pub mod solver_work;

/// Isolates independently written values on cache lines, including 128-byte lines on Apple Silicon.
#[cfg_attr(target_arch = "aarch64", repr(align(128)))]
#[cfg_attr(not(target_arch = "aarch64"), repr(align(64)))]
pub struct CachePadded<T>(T);

impl<T> CachePadded<T> {
    pub const fn new(value: T) -> Self { Self(value) }
    pub fn into_inner(self) -> T { self.0 }
}

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    fn deref(&self) -> &T { &self.0 }
}

impl<T> std::ops::DerefMut for CachePadded<T> {
    fn deref_mut(&mut self) -> &mut T { &mut self.0 }
}

#[test]
fn cache_padded_alignment_is_128_on_aarch64_and_64_on_x64() {
    let line = if cfg!(target_arch = "aarch64") { 128 } else { 64 };
    assert_eq!(std::mem::align_of::<CachePadded<u64>>(), line);
    assert_eq!(std::mem::size_of::<[CachePadded<u64>; 2]>(), 2 * line);
}

/// The command this process runs as, for the lines that tell the user what to type next
/// (`relax inspect <pid> help`): the linked host's name, or `relax` if none is linked.
/// A property of the process, so reset_statics leaves it.
static TOOL_NAME: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
pub fn set_tool_name(name: &'static str) {
    let _ = TOOL_NAME.set(name);
}
pub fn tool_name() -> &'static str {
    host::init();
    TOOL_NAME.get().copied().unwrap_or("relax")
}

/// This crate's source stamp, folded into relax-compiler's codegen identity.
pub const SRC_STAMP: u128 = relax_session::parse_src_stamp(env!("RELAX_SRC_STAMP"));

/// What this module holds of a run, as a fresh process has it (`run_end`). Nothing of the run is left that could see it.
pub unsafe fn reset_statics() {
    arena::reset_statics();
    boot_stats::reset_statics();
    clock::reset_statics();
    diag::reset_statics();
    pool::reset_statics();
    preempt::reset_statics();
    progress::reset_statics();
    progenv::reset_statics();
    query::reset_statics();
    relaxed::reset_statics();
    solver_work::reset_statics();
    unit_cache::reset_statics();
    vfs::reset_statics();
    waits::reset_statics();
    why::reset_statics();
    zone_alloc::reset_statics();
}
