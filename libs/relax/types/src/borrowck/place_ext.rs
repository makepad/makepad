// ported from N:rustc_borrowck/src/place_ext.rs @8d1a764
use super::borrow_set::LocalsStateAtExit;
use crate::mir::{Body, Mutability, Place, PlaceElem, PlaceTy};
use crate::tcx::Tcx;
use crate::types::TyKind;

pub fn ignore_borrow(place: &Place, tcx: &Tcx, body: &Body, state: &LocalsStateAtExit) -> bool {
    let flags = body.local_decls.flags(place.local);
    if let LocalsStateAtExit::SomeAreInvalidated { has_storage_dead_or_moved } = state {
        if !has_storage_dead_or_moved.contains(place.local.0 as usize) && flags.mutability() == Mutability::Not {
            return true;
        }
    }
    // Only a Deref can make the borrow ignorable (O(1) flag test).
    if !body.arena.projs.is_indirect(place.proj) {
        return false;
    }
    let elems = body.arena.projs.elems(place.proj);
    for (i, elem) in elems.iter().enumerate() {
        if *elem == PlaceElem::Deref {
            let ty = elems[..i]
                .iter()
                .try_fold(PlaceTy::from_ty(body.local_decls.ty(place.local)), |ty, elem| ty.projection_ty(tcx, elem))
                .expect("invalid borrow place");
            match tcx.tys.kind(ty.ty) {
                TyKind::Ref(false, _, _) if i == 0 && flags.is_ref_to_thread_local() => {}
                TyKind::Ptr(..) | TyKind::Ref(false, _, _) => return true,
                _ => {}
            }
        }
    }
    false
}
