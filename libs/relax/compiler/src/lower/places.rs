//! Places: loads and stores, projections, locals, derefs, indexing and slicing.

use super::*;

impl<'a> Lcx<'a> {
    /// Loads a value of type `t` from memory into leaves if it fits in registers.
    pub(super) fn load_val(&mut self, base: VReg, off: i32, t: TyId) -> Val {
        let l = self.layout(t);
        self.load_val_with_layout(base, off, t, l)
    }

    fn load_val_with_layout(&mut self, base: VReg, off: i32, t: TyId, l: &Layout) -> Val {
        match &l.leaves {
            Some(leaves) => {
                let pb = self.pb();
                // an unsigned scalar leaf the niche limits to start..=end (char, bool, enum
                // tags): value ranges decide its niche tests (Func::ranged)
                let rg = l.niche.filter(|n| n.bytes < 8 && n.start <= n.end && (n.start > 0 || n.end < (1u128 << (8 * n.bytes)) - 1));
                let mut v = SmallVRegs::default();
                for lf in leaves {
                    let d = self.f.vreg(lf.cls);
                    self.emit(Inst::Load(lf.mem, d, base, off + lf.off as i32));
                    // every pointer-sized leaf its type keeps from 0 (references, Box, NonNull,
                    // function pointers, each such field of an aggregate: a Vec's buffer
                    // pointer next to its capacity's niche): codegen folds its null tests
                    // (Func::nonnull)
                    if matches!(lf.mem, relax_backend::rir::Mem::Int(n, _) if n as u32 == pb) && self.nonnull_at(t, lf.off, 0) {
                        self.f.mark(d, NONNULL);
                    }
                    if let (Some(n), relax_backend::rir::Mem::Int(b, false)) = (rg, lf.mem) {
                        if n.off == lf.off && n.bytes == b as u32 {
                            self.f.add_range(d, b, n.start as u64, n.end as u64);
                        }
                    }
                    v.push(d);
                }
                Val::L(v)
            }
            None => Val::M(base, off),
        }
    }

    fn last_def_in_block(&self, r: VReg) -> Option<&Inst> {
        self.f.blocks.insts(self.cur as usize).iter().rev().find(|inst| {
            let mut defines = false;
            inst.for_defs(&self.f.ops, |d| defines |= d == r);
            defines
        })
    }

    pub(super) fn const_fill_byte(&self, r: VReg) -> Option<u8> {
        match *self.last_def_in_block(r)? {
            Inst::Iconst(_, k) => Some(k as u8),
            _ => None,
        }
    }

    /// The byte every byte of a repeated element `v` (one scalar leaf of kind `m`, no padding)
    /// holds: the value itself for a byte-sized element, else a constant
    /// whose bytes are all equal (rustc codegen_rvalue Repeat: `const_to_opt_u128` bytes all the
    /// first, or an i8 immediate). None: store per element.
    pub(super) fn repeat_fill_byte(&mut self, v: &Val, m: Mem) -> Option<VReg> {
        let Val::L(regs) = v else { return None };
        if regs.len() != 1 {
            return None;
        }
        let r = regs[0];
        let n = match m {
            Mem::Int(1, _) => return Some(r),
            Mem::Int(n, _) => n as usize,
            Mem::F32 => 4,
            Mem::F64 => 8,
        };
        let bits = match *self.last_def_in_block(r)? {
            Inst::Iconst(_, k) => k as u64,
            Inst::Fconst(_, k, _) => k,
            _ => return None,
        };
        let bytes = bits.to_le_bytes();
        let first = bytes[0];
        if bytes[1..n].iter().any(|&x| x != first) {
            return None;
        }
        Some(self.iconst(first as i64))
    }

    pub(super) fn store_val(&mut self, base: VReg, off: i32, t: TyId, v: Val) {
        let l = self.layout(t);
        self.store_val_with_layout(base, off, l, v);
    }

    pub(super) fn store_val_with_layout(&mut self, base: VReg, off: i32, l: &crate::layout::Layout, v: Val) {
        match v {
            Val::L(regs) => {
                if let Some(leaves) = &l.leaves {
                    for (i, lf) in leaves.iter().enumerate() {
                        if i < regs.len() {
                            self.emit(Inst::Store(lf.mem, base, off + lf.off as i32, regs[i]));
                        }
                    }
                }
            }
            Val::M(src, soff) => {
                let s = self.addr_add(src, soff);
                let d = self.addr_add(base, off);
                if l.size > 0 {
                    self.emit(Inst::Copy(d, s, l.size));
                }
            }
        }
    }

    /// Value as register leaves (loads from memory when needed). A value of the wrong shape
    /// (only after an error, or a lowering bug) is padded so lowering never indexes past it;
    /// a shape bug without an earlier error is reported as one.
    pub(super) fn to_leaves(&mut self, v: Val, t: TyId) -> SmallVRegs {
        let l = self.layout(t);
        self.to_leaves_with_layout(v, t, l)
    }

    pub(super) fn to_leaves_with_layout(&mut self, v: Val, t: TyId, l: &Layout) -> SmallVRegs {
        let mut r = match v {
            Val::L(r) => r,
            Val::M(b, o) => match self.load_val_with_layout(b, o, t, l) {
                Val::L(r) => r,
                Val::M(..) => SmallVRegs::default(),
            },
        };
        if let Some(leaves) = &l.leaves {
            if r.len() < leaves.len() {
                // unreachable code after a diverging expression legitimately has no value
                if self.errors.is_empty() && !self.cur_unreachable() {
                    let ts = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                    self.err(self.pos, format!("internal: value of `{}` has {} parts, expected {} -- Relax bug, report it", ts, r.len(), leaves.len()));
                }
                for lf in &leaves[r.len()..] {
                    let d = self.f.vreg(lf.cls);
                    match lf.cls {
                        Cls::I => self.emit(Inst::Iconst(d, 0)),
                        c => self.emit(Inst::Fconst(d, 0, c == Cls::F64)),
                    }
                    r.push(d);
                }
            }
        }
        r
    }

    pub(super) fn read_place(&mut self, p: &Place, t: TyId) -> Val {
        match p {
            Place::Regs(r) => {
                let mut v = SmallVRegs::default();
                for x in r {
                    let c = self.f.cls(*x);
                    let d = self.f.vreg(c);
                    self.emit(Inst::Mov(d, *x));
                    v.push(d);
                }
                Val::L(v)
            }
            Place::Mem(b, o) => {
                let l = self.layout(t);
                let v = self.load_val_with_layout(*b, *o, t, l);
                if let Val::M(..) = v {
                    // aggregate: copy so later writes to the place do not alias the value
                    let tmp = self.new_slot_for(t);
                    let src = self.addr_add(*b, *o);
                    if l.size > 0 {
                        self.emit(Inst::Copy(tmp, src, l.size));
                    }
                    return Val::M(tmp, 0);
                }
                v
            }
        }
    }

    pub(super) fn write_place(&mut self, p: &Place, t: TyId, v: Val) {
        match p {
            Place::Regs(r) => {
                let src = self.to_leaves(v, t);
                for i in 0..r.len().min(src.len()) {
                    self.emit(Inst::Mov(r[i], src[i]));
                }
            }
            Place::Mem(b, o) => self.store_val(*b, *o, t, v),
        }
    }

    /// `&place` as leaves: the address, or for an unsized place its fat pointer.
    /// The value of const generic parameter `i` in this instance with its type: a scalar keeps
    /// its declared width (an `i8` sign-extended, `i128`/`u128` as two words; bool and char
    /// arguments are not target-usize array lengths).
    pub(super) fn const_param_value(&mut self, i: u32) -> Option<(Val, TyId)> {
        let TyKind::Const(v) = self.b.args.get(i as usize).map(|a| self.kind(*a))? else { return None };
        let value = v.try_to_value(&self.u.tcx.tys).expect("normalized const argument");
        let scalar = value.valtree.try_to_leaf(&self.u.tcx.tys).expect("scalar const argument");
        let bits = scalar.to_bits(scalar.size());
        let val = if self.is_wide(value.ty) {
            Val::L(SmallVRegs::pair(self.iconst(bits as u64 as i64), self.iconst((bits >> 64) as u64 as i64)))
        } else {
            Val::L(SmallVRegs::single(self.iconst(extend_const(bits as i64, self.int_ty(value.ty)))))
        };
        Some((val, value.ty))
    }

    pub(super) fn ref_to_place(&mut self, p: &Place, t: TyId) -> SmallVRegs {
        if self.unsized_ty(t) {
            if let Place::Regs(r) = p {
                return r.clone();
            }
        }
        SmallVRegs::single(self.ref_place_addr(p, t))
    }

    /// Only a fresh projection used for a reference carries the in-bounds promise.
    pub(super) fn ref_place_addr(&mut self, p: &Place, t: TyId) -> VReg {
        match p {
            Place::Mem(b, o) if *o != 0 => {
                let d = self.addr_add(*b, *o);
                self.f.mark(d, NONNULL);
                d
            }
            _ => self.place_addr(p, t),
        }
    }

    /// Address of a place (spilling register places to a fresh slot).
    pub(super) fn place_addr(&mut self, p: &Place, t: TyId) -> VReg {
        match p {
            Place::Mem(b, o) => self.addr_add(*b, *o),
            Place::Regs(r) => {
                let a = self.new_slot_for(t);
                self.store_val(a, 0, t, Val::L(r.clone()));
                a
            }
        }
    }

    pub(super) fn val_to_place(&mut self, v: Val) -> Place {
        match v {
            Val::L(r) => Place::Regs(r),
            Val::M(b, o) => Place::Mem(b, o),
        }
    }

    /// RELAX_FIELD_PROF: one field-access site of the body being lowered (jit.rs field_note).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn field_note(&mut self, t: TyId, adt: &crate::tcx::AdtT, fi: u32, off: u32, fsz: u32, ssz: u32, salign: u32) {
        let prog = &self.u.prog;
        let file = self.b.file as usize;
        let src = &prog.files[file].src;
        let p = (self.pos as usize).min(src.len());
        // the site's line as a byte range of the file (samples of any instruction on it count)
        let lo = src[..p].iter().rposition(|c| *c == b'\n').map_or(0, |x| x + 1);
        let hi = src[p..].iter().position(|c| *c == b'\n').map_or(src.len(), |x| p + x);
        let (line, _) = prog.files[file].line_col(self.pos);
        let fname = adt.variants[0].fields.get(fi as usize).map_or(String::new(), |f| prog.syms.str(f.name).to_string());
        let site = crate::jit::FieldSite {
            func: if (self.cur_fn as usize) < self.u.fns.len() { self.u.fns[self.cur_fn as usize].name().to_string() } else { String::from("?") },
            file: self.b.file,
            line_lo: lo as u32,
            line_hi: hi as u32,
            at: format!("{}:{}", prog.file_paths[file], line),
            ty: crate::typeck::ty_to_string(false, prog, &self.u.tcx, t),
            field: fi,
            fname,
            off,
            size: fsz,
            ssize: ssz,
            salign,
            fixed: adt.repr_c || adt.repr_packed > 0 || adt.repr_int.is_some(),
        };
        crate::jit::field_note(site);
    }

    /// Projection to field `fi` of variant `vi` of a place of type `t`.
    pub(super) fn project(&mut self, p: &Place, t: TyId, vi: u32, fi: u32) -> (Place, TyId) {
        let k = self.kind_ref(t);
        let l = self.layout(t);
        // A memory projection needs only the selected field. In particular, projecting
        // each field of a large struct must not instantiate all its fields each time.
        let u = self.u;
        let field_ty = |i: usize| match k {
            TyKind::Tuple(v) => u.tcx.tys.list(*v)[i],
            TyKind::Closure(..) => u.closure_storage(t).fields[i],
            TyKind::Adt(d, args, _) => u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), *d, vi, i as u32, self.u.tcx.tys.list(*args)),
            _ => u.tcx.tys.error,
        };
        let (fty, off, nfields): (TyId, u32, usize) = match k {
            TyKind::Closure(..) => {
                let storage = u.closure_storage(t);
                (storage.fields[fi as usize], l.fields[fi as usize], storage.fields.len())
            }
            TyKind::Tuple(v) if (fi as usize) < u.tcx.tys.list(*v).len() => (u.tcx.tys.list(*v)[fi as usize], l.fields.get(fi as usize).copied().unwrap_or(0), u.tcx.tys.list(*v).len()),
            // an opaque type of a provided crate (rustc's layout, size only): every way of reaching
            // a field -- `x.f`, a struct pattern, a derived or written impl body -- ends here. A
            // handle struct's field that is the same bytes on both sides (or is itself a handle)
            // is reached at rustc's offset (Unit::provided_handle_field); any other is refused
            // here (provided.rs)
            TyKind::Adt(d, args, _) if self.u.provided_types.contains_key(d) && !self.u.provided_rustc_layout(*d) => {
                let fdef = self.u.tcx.adts.get(d).and_then(|a| a.variants.get(vi as usize)).and_then(|v| v.fields.get(fi as usize).map(|f| (f.name, v.fields.len())));
                let ft = fdef.map(|_| self.u.tcx.field_ty(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), *d, vi, fi, self.u.tcx.tys.list(*args))).unwrap_or(self.u.tcx.tys.unit);
                match (fdef, if vi == 0 { self.u.provided_handle_field(*d, fi, ft) } else { None }) {
                    (Some((_, n)), Some(off)) => (ft, off, n),
                    _ => {
                        let ts = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                        let fs = fdef.map_or(String::new(), |(name, _)| format!(" (`{}: {}`)", self.u.prog.syms.str(name), crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, ft)));
                        let krate = self.u.prog.def(*d).krate;
                        let detail = crate::provided::option_layout_reason(&self.u.prog, &self.u.tcx, ft).map_or(String::new(), |reason| format!(". {reason}"));
                        self.provided_err(krate, format!("a field of `{}`{} is reached from JIT-compiled code (a field access, a pattern or a trait impl's body), but `{}` lives in a provided crate (built by rustc into the loader) and that field's bytes are rustc's alone (only plain data, pointers and the crate's handles are reached at rustc's offsets): call a fn of the crate, or route the impl to rustc's (jit.rs provided_fmt_hash){}", ts, fs, ts, detail));
                        // the fn fails with the error above; lowering goes on over a scratch place of
                        // the field's type so nothing after it trips over a shapeless one
                        let a = self.new_slot_for(ft);
                        return (Place::Mem(a, 0), ft);
                    }
                }
            }
            TyKind::Adt(d, _, _) => {
                let adt = self.u.tcx.adts.get(d).unwrap();
                let var = &adt.variants[vi as usize];
                let ft = var.fields.get(fi as usize).map(|_| field_ty(fi as usize));
                let off = if adt.is_enum {
                    l.variant_fields.get(vi as usize).and_then(|v| v.get(fi as usize)).copied()
                } else if adt.is_union {
                    Some(0)
                } else {
                    l.fields.get(fi as usize).copied()
                };
                // RELAX_FIELD_PROF: a struct field reached through memory, for the hot-field
                // layout measurement (jit.rs field_note)
                if !adt.is_enum && !adt.is_union && matches!(p, Place::Mem(..)) && crate::jit::field_prof_on() {
                    if let (Some(o), Some(ft)) = (off, ft) {
                        let fsz = self.layout(ft).size;
                        self.field_note(t, &adt, fi, o, fsz, l.size, l.align);
                    }
                }
                match (off, ft) {
                    (Some(off), Some(ft)) => (ft, off, var.fields.len()),
                    _ => {
                        let ts = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                        self.err(self.pos, format!("internal: no field {} in the layout of `{}` -- Relax bug, report it", fi, ts));
                        (self.u.tcx.tys.error, 0, var.fields.len())
                    }
                }
            }
            _ => {
                let ts = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, t);
                self.err(self.pos, format!("internal: field {} of non-aggregate `{}` -- Relax bug, report it", fi, ts));
                return (Place::Regs(SmallVRegs::default()), self.u.tcx.tys.error);
            }
        };
        // a place of a dynamically sized struct is its fat pointer: fields are at data + offset,
        // the unsized tail keeps the pointer metadata
        if let Place::Regs(r) = p {
            if !r.is_empty() && self.unsized_ty(t) {
                // a `dyn` tail sits at the end of the sized fields rounded up to the dynamic
                // type's alignment, read from the vtable (rustc: field offset of an unsized
                // tail = align_to(unaligned offset, align_of_val), codegen place.rs)
                let dyn_tail = r.len() == 2 && fi as usize + 1 == nfields && self.dyn_tail(fty);
                let a = if dyn_tail {
                    // the end of the sized fields in memory (the tail stays last; the others
                    // may be reordered)
                    let mut unaligned = 0u32;
                    for j in 0..fi as usize {
                        let po = l.fields.get(j).copied().unwrap_or(0);
                        let sz = self.layout(field_ty(j)).size;
                        unaligned = unaligned.max(po + sz);
                    }
                    // `repr(packed(n))` caps the tail's alignment at n
                    let packed = match self.kind(t) {
                        TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d).map_or(0, |a| a.repr_packed),
                        _ => 0,
                    };
                    let tail_align = self.dyn_align(fty, r[1]);
                    let tail_align = self.cap_align(tail_align, packed);
                    let end = self.iconst(unaligned as i64);
                    let o = self.align_up(end, tail_align);
                    let d = self.f.vreg(Cls::I);
                    self.emit(Inst::IBin(IOp::Add, U64, d, r[0], o));
                    d
                } else {
                    self.addr_add(r[0], off as i32)
                };
                if self.unsized_ty(fty) {
                    let mut v = SmallVRegs::single(a);
                    v.extend(r[1..].iter().copied());
                    return (Place::Regs(v), fty);
                }
                return (Place::Mem(a, 0), fty);
            }
        }
        match p {
            Place::Mem(b, o) => (Place::Mem(*b, *o + off as i32), fty),
            Place::Regs(r) => {
                // leaves of preceding fields
                let mut start = 0usize;
                for i in 0..fi as usize {
                    let fl = self.layout(field_ty(i));
                    start += fl.leaves.as_ref().map_or(0, |x| x.len());
                }
                let fl = self.layout(fty);
                let n = fl.leaves.as_ref().map_or(0, |x| x.len());
                let end = (start + n).min(r.len());
                (Place::Regs(r[start.min(end)..end].iter().copied().collect()), fty)
            }
        }
    }

    // ------------------------------------------------------------ locals

    pub(super) fn alloc_local(&mut self, li: u32) -> LocalSt {
        let t = self.monomorphize(self.b.locals[li as usize].ty);
        let l = self.layout(t);
        let st = match (&l.leaves, self.scratch.addr_taken[li as usize]) {
            (Some(leaves), false) => LocalSt::Regs(self.fresh_leaves(leaves)),
            _ => {
                let a = self.new_slot_for(t);
                if let Some(d) = self.scratch.decl_depth[li as usize] {
                    self.storage_lives_to(a, d, None);
                }
                LocalSt::Slot(a)
            }
        };
        self.scratch.locals[li as usize] = Some(st.clone());
        st
    }

    pub(super) fn local_place(&mut self, li: u32) -> Place {
        let st = match &self.scratch.locals[li as usize] {
            Some(s) => s.clone(),
            None => self.alloc_local(li),
        };
        match st {
            LocalSt::Regs(r) => Place::Regs(r),
            LocalSt::Slot(a) => Place::Mem(a, 0),
        }
    }

    /// Mark addressed locals for memory and flag possible literal borrows.
    /// With no local roots, leave the latter to the precompile front's walk.
    pub(super) fn scan_addr_taken(&mut self) -> bool {
        let b = self.b;
        if b.locals.is_empty() { return true; }
        // Captures can name locals without a path in the surrounding expression.
        if !b.closures.is_empty() {
            let storage = &self.rare.as_ref().expect("closure storage").closure_storage;
            for ce in &b.closures {
                let caps = &storage[ce];
                for (i, &li) in caps.roots.iter().enumerate() {
                    if !caps.by_value.get(i).copied().unwrap_or(false) { self.scratch.addr_taken[li as usize] = true; }
                }
            }
        }
        if b.res.is_empty() { return true; }
        let ast = self.ast();
        let mut literal = false;
        let candidate = |x| matches!(ast.expr(x).kind(), ExprKind::Lit(_) | ExprKind::Array(_) | ExprKind::Tuple(_));
        for (k, m) in &b.methods {
            if m.autoref != 0 {
                match &ast.expr(ExprId(*k)).kind() {
                    ExprKind::MethodCall(recv, _) => {
                        self.mark_root(*recv);
                        literal |= m.autoref == 1 && candidate(*recv);
                    }
                    ExprKind::Mac(row) => {
                        let mac = ast.row(*row);
                        if mac.args != NO_MAC_ARGS {
                            let args = ast.mac_arg(mac.args);
                            if let Some(&recv) = ast.list(args.exprs).first() {
                                self.mark_root(recv);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // A block belongs to the body, a block-bearing expression or a let-else.
        // Scan its statements at that owner. Only let-else needs a worklist.
        let mut pending = Vec::new();
        if let Some(bl) = b.body {
            self.scan_let_refs(bl, &mut pending);
        }
        let adjusted = !b.adjustments.is_empty();
        for i in 0..b.expr_ty.len() {
            let e = b.expr_at(i);
            let kind = &ast.expr(e).kind();
            match kind {
                ExprKind::AddrOf(raw, m, x) => {
                    self.mark_root(*x);
                    literal |= !*raw && !*m && candidate(*x);
                }
                // `a op= b` through an op-assign trait takes `&mut a`
                ExprKind::AssignOp(_, x, _) if b.binops.contains_key(&e.0) => self.mark_root(*x),
                // calling a closure passes its state by reference (`c()` on an FnMut closure
                // mutates the state in place: a register copy would lose the change and drop
                // the old captures twice)
                ExprKind::Call(f, _) => {
                    if let Some(li) = self.address_root(*f) {
                        if matches!(self.kind_ref(b.ty(*f)), TyKind::Closure(..)) { self.scratch.addr_taken[li] = true; }
                    }
                }
                // overloaded index / deref take `&self` / `&mut self` of the base
                ExprKind::Index(x, _) if b.ov_index.contains_key(&e.0) || adjusted && b.ov_deref(e.0, 0).is_some() => self.mark_root(*x),
                // a field reached through an overloaded deref of the base (`w.close = true` with
                // `W: DerefMut`): the deref takes the base's address, and a register copy of it
                // would take the write
                ExprKind::Unary(UnOp::Deref, x) | ExprKind::Field(x, _) | ExprKind::TupleField(x, _)
                    if adjusted && b.ov_deref(e.0, 0).is_some() => self.mark_root(*x),
                // patterns that bind by reference (`ref`, `ref mut`, match ergonomics) take the
                // scrutinee place's address in place
                ExprKind::Let(p, x) if self.pat_binds_by_ref(*p) => self.mark_root(*x),
                ExprKind::Match(x, arms) => {
                    if let Some(li) = self.address_root(*x) {
                        if ast.list(*arms).iter().any(|a| self.pat_binds_by_ref(a.pat)) { self.scratch.addr_taken[li] = true; }
                    }
                }
                ExprKind::Mac(row) => {
                    let mac = ast.row(*row);
                    if mac.args != NO_MAC_ARGS {
                        let args = ast.mac_arg(mac.args);
                        if args.pat.get().is_some_and(|p| self.pat_binds_by_ref(p)) {
                            if let Some(&x) = ast.list(args.exprs).first() {
                                self.mark_root(x);
                            }
                        }
                        if let Some(asm) = args.asm.get() {
                            for op in ast.list(asm.ops) {
                                if let Some(out) = op.output.get() {
                                    self.mark_root(out);
                                }
                            }
                        }
                    }
                }
                ExprKind::Block(bl, _) | ExprKind::Unsafe(bl) | ExprKind::TryBlock(bl) | ExprKind::Async(_, bl)
                | ExprKind::ConstBlock(bl) | ExprKind::Loop(bl, _) | ExprKind::If(_, bl, _) => self.scan_let_refs(*bl, &mut pending),
                ExprKind::While(row) => self.scan_let_refs(ast.row(*row).body, &mut pending),
                ExprKind::For(row) => self.scan_let_refs(ast.row(*row).body, &mut pending),
                _ => {}
            }
        }
        while let Some(bl) = pending.pop() {
            self.scan_let_refs(bl, &mut pending);
        }
        literal
    }

    fn scan_let_refs(&mut self, bl: BlockId, pending: &mut Vec<BlockId>) {
        let ast = self.ast();
        for stmt in ast.stmts(bl) {
            let Stmt::Let(row) = *stmt else { continue };
            let decl = ast.row(row);
            if let Some(init) = decl.init.get() {
                if self.pat_binds_by_ref(decl.pat) {
                    self.mark_root(init);
                }
            }
            if let Some(els) = decl.else_.get() {
                pending.push(els);
            }
        }
    }

    fn mark_root(&mut self, e: ExprId) {
        if let Some(li) = self.address_root(e) { self.scratch.addr_taken[li] = true; }
    }

    /// Indexing can borrow the local's storage. A dereference borrows the pointee's.
    fn address_root(&self, mut e: ExprId) -> Option<usize> {
        let ast = self.ast();
        loop {
            match ast.expr(e).kind() {
                ExprKind::Path(_) => {
                    let Res::Local(li) = self.b.res.get(&e.0)? else { return None };
                    return Some(*li as usize);
                }
                ExprKind::Field(x, _) | ExprKind::TupleField(x, _) | ExprKind::Paren(x) | ExprKind::Index(x, _) => e = x,
                _ => return None,
            }
        }
    }

    // ------------------------------------------------------------ function entry

    /// Lowers a fn item body. `params`: ABI parameter vregs are created here.
    /// Puts the drop-flag initialisations at the start of the entry block.
    /// `Func::dbg`: where each named local of the body lives (makepad inspect `locals`). A
    /// local in memory names its slot (and offset) when its address is a slot's, else the
    /// address vreg. Coroutine bodies keep none (their transform moves the slots).
    pub(super) fn record_dbg(&mut self) {
        if self.coro.is_some() || !relax_backend::dbgloc::on() {
            return;
        }
        let mut slot_of = None;
        for (li, st) in self.scratch.locals.iter().enumerate() {
            let Some(st) = st else { continue };
            let n = self.u.prog.syms.str(self.b.locals[li].name);
            if n.is_empty() || n.starts_with("__") {
                continue;
            }
            let loc = match st {
                // (a value of no bytes has nothing to show)
                LocalSt::Regs(r) if r.is_empty() => continue,
                LocalSt::Regs(r) => DbgLoc::Regs(r.to_vec()),
                LocalSt::Slot(a) => match slot_of.get_or_insert_with(|| slot_addrs(&self.f))[a.0 as usize] {
                    Some((s, o)) => DbgLoc::Slot(s, o),
                    None => DbgLoc::Mem(*a, 0),
                },
            };
            self.f.aux_mut().dbg.push(DbgVar { ctx: 0, local: li as u32, loc, k: Vec::new() });
        }
    }

    /// A coroutine body's expression is lowered from here on: what is made meanwhile is its own (CoroOrigin).
    pub(super) fn enter_expr(&mut self, e: ExprId) -> u32 {
        let Some(c) = self.coro.as_mut() else { return 0 };
        let (lo, hi) = self.u.prog.files[self.b.file as usize].ast.expr_span(e);
        c.origin.enter(lo, hi, self.f.vregs.len(), self.f.slots.len())
    }

    /// The end of enter_expr: the expression gave `v: t`, and `outer` goes on.
    pub(super) fn leave_expr(&mut self, outer: u32, v: &Val, t: TyId) {
        if let Some(c) = self.coro.as_mut() { c.origin.leave(outer, v, t, self.f.vregs.len(), self.f.slots.len()); }
    }

    /// Where the source makes what this coroutine body's states hold (CoroSource): counted in
    /// tokens from the body's start, so an edit elsewhere in the file or of a comment moves
    /// nothing, and the same in a precompile as here.
    fn coro_source<'c>(&self, c: &Coro, ty: &'c dyn Fn(TyId, bool) -> Option<u128>) -> CoroSource<'c> {
        let TyKind::Closure(file, ce, _) = self.kind(c.ct) else { return CoroSource::default() };
        if c.suspends.is_empty() { return CoroSource::default(); }
        let pf = &self.u.prog.files[file as usize];
        let block = if ce & crate::tcx::ASYNC_FN_BODY != 0 { BlockId(ce & !crate::tcx::ASYNC_FN_BODY) } else {
            let ExprKind::Async(_, b) = pf.ast.expr(ExprId(ce)).kind() else { return CoroSource::default() };
            b
        };
        let (lo, hi) = (pf.ast.block(block).lo, pf.ast.block(block).hi);
        let text = pf.bytes(lo, hi);
        let mut toks: Vec<u32> = Vec::new();
        // (the end of the last `await`: a suspended state resumes in a text that differs only after it)
        let mut last = lo;
        let lexed = crate::lexer::semantic_tokens(text, pf.edition, |t| {
            toks.push(lo + t.lo);
            if &text[t.lo as usize..t.hi as usize] == b"await" { last = lo + t.hi; }
        });
        if lexed.is_err() || toks.is_empty() { return CoroSource::default(); }
        let token = |pos: u32| toks.partition_point(|&t| t < pos) as u32;
        // the same place made twice (two flags of one pattern, `x.await.await`): told by its turn
        let mut turns: HashMap<u128, u32> = HashMap::default();
        let mut place = |kind: u8, mut pos: u32, end: u32| -> Option<u128> {
            let mut h = crate::sip::Sip128::new();
            h.u8(kind);
            if !(lo..hi).contains(&pos) { h.u32(end.wrapping_sub(pos)); } else if end <= last { h.u32(token(end)); }
            h.u8(0xff);
            // (in a macro's text: its place there, then the call's)
            for _ in 0..4096 {
                if (lo..hi).contains(&pos) { break; }
                let (start, call) = pf.expansion_at(pos).filter(|&(_, call)| call != pos)?;
                h.u32(pos - start);
                pos = call;
            }
            if !(lo..hi).contains(&pos) { return None; }
            h.u8(0xff);
            h.u32(token(pos));
            let turn = turns.entry(h.finish128()).or_default();
            h.u32(*turn);
            *turn += 1;
            Some(h.finish128())
        };
        let flags_at: Vec<Option<u128>> = c.flags.iter().map(|f| place(2, f.pos, f.pos)).collect();
        let mut out = CoroSource {
            awaits: c.await_at.iter().map(|&p| place(1, p, p)).collect(),
            ty: Some(ty),
            ..Default::default()
        };
        // the body is the first; the others as each ended, an inner one before the one around it
        out.exprs = vec![None; c.origin.exprs.len()];
        for &e in std::iter::once(&0).chain(&c.origin.done) {
            let (lo, hi) = c.origin.exprs[e as usize];
            out.exprs[e as usize] = if e == 0 { Some(0) } else { place(3, lo, hi) };
        }
        out.own(&c.origin, self.f.vregs.len(), self.f.slots.len());
        // a local by its name, and its turn among those of that name
        let slot_of = slot_addrs(&self.f);
        let mut named: HashMap<u32, u32> = HashMap::default();
        let mut local_ids = Vec::with_capacity(self.scratch.locals.len());
        for (li, st) in self.scratch.locals.iter().enumerate() {
            let name = self.b.locals[li].name;
            let turn = named.entry(name).or_default();
            *turn += 1;
            let mut h = crate::sip::Sip128::new();
            h.write(self.u.prog.syms.str(name).as_bytes());
            h.u32(*turn);
            local_ids.push(h.finish128());
            let Some(st) = st else { continue };
            let t = self.u.tcx.tys.erase_regions(self.monomorphize(self.b.locals[li].ty));
            match st {
                LocalSt::Slot(a) if self.scratch.foreign[li] => {
                    out.captures.push(*a);
                    out.regs.insert(a.0, (h.finish128(), t));
                }
                LocalSt::Slot(a) => if let Some((s, _)) = slot_of[a.0 as usize] { out.slots.entry(s).or_default().push((h.finish128(), t)); },
                LocalSt::Regs(r) => for v in r {
                    h.u8(1);
                    out.regs.insert(v.0, (h.finish128(), t));
                },
            }
        }
        // a drop flag by what it says of which value: two made at one place need not be the same one's
        for (flag, at) in c.flags.iter().zip(flags_at) {
            let local = |li: u32| (local_ids[li as usize], self.monomorphize(self.b.locals[li as usize].ty));
            let temp = || out.exprs.get(flag.expr as usize).copied().flatten();
            let (role, owner, path, ty, from): (u8, _, &[(u32, u32)], _, _) = match &flag.of {
                FlagOf::Local(li) => { let (id, t) = local(*li); (1, Some(id), &[], Some(t), None) }
                FlagOf::LocalPart(li, path) => { let (id, t) = local(*li); (2, Some(id), path, Some(t), None) }
                FlagOf::Temp(a, t) => (3, temp(), &[], Some(*t), Some(*a)),
                FlagOf::Guard(a, t) => (4, temp(), &[], Some(*t), Some(*a)),
                FlagOf::TempPart(f, path) => (5, Some(0), path, None, Some(*f)),
            };
            let id = at.zip(owner).map(|(at, owner)| {
                let mut h = crate::sip::Sip128::new();
                h.u8(role);
                h.u128(at);
                h.u128(owner);
                h.u32(path.len() as u32);
                for &(variant, field) in path { h.u32(variant); h.u32(field); }
                h.finish128()
            });
            out.flags.insert(flag.v.0, FlagSource { id, ty, from });
        }
        out
    }

    pub fn finish(&mut self) {
        self.verify_erased_calls();
        self.record_dbg();
        let inits = &self.scratch.entry_inits;
        if !inits.is_empty() {
            let n = inits.len();
            self.f.blocks.at_mut(0).splice(..0, inits.iter().copied(), 0);
            if let Some(c) = self.coro.as_mut() {
                for sp in &mut c.await_slots {
                    if sp.init_blk == 0 { sp.init_inst += n; }
                    if sp.dead_blk == 0 { sp.dead_inst += n; }
                }
            } else {
                elaborate_drop_flags(&mut self.f, inits);
            }
            self.scratch.entry_inits.clear();
        }
        if let Some(c) = self.coro.take() {
            // the transform moves the body's slots around the suspension points
            for s in self.f.slots.iter_mut() {
                s.set_born(false);
            }
            let ptr_bytes = self.pb();
            // A live edit compares types in the running session. What a pool records, and what is
            // compared with it, must never contain session-local TyIds.
            let live = self.u.prog.session.options.live && !self.u.cache_target_only;
            let u = self.u;
            let pooled = u.pool_frame(c.ct);
            let keys = std::cell::RefCell::new(HashMap::<TyId, Option<u128>>::default());
            let ty = |t: TyId, stored: bool| {
                let t = u.tcx.tys.erase_regions(t);
                if live && !stored && !t.is_scratch() { return (!u.tcx.tys.has_error(t)).then_some(t.0 as u128); }
                if let Some(&k) = keys.borrow().get(&t) { return k; }
                let k = state_ty_key(u, t);
                keys.borrow_mut().insert(t, k);
                k
            };
            let mut source = self.coro_source(&c, &ty);
            source.stored = live && pooled.is_some();
            match coroutine_transform(&mut self.f, &c, ptr_bytes, &source, self.rare.as_ref().map_or(&Default::default(), |r| &r.partial_slots)) {
                Ok((sz, al, shape, mut deps)) => {
                    let area = (sz, al);
                    for t in self.rare.as_mut().map(|r| std::mem::take(&mut r.partial_upvars)).unwrap_or_default() {
                        if !deps.contains(&t) { deps.push(t); }
                    }
                    if self.errors.is_empty() {
                        if self.u.tcx.coro_slot_ty.get(&self.cur_fn).is_none() {
                            self.u.tcx.coro_slot_ty.insert(self.cur_fn, c.ct);
                        }
                        if !deps.is_empty() {
                            // what it saves got its size from coroutines whose frames are not known
                            // yet: no frame now (jit.rs coro_frame lowers it again once they are),
                            // unless those wait for this one, a future that holds itself
                            if crate::jit::coro_defer(self.u, c.ct, deps).is_err() {
                                self.err(self.pos, "recursion in an async fn or block requires boxing: the future would contain itself (E0733)".to_string());
                            }
                        } else {
                            // the running code's suspended states are of the frame its pool recorded
                            if let (Some(f), None) = (pooled, self.u.tcx.coro_frames.get(&c.ct)) {
                                self.u.tcx.coro_frames.insert(c.ct, (f.size, f.align));
                            }
                            match self.u.tcx.coro_frames.get(&c.ct) {
                                // a frame is published only from complete layouts, so every lowering
                                // gives the same one
                                // (an edit's asks for a restart: stage_build)
                                Some(prev) if pooled.is_some_and(|f| prev != area || !same_coro_state(&f.shape.0, &shape.stored) && !same_coro_state(&f.shape.0, &shape.live)) => {
                                    self.err(self.pos, format!("suspended `{}` values {ANOTHER_STATE}", self.u.fns[self.cur_fn as usize].name()));
                                }
                                Some(prev) if prev != area => {
                                    // (an edit's: the reload compares the states and says so)
                                    if self.u.tcx.coro_shapes.get(&c.ct).is_none() { self.u.tcx.coro_shapes.insert(c.ct, shape.live); }
                                    self.err(self.pos, format!("internal: coroutine saved locals {:?} lowered again as {:?}", prev, area));
                                }
                                Some(_) => if self.u.tcx.coro_shapes.get(&c.ct).is_none() {
                                    self.u.tcx.coro_shapes.insert(c.ct, shape.live);
                                },
                                None => {
                                    self.u.tcx.coro_shapes.insert(c.ct, shape.live);
                                    self.u.tcx.coro_frames.insert(c.ct, area);
                                }
                            }
                        }
                    }
                }
                Err(e) => self.err(self.pos, e),
            }
        }
    }

    // ------------------------------------------------------------ autoderef

    /// One deref step of the place `pl: pt` for expression `e`, step `k`: built-in for
    /// references/pointers, a `Deref::deref` (or `deref_mut` in a mutable context) call
    /// for overloaded steps.
    pub(super) fn deref_place(&mut self, e: u32, k: usize, pl: Place, pt: TyId) -> (Place, TyId) {
        if let Some((m, args)) = self.b.ov_deref(e, k) {
            let args = self.mono_list(args);
            return self.overloaded_deref(m, args, pl, pt);
        }
        let inner = match self.kind(pt) {
            TyKind::Ref(_, i, _) | TyKind::Ptr(_, i) => i,
            _ => pt,
        };
        let p = self.read_place(&pl, pt);
        let p = self.to_leaves(p, pt);
        if self.unsized_ty(inner) {
            (Place::Regs(p), inner)
        } else {
            (Place::Mem(p[0], 0), inner)
        }
    }

    pub(super) fn overloaded_deref(&mut self, m: DefId, args: Vec<TyId>, pl: Place, pt: TyId) -> (Place, TyId) {
        let mut def = m;
        let mut mutbl = false;
        if self.want_mut {
            if let Some(td) = self.u.tcx.lang_items.get(LangItem::DerefMut) {
                if self.u.tcx.type_implements_trait(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), TraitRef::new(&self.u.tcx.tys, td, &[GenericArg::Type(pt)])).must_apply_modulo_regions() {
                    for &it in &self.u.prog.traits[self.u.prog.def(td).sub as usize] {
                        if self.u.prog.name(it) == "deref_mut" {
                            def = it;
                            mutbl = true;
                        }
                    }
                }
            }
        }
        let target = {
            let u = self.u;
            let td = u.prog.def(m).parent;
            let tsym = u.prog.syms.get("Target").unwrap_or(u32::MAX);
            match u.tcx.trait_assoc(&u.prog, td, tsym) {
                Some(ad) => {
                    let proj = u.tcx.tys.intern(TyKind::Alias(crate::consts::IsRigid::No, AliasTy { kind: AliasTyKind::Projection { def_id: ad }, args: u.tcx.tys.mk_list(&[pt]), regions: crate::types::RegionArgsId::EMPTY }));
                    u.tcx.normalize_erasing_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), proj)
                }
                None => u.tcx.tys.error,
            }
        };
        let instance = self.resolve_instance(def, &args);

        // `&self`: the fat pointer when the place is unsized (`W<dyn Trait>`, `W<[T]>`)
        let selfv = self.ref_to_place(&pl, pt);
        let self_t = self.u.tcx.tys.intern(TyKind::Ref(mutbl, pt, crate::types::RegionId::ERASED));
        let ret_t = self.u.tcx.tys.intern(TyKind::Ref(mutbl, target, crate::types::RegionId::ERASED));
        let r = self.emit_instance(instance, vec![(Val::L(selfv), self_t)], ret_t);
        let r = self.to_leaves(r, ret_t);
        if self.unsized_ty(target) {
            (Place::Regs(r), target)
        } else {
            (Place::Mem(r[0], 0), target)
        }
    }

    /// In-bounds pointer-width arithmetic, including wasm32 and ZSTs.
    /// An offset inherits non-nullness only from a non-null base.
    pub(super) fn element_ptr(&mut self, base: VReg, index: VReg, elem: TyId) -> VReg {
        let l = self.layout(elem);
        let stride = crate::layout::round_up(l.size, l.align);
        if stride == 0 { return base; }
        let offset = self.f.vreg(Cls::I);
        self.emit(Inst::IBinI(IOp::Mul, self.ptr_ty(), offset, index, stride as i64));
        let addr = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(IOp::Add, self.ptr_ty(), addr, base, offset));
        self.f.mark(addr, NONNULL);
        addr
    }

    /// `base[i]` through `Index::index` / `IndexMut::index_mut`.
    pub(super) fn overloaded_index(&mut self, m: DefId, args: Vec<TyId>, pl: Place, pt: TyId, i: ExprId, t: TyId, span: (u32, u32)) -> (Place, TyId) {
        let mut def = m;
        let mut mutbl = false;
        if self.want_mut {
            if let Some(td) = self.u.tcx.lang_items.get(LangItem::IndexMut) {
                if self.u.tcx.type_implements_trait(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), TraitRef::new(&self.u.tcx.tys, td, &self.u.tcx.complete_args(&self.u.prog, td, &args, relax_types::types::RegionArgsId::EMPTY))).must_apply_modulo_regions() {
                    for &it in &self.u.prog.traits[self.u.prog.def(td).sub as usize] {
                        if self.u.prog.name(it) == "index_mut" {
                            def = it;
                            mutbl = true;
                        }
                    }
                }
            }
        }
        let instance = self.resolve_instance(def, &args);

        let saved = self.want_mut;
        self.want_mut = false;
        // (an index coerced to the impl's index type -- `S[bar]` with `impl Index<fn()>`,
        // `v[&string]` with `Index<&str>` -- passes the coerced value)
        let it = match args.get(1) {
            Some(&ia) if self.b.coerce(i.0).is_some() => ia,
            _ => self.body_ty(i),
        };
        let iv = self.lower_expr_coerced(i, it);
        self.want_mut = saved;
        if self.d3.is_some() && it == self.u.tcx.tys.usize_ {
            let leaves = self.to_leaves(iv.clone(), it);
            self.disjoint_index(span.0, span.1, leaves[0]);
        }
        // an array indexed through its slice's impl: `&[T; N]` unsizes to `&[T]`
        let (self_v, self_t) = match (self.kind(pt), self.kind(args[0])) {
            (TyKind::Array(_, n), TyKind::Slice(_)) => {
                let addr = self.place_addr(&pl, pt);
                let n = n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length");
                let l = self.iconst(n as i64);
                (Val::L(SmallVRegs::pair(addr, l)), self.u.tcx.tys.intern(TyKind::Ref(mutbl, args[0], crate::types::RegionId::ERASED)))
            }
            // rustc_codegen_ssa/src/mir/rvalue.rs: a reference to an unsized
            // place carries the place's metadata as well as its data address.
            _ => (Val::L(self.ref_to_place(&pl, pt)), self.u.tcx.tys.intern(TyKind::Ref(mutbl, pt, crate::types::RegionId::ERASED))),
        };
        let ret_t = self.u.tcx.tys.intern(TyKind::Ref(mutbl, t, crate::types::RegionId::ERASED));
        let r = self.emit_instance(instance, vec![(self_v, self_t), (iv, it)], ret_t);
        let r = self.to_leaves(r, ret_t);
        if self.unsized_ty(t) {
            (Place::Regs(r), t)
        } else {
            (Place::Mem(r[0], 0), t)
        }
    }

    // ------------------------------------------------------------ places

    pub fn lower_place(&mut self, e: ExprId) -> (Place, TyId) {
        self.lower_place_scoped(e, false)
    }

    /// rustc_mir_build expr_as_place makes the base temporary before projecting a
    /// field/index. A borrow in a const initializer gives that temporary static
    /// storage too; otherwise a projected borrow escapes the initializer's stack.
    pub(super) fn lower_place_scoped(&mut self, e: ExprId, static_temps: bool) -> (Place, TyId) {
        if static_temps && !self.is_place_expr(e) {
            if let Some(p) = self.promote_rvalue(e, !self.want_mut) {
                return (Place::Mem(p, 0), self.body_ty(e));
            }
        }
        let ast = self.ast();
        let ex = ast.expr(e);
        let t = self.body_ty(e);
        match &ex.kind() {
            ExprKind::Paren(x) => self.lower_place_scoped(*x, static_temps),
            ExprKind::Path(_) => match self.b.res.get(&e.0).copied() {
                Some(Res::Local(li)) => {
                    let lt = self.monomorphize(self.b.locals[li as usize].ty);
                    (self.local_place(li), lt)
                }
                Some(Res::Def(d)) if self.u.prog.def(d).kind == DefKind::Static => {
                    crate::boundary::note_static(self.u, self.b.def, &self.b.args, d, t);
                    let p = if let Some(addr) = self.check_provided_static(d, t) {
                        let sym = self.u.shared_static_sym(d, addr);
                        let p = self.f.vreg(Cls::I);
                        self.emit(Inst::Addr(p, sym));
                        p
                    } else {
                        self.static_ptr(d)
                    };
                    (Place::Mem(p, 0), t)
                }
                Some(Res::Def(d)) if self.u.prog.def(d).kind == DefKind::ForeignStatic && self.u.is_section_bound(d) => {
                    let p = self.static_ptr(d);
                    (Place::Mem(p, 0), t)
                }
                Some(Res::Def(d)) if self.u.prog.def(d).kind == DefKind::ForeignStatic => match self.u.foreign_code_sym(d) {
                    Some(addr) => {
                        let p = self.f.vreg(Cls::I);
                        self.emit(Inst::Addr(p, addr));
                        (Place::Mem(p, 0), t)
                    }
                    None => {
                        let v = self.lower_expr(e);
                        (self.val_to_place(v), t)
                    }
                },
                _ => {
                    // an rvalue: its own subexpressions are not part of the place (want_mut ends)
                    let saved = std::mem::replace(&mut self.want_mut, false);
                    let v = self.lower_expr(e);
                    self.want_mut = saved;
                    (self.temp_place(e, v, t), t)
                }
            },
            ExprKind::Unary(UnOp::Deref, x) if self.b.ov_deref(e.0, 0).is_some() => {
                let (pl, pt) = self.lower_place(*x);
                self.deref_place(e.0, 0, pl, pt)
            }
            ExprKind::Unary(UnOp::Deref, x) => {
                let xt = self.body_ty(*x);
                let saved = std::mem::replace(&mut self.want_mut, false);
                let p = self.lower_expr(*x);
                self.want_mut = saved;
                let p = self.pointer_leaves(p, xt, t);
                if self.unsized_ty(t) {
                    return (Place::Regs(p), t);
                }
                (Place::Mem(p[0], 0), t)
            }
            ExprKind::Field(x, _) | ExprKind::TupleField(x, _) => {
                let (derefs, fi) = match self.b.field_idx.get(&e.0) {
                    Some(&(d, f)) => (d as usize, f),
                    None => return (Place::Regs(SmallVRegs::default()), t),
                };
                // A shared projection of a constant or of a promotable temporary borrows the
                // promoted static, just like CONST[i] below: a stack copy leaves `&CONST.field`
                // (a hash table's static empty control group) or `&Pair { .. }.b` dangling when
                // returned from a function. Mutable projections still need their own copy.
                let promoted = if derefs == 0 && !self.want_mut && !self.is_place_expr(*x)
                    && self.promotable(*x)
                    && self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), self.body_ty(*x)) {
                    self.promote_rvalue(*x, true).map(|p| (Place::Mem(p, 0), self.body_ty(*x)))
                } else {
                    None
                };
                let (mut pl, mut pt) = match promoted {
                    Some(x) => x,
                    None => self.lower_place_scoped(*x, static_temps && derefs == 0),
                };
                for k in 0..derefs {
                    let (a, b2) = self.deref_place(e.0, k, pl, pt);
                    pl = a;
                    pt = b2;
                }
                crate::boundary::note_field(self.u, self.b.def, &self.b.args, pt, fi as u32);
                if !self.u.provided.is_empty() {
                    self.check_provided_field(pt);
                }
                self.project(&pl, pt, 0, fi)
            }
            ExprKind::Index(a, i) if self.is_range_index(e, *i) => {
                // `v[a..b]` as a place: the sub-slice's fat pointer
                let v = self.lower_slice_range(e, *a, *i, t);
                (self.val_to_place(v), t)
            }
            ExprKind::Index(a, i) => {
                let derefs = self.b.index_derefs(e.0);
                // `CONST[i]` or `[a, b, c][i]` of constants, read or borrowed shared: the promoted
                // immutable allocation (rustc reads a promoted constant's memory, and `&[..][i]` is
                // 'static), not a copy of the whole array on the stack per use, which dangles once
                // the function returns a reference into it
                let promoted = if derefs == 0 && !self.want_mut && !self.is_place_expr(*a)
                    && matches!(self.kind(self.body_ty(*a)), TyKind::Array(..)) && self.promotable(*a)
                    && self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), self.body_ty(*a)) {
                    self.promote_rvalue(*a, true).map(|p| (Place::Mem(p, 0), self.body_ty(*a)))
                } else {
                    None
                };
                let (mut pl, mut pt) = match promoted {
                    Some(x) => x,
                    None => self.lower_place_scoped(*a, static_temps && derefs == 0),
                };
                for k in 0..derefs {
                    let (a2, b2) = self.deref_place(e.0, k, pl, pt);
                    pl = a2;
                    pt = b2;
                }
                if let Some((m, args)) = self.b.ov_index.get(&e.0).cloned() {
                    let args = self.mono_list(args);
                    // the call's location is the brackets (rustc, issue 114388: `x\n[0]` is at
                    // `[0]`): the `[` between the base and the index operand
                    let (alo, ilo) = (self.ast().expr_hi(*a), self.ast().expr(*i).lo);
                    let src = &self.u.prog.files[self.b.file as usize].src;
                    if let Some(k) = (alo..ilo).find(|&k| src.get(k as usize) == Some(&b'[')) {
                        self.pos = k;
                    }
                    return self.overloaded_index(m, args, pl, pt, *i, t, (ex.lo, ast.expr_hi(e)));
                }
                let it = self.body_ty(*i);
                let iv = self.lower_expr(*i);
                let iv = self.to_leaves(iv, it);
                let (elem, base, len) = match self.kind(pt) {
                    TyKind::Array(el, n) => {
                        let n = n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length");
                        let a = self.place_addr(&pl, pt);
                        let l = self.iconst(n as i64);
                        (el, a, l)
                    }
                    TyKind::Slice(el) => match &pl {
                        Place::Regs(r) if r.len() == 2 => (el, r[0], r[1]),
                        _ => {
                            self.err(ex.lo, "slice place without length".to_string());
                            return (Place::Regs(SmallVRegs::default()), t);
                        }
                    },
                    _ => {
                        self.err(ex.lo, "cannot index".to_string());
                        return (Place::Regs(SmallVRegs::default()), t);
                    }
                };
                self.bounds_check(iv[0], len, None);
                self.disjoint_index(ex.lo, ast.expr_hi(e), iv[0]);
                let addr = self.element_ptr(base, iv[0], elem);
                (Place::Mem(addr, 0), elem)
            }
            _ => {
                // an rvalue: its own subexpressions are not part of the place (want_mut ends)
                let saved = std::mem::replace(&mut self.want_mut, false);
                let v = self.lower_expr(e);
                self.want_mut = saved;
                (self.temp_place(e, v, t), t)
            }
        }
    }

    /// An rvalue used as a place (borrowed, autoref'd, dereferenced, a field base): a temporary
    /// dropped at the end of the statement (or of the block when a `let` extends it).
    pub(super) fn temp_place(&mut self, e: ExprId, v: Val, t: TyId) -> Place {
        let pl = self.val_to_place(v);
        if !self.needs_drop_glue(t) || self.unsized_ty(t) {
            return pl;
        }
        let a = self.place_addr(&pl, t);
        if let Some(&d) = self.rare.as_ref().and_then(|r| r.extend_ops.get(&e.0)) {
            // The extending let may be outside this block or branch. Untaken
            // branches must not drop a temporary that was never initialized.
            let flag = if d + 1 < self.scratch.scope_marks.len() {
                let flag = self.new_drop_flag(|| FlagOf::Temp(a, t));
                self.emit(Inst::Iconst(flag, 1));
                Some(flag)
            } else { None };
            self.push_scope_temp(d, (a, t, flag));
        } else {
            self.scratch.stmt_temps.push((a, t, None));
        }
        Place::Mem(a, 0)
    }

    /// built-in slicing `x[range]` (not an overloaded Index impl)
    /// Range identities follow rustc_ast_lowering/src/expr.rs:1459.
    pub(super) fn is_range_index(&self, e: ExprId, i: ExprId) -> bool {
        if self.b.ov_index.contains_key(&e.0) {
            return false;
        }
        match self.kind(self.body_ty(i)) {
            TyKind::Adt(d, _, _) => matches!(self.u.tcx.lang_items.by_def.get(&d), Some(LangItem::Range | LangItem::RangeFrom | LangItem::RangeTo | LangItem::RangeFull | LangItem::RangeInclusiveStruct | LangItem::RangeToInclusive)),
            _ => false,
        }
    }

    /// Whether this lowering makes its verdict's run-time disjoint-index checks (D3).
    pub fn lowers_disjoint_checks(&self) -> bool { self.d3.is_some() }

    /// Relaxed Rust D3 (the verdict's run-time disjoint-index checks): the index `idx` of the index
    /// expression at `lo..hi` is kept when a later borrow is checked against it, and compared with
    /// every earlier index it must differ from; an overlap panics as `get_disjoint_mut(..).unwrap()`
    /// does (the checker proved the earlier expression runs first on every path to this one).
    pub(super) fn disjoint_index(&mut self, lo: u32, hi: u32, idx: VReg) {
        let Some(checks) = self.d3.clone() else { return };
        let file = self.b.file;
        let at = |s: &relax_types::mir::Span| s.file == file && s.lo == lo && s.hi == hi;
        let slot_of = |this: &mut Self, s: &relax_types::mir::Span| -> u32 {
            *this.rare.get_or_insert_default().d3_slots.entry((s.file, s.lo, s.hi)).or_insert_with(|| this.f.slot(8, 8))
        };
        for (first, second) in checks.iter() {
            if at(second) {
                let s = slot_of(self, first);
                let a = self.f.vreg(Cls::I);
                self.emit(Inst::SlotAddr(a, s));
                let v = self.f.vreg(Cls::I);
                self.emit(Inst::Load(Mem::Int(8, false), v, a, 0));
                let c = self.f.vreg(Cls::I);
                self.emit(Inst::ICmp(Cond::Eq, false, c, idx, v));
                let ok = self.f.block();
                let bad = self.f.block();
                self.term(Term::Branch(c, bad, ok));
                self.switch(bad);
                let site = self.u.site_sym(self.b.file, lo, "called `Result::unwrap()` on an `Err` value: OverlappingIndices");
                let sv = self.sym_val(site);
                let rt = self.u.rs.panic_site;
                let call = self.f.ops.call(Callee::Host(rt), [sv], []);
                self.emit(call);
                self.term(Term::Unreachable);
                self.switch(ok);
            }
        }
        if checks.iter().any(|(first, _)| at(first)) {
            let s = slot_of(self, &relax_types::mir::Span { file, lo, hi });
            let a = self.f.vreg(Cls::I);
            self.emit(Inst::SlotAddr(a, s));
            self.emit(Inst::Store(Mem::Int(8, false), a, 0, idx));
        }
    }

    pub(super) fn bounds_check(&mut self, idx: VReg, len: VReg, panic: Option<DefId>) {
        let c = self.icmp(Cond::Lt, false, idx, len);
        self.check_index_or_panic(c, idx, len, panic);
    }

    pub(super) fn check_index_or_panic(&mut self, c: VReg, idx: VReg, len: VReg, panic: Option<DefId>) {
        let ok = self.f.block();
        let bad = self.f.block();
        self.term(Term::Branch(c, ok, bad));
        self.switch(bad);
        if let Some(fail) = panic {
            // Index and IndexMut forward the #[track_caller] location.
            let id = self.u.fn_id(FnKey::Inst(fail, Vec::new()));
            let args = [idx, len].map(|r| (Val::L(SmallVRegs::single(r)), self.u.tcx.tys.usize_));
            self.emit_call(Callee::Fn(id), Vec::from(args), self.u.tcx.tys.never);
        } else {
            let site = self.u.site_sym(self.b.file, self.pos, "index out of bounds");
            let s = self.sym_val(site);
            let rt = self.u.rs.panic_bounds;
            let call = self.f.ops.call(Callee::Host(rt), [idx, len, s], []);
            self.emit(call);
            self.term(Term::Unreachable);
        }
        self.switch(ok);
    }

    pub(super) fn range_in_bounds(&mut self, lo: VReg, hi: VReg, len: VReg) -> VReg {
        let c1 = self.icmp(Cond::Le, false, hi, len);
        let c2 = self.icmp(Cond::Le, false, lo, hi);
        let c = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(IOp::And, U64, c, c1, c2));
        c
    }

    pub(super) fn lower_slice_range(&mut self, e: ExprId, a: ExprId, i: ExprId, t: TyId) -> Val {
        // base[lo..hi] -> fat pointer
        let at = self.body_ty(a);
        // autoderef recorded by type checking (Vec<T> -> [T], String -> str, &&[T] ..)
        let derefs = self.b.index_derefs(e.0);
        // `CONST[lo..hi]` or `[a, b, c][lo..hi]` of constants: the promoted immutable allocation,
        // as for `CONST[i]` (rustc promotes the index's autoref), so the sub-slice is 'static -- a
        // stack copy dangles once the fn or closure that sliced it returns (`GAPS[..1].iter()`
        // returned from a closure, `&[4, 8, 16][..]` from a fn). A mutable range slices a copy.
        let promoted = if derefs == 0 && !self.want_mut && !self.is_place_expr(a)
            && matches!(self.kind(at), TyKind::Array(..)) && self.promotable(a)
            && self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), at) {
            self.promote_rvalue(a, true).map(|p| (Place::Mem(p, 0), at))
        } else {
            None
        };
        let (mut pl, mut pt) = match promoted {
            Some(x) => x,
            None => self.lower_place(a),
        };
        for k in 0..derefs {
            let (a2, b2) = self.deref_place(e.0, k, pl, pt);
            pl = a2;
            pt = b2;
        }
        while let TyKind::Ref(_, inner, _) = self.kind(pt) {
            let p = self.read_place(&pl, pt);
            let p = self.to_leaves(p, pt);
            pl = if self.unsized_ty(inner) { Place::Regs(p) } else { Place::Mem(p[0], 0) };
            pt = inner;
        }
        let it = self.body_ty(i);
        let item = match self.kind(it) {
            TyKind::Adt(d, _, _) => self.u.tcx.lang_items.by_def.get(&d).copied(),
            _ => None,
        };
        // What the inline bounds check below does not cover goes through the std `Index` impl
        // typeck recorded, as every range index does in rustc: a `str` range's ends must be char
        // boundaries, and an inclusive range panics at an end of usize::MAX and slices from its end
        // once exhausted (core's into_slice_range). A plain range of an array or slice stays inline.
        let via_std = match item {
            Some(LangItem::RangeInclusiveStruct | LangItem::RangeToInclusive) => true,
            Some(LangItem::Range | LangItem::RangeFrom | LangItem::RangeTo) => matches!(self.kind(pt), TyKind::Str),
            _ => false,
        };
        if via_std {
            if let Some((m, args)) = self.b.std_index.get(&e.0).cloned() {
                let args = self.mono_list(args);
                let (lo, hi) = self.ast().expr_span(e);
                // the call's location is the brackets, as an overloaded index's
                let (alo, ilo) = (self.ast().expr_hi(a), self.ast().expr(i).lo);
                let src = &self.u.prog.files[self.b.file as usize].src;
                if let Some(k) = (alo..ilo).find(|&k| src.get(k as usize) == Some(&b'[')) {
                    self.pos = k;
                }
                return match self.overloaded_index(m, args, pl, pt, i, t, (lo, hi)) {
                    (Place::Regs(r), _) => Val::L(r),
                    _ => self.unit(),
                };
            }
        }
        let (elem_size, base, len) = match self.kind(pt) {
            TyKind::Array(el, n) => {
                let n = n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length");
                let l = self.layout(el);
                let a = self.place_addr(&pl, pt);
                (crate::layout::round_up(l.size, l.align), a, self.iconst(n as i64))
            }
            TyKind::Slice(el) => {
                let l = self.layout(el);
                match &pl {
                    Place::Regs(r) => (crate::layout::round_up(l.size, l.align), r[0], r[1]),
                    _ => return self.unit(),
                }
            }
            TyKind::Str => match &pl {
                Place::Regs(r) => (1, r[0], r[1]),
                _ => return self.unit(),
            },
            _ => return self.unit(),
        };
        let rv = self.lower_expr(i);
        let rv = self.to_leaves(rv, it);
        let (lo, hi) = match item {
            Some(LangItem::Range) => (rv[0], rv[1]),
            Some(LangItem::RangeFrom) => (rv[0], len),
            Some(LangItem::RangeTo) => (self.iconst(0), rv[0]),
            Some(LangItem::RangeInclusiveStruct) => {
                let one = self.iconst(1);
                let h = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Add, U64, h, rv[1], one));
                (rv[0], h)
            }
            Some(LangItem::RangeToInclusive) => {
                let one = self.iconst(1);
                let h = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Add, U64, h, rv[0], one));
                (self.iconst(0), h)
            }
            _ => (self.iconst(0), len),
        };
        let c = self.range_in_bounds(lo, hi, len);
        let ok = self.f.block();
        let bad = self.f.block();
        self.term(Term::Branch(c, ok, bad));
        self.switch(bad);
        let fail = self.u.core_path(&["slice", "index", "slice_index_fail"]).expect("core slice range panic helper");
        let id = self.u.fn_id(FnKey::Inst(fail, Vec::new()));
        let args = [lo, hi, len].map(|r| (Val::L(SmallVRegs::single(r)), self.u.tcx.tys.usize_));
        self.emit_call(Callee::Fn(id), Vec::from(args), self.u.tcx.tys.never);
        self.switch(ok);
        let es = self.iconst(elem_size as i64);
        let off = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(IOp::Mul, U64, off, lo, es));
        let p = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(IOp::Add, U64, p, base, off));
        self.f.mark(p, NONNULL);
        let n = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(IOp::Sub, U64, n, hi, lo));
        let _ = t;
        Val::L(SmallVRegs::pair(p, n))
    }
}
