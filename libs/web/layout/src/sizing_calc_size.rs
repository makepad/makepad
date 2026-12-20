#![forbid(unsafe_code)]
//! Used values of calc-size() in the property's box-sizing space.
use makepad_web_css::{BoxSizing, BoxStyle, CalcSizeBasis, PropId};

pub(crate) fn eval_calc_size(
    bs: &BoxStyle,
    id: PropId,
    cb: Option<f32>,
    pb: f32,
    measure_basis: impl Fn(&CalcSizeBasis) -> Option<f32>,
) -> Option<f32> {
    let calc = bs.calc_size_expression(id)?;
    let inset = if bs.limits.box_sizing == BoxSizing::BorderBox { pb } else { 0.0 };
    let value = calc.resolve(cb, &|basis| measure_basis(basis).map(|size| size + inset))?;
    Some((value - inset).max(0.0))
}

/// Evaluate a preferred or limiting size in content coordinates. For a preferred
/// size, a definite opposite content size supplies the ratio-dependent auto basis.
/// For min-size, the caller supplies the automatic minimum for its layout mode.
pub(crate) fn calc_size_with_ratio(
    bs: &BoxStyle, id: PropId, cb: Option<f32>, pb: [f32; 2],
    opposite: Option<f32>, ratio: Option<f32>, basis: impl Fn(&CalcSizeBasis) -> Option<f32>,
) -> Option<f32> {
    let width = matches!(id, PropId::Width | PropId::MinWidth | PropId::MaxWidth);
    eval_calc_size(bs, id, cb, pb[usize::from(!width)], |keyword| {
        if *keyword == CalcSizeBasis::Auto && matches!(id, PropId::Width | PropId::Height) {
            if let Some((size, ratio)) = opposite.zip(ratio) {
                let box_sizing = crate::sizing::ratio_box(bs);
                return Some(if width { crate::sizing::ratio_w(size, ratio, pb[0], pb[1], box_sizing) }
                    else { crate::sizing::ratio_h(size, ratio, pb[0], pb[1], box_sizing) });
            }
        }
        basis(keyword)
    })
}

/// Resolve independently definite calculations first, then any auto basis
/// that can transfer from the other dimension. Two auto bases remain indefinite.
pub(crate) fn definite_calc_sizes(
    bs: &BoxStyle, cb: [Option<f32>; 2], pb: [f32; 2], forced: [Option<f32>; 2], ratio: Option<f32>,
) -> [Option<f32>; 2] {
    let Some(ext) = bs.ext.as_deref() else { return [None; 2] };
    let ids = [PropId::Width, PropId::Height];
    let has = ids.map(|id| ext.extra(id).is_some_and(|css| css.starts_with("calc-size(")));
    if !has[0] && !has[1] { return [None; 2]; }
    let resolve = |i: usize, opposite| calc_size_with_ratio(bs, ids[i], cb[i], pb, opposite, ratio, |_| None);
    let initial: [Option<f32>; 2] = std::array::from_fn(|i| if has[i] { resolve(i, None) } else { None });
    let props = [(&bs.width, &bs.limits.min_width, &bs.limits.max_width), (&bs.height, &bs.limits.min_height, &bs.limits.max_height)];
    std::array::from_fn(|i| {
        if !has[i] || initial[i].is_some() { return initial[i]; }
        let j = 1 - i;
        let (size, min, max) = props[j];
        let (lo, hi) = crate::sizing::min_max(min, max, cb[j], pb[j], bs.limits.box_sizing);
        let opposite = forced[j].or_else(|| {
            let value = if has[j] { initial[j] } else { crate::sizing::content_size(size, cb[j], pb[j], bs.limits.box_sizing) };
            value.map(|v| crate::sizing::clamp(v, lo, hi))
        })?;
        resolve(i, Some(opposite))
    })
}

/// Resolve a keyword in content coordinates. Intrinsics are measured only when the
/// expression requires them. The caller supplies the property's automatic size.
pub(crate) fn calc_with_intrinsics(
    bs: &BoxStyle, id: PropId, cb: Option<f32>, pb: f32, available: f32,
    auto: f32, intrinsics: impl FnOnce() -> (f32, f32),
) -> Option<f32> {
    let intrinsic = std::cell::LazyCell::new(intrinsics);
    super::eval_calc_size(bs, id, cb, pb, |basis| {
        use CalcSizeBasis as B;
        Some(match basis {
            B::Auto => auto,
            B::MinContent => intrinsic.0,
            B::MaxContent | B::Content => intrinsic.1,
            B::Stretch => available,
            B::FitContent => available.max(intrinsic.0).min(intrinsic.1),
            B::FitContentLimit(length) => length.resolve_opt(cb)?.max(intrinsic.0).min(intrinsic.1),
            B::Length(_) | B::Nested(_) | B::Any => return None, // Resolved by CalcSizeExpr.
        })
    })
}

/// A column flex container reports its intrinsic height to the BFC, which
/// evaluates the used height. Flex its items against that same used height.
pub(crate) fn calc_flex_height(b: &crate::box_tree::BoxNode<'_>, basis: f32) -> Option<f32> {
    let bs = &b.style.box_style;
    bs.ext.as_deref()?.extra(PropId::Height)?;
    let pb = if bs.limits.box_sizing == BoxSizing::BorderBox {
        let edges = crate::bfc::box_edges(&b.style, 0.0);
        edges.border.vertical() + bs.padding.top.resolve_opt(None)? + bs.padding.bottom.resolve_opt(None)?
    } else { 0.0 };
    eval_calc_size(bs, PropId::Height, None, pb, |keyword| match keyword {
        CalcSizeBasis::Auto | CalcSizeBasis::Content | CalcSizeBasis::MaxContent => Some(basis),
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use crate::{compute_layout, LayoutInputNode, LayoutNodeId};
    use makepad_web_css::{tokenize, AspectRatio, BoxSizing, ComputedStyle, Display, LengthOrAuto, LengthPercentage, Position, PropId};
    use makepad_web_types::{FixedTextMeasurer, Size};

    fn block() -> ComputedStyle {
        let mut style = ComputedStyle::default();
        style.box_style.display = Display::Block;
        style
    }

    #[test]
    fn calc_size_transfers_definite_axis_through_aspect_ratio() {
        use makepad_web_css::{AlignItems, CalcSizeBasis, FlexDirection};
        for id in [PropId::Width, PropId::Height, PropId::MinWidth, PropId::MinHeight] {
            let width = matches!(id, PropId::Width | PropId::MinWidth);
            let preferred = matches!(id, PropId::Width | PropId::Height);
            let mut item = block();
            let bs = &mut item.box_style;
            let ratio = if width { 0.5 } else { 2.0 };
            bs.limits_mut().aspect_ratio = AspectRatio { auto: false, ratio: Some((ratio, 1.0)) };
            if width { bs.height = LengthOrAuto::px(100.); } else { bs.width = LengthOrAuto::px(100.); }
            let expr = if preferred { "calc-size(auto, size + 50px)" } else { "calc-size(auto, size - 50px)" };
            assert!(bs.set_calc_size(id, &tokenize(expr), &Default::default()));
            let automatic_min = |keyword: &CalcSizeBasis| (*keyword == CalcSizeBasis::Auto && !preferred).then_some(150.);
            assert_eq!(super::calc_size_with_ratio(bs, id, None, [0.; 2], Some(100.), Some(ratio), automatic_min),
                Some(100.), "{id:?}");
            let viewport = Size::new(300., 200.);
            let mut child = block();
            if width { child.box_style.width = LengthOrAuto::px(150.); } else { child.box_style.height = LengthOrAuto::px(150.); }
            let children = if preferred { vec![] } else { vec![LayoutInputNode::element(2, "div", child, vec![])] };
            let mut flex = block();
            flex.box_style.display = Display::Flex;
            flex.box_style.align_items = AlignItems::FlexStart;
            if !width { flex.box_style.flex_direction = FlexDirection::Column; }
            let run = |root, item| {
                let child = LayoutInputNode::element(1, "div", item, children.clone());
                let tree = compute_layout(&LayoutInputNode::element(0, "div", root, vec![child]), viewport, &mut FixedTextMeasurer);
                tree.border_box(LayoutNodeId(1)).unwrap()
            };
            let rect = run(flex, item.clone());
            assert_eq!((rect.width, rect.height), (100., 100.), "flex {id:?}");
            if preferred {
                item.box_style.position = Position::Absolute;
                let rect = run(block(), item);
                assert_eq!((rect.width, rect.height), (100., 100.), "absolute {id:?}");
            } else if width {
                let mut wrapper = block();
                wrapper.box_style.width = LengthOrAuto::FitContent(None);
                let child = LayoutInputNode::element(1, "div", item, children);
                let tree = compute_layout(&LayoutInputNode::element(0, "div", wrapper, vec![child]), viewport, &mut FixedTextMeasurer);
                assert_eq!(tree.nodes[0].content_box.width, 100., "shrink-to-fit contribution");
            }
        }
        let mut item = block();
        let bs = &mut item.box_style;
        bs.limits_mut().box_sizing = BoxSizing::BorderBox;
        bs.limits_mut().aspect_ratio = AspectRatio { auto: false, ratio: Some((2., 1.)) };
        bs.height = LengthOrAuto::px(55.);
        assert!(bs.set_calc_size(PropId::Width, &tokenize("calc-size(auto, size + 5px)"), &Default::default()));
        assert_eq!(super::definite_calc_sizes(bs, [None; 2], [10., 5.], [None; 2], Some(2.)), [Some(105.), None]);

        for display in [Display::Block, Display::Flex, Display::Grid] {
            let mut parent = block();
            parent.box_style.display = display;
            parent.box_style.align_items = AlignItems::FlexStart;
            let mut style = block();
            if display == Display::Block { style.box_style.position = Position::Absolute; }
            assert!(style.box_style.set_calc_size(PropId::Width,
                &tokenize("calc-size(40px, size + 10px)"), &Default::default()));
            let mut image = LayoutInputNode::element(1, "img", style, vec![]);
            if let LayoutInputNode::Element { replaced, .. } = &mut image {
                replaced.intrinsic_size = Some(Size::new(20., 10.));
            }
            let tree = compute_layout(&LayoutInputNode::element(0, "div", parent, vec![image]),
                Size::new(300., 200.), &mut FixedTextMeasurer);
            let r = tree.border_box(LayoutNodeId(1)).unwrap();
            assert_eq!((r.width, r.height), (50., 25.), "replaced natural ratio in {display:?}");
        }
    }

    #[test]
    fn calc_size_flex_basis_aspect_ratio_and_abspos_imcb() {
        let mut root = block();
        root.box_style.display = Display::Flex;
        root.box_style.position = Position::Relative;
        root.box_style.width = LengthOrAuto::px(200.0);
        let mut item = block();
        let bs = &mut item.box_style;
        bs.height = LengthOrAuto::px(20.0);
        bs.limits_mut().aspect_ratio = AspectRatio { auto: false, ratio: Some((2.0, 1.0)) };
        assert!(bs.set_calc_size(PropId::FlexBasis, &tokenize("calc-size(auto, size + 5px)"), &Default::default()));
        let mut abs = block();
        let bs = &mut abs.box_style;
        bs.position = Position::Absolute;
        bs.pos_mut().inset.left = LengthOrAuto::px(20.0);
        bs.pos_mut().inset.right = LengthOrAuto::px(40.0);
        assert!(bs.set_calc_size(PropId::MaxWidth, &tokenize("calc-size(stretch, size / 2)"), &Default::default()));
        let root = LayoutInputNode::element(0, "div", root, vec![
            LayoutInputNode::element(1, "div", item, vec![]), LayoutInputNode::element(2, "div", abs, vec![]),
        ]);
        let tree = compute_layout(&root, Size::new(300.0, 150.0), &mut FixedTextMeasurer);
        assert_eq!(tree.border_box(LayoutNodeId(1)).unwrap().width, 45.0);
        assert_eq!(tree.border_box(LayoutNodeId(2)).unwrap().width, 70.0);
    }

    #[test]
    fn stretch_resolves_against_abspos_imcb_and_box_sizing() {
        let mut root = block();
        root.box_style.position = Position::Relative;
        root.box_style.width = LengthOrAuto::px(200.0);
        root.box_style.height = LengthOrAuto::px(100.0);
        let children = [BoxSizing::ContentBox, BoxSizing::BorderBox].into_iter().enumerate().map(|(i, sizing)| {
            let mut item = block();
            let bs = &mut item.box_style;
            bs.position = Position::Absolute;
            bs.limits_mut().box_sizing = sizing;
            bs.pos_mut().inset.left = LengthOrAuto::px(10.0);
            bs.pos_mut().inset.right = LengthOrAuto::px(40.0);
            bs.pos_mut().inset.bottom = LengthOrAuto::px(25.0);
            bs.margin.bottom = LengthOrAuto::px(5.0);
            bs.padding.left = LengthPercentage::Px(4.0);
            bs.padding.top = LengthPercentage::Px(6.0);
            bs.width = LengthOrAuto::Stretch(None);
            bs.height = LengthOrAuto::Stretch(None);
            LayoutInputNode::element(i as u32 + 1, "div", item, vec![])
        }).collect();
        let tree = compute_layout(&LayoutInputNode::element(0, "div", root, children), Size::new(300., 200.), &mut FixedTextMeasurer);
        for id in [1, 2] {
            let r = tree.border_box(LayoutNodeId(id)).unwrap();
            assert_eq!((r.width, r.height), (150.0, 70.0));
        }
    }
}
