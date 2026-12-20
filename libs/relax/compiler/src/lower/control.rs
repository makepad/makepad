//! Control flow: conditions, `if`, `match`, loops, `?` and equality tests.

use super::*;

impl<'a> Lcx<'a> {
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

        let iter_v = self.emit_instance(instance, vec![(head_v, head_t)], iter_t);
        // the iterator lives in memory for the loop (next takes &mut self)
        let pl = self.val_to_place(iter_v);
        let iter_addr = self.place_addr(&pl, iter_t);
        let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), next, &nargs);

        let opt_t = {
            let sig = self.u.tcx.fn_sig(&self.u.prog, next).cloned();
            match sig {
                Some(sig) => {
                    let x = self.u.tcx.tys.subst(sig.ret, &nargs);
                    let u = self.u;
                    u.tcx.normalize_erasing_late_bound_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), x)
                }
                None => self.u.tcx.tys.error,
            }
        };
        let some_vi = match self.kind(opt_t) {
            TyKind::Adt(od, _, _) => {
                let mut vi = 0;
                if let Some(adt) = self.u.tcx.adts.get(&od) {
                    for (k, v) in adt.variants.iter().enumerate() {
                        if self.u.tcx.lang_items.get(LangItem::OptionSome) == Some(v.def) {
                            vi = k as u32;
                        }
                    }
                }
                vi
            }
            _ => 1,
        };
        let head = self.f.block();
        let body = self.f.block();
        let exit = self.f.block();
        self.goto(head);
        self.switch(head);
        let self_t = self.u.tcx.tys.intern(TyKind::Ref(true, iter_t, crate::types::RegionId::ERASED));
        let r = self.emit_instance(instance, vec![(Val::L(SmallVRegs::single(iter_addr)), self_t)], opt_t);
        let rpl = self.val_to_place(r);
        let ra = self.place_addr(&rpl, opt_t);
        let opl = Place::Mem(ra, 0);
        self.test_tag(&opl, opt_t, some_vi, exit);
        self.goto(body);
        self.switch(body);
        // the iterator is a temporary of the loop: an early exit out of the loop (return, `?`,
        // a break to an outer loop) drops it too (Reference destructors.scope: the `for`
        // iterator lives for the whole loop)
        let iter_temp = self.stmt_temps.len();
        self.stmt_temps.push((iter_addr, iter_t, None));
        self.push_scope();
        let (fp, ft) = self.project(&opl, opt_t, some_vi, 0);
        let v = self.read_place(&fp, ft);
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

    /// rustc_ast_lowering/src/expr.rs:1945-2033 @8d1a764.
    pub(super) fn lower_try(&mut self, e: ExprId, x: ExprId, t: TyId) -> Val {
        let xt = self.body_ty(x);
        let v = self.lower_expr(x);
        let (branch, args, flow) = self.b.try_branch[&e.0].clone();
        let args = self.mono_list(args);
        let flow = self.monomorphize(flow);
        let env = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
        let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, env.clone(), branch, &args);
        let v = self.emit_instance(instance, vec![(v, xt)], flow);
        let place = match v {
            Val::M(b, o) => Place::Mem(b, o),
            Val::L(r) => {
                let a = self.new_slot_for(flow);
                self.store_val(a, 0, flow, Val::L(r));
                Place::Mem(a, 0)
            }
        };
        let fail = self.f.block();
        let vi_ok = self.variant_index(flow, LangItem::ControlFlowContinue);
        self.test_tag(&place, flow, vi_ok, fail);
        let ok_blk = self.cur;
        self.switch(fail);
        let vi_err = self.variant_index(flow, LangItem::ControlFlowBreak);
        let (ep, et) = self.project(&place, flow, vi_err, 0);
        let ev = self.read_place(&ep, et);
        let (fd, args) = self.b.try_from_residual[&e.0].clone();
        let args = self.mono_list(args);
        let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, env, fd, &args);
        // the residual leaves the innermost `try` block (break with its value), or returns
        match self.loops.iter().rposition(|l| l.label.is_some_and(|x| x.0 == TRY_SCOPE)) {
            Some(i) => {
                let (pl, pt) = self.loops[i].result.clone().unwrap();
                let r = self.emit_instance(instance, vec![(ev, et)], pt);
                self.write_place(&pl, pt, r);
                let (depth, td, brk) = (self.loops[i].scope_depth, self.loops[i].temps_depth, self.loops[i].brk);
                self.exit_scopes(depth, td);
                self.goto(brk);
            }
            None => {
                let r = self.emit_instance(instance, vec![(ev, et)], self.ret_ty);
                self.ret_val_early(r, self.ret_ty);
            }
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
        // A desktop build only follows reaching definitions within this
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
        } else if self.u.cache_target_only && self.u.session.options.check_target == relax_session::options::CheckTarget::Host {
            value(&blk.insts, &[], None, &mut used, c, 0)
        } else { return None };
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
        // rustc_ast_lowering/src/expr.rs:1774-1784,1826-1838. Inline the resolved
        // iterator calls through the ordinary optimizer, preserving iterator state
        // (in particular RangeInclusive::exhausted) and custom IntoIterator behavior.
        let l = label.map(|x| self.lifetime_sym(x));
        self.lower_for_iterator(p, it, b, l);
    }
}
