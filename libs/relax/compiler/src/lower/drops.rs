//! Moves, drop flags, drop scopes and unwinding drops.

use super::*;

impl<'a> Lcx<'a> {
    pub(super) fn active(&self, attrs: List<Attr>) -> bool {
        if attrs.is_empty() {
            return true;
        }
        let prog = &self.u.prog;
        let krate = prog.file_crate[self.b.file as usize];
        crate::cfg::active(prog.src(self.b.file), prog.files[self.b.file as usize].ast.list(attrs), &prog.crates[krate as usize].cfg)
    }

    // ------------------------------------------------------------ drops


    /// Drops the value of type `t` at `addr` (calls the type's drop glue).
    pub(super) fn drop_at(&mut self, addr: VReg, t: TyId) {
        if self.needs_drop_glue(t) {
            let id = self.u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, t));
            // a destructor that panics is not unwound into a pad that would drop the same
            // value again (rustc drop elaboration: a drop's unwind edge skips its own place)
            // outside a drop sequence (emit_drop_seq) the drop state may still list this value;
            // a drop that cannot unwind (std types all the way down) needs no pad
            let plain = self.pad_fixed.is_none() || !self.u.drop_may_unwind(t);
            // An exit drop in a coroutine body: the glue gets the address as the call's own
            // memory (what the value holds flows, the address does not), on a vreg of its own so
            // the place's other uses stay what they are. The place's storage ends right after it,
            // which ends the borrow the drop makes (rustc: StorageDead after the Drop, so
            // MaybeBorrowedLocals no longer holds it). A drop in the middle of a local's life
            // (an assignment's, drop_local_before_rebind) stays an ordinary argument.
            let addr = match self.coro.is_some() && self.exit_drop {
                true => {
                    let p = self.f.vreg(Cls::I);
                    self.emit(Inst::Mov(p, addr));
                    if let Some(c) = self.coro.as_mut() {
                        c.call_private.insert(p);
                    }
                    p
                }
                false => addr,
            };
            self.nounwind += plain as u32;
            self.emit(Inst::Call(Callee::Fn(id), vec![addr], Vec::new()));
            self.nounwind -= plain as u32;
        }
    }

    /// An operand of type `&..&prim` used where the operator works on `prim` (`!&b`, `-&x`, as
    /// std's operator impls for references): load through the references.
    pub(super) fn deref_prim_operand(&mut self, v: Val, mut from: TyId, to: TyId) -> (Val, TyId) {
        let mut v = v;
        while from != to {
            let inner = match self.kind(from) {
                TyKind::Ref(_, i, _) => i,
                _ => break,
            };
            let p = self.to_leaves(v.clone(), from);
            if p.is_empty() {
                break;
            }
            v = self.read_place(&Place::Mem(p[0], 0), inner);
            from = inner;
        }
        (v, from)
    }

    pub(super) fn drop_val(&mut self, v: Val, t: TyId) {
        if !self.needs_drop_glue(t) {
            return;
        }
        let pl = self.val_to_place(v);
        let a = self.place_addr(&pl, t);
        // a value no local or temporary owns (an expression statement's result): its drop is a
        // call like any other, unwinding into this frame's cleanup
        let id = self.u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, t));
        if self.u.drop_may_unwind(t) {
            self.emit(Inst::Call(Callee::Fn(id), vec![a], Vec::new()));
        } else {
            self.nounwind += 1;
            self.emit(Inst::Call(Callee::Fn(id), vec![a], Vec::new()));
            self.nounwind -= 1;
        }
    }

    /// The drop flag of a local (created and registered in the current scope on first use).
    pub(super) fn flag_of(&mut self, li: u32) -> VReg {
        if let Some(f) = self.scratch.drop_flags[li as usize] {
            return f;
        }
        let f = self.f.vreg(Cls::I);
        self.entry_inits.push(Inst::Iconst(f, 0));
        self.scratch.drop_flags[li as usize] = Some(f);
        let top = self.scope_marks.len() - 1;
        let at = self.scratch.decl_depth[li as usize].filter(|d| *d <= top).unwrap_or(top);
        if let Some((arg, n)) = self.decl_follow.filter(|&(arg, _)| arg != li) {
            self.decl_after.insert(li, (arg, n));
            self.decl_follow = Some((arg, n + 1));
        }
        // a scope drops its locals in reverse declaration order, whatever order they were
        // first assigned in (`let (x, y); y = ..; x = ..;` drops y, then x); locals are
        // numbered in declaration order, but for an async fn's pattern bindings (decl_after)
        let rank = |x: u32| self.decl_after.get(&x).map_or((x, 0), |&(arg, n)| (arg, 1 + n));
        let r = rank(li);
        let range = self.scope_local_range(at);
        let pos = self.scope_locals[range.clone()].iter().position(|&x| rank(x) > r).unwrap_or(range.len());
        self.scope_locals.insert(range.start + pos, li);
        for mark in &mut self.scope_marks[at + 1..] { mark.locals += 1; }
        f
    }

    /// A local now owns a value: drop a previous one still owned (rebinding in loops),
    /// then set its flag.
    pub(super) fn own_local(&mut self, li: u32) {
        if self.scratch.foreign[li as usize] {
            return;
        }
        let lt = self.monomorphize(self.b.locals[li as usize].ty);
        if !self.needs_drop_glue(lt) {
            return;
        }
        let f = self.flag_of(li);
        self.emit(Inst::Iconst(f, 1));
    }

    /// Drop a previous value of a local about to be overwritten (before the write).
    pub(super) fn drop_local_before_rebind(&mut self, li: u32) {
        let lt = self.monomorphize(self.b.locals[li as usize].ty);
        if self.needs_drop_glue(lt) && self.scratch.drop_flags[li as usize].is_some() {
            self.drop_local_if_live(li);
        }
    }

    pub(super) fn moved_local(&mut self, li: u32) {
        if self.scratch.foreign[li as usize] {
            // a by-value capture moved out of an FnOnce closure's state: clear its drop flag
            if let Some(&(env, off)) = self.capture_flag.get(&li) {
                let z = self.iconst(0);
                self.emit(Inst::Store(Mem::Int(1, false), env, off, z));
            } else {
                // the capture lives in a borrowed env (an Fn / FnMut closure's, or a borrow of
                // the owner's local): moving it out would leave a second owner (E0507)
                let lt = self.monomorphize(self.b.locals[li as usize].ty);
                if self.needs_drop_glue(lt) {
                    let msg = self.illegal_capture_move(li);
                    self.err(self.pos, msg);
                }
            }
            return;
        }
        let lt = self.monomorphize(self.b.locals[li as usize].ty);
        if self.needs_drop_glue(lt) {
            let f = self.flag_of(li);
            self.emit(Inst::Iconst(f, 0));
        }
    }

    /// Sets the made cell of the vtable at `vt` (syms.rs made_cell) the first time this runs: a
    /// patch then tells a trait object that was made from one that only code that never ran would
    /// make (reload.rs MadeVtables). A load and a branch each time, the store once. The inliner
    /// prices the body without it (`Func::guard_size`): a fn that makes a boxed closure inlines
    /// where it did before the cells.
    pub(super) fn note_made(&mut self, vt: u64) {
        if self.u.aot_target {
            return;
        }
        let (cell, b, one) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I), self.f.vreg(Cls::I));
        let vt_sym = self.u.data_sym(vt);
        let sym = self.u.syms.made_sym(vt_sym);
        // (a wasm32 program reaches the cell through a 32-bit offset: it must be in the window)
        assert!(self.pb() != 4 || crate::web32::in_window(self.u.syms.made_cell(vt_sym)), "relax: a wasm32 program's made cell {:#x} is outside its window", self.u.syms.made_cell(vt_sym));
        let check = [Inst::Addr(cell, sym), Inst::Load(Mem::Int(1, false), b, cell, 0)];
        // (and the first time, a call that tells the live loop: rt_made_late, for a closure a patch
        // kept that no trait object held yet)
        let late = self.u.syms.intern(crate::syms::SymKind::Rt("made_late"), made_late_addr());
        let store = [Inst::Iconst(one, 1), Inst::Store(Mem::Int(1, false), cell, 0, one), Inst::Call(Callee::Host(late), Vec::new(), Vec::new())];
        self.f.guard_size.add(relax_codegen::opt::priced_out(check.iter().chain(&store), 1, 2));
        for i in check {
            self.emit(i);
        }
        let set = self.f.block();
        let join = self.f.block();
        self.term(Term::Branch(b, join, set));
        self.switch(set);
        for i in store {
            self.emit(i);
        }
        self.goto(join);
        self.switch(join);
    }

    pub(super) fn drop_local_if_live(&mut self, li: u32) {
        // nothing runs after a diverging expression
        if self.dead_blk == Some(self.cur) {
            return;
        }
        let f = match self.scratch.drop_flags[li as usize] {
            Some(f) => f,
            None => return,
        };
        let lt = self.monomorphize(self.b.locals[li as usize].ty);
        let yes = self.f.block();
        let join = self.f.block();
        self.term(Term::Branch(f, yes, join));
        self.switch(yes);
        let pl = self.local_place(li);
        let a = self.place_addr(&pl, lt);
        match self.field_moved.get(&li).cloned() {
            Some(entries) => {
                self.drop_tree_top(&entries, a, lt);
                for (_, mf) in &entries {
                    self.emit(Inst::Iconst(*mf, 0));
                }
            }
            None => self.drop_at(a, lt),
        }
        // (a pad resumes unwinding: the flag is never read again)
        if !self.building_pad {
            self.emit(Inst::Iconst(f, 0));
        }
        self.goto(join);
        self.switch(join);
    }

    /// `local.f.g` (struct / tuple fields, no dereference) as (local, [(0, field)..]).
    pub(super) fn field_move_path(&self, e: ExprId) -> Option<(u32, Vec<(u32, u32)>)> {
        let ast = self.ast();
        match &ast.expr(e).kind() {
            ExprKind::Paren(x) => self.field_move_path(*x),
            ExprKind::Path(_) => match self.b.res.get(&e.0) {
                Some(Res::Local(li)) if !self.scratch.foreign[*li as usize] => Some((*li, Vec::new())),
                _ => None,
            },
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                let (derefs, fi) = self.b.field_idx.get(&e.0).map(|&(d, f)| (d as usize, f))?;
                let (li, mut p) = self.field_move_path(*x)?;
                // through a Box only (rustc: `*b` of a Box is a place that can be moved out of;
                // other derefs are borrows)
                let mut t = self.body_ty(*x);
                for _ in 0..derefs {
                    t = self.box_inner(t)?;
                    p.push((BOX_STEP, 0));
                }
                p.push((0, fi));
                Some((li, p))
            }
            // `*b` of a Box local: its contents (moving them out leaves the allocation to free)
            ExprKind::Unary(UnOp::Deref, x) => {
                let (li, mut p) = self.field_move_path(*x)?;
                self.box_inner(self.body_ty(*x))?;
                p.push((BOX_STEP, 0));
                Some((li, p))
            }
            _ => None,
        }
    }

    /// rustc borrowck's move out of a captured variable (diagnostics/move_errors.rs
    /// report_cannot_move_from_borrowed_content, BorrowedContent of an upvar).
    pub(super) fn illegal_capture_move(&self, li: u32) -> String {
        let name = self.u.prog.syms.str(self.b.locals[li as usize].name).to_string();
        match self.closure_kind {
            Some(relax_types::upvar::ClosureKind::Fn) => format!("cannot move out of `{name}`, a captured variable in an `Fn` closure (E0507)"),
            Some(relax_types::upvar::ClosureKind::FnMut) => format!("cannot move out of `{name}`, a captured variable in an `FnMut` closure (E0507)"),
            _ => format!("cannot move out of `{name}`, which is behind a reference (E0507)"),
        }
    }

    /// Why moving the value of place expression `e` (its type needs drop glue) out is illegal:
    /// rustc gather_moves' IllegalMoveOriginKind (rustc_mir_dataflow move_paths/builder.rs
    /// move_path_for: BorrowedContent through a non-Box deref, an overloaded deref or index,
    /// or a static; InteriorOfTypeWithDestructor; InteriorOfSliceOrArray). None: the place is
    /// owned here (a local, a by-value capture this body owns, a temporary) and may be moved.
    pub(super) fn illegal_move(&mut self, e: ExprId) -> Option<String> {
        let ast = self.ast();
        // as rustc's diagnostics print a type (`Vec<String>` for `Vec<String, Global>`)
        let ts = |l: &Self, t: TyId| crate::typeck::ty_to_diag_string(&l.u.prog, &l.u.tcx, t);
        match &ast.expr(e).kind() {
            ExprKind::Paren(x) => self.illegal_move(*x),
            ExprKind::Path(_) => match self.b.res.get(&e.0).copied() {
                Some(Res::Local(li)) if self.scratch.foreign[li as usize] && !self.capture_flag.contains_key(&li) => Some(self.illegal_capture_move(li)),
                Some(Res::Def(d)) if matches!(self.u.prog.def(d).kind, DefKind::Static | DefKind::ForeignStatic) => Some("cannot move out of a static item (E0507)".to_string()),
                _ => None,
            },
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                let derefs = self.b.field_idx.get(&e.0).map_or(0, |&(d, _)| d as usize);
                let mut t = self.body_ty(*x);
                for k in 0..derefs {
                    // a Box's deref is a builtin place (its contents move out); any other
                    // overloaded deref is a call returning a reference
                    if let Some(inner) = self.box_inner(t) {
                        t = inner;
                        continue;
                    }
                    if self.b.ov_deref(e.0, k).is_some() {
                        return Some(format!("cannot move out of dereference of `{}` (E0507)", ts(self, t)));
                    }
                    return Some(format!("cannot move out of a field of `{}`, which is behind a reference (E0507)", ts(self, t)));
                }
                if let TyKind::Adt(d, _, _) = self.kind(t) {
                    if self.u.tcx.adt_destructor(d).is_some() {
                        return Some(format!("cannot move out of type `{}`, which implements the `Drop` trait (E0509)", ts(self, t)));
                    }
                }
                if derefs > 0 && !self.is_place_expr(*x) { return None; }
                self.illegal_move(*x)
            }
            ExprKind::Index(x, _) => {
                // builtin indexing auto-derefs the base: the array or slice behind references
                let mut t = self.body_ty(*x);
                while let TyKind::Ref(_, inner, _) = self.kind(t) { t = inner; }
                match self.kind(t) {
                    TyKind::Array(..) => Some(format!("cannot move out of type `{}`, a non-copy array (E0508)", ts(self, t))),
                    TyKind::Slice(..) => Some(format!("cannot move out of type `{}`, a non-copy slice (E0508)", ts(self, t))),
                    _ => Some(format!("cannot move out of index of `{}` (E0507)", ts(self, t))),
                }
            }
            ExprKind::Unary(UnOp::Deref, x) => {
                let t = self.body_ty(*x);
                match self.kind(t) {
                    TyKind::Ref(m, ..) => Some(format!("cannot move out of a value which is behind a {} reference (E0507)", if m { "mutable" } else { "shared" })),
                    TyKind::Ptr(..) => Some("cannot move out of a value which is behind a raw pointer (E0507)".to_string()),
                    _ if self.box_inner(t).is_some() => if self.is_place_expr(*x) { self.illegal_move(*x) } else { None },
                    _ if self.b.ov_deref(e.0, 0).is_some() => Some(format!("cannot move out of dereference of `{}` (E0507)", ts(self, t))),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// A Box's type arguments: T, then its allocator.
    pub(super) fn box_args(&self, t: TyId) -> Vec<TyId> {
        match self.kind(t) {
            TyKind::Adt(_, a, _) => self.u.tcx.tys.list(a).to_vec(),
            _ => Vec::new(),
        }
    }

    /// The leaves of the pointer a value `v` of type `t` (a reference, a raw pointer or a Box) is to
    /// its `pointee`: the address, and the metadata when the pointee is unsized. A Box's allocator
    /// follows its pointer (in its leaves, or in memory when it is too big for registers).
    pub(super) fn pointer_leaves(&mut self, v: Val, t: TyId, pointee: TyId) -> SmallVRegs {
        let n = if self.unsized_ty(pointee) { 2 } else { 1 };
        let mut p = match v {
            // (its pointer is its first field)
            Val::M(base, off) if self.box_inner(t).is_some() && self.layout(t).leaves.is_none() => {
                let at = off + self.layout(t).fields.first().copied().unwrap_or(0) as i32;
                let ft = self.struct_field_tys(t).first().copied().unwrap_or(t);
                let v = self.load_val(base, at, ft);
                self.to_leaves(v, ft)
            }
            v => self.to_leaves(v, t),
        };
        p.truncate(n);
        p
    }

    /// The field types of a struct `t` (its only variant), in declaration order.
    pub(super) fn struct_field_tys(&self, t: TyId) -> Vec<TyId> {
        let TyKind::Adt(d, a, _) = self.kind(t) else { return Vec::new() };
        let n = self.u.tcx.adts.get(&d).and_then(|x| x.variants.first()).map_or(0, |v| v.fields.len());
        let env = crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog);
        (0..n).map(|f| self.u.tcx.field_ty(&self.u.prog, env, d, 0, f as u32, self.u.tcx.tys.list(a))).collect()
    }

    /// The arguments of `box_free_after_move::<T, A>(ptr, alloc)` for the Box `b` of type `t`
    /// (its fields: the pointer, the marker, the allocator), passed as a call passes them: a
    /// Box in registers is its leaves; one in memory (an allocator too big for registers) its
    /// pointer's leaves, then its allocator's or the address of a private copy of it. The first
    /// is the pointer to the contents.
    pub(super) fn box_free_args(&mut self, b: Val, t: TyId) -> Vec<VReg> {
        if self.layout(t).leaves.is_some() {
            return self.to_leaves(b, t).into_vec();
        }
        let Val::M(base, off) = b else { return Vec::new() };
        let fields = &self.layout(t).fields;
        let mut args = Vec::new();
        for (i, ft) in self.struct_field_tys(t).into_iter().enumerate() {
            let at = off + fields[i] as i32;
            let fl = self.layout(ft);
            if fl.leaves.is_some() {
                let v = self.load_val(base, at, ft);
                args.extend_from_slice(&self.to_leaves(v, ft));
            } else {
                let tmp = self.new_arg_slot_for(ft);
                let src = self.addr_add(base, at);
                if fl.size > 0 {
                    self.emit(Inst::Copy(tmp, src, fl.size));
                }
                if let Some(c) = self.coro.as_mut() {
                    c.call_private.insert(tmp);
                }
                args.push(tmp);
            }
        }
        args
    }

    /// Where the pointer an unsizing coercion from `src` to `dst` changes lies in a struct
    /// (rustc coerce_unsized: the one field whose type changes is coerced, the others are kept,
    /// as a Box's allocator): the field, the leaves of the fields before it, and the pointer's
    /// index among the field's own leaves. None when `src` is the pointer itself (a reference,
    /// a raw pointer).
    pub(super) fn coerced_field(&mut self, src: TyId, dst: TyId) -> Option<(usize, usize, usize)> {
        let (TyKind::Adt(d, ..), TyKind::Adt(e, ..)) = (self.kind(src), self.kind(dst)) else { return None };
        if d != e {
            return None;
        }
        let (fs, gs) = (self.struct_field_tys(src), self.struct_field_tys(dst));
        let mut before = 0;
        for (i, (a, b)) in fs.into_iter().zip(gs).enumerate() {
            let l = self.layout(a);
            if a != b && l.size > 0 {
                let inner = self.coerced_field(a, b).map_or(0, |(_, x, y)| x + y);
                return Some((i, before, inner));
            }
            before += l.leaves.as_ref().map_or(0, |v| v.len());
        }
        None
    }

    /// `v` of `src` as the pointer type `dst` it unsizes to: `edit` turns the leaves of the
    /// coerced pointer (at the index it is given) into the target's ([T; N] -> [T] adds the
    /// length, T -> dyn the vtable, an upcast replaces the vtable); a struct's other fields are
    /// kept (a Box's allocator). None when `edit` finds no such pointer.
    pub(super) fn coerce_ptr_leaves(&mut self, v: Val, src: TyId, dst: TyId, edit: &mut dyn FnMut(&mut Self, &mut SmallVRegs, usize) -> bool) -> Option<Val> {
        let at = self.coerced_field(src, dst);
        let in_regs = self.layout(src).leaves.is_some();
        let Some((f, _, inner)) = at.filter(|_| !in_regs) else {
            let mut p = self.to_leaves(v, src);
            let i = at.map_or(0, |(_, before, inner)| before + inner);
            return edit(self, &mut p, i).then_some(Val::L(p));
        };
        // a struct in memory (an allocator too big for registers): field by field
        let Val::M(base, off) = v else { return None };
        let (sf, df) = (&self.layout(src).fields, &self.layout(dst).fields);
        let out = self.new_slot_for(dst);
        for (i, (a, b)) in self.struct_field_tys(src).into_iter().zip(self.struct_field_tys(dst)).enumerate() {
            if i == f {
                let fv = self.load_val(base, off + sf[i] as i32, a);
                let mut p = self.to_leaves(fv, a);
                if !edit(self, &mut p, inner) {
                    return None;
                }
                self.store_val(out, df[i] as i32, b, Val::L(p));
            } else {
                let size = self.layout(a).size;
                if size > 0 {
                    let s = self.addr_add(base, off + sf[i] as i32);
                    let d = self.addr_add(out, df[i] as i32);
                    self.emit(Inst::Copy(d, s, size));
                }
            }
        }
        Some(Val::M(out, 0))
    }

    /// T of `Box<T>`; rustc_middle/src/ty/adt.rs:374 identifies the owning ADT by flag.
    pub(super) fn box_inner(&self, t: TyId) -> Option<TyId> {
        match self.kind(t) {
            TyKind::Adt(d, a, _) if self.u.tcx.adts.get(&d).is_some_and(|a| a.is_box()) && !a.is_empty() => Some(self.u.tcx.tys.list(a)[0]),
            _ => None,
        }
    }

    /// The value at `path` inside local `li` was moved out (path empty: the whole local).
    pub(super) fn moved_field(&mut self, li: u32, path: &[(u32, u32)]) {
        if path.is_empty() {
            self.moved_local(li);
            return;
        }
        if self.scratch.foreign[li as usize] {
            // part of a capture moved out: the capture is not dropped again (its other
            // fields leak; never a double drop)
            self.moved_local(li);
            return;
        }
        let existing = self.field_moved.get(&li).and_then(|v| v.iter().find(|x| x.0 == path).map(|x| x.1));
        let f = match existing {
            Some(f) => f,
            None => {
                let f = self.f.vreg(Cls::I);
                self.entry_inits.push(Inst::Iconst(f, 0));
                self.field_moved.entry(li).or_default().push((path.to_vec(), f));
                f
            }
        };
        self.emit(Inst::Iconst(f, 1));
    }

    /// Drops the value of type `t` at `addr` (path `prefix` inside its local) except the
    /// parts `entries` say were moved out.
    /// A partly moved-out value dropped leaf by leaf (drop_tree): each leaf's drop that may
    /// unwind gets a pad dropping the leaves after it (drop_tree again, skipping the dropped
    /// ones), then the outer cleanup -- rustc's drop ladder over the move paths.
    pub(super) fn drop_tree_top(&mut self, entries: &[(Vec<(u32, u32)>, VReg)], addr: VReg, t: TyId) {
        let outer = self.pad_fixed.flatten();
        let saved = self.tree_cx.replace(TreeCx { entries: entries.to_vec(), addr, t, skip: 0, counter: 0, outer, building: false });
        self.drop_tree(entries, addr, t, &[]);
        self.tree_cx = saved;
    }

    pub(super) fn tree_leaf(&mut self, a: VReg, t: TyId) {
        if !self.needs_drop_glue(t) {
            return;
        }
        let id = self.u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, t));
        let may = self.u.drop_may_unwind(t);
        self.tree_leaf_call_may(Callee::Fn(id), vec![a], may);
    }

    pub(super) fn tree_leaf_call_may(&mut self, c: Callee, args: Vec<VReg>, may: bool) {
        let (k, skip, building) = match self.tree_cx.as_mut() {
            Some(tc) => {
                let k = tc.counter;
                tc.counter += 1;
                (k, tc.skip, tc.building)
            }
            None => {
                self.nounwind += 1;
                self.emit(Inst::Call(c, args, Vec::new()));
                self.nounwind -= 1;
                return;
            }
        };
        if k < skip {
            return;
        }
        let pad = if may && !building && self.unwind_on() && self.nounwind == 0 && self.dead_blk != Some(self.cur) {
            // the leaves after this one, then the outer cleanup
            let tc = self.tree_cx.clone().unwrap();
            let (cur, pos) = (self.cur, self.pos);
            let pb = self.f.block();
            self.switch(pb);
            self.tree_cx = Some(TreeCx { skip: k + 1, counter: 0, building: true, ..tc.clone() });
            self.nounwind += 1;
            self.drop_tree(&tc.entries, tc.addr, tc.t, &[]);
            self.nounwind -= 1;
            match tc.outer {
                Some(o) => self.goto(o),
                None => self.term(Term::Resume),
            }
            self.tree_cx = Some(tc);
            self.cur = cur;
            self.pos = pos;
            Some(pb)
        } else {
            None
        };
        match pad {
            Some(pb) => {
                let saved = self.pad_fixed.replace(Some(pb));
                self.emit(Inst::Call(c, args, Vec::new()));
                self.pad_fixed = saved;
            }
            None => {
                self.nounwind += 1;
                self.emit(Inst::Call(c, args, Vec::new()));
                self.nounwind -= 1;
            }
        }
    }

    pub(super) fn drop_tree(&mut self, entries: &[(Vec<(u32, u32)>, VReg)], addr: VReg, t: TyId, prefix: &[(u32, u32)]) {
        if !self.needs_drop_glue(t) {
            return;
        }
        let here = entries.iter().find(|x| x.0 == prefix).map(|x| x.1);
        let under = |p: &[(u32, u32)]| entries.iter().any(|x| x.0.len() > p.len() && x.0.starts_with(p));
        let deeper = under(prefix);
        let skip = match here {
            Some(f) => {
                let keep = self.f.block();
                let join = self.f.block();
                self.term(Term::Branch(f, join, keep));
                self.switch(keep);
                Some(join)
            }
            None => None,
        };
        if deeper {
            if let Some(inner) = self.box_inner(t) {
                // a Box something was moved out of: drop what its contents still own, then free
                // the allocation without dropping them again
                let mut sub = prefix.to_vec();
                sub.push((BOX_STEP, 0));
                // Read the Box's complete pointer layout, including metadata when present, and
                // its allocator.
                let pointer = self.load_val(addr, 0, t);
                let pointer = self.box_free_args(pointer, t);
                if let Some(&ptr) = pointer.first() {
                    self.drop_tree(entries, ptr, inner, &sub);
                    if let Some(free) = self.u.core_path(&["boxed", "box_free_after_move"]) {
                        // all the Box's arguments (its allocator's too)
                        let id = self.u.fn_id(FnKey::Inst(free, self.box_args(t)));
                        self.tree_leaf_call_may(Callee::Fn(id), pointer, false);
                    }
                }
                if let Some(j) = skip {
                    self.goto(j);
                    self.switch(j);
                }
                return;
            }
        }
        if deeper {
            if let TyKind::Array(el, n) = self.kind(t) {
                let n = n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length");
                // an array some elements were moved out of (`let [a, _] = arr;`): element by
                // element
                // rustc elaborate_drops open_drop_for_array: the elements with move paths
                // ("kept") and the ranges between them are dropped last range first (the drop
                // ladder is built over the reversed list), a range in index order
                let l = self.layout(el);
                let stride = crate::layout::round_up(l.size, l.align);
                let mut groups: Vec<(u64, u64, bool)> = Vec::new();
                let mut start = 0u64;
                for i in 0..n {
                    let mut sub = prefix.to_vec();
                    sub.push((ARRAY_STEP, i as u32));
                    let has = entries.iter().any(|x| x.0.starts_with(&sub));
                    if has {
                        if start < i {
                            groups.push((start, i, false));
                        }
                        groups.push((i, i + 1, true));
                        start = i + 1;
                    }
                }
                if start < n {
                    groups.push((start, n, false));
                }
                // nothing actually moved out at run time: the whole array in index order (rustc
                // elaborates a full drop where the array is initialized on every path; the
                // ladder only where it may be partly moved -- approximated by the flags)
                let sub_flags: Vec<VReg> = entries.iter().filter(|x| x.0.len() > prefix.len() && x.0.starts_with(prefix)).map(|x| x.1).collect();
                let mut any = sub_flags[0];
                for f in &sub_flags[1..] {
                    any = self.ibin(IOp::Or, false, any, *f);
                }
                let ladder = self.f.block();
                let whole = self.f.block();
                let done = self.f.block();
                self.term(Term::Branch(any, ladder, whole));
                self.switch(whole);
                self.tree_leaf(addr, t);
                self.goto(done);
                self.switch(ladder);
                for (a, b, kept) in groups.into_iter().rev() {
                    for i in a..b {
                        let fa = self.addr_add(addr, (i as u32 * stride) as i32);
                        if kept {
                            let mut sub = prefix.to_vec();
                            sub.push((ARRAY_STEP, i as u32));
                            self.drop_tree(entries, fa, el, &sub);
                        } else {
                            self.tree_leaf(fa, el);
                        }
                    }
                }
                self.goto(done);
                self.switch(done);
                if let Some(j) = skip {
                    self.goto(j);
                    self.switch(j);
                }
                return;
            }
        }
        if !deeper {
            if self.drop_misaligned {
                // a place inside a packed struct may be misaligned: moved to an aligned
                // temporary first (rustc add_moves_for_packed_drops)
                let l = self.layout(t);
                let tmp = self.new_slot_for(t);
                self.emit(Inst::Copy(tmp, addr, l.size));
                self.tree_leaf(tmp, t);
            } else {
                self.tree_leaf(addr, t);
            }
        } else {
            let adt = match self.kind(t) {
                TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d),
                _ => None,
            };
            let base = Place::Mem(addr, 0);
            match adt {
                Some(a) if a.is_enum => {
                    // a move out of variant vi: when any of its flags is set the value is that
                    // variant; drop its remaining fields, else the whole value
                    let join = self.f.block();
                    for vi in 0..a.variants.len() as u32 {
                        let flags: Vec<VReg> = entries.iter().filter(|x| x.0.len() > prefix.len() && x.0.starts_with(prefix) && x.0[prefix.len()].0 == vi).map(|x| x.1).collect();
                        if flags.is_empty() {
                            continue;
                        }
                        let mut any = flags[0];
                        for f in &flags[1..] {
                            any = self.ibin(IOp::Or, false, any, *f);
                        }
                        let yes = self.f.block();
                        let next = self.f.block();
                        self.term(Term::Branch(any, yes, next));
                        self.switch(yes);
                        for fi in 0..a.variants[vi as usize].fields.len() as u32 {
                            let (fp, ft) = self.project(&base, t, vi, fi);
                            let fa = self.place_addr(&fp, ft);
                            let mut sub = prefix.to_vec();
                            sub.push((vi, fi));
                            self.drop_tree(entries, fa, ft, &sub);
                        }
                        self.goto(join);
                        self.switch(next);
                    }
                    self.tree_leaf(addr, t);
                    self.goto(join);
                    self.switch(join);
                }
                _ => {
                    // struct / tuple: field by field (a type with a Drop impl cannot be moved
                    // out of, so its own drop never applies here)
                    let n = match (&adt, self.kind(t)) {
                        (Some(a), _) => a.variants.first().map_or(0, |v| v.fields.len()),
                        (None, TyKind::Tuple(v)) => self.u.tcx.tys.list(v).len(),
                        _ => 0,
                    };
                    let saved = self.drop_misaligned;
                    self.drop_misaligned |= self.is_packed(t);
                    for fi in 0..n as u32 {
                        let (fp, ft) = self.project(&base, t, 0, fi);
                        let fa = self.place_addr(&fp, ft);
                        let mut sub = prefix.to_vec();
                        sub.push((0, fi));
                        self.drop_tree(entries, fa, ft, &sub);
                    }
                    self.drop_misaligned = saved;
                }
            }
        }
        if let Some(j) = skip {
            self.goto(j);
            self.switch(j);
        }
    }

    /// Emits drops for scopes `from..` (innermost first) without popping them.
    pub(super) fn drop_scopes_from(&mut self, from: usize) {
        if self.dead_blk == Some(self.cur) {
            return;
        }
        let mut seq = Vec::new();
        let mut i = self.scope_marks.len();
        while i > from {
            i -= 1;
            // locals and `let`-extended temporaries of this scope, in reverse declaration order
            self.scope_drop_acts(i, &mut seq);
        }
        self.emit_drop_seq(seq);
        self.end_scope_storage(from, false);
    }

    /// An early exit to scope depth `scope_from` / statement-temporary depth `temps_from`:
    /// innermost first, each scope's statement temporaries, then its locals (rustc scope.rs:
    /// the scopes are exited innermost first, a statement's temporaries being nested inside
    /// the enclosing block's locals). Emitted on the current path only.
    pub(super) fn exit_scopes(&mut self, scope_from: usize, temps_from: usize) {
        if self.dead_blk == Some(self.cur) {
            return;
        }
        let acts = self.exit_actions(scope_from, temps_from);
        self.emit_drop_seq(acts);
        self.end_scope_storage(scope_from, true);
    }

    /// The drops an exit to scope depth `scope_from` / statement-temporary depth `temps_from`
    /// runs, in order: innermost scope first, each scope's statement temporaries, then its
    /// locals and `let`-extended temporaries; a pre-2024 block tail's temporaries drop with the
    /// enclosing scope, before its own statement temporaries (they were made after them).
    pub(super) fn exit_actions(&self, scope_from: usize, temps_from: usize) -> Vec<DropAct> {
        let mut acts = Vec::new();
        // a scope's statement temporaries, last first; the operands still held by the
        // expressions being evaluated (guards) before the rest
        let temps = |acts: &mut Vec<DropAct>, a: usize, b: usize| {
            let is_guard = |x: &(VReg, TyId, Option<VReg>)| x.2.map_or(false, |f| self.guard_flags.contains_key(&f));
            for x in self.stmt_temps[a..b].iter().rev() {
                if is_guard(x) {
                    acts.push(DropAct::Temp(x.0, x.1, x.2));
                }
            }
            for x in self.stmt_temps[a..b].iter().rev() {
                if !is_guard(x) {
                    acts.push(DropAct::Temp(x.0, x.1, x.2));
                }
            }
        };
        let mut upper = self.stmt_temps.len();
        let mut carried: Vec<(usize, usize)> = Vec::new();
        let mut i = self.scope_marks.len();
        while i > scope_from {
            i -= 1;
            let mark = self.scope_marks[i].stmt.max(temps_from);
            for (a, b) in std::mem::take(&mut carried) {
                temps(&mut acts, a, b);
            }
            if mark < upper {
                let tail = self.scope_marks[i].tail.filter(|t| *t >= mark && *t < upper);
                match tail {
                    Some(t) => {
                        temps(&mut acts, mark, t);
                        carried.push((t, upper));
                    }
                    None => temps(&mut acts, mark, upper),
                }
                upper = mark;
            }
            self.scope_drop_acts(i, &mut acts);
        }
        for (a, b) in carried {
            temps(&mut acts, a, b);
        }
        if temps_from < upper {
            temps(&mut acts, temps_from, upper);
        }
        acts
    }

    pub(super) fn emit_drop_act(&mut self, a: &DropAct) {
        let was = std::mem::replace(&mut self.exit_drop, true);
        match *a {
            DropAct::Local(li) => self.drop_local_if_live(li),
            DropAct::Temp(p, t, None) => self.drop_at(p, t),
            DropAct::Temp(p, t, Some(f)) => self.drop_flagged_temp(p, t, f),
        }
        self.exit_drop = was;
    }

    /// What a drop action's code depends on (cleanup pads are shared by it).
    pub(super) fn drop_act_key(&self, a: &DropAct) -> Vec<u64> {
        let mut k: Vec<u64> = Vec::new();
        match *a {
            DropAct::Local(li) => {
                k.push(li as u64);
                k.push(self.scratch.drop_flags[li as usize].map_or(u64::MAX, |f| f.0 as u64));
                match &self.scratch.locals[li as usize] {
                    Some(LocalSt::Slot(v)) => k.push(0xD000_0000_0000_0000 | v.0 as u64),
                    Some(LocalSt::Regs(r)) => {
                        k.push(0xC000_0000_0000_0000 | r.len() as u64);
                        k.extend(r.iter().map(|v| v.0 as u64));
                    }
                    None => k.push(0xB000_0000_0000_0000),
                }
                if let Some(es) = self.field_moved.get(&li) {
                    for (p, m) in es {
                        k.push(0xA000_0000_0000_0000 | m.0 as u64);
                        k.extend(p.iter().map(|(x, y)| ((*x as u64) << 32) | *y as u64));
                    }
                }
            }
            DropAct::Temp(p, t, f) => {
                k.push(0x9000_0000_0000_0000 | p.0 as u64);
                k.push(t.0 as u64);
                k.push(f.map_or(u64::MAX, |f| f.0 as u64));
                if let Some(es) = f.and_then(|f| self.temp_moved.get(&f.0)) {
                    for (p, m) in es {
                        k.push(0x8000_0000_0000_0000 | m.0 as u64);
                        k.extend(p.iter().map(|(x, y)| ((*x as u64) << 32) | *y as u64));
                    }
                }
            }
        }
        k
    }

    /// Adds a temporary living to the end of scope `d`, after the locals declared so far.
    pub(super) fn push_scope_temp(&mut self, d: usize, x: (VReg, TyId, Option<VReg>)) {
        let pos = self.scope_local_range(d).len();
        self.push_scope_temp_at(d, x, pos);
    }

    /// Adds a temporary living to the end of scope `d` that drops after its first `pos`
    /// locals (a value its own `let` / parameter pattern binds from: before those bindings).
    pub(super) fn push_scope_temp_at(&mut self, d: usize, x: (VReg, TyId, Option<VReg>), pos: usize) {
        let end = self.scope_temp_range(d).end;
        self.scope_temps.insert(end, x);
        self.scope_temp_pos.insert(end, pos);
        for mark in &mut self.scope_marks[d + 1..] { mark.temps += 1; }
    }

    /// The drops of scope `i`'s locals and scope temporaries, last declared first.
    pub(super) fn scope_drop_acts(&self, i: usize, acts: &mut Vec<DropAct>) {
        let locals = &self.scope_locals[self.scope_local_range(i)];
        let range = self.scope_temp_range(i);
        let ts = &self.scope_temps[range.clone()];
        let pos = &self.scope_temp_pos[range];
        let mut t = ts.len();
        let mut k = locals.len();
        loop {
            while t > 0 && pos[t - 1] >= k {
                t -= 1;
                let x = ts[t];
                acts.push(DropAct::Temp(x.0, x.1, x.2));
            }
            if k == 0 {
                break;
            }
            k -= 1;
            acts.push(DropAct::Local(locals[k]));
        }
        while t > 0 {
            t -= 1;
            let x = ts[t];
            acts.push(DropAct::Temp(x.0, x.1, x.2));
        }
    }

    pub(super) fn scope_local_range(&self, d: usize) -> std::ops::Range<usize> {
        let start = |i| self.scope_marks.get(i).map_or(self.scope_locals.len(), |m: &ScopeMark| m.locals as usize);
        start(d)..start(d + 1)
    }

    pub(super) fn scope_temp_range(&self, d: usize) -> std::ops::Range<usize> {
        let start = |i| self.scope_marks.get(i).map_or(self.scope_temps.len(), |m: &ScopeMark| m.temps as usize);
        start(d)..start(d + 1)
    }

    pub(super) fn push_scope(&mut self) {
        self.scope_marks.push(ScopeMark {
            locals: u32::try_from(self.scope_locals.len()).expect("local index"),
            temps: u32::try_from(self.scope_temps.len()).expect("temporary index"),
            stmt: self.stmt_temps.len(),
            sd: self.sd.len(),
            tail: None,
        });
    }

    pub(super) fn truncate_scopes(&mut self, depth: usize) {
        if let Some(mark) = self.scope_marks.get(depth) {
            self.scope_locals.truncate(mark.locals as usize);
            self.scope_temps.truncate(mark.temps as usize);
            self.scope_temp_pos.truncate(mark.temps as usize);
            self.scope_marks.truncate(depth);
        }
    }

    pub(super) fn pop_scope(&mut self) {
        let depth = self.scope_marks.len() - 1;
        self.drop_scopes_from(depth);
        self.truncate_scopes(depth);
    }

    /// `&` operands in extending position of a `let` initializer (rustc's temporary lifetime
    /// extension): `&e`, and through tuples, arrays, struct literals, tuple struct and variant
    /// constructor calls, casts, parens, block tails, if branches and match arms.
    pub(super) fn collect_extending(&self, e: ExprId, out: &mut Vec<u32>, super_lets: &mut Vec<u32>) {
        let ast = self.ast();
        match &ast.expr(e).kind() {
            ExprKind::AddrOf(_, _, x) => {
                let x = strip_paren(ast, *x);
                out.push(x.0);
                self.extend_place_operands(x, out);
                self.collect_extending(x, out, super_lets);
            }
            ExprKind::Paren(x) | ExprKind::Cast(x, _) => self.collect_extending(*x, out, super_lets),
            ExprKind::Tuple(v) | ExprKind::Array(v) => {
                for x in ast.list(*v) {
                    self.collect_extending(*x, out, super_lets);
                }
            }
            ExprKind::Struct(row) => {
                for f in ast.list(ast.row(*row).fields()) {
                    self.collect_extending(f.expr, out, super_lets);
                }
            }
            // a tuple struct's or variant's constructor call extends its arguments, as typeck's
            // region scopes do (region_scope.rs extend_borrows): `let v = Some(&f());` keeps f()'s
            // value to the end of v's scope; any other call's arguments end with their statement
            ExprKind::Call(f, args)
                if matches!(self.b.res.get(&strip_paren(ast, *f).0), Some(Res::Def(d)) if matches!(self.u.prog.def(*d).kind, DefKind::Variant | DefKind::Struct)) =>
            {
                for x in ast.list(*args) {
                    self.collect_extending(*x, out, super_lets);
                }
            }
            ExprKind::Block(b, _) | ExprKind::Unsafe(b) => self.collect_extending_block(*b, out, super_lets),
            ExprKind::If(_, then, els) => {
                self.collect_extending_block(*then, out, super_lets);
                if let Some(x) = els.get() { self.collect_extending(x, out, super_lets); }
            }
            ExprKind::Match(_, arms) => {
                for arm in ast.list(*arms) { self.collect_extending(arm.body, out, super_lets); }
            }
            _ => {}
        }
    }

    /// A block in extending position: its tail, and its `super let`s, which live as long as the
    /// extended value (`{ super let .. = E&; .. }`; region_scope.rs extend_block)
    pub(super) fn collect_extending_block(&self, b: BlockId, out: &mut Vec<u32>, super_lets: &mut Vec<u32>) {
        let ast = self.ast();
        if let Some(Stmt::Expr(false, x)) = ast.stmts(b).last() {
            self.collect_extending(*x, out, super_lets);
        }
        let stmts = ast.block(b).stmts();
        for (i, s) in ast.list(stmts).iter().enumerate() {
            if matches!(s, Stmt::Let(r) if ast.row(*r).is_super()) {
                super_lets.push(stmts.lo + i as u32);
            }
        }
    }

    /// The operands of an extended place expression are extended too (Reference
    /// destructors.scope.lifetime-extension.sub-expressions: "If a borrow, dereference,
    /// field, or tuple indexing expression has an extended temporary scope then so does its
    /// operand. If an indexing expression has an extended temporary scope then the indexed
    /// expression also has an extended temporary scope."): `let s = &vec![1, 2][..];`
    pub(super) fn extend_place_operands(&self, e: ExprId, out: &mut Vec<u32>) {
        let ast = self.ast();
        let base = match &ast.expr(e).kind() {
            ExprKind::Index(b, _) | ExprKind::Field(b, _) | ExprKind::TupleField(b, _) | ExprKind::Unary(UnOp::Deref, b) | ExprKind::AddrOf(_, _, b) => *b,
            _ => return,
        };
        let b = strip_paren(ast, base);
        out.push(b.0);
        self.extend_place_operands(b, out);
    }

    /// Drops the statement temporaries registered after `mark` (innermost first).
    /// Drops the (flagged) statement temporaries from `mark` on this path only: they stay
    /// registered for the other paths, flags cleared here.
    /// After a failed guard dropped them: the flags of scope `d`'s temporaries are clear, so a
    /// later candidate's failure (or-patterns run the guard again) does not drop them again.
    pub(super) fn clear_scope_temp_flags(&mut self, d: usize) {
        let fs: Vec<VReg> = self.scope_temps[self.scope_temp_range(d)].iter().filter_map(|x| x.2).collect();
        for f in fs {
            self.emit(Inst::Iconst(f, 0));
        }
    }

    pub(super) fn drop_stmt_temps_here(&mut self, mark: usize) {
        let ts: Vec<(VReg, TyId, Option<VReg>)> = self.stmt_temps.get(mark..).map(|x| x.to_vec()).unwrap_or_default();
        for (a, t, f) in ts.into_iter().rev() {
            if let Some(f) = f {
                self.drop_flagged_temp(a, t, f);
                self.emit(Inst::Iconst(f, 0));
            }
        }
    }

    pub(super) fn drop_stmt_temps_from(&mut self, mark: usize) {
        if mark >= self.stmt_temps.len() {
            return;
        }
        let ts = self.stmt_temps.split_off(mark);
        let seq = ts.iter().rev().map(|(a, t, f)| DropAct::Temp(*a, *t, *f)).collect();
        self.emit_drop_seq(seq);
    }

    /// Root local of a place expression (for partial moves).
    pub(super) fn place_root_local(&self, e: ExprId) -> Option<u32> {
        match &self.ast().expr(e).kind() {
            ExprKind::Path(_) => match self.b.res.get(&e.0) {
                Some(Res::Local(li)) => Some(*li),
                _ => None,
            },
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) | ExprKind::Paren(x) => self.place_root_local(*x),
            // `*b` of a Box: still a place owned by `b` (rustc move_paths/builder.rs: a Deref
            // of a Box is a move path, of a reference / raw pointer none), so the arms' moves
            // out of `match *b` are tracked in `b` and its drop frees the box without them
            ExprKind::Unary(UnOp::Deref, x) if self.box_inner(self.body_ty(*x)).is_some() => self.place_root_local(*x),
            _ => None,
        }
    }

    /// Drops the unsized value at `p` with metadata `len`: a slice's elements, or a struct's
    /// fields with a slice tail.
    pub(super) fn drop_unsized(&mut self, p: VReg, len: VReg, t: TyId) {
        match self.kind(t) {
            TyKind::Slice(el) if self.needs_drop_glue(el) => {
                let l = self.layout(el);
                let stride = crate::layout::round_up(l.size, l.align);
                let i = self.f.vreg(Cls::I);
                self.emit(Inst::Iconst(i, 0));
                let head = self.f.block();
                let body = self.f.block();
                let exit = self.f.block();
                self.goto(head);
                self.switch(head);
                let c = self.f.vreg(Cls::I);
                self.emit(Inst::ICmp(Cond::Lt, false, c, i, len));
                self.term(Term::Branch(c, body, exit));
                self.switch(body);
                let st = self.iconst(stride as i64);
                let off = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Mul, U64, off, i, st));
                let a = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Add, U64, a, p, off));
                if self.unwind_on() && self.nounwind == 0 && self.u.drop_may_unwind(el) {
                    // rustc_mir_transform/src/elaborate_drop.rs: drop_loop_trio_for_slice
                    // drops the suffix, then follows the enclosing unwind edge.
                    let outer = match self.pad_fixed {
                        Some(pad) => pad,
                        None if self.cleanup_needed() => Some(self.cleanup_pad()),
                        None => None,
                    };
                    let (cur, pos) = (self.cur, self.pos);
                    let pad = self.f.block();
                    let ph = self.f.block();
                    let pb = self.f.block();
                    let pr = self.f.block();
                    self.switch(pad);
                    let j = self.f.vreg(Cls::I);
                    self.emit(Inst::IBinI(IOp::Add, U64, j, i, 1));
                    self.goto(ph);
                    self.switch(ph);
                    let c2 = self.f.vreg(Cls::I);
                    self.emit(Inst::ICmp(Cond::Lt, false, c2, j, len));
                    self.term(Term::Branch(c2, pb, pr));
                    self.switch(pb);
                    let off2 = self.f.vreg(Cls::I);
                    self.emit(Inst::IBinI(IOp::Mul, U64, off2, j, stride as i64));
                    let a2 = self.f.vreg(Cls::I);
                    self.emit(Inst::IBin(IOp::Add, U64, a2, p, off2));
                    self.nounwind += 1;
                    self.drop_at(a2, el);
                    self.nounwind -= 1;
                    self.emit(Inst::IBinI(IOp::Add, U64, j, j, 1));
                    self.goto(ph);
                    self.switch(pr);
                    match outer {
                        Some(pad) => self.goto(pad),
                        None => self.term(Term::Resume),
                    }
                    self.cur = cur;
                    self.pos = pos;
                    let saved = self.pad_fixed.replace(Some(pad));
                    self.drop_at(a, el);
                    self.pad_fixed = saved;
                } else {
                    self.drop_at(a, el);
                }
                let one = self.iconst(1);
                self.emit(Inst::IBin(IOp::Add, U64, i, i, one));
                self.goto(head);
                self.switch(exit);
            }
            TyKind::Dyn(..) => {
                // a `dyn` tail: through the vtable's drop entry (0 when nothing to drop)
                self.rt_note(rt_virtual_note(self.u, t, VT_DROP));
                let fp = self.f.vreg(Cls::I);
                let pm = self.pmem();
                self.emit(Inst::Load(pm, fp, len, (VT_DROP * self.pb()) as i32));
                let yes = self.f.block();
                let join = self.f.block();
                self.term(Term::Branch(fp, yes, join));
                self.switch(yes);
                self.nounwind += 1;
                self.emit(Inst::Call(Callee::Indirect(fp), vec![p], Vec::new()));
                self.nounwind -= 1;
                self.goto(join);
                self.switch(join);
            }
            TyKind::Adt(d, _, _) => {
                let adt = match self.u.tcx.adts.get(&d) {
                    Some(a) if !a.is_enum && !a.is_union => a,
                    _ => return,
                };
                // the type's own Drop first, then the fields (the tail last)
                if let (Some(dtor), Some(td)) = (self.u.tcx.adt_destructor(d), self.u.tcx.lang_items.get(LangItem::Drop)) {
                    {
                        let trait_ref = relax_types::next_solver::TraitRef::new(&self.u.tcx.tys, td, &[relax_types::consts::GenericArg::Type(t)]);
                        let selected = self.u.tcx.codegen_select_candidate(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), trait_ref.clone()).unwrap_or_else(|error| panic!("established destructor dispatch failed for {trait_ref:?}: {error:?}"));
                        let relax_types::next_solver::select::ImplSource::UserDefined { args, .. } = selected else { panic!("destructor without impl") };
                        let mut iargs = Vec::new();
                        for arg in args { match arg {
                            relax_types::consts::GenericArg::Type(t) => iargs.push(t),
                            relax_types::consts::GenericArg::Const(c) => iargs.push(self.u.tcx.tys.intern(TyKind::Const(c))),
                            relax_types::consts::GenericArg::Lifetime(_) => {},
                        } }
                        let id = self.u.fn_id(FnKey::Inst(dtor.did, iargs));
                        // `&mut self` of an unsized type: (data, metadata)
                        self.emit(Inst::Call(Callee::Fn(id), vec![p, len], Vec::new()));
                    }
                }
                let n = adt.variants[0].fields.len();
                let place = Place::Regs(SmallVRegs::pair(p, len));
                for fi in 0..n {
                    // Project through the fat pointer: a dyn tail's offset must
                    // be rounded to its vtable alignment, just like a field read.
                    let (field, ft) = self.project(&place, t, 0, fi as u32);
                    let ptr = self.ref_to_place(&field, ft);
                    if fi + 1 == n && self.unsized_ty(ft) {
                        self.drop_unsized(ptr[0], ptr[1], ft);
                    } else {
                        self.drop_at(ptr[0], ft);
                    }
                }
            }
            _ => {}
        }
    }

    /// Could evaluating `e` leave the enclosing expression early (`?`, return, break,
    /// continue)? A conservative scan of its source text.
    pub(super) fn may_exit(&self, e: ExprId) -> bool {
        let ex = self.ast().expr(e);
        let src = &self.u.prog.files[self.b.file as usize].src;
        let (lo, hi) = (ex.lo as usize, (self.ast().expr_hi(e) as usize).min(src.len()));
        if lo >= hi {
            return false;
        }
        let t = &src[lo..hi];
        t.contains(&b'?') || t.windows(6).any(|w| w == b"return") || t.windows(5).any(|w| w == b"break") || t.windows(8).any(|w| w == b"continue")
    }

    /// `may_exit`, or the operand may unwind: a call, a macro, an index (rustc's operand temps
    /// drop on the unwind edge of a later operand's call too: `f(s, g())` with g panicking
    /// drops s).
    pub(super) fn may_exit_or_unwind(&self, e: ExprId) -> bool {
        if self.may_exit(e) {
            return true;
        }
        if !self.unwind_on() {
            return false;
        }
        let ex = self.ast().expr(e);
        let src = &self.u.prog.files[self.b.file as usize].src;
        let (lo, hi) = (ex.lo as usize, (self.ast().expr_hi(e) as usize).min(src.len()));
        lo < hi && src[lo..hi].iter().any(|c| matches!(c, b'(' | b'[' | b'!'))
    }

    pub(super) fn unwind_on(&self) -> bool {
        let options = &self.u.prog.session.options;
            !(!options.unwind)
    }

    /// An operand already evaluated while later ones may still exit early (`f(a(), b()?)`):
    /// kept in memory with a drop flag so the exit drops it (rustc drops the evaluated
    /// operands); `unguard` clears the flags once the operands are consumed.
    pub(super) fn guard_operand(&mut self, rest: &[ExprId], v: Val, t: TyId, guards: &mut Vec<VReg>) -> Val {
        if !self.needs_drop_glue(t) || !rest.iter().any(|x| self.may_exit_or_unwind(*x)) {
            return v;
        }
        let pl = self.val_to_place(v);
        let a = self.place_addr(&pl, t);
        let f = self.f.vreg(Cls::I);
        self.entry_inits.push(Inst::Iconst(f, 0));
        self.emit(Inst::Iconst(f, 1));
        self.stmt_temps.push((a, t, Some(f)));
        self.guard_flags.insert(f, ());
        guards.push(f);
        Val::M(a, 0)
    }

    pub(super) fn unguard(&mut self, guards: &[VReg]) {
        for f in guards {
            self.emit(Inst::Iconst(*f, 0));
        }
    }

    /// Part `path` of the temporary with drop flag `f` was moved out.
    pub(super) fn moved_temp_part(&mut self, f: VReg, path: &[(u32, u32)]) {
        let existing = self.temp_moved.get(&f.0).and_then(|v| v.iter().find(|x| x.0 == path).map(|x| x.1));
        let mf = match existing {
            Some(m) => m,
            None => {
                let m = self.f.vreg(Cls::I);
                self.entry_inits.push(Inst::Iconst(m, 0));
                self.temp_moved.entry(f.0).or_default().push((path.to_vec(), m));
                m
            }
        };
        self.emit(Inst::Iconst(mf, 1));
    }

    /// Drops the temporary at `a: t` with drop flag `f` (what of it was not moved out).
    pub(super) fn drop_flagged_temp(&mut self, a: VReg, t: TyId, f: VReg) {
        let yes = self.f.block();
        let join = self.f.block();
        self.term(Term::Branch(f, yes, join));
        self.switch(yes);
        // Clear before dropping, including on unwind and before another loop
        // iteration can leave this temporary's branch untaken.
        self.emit(Inst::Iconst(f, 0));
        match self.temp_moved.get(&f.0).cloned() {
            Some(entries) => {
                self.drop_tree_top(&entries, a, t);
                for (_, m) in &entries {
                    self.emit(Inst::Iconst(*m, 0));
                }
            }
            None => self.drop_at(a, t),
        }
        self.goto(join);
        self.switch(join);
    }
}
