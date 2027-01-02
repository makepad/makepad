//! Termination proofs on the MIR control-flow graph. A loop needs one exit test
//! common to all its back edges, and progress on every trip back to the header.

use crate::fxhash::HashSet;
use crate::lang_items::LangItem;
use crate::mir::dataflow::{BitSet, TerminatorEdges};
use crate::mir::dominators::Dominators;
use crate::mir::visit::{MutatingUseContext as Write, NonMutatingUseContext as Read, PlaceContext, Visitor};
use crate::mir::*;
use crate::program::Program;
use crate::tcx::Tcx;
use crate::types::TyKind;

/// The loops of an audited asm leaf's own blocks (`allow_effect(inline_asm, ..)`): lowering
/// refuses a block that branches backwards (relax_backend asm::policy::is_loop_free) unless the
/// leaf allows `unbounded_loop` too, an exception that then stays with the leaf.
pub(super) fn audited_asm_loops(c: &crate::effects::EffectContract) -> crate::effects::EffectBits {
    c.allow & crate::effects::EffectBits::UNBOUNDED_LOOP
}

/// Avoid building dominators for straight-line bodies and forward branches.
fn may_cycle(body: &Body) -> bool {
    body.basic_blocks.iter().enumerate().any(|(i, data)| {
        let back = |target: BasicBlock| target.0 as usize <= i;
        let Some(term) = &data.terminator else { return false };
        if matches!(term.kind, TerminatorKind::InlineAsm(_)) { return false; }
        match TerminatorEdges::for_terminator(&body.arena, term) {
            TerminatorEdges::None => false,
            TerminatorEdges::Single(a) => back(a),
            TerminatorEdges::Double(a, b) => back(a) || back(b),
            TerminatorEdges::AssignOnReturn { return_, cleanup, .. } => return_.is_some_and(back) || cleanup.is_some_and(back),
            TerminatorEdges::SwitchInt { targets, .. } => {
                let targets = &body.arena[targets];
                back(targets.otherwise) || body.arena[targets.targets].iter().copied().any(back)
            }
        }
    })
}

/// The first reachable loop without a finite bound and the blocks whose
/// overflow assertions we proved safe. Imaginary match edges are for borrow
/// checking only: the `None` arm of a `for` never runs the `Some` arm.
pub(super) fn unproven(prog: &Program, tcx: &Tcx, body: &Body) -> (Option<Span>, HashSet<usize>) {
    let mut unbounded = None;
    let mut safe = HashSet::default();
    if !may_cycle(body) { return (unbounded, safe); }
    let dom = Dominators::new(body);
    let mut seen = BitSet::new_empty(body.basic_blocks.len());
    let mut accesses = None;
    let predecessors = |b: usize| dom.predecessors[b].iter().copied().filter(move |p| {
        !matches!(body.basic_blocks[p.0 as usize].terminator.as_ref().unwrap().kind,
            TerminatorKind::FalseEdge { real_target, .. } if real_target.0 as usize != b)
    });
    for &head in &dom.reverse_postorder {
        let header = BasicBlock(head as u32);
        let mut tails = Vec::new();
        for p in predecessors(head) {
            if seen.contains(p.0 as usize) || !dom.is_reachable(p) { continue; }
            // An edge going backwards in RPO without a dominating header is an
            // irreducible cycle. The natural-loop proof cannot certify it.
            if !dom.dominates(header, p) {
                unbounded.get_or_insert(body.basic_blocks[head].terminator.as_ref().unwrap().source_info.span);
                continue;
            }
            tails.push(p);
        }
        seen.insert(head);
        if tails.is_empty() { continue; }
        let mut members = BitSet::new_empty(body.basic_blocks.len());
        members.insert(head);
        let mut stack = tails.clone();
        while let Some(b) = stack.pop() {
            if members.insert(b.0 as usize) {
                stack.extend(predecessors(b.0 as usize).filter(|&p| dom.is_reachable(p)));
            }
        }
        let natural = NaturalLoop { body, dom: &dom, members, header, tails: &tails, accesses: accesses.get_or_insert_with(|| Accesses::new(body)) };
        let proven = natural.members.iter().any(|b| {
            let test = BasicBlock(b as u32);
            let block = &body.basic_blocks[b];
            let TerminatorKind::SwitchInt { discr, targets } = &block.terminator.as_ref().unwrap().kind else { return false };
            let targets = body.arena[*targets];
            if !tails.iter().all(|&p| dom.dominates(test, p)) { return false; }
            let target = |value| body.arena[targets.values].iter().position(|&x| x == value).map_or(targets.otherwise, |i| body.arena[targets.targets][i]);
            let (on_false, on_true) = (natural.contains(target(0)), natural.contains(target(1)));
            if on_false == on_true { return false; }
            let Some(tmp) = local(discr) else { return false };
            let Some((at, rv)) = natural.definition(tmp) else { return false };
            if at.block != test { return false; }
            match rv {
                Rvalue::Discriminant(p) if p.is_local() && on_true => natural.iterator(prog, tcx, test, p.local).is_some(),
                Rvalue::BinaryOp(op, ops) => {
                    let lhs = natural.operand(&ops.0, at);
                    let rhs = natural.operand(&ops.1, at);
                    natural.counter(tcx, test, lhs, rhs, *op, on_true, &mut safe)
                        || natural.counter(tcx, test, rhs, lhs, reversed(*op), on_true, &mut safe)
                }
                _ => false,
            }
        });
        if !proven { unbounded.get_or_insert(body.basic_blocks[head].terminator.as_ref().unwrap().source_info.span); }
    }
    (unbounded, safe)
}

#[derive(Default)]
struct Access {
    last_write: Option<usize>,
    borrows: usize,
    reads: usize,
}

/// Most temporaries have exactly one definition. Keep all write lists in
/// one table so the analysis doesn't allocate per temporary.
struct Accesses {
    locals: Vec<Access>,
    writes: Vec<(Location, Option<usize>)>,
}

impl Accesses {
    fn new(body: &Body) -> Self {
        let locals = (0..body.local_decls.len()).map(|_| Access::default()).collect();
        let mut accesses = Self { locals, writes: Vec::with_capacity(body.local_decls.len()) };
        for (i, block) in body.basic_blocks.iter().enumerate() {
            accesses.visit_basic_block_data(&body.arena, BasicBlock(i as u32), block);
        }
        accesses
    }

    fn writes(&self, x: Local) -> impl Iterator<Item = Location> + '_ {
        std::iter::successors(self.locals[x.0 as usize].last_write, move |&i| self.writes[i].1).map(move |i| self.writes[i].0)
    }

    fn single_write(&self, x: Local) -> Option<Location> {
        let (at, previous) = self.writes[self.locals[x.0 as usize].last_write?];
        previous.is_none().then_some(at)
    }

    /// Follow the unique, single-use chain of mutable reborrows backwards
    /// through the call block. No other reference may escape to a mutator.
    fn iterator_local(&self, body: &Body, block: BasicBlock, arg: &Operand) -> Option<Local> {
        let mut tmp = local(arg)?;
        let mut before = body.basic_blocks[block.0 as usize].statements.len();
        let iter = loop {
            if self.locals[tmp.0 as usize].reads != 1 || body.local_decls.kind(tmp) != LocalKind::Temp { return None; }
            let at = self.single_write(tmp)?;
            if at.block != block || at.statement_index >= before { return None; }
            let Rvalue::Ref(_, BorrowKind::Mut { .. }, p) = assignment(body, tmp, at)? else { return None };
            match p.elems(&body.arena.projs) {
                [] => break p.local,
                [PlaceElem::Deref] => tmp = p.local,
                _ => return None,
            }
            before = at.statement_index;
        };
        (self.locals[iter.0 as usize].borrows == 1).then_some(iter)
    }
}

fn assignment(body: &Body, local: Local, at: Location) -> Option<&Rvalue> {
    let stmt = body.basic_blocks[at.block.0 as usize].statements.get(at.statement_index)?;
    let StatementKind::Assign(dst, rv) = &stmt.kind else { return None };
    (*dst == Place::local(local)).then(|| &body.arena[*rv])
}

fn iterator_arg<'a>(tcx: &Tcx, arena: &'a MirArena, block: &BasicBlockData) -> Option<&'a Operand> {
    let TerminatorKind::Call(id) = block.terminator.as_ref()?.kind else { return None };
    let CallTerm { func: Operand::Constant(c), args, .. } = arena[id] else { return None };
    let TyKind::FnDef(method, _, _) = tcx.tys.kind(arena[c].const_.ty(&tcx.tys)) else { return None };
    if tcx.lang_items.get(LangItem::IteratorNext) != Some(*method) { return None; }
    arena[args].first()
}

/// The field `next` leaves alone in an integer `Range` (its end) or a `ChunksExact` (its chunk size).
pub(crate) fn stepped_iterator(prog: &Program, tcx: &Tcx, ty: crate::types::TyId) -> Option<u32> {
    let TyKind::Adt(d, args, _) = *tcx.tys.kind(ty) else { return None };
    if tcx.lang_items.get(LangItem::Range) == Some(d) {
        return tcx.tys.list(args).first().is_some_and(|&t| matches!(tcx.tys.kind(t), TyKind::Int(_))).then_some(1);
    }
    (prog.name(d) == "ChunksExact" && prog.def_path(d) == "core::slice::iter::ChunksExact").then_some(2)
}

/// The iterators whose `stepped_iterator` field survives a unique borrow chain feeding `next`:
/// they are never overwritten.
pub(crate) fn stable_iterators(prog: &Program, tcx: &Tcx, body: &Body) -> HashSet<Local> {
    let mut stable = HashSet::default();
    let mut accesses = None;
    for (i, block) in body.basic_blocks.iter().enumerate() {
        let Some(arg) = iterator_arg(tcx, &body.arena, block) else { continue };
        let access = accesses.get_or_insert_with(|| Accesses::new(body));
        let Some(iter) = access.iterator_local(body, BasicBlock(i as u32), arg) else { continue };
        if stepped_iterator(prog, tcx, body.local_decls.ty(iter)).is_none() { continue; }
        if body.local_decls.kind(iter) == LocalKind::Arg {
            if access.writes(iter).next().is_some() { continue; }
        } else {
            let Some(at) = access.single_write(iter) else { continue };
            let init = &body.basic_blocks[at.block.0 as usize];
            if assignment(body, iter, at).is_none() && !(at.statement_index == init.statements.len()
                && matches!(init.terminator.as_ref().map(|t| &t.kind), Some(TerminatorKind::Call(id)) if body.arena[*id].destination == Place::local(iter))) {
                continue;
            }
        }
        stable.insert(iter);
    }
    stable
}

impl Visitor for Accesses {
    fn visit_place(&mut self, _: &ProjTable, p: &Place, context: PlaceContext, at: Location) {
        use PlaceContext::{MutatingUse, NonMutatingUse, NonUse};
        let access = &mut self.locals[p.local.0 as usize];
        match context {
            MutatingUse(Write::Borrow | Write::RawBorrow) | NonMutatingUse(Read::RawBorrow | Read::SharedBorrow) => {
                access.borrows += 1;
                access.reads += 1;
            }
            MutatingUse(Write::Drop) | NonUse(_) => {}
            MutatingUse(_) => {
                let previous = access.last_write.replace(self.writes.len());
                self.writes.push((at, previous));
            }
            NonMutatingUse(_) => access.reads += 1,
        }
    }
}

fn local(op: &Operand) -> Option<Local> {
    match op {
        Operand::Copy(p) | Operand::Move(p) if p.is_local() => Some(p.local),
        _ => None,
    }
}

fn reversed(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt, BinOp::Gt => BinOp::Lt,
        BinOp::Le => BinOp::Ge, BinOp::Ge => BinOp::Le,
        _ => op,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Value { Local(Local), Constant(u128), Unknown }

struct NaturalLoop<'a> {
    body: &'a Body,
    dom: &'a Dominators,
    header: BasicBlock,
    tails: &'a [BasicBlock],
    members: BitSet,
    accesses: &'a Accesses,
}

impl NaturalLoop<'_> {
    fn contains(&self, b: BasicBlock) -> bool { self.members.contains(b.0 as usize) }

    fn access(&self, local: Local) -> &Access { &self.accesses.locals[local.0 as usize] }

    fn assigned_in_loop(&self, x: Local) -> bool { self.accesses.writes(x).any(|w| self.contains(w.block)) }

    fn definition(&self, tmp: Local) -> Option<(Location, &Rvalue)> {
        let at = self.accesses.single_write(tmp)?;
        if self.access(tmp).borrows != 0 || self.body.local_decls.kind(tmp) != LocalKind::Temp { return None; }
        Some((at, assignment(self.body, tmp, at)?))
    }

    /// Follow operand captures only within one block, in decreasing statement order.
    /// A snapshot saved before the loop does not represent the live counter.
    fn operand<'a>(&'a self, mut op: &'a Operand, mut at: Location) -> Value {
        loop {
            if let Operand::Constant(c) = op {
                if let Const::Val(ConstValue::Scalar(Scalar::Int(int)), _) = self.body.arena[*c].const_ { return Value::Constant(int.bits()); }
            }
            let Some(x) = local(op) else { return Value::Unknown };
            let Some((def, Rvalue::Use(src))) = self.definition(x) else { return Value::Local(x) };
            if def.block != at.block || def.statement_index >= at.statement_index { return Value::Local(x); }
            at = def;
            op = src;
        }
    }

    /// `Iterator::next(&mut iter)` followed by a switch on the returned Option.
    /// Each borrow/reborrow feeding the call must be used just once, and the
    /// iterator must already exist on loop entry with no other way of resetting it.
    fn iterator(&self, prog: &Program, tcx: &Tcx, test: BasicBlock, result: Local) -> Option<()> {
        let call = self.accesses.single_write(result)?;
        if self.access(result).borrows != 0 || !self.contains(call.block) || !self.dom.dominates(call.block, test) { return None; }
        let block = &self.body.basic_blocks[call.block.0 as usize];
        let TerminatorKind::Call(id) = block.terminator.as_ref()?.kind else { return None };
        let CallTerm { destination, target, .. } = &self.body.arena[id];
        if *destination != Place::local(result) || *target != Some(test) { return None; }
        let arg = iterator_arg(tcx, &self.body.arena, block)?;
        let iter = self.accesses.iterator_local(self.body, call.block, arg)?;
        if self.assigned_in_loop(iter) { return None; }
        let TyKind::Adt(d, args, _) = tcx.tys.kind(self.body.local_decls.ty(iter)) else { return None };
        if matches!(tcx.lang_items.by_def.get(d), Some(LangItem::Range | LangItem::RangeInclusiveStruct)) {
            return matches!(tcx.tys.kind(*tcx.tys.list(*args).first()?), TyKind::Int(_)).then_some(());
        }
        matches!(prog.def_path(*d).as_str(), "core::slice::iter::Iter" | "core::slice::iter::IterMut" | "core::array::IntoIter").then_some(())
    }

    /// Calculate the largest safe step in the direction required by the exit
    /// test. In particular, increasing by two below an unknown upper bound
    /// could wrap in release builds. Bias signed values into unsigned order.
    fn counter(&self, tcx: &Tcx, test: BasicBlock, value: Value, bound: Value, op: BinOp, on_true: bool, safe: &mut HashSet<usize>) -> bool {
        let Value::Local(x) = value else { return false };
        let TyKind::Int(prim) = tcx.tys.kind(self.body.local_decls.ty(x)) else { return false };
        let (size, signed) = tcx.tys.int_info(*prim);
        let max = u128::MAX >> (128 - size * 8);
        let sign = if signed { 1 << (size * 8 - 1) } else { 0 };
        let limit = match bound {
            Value::Local(b) if self.access(b).borrows == 0 && !self.assigned_in_loop(b) => None,
            Value::Constant(bits) => Some(bits ^ sign),
            _ => return false,
        };
        let (increasing, strict) = match (op, on_true) {
            (BinOp::Lt, true) | (BinOp::Ge, false) => (true, true),
            (BinOp::Gt, true) | (BinOp::Le, false) => (false, true),
            (BinOp::Le, true) | (BinOp::Gt, false) => (true, false),
            (BinOp::Ge, true) | (BinOp::Lt, false) => (false, false),
            (BinOp::Ne, true) | (BinOp::Eq, false) if limit == Some(0) => (false, true),
            _ => return false,
        };
        let room = limit.map_or(0, |n| if increasing { max - n } else { n }).saturating_add(u128::from(strict));
        if room == 0 || self.access(x).borrows != 0 { return false; }
        let mut steps = BitSet::new_empty(self.body.basic_blocks.len());
        let mut assertions = Vec::new();
        for at in self.accesses.writes(x).filter(|w| self.contains(w.block)) {
            if at.block == test || !self.dom.dominates(test, at.block) || !steps.insert(at.block.0 as usize) { return false; }
            let Some((add, step)) = self.step(x, at, &mut assertions) else { return false };
            if add != increasing || step == 0 || step > room || step & sign != 0 { return false; }
        }
        if steps.is_empty() { return false; }

        // Every path from header to back edge must take exactly one step. A
        // continue can skip it, or a nested loop can repeat it past the limit.
        let mut seen = vec![None; self.body.basic_blocks.len()];
        let mut stack: Vec<_> = self.tails.iter().map(|&tail| (tail, false)).collect();
        while let Some((b, stepped)) = stack.pop() {
            let i = b.0 as usize;
            if let Some(previous) = seen[i] {
                if previous != stepped { return false; }
                continue;
            }
            seen[i] = Some(stepped);
            if stepped && steps.contains(i) { return false; }
            let stepped = stepped || steps.contains(i);
            if b == self.header {
                if !stepped { return false; }
            } else {
                for &p in &self.dom.predecessors[i] {
                    if self.contains(p) { stack.push((p, stepped)); }
                }
            }
        }
        safe.extend(assertions);
        true
    }

    fn step(&self, x: Local, at: Location, assertions: &mut Vec<usize>) -> Option<(bool, u128)> {
        let mut rhs = assignment(self.body, x, at)?;
        let mut source = at;
        if let Rvalue::Use(Operand::Move(p) | Operand::Copy(p)) = rhs {
            // Checked arithmetic stores (value, overflow), asserts !overflow,
            // then moves field zero into the counter on the success edge.
            let [PlaceElem::Field(FieldIdx(0), _)] = p.elems(&self.body.arena.projs) else { return None };
            (source, rhs) = self.definition(p.local)?;
            let [pred] = self.dom.predecessors[at.block.0 as usize][..] else { return None };
            if pred != source.block || !self.contains(pred) { return None; }
            let term = self.body.basic_blocks[pred.0 as usize].terminator.as_ref()?;
            let TerminatorKind::Assert(id) = term.kind else { return None };
            let AssertTerm { cond: Operand::Move(flag), expected: false, target, msg: AssertKind::Overflow(..), .. } = &self.body.arena[id] else { return None };
            if *target != at.block || flag.local != p.local || !matches!(flag.elems(&self.body.arena.projs), [PlaceElem::Field(FieldIdx(1), _)]) { return None; }
            assertions.push(pred.0 as usize);
        }
        let Rvalue::BinaryOp(op, args) = rhs else { return None };
        let add = match op {
            BinOp::Add | BinOp::AddWithOverflow => true,
            BinOp::Sub | BinOp::SubWithOverflow => false,
            _ => return None,
        };
        let (Value::Local(old), Value::Constant(n)) = (self.operand(&args.0, source), self.operand(&args.1, source)) else { return None };
        (old == x).then_some((add, n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::borrowck::body::CheckedBody;
    use crate::mir::build::pattern::tests::{named, program};
    use crate::mir::build::{build_mir, BuildCx, BuildRoot};
    use crate::tcx::{EvalCx, EvalState, TypingEnv};

    #[test]
    fn bounded_loop_proves_every_latch_and_excludes_wraparound() {
        let (prog, tcx) = program(r#"
            pub fn grow(n: u32) { let mut i = 0u32; while i < n { i += 1; } }
            pub fn retry(mut n: u32) { loop { if n == 0 { return; } n -= 1; } }
            pub fn stride(mut n: u8) { while n < 254 { n = n + 2; } }
            pub fn wrap(mut n: u8) { while n < 255 { n += 2; } }
            pub fn reset(mut n: u8) { while n > 0 { n -= 1; n = 2; } }
            pub fn skip(mut n: u8) { while n > 0 { if n == 5 { continue; } n -= 1; } }
            pub fn spin() { loop {} }
            pub fn nested(mut n: u8) { while n > 0 { let mut k = 2u8; while k > 0 { k -= 1; n -= 1; } } }
        "#);
        let env = TypingEnv::fully_monomorphized(&prog);
        let state = EvalState::new();
        let eval = EvalCx::new(&prog, &tcx, env, &state);
        for (name, bounded, safe_steps) in [
            ("grow", true, 1), ("retry", true, 1), ("stride", true, 1), ("wrap", false, 0),
            ("reset", false, 0), ("skip", false, 0), ("spin", false, 0), ("nested", false, 1),
        ] {
            let d = named(&prog, name);
            let typed = tcx.typeck(&prog, d);
            assert!(typed.errors.is_empty(), "{name}: {:?}", typed.errors);
            let root = BuildRoot::new(BuildCx { prog: &prog, tcx: &tcx, env, eval: &eval }, &typed).unwrap();
            let mir = build_mir(&root, CheckedBody::item(&prog, d).unwrap()).unwrap();
            let (unknown, safe) = unproven(&prog, &tcx, &mir);
            assert_eq!((unknown.is_none(), safe.len()), (bounded, safe_steps), "{name}");
        }
    }
}
