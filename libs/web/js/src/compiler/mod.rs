//! AST to stack bytecode.
//!
//! Statements leave the operand stack as they found it; loop state, `switch`
//! discriminants and pending exceptions live in hidden local slots. That
//! keeps `break`, `continue` and `return` simple: they pop handlers, run the
//! `finally` blocks they cross and jump.

use crate::ast::*;
use crate::atom::{Atom, AtomTable};
use crate::bytecode::{ColdFuncMeta, ConstEntry, DirectEvalSite, DynamicVar, FnSourceRef, FuncKind, FunctionBytecode, Op, RareFuncMeta};
use crate::gc::GcHeap;
use crate::scope::{declared_function, lexical_decls, BindingKind, Resolved, ScopeChain};
use crate::shape::PropFlags;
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
    DynamicFunction(Option<crate::module::ModuleId>),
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
    is_derived_ctor: bool,
    async_generator: bool,
    is_generator: bool,
    binding_params: bool,
    is_async: bool,
    allow_super_call: bool,
    ops: Vec<Op>,
    ic_atoms: Vec<Atom>,
    consts: Vec<ConstEntry>,
    str_consts: HashMap<Rc<str>, u32>,
    children: Vec<FuncId>,
    line_table: Vec<(u32, u32)>,
    /// `(pc, start, end)` of each named call's callee (`ColdFuncMeta::callee_spans`).
    callees: Vec<(u32, u32, u32)>,
    /// Callee names their source text does not spell as the error does.
    callee_pool: String,
    /// The `Ast::sources` entry the source callee spans index, once one does.
    callee_source: Option<u8>,
    /// True only when this function already keeps a `FnSource::Span` alive
    /// (`source: Some(..)`), so `callee_src` never pins an entire module text.
    has_source_span: bool,
    line: u32,
    control: Vec<Control>,
    /// The slot holding a script's completion value.
    completion: Option<u16>,
    /// Scope depth of the function's body (top-level) scope.
    body_scope_depth: usize,
    /// Block-level function declarations Annex B.3.3 also copies to a
    /// function-scoped `var` when evaluated.
    annex_b_fns: HashSet<u32>,
    /// Bytecode PC ranges `[lo, hi)` that execute in strict mode inside a
    /// sloppy enclosing function (e.g. class heritage and computed keys).
    strict_ranges: Vec<(u32, u32)>,
    /// The resource-list slots of the `using` regions being compiled,
    /// innermost last.
    using: Vec<u16>,
    /// This function or one inside it binds names dynamically (`with`, an
    /// eval variable environment, direct `eval`): no stub (`lazy.rs`).
    dynamic: bool,
    /// What a deferred compile of this function needs about each function
    /// it has compiled so far, in order.
    kids: Vec<lazy::KidInfo>,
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
    /// Inner functions that qualify are kept as stubs (`lazy.rs`).
    strip: bool,
    /// The stub this compile is the deferred compile of.
    lazy_root: Option<lazy::LazyRoot<'a>>,
    /// The compiled body of `lazy_root`.
    lazy_out: Option<FunctionBytecode>,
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
    let mut c = Compiler {
        module_id: match mode {
            CompileMode::DirectEval(site) => site.module_id,
            CompileMode::IndirectEval(id) | CompileMode::DynamicFunction(id) => id,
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
        strip: heap.lazy_functions && !matches!(mode, CompileMode::DirectEval(_)),
        lazy_root: None,
        lazy_out: None,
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

    fn emit(&mut self, op: Op) -> usize {
        let f = self.f();
        f.ops.push(op);
        f.ops.len() - 1
    }

    fn alloc_ic(&mut self, atom: Atom) -> Option<u16> {
        let f = self.f();
        let idx = u16::try_from(f.ic_atoms.len()).ok()?;
        f.ic_atoms.push(atom);
        Some(idx)
    }

    fn emit_get_prop(&mut self, atom: Atom) -> usize {
        let op = self.alloc_ic(atom).map_or(Op::GetProp(atom), Op::GetPropIC);
        self.emit(op)
    }

    fn emit_set_prop(&mut self, atom: Atom) -> usize {
        let op = self.alloc_ic(atom).map_or(Op::SetProp(atom), Op::SetPropIC);
        self.emit(op)
    }

    fn emit_get_method(&mut self, atom: Atom) -> usize {
        match self.alloc_ic(atom) {
            Some(ic) => self.emit(Op::GetMethodIC(ic)),
            None => {
                self.emit(Op::Dup);
                self.emit(Op::GetProp(atom));
                self.emit(Op::Swap)
            }
        }
    }

    fn emit_get_global(&mut self, atom: Atom) -> usize {
        let op = self.alloc_ic(atom).map_or(Op::GetGlobal(atom), Op::GetGlobalIC);
        self.emit(op)
    }

    fn emit_set_global(&mut self, atom: Atom) -> usize {
        let op = self.alloc_ic(atom).map_or(Op::SetGlobal(atom), Op::SetGlobalIC);
        self.emit(op)
    }

    fn emit_define_prop(&mut self, atom: Atom, flags: u8) -> usize {
        let op = self.alloc_ic(atom).map_or(Op::DefineProp(atom, flags), |ic| Op::DefinePropIC(ic, flags));
        self.emit(op)
    }

    fn here(&mut self) -> u32 {
        self.f().ops.len() as u32
    }

    /// Points the jump (or handler) at `at` to the next instruction.
    fn patch(&mut self, at: usize) {
        let target = self.here();
        let f = self.f();
        f.ops[at] = match f.ops[at] {
            Op::Jump(_) => Op::Jump(target),
            Op::JumpIfNotUndefined(_) => Op::JumpIfNotUndefined(target),
            Op::JumpIfNullish(_) => Op::JumpIfNullish(target),
            Op::JumpIfNotNullish(_) => Op::JumpIfNotNullish(target),
            Op::JumpIfFalse(_) => Op::JumpIfFalse(target),
            Op::JumpIfTrue(_) => Op::JumpIfTrue(target),
            Op::PushCatch(_) => Op::PushCatch(target),
            Op::PushFinally(_) => Op::PushFinally(target),
            Op::ForInNext(_) => Op::ForInNext(target),
            other => other,
        };
    }

    fn set_line(&mut self, line: u32) {
        let f = self.f();
        if f.line != line {
            f.line = line;
            f.line_table.push((f.ops.len() as u32, line));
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
        if let Some(&i) = self.f().str_consts.get(s) {
            return i;
        }
        let id = self.heap.alloc_string(s.clone());
        let f = self.f();
        f.consts.push(ConstEntry::Str(id));
        let i = f.consts.len() as u32 - 1;
        f.str_consts.insert(s.clone(), i);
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
            self.emit(Op::CloseUpvalue(scope.first_slot));
        }
    }

    // ---- functions ----

    /// The `var` of `name` at the top of a script or an `eval`; `function`
    /// when a function declaration makes it.
    fn declare_script_var(&mut self, name: Atom, function: bool) -> CResult<()> {
        if matches!(self.mode, CompileMode::Script) {
            self.emit(Op::DeclareGlobalVar(name, function));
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
                    if b.kind.is_lexical() {
                        if !b.is_simple_catch {
                            return self.err(format!("Identifier '{}' has already been declared", self.atoms.to_rc(name)));
                        }
                    } else {
                        return Ok(());
                    }
                }
                if site.has_own_eval_env {
                    self.emit(Op::DeclareEvalVar(name));
                    return Ok(());
                }
            }
            self.emit(Op::DeclareEvalGlobalVar(name, function));
        }
        Ok(())
    }

    /// Annex B.3.3.2/.3: the `var` of a block-level function. False when an
    /// enclosing lexical binding has the name: the function is then not
    /// hoisted at all, and that is no error.
    fn declare_annex_b_var(&mut self, name: Atom) -> CResult<bool> {
        match self.mode {
            CompileMode::Script => {
                self.emit(Op::DeclareGlobalAnnexB(name));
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
        self.f().children.push(func);
        self.emit(Op::MakeClosure(func));
        Ok(())
    }

    /// Declares what a statement list hoists to the top of its block:
    /// lexical names enter their dead zone, function declarations are
    /// created.
    fn hoist(&mut self, stmts: &[StmtId]) -> CResult<()> {
        let ast = self.ast;
        if self.is_module_top() {
            for &s in stmts {
                if let Stmt::FuncDecl(f) = ast.stmt(s) {
                    let (slot_name, hint) = match ast.func(*f).name {
                        Some(n) => (n, None), None => (Atom::STAR_DEFAULT, Some(Atom::DEFAULT)),
                    };
                    let func = self.function(*f, hint, false)?;
                    self.f().children.push(func);
                    let Resolved::Upvalue { index, .. } = self.chain.resolve_static(slot_name) else {
                        return self.err("Missing module function binding");
                    };
                    self.module_hoisted_fns.push((index, func));
                }
            }
            return Ok(());
        }
        let decls = lexical_decls(ast, stmts);
        let global = self.is_script_top();
        let is_block = self.chain.scope_depth() > self.f().body_scope_depth;
        // Block-level async and generator functions are never Annex B duplicates.
        let special: Vec<Atom> = stmts
            .iter()
            .filter_map(|&s| declared_function(ast, s))
            .filter(|&f| ast.func(f).is_async || ast.func(f).is_generator)
            .filter_map(|f| ast.func(f).name)
            .collect();
        for (i, &(name, kind)) in decls.iter().enumerate() {
            if self.is_script() && self.chain.scope_depth() == 1 && !global && kind == BindingKind::Function {
                if decls.iter().any(|&(n, k)| n == name && k.is_lexical()) {
                    return self.err(format!("Identifier '{}' has already been declared", self.atoms.to_rc(name)));
                }
                self.declare_script_var(name, true)?;
                continue;
            }
            if global {
                if decls[..i].iter().any(|&(n, k)| n == name && (k.is_lexical() || kind.is_lexical())) {
                    let text = format!("Identifier '{}' has already been declared", self.atoms.to_rc(name));
                    return self.err(text);
                }
                match kind {
                    BindingKind::Function => self.emit(Op::DeclareGlobalVar(name, true)),
                    _ => self.emit(Op::DeclareGlobal(name, kind == BindingKind::Const)),
                };
                continue;
            }
            match self.chain.declared_here(name) {
                Some(prev)
                    if kind.is_lexical()
                        || prev.kind.is_lexical()
                        || (is_block
                            && prev.kind == BindingKind::Function
                            && kind == BindingKind::Function
                            && (self.f().strict || special.contains(&name))) =>
                {
                    let text = format!("Identifier '{}' has already been declared", self.atoms.to_rc(name));
                    return self.err(text);
                }
                Some(_) => {}
                None => {
                    let slot = self.declare(name, kind)?;
                    if kind.is_lexical() {
                        self.emit(Op::PushHole);
                        self.emit(Op::SetLocal(slot));
                        self.emit(Op::Pop);
                    }
                }
            }
        }
        for &s in stmts {
            if let Some(f) = declared_function(ast, s) {
                let Some(name) = ast.func(f).name else { continue };
                let func = self.function(f, None, false)?;
                self.f().children.push(func);
                self.emit(Op::MakeClosure(func));
                self.store_ident(name)?;
                self.emit(Op::Pop);
            }
        }
        Ok(())
    }

    // ---- names ----

    fn dynamic_index(&mut self, var: DynamicVar) -> CResult<u16> {
        let i = self.f().dynamic_vars.len();
        if i > u16::MAX as usize {
            return self.err("Too many dynamic variable references");
        }
        self.f().dynamic_vars.push(var);
        Ok(i as u16)
    }

    fn validate_identifier(&mut self, name: Atom) -> CResult<()> {
        if self.f().class_initializer && name == Atom::ARGUMENTS {
            return self.err("arguments is unavailable in class initializers");
        }
        Ok(())
    }

    fn load_ident(&mut self, name: Atom) -> CResult<()> {
        self.validate_identifier(name)?;
        match self.chain.resolve(name) {
            Resolved::Local { slot, check_tdz: true, .. } => self.emit(Op::GetLocalCheckTdz(slot)),
            Resolved::Local { slot, .. } => self.emit(Op::GetLocal(slot)),
            Resolved::Upvalue { index, .. } => self.emit(Op::GetUpvalue(index)),
            Resolved::Dynamic(var) => {
                let i = self.dynamic_index(var)?;
                self.emit(Op::GetDynamic(i))
            }
            Resolved::Global if name == Atom::UNDEFINED => self.emit(Op::PushUndefined),
            Resolved::Global => self.emit_get_global(name),
        };
        Ok(())
    }

    /// Assigns the top of the stack to `name`, leaving the value there.
    fn store_ident(&mut self, name: Atom) -> CResult<()> {
        self.validate_identifier(name)?;
        match self.chain.resolve(name) {
            Resolved::Local { kind: BindingKind::Const, .. } | Resolved::Upvalue { kind: BindingKind::Const, .. } => {
                self.emit(Op::ThrowConstAssign(name));
            }
            Resolved::Local { kind: BindingKind::FuncName, .. }
            | Resolved::Upvalue { kind: BindingKind::FuncName, .. } => {
                // A function expression's own name is immutable: strict code
                // throws, sloppy code ignores the write.
                if self.f().strict {
                    self.emit(Op::ThrowConstAssign(name));
                }
            }
            Resolved::Local { slot, check_tdz: true, .. } => {
                self.emit(Op::SetLocalCheckTdz(slot));
            }
            Resolved::Local { slot, .. } => {
                self.emit(Op::SetLocal(slot));
            }
            Resolved::Upvalue { index, .. } => {
                self.emit(Op::SetUpvalue(index));
            }
            Resolved::Dynamic(var) => {
                let i = self.dynamic_index(var)?;
                self.emit(Op::SetDynamic(i));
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
            self.emit(Op::PushUndefined);
            self.emit(Op::SetLocal(slot));
            self.emit(Op::Pop);
        }
    }

    /// The early error of a `var` of `name` hoisting across a lexical
    /// declaration of the same name.
    fn check_var_collision(&mut self, name: Atom) -> CResult<()> {
        let depth = self.f().body_scope_depth;
        if self.chain.check_var_collision(name, depth) {
            return self.err(format!("Identifier '{}' has already been declared", self.atoms.to_rc(name)));
        }
        Ok(())
    }

    /// Initialises the declared binding `name` from the top of the stack and
    /// pops it.
    fn init_binding(&mut self, name: Atom, kind: VarKind) -> CResult<()> {
        if kind == VarKind::Var {
            self.store_ident(name)?;
        } else if self.is_script_top() {
            self.emit(Op::InitGlobal(name));
        } else {
            match self.chain.resolve(name) {
                Resolved::Local { slot, .. } => {
                    self.emit(Op::SetLocal(slot));
                    self.chain.mark_initialized(name);
                }
                Resolved::Global if self.is_script() && matches!(self.mode, CompileMode::Script) => {
                    self.emit(Op::InitGlobal(name));
                }
                Resolved::Upvalue { index, .. } if matches!(self.mode, CompileMode::Module(..)) && self.fns.len() == 1 => {
                    self.emit(Op::InitUpvalue(index));
                }
                _ => return self.err("Internal error: lexical binding is not a local"),
            }
        }
        self.emit(Op::Pop);
        Ok(())
    }
}

mod assign;
mod class;
mod diag;
mod expr;
mod module;
pub(crate) use module::compile_module;
mod function;
mod lazy;
pub(crate) use lazy::compile_lazy;
mod pattern;
mod peephole;
mod stmt;
mod using;
