//! THIR: the typed, adjusted expression tree the MIR builder consumes. Shapes follow
//! rustc_middle/src/thir.rs (1.97.1); HirIds are AST node ids of the body's file, interned types are
//! TyIds, `region::Scope` is `region_scope::ScopeId`. It is a view over (Ast, typeck::Body): no second
//! typeck and no source text. `Cx` (cx.rs) produces it (port of rustc_mir_build/src/thir/cx).
//!
//! Every node is a small `Copy` row of one of `Thir`'s arenas: a child is an id, a list of children a
//! range of a list arena, and a variant wider than its siblings a row of its own side arena.
use crate::ast::List;
use crate::consts::GenericArg;
use crate::mir::{BindingMode, BinOp, BorrowKind, CanonicalUserTypeAnnotation, FakeReadCause, FieldIdx, Mutability, PointerCoercion, Span, UnOp, VariantIdx};
use crate::program::{DefId, Sym};
use crate::region_scope::ScopeId;
use crate::types::user_type::CanonicalUserType;
use crate::types::{TyId, TyList};
use std::sync::Arc;

pub mod cx;
pub use cx::Cx;

/// Interned generic arguments.
pub type GenericArgs = crate::types::List<GenericArg>;

macro_rules! thir_ids {
    ($($name:ident),*) => {$(
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(pub u32);
    )*};
}
thir_ids!(ArmId, BlockId, ExprId, StmtId, ParamId, PatId, IfId, CallId, LetId, AdtExprId, ClosureExprId, ScalarId, UserTyId, TypeAscriptionId, PatValueId, PatRangeId);

/// An optional id in four bytes (`Option` of an id is eight).
macro_rules! thir_opt_ids {
    ($($name:ident: $id:ident),*) => {$(
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub struct $name(u32);
        impl $name {
            pub const NONE: Self = Self(u32::MAX);
            #[inline]
            pub fn some(id: $id) -> Self {
                debug_assert!(id.0 != u32::MAX);
                Self(id.0)
            }
            #[inline]
            pub fn get(self) -> Option<$id> { (self != Self::NONE).then_some($id(self.0)) }
            #[inline]
            pub fn is_some(self) -> bool { self != Self::NONE }
        }
        impl From<Option<$id>> for $name {
            #[inline]
            fn from(id: Option<$id>) -> Self { id.map_or(Self::NONE, Self::some) }
        }
        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.get().fmt(f) }
        }
    )*};
}
thir_opt_ids!(OptScope: ScopeId, OptPatId: PatId, OptUserTy: UserTyId);

/// A body's THIR: the arenas, the parameters and the root expression (rustc `thir_body`).
#[derive(Debug, Clone)]
pub struct ThirBody {
    pub thir: Thir,
    /// The parameters in order. For a closure/coroutine body the first is the environment (`_1`: the closure
    /// type, `&closure` or `&mut closure` with an erased region, no pattern), followed by the declared
    /// arguments (coroutines: the resume argument).
    pub params: Vec<ParamId>,
    pub expr: ExprId,
    pub body_ty: BodyTy,
    /// rustc `hir_span_with_body`: the whole item, signature through body.
    pub span: Span,
    /// Span of the declared return type (the span of the return place).
    pub ret_span: Span,
    pub coroutine: Option<CoroutineThir>,
    /// The `CallSite` and `Arguments` region scopes of a fn-like body (None for constants).
    pub fn_scopes: Option<(ScopeId, ScopeId)>,
    /// The body coroutine of an `async fn`: the patterns of the parameters it matches itself (rustc lowers
    /// them as `let <pat> = __arg;` first in the body), each against the captured whole argument.
    pub prologue: Vec<(PatId, LocalVarId)>,
}
impl ThirBody {
    /// A constant-shaped body around `thir` for unit tests that drive individual lowering functions.
    #[cfg(test)]
    pub fn for_test(thir: Thir, params: Vec<ParamId>, expr: ExprId, ty: TyId) -> Self {
        ThirBody { thir, params, expr, body_ty: BodyTy::Const(ty), span: Span::default(), ret_span: Span::default(), coroutine: None, fn_scopes: None, prologue: Vec::new() }
    }
}
/// rustc `BodyTy`.
#[derive(Debug, Clone)]
pub enum BodyTy {
    Const(TyId),
    /// `output` is the (liberated, normalized) return type; `rust_call` for `extern "rust-call"` fns
    /// (closures never are).
    Fn { output: TyId, rust_call: bool },
}
/// What a coroutine body adds (rustc `CoroutineInfo::initial`).
#[derive(Debug, Clone)]
pub struct CoroutineThir {
    pub kind: crate::mir::CoroutineKind,
    pub yield_ty: TyId,
    pub resume_ty: TyId,
}

/// Child lists of one element type, back to back. A list whose elements are built one by one, with
/// lists of the same type closed in between, collects on `open` first.
#[derive(Debug, Clone)]
pub struct ListArena<T> {
    items: Vec<T>,
    open: Vec<T>,
}
impl<T> Default for ListArena<T> {
    fn default() -> Self { Self { items: Vec::new(), open: Vec::new() } }
}
/// Where an open list starts (`Thir::open_list`).
#[must_use]
pub struct OpenList<T>(usize, std::marker::PhantomData<fn() -> T>);

/// An element type with a list arena in `Thir`.
pub trait ThirListElem: Copy {
    fn arena(thir: &Thir) -> &ListArena<Self>;
    fn arena_mut(thir: &mut Thir) -> &mut ListArena<Self>;
}
macro_rules! thir_lists {
    ($($value:ty => $field:ident),*) => {$(
        impl ThirListElem for $value {
            fn arena(thir: &Thir) -> &ListArena<Self> { &thir.$field }
            fn arena_mut(thir: &mut Thir) -> &mut ListArena<Self> { &mut thir.$field }
        }
    )*};
}
thir_lists!(ExprId => expr_lists, StmtId => stmt_lists, ArmId => arm_lists, PatId => pat_lists, FieldPat => field_pats, FieldExpr => field_exprs, FakeRead => fake_reads);

/// rustc `Thir`: the arenas of one body.
#[derive(Debug, Default, Clone)]
pub struct Thir {
    pub arms: Vec<Arm>,
    pub blocks: Vec<Block>,
    pub exprs: Vec<Expr>,
    pub stmts: Vec<Stmt>,
    pub params: Vec<Param>,
    pub pats: Vec<Pat>,
    ifs: Vec<IfExpr>,
    calls: Vec<CallExpr>,
    lets: Vec<LetStmt>,
    adts: Vec<AdtExpr>,
    closures: Vec<ClosureExpr>,
    scalars: Vec<crate::consts::ScalarInt>,
    user_tys: Vec<Arc<CanonicalUserType>>,
    type_ascriptions: Vec<TypeAscription>,
    pat_values: Vec<crate::consts::Value>,
    pat_ranges: Vec<Arc<PatRange>>,
    /// The patterns with a `PatExtra` (few), in id order.
    pat_extras: Vec<(PatId, PatExtra)>,
    expr_lists: ListArena<ExprId>,
    stmt_lists: ListArena<StmtId>,
    arm_lists: ListArena<ArmId>,
    pat_lists: ListArena<PatId>,
    field_pats: ListArena<FieldPat>,
    field_exprs: ListArena<FieldExpr>,
    fake_reads: ListArena<FakeRead>,
    /// The drop scope of each synthetic binding (`for`'s iterator, `?`'s residual: bindings of
    /// desugarings, with ids from `typeck::Body::locals.len()` up). User bindings are in
    /// `ScopeTree::var_scope`.
    pub var_scopes: crate::fxhash::HashMap<u32, ScopeId>,
}
macro_rules! thir_arenas {
    ($($id:ident => $field:ident: $value:ty, $alloc:ident;)*) => {
        impl Thir {$(
            pub fn $alloc(&mut self, v: $value) -> $id {
                self.$field.push(v);
                $id(self.$field.len() as u32 - 1)
            }
        )*}
        $(impl std::ops::Index<$id> for Thir {
            type Output = $value;
            #[inline]
            fn index(&self, id: $id) -> &$value { &self.$field[id.0 as usize] }
        })*
    };
}
thir_arenas! {
    ArmId => arms: Arm, alloc_arm;
    BlockId => blocks: Block, alloc_block;
    ExprId => exprs: Expr, alloc_expr;
    StmtId => stmts: Stmt, alloc_stmt;
    ParamId => params: Param, alloc_param;
    PatId => pats: Pat, alloc_pat;
    IfId => ifs: IfExpr, alloc_if;
    CallId => calls: CallExpr, alloc_call;
    LetId => lets: LetStmt, alloc_let;
    AdtExprId => adts: AdtExpr, alloc_adt;
    ClosureExprId => closures: ClosureExpr, alloc_closure;
    ScalarId => scalars: crate::consts::ScalarInt, alloc_scalar;
    UserTyId => user_tys: Arc<CanonicalUserType>, alloc_user_ty;
    TypeAscriptionId => type_ascriptions: TypeAscription, alloc_type_ascription;
    PatValueId => pat_values: crate::consts::Value, alloc_pat_value;
    PatRangeId => pat_ranges: Arc<PatRange>, alloc_pat_range;
}
impl Thir {
    #[inline]
    pub fn list<T: ThirListElem>(&self, list: List<T>) -> &[T] {
        &T::arena(self).items[list.lo as usize..][..list.len()]
    }
    pub fn alloc_list<T: ThirListElem>(&mut self, elems: &[T]) -> List<T> {
        if elems.is_empty() {
            return List::EMPTY;
        }
        let items = &mut T::arena_mut(self).items;
        let lo = items.len() as u32;
        items.extend_from_slice(elems);
        List::new(lo, elems.len() as u32)
    }
    /// Starts a list whose elements are pushed one by one (`push_elem`) up to `close_list`. Lists of
    /// one element type nest: the last one opened is closed first.
    pub fn open_list<T: ThirListElem>(&mut self) -> OpenList<T> {
        OpenList(T::arena_mut(self).open.len(), std::marker::PhantomData)
    }
    #[inline]
    pub fn push_elem<T: ThirListElem>(&mut self, _: &OpenList<T>, elem: T) {
        T::arena_mut(self).open.push(elem);
    }
    /// The elements an open list has so far.
    pub fn open_elems<T: ThirListElem>(&self, list: &OpenList<T>) -> &[T] {
        &T::arena(self).open[list.0..]
    }
    pub fn close_list<T: ThirListElem>(&mut self, list: OpenList<T>) -> List<T> {
        let arena = T::arena_mut(self);
        let len = arena.open.len() - list.0;
        if len == 0 {
            return List::EMPTY;
        }
        let lo = arena.items.len() as u32;
        arena.items.extend(arena.open.drain(list.0..));
        List::new(lo, len as u32)
    }

    pub fn num_calls(&self) -> usize { self.calls.len() }
    pub fn closure_mut(&mut self, id: ClosureExprId) -> &mut ClosureExpr { &mut self.closures[id.0 as usize] }
    /// The user-written type as an annotation holds it.
    pub fn user_ty(&self, user_ty: OptUserTy) -> Option<Box<CanonicalUserType>> {
        user_ty.get().map(|id| Box::new((*self[id]).clone()))
    }
    pub fn pat_extra(&self, pat: PatId) -> Option<&PatExtra> {
        if self.pat_extras.is_empty() {
            return None;
        }
        self.pat_extras.binary_search_by_key(&pat, |&(p, _)| p).ok().map(|i| &self.pat_extras[i].1)
    }
    /// The extra data of the pattern allocated last, for the caller to fill in.
    pub fn last_pat_extra_mut(&mut self, pat: PatId) -> &mut PatExtra {
        assert_eq!(pat.0 as usize + 1, self.pats.len(), "a pattern gets its extra data before the next one is allocated");
        if self.pat_extras.last().map_or(true, |&(p, _)| p != pat) {
            self.pat_extras.push((pat, PatExtra::default()));
        }
        &mut self.pat_extras.last_mut().unwrap().1
    }
}

/// The identity of a local variable binding: its typeck local index (`Body.pat_local[pat]`, the same
/// for every alternative of an or-pattern; `Body.locals[index].pat` is the primary binding's pattern id).
/// Also what `ScopeTree::var_scope` is keyed by. rustc LocalVarId(HirId).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LocalVarId(pub u32);

/// rustc `ErrorGuaranteed`: the pattern/expression is erroneous and already reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorGuaranteed;

#[derive(Clone, Copy, Debug)]
pub struct Param {
    pub pat: Option<PatId>,
    pub ty: TyId,
    pub ty_span: Option<Span>,
    pub self_kind: Option<crate::mir::ImplicitSelfKind>,
    /// The parameter's AST node (pattern id), None for synthesized parameters.
    pub node: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
pub struct Block {
    pub targeted_by_break: bool,
    pub region_scope: ScopeId,
    pub span: Span,
    pub stmts: List<StmtId>,
    pub expr: Option<ExprId>,
    pub safety_mode: BlockSafety,
}
#[derive(Copy, Clone, Debug)]
pub enum BlockSafety {
    Safe,
    BuiltinUnsafe,
    /// The `unsafe` block's AST block id.
    ExplicitUnsafe(u32),
}

#[derive(Clone, Copy, Debug)]
pub struct Stmt {
    pub kind: StmtKind,
}
#[derive(Clone, Copy, Debug)]
pub enum StmtKind {
    Expr { scope: ScopeId, expr: ExprId },
    Let(LetId),
}
/// `StmtKind::Let`.
#[derive(Clone, Copy, Debug)]
pub struct LetStmt {
    pub remainder_scope: ScopeId,
    pub init_scope: ScopeId,
    pub pattern: PatId,
    pub initializer: Option<ExprId>,
    pub else_block: Option<BlockId>,
    /// The `let` statement's AST node.
    pub node: u32,
    pub span: Span,
    /// `super let` (only the built-in formatting macros write one): its bindings come from a
    /// desugaring.
    pub super_: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub ty: TyId,
    /// rustc `temp_scope_id`, resolved through the ScopeTree: the scope temporaries of this
    /// expression die in (None: static extension).
    pub temp_scope: OptScope,
    /// rustc `TempLifetime::backwards_incompatible`: the scope the temporaries of this expression
    /// will die in from edition 2024 (None: no change, or the lint is off).
    pub bid: OptScope,
    pub span: Span,
}

/// `ExprKind::If`.
#[derive(Clone, Copy, Debug)]
pub struct IfExpr {
    pub if_then_scope: ScopeId,
    pub cond: ExprId,
    pub then: ExprId,
    pub else_opt: Option<ExprId>,
}
/// What `ExprKind::Call` keeps out of line.
#[derive(Clone, Copy, Debug)]
pub struct CallExpr {
    pub args: List<ExprId>,
    pub from_hir_call: bool,
    pub fn_span: Span,
}
/// The user-written type of a type ascription.
#[derive(Clone, Copy, Debug)]
pub struct TypeAscription {
    pub user_ty: OptUserTy,
    pub span: Span,
}

#[derive(Clone, Copy, Debug)]
pub struct AdtExpr {
    pub adt_def: DefId,
    pub variant_index: VariantIdx,
    pub args: GenericArgs,
    pub user_ty: OptUserTy,
    pub fields: List<FieldExpr>,
    pub base: AdtExprBase,
}
#[derive(Clone, Copy, Debug)]
pub enum AdtExprBase {
    None,
    Base(FruInfo),
    DefaultFields(TyList),
}
#[derive(Clone, Copy, Debug)]
pub struct FieldExpr {
    pub name: FieldIdx,
    pub expr: ExprId,
}
#[derive(Clone, Copy, Debug)]
pub struct FruInfo {
    pub base: ExprId,
    pub field_types: TyList,
}

#[derive(Clone, Copy, Debug)]
pub struct ClosureExpr {
    pub closure: crate::mir::ClosureId,
    /// Full aggregate args (parent identity args ++ [kind, sig, tupled upvars]).
    pub args: GenericArgs,
    pub upvars: List<ExprId>,
    pub movability: Option<crate::mir::Movability>,
    pub fake_reads: List<FakeRead>,
    /// async closure / coroutine flavour of the aggregate.
    pub kind: ClosureExprKind,
}
/// A place a closure reads for its patterns only, with the AST node the read is for.
#[derive(Clone, Copy, Debug)]
pub struct FakeRead {
    pub place: ExprId,
    pub cause: FakeReadCause,
    pub node: u32,
}
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ClosureExprKind {
    Closure,
    Coroutine,
    CoroutineClosure,
}

#[derive(Clone, Copy, Debug)]
pub struct Arm {
    pub pattern: PatId,
    pub guard: Option<ExprId>,
    pub body: ExprId,
    /// The arm's AST node.
    pub node: u32,
    pub scope: ScopeId,
    pub span: Span,
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum LogicalOp {
    And,
    Or,
}
/// rustc_hir MatchSource (the desugarings the builder distinguishes).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MatchSource {
    Normal,
    Postfix,
    ForLoopDesugar,
    TryDesugar,
    AwaitDesugar,
    FormatArgs,
}
/// rustc mir AssignOp (`+=` and friends).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct AssignOp(pub BinOp);

#[derive(Clone, Copy, Debug)]
pub enum ExprKind {
    Scope { region_scope: ScopeId, node: u32, value: ExprId },
    If(IfId),
    Call { ty: TyId, fun: ExprId, call: CallId },
    ByUse { expr: ExprId },
    Deref { arg: ExprId },
    Binary { op: BinOp, lhs: ExprId, rhs: ExprId },
    LogicalOp { op: LogicalOp, lhs: ExprId, rhs: ExprId },
    Unary { op: UnOp, arg: ExprId },
    Cast { source: ExprId },
    Use { source: ExprId },
    NeverToAny { source: ExprId },
    PointerCoercion { cast: PointerCoercion, source: ExprId, is_from_as_cast: bool },
    Loop { body: ExprId },
    Let { expr: ExprId, pat: PatId },
    Match { scrutinee: ExprId, arms: List<ArmId>, match_source: MatchSource },
    Block { block: BlockId },
    Assign { lhs: ExprId, rhs: ExprId },
    AssignOp { op: AssignOp, lhs: ExprId, rhs: ExprId },
    Field { lhs: ExprId, variant_index: VariantIdx, name: FieldIdx },
    Index { lhs: ExprId, index: ExprId },
    VarRef { id: LocalVarId },
    /// A captured variable of the enclosing closure body.
    UpvarRef { var: LocalVarId },
    Borrow { borrow_kind: BorrowKind, arg: ExprId },
    RawBorrow { mutability: Mutability, arg: ExprId },
    Break { label: ScopeId, value: Option<ExprId> },
    Continue { label: ScopeId },
    Return { value: Option<ExprId> },
    ConstBlock { def: DefId, args: GenericArgs },
    Repeat { value: ExprId, count: crate::consts::Const },
    Array { fields: List<ExprId> },
    Tuple { fields: List<ExprId> },
    Adt(AdtExprId),
    PlaceTypeAscription { source: ExprId, ascription: TypeAscriptionId },
    ValueTypeAscription { source: ExprId, ascription: TypeAscriptionId },
    Closure(ClosureExprId),
    /// A literal; `expr` is the AST literal expression, `neg` a folded unary minus.
    Literal { expr: crate::ast::ExprId, neg: bool },
    NonHirLiteral { lit: ScalarId, user_ty: OptUserTy },
    ZstLiteral { user_ty: OptUserTy },
    NamedConst { def: DefId, args: GenericArgs, user_ty: OptUserTy },
    ConstParam { param: crate::consts::ParamConst, def: DefId },
    StaticRef { def: DefId, ty: TyId },
    ThreadLocalRef(DefId),
    Yield { value: ExprId },
    /// Control never continues here (the end of a `panic!`-family macro: Relax's builtin macros have
    /// no callee to call). Lowered as an `Unreachable` terminator.
    Unreachable,
}

/// rustc `Pat`. Its `extra` is `Thir::pat_extra`.
#[derive(Clone, Copy, Debug)]
pub struct Pat {
    pub ty: TyId,
    pub span: Span,
    pub kind: PatKind,
}
#[derive(Clone, Debug, Default)]
pub struct PatExtra {
    pub expanded_const: Option<DefId>,
    pub ascriptions: Vec<Ascription>,
}
#[derive(Clone, Debug)]
pub struct Ascription {
    pub annotation: CanonicalUserTypeAnnotation,
    pub variance: crate::mir::Variance,
}
#[derive(Clone, Copy, Debug)]
pub struct FieldPat {
    pub field: FieldIdx,
    pub pattern: PatId,
}
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum RangeEnd {
    Included,
    Excluded,
}
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Pinnedness {
    Not,
    Pinned,
}
#[derive(Copy, Clone, Debug)]
pub enum DerefPatBorrowMode {
    Borrow(Mutability),
    Box,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatRangeBoundary {
    Finite(crate::consts::ValTree),
    NegInfinity,
    PosInfinity,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatRange {
    pub lo: PatRangeBoundary,
    pub hi: PatRangeBoundary,
    pub end: RangeEnd,
    pub ty: TyId,
}
#[derive(Clone, Copy, Debug)]
pub enum PatKind {
    Missing,
    Wild,
    Binding {
        name: Sym,
        mode: BindingMode,
        var: LocalVarId,
        ty: TyId,
        subpattern: OptPatId,
        /// First occurrence among or-pattern alternatives (the one that declares the local).
        is_primary: bool,
        is_shorthand: bool,
    },
    /// `args`: the ADT type's own argument list (types and consts).
    Variant { adt_def: DefId, args: TyList, variant_index: VariantIdx, subpatterns: List<FieldPat> },
    Leaf { subpatterns: List<FieldPat> },
    Deref { pin: Pinnedness, subpattern: PatId },
    DerefPattern { subpattern: PatId, borrow: DerefPatBorrowMode },
    Constant { value: PatValueId },
    Range(PatRangeId),
    Slice { prefix: List<PatId>, slice: OptPatId, suffix: List<PatId> },
    Array { prefix: List<PatId>, slice: OptPatId, suffix: List<PatId> },
    Or { pats: List<PatId> },
    Guard { subpattern: PatId, condition: ExprId },
    Never,
    Error(ErrorGuaranteed),
}

const _: () = {
    use std::mem::size_of;
    assert!(size_of::<ExprKind>() <= 16 && size_of::<Expr>() <= 40);
    assert!(size_of::<PatKind>() <= 24 && size_of::<Pat>() <= 40);
    assert!(size_of::<StmtKind>() <= 12 && size_of::<Stmt>() <= 12);
    assert!(size_of::<FieldPat>() == 8 && size_of::<FieldExpr>() == 8);
};

impl Pat {
    /// rustc `Pat::simple_ident`.
    pub fn simple_ident(&self) -> Option<Sym> {
        match self.kind {
            PatKind::Binding { name, mode: BindingMode(crate::mir::ByRef::No, _), subpattern: OptPatId::NONE, .. } => Some(name),
            _ => None,
        }
    }
}
impl Thir {
    /// rustc `Pat::walk`: pre-order, `it` returns whether to descend.
    pub fn walk_pat(&self, pat: PatId, mut it: impl FnMut(PatId, &Pat) -> bool) {
        self.walk_pat_(pat, &mut it)
    }
    fn walk_pat_(&self, pat: PatId, it: &mut impl FnMut(PatId, &Pat) -> bool) {
        if !it(pat, &self[pat]) {
            return;
        }
        self.for_each_immediate_subpat(pat, |p| self.walk_pat_(p, it));
    }
    pub fn walk_pat_always(&self, pat: PatId, mut it: impl FnMut(PatId, &Pat)) {
        self.walk_pat(pat, |id, p| {
            it(id, p);
            true
        })
    }
    /// rustc `Pat::each_binding`.
    pub fn each_binding(&self, pat: PatId, mut f: impl FnMut(Sym, crate::mir::ByRef, TyId, Span)) {
        self.walk_pat_always(pat, |_, p| {
            if let PatKind::Binding { name, mode, ty, .. } = p.kind {
                f(name, mode.0, ty, p.span);
            }
        });
    }
    /// rustc `Pat::is_never_pattern`.
    pub fn is_never_pattern(&self, pat: PatId) -> bool {
        let mut is_never_pattern = false;
        self.walk_pat(pat, |_, p| match p.kind {
            PatKind::Never => {
                is_never_pattern = true;
                false
            }
            PatKind::Or { pats } => {
                is_never_pattern = self.list(pats).iter().all(|&p| self.is_never_pattern(p));
                false
            }
            _ => true,
        });
        is_never_pattern
    }
    /// rustc thir/visit.rs for_each_immediate_subpat.
    pub fn for_each_immediate_subpat(&self, pat: PatId, mut callback: impl FnMut(PatId)) {
        match self[pat].kind {
            PatKind::Missing | PatKind::Wild | PatKind::Constant { .. } | PatKind::Range(..) | PatKind::Never | PatKind::Error(_) => {}
            PatKind::Binding { subpattern, .. } => subpattern.get().into_iter().for_each(callback),
            PatKind::Deref { subpattern, .. } | PatKind::DerefPattern { subpattern, .. } | PatKind::Guard { subpattern, .. } => callback(subpattern),
            PatKind::Variant { subpatterns, .. } | PatKind::Leaf { subpatterns } => self.list(subpatterns).iter().for_each(|field| callback(field.pattern)),
            PatKind::Slice { prefix, slice, suffix } | PatKind::Array { prefix, slice, suffix } => {
                self.list(prefix).iter().copied().chain(slice.get()).chain(self.list(suffix).iter().copied()).for_each(callback)
            }
            PatKind::Or { pats } => self.list(pats).iter().copied().for_each(callback),
        }
    }
}
