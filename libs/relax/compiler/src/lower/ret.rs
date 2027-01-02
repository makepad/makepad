//! How a Rust-ABI function returns its result: in registers when it has at most two integer and
//! two float parts, else through the caller's result slot (sret).

use super::*;
use crate::layout::TagEnc;

fn ret_fits(l: &[Leaf]) -> bool {
    let ints = l.iter().filter(|x| x.cls == Cls::I).count();
    ints <= 2 && l.len() - ints <= 2
}

/// The parts a result of type `t` is returned in, one register each; None: through a result slot.
/// A type that lives in registers returns its leaves. An enum with a payload lives in memory, but
/// one of at most two words returns its tag and payload scalars (rustc's ScalarPair, and such
/// enums nested in each other or in a struct). Both sides of a call ask here, so the answer only
/// depends on the type; `canonical_shape` keeps such an enum out of the code types share.
pub(crate) fn ret_parts(u: &Unit, t: TyId) -> Option<Vec<Leaf>> {
    ret_parts_by(u, &|t| u.layout_of(t), t)
}

/// `ret_parts` with the layouts of `lay`: those of the definitions the Tcx has now, which a live
/// edit tries apart from the running ones.
pub(crate) fn ret_parts_in(u: &Unit, lay: &crate::layout::Layouts, t: TyId) -> Option<Vec<Leaf>> {
    ret_parts_by(u, &|t| lay.of(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t), t)
}

type LayoutOf<'a> = &'a dyn Fn(TyId) -> &'a Layout;

fn ret_parts_by(u: &Unit, layout: LayoutOf<'_>, t: TyId) -> Option<Vec<Leaf>> {
    match &layout(t).leaves {
        Some(l) => ret_fits(l).then(|| l.clone()),
        None => mem_parts_by(u, layout, t),
    }
}

/// The scalars of a type that lives in memory, when they fit the result registers.
pub(super) fn mem_parts(u: &Unit, t: TyId) -> Option<Vec<Leaf>> {
    mem_parts_by(u, &|t| u.layout_of(t), t)
}

fn mem_parts_by(u: &Unit, layout: LayoutOf<'_>, t: TyId) -> Option<Vec<Leaf>> {
    let l = layout(t);
    if l.leaves.is_some() || l.size > 2 * u.ptr_bytes() { return None; }
    let mut parts = Vec::new();
    if let Some((off, mem)) = l.tag {
        add_part(&mut parts, Leaf { off, mem, cls: Cls::I })?;
    }
    match u.tcx.tys.kind(t) {
        TyKind::Tuple(items) => {
            for (&ty, &off) in u.tcx.tys.list(*items).iter().zip(&l.fields) {
                add_parts(u, layout, &mut parts, ty, off)?;
            }
        }
        TyKind::Adt(d, args, _) => {
            let adt = u.tcx.adts.get(d)?;
            if adt.is_union || adt.is_simd() || adt.repr_packed != 0 { return None; }
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            for (vi, variant) in adt.variants.iter().enumerate() {
                if matches!(l.enc, TagEnc::Single(only) if only as usize != vi) { continue; }
                let offsets = if adt.is_enum { l.variant_fields.get(vi)? } else { &l.fields };
                // (a provided crate's opaque type: a size, and no offsets)
                if offsets.len() != variant.fields.len() { return None; }
                for (fi, &off) in (0..variant.fields.len()).zip(offsets) {
                    add_parts(u, layout, &mut parts, u.tcx.field_ty(&u.prog, env, *d, vi as u32, fi as u32, u.tcx.tys.list(*args)), off)?;
                }
            }
        }
        _ => return None,
    }
    (ret_fits(&parts) && (l.size == 0 || !parts.is_empty())).then_some(parts)
}

fn add_parts(u: &Unit, layout: LayoutOf<'_>, parts: &mut Vec<Leaf>, t: TyId, off: u32) -> Option<()> {
    let nested;
    let leaves = match &layout(t).leaves {
        Some(l) => l,
        None => { nested = mem_parts_by(u, layout, t)?; &nested }
    };
    for x in leaves { add_part(parts, Leaf { off: off + x.off, ..*x })?; }
    Some(())
}

/// Adds a scalar of one variant. The same bytes hold another variant's scalar of the same size,
/// as an integer when their classes differ. Scalars that overlap otherwise stay in memory: one
/// load of both would wait for the narrower store.
fn add_part(parts: &mut Vec<Leaf>, x: Leaf) -> Option<()> {
    let size = |m: Mem| match m { Mem::Int(n, _) => n as u32, Mem::F32 => 4, _ => 8 };
    let n = size(x.mem);
    if n > 8 { return None; } // a 16-byte tag
    for p in parts.iter_mut() {
        let m = size(p.mem);
        if p.off + m <= x.off || x.off + n <= p.off { continue; }
        if (p.off, m) != (x.off, n) { return None; }
        if p.cls != x.cls { *p = Leaf { off: p.off, mem: Mem::Int(n as u8, false), cls: Cls::I }; }
        return Some(());
    }
    parts.push(x);
    Some(())
}

impl Lcx<'_> {
    /// Declares the body's result of type `t`: its return registers, or the result address as the
    /// next parameter. `c_agg`: a C signature's own answer (whether it returns through memory).
    pub(super) fn declare_ret(&mut self, t: TyId, c_agg: Option<bool>) {
        if c_agg != Some(true) {
            let layout = self.layout(t);
            if let Some(parts) = self.ret_parts(t, layout, c_agg) {
                for x in parts.iter() { self.f.push_ret(x.cls); }
                return;
            }
        }
        let p = self.f.vreg(Cls::I);
        self.f.params.push(p.into());
        self.f.set_param_int(p, self.u.ptr_bytes() as u8, false);
        self.sret = Some(p);
        self.f.set_sret(Some(p));
    }

    /// `ret_parts` of a type this body returns or calls for.
    pub(super) fn ret_parts<'a>(&self, t: TyId, layout: &'a Layout, c_agg: Option<bool>) -> Option<std::borrow::Cow<'a, [Leaf]>> {
        use std::borrow::Cow;
        match (c_agg, layout.leaves.as_deref()) {
            (Some(true), _) => None,
            (Some(false), leaves) => leaves.map(Cow::Borrowed),
            (None, Some(l)) => ret_fits(l).then_some(Cow::Borrowed(l)),
            (None, None) if layout.size <= 2 * self.pb() => mem_parts(self.u, t).map(Cow::Owned),
            (None, None) => None,
        }
    }

    /// The registers `v: t` is returned in.
    pub(super) fn ret_vregs(&mut self, v: Val, t: TyId) -> SmallVRegs {
        let layout = self.layout(t);
        if layout.leaves.is_some() { return self.to_leaves_with_layout(v, t, layout); }
        let mut regs = SmallVRegs::default();
        // (no address: the value of unreachable code or of an earlier error)
        let Val::M(base, off) = v else {
            for x in self.ret_parts(t, layout, None).as_deref().unwrap_or_default() {
                let d = self.f.vreg(x.cls);
                self.emit(if x.cls == Cls::I { Inst::Iconst(d, 0) } else { Inst::Fconst(d, 0, x.cls == Cls::F64) });
                regs.push(d);
            }
            return regs;
        };
        for x in self.ret_parts(t, layout, None).as_deref().unwrap_or_default() {
            let d = self.f.vreg(x.cls);
            let load = Inst::Load(x.mem, d, base, off + x.off as i32);
            // An inlined copy has no result registers: its callers price the body without them.
            self.f.aux_mut().guard_size.add(relax_codegen::opt::priced_out([&load], 0, 0));
            self.emit(load);
            regs.push(d);
        }
        regs
    }

    /// Stores a call's result registers at `base`.
    pub(super) fn store_rets(&mut self, base: VReg, parts: &[Leaf], rets: &[VReg]) {
        for (x, &r) in parts.iter().zip(rets) {
            self.emit(Inst::Store(x.mem, base, x.off as i32, r));
        }
    }
}
