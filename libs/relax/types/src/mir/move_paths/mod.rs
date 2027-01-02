//! rustc_mir_dataflow/src/move_paths/mod.rs:171,242,293,391.
//! Paths, moves and initializations are separate flat arenas. All indices are usize.
use super::*;
use crate::program::Program;
use crate::tcx::Tcx;
use crate::fxhash::HashMap;
use std::ops::Index;

mod builder;
#[cfg(test)]
mod tests;

/// Tree links are `u32` indices with `u32::MAX` for none; the place's projection lives in the
/// body's `ProjTable`.
#[derive(Clone, Copy, Debug)]
pub struct MovePath {
    next_sibling: u32,
    first_child: u32,
    parent: u32,
    pub place: Place,
}
const _: () = assert!(std::mem::size_of::<MovePath>() == 20);

impl MovePath {
    const NONE: u32 = u32::MAX;
    #[inline]
    pub(super) fn pack_opt(i: Option<usize>) -> u32 {
        match i {
            Some(v) => { assert!(v < Self::NONE as usize, "move path index overflow"); v as u32 }
            None => Self::NONE,
        }
    }
    #[inline]
    fn unpack_opt(i: u32) -> Option<usize> { (i != Self::NONE).then_some(i as usize) }
    #[inline] pub fn next_sibling(&self) -> Option<usize> { Self::unpack_opt(self.next_sibling) }
    #[inline] pub fn first_child(&self) -> Option<usize> { Self::unpack_opt(self.first_child) }
    #[inline] pub fn parent(&self) -> Option<usize> { Self::unpack_opt(self.parent) }
    #[inline] pub(super) fn set_first_child(&mut self, idx: usize) { self.first_child = Self::pack_opt(Some(idx)); }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MoveOut { pub path: usize, pub source: Location }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitKind { Deep, Shallow, NonPanicPathOnly }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InitLocation { Argument(Local), Statement(Location) }
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Init { pub path: usize, pub location: InitLocation, pub kind: InitKind }

/// Both location maps contain arena indices; block offsets include the terminator.
/// Flat CSR storage: point `p = block_offsets[loc.block.0 as usize] + loc.statement_index`
/// maps to `&entries[point_offsets[p]..point_offsets[p + 1]]`.
#[derive(Debug)]
pub struct LocationMap {
    block_offsets: Vec<usize>,
    point_offsets: Vec<usize>,
    entries: Vec<usize>,
}

impl LocationMap {
    pub(super) fn new(body: &Body) -> Self {
        let mut block_offsets = Vec::with_capacity(body.basic_blocks.len() + 1);
        block_offsets.push(0);
        let mut total_points = 0usize;
        for block in &body.basic_blocks {
            total_points += block.statements.len() + 1;
            block_offsets.push(total_points);
        }
        let mut point_offsets = Vec::with_capacity(total_points + 1);
        point_offsets.push(0);
        Self { block_offsets, point_offsets, entries: Vec::new() }
    }

    #[inline]
    fn index_of(&self, loc: Location) -> usize {
        let block = loc.block.0 as usize;
        let start = self.block_offsets[block];
        assert!(loc.statement_index < self.block_offsets[block + 1] - start);
        start + loc.statement_index
    }

    /// Appends an event index for the currently visited MIR location.
    /// Must only be called in strictly monotonic statement-then-terminator order.
    #[inline]
    pub(super) fn push_current(&mut self, loc: Location, entry: usize) {
        debug_assert_eq!(self.index_of(loc), self.point_offsets.len() - 1);
        self.entries.push(entry);
    }

    /// Closes the currently visited MIR location and advances to the next point.
    #[inline]
    pub(super) fn finish_point(&mut self) {
        self.point_offsets.push(self.entries.len());
    }

    #[inline]
    pub(super) fn is_complete(&self) -> bool {
        self.point_offsets.len() == *self.block_offsets.last().unwrap() + 1
    }
}

impl Index<Location> for LocationMap {
    type Output = [usize];
    #[inline]
    fn index(&self, loc: Location) -> &Self::Output {
        let index = self.index_of(loc);
        &self.entries[self.point_offsets[index]..self.point_offsets[index + 1]]
    }
}

#[derive(Debug)]
pub struct MoveData {
    pub move_paths: Vec<MovePath>,
    pub moves: Vec<MoveOut>,
    pub inits: Vec<Init>,
    pub loc_map: LocationMap,
    pub init_loc_map: LocationMap,
    pub path_map: Vec<Vec<usize>>,
    pub init_path_map: Vec<Vec<usize>>,
    pub rev_lookup: MovePathLookup,
}
impl MoveData {
    /// The filter is supplied by the consumer, as in rustc builder.rs:333.
    /// This layer never queries Copy or needs_drop and never diagnoses illegal moves.
    /// New move-path places (normalized field types, expanded subslices) are interned into
    /// `body.arena.projs`, so `&mut`; nothing else in the body changes.
    pub fn gather_moves(body: &mut Body, prog: &Program, tcx: &Tcx, env: crate::tcx::TypingEnv, filter: &dyn Fn(TyId) -> bool) -> Self {
        builder::gather_moves(body, prog, tcx, env, filter)
    }
    pub fn base_local(&self, mut path: usize) -> Local {
        while let Some(parent) = self.move_paths[path].parent() { path = parent; }
        self.move_paths[path].place.local
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LookupResult { Exact(usize), Parent(Option<usize>) }
#[derive(Debug)]
pub struct MovePathLookup {
    locals: Vec<Option<usize>>,
    projections: HashMap<(usize, MoveSubPath), usize>,
    /// rustc_mir_dataflow/src/un_derefer.rs:6. Chains undo DerefSeparator;
    /// saved Places retain the type-bearing prefixes of each temporary.
    deref_chains: Vec<Vec<Place>>,
}
impl MovePathLookup {
    pub fn find_local(&self, local: Local) -> Option<usize> { self.locals[local.0 as usize] }
    pub fn find(&self, projs: &ProjTable, place: &Place) -> LookupResult {
        let Some(mut path) = self.find_local(place.local) else { return LookupResult::Parent(None); };
        if place.proj.is_empty() {
            assert!(self.deref_chains[place.local.0 as usize].is_empty(), "bare deref temporary");
            return LookupResult::Exact(path);
        }
        let chain = &self.deref_chains[place.local.0 as usize];
        let elems = chain.iter().flat_map(|p| projs.elems(p.proj)).chain(projs.elems(place.proj));
        for elem in elems {
            match MoveSubPath::of(elem) {
                SubPath::One(key) => match self.projections.get(&(path, key)) {
                    Some(&child) => path = child,
                    None => return LookupResult::Parent(Some(path)),
                },
                SubPath::Skip => (),
                SubPath::Stop | SubPath::Subslice { .. } => return LookupResult::Parent(Some(path)),
            }
        }
        LookupResult::Exact(path)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum MoveSubPath { Deref, Field(FieldIdx), ConstantIndex(u64), Downcast(VariantIdx) }
#[derive(Clone, Copy, PartialEq, Eq)]
enum SubPath { One(MoveSubPath), Skip, Stop, Subslice { from: u64, to: u64 } }
impl MoveSubPath {
    fn of(elem: &PlaceElem) -> SubPath {
        SubPath::One(match elem {
            PlaceElem::Deref => Self::Deref,
            PlaceElem::Field(field, _) => Self::Field(*field),
            PlaceElem::Downcast(_, variant) => Self::Downcast(*variant),
            PlaceElem::ConstantIndex { offset, min_length, from_end: false } => Self::ConstantIndex(offset.get(*min_length)),
            PlaceElem::OpaqueCast(_) | PlaceElem::Subtype(_) => return SubPath::Skip,
            PlaceElem::Index(_) | PlaceElem::ConstantIndex { from_end: true, .. }
            | PlaceElem::Subslice { from_end: true, .. } => return SubPath::Stop,
            PlaceElem::Subslice { from, to, from_end: false } => return SubPath::Subslice { from: from.get(*to), to: *to },
        })
    }
}

#[cfg(test)]
mod incremental_tests {
    use super::*;
    use crate::mir::transform::fixtures::{aggregate, assign, block, body, local, Fx};
    use crate::types::{RegionArgsId, TyKind};

    fn moved_to(dest: u32, src: &Place) -> Statement { assign(local(dest), Rvalue::Use(Operand::Move(*src))) }
    fn at(statement_index: usize) -> Location { Location { block: BasicBlock(0), statement_index } }

    #[test]
    fn move_data_csr_location_map_preserves_multi_event_terminator_and_empty_blocks() {
        use crate::mir::transform::fixtures::{call, mv};
        let fx = Fx::new("fn take(_: (u8, u8), _: [u8; 3]) {}");
        let byte = fx.u8();
        let pair = fx.tcx.tys.intern(TyKind::Tuple(fx.tcx.tys.mk_list(&[byte, byte])));
        let triple = fx.array(byte, 3);
        let mut projs = ProjTable::new();
        let sub = projs.place_from_slice(Local(2), &[PlaceElem::subslice(1, 4, false)]);
        let mut b = body(fx.def("nf"), BodyKind::Fn, fx.tcx.tys.unit, &[byte], &[fx.array(byte, 4), byte, pair, triple, fx.fn_ty("take")], vec![
            block(vec![], TerminatorKind::Goto { target: BasicBlock(1) }),
            block(vec![assign(local(4), aggregate(AggregateKind::Tuple, vec![mv(1), mv(3)])),
                moved_to(5, &sub), moved_to(1, &local(1))], call(mv(6), vec![mv(4), mv(5)], local(0), 2)),
            block(vec![], TerminatorKind::Return),
        ]);
        b.arena.projs = projs;
        let data = MoveData::gather_moves(&mut b, &fx.prog, &fx.tcx, fx.env, &|_| true);
        let points: &[(u32, usize, &[usize], &[usize])] = &[
            (0, 0, &[], &[]), (1, 0, &[0, 1], &[1]), (1, 1, &[2, 3, 4], &[2]),
            (1, 2, &[5], &[3]), (1, 3, &[6, 7, 8], &[4]), (2, 0, &[], &[]),
        ];
        for &(block, statement_index, moves, inits) in points {
            let loc = Location { block: BasicBlock(block), statement_index };
            assert_eq!(&data.loc_map[loc], moves, "moves at {loc:?}");
            assert_eq!(&data.init_loc_map[loc], inits, "inits at {loc:?}");
        }
        assert_eq!(data.moves.iter().map(|m| m.path).collect::<Vec<_>>(), [1, 3, 7, 8, 9, 1, 6, 4, 5]);
        assert_eq!(data.inits[0].location, InitLocation::Argument(Local(1)));
        assert_eq!(data.inits[4].kind, InitKind::NonPanicPathOnly);
        // An invalid statement index cannot name a point in the following block.
        assert!(std::panic::catch_unwind(|| &data.loc_map[at(1)]).is_err());
        assert!(std::panic::catch_unwind(|| &data.init_loc_map[Location { block: BasicBlock(3), statement_index: 0 }]).is_err());
    }

    #[test]
    fn move_data_incremental_matches_reference() {
        let fx = Fx::new(r#"#[lang = "owned_box"] struct Heap<T>(*mut T);
            struct Wrap { item: Choice } enum Choice { Full((Heap<u8>,)) }"#);
        let tys = &fx.tcx.tys;
        let byte = fx.u8();
        let heap = tys.intern(TyKind::Adt(fx.def("Heap"), tys.mk_list(&[byte]), RegionArgsId::EMPTY));
        let tuple = tys.intern(TyKind::Tuple(tys.mk_list(&[heap])));
        let wrapper = fx.adt("Wrap");
        let choice = fx.adt("Choice");
        let field = |ty| PlaceElem::Field(FieldIdx(0), ty);
        // Deliberately stale MIR field annotation: the stored child must use the normalized field type.
        let projected_elems = [PlaceElem::OpaqueCast(wrapper), field(byte),
            PlaceElem::Downcast(None, VariantIdx(0)), field(tuple), PlaceElem::Subtype(tuple), field(heap), PlaceElem::Deref];
        let mut projs = ProjTable::new();
        let projected = projs.place_from_slice(Local(1), &projected_elems);
        let union_field = projs.place_from_slice(Local(2), &[field(byte)]);
        let sub = projs.place_from_slice(Local(3), &[PlaceElem::subslice(1, 3, false)]);
        let mut b = body(fx.def("nf"), BodyKind::Fn, tys.unit, &[wrapper, fx.adt("U"), fx.array(byte, 3)], &[byte],
            vec![block(vec![moved_to(4, &projected), moved_to(4, &union_field), moved_to(4, &sub),
                moved_to(4, &local(4)), moved_to(4, &projected), moved_to(4, &sub)], TerminatorKind::Return)]);
        b.arena.projs = projs;
        let data = MoveData::gather_moves(&mut b, &fx.prog, &fx.tcx, fx.env, &|_| true);
        // The reference tree is specified in insertion order. Skipped casts are retained in the
        // stored spelling of each prefix, but contribute no edge to the reverse lookup.
        let mut paths: Vec<(Place, Option<usize>)> = (0..5).map(|i| (local(i), None)).collect();
        let mut edges = HashMap::default();
        for (len, parent, key) in [(2, 1, MoveSubPath::Field(FieldIdx(0))), (3, 5, MoveSubPath::Downcast(VariantIdx(0))),
            (4, 6, MoveSubPath::Field(FieldIdx(0))), (6, 7, MoveSubPath::Field(FieldIdx(0))), (7, 8, MoveSubPath::Deref)] {
            let mut projection = projected_elems[..len].to_vec();
            if len == 2 { projection[1] = field(choice); }
            edges.insert((parent, key), paths.len());
            paths.push((b.arena.projs.place_from_slice(Local(1), &projection), Some(parent)));
        }
        for offset in 1..3 {
            edges.insert((3, MoveSubPath::ConstantIndex(offset)), paths.len());
            paths.push((b.arena.projs.place_from_slice(Local(3), &[PlaceElem::constant_index(offset, 3, false)]), Some(3)));
        }
        assert_eq!(data.rev_lookup.locals, (0..5).map(Some).collect::<Vec<_>>());
        assert_eq!(data.rev_lookup.projections, edges);
        assert_eq!(data.move_paths.len(), paths.len());
        for (i, (place, parent)) in paths.iter().enumerate() {
            let path = &data.move_paths[i];
            assert_eq!((&path.place, path.parent()), (place, *parent));
            assert_eq!(path.first_child(), paths.iter().rposition(|(_, p)| *p == Some(i)));
            assert_eq!(path.next_sibling(), parent.and_then(|_| paths[..i].iter().rposition(|(_, p)| p == parent)));
            assert_eq!(data.rev_lookup.find(&b.arena.projs, place), LookupResult::Exact(i));
        }
        let moves = [(9, 0), (2, 1), (10, 2), (11, 2), (4, 3), (9, 4), (10, 5), (11, 5)];
        assert_eq!(data.moves, moves.map(|(path, i)| MoveOut { path, source: at(i) }));
        let inits = (1..=3).map(|path| Init { path, kind: InitKind::Deep, location: InitLocation::Argument(Local(path as u32)) })
            .chain((0..6).map(|i| Init { path: 4, kind: InitKind::Deep, location: InitLocation::Statement(at(i)) })).collect::<Vec<_>>();
        assert_eq!(data.inits, inits);
    }

    #[test]
    fn move_data_deref_chain_through_tuple_field_and_early_return_reuse() {
        let fx = Fx::new(r#"#[lang = "owned_box"] struct Heap<T>(*mut T);"#);
        let tys = &fx.tcx.tys;
        let byte = fx.u8();
        let reference = fx.ref_ty(false, byte);
        let payload = tys.intern(TyKind::Tuple(tys.mk_list(&[reference, byte])));
        let heap = tys.intern(TyKind::Adt(fx.def("Heap"), tys.mk_list(&[payload]), RegionArgsId::EMPTY));
        let outer = tys.intern(TyKind::Tuple(tys.mk_list(&[heap])));
        let mut projs = ProjTable::new();
        let root = projs.place_from_slice(Local(1), &[PlaceElem::Field(FieldIdx(0), heap)]);
        let blocked = projs.place_from_slice(Local(2), &[PlaceElem::Deref, PlaceElem::Field(FieldIdx(0), reference), PlaceElem::Deref]);
        let valid = projs.place_from_slice(Local(2), &[PlaceElem::Deref, PlaceElem::Field(FieldIdx(1), byte)]);
        let mut b = body(fx.def("nf"), BodyKind::Fn, tys.unit, &[outer], &[heap, byte], vec![block(vec![
            assign(local(2), Rvalue::CopyForDeref(root)), moved_to(3, &blocked), moved_to(3, &valid)], TerminatorKind::Return)]);
        b.local_decls.set_local_info(Local(2), LocalInfo::DerefTemp);
        b.arena.projs = projs;
        let data = MoveData::gather_moves(&mut b, &fx.prog, &fx.tcx, fx.env, &|_| true);
        assert_eq!(data.rev_lookup.deref_chains[2], [root]);
        let valid_elems = b.arena.projs.elems(valid.proj).to_vec();
        let original = b.arena.projs.extend_place(root, &valid_elems);
        let LookupResult::Exact(path) = data.rev_lookup.find(&b.arena.projs, &original) else { panic!("missing original move path") };
        assert_eq!(data.rev_lookup.find(&b.arena.projs, &valid), LookupResult::Exact(path));
        assert_eq!(data.moves, [MoveOut { path, source: at(2) }]);
        assert!(matches!(data.rev_lookup.find(&b.arena.projs, &blocked), LookupResult::Parent(Some(_))));
    }
}
