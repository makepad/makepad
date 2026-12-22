//! Control flow: conditions, `if`, `match`, loops, `?` and equality tests.

use super::*;

// A closure has the same residual boundary as a try block, and is also
// the target of an explicit return. Real loop labels have symbol ids.
const CLOSURE_RETURN: (u32, u32) = (TRY_SCOPE, 1);

pub(super) struct InlineClosure {
    expr: ExprId,
    ret: TyId,
    copies: Vec<(usize, TyId)>,
    call: Combinator,
}

enum Combinator {
    Enum { option: bool, method: EnumMethod },
    Iterator { iter: TyId, next: Instance, option: TyId, method: IteratorMethod },
}

#[derive(Clone, Copy, PartialEq)]
enum EnumMethod { Map, MapErr, AndThen, UnwrapOrElse }

#[derive(Clone, Copy, PartialEq)]
enum IteratorMethod { Any, All, Find, Position, Fold }

impl<'a> Lcx<'a> {
    /// Identify the selected bundled trait implementation, including its
    /// uninstantiated receiver. A trait method alone permits downstream impls.
    fn core_trait_receiver(&self, instance: &Instance, item: LangItem) -> Option<TyKind> {
        let u = self.u;
        let InstanceKind::Item(d) = instance.def else { return None };
        let def = u.prog.def(d);
        let method = u.tcx.lang_items.get(item)?;
        if def.krate != u.core_crate || u.prog.prelude_crate != Some(u.core_crate)
            || u.prog.def(method).krate != u.core_crate || u.prog.def(def.parent).kind != DefKind::Impl
            || u.prog.trait_item_def_id.get(&d.skeleton()) != Some(&method) { return None; }
        let row = u.tcx.impl_row(&u.prog, def.parent)?;
        if row.trait_def() != Some(u.prog.def(method).parent) { return None; }
        Some(self.kind(row.self_ty))
    }

    /// Only a literal in the method's last argument is local to this
    /// invocation. Function pointers, named closures, and consuming
    /// captures with destruction keep the normal FnOnce ABI and glue.
    pub(super) fn inline_closure(&mut self, instance: &Instance, arg: ExprId, expected: TyId, src: TyId, ret: TyId) -> Option<InlineClosure> {
        let u = self.u;
        let tys = &u.tcx.tys;
        let InstanceKind::Item(d) = instance.def else { return None };
        let def = u.prog.def(d);
        if def.krate != u.core_crate || u.prog.prelude_crate != Some(u.core_crate)
            || def.kind != DefKind::AssocFn || self.const_init || self.coro.is_some() || self.defer_moves.is_some() { return None; }
        let TyKind::Closure(file, ce, ca) = self.kind(expected) else { return None };
        let expr = strip_paren(self.ast(), arg);
        if file != self.b.file || ce != expr.0 || self.body_ty(expr) != expected
            || !matches!(self.ast().expr(expr).kind(), ExprKind::Closure(_))
            || u.tcx.is_coroutine(expected) { return None; }
        let TyKind::FnPtr(_, output, _, _) = self.kind(ca.closure_sig_as_fn_ptr_ty) else { return None };
        let covered = |t| super::mono_fold::covered_by_caller(u, &self.b.args, t);
        if self.is_never(output) || !covered(src) || !covered(ret) || !covered(output) { return None; }
        let name = u.prog.name(d);
        let lang = |li| u.tcx.lang_items.get(li);
        let call = match name {
            "map" | "map_err" | "and_then" | "unwrap_or_else" => {
                let TyKind::Adt(ad, ..) = self.kind(src) else { return None };
                let option = lang(LangItem::Option) == Some(ad);
                if (!option && u.core_path(&["result", "Result"]) != Some(ad))
                    || u.prog.def(def.parent).kind != DefKind::Impl { return None; }
                let row = u.tcx.impl_row(&u.prog, def.parent)?;
                if row.trait_def().is_some() || !matches!(self.kind(row.self_ty), TyKind::Adt(a, ..) if a == ad) { return None; }
                let method = match name {
                    "map" => EnumMethod::Map,
                    "map_err" if !option => EnumMethod::MapErr,
                    "and_then" => EnumMethod::AndThen,
                    "unwrap_or_else" => EnumMethod::UnwrapOrElse,
                    _ => return None,
                };
                Combinator::Enum { option, method }
            }
            "any" | "all" | "find" | "position" | "fold" => {
                let method = match name {
                    "any" => IteratorMethod::Any,
                    "all" => IteratorMethod::All,
                    "find" => IteratorMethod::Find,
                    "position" => IteratorMethod::Position,
                    _ => IteratorMethod::Fold,
                };
                let iter = if method == IteratorMethod::Fold {
                    if self.needs_drop_glue(src) || self.needs_drop_glue(ret) { return None; }
                    src
                } else {
                    let TyKind::Ref(true, iter, _) = self.kind(src) else { return None };
                    iter
                };
                let iterator = lang(LangItem::Iterator)?;
                let TyKind::Adt(ad, ..) = self.kind(iter) else { return None };
                if def.parent != iterator {
                    // Iter::position overrides the trait with the same loop.
                    if method != IteratorMethod::Position || u.core_path(&["slice", "Iter"]) != Some(ad)
                        || u.prog.def(def.parent).kind != DefKind::Impl { return None; }
                    let row = u.tcx.impl_row(&u.prog, def.parent)?;
                    if row.trait_def() != Some(iterator) || !matches!(self.kind(row.self_ty), TyKind::Adt(a, ..) if a == ad) { return None; }
                }
                let next = self.trait_instance(iterator, "next", &[iter])?;
                if !matches!(self.core_trait_receiver(&next, LangItem::IteratorNext)?, TyKind::Adt(a, ..) if a == ad) { return None; }
                let option = self.iterator_option(lang(LangItem::IteratorNext)?, &[iter]);
                let TyKind::Adt(opt, args, _) = self.kind(option) else { return None };
                if Some(opt) != lang(LangItem::Option) || self.needs_drop_glue(tys.list(args)[0]) { return None; }
                Combinator::Iterator { iter, next, option, method }
            }
            _ => return None,
        };
        let mut copies = Vec::new();
        for (i, li) in self.storage_for_closure(ce).roots.clone().into_iter().enumerate() {
            if self.capture_by_value(ce, i, li) {
                let ty = self.monomorphize(self.b.locals[li as usize].ty);
                if self.needs_drop_glue(ty) || !covered(ty) { return None; }
                copies.push((li as usize, ty));
            }
        }
        Some(InlineClosure { expr, ret: output, copies, call })
    }

    pub(super) fn emit_combinator(&mut self, literal: InlineClosure, args: Vec<(Val, TyId)>, ret: TyId) -> Val {
        // Borrowed roots are the caller's own places. A move closure
        // instead works on a private copy, shared across loop iterations.
        let mut saved = Vec::new();
        for &(i, ty) in &literal.copies {
            let pl = self.local_place(i as u32);
            let value = self.read_place(&pl, ty);
            let pl = self.val_to_place(value);
            let ptr = self.place_addr(&pl, ty);
            saved.push((i, self.scratch.locals[i].replace(LocalSt::Slot(ptr))));
        }
        let result = match &literal.call {
            Combinator::Enum { option, method } => self.enum_combinator(&literal, *option, *method, &args[0], ret),
            Combinator::Iterator { iter, next, option, method } =>
                self.iter_combinator(&literal, *method, *iter, next, *option, &args, ret),
        };
        for (i, local) in saved { self.scratch.locals[i] = local; }
        result
    }

    fn enum_combinator(&mut self, literal: &InlineClosure, option: bool, method: EnumMethod, src: &(Val, TyId), ret: TyId) -> Val {
        let place = self.val_to_place(src.0.clone());
        let (yes, no) = if option { (LangItem::OptionSome, LangItem::OptionNone) } else { (LangItem::ResultOk, LangItem::ResultErr) };
        let other = self.f.block();
        let join = self.f.block();
        let result = self.result_place(ret);
        let vi = self.variant_index(src.1, yes);
        self.test_tag(&place, src.1, vi, other);
        for (variant, success) in [(yes, true), (no, false)] {
            if !success { self.switch(other); }
            let mut fields = Vec::new();
            if success || !option {
                let vi = self.variant_index(src.1, variant);
                let (p, t) = self.project(&place, src.1, vi, 0);
                fields.push((self.read_place(&p, t), t));
            }
            if success == matches!(method, EnumMethod::Map | EnumMethod::AndThen) {
                let value = self.inline_literal(literal, fields);
                fields = vec![(value, literal.ret)];
            }
            let v = if method == EnumMethod::UnwrapOrElse || (method == EnumMethod::AndThen && success) {
                fields.pop().unwrap().0
            } else {
                self.build_enum(ret, self.variant_index(ret, variant), fields)
            };
            self.write_place(&result, ret, v);
            self.goto(join);
        }
        self.switch(join);
        self.read_place(&result, ret)
    }

    /// Branch to a value-producing scope (try block or inlined closure)
    /// after saving the result outside the scopes being left.
    fn exit_value_scope(&mut self, i: usize, value: Val) {
        let (place, ty) = self.loops[i].result.clone().unwrap();
        self.write_place(&place, ty, value);
        let scope = &self.loops[i];
        let (depth, temps, brk) = (scope.scope_depth, scope.temps_depth, scope.brk);
        self.exit_scopes(depth, temps);
        self.goto(brk);
    }

    pub(super) fn return_from_body(&mut self, v: Val, ty: TyId) {
        if let Some(i) = self.loops.iter().rposition(|l| l.label == Some(CLOSURE_RETURN)) {
            self.exit_value_scope(i, v);
        } else {
            self.ret_val_early(v, ty);
        }
    }

    /// The literal and its parameters are already part of this checked
    /// body. A distinct return scope catches both return and residuals;
    /// neither can escape into the caller's try block or function.
    fn inline_literal(&mut self, literal: &InlineClosure, values: Vec<(Val, TyId)>) -> Val {
        let ast = self.ast();
        let ExprKind::Closure(row) = ast.expr(literal.expr).kind() else { unreachable!() };
        let row = ast.row(row);
        let ret = literal.ret;
        let result = self.result_place(ret);
        let end = self.f.block();
        let mark = self.stmt_temps.len();
        let depth = self.scope_marks.len();
        let saved = (self.ret_ty, self.pos, self.overflow_checks, self.caller_loc.take(),
            self.closure_of.replace(literal.expr.0), self.cond_rescope.take(), self.decl_follow.take());
        self.ret_ty = ret;
        self.overflow_checks = if row.inherit_overflow_checks { self.inherited_checks() } else {
            self.u.prog.file_crate.get(self.b.file as usize).and_then(|&k| self.u.prog.crates.get(k as usize))
                .is_some_and(|c| c.cfg.holds("overflow_checks"))
        };
        self.loops.push(LoopCx { label: Some(CLOSURE_RETURN), brk: end, cont: end,
            result: Some((result.clone(), ret)), scope_depth: depth, temps_depth: mark });
        self.push_scope();
        for (p, (v, t)) in ast.list(row.params).iter().zip(values) {
            if !matches!(ast.pat(p.pat), Pat::Ident { by_ref: false, sub, .. } if sub.is_none()) && self.needs_drop_glue(t) {
                self.bind_pat_owned(p.pat, v, t, depth);
            } else {
                self.bind_pat(p.pat, v, t);
            }
        }
        self.pos = ast.expr(row.body).lo;
        let v = self.lower_expr_coerced(row.body, ret);
        let v = self.settle_before_temp_drop(v, ret, mark);
        self.drop_stmt_temps_from(mark);
        if !self.cur_unreachable() { self.write_place(&result, ret, v); }
        self.pop_scope();
        self.loops.pop();
        self.goto(end);
        self.switch(end);
        (self.ret_ty, self.pos, self.overflow_checks, self.caller_loc,
            self.closure_of, self.cond_rescope, self.decl_follow) = saved;
        self.read_place(&result, ret)
    }

    fn iter_combinator(&mut self, literal: &InlineClosure, method: IteratorMethod, iter: TyId, next: &Instance,
        option: TyId, args: &[(Val, TyId)], ret: TyId) -> Val {
        let u = self.u;
        let word = u.tcx.tys.usize_;
        let folding = method == IteratorMethod::Fold;
        let addr = if folding {
            let pl = self.val_to_place(args[0].0.clone());
            self.place_addr(&pl, iter)
        } else {
            self.to_leaves(args[0].0.clone(), args[0].1)[0]
        };
        let result = self.result_place(ret);
        if folding { self.write_place(&result, ret, args[1].0.clone()); }
        let index = (method == IteratorMethod::Position).then(|| self.iconst(0));
        let head = self.f.block();
        let empty = self.f.block();
        self.goto(head);
        self.switch(head);
        let (item, ty) = self.next_or_exit(next, addr, iter, option, empty);
        if folding {
            let acc = self.read_place(&result, ret);
            let value = self.inline_literal(literal, vec![(acc, ret), (item, ty)]);
            self.write_place(&result, ret, value);
            self.back_edge(head);
            self.switch(empty);
            return self.read_place(&result, ret);
        }

        let arg = if method == IteratorMethod::Find {
            let pl = self.val_to_place(item.clone());
            let p = self.place_addr(&pl, ty);
            let r = u.tcx.tys.intern(TyKind::Ref(false, ty, crate::types::RegionId::ERASED));
            (Val::L(SmallVRegs::single(p)), r)
        } else { (item.clone(), ty) };
        let test = self.inline_literal(literal, vec![arg]);
        let cond = self.to_leaves(test, literal.ret)[0];
        let found = self.f.block();
        let more = self.f.block();
        let join = self.f.block();
        let all = method == IteratorMethod::All;
        self.term(if all { Term::Branch(cond, more, found) } else { Term::Branch(cond, found, more) });
        self.switch(more);
        if let Some(i) = index {
            let new = self.inc_count(i);
            self.emit(Inst::Mov(i, new));
        }
        self.back_edge(head);
        for (block, hit) in [(empty, false), (found, true)] {
            self.switch(block);
            let value = match method {
                IteratorMethod::Any | IteratorMethod::All => Val::L(SmallVRegs::single(self.iconst((hit != all) as i64))),
                _ if !hit => self.build_enum(ret, self.variant_index(ret, LangItem::OptionNone), vec![]),
                _ => {
                    let v = if let Some(i) = index { (Val::L(SmallVRegs::single(i)), word) } else { (item.clone(), ty) };
                    self.build_enum(ret, self.variant_index(ret, LangItem::OptionSome), vec![v])
                }
            };
            self.write_place(&result, ret, value);
            self.goto(join);
        }
        self.switch(join);
        self.read_place(&result, ret)
    }

    fn inc_count(&mut self, old: VReg) -> VReg {
        let new = self.f.vreg(Cls::I);
        self.emit(Inst::IBinI(IOp::Add, self.ptr_ty(), new, old, 1));
        if self.inherited_checks() {
            let wrapped = self.icmp(Cond::Lt, false, new, old);
            self.overflow_assert(wrapped, super::arith::arithmetic_overflow_message(BinOp::Add));
        }
        new
    }

    fn iterator_option(&self, next: DefId, args: &[TyId]) -> TyId {
        let u = self.u;
        let Some(sig) = u.tcx.fn_sig(&u.prog, next) else { return u.tcx.tys.error };
        let t = u.tcx.tys.subst(sig.ret, args);
        u.tcx.normalize_erasing_late_bound_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), t)
    }

    fn next_or_exit(&mut self, instance: &Instance, addr: VReg, iter: TyId, option: TyId, exit: u32) -> (Val, TyId) {
        if let TyKind::Adt(ad, args, _) = self.kind(option) {
            if self.u.tcx.lang_items.get(LangItem::Option) == Some(ad) {
                let item = self.u.tcx.tys.list(args)[0];
                if let Some(v) = self.core_next(instance, &Place::Mem(addr, 0), iter, item, exit) {
                    return (v, item);
                }
            }
        }
        let self_t = self.u.tcx.tys.intern(TyKind::Ref(true, iter, crate::types::RegionId::ERASED));
        let r = self.emit_instance(instance.clone(), vec![(Val::L(SmallVRegs::single(addr)), self_t)], option);
        let rpl = self.val_to_place(r);
        let opl = Place::Mem(self.place_addr(&rpl, option), 0);
        let some = self.variant_index(option, LangItem::OptionSome);
        self.test_tag(&opl, option, some, exit);
        let (fp, ft) = self.project(&opl, option, some, 0);
        (self.read_place(&fp, ft), ft)
    }

    /// The two slice and two Vec reference impls borrow exactly the
    /// initialized prefix. The blanket iterator impl is handled by core_wrapper.
    fn borrowed_iter(&mut self, into: &Instance, value: &Val, ty: TyId, ret: TyId) -> Option<Val> {
        let u = self.u;
        let TyKind::Ref(m, src, _) = self.kind(ty) else { return None };
        let TyKind::Ref(mutable, base, _) = self.core_trait_receiver(into, LangItem::IntoIterIntoIter)? else { return None };
        let TyKind::Adt(result, args, _) = self.kind(ret) else { return None };
        let [elem] = u.tcx.tys.list(args) else { return None };
        if mutable != m
            || u.core_path(&["slice", if m { "IterMut" } else { "Iter" }]) != Some(result)
            || !super::mono_fold::covered_by_caller(u, &self.b.args, *elem) { return None; }
        let (data, len) = match (self.kind(base), self.kind(src)) {
            (TyKind::Slice(_), TyKind::Slice(t)) if t == *elem => {
                let r = self.to_leaves(value.clone(), ty);
                (r[0], r[1])
            }
            (TyKind::Adt(a, ..), TyKind::Adt(b, params, _)) if a == b && u.core_path(&["vec", "Vec"]) == Some(a)
                && u.tcx.tys.list(params).iter().all(|t| super::mono_fold::covered_by_caller(u, &self.b.args, *t)) => {
                let p = self.to_leaves(value.clone(), ty)[0];
                let fields = &self.layout(src).fields;
                let data = self.f.vreg(Cls::I);
                let len = self.f.vreg(Cls::I);
                self.emit(Inst::Load(self.pmem(), data, p, fields[0] as i32));
                self.emit(Inst::Load(self.pmem(), len, p, fields[2] as i32));
                (data, len)
            }
            _ => return None,
        };
        Some(self.slice_iter(*elem, data, len, ret))
    }

    /// A step branches directly to the empty arm and returns the item on
    /// the fall-through path. Write back before the loop body: continue,
    /// short circuiting and borrowed iterators all observe the same state.
    fn core_next(&mut self, next: &Instance, state: &Place, iter: TyId, item: TyId, exit: u32) -> Option<Val> {
        let u = self.u;
        let tys = &u.tcx.tys;
        let lang = |li| u.tcx.lang_items.get(li);
        let TyKind::Adt(ad, args, _) = self.kind(iter) else { return None };
        if !matches!(self.core_trait_receiver(next, LangItem::IteratorNext)?, TyKind::Adt(a, ..) if a == ad)
            || !super::mono_fold::covered_by_caller(u, &self.b.args, iter) { return None; }
        let [inner] = tys.list(args) else { return None };
        let inner = *inner;
        let name = u.prog.name(ad);
        let core = |module| u.core_path(&[module, name]) == Some(ad);
        match name {
            "Range" | "RangeInclusive" if self.is_prim_int(inner) && item == inner => {
                let inclusive = lang(LangItem::RangeInclusiveStruct) == Some(ad);
                if !inclusive && lang(LangItem::Range) != Some(ad) { return None; }
                let (p, _) = self.project(state, iter, 0, 0);
                let (q, _) = self.project(state, iter, 0, 1);
                let exhausted = inclusive.then(|| self.project(state, iter, 0, 2));
                if let Some((flag, ty)) = &exhausted {
                    let v = self.read_place(flag, *ty);
                    let done = self.to_leaves(v, *ty)[0];
                    let compare = self.f.block();
                    self.term(Term::Branch(done, exit, compare));
                    self.switch(compare);
                }
                let a = self.read_place(&p, inner);
                let b = self.read_place(&q, inner);
                let cur = self.to_leaves(a.clone(), inner);
                let end = self.to_leaves(b, inner);
                let wide = self.is_wide(inner);
                let signed = if wide { self.wide_signed(inner) } else { self.int_ty(inner).signed };
                let more = if wide {
                    let op = if inclusive { BinOp::Le } else { BinOp::Lt };
                    self.wide_cmp(op, signed, (cur[0], cur[1]), (end[0], end[1]))
                } else {
                    self.icmp(if inclusive { Cond::Le } else { Cond::Lt }, signed, cur[0], end[0])
                };
                let step = self.f.block();
                self.term(Term::Branch(more, step, exit));
                self.switch(step);
                // RangeInclusive records overflow, including at the signed
                // maximum. A wrapped start alone would restart iteration.
                let (new, overflow) = if wide {
                    let one = (self.iconst(1), self.iconst(0));
                    let (lo, hi) = self.wide_arith(BinOp::Add, signed, (cur[0], cur[1]), one).unwrap();
                    let wrapped = inclusive.then(|| self.wide_cmp(BinOp::Lt, signed, (lo, hi), (cur[0], cur[1])));
                    (SmallVRegs::pair(lo, hi), wrapped)
                } else {
                    let n = self.f.vreg(Cls::I);
                    self.emit(Inst::IBinI(IOp::Add, self.int_ty(inner), n, cur[0], 1));
                    let wrapped = inclusive.then(|| self.icmp(Cond::Lt, signed, n, cur[0]));
                    (SmallVRegs::single(n), wrapped)
                };
                if let (Some((flag, ty)), Some(wrapped)) = (exhausted, overflow) {
                    self.write_place(&flag, ty, Val::L(SmallVRegs::single(wrapped)));
                }
                self.write_place(&p, inner, Val::L(new));
                Some(a)
            }
            "Iter" | "IterMut" if core("slice") => {
                let (p, pt) = self.project(state, iter, 0, 0);
                let (q, qt) = self.project(state, iter, 0, 1);
                let cur = self.read_place(&p, pt);
                let end = self.read_place(&q, qt);
                let a = self.to_leaves(cur.clone(), pt)[0];
                let b = self.to_leaves(end, qt)[0];
                let more = self.icmp(Cond::Ne, false, a, b);
                let step = self.f.block();
                self.term(Term::Branch(more, step, exit));
                self.switch(step);
                let size = self.layout(inner).size;
                let n = self.f.vreg(Cls::I);
                if size == 0 {
                    self.emit(Inst::IBinI(IOp::Sub, self.ptr_ty(), n, b, 1));
                    self.write_place(&q, qt, Val::L(SmallVRegs::single(n)));
                } else {
                    self.emit(Inst::IBinI(IOp::Add, self.ptr_ty(), n, a, size as i64));
                    self.write_place(&p, pt, Val::L(SmallVRegs::single(n)));
                }
                Some(cur)
            }
            "ChunksExact" | "ChunksExactMut" if core("slice") => {
                let (p, pt) = self.project(state, iter, 0, 0);
                let (q, qt) = self.project(state, iter, 0, 2);
                let slice = self.read_place(&p, pt);
                let size = self.read_place(&q, qt);
                let slice = self.to_leaves(slice, pt);
                let size = self.to_leaves(size, qt)[0];
                let more = self.icmp(Cond::Ge, false, slice[1], size);
                let step = self.f.block();
                self.term(Term::Branch(more, step, exit));
                self.switch(step);
                let ptr = self.element_ptr(slice[0], size, inner);
                let len = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Sub, self.ptr_ty(), len, slice[1], size));
                self.write_place(&p, pt, Val::L(SmallVRegs::pair(ptr, len)));
                Some(Val::L(SmallVRegs::pair(slice[0], size)))
            }
            "Enumerate" | "Copied" | "Cloned" if core("iter") => {
                let enumerate = name == "Enumerate";
                let ty = if enumerate {
                    let TyKind::Tuple(fields) = self.kind(item) else { return None };
                    *tys.list(fields).get(1)?
                } else {
                    if name == "Cloned" {
                        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
                        let tr = TraitRef::new(tys, lang(LangItem::TrivialClone)?, &[GenericArg::Type(item)]);
                        if !u.tcx.type_implements_trait(&u.prog, env, tr).must_apply_modulo_regions() { return None; }
                    }
                    tys.intern(TyKind::Ref(false, item, crate::types::RegionId::ERASED))
                };
                let next = self.trait_instance(lang(LangItem::Iterator)?, "next", &[inner])?;
                let (it, _) = self.project(state, iter, 0, 0);
                let value = self.core_next(&next, &it, inner, ty, exit)?;
                if !enumerate {
                    let p = self.to_leaves(value, ty)[0];
                    return Some(self.read_place(&Place::Mem(p, 0), item));
                }
                let (count, word) = self.project(state, iter, 0, 1);
                let index = self.read_place(&count, word);
                let old = self.to_leaves(index.clone(), word)[0];
                let new = self.inc_count(old);
                self.write_place(&count, word, Val::L(SmallVRegs::single(new)));
                Some(self.build_record(item, 0, vec![(index, word), (value, ty)]))
            }
            _ => None,
        }
    }

    /// `for p in it` over an Iterator: `loop { match it.next() { Some(p) => body, None => break } }`.
    pub(super) fn lower_for_iterator(&mut self, p: PatId, it: ExprId, b: BlockId, l: Option<(u32, u32)>) {
        let (next, nargs) = self.b.for_next.get(&it.0).cloned().unwrap();
        let nargs = self.mono_list(nargs);
        let (into, iargs, iter_t) = self.b.for_into[&it.0].clone();
        let iargs = self.mono_list(iargs);
        let iter_t = self.monomorphize(iter_t);
        let head_t = self.body_ty(it);
        let head_v = self.lower_expr(it);
        let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), into, &iargs);

        let iter_v = self.borrowed_iter(&instance, &head_v, head_t, iter_t)
            .unwrap_or_else(|| self.emit_instance(instance, vec![(head_v, head_t)], iter_t));
        // the iterator lives in memory for the loop (next takes &mut self)
        let pl = self.val_to_place(iter_v);
        let iter_addr = self.place_addr(&pl, iter_t);
        let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), next, &nargs);

        let opt_t = self.iterator_option(next, &nargs);
        let head = self.f.block();
        let exit = self.f.block();
        self.goto(head);
        self.switch(head);
        let (v, ft) = self.next_or_exit(&instance, iter_addr, iter_t, opt_t, exit);
        // the iterator is a temporary of the loop: an early exit out of the loop (return, `?`,
        // a break to an outer loop) drops it too (Reference destructors.scope: the `for`
        // iterator lives for the whole loop)
        let iter_temp = self.stmt_temps.len();
        self.stmt_temps.push((iter_addr, iter_t, None));
        self.push_scope();
        if !matches!(self.ast().pat(p), Pat::Ident { by_ref: false, sub, .. } if sub.is_none()) && self.needs_drop_glue(ft) {
            // `for _ in ..` / `for (a, _) in ..`: the item lives to the end of the iteration
            let top = self.scope_marks.len() - 1;
            self.bind_pat_owned(p, v, ft, top);
        } else {
            self.bind_pat(p, v, ft);
        }
        self.loops.push(LoopCx { label: l, brk: exit, cont: head, result: None, scope_depth: self.scope_marks.len() - 1, temps_depth: self.stmt_temps.len() });
        self.lower_block_tscope(b);
        self.loops.pop();
        self.pop_scope();
        self.stmt_temps.truncate(iter_temp);
        self.back_edge(head);
        self.switch(exit);
        // the iterator itself is dropped after the loop
        self.drop_at(iter_addr, iter_t);
    }

    /// A bundled Try impl followed by the corresponding bundled FromResidual
    /// only changes the success type, and (for Result) converts the error.
    /// Check both selected impls. A user type can accept a core residual.
    fn core_try(&self, branch: &Instance, residual: &Instance, src: TyId, dst: TyId) -> Option<(LangItem, LangItem, Option<Instance>)> {
        let u = self.u;
        if u.prog.prelude_crate != Some(u.core_crate) { return None; }
        let (TyKind::Adt(ad, from, _), TyKind::Adt(out, to, _)) = (self.kind(src), self.kind(dst)) else { return None };
        if ad != out { return None; }
        let (from, to) = (u.tcx.tys.list(from), u.tcx.tys.list(to));
        let lang = |li| u.tcx.lang_items.get(li);
        let option = lang(LangItem::Option) == Some(ad);
        if !option && u.core_path(&["result", "Result"]) != Some(ad) { return None; }
        for (instance, li) in [(branch, LangItem::TryTraitBranch), (residual, LangItem::TryTraitFromResidual)] {
            if !matches!(self.core_trait_receiver(instance, li)?, TyKind::Adt(id, ..) if id == ad) { return None; }
        }
        if !from.iter().chain(to).all(|t| super::mono_fold::covered_by_caller(u, &self.b.args, *t)) { return None; }
        if option {
            return Some((LangItem::OptionSome, LangItem::OptionNone, None));
        }
        let ([_, err], [_, target]) = (from, to) else { return None };
        let convert = if err == target { None } else {
            let tr = u.core_path(&["convert", "From"])?;
            Some(self.trait_instance(tr, "from", &[*target, *err])?)
        };
        Some((LangItem::ResultOk, LangItem::ResultErr, convert))
    }

    /// rustc_ast_lowering/src/expr.rs:1945-2033 @8d1a764.
    pub(super) fn lower_try(&mut self, e: ExprId, x: ExprId, t: TyId) -> Val {
        let xt = self.body_ty(x);
        let v = self.lower_expr(x);
        let (branch, args, flow) = self.b.try_branch[&e.0].clone();
        let args = self.mono_list(args);
        let env = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
        let branch = Instance::expect_resolve(&self.u.tcx, &self.u.prog, env.clone(), branch, &args);
        let (fd, args) = self.b.try_from_residual[&e.0].clone();
        let args = self.mono_list(args);
        let residual = Instance::expect_resolve(&self.u.tcx, &self.u.prog, env, fd, &args);
        let scope = self.loops.iter().rposition(|l| l.label.is_some_and(|x| x.0 == TRY_SCOPE));
        let target = scope.map_or(self.ret_ty, |i| self.loops[i].result.as_ref().unwrap().1);
        let direct = self.core_try(&branch, &residual, xt, target);
        let (v, flow, success, failure) = if let Some((ok, err, _)) = &direct {
            (v, xt, *ok, *err)
        } else {
            let flow = self.monomorphize(flow);
            (self.emit_instance(branch, vec![(v, xt)], flow), flow, LangItem::ControlFlowContinue, LangItem::ControlFlowBreak)
        };
        let place = self.val_to_place(v);
        let fail = self.f.block();
        let vi_ok = self.variant_index(flow, success);
        self.test_tag(&place, flow, vi_ok, fail);
        let ok_blk = self.cur;
        self.switch(fail);
        let vi_err = self.variant_index(flow, failure);
        let r = if matches!(failure, LangItem::OptionNone) {
            self.build_enum(target, self.variant_index(target, failure), vec![])
        } else {
            let (ep, et) = self.project(&place, flow, vi_err, 0);
            let ev = self.read_place(&ep, et);
            if let Some((_, _, convert)) = direct {
                let (ev, et) = if let Some(convert) = convert {
                    let TyKind::Adt(_, args, _) = self.kind(target) else { unreachable!() };
                    let dst = self.u.tcx.tys.list(args)[1];
                    (self.emit_instance(convert, vec![(ev, et)], dst), dst)
                } else { (ev, et) };
                self.build_enum(target, self.variant_index(target, failure), vec![(ev, et)])
            } else {
                self.emit_instance(residual, vec![(ev, et)], target)
            }
        };
        // The residual leaves the innermost try block or returns from the function.
        match scope {
            Some(i) => self.exit_value_scope(i, r),
            None => self.ret_val_early(r, self.ret_ty),
        }
        self.switch(ok_blk);
        let (pp, _) = self.project(&place, flow, vi_ok, 0);
        self.read_place(&pp, t)
    }

    /// `try { stmts; tail }` (rustc_ast_lowering lower_expr_try_block): a block the `?`s inside
    /// leave with their residual's `FromResidual::from_residual` (lower_try), whose value is
    /// `Try::from_output(tail)` (`from_output(())` without a tail).
    pub(super) fn lower_try_block(&mut self, e: ExprId, b: BlockId, t: TyId) -> Val {
        let brk = self.f.block();
        let res = self.result_place(t);
        self.loops.push(LoopCx { label: Some((TRY_SCOPE, 0)), brk, cont: brk, result: Some((res.clone(), t)), scope_depth: self.scope_marks.len(), temps_depth: self.stmt_temps.len() });
        let v = self.lower_block(b);
        self.loops.pop();
        if self.dead_blk != Some(self.cur) && !self.cur_unreachable() {
            let (fd, args, output) = self.b.try_branch[&e.0].clone();
            let args = self.mono_list(args);
            let output = self.monomorphize(output);
            let env = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
            let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, env, fd, &args);
            let r = self.emit_instance(instance, vec![(v, output)], t);
            self.write_place(&res, t, r);
        }
        self.goto(brk);
        self.switch(brk);
        self.read_place(&res, t)
    }

    pub(super) fn test_variant(&mut self, p: PatId, place: &Place, t: TyId, fail: u32) {
        if let Some(Res::Def(d)) = self.b.pat_res.get(&p.0).copied() {
            if self.u.prog.def(d).kind == DefKind::Variant {
                let vi = self.u.prog.def(d).sub;
                self.test_tag(place, t, vi, fail);
            }
        }
    }

    /// The enum value at `place: t`'s tag decoded as variant tests compare it (`variant_key`; one
    /// vreg, two for a 128-bit tag).
    pub(super) fn read_tag(&mut self, place: &Place, t: TyId) -> Option<SmallVRegs> {
        let l = self.layout(t);
        match place {
            Place::Mem(b, o) => self.load_disc(*b, *o, t, false),
            // A zero-sized enum can still have one inhabited variant. Its discriminant
            // comes from TagEnc::Single, even though the value has no registers.
            Place::Regs(r) if !r.is_empty() || matches!(l.enc, crate::layout::TagEnc::Single(_)) => {
                let raw = match (l.tag, &l.leaves) {
                    (Some((toff, Mem::Int(bytes, _))), Some(lv)) => {
                        let first = lv.iter().position(|x| x.off == toff).unwrap();
                        r[first..first + if bytes == 16 { 2 } else { 1 }].iter().copied().collect()
                    }
                    _ => r.first().copied().into_iter().collect(),
                };
                let adt = match self.kind(t) {
                    TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d),
                    _ => None,
                };
                match adt {
                    Some(adt) => {
                        let pos = ((self.b.file as u64) << 32) | self.pos as u64;
                        let cur = self.cur;
                        glue::emit_decode_tag_regs(self.u, &mut self.f, cur, pos, raw, &l, &adt, false)
                    }
                    None => Some(raw),
                }
            }
            _ => None,
        }
    }

    pub(super) fn test_tag(&mut self, place: &Place, t: TyId, vi: u32, fail: u32) {
        let adt = match self.kind_ref(t) {
            TyKind::Adt(d, _, _) => self.u.tcx.adts.get(d),
            _ => None,
        };
        let adt = match adt {
            Some(a) => a,
            None => return,
        };
        if adt.variants.len() <= 1 {
            return;
        }
        let l = self.layout(t);
        let Some(discr) = variant_key(self.u, &l, &adt, vi) else { return; };
        let disc128 = discr.signed_value();
        let disc = disc128 as i64;
        let Some(tag) = self.read_tag(place, t) else { return; };
        let k = self.iconst(disc);
        let c = if tag.len() == 2 {
            let hi = self.iconst((disc128 as u128 >> 64) as i64);
            self.wide_cmp(BinOp::Eq, false, (tag[0], tag[1]), (k, hi))
        } else { self.icmp(Cond::Eq, true, tag[0], k) };
        let ok = self.f.block();
        self.term(Term::Branch(c, ok, fail));
        self.switch(ok);
    }

    /// Byte equality of `la` bytes at `pa` and `lb` bytes at `pb` (`str` / byte-slice / byte-array
    /// patterns and `==`), inline where it is cheap: unequal lengths are unequal without a call (most
    /// arms of a `match s { "lit" => .. }`), a length known here of up to 16 bytes compares one or two
    /// overlapping words of each side (the literal's words fold to immediates from read-only data), and
    /// only equal lengths beyond that, or unknown ones, call `rt_str_eq`.
    pub(super) fn bytes_eq(&mut self, pa: VReg, la: VReg, pb: VReg, lb: VReg) -> VReg {
        let (ka, kb) = {
            let insts = &self.f.blocks[self.cur as usize].insts;
            (const_of(insts, insts.len(), la), const_of(insts, insts.len(), lb))
        };
        let n = match (ka, kb) {
            (Some(x), Some(y)) if x != y => return self.iconst(0),
            (Some(x), _) | (_, Some(x)) => Some(x),
            _ => None,
        };
        let res = self.f.vreg(Cls::I);
        let same_len = match (ka, kb) {
            (Some(_), Some(_)) => None,
            _ => Some(self.icmp(Cond::Eq, false, la, lb)),
        };
        let join = self.f.block();
        if let Some(c) = same_len {
            self.emit(Inst::Iconst(res, 0));
            let eq = self.f.block();
            self.term(Term::Branch(c, eq, join));
            self.switch(eq);
        }
        let r = match n {
            Some(0) => self.iconst(1),
            Some(n @ 1..=16) => {
                let w: i64 = if n >= 8 { 8 } else if n >= 4 { 4 } else if n >= 2 { 2 } else { 1 };
                let word = |s: &mut Self, off: i64| {
                    let x = s.f.vreg(Cls::I);
                    let y = s.f.vreg(Cls::I);
                    s.emit(Inst::Load(Mem::Int(w as u8, false), x, pa, off as i32));
                    s.emit(Inst::Load(Mem::Int(w as u8, false), y, pb, off as i32));
                    s.icmp(Cond::Eq, false, x, y)
                };
                let e0 = word(self, 0);
                if n > w {
                    let e1 = word(self, n - w);
                    self.ibin(IOp::And, false, e0, e1)
                } else {
                    e0
                }
            }
            _ => {
                let rt = self.u.rs.str_eq;
                let c = self.f.vreg(Cls::I);
                self.emit(Inst::Call(Callee::Host(rt), vec![pa, la, pb, lb], vec![c]));
                c
            }
        };
        self.emit(Inst::Mov(res, r));
        self.goto(join);
        self.switch(join);
        res
    }

    pub(super) fn eq_vals(&mut self, a: Val, b: Val, t: TyId) -> VReg {
        let k = self.kind(t);
        match k {
            TyKind::Float(_) => {
                let f64_ = self.is_f64(t);
                let a = self.to_leaves(a, t);
                let b = self.to_leaves(b, t);
                let c = self.f.vreg(Cls::I);
                self.emit(Inst::FCmp(Cond::Eq, f64_, c, a[0], b[0]));
                c
            }
            TyKind::Ref(_, inner, _) if matches!(self.kind_ref(inner), TyKind::Slice(el) if matches!(self.kind_ref(*el), TyKind::Int(_) | TyKind::Bool | TyKind::Char)) => {
                // `&[u8]` against a byte-string pattern: equal lengths and bytes
                let el = match self.kind(inner) {
                    TyKind::Slice(el) => el,
                    _ => inner,
                };
                let es = self.layout(el).size.max(1) as i64;
                let a = self.to_leaves(a, t);
                let b = self.to_leaves(b, t);
                let k = self.iconst(es);
                let la = self.ibin(IOp::Mul, false, a[1], k);
                let lb = self.ibin(IOp::Mul, false, b[1], k);
                self.bytes_eq(a[0], la, b[0], lb)
            }
            // `&[u8; N]` against a byte-string pattern (`match &tag { b"head" => .. }`): the bytes
            // (Reference patterns.md [patterns.literal]: compared by value; it compared pointers)
            TyKind::Ref(_, inner, _) if matches!(self.kind_ref(inner), TyKind::Array(el, _) if matches!(self.kind_ref(*el), TyKind::Int(_) | TyKind::Bool | TyKind::Char)) => {
                let size = self.layout(inner).size as i64;
                let a = self.to_leaves(a, t);
                let b = self.to_leaves(b, t);
                let n = self.iconst(size);
                self.bytes_eq(a[0], n, b[0], n)
            }
            TyKind::Ref(_, inner, _) if matches!(self.kind_ref(inner), TyKind::Str) => {
                let a = self.to_leaves(a, t);
                let b = self.to_leaves(b, t);
                self.bytes_eq(a[0], a[1], b[0], b[1])
            }
            _ => {
                let a = self.to_leaves(a, t);
                let b = self.to_leaves(b, t);
                // all leaves equal
                let mut acc: Option<VReg> = None;
                for i in 0..a.len().min(b.len()) {
                    let c = self.f.vreg(Cls::I);
                    if self.f.vregs[a[i].0 as usize] == Cls::I {
                        self.emit(Inst::ICmp(Cond::Eq, false, c, a[i], b[i]));
                    } else {
                        let f64_ = self.f.vregs[a[i].0 as usize] == Cls::F64;
                        self.emit(Inst::FCmp(Cond::Eq, f64_, c, a[i], b[i]));
                    }
                    acc = Some(match acc {
                        None => c,
                        Some(p) => {
                            let d = self.f.vreg(Cls::I);
                            self.emit(Inst::IBin(IOp::And, U64, d, p, c));
                            d
                        }
                    });
                }
                match acc {
                    Some(c) => c,
                    None => self.iconst(1),
                }
            }
        }
    }

    // ------------------------------------------------------------ control flow

    /// Branches on a boolean condition expression (handles `let` chains with `&&`).
    pub(super) fn lower_cond(&mut self, c: ExprId, t: u32, f: u32) {
        let ast = self.ast();
        match &ast.expr(c).kind() {
            ExprKind::Let(p, x) => {
                self.want_mut = self.pat_binds_mut_ref(*p);
                let m0 = self.stmt_temps.len();
                let rescope = self.cond_rescope.take();
                let (place, pt, root, temp) = self.scrutinee(*x);
                self.cond_rescope = rescope;
                self.want_mut = false;
                // the scrutinee's temporaries exist only on paths through this `let` (a chain
                // `a && let x = f()` may skip it): they get drop flags
                for k in m0..self.stmt_temps.len() {
                    if self.stmt_temps[k].2.is_none() {
                        let fl = self.f.vreg(Cls::I);
                        self.entry_inits.push(Inst::Iconst(fl, 0));
                        self.emit(Inst::Iconst(fl, 1));
                        self.stmt_temps[k].2 = Some(fl);
                    }
                }
                // edition 2024: they belong to the `if let`'s scope, declared before this let's
                // bindings (dropped after them, before the earlier lets' bindings)
                let bind_pos = rescope.map(|d| self.scope_local_range(d).len());
                if let Some(d) = rescope {
                    let ts = self.stmt_temps.split_off(m0.min(self.stmt_temps.len()));
                    for x in ts {
                        self.push_scope_temp(d, x);
                    }
                }
                let fail = self.f.block();
                self.test_pat(*p, &place, pt, fail);
                let saved = (self.match_root, self.pat_path.take(), self.match_scrut.replace(*x));
                self.match_root = root;
                self.pat_path = self.root_path(*x, root, &temp);
                self.bind_pat_place(*p, &place, pt);
                self.match_root = saved.0;
                self.pat_path = saved.1;
                self.match_scrut = saved.2;
                // an rvalue scrutinee lives to the end of the statement (bindings may
                // borrow it); parts moved out clear its flag
                if let (Some(MatchRoot::Temp(fl)), Some(tp)) = (root, &temp) {
                    let (a, tt) = (tp.addr, tp.ty);
                    match (rescope, bind_pos) {
                        (Some(d), Some(pos)) => self.push_scope_temp_at(d, (a, tt, Some(fl)), pos),
                        _ => self.stmt_temps.push((a, tt, Some(fl))),
                    }
                }
                self.goto(t);
                self.switch(fail);
                self.goto(f);
            }
            ExprKind::Binary(BinOp::And, a, b) => {
                let mid = self.f.block();
                self.lower_cond(*a, mid, f);
                self.switch(mid);
                self.lower_cond(*b, t, f);
            }
            ExprKind::Binary(BinOp::Or, a, b) => {
                let mid = self.f.block();
                self.lower_cond(*a, t, mid);
                self.switch(mid);
                self.lower_cond(*b, t, f);
            }
            ExprKind::Paren(x) if !matches!(ast.expr(*x).kind(), ExprKind::Let(..)) => self.lower_cond(*x, t, f),
            // `!c` of a bool (not an overloaded `Not`): the branch of `c`, its targets swapped
            ExprKind::Unary(UnOp::Not, x) if !self.b.binops.contains_key(&c.0) && matches!(self.kind(self.body_ty(*x)), TyKind::Bool) && !matches!(ast.expr(*x).kind(), ExprKind::Let(..)) => self.lower_cond(*x, f, t),
            _ => {
                // a condition is a terminating scope: its temporaries (`c.borrow().len() == 0`)
                // are dropped before either branch runs
                let mark = self.stmt_temps.len();
                let ct = self.body_ty(c);
                let rescope = self.cond_rescope.take();
                let v = self.lower_expr(c);
                self.cond_rescope = rescope;
                let v = self.to_leaves(v, ct);
                self.drop_stmt_temps_from(mark);
                if v.is_empty() {
                    self.goto(f);
                } else {
                    self.term(Term::Branch(v[0], t, f));
                }
            }
        }
    }

    /// Every local guard `g` declares, at any depth, in source order: its `let` chain's, and those
    /// of the `let` statements, `match` arms, `if let`s and loops inside it. Not a closure's, an
    /// async block's or an inline const's: those bodies are lowered on their own.
    pub(super) fn guard_binding_locals(&self, g: ExprId, out: &mut Vec<u32>) {
        use relax_types::ast_visit::{walk_expr, Visitor};
        struct Pats<'a> {
            ast: &'a Ast,
            pats: Vec<PatId>,
        }
        impl<'a> Visitor<'a> for Pats<'a> {
            fn ast(&self) -> &'a Ast {
                self.ast
            }
            // a binding pattern as a whole (pat_binding_locals walks into it)
            fn pat(&mut self, p: PatId) {
                self.pats.push(p);
            }
            fn expr(&mut self, e: ExprId) {
                if !matches!(self.ast.expr(e).kind(), ExprKind::Closure(_) | ExprKind::Async(..) | ExprKind::ConstBlock(_)) {
                    walk_expr(self, e);
                }
            }
        }
        let mut v = Pats { ast: self.ast(), pats: Vec::new() };
        v.expr(g);
        for p in v.pats {
            self.pat_binding_locals(p, out);
        }
    }

    /// Does an `if` condition bind (`let` alone or in a `&&` chain)?
    pub(super) fn cond_has_let(&self, c: ExprId) -> bool {
        match &self.ast().expr(c).kind() {
            ExprKind::Let(..) => true,
            ExprKind::Binary(BinOp::And | BinOp::Or, a, b) => self.cond_has_let(*a) || self.cond_has_let(*b),
            ExprKind::Paren(x) => self.cond_has_let(*x),
            _ => false,
        }
    }

    /// The value of `e` is owned by the expression (an rvalue, or a field of one: `make().1`
    /// moves the field out of the temporary), not by a local / static / pointee place.
    pub(super) fn rvalue_rooted(&mut self, e: ExprId) -> bool {
        match &self.ast().expr(e).kind() {
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                // a field reached through an autoderef of a reference, raw pointer or overloaded
                // Deref (`get().desc`, `src(0)?.desc`) lies in the pointee: a place the
                // expression only borrows (rustc as_place.rs: the base is a temporary of the
                // pointer type, the field a place behind its Deref projection). Only a Box's
                // contents are owned by the temporary holding it.
                let derefs = self.b.field_idx.get(&e.0).map_or(0, |&(d, _)| d);
                let mut t = self.body_ty(*x);
                for _ in 0..derefs {
                    match self.box_inner(t) {
                        Some(inner) => t = inner,
                        None => return false,
                    }
                }
                self.rvalue_rooted(*x)
            }
            ExprKind::Paren(x) => self.rvalue_rooted(*x),
            // `*tmp` of a temporary Box whose contents need drop is lowered as the owned contents
            // (the allocation freed at once, see lower_expr): a value like any rvalue
            ExprKind::Unary(UnOp::Deref, x) => self.temp_box_deref(*x),
            _ => !self.is_place_expr(e),
        }
    }

    /// A field projection of a value expression (`mk().0`, `three().1.0`, `(*tmp_box).a`; no
    /// autoderef): the value expression and the field path into it. rustc expr_as_place
    /// (rustc_mir_build/src/builder/expr/as_place.rs): the projection's base is not a place, so
    /// it becomes one temporary (as_temp, with its temporary scope) and the projection is a
    /// place inside it -- moves out of it are move paths of that temporary.
    pub(super) fn rvalue_proj(&mut self, e: ExprId) -> Option<(ExprId, Vec<(u32, u32)>)> {
        match &self.ast().expr(e).kind() {
            ExprKind::Paren(x) => self.rvalue_proj(*x),
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                let x = *x;
                let (0, fi) = *self.b.field_idx.get(&e.0)? else { return None };
                let (root, mut path) = match self.rvalue_proj(x) {
                    Some(v) => v,
                    // the base is the value expression (a call, a literal, `*tmp_box`; or a
                    // projection through an autoderef, lowered as a value of its own)
                    None if self.rvalue_rooted(x) => (x, Vec::new()),
                    None => return None,
                };
                path.push((0, fi));
                Some((root, path))
            }
            _ => None,
        }
    }

    /// Lowers the value expression `root` of an rvalue_proj into a temporary with a drop flag
    /// (set) and projects `path` in it: (temporary's address, its type, flag, place, place's
    /// type). The caller registers the temporary; moves out of the place clear their part of it
    /// (moved_temp_part), so its drop is the elaborated drop of what was not moved (rustc
    /// elaborate_drop.rs open_drop_for_adt / drop_ladder: per-field move paths, the fields that
    /// remain dropped in declaration order).
    pub(super) fn lower_rvalue_proj(&mut self, root: ExprId, path: &[(u32, u32)]) -> (VReg, TyId, VReg, Place, TyId) {
        let rt = self.body_ty(root);
        // an rvalue: its own subexpressions are not part of the place (want_mut ends)
        let saved = std::mem::replace(&mut self.want_mut, false);
        let v = self.lower_expr(root);
        self.want_mut = saved;
        let pl = self.val_to_place(v);
        let a = self.place_addr(&pl, rt);
        let f = self.f.vreg(Cls::I);
        self.entry_inits.push(Inst::Iconst(f, 0));
        self.emit(Inst::Iconst(f, 1));
        let (mut pl, mut pt) = (Place::Mem(a, 0), rt);
        for &(_, fi) in path {
            crate::boundary::note_field(self.u, self.b.def, &self.b.args, pt, fi);
            if !self.u.provided.is_empty() {
                self.check_provided_field(pt);
            }
            (pl, pt) = self.project(&pl, pt, 0, fi);
        }
        (a, rt, f, pl, pt)
    }

    /// `*x` moves the contents out of a temporary Box (x a value expression of type Box<T>, T
    /// with drop glue): lower_expr reads them and frees the allocation.
    pub(super) fn temp_box_deref(&mut self, x: ExprId) -> bool {
        if self.is_place_expr(x) {
            return false;
        }
        match self.box_inner(self.body_ty(x)) {
            Some(inner) => self.needs_drop_glue(inner),
            None => false,
        }
    }

    /// A struct update base that names memory the update does not own: a place reached through a
    /// reference or raw pointer (`..*self`, `..self.layout`, `..v[i]`) or a static. Its remaining
    /// fields are copied out (typeck requires them Copy: moving out of a borrow is E0507) and nothing
    /// of it is dropped; only a value expression's temporary owns what the update leaves behind.
    pub(super) fn base_is_borrowed_place(&self, e: ExprId) -> bool {
        match &self.ast().expr(e).kind() {
            ExprKind::Paren(x) => self.base_is_borrowed_place(*x),
            ExprKind::Path(_) => self.is_place_expr(e),
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                // auto-deref through a reference makes the projection a borrowed place
                let derefs = self.b.field_idx.get(&e.0).map_or(0, |&(d, _)| d);
                (derefs > 0 && self.box_inner(self.body_ty(*x)).is_none()) || self.base_is_borrowed_place(*x)
            }
            // `v[i]` through the Index trait is `*v.index(i)`: borrowed; an array's element is part of the array
            ExprKind::Index(x, _) => self.base_is_borrowed_place(*x) || !matches!(self.kind_ref(self.body_ty(*x)), TyKind::Array(..)),
            // `*r` of a reference or pointer: borrowed; `*b` of a Box temporary owns its contents
            ExprKind::Unary(UnOp::Deref, x) => self.box_inner(self.body_ty(*x)).is_none() || self.base_is_borrowed_place(*x),
            _ => false,
        }
    }

    pub(super) fn is_place_expr(&self, e: ExprId) -> bool {
        match &self.ast().expr(e).kind() {
            // statics are places: borrowed in place (`STATIC.method()`), never copied or dropped
            ExprKind::Path(_) => match self.b.res.get(&e.0) {
                Some(Res::Local(_)) => true,
                Some(Res::Def(d)) => matches!(self.u.prog.def(*d).kind, DefKind::Static | DefKind::ForeignStatic),
                _ => false,
            },
            ExprKind::Field(..) | ExprKind::TupleField(..) | ExprKind::Index(..) | ExprKind::Unary(UnOp::Deref, _) => true,
            ExprKind::Paren(x) => self.is_place_expr(*x),
            _ => false,
        }
    }

    /// The way the `Branch` that ends block `b` (to `tb` / `eb`) goes when its condition is a
    /// constant computed in that block from constants (a const parameter's value, comparisons,
    /// negation); None when it is not known.
    pub(super) fn known_branch(&self, b: u32, tb: u32, eb: u32) -> Option<bool> {
        let blk = self.f.blocks.get(b as usize)?;
        let Term::Branch(c, t, e) = blk.term else { return None };
        // (a `!c` condition branches on `c` with the targets swapped: lower_cond)
        let swapped = (t, e) == (eb, tb) && tb != eb;
        if (t, e) != (tb, eb) && !swapped { return None; }
        // Ordinary lowering only follows reaching definitions within this
        // block, stopping at the first write even when it cannot fold it.
        // The check walk can additionally use single-write entry values.
        fn value(insts: &[Inst], entry: &[Inst], writes: Option<&dyn Fn(VReg) -> u32>, used: &mut Vec<VReg>, v: VReg, depth: u32) -> Option<i128> {
            if depth > 8 { return None; }
            if let Some(writes) = writes {
                if writes(v) != 1 { return None; }
                used.push(v);
            }
            let at = insts.iter().rposition(|i| {
                let mut found = false;
                i.defs(|d| found |= d == v);
                found
            });
            let Some(at) = at else {
                if entry.is_empty() { return None; }
                return value(entry, &[], writes, used, v, depth);
            };
            let mut operand = |r| value(&insts[..at], entry, writes, used, r, depth + 1);
            match &insts[at] {
                Inst::Iconst(_, k) => Some(*k as i128),
                Inst::Mov(_, a) => operand(*a),
                Inst::ICmpI(cond, signed, _, a, k) => Some(cmp(*cond, *signed, operand(*a)?, *k as i128) as i128),
                Inst::ICmp(cond, signed, _, a, b) => Some(cmp(*cond, *signed, operand(*a)?, operand(*b)?) as i128),
                _ => None,
            }
        }
        fn cmp(c: Cond, signed: bool, x: i128, y: i128) -> bool {
            let (x, y) = if signed { (x as i64 as i128, y as i64 as i128) } else { (x as u64 as i128, y as u64 as i128) };
            match c { Cond::Eq => x == y, Cond::Ne => x != y, Cond::Lt => x < y, Cond::Le => x <= y, Cond::Gt => x > y, Cond::Ge => x >= y }
        }
        let mut used = Vec::new();
        let k = if self.fold {
            let writes = |v| rir_writes(&self.f, &self.entry_inits, v);
            value(&blk.insts, &self.entry_inits, Some(&writes), &mut used, c, 0)
        } else {
            value(&blk.insts, &[], None, &mut used, c, 0)
        };
        let known = k.map(|k| (k != 0) != swapped);
        if let Some(taken) = known {
            // lower_cond can emit several branches for `&&` / `||`. Knowing the
            // last operand does not rule out an earlier short-circuit edge to
            // the arm we would discard (`runtime && true`, for example).
            let discarded = if taken { eb } else { tb };
            if self.f.blocks.iter().enumerate().any(|(i, block)| i != b as usize && block.term.succs().any(|s| s == discarded)) {
                return None;
            }
        }
        if self.fold && known.is_some() { self.fold_regs.borrow_mut().extend(used); }
        known
    }

    pub(super) fn lower_if(&mut self, e: ExprId, c: ExprId, then: BlockId, els: Option<ExprId>, t: TyId) -> Val {
        let tb = self.f.block();
        let eb = self.f.block();
        let join = self.f.block();
        let res = self.result_place(t);
        // `if let` bindings live in a scope that ends with the then-block (Reference
        // destructors.md: the bindings of an if-let condition are dropped after the block;
        // `if let Some(g) = cell.try_borrow().ok() { .. }` releases g there)
        let let_scope = self.cond_has_let(c);
        let depth = self.scope_marks.len();
        if let_scope {
            self.push_scope();
        }
        // edition 2024 (if_let_rescope): the temporaries of an `if let` condition drop at the
        // end of the then block, after its bindings, and before the else block; before 2024
        // they belong to the enclosing statement
        let rescope = let_scope && self.u.prog.files[self.b.file as usize].edition_at(self.ast().expr(e).lo) >= 2024;
        let saved_rescope = self.cond_rescope.take();
        if rescope {
            self.cond_rescope = Some(depth);
        }
        self.lower_cond(c, tb, eb);
        self.cond_rescope = saved_rescope;
        // rustc_mir_transform SimplifyConstCondition: a branch on a constant (`if N != 0` once the
        // const parameter has its value) is taken one way, and its dead successor is not
        // lowered -- what it names (a constant that cannot be evaluated, a closure) is never
        // instantiated, as rustc's monomorphization collector never sees it
        let known = if let_scope { None } else { self.known_branch(self.cur, tb, eb) };
        if let Some(taken) = known { self.goto(if taken { tb } else { eb }); }
        self.switch(tb);
        // the body of an `if` and its `else` block are temporary scopes (Reference
        // destructors.scope.temporary: "The body of an if ... expression", "The else block")
        let mark = self.stmt_temps.len();
        if known == Some(false) {
            self.term(Term::Unreachable);
            self.dead();
        } else {
            let v = self.lower_block(then);
            // (a branch that diverged leaves no value: none is padded into the join's place)
            if !self.is_never(t) && self.dead_blk != Some(self.cur) {
                self.write_place(&res, t, v);
            }
        }
        self.drop_stmt_temps_from(mark);
        if let_scope {
            self.drop_scopes_from(depth);
        }
        self.goto(join);
        self.switch(eb);
        if let_scope {
            // the else path: a let of the chain that bound before a later condition failed
            // (`if let z = make() && false`) drops its bindings before the else block (rustc:
            // the condition's scope ends there); unbound ones have their flags clear
            self.drop_scopes_from(depth);
            self.truncate_scopes(depth);
        }
        if known == Some(true) {
            self.term(Term::Unreachable);
            self.dead();
        } else if let Some(x) = els {
            let mark = self.stmt_temps.len();
            let v = self.lower_expr_coerced(x, t);
            if !self.is_never(t) && self.dead_blk != Some(self.cur) {
                self.write_place(&res, t, v);
            }
            self.drop_stmt_temps_from(mark);
        }
        self.goto(join);
        self.switch(join);
        if self.is_never(t) {
            self.term(Term::Unreachable);
            self.dead();
            return self.unit();
        }
        self.read_place(&res, t)
    }

    /// The matched place and its owner for move tracking; with a temporary owner
    /// (MatchRoot::Temp) also the temporary for the caller to register (its address and type)
    /// and the scrutinee's field path in it.
    /// `matches!(x, pat if guard)` / `assert_matches!`: core expands both to a `match` with the
    /// pattern's arm and a fallback, so `x` is a match scrutinee like `lower_match`'s (rustc
    /// region.rs: no terminating scope; an rvalue -- or the base of a field of one, such as the
    /// guard in `matches!(m.lock().unwrap().phase, ..)` -- is a temporary of the enclosing
    /// statement, dropped at its end), and the pattern's bindings and the guard's temporaries
    /// belong to the arm. Returns the scrutinee place and the blocks entered on a match (arm
    /// left) and on no match / a failed guard; the current block is dead afterwards.
    pub(super) fn lower_macro_match(&mut self, x: ExprId, pat: Option<PatId>, guard: Option<ExprId>) -> (Place, TyId, u32, u32) {
        self.want_mut = pat.map_or(false, |p| self.pat_binds_mut_ref(p));
        let (place, pt, root, temp) = self.scrutinee(x);
        self.want_mut = false;
        if let (Some(MatchRoot::Temp(fl)), Some(tp)) = (root, &temp) {
            self.stmt_temps.push((tp.addr, tp.ty, Some(fl)));
        }
        let ok = self.f.block();
        let fail = self.f.block();
        if let Some(p) = pat {
            let gmark = self.stmt_temps.len();
            let combos = if guard.is_some() { self.or_combos(p, 1024) } else { None };
            self.enter_arm(x, p, guard, combos, true, &place, pt, root, &temp, fail, gmark);
            self.drop_stmt_temps_from(gmark);
            self.pop_scope();
            self.pop_scope();
        }
        self.goto(ok);
        (place, pt, ok, fail)
    }

    pub(super) fn scrutinee(&mut self, x: ExprId) -> (Place, TyId, Option<MatchRoot>, Option<ScrutTemp>) {
        let xt = self.body_ty(x);
        // `*tmp_box` of a temporary Box is the owned contents (temp_box_deref), not a place:
        // what the arms move out of it is tracked like any rvalue scrutinee
        let owned_deref = matches!(self.ast().expr(x).kind(), ExprKind::Unary(UnOp::Deref, b) if self.temp_box_deref(b));
        if self.is_place_expr(x) && !owned_deref {
            // a field of a value expression (`mk().0`, `three().1.0`): the place lies in one
            // temporary of the scrutinee's temporary scope (rustc expr_as_place: as_temp of the
            // base; region.rs: a match scrutinee is no terminating scope, so its temporaries
            // live to the end of the enclosing statement); what the arms move out of it is not
            // dropped with it
            if let Some((r, path)) = self.rvalue_proj(x) {
                if self.needs_drop_glue(self.body_ty(r)) {
                    let (a, rt, f, pl, pt) = self.lower_rvalue_proj(r, &path);
                    return (pl, pt, Some(MatchRoot::Temp(f)), Some(ScrutTemp { addr: a, ty: rt, path }));
                }
            }
            let (pl, pt) = self.lower_place(x);
            let root = self.place_root_local(x).map(MatchRoot::Local);
            (pl, pt, root, None)
        } else {
            let v = self.lower_expr(x);
            let mut place = self.val_to_place(v);
            let mut root = None;
            if self.needs_drop_glue(xt) {
                // keep the rvalue in memory with a flag; whatever is not moved out is
                // dropped after the match
                let a = self.place_addr(&place, xt);
                place = Place::Mem(a, 0);
                let f = self.f.vreg(Cls::I);
                // clear on every path: a guard lowered once per or-candidate registers one
                // such temporary per candidate, and only the paths that ran it set its flag
                self.entry_inits.push(Inst::Iconst(f, 0));
                self.emit(Inst::Iconst(f, 1));
                root = Some(MatchRoot::Temp(f));
                return (place, xt, root, Some(ScrutTemp { addr: a, ty: xt, path: Vec::new() }));
            }
            (place, xt, root, None)
        }
    }

    /// Enters a match arm whose pattern `pat` is tested against the scrutinee `place: pt` (unless
    /// `test` is false: a decision tree already did), failing to `next`: binds the pattern (moves
    /// out of the scrutinee tracked through `root` / `temp`) and runs the guard. Leaves two
    /// scopes pushed -- the pattern's bindings, then the guard's -- with the current block at the
    /// arm body; the caller pops them (see `lower_match`). `gmark`: the arm's first statement
    /// temporary. `combos`: the guarded arm's or-alternative candidates (`or_combos`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn enter_arm(&mut self, x: ExprId, pat: PatId, guard: Option<ExprId>, combos: Option<Vec<Vec<(u32, usize)>>>, test: bool, place: &Place, pt: TyId, root: Option<MatchRoot>, temp: &Option<ScrutTemp>, next: u32, gmark: usize) {
        if let (Some(g), Some(combos)) = (guard, combos) {
            // a guarded arm (rustc match lowering): each or-alternative combination is a
            // candidate of its own -- test it, bind (moves deferred), run the guard; a
            // failing guard tries the next alternative, then the next arm, with the
            // scrutinee untouched
            let body = self.f.block();
            let arm_depth = self.scope_marks.len();
            self.push_scope();
            let mut lis = Vec::new();
            self.pat_binding_locals(pat, &mut lis);
            for li in &lis {
                self.local_place(*li);
                // the pattern's bindings belong to the arm scope (registered before the
                // guard's scope is pushed)
                let lt = self.monomorphize(self.b.locals[*li as usize].ty);
                if self.needs_drop_glue(lt) && !self.scratch.foreign[*li as usize] {
                    self.flag_of(*li);
                }
            }
            // the guard's `let` bindings: a scope of their own, dropped before the guard's
            // temporaries and the pattern's bindings (rustc if-let guard scopes)
            self.push_scope();
            // the storage of every local the guard declares too, here, where every candidate's
            // path passes: a slot made while the first candidate's guard was lowered had its
            // address computed on that path alone, and a later candidate's guard bound into an
            // address never set
            let mut guard_lis = Vec::new();
            self.guard_binding_locals(g, &mut guard_lis);
            for li in guard_lis {
                self.local_place(li);
            }
            let n = combos.len();
            for (ci, combo) in combos.into_iter().enumerate() {
                let alt_fail = if ci + 1 == n { next } else { self.f.block() };
                self.or_force = combo.into_iter().collect();
                self.test_pat(pat, place, pt, alt_fail);
                let saved = (self.match_root, self.pat_path.take(), self.match_scrut.replace(x));
                self.match_root = root;
                self.pat_path = self.root_path(x, root, temp);
                self.defer_moves = Some(Vec::new());
                self.bind_pat_place(pat, place, pt);
                let pend = self.defer_moves.take().unwrap_or_default();
                self.match_root = saved.0;
                self.pat_path = saved.1;
                self.match_scrut = saved.2;
                self.or_force.clear();
                let gok = self.f.block();
                let gfail = self.f.block();
                // a guard is a temporary scope: its `let` scrutinee temporaries drop with its
                // bindings, in creation order
                let saved_rescope = self.cond_rescope.replace(self.scope_marks.len() - 1);
                self.lower_cond(g, gok, gfail);
                self.cond_rescope = saved_rescope;
                // (an if-let guard's temporaries: dropped when it fails, else at the
                // arm's end)
                // guard failed: the bindings were copies, nothing was moved; the guard's
                // own `let` bindings drop here
                self.switch(gfail);
                for li in &lis {
                    if let Some(f) = self.scratch.drop_flags[*li as usize] {
                        self.emit(Inst::Iconst(f, 0));
                    }
                }
                self.drop_scopes_from(arm_depth);
                self.clear_scope_temp_flags(arm_depth + 1);
                self.drop_stmt_temps_here(gmark);
                self.goto(alt_fail);
                self.switch(gok);
                for mv in pend {
                    self.do_move(mv);
                }
                self.goto(body);
                if ci + 1 < n {
                    self.switch(alt_fail);
                }
            }
            self.switch(body);
        } else {
            if test {
                self.test_pat(pat, place, pt, next);
            }
            let arm_depth = self.scope_marks.len();
            self.push_scope();
            let saved = (self.match_root, self.pat_path.take(), self.match_scrut.replace(x));
            self.match_root = root;
            self.pat_path = self.root_path(x, root, temp);
            // (a guarded arm here has too many or-candidates to try one by one: its moves
            // happen before the guard, as a dynamic or-dispatch has no single move set; a
            // failing guard then leaks the moved parts, never drops them twice)
            self.bind_pat_place(pat, place, pt);
            self.match_root = saved.0;
            self.pat_path = saved.1;
            self.match_scrut = saved.2;
            // the guard's scope (see the candidate path above)
            self.push_scope();
            if let Some(g) = guard {
                let body = self.f.block();
                let gfail = self.f.block();
                let saved_rescope = self.cond_rescope.replace(self.scope_marks.len() - 1);
                self.lower_cond(g, body, gfail);
                self.cond_rescope = saved_rescope;
                self.switch(gfail);
                let mut lis = Vec::new();
                self.pat_binding_locals(pat, &mut lis);
                for li in &lis {
                    if let Some(f) = self.scratch.drop_flags[*li as usize] {
                        self.emit(Inst::Iconst(f, 0));
                    }
                }
                self.drop_scopes_from(arm_depth);
                self.clear_scope_temp_flags(arm_depth + 1);
                self.drop_stmt_temps_here(gmark);
                self.goto(next);
                self.switch(body);
            }
        }
    }

    pub(super) fn do_move(&mut self, mv: PendingMove) {
        match mv {
            PendingMove::Field(r, p) => self.moved_field(r, &p),
            PendingMove::Local(r) => self.moved_local(r),
            PendingMove::TempPart(f, p) => self.moved_temp_part(f, &p),
            PendingMove::Temp(f) => self.emit(Inst::Iconst(f, 0)),
        }
    }

    /// The or-alternative combinations of pattern `p` in rustc's candidate order (the first
    /// or-pattern varies slowest): or-node -> chosen alternative; None past `cap`. Binding-free
    /// or-patterns are candidates too (rustc runs the guard once per matching alternative:
    /// or-patterns/search-via-bindings.rs counts the runs).
    pub(super) fn or_combos(&self, p: PatId, cap: usize) -> Option<Vec<Vec<(u32, usize)>>> {
        let ast = self.ast();
        let kids: Vec<PatId> = match ast.pat(p) {
            Pat::Ident { sub, .. } => sub.get().iter().copied().collect(),
            Pat::Paren(x) | Pat::Box(x) | Pat::Ref(_, x) => vec![*x],
            Pat::TupleStruct(r) => ast.list(ast.row(*r).fields).to_vec(),
            Pat::Tuple(v) | Pat::Slice(v) => ast.list(*v).to_vec(),
            Pat::Struct(r) => ast.list(ast.row(*r).fields()).iter().map(|f| f.pat).collect(),
            Pat::Or(alts) => {
                let mut out = Vec::new();
                for (i, a) in ast.list(*alts).iter().copied().enumerate() {
                    for mut c in self.or_combos(a, cap)? {
                        c.insert(0, (p.0, i));
                        out.push(c);
                        if out.len() > cap {
                            return None;
                        }
                    }
                }
                return Some(out);
            }
            _ => Vec::new(),
        };
        let mut acc: Vec<Vec<(u32, usize)>> = vec![Vec::new()];
        for k in kids {
            let cs = self.or_combos(k, cap)?;
            let mut nxt = Vec::new();
            for a in &acc {
                for c in &cs {
                    let mut x = a.clone();
                    x.extend(c.iter().copied());
                    nxt.push(x);
                    if nxt.len() > cap {
                        return None;
                    }
                }
            }
            acc = nxt;
        }
        Some(acc)
    }

    pub(super) fn lower_match(&mut self, x: ExprId, arms: &[Arm], t: TyId) -> Val {
        // an arm binding `ref mut` makes the scrutinee place mutable (DerefMut / IndexMut)
        let mutable = arms.iter().any(|a| self.pat_binds_mut_ref(a.pat));
        self.want_mut = mutable;
        let (place, pt, root, temp) = self.scrutinee(x);
        self.want_mut = false;
        // an rvalue scrutinee is a temporary of the enclosing statement (Reference
        // destructors.scope.temporary): it drops at the statement's end -- after the block's
        // locals for a pre-2024 tail `match` -- and when a panic unwinds out of an arm; parts
        // moved out clear its flag
        if let (Some(MatchRoot::Temp(fl)), Some(tp)) = (root, &temp) {
            self.stmt_temps.push((tp.addr, tp.ty, Some(fl)));
        }
        let join = self.f.block();
        let res = self.result_place(t);
        let live: Vec<Arm> = arms.iter().filter(|a| self.active(a.attrs)).copied().collect();
        // the or-alternative combinations of each guarded arm (see below)
        let combos: Vec<Option<Vec<Vec<(u32, usize)>>>> = live.iter().map(|a| if a.guard.is_some() { self.or_combos(a.pat, 1024) } else { None }).collect();
        let forced: Vec<bool> = live.iter().zip(&combos).map(|(a, c)| a.guard.is_some() && c.is_some()).collect();
        // the arms' tests as a decision tree (match_tree.rs): each arm is then entered where the
        // tree leaves it, and tested in order only after a failed guard or an undecided pattern
        let mut tree: Option<match_tree::Tree> = None;
        if live.len() >= 3 {
            let e: Vec<u32> = (0..=live.len()).map(|_| self.f.block()).collect();
            let post: Vec<u32> = (0..live.len()).map(|_| self.f.block()).collect();
            let mut tr = match_tree::Tree::new(e, post);
            let pats: Vec<PatId> = live.iter().map(|a| a.pat).collect();
            if let Some(root) = self.match_tree(&pats, &forced, &mut tr, &place, pt) {
                self.goto(root);
                tree = Some(tr);
            }
        }
        // which entries the tree (and the arms that fall through to later ones) reach
        let (mut need_e, mut need_post) = (vec![true; live.len()], vec![true; live.len()]);
        if let Some(tr) = &tree {
            need_e = tr.used_e.clone();
            need_post = tr.used_post.clone();
            for k in 0..live.len() {
                if k > 0 && (need_e[k - 1] || (live[k - 1].guard.is_some() && need_post[k - 1])) {
                    need_e[k] = true;
                }
                if need_e[k] && !forced[k] {
                    need_post[k] = true;
                }
            }
        }
        for (k, arm) in live.iter().enumerate() {
            let tree_mode = tree.is_some();
            let combos_path = forced[k];
            let next = match &tree {
                Some(tr) => tr.e[k + 1],
                None => self.f.block(),
            };
            if let Some(tr) = &tree {
                if !need_e[k] && !need_post[k] {
                    continue;
                }
                if need_e[k] {
                    self.switch(tr.e[k]);
                    if !combos_path {
                        self.test_pat(arm.pat, &place, pt, next);
                        self.goto(tr.post[k]);
                    }
                }
                if !combos_path {
                    self.switch(tr.post[k]);
                }
            }
            // the guard's temporaries (if-let guards) belong to the arm
            let gmark = self.stmt_temps.len();
            self.enter_arm(x, arm.pat, arm.guard.get(), combos[k].clone(), !tree_mode, &place, pt, root, &temp, next, gmark);
            let mark = self.stmt_temps.len();
            let v = self.lower_expr_coerced(arm.body, t);
            // (an arm that diverged, `return` or a `!` call, leaves no value to store)
            if !self.is_never(t) && self.dead_blk != Some(self.cur) {
                self.write_place(&res, t, v);
            }
            // an arm body is a terminating scope: its temporaries exist on this path only;
            // then the guard's bindings, its temporaries, the pattern's bindings
            self.drop_stmt_temps_from(mark);
            self.pop_scope();
            self.drop_stmt_temps_from(gmark);
            self.pop_scope();
            self.goto(join);
            if !tree_mode {
                self.switch(next);
            }
        }
        // no arm matched: unreachable for exhaustive matches
        if let Some(tr) = &tree {
            self.switch(tr.e[live.len()]);
        }
        self.term(Term::Unreachable);
        self.switch(join);
        if self.is_never(t) {
            self.term(Term::Unreachable);
            self.dead();
            return self.unit();
        }
        self.read_place(&res, t)
    }

    /// The jump back to source loop `head` (the end of its body, a `continue`). In a constant-
    /// evaluation twin's body it counts one step first, as rustc's CtfeLimit counts the block a
    /// successor of which dominates it (rustc_mir_transform/src/ctfe_limit.rs:16-40). Only source
    /// loops count: loops the lowering makes for what MIR does in one statement (an array repeat)
    /// are not steps.
    /// Is `x` a call of a const fn on promotable operands: in a const or static initializer,
    /// rustc's promoted (promote_consts.rs validate_call: promote_all_fn)? (Not its check that the
    /// call's block is no dead code: what this decides is only whose steps the call's are.)
    pub(super) fn promoted_call(&mut self, x: ExprId) -> bool {
        let ast = self.ast();
        let ExprKind::Call(f, args) = ast.expr(strip_paren(ast, x)).kind() else { return false };
        let TyKind::FnDef(d, ..) = self.kind(self.body_ty(f)) else { return false };
        self.u.tcx.fn_sig(&self.u.prog, d).is_some_and(|s| s.is_const()) && ast.list(args).iter().all(|a| self.promotable(*a))
    }

    /// The begin or end of a promoted's steps in a constant-evaluation twin (`promoted_call`).
    pub(super) fn promoted_steps(&mut self, begin: bool) {
        let (name, addr) = if begin { ("const_fuel_promoted", const_fuel_promoted_addr()) } else { ("const_fuel_promoted_end", const_fuel_promoted_end_addr()) };
        let rt = self.u.syms.intern(crate::syms::SymKind::Rt(name), addr);
        self.emit(Inst::Call(Callee::Host(rt), Vec::new(), Vec::new()));
    }

    pub(super) fn back_edge(&mut self, head: u32) {
        if self.ctfe_steps {
            let rt = self.u.syms.intern(crate::syms::SymKind::Rt("const_fuel"), const_fuel_addr());
            self.emit(Inst::Call(Callee::Host(rt), Vec::new(), Vec::new()));
        }
        self.goto(head);
    }

    pub(super) fn lower_for(&mut self, p: PatId, it: ExprId, b: BlockId, label: Option<Ident>) {
        let l = label.map(|x| self.lifetime_sym(x));
        self.lower_for_iterator(p, it, b, l);
    }
}
