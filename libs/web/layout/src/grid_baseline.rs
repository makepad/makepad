//! Grid baseline groups use physical alignment edges, including when first
//! and last baselines in opposite writing modes share a track.
use super::Grid;
use crate::align_util::{self, SelfKw};
use crate::grid_size::{Maximum, Minimum};
use crate::paintable::Frag;
use crate::writing_flex_pos::{cross_baseline, FlexAxes};
use makepad_web_css::{Direction, WritingMode};
use std::ops::Range;

#[derive(Clone, Copy, Debug)]
pub(crate) struct BaselineShim {
    pub track: usize,
    pub is_last: bool,
    pub ascent: f32,
    pub descent: f32,
}

impl BaselineShim {
    fn distance(self, high: bool) -> f32 {
        if high { self.descent } else { self.ascent }
    }
}

/// Ignore auto margins and cyclic percentage sizes when collecting and
/// applying a baseline in an intrinsically sized track.
pub(crate) fn participates(
    it: &crate::grid_place::Item<'_>, tracks: &[crate::grid_size::Track],
    edges: &crate::sizing::BoxEdges, physical_x: bool,
) -> bool {
    let bs = &it.node.style.box_style;
    let (a, b, sizes) = if physical_x {
        (3, 1, [&bs.width, &bs.min_width, &bs.max_width])
    } else {
        (0, 2, [&bs.height, &bs.min_height, &bs.max_height])
    };
    !edges.auto[a] && !edges.auto[b] && (!sizes.iter().any(|s| s.has_percent())
        || tracks.iter().all(|t| t.min == Minimum::Fixed && t.max == Maximum::Fixed))
}

/// A vertical line's alphabetic baseline measured from the left border edge.
/// The IFC stores line metrics along its logical line-stacking axis. In
/// vertical-lr the alphabetic under edge of sideways text is line-left.
fn alphabetic_x(f: &Frag<'_>, last: bool) -> f32 {
    let wm = f.style.inherited.writing_mode();
    if let Some(line) = if last { f.lines.last() } else { f.lines.first() } {
        let start = line.rect.y - f.border.top - f.padding.top;
        let ascent = line.baseline - line.rect.y;
        return if wm.is_block_rtl() {
            f.size.width - f.border.right - f.padding.right - start - ascent
        } else {
            f.border.left + f.padding.left + start + line.rect.height - ascent
        };
    }
    if wm == WritingMode::SidewaysLr { f.size.width } else { 0.0 }
}

/// Logical alignment edge and distance from that margin edge, for a column
/// baseline in a horizontal grid. Orthogonal items supply a natural baseline.
pub(crate) fn inline_metric(
    g: &Grid<'_>, it: &crate::grid_place::Item<'_>, span: &Range<usize>,
    e: &crate::sizing::BoxEdges, width: f32, frag: Option<&Frag<'_>>,
) -> Option<(usize, bool, f32)> {
    let last = it.inline_baseline?;
    if crate::grid_subgrid::template(it.node, 0).is_some() || !participates(it, &g.tracks[0][span.clone()], e, true) {
        return None;
    }
    let ws = it.node.style.inherited.writing_space();
    let (right, baseline) = if ws.inline_is_y() {
        (ws.mode.is_block_rtl() ^ last, frag.map_or(0.0, |f| alphabetic_x(f, last)))
    } else {
        (g.rtl ^ last, if ws.dir == Direction::Rtl { width } else { 0.0 })
    };
    let end = g.rtl ^ right;
    let metric = if right { e.margin.right + width - baseline } else { e.margin.left + baseline };
    Some((if end { span.end - 1 } else { span.start }, end, metric))
}

/// Resolve the shims in a single traversal of the supplied fragments followed
/// by one lookup per participating item. Missing fragments do not participate.
pub(crate) fn compute_baseline_shims(
    g: &Grid<'_>, axis: usize, frags: &[Option<Frag<'_>>], track_count: usize,
) -> (Vec<f32>, Vec<[f32; 2]>) {
    let ws = g.style.inherited.writing_space();
    let physical_x = (axis == 0) != ws.inline_is_y();
    let mut groups = vec![[f32::NEG_INFINITY; 2]; track_count];
    let entries: Vec<_> = g.items.iter().zip(frags).map(|(it, f)| {
        let f = f.as_ref()?;
        let s = &it.node.style.box_style;
        let align = if axis == 0 { align_util::resolve_justify_self(s, &g.style.box_style) }
            else { align_util::resolve_align_self(s, &g.style.box_style) };
        let last = match align.kw { SelfKw::FirstBaseline => false, SelfKw::LastBaseline => true, _ => return None };
        let (pos, high) = cross_baseline(f, None, FlexAxes { ws, main_x: !physical_x, reverse: false, wrap_reverse: false }, !last);
        let (ascent, descent) = if physical_x {
            (pos + f.margin.left, f.size.width - pos + f.margin.right)
        } else { (pos + f.margin.top, f.size.height - pos + f.margin.bottom) };
        let mut entry = BaselineShim { track: it.area[axis].start, is_last: last, ascent, descent };
        if entry.is_last { entry.track = it.area[axis].end - 1; }
        let group = &mut groups[entry.track][usize::from(high)];
        *group = group.max(entry.distance(high));
        Some((entry, high))
    }).collect();
    let shims = entries.into_iter().map(|m| m.map_or(0.0, |(m, high)| {
        groups[m.track][usize::from(high)] - m.distance(high)
    })).collect();
    (shims, groups)
}
