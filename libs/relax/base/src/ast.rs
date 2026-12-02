//! Syntax tree. One `Ast` per file; nodes live in per-kind arenas and refer to
//! each other by index. Names are source spans (`Ident`), resolved later.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ident {
    pub lo: u32,
    pub hi: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExprId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TyId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ItemId(pub u32);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BlockId(pub u32);

/// ExprKind::Async capture modes: by use, all by value, and an async closure's body (the
/// closure's parameters by value, its upvars by use -- rustc's async closure coroutine)
pub const ASYNC_PLAIN: u8 = 0;
pub const ASYNC_MOVE: u8 = 1;
pub const ASYNC_CLOSURE_BODY: u8 = 2;

/// A token range `[lo, hi)` into the file's token list (macro bodies, attribute args).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokRange {
    pub lo: u32,
    pub hi: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct Attr {
    pub inner: bool,
    /// tokens inside `#[ ... ]`
    pub toks: TokRange,
}

/// Visibility kind returned by `Vis::kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisKind {
    Private,
    Pub,
    Crate,
    Super,
    SelfMod,
    In(Row<Path>),
}

const VIS_PRIVATE: u32  = 0x7FFF_FFFF;
const VIS_PUB: u32      = 0x7FFF_FFFE;
const VIS_CRATE: u32    = 0x7FFF_FFFD;
const VIS_SUPER: u32    = 0x7FFF_FFFC;
const VIS_SELF_MOD: u32 = 0x7FFF_FFFB;
const VIS_MAX_PATH: u32 = 0x7FFF_FFFA;
const ITEM_DEFAULT_BIT: u32 = 1 << 31;

/// 4-byte visibility (uses low 31 bits so `Item` can pack `default_` in bit 31).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct Vis(u32);

impl Vis {
    pub const PRIVATE: Vis = Vis(VIS_PRIVATE);
    pub const PUB: Vis = Vis(VIS_PUB);
    pub const CRATE: Vis = Vis(VIS_CRATE);
    pub const SUPER: Vis = Vis(VIS_SUPER);
    pub const SELF_MOD: Vis = Vis(VIS_SELF_MOD);

    #[inline]
    pub const fn in_path(r: Row<Path>) -> Vis {
        assert!(r.id <= VIS_MAX_PATH, "Vis::in_path row id out of range");
        Vis(r.id)
    }
    #[inline]
    pub fn kind(self) -> VisKind {
        match self.0 {
            VIS_PRIVATE => VisKind::Private,
            VIS_PUB => VisKind::Pub,
            VIS_CRATE => VisKind::Crate,
            VIS_SUPER => VisKind::Super,
            VIS_SELF_MOD => VisKind::SelfMod,
            id => VisKind::In(Row::new(id)),
        }
    }
    #[inline]
    pub fn is_pub(self) -> bool { self.0 == VIS_PUB }
    #[inline]
    pub fn is_private(self) -> bool { self.0 == VIS_PRIVATE }
    #[inline]
    pub(crate) fn raw(self) -> u32 { self.0 }
}

impl std::fmt::Debug for Vis {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.kind().fmt(f)
    }
}

/// `len` consecutive entries of one of its tree's flat arrays from `lo` (Ast::list): the
/// position-independent form of a node's list of children.
pub struct List<T> {
    pub lo: u32,
    pub len: u32,
    _t: std::marker::PhantomData<fn() -> T>,
}

impl<T> List<T> {
    pub const EMPTY: List<T> = List { lo: 0, len: 0, _t: std::marker::PhantomData };
    #[inline]
    pub const fn new(lo: u32, len: u32) -> List<T> {
        List { lo, len, _t: std::marker::PhantomData }
    }
    #[inline]
    pub fn len(&self) -> usize {
        self.len as usize
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<T> Clone for List<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for List<T> {}
impl<T> Default for List<T> {
    fn default() -> Self {
        List::EMPTY
    }
}
impl<T> PartialEq for List<T> {
    fn eq(&self, o: &Self) -> bool {
        self.lo == o.lo && self.len == o.len
    }
}
impl<T> Eq for List<T> {}
impl<T> std::fmt::Debug for List<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "List({}+{})", self.lo, self.len)
    }
}

const LIST_FLAG_BIT: u32 = 1 << 31;
const LIST_LEN_MASK: u32 = !LIST_FLAG_BIT;

#[inline]
const fn pack_list_flag<T>(l: List<T>, flag: bool) -> (u32, u32) {
    assert!(l.len <= LIST_LEN_MASK, "AST list length exceeds 2^31 - 1");
    (l.lo, l.len | if flag { LIST_FLAG_BIT } else { 0 })
}

#[inline]
fn unpack_list<T>(lo: u32, len_flag: u32) -> List<T> {
    List::new(lo, len_flag & LIST_LEN_MASK)
}

#[inline]
fn unpack_flag(len_flag: u32) -> bool {
    len_flag & LIST_FLAG_BIT != 0
}

/// One entry of one of its tree's row arrays (Ast::row): the big, rare payload of a node kept
/// out of the node so the hot nodes stay small.
pub struct Row<T> {
    pub id: u32,
    _t: std::marker::PhantomData<fn() -> T>,
}

impl<T> Row<T> {
    #[inline]
    pub const fn new(id: u32) -> Row<T> {
        Row { id, _t: std::marker::PhantomData }
    }
}
impl<T> Clone for Row<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for Row<T> {}
impl<T> PartialEq for Row<T> {
    fn eq(&self, o: &Self) -> bool {
        self.id == o.id
    }
}
impl<T> Eq for Row<T> {}
impl<T> std::fmt::Debug for Row<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Row({})", self.id)
    }
}

/// The flat arrays a tree's lists live in (index into Ast::base).
pub trait FlatArray<T> {
    const BASE: usize;
    fn array(a: &Ast) -> &[T];
    fn array_mut(a: &mut Ast) -> &mut Vec<T>;
}

impl FlatArray<Stmt> for Ast {
    const BASE: usize = 6;
    fn array(a: &Ast) -> &[Stmt] {
        &a.stmts
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<Stmt> {
        a.stmts.vec_mut()
    }
}

impl FlatArray<ExprId> for Ast {
    const BASE: usize = 7;
    fn array(a: &Ast) -> &[ExprId] {
        &a.expr_lists
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<ExprId> {
        a.expr_lists.vec_mut()
    }
}

impl FlatArray<PatId> for Ast {
    const BASE: usize = 8;
    fn array(a: &Ast) -> &[PatId] {
        &a.pat_lists
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<PatId> {
        a.pat_lists.vec_mut()
    }
}

impl FlatArray<TyId> for Ast {
    const BASE: usize = 9;
    fn array(a: &Ast) -> &[TyId] {
        &a.ty_lists
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<TyId> {
        a.ty_lists.vec_mut()
    }
}

impl FlatArray<FieldExpr> for Ast {
    const BASE: usize = 10;
    fn array(a: &Ast) -> &[FieldExpr] {
        &a.field_exprs
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<FieldExpr> {
        a.field_exprs.vec_mut()
    }
}

impl FlatArray<Arm> for Ast {
    const BASE: usize = 11;
    fn array(a: &Ast) -> &[Arm] {
        &a.arms
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<Arm> {
        a.arms.vec_mut()
    }
}

impl FlatArray<ClosureParam> for Ast {
    const BASE: usize = 12;
    fn array(a: &Ast) -> &[ClosureParam] {
        &a.closure_params
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<ClosureParam> {
        a.closure_params.vec_mut()
    }
}

impl FlatArray<FieldPat> for Ast {
    const BASE: usize = 13;
    fn array(a: &Ast) -> &[FieldPat] {
        &a.field_pats
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<FieldPat> {
        a.field_pats.vec_mut()
    }
}

impl FlatArray<GenericArg> for Ast {
    const BASE: usize = 17;
    fn array(a: &Ast) -> &[GenericArg] {
        &a.generic_arg_lists
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<GenericArg> {
        a.generic_arg_lists.vec_mut()
    }
}

impl FlatArray<Bound> for Ast {
    const BASE: usize = 18;
    fn array(a: &Ast) -> &[Bound] {
        &a.bounds
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<Bound> {
        a.bounds.vec_mut()
    }
}

impl FlatArray<GenericParam> for Ast {
    const BASE: usize = 19;
    fn array(a: &Ast) -> &[GenericParam] {
        &a.generic_params
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<GenericParam> {
        a.generic_params.vec_mut()
    }
}

impl FlatArray<Ident> for Ast {
    const BASE: usize = 20;
    fn array(a: &Ast) -> &[Ident] {
        &a.ident_lists
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<Ident> {
        a.ident_lists.vec_mut()
    }
}

impl FlatArray<Attr> for Ast {
    const BASE: usize = 21;
    fn array(a: &Ast) -> &[Attr] {
        &a.attrs
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<Attr> {
        a.attrs.vec_mut()
    }
}

impl FlatArray<AsmOp> for Ast {
    const BASE: usize = 22;
    fn array(a: &Ast) -> &[AsmOp] {
        &a.asm_ops
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<AsmOp> {
        a.asm_ops.vec_mut()
    }
}

impl FlatArray<Param> for Ast {
    const BASE: usize = 25;
    fn array(a: &Ast) -> &[Param] {
        &a.params
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<Param> {
        a.params.vec_mut()
    }
}

impl FlatArray<FieldDef> for Ast {
    const BASE: usize = 26;
    fn array(a: &Ast) -> &[FieldDef] {
        &a.field_defs
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<FieldDef> {
        a.field_defs.vec_mut()
    }
}

impl FlatArray<Variant> for Ast {
    const BASE: usize = 27;
    fn array(a: &Ast) -> &[Variant] {
        &a.variants
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<Variant> {
        a.variants.vec_mut()
    }
}

impl FlatArray<UseTree> for Ast {
    const BASE: usize = 28;
    fn array(a: &Ast) -> &[UseTree] {
        &a.use_trees
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<UseTree> {
        a.use_trees.vec_mut()
    }
}

impl FlatArray<ItemId> for Ast {
    const BASE: usize = 29;
    fn array(a: &Ast) -> &[ItemId] {
        &a.item_lists
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<ItemId> {
        a.item_lists.vec_mut()
    }
}

impl FlatArray<MethodCallRow> for Ast {
    const BASE: usize = 31;
    fn array(a: &Ast) -> &[MethodCallRow] {
        &a.method_calls
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<MethodCallRow> {
        a.method_calls.vec_mut()
    }
}

impl FlatArray<ForRow> for Ast {
    const BASE: usize = 32;
    fn array(a: &Ast) -> &[ForRow] {
        &a.for_exprs
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<ForRow> {
        a.for_exprs.vec_mut()
    }
}

impl FlatArray<ClosureRow> for Ast {
    const BASE: usize = 33;
    fn array(a: &Ast) -> &[ClosureRow] {
        &a.closure_exprs
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<ClosureRow> {
        a.closure_exprs.vec_mut()
    }
}

impl FlatArray<StructRow> for Ast {
    const BASE: usize = 34;
    fn array(a: &Ast) -> &[StructRow] {
        &a.struct_exprs
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<StructRow> {
        a.struct_exprs.vec_mut()
    }
}

impl FlatArray<MacCall> for Ast {
    const BASE: usize = 35;
    fn array(a: &Ast) -> &[MacCall] {
        &a.mac_calls
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<MacCall> {
        a.mac_calls.vec_mut()
    }
}

impl FlatArray<WhileRow> for Ast {
    const BASE: usize = 36;
    fn array(a: &Ast) -> &[WhileRow] {
        &a.while_exprs
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<WhileRow> {
        a.while_exprs.vec_mut()
    }
}

impl FlatArray<LetStmt> for Ast {
    const BASE: usize = 37;
    fn array(a: &Ast) -> &[LetStmt] {
        &a.let_stmts
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<LetStmt> {
        a.let_stmts.vec_mut()
    }
}

impl FlatArray<AttrsStmt> for Ast {
    const BASE: usize = 38;
    fn array(a: &Ast) -> &[AttrsStmt] {
        &a.attrs_stmts
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<AttrsStmt> {
        a.attrs_stmts.vec_mut()
    }
}

impl FlatArray<UseItem> for Ast {
    const BASE: usize = 39;
    fn array(a: &Ast) -> &[UseItem] {
        &a.use_items
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<UseItem> {
        a.use_items.vec_mut()
    }
}

impl FlatArray<StructItem> for Ast {
    const BASE: usize = 40;
    fn array(a: &Ast) -> &[StructItem] {
        &a.struct_items
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<StructItem> {
        a.struct_items.vec_mut()
    }
}

impl FlatArray<UnionItem> for Ast {
    const BASE: usize = 41;
    fn array(a: &Ast) -> &[UnionItem] {
        &a.union_items
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<UnionItem> {
        a.union_items.vec_mut()
    }
}

impl FlatArray<EnumItem> for Ast {
    const BASE: usize = 42;
    fn array(a: &Ast) -> &[EnumItem] {
        &a.enum_items
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<EnumItem> {
        a.enum_items.vec_mut()
    }
}

impl FlatArray<TypeAliasItem> for Ast {
    const BASE: usize = 43;
    fn array(a: &Ast) -> &[TypeAliasItem] {
        &a.alias_items
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<TypeAliasItem> {
        a.alias_items.vec_mut()
    }
}

impl FlatArray<TraitItem> for Ast {
    const BASE: usize = 44;
    fn array(a: &Ast) -> &[TraitItem] {
        &a.trait_items
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<TraitItem> {
        a.trait_items.vec_mut()
    }
}

impl FlatArray<TraitAliasItem> for Ast {
    const BASE: usize = 45;
    fn array(a: &Ast) -> &[TraitAliasItem] {
        &a.trait_alias_items
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<TraitAliasItem> {
        a.trait_alias_items.vec_mut()
    }
}

impl FlatArray<ImplItem> for Ast {
    const BASE: usize = 46;
    fn array(a: &Ast) -> &[ImplItem] {
        &a.impl_items
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<ImplItem> {
        a.impl_items.vec_mut()
    }
}

impl FlatArray<ForeignModItem> for Ast {
    const BASE: usize = 47;
    fn array(a: &Ast) -> &[ForeignModItem] {
        &a.foreign_mods
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<ForeignModItem> {
        a.foreign_mods.vec_mut()
    }
}

impl FlatArray<Path> for Ast {
    const BASE: usize = 48;
    fn array(a: &Ast) -> &[Path] {
        &a.vis_paths
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<Path> {
        a.vis_paths.vec_mut()
    }
}

impl FlatArray<GenericBindingRow> for Ast {
    const BASE: usize = 49;
    fn array(a: &Ast) -> &[GenericBindingRow] {
        &a.generic_bindings
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<GenericBindingRow> {
        a.generic_bindings.vec_mut()
    }
}

impl FlatArray<GenericConstraintRow> for Ast {
    const BASE: usize = 50;
    fn array(a: &Ast) -> &[GenericConstraintRow] {
        &a.generic_constraints
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<GenericConstraintRow> {
        a.generic_constraints.vec_mut()
    }
}

impl FlatArray<ParenArgsRow> for Ast {
    const BASE: usize = 51;
    fn array(a: &Ast) -> &[ParenArgsRow] {
        &a.paren_args
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<ParenArgsRow> {
        a.paren_args.vec_mut()
    }
}

impl FlatArray<TupleStructPatRow> for Ast {
    const BASE: usize = 53;
    fn array(a: &Ast) -> &[TupleStructPatRow] {
        &a.tuple_struct_pats
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<TupleStructPatRow> {
        a.tuple_struct_pats.vec_mut()
    }
}

impl FlatArray<StructPatRow> for Ast {
    const BASE: usize = 54;
    fn array(a: &Ast) -> &[StructPatRow] {
        &a.struct_pats
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<StructPatRow> {
        a.struct_pats.vec_mut()
    }
}

impl FlatArray<PathSegOverflow> for Ast {
    const BASE: usize = 55;
    fn array(a: &Ast) -> &[PathSegOverflow] {
        &a.path_seg_overflow
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<PathSegOverflow> {
        a.path_seg_overflow.vec_mut()
    }
}

impl FlatArray<WherePred> for Ast {
    const BASE: usize = 30;
    fn array(a: &Ast) -> &[WherePred] {
        &a.where_preds
    }
    fn array_mut(a: &mut Ast) -> &mut Vec<WherePred> {
        a.where_preds.vec_mut()
    }
}

/// A path's segments: `len` consecutive entries of its tree's segment array from `lo`
/// (Ast::segs). A prefix of a path is a path (`SegList { lo, len: n }`).
/// The top bit of `n` is the path's leading `::` (Path::global), the next one marks a qualified
/// path `<T as Trait>::..`: its QSelf id is the `args` of the placeholder segment stored just
/// before the first segment (Ast::qself).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SegList {
    pub lo: u32,
    n: u32,
}

const GLOBAL_BIT: u32 = 1 << 31;
const QSELF_BIT: u32 = 1 << 30;
const LEN_MASK: u32 = !(GLOBAL_BIT | QSELF_BIT);

impl SegList {
    #[inline]
    pub fn new(lo: u32, len: u32, global: bool) -> SegList {
        SegList { lo, n: len | if global { GLOBAL_BIT } else { 0 } }
    }
    #[inline]
    pub fn len(&self) -> usize {
        (self.n & LEN_MASK) as usize
    }
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[inline]
    pub fn global(&self) -> bool {
        self.n & GLOBAL_BIT != 0
    }
    /// The path is `<T as Trait>::..` (its segment list is preceded by the QSelf placeholder).
    #[inline]
    pub fn has_qself(&self) -> bool {
        self.n & QSELF_BIT != 0
    }
    /// This list marked as qualified (a tree being built: the placeholder precedes `lo`).
    #[inline]
    pub fn with_qself(self) -> SegList {
        SegList { lo: self.lo, n: self.n | QSELF_BIT }
    }
    /// The same segments as a plain path (no `<T as Trait>` part).
    #[inline]
    pub fn without_qself(self) -> SegList {
        SegList { lo: self.lo, n: self.n & !QSELF_BIT }
    }
    /// The first `n` segments (a qualified path's prefix is qualified).
    #[inline]
    pub fn prefix(&self, n: usize) -> SegList {
        let len = (n as u32).min(self.len() as u32);
        SegList { lo: self.lo, n: len | (self.n & !LEN_MASK) }
    }
}

macro_rules! opt_id {
    ($(#[$m:meta])* $name:ident, $id:ident) => {
        $(#[$m])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name(pub u32);

        impl $name {
            pub const NONE: $name = $name(u32::MAX);
            #[inline]
            pub fn get(self) -> Option<$id> {
                if self.0 == u32::MAX { None } else { Some($id(self.0)) }
            }
            #[inline]
            pub fn from(v: Option<$id>) -> $name {
                v.map_or($name::NONE, |v| $name(v.0))
            }
            #[inline]
            pub fn is_some(self) -> bool {
                self.0 != u32::MAX
            }
            #[inline]
            pub fn is_none(self) -> bool {
                self.0 == u32::MAX
            }
            #[inline]
            pub fn map<U>(self, f: impl FnOnce($id) -> U) -> Option<U> {
                self.get().map(f)
            }
            #[inline]
            pub fn map_or<U>(self, d: U, f: impl FnOnce($id) -> U) -> U {
                self.get().map_or(d, f)
            }
        }
    };
}

opt_id!(
    /// An optional expression in 4 bytes (u32::MAX: none) -- keeps ExprKind at 32 bytes.
    OptExprId, ExprId
);
opt_id!(
    /// An optional type in 4 bytes (u32::MAX: none).
    OptTyId, TyId
);
opt_id!(
    /// An optional pattern in 4 bytes (u32::MAX: none).
    OptPatId, PatId
);
opt_id!(
    /// An optional block in 4 bytes (u32::MAX: none).
    OptBlockId, BlockId
);

/// An optional name (a label) in 8 bytes (lo == u32::MAX: none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptIdent(Ident);

impl OptIdent {
    pub const NONE: OptIdent = OptIdent(Ident { lo: u32::MAX, hi: u32::MAX });
    #[inline]
    pub fn get(self) -> Option<Ident> {
        if self.0.lo == u32::MAX {
            None
        } else {
            Some(self.0)
        }
    }
    #[inline]
    pub fn from(i: Option<Ident>) -> OptIdent {
        i.map_or(OptIdent::NONE, OptIdent)
    }
    #[inline]
    pub fn is_none(self) -> bool {
        self.0.lo == u32::MAX
    }
    #[inline]
    pub fn is_some(self) -> bool {
        self.0.lo != u32::MAX
    }
    #[inline]
    pub fn map<U>(self, f: impl FnOnce(Ident) -> U) -> Option<U> {
        self.get().map(f)
    }
}

/// A fn's or fn pointer type's ABI in 8 bytes: no `extern` (`get`: None), `extern` alone
/// (Some(None)) or `extern "abi"` (Some(Some(the string's span))).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptAbi(Ident);

impl OptAbi {
    /// no `extern`
    pub const NONE: OptAbi = OptAbi(Ident { lo: u32::MAX, hi: u32::MAX });
    /// `extern` without an ABI string
    pub const EXTERN: OptAbi = OptAbi(Ident { lo: u32::MAX, hi: 0 });
    #[inline]
    pub fn get(self) -> Option<Option<Ident>> {
        if self.0.lo != u32::MAX {
            Some(Some(self.0))
        } else if self.0.hi == 0 {
            Some(None)
        } else {
            None
        }
    }
    #[inline]
    pub fn from(a: Option<Option<Ident>>) -> OptAbi {
        match a {
            None => OptAbi::NONE,
            Some(None) => OptAbi::EXTERN,
            Some(Some(s)) => OptAbi(s),
        }
    }
    /// an `extern`, with or without a string
    #[inline]
    pub fn is_some(self) -> bool {
        self != OptAbi::NONE
    }
    #[inline]
    pub fn is_none(self) -> bool {
        self == OptAbi::NONE
    }
}

/// An optional token range in 8 bytes (lo == u32::MAX: none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OptTokRange(TokRange);

impl OptTokRange {
    pub const NONE: OptTokRange = OptTokRange(TokRange { lo: u32::MAX, hi: u32::MAX });
    #[inline]
    pub fn get(self) -> Option<TokRange> {
        if self.0.lo == u32::MAX { None } else { Some(self.0) }
    }
    #[inline]
    pub fn from(v: Option<TokRange>) -> OptTokRange {
        v.map_or(OptTokRange::NONE, OptTokRange)
    }
    #[inline]
    pub fn is_none(self) -> bool {
        self.0.lo == u32::MAX
    }
    #[inline]
    pub fn is_some(self) -> bool {
        self.0.lo != u32::MAX
    }
    #[inline]
    pub fn map<U>(self, f: impl FnOnce(TokRange) -> U) -> Option<U> {
        self.get().map(f)
    }
    #[inline]
    pub fn map_or<U>(self, d: U, f: impl FnOnce(TokRange) -> U) -> U {
        self.get().map_or(d, f)
    }
}

const _: () = assert!(std::mem::size_of::<OptTokRange>() == 8);

/// An optional compound value for same-build Pod tree rows, allowing niche optimization
/// (e.g. `Opt<SelfParam>` stays 12 bytes instead of 16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opt<T> {
    None,
    Some(T),
}

impl<T: Copy> Opt<T> {
    #[inline]
    pub fn get(self) -> Option<T> {
        match self {
            Opt::None => None,
            Opt::Some(v) => Some(v),
        }
    }
    #[inline]
    pub fn from(v: Option<T>) -> Opt<T> {
        match v {
            None => Opt::None,
            Some(v) => Opt::Some(v),
        }
    }
    #[inline]
    pub fn is_some(self) -> bool {
        matches!(self, Opt::Some(_))
    }
    #[inline]
    pub fn is_none(self) -> bool {
        matches!(self, Opt::None)
    }
    #[inline]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Option<U> {
        self.get().map(f)
    }
}

/// A path's `<T as Trait>` part: an index into its tree's Ast::qselfs (u32::MAX: none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QSelfId(pub u32);

impl QSelfId {
    pub const NONE: QSelfId = QSelfId(u32::MAX);
    #[inline]
    pub fn is_some(&self) -> bool {
        self.0 != u32::MAX
    }
    #[inline]
    pub fn is_none(&self) -> bool {
        self.0 == u32::MAX
    }
}

/// 12 bytes: segments (with the leading-`::` and qualified-self bits), the position.
#[derive(Debug, Clone, Copy)]
pub struct Path {
    pub segs: SegList,
    pub lo: u32,
}

impl Path {
    /// no `<T as Trait>` part
    #[inline]
    pub fn no_qself(&self) -> bool {
        !self.segs.has_qself()
    }
    /// `<T as Trait>::..` (Ast::qself has the part)
    #[inline]
    pub fn has_qself(&self) -> bool {
        self.segs.has_qself()
    }
    /// `::a::b`
    #[inline]
    pub fn global(&self) -> bool {
        self.segs.global()
    }
}

const _: () = assert!(std::mem::size_of::<Path>() == 12);

/// An optional `Path` in 12 bytes (lo == u32::MAX: none).
#[derive(Debug, Clone, Copy)]
pub struct OptPath(Path);

impl OptPath {
    pub const NONE: OptPath = OptPath(Path { segs: SegList { lo: 0, n: 0 }, lo: u32::MAX });
    #[inline]
    pub fn get(self) -> Option<Path> {
        if self.0.lo == u32::MAX { None } else { Some(self.0) }
    }
    #[inline]
    pub fn from(v: Option<Path>) -> OptPath {
        v.map_or(OptPath::NONE, OptPath)
    }
    #[inline]
    pub fn is_none(self) -> bool {
        self.0.lo == u32::MAX
    }
    #[inline]
    pub fn is_some(self) -> bool {
        self.0.lo != u32::MAX
    }
    #[inline]
    pub fn map<U>(self, f: impl FnOnce(Path) -> U) -> Option<U> {
        self.get().map(f)
    }
    #[inline]
    pub fn map_or<U>(self, d: U, f: impl FnOnce(Path) -> U) -> U {
        self.get().map_or(d, f)
    }
}

const _: () = assert!(std::mem::size_of::<OptPath>() == 12);

#[derive(Debug, Clone, Copy)]
pub struct QSelf {
    pub ty: TyId,
    /// `<T as Trait>`: the trait path; number of segments of `segs` belonging to it
    pub trait_path: OptPath,
}

const _: () = assert!(std::mem::size_of::<QSelf>() == 16);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum SegKind {
    Ident,
    SelfValue,
    SelfType,
    Super,
    Crate,
}

/// A segment's or method call's generic arguments: an index into its tree's
/// Ast::generic_args (u32::MAX: none).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenericArgsId(pub u32);

impl GenericArgsId {
    pub const NONE: GenericArgsId = GenericArgsId(u32::MAX);
    #[inline]
    pub fn is_some(&self) -> bool {
        self.0 != u32::MAX
    }
    #[inline]
    pub fn is_none(&self) -> bool {
        self.0 == u32::MAX
    }
}

/// A fn pointer type's signature: an index into its tree's Ast::fn_ptrs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FnPtrId(pub u32);

/// An item function signature: an index into its tree's Ast::fn_sigs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FnSigId(pub u32);

/// A use-tree path's child: an index into its tree's Ast::use_trees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UseTreeId(pub u32);

const SEG_KIND_SHIFT: u32 = 29;
const SEG_LEN_SHIFT: u32 = 21;
const SEG_LEN_MASK: u32 = 0xFF;
const SEG_ID_BITS: u32 = 21;
const SEG_ID_NONE: u32 = (1 << SEG_ID_BITS) - 1; // 0x1F_FFFF (2,097,151)
const SEG_OVERFLOW: u32 = 7;

/// Overflow row for rare `PathSeg`s where `name.hi < name.lo`, `name.hi - name.lo > 255`,
/// or `args >= 0x1F_FFFF` (and `args != u32::MAX`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct PathSegOverflow {
    pub name: Ident,
    pub kind_args: u32,   // top 3 bits = SegKind (0..=4), low 29 bits = args (0x1FFF_FFFF = NONE)
}

/// 8-byte path segment:
/// - Inline (`meta >> 29 != 7`, ordinary case):
///   `lo` = `name.lo`, `meta` = `(kind: 3b << 29) | (name_len: 8b << 21) | (args_or_none: 21b)`.
/// - Overflow (`meta >> 29 == 7`):
///   `lo` = global index in `Ast::path_seg_overflow` (`base[55] + idx`), `meta = SEG_OVERFLOW << 29`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct PathSeg {
    lo: u32,
    meta: u32,
}

impl PathSeg {
    #[inline]
    pub fn try_inline(kind: SegKind, name: Ident, args: GenericArgsId) -> Option<PathSeg> {
        let len = name.hi.checked_sub(name.lo)?;
        if len > 255 { return None; }
        let id = if args.0 == u32::MAX {
            SEG_ID_NONE
        } else if args.0 < SEG_ID_NONE {
            args.0
        } else {
            return None;
        };
        Some(PathSeg {
            lo: name.lo,
            meta: ((kind as u32) << SEG_KIND_SHIFT) | (len << SEG_LEN_SHIFT) | id,
        })
    }

    #[inline]
    pub fn is_overflow(self) -> bool {
        (self.meta >> SEG_KIND_SHIFT) == SEG_OVERFLOW
    }

    #[inline]
    pub(crate) fn overflow_index(self) -> u32 {
        debug_assert!(self.is_overflow());
        self.lo
    }

    #[inline]
    pub(crate) fn from_overflow(idx: u32) -> PathSeg {
        PathSeg { lo: idx, meta: SEG_OVERFLOW << SEG_KIND_SHIFT }
    }

    #[inline]
    pub fn inline_name(self) -> Option<Ident> {
        if self.is_overflow() { return None; }
        let len = (self.meta >> SEG_LEN_SHIFT) & SEG_LEN_MASK;
        Some(Ident { lo: self.lo, hi: self.lo + len })
    }

    #[inline]
    pub fn inline_kind(self) -> Option<SegKind> {
        match self.meta >> SEG_KIND_SHIFT {
            0 => Some(SegKind::Ident),
            1 => Some(SegKind::SelfValue),
            2 => Some(SegKind::SelfType),
            3 => Some(SegKind::Super),
            4 => Some(SegKind::Crate),
            _ => None,
        }
    }

    #[inline]
    pub fn inline_args(self) -> Option<GenericArgsId> {
        if self.is_overflow() { return None; }
        let id = self.meta & SEG_ID_NONE;
        Some(GenericArgsId(if id == SEG_ID_NONE { u32::MAX } else { id }))
    }
}

const _: () = assert!(std::mem::size_of::<PathSeg>() == 8);
const _: () = assert!(std::mem::size_of::<PathSegOverflow>() == 12);
const _: () = assert!(std::mem::size_of::<UseTree>() == 20);
const _: () = assert!(std::mem::size_of::<UseItem>() == 24);
const _: () = assert!(std::mem::size_of::<MethodCallRow>() == 16);

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct GenericBindingRow {
    pub name: Ident,
    pub args: GenericArgsId,
    pub ty: TyId,
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct GenericConstraintRow {
    pub name: Ident,
    pub args: GenericArgsId,
    pub bounds: List<Bound>,
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct ParenArgsRow {
    pub inputs: List<TyId>,
    pub ret: OptTyId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenericArgsKind {
    Angle(List<GenericArg>),
    /// `Fn(A, B) -> C`
    Paren(Row<ParenArgsRow>),
}

/// An angle list, or a parenthesized argument row tagged in the list length's high bit.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct GenericArgs {
    a: u32,
    b: u32,
}

impl GenericArgs {
    #[inline]
    pub const fn angle(list: List<GenericArg>) -> Self {
        let (a, b) = pack_list_flag(list, false);
        Self { a, b }
    }
    #[inline]
    pub const fn paren(row: Row<ParenArgsRow>) -> Self {
        Self { a: row.id, b: LIST_FLAG_BIT }
    }
    #[inline]
    pub fn kind(self) -> GenericArgsKind {
        if unpack_flag(self.b) {
            GenericArgsKind::Paren(Row::new(self.a))
        } else {
            GenericArgsKind::Angle(unpack_list(self.a, self.b))
        }
    }
}

impl std::fmt::Debug for GenericArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.kind().fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenericArgKind {
    Lifetime(Ident),
    Type(TyId),
    Const(ExprId),
    Binding(Row<GenericBindingRow>),
    Constraint(Row<GenericConstraintRow>),
}

const GARG_LIFETIME: u32 = 0;
const GARG_TYPE: u32 = 1;
const GARG_CONST: u32 = 2;
const GARG_BINDING: u32 = 3;
const GARG_CONSTRAINT: u32 = 4;

/// Image representation. Single-word payloads always clear the second word.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct GenericArg {
    tag: u32,
    a: u32,
    b: u32,
}

impl GenericArg {
    pub fn assoc_name(self, ast: &Ast) -> Option<Ident> {
        match self.kind() {
            GenericArgKind::Binding(row) => Some(ast.row(row).name),
            GenericArgKind::Constraint(row) => Some(ast.row(row).name),
            _ => None,
        }
    }

    /// The type written directly or as the right-hand side of an associated type binding.
    pub fn type_or_binding(self, ast: &Ast) -> Option<TyId> {
        match self.kind() {
            GenericArgKind::Type(ty) => Some(ty),
            GenericArgKind::Binding(row) => Some(ast.row(row).ty),
            _ => None,
        }
    }

    #[inline]
    pub const fn lifetime(id: Ident) -> Self {
        Self { tag: GARG_LIFETIME, a: id.lo, b: id.hi }
    }
    #[inline]
    pub const fn ty(id: TyId) -> Self {
        Self { tag: GARG_TYPE, a: id.0, b: 0 }
    }
    #[inline]
    pub const fn const_(id: ExprId) -> Self {
        Self { tag: GARG_CONST, a: id.0, b: 0 }
    }
    #[inline]
    pub const fn binding(row: Row<GenericBindingRow>) -> Self {
        Self { tag: GARG_BINDING, a: row.id, b: 0 }
    }
    #[inline]
    pub const fn constraint(row: Row<GenericConstraintRow>) -> Self {
        Self { tag: GARG_CONSTRAINT, a: row.id, b: 0 }
    }
    #[inline]
    pub fn kind(self) -> GenericArgKind {
        match self.tag {
            GARG_LIFETIME => GenericArgKind::Lifetime(Ident { lo: self.a, hi: self.b }),
            GARG_TYPE => GenericArgKind::Type(TyId(self.a)),
            GARG_CONST => GenericArgKind::Const(ExprId(self.a)),
            GARG_BINDING => GenericArgKind::Binding(Row::new(self.a)),
            GARG_CONSTRAINT => GenericArgKind::Constraint(Row::new(self.a)),
            t => unreachable!("invalid GenericArg tag {t}"),
        }
    }
}

impl std::fmt::Debug for GenericArg {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        self.kind().fmt(f)
    }
}

const _: () = assert!(std::mem::size_of::<GenericBindingRow>() == 16);
const _: () = assert!(std::mem::size_of::<GenericConstraintRow>() == 20);
const _: () = assert!(std::mem::size_of::<ParenArgsRow>() == 12);
const _: () = assert!(std::mem::size_of::<GenericArgs>() == 8);
const _: () = assert!(std::mem::size_of::<GenericArg>() == 12);

#[derive(Debug, Clone, Copy)]
pub enum Bound {
    Lifetime(Ident),
    Trait {
        hrtb: List<GenericParam>,
        maybe: bool,
        konst: bool,
        /// `async Fn()` (async_trait_bounds)
        async_: bool,
        path: Path,
    },
    /// `use<'a, T>` precise capture
    Use(GenericArgsId),
}

#[derive(Debug, Clone, Copy)]
pub struct GenericParam {
    pub attrs: List<Attr>,
    pub name: Ident,
    pub kind: GenericParamKind,
}

#[derive(Debug, Clone, Copy)]
pub enum GenericParamKind {
    Lifetime(List<Ident>),
    Type(List<Bound>, OptTyId),
    Const(TyId, OptExprId),
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Generics {
    pub params: List<GenericParam>,
    pub where_: List<WherePred>,
}

#[derive(Debug, Clone, Copy)]
pub enum WherePred {
    Bound {
        hrtb: List<GenericParam>,
        ty: TyId,
        bounds: List<Bound>,
    },
    Lifetime(Ident, List<Ident>),
}

// ---------------------------------------------------------------- types

#[derive(Debug, Clone, Copy)]
pub enum Ty {
    Path(Path),
    Ref(bool, OptIdent, TyId),
    Ptr(bool, TyId),
    Slice(TyId),
    Array(TyId, ExprId),
    Tuple(List<TyId>),
    Fn(FnPtrId),
    Never,
    Infer,
    ImplTrait(List<Bound>),
    DynTrait(List<Bound>, bool),
    Paren(TyId),
    Mac(Row<MacCall>),
    /// `Self` inside impls is a path; this is the implicit `self` type of `&self`
    ImplicitSelf,
    CVarArgs,
}

// Macro calls and the two constructor pattern payloads live in row arenas.
const _: () = assert!(std::mem::size_of::<Ty>() == 16);
const _: () = assert!(std::mem::size_of::<Pat>() == 16);
const _: () = assert!(std::mem::size_of::<TupleStructPatRow>() == 20);
const _: () = assert!(std::mem::size_of::<StructPatRow>() == 20);

#[derive(Debug, Clone, Copy)]
pub struct FnPtr {
    pub hrtb: List<GenericParam>,
    pub unsafe_: bool,
    /// `extern` / `extern "abi"`: Some(abi string, if written)
    pub abi: OptAbi,
    pub params: List<TyId>,
    pub ret: OptTyId,
    pub variadic: bool,
}

// ---------------------------------------------------------------- patterns

#[derive(Debug, Clone, Copy)]
pub enum Pat {
    Wild,
    Rest,
    Ident {
        by_ref: bool,
        mutbl: bool,
        name: Ident,
        sub: OptPatId,
    },
    Lit(ExprId),
    Range(OptExprId, OptExprId, bool),
    Path(Path),
    TupleStruct(Row<TupleStructPatRow>),
    Struct(Row<StructPatRow>),
    Tuple(List<PatId>),
    Slice(List<PatId>),
    Ref(bool, PatId),
    Or(List<PatId>),
    Paren(PatId),
    Box(PatId),
    Mac(Row<MacCall>),
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct TupleStructPatRow {
    pub path: Path,
    pub fields: List<PatId>,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct StructPatRow {
    pub path: Path,
    fields_lo: u32,
    fields_len_rest: u32, // bit 31 = `rest`
}

impl StructPatRow {
    #[inline]
    pub const fn new(rest: bool, path: Path, fields: List<FieldPat>) -> StructPatRow {
        let (fields_lo, fields_len_rest) = pack_list_flag(fields, rest);
        StructPatRow { path, fields_lo, fields_len_rest }
    }
    #[inline] pub fn fields(&self) -> List<FieldPat> { unpack_list(self.fields_lo, self.fields_len_rest) }
    #[inline] pub fn rest(&self) -> bool { unpack_flag(self.fields_len_rest) }
    #[inline]
    pub fn set_fields(&mut self, fields: List<FieldPat>) {
        let (lo, len_rest) = pack_list_flag(fields, self.rest());
        self.fields_lo = lo;
        self.fields_len_rest = len_rest;
    }
}

impl std::fmt::Debug for StructPatRow {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("StructPatRow")
            .field("path", &self.path)
            .field("fields", &self.fields())
            .field("rest", &self.rest())
            .finish()
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct FieldPat {
    attrs_lo: u32,
    attrs_len_shorthand: u32, // bit 31 = `shorthand`
    pub name: Ident,
    pub pat: PatId,
}
impl FieldPat {
    #[inline]
    pub const fn new(attrs: List<Attr>, name: Ident, pat: PatId, shorthand: bool) -> FieldPat {
        let (attrs_lo, attrs_len_shorthand) = pack_list_flag(attrs, shorthand);
        FieldPat { attrs_lo, attrs_len_shorthand, name, pat }
    }
    #[inline] pub fn attrs(&self) -> List<Attr> { unpack_list(self.attrs_lo, self.attrs_len_shorthand) }
    #[inline] pub fn is_shorthand(&self) -> bool { unpack_flag(self.attrs_len_shorthand) }
}

impl std::fmt::Debug for FieldPat {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("FieldPat")
            .field("attrs", &self.attrs())
            .field("name", &self.name)
            .field("pat", &self.pat)
            .field("shorthand", &self.is_shorthand())
            .finish()
    }
}

// ---------------------------------------------------------------- expressions

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    And,
    Or,
    BitXor,
    BitAnd,
    BitOr,
    Shl,
    Shr,
    Eq,
    Lt,
    Le,
    Ne,
    Ge,
    Gt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    Deref,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LitKind {
    Int,
    Float,
    Str,
    ByteStr,
    CStr,
    RawStr,
    Char,
    Byte,
    Bool(bool),
}

#[derive(Debug, Clone, Copy)]
pub struct MacCall {
    pub path: Path,
    pub delim: u8,
    /// tokens between the delimiters
    pub toks: TokRange,
    /// index into `Ast::mac_args` for built-in macros whose arguments were parsed
    pub args: u32,
}

pub const NO_MAC_ARGS: u32 = u32::MAX;

/// Parsed arguments of a built-in macro (format family, assert*, vec!, matches!).
#[derive(Debug, Clone, Copy)]
pub struct MacArgs {
    pub exprs: List<ExprId>,
    /// `vec![x; n]`
    pub repeat: bool,
    /// `matches!(e, pat if guard)`
    pub pat: OptPatId,
    pub guard: OptExprId,
    /// `asm!`: the operands and options; the template strings are `exprs[..asm.templates]`
    pub asm: Opt<AsmArgs>,
}

/// Operands of an `asm!` (Reference inline-assembly.md [asm.syntax]).
#[derive(Debug, Clone, Copy)]
pub struct AsmArgs {
    /// how many leading `exprs` are template string literals
    pub templates: u32,
    pub ops: List<AsmOp>,
    /// ASM_* option bits
    pub options: u32,
}

pub const ASM_NORETURN: u32 = 1;
pub const ASM_RAW: u32 = 2;
pub const ASM_ATT_SYNTAX: u32 = 4;
pub const ASM_NOMEM: u32 = 8;
pub const ASM_READONLY: u32 = 16;
pub const ASM_PURE: u32 = 32;
pub const ASM_PRESERVES_FLAGS: u32 = 64;
pub const ASM_NOSTACK: u32 = 128;
pub const ASM_MAY_UNWIND: u32 = 256;
/// `clobber_abi("C")` / `"system"` / `"efiapi"` (the target's C convention)
pub const ASM_CLOBBER_C: u32 = 1 << 16;
/// `clobber_abi("sysv64")`
pub const ASM_CLOBBER_SYSV64: u32 = 1 << 17;
/// `clobber_abi("win64")`
pub const ASM_CLOBBER_WIN64: u32 = 1 << 18;
/// an ABI `clobber_abi` names that is none of these (an error when the block is checked)
pub const ASM_CLOBBER_UNKNOWN: u32 = 1 << 19;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsmDir {
    In,
    Out,
    LateOut,
    InOut,
    InLateOut,
    Const,
    Sym,
    /// `label <block>`: the block runs when the template jumps to this operand
    Label,
}

#[derive(Debug, Clone, Copy)]
pub struct AsmOp {
    /// `name = ...`
    pub name: OptIdent,
    pub dir: AsmDir,
    /// the register class (`reg`) or, when `explicit`, the register's string literal token
    pub reg: Ident,
    pub explicit: bool,
    /// in / inout input / const value / sym path expression
    pub input: OptExprId,
    /// out / inout output place; None for `_`
    pub output: OptExprId,
}

#[derive(Debug, Clone, Copy)]
pub struct Arm {
    pub attrs: List<Attr>,
    pub pat: PatId,
    pub guard: OptExprId,
    pub body: ExprId,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct FieldExpr {
    attrs_lo: u32,
    attrs_len_shorthand: u32, // bit 31 = `shorthand`
    pub name: Ident,
    pub expr: ExprId,
}
impl FieldExpr {
    #[inline]
    pub const fn new(attrs: List<Attr>, name: Ident, expr: ExprId, shorthand: bool) -> FieldExpr {
        let (attrs_lo, attrs_len_shorthand) = pack_list_flag(attrs, shorthand);
        FieldExpr { attrs_lo, attrs_len_shorthand, name, expr }
    }
    #[inline] pub fn attrs(&self) -> List<Attr> { unpack_list(self.attrs_lo, self.attrs_len_shorthand) }
    #[inline] pub fn is_shorthand(&self) -> bool { unpack_flag(self.attrs_len_shorthand) }
}

impl std::fmt::Debug for FieldExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("FieldExpr")
            .field("attrs", &self.attrs())
            .field("name", &self.name)
            .field("expr", &self.expr)
            .field("shorthand", &self.is_shorthand())
            .finish()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ClosureParam {
    pub attrs: List<Attr>,
    pub pat: PatId,
    pub ty: OptTyId,
}

/// `recv.name::<turbofish>(args)` without the receiver.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct MethodCallRow {
    pub seg: PathSeg,
    pub args: List<ExprId>,
}

/// `'label: while cond body`
#[derive(Debug, Clone, Copy)]
pub struct WhileRow {
    pub cond: ExprId,
    pub body: BlockId,
    pub label: OptIdent,
}

/// `'label: for pat in iter body`
#[derive(Debug, Clone, Copy)]
pub struct ForRow {
    pub pat: PatId,
    pub iter: ExprId,
    pub body: BlockId,
    pub label: OptIdent,
}

#[derive(Debug, Clone, Copy)]
pub struct ClosureRow {
    pub is_move: bool,
    pub is_async: bool,
    /// `static || ..` (coroutine syntax)
    pub is_static: bool,
    pub params: List<ClosureParam>,
    pub ret: OptTyId,
    pub body: ExprId,
    /// `#[rustc_inherit_overflow_checks]` on the closure: its body checks overflow as the program does
    pub inherit_overflow_checks: bool,
}

/// `S { fields, ..base }`; `rest`: a bare `..` (rustc default_field_values: the omitted fields
/// take their declared defaults)
#[derive(Clone, Copy)]
#[repr(C)]
pub struct StructRow {
    pub path: Path,
    fields_lo: u32,
    fields_len_rest: u32, // bit 31 = `rest`
    pub base: OptExprId,
}
impl StructRow {
    #[inline]
    pub const fn new(path: Path, fields: List<FieldExpr>, base: OptExprId, rest: bool) -> StructRow {
        let (fields_lo, fields_len_rest) = pack_list_flag(fields, rest);
        StructRow { path, fields_lo, fields_len_rest, base }
    }
    #[inline] pub fn fields(&self) -> List<FieldExpr> { unpack_list(self.fields_lo, self.fields_len_rest) }
    #[inline] pub fn rest(&self) -> bool { unpack_flag(self.fields_len_rest) }
    #[inline]
    pub fn set_fields(&mut self, fields: List<FieldExpr>) {
        let (lo, len_rest) = pack_list_flag(fields, self.rest());
        self.fields_lo = lo;
        self.fields_len_rest = len_rest;
    }
}

impl std::fmt::Debug for StructRow {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("StructRow")
            .field("path", &self.path)
            .field("fields", &self.fields())
            .field("base", &self.base)
            .field("rest", &self.rest())
            .finish()
    }
}

#[derive(Debug, Clone, Copy)]
pub enum ExprKind {
    Lit(LitKind),
    Path(Path),
    Unary(UnOp, ExprId),
    Binary(BinOp, ExprId, ExprId),
    Assign(ExprId, ExprId),
    AssignOp(BinOp, ExprId, ExprId),
    Call(ExprId, List<ExprId>),
    /// the receiver and the call's row (name, turbofish, arguments)
    MethodCall(ExprId, Row<MethodCallRow>),
    Field(ExprId, Ident),
    TupleField(ExprId, u32),
    Index(ExprId, ExprId),
    AddrOf(bool, bool, ExprId), // (raw, mut, expr)
    Cast(ExprId, TyId),
    Block(BlockId, OptIdent),
    Unsafe(BlockId),
    /// `async { }` / `async move { }` / an async closure's body (ASYNC_*)
    Async(u8, BlockId),
    ConstBlock(BlockId),
    /// `try { }` (feature `try_blocks`): its `?`s go to it, and its value is `Try::from_output` of
    /// the block's
    TryBlock(BlockId),
    If(ExprId, BlockId, OptExprId),
    Let(PatId, ExprId),
    Match(ExprId, List<Arm>),
    While(Row<WhileRow>),
    Loop(BlockId, OptIdent),
    For(Row<ForRow>),
    Break(OptIdent, OptExprId),
    Continue(OptIdent),
    Return(OptExprId),
    Closure(Row<ClosureRow>),
    Tuple(List<ExprId>),
    Array(List<ExprId>),
    Repeat(ExprId, ExprId),
    Struct(Row<StructRow>),
    Range(OptExprId, OptExprId, bool),
    Try(ExprId),
    Await(ExprId),
    Mac(Row<MacCall>),
    Paren(ExprId),
    Underscore,
    Yield(OptExprId),
    Box(ExprId),
}

#[derive(Debug, Clone, Copy)]
pub struct Expr {
    pub kind: ExprKind,
    pub lo: u32,
    pub hi: u32,
}

// Expr used to be 44 bytes (ExprKind 36); the big, rare payloads live in rows, labels and optional ids are 8 / 4 bytes.
const _: () = assert!(std::mem::size_of::<ExprKind>() == 16);
const _: () = assert!(std::mem::size_of::<Expr>() == 24);

/// `let pat: ty = init else { else_ };`
#[derive(Clone, Copy)]
#[repr(C)]
pub struct LetStmt {
    attrs_lo: u32,
    attrs_len_super: u32, // bit 31 = `super_`
    pub pat: PatId,
    pub ty: OptTyId,
    pub init: OptExprId,
    pub else_: OptBlockId,
}
impl LetStmt {
    #[inline]
    pub const fn new(attrs: List<Attr>, pat: PatId, ty: OptTyId, init: OptExprId, else_: OptBlockId, super_: bool) -> LetStmt {
        let (attrs_lo, attrs_len_super) = pack_list_flag(attrs, super_);
        LetStmt { attrs_lo, attrs_len_super, pat, ty, init, else_ }
    }
    #[inline] pub fn attrs(&self) -> List<Attr> { unpack_list(self.attrs_lo, self.attrs_len_super) }
    #[inline] pub fn is_super(&self) -> bool { unpack_flag(self.attrs_len_super) }
}

impl std::fmt::Debug for LetStmt {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("LetStmt")
            .field("attrs", &self.attrs())
            .field("pat", &self.pat)
            .field("ty", &self.ty)
            .field("init", &self.init)
            .field("else_", &self.else_)
            .field("super_", &self.is_super())
            .finish()
    }
}

/// An expression statement with outer attributes (`Stmt::Attrs`).
#[derive(Clone, Copy)]
#[repr(C)]
pub struct AttrsStmt {
    attrs_lo: u32,
    attrs_len_semi: u32, // bit 31 = `semi`
    pub expr: ExprId,
}
impl AttrsStmt {
    #[inline]
    pub const fn new(attrs: List<Attr>, expr: ExprId, semi: bool) -> AttrsStmt {
        let (attrs_lo, attrs_len_semi) = pack_list_flag(attrs, semi);
        AttrsStmt { attrs_lo, attrs_len_semi, expr }
    }
    #[inline] pub fn attrs(&self) -> List<Attr> { unpack_list(self.attrs_lo, self.attrs_len_semi) }
    #[inline] pub fn semi(&self) -> bool { unpack_flag(self.attrs_len_semi) }
}

impl std::fmt::Debug for AttrsStmt {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("AttrsStmt")
            .field("attrs", &self.attrs())
            .field("expr", &self.expr)
            .field("semi", &self.semi())
            .finish()
    }
}

/// 8 bytes: a `let` and an attributed expression statement are rows (Stmt used to be 36).
#[derive(Debug, Clone, Copy)]
pub enum Stmt {
    Let(Row<LetStmt>),
    Item(ItemId),
    Expr(bool, ExprId),
    /// an expression statement (`Stmt::Expr(semi, expr)`) with outer attributes; program
    /// loading strips it by its `#[cfg]` (keeping the statement or dropping it), so later
    /// passes never see it
    Attrs(Row<AttrsStmt>),
    Empty,
}

const _: () = assert!(std::mem::size_of::<Stmt>() == 8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct BlockAttrsRow {
    pub block: BlockId,
    pub attrs: List<Attr>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Block {
    stmts_lo: u32,
    stmts_len_attrs: u32, // bit 31 = `has_attrs`, bits 30..0 = `stmts.len`
    pub lo: u32,
    pub hi: u32,
}

impl Block {
    #[inline]
    pub const fn new(stmts: List<Stmt>, has_attrs: bool, lo: u32, hi: u32) -> Block {
        let (stmts_lo, stmts_len_attrs) = pack_list_flag(stmts, has_attrs);
        Block { stmts_lo, stmts_len_attrs, lo, hi }
    }
    #[inline] pub fn stmts(&self) -> List<Stmt> { unpack_list(self.stmts_lo, self.stmts_len_attrs) }
    #[inline] pub fn has_attrs(&self) -> bool { unpack_flag(self.stmts_len_attrs) }
    #[inline]
    pub fn set_stmts(&mut self, stmts: List<Stmt>) {
        let (lo, lf) = pack_list_flag(stmts, self.has_attrs());
        self.stmts_lo = lo;
        self.stmts_len_attrs = lf;
    }
}

impl std::fmt::Debug for Block {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("Block")
            .field("stmts", &self.stmts())
            .field("has_attrs", &self.has_attrs())
            .field("lo", &self.lo)
            .field("hi", &self.hi)
            .finish()
    }
}

const _: () = assert!(std::mem::size_of::<Block>() == 16);
const _: () = assert!(std::mem::size_of::<BlockAttrsRow>() == 12);

// ---------------------------------------------------------------- items

#[derive(Clone, Copy)]
pub struct Item {
    /// arena ranges [expr_lo, expr_hi, pat_lo, pat_hi) covering everything parsed for this item
    pub ranges: [u32; 4],
    pub attrs: List<Attr>,
    /// Low 31 bits: `Vis`; bit 31: `default_` specialization keyword.
    vis_flags: u32,
    pub name: Ident,
    pub kind: ItemKind,
    pub lo: u32,
    pub hi: u32,
}

impl Item {
    #[inline]
    pub fn new(
        default_: bool,
        ranges: [u32; 4],
        attrs: List<Attr>,
        vis: Vis,
        name: Ident,
        kind: ItemKind,
        lo: u32,
        hi: u32,
    ) -> Item {
        Item {
            ranges,
            attrs,
            vis_flags: vis.raw() | if default_ { ITEM_DEFAULT_BIT } else { 0 },
            name,
            kind,
            lo,
            hi,
        }
    }
    #[inline]
    pub fn vis(&self) -> Vis { Vis(self.vis_flags & !ITEM_DEFAULT_BIT) }
    #[inline]
    pub fn is_default(&self) -> bool { self.vis_flags & ITEM_DEFAULT_BIT != 0 }
}

impl std::fmt::Debug for Item {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("Item")
            .field("default_", &self.is_default())
            .field("ranges", &self.ranges)
            .field("attrs", &self.attrs)
            .field("vis", &self.vis())
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("lo", &self.lo)
            .field("hi", &self.hi)
            .finish()
    }
}

const _: () = assert!(std::mem::size_of::<Vis>() == 4);
const _: () = assert!(std::mem::size_of::<Item>() == 60);
const _: () = assert!(std::mem::size_of::<FieldDef>() == 36);

#[derive(Debug, Clone, Copy)]
pub struct Param {
    pub attrs: List<Attr>,
    pub pat: PatId,
    pub ty: TyId,
}

#[derive(Debug, Clone, Copy)]
pub enum SelfParam {
    Value(bool),                // self / mut self
    Ref(OptIdent, bool),   // &'a mut self
    Typed(bool, TyId),          // mut self: Box<Self>
}

#[derive(Debug, Clone, Copy)]
pub struct FnSig {
    pub konst: bool,
    pub asyncness: bool,
    pub unsafe_: bool,
    pub abi: OptAbi, // extern / extern "C"
    pub generics: Generics,
    pub self_param: Opt<SelfParam>,
    pub self_param_pos: u32, // receiver token position (0 when absent)
    pub params: List<Param>,
    pub variadic: bool,
    pub ret: OptTyId,
    /// lazy-body parse mode: the unparsed body's token range (inside the braces)
    pub lazy_body: OptTokRange,
}

const _: () = assert!(std::mem::size_of::<Opt<SelfParam>>() == 12);
const _: () = assert!(std::mem::size_of::<FnSig>() == 64);

#[derive(Debug, Clone, Copy)]
pub struct FieldDef {
    pub attrs: List<Attr>,
    pub vis: Vis,
    pub name: OptIdent,
    pub ty: TyId,
    pub default: OptExprId,
    /// source range of the field's type (the default's anonymous const is written with it)
    pub ty_span: (u32, u32),
}

#[derive(Debug, Clone, Copy)]
pub enum VariantData {
    Unit,
    Tuple(List<FieldDef>),
    Struct(List<FieldDef>),
}

#[derive(Debug, Clone, Copy)]
pub struct Variant {
    pub attrs: List<Attr>,
    pub name: Ident,
    pub data: VariantData,
    pub disc: OptExprId,
}

#[derive(Debug, Clone, Copy)]
pub enum UseTree {
    Path(PathSeg, UseTreeId),
    Name(PathSeg, OptIdent), // rename; `as _` -> Some(ident "_")
    Glob,
    Group(List<UseTree>),
}

/// `use tree;` (global: a leading `::`)
#[derive(Debug, Clone, Copy)]
pub struct UseItem {
    pub global: bool,
    pub tree: UseTree,
}

#[derive(Debug, Clone, Copy)]
pub struct StructItem {
    pub generics: Generics,
    pub data: VariantData,
}

#[derive(Debug, Clone, Copy)]
pub struct UnionItem {
    pub generics: Generics,
    pub fields: List<FieldDef>,
}

#[derive(Debug, Clone, Copy)]
pub struct EnumItem {
    pub generics: Generics,
    pub variants: List<Variant>,
}

#[derive(Debug, Clone, Copy)]
pub struct TypeAliasItem {
    pub generics: Generics,
    pub bounds: List<Bound>,
    pub ty: OptTyId,
}

#[derive(Debug, Clone, Copy)]
pub struct TraitItem {
    pub unsafe_: bool,
    pub auto: bool,
    pub generics: Generics,
    pub supers: List<Bound>,
    pub items: List<ItemId>,
}

#[derive(Debug, Clone, Copy)]
pub struct TraitAliasItem {
    pub generics: Generics,
    pub bounds: List<Bound>,
}

#[derive(Debug, Clone, Copy)]
pub struct ImplItem {
    pub unsafe_: bool,
    /// the `unsafe impl TrivialClone` the front's builtin derive(Clone) makes for a Copy type
    pub builtin_derive: bool,
    pub default_: bool,
    pub generics: Generics,
    pub negative: bool,
    pub trait_: OptPath,
    pub self_ty: TyId,
    pub items: List<ItemId>,
}

#[derive(Debug, Clone, Copy)]
pub struct ForeignModItem {
    pub abi: OptIdent,
    pub items: List<ItemId>,
    /// `unsafe extern { .. }` (a u32 keeps the row free of padding: it is a Pod image row)
    pub unsafe_: u32,
}

/// An item's kind in 16 bytes: the kinds with generics or other big payloads keep them in a row
/// of their own array (an Item used to be 116 bytes, its ItemKind 56).
#[derive(Debug, Clone, Copy)]
pub enum ItemKind {
    Use(Row<UseItem>),
    ExternCrate(OptIdent),
    Fn(FnSigId, OptBlockId, bool), // bool: `default fn`
    Struct(Row<StructItem>),
    Union(Row<UnionItem>),
    Enum(Row<EnumItem>),
    TypeAlias(Row<TypeAliasItem>),
    Const(OptTyId, OptExprId),
    Static(bool, TyId, OptExprId),
    Trait(Row<TraitItem>),
    TraitAlias(Row<TraitAliasItem>),
    Impl(Row<ImplItem>),
    Mod(Opt<List<ItemId>>),
    ForeignMod(Row<ForeignModItem>),
    MacroRules(TokRange),
    Mac(Row<MacCall>),
}

const _: () = assert!(std::mem::size_of::<ItemKind>() == 16);

const _: () = assert!(std::mem::size_of::<LetStmt>() == 24);
const _: () = assert!(std::mem::size_of::<FieldExpr>() == 20);
const _: () = assert!(std::mem::size_of::<FieldPat>() == 20);
const _: () = assert!(std::mem::size_of::<AttrsStmt>() == 12);
const _: () = assert!(std::mem::size_of::<StructRow>() == 24);
const _: () = assert!(std::mem::size_of::<ImplItem>() == 44);

/// Number of id ranges a tree has (Ast::base / Ast::ends).
pub const ARENAS: usize = 56;

/// The features whose syntax the parser records in `Ast::gated_syntax`.
pub const GATED_SYNTAX: &[&str] = &["default_field_values", "async_trait_bounds", "stmt_expr_attributes", "closure_track_caller", "coroutines"];

/// Where a tree being built stood (Ast::mark), for Ast::undo_to.
#[derive(Debug, Clone, Copy)]
pub struct AstMark {
    ends: [u32; ARENAS],
    root_attrs: usize,
    root_items: usize,
    stmt_attrs: usize,
    gated_syntax: usize,
}

/// Ast::base (an array of more than 32 entries has no Default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bases(pub [u32; ARENAS]);

impl Default for Bases {
    fn default() -> Self {
        Bases([0; ARENAS])
    }
}
impl std::ops::Deref for Bases {
    type Target = [u32; ARENAS];
    #[inline]
    fn deref(&self) -> &[u32; ARENAS] {
        &self.0
    }
}
impl std::ops::DerefMut for Bases {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u32; ARENAS] {
        &mut self.0
    }
}
impl From<[u32; ARENAS]> for Bases {
    fn from(b: [u32; ARENAS]) -> Bases {
        Bases(b)
    }
}

#[derive(Debug, Default)]
pub struct Ast {
    pub exprs: crate::arena::Arena<Expr>,
    pub pats: crate::arena::Arena<Pat>,
    pub tys: crate::arena::Arena<Ty>,
    pub items: crate::arena::Arena<Item>,
    pub blocks: crate::arena::Arena<Block>,
    pub root_attrs: crate::arena::Arena<Attr>,
    pub root_items: crate::arena::Arena<ItemId>,
    pub mac_args: crate::arena::Arena<MacArgs>,
    /// every path's segments (Path::segs indexes it)
    pub path_segs: crate::arena::Arena<PathSeg>,
    /// every block's statements (Block::stmts)
    pub stmts: crate::arena::Arena<Stmt>,
    /// child lists of nodes (call / tuple / array elements, patterns, types, struct literal
    /// fields, match arms, closure params, struct pattern fields)
    pub expr_lists: crate::arena::Arena<ExprId>,
    pub pat_lists: crate::arena::Arena<PatId>,
    pub ty_lists: crate::arena::Arena<TyId>,
    pub field_exprs: crate::arena::Arena<FieldExpr>,
    pub arms: crate::arena::Arena<Arm>,
    pub closure_params: crate::arena::Arena<ClosureParam>,
    pub field_pats: crate::arena::Arena<FieldPat>,
    /// the `<T as Trait>` parts of paths (Ast::qself: the id sits in the placeholder segment before the path's segments)
    pub qselfs: crate::arena::Arena<QSelf>,
    /// generic arguments of path segments and method calls (Ast::seg_args, GenericArgsId)
    pub generic_args: crate::arena::Arena<GenericArgs>,
    /// fn pointer types' signatures (Ty::Fn)
    pub fn_ptrs: crate::arena::Arena<FnPtr>,
    /// lists: generic arguments, bounds, generic params (hrtb and item generics' bounds),
    /// lifetimes (lifetime params' bounds), attributes of body-level nodes and generic params,
    /// asm! operands
    pub generic_arg_lists: crate::arena::Arena<GenericArg>,
    pub bounds: crate::arena::Arena<Bound>,
    pub generic_params: crate::arena::Arena<GenericParam>,
    pub ident_lists: crate::arena::Arena<Ident>,
    pub attrs: crate::arena::Arena<Attr>,
    pub asm_ops: crate::arena::Arena<AsmOp>,
    /// Item signatures and children (all position-independent, including use-tree edges).
    pub fn_sigs: crate::arena::Arena<FnSig>,
    pub params: crate::arena::Arena<Param>,
    pub field_defs: crate::arena::Arena<FieldDef>,
    pub variants: crate::arena::Arena<Variant>,
    pub use_trees: crate::arena::Arena<UseTree>,
    pub item_lists: crate::arena::Arena<ItemId>,
    pub where_preds: crate::arena::Arena<WherePred>,
    /// the big, rare payloads of expression nodes (ExprKind::MethodCall / For / Closure / Struct
    /// / Mac): Row<T> indexes them
    pub method_calls: crate::arena::Arena<MethodCallRow>,
    pub for_exprs: crate::arena::Arena<ForRow>,
    pub closure_exprs: crate::arena::Arena<ClosureRow>,
    pub struct_exprs: crate::arena::Arena<StructRow>,
    pub mac_calls: crate::arena::Arena<MacCall>,
    pub while_exprs: crate::arena::Arena<WhileRow>,
    pub let_stmts: crate::arena::Arena<LetStmt>,
    pub attrs_stmts: crate::arena::Arena<AttrsStmt>,
    /// the big payloads of item kinds (ItemKind::Struct / Impl / ..) and `pub(in path)` paths
    pub use_items: crate::arena::Arena<UseItem>,
    pub struct_items: crate::arena::Arena<StructItem>,
    pub union_items: crate::arena::Arena<UnionItem>,
    pub enum_items: crate::arena::Arena<EnumItem>,
    pub alias_items: crate::arena::Arena<TypeAliasItem>,
    pub trait_items: crate::arena::Arena<TraitItem>,
    pub trait_alias_items: crate::arena::Arena<TraitAliasItem>,
    pub impl_items: crate::arena::Arena<ImplItem>,
    pub foreign_mods: crate::arena::Arena<ForeignModItem>,
    pub vis_paths: crate::arena::Arena<Path>,
    pub generic_bindings: crate::arena::Arena<GenericBindingRow>,
    pub generic_constraints: crate::arena::Arena<GenericConstraintRow>,
    pub paren_args: crate::arena::Arena<ParenArgsRow>,
    pub block_attrs: crate::arena::Arena<BlockAttrsRow>,
    pub tuple_struct_pats: crate::arena::Arena<TupleStructPatRow>,
    pub struct_pats: crate::arena::Arena<StructPatRow>,
    pub path_seg_overflow: crate::arena::Arena<PathSegOverflow>,
    /// lint-level attributes (`#[allow(..)]` ..) of expression statements: cfg stripping drops the
    /// statement wrapper, this keeps the attributes for the lint passes (expression -> attributes)
    pub stmt_attrs: crate::arena::Arena<AttrsStmt>,
    /// syntax the parser met that a feature gates, wherever it is written (cfg'd-out code and
    /// macro arguments included; rustc ParseSess::gated_spans): (feature, position). The
    /// feature is one of `GATED_SYNTAX` (a front image stores its index).
    pub gated_syntax: Vec<(&'static str, u32)>,
    /// first id of each arena (in `ends` order): 0 for a file's tree; a file's lazily parsed
    /// fn bodies (`part`) continue its ids
    pub base: Bases,
    /// the fn bodies the file's parse skipped (FnSig::lazy_body), parsed on the first need of
    /// any of them (parser::ParsedFile::part): their nodes, ids after this tree's
    pub part: std::sync::OnceLock<Box<Ast>>,
}

impl Ast {
    #[inline]
    pub fn expr(&self, id: ExprId) -> &Expr {
        match self.exprs.get(id.0.wrapping_sub(self.base[0]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("expr", id.0).expr(id),
        }
    }
    #[inline]
    pub fn pat(&self, id: PatId) -> &Pat {
        match self.pats.get(id.0.wrapping_sub(self.base[1]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("pat", id.0).pat(id),
        }
    }
    #[inline]
    pub fn ty(&self, id: TyId) -> &Ty {
        match self.tys.get(id.0.wrapping_sub(self.base[2]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("ty", id.0).ty(id),
        }
    }
    #[inline]
    pub fn item(&self, id: ItemId) -> &Item {
        match self.items.get(id.0.wrapping_sub(self.base[23]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("item", id.0).item(id),
        }
    }
    /// Whether this tree holds item `id`: in its own arrays, or in a lazily parsed part that is
    /// present. A reader that may come before the part's parse asks first.
    pub fn has_item(&self, id: ItemId) -> bool {
        if (id.0.wrapping_sub(self.base[23]) as usize) < self.items.len() {
            return true;
        }
        self.part.get().is_some_and(|p| p.has_item(id))
    }
    #[inline]
    pub fn block(&self, id: BlockId) -> &Block {
        match self.blocks.get(id.0.wrapping_sub(self.base[3]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("block", id.0).block(id),
        }
    }
    pub fn push_block(&mut self, attrs: List<Attr>, stmts: List<Stmt>, lo: u32, hi: u32) -> BlockId {
        let id = BlockId(self.base[3] + self.blocks.len() as u32);
        let has_attrs = !attrs.is_empty();
        self.blocks.push(Block::new(stmts, has_attrs, lo, hi));
        if has_attrs {
            self.block_attrs.push(BlockAttrsRow { block: id, attrs });
        }
        id
    }

    #[inline]
    pub fn block_attrs(&self, id: BlockId) -> List<Attr> {
        if !self.block(id).has_attrs() {
            return List::EMPTY;
        }
        self.block_attrs_slow(id)
    }

    #[cold]
    #[inline(never)]
    fn block_attrs_slow(&self, id: BlockId) -> List<Attr> {
        if (id.0.wrapping_sub(self.base[3]) as usize) < self.blocks.len() {
            let i = self.block_attrs
                .binary_search_by_key(&id.0, |r| r.block.0)
                .expect("Block with has_attrs missing from Ast::block_attrs");
            self.block_attrs[i].attrs
        } else {
            self.part_or_panic("block_attrs", id.0).block_attrs_slow(id)
        }
    }
    /// A built-in macro's parsed arguments (MacCall::args).
    #[inline]
    pub fn mac_arg(&self, i: u32) -> &MacArgs {
        match self.mac_args.get(i.wrapping_sub(self.base[4]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("mac_args", i).mac_arg(i),
        }
    }
    #[inline]
    pub fn mk_path_seg(&mut self, kind: SegKind, name: Ident, args: GenericArgsId) -> PathSeg {
        if let Some(seg) = PathSeg::try_inline(kind, name, args) {
            return seg;
        }
        self.push_path_seg_overflow(kind, name, args)
    }

    #[cold]
    #[inline(never)]
    fn push_path_seg_overflow(&mut self, kind: SegKind, name: Ident, args: GenericArgsId) -> PathSeg {
        const FULL_NONE: u32 = (1 << 29) - 1;
        let id = if args.0 == u32::MAX { FULL_NONE } else { args.0 };
        assert!(id < FULL_NONE || args.0 == u32::MAX, "path segment: generic args id out of range");
        let idx = self.base[55] + self.path_seg_overflow.len() as u32;
        self.path_seg_overflow.push(PathSegOverflow {
            name,
            kind_args: ((kind as u32) << 29) | id,
        });
        PathSeg::from_overflow(idx)
    }

    #[inline]
    pub fn set_path_seg_args(&mut self, seg: &mut PathSeg, args: GenericArgsId) {
        let kind = self.seg_kind(*seg);
        let name = self.seg_name(*seg);
        if let Some(inline) = PathSeg::try_inline(kind, name, args) {
            *seg = inline;
            return;
        }
        if seg.is_overflow() {
            let local = seg.overflow_index().wrapping_sub(self.base[55]) as usize;
            if let Some(slot) = self.path_seg_overflow.vec_mut().get_mut(local) {
                const FULL_NONE: u32 = (1 << 29) - 1;
                let id = if args.0 == u32::MAX { FULL_NONE } else { args.0 };
                assert!(id < FULL_NONE || args.0 == u32::MAX, "path segment: generic args id out of range");
                slot.kind_args = ((kind as u32) << 29) | id;
                return;
            }
        }
        *seg = self.push_path_seg_overflow(kind, name, args);
    }

    #[cold]
    #[inline(never)]
    fn seg_overflow(&self, idx: u32) -> &PathSegOverflow {
        match self.path_seg_overflow.get(idx.wrapping_sub(self.base[55]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("path_seg_overflow", idx).seg_overflow(idx),
        }
    }

    #[inline]
    pub fn seg_name(&self, seg: PathSeg) -> Ident {
        match seg.inline_name() {
            Some(id) => id,
            None => self.seg_overflow(seg.overflow_index()).name,
        }
    }

    #[inline]
    pub fn seg_kind(&self, seg: PathSeg) -> SegKind {
        match seg.inline_kind() {
            Some(k) => k,
            None => match self.seg_overflow(seg.overflow_index()).kind_args >> 29 {
                0 => SegKind::Ident,
                1 => SegKind::SelfValue,
                2 => SegKind::SelfType,
                3 => SegKind::Super,
                _ => SegKind::Crate,
            },
        }
    }

    #[inline]
    pub fn seg_args(&self, seg: PathSeg) -> GenericArgsId {
        match seg.inline_args() {
            Some(a) => a,
            None => {
                const FULL_NONE: u32 = (1 << 29) - 1;
                let id = self.seg_overflow(seg.overflow_index()).kind_args & FULL_NONE;
                GenericArgsId(if id == FULL_NONE { u32::MAX } else { id })
            }
        }
    }


    /// A path's segments (in this tree or its lazily parsed part).
    #[inline]
    pub fn segs(&self, l: SegList) -> &[PathSeg] {
        if l.is_empty() {
            return &[];
        }
        let i = l.lo.wrapping_sub(self.base[5]) as usize;
        match self.path_segs.get(i..i + l.len()) {
            Some(x) => x,
            None => self.part_or_panic("path segments", l.lo).segs(l),
        }
    }
    /// A path's `<T as Trait>` part (in this tree or its lazily parsed part).
    #[inline]
    pub fn qself(&self, p: &Path) -> Option<&QSelf> {
        if p.no_qself() {
            return None;
        }
        let q = self.seg_args(self.segs(SegList::new(p.segs.lo - 1, 1, false))[0]).0;
        match self.qselfs.get(q.wrapping_sub(self.base[14]) as usize) {
            Some(q) => Some(q),
            None => self.part_or_panic("qself", q).qself(p),
        }
    }
    /// A segment's or method call's generic arguments (in this tree or its lazily parsed part).
    #[inline]
    pub fn gargs(&self, id: GenericArgsId) -> Option<&GenericArgs> {
        if id.is_none() {
            return None;
        }
        match self.generic_args.get(id.0.wrapping_sub(self.base[15]) as usize) {
            Some(g) => Some(g),
            None => self.part_or_panic("generic args", id.0).gargs(id),
        }
    }
    #[inline]
    pub fn gargs_kind(&self, id: GenericArgsId) -> Option<GenericArgsKind> {
        self.gargs(id).map(|g| g.kind())
    }
    /// A fn pointer type's signature (in this tree or its lazily parsed part).
    #[inline]
    pub fn fn_ptr(&self, id: FnPtrId) -> &FnPtr {
        match self.fn_ptrs.get(id.0.wrapping_sub(self.base[16]) as usize) {
            Some(f) => f,
            None => self.part_or_panic("fn ptr", id.0).fn_ptr(id),
        }
    }
    /// An item function signature (in this tree or its lazily parsed part).
    #[inline]
    pub fn fn_sig(&self, id: FnSigId) -> &FnSig {
        match self.fn_sigs.get(id.0.wrapping_sub(self.base[24]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("fn_sigs", id.0).fn_sig(id),
        }
    }
    /// Stores an item function signature (a tree being built).
    pub fn push_fn_sig(&mut self, x: FnSig) -> FnSigId {
        let id = FnSigId(self.base[24] + self.fn_sigs.len() as u32);
        self.fn_sigs.push(x);
        id
    }
    /// A use-tree path child (in this tree or its lazily parsed part).
    #[inline]
    pub fn use_tree(&self, id: UseTreeId) -> &UseTree {
        match self.use_trees.get(id.0.wrapping_sub(self.base[28]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("use_trees", id.0).use_tree(id),
        }
    }
    /// Stores a use-tree path child (a tree being built).
    pub fn push_use_tree(&mut self, x: UseTree) -> UseTreeId {
        let id = UseTreeId(self.base[28] + self.use_trees.len() as u32);
        self.use_trees.push(x);
        id
    }
    /// Stores generic arguments (a tree being built).
    pub fn push_gargs(&mut self, g: GenericArgs) -> GenericArgsId {
        self.generic_args.push(g);
        GenericArgsId(self.base[15] + self.generic_args.len() as u32 - 1)
    }
    /// Stores a fn pointer type's signature (a tree being built).
    pub fn push_fn_ptr(&mut self, f: FnPtr) -> FnPtrId {
        self.fn_ptrs.push(f);
        FnPtrId(self.base[16] + self.fn_ptrs.len() as u32 - 1)
    }
    /// A list's entries (in this tree or its lazily parsed part).
    #[inline]
    pub fn list<T>(&self, l: List<T>) -> &[T]
    where
        Ast: FlatArray<T>,
    {
        if l.len == 0 {
            return &[];
        }
        let i = l.lo.wrapping_sub(self.base[<Ast as FlatArray<T>>::BASE]) as usize;
        match <Ast as FlatArray<T>>::array(self).get(i..i + l.len as usize) {
            Some(x) => x,
            None => self.part_or_panic("list", l.lo).list(l),
        }
    }
    /// The `Struct` payload of an item kind.
    #[inline]
    pub fn as_struct(&self, k: &ItemKind) -> Option<&StructItem> {
        match k {
            ItemKind::Struct(r) => Some(self.row(*r)),
            _ => None,
        }
    }
    /// The `Union` payload of an item kind.
    #[inline]
    pub fn as_union(&self, k: &ItemKind) -> Option<&UnionItem> {
        match k {
            ItemKind::Union(r) => Some(self.row(*r)),
            _ => None,
        }
    }
    /// The `Enum` payload of an item kind.
    #[inline]
    pub fn as_enum(&self, k: &ItemKind) -> Option<&EnumItem> {
        match k {
            ItemKind::Enum(r) => Some(self.row(*r)),
            _ => None,
        }
    }
    /// The `TypeAlias` payload of an item kind.
    #[inline]
    pub fn as_alias(&self, k: &ItemKind) -> Option<&TypeAliasItem> {
        match k {
            ItemKind::TypeAlias(r) => Some(self.row(*r)),
            _ => None,
        }
    }
    /// The `Trait` payload of an item kind.
    #[inline]
    pub fn as_trait(&self, k: &ItemKind) -> Option<&TraitItem> {
        match k {
            ItemKind::Trait(r) => Some(self.row(*r)),
            _ => None,
        }
    }
    /// The `Impl` payload of an item kind.
    #[inline]
    pub fn as_impl(&self, k: &ItemKind) -> Option<&ImplItem> {
        match k {
            ItemKind::Impl(r) => Some(self.row(*r)),
            _ => None,
        }
    }
    /// The generics of an item kind that has them (a fn's included).
    pub fn kind_generics(&self, k: &ItemKind) -> Option<&Generics> {
        match k {
            ItemKind::Struct(r) => Some(&self.row(*r).generics),
            ItemKind::Union(r) => Some(&self.row(*r).generics),
            ItemKind::Enum(r) => Some(&self.row(*r).generics),
            ItemKind::TypeAlias(r) => Some(&self.row(*r).generics),
            ItemKind::Trait(r) => Some(&self.row(*r).generics),
            ItemKind::TraitAlias(r) => Some(&self.row(*r).generics),
            ItemKind::Impl(r) => Some(&self.row(*r).generics),
            ItemKind::Fn(sig, _, _) => Some(&self.fn_sig(*sig).generics),
            _ => None,
        }
    }
    /// A row (in this tree or its lazily parsed part).
    #[inline]
    pub fn row<T>(&self, r: Row<T>) -> &T
    where
        Ast: FlatArray<T>,
    {
        match <Ast as FlatArray<T>>::array(self).get(r.id.wrapping_sub(self.base[<Ast as FlatArray<T>>::BASE]) as usize) {
            Some(x) => x,
            None => self.part_or_panic("row", r.id).row(r),
        }
    }
    /// A row of a tree being built, to change.
    pub fn row_mut<T>(&mut self, r: Row<T>) -> &mut T
    where
        Ast: FlatArray<T>,
        T: Clone,
    {
        let b = self.base[<Ast as FlatArray<T>>::BASE];
        let a = <Ast as FlatArray<T>>::array_mut(self);
        &mut a[r.id.wrapping_sub(b) as usize]
    }
    /// Stores a row (a tree being built).
    pub fn push_row<T>(&mut self, x: T) -> Row<T>
    where
        Ast: FlatArray<T>,
    {
        let b = self.base[<Ast as FlatArray<T>>::BASE];
        let a = <Ast as FlatArray<T>>::array_mut(self);
        let id = b + a.len() as u32;
        a.push(x);
        Row::new(id)
    }
    /// Stores a list's entries (a tree being built).
    pub fn push_list<T>(&mut self, v: Vec<T>) -> List<T>
    where
        Ast: FlatArray<T>,
    {
        let b = self.base[<Ast as FlatArray<T>>::BASE];
        let a = <Ast as FlatArray<T>>::array_mut(self);
        let lo = b + a.len() as u32;
        let len = v.len() as u32;
        a.extend(v);
        List::new(lo, len)
    }
    /// The expression of an expression statement, with or without outer attributes, and its
    /// trailing `;`.
    #[inline]
    pub fn stmt_expr(&self, s: &Stmt) -> Option<(ExprId, bool)> {
        match s {
            Stmt::Expr(semi, e) => Some((*e, *semi)),
            Stmt::Attrs(r) => {
                let a = self.row(*r);
                Some((a.expr, a.semi()))
            }
            _ => None,
        }
    }
    /// The lint-level attributes an expression statement was written with.
    pub fn stmt_attrs(&self, e: ExprId) -> List<Attr> {
        if let Some(s) = self.stmt_attrs.iter().find(|s| s.expr == e) { return s.attrs(); }
        match self.part.get() {
            Some(p) => p.stmt_attrs(e),
            None => List::EMPTY,
        }
    }
    /// A block's statements.
    #[inline]
    pub fn stmts(&self, b: BlockId) -> &[Stmt] {
        self.list(self.block(b).stmts())
    }
    /// The expression exists (in this tree or its lazily parsed part).
    pub fn has_expr(&self, id: ExprId) -> bool {
        (id.0.wrapping_sub(self.base[0]) as usize) < self.exprs.len() || self.part.get().map_or(false, |p| p.has_expr(id))
    }
    pub fn has_block(&self, id: BlockId) -> bool {
        (id.0.wrapping_sub(self.base[3]) as usize) < self.blocks.len() || self.part.get().map_or(false, |p| p.has_block(id))
    }
    /// Next ids of each arena after this tree (Ast::base order).
    pub fn ends(&self) -> [u32; ARENAS] {
        [
            self.base[0] + self.exprs.len() as u32,
            self.base[1] + self.pats.len() as u32,
            self.base[2] + self.tys.len() as u32,
            self.base[3] + self.blocks.len() as u32,
            self.base[4] + self.mac_args.len() as u32,
            self.base[5] + self.path_segs.len() as u32,
            self.base[6] + self.stmts.len() as u32,
            self.base[7] + self.expr_lists.len() as u32,
            self.base[8] + self.pat_lists.len() as u32,
            self.base[9] + self.ty_lists.len() as u32,
            self.base[10] + self.field_exprs.len() as u32,
            self.base[11] + self.arms.len() as u32,
            self.base[12] + self.closure_params.len() as u32,
            self.base[13] + self.field_pats.len() as u32,
            self.base[14] + self.qselfs.len() as u32,
            self.base[15] + self.generic_args.len() as u32,
            self.base[16] + self.fn_ptrs.len() as u32,
            self.base[17] + self.generic_arg_lists.len() as u32,
            self.base[18] + self.bounds.len() as u32,
            self.base[19] + self.generic_params.len() as u32,
            self.base[20] + self.ident_lists.len() as u32,
            self.base[21] + self.attrs.len() as u32,
            self.base[22] + self.asm_ops.len() as u32,
            self.base[23] + self.items.len() as u32,
            self.base[24] + self.fn_sigs.len() as u32,
            self.base[25] + self.params.len() as u32,
            self.base[26] + self.field_defs.len() as u32,
            self.base[27] + self.variants.len() as u32,
            self.base[28] + self.use_trees.len() as u32,
            self.base[29] + self.item_lists.len() as u32,
            self.base[30] + self.where_preds.len() as u32,
            self.base[31] + self.method_calls.len() as u32,
            self.base[32] + self.for_exprs.len() as u32,
            self.base[33] + self.closure_exprs.len() as u32,
            self.base[34] + self.struct_exprs.len() as u32,
            self.base[35] + self.mac_calls.len() as u32,
            self.base[36] + self.while_exprs.len() as u32,
            self.base[37] + self.let_stmts.len() as u32,
            self.base[38] + self.attrs_stmts.len() as u32,
            self.base[39] + self.use_items.len() as u32,
            self.base[40] + self.struct_items.len() as u32,
            self.base[41] + self.union_items.len() as u32,
            self.base[42] + self.enum_items.len() as u32,
            self.base[43] + self.alias_items.len() as u32,
            self.base[44] + self.trait_items.len() as u32,
            self.base[45] + self.trait_alias_items.len() as u32,
            self.base[46] + self.impl_items.len() as u32,
            self.base[47] + self.foreign_mods.len() as u32,
            self.base[48] + self.vis_paths.len() as u32,
            self.base[49] + self.generic_bindings.len() as u32,
            self.base[50] + self.generic_constraints.len() as u32,
            self.base[51] + self.paren_args.len() as u32,
            self.base[52] + self.block_attrs.len() as u32,
            self.base[53] + self.tuple_struct_pats.len() as u32,
            self.base[54] + self.struct_pats.len() as u32,
            self.base[55] + self.path_seg_overflow.len() as u32,
        ]
    }
    /// Where this tree stands while it is built: a look-ahead parse is undone to it (undo_to).
    pub fn mark(&self) -> AstMark {
        AstMark { ends: self.ends(), root_attrs: self.root_attrs.len(), root_items: self.root_items.len(), stmt_attrs: self.stmt_attrs.len(), gated_syntax: self.gated_syntax.len() }
    }
    /// Takes away everything added since `m` (a parse that must leave no trace): every arena
    /// ends where it ended then, so what is parsed next gets the ids it would have had.
    pub fn undo_to(&mut self, m: &AstMark) {
        let mut n = [0usize; ARENAS];
        for (i, k) in n.iter_mut().enumerate() { *k = (m.ends[i] - self.base[i]) as usize; }
        // every field by name, no `..`: a field added to the tree does not compile here until it
        // says how a look-ahead's additions to it go (the ids are Ast::ends order)
        let Ast {
            exprs, pats, tys, items, blocks, root_attrs, root_items, mac_args, path_segs, stmts, expr_lists,
            pat_lists, ty_lists, field_exprs, arms, closure_params, field_pats, qselfs, generic_args,
            fn_ptrs, generic_arg_lists, bounds, generic_params, ident_lists, attrs, asm_ops, fn_sigs, params,
            field_defs, variants, use_trees, item_lists, where_preds, method_calls, for_exprs, closure_exprs,
            struct_exprs, mac_calls, while_exprs, let_stmts, attrs_stmts, use_items, struct_items,
            union_items, enum_items, alias_items, trait_items, trait_alias_items, impl_items, foreign_mods,
            vis_paths, generic_bindings, generic_constraints, paren_args, block_attrs, tuple_struct_pats, struct_pats, path_seg_overflow, stmt_attrs, gated_syntax, base: _, part: _,
        } = self;
        // (the bases name where this tree's ids start; the lazily parsed part is made after the tree)
        exprs.truncate(n[0]);
        pats.truncate(n[1]);
        tys.truncate(n[2]);
        blocks.truncate(n[3]);
        mac_args.truncate(n[4]);
        path_segs.truncate(n[5]);
        stmts.truncate(n[6]);
        expr_lists.truncate(n[7]);
        pat_lists.truncate(n[8]);
        ty_lists.truncate(n[9]);
        field_exprs.truncate(n[10]);
        arms.truncate(n[11]);
        closure_params.truncate(n[12]);
        field_pats.truncate(n[13]);
        qselfs.truncate(n[14]);
        generic_args.truncate(n[15]);
        fn_ptrs.truncate(n[16]);
        generic_arg_lists.truncate(n[17]);
        bounds.truncate(n[18]);
        generic_params.truncate(n[19]);
        ident_lists.truncate(n[20]);
        attrs.truncate(n[21]);
        asm_ops.truncate(n[22]);
        items.truncate(n[23]);
        fn_sigs.truncate(n[24]);
        params.truncate(n[25]);
        field_defs.truncate(n[26]);
        variants.truncate(n[27]);
        use_trees.truncate(n[28]);
        item_lists.truncate(n[29]);
        where_preds.truncate(n[30]);
        method_calls.truncate(n[31]);
        for_exprs.truncate(n[32]);
        closure_exprs.truncate(n[33]);
        struct_exprs.truncate(n[34]);
        mac_calls.truncate(n[35]);
        while_exprs.truncate(n[36]);
        let_stmts.truncate(n[37]);
        attrs_stmts.truncate(n[38]);
        use_items.truncate(n[39]);
        struct_items.truncate(n[40]);
        union_items.truncate(n[41]);
        enum_items.truncate(n[42]);
        alias_items.truncate(n[43]);
        trait_items.truncate(n[44]);
        trait_alias_items.truncate(n[45]);
        impl_items.truncate(n[46]);
        foreign_mods.truncate(n[47]);
        vis_paths.truncate(n[48]);
        generic_bindings.truncate(n[49]);
        generic_constraints.truncate(n[50]);
        paren_args.truncate(n[51]);
        block_attrs.truncate(n[52]);
        tuple_struct_pats.truncate(n[53]);
        struct_pats.truncate(n[54]);
        path_seg_overflow.truncate(n[55]);
        root_attrs.truncate(m.root_attrs);
        root_items.truncate(m.root_items);
        stmt_attrs.truncate(m.stmt_attrs);
        gated_syntax.truncate(m.gated_syntax);
        assert_eq!(self.ends(), m.ends, "Ast::undo_to: an arena not taken back");
    }
    #[cold]
    #[inline(never)]
    fn part_or_panic(&self, what: &str, id: u32) -> &Ast {
        match self.part.get() {
            Some(p) => p,
            None => panic!("relax: {} {} is outside the parsed tree (its lazily parsed body part is missing)", what, id),
        }
    }
    /// Drops the arrays' growth slack (a parsed tree is not appended to again).
    pub fn shrink(&mut self) {
        self.exprs.shrink_to_fit();
        self.pats.shrink_to_fit();
        self.tys.shrink_to_fit();
        self.items.shrink_to_fit();
        self.blocks.shrink_to_fit();
        self.root_attrs.shrink_to_fit();
        self.root_items.shrink_to_fit();
        self.mac_args.shrink_to_fit();
        self.path_segs.shrink_to_fit();
        self.stmts.shrink_to_fit();
        self.expr_lists.shrink_to_fit();
        self.pat_lists.shrink_to_fit();
        self.ty_lists.shrink_to_fit();
        self.field_exprs.shrink_to_fit();
        self.arms.shrink_to_fit();
        self.closure_params.shrink_to_fit();
        self.field_pats.shrink_to_fit();
        self.qselfs.shrink_to_fit();
        self.generic_args.shrink_to_fit();
        self.fn_ptrs.shrink_to_fit();
        self.generic_arg_lists.shrink_to_fit();
        self.bounds.shrink_to_fit();
        self.generic_params.shrink_to_fit();
        self.ident_lists.shrink_to_fit();
        self.attrs.shrink_to_fit();
        self.asm_ops.shrink_to_fit();
        self.stmt_attrs.shrink_to_fit();
        self.fn_sigs.shrink_to_fit();
        self.params.shrink_to_fit();
        self.field_defs.shrink_to_fit();
        self.variants.shrink_to_fit();
        self.use_trees.shrink_to_fit();
        self.item_lists.shrink_to_fit();
        self.where_preds.shrink_to_fit();
        self.method_calls.shrink_to_fit();
        self.for_exprs.shrink_to_fit();
        self.closure_exprs.shrink_to_fit();
        self.struct_exprs.shrink_to_fit();
        self.mac_calls.shrink_to_fit();
        self.while_exprs.shrink_to_fit();
        self.let_stmts.shrink_to_fit();
        self.attrs_stmts.shrink_to_fit();
        self.use_items.shrink_to_fit();
        self.struct_items.shrink_to_fit();
        self.union_items.shrink_to_fit();
        self.enum_items.shrink_to_fit();
        self.alias_items.shrink_to_fit();
        self.trait_items.shrink_to_fit();
        self.trait_alias_items.shrink_to_fit();
        self.impl_items.shrink_to_fit();
        self.foreign_mods.shrink_to_fit();
        self.vis_paths.shrink_to_fit();
        self.generic_bindings.shrink_to_fit();
        self.generic_constraints.shrink_to_fit();
        self.paren_args.shrink_to_fit();
        self.block_attrs.shrink_to_fit();
        self.tuple_struct_pats.shrink_to_fit();
        self.struct_pats.shrink_to_fit();
        self.path_seg_overflow.shrink_to_fit();
    }
    /// Mutable block (cfg stripping of a tree being built).
    pub fn block_mut(&mut self, id: BlockId) -> &mut Block {
        let b = self.base[3];
        &mut self.blocks[(id.0 - b) as usize]
    }
}

/// A field name written as a tuple index (`S { 0: a }`, `x.1`): plain decimal digits without a
/// leading zero (rustc: `0x1`, `0b1`, `01` and suffixed `0u32` name no field).
pub fn tuple_index(text: &str) -> Option<u32> {
    let b = text.as_bytes();
    if b.is_empty() || !b.iter().all(|c| c.is_ascii_digit()) || (b.len() > 1 && b[0] == b'0') {
        return None;
    }
    text.parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Const evaluation rejects any uninitialized byte, including an unused variant word.
    macro_rules! image_bytes {
        ($ty:ty, $n:expr, $value:expr) => {
            const _: [u8; $n] = unsafe { std::mem::transmute::<$ty, [u8; $n]>($value) };
        };
    }

    #[test]
    fn path_seg_inline_and_overflow_bounds() {
        const SEG: PathSeg = PathSeg { lo: 3, meta: (1 << SEG_LEN_SHIFT) | SEG_ID_NONE };
        image_bytes!(PathSeg, 8, SEG);
        image_bytes!(PathSegOverflow, 12, PathSegOverflow { name: Ident { lo: 7, hi: 307 }, kind_args: 1 });
        image_bytes!(MethodCallRow, 16, MethodCallRow { seg: SEG, args: List::new(1, 2) });
        assert_eq!(std::mem::size_of::<PathSeg>(), 8);
        assert_eq!(std::mem::size_of::<PathSegOverflow>(), 12);
        assert_eq!(std::mem::size_of::<UseTree>(), 20);
        assert_eq!(std::mem::size_of::<UseItem>(), 24);
        assert_eq!(std::mem::size_of::<MethodCallRow>(), 16);

        let mut ast = Ast::default();
        for kind in [SegKind::Ident, SegKind::SelfValue, SegKind::SelfType, SegKind::Super, SegKind::Crate] {
            for len in [0, 1, 254, 255] {
                let name = Ident { lo: u32::MAX - len, hi: u32::MAX };
                for args in [GenericArgsId::NONE, GenericArgsId(0), GenericArgsId(0x1F_FFFE)] {
                    let seg = ast.mk_path_seg(kind, name, args);
                    assert!(!seg.is_overflow());
                    assert_eq!((ast.seg_name(seg), ast.seg_kind(seg), ast.seg_args(seg)), (name, kind, args));
                }
            }
        }
        assert!(ast.path_seg_overflow.is_empty());

        let long = Ident { lo: 100, hi: 356 };
        let main = ast.mk_path_seg(SegKind::Super, long, GenericArgsId::NONE);
        assert!(main.is_overflow());
        assert_eq!(ast.seg_args(main), GenericArgsId::NONE);
        let mut part = Ast { base: ast.ends().into(), ..Ast::default() };
        assert_eq!(part.base[55], 1);
        let inverted = Ident { lo: 100, hi: 50 };
        let mut lazy = part.mk_path_seg(SegKind::Crate, inverted, GenericArgsId(2));
        let mark = part.mark();
        let short = Ident { lo: 5, hi: 6 };
        let mut seg = part.mk_path_seg(SegKind::SelfType, short, GenericArgsId::NONE);
        let first_overflow_id = GenericArgsId(0x1F_FFFF);
        part.set_path_seg_args(&mut seg, first_overflow_id);
        assert!(seg.is_overflow());
        assert_eq!((part.seg_name(seg), part.seg_kind(seg), part.seg_args(seg)), (short, SegKind::SelfType, first_overflow_id));
        part.set_path_seg_args(&mut seg, GenericArgsId(0x1F_FFFE));
        assert!(!seg.is_overflow());
        assert_eq!(part.seg_args(seg), GenericArgsId(0x1F_FFFE));
        part.undo_to(&mark);
        assert_eq!(part.path_seg_overflow.len(), 1);
        let index = lazy.overflow_index();
        part.set_path_seg_args(&mut lazy, first_overflow_id);
        assert_eq!(lazy.overflow_index(), index, "updating a long name reuses its overflow row");
        assert_eq!(part.path_seg_overflow.len(), 1);
        ast.part.set(Box::new(part)).ok().unwrap();
        assert_eq!((ast.seg_name(main), ast.seg_kind(main), ast.seg_args(main)), (long, SegKind::Super, GenericArgsId::NONE));
        assert_eq!((ast.seg_name(lazy), ast.seg_kind(lazy), ast.seg_args(lazy)), (inverted, SegKind::Crate, first_overflow_id));
    }

    #[test]
    fn pat_is_16_bytes_and_struct_pat_row_strips_cfg() {
        const PATH: Path = Path { segs: SegList { lo: 2, n: 1 }, lo: 7 };
        const TUPLE: TupleStructPatRow = TupleStructPatRow { path: PATH, fields: List::new(1, 2) };
        const STRUCT: StructPatRow = StructPatRow::new(true, PATH, List::new(3, LIST_LEN_MASK));
        image_bytes!(TupleStructPatRow, 20, TUPLE);
        image_bytes!(StructPatRow, 20, STRUCT);
        assert_eq!(std::mem::size_of::<Pat>(), 16);
        assert_eq!(std::mem::size_of::<TupleStructPatRow>(), 20);
        assert_eq!(std::mem::size_of::<StructPatRow>(), 20);

        let mut ast = Ast::default();
        let main_tuple = ast.push_row(TUPLE);
        let main_struct = ast.push_row(STRUCT);
        let mut part = Ast { base: ast.ends().into(), ..Ast::default() };
        let mark = part.mark();
        let tuple = part.push_row(TUPLE);
        let named = part.push_row(STRUCT);
        part.undo_to(&mark);
        assert_eq!(part.ends(), ast.ends());
        assert_eq!(part.push_row(TupleStructPatRow { fields: List::EMPTY, ..TUPLE }), tuple);
        assert_eq!(part.push_row(StructPatRow::new(false, PATH, List::EMPTY)), named);

        for (row, rest) in [(ast.row_mut(main_struct), true), (part.row_mut(named), false)] {
            row.set_fields(List::new(9, 1));
            assert_eq!((row.fields(), row.rest()), (List::new(9, 1), rest));
        }
        ast.part.set(Box::new(part)).unwrap();
        assert_eq!(ast.row(main_tuple).fields, TUPLE.fields);
        assert_eq!(ast.row(tuple).fields, List::EMPTY);
        assert!(ast.row(main_struct).rest());
        assert!(!ast.row(named).rest());
    }

    #[test]
    fn slice_5c1a_layouts_and_bit_packing_round_trip() {
        const NAME: Ident = Ident { lo: 7, hi: 11 };
        const ATTRS: List<Attr> = List::new(4, 3);
        const PATH: Path = Path { segs: SegList { lo: 5, n: 1 }, lo: 7 };
        const BINDING: GenericBindingRow = GenericBindingRow { name: NAME, args: GenericArgsId(9), ty: TyId(2) };
        const CONSTRAINT: GenericConstraintRow = GenericConstraintRow { name: NAME, args: GenericArgsId(4), bounds: List::new(3, 5) };
        const PAREN: ParenArgsRow = ParenArgsRow { inputs: List::new(2, 1), ret: OptTyId(8) };

        image_bytes!(Vis, 4, Vis::PRIVATE);
        image_bytes!(Vis, 4, Vis::in_path(Row::new(VIS_MAX_PATH)));
        image_bytes!(GenericArgs, 8, GenericArgs::angle(List::new(2, 3)));
        image_bytes!(GenericArgs, 8, GenericArgs::paren(Row::new(7)));
        image_bytes!(GenericArg, 12, GenericArg::lifetime(NAME));
        image_bytes!(GenericArg, 12, GenericArg::ty(TyId(3)));
        image_bytes!(GenericArg, 12, GenericArg::const_(ExprId(5)));
        image_bytes!(GenericArg, 12, GenericArg::binding(Row::new(4)));
        image_bytes!(GenericArg, 12, GenericArg::constraint(Row::new(6)));
        image_bytes!(GenericBindingRow, 16, BINDING);
        image_bytes!(GenericConstraintRow, 20, CONSTRAINT);
        image_bytes!(ParenArgsRow, 12, PAREN);
        image_bytes!(LetStmt, 24, LetStmt::new(ATTRS, PatId(6), OptTyId(1), OptExprId(2), OptBlockId(3), true));
        image_bytes!(FieldExpr, 20, FieldExpr::new(ATTRS, NAME, ExprId(7), true));
        image_bytes!(FieldPat, 20, FieldPat::new(ATTRS, NAME, PatId(7), false));
        image_bytes!(AttrsStmt, 12, AttrsStmt::new(ATTRS, ExprId(1), true));
        image_bytes!(StructRow, 24, StructRow::new(PATH, List::EMPTY, OptExprId::NONE, true));
        image_bytes!(Block, 16, Block::new(List::new(1, 3), true, 1, 9));
        image_bytes!(BlockAttrsRow, 12, BlockAttrsRow { block: BlockId(3), attrs: ATTRS });
        image_bytes!(FieldDef, 36, FieldDef { attrs: ATTRS, vis: Vis::PUB, name: OptIdent::NONE, ty: TyId(2), default: OptExprId::NONE, ty_span: (1, 2) });
        image_bytes!(ImplItem, 44, ImplItem {
            unsafe_: false, builtin_derive: false, default_: true, negative: false, trait_: OptPath::NONE,
            generics: Generics { params: List::EMPTY, where_: List::EMPTY }, self_ty: TyId(2), items: List::EMPTY,
        });
        assert_eq!(std::mem::size_of::<Item>(), 60);
        for (vis, kind) in [
            (Vis::PRIVATE, VisKind::Private), (Vis::PUB, VisKind::Pub), (Vis::CRATE, VisKind::Crate),
            (Vis::SUPER, VisKind::Super), (Vis::SELF_MOD, VisKind::SelfMod),
            (Vis::in_path(Row::new(0)), VisKind::In(Row::new(0))),
            (Vis::in_path(Row::new(VIS_MAX_PATH)), VisKind::In(Row::new(VIS_MAX_PATH))),
        ] {
            assert_eq!(vis.kind(), kind);
            assert_eq!(vis.is_private(), vis == Vis::PRIVATE);
            assert_eq!(vis.is_pub(), vis == Vis::PUB);
            for flag in [false, true] {
                let item = Item::new(flag, [1, 2, 3, 4], ATTRS, vis, NAME, ItemKind::Mod(Opt::None), 0, 9);
                assert_eq!((item.vis(), item.is_default()), (vis, flag));
            }
        }
        for flag in [false, true] {
            let stmt = LetStmt::new(ATTRS, PatId(1), OptTyId(2), OptExprId(3), OptBlockId(4), flag);
            let expr = FieldExpr::new(ATTRS, NAME, ExprId(3), flag);
            let pat = FieldPat::new(ATTRS, NAME, PatId(6), flag);
            let attr_stmt = AttrsStmt::new(ATTRS, ExprId(2), flag);
            assert_eq!((stmt.attrs(), stmt.is_super()), (ATTRS, flag));
            assert_eq!((expr.attrs(), expr.is_shorthand()), (ATTRS, flag));
            assert_eq!((pat.attrs(), pat.is_shorthand()), (ATTRS, flag));
            assert_eq!((attr_stmt.attrs(), attr_stmt.semi()), (ATTRS, flag));
            let mut row = StructRow::new(PATH, List::new(9, LIST_LEN_MASK), OptExprId(4), flag);
            assert_eq!((row.fields(), row.rest()), (List::new(9, LIST_LEN_MASK), flag));
            row.set_fields(List::new(5, 6));
            assert_eq!((row.fields(), row.rest()), (List::new(5, 6), flag));
        }

        let mut ast = Ast::default();
        let empty = ast.push_block(List::EMPTY, List::EMPTY, 0, 1);
        let main = ast.push_block(ATTRS, List::EMPTY, 0, 9);
        let mut part = Ast { base: ast.ends().into(), ..Ast::default() };
        let mark = part.mark();
        let discarded = part.push_block(ATTRS, List::EMPTY, 11, 12);
        part.push_row(BINDING);
        part.push_row(CONSTRAINT);
        part.push_row(PAREN);
        part.undo_to(&mark);
        assert!(part.block_attrs.is_empty());
        assert_eq!(part.ends(), ast.ends());
        let bare = part.push_block(List::EMPTY, List::EMPTY, 11, 14);
        assert_eq!(bare, discarded);
        let attrs = List::new(9, 2);
        let inner = part.push_block(attrs, List::new(2, 1), 15, 20);
        part.block_mut(inner).set_stmts(List::new(4, 2));
        let binding = part.push_row(BINDING);
        let constraint = part.push_row(CONSTRAINT);
        let paren = part.push_row(PAREN);
        ast.part.set(Box::new(part)).unwrap();
        assert_eq!(ast.block_attrs(main), ATTRS);
        assert_eq!(ast.block_attrs(inner), attrs);
        assert_eq!(ast.block(inner).stmts(), List::new(4, 2));
        assert_eq!(ast.block_attrs(bare), List::EMPTY);
        assert_eq!(ast.block_attrs(empty), List::EMPTY);
        assert_eq!(ast.row(binding).ty, BINDING.ty);
        assert_eq!(ast.row(constraint).bounds, CONSTRAINT.bounds);
        assert_eq!(ast.row(paren).inputs, PAREN.inputs);
        for (arg, kind) in [
            (GenericArg::lifetime(NAME), GenericArgKind::Lifetime(NAME)),
            (GenericArg::ty(TyId(2)), GenericArgKind::Type(TyId(2))),
            (GenericArg::const_(ExprId(3)), GenericArgKind::Const(ExprId(3))),
            (GenericArg::binding(binding), GenericArgKind::Binding(binding)),
            (GenericArg::constraint(constraint), GenericArgKind::Constraint(constraint)),
        ] {
            assert_eq!(arg.kind(), kind);
        }
        let args = List::new(3, LIST_LEN_MASK);
        assert_eq!(GenericArgs::angle(args).kind(), GenericArgsKind::Angle(args));
        assert_eq!(GenericArgs::paren(paren).kind(), GenericArgsKind::Paren(paren));
    }
}
