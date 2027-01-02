//! Layout-canonical slot keys: instances whose code depends only on a type's size and alignment
//! share one slot. Drop glue of a type that needs no drop is `()`'s; drop glue of a plain struct
//! or tuple whose one droppable field sits at offset 0 is that field's; `Box<T>::drop` and
//! `Vec<T>::drop` of a `T` that needs no drop, and `Layout::new::<T>()`, are those of a built-in
//! type with `T`'s size and alignment. `Unit::fn_id` rewrites a key here before it looks the
//! slot up, so every caller of the same shape reaches the same code. Core pointer operations
//! that cannot observe the pointee's value can also share a slot.
//!
//! A key is rewritten only when the answer cannot change under it: never for a type a live
//! session can edit, a provided crate's type, an open or erroneous type, or a coroutine. Code
//! lowered into one body is no shared slot: an edit of the type builds that body again.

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
    fold_safe_walk(u, t, is_live(u))
}

/// A live session is one whose options say so, or one a reload driver marked live.
fn is_live(u: &Unit) -> bool {
    u.prog.session.options.live || crate::layout::LIVE_SESSION.load(std::sync::atomic::Ordering::Relaxed)
}

fn fold_safe_walk(u: &Unit, t: TyId, live: bool) -> bool {
    let tys = &u.tcx.tys;
    let watched_file = |file: u32| live && u.shape_pool.watches(&u.prog, file);
    let watched = |d: DefId| watched_file(u.prog.def(d).file);
    let all = |v: &[TyId]| v.iter().all(|x| fold_safe_walk(u, *x, live));
    match tys.kind(t) {
        TyKind::Shape(_) | TyKind::Bool | TyKind::Char | TyKind::Str | TyKind::Int(_) | TyKind::Float(_) | TyKind::Never | TyKind::Const(_) => true,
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

/// Whose facts a fold may read: a shared slot's (`is_fold_safe_ty`), or those of the one body a
/// direct call is lowered into (`body_safe_ty`).
type Safe = fn(&Unit, TyId) -> bool;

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

/// Whether code lowered into one body may read `t`'s layout and its need to drop. A type a live
/// session watches may be read: an edit of its fields or its `Drop` impl builds every body that
/// handles it again. Never use this for a slot's key or a reified function.
fn body_safe_ty(u: &Unit, t: TyId) -> bool {
    is_fold_safe_ty(u, t) || super::shape::shape_safe_ty(u, t)
}

/// `body_safe_ty` for a direct call in a body whose own key names `owner`.
pub(super) fn covered_by_caller(u: &Unit, owner: &[TyId], t: TyId) -> bool {
    if owner.contains(&t) { super::shape::shape_safe_ty(u, t) } else { body_safe_ty(u, t) }
}

/// `covered_by_caller` for code that also stands on which impl `t` selects (a derive, a trait's
/// provided method). An edited impl reaches its callers through their calls and copies, so in a
/// live session a type whose own impls can be edited keeps the call.
pub(super) fn impl_covered_by_caller(u: &Unit, owner: &[TyId], t: TyId) -> bool {
    covered_by_caller(u, owner, t) && (!is_live(u) || !has_watched_impls(u, t))
}

/// Whether a watched file may hold an impl of a core trait for `t` itself: only the file's own
/// types can have one there, also behind a reference, a `Box` or a `Pin` (`#[fundamental]`).
fn has_watched_impls(u: &Unit, t: TyId) -> bool {
    let watched = |d: DefId| u.shape_pool.watches(&u.prog, u.prog.def(d).file);
    match *u.tcx.tys.kind(t) {
        TyKind::Ref(_, t, _) | TyKind::Ptr(_, t) => has_watched_impls(u, t),
        TyKind::Adt(d, args, _) => watched(d) || [LangItem::OwnedBox, LangItem::Pin].iter().any(|&l| u.tcx.lang_items.get(l) == Some(d))
            && u.tcx.tys.list(args).first().is_some_and(|&t| has_watched_impls(u, t)),
        TyKind::Dyn(d, ..) | TyKind::Foreign(d) => watched(d),
        _ => false,
    }
}

/// An opaque pointee: the operation can address it but cannot inspect its
/// representation or drop it. A pointee's destructor does not change its
/// pointer ABI. Keep the shared and mutable reference attributes.
fn opaque_pointee(u: &Unit, t: TyId, safe: Safe) -> Option<TyId> {
    if !safe(u, t) { return None; }
    let pod = layout_pod(u, t)?;
    if pod == t { return None; }
    let layout = u.layout_of(t);
    if layout.uninhabited || layout.size != u.layout_of(pod).size || !u.is_unpin(t) {
        return None;
    }
    let env = crate::tcx::TypingEnv::fully_monomorphized(&u.prog);
    u.tcx.is_freeze(&u.prog, env, t).then_some(pod)
}

/// When the value itself crosses the ABI, keep the pointer constructor,
/// mutability and niche. In particular a reference never becomes a word.
fn pointer_value(u: &Unit, t: TyId, safe: Safe) -> Option<TyId> {
    let tys = &u.tcx.tys;
    let folded = match *tys.kind(t) {
        TyKind::Ref(m, p, r) => TyKind::Ref(m, opaque_pointee(u, p, safe)?, r),
        TyKind::Ptr(m, p) => TyKind::Ptr(m, opaque_pointee(u, p, safe)?),
        TyKind::Adt(d, args, r) if u.tcx.lang_items.get(LangItem::NonNull) == Some(d) => {
            if !safe(u, t) { return None; }
            let &[p] = tys.list(args) else { return None };
            TyKind::Adt(d, tys.mk_list(&[opaque_pointee(u, p, safe)?]), r)
        }
        _ => return None,
    };
    let folded = tys.intern(folded);
    (u.layout_of(t) == u.layout_of(folded)).then_some(folded)
}

/// Direct calls into Relax core. Keep the actual inherent method
/// (including caller tracking and reachability attributes) and allocator.
pub(super) fn buffer_args(u: &Unit, owner: &[TyId], receiver: &TyKind, name: &str, args: &[TyId]) -> Option<Vec<TyId>> {
    if !enabled() { return None; }
    let lang = |item| u.tcx.lang_items.get(item);
    let global = |a| crate::provided::is_global_alloc(&u.tcx, a);
    let buffer = |t| if covered_by_caller(u, owner, t) { layout_pod(u, t) } else { None };
    let opaque_pointee = |t| opaque_pointee(u, t, body_safe_ty);
    let pointer_value = |t| pointer_value(u, t, body_safe_ty);
    // Owning constructors and slow drops can reach element glue on unwind.
    let owned = |t| if u.needs_drop_glue(t) { None } else { opaque_pointee(t) };
    let pod = match (receiver, name, args) {
        // These buffer operations never touch an element, even on failure.
        (TyKind::Adt(d, ..), "reserve" | "reserve_exact" | "try_reserve" | "try_reserve_exact" | "reserve_after"
            | "grow_one" | "grow_to" | "try_grow_to" | "do_reserve_and_handle" | "raw_parts_mut" | "capacity"
            | "shrink_to" | "shrink_to_fit", [t, alloc])
            if global(*alloc) && u.core_path(&["vec", "Vec"]) == Some(*d) => buffer(*t)?,
        (TyKind::Adt(d, ..), "current_layout" | "new", [t]) if u.core_path(&["vec", "Vec"]) == Some(*d) => buffer(*t)?,
        (TyKind::Adt(d, ..), "reserve" | "reserve_exact" | "try_reserve" | "try_reserve_exact" | "grow_for"
            | "shrink_to" | "shrink_to_fit" | "capacity" | "len" | "is_empty" | "phys" | "slice_ranges", [t])
            if u.core_path(&["collections", "vec_deque", "VecDeque"]) == Some(*d) => buffer(*t)?,
        (TyKind::Slice(_), "iter" | "iter_mut", [t]) => buffer(*t)?,
        (TyKind::Adt(d, ..), "new" | "len_left", [t]) if u.core_path(&["slice", "Iter"]) == Some(*d)
            || u.core_path(&["slice", "IterMut"]) == Some(*d) => buffer(*t)?,
        (TyKind::Adt(d, ..), "array" | "for_value" | "for_value_raw", [t])
            if lang(LangItem::AllocLayout) == Some(*d) => opaque_pointee(*t)?,
        (TyKind::Adt(d, ..), "with_capacity" | "from_raw_parts" | "into_raw_parts" | "from_parts" | "into_parts", [t])
            if u.core_path(&["vec", "Vec"]) == Some(*d) => owned(*t)?,
        (TyKind::Adt(d, ..), "new_in" | "with_capacity_in", [t, alloc])
            if global(*alloc) && u.core_path(&["vec", "Vec"]) == Some(*d) => owned(*t)?,
        (TyKind::Adt(d, ..), "len" | "is_empty" | "as_ptr" | "as_mut_ptr" | "as_slice" | "as_mut_slice" | "set_len"
            | "spare_capacity_mut", [t, alloc])
            if global(*alloc) && u.core_path(&["vec", "Vec"]) == Some(*d) => opaque_pointee(*t)?,
        (TyKind::Slice(e), "is_empty" | "first" | "first_mut" | "last" | "last_mut" | "split_at" | "split_at_mut"
            | "split_at_unchecked" | "split_at_mut_unchecked" | "chunks" | "chunks_mut" | "chunks_exact" | "chunks_exact_mut" | "windows", [t])
            if matches!(u.tcx.tys.kind(*e), TyKind::Param(0)) => opaque_pointee(*t)?,
        (TyKind::Slice(e), "get" | "get_mut" | "get_unchecked" | "get_unchecked_mut", [t, index])
            if *index == u.tcx.tys.usize_ && matches!(u.tcx.tys.kind(*e), TyKind::Param(0)) => opaque_pointee(*t)?,
        (TyKind::Ptr(_, e), "is_null" | "is_aligned" | "align_offset" | "offset_from" | "offset_from_unsigned"
            | "wrapping_add" | "wrapping_sub" | "wrapping_offset" | "as_ref" | "as_mut" | "as_ref_unchecked" | "as_mut_unchecked", [t])
            if matches!(u.tcx.tys.kind(*e), TyKind::Param(0)) => opaque_pointee(*t)?,
        (TyKind::Adt(d, ..), "new" | "from_ref" | "from_mut" | "as_ref" | "as_mut" | "is_aligned" | "align_offset"
            | "offset_from" | "offset_from_unsigned", [t]) if lang(LangItem::NonNull) == Some(*d) => opaque_pointee(*t)?,
        (TyKind::Adt(d, ..), "as_ptr" | "as_mut_ptr" | "assume_init_ref" | "assume_init_mut", [t])
            if lang(LangItem::MaybeUninit) == Some(*d) => opaque_pointee(*t)?,
        (TyKind::Adt(d, ..), "new_uninit" | "new_zeroed" | "from_raw" | "into_raw" | "from_non_null" | "into_non_null", [t])
            if lang(LangItem::OwnedBox) == Some(*d) => owned(*t)?,
        (TyKind::Adt(d, ..), "new_uninit_in", [t, alloc])
            if global(*alloc) && lang(LangItem::OwnedBox) == Some(*d) => owned(*t)?,
        (TyKind::Adt(d, ..), "as_ptr" | "as_mut_ptr", [t, alloc])
            if global(*alloc) && lang(LangItem::OwnedBox) == Some(*d) => opaque_pointee(*t)?,
        (TyKind::Adt(d, ..), "new_uninit" | "drop_slow", [t])
            if u.core_path(&["sync", "Arc"]) == Some(*d) || u.core_path(&["rc", "Rc"]) == Some(*d) => owned(*t)?,
        (TyKind::Adt(d, ..), "as_ptr" | "ptr_eq" | "strong_count" | "weak_count" | "is_unique" | "downgrade", [t])
            if u.core_path(&["sync", "Arc"]) == Some(*d) || u.core_path(&["rc", "Rc"]) == Some(*d) => opaque_pointee(*t)?,
        // Only move pointers. Result's error type (including Debug and Drop)
        // stays nominal, even when the success and error have the same layout.
        (TyKind::Adt(d, ..), "unwrap" | "expect" | "unwrap_unchecked" | "unwrap_or" | "is_some" | "is_none" | "take", [t])
            if lang(LangItem::Option) == Some(*d) => pointer_value(*t)?,
        (TyKind::Adt(d, ..), "unwrap" | "expect" | "unwrap_unchecked" | "is_ok" | "is_err", [t, err])
            if u.core_path(&["result", "Result"]) == Some(*d) => {
                let ptr = pointer_value(*t)?;
                if !body_safe_ty(u, *err) { return None; }
                ptr
            }
        (TyKind::Adt(d, ..), "take", [t]) if lang(LangItem::ManuallyDrop) == Some(*d) => pointer_value(*t)?,
        (TyKind::Adt(d, ..), "push" | "pop", [t, alloc])
            if global(*alloc) && u.core_path(&["vec", "Vec"]) == Some(*d) => pointer_value(*t)?,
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
    if d.krate != u.core_crate || u.prog.prelude_crate != Some(u.core_crate) || args.is_empty() { return None; }
    let name = u.prog.name(def);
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
        let t = opaque_pointee(u, args[0], is_fold_safe_ty)?;
        let mut folded = args.to_vec();
        folded[0] = t;
        return Some(folded);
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
        FnKey::Glue(GLUE_DROP, ty) if super::drop_plan::enabled() || matches!(u.tcx.tys.kind(ty), TyKind::Shape(_)) => super::drop_plan::canonicalize_drop_glue(u, ty),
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
pub fn view_local(v: &Vec<PodA>) -> &[PodA] { v.as_slice() }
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
pub fn length<T>(v: &Vec<T>) -> (usize, usize, bool) { (v.len(), v.capacity(), v.is_empty()) }
pub fn arc_ptr<T>(v: &std::sync::Arc<T>) -> *const T { std::sync::Arc::as_ptr(v) }
pub fn rc_ptr<T>(v: &std::rc::Rc<T>) -> *const T { &**v }
pub fn cell<T: Copy>(v: &std::cell::Cell<T>, x: T) -> T { v.set(x); v.get() }
pub fn pin<T>(v: &T) -> &T { unsafe { std::pin::Pin::new_unchecked(v) }.get_ref() }
pub fn manual<T>(v: T) -> T { unsafe { std::mem::ManuallyDrop::take(&mut std::mem::ManuallyDrop::new(v)) } }
pub fn init<T>(v: T) -> T { unsafe { std::mem::MaybeUninit::new(v).assume_init() } }
pub struct Cell<T>(T);
impl<T> Cell<T> { pub fn get(&self) -> usize { 42 } }
pub fn local_cell<T>(v: &Cell<T>) -> usize { v.get() }
pub fn unwrap<T>(v: Option<T>) -> T { v.unwrap() }
pub fn expect<T, E: std::fmt::Debug>(v: Result<T, E>) -> T { v.expect("value") }
pub fn maybe<T>(x: Option<T>) -> Option<T> { Some(x?) }
pub fn fallible<T, E>(x: Result<T, E>) -> Result<T, E> { Ok(x?) }
pub fn checked_option<T>(x: &Option<T>) -> bool { x.is_some() && !x.is_none() }
pub fn convert(x: Result<u64, u8>) -> Result<u64, u64> { Ok(x?) }
pub fn append<T>(v: &mut Vec<T>, x: T) { v.push(x); }
pub fn remove<T>(v: &mut Vec<T>) -> Option<T> { v.pop() }
pub fn clear<T>(v: &mut Vec<T>) { v.clear() }
pub fn element<T>(v: &mut Vec<T>, i: usize) -> &mut T { &mut v[i] }
pub fn sub<T>(v: &[T], i: usize) -> Option<&[T]> { v.get(i..v.len()) }
pub fn or<T>(x: Option<T>, d: T) -> T { x.unwrap_or(d) }
pub fn take<T>(x: &mut Option<T>) -> Option<T> { x.take() }
pub fn borrow<T>(x: &Result<T, u8>) -> Result<&T, &u8> { x.as_ref() }
#[derive(Clone, PartialEq, Default)]
pub struct Plain { x: u32, y: u32 }
#[derive(PartialEq)]
pub struct Padded { x: u32, y: u8 }
#[derive(PartialEq)]
pub struct Reals { x: f64 }
pub struct Custom(u64);
#[automatically_derived]
impl Default for Custom { fn default() -> Self { Custom(91) } }
pub fn zero() -> Plain { Plain::default() }
pub fn duplicate(x: &Plain) -> Plain { x.clone() }
pub fn equal(x: &Plain, y: &Plain) -> bool { *x == *y }
pub fn padded(x: &Padded, y: &Padded) -> bool { *x == *y }
pub fn floats(x: &Reals, y: &Reals) -> bool { *x == *y }
pub fn custom() -> Custom { Custom::default() }
pub fn small(a: u32, b: u32) -> u32 { a.min(b) }
pub fn large(a: i16, b: i16) -> i16 { std::cmp::max(a, b) }
pub fn saturate(a: i8, b: i8) -> i8 { a.saturating_mul(b).saturating_add(a).saturating_sub(b) }
pub fn ascii(a: u8, c: char) -> bool { a.is_ascii_digit() && c.is_ascii_alphabetic() }
pub fn text(s: &str) -> String { s.to_string() }
pub fn discard(p: *mut u32) { unsafe { std::ptr::drop_in_place(p) } }
pub struct Bytes(u64);
impl std::hash::Hasher for Bytes {
    fn write(&mut self, s: &[u8]) { self.0 = s.len() as u64; }
    fn finish(&self) -> u64 { self.0 }
    fn write_u64(&mut self, n: u64) { self.0 = n; }
}
pub fn hash_word(h: &mut Bytes, x: u32) { std::hash::Hasher::write_u32(h, x) }
pub fn hash_override(h: &mut Bytes, x: u64) { std::hash::Hasher::write_u64(h, x) }
pub fn range(start: i32, end: i32) -> i32 {
    let mut sum = 0;
    for n in start..end { sum += n; }
    sum
}
pub fn inclusive(start: u128, end: u128) -> u128 {
    let mut sum = 0;
    for n in start..=end { sum ^= n; }
    sum
}
pub fn values(v: &[u32]) -> u32 {
    let mut sum = 0;
    for n in v { sum += *n; }
    sum
}
pub fn indexed(v: &[u32]) -> usize {
    let mut sum = 0;
    for (i, n) in v.iter().copied().enumerate() { sum += i * n as usize; }
    sum
}
pub fn update(v: &mut Vec<u32>) {
    for n in v { *n += 2; }
}
pub fn zero_sized(v: &Vec<()>) -> usize {
    let mut count = 0;
    for _ in v { count += 1; }
    count
}
pub fn cloned(v: &[u32]) -> u32 {
    let mut sum = 0;
    for n in v.iter().cloned() { sum += n; }
    sum
}
pub fn pairs(v: std::slice::ChunksExact<'_, u8>) -> usize {
    let mut sum = 0;
    for pair in v { sum += pair.len(); }
    sum
}
pub fn mapped(x: Option<u32>, a: u32) -> u32 {
    x.map(|n| n ^ a).and_then(|v| if v > a { Some(v) } else { None }).unwrap_or_else(|| a)
}
pub fn mapped_result(x: Result<u32, u8>) -> Result<u64, u32> {
    x.map(|n| n as u64).map_err(|e| e as u32)
}
pub fn predicate(xs: &[u32], needle: u32) -> bool {
    xs.iter().any(|&v| v == needle) && xs.iter().all(|&v| v != 0)
}
pub fn located(xs: &[u32]) -> Option<usize> {
    xs.iter().position(|v| *v > 0)
}
pub fn found(xs: &[u32]) -> Option<&u32> {
    xs.iter().find(|v| **v > 0)
}
pub fn reduced(xs: &[u32]) -> u32 {
    xs.iter().fold(0, |sum, &v| sum ^ v)
}
pub fn use_named(x: Option<u32>, f: fn(u32) -> u32) -> Option<u32> { x.map(f) }
pub fn pointers(out: &mut [u64; 7]) {
    let a_layout: fn() -> Layout = Layout::new::<PodA>;
    let b_layout: fn() -> Layout = Layout::new::<PodB>;
    assert_ne!(a_layout as usize, b_layout as usize);
    assert_eq!(a_layout().size() + b_layout().size(), 32);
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
    let rc = std::rc::Rc::new(HasDrop { a: 10, b: 11 });
    let arc = std::sync::Arc::new(HasDrop { a: 12, b: 13 });
    let other = share(&arc);
    drop(arc);
    out[4] = DROPS.load(Ordering::SeqCst) as u64;
    out[5] = other.b + count(&rc) as u64;
    drop(rc);
    drop(other);
    out[6] = DROPS.load(Ordering::SeqCst) as u64;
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
            self.body_calls(FnKey::Inst(self.def(name), args))
        }

        fn body_calls(&mut self, key: FnKey) -> Vec<u32> {
            use relax_backend::rir::Callee;
            let id = self.id(key);
            let raw = crate::owner::call(crate::owner::Class::Program, || {
                // SAFETY: the owner exclusively holds the uninstalled test unit.
                unsafe { crate::jit::source_rir(&mut *self.u, id) }
            }).unwrap();
            raw.verify().unwrap();
            raw.blocks.iter().flat_map(|b| b.insts).filter_map(|inst| match inst {
                _ if let Some(relax_backend::rir::CallRef { callee: Callee::Fn(id), .. }) = raw.ops.as_call(inst) => Some(id),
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
        assert!(calls("watched", vec![]).is_empty(), "a type the caller's key does not name is read as directly");
        let grow = calls("grow", vec![a]);
        assert_eq!(grow.len(), 1);
        assert_eq!(grow, calls("grow", vec![b]));
        assert_eq!(grow, calls("grow", vec![d]), "reserve cannot observe element drop");
        assert_ne!(grow, calls("grow", vec![byte]));
        assert_eq!(grow, calls("grow_local", vec![]), "the direct call shares the layout's slot");
        for name in ["view", "view_local"] {
            assert!(calls(name, if name == "view" { vec![a] } else { vec![] }).is_empty(), "{name}");
        }
        assert_eq!(calls("raw_view", vec![a]).len(), 1);
        assert_ne!(calls("raw_view", vec![a]), calls("raw_view", vec![b]), "a slot reached by its own key stays the type's");
        // Which impl a watched type selects can be edited: those calls keep their edge.
        for name in ["zero", "duplicate", "equal"] {
            assert_eq!(calls(name, vec![]).len(), 1, "{name}");
        }
        assert_eq!(marker, vec![x.id(FnKey::Inst(x.def("marker"), vec![]))]);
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
        for name in ["buffer", "raw_view", "advance", "raw_eq", "borrow_iter", "share", "count"] {
            assert_eq!(target(name, vec![a]), target(name, vec![b]), "{name}");
            if name == "buffer" {
                assert_ne!(target(name, vec![a]), target(name, vec![d]), "the owner keeps its drop glue");
            } else {
                assert_eq!(target(name, vec![a]), target(name, vec![d]), "{name} cannot drop its pointee");
            }
            assert_ne!(target(name, vec![a]), target(name, vec![low]), "{name}");
            assert_ne!(target(name, vec![word]), target(name, vec![pinned]));
            assert_ne!(target(name, vec![word]), target(name, vec![interior]));
            assert_ne!(target(name, vec![unit]), target(name, vec![aligned]));
        }
        // The fallbacks retain the pointer constructor, and the error type
        // stays nominal. Direct calls reach just the shared cold panic helpers.
        let option = x.adt(x.u.tcx.lang_items.get(LangItem::Option).unwrap(), &[ra]);
        let result = x.adt(x.u.core_path(&["result", "Result"]).unwrap(), &[ra, byte]);
        let fold = |ty, name, args: &[TyId]| buffer_args(&x.u, &[], x.u.tcx.tys.kind(ty), name, args).unwrap_or_else(|| args.to_vec());
        for path in [["sync", "Arc"], ["rc", "Rc"]] {
            let rc = x.adt(x.u.core_path(&path).unwrap(), &[d]);
            assert_eq!(fold(rc, "drop_slow", &[d]), vec![d]);
            assert_eq!(fold(rc, "drop_slow", &[a]), fold(rc, "drop_slow", &[b]));
            assert_eq!(fold(rc, "strong_count", &[a]), fold(rc, "strong_count", &[d]));
        }
        assert_eq!(fold(option, "unwrap", &[ra]), fold(option, "unwrap", &[rb]));
        for other in [ma, raw, slice, word] {
            assert_ne!(fold(option, "unwrap", &[ra]), fold(option, "unwrap", &[other]));
        }
        assert_ne!(fold(option, "unwrap", &[a]), fold(option, "unwrap", &[b]));
        assert_eq!(fold(result, "expect", &[ra, byte]), fold(result, "expect", &[rb, byte]));
        assert_ne!(fold(result, "expect", &[ra, byte]), fold(result, "expect", &[ra, word]));
        let unwrap = x.id(FnKey::Inst(x.u.core_path(&["option", "unwrap_failed"]).unwrap(), vec![]));
        let expect = x.id(FnKey::Inst(x.u.core_path(&["result", "unwrap_failed"]).unwrap(), vec![]));
        for t in [a, b, ra, rb, ma, raw, slice, word] {
            assert_eq!(x.calls("unwrap", vec![t]), vec![unwrap]);
            for err in [byte, word] {
                assert_eq!(x.calls("expect", vec![t, err]), vec![expect]);
            }
        }
        for name in ["view", "get", "last", "deref", "heap", "slot", "nonnull"] {
            for ty in [a, b, d, low, word, pinned, interior, unit, aligned] {
                assert!(x.calls(name, vec![ty]).is_empty(), "{name} should not allocate a wrapper slot");
            }
        }
        assert!(!x.calls("pointers", vec![]).is_empty());
        std::mem::forget(x.u);
    }

    /// Types of one size and alignment still differ in identity, drop, register class and niche.
    #[test]
    fn identity_drop_and_value_abi_keep_their_own_slots() {
        isolated_test!(identity_drop_and_value_abi_keep_their_own_slots);
        let x = Fixture::new("identity", false);
        let u = &x.u;
        let tys = &u.tcx.tys;
        let (a, d) = (x.ty("PodA"), x.ty("HasDrop"));
        let pairs = [(a, x.ty("PodB")), (a, d), (tys.u64_, tys.prim(Prim::F64)), (tys.u8_, tys.bool_), (tys.u32_, tys.char_)];
        let type_id = u.core_path(&["any", "TypeId"]).unwrap();
        let of = (0..u.prog.defs.len()).map(|i| DefId(i as u32)).find(|&m| {
            let def = u.prog.def(m);
            def.krate == u.core_crate && def.kind == DefKind::AssocFn && u.prog.name(m) == "of"
                && u.tcx.impl_self(&u.prog, def.parent).is_some_and(|s| matches!(tys.kind(s), TyKind::Adt(ad, ..) if *ad == type_id))
        }).expect("TypeId::of");
        let by_type = [of, u.core_path(&["any", "type_name"]).unwrap(), u.core_path(&["mem", "needs_drop"]).unwrap()];
        let vec = u.core_path(&["vec", "Vec"]).unwrap();
        let [option, manual] = [LangItem::Option, LangItem::ManuallyDrop].map(|l| u.tcx.lang_items.get(l).unwrap());
        for (s, t) in pairs {
            let (ls, lt) = (u.layout_of(s), u.layout_of(t));
            assert_eq!((ls.size, ls.align), (lt.size, lt.align));
            for def in by_type {
                assert_ne!(x.id(FnKey::Inst(def, vec![s])), x.id(FnKey::Inst(def, vec![t])), "{}", u.prog.name(def));
            }
            // The value itself is passed, returned or tested for its niche.
            for t in [s, t] {
                for (adt, name, args) in [(vec, "push", vec![t, x.global()]), (vec, "pop", vec![t, x.global()]), (option, "unwrap", vec![t]),
                    (option, "take", vec![t]), (option, "is_some", vec![t]), (manual, "take", vec![t])] {
                    let receiver = x.adt(adt, &args);
                    assert_eq!(buffer_args(u, &[], tys.kind(receiver), name, &args), None, "{name}");
                }
            }
        }
        // Code that can drop an element stays the type's own.
        for name in ["with_capacity", "from_raw_parts"] {
            assert_eq!(buffer_args(u, &[], tys.kind(x.adt(vec, &[d, x.global()])), name, &[d]), None, "{name}");
        }
        assert!(x.glue(d) != x.glue(a) && x.vec_drop(d) != x.vec_drop(a) && x.box_drop(d) != x.box_drop(a));
        std::mem::forget(x.u);
    }

    #[test]
    fn combinator_literals_need_neither_calls_nor_closure_slots() {
        isolated_test!(combinator_literals_need_neither_calls_nor_closure_slots);
        let mut x = Fixture::new("core_closures", false);
        let mut wrappers = Vec::new();
        for name in ["mapped", "mapped_result", "predicate", "located", "found", "reduced"] {
            let from = x.u.fns.len();
            let calls = x.calls(name, vec![]);
            let slots = (from..x.u.fns.len()).filter(|&i| matches!(x.u.fns[i].key(), FnKey::Closure(..))).count();
            if slots != 0 || !calls.is_empty() { wrappers.push((name, calls, slots)); }
        }
        assert!(wrappers.is_empty(), "{wrappers:?}");
        let named = x.calls("use_named", vec![]);
        assert!(matches!(x.u.fns[named[0] as usize].key(), FnKey::Inst(d, _) if x.u.prog.name(*d) == "map"));
        std::mem::forget(x.u);
    }

    #[test]
    fn counted_loops_do_not_allocate_iterator_slots() {
        isolated_test!(counted_loops_do_not_allocate_iterator_slots);
        let mut x = Fixture::new("core_loops", false);
        let mut wrappers = Vec::new();
        for name in ["range", "inclusive", "values", "indexed", "update", "zero_sized", "cloned", "pairs"] {
            for id in x.calls(name, vec![]) {
                match x.u.fns[id as usize].key() {
                    FnKey::Inst(d, _) => wrappers.push((name, x.u.prog.name(*d).to_string())),
                    _ => panic!("{name} has a shim"),
                }
            }
        }
        assert!(wrappers.is_empty(), "{wrappers:?}");
        std::mem::forget(x.u);
    }

    #[test]
    fn primitive_methods_and_builtin_derives_are_direct() {
        isolated_test!(primitive_methods_and_builtin_derives_are_direct);
        let mut x = Fixture::new("core_scalars", false);
        let mut wrappers = Vec::new();
        for name in ["small", "large", "saturate", "ascii", "discard", "zero", "duplicate", "equal"] {
            let calls = x.calls(name, vec![]);
            if !calls.is_empty() { wrappers.push((name, calls)); }
        }
        let exact = x.u.core_path(&["string", "exact_to_string"]).unwrap();
        let calls = x.body_calls(FnKey::Inst(exact, vec![x.ty("Plain")]));
        if !calls.is_empty() { wrappers.push(("exact_to_string", calls)); }
        assert!(wrappers.is_empty(), "{wrappers:?}");
        for (name, expected) in [("padded", "eq"), ("floats", "eq"), ("custom", "default"),
            ("hash_word", "write"), ("hash_override", "write_u64"), ("text", "from")] {
            let calls = x.calls(name, vec![]);
            assert_eq!(calls.len(), 1, "{name}");
            let FnKey::Inst(d, _) = x.u.fns[calls[0] as usize].key() else { panic!("{name}"); };
            assert_eq!(x.u.prog.name(*d), expected, "{name}");
        }
        std::mem::forget(x.u);
    }

    #[test]
    fn vec_only_calls_growth_and_bounds_failure() {
        isolated_test!(vec_only_calls_growth_and_bounds_failure);
        let mut x = Fixture::new("core_vec", false);
        for t in [x.u.tcx.tys.unit, x.ty("PodA"), x.u.tcx.tys.u64_] {
            for name in ["remove", "clear", "get", "sub"] {
                assert!(x.calls(name, vec![t]).is_empty(), "{name}");
            }
            for (name, callee) in [("append", "grow_one"), ("element", "panic_bounds")] {
                let calls = x.calls(name, vec![t]);
                assert_eq!(calls.len(), 1, "{name}");
                assert!(matches!(x.u.fns[calls[0] as usize].key(), FnKey::Inst(d, _) if x.u.prog.name(*d) == callee), "{name}");
            }
        }
        std::mem::forget(x.u);
    }

    #[test]
    fn core_try_only_calls_the_error_conversion() {
        isolated_test!(core_try_only_calls_the_error_conversion);
        let mut x = Fixture::new("core_try", false);
        let (word, byte) = (x.u.tcx.tys.u64_, x.u.tcx.tys.u8_);
        for t in [word, x.ty("PodA"), x.u.tcx.tys.unit] {
            for name in ["maybe", "or", "take", "borrow", "checked_option"] {
                assert!(x.calls(name, vec![t]).is_empty(), "{name}");
            }
            assert!(x.calls("fallible", vec![t, byte]).is_empty());
        }
        let calls = x.calls("convert", vec![]);
        assert_eq!(calls.len(), 1);
        assert!(matches!(x.u.fns[calls[0] as usize].key(), FnKey::Inst(d, _) if x.u.prog.name(*d) == "from"));
        std::mem::forget(x.u);
    }

    #[test]
    fn live_core_accessors_are_direct_and_user_methods_stay_nominal() {
        isolated_test!(live_core_accessors_are_direct_and_user_methods_stay_nominal);
        let mut x = Fixture::new("live-accessors", true);
        assert!(!x.u.cache_target_only);
        let word = x.u.tcx.tys.u64_;
        for name in ["view", "length", "arc_ptr", "rc_ptr", "cell", "pin", "manual", "init", "nonnull", "heap", "slot"] {
            assert!(x.calls(name, vec![word]).is_empty(), "{name}");
        }
        let local = x.calls("local_cell", vec![word]);
        assert_eq!(local.len(), 1);
        assert!(matches!(x.u.fns[local[0] as usize].key(), FnKey::Inst(d, _) if x.u.prog.def(*d).krate == x.krate));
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
        let mut out = [0u64; 7];
        // SAFETY: the entry takes this array by exclusive reference for the call.
        unsafe { crate::jit::call_jit(&mut *x.u, entry, &mut out as *mut [u64; 7] as u64) }.unwrap_or_else(|p| panic!("{}", p.message));
        assert_eq!(out, [16, 40, 30, 2, 0, 14, 2]);
        let folded = x.layout_new(x.ty("PodA"));
        let FnKey::Inst(d, _) = *x.u.fns[folded as usize].key() else { unreachable!() };
        for name in ["PodA", "PodB"] {
            let key = FnKey::Inst(d, vec![x.ty(name)]);
            let id = x.u.fn_map.get(&key).expect("a reified address keeps its nominal slot");
            assert_ne!(id, folded);
            assert_eq!(id, crate::owner::call(crate::owner::Class::Program, || x.u.fn_id_for_stored_link(key)));
        }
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
