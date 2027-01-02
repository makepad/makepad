//! AST to register bytecode.
//!
//! The compiler emits stack-shaped operations that `emit` lowers to
//! register instructions as they arrive. Statements leave the operand stack
//! as they found it; loop state, `switch` discriminants and pending
//! exceptions live in hidden local slots. That keeps `break`, `continue` and
//! `return` simple: they leave protected regions, run the `finally` blocks
//! they cross and jump.

use crate::ast::*;
use crate::atom::{Atom, AtomTable};
use crate::bytecode::{
    ColdFuncMeta, DirectEvalSite, DynamicVar, FnSourceRef, FuncKind, FunctionBytecode, GlobalDecl, RareFuncMeta,
};
use crate::gc::GcHeap;
use crate::scope::{declared_function, lexical_decls, BindingKind, Resolved, ScopeChain};
use crate::token::ParseError;
use crate::value::{FuncId, StrId};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

type CResult<T> = Result<T, ParseError>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Exit {
    Return,
    Jump { target: usize, is_continue: bool },
}

enum Control {
    /// A loop, `switch` or labelled block that `break` (and, for a loop,
    /// `continue`) can leave.
    Breakable {
        labels: Vec<Atom>,
        is_loop: bool,
        plain_break: bool,
        breaks: Vec<usize>,
        continues: Vec<usize>,
        scope_depth: usize,
    },
    /// A protected region with a `catch` handler.
    Try,
    Iterator {
        slot: u16,
        loop_control: usize,
        awaiting: bool,
    },
    /// A protected region whose `finally` block every exit runs.
    Finally {
        kind: u16,
        value: u16,
        entries: Vec<usize>,
        exits: Vec<Exit>,
    },
    /// Inside a `finally` body while tracking script completion values: a
    /// `break`/`continue` leaving the `finally` replaces the outer completion
    /// with the finalizer's own completion (`UpdateEmpty(F, undefined)`).
    FinallyBody {
        outer_comp: u16,
        fin_comp: u16,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum CompileMode<'a> {
    Script,
    DynamicFunction(Option<crate::module::ModuleId>, usize),
    IndirectEval(Option<crate::module::ModuleId>),
    DirectEval(&'a DirectEvalSite),
    Module(crate::module::ModuleId, &'a [(Atom, BindingKind)]),
    /// The deferred compile of one function (`lazy.rs`): its root is the
    /// function itself, never script or module code.
    Lazy(Option<crate::module::ModuleId>),
}

struct FnState {
    template_sites: Vec<(Vec<Option<StrId>>, Vec<StrId>)>,
    eval_sites: Vec<DirectEvalSite>,
    dynamic_vars: Vec<DynamicVar>,
    in_function: bool,
    class_initializer: bool,
    strict: bool,
    is_arrow: bool,
    this_slot: Option<u16>,
    /// The local of an `arguments` object that is made only when a forwarding call needs it.
    lazy_arguments: Option<u16>,
    is_derived_ctor: bool,
    async_generator: bool,
    is_generator: bool,
    is_async: bool,
    allow_super_call: bool,
    /// The register code being built, its operand stack and tables.
    em: Emitter,
    ic_atoms: Vec<Atom>,
    children: Vec<FuncId>,
    /// `(IR index, line)` where each source line starts.
    line_table: Vec<(u32, u32)>,
    /// Rendered callee names for code without a shared source span.
    callee_pool: String,
    /// Only a function that already keeps a re-readable source span alive
    /// can use it for diagnostics without pinning extra source text.
    has_callee_source: bool,
    line: u32,
    control: Vec<Control>,
    /// The slot holding a script's completion value.
    completion: Option<u16>,
    /// Scope depth of the function's body (top-level) scope.
    body_scope_depth: usize,
    /// Block-level function declarations Annex B.3.3 also copies to a
    /// function-scoped `var` when evaluated.
    annex_b_fns: HashSet<u32>,
    /// IR ranges `[lo, hi)` that execute in strict mode inside a sloppy
    /// enclosing function (e.g. class heritage and computed keys).
    strict_ranges: Vec<(u32, u32)>,
    /// The resource-list slots of the `using` regions being compiled,
    /// innermost last.
    using: Vec<u16>,
    /// Direct eval and `with` can capture additional bindings, including
    /// unnamed environments, and can write through parameter bindings.
    dynamic: bool,
}

pub struct Compiler<'a> {
    module_id: Option<crate::module::ModuleId>,
    module_hoisted_fns: Vec<(u16, FuncId)>,
    mode: CompileMode<'a>,
    root_script: bool,
    ast: &'a Ast,
    atoms: &'a AtomTable,
    heap: &'a mut GcHeap,
    chain: ScopeChain,
    fns: Vec<FnState>,
    source_name: StrId,
    /// The heap string of each `Ast::sources` entry, made on first use.
    source_ids: Vec<Option<StrId>>,
    labels: Vec<Atom>,
    /// The stub this compile is the deferred compile of.
    lazy_root: Option<lazy::LazyRoot<'a>>,
}

/// Compiles a parsed script to bytecode; the result is its top-level code.
pub fn compile_script(
    ast: &Ast,
    root: FuncNodeId,
    atoms: &AtomTable,
    heap: &mut GcHeap,
    source_name: StrId,
) -> CResult<FuncId> {
    compile(ast, root, atoms, heap, source_name, CompileMode::Script)
}

pub(crate) fn compile(
    ast: &Ast,
    root: FuncNodeId,
    atoms: &AtomTable,
    heap: &mut GcHeap,
    source_name: StrId,
    mode: CompileMode<'_>,
) -> CResult<FuncId> {
    compile_body(ast, root, atoms, heap, source_name, mode).map(|(body, _)| body)
}

fn compile_body(
    ast: &Ast, root: FuncNodeId, atoms: &AtomTable, heap: &mut GcHeap,
    source_name: StrId, mode: CompileMode<'_>,
) -> CResult<(FuncId, Vec<(u16, FuncId)>)> {
    heap.parse_stats.peak_ast_nodes = heap.parse_stats.peak_ast_nodes.max(ast.peak_nodes());
    let mut c = Compiler {
        module_id: match mode {
            CompileMode::DirectEval(site) => site.module_id,
            CompileMode::IndirectEval(id) | CompileMode::DynamicFunction(id, _) => id,
            CompileMode::Module(id, _) => Some(id),
            CompileMode::Lazy(id) => id,
            CompileMode::Script => None,
        },
        module_hoisted_fns: Vec::new(),
        ast,
        atoms,
        mode,
        root_script: ast.func(root).kind == FuncKind::Script,
        chain: ScopeChain::default(),
        fns: Vec::new(),
        source_name,
        source_ids: vec![None; ast.sources.len()],
        labels: Vec::new(),
        lazy_root: None,
        heap,
    };
    Ok((c.function(root, None, false)?, c.module_hoisted_fns))
}

impl<'a> Compiler<'a> {
    fn f(&mut self) -> &mut FnState {
        self.fns.last_mut().expect("function state")
    }

    fn err<T>(&mut self, message: impl Into<String>) -> CResult<T> {
        let line = self.f().line;
        Err(ParseError { message: message.into(), line })
    }

    /// Lowers `op`; returns the index of its jump (for `patch`) or of its
    /// last instruction.
    fn emit(&mut self, op: VOp) -> usize {
        let Compiler { fns, chain, .. } = self;
        let f = fns.last_mut().expect("function state");
        let dynamic = f.dynamic;
        f.em.lower(op, &|slot| chain.slot_shared(slot, dynamic))
    }

    fn save_local(&mut self, slot: u16) {
        self.emit(VOp::SetLocal(slot));
        self.emit(VOp::Pop);
    }

    fn save_temp(&mut self) -> CResult<u16> {
        let slot = self.temp()?;
        self.save_local(slot);
        Ok(slot)
    }

    /// Pushes a closure of the compiled function `func`.
    fn make_closure(&mut self, func: FuncId) {
        let f = self.f();
        f.children.push(func);
        let child = f.children.len() as u32 - 1;
        self.emit(VOp::MakeClosure(child));
    }

    /// A loop back-edge to `target`.
    fn jump_back(&mut self, target: u32) {
        self.f().em.jump_back(target);
    }

    /// Opens a protected region.
    fn try_begin(&mut self, handler: Handler) -> usize {
        self.f().em.try_begin(handler)
    }

    /// Ends the innermost protected region.
    fn try_end(&mut self) {
        self.f().em.try_end();
    }

    /// An exit leaves the innermost region that is still open.
    fn try_leave(&mut self) {
        self.f().em.try_leave();
    }

    /// The handler of `region` starts here.
    fn handler_here(&mut self, region: usize) {
        self.f().em.handler_here(region);
    }

    /// The IR position, without starting a label.
    fn ir_len(&mut self) -> u32 {
        self.f().em.ir.len() as u32
    }

    fn alloc_ic(&mut self, atom: Atom) -> Option<u16> {
        let f = self.f();
        let idx = u16::try_from(f.ic_atoms.len()).ok()?;
        f.ic_atoms.push(atom);
        Some(idx)
    }

    fn emit_get_prop(&mut self, atom: Atom) -> usize {
        let op = self.alloc_ic(atom).map_or(VOp::GetProp(atom), VOp::GetPropIC);
        self.emit(op)
    }

    fn set_prop_op(&mut self, atom: Atom) -> VOp {
        self.alloc_ic(atom).map_or(VOp::SetProp(atom), VOp::SetPropIC)
    }

    fn emit_set_prop(&mut self, atom: Atom) -> usize {
        let op = self.set_prop_op(atom);
        self.emit(op)
    }

    fn emit_get_method(&mut self, atom: Atom) -> usize {
        match self.alloc_ic(atom) {
            Some(ic) => self.emit(VOp::GetMethodIC(ic)),
            None => {
                self.emit(VOp::Dup);
                self.emit(VOp::GetProp(atom));
                self.emit(VOp::Swap)
            }
        }
    }

    fn emit_get_global(&mut self, atom: Atom) -> usize {
        let op = self.alloc_ic(atom).map_or(VOp::GetGlobal(atom), VOp::GetGlobalIC);
        self.emit(op)
    }

    fn emit_set_global(&mut self, atom: Atom) -> usize {
        let op = self.alloc_ic(atom).map_or(VOp::SetGlobal(atom), VOp::SetGlobalIC);
        self.emit(op)
    }

    /// An own enumerable, writable, configurable data property of a literal.
    fn emit_define_prop(&mut self, atom: Atom) -> usize {
        let op = self.alloc_ic(atom).map_or(VOp::DefineProp(atom), VOp::DefinePropIC);
        self.emit(op)
    }

    /// A label: the next instruction, which jumps may target.
    fn here(&mut self) -> u32 {
        self.f().em.label()
    }

    /// Points the jump at `at` to the next instruction.
    fn patch(&mut self, at: usize) {
        let target = self.f().em.land(at);
        self.f().em.set_jump(at, target);
    }

    fn patch_all(&mut self, jumps: Vec<usize>) {
        for at in jumps {
            self.patch(at);
        }
    }

    fn set_line(&mut self, line: u32) {
        let f = self.f();
        if f.line != line {
            f.line = line;
            f.line_table.push((f.em.ir.len() as u32, line));
        }
    }

    fn is_script(&self) -> bool {
        self.root_script && self.fns.len() == 1
    }

    /// At the top level of the script, where declarations are globals.
    fn is_script_top(&self) -> bool {
        self.is_script() && matches!(self.mode, CompileMode::Script) && self.chain.scope_depth() == 1
    }

    fn is_module_top(&self) -> bool {
        matches!(self.mode, CompileMode::Module(..)) && self.fns.len() == 1 && self.chain.scope_depth() == 1
    }

    fn str_const(&mut self, s: &Rc<str>) -> u32 {
        if let Some(&i) = self.f().em.str_consts.get(s) {
            return i;
        }
        let id = self.heap.alloc_string(s.clone());
        let em = &mut self.f().em;
        em.consts.push(crate::value::JsValue::from_str_id(id));
        let i = em.consts.len() as u32 - 1;
        em.str_consts.insert(s.clone(), i);
        i
    }

    fn declare(&mut self, name: Atom, kind: BindingKind) -> CResult<u16> {
        match self.chain.declare(name, kind) {
            Some(slot) => Ok(slot),
            None => self.err("Too many local variables in one function"),
        }
    }

    fn temp(&mut self) -> CResult<u16> {
        match self.chain.alloc_temp() {
            Some(slot) => Ok(slot),
            None => self.err("Too many local variables in one function"),
        }
    }

    fn push_scope(&mut self) {
        self.chain.push_scope(false);
    }

    /// Leaves a block scope; captured locals move off the stack.
    fn pop_scope(&mut self) {
        let scope = self.chain.pop_scope();
        if scope.locals.iter().any(|l| l.captured) {
            self.emit(VOp::CloseUpvalue(scope.first_slot));
        }
    }

    // ---- functions ----

    /// The `var` of `name` at the top of a script or an `eval`; `function`
    /// when a function declaration makes it.
    fn declare_script_var(&mut self, name: Atom, function: bool) -> CResult<()> {
        if matches!(self.mode, CompileMode::Script) {
            self.f().em.declare(GlobalDecl::Var { name, function });
        } else if self.f().strict {
            if self.chain.declared_here(name).is_none() {
                self.declare(name, BindingKind::Var)?;
            }
        } else {
            if let CompileMode::DirectEval(site) = self.mode {
                if let Some(b) = site
                    .bindings
                    .iter()
                    .find(|b| b.name == name && site.envs[..b.env_depth as usize].iter().all(|e| e.is_with))
                {
                    if !b.kind.is_lexical() {
                        return Ok(());
                    }
                }
                if site.has_own_eval_env {
                    self.emit(VOp::DeclareEvalVar(name));
                    return Ok(());
                }
            }
            self.f().em.declare(GlobalDecl::EvalVar { name, function });
        }
        Ok(())
    }

    /// Annex B.3.3.2/.3: the `var` of a block-level function. False when an
    /// enclosing lexical binding has the name: the function is then not
    /// hoisted at all, and that is no error.
    fn declare_annex_b_var(&mut self, name: Atom) -> CResult<bool> {
        match self.mode {
            CompileMode::Script => {
                self.f().em.declare(GlobalDecl::AnnexB { name });
                return Ok(true);
            }
            CompileMode::DirectEval(site)
                if site.bindings.iter().any(|b| {
                    b.name == name
                        && site.envs[..b.env_depth as usize].iter().all(|e| e.is_with)
                        && b.kind.is_lexical()
                        && !b.is_simple_catch
                }) =>
            {
                return Ok(false);
            }
            _ => {}
        }
        self.declare_script_var(name, false)?;
        Ok(true)
    }

    /// The shared text and span `Function.prototype.toString` reads.
    /// The heap string of `Ast::sources[i]`, made on first use; it shares
    /// the parse's text.
    fn source_text_id(&mut self, i: usize) -> Option<StrId> {
        if let Some(text) = self.source_ids.get(i).copied().flatten() {
            return Some(text);
        }
        let text = self.heap.alloc_string(self.ast.sources.get(i)?.clone());
        self.source_ids[i] = Some(text);
        Some(text)
    }

    fn fn_source(&mut self, id: FuncNodeId) -> Option<FnSourceRef> {
        match self.ast.func_source(id)? {
            FnSource::Span { source, start, end } => {
                let text = self.source_text_id(source as usize)?;
                Some(FnSourceRef { text, start, end })
            }
            FnSource::Text(s) => {
                let end = s.len() as u32;
                Some(FnSourceRef { text: self.heap.alloc_string(s), start: 0, end })
            }
        }
    }

    /// Pushes a new closure of function node `id`.
    fn closure(&mut self, id: FuncNodeId, name_hint: Option<Atom>) -> CResult<()> {
        let node = self.ast.func(id);
        let self_binding = node.kind == FuncKind::Normal && node.name.is_some();
        let func = self.function(id, name_hint, self_binding)?;
        self.make_closure(func);
        Ok(())
    }

    /// Declares what a statement list hoists to the top of its block:
    /// lexical names enter their dead zone, function declarations are
    /// created.
    fn hoist(&mut self, stmts: &[StmtId]) -> CResult<()> {
        self.hoist_decls(stmts, lexical_decls(self.ast, stmts))
    }

    fn hoist_decls(&mut self, stmts: &[StmtId], decls: Vec<(Atom, BindingKind)>) -> CResult<()> {
        let ast = self.ast;
        if self.is_module_top() {
            for &s in stmts {
                if let Stmt::FuncDecl(f) = ast.stmt(s) {
                    let (slot_name, hint) = match ast.func(*f).name {
                        Some(n) => (n, None), None => (Atom::STAR_DEFAULT, Some(Atom::DEFAULT)),
                    };
                    let func = self.function(*f, hint, false)?;
                    self.f().children.push(func);
                    let Resolved::Upvalue { index, .. } = self.resolve_static(slot_name)? else {
                        return self.err("Missing module function binding");
                    };
                    self.module_hoisted_fns.push((index, func));
                }
            }
            return Ok(());
        }
        let global = self.is_script_top();
        for (name, kind) in decls {
            if self.is_script() && self.chain.scope_depth() == 1 && !global && kind == BindingKind::Function {
                self.declare_script_var(name, true)?;
                continue;
            }
            if global {
                self.f().em.declare(match kind {
                    BindingKind::Function => GlobalDecl::Var { name, function: true },
                    _ => GlobalDecl::Lexical { name, is_const: kind == BindingKind::Const },
                });
                continue;
            }
            if self.chain.declared_here(name).is_none() {
                let slot = self.declare(name, kind)?;
                if kind.is_lexical() {
                    self.emit(VOp::PushHole);
                    self.save_local(slot);
                }
            }
        }
        for &s in stmts {
            if let Some(f) = declared_function(ast, s) {
                let Some(name) = ast.func(f).name else { continue };
                let func = self.function(f, None, false)?;
                self.make_closure(func);
                self.store_ident(name)?;
                self.emit(VOp::Pop);
            }
        }
        Ok(())
    }

    // ---- names ----

    fn upvalue_error(&mut self) -> ParseError {
        ParseError { message: "Too many upvalues in one function".into(), line: self.f().line }
    }

    fn resolve(&mut self, name: Atom) -> CResult<Resolved> {
        let binding = self.chain.resolve(name).map_err(|_| self.upvalue_error())?;
        if matches!(binding, Resolved::Global) {
            self.check_global(name)?;
        }
        Ok(binding)
    }

    fn resolve_static(&mut self, name: Atom) -> CResult<Resolved> {
        let binding = self.chain.resolve_static(name).map_err(|_| self.upvalue_error())?;
        if matches!(binding, Resolved::Global) {
            self.check_global(name)?;
        }
        Ok(binding)
    }

    fn dynamic_index(&mut self, var: DynamicVar) -> CResult<u16> {
        let i = self.f().dynamic_vars.len();
        if i > u16::MAX as usize {
            return self.err("Too many dynamic variable references");
        }
        self.f().dynamic_vars.push(var);
        Ok(i as u16)
    }

    fn load_ident(&mut self, name: Atom) -> CResult<()> {
        match self.resolve(name)? {
            Resolved::Local { slot, check_tdz: true, .. } => self.emit(VOp::GetLocalCheckTdz(slot)),
            Resolved::Local { slot, .. } => self.emit(VOp::GetLocal(slot)),
            Resolved::Upvalue { index, .. } => self.emit(VOp::GetUpvalue(index)),
            Resolved::Dynamic(var) => {
                let i = self.dynamic_index(var)?;
                self.emit(VOp::GetDynamic(i))
            }
            Resolved::Global if name == Atom::UNDEFINED => self.emit(VOp::PushUndefined),
            Resolved::Global => self.emit_get_global(name),
        };
        Ok(())
    }

    /// Assigns the top of the stack to `name`, leaving the value there.
    fn store_ident(&mut self, name: Atom) -> CResult<()> {
        match self.resolve(name)? {
            Resolved::Local { kind: BindingKind::Const, .. } | Resolved::Upvalue { kind: BindingKind::Const, .. } => {
                self.emit(VOp::ThrowConstAssign(name));
            }
            Resolved::Local { kind: BindingKind::FuncName, .. }
            | Resolved::Upvalue { kind: BindingKind::FuncName, .. } => {
                // A function expression's own name is immutable: strict code
                // throws, sloppy code ignores the write.
                if self.f().strict {
                    self.emit(VOp::ThrowConstAssign(name));
                }
            }
            Resolved::Local { slot, check_tdz: true, .. } => {
                self.emit(VOp::SetLocalCheckTdz(slot));
            }
            Resolved::Local { slot, .. } => {
                self.emit(VOp::SetLocal(slot));
            }
            Resolved::Upvalue { index, .. } => {
                self.emit(VOp::SetUpvalue(index));
            }
            Resolved::Dynamic(var) => {
                let i = self.dynamic_index(var)?;
                self.emit(VOp::SetDynamic(i));
            }
            Resolved::Global => {
                self.emit_set_global(name);
            }
        }
        Ok(())
    }

    /// UpdateEmpty: a statement that can complete empty first sets a
    /// script's completion value to `undefined`.
    fn reset_completion(&mut self) {
        if let (true, Some(slot)) = (self.is_script(), self.f().completion) {
            self.emit(VOp::PushUndefined);
            self.save_local(slot);
        }
    }

    /// Initialises the declared binding `name` from the top of the stack and
    /// pops it.
    fn init_binding(&mut self, name: Atom, kind: VarKind) -> CResult<()> {
        if kind == VarKind::Var {
            self.store_ident(name)?;
        } else if self.is_script_top() {
            self.emit(VOp::InitGlobal(name));
        } else {
            match self.resolve(name)? {
                Resolved::Local { slot, .. } => {
                    self.emit(VOp::SetLocal(slot));
                    self.chain.mark_initialized(name);
                }
                Resolved::Global if self.is_script() && matches!(self.mode, CompileMode::Script) => {
                    self.emit(VOp::InitGlobal(name));
                }
                Resolved::Upvalue { index, .. } if matches!(self.mode, CompileMode::Module(..)) && self.fns.len() == 1 => {
                    self.emit(VOp::InitUpvalue(index));
                }
                _ => return self.err("Internal error: lexical binding is not a local"),
            }
        }
        self.emit(VOp::Pop);
        Ok(())
    }
}

mod assign;
mod class;
mod diag;
mod emit;
pub(crate) use emit::SharedNames;
use emit::{Emitter, Handler, VOp};
mod expr;
mod module;
pub(crate) use module::compile_module;
mod function;
mod lazy;
pub(crate) use lazy::compile_lazy;
mod pattern;
mod stmt;
mod using;
