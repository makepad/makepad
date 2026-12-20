//! CSS Logical Properties Level 1: flow-relative margins, paddings, insets,
//! borders, corner radii, sizes and overflow, resolved to their physical
//! longhands against the element's [`WritingSpace`] (`writing-mode` +
//! `direction`, CSS Writing Modes 4 §6).

use crate::prop_id::{unprefixed, PropId};
use crate::shorthand::{expand_border, is_css_wide_tokens};
use crate::tokenizer::Token;
use crate::values::{lowercase, split_components};
use crate::writing_mode::{LogicalAxis, LogicalEdge, WritingSpace};

/// A group of four physical side longhands (`top, right, bottom, left`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EdgeGroup {
    Margin,
    Padding,
    Inset,
    BorderWidth,
    BorderStyle,
    BorderColor,
    ScrollMargin,
    ScrollPadding,
}

/// A pair of physical sizing longhands (`width`, `height`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SizeGroup {
    Size,
    MinSize,
    MaxSize,
    ContainIntrinsic,
}

/// A flow-relative longhand: its physical counterpart depends on the writing space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogicalProp {
    Edge(EdgeGroup, LogicalEdge),
    /// `border-<block>-<inline>-radius`: the corner between a block edge and an inline edge.
    Corner(LogicalEdge, LogicalEdge),
    CornerShape(LogicalEdge, LogicalEdge),
    Size(SizeGroup, LogicalAxis),
    Overflow(LogicalAxis),
    Overscroll(LogicalAxis),
}

fn edge_of(s: &str) -> Option<LogicalEdge> {
    Some(match s {
        "block-start" => LogicalEdge::BlockStart,
        "block-end" => LogicalEdge::BlockEnd,
        "inline-start" => LogicalEdge::InlineStart,
        "inline-end" => LogicalEdge::InlineEnd,
        _ => return None,
    })
}

fn axis_of(s: &str) -> Option<LogicalAxis> {
    match s {
        "inline" => Some(LogicalAxis::Inline),
        "block" => Some(LogicalAxis::Block),
        _ => None,
    }
}

fn edges(axis: LogicalAxis) -> [LogicalEdge; 2] {
    match axis {
        LogicalAxis::Inline => [LogicalEdge::InlineStart, LogicalEdge::InlineEnd],
        LogicalAxis::Block => [LogicalEdge::BlockStart, LogicalEdge::BlockEnd],
    }
}

const BORDER_PARTS: [EdgeGroup; 3] = [EdgeGroup::BorderWidth, EdgeGroup::BorderStyle, EdgeGroup::BorderColor];

// A logical side and the two ends of its axis use the same affixes.
macro_rules! logical_edges {
    ($($group:ident => ($prefix:literal, $suffix:literal),)+) => {
        /// The two longhands of a start/end pair, such as `border-block-color`.
        fn pair(name: &str) -> Option<[LogicalProp; 2]> {
            let (group, axis) = match name {
                $(concat!($prefix, "inline", $suffix) => (EdgeGroup::$group, LogicalAxis::Inline),
                  concat!($prefix, "block", $suffix) => (EdgeGroup::$group, LogicalAxis::Block),)+
                _ => return None,
            };
            Some(edges(axis).map(|edge| LogicalProp::Edge(group, edge)))
        }

        fn edge_longhand(name: &str) -> Option<LogicalProp> {
            use LogicalEdge::*;
            Some(match name {
                $(concat!($prefix, "inline-start", $suffix) => LogicalProp::Edge(EdgeGroup::$group, InlineStart),
                  concat!($prefix, "inline-end", $suffix) => LogicalProp::Edge(EdgeGroup::$group, InlineEnd),
                  concat!($prefix, "block-start", $suffix) => LogicalProp::Edge(EdgeGroup::$group, BlockStart),
                  concat!($prefix, "block-end", $suffix) => LogicalProp::Edge(EdgeGroup::$group, BlockEnd),)+
                _ => return None,
            })
        }
    };
}

logical_edges! {
    Margin => ("margin-", ""),
    Padding => ("padding-", ""),
    Inset => ("inset-", ""),
    ScrollMargin => ("scroll-margin-", ""),
    ScrollPadding => ("scroll-padding-", ""),
    BorderWidth => ("border-", "-width"),
    BorderStyle => ("border-", "-style"),
    BorderColor => ("border-", "-color"),
}

impl LogicalProp {
    pub fn from_name(name: &str) -> Option<Self> {
        use LogicalAxis::*;
        use LogicalEdge::*;
        Some(match name {
            "inline-size" => Self::Size(SizeGroup::Size, Inline),
            "block-size" => Self::Size(SizeGroup::Size, Block),
            "min-inline-size" => Self::Size(SizeGroup::MinSize, Inline),
            "min-block-size" => Self::Size(SizeGroup::MinSize, Block),
            "max-inline-size" => Self::Size(SizeGroup::MaxSize, Inline),
            "max-block-size" => Self::Size(SizeGroup::MaxSize, Block),
            "contain-intrinsic-inline-size" => Self::Size(SizeGroup::ContainIntrinsic, Inline),
            "contain-intrinsic-block-size" => Self::Size(SizeGroup::ContainIntrinsic, Block),
            "overflow-inline" => Self::Overflow(Inline),
            "overflow-block" => Self::Overflow(Block),
            "overscroll-behavior-inline" => Self::Overscroll(Inline),
            "overscroll-behavior-block" => Self::Overscroll(Block),
            "border-start-start-radius" => Self::Corner(BlockStart, InlineStart),
            "border-start-end-radius" => Self::Corner(BlockStart, InlineEnd),
            "border-end-start-radius" => Self::Corner(BlockEnd, InlineStart),
            "border-end-end-radius" => Self::Corner(BlockEnd, InlineEnd),
            "corner-start-start-shape" => Self::CornerShape(BlockStart, InlineStart),
            "corner-start-end-shape" => Self::CornerShape(BlockStart, InlineEnd),
            "corner-end-start-shape" => Self::CornerShape(BlockEnd, InlineStart),
            "corner-end-end-shape" => Self::CornerShape(BlockEnd, InlineEnd),
            _ => return edge_longhand(name),
        })
    }

    /// The physical longhand this property sets in writing space `ws`.
    pub fn resolve(self, ws: WritingSpace) -> PropId {
        use PropId as P;
        match self {
            LogicalProp::Edge(g, e) => g.sides()[ws.physical_side(e)],
            LogicalProp::Corner(b, i) => crate::corner_props::RADIUS_IDS[ws.physical_corner(b, i)],
            LogicalProp::CornerShape(b, i) => crate::corner_props::SHAPE_IDS[ws.physical_corner(b, i)],
            LogicalProp::Size(g, a) => {
                let (w, h) = match g {
                    SizeGroup::Size => (P::Width, P::Height),
                    SizeGroup::MinSize => (P::MinWidth, P::MinHeight),
                    SizeGroup::MaxSize => (P::MaxWidth, P::MaxHeight),
                    SizeGroup::ContainIntrinsic => (P::ContainIntrinsicWidth, P::ContainIntrinsicHeight),
                };
                if ws.axis_is_width(a) { w } else { h }
            }
            LogicalProp::Overflow(a) => if ws.axis_is_width(a) { P::OverflowX } else { P::OverflowY },
            LogicalProp::Overscroll(a) => if ws.axis_is_width(a) { P::OverscrollBehaviorX } else { P::OverscrollBehaviorY },
        }
    }
}

/// All logical declarations keep the same target order for CSS-wide keywords
/// and for the unset fallback of an invalid substitution.
#[derive(Clone, Copy)]
enum Targets {
    One(LogicalProp),
    Pair([LogicalProp; 2]),
    Corners(&'static [PropId]),
    Border([LogicalProp; 3], Option<[LogicalProp; 3]>),
}

impl Targets {
    fn parse(name: &str) -> Option<Self> {
        if let Some(prop) = LogicalProp::from_name(name) { return Some(Self::One(prop)); }
        if let Some(pair) = pair(name) { return Some(Self::Pair(pair)); }
        if let Some(ids) = crate::corner_props::logical_longhands(name) { return Some(Self::Corners(ids)); }
        let edge = |e| BORDER_PARTS.map(|g| LogicalProp::Edge(g, e));
        let side = name.strip_prefix("border-")?;
        if let Some(side) = edge_of(side) { return Some(Self::Border(edge(side), None)); }
        let [start, end] = edges(axis_of(side)?).map(edge);
        Some(Self::Border(start, Some(end)))
    }

    fn each(self, mut set: impl FnMut(LogicalProp)) {
        match self {
            Self::One(prop) => set(prop),
            Self::Pair(pair) => pair.into_iter().for_each(set),
            Self::Corners(ids) => ids.iter().copied().map(crate::corner_props::logical_corner).for_each(set),
            Self::Border(start, end) => start.into_iter().chain(end.into_iter().flatten()).for_each(set),
        }
    }
}

/// `border-block` / `border-inline`: both sides of an axis.
fn border_axis(name: &str) -> Option<LogicalAxis> {
    axis_of(name.strip_prefix("border-")?)
}

/// True when `name` is a flow-relative longhand or shorthand.
pub(crate) fn is_logical(name: &str) -> bool {
    Targets::parse(unprefixed(&lowercase(name))).is_some()
}

/// Expands a flow-relative declaration into logical longhands.
/// Returns `None` when `name` is not logical, or `Some(valid)` otherwise.
pub(crate) fn expand_prepared_logical(name: &str, value: &[Token], out: &mut Vec<(LogicalProp, Vec<Token>)>) -> Option<bool> {
    let lower = lowercase(name);
    let n = unprefixed(&lower);
    let targets = Targets::parse(n)?;
    if is_css_wide_tokens(value) {
        targets.each(|prop| out.push((prop, value.to_vec())));
        return Some(true);
    }
    Some(match targets {
        Targets::One(prop) => {
            out.push((prop, value.to_vec()));
            true
        }
        Targets::Pair(ids) => crate::shorthand_box::two_values(&split_components(value), &ids, out),
        Targets::Corners(_) => {
            let mut expanded = Vec::new();
            if !crate::corner_props::expand(n, value, &mut expanded)? { return Some(false); }
            out.extend(expanded.into_iter().map(|(id, v)| (crate::corner_props::logical_corner(id), v)));
            true
        }
        Targets::Border(start, end) => {
            let comps = split_components(value);
            if comps.is_empty() { return Some(false); }
            // The border parser groups IDs by component. Keep the existing
            // declaration order, with the end side emitted before the start.
            match end {
                Some(end) => expand_border(&comps, &[end[0], start[0], end[1], start[1], end[2], start[2]], out),
                None => expand_border(&comps, &start, out),
            }
        }
    })
}

/// Expands `name: value` into physical `PropId`s for writing space `ws`
/// (used after `var()` substitution).
pub(crate) fn expand_for_direction(name: &str, value: &[Token], ws: WritingSpace, out: &mut Vec<(PropId, Vec<Token>)>) -> bool {
    let mut logical = Vec::new();
    if let Some(ok) = expand_prepared_logical(name, value, &mut logical) {
        if !ok {
            return false;
        }
        out.extend(logical.into_iter().map(|(lp, v)| (lp.resolve(ws), v)));
        return true;
    }
    crate::shorthand::expand(name, value, out)
}

/// Physical `PropId`s affected by `name` in writing space `ws` (for invalid-at-computed-value-time `unset`).
pub(crate) fn prop_ids_for_direction(name: &str, ws: WritingSpace) -> Vec<PropId> {
    if let Some(targets) = Targets::parse(unprefixed(&lowercase(name))) {
        let mut ids = Vec::new();
        targets.each(|prop| ids.push(prop.resolve(ws)));
        return ids;
    }
    let canon = crate::prop_id::canonical_property(name);
    PropId::from_name(canon)
        .map(|id| vec![id])
        .unwrap_or_else(|| crate::prop_id::shorthand_longhands(canon).unwrap_or(&[]).to_vec())
}

const BORDER_SIDES: [&str; 4] = ["border-top", "border-right", "border-bottom", "border-left"];

/// Transitions match physical properties. A pair's order is immaterial, so
/// vertical flow can use the other axis' precomputed longhand list.
pub(crate) fn transition_target(name: &str, ws: WritingSpace) -> Option<crate::anim::TransitionProp> {
    use crate::anim::TransitionProp;
    let name = unprefixed(name);
    if let Some(lp) = LogicalProp::from_name(name) {
        return Some(TransitionProp::Property(lp.resolve(ws)));
    }
    let vertical;
    let shorthand = if let Some(edge) = name.strip_prefix("border-").and_then(edge_of) {
        BORDER_SIDES[ws.physical_side(edge)]
    } else if pair(name).is_some() || border_axis(name).is_some() {
        if ws.inline_is_y() {
            vertical = if name.contains("-block") { name.replace("-block", "-inline") }
                else { name.replace("-inline", "-block") };
            &vertical
        } else {
            name
        }
    } else {
        return None;
    };
    crate::prop_id::shorthand_longhands(shorthand).map(TransitionProp::Shorthand)
}

/// Read both ends in logical order, using the same physical properties as the cascade.
pub(crate) fn computed_shorthand(key: &str, ws: WritingSpace, read: impl Fn(&str) -> String) -> Option<String> {
    if let Some(props) = pair(key) {
        let [start, end] = props.map(|p| read(p.resolve(ws).name()));
        return Some(crate::props_ext::format_pair(&start, &end));
    }
    // A whole-axis border has only one width, style and color for both sides.
    let [start, end] = edges(border_axis(key)?).map(|e| read(BORDER_SIDES[ws.physical_side(e)]));
    Some(if start == end { start } else { String::new() })
}

/// The physical equivalent of a logical longhand or a single-side border shorthand.
pub(crate) fn physical_name(name: &str, ws: WritingSpace) -> Option<&str> {
    if let Some(lp) = LogicalProp::from_name(name) {
        return Some(lp.resolve(ws).name());
    }
    let edge = edge_of(name.strip_prefix("border-")?)?;
    Some(BORDER_SIDES[ws.physical_side(edge)])
}

/// Computed style accepts vendor-prefixed logical properties too.
pub(crate) fn computed_physical_name(key: &str, ws: WritingSpace) -> &str {
    physical_name(unprefixed(key), ws).unwrap_or_else(|| crate::prop_id::aliased_property(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::Direction;
    use crate::writing_mode::WritingMode;

    #[test]
    fn transition_targets_use_the_elements_axes_but_keep_their_names() {
        use crate::ua::tests::{read, El};
        use crate::{parse_inline_style, StyleEngine};
        let engine = StyleEngine::new();
        let parent = engine.compute_style(El("div"), None, &parse_inline_style(
            "transition-property: block-size, margin-inline-start, padding-block, border-block-start"
        ), Default::default());
        assert!(parent.box_style.anim.as_ref().unwrap().transition_property[1].matches(PropId::MarginLeft));
        let child = engine.compute_style(El("div"), Some(&parent), &parse_inline_style(
            "writing-mode: vertical-rl; direction: rtl; transition-property: inherit"
        ), Default::default());
        assert_eq!(read(&child, "transition-property"), "block-size, margin-inline-start, padding-block, border-block-start");
        let props = &child.box_style.anim.as_ref().unwrap().transition_property;
        assert!(props[0].matches(PropId::Width));
        assert!(props[1].matches(PropId::MarginBottom));
        assert!(props[2].matches(PropId::PaddingRight) && props[2].matches(PropId::PaddingLeft));
        assert!(props[3].matches(PropId::BorderRightColor));
    }

    #[test]
    fn keyframes_resolve_logical_declarations_in_the_target_writing_space() {
        use crate::ua::tests::{read, El};
        use crate::{parse_inline_style, StyleEngine};
        let engine = StyleEngine::new();
        let base = engine.compute_style(El("div"), None, &parse_inline_style(
            "direction: rtl; writing-mode: vertical-rl; --ends: 5px 9px"
        ), Default::default());
        let frame = parse_inline_style("block-size: 30px; margin-inline: var(--ends); margin-bottom: 12px");
        let (style, properties) = engine.compute_keyframe_style(&base, None, &frame, Default::default());
        assert!(properties.contains(&PropId::Width) && !properties.contains(&PropId::Height));
        assert!(properties.contains(&PropId::MarginBottom) && properties.contains(&PropId::MarginTop));
        assert_eq!(read(&style, "width"), "30px");
        assert_eq!(read(&style, "margin-inline"), "12px 9px");
    }

    #[test]
    fn default_aliases_and_logical_grammar_share_the_same_edges() {
        use crate::prop_id::canonical_property;
        for (edge, side) in [("block-start", "top"), ("inline-end", "right"), ("block-end", "bottom"), ("inline-start", "left")] {
            assert_eq!(canonical_property(&format!("border-{edge}")), format!("border-{side}"));
            for group in ["margin", "padding", "scroll-margin", "scroll-padding"] {
                assert_eq!(canonical_property(&format!("{group}-{edge}")), format!("{group}-{side}"));
            }
            for part in ["width", "style", "color"] {
                assert_eq!(canonical_property(&format!("border-{edge}-{part}")), format!("border-{side}-{part}"));
            }
            assert_eq!(canonical_property(&format!("inset-{edge}")), side);
        }
        let prefixed = "-webkit-margin-inline-start";
        assert_eq!(canonical_property(prefixed), prefixed);
        assert_eq!(computed_physical_name(prefixed, WritingSpace::default()), "margin-left");
    }

    #[test]
    fn logical_longhands_resolve_in_every_writing_space() {
        let vrl = WritingSpace::new(WritingMode::VerticalRl, Direction::Ltr);
        let rtl = WritingSpace::new(WritingMode::HorizontalTb, Direction::Rtl);
        let r = |n: &str, ws| LogicalProp::from_name(n).map(|lp| lp.resolve(ws).name());
        assert_eq!(r("margin-block-start", vrl), Some("margin-right"));
        assert_eq!(r("padding-inline-end", vrl), Some("padding-bottom"));
        assert_eq!(r("inset-inline-start", rtl), Some("right"));
        assert_eq!(r("border-block-end-color", vrl), Some("border-left-color"));
        assert_eq!(r("border-start-end-radius", rtl), Some("border-top-left-radius"));
        assert_eq!(r("inline-size", vrl), Some("height"));
        assert_eq!(r("max-block-size", vrl), Some("max-width"));
        assert_eq!(r("contain-intrinsic-block-size", WritingSpace::default()), Some("contain-intrinsic-height"));
        assert_eq!(r("overflow-inline", vrl), Some("overflow-y"));
        assert_eq!(r("overscroll-behavior-block", vrl), Some("overscroll-behavior-x"));
        assert_eq!(r("scroll-margin-block-start", vrl), Some("scroll-margin-right"));
        assert_eq!(r("scroll-padding-inline-end", rtl), Some("scroll-padding-left"));
        assert_eq!(r("margin-top", vrl), None, "physical names are not logical");
        let mut out = Vec::new();
        assert!(expand_for_direction("border-block", &crate::tokenizer::tokenize("1px solid red"), vrl, &mut out));
        let names: Vec<_> = out.iter().map(|(id, _)| id.name()).collect();
        assert!(names.contains(&"border-right-style") && names.contains(&"border-left-color") && names.len() == 6, "{names:?}");
        assert_eq!(names, ["border-left-width", "border-left-style", "border-left-color",
            "border-right-width", "border-right-style", "border-right-color"]);
        let unset = prop_ids_for_direction("-webkit-border-block", vrl);
        assert_eq!(unset.iter().map(|id| id.name()).collect::<Vec<_>>(), ["border-right-width", "border-right-style",
            "border-right-color", "border-left-width", "border-left-style", "border-left-color"]);
        assert_eq!(prop_ids_for_direction("corner-inline-start", rtl),
            [PropId::BorderTopRightRadius, PropId::BorderBottomRightRadius, PropId::CornerTopRightShape, PropId::CornerBottomRightShape]);
        out.clear();
        assert!(expand_for_direction("margin-inline", &crate::tokenizer::tokenize("1px 2px"), vrl, &mut out));
        assert_eq!(out.iter().map(|(id, _)| id.name()).collect::<Vec<_>>(), ["margin-top", "margin-bottom"]);
        out.clear();
        assert!(expand_for_direction("scroll-padding-block", &crate::tokenizer::tokenize("auto 2px"), vrl, &mut out));
        assert_eq!(out.iter().map(|(id, _)| id.name()).collect::<Vec<_>>(), ["scroll-padding-right", "scroll-padding-left"]);
        assert_eq!(computed_physical_name("border-inline-start", rtl), "border-right");
        assert!(is_logical("-webkit-margin-inline-start") && !is_logical("margin"));
    }
}
