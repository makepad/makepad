#![forbid(unsafe_code)]
//! CSS Sizing 4 sizing values that block layout resolves on top of the
//! Sizing 3 path in `sizing.rs`, including stretch and intrinsic size overrides.
//!
//! A `stretch` size makes the box's margin box fill its containing block (or
//! the argument of `stretch()`, resolved against it), whatever its
//! `box-sizing`. Where that size is indefinite it behaves as the automatic
//! size, which is what `LengthOrAuto::is_auto` reports for it, so layout modes
//! that never call in here keep their `auto` behaviour.

#[path = "sizing_calc_size.rs"]
mod calc_size;
pub(crate) use calc_size::{calc_flex_height, calc_size_with_ratio, definite_calc_sizes, calc_with_intrinsics, eval_calc_size};

use crate::box_tree::{BoxKind, BoxNode};
use makepad_web_css::{BoxSizing, LengthOrAuto};
use makepad_web_types::EdgeSizes;

/// The box's block-start margin adjoins its parent's content edge.
pub(crate) const ADJOIN_START: u8 = 1;
/// The box's block-end margin adjoins its parent's content edge.
pub(crate) const ADJOIN_END: u8 = 2;
/// The same for the physical left and right margins of a child of a vertical
/// block container, whose block axis is horizontal.
pub(crate) const ADJOIN_LEFT: u8 = 4;
pub(crate) const ADJOIN_RIGHT: u8 = 8;

/// What a block container tells each in-flow child about its block margins:
/// a margin adjoins the parent's edge when the parent is not a formatting
/// context root and has no border or padding on that side.
pub(crate) fn adjoin_bits(collapse_top: bool, include_bottom_margin: bool) -> u8 {
    (if collapse_top { ADJOIN_START } else { 0 }) | (if include_bottom_margin { 0 } else { ADJOIN_END })
}

/// Inputs to the final per-axis sizing step. The inline caller already
/// supplies its resolved margin sum; the block caller has the box as well.
pub(crate) struct AxisMetrics {
    margins: f32,
    keyword_margins: f32,
    intrinsic: Option<f32>,
}

impl AxisMetrics {
    pub(crate) fn stretch(&self, v: &LengthOrAuto, cb: Option<f32>, pb: f32) -> Option<f32> {
        let margins = if matches!(v, LengthOrAuto::Stretch(None)) { self.keyword_margins } else { self.margins };
        stretch_size(v, cb, margins, pb)
    }
}

impl From<f32> for AxisMetrics {
    fn from(margins: f32) -> Self {
        Self { margins, keyword_margins: margins, intrinsic: None }
    }
}

/// Block-axis sizing inputs, including the margins a stretch subtracts. A margin that adjoins
/// the parent's edge would collapse through it, so it counts as zero
/// (CSSWG issue 11044: the box fills the parent and the margin moves out).
pub(crate) fn block_margins(b: &BoxNode<'_>, m: &EdgeSizes) -> AxisMetrics {
    let bits = b.stretch_adjoin.get();
    let top = if bits & ADJOIN_START != 0 { 0.0 } else { m.top };
    let bottom = if bits & ADJOIN_END != 0 { 0.0 } else { m.bottom };
    let bs = &b.style.box_style;
    // Replaced boxes size both axes together from their natural dimensions. Internal
    // table boxes and the table grid do not accept size containment.
    let eligible = b.id.is_some() && matches!(b.kind,
        BoxKind::Block | BoxKind::TableCaption | BoxKind::Fieldset | BoxKind::Flex | BoxKind::Grid)
        && !crate::sizing::contained_by_tracks(b)[1];
    let intrinsic = if eligible && (bs.ext.is_some() || bs.is_size_container())
        && bs.limits.aspect_ratio.effective(None).is_none() {
        contained_axis(bs, false, b.style.inherited.writing_mode().is_vertical())
    } else {
        None
    };
    AxisMetrics { margins: m.vertical(), keyword_margins: top + bottom, intrinsic }
}

/// Width-axis sizing inputs: [`block_margins`] for a child of a vertical block
/// container, the plain margin sum everywhere else.
pub(crate) fn width_margins(b: &BoxNode<'_>, m: &EdgeSizes) -> AxisMetrics {
    let bits = b.stretch_adjoin.get();
    let left = if bits & ADJOIN_LEFT != 0 { 0.0 } else { m.left };
    let right = if bits & ADJOIN_RIGHT != 0 { 0.0 } else { m.right };
    AxisMetrics { margins: m.horizontal(), keyword_margins: left + right, intrinsic: None }
}

/// The margin-box size a `stretch` value fills: the containing block's size,
/// or the `stretch()` argument resolved against it. `None` when the value is
/// not `stretch` or the size is indefinite.
pub(crate) fn stretch_target(v: &LengthOrAuto, cb: Option<f32>) -> Option<f32> {
    match v {
        LengthOrAuto::Stretch(None) => cb,
        LengthOrAuto::Stretch(Some(l)) => l.resolve_opt(cb),
        _ => None,
    }
}

/// The content-box size a `stretch` value gives on one axis: the target less
/// the box's margins (`auto` margins count as zero) and its padding and
/// border, never below zero.
pub(crate) fn stretch_size(v: &LengthOrAuto, cb: Option<f32>, margins: f32, pb: f32) -> Option<f32> {
    stretch_target(v, cb).map(|t| (t - margins - pb).max(0.0))
}

/// A bare stretch fills available space. A percentage argument to stretch()
/// uses the same percentage basis as other lengths on the property.
pub(crate) fn stretch_in_space(v: &LengthOrAuto, cb: f32, available: f32, margins: f32, pb: f32) -> Option<f32> {
    let basis = if matches!(v, LengthOrAuto::Stretch(None)) { available } else { cb };
    stretch_size(v, Some(basis), margins, pb)
}

pub(crate) fn contained_axis(bs: &makepad_web_css::BoxStyle, width: bool, inline: bool) -> Option<f32> {
    bs.contained_intrinsic_size(width, inline).or_else(|| {
        if !bs.skips_contents() { return None; }
        match bs.contain_intrinsic(width) {
            makepad_web_css::ContainIntrinsicAxis::AutoLength(px) => Some(px),
            makepad_web_css::ContainIntrinsicAxis::AutoNone => Some(0.0),
            _ => None,
        }
    })
}

/// Resolve an axis's limits using the same margin-box rule as its preferred size.
pub(crate) fn stretch_min_max(
    min: &LengthOrAuto, max: &LengthOrAuto, cb: Option<f32>, margins: f32, pb: f32, sizing: BoxSizing,
) -> (f32, f32) {
    let (lo, hi) = crate::sizing::min_max(min, max, cb, pb, sizing);
    (stretch_size(min, cb, margins, pb).unwrap_or(lo), stretch_size(max, cb, margins, pb).unwrap_or(hi))
}

/// One axis's `[preferred, min, max]` sizing properties.
pub(crate) type AxisProps<'s> = [&'s LengthOrAuto; 3];

/// Resolve stretch against available space and apply an intrinsic inner size
/// when this axis is size-contained and depends on its contents.
pub(crate) fn stretch_axis(
    props: AxisProps<'_>,
    cb: Option<f32>,
    metrics: impl Into<AxisMetrics>,
    pb: f32,
    sizes: (Option<f32>, f32, f32),
) -> (Option<f32>, f32, f32) {
    let [pref, min, max] = props;
    let metrics = metrics.into();
    let s = |v| metrics.stretch(v, cb, pb);
    let intrinsic = |v: &LengthOrAuto| metrics.intrinsic.filter(|_| v.is_intrinsic());
    (
        s(pref).or(sizes.0).or(metrics.intrinsic),
        s(min).or_else(|| intrinsic(min)).unwrap_or(sizes.1),
        s(max).or_else(|| intrinsic(max)).unwrap_or(sizes.2),
    )
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{ComputedStyle, Display, LengthOrAuto, PropId};
    use makepad_web_types::{FixedTextMeasurer, Size};

    #[test]
    fn size_contained_block_uses_the_intrinsic_replacement_and_keeps_child_layout() {
        let block = || {
            let mut s = ComputedStyle::default();
            s.box_style.display = Display::Block;
            s
        };
        let mut tall = block();
        tall.box_style.height = LengthOrAuto::px(80.0);
        let mut container = block();
        let extra = container.box_style.ext.get_or_insert_with(Default::default);
        extra.set_extra(PropId::Contain, Some("size".into()));
        extra.set_extra(PropId::ContainIntrinsicHeight, Some("25px".into()));
        let height = |style| {
            let child = LayoutInputNode::element(3, "div", tall.clone(), vec![]);
            let node = LayoutInputNode::element(2, "div", style, vec![child]);
            let root = LayoutInputNode::element(1, "div", block(), vec![node]);
            let layout = compute_layout(&root, Size::new(200., 200.), &mut FixedTextMeasurer);
            assert_eq!(layout.border_box(LayoutNodeId(3)).unwrap().height, 80.0);
            layout.border_box(LayoutNodeId(2)).unwrap().height
        };
        assert_eq!(height(container.clone()), 25.0);
        container.box_style.height = LengthOrAuto::px(60.0);
        assert_eq!(height(container.clone()), 60.0);
        container.box_style.height = LengthOrAuto::Auto;
        container.box_style.ext.as_mut().unwrap().set_extra(PropId::Contain, Some("inline-size".into()));
        assert_eq!(height(container), 80.0);
    }
}
