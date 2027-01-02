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


    /// Drops the value of type `t` at `addr` (calls the type's drop glue). A destructor that panics
    /// unwinds to the pad its drop sequence set, else into this frame's cleanup, which must not
    /// drop the value again (rustc drop elaboration: a drop's unwind edge skips its own place):
    /// the drop state no longer lists it, or its flag is clear.
    pub(super) fn drop_at(&mut self, addr: VReg, t: TyId) {
        if self.needs_drop_glue(t) {
            let id = self.u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, t));
            // a drop that cannot unwind needs no pad
            let plain = !self.u.drop_may_unwind(t);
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
            let call = self.f.ops.call(Callee::Fn(id), [addr], []);
            self.emit(call);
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
            let call = self.f.ops.call(Callee::Fn(id), [a], []);
            self.emit(call);
        } else {
            self.nounwind += 1;
            let call = self.f.ops.call(Callee::Fn(id), [a], []);
            self.emit(call);
            self.nounwind -= 1;
        }
    }

    /// A flag for what one value still owns, 0 until something sets it.
    /// `of`: what it says of which value (a coroutine's state digest names it by that).
    pub(super) fn new_drop_flag(&mut self, of: impl FnOnce() -> FlagOf) -> VReg {
        let f = self.f.vreg(Cls::I);
        self.scratch.entry_inits.push(Inst::Iconst(f, 0));
        if let Some(c) = self.coro.as_mut() { c.flags.push(DropFlag { v: f, pos: self.pos, expr: c.origin.last_done(), of: of() }); }
        f
    }

    /// The drop flag of a local (created and registered in the current scope on first use).
    pub(super) fn flag_of(&mut self, li: u32) -> VReg {
        if let Some(f) = self.scratch.drop_flags[li as usize] {
            return f;
        }
        let f = self.new_drop_flag(|| FlagOf::Local(li));
        self.scratch.drop_flags[li as usize] = Some(f);
        let top = self.scratch.scope_marks.len() - 1;
        let at = self.scratch.decl_depth[li as usize].filter(|d| *d <= top).unwrap_or(top);
        if let Some((arg, n)) = self.decl_follow.filter(|&(arg, _)| arg != li) {
            self.rare_mut().decl_after.insert(li, (arg, n));
            self.decl_follow = Some((arg, n + 1));
        }
        // a scope drops its locals in reverse declaration order, whatever order they were
        // first assigned in (`let (x, y); y = ..; x = ..;` drops y, then x); locals are
        // numbered in declaration order, but for an async fn's pattern bindings (decl_after)
        let rank = |x: u32| self.rare.as_ref().and_then(|r| r.decl_after.get(&x)).map_or((x, 0), |&(arg, n)| (arg, 1 + n));
        let r = rank(li);
        let range = self.scope_local_range(at);
        let pos = self.scratch.scope_locals[range.clone()].iter().position(|&x| rank(x) > r).unwrap_or(range.len());
        self.scratch.scope_locals.insert(range.start + pos, li);
        for mark in &mut self.scratch.scope_marks[at + 1..] { mark.locals += 1; }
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
            if let Some(&(env, off)) = self.rare.as_ref().and_then(|r| r.capture_flag.get(&li)) {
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
        let store = [Inst::Iconst(one, 1), Inst::Store(Mem::Int(1, false), cell, 0, one), self.f.ops.call(Callee::Host(late), [], [])];
        self.f.aux_mut().guard_size.add(relax_codegen::opt::priced_out(check.iter().chain(&store), 1, 2));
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
        // outside a drop sequence the frame's cleanup still lists this local, its flag set
        let saved = self.pad_fixed;
        if saved.is_none() && self.unwind_on() && self.nounwind == 0 && self.drop_act_may_unwind(&DropAct::Local(li)) {
            let rest: Vec<DropAct> = self.exit_actions(0, 0).into_iter().filter(|a| *a != DropAct::Local(li)).collect();
            self.pad_fixed = Some(if rest.is_empty() { None } else { Some(self.pad_for(&rest)) });
        }
        let yes = self.f.block();
        let join = self.f.block();
        self.term(Term::Branch(f, yes, join));
        self.switch(yes);
        let pl = self.local_place(li);
        let a = self.place_addr(&pl, lt);
        match self.rare.as_ref().and_then(|r| r.field_moved.get(&li)).cloned() {
            Some(entries) => {
                self.drop_tree_top(&entries, a, lt);
                for (_, mf) in &entries {
                    self.emit(Inst::Iconst(*mf, 0));
                }
            }
            None => self.drop_at(a, lt),
        }
        self.pad_fixed = saved;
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
                Some(Res::Local(li)) if self.scratch.foreign[li as usize] && !self.rare.as_ref().is_some_and(|r| r.capture_flag.contains_key(&li)) => Some(self.illegal_capture_move(li)),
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
        let existing = self.rare.as_ref().and_then(|r| r.field_moved.get(&li)).and_then(|v| v.iter().find(|x| x.0 == path).map(|x| x.1));
        let f = match existing {
            Some(f) => f,
            None => {
                let f = self.new_drop_flag(|| FlagOf::LocalPart(li, path.to_vec()));
                self.rare_mut().field_moved.entry(li).or_default().push((path.to_vec(), f));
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
        let outer = match self.pad_fixed {
            None if self.nounwind == 0 && self.dead_blk != Some(self.cur) => self.unwind_target(),
            fixed => fixed.flatten(),
        };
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
                let call = self.f.ops.call(c, args, []);
                self.emit(call);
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
                let call = self.f.ops.call(c, args, []);
                self.emit(call);
                self.pad_fixed = saved;
            }
            None => {
                self.nounwind += 1;
                let call = self.f.ops.call(c, args, []);
                self.emit(call);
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
        let mut i = self.scratch.scope_marks.len();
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
            let is_guard = |x: &(VReg, TyId, Option<VReg>)| x.2.map_or(false, |f| self.scratch.guard_flags.binary_search(&f.0).is_ok());
            for x in self.scratch.stmt_temps[a..b].iter().rev() {
                if is_guard(x) {
                    acts.push(DropAct::Temp(x.0, x.1, x.2));
                }
            }
            for x in self.scratch.stmt_temps[a..b].iter().rev() {
                if !is_guard(x) {
                    acts.push(DropAct::Temp(x.0, x.1, x.2));
                }
            }
        };
        let mut upper = self.scratch.stmt_temps.len();
        let mut carried: Vec<(usize, usize)> = Vec::new();
        let mut i = self.scratch.scope_marks.len();
        while i > scope_from {
            i -= 1;
            let mark = self.scratch.scope_marks[i].stmt.max(temps_from);
            for (a, b) in std::mem::take(&mut carried) {
                temps(&mut acts, a, b);
            }
            if mark < upper {
                let tail = self.scratch.scope_marks[i].tail.filter(|t| *t >= mark && *t < upper);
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

    /// Whether running `a` can unwind: a value partly moved out is not told apart.
    pub(super) fn drop_act_may_unwind(&self, a: &DropAct) -> bool {
        let rare = self.rare.as_ref();
        match *a {
            DropAct::Local(li) => rare.is_some_and(|r| r.field_moved.contains_key(&li)) || self.u.drop_may_unwind(self.monomorphize(self.b.locals[li as usize].ty)),
            DropAct::Temp(_, t, f) => f.is_some_and(|f| rare.is_some_and(|r| r.temp_moved.contains_key(&f.0))) || self.u.drop_may_unwind(t),
        }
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
    pub(super) fn drop_act_key(&self, a: &DropAct, k: &mut Vec<u64>) {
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
                if let Some(es) = self.rare.as_ref().and_then(|r| r.field_moved.get(&li)) {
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
                if let Some(es) = f.and_then(|f| self.rare.as_ref().and_then(|r| r.temp_moved.get(&f.0))) {
                    for (p, m) in es {
                        k.push(0x8000_0000_0000_0000 | m.0 as u64);
                        k.extend(p.iter().map(|(x, y)| ((*x as u64) << 32) | *y as u64));
                    }
                }
            }
        }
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
        self.scratch.scope_temps.insert(end, x);
        self.scratch.scope_temp_pos.insert(end, pos);
        for mark in &mut self.scratch.scope_marks[d + 1..] { mark.temps += 1; }
    }

    /// The drops of scope `i`'s locals and scope temporaries, last declared first.
    pub(super) fn scope_drop_acts(&self, i: usize, acts: &mut Vec<DropAct>) {
        let locals = &self.scratch.scope_locals[self.scope_local_range(i)];
        let range = self.scope_temp_range(i);
        let ts = &self.scratch.scope_temps[range.clone()];
        let pos = &self.scratch.scope_temp_pos[range];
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
        let start = |i| self.scratch.scope_marks.get(i).map_or(self.scratch.scope_locals.len(), |m: &ScopeMark| m.locals as usize);
        start(d)..start(d + 1)
    }

    pub(super) fn scope_temp_range(&self, d: usize) -> std::ops::Range<usize> {
        let start = |i| self.scratch.scope_marks.get(i).map_or(self.scratch.scope_temps.len(), |m: &ScopeMark| m.temps as usize);
        start(d)..start(d + 1)
    }

    pub(super) fn push_scope(&mut self) {
        let s = &mut *self.scratch;
        s.scope_marks.push(ScopeMark {
            locals: u32::try_from(s.scope_locals.len()).expect("local index"),
            temps: u32::try_from(s.scope_temps.len()).expect("temporary index"),
            stmt: s.stmt_temps.len(),
            sd: s.sd.len(),
            tail: None,
        });
    }

    pub(super) fn truncate_scopes(&mut self, depth: usize) {
        let s = &mut *self.scratch;
        if let Some(mark) = s.scope_marks.get(depth) {
            s.scope_locals.truncate(mark.locals as usize);
            s.scope_temps.truncate(mark.temps as usize);
            s.scope_temp_pos.truncate(mark.temps as usize);
            s.scope_marks.truncate(depth);
        }
    }

    pub(super) fn pop_scope(&mut self) {
        let depth = self.scratch.scope_marks.len() - 1;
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
        let fs: Vec<VReg> = self.scratch.scope_temps[self.scope_temp_range(d)].iter().filter_map(|x| x.2).collect();
        for f in fs {
            self.emit(Inst::Iconst(f, 0));
        }
    }

    pub(super) fn drop_stmt_temps_here(&mut self, mark: usize) {
        let ts: Vec<(VReg, TyId, Option<VReg>)> = self.scratch.stmt_temps.get(mark..).map(|x| x.to_vec()).unwrap_or_default();
        for (a, t, f) in ts.into_iter().rev() {
            if let Some(f) = f {
                self.drop_flagged_temp(a, t, f);
                self.emit(Inst::Iconst(f, 0));
            }
        }
    }

    pub(super) fn drop_stmt_temps_from(&mut self, mark: usize) {
        if mark >= self.scratch.stmt_temps.len() {
            return;
        }
        let ts = self.scratch.stmt_temps.split_off(mark);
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
                    let outer = self.unwind_target();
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
                let call = self.f.ops.call(Callee::Indirect(fp), [p], []);
                self.emit(call);
                self.goto(join);
                self.switch(join);
            }
            TyKind::Adt(d, _, _) => {
                if self.u.tcx.adts.get(&d).is_none_or(|a| a.is_enum || a.is_union) { return; }
                // the type's own Drop first, then the fields (the tail last)
                let mut dtor = None;
                if let (Some(d), Some(td)) = (self.u.tcx.adt_destructor(d), self.u.tcx.lang_items.get(LangItem::Drop)) {
                    let trait_ref = relax_types::next_solver::TraitRef::new(&self.u.tcx.tys, td, &[relax_types::consts::GenericArg::Type(t)]);
                    let selected = self.u.tcx.codegen_select_candidate(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), trait_ref.clone()).unwrap_or_else(|error| panic!("established destructor dispatch failed for {trait_ref:?}: {error:?}"));
                    let relax_types::next_solver::select::ImplSource::UserDefined { args, .. } = selected else { panic!("destructor without impl") };
                    let mut iargs = Vec::new();
                    for &arg in self.u.tcx.tys.list(args) { match arg {
                        relax_types::consts::GenericArg::Type(t) => iargs.push(t),
                        relax_types::consts::GenericArg::Const(c) => iargs.push(self.u.tcx.tys.intern(TyKind::Const(c))),
                        relax_types::consts::GenericArg::Lifetime(_) => {},
                    } }
                    dtor = Some(self.u.fn_id(FnKey::Inst(d.did, iargs)));
                }
                // rustc drop_ladder: a part that unwinds goes on with the parts after it, then the
                // enclosing unwind edge. Part 0 is the destructor, part k the field k - 1.
                let fields = self.struct_field_tys(t);
                let on = self.unwind_on() && self.nounwind == 0 && self.dead_blk != Some(self.cur);
                let mut unwinds = vec![on && dtor.is_some() && self.u.drop_may_unwind(t)];
                unwinds.extend(fields.iter().map(|&ft| on && self.u.drop_may_unwind(ft)));
                let mut pads = vec![None; unwinds.len()];
                if let Some(first) = unwinds.iter().position(|&x| x) {
                    let (cur, pos) = (self.cur, self.pos);
                    let mut next = self.unwind_target();
                    for k in (first..pads.len()).rev() {
                        pads[k] = next;
                        if k > first && self.needs_drop_glue(fields[k - 1]) {
                            let pad = self.f.block();
                            self.switch(pad);
                            self.nounwind += 1;
                            self.drop_unsized_part(p, len, t, dtor, k);
                            self.nounwind -= 1;
                            self.term(next.map_or(Term::Resume, Term::Jump));
                            next = Some(pad);
                        }
                    }
                    self.cur = cur;
                    self.pos = pos;
                }
                let saved = self.pad_fixed;
                for k in 0..pads.len() {
                    self.pad_fixed = Some(pads[k]);
                    self.nounwind += !unwinds[k] as u32;
                    self.drop_unsized_part(p, len, t, dtor, k);
                    self.nounwind -= !unwinds[k] as u32;
                }
                self.pad_fixed = saved;
            }
            _ => {}
        }
    }

    /// Part `k` of `drop_unsized` of a struct: its destructor `dtor` (0) or its field `k - 1`.
    fn drop_unsized_part(&mut self, p: VReg, len: VReg, t: TyId, dtor: Option<u32>, k: usize) {
        let Some(fi) = k.checked_sub(1) else {
            if let Some(id) = dtor {
                // `&mut self` of an unsized type: (data, metadata)
                let call = self.f.ops.call(Callee::Fn(id), [p, len], []);
                self.emit(call);
            }
            return;
        };
        // Project through the fat pointer: a dyn tail's offset must
        // be rounded to its vtable alignment, just like a field read.
        let (field, ft) = self.project(&Place::Regs(SmallVRegs::pair(p, len)), t, 0, fi as u32);
        let ptr = self.ref_to_place(&field, ft);
        if self.unsized_ty(ft) {
            self.drop_unsized(ptr[0], ptr[1], ft);
        } else {
            self.drop_at(ptr[0], ft);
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

    /// `may_exit`, or the operand may unwind: a call, a macro, an index, an overloaded operator or
    /// `Deref` (rustc's operand temps drop on the unwind edge of a later operand's call too:
    /// `f(s, g())` with g panicking drops s).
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
        (lo < hi && src[lo..hi].iter().any(|c| matches!(c, b'(' | b'[' | b'!'))) || self.calls_operator(e)
    }

    /// Whether `e` runs an overloaded operator or `Deref`, calls its source text does not show
    /// (`*proxy`, `proxy.field`, `a + b`). A Box's own deref is no call.
    fn calls_operator(&self, e: ExprId) -> bool {
        use crate::typeck::adjustments::Adjust;
        use relax_types::ast_visit::{walk_expr, Visitor};
        struct Calls<'l, 'a, F> {
            ast: &'a Ast,
            at: &'l F,
            found: bool,
        }
        impl<'a, F: Fn(u32) -> bool> Visitor<'a> for Calls<'_, 'a, F> {
            fn ast(&self) -> &'a Ast {
                self.ast
            }
            fn expr(&mut self, e: ExprId) {
                self.found = self.found || (self.at)(e.0);
                if !self.found {
                    walk_expr(self, e);
                }
            }
        }
        let at = |e: u32| self.b.binops.contains_key(&e)
            || self.b.adjustments.get(&e).is_some_and(|a| a.operand.iter().chain(a.value.iter()).any(|s| match s.kind {
                Adjust::Deref(Some((_, args))) => self.mono_list(args).first().is_none_or(|&t| self.box_inner(t).is_none()),
                _ => false,
            }));
        let mut v = Calls { ast: self.ast(), at: &at, found: false };
        v.expr(e);
        v.found
    }

    pub(super) fn unwind_on(&self) -> bool {
        let options = &self.u.prog.session.options;
            !(!options.unwind)
    }

    /// An operand already evaluated while later ones may still exit early (`f(a(), b()?)`):
    /// kept in memory with a drop flag so the exit drops it (rustc drops the evaluated
    /// operands); `unguard` clears the flags once the operands are consumed.
    pub(super) fn guard_operand(&mut self, rest: &[ExprId], v: Val, t: TyId, guards: &mut Vec<VReg>) -> Val {
        if rest.is_empty() || !self.needs_drop_glue(t) || !rest.iter().any(|x| self.may_exit_or_unwind(*x)) {
            return v;
        }
        let pl = self.val_to_place(v);
        let a = self.place_addr(&pl, t);
        let f = self.new_drop_flag(|| FlagOf::Guard(a, t));
        self.emit(Inst::Iconst(f, 1));
        self.scratch.stmt_temps.push((a, t, Some(f)));
        debug_assert!(self.scratch.guard_flags.last().is_none_or(|&last| last < f.0));
        self.scratch.guard_flags.push(f.0);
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
        let existing = self.rare.as_ref().and_then(|r| r.temp_moved.get(&f.0)).and_then(|v| v.iter().find(|x| x.0 == path).map(|x| x.1));
        let mf = match existing {
            Some(m) => m,
            None => {
                let m = self.new_drop_flag(|| FlagOf::TempPart(f, path.to_vec()));
                self.rare_mut().temp_moved.entry(f.0).or_default().push((path.to_vec(), m));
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
        match self.rare.as_ref().and_then(|r| r.temp_moved.get(&f.0)).cloned() {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Each case panics in a drop below a frame that still owns `Log`s: digit 9 is the panicking
    /// drop, the others what unwinding must still drop, in rustc's order.
    const UNWINDS: &str = r#"
use std::cell::Cell;
use std::mem::ManuallyDrop;
use std::panic::{catch_unwind, AssertUnwindSafe};
thread_local! { static LOG: Cell<usize> = Cell::new(0); }
fn note(d: usize) { LOG.with(|l| l.set(l.get() * 10 + d)); }
struct Log(usize);
impl Drop for Log { fn drop(&mut self) { note(self.0); } }
struct Bomb;
impl Drop for Bomb { fn drop(&mut self) { note(9); panic!("drop"); } }
struct Steps(u32);
impl Iterator for Steps { type Item = u32; fn next(&mut self) -> Option<u32> { None } }
impl Drop for Steps { fn drop(&mut self) { note(9); panic!("iterator"); } }
struct Tail<T: ?Sized> { a: Bomb, b: Log, t: T }
struct Late<T: ?Sized> { a: Log, t: T }
trait Any {}
impl Any for Bomb {}
impl Any for Log {}
struct Two { a: Bomb, b: u32 }
fn two() -> (Bomb, u32) { (Bomb, 1) }
#[inline(never)] fn either(n: u32) -> Result<u32, Bomb> { if n == 0 { Ok(1) } else { Err(Bomb) } }
fn caught(f: impl FnOnce()) -> usize {
    let r = catch_unwind(AssertUnwindSafe(f));
    LOG.with(|l| l.replace(0)) * 10 + r.is_err() as usize
}
pub fn values(out: &mut [usize; 14]) {
    out[0] = caught(|| { let _g = Log(1); let _b = Bomb; let _c = Log(2); });
    out[1] = caught(|| { let _g = Log(1); for _ in Steps(0) {} });
    out[2] = caught(|| { let _g = Log(1); let x; (_, x) = two(); note(x as usize); });
    out[3] = caught(|| { let _g = Log(1); let x; Two { b: x, .. } = Two { a: Bomb, b: 1 }; note(x as usize); });
    out[4] = caught(|| { let _g = Log(1); let Ok(_x) = either(out.len() as u32) else { note(3); return }; });
    out[5] = caught(|| { let _g = Log(1); let b: Box<Tail<dyn Any>> = Box::new(Tail { a: Bomb, b: Log(2), t: Log(3) }); drop(b); });
    out[6] = caught(|| { let _g = Log(1); let b: Box<Late<dyn Any>> = Box::new(Late { a: Log(2), t: Bomb }); drop(b); });
    out[7] = caught(|| {
        let _g = Log(1);
        let mut v = ManuallyDrop::new(Tail { a: Bomb, b: Log(2), t: [Log(3), Log(4)] });
        let p: *mut Tail<[Log]> = &mut *v;
        unsafe { std::ptr::drop_in_place(p) }
    });
    out[8] = caught(|| { let _g = Log(1); let mut x = Some(Bomb); let _c = Log(2); x = None; note(x.is_some() as usize); });
    out[9] = caught(|| { let _g = Log(1); let v = (Bomb, Log(2), Log(3)); let _kept = v.2; let _d = Log(4); });
    // no drop runs twice when nothing panics
    out[10] = caught(|| { let _g = Log(1); let mut x = Log(2); for k in 3..5 { x = Log(k); } let _y = x; });
    out[11] = caught(|| {
        let _g = Log(1);
        let b: Box<Late<dyn Any>> = Box::new(Late { a: Log(2), t: Log(3) });
        drop(b);
        let (_, _x) = (Log(4), Log(5));
    });
    // the frames above the panic, and a panic caught while another unwinds
    out[12] = caught(|| { let _g = Log(1); let _h = Outer; two().1.min(2); });
    out[13] = LOG.with(|l| l.get());
}
struct Outer;
impl Drop for Outer { fn drop(&mut self) { note(caught_inside()); } }
fn caught_inside() -> usize {
    let r = catch_unwind(|| { let _g = Log(5); let _b = Bomb; });
    2 + r.is_err() as usize
}
"#;

    /// Each case panics below calls whose callee the caller cannot see through: digit 9 is the
    /// panic, the others the guards of the frames it leaves.
    const CALLS: &str = r#"
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
thread_local! { static LOG: Cell<usize> = Cell::new(0); }
fn note(d: usize) { LOG.with(|l| l.set(l.get() * 10 + d)); }
struct Log(usize);
impl Drop for Log { fn drop(&mut self) { note(self.0); } }
trait Act { fn act(&self, n: u32) -> u32; }
struct Calm;
struct Wild;
impl Act for Calm { fn act(&self, n: u32) -> u32 { n + 1 } }
impl Act for Wild { fn act(&self, n: u32) -> u32 { let _w = Log(4); boom(n) } }
#[inline(never)] fn boom(n: u32) -> u32 { if n < 100 { note(9); panic!("call") } n }
#[inline(never)] fn calm(n: u32) -> u32 { n }
#[inline(never)] fn pick(wild: bool) -> fn(u32) -> u32 { if wild { boom } else { calm } }
#[inline(never)] fn object(wild: bool) -> Box<dyn Act> { if wild { Box::new(Wild) } else { Box::new(Calm) } }
#[inline(never)] fn even(n: u32, end: fn(u32) -> u32) -> u32 { let _e = Log(2); if n == 0 { end(n) } else { odd(n - 1, end) } }
#[inline(never)] fn odd(n: u32, end: fn(u32) -> u32) -> u32 { let _o = Log(3); if n == 0 { end(n) } else { even(n - 1, end) } }
#[inline(never)] fn spin(n: u32) -> u32 { let _s = Log(5); if n == 0 { 0 } else { spin(n - 1) + 1 } }
fn caught(f: impl FnOnce() -> u32) -> usize {
    let r = catch_unwind(AssertUnwindSafe(f));
    LOG.with(|l| l.replace(0)) * 10 + r.is_err() as usize
}
pub fn values(out: &mut [usize; 14]) {
    let none: Option<u32> = if out.len() == 14 { None } else { Some(1) };
    out[0] = caught(|| { let _g = Log(1); pick(true)(1) });
    out[1] = caught(|| { let _g = Log(1); pick(false)(1) });
    out[2] = caught(|| { let _g = Log(1); let o = object(true); let _h = Log(2); o.act(1) });
    out[3] = caught(|| { let _g = Log(1); let o = object(false); let _h = Log(2); o.act(1) });
    out[4] = caught(|| { let _g = Log(1); even(3, pick(true)) });
    out[5] = caught(|| { let _g = Log(1); even(3, pick(false)) });
    out[6] = caught(|| { let _g = Log(1); spin(2) });
    // through std's frames, into it and back out of it
    out[7] = caught(|| { let _g = Log(1); let mut v = vec![Log(2), Log(3)]; v.retain(|x| boom(x.0 as u32) == 0); 0 });
    out[8] = caught(|| { let _g = Log(1); let mut v = [3u32, 1, 2]; v.sort_by(|a, b| boom(*a).cmp(b)); v[0] });
    out[9] = caught(|| { let _g = Log(1); let v: Vec<Log> = (2..5).map(|k| if k == 4 { boom(4); Log(k) } else { Log(k) }).collect(); v.len() as u32 });
    out[10] = caught(|| { let _g = Log(1); let _h = Log(2); none.unwrap() });
    out[11] = caught(|| { let _g = Log(1); let v = vec![Log(2)]; v[none.map_or(1, |x| x as usize - 1)].0 as u32 });
    out[12] = caught(|| { let _g = Log(1); let c: Box<dyn Fn(u32) -> u32> = Box::new(|n| { let _c = Log(6); boom(n) }); c(1) });
    out[13] = caught(|| { let _g = Log(1); let r = std::cell::RefCell::new(Log(2)); let _b = r.borrow_mut(); let n = r.borrow().0; n as u32 });
}
"#;

    /// What a closure, and a struct update's base, still owns when a drop or the base panics:
    /// digit 9 is the panic.
    const REST: &str = r#"
use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
thread_local! { static LOG: Cell<usize> = Cell::new(0); }
fn note(d: usize) { LOG.with(|l| l.set(l.get() * 10 + d)); }
struct Log(usize);
impl Drop for Log { fn drop(&mut self) { note(self.0); } }
struct Fuse(bool);
impl Drop for Fuse { fn drop(&mut self) { if self.0 { note(9); panic!("drop") } note(8); } }
struct Parts { a: Log, b: Fuse, c: Log, n: usize }
struct Outer { p: Parts, d: Log }
struct Whole { n: usize, m: usize }
impl Drop for Whole { fn drop(&mut self) { note(self.n); } }
#[inline(never)] fn parts(lit: bool) -> Parts { Parts { a: Log(6), b: Fuse(lit), c: Log(7), n: 4 } }
#[inline(never)] fn stop(on: bool) -> Parts { if on { note(9); panic!("base") } parts(false) }
fn early(go: bool) -> Option<Parts> { let x = if go { None } else { Some(parts(false)) }; Some(Parts { a: Log(2), ..x? }) }
fn see(p: &Parts) -> usize { p.a.0 + p.c.0 + p.n }
fn caught(f: impl FnOnce()) -> usize {
    let r = catch_unwind(AssertUnwindSafe(f));
    LOG.with(|l| l.replace(0)) * 10 + r.is_err() as usize
}
pub fn values(out: &mut [usize; 14]) {
    // a closure's captures after the one whose drop panics
    out[0] = caught(|| { let _g = Log(1); let (b, c, d) = (Fuse(true), Log(2), Log(3)); drop(move || see_all(&b, &c, &d)); });
    out[1] = caught(|| { let _g = Log(1); let (b, c, d) = (Log(2), Fuse(true), Log(3)); let f: Box<dyn Fn()> = Box::new(move || see_all(&c, &b, &d)); drop(f); });
    out[2] = caught(|| { let _g = Log(1); let (b, c, d) = (Fuse(true), Log(2), Log(3)); let f: Box<dyn FnOnce(bool)> = Box::new(move |k| { if k { drop(b); } see_all(&Fuse(false), &c, &d); drop(c); }); drop(f); });
    out[3] = caught(|| { let _g = Log(1); let (b, c, d) = (Log(2), Fuse(true), Log(3)); let f = move |k: bool| { if k { drop(b); } see_all(&c, &d, &d); drop(d); }; f(true); });
    // what a struct update leaves of its base, and the values given while the base is made
    out[4] = caught(|| { let _g = Log(1); let n = Parts { a: Log(2), b: Fuse(false), ..parts(true) }; note(see(&n) % 10); });
    out[5] = caught(|| { let _g = Log(1); let n = Parts { c: Log(2), a: Log(3), ..parts(false) }; note(see(&n) % 10); });
    out[6] = caught(|| { let _g = Log(1); let n = Parts { c: Log(2), b: Fuse(false), a: Log(3), ..parts(true) }; note(see(&n) % 10); });
    out[7] = caught(|| { let _g = Log(1); let n = Parts { a: Log(2), c: Log(3), ..stop(true) }; note(see(&n) % 10); });
    out[8] = caught(|| { let _g = Log(1); let n = Parts { a: Log(2), ..Outer { p: parts(false), d: Log(5) }.p }; note(see(&n) % 10); });
    out[9] = caught(|| { let _g = Log(1); let n = Parts { a: Log(2), ..*Box::new(parts(false)) }; note(see(&n) % 10); });
    out[10] = caught(|| { let _g = Log(1); let n = Whole { n: 2, ..Whole { n: 5, m: 1 } }; note(n.m); });
    out[11] = caught(|| { let _g = Log(1); let x = early(out.len() == 14); note(x.is_none() as usize); });
    out[12] = caught(|| { let _g = Log(1); let x = parts(false); let n = Parts { a: Log(2), ..x }; note(see(&n) % 10); });
    out[13] = caught(|| { let _g = Log(1); let n = Parts { a: Log(2), b: Fuse(false), c: Log(3), ..[parts(false), parts(false)][1] }; note(see(&n) % 10); });
}
fn see_all<A, B, C>(_: &A, _: &B, _: &C) {}
"#;

    /// Values owned through a Box inside a temporary, calls the source does not show, and captures
    /// out of a packed struct: digit 9 is a panic, 0 a destructor given a misaligned value.
    const OWNED: &str = r#"
use std::cell::Cell;
use std::ops::{Add, Deref};
use std::panic::{catch_unwind, AssertUnwindSafe};
thread_local! { static LOG: Cell<usize> = Cell::new(0); }
fn note(d: usize) { LOG.with(|l| l.set(l.get() * 10 + d)); }
#[inline(never)] fn aligned(at: usize) -> bool { at % 8 == 0 }
struct Log(usize);
impl Drop for Log { fn drop(&mut self) { note(if aligned(self as *const Log as usize) { self.0 } else { 0 }); } }
struct Fuse(usize);
impl Drop for Fuse { fn drop(&mut self) { note(if aligned(self as *const Fuse as usize) { 8 } else { 0 }); if self.0 == 9 { note(9); panic!("drop") } } }
struct Parts { a: Log, b: Fuse, c: Log, n: usize }
struct Outer { p: Parts, d: Log }
struct Given { g: Option<Log>, n: usize }
struct Plain { g: Log, n: usize }
struct Proxy(Plain, bool);
impl Deref for Proxy { type Target = Plain; fn deref(&self) -> &Plain { if self.1 { note(9); panic!("deref") } &self.0 } }
struct Num(usize);
impl Add for &Num { type Output = usize; fn add(self, o: &Num) -> usize { if self.0 == o.0 { note(9); panic!("add") } self.0 } }
#[repr(C, packed)] struct Tight { x: u8, a: Log, b: Fuse, c: Log }
#[inline(never)] fn parts(f: usize) -> Parts { Parts { a: Log(6), b: Fuse(f), c: Log(7), n: 4 } }
#[inline(never)] fn pair(f: usize) -> (Box<Parts>, Log) { (Box::new(parts(f)), Log(5)) }
#[inline(never)] fn one() -> (Box<Parts>,) { (Box::new(parts(0)),) }
#[inline(never)] fn tight(f: usize) -> Tight { Tight { x: 1, a: Log(2), b: Fuse(f), c: Log(3) } }
fn see(p: &Parts) -> usize { p.a.0 + p.c.0 + p.n }
fn caught(f: impl FnOnce()) -> usize {
    let r = catch_unwind(AssertUnwindSafe(f));
    LOG.with(|l| l.replace(0)) * 10 + r.is_err() as usize
}
pub fn values(out: &mut [usize; 14]) {
    // out of a Box that a temporary holds, or that is one
    out[0] = caught(|| { let _g = Log(1); let n = Parts { a: Log(2), ..*one().0 }; note(see(&n) % 10); });
    out[1] = caught(|| { let _g = Log(1); let n = Parts { a: Log(2), b: Fuse(0), ..*pair(9).0 }; note(see(&n) % 10); });
    out[2] = caught(|| { let _g = Log(1); let n = Parts { a: Log(2), ..Box::new(Outer { p: parts(0), d: Log(5) }).p }; note(see(&n) % 10); });
    out[3] = caught(|| { let _g = Log(1); let n = Parts { c: Log(2), b: Fuse(0), ..Box::new(Outer { p: parts(9), d: Log(5) }).p }; note(see(&n) % 10); });
    out[4] = caught(|| { let _g = Log(1); let c = Box::new(Outer { p: parts(0), d: Log(5) }).p.c; note(c.0 + 1); });
    out[5] = caught(|| { let _g = Log(1); let p = *pair(0).0; note(p.n); });
    out[6] = caught(|| { let _g = Log(1); let Parts { a, .. } = *pair(0).0; note(a.0 - 2); });
    out[7] = caught(|| { let _g = Log(1); match *pair(0).0 { Parts { c, .. } => note(c.0 - 3) } });
    // a value given, then a Deref or an operator that panics
    out[8] = caught(|| { let p = Proxy(Plain { g: Log(1), n: 3 }, true); let n = Plain { g: Log(2), ..*p }; note(n.n); });
    out[9] = caught(|| { let p = Proxy(Plain { g: Log(1), n: 3 }, true); let n = Given { g: Some(Log(2)), n: p.n }; note(n.n + n.g.is_some() as usize); });
    out[10] = caught(|| { let (_g, x, y) = (Log(1), &Num(3), &Num(3)); let n = Plain { g: Log(2), n: x + y }; note(n.n + n.g.0); });
    // captures out of a packed struct (its `x` too would capture the whole of it)
    out[11] = caught(|| { let _g = Log(1); let t = tight(0); drop(move || { let _x = (t.a, t.b, t.c); }); });
    out[12] = caught(|| { let _g = Log(1); let t = tight(9); drop(move || { let _x = (t.a, t.b, t.c); }); });
    out[13] = caught(|| { let _g = Log(1); let t = tight(0); let f = move |k: bool| { if k { note(4); panic!("body") } let _x = (t.a, t.c); }; f(true); });
}
"#;

    /// Values moved out of a temporary and thrown away, and literals whose later operand panics
    /// in a call the source does not show: digits as in `OWNED`.
    const THROWN: &str = r#"
use std::cell::Cell;
use std::ops::{Add, Deref};
use std::panic::{catch_unwind, AssertUnwindSafe};
thread_local! { static LOG: Cell<usize> = Cell::new(0); }
fn note(d: usize) { LOG.with(|l| l.set(l.get() * 10 + d)); }
#[inline(never)] fn aligned(at: usize) -> bool { at % 8 == 0 }
struct Log(usize);
impl Drop for Log { fn drop(&mut self) { note(if aligned(self as *const Log as usize) { self.0 } else { 0 }); } }
struct Fuse(usize);
impl Drop for Fuse { fn drop(&mut self) { note(if aligned(self as *const Fuse as usize) { 8 } else { 0 }); if self.0 == 9 { note(9); panic!("drop") } } }
struct Parts { a: Log, b: Fuse, c: Log }
struct Plain { g: Log, n: usize }
struct Proxy(Plain, bool);
impl Deref for Proxy { type Target = Plain; fn deref(&self) -> &Plain { if self.1 { note(9); panic!("deref") } &self.0 } }
struct Num(usize);
impl Add for &Num { type Output = usize; fn add(self, o: &Num) -> usize { if self.0 == o.0 { note(9); panic!("add") } self.0 } }
#[repr(C, packed)] struct Tight { x: u8, a: Log, b: Fuse, n: usize }
#[inline(never)] fn parts(f: usize) -> Parts { Parts { a: Log(6), b: Fuse(f), c: Log(7) } }
#[inline(never)] fn pair(f: usize) -> (Box<Parts>, Log) { (Box::new(parts(f)), Log(5)) }
#[inline(never)] fn proxy(on: bool) -> Proxy { Proxy(Plain { g: Log(4), n: 3 }, on) }
#[inline(never)] fn sink<T>(_a: Log, _t: T) { note(3); }
fn caught(f: impl FnOnce()) -> usize {
    let r = catch_unwind(AssertUnwindSafe(f));
    LOG.with(|l| l.replace(0)) * 10 + r.is_err() as usize
}
pub fn values(out: &mut [usize; 14]) {
    // moved out of a temporary and thrown away
    out[0] = caught(|| { let _g = Log(1); *pair(0).0; note(2); });
    out[1] = caught(|| { let _g = Log(1); *pair(9).0; note(2); });
    out[2] = caught(|| { let _g = Log(1); pair(0).1; note(2); });
    out[3] = caught(|| { let _g = Log(1); *Box::new(parts(0)); note(2); });
    out[4] = caught(|| { let _g = Log(1); *Box::new(parts(9)); note(2); });
    out[5] = caught(|| { let _g = Log(1); (*pair(0).0).b; note(2); });
    out[6] = caught(|| { let _g = Log(1); pair(9).0.b; note(2); });
    // a packed struct's fields given, then a Deref or an operator that panics, or does not
    out[7] = caught(|| { let p = proxy(true); let t = Tight { x: 1, a: Log(2), b: Fuse(0), n: p.n }; note(t.x as usize); });
    out[8] = caught(|| { let (_g, x, y) = (Log(1), &Num(3), &Num(3)); let t = Tight { x: 1, b: Fuse(0), a: Log(2), n: x + y }; note(t.x as usize); });
    out[9] = caught(|| { let p = proxy(false); let t = Tight { x: 1, a: Log(2), b: Fuse(0), n: p.n }; note(t.n); });
    // a literal's operands drop before those of the call around it
    out[10] = caught(|| { let p = proxy(true); sink(Log(1), Plain { g: Log(2), n: p.n }); });
    out[11] = caught(|| { let p = proxy(true); sink(Log(1), Tight { x: 1, a: Log(2), b: Fuse(0), n: p.n }); });
    out[12] = caught(|| { let p = proxy(true); sink(Log(1), [Log(2), Log(p.n)]); });
    out[13] = caught(|| { let p = proxy(false); sink(Log(1), Plain { g: Log(2), n: p.n }); });
}
"#;

    fn unit(src: &str, name: &str) -> (Box<Unit>, u32) {
        crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
        std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
        crate::borrowck::lazy::disable_gandalf();
        let dir = std::env::temp_dir().join(format!("relax-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("lib.rs");
        std::fs::write(&path, src).unwrap();
        let (prog, core, krate) = crate::load_with_std(&std::sync::Arc::new(crate::Session::default()), path.to_str().unwrap(), name, false).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
        let mut tcx = crate::tcx::Tcx::new();
        tcx.collect(&prog);
        (Unit::new(prog, tcx, core), krate)
    }

    fn slot(u: &mut Unit, krate: u32, name: &str) -> u32 {
        let def = (0..u.prog.defs.len() as u32).map(crate::program::DefId).find(|&d| u.prog.def(d).krate == krate && u.prog.name(d) == name).unwrap();
        crate::owner::call(crate::owner::Class::Program, || u.fn_id(FnKey::Inst(def, vec![])))
    }

    /// What `values` of `src` writes, and once more when every fn of the program with code of its
    /// own (not only copies in its callers) is built again at O3.
    fn values_at_both(src: &str, name: &str) -> [[usize; 14]; 2] {
        let (mut u, krate) = unit(src, name);
        let id = slot(&mut u, krate, "values");
        let up = &mut *u as *mut Unit;
        let run = || {
            let mut out = [usize::MAX; 14];
            let entry = crate::owner::call(crate::owner::Class::Program, || unsafe { (*up).entry(id) });
            unsafe { crate::jit::call_jit(up, entry, &mut out as *mut _ as u64) }.map_err(|p| p.message).unwrap();
            out
        };
        let first = run();
        assert!(u.tier1.is_some(), "the fixture needs O3");
        let ran: Vec<u32> = (0..u.fns.len() as u32).filter(|&f| u.fns[f as usize].is_compiled()
            && matches!(u.fns[f as usize].key(), FnKey::Inst(d, args) if args.is_empty() && u.prog.def(*d).krate == krate)).collect();
        assert!(ran.contains(&id));
        let refused: Vec<String> = ran.into_iter().filter(|&f| !unsafe { crate::jit::compile_tier1(up, f) })
            .map(|f| u.fns[f as usize].name().to_string()).collect();
        assert!(refused.is_empty(), "no O3 build of {refused:?}");
        [first, run()]
    }

    #[test]
    fn a_panicking_drop_still_drops_what_its_frames_own() {
        isolated_test!(a_panicking_drop_still_drops_what_its_frames_own);
        // rustc 1.100's values
        let want = [2911, 911, 911, 911, 911, 92311, 2911, 923411, 9211, 439211, 23410, 234510, 995311, 0];
        assert_eq!(values_at_both(UNWINDS, "drop_unwinds"), [want; 2]);
    }

    #[test]
    fn a_panic_drops_every_frame_it_leaves_through_calls_not_seen_through() {
        isolated_test!(a_panic_drops_every_frame_it_leaves_through_calls_not_seen_through);
        // rustc 1.100's values
        let want = [911, 10, 94211, 210, 9323211, 323210, 55510, 92311, 911, 92311, 211, 211, 9611, 211];
        assert_eq!(values_at_both(CALLS, "call_unwinds"), [want; 2]);
    }

    #[test]
    fn a_panic_leaves_no_capture_and_no_update_field_undropped() {
        isolated_test!(a_panic_leaves_no_capture_and_no_update_field_undropped);
        // rustc 1.100's values
        let want = [92311, 92311, 92311, 23911, 6928711, 67938210, 69738211, 93211, 65328710, 6328710, 51210, 2110, 3287610, 687687928310];
        assert_eq!(values_at_both(REST, "rest_unwinds"), [want; 2]);
    }

    #[test]
    fn what_a_temporary_box_or_a_packed_capture_owns_drops_once_and_aligned() {
        isolated_test!(what_a_temporary_box_or_a_packed_capture_owns_drops_once_and_aligned);
        // rustc 1.100's values
        let want = [6328710, 689528711, 65328710, 897568211, 6858710, 5468710, 8754610, 4716850, 9211, 9211, 9211, 28310, 289311, 423811];
        assert_eq!(values_at_both(OWNED, "owned_values"), [want; 2]);
    }

    #[test]
    fn what_a_statement_throws_away_or_a_literal_was_given_drops_once_in_order() {
        isolated_test!(what_a_statement_throws_away_or_a_literal_was_given_drops_once_in_order);
        // rustc 1.100's values
        let want = [6875210, 6897511, 5687210, 687210, 689711, 8675210, 8967511, 98241, 92811, 32840, 92141, 982141, 92141, 32140];
        assert_eq!(values_at_both(THROWN, "thrown_values"), [want; 2]);
    }

    /// A scope whose drops cannot unwind makes no pad; one drop that can makes the pads of the
    /// drops after it, and only those.
    #[test]
    fn only_a_drop_that_can_unwind_makes_pads() {
        isolated_test!(only_a_drop_that_can_unwind_makes_pads);
        let (mut u, krate) = unit(r#"
            pub struct Loud(pub u32);
            impl Drop for Loud { fn drop(&mut self) { if self.0 == 9 { panic!(); } } }
            pub fn quiet(_a: String, _b: Vec<u8>, _c: Box<u32>) {}
            pub fn first(_a: String, _b: Vec<u8>, _c: Loud) {}
            pub fn last(_a: Loud, _b: Vec<u8>, _c: Box<u32>) {}
        "#, "drop_pads");
        for (name, pads) in [("quiet", false), ("first", true), ("last", false)] {
            let id = slot(&mut u, krate, name);
            let up: *mut Unit = &mut *u;
            // SAFETY: the owner holds the pinned unit while it lowers.
            let f = crate::owner::call(crate::owner::Class::Program, || unsafe { crate::jit::source_rir(up, id) }).unwrap();
            f.verify().unwrap();
            let count = |p: &dyn Fn(&Term) -> bool| f.blocks.iter().filter(|b| p(&b.term)).count();
            let (invokes, resumes) = (count(&|t| matches!(t, Term::Invoke(..))), count(&|t| matches!(t, Term::Resume)));
            assert_eq!((invokes, resumes), (pads as usize, pads as usize), "{name}: {}", f.dump());
            let reach = relax_backend::regalloc::reachable(&f);
            let dead = f.blocks.iter().enumerate().filter(|(i, b)| !reach[*i] && b.insts.iter().any(|i| f.ops.as_call(i).is_some())).count();
            assert_eq!(dead, 0, "{name} has a pad nothing unwinds to: {}", f.dump());
        }
    }
}
