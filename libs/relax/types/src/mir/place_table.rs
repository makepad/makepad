//! Per-body projection table: an append-only, hash-consed trie of place projections.
//! rustc interns `&'tcx List<PlaceElem>` in its global arena; Relax keeps one table per `Body`
//! so a `Place` is an 8-byte `Copy` pair of its base local and a `ProjId` into that table.
use super::*;

/// A projection list in a `ProjTable`. `ProjId::EMPTY` is the empty projection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ProjId(pub u32);
impl ProjId {
    pub const EMPTY: ProjId = ProjId(0);
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// rustc_middle/src/mir/syntax.rs:1178. An 8-byte `Copy` MIR place: its base local and its
/// projection in the owning body's `ProjTable`. Two places of one body are equal exactly when
/// their projections are, because the table is canonical.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Place {
    pub local: Local,
    pub proj: ProjId,
}
const _: () = assert!(std::mem::size_of::<Place>() == 8);

impl Place {
    #[inline]
    pub const fn local(local: Local) -> Self {
        Self { local, proj: ProjId::EMPTY }
    }
    #[inline]
    pub const fn is_local(self) -> bool {
        self.proj.is_empty()
    }
    #[inline]
    pub fn elems(self, projs: &ProjTable) -> &[PlaceElem] {
        projs.elems(self.proj)
    }
    #[inline]
    pub fn to_owned(self, projs: &ProjTable) -> OwnedPlace {
        OwnedPlace { local: self.local, projection: projs.elems(self.proj).to_vec() }
    }
    /// The place without its last `len - k` projections.
    #[inline]
    pub fn prefix(self, projs: &ProjTable, k: usize) -> Place {
        Place { local: self.local, proj: projs.prefix(self.proj, k) }
    }
}

/// A place that is not tied to a body's `ProjTable`: only for data that outlives its `Body`
/// (field-view records) or is staged for another body (drop elaboration patches).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OwnedPlace {
    pub local: Local,
    pub projection: Vec<PlaceElem>,
}
impl OwnedPlace {
    pub fn local(local: Local) -> Self {
        Self { local, projection: Vec::new() }
    }
    /// Interns this place's projection into `projs`.
    pub fn intern(&self, projs: &mut ProjTable) -> Place {
        projs.place_from_slice(self.local, &self.projection)
    }
}

/// The projection contains a `Deref`.
pub const PROJ_HAS_DEREF: u8 = 1 << 0;
/// The projection carries a type (`Field`, `OpaqueCast` or `Subtype`).
pub const PROJ_HAS_TY: u8 = 1 << 1;
/// The projection contains an `Index` (which names a local).
pub const PROJ_HAS_INDEX: u8 = 1 << 2;

#[inline]
fn elem_flags(elem: &PlaceElem) -> u8 {
    match elem {
        PlaceElem::Deref => PROJ_HAS_DEREF,
        PlaceElem::Field(..) | PlaceElem::OpaqueCast(_) | PlaceElem::Subtype(_) => PROJ_HAS_TY,
        PlaceElem::Index(_) => PROJ_HAS_INDEX,
        PlaceElem::ConstantIndex { .. } | PlaceElem::Subslice { .. } | PlaceElem::Downcast(..) => 0,
    }
}

#[derive(Clone, Copy, Debug)]
struct ProjNode {
    parent: ProjId,
    /// Offset of this projection's full slice in `ProjTable::elems`.
    start: u32,
    len: u16,
    flags: u8,
    _pad: u8,
}
const _: () = assert!(std::mem::size_of::<ProjNode>() == 12);

/// Append-only hash-consed projection trie of one body. Node 0 is implicit (`ProjId::EMPTY`,
/// `&[]`); `nodes[id - 1]` stores node `id`. Every node's full slice is contiguous in `elems`
/// (a child appended right after its parent shares the parent's slice). Nothing is ever
/// rewritten, so every `ProjId` handed out stays valid for the table's life. An empty table
/// allocates nothing. A small table finds a node by scanning `nodes`; `index` is built once there
/// are more than `MAX_SCAN`, which few bodies reach.
#[derive(Clone, Debug, Default)]
pub struct ProjTable {
    nodes: Vec<ProjNode>,
    elems: Vec<PlaceElem>,
    index: Option<Box<crate::fxhash::HashMap<(ProjId, PlaceElem), ProjId>>>,
}
const MAX_SCAN: usize = 16;

impl ProjTable {
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// The number of distinct non-empty projections.
    #[inline]
    pub fn num_projections(&self) -> usize {
        self.nodes.len()
    }

    #[inline]
    fn node(&self, id: ProjId) -> ProjNode {
        self.nodes[id.0 as usize - 1]
    }

    /// The projection's elements, outermost last. O(1), no allocation.
    #[inline]
    pub fn elems(&self, id: ProjId) -> &[PlaceElem] {
        if id.is_empty() {
            return &[];
        }
        let n = self.node(id);
        &self.elems[n.start as usize..n.start as usize + n.len as usize]
    }

    #[inline]
    pub fn len(&self, id: ProjId) -> usize {
        if id.is_empty() { 0 } else { self.node(id).len as usize }
    }
    #[inline]
    pub fn flags(&self, id: ProjId) -> u8 {
        if id.is_empty() { 0 } else { self.node(id).flags }
    }
    /// The projection goes through a `Deref`. O(1).
    #[inline]
    pub fn is_indirect(&self, id: ProjId) -> bool {
        (self.flags(id) & PROJ_HAS_DEREF) != 0
    }
    #[inline]
    pub fn parent(&self, id: ProjId) -> Option<ProjId> {
        (!id.is_empty()).then(|| self.node(id).parent)
    }
    #[inline]
    pub fn last(&self, id: ProjId) -> Option<PlaceElem> {
        self.elems(id).last().copied()
    }
    #[inline]
    pub fn split_last(&self, id: ProjId) -> Option<(ProjId, PlaceElem)> {
        if id.is_empty() {
            return None;
        }
        let n = self.node(id);
        Some((n.parent, self.elems[n.start as usize + n.len as usize - 1]))
    }

    /// The prefix of `id` with `target_len` elements, by walking parents. No allocation.
    #[inline]
    pub fn prefix(&self, mut id: ProjId, target_len: usize) -> ProjId {
        if target_len == 0 {
            return ProjId::EMPTY;
        }
        while self.len(id) > target_len {
            id = self.node(id).parent;
        }
        debug_assert_eq!(self.len(id), target_len);
        id
    }

    /// Whether `prefix` is a prefix of `id`. O(depth).
    #[inline]
    pub fn starts_with(&self, id: ProjId, prefix: ProjId) -> bool {
        let plen = self.len(prefix);
        self.len(id) >= plen && self.prefix(id, plen) == prefix
    }

    /// `parent` extended by `elem`, if the table has it.
    fn find_child(&self, parent: ProjId, elem: PlaceElem) -> Option<ProjId> {
        if let Some(index) = &self.index {
            return index.get(&(parent, elem)).copied();
        }
        let i = self.nodes.iter().position(|n| n.parent == parent && self.elems[n.start as usize + n.len as usize - 1] == elem)?;
        Some(ProjId(i as u32 + 1))
    }

    /// `parent` extended by `elem`, hash-consed. O(1) amortized for a fresh child appended to
    /// the newest node; otherwise it copies the parent's slice once.
    pub fn child(&mut self, parent: ProjId, elem: PlaceElem) -> ProjId {
        if let Some(id) = self.find_child(parent, elem) {
            return id;
        }
        let (start, len, flags) = if parent.is_empty() {
            let start = self.elems.len();
            self.elems.push(elem);
            (start, 1usize, elem_flags(&elem))
        } else {
            let p = self.node(parent);
            let (pstart, plen) = (p.start as usize, p.len as usize);
            let start = if pstart + plen == self.elems.len() {
                pstart
            } else {
                let start = self.elems.len();
                self.elems.extend_from_within(pstart..pstart + plen);
                start
            };
            self.elems.push(elem);
            (start, plen + 1, p.flags | elem_flags(&elem))
        };
        assert!(len <= u16::MAX as usize && start <= u32::MAX as usize && self.nodes.len() < u32::MAX as usize - 1, "projection table overflow");
        self.nodes.push(ProjNode { parent, start: start as u32, len: len as u16, flags, _pad: 0 });
        let id = ProjId(self.nodes.len() as u32);
        if let Some(index) = &mut self.index {
            index.insert((parent, elem), id);
        } else if self.nodes.len() > MAX_SCAN {
            let entries = self.nodes.iter().enumerate().map(|(i, n)| ((n.parent, self.elems[n.start as usize + n.len as usize - 1]), ProjId(i as u32 + 1)));
            self.index = Some(Box::new(entries.collect()));
        }
        id
    }

    /// Hash-conses a whole slice; every prefix ends up in the trie.
    pub fn intern_slice(&mut self, elems: &[PlaceElem]) -> ProjId {
        let mut id = ProjId::EMPTY;
        for &e in elems {
            id = self.child(id, e);
        }
        id
    }

    /// `first` followed by `rest`.
    pub fn prepend(&mut self, first: PlaceElem, rest: ProjId) -> ProjId {
        let mut id = self.child(ProjId::EMPTY, first);
        if !rest.is_empty() {
            let n = self.node(rest);
            for i in n.start as usize..n.start as usize + n.len as usize {
                let e = self.elems[i];
                id = self.child(id, e);
            }
        }
        id
    }

    /// `rest`'s elements appended to `base`.
    pub fn concat(&mut self, mut base: ProjId, rest: &[PlaceElem]) -> ProjId {
        for &e in rest {
            base = self.child(base, e);
        }
        base
    }

    pub fn project_place(&mut self, place: Place, elem: PlaceElem) -> Place {
        Place { local: place.local, proj: self.child(place.proj, elem) }
    }
    pub fn place_from_slice(&mut self, local: Local, elems: &[PlaceElem]) -> Place {
        Place { local, proj: self.intern_slice(elems) }
    }
    /// `place` with `rest` appended.
    pub fn extend_place(&mut self, place: Place, rest: &[PlaceElem]) -> Place {
        Place { local: place.local, proj: self.concat(place.proj, rest) }
    }
    /// `place` re-interned from `from` into this table.
    pub fn import(&mut self, from: &ProjTable, place: Place) -> Place {
        self.place_from_slice(place.local, from.elems(place.proj))
    }
    /// An owned copy of `place`.
    pub fn owned(&self, place: Place) -> OwnedPlace {
        place.to_owned(self)
    }

    #[cfg(test)]
    pub(crate) fn capacities(&self) -> (usize, usize, usize) {
        (self.nodes.capacity(), self.elems.capacity(), self.index.as_ref().map_or(0, |index| index.capacity()))
    }
}

/// Test fixtures: places and nodes made before their body exists. A fixture body takes a copy of this
/// thread's fixture arena when it is built (`arena()`), so every fixture place and node made before
/// then resolves in it. `gather_moves` (which interns move-path places into the body) hands the
/// extended table back, so fixture places made afterwards resolve in that body too; a fixture
/// table that no longer matches the body gathered last refuses further places.
#[cfg(test)]
pub(crate) mod fixture {
    use super::*;
    thread_local! {
        /// (the fixture arena, whether its table diverged from a gathered body's)
        static ARENA: std::cell::RefCell<(MirArena, bool)> = std::cell::RefCell::new((MirArena::default(), false));
    }
    /// Makes nodes in this thread's fixture arena.
    pub fn with<R>(make: impl FnOnce(&mut MirArena) -> R) -> R {
        ARENA.with(|t| {
            let mut t = t.borrow_mut();
            assert!(!t.1, "fixture places made before one body and gathered with another: build each body's places right before it");
            make(&mut t.0)
        })
    }
    /// `local` projected by `elems`, interned in this thread's fixture table.
    pub fn place(local: Local, elems: &[PlaceElem]) -> Place {
        with(|arena| arena.projs.place_from_slice(local, elems))
    }
    /// `place` projected by `elem`, interned in this thread's fixture table.
    pub fn project(place: Place, elem: PlaceElem) -> Place {
        with(|arena| arena.projs.project_place(place, elem))
    }
    /// A copy of this thread's fixture arena, for a fixture body's.
    pub fn arena() -> MirArena {
        ARENA.with(|t| t.borrow().0.clone())
    }
    /// A copy of `body` whose arena is this thread's fixture arena, so fixture places and nodes made
    /// after the body was built resolve in it. The body's own table must be a prefix of the fixture table.
    pub fn refreshed(body: &Body) -> Body {
        ARENA.with(|t| {
            let t = t.borrow();
            let n = body.arena.projs.num_projections();
            assert!(!t.1 && n <= t.0.projs.num_projections() && (1..=n as u32).all(|i| t.0.projs.elems(ProjId(i)) == body.arena.projs.elems(ProjId(i))),
                "the body's projections are not the fixture table's");
            let mut body = body.clone();
            body.arena = t.0.clone();
            body
        })
    }
    /// `MoveData::gather_moves`, then the body's extended table becomes the fixture table.
    pub fn gather_moves(body: &mut Body, prog: &crate::program::Program, tcx: &crate::tcx::Tcx, env: crate::tcx::TypingEnv,
        filter: &dyn Fn(crate::types::TyId) -> bool) -> crate::mir::move_paths::MoveData {
        let data = crate::mir::move_paths::MoveData::gather_moves(body, prog, tcx, env, filter);
        ARENA.with(|t| {
            let mut t = t.borrow_mut();
            let (n, m) = (t.0.projs.num_projections(), body.arena.projs.num_projections());
            let same = (1..=n.min(m) as u32).all(|i| t.0.projs.elems(ProjId(i)) == body.arena.projs.elems(ProjId(i)));
            if !same { t.1 = true; } else if m > n { t.0.projs = body.arena.projs.clone(); }
        });
        data
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TyId;

    #[test]
    fn proj_table_canonical_hash_cons_prefix_flags_and_sizes() {
        assert_eq!(std::mem::size_of::<Place>(), 8, "Place is 8 bytes");
        assert_eq!(std::mem::size_of::<crate::mir::move_paths::MovePath>(), 20, "MovePath is 20 bytes");
        let mut t = ProjTable::new();
        assert_eq!(t.capacities(), (0, 0, 0), "an empty table allocates nothing");
        assert_eq!(t.elems(ProjId::EMPTY), &[] as &[PlaceElem]);
        assert_eq!((t.len(ProjId::EMPTY), t.flags(ProjId::EMPTY), t.parent(ProjId::EMPTY), t.split_last(ProjId::EMPTY)), (0, 0, None, None));

        let ty = TyId(7);
        let field = PlaceElem::Field(FieldIdx(1), ty);
        let ci = PlaceElem::constant_index(1u64 << 33, (1u64 << 33) + 1, true);
        let sub = PlaceElem::subslice(1u64 << 33, (1u64 << 33) + 3, false);
        let a = t.intern_slice(&[PlaceElem::Deref, field, PlaceElem::Index(Local(4))]);
        let b = t.intern_slice(&[PlaceElem::Deref, field, PlaceElem::Index(Local(4))]);
        assert_eq!(a, b, "equal slices intern to one id");
        let n = t.num_projections();
        assert_eq!(n, 3, "every prefix is a node");
        assert_eq!(t.elems(a), &[PlaceElem::Deref, field, PlaceElem::Index(Local(4))]);

        // prefix / starts_with / split_last / parent.
        let d = t.intern_slice(&[PlaceElem::Deref]);
        let df = t.intern_slice(&[PlaceElem::Deref, field]);
        assert_eq!(t.num_projections(), n, "prefixes are already interned");
        assert_eq!((t.prefix(a, 0), t.prefix(a, 1), t.prefix(a, 2), t.prefix(a, 3)), (ProjId::EMPTY, d, df, a));
        assert!(t.starts_with(a, df) && t.starts_with(a, ProjId::EMPTY) && t.starts_with(a, a) && !t.starts_with(df, a));
        assert_eq!(t.split_last(a), Some((df, PlaceElem::Index(Local(4)))));
        assert_eq!((t.parent(d), t.last(df)), (Some(ProjId::EMPTY), Some(field)));

        // A branch whose parent's slice is not at the end of the table still reads back exactly.
        let other = t.intern_slice(&[ci, sub]);
        let df2 = t.child(df, PlaceElem::Downcast(None, VariantIdx(2)));
        assert_eq!(t.elems(df2), &[PlaceElem::Deref, field, PlaceElem::Downcast(None, VariantIdx(2))]);
        assert_eq!(t.elems(other), &[ci, sub], "64-bit ConstantIndex/Subslice round-trip");
        assert!(!t.starts_with(other, d));

        // prepend.
        let p = t.prepend(PlaceElem::Deref, other);
        assert_eq!(t.elems(p), &[PlaceElem::Deref, ci, sub]);
        assert_eq!(t.prepend(PlaceElem::Deref, ProjId::EMPTY), d);

        // flags propagate from every element of the prefix.
        assert_eq!(t.flags(d), PROJ_HAS_DEREF);
        assert_eq!(t.flags(df), PROJ_HAS_DEREF | PROJ_HAS_TY);
        assert_eq!(t.flags(a), PROJ_HAS_DEREF | PROJ_HAS_TY | PROJ_HAS_INDEX);
        assert_eq!(t.flags(other), 0);
        assert!(t.is_indirect(p) && !t.is_indirect(other));
        let cast = t.intern_slice(&[ci, PlaceElem::OpaqueCast(ty)]);
        assert_eq!(t.flags(cast), PROJ_HAS_TY);

        // Past the scanned size the index answers, for nodes made before it and after it.
        let mut wide = ProjTable::new();
        let fields = |t: &mut ProjTable| (0..3 * MAX_SCAN as u32).map(|i| t.intern_slice(&[PlaceElem::Field(FieldIdx(i / 2), ty), PlaceElem::Index(Local(i))])).collect::<Vec<_>>();
        let first = fields(&mut wide);
        let n = wide.num_projections();
        assert!(n > 2 * MAX_SCAN && wide.capacities().2 >= n && t.capacities().2 == 0);
        assert_eq!((fields(&mut wide), wide.num_projections()), (first, n), "equal slices intern to one id");

        // Places compare by (local, id) and project through the table.
        let base = Place::local(Local(3));
        let pd = t.project_place(base, PlaceElem::Deref);
        assert_eq!(pd, Place { local: Local(3), proj: d });
        assert_eq!(t.place_from_slice(Local(3), &[PlaceElem::Deref, field]), t.extend_place(pd, &[field]));
        let owned = t.place_from_slice(Local(3), &[PlaceElem::Deref, field]).to_owned(&t);
        assert_eq!(owned, OwnedPlace { local: Local(3), projection: vec![PlaceElem::Deref, field] });
        let mut fresh = ProjTable::new();
        let moved = owned.intern(&mut fresh);
        assert_eq!(fresh.elems(moved.proj), &[PlaceElem::Deref, field]);
        assert_eq!(fresh.import(&t, Place { local: Local(3), proj: a }).elems(&fresh), t.elems(a));
    }
}
