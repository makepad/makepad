#![forbid(unsafe_code)]
//! CSS Box Alignment Level 3 resolution helpers shared across Grid, Flexbox,
//! and positioned layout. Reads the canonical alignment strings preserved on
//! `StyleExt` (`safe`/`unsafe`, `last baseline`, `start`/`end` vs
//! `flex-start`/`flex-end`, `self-start`/`self-end`, `left`/`right`), falling
//! back to the compact `BoxStyle` enums when no extended string is present.

use crate::box_tree::BoxNode;
use crate::grid_size::Align;
use crate::writing_flex_pos::{left_at_max, start_at_max, FlexAxes};
use makepad_web_css::{
    AlignContent, AlignItems, AlignSelf, BoxStyle, ComputedStyle, Direction, JustifyContent,
    JustifyItems, JustifySelf, PropId, WritingSpace,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentKw {
    Normal,
    Stretch,
    Start,
    End,
    FlexStart,
    FlexEnd,
    Left,
    Right,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
    FirstBaseline,
    LastBaseline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelfKw {
    Normal,
    Stretch,
    Start,
    End,
    FlexStart,
    FlexEnd,
    SelfStart,
    SelfEnd,
    Left,
    Right,
    Center,
    FirstBaseline,
    LastBaseline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContentAlign {
    pub kw: ContentKw,
    pub safe: bool,
    /// The value named `unsafe` explicitly, overriding default safe alignment.
    pub explicit_unsafe: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SelfAlign {
    pub kw: SelfKw,
    pub safe: bool,
}

/// `(safe, explicit_unsafe, rest)` of an alignment value.
fn split_overflow(s: &str) -> (bool, bool, &str) {
    if let Some(rest) = s.strip_prefix("safe ") {
        (true, false, rest)
    } else if let Some(rest) = s.strip_prefix("unsafe ") {
        (false, true, rest)
    } else if let Some(rest) = s.strip_prefix("legacy ") {
        (false, false, rest)
    } else {
        (false, false, s)
    }
}

fn parse_content_str(s: &str) -> Option<ContentAlign> {
    let (safe, explicit_unsafe, rest) = split_overflow(s);
    let kw = match rest {
        "normal" => ContentKw::Normal,
        "stretch" => ContentKw::Stretch,
        "start" => ContentKw::Start,
        "end" => ContentKw::End,
        "flex-start" | "flow-start" => ContentKw::FlexStart,
        "flex-end" | "flow-end" => ContentKw::FlexEnd,
        "left" => ContentKw::Left,
        "right" => ContentKw::Right,
        "center" => ContentKw::Center,
        "space-between" => ContentKw::SpaceBetween,
        "space-around" => ContentKw::SpaceAround,
        "space-evenly" => ContentKw::SpaceEvenly,
        "baseline" | "first baseline" => ContentKw::FirstBaseline,
        "last baseline" => ContentKw::LastBaseline,
        _ => return None,
    };
    Some(ContentAlign { kw, safe, explicit_unsafe })
}

fn parse_self_str(s: &str) -> Option<SelfAlign> {
    let (safe, _, rest) = split_overflow(s);
    let kw = match rest {
        "normal" | "legacy" => SelfKw::Normal,
        "stretch" => SelfKw::Stretch,
        "start" => SelfKw::Start,
        "end" => SelfKw::End,
        "flex-start" | "flow-start" => SelfKw::FlexStart,
        "flex-end" | "flow-end" => SelfKw::FlexEnd,
        "self-start" => SelfKw::SelfStart,
        "self-end" => SelfKw::SelfEnd,
        "left" => SelfKw::Left,
        "right" => SelfKw::Right,
        "center" | "anchor-center" => SelfKw::Center,
        "baseline" | "first baseline" => SelfKw::FirstBaseline,
        "last baseline" => SelfKw::LastBaseline,
        _ => return None,
    };
    Some(SelfAlign { kw, safe })
}

pub(crate) fn justify_content(bs: &BoxStyle) -> ContentAlign {
    if let Some(s) = bs.ext.as_ref().and_then(|e| e.extra(PropId::JustifyContent)) {
        if let Some(a) = parse_content_str(s) {
            return a;
        }
    }
    let kw = match bs.justify_content {
        JustifyContent::FlexStart if bs.justify_content_stretch => ContentKw::Normal,
        JustifyContent::FlexStart => ContentKw::FlexStart,
        JustifyContent::FlexEnd => ContentKw::FlexEnd,
        JustifyContent::Center => ContentKw::Center,
        JustifyContent::SpaceBetween => ContentKw::SpaceBetween,
        JustifyContent::SpaceAround => ContentKw::SpaceAround,
        JustifyContent::SpaceEvenly => ContentKw::SpaceEvenly,
    };
    ContentAlign { kw, safe: false, explicit_unsafe: false }
}

pub(crate) fn align_content(bs: &BoxStyle) -> ContentAlign {
    if let Some(s) = bs.ext.as_ref().and_then(|e| e.extra(PropId::AlignContent)) {
        if let Some(a) = parse_content_str(s) {
            return a;
        }
    }
    let kw = match bs.align_content {
        AlignContent::Stretch => ContentKw::Normal,
        AlignContent::FlexStart => ContentKw::FlexStart,
        AlignContent::FlexEnd => ContentKw::FlexEnd,
        AlignContent::Center => ContentKw::Center,
        AlignContent::SpaceBetween => ContentKw::SpaceBetween,
        AlignContent::SpaceAround => ContentKw::SpaceAround,
        AlignContent::SpaceEvenly => ContentKw::SpaceEvenly,
    };
    ContentAlign { kw, safe: false, explicit_unsafe: false }
}

/// True when CSS Align 3 §5.2 block-container `align-content` is active (anything other than `normal`).
pub(crate) fn has_block_align_content(bs: &BoxStyle) -> bool {
    align_content(bs).kw != ContentKw::Normal
}

/// CSS Box Alignment Level 3 §5.2 / §5.3 block-axis shift for a block container's
/// single alignment subject (all in-flow contents as one unit), in logical block-start
/// coordinates (`0.0` = block-start edge, `+free` = block-end edge).
pub(crate) fn block_align_content_offset(
    bs: &BoxStyle,
    container_size: f32,
    subject_size: f32,
) -> f32 {
    let a = align_content(bs);
    let factor = match a.kw {
        ContentKw::Center | ContentKw::SpaceAround | ContentKw::SpaceEvenly => 0.5,
        ContentKw::End | ContentKw::FlexEnd | ContentKw::LastBaseline => 1.0,
        _ => return 0.0,
    };
    let free = container_size - subject_size;
    // Blocks default to safe alignment. A scroll container likewise keeps
    // overflowing content reachable from its initial scroll position.
    if free.abs() <= crate::bfc::EPS || (free < 0.0 && !a.explicit_unsafe) {
        0.0
    } else {
        free * factor
    }
}

pub(crate) fn align_items(bs: &BoxStyle) -> SelfAlign {
    if let Some(s) = bs.ext.as_ref().and_then(|e| e.extra(PropId::AlignItems)) {
        if let Some(a) = parse_self_str(s) {
            return a;
        }
    }
    let kw = match bs.align_items {
        AlignItems::Normal => SelfKw::Normal,
        AlignItems::Stretch => SelfKw::Stretch,
        AlignItems::FlexStart => SelfKw::FlexStart,
        AlignItems::FlexEnd => SelfKw::FlexEnd,
        AlignItems::Center => SelfKw::Center,
        AlignItems::Baseline => SelfKw::FirstBaseline,
    };
    SelfAlign { kw, safe: false }
}

pub(crate) fn justify_items(bs: &BoxStyle) -> SelfAlign {
    if let Some(s) = bs.ext.as_ref().and_then(|e| e.extra(PropId::JustifyItems)) {
        if let Some(a) = parse_self_str(s) {
            return a;
        }
    }
    let kw = match bs.grid.justify_items {
        JustifyItems::Normal => SelfKw::Normal,
        JustifyItems::Stretch => SelfKw::Stretch,
        JustifyItems::Start => SelfKw::Start,
        JustifyItems::End => SelfKw::End,
        JustifyItems::Center => SelfKw::Center,
    };
    SelfAlign { kw, safe: false }
}

pub(crate) fn resolve_align_self(item: &BoxStyle, container: &BoxStyle) -> SelfAlign {
    if item.align_self == AlignSelf::Auto {
        return align_items(container);
    }
    if let Some(s) = item.ext.as_ref().and_then(|e| e.extra(PropId::AlignSelf)) {
        if let Some(a) = parse_self_str(s) {
            return a;
        }
    }
    let kw = match item.align_self {
        AlignSelf::Auto => return align_items(container),
        AlignSelf::Normal => SelfKw::Normal,
        AlignSelf::Stretch => SelfKw::Stretch,
        AlignSelf::FlexStart => SelfKw::FlexStart,
        AlignSelf::FlexEnd => SelfKw::FlexEnd,
        AlignSelf::Center => SelfKw::Center,
        AlignSelf::Baseline => SelfKw::FirstBaseline,
    };
    SelfAlign { kw, safe: false }
}

pub(crate) fn resolve_justify_self(item: &BoxStyle, container: &BoxStyle) -> SelfAlign {
    if item.grid.justify_self == JustifySelf::Auto {
        return justify_items(container);
    }
    if let Some(s) = item.ext.as_ref().and_then(|e| e.extra(PropId::JustifySelf)) {
        if let Some(a) = parse_self_str(s) {
            return a;
        }
    }
    let kw = match item.grid.justify_self {
        JustifySelf::Auto => return justify_items(container),
        JustifySelf::Normal => SelfKw::Normal,
        JustifySelf::Stretch => SelfKw::Stretch,
        JustifySelf::Start => SelfKw::Start,
        JustifySelf::End => SelfKw::End,
        JustifySelf::Center => SelfKw::Center,
    };
    SelfAlign { kw, safe: false }
}

/// CSS Align 3 §6.1 `justify-self` of an in-flow block-level element.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BlockJustify {
    /// `normal`: the box fills its containing block unless it is an orthogonal flow.
    Normal,
    /// An explicit `stretch`: an orthogonal flow fills the containing block too.
    Stretch,
    /// Any other value sizes an automatic width as fit-content and places the box at this
    /// physical fraction of the free space along the container's inline axis, with the safe
    /// fallback when it overflows. Auto inline margins still take the free space first.
    Align(f32, Option<f32>),
}

/// Anonymous boxes keep filling, and `auto` on a block split out of an inline parent is
/// `normal`: `justify-items` does not apply to inline boxes.
pub(crate) fn block_justify_self(item: &BoxNode<'_>, container: &BoxNode<'_>) -> BlockJustify {
    if item.id.is_none() || (item.inline_parent && item.style.box_style.grid.justify_self == JustifySelf::Auto) {
        return BlockJustify::Normal;
    }
    let a = resolve_justify_self(&item.style.box_style, &container.style.box_style);
    match a.kw {
        SelfKw::Normal => BlockJustify::Normal,
        SelfKw::Stretch => BlockJustify::Stretch,
        _ => {
            let cb = container.style.inherited.writing_space();
            let (factor, safe) = self_factor(a, cb, item.style.inherited.writing_space(), !cb.inline_is_y(), false);
            BlockJustify::Align(factor, safe)
        }
    }
}

/// The inline-axis offset of a block-level box's margin box in `free` space after
/// [`BlockJustify::Align`]: auto margins share it, else the alignment places it.
pub(crate) fn block_justify_offset(free: f32, auto_start: bool, auto_end: bool, factor: f32, safe: Option<f32>) -> f32 {
    if free > 0.0 && (auto_start || auto_end) {
        match (auto_start, auto_end) {
            (true, true) => free / 2.0,
            (true, false) => free,
            _ => 0.0,
        }
    } else {
        free * safe.filter(|_| free < 0.0).unwrap_or(factor)
    }
}

/// Grid content-distribution alignment in logical start-to-end coordinates
/// (`Start` = 0.0, `End` = room). Returns `(Align, safe)`.
pub(crate) fn grid_content_align(a: ContentAlign, rtl: bool, is_inline: bool) -> (Align, bool) {
    let mode = match a.kw {
        ContentKw::Normal | ContentKw::Stretch => Align::Stretch,
        ContentKw::Start | ContentKw::FlexStart | ContentKw::FirstBaseline => Align::Start,
        ContentKw::End | ContentKw::FlexEnd | ContentKw::LastBaseline => Align::End,
        ContentKw::Left => if is_inline && rtl { Align::End } else { Align::Start },
        ContentKw::Right => if is_inline && !rtl { Align::End } else { Align::Start },
        ContentKw::Center => Align::Center,
        ContentKw::SpaceBetween => Align::Between,
        ContentKw::SpaceAround => Align::Around,
        ContentKw::SpaceEvenly => Align::Evenly,
    };
    (mode, a.safe)
}

/// Grid item physical alignment along an axis (`Start` = left/top, `End` = right/bottom).
/// Returns `(Align, safe, safe_start_is_end)`.
pub(crate) fn grid_self_physical(
    a: SelfAlign,
    container_rtl: bool,
    item_rtl: bool,
    is_inline: bool,
) -> (Align, bool, bool) {
    if !is_inline {
        let mode = match a.kw {
            SelfKw::End | SelfKw::FlexEnd | SelfKw::SelfEnd | SelfKw::LastBaseline => Align::End,
            SelfKw::Center => Align::Center,
            _ => Align::Start,
        };
        return (mode, a.safe, false);
    }
    let logical_start = if container_rtl { Align::End } else { Align::Start };
    let logical_end = if container_rtl { Align::Start } else { Align::End };
    let mode = match a.kw {
        SelfKw::Start | SelfKw::FlexStart | SelfKw::Normal | SelfKw::Stretch | SelfKw::FirstBaseline => logical_start,
        SelfKw::End | SelfKw::FlexEnd | SelfKw::LastBaseline => logical_end,
        SelfKw::SelfStart => if item_rtl { Align::End } else { Align::Start },
        SelfKw::SelfEnd => if item_rtl { Align::Start } else { Align::End },
        SelfKw::Left => Align::Start,
        SelfKw::Right => Align::End,
        SelfKw::Center => Align::Center,
    };
    (mode, a.safe, container_rtl)
}

/// Physical factor `0.0` (left/top), `0.5` (center), `1.0` (right/bottom) plus
/// optional safe-overflow fallback start factor for a Grid abspos child.
pub(crate) fn grid_abspos_factor(
    item: &ComputedStyle,
    container: &ComputedStyle,
    container_rtl: bool,
    is_inline: bool,
    allow_last_baseline: bool,
) -> (f32, Option<f32>) {
    let mut a = if is_inline {
        resolve_justify_self(&item.box_style, &container.box_style)
    } else {
        resolve_align_self(&item.box_style, &container.box_style)
    };
    // Defer `last baseline` -> `end` on non-CB static-pos grid abspos until
    // `makepad-web-css` parses `writing-mode` (prevents vertical-rl regressions).
    if !allow_last_baseline && a.kw == SelfKw::LastBaseline {
        a.kw = SelfKw::FirstBaseline;
    }
    let item_rtl = item.inherited.direction == Direction::Rtl;
    let (mode, safe, start_is_end) = grid_self_physical(a, container_rtl, item_rtl, is_inline);
    let factor = match mode {
        Align::End => 1.0,
        Align::Center => 0.5,
        _ => 0.0,
    };
    let safe_start = safe.then_some(if start_is_end { 1.0 } else { 0.0 });
    (factor, safe_start)
}

/// Standalone `align-self` / `justify-self` factor inside an inset-modified
/// containing block (CSS Position 3 §3.5 / CSS Align 3 §6.1).
pub(crate) fn abspos_self_in_cb(
    bs: &BoxStyle,
    item: WritingSpace,
    cb: WritingSpace,
    vertical: bool,
) -> Option<(f32, Option<f32>)> {
    let block_axis = vertical != cb.inline_is_y();
    let is_unset = if block_axis {
        matches!(bs.align_self, AlignSelf::Auto | AlignSelf::Normal | AlignSelf::Stretch)
    } else {
        matches!(bs.grid.justify_self, JustifySelf::Auto | JustifySelf::Normal | JustifySelf::Stretch)
    };
    if is_unset {
        return None;
    }
    let raw = if block_axis {
        bs.ext.as_ref().and_then(|e| e.extra(PropId::AlignSelf)).and_then(parse_self_str).unwrap_or(SelfAlign {
            kw: match bs.align_self {
                AlignSelf::FlexEnd => SelfKw::FlexEnd,
                AlignSelf::Center => SelfKw::Center,
                AlignSelf::Baseline => SelfKw::FirstBaseline,
                _ => SelfKw::FlexStart,
            },
            safe: false,
        })
    } else {
        bs.ext.as_ref().and_then(|e| e.extra(PropId::JustifySelf)).and_then(parse_self_str).unwrap_or(SelfAlign {
            kw: match bs.grid.justify_self {
                JustifySelf::End => SelfKw::End,
                JustifySelf::Center => SelfKw::Center,
                _ => SelfKw::Start,
            },
            safe: false,
        })
    };
    if matches!(raw.kw, SelfKw::Normal | SelfKw::Stretch) {
        return None;
    }
    Some(self_factor(raw, cb, item, !vertical, false))
}

/// CSS Position 3 §4.4 default overflow of an aligned absolutely positioned box along
/// one axis: `Some(start_at_max)` unless the value says `unsafe`, in which case the box
/// may overflow its containing block freely.
pub(crate) fn abspos_keeps_in_cb(bs: &BoxStyle, cb: WritingSpace, vertical: bool) -> Option<bool> {
    let prop = if vertical != cb.inline_is_y() { PropId::AlignSelf } else { PropId::JustifySelf };
    let explicit_unsafe = bs.ext.as_ref().and_then(|e| e.extra(prop)).is_some_and(|s| s.starts_with("unsafe "));
    (!explicit_unsafe).then(|| start_at_max(cb, !vertical))
}

/// Self-alignment as a physical fraction of free space. Flex-start uses
/// the flex line's direction, start the container's, and self-start the item's.
fn self_factor(a: SelfAlign, cb: WritingSpace, item: WritingSpace, x: bool, reverse: bool) -> (f32, Option<f32>) {
    let start = start_at_max(cb, x);
    let at_max = match a.kw {
        SelfKw::Normal | SelfKw::Stretch | SelfKw::FlexStart => start ^ reverse,
        SelfKw::FlexEnd => !(start ^ reverse),
        SelfKw::Start | SelfKw::FirstBaseline => start,
        SelfKw::End | SelfKw::LastBaseline => !start,
        SelfKw::SelfStart => start_at_max(item, x),
        SelfKw::SelfEnd => !start_at_max(item, x),
        SelfKw::Left => left_at_max(cb, x),
        SelfKw::Right => !(left_at_max(cb, x)),
        SelfKw::Center => return (0.5, a.safe.then_some(u8::from(start) as f32)),
    };
    (u8::from(at_max) as f32, a.safe.then_some(u8::from(start) as f32))
}

/// Pre-flip distribution flags for Flexbox `justify-content` or `align-content`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FlexDist {
    pub start: bool,
    pub end: bool,
    pub center: bool,
    pub between: bool,
    pub around: bool,
    pub stretch: bool,
    pub safe: bool,
    /// When `safe` overflows (`free < 0`), true means container writing-mode `start`
    /// sits at `free` (end of the reversed pre-flip axis) rather than `0.0`.
    pub safe_start_at_end: bool,
}

impl FlexDist {
    fn mode(start: bool, end: bool, center: bool, between: bool, around: bool, stretch: bool, safe: bool, safe_start_at_end: bool) -> Self {
        Self { start, end, center, between, around, stretch, safe, safe_start_at_end }
    }
}

/// Resolves Flexbox `justify-content` into pre-`main_flip` distribution parameters.
pub(crate) fn flex_justify_dist(bs: &BoxStyle, axes: FlexAxes) -> FlexDist {
    let a = justify_content(bs);
    let rev = axes.reverse;
    match a.kw {
        ContentKw::Normal | ContentKw::Stretch | ContentKw::FlexStart => {
            FlexDist::mode(true, false, false, false, false, false, a.safe, rev)
        }
        ContentKw::FlexEnd => FlexDist::mode(false, true, false, false, false, false, a.safe, rev),
        ContentKw::Start | ContentKw::FirstBaseline => {
            FlexDist::mode(!rev, rev, false, false, false, false, a.safe, rev)
        }
        ContentKw::End | ContentKw::LastBaseline => {
            FlexDist::mode(rev, !rev, false, false, false, false, a.safe, rev)
        }
        ContentKw::Left | ContentKw::Right => {
            let can_align = axes.main_x || axes.ws.inline_is_y();
            let at_end = if can_align {
                left_at_max(axes.ws, axes.main_x) ^ (a.kw == ContentKw::Right) ^ axes.main_flip()
            } else { rev };
            FlexDist::mode(!at_end, at_end, false, false, false, false, a.safe, rev)
        }
        ContentKw::Center => FlexDist::mode(false, false, true, false, false, false, a.safe, rev),
        ContentKw::SpaceBetween => FlexDist::mode(false, false, false, true, false, false, a.safe, rev),
        ContentKw::SpaceAround => FlexDist::mode(false, false, false, false, true, false, true, rev),
        ContentKw::SpaceEvenly => FlexDist::mode(false, false, false, false, false, false, true, rev),
    }
}

/// Resolves Flexbox `align-content` into pre-`cross_flip` distribution parameters.
pub(crate) fn flex_align_content_dist(bs: &BoxStyle, wrap_rev: bool) -> FlexDist {
    let a = align_content(bs);
    match a.kw {
        ContentKw::Normal | ContentKw::Stretch => {
            FlexDist::mode(true, false, false, false, false, true, a.safe, wrap_rev)
        }
        ContentKw::FlexStart => FlexDist::mode(true, false, false, false, false, false, a.safe, wrap_rev),
        ContentKw::FlexEnd => FlexDist::mode(false, true, false, false, false, false, a.safe, wrap_rev),
        ContentKw::Start | ContentKw::FirstBaseline => {
            FlexDist::mode(!wrap_rev, wrap_rev, false, false, false, false, a.safe, wrap_rev)
        }
        ContentKw::End | ContentKw::LastBaseline => {
            FlexDist::mode(wrap_rev, !wrap_rev, false, false, false, false, a.safe, wrap_rev)
        }
        ContentKw::Left | ContentKw::Right => {
            FlexDist::mode(!wrap_rev, wrap_rev, false, false, false, false, a.safe, wrap_rev)
        }
        ContentKw::Center => FlexDist::mode(false, false, true, false, false, false, a.safe, wrap_rev),
        ContentKw::SpaceBetween => FlexDist::mode(false, false, false, true, false, false, a.safe, wrap_rev),
        ContentKw::SpaceAround => FlexDist::mode(false, false, false, false, true, false, true, wrap_rev),
        ContentKw::SpaceEvenly => FlexDist::mode(false, false, false, false, false, false, true, wrap_rev),
    }
}

/// Pre-`cross_flip` offset for a non-baseline, non-auto-margin flex item.
pub(crate) fn flex_item_cross_offset(a: SelfAlign, room: f32, axes: FlexAxes, item: WritingSpace) -> f32 {
    let (normal, safe) = self_factor(a, axes.ws, item, !axes.main_x, axes.wrap_reverse);
    let factor = if room < 0.0 { safe.unwrap_or(normal) } else { normal };
    room * if axes.cross_flip() { 1.0 - factor } else { factor }
}

/// Static position of a sole hypothetical flex item (Flexbox §4.1).
pub(crate) fn flex_abspos_main(d: FlexDist, axes: FlexAxes) -> (f32, Option<f32>) {
    let pre = if d.end { 1.0 } else if d.start || d.between { 0.0 } else { 0.5 };
    let phys = if axes.main_flip() { 1.0 - pre } else { pre };
    // The distributed values locate the sole hypothetical item in its static
    // rectangle. Only an explicit positional safety applies to the abspos box.
    let safe = d.safe && (d.start || d.end || d.center);
    (phys, safe.then_some(u8::from(start_at_max(axes.ws, axes.main_x)) as f32))
}

pub(crate) fn flex_abspos_cross(item: &ComputedStyle, container: &ComputedStyle, axes: FlexAxes) -> (f32, Option<f32>) {
    let a = resolve_align_self(&item.box_style, &container.box_style);
    self_factor(a, axes.ws, item.inherited.writing_space(), !axes.main_x, axes.wrap_reverse)
}
