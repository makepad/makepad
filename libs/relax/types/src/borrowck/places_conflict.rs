// ported from N:rustc_borrowck/src/places_conflict.rs @8d1a764
// STOP: PhantomDeref and UnwrapUnsafeBinder rules need arch's MIR variants.
use crate::mir::{Body, BorrowKind, FakeBorrowKind, MutBorrowKind, Place, PlaceElem, PlaceTy};
use crate::tcx::Tcx;
use crate::types::{TyId, TyKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaceConflictBias {
    Overlap,
    NoOverlap,
}

// ported from N:rustc_borrowck/src/lib.rs @8d1a764 (check-loop vocabulary)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArtificialField {
    ArrayLength,
    FakeBorrow,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessDepth {
    Shallow(Option<ArtificialField>),
    Deep,
    Drop,
}
enum Overlap {
    Arbitrary,
    EqualOrDisjoint,
    Disjoint,
}

pub fn places_conflict(tcx: &Tcx, body: &Body, borrow_place: &Place, access_place: &Place, bias: PlaceConflictBias) -> bool {
    borrow_conflicts_with_place(
        tcx,
        body,
        borrow_place,
        BorrowKind::Mut { kind: MutBorrowKind::TwoPhaseBorrow },
        access_place,
        AccessDepth::Deep,
        bias,
    )
}

pub fn borrow_conflicts_with_place(
    tcx: &Tcx,
    body: &Body,
    borrow_place: &Place,
    borrow_kind: BorrowKind,
    access_place: &Place,
    access: AccessDepth,
    bias: PlaceConflictBias,
) -> bool {
    borrow_conflicts_with_elems(tcx, body, (borrow_place.local, body.arena.projs.elems(borrow_place.proj)), borrow_kind,
        (access_place.local, body.arena.projs.elems(access_place.proj)), access, bias)
}

/// `borrow_conflicts_with_place` for places given as their elements, which need not be interned
/// in the body (lib.rs `check_for_invalidation_at_exit`'s `*thread_local`, field-view parts).
pub fn borrow_conflicts_with_elems(
    tcx: &Tcx,
    body: &Body,
    (borrow_local, borrow_elems): (crate::mir::Local, &[PlaceElem]),
    borrow_kind: BorrowKind,
    (access_local, access_elems): (crate::mir::Local, &[PlaceElem]),
    access: AccessDepth,
    bias: PlaceConflictBias,
) -> bool {
    if borrow_local != access_local {
        return false;
    }
    if borrow_elems.is_empty() && access_elems.is_empty() {
        return true;
    }
    place_components_conflict(tcx, body, borrow_local, borrow_elems, borrow_kind, access_elems, access, bias)
}

fn place_components_conflict(
    tcx: &Tcx,
    body: &Body,
    borrow_local: crate::mir::Local,
    borrow_elems: &[PlaceElem],
    borrow_kind: BorrowKind,
    access_elems: &[PlaceElem],
    access: AccessDepth,
    bias: PlaceConflictBias,
) -> bool {
    use AccessDepth::*;
    use PlaceElem::*;
    // Like PlaceRef::ty in nightly, type only the prefixes the rule actually needs.
    // Typing a final subslice eagerly would require evaluating an unused array length.
    let base_ty = |len| {
        borrow_elems[..len]
            .iter()
            .try_fold(PlaceTy::from_ty(body.local_decls.ty(borrow_local)), |ty, elem| ty.projection_ty(tcx, elem))
            .expect("invalid borrow place")
            .ty
    };
    // Equal-or-disjoint projections are compared in lockstep; union overlap terminates early.
    for (i, (borrow_c, access_c)) in borrow_elems.iter().zip(access_elems).enumerate() {
        match place_projection_conflict(tcx, || base_ty(i), borrow_c, access_c, bias) {
            Overlap::Arbitrary => return true,
            Overlap::Disjoint => return false,
            Overlap::EqualOrDisjoint => {}
        }
    }
    for (i, elem) in borrow_elems.iter().enumerate().skip(access_elems.len()) {
        match (elem, tcx.tys.kind(base_ty(i)), access) {
            (_, _, Shallow(Some(ArtificialField::ArrayLength | ArtificialField::FakeBorrow))) => return false,
            (Deref, _, Shallow(None)) => return false,
            (Deref, TyKind::Ref(false, _, _), _) => panic!("tracking borrow behind shared reference"),
            (Deref, TyKind::Ref(true, _, _), Drop) => return false,
            (Field(..), TyKind::Adt(def, _, _), Drop) if tcx.adt_destructor(*def).is_some() => return true,
            (Subtype(_), _, _) => panic!("Subtype is not supported in borrowck MIR"),
            _ => {}
        }
    }
    !(borrow_kind == BorrowKind::Fake(FakeBorrowKind::Shallow) && borrow_elems.len() < access_elems.len())
}

fn place_projection_conflict(
    tcx: &Tcx,
    base_ty: impl FnOnce() -> TyId,
    pi1_elem: &PlaceElem,
    pi2_elem: &PlaceElem,
    bias: PlaceConflictBias,
) -> Overlap {
    use Overlap::*;
    use PlaceElem::*;
    match (pi1_elem, pi2_elem) {
        (Deref, Deref) | (OpaqueCast(_), OpaqueCast(_)) => EqualOrDisjoint,
        (Field(f1, _), Field(f2, _)) => {
            if f1 == f2 {
                EqualOrDisjoint
            } else if matches!(tcx.tys.kind(base_ty()), TyKind::Adt(def, _, _) if tcx.adts[def].is_union()) {
                Arbitrary
            } else {
                Disjoint
            }
        }
        (Downcast(_, v1), Downcast(_, v2)) => {
            if v1 == v2 {
                EqualOrDisjoint
            } else {
                Disjoint
            }
        }
        (Index(_), Index(_) | ConstantIndex { .. } | Subslice { .. }) | (ConstantIndex { .. } | Subslice { .. }, Index(_)) => {
            if bias == PlaceConflictBias::Overlap {
                EqualOrDisjoint
            } else {
                Disjoint
            }
        }
        (ConstantIndex { offset: o1, min_length: m1, from_end: e1 }, ConstantIndex { offset: o2, min_length: m2, from_end: e2 }) if e1 == e2 => {
            if o1.get(*m1) == o2.get(*m2) {
                EqualOrDisjoint
            } else {
                Disjoint
            }
        }
        (
            ConstantIndex { offset: begin, min_length: begin_len, from_end: false },
            ConstantIndex { offset: end, min_length: end_len, from_end: true },
        )
        | (
            ConstantIndex { offset: end, min_length: end_len, from_end: true },
            ConstantIndex { offset: begin, min_length: begin_len, from_end: false },
        ) => {
            if begin.get(*begin_len) >= begin_len.max(end_len) - end.get(*end_len) {
                EqualOrDisjoint
            } else {
                Disjoint
            }
        }
        (ConstantIndex { offset, min_length, from_end: false }, Subslice { from, to, from_end: false })
        | (Subslice { from, to, from_end: false }, ConstantIndex { offset, min_length, from_end: false }) => {
            if (from.get(*to)..*to).contains(&offset.get(*min_length)) {
                EqualOrDisjoint
            } else {
                Disjoint
            }
        }
        (ConstantIndex { offset, min_length, from_end: false }, Subslice { from, to, .. })
        | (Subslice { from, to, .. }, ConstantIndex { offset, min_length, from_end: false }) => {
            if offset.get(*min_length) >= from.get(*to) {
                EqualOrDisjoint
            } else {
                Disjoint
            }
        }
        (ConstantIndex { offset, min_length, from_end: true }, Subslice { to, from_end: true, .. })
        | (Subslice { to, from_end: true, .. }, ConstantIndex { offset, min_length, from_end: true }) => {
            if offset.get(*min_length) > *to {
                EqualOrDisjoint
            } else {
                Disjoint
            }
        }
        (Subslice { from: f1, to: t1, from_end: false }, Subslice { from: f2, to: t2, from_end: false }) => {
            if f2.get(*t2) >= *t1 || f1.get(*t1) >= *t2 {
                Disjoint
            } else {
                EqualOrDisjoint
            }
        }
        (Subslice { .. }, Subslice { .. }) => EqualOrDisjoint,
        _ => panic!("mismatched or unsupported projections: {pi1_elem:?} and {pi2_elem:?}"),
    }
}
