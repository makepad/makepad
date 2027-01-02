//! Body drop elaboration: rustc_mir_transform/src/elaborate_drops.rs:48,99,
//! 169,276,295,346,433,445,473,489. Queries fail before the patch is applied.
use super::{DropError, DropProvider};
use super::elaborate_drop::*;
use super::patch::MirPatch;
use crate::mir::*;
use crate::mir::dataflow::*;
use crate::mir::drop_flag_effects::*;
use crate::mir::move_paths::{LookupResult, MoveData};
use std::cell::RefCell;
use crate::mir::visit::Visitor;

struct BodyElaborator<'a> {
    data: &'a MoveData,
    inits: BitRow<'a>,
    uninits: BitRow<'a>,
    flags: &'a [Option<Local>],
    bool_ty: TyId,
}
impl DropElaborator for BodyElaborator<'_> {
    fn drop_style(&self, path: usize, mode: DropFlagMode) -> DropStyle {
        let mut init = false; let mut uninit = false; let mut count = 0;
        let mut visit = |p| { init |= self.inits.contains(p); uninit |= self.uninits.contains(p); count += 1; };
        match mode { DropFlagMode::Shallow => visit(path), DropFlagMode::Deep => on_all_children_bits(self.data, path, &mut visit) }
        match (init, uninit, count > 1) {
            (false, _, _) => DropStyle::Dead,
            (true, false, _) => DropStyle::Static,
            (true, true, false) => DropStyle::Conditional,
            (true, true, true) => DropStyle::Open,
        }
    }
    fn drop_flag(&self, path: usize) -> Option<Local> { self.flags[path] }
    fn clear_drop_flag(&self, patch: &mut MirPatch, arena: &mut MirArena, loc: Location, path: usize, mode: DropFlagMode) {
        let mut clear = |p| set_flag(patch, arena, self.flags, self.bool_ty, loc, p, DropFlagState::Absent);
        match mode { DropFlagMode::Shallow => clear(path), DropFlagMode::Deep => on_all_children_bits(self.data, path, &mut clear) }
    }
    fn subpath(&self, projs: &ProjTable, path: usize, projection: &PlaceElem) -> Option<usize> {
        move_path_children_matching(projs, self.data, path, &mut |elem| match (elem, projection) {
            (PlaceElem::Field(a, _), PlaceElem::Field(b, _)) => a == b,
            (PlaceElem::Downcast(_, a), PlaceElem::Downcast(_, b)) => a == b,
            (PlaceElem::Deref, PlaceElem::Deref) => true,
            (PlaceElem::ConstantIndex { offset: a, min_length: al, from_end: false },
             PlaceElem::ConstantIndex { offset: b, min_length: bl, from_end: false }) => { assert_eq!(al, bl); a == b }
            _ => false,
        })
    }
}
fn set_flag(patch: &mut MirPatch, arena: &mut MirArena, flags: &[Option<Local>], bool_ty: TyId, loc: Location, path: usize, state: DropFlagState) {
    if let Some(flag) = flags[path] {
        let value = integer(arena, bool_ty, state.value() as u128, 1, Span::default());
        patch.assign(arena, loc, Place::local(flag), Rvalue::Use(value));
    }
}
fn term_loc(body: &Body, bb: BasicBlock) -> Location {
    Location { block: bb, statement_index: body.basic_blocks[bb.0 as usize].statements.len() }
}

/// The input must have completed analysis cleanup (no borrowck-only operations).
/// Built bodies with no such operations are useful for hand-built MIR clients.
/// Remaining Drops mean calls to type glue, including virtual glue for dyn.
pub fn elaborate_drops(body: &mut Body, provider: &dyn DropProvider) -> Result<(), DropError> {
    if matches!(body.phase, MirPhase::Runtime(_)) { return Err(DropError::InvalidMir("drops already elaborated")); }
    if body.coroutine.is_some() { return Err(DropError::Unsupported("coroutine drop")); }
    if !validate::validate(body, provider.tcx()).is_empty() { return Err(DropError::InvalidMir("invalid input body")); }
    let (mut drops, mut unwinding_calls) = (0, false);
    for block in &body.basic_blocks {
        for stmt in &block.statements {
            if match stmt.kind {
                StatementKind::FakeRead(..) | StatementKind::AscribeUserType(..) => true,
                StatementKind::Assign(_, rvalue) => matches!(body.arena[rvalue], Rvalue::Ref(_, BorrowKind::Fake(_), _)),
                _ => false,
            } {
                return Err(DropError::InvalidMir("analysis cleanup required before drop elaboration"));
            }
        }
        match block.terminator.as_ref().unwrap().kind {
            TerminatorKind::FalseEdge { .. } | TerminatorKind::FalseUnwind { .. } | TerminatorKind::Yield(_) | TerminatorKind::CoroutineDrop | TerminatorKind::InlineAsm(_) =>
                return Err(DropError::Unsupported("analysis-only or unsupported terminator")),
            TerminatorKind::Drop(_) => drops += 1,
            TerminatorKind::Call(call) => unwinding_calls |= matches!(body.arena[call], CallTerm { target: Some(_), unwind: UnwindAction::Cleanup(_), .. }),
            _ => (),
        }
    }
    // Only drops and the return edges of unwinding calls are ever patched.
    if drops > 0 || unwinding_calls {
        let mut patch = MirPatch::new(body);
        let flags = if drops > 0 { expand_drops(body, provider, &mut patch, drops)? } else { None };
        if unwinding_calls { split_call_edges(body, &mut patch, flags.as_ref(), provider.tcx().tys.bool_); }
        if let Some(flags) = &flags { update_flags(body, &mut patch, flags, provider.tcx().tys.bool_); }
        patch.apply(body);
    }
    body.phase = MirPhase::Runtime(RuntimePhase::Initial);
    Ok(())
}

/// The drop flags of a body that needs any, by move path.
struct DropFlags { data: MoveData, flags: Vec<Option<Local>> }

/// Replaces each of the body's `drops` drop terminators by what its place's initialization calls for.
fn expand_drops(body: &mut Body, provider: &dyn DropProvider, patch: &mut MirPatch, drops: usize) -> Result<Option<DropFlags>, DropError> {
    // M4a2's type filter is infallible. Capture an error solely to abort the
    // whole gather; no partial result or assumed query answer escapes.
    let error = RefCell::new(None);
    let data = MoveData::gather_moves(body, provider.program(), provider.tcx(), provider.typing_env(), &|ty| {
        match provider.needs_drop(ty) {
            Ok(value) => value,
            Err(e) => { *error.borrow_mut() = Some(e); false }
        }
    });
    if let Some(e) = error.into_inner() { return Err(e); }
    let init = MaybeInitializedPlaces::new(provider.program(), provider.tcx(), body, &data).exclude_inactive_in_otherwise().skipping_unreachable_unwind();
    let initial = iterate_to_fixpoint(body, &init);
    let mut cursor = initial.cursor();
    let mut dead_unwinds = BitSet::new_empty(body.basic_blocks.len());
    for (i, block) in body.basic_blocks.iter().enumerate() {
        let bb = BasicBlock(i as u32);
        if !initial.is_reachable(bb) { continue; }
        let TerminatorKind::Drop(id) = block.terminator.as_ref().unwrap().kind else { continue; };
        if let DropTerm { place, unwind: UnwindAction::Cleanup(_), .. } = body.arena[id] {
            cursor.seek_before_primary_effect(term_loc(body, bb));
            if init.is_unwind_dead(&place, cursor.get()) { dead_unwinds.insert(i); }
        }
    }
    let inits = initial;
    let uninit = MaybeUninitializedPlaces::new(provider.program(), provider.tcx(), body, &data)
        .include_inactive_in_otherwise().mark_inactive_variants_as_uninit().skipping_unreachable_unwind(dead_unwinds);
    let uninits = iterate_to_fixpoint(body, &uninit);
    let mut ic = inits.cursor(); let mut uc = uninits.cursor();
    let bool_ty = provider.tcx().tys.bool_;
    let mut flags = vec![None; data.move_paths.len()];
    // Elaboration adds nodes to the body, so it runs on a copy of the state at each reachable drop.
    let mut reachable = Vec::with_capacity(drops);
    let (mut init_rows, mut uninit_rows) = (BitMatrix::new(drops, flags.len()), BitMatrix::new(drops, flags.len()));
    for (i, block) in body.basic_blocks.iter().enumerate() {
        let bb = BasicBlock(i as u32);
        let term = block.terminator.as_ref().unwrap();
        let TerminatorKind::Drop(id) = term.kind else { continue; };
        if !inits.is_reachable(bb) {
            patch.terminator(bb, TerminatorKind::Goto { target: body.arena[id].target }); continue;
        }
        let place = &body.arena[id].place;
        ic.seek_before_primary_effect(term_loc(body, bb)); uc.seek_before_primary_effect(term_loc(body, bb));
        let lookup = data.rev_lookup.find(&body.arena.projs, place);
        match lookup {
            LookupResult::Exact(path) => on_all_children_bits(&data, path, &mut |p| {
                if ic.get().contains(p) && uc.get().contains(p) && flags[p].is_none() { flags[p] = Some(patch.temp(bool_ty, term.source_info)); }
            }),
            LookupResult::Parent(Some(parent)) if !body.local_decls.is_deref_temp(place.local) => {
                if uc.get().contains(parent) { return Err(DropError::InvalidMir("drop of uninitialized untracked place")); }
            }
            _ => (),
        }
        init_rows.copy_row_from(reachable.len(), ic.get());
        uninit_rows.copy_row_from(reachable.len(), uc.get());
        reachable.push((bb, id, lookup));
    }
    for (row, &(bb, id, lookup)) in reachable.iter().enumerate() {
        let is_cleanup = body.basic_blocks[bb.0 as usize].is_cleanup;
        let source = body.basic_blocks[bb.0 as usize].terminator.as_ref().unwrap().source_info;
        let DropTerm { place, target, unwind, replace } = body.arena[id];
        let ty = place.ty(body, provider.tcx()).ok_or(DropError::InvalidMir("invalid drop place"))?.ty;
        if !provider.needs_drop(ty)? {
            patch.terminator(bb, TerminatorKind::Goto { target }); continue;
        }
        match lookup {
            LookupResult::Exact(path) => {
                let unwind = if is_cleanup { Unwind::InCleanup } else { Unwind::To(patch.exit(unwind, source)) };
                let policy = BodyElaborator { data: &data, inits: init_rows.row(row), uninits: uninit_rows.row(row), flags: &flags, bool_ty };
                let mut cx = DropCtxt { decls: &body.local_decls, arena: &mut body.arena, provider, elaborator: &policy, patch: &mut *patch };
                cx.elaborate(&DropSite { place, path, succ: target, unwind, source }, bb)?;
            }
            LookupResult::Parent(Some(_)) => {
                if !replace || is_cleanup { return Err(DropError::InvalidMir("untracked drop must be a replacement")); }
                // Borrow checking guarantees the old pointee is initialized.
            }
            LookupResult::Parent(None) => (),
        }
    }
    if flags.iter().all(Option::is_none) { return Ok(None); }
    let entry = Location { block: BasicBlock(0), statement_index: 0 };
    for flag in flags.iter().flatten() {
        let zero = integer(&mut body.arena, bool_ty, 0, 1, Span::default());
        patch.assign(&mut body.arena, entry, Place::local(*flag), Rvalue::Use(zero));
    }
    Ok(Some(DropFlags { data, flags }))
}

/// CriticalCallEdges (rustc add_call_guards.rs:31): return effects must
/// belong to the call's edge, not another predecessor of its successor.
/// These identity blocks can be queued after analysis in the same patch.
fn split_call_edges(body: &mut Body, patch: &mut MirPatch, flags: Option<&DropFlags>, bool_ty: TyId) {
    let mut preds = Predecessors(vec![0; body.basic_blocks.len()]);
    for (i, block) in body.basic_blocks.iter().enumerate() {
        preds.visit_terminator(&body.arena, block.terminator.as_ref().unwrap(), term_loc(body, BasicBlock(i as u32)));
    }
    for block in &body.basic_blocks {
        let term = block.terminator.as_ref().unwrap();
        let TerminatorKind::Call(call) = term.kind else { continue; };
        if let CallTerm { destination, target: Some(mut target), unwind: UnwindAction::Cleanup(_), .. } = body.arena[call] {
            if preds.0[target.0 as usize] > 1 {
                target = patch.block(term.source_info, block.is_cleanup, Vec::new(), TerminatorKind::Goto { target });
                patch.call_target(call, target);
            }
            let Some(DropFlags { data, flags }) = flags else { continue; };
            let loc = Location { block: target, statement_index: 0 };
            let assigned = data.rev_lookup.find(&body.arena.projs, &destination);
            on_lookup_result_bits(data, assigned, &mut |p| set_flag(patch, &mut body.arena, flags, bool_ty, loc, p, DropFlagState::Present));
        }
    }
}

/// Sets the flags where the body itself initializes or moves their paths.
fn update_flags(body: &mut Body, patch: &mut MirPatch, DropFlags { data, flags }: &DropFlags, bool_ty: TyId) {
    let mut effects = Vec::new();
    let entry = Location { block: BasicBlock(0), statement_index: 0 };
    drop_flag_effects_for_function_entry(body, data, &mut |p, state| if flags[p].is_some() { effects.push((p, state)); });
    for (p, state) in effects.drain(..) { set_flag(patch, &mut body.arena, flags, bool_ty, entry, p, state); }
    for i in 0..body.basic_blocks.len() {
        let bb = BasicBlock(i as u32);
        let end = term_loc(body, bb);
        let kind = body.basic_blocks[i].terminator.as_ref().unwrap().kind;
        for statement_index in 0..=end.statement_index {
            if statement_index == end.statement_index && matches!(kind, TerminatorKind::Drop(_)) { continue; }
            let loc = Location { block: bb, statement_index };
            drop_flag_effects_for_location(body, data, loc, &mut |p, state| if flags[p].is_some() { effects.push((p, state)); });
            for (p, state) in effects.drain(..) { set_flag(patch, &mut body.arena, flags, bool_ty, loc, p, state); }
        }
        let TerminatorKind::Call(call) = kind else { continue; };
        if let CallTerm { destination, target: Some(_), unwind, .. } = body.arena[call] {
            if !matches!(unwind, UnwindAction::Cleanup(_)) {
                let assigned = data.rev_lookup.find(&body.arena.projs, &destination);
                on_lookup_result_bits(data, assigned, &mut |p| set_flag(patch, &mut body.arena, flags, bool_ty, end, p, DropFlagState::Present));
            }
        }
    }
}

struct Predecessors(Vec<usize>);
impl Visitor for Predecessors {
    fn visit_target(&mut self, target: &BasicBlock, _: bool, _: Location) { self.0[target.0 as usize] += 1; }
}
