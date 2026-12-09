#![forbid(unsafe_code)]

//! Break opportunities in the measured flow thread. Probes reuse geometry and
//! never lay out children or measure text again.
use crate::multicol_frag::Axis;
use crate::paintable::{Frag, PaintContent};
use makepad_web_css::{BreakInside, BreakValue, PropId, Visibility};

#[derive(Default)]
pub(super) struct Breaks {
    forced: Vec<f32>,
    // Open intervals that cannot be cut. Touching intervals retain a break at their join.
    protected: Vec<(f32, f32)>,
    monolithic: Vec<(f32, f32)>,
    pub extent: f32,
}

impl Breaks {
    pub fn measure(root: &Frag<'_>, axis: Axis, discard: bool) -> Self {
        let mut breaks = Self { extent: axis.block(root.size), ..Self::default() };
        breaks.visit(root, axis, 0.0, true, discard);
        breaks.forced.sort_by(f32::total_cmp);
        breaks.forced.dedup();
        fn merge(ranges: &mut Vec<(f32, f32)>) {
            ranges.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut used = 0;
            for i in 0..ranges.len() {
                let (lo, hi) = ranges[i];
                if used > 0 && lo < ranges[used-1].1 {
                    ranges[used-1].1 = ranges[used-1].1.max(hi);
                } else if hi > lo {
                    ranges[used] = (lo, hi);
                    used += 1;
                }
            }
            ranges.truncate(used);
        }
        merge(&mut breaks.protected);
        merge(&mut breaks.monolithic);
        breaks
    }

    fn visit(&mut self, f: &Frag<'_>, axis: Axis, start: f32, is_root: bool, discard: bool) {
        if f.style.is_out_of_flow() || f.content == PaintContent::Inline { return }
        let end = start + axis.block(f.size);
        self.extent = self.extent.max(end);
        let bs = &f.style.box_style;
        let props = bs.multicol();
        let forced = |v| matches!(v, BreakValue::Always | BreakValue::All | BreakValue::Column);
        if props.is_some_and(|p| forced(p.break_before)) { self.forced.push(start); }
        if props.is_some_and(|p| forced(p.break_after)) { self.forced.push(end); }
        let monolithic = !matches!(f.content, PaintContent::Box)
            || bs.has_layout_containment() || bs.is_query_container()
            || (bs.is_scroll_container() && crate::bfc::effective_clamp(bs).is_none());
        if monolithic || props.is_some_and(|p| matches!(p.break_inside, BreakInside::Avoid | BreakInside::AvoidColumn)) {
            self.protected.push((start, end));
            if monolithic { self.monolithic.push((start,end)); return }
        }
        let n = f.lines.len();
        let inherited = &f.style.inherited;
        let line_limit = |id| {
            if !is_root && f.id.is_none() && inherited.ext.as_deref().and_then(|e| e.extra(id)).is_none() {
                1
            } else {
                inherited.orphans_widows(id == PropId::Widows) as usize
            }
        };
        let orphans = line_limit(PropId::Orphans);
        let widows = if discard { 1 } else { line_limit(PropId::Widows) };
        let leading_edge = if !axis.vertical { f.border.top + f.padding.top }
            else if axis.rl { f.border.right + f.padding.right } else { f.border.left + f.padding.left };
        let hide_overflow = f.definite_height && f.id.is_some() && inherited.visibility != Visibility::Visible;
        let mut group = None;
        for (i, line) in f.lines.iter().enumerate() {
            let at = start + axis.rect_start(f.size, line.rect);
            let stop = at + axis.rect_extent(line.rect);
            if hide_overflow && stop > end + 0.5 { continue }
            let line_start = if i == 0 && at - start <= leading_edge + 0.5 { start } else { at };
            self.monolithic.push((line_start, stop));
            let lo = *group.get_or_insert(line_start);
            if i + 1 == n || (i + 1 >= orphans && n-i-1 >= widows) {
                self.protected.push((lo, stop));
                group = None;
            }
        }
        let mut prev = None;
        for c in &f.children {
            if c.style.is_out_of_flow() { continue }
            let at = start + axis.start(f.size, c.pos, c.size);
            let p = c.style.box_style.multicol();
            let avoid = |b| matches!(b, BreakValue::Avoid | BreakValue::AvoidColumn);
            if let Some((before, after)) = prev {
                if after || p.is_some_and(|p| avoid(p.break_before)) {
                    self.protected.push((before, at + axis.block(c.size)));
                }
            }
            self.visit(c, axis, at, false, discard);
            prev = Some((at, p.is_some_and(|p| avoid(p.break_after))));
        }
    }

    fn next(&self, start: f32, height: f32) -> f32 {
        let limit = (start + height).min(self.extent);
        let idx = self.forced.partition_point(|v| *v <= start);
        if let Some(&v) = self.forced.get(idx).filter(|v| **v <= limit) { return v }
        // A group protected by widows/orphans or break avoidance can move to
        // a fresh column. When even that column is too short, relax avoidance
        // before letting an indivisible line or replaced box overflow.
        let interval = |ranges: &[(f32, f32)]| {
            let i = ranges.partition_point(|r| r.1 <= limit);
            ranges.get(i).copied().filter(|r| r.0 < limit)
        };
        if let Some((lo,_)) = interval(&self.protected) {
            if lo > start { return lo }
        }
        if let Some((lo,hi)) = interval(&self.monolithic) {
            if lo > start { return lo }
            return self.forced.get(idx).copied().unwrap_or(hi).min(hi)
        }
        limit
    }

    fn fits(&self, height: f32, count: usize, target: f32) -> bool {
        let mut start = 0.0;
        for _ in 0..count {
            let end = self.next(start, height);
            if end >= target { return true }
            if end <= start { return false }
            start = end;
        }
        false
    }

    pub fn balanced(&self, count: usize, discard: bool) -> f32 {
        // With discard, forced breaks can exhaust the column slots before the row ends.
        let target = if discard {
            self.forced.iter().copied().filter(|&v| v > 0.0 && v < self.extent)
                .nth(count.saturating_sub(1)).unwrap_or(self.extent)
        } else { self.extent };
        let longest = self.protected.iter().take_while(|(a, _)| *a < target)
            .map(|(a, b)| b.min(target) - a).fold(0.0, f32::max);
        let mut lo = (target / count as f32).max(longest);
        if self.fits(lo, count, target) { return lo }
        let mut hi = target;
        for _ in 0..12 {
            if hi-lo <= 0.5 { break }
            let mid = (lo+hi)*0.5;
            if self.fits(mid, count, target) { hi = mid } else { lo = mid }
        }
        hi
    }

    pub fn cuts(&self, height: f32, limit: usize, discard: bool, extent: f32) -> Vec<f32> {
        let mut cuts = vec![0.0];
        let mut start = 0.0;
        while start < extent && cuts.len() <= limit {
            let end = if start < self.extent { self.next(start, height.max(1.0)) }
                else { (start + height.max(1.0)).min(extent) };
            if end <= start { break }
            cuts.push(end);
            start = end;
        }
        if cuts.len() == 1 { cuts.push(0.0); }
        // Keep excess content on the final sheet when the implementation limit is reached.
        if !discard && start < extent { *cuts.last_mut().unwrap() = extent; }
        cuts
    }
}
