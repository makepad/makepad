//! Expressions, assignment, coercions and aggregate construction.

use super::*;

const INLINE_MEMSET_MAX_BYTES: u64 = 64;

impl<'a> Lcx<'a> {
    /// `a = v` for a place expression `a`: drops its old value (what of it was not moved out),
    /// then writes.
    pub(super) fn assign_to(&mut self, a: ExprId, v: Val) {
                // a local: drop its old value if it holds one, then it owns the new one. A
                // capture of an Fn/FnMut closure always holds a value (never moved out, and rustc
                // rejects capturing an unassigned local): it takes the place path below, its old
                // value dropped before the write (it leaked: app_main!'s `app_value = ..` kept
                // every design re-run's app tree)
                if let ExprKind::Path(_) = &self.ast().expr(strip_paren(self.ast(), a)).kind() {
                    if let Some(Res::Local(li)) = self.b.res.get(&strip_paren(self.ast(), a).0).copied().filter(|r| !matches!(r, Res::Local(li) if self.scratch.foreign[*li as usize] && !self.capture_flag.contains_key(li))) {
                        let lt = self.monomorphize(self.b.locals[li as usize].ty);
                        if self.scratch.foreign[li as usize] {
                            // a by-value capture in a state with drop flags: the old value drops
                            // if its flag says it is there, and the state owns the new one
                            let (env, off) = self.capture_flag[&li];
                            let pl = self.local_place(li);
                            if self.needs_drop_glue(lt) && self.dead_blk != Some(self.cur) {
                                let f = self.f.vreg(Cls::I);
                                self.emit(Inst::Load(Mem::Int(1, false), f, env, off));
                                let (yes, join) = (self.f.block(), self.f.block());
                                self.term(Term::Branch(f, yes, join));
                                self.switch(yes);
                                let addr = self.place_addr(&pl, lt);
                                self.drop_at(addr, lt);
                                self.goto(join);
                                self.switch(join);
                            }
                            self.write_place(&pl, lt, v);
                            let one = self.iconst(1);
                            self.emit(Inst::Store(Mem::Int(1, false), env, off, one));
                            return;
                        }
                        let dynamic = self.unwind_on() && self.nounwind == 0 && self.needs_drop_glue(lt) && self.scratch.drop_flags[li as usize].is_some() && !self.scratch.foreign[li as usize] && self.u.drop_may_unwind(lt);
                        if dynamic && self.dead_blk != Some(self.cur) {
                            // rustc's drop-and-replace: if dropping the old value panics, the new
                            // one is still assigned on the unwind path (and dropped by the
                            // cleanup that follows)
                            let cp = self.cleanup_pad();
                            let (cur, pos) = (self.cur, self.pos);
                            let pb = self.f.block();
                            self.switch(pb);
                            let pl = self.local_place(li);
                            self.write_place(&pl, lt, v.clone());
                            let f = self.flag_of(li);
                            self.emit(Inst::Iconst(f, 1));
                            // the new value is whole: no part of it is moved out
                            if let Some(es) = self.field_moved.get(&li).cloned() {
                                for (_, mf) in es {
                                    self.emit(Inst::Iconst(mf, 0));
                                }
                            }
                            self.goto(cp);
                            self.cur = cur;
                            self.pos = pos;
                            let saved = self.pad_fixed.replace(Some(pb));
                            self.drop_local_before_rebind(li);
                            self.pad_fixed = saved;
                        } else {
                            self.drop_local_before_rebind(li);
                        }
                        let pl = self.local_place(li);
                        self.write_place(&pl, lt, v);
                        self.own_local(li);
                        return;
                    }
                }
                self.want_mut = true;
                let (pl, pt) = self.lower_place(a);
                self.want_mut = false;
                if self.needs_drop_glue(pt) {
                    let addr = self.place_addr(&pl, pt);
                    // a field that was (partly) moved out: drop only what it still owns
                    let moved = self.field_move_path(a).and_then(|(li, path)| {
                        let es: Vec<(Vec<(u32, u32)>, VReg)> = self.field_moved.get(&li)?.iter().filter(|x| x.0.starts_with(&path)).cloned().collect();
                        if es.is_empty() {
                            None
                        } else {
                            Some((path, es))
                        }
                    });
                    match moved {
                        Some((path, es)) => {
                            self.drop_tree(&es, addr, pt, &path);
                            for (_, f) in &es {
                                self.emit(Inst::Iconst(*f, 0));
                            }
                        }
                        None => {
                            if self.unwind_on() && self.nounwind == 0 && self.dead_blk != Some(self.cur) && self.u.drop_may_unwind(pt) {
                                // drop-and-replace: a panicking drop still leaves the new value in
                                // the place, which the cleanup that follows then drops
                                let cp = self.cleanup_pad();
                                let (cur, pos) = (self.cur, self.pos);
                                let pb = self.f.block();
                                self.switch(pb);
                                self.write_place(&pl, pt, v.clone());
                                self.goto(cp);
                                self.cur = cur;
                                self.pos = pos;
                                let saved = self.pad_fixed.replace(Some(pb));
                                self.drop_at(addr, pt);
                                self.pad_fixed = saved;
                            } else {
                                self.drop_at(addr, pt);
                            }
                        }
                    }
                    // into the place itself (a register-held local's address is a spill copy)
                    self.write_place(&pl, pt, v);
                    self.watch_write(a, &pl, pt);
                    return;
                }
                self.write_place(&pl, pt, v);
                self.watch_write(a, &pl, pt);
    }

    /// makepad inspect's field watch: after a write to the place of assignee `a`, the watch hit
    /// when `a` is a watched field (`x.field`, through any autoderef of references and boxes).
    pub(super) fn watch_write(&mut self, a: ExprId, pl: &Place, pt: TyId) {
        if self.watch_fields.is_empty() {
            return;
        }
        let ae = strip_paren(self.ast(), a);
        let ExprKind::Field(x, _) = &self.ast().expr(ae).kind() else { return };
        let x = *x;
        let Some(&(derefs, fi)) = self.b.field_idx.get(&ae.0) else { return };
        let mut t = self.body_ty(x);
        for _ in 0..derefs {
            t = match self.kind(t) {
                TyKind::Ref(_, inner, _) | TyKind::Ptr(_, inner) => inner,
                _ => match self.box_inner(t) {
                    Some(inner) => inner,
                    None => return,
                },
            };
        }
        let TyKind::Adt(def, _, _) = self.kind(t) else { return };
        let Some(w) = self.watch_fields.iter().find(|w| w.adt == def && w.field == fi).cloned() else { return };
        // what the hit reads at the address: 1 f32, 2 f64, 3 bool, 4 signed, 5 unsigned, 0 bytes
        let size = self.layout(pt).size as u64;
        let (kind, size) = match self.kind(pt) {
            TyKind::Float(Prim::F32) => (1u64, 4u64),
            TyKind::Float(_) => (2, 8),
            TyKind::Bool => (3, 1),
            TyKind::Int(Prim::I8 | Prim::I16 | Prim::I32 | Prim::I64 | Prim::Isize) => (4, size),
            TyKind::Int(Prim::U8 | Prim::U16 | Prim::U32 | Prim::U64 | Prim::Usize) | TyKind::Char => (5, size),
            _ => (0, size.min(64)),
        };
        let addr = self.place_addr(pl, pt);
        let pos = ((self.b.file as u64) << 32) | self.pos as u64;
        let sym = self.u.syms.intern(crate::syms::SymKind::Rt("watch_hit"), w.hit);
        let (iv, kv, pv) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I), self.f.vreg(Cls::I));
        self.emit(Inst::Iconst(iv, w.idx as i64));
        self.emit(Inst::Iconst(kv, ((kind << 32) | size) as i64));
        self.emit(Inst::Iconst(pv, pos as i64));
        self.emit(Inst::Call(Callee::Host(sym), vec![iv, addr, kv, pv], Vec::new()));
        let _ = WATCH_RESULTS.try_with(|r| r.borrow_mut().push((w.slot, pos)));
    }

    /// Assigns the parts of the value at `pl: t` to the assignee expression `a` (tuple, array,
    /// struct literal, `_`, `..` in a destructuring assignment; a place expression otherwise).
    /// Assigns the parts of the value at `pl` (type `t`) to assignee expression `a`. `src` is
    /// None for a temporary (parts matched by `_` / `..` or not mentioned are dropped here),
    /// Some(root) for a place (never dropped by the assignment; `root` is the local and field
    /// path the place is in, when it is one, so a moved-out leaf clears that part's drop flag).
    pub(super) fn assign_parts(&mut self, a: ExprId, pl: &Place, t: TyId, src: Option<Option<(u32, Vec<(u32, u32)>)>>) {
        let ast = self.ast();
        let temp = src.is_none();
        let sub = |src: &Option<Option<(u32, Vec<(u32, u32)>)>>, vi: u32, fi: u32| src.as_ref().map(|r| r.as_ref().map(|(li, p)| { let mut p = p.clone(); p.push((vi, fi)); (*li, p) }));
        let is_rest = |x: ExprId| matches!(ast.expr(x).kind(), ExprKind::Range(crate::ast::OptExprId::NONE, crate::ast::OptExprId::NONE, false));
        match &ast.expr(a).kind() {
            ExprKind::Paren(x) if matches!(ast.expr(*x).kind(), ExprKind::Range(crate::ast::OptExprId::NONE, crate::ast::OptExprId::NONE, false)) => {
                if temp && self.needs_drop_glue(t) {
                    let ad = self.place_addr(pl, t);
                    self.drop_at(ad, t);
                }
            }
            ExprKind::Paren(x) => self.assign_parts(*x, pl, t, src),
            ExprKind::Underscore => {
                if temp && self.needs_drop_glue(t) {
                    let ad = self.place_addr(pl, t);
                    self.drop_at(ad, t);
                }
            }
            ExprKind::Tuple(elems) => {
                let elems = ast.list(*elems).to_vec();
                let m = match self.kind(t) {
                    TyKind::Tuple(v) => self.u.tcx.tys.list(v).len(),
                    _ => return,
                };
                let r = elems.iter().position(|x| is_rest(*x));
                let n = elems.len();
                let mut used = vec![false; m];
                for (i, x) in elems.iter().enumerate() {
                    if Some(i) == r {
                        continue;
                    }
                    let fi = match r {
                        Some(r) if i > r => m - (n - i),
                        _ => i,
                    };
                    if fi >= m {
                        continue;
                    }
                    used[fi] = true;
                    let (fp, ft) = self.project(pl, t, 0, fi as u32);
                    self.assign_parts(*x, &fp, ft, sub(&src, 0, fi as u32));
                }
                for fi in 0..m {
                    if temp && !used[fi] {
                        let (fp, ft) = self.project(pl, t, 0, fi as u32);
                        if self.needs_drop_glue(ft) {
                            let ad = self.place_addr(&fp, ft);
                            self.drop_at(ad, ft);
                        }
                    }
                }
            }
            ExprKind::Array(elems) => {
                let elems = ast.list(*elems).to_vec();
                let (et, m) = match self.kind(t) {
                    TyKind::Array(e, n) => (e, n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length") as usize),
                    _ => return,
                };
                let stride = {
                    let l = self.layout(et);
                    crate::layout::round_up(l.size, l.align)
                };
                let base = self.place_addr(pl, t);
                let r = elems.iter().position(|x| is_rest(*x));
                let n = elems.len();
                let mut used = vec![false; m];
                for (i, x) in elems.iter().enumerate() {
                    if Some(i) == r {
                        continue;
                    }
                    let fi = match r {
                        Some(r) if i > r => m - (n - i),
                        _ => i,
                    };
                    if fi >= m {
                        continue;
                    }
                    used[fi] = true;
                    let ea = self.addr_add(base, (fi as u32 * stride) as i32);
                    // an element of a fixed-length array is its own move path (rustc: a constant
                    // index), as in a `let [..]` pattern: a leaf that moves it out clears its drop
                    // flag, and the source drops only the elements left in it
                    self.assign_parts(*x, &Place::Mem(ea, 0), et, sub(&src, ARRAY_STEP, fi as u32));
                }
                for fi in 0..m {
                    if temp && !used[fi] && self.needs_drop_glue(et) {
                        let ea = self.addr_add(base, (fi as u32 * stride) as i32);
                        self.drop_at(ea, et);
                    }
                }
            }
            ExprKind::Call(_, args) => {
                let args = ast.list(*args).to_vec();
                let vi = match self.b.res.get(&a.0) {
                    Some(Res::Def(d)) if self.u.prog.def(*d).kind == DefKind::Variant => self.u.prog.def(*d).sub,
                    _ => 0,
                };
                let nf = match self.kind(t) {
                    TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d).map_or(0, |x| x.variants.get(vi as usize).map_or(0, |v| v.fields.len())),
                    _ => 0,
                };
                let r = args.iter().position(|x| is_rest(*x));
                let n = args.len();
                let mut used = vec![false; nf];
                for (i, x) in args.iter().enumerate() {
                    if Some(i) == r {
                        continue;
                    }
                    let fi = match r {
                        Some(r) if i > r => nf.wrapping_sub(n - i),
                        _ => i,
                    };
                    if fi >= nf {
                        continue;
                    }
                    used[fi] = true;
                    let (fp, ft) = self.project(pl, t, vi, fi as u32);
                    self.assign_parts(*x, &fp, ft, sub(&src, vi, fi as u32));
                }
                for fi in 0..nf {
                    if temp && !used[fi] {
                        let (fp, ft) = self.project(pl, t, vi, fi as u32);
                        if self.needs_drop_glue(ft) {
                            let ad = self.place_addr(&fp, ft);
                            self.drop_at(ad, ft);
                        }
                    }
                }
            }
            ExprKind::Struct(row) => {
                let fields = ast.list(ast.row(*row).fields()).to_vec();
                let vi = match self.b.res.get(&a.0) {
                    Some(Res::Def(d)) if self.u.prog.def(*d).kind == DefKind::Variant => self.u.prog.def(*d).sub,
                    _ => 0,
                };
                let nf = match self.kind(t) {
                    TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d).map_or(0, |x| x.variants.get(vi as usize).map_or(0, |v| v.fields.len())),
                    TyKind::Tuple(v) => self.u.tcx.tys.list(v).len(),
                    _ => 0,
                };
                let mut used = vec![false; nf];
                for fe in &fields {
                    let txt = self.ident_text(fe.name);
                    let name = if txt.as_bytes()[0].is_ascii_digit() {
                        txt.parse::<u32>().unwrap_or(0) | 0x8000_0000
                    } else {
                        self.u.prog.syms.get(txt).unwrap_or(u32::MAX)
                    };
                    if let Some(fi) = self.field_index(t, vi, name) {
                        if (fi as usize) < nf {
                            used[fi as usize] = true;
                        }
                        let (fp, ft) = self.project(pl, t, vi, fi);
                        self.assign_parts(fe.expr, &fp, ft, sub(&src, vi, fi));
                    }
                }
                for fi in 0..nf {
                    if temp && !used[fi] {
                        let (fp, ft) = self.project(pl, t, vi, fi as u32);
                        if self.needs_drop_glue(ft) {
                            let ad = self.place_addr(&fp, ft);
                            self.drop_at(ad, ft);
                        }
                    }
                }
            }
            _ => {
                let v = self.read_place(pl, t);
                // moved out of a place: that part of the root local is not dropped again
                if let Some(Some((li, path))) = &src {
                    if self.needs_drop_glue(t) {
                        let (li, path) = (*li, path.clone());
                        self.moved_field(li, &path);
                    }
                }
                // rustc's `a = lhs0`: the part coerces to the assignee's type (`&Box<T>` to `&T`)
                let at = self.body_ty(a);
                let v = self.apply_coercion_at(a.0 | crate::typeck::ASSIGN_VALUE_KEY, t, v, at);
                self.assign_to(a, v);
            }
        }
    }

    /// Length of the first array type inside pointer / ADT type `t` (pointee, then args).
    pub(super) fn array_len_in(&self, t: TyId, depth: u32) -> u64 {
        if depth > 8 {
            return 0;
        }
        match self.kind(t) {
            TyKind::Array(_, n) => n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length"),
            TyKind::Ref(_, a, _) | TyKind::Ptr(_, a) => self.array_len_in(a, depth + 1),
            TyKind::Adt(_, xs, _) => self.u.tcx.tys.list(xs).iter().map(|x| self.array_len_in(*x, depth + 1)).find(|n| *n != 0).unwrap_or(0),
            _ => 0,
        }
    }

    /// N of the `[T; N]` -> `[T]` unsizing from pointee `a` to `b` (directly or in a struct tail).
    pub(super) fn unsize_len(&self, a: TyId, b: TyId) -> u64 {
        match (self.kind(a), self.kind(b)) {
            (TyKind::Array(_, n), TyKind::Slice(_)) => n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length"),
            (TyKind::Ref(_, source, _) | TyKind::Ptr(_, source), TyKind::Ref(_, target, _) | TyKind::Ptr(_, target)) => self.unsize_len(source, target),
            (TyKind::Adt(_, xs, _), TyKind::Adt(_, ys, _)) => {
                for (x, y) in self.u.tcx.tys.list(xs).iter().zip(self.u.tcx.tys.list(ys).iter()) {
                    if x != y {
                        return self.unsize_len(*x, *y);
                    }
                }
                0
            }
            _ => 0,
        }
    }

    /// The `&'static Location` a call made here passes to a #[track_caller] callee.
    pub(super) fn caller_location_val(&mut self) -> VReg {
        if let Some(p) = self.caller_loc {
            return p;
        }
        let (l, c) = self.u.prog.files[self.b.file as usize].location(self.pos);
        let path = self.u.prog.file_paths[self.b.file as usize].clone();
        let addr = location_const(self.u, &path, l as u32, c as u32);
        let r = self.f.vreg(Cls::I);
        self.emit(Inst::Addr(r, addr));
        r
    }

    /// Discriminant of the enum value of type `t` at `base + off` (tag decoded, a single
    /// variant's constant); `remap`: emit_decode_tag.
    pub(super) fn load_disc(&mut self, base: VReg, off: i32, t: TyId, remap: bool) -> Option<SmallVRegs> {
        self.check_provided_opaque_enum(t, "matched on");
        let l = self.layout(t);
        let adt = match self.kind(t) {
            TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d)?,
            _ => return None,
        };
        if l.tag.is_none() && !matches!(l.enc, crate::layout::TagEnc::Single(_)) {
            return None;
        }
        let pos = ((self.b.file as u64) << 32) | self.pos as u64;
        let cur = self.cur;
        glue::emit_load_disc_regs(self.u, &mut self.f, cur, pos, base, off, &l, &adt, remap)
    }

    /// Writes variant `vi`'s discriminant of an enum of type `t` at `base + off`.
    pub(super) fn store_disc(&mut self, base: VReg, off: i32, t: TyId, vi: u32) {
        self.check_provided_opaque_enum(t, "built");
        let l = self.layout(t);
        let adt = match self.kind(t) {
            TyKind::Adt(d, _, _) => match self.u.tcx.adts.get(&d) {
                Some(a) => a,
                None => return,
            },
            _ => return,
        };
        let pos = ((self.b.file as u64) << 32) | self.pos as u64;
        let cur = self.cur;
        emit_store_disc(self.u, &mut self.f, cur, pos, base, off, &l, &adt, vi);
    }

    pub(super) fn vtable_ptr(&mut self, src: TyId, dy: TyId) -> Result<VReg, String> {
        let vt = self.f.vreg(Cls::I);
        match self.u.vtable_shared(src, dy)? {
            Some(addr) => {
                self.u.note_vtable_maker(addr, self.cur_fn);
                if crate::reload::may_hold_code(&self.u.tcx.tys, src, 0) {
                    self.note_made(addr);
                }
                self.emit(Inst::Addr(vt, self.u.data_sym(addr)))
            }
            // a front that goes on to note the body's other values; this lowering is dropped
            None => self.emit(Inst::Iconst(vt, 1)),
        }
        Ok(vt)
    }

    pub(super) fn lower_expr_coerced(&mut self, e: ExprId, target: TyId) -> Val {
        let v = self.lower_expr(e);
        self.apply_coercion(e, v, target)
    }

    pub(super) fn apply_coercion(&mut self, e: ExprId, v: Val, target: TyId) -> Val {
        let src = self.body_ty(e);
        self.apply_coercion_at(e.0, src, v, target)
    }

    /// The coercion typeck recorded under `key` (an expression's id, or a synthetic key such as
    /// `ASSIGN_VALUE_KEY`'s) applied to `v` of type `from`.
    pub(super) fn apply_coercion_at(&mut self, key: u32, from: TyId, v: Val, target: TyId) -> Val {
        match self.b.coerce(key) {
            None | Some(Coerce::MutToConst | Coerce::RefToRaw(_)) => v,
            Some(Coerce::Never) => {
                // a `!` value used as another type (`fn f(x: !) -> T { x }`): control never gets
                // here; the rest is emitted into a dead block with a placeholder of T's shape
                // (the target may be unknown here -- a block tail passes its own type -- so the
                // placeholder is memory, which reads as any shape)
                if self.is_never(from) && self.dead_blk != Some(self.cur) {
                    self.term(Term::Unreachable);
                    self.dead();
                    let a = if self.is_never(target) {
                        let s = self.f.slot(64, 8);
                        let d = self.f.vreg(Cls::I);
                        self.emit(Inst::SlotAddr(d, s));
                        d
                    } else {
                        self.new_slot_for(target)
                    };
                    return Val::M(a, 0);
                }
                v
            }
            Some(Coerce::Unsize) => {
                // [T; N] -> [T] behind a pointer (&, *const/*mut) or a smart pointer (Box, Rc, ..):
                // the thin pointer gets the length N
                let src = from;
                let len = match (self.kind(src), self.kind(target)) {
                    (TyKind::Ref(_, a, _) | TyKind::Ptr(_, a), TyKind::Ref(_, b, _) | TyKind::Ptr(_, b)) => self.unsize_len(a, b),
                    // Box<[T; N]> / Box<S<[T; N]>> -> Box<[T]> / Box<S<[T]>>
                    (TyKind::Adt(..), TyKind::Adt(..)) => self.unsize_len(src, target),
                    _ => 0,
                };
                // a block tail passes its own type as the target: the length is the array's in
                // the source (the only array an unsizing can come from)
                let len = if len == 0 && target == src { self.array_len_in(src, 0) } else { len };
                // the thin pointer gets its length; a smart pointer's other fields stay
                let mut add_len = |me: &mut Self, p: &mut SmallVRegs, i: usize| {
                    if i >= p.len() {
                        return false;
                    }
                    let l = me.iconst(len as i64);
                    p.insert(i + 1, l);
                    true
                };
                match self.coerce_ptr_leaves(v, src, target, &mut add_len) {
                    Some(v) => v,
                    None => {
                        self.err(self.pos, "unsizing `[T; N]` to `[T]` needs a pointer value".to_string());
                        self.unit()
                    }
                }
            }
            Some(Coerce::ToDyn(src, dy)) => {
                let src = self.monomorphize(src);
                let dy = self.monomorphize(dy);
                // thin pointer -> (data, vtable); a smart pointer's other fields stay (a Box's
                // allocator)
                let st = from;
                let vt = match self.vtable_ptr(src, dy) {
                    Ok(vt) => vt,
                    Err(m) => {
                        self.err(self.pos, m);
                        return self.unit();
                    }
                };
                let mut add_vt = |_: &mut Self, p: &mut SmallVRegs, i: usize| {
                    if i >= p.len() {
                        return false;
                    }
                    p.insert(i + 1, vt);
                    true
                };
                match self.coerce_ptr_leaves(v, st, target, &mut add_vt) {
                    Some(v) => v,
                    None => {
                        self.err(self.pos, "unsizing to `dyn` needs a pointer value".to_string());
                        self.unit()
                    }
                }
            }
            Some(Coerce::Upcast(sd, dd)) => {
                let sd = self.monomorphize(sd);
                let dd = self.monomorphize(dd);
                // The same principal trait (`dyn Any + 'static` to `dyn Any`, an auto trait
                // dropped) keeps its vtable (rustc codegen unsized_info): the value is unchanged,
                // whatever holds the pointer (`Ref<'_, dyn Any>` passed on as `Ref<'_, T>`).
                let Some(slot) = self.u.tcx.supertrait_vtable_slot(&self.u.prog, sd, dd) else {
                    if rt_trait_key(self.u, dd) == "-" && rt_trait_key(self.u, sd) != "-" {
                        self.rt_note(rt_share_note(self.u, sd));
                    }
                    return v;
                };
                // (data, vtable of Sub) -> (data, Sub's stored vtable for Super); a smart
                // pointer's other fields stay (a Box's allocator)
                let st = from;
                let mut swap_vt = |me: &mut Self, p: &mut SmallVRegs, i: usize| {
                    if i + 1 >= p.len() {
                        return false;
                    }
                    let vt = me.f.vreg(Cls::I);
                    let pm = me.pmem();
                    me.emit(Inst::Load(pm, vt, p[i + 1], (slot * me.pb() as usize) as i32));
                    p[i + 1] = vt;
                    true
                };
                match self.coerce_ptr_leaves(v, st, target, &mut swap_vt) {
                    Some(v) => v,
                    None => {
                        self.err(self.pos, "internal: trait object upcast of a value without a vtable -- Relax bug, report it".to_string());
                        self.unit()
                    }
                }
            }
            Some(Coerce::DerefRef(n)) => {
                let st = from;
                let (inner, m) = match self.kind(st) {
                    TyKind::Ref(m, i, _) => (i, m),
                    _ => return v,
                };
                let p = self.to_leaves(v, st);
                let mut pl = if self.unsized_ty(inner) { Place::Regs(p) } else { Place::Mem(p[0], 0) };
                let mut pt = inner;
                // the steps call `DerefMut::deref_mut` only when the result is borrowed mutably
                // (rustc convert_place_derefs_to_mutable): `&mut c as &str` calls `Deref::deref`.
                // The adjustment's own final borrow says which: a block tail passes its own type
                // as `target` (`let s: &str = { &mut c };` borrowed `c` mutably). Without a
                // borrow the target's mutability decides, as before.
                let tm = match self.b.reborrow(key) {
                    Some(tm) => tm,
                    None => !matches!(self.kind(target), TyKind::Ref(false, ..)),
                };
                let m = m && tm;
                let saved = self.want_mut;
                self.want_mut = m;
                for k in 0..n {
                    let (a, b) = self.deref_place(key | crate::typeck::DEREF_COERCE_KEY, k, pl, pt);
                    pl = a;
                    pt = b;
                }
                self.want_mut = saved;
                if self.unsized_ty(pt) {
                    match pl {
                        Place::Regs(r) => Val::L(r),
                        _ => self.unit(),
                    }
                } else {
                    let a = self.place_addr(&pl, pt);
                    Val::L(SmallVRegs::single(a))
                }
            }
            Some(Coerce::ReifyFn) => {
                let t = from;
                if let TyKind::FnDef(d, args, _) = self.kind(t) {
                    // `<T as Trait>::method` as a value: the impl's method (or the default body)
                    let r = self.fn_item_addr(d, self.u.tcx.tys.list(args).to_vec());
                    return Val::L(SmallVRegs::single(r));
                }
                v
            }
            Some(Coerce::UnsafeFn) => v,
            Some(Coerce::ClosureFn) => {
                // rustc_codegen_ssa/src/mir/rvalue.rs:536-550.
                let instance = Instance::resolve_closure(&self.u.tcx, &self.u.prog, from, relax_types::upvar::ClosureKind::FnOnce);
                let id = self.u.instance_fn_id_for(instance, from);
                let r = self.f.vreg(Cls::I);
                self.emit(Inst::FnAddr(r, id));
                Val::L(SmallVRegs::single(r))
            }
        }
    }

    pub(super) fn closure_fn(&mut self, e: ExprId) -> u32 {
        // the closure expression may be wrapped in parens
        let mut ce = e;
        loop {
            match &self.ast().expr(ce).kind() {
                ExprKind::Paren(x) => ce = *x,
                _ => break,
            }
        }
        let t = self.body_ty(ce);
        self.closure_fn_of(t)
    }

    /// During a verification lowering, the body under test and its closures
    /// belong to the same physical owner. Do not allocate a nominal parent.
    pub(super) fn shadow_closure(&self, t: TyId) -> Option<u32> {
        let parent = self.shape_shadow.as_ref()?.owner;
        let TyKind::Closure(file, ce, args) = self.kind(t) else { return None };
        let TyKind::FnDef(d, a, _) = self.kind(args.parent_args) else { return None };
        if file != self.b.file || d != self.b.def || self.u.tcx.tys.list(a) != &self.b.args[..] { return None; }
        Some(self.u.fn_id(FnKey::Closure(file, ce, parent)))
    }

    /// The function of a closure type (lowered from its owner's body).
    pub(super) fn closure_fn_of(&mut self, t: TyId) -> u32 {
        let (file, ce, owner) = match self.kind(t) {
            TyKind::Closure(file, ce, crate::types::ClosureArgs { parent_args: owner, .. }) => (file, ce, owner),
            _ => return 0,
        };
        if let Some(id) = self.shadow_closure(t) {
            self.new_closures.push((ce, id));
            return id;
        }
        let parent = match self.kind(owner) {
            TyKind::FnDef(d, args, _) => self.u.fn_id(FnKey::Inst(d, self.u.tcx.tys.list(args).to_vec())),
            _ => self.cur_fn,
        };
        let id = self.u.fn_id(FnKey::Closure(file, ce, parent));
        if self.b.file == file && parent == self.u.fn_id(FnKey::Inst(self.b.def, self.b.args.to_vec())) {
            self.new_closures.push((ce, id));
        }
        id
    }

    pub fn lower_expr(&mut self, e: ExprId) -> Val {
        let _why = crate::why::enabled().then(|| crate::why::enter(self.u.prog.why_expr(
            self.b.file, self.ast().expr(e).lo, self.b.def, "lower-expression")));
        let ast = self.ast();
        let ex = ast.expr(e);
        let save_pos = self.pos;
        self.pos = ex.lo;
        let t = self.body_ty(e);
        let v = self.lower_expr_inner(e, t);
        self.pos = save_pos;
        v
    }

    pub(super) fn unit(&self) -> Val {
        Val::L(SmallVRegs::default())
    }

    pub(super) fn lower_expr_inner(&mut self, e: ExprId, t: TyId) -> Val {
        let ast = self.ast();
        let ex = ast.expr(e);
        // Two-word integer operations need both halves of every operand, an operand that is a
        // reference to one too (`&a + &b` on i128: built in, with both operands loaded). An
        // overloaded operator is the trait call whatever its operands' width (`w += 5u128` on a
        // Wrapping<u128>, `x * 3i128` with `impl Mul<i128> for X`).
        let wide = !self.b.binops.contains_key(&e.0) && match &ex.kind() {
            ExprKind::Binary(_, a, b) | ExprKind::AssignOp(_, a, b) => self.is_wide(self.prim_peeled(self.body_ty(*a))) || self.is_wide(self.prim_peeled(self.body_ty(*b))),
            ExprKind::Unary(UnOp::Neg | UnOp::Not, x) | ExprKind::Cast(x, _) => self.is_wide(self.body_ty(*x)) || self.is_wide(t),
            _ => false,
        };
        // An operator the checker resolved to its trait's method is the built-in operation only
        // between integers, which may be behind references (`T + T`, `&T + &T` at u128). With a
        // struct for an operand (`W(a) + b`, `u128 == W(a)`, `-small` giving an i128) it is the
        // call below, not the two-word arithmetic, which read the struct's words as an integer's
        // halves.
        let wide = wide
            && !(self.b.binops.contains_key(&e.0)
                && match &ex.kind() {
                    ExprKind::Binary(_, a, b) | ExprKind::AssignOp(_, a, b) => {
                        !(self.is_prim_int(self.prim_peeled(self.body_ty(*a))) && self.is_prim_int(self.prim_peeled(self.body_ty(*b))))
                    }
                    ExprKind::Unary(_, x) => !self.is_prim_int(self.prim_peeled(self.body_ty(*x))),
                    _ => false,
                });
        if wide {
            return self.lower_wide(e, t);
        }
        match &ex.kind() {
            ExprKind::Lit(k) => self.lower_lit(e, *k, t),
            ExprKind::Paren(x) => self.lower_expr(*x),
            ExprKind::Path(_) => match self.b.res.get(&e.0).copied() {
                Some(Res::Local(li)) => {
                    let pl = self.local_place(li);
                    let lt = self.monomorphize(self.b.locals[li as usize].ty);
                    let v = self.read_place(&pl, lt);
                    self.moved_local(li);
                    v
                }
                Some(Res::Def(d)) => self.lower_def_value(e, d, t),
                // a const generic param's value in this instance
                Some(Res::ConstParam(i)) => match self.const_param_value(i) {
                    Some((v, _)) => v,
                    None => {
                        self.err(self.pos, "internal: const generic param without a value in this instance".to_string());
                        self.dummy_val(t)
                    }
                },
                _ => self.unit(),
            },
            ExprKind::Unary(UnOp::Not | UnOp::Neg, x) if self.b.binops.contains_key(&e.0) => {
                // operator trait call: Not::not(x) / Neg::neg(x)
                let m = self.mono_method(self.b.binops[&e.0]);
                let xt = self.body_ty(*x);
                let v = self.lower_expr(*x);
                let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), m.def, &m.args);

                self.emit_instance(instance, vec![(v, xt)], t)
            }
            ExprKind::Unary(op, x) => {
                let xt = self.body_ty(*x);
                match op {
                    // `*x` on a Deref type is `*Deref::deref(&x)` (Reference expressions/
                    // operator-expr.md dereference operator): read through the place
                    // moving out of `*tmp` of a temporary Box (`*opt.take()?`, `*make_box()`): rustc's
                    // drop elaboration leaves only box_free for the temporary (its contents were moved),
                    // so the box is taken by value, its contents read and the allocation freed here;
                    // a temporary's full drop would drop the moved contents a second time
                    UnOp::Deref if self.temp_box_deref(*x) =>
                    {
                        let inner = self.box_inner(xt).unwrap();
                        let b = self.lower_expr(*x);
                        let b = self.box_free_args(b, xt);
                        let Some(&ptr) = b.first() else { return self.unit() };
                        let v = self.read_place(&Place::Mem(ptr, 0), inner);
                        if let Some(free) = self.u.core_path(&["boxed", "box_free_after_move"]) {
                            let id = self.u.fn_id(FnKey::Inst(free, self.box_args(xt)));
                            self.nounwind += 1;
                            self.emit(Inst::Call(Callee::Fn(id), b, Vec::new()));
                            self.nounwind -= 1;
                        }
                        v
                    }
                    UnOp::Deref if self.b.ov_deref(e.0, 0).is_some() || self.box_inner(xt).is_some() => {
                        let (pl, pt) = self.lower_place(e);
                        let v = self.read_place(&pl, pt);
                        // moving out of `*b` (a Box local): the box is freed without dropping
                        // its contents again (rustc drop elaboration of the moved path)
                        if self.needs_drop_glue(pt) {
                            if self.scrut_read != Some(e) {
                                if let Some(msg) = self.illegal_move(e) {
                                    self.err(self.pos, msg);
                                }
                            }
                            if let Some((li, path)) = self.field_move_path(e) {
                                self.moved_field(li, &path);
                            }
                        }
                        v
                    }
                    UnOp::Deref => {
                        // a move out of `*r` of a reference or raw pointer (E0507)
                        if self.needs_drop_glue(t) && self.scrut_read != Some(e) {
                            if let Some(msg) = self.illegal_move(e) {
                                self.err(self.pos, msg);
                            }
                        }
                        let p = self.lower_expr(*x);
                        let p = self.to_leaves(p, xt);
                        self.read_place(&Place::Mem(p[0], 0), t)
                    }
                    UnOp::Neg => {
                        let v = self.lower_expr(*x);
                        let (v, xt) = self.deref_prim_operand(v, xt, t);
                        let v = self.to_leaves(v, xt);
                        match self.kind(t) {
                            TyKind::Float(_) => {
                                let f64_ = self.is_f64(t);
                                let d = self.f.vreg(if f64_ { Cls::F64 } else { Cls::F32 });
                                self.emit(Inst::FUnary(FUn::Neg, f64_, d, v[0]));
                                Val::L(SmallVRegs::single(d))
                            }
                            _ => {
                                let it = self.int_ty(t);
                                let d = self.f.vreg(Cls::I);
                                if self.overflow_checks && it.signed && !self.negated_literal(*x) {
                                    let min = self.iconst(extend_const(1i64 << (it.bits - 1), it));
                                    let overflow = self.icmp(Cond::Eq, false, v[0], min);
                                    self.overflow_assert(overflow, "attempt to negate with overflow");
                                }
                                self.emit(Inst::INeg(it, d, v[0]));
                                Val::L(SmallVRegs::single(d))
                            }
                        }
                    }
                    UnOp::Not => {
                        let v = self.lower_expr(*x);
                        let (v, xt) = self.deref_prim_operand(v, xt, t);
                        let v = self.to_leaves(v, xt);
                        let d = self.f.vreg(Cls::I);
                        if matches!(self.kind_ref(t), TyKind::Bool) {
                            // `!b` as `b == 0` (same value for a bool): a branch on it folds into
                            // the compare-and-branch (test + jz), where `b ^ 1` kept a movzx + xor +
                            // test + jnz per test (a filter closure's `!e.flag` in a hot loop)
                            self.emit(Inst::ICmpI(Cond::Eq, false, d, v[0], 0));
                        } else {
                            let it = self.int_ty(t);
                            self.emit(Inst::INot(it, d, v[0]));
                        }
                        Val::L(SmallVRegs::single(d))
                    }
                }
            }
            ExprKind::Binary(op, a, b) => {
                if let Some(m) = self.b.binops.get(&e.0).map(|&m| self.mono_method(m)) {
                    // operator trait call: Op::op(a, b); comparisons take both by reference
                    let at = self.body_ty(*a);
                    let bt = self.body_ty(*b);
                    if m.autoref == 1 {
                        return self.lower_cmp_call(*a, *b, m.def, &m.args, t);
                    }
                    let av = self.lower_expr(*a);
                    // the right operand coerced to the impl's Rhs (`s + &string`)
                    let bt = m.args.get(1).copied().unwrap_or(bt);
                    let bv = self.lower_expr_coerced(*b, bt);
                    let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), m.def, &m.args);

                    return self.emit_instance(instance, vec![(av, at), (bv, bt)], t);
                }
                self.lower_binary(*op, *a, *b, t)
            }
            ExprKind::Assign(a, b) => {
                if is_assignee_pattern(self.ast(), *a) {
                    // destructuring assignment (rustc desugars `(a, b) = e` to
                    // `{ let (x, y) = e; a = x; b = y; }`): the value first, then each part is
                    // assigned left to right. A place `e` is matched in place, as the `let`
                    // initializer is: parts matched by `_` / `..` or not mentioned neither move
                    // nor drop, a leaf assignee moves its part out (tracked per field through
                    // the root local's drop flags). Only a temporary drops its unmatched parts.
                    if self.is_place_expr(*b) && self.b.coerce(b.0).is_none() {
                        self.pos = self.ast().expr(*b).lo;
                        let (pl, bt) = self.lower_place(*b);
                        let root = self.field_move_path(*b);
                        self.assign_parts(*a, &pl, bt, Some(root));
                        return self.unit();
                    }
                    let bt = self.body_ty(*b);
                    let v = self.lower_expr(*b);
                    let pl = self.val_to_place(v);
                    self.assign_parts(*a, &pl, bt, None);
                    return self.unit();
                }
                let at = self.body_ty(*a);
                let v = self.lower_expr_coerced(*b, at);
                self.assign_to(*a, v);
                self.unit()
            }
            ExprKind::AssignOp(_, a, b) if self.b.binops.contains_key(&e.0) => {
                // `a op= b` through <A as OpAssign<B>>::op_assign(&mut a, b)
                let m = self.mono_method(self.b.binops[&e.0]);
                self.want_mut = true;
                let (pl, pt) = self.lower_place(*a);
                self.want_mut = false;
                // `&mut self`: the fat pointer when the place is unsized
                let selfv = self.ref_to_place(&pl, pt);
                let bt = self.body_ty(*b);
                let bt = m.args.get(1).copied().unwrap_or(bt);
                let bv = self.lower_expr_coerced(*b, bt);
                let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), m.def, &m.args);

                let rt = self.u.tcx.tys.intern(TyKind::Ref(true, pt, crate::types::RegionId::ERASED));
                self.emit_instance(instance, vec![(Val::L(selfv), rt), (bv, bt)], t);
                self.unit()
            }
            ExprKind::AssignOp(op, a, b) => {
                // primitive `place op= v`: v first, then the place (rustc: right-to-left for
                // built-in compound assignment; the overloaded form above is left-to-right).
                let bt = self.body_ty(*b);
                let rv = self.lower_expr(*b);
                let (rv, bt) = self.prim_leaves(rv, bt);
                self.want_mut = true;
                let (pl, pt) = self.lower_place(*a);
                self.want_mut = false;
                let cur = self.read_place(&pl, pt);
                let cur = self.to_leaves(cur, pt);
                if !self.scalar_operands(*op, pt, pt, bt, *a, false) {
                    return self.unit();
                }
                let r = self.arith(*op, pt, cur[0], rv[0], bt);
                self.write_place(&pl, pt, Val::L(SmallVRegs::single(r)));
                self.watch_write(*a, &pl, pt);
                self.unit()
            }
            ExprKind::Cast(x, _) => {
                let xt = self.body_ty(*x);
                if let Some(Coerce::ToDyn(..) | Coerce::Upcast(..) | Coerce::Unsize | Coerce::DerefRef(_) | Coerce::ReifyFn | Coerce::ClosureFn | Coerce::UnsafeFn | Coerce::RefToRaw(_)) = self.b.coerce(x.0) {
                    return self.lower_expr_coerced(*x, t);
                }
                if matches!(self.kind_ref(t), TyKind::Adt(..) | TyKind::Tuple(_) | TyKind::Array(..)) {
                    // a coercion cast without a representation change (`Some(4) as Option<u32>`)
                    return self.lower_expr(*x);
                }
                if let Some(discr) = self.variant_path_discr(*x).filter(|_| matches!(self.kind_ref(t), TyKind::Int(_))) {
                    return self.variant_discr_cast(discr, t);
                }
                let v = self.lower_expr(*x);
                self.cast(v, xt, t)
            }
            ExprKind::Block(b, label) => {
                if label.is_some() {
                    let brk = self.f.block();
                    let res = self.result_place(t);
                    let l = label.map(|x| self.lifetime_sym(x));
                    self.loops.push(LoopCx { label: l, brk, cont: brk, result: Some((res.clone(), t)), scope_depth: self.scope_marks.len(), temps_depth: self.stmt_temps.len() });
                    let v = self.lower_block(*b);
                    self.loops.pop();
                    if !self.is_never(t) && self.dead_blk != Some(self.cur) {
                        self.write_place(&res, t, v);
                    }
                    self.goto(brk);
                    self.switch(brk);
                    return self.read_place(&res, t);
                }
                self.lower_block(*b)
            }
            ExprKind::Unsafe(b) => self.lower_block(*b),
            ExprKind::TryBlock(b) => self.lower_try_block(e, *b, t),
            ExprKind::ConstBlock(b) => {
                // an integer SIMD vector (simd_shuffle's index, `const { .. }` in core::simd's
                // swizzles): evaluated here, its lanes known to the SIMD intrinsics
                if let Some(v) = self.simd_const_block(*b, t) {
                    return v;
                }
                // offset_of!: the offset in the layout the JIT runs, never a projection run on
                // uninitialized memory (ctfe.rs Ctx::offset_of)
                if matches!(self.kind(t), TyKind::Int(Prim::Usize)) && crate::ctfe::in_offset_of(&self.u.prog, self.b.file, self.u.prog.files[self.b.file as usize].ast.block(*b).lo) {
                    if let Some(Ok(v)) = self.u.const_block_shared(self.b, *b, t, self.cur_fn).map(|v| <[u8; 8]>::try_from(&v[..])) {
                        return Val::L(SmallVRegs::single(self.iconst(i64::from_le_bytes(v))));
                    }
                }
                let previous = self.overflow_checks;
                let previous_const = self.const_init;
                self.overflow_checks = true;
                self.const_init = true;
                let value = self.lower_block(*b);
                self.const_init = previous_const;
                self.overflow_checks = previous;
                value
            },
            ExprKind::If(c, then, els) => self.lower_if(e, *c, *then, els.get(), t),
            ExprKind::Let(p, x) => {
                // only reached as a bare condition (`if let` handles its own); evaluate as a test
                let xt = self.body_ty(*x);
                let v = self.lower_expr(*x);
                let place = self.val_to_place(v);
                let res = self.f.vreg(Cls::I);
                let fail = self.f.block();
                let join = self.f.block();
                self.test_pat(*p, &place, xt, fail);
                self.bind_pat_place(*p, &place, xt);
                self.emit(Inst::Iconst(res, 1));
                self.goto(join);
                self.switch(fail);
                self.emit(Inst::Iconst(res, 0));
                self.goto(join);
                self.switch(join);
                Val::L(SmallVRegs::single(res))
            }
            ExprKind::Match(x, arms) => self.lower_match(*x, ast.list(*arms), t),
            ExprKind::While(row) => {
                let crate::ast::WhileRow { cond: c, body: b, label } = ast.row(*row);
                // `while let p = e { body }` is `loop { match e { p => body, _ => break } }`
                // (rustc desugaring): the bindings and the scrutinee temporary live for one
                // iteration and are dropped at its end, on `continue`/`break`, and when the
                // pattern fails
                let head = self.f.block();
                let body = self.f.block();
                let fail = self.f.block();
                let exit = self.f.block();
                self.goto(head);
                self.switch(head);
                let outer = self.scope_marks.len();
                self.push_scope();
                let mark = self.stmt_temps.len();
                let l = label.map(|x| self.lifetime_sym(x));
                self.loops.push(LoopCx { label: l, brk: exit, cont: head, result: None, scope_depth: outer, temps_depth: mark });
                self.lower_cond(*c, body, fail);
                let ts = self.stmt_temps.split_off(mark);
                if !self.scope_marks.is_empty() {
                    let d = self.scope_marks.len() - 1;
                    for x in ts {
                        self.push_scope_temp(d, x);
                    }
                }
                self.switch(body);
                self.lower_block_tscope(*b);
                self.loops.pop();
                self.drop_scopes_from(outer);
                self.back_edge(head);
                self.switch(fail);
                self.drop_scopes_from(outer);
                self.goto(exit);
                self.truncate_scopes(outer);
                self.switch(exit);
                self.unit()
            }
            ExprKind::Loop(b, label) => {
                let head = self.f.block();
                let exit = self.f.block();
                let res = self.result_place(t);
                self.goto(head);
                self.switch(head);

                let l = label.map(|x| self.lifetime_sym(x));
                self.loops.push(LoopCx { label: l, brk: exit, cont: head, result: Some((res.clone(), t)), scope_depth: self.scope_marks.len(), temps_depth: self.stmt_temps.len() });
                self.lower_block_tscope(*b);
                self.loops.pop();
                self.back_edge(head);
                self.switch(exit);
                if self.is_never(t) {
                    self.term(Term::Unreachable);
                    self.dead();
                    return self.unit();
                }
                self.read_place(&res, t)
            }
            ExprKind::For(row) => {
                let crate::ast::ForRow { pat: p, iter: it, body: b, label } = ast.row(*row);
                self.lower_for(*p, *it, *b, label.get());
                self.unit()
            }
            ExprKind::Break(label, x) => {
                let l = label.map(|y| self.lifetime_sym(y));
                let idx = self.loop_index(l);
                if let Some(i) = idx {
                    if let Some(v) = &x.get() {
                        let val = self.lower_expr(*v);
                        if let Some((pl, pt)) = self.loops[i].result.clone() {
                            self.write_place(&pl, pt, val);
                        }
                    }
                    let depth = self.loops[i].scope_depth;
                    let td = self.loops[i].temps_depth;
                    self.exit_scopes(depth, td);
                    let brk = self.loops[i].brk;
                    self.goto(brk);
                }
                self.dead();
                self.unit()
            }
            ExprKind::Continue(label) => {
                let l = label.map(|y| self.lifetime_sym(y));
                if let Some(i) = self.loop_index(l) {
                    let depth = self.loops[i].scope_depth;
                    let td = self.loops[i].temps_depth;
                    self.exit_scopes(depth, td);
                    let c = self.loops[i].cont;
                    self.back_edge(c);
                }
                self.dead();
                self.unit()
            }
            ExprKind::Try(x) => self.lower_try(e, *x, t),
            ExprKind::Return(x) => {
                let rt = self.ret_ty;
                let v = match &x.get() {
                    Some(v) => self.lower_expr_coerced(*v, rt),
                    None => self.unit(),
                };
                // leaving the function leaves every enclosing statement: their temporaries
                // (an if-let / match scrutinee's `cell.borrow()`) are dropped too (Reference
                // destructors.md: scopes are exited innermost first)
                self.return_from_body(v, rt);
                self.dead();
                self.unit()
            }
            ExprKind::Tuple(v) => {
                let tys = match self.kind(t) {
                    TyKind::Tuple(x) => self.u.tcx.tys.list(x).to_vec(),
                    _ => Vec::new(),
                };
                let mut vals = Vec::new();
                let mut guards = Vec::new();
                for (i, x) in ast.list(*v).iter().enumerate() {
                    let ft = tys.get(i).copied().unwrap_or(self.u.tcx.tys.error);
                    let val = self.lower_expr_coerced(*x, ft);
                    let val = self.guard_operand(&ast.list(*v)[i + 1..], val, ft, &mut guards);
                    vals.push((val, ft));
                }
                let r = self.build_record(t, 0, vals);
                self.unguard(&guards);
                r
            }
            ExprKind::Array(v) => {
                let et = match self.kind(t) {
                    TyKind::Array(e, _) => e,
                    _ => self.u.tcx.tys.error,
                };
                let el = self.layout(et);
                let stride = crate::layout::round_up(el.size, el.align);
                let a = self.new_slot_for(t);
                let mut guards = Vec::new();
                for (i, x) in ast.list(*v).iter().enumerate() {
                    let val = self.lower_expr_coerced(*x, et);
                    self.store_val(a, (i as u32 * stride) as i32, et, val);
                    // a stored element drops if a later one exits early
                    if self.needs_drop_glue(et) && ast.list(*v)[i + 1..].iter().any(|y| self.may_exit_or_unwind(*y)) {
                        let ea = self.addr_add(a, (i as u32 * stride) as i32);
                        let f = self.f.vreg(Cls::I);
                        self.entry_inits.push(Inst::Iconst(f, 0));
                        self.emit(Inst::Iconst(f, 1));
                        self.stmt_temps.push((ea, et, Some(f)));
                        guards.push(f);
                    }
                }
                self.unguard(&guards);
                Val::M(a, 0)
            }
            ExprKind::Repeat(x, _) => {
                let (et, n) = match self.kind(t) {
                    TyKind::Array(e, n) => (e, n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length")),
                    _ => (self.u.tcx.tys.error, 0),
                };
                let el = self.layout(et);
                let stride = crate::layout::round_up(el.size, el.align);
                // a single scalar filling the whole element: memset candidate
                let fill_mem = el.leaves.as_ref().and_then(|l| (l.len() == 1 && l[0].off == 0 && stride == el.size).then(|| l[0].mem));
                let a = self.new_slot_for(t);
                // the operand coerced to the element type (`[&[]; 4]` as `[&[i16]; 4]`)
                let val = self.lower_expr_coerced(*x, et);
                let is_const = matches!(self.b.res.get(&strip_paren(self.ast(), *x).0), Some(Res::Def(d)) if matches!(self.u.prog.def(*d).kind, DefKind::Const | DefKind::AssocConst));
                if n == 0 && !is_const {
                    // `[v; 0]` evaluates v and drops it right away (rustc: the operand is moved
                    // into zero elements); a const operand creates no value
                    self.drop_val(val.clone(), et);
                }
                if stride == 0 {
                    // zero-sized elements: every copy is the same no-op store (`[(); usize::MAX]`)
                    if n > 0 {
                        self.store_val(a, 0, et, val);
                    }
                } else if n <= 16 {
                    for i in 0..n {
                        self.store_val(a, (i as u32 * stride) as i32, et, val.clone());
                    }
                } else if let Some(byte) = fill_mem.and_then(|m| self.repeat_fill_byte(&val, m)) {
                    if let Some(total) = n.checked_mul(stride as u64).filter(|&t| t <= INLINE_MEMSET_MAX_BYTES) {
                        let w64 = if let Some(b) = self.const_fill_byte(byte) {
                            self.iconst(u64::from_ne_bytes([b; 8]) as i64)
                        } else {
                            // Keep just the low byte, including for a sign-extended i8.
                            let b8 = self.f.vreg(Cls::I);
                            self.emit(Inst::IBinI(IOp::And, U64, b8, byte, 0xff));
                            let word = self.f.vreg(Cls::I);
                            self.emit(Inst::IBinI(IOp::Mul, U64, word, b8, 0x0101_0101_0101_0101));
                            word
                        };
                        let mut off = 0u64;
                        for width in [8, 4, 2, 1] {
                            while off + u64::from(width) <= total {
                                self.emit(Inst::Store(Mem::Int(width, false), a, off as i32, w64));
                                off += u64::from(width);
                            }
                        }
                    } else {
                        let len = self.iconst((n * stride as u64) as i64);
                        let rt = self.u.rs.memset;
                        self.emit(Inst::Call(Callee::Host(rt), vec![a, byte, len], Vec::new()));
                    }
                } else {
                    // loop: i in 0..n
                    let i = self.f.vreg(Cls::I);
                    self.emit(Inst::Iconst(i, 0));
                    let nn = self.iconst(n as i64);
                    let st = self.iconst(stride as i64);
                    let head = self.f.block();
                    let body = self.f.block();
                    let exit = self.f.block();
                    self.goto(head);
                    self.switch(head);
                    let c = self.f.vreg(Cls::I);
                    self.emit(Inst::ICmp(Cond::Lt, false, c, i, nn));
                    self.term(Term::Branch(c, body, exit));
                    self.switch(body);
                    let off = self.f.vreg(Cls::I);
                    self.emit(Inst::IBin(IOp::Mul, U64, off, i, st));
                    let addr = self.f.vreg(Cls::I);
                    self.emit(Inst::IBin(IOp::Add, U64, addr, a, off));
                    self.store_val(addr, 0, et, val);
                    let one = self.iconst(1);
                    self.emit(Inst::IBin(IOp::Add, U64, i, i, one));
                    self.goto(head);
                    self.switch(exit);
                }
                Val::M(a, 0)
            }
            ExprKind::Field(..) | ExprKind::TupleField(..) | ExprKind::Index(..) => {
                if let ExprKind::Index(a, i) = &ex.kind() {
                    if self.is_range_index(e, *i) {
                        return self.lower_slice_range(e, *a, *i, t);
                    }
                }
                // moving a field out of a temporary (`make().a`, `(*tmp_box).a`): the temporary
                // is owned by the statement; the rest of it drops at the statement's end
                // (rustc: a move path for the field, the temporary's drop elaborated around it;
                // `three().1.0` is one temporary, `three()`, and one move path in it)
                if self.needs_drop_glue(t) {
                    // out of a borrowed place, an index or a Drop type: refused (E0507/8/9)
                    // (a `let` initializer matched against a pattern is checked at the `let`)
                    if self.scrut_read != Some(e) {
                        if let Some(msg) = self.illegal_move(e) {
                            self.err(self.pos, msg);
                        }
                    }
                    if let Some((root, path)) = self.rvalue_proj(e) {
                        let (a, rt, f, fp, ft) = self.lower_rvalue_proj(root, &path);
                        let v = self.read_place(&fp, ft);
                        self.moved_temp_part(f, &path);
                        self.stmt_temps.push((a, rt, Some(f)));
                        return v;
                    }
                }
                let mark = self.stmt_temps.len();
                let (pl, pt) = self.lower_place(e);
                let v = self.read_place(&pl, pt);
                // moving a field out of a local: only the rest of the local is dropped
                if self.needs_drop_glue(pt) {
                    match self.field_move_path(e) {
                        Some((li, path)) => self.moved_field(li, &path),
                        // out of a temporary (`make().field`): it is not dropped again
                        None => self.stmt_temps.truncate(mark),
                    }
                }
                v
            }
            ExprKind::AddrOf(raw, m, x) => {
                // `&[T; N]` from an array literal, `&local`, `&expr`
                // constant promotion (Reference destructors.md constant promotion, rustc
                // promote_consts): `&<constant rvalue>` borrows a static; places (`&mut local`
                // in a const initializer) and mutable borrows are not promoted
                // (in a const/static initializer every borrowed rvalue lives in static memory:
                // its temporaries have the initializer's 'static scope)
                if !self.is_place_expr(*x) && (self.const_init || (!*m && self.promotable(*x))) {
                    if let Some(p) = self.promote_rvalue(*x, !*m) {
                        return Val::L(SmallVRegs::single(p));
                    }
                }
                let saved = self.want_mut;
                self.want_mut = *m;
                let (pl, pt) = self.lower_place_scoped(*x, self.const_init);
                self.want_mut = saved;
                if self.unsized_ty(pt) {
                    // reborrow of an unsized place: the fat pointer itself
                    if let Place::Regs(r) = pl {
                        return Val::L(r);
                    }
                }
                let a = if *raw { self.place_addr(&pl, pt) } else { self.ref_place_addr(&pl, pt) };
                Val::L(SmallVRegs::single(a))
            }
            ExprKind::Call(f, args) => self.lower_call(e, *f, ast.list(*args), t),
            ExprKind::MethodCall(recv, row) => self.lower_method(e, *recv, ast.list(ast.row(*row).args), t),
            ExprKind::Struct(row) => {
                let row = ast.row(*row);
                self.lower_struct_lit(e, ast.list(row.fields()), row.base.get(), row.rest(), t)
            }
            ExprKind::Range(a, b, _) => {
                // Range { start, end } as a plain struct value; each bound is a coercion site
                // (`&a..&b` for a `Range<&[u8]>`)
                let mut vals = Vec::new();
                let tys = self.range_field_tys(t);
                if let Some(a) = &a.get() {
                    vals.push((self.lower_expr_coerced(*a, tys[0]), tys[0]));
                }
                if let Some(b) = &b.get() {
                    let ft = if tys.len() > 1 { tys[1] } else { tys[0] };
                    vals.push((self.lower_expr_coerced(*b, ft), ft));
                }
                // RangeInclusive has an extra `exhausted: bool` field
                if let TyKind::Adt(d, _, _) = self.kind(t) {
                    let nf = self.u.tcx.adts.get(&d).map_or(0, |a| a.variants[0].fields.len());
                    while vals.len() < nf {
                        let z = self.iconst(0);
                        vals.push((Val::L(SmallVRegs::single(z)), self.u.tcx.tys.bool_));
                    }
                }
                self.build_record(t, 0, vals)
            }
            ExprKind::Closure(row) => {
                // the closure value is its captured state; its code is a function of its own
                let is_move = ast.row(*row).is_move;
                self.closure_fn(e);
                let caps = self.storage_for_closure(e.0).roots.clone();
                if caps.is_empty() {
                    return self.unit();
                }
                let up = match self.kind(t) {
                    TyKind::Closure(..) => t,
                    _ => return self.unit(),
                };
                let mut vals = Vec::new();
                let _ = is_move;
                for (i, li) in caps.into_iter().enumerate() {
                    let lt = self.monomorphize(self.b.locals[li as usize].ty);
                    let pl = self.local_place(li);
                    // by value (a `move` closure, or the body consumes it): moved into the
                    // closure, the enclosing fn no longer drops it (rustc upvar.rs ByValue)
                    if self.capture_by_value(e.0, i, li) {
                        let v = self.read_place(&pl, lt);
                        // a precise capture takes only the fields the body uses: those are
                        // moved out, the rest stays this body's (and drops here)
                        match self.capture_paths(e.0, i, li) {
                            Some(fs) => {
                                for path in fs {
                                    let path: Vec<_> = path.into_iter().map(|fi| (0, fi)).collect();
                                    self.moved_field(li, &path);
                                }
                            }
                            None => self.moved_local(li),
                        }
                        vals.push((v, lt));
                    } else {
                        let a = self.place_addr(&pl, lt);
                        let pt = self.u.tcx.tys.intern(TyKind::Ptr(true, lt));
                        vals.push((Val::L(SmallVRegs::single(a)), pt));
                    }
                }
                // FnOnce closures: every capture starts owned (drop flags = 1), and the state
                // lives in memory (the closure type has no register leaves)
                if self.storage_for_closure(e.0).drop_flags {
                    let u8_ = self.u.tcx.tys.prim(Prim::U8);
                    let n = vals.len();
                    for _ in 0..n {
                        let one = self.iconst(1);
                        vals.push((Val::L(SmallVRegs::single(one)), u8_));
                    }
                    let v = self.build_record(up, 0, vals);
                    let slot = self.new_slot_for(t);
                    self.store_val_with_layout(slot, 0, &self.u.closure_storage_layout(up), v);
                    return Val::M(slot, 0);
                }
                self.build_record(up, 0, vals)
            }
            ExprKind::Async(..) => {
                // the coroutine's code is its poll function (a closure fn of its own)
                self.closure_fn(e);
                self.build_coroutine(e.0, t)
            }
            ExprKind::Await(x) => self.lower_await(e, *x, t),
            ExprKind::Mac(m) => self.lower_mac(e, ast.row(*m), t),
            _ => {
                self.err(ex.lo, "unsupported expression in lowering".to_string());
                self.unit()
            }
        }
    }

    pub(super) fn range_field_tys(&mut self, t: TyId) -> Vec<TyId> {
        if let TyKind::Adt(d, args, _) = self.kind(t) {
            if let Some(a) = self.u.tcx.adts.get(&d) {
                let mut v = Vec::new();
                for i in 0..a.variants[0].fields.len() {
                    v.push(self.u.tcx.field_ty(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d, 0, i as u32, self.u.tcx.tys.list(args)));
                }
                return v;
            }
        }
        vec![self.u.tcx.tys.error]
    }

    pub(super) fn is_never(&self, t: TyId) -> bool {
        matches!(self.u.tcx.tys.kind(t), TyKind::Never)
    }

    pub(super) fn lifetime_sym(&self, id: Ident) -> (u32, u32) {
        let t = self.ident_text(id);
        let t = t.trim_start_matches('\'');
        (self.u.prog.syms.get(t).unwrap_or(u32::MAX - 1), id.lo)
    }

    pub(super) fn loop_index(&self, label: Option<(u32, u32)>) -> Option<usize> {
        let mut i = self.loops.len();
        while i > 0 {
            i -= 1;
            match label {
                None => {
                    // unlabeled break/continue skip labeled blocks (they have cont == brk)
                    if self.loops[i].cont != self.loops[i].brk || self.loops[i].label.is_none() {
                        return Some(i);
                    }
                }
                Some(l) => {
                    if let Some(d) = self.loops[i].label {
                        if d.0 == l.0 && self.u.prog.files[self.b.file as usize].hyg_visible(d.1, l.1) {
                            return Some(i);
                        }
                    }
                }
            }
        }
        None
    }

    pub(super) fn result_place(&mut self, t: TyId) -> Place {
        let l = self.layout(t);
        match &l.leaves {
            Some(leaves) => Place::Regs(self.fresh_leaves(&leaves)),
            None => {
                let a = self.new_slot_for(t);
                Place::Mem(a, 0)
            }
        }
    }

    /// Builds a struct/tuple value from field values (registers when it fits).
    pub(super) fn build_record(&mut self, t: TyId, vi: u32, vals: Vec<(Val, TyId)>) -> Val {
        let storage = matches!(self.kind(t), TyKind::Closure(..));
        let (l, partial) = if storage {
            self.u.closure_storage_layout_served(t)
        } else {
            (self.layout(t).clone(), self.partial_tys.get(&t).cloned().unwrap_or_default())
        };
        match l.leaves {
            Some(_) => {
                let mut out = SmallVRegs::default();
                for (v, ft) in vals {
                    let r = self.to_leaves(v, ft);
                    out.extend(r.iter().copied());
                }
                Val::L(out)
            }
            None => {
                let a = if storage {
                    let slot = self.f.slot(l.size, l.align);
                    if !partial.is_empty() {
                        self.partial_slots.insert(slot, partial);
                    }
                    let address = self.f.vreg(Cls::I);
                    self.emit(Inst::SlotAddr(address, slot));
                    self.track_storage(slot, address, t);
                    address
                } else {
                    self.new_slot_for(t)
                };
                let place = Place::Mem(a, 0);
                for (i, (v, _)) in vals.into_iter().enumerate() {
                    let (fp, ft) = self.project(&place, t, vi, i as u32);
                    self.write_place(&fp, ft, v);
                }
                Val::M(a, 0)
            }
        }
    }

    /// Enum (or struct) value of variant `vi` with field values.
    pub(super) fn build_enum(&mut self, t: TyId, vi: u32, vals: Vec<(Val, TyId)>) -> Val {
        let adt = match self.kind_ref(t) {
            TyKind::Adt(d, _, _) => self.u.tcx.adts.get(d),
            _ => None,
        };
        let adt = match adt {
            Some(a) => a,
            None => return self.unit(),
        };
        if !adt.is_enum {
            return self.build_record(t, 0, vals);
        }
        let l = self.layout(t);
        let Some(discr) = adt.tag_for_variant(&self.u.tcx, &self.u.prog, vi) else { return self.unit(); };
        let disc128 = discr.signed_value();
        let disc = disc128 as i64;
        if l.tag == Some((0, l.leaves.as_ref().and_then(|v| v.first()).map_or(Mem::Int(0, false), |x| x.mem))) && l.enc == crate::layout::TagEnc::Direct && l.leaves.as_ref().map_or(false, |v| v.len() == 1) {
            // fieldless enum: the tag itself
            return Val::L(SmallVRegs::single(self.iconst(disc)));
        }
        let a = self.new_slot_for(t);
        let _ = (disc, &l);
        self.store_disc(a, 0, t, vi);
        let place = Place::Mem(a, 0);
        for (i, (v, _)) in vals.into_iter().enumerate() {
            let (fp, ft) = self.project(&place, t, vi, i as u32);
            self.write_place(&fp, ft, v);
        }
        Val::M(a, 0)
    }

    pub(super) fn lower_struct_lit(&mut self, e: ExprId, fields: &[FieldExpr], base: Option<ExprId>, rest: bool, t: TyId) -> Val {
        if !self.u.provided.is_empty() {
            self.check_provided_built(t);
        }
        let d = match self.b.res.get(&e.0) {
            Some(Res::Def(d)) => *d,
            _ => return self.unit(),
        };
        let vi = if self.u.prog.def(d).kind == DefKind::Variant { self.u.prog.def(d).sub } else { 0 };
        let a = self.new_slot_for(t);
        let place = Place::Mem(a, 0);
        if let Some(bx) = base {
            return self.lower_struct_update(e, fields, bx, t, vi, a);
        }
        let adt = match self.kind_ref(t) {
            TyKind::Adt(ad, _, _) => self.u.tcx.adts.get(ad),
            _ => None,
        };
        if let Some(adt) = &adt {
            if adt.is_enum {
                self.store_disc(a, 0, t, vi);
            }
        }
        let mut guards = Vec::new();
        let exprs: Vec<ExprId> = fields.iter().map(|f| f.expr).collect();
        for (k, fe) in fields.iter().enumerate() {
            let txt = self.ident_text(fe.name);
            let name = if txt.as_bytes()[0].is_ascii_digit() {
                txt.parse::<u32>().unwrap_or(0) | 0x8000_0000
            } else {
                self.u.prog.syms.get(txt).unwrap_or(u32::MAX)
            };
            if let Some(fi) = self.field_index(t, vi, name) {
                let (fp, ft) = self.project(&place, t, vi, fi);
                let v = self.lower_expr_coerced(fe.expr, ft);
                self.write_place(&fp, ft, v);
                // a written field drops if a later field's expression exits early
                if self.needs_drop_glue(ft) && exprs[k + 1..].iter().any(|y| self.may_exit_or_unwind(*y)) {
                    let fa = self.place_addr(&fp, ft);
                    let f = self.f.vreg(Cls::I);
                    self.entry_inits.push(Inst::Iconst(f, 0));
                    self.emit(Inst::Iconst(f, 1));
                    self.stmt_temps.push((fa, ft, Some(f)));
                    guards.push(f);
                }
            }
        }
        // `S { a: 1, .. }`: the omitted fields from their declared defaults (typeck struct_defaults)
        if rest {
            let defs = self.b.struct_defaults.get(&e.0).cloned().unwrap_or_default();
            for (fi, cd) in defs {
                let (fp, ft) = self.project(&place, t, vi, fi);
                let v = self.const_val(cd, Vec::new(), ft);
                self.write_place(&fp, ft, v);
            }
        }
        self.unguard(&guards);
        self.load_val(a, 0, t)
    }

    /// `S { f: x, ..base }` (Reference expr.struct.update): the given fields are evaluated first,
    /// then the remaining fields are moved or copied out of `base` (rustc builds the base as a
    /// place: a local base keeps what was not moved; its moved fields are tracked per field).
    pub(super) fn lower_struct_update(&mut self, _e: ExprId, fields: &[FieldExpr], bx: ExprId, t: TyId, vi: u32, a: VReg) -> Val {
        let place = Place::Mem(a, 0);
        let mut given: Vec<(u32, Val, TyId)> = Vec::new();
        for fe in fields {
            let txt = self.ident_text(fe.name);
            let name = if txt.as_bytes()[0].is_ascii_digit() {
                txt.parse::<u32>().unwrap_or(0) | 0x8000_0000
            } else {
                self.u.prog.syms.get(txt).unwrap_or(u32::MAX)
            };
            if let Some(fi) = self.field_index(t, vi, name) {
                let (_, ft) = self.project(&place, t, vi, fi);
                let v = self.lower_expr_coerced(fe.expr, ft);
                given.push((fi, v, ft));
            }
        }
        let nf = match self.kind(t) {
            TyKind::Adt(ad, _, _) => self.u.tcx.adts.get(&ad).map_or(0, |x| x.variants.get(vi as usize).map_or(0, |v| v.fields.len())),
            _ => 0,
        };
        let root = self.field_move_path(bx);
        let mark = self.stmt_temps.len();
        // a field of a value expression (`..make().leaf`): the place lies in one temporary that
        // owns the whole value (rustc expr_as_place: as_temp of the base). The update moves its
        // fields out of that temporary, which drops the rest (the given fields' old values, the
        // siblings) at its scope's end, as a field read out of it does (rvalue_proj).
        let mut temp = None;
        let (bp, bt) = match self.rvalue_proj(bx) {
            Some((r, path)) if root.is_none() && self.needs_drop_glue(self.body_ty(r)) => {
                let (ta, rt, f, pl, pt) = self.lower_rvalue_proj(r, &path);
                self.stmt_temps.push((ta, rt, Some(f)));
                temp = Some((f, path));
                (pl, pt)
            }
            _ => self.lower_place(bx),
        };
        for fi in 0..nf as u32 {
            if given.iter().any(|g| g.0 == fi) {
                continue;
            }
            let (src, ft) = self.project(&bp, bt, vi, fi);
            let v = self.read_place(&src, ft);
            let (dst, _) = self.project(&place, t, vi, fi);
            self.write_place(&dst, ft, v);
            if self.needs_drop_glue(ft) {
                if let Some((li, path)) = &root {
                    let mut p = path.clone();
                    p.push((vi, fi));
                    self.moved_field(*li, &p);
                } else if let Some((f, path)) = &temp {
                    let mut p = path.clone();
                    p.push((vi, fi));
                    self.moved_temp_part(*f, &p);
                }
            }
        }
        if root.is_none() && temp.is_none() && !self.base_is_borrowed_place(bx) {
            // a temporary base: its fields that were not taken are dropped with it
            // (the base temporary itself is not dropped as a whole: its taken fields moved)
            let ba = self.place_addr(&bp, bt);
            let mut k = mark;
            while k < self.stmt_temps.len() {
                if self.stmt_temps[k].0 == ba {
                    self.stmt_temps.remove(k);
                } else {
                    k += 1;
                }
            }
            for (fi, _, ft) in &given {
                if self.needs_drop_glue(*ft) {
                    let (src, _) = self.project(&bp, bt, vi, *fi);
                    let fa = self.place_addr(&src, *ft);
                    self.drop_at(fa, *ft);
                }
            }
        }
        for (fi, v, ft) in given {
            let (dst, _) = self.project(&place, t, vi, fi);
            self.write_place(&dst, ft, v);
        }
        self.load_val(a, 0, t)
    }
}

#[cfg(test)]
#[test]
fn repeat_byte_up_to_64_avoids_memset_call() {
    isolated_test!(repeat_byte_up_to_64_avoids_memset_call);
    use std::fmt::Write;

    // The JIT writes the array into caller-owned storage, so every byte is observable.
    let mut source = String::from("#[repr(C)] pub struct Fill<T> { pub x: i64, pub out: T }\n");
    let lengths: &[usize] = &[0, 1, 7, 17, 23, 24, 25, 32, 63, 64, 65];
    let mut cases = Vec::new();
    for (name, ty, operand, width, byte, counts) in [
        ("unsigned", "u8", "f.x as u8", 1, 0xa5, lengths),
        ("signed", "i8", "f.x as i8", 1, 0xa5, lengths),
        ("zero_word", "u32", "0u32", 4, 0, lengths),
        ("zero_double", "f64", "0.0f64", 8, 0, lengths),
        ("zero_byte", "u8", "0u8", 1, 0, &[64][..]),
        ("minus_one", "i8", "-1i8", 1, 0xff, &[24][..]),
        ("zero_word", "u32", "0u32", 4, 0, &[16][..]),
    ] {
        for &n in counts {
            let name = format!("{name}_{n}");
            writeln!(source, "pub fn {name}(f: &mut Fill<[{ty}; {n}]>) {{ f.out = [{operand}; {n}]; }}").unwrap();
            cases.push((name, n * width, byte));
        }
    }

    std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
    let path = std::env::temp_dir().join(format!("relax-repeat-byte-{}.rs", std::process::id()));
    std::fs::write(&path, source).unwrap();
    let loaded = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), "repeat_byte", false);
    std::fs::remove_file(path).unwrap();
    let (prog, core, krate) = loaded.unwrap();
    let root = prog.crates[krate as usize].root_mod;
    let mut tcx = crate::tcx::Tcx::new();
    tcx.collect(&prog);
    let mut unit = Unit::new(prog, tcx, core);
    #[repr(C)]
    struct Buffer {
        x: i64,
        out: [u8; 65 * 8 + 8],
    }
    for (name, size, byte) in cases {
        let (rir, entry) = crate::owner::call(crate::owner::Class::Program, || {
            let sym = unit.prog.syms.get(&name).unwrap();
            let def = unit.prog.lookup_in_module(root, sym, false, &mut Vec::new()).unwrap();
            let id = unit.fn_id(FnKey::Inst(def, Vec::new()));
            let rir = unsafe { crate::jit::source_rir(&mut *unit, id) }.unwrap_or_else(|e| panic!("{name} failed to lower: {e}"));
            (rir, unit.entry(id))
        });
        let calls_memset = rir.blocks.iter().flat_map(|b| &b.insts).any(|i| matches!(i,
            Inst::Call(Callee::Host(sym), ..) if *sym == unit.rs.memset
        ));
        assert_eq!(calls_memset, size > 64, "{name} ({size} bytes) host memset");

        let mut buf = Buffer { x: -91, out: [0x3c; 65 * 8 + 8] };
        let mut expected = buf.out;
        expected[..size].fill(byte);
        unsafe { crate::jit::call_jit(&mut *unit, entry, &mut buf as *mut Buffer as u64) }
            .unwrap_or_else(|p| panic!("{name} failed to run: {}", p.message));
        assert_eq!(buf.out, expected, "{name} output and trailing guard");
        assert_eq!(buf.x, -91, "{name} overwrote its input");
    }
}
