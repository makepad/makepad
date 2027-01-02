//! Generated fns: shims, bridges, discriminants and drop glue.

use super::*;

// ---------------------------------------------------------------- glue

/// Compiler-generated helper functions per type. GLUE_DROP: `fn(p: *mut T)` runs T's Drop
/// impl (if any) and then drops every field that needs it, in declaration order.
/// Static `core::panic::Location { file, line, col }` data (memoized per site).
pub fn location_const(u: &Unit, path: &str, line: u32, col: u32) -> relax_backend::rir::Sym {
    let a = location_addr(u, path, line, col);
    if a == 0 {
        return u.syms.intern(crate::syms::SymKind::Rt("null"), 0);
    }
    u.data_sym(a)
}

pub(super) fn location_addr(u: &Unit, path: &str, line: u32, col: u32) -> u64 {
    // keyed by the file as the object names it: two spellings of one file (a module another
    // crate declares with `#[path]`) are one object, as the pool identifies it by that name
    let key = (crate::builtins::file_macro_path(path), line, col);
    if let Some(&a) = u.locations.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return a;
    }
    let loc = u.tcx.lang_items.get(LangItem::PanicLocation);
    let lay = match loc {
        Some(d) => {
            let t = u.tcx.tys.intern(TyKind::Adt(d, crate::types::List::EMPTY, crate::types::RegionArgsId::EMPTY));
            u.layout_of(t)
        }
        None => return 0,
    };
    if lay.fields.len() != 3 {
        return 0;
    }
    let path = key.0.as_str();
    // `file_bytes_with_nul` (rustc Location::file_as_c_str): the name plus its terminating nul
    let mut file_bytes = path.as_bytes().to_vec();
    file_bytes.push(0);
    let fa = u.lit_data(&file_bytes);
    let mut blob = vec![0u8; lay.size as usize];
    let put = |blob: &mut Vec<u8>, off: u32, b: &[u8]| {
        let o = off as usize;
        if o + b.len() <= blob.len() {
            blob[o..o + b.len()].copy_from_slice(b);
        }
    };
    let pb = u.ptr_bytes();
    put(&mut blob, lay.fields[0], &u.ptr_word(fa));
    put(&mut blob, lay.fields[0] + pb, &u.ptr_word(file_bytes.len() as u64));
    put(&mut blob, lay.fields[1], &line.to_le_bytes());
    put(&mut blob, lay.fields[2], &col.to_le_bytes());
    // pointer words: the file name's bytes; the rest integers
    let mut words = vec![None; (blob.len() + pb as usize - 1) / pb as usize];
    assert!(lay.fields[0] % pb == 0, "Location's file field is not pointer-aligned");
    words[(lay.fields[0] / pb) as usize] = Some(u.data_sym(fa));
    let a = u.data(&blob, lay.align.max(1) as u64, crate::syms::DataKind::Words(words));
    u.syms.set_data_name(a, format!("loc:{}:{}:{}", path, line, col));
    // another thread may have made this location meanwhile (the memo is not held while the
    // object is built): every user gets the first one -- one symbol per location, whatever the
    // compile order (one constant pool word; the copy made here stays unused)
    // identity state: the memo's key is the program's, not the compiler arena's
    let _k = crate::zone_alloc::kept();
    let key = key.clone();
    *u.locations.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_insert(a)
}

/// Does fn instance slot `id` take the implicit caller location (a #[track_caller] fn)?
pub fn takes_caller_loc(u: &Unit, id: u32) -> bool {
    let ahead = crate::jit::lower_ahead_fn_key(id);
    match ahead.as_ref().unwrap_or_else(|| u.fns[id as usize].key()) {
        FnKey::Inst(d, _) => u.tcx.fn_sig(&u.prog, *d).map_or(false, |s| s.track_caller()),
        FnKey::Shim(ShimInstance { kind: ShimKind::ClosureOnce { track_caller, .. }, .. }) => *track_caller,
        FnKey::Shim(ShimInstance { kind: ShimKind::VTable(d), .. }) => u.tcx.fn_sig(&u.prog, *d).is_some_and(|s| s.track_caller()),
        _ => false,
    }
}

/// The body of a provided crate's bound fn (provided.rs): Relax's own ABI on the outside, one
/// uniform C call of its shim inside. Each argument is stored to a stack slot (or passed where
/// the caller's copy already is, for arguments passed by address), the slot addresses go in an
/// array, the shim moves them out and writes the result to the result slot (or the caller's
/// result address). A shim that caught a panic returns 1: its text is read through the crate's
/// `__host_last_panic` and raised here as a Relax panic. One that caught this thread's own panic
/// on its way through the op's frames (relax_api::CallerPanic) returns 2: it goes on.
pub fn bridge_func(u: &Unit, d: DefId, name: String, shim: relax_backend::rir::Sym, last_panic: relax_backend::rir::Sym) -> Option<Func> {
    let s = u.tcx.fn_sig(&u.prog, d).cloned()?;
    let ps: Vec<TyId> = s.params(&u.tcx.tys).iter().map(|p| u.tcx.normalize_erasing_late_bound_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), *p)).collect();
    let ret = u.tcx.normalize_erasing_late_bound_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), s.ret);
    Some(bridge_func_sig(u, u.prog.def(d).krate, &ps, ret, name, shim, last_panic))
}

/// bridge_func for an explicit signature (a derived method of an opaque type).
pub fn bridge_func_sig(u: &Unit, krate: u32, ps: &[TyId], ret: TyId, name: String, shim: relax_backend::rir::Sym, last_panic: relax_backend::rir::Sym) -> Func {
    let mut f = Func::new(name, 0);
    rt_host_notes(u, ps, RtBoundary::Provided(krate), |name| {
        let sym = u.syms.note(name);
        if !f.aux().notes.contains(&sym) { f.aux_mut().notes.push(sym); }
    });
    let b = f.block();
    let rl = u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, ret);
    let mut rets = Vec::new();
    let mut ret_leaves = Vec::new();
    let ret_addr = f.vreg(Cls::I);
    match ret_parts(u, ret) {
        Some(l) => {
            for lf in l {
                f.push_ret(lf.cls);
                rets.push(f.vreg(lf.cls));
                ret_leaves.push(lf);
            }
            let slot = f.slot(rl.size.max(1), rl.align.max(1));
            push(&mut f, b, Inst::SlotAddr(ret_addr, slot));
        }
        _ => {
            f.params.push(ret_addr.into());
        }
    }
    let mut addrs = Vec::new();
    let mut stores = Vec::new();
    for p in ps {
        let l = u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, *p);
        match &l.leaves {
            Some(leaves) => {
                let slot = f.slot(l.size.max(1), l.align.max(1));
                let a = f.vreg(Cls::I);
                for lf in leaves {
                    let r = f.vreg(lf.cls);
                    f.params.push(r.into());
                    stores.push((a, *lf, r));
                }
                push(&mut f, b, Inst::SlotAddr(a, slot));
                addrs.push(a);
            }
            None => {
                let r = f.vreg(Cls::I);
                f.params.push(r.into());
                addrs.push(r);
            }
        }
    }
    for (a, lf, r) in stores {
        push(&mut f, b, Inst::Store(lf.mem, a, lf.off as i32, r));
    }
    let arr_slot = f.slot((addrs.len().max(1) * 8) as u32, 8);
    let arr = f.vreg(Cls::I);
    push(&mut f, b, Inst::SlotAddr(arr, arr_slot));
    for (i, a) in addrs.iter().enumerate() {
        push(&mut f, b, Inst::Store(Mem::Int(8, false), arr, (i * 8) as i32, *a));
    }
    let usize_ = u.tcx.tys.usize_;
    let status = f.vreg(Cls::I);
    let sig = crate::cabi::c_sig(u, &[usize_, usize_], u.tcx.tys.u32_, None, crate::types::Abi::C);
    let sig = f.ops.new_csig(sig);
    let call = f.ops.call(Callee::CHost(shim, sig), [arr, ret_addr], [status]);
    push(&mut f, b, call);
    let ok = f.block();
    let bad = f.block();
    f.blocks[b as usize].term = Term::Branch(status, bad, ok);
    for (lf, r) in ret_leaves.iter().zip(&rets) {
        push(&mut f, ok, Inst::Load(lf.mem, *r, ret_addr, lf.off as i32));
    }
    f.blocks[ok as usize].term = f.ops.ret(rets);
    // 2: this thread's own panic, which unwound through the op's frames (unwind_walk's native
    // raise) to the shim's catch, goes on from this frame as a pad's Term::Resume does
    let ours = f.vreg(Cls::I);
    let (resume, raise) = (f.block(), f.block());
    push(&mut f, bad, Inst::ICmpI(Cond::Eq, false, ours, status, 2));
    f.blocks[bad as usize].term = Term::Branch(ours, resume, raise);
    f.blocks[resume as usize].term = Term::Resume;
    let bad = raise;
    // the shim's panic text, raised as this thread's panic
    let out_slot = f.slot(16, 8);
    let out = f.vreg(Cls::I);
    let out_len = f.vreg(Cls::I);
    push(&mut f, bad, Inst::SlotAddr(out, out_slot));
    push(&mut f, bad, Inst::IBinI(IOp::Add, relax_backend::rir::I64, out_len, out, 8));
    let lp_sig = crate::cabi::c_sig(u, &[usize_, usize_], u.tcx.tys.unit, None, crate::types::Abi::C);
    let lp_sig = f.ops.new_csig(lp_sig);
    let call1 = f.ops.call(Callee::CHost(last_panic, lp_sig), [out, out_len], []);
    push(&mut f, bad, call1);
    let (mp, ml, z, site) = (f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I), f.vreg(Cls::I));
    push(&mut f, bad, Inst::Load(Mem::Int(8, false), mp, out, 0));
    push(&mut f, bad, Inst::Load(Mem::Int(8, false), ml, out, 8));
    push(&mut f, bad, Inst::Iconst(z, 0));
    let call = f.ops.call(Callee::Host(u.rs.fmt_str), [mp, ml, z], []);
    push(&mut f, bad, call);
    push(&mut f, bad, Inst::Iconst(site, u64::MAX as i64));
    let call2 = f.ops.call(Callee::Host(u.rs.panic_site), [site], []);
    push(&mut f, bad, call2);
    f.blocks[bad as usize].term = Term::Unreachable;
    f
}

/// A function that calls slot `callee` with its own arguments and returns its result: the same
/// signature on both sides (provided_fmt_hash forwards an opaque type's Hash / Debug / Display
/// method to std's helper instance). Parameters and the result follow the leaf ABI
/// bridge_func_sig uses.
pub fn forward_func(u: &Unit, ps: &[TyId], ret: TyId, name: String, callee: u32) -> Func {
    let mut f = Func::new(name, 0);
    let b = f.block();
    let mut args = Vec::new();
    let mut rets = Vec::new();
    match ret_parts(u, ret) {
        Some(l) => {
            for lf in l {
                f.push_ret(lf.cls);
                rets.push(f.vreg(lf.cls));
            }
        }
        _ => {
            let r = f.vreg(Cls::I);
            f.params.push(r.into());
            args.push(r);
        }
    }
    for p in ps {
        let l = u.lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, *p);
        match &l.leaves {
            Some(leaves) => {
                for lf in leaves {
                    let r = f.vreg(lf.cls);
                    f.params.push(r.into());
                    args.push(r);
                }
            }
            None => {
                let r = f.vreg(Cls::I);
                f.params.push(r.into());
                args.push(r);
            }
        }
    }
    let call = f.ops.call(Callee::Fn(callee), args, rets.clone());
    push(&mut f, b, call);
    f.blocks[b as usize].term = f.ops.ret(rets);
    f
}

pub fn glue_func(u: &mut Unit, kind: u32, t: TyId) -> Func {
    // (before the constructors: a plan's kind has bit 31 set, above every GLUE_CTOR + variant)
    if crate::jit::is_drop_plan_glue(kind) {
        return super::drop_plan::plan_func(u, kind);
    }
    type_glue(u, kind, t, None)
}

impl Unit {
    /// The body of a shim or type glue, made from its key alone: any thread can make it under a
    /// front read. None: a key whose body comes from elsewhere, or that only the owner lowers.
    pub(crate) fn made_body(&self, id: u32) -> Option<Result<Func, String>> {
        match *self.fns[id as usize].key() {
            FnKey::Shim(ref shim) => Some(shim_func(self, shim, id)),
            FnKey::Glue(kind, t) if !matches!(kind, crate::jit::GLUE_CLONE | crate::jit::GLUE_UNNAMED) && !crate::jit::is_drop_plan_glue(kind) =>
                Some(Ok(type_glue(self, kind, t, Some(id)))),
            _ => None,
        }
    }
}

/// `glue_func` of a kind that is no drop plan.
fn type_glue(u: &Unit, kind: u32, t: TyId, id: Option<u32>) -> Func {
    if kind >= crate::jit::GLUE_CTOR {
        return ctor_fn(u, kind - crate::jit::GLUE_CTOR, t);
    }
    if kind == crate::jit::GLUE_DROP
        && u.lay.is_unsized(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t)
    {
        // A drop_in_place shim takes the whole pointer, including a dyn
        // vtable or slice length. Use the same unsized drop lowering as the
        // intrinsic; the sized glue below only accepts a data pointer.
        let def = u.tcx.lang_items.get(LangItem::DropGlue).expect("drop glue lang item");
        let body = Body::empty(def, vec![t], u.prog.def(def).file, u.tcx.tys.unit);
        let id = id.unwrap_or_else(|| u.fn_id(FnKey::Glue(kind, t)));
        let mut l = Lcx::new(u, &body, fn_name(u, &FnKey::Glue(kind, t)), id);
        let p = l.f.vreg(Cls::I);
        let metadata = l.f.vreg(Cls::I);
        l.f.set_params([p, metadata]);
        l.drop_unsized(p, metadata, t);
        l.term(Term::Ret0);
        l.finish();
        assert!(l.errors.is_empty(), "unsized drop glue: {:?}", l.errors);
        return l.f;
    }
    let name = fn_name(u, &FnKey::Glue(kind, t));
    let mut f = Func::new(name, 0);
    let entry = f.block();
    let p = f.vreg(Cls::I);
    f.params.push(p.into());
    f.set_param_int(p, u.ptr_bytes() as u8, false);
    let mut cur = entry;
    // a provided crate's opaque type: rustc's drop_in_place, through its drop shim
    let opaque_drop = match u.tcx.tys.kind(t) {
        TyKind::Adt(d, a, _) if a.is_empty() => u.provided_types.get(d).copied(),
        _ => None,
    };
    if kind == crate::jit::GLUE_DROP {
        match opaque_drop {
            Some(0) => {}
            Some(addr) => {
                let d = match u.tcx.tys.kind(t) {
                    TyKind::Adt(d, _, _) => *d,
                    _ => unreachable!(),
                };
                let addr = u.syms.intern(crate::syms::SymKind::Provided(format!("drop:{}", u.prog.def_path(d))), addr);
                let sig = crate::cabi::c_sig(u, &[u.tcx.tys.usize_], u.tcx.tys.unit, None, crate::types::Abi::C);
                let sig = f.ops.new_csig(sig);
                let call = f.ops.call(Callee::CHost(addr, sig), [p], []);
                push(&mut f, cur, call);
            }
            // Like rustc's DropGlue(_, None), even an explicitly requested shim is
            // empty when no cleanup is needed. In particular, do not read an empty enum's tag.
            None if u.needs_drop_glue(t) => drop_glue_body(u, &mut f, &mut cur, p, t),
            None => {}
        }
    }
    f.blocks[cur as usize].term = Term::Ret0;
    f
}

/// `fn(fields..) -> Adt` building variant `vi` (tuple structs: 0) of the fn type's return ADT.
pub(super) fn ctor_fn(u: &Unit, vi: u32, t: TyId) -> Func {
    let name = fn_name(u, &FnKey::Glue(crate::jit::GLUE_CTOR + vi, t));
    let mut f = Func::new(name, 0);
    let b = f.block();
    let (ps, ret) = match u.tcx.tys.kind(t).clone() {
        TyKind::FnPtr(ps, r, _, _) => (u.tcx.tys.list(ps).to_vec(), r),
        _ => (Vec::new(), u.tcx.tys.unit),
    };
    let rl = u.layout_of(ret);
    let parts = ret_parts(u, ret);
    let sret = if parts.is_some() {
        None
    } else {
        let p = f.vreg(Cls::I);
        f.params.push(p.into());
        Some(p)
    };
    let slot = f.slot(rl.size, rl.align);
    let base = f.vreg(Cls::I);
    push(&mut f, b, Inst::SlotAddr(base, slot));
    let is_enum = !rl.variant_fields.is_empty();
    let offs: Vec<u32> = if is_enum { rl.variant_fields.get(vi as usize).cloned().unwrap_or_default() } else { rl.fields.clone() };
    if let TyKind::Adt(d, _, _) = u.tcx.tys.kind(ret).clone() {
        if let Some(adt) = u.tcx.adts.get(&d) {
            if adt.is_enum {
                emit_store_disc(u, &mut f, b, 0, base, 0, &rl, &adt, vi);
            }
        }
    }
    for (i, p) in ps.iter().enumerate() {
        let pl = u.layout_of(*p);
        let off = offs.get(i).copied().unwrap_or(0) as i32;
        match &pl.leaves {
            Some(leaves) => {
                for lf in leaves {
                    let r = f.vreg(lf.cls);
                    f.params.push(r.into());
                    push(&mut f, b, Inst::Store(lf.mem, base, off + lf.off as i32, r));
                }
            }
            None => {
                let r = f.vreg(Cls::I);
                f.params.push(r.into());
                let dst = addr_off(&mut f, b, base, off as u32);
                if pl.size > 0 {
                    push(&mut f, b, Inst::Copy(dst, r, pl.size));
                }
            }
        }
    }
    let mut rets = Vec::new();
    match sret {
        Some(p) => {
            if rl.size > 0 {
                push(&mut f, b, Inst::Copy(p, base, rl.size));
            }
        }
        None => {
            for lf in parts.unwrap_or_default() {
                f.push_ret(lf.cls);
                let r = f.vreg(lf.cls);
                push(&mut f, b, Inst::Load(lf.mem, r, base, lf.off as i32));
                rets.push(r);
            }
        }
    }
    f.blocks[b as usize].term = f.ops.ret(rets);
    f
}

pub(super) fn push(f: &mut Func, b: u32, i: Inst) {
    f.blocks.at_mut(b as usize).push(i, 0);
}

/// A call without results.
pub(super) fn push_call(f: &mut Func, b: u32, callee: Callee, args: &[VReg]) {
    let call = f.ops.call(callee, args, []);
    push(f, b, call);
}

pub(super) fn push_at(f: &mut Func, b: u32, pos: u64, i: Inst) {
    f.blocks.at_mut(b as usize).push(i, pos);
}

/// Variant `vi`'s discriminant value.
pub fn variant_disc(u: &Unit, adt: &crate::tcx::AdtT, vi: u32) -> Option<i64> {
    Some(adt.discriminant_for_variant(&u.tcx, &u.prog, vi)?.signed_value() as i64)
}

/// What a variant test compares the enum's tag, read with `remap` off, with: a Direct tag's own
/// value for variant `vi` (its discriminant, or the tag a live edit kept for it: AdtT::tag_pin),
/// else the discriminant.
pub fn variant_key(u: &Unit, l: &Layout, adt: &crate::tcx::AdtT, vi: u32) -> Option<crate::tcx::Discr> {
    match l.enc {
        crate::layout::TagEnc::Direct => adt.tag_for_variant(&u.tcx, &u.prog, vi),
        _ => adt.discriminant_for_variant(&u.tcx, &u.prog, vi),
    }
}

/// The discriminant from the tag field's value `raw` (loaded with the tag's Mem): Direct tags
/// hold it; a niche encoding maps tag values to variants (rustc_codegen_ssa codegen_get_discr:
/// relative = tag - niche_start, in the niche variants' range when relative <= hi - lo).
/// Uninhabited layouts have no discriminant. `remap` off: a Direct tag's own value (what
/// variant tests compare with `variant_key`); on: the discriminant, which differs from it once
/// a live edit inserted a variant (AdtT::tag_pin).
pub fn emit_decode_tag(u: &Unit, f: &mut Func, b: u32, pos: u64, raw: Vec<VReg>, l: &Layout, adt: &crate::tcx::AdtT, remap: bool) -> Option<Vec<VReg>> {
    emit_decode_tag_regs(u, f, b, pos, SmallVRegs::from_vec(raw), l, adt, remap).map(SmallVRegs::into_vec)
}

pub(super) fn emit_decode_tag_regs(u: &Unit, f: &mut Func, b: u32, pos: u64, raw: SmallVRegs, l: &Layout, adt: &crate::tcx::AdtT, remap: bool) -> Option<SmallVRegs> {
    use crate::layout::TagEnc;
    if l.uninhabited { return None; }
    Some(match l.enc {
        TagEnc::Direct => {
            let tag = match l.tag {
                // rustc_codegen_ssa/src/mir/operand.rs::OperandRef::codegen_get_discr:
                // intcast the tag scalar, not the whole register carrying it.
                Some((_, Mem::Int(bytes, signed))) if bytes < 8 && raw.len() == 1 => {
                    let d = f.vreg(Cls::I);
                    push_at(f, b, pos, Inst::Conv(Conv::IntToInt(IntTy { bits: bytes * 8, signed }), d, raw[0]));
                    SmallVRegs::single(d)
                }
                _ => raw,
            };
            if !remap || adt.tag_pin().is_none() {
                return Some(tag);
            }
            // a live edit kept the running values' tags (M10): each tag is mapped to its variant's
            // discriminant (the last variant's when no other tag matches)
            let n = adt.variants.len() as u32;
            let mut d = f.vreg(Cls::I);
            push_at(f, b, pos, Inst::Iconst(d, variant_disc(u, adt, n.checked_sub(1)?)?));
            for v in (0..n - 1).rev() {
                let c = f.vreg(Cls::I);
                let pinned = adt.tag_for_variant(&u.tcx, &u.prog, v)?;
                let tv = pinned.signed_value() as i64;
                if tv == tv as i32 as i64 {
                    push_at(f, b, pos, Inst::ICmpI(Cond::Eq, false, c, tag[0], tv));
                } else {
                    // the back ends' compare-immediate is a sign-extended imm32
                    let kr = f.vreg(Cls::I);
                    push_at(f, b, pos, Inst::Iconst(kr, tv));
                    push_at(f, b, pos, Inst::ICmp(Cond::Eq, false, c, tag[0], kr));
                }
                let c = if tag.len() == 2 {
                    // Alignment widening can make a pinned repr(Rust) tag 16 bytes too.
                    let kh = f.vreg(Cls::I);
                    let hi = f.vreg(Cls::I);
                    let both = f.vreg(Cls::I);
                    push_at(f, b, pos, Inst::Iconst(kh, (pinned.val >> 64) as i64));
                    push_at(f, b, pos, Inst::ICmp(Cond::Eq, false, hi, tag[1], kh));
                    push_at(f, b, pos, Inst::IBin(IOp::And, U64, both, c, hi));
                    both
                } else { c };
                let k = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Iconst(k, variant_disc(u, adt, v)?));
                let nd = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Sel(nd, c, k, d));
                d = nd;
            }
            SmallVRegs::single(d)
        }
        TagEnc::Single(v) => {
            let d = f.vreg(Cls::I);
            let discr = adt.discriminant_for_variant(&u.tcx, &u.prog, v)?;
            push_at(f, b, pos, Inst::Iconst(d, discr.signed_value() as i64));
            if u.tcx.tys.int_info(discr.ty).0 == 16 {
                let hi = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Iconst(hi, (discr.val >> 64) as i64));
                SmallVRegs::pair(d, hi)
            } else { SmallVRegs::single(d) }
        }
        TagEnc::Niche { untagged, lo, hi, start } => {
            let bytes = match l.tag {
                Some((_, Mem::Int(n, _))) => n as u32,
                _ => 8,
            };
            // one dataless niche variant behind a narrow unsigned tag (Option<char>, Option<NonZeroU32>):
            // `(tag - start) & mask <= 0` is `tag & mask == start & mask`
            if hi == lo && lo != untagged && bytes < 8 && raw.len() == 1 {
                let inr = f.vreg(Cls::I);
                let mask = (1u64 << (bytes * 8)) - 1;
                let k = (start as u64 & mask) as i64;
                // the register may hold a sign-extended or dirty value: only the tag's bytes count
                let m = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::IBinI(IOp::And, U64, m, raw[0], mask as i64));
                if k == k as i32 as i64 {
                    push_at(f, b, pos, Inst::ICmpI(Cond::Eq, false, inr, m, k));
                } else {
                    // the back ends' compare-immediate is a sign-extended imm32
                    let kr = f.vreg(Cls::I);
                    push_at(f, b, pos, Inst::Iconst(kr, k));
                    push_at(f, b, pos, Inst::ICmp(Cond::Eq, false, inr, m, kr));
                }
                let vidx = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Iconst(vidx, lo as i64));
                let by_index = (0..adt.variants.len() as u32).all(|v| variant_disc(u, adt, v) == Some(v as i64));
                let ud = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Iconst(ud, if by_index { untagged as i64 } else { variant_disc(u, adt, untagged)? }));
                if by_index {
                    let d = f.vreg(Cls::I);
                    push_at(f, b, pos, Inst::Sel(d, inr, vidx, ud));
                    return Some(SmallVRegs::single(d));
                }
                let k2 = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Iconst(k2, variant_disc(u, adt, lo)?));
                let d = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Sel(d, inr, k2, ud));
                return Some(SmallVRegs::single(d));
            }
            let ks = f.vreg(Cls::I);
            push_at(f, b, pos, Inst::Iconst(ks, start as u64 as i64));
            let rel = f.vreg(Cls::I);
            push_at(f, b, pos, Inst::IBin(IOp::Sub, U64, rel, raw[0], ks));
            let rel = if bytes < 8 {
                let m = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::IBinI(IOp::And, U64, m, rel, ((1u64 << (bytes * 8)) - 1) as i64));
                m
            } else {
                rel
            };
            let inr = f.vreg(Cls::I);
            push_at(f, b, pos, Inst::ICmpI(Cond::Le, false, inr, rel, (hi - lo) as i64));
            // a 16-byte tag (Option<NonZero<u128>>) has a 128-bit relative value: in the range only
            // when its high word, less the low word's borrow, is 0 too
            let inr = if raw.len() == 2 {
                let borrow = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::ICmp(Cond::Lt, false, borrow, raw[0], ks));
                let ks_hi = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Iconst(ks_hi, (start >> 64) as u64 as i64));
                let rel_hi = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::IBin(IOp::Sub, U64, rel_hi, raw[1], ks_hi));
                let rel_hi2 = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::IBin(IOp::Sub, U64, rel_hi2, rel_hi, borrow));
                let zero_hi = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::ICmpI(Cond::Eq, false, zero_hi, rel_hi2, 0));
                let both = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::IBin(IOp::And, U64, both, inr, zero_hi));
                both
            } else {
                inr
            };
            // one niche variant: in range means exactly that variant
            let vidx = f.vreg(Cls::I);
            if hi == lo {
                push_at(f, b, pos, Inst::Iconst(vidx, lo as i64));
            } else {
                push_at(f, b, pos, Inst::IBinI(IOp::Add, U64, vidx, rel, lo as i64));
            }
            let by_index = (0..adt.variants.len() as u32).all(|v| variant_disc(u, adt, v) == Some(v as i64));
            let ud = f.vreg(Cls::I);
            push_at(f, b, pos, Inst::Iconst(ud, if by_index { untagged as i64 } else { variant_disc(u, adt, untagged)? }));
            if by_index {
                let d = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Sel(d, inr, vidx, ud));
                return Some(SmallVRegs::single(d));
            }
            // general discriminants: the niche variant's, else the untagged one's
            let mut d = ud;
            for v in lo..=hi {
                if v == untagged {
                    continue;
                }
                let c = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::ICmpI(Cond::Eq, false, c, vidx, v as i64));
                let c2 = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::IBin(IOp::And, U64, c2, c, inr));
                let k = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Iconst(k, variant_disc(u, adt, v)?));
                let nd = f.vreg(Cls::I);
                push_at(f, b, pos, Inst::Sel(nd, c2, k, d));
                d = nd;
            }
            SmallVRegs::single(d)
        }
    })
}

/// The discriminant of the enum at `p + off` (layout `l`); `remap`: emit_decode_tag.
pub fn emit_load_disc(u: &Unit, f: &mut Func, b: u32, pos: u64, p: VReg, off: i32, l: &Layout, adt: &crate::tcx::AdtT, remap: bool) -> Option<Vec<VReg>> {
    emit_load_disc_regs(u, f, b, pos, p, off, l, adt, remap).map(SmallVRegs::into_vec)
}

pub(super) fn emit_load_disc_regs(u: &Unit, f: &mut Func, b: u32, pos: u64, p: VReg, off: i32, l: &Layout, adt: &crate::tcx::AdtT, remap: bool) -> Option<SmallVRegs> {
    if l.uninhabited { return None; }
    let mut raw = SmallVRegs::default();
    if let Some((toff, tmem)) = l.tag {
        let r = f.vreg(Cls::I);
        if matches!(tmem, Mem::Int(16, _)) {
            let hi = f.vreg(Cls::I);
            push_at(f, b, pos, Inst::Load(Mem::Int(8, false), r, p, off + toff as i32));
            push_at(f, b, pos, Inst::Load(Mem::Int(8, false), hi, p, off + toff as i32 + 8));
            raw.extend([r, hi]);
        } else {
            push_at(f, b, pos, Inst::Load(tmem, r, p, off + toff as i32));
            raw.push(r);
        }
    }
    emit_decode_tag_regs(u, f, b, pos, raw, l, adt, remap)
}

/// The tag store that marks the enum at `p + off` as variant `vi` (none for the untagged
/// variant of a niche encoding and for single-variant layouts).
pub fn emit_store_disc(u: &Unit, f: &mut Func, b: u32, pos: u64, p: VReg, off: i32, l: &Layout, adt: &crate::tcx::AdtT, vi: u32) {
    use crate::layout::TagEnc;
    let (toff, tmem) = match l.tag {
        Some(t) => t,
        None => return,
    };
    let v = match l.enc {
        TagEnc::Direct => match adt.tag_for_variant(&u.tcx, &u.prog, vi) {
            Some(discr) => discr.val,
            None => return,
        },
        TagEnc::Single(_) => return,
        TagEnc::Niche { untagged, lo, start, .. } => {
            if vi == untagged {
                return;
            }
            start.wrapping_add((vi - lo) as u128)
        }
    };
    let k = f.vreg(Cls::I);
    push_at(f, b, pos, Inst::Iconst(k, v as i64));
    if matches!(tmem, Mem::Int(16, _)) {
        let hi = f.vreg(Cls::I);
        push_at(f, b, pos, Inst::Iconst(hi, (v >> 64) as i64));
        push_at(f, b, pos, Inst::Store(Mem::Int(8, false), p, off + toff as i32, k));
        push_at(f, b, pos, Inst::Store(Mem::Int(8, false), p, off + toff as i32 + 8, hi));
    } else { push_at(f, b, pos, Inst::Store(tmem, p, off + toff as i32, k)); }
}

/// rustc_mir_build thir/cx/expr.rs `mirror_expr_cast`: a cast of a path to a fieldless variant
/// is that variant's discriminant: the explicit discriminant constant before it (None: the enum's
/// first value, 0) plus the variant's offset, in the enum's repr type. No enum value is built and
/// no layout is read, so an enum's own discriminants can cast its earlier variants
/// (`B = f(E::A as u128) as u64`): the layout needs every discriminant, the ones being evaluated
/// among them. `d` is the definition the path resolved to, `ty` the path's type.
pub(crate) fn variant_cast_discr(u: &Unit, d: DefId, ty: TyId) -> Option<(Option<DefId>, u32, TyId)> {
    let def = u.prog.def(d);
    if def.kind != DefKind::Variant {
        return None;
    }
    // a tuple variant's path is its constructor fn, not an enum value
    let &TyKind::Adt(ad, _, _) = u.tcx.tys.kind(ty) else { return None };
    let adt = u.tcx.adts.get(&ad)?;
    if !adt.is_enum {
        return None;
    }
    let (explicit, offset) = adt.discriminant_def_for_variant(def.sub)?;
    Some((explicit, offset, u.tcx.tys.prim(adt.repr_int.unwrap_or(Prim::Isize))))
}

/// The discriminant of a constant's enum value whose tag field reads `raw` (sign-extended
/// per the tag's Mem).
pub fn decode_tag_const(u: &Unit, raw: i128, l: &Layout, adt: &crate::tcx::AdtT) -> Option<i128> {
    use crate::layout::TagEnc;
    if l.uninhabited { return None; }
    Some(match l.enc {
        TagEnc::Direct if adt.tag_pin().is_some() => {
            // the tags a live edit kept: the variant whose tag it is
            let pin = adt.tag_pin()?;
            let bytes = match l.tag {
                Some((_, Mem::Int(n, _))) => n as u32,
                _ => 8,
            };
            let m: u128 = if bytes >= 16 { u128::MAX } else { (1u128 << (bytes * 8)) - 1 };
            let v = (0..adt.variants.len() as u32).find(|&v| pin.tags[v as usize] & m == raw as u128 & m)?;
            adt.discriminant_for_variant(&u.tcx, &u.prog, v)?.signed_value()
        }
        TagEnc::Direct => {
            let ty = adt.repr_int.unwrap_or(Prim::Isize);
            crate::tcx::Discr { val: raw as u128, ty, bytes: u.tcx.tys.int_info(ty).0 }.signed_value()
        }
        TagEnc::Single(v) => adt.discriminant_for_variant(&u.tcx, &u.prog, v)?.signed_value(),
        TagEnc::Niche { untagged, lo, hi, start } => {
            let bytes = match l.tag {
                Some((_, Mem::Int(n, _))) => n as u32,
                _ => 8,
            };
            let m: u128 = if bytes >= 16 { u128::MAX } else { (1u128 << (bytes * 8)) - 1 };
            let rel = (raw as u128).wrapping_sub(start) & m;
            let v = if rel <= (hi - lo) as u128 { lo + rel as u32 } else { untagged };
            adt.discriminant_for_variant(&u.tcx, &u.prog, v)?.signed_value()
        }
    })
}

pub(super) fn addr_off(f: &mut Func, b: u32, base: VReg, off: u32) -> VReg {
    if off == 0 {
        return base;
    }
    let d = f.vreg(Cls::I);
    push(f, b, Inst::IBinI(IOp::Add, U64, d, base, off as i64));
    d
}

/// Moves the `size` bytes at `from` to `slot`: its address. A value inside a packed struct may be
/// misaligned and is dropped in such an aligned temporary (rustc add_moves_for_packed_drops).
fn move_to_slot(f: &mut Func, b: u32, from: VReg, slot: u32, size: u32) -> VReg {
    let tmp = f.vreg(Cls::I);
    push(f, b, Inst::SlotAddr(tmp, slot));
    push(f, b, Inst::Copy(tmp, from, size));
    tmp
}

/// rustc_mir_transform/src/elaborate_drop.rs: drop_ladder. A call that may unwind gets
/// an edge to the remaining drops, then Resume.
pub(super) fn glue_drop_seq(f: &mut Func, cur: &mut u32, items: &[(Callee, VReg, bool)]) {
    for k in 0..items.len() {
        let (c, a, may) = (&items[k].0, items[k].1, items[k].2);
        push_call(f, *cur, *c, &[a]);
        if may && k + 1 < items.len() {
            let pad = f.block();
            for (c2, a2, _) in &items[k + 1..] {
                push_call(f, pad, *c2, &[*a2]);
            }
            f.blocks[pad as usize].term = Term::Resume;
            let next = f.block();
            f.blocks[*cur as usize].term = Term::Invoke(next, pad);
            *cur = next;
        }
    }
}

/// What a closure's drop glue drops of a capture: the value at `off`, while the byte at `flag`
/// (an `FnOnce` closure's) is set, with the glue `drop`. `packed`: it lies in a packed struct, so
/// it may be misaligned and moves to this slot (of this size) first.
struct CaptureDrop { flag: Option<u32>, off: u32, packed: Option<(u32, u32)>, drop: u32, may: bool }

/// glue_drop_seq over the captures of the closure state at `p`.
fn glue_drop_captures(f: &mut Func, cur: &mut u32, p: VReg, items: &[CaptureDrop]) {
    for (k, x) in items.iter().enumerate() {
        let join = x.flag.map(|at| {
            let flag = f.vreg(Cls::I);
            push(f, *cur, Inst::Load(Mem::Int(1, false), flag, p, at as i32));
            let (yes, join) = (f.block(), f.block());
            f.blocks[*cur as usize].term = Term::Branch(flag, yes, join);
            *cur = yes;
            join
        });
        let mut a = addr_off(f, *cur, p, x.off);
        if let Some((slot, size)) = x.packed {
            a = move_to_slot(f, *cur, a, slot, size);
        }
        push_call(f, *cur, Callee::Fn(x.drop), &[a]);
        let rest = &items[k + 1..];
        if x.may && !rest.is_empty() {
            let (next, pad) = (f.block(), f.block());
            f.blocks[*cur as usize].term = Term::Invoke(next, pad);
            let mut end = pad;
            // (a second panic in a cleanup ends the program: its calls get no pads)
            let calm: Vec<_> = rest.iter().map(|x| CaptureDrop { may: false, ..*x }).collect();
            glue_drop_captures(f, &mut end, p, &calm);
            f.blocks[end as usize].term = Term::Resume;
            *cur = next;
        }
        if let Some(join) = join {
            f.blocks[*cur as usize].term = Term::Jump(join);
            *cur = join;
        }
    }
}

/// rustc_mir_transform/src/elaborate_drop.rs: drop_loop_pair. Drops elements `i..n` of the array
/// at `p` with `drop`; `i` moves on before each call, so the unwind path's loop goes on after
/// the element whose destructor panicked.
fn glue_drop_loop(f: &mut Func, cur: &mut u32, p: VReg, i: VReg, n: i64, stride: i64, drop: u32, may: bool) {
    let (head, body, exit) = (f.block(), f.block(), f.block());
    f.blocks[*cur as usize].term = Term::Jump(head);
    let more = f.vreg(Cls::I);
    push(f, head, Inst::ICmpI(Cond::Lt, false, more, i, n));
    f.blocks[head as usize].term = Term::Branch(more, body, exit);
    let off = f.vreg(Cls::I);
    push(f, body, Inst::IBinI(IOp::Mul, U64, off, i, stride));
    let a = f.vreg(Cls::I);
    push(f, body, Inst::IBin(IOp::Add, U64, a, p, off));
    push(f, body, Inst::IBinI(IOp::Add, U64, i, i, 1));
    push_call(f, body, Callee::Fn(drop), &[a]);
    f.blocks[body as usize].term = if may {
        let pad = f.block();
        let mut rest = pad;
        glue_drop_loop(f, &mut rest, p, i, n, stride, drop, false);
        f.blocks[rest as usize].term = Term::Resume;
        Term::Invoke(head, pad)
    } else {
        Term::Jump(head)
    };
    *cur = exit;
}

/// rustc_mir_transform/src/elaborate_drop.rs: open_drop_for_multivariant builds a
/// field ladder for the active variant on both normal and destructor-unwind paths.
pub(super) fn glue_drop_enum(u: &Unit, f: &mut Func, cur: &mut u32, p: VReg, t: TyId, unwind: bool) {
    let TyKind::Adt(d, args, _) = u.tcx.tys.kind(t).clone() else { return; };
    let adt = u.tcx.adts[&d].clone();
    let l = u.layout_of(t);
    // the discriminant: the tag, or the dataful variant's niche
    if l.tag.is_none() && !matches!(l.enc, crate::layout::TagEnc::Single(_)) {
        return;
    }
    let Some(tag) = emit_load_disc_regs(u, f, *cur, 0, p, 0, &l, &adt, false) else { return; };
    let join = f.block();
    for (vi, v) in adt.variants.iter().enumerate() {
        let fields: Vec<_> = (0..v.fields.len()).filter_map(|fi| {
            let ft = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, vi as u32, fi as u32, u.tcx.tys.list(args));
            u.needs_drop_glue(ft).then_some((fi, ft))
        }).collect();
        if fields.is_empty() {
            continue;
        }
        let c = f.vreg(Cls::I);
        let discr = variant_key(u, &l, &adt, vi as u32).expect("existing drop variant").signed_value() as u128;
        push(f, *cur, Inst::ICmpI(Cond::Eq, false, c, tag[0], discr as i64));
        let c = if tag.len() == 2 {
            let hi = f.vreg(Cls::I); let both = f.vreg(Cls::I);
            push(f, *cur, Inst::ICmpI(Cond::Eq, false, hi, tag[1], (discr >> 64) as i64));
            push(f, *cur, Inst::IBin(IOp::And, U64, both, c, hi)); both
        } else { c };
        let mut yes = f.block();
        let no = f.block();
        f.blocks[*cur as usize].term = Term::Branch(c, yes, no);
        let mut items = Vec::new();
        for (fi, ft) in fields {
            let a = addr_off(f, yes, p, l.variant_fields[vi][fi]);
            let id = u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, ft));
            let may = unwind && u.drop_may_unwind(ft);
            items.push((Callee::Fn(id), a, may));
        }
        glue_drop_seq(f, &mut yes, &items);
        f.blocks[yes as usize].term = Term::Jump(join);
        *cur = no;
    }
    f.blocks[*cur as usize].term = Term::Jump(join);
    *cur = join;
}

/// Destructor identity: rustc_middle/src/ty/util.rs:376; call selection: rustc_mir_transform/src/elaborate_drop.rs:973.
pub(super) fn drop_glue_body(u: &Unit, f: &mut Func, cur: &mut u32, p: VReg, t: TyId) {
    let options = &u.prog.session.clone().options;
    let k = u.tcx.tys.kind(t).clone();
    match k {
        TyKind::Shape(_) => {
            let key = super::drop_plan::canonicalize_drop_glue(u, t);
            let id = u.fn_id(key);
            push_call(f, *cur, Callee::Fn(id), &[p]);
        }
        TyKind::Adt(d, args, _) => {
            let unwind = options.unwind;
            // the type's own Drop::drop(&mut self) first
            let mut user_drop: Option<(Callee, bool)> = None;
            if let (Some(dtor), Some(td)) = (u.tcx.adt_destructor(d), u.tcx.lang_items.get(LangItem::Drop)) {
                // Selection supplies the impl's substitutions; identity comes from adt_destructor.
                {
                    let trait_ref = relax_types::next_solver::TraitRef::new(&u.tcx.tys, td, &[relax_types::consts::GenericArg::Type(t)]);
                    let selected = u.tcx.codegen_select_candidate(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), trait_ref.clone()).unwrap_or_else(|error| panic!("established destructor dispatch failed for {trait_ref:?}: {error:?}"));
                    let relax_types::next_solver::select::ImplSource::UserDefined { args, .. } = selected else { panic!("destructor without impl") };
                    let mut iargs = Vec::new();
                    for &arg in u.tcx.tys.list(args) { match arg {
                        relax_types::consts::GenericArg::Type(t) => iargs.push(t),
                        relax_types::consts::GenericArg::Const(c) => iargs.push(u.tcx.tys.intern(TyKind::Const(c))),
                        relax_types::consts::GenericArg::Lifetime(_) => {},
                    } }
                    let id = u.fn_id(FnKey::Inst(dtor.did, iargs));
                    // (a std impl unwinds only through what its type arguments own)
                    let may = unwind && u.drop_may_unwind(t);
                    user_drop = Some((Callee::Fn(id), may));
                }
            }
            let adt = match u.tcx.adts.get(&d) {
                Some(a) => a.clone(),
                None => return,
            };
            if adt.is_union {
                if let Some((c, _)) = user_drop.take() {
                    push_call(f, *cur, c, &[p]);
                }
                return;
            }
            let l = u.layout_of(t);
            if !adt.is_enum {
                let mut items: Vec<(Callee, VReg, bool)> = Vec::new();
                if let Some((c, may)) = user_drop.take() {
                    items.push((c, p, may));
                }
                for fi in 0..adt.variants[0].fields.len() {
                    let ft = u.tcx.field_ty(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, 0, fi as u32, u.tcx.tys.list(args));
                    if u.needs_drop_glue(ft) {
                        let mut a = addr_off(f, *cur, p, l.fields[fi]);
                        if adt.repr_packed != 0 {
                            let fl = u.layout_of(ft);
                            let s = f.slot(fl.size, fl.align);
                            a = move_to_slot(f, *cur, a, s, fl.size);
                        }
                        let id = u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, ft));
                        let may = unwind && u.drop_may_unwind(ft);
                        items.push((Callee::Fn(id), a, may));
                    }
                }
                glue_drop_seq(f, cur, &items);
                return;
            }
            if let Some((c, may)) = user_drop.take() {
                push_call(f, *cur, c, &[p]);
                if may {
                    let next = f.block();
                    let mut pad = f.block();
                    f.blocks[*cur as usize].term = Term::Invoke(next, pad);
                    glue_drop_enum(u, f, &mut pad, p, t, false);
                    f.blocks[pad as usize].term = Term::Resume;
                    *cur = next;
                }
            }
            glue_drop_enum(u, f, cur, p, t, unwind);
        }
        TyKind::Tuple(v) => {
            let unwind = options.unwind;
            let l = u.layout_of(t);
            let mut items = Vec::new();
            for (i, ft) in u.tcx.tys.list(v).iter().enumerate() {
                if u.needs_drop_glue(*ft) {
                    let a = addr_off(f, *cur, p, l.fields[i]);
                    let id = u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, *ft));
                    let may = unwind && u.drop_may_unwind(*ft);
                    items.push((Callee::Fn(id), a, may));
                }
            }
            glue_drop_seq(f, cur, &items);
        }
        // a closure's state: its by-value captures (rustc: a closure is a struct of its upvars);
        // an FnOnce closure's captures only while their drop flag is set
        TyKind::Closure(file, ce, crate::types::ClosureArgs { closure_sig_as_fn_ptr_ty: sig, .. }) => {
            let storage = u.closure_storage(t);
            let once = storage.drop_flags;
            let fields = &storage.fields;
            let l = u.layout_of(t);
            let coro = u.tcx.coroutines.contains(&(file, ce));
            let nf = if coro { fields.len().saturating_sub(1) } else { fields.len() };
            if coro {
                // a coroutine suspended somewhere (state word 3 + k): its poll with a null
                // context runs the drops of that suspension point
                let w = f.vreg(Cls::I);
                let fo = l.fields.get(nf).copied().unwrap_or(0) as i32;
                let tag = Mem::Int(u.layout_of(fields[nf]).size as u8, false);
                f.blocks.at_mut(*cur as usize).push(Inst::Load(tag, w, p, fo), 0);
                let c = f.vreg(Cls::I);
                f.blocks.at_mut(*cur as usize).push(Inst::ICmpI(Cond::Gt, false, c, w, 2), 0);
                let yes = f.block();
                let join = f.block();
                f.blocks[*cur as usize].term = Term::Branch(c, yes, join);
                *cur = yes;
                if let Some(id) = u.closure_fn_id(t) {
                    let out = match u.tcx.tys.kind(sig).clone() {
                        TyKind::FnPtr(_, r, _, _) => r,
                        _ => u.tcx.tys.unit,
                    };
                    let pr = match u.tcx.lang_items.get(LangItem::Poll) {
                        Some(d) => u.tcx.tys.intern(TyKind::Adt(d, u.tcx.tys.mk_list(&[out]), crate::types::RegionArgsId::EMPTY)),
                        None => u.tcx.tys.unit,
                    };
                    let pl = u.layout_of(pr);
                    let z = f.vreg(Cls::I);
                    f.blocks.at_mut(*cur as usize).push(Inst::Iconst(z, 0), 0);
                    let mut args = Vec::new();
                    let mut rets = Vec::new();
                    match ret_parts(u, pr) {
                        Some(lv) => {
                            for lf in lv {
                                rets.push(f.vreg(lf.cls));
                            }
                        }
                        _ => {
                            let sl = f.slot(pl.size, pl.align);
                            let a = f.vreg(Cls::I);
                            f.blocks.at_mut(*cur as usize).push(Inst::SlotAddr(a, sl), 0);
                            args.push(a);
                        }
                    }
                    args.push(p);
                    args.push(z);
                    let call = f.ops.call(Callee::Fn(id), args, rets);
                    f.blocks.at_mut(*cur as usize).push(call, 0);
                }
                f.blocks[*cur as usize].term = Term::Jump(join);
                *cur = join;
            }
            let n = if once { nf / 2 } else { nf };
            let precise = &storage.owned_paths;
            let mut items = Vec::new();
            for i in 0..n {
                let ft = fields[i];
                if !u.needs_drop_glue(ft) {
                    continue;
                }
                // a precise capture owns only the fields it took (the rest stayed with the
                // enclosing body): (offset, type, in a packed struct) of what this state drops
                let parts: Vec<(u32, TyId, bool)> = match precise.get(i).cloned().flatten() {
                    Some(paths) => paths.iter().filter_map(|path| {
                        let mut ty = ft;
                        let mut offset = l.fields[i];
                        let mut packed = false;
                        for &fi in path {
                            offset += *u.layout_of(ty).fields.get(fi as usize)?;
                            ty = match u.tcx.tys.kind(ty) {
                                TyKind::Tuple(args) => *u.tcx.tys.list(*args).get(fi as usize)?,
                                TyKind::Adt(d, args, _) => {
                                    packed |= u.tcx.adts.get(d).is_some_and(|a| a.repr_packed != 0);
                                    u.tcx.field_ty(&u.prog,
                                        crate::tcx::TypingEnv::fully_monomorphized(&u.prog),
                                        *d, 0, fi, u.tcx.tys.list(*args))
                                }
                                _ => return None,
                            };
                        }
                        u.needs_drop_glue(ty).then_some((offset, ty, packed))
                    }).collect(),
                    None => vec![(l.fields[i], ft, false)],
                };
                for (off, ty, packed) in parts {
                    let packed = packed.then(|| {
                        let fl = u.layout_of(ty);
                        (f.slot(fl.size, fl.align), fl.size)
                    });
                    let id = u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, ty));
                    items.push(CaptureDrop { flag: once.then(|| l.fields[n + i]), off, packed, drop: id, may: options.unwind && u.drop_may_unwind(ty) });
                }
            }
            glue_drop_captures(f, cur, p, &items);
        }
        TyKind::Array(e, n) => {
            let n = n.try_to_target_usize(&u.tcx.tys).expect("normalized array length");
            let el = u.layout_of(e);
            let stride = crate::layout::round_up(el.size, el.align);
            let unwind = options.unwind;
            let id = u.fn_id(FnKey::Glue(crate::jit::GLUE_DROP, e));
            let may = unwind && u.drop_may_unwind(e);
            if n > super::drop_plan::ARRAY_MAX {
                let i = f.vreg(Cls::I);
                push(f, *cur, Inst::Iconst(i, 0));
                glue_drop_loop(f, cur, p, i, n as i64, stride as i64, id, may);
                return;
            }
            let mut items = Vec::new();
            for i in 0..n as u32 {
                let a = addr_off(f, *cur, p, i * stride);
                items.push((Callee::Fn(id), a, may));
            }
            glue_drop_seq(f, cur, &items);
        }
        _ => {}
    }
}

/// rustc_middle/src/ty/instance.rs: Display; identities include the method and args.
pub fn shim_name(prog: &crate::program::Program, tcx: &crate::tcx::Tcx, shim: &ShimInstance) -> String {
    let ty = |ty| crate::typeck::ty_to_string(true, prog, tcx, ty);
    let mut name = prog.def_path(shim.kind.def_id());
    name.push('<');
    for (i, &arg) in shim.args.iter().enumerate() {
        if i != 0 { name.push_str(", "); }
        name.push_str(&ty(arg));
    }
    name.push_str("> - ");
    name.push_str(&match shim.kind {
        ShimKind::FnPtr(_, t) => format!("shim({})", ty(t)),
        ShimKind::ClosureOnce { closure, track_caller, .. } => format!("once shim({}, track_caller={track_caller})", prog.def_path(closure)),
        ShimKind::FnPtrAsPtr(_, t) => format!("as_ptr shim({})", ty(t)),
        ShimKind::FnPtrFromPtr(_, t) => format!("from_ptr shim({})", ty(t)),
        ShimKind::Reify(_, reason) => format!("reify shim({reason:?})"),
        ShimKind::VTable(_) => "vtable shim".to_string(),
        ShimKind::Clone(..) | ShimKind::DropGlue(..) => unreachable!("type glue has its own key"),
    });
    name
}

/// ported from N:rustc_mir_transform/src/shim.rs @8d1a764
/// build_call_shim:813-987; build_fn_ptr_{as,from}_ptr_shim:1096-1194.
/// Round 23 maps these bodies onto RIR; closure storage is EXCEPTION(N4).
pub fn shim_func(u: &Unit, shim: &ShimInstance, id: u32) -> Result<Func, String> {
    let def = shim.kind.def_id();
    let signature = u.tcx.fn_item_sig(&u.prog, def).ok_or_else(|| "shim has no signature".to_string())?;
    let norm = |t| u.tcx.normalize_erasing_late_bound_regions(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), u.tcx.tys.subst_erasing_regions(t, &shim.args));
    let mut ps = Vec::new();
    for &p in signature.params(&u.tcx.tys) { ps.push(norm(p)); }
    let ret = norm(signature.ret);
    if matches!(shim.kind, ShimKind::VTable(_)) { ps[0] = u.tcx.tys.intern(TyKind::Ptr(true, ps[0])); }
    let body = Body::empty(def, shim.args.clone(), u.prog.def(def).file, ret);
    let mut l = Lcx::new(u, &body, shim_name(&u.prog, &u.tcx, shim), id);
    // shim.rs:773-785: synthesized calls use the shim definition span.
    let definition = u.prog.def(def);
    l.pos = u.prog.files[definition.file as usize].ast.item(definition.item).lo;
    // A method's own shim (`<dyn T>::m` as a fn pointer, a vtable entry) has the method's C ABI.
    let c_abi = signature.header.abi.is_c_like() && matches!(shim.kind, ShimKind::Reify(..) | ShimKind::VTable(_));
    if c_abi { l.f.aux_mut().cabi = Some(Box::new(crate::cabi::c_sig(u, &ps, ret, None, signature.header.abi))); }
    let c_agg_ret = l.f.aux().cabi.as_ref().map(|cs| cs.ret.is_some());
    l.declare_ret(ret, c_agg_ret);
    let mut vals = Vec::new();
    for (index, &p) in ps.iter().enumerate() {
        let (regs, by_ptr) = if signature.header.abi == crate::types::Abi::RustCall && index + 1 == ps.len() { l.abi_tuple_param(p) } else { l.abi_param_c(p, c_abi) };
        vals.push((if by_ptr { Val::M(regs[0], 0) } else { Val::L(regs) }, p));
    }
    if matches!(shim.kind, ShimKind::ClosureOnce { track_caller: true, .. })
        || matches!(shim.kind, ShimKind::VTable(_)) && signature.track_caller() {
        let p = l.f.vreg(Cls::I); l.f.params.push(p.into()); l.caller_loc = Some(p);
    }
    let result = match shim.kind {
        ShimKind::FnPtrAsPtr(_, ty) | ShimKind::FnPtrFromPtr(_, ty) => {
            assert!(matches!(u.tcx.tys.kind(ty), TyKind::FnPtr(..)));
            // The raw pointer cast and NonNull transmute preserve the pointer bits.
            Val::L(l.to_leaves(vals[0].0.clone(), vals[0].1))
        }
        ShimKind::FnPtr(method, callable) => {
            assert_eq!(vals.len(), 2);
            let once = matches!(u.tcx.lang_items.by_def.get(&u.prog.def(method).parent), Some(LangItem::FnOnce | LangItem::AsyncFnOnce));
            let receiver = if once { vals[0].0.clone() } else {
                let address = l.to_leaves(vals[0].0.clone(), vals[0].1)[0];
                l.read_place(&Place::Mem(address, 0), callable)
            };
            let tuple = vals[1].1;
            let TyKind::Tuple(inputs) = l.kind(tuple) else { panic!("FnPtr shim tuple argument") };
            let address = l.place_addr(&match vals[1].0.clone() { Val::L(r) => Place::Regs(r), Val::M(a, o) => Place::Mem(a, o) }, tuple);
            let mut call_args = Vec::new();
            for i in 0..u.tcx.tys.list(inputs).len() {
                let (place, ty) = l.project(&Place::Mem(address, 0), tuple, 0, i as u32);
                call_args.push((l.read_place(&place, ty), ty));
            }
            let callee = match l.kind(callable) {
                ref sig @ TyKind::FnPtr(..) => {
                    let ptr = l.to_leaves(receiver, callable)[0];
                    l.fn_ptr_callee(ptr, sig, ret, &mut call_args)
                }
                TyKind::FnDef(d, args, _) => {
                    let instance = u.tcx.resolve_instance_raw(&u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, u.tcx.tys.list(args)).map_err(|e| format!("shim callee: {e:?}"))?;
                    let result = l.emit_instance(instance, call_args, ret);
                    l.ret_val(result, ret);
                    l.finish();
                    if crate::jit::verify_lowering() { l.f.verify().map_err(|e| format!("shim RIR: {e}"))?; }
                    return if let Some(error) = l.errors.first() { Err(error.clone()) } else { Ok(l.f) };
                }
                _ => panic!("FnPtr shim callable type"),
            };
            l.emit_call(callee, call_args, ret)
        }
        ShimKind::ClosureOnce { .. } => {
            assert_eq!(vals.len(), 2);
            let ct = vals[0].1;

            let address = l.place_addr(&match vals[0].0.clone() { Val::L(r) => Place::Regs(r), Val::M(a, o) => Place::Mem(a, o) }, ct);
            let tuple = vals[1].1;
            let tuple_address = l.place_addr(&match vals[1].0.clone() { Val::L(r) => Place::Regs(r), Val::M(a, o) => Place::Mem(a, o) }, tuple);
            let TyKind::Tuple(inputs) = l.kind(tuple) else { panic!("ClosureOnce shim tuple argument") };
            let mut call_args = Vec::new();
            call_args.push((Val::L(SmallVRegs::single(address)), u.tcx.tys.usize_));
            for i in 0..u.tcx.tys.list(inputs).len() {
                let (place, ty) = l.project(&Place::Mem(tuple_address, 0), tuple, 0, i as u32);
                call_args.push((l.read_place(&place, ty), ty));
            }
            // shim.rs:947-987: own Self across the call, drop on return and unwind.
            let pad = if u.needs_drop_glue(ct) { Some(l.pad_for(&[DropAct::Temp(address, ct, None)])) } else { None };
            l.pad_fixed = Some(pad);
            let target = u.closure_fn_id(ct).expect("ClosureOnce closure slot");
            let result = l.emit_call(Callee::Fn(target), call_args, ret);
            l.pad_fixed = None;
            l.drop_at(address, ct);
            result
        }
        ShimKind::VTable(d) => {
            let address = l.to_leaves(vals[0].0.clone(), vals[0].1)[0];
            let self_ty = shim.args[0];
            vals[0] = (l.read_place(&Place::Mem(address, 0), self_ty), self_ty);
            let instance = crate::instance::Instance::expect_resolve(&u.tcx, &u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, &shim.args);
            l.emit_instance(instance, vals, ret)
        }
        ShimKind::Reify(d, _) => {
            let instance = crate::instance::Instance::expect_resolve(&u.tcx, &u.prog, crate::tcx::TypingEnv::fully_monomorphized(&u.prog), d, &shim.args);
            l.emit_instance(instance, vals, ret)
        },
        ShimKind::Clone(..) | ShimKind::DropGlue(..) => unreachable!("type glue has its own key"),
    };
    l.ret_val(result, ret);
    l.finish();
    if let Some(error) = l.errors.first() { return Err(error.clone()); }
    if crate::jit::verify_lowering() { l.f.verify().map_err(|e| format!("shim RIR: {e}"))?; }
    Ok(l.f)
}
