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

    /// Direct calls into the bundled core. Reification and vtables still use
    /// normal slots. Only specialize a watched layout when the caller's own
    /// substitutions already carry its revision.
    pub(super) fn core_wrapper(&mut self, d: DefId, args: &[TyId], vals: &[(Val, TyId)], ret: TyId) -> Option<Val> {
        let u = self.u;
        let def = u.prog.def(d);
        let name = u.prog.name(d);
        if args.is_empty() && !matches!(name, "size" | "align" | "from_size_align_unchecked"
            | "saturating_add" | "saturating_sub" | "saturating_mul") && !name.starts_with("is_ascii") { return None; }
        if matches!(name, "min" | "max" | "clamp") && args == [ret] {
            return self.primitive_ord(d, name, vals, ret);
        }
        let covered = |ty: &TyId| super::mono_fold::covered_by_caller(u, &self.b.args, *ty);
        if def.kind == DefKind::Fn {
            if !matches!(name, "size_of" | "align_of" | "needs_drop" | "forget" | "drop" | "replace" | "dangling" | "dangling_mut"
                | "null" | "null_mut" | "from_ref" | "from_mut" | "read" | "write" | "slice_from_raw_parts" | "slice_from_raw_parts_mut")
                || !args.iter().all(covered) { return None; }
            return match (name, args, vals) {
                ("size_of" | "align_of" | "needs_drop", [_], []) | ("forget", [_], [_])
                    if u.core_path(&["mem", name]) == Some(d) => self.mem_intrinsic(name, args, vals, ret),
                ("drop", [_], [(v, ty)]) if u.core_path(&["mem", name]) == Some(d) => {
                    self.drop_val(v.clone(), *ty);
                    Some(self.unit())
                }
                ("replace", [ty], [dst, (src, _)]) if u.core_path(&["mem", name]) == Some(d) || u.core_path(&["ptr", name]) == Some(d) =>
                    Some(self.replace_at(dst, *ty, src.clone())),
                ("dangling" | "dangling_mut", [_], []) if u.core_path(&["ptr", name]) == Some(d) =>
                    self.mem_intrinsic("align_of", args, vals, ret),
                ("null" | "null_mut", [_], []) if u.core_path(&["ptr", name]) == Some(d) =>
                    self.mem_intrinsic("null_mut", args, vals, ret),
                ("from_ref" | "from_mut", [_], [(v, _)]) if u.core_path(&["ptr", name]) == Some(d) => Some(v.clone()),
                ("read", [_], [_]) if u.core_path(&["ptr", name]) == Some(d) => self.mem_intrinsic("ptr_read", args, vals, ret),
                ("write", [_], [_, _]) if u.core_path(&["ptr", name]) == Some(d) => self.mem_intrinsic("ptr_write", args, vals, ret),
                ("slice_from_raw_parts" | "slice_from_raw_parts_mut", [_], [_, _]) if u.core_path(&["ptr", name]) == Some(d) =>
                    self.mem_intrinsic("slice_from_raw", args, vals, ret),
                _ => None,
            };
        }
        if def.kind != DefKind::AssocFn { return None; }
        let lang = |item| u.tcx.lang_items.get(item);
        if matches!(name, "write_u32" | "write_u64" | "write_usize") && u.prog.def(def.parent).kind == DefKind::Trait {
            return self.hasher_word(def.parent, args, vals, ret);
        }
        if matches!(name, "enumerate" | "copied" | "cloned") && lang(LangItem::Iterator) == Some(def.parent) {
            let [value] = vals else { return None };
            let TyKind::Adt(adapter, ..) = self.kind(ret) else { return None };
            let kind = match name { "enumerate" => "Enumerate", "copied" => "Copied", _ => "Cloned" };
            let [iter, ..] = args else { return None };
            if u.core_path(&["iter", kind]) != Some(adapter) || !args.iter().all(covered)
                || !super::mono_fold::impl_covered_by_caller(u, &self.b.args, *iter) { return None; }
            let mut fields = vec![value.clone()];
            if name == "enumerate" {
                fields.push((Val::L(SmallVRegs::single(self.iconst(0))), u.tcx.tys.usize_));
            }
            return Some(self.build_record(ret, 0, fields));
        }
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
            let instance = self.trait_instance(from, "from_iter", &[ret, *elem, *iter])?;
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
        let tr = implementation.trait_def();
        if let ("to_string", TyKind::Param(0), [t], [value], Some(tr)) = (name, receiver, args, vals, tr) {
            if u.core_path(&["string", "ToString"]) == Some(tr) && covered(t) {
                return self.string_from_str(*t, value, ret);
            }
        }
        if tr.is_none() && matches!(receiver, TyKind::Int(_) | TyKind::Char) {
            let path = if matches!(receiver, TyKind::Char) { ["char", "inherent"] } else { ["num", "int_impls"] };
            if u.core_path(&path) != Some(u.prog.def(def.parent).parent) { return None; }
            if name.starts_with("is_ascii") && vals.len() == 1 {
                return self.ascii_predicate(name, implementation.self_ty, &vals[0]);
            }
            if name.starts_with("saturating_") && implementation.self_ty == ret {
                return self.saturating(name, ret, vals);
            }
            return None;
        }
        let access_trait = match (name, tr) {
            ("deref", Some(t)) => lang(LangItem::Deref) == Some(t),
            ("deref_mut", Some(t)) => lang(LangItem::DerefMut) == Some(t),
            ("index", Some(t)) => lang(LangItem::Index) == Some(t),
            ("index_mut", Some(t)) => lang(LangItem::IndexMut) == Some(t),
            _ => false,
        };
        if tr.is_some() && !access_trait { return None; }
        if matches!(receiver, TyKind::Adt(..) | TyKind::Slice(_) | TyKind::Ptr(..)) && args.iter().all(covered) {
            if name == "len" && matches!(receiver, TyKind::Slice(_)) && lang(LangItem::SliceLen) != Some(d) {
                return None;
            }
            if let Some(result) = self.core_accessor(d, receiver, name, args, vals, ret) {
                return Some(result);
            }
        }
        if tr.is_some() { return None; }
        if let Some(folded) = super::mono_fold::buffer_args(u, &self.b.args, receiver, name, args) {
            let id = u.fn_id(FnKey::Inst(d, folded));
            return Some(self.emit_call(Callee::Fn(id), vals.to_vec(), ret));
        }
        None
    }

    /// Resolve a named trait item with the caller's concrete substitutions.
    /// The selected implementation can belong to the program (e.g. From).
    pub(super) fn trait_instance(&self, tr: DefId, name: &str, args: &[TyId]) -> Option<Instance> {
        let u = self.u;
        let def = u.prog.def(tr);
        if def.krate != u.core_crate || def.kind != DefKind::Trait { return None; }
        let method = u.prog.traits[def.sub as usize].iter().copied().find(|&it| u.prog.name(it) == name)?;
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        u.tcx.resolve_instance_raw(&u.prog, env, method, args).ok()
    }

    /// The default Hasher methods pass their integer's native bytes to
    /// write. An overriding write_u* has its own impl item and never enters here.
    fn hasher_word(&mut self, tr: DefId, args: &[TyId], vals: &[(Val, TyId)], ret: TyId) -> Option<Val> {
        let ([hasher], [receiver, (value, ty)]) = (args, vals) else { return None };
        let u = self.u;
        if u.core_path(&["hash", "Hasher"]) != Some(tr)
            || !super::mono_fold::impl_covered_by_caller(u, &self.b.args, *hasher) { return None; }
        let write = self.trait_instance(tr, "write", args)?;
        let InstanceKind::Item(target) = write.def else { return None };
        let parent = u.prog.def(target).parent;
        if u.prog.def(parent).kind != DefKind::Impl || u.tcx.impl_row(&u.prog, parent)?.trait_def() != Some(tr) { return None; }
        let size = self.layout(*ty).size;
        let len = self.iconst(size as i64);
        let place = self.val_to_place(value.clone());
        let addr = self.place_addr(&place, *ty);
        let bytes = u.tcx.tys.intern(TyKind::Slice(u.tcx.tys.u8_));
        let reference = u.tcx.tys.intern(TyKind::Ref(false, bytes, crate::types::RegionId::ERASED));
        let arg = (Val::L(SmallVRegs::pair(addr, len)), reference);
        Some(self.emit_instance(write, vec![receiver.clone(), arg], ret))
    }

    fn string_from_str(&mut self, this: TyId, value: &(Val, TyId), ret: TyId) -> Option<Val> {
        let u = self.u;
        let tys = &u.tcx.tys;
        if !matches!(self.kind(ret), TyKind::Adt(d, ..) if u.core_path(&["string", "String"]) == Some(d)) { return None; }
        let borrowed = match self.kind(this) {
            TyKind::Str => false,
            TyKind::Ref(false, inner, _) if inner == tys.str_ => true,
            _ => return None,
        };
        let reference = tys.intern(TyKind::Ref(false, tys.str_, crate::types::RegionId::ERASED));
        let tr = u.core_path(&["convert", "From"])?;
        let from = self.trait_instance(tr, "from", &[ret, reference])?;
        let InstanceKind::Item(target) = from.def else { return None };
        let def = u.prog.def(target);
        if def.krate != u.core_crate || u.prog.def(def.parent).kind != DefKind::Impl
            || u.tcx.impl_row(&u.prog, def.parent)?.trait_def() != Some(tr) { return None; }
        let v = if borrowed {
            let p = self.to_leaves(value.0.clone(), value.1)[0];
            self.read_place(&Place::Mem(p, 0), reference)
        } else { value.0.clone() };
        Some(self.emit_instance(from, vec![(v, reference)], ret))
    }

    /// Only the primitive implementations of Ord admit a machine comparison.
    /// The default trait body is also callable for arbitrary user types.
    fn primitive_ord(&mut self, d: DefId, name: &str, vals: &[(Val, TyId)], ret: TyId) -> Option<Val> {
        let u = self.u;
        if !matches!(self.kind(ret), TyKind::Int(_) | TyKind::Bool | TyKind::Char) || self.is_wide(ret) { return None; }
        let tr = u.core_path(&["cmp", "Ord"])?;
        let def = u.prog.def(d);
        match def.kind {
            DefKind::Fn if matches!(name, "min" | "max") && u.core_path(&["cmp", name]) == Some(d) => {}
            DefKind::AssocFn if def.parent == tr => {}
            _ => return None,
        }
        let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
        let reference = TraitRef::new(&u.tcx.tys, tr, &[GenericArg::Type(ret)]);
        let relax_types::next_solver::select::ImplSource::UserDefined { impl_def_id, .. } =
            u.tcx.codegen_select_candidate(&u.prog, env, reference).ok()? else { return None };
        let row = u.tcx.impl_row(&u.prog, impl_def_id)?;
        if u.prog.def(impl_def_id).krate != u.core_crate || row.trait_def() != Some(tr) || row.self_ty != ret { return None; }
        let signed = self.int_ty(ret).signed;
        let a = self.to_leaves(vals[0].0.clone(), ret)[0];
        let b = self.to_leaves(vals[1].0.clone(), ret)[0];
        let result = if name == "clamp" {
            let upper = self.to_leaves(vals[2].0.clone(), ret)[0];
            let ordered = self.icmp(Cond::Le, signed, b, upper);
            let ok = self.f.block();
            let bad = self.f.block();
            self.term(Term::Branch(ordered, ok, bad));
            self.switch(bad);
            // Preserve the library's assertion, panic site and unwind behavior.
            let id = u.fn_id(FnKey::Inst(d, vec![ret]));
            self.emit_call(Callee::Fn(id), vals.to_vec(), ret);
            self.term(Term::Unreachable);
            self.switch(ok);
            let below = self.icmp(Cond::Lt, signed, a, b);
            let lower = self.select_word(below, b, a);
            let above = self.icmp(Cond::Gt, signed, lower, upper);
            self.select_word(above, upper, lower)
        } else {
            let lt = self.icmp(Cond::Lt, signed, a, b);
            if name == "max" { self.select_word(lt, b, a) } else { self.select_word(lt, a, b) }
        };
        Some(Val::L(SmallVRegs::single(result)))
    }

    fn select_word(&mut self, cond: VReg, yes: VReg, no: VReg) -> VReg {
        let out = self.f.vreg(Cls::I);
        self.emit(Inst::Sel(out, cond, yes, no));
        out
    }

    fn saturating(&mut self, name: &str, t: TyId, vals: &[(Val, TyId)]) -> Option<Val> {
        let [(a, ta), (b, tb)] = vals else { return None };
        if *ta != t || *tb != t || !self.is_prim_int(t) || self.is_wide(t) { return None; }
        let it = self.int_ty(t);
        let (op, iop) = match name {
            "saturating_add" => (BinOp::Add, IOp::Add),
            "saturating_sub" => (BinOp::Sub, IOp::Sub),
            "saturating_mul" => (BinOp::Mul, IOp::Mul),
            _ => return None,
        };
        let a = self.to_leaves(a.clone(), t)[0];
        let b = self.to_leaves(b.clone(), t)[0];
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(iop, it, d, a, b));
        let overflow = self.bin_overflow(op, it, a, b, d);
        let limit = if it.signed {
            let sign = if op == BinOp::Mul { self.ibin(IOp::Xor, false, a, b) } else { a };
            let zero = self.iconst(0);
            let negative = self.icmp(Cond::Lt, true, sign, zero);
            let max = i64::MAX >> (64 - it.bits);
            let lower = self.iconst(!max);
            let upper = self.iconst(max);
            self.select_word(negative, lower, upper)
        } else {
            self.iconst(if op == BinOp::Sub { 0 } else { (u64::MAX >> (64 - it.bits)) as i64 })
        };
        Some(Val::L(SmallVRegs::single(self.select_word(overflow, limit, d))))
    }

    fn ascii_predicate(&mut self, name: &str, t: TyId, arg: &(Val, TyId)) -> Option<Val> {
        if !matches!(self.kind(t), TyKind::Char | TyKind::Int(Prim::U8)) { return None; }
        let TyKind::Ref(false, recv, _) = self.kind(arg.1) else { return None };
        if recv != t { return None; }
        let p = self.to_leaves(arg.0.clone(), arg.1)[0];
        let v = self.load_val(p, 0, t);
        let x = self.to_leaves(v, t)[0];
        let range = |s: &mut Self, x, lo: u8, hi: u8| {
            let diff = s.f.vreg(Cls::I);
            s.emit(Inst::IBinI(IOp::Sub, U64, diff, x, lo as i64));
            let out = s.f.vreg(Cls::I);
            s.emit(Inst::ICmpI(Cond::Le, false, out, diff, (hi - lo) as i64));
            out
        };
        let pred = match name {
            "is_ascii" => range(self, x, 0, 127),
            "is_ascii_digit" => range(self, x, b'0', b'9'),
            "is_ascii_octdigit" => range(self, x, b'0', b'7'),
            "is_ascii_uppercase" => range(self, x, b'A', b'Z'),
            "is_ascii_lowercase" => range(self, x, b'a', b'z'),
            "is_ascii_graphic" => range(self, x, b'!', b'~'),
            "is_ascii_control" => {
                let a = range(self, x, 0, 31);
                let b = range(self, x, 127, 127);
                self.ibin(IOp::Or, false, a, b)
            }
            "is_ascii_whitespace" => {
                let a = range(self, x, 9, 10);
                let b = range(self, x, 12, 13);
                let space = range(self, x, 32, 32);
                let ctl = self.ibin(IOp::Or, false, a, b);
                self.ibin(IOp::Or, false, ctl, space)
            }
            "is_ascii_alphabetic" | "is_ascii_alphanumeric" | "is_ascii_hexdigit" | "is_ascii_punctuation" => {
                let lc = self.f.vreg(Cls::I);
                self.emit(Inst::IBinI(IOp::Or, U64, lc, x, 32));
                let alpha = range(self, lc, b'a', if name == "is_ascii_hexdigit" { b'f' } else { b'z' });
                if name == "is_ascii_alphabetic" { alpha } else {
                    let digit = range(self, x, b'0', b'9');
                    let either = self.ibin(IOp::Or, false, digit, alpha);
                    if name == "is_ascii_punctuation" {
                        let graphic = range(self, x, b'!', b'~');
                        self.ibin(IOp::Xor, false, graphic, either)
                    } else { either }
                }
            }
            _ => return None,
        };
        Some(Val::L(SmallVRegs::single(pred)))
    }

    fn replace_at(&mut self, dst: &(Val, TyId), ty: TyId, src: Val) -> Val {
        let p = self.to_leaves(dst.0.clone(), dst.1)[0];
        let old = self.read_place(&Place::Mem(p, 0), ty);
        self.store_val(p, 0, ty, src);
        old
    }

    /// Read a declared field through a shared or mutable receiver. In
    /// particular the allocator can change the placement of a Vec's fields.
    fn borrowed_field(&mut self, arg: &(Val, TyId), field: u32) -> Val {
        let TyKind::Ref(_, ty, _) = self.kind(arg.1) else { unreachable!("borrowed receiver") };
        let p = self.to_leaves(arg.0.clone(), arg.1)[0];
        let (place, ty) = self.project(&Place::Mem(p, 0), ty, 0, field);
        self.read_place(&place, ty)
    }

    /// Construct the same pointer pair as slice::Iter{,Mut}::new. For a
    /// ZST the end address is a wrapping byte count, never a dereference.
    pub(super) fn slice_iter(&mut self, elem: TyId, data: VReg, len: VReg, ret: TyId) -> Val {
        let end = if self.layout(elem).size == 0 {
            let end = self.f.vreg(Cls::I);
            self.emit(Inst::IBin(IOp::Add, self.ptr_ty(), end, data, len));
            end
        } else { self.element_ptr(data, len, elem) };
        let word = self.u.tcx.tys.usize_;
        self.build_record(ret, 0, vec![
            (Val::L(SmallVRegs::single(data)), word), (Val::L(SmallVRegs::single(end)), word),
            (self.unit(), self.u.tcx.tys.unit),
        ])
    }

    fn exact_chunks(&mut self, elem: TyId, slice: &(Val, TyId), size: &(Val, TyId), ret: TyId) -> Option<Val> {
        let u = self.u;
        let panic = u.core_path(&["panicking", "panic_str"])?;
        let param = u.tcx.fn_sig(&u.prog, panic)?.params(&u.tcx.tys)[0];
        let parts = self.to_leaves(slice.0.clone(), slice.1);
        let width = self.to_leaves(size.0.clone(), size.1)[0];
        let valid = self.f.block();
        let zero = self.f.block();
        let z = self.iconst(0);
        let nonzero = self.icmp(Cond::Ne, false, width, z);
        self.term(Term::Branch(nonzero, valid, zero));
        self.switch(zero);
        let s = b"chunk size must be non-zero";
        let msg = self.sym_val(u.lit_sym(s));
        let len = self.iconst(s.len() as i64);
        let id = u.fn_id(FnKey::Inst(panic, Vec::new()));
        self.emit_call(Callee::Fn(id), vec![(Val::L(SmallVRegs::pair(msg, len)), param)], u.tcx.tys.never);
        self.switch(valid);
        let rem = self.f.vreg(Cls::I);
        let mid = self.f.vreg(Cls::I);
        self.emit(Inst::IBin(IOp::Rem, self.ptr_ty(), rem, parts[1], width));
        self.emit(Inst::IBin(IOp::Sub, self.ptr_ty(), mid, parts[1], rem));
        let tail = self.element_ptr(parts[0], mid, elem);
        Some(self.build_record(ret, 0, vec![
            (Val::L(SmallVRegs::pair(parts[0], mid)), slice.1),
            (Val::L(SmallVRegs::pair(tail, rem)), slice.1), size.clone(),
        ]))
    }

    fn core_accessor(&mut self, d: DefId, receiver: &TyKind, name: &str, args: &[TyId], vals: &[(Val, TyId)], ret: TyId) -> Option<Val> {
        let u = self.u;
        let lang = |item| u.tcx.lang_items.get(item);
        let ad = match receiver { TyKind::Adt(d, ..) => Some(*d), _ => None };
        let is = |item| ad.is_some() && lang(item) == ad;
        let core = |module, ty| ad.is_some_and(|d| u.prog.name(d) == ty && u.core_path(&[module, ty]) == Some(d));
        if (is(LangItem::Option) || core("result", "Result")) && !self.is_never(ret) {
            return self.core_enum_method(is(LangItem::Option), name, vals, ret);
        }
        let nonnull = is(LangItem::NonNull);
        let raw = matches!(receiver, TyKind::Ptr(..));
        let slice = matches!(receiver, TyKind::Slice(e) if matches!(u.tcx.tys.kind(*e), TyKind::Param(0)));
        let cell = || core("cell", "Cell");
        let shared = || core("sync", "Arc") || core("rc", "Rc");
        match (name, args, vals) {
            ("iter" | "iter_mut", [elem], [(v, ty)]) if slice => {
                let parts = self.to_leaves(v.clone(), *ty);
                Some(self.slice_iter(*elem, parts[0], parts[1], ret))
            }
            ("chunks_exact" | "chunks_exact_mut", [elem], [arg, size]) if slice => self.exact_chunks(*elem, arg, size, ret),
            ("index" | "index_mut" | "get" | "get_mut" | "get_unchecked" | "get_unchecked_mut", [elem, _], _) if slice =>
                self.core_index(*elem, false, name, vals, ret),
            ("index" | "index_mut", [elem, _, _], _) if core("vec", "Vec") => self.core_index(*elem, true, name, vals, ret),
            ("dangling", [_], []) if nonnull => self.mem_intrinsic("align_of", args, vals, ret),
            ("add" | "offset" | "sub", [_], [_, _]) if nonnull || raw =>
                self.mem_intrinsic(if name == "sub" { "ptr_sub" } else { "ptr_add" }, args, vals, ret),
            ("byte_add" | "byte_sub" | "byte_offset" | "wrapping_byte_add" | "wrapping_byte_sub" | "wrapping_byte_offset",
                [_], [(v, ty), (n, nt)]) if nonnull || raw => {
                let mut ptr = self.to_leaves(v.clone(), *ty);
                let n = self.to_leaves(n.clone(), *nt)[0];
                let addr = self.f.vreg(Cls::I);
                let op = if name.ends_with("byte_sub") { IOp::Sub } else { IOp::Add };
                self.emit(Inst::IBin(op, self.ptr_ty(), addr, ptr[0], n));
                ptr[0] = addr;
                Some(Val::L(ptr))
            }
            ("len" | "is_empty", [_], [(v, ty)]) if slice || nonnull || raw => {
                let len = self.to_leaves(v.clone(), *ty)[1];
                Some(self.len_or_empty(name, len))
            }
            ("first" | "first_mut" | "last" | "last_mut", [elem], [(v, ty)]) if slice && self.null_niche(ret) => {
                let ptr = self.to_leaves(v.clone(), *ty);
                let idx = if name.starts_with("last") {
                    let i = self.f.vreg(Cls::I);
                    self.emit(Inst::IBinI(IOp::Sub, self.ptr_ty(), i, ptr[1], 1));
                    i
                } else { self.iconst(0) };
                Some(self.slice_get(*elem, ptr[0], ptr[1], idx))
            }
            ("as_ptr" | "as_mut_ptr", [_], [_]) if slice || raw || (nonnull && name == "as_mut_ptr") => self.mem_intrinsic("slice_ptr", args, vals, ret),
            ("cast", [_, _], [_]) | ("addr", [_], [_]) if nonnull || raw => self.mem_intrinsic("slice_ptr", args, vals, ret),
            ("cast_mut" | "cast_const", [_], [(v, _)]) if raw => Some(v.clone()),
            ("is_null", [_], [_]) if raw => self.mem_intrinsic("ptr_is_null", args, vals, ret),
            ("as_ref_unchecked" | "as_mut_unchecked", [_], [(v, _)]) if raw => Some(v.clone()),
            ("as_ref" | "as_mut", [_], [(v, _)]) if raw && self.null_niche(ret) => Some(v.clone()),
            ("as_ptr" | "new_unchecked" | "from_ref" | "from_mut", [_], [(v, _)]) if nonnull => Some(v.clone()),
            ("new", [_], [(v, _)]) if nonnull && self.null_niche(ret) => Some(v.clone()),
            ("as_ref" | "as_mut", [_], [arg]) if nonnull => Some(self.borrowed_field(arg, 0)),
            ("slice_from_raw_parts", [_], [_, _]) if nonnull => self.mem_intrinsic("slice_from_raw", args, vals, ret),
            ("drop_in_place", [t], [_]) if (nonnull || raw) && !self.needs_drop_glue(*t) => Some(self.unit()),
            ("read", [_], [_]) if nonnull || raw => self.mem_intrinsic("ptr_read", args, vals, ret),
            ("write", [_], [_, _]) if nonnull || raw => self.mem_intrinsic("ptr_write", args, vals, ret),
            ("new", [_], []) if is(LangItem::AllocLayout) => {
                let word = u.tcx.tys.usize_;
                let size = self.mem_intrinsic("size_of", args, vals, word)?;
                let align = self.mem_intrinsic("align_of", args, vals, word)?;
                Some(self.build_record(ret, 0, vec![(size, word), (align, word)]))
            }
            ("from_size_align_unchecked", [], [_, _]) if is(LangItem::AllocLayout) => Some(self.build_record(ret, 0, vals.to_vec())),
            ("size" | "align", [], [arg]) if is(LangItem::AllocLayout) => Some(self.borrowed_field(arg, (name == "align") as u32)),
            ("new" | "into_inner", [_], [(v, _)]) if is(LangItem::ManuallyDrop) || is(LangItem::UnsafeCell) || cell() => Some(v.clone()),
            ("deref" | "deref_mut", [_], [(v, _)]) if is(LangItem::ManuallyDrop) => Some(v.clone()),
            ("take", [_], [_]) if is(LangItem::ManuallyDrop) => self.mem_intrinsic("ptr_read", args, vals, ret),
            ("drop", [_], [_]) if is(LangItem::ManuallyDrop) => self.mem_intrinsic("drop_in_place", args, vals, ret),
            // A union is always memory-backed, including for a scalar T.
            ("new", [t], [(v, _)]) if is(LangItem::MaybeUninit) => {
                let addr = self.new_slot_for(ret);
                let offset = self.layout(ret).fields[1] as i32;
                self.store_val(addr, offset, *t, v.clone());
                Some(Val::M(addr, 0))
            }
            ("uninit", [_], []) if is(LangItem::MaybeUninit) => Some(Val::M(self.new_slot_for(ret), 0)),
            ("as_ptr" | "as_mut_ptr" | "assume_init_ref" | "assume_init_mut", [_], [(v, _)]) if is(LangItem::MaybeUninit) => Some(v.clone()),
            ("assume_init", [_], [(Val::M(base, off), ty)]) if is(LangItem::MaybeUninit) => {
                let offset = self.layout(*ty).fields[1] as i32;
                Some(self.load_val(*base, *off + offset, ret))
            }
            ("assume_init_read", [_], [_]) if is(LangItem::MaybeUninit) => self.mem_intrinsic("ptr_read", args, vals, ret),
            ("assume_init_drop", [_], [_]) if is(LangItem::MaybeUninit) => self.mem_intrinsic("drop_in_place", args, vals, ret),
            ("write", [_], [(v, _), _]) if is(LangItem::MaybeUninit) => {
                self.mem_intrinsic("ptr_write", args, vals, ret)?;
                Some(v.clone())
            }
            ("get" | "get_mut" | "raw_get" | "from_mut", [_], [(v, _)]) if is(LangItem::UnsafeCell) => Some(v.clone()),
            ("get_mut" | "as_ptr" | "from_mut", [_], [(v, _)]) if cell() => Some(v.clone()),
            ("get", [_], [_]) if cell() => self.mem_intrinsic("ptr_read", args, vals, ret),
            ("set" | "replace", [t], [dst, (src, _)]) if cell() || is(LangItem::UnsafeCell) => {
                let old = self.replace_at(dst, *t, src.clone());
                if name == "replace" { return Some(old); }
                self.drop_val(old, *t);
                Some(self.unit())
            }
            ("new" | "new_unchecked" | "into_inner" | "into_inner_unchecked" | "get_ref" | "into_ref" | "get_mut" | "get_unchecked_mut",
                [_], [(v, _)]) if is(LangItem::Pin) => Some(v.clone()),
            ("as_ref" | "as_mut" | "deref" | "deref_mut", [p], [arg]) if is(LangItem::Pin) => {
                // Pin projects through P's Deref impl. Only these core handles
                // and references are known to return the stored pointer.
                match self.kind(*p) {
                    TyKind::Ref(..) => Some(self.borrowed_field(arg, 0)),
                    TyKind::Adt(handle, ..) if lang(LangItem::OwnedBox) == Some(handle)
                        || u.core_path(&["sync", "Arc"]) == Some(handle) || u.core_path(&["rc", "Rc"]) == Some(handle) => {
                        let ptr = self.to_leaves(arg.0.clone(), arg.1)[0];
                        let (field, ty) = self.project(&Place::Mem(ptr, 0), *p, 0, 0);
                        Some(self.read_place(&field, ty))
                    }
                    _ => None,
                }
            }
            ("into_raw" | "from_raw" | "into_non_null" | "from_non_null", [_], [(v, _)]) if is(LangItem::OwnedBox) => Some(v.clone()),
            ("as_ptr" | "as_mut_ptr" | "deref" | "deref_mut", [_, _], [arg]) if is(LangItem::OwnedBox) => Some(self.borrowed_field(arg, 0)),
            ("as_ptr" | "deref", [_], [arg]) if shared() => Some(self.borrowed_field(arg, 0)),
            ("ptr_eq", [_], [a, b]) if shared() => {
                let (Val::L(a), Val::L(b)) = (self.borrowed_field(a, 0), self.borrowed_field(b, 0)) else { unreachable!() };
                Some(Val::L(SmallVRegs::single(self.icmp(Cond::Eq, false, a[0], b[0]))))
            }
            ("new", [_], []) | ("new_in", [_, _], [_]) if core("vec", "Vec") => {
                let (word, unit) = (u.tcx.tys.usize_, u.tcx.tys.unit);
                let ptr = self.mem_intrinsic("align_of", args, vals, word)?;
                let zero = Val::L(SmallVRegs::single(self.iconst(0)));
                let alloc = vals.first().cloned().unwrap_or_else(|| (self.unit(), unit));
                Some(self.build_record(ret, 0, vec![(ptr, word), (zero.clone(), word), (zero, word), (self.unit(), unit), alloc]))
            }
            ("len" | "is_empty" | "capacity" | "as_ptr" | "as_mut_ptr" | "as_slice" | "as_mut_slice" | "deref" | "deref_mut" | "set_len"
                | "push" | "pop" | "clear", [elem, _], [arg, rest @ ..]) if core("vec", "Vec") => {
                let TyKind::Ref(_, vec, _) = self.kind(arg.1) else { return None };
                let p = self.to_leaves(arg.0.clone(), arg.1)[0];
                let fields = &self.layout(vec).fields;
                let word = u.tcx.tys.usize_;
                let load = |s: &mut Self, i: usize| {
                    let r = s.f.vreg(Cls::I);
                    s.emit(Inst::Load(s.pmem(), r, p, fields[i] as i32));
                    r
                };
                let capacity = |s: &mut Self| {
                    if s.layout(*elem).size == 0 { s.iconst(if s.pb() == 4 { u32::MAX as i64 } else { -1 }) }
                    else { load(s, 1) }
                };
                let store_len = |s: &mut Self, r| s.emit(Inst::Store(s.pmem(), p, fields[2] as i32, r));
                Some(match name {
                    "len" | "is_empty" => {
                        let len = load(self, 2);
                        self.len_or_empty(name, len)
                    }
                    "capacity" => Val::L(SmallVRegs::single(capacity(self))),
                    "as_ptr" | "as_mut_ptr" => Val::L(SmallVRegs::single(load(self, 0))),
                    "set_len" => {
                        self.store_val(p, fields[2] as i32, word, rest[0].0.clone());
                        self.unit()
                    }
                    "push" => {
                        let parent = u.prog.def(d).parent;
                        let grow = u.prog.impls[u.prog.def(parent).sub as usize].items.iter().copied()
                            .find(|&it| u.prog.name(it) == "grow_one" && u.prog.def(it).krate == u.core_crate)?;
                        let len = load(self, 2);
                        let cap = capacity(self);
                        let full = self.icmp(Cond::Eq, false, len, cap);
                        let slow = self.f.block();
                        let write = self.f.block();
                        self.term(Term::Branch(full, slow, write));
                        self.switch(slow);
                        let mark = self.keep_on_unwind(&rest[0].0, *elem);
                        let args = super::mono_fold::buffer_args(u, &self.b.args, receiver, "grow_one", args).unwrap_or_else(|| args.to_vec());
                        let id = u.fn_id(FnKey::Inst(grow, args));
                        self.emit_call(Callee::Fn(id), vec![arg.clone()], u.tcx.tys.unit);
                        self.truncate_scopes(mark);
                        self.goto(write);
                        self.switch(write);
                        // Growth preserves the length but can move the buffer.
                        let data = load(self, 0);
                        let addr = self.element_ptr(data, len, *elem);
                        self.store_val(addr, 0, *elem, rest[0].0.clone());
                        let next = self.f.vreg(Cls::I);
                        self.emit(Inst::IBinI(IOp::Add, self.ptr_ty(), next, len, 1));
                        store_len(self, next);
                        self.unit()
                    }
                    "pop" => {
                        let len = load(self, 2);
                        let empty = self.f.vreg(Cls::I);
                        self.emit(Inst::ICmpI(Cond::Eq, false, empty, len, 0));
                        let out = self.new_slot_for(ret);
                        let none = self.f.block();
                        let some = self.f.block();
                        let join = self.f.block();
                        self.term(Term::Branch(empty, none, some));
                        self.switch(none);
                        self.store_disc(out, 0, ret, self.variant_index(ret, LangItem::OptionNone));
                        self.goto(join);
                        self.switch(some);
                        let last = self.f.vreg(Cls::I);
                        self.emit(Inst::IBinI(IOp::Sub, self.ptr_ty(), last, len, 1));
                        store_len(self, last);
                        let data = load(self, 0);
                        let addr = self.element_ptr(data, last, *elem);
                        let value = self.load_val(addr, 0, *elem);
                        let vi = self.variant_index(ret, LangItem::OptionSome);
                        self.store_disc(out, 0, ret, vi);
                        let (pl, t) = self.project(&Place::Mem(out, 0), ret, vi, 0);
                        self.write_place(&pl, t, value);
                        self.goto(join);
                        self.switch(join);
                        Val::M(out, 0)
                    }
                    "clear" => {
                        let drops = self.needs_drop_glue(*elem);
                        let len = drops.then(|| load(self, 2));
                        let zero = self.iconst(0);
                        store_len(self, zero);
                        if let Some(len) = len {
                            let data = load(self, 0);
                            let slice = u.tcx.tys.intern(TyKind::Slice(*elem));
                            self.drop_unsized(data, len, slice);
                        }
                        self.unit()
                    }
                    _ => Val::L(SmallVRegs::pair(load(self, 0), load(self, 2))),
                })
            }
            _ => None,
        }
    }

    /// A moved parameter belongs to the inlined callee. Give it its own
    /// scope so it unwinds before even a pre-2024 tail expression's locals.
    /// The normal edge consumes it and discards the scope without dropping.
    fn keep_on_unwind(&mut self, value: &Val, ty: TyId) -> usize {
        let mark = self.scope_marks.len();
        if self.unwind_on() && self.needs_drop_glue(ty) {
            let pl = self.val_to_place(value.clone());
            let addr = self.place_addr(&pl, ty);
            self.push_scope();
            self.push_scope_temp(mark, (addr, ty, None));
        }
        mark
    }

    fn core_enum_method(&mut self, option: bool, name: &str, vals: &[(Val, TyId)], ret: TyId) -> Option<Val> {
        let u = self.u;
        let (arg, rest) = vals.split_first()?;
        let (good, bad) = if option {
            (LangItem::OptionSome, LangItem::OptionNone)
        } else {
            (LangItem::ResultOk, LangItem::ResultErr)
        };
        let (src, place) = match name {
            "is_some" | "is_none" | "is_ok" | "is_err" | "take" | "as_ref" | "as_mut" => {
                let TyKind::Ref(_, t, _) = self.kind(arg.1) else { return None };
                let addr = self.to_leaves(arg.0.clone(), arg.1)[0];
                (t, Place::Mem(addr, 0))
            }
            "ok" | "err" | "unwrap_or" | "unwrap" | "expect" | "unwrap_unchecked" =>
                (arg.1, self.val_to_place(arg.0.clone())),
            _ => return None,
        };
        let yes = self.variant_index(src, good);
        let no = self.variant_index(src, bad);
        match name {
            "take" => {
                let old = self.read_place(&place, src);
                let Place::Mem(base, off) = place else { unreachable!() };
                self.store_disc(base, off, src, no);
                return Some(old);
            }
            "is_some" | "is_none" | "is_ok" | "is_err" => {
                let idx = if matches!(name, "is_some" | "is_ok") { yes } else { no };
                let tag = self.read_tag(&place, src)?[0];
                // Both core enums use implicit, consecutive discriminants.
                let discr = self.iconst(idx as i64);
                return Some(Val::L(SmallVRegs::single(self.icmp(Cond::Eq, false, tag, discr))));
            }
            "unwrap" | "expect" | "unwrap_unchecked" => {
                if name != "unwrap_unchecked" {
                    let fail = if option {
                        u.core_path(&["option", if name == "expect" { "expect_failed" } else { "unwrap_failed" }])?
                    } else { u.core_path(&["result", "unwrap_failed"])? };
                    let params = u.tcx.fn_sig(&u.prog, fail)?.params(&u.tcx.tys);
                    let debug = if option { None } else {
                        let TyKind::Ref(_, dy, _) = self.kind(params[1]) else { return None };
                        Some(dy)
                    };
                    let failed = self.f.block();
                    self.test_tag(&place, src, yes, failed);
                    let ok = self.cur;
                    self.switch(failed);
                    let mark = self.scope_marks.len();
                    let mut args = rest.to_vec();
                    if let Some(dy) = debug {
                        if name == "unwrap" {
                            let s = b"called `Result::unwrap()` on an `Err` value";
                            let msg = self.sym_val(u.lit_sym(s));
                            let len = self.iconst(s.len() as i64);
                            args.push((Val::L(SmallVRegs::pair(msg, len)), params[0]));
                        }
                        let (pl, err) = self.project(&place, src, no, 0);
                        let addr = self.place_addr(&pl, err);
                        self.keep_on_unwind(&Val::M(addr, 0), err);
                        let vt = self.vtable_ptr(err, dy).unwrap_or_else(|m| {
                            self.err(self.pos, m);
                            self.iconst(1)
                        });
                        args.push((Val::L(SmallVRegs::pair(addr, vt)), params[1]));
                    }
                    let id = u.fn_id(FnKey::Inst(fail, Vec::new()));
                    self.emit_call(Callee::Fn(id), args, u.tcx.tys.never);
                    self.truncate_scopes(mark);
                    self.switch(ok);
                }
                let (pl, t) = self.project(&place, src, yes, 0);
                return Some(self.read_place(&pl, t));
            }
            _ => {}
        }

        let result = self.result_place(ret);
        let fail = self.f.block();
        let join = self.f.block();
        self.test_tag(&place, src, yes, fail);
        for (vi, present) in [(yes, true), (no, !option)] {
            if vi == no { self.switch(fail); }
            let payload = present.then(|| self.project(&place, src, vi, 0));
            let out = match name {
                "as_ref" | "as_mut" => {
                    let mut fields = Vec::new();
                    if let Some((pl, t)) = payload {
                        let addr = self.place_addr(&pl, t);
                        let ty = u.tcx.tys.intern(TyKind::Ref(name == "as_mut", t, crate::types::RegionId::ERASED));
                        fields.push((Val::L(SmallVRegs::single(addr)), ty));
                    }
                    self.build_enum(ret, vi, fields)
                }
                "ok" | "err" => {
                    let (pl, t) = payload.unwrap();
                    let v = self.read_place(&pl, t);
                    if (name == "ok") == (vi == yes) {
                        self.build_enum(ret, self.variant_index(ret, LangItem::OptionSome), vec![(v, t)])
                    } else {
                        self.drop_val(v, t);
                        self.build_enum(ret, self.variant_index(ret, LangItem::OptionNone), vec![])
                    }
                }
                "unwrap_or" => {
                    let mut keep = rest[0].0.clone();
                    if let Some((pl, t)) = payload {
                        let mut discard = self.read_place(&pl, t);
                        if vi == yes { std::mem::swap(&mut discard, &mut keep); }
                        // The selected value has moved to the return place.
                        // Only the unused argument is in the callee's drop scope.
                        self.drop_val(discard, t);
                    }
                    keep
                }
                _ => unreachable!(),
            };
            self.write_place(&result, ret, out);
            self.goto(join);
        }
        self.switch(join);
        Some(self.read_place(&result, ret))
    }

    /// Overloaded indexing reaches this point after disjoint_index recorded
    /// the subscript. A Vec loads its buffer only after evaluating the index.
    fn core_index(&mut self, elem: TyId, vec: bool, name: &str, vals: &[(Val, TyId)], ret: TyId) -> Option<Val> {
        let [arg, (idx, ty)] = vals else { return None };
        let u = self.u;
        let word = u.tcx.tys.usize_;
        let range = matches!(self.kind(*ty), TyKind::Adt(d, args, _)
            if u.tcx.lang_items.get(LangItem::Range) == Some(d) && u.tcx.tys.list(args) == [word]);
        if !range && *ty != word { return None; }
        let optional = matches!(name, "get" | "get_mut");
        if optional && !self.null_niche(ret) { return None; }
        let checked = matches!(name, "index" | "index_mut");
        let (data, len) = if vec {
            let (Val::L(data), Val::L(len)) = (self.borrowed_field(arg, 0), self.borrowed_field(arg, 2)) else { unreachable!() };
            (data[0], len[0])
        } else {
            let p = self.to_leaves(arg.0.clone(), arg.1);
            (p[0], p[1])
        };
        let index = self.to_leaves(idx.clone(), *ty);
        let lo = index[0];
        if !range {
            if optional { return Some(self.slice_get(elem, data, len, lo)); }
            if checked { self.bounds_check(lo, len, Some(u.core_path(&["panicking", "panic_bounds"])?)); }
            return Some(Val::L(SmallVRegs::single(self.element_ptr(data, lo, elem))));
        }
        let hi = index[1];
        if checked {
            for (a, b, name) in [(lo, hi, "slice_index_order_fail"), (hi, len, "slice_end_index_len_fail")] {
                let fail = u.core_path(&["panicking", name]).expect("core slice range panic helper");
                let check = self.icmp(Cond::Le, false, a, b);
                self.check_index_or_panic(check, a, b, Some(fail));
            }
        }
        let p = self.f.vreg(Cls::I);
        let n = self.f.vreg(Cls::I);
        let join = optional.then(|| {
            let valid = self.range_in_bounds(lo, hi, len);
            let join = self.f.block();
            let some = self.f.block();
            self.emit(Inst::Iconst(p, 0));
            self.emit(Inst::Iconst(n, 0));
            self.term(Term::Branch(valid, some, join));
            self.switch(some);
            join
        });
        let addr = self.element_ptr(data, lo, elem);
        self.emit(Inst::Mov(p, addr));
        self.emit(Inst::IBin(IOp::Sub, self.ptr_ty(), n, hi, lo));
        if let Some(join) = join {
            self.goto(join);
            self.switch(join);
        }
        Some(Val::L(SmallVRegs::pair(p, n)))
    }

    fn len_or_empty(&mut self, name: &str, len: VReg) -> Val {
        if name == "len" { return Val::L(SmallVRegs::single(len)); }
        let d = self.f.vreg(Cls::I);
        self.emit(Inst::ICmpI(Cond::Eq, false, d, len, 0));
        Val::L(SmallVRegs::single(d))
    }

    /// Option can carry the pointer directly only with a null data niche.
    fn null_niche(&mut self, t: TyId) -> bool {
        let l = self.layout(t);
        l.leaves.is_some() && l.tag == Some((0, self.pmem()))
            && matches!(l.enc, crate::layout::TagEnc::Niche { untagged, start: 0, .. }
                if untagged == self.variant_index(t, LangItem::OptionSome))
    }

    fn slice_get(&mut self, elem: TyId, data: VReg, len: VReg, idx: VReg) -> Val {
        let p = self.f.vreg(Cls::I);
        let yes = self.f.block();
        let join = self.f.block();
        self.emit(Inst::Iconst(p, 0));
        let ok = self.icmp(Cond::Lt, false, idx, len);
        self.term(Term::Branch(ok, yes, join));
        self.switch(yes);
        let addr = self.element_ptr(data, idx, elem);
        self.emit(Inst::Mov(p, addr));
        self.goto(join);
        self.switch(join);
        Val::L(SmallVRegs::single(p))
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
                let d = self.element_ptr(p[0], n[0], g0?);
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
