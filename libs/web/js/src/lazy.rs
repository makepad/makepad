//! A cold function keeps its validated header and lexical dependencies.
//! Its first call parses its own source, seeks past validated children and
//! installs code in the original slot, shared by all of its closures.

use crate::atom::{Atom, AtomTable};
use crate::bytecode::{BindingKind, FunctionBytecode};
use crate::error::{ErrorKind, JsResult};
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
/// The source is available to the compiler only, including after a reparse.
pub(crate) const LP_HIDDEN_SOURCE: u8 = 1 << 5;

/// A named function expression's own name binding (`Compiler::closure`).
pub const LC_SELF_BINDING: u8 = 1 << 0;
pub const LC_IN_FUNCTION: u8 = 1 << 1;
pub const LC_ALLOW_SUPER_CALL: u8 = 1 << 2;
pub const LC_CLASS_INITIALIZER: u8 = 1 << 3;

/// A function's upvalue names and binding kinds, in `upvalue_descs` order.
pub type Seed = Box<[(Atom, BindingKind)]>;

/// The part of a validated function that survives dropping its syntax tree.
#[derive(Debug)]
pub struct PreFunc {
    pub parse: LazyParse,
    pub start: u32,
    pub end: u32,
    pub end_line: u32,
    pub name: Option<Atom>,
    pub kind: crate::bytecode::FuncKind,
    pub param_count: u16,
    pub formal_length: u16,
    pub has_rest: bool,
    /// The call flags known before any code is emitted.
    pub flags: u8,
    /// Lexical context (`LC_*`) at the function boundary.
    pub ctx: u8,
    pub arrow_uses_arguments: bool,
    pub arrow_captures_receiver: bool,
    pub free: Box<[Atom]>,
    /// Disjoint spans in source order, including parameter defaults.
    pub kids: Box<[Rc<PreFunc>]>,
}

impl PreFunc {
    fn own_bytes(&self) -> u32 {
        self.end - self.parse.resume_at - self.kids.iter().map(|k| k.end - k.parse.resume_at).sum::<u32>()
    }

    fn bytes(&self) -> usize {
        use std::mem::{size_of, size_of_val};
        size_of::<Self>() + 2 * size_of::<usize>() + size_of_val(&self.free[..])
            + size_of_val(&self.kids[..]) + self.kids.iter().map(|kid| kid.bytes()).sum::<usize>()
    }
}

pub struct LazyBody {
    pub pre: Rc<PreFunc>,
    pub seed: Seed,
}

impl LazyBody {
    pub(crate) fn bytes(&self) -> usize {
        use std::mem::{size_of, size_of_val};
        size_of::<Self>() + size_of_val(&self.seed[..]) + self.pre.bytes()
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
        let (Some(body), Some(source)) = (stub.lazy(), stub.compilation_source()) else { return Ok(()) };
        // A seek skips the child's parameters and body. Its key or name
        // (including a computed expression) still belongs to this parse.
        let len = body.pre.own_bytes() as usize;
        self.charge_fuel(len as u64 / 32 + 1)?;
        self.check_alloc(len.saturating_mul(2))?;
        let cancel = self.wait_cancel.clone();
        let cancelled = || cancel.as_ref().is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed));
        if cancelled() {
            self.fuel = 0;
            return Err(self.budget_exceeded(crate::error::BudgetLimit::Stopped));
        }
        let start = crate::StatsTimer::start();
        self.heap.parse_stats.lazy_compiles += 1;
        self.heap.parse_stats.lazy_reparsed_bytes += len as u64;
        let text: Rc<str> = self.heap.str_rc(source.text);
        let compiled = crate::parser::parse_lazy(&text, source.start, &stub, body, &mut self.atoms, cancel.as_deref())
            .and_then(|(ast, root)| crate::compiler::compile_lazy(&ast, root, &self.atoms, &mut self.heap, &stub, body));
        self.heap.parse_stats.lazy_compile_ns += start.elapsed().as_nanos() as u64;
        self.charge_atoms();
        match compiled {
            Ok(code) => {
                self.heap.parse_stats.funcs_compiled += 1;
                self.heap.install_compiled(func, code);
                Ok(())
            }
            // The parse stopped for the host's abort flag.
            Err(_) if cancelled() => {
                self.fuel = 0;
                Err(self.budget_exceeded(crate::error::BudgetLimit::Stopped))
            }
            Err(e) => {
                let name = self.atoms.to_rc(stub.name);
                let message = format!("Internal error compiling function '{name}' on first call: {} (line {})", e.message, e.line);
                Err(self.throw_error(ErrorKind::SyntaxError, &message))
            }
        }
    }
}

/// A descendant has no heap function of its own until its parent compiles.
/// Keep its names alive even if none of them escape into the parent's seed.
pub(crate) fn stub_gc_atoms(name: Atom, pre: &PreFunc) -> Box<[Atom]> {
    fn visit(pre: &PreFunc, atoms: &mut Vec<Atom>) {
        atoms.extend(pre.name);
        atoms.extend_from_slice(&pre.free);
        for kid in &pre.kids {
            visit(kid, atoms);
        }
    }
    let mut atoms = vec![name];
    visit(pre, &mut atoms);
    atoms.retain(|&a| a.as_index().is_none() && !AtomTable::is_predefined(a));
    atoms.sort_unstable_by_key(|a| a.0);
    atoms.dedup();
    atoms.into_boxed_slice()
}
