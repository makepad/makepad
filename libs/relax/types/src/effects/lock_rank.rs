//! A ranked call acquires its guard on the normal return edge. Keep each rank's
//! possible owners separate so dropping the highest guard reveals the next one.
use crate::fxhash::HashMap;
use crate::mir::dataflow::{self, Analysis, BitSet, CallReturnPlaces, Cfg, TerminatorEdges};
use crate::mir::{BasicBlock, Body, CallTerm, Location, MirArena, Operand, Place, Rvalue, Statement, StatementKind, Terminator, TerminatorKind};
use crate::tcx::Tcx;

/// Maximum rank possibly held immediately before each terminator. None is
/// distinct from rank zero, and every u8 including 255 is a valid acquisition.
pub(super) fn held_ranks(tcx: &Tcx, body: &Body, acquisitions: &HashMap<usize, u8>) -> Vec<Option<u8>> {
    let mut held = vec![None; body.basic_blocks.len()];
    if acquisitions.is_empty() { return held; }
    let cfg = Cfg::new(body);
    let mut ranks: Vec<_> = acquisitions.values().copied().collect();
    ranks.sort_unstable();
    ranks.dedup();
    for rank in ranks {
        let guards = Guards { tcx, body, acquisitions, rank };
        let results = dataflow::iterate_to_fixpoint_with_cfg(body, &cfg, &guards);
        let mut cursor = results.cursor();
        for &block in &cfg.postorder {
            if !results.is_reachable(block) { continue; }
            let i = block.0 as usize;
            cursor.seek_before_primary_effect(Location { block, statement_index: body.basic_blocks[i].statements.len() });
            if cursor.get().iter().next().is_some_and(|bit| bit < body.local_decls.len()) {
                held[i] = Some(rank);
            }
        }
    }
    held
}

struct Guards<'a> {
    tcx: &'a Tcx,
    body: &'a Body,
    acquisitions: &'a HashMap<usize, u8>,
    rank: u8,
}

/// A partial move may leave other guards in the aggregate. Only moving
/// the whole local proves that it no longer owns a guard of this rank.
fn take_guard(state: &mut BitSet, operand: &Operand) -> bool {
    let Operand::Move(place) = operand else { return false };
    let bit = place.local.0 as usize;
    if place.is_local() { state.remove(bit) } else { state.contains(bit) }
}

fn assign_guard(state: &mut BitSet, dest: Place, owns: bool) {
    if owns { state.insert(dest.local.0 as usize); }
    else if dest.is_local() { state.remove(dest.local.0 as usize); }
}

impl Analysis for Guards<'_> {
    fn bottom_is_unreachable(&self) -> bool { true }

    fn bottom_value(&self, body: &Body) -> BitSet {
        // The extra bit carries a moved argument to the return edge, never
        // counted as a guard on the unwind path.
        BitSet::new_empty(body.local_decls.len() + 1)
    }

    fn apply_primary_statement_effect(&self, state: &mut BitSet, stmt: &Statement, _: Location) {
        match &stmt.kind {
            StatementKind::StorageLive(local) | StatementKind::StorageDead(local) => {
                state.remove(local.0 as usize);
            }
            StatementKind::Assign(dest, value) => {
                let mut owns = false;
                match &self.body.arena[*value] {
                    Rvalue::Use(op) | Rvalue::Cast(_, op, _) | Rvalue::Repeat(op, _) => owns = take_guard(state, op),
                    Rvalue::Aggregate(_, ops) => {
                        for op in &self.body.arena[*ops] { owns |= take_guard(state, op); }
                    }
                    _ => {}
                }
                assign_guard(state, *dest, owns);
            }
            _ => {}
        }
    }

    fn apply_primary_terminator_effect(&self, state: &mut BitSet, arena: &MirArena, term: &Terminator, _: Location) -> TerminatorEdges {
        match &term.kind {
            TerminatorKind::FalseEdge { real_target, .. } | TerminatorKind::FalseUnwind { real_target, .. } => {
                return TerminatorEdges::Single(*real_target);
            }
            TerminatorKind::Drop(id) => assign_guard(state, arena[*id].place, false),
            TerminatorKind::Call(id) => {
                let CallTerm { func, args, .. } = &arena[*id];
                let pending = self.body.local_decls.len();
                state.remove(pending);
                let mut moved = take_guard(state, func);
                for arg in &arena[*args] { moved |= take_guard(state, arg); }
                if moved { state.insert(pending); }
            }
            _ => {}
        }
        TerminatorEdges::for_terminator(arena, term)
    }

    fn apply_call_return_effect(&self, state: &mut BitSet, block: BasicBlock, places: CallReturnPlaces) {
        let CallReturnPlaces::Call(dest) = places else { return };
        // A non-unit result may carry the consumed guard (e.g. Result::unwrap).
        // A unit-returning call such as mem::drop consumes the argument.
        let moved = state.remove(self.body.local_decls.len());
        let returned = !dest.is_local() || self.body.local_decls.ty(dest.local) != self.tcx.tys.unit;
        let acquired = self.acquisitions.get(&(block.0 as usize)) == Some(&self.rank);
        assign_guard(state, dest, returned && (acquired || moved));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::transform::fixtures::{assign, block, body, call, cleanup_block, drop_, local, mv, stmt, switch_to, zst};
    use crate::mir::{BodyKind, Local, UnwindAction};
    use crate::program::DefId;

    #[test]
    fn guard_moves_release_and_unwind() {
        let tcx = Tcx::new();
        let (unit, guard) = (tcx.tys.unit, tcx.tys.u8_);
        let acquire = call(zst(unit), vec![], local(1), 1);
        let mut b = body(DefId(0), BodyKind::Fn, unit, &[], &[guard, guard, guard], vec![
            block(vec![], acquire),
            block(vec![assign(local(2), Rvalue::Use(mv(1))), stmt(StatementKind::StorageDead(Local(1)))],
                call(zst(unit), vec![], local(3), 2)),
            block(vec![], drop_(local(3), 3)),
            block(vec![], call(zst(unit), vec![mv(2)], local(1), 4)),
            block(vec![], call(zst(unit), vec![mv(1)], local(0), 5)),
            block(vec![], TerminatorKind::Return),
            cleanup_block(vec![], TerminatorKind::UnwindResume),
        ]);
        let TerminatorKind::Call(acquire) = acquire else { panic!() };
        b.arena[acquire].unwind = UnwindAction::Cleanup(BasicBlock(6));
        let ranks = [(0, 0), (1, 255)].into_iter().collect();
        assert_eq!(held_ranks(&tcx, &b, &ranks), [None, Some(0), Some(255), Some(0), Some(0), None, None]);
    }

    #[test]
    fn guard_can_reach_an_earlier_call_on_a_back_edge() {
        let tcx = Tcx::new();
        let unit = tcx.tys.unit;
        let b = body(DefId(0), BodyKind::Fn, unit, &[], &[tcx.tys.u8_], vec![
            block(vec![], TerminatorKind::Goto { target: BasicBlock(1) }),
            block(vec![], switch_to(zst(unit), [0], [BasicBlock(2)], BasicBlock(3))),
            block(vec![], call(zst(unit), vec![], local(1), 1)),
            block(vec![stmt(StatementKind::StorageDead(Local(1)))], TerminatorKind::Return),
        ]);
        let ranks = [(2, 7)].into_iter().collect();
        assert_eq!(held_ranks(&tcx, &b, &ranks), [None, Some(7), Some(7), None]);
    }
}
