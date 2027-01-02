// ported from N:rustc_borrowck/src/borrow_set.rs @8d1a764
// STOP: M0 lacks Rvalue::Reborrow and PlaceElem::PhantomDeref; gather_reborrows
// and the multi-borrow insertion path wait for arch's MIR representation.
use super::place_ext::ignore_borrow;
use crate::mir::dataflow::BitSet;
use crate::mir::move_paths::MoveData;
use crate::mir::visit::{MutatingUseContext, NonUseContext, PlaceContext, Visitor};
use crate::mir::*;
use crate::tcx::Tcx;

pub type BorrowIndex = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TwoPhaseActivation {
    NotTwoPhase,
    NotActivated,
    ActivatedAt(Location),
}

#[derive(Clone, Debug)]
pub struct BorrowData {
    pub reserve_location: Location,
    pub activation_location: TwoPhaseActivation,
    pub kind: BorrowKind,
    pub region: Region,
    pub borrowed_place: Place,
    pub assigned_place: Place,
}

pub enum LocalsStateAtExit {
    AllAreInvalidated,
    SomeAreInvalidated { has_storage_dead_or_moved: BitSet },
}

impl LocalsStateAtExit {
    fn build(invalidated: bool, body: &Body, move_data: &MoveData) -> Self {
        if invalidated {
            return Self::AllAreInvalidated;
        }
        struct HasStorageDead(BitSet);
        impl Visitor for HasStorageDead {
            fn visit_local(&mut self, local: &Local, ctx: PlaceContext, _: Location) {
                if ctx == PlaceContext::NonUse(NonUseContext::StorageDead) {
                    self.0.insert(local.0 as usize);
                }
            }
        }
        let mut visitor = HasStorageDead(BitSet::new_empty(body.local_decls.len()));
        // Relax's visit_body also descends into promoted bodies, which have separate locals.
        for (i, block) in body.basic_blocks.iter().enumerate() {
            visitor.visit_basic_block_data(&body.arena, BasicBlock(i as u32), block);
        }
        for moved in &move_data.moves {
            visitor.0.insert(move_data.base_local(moved.path).0 as usize);
        }
        Self::SomeAreInvalidated { has_storage_dead_or_moved: visitor.0 }
    }
}

/// The order of locations: block, then statement. Sorted keys are found by binary search.
fn location_key(at: &Location) -> u64 {
    (u64::from(at.block.0) << 32) | u64::from(u32::try_from(at.statement_index).expect("MIR statement index exceeds u32"))
}

/// The loan lookups are flat sorted arrays, without a hash map or a vector per key: each array is
/// built once after the borrows are gathered, and a lookup is a binary search (by location) or a
/// direct row (by local). An empty set allocates none of them.
pub struct BorrowSet {
    borrows: Vec<BorrowData>,
    /// The reservation sites in location order and the loan of each: a reservation statement
    /// creates one loan.
    reserve_keys: Vec<u64>,
    reserve_borrows: Vec<BorrowIndex>,
    /// The activation sites in location order, a site once per loan it activates (a call can
    /// activate several), the loans of one site in gathering order.
    activation_keys: Vec<u64>,
    activation_borrows: Vec<BorrowIndex>,
    /// The loans of local `l`, in index order, are `local_borrows[local_starts[l]..local_starts[l + 1]]`.
    local_starts: Vec<u32>,
    local_borrows: Vec<BorrowIndex>,
    locals_state_at_exit: LocalsStateAtExit,
}

impl BorrowSet {
    pub fn build(tcx: &Tcx, body: &Body, locals_are_invalidated_at_exit: bool, move_data: &MoveData) -> Self {
        let mut visitor = GatherBorrows {
            tcx,
            body,
            pending_activations: Vec::new(),
            activations: Vec::new(),
            worklist: vec![BasicBlock(0)],
            set: Self {
                borrows: Vec::new(),
                reserve_keys: Vec::new(),
                reserve_borrows: Vec::new(),
                activation_keys: Vec::new(),
                activation_borrows: Vec::new(),
                local_starts: Vec::new(),
                local_borrows: Vec::new(),
                locals_state_at_exit: LocalsStateAtExit::build(locals_are_invalidated_at_exit, body, move_data),
            },
        };
        // Inline rustc mir/traversal.rs preorder; successor enumeration uses M0's visitor.
        let mut visited = BitSet::new_empty(body.basic_blocks.len());
        while let Some(block) = visitor.worklist.pop() {
            if visited.insert(block.0 as usize) {
                visitor.visit_basic_block_data(&body.arena, block, &body.basic_blocks[block.0 as usize]);
            }
        }
        let GatherBorrows { mut set, mut activations, .. } = visitor;
        set.build_lookups(body.local_decls.len(), &mut activations);
        set
    }
    /// The lookups, from the gathered borrows and the activations in gathering order.
    /// O(borrows log borrows + locals) when there is a borrow; nothing otherwise.
    fn build_lookups(&mut self, num_locals: usize, activations: &mut [(u64, BorrowIndex)]) {
        if self.borrows.is_empty() { return; }
        let mut reserves: Vec<(u64, BorrowIndex)> = self.borrows.iter().enumerate().map(|(i, b)| (location_key(&b.reserve_location), i)).collect();
        reserves.sort_unstable();
        assert!(reserves.windows(2).all(|w| w[0].0 != w[1].0), "multiple borrows reserved at the same MIR location");
        (self.reserve_keys, self.reserve_borrows) = reserves.into_iter().unzip();
        // Stable: the loans of one site keep their gathering order.
        activations.sort_by_key(|&(key, _)| key);
        (self.activation_keys, self.activation_borrows) = activations.iter().copied().unzip();
        let mut starts = vec![0u32; num_locals + 1];
        for b in &self.borrows { starts[b.borrowed_place.local.0 as usize + 1] += 1; }
        for i in 0..num_locals { starts[i + 1] += starts[i]; }
        let mut local_borrows = vec![0; self.borrows.len()];
        // `starts[l]` is the fill cursor of `l`: it ends at the start of `l + 1`.
        for (i, b) in self.borrows.iter().enumerate() {
            let l = b.borrowed_place.local.0 as usize;
            local_borrows[starts[l] as usize] = i;
            starts[l] += 1;
        }
        starts.copy_within(0..num_locals, 1);
        starts[0] = 0;
        (self.local_starts, self.local_borrows) = (starts, local_borrows);
    }
    pub fn iter(&self) -> impl Iterator<Item = &BorrowData> {
        self.borrows.iter()
    }
    pub fn iter_enumerated(&self) -> impl Iterator<Item = (BorrowIndex, &BorrowData)> {
        self.borrows.iter().enumerate()
    }
    pub fn len(&self) -> usize {
        self.borrows.len()
    }
    pub fn is_empty(&self) -> bool {
        self.borrows.is_empty()
    }
    pub fn locals_state_at_exit(&self) -> &LocalsStateAtExit {
        &self.locals_state_at_exit
    }
    pub fn activations_at_location(&self, loc: &Location) -> &[BorrowIndex] {
        if self.activation_keys.is_empty() { return &[]; }
        let key = location_key(loc);
        let start = self.activation_keys.partition_point(|&k| k < key);
        let end = start + self.activation_keys[start..].partition_point(|&k| k == key);
        &self.activation_borrows[start..end]
    }
    pub fn borrows_at_location(&self, loc: &Location) -> Option<&[BorrowIndex]> {
        let i = self.reserve_keys.binary_search(&location_key(loc)).ok()?;
        Some(std::slice::from_ref(&self.reserve_borrows[i]))
    }
    pub fn borrows_on_local(&self, local: Local) -> Option<&[BorrowIndex]> {
        let l = local.0 as usize;
        let (&start, &end) = (self.local_starts.get(l)?, self.local_starts.get(l + 1)?);
        (start != end).then(|| &self.local_borrows[start as usize..end as usize])
    }
}
impl std::ops::Index<BorrowIndex> for BorrowSet {
    type Output = BorrowData;
    fn index(&self, index: BorrowIndex) -> &BorrowData {
        &self.borrows[index]
    }
}

struct GatherBorrows<'a> {
    tcx: &'a Tcx,
    body: &'a Body,
    set: BorrowSet,
    /// The pending two-phase loan of each local (`NO_LOAN`: none); sized at the first two-phase borrow.
    pending_activations: Vec<u32>,
    /// (location key, loan) per activation, in gathering order.
    activations: Vec<(u64, BorrowIndex)>,
    worklist: Vec<BasicBlock>,
}
const NO_LOAN: u32 = u32::MAX;
impl Visitor for GatherBorrows<'_> {
    fn visit_statement(&mut self, arena: &MirArena, statement: &Statement, location: Location) {
        if let Some((assigned_place, Rvalue::Ref(region, kind, borrowed_place))) = statement.kind.as_assign(arena) {
            if ignore_borrow(borrowed_place, self.tcx, self.body, &self.set.locals_state_at_exit) {
                return;
            }
            assert_ne!(*region, Region::ERASED, "borrow regions must be renumbered before gathering");
            let two_phase = *kind == BorrowKind::Mut { kind: MutBorrowKind::TwoPhaseBorrow };
            let idx = self.set.borrows.len();
            self.set.borrows.push(BorrowData {
                reserve_location: location,
                activation_location: if two_phase { TwoPhaseActivation::NotActivated } else { TwoPhaseActivation::NotTwoPhase },
                kind: *kind,
                region: *region,
                borrowed_place: *borrowed_place,
                assigned_place: *assigned_place,
            });
            if two_phase {
                assert!(assigned_place.proj.is_empty(), "two-phase borrow must assign to a local");
                if self.pending_activations.is_empty() { self.pending_activations = vec![NO_LOAN; self.body.local_decls.len()]; }
                let slot = &mut self.pending_activations[assigned_place.local.0 as usize];
                assert!(*slot == NO_LOAN, "multiple two-phase borrows for temporary");
                *slot = u32::try_from(idx).expect("loan count exceeds u32");
            }
        }
        self.super_statement(arena, statement, location);
    }
    fn visit_local(&mut self, temp: &Local, context: PlaceContext, location: Location) {
        if !context.is_use() {
            return;
        }
        let Some(&index) = self.pending_activations.get(temp.0 as usize) else {
            return;
        };
        if index == NO_LOAN { return; }
        let index = index as BorrowIndex;
        let data = &mut self.set.borrows[index];
        if data.reserve_location == location && context == PlaceContext::MutatingUse(MutatingUseContext::Store) {
            return;
        }
        assert_eq!(data.activation_location, TwoPhaseActivation::NotActivated, "multiple uses of two-phase temporary");
        self.activations.push((location_key(&location), index));
        data.activation_location = TwoPhaseActivation::ActivatedAt(location);
    }
    fn visit_target(&mut self, target: &BasicBlock, _: bool, _: Location) {
        self.worklist.push(*target);
    }
    fn visit_terminator(&mut self, arena: &MirArena, term: &Terminator, location: Location) {
        assert!(!matches!(term.kind, TerminatorKind::InlineAsm(_)), "M0 has no inline-asm operands");
        self.super_terminator(arena, term, location);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fxhash::HashMap;
    use crate::mir::transform::fixtures::{assign, block, body, call, local, mv, zst, Fx};
    use crate::types::TyKind;

    // Gathering runs in preorder (bb0, bb2, bb1), so loan indices are not in location order: the
    // sorted reservation lookup must still find each one. Local 1 has three loans, local 2 one, the
    // rest none; the call activates two two-phase loans at one location.
    #[test]
    fn borrow_set_csr_matches_map() {
        let fx = Fx::new("fn take(_: &mut u8, _: &mut u8) {}");
        let byte = fx.u8();
        let pair = fx.tcx.tys.intern(TyKind::Tuple(fx.tcx.tys.mk_list(&[byte, byte])));
        let (shared, unique) = (fx.ref_ty(false, byte), fx.ref_ty(true, byte));
        let mut projs = ProjTable::new();
        let mut field = |f| projs.place_from_slice(Local(1), &[PlaceElem::Field(FieldIdx(f), byte)]);
        let take = |dest, r, kind, place| assign(local(dest), Rvalue::Ref(Region(r), kind, place));
        let two_phase = BorrowKind::Mut { kind: MutBorrowKind::TwoPhaseBorrow };
        let mut b = body(fx.def("nf"), BodyKind::Fn, fx.tcx.tys.unit, &[pair, byte], &[unique, shared, shared, unique], vec![
            block(vec![take(4, 7, BorrowKind::Shared, field(0)), take(3, 8, two_phase, field(1))], TerminatorKind::Goto { target: BasicBlock(2) }),
            block(vec![take(5, 10, BorrowKind::Shared, local(1))], TerminatorKind::Return),
            block(vec![take(6, 9, two_phase, local(2))], call(zst(fx.fn_ty("take")), vec![mv(3), mv(6)], local(0), 1)),
        ]);
        b.arena.projs = projs;
        let moves = MoveData::gather_moves(&mut b, &fx.prog, &fx.tcx, fx.env, &|_| true);
        let set = BorrowSet::build(&fx.tcx, &b, true, &moves);
        let at = |block, statement_index| Location { block: BasicBlock(block), statement_index };
        assert_eq!(set.iter().map(|d| d.reserve_location).collect::<Vec<_>>(), [at(0, 0), at(0, 1), at(2, 0), at(1, 0)], "gathered in preorder");
        // The maps the flat lookups replaced, rebuilt from the loans themselves.
        // `Location` has no `Hash`: the maps key it by (block, statement).
        let key = |l: Location| (l.block.0, l.statement_index);
        let (mut reserve, mut activation, mut by_local): (HashMap<_, usize>, HashMap<_, Vec<usize>>, HashMap<u32, Vec<usize>>) = Default::default();
        for (i, d) in set.iter_enumerated() {
            assert!(reserve.insert(key(d.reserve_location), i).is_none());
            if let TwoPhaseActivation::ActivatedAt(l) = d.activation_location { activation.entry(key(l)).or_default().push(i); }
            by_local.entry(d.borrowed_place.local.0).or_default().push(i);
        }
        for (block, data) in b.basic_blocks.iter().enumerate() {
            for statement_index in 0..=data.statements.len() + 1 {
                let l = at(block as u32, statement_index);
                assert_eq!(set.borrows_at_location(&l), reserve.get(&key(l)).map(std::slice::from_ref), "reservations at {l:?}");
                assert_eq!(set.activations_at_location(&l), activation.get(&key(l)).map_or(&[][..], Vec::as_slice), "activations at {l:?}");
            }
        }
        for local in (0..b.local_decls.len() as u32 + 2).map(Local) {
            assert_eq!(set.borrows_on_local(local), by_local.get(&local.0).map(Vec::as_slice), "loans on {local:?}");
        }
        assert_eq!(set.borrows_on_local(Local(1)), Some(&[0, 1, 3][..]));
        assert_eq!(set.borrows_on_local(Local(2)), Some(&[2][..]));
        assert_eq!(set.activations_at_location(&at(2, 1)), &[1, 2], "one call activates both two-phase loans");
    }
}
