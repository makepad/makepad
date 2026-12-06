// ported from N:rustc_borrowck/src/constraints/graph.rs @8d1a764
use super::{OutlivesConstraint, OutlivesConstraintSet, OutlivesEdge, RegionVid};

/// Concrete direction replaces the nightly direction type parameter. The edge lists are
/// threaded through `u32` indices into the constraint set, `NONE` ending a list.
#[derive(Clone, Debug)]
pub struct ConstraintGraph {
    /// Empty (no allocation) when the set has no constraint: every region then has no edge.
    first_constraints: Vec<u32>,
    next_constraints: Vec<u32>,
    num_region_vars: usize,
    reverse: bool,
}
const NONE: u32 = u32::MAX;
impl ConstraintGraph {
    pub fn new(set: &OutlivesConstraintSet, num_region_vars: usize, reverse: bool) -> Self {
        if set.edges.is_empty() {
            return Self { first_constraints: Vec::new(), next_constraints: Vec::new(), num_region_vars, reverse };
        }
        assert!(set.edges.len() < NONE as usize, "outlives constraint count exceeds u32");
        let mut first_constraints = vec![NONE; num_region_vars];
        let mut next_constraints = vec![NONE; set.edges.len()];
        for (idx, e) in set.edges.iter().enumerate().rev() {
            let head = &mut first_constraints[(if reverse { e.sub } else { e.sup }) as usize];
            next_constraints[idx] = *head;
            *head = idx as u32;
        }
        Self { first_constraints, next_constraints, num_region_vars, reverse }
    }
    fn edge_indices(&self, region: RegionVid) -> impl Iterator<Item = usize> + '_ {
        let mut pointer = self.first_constraints.get(region as usize).copied().unwrap_or(NONE);
        std::iter::from_fn(move || {
            if pointer == NONE { return None; }
            let p = pointer as usize;
            pointer = self.next_constraints[p];
            Some(p)
        })
    }
    /// Hot: the edges leaving `region`, read from `set.edges` only.
    pub fn outgoing_edges<'a>(&'a self, region: RegionVid, set: &'a OutlivesConstraintSet)
        -> impl Iterator<Item = OutlivesEdge> + 'a {
        self.edge_indices(region).map(|p| set.edges[p])
    }
    /// Cold: the constraints leaving `region`, with their blame (blame paths).
    pub fn outgoing_edges_from_graph<'a>(&'a self, region: RegionVid, set: &'a OutlivesConstraintSet)
        -> impl Iterator<Item = OutlivesConstraint> + 'a {
        self.edge_indices(region).map(|p| set.get(p))
    }
    pub fn region_graph(&self, set: &OutlivesConstraintSet, fr_static: RegionVid) -> CsrGraph {
        CsrGraph::from_outlives(set, self.num_region_vars, self.reverse, fr_static)
    }
}

/// The region graph in compressed sparse rows: the successors of node `r` are
/// `targets[starts[r]..starts[r + 1]]`, in constraint order. In the forward graph `'static`
/// outlives every region: its successors are the range of all nodes, held by no edge.
#[derive(Clone, Debug)]
pub struct CsrGraph {
    starts: Vec<u32>,
    targets: Vec<u32>,
    static_node: Option<RegionVid>,
}
#[derive(Clone, Debug)]
pub enum CsrSuccessors<'a> {
    Slice(std::slice::Iter<'a, u32>),
    Range(std::ops::Range<RegionVid>),
}
impl Iterator for CsrSuccessors<'_> {
    type Item = RegionVid;
    #[inline]
    fn next(&mut self) -> Option<RegionVid> {
        match self { CsrSuccessors::Slice(it) => it.next().copied(), CsrSuccessors::Range(it) => it.next() }
    }
}
impl CsrGraph {
    /// Two allocations whatever the number of regions; O(regions + constraints).
    pub fn from_outlives(set: &OutlivesConstraintSet, num_nodes: usize, reverse: bool, fr_static: RegionVid) -> Self {
        assert!(num_nodes < u32::MAX as usize, "region count exceeds u32");
        let static_node = (!reverse && (fr_static as usize) < num_nodes).then_some(fr_static);
        let edge = |e: &OutlivesEdge| if reverse { (e.sub, e.sup) } else { (e.sup, e.sub) };
        let mut starts = vec![0u32; num_nodes + 1];
        for e in &set.edges {
            let (src, _) = edge(e);
            if Some(src) != static_node { starts[src as usize + 1] += 1; }
        }
        for i in 0..num_nodes { starts[i + 1] += starts[i]; }
        let mut targets = vec![0u32; starts[num_nodes] as usize];
        // `starts[src]` is the fill cursor of `src`: it ends at the start of `src + 1`.
        for e in &set.edges {
            let (src, dst) = edge(e);
            if Some(src) == static_node { continue; }
            let src = src as usize;
            targets[starts[src] as usize] = dst;
            starts[src] += 1;
        }
        starts.copy_within(0..num_nodes, 1);
        starts[0] = 0;
        Self { starts, targets, static_node }
    }
    pub fn num_nodes(&self) -> usize { self.starts.len() - 1 }
    pub fn successors(&self, node: RegionVid) -> CsrSuccessors<'_> {
        if self.static_node == Some(node) { return CsrSuccessors::Range(0..self.num_nodes() as RegionVid); }
        let node = node as usize;
        CsrSuccessors::Slice(self.targets[self.starts[node] as usize..self.starts[node + 1] as usize].iter())
    }
}
