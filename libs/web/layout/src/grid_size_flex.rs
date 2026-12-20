#![forbid(unsafe_code)]
//! Grid track maximization, flexible sizing, and final line positions.

use super::{Contribution, Maximum, Track};
use crate::bfc::{clamp, EPS};
use std::ops::Range;

pub(crate) fn gutter(tracks: &[Track], gap: f32) -> f32 {
    tracks.iter().filter(|t| !t.collapsed).count().saturating_sub(1) as f32 * gap
}

pub(crate) fn fixed_breadth(t: &Track) -> bool {
    t.collapsed || (t.min == super::Minimum::Fixed && t.max == Maximum::Fixed && (t.limit - t.base).abs() <= EPS)
}

pub(crate) fn definite_row_span_height(
    g: &crate::grid::Grid<'_>, span: &Range<usize>, grid_h: Option<f32>, align: makepad_web_css::AlignContent,
) -> Option<f32> {
    use makepad_web_css::AlignContent;
    if let Some(p) = g.shared[1].as_ref().and_then(|a| a.positions.as_ref()) { return Some(p.size(span)); }
    let tracks = &g.tracks[1];
    let row_span = &tracks[span.clone()];
    let gap = g.gaps[1];
    let distributed = span.len() > 1 && matches!(align, AlignContent::SpaceBetween | AlignContent::SpaceAround | AlignContent::SpaceEvenly);
    if row_span.iter().all(fixed_breadth) && !(distributed && grid_h.is_some()) {
        return Some(row_span.iter().map(|t| t.base).sum::<f32>() + gutter(row_span, gap));
    }
    let h = grid_h?;
    let mut active = tracks.iter().filter(|t| !t.collapsed);
    if active.clone().count() == 1 && align == AlignContent::Stretch && row_span.iter().any(|t| !t.collapsed && t.max == Maximum::Auto) {
        return Some(h);
    }
    if active.all(|t| t.max == Maximum::Fixed || t.max.is_flex()) {
        let align = match align {
            AlignContent::SpaceAround => Align::Around,
            AlignContent::SpaceBetween => Align::Between,
            AlignContent::SpaceEvenly => Align::Evenly,
            _ => Align::Start,
        };
        // Use the ordinary maximization, flex fraction and gutter distribution
        // on a preview. The tracks used for intrinsic sizing stay untouched.
        return Some(positions(&mut tracks.clone(), gap, Some(h), 0.0, f32::INFINITY, align, false, &[]).size(span));
    }
    row_span.iter().all(fixed_breadth).then(|| row_span.iter().map(|t| t.base).sum::<f32>() + gutter(row_span, gap))
}

/// Grid 1 §11.6: Maximize non-flexible tracks within their growth limits.
pub(crate) fn maximize(tracks: &mut [Track], free: f32) {
    if free <= 0.0 {
        return;
    }
    let mut capacities: Vec<_> = tracks
        .iter()
        .filter(|t| !t.collapsed && !t.max.is_flex() && t.limit > t.base)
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
    for t in tracks.iter_mut().filter(|t| !t.collapsed && !t.max.is_flex()) {
        t.base = (t.base + level).min(t.limit);
    }
}

/// Grid 1 §11.7.1: Find the Size of an `fr` for `tracks[indices]` filling `space`
/// (where `space` includes gutters inside `indices` when `include_gutter` is true).
pub(crate) fn find_fr_size(tracks: &[Track], indices: Range<usize>, gap: f32, space: f32, include_gutter: bool) -> f32 {
    let slice = &tracks[indices];
    let mut flex_tracks: Vec<(usize, f32)> = slice
        .iter()
        .enumerate()
        .filter_map(|(i, t)| match t.max {
            Maximum::Flex(f) if f > 0.0 && !t.collapsed => Some((i, f)),
            _ => None,
        })
        .collect();
    if flex_tracks.is_empty() {
        return 0.0;
    }
    flex_tracks.sort_by(|(a, af), (b, bf)| (slice[*b].base / bf).total_cmp(&(slice[*a].base / af)));
    let gutters = if include_gutter { gutter(slice, gap) } else { 0.0 };
    let mut leftover = space - gutters - slice.iter().map(|t| t.base).sum::<f32>()
        + flex_tracks.iter().map(|(i, _)| slice[*i].base).sum::<f32>();
    let mut factors: f32 = flex_tracks.iter().map(|(_, f)| *f).sum();
    for &(i, f) in &flex_tracks {
        let fr = (leftover / factors.max(1.0)).max(0.0);
        if f * fr >= slice[i].base {
            return fr;
        }
        leftover -= slice[i].base;
        factors -= f;
    }
    0.0
}

pub(crate) fn flex(tracks: &mut [Track], available: f32) {
    let mut flex_tracks: Vec<_> = tracks
        .iter()
        .enumerate()
        .filter_map(|(i, t)| match t.max {
            Maximum::Flex(f) if f > 0.0 && !t.collapsed => Some((i, f)),
            _ => None,
        })
        .collect();
    flex_tracks.sort_by(|(a, af), (b, bf)| (tracks[*b].base / bf).total_cmp(&(tracks[*a].base / af)));
    let mut space =
        available - tracks.iter().map(|t| t.base).sum::<f32>() + flex_tracks.iter().map(|(i, _)| tracks[*i].base).sum::<f32>();
    let mut factors = flex_tracks.iter().map(|(_, f)| f).sum::<f32>();
    for (j, &(i, f)) in flex_tracks.iter().enumerate() {
        let fr = (space / factors.max(1.0)).max(0.0);
        if f * fr >= tracks[i].base {
            for &(k, factor) in &flex_tracks[j..] {
                tracks[k].base = tracks[k].base.max(factor * fr);
            }
            break;
        }
        space -= tracks[i].base;
        factors -= f;
    }
}

/// Grid 1 §11.7 indefinite size (min-content when `is_max` is false, max-content when true).
pub(crate) fn indefinite_size(tracks: &[Track], gap: f32, contribs: &[Contribution], is_max: bool) -> f32 {
    if !is_max {
        // Grid 1 §11.7: under a min-content constraint, flexible tracks are not expanded;
        // their intrinsic minimums were already incorporated into `base` during §11.5.
        return tracks.iter().filter(|t| !t.collapsed).map(|t| t.base).sum::<f32>() + gutter(tracks, gap);
    }
    let mut preview = tracks.to_vec();
    for t in preview.iter_mut().filter(|t| !t.collapsed && !t.max.is_flex()) {
        t.base = t.limit;
    }
    let mut fr = 0.0f32;
    for t in preview.iter().filter(|t| !t.collapsed) {
        if let Maximum::Flex(f) = t.max {
            if f > 0.0 {
                fr = fr.max(if f > 1.0 { t.base / f } else { t.base });
            }
        }
    }
    for c in contribs {
        if preview[c.span.clone()].iter().any(|t| !t.collapsed && matches!(t.max, Maximum::Flex(f) if f > 0.0)) {
            fr = fr.max(super::find_fr_size(&preview, c.span.clone(), gap, c.max, true));
        }
    }
    preview
        .iter()
        .filter(|t| !t.collapsed)
        .map(|t| match t.max {
            Maximum::Flex(f) => t.base.max(fr * f),
            _ => t.base,
        })
        .sum::<f32>()
        + gutter(&preview, gap)
}

pub(crate) fn intrinsic_column_sizes(tracks: &mut [Track], gap: f32, values: &mut [Contribution]) -> (f32, f32) {
    let needs_max_pass = values.iter().any(|c| c.span.len() >= 2)
        && tracks.iter().any(|t| !t.collapsed && (t.min == super::Minimum::Auto || t.max.is_flex()));
    let max_tracks = needs_max_pass.then(|| tracks.to_vec());
    super::size_intrinsic(tracks, gap, values, 1);
    let min = indefinite_size(tracks, gap, values, false);
    let max = if let Some(mut mt) = max_tracks {
        super::size_intrinsic(&mut mt, gap, values, 2);
        indefinite_size(&mt, gap, values, true).max(min)
    } else {
        indefinite_size(tracks, gap, values, true).max(min)
    };
    (min, max)
}

#[derive(Clone, Copy)]
pub(crate) enum Align {
    Start,
    End,
    Center,
    Between,
    Around,
    Evenly,
    Stretch,
}

pub(crate) fn aligned_offsets(align: Align, room: f32, count: usize, safe: bool) -> (f32, f32) {
    if safe && room < 0.0 {
        return (0.0, 0.0);
    }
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

#[derive(Clone, PartialEq)]
pub(crate) struct Positions {
    pub spacing: f32,
    pub start: Vec<f32>,
    pub end: Vec<f32>,
    pub extent: f32,
}

impl Positions {
    pub(crate) fn size(&self, r: &Range<usize>) -> f32 {
        (self.end[r.end - 1] - self.start[r.start]).max(0.0)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn positions(
    tracks: &mut [Track],
    gap: f32,
    available: Option<f32>,
    min: f32,
    max: f32,
    align: Align,
    safe: bool,
    contribs: &[Contribution],
) -> Positions {
    let gaps = gutter(tracks, gap);
    let natural = match available {
        Some(size) => {
            let track_space = size - gaps;
            super::maximize(tracks, track_space - tracks.iter().map(|t| t.base).sum::<f32>());
            super::flex(tracks, track_space);
            size
        }
        None => {
            // Grid 1 §11.6: under an indefinite size, non-flexible tracks always
            // maximize to their growth limits (ignoring container max-size).
            for t in tracks.iter_mut().filter(|t| !t.collapsed && !t.max.is_flex()) {
                t.base = t.limit;
            }
            let natural = clamp(indefinite_size(tracks, gap, contribs, true), min, max);
            super::flex(tracks, natural - gaps);
            natural
        }
    };
    let track_space = natural - gaps;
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
    let (mut at, extra) = aligned_offsets(align, room, tracks.iter().filter(|t| !t.collapsed).count(), safe);
    let mut first = true;
    let mut p = Positions { spacing: gap + extra, start: Vec::new(), end: Vec::new(), extent: natural };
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
