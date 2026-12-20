//! A compiled function: its register bytecode (`reg_bytecode`), constants
//! and the metadata the VM and the diagnostics read off the dispatch loop.

use crate::atom::Atom;
use crate::error::BudgetLimit;
use crate::reg_bytecode::{ExceptionHandler, RegOp};
use crate::value::{FuncId, JsValue, StrId};
use crate::vm::Vm;

/// One declaration of a script or sloppy-`eval` global batch
/// (`ColdFuncMeta::global_decls`), checked and made together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalDecl {
    /// A script-level `let`/`const`/`class` binding, uninitialised.
    Lexical { name: Atom, is_const: bool },
    /// A script-level `var` (or function): a property of the global object.
    Var { name: Atom, function: bool },
    /// The `var` of a sloppy `eval`: a configurable global property.
    EvalVar { name: Atom, function: bool },
    /// Annex B.3.3.2: the script-level `var` of a block function. Declares
    /// nothing when a global lexical binding already has the name.
    AnnexB { name: Atom },
}

impl GlobalDecl {
    pub fn name(self) -> Atom {
        match self {
            GlobalDecl::Lexical { name, .. } | GlobalDecl::Var { name, .. } | GlobalDecl::EvalVar { name, .. } | GlobalDecl::AnnexB { name } => name,
        }
    }
}

/// A function's source text: bytes `start..end` of a string shared by every
/// function compiled from the same source.
#[derive(Clone, Copy, Debug)]
pub struct FnSourceRef {
    pub text: StrId,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UpvalueDesc {
    /// Captures a local of the enclosing function (else one of its upvalues).
    pub is_local: bool,
    pub index: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FuncKind {
    /// The top-level code of a script.
    Script,
    Module,
    Normal,
    Arrow,
    /// A method, getter or setter: callable, never a constructor.
    Method,
    ClassConstructor,
    DerivedConstructor,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingKind {
    Param,
    Var,
    Let,
    Const,
    /// A function declaration: assignable, initialised at block entry.
    Function,
    /// A named function expression's own name: writes are ignored.
    FuncName,
    /// A compiler temporary; never found by name.
    Temp,
}

impl BindingKind {
    /// Has a temporal dead zone.
    pub fn is_lexical(self) -> bool {
        matches!(self, BindingKind::Let | BindingKind::Const)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvalBinding {
    pub name: Atom,
    pub kind: BindingKind,
    pub is_local: bool,
    pub index: u16,
    pub env_depth: u16,
    /// Bound by a simple `catch (e)` clause with no enclosing lexical conflict
    /// in the same variable scope (Annex B §B.3.4).
    pub is_simple_catch: bool,
}

/// An object environment a dynamic name lookup visits: a sloppy function's
/// eval variable environment, or the object of a `with` statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DynamicEnv {
    pub desc: UpvalueDesc,
    pub is_with: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectEvalSite {
    pub module_id: Option<crate::module::ModuleId>,
    pub class_initializer: bool,
    pub allow_super_call: bool,
    pub bindings: Vec<EvalBinding>,
    pub envs: Vec<DynamicEnv>,
    pub has_own_eval_env: bool,
    /// Index in `envs` of the eval variable environment of the calling
    /// function, where the evaluated code's `var`s go.
    pub own_eval_env_index: Option<u16>,
    pub in_function: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VarFallback {
    Global,
    Local { slot: u16, kind: BindingKind },
    Upvalue { index: u16, kind: BindingKind },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DynamicVar {
    pub name: Atom,
    pub envs: Vec<DynamicEnv>,
    pub fallback: VarFallback,
}

/// Collects and deduplicates all non-predefined, non-index `Atom`s referenced by
/// a compiled function so GC marks `FunctionBytecode` without scanning `ops`.
pub(crate) fn collect_gc_atoms<'a>(
    name: Atom,
    cold_atoms: &[Atom],
    ic_atoms: &[Atom],
    global_decls: impl Iterator<Item = &'a GlobalDecl>,
    eval_sites: &[DirectEvalSite],
    dynamic_vars: &[DynamicVar],
) -> Box<[Atom]> {
    let mut atoms = Vec::new();
    let mut push = |a: Atom| {
        if a.as_index().is_none() && !crate::atom::AtomTable::is_predefined(a) {
            atoms.push(a);
        }
    };
    push(name);
    for &a in cold_atoms.iter().chain(ic_atoms) {
        push(a);
    }
    for decl in global_decls {
        push(decl.name());
    }
    for site in eval_sites {
        for b in &site.bindings {
            push(b.name);
        }
    }
    for var in dynamic_vars {
        push(var.name);
    }
    atoms.sort_unstable_by_key(|a| a.0);
    atoms.dedup();
    atoms.into_boxed_slice()
}

/// A compiled function. Hot fields live inline (`<= 128` bytes); what only
/// cold paths read sits behind `cold`, absent when all of it is empty.
pub struct FunctionBytecode {
    /// Packed register instructions, checked by `reg_bytecode::verify_reg_bytecode`.
    pub ops: Box<[RegOp]>,
    /// Property/global names indexed by the `*IC` instructions.
    pub ic_atoms: Box<[Atom]>,
    /// Precomputed deduplicated dynamic atoms referenced by this function
    /// (excluding predefined & inline-index atoms), for O(unique atoms) GC marking.
    pub gc_atoms: Box<[Atom]>,
    /// `LoadConst`, `AddK` and `BitAndK` operands: numbers, strings and
    /// BigInts. The last `const_regs` are the constant registers' values.
    pub consts: Box<[JsValue]>,
    pub upvalue_descs: Box<[UpvalueDesc]>,
    /// Functions this one instantiates with `MakeClosure`.
    pub children: Box<[FuncId]>,
    pub cold: Option<Box<ColdFuncMeta>>,
    pub name: Atom,
    /// The name as a string value: a closure's `name` property.
    pub name_str: StrId,
    pub source_name: StrId,
    pub formal_length: u16,
    pub param_count: u16,
    /// Registers of a frame: parameters, locals and temporaries, then the
    /// constant registers, then the operands.
    pub frame_size: u16,
    /// The first of the constant registers: loaded when a frame is set up and
    /// never written, they are constants an instruction reads as operands.
    pub const_base: u16,
    pub const_regs: u8,
    pub kind: FuncKind,
    /// `FN_*` bits.
    pub flags: u8,
    /// `CALL_*` bits; 0 in a stub whose body is not compiled yet.
    pub call: u8,
}

const _: () = assert!(std::mem::size_of::<FunctionBytecode>() <= 128);

pub const FN_GENERATOR: u8 = 1 << 0;
pub const FN_ASYNC: u8 = 1 << 1;
pub const FN_STRICT: u8 = 1 << 2;
pub const FN_ARROW: u8 = 1 << 3;
/// The call keeps its actual argument list (for `arguments` and the
/// implicit derived constructor).
pub const FN_USES_ARGUMENTS: u8 = 1 << 4;
/// A script compiled by direct or indirect `eval`.
pub const FN_EVAL: u8 = 1 << 5;
/// Function writes to or captures a formal parameter slot.
pub const FN_MUTATES_PARAM: u8 = 1 << 6;
/// The body is a straight-line return a caller can finish without a frame
/// (`jit::Leaf`).
pub const FN_LEAF: u8 = 1 << 7;

/// A call runs in a frame pushed over its operands: no generator, async
/// function or class constructor.
pub const CALL_INLINE: u8 = 1 << 0;
/// `new` does too, for an ordinary constructor.
pub const CALL_CONSTRUCTS: u8 = 1 << 1;
/// Its frame keeps the arguments, for the `f.arguments` of a sloppy function or a `ForwardCall`.
pub const CALL_KEEPS_ARGS: u8 = 1 << 2;
/// Its frame takes the receiver as it is: the function is strict or an arrow.
pub const CALL_RAW_THIS: u8 = 1 << 3;
/// Its frame always saves the arguments, as the registers of the parameters can differ from them.
pub const CALL_SAVES_ARGS: u8 = 1 << 4;
/// No local captured by a child is subsequently accessed or shared.
pub(crate) const CALL_PRIVATE_CAPTURES: u8 = 1 << 5;
/// A closure made before compilation can still own unboxed locals.
pub(crate) const CALL_CHECK_CAPTURES: u8 = 1 << 6;

/// In a `ColdFuncMeta::callee_spans` end: the span indexes `callee_pool`
/// rather than the source text `callee_src`.
pub const CALLEE_IN_POOL: u32 = 1 << 31;

/// What a function needs only off the dispatch loop: its source text and
/// line table, call-site names for errors, and the rarer `RareFuncMeta`.
#[derive(Default)]
pub struct ColdFuncMeta {
    /// The span for deferred compilation or `Function.prototype.toString`.
    pub source: Option<FnSourceRef>,
    pub line_table: Box<[(u32, u32)]>,
    /// `(pc, start, end)` of the callee text of each named call instruction,
    /// ascending by pc (the instruction's last word): what a "not a function"
    /// error names.
    /// Bytes of `callee_src`, or of `callee_pool` when `end` has
    /// `CALLEE_IN_POOL`.
    pub callee_spans: Box<[(u32, u32, u32)]>,
    pub(crate) execution: Option<Box<ExecutionMeta>>,
    /// The source text the callee spans index: the callee as written.
    pub callee_src: Option<StrId>,
    /// Rendered callee names for functions without a shared source span.
    pub callee_pool: Box<str>,
    pub module_id: Option<crate::module::ModuleId>,
    /// The static exception table, innermost region first.
    pub handlers: Box<[ExceptionHandler]>,
    /// Names the cold instructions index: globals, uncached properties,
    /// private names, `super` keys and eval declarations.
    pub cold_atoms: Box<[Atom]>,
    /// Compiled patterns `NewRegExp` instantiates.
    pub regexps: Box<[std::rc::Rc<crate::regexp::CompiledRegExp>]>,
    /// The batches `DeclareGlobals` makes.
    pub global_decls: Box<[Box<[GlobalDecl]>]>,
    pub rare: Option<Box<RareFuncMeta>>,
    /// A stub's deferred body (`lazy.rs`); `None` once compiled.
    pub lazy: Option<Box<crate::lazy::LazyBody>>,
    /// What an `FN_LEAF` body does.
    pub(crate) leaf: Option<crate::jit::Leaf>,
}

/// Interpreter plans derived once before publishing the bytecode.
#[derive(Default)]
pub(crate) struct ExecutionMeta {
    argument_aliases: u64,
    /// Resume PCs where a call's result temporary is immediately dropped.
    discarded_calls: Box<[u64]>,
    dense_loops: Box<[crate::vm::DenseLoop]>,
}

impl ExecutionMeta {
    pub(crate) fn for_body(ops: &[crate::reg_bytecode::RegOp], discarded: Vec<u64>) -> Option<Box<Self>> {
        let dense_loops = crate::vm::DenseLoop::recognize(ops);
        if dense_loops.is_empty() && discarded.is_empty() { return None; }
        Some(Box::new(Self { argument_aliases: 0, discarded_calls: discarded.into(), dense_loops }))
    }
}

/// Metadata few functions have: templates, eval, `with`, mapped
/// `arguments`, strict islands and derived constructors.
#[derive(Default)]
pub struct RareFuncMeta {
    pub this_slot: Option<u16>,
    pub template_sites: Box<[(Vec<Option<StrId>>, Vec<StrId>)]>,
    pub eval_sites: Box<[DirectEvalSite]>,
    /// `(pc, site)` of each direct `eval` call instruction, ascending by pc
    /// (the instruction's last word).
    pub eval_pcs: Box<[(u32, u16)]>,
    pub dynamic_vars: Box<[DynamicVar]>,
    /// Parameter indices a sloppy mapped `arguments` object aliases.
    pub mapped_params: Box<[u16]>,
    /// Bytecode PC ranges `[lo, hi)` that execute in strict mode inside a
    /// sloppy enclosing function (e.g. class heritage and computed keys).
    pub strict_ranges: Box<[(u32, u32)]>,
    /// The upvalue holding the variable environment `DeclareEvalVar` fills.
    pub eval_var_env_upvalue: u16,
}

impl RareFuncMeta {
    fn is_empty(&self) -> bool {
        self.this_slot.is_none()
            && self.template_sites.is_empty()
            && self.eval_sites.is_empty()
            && self.dynamic_vars.is_empty()
            && self.mapped_params.is_empty()
            && self.strict_ranges.is_empty()
            && self.eval_var_env_upvalue == 0
    }

    fn bytes(&self) -> usize {
        use std::mem::size_of_val;
        std::mem::size_of::<Self>()
            + size_of_val(&*self.template_sites)
            + self.template_sites.iter().map(|(c, r)| size_of_val(&c[..]) + size_of_val(&r[..])).sum::<usize>()
            + size_of_val(&*self.eval_sites)
            + size_of_val(&*self.eval_pcs)
            + self.eval_sites.iter().map(|e| size_of_val(&e.bindings[..]) + size_of_val(&e.envs[..])).sum::<usize>()
            + size_of_val(&*self.dynamic_vars)
            + self.dynamic_vars.iter().map(|v| size_of_val(&v.envs[..])).sum::<usize>()
            + size_of_val(&*self.mapped_params)
            + size_of_val(&*self.strict_ranges)
    }
}

impl ColdFuncMeta {
    /// Boxes `self` with `rare` (boxed only when not empty), or `None` when
    /// every field is empty.
    pub fn boxed(mut self, rare: RareFuncMeta) -> Option<Box<Self>> {
        self.rare = (!rare.is_empty()).then(|| Box::new(rare));
        let empty = self.source.is_none()
            && self.line_table.is_empty()
            && self.callee_spans.is_empty()
            && self.execution.is_none()
            && self.module_id.is_none()
            && self.handlers.is_empty()
            && self.cold_atoms.is_empty()
            && self.regexps.is_empty()
            && self.global_decls.is_empty()
            && self.rare.is_none()
            && self.lazy.is_none();
        (!empty).then(|| Box::new(self))
    }
}

impl FunctionBytecode {
    /// The compiler dropped the result in an unaliased temporary. A
    /// caller still checks its argument window and any open captures.
    #[inline]
    pub(crate) fn drops_result(&self, pc: usize, slot: usize) -> bool {
        slot >= usize::from(self.const_base) + usize::from(self.const_regs)
            && slot >= usize::from(self.param_count)
            && self.execution().and_then(|meta| meta.discarded_calls.get(pc / 64))
                .is_some_and(|word| word & (1 << (pc % 64)) != 0)
    }

    #[inline]
    pub fn is_generator(&self) -> bool {
        self.flags & FN_GENERATOR != 0
    }
    #[inline]
    pub fn is_async(&self) -> bool {
        self.flags & FN_ASYNC != 0
    }
    #[inline]
    pub fn strict(&self) -> bool {
        self.flags & FN_STRICT != 0
    }
    #[inline]
    pub fn is_arrow(&self) -> bool {
        self.flags & FN_ARROW != 0
    }
    #[inline]
    pub fn uses_arguments(&self) -> bool {
        self.flags & FN_USES_ARGUMENTS != 0
    }
    #[inline]
    pub fn mutates_param(&self) -> bool {
        self.flags & FN_MUTATES_PARAM != 0
    }
    #[inline]
    pub fn is_eval(&self) -> bool {
        self.flags & FN_EVAL != 0
    }
    /// Whether `Call` and `new` can enter the function by pushing its frame.
    #[inline]
    pub fn calls_inline(&self) -> bool {
        self.call & CALL_INLINE != 0
    }
    #[inline]
    pub fn constructs_inline(&self) -> bool {
        self.call & CALL_CONSTRUCTS != 0
    }
    /// Whether a frame of the function keeps its arguments without an `arguments` object.
    #[inline]
    pub fn keeps_args(&self) -> bool {
        self.call & CALL_KEEPS_ARGS != 0
    }
    /// Whether a caller can finish the body without a frame.
    #[inline(always)]
    pub(crate) fn is_leaf(&self) -> bool {
        self.flags & FN_LEAF != 0
    }

    /// The body as a caller can finish it without a frame.
    #[inline]
    pub(crate) fn leaf(&self) -> Option<crate::jit::Leaf> {
        if self.flags & FN_LEAF == 0 {
            return None;
        }
        self.cold.as_deref()?.leaf
    }

    /// How a call enters this compiled code: `call`, and the `leaf`.
    pub(crate) fn note_entry(&mut self) {
        let plain = !self.is_async() && !self.is_generator();
        let sloppy = plain && !self.strict() && self.kind == FuncKind::Normal && !self.is_arrow();
        if plain && !matches!(self.kind, FuncKind::ClassConstructor | FuncKind::DerivedConstructor) {
            self.call |= CALL_INLINE;
        }
        if plain && self.kind == FuncKind::Normal && !self.is_arrow() {
            self.call |= CALL_CONSTRUCTS;
        }
        if sloppy {
            self.call |= CALL_KEEPS_ARGS;
        }
        if self.strict() || self.is_arrow() {
            self.call |= CALL_RAW_THIS;
        }
        if self.uses_arguments() || self.keeps_args() && self.mutates_param() {
            self.call |= CALL_SAVES_ARGS;
        }
        if self.is_arrow() && self.upvalue_descs.len() > crate::object_data::INLINE_CAPTURES {
            self.call |= CALL_CHECK_CAPTURES;
        }
        if let Some(mask) = self.argument_aliases() {
            self.cold.get_or_insert_default().execution.get_or_insert_default().argument_aliases = mask;
        }
        if let Some(leaf) = crate::jit::Leaf::recognize(self) {
            self.flags |= FN_LEAF;
            self.cold.get_or_insert_default().leaf = Some(leaf);
        }
    }

    #[inline]
    fn rare(&self) -> Option<&RareFuncMeta> {
        self.cold.as_deref()?.rare.as_deref()
    }

    /// A stub's deferred body: `Some` until its first call compiles it.
    #[inline]
    pub fn lazy(&self) -> Option<&crate::lazy::LazyBody> {
        self.cold.as_deref()?.lazy.as_deref()
    }

    /// What `Function.prototype.toString` returns.
    pub fn source(&self) -> Option<FnSourceRef> {
        if self.lazy().is_some_and(|body| body.pre.parse.flags & crate::lazy::LP_HIDDEN_SOURCE != 0) {
            return None;
        }
        self.compilation_source()
    }

    pub(crate) fn compilation_source(&self) -> Option<FnSourceRef> {
        self.cold.as_deref()?.source
    }
    pub fn module_id(&self) -> Option<crate::module::ModuleId> {
        self.cold.as_deref()?.module_id
    }
    pub fn line_table(&self) -> &[(u32, u32)] {
        self.cold.as_deref().map_or(&[], |c| &c.line_table)
    }
    /// The text the source callee spans index, kept alive by the function.
    pub fn callee_src(&self) -> Option<StrId> {
        self.cold.as_deref()?.callee_src
    }
    fn execution(&self) -> Option<&ExecutionMeta> {
        self.cold.as_deref()?.execution.as_deref()
    }

    #[inline]
    pub(crate) fn dense_loops(&self) -> &[crate::vm::DenseLoop] {
        self.execution().map_or(&[], |meta| &meta.dense_loops)
    }

    /// The entry builds `arguments` and can copy it to locals before the first
    /// branch. Reject any other use of those locals, including use as a key.
    /// A mapped parameter must still agree with its saved argument. Closures,
    /// handlers and frame replacement would require tracking more continuations.
    pub fn argument_aliases(&self) -> Option<u64> {
        use crate::reg_bytecode::{register_effects, register_span as span, sites, Insn, Opcode::*, MAX_TRACKED_REGS};
        if !self.uses_arguments() || usize::from(self.frame_size) > MAX_TRACKED_REGS
            || !self.calls_inline() || !self.eval_sites().is_empty() || !self.dynamic_vars().is_empty()
            || !self.strict_ranges().is_empty()
        {
            return None;
        }
        let mut instructions = sites(&self.ops);
        let Insn { op: BuildArguments, a, b: unmapped, .. } = instructions.next()?.insn else { return None };
        let local = |r| r >= u32::from(self.param_count) && r < u32::from(self.const_base);
        if !local(a) || !self.children.is_empty() || !self.handlers().is_empty() || unmapped == 0 && self.mutates_param() {
            return None;
        }
        let mut aliases = span(a, 1);
        let mut touched = aliases;
        let mut straight = true;
        for site in instructions {
            let Insn { op, a, c, .. } = site.insn;
            if matches!(op, BuildArguments | TailCall | ForInNext) || site.target() == Some(0) {
                return None;
            }
            straight &= site.target().is_none() && !op.is_terminator();
            let (reads, writes) = register_effects(&site.insn)?;
            if writes & aliases != 0 { return None; }
            if reads & aliases != 0 {
                match op {
                    Mov if straight && local(a) && touched & writes == 0 => aliases |= writes,
                    GetPropIC => {
                        let key = *self.ic_atoms.get(c as usize)?;
                        if key != Atom::LENGTH && key.as_index().is_none() { return None; }
                    }
                    GetElem if aliases & span(c, 1) == 0 => {}
                    _ => return None,
                }
            }
            touched |= reads | writes;
        }
        Some(aliases)
    }

    /// Alias mask recognized by interpreter resume and materialization.
    #[inline]
    pub fn deferred_arguments(&self) -> u64 {
        self.execution().map_or(0, |meta| meta.argument_aliases)
    }

    /// The compiler's discarded-result bitset, by pc (`drops_result`).
    pub(crate) fn discarded_calls(&self) -> &[u64] {
        self.execution().map_or(&[], |meta| &meta.discarded_calls)
    }

    #[inline]
    pub(crate) fn argument_register(&self, reg: usize) -> bool {
        reg < u64::BITS as usize && self.deferred_arguments() >> reg & 1 != 0
    }

    pub fn this_slot(&self) -> Option<u16> {
        self.rare()?.this_slot
    }
    pub fn template_sites(&self) -> &[(Vec<Option<StrId>>, Vec<StrId>)] {
        self.rare().map_or(&[], |r| &r.template_sites)
    }
    pub fn eval_sites(&self) -> &[DirectEvalSite] {
        self.rare().map_or(&[], |r| &r.eval_sites)
    }
    /// The direct `eval` site of the call instruction ending at `pc`.
    pub fn eval_site_at(&self, pc: usize) -> Option<&DirectEvalSite> {
        let rare = self.rare()?;
        let i = rare.eval_pcs.binary_search_by_key(&(pc as u32), |e| e.0).ok()?;
        rare.eval_sites.get(rare.eval_pcs[i].1 as usize)
    }
    pub fn handlers(&self) -> &[ExceptionHandler] {
        self.cold.as_deref().map_or(&[], |c| &c.handlers)
    }
    pub fn cold_atoms(&self) -> &[Atom] {
        self.cold.as_deref().map_or(&[], |c| &c.cold_atoms)
    }
    /// Cold atom `i` (an operand of a cold instruction).
    #[inline]
    pub fn cold_atom(&self, i: u32) -> Atom {
        self.cold_atoms()[i as usize]
    }
    pub fn regexps(&self) -> &[std::rc::Rc<crate::regexp::CompiledRegExp>] {
        self.cold.as_deref().map_or(&[], |c| &c.regexps)
    }
    pub fn global_decls(&self) -> &[Box<[GlobalDecl]>] {
        self.cold.as_deref().map_or(&[], |c| &c.global_decls)
    }
    pub fn dynamic_vars(&self) -> &[DynamicVar] {
        self.rare().map_or(&[], |r| &r.dynamic_vars)
    }
    /// Parameter indices a sloppy mapped `arguments` object aliases.
    pub fn mapped_params(&self) -> &[u16] {
        self.rare().map_or(&[], |r| &r.mapped_params)
    }
    pub fn strict_ranges(&self) -> &[(u32, u32)] {
        self.rare().map_or(&[], |r| &r.strict_ranges)
    }
    pub fn eval_var_env_upvalue(&self) -> u16 {
        self.rare().map_or(0, |r| r.eval_var_env_upvalue)
    }

    /// Heap bytes behind `cold`.
    pub(crate) fn cold_bytes(&self) -> usize {
        use std::mem::size_of_val;
        self.cold.as_deref().map_or(0, |c| {
            std::mem::size_of::<ColdFuncMeta>()
                + size_of_val(&*c.line_table)
                + size_of_val(&*c.callee_spans)
                + c.execution.as_deref().map_or(0, |meta| {
                    size_of_val(meta) + size_of_val(&*meta.discarded_calls)
                        + meta.dense_loops.iter().map(crate::vm::DenseLoop::bytes).sum::<usize>()
                })
                + c.callee_pool.len()
                + size_of_val(&*c.handlers)
                + size_of_val(&*c.cold_atoms)
                + size_of_val(&*c.regexps)
                + size_of_val(&*c.global_decls)
                + c.global_decls.iter().map(|b| size_of_val(&**b)).sum::<usize>()
                + c.rare.as_deref().map_or(0, RareFuncMeta::bytes)
                + c.lazy.as_deref().map_or(0, crate::lazy::LazyBody::bytes)
        })
    }

    /// The source line of the instruction at `pc`.
    pub fn line_at(&self, pc: usize) -> u32 {
        let mut line = 0;
        for &(start, l) in self.line_table() {
            if start as usize > pc {
                break;
            }
            line = l;
        }
        line
    }

    /// The source slice of the callee at `pc`, or its pre-rendered name for
    /// functions without shared source.
    pub fn callee_at<'a>(&'a self, pc: usize, heap: &'a crate::gc::GcHeap) -> Option<&'a str> {
        let cold = self.cold.as_deref()?;
        let i = cold.callee_spans.binary_search_by_key(&(pc as u32), |e| e.0).ok()?;
        let (_, start, end) = cold.callee_spans[i];
        if let Some(src) = cold.callee_src {
            heap.str(src).get(start as usize..end as usize)
        } else {
            cold.callee_pool.get(start as usize..(end & !CALLEE_IN_POOL) as usize)
        }
    }

    /// Sets the constant registers of a new frame, whose registers `frame` is.
    #[inline]
    pub(crate) fn load_const_regs(&self, frame: &mut [JsValue]) {
        let n = self.const_regs as usize;
        let at = self.const_base as usize;
        frame[at..at + n].copy_from_slice(&self.consts[self.consts.len() - n..]);
    }

    /// The value register `r` holds in every frame, if it is a constant one.
    pub fn const_reg(&self, r: u32) -> Option<JsValue> {
        let n = self.const_regs as usize;
        let i = (r as usize).checked_sub(self.const_base as usize)?;
        (i < n).then(|| self.consts[self.consts.len() - n + i])
    }

    /// What `reg_bytecode::verify_reg_bytecode` and the disassembler read.
    pub fn reg_code(&self) -> crate::reg_bytecode::RegCode<'_> {
        crate::reg_bytecode::RegCode {
            ops: &self.ops,
            handlers: self.handlers(),
            frame_size: self.frame_size,
            param_count: self.param_count,
            tables: crate::reg_bytecode::TableLens {
                consts: self.consts.len(),
                ic_atoms: self.ic_atoms.len(),
                cold_atoms: self.cold_atoms().len(),
                upvalues: self.upvalue_descs.len(),
                children: self.children.len(),
                regexps: self.regexps().len(),
                templates: self.template_sites().len(),
                dynamic_vars: self.dynamic_vars().len(),
                global_decls: self.global_decls().len(),
            },
        }
    }

    pub fn is_constructor(&self) -> bool {
        !self.is_async() && !self.is_generator() && matches!(self.kind, FuncKind::Normal | FuncKind::ClassConstructor | FuncKind::DerivedConstructor)
    }
}

/// Fuel and recursion budget, so hostile page script can never hang the host.
#[derive(Clone, Copy, Debug)]
pub struct JsBudget {
    /// Safepoints (loop back-edges and calls) one entry from the host may
    /// pass before it is aborted with `JsException::BudgetExceeded`.
    pub ops_remaining: u64,
    /// Longest one entry from the host may run, polled with the abort flag
    /// (every few thousand safepoints); `None` puts no limit on time.
    pub max_run_time: Option<std::time::Duration>,
    pub max_call_depth: usize,
    pub max_heap_bytes: usize,
    /// Native Rust stack bytes allowed per JS host entry before reporting a stack overflow.
    pub max_native_stack_bytes: usize,
    /// Instruction and backtracking budget per RegExp execution.
    pub max_regex_steps: u64,
    /// Exposes `SharedArrayBuffer` on globals when true. Standalone JS / Test262
    /// runtimes keep this enabled by default; browser documents gate it on
    /// `crossOriginIsolated` (COOP `same-origin` + COEP).
    pub enable_shared_array_buffer: bool,
}

/// Default JS heap limit per runtime: 2 GiB on 64-bit targets (matching modern
/// desktop browsers for large SPAs/WebGL/media apps), 256 MiB on 32-bit targets.
#[cfg(target_pointer_width = "64")]
pub const DEFAULT_MAX_HEAP_BYTES: usize = 2 << 30;
#[cfg(not(target_pointer_width = "64"))]
pub const DEFAULT_MAX_HEAP_BYTES: usize = 256 << 20;

impl Default for JsBudget {
    fn default() -> Self {
        JsBudget {
            ops_remaining: 50_000_000,
            max_run_time: None,
            max_call_depth: 512,
            max_heap_bytes: DEFAULT_MAX_HEAP_BYTES,
            max_native_stack_bytes: crate::vm::MAX_NATIVE_STACK_BYTES,
            max_regex_steps: 2_000_000,
            enable_shared_array_buffer: true,
        }
    }
}

/// Execution policy and the state of the current or most recent host entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionState {
    pub fuel_limit: u64,
    pub fuel_remaining: u64,
    pub max_run_time: Option<std::time::Duration>,
    pub deadline: Option<std::time::Instant>,
    /// The host flag can be set before the next safepoint observes it.
    pub interrupt_requested: bool,
    /// Which execution limit stopped the entry. Heap failures are separate.
    pub interrupt_reason: Option<BudgetLimit>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsMemoryUsage {
    /// Bytes charged to the heap, including JIT storage. Garbage remains
    /// charged until collected.
    pub live_bytes: usize,
    /// Charged bytes plus unused capacity of the GC slot arenas.
    pub reserved_bytes: usize,
    /// Highest `live_bytes` sampled on this VM. Transient allocations
    /// reclaimed between snapshots are invisible.
    pub peak_bytes: usize,
    pub max_heap_bytes: usize,
    /// Includes the primary realm and detached realms still held by script.
    pub realm_count: usize,
    pub realm_limit: usize,
}

/// Read-only access to the VM's current counters and policy.
#[derive(Clone, Copy)]
pub struct VmBudget<'a>(&'a Vm);

impl<'a> From<&'a Vm> for VmBudget<'a> {
    fn from(vm: &'a Vm) -> Self { Self(vm) }
}

impl Vm {
    pub fn vm_budget(&self) -> VmBudget<'_> { self.into() }
}

impl crate::JsRuntime {
    pub fn vm_budget(&self) -> VmBudget<'_> { self.vm.vm_budget() }
}

impl VmBudget<'_> {
    pub fn execution_state(&self) -> ExecutionState {
        let vm = self.0;
        ExecutionState {
            fuel_limit: vm.budget.ops_remaining,
            fuel_remaining: vm.fuel,
            max_run_time: vm.budget.max_run_time,
            deadline: vm.run_deadline,
            interrupt_requested: vm.wait_cancel.as_ref().is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)),
            interrupt_reason: vm.budget_limit.filter(|&limit| limit != BudgetLimit::Heap),
        }
    }

    /// O(1). Occupied slots already contribute to the heap charge.
    pub fn memory_usage(&self) -> JsMemoryUsage {
        fn vacant<T>(arena: &crate::paged_arena::PagedArena<T>) -> usize {
            (arena.resident_slots() - arena.live_count()) * std::mem::size_of::<Option<T>>()
        }
        fn spare<T>(slots: &Vec<T>, live: usize) -> usize {
            (slots.capacity() - live) * std::mem::size_of::<T>()
        }

        let vm = self.0;
        let heap = &vm.heap;
        let live_bytes = heap.total_allocated_bytes();
        let functions = heap.funcs.len() - heap.free_funcs.len();
        let reserved_bytes = live_bytes
            .saturating_add(vacant(&heap.objects))
            .saturating_add(vacant(&heap.strings))
            .saturating_add(vacant(&heap.ropes))
            .saturating_add(vacant(&heap.arrays))
            .saturating_add(vacant(&heap.closures))
            .saturating_add(spare(&heap.bigints, heap.bigints.len() - heap.free_bigints.len()))
            .saturating_add(spare(&heap.upvalues, heap.upvalues.len() - heap.free_upvalues.len()))
            .saturating_add(spare(&heap.accessors, heap.accessors.len() - heap.free_accessors.len()))
            .saturating_add(spare(&heap.funcs, functions))
            .saturating_add(spare(&heap.ic_tables, functions));
        let peak_bytes = vm.realm_slots.peak_heap_bytes.get().max(live_bytes);
        vm.realm_slots.peak_heap_bytes.set(peak_bytes);
        JsMemoryUsage {
            live_bytes, reserved_bytes, peak_bytes,
            max_heap_bytes: vm.budget.max_heap_bytes,
            realm_count: vm.realm_count(),
            realm_limit: vm.realm_limit(),
        }
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::{JsException, JsRuntime};
    use std::sync::{atomic::AtomicBool, Arc};
    use std::time::Duration;

    #[test]
    fn memory_samples_follow_allocation_and_collection_without_spending_fuel() {
        let mut rt = JsRuntime::new();
        rt.collect_garbage(None);
        let entry = rt.vm_budget().execution_state();
        let base = rt.vm_budget().memory_usage();
        assert_eq!(base.realm_count, 1);
        assert_eq!(base.max_heap_bytes, rt.budget().max_heap_bytes);
        assert!(base.reserved_bytes >= rt.heap_stats().paged_bytes);

        let bytes = 64 * 1024;
        rt.vm.new_array_buffer(vec![0; bytes]);
        let held = rt.vm_budget().memory_usage();
        assert_eq!(held.live_bytes, rt.heap_stats().allocated_bytes);
        assert!(held.live_bytes >= base.live_bytes + bytes);
        assert!(held.reserved_bytes >= base.reserved_bytes + bytes);
        assert_eq!(held.peak_bytes, held.live_bytes);

        rt.collect_garbage(None);
        let swept = rt.vm_budget().memory_usage();
        assert!(swept.live_bytes <= held.live_bytes - bytes);
        assert_eq!(swept.peak_bytes, held.live_bytes);
        assert_eq!(rt.vm_budget().execution_state(), entry);

        rt.vm.set_realm_limit(Some(2));
        let (realm, _) = rt.vm.create_realm_id();
        let full = rt.vm_budget().memory_usage();
        assert_eq!((full.realm_count, full.realm_limit), (2, 2));
        assert!(rt.drop_realm(realm));
        assert_eq!(rt.vm_budget().memory_usage().realm_count, 2);
        rt.collect_garbage(None);
        assert_eq!(rt.vm_budget().memory_usage().realm_count, 1);
    }

    #[test]
    fn fuel_deadline_and_host_stop_are_distinct_from_heap_failure() {
        let mut rt = JsRuntime::with_budget(JsBudget {
            ops_remaining: crate::vm::SAFEPOINT_POLL_MASK + 1, max_run_time: Some(Duration::ZERO), ..JsBudget::default()
        });
        let before = rt.vm_budget().memory_usage();
        rt.vm.charge_fuel(17).unwrap();
        let state = rt.vm_budget().execution_state();
        assert_eq!(state.fuel_remaining, state.fuel_limit - 17);
        assert_eq!(rt.vm.charge_fuel(state.fuel_limit), Err(JsException::BudgetExceeded));
        assert_eq!(rt.vm_budget().execution_state().interrupt_reason, Some(BudgetLimit::Operations));
        assert_eq!(rt.vm_budget().memory_usage(), before);

        let poll = |rt: &mut JsRuntime| rt.with_context(None, |cx| cx.safepoint());
        assert_eq!(poll(&mut rt), Err(JsException::BudgetExceeded));
        let timed = rt.vm_budget().execution_state();
        assert_eq!(timed.max_run_time, Some(Duration::ZERO));
        assert!(timed.deadline.is_some());
        assert_eq!(timed.interrupt_reason, Some(BudgetLimit::RunTime));
        rt.set_budget(JsBudget { max_run_time: None, ..rt.budget() });
        rt.set_abort_flag(Some(Arc::new(AtomicBool::new(true))));
        assert!(rt.vm_budget().execution_state().interrupt_requested);
        assert_eq!(poll(&mut rt), Err(JsException::BudgetExceeded));
        let stopped = rt.vm_budget().execution_state();
        assert_eq!(stopped.deadline, None);
        assert_eq!(stopped.interrupt_reason, Some(BudgetLimit::Stopped));

        rt.set_abort_flag(None);
        assert_eq!(rt.vm.check_alloc(usize::MAX), Err(JsException::BudgetExceeded));
        assert_eq!(rt.last_budget_limit(), Some(BudgetLimit::Heap));
        assert_eq!(rt.vm_budget().execution_state().interrupt_reason, None);
    }
}
