//! The Splash compute core: a small, statically typed subset of Splash
//! (logic, bounded loops, integers, vectors, fixed arrays and structs,
//! helper functions) compiled ahead of time into AIR, a structured SSA IR,
//! and run by a reference interpreter or native code.
//!
//! ```text
//! Splash source --[parse]--> AST --[lower: types, inlining, math]--> AIR
//!     AIR --> opt              (kernels: forwarding, loop-invariant code
//!                               motion, if-conversion, CSE, dead code,
//!                               strength reduction, multiply-add fusion;
//!                               the same bits, FMA only in math: fast)
//!     AIR --> ir::run          (the reference; also the no-JIT path)
//!     AIR --> arm64            (native scalar code: audio shaders, kernels)
//!     AIR --> neon             (kernels: 4 elements per iteration)
//!     AIR --> wasm             (browsers: scalar, and SIMD128 x4 for kernels)
//!     AIR --> js               (browsers without wasm compilation)
//! ```
//!
//! Front ends decide what a program's entry is and what it can read and
//! write: audio shaders (makepad-script-audio-aot: voices and effects on
//! the audio thread) and geometry kernels ([`geometry`]: per-element
//! kernels over many vertices or instances). Every backend is
//! bit-identical to the interpreter: AIR's ops are total and exactly
//! specified (a fused multiply-add is one rounding everywhere) and math
//! functions are polynomials of those ops (no libm).
//!
//! A kernel runs on every worker only when each access to a buffer it writes
//! is `buf[i]`, the element's own record (or a field of it); any other index
//! (`buf[i * 3 + k]`) runs the whole kernel on one thread
//! (`KernelLowered::parallel_safe`). Keep a vector's components in separate
//! buffers, make the record the element type, or write its values through
//! views of one buffer at the record's stride (`output(ty, stride, offset,
//! buffer)`, every view the same stride).

// thread-locals take no pthread key each on Android (libs/thread_local)
#[macro_use(thread_local)]
extern crate makepad_thread_local;

use relax_api::relax_api;

// Options JIT code reaches in this crate's unmarked items; the binding refuses a tagged Option with no entry.
relax_api::option_layouts! {
    (),
    (f32, f32),
    (ir::Val, ir::Val),
    #[cfg(all(feature = "native-jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    (ir::Val, relax_backend::rir::VReg),
    (ir::Var, i32),
    #[cfg(feature = "vm")]
    (makepad_script::shader_ir::GlobalId, makepad_script::shader_ir::TyId, makepad_script::shader_ir::LocalId, makepad_script::shader_ir::LocalId),
    (u32, u32),
    (u8, usize),
    (usize, ir::Var, u32),
    f64,
    i32,
    i64,
    ir::Val,
    parse::Span,
    #[cfg(all(feature = "native-jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
    relax_backend::rir::VReg,
    u128,
    u16,
    u32,
    u64,
    u8,
    usize,
}

pub mod cost;
pub mod boundary;

/// A run of this process's app ended in place (`makepad run`): what this crate holds of it goes, as a
/// fresh process has it.
#[relax_api]
pub fn end_run() {
    boundary::end_run();
    host::end_run();
    kernel::end_run();
}
pub mod host;
/// The store of native kernel code between runs (the native back ends only).
#[cfg(all(feature = "native-jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
pub mod kcache;
pub mod ir;
pub mod js;
pub mod kernel;
pub mod lower;
pub mod module;
#[cfg(feature = "vm")]
pub mod object;
pub mod opt;
pub mod parse;
pub mod rand;
pub mod work;
mod spmd;
#[cfg(feature = "vm")]
mod air_shader;
#[cfg(feature = "vm")]
pub mod element_route;
#[cfg(feature = "vm")]
pub mod shader_route;
#[cfg(feature = "vm")]
pub mod vm_kernel;
pub mod wasm;

/// Native code through Relax's shared back end (relax-backend): AIR -> RIR -> x64 / arm64.
#[cfg(all(feature = "native-jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
pub mod native;
/// Four elements per iteration through the shared back end (SSE4.1/AVX2, NEON).
#[cfg(all(feature = "native-jit", any(target_arch = "aarch64", target_arch = "x86_64")))]
pub mod native_vec;

/// Classification preserved by the compiler's diagnostic views.
#[relax_api(plain)]
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderErrorKind { Problem, Cancelled, PollLimit }

/// A compilation failure. Diagnostics carry a source span and message.
#[derive(Debug)]
pub struct ShaderError {
    pub kind: ShaderErrorKind,
    pub start: usize,
    pub end: usize,
    pub message: String,
}

impl ShaderError {
    #[inline(always)]
    pub fn new(start: usize, end: usize, message: String) -> Self {
        Self { kind: ShaderErrorKind::Problem, start, end, message }
    }

    pub(crate) fn cancelled() -> Self {
        Self { kind: ShaderErrorKind::Cancelled, start: 0, end: 0, message: String::new() }
    }

    #[inline(always)]
    pub fn is_cancelled(&self) -> bool { self.kind == ShaderErrorKind::Cancelled }

    pub fn poll_limit(span: parse::Span, what: &str, limit: ir::PollLimitReached) -> Self {
        Self { kind: ShaderErrorKind::PollLimit, start: span.start, end: span.end,
            message: format!("{what} stopped after {} loop steps on a page without worker threads", limit.0) }
    }

    /// 1-based line and column of the error start in `src`.
    #[inline(always)]
    pub fn line_col(&self, src: &str) -> (usize, usize) {
        let at = self.start.min(src.len());
        let before = &src[..at];
        let line = before.matches('\n').count() + 1;
        let col = before.len() - before.rfind('\n').map_or(0, |i| i + 1) + 1;
        (line, col)
    }
}

// These diagnostics are also materialized by caller-side compile wrappers.
// Their String never crosses a bound signature; ErrorView borrows the text.
impl Clone for ShaderError {
    #[inline(always)]
    fn clone(&self) -> Self {
        Self { kind: self.kind, start: self.start, end: self.end, message: self.message.clone() }
    }
}

impl PartialEq for ShaderError {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        self.kind == other.kind && self.start == other.start && self.end == other.end && self.message == other.message
    }
}

impl std::fmt::Display for ShaderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_cancelled() { return f.write_str("cancelled"); }
        write!(f, "{} (at {}..{})", self.message, self.start, self.end)
    }
}

#[relax_api(plain)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Backend {
    /// The AIR interpreter (the reference; the path where executable
    /// memory is unavailable).
    Interp,
    /// Native machine code for the host (ARM64 today).
    Native,
}

/// Parses a prelude (a library every program of a front end sees), with
/// its spans placed after `user_len` bytes of user code so an error's span
/// tells which side it is on.
pub fn parse_prelude(src: &str, user_len: usize) -> Vec<parse::Item> {
    let mut toks = parse::lex(src).expect("the prelude lexes");
    for t in &mut toks {
        t.start += user_len + 1;
        t.end += user_len + 1;
    }
    parse::Parser::new(&toks).items().expect("the prelude parses")
}

/// The prelude's items, then the program's own. The program's names shadow
/// the prelude's for the program only: a prelude item the program redefines
/// (`let fade = param(1.0)` over the prelude's `fade`) stays, as
/// `prelude.<name>`, for the prelude's own bodies and for the library items
/// (modules) among `items`, so a user's name never leaks into a library's
/// bodies. `own` names the program's own items (the rest of `items` came
/// from modules).
pub fn with_prelude(items: &[parse::Item], prelude: Vec<parse::Item>, own: &std::collections::HashSet<String>) -> Vec<parse::Item> {
    let names: std::collections::HashSet<String> = items.iter().map(|i| i.name().to_string()).collect();
    let shadowed: std::collections::HashMap<String, String> =
        prelude.iter().filter(|i| names.contains(i.name())).map(|i| (i.name().to_string(), format!("prelude.{}", i.name()))).collect();
    let mut all: Vec<parse::Item> = prelude;
    all.extend(items.iter().cloned());
    if shadowed.is_empty() {
        return all;
    }
    let n_prelude = all.len() - items.len();
    for (k, it) in all.iter_mut().enumerate() {
        if k < n_prelude {
            module::rename_refs(it, &shadowed);
            if let Some(q) = shadowed.get(it.name()) {
                module::set_name(it, q.clone());
            }
        } else if !own.contains(it.name()) {
            module::rename_refs(it, &shadowed);
        }
    }
    all
}

