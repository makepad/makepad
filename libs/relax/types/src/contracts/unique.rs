//! Structs behind a `&mut` local. While the borrow is live nobody else reaches the struct, so its
//! fields can be followed like a local's, up to a reborrow: what a call or another reference may
//! write is forgotten when that reference is made and again at each use of it. The borrow checker
//! rules out a read in between, but for a two-phase borrow, whose one use comes after such reads.
use crate::fxhash::{HashMap, HashSet};
use crate::mir::visit::{MutatingUseContext as Write, NonMutatingUseContext as Read, PlaceContext, Visitor};
use crate::mir::{BasicBlock, BasicBlockData, Body, BorrowKind, Local, Location, MirArena, Place, PlaceElem, ProjTable, RawPtrKind, Rvalue, StatementKind};

#[derive(Default)]
pub(super) struct Unique {
    /// The `&mut` locals whose struct is followed.
    pub(super) roots: HashSet<Local>,
    /// What each reference made from a root may write.
    loans: HashMap<Local, Vec<Place>>,
    /// Loans with one use: nothing is written before it.
    once: HashSet<Local>,
    /// Where a loan is used, or a root handed on; `true`: the reference itself, not a place behind it.
    uses: HashMap<(u32, usize), Vec<(Local, bool)>>,
}

impl Unique {
    /// `candidates` are the locals of type `&mut struct` that are never borrowed themselves.
    pub(super) fn new(body: &Body, mut candidates: HashSet<Local>) -> Self {
        if candidates.is_empty() { return Self::default(); }
        let through = |p: &Place| matches!(p.elems(&body.arena.projs).first(), Some(PlaceElem::Deref));
        let assigns = || body.basic_blocks.iter().flat_map(|b| &b.statements).filter_map(|s| match &s.kind {
            StatementKind::Assign(p, rv) => Some((p, &body.arena[*rv])),
            _ => None,
        });
        let mut loans: HashMap<Local, Vec<Place>> = HashMap::default();
        for (dst, rv) in assigns() {
            if let Rvalue::Ref(_, BorrowKind::Mut { .. }, p) = rv {
                if through(p) && candidates.contains(&p.local) { loans.entry(dst.local).or_default().push(*p); }
            }
        }
        // a raw pointer can write at any time, whichever reborrow it was made from
        let mut raw: Vec<Local> = assigns().filter_map(|(_, rv)| match rv {
            Rvalue::RawPtr(RawPtrKind::Mut | RawPtrKind::Const, p) if through(p) => Some(p.local),
            _ => None,
        }).collect();
        while let Some(x) = raw.pop() {
            candidates.remove(&x);
            raw.extend(loans.remove(&x).into_iter().flatten().map(|p| p.local));
        }
        loans.retain(|_, places| { places.retain(|p| candidates.contains(&p.local)); !places.is_empty() });
        let mut found = Uses { roots: &candidates, loans: &loans, at: HashMap::default(), count: HashMap::default() };
        for (i, b) in body.basic_blocks.iter().enumerate() { found.block(&body.arena, BasicBlock(i as u32), b); }
        let Uses { at: uses, count, .. } = found;
        let once = loans.iter().filter(|(l, places)| places.len() == 1 && count.get(l) == Some(&1)).map(|(&l, _)| l).collect();
        Self { roots: candidates, loans, once, uses }
    }

    pub(super) fn used(&self, block: usize, statement: usize) -> &[(Local, bool)] {
        self.uses.get(&(block as u32, statement)).map_or(&[], |v| v)
    }

    pub(super) fn loans(&self, x: Local) -> &[Place] { self.loans.get(&x).map_or(&[], |v| v) }

    /// The place `x` borrows, still as it was when `x` was made: `x` is used here for the first time.
    pub(super) fn fresh(&self, x: Local) -> Option<Place> { self.once.contains(&x).then(|| self.loans[&x][0]) }
}

struct Uses<'a> {
    roots: &'a HashSet<Local>,
    loans: &'a HashMap<Local, Vec<Place>>,
    at: HashMap<(u32, usize), Vec<(Local, bool)>>,
    count: HashMap<Local, u32>,
}

impl Uses<'_> {
    fn block(&mut self, arena: &MirArena, i: BasicBlock, b: &BasicBlockData) { self.visit_basic_block_data(arena, i, b); }
}

impl Visitor for Uses<'_> {
    fn visit_place(&mut self, _: &ProjTable, p: &Place, context: PlaceContext, at: Location) {
        let whole = p.is_local();
        let used = match context {
            PlaceContext::NonUse(_) => false,
            PlaceContext::MutatingUse(Write::Store | Write::Call | Write::Yield) if whole => false,
            // reading a field through a root leaves it alone; a root moved or copied is another reference
            _ if self.loans.contains_key(&p.local) => true,
            PlaceContext::NonMutatingUse(Read::Move | Read::Copy) => whole && self.roots.contains(&p.local),
            _ => false,
        };
        if !used { return; }
        *self.count.entry(p.local).or_default() += 1;
        self.at.entry((at.block.0, at.statement_index)).or_default().push((p.local, whole));
    }
}
