// ported from N:rustc_borrowck/src/constraints/mod.rs @8d1a764
// ConstraintCategory/ReturnConstraint/AnnotationSource: N:rustc_middle/src/mir/query.rs:98-173 @8d1a764
pub mod graph;
use crate::mir::FieldIdx;
use crate::program::DefId;
use crate::types::TyId;
pub type RegionVid = u32;
pub type ConstraintSccIndex = u32;
pub type OutlivesConstraintIndex = u32;

/// Sentinel for `Locations::All` in `OutlivesEdge::loc`.
pub const LOC_ALL: u32 = u32::MAX;

/// The hot part of an outlives constraint: 12 bytes, 4-byte aligned. Graph builds, SCCs,
/// reachability and Polonius read only these; the blame beside them is read on errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutlivesEdge {
    pub sup: RegionVid,
    pub sub: RegionVid,
    /// Dense MIR point index, or `LOC_ALL` for `Locations::All`.
    pub loc: u32,
}
const _: () = assert!(std::mem::size_of::<OutlivesEdge>() == 12);
const _: () = assert!(std::mem::size_of::<RegionVid>() == 4);
const _: () = assert!(std::mem::size_of::<ConstraintSccIndex>() == 4);
const _: () = assert!(std::mem::size_of::<OutlivesConstraintIndex>() == 4);
impl OutlivesEdge {
    #[inline]
    pub fn location(self) -> Option<usize> { (self.loc != LOC_ALL).then_some(self.loc as usize) }
    #[inline]
    pub fn pack_loc(location: Option<usize>) -> u32 {
        match location {
            None => LOC_ALL,
            Some(p) => { assert!(p < LOC_ALL as usize, "MIR point exceeds u32::MAX - 1"); p as u32 }
        }
    }
}
/// The cold part of an outlives constraint, read only for blame and closure requirements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstraintBlame {
    pub span: crate::mir::Span,
    pub category: ConstraintCategory,
    pub from_closure: bool,
}

/// Order of declaration follows nightly; blame priority is `interest`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConstraintCategory {
    Return(ReturnConstraint), Yield, UseAsConst, UseAsStatic, TypeAnnotation(AnnotationSource),
    /// `unsize_to` has its region variables erased (ReErased).
    Cast { is_raw_ptr_dyn_type_cast: bool, is_implicit_coercion: bool, unsize_to: Option<TyId> },
    /// The callee's region-erased function type, when available.
    CallArgument(Option<TyId>), CopyBound, SizedBound, Assignment, Usage, OpaqueType,
    ClosureUpvar(FieldIdx), Predicate(crate::mir::Span, DefId),
    Boring, BoringNoLocation, Internal, OutlivesUnnameablePlaceholder(RegionVid),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReturnConstraint { Normal, ClosureUpvar(FieldIdx) }
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnnotationSource { Ascription, Declaration, OpaqueCast, GenericArg }
impl ConstraintCategory {
    /// N:region_infer/region_context.rs:700-753. The unsizing-cast case (interest 1)
    /// depends on the blamed path and `'static`; best_blame_constraint applies it.
    pub fn interest(self) -> u8 {
        match self {
            Self::Return(_) => 0,
            Self::Yield | Self::UseAsConst | Self::UseAsStatic
            | Self::TypeAnnotation(AnnotationSource::Ascription | AnnotationSource::Declaration | AnnotationSource::OpaqueCast)
            | Self::Cast { .. } | Self::CallArgument(_) | Self::CopyBound | Self::SizedBound
            | Self::Assignment | Self::Usage | Self::ClosureUpvar(_) => 2,
            Self::TypeAnnotation(AnnotationSource::GenericArg) => 3,
            Self::Predicate(..) | Self::OpaqueType => 4, Self::Boring => 5,
            Self::BoringNoLocation => 6, Self::Internal => 7,
            Self::OutlivesUnnameablePlaceholder(_) => 8,
        }
    }
}
/// `location` is the dense point of nightly's `Locations::Single`; `None` is `Locations::All`.
/// The span is file-qualified (the MIR span of the location, or of the annotation).
#[derive(Clone, Copy, Debug)]
pub struct OutlivesConstraint {
    pub sup: RegionVid,
    pub sub: RegionVid,
    pub location: Option<usize>,
    pub span: crate::mir::Span,
    pub category: ConstraintCategory,
    /// Whether this constraint was propagated from a closure or coroutine body.
    pub from_closure: bool,
}
/// Structure of arrays: `edges[i]` and `blame[i]` are constraint `i`; the two always have
/// the same length.
#[derive(Clone, Debug, Default)]
pub struct OutlivesConstraintSet {
    pub edges: Vec<OutlivesEdge>,
    pub blame: Vec<ConstraintBlame>,
}
impl OutlivesConstraintSet {
    #[inline] pub fn len(&self) -> usize { self.edges.len() }
    #[inline] pub fn is_empty(&self) -> bool { self.edges.is_empty() }
    #[inline]
    pub fn push(&mut self, c: OutlivesConstraint) {
        if c.sup != c.sub {
            self.edges.push(OutlivesEdge { sup: c.sup, sub: c.sub, loc: OutlivesEdge::pack_loc(c.location) });
            self.blame.push(ConstraintBlame { span: c.span, category: c.category, from_closure: c.from_closure });
        }
    }
    #[inline]
    pub fn push_parts(&mut self, edge: OutlivesEdge, blame: ConstraintBlame) {
        if edge.sup != edge.sub {
            self.edges.push(edge);
            self.blame.push(blame);
        }
    }
    #[inline]
    pub fn get(&self, idx: usize) -> OutlivesConstraint { join(self.edges[idx], self.blame[idx]) }
    /// Cold: zips `edges` and `blame` (diagnostics, promoted transfer, tests).
    pub fn iter(&self) -> impl ExactSizeIterator<Item = OutlivesConstraint> + '_ {
        self.edges.iter().zip(&self.blame).map(|(&e, &b)| join(e, b))
    }
    pub fn split_off(&mut self, at: usize) -> Self {
        Self { edges: self.edges.split_off(at), blame: self.blame.split_off(at) }
    }
    pub fn extend_from_set(&mut self, other: Self) {
        debug_assert_eq!(other.edges.len(), other.blame.len());
        self.edges.extend(other.edges);
        self.blame.extend(other.blame);
    }
    /// Marks the constraints from `from` on as propagated from a closure; `edges` is untouched.
    pub fn mark_from_closure(&mut self, from: usize) {
        for b in &mut self.blame[from..] { b.from_closure = true; }
    }
    pub fn graph(&self, num_region_vars: usize) -> graph::ConstraintGraph {
        graph::ConstraintGraph::new(self, num_region_vars, false)
    }
    pub fn reverse_graph(&self, num_region_vars: usize) -> graph::ConstraintGraph {
        graph::ConstraintGraph::new(self, num_region_vars, true)
    }
}
#[inline]
fn join(e: OutlivesEdge, b: ConstraintBlame) -> OutlivesConstraint {
    OutlivesConstraint { sup: e.sup, sub: e.sub, location: e.location(), span: b.span, category: b.category, from_closure: b.from_closure }
}

/// BIR span (lo/hi within the body's file); constraint spans are `mir::Span`.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq, Hash)]
pub struct Span { pub lo: u32, pub hi: u32 }

#[cfg(test)]
#[test]
fn outlives_edge_is_12_bytes() {
    use std::mem::size_of;
    assert_eq!(size_of::<OutlivesEdge>(), 12, "hot edge");
    assert_eq!((size_of::<RegionVid>(), size_of::<ConstraintSccIndex>(), size_of::<OutlivesConstraintIndex>()), (4, 4, 4), "u32 indices");
    let c = |sup, sub, location: Option<usize>, i: u32| OutlivesConstraint { sup, sub, location,
        span: crate::mir::Span { file: 1, lo: i, hi: i + 1 }, category: if i % 2 == 0 { ConstraintCategory::Usage } else { ConstraintCategory::Assignment },
        from_closure: false };
    let lockstep = |s: &OutlivesConstraintSet| assert_eq!(s.edges.len(), s.blame.len(), "edges and blame in lockstep");
    let mut set = OutlivesConstraintSet::default();
    let given = [c(1, 2, Some(0), 0), c(3, 3, Some(1), 1), c(2, 3, None, 2), c(4, 1, Some(LOC_ALL as usize - 1), 3), c(5, 5, None, 4), c(0, 4, None, 5)];
    for g in given { set.push(g); }
    lockstep(&set);
    // `push` drops the self-loops; `None` is `LOC_ALL` and back, the largest point is kept.
    let kept: Vec<_> = given.iter().filter(|g| g.sup != g.sub).collect();
    assert_eq!(set.len(), kept.len());
    assert_eq!(set.edges[1].loc, LOC_ALL);
    assert_eq!(set.edges[2].location(), Some(LOC_ALL as usize - 1));
    let fields = |c: &OutlivesConstraint| (c.sup, c.sub, c.location, c.span, c.category, c.from_closure);
    assert_eq!(set.iter().map(|c| fields(&c)).collect::<Vec<_>>(), kept.iter().map(|c| fields(c)).collect::<Vec<_>>(), "round trip");
    assert_eq!(fields(&set.get(2)), fields(kept[2]));
    // `push_parts` drops a self-loop too.
    set.push_parts(OutlivesEdge { sup: 6, sub: 6, loc: 0 }, set.blame[0]);
    assert_eq!(set.len(), kept.len());
    // A suffix split off, marked and put back keeps the lockstep and marks only the suffix.
    let mut tail = set.split_off(2);
    lockstep(&set); lockstep(&tail);
    assert_eq!((set.len(), tail.len()), (2, kept.len() - 2));
    tail.mark_from_closure(1);
    assert_eq!(tail.blame.iter().map(|b| b.from_closure).collect::<Vec<_>>(), [false, true]);
    set.extend_from_set(tail);
    lockstep(&set);
    assert_eq!(set.iter().map(|c| c.from_closure).collect::<Vec<_>>(), [false, false, false, true]);
    assert_eq!(set.iter().map(|c| (c.sup, c.sub, c.location)).collect::<Vec<_>>(),
        kept.iter().map(|c| (c.sup, c.sub, c.location)).collect::<Vec<_>>(), "edges untouched by the marking");
}
