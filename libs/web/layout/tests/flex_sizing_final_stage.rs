#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Rect, Size};

#[derive(Clone, Copy)]
struct Element(&'static str);

impl SelectorElement for Element {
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

struct Scene(StyleEngine);

impl Scene {
    fn style(&self, tag: &'static str, css: &str, parent: Option<&ComputedStyle>) -> ComputedStyle {
        let view = ViewportCtx { width: 800., height: 600., ..Default::default() };
        self.0.compute_style(Element(tag), parent, &parse_inline_style(css), view)
    }
}

fn layout(node: LayoutInputNode) -> PaintableTree {
    compute_layout(&node, Size::new(800., 600.), &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).unwrap()
}

fn image(id: u32, style: ComputedStyle) -> LayoutInputNode {
    let mut node = LayoutInputNode::element(id, "img", style, vec![]);
    if let LayoutInputNode::Element { replaced, .. } = &mut node {
        replaced.intrinsic_size = Some(Size::new(30., 10.));
    }
    node
}

#[test]
fn flex_wrap_balance_distributes_items_evenly_across_k_lines() {
    let s = Scene(StyleEngine::new());
    let style = s.style("div", "display:flex; width:200px; flex-wrap:balance", None);
    let child = s.style("div", "flex:none; width:60px; height:10px", Some(&style));
    let items = (1..=4).map(|i| LayoutInputNode::element(i, "div", child.clone(), vec![])).collect();
    let tree = layout(LayoutInputNode::element(0, "div", style, items));
    assert_eq!((rect(&tree, 2).x, rect(&tree, 2).y), (60., 0.));
    assert_eq!((rect(&tree, 3).x, rect(&tree, 3).y), (0., 10.));
    assert_eq!((rect(&tree, 4).x, rect(&tree, 4).y), (60., 10.));
}

#[test]
fn flex_vertical_rl_baseline_alignment_anchors_right_edge() {
    let s = Scene(StyleEngine::new());
    for (align, x) in [("first baseline", 760.), ("last baseline", 750.)] {
        let outer = s.style("div", &format!("display:flex; writing-mode:vertical-rl; inline-size:200px; block-size:max-content; padding:10px; align-items:{align}; line-height:0"), None);
        let inner = s.style("div", "display:flex; border:5px solid; padding:10px", Some(&outer));
        let item = |id, size, parent: &ComputedStyle| {
            let item = s.style("div", "", Some(parent));
            let span = s.style("span", &format!("display:inline-block; width:{size}px; height:{size}px"), Some(&item));
            LayoutInputNode::element(id, "div", item, vec![LayoutInputNode::element(id + 10, "span", span, vec![])])
        };
        let items = vec![item(3, 10, &inner), item(4, 30, &inner)];
        let kids = vec![item(1, 20, &outer), LayoutInputNode::element(2, "div", inner, items)];
        let tree = layout(LayoutInputNode::element(0, "div", outer, kids));
        assert_eq!(rect(&tree, 2).x, 730., "nested container stays at block-end for {align}");
        assert_eq!(rect(&tree, 1).x, x, "nested line's {align} from the physical right");
    }
}

#[test]
fn contain_intrinsic_size_with_aspect_ratio_and_replaced() {
    let s = Scene(StyleEngine::new());
    let root = s.style("div", "display:block", None);
    let img = s.style("img", "contain:size; contain-intrinsic-width:100px; aspect-ratio:2/1", Some(&root));
    let tree = layout(LayoutInputNode::element(0, "div", root, vec![image(1, img)]));
    assert_eq!((rect(&tree, 1).width, rect(&tree, 1).height), (100., 50.));
}

#[test]
fn stretch_keyword_in_flex_item_and_replaced_element() {
    let s = Scene(StyleEngine::new());
    for sizing in ["border-box", "content-box"] {
        let root = s.style("div", "display:flex; flex-direction:column; width:200px; align-items:flex-start", None);
        let css = format!("width:stretch; height:20px; margin:0 10px; padding:0 5px; box-sizing:{sizing}");
        let kids = vec![
            LayoutInputNode::element(1, "div", s.style("div", &css, Some(&root)), vec![]),
            image(2, s.style("img", &css, Some(&root))),
        ];
        let tree = layout(LayoutInputNode::element(0, "div", root, kids));
        for id in [1, 2] {
            assert_eq!(rect(&tree, id).width, 180., "margin-box stretch for {sizing}, item {id}");
        }
    }
}

#[test]
fn replaced_intrinsic_percent_width_with_aspect_ratio() {
    let s = Scene(StyleEngine::new());
    let parent = s.style("div", "display:block; width:max-content; height:70px", None);
    let img = s.style("img", "display:block; height:100%; aspect-ratio:2/1", Some(&parent));
    let tree = layout(LayoutInputNode::element(0, "div", parent, vec![image(1, img)]));
    assert_eq!((rect(&tree, 0).width, rect(&tree, 1).width), (140., 140.));
}
