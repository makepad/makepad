// ported from N:rustc_type_ir/src/const_kind.rs @8d1a764
// ported from N:rustc_middle/src/ty/consts/valtree.rs @8d1a764
// ported from N:rustc_middle/src/ty/consts/int.rs @8d1a764
use crate::program::DefId;
use crate::types::{BoundVar, DebruijnIndex, RegionId, TyId, Types, UniverseIndex};
use crate::CachePadded;
use relax_session::sync::Mutex;
use std::num::NonZeroU8;
use std::ptr::NonNull;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct Const(pub u32);

impl Const {
    #[inline(always)]
    pub fn is_scratch(self) -> bool { crate::types::scratch::is_scratch_raw(self.0) }
}

/// Interned as two words, `[tag, id]` (every variant has one u32 payload, so no byte is
/// padding). The tags' high nibble (0x4) differs from every other list element's first word, so
/// a list of arguments never shares words with a list of another element type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(C, u32)]
pub enum GenericArg {
    Lifetime(RegionId) = 0x4000_0000,
    Type(TyId) = 0x4000_0001,
    Const(Const) = 0x4000_0002,
}

unsafe impl crate::types::ListElem for GenericArg {
    const WORDS: usize = 2;
    #[inline(always)]
    fn is_scratch(self) -> bool {
        match self {
            GenericArg::Type(t) => t.is_scratch(),
            GenericArg::Const(c) => c.is_scratch(),
            GenericArg::Lifetime(_) => false,
        }
    }
    #[inline(always)]
    fn has_infer(self, tys: &Types) -> bool {
        match self {
            GenericArg::Type(t) => tys.flags(t).intersects(crate::types::TypeFlags::HAS_ANY_INFER),
            GenericArg::Const(c) => tys.const_flags(c).0 & crate::types::TypeFlags::HAS_ANY_INFER.bits() != 0,
            GenericArg::Lifetime(r) => tys.is_re_var(r),
        }
    }
}
const _: () = {
    assert!(std::mem::size_of::<GenericArg>() == 8 && std::mem::align_of::<GenericArg>() == 4);
    assert!(std::mem::size_of::<Const>() == 4 && std::mem::align_of::<Const>() == 4);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ParamConst { pub index: u32 }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConstVid(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum InferConst { Var(ConstVid) }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BoundConst { pub var: BoundVar }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PlaceholderConst { pub universe: UniverseIndex, pub bound: BoundConst }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IsRigid { Yes, No }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AliasConstKind {
    Projection { def_id: DefId },
    InherentSelf { def_id: DefId },
    InherentImpl { def_id: DefId },
    Free { def_id: DefId },
    Anon { def_id: DefId },
}

/// An `AliasConstKind` without its item (`AliasTerm::Const` keeps it apart from the item so
/// the term stays three words).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AliasConstTag { Projection, InherentSelf, InherentImpl, Free, Anon }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AliasConst { pub kind: AliasConstKind, pub args: crate::types::List<GenericArg> }
const _: () = assert!(std::mem::size_of::<AliasConst>() == 12);

impl AliasConst {
    #[inline]
    pub fn new(tys: &Types, kind: AliasConstKind, args: &[GenericArg]) -> Self {
        Self { kind, args: tys.mk_list(args) }
    }
    #[inline(always)]
    pub fn args(self, tys: &Types) -> &[GenericArg] { tys.list(self.args) }
}

impl AliasConstKind {
    #[inline(always)]
    pub const fn tag(self) -> AliasConstTag {
        match self {
            Self::Projection { .. } => AliasConstTag::Projection,
            Self::InherentSelf { .. } => AliasConstTag::InherentSelf,
            Self::InherentImpl { .. } => AliasConstTag::InherentImpl,
            Self::Free { .. } => AliasConstTag::Free,
            Self::Anon { .. } => AliasConstTag::Anon,
        }
    }
    #[inline(always)]
    pub const fn from_tag(tag: AliasConstTag, def_id: DefId) -> Self {
        match tag {
            AliasConstTag::Projection => Self::Projection { def_id },
            AliasConstTag::InherentSelf => Self::InherentSelf { def_id },
            AliasConstTag::InherentImpl => Self::InherentImpl { def_id },
            AliasConstTag::Free => Self::Free { def_id },
            AliasConstTag::Anon => Self::Anon { def_id },
        }
    }
    pub fn def_id(self) -> DefId {
        match self {
            Self::Projection { def_id } | Self::InherentSelf { def_id } |
            Self::InherentImpl { def_id } | Self::Free { def_id } |
            Self::Anon { def_id } => def_id,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConstKind {
    Param(ParamConst),
    Infer(InferConst),
    Bound(DebruijnIndex, BoundConst),
    Placeholder(PlaceholderConst),
    Alias(IsRigid, AliasConst),
    Value(Value),
    Error,
}

/// int.rs:146,232,268: bits above the scalar's byte size are always zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(packed)]
pub struct ScalarInt { data: u128, size: NonZeroU8 }

impl ScalarInt {
    fn raw(data: u128, size: u8) -> Self {
        assert!(size <= 16);
        Self { data, size: NonZeroU8::new(size).expect("zero-sized scalar") }
    }

    pub fn try_from_uint(data: u128, size: u8) -> Option<Self> {
        let (value, overflow) = Self::truncate_from_uint(data, size);
        if overflow { None } else { Some(value) }
    }

    pub fn truncate_from_uint(data: u128, size: u8) -> (Self, bool) {
        assert!(size <= 16);
        let bits = if size == 16 { data } else { data & ((1u128 << (size as u32 * 8)) - 1) };
        let value = Self::raw(bits, size);
        (value, bits != data)
    }

    pub fn size(self) -> u8 { self.size.get() }

    pub fn to_bits(self, size: u8) -> u128 {
        assert_eq!(self.size.get(), size);
        self.data
    }
}

/// A value tree's content, borrowed from the interner that holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValTreeKind<'a> { Leaf(ScalarInt), Branch(&'a [Const]) }

/// An interned `ValTreeKind`. Permanent ids are canonical: equal ids are equal trees. A tree
/// holding a scratch constant, or an inference variable of an active scratch scope, lives in
/// that scope's frame, as such a `Const` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct ValTree(pub(crate) u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Value { pub ty: TyId, pub valtree: ValTree }

const _: () = {
    assert!(std::mem::size_of::<ValTree>() == 4 && !std::mem::needs_drop::<ValTree>());
    assert!(std::mem::size_of::<Value>() == 8);
    assert!(std::mem::size_of::<ConstKind>() == 16 && !std::mem::needs_drop::<ConstKind>());
};

/// Entries in an append-only arena of fixed-size chunks read without a lock (an id is handed out
/// only after its entry is written); an insert takes the shard of its key's hash, then `grow` for
/// the id. (One mutex over the whole table, taken by every read too, was the most contended lock
/// of makepad run's parallel app check: a third of ~1M acquisitions waited.)
struct Interned<T> {
    chunks: Box<[std::sync::atomic::AtomicPtr<T>]>,
    len: CachePadded<std::sync::atomic::AtomicU32>,
    ids: Box<[CachePadded<Mutex<crate::fxhash::HashMap<T, u32>>>]>,
    /// serialises chunk allocation and id assignment (ids stay dense)
    grow: CachePadded<Mutex<()>>,
}

const CONST_CHUNK_BITS: u32 = 12;
const CONST_CHUNK: usize = 1 << CONST_CHUNK_BITS;
const CONST_MAX_CHUNKS: usize = 1 << 13;
const CONST_SHARDS: usize = 32;

// SAFETY: the arena's chunks are owned by the interner; entries are written once before their id
// is handed out and never mutated after.
unsafe impl<T: Send> Send for Interned<T> {}
unsafe impl<T: Send + Sync> Sync for Interned<T> {}

impl<T> Default for Interned<T> {
    fn default() -> Self {
        Interned {
            chunks: (0..CONST_MAX_CHUNKS).map(|_| std::sync::atomic::AtomicPtr::new(std::ptr::null_mut())).collect(),
            len: CachePadded::new(std::sync::atomic::AtomicU32::new(0)),
            ids: (0..CONST_SHARDS).map(|_| CachePadded::new(Mutex::new(Default::default()))).collect(),
            grow: CachePadded::new(Mutex::new(())),
        }
    }
}

impl<T> Drop for Interned<T> {
    fn drop(&mut self) {
        const { assert!(!std::mem::needs_drop::<T>()) };
        for c in self.chunks.iter_mut() {
            let p = *c.get_mut();
            // SAFETY: `intern` allocated the chunk with this layout.
            if !p.is_null() { unsafe { std::alloc::dealloc(p as *mut u8, std::alloc::Layout::array::<T>(CONST_CHUNK).unwrap()) }; }
        }
    }
}

impl<T: Copy + Eq + std::hash::Hash> Interned<T> {
    fn shard(&self, key: &T) -> &Mutex<crate::fxhash::HashMap<T, u32>> {
        use std::hash::Hasher;
        let mut h = crate::fxhash::FxHasher::default();
        key.hash(&mut h);
        &self.ids[(h.finish() >> 40) as usize % CONST_SHARDS]
    }

    /// The id of `key`, if it is interned.
    fn find(&self, key: &T) -> Option<u32> {
        self.shard(key).lock().unwrap_or_else(|e| e.into_inner()).get(key).copied()
    }

    fn len(&self) -> usize {
        self.len.load(std::sync::atomic::Ordering::Acquire) as usize
    }

    #[inline]
    fn get(&self, id: u32) -> &T {
        let i = id as usize;
        // Acquire: pairs with the chunk's publication (whoever holds `id` got it after its entry
        // was written)
        let c = self.chunks[i >> CONST_CHUNK_BITS].load(std::sync::atomic::Ordering::Acquire);
        assert!(!c.is_null(), "relax: constant {} not interned", i);
        unsafe { &*c.add(i & (CONST_CHUNK - 1)) }
    }

    /// The id of `key`; a new one is stored as `keep(key)`, an equal key that lives as long as the
    /// interner.
    fn intern(&self, key: T, keep: impl FnOnce(T) -> T) -> u32 {
        let mut shard = self.shard(&key).lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = shard.get(&key) { return id; }
        let key = keep(key);
        let id = {
            let _g = self.grow.lock().unwrap_or_else(|e| e.into_inner());
            let i = self.len.load(std::sync::atomic::Ordering::Relaxed) as usize;
            let ci = i >> CONST_CHUNK_BITS;
            assert!(ci < CONST_MAX_CHUNKS, "relax: too many constants");
            let mut c = self.chunks[ci].load(std::sync::atomic::Ordering::Relaxed);
            if c.is_null() {
                let layout = std::alloc::Layout::array::<T>(CONST_CHUNK).unwrap();
                c = unsafe { std::alloc::alloc(layout) as *mut T };
                if c.is_null() { std::alloc::handle_alloc_error(layout); }
                self.chunks[ci].store(c, std::sync::atomic::Ordering::Release);
            }
            unsafe { c.add(i & (CONST_CHUNK - 1)).write(key) };
            self.len.store(i as u32 + 1, std::sync::atomic::Ordering::Release);
            i as u32
        };
        shard.insert(key, id);
        id
    }
}

/// A `ValTreeKind` as the interner stores it: a branch by pointer, which keeps the right to free
/// its box.
#[derive(Clone, Copy)]
enum ValTreeEntry { Leaf(ScalarInt), Branch(NonNull<[Const]>) }

// SAFETY: a branch's elements are never written after the entry is made, so any thread may read
// them; only `ConstInterner::drop`, which has exclusive access, frees them.
unsafe impl Send for ValTreeEntry {}
unsafe impl Sync for ValTreeEntry {}

impl ValTreeEntry {
    /// A lookup key over borrowed elements: it must not outlive `kind`'s borrow.
    fn key(kind: ValTreeKind<'_>) -> Self {
        match kind {
            ValTreeKind::Leaf(scalar) => Self::Leaf(scalar),
            ValTreeKind::Branch(b) => Self::Branch(NonNull::from(b)),
        }
    }

    /// This entry over a copy of its elements in a box of their own.
    fn owned(self) -> Self {
        match self.kind() {
            ValTreeKind::Leaf(_) => self,
            ValTreeKind::Branch(b) => Self::Branch(NonNull::new(Box::into_raw(Box::<[Const]>::from(b))).unwrap()),
        }
    }

    #[inline(always)]
    fn kind(&self) -> ValTreeKind<'_> {
        match self {
            Self::Leaf(scalar) => ValTreeKind::Leaf(*scalar),
            // SAFETY: the elements outlive the entry: a key is used within its elements' borrow,
            // and a stored entry's box lives until the interner drops.
            Self::Branch(b) => ValTreeKind::Branch(unsafe { b.as_ref() }),
        }
    }
}

impl PartialEq for ValTreeEntry {
    fn eq(&self, other: &Self) -> bool { self.kind() == other.kind() }
}
impl Eq for ValTreeEntry {}
impl std::hash::Hash for ValTreeEntry {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) { self.kind().hash(h) }
}

/// Const storage is separate from TyKind: u128 payloads do not enlarge type entries.
/// Branches contain typed constants (const_kind.rs:223), not untyped child valtrees.
///
/// Shared by every thread that type-checks or lowers, like the type interner.
#[derive(Default)]
pub(crate) struct ConstInterner {
    kinds: Interned<ConstKind>,
    /// A branch's elements are a boxed slice of their own, owned here (`drop` frees them): a
    /// string literal's tree may be longer than the list arena's chunks.
    valtrees: Interned<ValTreeEntry>,
}

impl Drop for ConstInterner {
    fn drop(&mut self) {
        // the shards' keys point into the boxes freed below
        self.valtrees.ids = Box::default();
        for i in 0..self.valtrees.len() as u32 {
            if let ValTreeEntry::Branch(b) = *self.valtrees.get(i) {
                // SAFETY: `ValTreeEntry::owned` made this pointer from a box, each entry its own;
                // no kind borrowed from `self` is left, and no entry is read again.
                drop(unsafe { Box::from_raw(b.as_ptr()) });
            }
        }
    }
}

impl ConstInterner {
    /// True iff `self`'s interned value trees and constants are an exact prefix of `live`'s.
    /// Safe under concurrent interning into `live` (`len` is Acquire, chunks published before `len`).
    pub(crate) fn is_prefix_of(&self, live: &ConstInterner) -> bool {
        fn prefix<T: Copy + Eq + std::hash::Hash>(a: &Interned<T>, b: &Interned<T>) -> bool {
            // (`a` may be growing too: one count bounds both)
            let n = a.len();
            n <= b.len() && (0..n as u32).all(|i| a.get(i) == b.get(i))
        }
        prefix(&self.valtrees, &live.valtrees) && prefix(&self.kinds, &live.kinds)
    }

    fn len(&self) -> usize { self.kinds.len() }

    /// (constants, value trees) that name only each other, while other threads intern: a kind is
    /// interned after what it names, so the counts of one moment are closed.
    fn closed_counts(&self) -> (u32, u32) {
        let _kinds = self.kinds.grow.lock().unwrap_or_else(|e| e.into_inner());
        let _valtrees = self.valtrees.grow.lock().unwrap_or_else(|e| e.into_inner());
        (self.kinds.len() as u32, self.valtrees.len() as u32)
    }

    /// The argument lists of every interned `ConstKind::Alias` (a restored image checks they are
    /// lists of its own arena).
    pub(crate) fn alias_arg_lists(&self) -> impl Iterator<Item = crate::types::List<GenericArg>> + '_ {
        (0..self.len() as u32).filter_map(|i| match self.kinds.get(i) { ConstKind::Alias(_, alias) => Some(alias.args), _ => None })
    }

    fn intern(&self, kind: ConstKind) -> Const {
        debug_assert!(!matches!(&kind, ConstKind::Alias(_, alias) if alias.args.is_scratch()), "relax: scratch alias arguments in the permanent const interner");
        debug_assert!(!matches!(&kind, ConstKind::Value(v) if v.valtree.is_scratch()), "relax: scratch value tree in the permanent const interner");
        Const(self.kinds.intern(kind, |kind| kind))
    }

    fn intern_valtree(&self, kind: ValTreeKind<'_>) -> ValTree {
        ValTree(self.valtrees.intern(ValTreeEntry::key(kind), ValTreeEntry::owned))
    }

    fn find_valtree(&self, kind: ValTreeKind<'_>) -> Option<ValTree> {
        self.valtrees.find(&ValTreeEntry::key(kind)).map(ValTree)
    }
}

impl Types {
    pub(crate) fn const_count(&self) -> usize {
        self.consts.len()
    }

    fn const_kind_scratch(&self, kind: &ConstKind) -> (bool, bool) {
        let (mut has_scratch_id, mut has_infer) = (false, false);
        match kind {
            ConstKind::Infer(_) => {
                has_infer = true;
            }
            ConstKind::Alias(_, alias) => {
                // a list holding a scratch id is itself scratch, so this needs no arena read
                if alias.args.is_scratch() {
                    has_scratch_id = true;
                } else {
                    use crate::types::ListElem;
                    has_infer = self.list(alias.args).iter().any(|a| a.has_infer(self));
                }
            }
            ConstKind::Value(value) => {
                has_scratch_id |= value.ty.is_scratch();
                has_infer |= self.flags(value.ty).intersects(crate::types::TypeFlags::HAS_ANY_INFER);
                // a tree holding a scratch id is itself scratch
                has_scratch_id |= value.valtree.is_scratch();
                if !has_infer && !has_scratch_id {
                    has_infer = value.valtree.try_to_branch(self).is_some_and(|b| b.iter().any(|&c| self.const_has_infer(c)));
                }
            }
            _ => {}
        }
        (has_scratch_id, has_infer)
    }

    pub fn intern_const(&self, kind: ConstKind) -> Const {
        let (has_scratch_id, has_infer) = self.const_kind_scratch(&kind);
        if has_scratch_id || (has_infer && self.scratch_active()) {
            return crate::types::scratch::intern_const(self.instance_id(), kind);
        }
        self.consts.intern(kind)
    }

    pub fn const_kind(&self, ct: Const) -> ConstKind {
        if ct.is_scratch() {
            return crate::types::scratch::const_kind(self.instance_id(), ct);
        }
        *self.consts.kinds.get(ct.0)
    }

    fn const_has_infer(&self, ct: Const) -> bool {
        self.const_flags(ct).0 & crate::types::TypeFlags::HAS_ANY_INFER.bits() != 0
    }

    fn intern_valtree(&self, kind: ValTreeKind<'_>) -> ValTree {
        if let ValTreeKind::Branch(b) = kind {
            use crate::types::scratch;
            if b.iter().any(|c| c.is_scratch()) {
                return scratch::intern_valtree(self.instance_id(), kind);
            }
            if self.scratch_active() && b.iter().any(|&c| self.const_has_infer(c)) {
                // The frame first, as `mk_list`: a tree already interned there keeps its id even
                // if another thread has interned the same one globally since.
                return scratch::find_valtree(self.instance_id(), kind)
                    .or_else(|| self.consts.find_valtree(kind))
                    .unwrap_or_else(|| scratch::intern_valtree(self.instance_id(), kind));
            }
        }
        self.consts.intern_valtree(kind)
    }
}

impl ValTree {
    #[inline(always)]
    pub fn is_scratch(self) -> bool { crate::types::scratch::is_scratch_raw(self.0) }
    #[inline]
    pub fn kind(self, tys: &Types) -> ValTreeKind<'_> {
        if self.is_scratch() {
            return crate::types::scratch::valtree_kind(tys.instance_id(), self);
        }
        tys.consts.valtrees.get(self.0).kind()
    }
    /// Whether both are the same tree. Ids decide it, except that a scratch frame may hold
    /// another copy of a tree interned outside it.
    pub fn same(self, other: Self, tys: &Types) -> bool {
        self == other || ((self.is_scratch() || other.is_scratch()) && self.kind(tys) == other.kind(tys))
    }
    pub fn zst(tys: &Types) -> Self { Self::from_branches(tys, &[]) }
    pub fn from_scalar_int(tys: &Types, scalar: ScalarInt) -> Self {
        tys.intern_valtree(ValTreeKind::Leaf(scalar))
    }
    pub fn from_branches(tys: &Types, branches: &[Const]) -> Self {
        tys.intern_valtree(ValTreeKind::Branch(branches))
    }
    #[inline]
    pub fn try_to_leaf(self, tys: &Types) -> Option<ScalarInt> {
        match self.kind(tys) { ValTreeKind::Leaf(scalar) => Some(scalar), ValTreeKind::Branch(_) => None }
    }
    #[inline]
    pub fn try_to_branch(self, tys: &Types) -> Option<&[Const]> {
        match self.kind(tys) { ValTreeKind::Branch(branches) => Some(branches), ValTreeKind::Leaf(_) => None }
    }
}

impl Const {
    /// rustc_type_ir/src/flags.rs: cached inference flags in rustc; walk this
    /// concrete arena until consts participate in Relax's structural type flags.
    pub fn has_non_region_infer(self, tys: &Types) -> bool {
        let mut todo = vec![self];
        while let Some(ct) = todo.pop() {
            match tys.const_kind(ct) {
                ConstKind::Infer(_) => return true,
                ConstKind::Alias(_, alias) => {
                    for arg in tys.list(alias.args) {
                        match arg {
                            GenericArg::Type(ty) => { if tys.has_infer(*ty) { return true; } }
                            GenericArg::Const(ct) => todo.push(*ct),
                            GenericArg::Lifetime(_) => {}
                        }
                    }
                }
                ConstKind::Value(value) => {
                    if tys.has_infer(value.ty) { return true; }
                    if let Some(branches) = value.valtree.try_to_branch(tys) { todo.extend_from_slice(branches); }
                }
                _ => {}
            }
        }
        false
    }

    pub fn new_value(tys: &Types, valtree: ValTree, ty: TyId) -> Self {
        tys.intern_const(ConstKind::Value(Value { ty, valtree }))
    }

    pub fn try_to_value(self, tys: &Types) -> Option<Value> {
        match tys.const_kind(self) { ConstKind::Value(value) => Some(value), _ => None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::Prim;
    use crate::types::{RegionKind, TyKind};

    fn scalar(tys: &Types, ty: TyId, bits: u128, size: u8) -> Const {
        Const::new_value(tys, ValTree::from_scalar_int(tys, ScalarInt::try_from_uint(bits, size).unwrap()), ty)
    }

    #[test]
    fn scalar_identity_preserves_type_size_and_all_128_bits() {
        let tys = Types::new();
        let u128_ = tys.intern(TyKind::Int(Prim::U128));
        let zero = scalar(&tys, u128_, 0, 16);
        let high = scalar(&tys, u128_, 1u128 << 127, 16);
        assert_ne!(zero, high);
        assert_eq!(high, scalar(&tys, u128_, 1u128 << 127, 16));
        assert_eq!(high.try_to_value(&tys).unwrap().valtree.try_to_leaf(&tys).unwrap().to_bits(16), 1u128 << 127);
        assert_ne!(scalar(&tys, tys.u8_, 1, 1), scalar(&tys, tys.bool_, 1, 1));
        assert!(ScalarInt::try_from_uint(256, 1).is_none());
        assert!(ScalarInt::try_from_uint(u128::MAX, 16).is_some());
        let (byte, overflow) = ScalarInt::truncate_from_uint(257, 1);
        assert!(overflow);
        assert_eq!(byte.to_bits(1), 1);
    }

    #[test]
    fn aggregate_branches_retain_typed_fields() {
        let tys = Types::new();
        let byte = scalar(&tys, tys.u8_, 7, 1);
        let boolean = scalar(&tys, tys.bool_, 1, 1);
        let fields = ValTree::from_branches(&tys, &[byte, boolean]);
        let value = Const::new_value(&tys, fields, tys.intern(TyKind::Tuple(tys.mk_list(&[tys.u8_, tys.bool_]))));
        assert_eq!(value.try_to_value(&tys).unwrap().valtree, fields);
        assert_eq!(fields.try_to_branch(&tys), Some(&[byte, boolean][..]));
        assert_eq!(boolean.try_to_value(&tys).unwrap().ty, tys.bool_);
        assert_eq!(ValTree::zst(&tys).try_to_branch(&tys), Some(&[][..]));
        assert!(fields.try_to_leaf(&tys).is_none());
    }

    #[test]
    fn branches_longer_than_a_list_chunk_intern_and_restore() {
        let live = Types::new();
        let bytes = |tys: &Types, last: u128| -> Vec<Const> {
            let mut all: Vec<Const> = (0..70_000u128).map(|i| scalar(tys, tys.u8_, i % 251, 1)).collect();
            all.push(scalar(tys, tys.u8_, last, 1));
            all
        };
        let (a, b) = (bytes(&live, 1), bytes(&live, 2));
        let (big, other) = (ValTree::from_branches(&live, &a), ValTree::from_branches(&live, &b));
        assert_ne!(big, other);
        assert_eq!(ValTree::from_branches(&live, &a), big);
        assert!(big.try_to_branch(&live) == Some(&a[..]) && other.try_to_branch(&live) == Some(&b[..]));
        assert!(big.try_to_leaf(&live).is_none());
        let slice = live.intern(TyKind::Slice(live.u8_));
        let value = Const::new_value(&live, big, slice);
        assert_eq!(Const::new_value(&live, big, slice), value);

        let image = Box::leak(live.collected_image().unwrap().into_boxed_slice());
        let mut restored = Types::restore_collected(image).unwrap();
        assert!(restored.is_prefix_of(&live));
        assert_eq!(value.try_to_value(&restored).unwrap(), Value { ty: slice, valtree: big });
        assert!(big.try_to_branch(&restored) == Some(&a[..]) && other.try_to_branch(&restored) == Some(&b[..]));
        assert_eq!(a[7].try_to_value(&restored).unwrap().valtree.try_to_leaf(&restored).unwrap().to_bits(1), 7);
        assert_eq!(ValTree::from_branches(&restored, &a), big);
        assert_eq!(ValTree::zst(&restored), ValTree::zst(&live));

        // a tree interned after the image, which no constant names, tops up at its id
        let late = ValTree::from_branches(&live, &a[..69_000]);
        restored.top_up_from(&live).unwrap();
        assert!(late.try_to_branch(&restored) == Some(&a[..69_000]));
        // equal constants, but another tree at the late one's id
        let foreign = Types::restore_collected(image).unwrap();
        ValTree::from_branches(&foreign, &a[..68_000]);
        assert!(!foreign.is_prefix_of(&live));
    }

    #[test]
    fn value_trees_intern_to_one_id_across_threads_and_images_are_closed() {
        let tys = Types::new();
        let tree = |i: u32| {
            let field = scalar(&tys, tys.u32_, i as u128, 4);
            let pair = Const::new_value(&tys, ValTree::from_branches(&tys, &[field, field]), tys.unit);
            ValTree::from_branches(&tys, &[pair, field])
        };
        std::thread::scope(|s| {
            let threads: Vec<_> = (0..4u32).map(|t| s.spawn(move || (0..5_000).map(|i| (i + t * 1_201) % 5_000).map(|i| (i, tree(i))).collect::<Vec<_>>())).collect();
            for _ in 0..4 {
                let image = tys.collected_image().unwrap();
                assert!(Types::restore_collected(Box::leak(image.into_boxed_slice())).is_some(), "an image taken while the threads interned");
            }
            for t in threads { for (i, id) in t.join().unwrap() { assert_eq!(id, tree(i)); } }
        });
    }

    #[test]
    fn scratch_value_trees_stay_in_their_frame() {
        let tys = Types::new();
        let byte = scalar(&tys, tys.u8_, 7, 1);
        let permanent = ValTree::from_branches(&tys, &[byte]);
        let trees = tys.consts.valtrees.len();
        for _ in 0..2 {
            let _guard = tys.enter_scratch();
            let var = tys.intern_const(ConstKind::Infer(InferConst::Var(ConstVid(0))));
            let elems = vec![var; 70_000];
            let big = ValTree::from_branches(&tys, &elems);
            let small = ValTree::from_branches(&tys, &[byte, var]);
            assert!(big.is_scratch() && small.is_scratch() && big != small);
            assert_eq!(ValTree::from_branches(&tys, &elems), big);
            assert!(big.try_to_branch(&tys) == Some(&elems[..]));
            assert_eq!(small.try_to_branch(&tys), Some(&[byte, var][..]));
            assert!(Const::new_value(&tys, small, tys.unit).is_scratch());
            assert_eq!(ValTree::from_branches(&tys, &[byte]), permanent);
            // an inner frame's copy is another id for the same tree
            let _inner = tys.enter_scratch();
            let copy = ValTree::from_branches(&tys, &[byte, var]);
            assert!(copy != small && copy.same(small, &tys) && !copy.same(big, &tys) && !copy.same(permanent, &tys));
        }
        assert_eq!(tys.consts.valtrees.len(), trees);
    }

    #[test]
    fn permanent_trees_keep_their_id_in_a_scratch_frame() {
        struct Swap(Const, Const);
        impl crate::types::fold::TypeFolder for Swap {
            fn fold_const(&mut self, tys: &Types, ct: Const, depth: u32) -> Const {
                if ct == self.0 { self.1 } else if ct == self.1 { self.0 } else { crate::types::fold::super_fold_const(tys, ct, self, depth) }
            }
        }
        struct Keep;
        impl crate::types::fold::TypeFolder for Keep {}
        use crate::types::fold::super_fold_const;

        let tys = Types::new();
        let var = |i| tys.intern_const(ConstKind::Infer(InferConst::Var(ConstVid(i))));
        // interned with no scope active, so permanent though they hold inference variables
        let (a, b) = (var(0), var(1));
        let (ab, ba) = (ValTree::from_branches(&tys, &[a, b]), ValTree::from_branches(&tys, &[b, a]));
        let value = Const::new_value(&tys, ab, tys.unit);
        assert!(!a.is_scratch() && !ab.is_scratch() && !value.is_scratch());

        let _guard = tys.enter_scratch();
        assert_eq!(ValTree::from_branches(&tys, &[a, b]), ab);
        assert_eq!(super_fold_const(&tys, value, &mut Keep, 0), value);
        let swapped = super_fold_const(&tys, value, &mut Swap(a, b), 0);
        assert_eq!(swapped.try_to_value(&tys).unwrap().valtree, ba);
        assert_eq!(super_fold_const(&tys, swapped, &mut Swap(a, b), 0).try_to_value(&tys).unwrap().valtree, ab);

        // a tree the frame interned first keeps that id once a permanent copy exists
        let own = ValTree::from_branches(&tys, &[a, a]);
        assert!(own.is_scratch());
        let global = crate::types::scratch::permanent(|| ValTree::from_branches(&tys, &[a, a]));
        assert!(!global.is_scratch() && own.same(global, &tys));
        assert_eq!(ValTree::from_branches(&tys, &[a, a]), own);
    }

    #[test]
    fn corrupt_images_are_refused() {
        use crate::crate_image::{Codec, Decode};
        let restores = |image: &[u8]| ConstInterner::get(&mut Decode::new(image)).is_some();
        let image = |trees: usize, kinds: usize, kind: Option<ConstKind>| {
            let mut w = Vec::new();
            trees.put(&mut w);
            kinds.put(&mut w);
            if let Some(kind) = kind { kind.put(&mut w); }
            w
        };
        assert!(restores(&image(0, 0, None)));
        assert!(restores(&image(0, 1, Some(ConstKind::Error))));
        for count in [CONST_MAX_CHUNKS * CONST_CHUNK + 1, u32::MAX as usize] {
            // refused at the count, with every entry still unread
            for (image, unread) in [(image(count, 0, None), 4), (image(0, count, Some(ConstKind::Error)), 1)] {
                let mut r = Decode::new(&image);
                assert!(ConstInterner::get(&mut r).is_none());
                assert_eq!(r.bytes.len(), unread);
            }
        }
        // the alias's argument list is its last word; the encoder refuses to write a scratch one
        let args = crate::types::List::from_raw(1);
        let mut alias = image(0, 1, Some(ConstKind::Alias(IsRigid::No, AliasConst { kind: AliasConstKind::Free { def_id: DefId(1) }, args })));
        assert!(restores(&alias));
        let at = alias.len() - 4;
        assert_eq!(alias[at..], 1u32.to_le_bytes());
        alias[at..].copy_from_slice(&(crate::types::scratch::SCRATCH_BIT | 1).to_le_bytes());
        assert!(!restores(&alias));
    }

    #[test]
    fn aliases_include_lifetime_type_and_const_arguments() {
        let tys = Types::new();
        let region = tys.intern_region(RegionKind::ReStatic);
        let n = scalar(&tys, tys.usize_, 3, 8);
        let args = tys.mk_list(&[GenericArg::Lifetime(region), GenericArg::Type(tys.bool_), GenericArg::Const(n)]);
        let alias = AliasConst { kind: AliasConstKind::Projection { def_id: DefId(1) }, args };
        let a = tys.intern_const(ConstKind::Alias(IsRigid::No, alias));
        assert_eq!(a, tys.intern_const(ConstKind::Alias(IsRigid::No, alias)));
        assert_ne!(a, tys.intern_const(ConstKind::Alias(IsRigid::Yes, alias)));
        let b = tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst { kind: AliasConstKind::Anon { def_id: DefId(1) }, args }));
        assert_ne!(a, b);
        let ConstKind::Alias(_, alias) = tys.const_kind(a) else { panic!() };
        assert_eq!(alias.args(&tys)[0], GenericArg::Lifetime(region));
        assert_eq!(alias.args(&tys)[2], GenericArg::Const(n));
    }
}

impl Const {
    /// rustc_middle/src/ty/consts.rs: scalar usize constants use the target width.
    pub fn from_target_usize(tys: &Types, value: u64) -> Self {
        Self::new_value(tys, ValTree::from_scalar_int(tys, ScalarInt::try_from_uint(value as u128, tys.ptr_bytes as u8).unwrap()), tys.usize_)
    }

    pub fn try_to_target_usize(self, tys: &Types) -> Option<u64> {
        let value = self.try_to_value(tys)?;
        if value.ty != tys.usize_ { return None; }
        Some(value.valtree.try_to_leaf(tys)?.to_bits(tys.ptr_bytes as u8) as u64)
    }
}

impl Types {
    pub fn const_usize(&self, value: u64) -> Const { Const::from_target_usize(self, value) }

    pub(crate) fn subst_const(&self, ct: Const, args: &[TyId], depth: u32) -> Const {
        struct Subst<'a> { args: &'a [TyId] }
        impl crate::types::fold::TypeFolder for Subst<'_> {
            fn fold_ty(&mut self, tys: &Types, ty: TyId, depth: u32) -> TyId { tys.subst_at_depth(ty, self.args, depth) }
            fn fold_const(&mut self, tys: &Types, ct: Const, depth: u32) -> Const {
                if let ConstKind::Param(param) = tys.const_kind(ct) {
                    if let Some(&arg) = self.args.get(param.index as usize) {
                        let crate::types::TyKind::Const(value) = tys.kind(arg) else { panic!("type argument for const parameter") };
                        return tys.shift_const(*value, depth, false);
                    }
                }
                crate::types::fold::super_fold_const(tys, ct, self, depth)
            }
        }
        use crate::types::fold::TypeFolder;
        Subst { args }.fold_const(self, ct, depth)
    }

    pub(crate) fn replace_const(&self, ct: Const, pairs: &[(TyId, TyId)]) -> Const {
        struct Replace<'a> { pairs: &'a [(TyId, TyId)] }
        impl crate::types::fold::TypeFolder for Replace<'_> {
            fn fold_ty(&mut self, tys: &Types, ty: TyId, _: u32) -> TyId { tys.replace(ty, self.pairs) }
        }
        use crate::types::fold::TypeFolder;
        Replace { pairs }.fold_const(self, ct, 0)
    }

    pub(crate) fn erase_const_regions(&self, ct: Const, all: bool) -> Const {
        struct Erase { all: bool }
        impl crate::types::fold::TypeFolder for Erase {
            fn fold_ty(&mut self, tys: &Types, ty: TyId, _: u32) -> TyId {
                if self.all { tys.erase_all_regions(ty) } else { tys.erase_regions(ty) }
            }
            fn fold_region(&mut self, tys: &Types, region: RegionId, _: u32) -> RegionId {
                if self.all { RegionId::ERASED } else { tys.erase_region(region) }
            }
        }
        use crate::types::fold::TypeFolder;
        Erase { all }.fold_const(self, ct, 0)
    }

    pub fn shift_const(&self, ct: Const, amount: u32, out: bool) -> Const {
        use crate::types::fold::TypeFolder;
        crate::types::fold::Shifter { amount, out }.fold_const(self, ct, 0)
    }
}

impl Types {
    /// Const arguments occupy an interned slot in Relax's compact declaration
    /// argument list; the slot contains the native Const handle, never its bits.
    pub fn expect_const(&self, arg: TyId) -> Const {
        match self.kind(arg) {
            crate::types::TyKind::Const(ct) => *ct,
            _ => panic!("expected a const argument"),
        }
    }

    pub fn const_to_string(&self, ct: Const) -> String {
        match self.const_kind(ct) {
            ConstKind::Value(value) => match value.valtree.kind(self) {
                ValTreeKind::Leaf(bits) => format!("{}", bits.to_bits(bits.size())),
                ValTreeKind::Branch(_) => "{aggregate}".into(),
            },
            ConstKind::Param(p) => format!("N{}", p.index),
            // rustc_middle/src/ty/print/pretty.rs pretty_print_const: an inference variable is `_`
            ConstKind::Infer(InferConst::Var(_)) => "_".into(),
            ConstKind::Bound(d, b) => format!("^{}.C{}", d, b.var.0),
            ConstKind::Placeholder(p) => format!("!{}.C{}", p.universe.0, p.bound.var.0),
            ConstKind::Alias(_, alias) => format!("const#{}", alias.kind.def_id().0),
            ConstKind::Error => "{error}".into(),
        }
    }
}

#[cfg(test)]
mod array_tests {
    use super::*;
    use crate::types::{TyKind, RegionKind, TypeFlags};

    #[test]
    fn native_lengths_keep_usize_max_and_substitute_inside_nominal_args() {
        let tys = Types::new();
        let full = tys.mk_array(tys.unit, tys.const_usize(u64::MAX));
        let TyKind::Array(_, n) = tys.kind(full) else { panic!() };
        assert_eq!(n.try_to_target_usize(&tys), Some(u64::MAX));
        let param = tys.intern_const(ConstKind::Param(ParamConst { index: 0 }));
        let arr = tys.mk_array(tys.u32_, param);
        let nominal = tys.intern(TyKind::Adt(DefId(1), tys.mk_list(&[tys.intern(TyKind::Const(param)), arr]), crate::types::RegionArgsId::EMPTY));
        assert!(tys.flags(nominal).contains(TypeFlags::HAS_TY_PARAM));
        let arg = tys.intern(TyKind::Const(tys.const_usize(7)));
        let instantiated = tys.subst(nominal, &[arg]);
        let TyKind::Adt(_, args, _) = tys.kind(instantiated) else { panic!() };
        let args = tys.list(*args);
        assert_eq!(args[0], arg);
        assert_eq!(args[1], tys.mk_array(tys.u32_, tys.const_usize(7)));
    }

    #[test]
    fn array_const_flags_and_region_folding_follow_alias_arguments() {
        let tys = Types::new();
        let region = tys.intern_region(RegionKind::ReLateParam(crate::types::RegionScope::Item(DefId(1)), crate::types::LateParamKind::Anon(0)));
        let alias = AliasConst::new(&tys, AliasConstKind::Anon { def_id: DefId(2) }, &[GenericArg::Lifetime(region)]);
        let ct = tys.intern_const(ConstKind::Alias(IsRigid::No, alias));
        let arr = tys.mk_array(tys.u8_, ct);
        assert!(tys.flags(arr).contains(TypeFlags::HAS_FREE_REGIONS));
        assert!(tys.may_project(arr));
        let erased = tys.erase_regions(arr);
        assert_ne!(arr, erased);
        assert_eq!(tys.map_regions(arr, &|_, _| crate::types::RegionId::ERASED, 0), erased);
        let TyKind::Array(_, n) = tys.kind(erased) else { panic!() };
        let ConstKind::Alias(_, alias) = tys.const_kind(*n) else { panic!() };
        assert_eq!(alias.args(&tys)[0], GenericArg::Lifetime(crate::types::RegionId::ERASED));
    }
}

// The collected graph retains arena IDs; the disk code cache uses structural keys.
mod collected {
    use super::*;
    use crate::crate_image::{Codec, Decode};
    crate::collected_id!(ConstVid);
    crate::collected_fields!(ParamConst, index);
    crate::collected_fields!(BoundConst, var);
    crate::collected_fields!(PlaceholderConst, universe, bound);
    crate::collected_fields!(AliasConst, kind, args);
    crate::collected_fields!(Value, ty, valtree);
    crate::collected_enum!(GenericArg; 0 => Lifetime(r), 1 => Type(t), 2 => Const(c));
    crate::collected_enum!(InferConst; 0 => Var(v));
    crate::collected_enum!(IsRigid; 0 => Yes, 1 => No);
    crate::collected_enum!(ConstKind; 0 => Param(p), 1 => Infer(v), 2 => Bound(d,b), 3 => Placeholder(p), 4 => Alias(r,a), 5 => Value(v), 6 => Error);
    impl Codec for ScalarInt {
        fn put(&self, w: &mut Vec<u8>) { self.size().put(w); self.to_bits(self.size()).put(w); }
        fn get(r: &mut Decode<'_>) -> Option<Self> {
            let size = u8::get(r)?; if size == 0 || size > 16 { return None; }
            Self::try_from_uint(u128::get(r)?, size)
        }
    }
    impl ValTreeKind<'_> {
        pub(crate) fn put(&self, w: &mut Vec<u8>) {
            match self {
                Self::Leaf(s) => { 0u8.put(w); s.put(w); }
                Self::Branch(b) => { 1u8.put(w); b.len().put(w); for c in *b { c.put(w); } }
            }
        }
    }
    impl Codec for AliasConstKind {
        fn put(&self, w: &mut Vec<u8>) {
            (match self { Self::Projection { .. } => 0u8, Self::InherentSelf { .. } => 1, Self::InherentImpl { .. } => 2, Self::Free { .. } => 3, Self::Anon { .. } => 4 }).put(w);
            self.def_id().put(w);
        }
        fn get(r: &mut Decode<'_>) -> Option<Self> {
            let tag = u8::get(r)?; let def_id = Codec::get(r)?;
            Some(match tag { 0 => Self::Projection { def_id }, 1 => Self::InherentSelf { def_id }, 2 => Self::InherentImpl { def_id }, 3 => Self::Free { def_id }, 4 => Self::Anon { def_id }, _ => return None })
        }
    }
    impl Codec for ConstInterner {
        fn put(&self, w: &mut Vec<u8>) {
            let (kinds, valtrees) = self.closed_counts();
            (valtrees as usize).put(w);
            for i in 0..valtrees { self.valtrees.get(i).kind().put(w); }
            (kinds as usize).put(w);
            for i in 0..kinds { self.kinds.get(i).put(w); }
        }
        fn get(r: &mut Decode<'_>) -> Option<Self> {
            // more entries than the table holds: a corrupt count
            let count = |r: &mut Decode<'_>| usize::get(r).filter(|&n| n <= CONST_MAX_CHUNKS * CONST_CHUNK);
            let table = Self::default();
            for i in 0..count(r)? {
                let tree = match u8::get(r)? {
                    0 => table.intern_valtree(ValTreeKind::Leaf(Codec::get(r)?)),
                    1 => table.intern_valtree(ValTreeKind::Branch(&Vec::<Const>::get(r)?)),
                    _ => return None,
                };
                if tree != ValTree(i as u32) { return None; }
            }
            let valtrees = table.valtrees.len();
            for i in 0..count(r)? {
                let kind = ConstKind::get(r)?;
                match kind {
                    ConstKind::Value(v) if v.valtree.0 as usize >= valtrees => return None,
                    ConstKind::Alias(_, a) if a.args.is_scratch() => return None,
                    _ => {}
                }
                if table.intern(kind) != Const(i as u32) { return None; }
            }
            let kinds = table.len();
            let closed = (0..valtrees as u32).all(|i| match table.valtrees.get(i).kind() {
                ValTreeKind::Branch(b) => b.iter().all(|c| (c.0 as usize) < kinds),
                ValTreeKind::Leaf(_) => true,
            });
            closed.then_some(table)
        }
    }
}
