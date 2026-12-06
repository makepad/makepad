// ported from N:rustc_borrowck/src/renumber.rs @8d1a764
use super::infer_ctxt::BorrowckInferCtxt;
use super::region_infer::NllRegionVariableOrigin;
use crate::mir::visit::MutVisitor;
use crate::mir::{Body, Location, Region};
use crate::program::Sym;
use crate::types::{RegionKind, TyId};

/// Replaces all free regions appearing in the MIR with fresh inference variables.
pub fn renumber_mir(infcx: &BorrowckInferCtxt<'_>, body: &mut Body, promoted: &mut [Body]) {
    let mut renumberer = RegionRenumberer { infcx };
    for body in promoted.iter_mut() { renumberer.visit_body(body); }
    renumberer.visit_body(body);
}

/// The fields are used only for debugging output. Relax's MIR visitor carries no
/// TyContext payload, so `TyContext` names the type position kind only.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum RegionCtxt {
    Location(Location),
    TyContext,
    Free(Sym),
    LateBound(Sym),
    Existential(Option<Sym>),
    Placeholder(Sym),
    Unknown,
}

impl RegionCtxt {
    /// Used to determine the representative of a component in the strongly connected
    /// constraint graph.
    pub fn preference_value(self) -> usize {
        match self {
            RegionCtxt::Unknown => 1,
            RegionCtxt::Existential(None) => 2,
            RegionCtxt::Existential(Some(_)) | RegionCtxt::Free(_) => 2,
            RegionCtxt::Location(_) => 3,
            RegionCtxt::TyContext => 4,
            _ => 5,
        }
    }
}

pub struct RegionRenumberer<'a, 'tcx> { pub infcx: &'a BorrowckInferCtxt<'tcx> }

impl RegionRenumberer<'_, '_> {
    /// Replaces all regions appearing in `value` with fresh inference variables.
    pub fn renumber_regions(&mut self, value: TyId, region_ctxt_fn: impl Fn() -> RegionCtxt) -> TyId {
        let origin = NllRegionVariableOrigin::Existential;
        let infcx = self.infcx;
        let tys = &infcx.tcx.tys;
        tys.map_regions(value, &|region, depth| match tys.region_kind(region) {
            RegionKind::ReBound(debruijn, _) if debruijn < depth => region,
            _ => infcx.next_nll_region_var(origin, &region_ctxt_fn),
        }, 0)
    }
}

impl MutVisitor for RegionRenumberer<'_, '_> {
    fn visit_type_region(&mut self, region: &mut crate::types::RegionId) {
        *region = self.infcx.next_nll_region_var(NllRegionVariableOrigin::Existential, || RegionCtxt::TyContext);
    }
    fn visit_type_const(&mut self, ct: &mut crate::consts::Const) {
        let ty = self.infcx.tcx.tys.intern(crate::types::TyKind::Const(*ct));
        let ty = self.renumber_regions(ty, || RegionCtxt::TyContext);
        let crate::types::TyKind::Const(value) = self.infcx.tcx.tys.kind(ty) else { unreachable!() };
        *ct = *value;
    }
    fn visit_ty(&mut self, ty: &mut TyId) {
        *ty = self.renumber_regions(*ty, || RegionCtxt::TyContext);
    }
    fn visit_region(&mut self, region: &mut Region) {
        // MIR `Ref` regions are body-local slots, not interned RegionIds: the fresh
        // variable's index is handed over explicitly.
        let r = self.infcx.next_nll_region_var(NllRegionVariableOrigin::Existential, || RegionCtxt::Unknown);
        let RegionKind::ReVar(vid) = self.infcx.tcx.tys.region_kind(r) else { unreachable!() };
        *region = Region(vid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mir::place_table::fixture;
    use crate::mir::transform::fixtures::{assign, block, body};
    use crate::mir::{BodyKind, FieldIdx, Local, Operand, PlaceElem, Rvalue, Statement, StatementKind, TerminatorKind};
    use crate::types::{RegionId, TyKind};

    /// Places share a `ProjId` while they are equal; renumbering gives each occurrence's field type its
    /// own region variable, so the occurrences part (each re-interned), and a ground projection keeps its id.
    #[test]
    fn renumber_preserves_distinct_region_vars_on_shared_proj_id() {
        let (prog, tcx) = crate::borrowck::type_check_tests::collect("#![no_std]\nfn f() {}");
        let f = (0..prog.defs.len() as u32).map(crate::program::DefId).find(|&d| prog.name(d) == "f").unwrap();
        let tys = &tcx.tys;
        let u8_ref = tys.intern(TyKind::Ref(false, tys.u8_, RegionId::ERASED));
        let (ref_tuple, u32_tuple) = (tys.intern(TyKind::Tuple(tys.mk_list(&[u8_ref]))), tys.intern(TyKind::Tuple(tys.mk_list(&[tys.u32_]))));
        // _3 = _1.0; _4 = _1.0; _5 = _2.0 with _1: (&'erased u8,), _2: (u32,)
        let shared = fixture::place(Local(1), &[PlaceElem::Field(FieldIdx(0), u8_ref)]);
        let ground = fixture::place(Local(2), &[PlaceElem::Field(FieldIdx(0), tys.u32_)]);
        let copy = |dst: u32, src| assign(crate::mir::Place::local(Local(dst)), Rvalue::Use(Operand::Copy(src)));
        let mut b = body(f, BodyKind::Fn, tys.unit, &[], &[ref_tuple, u32_tuple, u8_ref, u8_ref, tys.u32_],
            vec![block(vec![copy(3, shared), copy(4, shared), copy(5, ground)], TerminatorKind::Return)]);
        let before = b.projs.num_projections();
        let infcx = crate::borrowck::infer_ctxt::BorrowckInferCtxt::new(&tcx, &prog, f, f, &[]);
        renumber_mir(&infcx, &mut b, &mut []);
        let read = |s: &Statement| match &s.kind {
            StatementKind::Assign(_, Rvalue::Use(Operand::Copy(p))) => *p,
            other => panic!("{other:?}"),
        };
        let stmts = &b.basic_blocks[0].statements;
        let (a, c, g) = (read(&stmts[0]), read(&stmts[1]), read(&stmts[2]));
        let region = |p: crate::mir::Place| match b.projs.elems(p.proj) {
            [PlaceElem::Field(_, ty)] => match tys.kind(*ty) {
                TyKind::Ref(_, _, r) => tys.region_kind(*r),
                _ => panic!("the field type is a reference"),
            },
            other => panic!("{other:?}"),
        };
        let (ra, rc) = (region(a), region(c));
        assert!(matches!(ra, RegionKind::ReVar(_)) && matches!(rc, RegionKind::ReVar(_)), "field types renumbered: {ra:?} {rc:?}");
        assert_ne!(ra, rc, "each occurrence has its own region variable");
        assert!(a.proj != c.proj && a.proj != shared.proj && c.proj != shared.proj, "renumbered occurrences are re-interned apart");
        assert_eq!(g.proj, ground.proj, "a ground projection keeps its id");
        // append-only: every id made before renumbering still names what it named
        assert_eq!(b.projs.elems(shared.proj), [PlaceElem::Field(FieldIdx(0), u8_ref)]);
        assert_eq!(b.projs.num_projections(), before + 2, "one new projection per renumbered occurrence");
    }
}
