#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Rect, Size};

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

enum Node {
    Element(u32, Tag, &'static str, Vec<Node>),
    Text(u32, &'static str),
}

fn block(id: u32, css: &'static str, children: Vec<Node>) -> Node {
    Node::Element(id, Tag("div"), css, children)
}

fn layout(node: Node) -> PaintableTree {
    const VP: Size = Size::new(500.0, 400.0);
    fn build(engine: &StyleEngine, node: Node, parent: Option<&ComputedStyle>) -> LayoutInputNode {
        match node {
            Node::Element(id, tag, css, kids) => {
                let viewport = ViewportCtx { width: VP.width, height: VP.height, dpi: 1.0, dark_mode: false };
                let style = engine.compute_style(tag, parent, &parse_inline_style(css), viewport);
                let children = kids.into_iter().map(|n| build(engine, n, Some(&style))).collect();
                LayoutInputNode::element(id, tag.0, style, children)
            }
            Node::Text(id, text) => LayoutInputNode::text(id, text),
        }
    }
    compute_layout(&build(&StyleEngine::new(), node, None), VP, &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).expect("missing layout box")
}

fn tracks(tree: &PaintableTree, id: u32) -> &(Vec<f32>, Vec<f32>) {
    tree.find(LayoutNodeId(id)).unwrap().grid_tracks.as_ref().unwrap()
}

#[test]
fn intrinsic_auto_repeat_counts_tracks_from_items_and_gutters() {
    let tree = layout(block(1, "", vec![
        block(2, "display:grid-lanes; width:255px; column-gap:10px; grid-template-columns:20px repeat(auto-fill, max-content);", vec![
            block(3, "width:40px; grid-column:3", vec![]),
            block(4, "position:absolute; width:300px", vec![]),
        ]),
        block(5, "display:grid-lanes; height:130px; grid-template-rows:repeat(auto-fit, auto); row-gap:5px", vec![
            block(6, "height:55px; grid-row:span 2", vec![]),
        ]),
        block(7, "display:grid-lanes; width:100px; grid-template-columns:repeat(auto-fill, auto)", vec![
            block(8, "width:25px; grid-column:span missing 3", vec![]),
        ]),
    ]));
    // 20px + 4*(40px + 10px) fits. One more repetition would need 270px.
    assert_eq!(tracks(&tree, 2).0.len(), 5);
    // Each hypothetical row gets (55px - 5px)/2. Four rows and three gaps
    // fit. Auto-fit preserves both occupied rows and collapses the other two.
    assert_eq!(tracks(&tree, 7).0.len(), 4, "a named span without an anchor spans one track");
    let rows = &tracks(&tree, 5).1;
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[2..], [0.0, 0.0]);
    assert!(rows[0] >= 25.0 && rows[1] >= 25.0);
}

#[test]
fn static_position_uses_the_outer_display_before_blockification() {
    let tree = layout(block(1, "position:relative; width:120px; text-align:center", vec![
        block(2, "height:12px", vec![]),
        block(3, "float:left; width:40px; height:50px", vec![]),
        block(4, "position:absolute; display:inline; width:10px; height:10px", vec![]),
        Node::Element(5, Tag("span"), "position:absolute; display:block; width:10px; height:10px", vec![]),
    ]));
    assert_eq!(rect(&tree, 4), Rect::new(80.0, 12.0, 10.0, 10.0));
    assert_eq!(rect(&tree, 5), Rect::new(0.0, 12.0, 10.0, 10.0));

    let tree = layout(block(1, "position:relative; font-size:10px; line-height:20px", vec![
        Node::Text(2, "abcd"),
        block(3, "position:absolute; display:inline; width:10px; height:10px", vec![]),
        Node::Element(4, Tag("span"), "position:absolute; display:block; width:10px; height:10px", vec![]),
        Node::Text(5, "ef"),
    ]));
    assert_eq!(rect(&tree, 3), Rect::new(24.0, 0.0, 10.0, 10.0));
    assert_eq!(rect(&tree, 4), Rect::new(0.0, 20.0, 10.0, 10.0));
}

#[test]
fn positioned_inline_with_an_inline_axis_inset_preserves_the_bidi_run() {
    let scene = |anchor| {
        let span = |id, text_id, text| Node::Element(id, Tag("span"), "", vec![Node::Text(text_id, text)]);
        let mut kids = vec![span(2, 3, "AB")];
        if anchor {
            kids.push(block(4, "position:absolute; display:inline; left:7px; width:2px; height:2px", vec![]));
        }
        kids.push(span(5, 6, "CD"));
        layout(block(1, "direction:rtl; position:relative; width:100px; font-size:10px", kids))
    };
    let plain = scene(false);
    let positioned = scene(true);
    assert_eq!(rect(&positioned, 2), rect(&plain, 2));
    assert_eq!(rect(&positioned, 5), rect(&plain, 5));
    assert_eq!(rect(&positioned, 4).x, 7.0);
}

#[test]
fn intrinsic_lane_width_includes_automatic_items_at_every_start() {
    let tree = layout(block(1, "", vec![
        block(2, "display:inline-grid-lanes; grid-template-columns:repeat(3, auto); column-gap:5px", vec![
            block(3, "width:40px", vec![]),
            block(4, "width:60px; grid-column:2", vec![]),
        ]),
        block(5, "display:inline-grid-lanes; grid-template-columns:repeat(auto-fill, auto); min-width:61px", vec![
            block(6, "width:30px", vec![]),
        ]),
        block(7, "display:grid-lanes; width:150px; grid-template-columns:repeat(auto-fill, 10px auto)", vec![
            block(8, "width:50px; grid-column:span 2", vec![]),
        ]),
    ]));
    assert_eq!(rect(&tree, 2).width, 150.0, "40 + 60 + 40 plus two gutters");
    assert_eq!(rect(&tree, 5).width, 90.0, "round up to three repetitions for a definite minimum");
    assert_eq!(tracks(&tree, 7).0.len(), 6, "the 50px span occupies a 10px fixed track and a 40px intrinsic track");
}
