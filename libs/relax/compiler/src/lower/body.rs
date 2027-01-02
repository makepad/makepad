//! Lowering a fn, closure or coroutine body: captures, blocks, returns and probes.

use super::*;

impl<'a> Lcx<'a> {
    /// A promoted initializer has the same output-pointer ABI as a const initializer.
    pub fn lower_promoted(&mut self, e: ExprId, t: TyId) {
        self.const_init = true;
        self.overflow_checks = true;
        self.scan_addr_taken();
        let out = self.f.vreg(Cls::I);
        self.f.params.push(out.into());
        self.pos = self.ast().expr(e).lo;
        let v = self.lower_expr_coerced(e, t);
        self.store_val(out, 0, t, v);
        self.term(Term::Ret0);
    }

    pub fn lower_fn_body(&mut self, def: DefId) {
        let ast = self.ast();
        // The expression range includes nested closures, whose registers belong to other functions.
        if self.b.closures.is_empty() {
            self.f.vregs.reserve(self.b.expr_ty.len());
        }
        let prog_def_item = self.u.prog.def(def).item;
        if matches!(self.u.prog.def(def).kind, DefKind::Fn | DefKind::AssocFn) && crate::lang_items::has_attr(&self.u.prog, self.u.prog.def(def).file, ast.list(ast.item(prog_def_item).attrs), "rustc_inherit_overflow_checks") {
            self.overflow_checks = self.inherited_checks();
        }
        if matches!(self.u.prog.def(def).kind, DefKind::Fn | DefKind::AssocFn) {
            let hints = crate::item_hints::of_fn(&self.u.prog, def);
            if let Some(a) = self.f.aux_for(!hints.is_empty()) { a.hints = hints; }
        }
        self.overflow_checks |= matches!(self.u.prog.def(def).kind, DefKind::Const | DefKind::AssocConst | DefKind::Static | DefKind::AnonConst);
        if self.scan_addr_taken() && self.missing_literal_borrows() { return; }
        if self.u.prog.def(def).kind == DefKind::AnonConst {
            let e = relax_types::const_eval::const_body(&self.u.prog, def).expect("anonymous const body");
            let out = self.f.vreg(Cls::I);
            self.f.params.push(out.into());
            self.pos = ast.expr(e).lo;
            self.const_init = true;
            let t = self.monomorphize(self.b.ret);
            let v = self.lower_expr_coerced(e, t);
            self.store_val(out, 0, t, v);
            self.term(Term::Ret0);
            return;
        }
        let (fsig, body) = match &ast.item(prog_def_item).kind {
            ItemKind::Fn(s, b, _) => (*ast.fn_sig(*s), b.get().or_else(|| self.u.prog.fn_body(self.u.prog.def(def).file, prog_def_item).ok().flatten())),
            ItemKind::Const(_, e) | ItemKind::Static(_, _, e) if e.is_some() => {
                // const/static initializer thunk: fn(out: *mut T)
                let e = self.u.prog.const_body(self.u.prog.def(def).file, prog_def_item).expect("checked initializer").unwrap_or(e.get().unwrap());
                let out = self.f.vreg(Cls::I);
                self.f.params.push(out.into());
                self.pos = ast.expr(e).lo;
                self.const_init = true;
                // stored at the item's declared type (`const P: &[u32] = &[1, 2, 3];` unsizes)
                let t = match self.u.tcx.const_ty(&self.u.prog, def) {
                    Some(ct) => self.u.tcx.tys.subst_erasing_regions(ct, &self.b.args),
                    None => self.body_ty(e),
                };
                let v = self.lower_expr_coerced(e, t);
                self.store_val(out, 0, t, v);
                self.term(Term::Ret0);
                return;
            }
            _ => return,
        };
        let ret = self.monomorphize(self.b.ret);
        // self param: local 0 when present
        let mut li_self = None;
        if fsig.self_param.is_some() {
            li_self = Some(0u32);
        }
        // C-family bodies follow their declared convention (callbacks, IMPs).
        let sig = self.u.tcx.fn_sig(&self.u.prog, def);
        let abi = sig.map(|s| s.header.abi).unwrap_or(crate::types::Abi::Rust);
        let c_abi = abi.is_c_like() && self.u.prog.def(def).kind != DefKind::ForeignFn;
        if c_abi {
            let mut ptys = Vec::new();
            if let Some(li) = li_self {
                ptys.push(self.monomorphize(self.b.locals[li as usize].ty));
            }
            for p in &self.b.param_pats {
                ptys.push(self.body_pty(*p));
            }
            let cs = crate::cabi::c_sig(self.u, &ptys, ret, None, abi);
            self.f.aux_mut().cabi = Some(Box::new(cs));
        }
        // `#[unsafe(naked)]`: the body is its naked_asm! and nothing else (lower/asm.rs)
        if self.is_naked(prog_def_item) {
            if !c_abi {
                self.err(ast.item(prog_def_item).lo, "naked functions with the Rust ABI are not supported by Relax (give it an explicit ABI such as `extern \"C\"`)".to_string());
            }
            self.lower_naked(body);
            return;
        }
        let c_agg_ret = match &self.f.aux().cabi {
            Some(cs) => Some(cs.ret.is_some()),
            None => None,
        };
        self.declare_ret(ret, c_agg_ret);
        let patterns = &self.b.param_pats;
        let mut param_vals = Vec::with_capacity(patterns.len() + usize::from(li_self.is_some()));
        if let Some(li) = li_self {
            let t = self.monomorphize(self.b.locals[li as usize].ty);
            let (regs, by_ptr) = self.abi_param_c(t, c_abi);
            param_vals.push((Some(li), None, t, regs, by_ptr));
        }
        let rust_call = abi == crate::types::Abi::RustCall;
        for (index, p) in patterns.iter().enumerate() {
            let t = self.body_pty(*p);
            let (regs, by_ptr) = if rust_call && index + 1 == patterns.len() { self.abi_tuple_param(t) } else { self.abi_param_c(t, c_abi) };
            param_vals.push((None, Some(*p), t, regs, by_ptr));
        }
        // #[track_caller]: the caller's location arrives as an implicit last argument
        if sig.is_some_and(|s| s.track_caller()) {
            let p = self.f.vreg(Cls::I);
            self.f.params.push(p.into());
            self.f.set_param_int(p, self.u.ptr_bytes() as u8, false);
            self.caller_loc = Some(p);
        }
        for (li, pat, t, regs, by_ptr) in param_vals {
            let v = if by_ptr { Val::M(regs[0], 0) } else { Val::L(regs) };
            match (li, pat) {
                (Some(li), _) => {
                    let pl = self.local_place(li);
                    self.write_place(&pl, t, v);
                    self.own_local(li);
                }
                (None, Some(p)) if fsig.asyncness && self.b.pat_local.contains_key(&(p.0 | crate::typeck::ASYNC_ARG_KEY)) => {
                    // An async fn first captures the whole argument. Its pattern
                    // is matched by the coroutine on the first poll, not here.
                    let li = self.b.pat_local[&(p.0 | crate::typeck::ASYNC_ARG_KEY)];
                    let pl = self.local_place(li);
                    self.write_place(&pl, t, v);
                    self.own_local(li);
                }
                (None, Some(p)) if !matches!(ast.pat(p), Pat::Ident { by_ref: false, sub, .. } if sub.is_none()) && self.needs_drop_glue(t) => {
                    // a parameter pattern (`ref s: S`, `(a, _): (D, D)`, `_: D`): the argument is a
                    // variable of the function like `let _tmp = arg; let pat = _tmp;` (rustc):
                    // what the pattern does not move out drops when the function ends
                    self.bind_pat_owned(p, v, t, 0);
                }
                (None, Some(p)) => self.bind_pat(p, v, t),
                _ => {}
            }
        }
        if self.u.aot_target {
            let path = self.u.prog.def_path(def);
            if path == "core::panicking::panic_at" {
                let Some(panic_def) = self.u.aot_panic_handler else {
                    self.err(self.pos, "AOT kernel requires a #[panic_handler] function".to_string());
                    self.term(Term::Unreachable);
                    return;
                };
                let Some(pi_def) = self.u.tcx.lang_items.get(LangItem::PanicInfo) else {
                    self.err(self.pos, "core is missing #[lang = \"panic_info\"]".to_string());
                    self.term(Term::Unreachable);
                    return;
                };
                let pi_ty = self.u.tcx.tys.intern(TyKind::Adt(pi_def, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
                let l = self.layout(pi_ty);
                let slot = self.f.slot(l.size.max(1), l.align.max(1));
                let addr = self.f.vreg(Cls::I);
                self.emit(Inst::SlotAddr(addr, slot));
                let li_args = self.b.pat_local[&self.b.param_pats[0].0];
                let ty_args = self.body_pty(self.b.param_pats[0]);
                let pl_args = self.local_place(li_args);
                let val_args = self.read_place(&pl_args, ty_args);
                self.write_place(&Place::Mem(addr, l.fields[0] as i32), ty_args, val_args);
                let li_loc = self.b.pat_local[&self.b.param_pats[1].0];
                let ty_loc = self.body_pty(self.b.param_pats[1]);
                let pl_loc = self.local_place(li_loc);
                let val_loc = self.read_place(&pl_loc, ty_loc);
                self.write_place(&Place::Mem(addr, l.fields[1] as i32), ty_loc, val_loc);
                let panic_slot = self.u.fn_id(FnKey::Inst(panic_def, Vec::new()));
                let call = self.f.ops.call(Callee::Fn(panic_slot), [addr], []);
                self.emit(call);
                self.term(Term::Unreachable);
                return;
            }
            if path == "core::heap::handle_alloc_error" {
                if let Some(handler) = self.u.aot_alloc_error_handler {
                    let li_layout = self.b.pat_local[&self.b.param_pats[0].0];
                    let ty_layout = self.body_pty(self.b.param_pats[0]);
                    let pl_layout = self.local_place(li_layout);
                    let val_layout = self.read_place(&pl_layout, ty_layout);
                    let id = self.u.fn_id(FnKey::Inst(handler, Vec::new()));
                    let _ = self.emit_call(Callee::Fn(id), vec![(val_layout, ty_layout)], ret);
                    self.term(Term::Unreachable);
                    return;
                }
                if let Some(panic_str) = self.u.core_path(&["panicking", "panic_str"]) {
                    let msg = b"memory allocation failed";
                    let msg_sym = self.u.lit_sym(msg);
                    let file_path = self.u.prog.file_paths[self.b.file as usize].clone();
                    let (line, col) = self.u.prog.files[self.b.file as usize].location(self.pos);
                    let loc_sym = crate::lower::glue::location_const(self.u, &file_path, line as u32, col as u32);
                    let args = vec![self.sym_val(msg_sym), self.iconst(msg.len() as i64), self.sym_val(loc_sym)];
                    let id = self.u.fn_id(FnKey::Inst(panic_str, Vec::new()));
                    let call = self.f.ops.call(Callee::Fn(id), args, []);
                    self.emit(call);
                }
                self.term(Term::Unreachable);
                return;
            }
        }
        if let (Some(bid), true) = (body, fsig.asyncness) {
            // `async fn`: returns its body's coroutine, which owns every parameter
            self.pos = ast.block(bid).lo;
            let ce = crate::tcx::ASYNC_FN_BODY | bid.0;
            let ct = self.coroutine_ty(ce);
            let t = match self.kind(ct) {
                TyKind::Closure(file, e2, crate::types::ClosureArgs { parent_args: owner, .. }) => {
                    let parent = match self.kind(owner) {
                        TyKind::FnDef(d, args, _) => self.u.fn_id(FnKey::Inst(d, self.u.tcx.tys.list(args).to_vec())),
                        _ => self.cur_fn,
                    };
                    let id = self.u.fn_id(FnKey::Closure(file, e2, parent));
                    self.new_closures.push((e2, id));
                    ct
                }
                _ => ct,
            };
            let v = self.build_coroutine(ce, t);
            self.ret_val(v, ret);
            return;
        }
        if let Some(bid) = body {
            self.pos = ast.block(bid).lo;
            let mark = self.scratch.stmt_temps.len();
            let v = self.lower_block(bid);
            // the entire function is a temporary scope: edition-2021 tail temporaries are
            // dropped here, after the body's locals (Reference destructors.scope.temporary)
            let v = self.settle_before_temp_drop(v, ret, mark);
            self.drop_stmt_temps_from(mark);
            self.pos = ast.block(bid).hi;
            // a body without a tail value whose type is not unit diverged on every path
            // (type checking accepted it): its end is unreachable
            let blk = ast.block(bid);
            let tail = match ast.list(blk.stmts()).last() {
                Some(Stmt::Expr(false, x)) => Some(*x),
                _ => None,
            };
            // a tail of type `!` (`fn f(x: !) -> T { x }`) never produces a value either
            let never_tail = tail.map_or(false, |x| self.is_never(self.body_ty(x)) && !self.is_never(ret));
            if (tail.is_none() && !self.is_unit(ret)) || never_tail {
                self.term(Term::Unreachable);
            } else {
                self.ret_val(v, ret);
            }
        } else if self.u.prog.def(self.u.prog.def(def).parent).kind == DefKind::Trait {
            // a trait method without a default body reached as an instance: no impl was
            // found for these args (never a silent trap)
            self.pos = ast.item(prog_def_item).lo;
            let tr = self.u.prog.def(def).parent;
            let st = match self.b.args.first() {
                Some(t) => crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, *t),
                None => "?".to_string(),
            };
            let mut tn = self.u.prog.def_path(tr);
            // the trait's own args (`Mul<f64>`): which impl was asked for
            if self.b.args.len() > 1 {
                let n = sig.map_or(self.b.args.len(), |s| s.n_parent_generics as usize).min(self.b.args.len());
                if n > 1 {
                    let a: Vec<String> = self.b.args[1..n].iter().map(|t| crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, *t)).collect();
                    tn = format!("{}<{}>", tn, a.join(", "));
                }
            }
            let m = self.u.prog.name(def).to_string();
            self.err(self.pos, format!("no impl of `{}` for `{}` provides `{}` -- implement the trait for that type", tn, st, m));
        }
    }

    pub(super) fn is_unit(&self, t: TyId) -> bool {
        matches!(self.u.tcx.tys.kind(t), TyKind::Tuple(v) if v.is_empty())
    }

    /// rustc_ty_utils/src/abi.rs:61-73: the closure receiver precedes its inputs.
    pub fn lower_closure_body(&mut self, ce: u32) {
        let ast = self.ast();
        if ce & crate::tcx::ASYNC_FN_BODY != 0 || matches!(ast.expr(ExprId(ce)).kind(), ExprKind::Async(..)) {
            self.scan_addr_taken();
            return self.lower_coroutine_body(ce);
        }
        if self.scan_addr_taken() && self.missing_literal_borrows() { return; }
        let (params, body) = match &ast.expr(ExprId(ce)).kind() {
            ExprKind::Closure(row) => {
                let r = ast.row(*row);
                // a closure checks as the crate it is written in unless it is marked itself
                // (rustc: the body owner's own attributes), as std's sum and product folds are
                if r.inherit_overflow_checks {
                    self.overflow_checks = self.inherited_checks();
                }
                (r.params.clone(), r.body)
            }
            // a closure slot whose expression id names something else in this parse (a code
            // cache entry made from another numbering of the file): an error, never empty code
            _ => {
                self.errors.push(format!("closure slot {} names expression {} of its file, which is not a closure in this program", self.f.name(), ce));
                return;
            }
        };
        // the signature's return type (the body may have a type of its own that coerces to it)
        let ret = match self.kind(self.body_ty(ExprId(ce))) {
            TyKind::Closure(_, _, crate::types::ClosureArgs { closure_sig_as_fn_ptr_ty: sig, .. }) => match self.kind(sig) {
                TyKind::FnPtr(_, r, _, _) => r,
                _ => self.body_ty(body),
            },
            _ => self.body_ty(body),
        };
        self.ret_ty = ret;
        self.declare_ret(ret, None);
        // captured state: by-value captures live in the state, by-reference ones point at
        // the owner's locals
        let caps = self.storage_for_closure(ce).roots.clone();
        {
            let ct = self.body_ty(ExprId(ce));
            let TyKind::Closure(_, _, ca) = self.kind(ct) else { panic!("closure type") };

            let env = if self.u.tcx.tys.to_opt_closure_kind(ca.kind_ty()) == Some(relax_types::upvar::ClosureKind::FnOnce) {
                let (regs, by_ptr) = self.abi_param(ct);
                if by_ptr { regs[0] } else { self.place_addr(&Place::Regs(regs), ct) }
            } else {
                let env = self.f.vreg(Cls::I);
                self.f.params.push(env.into());
                self.f.set_param_int(env, self.u.ptr_bytes() as u8, false);
                env
            };
            let up = match self.kind(ct) {
                TyKind::Closure(..) => ct,
                _ => self.u.tcx.tys.unit,
            };
            let ul = self.u.closure_storage_layout(up);
            self.closure_kind = self.u.tcx.tys.to_opt_closure_kind(ca.kind_ty());
            let once = self.closure_kind == Some(relax_types::upvar::ClosureKind::FnOnce);
            for (i, li) in caps.iter().enumerate() {
                let off = ul.fields.get(i).copied().unwrap_or(0) as i32;
                if self.storage_for_closure(ce).drop_flags && self.capture_by_value(ce, i, *li) {
                    if let Some(&foff) = ul.fields.get(caps.len() + i) {
                        self.rare_mut().capture_flag.insert(*li, (env, foff as i32));
                    }
                }
                let a = if self.capture_by_value(ce, i, *li) {
                    self.addr_add(env, off)
                } else {
                    let d = self.f.vreg(Cls::I);
                    let pm = self.pmem();
                    self.emit(Inst::Load(pm, d, env, off));
                    d
                };
                self.scratch.locals[*li as usize] = Some(LocalSt::Slot(a));
                self.scratch.foreign[*li as usize] = true;
                if once && self.capture_by_value(ce, i, *li) {
                    self.own_capture(ce, i, *li);
                }
            }
        }
        let mut pv = Vec::with_capacity(ast.list(params).len());
        for p in ast.list(params) {
            let t = self.body_pty(p.pat);
            let (regs, by_ptr) = self.abi_param(t);
            pv.push((p.pat, t, regs, by_ptr));
        }
        for (p, t, regs, by_ptr) in pv {
            let v = if by_ptr { Val::M(regs[0], 0) } else { Val::L(regs) };
            if !matches!(ast.pat(p), Pat::Ident { by_ref: false, sub, .. } if sub.is_none()) && self.needs_drop_glue(t) {
                // a parameter pattern (`|(a, _): (D, D)|`): as a fn's, what the pattern does not
                // move out drops when the closure body ends (it leaked)
                self.bind_pat_owned(p, v, t, 0);
            } else {
                self.bind_pat(p, v, t);
            }
        }
        self.pos = ast.expr(body).lo;
        // the body is a coercion site like a fn's return (typeck records e.g. Box<closure> ->
        // Box<dyn Fn()> on it; Reference type-coercions.md [coerce.site.return]) and a
        // terminating scope (`|c| *c.borrow_mut() = x` drops the guard; the entire function)
        let mark = self.scratch.stmt_temps.len();
        let v = self.lower_expr_coerced(body, ret);
        let v = self.settle_before_temp_drop(v, ret, mark);
        self.drop_stmt_temps_from(mark);
        self.ret_val(v, ret);
    }

    /// Transfer a by-value capture from its environment to the body's drop scope.
    pub(super) fn own_capture(&mut self, ce: u32, i: usize, li: u32) {
        if let Some((env, off)) = self.rare.as_mut().and_then(|r| r.capture_flag.remove(&li)) {
            let z = self.iconst(0);
            self.emit(Inst::Store(Mem::Int(1, false), env, off, z));
        }
        self.scratch.foreign[li as usize] = false;
        self.own_local(li);
        // A precise capture owns only its captured paths, at any depth.
        if let Some(paths) = self.capture_paths(ce, i, li) {
            let lt = self.monomorphize(self.b.locals[li as usize].ty);
            self.exclude_uncaptured_fields(li, lt, &paths, &mut Vec::new());
        }
    }

    /// The coroutine (closure) type of async block / async fn body `ce`.
    pub(super) fn coroutine_ty(&mut self, ce: u32) -> TyId {
        if ce & crate::tcx::ASYNC_FN_BODY != 0 {
            let r = self.monomorphize(self.b.ret);
            self.u.tcx.try_normalize_after_erasing_regions(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), r).expect("codegen normalization")
        } else {
            self.body_ty(ExprId(ce))
        }
    }

    /// `Poll<t>`.
    pub(super) fn poll_of(&mut self, t: TyId) -> TyId {
        match self.u.tcx.lang_items.get(LangItem::Poll) {
            Some(d) => self.u.tcx.tys.intern(TyKind::Adt(d, self.u.tcx.tys.mk_list(&[t]), crate::types::RegionArgsId::EMPTY)),
            None => self.u.tcx.tys.error,
        }
    }

    /// The value of coroutine `ce` of type `t`: its captures (moved in, or pointers), their
    /// drop flags set, the frame word 0 (not started); in memory.
    pub(super) fn build_coroutine(&mut self, ce: u32, t: TyId) -> Val {
        self.f.used_features |= IrFeature::AsyncCoro.bit();
        let up = match self.kind(t) {
            TyKind::Closure(..) => t,
            _ => return self.unit(),
        };
        let caps = self.storage_for_closure(ce).roots.clone();
        let mut vals = Vec::new();
        for (i, li) in caps.iter().enumerate() {
            let lt = self.monomorphize(self.b.locals[*li as usize].ty);
            let pl = self.local_place(*li);
            if self.capture_by_value(ce, i, *li) {
                let v = self.read_place(&pl, lt);
                // a precise capture takes only the fields the block uses, as a closure's does: the
                // rest stays this body's and drops here (`async move { f(&req.body) }` leaves req.parts)
                match self.capture_paths(ce, i, *li) {
                    Some(fs) => {
                        for path in fs {
                            let path: Vec<_> = path.into_iter().map(|fi| (0, fi)).collect();
                            self.moved_field(*li, &path);
                        }
                    }
                    None => self.moved_local(*li),
                }
                vals.push((v, lt));
            } else {
                let a = self.place_addr(&pl, lt);
                let pt = self.u.tcx.tys.intern(TyKind::Ptr(true, lt));
                vals.push((Val::L(SmallVRegs::single(a)), pt));
            }
        }
        if self.storage_for_closure(ce).drop_flags {
            let u8_ = self.u.tcx.tys.prim(Prim::U8);
            for _ in 0..caps.len() {
                let one = self.iconst(1);
                vals.push((Val::L(SmallVRegs::single(one)), u8_));
            }
        }
        let z = self.iconst(0);
        let tag_t = *self.u.closure_storage(up).fields.last().unwrap();
        vals.push((Val::L(SmallVRegs::single(z)), tag_t));
        let v = self.build_record(up, 0, vals);
        let slot = self.new_slot_for(t);
        self.store_val_with_layout(slot, 0, &self.u.closure_storage_layout(up), v);
        Val::M(slot, 0)
    }

    /// A coroutine's poll function `fn([sret,] state, cx) -> Poll<Output>`: the body lowered as
    /// straight-line code with suspension points (`.await`), then made a state machine by
    /// coroutine_transform (Lcx::finish).
    pub(super) fn lower_coroutine_body(&mut self, ce: u32) {
        self.f.used_features |= IrFeature::AsyncCoro.bit();
        let ast = self.ast();
        let body = if ce & crate::tcx::ASYNC_FN_BODY != 0 {
            BlockId(ce & !crate::tcx::ASYNC_FN_BODY)
        } else {
            match &ast.expr(ExprId(ce)).kind() {
                ExprKind::Async(_, b) => *b,
                _ => return,
            }
        };
        let ct = self.coroutine_ty(ce);
        let (sig, up) = match self.kind(ct) {
            TyKind::Closure(_, _, crate::types::ClosureArgs { closure_sig_as_fn_ptr_ty: sig, .. }) => (sig, ct),
            _ => {
                self.err(self.pos, "coroutine type not found".to_string());
                self.term(Term::Unreachable);
                return;
            }
        };
        let out = match self.kind(sig) {
            TyKind::FnPtr(_, r, _, _) => r,
            _ => self.u.tcx.tys.unit,
        };
        let poll_ret = self.poll_of(out);
        // `return x` / `?` inside the body return from the coroutine: Ready(x) (ret_val_with)
        self.ret_ty = out;
        self.declare_ret(poll_ret, None);
        let env = self.f.vreg(Cls::I);
        self.f.params.push(env.into());
        let cx = self.f.vreg(Cls::I);
        self.f.params.push(cx.into());
        let (ul, served) = self.u.closure_storage_layout_served(up);
        if !served.is_empty() { self.rare_mut().partial_upvars = served; }
        let caps = self.storage_for_closure(ce).roots.clone();
        let storage = self.u.closure_storage(up);
        let nfields = storage.fields.len();
        let frame_off = ul.fields[nfields - 1] as i32;
        let tag = Mem::Int(self.layout(storage.fields[nfields - 1]).size as u8, false);
        // Build dispatcher targets before captures enter the body's drop scopes.
        let saved = self.cur;
        let pending_ret = self.f.block();
        self.switch(pending_ret);
        let vi_p = self.variant_index(poll_ret, LangItem::PollPending);
        let pv = self.build_enum(poll_ret, vi_p, Vec::new());
        self.ret_raw(pv, poll_ret);
        let cancel_end = self.f.block();
        self.switch(cancel_end);
        self.goto(pending_ret);
        let after_done = self.f.block();
        self.switch(after_done);
        self.panic_here("`async fn` resumed after completion");
        let after_panic = self.f.block();
        self.switch(after_panic);
        self.panic_here("`async fn` resumed after panicking");
        self.switch(saved);
        let once = self.storage_for_closure(ce).drop_flags;
        // Captures enter the outer scope; async fn parameters are in declaration order.
        for (i, li) in caps.iter().enumerate() {
            let off = ul.fields.get(i).copied().unwrap_or(0) as i32;
            if once && self.capture_by_value(ce, i, *li) {
                if let Some(&foff) = ul.fields.get(caps.len() + i) {
                    self.rare_mut().capture_flag.insert(*li, (env, foff as i32));
                }
            }
            let a = if self.capture_by_value(ce, i, *li) {
                self.addr_add(env, off)
            } else {
                let d = self.f.vreg(Cls::I);
                let pm = self.pmem();
                self.emit(Inst::Load(pm, d, env, off));
                d
            };
            self.scratch.locals[*li as usize] = Some(LocalSt::Slot(a));
            self.scratch.foreign[*li as usize] = true;
            if once && self.capture_by_value(ce, i, *li) {
                self.own_capture(ce, i, *li);
            }
        }
        self.coro = Some(Coro { ct, env, cx, frame_off, tag, up_size: ul.size, await_slots: Vec::new(), poll_scratch: Vec::new(), call_private: Default::default(), call_sret: Default::default(), poll_ret, suspends: Vec::new(), await_at: Vec::new(), flags: Vec::new(), origin: Box::new(CoroOrigin::new(ast.block(body).lo, ast.block(body).hi)), cancel_end: Some(cancel_end), pending_ret, after_done, after_panic });
        // (what is made before the first statement is the body's)
        self.pos = ast.block(body).lo;
        if ce & crate::tcx::ASYNC_FN_BODY != 0 {
            // a pattern parameter's bindings are declared right after its whole argument
            // (rustc_ast_lowering: `let __argN = __argN; let <pat> = __argN;` parameter by
            // parameter): they drop before it and after the parameters declared after it
            for p in self.b.param_pats.clone() {
                if let Some(&li) = self.b.pat_local.get(&(p.0 | crate::typeck::ASYNC_ARG_KEY)) {
                    let t = self.monomorphize(self.b.locals[li as usize].ty);
                    let place = self.local_place(li);
                    let saved = (self.match_root, self.pat_path.take());
                    self.match_root = Some(MatchRoot::Local(li));
                    self.pat_path = Some(Vec::new());
                    self.decl_follow = Some((li, 0));
                    self.bind_pat_place(p, &place, t);
                    self.decl_follow = None;
                    self.match_root = saved.0;
                    self.pat_path = saved.1;
                }
            }
        }
        let mark = self.scratch.stmt_temps.len();
        let v = self.lower_block(body);
        let v = self.settle_before_temp_drop(v, out, mark);
        self.drop_stmt_temps_from(mark);
        self.ret_val(v, out);
    }

    /// Return Ready(v) after the body's drop scopes have been cleaned up.
    pub(super) fn coro_complete(&mut self, v: Val, out: TyId) {
        let poll_ret = match &self.coro {
            Some(c) => c.poll_ret,
            None => return,
        };
        let vi = self.variant_index(poll_ret, LangItem::PollReady);
        let pv = self.build_enum(poll_ret, vi, vec![(v, out)]);
        self.ret_raw(pv, poll_ret);
    }

    /// Returns `v: t` without running any drop (a suspension: everything stays live).
    pub(super) fn ret_raw(&mut self, v: Val, t: TyId) {
        match self.sret {
            Some(p) => {
                self.store_val(p, 0, t, v);
                self.term(Term::Ret0);
            }
            None => {
                let r = self.ret_vregs(v, t);
                let ret = self.f.ops.ret(r.into_vec());
                self.term(ret);
            }
        }
    }

    /// `x.await` (rustc's lowering): `match IntoFuture::into_future(x) { mut f => loop { match
    /// Pin::new_unchecked(&mut f).poll(cx) { Ready(v) => break v, Pending => yield } } }` --
    /// the future lives in a slot (in the frame) as a temporary with a drop flag, so a panic
    /// or dropping the coroutine at this suspension drops it.
    pub(super) fn lower_await(&mut self, e: ExprId, x: ExprId, t: TyId) -> Val {
        let (cx, poll_ret_self) = match &self.coro {
            Some(c) => (c.cx, c.poll_ret),
            None => {
                self.err(self.pos, "`await` outside of an async body".to_string());
                return self.unit();
            }
        };
        let xt = self.body_ty(x);
        if self.u.tcx.tys.has_error(xt) {
            // a type check that left the operand untyped without an error, or an instantiation
            // whose normalisation failed: name both so the hole is found from the report
            let raw = self.b.ty(x);
            let what = if self.u.tcx.tys.has_error(raw) { "the type check left it as" } else { "its instantiation normalised to" };
            // the opaque types in it: an owner whose check had errors reveals no hidden type
            fn opaques(tys: &crate::types::Types, t: TyId, out: &mut Vec<crate::program::DefId>, depth: u32) {
                if depth > 8 { return; }
                match tys.kind(t) {
                    TyKind::Alias(_, AliasTy { kind: AliasTyKind::Opaque { def_id }, .. }) => { if !out.contains(def_id) { out.push(*def_id); } }
                    TyKind::Ref(_, x, _) => opaques(tys, *x, out, depth + 1),
                    TyKind::Adt(_, v, _) | TyKind::Tuple(v) => for &a in tys.list(*v).iter() { opaques(tys, a, out, depth + 1) },
                    _ => {}
                }
            }
            let mut ops = Vec::new();
            opaques(&self.u.tcx.tys, raw, &mut ops, 0);
            let mut why = String::new();
            for o in ops {
                let owner = self.u.prog.opaque_owner(o);
                let b = self.u.tcx.typeck(&self.u.prog, owner);
                why.push_str(&format!("; its opaque type is defined by {}{}", self.u.prog.def_path(owner),
                    b.errors.first().map_or(" (checked without errors)".to_string(), |e| format!(", whose check failed: {e}"))));
            }
            let msg = format!("`.await` of a value with no type: {what} `{}` (checked type `{}`) in {}{why}",
                crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, xt), crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, raw), self.f.name());
            self.err(self.ast().expr(x).lo, msg);
            return self.unit();
        }
        let v = self.lower_expr(x);
        let (itf, fut_t) = {
            let u = self.u;
            let td = match u.core_path(&["future", "IntoFuture"]) {
                Some(d) => d,
                None => return self.unit(),
            };
            let sym_f = u.prog.syms.get("into_future").unwrap_or(u32::MAX);
            let sym_t = u.prog.syms.get("IntoFuture").unwrap_or(u32::MAX);
            let m = u.prog.traits[u.prog.def(td).sub as usize].iter().copied().find(|it| u.prog.def(*it).name == sym_f);
            let at = u.tcx.trait_assoc(&u.prog, td, sym_t);
            let ft = match at {
                Some(ad) => {
                    let p = u.tcx.tys.intern(TyKind::Alias(crate::consts::IsRigid::No, AliasTy { kind: AliasTyKind::Projection { def_id: ad }, args: u.tcx.tys.mk_list(&[xt]), regions: crate::types::RegionArgsId::EMPTY }));
                    let n = u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), p);
                    u.tcx.try_normalize_after_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), n).expect("codegen normalization")
                }
                None => xt,
            };
            (m, ft)
        };
        let fut = match itf {
            Some(m) => {
                let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), m, &[xt]);

                self.emit_instance(instance, vec![(v, xt)], fut_t)
            }
            None => v,
        };
        let slot = self.new_slot_for(fut_t);
        let init_blk = self.cur;
        let init_inst = self.f.blocks.insts(init_blk as usize).len();
        self.store_val(slot, 0, fut_t, fut);
        // no drop flag: the future is a temporary only between here and its drop after Ready
        // (rustc's `__awaitee`, initialized in its suspend state). A scope of its own, as the
        // match arm that binds it: it drops before everything it may borrow, the locals of a
        // block whose tail is the await included
        let depth = self.scratch.scope_marks.len();
        self.push_scope();
        let mark = self.scratch.stmt_temps.len();
        self.scratch.stmt_temps.push((slot, fut_t, None));
        // the poll of the awaited future
        let poll = {
            let u = self.u;
            match u.tcx.future_defs(&u.prog) {
                Some((fd, _)) => {
                    let sym = u.prog.syms.get("poll").unwrap_or(u32::MAX);
                    u.prog.traits[u.prog.def(fd).sub as usize].iter().copied().find(|it| u.prog.def(*it).name == sym)
                }
                None => None,
            }
        };
        let poll = match poll {
            Some(p) => p,
            None => return self.unit(),
        };
        let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), poll, &[fut_t]);

        let out_poll = self.poll_of(t);
        let head = self.f.block();
        self.goto(head);
        self.switch(head);
        let usize_ = self.u.tcx.tys.usize_;
        let scratch0 = self.f.slots.len() as u32;
        let r = self.emit_instance_on(instance, vec![(Val::L(SmallVRegs::single(slot)), usize_), (Val::L(SmallVRegs::single(cx)), usize_)], out_poll, Some(fut_t));
        let rp = self.val_to_place(r);
        let pending = self.f.block();
        let vi_ready = self.variant_index(out_poll, LangItem::PollReady);
        self.test_tag(&rp, out_poll, vi_ready, pending);
        let ok_blk = self.cur;
        let scratch1 = self.f.slots.len() as u32;
        if let Some(c) = self.coro.as_mut() {
            let k = c.suspends.len();
            c.poll_scratch.push((scratch0, scratch1, k));
        }
        // Completed: drop the awaited future before reading the Ready value out of `rp`.
        // Invariant (relied on by coroutine_transform, which excludes await slots from its
        // variant-conflict pass): an await slot is live only between its `store_val` before
        // `head` and its drop here (or on cancel/unwind), and during that span no slot of
        // another variant is read or written. `rp` is either return registers or a
        // `poll_scratch` stack slot (never placed in the coroutine state), and `fut::drop`
        // cannot alias it. `read_place` then loads scalar leaves or copies an aggregate into
        // one fresh slot after `slot` is dead, so a later-variant slot may safely reuse
        // `slot`'s state bytes.
        let ts = self.scratch.stmt_temps.split_off(mark);
        self.truncate_scopes(depth);
        let seq = ts.iter().rev().map(|(a, t2, f2)| DropAct::Temp(*a, *t2, *f2)).collect();
        self.emit_drop_seq(seq);
        let dead_blk = self.cur;
        let dead_inst = self.f.blocks.insts(dead_blk as usize).len();
        if let Some(c) = self.coro.as_mut() {
            let k = c.suspends.len();
            c.await_slots.push(AwaitSpan { slot, point: k, init_blk, init_inst, ok_blk, dead_blk, dead_inst });
        }
        let (vp, vt) = self.project(&rp, out_poll, vi_ready, 0);
        let val = self.read_place(&vp, vt);
        let done = self.cur;
        // pending: suspend; resuming polls again; dropping the coroutine here runs the drops
        // of everything live at this point (the future included)
        self.switch(pending);
        self.push_scope();
        self.scratch.stmt_temps.push((slot, fut_t, None));
        let cancel_end = self.coro.as_ref().and_then(|c| c.cancel_end).unwrap_or(0);
        let acts = self.exit_actions(0, 0);
        let cancel = self.cancel_chain(&acts, cancel_end);
        self.scratch.stmt_temps.truncate(mark);
        self.truncate_scopes(depth);
        let vi_p = self.variant_index(poll_ret_self, LangItem::PollPending);
        let pv = self.build_enum(poll_ret_self, vi_p, Vec::new());
        let pend_blk = self.cur;
        self.ret_raw(pv, poll_ret_self);
        let at = self.ast().expr(e).lo;
        if let Some(c) = self.coro.as_mut() {
            c.suspends.push((pend_blk, head, cancel));
            c.await_at.push(at);
        }
        self.switch(done);
        val
    }

    /// Blocks running the drops `acts` (by their flags), then `end` (a coroutine dropped at a
    /// suspension point).
    pub(super) fn cancel_chain(&mut self, acts: &[DropAct], end: u32) -> u32 {
        let (cur, dead, pos) = (self.cur, self.dead_blk, self.pos);
        let fixed = self.pad_fixed.take();
        self.dead_blk = None;
        // a drop that panics unwinds into the drops after it (rustc's coroutine drop: drop
        // elaboration gives each drop an unwind edge to the rest)
        let saved_nounwind = std::mem::replace(&mut self.nounwind, 0);
        let mut next = end;
        for (k, a) in acts.iter().enumerate().rev() {
            let rest = &acts[k + 1..];
            let pad = if rest.is_empty() { None } else { Some(self.pad_for(rest)) };
            let b = self.f.block();
            self.switch(b);
            self.pad_fixed = Some(pad);
            self.emit_drop_act(a);
            self.pad_fixed = None;
            self.goto(next);
            next = b;
        }
        self.nounwind = saved_nounwind;
        self.cur = cur;
        self.dead_blk = dead;
        self.pos = pos;
        self.pad_fixed = fixed;
        next
    }

    /// No block jumps to the current one (code after a diverging expression or an
    /// `if` whose arms all diverged).
    pub(super) fn cur_unreachable(&self) -> bool {
        if self.cur == 0 {
            return false;
        }
        if self.dead_blk == Some(self.cur) {
            return true;
        }
        let c = self.cur;
        !self.f.blocks.iter().any(|b| b.term.succs(&self.f.ops).any(|x| x == c))
    }

    pub(super) fn ret_val(&mut self, v: Val, t: TyId) {
        self.ret_val_with(v, t, false)
    }

    /// `return` / `?`: an early exit also leaves the statements being evaluated, whose
    /// temporaries drop in scope order (exit_scopes); the normal end keeps the tail's
    /// temporaries for after the locals (pre-2024 tail rule, handled by the block).
    pub(super) fn ret_val_early(&mut self, v: Val, t: TyId) {
        let v = if self.scratch.stmt_temps.is_empty() { v } else { self.settle_before_temp_drop(v, t, 0) };
        self.ret_val_with(v, t, true)
    }

    pub(super) fn ret_val_with(&mut self, v: Val, t: TyId, early: bool) {
        if self.dead_blk == Some(self.cur) || (!matches!(&v, Val::M(..)) && self.cur_unreachable()) {
            // after a diverging expression: nothing to return
            self.term(Term::Unreachable);
            return;
        }
        // the return value is computed; every live local is dropped before returning
        let v = match v {
            Val::M(b, o) if !self.scratch.scope_locals.is_empty() => {
                // keep it out of reach of the drops (it may live in a local's memory)
                let tmp = self.new_slot_for(t);
                self.store_val(tmp, 0, t, Val::M(b, o));
                Val::M(tmp, 0)
            }
            v => v,
        };
        if early {
            self.exit_scopes(0, 0);
        } else {
            self.drop_scopes_from(0);
        }
        if self.coro.is_some() {
            return self.coro_complete(v, t);
        }
        match self.sret {
            Some(p) => {
                self.store_val(p, 0, t, v);
                self.term(Term::Ret0);
            }
            None => {
                let r = self.ret_vregs(v, t);
                if r.len() != self.f.rets().len() {
                    self.err(self.pos, "returned value does not match the return type -- check the tail expression's type".to_string());
                    self.term(Term::Unreachable);
                    return;
                }
                let ret = self.f.ops.ret(r.into_vec());
                self.term(ret);
            }
        }
    }

    // ------------------------------------------------------------ blocks / statements

    pub(super) fn lower_block(&mut self, b: BlockId) -> Val {
        self.push_scope();
        let v = self.lower_block_stmts(b);
        self.pop_scope();
        v
    }

    pub(super) fn lower_block_stmts(&mut self, b: BlockId) -> Val {
        let scope_mark = self.rare.as_ref().map_or(0, |r| r.probe_scope.len());
        let v = self.lower_block_stmts_inner(b);
        if let Some(r) = &mut self.rare { r.probe_scope.truncate(scope_mark); }
        v
    }

    /// makepad inspect: the first statement that starts on a probe point's line gets the probe call
    /// before it.
    pub(super) fn probe_before(&mut self, s: &Stmt) {
        let ast = self.ast();
        let pos = match s {
            Stmt::Let(r) => match ast.row(*r).init.get() { Some(e) => ast.expr(e).lo, None => return },
            Stmt::Expr(_, e) => ast.expr(*e).lo,
            Stmt::Attrs(r) => ast.expr(ast.row(*r).expr).lo,
            _ => return,
        };
        let line = self.u.prog.files[self.b.file as usize].line_col(pos).0 as u32;
        for k in 0..self.rare().probe_pts.len() {
            if self.rare().probe_pts[k].1 || self.rare().probe_pts[k].0.line != line {
                continue;
            }
            self.rare_mut().probe_pts[k].1 = true;
            let pt = self.rare().probe_pts[k].0.clone();
            let r = self.emit_probe(&pt);
            let _ = PROBE_RESULTS.try_with(|x| x.borrow_mut().push((pt.probe_slot, r)));
        }
    }

    /// The probe call: each probe parameter `name: &T` gets the address of the local or parameter
    /// `name` in scope (a register-held one is copied to a slot first: a snapshot).
    pub(super) fn emit_probe(&mut self, pt: &ProbePoint) -> Result<(), String> {
        let mut params: Vec<u32> = Vec::new();
        for p in self.b.param_pats.clone() {
            self.pat_binding_locals(p, &mut params);
        }
        if !self.b.locals.is_empty() && self.u.prog.syms.str(self.b.locals[0].name) == "self" {
            params.push(0);
        }
        let mut args = Vec::new();
        for (name, want) in &pt.params {
            // a probe parameter cannot be called `self`: `self_` (or `this`) names the receiver
            let name = if matches!(name.as_str(), "self_" | "this") { "self" } else { name.as_str() };
            let li = self.rare().probe_scope.iter().rev().chain(params.iter()).copied().find(|&li| self.u.prog.syms.str(self.b.locals[li as usize].name) == name);
            let Some(li) = li else {
                let mut names: Vec<String> = self.rare().probe_scope.iter().chain(params.iter()).map(|&li| self.u.prog.syms.str(self.b.locals[li as usize].name).to_string()).collect();
                names.sort_unstable();
                names.dedup();
                return Err(format!("no local or parameter `{}` in scope at line {} (in scope: {})", name, pt.line, names.join(", ")));
            };
            let t = self.u.tcx.tys.erase_regions(self.monomorphize(self.b.locals[li as usize].ty));
            // a reference local (`self: &mut ActorKit`) is also read through: the probe's `&T` of
            // its target is the reference's own value (read-only for the probe)
            if let crate::types::TyKind::Ref(_, inner, _) = self.u.tcx.tys.kind(t) {
                let inner = *inner;
                if self.u.tcx.tys.erase_all_regions(inner) == *want && self.u.tcx.tys.erase_all_regions(t) != *want {
                    let place = self.local_place(li);
                    let Val::L(v) = self.read_place(&place, t) else { return Err(format!("`{}`: a reference held in memory", name)) };
                    if v.is_empty() {
                        return Err(format!("`{}`: a reference without a value", name));
                    }
                    // a thin reference is one register, a wide one (slice, dyn) two: as the probe's `&T`
                    args.extend_from_slice(&v);
                    continue;
                }
            }
            // the same type modulo regions (`want` has none: probes.rs by_name_params)
            if self.u.tcx.tys.erase_all_regions(t) != *want {
                let shown = if name == "self" { "self (name it `self_` in the probe)".to_string() } else { format!("`{}`", name) };
                return Err(format!("{} is `{}` at line {}, the probe takes `&{}`", shown, crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t), pt.line, crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, *want)));
            }
            let addr = match self.local_place(li) {
                Place::Mem(a, 0) => a,
                Place::Mem(a, off) => {
                    let d = self.f.vreg(Cls::I);
                    self.emit(Inst::IBinI(IOp::Add, U64, d, a, off as i64));
                    d
                }
                Place::Regs(r) => {
                    let s = self.new_slot_for(t);
                    self.store_val(s, 0, t, Val::L(r));
                    s
                }
            };
            args.push(addr);
        }
        // a plain call (no unwind edge here): probes.rs makes it a guarded invoke whose unwind
        // edge disables the probe
        let mut b = self.f.blocks.at_mut(self.cur as usize);
        b.push(self.f.ops.call(Callee::Fn(pt.probe_slot), args, []), ((self.b.file as u64) << 32) | self.pos as u64);
        Ok(())
    }

    pub(super) fn lower_block_stmts_inner(&mut self, b: BlockId) -> Val {
        let ast = self.ast();
        let blk = ast.block(b);
        let n = blk.stmts().len();
        // the block span's edition, as region_scope::node_edition reads it
        let edition = self.u.prog.files[self.b.file as usize].edition_at(blk.lo);
        let mut result = Val::L(SmallVRegs::default());
        for (i, s) in ast.list(blk.stmts()).iter().enumerate() {
            if self.rare.as_ref().is_some_and(|r| !r.probe_pts.is_empty()) {
                self.probe_before(s);
            }
            // this statement's temporaries (an enclosing statement's stay pending)
            let mark = self.scratch.stmt_temps.len();
            let sd_mark = self.scratch.sd.len();
            // the depth a `let` extends its temporaries to (and a `super let`'s)
            let mut sd_extend: Option<usize> = None;
            if i + 1 == n && matches!(s, Stmt::Expr(false, _)) && edition < 2024 {
                if let Some(scope) = self.scratch.scope_marks.last_mut() {
                    scope.tail = Some(mark);
                }
            }
            match s {
                Stmt::Let(r) => {
                    let row = ast.row(*r);
                    let crate::ast::LetStmt { pat, init, else_, .. } = row;
                    let (attrs, super_) = (row.attrs(), row.is_super());
                    if !self.active(attrs) {
                        continue;
                    }
                    let t = self.body_pty(*pat);
                    // the bound variables belong to this block's scope even when their drop flag is
                    // made later in a nested one (`let y; if c { y = v; }`: y lives to the block end)
                    let mut lis = Vec::new();
                    self.pat_binding_locals(*pat, &mut lis);
                    // rustc region.rs resolve_local: a `super let` a parent `let` extends belongs to
                    // that `let`'s scope, and its initializer extends as a `let`'s does; any other
                    // belongs to the enclosing temporary scope and extends nothing
                    let extended = if super_ { self.rare.as_mut().and_then(|r| r.extended_super_lets.remove(&(blk.stmts().lo + i as u32))) } else { None };
                    let extend = !super_ || extended.is_some();
                    let depth = extended.unwrap_or(self.scratch.scope_marks.len() - 1);
                    if super_ {
                        sd_extend = Some(depth);
                    }
                    if super_ && !extend {
                        // the enclosing temporary scope is the statement's, not a scope of locals: only
                        // the formatting macros write `super let`, and their bindings have no drop glue
                        for &li in &lis {
                            let lt = self.monomorphize(self.b.locals[li as usize].ty);
                            if self.needs_drop_glue(lt) {
                                self.err(init.get().map_or(self.pos, |e| ast.expr(e).lo), "a `super let` binding with drop glue outside an extending `let` is not supported".to_string());
                            }
                        }
                    }
                    if self.rare.as_ref().is_some_and(|r| !r.probe_pts.is_empty()) {
                        self.rare_mut().probe_scope.extend(lis.iter().copied());
                    }
                    for li in lis {
                        self.scratch.decl_depth[li as usize] = Some(depth);
                    }
                    // a place matched against a pattern: what moves out of it is the pattern's
                    // by-value bindings (E0507/8/9 when the place is borrowed, indexed or of a
                    // Drop type); a plain `let x = place;` moves the whole value (lower_expr)
                    let plain_move = matches!(ast.pat(*pat), Pat::Ident { sub, by_ref: false, .. } if sub.is_none()) || matches!(ast.pat(*pat), Pat::Wild);
                    let mut scrut_read = None;
                    if let Some(e) = &init.get() {
                        if !plain_move && self.is_place_expr(*e) {
                            let mut x = *e;
                            while let ExprKind::Paren(y) = ast.expr(x).kind() { x = y; }
                            scrut_read = Some(x);
                            if self.pat_moves_droppable(*pat) {
                                if let Some(msg) = self.illegal_move(x) {
                                    self.err(ast.expr(*e).lo, msg);
                                }
                            }
                        }
                    }
                    let scrut_saved = std::mem::replace(&mut self.scrut_read, scrut_read);
                    match &init.get() {
                        Some(e) if matches!(ast.pat(*pat), Pat::Wild) && else_.is_none() && self.is_place_expr(*e) => {
                            // `let _ = place;` evaluates the place expression (an index is bounds
                            // checked and panics, an overloaded Index runs) but neither reads,
                            // moves nor drops it (Reference expressions.md place expression
                            // contexts; patterns.md wildcard pattern)
                            self.pos = ast.expr(*e).lo;
                            let _ = self.lower_place(*e);
                        }
                        Some(e) if else_.is_none() && self.is_place_expr(*e) && (matches!(ast.pat(*pat), Pat::Ident { by_ref: true, sub, .. } if sub.is_none()) || self.unsized_ty(t)) => {
                            // the initializer of `let` is a place expression context: `let ref a =
                            // *"abc"` borrows the place itself (an unsized one cannot be read as a
                            // value; Reference expressions.md place expression contexts)
                            self.pos = ast.expr(*e).lo;
                            self.want_mut = self.pat_binds_mut_ref(*pat);
                            let (place, pt) = self.lower_place(*e);
                            self.want_mut = false;
                            self.bind_pat_place(*pat, &place, pt);
                        }
                        Some(e)
                            if else_.is_none()
                                && !matches!(ast.pat(*pat), Pat::Wild) && !matches!(ast.pat(*pat), Pat::Ident { sub, .. } if sub.is_none())
                                && !self.b.coerce(e.0).is_some()
                                && self.field_move_path(*e).is_some() =>
                        {
                            // `let S { a, .. } = local(.f)*;` binds in place: what is moved out
                            // is tracked per field, the rest stays owned by the local
                            self.pos = ast.expr(*e).lo;
                            let (place, pt) = self.lower_place(*e);
                            let (li, path) = self.field_move_path(*e).unwrap_or((0, Vec::new()));
                            let saved = (self.match_root, self.pat_path.take());
                            self.match_root = Some(MatchRoot::Local(li));
                            self.pat_path = Some(path);
                            self.bind_pat_place(*pat, &place, pt);
                            self.match_root = saved.0;
                            self.pat_path = saved.1;
                        }
                        Some(e)
                            if else_.is_none()
                                && !matches!(ast.pat(*pat), Pat::Wild) && !matches!(ast.pat(*pat), Pat::Ident { sub, by_ref: false, .. } if sub.is_none())
                                && !self.b.coerce(e.0).is_some()
                                && self.is_place_expr(*e)
                                && (self.pat_binds_by_ref(*pat) || !self.pat_moves_droppable(*pat)) =>
                        {
                            // `let E(ref mut r, _) = *p;` / a captured variable: by-reference
                            // bindings borrow the place itself, never a copy of it (rustc binds
                            // patterns against the place expression)
                            self.pos = ast.expr(*e).lo;
                            self.want_mut = self.pat_binds_mut_ref(*pat);
                            let (place, pt) = self.lower_place(*e);
                            self.want_mut = false;
                            self.bind_pat_place(*pat, &place, pt);
                        }
                        Some(e) => {
                            self.pos = ast.expr(*e).lo;
                            let mut ext = Vec::new();
                            if extend {
                                let mut super_lets = Vec::new();
                                self.collect_extending(*e, &mut ext, &mut super_lets);
                                for st in super_lets {
                                    self.rare_mut().extended_super_lets.insert(st, depth);
                                }
                            }
                            for x in &ext {
                                self.rare_mut().extend_ops.insert(*x, depth);
                            }
                            if !ext.is_empty() {
                                sd_extend = Some(depth);
                            }
                            let depth_here = self.scratch.scope_marks.len() - 1;
                            let sc_mark = self.scope_temp_range(depth_here).len();
                            let place_else = if else_.is_some()
                                && self.is_place_expr(*e)
                                && !self.b.coerce(e.0).is_some()
                                && self.pat_binds_by_ref(*pat)
                                && !self.pat_moves_droppable(*pat)
                            {
                                self.want_mut = self.pat_binds_mut_ref(*pat);
                                let (place, _) = self.lower_place(*e);
                                self.want_mut = false;
                                Some(place)
                            } else {
                                None
                            };
                            let v = if place_else.is_some() {
                                self.unit()
                            } else if self.unsized_ty(t) && self.is_place_expr(*e) {
                                // A let-else slice initializer is a place, just like a match
                                // scrutinee. Keep its fat pointer (including the length), rather
                                // than loading an unsized value through only its data pointer.
                                self.want_mut = self.pat_binds_mut_ref(*pat);
                                let (place, pt) = self.lower_place(*e);
                                self.want_mut = false;
                                self.read_place(&place, pt)
                            } else {
                                self.lower_expr_coerced(*e, t)
                            };
                            for x in &ext {
                                self.rare_mut().extend_ops.remove(x);
                            }
                            match &else_.get() {
                                None if matches!(ast.pat(*pat), Pat::Wild) => self.drop_val(v, t),
                                None if !matches!(ast.pat(*pat), Pat::Ident { .. }) && self.needs_drop_glue(t) && self.rvalue_rooted(*e) => {
                                    // `let (x, _) = (a, b);`: the value is a temporary of the
                                    // statement; what the pattern does not move out of it drops at
                                    // the statement's end (with `ref` bindings: the block's)
                                    let place = self.val_to_place(v);
                                    let a = self.place_addr(&place, t);
                                    let f = self.new_drop_flag(|| FlagOf::Temp(a, t));
                                    self.emit(Inst::Iconst(f, 1));
                                    let saved = (self.match_root, self.pat_path.take());
                                    self.match_root = Some(MatchRoot::Temp(f));
                                    self.pat_path = Some(Vec::new());
                                    let pos = self.scope_local_range(depth_here).len();
                                    self.bind_pat_place(*pat, &Place::Mem(a, 0), t);
                                    self.match_root = saved.0;
                                    self.pat_path = saved.1;
                                    if self.pat_binds_by_ref(*pat) {
                                        if !self.scratch.scope_marks.is_empty() {
                                            let d = self.scratch.scope_marks.len() - 1;
                                            self.push_scope_temp_at(d, (a, t, Some(f)), pos);
                                        }
                                    } else {
                                        self.scratch.stmt_temps.push((a, t, Some(f)));
                                    }
                                }
                                // in a const / static initializer a `ref` binding borrows a
                                // temporary of the initializer's 'static scope: it lives in
                                // static memory (`const C: &[N; 2] = { let [_, ref x @ .., _] =
                                // [..]; x };`)
                                // the same for a promotable initializer anywhere (rustc
                                // promote_consts: the `ref` binding's borrow of the temporary is
                                // promoted -- `let [_, ref x @ .., _] = [N(1), ..]` in a const fn
                                // returning `&'static`)
                                None if self.pat_binds_by_ref(*pat) && !self.is_place_expr(*e) && (self.const_init || (!self.pat_binds_mut_ref(*pat) && self.promotable(*e))) => {
                                    let l = self.layout(t);
                                    let addr = self.u.rw_sym(l.size.max(1) as u64, l.align.max(8) as u64, Some(t));
                                    let p = self.f.vreg(Cls::I);
                                    self.emit(Inst::Addr(p, addr));
                                    self.store_val(p, 0, t, v);
                                    self.bind_pat_place(*pat, &Place::Mem(p, 0), t);
                                }
                                None => self.bind_pat(*pat, v, t),
                                Some(eb) => {
                                    let fail = self.f.block();
                                    let has_place = place_else.is_some();
                                    let place = place_else.unwrap_or_else(|| self.val_to_place(v));
                                    // the initializer's temporaries get drop flags: the failing
                                    // path drops them before the else block (whose own exits must
                                    // not drop them again)
                                    let lo_t = mark.min(self.scratch.stmt_temps.len());
                                    for k in lo_t..self.scratch.stmt_temps.len() {
                                        if self.scratch.stmt_temps[k].2.is_none() {
                                            let (ta, tt, _) = self.scratch.stmt_temps[k];
                                            let fl = self.new_drop_flag(|| FlagOf::Temp(ta, tt));
                                            self.emit(Inst::Iconst(fl, 1));
                                            self.scratch.stmt_temps[k].2 = Some(fl);
                                        }
                                    }
                                    // so do lifetime-extended ones (`let 0 = &make().1 else`):
                                    // the failing path drops them before the else block too
                                    let top = self.scope_temp_range(depth_here);
                                    for k in top.skip(sc_mark) {
                                        if self.scratch.scope_temps[k].2.is_none() {
                                            let (ta, tt, _) = self.scratch.scope_temps[k];
                                            let fl = self.new_drop_flag(|| FlagOf::Temp(ta, tt));
                                            self.emit(Inst::Iconst(fl, 1));
                                            self.scratch.scope_temps[k].2 = Some(fl);
                                        }
                                    }
                                    self.test_pat(*pat, &place, t, fail);
                                    let ok = self.cur;
                                    self.switch(fail);
                                    // a value that did not match is dropped before the else block runs
                                    // (rustc: the scrutinee temporary ends with the failed match)
                                    let owned = !has_place && self.needs_drop_glue(t) && self.rvalue_rooted(*e);
                                    if owned {
                                        let a = self.place_addr(&place, t);
                                        self.drop_at(a, t);
                                    }
                                    // and so are the initializer's temporaries (`make().field`):
                                    // the else block runs after them (they stay registered for
                                    // the matching path, which drops them at the statement's end)
                                    let mut ts: Vec<(VReg, TyId, Option<VReg>)> = self.scratch.stmt_temps[mark.min(self.scratch.stmt_temps.len())..].to_vec();
                                    let top = &self.scratch.scope_temps[self.scope_temp_range(depth_here)];
                                    ts.extend(top.iter().skip(sc_mark).copied());
                                    for (a, tt, fl) in ts.into_iter().rev() {
                                        if let Some(fl) = fl {
                                            self.drop_flagged_temp(a, tt, fl);
                                            self.emit(Inst::Iconst(fl, 0));
                                        }
                                    }
                                    self.lower_block_tscope(*eb);
                                    self.term(Term::Unreachable);
                                    self.switch(ok);
                                    if owned {
                                        // matched: what the pattern does not move drops at the
                                        // statement's end
                                        let a = self.place_addr(&place, t);
                                        let f = self.new_drop_flag(|| FlagOf::Temp(a, t));
                                        self.emit(Inst::Iconst(f, 1));
                                        let saved = (self.match_root, self.pat_path.take());
                                        self.match_root = Some(MatchRoot::Temp(f));
                                        self.pat_path = Some(Vec::new());
                                        self.bind_pat_place(*pat, &Place::Mem(a, 0), t);
                                        self.match_root = saved.0;
                                        self.pat_path = saved.1;
                                        self.scratch.stmt_temps.push((a, t, Some(f)));
                                    } else {
                                        self.bind_pat_place(*pat, &place, t);
                                    }
                                }
                            }
                        }
                        None => {
                            // declared, assigned later: every binding's storage begins here
                            // (rustc: StorageLive at the `let`), so its slot address dominates
                            // every later assignment and use. `let (a, b);` binds a tuple
                            // pattern's idents: allocated lazily at the first assignment, one
                            // branch's SlotAddr would be the address the other branches use.
                            let mut lis = Vec::new();
                            self.pat_binding_locals(*pat, &mut lis);
                            for li in lis {
                                self.alloc_local(li);
                            }
                        }
                    }
                    self.scrut_read = scrut_saved;
                }
                // stripped at load (program::strip_cfg_stmts)
                Stmt::Item(_) | Stmt::Empty | Stmt::Attrs(..) => {}
                Stmt::Expr(semi, e) => {
                    self.pos = ast.expr(*e).lo;
                    let v = self.lower_expr(*e);
                    // a block's tail is a coercion site (`&self.v` as `&[T]`, `self` as `&dyn Tr`)
                    let et = self.body_ty(*e);
                    let v = if i == n - 1 && !*semi { self.apply_coercion(*e, v, et) } else { v };
                    if i == n - 1 && !*semi {
                        result = v;
                    } else {
                        // a discarded rvalue that owns resources is dropped here
                        let et = self.body_ty(*e);
                        if !self.is_place_expr(*e) && self.needs_drop_glue(et) {
                            self.drop_val(v, et);
                        } else if self.needs_drop_glue(et) {
                            // `x;` / `s.f;`: a place in value context is moved out and the
                            // temporary dropped at the statement's end (rustc: use of moved
                            // value afterwards)
                            let se = strip_paren(ast, *e);
                            let moved = match (self.field_move_path(se), self.b.res.get(&se.0).copied()) {
                                (Some((li, path)), _) => {
                                    self.moved_field(li, &path);
                                    true
                                }
                                (None, Some(Res::Local(li))) if self.scratch.foreign[li as usize] => {
                                    self.moved_local(li);
                                    true
                                }
                                // out of a temporary (`*pair().0;`, `make().f;`), which drops without it
                                _ => self.rvalue_proj(se).is_some(),
                            };
                            if moved {
                                self.drop_val(v, et);
                            }
                        }
                    }
                }
            }
            // a block's tail expression is a temporary scope only from edition 2024
            // (Reference destructors.scope.temporary.edition2024); before, its temporaries
            // live to the end of the enclosing temporary scope
            let is_tail = i + 1 == n && matches!(s, Stmt::Expr(false, _));
            // a `super let` has no statement scope: its temporaries belong to the enclosing one
            // (rustc region.rs resolve_stmt)
            let super_let = matches!(s, Stmt::Let(r) if ast.row(*r).is_super());
            // a `let` that extends temporaries: every tracked slot it made lives to its scope's
            // end, not the statement's
            if let Some(d) = sd_extend {
                for e in &mut self.scratch.sd[sd_mark..] {
                    if e.2.is_none() {
                        e.2 = Some(d);
                    }
                }
            }
            if (!is_tail || edition >= 2024) && !super_let {
                if is_tail {
                    result = self.settle_before_temp_drop(result, self.body_ty(match s { Stmt::Expr(_, e) => *e, _ => ExprId(0) }), mark);
                }
                self.drop_stmt_temps_from(mark);
                self.end_storage(sd_mark, |life| life.is_none());
            }
        }
        result
    }

    /// A value that may live in a temporary about to be dropped is read into registers / its
    /// own slot first.
    pub(super) fn settle_before_temp_drop(&mut self, v: Val, t: TyId, mark: usize) -> Val {
        match v {
            Val::M(..) if mark < self.scratch.stmt_temps.len() => {
                let pl = self.val_to_place(v);
                let x = self.read_place(&pl, t);
                match x {
                    Val::M(..) => {
                        let slot = self.new_slot_for(t);
                        self.store_val(slot, 0, t, x);
                        Val::M(slot, 0)
                    }
                    x => x,
                }
            }
            v => v,
        }
    }

    /// A block that is a temporary scope of its own and whose value is discarded (loop
    /// bodies, the diverging else block of let-else): Reference destructors.scope.temporary
    /// "The body of an if, while or loop expression".
    pub(super) fn lower_block_tscope(&mut self, b: BlockId) -> Val {
        let mark = self.scratch.stmt_temps.len();
        self.lower_block(b);
        self.drop_stmt_temps_from(mark);
        self.unit()
    }

    /// Whether capture `i` (local `li`) of closure `ce` is by value (typeck's decision).
    /// The fields a precise by-value capture owns (None: the whole local).
    pub(super) fn storage_for_closure(&self, ce: u32) -> &crate::layout::ClosureStorage {
        &self.rare().closure_storage[&ce]
    }

    /// The fields capture `i` (local `li`) of closure or async block `ce` takes from its local
    /// (None: the whole local). A by-value capture of a Copy place copies it and takes nothing: the
    /// local keeps it, and a Drop value it sits in drops with the local (rustc upvar.rs leaves such
    /// a capture untruncated, `move || req.parts.path.0.len()`).
    pub(super) fn capture_paths(&mut self, ce: u32, i: usize, li: u32) -> Option<Vec<Vec<u32>>> {
        let paths = self.storage_for_closure(ce).owned_paths.get(i).cloned().flatten()?;
        let lt = self.monomorphize(self.b.locals[li as usize].ty);
        Some(paths.into_iter().filter(|path| self.path_ty(lt, path).is_none_or(|t| !self.u.is_copy(t))).collect())
    }

    /// The type of field path `path` (struct and tuple field indices) inside a value of type `ty`.
    pub(super) fn path_ty(&self, ty: TyId, path: &[u32]) -> Option<TyId> {
        let mut t = ty;
        for &fi in path {
            t = match self.kind(t) {
                TyKind::Tuple(args) => *self.u.tcx.tys.list(args).get(fi as usize)?,
                TyKind::Adt(d, args, _) => self.u.tcx.field_ty(&self.u.prog,
                    crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d, 0, fi, self.u.tcx.tys.list(args)),
                _ => return None,
            };
        }
        Some(t)
    }

    /// The root-slot environment copies the root's bytes, but only captured
    /// paths are owned. Exclude siblings at every depth from the FnOnce body's
    /// drop tree, just as the enclosing body excludes the paths moved into it.
    pub(super) fn exclude_uncaptured_fields(&mut self, li: u32, ty: TyId, owned: &[Vec<u32>], prefix: &mut Vec<u32>) {
        if owned.iter().any(|path| path == prefix) { return; }
        let fields: Vec<TyId> = match self.kind(ty) {
            TyKind::Tuple(args) => self.u.tcx.tys.list(args).to_vec(),
            TyKind::Adt(d, args, _) => {
                let n = self.u.tcx.adts.get(&d).map_or(0, |a| a.variants[0].fields.len());
                (0..n).map(|i| self.u.tcx.field_ty(&self.u.prog,
                    crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog),
                    d, 0, i as u32, self.u.tcx.tys.list(args))).collect()
            }
            _ => Vec::new(),
        };
        for (fi, ft) in fields.into_iter().enumerate() {
            prefix.push(fi as u32);
            if owned.iter().any(|path| path.starts_with(prefix)) {
                self.exclude_uncaptured_fields(li, ft, owned, prefix);
            } else {
                let path: Vec<_> = prefix.iter().map(|&fi| (0, fi)).collect();
                self.moved_field(li, &path);
            }
            prefix.pop();
        }
    }

    pub(super) fn capture_by_value(&self, ce: u32, i: usize, _li: u32) -> bool {
        self.storage_for_closure(ce).by_value.get(i).copied().unwrap_or(false)
    }

    /// The field path of a scrutinee in its owner (for partial moves by its patterns).
    pub(super) fn root_path(&self, x: ExprId, root: Option<MatchRoot>, temp: &Option<ScrutTemp>) -> Option<Vec<(u32, u32)>> {
        match root {
            Some(MatchRoot::Local(r)) => match self.field_move_path(x) {
                Some((li, p)) if li == r => Some(p),
                _ => None,
            },
            // a temporary scrutinee: parts moved out are tracked from the temporary's root
            Some(MatchRoot::Temp(_)) => Some(temp.as_ref().map_or(Vec::new(), |t| t.path.clone())),
            None => None,
        }
    }
}
