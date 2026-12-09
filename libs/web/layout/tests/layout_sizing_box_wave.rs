#![forbid(unsafe_code)]
//! Sizing 4 `stretch` / `stretch()` and Box 4 `margin-trim` on block
//! containers, through the public layout entry point.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, LengthOrAuto, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree, TableSpan};
use makepad_web_types::{FixedTextMeasurer, Rect, Size};

#[derive(Clone, Copy)]
struct El(&'static str);

impl SelectorElement for El {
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

struct N(u32, &'static str, Vec<N>);

const VP: Size = Size::new(800.0, 600.0);

fn build(engine: &StyleEngine, n: &N, parent: Option<&ComputedStyle>) -> LayoutInputNode {
    let vp = ViewportCtx { width: VP.width, height: VP.height, dpi: 1.0, dark_mode: false };
    let style = engine.compute_style(El("div"), parent, &parse_inline_style(n.1), vp);
    let children = n.2.iter().map(|k| build(engine, k, Some(&style))).collect();
    LayoutInputNode::Element {
        id: LayoutNodeId(n.0),
        tag: "div".into(),
        style,
        children,
        table_span: TableSpan::ONE,
        intrinsic_size: None,
        natural: None,
        image: None,
        svg: None,
        canvas: None,
        video: None,
        form: None,
        marker: None,
    }
}

fn layout(root: N) -> PaintableTree {
    let engine = StyleEngine::new();
    compute_layout(&build(&engine, &root, None), VP, &mut FixedTextMeasurer)
}

fn bbox(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).expect("node missing from paint tree")
}

#[test]
fn stretch_fills_the_margin_box_in_both_axes() {
    let engine = StyleEngine::new();
    let vp = ViewportCtx { width: VP.width, height: VP.height, dpi: 1.0, dark_mode: false };
    let s = engine.compute_style(El("div"), None, &parse_inline_style("width: stretch; max-height: -webkit-fill-available"), vp);
    assert_eq!(s.box_style.width, LengthOrAuto::Stretch(None), "stretch parses to its own value, not auto");
    assert_eq!(s.box_style.max_height, LengthOrAuto::Stretch(None), "the -webkit- alias parses as stretch");

    let tree = layout(N(1, "width: 200px; height: 300px; display: flow-root", vec![
        // Inline axis: the border box is the cb less the margins, whatever box-sizing says.
        N(2, "width: stretch; height: 10px; margin: 0 5px 0 15px; padding: 0 3px; border: 2px solid; box-sizing: border-box", vec![]),
        // stretch() fits the margin box to the argument; a float takes it too.
        N(3, "float: left; width: stretch(50%); height: stretch(150px); margin-bottom: 50px", vec![]),
    ]));
    assert_eq!(bbox(&tree, 2).width, 180.0, "width: stretch subtracts the 20px of margins");
    assert_eq!(bbox(&tree, 2).x, 15.0, "the start margin is kept");
    assert_eq!(bbox(&tree, 3).width, 100.0, "stretch(50%) of the 200px cb");
    assert_eq!(bbox(&tree, 3).height, 100.0, "stretch(150px) less the 50px margin");

    // A block margin that adjoins a non-BFC parent's edge counts as zero (CSSWG 11044),
    // one behind the parent's border does not; an indefinite cb falls back to auto.
    let tree = layout(N(1, "", vec![
        N(2, "height: 100px", vec![N(3, "height: stretch; margin: 10px 0", vec![])]),
        N(4, "height: 100px; border-bottom: 5px solid", vec![N(5, "height: stretch; margin: 10px 0", vec![])]),
        N(6, "", vec![N(7, "height: stretch", vec![N(8, "height: 20px", vec![])])]),
    ]));
    assert_eq!(bbox(&tree, 3).height, 100.0, "both margins adjoin the parent's edges");
    assert_eq!(bbox(&tree, 5).height, 90.0, "the bottom border stops the end margin from adjoining");
    assert_eq!(bbox(&tree, 7).height, 20.0, "indefinite cb: stretch behaves as auto");
}

#[test]
fn margin_trim_drops_adjoining_child_margins_up_to_collapse_boundaries() {
    let tree = layout(N(1, "display: flow-root", vec![
        N(2, "margin-trim: block; width: 100px", vec![
            N(3, "height: 0; margin-top: 100px", vec![]),
            N(4, "height: 50px; margin: 40px 0", vec![]),
            N(5, "height: 0; margin-top: 50px", vec![]),
        ]),
        N(6, "height: 10px", vec![]),
    ]));
    assert_eq!(bbox(&tree, 4).y, bbox(&tree, 2).y, "start margins of the leading self-collapsing child and the first solid child are trimmed");
    assert_eq!(bbox(&tree, 2).height, 50.0, "the container holds only the solid child");
    assert_eq!(bbox(&tree, 5).y, bbox(&tree, 4).y + 50.0, "a trailing self-collapsing child sits at the content end");
    assert_eq!(bbox(&tree, 6).y, bbox(&tree, 2).y + 50.0, "no trimmed margin escapes the container's end edge");

    // block-end trimming follows the margin into a wrapper it collapses through, but not past a border.
    let tree = layout(N(1, "display: flow-root; margin-trim: block-end; width: 200px", vec![
        N(2, "margin-bottom: 20px", vec![N(3, "height: 50px; margin-bottom: 50px", vec![])]),
    ]));
    assert_eq!(bbox(&tree, 1).height, 50.0, "the wrapper's and the child's end margins are both trimmed");
    let tree = layout(N(1, "display: flow-root; margin-trim: block-end; width: 200px", vec![
        N(2, "margin-bottom: 20px; border-bottom: 1px solid", vec![N(3, "height: 50px; margin-bottom: 50px", vec![])]),
    ]));
    assert_eq!(bbox(&tree, 1).height, 101.0, "a border keeps the inner margin inside the wrapper");
}
