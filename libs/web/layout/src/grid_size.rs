#![forbid(unsafe_code)]
//! CSS Grid 1 §11 track sizing algorithm: track initialization, auto-repeat
//! expansion, intrinsic sizing (§11.5), track maximization (§11.6), and
//! flexible track resolution (§11.7).

use crate::bfc::{box_edges, clamp, content_size, min_max, natural_size, natural_ratio, ratio_box, ratio_w, resolve_width_value, Ctx, EPS};
use crate::box_tree::BoxKind;
use crate::grid::{ non_stretch_replaced, scrolls_axis, Grid};
use crate::grid_place::Item;
use crate::paintable::PaintContent;
use makepad_web_css::{AlignContent, AlignItems, JustifyItems, LengthOrAuto, LengthPercentage};
use makepad_web_css::{TrackBreadth, TrackEntry, TrackRepeat, TrackSize, MAX_GRID_TRACKS};
use std::ops::Range;

#[path = "grid_size_flex.rs"]
mod size_flex;
pub(crate) use size_flex::{aligned_offsets, definite_row_span_height, find_fr_size, fixed_breadth, flex, gutter, indefinite_size, intrinsic_column_sizes, maximize, positions, Align, Positions};

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Minimum {
    Fixed,
    Auto,
    MinContent,
    MaxContent,
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Maximum {
    Fixed,
    Auto,
    MinContent,
    MaxContent,
    Fit(f32),
    Flex(f32),
}

impl Maximum {
    pub(crate) fn is_intrinsic(self) -> bool {
        matches!(self, Maximum::Auto | Maximum::MinContent | Maximum::MaxContent | Maximum::Fit(_))
    }

    pub(crate) fn is_flex(self) -> bool {
        matches!(self, Maximum::Flex(_))
    }
}

#[derive(Clone)]
pub(crate) struct Track {
    pub spec: TrackSize,
    pub min: Minimum,
    pub max: Maximum,
    pub base: f32,
    /// `f32::INFINITY` while unbounded during §11.5; finalized to `>= base` in §11.5.5.
    pub limit: f32,
    pub auto_fit: bool,
    pub collapsed: bool,
    pub has_percent: bool,
}

pub(crate) use crate::sizing::lp_has_percent;

pub(crate) fn lp_resolve_opt(v: &LengthPercentage, available: Option<f32>) -> Option<f32> {
    match available {
        Some(basis) => Some(v.resolve(basis)),
        None if lp_has_percent(v) => None,
        None => Some(v.resolve(0.0)),
    }
}

impl Track {
    pub(crate) fn new(size: &TrackSize, available: Option<f32>, auto_fit: bool) -> Self {
        use TrackBreadth as B;
        let auto = B::Auto;
        let (lo, hi) = match size {
            TrackSize::Single(fr @ B::Fr(_)) => (&auto, fr),
            TrackSize::Single(b) => (b, b),
            TrackSize::MinMax(lo, hi) => (lo, hi),
            TrackSize::FitContent(_) => (&auto, &auto),
        };
        let has_percent = match size {
            TrackSize::Single(B::Length(v)) | TrackSize::FitContent(v) => lp_has_percent(v),
            TrackSize::MinMax(a, b) => {
                matches!(a, B::Length(v) if lp_has_percent(v))
                    || matches!(b, B::Length(v) if lp_has_percent(v))
            }
            _ => false,
        };
        let (min, base) = match lo {
            B::Length(v) => {
                lp_resolve_opt(v, available).map_or((Minimum::Auto, 0.0), |v| (Minimum::Fixed, v.max(0.0)))
            }
            B::MaxContent => (Minimum::MaxContent, 0.0),
            B::MinContent => (Minimum::MinContent, 0.0),
            _ => (Minimum::Auto, 0.0),
        };
        let (mut max, mut limit) = match hi {
            B::Length(v) => lp_resolve_opt(v, available)
                .map_or((Maximum::Auto, f32::INFINITY), |v| (Maximum::Fixed, v.max(base))),
            B::MinContent => (Maximum::MinContent, f32::INFINITY),
            B::MaxContent => (Maximum::MaxContent, f32::INFINITY),
            B::Fr(n) => (Maximum::Flex(n.max(0.0)), f32::INFINITY),
            B::Auto => (Maximum::Auto, f32::INFINITY),
        };
        if let TrackSize::FitContent(v) = size {
            max = match lp_resolve_opt(v, available) {
                Some(cap) => Maximum::Fit(cap.max(0.0)),
                None => Maximum::Auto,
            };
            limit = f32::INFINITY;
        }
        Self { spec: size.clone(), min, max, base, limit, auto_fit, collapsed: false, has_percent }
    }
}

fn repeat_floor(pattern: &[TrackSize], available: Option<f32>, gap: f32) -> f32 {
    let breadth = |size| {
        let track = Track::new(size, available, false);
        if track.max == Maximum::Fixed { track.limit } else { track.base }
    };
    pattern.iter().map(breadth).sum::<f32>() + pattern.len().saturating_sub(1) as f32 * gap
}

/// Space occupied by one track-list repetition and by the rest of the
/// template, each including the gutter after its last track.
pub(crate) struct RepeatSpace {
    pub pitch: f32,
    pub outside: f32,
}

pub(crate) fn expand_bounded(
    entries: &[TrackEntry],
    available: Option<f32>,
    min_avail: f32,
    max_avail: f32,
    gap: f32,
    repeat_names: Option<&[(usize, Vec<Vec<String>>)]>,
    intrinsic: Option<RepeatSpace>,
) -> (Vec<Track>, Vec<(String, usize)>) {
    // Grid 1 §7.2.3.2 & Sizing 3: min-size wins over max-size when both are definite.
    let eff_max = if max_avail.is_finite() { max_avail.max(min_avail) } else { max_avail };
    let eff_avail = available.or_else(|| {
        if eff_max.is_finite() {
            Some(eff_max)
        } else if min_avail > 0.0 {
            Some(min_avail)
        } else {
            None
        }
    });
    let mut other_size = 0.0;
    for entry in entries {
        let (pattern, count): (&[_], usize) = match entry {
            TrackEntry::Size(size) => (std::slice::from_ref(size), 1),
            TrackEntry::Repeat(TrackRepeat::Count(n), pattern) => (pattern, usize::from(*n)),
            _ => continue,
        };
        other_size += (repeat_floor(pattern, eff_avail, gap) + gap) * count as f32;
    }
    let (mut tracks, mut names) = (Vec::new(), Vec::new());
    for (entry_idx, entry) in entries.iter().enumerate() {
        let (pattern, n, fit, is_repeat): (&[_], usize, bool, bool) = match entry {
            TrackEntry::LineNames(list) => {
                names.extend(list.iter().map(|n| (n.clone(), tracks.len())));
                continue;
            }
            TrackEntry::Size(size) => (std::slice::from_ref(size), 1, false, false),
            TrackEntry::Repeat(TrackRepeat::Count(n), sizes) => (sizes, usize::from(*n).max(1), false, true),
            TrackEntry::Repeat(kind, sizes) => {
                let (outside, pitch) = match &intrinsic {
                    Some(space) => (space.outside, space.pitch),
                    None => (other_size, repeat_floor(sizes, eff_avail, gap).max(1.0) + gap),
                };
                let n = eff_avail.map_or(1.0, |v| {
                    let count = (v - outside + gap) / pitch;
                    if available.is_none() && !eff_max.is_finite() { count.ceil() } else { count.floor() }
                });
                (sizes, n.clamp(1.0, MAX_GRID_TRACKS as f32) as usize, *kind == TrackRepeat::AutoFit, true)
            }
        };
        let base_track = tracks.len();
        let count = n.saturating_mul(pattern.len()).min(MAX_GRID_TRACKS - base_track);
        if is_repeat {
            if let Some(lns) = repeat_names.and_then(|list| list.iter().find(|(i, _)| *i == entry_idx).map(|(_, v)| v.as_slice())) {
                let max_line = base_track + count;
                for rep in 0..n {
                    let start_line = base_track + rep * pattern.len();
                    if start_line >= max_line {
                        break;
                    }
                    for (slot, list) in lns.iter().enumerate() {
                        let line = start_line + slot;
                        if line <= max_line {
                            names.extend(list.iter().map(|nm| (nm.clone(), line)));
                        }
                    }
                }
            }
        }
        tracks.extend(pattern.iter().cycle().take(count).map(|size| Track::new(size, available, fit)));
        if tracks.len() == MAX_GRID_TRACKS {
            break;
        }
    }
    (tracks, names)
}

pub(crate) fn implicit(sizes: &[TrackSize], index: isize, available: Option<f32>) -> Track {
    let auto = TrackSize::Single(TrackBreadth::Auto);
    let size = if sizes.is_empty() { &auto } else { &sizes[index.rem_euclid(sizes.len() as isize) as usize] };
    Track::new(size, available, false)
}

#[derive(Clone)]
pub(crate) struct Contribution {
    pub span: Range<usize>,
    pub auto_min: f32,
    pub outer_pb: f32,
    pub is_auto_min: bool,
    pub min: f32,
    pub max: f32,
}

impl Contribution {
    pub(crate) fn add_outer(&mut self, amount: f32) {
        self.auto_min += amount;
        self.outer_pb += amount;
        self.min += amount;
        self.max += amount;
    }
}

fn clamped_auto_min(c: &Contribution, span: &[Track], gap: f32) -> f32 {
    if c.is_auto_min && span.iter().all(|t| t.max == Maximum::Fixed) {
        let fixed_max: f32 = span.iter().map(|t| t.limit).sum::<f32>() + gutter(span, gap);
        let content_cap = (fixed_max - c.outer_pb).max(0.0);
        c.outer_pb + (c.auto_min - c.outer_pb).max(0.0).min(content_cap)
    } else {
        c.auto_min
    }
}

/// Grid 1 §11.5.1 water-filling distribution of `extra` across `affected`
/// tracks in `span`, respecting growth limits (or `fit-content()` caps) before
/// spilling over into `beyond` tracks.
fn distribute_extra(
    span: &[Track],
    extra: f32,
    for_limits: bool,
    affected: &[usize],
    beyond: &[usize],
    flex_proportional: bool,
    growable: &[bool],
) -> Vec<f32> {
    let mut inc = vec![0.0f32; span.len()];
    if extra <= 0.0 || affected.is_empty() {
        return inc;
    }
    if flex_proportional {
        let sum_f: f32 = affected
            .iter()
            .map(|&k| match span[k].max {
                Maximum::Flex(f) => f,
                _ => 0.0,
            })
            .sum();
        if sum_f > 0.0 {
            for &k in affected {
                if let Maximum::Flex(f) = span[k].max {
                    inc[k] = extra * (f / sum_f);
                }
            }
        } else {
            let share = extra / affected.len() as f32;
            for &k in affected {
                inc[k] = share;
            }
        }
        return inc;
    }

    let mut remaining = extra;
    let mut active: Vec<usize> = affected.to_vec();
    let has_inf_limit = for_limits && affected.iter().any(|&k| !span[k].limit.is_finite() || growable.get(k) == Some(&true));
    let fit_cap = |t: &Track| -> f32 {
        match t.max {
            Maximum::Fit(cap) => cap.max(t.base),
            _ => f32::INFINITY,
        }
    };
    let cap_of = |k: usize| -> f32 {
        let t = &span[k];
        if for_limits {
            if has_inf_limit && t.limit.is_finite() && growable.get(k) != Some(&true) {
                t.limit
            } else {
                fit_cap(t)
            }
        } else {
            t.limit
        }
    };
    let cur_of = |t: &Track| -> f32 {
        if for_limits {
            if t.limit.is_finite() { t.limit } else { t.base }
        } else {
            t.base
        }
    };

    while remaining > EPS && !active.is_empty() {
        let share = remaining / active.len() as f32;
        let mut min_headroom = f32::INFINITY;
        for &k in &active {
            let cap = cap_of(k);
            let head = if cap.is_finite() { (cap - (cur_of(&span[k]) + inc[k])).max(0.0) } else { f32::INFINITY };
            min_headroom = min_headroom.min(head);
        }
        let step = share.min(min_headroom);
        for &k in &active {
            inc[k] += step;
        }
        remaining = (remaining - step * active.len() as f32).max(0.0);
        if min_headroom.is_finite() && min_headroom <= share + EPS {
            active.retain(|&k| {
                let cap = cap_of(k);
                !cap.is_finite() || cur_of(&span[k]) + inc[k] + EPS < cap
            });
        } else {
            break;
        }
    }

    if for_limits && has_inf_limit && remaining > EPS {
        let mut active2: Vec<usize> = affected
            .iter()
            .copied()
            .filter(|&k| {
                let cap = fit_cap(&span[k]);
                !cap.is_finite() || cur_of(&span[k]) + inc[k] + EPS < cap
            })
            .collect();
        while remaining > EPS && !active2.is_empty() {
            let share = remaining / active2.len() as f32;
            let mut min_headroom = f32::INFINITY;
            for &k in &active2 {
                let cap = fit_cap(&span[k]);
                let head = if cap.is_finite() { (cap - (cur_of(&span[k]) + inc[k])).max(0.0) } else { f32::INFINITY };
                min_headroom = min_headroom.min(head);
            }
            let step = share.min(min_headroom);
            for &k in &active2 {
                inc[k] += step;
            }
            remaining = (remaining - step * active2.len() as f32).max(0.0);
            if min_headroom.is_finite() && min_headroom <= share + EPS {
                active2.retain(|&k| {
                    let cap = fit_cap(&span[k]);
                    !cap.is_finite() || cur_of(&span[k]) + inc[k] + EPS < cap
                });
            } else {
                break;
            }
        }
    }

    // Grid 2 §12.5.1, distribution to non-affected tracks. A fixed
    // minimum with an unresolved intrinsic maximum has unlimited headroom.
    // If these are the only other tracks with room, they absorb the entire
    // remainder equally, without changing any established growth limit.
    if !for_limits && remaining > EPS && affected.len() < span.len() {
        let others = span.iter().enumerate().filter(|(k, t)| {
            !t.collapsed && t.limit > t.base && affected.binary_search(k).is_err()
        });
        let count = others.clone().count();
        if count > 0 && others.clone().all(|(_, t)| t.min == Minimum::Fixed && t.max.is_intrinsic() && t.limit.is_infinite()) {
            for (k, _) in others { inc[k] += remaining / count as f32; }
            return inc;
        }
    }

    if !for_limits && remaining > EPS {
        let targets = if beyond.is_empty() { affected } else { beyond };
        let share = remaining / targets.len() as f32;
        for &k in targets {
            inc[k] += share;
        }
    }
    inc
}

/// Grid 1 §11.5: Resolve Intrinsic Track Sizes.
/// `intrinsic_mode`: `0` = definite layout, `1` = min-content intrinsic sizing
/// (where `auto` minimums on flex-crossing tracks behave as `min-content`),
/// `2` = max-content intrinsic sizing (where `auto` minimums on spanning items
/// are also sized by max-content contributions).
pub(crate) fn size_intrinsic(tracks: &mut [Track], gap: f32, values: &mut [Contribution], intrinsic_mode: u8) {
    let max_content = intrinsic_mode == 2;
    let min_content = intrinsic_mode == 1;
    // §11.5.2: Non-spanning items (span == 1) that do not cross a flexible track.
    for c in values.iter().filter(|c| c.span.len() == 1) {
        let t = &mut tracks[c.span.start];
        if t.collapsed || t.max.is_flex() {
            continue;
        }
        match t.min {
            Minimum::Auto => {
                let target = if c.is_auto_min && t.max == Maximum::Fixed {
                    c.outer_pb + (c.auto_min - c.outer_pb).max(0.0).min((t.limit - c.outer_pb).max(0.0))
                } else {
                    c.auto_min
                };
                t.base = t.base.max(target);
            }
            Minimum::MinContent => t.base = t.base.max(c.min),
            Minimum::MaxContent => t.base = t.base.max(c.max),
            Minimum::Fixed => {}
        }
        match t.max {
            Maximum::MinContent => {
                t.limit = if t.limit.is_finite() { t.limit.max(c.min) } else { c.min };
            }
            Maximum::MaxContent | Maximum::Auto => {
                t.limit = if t.limit.is_finite() { t.limit.max(c.max) } else { c.max };
            }
            Maximum::Fit(cap) => {
                let v = c.max.min(cap);
                t.limit = if t.limit.is_finite() { t.limit.max(v) } else { v };
            }
            Maximum::Fixed | Maximum::Flex(_) => {}
        }
        if t.limit.is_finite() && t.limit < t.base {
            t.limit = t.base;
        }
    }

    // Partition remaining items into non-flex-crossing spanning (§11.5.3) and flex-crossing (§11.5.4).
    let mut non_flex: Vec<usize> = Vec::new();
    let mut flex_crossing: Vec<usize> = Vec::new();
    for (idx, c) in values.iter().enumerate() {
        if tracks[c.span.clone()].iter().any(|t| !t.collapsed && t.max.is_flex()) {
            flex_crossing.push(idx);
        } else if c.span.len() >= 2 {
            non_flex.push(idx);
        }
    }
    non_flex.sort_by_key(|&i| values[i].span.len());

    // §11.5.3: Spanning items that do not cross flexible tracks, by ascending span length.
    for group in non_flex.chunk_by(|&a, &b| values[a].span.len() == values[b].span.len()) {
        let mut growable = Vec::new();
        for step in 0..5 {
            let for_limits = step >= 3;
            let mut planned_inc = vec![0.0f32; tracks.len()];
            let mut touched_inf = vec![false; tracks.len()];
            for &idx in group {
                let c = &values[idx];
                let span = &tracks[c.span.clone()];
                let target = match step {
                    0 => clamped_auto_min(c, span, gap),
                    1 | 3 => c.min,
                    _ => c.max,
                };
                let affected: Vec<usize> = span
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| {
                        !t.collapsed
                            && match step {
                                0 => matches!(t.min, Minimum::Auto | Minimum::MinContent | Minimum::MaxContent),
                                1 => matches!(t.min, Minimum::MinContent | Minimum::MaxContent),
                                2 => {
                                    t.min == Minimum::MaxContent
                                        || (max_content
                                            && t.min == Minimum::Auto
                                            && matches!(t.max, Maximum::Auto | Maximum::MaxContent))
                                }
                                3 => t.max.is_intrinsic(),
                                _ => matches!(t.max, Maximum::MaxContent | Maximum::Auto | Maximum::Fit(_)),
                            }
                    })
                    .map(|(k, _)| k)
                    .collect();
                if affected.is_empty() {
                    continue;
                }
                let cur_sum: f32 = span
                    .iter()
                    .map(|t| if for_limits && t.limit.is_finite() { t.limit } else { t.base })
                    .sum();
                let extra = target - gutter(span, gap) - cur_sum;
                if for_limits {
                    for &k in &affected {
                        if !span[k].limit.is_finite() {
                            touched_inf[c.span.start + k] = true;
                        }
                    }
                }
                if extra <= 0.0 {
                    continue;
                }
                let beyond: Vec<usize> = if for_limits {
                    Vec::new()
                } else {
                    affected
                        .iter()
                        .copied()
                        .filter(|&k| match step {
                            2 => span[k].max == Maximum::MaxContent,
                            _ => span[k].max.is_intrinsic(),
                        })
                        .collect()
                };
                let growable_span = growable.get(c.span.clone()).unwrap_or(&[]);
                let inc = distribute_extra(span, extra, for_limits, &affected, &beyond, false, growable_span);
                for (k, v) in inc.into_iter().enumerate() {
                    let p = &mut planned_inc[c.span.start + k];
                    *p = p.max(v);
                }
            }
            for (i, t) in tracks.iter_mut().enumerate() {
                if for_limits {
                    let inc = planned_inc[i];
                    if touched_inf[i] {
                        let v = t.base + inc;
                        t.limit = if let Maximum::Fit(cap) = t.max { v.min(cap.max(t.base)) } else { v };
                    } else if inc > 0.0 && t.limit.is_finite() {
                        t.limit += inc;
                    }
                } else if planned_inc[i] > 0.0 {
                    t.base += planned_inc[i];
                    if t.limit.is_finite() && t.limit < t.base {
                        t.limit = t.base;
                    }
                }
            }
            if step == 3 {
                growable = touched_inf;
            }
        }
    }

    // §11.5.4: Items that cross flexible tracks (all spans together, flex-proportional).
    if !flex_crossing.is_empty() {
        for step in 0..3 {
            let mut planned_inc = vec![0.0f32; tracks.len()];
            for &idx in &flex_crossing {
                let c = &values[idx];
                let span = &tracks[c.span.clone()];
                let target = match step {
                    // Grid 1 §6.6: automatic minimum size is 0 (content-box) when spanning >1 track
                    // and at least one is flexible.
                    0 => if c.is_auto_min && c.span.len() > 1 { c.outer_pb } else { c.auto_min },
                    1 => c.min,
                    _ => c.max,
                };
                let affected: Vec<usize> = span
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| {
                        !t.collapsed
                            && t.max.is_flex()
                            && match step {
                                0 => matches!(t.min, Minimum::Auto | Minimum::MinContent | Minimum::MaxContent),
                                1 => {
                                    matches!(t.min, Minimum::MinContent | Minimum::MaxContent)
                                        || (min_content && t.min == Minimum::Auto)
                                }
                                _ => t.min == Minimum::MaxContent,
                            }
                    })
                    .map(|(k, _)| k)
                    .collect();
                if affected.is_empty() {
                    continue;
                }
                let cur_sum: f32 = span.iter().map(|t| t.base).sum();
                let extra = target - gutter(span, gap) - cur_sum;
                if extra <= 0.0 {
                    continue;
                }
                let inc = distribute_extra(span, extra, false, &affected, &[], true, &[]);
                for (k, v) in inc.into_iter().enumerate() {
                    let p = &mut planned_inc[c.span.start + k];
                    *p = p.max(v);
                }
            }
            for (i, t) in tracks.iter_mut().enumerate() {
                if planned_inc[i] > 0.0 {
                    t.base += planned_inc[i];
                    if t.limit.is_finite() && t.limit < t.base {
                        t.limit = t.base;
                    }
                }
            }
        }
    }

    // §11.5.5: Any track with an infinite growth limit now takes its base size.
    for t in tracks.iter_mut() {
        if !t.limit.is_finite() || t.limit < t.base {
            t.limit = t.base;
        }
    }
}

pub(crate) fn column_value(
    ctx: &mut Ctx,
    g: &Grid<'_>,
    it: &Item<'_>,
    justify_items: JustifyItems,
    align_items: AlignItems,
    grid_h: Option<f32>,
    align_content: AlignContent,
    resolved_rows: Option<&Positions>,
) -> Contribution {
    let s = &it.node.style.box_style;
    let e = box_edges(&it.node.style, 0.0);
    let (replaced, nat_ratio) = match &it.node.kind {
        BoxKind::Replaced(r) => {
            let nat = natural_size(ctx, it.node, r);
            (true, natural_ratio(r, nat))
        }
        _ => (false, None),
    };
    let row_span = &g.tracks[1][it.area[1].clone()];
    let row_fixed = row_span.iter().all(|t| t.min == Minimum::Fixed && t.max == Maximum::Fixed);
    let definite_row_h = resolved_rows
        .map(|rows| rows.size(&it.area[1]))
        .or_else(|| definite_row_span_height(g, &it.area[1], grid_h, align_content));
    let (min_h, max_h) = min_max(&s.min_height, &s.max_height, definite_row_h, e.pb_height(), s.box_sizing);
    let align = s.align_self.resolve(align_items);
    let justify = s.justify_self.resolve(justify_items);
    let has_ratio = crate::sizing::effective_ratio(&s.aspect_ratio, nat_ratio).is_some();
    let inline_stretches = !e.auto[3]
        && !e.auto[1]
        && s.width.is_auto()
        && (justify == JustifyItems::Stretch
            || (!non_stretch_replaced(it.node)
                && !(has_ratio && (align == AlignItems::Stretch || !s.height.is_auto()))
                && justify == JustifyItems::Normal));
    let normal_h_ok = !non_stretch_replaced(it.node) && (!has_ratio || !inline_stretches || g.shared[1].as_ref().is_some_and(|a| a.positions.is_some()));
    let stretch_h = definite_row_h
        .filter(|_| {
            (((row_fixed || resolved_rows.is_some()) && !replaced) || !inline_stretches)
                && s.height.is_auto()
                && !e.auto[0]
                && !e.auto[2]
                && (align == AlignItems::Stretch || (normal_h_ok && align == AlignItems::Normal))
        })
        .map(|rh| clamp((rh - e.margin.vertical() - e.pb_height()).max(0.0), min_h, max_h));
    let (mut min, mut max) = match crate::grid_wm::orthogonal_width(ctx, it.node, definite_row_h, stretch_h) {
        Some(w) => (w, w),
        None => crate::sizing::outer_intrinsic_widths_with_height(ctx, it.node, definite_row_h, stretch_h),
    };
    // Non-replaced aspect-ratio item with definite or stretched height still floors
    // by min-content unless overflow clips.
    if s.width.is_auto() && !replaced && !s.clips_overflow() {
        if let Some(r) = crate::sizing::effective_ratio(&s.aspect_ratio, nat_ratio) {
            let spec_h = content_size(&s.height, definite_row_h, e.pb_height(), s.box_sizing)
                .map(|h| clamp(h, min_h, max_h));
            if let Some(h) = spec_h.or(stretch_h) {
                let (min_w, max_w) = min_max(&s.min_width, &s.max_width, None, e.pb_width(), s.box_sizing);
                let tw = clamp(ratio_w(h, r, e.pb_width(), e.pb_height(), ratio_box(s)), min_w, max_w)
                    + e.pb_width()
                    + e.margin.horizontal();
                min = min.max(tw);
                max = max.max(tw);
            }
        }
    }
    let outer_pb = e.pb_width() + e.margin.horizontal();
    let is_form = matches!(&it.node.kind, BoxKind::Replaced(r) if matches!(r.content, PaintContent::Form(_)));
    let x_scrolls = !is_form && scrolls_axis(s.overflow_x);
    let definite_w = content_size(&s.width, None, e.pb_width(), s.box_sizing).is_some()
        || matches!(s.width, LengthOrAuto::MinContent | LengthOrAuto::MaxContent);
    let auto_min = if definite_w {
        min
    } else if s.min_width.is_auto() {
        if x_scrolls { outer_pb } else { min }
    } else {
        let mut intr = || ((min - outer_pb).max(0.0), (max - outer_pb).max(0.0));
        match resolve_width_value(&s.min_width, None, f32::INFINITY, e.pb_width(), e.margin.horizontal(), s.box_sizing, &mut intr) {
            Some(mw) => mw + outer_pb,
            None => outer_pb,
        }
    };
    let is_auto_min = s.min_width.is_auto() && !x_scrolls && (s.width.is_auto() || s.width.has_percent());
    Contribution { span: it.area[0].clone(), auto_min, outer_pb, is_auto_min, min, max }
}
