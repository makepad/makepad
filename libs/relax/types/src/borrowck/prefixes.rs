// ported from N:rustc_borrowck/src/prefixes.rs @8d1a764
// STOP: M0 lacks UnwrapUnsafeBinder and PhantomDeref projection variants.
use crate::mir::{Place, PlaceElem, ProjId, ProjTable};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrefixSet {
    All,
    Shallow,
}

/// Walks the place's projection prefixes through the projection table's parent links: no
/// allocation, each prefix an 8-byte `Place`.
pub struct Prefixes<'a> {
    projs: &'a ProjTable,
    local: crate::mir::Local,
    next: Option<ProjId>,
    kind: PrefixSet,
}

pub fn prefixes(projs: &ProjTable, place: Place, kind: PrefixSet) -> Prefixes<'_> {
    Prefixes { projs, local: place.local, next: Some(place.proj), kind }
}

impl Iterator for Prefixes<'_> {
    type Item = Place;
    fn next(&mut self) -> Option<Place> {
        let mut cur = self.next?;
        loop {
            let split = self.projs.split_last(cur);
            self.next = split.map(|(parent, _)| parent);
            match split.map(|(_, elem)| elem) {
                None | Some(PlaceElem::Field(..)) => {}
                Some(PlaceElem::Deref) => {
                    if self.kind == PrefixSet::Shallow {
                        self.next = None;
                    }
                }
                Some(PlaceElem::Subtype(_)) => panic!("Subtype is not supported in borrowck MIR"),
                Some(
                    PlaceElem::Index(_)
                    | PlaceElem::ConstantIndex { .. }
                    | PlaceElem::Subslice { .. }
                    | PlaceElem::Downcast(..)
                    | PlaceElem::OpaqueCast(_),
                ) => {
                    cur = self.next.expect("a projection element has a parent");
                    continue;
                }
            }
            return Some(Place { local: self.local, proj: cur });
        }
    }
}
