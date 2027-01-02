// ported from N:rustc_borrowck/src/dataflow.rs @8d1a764
// NLL and Polonius-next loan scopes. M0 lacks Reborrow
// and semantic inline-asm operands (the existing framework rejects InlineAsm).
use super::borrow_set::{BorrowIndex, BorrowSet};
use super::mir_nll::LocationMap;
use super::place_ext::ignore_borrow;
use super::places_conflict::{places_conflict, PlaceConflictBias};
use crate::mir::dataflow::{iterate_to_fixpoint_with_cfg, Cfg, Analysis, BitSet, EverInitializedPlaces, MaybeUninitializedPlaces, Results, ResultsCursor};
use crate::mir::move_paths::MoveData;
use crate::mir::visit::Visitor;
use crate::mir::*;
use crate::tcx::Tcx;

/// C0a supplies solved NLL region values, indexed by BorrowData::region.
/// Points include each block's terminator at statements.len(); regions must
/// already be renumbered. This is membership, not source-level lexical scope.
pub trait RegionScope {
    fn contains_point(&self, region: Region, location: Location) -> bool;
    /// None selects NLL region membership; Some selects Polonius loan liveness.
    fn is_loan_live_at(&self, _loan: BorrowIndex, _location: Location) -> Option<bool> { None }
    fn uses_loan_liveness(&self) -> bool {
        self.is_loan_live_at(0, Location::default()).is_some()
    }
    fn contains_all_points(&self, _region: Region) -> bool { false }
    fn first_point_not_in_region(&self, region: Region, block: BasicBlock, start: usize, end: usize) -> Option<usize> {
        (start..=end).find(|&statement_index| !self.contains_point(region, Location { block, statement_index }))
    }
    fn location_map(&self) -> Option<&LocationMap> { None }
}

// Tests compare the shortcuts below (no loans, one block) against the general solution of the same body.
#[cfg(test)]
thread_local! { pub(super) static FORCE_GENERAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
#[cfg(test)]
pub(super) fn force_general() -> bool { FORCE_GENERAL.with(|f| f.get()) }
#[cfg(not(test))]
#[inline(always)]
pub(super) fn force_general() -> bool { false }

/// The loans that leave scope at each point: one flat array of (point, loan), sorted once all
/// loans are in (`finish`), with a bit per point that has any. A point without a kill costs one
/// bit test; one with kills, a binary search to its run.
struct ScopeKills {
    locations: LocationMap,
    has_kill: BitSet,
    kills: Vec<(u32, u32)>,
}
impl ScopeKills {
    fn empty() -> Self {
        Self { locations: LocationMap::default(), has_kill: BitSet::new_empty(0), kills: Vec::new() }
    }
    fn new(locations: LocationMap) -> Self {
        Self { has_kill: BitSet::new_empty(locations.num_points()), locations, kills: Vec::new() }
    }
    fn insert(&mut self, location: Location, index: BorrowIndex) {
        let point = self.locations.point(location);
        self.has_kill.insert(point);
        self.kills.push((u32::try_from(point).expect("MIR point exceeds u32"), u32::try_from(index).expect("loan count exceeds u32")));
    }
    /// Loans are inserted in index order, so sorting the pairs keeps each point's loans in that order.
    fn finish(&mut self) { self.kills.sort_unstable(); }
    fn kills_at(&self, point: usize) -> &[(u32, u32)] {
        let point = point as u32;
        let start = self.kills.partition_point(|&(p, _)| p < point);
        let end = start + self.kills[start..].partition_point(|&(p, _)| p == point);
        &self.kills[start..end]
    }
    fn kill(&self, state: &mut BitSet, location: Location) {
        if self.has_kill.domain_size() == 0 { return; }
        let point = self.locations.point(location);
        if self.has_kill.contains(point) {
            for &(_, index) in self.kills_at(point) { state.remove(index as usize); }
        }
    }
    /// The kills by point, as the map this layout replaced.
    #[cfg(test)]
    fn as_map(&self) -> crate::fxhash::HashMap<u32, Vec<usize>> {
        let mut map: crate::fxhash::HashMap<u32, Vec<usize>> = Default::default();
        for &(point, index) in &self.kills { map.entry(point).or_default().push(index as usize); }
        map
    }
}

struct OutOfScopePrecomputer<'a> {
    body: &'a Body,
    regioncx: &'a dyn RegionScope,
    visited: BitSet,
    visit_stack: Vec<Location>,
    borrows_out_of_scope_at_location: ScopeKills,
}
impl OutOfScopePrecomputer<'_> {
    fn compute(body: &Body, regioncx: &dyn RegionScope, borrow_set: &BorrowSet) -> ScopeKills {
        let mut prec = OutOfScopePrecomputer {
            body, regioncx, visited: BitSet::new_empty(body.basic_blocks.len()),
            visit_stack: Vec::new(), borrows_out_of_scope_at_location: ScopeKills::new(
                regioncx.location_map().cloned().unwrap_or_else(|| LocationMap::new(body))),
        };
        for (index, data) in borrow_set.iter_enumerated() {
            prec.precompute_borrows_out_of_scope(index, data.region, data.reserve_location);
        }
        prec.borrows_out_of_scope_at_location.finish();
        prec.borrows_out_of_scope_at_location
    }
    fn precompute_borrows_out_of_scope(&mut self, index: BorrowIndex, region: Region, first: Location) {
        // Do not mark the issuing block visited: a backedge must scan its prefix
        // before the reservation too. All subsequent visits start at statement 0.
        let uses_loan_liveness = self.regioncx.uses_loan_liveness();
        debug_assert_eq!(uses_loan_liveness, self.regioncx.is_loan_live_at(index, first).is_some());
        if !uses_loan_liveness && self.regioncx.contains_all_points(region) { return; }
        self.visit_stack.push(first);
        while let Some(start) = self.visit_stack.pop() {
            let block = &self.body.basic_blocks[start.block.0 as usize];
            let end = block.statements.len();
            let kill = if uses_loan_liveness {
                (start.statement_index..=end).find(|&statement_index| {
                    let at = Location { block: start.block, statement_index };
                    // Early kills precede issuance, even on a backedge to the reservation.
                    match self.regioncx.is_loan_live_at(index, at) {
                        Some(live) => at != first && !live,
                        None => !self.regioncx.contains_point(region, at),
                    }
                })
            } else {
                self.regioncx.first_point_not_in_region(region, start.block, start.statement_index, end)
            };
            if let Some(statement_index) = kill {
                self.borrows_out_of_scope_at_location.insert(Location { block: start.block, statement_index }, index);
                continue; // The loan is dead on this path; do not visit successors.
            }
            self.visit_terminator(&self.body.arena, block.terminator.as_ref().unwrap(), start);
        }
        self.visited.clear();
    }
}
impl Visitor for OutOfScopePrecomputer<'_> {
    fn visit_target(&mut self, target: &BasicBlock, _: bool, _: Location) {
        if self.visited.insert(target.0 as usize) {
            self.visit_stack.push(Location { block: *target, statement_index: 0 });
        }
    }
}

pub struct Borrows<'a> {
    tcx: &'a Tcx,
    body: &'a Body,
    borrow_set: &'a BorrowSet,
    borrows_out_of_scope_at_location: ScopeKills,
}
impl<'a> Borrows<'a> {
    pub fn new(tcx: &'a Tcx, body: &'a Body, regioncx: &dyn RegionScope, borrow_set: &'a BorrowSet) -> Self {
        // no loan, no scope to leave
        let borrows_out_of_scope_at_location = if borrow_set.is_empty() { ScopeKills::empty() } else { OutOfScopePrecomputer::compute(body, regioncx, borrow_set) };
        Self { tcx, body, borrow_set, borrows_out_of_scope_at_location }
    }
    fn kill_loans_out_of_scope_at_location(&self, state: &mut BitSet, location: Location) {
        self.borrows_out_of_scope_at_location.kill(state, location);
    }
    fn kill_borrows_on_place(&self, state: &mut BitSet, place: &Place) {
        let Some(indices) = self.borrow_set.borrows_on_local(place.local) else { return; };
        if place.proj.is_empty() {
            if !self.body.local_decls.is_ref_to_static(place.local) {
                for &index in indices { state.remove(index); }
            }
            return;
        }
        for &index in indices {
            if places_conflict(self.tcx, self.body, &self.borrow_set[index].borrowed_place, place, PlaceConflictBias::NoOverlap) {
                state.remove(index);
            }
        }
    }
}
impl Analysis for Borrows<'_> {
    fn bottom_value(&self, _: &Body) -> BitSet { BitSet::new_empty(self.borrow_set.len()) }
    fn apply_early_statement_effect(&self, state: &mut BitSet, _: &Statement, at: Location) {
        self.kill_loans_out_of_scope_at_location(state, at);
    }
    fn apply_primary_statement_effect(&self, state: &mut BitSet, stmt: &Statement, at: Location) {
        match &stmt.kind {
            StatementKind::Assign(lhs, rhs) => {
                if let Rvalue::Ref(_, _, place) = &self.body.arena[*rhs] {
                    if ignore_borrow(place, self.tcx, self.body, self.borrow_set.locals_state_at_exit()) { return; }
                    for &index in self.borrow_set.borrows_at_location(&at).expect("missing borrow at reservation") {
                        state.insert(index);
                    }
                }
                // Generation precedes overwrite kills, but follows early NLL kills.
                self.kill_borrows_on_place(state, lhs);
            }
            StatementKind::StorageDead(local) => self.kill_borrows_on_place(state, &Place::local(*local)),
            StatementKind::FakeRead(..) | StatementKind::SetDiscriminant { .. }
            | StatementKind::StorageLive(..) | StatementKind::PlaceMention(..)
            | StatementKind::AscribeUserType(..) | StatementKind::Intrinsic(..)
            | StatementKind::ConstEvalCounter | StatementKind::Nop | StatementKind::BackwardIncompatibleDropHint { .. } => {}
        }
    }
    fn apply_early_terminator_effect(&self, state: &mut BitSet, _: &Terminator, at: Location) {
        self.kill_loans_out_of_scope_at_location(state, at);
    }
    // Ordinary terminators and call-return edges do not kill borrows in nightly.
    // The default primary effect supplies CFG edges and rejects unsupported asm.
}

/// Solve the three domains separately, as nightly does, using M4a's engine.
pub struct Borrowck<'a> {
    pub borrows: Borrows<'a>,
    pub uninits: MaybeUninitializedPlaces<'a>,
    pub ever_inits: EverInitializedPlaces<'a>,
}
impl<'a> Borrowck<'a> {
    pub fn new(prog: &'a crate::program::Program, tcx: &'a Tcx, body: &'a Body, regions: &dyn RegionScope, borrow_set: &'a BorrowSet, moves: &'a MoveData) -> Self {
        Self {
            borrows: Borrows::new(tcx, body, regions, borrow_set),
            uninits: MaybeUninitializedPlaces::new(prog, tcx, body, moves),
            ever_inits: EverInitializedPlaces::new(body, moves),
        }
    }
    /// The three solutions. A body of one block that ends the function has no edge: its entry state is
    /// the start state, so nothing is solved and the cursor applies each effect once, as it is asked
    /// (`SingleBlock`). A body without loans solves no `Borrows` (their domain is empty).
    pub fn iterate_to_fixpoint(&self) -> BorrowckResults<'_> {
        let body = self.borrows.body;
        let has_borrows = !self.borrows.borrow_set.is_empty() || force_general();
        if is_single_block_acyclic(body) && !force_general() { return BorrowckResults { mode: ResultsMode::SingleBlock { borrowck: self, has_borrows } }; }
        let cfg = Cfg::new(body);
        BorrowckResults { mode: ResultsMode::MultiBlock {
            borrows: has_borrows.then(|| iterate_to_fixpoint_with_cfg(body, &cfg, &self.borrows)),
            uninits: iterate_to_fixpoint_with_cfg(body, &cfg, &self.uninits),
            ever_inits: iterate_to_fixpoint_with_cfg(body, &cfg, &self.ever_inits),
            cfg,
        } }
    }
}
/// One block whose terminator has no successor (`TerminatorEdges::None`): the block has no
/// predecessor either, so its entry state is `initialize_start_block` of bottom.
pub fn is_single_block_acyclic(body: &Body) -> bool {
    body.basic_blocks.len() == 1 && matches!(body.basic_blocks[0].terminator.as_ref().map(|t| &t.kind),
        Some(TerminatorKind::Return | TerminatorKind::UnwindResume | TerminatorKind::UnwindTerminate(_)
            | TerminatorKind::Unreachable | TerminatorKind::TailCall(_) | TerminatorKind::CoroutineDrop))
}
enum ResultsMode<'a> {
    MultiBlock { cfg: Cfg, borrows: Option<Results<'a>>, uninits: Results<'a>, ever_inits: Results<'a> },
    SingleBlock { borrowck: &'a Borrowck<'a>, has_borrows: bool },
}
pub struct BorrowckResults<'a> { mode: ResultsMode<'a> }
impl<'a> BorrowckResults<'a> {
    pub fn reverse_postorder(&self) -> impl Iterator<Item = usize> + '_ {
        let postorder: &[BasicBlock] = match &self.mode {
            ResultsMode::SingleBlock { .. } => &[BasicBlock(0)],
            ResultsMode::MultiBlock { cfg, .. } => &cfg.postorder,
        };
        postorder.iter().rev().map(|block| block.0 as usize)
    }
    pub fn is_single_block(&self) -> bool { matches!(self.mode, ResultsMode::SingleBlock { .. }) }
    /// Whether `block` is reachable from the start block (the three analyses agree: none prunes an edge).
    pub fn is_reachable(&self, block: BasicBlock) -> bool {
        match &self.mode {
            ResultsMode::MultiBlock { uninits, .. } => uninits.is_reachable(block),
            ResultsMode::SingleBlock { .. } => block.0 == 0,
        }
    }
    pub fn cursor(&self) -> BorrowckCursor<'_, 'a> {
        BorrowckCursor { mode: match &self.mode {
            ResultsMode::MultiBlock { borrows, uninits, ever_inits, .. } => CursorMode::MultiBlock {
                borrows: borrows.as_ref().map(|b| b.cursor()), no_borrows: BitSet::new_empty(0), uninits: uninits.cursor(), ever_inits: ever_inits.cursor() },
            ResultsMode::SingleBlock { borrowck, has_borrows } => {
                let body = borrowck.borrows.body;
                CursorMode::SingleBlock { borrowck: *borrowck, has_borrows: *has_borrows,
                    borrows: if *has_borrows { borrowck.borrows.bottom_value(body) } else { BitSet::new_empty(0) },
                    uninits: borrowck.uninits.bottom_value(body), ever_inits: borrowck.ever_inits.bottom_value(body), next_step: None }
            }
        } }
    }
}

/// A borrowed view of the transient state; no extra bitset copies per point.
/// uninits indexes MovePaths; ever_inits indexes locals (nightly initialized.rs:686).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorrowckDomain<'a> {
    pub borrows: &'a BitSet,
    pub uninits: &'a BitSet,
    pub ever_inits: &'a BitSet,
}
pub struct BorrowckCursor<'r, 'a> { mode: CursorMode<'r, 'a> }
enum CursorMode<'r, 'a> {
    MultiBlock { borrows: Option<ResultsCursor<'r, 'a>>, no_borrows: BitSet, uninits: ResultsCursor<'r, 'a>, ever_inits: ResultsCursor<'r, 'a> },
    /// The states after `next_step` effects of block 0 (`None`: not positioned yet), in the engine's
    /// step order: early then primary, per statement and then for the terminator.
    SingleBlock { borrowck: &'a Borrowck<'a>, has_borrows: bool, borrows: BitSet, uninits: BitSet, ever_inits: BitSet, next_step: Option<usize> },
}
impl BorrowckCursor<'_, '_> {
    pub fn seek_before_primary_effect(&mut self, at: Location) { self.seek(at, false); }
    pub fn seek_after_primary_effect(&mut self, at: Location) { self.seek(at, true); }
    fn seek(&mut self, at: Location, primary: bool) {
        match &mut self.mode {
            CursorMode::MultiBlock { borrows, uninits, ever_inits, .. } => {
                if let Some(borrows) = borrows { if primary { borrows.seek_after_primary_effect(at) } else { borrows.seek_before_primary_effect(at) } }
                if primary { uninits.seek_after_primary_effect(at); ever_inits.seek_after_primary_effect(at); }
                else { uninits.seek_before_primary_effect(at); ever_inits.seek_before_primary_effect(at); }
            }
            CursorMode::SingleBlock { borrowck, has_borrows, borrows, uninits, ever_inits, next_step } => {
                let body = borrowck.borrows.body;
                let data = &body.basic_blocks[0];
                assert!(at.block.0 == 0 && at.statement_index <= data.statements.len());
                let target = at.statement_index * 2 + if primary { 2 } else { 1 };
                let mut step = match *next_step {
                    Some(step) if step <= target => step,
                    // first use, or a seek backwards: from the start state again
                    _ => {
                        if *has_borrows { borrows.clear(); borrowck.borrows.initialize_start_block(body, borrows); }
                        uninits.clear(); borrowck.uninits.initialize_start_block(body, uninits);
                        ever_inits.clear(); borrowck.ever_inits.initialize_start_block(body, ever_inits);
                        0
                    }
                };
                while step < target {
                    let at = Location { block: BasicBlock(0), statement_index: step / 2 };
                    let apply = |analysis: &dyn Analysis, state: &mut BitSet| match data.statements.get(at.statement_index) {
                        Some(stmt) => if step % 2 == 0 { analysis.apply_early_statement_effect(state, stmt, at) } else { analysis.apply_primary_statement_effect(state, stmt, at) },
                        None => {
                            let term = data.terminator.as_ref().expect("unfinished MIR block");
                            if step % 2 == 0 { analysis.apply_early_terminator_effect(state, term, at) } else { analysis.apply_primary_terminator_effect(state, &body.arena, term, at); }
                        }
                    };
                    if *has_borrows { apply(&borrowck.borrows, borrows); }
                    apply(&borrowck.uninits, uninits);
                    apply(&borrowck.ever_inits, ever_inits);
                    step += 1;
                }
                *next_step = Some(step);
            }
        }
    }
    pub fn get(&self) -> BorrowckDomain<'_> {
        match &self.mode {
            CursorMode::MultiBlock { borrows, no_borrows, uninits, ever_inits } =>
                BorrowckDomain { borrows: borrows.as_ref().map_or(no_borrows, |b| b.get()), uninits: uninits.get(), ever_inits: ever_inits.get() },
            CursorMode::SingleBlock { borrows, uninits, ever_inits, next_step, .. } => {
                assert!(next_step.is_some(), "cursor must be positioned before inspection");
                BorrowckDomain { borrows, uninits, ever_inits }
            }
        }
    }
}

#[cfg(test)]
mod scope_tests {
    use super::*;
    use crate::borrowck::mir_nll::{compute_regions, MirRegionResult, RegionInput};
    use crate::borrowck::polonius::LiveLoans;
    use crate::borrowck::region_infer::{NllRegionVariableOrigin as Origin, RegionDefinition, values::LivenessValues};
    use crate::borrowck::type_check::free_region_relations::UniversalRegionRelations;
    use crate::borrowck::universal_regions::{RegionClassification, UniversalRegions};
    use crate::fxhash::HashMap;
    use crate::mir::transform::fixtures::{assign, block, body, local, stmt, Fx};
    use crate::types::UniverseIndex;

    // The issuing block has a prefix that can be reached only on the backedge.
    fn loop_body(fx: &Fx, regions: [u32; 2]) -> (Body, BorrowSet) {
        let take = |dest, r| assign(local(dest), Rvalue::Ref(Region(r), BorrowKind::Shared, local(1)));
        let r = fx.ref_ty(false, fx.u8());
        let mut b = body(fx.def("nf"), BodyKind::Fn, fx.tcx.tys.unit, &[fx.u8()], &[r, r], vec![
            block(vec![stmt(StatementKind::Nop), take(2, regions[0]), take(3, regions[1])],
                TerminatorKind::Goto { target: BasicBlock(1) }),
            block(vec![stmt(StatementKind::Nop)], TerminatorKind::Goto { target: BasicBlock(0) }),
        ]);
        let moves = MoveData::gather_moves(&mut b, &fx.prog, &fx.tcx, fx.env, &|_| true);
        let loans = BorrowSet::build(&fx.tcx, &b, true, &moves);
        assert_eq!(loans.len(), 2);
        (b, loans)
    }
    fn solve(fx: &Fx, body: &Body, holes: [usize; 2], live_loans: Option<LiveLoans>) -> MirRegionResult {
        let n = LocationMap::new(body).num_points();
        let mut live = LivenessValues::new(3, n);
        live.add_all_points(0);
        for (row, hole) in holes.into_iter().enumerate() {
            for p in (0..n).filter(|&p| p != hole) { live.add_point(row as crate::borrowck::constraints::RegionVid + 1, p); }
        }
        if let Some(loans) = live_loans { live.record_live_loans(loans); }
        compute_regions(&fx.tcx, &fx.prog, body, RegionInput {
            polonius: Default::default(), tainted_by_errors: false,
            definitions: [Origin::FreeRegion, Origin::Existential, Origin::Existential].map(|origin|
                RegionDefinition { origin, universe: UniverseIndex::ROOT, external_name: None }).to_vec(),
            relations: UniversalRegionRelations::create(UniversalRegions::new(0, None, vec![(0, RegionClassification::Global)]), 3, &[]),
            outlives: Default::default(), liveness: live, type_tests: vec![], advisories: vec![], universe_causes: vec![],
        }, false)
    }
    // Independent point-by-point walk, including the edge from the terminator to statement zero.
    fn reference(body: &Body, regions: &MirRegionResult, loans: &BorrowSet) -> HashMap<u32, Vec<usize>> {
        let map = &regions.locations;
        let mut kills: HashMap<u32, Vec<usize>> = Default::default();
        for (i, data) in loans.iter_enumerated() {
            let first = map.point(data.reserve_location);
            let mut work = vec![first];
            let mut seen = BitSet::new_empty(map.num_points());
            while let Some(p) = work.pop() {
                if !seen.insert(p) { continue; }
                let at = map.location(p);
                let killed = match regions.is_loan_live_at(i, at) {
                    Some(live) => p != first && !live,
                    None => !regions.contains_point(data.region, at),
                };
                if killed { kills.entry(p as u32).or_default().push(i); }
                else { work.extend(map.successors(body, p)); }
            }
        }
        kills
    }
    #[test]
    fn out_of_scope_interval_fast_path_matches_pointwise() {
        let fx = Fx::new("");
        let (body, loans) = loop_body(&fx, [0, 1]);
        let regions = solve(&fx, &body, [0, 4], None);
        assert!(regions.contains_all_points(Region(0)) && !regions.contains_all_points(Region(1)));
        for r in [Region(0), Region(1), Region(2)] {
            for (b, data) in body.basic_blocks.iter().enumerate() {
                let block = BasicBlock(b as u32);
                for start in 0..=data.statements.len() {
                    let end = data.statements.len();
                    let expected = (start..=end).find(|&statement_index| !regions.contains_point(r, Location { block, statement_index }));
                    assert_eq!(regions.first_point_not_in_region(r, block, start, end), expected);
                }
            }
        }
        let mut prec = OutOfScopePrecomputer { body: &body, regioncx: &regions, visited: BitSet::new_empty(2),
            visit_stack: vec![], borrows_out_of_scope_at_location: ScopeKills::new(regions.locations.clone()) };
        for (i, loan) in loans.iter_enumerated() {
            prec.precompute_borrows_out_of_scope(i, loan.region, loan.reserve_location);
            assert!(prec.visit_stack.is_empty(), "a completed loan left work for the next loan");
        }
        prec.borrows_out_of_scope_at_location.finish();
        assert_eq!(prec.borrows_out_of_scope_at_location.as_map(), reference(&body, &regions, &loans));
        assert_eq!(prec.borrows_out_of_scope_at_location.kills_at(0), [(0, 1)]);
    }
    #[test]
    fn out_of_scope_polonius_mode_uses_loan_liveness() {
        let fx = Fx::new("");
        let (body, loans) = loop_body(&fx, [0, 0]);
        let n = LocationMap::new(&body).num_points();
        let mut live = LiveLoans::new(n, loans.len());
        // Both issue in a universal region. Loan 0 first dies on loop re-entry; loan 1 dies in block 1.
        for p in 2..n { live.insert(p, 0); }
        live.insert(3, 1);
        let regions = solve(&fx, &body, [0, 4], Some(live));
        assert!(regions.uses_loan_liveness() && regions.contains_all_points(Region(0)));
        let actual = OutOfScopePrecomputer::compute(&body, &regions, &loans);
        assert_eq!(actual.as_map(), reference(&body, &regions, &loans));
        assert_eq!(actual.kills_at(0), [(0, 0)]);
        assert_eq!(actual.kills_at(4), [(4, 1)]);
        assert!(actual.kills_at(1).is_empty() && actual.kills_at(5).is_empty(), "points without a kill have an empty run");
    }
    #[test]
    fn scope_kills_terminator_adjacent_to_next_block_stmt0() {
        let fx = Fx::new("");
        let (body, loans) = loop_body(&fx, [1, 2]);
        let regions = solve(&fx, &body, [3, 4], None);
        let analysis = Borrows::new(&fx.tcx, &body, &regions, &loans);
        for p in 0..regions.locations.num_points() {
            let mut state = BitSet::new_filled(2);
            analysis.kill_loans_out_of_scope_at_location(&mut state, regions.locations.location(p));
            assert_eq!((state.contains(0), state.contains(1)), (p != 3, p != 4), "point {p}");
        }
    }
}
