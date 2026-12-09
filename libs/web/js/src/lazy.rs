//! Lazy inner-function compilation (DOD-10).
//!
//! The parse-time compile of a script, module or eval still compiles every
//! function in it: every early error (parser and compiler alike) fires before
//! anything runs, and every enclosing function learns exactly which of its
//! bindings a closure captures. An inner function that qualifies then keeps
//! only a stub (`FunctionBytecode` with no `ops`): its call metadata, its
//! exact `upvalue_descs`, its children and a `LazyBody` saying how to parse
//! and compile its body again on its first call (`Vm::compile_lazy`).
//!
//! The deferred compile reads the function's own source span again, seeds
//! its scope with the upvalue names the eager compile resolved (so every
//! name binds where it did), and does not compile its children: it replays
//! their recorded captures against its own scopes and reuses their ids. Each
//! function body is so compiled at most twice: once at parse time, once on
//! its first call.

use crate::atom::{Atom, AtomTable};
use crate::bytecode::{BindingKind, FunctionBytecode};
use crate::error::{ErrorKind, JsException, JsResult};
use crate::gc::GcHeap;
use crate::value::FuncId;
use crate::vm::Vm;
use std::rc::Rc;

/// Where and how the parser resumes to read one function again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LazyParse {
    /// Byte offset and line of the token parsing resumes at: the `(` of a
    /// function's parameters, or an arrow function's first token.
    pub resume_at: u32,
    pub resume_line: u32,
    /// `FuncNode::line`.
    pub line: u32,
    /// `LP_*` bits.
    pub flags: u8,
}

/// The context the function starts in is strict code.
pub const LP_STRICT: u8 = 1 << 0;
/// An arrow function whose enclosing code may hold `super.x`.
pub const LP_SUPER_PROP: u8 = 1 << 1;
/// An arrow function inside a `for (` head, where `in` ends its body.
pub const LP_NO_IN: u8 = 1 << 2;
/// Module code: `await` is reserved and there are no HTML-like comments.
pub const LP_MODULE: u8 = 1 << 3;
/// Not an arrow: `FuncNode::name` is `Some` (`FunctionBytecode::name`).
pub const LP_OWN_NAME: u8 = 1 << 4;

/// A named function expression's own name binding (`Compiler::closure`).
pub const LC_SELF_BINDING: u8 = 1 << 0;
pub const LC_IN_FUNCTION: u8 = 1 << 1;
pub const LC_ALLOW_SUPER_CALL: u8 = 1 << 2;
pub const LC_CLASS_INITIALIZER: u8 = 1 << 3;

/// A function's upvalue names and binding kinds, in `upvalue_descs` order.
pub type Seed = Rc<[(Atom, BindingKind)]>;

/// What the deferred compile of a function needs about one direct child.
pub struct LazyKid {
    pub seed: Seed,
    /// The child's source span start (`u32::MAX`: none), to check that the
    /// compile meets its children in the same order.
    pub span_start: u32,
}

/// How to compile a stub's body on its first call.
pub struct LazyBody {
    pub parse: LazyParse,
    pub seed: Seed,
    /// One per entry of `FunctionBytecode::children`, in the same order.
    pub kids: Box<[LazyKid]>,
    /// `LC_*` bits.
    pub flags: u8,
}

impl LazyBody {
    /// What the body holds. A child's seed is the child's own while the
    /// child is a stub (its `LazyBody::seed` is the same allocation), so it
    /// is counted here only while this body is its one owner.
    pub(crate) fn bytes(&self) -> usize {
        use std::mem::size_of;
        let seed = |s: &Seed| 2 * size_of::<usize>() + std::mem::size_of_val(&s[..]);
        let kid = |k: &LazyKid| size_of::<LazyKid>() + if Rc::strong_count(&k.seed) == 1 { seed(&k.seed) } else { 0 };
        size_of::<Self>() + seed(&self.seed) + self.kids.iter().map(kid).sum::<usize>()
    }
}

/// `(total, lazy_uncompiled, lazy_compiled_on_demand)` function counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LazyFuncStats {
    /// Live functions (compiled code and stubs).
    pub total: usize,
    /// Stubs whose body has not been compiled yet.
    pub uncompiled: usize,
    /// Stubs compiled on their first call since the heap was made.
    pub compiled_on_demand: u64,
}

impl GcHeap {
    pub fn lazy_func_stats(&self) -> LazyFuncStats {
        let live = self.funcs.iter().flatten();
        let (total, uncompiled) = live.fold((0, 0), |(t, u), f| (t + 1, u + usize::from(f.lazy().is_some())));
        LazyFuncStats { total, uncompiled, compiled_on_demand: self.lazy_compiled }
    }

    /// Puts the compiled body of stub `func` in its slot. The old `Rc` is
    /// replaced, not changed: a `VmTemplate` sharing it keeps its stub.
    fn install_compiled(&mut self, func: FuncId, code: FunctionBytecode) {
        let i = func.0 as usize;
        let old = self.funcs[i].as_deref().map_or(0, crate::gc_sweep::func_bytes);
        let new = crate::gc_sweep::func_bytes(&code)
            + crate::gc::regex_constants(&code).map(|re| re.approx_bytes()).sum::<usize>();
        self.allocated_bytes = self.allocated_bytes.saturating_sub(old);
        self.funcs[i] = Some(Rc::new(code));
        self.lazy_compiled += 1;
        self.note_alloc(new);
    }
}

impl Vm {
    /// Compiles stub `func` in place, keeping its id, so every closure made
    /// of it runs the compiled body. A no-op for compiled code.
    #[cold]
    #[inline(never)]
    pub(crate) fn compile_lazy(&mut self, func: FuncId) -> JsResult<()> {
        let stub = self.heap.func(func).clone();
        let (Some(body), Some(source)) = (stub.lazy(), stub.source()) else { return Ok(()) };
        // The parse reads the whole span, children included: one op per 32
        // bytes of it, and room for its AST and code, about twice its text.
        let len = (source.end - source.start) as usize;
        self.charge_fuel(len as u64 / 32 + 1)?;
        self.check_alloc(len.saturating_mul(2))?;
        let cancel = self.wait_cancel.clone();
        let cancelled = || cancel.as_ref().is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed));
        if cancelled() {
            self.fuel = 0;
            return Err(JsException::BudgetExceeded);
        }
        let text: Rc<str> = self.heap.str_rc(source.text);
        let compiled = crate::parser::parse_lazy(&text, source.start, &stub, body, &mut self.atoms, cancel.as_deref())
            .and_then(|(ast, root)| crate::compiler::compile_lazy(&ast, root, &self.atoms, &mut self.heap, &stub, body));
        self.charge_atoms();
        match compiled {
            Ok(code) => {
                self.heap.install_compiled(func, code);
                Ok(())
            }
            // The parse stopped for the host's abort flag.
            Err(_) if cancelled() => {
                self.fuel = 0;
                Err(JsException::BudgetExceeded)
            }
            Err(e) => {
                let name = self.atoms.to_rc(stub.name);
                let message = format!("Internal error compiling function '{name}' on first call: {} (line {})", e.message, e.line);
                Err(self.throw_error(ErrorKind::SyntaxError, &message))
            }
        }
    }
}

/// The non-index, non-predefined atoms of a stub: its name and the upvalue
/// names its deferred compile and its children's replays look up.
pub(crate) fn stub_gc_atoms(name: Atom, seed: &Seed, kids: &[LazyKid]) -> Box<[Atom]> {
    let mut atoms: Vec<Atom> = std::iter::once(name)
        .chain(seed.iter().map(|&(a, _)| a))
        .chain(kids.iter().flat_map(|k| k.seed.iter().map(|&(a, _)| a)))
        .filter(|&a| a.as_index().is_none() && !AtomTable::is_predefined(a))
        .collect();
    atoms.sort_unstable_by_key(|a| a.0);
    atoms.dedup();
    atoms.into_boxed_slice()
}
