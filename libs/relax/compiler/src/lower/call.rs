//! Calls and the ABI: argument passing, method calls and clone shims.

use super::*;
use crate::types::shape::{ArgPointee, PtrKind, SHAPE_DIRECT_PTR, SHAPE_DIRECT_REF, SHAPE_RUST_SCALARS, SHAPE_MAY_HOLD_PTR};

impl<'a> Lcx<'a> {
    pub(super) fn rt_note(&mut self, name: String) {
        let sym = self.u.syms.note(name);
        if !self.f.notes.contains(&sym) { self.f.notes.push(sym); }
    }

    /// C-family pointers use the existing C ABI classifier, including the fixed
    /// parameter count of a variadic call (rustc_ty_utils/src/abi.rs:597).
    pub(super) fn fn_ptr_callee(&mut self, f: VReg, sig: &TyKind, call_ret: TyId, args: &mut Vec<(Val, TyId)>) -> Callee {
        let TyKind::FnPtr(ps, ret, header, _) = sig else { unreachable!("fn pointer callee") };
        let ps = self.u.tcx.tys.list(*ps);
        self.rt_note(rt_sig_note(self.u, ps, *ret, header.abi.is_c_like(), false));
        if header.abi == crate::types::Abi::RustCall { self.spread_tuple_argument(args); }
        if header.abi.is_c_like() {
            let fixed = if header.c_variadic { Some(ps.len()) } else { None };
            let mut params = Vec::new();
            for (_, ty) in args { params.push(*ty); }
            let cs = crate::cabi::c_sig(self.u, &params, call_ret, fixed, header.abi);
            Callee::CIndirect(f, Box::new(cs))
        } else {
            Callee::Indirect(f)
        }
    }

    /// rustc_ty_utils/src/abi.rs: RustCall spreads the final tuple argument.
    /// Reconstitute its place for the source body's parameter pattern.
    pub(super) fn abi_tuple_param(&mut self, tuple: TyId) -> (SmallVRegs, bool) {
        let TyKind::Tuple(inputs) = self.kind(tuple) else { panic!("RustCall final tuple") };
        let address = self.new_slot_for(tuple);
        let layout = self.layout(tuple);
        for (index, ty) in self.u.tcx.tys.list(inputs).iter().copied().enumerate() {
            let (regs, indirect) = self.abi_param(ty);
            let value = if indirect { Val::M(regs[0], 0) } else { Val::L(regs) };
            self.store_val(address, layout.fields[index] as i32, ty, value);
        }
        (SmallVRegs::single(address), true)
    }

    pub(super) fn spread_tuple_argument(&mut self, values: &mut Vec<(Val, TyId)>) {
        let (value, tuple) = values.pop().expect("RustCall argument");
        let TyKind::Tuple(inputs) = self.kind(tuple) else { panic!("RustCall final tuple") };
        let place = self.val_to_place(value);
        for i in 0..self.u.tcx.tys.list(inputs).len() {
            let (field, ty) = self.project(&place, tuple, 0, i as u32);
            values.push((self.read_place(&field, ty), ty));
        }
    }

    pub(super) fn abi_param_c(&mut self, t: TyId, c: bool) -> (SmallVRegs, bool) {
        if c && self.layout(t).size > 0 {
            if let relax_backend::rir::CArg::Agg(_) = crate::cabi::c_arg(self.u, t) {
                let p = self.f.vreg(Cls::I);
                self.f.params.push(p);
                self.f.noalias.push(p);
                return (SmallVRegs::single(p), true);
            }
        }
        self.abi_param(t)
    }

    pub(super) fn is_packed(&self, t: TyId) -> bool {
        match self.kind(t) {
            TyKind::Adt(d, _, _) => self.u.tcx.adts.get(&d).map_or(false, |a| a.repr_packed != 0),
            _ => false,
        }
    }

    /// rustc_mir_transform/src/shim.rs:539: builtin Clone for tuples and closures.
    pub fn lower_clone_shim(&mut self, t: TyId) {
        let rl = self.layout(t);
        let ret_regs = match &rl.leaves {
            Some(l) if ret_fits(l) => {
                for lf in l {
                    self.f.rets.push(lf.cls);
                }
                true
            }
            _ => false,
        };
        if !ret_regs {
            let p = self.f.vreg(Cls::I);
            self.f.params.push(p);
            self.f.param_ints.push((p, self.u.ptr_bytes() as u8, false));
            self.sret = Some(p);
            self.f.sret = Some(p);
        }
        let a = self.f.vreg(Cls::I);
        self.f.params.push(a);
        self.ret_ty = t;
        let pa = Place::Mem(a, 0);
        // rustc_mir_transform/src/shim.rs:539-553: tuple and closure Clone
        // shims clone each field, including fields which are not Copy.
        let tuple = match self.kind(t) {
            TyKind::Closure(..) => Some(t),
            TyKind::Tuple(_) => Some(t),
            _ => None,
        };
        if let Some(up) = tuple {
            let n = match self.kind(up) {
                TyKind::Tuple(v) => self.u.tcx.tys.list(v).len(),
                TyKind::Closure(..) => self.u.closure_storage(up).fields.len(),
                _ => 0,
            };
            // a closure's `&mut T` field it only reads through holds rustc's `&` capture of the
            // place behind it: copied, as that capture's Clone (layout/closure.rs shared_reborrow)
            let copied: Vec<bool> = match self.kind(up) {
                TyKind::Closure(..) => { let s = self.u.closure_storage(up); (0..n).map(|i| s.shared_reborrow.get(i).copied().unwrap_or(false)).collect() }
                _ => vec![false; n],
            };
            let vals = self.clone_shim_fields(&pa, up, 0, n, &copied);
            let v = if self.layout(t).leaves.is_none() {
                let s = self.new_slot_for(t);
                let place = Place::Mem(s, 0);
                for (i, (v, _)) in vals.into_iter().enumerate() {
                    let (fp, ft) = self.project(&place, up, 0, i as u32);
                    self.write_place(&fp, ft, v);
                }
                Val::M(s, 0)
            } else {
                self.build_record(up, 0, vals)
            };
            self.ret_val(v, t);
            return;
        }
        let v = self.read_place(&pa, t);
        self.ret_val(v, t);
    }

    /// Whether `d` is an impl's `Clone::clone` and its result type `t` is `TrivialClone`.
    pub(super) fn trivial_clone(&self, d: DefId, t: TyId) -> bool {
        let tcx = &self.u.tcx;
        let (Some(clone), Some(trivial)) = (tcx.lang_items.get(LangItem::Clone), tcx.lang_items.get(LangItem::TrivialClone)) else { return false };
        let def = self.u.prog.def(d);
        if def.kind != DefKind::AssocFn || self.u.prog.def(def.parent).kind != DefKind::Impl || tcx.impl_trait(&self.u.prog, def.parent) != Some(clone) || self.u.prog.name(d) != "clone" {
            return false;
        }
        tcx.type_implements_trait(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), TraitRef::new(&tcx.tys, trivial, &[GenericArg::Type(t)])).must_apply_modulo_regions()
    }

    /// Only the compiler's own derives on primitive fields. The attribute
    /// alone can be written by a user, and an external derive can run code.
    fn builtin_derive(&mut self, d: DefId, vals: &[(Val, TyId)], ret: TyId) -> Option<Val> {
        let u = self.u;
        let def = u.prog.def(d);
        if def.kind != DefKind::AssocFn || u.prog.prelude_crate != Some(u.core_crate) { return None; }
        let name = u.prog.name(d);
        let t = match (name, vals) {
            ("default", []) | ("clone", [_]) => ret,
            ("eq", [(_, a), (_, b)]) if a == b => {
                let TyKind::Ref(false, t, _) = self.kind(*a) else { return None };
                t
            }
            _ => return None,
        };
        let TyKind::Adt(ad, args, _) = self.kind(t) else { return None };
        let imp = u.prog.def(def.parent);
        if imp.kind != DefKind::Impl || imp.file != u.prog.def(ad).file
            || !relax_types::lint::derived(&u.prog, def.parent)
            || !super::mono_fold::impl_covered_by_caller(u, &self.b.args, t) { return None; }
        let file = &u.prog.files[imp.file as usize];
        let lo = file.ast.item(imp.item).lo;
        let item = file.ast.item(u.prog.def(ad).item);
        if file.made_by_proc_macro(lo) || !file.expands_within(lo, item.name.lo, item.name.hi) { return None; }
        let ItemKind::Struct(row) = &item.kind else { return None };
        let tr = match name {
            "clone" => u.tcx.lang_items.get(LangItem::Clone)?,
            "eq" => u.tcx.lang_items.get(LangItem::PartialEq)?,
            _ => {
                if let VariantData::Struct(fields) = &file.ast.row(*row).data {
                    if file.ast.list(*fields).iter().any(|f| f.default.get().is_some()) { return None; }
                }
                u.core_path(&["default", "Default"])?
            }
        };
        let method = *u.prog.trait_item_def_id.get(&d.skeleton())?;
        if u.prog.def(method).krate != u.core_crate || u.prog.def(method).parent != tr
            || u.tcx.impl_row(&u.prog, def.parent)?.trait_def() != Some(tr) { return None; }
        let fields = &u.tcx.adts.get(&ad)?.variants[0].fields;
        let mut bytes = 0u32;
        for field in fields {
            let ty = u.tcx.tys.subst(field.ty, u.tcx.tys.list(args));
            let mut elem = ty;
            while let TyKind::Array(t, _) = self.kind(elem) { elem = t; }
            match self.kind(elem) {
                TyKind::Bool | TyKind::Char | TyKind::Int(_) => {}
                TyKind::Float(_) if name != "eq" => {}
                _ => return None,
            }
            bytes = bytes.checked_add(self.layout(ty).size)?;
        }
        match name {
            "clone" => {
                let p = self.to_leaves(vals[0].0.clone(), vals[0].1)[0];
                Some(self.read_place(&Place::Mem(p, 0), t))
            }
            "eq" => {
                if bytes != self.layout(t).size { return None; }
                let a = self.to_leaves(vals[0].0.clone(), vals[0].1)[0];
                let b = self.to_leaves(vals[1].0.clone(), vals[1].1)[0];
                let len = self.iconst(bytes as i64);
                Some(Val::L(SmallVRegs::single(self.bytes_eq(a, len, b, len))))
            }
            _ => match &self.layout(t).leaves {
                Some(leaves) => Some(self.zero_leaves(leaves)),
                None => self.mem_intrinsic("zeroed", &[t], &[], ret),
            },
        }
    }

    pub(super) fn clone_shim_fields(&mut self, pa: &Place, t: TyId, vi: u32, n: usize, copied: &[bool]) -> Vec<(Val, TyId)> {
        // rustc_mir_transform/src/shim.rs:662-702: only initialized clones
        // participate in the unwind chain, in reverse initialization order.
        let mut vals = Vec::new();
        let mut initialized = Vec::new();
        let saved_pad = self.pad_fixed;
        for fi in 0..n {
            let pad = self.pad_for(&initialized);
            self.pad_fixed = Some(Some(pad));
            let (fa, ft) = self.project(pa, t, vi, fi as u32);
            let v = match self.kind(ft) {
                TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Ptr(..) | TyKind::FnPtr(..) | TyKind::Ref(false, _, _) => self.read_place(&fa, ft),
                TyKind::Ref(true, _, _) if copied.get(fi).copied().unwrap_or(false) => self.read_place(&fa, ft),
                _ => {
                    let td = self.u.tcx.lang_items.get(LangItem::Clone);
                    let m = self.u.tcx.lang_items.get(LangItem::CloneFn);
                    match (td, m) {
                        (Some(td), Some(m)) if self.u.tcx.type_implements_trait(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), TraitRef::new(&self.u.tcx.tys, td, &[GenericArg::Type(ft)])).must_apply_modulo_regions() => {
                            let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), m, &[ft]);

                            let xa = self.place_addr(&fa, ft);
                            let rt = self.u.tcx.tys.intern(TyKind::Ref(false, ft, crate::types::RegionId::ERASED));
                            self.emit_instance(instance, vec![(Val::L(SmallVRegs::single(xa)), rt)], ft)
                        }
                        _ => {
                            let ts = crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, ft);
                            self.err(self.pos, format!("Clone shim: field type `{}` has no Clone impl", ts));
                            self.dummy_val(ft)
                        }
                    }
                }
            };
            let v = if self.u.needs_drop_glue(ft) {
                let addr = self.new_slot_for(ft);
                self.write_place(&Place::Mem(addr, 0), ft, v);
                initialized.insert(0, DropAct::Temp(addr, ft, None));
                self.read_place(&Place::Mem(addr, 0), ft)
            } else { v };
            vals.push((v, ft));
        }
        self.pad_fixed = saved_pad;
        vals
    }

    /// rustc_abi BackendRepr::Scalar / ScalarPair of a sized `t`: the byte offsets of its one or
    /// two scalars (rustc_abi layout.rs univariant, "Try to make this a Scalar/ScalarPair"; a
    /// niche-filling enum takes its untagged variant's when the other variant is a ZST). None:
    /// Memory, or a repr left out here (a tagged enum, a union, SIMD, a coroutine), whose
    /// pointers no ScalarPair attribute can name either (pointee_at finds none in them).
    pub(super) fn rust_scalars(&mut self, t: TyId, depth: usize) -> Option<Vec<u32>> {
        let l = self.layout(t);
        if depth > self.type_depth_limit() || l.size == 0 || l.uninhabited {
            return None;
        }
        let u = self.u;
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        let (fts, offs, repr_c): (Vec<TyId>, Vec<u32>, bool) = match self.kind(t) {
            TyKind::Shape(id) => {
                let a = u.tcx.tys.shape_abi(id);
                return (a.flags & SHAPE_RUST_SCALARS != 0).then(|| if a.pair_offset == 0 { vec![0] } else { vec![0, a.pair_offset] });
            }
            TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::FnPtr(..) => return Some(vec![0]),
            TyKind::Ref(_, inner, _) | TyKind::Ptr(_, inner) => {
                return Some(if self.unsized_ty(inner) { vec![0, u.ptr_bytes()] } else { vec![0] });
            }
            TyKind::Tuple(v) => (u.tcx.tys.list(v).to_vec(), l.fields.clone(), false),
            TyKind::Closure(file, ce, _) if !u.tcx.coroutines.contains(&(file, ce)) => (u.closure_storage(t).fields, l.fields.clone(), false),
            TyKind::Adt(d, args, _) => {
                let a = u.tcx.adts.get(&d)?;
                if a.is_union() || a.is_simd() {
                    return None;
                }
                let args = u.tcx.tys.list(args);
                let variant = |vi: u32| -> Vec<TyId> { (0..a.variants[vi as usize].fields.len() as u32).map(|fi| u.tcx.field_ty(&u.prog, env, d, vi, fi, args)).collect() };
                if !a.is_enum() {
                    (variant(0), l.fields.clone(), a.repr_c)
                } else {
                    let zst = |me: &mut Self, vi: u32| variant(vi).into_iter().all(|f| me.layout(f).size == 0);
                    match l.enc {
                        crate::layout::TagEnc::Single(v) => (variant(v), l.variant_fields.get(v as usize)?.clone(), a.repr_c),
                        // the other variants are ZSTs: the enum is its untagged variant's repr, the
                        // niche in it (rustc_abi layout_of_enum, niche-filling)
                        crate::layout::TagEnc::Niche { untagged, .. } => {
                            if !(0..a.variants.len() as u32).all(|vi| vi == untagged || zst(self, vi)) {
                                return None;
                            }
                            (variant(untagged), l.variant_fields.get(untagged as usize)?.clone(), a.repr_c)
                        }
                        // a fieldless enum: its tag (the tagged layouts' pairs hold no pointer)
                        crate::layout::TagEnc::Direct if l.tag.is_some_and(|(o, _)| o == 0) && (0..a.variants.len() as u32).all(|vi| zst(self, vi)) => return Some(vec![0]),
                        _ => return None,
                    }
                }
            }
            _ => return None,
        };
        let non_zst: Vec<(TyId, u32)> = fts.iter().zip(offs.iter()).filter(|(f, _)| self.layout(**f).size > 0).map(|(f, o)| (*f, *o)).collect();
        match non_zst.as_slice() {
            // one non-ZST field filling the value: its Scalar (not unpacked under repr(C)) or pair
            [(f, o)] => {
                let fl = self.layout(*f);
                if *o != 0 || fl.align != l.align || fl.size != l.size {
                    return None;
                }
                let s = self.rust_scalars(*f, depth + 1)?;
                (s.len() == 2 || !repr_c).then_some(s)
            }
            // two Scalar fields in rustc's scalar_pair placement
            [(fa, oa), (fb, ob)] => {
                let ((fa, oa), (fb, ob)) = if oa <= ob { ((*fa, *oa), (*fb, *ob)) } else { ((*fb, *ob), (*fa, *oa)) };
                if self.rust_scalars(fa, depth + 1)?.len() != 1 || self.rust_scalars(fb, depth + 1)?.len() != 1 {
                    return None;
                }
                let (la, lb) = (self.layout(fa), self.layout(fb));
                let b_off = la.size.next_multiple_of(lb.align);
                let align = la.align.max(lb.align);
                (oa == 0 && ob == b_off && l.align == align && l.size == (b_off + lb.size).next_multiple_of(align)).then(|| vec![0, b_off])
            }
            _ => None,
        }
    }

    /// How deep rust_scalars and pointee_at follow by-value fields: the crate's recursion limit
    /// (rustc's layout queries stop there), a guard only (by-value types nest finitely).
    pub(super) fn type_depth_limit(&self) -> usize {
        self.u.prog.crates[self.u.prog.def(self.b.def).krate as usize].recursion_limit
    }

    /// rustc_middle ty/layout.rs ty_and_layout_pointee_info_at: the pointer at byte `off` of a `t`
    /// value, when it is a reference or a Box (a raw pointer: `kind` None), reached through a
    /// struct, tuple or closure field, a single-variant enum or a two-variant enum's null niche
    /// (`maybe_null`); a ManuallyDrop around it takes its kind (rustc is_like_maybe_dangling).
    pub(super) fn pointee_at(&mut self, t: TyId, off: u32, depth: usize) -> Option<ArgPointee> {
        if depth > self.type_depth_limit() {
            return None;
        }
        let u = self.u;
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        let ptr = u.ptr_bytes();
        let pointer = |me: &mut Self, inner: TyId, kind: PtrKind| {
            let size = if me.unsized_ty(inner) { 0 } else { me.layout(inner).size };
            Some(ArgPointee { kind: Some(kind), size, maybe_null: false })
        };
        let (fts, offs): (Vec<TyId>, Vec<u32>) = match self.kind(t) {
            TyKind::Shape(id) => return u.tcx.tys.shape_abi(id).pointer_at(off)?.pointee,
            TyKind::Ptr(..) | TyKind::FnPtr(..) if off == 0 => return Some(ArgPointee { kind: None, size: 0, maybe_null: true }),
            // a pointer's metadata: rustc types a `dyn` tail's vtable `&'static [usize; N]` (frozen;
            // its [drop, size, align] header here), a slice's length is no pointer
            TyKind::Ref(_, inner, _) | TyKind::Ptr(_, inner) if off == ptr => {
                if !self.unsized_ty(inner) {
                    return None;
                }
                let tail = u.lay.struct_tail_for_codegen(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, inner);
                return matches!(self.kind(tail), TyKind::Dyn(..)).then_some(ArgPointee { kind: Some(PtrKind::Shared { frozen: true }), size: 3 * ptr, maybe_null: false });
            }
            TyKind::Ref(m, inner, _) if off == 0 => {
                let kind = if m { PtrKind::Mut { unpin: self.u.is_unpin(inner) } } else { PtrKind::Shared { frozen: u.tcx.is_freeze(&u.prog, env, inner) } };
                return pointer(self, inner, kind);
            }
            TyKind::Adt(d, args, _) if off == 0 && u.tcx.adts.get(&d).is_some_and(|a| a.is_box()) => {
                let args = u.tcx.tys.list(args);
                let inner = *args.first()?;
                let global = args.get(1).map_or(true, |a| crate::provided::is_global_alloc(&u.tcx, *a));
                let unpin = self.u.is_unpin(inner);
                return pointer(self, inner, PtrKind::Box { unpin, global });
            }
            TyKind::Tuple(v) => (u.tcx.tys.list(v).to_vec(), self.layout(t).fields.clone()),
            TyKind::Closure(file, ce, _) if !u.tcx.coroutines.contains(&(file, ce)) => (u.closure_storage(t).fields, self.layout(t).fields.clone()),
            TyKind::Adt(d, args, _) => {
                let a = u.tcx.adts.get(&d)?;
                if a.is_union() {
                    return None;
                }
                let l = self.layout(t);
                let args = u.tcx.tys.list(args);
                let variant = |vi: u32| -> Vec<TyId> { (0..a.variants[vi as usize].fields.len() as u32).map(|fi| u.tcx.field_ty(&u.prog, env, d, vi, fi, args)).collect() };
                let (fts, offs, null) = if !a.is_enum() {
                    (variant(0), l.fields.clone(), false)
                } else {
                    match l.enc {
                        crate::layout::TagEnc::Single(v) => (variant(v), l.variant_fields.get(v as usize)?.clone(), false),
                        // only the niche scalar itself, the other variant its null
                        crate::layout::TagEnc::Niche { untagged, start: 0, .. } if a.variants.len() == 2 && l.tag.is_some_and(|(o, _)| o == off) => {
                            (variant(untagged), l.variant_fields.get(untagged as usize)?.clone(), true)
                        }
                        _ => return None,
                    }
                };
                let found = self.pointee_in_fields(&fts, &offs, off, depth)?;
                let found = ArgPointee { maybe_null: found.maybe_null || null, ..found };
                return Some(if a.is_manually_drop() { ArgPointee { kind: None, size: 0, ..found } } else { found });
            }
            TyKind::Array(e, _) => {
                let stride = self.layout(e).size;
                if stride == 0 || off / stride >= self.layout(t).size / stride {
                    return None;
                }
                return self.pointee_at(e, off % stride, depth + 1).filter(|_| off % stride + ptr <= stride);
            }
            _ => return None,
        };
        self.pointee_in_fields(&fts, &offs, off, depth)
    }

    /// pointee_at's field walk: the first field holding the whole pointer at `off`.
    pub(super) fn pointee_in_fields(&mut self, fts: &[TyId], offs: &[u32], off: u32, depth: usize) -> Option<ArgPointee> {
        let ptr = self.u.ptr_bytes();
        for (f, o) in fts.iter().zip(offs) {
            if *o <= off && off + ptr <= o + self.layout(*f).size {
                if let Some(p) = self.pointee_at(*f, off - o, depth + 1) {
                    return Some(p);
                }
            }
        }
        None
    }

    /// The argument's pointer scalars (rustc ArgAbi::new: PassMode::Direct / Pair parts) with
    /// the leaf each is in: (leaf index, its pointee).
    /// RELAX_OPT=-pairnoalias: a sized reference's own pointer only (A/B).
    pub(super) fn abi_pointers(&mut self, t: TyId, leaves: &[Leaf]) -> Vec<(usize, ArgPointee)> {
        let single = relax_backend::stats::opt_env_off("-pairnoalias");
        if let TyKind::Shape(id) = self.kind(t) {
            let a = self.u.tcx.tys.shape_abi(id);
            if single && (a.flags & SHAPE_DIRECT_REF == 0 || a.leaves_len != 1) { return Vec::new(); }
            return a.ptr_attrs.iter().enumerate().filter_map(|(i, a)| a.pointee.map(|p| (i, p))).collect();
        }
        if single && !matches!(self.kind(t), TyKind::Ref(_, inner, _) if !self.unsized_ty(inner)) {
            return Vec::new();
        }
        let Some(offs) = self.rust_scalars(t, 0) else { return Vec::new() };
        let ptr = self.u.ptr_bytes() as u8;
        let mut out = Vec::new();
        for off in offs {
            let Some(i) = leaves.iter().position(|lf| lf.off == off && lf.cls == Cls::I && matches!(lf.mem, Mem::Int(n, _) if n == ptr)) else { continue };
            if let Some(p) = self.pointee_at(t, off, 0) {
                out.push((i, p));
            }
        }
        out
    }

    pub(super) fn abi_param(&mut self, t: TyId) -> (SmallVRegs, bool) {
        let l = self.layout(t);
        match &l.leaves {
            Some(leaves) => {
                let regs = self.fresh_leaves(&leaves);
                for r in &regs {
                    self.f.params.push(*r);
                }
                for (r, lf) in regs.iter().zip(leaves.iter()) {
                    if let Mem::Int(n, signed) = lf.mem {
                        self.f.param_ints.push((*r, n, signed));
                    }
                }
                // rustc_ty_utils abi.rs arg_attrs_for_rust_scalar, for each pointer scalar of a
                // Scalar or ScalarPair argument (a reference, a slice's data pointer, a closure's
                // `&mut` capture, a pair's parts): `noalias` for `&mut T` with T: Unpin (a !Unpin
                // value, e.g. a self-referential future, may be aliased through itself), `&T` with
                // T: Freeze (nothing writes the memory during the call, so its loads are
                // loop-invariant: quicksort's pivot under partition's stores), and a global
                // allocator's `Box<T>` with T: Unpin
                let parts = self.abi_pointers(t, leaves);
                for (i, p) in &parts {
                    if p.noalias() {
                        self.f.noalias.push(regs[*i]);
                    }
                }
                // `#[relax_api::no_alias]`: the source says no other pointer of the fn reaches
                // what its reference and raw pointer parameters point to (a fat pointer's data
                // pointer; never an integer, float or fn pointer). SPEC-V withholds it with the
                // rest of `noalias` while the body has no clean verdict (jit/compile.rs).
                let (own, raw) = match self.kind(t) {
                    TyKind::Ref(..) => (true, false),
                    TyKind::Ptr(..) => (false, true),
                    TyKind::Shape(id) => {
                        let flags = self.u.tcx.tys.shape_flags(id);
                        (flags & SHAPE_DIRECT_REF != 0, flags & SHAPE_DIRECT_PTR != 0)
                    }
                    _ => (false, false),
                };
                if self.f.hints.contains(relax_base::hints::RelaxHints::NO_ALIAS)
                    && (own || raw)
                    && !regs.is_empty()
                    && self.f.vregs[regs[0].0 as usize] == Cls::I
                    && !self.f.noalias.contains(&regs[0])
                {
                    self.f.noalias.push(regs[0]);
                }
                // a reference or Box part is never null (rustc: its scalar's valid range; a niche's
                // part may be), and a frozen `&T`'s or Unpin `&mut T`'s pointee is dereferenceable
                // for the call (rustc pointee_size: zero for the others, which the call may free) --
                // a reference parameter's own pointer below
                for (i, p) in &parts {
                    if !(own && *i == 0) {
                        if !p.maybe_null && p.kind.is_some() {
                            self.f.nonnull.push(regs[*i]);
                            if p.size > 0 && matches!(p.kind, Some(PtrKind::Shared { frozen: true } | PtrKind::Mut { unpin: true })) {
                                self.f.deref.push((regs[*i], p.size));
                            }
                        }
                    }
                }
                // a reference's (or fat reference's data) pointer is never null (rustc `nonnull`
                // on reference parameters): the niche tests of iterators over a slice parameter
                // fold
                if own && !regs.is_empty() && self.f.vregs[regs[0].0 as usize] == Cls::I {
                    self.f.nonnull.push(regs[0]);
                    if regs.len() == 1 {
                        if let Some((_, p)) = parts.iter().find(|(i, _)| *i == 0) {
                            if p.size > 0 { self.f.deref.push((regs[0], p.size)); }
                        }
                    }
                }
                (regs, false)
            }
            None => {
                let p = self.f.vreg(Cls::I);
                self.f.params.push(p);
                self.f.param_ints.push((p, self.u.ptr_bytes() as u8, false));
                // by-pointer aggregate params point to the caller's private copy, which this
                // function owns (Func::owned)
                self.f.noalias.push(p);
                self.f.owned.push(p);
                if l.size > 0 {
                    self.f.deref.push((p, l.size));
                }
                (SmallVRegs::single(p), true)
            }
        }
    }

    // ------------------------------------------------------------ calls

    /// Aggregate exports use arena storage even when their ABI happens to return registers.
    /// This is deliberately not a native stack slot: an optimiser must never forward a host
    /// destination as a sandboxed callee's sret pointer. The wrapper's __SbFrame reclaims it.
    pub(super) fn sandbox_result_slot(&mut self, size: u32, align: u32) -> VReg {
        let f: rt_fn_ty!(fn(u64, u64) -> u64) = rt_sb_alloca;
        let alloc = self.u.syms.intern(crate::syms::SymKind::Rt("sb_alloca"), f as usize as u64);
        let size = self.iconst(size as i64);
        let align = self.iconst(align as i64);
        let p = self.f.vreg(Cls::I);
        self.emit(Inst::Call(Callee::Host(alloc), vec![size, align], vec![p]));
        let good = self.f.block();
        let bad = self.f.block();
        self.term(Term::Branch(p, good, bad));
        self.switch(bad);
        self.panic_here("a result does not fit the module's shadow stack");
        self.switch(good);
        p
    }

    /// SPEC-V: whether a call with these arguments could pass aliasing pointers to a `noalias`
    /// parameter: a pointer scalar the callee may write through with `noalias` (a `&mut` of an
    /// `Unpin` type, a Box: abi_param's parts, a pair's or a closure's included) and at least one
    /// other value that can hold a pointer, a scalar of the same pair counted. Two paths to the same
    /// bytes need two such values.
    pub(super) fn alias_prone(&mut self, args: &[(Val, TyId)]) -> bool {
        let mut muts = false;
        let mut holders = 0;
        for (_, t) in args {
            let parts = match self.layout(*t).leaves.as_ref() {
                Some(leaves) => self.abi_pointers(*t, leaves),
                None => Vec::new(),
            };
            muts |= parts.iter().any(|(_, p)| p.unique());
            holders += parts.len().max(self.may_hold_pointer(*t, 0) as usize);
        }
        muts && holders >= 2
    }

    pub(super) fn may_hold_pointer(&mut self, t: TyId, depth: u32) -> bool {
        match self.kind_ref(t).clone() {
            TyKind::Shape(id) => self.u.tcx.tys.shape_flags(id) & SHAPE_MAY_HOLD_PTR != 0,
            TyKind::Int(_) | TyKind::Float(_) | TyKind::Bool | TyKind::Char | TyKind::Never | TyKind::Str | TyKind::FnDef(..) => false,
            TyKind::Tuple(v) => {
                let items: Vec<TyId> = self.u.tcx.tys.list(v).to_vec();
                items.into_iter().any(|x| self.may_hold_pointer(x, depth + 1))
            }
            // a closure holds what it captures: a capture-less one (`|x| *x ^ 5` handed to
            // sort_by_key) holds nothing, so a `&mut [T]` beside it is no aliasing pair. (Counted
            // as a pointer, a slice's sort from unverified code went to its twin.) A coroutine's
            // state is not walked here
            TyKind::Closure(file, ce, _) if depth < 4 && !self.u.tcx.coroutines.contains(&(file, ce)) => {
                if self.layout(t).size == 0 {
                    return false;
                }
                let fields = self.u.closure_storage(t).fields.clone();
                fields.into_iter().any(|f| self.may_hold_pointer(f, depth + 1))
            }
            TyKind::Array(e, _) => depth < 4 && self.may_hold_pointer(e, depth + 1),
            TyKind::Adt(d, args, _) if depth < 4 => {
                if self.layout(t).size == 0 { return false; }
                let u = self.u;
                let fields: Vec<TyId> = match u.tcx.adts.get(&d) {
                    Some(a) => a.variants.iter().flat_map(|v| v.fields.iter().map(|f| u.tcx.tys.subst_erasing_regions(f.ty, u.tcx.tys.list(args)))).collect(),
                    None => return true,
                };
                fields.into_iter().any(|f| self.may_hold_pointer(f, depth + 1))
            }
            _ => true,
        }
    }

    /// Emits a call with Relax's ABI. Returns the result value.
    pub(super) fn emit_call(&mut self, callee: Callee, mut args: Vec<(Val, TyId)>, ret: TyId) -> Val {
        let def = match &callee {
            Callee::Fn(id) | Callee::CFn(id, _) => {
                let ahead = crate::jit::lower_ahead_fn_key(*id);
                match ahead.as_ref().unwrap_or_else(|| self.u.fns[*id as usize].key()) {
                    FnKey::Inst(d, _) => Some(*d),
                    FnKey::Shim(shim) => Some(shim.kind.def_id()),
                    _ => None,
                }
            },
            _ => None,
        };
        if def.is_some_and(|d| self.u.tcx.fn_item_sig(&self.u.prog, d).is_some_and(|s| s.header.abi == crate::types::Abi::RustCall)) {
            self.spread_tuple_argument(&mut args);
        }
        // SPEC-V: unverified code may break the borrow rules; the callee's `noalias` code must not
        // see such arguments
        // SPEC=0 disables ahead compilation, not SPEC-V. Web has one body per slot,
        // including function pointers and vtables, so it never selects native twins.
        let to_twin = !self.u.web_target && self.plain_calls && matches!(callee, Callee::Fn(_) | Callee::Indirect(_)) && self.alias_prone(&args);
        // C ABI calls: every aggregate goes by pointer to a private copy, an aggregate
        // result through a result slot; the backend does the C placement (CSig)
        let csig = match &callee {
            Callee::CHost(_, s) | Callee::CIndirect(_, s) | Callee::CFn(_, s) => Some((**s).clone()),
            _ => None,
        };
        let rl = self.layout(ret);
        let sandbox_result = matches!(self.kind_ref(ret), TyKind::Array(..) | TyKind::Tuple(..) | TyKind::Adt(..))
            && !matches!(self.kind_ref(ret), TyKind::Tuple(v) if v.is_empty())
            && crate::sandbox::is_wrapper_crate(self.u, self.u.prog.def(self.b.def).krate)
            && matches!(&callee, Callee::Fn(id) if crate::sandbox::is_sandboxed_slot(self.u, *id))
            && crate::modules::boundary_result(self.u, ret);
        let arena_result = if sandbox_result { Some(self.sandbox_result_slot(rl.size, rl.align)) } else { None };
        let mut abi_args = Vec::new();
        let mut rets = SmallVRegs::default();
        let mut sret = None;
        // the slot the result is read from (sret: the pointer the call gets; in a coroutine
        // a vreg of its own, see below)
        let mut sret_place = None;
        let c_agg_ret = match &csig {
            Some(s) => Some(s.ret.is_some()),
            None => None,
        };
        match &rl.leaves {
            _ if c_agg_ret == Some(true) => {
                let (a, arg) = self.call_result_slot(ret);
                abi_args.push(arg);
                sret = Some(arg);
                sret_place = Some(a);
            }
            Some(l) if c_agg_ret == Some(false) || ret_fits(l) => {
                for lf in l {
                    rets.push(self.f.vreg(lf.cls));
                }
            }
            _ => {
                let (a, arg) = match arena_result {
                    Some(a) => (a, a),
                    None => self.call_result_slot(ret),
                };
                abi_args.push(arg);
                sret = Some(arg);
                sret_place = Some(a);
            }
        }
        for (v, t) in args.into_iter() {
            let l = self.layout(t);
            let c_agg = csig.is_some() && l.size > 0 && matches!(crate::cabi::c_arg(self.u, t), relax_backend::rir::CArg::Agg(_));
            match l.leaves {
                Some(_) if !c_agg => {
                    let r = self.to_leaves(v, t);
                    abi_args.extend_from_slice(&r);
                }
                _ => {
                    // by pointer to a private copy
                    let tmp = self.new_arg_slot_for(t);
                    self.store_val(tmp, 0, t, v);
                    abi_args.push(tmp);
                    if let Some(c) = self.coro.as_mut() {
                        c.call_private.insert(tmp);
                    }
                }
            }
        }
        // Only the pointer this call gets is its own memory. The place the result is read from
        // (call_result_slot's other vreg) is an ordinary slot once the call returns: a later call
        // it is passed to may keep its address, as `f(&make()).await` does in the future `f`
        // returns, so the slot is saved across the await (relax issue 81: it stayed in the
        // poll's frame and the next poll read it after the stack was reused).
        if let (Some(a), Some(c)) = (sret, self.coro.as_mut()) {
            c.call_private.insert(a);
            c.call_sret.insert(a);
        }
        if let (Some(_), Callee::Fn(id)) = (sret, &callee) {
            if !self.f.sret_callees.contains(id) {
                self.f.sret_callees.push(*id);
            }
        }
        if let Callee::Fn(id) = &callee {
            crate::boundary::note_call(self.u, self.b.def, &self.b.args, *id);
            self.check_provided_ownership(*id);
            self.check_loader_only(*id);
        }
        // a #[track_caller] callee gets the caller location (this fn's own when it tracks too)
        if let Callee::Fn(id) = &callee {
            if crate::lower::takes_caller_loc(self.u, *id) {
                let l = self.caller_location_val();
                abi_args.push(l);
            }
        }
        if std::mem::take(&mut self.indirect_tracked) && matches!(callee, Callee::Indirect(_)) {
            let l = self.caller_location_val();
            abi_args.push(l);
        }
        // (the twin has the original's ABI, hence its result slot and implicit caller location)
        let callee = match callee {
            Callee::Fn(id) if to_twin => {
                let twin = self.u.plain_twin(id);
                if twin != id {
                    self.f.plain_calls = true;
                    crate::jit::note_twin_user(self.u, self.cur_fn, twin);
                }
                if sret.is_some() && !self.f.sret_callees.contains(&twin) {
                    self.f.sret_callees.push(twin);
                }
                Callee::Fn(twin)
            }
            // a fn pointer or vtable entry: the address is mapped to its target's twin when the call runs
            Callee::Indirect(target) if to_twin => {
                let entry = self.u.syms.intern(crate::syms::SymKind::Rt("alias_entry"), crate::syms::relax_alias_entry as *const () as usize as u64);
                let safe = self.f.vreg(Cls::I);
                self.emit(Inst::Call(Callee::Host(entry), vec![target], vec![safe]));
                self.f.plain_calls = true;
                Callee::Indirect(safe)
            }
            c => c,
        };
        self.emit(Inst::Call(callee, abi_args, rets.to_vec()));
        if self.is_never(ret) {
            self.term(Term::Unreachable);
            self.dead();
            return self.unit();
        }
        if let Some(a) = arena_result {
            if sret.is_none() {
                self.store_val(a, 0, ret, Val::L(rets));
            }
            // Copy while the arena frame is still entered. Return a host temporary, never a
            // borrowed arena value that could be used after __SbFrame::drop restores it.
            let host = self.new_slot_for(ret);
            self.store_val(host, 0, ret, Val::M(a, 0));
            return Val::M(host, 0);
        }
        match sret_place.or(sret) {
            Some(a) => Val::M(a, 0),
            None => Val::L(rets),
        }
    }

    /// A call's result buffer: (the slot's place, the pointer the call gets). In a coroutine
    /// the call gets a vreg of its own: the suspension analysis takes the call as writing the
    /// slot whole through it (call_sret), while the place goes on as the slot's address -- a
    /// `for` loop's iterator is its IntoIter call's result slot, and `next(&mut iter)` through
    /// the same vreg was taken for another whole write, so the iterator was not saved across an
    /// await in the loop body (tokio JoinHandles awaited in a loop: a null task pointer).
    pub(super) fn call_result_slot(&mut self, ret: TyId) -> (VReg, VReg) {
        let (a, s) = self.new_slot_flagged_at(ret, false, true);
        if self.coro.is_some() {
            let arg = self.f.vreg(Cls::I);
            self.emit(Inst::SlotAddr(arg, s));
            (a, arg)
        } else {
            (a, a)
        }
    }

    /// rustc_codegen_ssa/src/mir/block.rs: native instance dispatch. Closure
    /// bodies receive their environment and untupled inputs (abi.rs:61-73).
    pub(super) fn emit_instance(&mut self, instance: Instance, vals: Vec<(Val, TyId)>, ret: TyId) -> Val {
        let on = vals.first().map(|v| v.1);
        self.emit_instance_on(instance, vals, ret, on)
    }

    /// emit_instance with the type the instance was resolved for (`on`: the receiver's, which a
    /// poll passes as an address): a closure's slot is the one its type names
    /// (Unit::instance_fn_id_for).
    pub(super) fn emit_instance_on(&mut self, instance: Instance, mut vals: Vec<(Val, TyId)>, ret: TyId, on: Option<TyId>) -> Val {
        let args = instance.compact_args(&self.u.tcx);
        match instance.def {
            InstanceKind::Virtual(d, index) => {
                self.rt_note(rt_virtual_note(self.u, args[0], index as u32));
                let receiver = self.to_leaves(vals[0].0.clone(), vals[0].1);
                assert_eq!(receiver.len(), 2, "virtual receiver metadata");
                let ptr = self.f.vreg(Cls::I);
                let pm = self.pmem();
                self.emit(Inst::Load(pm, ptr, receiver[1], (index * self.pb() as usize) as i32));
                vals[0] = (Val::L(SmallVRegs::single(receiver[0])), self.u.tcx.tys.usize_);
                self.indirect_tracked = self.u.tcx.fn_sig(&self.u.prog, d).is_some_and(|s| s.track_caller());
                if self.u.tcx.fn_sig(&self.u.prog, d).is_some_and(|s| s.header.abi == crate::types::Abi::RustCall) { self.spread_tuple_argument(&mut vals); }
                self.emit_call(Callee::Indirect(ptr), vals, ret)
            }
            InstanceKind::Intrinsic(d) => self.intrinsic(d, &args, &vals, ret).expect("intrinsic lowering"),
            InstanceKind::Item(d) if self.u.prog.def(d).kind == DefKind::Closure => {
                let (file, node) = self.u.prog.def_node(d).expect("closure definition node");
                let coroutine = match node {
                    crate::def_collector::NodeId::AsyncBody(_) => true,
                    crate::def_collector::NodeId::Closure(expr) => self.u.tcx.coroutines.contains(&(file, expr.0)),
                    _ => unreachable!(),
                };
                let id = match on {
                    Some(t) if self.shape_shadow.is_some() => self.u.closure_in(t).and_then(|c| self.shadow_closure(c))
                        .unwrap_or_else(|| self.u.instance_fn_id_for(instance, t)),
                    Some(t) => self.u.instance_fn_id_for(instance, t),
                    None => self.u.instance_fn_id(instance),
                };
                // EXCEPTION(M7): Future::poll uses the existing coroutine slot ABI.
                if coroutine { return self.emit_call(Callee::Fn(id), vals, ret); }
                assert_eq!(vals.len(), 2, "closure call receiver and tuple");
                let tuple = vals.pop().unwrap();
                let TyKind::Tuple(inputs) = self.kind(tuple.1) else { panic!("closure input tuple") };
                let place = self.val_to_place(tuple.0);
                for i in 0..self.u.tcx.tys.list(inputs).len() {
                    let (field, ty) = self.project(&place, tuple.1, 0, i as u32);
                    vals.push((self.read_place(&field, ty), ty));
                }
                self.emit_call(Callee::Fn(id), vals, ret)
            }
            InstanceKind::Item(d) if vals.len() == 1 && self.trivial_clone(d, ret) => {
                // `Clone::clone` of a `TrivialClone` type is a bitwise copy by that trait's contract
                // (core relies on it: slice clone_from_slice / to_vec copy such elements): a
                // derived clone's `Option<Copy>` fields read as one copy, not a match per field
                // (rustc gets there by inlining the match and folding it through undef; GAPB2)
                let p = self.to_leaves(vals[0].0.clone(), vals[0].1);
                self.read_place(&Place::Mem(p[0], 0), ret)
            }
            InstanceKind::Item(d) => {
                let u = self.u;
                if let Some(result) = self.builtin_derive(d, &vals, ret) {
                    return result;
                }
                if u.prog.def(d).krate == u.core_crate && u.prog.prelude_crate == Some(u.core_crate) {
                    if let Some(result) = self.core_wrapper(d, &args, &vals, ret) {
                        return result;
                    }
                }
                let sig = u.tcx.fn_item_sig(&u.prog, d).expect("item signature");
                let foreign = self.u.prog.def(d).kind == DefKind::ForeignFn;
                let mut types = Vec::new();
                for value in &vals { types.push(value.1); }
                // std::relax::main_hosted with the window host (`window-host = true`) bound to the
                // loader: always hosted (the program's own main loop would be the host compiled
                // from source, which a run with the host provided cannot run), so the standalone
                // path folds away under a check and the boundary audit does not lower it
                if foreign && vals.is_empty() && self.u.link_name(d) == "__relax_main_hosted" && self.u.provided.iter().any(|(k, _)| crate::unitgraph::window_host(&crate::unitgraph::manifest_dir_of(self.u.prog.crates[*k as usize].root_path()))) {
                    return Val::L(SmallVRegs::single(self.iconst(1)));
                }
                let callee = if foreign {
                    let Some(address) = self.u.foreign_code_sym(d) else {
                        self.err(self.pos, format!("unknown foreign function `{}` -- link its library (#[link])", self.u.prog.name(d)));
                        return self.dummy_val(ret);
                    };
                    let fixed = if sig.header.c_variadic { Some(sig.params(&self.u.tcx.tys).len()) } else { None };
                    rt_host_notes(u, &types, RtBoundary::Foreign, |name| self.rt_note(name));
                    let mut cs = crate::cabi::c_sig(self.u, &types, ret, fixed, sig.header.abi);
                    // core's libm declarations, the float methods' math: LLVM intrinsics in rustc
                    // (CSig::math); one the program declares is a plain C call
                    cs.math = u.prog.def(d).krate == u.core_crate && u.prog.def_path(d).starts_with("core::libm::");
                    Callee::CHost(address, Box::new(cs))
                } else if sig.header.abi.is_c_like() {
                    let cs = crate::cabi::c_sig(self.u, &types, ret, None, sig.header.abi);
                    Callee::CFn(self.u.instance_fn_id(instance), Box::new(cs))
                } else { Callee::Fn(self.direct_fn_id(d, args)) };
                let result = self.emit_call(callee, vals, ret);
                if foreign && matches!(self.kind(ret), TyKind::Int(_) | TyKind::Bool | TyKind::Char) {
                    let integer = self.int_ty(ret);
                    if integer.bits < 64 {
                        if let Val::L(ref regs) = result {
                            if regs.len() == 1 {
                                let extended = self.f.vreg(Cls::I);
                                self.emit(Inst::Conv(Conv::IntToInt(integer), extended, regs[0]));
                                return Val::L(SmallVRegs::single(extended));
                            }
                        }
                    }
                }
                result
            }
            InstanceKind::Shim(ShimKind::DropGlue(d, None))
                if self.u.prog.def(d).krate == self.u.core_crate && self.u.prog.prelude_crate == Some(self.u.core_crate)
                    && self.u.tcx.lang_items.get(LangItem::DropGlue) == Some(d)
                    && matches!(args.as_slice(), [t] if super::mono_fold::covered_by_caller(self.u, &self.b.args, *t)) => self.unit(),
            InstanceKind::Shim(ShimKind::DropGlue(d, Some(t)))
                if self.u.prog.def(d).krate == self.u.core_crate && self.u.prog.prelude_crate == Some(self.u.core_crate)
                    && self.u.tcx.lang_items.get(LangItem::DropGlue) == Some(d) && args.as_slice() == [t] => {
                let id = self.direct_slice_drop(t).unwrap_or_else(|| self.u.instance_fn_id(instance));
                self.emit_call(Callee::Fn(id), vals, ret)
            }
            InstanceKind::Shim(_) => self.emit_call(Callee::Fn(self.u.instance_fn_id(instance)), vals, ret),
        }
    }

    pub(super) fn lower_call(&mut self, e: ExprId, f: ExprId, args: &[ExprId], t: TyId) -> Val {
        let mut ft = self.body_ty(f);
        // `#[rustc_legacy_const_generics]` arguments are const generic args, not values
        let legacy_kept: Vec<ExprId>;
        let args: &[ExprId] = match self.b.legacy_args.get(&e.0) {
            Some(lc) => {
                legacy_kept = args.iter().enumerate().filter(|(i, _)| !lc.contains(&(*i as u32))).map(|(_, a)| *a).collect();
                &legacy_kept
            }
            None => args,
        };
        // rustc_mir_build/src/thir/cx/expr.rs:349-373: overloaded calls use
        // the generic body's selected trait, resolved with the instance's args.
        if let Some(selected) = self.b.call_traits.get(&e.0).copied().filter(|s|
            matches!(self.u.tcx.lang_items.by_def.get(&s.trait_def), Some(LangItem::Fn | LangItem::FnMut | LangItem::FnOnce | LangItem::AsyncFn | LangItem::AsyncFnMut | LangItem::AsyncFnOnce))) {
            let tuple = self.monomorphize(selected.tupled_args);
            let TyKind::Tuple(params) = self.kind(tuple) else { panic!("call arguments are not a tuple") };
            let params = self.u.tcx.tys.list(params);
            let method = self.u.prog.traits[self.u.prog.def(selected.trait_def).sub as usize].iter().copied()
                .find(|d| self.u.prog.def(*d).kind == DefKind::AssocFn).expect("call trait method");
            let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), method, &[self.monomorphize(selected.self_ty), tuple]);
            {
                let once = matches!(self.u.tcx.lang_items.by_def.get(&selected.trait_def), Some(LangItem::FnOnce | LangItem::AsyncFnOnce));
                let mutable = matches!(self.u.tcx.lang_items.by_def.get(&selected.trait_def), Some(LangItem::FnMut | LangItem::AsyncFnMut));
                let (recv, recv_ty) = if once && selected.derefs == 0 { (self.lower_expr(f), ft) } else {
                    // an FnMut callee is borrowed mutably: its overloaded derefs and indices are
                    // `deref_mut` / `index_mut` (typeck place_op.rs made them so), a Fn one's stay shared
                    let saved = std::mem::replace(&mut self.want_mut, mutable);
                    let (mut place, mut pt) = self.lower_place(f);
                    for k in 0..selected.derefs { (place, pt) = self.deref_place(e.0, k, place, pt); }
                    self.want_mut = saved;
                    if once { (self.read_place(&place, pt), pt) } else {
                        let receiver = if self.unsized_ty(pt) {
                            match place { Place::Regs(regs) => Val::L(regs), _ => panic!("unsized callable metadata") }
                        } else { let address = self.place_addr(&place, pt); Val::L(SmallVRegs::single(address)) };
                        (receiver, self.u.tcx.tys.intern(TyKind::Ref(mutable, pt, crate::types::RegionId::ERASED)))
                    }
                };
                let mut guards = Vec::new();
                let recv = self.guard_operand(args, recv, recv_ty, &mut guards);
                let tuple_addr = self.new_slot_for(tuple);
                let layout = self.layout(tuple);
                for (i, &arg) in args.iter().enumerate() {
                    let ty = params[i];
                    let value = self.lower_expr_coerced(arg, ty);
                    let value = self.guard_operand(&args[i + 1..], value, ty, &mut guards);
                    self.store_val(tuple_addr, layout.fields[i] as i32, ty, value);
                }
                self.unguard(&guards);
                return self.emit_instance(instance, vec![(recv, recv_ty), (Val::M(tuple_addr, 0), tuple)], t);
            }
        }
        // a callable reached as a place (behind references / smart pointers, or a `dyn Fn`
        // place however it was reached: `(*raw_ptr)(..)`, `(*boxed)(..)`) is called through
        // the place (rustc: the overloaded call takes the callee place by reference)
        let call_derefs = self.b.call_derefs(e.0).or_else(|| if matches!(self.kind_ref(ft), TyKind::Dyn(..)) { Some(0) } else { None });
        if let Some(n) = call_derefs {
            let (mut pl, mut pt) = self.lower_place(f);
            for k in 0..n {
                let (a, b) = self.deref_place(e.0, k, pl, pt);
                pl = a;
                pt = b;
            }
            // a fn item behind references (`identity: &F` with F = `Vec::new` / `T::default`):
            // zero-sized, the call is the item's direct call (rustc: `<&F as Fn>::call` forwards
            // to F's)
            if let TyKind::FnDef(..) = self.kind(pt) {
                ft = pt;
            } else {
                return match self.kind_ref(pt) {
                    sig @ TyKind::FnPtr(ps, ..) => {
                        let fv = self.read_place(&pl, pt);
                        let fv = self.to_leaves(fv, pt);
                        let mut vals = Vec::new();
                        let mut guards = Vec::new();
                        for (i, a) in args.iter().enumerate() {
                            let p = self.u.tcx.tys.list(*ps).get(i).copied().unwrap_or_else(|| self.body_ty(*a));
                            let v = self.lower_expr_coerced(*a, p);
                            let v = self.guard_operand(&args[i + 1..], v, p, &mut guards);
                            vals.push((v, p));
                        }
                        self.unguard(&guards);
                        let callee = self.fn_ptr_callee(fv[0], sig, t, &mut vals);
                        self.emit_call(callee, vals, t)
                    }
                    _ => {
                        self.err(self.pos, "unsupported call through a pointer".to_string());
                        self.unit()
                    }
                };
            }
        }
        match self.kind_ref(ft) {
            // a tuple constructor (a path, or a fn item value of it): the ADT built in place
            TyKind::FnDef(d0, gargs0, _) if matches!(self.u.prog.def(*d0).kind, DefKind::Variant | DefKind::Struct) => {
                let k = self.u.prog.def(*d0).kind;
                // the constructor's signature instantiated and normalized like any fn's (rustc
                // FnSig of a ctor = its field types, normalized at the call): a field declared
                // through a projection (`struct W<P: Pattern>(P::Searcher)`) is its concrete type
                let ps: Vec<TyId> = match self.u.tcx.ctor_sigs.get(&d0) {
                    Some(s) => s.params(&self.u.tcx.tys).iter().map(|p| self.u.tcx.normalize_erasing_late_bound_regions(&self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), self.u.tcx.tys.subst(*p, self.u.tcx.tys.list(*gargs0)))).collect(),
                    None => Vec::new(),
                };
                // (the callee value is zero-sized; an expression producing it still runs)
                if !matches!(self.ast().expr(strip_paren(self.ast(), f)).kind(), ExprKind::Path(_)) {
                    let _ = self.lower_expr(f);
                }
                let mut vals = Vec::new();
                let mut guards = Vec::new();
                for (i, a) in args.iter().enumerate() {
                    let pt = ps.get(i).copied().unwrap_or_else(|| self.body_ty(*a));
                    let v = self.lower_expr_coerced(*a, pt);
                    let v = self.guard_operand(&args[i + 1..], v, pt, &mut guards);
                    vals.push((v, pt));
                }
                self.unguard(&guards);
                let vi = if k == DefKind::Variant { self.u.prog.def(*d0).sub } else { 0 };
                self.build_enum(t, vi, vals)
            }
            TyKind::FnDef(d0, gargs0, _) => {
                let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), *d0, self.u.tcx.tys.list(*gargs0));
                let gargs = self.u.tcx.tys.list(*gargs0);
                let sig = self.u.tcx.fn_item_sig(&self.u.prog, *d0).cloned();
                let sig = match sig {
                    Some(s) => s,
                    None => return self.unit(),
                };
                let mut vals = Vec::new();
                let mut guards = Vec::new();
                for (i, a) in args.iter().enumerate() {
                    let pt = if i < sig.params(&self.u.tcx.tys).len() {
                        { let x = self.u.tcx.tys.subst_erasing_regions(sig.params(&self.u.tcx.tys)[i], gargs); let u = self.u; u.tcx.normalize_erasing_late_bound_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), x) }
                    } else {
                        self.body_ty(*a)
                    };
                    let v = self.lower_expr_coerced(*a, pt);
                    let v = self.guard_operand(&args[i + 1..], v, pt, &mut guards);
                    vals.push((v, pt));
                }
                // (the operands are consumed by the call below: no exit can drop them again)
                self.unguard(&guards);
                self.emit_instance(instance, vals, t)
            }

            sig @ TyKind::FnPtr(ps, ..) => {
                let fv = self.lower_expr(f);
                let fv = self.to_leaves(fv, ft);
                let mut vals = Vec::new();
                let mut guards = Vec::new();
                for (i, a) in args.iter().enumerate() {
                    let pt = self.u.tcx.tys.list(*ps).get(i).copied().unwrap_or_else(|| self.body_ty(*a));
                    let v = self.lower_expr_coerced(*a, pt);
                    let v = self.guard_operand(&args[i + 1..], v, pt, &mut guards);
                    vals.push((v, pt));
                }
                self.unguard(&guards);
                let callee = self.fn_ptr_callee(fv[0], sig, t, &mut vals);
                self.emit_call(callee, vals, t)
            }
            _ => {
                self.err(self.pos, format!("unsupported call of {} (selected {:?})", crate::typeck::ty_to_string(false, &self.u.prog, &self.u.tcx, ft), self.b.call_traits.get(&e.0).map(|s| s.trait_def)));
                self.unit()
            }
        }
    }

    /// The position of a method call's name (`f` in `a.f(x)`).
    pub(super) fn method_name_pos(&self, e: ExprId) -> u32 {
        match &self.ast().expr(e).kind() {
            ExprKind::MethodCall(_, row) => self.ast().seg_name(self.ast().row(*row).seg).lo,
            _ => self.pos,
        }
    }

    pub(super) fn lower_method(&mut self, e: ExprId, recv: ExprId, args: &[ExprId], t: TyId) -> Val {
        let m = match self.b.methods.get(&e.0) {
            Some(&m) => self.mono_method(m),
            None => return self.unit(),
        };
        let instance = crate::instance::Instance::expect_resolve(&self.u.tcx, &self.u.prog, crate::tcx::TypingEnv::fully_monomorphized(&self.u.prog), m.def, &m.args);
        let virt = matches!(instance.def, InstanceKind::Virtual(..));
        let sig = match self.u.tcx.fn_sig(&self.u.prog, m.def).cloned() {
            Some(s) => s,
            None => return self.unit(),
        };
        let self_pt = { let x = self.u.tcx.tys.subst_erasing_regions(sig.params(&self.u.tcx.tys)[0], &m.args); let u = self.u; u.tcx.normalize_erasing_late_bound_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), x) };
        // receiver with derefs, then autoref
        let rt = self.body_ty(recv);
        let recv_val = if m.autoref != 0 {
            // `make().method()`: lower_place makes the rvalue a statement temporary
            // a `&mut self` receiver makes the whole place mutable: overloaded derefs/indexes
            // in it are DerefMut/IndexMut (`(*v).push(x)`; rustc convert_place_derefs_to_mutable)
            let saved = self.want_mut;
            self.want_mut = m.autoref == 2;
            // a shared autoref of a promotable rvalue borrows a promoted static (rustc
            // promote_consts: the receiver's `&tmp` is a borrow like `&[A, B]`, so
            // `[A, B].iter()` may be returned)
            let promoted = if m.autoref == 1 && !self.is_place_expr(recv) && self.promotable(recv) { self.promote_rvalue(recv, true) } else { None };
            let (mut pl, mut pt) = match promoted {
                Some(p) => (Place::Mem(p, 0), rt),
                None => self.lower_place(recv),
            };
            for k in 0..m.derefs {
                let (a2, b2) = self.deref_place(e.0, k, pl, pt);
                pl = a2;
                pt = b2;
            }
            self.want_mut = saved;
            if self.unsized_ty(pt) {
                match pl {
                    Place::Regs(r) => Val::L(r),
                    _ => self.unit(),
                }
            } else if let TyKind::Array(_, n) = self.kind(pt) {
                let n = n.try_to_target_usize(&self.u.tcx.tys).expect("normalized array length");
                // array receiver for a slice method: unsize
                let a = self.place_addr(&pl, pt);
                let is_slice_self = matches!(self.kind_ref(self_pt), TyKind::Ref(_, x, _) if matches!(self.kind_ref(*x), TyKind::Slice(_)));
                if is_slice_self {
                    let l = self.iconst(n as i64);
                    Val::L(SmallVRegs::pair(a, l))
                } else {
                    Val::L(SmallVRegs::single(a))
                }
            } else {
                let a = self.place_addr(&pl, pt);
                Val::L(SmallVRegs::single(a))
            }
        } else {
            // `self: Box<Self>` / `Rc<Self>` on a trait object: the method was found at `dyn Tr`
            // behind the pointer, but the receiver is the pointer itself, moved into the call
            // (rustc: the receiver type Box<dyn Tr> matches `Box<Self>` at the first step)
            // (the probe also matches it at the pointer step itself, `Box<Box<dyn Tr>>` with
            // derefs = 1 when the receiver is the inner box: then the steps go to the pointer)
            let ptr_self = virt && m.derefs == 1 && matches!(self.kind(self_pt), TyKind::Adt(..)) && rt == self_pt;
            if m.derefs == 0 || ptr_self {
                self.lower_expr(recv)
            } else {
                // `guard.unwrap()` through Deref: the receiver is borrowed, not moved (a
                // temporary guard is dropped at the end of the statement)
                // by value through Boxes only (`self: Box<Self>` found under more boxes): the
                // value is moved out of the boxes, which are freed without it
                let mut inner = Some(rt);
                for _ in 0..m.derefs {
                    inner = inner.and_then(|t| self.box_inner(t));
                }
                let moves = inner.is_some_and(|t| self.needs_drop_glue(t));
                let local = if moves { self.field_move_path(recv) } else { None };
                // the boxes are a temporary's (`make().method()`, `make().boxed.method()`): it
                // drops without the value at the statement's end
                let temp = if moves && local.is_none() {
                    self.rvalue_proj(recv).or_else(|| self.rvalue_rooted(recv).then(|| (recv, Vec::new())))
                        .map(|(root, path)| (self.lower_rvalue_proj(root, &path), path))
                } else {
                    None
                };
                let mut pl = match &temp {
                    Some(((_, _, _, pl, _), _)) => pl.clone(),
                    None => self.lower_place(recv).0,
                };
                let mut cur = rt;
                for k in 0..m.derefs {
                    (pl, cur) = self.deref_place(e.0, k, pl, cur);
                }
                let v = self.read_place(&pl, cur);
                let boxes = (0..m.derefs).map(|_| (BOX_STEP, 0));
                if let Some((li, mut path)) = local {
                    path.extend(boxes);
                    self.moved_field(li, &path);
                } else if let Some(((a, t, f, _, _), mut path)) = temp {
                    path.extend(boxes);
                    self.moved_temp_part(f, &path);
                    self.stmt_temps.push((a, t, Some(f)));
                }
                v
            }
        };
        let mut guards = Vec::new();
        let recv_val = self.guard_operand(args, recv_val, self_pt, &mut guards);
        let mut vals = vec![(recv_val, self_pt)];
        for (i, a) in args.iter().enumerate() {
            let pt = if i + 1 < sig.params(&self.u.tcx.tys).len() {
                { let x = self.u.tcx.tys.subst_erasing_regions(sig.params(&self.u.tcx.tys)[i + 1], &m.args); let u = self.u; u.tcx.normalize_erasing_late_bound_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), x) }
            } else {
                self.body_ty(*a)
            };
            if i + 1 == args.len() && matches!(self.kind(pt), TyKind::Closure(..)) {
                if let Some(literal) = self.inline_closure(&instance, *a, pt, self_pt, t) {
                    self.unguard(&guards);
                    self.pos = self.method_name_pos(e);
                    return self.emit_combinator(literal, vals, t);
                }
            }
            let v = self.lower_expr_coerced(*a, pt);
            let v = self.guard_operand(&args[i + 1..], v, pt, &mut guards);
            vals.push((v, pt));
        }
        self.unguard(&guards);
        self.pos = self.method_name_pos(e);
        self.emit_instance(instance, vals, t)
    }
}
