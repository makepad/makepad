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

impl Attr {
    /// The attribute's meta item, inside `unsafe(...)` when present.
    pub fn meta_tokens(&self, kind: impl Fn(u32) -> crate::lexer::T) -> TokRange {
        use crate::lexer::T;
        let TokRange { lo, hi } = self.toks;
        if hi >= lo + 4 && kind(lo) == T::KwUnsafe && kind(lo + 1) == T::OpenParen && kind(hi - 1) == T::CloseParen {
            TokRange { lo: lo + 2, hi: hi - 1 }
        } else {
            self.toks
        }
    }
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

macro_rules! cold_flat_arrays {
    ($($ty:ty => $field:ident: $index:literal),* $(,)?) => {$(
        impl FlatArray<$ty> for Ast {
            const BASE: usize = $index;
            #[inline]
            fn array(a: &Ast) -> &[$ty] { a.cold_slice(|c| &c.$field) }
            #[inline]
            fn array_mut(a: &mut Ast) -> &mut Vec<$ty> { a.cold_mut().$field.vec_mut() }
        }
    )*};
}

cold_flat_arrays! {
    FieldExpr => field_exprs: 10,
    Arm => arms: 11,
    ClosureParam => closure_params: 12,
    FieldPat => field_pats: 13,
    GenericArg => generic_arg_lists: 17,
    Bound => bounds: 18,
    GenericParam => generic_params: 19,
    Ident => ident_lists: 20,
    AsmOp => asm_ops: 22,
    Param => params: 25,
    FieldDef => field_defs: 26,
    Variant => variants: 27,
    UseTree => use_trees: 28,
    ItemId => item_lists: 29,
    MethodCallRow => method_calls: 31,
    ForRow => for_exprs: 32,
    ClosureRow => closure_exprs: 33,
    StructRow => struct_exprs: 34,
    MacCall => mac_calls: 35,
    WhileRow => while_exprs: 36,
    LetStmt => let_stmts: 37,
    AttrsStmt => attrs_stmts: 38,
    UseItem => use_items: 39,
    StructItem => struct_items: 40,
    UnionItem => union_items: 41,
    EnumItem => enum_items: 42,
    TypeAliasItem => alias_items: 43,
    TraitItem => trait_items: 44,
    TraitAliasItem => trait_alias_items: 45,
    ImplItem => impl_items: 46,
    ForeignModItem => foreign_mods: 47,
    Path => vis_paths: 48,
    GenericBindingRow => generic_bindings: 49,
    GenericConstraintRow => generic_constraints: 50,
    ParenArgsRow => paren_args: 51,
    TupleStructPatRow => tuple_struct_pats: 53,
    StructPatRow => struct_pats: 54,
    PathSegOverflow => path_seg_overflow: 55,
    WherePred => where_preds: 30,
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
    pub(crate) fn raw_n(self) -> u32 { self.n }
    #[inline]
    pub(crate) fn from_raw(lo: u32, n: u32) -> Self { Self { lo, n } }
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
    #[inline]
    pub(crate) fn raw(self) -> Ident { self.0 }
    #[inline]
    pub(crate) fn from_raw(id: Ident) -> Self { Self(id) }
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

impl BinOp {
    #[inline]
    fn from_flag(flag: u8) -> Self {
        match flag {
            0 => Self::Add,
            1 => Self::Sub,
            2 => Self::Mul,
            3 => Self::Div,
            4 => Self::Rem,
            5 => Self::And,
            6 => Self::Or,
            7 => Self::BitXor,
            8 => Self::BitAnd,
            9 => Self::BitOr,
            10 => Self::Shl,
            11 => Self::Shr,
            12 => Self::Eq,
            13 => Self::Lt,
            14 => Self::Le,
            15 => Self::Ne,
            16 => Self::Ge,
            _ => Self::Gt,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    Deref,
}

impl UnOp {
    #[inline]
    fn from_flag(flag: u8) -> Self {
        match flag {
            0 => Self::Neg,
            1 => Self::Not,
            _ => Self::Deref,
        }
    }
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

impl LitKind {
    #[inline]
    fn flag(self) -> u8 {
        match self {
            Self::Int => 0,
            Self::Float => 1,
            Self::Str => 2,
            Self::ByteStr => 3,
            Self::CStr => 4,
            Self::RawStr => 5,
            Self::Char => 6,
            Self::Byte => 7,
            Self::Bool(false) => 8,
            Self::Bool(true) => 9,
        }
    }
    #[inline]
    fn from_flag(flag: u8) -> Self {
        match flag {
            0 => Self::Int,
            1 => Self::Float,
            2 => Self::Str,
            3 => Self::ByteStr,
            4 => Self::CStr,
            5 => Self::RawStr,
            6 => Self::Char,
            7 => Self::Byte,
            8 => Self::Bool(false),
            _ => Self::Bool(true),
        }
    }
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

/// Absolute end of an expression whose span length cannot be stored inline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct SpanOverflow {
    pub id: u32,
    pub hi: u32,
}

/// Same-build image layout. Unused payload words and flags are always zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Expr {
    pub lo: u32,
    tag: u8,
    flags: u8,
    span_len: u16,
    payload: [u32; 3],
}

impl Expr {
    #[inline]
    fn from_parts(lo: u32, span_len: u16, kind: ExprKind) -> Self {
        use ExprKind::*;
        let (tag, flags, payload) = match kind {
            Lit(k) => (0, k.flag(), [0; 3]),
            Path(p) => (1, 0, [p.segs.lo, p.segs.raw_n(), p.lo]),
            Unary(op, e) => (2, op as u8, [e.0, 0, 0]),
            Binary(op, a, b) => (3, op as u8, [a.0, b.0, 0]),
            Assign(a, b) => (4, 0, [a.0, b.0, 0]),
            AssignOp(op, a, b) => (5, op as u8, [a.0, b.0, 0]),
            Call(f, args) => (6, 0, [f.0, args.lo, args.len]),
            MethodCall(recv, row) => (7, 0, [recv.0, row.id, 0]),
            Field(base, name) => (8, 0, [base.0, name.lo, name.hi]),
            TupleField(base, idx) => (9, 0, [base.0, idx, 0]),
            Index(a, i) => (10, 0, [a.0, i.0, 0]),
            AddrOf(raw, mutable, e) => (11, raw as u8 | ((mutable as u8) << 1), [e.0, 0, 0]),
            Cast(e, ty) => (12, 0, [e.0, ty.0, 0]),
            Block(b, label) => (13, 0, [b.0, label.raw().lo, label.raw().hi]),
            Unsafe(b) => (14, 0, [b.0, 0, 0]),
            Async(mode, b) => (15, mode, [b.0, 0, 0]),
            ConstBlock(b) => (16, 0, [b.0, 0, 0]),
            TryBlock(b) => (17, 0, [b.0, 0, 0]),
            If(c, t, e) => (18, 0, [c.0, t.0, e.0]),
            Let(p, e) => (19, 0, [p.0, e.0, 0]),
            Match(s, arms) => (20, 0, [s.0, arms.lo, arms.len]),
            While(r) => (21, 0, [r.id, 0, 0]),
            Loop(b, label) => (22, 0, [b.0, label.raw().lo, label.raw().hi]),
            For(r) => (23, 0, [r.id, 0, 0]),
            Break(label, v) => (24, 0, [label.raw().lo, label.raw().hi, v.0]),
            Continue(label) => (25, 0, [label.raw().lo, label.raw().hi, 0]),
            Return(v) => (26, 0, [v.0, 0, 0]),
            Closure(r) => (27, 0, [r.id, 0, 0]),
            Tuple(l) => (28, 0, [l.lo, l.len, 0]),
            Array(l) => (29, 0, [l.lo, l.len, 0]),
            Repeat(v, n) => (30, 0, [v.0, n.0, 0]),
            Struct(r) => (31, 0, [r.id, 0, 0]),
            Range(a, b, inclusive) => (32, inclusive as u8, [a.0, b.0, 0]),
            Try(e) => (33, 0, [e.0, 0, 0]),
            Await(e) => (34, 0, [e.0, 0, 0]),
            Mac(r) => (35, 0, [r.id, 0, 0]),
            Paren(e) => (36, 0, [e.0, 0, 0]),
            Underscore => (37, 0, [0; 3]),
            Yield(v) => (38, 0, [v.0, 0, 0]),
            Box(e) => (39, 0, [e.0, 0, 0]),
        };
        Self { lo, tag, flags, span_len, payload }
    }

    #[inline(always)]
    pub fn kind(&self) -> ExprKind {
        let [a, b, c] = self.payload;
        let label = |lo, hi| OptIdent::from_raw(Ident { lo, hi });
        match self.tag {
            0 => ExprKind::Lit(LitKind::from_flag(self.flags)),
            1 => ExprKind::Path(Path { segs: SegList::from_raw(a, b), lo: c }),
            2 => ExprKind::Unary(UnOp::from_flag(self.flags), ExprId(a)),
            3 => ExprKind::Binary(BinOp::from_flag(self.flags), ExprId(a), ExprId(b)),
            4 => ExprKind::Assign(ExprId(a), ExprId(b)),
            5 => ExprKind::AssignOp(BinOp::from_flag(self.flags), ExprId(a), ExprId(b)),
            6 => ExprKind::Call(ExprId(a), List::new(b, c)),
            7 => ExprKind::MethodCall(ExprId(a), Row::new(b)),
            8 => ExprKind::Field(ExprId(a), Ident { lo: b, hi: c }),
            9 => ExprKind::TupleField(ExprId(a), b),
            10 => ExprKind::Index(ExprId(a), ExprId(b)),
            11 => ExprKind::AddrOf(self.flags & 1 != 0, self.flags & 2 != 0, ExprId(a)),
            12 => ExprKind::Cast(ExprId(a), TyId(b)),
            13 => ExprKind::Block(BlockId(a), label(b, c)),
            14 => ExprKind::Unsafe(BlockId(a)),
            15 => ExprKind::Async(self.flags, BlockId(a)),
            16 => ExprKind::ConstBlock(BlockId(a)),
            17 => ExprKind::TryBlock(BlockId(a)),
            18 => ExprKind::If(ExprId(a), BlockId(b), OptExprId(c)),
            19 => ExprKind::Let(PatId(a), ExprId(b)),
            20 => ExprKind::Match(ExprId(a), List::new(b, c)),
            21 => ExprKind::While(Row::new(a)),
            22 => ExprKind::Loop(BlockId(a), label(b, c)),
            23 => ExprKind::For(Row::new(a)),
            24 => ExprKind::Break(label(a, b), OptExprId(c)),
            25 => ExprKind::Continue(label(a, b)),
            26 => ExprKind::Return(OptExprId(a)),
            27 => ExprKind::Closure(Row::new(a)),
            28 => ExprKind::Tuple(List::new(a, b)),
            29 => ExprKind::Array(List::new(a, b)),
            30 => ExprKind::Repeat(ExprId(a), ExprId(b)),
            31 => ExprKind::Struct(Row::new(a)),
            32 => ExprKind::Range(OptExprId(a), OptExprId(b), self.flags != 0),
            33 => ExprKind::Try(ExprId(a)),
            34 => ExprKind::Await(ExprId(a)),
            35 => ExprKind::Mac(Row::new(a)),
            36 => ExprKind::Paren(ExprId(a)),
            37 => ExprKind::Underscore,
            38 => ExprKind::Yield(OptExprId(a)),
            39 => ExprKind::Box(ExprId(a)),
            _ => ExprKind::Underscore,
        }
    }

    #[inline]
    pub fn set_match_arms(&mut self, arms: List<Arm>) {
        debug_assert_eq!(self.tag, 20);
        self.payload[1] = arms.lo;
        self.payload[2] = arms.len;
    }

    #[inline]
    pub fn match_arms(&self) -> Option<List<Arm>> {
        (self.tag == 20).then(|| List::new(self.payload[1], self.payload[2]))
    }

    #[inline]
    pub fn inline_hi(&self) -> Option<u32> {
        (self.span_len != u16::MAX).then(|| self.lo + u32::from(self.span_len))
    }
}

const _: () = assert!(std::mem::size_of::<ExprKind>() == 16);
const _: () = assert!(std::mem::size_of::<Expr>() == 20);
const _: () = assert!(std::mem::size_of::<SpanOverflow>() == 8);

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
// The image writer skips the inactive bytes of each tag and payload.
#[derive(Debug, Clone, Copy)]
#[repr(u32)]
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
pub const ARENAS: usize = 57;

/// The features whose syntax the parser records in `Ast::gated_syntax`.
pub const GATED_SYNTAX: &[&str] = &["default_field_values", "async_trait_bounds", "stmt_expr_attributes", "closure_track_caller", "coroutines"];

/// A parse owns its (feature, position) rows. A certified image keeps the
/// corresponding (feature index, position) words mapped until the first query.
#[derive(Clone, Default)]
pub struct GatedSyntax {
    words: &'static [u32],
    rows: std::sync::OnceLock<Vec<(&'static str, u32)>>,
}

impl GatedSyntax {
    /// Validates every `(feature index, position)` pair up front while keeping the
    /// decoded vector deferred until the first query, so corruption fails restore.
    pub fn mapped_from_dir(words: &'static [u32]) -> Option<Self> {
        let (pairs, tail) = words.as_chunks::<2>();
        if !tail.is_empty() || pairs.iter().any(|&[id, _]| (id as usize) >= GATED_SYNTAX.len()) {
            return None;
        }
        Some(Self { words, rows: Default::default() })
    }

    pub fn decode(words: &[u32]) -> Option<Vec<(&'static str, u32)>> {
        let (pairs, tail) = words.as_chunks::<2>();
        if !tail.is_empty() { return None; }
        pairs.iter().map(|&[id, pos]| Some((*GATED_SYNTAX.get(id as usize)?, pos))).collect()
    }

    pub fn len(&self) -> usize { self.rows.get().map_or(self.words.len() / 2, Vec::len) }
    pub fn is_empty(&self) -> bool { self.len() == 0 }

    fn materialize(&self) -> &Vec<(&'static str, u32)> {
        self.rows.get_or_init(|| Self::decode(self.words).unwrap_or_default())
    }
}

impl From<Vec<(&'static str, u32)>> for GatedSyntax {
    fn from(rows: Vec<(&'static str, u32)>) -> Self { Self { words: &[], rows: rows.into() } }
}

// AST comparisons used by parse verification format both trees with Debug.
impl std::fmt::Debug for GatedSyntax {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { self.materialize().fmt(f) }
}

impl std::ops::Deref for GatedSyntax {
    type Target = Vec<(&'static str, u32)>;
    fn deref(&self) -> &Self::Target { self.materialize() }
}

impl std::ops::DerefMut for GatedSyntax {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.materialize();
        self.rows.get_mut().unwrap()
    }
}

/// Where a tree being built stood (Ast::mark), for Ast::undo_to.
#[derive(Debug, Clone, Copy)]
pub struct AstMark {
    had_cold: bool,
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

/// A main file starts at zero in every arena. Only deferred bodies need an offset table.
/// Indexing remains available to readers enumerating a tree's local rows.
#[derive(Debug, Default)]
pub struct AstBases(Option<Box<Bases>>);

impl std::ops::Index<usize> for AstBases {
    type Output = u32;
    #[inline]
    fn index(&self, index: usize) -> &u32 {
        &self.0.as_deref().map_or(&[0; ARENAS], |b| &b.0)[index]
    }
}

#[derive(Debug, Default)]
pub struct AstCold {
    pub mac_args: crate::arena::Arena<MacArgs>,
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
    pub asm_ops: crate::arena::Arena<AsmOp>,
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
    /// Sorted by the global expression id, including in deferred bodies.
    pub expr_hi_overflow: crate::arena::Arena<SpanOverflow>,
    /// lint-level attributes (`#[allow(..)]` ..) of expression statements: cfg stripping drops the
    /// statement wrapper, this keeps the attributes for the lint passes (expression -> attributes)
    pub stmt_attrs: crate::arena::Arena<AttrsStmt>,
    /// syntax the parser met that a feature gates, wherever it is written (cfg'd-out code and
    /// macro arguments included; rustc ParseSess::gated_spans): (feature, position). The
    /// feature is one of `GATED_SYNTAX` (a front image stores its index).
    pub gated_syntax: GatedSyntax,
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
    /// every path's segments (Path::segs indexes it)
    pub path_segs: crate::arena::Arena<PathSeg>,
    /// every block's statements (Block::stmts)
    pub stmts: crate::arena::Arena<Stmt>,
    /// child lists of nodes (call / tuple / array elements, patterns, types, struct literal
    /// fields, match arms, closure params, struct pattern fields)
    pub expr_lists: crate::arena::Arena<ExprId>,
    pub pat_lists: crate::arena::Arena<PatId>,
    pub ty_lists: crate::arena::Arena<TyId>,
    pub attrs: crate::arena::Arena<Attr>,
    /// Item signatures and children (all position-independent, including use-tree edges).
    pub fn_sigs: crate::arena::Arena<FnSig>,
    cold: Option<Box<AstCold>>,
    /// first id of each arena (in `ends` order): 0 for a file's tree; a file's lazily parsed
    /// fn bodies (`part`) continue its ids
    pub base: AstBases,
    /// the fn bodies the file's parse skipped (FnSig::lazy_body), parsed on the first need of
    /// any of them (parser::ParsedFile::part): their nodes, ids after this tree's
    pub part: std::sync::OnceLock<Box<Ast>>,
}

const _: () = assert!(std::mem::size_of::<Ast>() <= 512);

// The 57 numbered ID ranges. Root lists, saved statement attributes and gates use local lengths.
macro_rules! hot_arenas {
    ($visit:ident) => { $visit!(
        exprs: 0, pats: 1, tys: 2, blocks: 3, path_segs: 5, stmts: 6, expr_lists: 7, pat_lists: 8,
        ty_lists: 9, attrs: 21, items: 23, fn_sigs: 24,
    ) };
}

macro_rules! cold_arenas {
    ($visit:ident) => { $visit!(
        mac_args: 4, field_exprs: 10, arms: 11, closure_params: 12, field_pats: 13, qselfs: 14,
        generic_args: 15, fn_ptrs: 16, generic_arg_lists: 17, bounds: 18, generic_params: 19,
        ident_lists: 20, asm_ops: 22, params: 25, field_defs: 26, variants: 27, use_trees: 28,
        item_lists: 29, where_preds: 30, method_calls: 31, for_exprs: 32, closure_exprs: 33,
        struct_exprs: 34, mac_calls: 35, while_exprs: 36, let_stmts: 37, attrs_stmts: 38, use_items: 39,
        struct_items: 40, union_items: 41, enum_items: 42, alias_items: 43, trait_items: 44,
        trait_alias_items: 45, impl_items: 46, foreign_mods: 47, vis_paths: 48, generic_bindings: 49,
        generic_constraints: 50, paren_args: 51, block_attrs: 52, tuple_struct_pats: 53, struct_pats:
        54, path_seg_overflow: 55, expr_hi_overflow: 56,
    ) };
}


impl Ast {
    #[inline(always)]
    pub fn base_of(&self, idx: usize) -> u32 { self.base[idx] }

    pub fn bases(&self) -> [u32; ARENAS] { self.base.0.as_deref().map_or([0; ARENAS], |b| b.0) }

    pub fn set_base(&mut self, b: [u32; ARENAS]) {
        self.base.0 = b.iter().any(|&x| x != 0).then(|| Box::new(Bases(b)));
    }

    #[inline]
    pub fn cold(&self) -> Option<&AstCold> { self.cold.as_deref() }

    #[inline]
    pub fn cold_mut(&mut self) -> &mut AstCold { self.cold.get_or_insert_with(Default::default) }

    #[inline]
    pub fn cold_mut_if_present(&mut self) -> Option<&mut AstCold> { self.cold.as_deref_mut() }

    /// Disjoint arrays used together while cfg-stripping item fields and body nodes.
    pub fn cfg_arrays_mut(&mut self) -> Option<(&[Item], &[Attr], &mut crate::arena::Arena<FnSig>, &mut crate::arena::Arena<Expr>, &mut AstCold)> {
        Some((&self.items, &self.attrs, &mut self.fn_sigs, &mut self.exprs, self.cold.as_deref_mut()?))
    }

    #[inline]
    fn cold_slice<T: 'static>(&self, field: impl FnOnce(&AstCold) -> &crate::arena::Arena<T>) -> &[T] {
        self.cold().map_or(&[], |c| &field(c)[..])
    }

    #[inline]
    pub fn mac_calls(&self) -> &[MacCall] { self.cold_slice(|c| &c.mac_calls) }

    #[inline]
    pub fn gated_syntax(&self) -> &[(&'static str, u32)] {
        self.cold().filter(|c| !c.gated_syntax.is_empty()).map_or(&[], |c| &c.gated_syntax)
    }

    pub fn push_gated_syntax(&mut self, feature: &'static str, pos: u32) {
        self.cold_mut().gated_syntax.push((feature, pos));
    }

    #[inline]
    pub fn push_expr(&mut self, kind: ExprKind, lo: u32, hi: u32) -> ExprId {
        let id = ExprId(self.base_of(0) + self.exprs.len() as u32);
        let span_len = match hi.checked_sub(lo) {
            Some(d) if d < u32::from(u16::MAX) => d as u16,
            _ => {
                self.push_expr_hi_overflow(id.0, hi);
                u16::MAX
            }
        };
        self.exprs.push(Expr::from_parts(lo, span_len, kind));
        id
    }

    #[cold]
    #[inline(never)]
    fn push_expr_hi_overflow(&mut self, id: u32, hi: u32) {
        self.cold_mut().expr_hi_overflow.push(SpanOverflow { id, hi });
    }

    #[inline]
    pub fn expr_hi(&self, id: ExprId) -> u32 {
        self.expr(id).inline_hi().unwrap_or_else(|| self.expr_hi_overflow_lookup(id))
    }

    #[inline]
    pub fn expr_span(&self, id: ExprId) -> (u32, u32) {
        let e = self.expr(id);
        (e.lo, e.inline_hi().unwrap_or_else(|| self.expr_hi_overflow_lookup(id)))
    }

    #[cold]
    #[inline(never)]
    fn expr_hi_overflow_lookup(&self, id: ExprId) -> u32 {
        if (id.0.wrapping_sub(self.base_of(0)) as usize) < self.exprs.len() {
            let i = self.cold_slice(|c| &c.expr_hi_overflow).binary_search_by_key(&id.0, |row| row.id)
                .expect("expression with overflow length missing its span");
            self.cold_slice(|c| &c.expr_hi_overflow)[i].hi
        } else {
            self.part_or_panic("expr_hi_overflow", id.0).expr_hi_overflow_lookup(id)
        }
    }

    #[inline]
    pub fn expr(&self, id: ExprId) -> &Expr {
        match self.exprs.get(id.0.wrapping_sub(self.base_of(0)) as usize) {
            Some(x) => x,
            None => self.part_or_panic("expr", id.0).expr(id),
        }
    }
    #[inline]
    pub fn pat(&self, id: PatId) -> &Pat {
        match self.pats.get(id.0.wrapping_sub(self.base_of(1)) as usize) {
            Some(x) => x,
            None => self.part_or_panic("pat", id.0).pat(id),
        }
    }
    #[inline]
    pub fn ty(&self, id: TyId) -> &Ty {
        match self.tys.get(id.0.wrapping_sub(self.base_of(2)) as usize) {
            Some(x) => x,
            None => self.part_or_panic("ty", id.0).ty(id),
        }
    }
    #[inline]
    pub fn item(&self, id: ItemId) -> &Item {
        match self.items.get(id.0.wrapping_sub(self.base_of(23)) as usize) {
            Some(x) => x,
            None => self.part_or_panic("item", id.0).item(id),
        }
    }
    /// Whether this tree holds item `id`: in its own arrays, or in a lazily parsed part that is
    /// present. A reader that may come before the part's parse asks first.
    pub fn has_item(&self, id: ItemId) -> bool {
        if (id.0.wrapping_sub(self.base_of(23)) as usize) < self.items.len() {
            return true;
        }
        self.part.get().is_some_and(|p| p.has_item(id))
    }
    #[inline]
    pub fn block(&self, id: BlockId) -> &Block {
        match self.blocks.get(id.0.wrapping_sub(self.base_of(3)) as usize) {
            Some(x) => x,
            None => self.part_or_panic("block", id.0).block(id),
        }
    }
    pub fn push_block(&mut self, attrs: List<Attr>, stmts: List<Stmt>, lo: u32, hi: u32) -> BlockId {
        let id = BlockId(self.base_of(3) + self.blocks.len() as u32);
        let has_attrs = !attrs.is_empty();
        self.blocks.push(Block::new(stmts, has_attrs, lo, hi));
        if has_attrs {
            self.cold_mut().block_attrs.push(BlockAttrsRow { block: id, attrs });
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
        if (id.0.wrapping_sub(self.base_of(3)) as usize) < self.blocks.len() {
            let i = self.cold_slice(|c| &c.block_attrs)
                .binary_search_by_key(&id.0, |r| r.block.0)
                .expect("Block with has_attrs missing from Ast::block_attrs");
            self.cold_slice(|c| &c.block_attrs)[i].attrs
        } else {
            self.part_or_panic("block_attrs", id.0).block_attrs_slow(id)
        }
    }
    /// A built-in macro's parsed arguments (MacCall::args).
    #[inline]
    pub fn mac_arg(&self, i: u32) -> &MacArgs {
        match self.cold_slice(|c| &c.mac_args).get(i.wrapping_sub(self.base_of(4)) as usize) {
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
        let idx = self.base_of(55) + self.cold_slice(|c| &c.path_seg_overflow).len() as u32;
        self.cold_mut().path_seg_overflow.push(PathSegOverflow {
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
            let local = seg.overflow_index().wrapping_sub(self.base_of(55)) as usize;
            if let Some(slot) = self.cold_mut().path_seg_overflow.vec_mut().get_mut(local) {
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
        match self.cold_slice(|c| &c.path_seg_overflow).get(idx.wrapping_sub(self.base_of(55)) as usize) {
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
        let i = l.lo.wrapping_sub(self.base_of(5)) as usize;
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
        match self.cold_slice(|c| &c.qselfs).get(q.wrapping_sub(self.base_of(14)) as usize) {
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
        match self.cold_slice(|c| &c.generic_args).get(id.0.wrapping_sub(self.base_of(15)) as usize) {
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
        match self.cold_slice(|c| &c.fn_ptrs).get(id.0.wrapping_sub(self.base_of(16)) as usize) {
            Some(f) => f,
            None => self.part_or_panic("fn ptr", id.0).fn_ptr(id),
        }
    }
    /// An item function signature (in this tree or its lazily parsed part).
    #[inline]
    pub fn fn_sig(&self, id: FnSigId) -> &FnSig {
        match self.fn_sigs.get(id.0.wrapping_sub(self.base_of(24)) as usize) {
            Some(x) => x,
            None => self.part_or_panic("fn_sigs", id.0).fn_sig(id),
        }
    }
    /// Stores an item function signature (a tree being built).
    pub fn push_fn_sig(&mut self, x: FnSig) -> FnSigId {
        let id = FnSigId(self.base_of(24) + self.fn_sigs.len() as u32);
        self.fn_sigs.push(x);
        id
    }
    /// A use-tree path child (in this tree or its lazily parsed part).
    #[inline]
    pub fn use_tree(&self, id: UseTreeId) -> &UseTree {
        match self.cold_slice(|c| &c.use_trees).get(id.0.wrapping_sub(self.base_of(28)) as usize) {
            Some(x) => x,
            None => self.part_or_panic("use_trees", id.0).use_tree(id),
        }
    }
    /// Stores a use-tree path child (a tree being built).
    pub fn push_use_tree(&mut self, x: UseTree) -> UseTreeId {
        let id = UseTreeId(self.base_of(28) + self.cold_slice(|c| &c.use_trees).len() as u32);
        self.cold_mut().use_trees.push(x);
        id
    }
    /// Stores generic arguments (a tree being built).
    pub fn push_gargs(&mut self, g: GenericArgs) -> GenericArgsId {
        self.cold_mut().generic_args.push(g);
        GenericArgsId(self.base_of(15) + self.cold_slice(|c| &c.generic_args).len() as u32 - 1)
    }
    /// Stores a fn pointer type's signature (a tree being built).
    pub fn push_fn_ptr(&mut self, f: FnPtr) -> FnPtrId {
        self.cold_mut().fn_ptrs.push(f);
        FnPtrId(self.base_of(16) + self.cold_slice(|c| &c.fn_ptrs).len() as u32 - 1)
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
        let i = l.lo.wrapping_sub(self.base_of(<Ast as FlatArray<T>>::BASE)) as usize;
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
        match <Ast as FlatArray<T>>::array(self).get(r.id.wrapping_sub(self.base_of(<Ast as FlatArray<T>>::BASE)) as usize) {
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
        let b = self.base_of(<Ast as FlatArray<T>>::BASE);
        let a = <Ast as FlatArray<T>>::array_mut(self);
        &mut a[r.id.wrapping_sub(b) as usize]
    }
    /// Stores a row (a tree being built).
    pub fn push_row<T>(&mut self, x: T) -> Row<T>
    where
        Ast: FlatArray<T>,
    {
        let b = self.base_of(<Ast as FlatArray<T>>::BASE);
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
        let b = self.base_of(<Ast as FlatArray<T>>::BASE);
        if v.is_empty() {
            // Preserve the serialized start of an empty list without creating a cold arena.
            return List::new(b + <Ast as FlatArray<T>>::array(self).len() as u32, 0);
        }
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
        if let Some(s) = self.cold_slice(|c| &c.stmt_attrs).iter().find(|s| s.expr == e) { return s.attrs(); }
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
        (id.0.wrapping_sub(self.base_of(0)) as usize) < self.exprs.len() || self.part.get().map_or(false, |p| p.has_expr(id))
    }
    pub fn has_block(&self, id: BlockId) -> bool {
        (id.0.wrapping_sub(self.base_of(3)) as usize) < self.blocks.len() || self.part.get().map_or(false, |p| p.has_block(id))
    }
    /// Next ids of each arena after this tree (Ast::base order).
    pub fn ends(&self) -> [u32; ARENAS] {
        let mut ends = self.bases();
        macro_rules! hot { ($($f:ident: $i:literal,)*) => { $(ends[$i] += self.$f.len() as u32;)* }; }
        hot_arenas!(hot);
        if let Some(c) = self.cold() {
            macro_rules! cold { ($($f:ident: $i:literal,)*) => { $(ends[$i] += c.$f.len() as u32;)* }; }
            cold_arenas!(cold);
        }
        ends
    }
    /// Where this tree stands while it is built: a look-ahead parse is undone to it (undo_to).
    pub fn mark(&self) -> AstMark {
        AstMark { had_cold: self.cold.is_some(), ends: self.ends(), root_attrs: self.root_attrs.len(), root_items: self.root_items.len(), stmt_attrs: self.cold().map_or(0, |c| c.stmt_attrs.len()), gated_syntax: self.cold().map_or(0, |c| c.gated_syntax.len()) }
    }
    /// Takes away everything added since `m` (a parse that must leave no trace): every arena
    /// ends where it ended then, so what is parsed next gets the ids it would have had.
    pub fn undo_to(&mut self, m: &AstMark) {
        let base = self.bases();
        let len = |i: usize| (m.ends[i] - base[i]) as usize;
        // Exhaustive patterns make a new arena require a rollback rule.
        macro_rules! hot {
            ($($f:ident: $i:literal,)*) => {{
                let Ast { $($f,)* root_attrs, root_items, cold: _, base: _, part: _ } = self;
                $($f.truncate(len($i));)*
                root_attrs.truncate(m.root_attrs);
                root_items.truncate(m.root_items);
            }};
        }
        hot_arenas!(hot);
        if !m.had_cold {
            self.cold = None;
        } else if let Some(c) = self.cold.as_deref_mut() {
            macro_rules! cold {
                ($($f:ident: $i:literal,)*) => {{
                    let AstCold { $($f,)* stmt_attrs, gated_syntax } = c;
                    $($f.truncate(len($i));)*
                    stmt_attrs.truncate(m.stmt_attrs);
                    if gated_syntax.len() > m.gated_syntax { gated_syntax.truncate(m.gated_syntax); }
                }};
            }
            cold_arenas!(cold);
        }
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
    /// Heap use of the inline arenas and of the optional storage, respectively (excluding parts).
    pub fn heap_bytes(&self) -> (u64, u64) {
        macro_rules! hot { ($($f:ident: $i:literal,)*) => { 0 $(+ self.$f.heap_bytes())* }; }
        let hot = hot_arenas!(hot) + self.root_items.heap_bytes() + self.root_attrs.heap_bytes();
        let cold = self.cold().map_or(0, |c| {
            macro_rules! bytes { ($($f:ident: $i:literal,)*) => { 0 $(+ c.$f.heap_bytes())* }; }
            std::mem::size_of::<AstCold>() + cold_arenas!(bytes) + c.stmt_attrs.heap_bytes()
                + c.gated_syntax.rows.get().map_or(0, Vec::capacity) * std::mem::size_of::<(&str, u32)>()
        });
        (hot as u64, (cold + self.base.0.as_deref().map_or(0, std::mem::size_of_val)) as u64)
    }

    /// Release empty buffers and substantial slack in a finished tree.
    pub fn shrink(&mut self) {
        #[inline]
        fn shrink_vec<T>(v: &mut Vec<T>) {
            let slack = v.capacity() - v.len();
            if slack > 0 && (v.is_empty() || (slack > v.capacity() / 4 && slack.saturating_mul(std::mem::size_of::<T>()) >= 256)) {
                v.shrink_to_fit();
            }
        }
        #[inline]
        fn shrink_arena<T>(a: &mut crate::arena::Arena<T>) {
            if let crate::arena::Arena::Owned(v) = a { shrink_vec(v); }
        }
        macro_rules! hot { ($($f:ident: $i:literal,)*) => { $(shrink_arena(&mut self.$f);)* }; }
        hot_arenas!(hot);
        shrink_arena(&mut self.root_attrs);
        shrink_arena(&mut self.root_items);
        if let Some(c) = self.cold.as_deref_mut() {
            macro_rules! cold { ($($f:ident: $i:literal,)*) => {{
                $(shrink_arena(&mut c.$f);)*
                true $(&& c.$f.is_empty())*
            }}; }
            shrink_arena(&mut c.stmt_attrs);
            if let Some(rows) = c.gated_syntax.rows.get_mut() { shrink_vec(rows); }
            if cold_arenas!(cold) && c.stmt_attrs.is_empty() && c.gated_syntax.is_empty() {
                self.cold = None;
            }
        }
    }
    /// Mutable block (cfg stripping of a tree being built).
    pub fn block_mut(&mut self, id: BlockId) -> &mut Block {
        let b = self.base_of(3);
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
    fn ast_size_le_512_and_empty_allocates_no_cold_or_base() {
        let mut ast = Ast::default();
        assert!(std::mem::size_of::<Ast>() <= 512);
        ast.set_base([0; ARENAS]);
        assert!(ast.base.0.is_none() && ast.cold().is_none());
        assert_eq!(ast.heap_bytes(), (0, 0));
        let expr = ast.push_expr(ExprKind::Underscore, 0, 1);
        ast.stmts.push(Stmt::Expr(false, expr));
        ast.items.push(Item::new(false, [0; 4], List::EMPTY, Vis::PRIVATE, Ident::default(),
            ItemKind::Const(OptTyId::NONE, OptExprId(expr.0)), 0, 1));
        assert!(ast.push_list(Vec::<Arm>::new()).is_empty());
        assert!(ast.cold().is_none());
        let mark = ast.mark();
        ast.push_row(Arm { attrs: List::EMPTY, pat: PatId(0), guard: OptExprId::NONE, body: expr });
        ast.push_gated_syntax("coroutines", 1);
        assert!(ast.cold().is_some());
        ast.undo_to(&mark);
        assert!(ast.gated_syntax().is_empty());
        let small_cap = ast.exprs.vec_mut().capacity();
        ast.stmts.vec_mut().reserve(256);
        ast.shrink();
        assert_eq!(ast.exprs.vec_mut().capacity(), small_cap);
        assert_eq!(ast.stmts.vec_mut().capacity(), 1);
        assert!(ast.cold().is_none() && ast.base.0.is_none());

        ast.cold_mut().gated_syntax = GatedSyntax::mapped_from_dir(&[0, 7]).unwrap();
        let mark = ast.mark();
        let before = ast.heap_bytes();
        ast.shrink();
        ast.undo_to(&mark);
        let mapped = &ast.cold().unwrap().gated_syntax;
        let mut copy = mapped.clone();
        copy.push(("coroutines", 11));
        assert_eq!(&copy[..], &[("default_field_values", 7), ("coroutines", 11)]);
        assert!(mapped.rows.get().is_none(), "bookkeeping and mutating a clone keep the original lazy");
        assert_eq!(ast.gated_syntax(), &[("default_field_values", 7)]);
        assert!(ast.heap_bytes().1 > before.1, "the decoded gate vector is counted");
        assert!(GatedSyntax::mapped_from_dir(&[0, 7, u32::MAX, 11]).is_none(),
            "a bad feature index must be refused up front rather than silently dropped");
        ast.push_gated_syntax("coroutines", 13);
        ast.undo_to(&mark);
        assert_eq!(ast.gated_syntax(), &[("default_field_values", 7)]);
    }

    #[test]
    fn ast_part_non_zero_base_and_undo_roundtrip() {
        let mut ast = Ast::default();
        let name = Ident { lo: 0, hi: 300 };
        fn append(tree: &mut Ast, name: Ident, hi: u32) -> (ExprId, PathSeg) {
            (tree.push_expr(ExprKind::Underscore, 0, hi),
             tree.mk_path_seg(SegKind::Ident, name, GenericArgsId::NONE))
        }
        let (main_expr, main_seg) = append(&mut ast, name, 80_000);
        let mark = ast.mark();
        append(&mut ast, name, 81_000);
        ast.undo_to(&mark);
        let mut part = Ast::default();
        part.set_base(ast.ends());
        assert!(part.base.0.is_some() && part.cold().is_none());
        assert_eq!(part.ends(), ast.ends());
        let mark = part.mark();
        let (expr, seg) = append(&mut part, name, 90_000);
        part.undo_to(&mark);
        assert_eq!(part.ends(), ast.ends());
        let other = Ident { lo: 7, hi: 307 };
        let (kept_expr, kept_seg) = append(&mut part, other, 91_000);
        assert_eq!((expr, seg.overflow_index()), (kept_expr, kept_seg.overflow_index()));
        ast.part.set(Box::new(part)).unwrap();
        assert_eq!((ast.expr_hi(main_expr), ast.seg_name(main_seg)), (80_000, name));
        assert_eq!((ast.expr_hi(kept_expr), ast.seg_name(kept_seg)), (91_000, other));
    }

    #[test]
    fn expr_all_40_variants_round_trip_and_span_overflow() {
        use ExprKind as K;
        assert_eq!(std::mem::size_of::<Expr>(), 20);
        assert_eq!(std::mem::size_of::<SpanOverflow>(), 8);
        let (a, b) = (ExprId(21), ExprId(32));
        let block = BlockId(43);
        let id = Ident { lo: 54, hi: 65 };
        let label = OptIdent::from(Some(id));
        let some = OptExprId::from(Some(b));
        let none = OptExprId::NONE;
        let list = List::new(76, 87);
        let path = Path { segs: SegList::new(12, 3, true).with_qself(), lo: 98 };
        let cases = [
            K::Lit(LitKind::Int), K::Path(path), K::Unary(UnOp::Neg, a),
            K::Binary(BinOp::Add, a, b), K::Assign(a, b), K::AssignOp(BinOp::Add, a, b),
            K::Call(a, list), K::MethodCall(a, Row::new(9)), K::Field(a, id),
            K::TupleField(b, 5), K::Index(a, b), K::AddrOf(false, false, a),
            K::Cast(b, TyId(7)), K::Block(block, label), K::Unsafe(block),
            K::Async(ASYNC_PLAIN, block), K::ConstBlock(block), K::TryBlock(block),
            K::If(a, block, some), K::Let(PatId(10), b), K::Match(a, List::new(7, 9)),
            K::While(Row::new(11)), K::Loop(block, OptIdent::NONE), K::For(Row::new(13)),
            K::Break(label, none), K::Continue(label), K::Return(some),
            K::Closure(Row::new(15)), K::Tuple(list), K::Array(list), K::Repeat(a, b),
            K::Struct(Row::new(17)), K::Range(none, some, false), K::Try(a), K::Await(b),
            K::Mac(Row::new(19)), K::Paren(b), K::Underscore, K::Yield(none), K::Box(a),
        ];
        let round_trip = |tag, flags, kind| {
            let e = Expr::from_parts(300, 11, kind);
            assert_eq!((e.tag, e.flags), (tag, flags), "{kind:?}");
            assert_eq!(format!("{:?}", e.kind()), format!("{kind:?}"));
            assert_eq!(e.inline_hi(), Some(311));
        };
        assert_eq!(cases.len(), 40);
        for (tag, kind) in cases.into_iter().enumerate() { round_trip(tag as u8, 0, kind); }
        for (i, k) in [LitKind::Int, LitKind::Float, LitKind::Str, LitKind::ByteStr,
            LitKind::CStr, LitKind::RawStr, LitKind::Char, LitKind::Byte, LitKind::Bool(false),
            LitKind::Bool(true)].into_iter().enumerate() {
            round_trip(0, i as u8, K::Lit(k));
        }
        for (i, op) in [UnOp::Neg, UnOp::Not, UnOp::Deref].into_iter().enumerate() {
            round_trip(2, i as u8, K::Unary(op, a));
        }
        use BinOp::*;
        for (i, op) in [Add, Sub, Mul, Div, Rem, And, Or, BitXor, BitAnd, BitOr, Shl, Shr,
            Eq, Lt, Le, Ne, Ge, Gt].into_iter().enumerate() {
            round_trip(3, i as u8, K::Binary(op, a, b));
            round_trip(5, i as u8, K::AssignOp(op, a, b));
        }
        for flags in 0..4 { round_trip(11, flags, K::AddrOf(flags & 1 != 0, flags & 2 != 0, a)); }
        for mode in [ASYNC_PLAIN, ASYNC_MOVE, ASYNC_CLOSURE_BODY] { round_trip(15, mode, K::Async(mode, block)); }
        round_trip(32, 1, K::Range(some, none, true));

        let mut ast = Ast::default();
        for len in [0, 65534] {
            let id = ast.push_expr(K::Underscore, 17, 17 + len);
            assert_eq!(ast.expr(id).inline_hi(), Some(17 + len));
            assert_eq!(ast.expr_span(id), (17, 17 + len));
            assert!(ast.expr(id).match_arms().is_none());
        }
        assert!(ast.cold_slice(|c| &c.expr_hi_overflow).is_empty());
        for (lo, hi) in [(17, 17 + 65535), (17, 1_000_017), (500, 400)] {
            let id = ast.push_expr(K::Underscore, lo, hi);
            assert_eq!(ast.expr(id).inline_hi(), None);
            assert_eq!(ast.expr_span(id), (lo, hi));
            assert_eq!(ast.cold_slice(|c| &c.expr_hi_overflow).last(), Some(&SpanOverflow { id: id.0, hi }));
        }
        let mut part = Ast::default();
        part.set_base(ast.ends());
        assert_eq!((part.base_of(0), part.base_of(56)), (5, 3));
        let mark = part.mark();
        let discarded = part.push_expr(K::Underscore, 0, 70_000);
        part.undo_to(&mark);
        assert!(part.cold_slice(|c| &c.expr_hi_overflow).is_empty());
        let arms = List::new(3, 5);
        let m = part.push_expr(K::Match(a, arms), 23, 80_123);
        assert_eq!(discarded, m);
        let e = &mut part.exprs.vec_mut()[0];
        assert_eq!(e.match_arms(), Some(arms));
        let new_arms = List::new(8, 2);
        e.set_match_arms(new_arms);
        assert!(matches!(e.kind(), K::Match(scrut, l) if scrut == a && l == new_arms));
        assert_eq!(e.match_arms(), Some(new_arms));
        ast.part.set(Box::new(part)).unwrap();
        assert_eq!(ast.expr_hi(ExprId(4)), 400);
        assert_eq!(ast.expr_span(m), (23, 80_123));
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
        assert!(ast.cold_slice(|c| &c.path_seg_overflow).is_empty());

        let long = Ident { lo: 100, hi: 356 };
        let main = ast.mk_path_seg(SegKind::Super, long, GenericArgsId::NONE);
        assert!(main.is_overflow());
        assert_eq!(ast.seg_args(main), GenericArgsId::NONE);
        let mut part = Ast::default();
        part.set_base(ast.ends());
        assert_eq!(part.base_of(55), 1);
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
        assert_eq!(part.cold_slice(|c| &c.path_seg_overflow).len(), 1);
        let index = lazy.overflow_index();
        part.set_path_seg_args(&mut lazy, first_overflow_id);
        assert_eq!(lazy.overflow_index(), index, "updating a long name reuses its overflow row");
        assert_eq!(part.cold_slice(|c| &c.path_seg_overflow).len(), 1);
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
        let mut part = Ast::default();
        part.set_base(ast.ends());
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
        let mut part = Ast::default();
        part.set_base(ast.ends());
        let mark = part.mark();
        let discarded = part.push_block(ATTRS, List::EMPTY, 11, 12);
        part.push_row(BINDING);
        part.push_row(CONSTRAINT);
        part.push_row(PAREN);
        part.undo_to(&mark);
        assert!(part.cold_slice(|c| &c.block_attrs).is_empty());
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
