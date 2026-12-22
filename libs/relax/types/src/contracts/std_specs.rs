//! What the proof knows of the standard library: lengths, tags and payloads its functions
//! return, and the calls whose only panic a proof can rule out.
use super::prove::{cmp_holds, field_key, operand_ty, Flow, Proof};
use crate::lang_items::LangItem;
use crate::mir::{BinOp, Operand};
use crate::program::{DefId, DefKind, Program, NO_DEF};
use crate::range_domain::{Cmp, Interval, Lin, VarId as V};
use crate::tcx::Tcx;
use crate::types::{TyId, TyKind};

/// The ghost field that holds a collection's length: past every field a struct can name.
pub(super) const LEN: u32 = u16::MAX as u32;

type Test = (Lin, Cmp, Lin);

#[derive(Clone, Copy)]
pub(super) struct Variant { index: u32, pub(super) tag: i128 }

impl Variant {
    pub(super) fn payload(self) -> u32 { field_key(self.index, 0) }

    fn is(self, x: V) -> Test { (Lin::var(x), Cmp::Eq, Lin::constant(self.tag)) }
}

/// The part of a slice an index selects: what must hold for it to exist, and its length.
struct Part { needs: Vec<Test>, len: Lin }

fn in_core(prog: &Program, d: DefId) -> bool {
    prog.syms.str(prog.crates[prog.def(d).krate as usize].name) == "core"
}

/// A call `Proof::builtin` may show unable to panic.
pub(super) fn may_discharge(prog: &Program, tcx: &Tcx, d: DefId) -> bool {
    let parent = prog.def(d).parent;
    if parent == NO_DEF { return false; }
    [LangItem::Index, LangItem::IndexMut].iter().any(|&t| tcx.lang_items.get(t) == Some(parent))
        || prog.def(parent).kind == DefKind::Impl && in_core(prog, d) && matches!(prog.name(d),
            "split_at" | "split_at_mut" | "copy_from_slice" | "chunks_exact" | "as_chunks" | "as_chunks_mut" | "unwrap" | "expect")
}

/// `IndexMut` and `DerefMut` of a `Vec` lend its elements: its length stays.
pub(super) fn reaches_elements(prog: &Program, tcx: &Tcx, d: DefId, substs: &[TyId]) -> bool {
    let parent = prog.def(d).parent;
    parent != NO_DEF && [LangItem::IndexMut, LangItem::DerefMut].iter().any(|&t| tcx.lang_items.get(t) == Some(parent))
        && substs.first().is_some_and(|&t| std_collection(prog, tcx, t, &["Vec"]))
}

fn std_collection(prog: &Program, tcx: &Tcx, ty: TyId, names: &[&str]) -> bool {
    matches!(*tcx.tys.kind(ty), TyKind::Adt(d, ..) if names.contains(&prog.name(d))
        && matches!(prog.syms.str(prog.crates[prog.def(d).krate as usize].name), "core" | "alloc" | "std"))
}

impl Proof<'_> {
    fn lang(&self, d: DefId, item: LangItem) -> bool { self.tcx.lang_items.get(item) == Some(d) }

    /// The field an iterator's `next` leaves alone.
    pub(super) fn stepped(&self, ty: TyId) -> Option<u32> { crate::effects::stepped_iterator(self.prog, self.tcx, ty) }

    /// A `Vec` or `VecDeque`, or a reference to one: `LEN` is its length.
    pub(super) fn collection(&self, ty: TyId) -> bool {
        std_collection(self.prog, self.tcx, self.target(ty).unwrap_or(ty), &["Vec", "VecDeque"])
    }

    fn collection_len(&mut self, s: &mut Flow, x: V) -> Lin {
        let len = self.field(x, LEN);
        let len = s.read(len);
        self.typed(s, len, self.tcx.tys.usize_);
        Lin::var(len)
    }

    pub(super) fn variant(&self, ty: TyId, item: LangItem) -> Option<Variant> {
        let TyKind::Adt(d, ..) = *self.tcx.tys.kind(ty) else { return None };
        let variant = self.tcx.lang_items.get(item)?;
        let adt = self.tcx.adts.get(&d)?;
        let index = adt.variants.iter().position(|v| v.def == variant)? as u32;
        Some(Variant { index, tag: adt.discriminant_for_variant(self.tcx, self.prog, index)?.signed_value() })
    }

    pub(super) fn payload_ty(&self, ty: TyId, variant: Variant) -> Option<TyId> {
        let TyKind::Adt(d, args, _) = *self.tcx.tys.kind(ty) else { return None };
        Some(self.tcx.field_ty(self.prog, self.env, d, variant.index, 0, self.tcx.tys.list(args)))
    }

    /// The two variants of an `Option` or a `Result`, the one with the value first.
    fn variants(&self, ty: TyId) -> Option<(Variant, Variant)> {
        [(LangItem::OptionSome, LangItem::OptionNone), (LangItem::ResultOk, LangItem::ResultErr),
            (LangItem::ControlFlowContinue, LangItem::ControlFlowBreak)].into_iter()
            .find_map(|(yes, no)| Some((self.variant(ty, yes)?, self.variant(ty, no)?)))
    }

    /// `dst`'s tag says whether all of `needs` hold.
    fn outcome(&self, s: &mut Flow, dst: V, ty: TyId, needs: &[Test]) -> Option<Variant> {
        let (yes, no) = self.variants(ty)?;
        if needs.iter().all(|&t| s.proves(t)) { s.ranges.assign_const(dst, yes.tag); return Some(yes); }
        if needs.iter().any(|&t| s.proves(cmp_holds(t, false))) { s.ranges.assign_const(dst, no.tag); return Some(yes); }
        s.ranges.meet_interval(dst, Interval::new(yes.tag.min(no.tag), yes.tag.max(no.tag)));
        for &t in needs { s.on_variant(dst, yes.tag, t); }
        if let &[t] = needs { s.on_variant(dst, no.tag, cmp_holds(t, false)); }
        Some(yes)
    }

    fn part(&mut self, s: &mut Flow, len: Lin, index: &Operand) -> Option<Part> {
        let TyKind::Adt(d, ..) = *self.tcx.tys.kind(operand_ty(self.body, self.tcx, index)?) else { return None };
        if self.lang(d, LangItem::RangeFull) { return Some(Part { needs: vec![], len }); }
        let start = if self.lang(d, LangItem::RangeTo) { None } else { Some(0) };
        let end = if self.lang(d, LangItem::Range) { Some(1) } else if self.lang(d, LangItem::RangeTo) { Some(0) }
            else if self.lang(d, LangItem::RangeFrom) { None } else { return None };
        let range = self.read(s, index)?.var?;
        let mut bound = |i: Option<u32>, other: Lin| i.map_or(other, |i| {
            let f = self.field(range, i);
            let f = s.read(f);
            self.typed(s, f, self.tcx.tys.usize_);
            Lin::var(f)
        });
        let (from, to) = (bound(start, Lin::constant(0)), bound(end, len));
        let mut needs = Vec::new();
        if start.is_some() { needs.push((from, Cmp::Le, to)); }
        if end.is_some() { needs.push((to, Cmp::Le, len)); }
        let len = if start.is_some() { Lin::var(self.arithmetic(s, BinOp::Sub, to, from)?) } else { to };
        Some(Part { needs, len })
    }

    /// Record what the call returns in `dst`. `Some(true)`: the call cannot panic here, and has
    /// no other effect.
    pub(super) fn builtin(&mut self, s: &mut Flow, d: DefId, substs: &[TyId], args: &[Operand], dst: V, ty: TyId) -> Option<bool> {
        let (prog, tcx) = (self.prog, self.tcx);
        let parent = prog.def(d).parent;
        if parent == NO_DEF { return None; }
        let usize_ = tcx.tys.usize_;
        let first = args.first()?;
        let t = operand_ty(self.body, tcx, first)?;
        if self.lang(d, LangItem::TryTraitFromResidual) {
            // `?` leaves with the variant that has no value
            let (_, no) = self.variants(ty)?;
            s.ranges.assign_const(dst, no.tag);
            return None;
        }
        let a = self.read(s, first)?;
        if self.lang(d, LangItem::SliceLen) {
            s.put(dst, a);
        } else if self.lang(d, LangItem::IntoIterIntoIter) && ty == t {
            // next() changes the rest of the iterator
            let i = self.stepped(t)?;
            let (from, to) = (self.field(a.var?, i), self.field(dst, i));
            s.put(to, Lin::var(s.read(from)));
        } else if self.lang(d, LangItem::IteratorNext) {
            let TyKind::Ref(_, inner, _) = *tcx.tys.kind(t) else { return None };
            let i = self.stepped(inner)?;
            let some = self.variant(ty, LangItem::OptionSome)?;
            s.ranges.meet_interval(dst, Interval::new(0, 1));
            let payload = self.field(dst, some.payload());
            let bounds = self.bounds(self.payload_ty(ty, some)?)?;
            s.ranges.meet_interval(payload, bounds);
            let limit = self.field(a.var?, i);
            let limit = Lin::var(s.read(limit));
            let op = if matches!(*tcx.tys.kind(inner), TyKind::Adt(d, ..) if self.lang(d, LangItem::Range)) { Cmp::Lt } else { Cmp::Eq };
            s.on_variant(dst, some.tag, (Lin::var(payload), op, limit));
        } else if self.lang(d, LangItem::TryTraitBranch) {
            self.rename(s, a.var?, t, dst, ty)?;
        } else if self.lang(parent, LangItem::Index) || self.lang(parent, LangItem::IndexMut) {
            // a custom SliceIndex cannot be one of the ranges `part` reads
            let of = *substs.first()?;
            let len = if std_collection(prog, tcx, of, &["Vec"]) {
                let x = self.lent(first).or(a.var)?;
                self.collection_len(s, x)
            } else if self.sequence(of) && !matches!(tcx.tys.kind(of), TyKind::Str) { a } else { return None };
            if operand_ty(self.body, tcx, args.get(1)?)? == usize_ {
                let inside = (self.read(s, &args[1])?, Cmp::Lt, len);
                let safe = s.proves(inside);
                s.assume(inside);
                return Some(safe);
            }
            let part = self.part(s, len, args.get(1)?)?;
            let safe = part.needs.iter().all(|&t| s.proves(t));
            for t in part.needs { s.assume(t); }
            s.put(dst, part.len);
            return Some(safe);
        } else if self.lang(parent, LangItem::Deref) || self.lang(parent, LangItem::DerefMut) {
            if !std_collection(prog, tcx, *substs.first()?, &["Vec"]) { return None; }
            let x = self.lent(first).or(a.var)?;
            let len = self.collection_len(s, x);
            s.put(dst, len);
        } else if self.lang(parent, LangItem::From) {
            // an integer's `From` keeps its value
            if matches!(tcx.tys.kind(t), TyKind::Int(_)) && matches!(tcx.tys.kind(ty), TyKind::Int(_)) { s.put(dst, a); }
        } else if in_core(prog, d) && matches!((prog.name(parent), prog.name(d)), ("TryInto", "try_into") | ("TryFrom", "try_from")) {
            let some = self.variant(ty, LangItem::ResultOk)?;
            let array = self.payload_ty(ty, some)?;
            if !matches!(*tcx.tys.kind(t), TyKind::Ref(_, t, _) if matches!(tcx.tys.kind(t), TyKind::Slice(_))) { return None; }
            let n = self.array_len(array)?;
            self.outcome(s, dst, ty, &[(a, Cmp::Eq, n)])?;
            let payload = self.field(dst, some.payload());
            s.put(payload, n);
        } else if self.collection(t) {
            let len = self.collection_len(s, a.var?);
            match prog.name(d) {
                "len" => s.put(dst, len),
                "as_slice" => s.put(dst, len),
                "is_empty" => { s.tests.insert(dst, (len, Cmp::Eq, Lin::constant(0))); }
                "as_slices" => {
                    let parts = [0, 1].map(|i| self.field(dst, i));
                    for x in parts { self.typed(s, x, usize_); }
                    let sum = self.arithmetic(s, BinOp::Add, Lin::var(parts[0]), Lin::var(parts[1]))?;
                    s.assume((Lin::var(sum), Cmp::Eq, len));
                }
                _ => {}
            }
        } else if in_core(prog, d) {
            let name = prog.name(d);
            if prog.def(parent).kind != DefKind::Impl {
                if prog.name(parent) == "Ord" && matches!(name, "min" | "max") && matches!(tcx.tys.kind(t), TyKind::Int(_)) {
                    let op = if name == "min" { Cmp::Le } else { Cmp::Ge };
                    let b = self.read(s, args.get(1)?)?;
                    if s.proves((a, op, b)) { s.put(dst, a); }
                    else if s.proves((b, op, a)) { s.put(dst, b); }
                    else {
                        s.assume((Lin::var(dst), op, a));
                        s.assume((Lin::var(dst), op, b));
                    }
                }
                return None;
            }
            let this = tcx.impl_self(prog, parent)?;
            if self.sequence(this) { return self.slice_call(s, name, substs, a, args, dst, ty); }
            match *tcx.tys.kind(this) {
                TyKind::Int(_) if self.bounds(t)?.lo == 0 => self.integer_call(s, name, a, args, dst, ty)?,
                TyKind::Adt(..) => {
                    let x = a.var?;
                    let (yes, _) = self.variants(t)?;
                    match name {
                        "ok_or" => self.rename(s, x, t, dst, ty)?,
                        "unwrap" | "expect" => {
                            let safe = s.proves(yes.is(x));
                            s.assume(yes.is(x));
                            let payload = self.field(x, yes.payload());
                            s.put(dst, Lin::var(s.read(payload)));
                            self.copy_fields(s, dst, payload);
                            return Some(safe);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// `dst` says what `x`, an `Option` or a `Result`, does, in its own type's variants.
    fn rename(&mut self, s: &mut Flow, x: V, from: TyId, dst: V, to: TyId) -> Option<()> {
        let (was, now) = (self.variants(from)?, self.variants(to)?);
        let (is, isnt) = (was.0.is(x), was.1.is(x));
        if s.proves(is) { s.ranges.assign_const(dst, now.0.tag); }
        else if s.proves(isnt) { s.ranges.assign_const(dst, now.1.tag); }
        else {
            s.on_variant(dst, now.0.tag, is);
            s.on_variant(dst, now.1.tag, isnt);
        }
        let (payload, renamed) = (self.field(x, was.0.payload()), self.field(dst, now.0.payload()));
        s.put(renamed, Lin::var(s.read(payload)));
        self.copy_fields(s, renamed, payload);
        Some(())
    }

    fn slice_call(&mut self, s: &mut Flow, name: &str, substs: &[TyId], a: Lin, args: &[Operand], dst: V, ty: TyId) -> Option<bool> {
        match name {
            "len" => s.put(dst, a),
            "is_empty" => { s.tests.insert(dst, (a, Cmp::Eq, Lin::constant(0))); }
            "first" | "last" | "first_mut" | "last_mut" | "split_first" | "split_last" => {
                self.outcome(s, dst, ty, &[(a, Cmp::Gt, Lin::constant(0))])?;
            }
            "get" | "get_mut" if operand_ty(self.body, self.tcx, args.get(1)?)? == self.tcx.tys.usize_ => {
                let at = self.read(s, &args[1])?;
                self.outcome(s, dst, ty, &[(at, Cmp::Lt, a)])?;
            }
            "get" | "get_mut" => {
                let part = self.part(s, a, &args[1])?;
                let some = self.outcome(s, dst, ty, &part.needs)?;
                let payload = self.field(dst, some.payload());
                s.put(payload, part.len);
            }
            "split_at" | "split_at_mut" | "split_at_checked" | "split_at_mut_checked" => {
                let mid = self.read(s, args.get(1)?)?;
                let fits = (mid, Cmp::Le, a);
                let (pair, safe) = if name.ends_with("_checked") {
                    let some = self.outcome(s, dst, ty, &[fits])?;
                    (self.field(dst, some.payload()), None)
                } else {
                    let safe = s.proves(fits);
                    s.assume(fits);
                    (dst, Some(safe))
                };
                let rest = self.arithmetic(s, BinOp::Sub, a, mid)?;
                let parts = [0, 1].map(|i| self.field(pair, i));
                s.put(parts[0], mid);
                s.put(parts[1], Lin::var(rest));
                return safe;
            }
            "copy_from_slice" => {
                let same = (a, Cmp::Eq, self.read(s, args.get(1)?)?);
                let safe = s.proves(same);
                s.assume(same);
                return Some(safe);
            }
            "chunks_exact" => {
                let size = self.read(s, args.get(1)?)?;
                let field = self.field(dst, self.stepped(ty)?);
                s.put(field, size);
                return Some(s.proves((size, Cmp::Ge, Lin::constant(1))));
            }
            "as_chunks" | "as_chunks_mut" => {
                // the method's own parameter follows the element type
                let TyKind::Const(n) = *self.tcx.tys.kind(*substs.get(1)?) else { return None };
                let n = i128::from(n.try_to_target_usize(&self.tcx.tys)?);
                if n == 0 { return None; }
                for (i, op) in [BinOp::Div, BinOp::Rem].into_iter().enumerate() {
                    let value = self.arithmetic(s, op, a, Lin::constant(n))?;
                    let field = self.field(dst, i as u32);
                    s.put(field, Lin::var(value));
                }
                return Some(true);
            }
            _ => {}
        }
        None
    }

    fn integer_call(&mut self, s: &mut Flow, name: &str, a: Lin, args: &[Operand], dst: V, ty: TyId) -> Option<()> {
        let b = self.read(s, args.get(1)?)?;
        match name {
            "checked_add" | "checked_sub" => {
                let op = if name == "checked_add" { BinOp::Add } else { BinOp::Sub };
                let value = Lin::var(self.arithmetic(s, op, a, b)?);
                let bounds = self.bounds(operand_ty(self.body, self.tcx, &args[0])?)?;
                let fits = if op == BinOp::Add { (value, Cmp::Le, Lin::constant(bounds.hi)) } else { (b, Cmp::Le, a) };
                let some = self.outcome(s, dst, ty, &[fits])?;
                let payload = self.field(dst, some.payload());
                s.put(payload, value);
            }
            "saturating_sub" => {
                let diff = Lin::var(self.arithmetic(s, BinOp::Sub, a, b)?);
                if s.proves((a, Cmp::Ge, b)) { s.put(dst, diff); }
                else {
                    s.assume((Lin::var(dst), Cmp::Le, a));
                    s.assume((Lin::var(dst), Cmp::Ge, diff));
                    s.when((Lin::var(dst), Cmp::Gt, Lin::constant(0)), (Lin::var(dst), Cmp::Eq, diff));
                }
            }
            _ => {}
        }
        Some(())
    }
}
