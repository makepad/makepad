// ported from N:rustc_borrowck/src/region_infer/values.rs @8d1a764
use crate::mir::dataflow::bitset::BitMatrix;
use crate::mir::dataflow::IntervalSet;
use crate::types::RegionId;
use crate::borrowck::constraints::{ConstraintSccIndex, RegionVid};

#[derive(Clone, Debug)]
/// rustc region_infer/values.rs: rows are `SparseIntervalMatrix` rows (IntervalSet), as are RegionValues' points.
pub struct LivenessValues { num_points: usize, rows: Vec<Option<IntervalSet>>, live_loans: Option<crate::borrowck::polonius::LiveLoans>, deferred: Vec<bool> }
impl LivenessValues {
    pub fn new(regions: usize, num_points: usize) -> Self { Self { num_points, rows: vec![None; regions], live_loans: None, deferred: Vec::new() } }
    pub fn rows_len(&self) -> usize { self.rows.len() }
    pub fn record_live_loans(&mut self, loans: crate::borrowck::polonius::LiveLoans) { self.live_loans = Some(loans); }
    pub fn live_loans(&self) -> Option<&crate::borrowck::polonius::LiveLoans> { self.live_loans.as_ref() }
    /// Rows grow with the region allocator: MIR type check creates call-site,
    /// placeholder and existential regions after the initial renumbering.
    pub fn add_point(&mut self, region: RegionVid, point: usize) {
        let region = region as usize;
        if region >= self.rows.len() { self.rows.resize(region + 1, None); }
        self.rows[region].get_or_insert_with(|| IntervalSet::new(self.num_points)).insert(point);
    }
    pub fn add_range(&mut self, region: RegionVid, lo: usize, hi: usize) {
        assert!(lo <= hi && hi < self.num_points, "liveness range {lo}..={hi} out of domain {}", self.num_points);
        let region = region as usize;
        if region >= self.rows.len() { self.rows.resize(region + 1, None); }
        self.rows[region].get_or_insert_with(|| IntervalSet::new(self.num_points)).insert_range(lo, hi);
    }
    pub fn add_all_points(&mut self, region: RegionVid) {
        let region = region as usize;
        if region >= self.rows.len() { self.rows.resize(region + 1, None); }
        self.rows[region] = Some(IntervalSet::new_filled(self.num_points));
    }
    /// Regions live at one or more points (N:region_infer/values.rs live_regions_unordered).
    pub fn live_regions(&self) -> impl Iterator<Item = RegionVid> + '_ {
        self.rows.iter().enumerate().filter(|(_, r)| r.as_ref().is_some_and(|r| !r.is_empty())).map(|(i, _)| i as RegionVid)
    }
    /// The liveness of `region` was computed on demand, for loan propagation (a local whose regions
    /// outlive a universal region is boring: rustc's NLL computes no liveness for it at all).
    pub fn mark_deferred(&mut self, region: RegionVid) {
        let region = region as usize;
        if region >= self.deferred.len() { self.deferred.resize(region + 1, false); }
        self.deferred[region] = true;
    }
    /// `is_live_at_point` as the liveness constraints stand before any on-demand computation: a region of a
    /// boring local is not live anywhere (diagnostics ask which regions the type check made live).
    pub fn is_live_at_point_eagerly(&self, region: RegionVid, point: usize) -> bool {
        !self.deferred.get(region as usize).copied().unwrap_or(false) && self.is_live_at_point(region, point)
    }
    pub fn point_liveness(&self, region: RegionVid) -> Option<&IntervalSet> { self.rows.get(region as usize)?.as_ref() }
    pub fn is_live_at_point(&self, region: RegionVid, point: usize) -> bool {
        self.point_liveness(region).is_some_and(|r| r.contains(point))
    }
}

#[cfg(test)]
#[test]
fn bitset_iter_runs_and_add_range_match_pointwise() {
    use crate::mir::dataflow::BitSet;
    for domain in [0, 1, 63, 64, 65, 127, 128, 130, 193] {
        for pattern in 0..4 {
            let mut bits = BitSet::new_empty(domain);
            for p in 0..domain {
                let set = match pattern {
                    0 => false,
                    1 => true,
                    2 => matches!(p, 1 | 62..=65 | 127..=128) || p == domain - 1,
                    _ => p % 2 == 0,
                };
                if set { bits.insert(p); }
            }
            let mut ranges = LivenessValues::new(0, domain);
            let mut points = LivenessValues::new(0, domain);
            let runs: Vec<_> = bits.iter_runs().collect();
            assert!(runs.windows(2).all(|pair| pair[0].1 + 1 < pair[1].0), "runs must be maximal");
            let expanded: Vec<_> = runs.iter().flat_map(|&(lo, hi)| lo..=hi).collect();
            assert_eq!(expanded, bits.iter().collect::<Vec<_>>());
            for (lo, hi) in runs { ranges.add_range(3, lo, hi); }
            for p in bits.iter() { points.add_point(3, p); }
            assert_eq!(ranges.rows, points.rows);
        }
    }
}
#[derive(Clone, Debug, Default)]
pub struct PlaceholderIndices { indices: Vec<RegionId> }
impl PlaceholderIndices {
    pub fn insert(&mut self, placeholder: RegionId) -> usize {
        if let Some(i) = self.indices.iter().position(|p| *p == placeholder) { return i; }
        let i = self.indices.len(); self.indices.push(placeholder); i
    }
    pub fn truncate(&mut self, len: usize) { self.indices.truncate(len); }
    pub fn lookup_index(&self, p: RegionId) -> usize { self.indices.iter().position(|r| *r == p).unwrap() }
    pub fn lookup_placeholder(&self, i: usize) -> RegionId { self.indices[i] }
    pub fn len(&self) -> usize { self.indices.len() }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionElement { Location(usize), RootUniversalRegion(RegionVid), PlaceholderRegion(RegionId) }
#[derive(Clone, Debug)]
pub struct RegionValues {
    points: Vec<Option<IntervalSet>>,
    free_regions: BitMatrix,
    free_region_indices: Vec<RegionVid>,
    placeholders: BitMatrix,
    placeholder_indices: PlaceholderIndices,
    num_points: usize,
}
impl RegionValues {
    pub fn new(rows: usize, num_points: usize, free_region_indices: Vec<RegionVid>, placeholder_indices: PlaceholderIndices) -> Self {
        Self { points: vec![None; rows], free_regions: BitMatrix::new(rows, free_region_indices.len()), free_region_indices,
            placeholders: BitMatrix::new(rows, placeholder_indices.len()), placeholder_indices, num_points }
    }
    pub fn add_free_region(&mut self, row: ConstraintSccIndex, region: RegionVid) { self.free_regions.insert(row as usize, self.free_region_indices.binary_search(&region).unwrap()); }
    pub fn add_placeholder(&mut self, row: ConstraintSccIndex, p: RegionId) {
        self.placeholders.insert(row as usize, self.placeholder_indices.lookup_index(p));
    }
    pub fn merge_liveness(&mut self, row: ConstraintSccIndex, points: &IntervalSet) {
        self.points[row as usize].get_or_insert_with(|| IntervalSet::new(self.num_points)).union(points);
    }
    pub fn is_all_points(&self, row: ConstraintSccIndex) -> bool {
        self.num_points == 0 || self.points[row as usize].as_ref().is_some_and(IntervalSet::is_full)
    }
    pub fn first_absent_in(&self, row: ConstraintSccIndex, lo: usize, hi: usize) -> Option<usize> {
        if lo > hi { return None; }
        match &self.points[row as usize] {
            None => Some(lo),
            Some(set) => set.first_absent_in(lo, hi),
        }
    }
    pub fn fill_all(&mut self, row: ConstraintSccIndex) {
        let row = row as usize;
        if self.num_points > 0 { self.points[row] = Some(IntervalSet::new_filled(self.num_points)); }
        for i in 0..self.free_region_indices.len() { self.free_regions.insert(row, i); }
        for i in 0..self.placeholder_indices.len() { self.placeholders.insert(row, i); }
    }
    pub fn add_region(&mut self, row: ConstraintSccIndex, from: ConstraintSccIndex) {
        if row == from { return; }
        let (row, from) = (row as usize, from as usize);
        self.free_regions.union_rows(from, row);
        self.placeholders.union_rows(from, row);
        if self.points[from].is_none() { return; }
        if self.points[row].is_none() { self.points[row] = self.points[from].clone(); return; }
        let (dst, src) = if row < from {
            let (a,b) = self.points.split_at_mut(from); (&mut a[row], &b[0])
        } else { let (a,b) = self.points.split_at_mut(row); (&mut b[0], &a[from]) };
        dst.as_mut().unwrap().union(src.as_ref().unwrap());
    }
    pub fn contains_point(&self, row: ConstraintSccIndex, point: usize) -> bool { self.points[row as usize].as_ref().is_some_and(|p| p.contains(point)) }
    pub fn contains_points(&self, sup: ConstraintSccIndex, sub: ConstraintSccIndex) -> bool {
        self.points[sub as usize].as_ref().is_none_or(|p| p.is_empty() || self.points[sup as usize].as_ref().is_some_and(|q| q.superset(p)))
    }
    pub fn contains_free_region(&self, row: ConstraintSccIndex, r: RegionVid) -> bool { self.free_region_indices.binary_search(&r).is_ok_and(|i| self.free_regions.contains(row as usize, i)) }
    pub fn universal_regions_outlived_by(&self, row: ConstraintSccIndex) -> impl Iterator<Item=RegionVid> + '_ { self.free_regions.iter(row as usize).map(|i| self.free_region_indices[i]) }
    pub fn elements_contained_in(&self, row: ConstraintSccIndex) -> impl Iterator<Item=RegionElement> + '_ {
        let row = row as usize;
        self.points[row].iter().flat_map(|p| p.iter()).map(RegionElement::Location)
            .chain(self.universal_regions_outlived_by(row as ConstraintSccIndex).map(RegionElement::RootUniversalRegion))
            .chain(self.placeholders.iter(row).map(|i| RegionElement::PlaceholderRegion(self.placeholder_indices.lookup_placeholder(i))))
    }
}
