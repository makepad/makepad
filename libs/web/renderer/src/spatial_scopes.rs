//! Transparent wrapper scopes for [`super::DisplayListSpatialIndex`]: the root uniform scale a
//! zoomed list draws under, and tall plain `PushClip`s (a page container with `overflow-x:
//! hidden`) whose children would otherwise collapse into one entry the size of the document.
//!
//! A peeled scope is not an entry. Its open and close items are emitted around the entries a
//! query hits, and around no entry at all when the clip is on screen, so the planner pushes
//! and pops exactly the clips [`crate::paint_plan`] pushes and pops over the whole list.
#![forbid(unsafe_code)]

use super::{map_bounds, Bounds, DisplayListSpatialIndex, Tag};
use crate::affine::Affine;
use crate::wt;

/// Minimum item span inside a non-effect `PushClip` before splitting its children
/// into separate BVH entries so tall document wrappers (e.g. `.mw-page-container
/// { overflow-x: hidden }`) still get fine-grained Y-interval culling.
pub(crate) const CLIP_SPLIT_MIN_SPAN: usize = 32;
pub(crate) const MAX_WRAPPER_DEPTH: usize = 8;

/// A transparent outer wrapper peeled into fine-grained child entries.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WrapperScope {
    /// Parent scope index (`0` = root body).
    pub parent: u32,
    /// Item index of the opening `PushClip` or `PushTransform`.
    pub open: usize,
    /// Item index of the matching `PopClip` or `PopTransform`.
    pub close: usize,
    /// Visual bounds of the scope in post-root-scroll space. For `PushClip`, the
    /// mapped clip rect, intersected with every enclosing peeled clip.
    pub bounds: Bounds,
    /// True for `PushClip`: open and close are emitted whenever the clip is on screen, even
    /// when no child entry is, as the full planner pushes it then.
    pub always_emit_if_visible: bool,
}

/// The uniform scale `[z, 0, 0, z, 0, 0]` that zoom wraps a list's body in.
pub(super) fn scale_matrix(z: f32) -> [f32; 6] {
    [z, 0.0, 0.0, z, 0.0, 0.0]
}

/// `Some((open, close, z))` when `items[start..end]` is one balanced uniform positive scale.
pub(super) fn root_scale_of(items: &[wt::DisplayItem], start: usize, end: usize) -> Option<(usize, usize, f32)> {
    if end < start + 2 {
        return None;
    }
    let wt::DisplayItem::PushTransform(m) = &items[start] else { return None };
    let z = m[0];
    if !(m[0] == m[3] && z > 0.0 && z.is_finite() && m[1] == 0.0 && m[2] == 0.0 && m[4] == 0.0 && m[5] == 0.0) {
        return None;
    }
    let mut depth = 0usize;
    for (i, item) in items[start..end].iter().enumerate() {
        match item {
            wt::DisplayItem::PushTransform(_) => depth += 1,
            wt::DisplayItem::PopTransform => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return (start + i == end - 1).then_some((start, end - 1, z));
                }
            }
            _ => {}
        }
    }
    None
}

/// The rounding of large coordinates: what differently associated maps of one point differ by.
fn slack(mag: f32) -> f32 {
    if mag.is_finite() { (mag * 16.0 * f32::EPSILON).max(1e-3) } else { 1e-3 }
}

fn magnitude(b: Bounds) -> f32 {
    b.x0.abs().max(b.x1.abs()).max(b.y0.abs()).max(b.y1.abs())
}

/// Static ink inside a peeled clip: nothing outside the clip can draw.
pub(super) fn clip_to_scope(ink: Bounds, scope: Bounds) -> Bounds {
    if scope.is_empty() {
        return Bounds::EMPTY;
    }
    let s = slack(magnitude(scope));
    ink.intersect(scope.expand_xy(s, s))
}

/// The scope's clip may push a clip over `query`: conservative, never false when it does.
pub(super) fn scope_visible(scope: Bounds, query: wt::Rect) -> bool {
    if scope.is_empty() {
        return false;
    }
    let mag = magnitude(scope).max(query.x.abs()).max(query.y.abs()).max(query.right().abs()).max(query.bottom().abs());
    let s = slack(mag);
    scope.expand_xy(s, s).intersects_rect(query)
}

/// Every plain `PushClip` outside non-clip scopes spanning at least [`CLIP_SPLIT_MIN_SPAN`]
/// items, as `(open, close)` in item order. Empty for a list the index cannot model.
fn clip_spans(items: &[wt::DisplayItem], start: usize, end: usize) -> Vec<(usize, usize)> {
    use wt::DisplayItem::*;
    let mut spans = Vec::new();
    let mut stack: Vec<(Tag, Option<usize>)> = Vec::with_capacity(16);
    let mut non_clip = 0usize;
    for (pos, item) in items.iter().enumerate().take(end).skip(start) {
        let push = match item {
            PushClip { .. } => {
                let slot = (non_clip == 0).then(|| {
                    spans.push((pos, usize::MAX));
                    spans.len() - 1
                });
                stack.push((Tag::Clip, slot));
                continue;
            }
            PushClipShape(_) => Tag::Clip,
            PushOpacity(_) => Tag::Opacity,
            PushTransform(_) => Tag::Transform,
            PushScroll { .. } => Tag::Scroll,
            PushFilter { .. } => Tag::Filter,
            PushMask { .. } => Tag::Mask,
            PushGroup { .. } => Tag::Group,
            PopClip | PopOpacity | PopTransform | PopScroll | PopFilter | PopMask | PopGroup => {
                let expected = match item {
                    PopClip => Tag::Clip,
                    PopOpacity => Tag::Opacity,
                    PopTransform => Tag::Transform,
                    PopScroll => Tag::Scroll,
                    PopFilter => Tag::Filter,
                    PopMask => Tag::Mask,
                    _ => Tag::Group,
                };
                match stack.pop() {
                    Some((tag, slot)) if tag == expected => {
                        if let Some(slot) = slot {
                            spans[slot].1 = pos;
                        }
                        if tag != Tag::Clip {
                            non_clip -= 1;
                        }
                    }
                    _ => return Vec::new(),
                }
                continue;
            }
            PushSvgMask { .. } | PushSvgFilter { .. } | PushSvgClipPath { .. } | PushScene3D | PushTransform3D { .. }
            | BeginPlane3D { .. } | EndPlane3D | PopTransform3D | PopScene3D => return Vec::new(),
            _ => continue,
        };
        if push != Tag::Clip {
            non_clip += 1;
        }
        stack.push((push, None));
    }
    if !stack.is_empty() {
        return Vec::new();
    }
    spans.retain(|&(open, close)| close != usize::MAX && close - open >= CLIP_SPLIT_MIN_SPAN);
    spans
}

/// Peels tall clips during [`DisplayListSpatialIndex::build`]'s single pass.
pub(super) struct Peeler {
    spans: Vec<(usize, usize)>,
    next: usize,
    pub(super) scopes: Vec<WrapperScope>,
    open: Vec<u32>,
}

impl Peeler {
    pub(super) fn new(items: &[wt::DisplayItem], start: usize, end: usize) -> Self {
        Self { spans: clip_spans(items, start, end), next: 0, scopes: Vec::new(), open: Vec::new() }
    }

    /// The innermost open scope (`0` = root body).
    pub(super) fn current(&self) -> u32 {
        self.open.last().copied().unwrap_or(0)
    }

    pub(super) fn bounds(&self, scope: u32) -> Bounds {
        if scope == 0 { Bounds::UNBOUNDED } else { self.scopes[scope as usize - 1].bounds }
    }

    /// Takes `item` at `pos`, met between entries, when it opens or closes a peeled scope.
    pub(super) fn step(&mut self, pos: usize, item: &wt::DisplayItem, base_xf: Affine) -> bool {
        if let Some(&id) = self.open.last() {
            if self.scopes[id as usize - 1].close == pos {
                self.open.pop();
                return true;
            }
        }
        while self.spans.get(self.next).is_some_and(|&(open, _)| open < pos) {
            self.next += 1;
        }
        let Some(&(open, close)) = self.spans.get(self.next) else { return false };
        let wt::DisplayItem::PushClip { rect, .. } = item else { return false };
        if open != pos || self.open.len() >= MAX_WRAPPER_DEPTH {
            return false;
        }
        let parent = self.current();
        let bounds = self.bounds(parent).intersect(map_bounds(base_xf, *rect));
        self.scopes.push(WrapperScope { parent, open, close, bounds, always_emit_if_visible: true });
        self.open.push(self.scopes.len() as u32);
        true
    }

    pub(super) fn finished(&self) -> bool {
        self.open.is_empty()
    }
}

fn push_range(ranges: &mut Vec<(usize, usize)>, start: usize, end: usize) {
    if let Some(last) = ranges.last_mut() {
        if last.1 + 1 == start {
            last.1 = end;
            return;
        }
    }
    ranges.push((start, end));
}

/// Marks the scopes to emit: those on screen, those holding a hit entry, and their parents.
/// `marks` already holds the on-screen ones.
pub(super) fn mark_scopes(index: &DisplayListSpatialIndex, hits: &[usize], marks: &mut [bool]) {
    for &idx in hits {
        let scope = index.entries[idx].scope;
        if scope != 0 {
            marks[scope as usize - 1] = true;
        }
    }
    // Parents precede their children, so one backward pass reaches every ancestor.
    for i in (0..index.scopes.len()).rev() {
        let parent = index.scopes[i].parent;
        if marks[i] && parent != 0 {
            marks[parent as usize - 1] = true;
        }
    }
}

/// Item ranges for the root wrappers, the marked scopes and the hit entries, in list order and
/// coalesced. At most [`MAX_WRAPPER_DEPTH`] scopes are open at once.
pub(super) fn emit_ranges(index: &DisplayListSpatialIndex, hits: &[usize], marks: &[bool], ranges: &mut Vec<(usize, usize)>) {
    let roots = [index.root_scroll, index.root_scale.map(|(open, close, _)| (open, close))];
    for &(open, _) in roots.iter().flatten() {
        push_range(ranges, open, open);
    }
    let mut closes = [0usize; MAX_WRAPPER_DEPTH];
    let mut depth = 0usize;
    let mut next = 0usize;
    let mut advance = |ranges: &mut Vec<(usize, usize)>, until: usize, closes: &mut [usize; MAX_WRAPPER_DEPTH], depth: &mut usize| {
        while next < index.scopes.len() && index.scopes[next].open < until {
            let scope = index.scopes[next];
            if marks[next] {
                while *depth > 0 && closes[*depth - 1] < scope.open {
                    *depth -= 1;
                    push_range(ranges, closes[*depth], closes[*depth]);
                }
                push_range(ranges, scope.open, scope.open);
                closes[*depth] = scope.close;
                *depth += 1;
            }
            next += 1;
        }
        while *depth > 0 && closes[*depth - 1] < until {
            *depth -= 1;
            push_range(ranges, closes[*depth], closes[*depth]);
        }
    };
    for &idx in hits {
        let e = index.entries[idx];
        advance(ranges, e.start, &mut closes, &mut depth);
        push_range(ranges, e.start, e.end);
    }
    advance(ranges, usize::MAX, &mut closes, &mut depth);
    for &(_, close) in roots.iter().rev().flatten() {
        push_range(ranges, close, close);
    }
}
