//! Disjoint indices (relaxed Rust D3) in the C-NLL4 conflict check. Included from check.rs as a
//! child module, so it extends the private checker state.
//!
//! A conflict between two borrows of elements of one array, slice or `Vec` (`&mut v[i]` while
//! `&mut v[j]` is live) is only a conflict when `i == j`. In a crate with relaxed Rust's
//! `disjoint-index` feature it is accepted when
//!  - the two borrows index the same container place (builtin `[T; N]` / `[T]` indexing, or std
//!    `Vec`'s `IndexMut<usize>`), everything before the index is the same place, and the earlier
//!    borrow dominates the later one; and
//!  - the indices are proven distinct (constants, `i` vs `i + c`, through single assignments in one
//!    straight-line run of blocks; a loop variable of `for j in i + 1..n` or `for j in m..i` against
//!    `i`, `range_distinct`), or else the later index is compared at run time with the earlier
//!    one and an overlap panics as `<[T]>::get_disjoint_mut(..).unwrap()` does (`DisjointCheck`,
//!    lowered by the JIT from the verdict; SPEC-V keeps the body unverified until then).
//! Indices proven equal stay an error. Everything else (moves, drops, other places) is untouched.

use super::*;
use crate::borrowck::field_views::{find_feeds, DisjointRecord, Feed};

/// What one D3 acceptance is: the two index borrows and whether the indices are proven distinct.
pub(super) struct DisjointOutcome {
    pub record: DisjointRecord,
}

/// A symbolic `usize` value: a constant, or a local as of a version (0: its value when the
/// straight-line run of blocks is entered; k: after its k-th assignment in the run), plus an offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sym { base: Option<(Local, u32)>, off: i128 }

/// An index: an operand of the body, or the constant of a `ConstantIndex` projection.
#[derive(Clone, Copy)]
enum IndexOp { Operand(Operand), Constant(u64) }

/// The straight-line run of blocks the two borrows lie in: each block after the first has the
/// previous one as its only predecessor (no edge enters the run in its middle).
struct Run { blocks: Vec<usize> }
impl Run {
    fn pos(&self, at: Location) -> Option<(usize, usize)> {
        self.blocks.iter().position(|&b| b == at.block.0 as usize).map(|k| (k, at.statement_index))
    }
}

impl<'a> MirBorrowckCtxt<'a> {
    /// Relaxed D3: the conflict of the access at `at` (a borrow of `place`) with loan `li` vanishes when
    /// the two borrows are of distinct elements. None: not a disjoint-index conflict (or proven equal).
    pub(super) fn disjoint_outcome(&mut self, li: usize, place: &Place, access: ReadOrWrite, at: Location) -> Option<DisjointOutcome> {
        if !self.d3 { return None; }
        let kind2 = match access {
            Write(WriteKind::MutableBorrow(k)) | Reservation(WriteKind::MutableBorrow(k)) | Activation(WriteKind::MutableBorrow(k), _) | Read(ReadKind::Borrow(k)) => k,
            _ => return None,
        };
        let l1 = &self.borrows[li];
        if matches!(kind2, BorrowKind::Fake(_)) || matches!(l1.kind, BorrowKind::Fake(_)) { return None; }
        let at1 = l1.reserve_location;
        if at1 == at || !self.cfg.location_dominates(at1, at) { return None; }
        let both_mut = matches!(kind2, BorrowKind::Mut { .. }) && matches!(l1.kind, BorrowKind::Mut { .. });
        let l1_place = l1.borrowed_place.clone();
        // (index operand, where it is used, span of the borrow / call that indexes) per side
        let (first, second) = if let Some(x) = self.builtin_index_pair(&l1_place, at1, place, at) { x }
            else { self.vec_index_pair(li, place, at)? };
        let (s1, s2) = (self.sym_at(first.0, first.1, second.1), self.sym_at(second.0, second.1, first.1));
        let proven = match (s1, s2) {
            (Some(a), Some(b)) if a == b => return None, // the same element: the conflict stands
            (Some(a), Some(b)) => a.base == b.base && (a.off - b.off).unsigned_abs() < 1 << 31,
            _ => false,
        } || self.range_distinct(first.0, first.1, second.0, second.1) || self.range_distinct(second.0, second.1, first.0, first.1);
        // a run-time check is lowered into the body's code; coroutine bodies keep their slots in the
        // coroutine's state, so they get no checks (only proven pairs are accepted there)
        if !proven && self.body.coroutine.is_some() { return None; }
        let index1 = self.index_expr(first.2)?;
        let index2 = self.index_expr(second.2)?;
        Some(DisjointOutcome { record: DisjointRecord { owner: self.body.source.owner, first: index1, second: index2, proven, both_mut,
            code: if both_mut { "E0499" } else { "E0502" } } })
    }

    /// `base[i]` (loan) and `base[j]` (access) with the same `base` (builtin indexing of an array or
    /// slice): the first projections where the places differ are both indices.
    fn builtin_index_pair(&self, p1: &Place, at1: Location, p2: &Place, at2: Location) -> Option<((IndexOp, Location, Span), (IndexOp, Location, Span))> {
        if p1.local != p2.local { return None; }
        let (e1, e2) = (self.body.arena.projs.elems(p1.proj), self.body.arena.projs.elems(p2.proj));
        let k = e1.iter().zip(e2).position(|(a, b)| a != b)?;
        let index = |e: &PlaceElem| match *e {
            PlaceElem::Index(l) => Some(IndexOp::Operand(Operand::Copy(Place::local(l)))),
            PlaceElem::ConstantIndex { offset, min_length, from_end: false } => Some(IndexOp::Constant(offset.get(min_length))),
            _ => None,
        };
        let (i1, i2) = (index(&e1[k])?, index(&e2[k])?);
        let base = p1.prefix(&self.body.arena.projs, k);
        if !matches!(self.tcx.tys.kind(self.ty(&base)), TyKind::Array(..) | TyKind::Slice(_)) { return None; }
        Some(((i1, at1, self.span_at(at1)), (i2, at2, self.span_at(at2))))
    }

    /// `v[i]` and `v[j]` through std `Vec`'s `IndexMut<usize>` / `Index<usize>`: both borrows of the same
    /// `Vec` place are the receivers of an `index_mut` / `index` call.
    fn vec_index_pair(&mut self, li: usize, place: &Place, at: Location) -> Option<((IndexOp, Location, Span), (IndexOp, Location, Span))> {
        if self.borrows[li].borrowed_place != *place { return None; }
        let TyKind::Adt(d, ..) = self.tcx.tys.kind(self.ty(place)) else { return None };
        if self.prog.def_path(*d) != "core::vec::Vec" { return None; }
        let l2 = self.borrows.borrows_at_location(&at)?.iter().copied().find(|&i| self.borrows[i].borrowed_place == *place)?;
        let call = |this: &mut Self, loan: usize| -> Option<(IndexOp, Location, Span)> {
            let assigned = this.borrows[loan].assigned_place.clone();
            if !assigned.proj.is_empty() { return None; }
            if this.d3_feeds.is_none() { this.d3_feeds = Some(find_feeds(this.body)); }
            let Some(Feed::Call(bi, 0)) = this.d3_feeds.as_ref()?.get(&assigned.local).copied() else { return None };
            let block = &this.body.basic_blocks[bi];
            let term = block.terminator.as_ref()?;
            let arena = &this.body.arena;
            let CallTerm { func: Operand::Constant(c), args, .. } = term.kind.as_call(arena)? else { return None };
            let Const::Val(_, fty) = &arena[*c].const_ else { return None };
            let TyKind::FnDef(m, targs, _) = this.tcx.tys.kind(*fty) else { return None };
            let tr = this.prog.def(*m).parent;
            let lang = |l| this.tcx.lang_items.get(l) == Some(tr);
            if !(lang(crate::lang_items::LangItem::IndexMut) || lang(crate::lang_items::LangItem::Index)) { return None; }
            // the index type: the trait's `Idx` (after `Self`)
            if this.tcx.tys.list(*targs).get(1).copied() != Some(this.tcx.tys.usize_) { return None; }
            Some((IndexOp::Operand(*arena[*args].get(1)?), Location { block: BasicBlock(bi as u32), statement_index: block.statements.len() }, term.source_info.span))
        };
        let first = call(self, li)?;
        let second = call(self, l2)?;
        // the earlier indexing call runs before the later one on every path
        if !self.cfg.location_dominates(first.1, second.1) { return None; }
        Some((first, second))
    }

    /// The index expression a borrow / indexing call is written as: the outermost `a[i]` within
    /// `span`. None inside macro expansions (no source position to name, nor to lower a check at).
    fn index_expr(&self, span: Span) -> Option<Span> {
        let pf = &self.prog.files[span.file as usize];
        if span.hi > pf.src_len { return None; }
        let ast = &pf.ast;
        let trees = std::iter::once(ast).chain(ast.part.get().map(|p| &**p));
        let mut best: Option<Span> = None;
        for t in trees {
            for (i, e) in t.exprs.iter().enumerate() {
                if !matches!(e.kind(), crate::ast::ExprKind::Index(..)) || e.lo < span.lo { continue; }
                let hi = t.expr_hi(crate::ast::ExprId(t.base[0] + i as u32));
                if hi <= span.hi && best.map_or(true, |b| hi.saturating_sub(e.lo) > b.hi.saturating_sub(b.lo)) {
                    best = Some(Span { file: span.file, lo: e.lo, hi });
                }
            }
        }
        best
    }

    /// The straight-line run of blocks that holds `a` and `b` (`a` dominates `b`), extended backwards
    /// over single-predecessor blocks.
    fn straight_run(&self, a: Location, b: Location) -> Option<Run> {
        let mut blocks = vec![b.block.0 as usize];
        let mut cur = b.block.0 as usize;
        // back from b to a: every block entered only from the previous one
        while cur != a.block.0 as usize {
            let [p] = self.cfg.dominators().predecessors[cur][..] else { return None };
            cur = p.0 as usize;
            if blocks.contains(&cur) { return None; }
            blocks.push(cur);
        }
        // and further back while the run has no side entry
        for _ in 0..64 {
            let [p] = self.cfg.dominators().predecessors[cur][..] else { break };
            if blocks.contains(&(p.0 as usize)) { break; }
            cur = p.0 as usize;
            blocks.push(cur);
        }
        blocks.reverse();
        Some(Run { blocks })
    }

    /// The symbolic value of `op` at `at`, within the run that also holds `other`.
    fn sym_at(&mut self, op: IndexOp, at: Location, other: Location) -> Option<Sym> {
        let (a, b) = if self.cfg.location_dominates(at, other) { (at, other) } else { (other, at) };
        let run = self.straight_run(a, b)?;
        match op {
            IndexOp::Operand(op) => self.sym(&run, &op, at, 0),
            IndexOp::Constant(c) => Some(Sym { base: None, off: c as i128 }),
        }
    }

    fn sym(&mut self, run: &Run, op: &Operand, at: Location, depth: u32) -> Option<Sym> {
        if depth > 16 { return None; }
        match op {
            Operand::Constant(_) => self.const_bits(op).map(|off| Sym { base: None, off }),
            Operand::Copy(p) | Operand::Move(p) if p.proj.is_empty() => self.sym_local(run, p.local, at, depth),
            _ => None,
        }
    }

    fn const_bits(&self, op: &Operand) -> Option<i128> {
        let Operand::Constant(c) = op else { return None };
        let Const::Val(ConstValue::Scalar(Scalar::Int(int)), _) = &self.body.arena[*c].const_ else { return None };
        Some(int.bits() as i128)
    }

    /// `local` at `at`: its latest assignment in the run before `at`, followed through copies and
    /// additions / subtractions of constants (checked ones too: an overflow panics before the use).
    fn sym_local(&mut self, run: &Run, local: Local, at: Location, depth: u32) -> Option<Sym> {
        if self.address_taken(local) { return None; }
        let (k_at, s_at) = run.pos(at)?;
        // the run's statements before `at`, latest first
        let mut version = 0u32;
        let mut latest: Option<(Location, &Rvalue)> = None;
        let mut redefined_opaque = false;
        for (k, &b) in run.blocks.iter().enumerate().take(k_at + 1) {
            let block = &self.body.basic_blocks[b];
            let end = if k == k_at { s_at } else { block.statements.len() + 1 };
            for (si, st) in block.statements.iter().enumerate().take(end) {
                if let Some((dst, rv)) = st.kind.as_assign(&self.body.arena) {
                    if dst.local == local {
                        version += 1;
                        if dst.proj.is_empty() { latest = Some((Location { block: BasicBlock(b as u32), statement_index: si }, rv)); redefined_opaque = false; }
                        else { latest = None; redefined_opaque = true; }
                    }
                }
            }
            // a call writing the local (its destination) before `at`
            if k < k_at || end > block.statements.len() {
                if let Some(CallTerm { destination, .. }) = block.terminator.as_ref().and_then(|t| t.kind.as_call(&self.body.arena)) {
                    if destination.local == local { version += 1; latest = None; redefined_opaque = true; }
                }
            }
        }
        let opaque = Sym { base: Some((local, version)), off: 0 };
        let Some((d, rv)) = latest else { return if redefined_opaque || version == 0 { Some(opaque) } else { None } };
        let rv = *rv;
        let constant = |op: &Operand| self.const_bits(op);
        let r = match &rv {
            Rvalue::Use(Operand::Copy(src) | Operand::Move(src)) if matches!(self.body.arena.projs.elems(src.proj), [PlaceElem::Field(f, _)] if f.0 == 0) => {
                // `(_t.0)` of a checked `_t = AddWithOverflow(x, c)`
                self.sym_checked(run, src.local, d, depth)
            }
            Rvalue::Use(o) => self.sym(run, o, d, depth + 1),
            Rvalue::BinaryOp(BinOp::Add | BinOp::AddUnchecked, ops) => match (constant(&ops.0), constant(&ops.1)) {
                (_, Some(c)) => self.sym(run, &ops.0, d, depth + 1).map(|s| Sym { off: s.off + c, ..s }),
                (Some(c), _) => self.sym(run, &ops.1, d, depth + 1).map(|s| Sym { off: s.off + c, ..s }),
                _ => None,
            },
            Rvalue::BinaryOp(BinOp::Sub | BinOp::SubUnchecked, ops) => constant(&ops.1).and_then(|c| self.sym(run, &ops.0, d, depth + 1).map(|s| Sym { off: s.off - c, ..s })),
            _ => None,
        };
        Some(r.unwrap_or(opaque))
    }

    fn sym_checked(&mut self, run: &Run, tuple: Local, at: Location, depth: u32) -> Option<Sym> {
        if self.address_taken(tuple) { return None; }
        let (k_at, s_at) = run.pos(at)?;
        let mut def = None;
        for (k, &b) in run.blocks.iter().enumerate().take(k_at + 1) {
            let block = &self.body.basic_blocks[b];
            let end = if k == k_at { s_at } else { block.statements.len() };
            for (si, st) in block.statements.iter().enumerate().take(end) {
                if let Some((dst, rv)) = st.kind.as_assign(&self.body.arena) {
                    if dst.local == tuple { def = Some((Location { block: BasicBlock(b as u32), statement_index: si }, *rv, dst.proj.is_empty())); }
                }
            }
        }
        let (d, rv, whole) = def?;
        if !whole { return None; }
        let constant = |op: &Operand| self.const_bits(op);
        match &rv {
            Rvalue::BinaryOp(BinOp::AddWithOverflow, ops) => match (constant(&ops.0), constant(&ops.1)) {
                (_, Some(c)) => self.sym(run, &ops.0, d, depth + 1).map(|s| Sym { off: s.off + c, ..s }),
                (Some(c), _) => self.sym(run, &ops.1, d, depth + 1).map(|s| Sym { off: s.off + c, ..s }),
                _ => None,
            },
            Rvalue::BinaryOp(BinOp::SubWithOverflow, ops) => constant(&ops.1).and_then(|c| self.sym(run, &ops.0, d, depth + 1).map(|s| Sym { off: s.off - c, ..s })),
            _ => None,
        }
    }

    /// Range facts: `j` is the item of a `for` loop over a `Range<usize>` (`for j in a..b`), and `x` is
    /// below its start (`a` is `x + 1`) or not below its end (`b` is `x`), both read in the loop body's
    /// straight-line run. Exact because the range's values are in `a..b` (std `Range::next` only raises
    /// `start`, and the iterator is used by nothing but `next`), `x` keeps the value it had when the
    /// range was made (no assignment of it can reach the loop body without making the range again),
    /// and `x + 1` wraps only for `x == usize::MAX`, which no index below `b` equals.
    fn range_distinct(&mut self, x_op: IndexOp, x_at: Location, j_op: IndexOp, j_at: Location) -> bool {
        (|| -> Option<bool> {
            let (a, b) = if self.cfg.location_dominates(x_at, j_at) { (x_at, j_at) } else { (j_at, x_at) };
            let run = self.straight_run(a, b)?;
            // x: a local's value at the run's entry; j: a local the run assigns `(next as Some).0`
            let x = self.copy_root(&run, x_op, x_at)?;
            let j = self.copy_root(&run, j_op, j_at)?;
            if x.1.is_some() { return None; }
            let (jd, jrv) = j.1?;
            let Rvalue::Use(Operand::Copy(item) | Operand::Move(item)) = jrv else { return None };
            let [PlaceElem::Downcast(Some(v), _), PlaceElem::Field(f, _)] = self.body.arena.projs.elems(item.proj) else { return None };
            if self.prog.syms.str(*v) != "Some" || f.0 != 0 { return None; }
            // item = Iterator::next(&mut it) on a Range<usize> made once, at `made`, from `start..end`
            let (next_at, next_args) = self.only_call_def(item.local)?;
            if !self.lang_call(next_at, crate::lang_items::LangItem::IteratorNext)? { return None; }
            let it = self.mut_borrowed_local(next_args.first()?)?;
            let (made, start, end) = self.range_made(it)?;
            // the iterator is used by `next` (through `&mut it` temps) only
            if !self.only_next_borrows(it) { return None; }
            // j's assignment reads the item of a `next` call made after the range: once the range is made
            // again, j is assigned only after another `next`
            if self.reaches_avoiding(made, jd, next_at) { return None; }
            // x's value in the run is its value when the range was made: no assignment of x can reach the
            // run's entry without passing `made` again
            let entry = Location { block: BasicBlock(run.blocks[0] as u32), statement_index: 0 };
            if !self.defs_cut_by(x.0, made, entry) { return None; }
            let atom = |this: &mut Self, op: Operand| this.sym_at(IndexOp::Operand(op), made, made);
            let xs = atom(self, Operand::Copy(Place::local(x.0)))?;
            if let Some(s) = atom(self, start) { if s.base == xs.base && s.base.is_some() && s.off == xs.off + 1 { return Some(true); } }
            if let Some(e) = atom(self, end) { if e.base == xs.base && e.base.is_some() && e.off == xs.off { return Some(true); } }
            Some(false)
        })().unwrap_or(false)
    }

    /// `op` through copies within the run: the local it reads, and that local's latest assignment in the run
    /// before the read (None: its value when the run is entered).
    fn copy_root(&mut self, run: &Run, op: IndexOp, at: Location) -> Option<(Local, Option<(Location, Rvalue)>)> {
        let IndexOp::Operand(Operand::Copy(p) | Operand::Move(p)) = op else { return None };
        if !p.proj.is_empty() { return None; }
        let (mut local, mut at) = (p.local, at);
        for _ in 0..16 {
            if self.address_taken(local) { return None; }
            let (k_at, s_at) = run.pos(at)?;
            let mut latest: Option<(Location, Option<Rvalue>)> = None;
            for (k, &b) in run.blocks.iter().enumerate().take(k_at + 1) {
                let block = &self.body.basic_blocks[b];
                let end = if k == k_at { s_at } else { block.statements.len() };
                for (si, st) in block.statements.iter().enumerate().take(end) {
                    if let Some((dst, rv)) = st.kind.as_assign(&self.body.arena) {
                        if dst.local == local { latest = Some((Location { block: BasicBlock(b as u32), statement_index: si }, dst.proj.is_empty().then_some(*rv))); }
                    }
                }
                if k < k_at {
                    if let Some(CallTerm { destination, .. }) = block.terminator.as_ref().and_then(|t| t.kind.as_call(&self.body.arena)) {
                        if destination.local == local { latest = Some((Location { block: BasicBlock(b as u32), statement_index: block.statements.len() }, None)); }
                    }
                }
            }
            match latest {
                None => return Some((local, None)),
                Some((d, Some(Rvalue::Use(Operand::Copy(q) | Operand::Move(q))))) if q.proj.is_empty() => { local = q.local; at = d; }
                Some((d, Some(rv))) => return Some((local, Some((d, rv)))),
                Some((_, None)) => return None,
            }
        }
        None
    }

    /// Every assignment of `local` in the body (statements writing it or a part of it, calls writing it).
    fn defs_of(&self, local: Local) -> Vec<(Location, bool)> {
        let mut out = Vec::new();
        for (b, block) in self.body.basic_blocks.iter().enumerate() {
            for (si, st) in block.statements.iter().enumerate() {
                if let StatementKind::Assign(dst, _) = &st.kind {
                    if dst.local == local { out.push((Location { block: BasicBlock(b as u32), statement_index: si }, dst.proj.is_empty())); }
                }
            }
            if let Some(CallTerm { destination, .. }) = block.terminator.as_ref().and_then(|t| t.kind.as_call(&self.body.arena)) {
                if destination.local == local { out.push((Location { block: BasicBlock(b as u32), statement_index: block.statements.len() }, destination.proj.is_empty())); }
            }
        }
        out
    }

    /// `local`'s only assignment, when it is a call's whole destination: (the call, its arguments).
    fn only_call_def(&self, local: Local) -> Option<(Location, &'a [Operand])> {
        let [(at, true)] = self.defs_of(local)[..] else { return None };
        let block = &self.body.basic_blocks[at.block.0 as usize];
        if at.statement_index != block.statements.len() { return None; }
        let call = block.terminator.as_ref()?.kind.as_call(&self.body.arena)?;
        Some((at, &self.body.arena[call.args]))
    }

    /// Whether the call at `at` is lang item `item` (a trait method) on `Range<usize>`.
    fn lang_call(&self, at: Location, item: crate::lang_items::LangItem) -> Option<bool> {
        let arena = &self.body.arena;
        let CallTerm { func: Operand::Constant(c), .. } = self.body.basic_blocks[at.block.0 as usize].terminator.as_ref()?.kind.as_call(arena)? else { return None };
        let Const::Val(_, fty) = &arena[*c].const_ else { return None };
        let TyKind::FnDef(m, targs, _) = self.tcx.tys.kind(*fty) else { return None };
        if self.tcx.lang_items.get(item) != Some(*m) { return Some(false); }
        let self_ty = *self.tcx.tys.list(*targs).first()?;
        Some(self.is_usize_range(self_ty))
    }

    fn is_usize_range(&self, t: crate::types::TyId) -> bool {
        matches!(self.tcx.tys.kind(t), TyKind::Adt(d, a, _) if self.tcx.lang_items.get(crate::lang_items::LangItem::Range) == Some(*d)
            && self.tcx.tys.list(*a).first().copied() == Some(self.tcx.tys.usize_))
    }

    /// The local an argument `&mut it` (directly or reborrowed once, through single-assignment temps)
    /// borrows.
    fn mut_borrowed_local(&self, arg: &Operand) -> Option<Local> {
        let Operand::Move(p) = arg else { return None };
        if !p.proj.is_empty() { return None; }
        let mut local = p.local;
        for _ in 0..3 {
            let [(at, true)] = self.defs_of(local)[..] else { return None };
            let st = self.body.basic_blocks[at.block.0 as usize].statements.get(at.statement_index)?;
            let (_, Rvalue::Ref(_, BorrowKind::Mut { .. }, q)) = st.kind.as_assign(&self.body.arena)? else { return None };
            match self.body.arena.projs.elems(q.proj) {
                [] => return Some(q.local),
                [PlaceElem::Deref] => local = q.local,
                _ => return None,
            }
        }
        None
    }

    /// The iterator `it` is made once: `it = into_iter(start..end)` of a `Range<usize>` (or the range
    /// itself), through single-assignment temps. Returns where the range value is built and its bounds.
    fn range_made(&mut self, it: Local) -> Option<(Location, Operand, Operand)> {
        if !self.is_usize_range(self.body.local_decls.ty(it)) { return None; }
        let mut local = it;
        for _ in 0..4 {
            // the values the iterator is made from are not reachable through pointers
            if local != it && self.address_taken(local) { return None; }
            let [(at, true)] = self.defs_of(local)[..] else { return None };
            let block = &self.body.basic_blocks[at.block.0 as usize];
            if at.statement_index == block.statements.len() {
                // `into_iter(range)`: identity for an iterator
                if !self.lang_call(at, crate::lang_items::LangItem::IntoIterIntoIter)? { return None; }
                let call = block.terminator.as_ref()?.kind.as_call(&self.body.arena)?;
                let [Operand::Move(r)] = &self.body.arena[call.args] else { return None };
                if !r.proj.is_empty() { return None; }
                local = r.local;
                continue;
            }
            let arena = &self.body.arena;
            let (_, rv) = block.statements[at.statement_index].kind.as_assign(arena)?;
            match rv {
                Rvalue::Use(Operand::Move(q)) if q.proj.is_empty() => local = q.local,
                Rvalue::Aggregate(kind, ops) if ops.len() == 2 && matches!(&arena[*kind], AggregateKind::Adt(d, v, ..) if v.0 == 0 && self.tcx.lang_items.get(crate::lang_items::LangItem::Range) == Some(*d)) => {
                    return Some((at, arena[*ops][0], arena[*ops][1]));
                }
                _ => return None,
            }
        }
        None
    }

    /// The iterator is mentioned only by its assignment, by `&mut it` borrows that feed `Iterator::next`
    /// calls (through a reborrow), by reads that do not use its value (`FakeRead`, `PlaceMention`) and by
    /// its storage markers.
    fn only_next_borrows(&self, it: Local) -> bool {
        struct Mentions(Local, Vec<(Location, crate::mir::visit::PlaceContext)>);
        impl crate::mir::visit::Visitor for Mentions {
            fn visit_local(&mut self, local: &Local, context: crate::mir::visit::PlaceContext, at: Location) {
                if *local == self.0 { self.1.push((at, context)); }
            }
        }
        let mut m = Mentions(it, Vec::new());
        for (b, block) in self.body.basic_blocks.iter().enumerate() {
            m.visit_basic_block_data(&self.body.arena, BasicBlock(b as u32), block);
        }
        m.1.iter().all(|&(at, cx)| {
            use crate::mir::visit::{NonUseContext as U, PlaceContext as C};
            if matches!(cx, C::NonUse(U::StorageLive | U::StorageDead | U::VarDebugInfo)) { return true; }
            let block = &self.body.basic_blocks[at.block.0 as usize];
            let Some(st) = block.statements.get(at.statement_index) else { return false };
            match &st.kind {
                StatementKind::FakeRead(id) => self.body.arena[*id].place.local == it,
                StatementKind::PlaceMention(q) => q.local == it,
                // its one assignment (range_made checked it is the only one)
                StatementKind::Assign(dst, _) if dst.local == it && dst.proj.is_empty() => true,
                StatementKind::Assign(dst, rv) => matches!(self.body.arena[*rv], Rvalue::Ref(_, BorrowKind::Mut { .. }, q) if q == Place::local(it)) && self.feeds_next(dst) == Some(true),
                _ => false,
            }
        })
    }

    /// A `&mut it` temp: it is reborrowed once and the reborrow is `Iterator::next`'s argument.
    fn feeds_next(&self, temp: &Place) -> Option<bool> {
        if !temp.proj.is_empty() { return Some(false); }
        for (b, block) in self.body.basic_blocks.iter().enumerate() {
            for st in &block.statements {
                if let Some((re, Rvalue::Ref(_, BorrowKind::Mut { .. }, q))) = st.kind.as_assign(&self.body.arena) {
                    if q.local == temp.local && self.body.arena.projs.elems(q.proj) == [PlaceElem::Deref] {
                        // the reborrow's one use: next(move re)
                        let user = self.body.basic_blocks.iter().enumerate().find_map(|(bb, blk)| match blk.terminator.as_ref().and_then(|t| t.kind.as_call(&self.body.arena)) {
                            Some(call) if self.body.arena[call.args].iter().any(|a| matches!(a, Operand::Move(x) if x == re)) => Some(bb),
                            _ => None,
                        })?;
                        let at = Location { block: BasicBlock(user as u32), statement_index: self.body.basic_blocks[user].statements.len() };
                        let _ = b;
                        return self.lang_call(at, crate::lang_items::LangItem::IteratorNext);
                    }
                }
            }
            if let Some(call) = block.terminator.as_ref().and_then(|t| t.kind.as_call(&self.body.arena)) {
                if self.body.arena[call.args].iter().any(|a| matches!(a, Operand::Move(x) if x == temp)) {
                    return self.lang_call(Location { block: BasicBlock(b as u32), statement_index: block.statements.len() }, crate::lang_items::LangItem::IteratorNext);
                }
            }
        }
        Some(false)
    }

    /// No assignment of `local` reaches `to` without passing `through` (after leaving `through`).
    fn defs_cut_by(&mut self, local: Local, through: Location, to: Location) -> bool {
        if self.address_taken(local) { return false; }
        self.defs_of(local).iter().all(|&(d, _)| !self.reaches_avoiding(d, to, through))
    }

    /// A path from just after `from` to `to` that does not pass `avoid`.
    fn reaches_avoiding(&self, from: Location, to: Location, avoid: Location) -> bool {
        let n = self.body.basic_blocks.len();
        let mut seen = BitSet::new_empty(n);
        let succ = |b: usize| -> Vec<usize> {
            struct Edges(Vec<usize>);
            impl crate::mir::visit::Visitor for Edges { fn visit_target(&mut self, t: &BasicBlock, _: bool, _: Location) { self.0.push(t.0 as usize); } }
            let mut e = Edges(Vec::new());
            let block = &self.body.basic_blocks[b];
            e.visit_terminator(&self.body.arena, block.terminator.as_ref().unwrap(), Location { block: BasicBlock(b as u32), statement_index: block.statements.len() });
            e.0
        };
        // the rest of `from`'s block
        let in_block = |b: usize, lo: usize| -> (bool, bool) {
            // (reaches `to` in b from statement lo, passes `avoid` first)
            let hits_to = to.block.0 as usize == b && to.statement_index >= lo;
            let hits_avoid = avoid.block.0 as usize == b && avoid.statement_index >= lo;
            match (hits_to, hits_avoid) {
                (true, true) => (to.statement_index <= avoid.statement_index, true),
                (t, a) => (t, a),
            }
        };
        let (t, a) = in_block(from.block.0 as usize, from.statement_index + 1);
        if t { return true; }
        if a { return false; }
        let mut stack = succ(from.block.0 as usize);
        while let Some(b) = stack.pop() {
            if !seen.insert(b) { continue; }
            let (t, a) = in_block(b, 0);
            if t { return true; }
            if a { continue; }
            stack.extend(succ(b));
        }
        false
    }

    /// Whether the body borrows or takes the address of `local`    /// Whether the body borrows or takes the address of `local` (or a part of it): its value can
    /// then change through a pointer.
    fn address_taken(&mut self, local: Local) -> bool {
        if self.d3_taken.is_none() {
            let mut taken = BitSet::new_empty(self.body.local_decls.len());
            for block in &self.body.basic_blocks {
                for st in &block.statements {
                    if let Some((_, Rvalue::Ref(_, _, p) | Rvalue::RawPtr(_, p))) = st.kind.as_assign(&self.body.arena) {
                        if !self.body.arena.projs.elems(p.proj).first().is_some_and(|e| *e == PlaceElem::Deref) { taken.insert(p.local.0 as usize); }
                    }
                }
            }
            self.d3_taken = Some(taken);
        }
        self.d3_taken.as_ref().unwrap().contains(local.0 as usize)
    }
}
