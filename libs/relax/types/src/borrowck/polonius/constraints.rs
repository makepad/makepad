// ported from N:rustc_borrowck/src/polonius/constraints.rs @8d1a764
use super::{ConstraintDirection, LiveLoans};
use crate::borrowck::{borrow_set::BorrowSet, constraints::{OutlivesConstraintSet, RegionVid, LOC_ALL}, mir_nll::LocationMap};
use crate::fxhash::{HashMap, HashSet};
use crate::mir::Body;
use super::liveness::DeferredLivenessSource;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct LocalizedNode { region: RegionVid, point: u32 }
const _: () = assert!(std::mem::size_of::<LocalizedNode>() == 8);
pub(super) struct LocalizedConstraintGraph {
    edges: HashMap<LocalizedNode, Vec<RegionVid>>,
    logical_edges: HashMap<RegionVid, Vec<RegionVid>>,
}
impl LocalizedConstraintGraph {
    pub fn new(outlives: &OutlivesConstraintSet) -> Self {
        let mut this = Self { edges: HashMap::default(), logical_edges: HashMap::default() };
        for e in &outlives.edges {
            let succs = if e.loc == LOC_ALL {
                this.logical_edges.entry(e.sup).or_default()
            } else {
                this.edges.entry(LocalizedNode { region: e.sup, point: e.loc }).or_default()
            };
            if !succs.contains(&e.sub) { succs.push(e.sub); }
        }
        this
    }
    pub fn traverse(&self, body: &Body, borrows: &BorrowSet, locations: &LocationMap,
        live_loans: &mut LiveLoans, liveness: &mut DeferredLivenessSource<'_>) {
        let predecessors = locations.predecessors(body);
        let mut visited = HashSet::default();
        let mut stack = Vec::new();
        for (loan, data) in borrows.iter_enumerated() {
            visited.clear(); stack.clear();
            let start = LocalizedNode { region: data.region.0 as RegionVid, point: locations.point(data.reserve_location) as u32 };
            visited.insert(start); stack.push(start);
            while let Some(node) = stack.pop() {
                let live = liveness.liveness_for_region(node.region);
                let direction = live.direction;
                let is_live = |point: usize| live.is_live_at(point);
                let at = node.point as usize;
                if is_live(at) { live_loans.insert(at, loan); }
                let mut successor = |next| { if visited.insert(next) { stack.push(next); } };
                for &region in self.edges.get(&node).into_iter().flatten() {
                    successor(LocalizedNode { region, point: node.point });
                }
                if matches!(direction, ConstraintDirection::Forward | ConstraintDirection::Bidirectional) {
                    for point in locations.successors(body, at) {
                        if is_live(point) { successor(LocalizedNode { region: node.region, point: point as u32 }); }
                    }
                }
                // Backward edges require liveness at the current (destination)
                // point, not at the predecessor. This permits time travel.
                if matches!(direction, ConstraintDirection::Backward | ConstraintDirection::Bidirectional) && is_live(at) {
                    for &point in &predecessors[at] { successor(LocalizedNode { region: node.region, point: point as u32 }); }
                }
                for &region in self.logical_edges.get(&node.region).into_iter().flatten() {
                    successor(LocalizedNode { region, point: node.point });
                }
            }
        }
    }
}
