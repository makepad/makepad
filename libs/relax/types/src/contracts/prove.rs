//! Forward interpretation over normal MIR edges. Collect obligations only from
//! the fixed point: facts in a first loop iteration need not hold on re-entry.
use super::*;
use crate::fxhash::{HashMap, HashSet};
use crate::lang_items::LangItem;
use crate::mir::{self, dataflow::{iterate_to_fixpoint, BitSet, MaybeLiveLocals}, transform::simplify, AssertKind, BinOp, Body, Local, Operand, Place, PlaceElem, Rvalue, StatementKind, TerminatorKind as Term};
use crate::range_domain::{DEPTH, Cmp, Congruence, Interval, Lin, ProveResult::Proven, RangeState, VarId as V};
use crate::tcx::{Tcx, TypingEnv};
use crate::types::{TyId, TyKind};
use super::std_specs::{self, LEN};
use super::unique::Unique;
use std::collections::{BTreeMap, BTreeSet};

pub(super) type Test = (Lin, Cmp, Lin);

#[derive(Clone, Default, PartialEq, Eq)]
pub(super) struct Flow {
    pub(super) ranges: RangeState,
    pub(super) tests: BTreeMap<V, Test>,
    // Equal copies, so exact equations can name the same factor through MIR temporaries.
    copies: BTreeMap<V, V>,
    // The field behind a `&mut` a value was read from, until either is written.
    origins: BTreeMap<V, V>,
    // Implications, including facts enabled by an Option/Result discriminant.
    pub(super) guarded: Vec<(Test, Test)>,
}

impl Flow {
    pub(super) fn read(&self, x: V) -> V { self.copies.get(&x).copied().unwrap_or(x) }

    fn kill(&mut self, x: V) {
        self.ranges.kill(x);
        let valid = |&(a, _, b): &Test| a.var != Some(x) && b.var != Some(x);
        self.tests.retain(|&v, t| v != x && valid(t));
        self.copies.retain(|&v, a| v != x && *a != x);
        self.origins.retain(|&v, a| v != x && *a != x);
        self.guarded.retain(|(guard, t)| valid(guard) && valid(t));
    }

    pub(super) fn put(&mut self, dst: V, value: Lin) {
        match value.var {
            None => { self.kill(dst); self.ranges.assign_const(dst, value.k); }
            Some(x) if x != dst => {
                self.kill(dst);
                self.ranges.assign_copy(dst, x);
                self.copies.insert(dst, self.read(x));
                if let Some(&from) = self.origins.get(&x) { self.origins.insert(dst, from); }
                if let Some(&test) = self.tests.get(&x) { self.tests.insert(dst, test); }
            }
            _ => {}
        }
    }

    pub(super) fn proves(&self, (a, cmp, b): Test) -> bool {
        self.ranges.prove_cmp(a, cmp, b) == Proven
    }

    pub(super) fn assume(&mut self, (a, cmp, b): Test) {
        self.ranges.assume(a, cmp, b);
        // what is found out of a value holds of the field it came from
        let from = |l: Lin| l.var.and_then(|v| self.origins.get(&v)).map_or(l, |&f| Lin { var: Some(f), k: l.k });
        let (x, y) = (from(a), from(b));
        if (x, y) != (a, b) { self.ranges.assume(x, cmp, y); }
        // one fact can prove the next guard, before it or after it in the list
        let mut waiting: Vec<_> = self.guarded.clone();
        loop {
            let before = waiting.len();
            waiting.retain(|&(guard, (l, op, r))| {
                let holds = self.proves(guard);
                if holds { self.ranges.assume(l, op, r); }
                !holds
            });
            if waiting.len() == before { return; }
        }
    }

    pub(super) fn when(&mut self, guard: Test, fact: Test) {
        if self.proves(guard) { self.assume(fact); } else { self.guarded.push((guard, fact)); }
    }

    pub(super) fn on_variant(&mut self, tag: V, variant: i128, fact: Test) {
        self.when((Lin::var(tag), Cmp::Eq, Lin::constant(variant)), fact);
    }

    /// Forget what no later step can ask about: every variable that `live` does not reach through
    /// copies, fields, tests and implications, and at most `DEPTH` equations.
    fn retain(&mut self, mut live: BTreeSet<V>, fields: &BTreeMap<(V, u32), V>) {
        let vars = |&(a, _, b): &Test| [a.var, b.var].into_iter().flatten();
        let mut todo: Vec<V> = live.iter().copied().collect();
        for equations in 0..=DEPTH {
            while !todo.is_empty() {
                while let Some(x) = todo.pop() {
                    let copy = self.copies.get(&x).into_iter().chain(self.origins.get(&x)).copied();
                    let test = self.tests.get(&x).into_iter().flat_map(vars);
                    let fields = fields.range((x, 0)..=(x, u32::MAX)).map(|(_, &f)| f);
                    todo.extend(copy.chain(test).chain(fields).filter(|&v| live.insert(v)));
                }
                for (guard, fact) in &self.guarded {
                    if vars(guard).all(|v| live.contains(&v)) { todo.extend(vars(fact).filter(|&v| live.insert(v))); }
                }
            }
            if equations < DEPTH { todo.extend(self.ranges.equated(&live).into_iter().filter(|&v| live.insert(v))); }
        }
        self.ranges.retain(|v| live.contains(&v));
        self.tests.retain(|v, _| live.contains(v));
        self.copies.retain(|v, _| live.contains(v));
        self.origins.retain(|v, _| live.contains(v));
        self.guarded.retain(|(guard, _)| vars(guard).all(|v| live.contains(&v)));
    }

    pub(super) fn merge(&mut self, other: &Self, back: bool) -> bool {
        let join = self.ranges.join(&other.ranges);
        let ranges = if back { self.ranges.widen(&join) } else { join };
        let mut changed = ranges != self.ranges;
        self.ranges = ranges;
        let old = self.tests.len() + self.copies.len() + self.origins.len() + self.guarded.len();
        self.tests.retain(|v, t| other.tests.get(v) == Some(t));
        self.copies.retain(|v, x| other.copies.get(v) == Some(x));
        self.origins.retain(|v, x| other.origins.get(v) == Some(x));
        self.guarded.retain(|g| other.guarded.contains(g));
        changed |= old != self.tests.len() + self.copies.len() + self.origins.len() + self.guarded.len();
        changed
    }
}

#[cfg(test)]
thread_local! {
    /// Blocks interpreted, and the most facts all kept states held at once, since a test's reset.
    pub(super) static WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

pub(super) struct Proof<'a> {
    pub(super) prog: &'a Program,
    pub(super) tcx: &'a Tcx,
    pub(super) env: TypingEnv,
    pub(super) body: &'a Body,
    owner: DefId,
    index: u32,
    own: Vec<(DefId, u32, Contract)>,
    calls: HashMap<usize, Call>,
    pub(super) constants: HashMap<u32, (V, TyId)>,
    fields: BTreeMap<(V, u32), V>,
    // Temporary identities are stable across iterations of the same block.
    scratch: Vec<Vec<V>>,
    block: usize,
    next: usize,
    count: u32,
    exposed: HashSet<V>,
    iterators: HashSet<Local>,
    unique: Unique,
    /// `&mut` struct parameters that no longer stand for their struct.
    lost: HashSet<V>,
    /// A returned variant is kept apart to the end.
    split: bool,
    /// The locals each block or a later one may use.
    live: Vec<BitSet>,
    /// The parameters' first values, the constants, and what else outlives every use of a local.
    pub(super) rooted: Vec<V>,
}

/// A call of a function with contracts.
#[derive(Clone)]
struct Call {
    def: DefId,
    args: Vec<TyId>,
    contracts: Vec<(u32, Contract)>,
    digest: Option<[u8; 32]>,
}

/// The constant `name` means in the predicates of `d`, for a name no parameter has.
pub(super) fn named_const(prog: &Program, tcx: &Tcx, env: TypingEnv, d: DefId, name: &str) -> Option<(u128, TyId)> {
    let c = prog.lookup_in_scope(prog.def(d).scope, prog.syms.get(name)?, false)?;
    if prog.def(c).kind != crate::program::DefKind::Const { return None; }
    let ty = tcx.const_ty(prog, c)?;
    let leaf = tcx.const_eval_resolve(prog, env, c, &[]).ok()?.try_to_leaf(&tcx.tys)?;
    Some((leaf.to_bits(leaf.size()), ty))
}

/// The values of an integer of at most 64 bits, or of a `bool`.
fn int_bounds(tcx: &Tcx, ty: TyId) -> Option<Interval> {
    match *tcx.tys.kind(ty) {
        TyKind::Int(p) => {
            let (size, signed) = tcx.tys.int_info(p);
            (size <= 8).then(|| Interval::of_int(size * 8, signed))
        }
        TyKind::Bool => Some(Interval::new(0, 1)),
        _ => None,
    }
}

/// The number `bits` is in type `ty`.
pub(super) fn int_value(tcx: &Tcx, ty: TyId, bits: u128) -> Option<i128> {
    let i = int_bounds(tcx, ty)?;
    let value = if i.lo < 0 && bits > i.hi as u128 { bits as i128 + 2 * i.lo } else { bits as i128 };
    i.contains(value).then_some(value)
}

pub(super) fn pointee(tcx: &Tcx, ty: TyId) -> Option<TyId> {
    match *tcx.tys.kind(ty) { TyKind::Ref(_, t, _) => Some(t), _ => None }
}

/// Whether a value of type `ty` can hold a `&mut` borrowed from elsewhere.
fn holds_borrow(tcx: &Tcx, ty: TyId) -> bool {
    match *tcx.tys.kind(ty) {
        TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never => false,
        TyKind::Tuple(ts) => tcx.tys.list(ts).iter().any(|&t| holds_borrow(tcx, t)),
        TyKind::Array(t, _) | TyKind::Slice(t) | TyKind::Ref(false, t, _) => holds_borrow(tcx, t),
        TyKind::Adt(_, args, regions) => !tcx.tys.region_args(regions).is_empty()
            || tcx.tys.list(args).iter().any(|&t| !matches!(tcx.tys.kind(t), TyKind::Const(_)) && holds_borrow(tcx, t)),
        _ => true,
    }
}

/// The key of a variant's field, so payloads of different variants never share facts. A struct's
/// or a tuple's fields are variant 0's.
pub(super) fn field_key(variant: u32, field: u32) -> u32 { variant << 16 | field }

fn cmp(op: BinOp) -> Option<Cmp> {
    Some(match op {
        BinOp::Eq => Cmp::Eq, BinOp::Ne => Cmp::Ne, BinOp::Lt => Cmp::Lt,
        BinOp::Le => Cmp::Le, BinOp::Gt => Cmp::Gt, BinOp::Ge => Cmp::Ge,
        _ => return None,
    })
}

fn invert((a, op, b): Test) -> Test { (a, op.negate(), b) }

/// `test`, or what its failure says.
pub(super) fn cmp_holds(test: Test, yes: bool) -> Test { if yes { test } else { invert(test) } }

pub(super) fn operand_ty(body: &Body, tcx: &Tcx, op: &Operand) -> Option<TyId> {
    match op {
        Operand::Copy(p) | Operand::Move(p) => Some(p.ty(body, tcx)?.ty),
        Operand::Constant(c) => Some(body.arena[*c].const_.ty(&tcx.tys)),
        Operand::RuntimeChecks(_) => None,
    }
}

impl Proof<'_> {
    pub(super) fn field(&mut self, x: V, field: u32) -> V {
        *self.fields.entry((x, field)).or_insert_with(|| { let v = V(self.count); self.count += 1; v })
    }

    fn forget(&self, s: &mut Flow, x: V) {
        s.kill(x);
        for (_, &v) in self.fields.range((x, 0)..=(x, u32::MAX)) { self.forget(s, v); }
    }

    fn temp(&mut self, s: &mut Flow) -> V {
        let vars = &mut self.scratch[self.block];
        if vars.len() == self.next { vars.push(V(self.count)); self.count += 1; }
        let v = vars[self.next];
        self.next += 1;
        self.forget(s, v);
        v
    }

    pub(super) fn bounds(&self, ty: TyId) -> Option<Interval> {
        match *self.tcx.tys.kind(ty) {
            TyKind::Int(_) | TyKind::Bool => int_bounds(self.tcx, ty),
            TyKind::Array(_, n) => Some(n.try_to_target_usize(&self.tcx.tys)
                .map_or_else(|| self.bounds(self.tcx.tys.usize_).unwrap(), |n| Interval::constant(n.into()))),
            TyKind::Str | TyKind::Slice(_) => self.bounds(self.tcx.tys.usize_),
            TyKind::Ref(_, t, _) | TyKind::Ptr(_, t) if self.sequence(t) => self.bounds(t),
            _ => None,
        }
    }

    pub(super) fn sequence(&self, ty: TyId) -> bool {
        matches!(self.tcx.tys.kind(ty), TyKind::Slice(_) | TyKind::Str | TyKind::Array(..))
    }

    pub(super) fn shared_struct(&self, ty: TyId) -> Option<TyId> {
        let TyKind::Ref(false, t, _) = *self.tcx.tys.kind(ty) else { return None };
        (matches!(self.tcx.tys.kind(t), TyKind::Adt(..)) && self.tcx.is_freeze(self.prog, self.env, t)).then_some(t)
    }

    /// Nothing writes the integer behind a shared reference, so the reference can stand for it: a
    /// match guard tests its bindings through one.
    fn shared_scalar(&self, ty: TyId) -> bool {
        matches!(*self.tcx.tys.kind(ty), TyKind::Ref(false, t, _) if matches!(self.tcx.tys.kind(t), TyKind::Int(_) | TyKind::Bool))
    }

    fn scalar(&self, ty: TyId, bits: u128) -> Option<Lin> { int_value(self.tcx, ty, bits).map(Lin::constant) }

    /// The struct behind a `&mut`, when nothing in it changes through a shared reference.
    fn unique_struct(&self, ty: TyId) -> Option<TyId> {
        let TyKind::Ref(true, t, _) = *self.tcx.tys.kind(ty) else { return None };
        let TyKind::Adt(d, ..) = *self.tcx.tys.kind(t) else { return None };
        // (an iterator's own rule follows it through `next`)
        if self.stepped(t).is_some() { return None; }
        (self.tcx.adts.get(&d).is_some_and(|adt| !adt.is_union && !adt.is_enum()) && self.tcx.is_freeze(self.prog, self.env, t)).then_some(t)
    }

    /// The struct a reference points at, when its fields can be followed.
    pub(super) fn target(&self, ty: TyId) -> Option<TyId> { self.shared_struct(ty).or_else(|| self.unique_struct(ty)) }

    pub(super) fn exposed(&self, x: Local) -> bool { self.exposed.contains(&V(x.0)) }

    /// A variable no block forgets.
    pub(super) fn fresh(&mut self) -> V { let v = V(self.count); self.count += 1; v }

    /// Whether `block` or a later one may use the value `x` has there.
    pub(super) fn used_from(&self, block: usize, x: Local) -> bool { self.live[block].contains(x.0 as usize) }

    /// `s` goes on into `block`: only what can matter from there on stays.
    pub(super) fn enter(&self, s: &mut Flow, block: usize) {
        let mut live = BTreeSet::new();
        let mut todo: Vec<Local> = self.live[block].iter().map(|x| Local(x as u32)).collect();
        while let Some(x) = todo.pop() {
            // a call through a reference reads the struct it was made from
            if live.insert(V(x.0)) { todo.extend(self.unique.loans(x).iter().map(|p| p.local)); }
        }
        live.extend(&self.rooted);
        s.retain(live, &self.fields);
    }

    /// The states of a block that are kept apart.
    pub(super) fn key(&self, s: &Flow) -> Option<i128> { if self.split { s.ranges.interval(V(0)).as_const() } else { None } }

    /// The variable of a place behind a root, itself first in the path.
    fn behind(&mut self, p: Place) -> Option<V> {
        let body = self.body;
        let mut x = V(p.local.0);
        for elem in &p.elems(&body.arena.projs)[1..] {
            let PlaceElem::Field(i, _) = elem else { return None };
            x = self.field(x, i.0);
        }
        Some(x)
    }

    /// Something may have written the place behind a root that `p` names.
    fn written(&self, s: &mut Flow, p: Place) {
        let mut x = V(p.local.0);
        let Some(mut ty) = pointee(self.tcx, self.body.local_decls.ty(p.local)) else { return self.forget(s, x) };
        let mut variant = 0;
        for elem in &p.elems(&self.body.arena.projs)[1..] {
            // a value no longer equals its copies
            s.kill(x);
            match *elem {
                PlaceElem::Downcast(_, v) => variant = v.0,
                PlaceElem::Field(i, t) if !matches!(*self.tcx.tys.kind(ty), TyKind::Adt(d, ..) if self.tcx.adts.get(&d).is_none_or(|adt| adt.is_union)) => {
                    let Some(&f) = self.fields.get(&(x, field_key(variant, i.0))) else { return };
                    (x, ty, variant) = (f, t, 0);
                }
                // elements, and what another pointer reaches, have no variable
                PlaceElem::Index(_) | PlaceElem::ConstantIndex { .. } | PlaceElem::Subslice { .. } | PlaceElem::Deref => return,
                _ => break,
            }
        }
        self.forget(s, x);
    }

    /// What the references a statement or a terminator uses may write, but for those made from `keep`.
    fn release(&self, s: &mut Flow, at: usize, keep: Option<Local>) {
        for &(x, whole) in self.unique.used(self.block, at) {
            if keep == Some(x) { continue; }
            for &p in self.unique.loans(x) { self.written(s, p); }
            if whole && self.unique.roots.contains(&x) { self.forget(s, V(x.0)); }
        }
    }

    /// The followed struct or field an argument lends to a call.
    pub(super) fn lent(&mut self, op: &Operand) -> Option<V> {
        let (Operand::Move(p) | Operand::Copy(p)) = op else { return None };
        if !p.is_local() { return None; }
        if let Some(from) = self.unique.fresh(p.local) { return self.behind(from); }
        self.unique.roots.contains(&p.local).then_some(V(p.local.0))
    }

    fn place(&mut self, s: &mut Flow, p: Place) -> Option<V> {
        let mut x = V(p.local.0);
        if self.exposed.contains(&x) { return None; }
        let elems = p.elems(&self.body.arena.projs);
        let mut variant = 0;
        for (index, elem) in elems.iter().enumerate() {
            match elem {
                // A reference carries slice metadata. Never use its identity
                // for mutable memory reached through an extra projection.
                PlaceElem::Deref if index == 0 && (self.unique.roots.contains(&p.local)
                    || self.shared_struct(self.body.local_decls.ty(p.local)).is_some()) => {}
                PlaceElem::Deref if elems.len() == 1 => {
                    let ty = p.ty(self.body, self.tcx)?.ty;
                    if !self.sequence(ty) && self.stepped(ty).is_none() && !self.shared_scalar(self.body.local_decls.ty(p.local)) { return None; }
                }
                PlaceElem::Downcast(_, v) => variant = v.0,
                PlaceElem::Field(i, _) => {
                    if self.stepped(self.body.local_decls.ty(p.local)).is_some() && i.0 == 0 && self.iterators.contains(&p.local) { return None; }
                    x = self.field(s.read(x), field_key(variant, i.0));
                    variant = 0;
                }
                _ => return None,
            }
        }
        let x = s.read(x);
        self.typed(s, x, p.ty(self.body, self.tcx)?.ty);
        Some(x)
    }

    /// What `x`'s type says: its integer range, or the length of an array.
    pub(super) fn typed(&mut self, s: &mut Flow, x: V, ty: TyId) {
        if let Some(bounds) = self.bounds(ty) { s.ranges.meet_interval(x, bounds); }
        if let Some(Lin { var: Some(n), .. }) = self.array_len(ty) { s.assume((Lin::var(x), Cmp::Eq, Lin::var(n))); }
    }

    /// The length of an array, or of the array a reference points at.
    pub(super) fn array_len(&self, ty: TyId) -> Option<Lin> {
        match *self.tcx.tys.kind(ty) {
            TyKind::Array(_, n) => match self.tcx.tys.const_kind(n) {
                crate::consts::ConstKind::Param(p) => Some(Lin::var(self.constants.get(&p.index)?.0)),
                _ => Some(Lin::constant(n.try_to_target_usize(&self.tcx.tys)?.into())),
            },
            TyKind::Ref(_, t, _) if matches!(self.tcx.tys.kind(t), TyKind::Array(..)) => self.array_len(t),
            _ => None,
        }
    }

    /// The variable an assignment to `p` replaces. A write that names none forgets what it may
    /// change.
    fn destination(&mut self, s: &mut Flow, p: Place) -> Option<V> {
        let mut x = V(p.local.0);
        if p.is_local() { return Some(x); }
        let mut ty = self.body.local_decls.ty(p.local);
        let mut fields = Vec::new();
        let root = self.unique.roots.contains(&p.local);
        for (index, elem) in p.elems(&self.body.arena.projs).iter().enumerate() {
            match *elem {
                PlaceElem::Deref if index == 0 && root => ty = pointee(self.tcx, ty)?,
                // only a union's fields share their bytes
                PlaceElem::Field(i, t) if !matches!(*self.tcx.tys.kind(ty), TyKind::Adt(d, ..) if self.tcx.adts.get(&d).is_none_or(|adt| adt.is_union)) => {
                    fields.push(i.0);
                    ty = t;
                }
                // memory behind a reference, and an array's elements, have no variable
                PlaceElem::Deref if fields.is_empty() => return None,
                PlaceElem::Index(_) | PlaceElem::ConstantIndex { .. } | PlaceElem::Subslice { .. } => return None,
                _ => { self.forget(s, x); return None; }
            }
        }
        if self.exposed.contains(&x) { self.forget(s, x); return None; }
        for i in fields {
            // a value no longer equals its copies; a field no one named holds no fact
            s.kill(x);
            // (a contract may name it further on)
            x = if root { self.field(x, i) } else { *self.fields.get(&(x, i))? };
        }
        Some(x)
    }

    pub(super) fn read(&mut self, s: &mut Flow, op: &Operand) -> Option<Lin> {
        match op {
            Operand::Move(p) | Operand::Copy(p) => {
                if p.is_local() && self.iterators.contains(&p.local) { return None; }
                Some(Lin::var(self.place(s, *p)?))
            }
            Operand::Constant(c) => {
                let c = &self.body.arena[*c];
                let bits = match &c.const_ {
                    mir::Const::Val(mir::ConstValue::Scalar(mir::Scalar::Int(int)), _) => int.bits(),
                    mir::Const::Ty(_, c) => {
                        if let crate::consts::ConstKind::Param(p) = self.tcx.tys.const_kind(*c) {
                            return Some(Lin::var(self.constants.get(&p.index)?.0));
                        }
                        let leaf = c.try_to_value(&self.tcx.tys)?.valtree.try_to_leaf(&self.tcx.tys)?;
                        leaf.to_bits(leaf.size())
                    }
                    // An inline const is typed with its enclosing body. Its value
                    // is unavailable to this proof before borrow checking.
                    mir::Const::Unevaluated { def, args, promoted: None, .. }
                        if matches!(self.prog.def(*def).kind, crate::program::DefKind::Const | crate::program::DefKind::AssocConst) => {
                        let tree = self.tcx.const_eval_resolve(self.prog, self.env, *def, self.tcx.tys.list(*args)).ok()?;
                        let leaf = tree.try_to_leaf(&self.tcx.tys)?;
                        leaf.to_bits(leaf.size())
                    }
                    _ => return None,
                };
                self.scalar(c.const_.ty(&self.tcx.tys), bits)
            }
            Operand::RuntimeChecks(_) => None,
        }
    }

    fn variable(&mut self, s: &mut Flow, l: Lin) -> V {
        l.var.unwrap_or_else(|| {
            let v = self.temp(s);
            s.ranges.assign_const(v, l.k);
            v
        })
    }

    pub(super) fn arithmetic(&mut self, s: &mut Flow, op: BinOp, a: Lin, b: Lin) -> Option<V> {
        let x = self.variable(s, a);
        let y = self.variable(s, b);
        let z = self.temp(s);
        let r = &mut s.ranges;
        let k = r.interval(y).as_const();
        match op {
            BinOp::Add | BinOp::AddWithOverflow => match k {
                Some(k) => r.assign_add_const(z, x, k),
                None => r.assign_add(z, x, y),
            },
            BinOp::Sub | BinOp::SubWithOverflow => match k {
                Some(k) => r.assign_add_const(z, x, -k),
                None => {
                    r.assign_sub(z, x, y);
                    r.meet_interval(z, Interval::new(-r.upper_diff(y, x), r.upper_diff(x, y)));
                }
            },
            BinOp::Mul | BinOp::MulWithOverflow => match (r.interval(x).as_const(), k) {
                (_, Some(k)) => r.assign_affine(z, x, k, 0),
                (Some(k), _) => r.assign_affine(z, y, k, 0),
                _ => r.assign_mul(z, x, y),
            },
            BinOp::Div if k? > 0 => r.assign_div_const(z, x, k?),
            BinOp::Rem if k? > 0 => r.assign_rem_const(z, x, k?),
            BinOp::BitAnd if k? >= 0 => r.assign_and_const(z, x, k?),
            BinOp::Shr => r.assign_shr_const(z, x, u32::try_from(k?).ok()?),
            _ => return None,
        }
        Some(z)
    }

    fn fits(&self, s: &Flow, value: V, ty: TyId) -> bool {
        let Some(i) = self.bounds(ty) else { return false };
        let r = s.ranges.interval(value);
        r.lo >= i.lo && (r.hi <= i.hi || s.ranges.arithmetic_upper(value) <= i.hi
            || s.ranges.linear_upper(Lin::var(value), Lin::constant(0)) <= i.hi)
    }

    fn binary(&mut self, s: &mut Flow, dst: V, op: BinOp, a: &Operand, b: &Operand) {
        let Some(ty) = operand_ty(self.body, self.tcx, a) else { return };
        if !matches!(self.tcx.tys.kind(ty), TyKind::Int(_) | TyKind::Bool) || self.bounds(ty).is_none() { return; }
        let (Some(l), Some(r)) = (self.read(s, a), self.read(s, b)) else { return };
        if let Some(op) = cmp(op) {
            let test = (l, op, r);
            if s.proves(test) { s.ranges.assign_const(dst, 1); }
            else if s.proves(invert(test)) { s.ranges.assign_const(dst, 0); }
            s.tests.insert(dst, test);
            return;
        }
        if op == BinOp::Shr {
            let TyKind::Int(p) = *self.tcx.tys.kind(ty) else { return };
            let width = Lin::constant((self.tcx.tys.int_info(p).0 * 8).into());
            if !s.proves((r, Cmp::Lt, width)) { return; }
        }
        let Some(v) = self.arithmetic(s, op, l, r) else { return };
        if !self.fits(s, v, ty) { return; }
        let out = match op {
            BinOp::AddWithOverflow | BinOp::SubWithOverflow | BinOp::MulWithOverflow => self.field(dst, 0),
            _ => dst,
        };
        s.put(out, Lin::var(v));
    }

    fn statement(&mut self, s: &mut Flow, stmt: &StatementKind) {
        let body = self.body;
        let (p, rv) = match stmt {
            StatementKind::Assign(p, rv) => (*p, &body.arena[*rv]),
            StatementKind::StorageLive(x) | StatementKind::StorageDead(x) => return self.forget(s, V(x.0)),
            StatementKind::SetDiscriminant { place, .. } => return self.forget(s, V(place.local.0)),
            _ => return,
        };
        if let Rvalue::Ref(_, mir::BorrowKind::Mut { .. }, from) = rv {
            if self.unique.fresh(p.local).is_none() && self.unique.loans(p.local).contains(from) { self.written(s, *from); }
        }
        let Some(dst) = self.destination(s, p) else { return };
        let Some(ty) = p.ty(self.body, self.tcx).map(|t| t.ty) else { return self.forget(s, dst) };
        // two names for one struct would not see each other's writes
        if self.unique_struct(ty).is_some() { return self.forget(s, dst); }
        // A self-assignment reads the previous version of its destination.
        let tmp = self.temp(s);
        match rv {
            Rvalue::Use(op) => {
                if let Some(value) = self.read(s, op) {
                    if let Some(x) = value.var { self.copy_fields(s, tmp, x); }
                    s.put(tmp, value);
                    // sums of a value read from a field outlive the field's next write
                    if matches!(op, Operand::Copy(q) if !q.is_local() && self.unique.roots.contains(&q.local)) {
                        if let Some(field) = s.copies.remove(&tmp) { s.origins.insert(tmp, field); }
                    }
                }
            }
            Rvalue::Cast(mir::CastKind::IntToInt, op, _) => {
                if let Some(l) = self.read(s, op) {
                    let v = self.variable(s, l);
                    if self.fits(s, v, ty) { s.put(tmp, l); }
                }
            }
            Rvalue::Cast(mir::CastKind::PointerCoercion(mir::PointerCoercion::Unsize, _), op, _)
            | Rvalue::UnaryOp(mir::UnOp::PtrMetadata, op) => {
                if operand_ty(self.body, self.tcx, op).is_some_and(|t|
                    matches!(*self.tcx.tys.kind(t), TyKind::Ref(_, t, _) | TyKind::Ptr(_, t) if self.sequence(t))) {
                    if let Some(l) = self.read(s, op) { s.put(tmp, l); }
                }
            }
            Rvalue::UnaryOp(mir::UnOp::Not, op) if ty == self.tcx.tys.bool_ => {
                if let Some(x) = self.read(s, op).and_then(|l| l.var) {
                    s.tests.insert(tmp, s.tests.get(&x).copied().map(invert).unwrap_or((Lin::var(x), Cmp::Eq, Lin::constant(0))));
                }
            }
            Rvalue::Ref(_, _, q) | Rvalue::RawPtr(mir::RawPtrKind::FakeForPtrMetadata, q) => {
                if let Some(x) = self.place(s, *q) {
                    if self.shared_struct(ty).is_some() || self.shared_scalar(ty)
                        || q.ty(self.body, self.tcx).is_some_and(|t| self.sequence(t.ty) || self.stepped(t.ty).is_some()) {
                        s.put(tmp, Lin::var(x));
                    }
                }
            }
            Rvalue::BinaryOp(op, ops) => self.binary(s, tmp, *op, &ops.0, &ops.1),
            Rvalue::Discriminant(p) => {
                if let Some(x) = self.place(s, *p) { s.put(tmp, Lin::var(x)); }
            }
            // A union's initialized field need not be the field later read.
            Rvalue::Aggregate(kind, _) if matches!(body.arena[*kind], mir::AggregateKind::Adt(d, ..)
                if self.tcx.adts.get(&d).is_none_or(|adt| adt.is_union)) => {}
            Rvalue::Aggregate(kind, ops) => {
                let variant = match body.arena[*kind] {
                    mir::AggregateKind::Tuple => Some(0),
                    mir::AggregateKind::Adt(d, vi, ..) => {
                        if let Some(adt) = self.tcx.adts.get(&d) {
                            if adt.variants.len() > 1 {
                                if let Some(tag) = adt.discriminant_for_variant(self.tcx, self.prog, vi.0) {
                                    s.ranges.assign_const(tmp, tag.signed_value());
                                }
                            }
                        }
                        Some(vi.0)
                    }
                    _ => None,
                };
                for (i, op) in body.arena[*ops].iter().enumerate().take_while(|_| variant.is_some()) {
                    if let Some(l) = self.read(s, op) {
                        let f = self.field(tmp, field_key(variant.unwrap_or(0), i as u32));
                        s.put(f, l);
                        if let Some(x) = l.var { self.copy_fields(s, f, x); }
                    }
                }
            }
            _ => {}
        }
        self.forget(s, dst);
        s.put(dst, Lin::var(tmp));
        self.copy_fields(s, dst, tmp);
    }

    pub(super) fn copy_fields(&mut self, s: &mut Flow, dst: V, src: V) {
        let fields: Vec<_> = self.fields.range((src, 0)..=(src, u32::MAX)).map(|(&(_, i), &v)| (i, v)).collect();
        for (i, v) in fields {
            let f = self.field(dst, i);
            s.put(f, Lin::var(s.read(v)));
            self.copy_fields(s, f, v);
        }
    }

    fn condition(&mut self, s: &mut Flow, discr: &Operand, yes: bool) -> Option<Test> {
        let v = self.read(s, discr)?;
        let test = v.var.and_then(|x| s.tests.get(&x).copied()).unwrap_or((v, Cmp::Ne, Lin::constant(0)));
        Some(if yes { test } else { invert(test) })
    }

    fn safe(&mut self, s: &mut Flow, msg: &AssertKind, cond: &Operand, expected: bool) -> Option<bool> {
        use AssertKind::*;
        Some(match msg {
            BoundsCheck { index, len } => {
                let test = (self.read(s, index)?, Cmp::Lt, self.read(s, len)?);
                s.proves(test)
            }
            // The diagnostic operand is the dividend. The condition checks the divisor.
            DivisionByZero(_) | RemainderByZero(_) => {
                let test = self.condition(s, cond, expected)?;
                s.proves(test)
            }
            Overflow(op, a, b) => {
                let ty = operand_ty(self.body, self.tcx, a)?;
                let iv = self.bounds(ty)?;
                let (l, r) = (self.read(s, a)?, self.read(s, b)?);
                match op {
                    BinOp::Div | BinOp::Rem => iv.lo >= 0 || s.proves((l, Cmp::Ne, Lin::constant(iv.lo))) || s.proves((r, Cmp::Ne, Lin::constant(-1))),
                    BinOp::Shl | BinOp::Shr => {
                        let TyKind::Int(p) = *self.tcx.tys.kind(ty) else { return None };
                        s.proves((r, Cmp::Ge, Lin::constant(0))) && s.proves((r, Cmp::Lt, Lin::constant((self.tcx.tys.int_info(p).0 * 8).into())))
                    }
                    _ => {
                        let value = self.arithmetic(s, *op, l, r)?;
                        self.fits(s, value, ty)
                    }
                }
            }
            OverflowNeg(a) => {
                let iv = self.bounds(operand_ty(self.body, self.tcx, a)?)?;
                let a = self.read(s, a)?;
                s.proves((a, Cmp::Ne, Lin::constant(iv.lo)))
            }
            _ => false,
        })
    }

    /// What a passed check says of the values after it. Nothing for an overflow check, which a
    /// release build may leave out.
    fn passed(&mut self, s: &mut Flow, msg: &AssertKind, cond: &Operand, expected: bool) -> Option<Test> {
        match msg {
            AssertKind::BoundsCheck { index, len } => Some((self.read(s, index)?, Cmp::Lt, self.read(s, len)?)),
            AssertKind::DivisionByZero(_) | AssertKind::RemainderByZero(_) => self.condition(s, cond, expected),
            _ => None,
        }
    }

    fn resolve(&mut self, s: &mut Flow, bind: &Bindings, p: &CPlace, boolean: bool) -> Option<Lin> {
        let (mut value, mut ty) = if let Some(&v) = bind.values.get(&p.root) { v } else {
            let (bits, t) = named_const(self.prog, self.tcx, self.env, bind.def, &p.root)?;
            (self.scalar(t, bits)?, t)
        };
        // a parameter whose struct this body does not follow
        if self.unique_struct(ty).is_some() && value.var.is_some_and(|v| self.lost.contains(&v)) { return None; }
        for name in &p.fields {
            if let Some(t) = self.target(ty) { ty = t; }
            let TyKind::Adt(d, args, _) = *self.tcx.tys.kind(ty) else { return None };
            let adt = self.tcx.adts.get(&d)?;
            if adt.is_union || adt.is_enum() { return None; }
            let i = adt.variants.first()?.fields.iter().position(|f| self.prog.syms.str(f.name) == name)? as u32;
            ty = self.tcx.field_ty(self.prog, self.env, d, 0, i, self.tcx.tys.list(args));
            value = Lin::var(s.read(self.field(value.var?, i)));
        }
        if p.len && self.collection(ty) {
            value = Lin::var(s.read(self.field(value.var?, LEN)));
            ty = self.tcx.tys.usize_;
        } else if p.len {
            if let TyKind::Ref(_, t, _) = *self.tcx.tys.kind(ty) { ty = t; }
            if !self.sequence(ty) || boolean { return None; }
        } else if boolean {
            if ty != self.tcx.tys.bool_ { return None; }
        } else if !matches!(self.tcx.tys.kind(ty), TyKind::Int(_)) { return None; }
        let bounds = self.bounds(ty)?;
        if let Some(v) = value.var { s.ranges.meet_interval(v, bounds); }
        Some(value)
    }

    fn expr(&mut self, s: &mut Flow, bind: &Bindings, e: &CExpr) -> Option<Lin> {
        use CExpr::*;
        let constant = |k: i128| (k.unsigned_abs() <= u64::MAX as u128).then_some(Lin::constant(k));
        let (op, a, b) = match e {
            Place(p) => return self.resolve(s, bind, p, false),
            Int(k) => return constant(*k),
            Add(a, b) | Sub(a, b) | Mul(a, b) => {
                let op = if matches!(e, Add(..)) { BinOp::Add } else if matches!(e, Sub(..)) { BinOp::Sub } else { BinOp::Mul };
                (op, self.expr(s, bind, a)?, self.expr(s, bind, b)?)
            }
            MulConst(a, k) => (BinOp::Mul, self.expr(s, bind, a)?, constant(*k)?),
            DivConst(a, k) => (BinOp::Div, self.expr(s, bind, a)?, constant(*k)?),
            RemConst(a, k) => (BinOp::Rem, self.expr(s, bind, a)?, constant(*k)?),
            AndConst(a, k) => (BinOp::BitAnd, self.expr(s, bind, a)?, constant(*k)?),
            ShrConst(a, k) if *k < 128 => (BinOp::Shr, self.expr(s, bind, a)?, constant((*k).into())?),
            _ => return None,
        };
        if matches!(op, BinOp::Div | BinOp::Rem) && !s.proves((a, Cmp::Ge, Lin::constant(0))) { return None; }
        Some(Lin::var(self.arithmetic(s, op, a, b)?))
    }

    fn atom(&mut self, s: &mut Flow, bind: &Bindings, a: &CAtom) -> Option<Test> {
        match a {
            CAtom::Bool(p, flag) => Some((self.resolve(s, bind, p, true)?, Cmp::Eq, Lin::constant(*flag as i128))),
            CAtom::Cmp(l, op, r) => {
                let op = match op {
                    CRel::Lt => Cmp::Lt, CRel::Le => Cmp::Le, CRel::Eq => Cmp::Eq,
                    CRel::Ne => Cmp::Ne, CRel::Ge => Cmp::Ge, CRel::Gt => Cmp::Gt,
                };
                Some((self.expr(s, bind, l)?, op, self.expr(s, bind, r)?))
            }
        }
    }

    fn predicate(&mut self, s: &mut Flow, c: &Contract, bind: &Bindings, assume: bool) -> Option<Result<(), String>> {
        let mut bind = bind.clone();
        let mut variant = None;
        if let Some(name) = c.ret_name() {
            let (mut val, mut ty) = bind.ret?;
            if matches!(c.binder, CBinder::Some(_) | CBinder::Ok(_)) {
                let item = if matches!(c.binder, CBinder::Some(_)) { LangItem::OptionSome } else { LangItem::ResultOk };
                let known = self.variant(ty, item)?;
                let v = val.var?;
                s.ranges.meet_interval(v, Interval::new(0, 1));
                variant = Some((v, known.tag));
                ty = self.payload_ty(ty, known)?;
                val = Lin::var(s.read(self.field(v, known.payload())));
            }
            if bind.values.insert(name.into(), (val, ty)).is_some() { return None; }
        }
        let mut failure = None;
        for clause in &c.clauses {
            let mut proof;
            let state = if assume { &mut *s } else {
                proof = s.clone();
                if let Some((v, tag)) = variant { proof.assume((Lin::var(v), Cmp::Eq, Lin::constant(tag))); }
                &mut proof
            };
            let mut guard = None;
            if let Some(g) = &clause.guard {
                let test = self.atom(state, &bind, g)?;
                if !assume { state.assume(test); }
                else if !state.proves(test) { guard = Some(test); }
            }
            let test = self.atom(state, &bind, &clause.atom)?;
            if assume {
                if let Some(g) = guard {
                    if variant.is_none() { state.guarded.push((g, test)); }
                } else if let Some((tag, value)) = variant {
                    state.on_variant(tag, value, test);
                } else {
                    state.assume(test);
                    if let CAtom::Cmp(CExpr::RemConst(a, k), CRel::Eq, CExpr::Int(r)) = &clause.atom {
                        if let Some(v) = self.expr(state, &bind, a)?.var {
                            if *r >= 0 && *r < *k { state.ranges.assume_congruent(v, Congruence::new(*k as u64, *r as u64)); }
                        }
                    }
                }
            } else if !state.proves(test) && failure.is_none() {
                failure = Some(format!("need `{}`; {}", clause.atom, known(state, &clause.atom, test)));
            }
        }
        Some(failure.map_or(Ok(()), Err))
    }

    fn check(&mut self, s: &mut Flow, bind: &Bindings, c: &Contract, pos: u32, assume: bool, out: &mut BodyContractSummary) -> bool {
        // Predicate lowering is transactional. A rejected clause cannot leave an assumption.
        let mut next = s.clone();
        match self.predicate(&mut next, c, bind, assume) {
            Some(Ok(())) => { if assume { *s = next; } true }
            result => {
                let code = match (result.is_none(), c.kind) {
                    (true, _) => "E9005",
                    (_, ContractKind::Requires) => "E9003",
                    (_, ContractKind::Ensures) => "E9004",
                };
                let why = if result.is_none() { "unsupported" } else { "unproven" };
                out.error(self.prog, self.owner, pos, code, format!("{why} `{c}` for `{}`", self.prog.def_path(bind.def)));
                if let Some(Err(note)) = result { out.diagnostics.last_mut().unwrap().notes.push(note); }
                false
            }
        }
    }

    fn bindings(&self, d: DefId, args: Option<&[TyId]>, values: &[Lin], ret: Option<Lin>) -> Bindings {
        let mut bind = Bindings { def: d, values: BTreeMap::new(), ret: None };
        let def = self.prog.def(d);
        let file = &self.prog.files[def.file as usize];
        let crate::ast::ItemKind::Fn(sig, ..) = file.ast.item(def.item).kind else { return bind };
        let Some(types) = self.tcx.fn_sig(self.prog, d) else { return bind };
        let sig = file.ast.fn_sig(sig);
        let mut actuals = types.params(&self.tcx.tys).iter().zip(values);
        if sig.self_param.is_some() {
            if let Some((&ty, &v)) = actuals.next() { bind.values.insert("self".into(), (v, ty)); }
        }
        for (p, (&ty, &v)) in file.ast.list(sig.params).iter().zip(actuals) {
            if let crate::ast::Pat::Ident { name, by_ref: false, sub, .. } = file.ast.pat(p.pat) {
                if sub.get().is_none() { bind.values.insert(file.text(*name).into(), (v, ty)); }
            }
        }
        let generics = self.tcx.item_generic_env(self.prog, d);
        for &(i, _, _) in &generics.consts {
            let name = self.prog.syms.str(generics.names[i as usize]);
            let resolved = match args {
                None if d == self.owner => self.constants.get(&i).map(|&(v, ty)| (Lin::var(v), ty)),
                None => None,
                Some(args) => args.get(i as usize).and_then(|&arg| {
                    let TyKind::Const(c) = *self.tcx.tys.kind(arg) else { return None };
                    match self.tcx.tys.const_kind(c) {
                        crate::consts::ConstKind::Param(p) => self.constants.get(&p.index).map(|&(v, ty)| (Lin::var(v), ty)),
                        crate::consts::ConstKind::Value(v) => {
                            let leaf = v.valtree.try_to_leaf(&self.tcx.tys)?;
                            Some((self.scalar(v.ty, leaf.to_bits(leaf.size()))?, v.ty))
                        }
                        _ => None,
                    }
                }),
            };
            // An unresolved parameter shadows a module constant of the same name.
            bind.values.insert(name.into(), resolved.unwrap_or((Lin::constant(0), self.tcx.tys.error)));
        }
        bind.ret = ret.map(|r| (r, types.ret));
        bind
    }

    fn call(&mut self, s: &mut Flow, func: &Operand, args: &[Operand], dest: Option<Place>, pos: u32, out: &mut BodyContractSummary) {
        let callee = operand_ty(self.body, self.tcx, func).and_then(|ty| match *self.tcx.tys.kind(ty) {
            TyKind::FnDef(d, substs, _) => Some((d, substs)),
            _ => None,
        });
        let result = self.temp(s);
        // an index or a slice taken from a `Vec` reaches its elements only
        let elements = callee.is_some_and(|(d, substs)| std_specs::reaches_elements(self.prog, self.tcx, d, self.tcx.tys.list(substs)));
        let keep = args.first().filter(|_| elements).and_then(|arg| match arg { Operand::Move(p) | Operand::Copy(p) => Some(p.local), _ => None });
        let at = self.body.basic_blocks[self.block].statements.len();
        let call = self.calls.get(&self.block).cloned();
        if call.is_none() { self.release(s, at, keep); }
        if let Some(Call { def: d, args: substs, contracts, digest }) = call {
            let mut actual = Vec::with_capacity(args.len());
            for arg in args {
                let value = self.lent(arg).map(Lin::var).or_else(|| self.read(s, arg));
                actual.push(value.unwrap_or_else(|| Lin::var(self.temp(s))));
            }
            let mut bind = self.bindings(d, Some(&substs), &actual, Some(Lin::var(result)));
            let mut ok = true;
            for (_, c) in &contracts {
                if c.kind == ContractKind::Requires { ok &= self.check(s, &bind, c, pos, false, out); }
            }
            self.release(s, at, keep);
            // an `ensures` sees the struct as the call leaves it, unless something still borrows it
            let types: Vec<_> = args.iter().map(|arg| operand_ty(self.body, self.tcx, arg)).collect();
            let kept = |tcx: &Tcx, i: usize| dest.and_then(|p| p.ty(self.body, tcx)).is_none_or(|t| holds_borrow(tcx, t.ty))
                || types.iter().enumerate().any(|(j, t)| j != i && t.is_none_or(|t| holds_borrow(tcx, pointee(tcx, t).unwrap_or(t))));
            let lost: Vec<_> = types.iter().enumerate().filter(|(i, t)| t.is_some_and(|t| matches!(self.tcx.tys.kind(t), TyKind::Ref(true, ..))
                && self.unique_struct(t).is_some()) && kept(self.tcx, *i)).map(|(i, _)| actual[i].var).collect();
            for v in lost {
                let unknown = Lin::var(self.temp(s));
                for (value, _) in bind.values.values_mut() { if v.is_some() && value.var == v { *value = unknown; } }
            }
            if ok {
                for (_, c) in &contracts {
                    if c.kind == ContractKind::Ensures {
                        let parent = self.prog.def(d).parent;
                        let inherited = parent != crate::program::NO_DEF && self.prog.def(parent).kind == crate::program::DefKind::Trait;
                        if !inherited && crate::borrowck::body::CheckedBody::item(self.prog, d).is_none() {
                            out.error(self.prog, self.owner, pos, "E9005", "cannot assume a postcondition without an implementation".into());
                            ok = false;
                        } else { ok &= self.check(s, &bind, c, pos, true, out); }
                    }
                }
            }
            if ok {
                match digest {
                    Some(digest) => {
                        out.verified_calls.push((self.index, self.block as u32, d, text_digest(&contracts)));
                        out.call_digests.push(digest);
                    }
                    None => out.error(self.prog, self.owner, pos, "E9005", format!("a contract of `{}` has no canonical form", self.prog.def_path(d))),
                }
            }
        }
        let Some(p) = dest else { return };
        if let (Some((d, substs)), Some(ty)) = (callee, p.ty(self.body, self.tcx)) {
            let substs = self.tcx.tys.list(substs);
            if self.builtin(s, d, substs, args, result, ty.ty) == Some(true) {
                out.discharged_asserts.push((self.index, self.block as u32));
            }
        }
        let Some(dst) = self.destination(s, p) else { return };
        self.forget(s, dst);
        s.put(dst, Lin::var(result));
        self.copy_fields(s, dst, result);
    }

    pub(super) fn transfer(&mut self, i: usize, mut s: Flow, params: &[Lin], out: &mut BodyContractSummary) -> Vec<(usize, Flow)> {
        self.block = i;
        self.next = 0;
        let body = self.body;
        let block = &body.basic_blocks[i];
        for (at, stmt) in block.statements.iter().enumerate() {
            self.release(&mut s, at, None);
            self.statement(&mut s, &stmt.kind);
        }
        let Some(term) = &block.terminator else { return vec![] };
        if !matches!(term.kind, Term::Call(_) | Term::TailCall(_)) { self.release(&mut s, block.statements.len(), None); }
        let pos = term.source_info.span.lo;
        match &term.kind {
            Term::Assert(id) => {
                let mir::AssertTerm { msg, cond, expected, .. } = &body.arena[*id];
                if self.safe(&mut s, msg, cond, *expected) == Some(true) { out.discharged_asserts.push((self.index, i as u32)); }
                else if let Some(fact) = self.passed(&mut s, msg, cond, *expected) { s.assume(fact); }
            }
            Term::Call(id) => {
                let mir::CallTerm { func, args, destination, .. } = &body.arena[*id];
                self.call(&mut s, func, &body.arena[*args], Some(*destination), pos, out);
            }
            Term::TailCall(id) => {
                let mir::TailCallTerm { func, args, .. } = &body.arena[*id];
                self.call(&mut s, func, &body.arena[*args], None, pos, out);
                if self.own.iter().any(|(_, _, c)| c.kind == ContractKind::Ensures) { out.unavailable(self.index); }
            }
            Term::Return if !self.own.is_empty() => {
                for (d, _, c) in self.own.clone() {
                    if c.kind != ContractKind::Ensures { continue; }
                    let bind = self.bindings(d, None, params, Some(Lin::var(s.read(V(0)))));
                    self.check(&mut s, &bind, &c, pos, false, out);
                }
            }
            Term::SwitchInt { discr, targets } => {
                let targets = body.arena[*targets];
                let mut edges = Vec::new();
                let mut rest = s.clone();
                let boolean = operand_ty(self.body, self.tcx, discr) == Some(self.tcx.tys.bool_);
                for (&bits, target) in body.arena[targets.values].iter().zip(&body.arena[targets.targets]) {
                    let mut edge = s.clone();
                    let test = if boolean { self.condition(&mut s, discr, bits != 0) } else {
                        self.read(&mut s, discr).zip(operand_ty(self.body, self.tcx, discr).and_then(|ty| self.scalar(ty, bits)))
                            .map(|(l, r)| (l, Cmp::Eq, r))
                    };
                    if let Some(t) = test { edge.assume(t); rest.assume(invert(t)); }
                    edges.push((target.0 as usize, edge));
                }
                edges.push((targets.otherwise.0 as usize, rest));
                return edges;
            }
            Term::FalseEdge { real_target, .. } => return vec![(real_target.0 as usize, s)],
            Term::Yield(id) => self.forget(&mut s, V(body.arena[*id].resume_arg.local.0)),
            _ => {}
        }
        simplify::successors(&body.arena, &term.kind).filter(|b| !self.body.basic_blocks[b.0 as usize].is_cleanup)
            .map(|b| (b.0 as usize, s.clone())).collect()
    }
}

/// What O3 compares with the declaration it reads (`jit/optimize.rs` `contracts::digest`). It
/// tells spellings apart, not meanings: `call_digests` holds the contract's identity.
fn text_digest(contracts: &[(u32, Contract)]) -> [u8; 32] {
    crate::sha256::sha256(contracts.iter().map(|(_, c)| c.to_string()).collect::<Vec<_>>().join("\n").as_bytes())
}

/// What the state says of the two sides of `atom`, in the predicate's own words.
fn known(s: &Flow, atom: &CAtom, (a, _, b): Test) -> String {
    let CAtom::Cmp(l, _, r) = atom else { return format!("nothing is known of `{atom}`") };
    let end = |x: i128| crate::range_domain::NEG_INF < x && x < crate::range_domain::POS_INF;
    let range = |l: Lin| l.var.map_or(Interval::constant(l.k), |v| s.ranges.interval(v));
    let (x, y) = (range(a), range(b));
    let plus = |e: &CExpr, k: i128| match k { 0 => e.to_string(), k if k < 0 => format!("{e} - {}", -k), k => format!("{e} + {k}") };
    let mut facts = Vec::new();
    // a bound on the difference that says more than the two ranges do
    let up = s.ranges.upper(a, b).min(s.ranges.linear_upper(a, b));
    let down = s.ranges.upper(b, a).min(s.ranges.linear_upper(b, a));
    if a.var.is_some() && b.var.is_some() {
        if end(up) && end(down) && up == -down { facts.push(format!("`{l} == {}`", plus(r, up))); }
        else {
            if end(up) && up < x.hi - y.lo { facts.push(format!("`{l} <= {}`", plus(r, up))); }
            if end(down) && down < y.hi - x.lo { facts.push(format!("`{l} >= {}`", plus(r, -down))); }
        }
    }
    for (e, i) in [(l, x), (r, y)] {
        if matches!(e, CExpr::Int(_)) { continue; }
        match i.as_const() {
            Some(k) => facts.push(format!("`{e} == {k}`")),
            None => {
                // the ends of a machine type are no news, nor is one off the end of a length
                let news = |x: i128| x != 0 && x.unsigned_abs() < i64::MAX as u128 - 1
                    && ![8, 16, 32].iter().any(|&b| [true, false].iter().any(|&signed| { let t = Interval::of_int(b, signed); x == t.lo || x == t.hi }));
                if news(i.lo) { facts.push(format!("`{e} >= {}`", i.lo)); }
                if news(i.hi) { facts.push(format!("`{e} <= {}`", i.hi)); }
            }
        }
    }
    if facts.is_empty() { format!("nothing known relates `{l}` and `{r}`") } else { format!("known {}", facts.join(", ")) }
}

#[derive(Clone)]
struct Bindings {
    def: DefId,
    values: BTreeMap<String, (Lin, TyId)>,
    ret: Option<(Lin, TyId)>,
}

pub(crate) fn prove(prog: &Program, tcx: &Tcx, checked: &crate::typeck::Body, body: &Body, index: u32, summary: &mut BodyContractSummary) -> HashSet<usize> {
    let owner = checked.def;
    let contracts = has_contracts(prog);
    let mut own = Vec::new();
    let trait_item = prog.trait_item_def_id.get(&owner).copied();
    if contracts && index == 0 {
        // Bind an inherited predicate by argument position, even when the
        // implementation names its parameters differently.
        if let Some(d) = trait_item {
            let item = prog.def(owner);
            let pos = prog.files[item.file as usize].ast.item(item.item).lo;
            own.extend(fn_contracts(prog, d).into_iter().map(|(_, c)| (d, pos, c)));
        }
        own.extend(fn_contracts(prog, owner).into_iter().map(|(pos, c)| (owner, pos, c)));
    }
    let env = TypingEnv { limit: crate::tcx::RecursionLimit::for_item(prog, owner),
        param_env: checked.param_env.unwrap_or_default(), mode: crate::tcx::TypingMode::borrowck(tcx, prog, owner) };
    let mut calls = HashMap::default();
    // assertions, or std calls whose panic a proof can rule out
    let mut assertions = false;
    let mut exposed = HashSet::default();
    for (i, b) in body.basic_blocks.iter().enumerate() {
        for st in &b.statements {
            let StatementKind::Assign(_, rv) = st.kind else { continue };
            if let Rvalue::Ref(_, mir::BorrowKind::Mut { .. }, p) | Rvalue::RawPtr(mir::RawPtrKind::Mut | mir::RawPtrKind::Const, p) = &body.arena[rv] {
                if !matches!(p.elems(&body.arena.projs).first(), Some(PlaceElem::Deref)) { exposed.insert(V(p.local.0)); }
            }
        }
        let Some(term) = &b.terminator else { continue };
        match term.kind {
            Term::Assert(_) => assertions = true,
            Term::Call(_) | Term::TailCall(_) => {
                let Some((func, _)) = term.callee(&body.arena) else { continue };
                let Some(t) = operand_ty(body, tcx, func) else { continue };
                if let TyKind::FnDef(mut d, args, _) = *tcx.tys.kind(t) {
                    assertions |= std_specs::may_discharge(prog, tcx, d);
                    if !contracts { continue; }
                    let mut substs = None;
                    let parent = prog.def(d).parent;
                    if parent != crate::program::NO_DEF && prog.def(parent).kind == crate::program::DefKind::Trait
                        && fn_contracts(prog, d).is_empty() {
                        if let Ok(instance) = tcx.resolve_instance_raw(prog, env, d, tcx.tys.list(args)) {
                            if let crate::instance::InstanceKind::Item(item) = instance.def {
                                d = item;
                                substs = Some(instance.compact_args(tcx));
                            }
                        }
                    }
                    if let Some(&decl) = prog.trait_item_def_id.get(&d) {
                        if !fn_contracts(prog, decl).is_empty() { d = decl; }
                    }
                    let attrs = fn_contracts(prog, d);
                    if !attrs.is_empty() {
                        let digest = contract_digest(prog, tcx, env, d, &attrs);
                        calls.insert(i, Call { def: d, args: substs.unwrap_or_else(|| tcx.tys.list(args).to_vec()), contracts: attrs, digest });
                    }
                }
            }
            _ => {}
        }
    }
    if own.is_empty() && calls.is_empty() && !assertions { return HashSet::default(); }
    let iterators = if exposed.is_empty() { HashSet::default() } else { crate::effects::stable_iterators(prog, tcx, body) };
    for iter in &iterators { exposed.remove(&V(iter.0)); }
    let n = body.basic_blocks.len();
    let mut p = Proof { prog, tcx, env,
        body, owner, index, own, calls, constants: HashMap::default(), fields: BTreeMap::new(), scratch: vec![Vec::new(); n + 1],
        block: n, next: 0, count: body.local_decls.len() as u32, exposed, iterators, unique: Unique::default(), lost: HashSet::default(), split: false, live: Vec::new(), rooted: Vec::new() };
    let borrows = (0..p.count).map(Local).filter(|&x| !p.exposed(x) && p.unique_struct(body.local_decls.ty(x)).is_some()).collect();
    p.unique = Unique::new(body, borrows);
    let mut start = Flow::default();
    for i in 0..p.count {
        if let Some(bounds) = p.bounds(body.local_decls.ty(Local(i))) { start.ranges.declare(V(i), bounds); }
    }
    if !p.own.is_empty() || !p.calls.is_empty() {
        let generics = tcx.item_generic_env(prog, owner);
        let state = crate::tcx::EvalState::new();
        let cx = crate::tcx::EvalCx::new(prog, tcx, env, &state);
        for &(i, file, ast_ty) in &generics.consts {
            let ty = tcx.lower_ty(&cx, prog, file, prog.def(owner).scope, &generics, ast_ty);
            if let Some(bounds) = p.bounds(ty) {
                let v = p.temp(&mut start);
                start.ranges.declare(v, bounds);
                p.constants.insert(i, (v, ty));
            }
        }
    }
    let mut params = vec![];
    if !p.own.is_empty() {
        for i in 1..=body.arg_count {
            // a contract reads a `&mut` parameter's struct as it is at that point
            let x = Local(i as u32);
            if p.unique_struct(body.local_decls.ty(x)).is_some() {
                let replaced = body.basic_blocks.iter().any(|b| b.statements.iter().any(|st| matches!(&st.kind, StatementKind::Assign(dst, _) if *dst == Place::local(x)))
                    || matches!(b.terminator.as_ref().map(|t| &t.kind), Some(Term::Call(id)) if body.arena[*id].destination == Place::local(x)));
                if replaced || !p.unique.roots.contains(&x) { p.lost.insert(V(x.0)); }
                params.push(Lin::var(V(x.0)));
                continue;
            }
            let snapshot = p.temp(&mut start);
            start.ranges.assign_copy(snapshot, V(i));
            start.copies.insert(V(i), snapshot);
            params.push(Lin::var(snapshot));
        }
        for (d, pos, c) in p.own.clone() {
            if c.kind == ContractKind::Requires {
                let bind = p.bindings(d, None, &params, None);
                // An implementation cannot strengthen a trait precondition:
                // dynamic callers only know the declaration.
                let assume = trait_item.is_none() || d != owner;
                p.check(&mut start, &bind, &c, pos, assume, summary);
            } else {
                // Check names and types even in functions with no reachable return.
                let returns = p.bindings(d, None, &params, Some(Lin::var(V(0))));
                if p.predicate(&mut start.clone(), &c, &returns, false).is_none() {
                    summary.error(prog, owner, pos, "E9005", format!("unsupported predicate `{c}`"));
                    p.own.retain(|(decl, at, pred)| (*decl, *at) != (d, pos) || *pred != c);
                }
            }
        }
    }
    let order = simplify::reverse_postorder(body);
    let mut rank = vec![0; n];
    for (r, bb) in order.iter().enumerate() { rank[bb.0 as usize] = r; }
    // A shared return block often joins Some and None (or Ok and Err).
    // Preserve the payload only on the arm that actually constructs it.
    p.split = p.own.iter().any(|(_, _, c)| matches!(c.binder, CBinder::Ok(_) | CBinder::Some(_)));
    // The earliest block a jump back from this rank or a later one reaches: a block ranked before
    // both is never entered again.
    let mut reentry = vec![usize::MAX; order.len() + 1];
    let mut head = vec![false; order.len()];
    for (r, bb) in order.iter().enumerate().rev() {
        reentry[r] = reentry[r + 1];
        for b in body.basic_blocks[bb.0 as usize].terminator.as_ref().into_iter().flat_map(|t| simplify::successors(&body.arena, &t.kind)) {
            let to = rank[b.0 as usize];
            if to <= r { head[to] = true; reentry[r] = reentry[r].min(to); }
        }
    }
    let analysis = MaybeLiveLocals::new(body);
    let liveness = iterate_to_fixpoint(body, &analysis);
    let mut cursor = liveness.cursor();
    p.live = (0..n).map(|b| { cursor.seek_to_block_start(mir::BasicBlock(b as u32)); cursor.get().clone() }).collect();
    p.rooted = params.iter().filter_map(|l| l.var).chain(p.constants.values().map(|c| c.0)).collect();
    // the states the loop proofs start from
    let mut heads = BTreeMap::new();
    let mut pending = BTreeSet::from([(rank[0], None)]);
    let mut entry = BTreeMap::from([((rank[0], None), start)]);
    let mut results = BTreeMap::new();
    while let Some((r, tag)) = pending.pop_first() {
        let i = order[r].0 as usize;
        let kept = entry.split_off(&(r.min(reentry[r]), None));
        let done = std::mem::replace(&mut entry, kept);
        if contracts { heads.extend(done.into_iter().filter(|((r, _), _)| head[*r]).map(|((r, tag), s)| ((order[r].0 as usize, tag), s))); }
        let state = if reentry[r] > r { entry.remove(&(r, tag)) } else { entry.get(&(r, tag)).cloned() }.unwrap();
        let mut result = BodyContractSummary::default();
        for (j, mut edge) in p.transfer(i, state, &params, &mut result) {
            if edge.ranges.is_bottom() { continue; }
            p.enter(&mut edge, j);
            let key = p.key(&edge);
            let changed = match entry.get_mut(&(rank[j], key)) {
                Some(old) => old.merge(&edge, rank[j] <= r),
                None => { entry.insert((rank[j], key), edge); true }
            };
            if changed { pending.insert((rank[j], key)); }
        }
        results.insert((i, tag), result);
        #[cfg(test)]
        WORK.with(|w| {
            let held = entry.values().map(|f| f.ranges.facts() + f.tests.len() + f.copies.len() + f.origins.len() + f.guarded.len()).sum();
            w.set((w.get().0 + 1, w.get().1.max(held)));
        });
    }
    if contracts {
        heads.extend(entry.into_iter().filter(|((r, _), _)| head[*r]).map(|((r, tag), s)| ((order[r].0 as usize, tag), s)));
        summary.bounded_loops.extend(super::shrink::bounded(&mut p, body, &order, &rank, &heads, &params).into_iter().map(|head| (index, head)));
    }
    let mut safe = HashSet::default();
    let mut failed = HashSet::default();
    for ((i, _), mut result) in results {
        if result.discharged_asserts.is_empty() { failed.insert(i); }
        if let Some(i) = result.unavailable { summary.unavailable(i); }
        safe.extend(result.discharged_asserts.iter().map(|&(_, i)| i as usize));

        summary.verified_calls.append(&mut result.verified_calls);
        summary.call_digests.append(&mut result.call_digests);
        summary.diagnostics.append(&mut result.diagnostics);
    }
    safe.retain(|i| !failed.contains(i));
    let mut sites: Vec<_> = safe.iter().map(|&i| (index, i as u32)).collect();
    sites.sort();
    summary.discharged_asserts.extend(sites);
    safe
}
