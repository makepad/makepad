#![forbid(unsafe_code)]
//! Natural dimensions of replaced pictures through the public layout API.
use makepad_web_css::{parse_inline_style, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, NaturalDims, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Size, SvgHandle};

#[derive(Clone, Copy)]
struct Tag(&'static str);

impl SelectorElement for Tag {
    fn local_name(&self) -> &str { self.0 }
    fn id(&self) -> Option<&str> { None }
    fn has_class(self, _: &str) -> bool { false }
    fn attr(&self, _: &str) -> Option<&str> { None }
    fn parent_element(self) -> Option<Self> { None }
    fn prev_element_sibling(self) -> Option<Self> { None }
    fn next_element_sibling(self) -> Option<Self> { None }
    fn first_element_child(self) -> Option<Self> { None }
    fn is_empty(self) -> bool { false }
    fn is_root(self) -> bool { false }
    fn pseudo_state(self) -> PseudoState { PseudoState::default() }
}

fn dims(width: Option<f32>, height: Option<f32>, ratio: Option<f32>) -> NaturalDims {
    NaturalDims { width, height, ratio }
}

/// Box 1 contains picture 2. A separate root gives even a shrink-wrapped container
/// a definite containing block without forcing its own width.
fn layout(container: &str, picture: &str, dims: Option<NaturalDims>, paint_size: Size) -> PaintableTree {
    let vp = ViewportCtx { width: 400., height: 300., ..Default::default() };
    let engine = StyleEngine::new();
    let root = engine.compute_style(Tag("div"), None, &parse_inline_style("display:block"), vp);
    let parent = engine.compute_style(Tag("div"), Some(&root), &parse_inline_style(container), vp);
    let child = engine.compute_style(Tag("img"), Some(&parent), &parse_inline_style(picture), vp);
    let mut img = LayoutInputNode::element(2, "img", child, vec![]);
    if let LayoutInputNode::Element { replaced, .. } = &mut img {
        replaced.natural = dims;
        replaced.intrinsic_size = Some(paint_size);
        replaced.content = Some(makepad_web_layout::PaintContent::Svg(SvgHandle(1)));
    }
    let container = LayoutInputNode::element(1, "div", parent, vec![img]);
    let input = LayoutInputNode::element(0, "div", root, vec![container]);
    compute_layout(&input, Size::new(vp.width, vp.height), &mut FixedTextMeasurer)
}

fn size(tree: &PaintableTree, id: u32) -> (f32, f32) {
    let r = tree.border_box(LayoutNodeId(id)).expect("laid-out box");
    (r.width, r.height)
}

#[test]
fn natural_dims_css2_replaced_matrix() {
    let ratio = Some(2.);
    let sized = [(50.,25.), (40.,20.), (40.,20.), (80.,40.), (80.,40.)];
    for (kind, natural, expected) in [
        ("width and height", dims(Some(50.), Some(25.), ratio), sized),
        ("height and ratio", dims(None, Some(25.), ratio), sized),
        ("width and ratio", dims(Some(50.), None, ratio), sized),
        ("height alone", dims(None, Some(25.), None), [(300.,25.),(40.,25.),(300.,20.),(300.,25.),(300.,40.)]),
        ("width alone", dims(Some(50.), None, None), [(50.,150.),(40.,150.),(50.,20.),(80.,150.),(50.,150.)]),
        ("ratio alone", dims(None, None, ratio), [(200.,100.),(40.,20.),(40.,20.),(200.,100.),(200.,100.)]),
        ("no dimensions", NaturalDims::default(), [(300.,150.),(40.,150.),(300.,20.),(300.,150.),(300.,150.)]),
    ] {
        for (rule, expected) in ["", "width:40px", "height:20px", "min-width:80px", "min-height:40px"].into_iter().zip(expected) {
            let tree = layout("display:block;width:200px", rule, Some(natural), Size::new(300.,150.));
            assert_eq!(size(&tree, 2), expected, "{kind}, {rule}");
        }
    }
}

#[test]
fn natural_dims_grid_stretch_without_ratio() {
    let grid = "display:grid;width:350px;height:250px;grid-template:100% / 100%";
    for (natural, expected) in [
        (dims(Some(20.),None,None), [(350.,250.),(20.,250.),(350.,150.),(20.,150.)]),
        (dims(Some(0.),Some(20.),Some(0.5)), [(350.,250.),(125.,250.),(350.,700.),(0.,20.)]),
    ] {
        for (align, expected) in ["align-self:stretch;justify-self:stretch","align-self:stretch","justify-self:stretch",""]
            .into_iter().zip(expected) {
            let tree = layout(grid, align, Some(natural), Size::new(300.,150.));
            assert_eq!(size(&tree, 2), expected, "{natural:?}, {align}");
        }
    }
}

#[test]
fn natural_dims_abspos_percent_height_without_ratio() {
    let tree = layout("position:relative;display:block;width:200px;height:192px", "position:absolute;height:50%",
        Some(NaturalDims::default()), Size::new(300.,150.));
    assert_eq!(size(&tree, 2), (300.,96.));
}

#[test]
fn natural_dims_ratio_only_fills_or_contributes_zero() {
    let ratio_only = Some(dims(None, None, Some(2.)));
    for (width, rule, expected) in [("200px", "", (200.,100.)), ("max-content", "", (0.,0.)),
        ("max-content", "min-height:30px", (60.,30.))] {
        let tree = layout(&format!("display:block;width:{width}"), rule, ratio_only, Size::ZERO);
        assert_eq!(size(&tree, 1).0, expected.0, "container {width}, {rule}");
        assert_eq!(size(&tree, 2), expected, "picture in {width}, {rule}");
    }
    let tree = layout("display:block;writing-mode:vertical-rl;width:240px;height:75px",
        "display:block", ratio_only, Size::ZERO);
    assert_eq!(size(&tree, 2), (150., 75.), "vertical inline size fills the available physical height");
}

#[test]
fn natural_dims_none_keeps_legacy_path() {
    for (paint, rule, expected) in [
        (Size::new(300.,150.), "height:45px", (90.,45.)),
        (Size::new(50.,25.), "min-width:80px", (80.,40.)),
        (Size::new(0.,20.), "", (0.,20.)),
    ] {
        let tree = layout("display:block;width:200px", rule, None, paint);
        assert_eq!(size(&tree, 2), expected, "{paint:?}, {rule}");
    }
    for natural in [None, Some(dims(Some(50.), Some(25.), Some(2.)))] {
        let tree = layout("display:block;width:max-content;height:70px", "display:block;height:stretch",
            natural, Size::new(50., 25.));
        assert_eq!(size(&tree, 1).0, 140., "stretched picture contributes its transferred width for {natural:?}");
    }
}
