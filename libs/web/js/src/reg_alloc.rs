//! Register allocation for the register bytecode: one LIFO stack of frame
//! registers for parameters, named locals, block scopes, statement and
//! expression temporaries and call windows, so none of them can collide; and
//! the alias analysis that lets an expression read a local in place.
//!
//! Registers `0..param_count` are the parameters. Above them the innermost
//! open scope's pinned locals end at `locals_top`, and temporaries sit from
//! there to `top`. A scope opened while temporaries are live (a class or loop
//! scope inside an expression) starts above them and keeps them. The frame
//! size is the high-water mark of `top`.

#![forbid(unsafe_code)]

use crate::ast::{Ast, BinOp, ChainPart, Expr, ExprId, FuncNodeId, Pattern, PropKind, UnOp};
use crate::atom::Atom;
use std::fmt;

/// The register numbers a one-word instruction can address.
pub const NARROW_REG_LIMIT: u16 = crate::reg_bytecode::NARROW_REGS as u16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegAllocError {
    /// The frame would need more than `u16::MAX` registers.
    FrameTooLarge,
    /// A local was declared above live temporaries, or a scope closed with
    /// temporaries still live.
    TempsLive,
    /// A temporary was freed out of LIFO order, or below the current scope.
    NotLifo,
    /// A scope closed out of nesting order.
    ScopeMismatch,
}

impl fmt::Display for RegAllocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FrameTooLarge => "too many registers in one function",
            Self::TempsLive => "register temporaries live across a scope boundary",
            Self::NotLifo => "register temporary freed out of order",
            Self::ScopeMismatch => "register scopes closed out of order",
        })
    }
}

impl std::error::Error for RegAllocError {}

/// Returned by `push_scope`; closes that scope in `pop_scope`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeMark {
    first: u16,
    outer_locals_top: u16,
    depth: u32,
}

#[derive(Clone, Debug)]
pub struct RegAlloc {
    param_count: u16,
    top: u16,
    locals_top: u16,
    frame_size: u16,
    scopes: Vec<ScopeMark>,
}

impl RegAlloc {
    /// A function frame whose first `param_count` registers are its parameters.
    pub fn new(param_count: u16) -> Self {
        RegAlloc { param_count, top: param_count, locals_top: param_count, frame_size: param_count, scopes: Vec::new() }
    }

    pub fn param_count(&self) -> u16 {
        self.param_count
    }

    /// The next free register.
    pub fn top(&self) -> u16 {
        self.top
    }

    /// The end of the innermost scope's pinned locals.
    pub fn locals_top(&self) -> u16 {
        self.locals_top
    }

    /// Temporaries live above the innermost scope's locals.
    pub fn live_temps(&self) -> u16 {
        self.top - self.locals_top
    }

    /// Registers the frame needs: the high-water mark.
    pub fn frame_size(&self) -> u16 {
        self.frame_size
    }

    /// Some register needs a `Wide` operand.
    pub fn uses_wide_regs(&self) -> bool {
        self.frame_size > NARROW_REG_LIMIT
    }

    pub fn is_wide(reg: u16) -> bool {
        reg >= NARROW_REG_LIMIT
    }

    pub fn scope_depth(&self) -> usize {
        self.scopes.len()
    }

    fn bump(&mut self, n: u16) -> Result<u16, RegAllocError> {
        let first = self.top;
        // `frame_size` is a `u16`, so the last usable register is `u16::MAX - 1`.
        self.top = first.checked_add(n).filter(|&t| t < u16::MAX).ok_or(RegAllocError::FrameTooLarge)?;
        self.frame_size = self.frame_size.max(self.top);
        Ok(first)
    }

    /// A named local of the innermost scope, pinned until the scope closes.
    pub fn alloc_local(&mut self) -> Result<u16, RegAllocError> {
        if self.top != self.locals_top {
            return Err(RegAllocError::TempsLive);
        }
        let reg = self.bump(1)?;
        self.locals_top = self.top;
        Ok(reg)
    }

    /// An expression or statement temporary.
    pub fn alloc_temp(&mut self) -> Result<u16, RegAllocError> {
        self.bump(1)
    }

    /// `n` consecutive temporaries (array elements, a spread window); the first is returned.
    pub fn alloc_window(&mut self, n: u16) -> Result<u16, RegAllocError> {
        self.bump(n)
    }

    /// A call window `[callee, this, a0 .. a(argc-1)]` at the top of the frame,
    /// so no live register lies at or above its base.
    pub fn call_window(&mut self, argc: u16) -> Result<u16, RegAllocError> {
        self.bump(argc.checked_add(2).ok_or(RegAllocError::FrameTooLarge)?)
    }

    /// Frees the most recent temporary.
    pub fn free_temp(&mut self, reg: u16) -> Result<(), RegAllocError> {
        if reg < self.locals_top || reg.checked_add(1) != Some(self.top) {
            return Err(RegAllocError::NotLifo);
        }
        self.top = reg;
        Ok(())
    }

    /// Frees every temporary from `mark` (a past `top()`) up.
    pub fn release_to(&mut self, mark: u16) -> Result<(), RegAllocError> {
        if mark < self.locals_top || mark > self.top {
            return Err(RegAllocError::NotLifo);
        }
        self.top = mark;
        Ok(())
    }

    /// Opens a lexical scope above every live register.
    pub fn push_scope(&mut self) -> ScopeMark {
        let mark = ScopeMark { first: self.top, outer_locals_top: self.locals_top, depth: self.scopes.len() as u32 };
        self.scopes.push(mark);
        self.locals_top = self.top;
        mark
    }

    /// Closes the innermost scope, freeing its locals; the temporaries that
    /// were live when it opened are live again.
    pub fn pop_scope(&mut self, mark: ScopeMark) -> Result<(), RegAllocError> {
        if self.scopes.last() != Some(&mark) {
            return Err(RegAllocError::ScopeMismatch);
        }
        if self.top != self.locals_top {
            return Err(RegAllocError::TempsLive);
        }
        self.scopes.pop();
        self.top = mark.first;
        self.locals_top = mark.outer_locals_top;
        Ok(())
    }
}

/// Where a name resolves from the code being compiled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameRef {
    /// A local of the running function, in this register.
    Local(u16),
    /// A binding of an enclosing function.
    Upvalue,
    /// A property of the global object or a global lexical binding.
    Global,
    /// A name a `with` object or sloppy `eval` may bind.
    Dynamic,
}

/// Name resolution as the alias analysis sees it.
pub trait NameLookup {
    fn lookup(&self, name: Atom) -> NameRef;
}

impl<F: Fn(Atom) -> NameRef> NameLookup for F {
    fn lookup(&self, name: Atom) -> NameRef {
        self(name)
    }
}

/// Whether evaluating `expr` could change the local in register `slot`, so
/// an operand already read in place from `slot` must be copied first
/// (`x + (x = 2)`, `x[i] = x[++i]`).
///
/// - `fn_has_dynamic` (direct `eval` or `with` in scope): always true.
/// - `slot_is_captured` (a closure, a mapped sloppy `arguments` object or an
///   eval scope can reach the slot): true when `expr` may run arbitrary code:
///   calls, property access, assignments, conversions of operators other than
///   `===`/`!==`, `yield`, `await`, reads of global names.
/// - Otherwise true only when `expr` assigns `slot` by name, contains a direct
///   `eval`, or creates a closure that captures it (and could run before the
///   consumer reads the operand).
///
/// Literals, `this`, locals, upvalues and pure operator trees answer false,
/// so in-place operands need no copy. O(size of `expr`), stopping at the
/// first hit.
pub fn expr_may_mutate_slot(
    ast: &Ast,
    names: &impl NameLookup,
    expr: ExprId,
    slot: u16,
    slot_is_captured: bool,
    fn_has_dynamic: bool,
) -> bool {
    if fn_has_dynamic {
        return true;
    }
    let walker = Walker { ast, names, slot, captured: slot_is_captured };
    // Leaves, the common right operand, need no work list.
    match ast.expr(expr) {
        Expr::Ident(name) => return walker.read_may_run_code(*name),
        Expr::Num(_) | Expr::Str(_) | Expr::StrUtf16(_) | Expr::True | Expr::False | Expr::Null | Expr::This => return false,
        _ => {}
    }
    walker.walk(expr)
}

struct Walker<'a, L> {
    ast: &'a Ast,
    names: &'a L,
    slot: u16,
    captured: bool,
}

enum Work<'a> {
    Expr(ExprId),
    Pattern(&'a Pattern),
}

impl<'a, L: NameLookup> Walker<'a, L> {
    fn is_slot(&self, name: Atom) -> bool {
        self.names.lookup(name) == NameRef::Local(self.slot)
    }

    /// Reading `name` can run code (a global getter) or see a dynamic binding.
    fn read_may_run_code(&self, name: Atom) -> bool {
        match self.names.lookup(name) {
            NameRef::Dynamic => true,
            NameRef::Global => self.captured,
            NameRef::Local(_) | NameRef::Upvalue => false,
        }
    }

    fn assigns_slot(&self, target: ExprId) -> bool {
        matches!(self.ast.expr(target), Expr::Ident(name) if self.is_slot(*name) || self.names.lookup(*name) == NameRef::Dynamic)
    }

    fn func_captures(&self, f: FuncNodeId) -> bool {
        self.ast.func(f).free().iter().any(|&name| self.is_slot(name))
    }

    fn walk(&self, root: ExprId) -> bool {
        let mut work: Vec<Work<'a>> = vec![Work::Expr(root)];
        while let Some(item) = work.pop() {
            let e = match item {
                Work::Expr(e) => e,
                Work::Pattern(p) => {
                    if self.pattern(p, &mut work) {
                        return true;
                    }
                    continue;
                }
            };
            // `true` ends the walk: `expr` may change the slot.
            let hit = match self.ast.expr(e) {
                Expr::Num(_) | Expr::Str(_) | Expr::StrUtf16(_) | Expr::BigInt(_) | Expr::True | Expr::False
                | Expr::Null | Expr::This | Expr::NewTarget | Expr::RegExp(_) | Expr::PrivateKey(_) => false,
                Expr::Ident(name) => self.read_may_run_code(*name),
                Expr::ImportMeta => self.captured,
                Expr::Function(f) => self.func_captures(*f),
                // Class definitions run heritage, computed keys and static blocks.
                Expr::Class(_) | Expr::ClassInit(_) => true,
                Expr::Array(items) => {
                    work.extend(items.iter().flatten().map(|&x| Work::Expr(x)));
                    false
                }
                Expr::Object(props) => {
                    let mut hit = false;
                    for p in props {
                        if let Some(key) = p.computed {
                            // `ToPropertyKey` of an object key runs code.
                            hit |= self.captured;
                            work.push(Work::Expr(key));
                        }
                        match &p.kind {
                            PropKind::Spread(x) => {
                                hit |= self.captured;
                                work.push(Work::Expr(*x));
                            }
                            PropKind::CoverInit(_, x) | PropKind::Prototype(x) | PropKind::Value(x) => work.push(Work::Expr(*x)),
                            PropKind::Method(f) | PropKind::Get(f) | PropKind::Set(f) => hit |= self.func_captures(*f),
                        }
                    }
                    hit
                }
                Expr::Unary(op, x) => {
                    work.push(Work::Expr(*x));
                    // `!`, `typeof` and `void` convert nothing that can run code.
                    self.captured && !matches!(op, UnOp::Not | UnOp::Typeof | UnOp::Void)
                }
                Expr::Update(_, _, target) => {
                    work.push(Work::Expr(*target));
                    self.captured || self.assigns_slot(*target)
                }
                Expr::Binary(op, l, r) => {
                    work.extend([Work::Expr(*l), Work::Expr(*r)]);
                    self.captured && !matches!(op, BinOp::StrictEq | BinOp::StrictNeq)
                }
                Expr::Logical(_, l, r) => {
                    work.extend([Work::Expr(*l), Work::Expr(*r)]);
                    false
                }
                Expr::Cond(t, a, b) => {
                    work.extend([Work::Expr(*t), Work::Expr(*a), Work::Expr(*b)]);
                    false
                }
                Expr::Seq(list) => {
                    work.extend(list.iter().map(|&x| Work::Expr(x)));
                    false
                }
                Expr::Assign(_, target, value) | Expr::LogicalAssign(_, target, value) => {
                    if !matches!(self.ast.expr(*target), Expr::Ident(_)) {
                        work.push(Work::Expr(*target));
                    }
                    work.push(Work::Expr(*value));
                    self.captured || self.assigns_slot(*target)
                }
                Expr::PatternAssign(pattern, value) => {
                    work.extend([Work::Pattern(pattern), Work::Expr(*value)]);
                    self.captured
                }
                Expr::Call(callee, args, _) => {
                    // A call of the name `eval` may be a direct eval, whatever binds it.
                    let direct_eval = matches!(self.ast.expr(*callee), Expr::Ident(n) if *n == Atom::EVAL);
                    work.push(Work::Expr(*callee));
                    work.extend(args.iter().map(|&x| Work::Expr(x)));
                    self.captured || direct_eval
                }
                Expr::New(callee, args, _) => {
                    work.push(Work::Expr(*callee));
                    work.extend(args.iter().map(|&x| Work::Expr(x)));
                    self.captured
                }
                Expr::SuperCall(args) => {
                    work.extend(args.iter().map(|&x| Work::Expr(x)));
                    self.captured
                }
                Expr::OptionalChain { base, parts } => {
                    work.push(Work::Expr(*base));
                    for (_, part) in parts {
                        match part {
                            ChainPart::Member(_) => {}
                            ChainPart::Index(x) => work.push(Work::Expr(*x)),
                            ChainPart::Call(args, _) => work.extend(args.iter().map(|&x| Work::Expr(x))),
                        }
                    }
                    self.captured
                }
                Expr::Member(o, _) => {
                    work.push(Work::Expr(*o));
                    self.captured
                }
                // A brand check reads no property.
                Expr::HasPrivate(_, o) => {
                    work.push(Work::Expr(*o));
                    false
                }
                Expr::Index(o, k) => {
                    work.extend([Work::Expr(*o), Work::Expr(*k)]);
                    self.captured
                }
                Expr::SuperMember(_) => self.captured,
                Expr::SuperIndex(x) | Expr::Spread(x) | Expr::Await(x) => {
                    work.push(Work::Expr(*x));
                    self.captured
                }
                Expr::Yield(x, _) => {
                    work.extend(x.map(Work::Expr));
                    self.captured
                }
                Expr::DynamicImport(spec, options, _) => {
                    work.push(Work::Expr(*spec));
                    work.extend(options.map(Work::Expr));
                    self.captured
                }
                Expr::Template(t) => {
                    if let Some((tag, _)) = t.tag {
                        work.push(Work::Expr(tag));
                    }
                    work.extend(t.values.iter().map(|&x| Work::Expr(x)));
                    // A tag call, or `ToString` of a substitution, runs code.
                    self.captured && (t.tag.is_some() || !t.values.is_empty())
                }
            };
            if hit {
                return true;
            }
        }
        false
    }

    /// A destructuring target that binds `slot`; queues defaults and
    /// member targets.
    fn pattern(&self, p: &'a Pattern, work: &mut Vec<Work<'a>>) -> bool {
        match p {
            Pattern::Name(name) => self.is_slot(*name) || self.names.lookup(*name) == NameRef::Dynamic,
            Pattern::Target(target) => {
                if self.assigns_slot(*target) {
                    return true;
                }
                if !matches!(self.ast.expr(*target), Expr::Ident(_)) {
                    work.push(Work::Expr(*target));
                }
                false
            }
            Pattern::Default(inner, value) => {
                work.extend([Work::Pattern(inner), Work::Expr(*value)]);
                false
            }
            Pattern::Rest(inner) => {
                work.push(Work::Pattern(inner));
                false
            }
            Pattern::Array(items) => {
                work.extend(items.iter().flatten().map(Work::Pattern));
                false
            }
            Pattern::Object(props, rest) => {
                for (_, computed, inner) in props {
                    work.extend(computed.map(Work::Expr));
                    work.push(Work::Pattern(inner));
                }
                work.extend(rest.as_deref().map(Work::Pattern));
                false
            }
        }
    }
}
