//! Intrinsics: atomics, memory, SIMD (vx) and the allocator shims.

use super::*;

impl<'a> Lcx<'a> {
    /// Calls to `extern "relax-intrinsic"` functions in Relax's core become instructions.
    /// Memory intrinsics of core::mem::intrinsics_mem (generic over T = gargs[0]).
    /// `core::intrinsics_atomic::*`. Orderings are `Ordering as u8` (0 Relaxed, 1 Release,
    /// 2 Acquire, 3 AcqRel, 4 SeqCst); one that is not a constant here becomes SeqCst.
    pub(super) fn atomic_intrinsic(&mut self, name: &str, gargs: &[TyId], vals: &[(Val, TyId)]) -> Val {
        use relax_backend::rir::{AtomOrd, RmwOp};
        let mut a = SmallVRegs::default();
        for (v, ty) in vals {
            let r = self.to_leaves(v.clone(), *ty);
            a.extend(r.iter().copied());
        }
        let ord_at = |s: &Self, k: usize| -> AtomOrd {
            let v = match a.get(k) {
                Some(v) => *v,
                None => return AtomOrd::SeqCst,
            };
            let mut c = None;
            for i in &s.f.blocks[s.cur as usize].insts {
                if let Inst::Iconst(d, x) = i {
                    if *d == v {
                        c = Some(*x);
                    }
                }
            }
            match c {
                Some(0) => AtomOrd::Relaxed,
                Some(1) => AtomOrd::Release,
                Some(2) => AtomOrd::Acquire,
                Some(3) => AtomOrd::AcqRel,
                _ => AtomOrd::SeqCst,
            }
        };
        let m = match gargs.first() {
            Some(g) => {
                let g = *g;
                match self.kind(g) {
                    TyKind::Int(_) | TyKind::Bool | TyKind::Char => {
                        let it = self.int_ty(g);
                        Mem::Int(it.bits / 8, it.signed)
                    }
                    _ => self.pmem(),
                }
            }
            None => self.pmem(),
        };
        let rmw = |n: &str| -> Option<RmwOp> {
            Some(match n {
                "atomic_swap" => RmwOp::Xchg,
                "atomic_fetch_add" => RmwOp::Add,
                "atomic_fetch_sub" => RmwOp::Sub,
                "atomic_fetch_and" => RmwOp::And,
                "atomic_fetch_nand" => RmwOp::Nand,
                "atomic_fetch_or" => RmwOp::Or,
                "atomic_fetch_xor" => RmwOp::Xor,
                "atomic_fetch_max" => RmwOp::Max,
                "atomic_fetch_min" => RmwOp::Min,
                _ => return None,
            })
        };
        match name {
            "atomic_load" => {
                let o = ord_at(self, 1);
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::AtomicLoad(m, o, d, a[0]));
                Val::L(SmallVRegs::single(d))
            }
            "atomic_store" => {
                let o = ord_at(self, 2);
                self.emit(Inst::AtomicStore(m, o, a[0], a[1]));
                self.unit()
            }
            "atomic_cxchg" | "atomic_cxchg_weak" => {
                let ok = ord_at(self, 3);
                let fail = ord_at(self, 4);
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::AtomicCas(m, ok, fail, d, a[0], a[1], a[2]));
                let b = self.f.vreg(Cls::I);
                self.emit(Inst::ICmp(Cond::Eq, false, b, d, a[1]));
                Val::L(SmallVRegs::pair(d, b))
            }
            "atomic_fence" | "atomic_compiler_fence" => {
                let o = ord_at(self, 0);
                self.emit(Inst::Fence(o, name == "atomic_compiler_fence"));
                self.unit()
            }
            "spin_loop_hint" => self.unit(),
            n => {
                let mut op = match rmw(n) {
                    Some(op) => op,
                    None => {
                        self.err(self.pos, format!("unknown atomic intrinsic `{}`", n));
                        return self.unit();
                    }
                };
                if let Mem::Int(_, false) = m {
                    op = match op {
                        RmwOp::Max => RmwOp::UMax,
                        RmwOp::Min => RmwOp::UMin,
                        o => o,
                    };
                }
                let o = ord_at(self, 2);
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::AtomicRmw(op, m, o, d, a[0], a[1]));
                Val::L(SmallVRegs::single(d))
            }
        }
    }

    /// Direct calls in the sealed desktop graph. The core revision is part
    /// of every compile seal. Reification and vtables still use normal slots.
    /// Expose layout predicates before branch lowering and keep these leaf
    /// operations out of the optimizer's bounded inline snapshot.
    pub(super) fn core_wrapper(&mut self, d: DefId, args: &[TyId], vals: &[(Val, TyId)], ret: TyId) -> Option<Val> {
        let u = self.u;
        let def = u.prog.def(d);
        let name = u.prog.name(d);
        let covered = |ty: &TyId| super::mono_fold::covered_by_caller(u, &self.b.args, *ty);
        if def.kind == DefKind::Fn {
            if !matches!(name, "size_of" | "align_of" | "needs_drop" | "forget" | "drop" | "replace" | "dangling" | "dangling_mut")
                || !args.iter().all(covered) { return None; }
            return match (name, args, vals) {
                ("size_of" | "align_of" | "needs_drop", [_], []) | ("forget", [_], [_])
                    if u.core_path(&["mem", name]) == Some(d) => self.mem_intrinsic(name, args, vals, ret),
                ("drop", [_], [(v, ty)]) if u.core_path(&["mem", name]) == Some(d) => {
                    self.drop_val(v.clone(), *ty);
                    Some(self.unit())
                }
                ("replace", [ty], [(dst, dt), (src, _)]) if u.core_path(&["mem", name]) == Some(d) => {
                    let p = self.to_leaves(dst.clone(), *dt)[0];
                    let old = self.read_place(&Place::Mem(p, 0), *ty);
                    self.store_val(p, 0, *ty, src.clone());
                    Some(old)
                }
                ("dangling" | "dangling_mut", [_], []) if u.core_path(&["ptr", name]) == Some(d) =>
                    self.mem_intrinsic("align_of", args, vals, ret),
                _ => None,
            };
        }
        if def.kind != DefKind::AssocFn { return None; }
        let lang = |item| u.tcx.lang_items.get(item);
        if name == "collect" && lang(LangItem::Iterator) == Some(def.parent) {
            // The default body is B::from_iter(self). Resolve it with
            // the actual Item. Vec<T> can also have a downstream
            // FromIterator<LocalType> implementation.
            let ([iter, out], [(_, input)]) = (args, vals) else { return None };
            if input != iter || *out != ret { return None; }
            let TyKind::Adt(vec, params, _) = u.tcx.tys.kind(ret) else { return None };
            let [elem, alloc] = u.tcx.tys.list(*params) else { return None };
            if !crate::provided::is_global_alloc(&u.tcx, *alloc) || u.core_path(&["vec", "Vec"]) != Some(*vec) { return None; }
            let item = u.tcx.trait_assoc(&u.prog, def.parent, u.prog.syms.get("Item")?)?;
            let projection = u.tcx.tys.intern(TyKind::Alias(crate::consts::IsRigid::No, AliasTy {
                kind: AliasTyKind::Projection { def_id: item }, args: u.tcx.tys.mk_list(&[*iter]), regions: crate::types::RegionArgsId::EMPTY,
            }));
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            if u.tcx.try_normalize_after_erasing_regions(&u.prog, env, projection).ok()? != *elem { return None; }
            let from = u.core_path(&["iter", "FromIterator"])?;
            let method = u.prog.traits[u.prog.def(from).sub as usize].iter().copied().find(|&it| u.prog.name(it) == "from_iter")?;
            let instance = u.tcx.resolve_instance_raw(&u.prog, env, method, &[ret, *elem, *iter]).ok()?;
            let InstanceKind::Item(target) = instance.def else { return None };
            // The destination still names both substitutions in its key.
            if u.prog.def(target).krate != u.core_crate || instance.compact_args(&u.tcx) != [*elem, *iter] { return None; }
            return Some(self.emit_instance(instance, vals.to_vec(), ret));
        }
        if u.prog.def(def.parent).kind != DefKind::Impl { return None; }
        let implementation = u.tcx.impl_row(&u.prog, def.parent)?;
        let receiver = u.tcx.tys.kind(implementation.self_ty);
        if name == "into_iter" {
            // Only the blanket impl for Iterator returns self unchanged.
            let [(value, ty)] = vals else { return None };
            if matches!(receiver, TyKind::Param(0)) && *ty == ret && !self.is_never(ret)
                && lang(LangItem::IntoIterIntoIter).is_some_and(|method| u.prog.trait_item_def_id.get(&d.skeleton()) == Some(&method))
                && args.iter().all(covered) {
                return Some(value.clone());
            }
            return None;
        }
        if implementation.trait_def().is_some() { return None; }
        if let Some(folded) = super::mono_fold::buffer_args(u, &self.b.args, receiver, name, args) {
            let id = u.fn_id(FnKey::Inst(d, folded));
            return Some(self.emit_call(Callee::Fn(id), vals.to_vec(), ret));
        }
        if !matches!(name, "len" | "as_ptr" | "as_mut_ptr" | "new_unchecked" | "cast" | "cast_const"
            | "cast_mut" | "add" | "sub" | "offset" | "dangling" | "new" | "into_inner")
            || !args.iter().all(covered) { return None; }
        let nonnull = matches!(receiver, TyKind::Adt(ad, ..) if lang(LangItem::NonNull) == Some(*ad));
        match (name, args, vals) {
            ("dangling", [_], []) if nonnull => self.mem_intrinsic("align_of", args, vals, ret),
            ("add" | "offset" | "sub", [_], [_, _]) if nonnull || matches!(receiver, TyKind::Ptr(..)) =>
                self.mem_intrinsic(if name == "sub" { "ptr_sub" } else { "ptr_add" }, args, vals, ret),
            ("len", [_], [(v, ty)]) if lang(LangItem::SliceLen) == Some(d) =>
                Some(Val::L(SmallVRegs::single(self.to_leaves(v.clone(), *ty)[1]))),
            ("as_ptr" | "as_mut_ptr", [_], [(v, ty)]) if matches!(receiver, TyKind::Slice(_)) =>
                Some(Val::L(SmallVRegs::single(self.to_leaves(v.clone(), *ty)[0]))),
            // NonNull is transparent. A cast to a sized pointee strips
            // metadata while changing pointer mutability preserves it.
            ("cast", [_, _], [(v, ty)]) if nonnull || matches!(receiver, TyKind::Ptr(..)) =>
                Some(Val::L(SmallVRegs::single(self.to_leaves(v.clone(), *ty)[0]))),
            ("cast_mut" | "cast_const", [_], [(v, _)]) if matches!(receiver, TyKind::Ptr(..)) => Some(v.clone()),
            ("as_ptr" | "new_unchecked", [_], [(v, _)]) if nonnull => Some(v.clone()),
            ("new", [_], []) if matches!(receiver, TyKind::Adt(ad, ..) if lang(LangItem::AllocLayout) == Some(*ad)) => {
                let word = u.tcx.tys.usize_;
                let size = self.mem_intrinsic("size_of", args, vals, word)?;
                let align = self.mem_intrinsic("align_of", args, vals, word)?;
                Some(self.build_record(ret, 0, vec![(size, word), (align, word)]))
            }
            ("new" | "into_inner", [_], [(v, _)]) if matches!(receiver, TyKind::Adt(ad, ..) if lang(LangItem::ManuallyDrop) == Some(*ad)) =>
                Some(v.clone()),
            _ => None,
        }
    }

    pub(super) fn mem_intrinsic(&mut self, name: &str, gargs: &[TyId], vals: &[(Val, TyId)], t: TyId) -> Option<Val> {
        let g0 = gargs.first().copied();
        let elem = |s: &mut Self| -> (u32, u32) {
            match g0 {
                Some(g) => {
                    let l = s.layout(g);
                    (l.size, l.align)
                }
                None => (0, 1),
            }
        };
        let leaf = |s: &mut Self, k: usize| -> SmallVRegs {
            let (v, ty) = vals[k].clone();
            s.to_leaves(v, ty)
        };
        Some(match name {
            // (a type of 4 GiB or more has its exact size; its values cannot be lowered yet)
            "size_of" | "align_of" if g0.is_some_and(|g| self.u.is_too_big(g)) => match g0.and_then(|g| self.u.saturated_size(g)) {
                Some(size) if name == "size_of" => Val::L(SmallVRegs::single(self.iconst(size as i64))),
                Some(_) => { let g = self.u.tcx.tys.erase_regions(g0.unwrap()); Val::L(SmallVRegs::single(self.iconst(self.u.layout_of(g).align as i64))) }
                // a SizeOverflow: the layout's error
                None => { let _ = elem(self); Val::L(SmallVRegs::single(self.iconst(0))) }
            },
            "size_of" => {
                let (sz, al) = elem(self);
                Val::L(SmallVRegs::single(self.iconst(crate::layout::round_up(sz, al) as i64)))
            }
            "align_of" => {
                let (_, al) = elem(self);
                Val::L(SmallVRegs::single(self.iconst(al as i64)))
            }
            // `T: Copy` of this instance (std's Copy specializations: memcpy paths)
            "is_copy" => {
                let c = match g0 {
                    Some(g) => self.u.is_copy(g),
                    None => false,
                };
                Val::L(SmallVRegs::single(self.iconst(c as i64)))
            }
            // `T: TrustedLen` of this instance (real alloc specializes Vec's extend on it)
            "is_trusted_len" => {
                let c = match (g0, self.u.core_path(&["iter", "TrustedLen"])) {
                    (Some(g), Some(td)) => self.u.tcx.type_implements_trait(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), TraitRef::new(&self.u.tcx.tys, td, &[GenericArg::Type(g)])).must_apply_modulo_regions(),
                    _ => false,
                };
                Val::L(SmallVRegs::single(self.iconst(c as i64)))
            }
            // `T: TrustedRandomAccess(NoCoerce)` of this instance (real core specializes Zip on them)
            "is_trusted_random_access" | "is_trusted_random_access_no_coerce" => {
                let tr = if name == "is_trusted_random_access" { "TrustedRandomAccess" } else { "TrustedRandomAccessNoCoerce" };
                let c = match (g0, self.u.core_path(&["iter", tr])) {
                    (Some(g), Some(td)) => self.u.tcx.type_implements_trait(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), TraitRef::new(&self.u.tcx.tys, td, &[GenericArg::Type(g)])).must_apply_modulo_regions(),
                    _ => false,
                };
                Val::L(SmallVRegs::single(self.iconst(c as i64)))
            }
            // `<T as TrustedRandomAccessNoCoerce>::MAY_HAVE_SIDE_EFFECT` of this instance; false
            // when T is not one (Zip reads it only on its indexed path)
            "may_have_side_effect" => {
                let td = self.u.core_path(&["iter", "TrustedRandomAccessNoCoerce"]);
                let c = match (g0, td) {
                    (Some(g), Some(td)) if self.u.tcx.type_implements_trait(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), TraitRef::new(&self.u.tcx.tys, td, &[GenericArg::Type(g)])).must_apply_modulo_regions() => {
                        self.u.prog.traits[self.u.prog.def(td).sub as usize].iter().copied().find(|it| self.u.prog.name(*it) == "MAY_HAVE_SIDE_EFFECT").map(|c| (c, g))
                    }
                    _ => None,
                };
                match c {
                    Some((c, g)) => self.const_val(c, vec![g], t),
                    None => Val::L(SmallVRegs::single(self.iconst(0))),
                }
            }
            // Primitive scalar values have no padding or inactive enum storage.
            "is_primitive_scalar" => {
                let c = g0.is_some_and(|g| matches!(self.kind_ref(g), TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char));
                Val::L(SmallVRegs::single(self.iconst(c as i64)))
            }
            // `T: Freeze` of this instance (no UnsafeCell inline: std's sort keeps copies)
            "is_freeze" => {
                let c = match g0 {
                    Some(g) => self.u.tcx.is_freeze(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), g),
                    None => false,
                };
                Val::L(SmallVRegs::single(self.iconst(c as i64)))
            }
            "needs_drop" => {
                let nd = match g0 {
                    Some(g) => self.u.tcx.needs_drop(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), g),
                    None => false,
                };
                Val::L(SmallVRegs::single(self.iconst(nd as i64)))
            }
            "drop_in_place" => {
                let p = leaf(self, 0);
                if let Some(g) = g0 {
                    if let TyKind::Dyn(..) = self.kind(g) {
                        // through the vtable's drop entry (0 when the type has no drop)
                        self.rt_note(rt_virtual_note(self.u, g, VT_DROP));
                        let fp = self.f.vreg(Cls::I);
                        let pm = self.pmem();
                        self.emit(Inst::Load(pm, fp, p[1], (VT_DROP * self.pb()) as i32));
                        let yes = self.f.block();
                        let join = self.f.block();
                        self.term(Term::Branch(fp, yes, join));
                        self.switch(yes);
                        self.emit(Inst::Call(Callee::Indirect(fp), vec![p[0]], Vec::new()));
                        self.goto(join);
                        self.switch(join);
                    } else if p.len() == 2 && self.unsized_ty(g) {
                        // `*mut [T]` (or a struct with a slice tail): every element (rustc
                        // drop_in_place::<[T]> loops over the length)
                        self.drop_unsized(p[0], p[1], g);
                    } else if self.needs_drop_glue(g) {
                        // a call like any other: its unwind edge runs this frame's cleanup (the
                        // value dropped here is not part of it)
                        let id = self.u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, g));
                        self.emit(Inst::Call(Callee::Fn(id), vec![p[0]], Vec::new()));
                    }
                }
                self.unit()
            }
            "transmute" => {
                // reinterpret the bits: through memory, so any two same-size types work
                let (v, st) = vals[0].clone();
                let dt = match gargs.get(1) {
                    Some(d) => *d,
                    None => t,
                };
                let (ls, ld) = (self.layout(st), self.layout(dt));
                if ls.size != ld.size {
                    let (a, b) = (crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, st), crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, dt));
                    self.err(self.pos, format!("transmute between types of different sizes (`{}` {} bytes, `{}` {} bytes)", a, ls.size, b, ld.size));
                    return Some(self.dummy_val(dt));
                }
                let slot = {
                    let big = if ls.align >= ld.align { st } else { dt };
                    self.new_slot_for(big)
                };
                self.store_val(slot, 0, st, v);
                self.load_val(slot, 0, dt)
            }
            "size_of_val" | "align_of_val" => {
                // of the value behind a (possibly fat) pointer
                let p = leaf(self, 0);
                let g = match g0 {
                    Some(g) => g,
                    None => return Some(self.unit()),
                };
                let size = name == "size_of_val";
                let r = match self.kind(g) {
                    TyKind::Dyn(..) => {
                        let d = self.f.vreg(Cls::I);
                        let w = if size { VT_SIZE } else { VT_ALIGN };
                        let pm = self.pmem();
                        self.emit(Inst::Load(pm, d, p[1], (w * self.pb()) as i32));
                        d
                    }
                    TyKind::Slice(e) if size => {
                        let el = self.layout(e);
                        let k = self.iconst(crate::layout::round_up(el.size, el.align) as i64);
                        let d = self.f.vreg(Cls::I);
                        self.emit(Inst::IBin(IOp::Mul, U64, d, p[1], k));
                        d
                    }
                    TyKind::Str if size => p[1],
                    TyKind::Slice(e) => {
                        let el = self.layout(e);
                        self.iconst(el.align as i64)
                    }
                    TyKind::Str => self.iconst(1),
                    // a struct / tuple with an unsized tail (CStr { inner: [c_char] }, Path,
                    // Fat<dyn Tr>): the sized prefix plus the tail, aligned (rustc
                    // size_and_align_of_dst)
                    _ if self.unsized_ty(g) && p.len() == 2 => {
                        let tail = {
                            let u = self.u;
                            u.lay.unsized_tail(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, g)
                        };
                        let l = self.layout(g);
                        match tail.map(|(o, tt)| (o, tt, self.kind(tt))) {
                            Some((off, _, TyKind::Slice(e))) => {
                                let el = self.layout(e);
                                let stride = crate::layout::round_up(el.size, el.align) as i64;
                                if size {
                                    let n = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBinI(IOp::Mul, U64, n, p[1], stride));
                                    let e2 = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBinI(IOp::Add, U64, e2, n, off as i64 + l.align as i64 - 1));
                                    let r = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBinI(IOp::And, U64, r, e2, -(l.align as i64)));
                                    r
                                } else {
                                    self.iconst(l.align as i64)
                                }
                            }
                            Some((off, _, TyKind::Str)) => {
                                if size {
                                    let e2 = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBinI(IOp::Add, U64, e2, p[1], off as i64 + l.align as i64 - 1));
                                    let r = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBinI(IOp::And, U64, r, e2, -(l.align as i64)));
                                    r
                                } else {
                                    self.iconst(l.align as i64)
                                }
                            }
                            Some((_, _, TyKind::Dyn(..))) => {
                                // the tail at the end of the sized fields rounded up to the dynamic
                                // type's alignment; the whole rounded up to the larger alignment
                                let pa = self.sized_prefix_align(g) as i64;
                                let unaligned = {
                                    let mut m = 0u32;
                                    if let TyKind::Adt(d, args, _) = self.kind(g) {
                                        if let Some(adt) = self.u.tcx.adts.get(&d) {
                                            let fs = adt.variants[0].fields.clone();
                                            for j in 0..fs.len().saturating_sub(1) {
                                                let ft = self.u.tcx.field_ty(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), d, 0, j as u32, self.u.tcx.tys.list(args));
                                                let sz = self.layout(ft).size;
                                                m = m.max(l.fields.get(j).copied().unwrap_or(0) + sz);
                                            }
                                        }
                                    }
                                    m as i64
                                };
                                let vs = self.f.vreg(Cls::I);
                                let pm = self.pmem();
                                self.emit(Inst::Load(pm, vs, p[1], (VT_SIZE * self.pb()) as i32));
                                let va0 = self.f.vreg(Cls::I);
                                self.emit(Inst::Load(pm, va0, p[1], (VT_ALIGN * self.pb()) as i32));
                                // `repr(packed(n))`: the tail's alignment is capped at n (rustc:
                                // packed structs clamp every field's alignment, the dynamic one too)
                                let packed = match self.kind(g) {
                                    TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d).map_or(0, |a| a.repr_packed),
                                    _ => 0,
                                };
                                let va = if packed > 0 {
                                    let pn = self.iconst(packed as i64);
                                    let c0 = self.f.vreg(Cls::I);
                                    self.emit(Inst::ICmp(Cond::Lt, false, c0, va0, pn));
                                    let v = self.f.vreg(Cls::I);
                                    self.emit(Inst::Sel(v, c0, va0, pn));
                                    v
                                } else {
                                    va0
                                };
                                let pa = if packed > 0 { pa.min(packed as i64) } else { pa };
                                let pk = self.iconst(pa);
                                let c = self.f.vreg(Cls::I);
                                self.emit(Inst::ICmp(Cond::Lt, false, c, va, pk));
                                let al = self.f.vreg(Cls::I);
                                self.emit(Inst::Sel(al, c, pk, va));
                                if size {
                                    // offset = align_to(unaligned, va); size = align_to(offset + vs, al)
                                    let am1 = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBinI(IOp::Sub, U64, am1, va, 1));
                                    let t1 = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBinI(IOp::Add, U64, t1, am1, unaligned));
                                    let nva = self.f.vreg(Cls::I);
                                    let z = self.iconst(0);
                                    self.emit(Inst::IBin(IOp::Sub, U64, nva, z, va));
                                    let off = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBin(IOp::And, U64, off, t1, nva));
                                    let end = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBin(IOp::Add, U64, end, off, vs));
                                    let alm1 = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBinI(IOp::Sub, U64, alm1, al, 1));
                                    let t2 = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBin(IOp::Add, U64, t2, end, alm1));
                                    let nal = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBin(IOp::Sub, U64, nal, z, al));
                                    let r = self.f.vreg(Cls::I);
                                    self.emit(Inst::IBin(IOp::And, U64, r, t2, nal));
                                    r
                                } else {
                                    al
                                }
                            }
                            _ => self.iconst(if size { crate::layout::round_up(l.size, l.align) } else { l.align } as i64),
                        }
                    }
                    _ => {
                        let l = self.layout(g);
                        self.iconst(if size { crate::layout::round_up(l.size, l.align) } else { l.align } as i64)
                    }
                };
                Val::L(SmallVRegs::single(r))
            }
            "ptr_read" => {
                let p = leaf(self, 0);
                let g = g0?;
                self.read_place(&Place::Mem(p[0], 0), g)
            }
            "ptr_write" => {
                let p = leaf(self, 0);
                let g = g0?;
                let v = vals[1].0.clone();
                self.store_val(p[0], 0, g, v);
                self.unit()
            }
            // volatile accesses (rustc volatile_load / volatile_store: LLVM `load volatile`):
            // scalars as AtomicLoad / AtomicStore with AtomOrd::Volatile, which no pass removes,
            // merges, forwards or reorders. A larger value: a volatile access of its first byte
            // keeps the access (and its fault) in place, the value moves as an ordinary read/write.
            "volatile_load" | "volatile_store" => {
                use relax_backend::rir::AtomOrd;
                let p = leaf(self, 0);
                let g = g0?;
                let size = self.layout(g).size;
                let kind = self.kind(g);
                let scalar = match kind {
                    TyKind::Int(_) | TyKind::Bool | TyKind::Char => Some((Mem::Int(self.int_ty(g).bits / 8, self.int_ty(g).signed), None)),
                    TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::Ref(..) if size == self.pb() => Some((self.pmem(), None)),
                    TyKind::Float(_) if size == 4 || size == 8 => Some((Mem::Int(size as u8, false), Some(size == 8))),
                    _ => None,
                };
                if name == "volatile_load" {
                    match scalar {
                        Some((m, float)) => {
                            let d = self.f.vreg(Cls::I);
                            self.emit(Inst::AtomicLoad(m, AtomOrd::Volatile, d, p[0]));
                            match float {
                                Some(f64_) => {
                                    let x = self.f.vreg(if f64_ { Cls::F64 } else { Cls::F32 });
                                    self.emit(Inst::Conv(Conv::BitsToF(f64_), x, d));
                                    Val::L(SmallVRegs::single(x))
                                }
                                None => Val::L(SmallVRegs::single(d)),
                            }
                        }
                        None => {
                            if size > 0 {
                                let d = self.f.vreg(Cls::I);
                                self.emit(Inst::AtomicLoad(Mem::Int(1, false), AtomOrd::Volatile, d, p[0]));
                            }
                            self.read_place(&Place::Mem(p[0], 0), g)
                        }
                    }
                } else {
                    let v = vals[1].0.clone();
                    match scalar {
                        Some((m, float)) => {
                            let r = self.to_leaves(v, g);
                            let w = match float {
                                Some(f64_) => {
                                    let b = self.f.vreg(Cls::I);
                                    self.emit(Inst::Conv(Conv::FToBits(f64_), b, r[0]));
                                    b
                                }
                                None => r[0],
                            };
                            self.emit(Inst::AtomicStore(m, AtomOrd::Volatile, p[0], w));
                        }
                        None => {
                            if size > 0 {
                                let d = self.f.vreg(Cls::I);
                                self.emit(Inst::AtomicLoad(Mem::Int(1, false), AtomOrd::Volatile, d, p[0]));
                            }
                            self.store_val(p[0], 0, g, v);
                        }
                    }
                    self.unit()
                }
            }
            "ptr_add" | "ptr_add_mut" => {
                let p = leaf(self, 0);
                let n = leaf(self, 1);
                let (sz, al) = elem(self);
                let stride = crate::layout::round_up(sz, al) as i64;
                // address arithmetic at the pointer's width (wasm32: i32, as rustc's)
                let pt = self.ptr_ty();
                let off = self.f.vreg(Cls::I);
                self.emit(Inst::IBinI(IOp::Mul, pt, off, n[0], stride));
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Add, pt, d, p[0], off));
                // in bounds (core's `add` / `offset`): non-null when `p` is (fold_nonnull).
                // `arith_offset` below wraps and is never marked
                self.f.nonnull.push(d);
                Val::L(SmallVRegs::single(d))
            }
            // `p - n * stride` (core's in-bounds `sub`)
            "ptr_sub" => {
                let p = leaf(self, 0);
                let n = leaf(self, 1);
                let (sz, al) = elem(self);
                let stride = crate::layout::round_up(sz, al) as i64;
                let k = self.iconst(stride);
                let pt = self.ptr_ty();
                let off = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Mul, pt, off, n[0], k));
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Sub, pt, d, p[0], off));
                self.f.nonnull.push(d);
                Val::L(SmallVRegs::single(d))
            }
            // wrapping element offset (two's complement: the same instructions as ptr_add)
            "arith_offset" => {
                let p = leaf(self, 0);
                let n = leaf(self, 1);
                let (sz, al) = elem(self);
                let stride = crate::layout::round_up(sz, al) as i64;
                let pt = self.ptr_ty();
                let off = self.f.vreg(Cls::I);
                self.emit(Inst::IBinI(IOp::Mul, pt, off, n[0], stride));
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Add, pt, d, p[0], off));
                Val::L(SmallVRegs::single(d))
            }
            // (p - origin) / stride, exact by contract (signed)
            "ptr_offset_from" => {
                let p = leaf(self, 0);
                let o = leaf(self, 1);
                let (sz, al) = elem(self);
                let stride = crate::layout::round_up(sz, al).max(1) as i64;
                let diff = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::Sub, U64, diff, p[0], o[0]));
                if stride == 1 { Val::L(SmallVRegs::single(diff)) } else {
                    let k = self.iconst(stride);
                    let d = self.f.vreg(Cls::I);
                    self.emit(Inst::IBin(IOp::Div, I64, d, diff, k));
                    Val::L(SmallVRegs::single(d))
                }
            }
            "ptr_is_null" => {
                let p = leaf(self, 0);
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::ICmpI(Cond::Eq, false, d, p[0], 0));
                Val::L(SmallVRegs::single(d))
            }
            "slice_from_raw" | "slice_from_raw_mut" | "str_from_raw" => {
                let p = leaf(self, 0);
                let n = leaf(self, 1);
                Val::L(SmallVRegs::pair(p[0], n[0]))
            }
            "slice_ptr" => {
                let s2 = leaf(self, 0);
                Val::L(SmallVRegs::single(s2[0]))
            }
            "null_mut" => Val::L(SmallVRegs::single(self.iconst(0))),
            "forget" => self.unit(),
            "copy_nonoverlapping" => {
                // byte copy loop: n * size bytes
                let src = leaf(self, 0);
                let dst = leaf(self, 1);
                let n = leaf(self, 2);
                let (sz, al) = elem(self);
                let stride = crate::layout::round_up(sz, al) as i64;
                let bytes = self.f.vreg(Cls::I);
                self.emit(Inst::IBinI(IOp::Mul, U64, bytes, n[0], stride));
                let rt = self.u.rs.memcpy;
                self.emit(Inst::Call(Callee::Host(rt), vec![dst[0], src[0], bytes], Vec::new()));
                self.unit()
            }
            "copy" | "write_bytes" => {
                // memmove(dst, src, n * size) / memset(dst, b, n * size)
                let (sz, al) = elem(self);
                let stride = crate::layout::round_up(sz, al) as i64;
                let n = leaf(self, 2);
                let bytes = self.f.vreg(Cls::I);
                self.emit(Inst::IBinI(IOp::Mul, U64, bytes, n[0], stride));
                if name == "copy" {
                    let src = leaf(self, 0);
                    let dst = leaf(self, 1);
                    let rt = self.u.rs.memmove;
                    self.emit(Inst::Call(Callee::Host(rt), vec![dst[0], src[0], bytes], Vec::new()));
                } else {
                    let dst = leaf(self, 0);
                    let b = leaf(self, 1);
                    let rt = self.u.rs.memset;
                    self.emit(Inst::Call(Callee::Host(rt), vec![dst[0], b[0], bytes], Vec::new()));
                }
                self.unit()
            }
            "zeroed" => {
                let g = g0?;
                let l = self.layout(g);
                let slot = self.new_slot_for(g);
                let z = self.iconst(0);
                let n = self.iconst(l.size as i64);
                let rt = self.u.rs.memset;
                self.emit(Inst::Call(Callee::Host(rt), vec![slot, z, n], Vec::new()));
                self.load_val(slot, 0, g)
            }
            // rustc_codegen_llvm (intrinsic black_box): the value goes to the result's place and
            // an empty asm block takes its address with a memory clobber (a ZST: the clobber
            // alone), so no pass sees through it: the value is made, kept and read back. (As an
            // identity it was dead after a call, which then became a sibling call: the frame
            // that held the value was gone from the stack a live edit's landing check reads.)
            "black_box" => {
                let g = g0?;
                if self.layout(g).size == 0 {
                    self.emit(Inst::Call(Callee::Asm(Box::new(AsmBlock::opaque(Vec::new()))), Vec::new(), Vec::new()));
                    vals[0].0.clone()
                } else {
                    let slot = self.new_slot_for(g);
                    self.store_val(slot, 0, g, vals[0].0.clone());
                    self.emit(Inst::Call(Callee::Asm(Box::new(AsmBlock::opaque(vec![relax_backend::asm::PReg::int(0)]))), vec![slot], Vec::new()));
                    self.load_val(slot, 0, g)
                }
            }
            "type_name" => {
                let s = match g0 {
                    Some(g) => crate::typeck::type_name(&self.u.prog, &self.u.tcx, g),
                    None => String::new(),
                };
                // one copy per content (rustc interns the const-evaluated string's allocation)
                let addr = self.u.lit_data(s.as_bytes());
                let addr = self.u.data_sym(addr);
                let p = self.f.vreg(Cls::I);
                self.emit(Inst::Addr(p, addr));
                let l = self.iconst(s.len() as i64);
                Val::L(SmallVRegs::pair(p, l))
            }
            "type_id" | "type_id_hi" => {
                // a stable 128-bit hash of the canonical type (stable.rs), independent of TyId
                // numbering, so cached code and parallel interning agree (relax-cache.md C0)
                let h = g0.map_or(0, |g| crate::stable::type_hash(&self.u.prog, &self.u.tcx, g));
                let v = if name == "type_id" { h as u64 } else { (h >> 64) as u64 };
                Val::L(SmallVRegs::single(self.iconst(v as i64)))
            }
            "discriminant_value" => {
                let p = leaf(self, 0);
                let g = g0?;
                let l = self.layout(g);
                // the tag holds the discriminant itself
                let _ = &l;
                match self.load_disc(p[0], 0, g, true) {
                    Some(d) if matches!(self.kind(g), TyKind::Adt(..)) => Val::L(d),
                    _ => Val::L(SmallVRegs::single(self.iconst(0))),
                }
            }
            _ => {
                let _ = t;
                return None;
            }
        })
    }

    /// Materialize an aggregate only when it is currently held as scalar leaves.
    pub(super) fn vx_operand(&mut self, v: Val, ty: TyId) -> VReg {
        if self.layout(ty).size != 16 {
            self.err(self.pos, "SIMD operands must be exactly 16 bytes".into());
            let r = self.f.vreg(Cls::V128);
            self.emit(Inst::VConst(r, 0));
            return r;
        }
        let (base, off) = match v {
            Val::M(base, off) => (base, off),
            v => {
                let base = self.new_slot_for(ty);
                self.store_val(base, 0, ty, v);
                (base, 0)
            }
        };
        let r = self.f.vreg(Cls::V128);
        self.emit(Inst::VLoad(r, base, off));
        r
    }

    pub(super) fn vx_intrinsic(&mut self, name: &str, vals: &[(Val, TyId)], t: TyId) -> Val {
        let arity = match name {
            "vx_binary" | "vx_unary" | "vx_ternary" => 4,
            "vx_splat" | "vx_store" | "vx_narrow" | "vx_table" | "vx_mask" => 2,
            "vx_load" | "vx_sha1h" => 1,
            "vx_blend" | "vx_sha1rnds4" | "vx_crc32" | "vx_crc32c" => 3,
            _ => {
                self.err(self.pos, "unknown SIMD intrinsic".into());
                return self.dummy_val(t);
            }
        };
        if vals.len() != arity {
            self.err(self.pos, "invalid SIMD intrinsic argument count".into());
            return self.dummy_val(t);
        }
        if name == "vx_narrow" && self.layout(t).size != 8 {
            self.err(self.pos, "SIMD narrowing result must be exactly 8 bytes".into());
            return self.dummy_val(t);
        }
        let scalar = |s: &mut Self, k: usize| s.to_leaves(vals[k].0.clone(), vals[k].1)[0];
        let constant = |s: &mut Self, k: usize| -> i64 {
            let r = scalar(s, k);
            let insts = &s.f.blocks[s.cur as usize].insts;
            if let Some(x) = const_of(insts, insts.len(), r) {
                return x;
            }
            s.err(s.pos, "SIMD selector must be a compile-time constant".into());
            0
        };
        let vector = |s: &mut Self, k: usize| s.vx_operand(vals[k].0.clone(), vals[k].1);
        let d = self.f.vreg(Cls::V128);
        if name == "vx_sha1rnds4" {
            let func = constant(self, 2);
            if !(0..=3).contains(&func) {
                self.err(self.pos, "SHA1RNDS4 selector must be in 0..=3".into());
                return self.dummy_val(t);
            }
            let a = vector(self, 0);
            let b = vector(self, 1);
            self.emit(Inst::VX(VX::X86Sha1Rnds4(func as u8), d, a, b));
        } else if name == "vx_crc32" || name == "vx_crc32c" {
            // Arm __crc32{b,h,w,d}(crc, data): crc32{b,h,w,x} of the data's low `bytes` bytes,
            // std's aarch64 module asks for it only on aarch64 targets; vx_crc32c: CRC-32C, Arm
            // __crc32c{b,h,w,d} (crc32c{b,h,w,x}) and x86 _mm_crc32_u8/16/32/64 (SSE4.2 crc32),
            // on aarch64 and x86_64 targets
            let castagnoli = name == "vx_crc32c";
            let bytes = constant(self, 2);
            let target = &self.u.prog.session.options.target;
            if !matches!(bytes, 1 | 2 | 4 | 8) || !(target.starts_with("aarch64") || castagnoli && target.starts_with("x86_64")) {
                let msg = if castagnoli { "vx_crc32c: (crc, data, bytes 1/2/4/8) on an aarch64 or x86_64 target" } else { "vx_crc32: (crc, data, bytes 1/2/4/8) on an aarch64 target" };
                self.err(self.pos, msg.into());
                return self.dummy_val(t);
            }
            let crc = scalar(self, 0);
            let data = scalar(self, 1);
            let r = self.f.vreg(Cls::I);
            let op = match (bytes, castagnoli) {
                (1, false) => IOp::Crc32B,
                (2, false) => IOp::Crc32H,
                (4, false) => IOp::Crc32W,
                (_, false) => IOp::Crc32X,
                (1, true) => IOp::Crc32CB,
                (2, true) => IOp::Crc32CH,
                (4, true) => IOp::Crc32CW,
                (_, true) => IOp::Crc32CX,
            };
            self.emit(Inst::IBin(op, IntTy { bits: 64, signed: false }, r, crc, data));
            return Val::L(SmallVRegs::single(r));
        } else if name == "vx_sha1h" {
            let x = scalar(self, 0);
            let a = self.f.vreg(Cls::V128);
            let r = self.f.vreg(Cls::I);
            self.emit(Inst::VX(VX::FromLo64, a, x, x));
            self.emit(Inst::VX(VX::ArmSha1H, d, a, a));
            self.emit(Inst::VX(VX::Extract(VW::S, 0), r, d, d));
            return Val::L(SmallVRegs::single(r));
        } else if name == "vx_ternary" {
            let selector = constant(self, 3);
            if selector == 10 {
                // NEON BSL: bitwise a ? b : c (a is the mask)
                let a = vector(self, 0);
                let b = vector(self, 1);
                let c = vector(self, 2);
                self.emit(Inst::VSel(d, a, b, c));
                return self.vx_result(d, t);
            }
            if selector == 8 || selector == 9 {
                // NEON FMLA / FMLS .4s: a + b * c, a - b * c, fused (one rounding, the
                // instruction's own NaN rules).
                let a = vector(self, 0);
                let b = vector(self, 1);
                let c = vector(self, 2);
                self.emit(Inst::VFma(selector == 9, false, false, false, d, b, c, a));
                return self.vx_result(d, t);
            }
            if (11..=18).contains(&selector) {
                // x86 FMA3 .ps (11..14) and .pd (15..18): a * b + c, a * b - c, -(a * b) + c,
                // -(a * b) - c, fused, a NaN operand passing on with its own sign (vfmadd /
                // vfmsub / vfnmadd / vfnmsub)
                let a = vector(self, 0);
                let b = vector(self, 1);
                let c = vector(self, 2);
                let k = (selector - 11) % 4;
                self.emit(Inst::VFma(k >= 2, k & 1 != 0, true, selector >= 15, d, a, b, c));
                return self.vx_result(d, t);
            }
            let op = match selector {
                0 => VX::X86Sha256Rnds2,
                1 => VX::ArmSha1C,
                2 => VX::ArmSha1P,
                3 => VX::ArmSha1M,
                4 => VX::ArmSha1Su0,
                5 => VX::ArmSha256H,
                6 => VX::ArmSha256H2,
                7 => VX::ArmSha256Su1,
                _ => {
                    self.err(self.pos, "invalid SIMD ternary selector".into());
                    return self.dummy_val(t);
                }
            };
            let a = vector(self, 0);
            let b = if (1..=3).contains(&selector) {
                if self.layout(vals[1].1).size != 4 {
                    self.err(self.pos, "SHA1C/P/M hash_e must be a u32 scalar".into());
                    return self.dummy_val(t);
                }
                let x = scalar(self, 1);
                let v = self.f.vreg(Cls::V128);
                self.emit(Inst::VX(VX::FromLo64, v, x, x));
                v
            } else {
                vector(self, 1)
            };
            let c = vector(self, 2);
            self.emit(Inst::VX3(op, d, a, b, c));
        } else if name == "vx_load" {
            let p = scalar(self, 0);
            self.emit(Inst::VLoad(d, p, 0));
        } else if name == "vx_store" {
            let p = scalar(self, 0);
            let a = vector(self, 1);
            self.emit(Inst::VStore(p, 0, a));
            return Val::L(SmallVRegs::default());
        } else if name == "vx_narrow" {
            let mut a = vector(self, 0);
            let op = constant(self, 1);
            if op == 30 {
                let k = self.iconst(255);
                let lim = self.f.vreg(Cls::V128);
                let clamped = self.f.vreg(Cls::V128);
                self.emit(Inst::VX(VX::Splat(VW::H), lim, k, k));
                self.emit(Inst::VX(VX::MinU(VW::H), clamped, a, lim));
                a = clamped;
            }
            let pack = match op {
                19 | 30 => VX::PackUsH,
                20 => VX::PackSsH,
                21 => VX::PackSsS,
                _ => {
                    self.err(self.pos, "invalid SIMD narrow selector".into());
                    VX::PackUsH
                }
            };
            self.emit(Inst::VX(pack, d, a, a));
            let lo = self.f.vreg(Cls::I);
            self.emit(Inst::VX(VX::Extract(VW::D, 0), lo, d, d));
            let base = self.new_slot_for(t);
            self.emit(Inst::Store(Mem::Int(8, false), base, 0, lo));
            return Val::M(base, 0);
        } else if name == "vx_table" {
            let a = vector(self, 0);
            let b = vector(self, 1);
            // pshufb wraps indices 16..127; NEON tbl must zero them.
            let k = self.iconst(16);
            let lim = self.f.vreg(Cls::V128);
            let clamped = self.f.vreg(Cls::V128);
            let bad = self.f.vreg(Cls::V128);
            let indices = self.f.vreg(Cls::V128);
            self.emit(Inst::VX(VX::Splat(VW::B), lim, k, k));
            self.emit(Inst::VX(VX::MinU(VW::B), clamped, b, lim));
            self.emit(Inst::VX(VX::CmpEq(VW::B), bad, clamped, lim));
            self.emit(Inst::VX(VX::Or, indices, b, bad));
            self.emit(Inst::VX(VX::ByteShuffle, d, a, indices));
        } else if name == "vx_mask" {
            // the top bit of each lane of the given width (pmovmskb / movmskps / movmskpd)
            let op = match constant(self, 1) {
                8 => VX::MoveMaskB,
                32 => VX::MoveMask(VW::S),
                64 => VX::MoveMask(VW::D),
                _ => {
                    self.err(self.pos, "invalid SIMD mask lane width".into());
                    return self.dummy_val(t);
                }
            };
            let a = vector(self, 0);
            let r = self.f.vreg(Cls::I);
            self.emit(Inst::VX(op, r, a, a));
            return Val::L(SmallVRegs::single(r));
        } else if name == "vx_blend" {
            let a = vector(self, 0);
            let b = vector(self, 1);
            let m = vector(self, 2);
            let z = self.f.vreg(Cls::V128);
            let mask = self.f.vreg(Cls::V128);
            self.emit(Inst::VConst(z, 0));
            self.emit(Inst::VX(VX::CmpGtS(VW::B), mask, z, m));
            self.emit(Inst::VSel(d, mask, b, a));
        } else {
            let wi = if name == "vx_binary" {
                3
            } else if name == "vx_splat" {
                1
            } else {
                2
            };
            let w = match constant(self, wi) {
                8 => VW::B,
                16 => VW::H,
                32 => VW::S,
                64 => VW::D,
                _ => {
                    self.err(self.pos, "invalid SIMD lane width".into());
                    VW::B
                }
            };
            if name == "vx_splat" {
                let a = scalar(self, 0);
                self.emit(Inst::VX(VX::Splat(w), d, a, a));
            } else {
                let op = constant(self, if name == "vx_binary" { 2 } else { 1 });
                // Reject combinations the backends cannot encode, rather than silently
                // emitting an unrelated instruction (notably mul/min/max .2d).
                let valid = if name == "vx_binary" {
                    match op {
                        0 | 1 | 6..=11 | 17 | 18 | 29 => true,
                        2..=5 | 16 => matches!(w, VW::B | VW::H),
                        12..=15 => w != VW::D,
                        19 | 20 | 23 => w == VW::H,
                        21 | 22 => w == VW::S,
                        24 | 25 | 27 => w == VW::B,
                        26 => matches!(w, VW::H | VW::S),
                        // the SSE float ops: f32 (_ps) and f64 (_pd) lanes
                        40..=51 => matches!(w, VW::S | VW::D),
                        52 | 53 | 60..=63 | 70..=74 | 80 | 81 => w == VW::S,
                        90..=93 => w == VW::D,
                        _ => false,
                    }
                } else {
                    match op {
                        0..=3 => true,
                        7 | 8 | 10 | 11 => matches!(w, VW::S | VW::D),
                        4 | 9 => w == VW::S,
                        5 | 6 => w == VW::B,
                        _ => false,
                    }
                };
                if !valid {
                    self.err(self.pos, "unsupported SIMD selector/lane width combination".into());
                    return self.dummy_val(t);
                }
                let a = vector(self, 0);
                if name == "vx_binary" {
                    let b = vector(self, 1);
                    let vx = match op {
                        0 => VX::Add(w),
                        1 => VX::Sub(w),
                        2 => VX::AddSatS(w),
                        3 => VX::AddSatU(w),
                        4 => VX::SubSatS(w),
                        5 => VX::SubSatU(w),
                        6 => VX::And,
                        7 => VX::Or,
                        8 => VX::Xor,
                        9 => VX::AndNot,
                        10 => VX::CmpEq(w),
                        11 => VX::CmpGtS(w),
                        12 => VX::MinS(w),
                        13 => VX::MinU(w),
                        14 => VX::MaxS(w),
                        15 => VX::MaxU(w),
                        16 => VX::AvgU(w),
                        17 => VX::ZipLo(w),
                        18 => VX::ZipHi(w),
                        19 => VX::PackUsH,
                        20 => VX::PackSsH,
                        21 => VX::PackSsS,
                        22 => VX::PackUsS,
                        23 => VX::MaddH,
                        24 => VX::SadU8,
                        25 => VX::ByteShuffle,
                        26 => VX::MulLo(w),
                        27 => VX::MaddUbs,
                        70 => VX::X86Sha1NextE,
                        71 => VX::X86Sha1Msg1,
                        72 => VX::X86Sha1Msg2,
                        73 => VX::X86Sha256Msg1,
                        74 => VX::X86Sha256Msg2,
                        80 => VX::ArmSha1Su1,
                        81 => VX::ArmSha256Su0,
                        // carry-less product of a 64-bit lane of a and one of b (pclmulqdq / pmull)
                        90..=93 => VX::Clmul((op - 90) as u8),
                        29 => {
                            // Unsigned comparison = signed comparison after sign-bit bias.
                            let k = self.iconst((1u64 << (w.bits() - 1)) as i64);
                            let sign = self.f.vreg(Cls::V128);
                            let aa = self.f.vreg(Cls::V128);
                            let bb = self.f.vreg(Cls::V128);
                            self.emit(Inst::VX(VX::Splat(w), sign, k, k));
                            self.emit(Inst::VX(VX::Xor, aa, a, sign));
                            self.emit(Inst::VX(VX::Xor, bb, b, sign));
                            self.emit(Inst::VX(VX::CmpGtS(w), d, aa, bb));
                            return self.vx_result(d, t);
                        }
                        40..=53 | 60..=63 => {
                            let fop = match op {
                                40 => VX::FAdd(w, NanBits::Intel),
                                60 => VX::FAdd(VW::S, NanBits::Neon),
                                41 => VX::FSub(w, NanBits::Intel),
                                61 => VX::FSub(VW::S, NanBits::Neon),
                                42 => VX::FMul(w, NanBits::Intel),
                                62 => VX::FMul(VW::S, NanBits::Neon),
                                43 => VX::FDiv(w, NanBits::Intel),
                                63 => VX::FDiv(VW::S, NanBits::Neon),
                                44 => VX::FMinLt(w),
                                45 => VX::FMaxGt(w),
                                46 => VX::FCmp(Cond::Eq, w),
                                47 => VX::FCmp(Cond::Ne, w),
                                48 => VX::FCmp(Cond::Lt, w),
                                49 => VX::FCmp(Cond::Le, w),
                                50 => VX::FCmp(Cond::Gt, w),
                                52 => VX::FMinNeon(VW::S),
                                53 => VX::FMaxNeon(VW::S),
                                _ => VX::FCmp(Cond::Ge, w),
                            };
                            self.emit(Inst::VX(fop, d, a, b));
                            return self.vx_result(d, t);
                        }
                        _ => {
                            self.err(self.pos, "invalid SIMD binary selector".into());
                            VX::And
                        }
                    };
                    self.emit(Inst::VX(vx, d, a, b));
                } else {
                    let k = constant(self, 3).clamp(0, 255) as u8;
                    let vx = match op {
                        0 if w == VW::D => {
                            let z = self.f.vreg(Cls::V128);
                            let neg = self.f.vreg(Cls::V128);
                            let mask = self.f.vreg(Cls::V128);
                            self.emit(Inst::VConst(z, 0));
                            self.emit(Inst::VX(VX::Sub(w), neg, z, a));
                            self.emit(Inst::VX(VX::CmpGtS(w), mask, z, a));
                            self.emit(Inst::VSel(d, mask, neg, a));
                            return self.vx_result(d, t);
                        }
                        0 => VX::Abs(w),
                        1 => VX::ShlI(w, k),
                        2 => VX::ShrUI(w, k),
                        3 => VX::ShrSI(w, k),
                        4 => VX::ShufS(k),
                        5 => VX::BytesShrI(k),
                        6 => VX::BytesShlI(k),
                        7 | 9 => {
                            self.emit(Inst::VX(VX::FSqrt(w, if op == 7 { NanBits::Intel } else { NanBits::Neon }), d, a, a));
                            return self.vx_result(d, t);
                        }
                        8 => {
                            self.emit(Inst::VX(VX::FAbs(w), d, a, a));
                            return self.vx_result(d, t);
                        }
                        10 => {
                            self.emit(Inst::VX(VX::FNeg(w), d, a, a));
                            return self.vx_result(d, t);
                        }
                        11 => {
                            // SSE4.1 roundps/roundpd immediate rounding (imm & 3)
                            let r = [RoundTo::Even, RoundTo::Floor, RoundTo::Ceil, RoundTo::Trunc][(k & 3) as usize];
                            self.emit(Inst::VX(VX::FRound(w, r), d, a, a));
                            return self.vx_result(d, t);
                        }
                        _ => {
                            self.err(self.pos, "invalid SIMD unary selector".into());
                            VX::Abs(w)
                        }
                    };
                    self.emit(Inst::VX(vx, d, a, a));
                }
            }
        }
        self.vx_result(d, t)
    }

    pub(super) fn vx_result(&mut self, r: VReg, t: TyId) -> Val {
        if self.layout(t).size != 16 {
            self.err(self.pos, "SIMD results must be exactly 16 bytes".into());
            return self.dummy_val(t);
        }
        let base = self.new_slot_for(t);
        self.emit(Inst::VStore(base, 0, r));
        Val::M(base, 0)
    }

    /// The allocator shim (rustc_codegen_ssa base.rs allocator_shim / codegen_allocator: `__rust_<op>`
    /// calls `__rg_<op>` of the program's `#[global_allocator]`, else the default `__rdl_<op>`):
    /// core::heap::__rg_<op>::<A>(&STATIC, args) or core::heap::__rdl_<op>(args). A program whose
    /// domains route to its allocator calls the checked `__rg_checked_<op>` instead, except for
    /// the loader's own `loader_<op>` calls.
    pub(super) fn allocator_shim(&mut self, op: &str, vals: &[(Val, TyId)], t: TyId) -> Val {
        // Both the default and custom branches depend on the receiver's allocator.
        self.f.used_features |= IrFeature::AllocatorShim.bit();
        let mut args = vals.to_vec();
        // the loader's own calls (rust_loader_*) are never checked; the program's are when its
        // domains route to its allocator (Unit::routes_allocator)
        let (op, checked) = match op.strip_prefix("loader_") {
            Some(op) => (op, false),
            None => (op, self.u.routes_allocator),
        };
        let id = match self.u.global_allocator() {
            Some((s, a)) => {
                let name = if checked { format!("__rg_checked_{op}") } else { format!("__rg_{op}") };
                let Some(shim) = self.u.core_path(&["heap", &name]) else {
                    self.err(self.pos, format!("core has no heap::{name} (the global allocator shim)"));
                    return self.dummy_val(t);
                };
                // the static as a place, as a path to it lowers (lower_def_value)
                crate::boundary::note_static(self.u, self.b.def, &self.b.args, s, a);
                let sym = if let Some(addr) = self.check_provided_static(s, a) {
                    self.u.shared_static_sym(s, addr)
                } else {
                    let addr = self.static_addr(s);
                    self.u.syms.intern(crate::syms::SymKind::Static(s), addr)
                };
                let p = self.f.vreg(Cls::I);
                self.emit(Inst::Addr(p, sym));
                let r = self.u.tcx.tys.intern(TyKind::Ref(false, a, crate::types::RegionId::ERASED));
                args.insert(0, (Val::L(SmallVRegs::single(p)), r));
                self.u.fn_id(FnKey::Inst(shim, vec![a]))
            }
            None => {
                if self.u.aot_target && self.u.prog.session.options.target.ends_with("-none") {
                    self.err(self.pos, format!("kernel uses allocator `{op}` without a #[global_allocator] static"));
                    return self.dummy_val(t);
                }
                let Some(default) = self.u.core_path(&["heap", &format!("__rdl_{op}")]) else {
                    self.err(self.pos, format!("core has no heap::__rdl_{op} (the default allocator)"));
                    return self.dummy_val(t);
                };
                self.u.fn_id(FnKey::Inst(default, Vec::new()))
            }
        };
        self.emit_call(Callee::Fn(id), args, t)
    }

    pub(super) fn intrinsic(&mut self, d: DefId, gargs: &[TyId], vals: &[(Val, TyId)], t: TyId) -> Option<Val> {
        if self.u.prog.def(d).kind != DefKind::ForeignFn || !self.u.is_intrinsic(d) {
            return None;
        }
        let name = self.u.prog.name(d).to_string();
        if name.starts_with("vx_") {
            return Some(self.vx_intrinsic(&name, vals, t));
        }
        if name.starts_with("simd_") {
            if let Some(v) = self.simd_intrinsic(&name, vals, t) {
                return Some(v);
            }
        }
        if name.starts_with("atomic_") || name == "spin_loop_hint" {
            return Some(self.atomic_intrinsic(&name, gargs, vals));
        }
        if let Some(v) = self.mem_intrinsic(&name, gargs, vals, t) {
            return Some(v);
        }
        if let Some(op) = name.strip_prefix("rust_").filter(|op| matches!(*op, "alloc" | "alloc_zeroed" | "dealloc" | "realloc" | "loader_alloc" | "loader_alloc_zeroed" | "loader_dealloc")) {
            return Some(self.allocator_shim(op, vals, t));
        }
        let mut a = SmallVRegs::default();
        for (v, ty) in vals {
            let r = self.to_leaves(v.clone(), *ty);
            a.extend(r.iter().copied());
        }
        let f64_ = name.ends_with("f64");
        let cls = if f64_ { Cls::F64 } else { Cls::F32 };
        let un = |n: &str| -> Option<FUn> {
            Some(match n {
                "fabs" => FUn::Abs,
                "sqrt" => FUn::Sqrt,
                "floor" => FUn::Floor,
                "ceil" => FUn::Ceil,
                "trunc" => FUn::Trunc,
                "rint" => FUn::RoundEven,
                // round half away from zero (Rust `round`): inline on both backends (x64
                // trunc(x + copysign(0.5 - ulp/2, x)), arm64 frinta), not a libm call
                "round" => FUn::RoundAway,
                _ => return None,
            })
        };
        let base = name.trim_end_matches("f64").trim_end_matches("f32").trim_end_matches('_');
        if let Some(op) = un(base) {
            let d = self.f.vreg(cls);
            self.emit(Inst::FUnary(op, f64_, d, a[0]));
            return Some(Val::L(SmallVRegs::single(d)));
        }
        match base {
            "fma" => {
                // a * b + c, one rounding: vfmadd231 (x86-64 with FMA3) / fmadd (arm64);
                // std calls it only under `fma_native()`
                let d = self.f.vreg(cls);
                self.emit(Inst::FMulAdd(false, false, f64_, d, a[0], a[1], a[2]));
                Some(Val::L(SmallVRegs::single(d)))
            }
            "fma_native" => {
                let opts = &self.u.prog.session.options;
                let on = opts.target.starts_with("aarch64") || opts.cpu.fma;
                Some(Val::L(SmallVRegs::single(self.iconst(on as i64))))
            }
            "fmin" | "fmax" => {
                let d = self.f.vreg(cls);
                let op = if base == "fmin" { FOp::Min } else { FOp::Max };
                self.emit(Inst::FBin(op, f64_, d, a[0], a[1]));
                Some(Val::L(SmallVRegs::single(d)))
            }
            "to_bits" => {
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::Conv(Conv::FToBits(f64_), d, a[0]));
                Some(Val::L(SmallVRegs::single(d)))
            }
            "from_bits" => {
                let d = self.f.vreg(cls);
                self.emit(Inst::Conv(Conv::BitsToF(f64_), d, a[0]));
                Some(Val::L(SmallVRegs::single(d)))
            }
            "tls_block" => {
                // intrinsics_rt::tls_block() -> *mut usize: this thread's thread-local block (word 0
                // the domain base, word 1 the runtime's per-thread record): the inline TLS sequence
                let d = self.f.vreg(Cls::I);
                let sym = self.u.rs.tls_base;
                self.emit(Inst::TlsAddr(d, sym));
                Some(Val::L(SmallVRegs::single(d)))
            }
            "str_as_bytes" => Some(Val::L(a)),
            "web_memory_ptr" => {
                if self.pb() == 4 || crate::web::BASE == 0 {
                    Some(Val::L(a))
                } else {
                    let base = self.u.syms.intern(crate::syms::SymKind::Rt("web_memory_base"), crate::web::BASE);
                    let base = self.sym_val(base);
                    let ptr = self.ibin(IOp::Add, false, base, a[0]);
                    Some(Val::L(SmallVRegs::single(ptr)))
                }
            }
            "slice_len" => Some(Val::L(SmallVRegs::single(a[1]))),
            "unreachable" => {
                self.term(Term::Unreachable);
                self.dead();
                Some(self.unit())
            }
            "panic_impl" | "abort" => {
                if self.u.web_target || self.u.aot_target {
                    // core::panicking has already formatted the message and run the hook / target panic handler.
                    self.term(Term::Unreachable);
                    self.dead();
                    return Some(self.unit());
                }
                // intrinsics_rt::panic_impl(msg, len, file, file_len, line, col) -> !: the
                // runtime's report + unwind (live) / abort (AOT); abort reports "abort"
                let args = if name == "abort" {
                    let (l, c) = self.u.prog.files[self.b.file as usize].location(self.pos);
                    let path = self.u.prog.file_paths[self.b.file as usize].clone();
                    let m = self.u.lit_sym(b"abort");
                    let f = self.u.lit_sym(path.as_bytes());
                    let (mp, fp) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
                    self.emit(Inst::Addr(mp, m));
                    self.emit(Inst::Addr(fp, f));
                    vec![mp, self.iconst(5), fp, self.iconst(path.len() as i64), self.iconst(l as i64), self.iconst(c as i64)]
                } else {
                    a.into_vec()
                };
                if args.len() != 6 {
                    self.err(self.pos, format!("intrinsic `{}` takes 6 arguments -- (msg, len, file, file_len, line, col)", name));
                    return Some(self.unit());
                }
                let rt = self.u.rs.panic_impl;
                self.emit(Inst::Call(Callee::Host(rt), args, Vec::new()));
                self.term(Term::Unreachable);
                self.dead();
                Some(self.unit())
            }
            "mul_hi" => {
                // intrinsics_int::mul_hi<T>(a, b): high 64 bits of the full product of 64-bit
                // T (umulh/smulh, mul/imul's rdx); checked/overflowing_mul use it
                let g = match gargs.first() {
                    Some(g) => *g,
                    None => return Some(self.unit()),
                };
                let it = self.int_ty(g);
                if a.len() != 2 || it.bits != 64 {
                    self.err(self.pos, "intrinsic `mul_hi` takes two 64-bit integers -- use it for u64/i64/usize/isize".to_string());
                    return Some(self.unit());
                }
                let d = self.f.vreg(Cls::I);
                self.emit(Inst::IBin(IOp::MulHi, it, d, a[0], a[1]));
                Some(Val::L(SmallVRegs::single(d)))
            }
            "ctpop" | "ctlz" | "cttz" | "bswap" | "bitreverse" => {
                // RIR's 64-bit bit operations (IBit); 128-bit values are (lo, hi)
                let g = match gargs.first() {
                    Some(g) => *g,
                    None => return Some(self.unit()),
                };
                let it = self.int_ty(g);
                let bits = it.bits as i64;
                if a.is_empty() {
                    return Some(self.unit());
                }
                if a.len() == 2 {
                    let (lo, hi) = (a[0], a[1]);
                    let r = match name.as_str() {
                        "ctpop" => {
                            let x = self.popcount64(lo);
                            let y = self.popcount64(hi);
                            SmallVRegs::single(self.ibin(IOp::Add, false, x, y))
                        }
                        "ctlz" => {
                            // clz(hi) + (hi == 0) * clz(lo)
                            let ch = self.clz64(hi);
                            let cl = self.clz64(lo);
                            let z = self.f.vreg(Cls::I);
                            self.emit(Inst::ICmpI(Cond::Eq, false, z, hi, 0));
                            let m = self.ibin(IOp::Mul, false, z, cl);
                            SmallVRegs::single(self.ibin(IOp::Add, false, ch, m))
                        }
                        "cttz" => {
                            let cl = self.ctz64(lo);
                            let ch = self.ctz64(hi);
                            let z = self.f.vreg(Cls::I);
                            self.emit(Inst::ICmpI(Cond::Eq, false, z, lo, 0));
                            let m = self.ibin(IOp::Mul, false, z, ch);
                            SmallVRegs::single(self.ibin(IOp::Add, false, cl, m))
                        }
                        "bswap" => {
                            let nl = self.bswap64(hi);
                            let nh = self.bswap64(lo);
                            SmallVRegs::pair(nl, nh)
                        }
                        _ => {
                            let nl = self.rev64(hi);
                            let nh = self.rev64(lo);
                            SmallVRegs::pair(nl, nh)
                        }
                    };
                    return Some(Val::L(r));
                }
                let x = a[0];
                let x = if bits < 64 { self.and_k(x, (1i64 << bits) - 1) } else { x };
                let r = match name.as_str() {
                    "ctpop" => self.popcount64(x),
                    "ctlz" => {
                        // leading zeros in 64 bits, minus the bits above T
                        let c = self.clz64(x);
                        let k = self.iconst(64 - bits);
                        self.ibin(IOp::Sub, false, c, k)
                    }
                    "cttz" => {
                        // a sentinel bit at `bits` makes cttz(0) = bits
                        let x = if bits < 64 {
                            let s = self.iconst(1i64 << bits);
                            self.ibin(IOp::Or, false, x, s)
                        } else {
                            x
                        };
                        self.ctz64(x)
                    }
                    "bswap" => {
                        let y = self.bswap64(x);
                        if bits < 64 {
                            self.shr_k(y, 64 - bits)
                        } else {
                            y
                        }
                    }
                    _ => {
                        let y = self.rev64(x);
                        if bits < 64 {
                            self.shr_k(y, 64 - bits)
                        } else {
                            y
                        }
                    }
                };
                // results of type T are re-extended to T (counts are u32 and small)
                let r = if matches!(name.as_str(), "bswap" | "bitreverse") {
                    let d = self.f.vreg(Cls::I);
                    self.emit(Inst::Conv(Conv::IntToInt(it), d, r));
                    d
                } else {
                    r
                };
                Some(Val::L(SmallVRegs::single(r)))
            }
            "catch_panic" => {
                // intrinsics_rt::catch_panic(f, data, caught) -> bool: Rt::catch_panic runs f(data)
                // under a recovery point on this thread (1 = panicked: stack reset here); `caught`:
                // std's catch_unwind, whose panic the program handles (no runtime report)
                if a.len() != 3 {
                    self.err(self.pos, "intrinsic `catch_panic` takes (f: fn(*mut u8), data: *mut u8, caught: bool)".to_string());
                    return Some(self.unit());
                }
                let r = self.f.vreg(Cls::I);
                let rt = self.u.rs.catch_panic;
                self.emit(Inst::Call(Callee::Host(rt), a.into_vec(), vec![r]));
                let z = self.f.vreg(Cls::I);
                self.emit(Inst::ICmpI(Cond::Ne, false, z, r, 0));
                Some(Val::L(SmallVRegs::single(z)))
            }
            "cpuid" => {
                if a.len() != 2 {
                    self.err(self.pos, "intrinsic `cpuid` takes (leaf: u32, subleaf: u32)".to_string());
                    return Some(self.dummy_val(t));
                }
                let ds = [self.f.vreg(Cls::I), self.f.vreg(Cls::I), self.f.vreg(Cls::I), self.f.vreg(Cls::I)];
                self.emit(Inst::Cpuid(ds, a[0], a[1]));
                // A four-u32 tuple may use an indirect return; respect the layout.
                let dst = self.new_slot_for(t);
                let layout = self.layout(t);
                for (i, r) in ds.iter().enumerate() {
                    self.emit(Inst::Store(Mem::Int(4, false), dst, layout.fields[i] as i32, *r));
                }
                Some(self.load_val(dst, 0, t))
            }
            "xgetbv" => {
                if a.len() != 1 {
                    self.err(self.pos, "intrinsic `xgetbv` takes (index: u32)".to_string());
                    return Some(self.dummy_val(t));
                }
                let r = self.f.vreg(Cls::I);
                self.emit(Inst::Xgetbv(r, a[0]));
                Some(Val::L(SmallVRegs::single(r)))
            }
            "fp_env_get" => {
                // intrinsics_rt::fp_env_get() -> u64: stmxcsr (x64) / mrs fpcr (arm64)
                let r = self.f.vreg(Cls::I);
                self.emit(Inst::FpEnv(false, r));
                Some(Val::L(SmallVRegs::single(r)))
            }
            "fp_env_set" => {
                // intrinsics_rt::fp_env_set(x): ldmxcsr (x64) / msr fpcr (arm64)
                if a.len() != 1 {
                    self.err(self.pos, "intrinsic `fp_env_set` takes (x: u64)".to_string());
                    return Some(self.unit());
                }
                self.emit(Inst::FpEnv(true, a[0]));
                Some(self.unit())
            }
            "panicking" => {
                // intrinsics_rt::panicking() -> bool: Rt::panicking (this thread is unwinding)
                let r = self.f.vreg(Cls::I);
                let rt = self.u.rs.panicking;
                self.emit(Inst::Call(Callee::Host(rt), Vec::new(), vec![r]));
                Some(Val::L(SmallVRegs::single(r)))
            }
            "overflow_checks" => {
                // intrinsics::overflow_checks() -> bool: true in constant evaluation, as rustc's (one
                // value there for every crate); in code, the checks its crate inherits
                let on = self.const_init || self.inherited_checks();
                Some(Val::L(SmallVRegs::single(self.iconst(on as i64))))
            }
            "rethrow" => {
                // intrinsics_rt::rethrow(): Rt::rethrow (the next panic continues a reported one)
                let rt = self.u.rs.rethrow;
                self.emit(Inst::Call(Callee::Host(rt), Vec::new(), Vec::new()));
                Some(self.unit())
            }
            "args" => {
                // intrinsics_rt::args() -> (usize, *const *const c_char): Rt::args (argc, argv)
                let (c, v) = (self.f.vreg(Cls::I), self.f.vreg(Cls::I));
                let rt = self.u.rs.args;
                self.emit(Inst::Call(Callee::Host(rt), Vec::new(), vec![c, v]));
                Some(Val::L(SmallVRegs::pair(c, v)))
            }
            "caller_location" => {
                // inside a #[track_caller] fn: the location its caller passed (the outermost
                // non-tracking call site of the chain); elsewhere this call site (Reference
                // attributes.codegen.track_caller)
                let r = self.caller_location_val();
                Some(Val::L(SmallVRegs::single(r)))
            }
            _ => {
                let _ = t;
                self.err(self.pos, format!("unknown intrinsic `{}`", name));
                Some(self.unit())
            }
        }
    }
}
