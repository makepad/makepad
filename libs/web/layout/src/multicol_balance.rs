#![forbid(unsafe_code)]

//! Break opportunities in the measured flow thread. Probes reuse geometry and
//! never lay out children or measure text again.
use crate::multicol_frag::Axis;
use crate::paintable::{Frag, PaintContent};
use makepad_web_css::{BoxStyle, BreakInside, BreakValue, Display, Float, PropId, Visibility};

fn size_contained(bs: &BoxStyle) -> bool {
    bs.ext.as_deref().and_then(|e| e.extra(PropId::Contain))
        .is_some_and(|v| v.split_ascii_whitespace().any(|w| matches!(w, "size" | "strict")))
}

/// Boxes that move to another column whole.
pub(super) fn monolithic(f: &Frag<'_>) -> bool {
    let bs = &f.style.box_style;
    !matches!(f.content, PaintContent::Box) || f.is_legend
        || bs.has_layout_containment() || bs.is_size_container() || size_contained(bs)
        || (bs.is_scroll_container() && crate::bfc::effective_clamp(bs).is_none()
            && !matches!(bs.display, Display::TableRow | Display::TableRowGroup
                | Display::TableHeaderGroup | Display::TableFooterGroup))
}

/// Sorts `ranges` and joins those that overlap; ones that only touch keep the break between.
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

/// Whether a break is to be avoided before (`end`: after) `f`, by its own value or one
/// propagated from the content at that edge (CSS Break 3 §3.1).
fn avoids_edge(f: &Frag<'_>, end: bool) -> bool {
    if f.style.box_style.multicol().is_some_and(|p| matches!(if end { p.break_after } else { p.break_before },
        BreakValue::Avoid | BreakValue::AvoidColumn)) { return true }
    if monolithic(f) || !f.lines.is_empty() { return false }
    let mut inflow = f.children.iter().filter(|c| !c.style.is_out_of_flow() && c.content != PaintContent::Inline);
    let edge = if end { inflow.next_back() } else { inflow.next() };
    edge.is_some_and(|c| avoids_edge(c, end))
}

/// Where the first break inside `f` may fall: after its first line or unbreakable box, all
/// the way down, else after its block-start border and padding.
fn first_break(f: &Frag<'_>, axis: Axis, start: f32) -> f32 {
    if monolithic(f) || !f.lines.is_empty()
        || f.style.box_style.multicol().is_some_and(|p| matches!(p.break_inside, BreakInside::Avoid | BreakInside::AvoidColumn))
    {
        return first_unit(f, axis, start)
    }
    first_in_flow(f).map_or(start + leading_edge(f, axis), |c| first_break(c, axis, start + axis.start(f.size, c.pos, c.size)))
}

fn first_in_flow<'f, 'a>(f: &'f Frag<'a>) -> Option<&'f Frag<'a>> {
    f.children.iter().find(|c| !c.style.is_out_of_flow() && c.content != PaintContent::Inline)
        .filter(|c| c.style.box_style.float == Float::None)
}

fn leading_edge(f: &Frag<'_>, axis: Axis) -> f32 {
    if !axis.vertical { f.border.top + f.padding.top }
    else if axis.rl { f.border.right + f.padding.right } else { f.border.left + f.padding.left }
}

/// Where the unbreakable box that ends `f`, at its content edge, starts.
fn unbreakable_end(f: &Frag<'_>, axis: Axis, start: f32) -> Option<f32> {
    if monolithic(f) || f.style.box_style.multicol().is_some_and(|p| matches!(p.break_inside, BreakInside::Avoid | BreakInside::AvoidColumn)) {
        return Some(start)
    }
    let c = f.children.iter().rev().find(|c| !c.style.is_out_of_flow() && c.content != PaintContent::Inline)?;
    let at = start + axis.start(f.size, c.pos, c.size);
    let edge = if axis.vertical { 0.0 } else { f.border.bottom + f.padding.bottom };
    if (start + axis.block(f.size) - edge - at - axis.block(c.size)).abs() > 0.5 { return None }
    unbreakable_end(c, axis, at)
}

/// Where the last unbreakable piece of `f` starts: its last line, or that of
/// its last in-flow child, all the way down.
fn last_unit(f: &Frag<'_>, axis: Axis, start: f32) -> f32 {
    if let Some(line) = f.lines.last() {
        return start + axis.rect_start(f.size, line.rect)
    }
    f.children.iter().rev().find(|c| !c.style.is_out_of_flow() && c.content != PaintContent::Inline)
        .filter(|_| f.content == PaintContent::Box)
        .map_or(start, |c| last_unit(c, axis, start + axis.start(f.size, c.pos, c.size)))
}

/// Where the first unbreakable piece of `f` ends.
fn first_unit(f: &Frag<'_>, axis: Axis, start: f32) -> f32 {
    if let Some(line) = f.lines.first() {
        return start + axis.rect_start(f.size, line.rect) + axis.rect_extent(line.rect)
    }
    f.children.iter().find(|c| !c.style.is_out_of_flow() && c.content != PaintContent::Inline)
        .filter(|_| f.content == PaintContent::Box)
        .map_or(start + axis.block(f.size), |c| first_unit(c, axis, start + axis.start(f.size, c.pos, c.size)))
}

#[derive(Clone, Default)]
pub(super) struct Breaks {
    forced: Vec<f32>,
    // Open intervals that cannot be cut. Touching intervals retain a break at their join.
    protected: Vec<(f32, f32)>,
    monolithic: Vec<(f32, f32)>,
    // At a previous break near the final group of lines: the start of
    // that group and the first cut satisfying orphans in the new column.
    orphan_ends: Vec<(f32, f32, f32)>,
    // The end of a box's content with its block-end border and padding: kept together
    // when one column can hold them.
    tied: Vec<(f32, f32)>,
    pub extent: f32,
}

impl Breaks {
    pub fn measure(root: &Frag<'_>, axis: Axis, discard: bool) -> Self {
        let mut breaks = Self { extent: axis.block(root.size), ..Self::default() };
        breaks.visit(root, axis, 0.0, true, discard);
        breaks.forced.sort_by(f32::total_cmp);
        breaks.forced.dedup();
        breaks.orphan_ends.sort_by(|a, b| a.0.total_cmp(&b.0));
        merge(&mut breaks.protected);
        merge(&mut breaks.monolithic);
        merge(&mut breaks.tied);
        breaks
    }

    /// The breaks balancing has to honour: what cannot be cut in the out-of-flow boxes of
    /// `root` counts too, as they fragment in the same columns (CSS Break 3 §4).
    pub fn with_positioned(&self, root: &Frag<'_>, axis: Axis) -> Self {
        let mut breaks = self.clone();
        breaks.hold_positioned(root, axis, 0.0, false);
        merge(&mut breaks.protected);
        breaks
    }

    fn hold_positioned(&mut self, f: &Frag<'_>, axis: Axis, start: f32, inside: bool) {
        let avoid = f.style.box_style.multicol()
            .is_some_and(|p| matches!(p.break_inside, BreakInside::Avoid | BreakInside::AvoidColumn));
        if inside && (monolithic(f) || avoid) {
            self.protected.push((start.max(0.0), start + axis.block(f.size)));
            return
        }
        if crate::multicol_frag::clips_block(f, axis) { return }
        for c in &f.children {
            let at = start + axis.start(f.size, c.pos, c.size);
            self.hold_positioned(c, axis, at, inside || c.style.is_out_of_flow());
        }
    }

    /// The flow reaches to `end`, past its in-flow content.
    pub fn reach(&mut self, end: f32) {
        self.extent = self.extent.max(end);
    }

    fn visit(&mut self, f: &Frag<'_>, axis: Axis, start: f32, is_root: bool, discard: bool) {
        if f.style.is_out_of_flow() || f.content == PaintContent::Inline { return }
        let end = start + axis.block(f.size);
        self.extent = self.extent.max(end);
        let bs = &f.style.box_style;
        let props = bs.multicol();
        let forced = |v| matches!(v, BreakValue::Always | BreakValue::All | BreakValue::Column);
        if props.is_some_and(|p| forced(p.break_before)) {
            // The following margin survives a forced break (CSS Break 3 §5.2).
            let margin = if !axis.vertical { f.margin.top } else if axis.rl { f.margin.right } else { f.margin.left };
            self.forced.push(start - margin.max(0.0));
        }
        if props.is_some_and(|p| forced(p.break_after)) { self.forced.push(end); }
        // A flow orthogonal to the fragmentainer cannot break along its
        // inline axis. Keep the whole margin-free box together.
        let monolithic = monolithic(f) || axis.vertical != f.style.inherited.writing_mode().is_vertical();
        if monolithic || props.is_some_and(|p| matches!(p.break_inside, BreakInside::Avoid | BreakInside::AvoidColumn)) {
            // A float that does not break keeps its margins with it.
            let (before, after) = if bs.float == Float::None || axis.vertical { (0.0, 0.0) }
                else { (f.margin.top.max(0.0), f.margin.bottom.max(0.0)) };
            let range = ((start - before).max(0.0), end + after);
            self.extent = self.extent.max(range.1);
            self.protected.push(range);
            if monolithic { self.monolithic.push(range); return }
        }
        let n = f.lines.len();
        let inherited = &f.style.inherited;
        let line_limit = |id| inherited.orphans_widows(id == PropId::Widows) as usize;
        let orphans = line_limit(PropId::Orphans);
        let widows = if discard { 1 } else { line_limit(PropId::Widows) };
        let leading_edge = leading_edge(f, axis);
        // A block-start border and padding are not cut in half: the box moves instead.
        if !is_root && f.id.is_some() && leading_edge > 0.0 {
            self.protected.push((start, start + leading_edge));
        }
        // There is no break between the last line and the block-end border and padding of
        // its box, so they stay together.
        let trailing_edge = if !axis.vertical { f.border.bottom + f.padding.bottom } else { 0.0 };
        let hide_overflow = f.definite_height && f.id.is_some() && inherited.visibility != Visibility::Visible;
        // A break before the final widows can leave too few lines in the
        // preceding column. Only the last orphans - 1 starts can conflict.
        let tail = n.saturating_sub(widows);
        if !hide_overflow && orphans > 1 && widows > 1 && tail > orphans {
            let top = |i: usize| start + axis.rect_start(f.size, f.lines[i].rect);
            for i in (tail + 1 - orphans).max(orphans)..tail {
                let last = (i + orphans).min(n) - 1;
                let stop = top(last) + axis.rect_extent(f.lines[last].rect);
                self.orphan_ends.push((top(i), top(tail), stop));
            }
        }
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
                if i + 1 == n && !is_root && trailing_edge > 0.0 && (end - trailing_edge - stop).abs() <= 0.5 {
                    self.tied.push((lo, end));
                }
                group = None;
            }
        }
        // Nothing breaks between a box's content start and its first child: the edge and
        // margin between them go with the child's first piece (CSS Break 3 §4.1).
        let mut head = None;
        if let Some(c) = first_in_flow(f).filter(|_| n == 0) {
            let at = start + axis.start(f.size, c.pos, c.size);
            if at - start > 0.5 && !c.style.box_style.multicol().is_some_and(|p| forced(p.break_before)) {
                let to = first_break(c, axis, at);
                self.protected.push((start, to));
                head = Some(to);
            }
        }
        // A box of nothing but borders and padding has no place to break.
        if !is_root && f.id.is_some() && f.children.is_empty() && n == 0 && trailing_edge > 0.0
            && end - start - leading_edge - trailing_edge <= 0.5
        {
            self.protected.push((start, end));
        }
        let clip = crate::multicol_frag::clips_block(f, axis).then_some(self.extent);
        let mut prev = None;
        let in_line = (n > 0).then(|| crate::multicol_frag::line_children(f));
        for (i, c) in f.children.iter().enumerate() {
            if c.style.is_out_of_flow() || in_line.as_ref().is_some_and(|children| children[i]) { continue }
            let at = start + axis.start(f.size, c.pos, c.size);
            if let Some((before, after)) = prev {
                if after || avoids_edge(c, false) {
                    let (before_frag, before_at): (&Frag<'_>, f32) = before;
                    self.protected.push((last_unit(before_frag, axis, before_at), first_unit(c, axis, at)));
                }
            }
            self.visit(c, axis, at, false, discard);
            prev = Some(((c, at), avoids_edge(c, true)));
        }
        // Nor between an unbreakable box at the end of a box and that box's end edge.
        if !is_root && trailing_edge > 0.0 {
            if let Some((c, at)) = prev.map(|p| p.0) {
                if (end - trailing_edge - at - axis.block(c.size)).abs() <= 0.5 {
                    if let Some(from) = unbreakable_end(c, axis, at) {
                        // With no break between the two edges' pieces, the box is whole.
                        if head.is_some_and(|to| from < to - 0.01) { self.protected.push((start, end)); }
                        self.tied.push((from, end));
                    }
                }
            }
        }
        if let Some(extent) = clip {
            self.extent = extent;
            self.forced.retain(|&v| v <= end);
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
            if lo > start {
                let i = self.orphan_ends.partition_point(|r| r.0 < start);
                // Where both constraints cannot hold, preserve orphans and
                // move as many of the requested widows as still fit.
                match self.orphan_ends.get(i) {
                    Some(&(at, tail, stop)) if at == start && tail == lo => {
                        if stop <= limit { return stop }
                    }
                    _ => return lo,
                }
            }
        }
        if let Some((lo,hi)) = interval(&self.tied) {
            if lo > start && hi - lo <= height { return lo }
        }
        if let Some((lo,hi)) = interval(&self.monolithic) {
            if lo > start { return lo }
            return self.forced.get(idx).copied().unwrap_or(hi).min(hi)
        }
        limit
    }

    pub fn forced_count(&self) -> usize {
        self.forced.iter().filter(|&&v| v > 0.0 && v < self.extent).count()
    }

    fn fits(&self, height: f32, count: usize, from: f32, target: f32) -> bool {
        let mut start = from;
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
        if !discard && self.forced_count() >= count {
            let mut edges = vec![0.0];
            edges.extend(self.forced.iter().copied().filter(|&v| v > 0.0 && v < target));
            edges.push(target);
            return edges.windows(2).map(|w| w[1] - w[0]).fold(0.0, f32::max);
        }
        self.balanced_from(0.0, count, target)
    }

    /// The smallest column height that sets `from..target` in `count` columns.
    pub fn balanced_from(&self, from: f32, count: usize, target: f32) -> f32 {
        let longest = self.protected.iter().chain(&self.tied).filter(|(a, b)| *b > from && *a < target)
            .map(|(a, b)| b.min(target) - a.max(from)).fold(0.0, f32::max);
        let mut lo = ((target - from) / count as f32).max(longest);
        if self.fits(lo, count, from, target) { return lo }
        let mut hi = target - from;
        for _ in 0..12 {
            if hi-lo <= 0.5 { break }
            let mid = (lo+hi)*0.5;
            if self.fits(mid, count, from, target) { hi = mid } else { lo = mid }
        }
        // A whole-pixel break inside the final search interval can fit
        // exactly. Leftover slack here shifts every right-to-left column.
        if hi.floor() > lo && self.fits(hi.floor(), count, from, target) { return hi.floor() }
        hi
    }

    /// Column edges for rows of `count` columns that continue through the columns of an outer
    /// multicol: the first row is `first` tall, later ones `rest`, and together at most `total`.
    /// The row that reaches `total` takes every column left, up to `limit`. Returns the edges
    /// and each row's height.
    pub fn rows(&self, first: f32, rest: f32, total: Option<f32>, count: usize, limit: usize,
        extent: f32) -> (Vec<f32>, Vec<f32>) {
        let (mut cuts, mut rows) = (vec![0.0], Vec::new());
        let mut used = 0.0;
        loop {
            let mut height = if rows.is_empty() { first } else { rest };
            if let Some(total) = total { height = height.min((total - used).max(0.0)) }
            let last = total.is_some_and(|total| used + height >= total - 0.01);
            let columns = if last { limit } else { count };
            let mut start = cuts[cuts.len() - 1];
            let from = start;
            for column in 0..columns {
                if start >= extent { break }
                // Content that must not break and fits a later row leaves this one's
                // remaining columns empty.
                let held = self.held_from(start);
                if !last && height < rest && held > height + 0.01 && held <= rest + 0.01 {
                    cuts.extend(std::iter::repeat_n(start, columns - column));
                    break;
                }
                let end = self.cuts(start, height, 1, true, extent)[1];
                if end <= start { break }
                cuts.push(end);
                start = end;
            }
            rows.push(height);
            used += height;
            let end = cuts[cuts.len() - 1];
            let stuck = end <= from && !(rows.len() == 1 && first < rest);
            if last || end >= extent || stuck || rows.len() >= limit { break }
        }
        if cuts.len() == 1 { cuts.push(0.0) }
        (cuts, rows)
    }

    /// How far content that must not break reaches from `start`.
    fn held_from(&self, start: f32) -> f32 {
        [&self.protected, &self.monolithic].into_iter().fold(0.0, |held: f32, ranges| {
            let i = ranges.partition_point(|&(_, hi)| hi <= start);
            match ranges.get(i) {
                Some(&(lo, hi)) if lo <= start + 0.01 => held.max(hi - start),
                _ => held,
            }
        })
    }

    /// Column edges from `from` on, each column `height` tall.
    pub fn cuts(&self, from: f32, height: f32, limit: usize, discard: bool, extent: f32) -> Vec<f32> {
        let mut cuts = vec![from];
        let mut start = from;
        let height = height.max(1.0);
        while start < extent && cuts.len() <= limit {
            // A column the in-flow content ends in still spans its full height
            // when overflow (an absolutely positioned box, say) goes on past it.
            let end = if start < self.extent { self.next(start, height) } else { start + height };
            let end = if end == self.extent && self.forced.binary_search_by(|b| b.total_cmp(&end)).is_err() { end.max((start + height).min(extent)) }
                else { end.min(extent) };
            if end <= start { break }
            cuts.push(end);
            start = end;
        }
        if cuts.len() == 1 { cuts.push(from); }
        // Keep excess content on the final sheet when the implementation limit is reached.
        if !discard && start < extent { *cuts.last_mut().unwrap() = extent; }
        cuts
    }
}
