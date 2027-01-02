// ported from N:rustc_middle/src/ty/inhabitedness/mod.rs @8d1a764
// ported from N:rustc_middle/src/ty/inhabitedness/inhabited_predicate.rs @8d1a764
use crate::borrowck::infer_ctxt::BorrowckInferCtxt;
use crate::types::{TyId, TyKind, AliasTyKind};

/// rustc's `inhabited_predicate(ty).apply_ignore_module(..)`, the only form borrowck asks for,
/// answered while walking the type: the predicate is never built as a tree, and the walk ends at
/// the member that decides. Privacy is ignored and opaque types are not revealed
/// (inhabited_predicate.rs:74-80).
pub(crate) fn inhabited_ignore_module(cx: &BorrowckInferCtxt<'_>, ty: TyId) -> bool {
    inhabited(cx, ty, &mut Vec::new(), &mut Vec::new())
}

/// `storage`: the ADTs `ty` is a field of. `generics`: the generic types being evaluated.
fn inhabited(cx: &BorrowckInferCtxt<'_>, ty: TyId, storage: &mut Vec<TyId>, generics: &mut Vec<TyId>) -> bool {
    if storage.contains(&ty) { return true; } // Invalid recursive storage is diagnosed by representability.
    let tys = &cx.tcx.tys;
    match tys.kind(ty) {
        TyKind::Never => false,
        _ if is_generic(cx, ty) => generic_inhabited(cx, ty, generics),
        TyKind::Adt(def, args, rs) => {
            let adt = &cx.tcx.adts[def];
            if adt.is_union() || (adt.is_variant_list_non_exhaustive() && cx.prog.def(*def).krate != cx.prog.def(cx.root_def_id).krate) { return true; }
            if adt.variants.iter().any(|v| v.fields.is_empty()) { return true; }
            let args = cx.tcx.complete_args(cx.prog, *def, tys.list(*args), *rs);
            storage.push(ty);
            let result = adt.variants.iter().any(|v| v.fields.iter().all(|f| inhabited(cx, cx.tcx.instantiate_ty(cx.prog, *def, &args, f.ty), storage, generics)));
            storage.pop();
            result
        }
        TyKind::Tuple(ts) => tys.list(*ts).iter().all(|&t| inhabited(cx, t, storage, generics)),
        // (an array of unknown length may be empty)
        TyKind::Array(t, n) => n.try_to_target_usize(tys).is_none_or(|n| n == 0) || inhabited(cx, *t, storage, generics),
        _ => true,
    }
}

/// rustc's `InhabitedPredicate::GenericType`: a type whose answer waits for its normalization.
fn is_generic(cx: &BorrowckInferCtxt<'_>, ty: TyId) -> bool {
    match cx.tcx.tys.kind(ty) {
        TyKind::Param(_) => true,
        TyKind::Alias(_, a) => !matches!(a.kind, AliasTyKind::Opaque { .. }),
        _ => false,
    }
}

fn generic_inhabited(cx: &BorrowckInferCtxt<'_>, ty: TyId, generics: &mut Vec<TyId>) -> bool {
    if generics.contains(&ty) { return true; }
    let env = crate::tcx::TypingEnv { limit: cx.infcx.recursion_limit, mode: cx.typing_mode.get(), param_env: cx.param_env_id() };
    let normalized = cx.tcx.try_normalize_erasing_regions(cx.prog, env, ty).unwrap_or(ty);
    // still generic, itself or as the element of a nonempty array: nothing says it is uninhabited
    let mut element = normalized;
    while let TyKind::Array(t, n) = cx.tcx.tys.kind(element) {
        if n.try_to_target_usize(&cx.tcx.tys).is_none_or(|n| n == 0) { return true; }
        element = *t;
    }
    if is_generic(cx, element) { return true; }
    generics.push(ty);
    let result = inhabited(cx, element, &mut Vec::new(), generics);
    generics.pop();
    result
}
