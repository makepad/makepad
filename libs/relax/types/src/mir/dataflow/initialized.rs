//! rustc_mir_dataflow/src/impls/initialized.rs:21,139,229,315,367,504,600,686 (nightly 8d1a764).
use super::*;
use crate::mir::drop_flag_effects::*;
use crate::mir::move_paths::{Init, InitKind, InitLocation, LookupResult, MoveData};
use crate::tcx::Tcx;
use crate::types::TyKind;
use crate::program::Program;

/// rustc initialized.rs:25. Recognize exactly the MIR discriminant assignment
/// immediately preceding SwitchInt; do not infer enum facts from arbitrary integers.
struct SwitchData { enum_place: Place, variants: Vec<VariantIdx> }
impl SwitchData {
    fn new(prog: &Program, tcx: &Tcx, body: &Body, block: BasicBlock, targets: &SwitchTargets, discr: &Operand) -> Option<Self> {
        let (Operand::Copy(discr) | Operand::Move(discr)) = discr else { return None; };
        let stmt = body.basic_blocks[block.0 as usize].statements.last()?;
        let StatementKind::Assign(lhs, rvalue) = stmt.kind else { return None; };
        let Rvalue::Discriminant(enum_place) = body.arena[rvalue] else { return None; };
        if lhs != *discr { return None; }
        let enum_ty = enum_place.ty(body, tcx).expect("invalid enum place").ty;
        // Relax represents coroutine state in the closure type; it has no ADT variants.
        let TyKind::Adt(def, _, _) = tcx.tys.kind(enum_ty) else {
            assert!(matches!(tcx.tys.kind(enum_ty), TyKind::Closure(..)), "discriminant of non-enum");
            return None;
        };
        let adt = &tcx.adts[def];
        assert!(adt.is_enum());
        let discriminants = adt.discriminants(tcx, prog);
        let mut variants = Vec::new();
        let mut index = 0;
        for &value in &body.arena[targets.values] {
            while discriminants[index].1.val != value { index += 1; }
            variants.push(VariantIdx(index as u32));
        }
        Some(Self { enum_place, variants })
    }
    fn inactive(&self, index: SwitchTargetIndex, otherwise: bool) -> Option<InactiveVariants<'_>> {
        match index {
            SwitchTargetIndex::Normal(i) => Some(InactiveVariants::Active(self.variants[i])),
            SwitchTargetIndex::Otherwise if otherwise => Some(InactiveVariants::Inactives(&self.variants)),
            _ => None,
        }
    }
}

pub struct MaybeInitializedPlaces<'a> {
    prog: &'a Program, tcx: &'a Tcx, body: &'a Body, move_data: &'a MoveData,
    precise_enum_drop_elaboration: bool, exclude_inactive_in_otherwise: bool, skip_unreachable_unwind: bool,
}
impl<'a> MaybeInitializedPlaces<'a> {
    pub fn new(prog: &'a Program, tcx: &'a Tcx, body: &'a Body, move_data: &'a MoveData) -> Self {
        Self { prog, tcx, body, move_data, precise_enum_drop_elaboration: true,
            exclude_inactive_in_otherwise: false, skip_unreachable_unwind: false }
    }
    /// Explicit analysis option replaces rustc's session option (default true).
    pub fn precise_enum_drop_elaboration(mut self, enabled: bool) -> Self { self.precise_enum_drop_elaboration = enabled; self }
    pub fn exclude_inactive_in_otherwise(mut self) -> Self { self.exclude_inactive_in_otherwise = true; self }
    pub fn skipping_unreachable_unwind(mut self) -> Self { self.skip_unreachable_unwind = true; self }
    pub fn is_unwind_dead(&self, place: &Place, state: &BitSet) -> bool {
        let LookupResult::Exact(path) = self.move_data.rev_lookup.find(&self.body.arena.projs, place) else { return false; };
        let mut live = false;
        on_all_children_bits(self.move_data, path, &mut |child| live |= state.contains(child));
        !live
    }
    fn effects(&self, state: &mut BitSet, loc: Location) {
        drop_flag_effects_for_location(self.body, self.move_data, loc, &mut |path, flag| {
            match flag { DropFlagState::Present => { state.insert(path); }, DropFlagState::Absent => { state.remove(path); } }
        });
    }
}
impl Analysis for MaybeInitializedPlaces<'_> {
    fn bottom_is_unreachable(&self) -> bool { true }
    fn bottom_value(&self, _: &Body) -> BitSet { BitSet::new_empty(self.move_data.move_paths.len()) }
    fn initialize_start_block(&self, _: &Body, state: &mut BitSet) {
        drop_flag_effects_for_function_entry(self.body, self.move_data, &mut |path, _| { state.insert(path); });
    }
    fn apply_primary_statement_effect(&self, state: &mut BitSet, stmt: &Statement, loc: Location) {
        self.effects(state, loc);
        if self.precise_enum_drop_elaboration {
            let StatementKind::Assign(_, rvalue) = stmt.kind else { return; };
            if let Rvalue::Ref(_, BorrowKind::Mut { .. }, place) | Rvalue::RawPtr(_, place) = &self.body.arena[rvalue] {
                on_lookup_result_bits(self.move_data, self.move_data.rev_lookup.find(&self.body.arena.projs, place), &mut |path| { state.insert(path); });
            }
        }
    }
    fn apply_primary_terminator_effect(&self, state: &mut BitSet, arena: &MirArena, term: &Terminator, loc: Location) -> TerminatorEdges {
        let mut edges = TerminatorEdges::for_terminator(arena, term);
        if self.skip_unreachable_unwind {
            if let TerminatorKind::Drop(id) = term.kind {
                let DropTerm { place, target, unwind, .. } = arena[id];
                if matches!(unwind, UnwindAction::Cleanup(_)) && self.is_unwind_dead(&place, state) { edges = TerminatorEdges::Single(target); }
            }
        }
        self.effects(state, loc);
        edges
    }
    fn apply_call_return_effect(&self, state: &mut BitSet, _: BasicBlock, places: CallReturnPlaces) {
        let (CallReturnPlaces::Call(place) | CallReturnPlaces::Yield(place)) = places;
        on_lookup_result_bits(self.move_data, self.move_data.rev_lookup.find(&self.body.arena.projs, &place), &mut |path| { state.insert(path); });
    }
    fn has_switch_int_edge_effect(&self, block: BasicBlock, targets: &SwitchTargets, discr: &Operand) -> bool {
        self.precise_enum_drop_elaboration && SwitchData::new(self.prog, self.tcx, self.body, block, targets, discr).is_some()
    }
    fn apply_switch_int_edge_effect(&self, state: &mut BitSet, block: BasicBlock, targets: &SwitchTargets, discr: &Operand, index: SwitchTargetIndex) {
        let data = SwitchData::new(self.prog, self.tcx, self.body, block, targets, discr).unwrap();
        if let Some(inactive) = data.inactive(index, self.exclude_inactive_in_otherwise) {
            on_all_inactive_variants(&self.body.arena.projs, self.move_data, &data.enum_place, inactive, &mut |path| { state.remove(path); });
        }
    }
}

pub struct MaybeUninitializedPlaces<'a> {
    prog: &'a Program, tcx: &'a Tcx, body: &'a Body, move_data: &'a MoveData,
    precise_enum_drop_elaboration: bool, mark_inactive_variants_as_uninit: bool,
    include_inactive_in_otherwise: bool, skip_unreachable_unwind: BitSet,
}
impl<'a> MaybeUninitializedPlaces<'a> {
    pub fn new(prog: &'a Program, tcx: &'a Tcx, body: &'a Body, move_data: &'a MoveData) -> Self {
        Self { prog, tcx, body, move_data, precise_enum_drop_elaboration: true,
            mark_inactive_variants_as_uninit: false, include_inactive_in_otherwise: false,
            skip_unreachable_unwind: BitSet::new_empty(body.basic_blocks.len()) }
    }
    pub fn precise_enum_drop_elaboration(mut self, enabled: bool) -> Self { self.precise_enum_drop_elaboration = enabled; self }
    pub fn mark_inactive_variants_as_uninit(mut self) -> Self { self.mark_inactive_variants_as_uninit = true; self }
    pub fn include_inactive_in_otherwise(mut self) -> Self { self.include_inactive_in_otherwise = true; self }
    pub fn skipping_unreachable_unwind(mut self, blocks: BitSet) -> Self {
        assert_eq!(blocks.domain_size(), self.body.basic_blocks.len());
        self.skip_unreachable_unwind = blocks; self
    }
    fn effects(&self, state: &mut BitSet, loc: Location) {
        drop_flag_effects_for_location(self.body, self.move_data, loc, &mut |path, flag| {
            match flag { DropFlagState::Present => { state.remove(path); }, DropFlagState::Absent => { state.insert(path); } }
        });
    }
}
impl Analysis for MaybeUninitializedPlaces<'_> {
    fn bottom_value(&self, _: &Body) -> BitSet { BitSet::new_empty(self.move_data.move_paths.len()) }
    fn initialize_start_block(&self, _: &Body, state: &mut BitSet) {
        state.insert_all();
        drop_flag_effects_for_function_entry(self.body, self.move_data, &mut |path, _| { state.remove(path); });
    }
    fn apply_primary_statement_effect(&self, state: &mut BitSet, _: &Statement, loc: Location) { self.effects(state, loc); }
    fn apply_primary_terminator_effect(&self, state: &mut BitSet, arena: &MirArena, term: &Terminator, loc: Location) -> TerminatorEdges {
        self.effects(state, loc);
        if self.skip_unreachable_unwind.contains(loc.block.0 as usize) {
            let TerminatorKind::Drop(id) = term.kind else { panic!("dead unwind must be a cleanup Drop"); };
            assert!(matches!(arena[id].unwind, UnwindAction::Cleanup(_)), "dead unwind must be a cleanup Drop");
            TerminatorEdges::Single(arena[id].target)
        } else { TerminatorEdges::for_terminator(arena, term) }
    }
    fn apply_call_return_effect(&self, state: &mut BitSet, _: BasicBlock, places: CallReturnPlaces) {
        let (CallReturnPlaces::Call(place) | CallReturnPlaces::Yield(place)) = places;
        on_lookup_result_bits(self.move_data, self.move_data.rev_lookup.find(&self.body.arena.projs, &place), &mut |path| { state.remove(path); });
    }
    fn has_switch_int_edge_effect(&self, block: BasicBlock, targets: &SwitchTargets, discr: &Operand) -> bool {
        self.precise_enum_drop_elaboration && self.mark_inactive_variants_as_uninit
            && SwitchData::new(self.prog, self.tcx, self.body, block, targets, discr).is_some()
    }
    fn apply_switch_int_edge_effect(&self, state: &mut BitSet, block: BasicBlock, targets: &SwitchTargets, discr: &Operand, index: SwitchTargetIndex) {
        let data = SwitchData::new(self.prog, self.tcx, self.body, block, targets, discr).unwrap();
        if let Some(inactive) = data.inactive(index, self.include_inactive_in_otherwise) {
            on_all_inactive_variants(&self.body.arena.projs, self.move_data, &data.enum_place, inactive, &mut |path| { state.insert(path); });
        }
    }
}

/// rustc initialized.rs:686 (nightly 8d1a764): the domain is the body's locals. Only an init of a
/// whole local sets its bit and StorageDead clears it; moving a value out does not erase its
/// history. The init that reached a point is found on the error path (init_reaches_location).
pub struct EverInitializedPlaces<'a> { body: &'a Body, move_data: &'a MoveData }
impl<'a> EverInitializedPlaces<'a> {
    pub fn new(body: &'a Body, move_data: &'a MoveData) -> Self { Self { body, move_data } }

    /// rustc initialized.rs:600. Whether `init` of `local` may have executed on a path that
    /// reaches `target` with no StorageDead(local) after it.
    pub fn init_reaches_location(body: &Body, local: Local, init: &Init, target: Location) -> bool {
        let init_loc = match init.location {
            InitLocation::Argument(_) => return true,
            InitLocation::Statement(init_loc) => init_loc,
        };
        let start = |block: BasicBlock| Location { block, statement_index: 0 };
        let successors = |data: &BasicBlockData| super::super::transform::simplify::successors(&body.arena, &data.terminator.as_ref().expect("unfinished MIR block").kind);
        let mut queue = Vec::new();
        let init_block_data = &body.basic_blocks[init_loc.block.0 as usize];
        if init_loc.statement_index < init_block_data.statements.len() {
            queue.push(Location { block: init_loc.block, statement_index: init_loc.statement_index + 1 });
        } else if init.kind == InitKind::NonPanicPathOnly {
            let TerminatorEdges::AssignOnReturn { return_, .. } = TerminatorEdges::for_terminator(&body.arena, init_block_data.terminator.as_ref().unwrap()) else {
                panic!("`NonPanicPathOnly` should only be seen on terminators with return edges");
            };
            queue.extend(return_.map(start));
        } else {
            queue.extend(successors(init_block_data).map(start));
        }
        let mut visited = crate::fxhash::HashSet::default();
        'outer: while let Some(loc) = queue.pop() {
            if !visited.insert((loc.block.0, loc.statement_index)) { continue; }
            let block_data = &body.basic_blocks[loc.block.0 as usize];
            for statement_index in loc.statement_index..=block_data.statements.len() {
                if target == (Location { block: loc.block, statement_index }) { return true; }
                if let Some(Statement { kind: StatementKind::StorageDead(dead), .. }) = block_data.statements.get(statement_index) {
                    if *dead == local { continue 'outer; }
                }
            }
            queue.extend(successors(block_data).map(start));
        }
        false
    }

    /// The local an init sets the bit of: only an init of a whole local (rustc `as_local`).
    fn local_of(&self, init: usize) -> Option<usize> {
        let place = &self.move_data.move_paths[self.move_data.inits[init].path].place;
        place.proj.is_empty().then_some(place.local.0 as usize)
    }
}
impl Analysis for EverInitializedPlaces<'_> {
    fn bottom_value(&self, body: &Body) -> BitSet { BitSet::new_empty(body.local_decls.len()) }
    fn initialize_start_block(&self, body: &Body, state: &mut BitSet) {
        for arg in 1..=body.arg_count as usize { state.insert(arg); }
    }
    fn apply_primary_statement_effect(&self, state: &mut BitSet, stmt: &Statement, loc: Location) {
        for &init in &self.move_data.init_loc_map[loc] {
            if let Some(local) = self.local_of(init) { state.insert(local); }
        }
        if let StatementKind::StorageDead(local) = stmt.kind { state.remove(local.0 as usize); }
    }
    fn apply_primary_terminator_effect(&self, state: &mut BitSet, arena: &MirArena, term: &Terminator, loc: Location) -> TerminatorEdges {
        for &init in &self.move_data.init_loc_map[loc] {
            if self.move_data.inits[init].kind == InitKind::NonPanicPathOnly { continue; }
            if let Some(local) = self.local_of(init) { state.insert(local); }
        }
        TerminatorEdges::for_terminator(arena, term)
    }
    fn apply_call_return_effect(&self, state: &mut BitSet, block: BasicBlock, _: CallReturnPlaces) {
        let loc = Location { block, statement_index: self.body.basic_blocks[block.0 as usize].statements.len() };
        for &init in &self.move_data.init_loc_map[loc] {
            if self.move_data.inits[init].kind != InitKind::NonPanicPathOnly { continue; }
            if let Some(local) = self.local_of(init) { state.insert(local); }
        }
    }
}
