//! The interner's IDs are part of a collected graph, including its resolved array lengths.
//! Restore entries verbatim instead of interning them again (which would change those IDs).
use super::*;
use crate::crate_image::{Codec, Decode};
use std::sync::atomic::Ordering;

crate::collected_id!(UniverseIndex, BoundVar);

struct Semantic {
    types: *const Types,
    hashes: Vec<Option<u128>>,
}
crate::memo_local! {
    static SEMANTIC: std::cell::RefCell<Option<Semantic>>;
}
struct SemanticGuard(Option<Semantic>);
impl Drop for SemanticGuard {
    fn drop(&mut self) { SEMANTIC.with(|s| { s.replace(self.0.take()); }); }
}
impl Types {
    /// Verification-only encoding uses structural identities, including lifetimes and
    /// tagged const-generic array lengths. Parallel collection assigns nondeterministic IDs.
    pub fn with_semantic_ids<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = SemanticGuard(SEMANTIC.with(|s| s.replace(Some(Semantic {
            types: self, hashes: vec![None; self.len()],
        }))));
        f()
    }
}
impl Codec for TyId {
    fn put(&self, w: &mut Vec<u8>) {
        assert!(!self.is_scratch(), "relax: scratch TyId cannot be serialized");
        // Cache publication can run from atexit, after verification's TLS was destroyed.
        let semantic = SEMANTIC.try_with(|s| s.borrow().as_ref().map(|s| (s.types, s.hashes[self.0 as usize]))).ok().flatten();
        let Some((types, hash)) = semantic else { self.0.put(w); return; };
        let hash = hash.unwrap_or_else(|| {
            // The scoped guard holds a borrow of Types for every use of this pointer.
            let types = unsafe { &*types };
            let mut bytes = Vec::new();
            types.kind(*self).put(&mut bytes);
            types.fl(*self).put(&mut bytes); types.outer_exclusive_binder(*self).put(&mut bytes); types.depth(*self).put(&mut bytes);
            let mut h = crate::sip::Sip128::new(); h.write(&bytes); let hash = h.finish128();
            SEMANTIC.with(|s| s.borrow_mut().as_mut().unwrap().hashes[self.0 as usize] = Some(hash));
            hash
        });
        hash.put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self(u32::get(r)?)) }
}
/// A list's id; under `with_semantic_ids` its elements (as the Vec it was).
impl<T: ListElem + Codec> Codec for List<T> {
    fn put(&self, w: &mut Vec<u8>) {
        assert!(!self.is_scratch(), "relax: scratch List cannot be serialized");
        let types = SEMANTIC.try_with(|s| s.borrow().as_ref().map(|s| s.types)).ok().flatten();
        if let Some(types) = types { unsafe { &*types }.list(*self).to_vec().put(w); } else { self.raw().put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self::from_raw(u32::get(r)?)) }
}
impl Codec for RegionId {
    fn put(&self, w: &mut Vec<u8>) {
        let types = SEMANTIC.try_with(|s| s.borrow().as_ref().map(|s| s.types)).ok().flatten();
        if let Some(types) = types { unsafe { &*types }.region_kind(*self).put(w); } else { self.0.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self(u32::get(r)?)) }
}
impl Codec for RegionArgsId {
    fn put(&self, w: &mut Vec<u8>) {
        assert!(!self.is_scratch(), "relax: scratch RegionArgsId cannot be serialized");
        let types = SEMANTIC.try_with(|s| s.borrow().as_ref().map(|s| s.types)).ok().flatten();
        // (a list's semantic form: its length, then each region's kind)
        if let Some(types) = types { let args = unsafe { &*types }.region_args(*self); args.len().put(w); for r in args { r.put(w); } } else { self.0.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self(u32::get(r)?)) }
}
crate::collected_enum!(BoundTyKind; 0 => Anon, 1 => Param(d));
crate::collected_fields!(BoundTy, var, kind);
crate::collected_fields!(PlaceholderType, universe, bound);
crate::collected_enum!(LateParamKind; 0 => Anon(n), 1 => Named(d), 2 => ClosureEnv);
crate::collected_enum!(Safety; 0 => Safe, 1 => Unsafe);
crate::collected_enum!(Abi; 0 => Rust, 1 => RustCall, 2 => C, 3 => CUnwind,
    4 => System, 5 => SystemUnwind, 6 => RelaxIntrinsic,
    7 => SysV64, 8 => SysV64Unwind, 9 => Win64, 10 => Win64Unwind);
crate::collected_fields!(FnHeader, safety, abi, c_variadic);
crate::collected_fields!(ClosureArgs, parent_args, closure_kind_ty, closure_sig_as_fn_ptr_ty, tupled_upvars_ty);
crate::collected_fields!(AliasTy, kind, args, regions);
crate::collected_fields!(LifetimeId, owner, local);
crate::collected_enum!(BoundRegionKind; 0 => Anon, 1 => Named(d));
impl Codec for AliasTyKind {
    fn put(&self, w: &mut Vec<u8>) {
        (match self { Self::Projection { .. } => 0u8, Self::Inherent { .. } => 1, Self::Opaque { .. } => 2, Self::Free { .. } => 3 }).put(w);
        self.def_id().put(w);
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        let tag = u8::get(r)?; let def_id = Codec::get(r)?;
        Some(match tag { 0 => Self::Projection { def_id }, 1 => Self::Inherent { def_id }, 2 => Self::Opaque { def_id }, 3 => Self::Free { def_id }, _ => return None })
    }
}
impl Codec for crate::consts::Const {
    fn put(&self, w: &mut Vec<u8>) {
        assert!(!self.is_scratch(), "relax: scratch Const cannot be serialized");
        let types = SEMANTIC.try_with(|s| s.borrow().as_ref().map(|s| s.types)).ok().flatten();
        if let Some(types) = types { unsafe { &*types }.const_kind(*self).put(w); } else { self.0.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self(u32::get(r)?)) }
}
impl Codec for crate::consts::ValTree {
    fn put(&self, w: &mut Vec<u8>) {
        assert!(!self.is_scratch(), "relax: scratch ValTree cannot be serialized");
        let types = SEMANTIC.try_with(|s| s.borrow().as_ref().map(|s| s.types)).ok().flatten();
        if let Some(types) = types { self.kind(unsafe { &*types }).put(w); } else { self.0.put(w); }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> { Some(Self(u32::get(r)?)) }
}
// Shape types only occur in codegen. A semantic walk hashes their
// representation, but collected typeck results cannot refer to a unit's plans.
impl Codec for ShapeId {
    fn put(&self, w: &mut Vec<u8>) {
        let types = SEMANTIC.with(|s| s.borrow().as_ref().expect("codegen type in typeck image").types);
        // SAFETY: with_semantic_ids holds the borrow for the duration of this walk.
        let words = unsafe { &*types }.shape_words(*self);
        words.len().put(w);
        for x in words { x.put(w); }
        match self.drop {
            shape::ShapeDrop::None => 0u8.put(w),
            shape::ShapeDrop::Glue(ty) => { 1u8.put(w); ty.put(w); }
            shape::ShapeDrop::Plan(_, [lo, hi]) => { 2u8.put(w); lo.put(w); hi.put(w); }
        }
    }
    fn get(_: &mut Decode<'_>) -> Option<Self> { None }
}
crate::collected_enum!(TyKind;
    0 => Bool, 1 => Char, 2 => Str, 3 => Int(p), 4 => Float(p), 5 => Never,
    6 => Tuple(v), 7 => Array(t,n), 8 => Slice(t), 9 => Ref(m,t,r), 10 => Ptr(m,t),
    11 => Adt(d,v,r), 12 => FnPtr(v,t,h,n), 13 => FnDef(d,v,r), 14 => Param(n),
    15 => Infer(n), 16 => Closure(f,e,c), 17 => Alias(r,a),
    18 => Dyn(d,v,b,a,r,n,auto), 19 => Const(n), 20 => Foreign(d),
    21 => Error, 22 => Bound(n,b), 23 => Placeholder(p), 24 => IntVar(n), 25 => FloatVar(n), 26 => Shape(id));
impl Codec for RegionScope {
    fn put(&self, w: &mut Vec<u8>) {
        match self {
            Self::Item(d) => { 0u8.put(w); d.put(w); }
            Self::Closure { owner, expr } => { 1u8.put(w); owner.put(w); expr.put(w); }
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(match u8::get(r)? {
            0 => Self::Item(Codec::get(r)?),
            1 => Self::Closure { owner: Codec::get(r)?, expr: Codec::get(r)? },
            _ => return None,
        })
    }
}
impl Codec for RegionKind {
    fn put(&self, w: &mut Vec<u8>) {
        match self {
            Self::ReEarlyParam(n) => { 0u8.put(w); n.put(w); }
            Self::ReBound(d,v) => { 1u8.put(w); d.put(w); v.put(w); }
            Self::ReLateParam(s,k) => { 2u8.put(w); s.put(w); k.put(w); }
            Self::ReStatic => 3u8.put(w),
            Self::ReVar(n) => { 4u8.put(w); n.put(w); }
            Self::RePlaceholder { universe, var } => { 5u8.put(w); universe.put(w); var.put(w); }
            Self::ReErased => 6u8.put(w),
            Self::ReError => 7u8.put(w),
        }
    }
    fn get(r: &mut Decode<'_>) -> Option<Self> {
        Some(match u8::get(r)? {
            0 => Self::ReEarlyParam(Codec::get(r)?),
            1 => Self::ReBound(Codec::get(r)?, Codec::get(r)?),
            2 => Self::ReLateParam(Codec::get(r)?, Codec::get(r)?),
            3 => Self::ReStatic,
            4 => Self::ReVar(Codec::get(r)?),
            5 => Self::RePlaceholder { universe: Codec::get(r)?, var: Codec::get(r)? },
            6 => Self::ReErased,
            7 => Self::ReError,
            _ => return None,
        })
    }
}

/// The image's interner rows, mapped as they are (Entry is plain data; same build only):
/// a warm boot reads a type without decoding or allocating it.
pub(super) struct MappedTypes {
    rows: &'static [Entry],
}
impl MappedTypes {
    #[inline(always)]
    pub(super) fn len(&self) -> usize { self.rows.len() }
    #[inline(always)]
    pub(super) fn entry(&self, i: usize) -> &Entry { unsafe { self.rows.get_unchecked(i) } }
}

impl Types {
    pub fn collected_image(&self) -> Option<Vec<u8>> {
        Some(self.collected_writer()?.finish())
    }

    /// True iff `self` (a restored, private interner) is an exact ID-for-ID prefix of `live` across
    /// pointer width, pre-interned IDs, type rows `0..n0`, region kinds `0..r0`, region args `0..a0`,
    /// list words & slots `0..e0`, value trees and constants `0..c0`.
    /// Safe to call while other threads concurrently intern into `live` (under a `front_read`).
    pub fn is_prefix_of(&self, live: &Types) -> bool {
        if self.ptr_bytes != live.ptr_bytes
            || self.prim_ids() != live.prim_ids()
            || *self.pre != *live.pre
        {
            return false;
        }
        let (n0, n1) = (self.len(), live.len());
        if n0 > n1 {
            return false;
        }
        if !(0..n0).all(|i| self.entry(TyId(i as u32)) == live.entry(TyId(i as u32))) {
            return false;
        }
        self.regions.is_prefix_of(&live.regions)
            && self.lists.is_prefix_of(&live.lists)
            && self.consts.is_prefix_of(&live.consts)
    }

    /// With both interners quiescent, copy everything interned since the restored image was taken
    /// at its original ID. A foreign prefix is rejected before changing the restored interner.
    pub fn top_up_from(&mut self, live: &Types) -> Option<()> {
        if !self.is_prefix_of(live) {
            return None;
        }
        let (n0, n1) = (self.len(), live.len());
        debug_assert!(
            self.image.as_ref().map_or(0, |i| i.len()) == n0
                && self.lists.end() == self.lists.mapped.len()
                && self.regions.unindexed.load(Ordering::Acquire),
            "the restored interner was used before its top-up"
        );
        let new_lists = self.lists.collect_top_up(&live.lists)?;
        let mut w = Vec::new();
        live.consts.put(&mut w);
        let consts = Codec::get(&mut Decode::new(&w))?;
        // Infallible commit phase: nothing below can return None.
        for i in n0..n1 {
            self.write_row(i, *live.entry(TyId(i as u32)));
        }
        *self.len.get_mut() = n1 as u32;
        {
            let mut g = self.index.lock();
            for i in n0..n1 {
                let h = self.entry(TyId(i as u32)).hash;
                self.index.claim(&mut g, h, Self::slot(h, i), || {
                    (0..=i).map(|j| {
                        let h = self.entry(TyId(j as u32)).hash;
                        (h, Self::slot(h, j))
                    })
                });
            }
        }
        self.regions.top_up_from(&live.regions);
        self.consts = consts;
        *self.free_regions.get_mut() = live.free_regions.load(Ordering::Relaxed);
        self.lists.apply_top_up(&live.lists, new_lists);
        Some(())
    }

    /// The interner's image. Consistent while other threads intern (a mid-run encode runs
    /// with compiles running): the row count and the intern table are read first, under the table's
    /// lock, so every row below the count is in that table; every table read after them holds what
    /// those rows name. A row claimed since lies past the count and its slot is written empty,
    /// which cuts no other row's probe run (slots are claimed in id order).
    pub fn collected_writer(&self) -> Option<crate::image::Writer<'_>> {
        self.collected_writer_with(&|| false)
    }
    /// collected_writer, asking `stop` every arena chunk of rows and through the intern tables
    /// (None: it said yes)
    pub fn collected_writer_with(&self, stop: &dyn Fn() -> bool) -> Option<crate::image::Writer<'_>> {
        let (n, table) = self.index.pin(|| self.len());
        let mut meta = Vec::new();
        // the region lists before the regions: a list names regions interned before it, so the
        // regions taken after hold every one it names (taken the other way, a list another thread
        // interned in between named a region past the image's, and the restore refused it)
        let args: Vec<u32> = self.regions.args.iter().map(|l| l.raw()).collect();
        let kinds: Vec<RegionKind> = self.regions.kinds.iter().copied().collect();
        kinds.put(&mut meta); args.put(&mut meta);
        self.consts.put(&mut meta);
        self.free_regions.load(Ordering::Relaxed).put(&mut meta);
        for t in self.prim_ids() { t.put(&mut meta); }
        self.pre.put_words(&mut meta);
        if stop() { return None; }
        let mapped_rows = self.image.as_ref().map_or(&[][..], |image| image.rows);
        // the rows past the mapped ones, as the arena chunks hold them (no copy): a row below
        // `n` is written before `len` publishes it and never changes, and a chunk is freed only
        // with exclusive access (adopt_collected)
        let mut runs: Vec<&[Entry]> = Vec::new();
        let mut i = mapped_rows.len();
        while i < n {
            let end = n.min((i | (CHUNK - 1)) + 1);
            let c = self.chunks[i >> CHUNK_BITS].load(Ordering::Acquire);
            if c.is_null() { return None; }
            let run = unsafe { std::slice::from_raw_parts(c.add(i & (CHUNK - 1)) as *const Entry, end - i) };
            for r in run {
                if (r.erased.0 as usize) >= n { return None; }
            }
            runs.push(run);
            if stop() { return None; }
            i = end;
        }
        // (a mapped base's entries with the ones interned since: a merge puts each at the home of
        // its row's hash)
        let slots = self.index.snapshot(&table, |s| (s & ID_MASK) as usize <= n, |s| self.entry(TyId((s & ID_MASK) - 1)).hash, stop)?;
        drop(table);
        // the list table after the rows taken above: every list they name is below its end
        let (list_end, list_slots) = self.lists.image_slots(stop)?;
        let mapped_words = self.lists.mapped;
        let words = self.lists.tail_word_bytes(mapped_words.len(), list_end, stop)?;
        // the head: the format, the pointer width and both tables' entry counts (a restore maps
        // the tables as they are: Index::restored_mapped)
        let count = |n: usize| u32::try_from(n).ok();
        let mut head = Vec::with_capacity(16 + meta.len());
        TYPES_IMAGE_VERSION.put(&mut head);
        self.ptr_bytes.put(&mut head);
        count(slots.iter().filter(|&&s| s != 0).count())?.put(&mut head);
        count(list_slots.iter().filter(|&&s| s != 0).count())?.put(&mut head);
        head.extend_from_slice(&meta);
        let mut image = crate::image::Writer::default();
        image.add_bytes(0, head); image.add_parts(1, mapped_rows, runs);
        image.add_mapped_prefix(2, mapped_words, words);
        image.add_owned(3, &slots);
        image.add_owned(4, &list_slots);
        Some(image)
    }

    /// The running interner reads the rows of `bytes` (the image `collected_writer` made from
    /// it) in place, as a restored one does: the arena chunks that lie wholly below the image's
    /// row count are freed (type ids and the rows never change). Needs exclusive access, as any
    /// mutation does: no reader may hold a type's row. Mismatch: not this interner's image.
    pub fn adopt_collected(&mut self, bytes: &'static [u8]) -> crate::collected::Adopt {
        use crate::collected::Adopt;
        if self.image.is_some() { return Adopt::Mapped; }
        let Some(image) = crate::image::Reader::new(bytes) else { return Adopt::Mismatch };
        let Some(meta) = image.bytes(0, 0) else { return Adopt::Mismatch };
        let mut r = Decode::new(meta);
        if u32::get(&mut r) != Some(TYPES_IMAGE_VERSION) || u32::get(&mut r) != Some(self.ptr_bytes) { return Adopt::Mismatch; }
        let Some(rows) = image.slice::<Entry>(1, 1) else { return Adopt::Mismatch };
        let n = rows.len();
        let same = |i: usize| self.entry(TyId(i as u32)) == &rows[i];
        if n == 0 || n > self.len() || !(0..n).all(same) { return Adopt::Mismatch; }
        let whole = n >> CHUNK_BITS;
        for c in 0..whole {
            free_chunk(&mut self.chunks[c]);
            free_chunk(&mut self.meta_chunks[c]);
        }
        self.image = Some(MappedTypes { rows });
        self.index.free_retired();
        self.lists.free_retired();
        Adopt::Adopted(whole << CHUNK_BITS)
    }


    /// The interner of a collected image (`collected_writer`), its rows and both intern tables
    /// read where they are mapped: no row is decoded, no table copied or scanned, and nothing of
    /// `new` is made to be thrown away (its pre-interned ids are the image's: same build). The
    /// checksummed, same-build image was made of valid interner entries; demand decoding still
    /// uses bounds-checked slices.
    pub fn restore_collected(bytes: &'static [u8]) -> Option<Self> {
        Self::from_mapped_parts(crate::image::Reader::new(bytes)?)
    }

    fn from_mapped_parts(image: crate::image::Reader) -> Option<Self> {
        let rows: &'static [Entry] = image.slice(1, 1)?;
        let words: &'static [u32] = image.slice(2, 2)?;
        let slots: &'static [u32] = image.slice(3, 3)?;
        let list_slots: &'static [u64] = image.slice(4, 4)?;
        let n = rows.len();
        if n > MAX_CHUNKS * CHUNK || n >= ID_MASK as usize { return None; }
        let mut r = Decode::new(image.bytes(0, 0)?);
        if u32::get(&mut r)? != TYPES_IMAGE_VERSION { return None; }
        let ptr_bytes = u32::get(&mut r)?;
        if !matches!(ptr_bytes, 4 | 8) { return None; }
        let type_count = u32::get(&mut r)? as usize;
        let list_count = u32::get(&mut r)? as usize;
        // (a slot per row at most)
        if type_count > n { return None; }
        let region_kinds: Vec<RegionKind> = Codec::get(&mut r)?;
        let args: Vec<u32> = Codec::get(&mut r)?;
        let lists = list::Lists::restored(words, list_slots, list_count)?;
        // Zero is the implicit erased/empty value, not an element of either arena.
        if region_kinds.contains(&RegionKind::ReErased)
            || args.iter().any(|&a| !lists.mapped_holds(a) || lists.regions(List::from_raw(a)).iter().any(|id| id.0 as usize > region_kinds.len())) { return None; }
        let args = args.into_iter().map(List::from_raw).collect();
        let regions = Regions::restored(region_kinds, args);
        let consts: crate::consts::ConstInterner = Codec::get(&mut r)?;
        // A constant's alias arguments are a list of this image's arena, of whole `GenericArg`s.
        if consts.alias_arg_lists().any(|a| !a.is_empty()
            && !(lists.mapped_holds(a.raw()) && lists.words(a.raw()).len() % <crate::consts::GenericArg as list::ListElem>::WORDS == 0)) { return None; }
        let free_regions = bool::get(&mut r)?;
        let mut prim = [TyId(0); 16];
        for p in prim.iter_mut() {
            *p = Codec::get(&mut r)?;
            if p.0 as usize >= n { return None; }
        }
        let pre = Preinterned::get_words(&mut r)?;
        if !r.bytes.is_empty() { return None; }
        let index = index::Index::restored_mapped(slots, type_count)?;
        let [unit, bool_, char_, str_, never, error, i32_, i64_, u8_, u32_, u64_, usize_, isize_, f32_, f64_, str_ref] = prim;
        // Mapped ids need no Entry allocations; interning starts after the image and keeps the
        // same append-only ids.
        let t = Types {
            instance_id: scratch::next_types_id(),
            image: Some(MappedTypes { rows }),
            lists,
            consts,
            regions,
            free_regions: std::sync::atomic::AtomicBool::new(free_regions),
            chunks: null_chunks(),
            meta_chunks: null_chunks(),
            len: std::sync::atomic::AtomicU32::new(n as u32),
            index,
            unit, bool_, char_, str_, never, error, i32_, i64_, u8_, u32_, u64_, usize_, isize_, f32_, f64_, str_ref,
            pre,
            ptr_bytes,
        };
        // `new`'s pre-interned variables are the image's first rows and regions (same build)
        if !t.preinterned_hold() { return None; }
        Some(t)
    }
}

/// The interner image's format (its meta section's first word): 2 maps the intern tables as they
/// are (their entry counts in the head), and carries the pre-interned ids. Version 3 extends the region-variable ids to 4096.
/// Version 4 stores a constant's alias arguments as an interned `List<GenericArg>` id.
/// Version 5 stores the interned value trees before the constants, which name them by id.
const TYPES_IMAGE_VERSION: u32 = 0x7479_0005;

impl Preinterned {
    /// The ids as words, in field order (an interner image's meta).
    fn put_words(&self, w: &mut Vec<u8>) {
        let tys = self.ty_vars.iter().chain(self.anon_bound_tys.iter().flatten()).map(|t| t.0);
        let res = self.re_vars.iter().chain(self.anon_re_bounds.iter().flatten()).map(|r| r.0);
        for x in tys.chain(res) { x.put(w); }
    }

    fn get_words(r: &mut Decode<'_>) -> Option<Box<Self>> {
        let mut p = Box::new(Preinterned::EMPTY);
        for t in p.ty_vars.iter_mut().chain(p.anon_bound_tys.iter_mut().flatten()) { *t = TyId(u32::get(r)?); }
        for x in p.re_vars.iter_mut().chain(p.anon_re_bounds.iter_mut().flatten()) { *x = RegionId(u32::get(r)?); }
        Some(p)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn image_of(tys: &Types) -> &'static [u8] {
        Box::leak(tys.collected_image().unwrap().into_boxed_slice())
    }

    /// Every type's flag word is its row's, and rows and words have the same chunks.
    fn assert_meta_matches_rows(tys: &Types) {
        for i in 0..tys.len() as u32 { assert_eq!(tys.meta_of(TyId(i)), tys.entry(TyId(i)).meta, "type {i}"); }
        for (c, m) in tys.chunks.iter().zip(&tys.meta_chunks) {
            assert_eq!(c.load(Ordering::Relaxed).is_null(), m.load(Ordering::Relaxed).is_null());
        }
    }

    #[test]
    fn top_up_from_rejects_foreign_prefix_mismatch_and_leaves_self_unchanged() {
        fn rejected(live: &Types, foreign: &Types, arena: &str) {
            let mut restored = Types::restore_collected(image_of(foreign)).unwrap();
            let before = restored.collected_image().unwrap();
            assert!(!restored.is_prefix_of(live), "{arena} prefix matched");
            assert_eq!(restored.top_up_from(live), None, "{arena} top-up succeeded");
            assert_eq!(restored.len(), foreign.len());
            assert_eq!(restored.region_counts(), foreign.region_counts());
            assert_eq!(restored.list_const_counts(), foreign.list_const_counts());
            assert!(restored.collected_image().unwrap() == before, "{arena} rejection changed the image");
        }

        let (live, foreign) = (Types::new(), Types::new());
        for t in [live.u8_, live.u32_] { live.intern(TyKind::Slice(t)); }
        for t in [foreign.u32_, foreign.u8_] { foreign.intern(TyKind::Slice(t)); }
        for n in 0..500 { live.mk_array(live.u8_, live.const_usize(n)); }
        rejected(&live, &foreign, "type rows");

        let (live, foreign) = (Types::new(), Types::new());
        for n in [1, 2] { live.intern_region(RegionKind::ReEarlyParam(n)); }
        for n in [2, 1] { foreign.intern_region(RegionKind::ReEarlyParam(n)); }
        rejected(&live, &foreign, "region kinds");

        let (live, foreign) = (Types::new(), Types::new());
        for (tys, swap) in [(&live, false), (&foreign, true)] {
            let r1 = tys.intern_region(RegionKind::ReEarlyParam(1));
            let r2 = tys.intern_region(RegionKind::ReEarlyParam(2));
            // Equal list IDs in both arenas, so only the RegionArgsId order differs.
            let (a, b) = ([r1, r2], [r2, r1]);
            tys.mk_list(&a);
            tys.mk_list(&b);
            for args in if swap { [b, a] } else { [a, b] } {
                tys.intern_region_args(&args);
            }
        }
        rejected(&live, &foreign, "region args");

        let (live, foreign) = (Types::new(), Types::new());
        live.mk_list(&[live.u8_, live.u32_]);
        foreign.mk_list(&[foreign.u8_]);
        foreign.mk_list(&[foreign.u32_]);
        assert_eq!(live.list_const_counts(), foreign.list_const_counts());
        rejected(&live, &foreign, "list boundaries");

        let (live, foreign) = (Types::new(), Types::new());
        for n in [1, 2] { live.const_usize(n); }
        for n in [2, 1] { foreign.const_usize(n); }
        rejected(&live, &foreign, "constants");
    }

    #[test]
    fn top_up_from_handles_zero_word_list_chunk_and_mapped_live_base() {
        let live = Types::new();
        // Leave one word in the chunk, accounting for the padding list's length word.
        let padding = list::LIST_CHUNK - live.lists.end() - 2;
        live.mk_list(&vec![live.u8_; padding]);
        assert_eq!(live.lists.end(), list::LIST_CHUNK - 1);
        let mut restored = Types::restore_collected(image_of(&live)).unwrap();
        assert_eq!(live.unit, TyId(0));
        let zero = live.mk_list(&[live.unit, live.unit]);
        assert_eq!(live.lists.end(), list::LIST_CHUNK + 2);
        restored.top_up_from(&live).unwrap();
        assert_eq!(restored.list(zero), &[restored.unit, restored.unit]);
        assert_eq!(restored.mk_list(&[restored.unit, restored.unit]), zero);

        let live = Types::new();
        live.mk_list(&[live.u8_]);
        let mut restored = Types::restore_collected(image_of(&live)).unwrap();
        let l2 = live.mk_list(&[live.u32_]);
        let live_mapped = Types::restore_collected(image_of(&live)).unwrap();
        let l3 = live_mapped.mk_list(&[live_mapped.i64_]);
        restored.top_up_from(&live_mapped).unwrap();
        assert_eq!(restored.mk_list(&[restored.u32_]), l2, "mapped base slot");
        assert_eq!(restored.mk_list(&[restored.i64_]), l3, "delta slot");
        assert_eq!(restored.list_const_counts(), live_mapped.list_const_counts());
    }

    #[test]
    fn adopt_collected_rejects_interior_row_mismatch() {
        let (mut mine, theirs) = (Types::new(), Types::new());
        let n_pre = mine.len();
        for (tys, second) in [(&mine, mine.u8_), (&theirs, theirs.u32_)] {
            for t in [tys.bool_, second, tys.char_, tys.i64_, tys.f32_] {
                tys.intern(TyKind::Slice(t));
            }
        }
        assert_eq!(mine.len(), n_pre + 5);
        assert_eq!(mine.len(), theirs.len());
        assert_eq!(mine.adopt_collected(image_of(&theirs)), crate::collected::Adopt::Mismatch);
    }

    #[test]
    fn restored_types_preserves_ptr_bytes_and_const_usize_width() {
        let mut tys = Types::new();
        tys.ptr_bytes = 4;
        let len = tys.const_usize(16);
        let array = tys.mk_array(tys.u8_, len);
        let bytes = Box::leak(tys.collected_image().unwrap().into_boxed_slice());
        let mut restored = Types::restore_collected(bytes).unwrap();
        assert_eq!(restored.ptr_bytes, 4, "restored wasm32 pointer width");
        assert_eq!(len.try_to_target_usize(&restored), Some(16));
        restored.top_up_from(&tys).expect("matching widths");
        assert_eq!(restored.const_usize(16), len);
        assert_eq!(restored.mk_array(restored.u8_, len), array);
        assert_eq!(restored.const_usize(32).try_to_target_usize(&restored), Some(32));

        let mut wide = Types::new();
        // Match the row IDs so the width itself must prevent adoption.
        assert_eq!(wide.mk_array(wide.u8_, wide.const_usize(16)), array);
        let wide_bytes = Box::leak(wide.collected_image().unwrap().into_boxed_slice());
        let mut restored_wide = Types::restore_collected(wide_bytes).unwrap();
        assert_eq!(restored_wide.top_up_from(&tys), None, "cross-width top-up");
        assert_eq!(wide.adopt_collected(bytes), crate::collected::Adopt::Mismatch);
    }

    #[test]
    fn round38_mapped_native_types_keep_ids_and_semantics() {
        let tys = Types::new();
        let region = tys.intern_region(RegionKind::ReBound(1, BoundVar(2)));
        let reference = tys.intern(TyKind::Ref(false, tys.u8_, region));
        let signature = tys.intern(TyKind::FnPtr(tys.mk_list(&[reference]), reference, FnHeader::RUST, 3));
        let scalar = tys.const_usize(37);
        let array = tys.mk_array(reference, scalar);
        let tuple = tys.intern(TyKind::Tuple(tys.mk_list(&[array, signature])));
        let regions = tys.intern_region_args(&[region]);
        let alias = tys.intern(TyKind::Alias(crate::consts::IsRigid::No,
            AliasTy { kind: AliasTyKind::Opaque { def_id: crate::program::DefId(42) }, args: tys.mk_list(&[tuple]), regions }));
        let closure = tys.intern(TyKind::Closure(0, 7, ClosureArgs {
            parent_args: alias, closure_kind_ty: tys.i32_, closure_sig_as_fn_ptr_ty: signature, tupled_upvars_ty: tuple,
        }));
        let image = tys.collected_image().unwrap();
        let restored = Types::restore_collected(Box::leak(image.into_boxed_slice())).unwrap();
        for ty in [reference, signature, array, tuple, alias, closure] {
            assert!(restored.kind(ty) == tys.kind(ty));
            assert_eq!(restored.intern(*tys.kind(ty)), ty);
            assert_eq!(restored.with_semantic_ids(|| crate::crate_image::encode(&ty)),
                tys.with_semantic_ids(|| crate::crate_image::encode(&ty)));
        }
        assert_eq!(restored.const_usize(37), scalar);
        assert_eq!(restored.region_kind(region), tys.region_kind(region));
        assert_eq!(restored.region_args(regions), tys.region_args(regions));
        let new = restored.mk_array(reference, restored.const_usize(38));
        assert!(new.0 as usize >= tys.len());
        let second = restored.collected_image().unwrap();
        let again = Types::restore_collected(Box::leak(second.into_boxed_slice())).unwrap();
        assert!(again.kind(new) == restored.kind(new));
    }


    #[test]
    fn running_interner_adopts_its_image_and_keeps_interning() {
        use crate::collected::Adopt;
        let mut tys = Types::new();
        let u8_ref = tys.intern(TyKind::Ref(false, tys.u8_, tys.intern_region(RegionKind::ReStatic)));
        let arrays: Vec<TyId> = (0..40_000u64).map(|i| { let n = tys.const_usize(i); tys.mk_array(u8_ref, n) }).collect();
        assert!(tys.len() > 2 * CHUNK + 1000);
        let kinds: Vec<TyKind> = arrays.iter().step_by(997).map(|t| *tys.kind(*t)).collect();
        let before = tys.len();
        let bytes: &'static [u8] = Box::leak(tys.collected_image().unwrap().into_boxed_slice());
        // types made after the image was written stay in the arena
        let late = tys.mk_array(u8_ref, tys.const_usize(1_000_000));
        let a = tys.adopt_collected(bytes);
        let whole = before >> CHUNK_BITS;
        assert_eq!(a, Adopt::Adopted(whole << CHUNK_BITS), "{a:?}");
        assert!(whole >= 2 && (0..whole).all(|c| tys.chunks[c].load(Ordering::Relaxed).is_null()));
        assert!(!tys.chunks[whole].load(Ordering::Relaxed).is_null());
        assert_eq!(tys.adopt_collected(bytes), Adopt::Mapped);
        assert_meta_matches_rows(&tys);
        for (t, k) in arrays.iter().step_by(997).zip(&kinds) { assert!(tys.kind(*t) == k); }
        // interning finds the mapped rows and the late one, and appends after both
        assert_eq!(tys.mk_array(u8_ref, tys.const_usize(5)), arrays[5]);
        assert_eq!(tys.mk_array(u8_ref, tys.const_usize(1_000_000)), late);
        assert!(tys.len() >= before && tys.mk_array(u8_ref, tys.const_usize(2_000_000)).0 as usize >= before + 1);
        // the adopted interner's image (its mapped rows, then the arena's from inside a chunk)
        // restores to the same types
        let again: &'static [u8] = Box::leak(tys.collected_image().unwrap().into_boxed_slice());
        let restored = Types::restore_collected(again).unwrap();
        assert_eq!(restored.len(), tys.len());
        assert_meta_matches_rows(&restored);
        for t in arrays.iter().step_by(997).chain([&late]) { assert!(restored.kind(*t) == tys.kind(*t)); }
        // an image of other types at the same ids is refused
        let other = Types::new();
        let _ = other.intern(TyKind::Slice(other.u8_));
        let theirs: &'static [u8] = Box::leak(other.collected_image().unwrap().into_boxed_slice());
        let mut mine = Types::new();
        let _ = mine.intern(TyKind::Slice(mine.u32_));
        assert_eq!(mine.adopt_collected(theirs), Adopt::Mismatch);
    }

    /// The settle rebuild's restore: an image taken while the interner was still growing (here: the
    /// rows interned after it), topped up from the live interner, equals it -- same ids, lookups
    /// find the topped-up rows, lists and constants interned later resolve.
    #[test]
    fn restored_interner_topped_up_from_the_live_one() {
        let tys = Types::new();
        let r = tys.intern_region(RegionKind::ReStatic);
        let base = tys.intern(TyKind::Ref(false, tys.u8_, r));
        let early: Vec<TyId> = (0..3_000u64).map(|i| tys.mk_array(base, tys.const_usize(i))).collect();
        // region lists (flat in the list arena, short and long): some in the image, some after it
        let lists = |from: u32| -> Vec<(RegionArgsId, Vec<RegionId>)> {
            (from..from + 300).map(|i| {
                let v: Vec<RegionId> = (0..1 + i % 11).map(|k| if k % 2 == 0 { r } else { tys.intern_region(RegionKind::ReEarlyParam(i + k)) }).collect();
                (tys.intern_region_args(&v), v)
            }).collect()
        };
        let early_lists = lists(0);
        let image = tys.collected_image().unwrap();
        let late_lists = lists(1_000);
        let late: Vec<TyId> = (3_000..9_000u64).map(|i| {
            let a = tys.mk_array(base, tys.const_usize(i));
            tys.intern(TyKind::Tuple(tys.mk_list(&[a, base])))
        }).collect();
        let late_region = tys.intern_region_args(&[r, tys.intern_region(RegionKind::ReEarlyParam(3))]);
        let mut restored = Types::restore_collected(Box::leak(image.into_boxed_slice())).unwrap();
        assert!(restored.len() < tys.len());
        restored.top_up_from(&tys).unwrap();
        assert_eq!(restored.len(), tys.len());
        assert_meta_matches_rows(&restored);
        assert_eq!(restored.region_counts(), tys.region_counts());
        assert_eq!(restored.list_const_counts(), tys.list_const_counts());
        for &t in early.iter().chain(&late) {
            assert!(restored.kind(t) == tys.kind(t));
            assert_eq!(restored.intern(*tys.kind(t)), t);
        }
        assert_eq!(restored.region_args(late_region), tys.region_args(late_region));
        for (id, v) in early_lists.iter().chain(&late_lists) {
            assert_eq!(restored.region_args(*id), &v[..], "the list at its id");
            assert_eq!(restored.intern_region_args(v), *id, "interned again under its id");
        }
        assert_eq!(restored.region_counts(), tys.region_counts(), "no list interned twice");
        assert_eq!(restored.const_usize(8_999), tys.const_usize(8_999));
        let last = *late.last().unwrap();
        let TyKind::Tuple(l) = *tys.kind(last) else { panic!() };
        assert_eq!(restored.mk_list(tys.list(l)), l);
        assert_eq!(restored.len(), tys.len(), "nothing interned twice");
    }

    /// The intern tables double while other threads intern and look up: every thread gets one
    /// id per kind and list, and an image taken meanwhile restores to an interner that finds
    /// every type and list it holds (none is interned again). The threads intern a region and a
    /// region list naming it with each type, as a body's check does: every image taken while
    /// they run restores (its lists name only regions it holds).
    #[test]
    fn intern_tables_double_under_concurrent_interning_and_images() {
        const KINDS: u32 = 60_000;
        let tys = Types::new();
        let id_of = |i: u32| {
            let r = tys.intern_region(RegionKind::ReEarlyParam(i));
            let s = tys.intern_region(RegionKind::ReStatic);
            let args = tys.intern_region_args(&[r, s]);
            // (read back at once, as the other threads grow the arena and its table)
            assert_eq!(tys.region_args(args), [r, s]);
            assert_eq!(tys.intern_region_args(&[r, s]), args);
            tys.intern(TyKind::Tuple(tys.mk_list(&[tys.intern(TyKind::Infer(i)), tys.u8_])))
        };
        let image = std::thread::scope(|s| {
            // every thread walks the same kinds from its own start, so most are raced
            let threads: Vec<_> = (0..8u32).map(|t| {
                let id_of = &id_of;
                s.spawn(move || (0..KINDS).map(|i| ((i + t * 7_001) % KINDS, id_of((i + t * 7_001) % KINDS))).collect::<Vec<_>>())
            }).collect();
            std::thread::sleep(std::time::Duration::from_millis(2));
            let image = tys.collected_image().unwrap();
            for k in 0..8 {
                if threads.iter().all(|t| t.is_finished()) { break; }
                let more = tys.collected_image().unwrap();
                assert!(Types::restore_collected(Box::leak(more.into_boxed_slice())).is_some(),
                    "image {k} taken while the threads interned did not restore");
            }
            let ids: Vec<Vec<(u32, TyId)>> = threads.into_iter().map(|t| t.join().unwrap()).collect();
            for thread in &ids[1..] {
                let mut by_kind: Vec<(u32, TyId)> = thread.clone();
                by_kind.sort_by_key(|p| p.0);
                for (i, id) in by_kind { assert_eq!(id, id_of(i)); }
            }
            image
        });
        let restored = Types::restore_collected(Box::leak(image.into_boxed_slice())).expect("the first image taken while the threads interned did not restore");
        let n = restored.len();
        assert!(restored.list_const_counts().0 <= tys.list_const_counts().0);
        for i in 0..n {
            let (t, k) = (TyId(i as u32), *restored.kind(TyId(i as u32)));
            assert!(k == *tys.kind(t));
            assert_eq!(restored.lookup(&k), Some(t), "type {i} is in the image's table");
            if let TyKind::Tuple(l) = k { assert_eq!(restored.mk_list(restored.list(l)), l); }
        }
        assert_eq!(restored.len(), n, "nothing interned twice");
        // a table that grew freed nothing a lookup could still read, and frees it when not shared
        let mut tys = tys;
        let before = tys.index.bytes();
        tys.index.free_retired();
        assert!(tys.index.bytes() < before);
        assert_eq!(tys.intern(*tys.kind(TyId(0))), TyId(0));
    }

    #[test]
    fn collected_image_roundtrips_interned_alias_const_and_rejects_old_version() {
        use crate::consts::{AliasConst, AliasConstKind, Const, ConstKind, GenericArg, IsRigid};
        let alias_const = |tys: &Types, def: u32, n: u64| -> (Const, [GenericArg; 3]) {
            let args = [GenericArg::Lifetime(tys.intern_region(RegionKind::ReStatic)), GenericArg::Type(tys.u8_), GenericArg::Const(tys.const_usize(n))];
            (tys.intern_const(ConstKind::Alias(IsRigid::No, AliasConst::new(tys, AliasConstKind::Anon { def_id: crate::program::DefId(def) }, &args))), args)
        };
        let args_of = |tys: &Types, ct: Const| match tys.const_kind(ct) {
            ConstKind::Alias(IsRigid::No, a) => tys.list(a.args).to_vec(),
            k => panic!("not an alias constant: {k:?}"),
        };
        let live = Types::new();
        let (ct, args) = alias_const(&live, 5, 4);
        let image = image_of(&live);
        let mut restored = Types::restore_collected(image).unwrap();
        assert_eq!(args_of(&restored, ct), args, "alias arguments after restore");
        let fresh = Types::new();
        let (fresh_ct, _) = alias_const(&fresh, 5, 4);
        assert_eq!(restored.with_semantic_ids(|| crate::crate_image::encode(&restored.const_kind(ct))),
            fresh.with_semantic_ids(|| crate::crate_image::encode(&fresh.const_kind(fresh_ct))), "semantic encoding");
        // a late alias constant tops up
        let (late, late_args) = alias_const(&live, 6, 8);
        restored.top_up_from(&live).unwrap();
        assert_eq!(args_of(&restored, late), late_args, "topped-up alias arguments");
        // an image of the previous format is refused
        let copy = |bytes: &[u8]| -> &'static mut [u8] {
            let buf: &'static mut [u64] = Box::leak(vec![0u64; bytes.len().div_ceil(8)].into_boxed_slice());
            let out = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, bytes.len()) };
            out.copy_from_slice(bytes);
            out
        };
        let meta = crate::image::Reader::new(image).unwrap().bytes(0, 0).unwrap();
        let at = meta.as_ptr() as usize - image.as_ptr() as usize;
        assert_eq!(&image[at..at + 4], &TYPES_IMAGE_VERSION.to_le_bytes());
        assert!(Types::restore_collected(copy(image)).is_some(), "an unpatched copy restores");
        let old = copy(image);
        old[at..at + 4].copy_from_slice(&0x7479_0004u32.to_le_bytes());
        assert!(Types::restore_collected(old).is_none(), "a version 4 image restored");
    }
}
