// ported from N:rustc_infer/src/infer/outlives/verify.rs @8d1a764
// ported from N:rustc_infer/src/infer/region_constraints/mod.rs @8d1a764
use super::components::{self, Component};
use super::test_type_match;
use crate::next_solver::{Predicate, PredicateKind, ClauseKind};
use crate::program::Program;
use crate::tcx::Tcx;
use crate::typeck::ThinVec;
use crate::types::{RegionId, RegionKind, TyId, TyKind};

/// `R`: how the bound names a region it is outlived by, a `RegionId` here and a region variable in
/// the borrow checker (region_infer). `IfEq` is the clause `ty: bound` under its own binder.
#[derive(Clone, Debug)]
pub enum VerifyBound<R = RegionId> { IfEq { ty: TyId, bound: RegionId }, OutlivedBy(R), IsEmpty, AnyBound(Bounds<R>), AllBounds(Bounds<R>) }
const _: () = assert!(std::mem::size_of::<VerifyBound<RegionId>>() <= 24 && std::mem::size_of::<VerifyBound<crate::borrowck::constraints::RegionVid>>() <= 24);

/// The members of an `AnyBound` or `AllBounds`, in order. Up to two `OutlivedBy` (nearly every
/// list) are held in place; any other list is one heap block.
#[derive(Clone, Debug)]
pub struct Bounds<R>(BoundList<R>);
#[derive(Clone, Debug)]
enum BoundList<R> { Empty, One(R), Two([R; 2]), Many(ThinVec<VerifyBound<R>>) }
impl<R: Copy> Bounds<R> {
    pub const fn new() -> Self { Self(BoundList::Empty) }
    pub fn is_empty(&self) -> bool { matches!(self.0, BoundList::Empty) }
    pub fn push(&mut self, bound: VerifyBound<R>) {
        self.0 = match (std::mem::replace(&mut self.0, BoundList::Empty), bound) {
            (BoundList::Empty, VerifyBound::OutlivedBy(r)) => BoundList::One(r),
            (BoundList::One(first), VerifyBound::OutlivedBy(r)) => BoundList::Two([first, r]),
            (BoundList::Many(mut list), bound) => { list.push(bound); BoundList::Many(list) }
            (inline, bound) => {
                let mut list = ThinVec::with_capacity(3);
                match inline {
                    BoundList::One(r) => list.push(VerifyBound::OutlivedBy(r)),
                    BoundList::Two(rs) => list.extend(rs.map(VerifyBound::OutlivedBy)),
                    BoundList::Empty | BoundList::Many(_) => {}
                }
                list.push(bound);
                BoundList::Many(list)
            }
        };
    }
    /// Whether `f` holds for a member, asked in order up to the first that does.
    pub fn any(&self, mut f: impl FnMut(&VerifyBound<R>) -> bool) -> bool {
        match &self.0 {
            BoundList::Empty => false,
            BoundList::One(r) => f(&VerifyBound::OutlivedBy(*r)),
            BoundList::Two(rs) => rs.iter().any(|&r| f(&VerifyBound::OutlivedBy(r))),
            BoundList::Many(list) => list.iter().any(f),
        }
    }
    /// Whether `f` holds for every member, asked in order up to the first it does not hold for.
    pub fn all(&self, mut f: impl FnMut(&VerifyBound<R>) -> bool) -> bool { !self.any(|b| !f(b)) }
    pub fn for_each(&self, mut f: impl FnMut(&VerifyBound<R>)) { self.any(|b| { f(b); false }); }
    /// The only member, or the list again.
    fn into_only(self) -> Result<VerifyBound<R>, Self> {
        match self.0 {
            BoundList::One(r) => Ok(VerifyBound::OutlivedBy(r)),
            BoundList::Many(mut list) if list.len() == 1 => Ok(list.remove(0)),
            list => Err(Self(list)),
        }
    }
}
impl<R: Copy> FromIterator<VerifyBound<R>> for Bounds<R> {
    fn from_iter<I: IntoIterator<Item = VerifyBound<R>>>(bounds: I) -> Self {
        let mut out = Self::new();
        for bound in bounds { out.push(bound); }
        out
    }
}
impl VerifyBound {
    fn must_hold(&self, tys: &crate::types::Types) -> bool {
        match self {
            Self::OutlivedBy(r) => tys.region_kind(*r) == RegionKind::ReStatic,
            Self::AnyBound(bounds) => bounds.any(|b| b.must_hold(tys)),
            Self::AllBounds(bounds) => bounds.all(|b| b.must_hold(tys)),
            Self::IfEq { .. } | Self::IsEmpty => false,
        }
    }
    fn cannot_hold(&self) -> bool {
        match self {
            Self::AnyBound(bounds) => bounds.all(Self::cannot_hold),
            Self::AllBounds(bounds) => bounds.any(Self::cannot_hold),
            Self::IfEq { .. } | Self::IsEmpty | Self::OutlivedBy(_) => false,
        }
    }
    fn or(self, tys: &crate::types::Types, other: Self) -> Self {
        if self.must_hold(tys) || other.cannot_hold() { return self; }
        if other.must_hold(tys) || self.cannot_hold() { return other; }
        // (one list: an alternative that is itself a list of alternatives adds its members)
        let mut bounds = match self { Self::AnyBound(bounds) => bounds, bound => Bounds::from_iter([bound]) };
        match other { Self::AnyBound(more) => more.for_each(|b| bounds.push(b.clone())), bound => bounds.push(bound) }
        Self::AnyBound(bounds)
    }
}
#[derive(Clone, Debug)]
pub struct Verify { pub ty: TyId, pub region: RegionId, pub bound: VerifyBound, pub span: u32 }
/// An alias type is rigid or not by how it was produced (Relax's solver marks the aliases it could not normalize);
/// rustc's types do not say so, and two spellings of one alias are the same type.
pub(crate) fn forget_rigidity(tys: &crate::types::Types, t: TyId) -> TyId {
    struct Forget;
    impl crate::types::fold::TypeFolder for Forget {
        fn fold_ty(&mut self, tys: &crate::types::Types, t: TyId, depth: u32) -> TyId {
            let t = crate::types::fold::super_fold_ty(tys, t, self, depth);
            match tys.kind(t) {
                TyKind::Alias(crate::consts::IsRigid::Yes, a) => tys.intern(TyKind::Alias(crate::consts::IsRigid::No, *a)),
                _ => t,
            }
        }
    }
    crate::types::fold::TypeFolder::fold_ty(&mut Forget, tys, t, 0)
}
pub struct VerifyBoundCx<'a> {
    pub tcx: &'a Tcx, pub prog: &'a Program,
    pub region_bound_pairs: &'a [(TyId, RegionId)], pub implicit_region_bound: Option<RegionId>, pub caller_bounds: &'a [Predicate],
}
impl VerifyBoundCx<'_> {
    pub fn param_or_placeholder_bound(&self, ty: TyId) -> VerifyBound {
        let mut bounds = Bounds::new();
        for p in self.declared_generic_bounds_from_env_for_erased_ty(ty) {
            let PredicateKind::Clause(ClauseKind::TypeOutlives(_, r)) = p.kind else { unreachable!() };
            if matches!(self.tcx.tys.region_kind(r), RegionKind::ReBound(..)) { return VerifyBound::AllBounds(Bounds::new()); }
            bounds.push(VerifyBound::OutlivedBy(r));
        }
        if let Some(r) = self.implicit_region_bound { bounds.push(VerifyBound::OutlivedBy(r)); }
        if bounds.is_empty() { return VerifyBound::IsEmpty; }
        bounds.into_only().unwrap_or_else(VerifyBound::AnyBound)
    }
    pub fn approx_declared_bounds_from_env(&self, ty: TyId) -> Vec<Predicate> {
        self.declared_generic_bounds_from_env_for_erased_ty(self.tcx.tys.erase_regions(ty))
    }
    fn declared_generic_bounds_from_env_for_erased_ty(&self, erased: TyId) -> Vec<Predicate> {
        let mut bounds = Vec::new();
        for p in self.caller_bounds { if test_type_match::can_match_erased_ty(self.tcx, self.prog, p, erased) { bounds.push(p.clone()); } }
        let erased = forget_rigidity(&self.tcx.tys, erased);
        for &(ty, r) in self.region_bound_pairs {
            if forget_rigidity(&self.tcx.tys, self.tcx.tys.erase_regions(ty)) == erased { bounds.push(Predicate::dummy(PredicateKind::Clause(ClauseKind::TypeOutlives(ty, r)))); }
        }
        bounds
    }
    pub fn declared_bounds_from_definition(&self, ty: TyId) -> Vec<RegionId> {
        let TyKind::Alias(_, alias) = self.tcx.tys.kind(ty) else { unreachable!() };
        let def = alias.kind.def_id();
        let args = self.tcx.complete_args(self.prog, def, self.tcx.tys.list(alias.args), alias.regions);
        let mut out = Vec::new();
        for p in self.tcx.item_bounds(self.prog, def) {
            let p = self.tcx.instantiate_predicate(self.prog, def, &args, &p);
            if !!p.has_bound_vars(&self.tcx.tys) { continue; }
            if let PredicateKind::Clause(ClauseKind::TypeOutlives(subject, r)) = p.kind {
                if let TyKind::Alias(_, subject) = self.tcx.tys.kind(subject) {
                    if subject == alias { out.push(r); }
                }
            }
        }
        out
    }
    pub fn alias_bound(&self, ty: TyId) -> VerifyBound {
        let mut env_bounds = Bounds::new();
        for p in self.approx_declared_bounds_from_env(ty) {
            let PredicateKind::Clause(ClauseKind::TypeOutlives(t, r)) = p.kind else { unreachable!() };
            // (an exact match compares the alias itself, not its interned type: rigidity is not identity)
            let exact = matches!((self.tcx.tys.kind(t), self.tcx.tys.kind(ty)), (TyKind::Alias(_, a), TyKind::Alias(_, b)) if a == b);
            if !p.has_bound_vars(&self.tcx.tys) && exact { env_bounds.push(VerifyBound::OutlivedBy(r)); }
            else { env_bounds.push(VerifyBound::IfEq { ty: t, bound: r }); }
        }
        for r in self.declared_bounds_from_definition(ty) { env_bounds.push(VerifyBound::OutlivedBy(r)); }
        let TyKind::Alias(_, alias) = self.tcx.tys.kind(ty) else { unreachable!() };
        let mut components = Vec::new();
        components::compute_alias_components_recursive(self.tcx, self.prog, alias, &mut components);
        VerifyBound::AnyBound(env_bounds).or(&self.tcx.tys, self.bound_from_components(&components))
    }
    fn bound_from_components(&self, components: &[Component]) -> VerifyBound {
        let mut bounds = Bounds::new();
        for component in components {
            let bound = match component {
                Component::Region(r) => VerifyBound::OutlivedBy(*r),
                Component::Param(t) | Component::Placeholder(t) => self.param_or_placeholder_bound(*t),
                Component::Alias(t) => self.alias_bound(*t),
                Component::EscapingAlias(cs) => self.bound_from_components(cs),
                Component::UnresolvedInferenceVariable(_) => VerifyBound::AnyBound(Bounds::new()),
            };
            if !bound.must_hold(&self.tcx.tys) { bounds.push(bound); }
        }
        bounds.into_only().unwrap_or_else(VerifyBound::AllBounds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type B = VerifyBound<u32>;
    fn members(bounds: &Bounds<u32>) -> Vec<String> {
        let mut out = Vec::new();
        bounds.for_each(|b| out.push(format!("{b:?}")));
        out
    }

    #[test]
    fn bounds_keep_their_members_in_order_and_two_regions_in_place() {
        // every list of up to five members, each a region, `IsEmpty` or a nested list
        let member = |kind: usize, i: usize| match kind {
            0 => B::OutlivedBy(i as u32), 1 => B::IsEmpty, _ => B::AllBounds(Bounds::from_iter([B::OutlivedBy(i as u32), B::IsEmpty])),
        };
        for len in 0..=5usize {
            for code in 0..3usize.pow(len as u32) {
                let list: Vec<B> = (0..len).map(|i| member(code / 3usize.pow(i as u32) % 3, i)).collect();
                let bounds: Bounds<u32> = list.iter().cloned().collect();
                let want: Vec<String> = list.iter().map(|b| format!("{b:?}")).collect();
                assert_eq!(members(&bounds), want);
                assert_eq!(members(&bounds.clone()), want);
                assert_eq!(bounds.is_empty(), len == 0);
                let inline = len <= 2 && list.iter().all(|b| matches!(b, B::OutlivedBy(_)));
                assert_eq!(!matches!(bounds.0, BoundList::Many(_)), inline);
                // `any` and `all` stop at the member that decides
                for stop in 0..=len {
                    let (mut seen, mut kept) = (0, 0);
                    assert_eq!(bounds.any(|_| { seen += 1; seen == stop + 1 }), stop < len);
                    assert_eq!(bounds.all(|_| { kept += 1; kept != stop + 1 }), stop >= len);
                    assert_eq!((seen, kept), ((stop + 1).min(len), (stop + 1).min(len)));
                }
                match bounds.into_only() {
                    Ok(only) => assert_eq!((len, format!("{only:?}")), (1, want[0].clone())),
                    Err(rest) => { assert_ne!(len, 1); assert_eq!(members(&rest), want); }
                }
            }
        }
    }

    #[test]
    fn alternatives_join_into_one_list() {
        let tcx = Tcx::new();
        let tys = &tcx.tys;
        let region = |i| VerifyBound::OutlivedBy(tys.intern_region(RegionKind::ReEarlyParam(i)));
        let any = |bs: Vec<VerifyBound>| VerifyBound::AnyBound(bs.into_iter().collect());
        let joined = |a: VerifyBound, b: VerifyBound| format!("{:?}", a.or(tys, b));
        assert_eq!(joined(any(vec![region(0)]), region(1)), format!("{:?}", any(vec![region(0), region(1)])));
        assert_eq!(joined(any(vec![region(0), region(1)]), any(vec![region(2), VerifyBound::IsEmpty])),
            format!("{:?}", any(vec![region(0), region(1), region(2), VerifyBound::IsEmpty])));
        // a requirement list stays one alternative
        let all = VerifyBound::AllBounds(Bounds::from_iter([region(1), region(2)]));
        assert_eq!(joined(region(0), all.clone()), format!("{:?}", any(vec![region(0), all])));
        // an alternative that cannot hold adds nothing; one that must hold is the answer
        assert_eq!(joined(any(vec![]), region(1)), format!("{:?}", region(1)));
        assert_eq!(joined(region(1), any(vec![])), format!("{:?}", region(1)));
        let holds = VerifyBound::OutlivedBy(tys.intern_region(RegionKind::ReStatic));
        assert_eq!(joined(region(1), holds.clone()), format!("{holds:?}"));
    }
}
