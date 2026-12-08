//! Grid layout. Explicit templates are expanded before placement, then columns
//! are sized from intrinsic widths and rows from heights at the final widths.

use crate::bfc::{
    box_edges, clamp, height_sensitive, layout_box, min_max, outer_intrinsic_widths, Constraint, Ctx, Inner, WidthMode,
    EPS,
};
use crate::box_tree::{BoxKind, BoxNode};
use crate::grid_place::{place, request, Item};
use crate::paintable::{AbsPending, Frag};
use makepad_web_css::{
    AlignContent, AlignItems, JustifyContent, JustifyItems, TrackBreadth, TrackEntry,
    TrackRepeat, TrackSize, MAX_GRID_TRACKS,
};
use makepad_web_types::Point;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq)]
enum Minimum {
    Fixed,
    MinContent,
    MaxContent,
}
#[derive(Clone, Copy, PartialEq)]
enum Maximum {
    Fixed,
    Auto,
    MinContent,
    MaxContent,
    Fit(f32),
    Flex(f32),
}

#[derive(Clone)]
struct Track {
    min: Minimum,
    max: Maximum,
    base: f32,
    limit: f32,
    auto_fit: bool,
    collapsed: bool,
}

impl Track {
    fn new(size: &TrackSize, available: Option<f32>, auto_fit: bool) -> Self {
        use TrackBreadth as B;
        let auto = B::Auto;
        let (lo, hi) = match size {
            TrackSize::Single(fr @ B::Fr(_)) => (&auto, fr),
            TrackSize::Single(b) => (b, b),
            TrackSize::MinMax(lo, hi) => (lo, hi),
            TrackSize::FitContent(_) => (&auto, &auto),
        };
        let (min, base) = match lo {
            B::Length(v) => {
                v.resolve_opt(available).map_or((Minimum::MinContent, 0.0), |v| (Minimum::Fixed, v.max(0.0)))
            }
            B::MaxContent => (Minimum::MaxContent, 0.0),
            _ => (Minimum::MinContent, 0.0),
        };
        let (mut max, limit) = match hi {
            B::Length(v) => v.resolve_opt(available).map_or((Maximum::Auto, base), |v| (Maximum::Fixed, v.max(base))),
            B::MinContent => (Maximum::MinContent, base),
            B::MaxContent => (Maximum::MaxContent, base),
            B::Fr(n) => (Maximum::Flex(n.max(0.0)), base),
            B::Auto => (Maximum::Auto, base),
        };
        if let TrackSize::FitContent(v) = size {
            max = Maximum::Fit(v.resolve_opt(available).unwrap_or(f32::INFINITY).max(0.0));
        }
        Self { min, max, base, limit, auto_fit, collapsed: false }
    }
}

fn repeat_floor(pattern: &[TrackSize], available: Option<f32>, gap: f32) -> f32 {
    pattern
        .iter()
        .map(|size| {
            let t = Track::new(size, available, false);
            if t.max == Maximum::Fixed {
                t.limit
            } else {
                t.base
            }
        })
        .sum::<f32>()
        + pattern.len().saturating_sub(1) as f32 * gap
}

/// The explicit tracks, and the names of their lines (0-based line index).
fn expand(entries: &[TrackEntry], available: Option<f32>, gap: f32) -> (Vec<Track>, Vec<(String, usize)>) {
    // All non-auto tracks in the template also consume space in auto-repeat.
    let mut other_size = 0.0;
    for entry in entries {
        let (pattern, count): (&[_], usize) = match entry {
            TrackEntry::Size(size) => (std::slice::from_ref(size), 1),
            TrackEntry::Repeat(TrackRepeat::Count(n), pattern) => (pattern, usize::from(*n)),
            _ => continue,
        };
        other_size += (repeat_floor(pattern, available, gap) + gap) * count as f32;
    }
    let (mut tracks, mut names) = (Vec::new(), Vec::new());
    for entry in entries {
        let (pattern, n, fit): (&[_], usize, bool) = match entry {
            TrackEntry::LineNames(list) => {
                names.extend(list.iter().map(|n| (n.clone(), tracks.len())));
                continue;
            }
            TrackEntry::Size(size) => (std::slice::from_ref(size), 1, false),
            TrackEntry::Repeat(TrackRepeat::Count(n), sizes) => (sizes, usize::from(*n).max(1), false),
            TrackEntry::Repeat(kind, sizes) => {
                let floor = repeat_floor(sizes, available, gap).max(1.0);
                let n = available.map_or(1.0, |v| ((v - other_size + gap) / (floor + gap)).floor());
                (sizes, n.clamp(1.0, MAX_GRID_TRACKS as f32) as usize, *kind == TrackRepeat::AutoFit)
            }
        };
        let count = n.saturating_mul(pattern.len()).min(MAX_GRID_TRACKS - tracks.len());
        tracks.extend(pattern.iter().cycle().take(count).map(|size| Track::new(size, available, fit)));
        if tracks.len() == MAX_GRID_TRACKS {
            break;
        }
    }
    (tracks, names)
}

fn implicit(sizes: &[TrackSize], index: isize, available: Option<f32>) -> Track {
    let auto = TrackSize::Single(TrackBreadth::Auto);
    let size = if sizes.is_empty() { &auto } else { &sizes[index.rem_euclid(sizes.len() as isize) as usize] };
    Track::new(size, available, false)
}

struct Grid<'a> {
    items: Vec<Item<'a>>,
    tracks: [Vec<Track>; 2],
    explicit: [Range<usize>; 2],
    gaps: [f32; 2],
}

impl<'a> Grid<'a> {
    fn new(b: &'a BoxNode<'a>, width: Option<f32>, height: Option<f32>) -> Self {
        let s = &b.style.box_style;
        let available = [width, height];
        let gaps =
            [s.column_gap.resolve(width.unwrap_or(0.0)).max(0.0), s.row_gap.resolve(height.unwrap_or(0.0)).max(0.0)];
        let (cols, mut col_names) = expand(&s.grid_template_columns, width, gaps[0]);
        let (rows, mut row_names) = expand(&s.grid_template_rows, height, gaps[1]);
        let mut tracks = [cols, rows];
        let auto = [&s.grid_auto_columns, &s.grid_auto_rows];
        // `grid-template-areas` sizes the explicit grid and names the lines of its areas.
        for a in &s.grid_template_areas {
            col_names.extend([(format!("{}-start", a.name), a.col_start), (format!("{}-end", a.name), a.col_end)]);
            row_names.extend([(format!("{}-start", a.name), a.row_start), (format!("{}-end", a.name), a.row_end)]);
            for (i, end) in [(0, a.col_end), (1, a.row_end)] {
                let have = tracks[i].len();
                let add = end.min(MAX_GRID_TRACKS).saturating_sub(have);
                tracks[i].extend((0..add).map(|k| implicit(auto[i], k as isize, available[i])));
            }
        }
        let mut items: Vec<_> = b
            .children
            .iter()
            .filter(|n| !n.is_out_of_flow())
            .map(|node| {
                let cs = &node.style.box_style;
                Item {
                    node,
                    request: [
                        request(&cs.grid_column_start, &cs.grid_column_end, tracks[0].len(), &col_names),
                        request(&cs.grid_row_start, &cs.grid_row_end, tracks[1].len(), &row_names),
                    ],
                    area: [0..0, 0..0],
                }
            })
            .collect();
        items.sort_by_key(|it| it.node.style.box_style.order);
        let mut explicit = [0..0, 0..0];
        for i in 0..2 {
            let first = items.iter().filter_map(|it| it.request[i].start).min().unwrap_or(0).min(0);
            let leading = (first.unsigned_abs() as usize).min(MAX_GRID_TRACKS - tracks[i].len());
            explicit[i] = leading..leading + tracks[i].len();
            tracks[i]
                .splice(0..0, (0..leading).map(|j| implicit(auto[i], j as isize - leading as isize, available[i])));
            for it in &mut items {
                if let Some(start) = it.request[i].start.as_mut() {
                    *start = (*start + leading as i32).clamp(0, MAX_GRID_TRACKS as i32 - 1);
                    it.request[i].count = it.request[i].count.min(MAX_GRID_TRACKS - *start as usize);
                }
            }
        }
        let extent = place(&mut items, [tracks[0].len(), tracks[1].len()], s.grid_auto_flow);
        for i in 0..2 {
            let explicit_end = tracks[i].len();
            tracks[i].extend(
                (explicit_end..extent[i]).map(|k| implicit(auto[i], (k - explicit_end) as isize, available[i])),
            );
            let mut used = vec![0i32; tracks[i].len() + 1];
            for it in &items {
                used[it.area[i].start] += 1;
                used[it.area[i].end] -= 1;
            }
            let mut active = 0;
            for (j, t) in tracks[i].iter_mut().enumerate() {
                active += used[j];
                t.collapsed = t.auto_fit && active == 0;
                if t.collapsed {
                    t.base = 0.0;
                    t.limit = 0.0;
                }
            }
        }
        Self { items, tracks, explicit, gaps }
    }
}

struct Contribution {
    span: Range<usize>,
    min: f32,
    max: f32,
}

fn gutter(tracks: &[Track], gap: f32) -> f32 {
    tracks.iter().filter(|t| !t.collapsed).count().saturating_sub(1) as f32 * gap
}

/// Grid 1 §11.5: items in order of span length. The items of one span
/// length are planned together against the same track sizes and the
/// largest planned size of each track is committed, so their order does
/// not matter. Steps: content-based minimums, max-content minimums, then
/// growth limits for the minimum and the maximum contributions.
fn size_intrinsic(tracks: &mut [Track], gap: f32, values: &mut [Contribution]) {
    values.sort_by_key(|c| c.span.len());
    for group in values.chunk_by(|a, b| a.span.len() == b.span.len()) {
        for step in 0..4 {
            let limits = step >= 2;
            let cur = |t: &Track| if limits { t.limit } else { t.base };
            let eligible = |t: &Track| {
                !t.collapsed
                    && match step {
                        0 => t.min != Minimum::Fixed,
                        1 => t.min == Minimum::MaxContent,
                        2 => t.max != Maximum::Fixed,
                        _ => t.max != Maximum::Fixed && t.max != Maximum::MinContent,
                    }
            };
            let mut planned: Vec<f32> = tracks.iter().map(cur).collect();
            for c in group {
                let span = &tracks[c.span.clone()];
                let target = if step % 2 == 0 { c.min } else { c.max };
                // Fixed tracks count toward a spanning item but never absorb its excess.
                let free = target - gutter(span, gap) - span.iter().map(cur).sum::<f32>();
                let count = span.iter().filter(|t| eligible(t)).count();
                if free <= 0.0 || count == 0 {
                    continue;
                }
                for (k, t) in span.iter().enumerate().filter(|(_, t)| eligible(t)) {
                    let mut v = cur(t) + free / count as f32;
                    if let (true, Maximum::Fit(cap)) = (limits, t.max) {
                        v = v.min(cap.max(t.base));
                    }
                    let p = &mut planned[c.span.start + k];
                    *p = p.max(v);
                }
            }
            for (t, p) in tracks.iter_mut().zip(planned) {
                if limits {
                    t.limit = t.limit.max(p);
                } else {
                    t.base = t.base.max(p);
                    t.limit = t.limit.max(t.base);
                }
            }
        }
    }
}

// Maximize non-flexible tracks within their growth limits, sharing the
// available space equally. Sorting capacities avoids repeated scans for
// successively freezing tracks.
fn maximize(tracks: &mut [Track], free: f32) {
    if free <= 0.0 {
        return;
    }
    let mut capacities: Vec<_> = tracks
        .iter()
        .filter(|t| !t.collapsed && !matches!(t.max, Maximum::Flex(_)) && t.limit > t.base)
        .map(|t| t.limit - t.base)
        .collect();
    capacities.sort_by(f32::total_cmp);
    let (mut remaining, mut level) = (free, 0.0);
    for (i, &cap) in capacities.iter().enumerate() {
        let count = (capacities.len() - i) as f32;
        let step = (cap - level).min(remaining / count);
        level += step;
        remaining = (remaining - step * count).max(0.0);
        if remaining <= EPS {
            break;
        }
    }
    for t in tracks.iter_mut().filter(|t| !matches!(t.max, Maximum::Flex(_))) {
        t.base = (t.base + level).min(t.limit);
    }
}

fn flex(tracks: &mut [Track], available: f32) {
    let mut flex: Vec<_> = tracks
        .iter()
        .enumerate()
        .filter_map(|(i, t)| match t.max {
            Maximum::Flex(f) if f > 0.0 && !t.collapsed => Some((i, f)),
            _ => None,
        })
        .collect();
    // Tracks whose base is too large for their flex factor freeze first.
    flex.sort_by(|(a, af), (b, bf)| (tracks[*b].base / bf).total_cmp(&(tracks[*a].base / af)));
    let mut space =
        available - tracks.iter().map(|t| t.base).sum::<f32>() + flex.iter().map(|(i, _)| tracks[*i].base).sum::<f32>();
    let mut factors = flex.iter().map(|(_, f)| f).sum::<f32>();
    for (j, &(i, f)) in flex.iter().enumerate() {
        let fr = space / factors.max(1.0);
        if f * fr >= tracks[i].base {
            for &(k, factor) in &flex[j..] {
                tracks[k].base = tracks[k].base.max(factor * fr);
            }
            break;
        }
        space -= tracks[i].base;
        factors -= f;
    }
}

fn indefinite_sizes(tracks: &mut [Track]) {
    let fr = tracks
        .iter()
        .filter_map(|t| match t.max {
            Maximum::Flex(f) if f > 0.0 && !t.collapsed => Some(t.limit / f.max(1.0)),
            _ => None,
        })
        .fold(0.0, f32::max);
    for t in tracks.iter_mut().filter(|t| !t.collapsed) {
        t.base = match t.max {
            Maximum::Flex(f) => t.base.max(fr * f),
            _ => t.limit,
        };
    }
}

#[derive(Clone, Copy)]
enum Align {
    Start,
    End,
    Center,
    Between,
    Around,
    Evenly,
    Stretch,
}

fn aligned_offsets(align: Align, room: f32, count: usize) -> (f32, f32) {
    let n = count.max(1) as f32;
    match align {
        Align::End => (room, 0.0),
        Align::Center => (room / 2.0, 0.0),
        Align::Between if room > 0.0 && count > 1 => (0.0, room / (n - 1.0)),
        Align::Around if room > 0.0 => (room / (2.0 * n), room / n),
        Align::Evenly if room > 0.0 => (room / (n + 1.0), room / (n + 1.0)),
        _ => (0.0, 0.0),
    }
}

struct Positions {
    start: Vec<f32>,
    end: Vec<f32>,
    extent: f32,
}

impl Positions {
    fn size(&self, r: &Range<usize>) -> f32 {
        self.end[r.end - 1] - self.start[r.start]
    }
}

fn positions(tracks: &mut [Track], gap: f32, available: Option<f32>, min: f32, max: f32, align: Align) -> Positions {
    let gaps = gutter(tracks, gap);
    let natural = match available {
        Some(size) => size,
        None => {
            indefinite_sizes(tracks);
            clamp(tracks.iter().map(|t| t.base).sum::<f32>() + gaps, min, max)
        }
    };
    let track_space = natural - gaps;
    maximize(tracks, track_space - tracks.iter().map(|t| t.base).sum::<f32>());
    flex(tracks, track_space);
    let mut room = track_space - tracks.iter().map(|t| t.base).sum::<f32>();
    if matches!(align, Align::Stretch) && room > 0.0 {
        let count = tracks.iter().filter(|t| !t.collapsed && t.max == Maximum::Auto).count();
        if count > 0 {
            for t in tracks.iter_mut().filter(|t| !t.collapsed && t.max == Maximum::Auto) {
                t.base += room / count as f32;
            }
            room = 0.0;
        }
    }
    let (mut at, extra) = aligned_offsets(align, room, tracks.iter().filter(|t| !t.collapsed).count());
    let mut first = true;
    let mut p = Positions { start: Vec::new(), end: Vec::new(), extent: natural };
    for t in tracks {
        if !t.collapsed && !first {
            at += gap + extra;
        }
        p.start.push(at);
        if !t.collapsed {
            at += t.base;
            first = false;
        }
        p.end.push(at);
    }
    p
}

fn columns(ctx: &mut Ctx, g: &mut Grid<'_>) {
    let mut values = g
        .items
        .iter()
        .map(|it| {
            let (min, max) = outer_intrinsic_widths(ctx, it.node);
            Contribution { span: it.area[0].clone(), min, max }
        })
        .collect::<Vec<_>>();
    size_intrinsic(&mut g.tracks[0], g.gaps[0], &mut values);
}

pub(crate) fn intrinsic_grid<'a>(ctx: &mut Ctx, b: &'a BoxNode<'a>) -> (f32, f32) {
    let mut g = Grid::new(b, None, None);
    columns(ctx, &mut g);
    let tracks = &mut g.tracks[0];
    let gap = gutter(tracks, g.gaps[0]);
    let min = tracks.iter().map(|t| t.base).sum::<f32>() + gap;
    indefinite_sizes(tracks);
    (min, tracks.iter().map(|t| t.base).sum::<f32>() + gap)
}

fn margin_offset(space: f32, auto_start: bool, auto_end: bool, align: Align) -> f32 {
    if auto_start || auto_end {
        let room = space.max(0.0);
        if !auto_start {
            0.0
        } else if auto_end {
            room / 2.0
        } else {
            room
        }
    } else {
        aligned_offsets(align, space, 1).0
    }
}

pub(crate) fn layout_grid<'a>(
    ctx: &mut Ctx,
    b: &'a BoxNode<'a>,
    width: f32,
    height: Option<f32>,
    min_h: f32,
    max_h: f32,
) -> Inner<'a> {
    let bs = &b.style.box_style;
    let mut g = Grid::new(b, Some(width), height);
    columns(ctx, &mut g);
    let jc = match bs.justify_content {
        JustifyContent::FlexStart if bs.justify_content_stretch => Align::Stretch,
        JustifyContent::FlexStart => Align::Start,
        JustifyContent::FlexEnd => Align::End,
        JustifyContent::Center => Align::Center,
        JustifyContent::SpaceBetween => Align::Between,
        JustifyContent::SpaceAround => Align::Around,
        JustifyContent::SpaceEvenly => Align::Evenly,
    };
    let ac = match bs.align_content {
        AlignContent::FlexStart => Align::Start,
        AlignContent::FlexEnd => Align::End,
        AlignContent::Center => Align::Center,
        AlignContent::Stretch => Align::Stretch,
        AlignContent::SpaceBetween => Align::Between,
        AlignContent::SpaceAround => Align::Around,
        AlignContent::SpaceEvenly => Align::Evenly,
    };
    let x = positions(&mut g.tracks[0], g.gaps[0], Some(width), 0.0, f32::INFINITY, jc);
    let mut fragments: Vec<(Constraint, Frag<'a>)> = Vec::with_capacity(g.items.len());
    let mut heights = Vec::with_capacity(g.items.len());
    let mut baselines = vec![0.0f32; g.tracks[1].len()];
    let mut descents = baselines.clone();
    for it in &g.items {
        let s = &it.node.style.box_style;
        let w = x.size(&it.area[0]);
        let e = box_edges(&it.node.style, w);
        let replaced = matches!(it.node.kind, BoxKind::Replaced(_));
        let justify = s.justify_self.resolve(bs.justify_items);
        let ratio = s.aspect_ratio.effective(None).is_some();
        let vertical_stretch = s.align_self.resolve(bs.align_items) == AlignItems::Stretch && !e.auto[0] && !e.auto[2];
        let normal_width = !replaced && !(ratio && (vertical_stretch || !s.height.is_auto()));
        let width_mode = if (justify == JustifyItems::Stretch || (normal_width && justify == JustifyItems::Normal))
            && s.width.is_auto()
            && !e.auto[3]
            && !e.auto[1]
        {
            let pb = e.pb_width();
            let (lo, hi) = min_max(&s.min_width, &s.max_width, Some(w), pb, s.box_sizing);
            WidthMode::Forced(clamp(w - e.margin.horizontal() - pb, lo, hi) + pb)
        } else {
            WidthMode::FitContent
        };
        let c = Constraint { cb_width: w, cb_height: None, width: width_mode, forced_height: None, independent: true };
        let f = layout_box(ctx, it.node, &c);
        let h = f.size.height + f.margin.vertical();
        heights.push(Contribution { span: it.area[1].clone(), min: h, max: h });
        if s.align_self.resolve(bs.align_items) == AlignItems::Baseline && !e.auto[0] && !e.auto[2] {
            let r = it.area[1].start;
            let asc = f.margin.top + f.first_baseline.unwrap_or(f.size.height);
            baselines[r] = baselines[r].max(asc);
            if it.area[1].len() == 1 {
                descents[r] = descents[r].max(h - asc);
            }
        }
        fragments.push((c, f));
    }
    for (r, (&ascent, &descent)) in baselines.iter().zip(&descents).enumerate() {
        let h = ascent + descent;
        if h > 0.0 {
            heights.push(Contribution { span: r..r + 1, min: h, max: h });
        }
    }
    size_intrinsic(&mut g.tracks[1], g.gaps[1], &mut heights);
    let y = positions(&mut g.tracks[1], g.gaps[1], height, min_h, max_h, ac);
    let mut inner = Inner::empty();
    let used = |axis: usize| g.tracks[axis][g.explicit[axis].clone()].iter().map(|t| t.base).collect();
    inner.grid_tracks = Some((used(0), used(1)));
    inner.height = y.extent;
    inner.collapse_through = false;
    inner
        .abs
        .extend(b.children.iter().filter(|c| c.is_out_of_flow()).map(|b| AbsPending {
            b, static_pos: Point::ZERO, stacking_parent_order: None,
        }));
    for (it, (mut c, mut f)) in g.items.iter().zip(fragments) {
        let s = &it.node.style.box_style;
        let w = c.cb_width;
        let h = y.size(&it.area[1]);
        let e = box_edges(&it.node.style, w);
        let align = s.align_self.resolve(bs.align_items);
        c.cb_height = Some(h);
        let replaced = matches!(it.node.kind, BoxKind::Replaced(_));
        let ratio = s.aspect_ratio.effective(None).is_some();
        let fit_width = matches!(c.width, WidthMode::FitContent) && s.width.is_auto();
        let normal_height = !replaced && (!ratio || fit_width);
        let stretch = (align == AlignItems::Stretch || (normal_height && align == AlignItems::Normal))
            && s.height.is_auto() && !e.auto[0] && !e.auto[2];
        if stretch {
            let pb = e.pb_height();
            let (lo, hi) = min_max(&s.min_height, &s.max_height, Some(h), pb, s.box_sizing);
            c.forced_height = Some(clamp(h - e.margin.vertical() - pb, lo, hi) + pb);
        }
        // A stretched row can give a fit-content item its width through its ratio.
        let width_from_height = !replaced && fit_width && ratio;
        if s.height.has_percent()
            || s.min_height.has_percent()
            || s.max_height.has_percent()
            || c.forced_height.is_some_and(|want| width_from_height
                || ((f.size.height - want).abs() > EPS && height_sensitive(it.node)))
        {
            f = layout_box(ctx, it.node, &c);
        } else if let Some(want) = c.forced_height {
            f.size.height = want;
        }
        let ix = match s.justify_self.resolve(bs.justify_items) {
            JustifyItems::End => Align::End,
            JustifyItems::Center => Align::Center,
            _ => Align::Start,
        };
        let iy = match align {
            AlignItems::FlexEnd => Align::End,
            AlignItems::Center => Align::Center,
            _ => Align::Start,
        };
        let dx = margin_offset(w - f.size.width - e.margin.horizontal(), e.auto[3], e.auto[1], ix);
        let dy = if align == AlignItems::Baseline && !e.auto[0] && !e.auto[2] {
            baselines[it.area[1].start] - e.margin.top - f.first_baseline.unwrap_or(f.size.height)
        } else {
            margin_offset(h - f.size.height - e.margin.vertical(), e.auto[0], e.auto[2], iy)
        };
        f.pos =
            Point::new(x.start[it.area[0].start] + e.margin.left + dx, y.start[it.area[1].start] + e.margin.top + dy);
        if inner.first_baseline.is_none() {
            inner.first_baseline = f.first_baseline.map(|v| f.pos.y + v).or(Some(f.pos.y + f.size.height));
        }
        inner.last_baseline = Some(f.pos.y + f.last_baseline.unwrap_or(f.size.height));
        inner.children.push(f);
    }
    inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_web_css::{GridAutoFlow, GridLine, LengthPercentage};

    #[test]
    fn footer_spanning_full_row_follows_auto_items() {
        use crate::{box_tree::build_box_tree, LayoutInputNode};
        use makepad_web_css::{ComputedStyle, Display};
        let mut shell = ComputedStyle::default();
        shell.box_style.display = Display::Grid;
        shell.box_style.grid_template_columns =
            vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Auto)); 2];
        let mut footer = ComputedStyle::default();
        footer.box_style.grid_column_start = GridLine::Line(1);
        footer.box_style.grid_column_end = GridLine::Line(-1);
        let children = vec![LayoutInputNode::element(1,"aside",Default::default(),vec![]),
            LayoutInputNode::element(2,"main",Default::default(),vec![]),
            LayoutInputNode::element(3,"footer",footer,vec![])];
        let input = LayoutInputNode::element(0,"div",shell,children);
        let tree = build_box_tree(&input).unwrap();
        let grid = Grid::new(&tree,None,None);
        assert_eq!(grid.items[0].area, [0..1, 0..1]);
        assert_eq!(grid.items[1].area, [1..2, 0..1]);
        assert_eq!(grid.items[2].area, [0..2, 1..2]);
    }

    #[test]
    fn repeat_counts_include_other_tracks_and_pattern_gutters() {
        let size = TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(40.0)));
        let entries =
            [TrackEntry::Size(size.clone()), TrackEntry::Repeat(TrackRepeat::AutoFill, vec![size.clone(), size])];
        assert_eq!(expand(&entries, Some(250.0), 10.0).0.len(), 5);
        assert_eq!(expand(&entries, None, 10.0).0.len(), 3);
    }

    #[test]
    fn used_explicit_tracks_after_auto_repeat_and_placement() {
        use crate::{compute_layout, LayoutInputNode};
        use makepad_web_css::{ComputedStyle, Display, LengthOrAuto};
        use makepad_web_types::{FixedTextMeasurer, Size};

        let px = |n| TrackSize::Single(TrackBreadth::Length(LengthPercentage::Px(n)));
        for (width, columns, placements, expected_cols, expected_row) in [
            (400.0, vec![TrackEntry::Repeat(TrackRepeat::AutoFit, vec![px(100.0)])],
             [(0, 0), (0, 0)], vec![100.0, 100.0, 0.0, 0.0], 60.0),
            (200.0, vec![TrackEntry::Size(px(30.0)), TrackEntry::Repeat(TrackRepeat::AutoFill, vec![px(50.0)])],
             [(-6, -3), (6, 3)], vec![30.0, 50.0, 50.0, 50.0], 36.0),
        ] {
            let mut s = ComputedStyle::default();
            s.box_style.display = Display::Grid;
            s.box_style.height = LengthOrAuto::px(60.0);
            s.box_style.grid_template_columns = columns;
            s.box_style.grid_template_rows = vec![TrackEntry::Size(TrackSize::Single(TrackBreadth::Fr(1.0)))];
            let kids = placements.into_iter().enumerate().map(|(i, (column, row))| {
                let mut s = ComputedStyle::default();
                s.box_style.height = LengthOrAuto::px(12.0);
                if column != 0 {
                    s.box_style.grid_column_start = GridLine::Line(column);
                    s.box_style.grid_row_start = GridLine::Line(row);
                }
                LayoutInputNode::element(i as u32 + 1, "div", s, vec![])
            }).collect();
            let grid = LayoutInputNode::element(0, "div", s, kids);
            let tree = compute_layout(&grid, Size::new(width, 100.0), &mut FixedTextMeasurer);
            let (cols, rows) = tree.root().unwrap().grid_tracks.as_ref().unwrap();
            assert_eq!(cols, &expected_cols, "used explicit columns at width {width}");
            assert_eq!(rows, &[expected_row], "explicit row after implicit rows are sized");
        }
    }

    #[test]
    fn negative_grid_end_and_flexible_track_freeze() {
        let req = request(&GridLine::Line(1), &GridLine::Line(-1), 4, &[]);
        assert_eq!((req.start, req.count), (Some(0), 4));
        let req = request(&GridLine::Span(2), &GridLine::Span(4), 4, &[]);
        assert_eq!((req.start, req.count), (None, 2), "two spans drop the end one");
        let names = [("a".to_string(), 1), ("a-end".to_string(), 3)];
        let req = request(&GridLine::Named("a".into(), 0), &GridLine::Named("a".into(), 0), 4, &names);
        assert_eq!((req.start, req.count), (Some(1), 2), "a bare name prefers the -end line on the end side");
        let fr = Track::new(&TrackSize::Single(TrackBreadth::Fr(1.0)), Some(110.0), false);
        let mut tracks = [fr.clone(), fr];
        tracks[0].base = 80.0;
        flex(&mut tracks, 110.0);
        assert_eq!((tracks[0].base, tracks[1].base), (80.0, 30.0));
    }
    #[test]
    fn dense_unit_items_fill_in_order_and_overlapping_spans_use_sparse_rows() {
        use crate::{box_tree::build_box_tree, grid_place::Slots};
        use crate::LayoutInputNode;
        use makepad_web_css::{ComputedStyle, Display};

        let mut style = ComputedStyle::default();
        style.box_style.display = Display::Grid;
        style.box_style.grid_auto_flow = GridAutoFlow::RowDense;
        style.box_style.grid_template_columns =
            vec![TrackEntry::Repeat(TrackRepeat::Count(7), vec![TrackSize::Single(TrackBreadth::Auto)])];
        let child = ComputedStyle::default();
        let children = (1..=35).map(|id| LayoutInputNode::element(id, "div", child.clone(), vec![])).collect();
        let input = LayoutInputNode::element(0, "div", style, children);
        let b = build_box_tree(&input).unwrap();
        let g = Grid::new(&b, None, None);
        assert_eq!(g.items.len(), 35);
        for (i, it) in g.items.iter().enumerate() {
            assert_eq!((it.area[0].start, it.area[1].start), (i % 7, i / 7));
        }
        let mut slots = Slots::default();
        let entire = 0..MAX_GRID_TRACKS;
        slots.occupy(entire.clone(), entire.clone());
        slots.occupy(entire.clone(), entire.clone());
        slots.occupy(10..20, 1..900);
        assert_eq!(slots.next_minor(entire.clone(), 999..1000), Some(MAX_GRID_TRACKS));
        assert_eq!(slots.used.len(), MAX_GRID_TRACKS, "overlapping full-grid spans stay sparse");
    }
}
