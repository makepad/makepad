//! CSS Logical Properties Level 1: flow-relative margins, paddings, insets,
//! borders, corner radii, sizes and overflow, resolved to their physical
//! longhands against the element's [`WritingSpace`] (`writing-mode` +
//! `direction`, CSS Writing Modes 4 §6).

use crate::prop_id::PropId;
use crate::shorthand::{expand_border_logical, is_css_wide_tokens};
use crate::tokenizer::Token;
use crate::values::split_components;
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
    Size(SizeGroup, LogicalAxis),
    Overflow(LogicalAxis),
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

fn group_of(prefix: &str) -> Option<EdgeGroup> {
    Some(match prefix {
        "margin" => EdgeGroup::Margin,
        "padding" => EdgeGroup::Padding,
        "inset" => EdgeGroup::Inset,
        _ => return None,
    })
}

fn border_part(s: &str) -> Option<EdgeGroup> {
    Some(match s {
        "width" => EdgeGroup::BorderWidth,
        "style" => EdgeGroup::BorderStyle,
        "color" => EdgeGroup::BorderColor,
        _ => return None,
    })
}

fn edges(axis: LogicalAxis) -> [LogicalEdge; 2] {
    match axis {
        LogicalAxis::Inline => [LogicalEdge::InlineStart, LogicalEdge::InlineEnd],
        LogicalAxis::Block => [LogicalEdge::BlockStart, LogicalEdge::BlockEnd],
    }
}

const BORDER_PARTS: [EdgeGroup; 3] = [EdgeGroup::BorderWidth, EdgeGroup::BorderStyle, EdgeGroup::BorderColor];

impl LogicalProp {
    pub fn from_name(name: &str) -> Option<Self> {
        use LogicalProp as L;
        if let Some((prefix, rest)) = name.split_once('-') {
            if let (Some(g), Some(e)) = (group_of(prefix), edge_of(rest)) {
                return Some(L::Edge(g, e));
            }
        }
        if let Some(rest) = name.strip_prefix("border-") {
            if let Some(radius) = rest.strip_suffix("-radius") {
                let (b, i) = radius.split_once('-')?;
                let side = |s: &str, block: bool| match (s, block) {
                    ("start", true) => Some(LogicalEdge::BlockStart),
                    ("end", true) => Some(LogicalEdge::BlockEnd),
                    ("start", false) => Some(LogicalEdge::InlineStart),
                    ("end", false) => Some(LogicalEdge::InlineEnd),
                    _ => None,
                };
                return Some(L::Corner(side(b, true)?, side(i, false)?));
            }
            let (edge, part) = rest.rsplit_once('-')?;
            return Some(L::Edge(border_part(part)?, edge_of(edge)?));
        }
        let size = |s: &str| match s {
            "inline-size" => Some(LogicalAxis::Inline),
            "block-size" => Some(LogicalAxis::Block),
            _ => None,
        };
        if let Some(a) = size(name) {
            return Some(L::Size(SizeGroup::Size, a));
        }
        for (prefix, g) in [("min-", SizeGroup::MinSize), ("max-", SizeGroup::MaxSize), ("contain-intrinsic-", SizeGroup::ContainIntrinsic)] {
            if let Some(a) = name.strip_prefix(prefix).and_then(size) {
                return Some(L::Size(g, a));
            }
        }
        name.strip_prefix("overflow-").and_then(axis_of).map(L::Overflow)
    }

    /// The physical longhand this property sets in writing space `ws`.
    pub fn resolve(self, ws: WritingSpace) -> PropId {
        use PropId as P;
        match self {
            LogicalProp::Edge(g, e) => {
                let sides = match g {
                    EdgeGroup::Margin => [P::MarginTop, P::MarginRight, P::MarginBottom, P::MarginLeft],
                    EdgeGroup::Padding => [P::PaddingTop, P::PaddingRight, P::PaddingBottom, P::PaddingLeft],
                    EdgeGroup::Inset => [P::Top, P::Right, P::Bottom, P::Left],
                    EdgeGroup::BorderWidth => [P::BorderTopWidth, P::BorderRightWidth, P::BorderBottomWidth, P::BorderLeftWidth],
                    EdgeGroup::BorderStyle => [P::BorderTopStyle, P::BorderRightStyle, P::BorderBottomStyle, P::BorderLeftStyle],
                    EdgeGroup::BorderColor => [P::BorderTopColor, P::BorderRightColor, P::BorderBottomColor, P::BorderLeftColor],
                };
                sides[ws.physical_side(e)]
            }
            LogicalProp::Corner(b, i) => [
                P::BorderTopLeftRadius,
                P::BorderTopRightRadius,
                P::BorderBottomRightRadius,
                P::BorderBottomLeftRadius,
            ][ws.physical_corner(b, i)],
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
        }
    }
}

/// The two longhands of a start/end pair shorthand (`margin-inline`, `border-block-color`, ...).
fn pair(name: &str) -> Option<[LogicalProp; 2]> {
    let (head, tail) = name.rsplit_once('-')?;
    if let (Some(g), Some(a)) = (group_of(head), axis_of(tail)) {
        return Some(edges(a).map(|e| LogicalProp::Edge(g, e)));
    }
    let (axis, part) = head.strip_prefix("border-").zip(border_part(tail))?;
    Some(edges(axis_of(axis)?).map(|e| LogicalProp::Edge(part, e)))
}

/// The `(width, style, color)` longhands of `border-block-start`, `border-inline-end`, ...
fn border_side(name: &str) -> Option<[LogicalProp; 3]> {
    let e = edge_of(name.strip_prefix("border-")?)?;
    Some(BORDER_PARTS.map(|g| LogicalProp::Edge(g, e)))
}

/// `border-block` / `border-inline`: both sides of an axis.
fn border_axis(name: &str) -> Option<LogicalAxis> {
    axis_of(name.strip_prefix("border-")?)
}

/// Strips a vendor prefix when the unprefixed name is a logical property.
fn strip_vendor_logical(name: &str) -> &str {
    for prefix in ["-webkit-", "-moz-", "-ms-", "-o-"] {
        if let Some(rest) = name.strip_prefix(prefix) {
            if is_logical_name(rest) {
                return rest;
            }
        }
    }
    name
}

fn is_logical_name(n: &str) -> bool {
    LogicalProp::from_name(n).is_some() || pair(n).is_some() || border_side(n).is_some() || border_axis(n).is_some()
}

/// True when `name` is a flow-relative longhand or shorthand.
pub(crate) fn is_logical(name: &str) -> bool {
    let lower;
    let name = if name.bytes().any(|b| b.is_ascii_uppercase()) {
        lower = name.to_ascii_lowercase();
        lower.as_str()
    } else {
        name
    };
    is_logical_name(strip_vendor_logical(name))
}

/// Expands a flow-relative declaration into logical longhands.
/// Returns `None` when `name` is not logical, or `Some(valid)` otherwise.
pub(crate) fn expand_prepared_logical(name: &str, value: &[Token], out: &mut Vec<(LogicalProp, Vec<Token>)>) -> Option<bool> {
    let lower = name.to_ascii_lowercase();
    let n = strip_vendor_logical(&lower);
    if let Some(lp) = LogicalProp::from_name(n) {
        out.push((lp, value.to_vec()));
        return Some(true);
    }
    let wide = is_css_wide_tokens(value);
    if let Some(p) = pair(n) {
        if wide {
            out.extend(p.map(|lp| (lp, value.to_vec())));
            return Some(true);
        }
        let comps = split_components(value);
        if comps.is_empty() || comps.len() > 2 {
            return Some(false);
        }
        out.push((p[0], comps[0].to_vec()));
        out.push((p[1], comps[comps.len() - 1].to_vec()));
        return Some(true);
    }
    let sides: Vec<[LogicalProp; 3]> = if let Some(side) = border_side(n) {
        vec![side]
    } else {
        let axis = border_axis(n)?;
        edges(axis).iter().map(|e| BORDER_PARTS.map(|g| LogicalProp::Edge(g, *e))).collect()
    };
    if wide {
        out.extend(sides.iter().flatten().map(|lp| (*lp, value.to_vec())));
        return Some(true);
    }
    let comps = split_components(value);
    if comps.is_empty() {
        return Some(false);
    }
    let mut first = Vec::with_capacity(3);
    if !expand_border_logical(&comps, &sides[0], &mut first) {
        return Some(false);
    }
    for side in &sides[1..] {
        out.extend(side.iter().zip(&first).map(|(lp, (_, v))| (*lp, v.clone())));
    }
    out.extend(first);
    Some(true)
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
    let mut logical = Vec::new();
    let wide = [Token::Ident("unset".into())];
    if expand_prepared_logical(name, &wide, &mut logical).is_some() {
        return logical.into_iter().map(|(lp, _)| lp.resolve(ws)).collect();
    }
    let canon = crate::prop_id::canonical_property(name);
    PropId::from_name(canon)
        .map(|id| vec![id])
        .unwrap_or_else(|| crate::prop_id::shorthand_longhands(canon).unwrap_or(&[]).to_vec())
}

/// Maps a logical property name to its physical property name for `getComputedStyle` in `ws`.
pub(crate) fn computed_physical_name(key: &str, ws: WritingSpace) -> &str {
    let n = strip_vendor_logical(key);
    if let Some(lp) = LogicalProp::from_name(n) {
        return lp.resolve(ws).name();
    }
    if let Some(e) = n.strip_prefix("border-").and_then(edge_of) {
        return ["border-top", "border-right", "border-bottom", "border-left"][ws.physical_side(e)];
    }
    crate::prop_id::canonical_property(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::style::Direction;
    use crate::writing_mode::WritingMode;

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
        assert_eq!(r("margin-top", vrl), None, "physical names are not logical");
        let mut out = Vec::new();
        assert!(expand_for_direction("border-block", &crate::tokenizer::tokenize("1px solid red"), vrl, &mut out));
        let names: Vec<_> = out.iter().map(|(id, _)| id.name()).collect();
        assert!(names.contains(&"border-right-style") && names.contains(&"border-left-color") && names.len() == 6, "{names:?}");
        out.clear();
        assert!(expand_for_direction("margin-inline", &crate::tokenizer::tokenize("1px 2px"), vrl, &mut out));
        assert_eq!(out.iter().map(|(id, _)| id.name()).collect::<Vec<_>>(), ["margin-top", "margin-bottom"]);
        assert_eq!(computed_physical_name("border-inline-start", rtl), "border-right");
        assert!(is_logical("-webkit-margin-inline-start") && !is_logical("margin"));
    }
}
