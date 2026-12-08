// ported from N:rustc_borrowck/src/type_check/liveness/{mod.rs,trace.rs,local_use_map.rs} @8d1a764
// (1.97.1 where the two differ: overflow spans at the first drop location, no polonius
// legacy facts). C1's Polonius hooks (deferred locals, live-region variances) and the
// shared use/drop trace; dropck runs through `LivenessOps`, whose constraints are
// registered eagerly at the drop locations.
use crate::borrowck::constraints::{ConstraintCategory, OutlivesConstraintSet, RegionVid};
use crate::borrowck::mir_nll::LocationMap;
use crate::borrowck::polonius::{self, PoloniusContext};
use crate::borrowck::def_use::{categorize, DefUse};
use crate::borrowck::universal_regions::UniversalRegions;
use crate::consts::GenericArg;
use crate::fxhash::HashMap;
use crate::mir::{*, visit::{Visitor, PlaceContext}, dataflow::{BitSet, MaybeInitializedPlaces, iterate_to_fixpoint}};
use crate::mir::move_paths::MoveData;
use crate::next_solver::type_op::QueryRegionConstraints;
use crate::program::Program;
use crate::tcx::Tcx;
use crate::types::{RegionId, TyId, TypeFlags, variance::V};
use super::{Locations, MirTypeckRegionConstraints};

/// `DropckOutlivesResult` plus the region constraints of the `DropckOutlives` type op
/// (trace.rs `DropData`). Computed once per local type and environment.
#[derive(Clone, Debug, Default)]
pub struct DropckData {
    /// Everything the destructor may touch: these must be live where the local is dropped
    /// (`#[may_dangle]` parameters are not among them).
    pub kinds: Vec<GenericArg>,
    /// Types whose drop-glue computation overflowed the recursion limit.
    pub overflows: Vec<TyId>,
    /// The outlives constraints of the query, registered at every drop location.
    pub region_constraint_data: Option<QueryRegionConstraints>,
}

/// An overflow while adding drop-check rules for `ty` (E0320), reported at `span`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropckOverflow { pub span: Span, pub ty: TyId, pub overflow_ty: TyId }

/// The operations liveness needs from N01's inference context.
pub trait LivenessOps {
    /// True only when dropck can be proven to return no kinds, overflows or
    /// region constraints within the crate's recursion limit.
    fn is_trivially_empty_dropck(&mut self, _ty: TyId) -> bool { false }
    /// trace.rs `compute_drop_data`: the `DropckOutlives` type op for `ty`, performed in
    /// the body's environment. A failing query reports its errors and yields
    /// `DropckData::default()` (no kinds, no constraints).
    fn dropck_outlives(&mut self, ty: TyId, span: Span) -> DropckData;
    /// `for_liveness::FreeRegionsVisitor`: the free regions of `value` that must be live
    /// where it is (components of aliases already implied by their environment are skipped).
    fn free_regions_for_liveness(&mut self, value: GenericArg) -> Vec<RegionId>;
    /// `TypeChecker::push_region_constraints`: converts the retained query constraints
    /// into `out` at `locations`.
    /// `span` is where they are blamed: the location's, or that of a nested body's requirement.
    fn push_region_constraints(&mut self, out: &mut MirTypeckRegionConstraints, locations: Locations, span: Span,
        category: ConstraintCategory, data: &QueryRegionConstraints);
}

#[derive(Default)]
struct LocalUses { defs: Vec<usize>, uses: Vec<usize>, drops: Vec<usize> }
/// The local-use map covers the relevant and the deferred locals. Initialization
/// dataflow is only solved if a drop-live query needs it.
pub struct LivenessComputation<'a> {
    prog: &'a Program, tcx: &'a Tcx, body: &'a Body, locations: &'a LocationMap, moves: &'a MoveData,
    uses: Vec<LocalUses>, predecessors: crate::borrowck::mir_nll::Predecessors,
    init_states: Option<Vec<Option<(BitSet, BitSet)>>>,
    is_block_start: BitSet,
    point_block: Vec<u32>,
    // Marks are local to one traversal. Zero is reserved for unvisited points.
    stamp: u32,
    defs_stamp: Vec<u32>,
    use_stamp: Vec<u32>,
    drop_stamp: Vec<u32>,
    stack: Vec<usize>,
    touched_use: Vec<usize>,
    touched_drop: Vec<usize>,
    fast_ranges: Vec<(usize, usize)>,
    drop_locations_buf: Vec<usize>,
}
/// One local's liveness: where its value may still be used, where it may only be dropped,
/// and the drops that start the latter (`drop_locations`).
pub struct LocalLiveness { pub use_live: BitSet, pub drop_live: BitSet, pub drop_locations: Vec<usize> }
impl<'a> LivenessComputation<'a> {
    /// The use map of every local.
    pub fn new(prog: &'a Program, tcx: &'a Tcx, body: &'a Body, locations: &'a LocationMap, moves: &'a MoveData) -> Self {
        Self::for_locals(prog, tcx, body, locations, moves, |_| true)
    }
    /// LocalUseMap::build: appearances are only recorded for the locals asked about.
    pub fn for_locals(prog: &'a Program, tcx: &'a Tcx, body: &'a Body, locations: &'a LocationMap, moves: &'a MoveData,
        wanted: impl Fn(Local) -> bool) -> Self {
        struct Uses<'a, F> { map: &'a LocationMap, wanted: F, locals: Vec<LocalUses> }
        impl<F: Fn(Local) -> bool> Visitor for Uses<'_, F> {
            fn visit_local(&mut self, local: &Local, context: PlaceContext, at: Location) {
                if !(self.wanted)(*local) { return; }
                let Some(kind) = categorize(context) else { return; };
                let row = &mut self.locals[local.0 as usize];
                let points = match kind { DefUse::Def => &mut row.defs, DefUse::Use => &mut row.uses, DefUse::Drop => &mut row.drops };
                points.push(self.map.point(at));
            }
        }
        let mut uses = Uses { map: locations, wanted, locals: (0..body.local_decls.len()).map(|_| LocalUses::default()).collect() };
        let n = locations.num_points();
        let mut is_block_start = BitSet::new_empty(n);
        let mut point_block = Vec::with_capacity(n);
        for (b, block) in body.basic_blocks.iter().enumerate() {
            let bb = BasicBlock(b as u32);
            let start = locations.point(Location { block: bb, statement_index: 0 });
            is_block_start.insert(start);
            point_block.resize(start + block.statements.len() + 1, bb.0);
            uses.visit_basic_block_data(&body.projs, bb, block);
        }
        // Each same-block range needs a distinct def and at least one use.
        let max_ranges = uses.locals.iter().map(|row| row.defs.len().min(row.uses.len())).max().unwrap_or(0);
        Self { prog, tcx, body, locations, moves, uses: uses.locals, predecessors: locations.predecessors(body),
            init_states: None, is_block_start, point_block, stamp: 0, defs_stamp: vec![0; n], use_stamp: vec![0; n],
            drop_stamp: vec![0; n], stack: Vec::new(), touched_use: Vec::new(), touched_drop: Vec::new(),
            fast_ranges: Vec::with_capacity(max_ranges), drop_locations_buf: Vec::new() }
    }
    pub fn drops(&self, local: Local) -> &[usize] { &self.uses[local.0 as usize].drops }
    pub fn compute(&mut self, local: Local) -> (BitSet, BitSet) {
        let l = self.compute_full(local);
        (l.use_live, l.drop_live)
    }
    pub fn compute_full(&mut self, local: Local) -> LocalLiveness {
        self.trace_local(local, true);
        let mut use_live = BitSet::new_empty(self.locations.num_points());
        let mut drop_live = BitSet::new_empty(self.locations.num_points());
        for &p in &self.touched_use { use_live.insert(p); }
        for &p in &self.touched_drop { drop_live.insert(p); }
        LocalLiveness { use_live, drop_live, drop_locations: self.drop_locations_buf.clone() }
    }

    /// When every use encounters a def before reaching its block entry, DFS
    /// visits exactly the points after that def through its last use.
    fn same_block_ranges(&mut self, local: Local) -> bool {
        let row = &self.uses[local.0 as usize];
        self.fast_ranges.clear();
        if row.defs.is_empty() { return false; }
        debug_assert!(row.defs.is_sorted() && row.uses.is_sorted());
        let mut di = 0;
        for &u in &row.uses {
            while di + 1 < row.defs.len() && row.defs[di + 1] <= u { di += 1; }
            let d = row.defs[di];
            if d > u || self.point_block[d] != self.point_block[u] { return false; }
            if d == u { continue; }
            let lo = d + 1;
            if let Some(last) = self.fast_ranges.last_mut() {
                if last.0 == lo { last.1 = u; continue; }
            }
            self.fast_ranges.push((lo, u));
        }
        true
    }

    fn trace_local(&mut self, local: Local, need_drop: bool) {
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.defs_stamp.fill(0);
            self.use_stamp.fill(0);
            self.drop_stamp.fill(0);
            self.stamp = 1;
        }
        let stamp = self.stamp;
        self.touched_use.clear();
        self.touched_drop.clear();
        self.drop_locations_buf.clear();
        debug_assert!(self.stack.is_empty());
        let row = &self.uses[local.0 as usize];
        for &p in &row.defs { self.defs_stamp[p] = stamp; }
        self.stack.extend_from_slice(&row.uses);
        while let Some(p) = self.stack.pop() {
            if self.defs_stamp[p] == stamp || self.use_stamp[p] == stamp { continue; }
            self.use_stamp[p] = stamp;
            self.touched_use.push(p);
            self.stack.extend_from_slice(&self.predecessors[p]);
        }
        if !need_drop { return; }
        if let Some(path) = self.moves.rev_lookup.find_local(local) {
            // LocalUseMap's appearance lists are LIFO: nightly sees the last drop first.
            for i in (0..row.drops.len()).rev() {
                let p = self.drops(local)[i];
                if self.drop_stamp[p] != stamp && self.initialized_at(p, path, false) {
                    self.drop_stamp[p] = stamp;
                    self.touched_drop.push(p);
                    self.drop_locations_buf.push(p);
                    self.stack.push(p);
                }
            }
            while let Some(p) = self.stack.pop() {
                for i in self.predecessors.range(p) {
                    let q = self.predecessors.at(i);
                    if self.defs_stamp[q] == stamp || self.use_stamp[q] == stamp || self.drop_stamp[q] == stamp { continue; }
                    // Check initializedness only at predecessor block exits. A
                    // move within a block was already a use-live boundary.
                    if self.is_block_start.contains(p) && !self.initialized_at(q, path, true) { continue; }
                    self.drop_stamp[q] = stamp;
                    self.touched_drop.push(q);
                    self.stack.push(q);
                }
            }
        }
    }
    fn initialized_at(&mut self, point: usize, path: usize, after: bool) -> bool {
        let states = self.init_states.get_or_insert_with(|| {
            let analysis = MaybeInitializedPlaces::new(self.prog, self.tcx, self.body, self.moves);
            let results = iterate_to_fixpoint(self.body, &analysis);
            let mut cursor = results.cursor();
            self.body.basic_blocks.iter().enumerate().map(|(b, block)| {
                let block_id = BasicBlock(b as u32);
                if !results.is_reachable(block_id) { return None; }
                let at = Location { block: block_id, statement_index: block.statements.len() };
                cursor.seek_before_primary_effect(at); let before = cursor.get().clone();
                cursor.seek_after_primary_effect(at);
                Some((before, cursor.get().clone()))
            }).collect()
        });
        let Some((before, exit)) = &states[self.point_block[point] as usize] else { return false; };
        let state = if after { exit } else { before };
        let mut initialized = false;
        crate::mir::drop_flag_effects::on_all_children_bits(self.moves, path, &mut |p| initialized |= state.contains(p));
        initialized
    }
}

/// What `generate` works on: the type checker's constraints so far (N:mod.rs `typeck`).
pub struct LivenessCx<'a> {
    pub tcx: &'a Tcx,
    pub prog: &'a Program,
    pub infcx: &'a mut dyn LivenessOps,
    pub body: &'a Body,
    pub moves: &'a MoveData,
    pub universals: &'a UniversalRegions,
    pub locations: &'a LocationMap,
    /// `borrow_set.len() != 0`: loan liveness is the only consumer of deferred liveness.
    pub has_loans: bool,
    pub constraints: &'a mut MirTypeckRegionConstraints,
    pub polonius: &'a mut PoloniusContext,
    pub overflows: &'a mut Vec<DropckOverflow>,
}

/// liveness/mod.rs:29 `generate`: combines liveness analysis with initialization analysis to
/// determine which regions are live at which points, due to ordinary uses and to drops.
pub fn generate(mut cx: LivenessCx<'_>) {
    // Universal regions are live at every point.
    for region in cx.universals.universal_regions_iter() { cx.constraints.liveness_constraints.add_all_points(region); }

    let free_regions = regions_that_outlive_free_regions(cx.universals, &cx.constraints.outlives_constraints);
    let (relevant_live_locals, boring_locals) = compute_relevant_live_locals(&cx, &free_regions);

    // Under Polonius, locals containing regions that outlive universal regions are relevant and
    // only locals containing solely universal regions are boring; their liveness is only needed
    // when propagating loans, so it is deferred until the localized graph traversal reaches them.
    let deferred_locals: Vec<Local> = if !cx.has_loans { vec![] } else {
        let mut boring_nll_locals = BitSet::new_empty(cx.body.local_decls.len());
        for l in &boring_locals { boring_nll_locals.insert(l.0 as usize); }
        let deferred: Vec<Local> = cx.body.local_decls.tys().iter().enumerate().filter_map(|(i, &ty)| {
            let local = Local(i as u32);
            // The polonius-relevant locals are the ones whose types do not only contain universal regions.
            (boring_nll_locals.contains(i)
                && !all_free_regions_meet(&cx, ty, &|r| cx.universals.is_universal_region(r))).then_some(local)
        }).collect();
        cx.polonius.boring_nll_locals = boring_locals.clone();
        deferred
    };

    trace(&mut cx, &relevant_live_locals, &boring_locals, &deferred_locals);

    // Regions that should be live where they appear within rvalues or within a call:
    // args, regions and types.
    record_regular_live_regions(&mut cx);
}

/// `tcx.all_free_regions_meet`: every free region of `ty` (as a vid) satisfies `pred`.
fn all_free_regions_meet(cx: &LivenessCx<'_>, ty: TyId, pred: &dyn Fn(RegionVid) -> bool) -> bool {
    if !cx.tcx.tys.flags(ty).intersects(TypeFlags::HAS_FREE_REGIONS) { return true; }
    let mut all = true;
    polonius::for_each_region_in(cx.tcx, cx.universals, ty, &mut |r| all = all && pred(r));
    all
}

/// The subset of locals for which we need to do a liveness computation: those with some region
/// in their type that is not known to outlive a free region (it may be valid for just a part of
/// the body). Returns (relevant, boring).
fn compute_relevant_live_locals(cx: &LivenessCx<'_>, free_regions: &[bool]) -> (Vec<Local>, Vec<Local>) {
    let (mut relevant, mut boring) = (vec![], vec![]);
    for (i, &ty) in cx.body.local_decls.tys().iter().enumerate() {
        if all_free_regions_meet(cx, ty, &|r| free_regions.get(r as usize).copied().unwrap_or(false)) { boring.push(Local(i as u32)) } else { relevant.push(Local(i as u32)) }
    }
    (relevant, boring)
}

/// All regions currently known to outlive free regions: the outlives constraints force them
/// to be live over the whole body, so no liveness is computed for them. A depth-first search
/// from the universal regions over the reverse constraint graph (`R1: R2` is the edge `R2 -> R1`).
fn regions_that_outlive_free_regions(universals: &UniversalRegions, constraints: &OutlivesConstraintSet) -> Vec<bool> {
    // Hot: reads `constraints.edges` only, never the blame.
    let num = constraints.edges.iter().flat_map(|e| [e.sup, e.sub]).chain(universals.universal_regions_iter()).max().map_or(0, |m| m as usize + 1);
    let graph = constraints.reverse_graph(num);
    let mut outlives_free_region = vec![false; num];
    let mut stack: Vec<_> = universals.universal_regions_iter().collect();
    for &r in &stack { outlives_free_region[r as usize] = true; }
    while let Some(sub_region) = stack.pop() {
        for e in graph.outgoing_edges(sub_region, constraints) {
            if !std::mem::replace(&mut outlives_free_region[e.sup as usize], true) { stack.push(e.sup); }
        }
    }
    outlives_free_region
}

/// trace.rs:47 `trace`: for each variable X that requires a liveness computation, a reverse DFS
/// from its uses finds the USE-LIVE points (every region of its type is live there); a second
/// search from its drops, stopping at uses and definitions, finds the DROP-LIVE points, where
/// the regions of the `dropck_outlives` result (respecting `#[may_dangle]`) are live.
fn trace(cx: &mut LivenessCx<'_>, relevant: &[Local], boring: &[Local], deferred: &[Local]) {
    // The use map also covers the deferred locals: their liveness is computed later, from the
    // same map, when the loan liveness traversal first reaches one of their regions.
    let mut covered = vec![false; cx.body.local_decls.len()];
    for l in relevant.iter().chain(deferred) { covered[l.0 as usize] = true; }
    let mut comp = LivenessComputation::for_locals(cx.prog, cx.tcx, cx.body, cx.locations, cx.moves, |l| covered[l.0 as usize]);
    let mut drop_data: HashMap<TyId, DropckData> = HashMap::default();
    for &local in relevant { compute_for_local(cx, &mut comp, &mut drop_data, local); }
    let mut is_deferred = BitSet::new_empty(if deferred.is_empty() { 0 } else { cx.body.local_decls.len() });
    for l in deferred { is_deferred.insert(l.0 as usize); }
    for &local in boring {
        dropck_boring_local(cx, &mut comp, &mut drop_data, local, !deferred.is_empty() && is_deferred.contains(local.0 as usize));
    }
}

fn compute_for_local(cx: &mut LivenessCx<'_>, comp: &mut LivenessComputation<'_>, drop_data: &mut HashMap<TyId, DropckData>, local: Local) {
    let local_ty = cx.body.local_decls.ty(local);
    let need_drop = cx.has_loans || (!comp.drops(local).is_empty() && !cx.infcx.is_trivially_empty_dropck(local_ty));
    if !need_drop {
        if comp.uses[local.0 as usize].uses.is_empty() { return; }
        if comp.same_block_ranges(local) {
            make_all_regions_live_ranges(cx, GenericArg::Type(local_ty), &comp.fast_ranges);
            return;
        }
    }

    comp.trace_local(local, need_drop);
    // #160670: variance comes from the whole local type, also for drops.
    if cx.has_loans && (!comp.touched_use.is_empty() || !comp.touched_drop.is_empty()) {
        polonius::record_live_region_variance(cx.tcx, cx.prog, &mut cx.polonius.live_region_variances, cx.universals, local_ty);
    }
    if !comp.touched_use.is_empty() {
        coalesce_points(&mut comp.touched_use, &mut comp.fast_ranges);
        make_all_regions_live_ranges(cx, GenericArg::Type(local_ty), &comp.fast_ranges);
    }
    if comp.touched_drop.is_empty() { return; }
    let local_span = cx.body.local_decls.source_info(local).span;
    let first_drop = comp.locations.location(comp.drop_locations_buf[0]);
    let drop_span = super::source_info(cx.body, first_drop).span;
    let data = dropck_local(cx.infcx, drop_data, local_ty, local_span);
    // The destructor's own outlives requirements hold at every drop.
    if let Some(constraints) = &data.region_constraint_data {
        for &p in &comp.drop_locations_buf {
            let at = comp.locations.location(p);
            cx.infcx.push_region_constraints(cx.constraints, Locations::Single(at), super::source_info(cx.body, at).span, ConstraintCategory::Boring, constraints);
        }
    }
    report_overflows(cx.overflows, data, drop_span, local_ty);
    // All things in the `outlives` array may be touched by the destructor and must be live here.
    if !data.kinds.is_empty() {
        coalesce_points(&mut comp.touched_drop, &mut comp.fast_ranges);
        for &kind in &data.kinds { make_all_regions_live_ranges(cx, kind, &comp.fast_ranges); }
    }
}

/// Runs dropck for locals whose liveness isn't relevant. This is necessary to eagerly detect
/// unbounded recursion during drop glue computation. These are all the locals which do not
/// potentially reference a region local to this body.
fn dropck_boring_local(cx: &mut LivenessCx<'_>, comp: &mut LivenessComputation<'_>, drop_data: &mut HashMap<TyId, DropckData>,
    local: Local, is_deferred: bool) {
    let local_ty = cx.body.local_decls.ty(local);
    let local_span = cx.body.local_decls.source_info(local).span;
    // Had this been "relevant", `compute_for_local` would have skipped dropck entirely for a
    // local without drop-liveness; drops are cheap to look for.
    if is_deferred && comp.drops(local).is_empty() {
        let tcx = cx.tcx;
        cx.polonius.deferred_liveness.defer_local(tcx, cx.universals, local, local_ty, vec![]);
        return;
    }
    // Dropck runs for *all* boring locals because overflows are reported.
    let data = dropck_local(cx.infcx, drop_data, local_ty, local_span);
    report_overflows(cx.overflows, data, local_span, local_ty);
    if !is_deferred { return; }
    // A deferred local whose dropck returned constraints registers them only where it is
    // drop-live, which requires its liveness now: it is treated as eager.
    if data.region_constraint_data.is_some() {
        compute_for_local(cx, comp, drop_data, local);
        return;
    }
    // Otherwise the local is deferred together with its drop components.
    let drop_regions = drop_regions_of(cx, data);
    let tcx = cx.tcx;
    cx.polonius.deferred_liveness.defer_local(tcx, cx.universals, local, local_ty, drop_regions);
}

fn drop_regions_of(cx: &mut LivenessCx<'_>, data: &DropckData) -> Vec<RegionVid> {
    let mut vids = vec![];
    for &kind in &data.kinds {
        for r in cx.infcx.free_regions_for_liveness(kind) {
            let vid = cx.universals.to_region_vid(&cx.tcx.tys, r);
            if !vids.contains(&vid) { vids.push(vid); }
        }
    }
    vids
}

/// The drop data of `ty`, computed once per type of the body and read in place.
fn dropck_local<'c>(infcx: &mut dyn LivenessOps, cache: &'c mut HashMap<TyId, DropckData>, ty: TyId, span: Span) -> &'c DropckData {
    cache.entry(ty).or_insert_with(|| infcx.dropck_outlives(ty, span))
}

/// `DropckOutlivesResult::report_overflows`.
fn report_overflows(overflows: &mut Vec<DropckOverflow>, data: &DropckData, span: Span, ty: TyId) {
    if let Some(&overflow_ty) = data.overflows.first() {
        let overflow = DropckOverflow { span, ty, overflow_ty };
        if !overflows.contains(&overflow) { overflows.push(overflow); }
    }
}

/// The dense result returned to Polonius also serves as the DFS reference for range emission.
#[cfg(test)]
fn make_all_regions_live(cx: &mut LivenessCx<'_>, value: GenericArg, live_at: &BitSet) {
    for r in cx.infcx.free_regions_for_liveness(value) {
        let vid = cx.universals.to_region_vid(&cx.tcx.tys, r);
        for (lo, hi) in live_at.iter_runs() { cx.constraints.liveness_constraints.add_range(vid, lo, hi); }
    }
}

fn coalesce_points(points: &mut [usize], ranges: &mut Vec<(usize, usize)>) {
    points.sort_unstable();
    ranges.clear();
    for &p in points.iter() {
        if let Some(last) = ranges.last_mut() {
            if last.1 + 1 == p { last.1 = p; continue; }
        }
        ranges.push((p, p));
    }
}

fn make_all_regions_live_ranges(cx: &mut LivenessCx<'_>, value: GenericArg, ranges: &[(usize, usize)]) {
    if ranges.is_empty() { return; }
    for r in cx.infcx.free_regions_for_liveness(value) {
        let vid = cx.universals.to_region_vid(&cx.tcx.tys, r);
        for &(lo, hi) in ranges { cx.constraints.liveness_constraints.add_range(vid, lo, hi); }
    }
}

/// Some variables are "regular live" at a location -- they may be used later. All regions
/// appearing in args, regions and types of an rvalue or a call are live there.
fn record_regular_live_regions(cx: &mut LivenessCx<'_>) {
    struct Regular<'a> { tcx: &'a Tcx, prog: &'a Program, universals: &'a UniversalRegions,
        liveness: &'a mut crate::borrowck::region_infer::values::LivenessValues, polonius: &'a mut PoloniusContext,
        /// Polonius reads the variances (`has_loans`); NLL only the live points.
        record_polonius: bool, map: &'a LocationMap, point: usize }
    impl Visitor for Regular<'_> {
        fn visit_statement(&mut self, projs: &ProjTable, s: &Statement, at: Location) { self.point = self.map.point(at); self.super_statement(projs, s, at); }
        fn visit_terminator(&mut self, projs: &ProjTable, t: &Terminator, at: Location) { self.point = self.map.point(at); self.super_terminator(projs, t, at); }
        fn visit_ty(&mut self, ty: &TyId) { self.record(*ty, V::Co); }
        fn visit_aggregate_kind(&mut self, kind: &AggregateKind) {
            match kind {
                AggregateKind::Adt(_, _, args, _, _) | AggregateKind::Closure(_, args) | AggregateKind::Coroutine(_, args) | AggregateKind::CoroutineClosure(_, args) => {
                    for &arg in args { self.record_arg(arg); }
                }
                AggregateKind::Array(ty) | AggregateKind::RawPtr(ty, _) => self.record(*ty, V::Co),
                AggregateKind::Tuple => {}
            }
        }
        fn visit_const(&mut self, value: &Const, _: Location) {
            match value {
                Const::Val(_, ty) | Const::Ty(ty, _) => self.record(*ty, V::Co),
                Const::Unevaluated { args, .. } => { for &arg in args { self.record_arg(arg); } }
            }
        }
        fn visit_region(&mut self, region: &Region) {
            self.liveness.add_point(region.0 as RegionVid, self.point);
            if self.record_polonius { polonius::record_region_variance(&mut self.polonius.live_region_variances, region.0 as RegionVid, V::Co); }
        }
    }
    impl Regular<'_> {
        fn record_arg(&mut self, arg: GenericArg) {
            match arg {
                GenericArg::Type(ty) => self.record(ty, V::Inv),
                GenericArg::Const(c) => self.record(self.tcx.tys.intern(crate::types::TyKind::Const(c)), V::Inv),
                GenericArg::Lifetime(r) => {
                    if let Some(r) = polonius::region_vid(self.tcx, self.universals, r) {
                        self.liveness.add_point(r, self.point);
                        if self.record_polonius { polonius::record_region_variance(&mut self.polonius.live_region_variances, r, V::Inv); }
                    }
                }
            }
        }
        fn record(&mut self, ty: TyId, variance: V) {
            if !self.tcx.tys.flags(ty).intersects(TypeFlags::HAS_FREE_REGIONS) { return; }
            let (liveness, point) = (&mut *self.liveness, self.point);
            polonius::for_each_region_in(self.tcx, self.universals, ty, &mut |r| { liveness.add_point(r, point); });
            if self.record_polonius { polonius::record_variance(self.tcx, self.prog, &mut self.polonius.live_region_variances, self.universals, ty, variance); }
        }
    }
    let (tcx, prog, universals, locations, body) = (cx.tcx, cx.prog, cx.universals, cx.locations, cx.body);
    let mut regular = Regular { tcx, prog, universals, liveness: &mut cx.constraints.liveness_constraints, polonius: &mut *cx.polonius,
        record_polonius: cx.has_loans, map: locations, point: 0 };
    for (b, block) in body.basic_blocks.iter().enumerate() { regular.visit_basic_block_data(&body.projs, BasicBlock(b as u32), block); }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::borrowck::check::chk1_tests::{def, load};
    use crate::borrowck::infer_ctxt::BorrowckInferCtxt;
    use crate::borrowck::type_check_tests::Fake;
    use crate::borrowck::universal_regions::RegionClassification;
    use crate::mir::transform::fixtures::{assign, block, body, copy, drop_, int, local, stmt};
    use crate::program::DefId;
    use crate::tcx::TypingEnv;
    use crate::types::{RegionKind, TyKind};

    #[test]
    fn liveness_same_block_fast_path_matches_dfs() {
        let tcx = Tcx::new();
        let prog = Program::new(&std::sync::Arc::new(crate::Session::default()));
        let region = tcx.tys.intern_region(RegionKind::ReVar(1));
        let ty = tcx.tys.intern(TyKind::Ref(false, tcx.tys.u8_, region));
        let set = |dst, src| assign(local(dst), Rvalue::Use(copy(src)));
        let start = || stmt(StatementKind::StorageLive(Local(2)));
        let end = || stmt(StatementKind::StorageDead(Local(2)));
        let mut mir = body(DefId(0), BodyKind::Fn, tcx.tys.unit, &[ty], &[ty; 6], vec![
            block(vec![start(), set(2, 1), set(5, 2), set(5, 2), set(2, 2), set(5, 2), end(),
                set(3, 1), set(5, 4), set(4, 1), set(6, 6)], TerminatorKind::SwitchInt {
                    discr: int(tcx.tys.u8_, 0), targets: SwitchTargets { values: vec![0], targets: vec![BasicBlock(0)], otherwise: BasicBlock(1) } }),
            block(vec![start(), set(2, 1), set(5, 2), end(), set(5, 3)], TerminatorKind::Return),
        ]);
        let map = LocationMap::new(&mir);
        let moves = MoveData::gather_moves(&mut mir, &prog, &tcx, TypingEnv::fully_monomorphized(&prog), &|_| true);
        let universals = UniversalRegions::new(0, None, vec![(0, RegionClassification::Global)]);
        let mut comp = LivenessComputation::new(&prog, &tcx, &mir, &map, &moves);
        let mut fake = Fake::new(&tcx, 2);
        assert!(comp.uses[2].defs.len() >= 3);
        for (index, fast, expected) in [
            (2, true, vec![2, 3, 5, 14]),             // independent lifetimes in the two blocks
            (6, true, vec![]),                        // sole use is itself a def
            (7, true, vec![]),                        // no uses
            (4, false, (0..=8).chain(10..=11).collect()), // use before def across the self-loop
            (3, false, (8..=16).collect()),           // reaches a def in another block
        ] {
            let local = Local(index);
            let dense = comp.compute_full(local);
            assert_eq!(dense.use_live.iter().collect::<Vec<_>>(), expected, "DFS for {local:?}");
            let mut reference = MirTypeckRegionConstraints::new(map.num_points());
            let mut cx = LivenessCx { tcx: &tcx, prog: &prog, infcx: &mut fake, body: &mir, moves: &moves,
                universals: &universals, locations: &map, has_loans: false, constraints: &mut reference,
                polonius: &mut Default::default(), overflows: &mut vec![] };
            make_all_regions_live(&mut cx, GenericArg::Type(ty), &dense.use_live);
            let mut actual = MirTypeckRegionConstraints::new(map.num_points());
            cx.constraints = &mut actual;
            if index == 4 {
                comp.stamp = u32::MAX;
                comp.defs_stamp.fill(1);
                comp.use_stamp.fill(1);
                comp.drop_stamp.fill(1);
            }
            let before = comp.stamp;
            compute_for_local(&mut cx, &mut comp, &mut HashMap::default(), local);
            assert_eq!(before == comp.stamp, fast, "DFS selection for {local:?}");
            if index == 4 {
                assert_eq!(comp.stamp, 1);
                assert!(comp.drop_stamp.iter().all(|&s| s == 0));
            }
            assert_eq!(actual.liveness_constraints.point_liveness(1), reference.liveness_constraints.point_liveness(1));
        }
    }

    #[test]
    fn liveness_trivial_drop_skips_maybe_init_but_preserves_e0320_and_polonius() {
        let (prog, tcx, _) = load(r#"
            #![recursion_limit = "2"]
            pub struct Wrap<T>(pub T);
            pub fn drops<'a, T>(_: &'a T, _: Option<&'a T>, _: Wrap<Wrap<Wrap<&'a T>>>) {}
        "#, None);
        let f = def(&prog, "drops");
        let region = tcx.tys.intern_region(RegionKind::ReVar(1));
        let args: Vec<_> = tcx.fn_item_sig(&prog, f).unwrap().params(&tcx.tys).iter()
            .map(|&ty| tcx.tys.instantiate_bound_regions(ty, |_| region)).collect();
        let mut mir = body(f, BodyKind::Fn, tcx.tys.unit, &args, &[], vec![
            block(vec![], drop_(local(1), 1)), block(vec![], drop_(local(2), 2)),
            block(vec![], drop_(local(3), 3)), block(vec![], TerminatorKind::Return),
        ]);
        let moves = MoveData::gather_moves(&mut mir, &prog, &tcx, TypingEnv::fully_monomorphized(&prog), &|_| true);
        let map = LocationMap::new(&mir);
        let mut infcx = BorrowckInferCtxt::new(&tcx, &prog, f, f, &[]);
        let universals = UniversalRegions::new(0, None, vec![(0, RegionClassification::Global)]);
        let mut cx = LivenessCx { tcx: &tcx, prog: &prog, infcx: &mut infcx, body: &mir, moves: &moves,
            universals: &universals, locations: &map, has_loans: false,
            constraints: &mut MirTypeckRegionConstraints::new(map.num_points()), polonius: &mut Default::default(), overflows: &mut vec![] };
        let mut comp = LivenessComputation::new(&prog, &tcx, &mir, &map, &moves);
        let mut cache = HashMap::default();
        for index in [1, 2] {
            let local = Local(index);
            assert_eq!(comp.drops(local), &[index as usize - 1]);
            compute_for_local(&mut cx, &mut comp, &mut cache, local);
            assert!(comp.init_states.is_none() && cache.is_empty(), "trivial drop of {local:?}");
        }
        compute_for_local(&mut cx, &mut comp, &mut cache, Local(3));
        assert!(comp.init_states.is_some());
        assert_eq!(*cx.overflows, [DropckOverflow { span: mir.basic_blocks[2].terminator.as_ref().unwrap().source_info.span,
            ty: args[2], overflow_ty: args[0] }]);
        assert!(cx.polonius.live_region_variances.is_empty());

        cx.has_loans = true;
        compute_for_local(&mut cx, &mut comp, &mut cache, Local(1));
        assert_eq!(comp.drop_locations_buf, [0]);
        assert_eq!(cx.polonius.live_region_variances, [None, Some(polonius::ConstraintDirection::Forward)]);
        assert!(cx.constraints.liveness_constraints.point_liveness(1).is_none());
    }
}

