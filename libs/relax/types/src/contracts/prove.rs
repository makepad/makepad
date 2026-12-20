//! Forward interpretation over normal MIR edges. Collect obligations only from
//! the fixed point: facts in a first loop iteration need not hold on re-entry.
use super::*;
use crate::fxhash::{HashMap, HashSet};
use crate::lang_items::LangItem;
use crate::mir::{self, transform::simplify, AssertKind, BinOp, Body, Local, Operand, Place, PlaceElem, Rvalue, StatementKind, TerminatorKind as Term};
use crate::range_domain::{Cmp, Congruence, Interval, Lin, ProveResult::Proven, RangeState, VarId as V};
use crate::tcx::{Tcx, TypingEnv};
use crate::types::{TyId, TyKind};
use std::collections::{BTreeMap, BTreeSet};

type Test = (Lin, Cmp, Lin);

#[derive(Clone, Default, PartialEq, Eq)]
struct Flow {
    ranges: RangeState,
    tests: BTreeMap<V, Test>,
    // Equal copies, so exact equations can name the same factor through MIR temporaries.
    copies: BTreeMap<V, V>,
    // Implications, including facts enabled by an Option/Result discriminant.
    guarded: Vec<(Test, Test)>,
}

impl Flow {
    fn read(&self, x: V) -> V { self.copies.get(&x).copied().unwrap_or(x) }

    fn kill(&mut self, x: V) {
        self.ranges.kill(x);
        let valid = |&(a, _, b): &Test| a.var != Some(x) && b.var != Some(x);
        self.tests.retain(|&v, t| v != x && valid(t));
        self.copies.retain(|&v, a| v != x && *a != x);
        self.guarded.retain(|(guard, t)| valid(guard) && valid(t));
    }

    fn put(&mut self, dst: V, value: Lin) {
        match value.var {
            None => { self.kill(dst); self.ranges.assign_const(dst, value.k); }
            Some(x) if x != dst => {
                self.kill(dst);
                self.ranges.assign_copy(dst, x);
                self.copies.insert(dst, self.read(x));
                if let Some(&test) = self.tests.get(&x) { self.tests.insert(dst, test); }
            }
            _ => {}
        }
    }

    fn proves(&self, (a, cmp, b): Test) -> bool {
        self.ranges.prove_cmp(a, cmp, b) == Proven
    }

    fn assume(&mut self, (a, cmp, b): Test) {
        self.ranges.assume(a, cmp, b);
        for &(guard, (l, op, r)) in &self.guarded {
            if self.proves(guard) { self.ranges.assume(l, op, r); }
        }
    }

    fn on_variant(&mut self, tag: V, variant: i128, fact: Test) {
        self.guarded.push(((Lin::var(tag), Cmp::Eq, Lin::constant(variant)), fact));
    }

    fn merge(&mut self, other: &Self, back: bool) -> bool {
        let join = self.ranges.join(&other.ranges);
        let ranges = if back { self.ranges.widen(&join) } else { join };
        let mut changed = ranges != self.ranges;
        self.ranges = ranges;
        let old = self.tests.len() + self.copies.len() + self.guarded.len();
        self.tests.retain(|v, t| other.tests.get(v) == Some(t));
        self.copies.retain(|v, x| other.copies.get(v) == Some(x));
        self.guarded.retain(|g| other.guarded.contains(g));
        changed |= old != self.tests.len() + self.copies.len() + self.guarded.len();
        changed
    }
}

struct Proof<'a> {
    prog: &'a Program,
    tcx: &'a Tcx,
    env: TypingEnv,
    body: &'a Body,
    owner: DefId,
    index: u32,
    own: Vec<(DefId, u32, Contract)>,
    calls: HashMap<usize, (DefId, Vec<TyId>, Vec<(u32, Contract)>)>,
    constants: HashMap<u32, (V, TyId)>,
    fields: BTreeMap<(V, u32), V>,
    // Temporary identities are stable across iterations of the same block.
    scratch: Vec<Vec<V>>,
    block: usize,
    next: usize,
    count: u32,
    exposed: HashSet<V>,
    iterators: HashSet<Local>,
}

fn cmp(op: BinOp) -> Option<Cmp> {
    Some(match op {
        BinOp::Eq => Cmp::Eq, BinOp::Ne => Cmp::Ne, BinOp::Lt => Cmp::Lt,
        BinOp::Le => Cmp::Le, BinOp::Gt => Cmp::Gt, BinOp::Ge => Cmp::Ge,
        _ => return None,
    })
}

fn invert((a, op, b): Test) -> Test { (a, op.negate(), b) }

fn operand_ty(body: &Body, tcx: &Tcx, op: &Operand) -> Option<TyId> {
    match op {
        Operand::Copy(p) | Operand::Move(p) => Some(p.ty(body, tcx)?.ty),
        Operand::Constant(c) => Some(c.const_.ty(&tcx.tys)),
        Operand::RuntimeChecks(_) => None,
    }
}

impl Proof<'_> {
    fn field(&mut self, x: V, field: u32) -> V {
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

    fn bounds(&self, ty: TyId) -> Option<Interval> {
        match *self.tcx.tys.kind(ty) {
            TyKind::Int(p) => {
                let (size, signed) = self.tcx.tys.int_info(p);
                (size <= 8).then(|| Interval::of_int(size * 8, signed))
            }
            TyKind::Bool => Some(Interval::new(0, 1)),
            TyKind::Array(_, n) => Some(n.try_to_target_usize(&self.tcx.tys)
                .map_or_else(|| self.bounds(self.tcx.tys.usize_).unwrap(), |n| Interval::constant(n.into()))),
            TyKind::Str | TyKind::Slice(_) => self.bounds(self.tcx.tys.usize_),
            TyKind::Ref(_, t, _) | TyKind::Ptr(_, t) if self.sequence(t) => self.bounds(t),
            _ => None,
        }
    }

    fn sequence(&self, ty: TyId) -> bool {
        matches!(self.tcx.tys.kind(ty), TyKind::Slice(_) | TyKind::Str | TyKind::Array(..))
    }

    fn shared_struct(&self, ty: TyId) -> Option<TyId> {
        let TyKind::Ref(false, t, _) = *self.tcx.tys.kind(ty) else { return None };
        (matches!(self.tcx.tys.kind(t), TyKind::Adt(..)) && self.tcx.is_freeze(self.prog, self.env, t)).then_some(t)
    }

    fn scalar(&self, ty: TyId, bits: u128) -> Option<Lin> {
        let i = self.bounds(ty)?;
        let value = if i.lo < 0 && bits > i.hi as u128 { bits as i128 + 2 * i.lo } else { bits as i128 };
        i.contains(value).then_some(Lin::constant(value))
    }

    fn place(&mut self, s: &Flow, p: Place) -> Option<V> {
        let mut x = V(p.local.0);
        if self.exposed.contains(&x) { return None; }
        let elems = p.elems(&self.body.projs);
        for (index, elem) in elems.iter().enumerate() {
            match elem {
                // A reference carries slice metadata. Never use its identity
                // for mutable memory reached through an extra projection.
                PlaceElem::Deref if index == 0 && self.shared_struct(self.body.local_decls.ty(p.local)).is_some() => {}
                PlaceElem::Deref if elems.len() == 1 => {
                    let ty = p.ty(self.body, self.tcx)?.ty;
                    if !self.sequence(ty) && !self.range(ty) { return None; }
                }
                PlaceElem::Downcast(..) => {}
                PlaceElem::Field(i, _) => {
                    if self.range(self.body.local_decls.ty(p.local)) && i.0 == 0 && self.iterators.contains(&p.local) { return None; }
                    x = self.field(s.read(x), i.0);
                }
                _ => return None,
            }
        }
        Some(s.read(x))
    }

    fn read(&mut self, s: &Flow, op: &Operand) -> Option<Lin> {
        match op {
            Operand::Move(p) | Operand::Copy(p) => {
                if p.is_local() && self.iterators.contains(&p.local) { return None; }
                Some(Lin::var(self.place(s, *p)?))
            }
            Operand::Constant(c) => {
                let bits = match &c.const_ {
                    mir::Const::Val(mir::ConstValue::Scalar(mir::Scalar::Int { bits, .. }), _) => *bits,
                    mir::Const::Ty(_, c) => {
                        if let crate::consts::ConstKind::Param(p) = self.tcx.tys.const_kind(*c) {
                            return Some(Lin::var(self.constants.get(&p.index)?.0));
                        }
                        let leaf = c.try_to_value(&self.tcx.tys)?.valtree.try_to_leaf()?;
                        leaf.to_bits(leaf.size())
                    }
                    // An inline const is typed with its enclosing body. Its value
                    // is unavailable to this proof before borrow checking.
                    mir::Const::Unevaluated { def, args, promoted: None, .. }
                        if matches!(self.prog.def(*def).kind, crate::program::DefKind::Const | crate::program::DefKind::AssocConst) => {
                        let tree = self.tcx.const_eval_resolve(self.prog, self.env, *def, args).ok()?;
                        let leaf = tree.try_to_leaf()?;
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

    fn arithmetic(&mut self, s: &mut Flow, op: BinOp, a: Lin, b: Lin) -> Option<V> {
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
        r.lo >= i.lo && (r.hi <= i.hi || s.ranges.arithmetic_upper(value) <= i.hi)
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
        let (p, rv) = match stmt {
            StatementKind::Assign(p, rv) => (*p, rv),
            StatementKind::StorageLive(x) | StatementKind::StorageDead(x) => return self.forget(s, V(x.0)),
            StatementKind::SetDiscriminant { place, .. } => return self.forget(s, V(place.local.0)),
            _ => return,
        };
        let dst = V(p.local.0);
        if !p.is_local() {
            if !matches!(p.elems(&self.body.projs).first(), Some(PlaceElem::Deref)) { self.forget(s, dst); }
            return;
        }
        // A self-assignment reads the previous version of its destination.
        let tmp = self.temp(s);
        let ty = self.body.local_decls.ty(p.local);
        match rv {
            Rvalue::Use(op) => {
                if let Some(value) = self.read(s, op) {
                    if let Some(x) = value.var { self.copy_fields(s, tmp, x); }
                    s.put(tmp, value);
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
                    if self.shared_struct(ty).is_some()
                        || q.ty(self.body, self.tcx).is_some_and(|t| self.sequence(t.ty) || self.range(t.ty)) {
                        s.put(tmp, Lin::var(x));
                    }
                }
            }
            Rvalue::BinaryOp(op, ops) => self.binary(s, tmp, *op, &ops.0, &ops.1),
            Rvalue::Discriminant(p) => {
                if let Some(x) = self.place(s, *p) { s.put(tmp, Lin::var(x)); }
            }
            // A union's initialized field need not be the field later read.
            Rvalue::Aggregate(kind, _) if matches!(**kind, mir::AggregateKind::Adt(d, ..)
                if self.tcx.adts.get(&d).is_none_or(|adt| adt.is_union)) => {}
            Rvalue::Aggregate(kind, ops) => {
                if let mir::AggregateKind::Adt(d, vi, ..) = **kind {
                    if let Some(adt) = self.tcx.adts.get(&d) {
                        if adt.variants.len() > 1 {
                            if let Some(tag) = adt.discriminant_for_variant(self.tcx, self.prog, vi.0) {
                                s.ranges.assign_const(tmp, tag.signed_value());
                            }
                        }
                    }
                    for (i, op) in ops.iter().enumerate() {
                        if let Some(l) = self.read(s, op) {
                            let f = self.field(tmp, i as u32);
                            s.put(f, l);
                            if let Some(x) = l.var { self.copy_fields(s, f, x); }
                        }
                    }
                }
            }
            _ => {}
        }
        self.forget(s, dst);
        s.put(dst, Lin::var(tmp));
        self.copy_fields(s, dst, tmp);
    }

    fn copy_fields(&mut self, s: &mut Flow, dst: V, src: V) {
        let fields: Vec<_> = self.fields.range((src, 0)..=(src, u32::MAX)).map(|(&(_, i), &v)| (i, v)).collect();
        for (i, v) in fields {
            let f = self.field(dst, i);
            s.put(f, Lin::var(s.read(v)));
            self.copy_fields(s, f, v);
        }
    }

    fn range(&self, ty: TyId) -> bool {
        matches!(*self.tcx.tys.kind(ty), TyKind::Adt(d, args, _) if self.tcx.lang_items.get(LangItem::Range) == Some(d)
            && self.tcx.tys.list(args).first().is_some_and(|&t| matches!(self.tcx.tys.kind(t), TyKind::Int(_))))
    }

    fn condition(&mut self, s: &Flow, discr: &Operand, yes: bool) -> Option<Test> {
        let v = self.read(s, discr)?;
        let test = v.var.and_then(|x| s.tests.get(&x).copied()).unwrap_or((v, Cmp::Ne, Lin::constant(0)));
        Some(if yes { test } else { invert(test) })
    }

    fn safe(&mut self, s: &mut Flow, msg: &AssertKind, cond: &Operand, expected: bool) -> Option<bool> {
        use AssertKind::*;
        Some(match msg {
            BoundsCheck { index, len } => s.proves((self.read(s, index)?, Cmp::Lt, self.read(s, len)?)),
            // The diagnostic operand is the dividend. The condition checks the divisor.
            DivisionByZero(_) | RemainderByZero(_) => s.proves(self.condition(s, cond, expected)?),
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
                s.proves((self.read(s, a)?, Cmp::Ne, Lin::constant(iv.lo)))
            }
            _ => false,
        })
    }

    fn variant(&self, ty: TyId, item: LangItem) -> Option<(i128, TyId)> {
        let TyKind::Adt(d, args, _) = *self.tcx.tys.kind(ty) else { return None };
        let variant = self.tcx.lang_items.get(item)?;
        let adt = self.tcx.adts.get(&d)?;
        let index = adt.variants.iter().position(|v| v.def == variant)? as u32;
        let payload = self.tcx.field_ty(self.prog, self.env, d, index, 0, self.tcx.tys.list(args));
        Some((adt.discriminant_for_variant(self.tcx, self.prog, index)?.signed_value(), payload))
    }

    fn builtin(&mut self, s: &mut Flow, d: DefId, args: &[Operand], dst: V, ty: TyId) -> Option<()> {
        let first = args.first()?;
        let t = operand_ty(self.body, self.tcx, first)?;
        let a = self.read(s, first)?;
        if self.tcx.lang_items.get(LangItem::SliceLen) == Some(d) {
            s.put(dst, a);
        } else if self.tcx.lang_items.get(LangItem::IntoIterIntoIter) == Some(d) && self.range(t) && ty == t {
            // next() mutates start. Retain only the invariant end.
            let end = self.field(a.var?, 1);
            let field = self.field(dst, 1);
            s.put(field, Lin::var(s.read(end)));
        } else if self.tcx.lang_items.get(LangItem::IteratorNext) == Some(d)
            && matches!(*self.tcx.tys.kind(t), TyKind::Ref(_, inner, _) if self.range(inner)) {
            let (variant, elem) = self.variant(ty, LangItem::OptionSome)?;
            s.ranges.meet_interval(dst, Interval::new(0, 1));
            let payload = self.field(dst, 0);
            s.ranges.meet_interval(payload, self.bounds(elem)?);
            let end = self.field(a.var?, 1);
            s.on_variant(dst, variant, (Lin::var(payload), Cmp::Lt, Lin::var(s.read(end))));
        } else if self.prog.syms.str(self.prog.crates[self.prog.def(d).krate as usize].name) == "core" {
            let parent = self.prog.def(d).parent;
            if parent == crate::program::NO_DEF { return None; }
            let name = self.prog.name(d);
            if self.prog.def(parent).kind == crate::program::DefKind::Impl
                && self.tcx.impl_self(self.prog, parent).is_some_and(|t| self.sequence(t)) {
                match name {
                    "len" => s.put(dst, a),
                    "is_empty" => { s.tests.insert(dst, (a, Cmp::Eq, Lin::constant(0))); }
                    "get" | "get_mut" if operand_ty(self.body, self.tcx, args.get(1)?)? == self.tcx.tys.usize_ => {
                        let (tag, _) = self.variant(ty, LangItem::OptionSome)?;
                        s.on_variant(dst, tag, (self.read(s, &args[1])?, Cmp::Lt, a));
                    }
                    "split_at" | "split_at_mut" | "split_at_checked" | "split_at_mut_checked" => {
                        let mid = self.read(s, args.get(1)?)?;
                        let rest = self.arithmetic(s, BinOp::Sub, a, mid)?;
                        let pair = if name.ends_with("_checked") {
                            let (tag, _) = self.variant(ty, LangItem::OptionSome)?;
                            s.on_variant(dst, tag, (mid, Cmp::Le, a));
                            self.field(dst, 0)
                        } else {
                            s.assume((mid, Cmp::Le, a));
                            dst
                        };
                        s.put(self.field(pair, 0), mid);
                        s.put(self.field(pair, 1), Lin::var(rest));
                    }
                    _ => {}
                }
            } else if self.prog.def(parent).kind == crate::program::DefKind::Impl
                && matches!(self.tcx.tys.kind(t), TyKind::Int(_)) && self.bounds(t)?.lo == 0 {
                let b = self.read(s, args.get(1)?)?;
                match name {
                    "checked_add" => {
                        let (tag, elem) = self.variant(ty, LangItem::OptionSome)?;
                        let sum = self.arithmetic(s, BinOp::Add, a, b)?;
                        let payload = self.field(dst, 0);
                        s.ranges.meet_interval(payload, self.bounds(elem)?);
                        s.on_variant(dst, tag, (Lin::var(payload), Cmp::Eq, Lin::var(sum)));
                    }
                    "saturating_sub" => {
                        s.assume((Lin::var(dst), Cmp::Le, a));
                        if s.proves((a, Cmp::Ge, b)) {
                            let diff = self.arithmetic(s, BinOp::Sub, a, b)?;
                            s.put(dst, Lin::var(diff));
                        }
                    }
                    _ => {}
                }
            } else if self.prog.name(parent) == "Ord" && matches!(name, "min" | "max")
                && matches!(self.tcx.tys.kind(t), TyKind::Int(_)) {
                let op = if name == "min" { Cmp::Le } else { Cmp::Ge };
                let b = self.read(s, args.get(1)?)?;
                s.assume((Lin::var(dst), op, a));
                s.assume((Lin::var(dst), op, b));
            }
        }
        Some(())
    }

    fn resolve(&mut self, s: &mut Flow, bind: &Bindings, p: &CPlace, boolean: bool) -> Option<Lin> {
        let (mut value, mut ty) = if let Some(&v) = bind.values.get(&p.root) { v } else {
            let d = self.prog.lookup_in_scope(self.prog.def(bind.def).scope, self.prog.syms.get(&p.root)?, false)?;
            if self.prog.def(d).kind != crate::program::DefKind::Const { return None; }
            let t = self.tcx.const_ty(self.prog, d)?;
            let tree = self.tcx.const_eval_resolve(self.prog, self.env, d, &[]).ok()?;
            let leaf = tree.try_to_leaf()?;
            (self.scalar(t, leaf.to_bits(leaf.size()))?, t)
        };
        for name in &p.fields {
            if let Some(t) = self.shared_struct(ty) { ty = t; }
            let TyKind::Adt(d, args, _) = *self.tcx.tys.kind(ty) else { return None };
            let adt = self.tcx.adts.get(&d)?;
            if adt.is_union || adt.is_enum() { return None; }
            let i = adt.variants.first()?.fields.iter().position(|f| self.prog.syms.str(f.name) == name)? as u32;
            ty = self.tcx.field_ty(self.prog, self.env, d, 0, i, self.tcx.tys.list(args));
            value = Lin::var(s.read(self.field(value.var?, i)));
        }
        if p.len {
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
                let (tag, t) = self.variant(ty, item)?;
                let v = val.var?;
                s.ranges.meet_interval(v, Interval::new(0, 1));
                variant = Some((v, tag));
                ty = t;
                val = Lin::var(s.read(self.field(v, 0)));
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
            } else if !state.proves(test) {
                let describe = |l: Lin| l.var.map_or_else(|| l.k.to_string(), |v| {
                    let i = state.ranges.interval(v);
                    format!("[{}, {}]", i.lo, i.hi)
                });
                failure = Some(format!("inferred operands for `{}` are {} and {}", clause.atom, describe(test.0), describe(test.2)));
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
                            let leaf = v.valtree.try_to_leaf()?;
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
            TyKind::FnDef(d, ..) => Some(d),
            _ => None,
        });
        let result = self.temp(s);
        if let Some((d, substs, contracts)) = self.calls.get(&self.block).cloned() {
            let actual: Vec<_> = args.iter().map(|arg| self.read(s, arg).unwrap_or_else(|| Lin::var(self.temp(s)))).collect();
            let bind = self.bindings(d, Some(&substs), &actual, Some(Lin::var(result)));
            let mut ok = true;
            for (_, c) in &contracts {
                if c.kind == ContractKind::Requires { ok &= self.check(s, &bind, c, pos, false, out); }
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
                let facts = contracts.iter().map(|(_, c)| c.to_string()).collect::<Vec<_>>().join("\n");
                out.verified_calls.push((self.index, self.block as u32, d, crate::sha256::sha256(facts.as_bytes())));
            }
        }
        let Some(p) = dest else { return };
        let dst = V(p.local.0);
        if !p.is_local() {
            if !matches!(p.elems(&self.body.projs).first(), Some(PlaceElem::Deref)) { self.forget(s, dst); }
            return;
        }
        if let Some(d) = callee {
            self.builtin(s, d, args, result, self.body.local_decls.ty(p.local));
        }
        self.forget(s, dst);
        s.put(dst, Lin::var(result));
        self.copy_fields(s, dst, result);
    }

    fn transfer(&mut self, i: usize, mut s: Flow, params: &[Lin], out: &mut BodyContractSummary) -> Vec<(usize, Flow)> {
        self.block = i;
        self.next = 0;
        let block = &self.body.basic_blocks[i];
        for stmt in &block.statements { self.statement(&mut s, &stmt.kind); }
        let Some(term) = &block.terminator else { return vec![] };
        let pos = term.source_info.span.lo;
        match &term.kind {
            Term::Assert { msg, cond, expected, .. } => {
                if self.safe(&mut s, msg, cond, *expected) == Some(true) { out.discharged_asserts.push((self.index, i as u32)); }
            }
            Term::Call { func, args, destination, .. } => self.call(&mut s, func, args, Some(*destination), pos, out),
            Term::TailCall { func, args, .. } => {
                self.call(&mut s, func, args, None, pos, out);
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
                let mut edges = Vec::new();
                let mut rest = s.clone();
                let boolean = operand_ty(self.body, self.tcx, discr) == Some(self.tcx.tys.bool_);
                for (&bits, target) in targets.values.iter().zip(&targets.targets) {
                    let mut edge = s.clone();
                    let test = if boolean { self.condition(&s, discr, bits != 0) } else {
                        self.read(&s, discr).zip(operand_ty(self.body, self.tcx, discr).and_then(|ty| self.scalar(ty, bits)))
                            .map(|(l, r)| (l, Cmp::Eq, r))
                    };
                    if let Some(t) = test { edge.assume(t); rest.assume(invert(t)); }
                    edges.push((target.0 as usize, edge));
                }
                edges.push((targets.otherwise.0 as usize, rest));
                return edges;
            }
            Term::FalseEdge { real_target, .. } => return vec![(real_target.0 as usize, s)],
            Term::Yield { resume_arg, .. } => self.forget(&mut s, V(resume_arg.local.0)),
            _ => {}
        }
        simplify::successors(&term.kind).into_iter().filter(|b| !self.body.basic_blocks[b.0 as usize].is_cleanup)
            .map(|b| (b.0 as usize, s.clone())).collect()
    }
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
    let mut assertions = false;
    let mut exposed = HashSet::default();
    for (i, b) in body.basic_blocks.iter().enumerate() {
        for st in &b.statements {
            if let StatementKind::Assign(_, Rvalue::Ref(_, mir::BorrowKind::Mut { .. }, p) | Rvalue::RawPtr(mir::RawPtrKind::Mut | mir::RawPtrKind::Const, p)) = &st.kind {
                if !matches!(p.elems(&body.projs).first(), Some(PlaceElem::Deref)) { exposed.insert(V(p.local.0)); }
            }
        }
        match b.terminator.as_ref().map(|t| &t.kind) {
            Some(Term::Assert { .. }) => assertions = true,
            Some(Term::Call { func, .. } | Term::TailCall { func, .. }) if contracts => {
                let Some(t) = operand_ty(body, tcx, func) else { continue };
                if let TyKind::FnDef(mut d, args, _) = *tcx.tys.kind(t) {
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
                    if !attrs.is_empty() { calls.insert(i, (d, substs.unwrap_or_else(|| tcx.tys.list(args).to_vec()), attrs)); }
                }
            }
            _ => {}
        }
    }
    if own.is_empty() && calls.is_empty() && !assertions { return HashSet::default(); }
    let iterators = if exposed.is_empty() { HashSet::default() } else { crate::effects::stable_range_ends(tcx, body) };
    for iter in &iterators { exposed.remove(&V(iter.0)); }
    let n = body.basic_blocks.len();
    let mut p = Proof { prog, tcx, env,
        body, owner, index, own, calls, constants: HashMap::default(), fields: BTreeMap::new(), scratch: vec![Vec::new(); n + 1],
        block: n, next: 0, count: body.local_decls.len() as u32, exposed, iterators };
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
    let split = p.own.iter().any(|(_, _, c)| matches!(c.binder, CBinder::Ok(_) | CBinder::Some(_)));
    let mut pending = BTreeSet::from([(rank[0], None)]);
    let mut entry = BTreeMap::from([((0, None), start)]);
    let mut results = BTreeMap::new();
    while let Some((r, tag)) = pending.pop_first() {
        let i = order[r].0 as usize;
        let state = entry[&(i, tag)].clone();
        let mut result = BodyContractSummary::default();
        for (j, edge) in p.transfer(i, state, &params, &mut result) {
            if edge.ranges.is_bottom() { continue; }
            let key = if split { edge.ranges.interval(V(0)).as_const() } else { None };
            let changed = match entry.get_mut(&(j, key)) {
                Some(old) => old.merge(&edge, rank[j] <= r),
                None => { entry.insert((j, key), edge); true }
            };
            if changed { pending.insert((rank[j], key)); }
        }
        results.insert((i, tag), result);
    }
    let mut safe = HashSet::default();
    let mut failed = HashSet::default();
    for ((i, _), mut result) in results {
        if result.discharged_asserts.is_empty() { failed.insert(i); }
        if let Some(i) = result.unavailable { summary.unavailable(i); }
        safe.extend(result.discharged_asserts.iter().map(|&(_, i)| i as usize));

        summary.verified_calls.append(&mut result.verified_calls);
        summary.diagnostics.append(&mut result.diagnostics);
    }
    safe.retain(|i| !failed.contains(i));
    let mut sites: Vec<_> = safe.iter().map(|&i| (index, i as u32)).collect();
    sites.sort();
    summary.discharged_asserts.extend(sites);
    safe
}
