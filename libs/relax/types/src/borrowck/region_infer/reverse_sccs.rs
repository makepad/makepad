// ported from N:rustc_borrowck/src/region_infer/reverse_sccs.rs @8d1a764
use super::scc::ReverseSccs;
use super::ConstraintSccs;
use crate::borrowck::constraints::{ConstraintSccIndex, RegionVid};
use crate::borrowck::universal_regions::UniversalRegions;

/// The universal regions of SCC `s` are `universal_regions[region_starts[s]..region_starts[s + 1]]`.
pub struct ReverseSccGraph { graph: ReverseSccs, region_starts: Vec<u32>, universal_regions: Vec<RegionVid> }
impl ReverseSccGraph {
    pub fn compute(sccs: &ConstraintSccs, universal_regions: &UniversalRegions) -> Self {
        let graph = sccs.reverse();
        let mut pairs: Vec<_> = universal_regions.universal_regions_iter().map(|r| (sccs.scc(r), r)).collect();
        pairs.sort_unstable();
        let universal_regions = pairs.iter().map(|p| p.1).collect();
        let n = graph.num_sccs();
        let mut region_starts = vec![0u32; n + 1];
        for &(scc, _) in &pairs { region_starts[scc as usize + 1] += 1; }
        for i in 0..n { region_starts[i + 1] += region_starts[i]; }
        Self { graph, region_starts, universal_regions }
    }
    pub fn upper_bounds(&self, scc0: ConstraintSccIndex) -> Vec<RegionVid> {
        let mut stack = vec![scc0];
        let mut seen = vec![false; self.graph.num_sccs()];
        let mut regions = vec![];
        while let Some(s) = stack.pop() {
            let i = s as usize;
            if seen[i] { continue; } seen[i] = true;
            let range = self.region_starts[i] as usize..self.region_starts[i + 1] as usize;
            regions.extend_from_slice(&self.universal_regions[range]);
            stack.extend_from_slice(self.graph.predecessors(s));
        }
        regions
    }
}
