//! Layout-canonical slot keys: instances whose code depends only on a type's size and alignment
//! share one slot. Drop glue of a type that needs no drop is `()`'s; drop glue of a plain struct
//! or tuple whose one droppable field sits at offset 0 is that field's; `Box<T>::drop` and
//! `Vec<T>::drop` of a `T` that needs no drop, and `Layout::new::<T>()`, are those of a built-in
//! type with `T`'s size and alignment. `Unit::fn_id` rewrites a key here before it looks the
//! slot up, so every caller of the same shape reaches the same code. A sealed desktop build
//! can also share core pointer operations that cannot observe the pointee's value.
//!
//! A key is rewritten only when the answer cannot change under it: never for a type a live
//! session can edit, a provided crate's type, an open or erroneous type, or a coroutine.

use crate::jit::{FnKey, Unit, GLUE_DROP};
use crate::lang_items::LangItem;
use crate::program::{DefId, DefKind, Prim};
use crate::tcx::Tcx;
use crate::types::{TyId, TyKind, TypeFlags};

/// Whether keys are folded (RELAX_NO_MONO_FOLD turns it off, for a comparison run).
pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("RELAX_NO_MONO_FOLD").is_none())
}

/// The built-in type with exactly this size and alignment, for an alignment of 1, 2, 4, 8 or 16
/// and a size that is a multiple of it; None for any other pair (the caller keeps its key).
/// A zero size folds only at alignment 1: `align_of` of the instance stays the type's own.
/// The answer depends on the pair alone, so a key made from it is the same in every session.
pub(crate) fn canonical_pod_ty(tcx: &Tcx, size: u32, align: u32) -> Option<TyId> {
    if size == 0 {
        return (align == 1).then_some(tcx.tys.unit);
    }
    let elem = match align {
        1 => tcx.tys.u8_,
        2 if size % 2 == 0 => tcx.tys.prim(Prim::U16),
        4 if size % 4 == 0 => tcx.tys.u32_,
        8 if size % 8 == 0 => tcx.tys.u64_,
        16 if size % 16 == 0 => tcx.tys.prim(Prim::U128),
        _ => return None,
    };
    let count = (size / align) as u64;
    if count == 1 { Some(elem) } else { Some(tcx.tys.mk_array(elem, tcx.tys.const_usize(count))) }
}

/// Whether a key naming `t` may be folded: `t` is closed and free of errors, holds no coroutine
/// and no provided crate's type, and (in a live session) nothing in it is defined in a source
/// file the session watches. An edit to a watched type (its fields, a new `Drop` impl) then
/// never meets a slot that was folded from the type's earlier shape.
pub(crate) fn is_fold_safe_ty(u: &Unit, t: TyId) -> bool {
    if u.tcx.tys.flags(t).intersects(TypeFlags::HAS_TY_PARAM | TypeFlags::HAS_INFER | TypeFlags::HAS_ERROR) {
        return false;
    }
    // (a live session is one whose options say so, or one a reload driver marked live)
    let live = u.prog.session.options.live
        || crate::layout::LIVE_SESSION.load(std::sync::atomic::Ordering::Relaxed);
    fold_safe_walk(u, t, live)
}

fn fold_safe_walk(u: &Unit, t: TyId, live: bool) -> bool {
    let tys = &u.tcx.tys;
    let watched_file = |file: u32| live && crate::reload::own_source_file(&u.prog, file);
    let watched = |d: DefId| watched_file(u.prog.def(d).file);
    let all = |v: &[TyId]| v.iter().all(|x| fold_safe_walk(u, *x, live));
    match tys.kind(t) {
        TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::Const(_) => true,
        TyKind::Tuple(v) => all(tys.list(*v)),
        TyKind::Array(e, _) | TyKind::Slice(e) | TyKind::Ref(_, e, _) | TyKind::Ptr(_, e) => fold_safe_walk(u, *e, live),
        TyKind::Adt(d, v, _) => !u.provided_types.contains_key(d) && !watched(*d) && all(tys.list(*v)),
        TyKind::Foreign(d) => !watched(*d),
        TyKind::FnPtr(ps, r, _, _) => all(tys.list(*ps)) && fold_safe_walk(u, *r, live),
        TyKind::FnDef(d, v, _) => !watched(*d) && all(tys.list(*v)),
        TyKind::Closure(file, _, args) => {
            !u.tcx.is_coroutine(t) && !watched_file(*file) && fold_safe_walk(u, args.parent_args, live) && fold_safe_walk(u, args.tupled_upvars_ty, live)
        }
        TyKind::Dyn(d, v, bs, ..) => !watched(*d) && all(tys.list(*v)) && tys.list(*bs).iter().all(|b| fold_safe_walk(u, b.1, live)),
        // an alias, a parameter, an inference variable, an error, a bound or placeholder type
        _ => false,
    }
}

fn is_unsized(u: &Unit, t: TyId) -> bool {
    u.lay.is_unsized(&crate::layout::LayoutCx::new(&u.prog), &u.tcx, t)
}

/// How many wrappers one drop-glue key is unwrapped through.
const UNWRAP_MAX: usize = 16;

/// The type whose drop glue is `ty`'s: `()` when `ty` needs no drop, the one droppable field of
/// a plain wrapper at offset 0 (followed inwards), else `ty`. Unsized types keep their own glue:
/// it takes the pointer's metadata too.
fn drop_glue_ty(u: &Unit, ty: TyId) -> TyId {
    let mut t = ty;
    for _ in 0..UNWRAP_MAX {
        if !is_fold_safe_ty(u, t) || is_unsized(u, t) {
            return t;
        }
        if !u.needs_drop_glue(t) {
            return u.tcx.tys.unit;
        }
        match wrapped_drop_field(u, t) {
            Some(ft) => t = ft,
            None => return t,
        }
    }
    // (deeper than the bound: its own key, so that folding a folded key changes nothing)
    ty
}

/// `t` is a sized, non-packed struct without a `Drop` impl of its own (no enum, union, Box or
/// ManuallyDrop), or a tuple, with exactly one field that needs drop, at offset 0: that field's
/// type. Dropping a `t` is then dropping that field at the same address.
fn wrapped_drop_field(u: &Unit, t: TyId) -> Option<TyId> {
    let tys = &u.tcx.tys;
    let fields: Vec<TyId> = match tys.kind(t) {
        TyKind::Adt(d, args, _) => {
            let adt = u.tcx.adts.get(d)?;
            if adt.is_enum || adt.is_union || adt.repr_packed != 0 || adt.is_manually_drop() || adt.is_box() || adt.variants.len() != 1 || u.tcx.adt_destructor(*d).is_some() {
                return None;
            }
            let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
            (0..adt.variants[0].fields.len()).map(|fi| u.tcx.field_ty(&u.prog, env, *d, 0, fi as u32, tys.list(*args))).collect()
        }
        TyKind::Tuple(v) => tys.list(*v).to_vec(),
        _ => return None,
    };
    let mut one = None;
    for (fi, ft) in fields.iter().enumerate() {
        if u.needs_drop_glue(*ft) {
            if one.is_some() {
                return None;
            }
            one = Some((fi, *ft));
        }
    }
    let (fi, ft) = one?;
    if u.layout_of(t).fields.get(fi) != Some(&0) {
        return None;
    }
    let ft = tys.erase_regions(ft);
    (!is_unsized(u, ft)).then_some(ft)
}

/// The built-in type with `t`'s size (as `size_of` gives it) and alignment, when a key naming
/// `t` may be folded and `t` is sized and has a layout that fits.
fn pod_of(u: &Unit, t: TyId) -> Option<TyId> {
    if !is_fold_safe_ty(u, t) { return None; }
    layout_pod(u, t)
}

fn layout_pod(u: &Unit, t: TyId) -> Option<TyId> {
    if is_unsized(u, t) || u.size_overflows(t) || u.is_too_big(t) {
        return None;
    }
    let l = u.layout_of(t);
    if l.align == 0 || l.size > u32::MAX - (l.align - 1) {
        return None;
    }
    canonical_pod_ty(&u.tcx, crate::layout::round_up(l.size, l.align), l.align)
}

/// A direct call can also specialize for a watched type named by the
/// caller's own key. Both the caller and its inline copies then depend on
/// that type's revision. Never use this for a slot lookup or reification.
pub(super) fn covered_by_caller(u: &Unit, owner: &[TyId], t: TyId) -> bool {
    if owner.contains(&t) { super::shape::shape_safe_ty(u, t) } else { is_fold_safe_ty(u, t) }
}

/// An opaque pointee: the operation can address it but cannot inspect its
/// representation. Keep the ABI's shared and mutable reference attributes.
fn opaque_pointee(u: &Unit, t: TyId) -> Option<TyId> {
    let pod = pod_of(u, t)?;
    if pod == t || u.needs_drop_glue(t) { return None; }
    let layout = u.layout_of(t);
    if layout.uninhabited || layout.size != u.layout_of(pod).size || !u.is_unpin(t) {
        return None;
    }
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    u.tcx.is_freeze(&u.prog, env, t).then_some(pod)
}

/// When the value itself crosses the ABI, keep the pointer constructor,
/// mutability and niche. In particular a reference never becomes a word.
fn pointer_value(u: &Unit, t: TyId) -> Option<TyId> {
    let tys = &u.tcx.tys;
    let folded = match *tys.kind(t) {
        TyKind::Ref(m, p, r) => TyKind::Ref(m, opaque_pointee(u, p)?, r),
        TyKind::Ptr(m, p) => TyKind::Ptr(m, opaque_pointee(u, p)?),
        TyKind::Adt(d, args, r) if u.tcx.lang_items.get(LangItem::NonNull) == Some(d) => {
            if !is_fold_safe_ty(u, t) { return None; }
            let &[p] = tys.list(args) else { return None };
            TyKind::Adt(d, tys.mk_list(&[opaque_pointee(u, p)?]), r)
        }
        _ => return None,
    };
    let folded = tys.intern(folded);
    (u.layout_of(t) == u.layout_of(folded)).then_some(folded)
}

/// Desktop direct calls into Relax core. Keep the actual inherent method
/// (including caller tracking and reachability attributes) and allocator.
pub(super) fn buffer_args(u: &Unit, owner: &[TyId], receiver: &TyKind, name: &str, args: &[TyId]) -> Option<Vec<TyId>> {
    if !enabled() { return None; }
    let lang = |item| u.tcx.lang_items.get(item);
    let global = |a| crate::provided::is_global_alloc(&u.tcx, a);
    let buffer = |t| if covered_by_caller(u, owner, t) { layout_pod(u, t) } else { None };
    let pod = match (receiver, name, args) {
        // These buffer operations never touch an element, even on failure.
        (TyKind::Adt(d, ..), "reserve" | "reserve_exact" | "try_reserve" | "try_reserve_exact" | "reserve_after"
            | "grow_one" | "grow_to" | "try_grow_to" | "do_reserve_and_handle" | "raw_parts_mut" | "capacity"
            | "shrink_to" | "shrink_to_fit", [t, alloc])
            if global(*alloc) && u.core_path(&["vec", "Vec"]) == Some(*d) => buffer(*t)?,
        (TyKind::Adt(d, ..), "current_layout" | "new", [t]) if u.core_path(&["vec", "Vec"]) == Some(*d) => buffer(*t)?,
        (TyKind::Slice(_), "iter" | "iter_mut", [t]) => buffer(*t)?,
        (TyKind::Adt(d, ..), "new" | "len_left", [t]) if u.core_path(&["slice", "Iter"]) == Some(*d)
            || u.core_path(&["slice", "IterMut"]) == Some(*d) => buffer(*t)?,
        (TyKind::Adt(d, ..), "array" | "for_value" | "for_value_raw", [t])
            if lang(LangItem::AllocLayout) == Some(*d) => opaque_pointee(u, *t)?,
        (TyKind::Adt(d, ..), "with_capacity" | "layout_for" | "from_raw_parts" | "into_raw_parts" | "from_parts" | "into_parts", [t])
            if u.core_path(&["vec", "Vec"]) == Some(*d) => opaque_pointee(u, *t)?,
        (TyKind::Adt(d, ..), "len" | "is_empty" | "as_ptr" | "as_mut_ptr" | "as_slice" | "as_mut_slice" | "set_len"
            | "new_in" | "with_capacity_in" | "spare_capacity_mut", [t, alloc])
            if global(*alloc) && u.core_path(&["vec", "Vec"]) == Some(*d) => opaque_pointee(u, *t)?,
        (TyKind::Slice(e), "is_empty" | "first" | "first_mut" | "last" | "last_mut" | "split_at" | "split_at_mut"
            | "split_at_unchecked" | "split_at_mut_unchecked" | "chunks" | "chunks_mut" | "chunks_exact" | "chunks_exact_mut" | "windows", [t])
            if matches!(u.tcx.tys.kind(*e), TyKind::Param(0)) => opaque_pointee(u, *t)?,
        (TyKind::Slice(e), "get" | "get_mut" | "get_unchecked" | "get_unchecked_mut", [t, index])
            if *index == u.tcx.tys.usize_ && matches!(u.tcx.tys.kind(*e), TyKind::Param(0)) => opaque_pointee(u, *t)?,
        (TyKind::Ptr(_, e), "is_null" | "is_aligned" | "align_offset" | "offset_from" | "offset_from_unsigned"
            | "wrapping_add" | "wrapping_sub" | "wrapping_offset" | "as_ref" | "as_mut" | "as_ref_unchecked" | "as_mut_unchecked", [t])
            if matches!(u.tcx.tys.kind(*e), TyKind::Param(0)) => opaque_pointee(u, *t)?,
        (TyKind::Adt(d, ..), "new" | "from_ref" | "from_mut" | "as_ref" | "as_mut" | "is_aligned" | "align_offset"
            | "offset_from" | "offset_from_unsigned", [t]) if lang(LangItem::NonNull) == Some(*d) => opaque_pointee(u, *t)?,
        (TyKind::Adt(d, ..), "as_ptr" | "as_mut_ptr" | "assume_init_ref" | "assume_init_mut", [t])
            if lang(LangItem::MaybeUninit) == Some(*d) => opaque_pointee(u, *t)?,
        (TyKind::Adt(d, ..), "new_uninit" | "new_zeroed" | "from_raw" | "into_raw" | "from_non_null" | "into_non_null", [t])
            if lang(LangItem::OwnedBox) == Some(*d) => opaque_pointee(u, *t)?,
        (TyKind::Adt(d, ..), "as_ptr" | "as_mut_ptr" | "new_uninit_in", [t, alloc])
            if global(*alloc) && lang(LangItem::OwnedBox) == Some(*d) => opaque_pointee(u, *t)?,
        (TyKind::Adt(d, ..), "as_ptr" | "ptr_eq" | "strong_count" | "weak_count" | "is_unique" | "downgrade" | "new_uninit" | "drop_slow", [t])
            if u.core_path(&["sync", "Arc"]) == Some(*d) || u.core_path(&["rc", "Rc"]) == Some(*d) => opaque_pointee(u, *t)?,
        // Only move pointers. Result's error type (including Debug and Drop)
        // stays nominal, even when the success and error have the same layout.
        (TyKind::Adt(d, ..), "unwrap" | "expect" | "unwrap_unchecked" | "unwrap_or" | "is_some" | "is_none" | "take", [t])
            if lang(LangItem::Option) == Some(*d) => pointer_value(u, *t)?,
        (TyKind::Adt(d, ..), "unwrap" | "expect" | "unwrap_unchecked" | "is_ok" | "is_err", [t, err])
            if u.core_path(&["result", "Result"]) == Some(*d) => {
                let ptr = pointer_value(u, *t)?;
                if !is_fold_safe_ty(u, *err) { return None; }
                ptr
            }
        (TyKind::Adt(d, ..), "take", [t]) if lang(LangItem::ManuallyDrop) == Some(*d) => pointer_value(u, *t)?,
        (TyKind::Adt(d, ..), "push" | "pop", [t, alloc])
            if global(*alloc) && u.core_path(&["vec", "Vec"]) == Some(*d) => pointer_value(u, *t)?,
        _ => return None,
    };
    if pod == args[0] { return None; }
    let mut folded = args.to_vec();
    folded[0] = pod;
    Some(folded)
}

/// Only these destructors can share a key by the layout of their element type.
pub(super) fn may_fold_destructor(u: &Unit, def: DefId) -> bool {
    let dtor_of = |adt: Option<DefId>| adt.and_then(|a| u.tcx.adt_destructor(a)).map(|x| x.did);
    u.prog.def(def).krate == u.core_crate && (dtor_of(u.tcx.lang_items.get(LangItem::OwnedBox)) == Some(def)
        || dtor_of(u.core_path(&["vec", "Vec"])) == Some(def))
}

/// Keep the resolved impl and its allocator. The reference-counting impls
/// below clone only the handle. Iteration over a slice returns references,
/// unlike the owning iterator's `next` which reads T by value.
fn core_pointer_impl(u: &Unit, def: DefId, args: &[TyId]) -> bool {
    let parent = u.prog.def(def).parent;
    if u.prog.def(parent).kind != DefKind::Impl { return false; }
    let Some(row) = u.tcx.impl_row(&u.prog, parent) else { return false };
    let Some(tr) = row.trait_def() else { return false };
    let tys = &u.tcx.tys;
    let param = |t| matches!(tys.kind(t), TyKind::Param(0));
    let is = |item| u.tcx.lang_items.get(item) == Some(tr);
    let into_iter = u.tcx.lang_items.get(LangItem::IntoIterIntoIter)
        .is_some_and(|method| u.prog.trait_item_def_id.get(&def.skeleton()) == Some(&method));
    let receiver = match tys.kind(row.self_ty) {
        TyKind::Ref(_, t, _) if into_iter => tys.kind(*t),
        kind => kind,
    };
    match (receiver, args) {
        (TyKind::Ptr(_, e), [_]) => is(LangItem::PartialEq) && param(*e),
        (TyKind::Slice(e), [_]) => into_iter && param(*e),
        (TyKind::Adt(ad, v, _), [_]) if matches!(tys.list(*v), &[e] if param(e)) => {
            if is(LangItem::Iterator) {
                u.core_path(&["slice", "Iter"]) == Some(*ad) || u.core_path(&["slice", "IterMut"]) == Some(*ad)
            } else if is(LangItem::Clone) || is(LangItem::Deref) {
                u.core_path(&["sync", "Arc"]) == Some(*ad) || u.core_path(&["rc", "Rc"]) == Some(*ad)
            } else { false }
        }
        (TyKind::Adt(ad, v, _), [_, alloc]) if matches!(tys.list(*v), &[e, _] if param(e))
            && crate::provided::is_global_alloc(&u.tcx, *alloc) => {
            let deref = is(LangItem::Deref) || is(LangItem::DerefMut);
            (deref && u.tcx.lang_items.get(LangItem::OwnedBox) == Some(*ad))
                || ((deref || into_iter) && u.core_path(&["vec", "Vec"]) == Some(*ad))
        }
        _ => false,
    }
}

/// Fold selected core slots. Direct inherent calls have the additional
/// caller dependency information in `buffer_args` above.
pub(super) fn fold_inst_args(u: &Unit, def: DefId, args: &[TyId]) -> Option<Vec<TyId>> {
    let d = u.prog.def(def);
    if d.krate != u.core_crate || args.is_empty() { return None; }
    let name = u.prog.name(def);
    if u.cache_target_only && u.session.options.check_target == crate::options::CheckTarget::Host
        && u.prog.prelude_crate == Some(u.core_crate) {
        let pointer_only = match (d.kind, name, args) {
            (DefKind::Fn, "from_raw_parts" | "from_raw_parts_mut" | "from_ref" | "from_mut", [_])
                if u.core_path(&["slice", name]) == Some(def) => true,
            (DefKind::Fn, "slice_from_raw_parts" | "slice_from_raw_parts_mut" | "copy" | "copy_nonoverlapping" | "write_bytes"
                | "null" | "null_mut" | "from_ref" | "from_mut", [_]) => u.core_path(&["ptr", name]) == Some(def),
            (DefKind::Fn, "header_of" | "free_block_of" | "is_dangling", [_]) => u.core_path(&["rc", name]) == Some(def),
            (DefKind::AssocFn, "next" | "size_hint" | "nth" | "count" | "eq" | "deref" | "deref_mut" | "clone" | "into_iter", _) =>
                core_pointer_impl(u, def, args),
            _ => false,
        };
        if pointer_only {
            let t = opaque_pointee(u, args[0])?;
            let mut folded = args.to_vec();
            folded[0] = t;
            return Some(folded);
        }
    }
    if d.kind != DefKind::AssocFn { return None; }
    match (name, args) {
        ("drop", &[t, alloc]) => {
            if !may_fold_destructor(u, def) {
                return None;
            }
            if !crate::provided::is_global_alloc(&u.tcx, alloc) || u.needs_drop_glue(t) {
                return None;
            }
            Some(vec![pod_of(u, t)?, alloc])
        }
        ("new", &[t]) => {
            if u.prog.def(d.parent).kind != DefKind::Impl || u.tcx.impl_trait(&u.prog, d.parent).is_some() {
                return None;
            }
            let self_ty = u.tcx.impl_self(&u.prog, d.parent)?;
            let layout = u.tcx.lang_items.get(LangItem::AllocLayout)?;
            if !matches!(u.tcx.tys.kind(self_ty), TyKind::Adt(ad, ..) if *ad == layout) {
                return None;
            }
            Some(vec![pod_of(u, t)?])
        }
        _ => None,
    }
}

/// `key` as its slot is keyed (see the module comment). Folding a folded key gives it back.
pub(crate) fn canonicalize_fn_key(u: &Unit, key: FnKey) -> FnKey {
    match key {
        // a canonical drop plan when the type has one (drop_plan.rs), else the wrapper unwrap
        FnKey::Glue(GLUE_DROP, ty) if super::drop_plan::enabled() => super::drop_plan::canonicalize_drop_glue(u, ty),
        FnKey::Glue(GLUE_DROP, ty) => FnKey::Glue(GLUE_DROP, drop_glue_ty(u, ty)),
        FnKey::Inst(def, args) => match fold_inst_args(u, def, &args) {
            Some(folded) => FnKey::Inst(def, folded),
            None => FnKey::Inst(def, args),
        },
        key => key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SRC: &str = r#"
use std::sync::atomic::{AtomicUsize, Ordering};
use std::alloc::Layout;
pub static DROPS: AtomicUsize = AtomicUsize::new(0);
pub struct PodA { pub a: u64, pub b: u64 }
pub struct PodB { pub a: [u32; 2], pub b: f64 }
pub struct LowerAlign(pub [u32; 4]);
pub struct Interior(pub std::cell::UnsafeCell<u64>);
pub struct Pinned(pub u64, pub std::marker::PhantomPinned);
#[repr(align(8))] pub struct Aligned;
pub struct HasDrop { pub a: u64, pub b: u64 }
impl Drop for HasDrop { fn drop(&mut self) { DROPS.fetch_add(1, Ordering::SeqCst); } }
pub struct Wrap(pub String);
pub struct LiveWrap(pub String);
pub struct Two(pub String, pub String);
#[repr(C)] pub struct Late(pub u64, pub String);
#[repr(packed)] pub struct Packed(pub String);
pub union Un { pub a: u64, pub b: f64 }
fn marker() -> usize { 3 }
pub fn measured<T>() -> usize {
    if std::mem::needs_drop::<T>() { marker() } else { std::mem::size_of::<T>() }
}
pub fn watched() -> usize { std::mem::size_of::<PodA>() }
pub fn grow<T>(v: &mut Vec<T>, n: usize) { v.reserve(n); }
pub fn grow_local(v: &mut Vec<PodA>, n: usize) { v.reserve(n); }
pub fn buffer<T>(n: usize) -> Vec<T> { Vec::with_capacity(n) }
pub fn view<T>(v: &Vec<T>) -> &[T] { v.as_slice() }
pub unsafe fn raw_view<'a, T>(p: *const T, n: usize) -> &'a [T] { std::slice::from_raw_parts(p, n) }
pub fn advance<'a, T>(v: &mut std::slice::Iter<'a, T>) -> Option<&'a T> { v.next() }
pub fn raw_eq<T>(x: *const T, y: *const T) -> bool { std::cmp::PartialEq::eq(&x, &y) }
pub fn deref<T>(v: &Vec<T>) -> &[T] { std::ops::Deref::deref(v) }
pub fn borrow_iter<T>(v: &Vec<T>) -> std::slice::Iter<'_, T> { v.into_iter() }
pub fn share<T>(v: &std::sync::Arc<T>) -> std::sync::Arc<T> { std::sync::Arc::clone(v) }
pub fn count<T>(v: &std::rc::Rc<T>) -> usize { std::rc::Rc::strong_count(v) }
pub fn heap<T>(v: Box<T>) -> *mut T { Box::into_raw(v) }
pub fn slot<T>(v: &std::mem::MaybeUninit<T>) -> *const T { v.as_ptr() }
pub fn nonnull<T>(v: *mut T) -> Option<std::ptr::NonNull<T>> { std::ptr::NonNull::new(v) }
pub fn get<T>(v: &[T], i: usize) -> Option<&T> { v.get(i) }
pub fn last<T>(v: &[T]) -> Option<&T> { v.last() }
pub fn unwrap<T>(v: Option<T>) -> T { v.unwrap() }
pub fn expect<T, E: std::fmt::Debug>(v: Result<T, E>) -> T { v.expect("value") }
pub fn pointers(out: &mut [u64; 4]) {
    let mut a = buffer::<PodA>(2);
    a.push(PodA { a: 10, b: 20 });
    a.push(PodA { a: 30, b: 40 });
    let b = vec![PodB { a: [5, 6], b: 7.0 }];
    let first = unwrap(advance(&mut view(&a).iter()));
    let other = expect::<_, u8>(Ok(unwrap(last(deref(&b)))));
    out[0] = first.a + other.a[1] as u64;
    // SAFETY: the Vec is alive and unchanged through the read.
    out[1] = unwrap(last(unsafe { raw_view(a.as_ptr(), a.len()) })).b;
    let mut refs = vec![first];
    refs.push(&a[1]);
    out[2] = unwrap(refs.pop()).a;
    out[3] = raw_eq(first, a.as_ptr()) as u64 + raw_eq(other, b.as_ptr()) as u64;
}
pub fn go(out: &mut [usize; 4]) {
    {
        let _va: Vec<PodA> = vec![PodA { a: 1, b: 2 }, PodA { a: 3, b: 4 }];
        let _vb: Vec<PodB> = vec![PodB { a: [1, 2], b: 3.0 }];
        let _vd: Vec<HasDrop> = vec![HasDrop { a: 1, b: 2 }, HasDrop { a: 3, b: 4 }, HasDrop { a: 5, b: 6 }];
        out[0] = DROPS.load(Ordering::SeqCst);
    }
    out[1] = DROPS.load(Ordering::SeqCst);
    {
        let _ba = Box::new(PodA { a: 1, b: 2 });
        let _bb = Box::new(PodB { a: [1, 2], b: 3.0 });
        let _bd = Box::new(HasDrop { a: 7, b: 8 });
    }
    out[2] = DROPS.load(Ordering::SeqCst);
    let (la, lb) = (Layout::new::<PodA>(), Layout::new::<PodB>());
    out[3] = la.size() * 1000 + la.align() * 100 + lb.size() + lb.align();
    let _w = (Wrap(String::from("w")), LiveWrap(String::from("l")), Two(String::new(), String::new()), Late(1, String::new()), Packed(String::new()), Un { a: 1 });
}
"#;

    struct Fixture {
        u: Box<Unit>,
        krate: u32,
    }

    impl Fixture {
        fn new(name: &str, live: bool) -> Fixture {
            crate::jit::CHECK_FIRST.store(false, std::sync::atomic::Ordering::Relaxed);
            std::env::set_var("RELAX_STD", concat!(env!("CARGO_MANIFEST_DIR"), "/std"));
            let dir = std::env::temp_dir().join(format!("relax-mono-fold-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("lib.rs");
            std::fs::write(&path, SRC).unwrap();
            let mut session = crate::Session::default();
            session.options.live = live;
            let (prog, core, krate) = crate::load_with_std(&Arc::new(session), path.to_str().unwrap(), "mono_fold", false).unwrap();
            std::fs::remove_file(path).unwrap();
            std::fs::remove_dir(dir).unwrap();
            let mut tcx = Tcx::new();
            tcx.collect(&prog);
            Fixture { u: Unit::new(prog, tcx, core), krate }
        }

        fn def(&self, name: &str) -> DefId {
            let u = &self.u;
            (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| u.prog.def(d).krate == self.krate && u.prog.name(d) == name).unwrap_or_else(|| panic!("no {name}"))
        }

        fn adt(&self, d: DefId, args: &[TyId]) -> TyId {
            let tys = &self.u.tcx.tys;
            tys.intern(TyKind::Adt(d, tys.mk_list(args), crate::types::RegionArgsId::EMPTY))
        }

        fn ty(&self, name: &str) -> TyId {
            self.adt(self.def(name), &[])
        }

        fn global(&self) -> TyId {
            self.adt(self.u.tcx.lang_items.get(LangItem::GlobalAlloc).unwrap(), &[])
        }

        fn string(&self) -> TyId {
            self.adt(self.u.core_path(&["string", "String"]).unwrap(), &[])
        }

        fn id(&self, key: FnKey) -> u32 {
            crate::owner::call(crate::owner::Class::Program, || self.u.fn_id(key))
        }

        fn calls(&mut self, name: &str, args: Vec<TyId>) -> Vec<u32> {
            use relax_backend::rir::{Callee, Inst};
            let id = self.id(FnKey::Inst(self.def(name), args));
            let raw = crate::owner::call(crate::owner::Class::Program, || {
                // SAFETY: the owner exclusively holds the uninstalled test unit.
                unsafe { crate::jit::source_rir(&mut *self.u, id) }
            }).unwrap();
            raw.verify().unwrap();
            raw.blocks.iter().flat_map(|b| &b.insts).filter_map(|inst| match inst {
                Inst::Call(Callee::Fn(id), ..) => Some(*id),
                _ => None,
            }).collect::<Vec<_>>()
        }

        fn glue(&self, t: TyId) -> u32 {
            self.id(FnKey::Glue(GLUE_DROP, t))
        }

        fn box_drop(&self, t: TyId) -> u32 {
            let d = self.u.tcx.adt_destructor(self.u.tcx.lang_items.get(LangItem::OwnedBox).unwrap()).unwrap().did;
            self.id(FnKey::Inst(d, vec![t, self.global()]))
        }

        fn vec_drop(&self, t: TyId) -> u32 {
            let d = self.u.tcx.adt_destructor(self.u.core_path(&["vec", "Vec"]).unwrap()).unwrap().did;
            self.id(FnKey::Inst(d, vec![t, self.global()]))
        }

        fn layout_new(&self, t: TyId) -> u32 {
            let u = &self.u;
            let layout = u.tcx.lang_items.get(LangItem::AllocLayout).unwrap();
            let d = (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&d| {
                let def = u.prog.def(d);
                def.krate == u.core_crate && def.kind == DefKind::AssocFn && u.prog.name(d) == "new" && u.tcx.impl_trait(&u.prog, def.parent).is_none()
                    && u.tcx.impl_self(&u.prog, def.parent).is_some_and(|s| matches!(u.tcx.tys.kind(s), TyKind::Adt(ad, ..) if *ad == layout))
            }).expect("Layout::new");
            self.id(FnKey::Inst(d, vec![t]))
        }
    }

    #[test]
    fn desktop_direct_calls_preserve_watched_type_dependencies() {
        isolated_test!(desktop_direct_calls_preserve_watched_type_dependencies);
        let mut x = Fixture::new("direct", true);
        x.u.cache_target_only = true;
        let (a, b, d) = (x.ty("PodA"), x.ty("PodB"), x.ty("HasDrop"));
        let byte = x.u.tcx.tys.u8_;
        let mut calls = |name: &str, args| x.calls(name, args);
        assert!(calls("measured", vec![a]).is_empty(), "no dead branch or layout call");
        let marker = calls("measured", vec![d]);
        let watched = calls("watched", vec![]);
        let grow = calls("grow", vec![a]);
        assert_eq!(grow.len(), 1);
        assert_eq!(grow, calls("grow", vec![b]));
        assert_eq!(grow, calls("grow", vec![d]), "reserve cannot observe element drop");
        assert_ne!(grow, calls("grow", vec![byte]));
        let local = calls("grow_local", vec![]);
        assert_ne!(calls("view", vec![a]), calls("view", vec![b]));
        assert_ne!(calls("raw_view", vec![a]), calls("raw_view", vec![b]));
        assert_eq!(marker, vec![x.id(FnKey::Inst(x.def("marker"), vec![]))]);
        assert_eq!(watched, vec![x.id(FnKey::Inst(x.u.core_path(&["mem", "size_of"]).unwrap(), vec![a]))]);
        assert_eq!(local.len(), 1);
        assert!(matches!(x.u.fns[local[0] as usize].key(), FnKey::Inst(_, args) if args[0] == a));
        std::mem::forget(x.u);
    }

    #[test]
    fn desktop_pointer_methods_share_layout_and_preserve_pointer_abi() {
        isolated_test!(desktop_pointer_methods_share_layout_and_preserve_pointer_abi);
        let mut x = Fixture::new("pointers", false);
        x.u.cache_target_only = true;
        let (a, b, d) = (x.ty("PodA"), x.ty("PodB"), x.ty("HasDrop"));
        let low = x.ty("LowerAlign");
        let (pinned, interior, aligned) = (x.ty("Pinned"), x.ty("Interior"), x.ty("Aligned"));
        let tys = &x.u.tcx.tys;
        let reference = |t, m| tys.intern(TyKind::Ref(m, t, crate::types::RegionId::ERASED));
        let (ra, rb, ma) = (reference(a, false), reference(b, false), reference(a, true));
        let raw = tys.intern(TyKind::Ptr(false, a));
        let slice = reference(tys.intern(TyKind::Slice(a)), false);
        let (byte, word, unit) = (tys.u8_, tys.u64_, tys.unit);
        let mut target = |name: &str, args| {
            let calls = x.calls(name, args);
            assert_eq!(calls.len(), 1, "{name}");
            calls[0]
        };
        for name in ["buffer", "view", "last", "raw_view", "advance", "raw_eq", "deref", "borrow_iter",
            "share", "count", "heap", "slot", "nonnull", "get"] {
            assert_eq!(target(name, vec![a]), target(name, vec![b]), "{name}");
            assert_ne!(target(name, vec![a]), target(name, vec![d]), "{name}");
            assert_ne!(target(name, vec![a]), target(name, vec![low]), "{name}");
            assert_ne!(target(name, vec![word]), target(name, vec![pinned]));
            assert_ne!(target(name, vec![word]), target(name, vec![interior]));
            assert_ne!(target(name, vec![unit]), target(name, vec![aligned]));
        }
        assert_eq!(target("unwrap", vec![ra]), target("unwrap", vec![rb]));
        for other in [ma, raw, slice, word] {
            assert_ne!(target("unwrap", vec![ra]), target("unwrap", vec![other]));
        }
        assert_ne!(target("unwrap", vec![a]), target("unwrap", vec![b]));
        assert_eq!(target("expect", vec![ra, byte]), target("expect", vec![rb, byte]));
        assert_ne!(target("expect", vec![ra, byte]), target("expect", vec![ra, word]));
        assert!(!x.calls("pointers", vec![]).is_empty());
        std::mem::forget(x.u);
    }

    #[test]
    fn pointer_round_trip() {
        isolated_test!(pointer_round_trip);
        // Only a receiver builds callable thunks. Run the same source with
        // normal slot creation to establish its expected results.
        let mut x = Fixture::new("round_trip", false);
        let go = x.def("pointers");
        let entry = crate::owner::call(crate::owner::Class::Program, || {
            let f = x.u.fn_id(FnKey::Inst(go, vec![]));
            x.u.entry(f)
        });
        let mut out = [0u64; 4];
        // SAFETY: the entry takes this array by exclusive reference for the call.
        unsafe { crate::jit::call_jit(&mut *x.u, entry, &mut out as *mut [u64; 4] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(out, [16, 40, 30, 2]);
        std::mem::forget(x.u);
    }

    #[test]
    fn canonical_pod_ty_exact_layout_preservation() {
        isolated_test!(canonical_pod_ty_exact_layout_preservation);
        let x = Fixture::new("pod", false);
        let u = &x.u;
        for align in [1u32, 2, 4, 8, 16] {
            for size in 0..=128u32 {
                let got = canonical_pod_ty(&u.tcx, size, align);
                let valid = size % align == 0 && (size != 0 || align == 1);
                assert_eq!(got.is_some(), valid, "({size}, {align}): folded exactly when the size is a multiple and no aligned zero size");
                if let Some(t) = got {
                    let l = u.layout_of(t);
                    assert_eq!((l.size, l.align), (size, align), "({size}, {align}): the built-in type's layout");
                    assert!(!u.needs_drop_glue(t), "({size}, {align}): the built-in type needs no drop");
                    assert_eq!(canonical_pod_ty(&u.tcx, size, align), Some(t), "({size}, {align}): the same type each time");
                }
            }
        }
        assert_eq!(canonical_pod_ty(&u.tcx, 0, 1), Some(u.tcx.tys.unit), "a zero size at alignment 1 is ()");
        assert_eq!(canonical_pod_ty(&u.tcx, 64, 32), None, "an alignment of 32 stays unfolded");
        assert_eq!(canonical_pod_ty(&u.tcx, 3, 4), None, "a size that is no multiple of the alignment stays unfolded");
        assert_eq!(canonical_pod_ty(&u.tcx, 0, 8), None, "an aligned zero size keeps its alignment");
        std::mem::forget(x.u);
    }

    #[test]
    fn vec_and_box_drop_fold_same_layout_pod_types() {
        isolated_test!(vec_and_box_drop_fold_same_layout_pod_types);
        let mut x = Fixture::new("drops", false);
        let (a, b, hd) = (x.ty("PodA"), x.ty("PodB"), x.ty("HasDrop"));
        for t in [a, b, hd] {
            let l = x.u.layout_of(t);
            assert_eq!((l.size, l.align), (16, 8), "the three types share a layout");
        }
        assert_eq!(x.vec_drop(a), x.vec_drop(b), "Vec<PodA>::drop and Vec<PodB>::drop share a slot");
        assert_ne!(x.vec_drop(hd), x.vec_drop(a), "Vec<HasDrop>::drop runs HasDrop::drop: its own slot");
        assert_eq!(x.box_drop(a), x.box_drop(b), "Box<PodA>::drop and Box<PodB>::drop share a slot");
        assert_ne!(x.box_drop(hd), x.box_drop(a), "Box<HasDrop>::drop runs HasDrop::drop: its own slot");
        assert_ne!(x.vec_drop(a), x.box_drop(a), "a Vec's drop is not a Box's");
        assert_eq!(x.layout_new(a), x.layout_new(b), "Layout::new::<PodA> and Layout::new::<PodB> share a slot");
        assert_eq!(x.layout_new(a), x.layout_new(hd), "Layout::new reads the layout only");
        assert_ne!(x.layout_new(a), x.layout_new(x.u.tcx.tys.u8_), "another layout, another slot");
        // the folded key is the slot's key, and folding it again changes nothing
        let pod = canonical_pod_ty(&x.u.tcx, 16, 8).unwrap();
        assert_eq!(x.vec_drop(pod), x.vec_drop(a), "the folded key names the built-in type");
        let key = x.u.fns[x.box_drop(a) as usize].key().clone();
        assert!(matches!(&key, FnKey::Inst(_, args) if args[0] == pod), "Box<PodA>::drop's slot is keyed by the built-in type");
        assert_eq!(canonicalize_fn_key(&x.u, key.clone()), key, "a folded key folds to itself");
        // and the program runs: every allocation freed, HasDrop::drop once per value
        let go = x.def("go");
        let entry = crate::owner::call(crate::owner::Class::Program, || { let f = x.u.fn_id(FnKey::Inst(go, vec![])); x.u.entry(f) });
        let up = &mut *x.u as *mut Unit;
        let mut out = [usize::MAX; 4];
        unsafe { crate::jit::call_jit(up, entry, &mut out as *mut [usize; 4] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(out[0], 0, "nothing dropped while the Vecs live");
        assert_eq!(out[1], 3, "Vec<HasDrop> drops its three elements, the POD Vecs none");
        assert_eq!(out[2], 4, "Box<HasDrop> drops its value once");
        assert_eq!(out[3], 16 * 1000 + 8 * 100 + 16 + 8, "Layout::new of both POD types");
        std::mem::forget(x.u);
    }

    #[test]
    fn noop_and_offset0_wrapper_drop_glue_fold() {
        isolated_test!(noop_and_offset0_wrapper_drop_glue_fold);
        let x = Fixture::new("glue", false);
        let tys = &x.u.tcx.tys;
        let unit = x.glue(tys.unit);
        assert_eq!(x.glue(tys.prim(Prim::I32)), unit, "drop glue of i32 is ()'s");
        assert_eq!(x.glue(tys.u64_), unit, "drop glue of u64 is ()'s");
        assert_eq!(x.glue(x.ty("PodA")), unit, "drop glue of a struct that needs no drop is ()'s");
        assert_eq!(x.glue(x.ty("Un")), unit, "a union needs no drop");
        let string = x.glue(x.string());
        assert_ne!(string, unit, "String needs drop");
        assert_eq!(x.glue(x.ty("Wrap")), string, "Wrap(String) drops as its String");
        assert_eq!(x.glue(x.ty("LiveWrap")), string, "outside a live session every such wrapper folds");
        assert_eq!(x.glue(tys.intern(TyKind::Tuple(tys.mk_list(&[x.ty("Wrap"), tys.u64_])))), string, "a tuple around a wrapper, unwrapped twice");
        for name in ["Two", "Late", "Packed", "HasDrop"] {
            let id = x.glue(x.ty(name));
            assert!(id != string && id != unit, "{name} is no wrapper: not String's or ()'s drop glue");
            // two fields, a field past offset 0, a packed field: a canonical drop plan
            // (drop_plan.rs); a destructor alone under its own key: the type's own glue
            let planned = name != "HasDrop" && super::super::drop_plan::enabled();
            assert_eq!(matches!(x.u.fns[id as usize].key(), FnKey::Glue(g, _) if crate::jit::is_drop_plan_glue(*g)), planned, "{name}'s slot is a drop plan's: {planned}");
            assert_eq!(matches!(x.u.fns[id as usize].key(), FnKey::Glue(GLUE_DROP, t) if *t == x.ty(name)), !planned, "{name}'s slot is keyed by {name}: {}", !planned);
        }
        // unsized types take the pointer's metadata: their own glue, also when nothing is dropped
        let slice = tys.intern(TyKind::Slice(tys.u8_));
        assert!(matches!(canonicalize_fn_key(&x.u, FnKey::Glue(GLUE_DROP, slice)), FnKey::Glue(GLUE_DROP, t) if t == slice), "[u8] keeps its own drop glue");
        assert!(matches!(canonicalize_fn_key(&x.u, FnKey::Glue(GLUE_DROP, tys.str_)), FnKey::Glue(GLUE_DROP, t) if t == tys.str_), "str keeps its own drop glue");
        std::mem::forget(x.u);
        // a live session: a type in a watched file keeps its own slots, std's types still fold
        let x = Fixture::new("glue-live", true);
        let tys = &x.u.tcx.tys;
        assert!(x.u.prog.session.options.live);
        let unit = x.glue(tys.unit);
        let string = x.glue(x.string());
        assert_eq!(x.glue(tys.u64_), unit, "live: built-in types still fold");
        let live_wrap = x.glue(x.ty("LiveWrap"));
        assert!(live_wrap != string && live_wrap != unit, "live: a watched wrapper keeps its own drop glue");
        assert_ne!(x.glue(x.ty("PodA")), unit, "live: a watched struct that needs no drop keeps its own drop glue");
        assert_ne!(x.vec_drop(x.ty("PodA")), x.vec_drop(x.ty("PodB")), "live: Vec::drop of watched types is not folded");
        assert_ne!(x.box_drop(x.ty("PodA")), x.box_drop(x.ty("PodB")), "live: Box::drop of watched types is not folded");
        assert_ne!(x.layout_new(x.ty("PodA")), x.layout_new(x.ty("PodB")), "live: Layout::new of watched types is not folded");
        assert_eq!(x.vec_drop(tys.u64_), x.vec_drop(tys.prim(Prim::I64)), "live: Vec::drop of built-in types still folds");
        assert_eq!(x.glue(tys.intern(TyKind::Tuple(tys.mk_list(&[x.string(), tys.u64_])))), string, "live: a tuple of std types still unwraps");
        std::mem::forget(x.u);
        // a session marked live by the process flag alone (its options say not live) is live too
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                crate::layout::LIVE_SESSION.store(self.0, std::sync::atomic::Ordering::Relaxed);
            }
        }
        let x = Fixture::new("glue-flag", false);
        let tys = &x.u.tcx.tys;
        assert!(!x.u.prog.session.options.live);
        let restore = Restore(crate::layout::LIVE_SESSION.swap(true, std::sync::atomic::Ordering::Relaxed));
        let unit = x.glue(tys.unit);
        let string = x.glue(x.string());
        let live_wrap = x.glue(x.ty("LiveWrap"));
        assert!(live_wrap != string && live_wrap != unit, "live flag: a watched wrapper keeps its own drop glue");
        assert_ne!(x.glue(x.ty("PodA")), unit, "live flag: a watched struct that needs no drop keeps its own drop glue");
        assert_eq!(x.glue(tys.u64_), unit, "live flag: built-in types still fold");
        let was = restore.0;
        drop(restore);
        assert_eq!(crate::layout::LIVE_SESSION.load(std::sync::atomic::Ordering::Relaxed), was, "the live flag is back at its earlier value");
        assert_eq!(x.glue(x.ty("LiveWrap")), string, "live flag cleared: the wrapper folds again");
        std::mem::forget(x.u);
    }
}
