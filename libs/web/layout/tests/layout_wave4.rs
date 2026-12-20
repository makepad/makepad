#![forbid(unsafe_code)]
//! Wave 4 layout conformance tests: CSS Grid §11.5-11.7 track sizing & indefinite
//! percentage rows, CSS2 tables/margins/floats/root positioning, Flexbox visibility:collapse
//! & CSSWG #6794 aspect-ratio & table captions & order abspos painting, CSS Position inline
//! containing blocks & table relpos/abspos, CSS Sizing fit-content() & aspect-ratio, and
//! CSS Text SA script fallback line breaking.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{
    compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree, TableSpan,
};
use makepad_web_types::{FixedTextMeasurer, ImageHandle, Rect, Size};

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

enum N {
    El(u32, &'static str, &'static str, Vec<N>),
    Text(u32, &'static str),
    Img(u32, &'static str, f32, f32),
    Iframe(u32, &'static str),
}

fn el(id: u32, css: &'static str, kids: Vec<N>) -> N { N::El(id, "div", css, kids) }
fn tag(id: u32, t: &'static str, css: &'static str, kids: Vec<N>) -> N { N::El(id, t, css, kids) }
fn text(id: u32, t: &'static str) -> N { N::Text(id, t) }

const VP: Size = Size::new(800.0, 600.0);

fn build(engine: &StyleEngine, n: &N, parent: Option<&ComputedStyle>) -> LayoutInputNode {
    let vp = ViewportCtx { width: VP.width, height: VP.height, dpi: 1.0, dark_mode: false };
    match n {
        N::Text(id, t) => LayoutInputNode::text(*id, t),
        N::El(id, t, css, kids) => {
            let style = engine.compute_style(El(t), parent, &parse_inline_style(css), vp);
            let children = kids.iter().map(|k| build(engine, k, Some(&style))).collect();
            LayoutInputNode::element(*id, t, style, children)
        }
        N::Img(id, css, w, h) => LayoutInputNode::Element {
            id: LayoutNodeId(*id),
            tag: "img".into(),
            style: engine.compute_style(El("img"), parent, &parse_inline_style(css), vp).into(),
            children: Vec::new(),
            table_span: TableSpan::ONE,
            replaced: makepad_web_layout::ReplacedInput {
                intrinsic_size: Some(Size::new(*w, *h)),
                content: Some(makepad_web_layout::PaintContent::Image(ImageHandle(1))),
                ..Default::default()
            },
            marker: None,
        },
        N::Iframe(id, css) => LayoutInputNode::Element {
            id: LayoutNodeId(*id),
            tag: "iframe".into(),
            style: engine.compute_style(El("iframe"), parent, &parse_inline_style(css), vp).into(),
            children: Vec::new(),
            table_span: TableSpan::ONE,
            replaced: makepad_web_layout::ReplacedInput {
                intrinsic_size: Some(Size::new(300.0, 150.0)),
                ..Default::default()
            },
            marker: None,
        },
    }
}

fn layout(root: &N) -> PaintableTree {
    let engine = StyleEngine::new();
    let input = build(&engine, root, None);
    compute_layout(&input, VP, &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).expect("node box")
}

#[test]
fn grid_intrinsic_flex_percent_rows_and_aspect_ratio_min() {
    // Indefinite height grid with `1fr` + `50%` row and aspect-ratio grid container auto-min.
    let tree = layout(&el(0, "width:400px", vec![
        el(1, "display:grid;grid-template-columns:100px;grid-template-rows:60px 50%", vec![
            el(2, "height:60px", vec![]),
            el(3, "min-height:20px", vec![]),
        ]),
        el(4, "display:grid;width:100px;aspect-ratio:2/1", vec![
            el(5, "width:100%;height:100px", vec![]),
        ]),
    ]));
    // Row 1 = 60px, row 2 resolves 50% of 80px = 40px in 2nd pass (Grid 1 §7.2.1).
    assert_eq!(rect(&tree, 2).height, 60.0);
    assert_eq!(rect(&tree, 3).height, 40.0, "percentage row re-resolves in 2nd pass");
    // CSS Sizing 4 §5.2: grid container with aspect-ratio 2/1 (50px) grows to 100px item.
    assert_eq!(rect(&tree, 4).height, 100.0);
}

#[test]
fn css2_collapsed_table_padding_cols_visibility_and_min_height_margin() {
    let tree = layout(&el(0, "width:400px", vec![
        // Collapsed table ignores its own padding (CSS 2.1 §17.6.2).
        tag(1, "table", "display:table;border-collapse:collapse;padding:25px", vec![
            tag(2, "colgroup", "display:table-column-group;outline:5px solid red", vec![
                tag(3, "col", "display:table-column;width:50px", vec![]),
                tag(4, "col", "display:table-column;width:50px;visibility:collapse", vec![]),
            ]),
            tag(5, "tr", "display:table-row", vec![
                tag(6, "td", "display:table-cell;padding:0;width:50px;height:40px", vec![]),
                tag(7, "td", "display:table-cell;padding:0;width:50px;height:40px", vec![]),
            ]),
            tag(8, "tr", "display:table-row;visibility:collapse", vec![
                tag(9, "td", "display:table-cell;padding:0;height:80px", vec![]),
            ]),
        ]),
        // `min-height` prevents bottom margin from collapsing out when content < min-height.
        el(10, "min-height:60px", vec![
            el(11, "height:20px;margin-bottom:30px", vec![]),
        ]),
        el(12, "height:10px", vec![]),
    ]));
    assert_eq!(rect(&tree, 1).width, 50.0, "collapsed table ignores padding and collapsed col");
    assert_eq!(rect(&tree, 1).height, 40.0, "collapsed row contributes 0 height");
    assert_eq!(rect(&tree, 10).height, 60.0);
    assert_eq!(rect(&tree, 12).y, rect(&tree, 10).bottom(), "child mb did not collapse past min-height");
}

#[test]
fn flexbox_collapse_aspect_ratio_iframe_table_captions_and_order_abspos() {
    let tree = layout(&el(0, "width:800px", vec![
        // Flexbox §4.4: visibility:collapse item keeps cross strut, drops main size & gap.
        el(1, "display:flex;gap:10px", vec![
            el(2, "width:40px;height:20px", vec![]),
            el(3, "width:50px;height:80px;visibility:collapse", vec![]),
            el(4, "width:40px;height:20px", vec![]),
        ]),
        // CSSWG #6794: non-replaced flex item with aspect-ratio floors auto min at max(ratio, content).
        el(5, "display:flex;flex-direction:column;width:100px;height:0px", vec![
            el(6, "aspect-ratio:1/1", vec![]),
        ]),
        // Transferred cross min/max constraints on auto/auto flex item.
        el(7, "display:flex", vec![
            el(8, "min-height:50px;aspect-ratio:2/1;min-width:0px", vec![]),
        ]),
        // Iframe default 300x150 has no natural aspect ratio (does not transfer 400*2=800px).
        el(9, "display:flex;width:800px;height:400px", vec![
            N::Iframe(10, "flex:1 1 auto;border:0"),
            N::Iframe(11, "flex:1 1 auto;border:0"),
        ]),
        // Stretched table flex item sizes wrapper box (including captions) to 100px.
        el(12, "display:flex;width:100px;height:100px", vec![
            tag(13, "table", "display:table;flex-grow:1", vec![
                tag(14, "caption", "display:table-caption;height:30px", vec![]),
                tag(15, "tr", "display:table-row", vec![tag(16, "td", "display:table-cell", vec![])]),
            ]),
        ]),
        // Abspos children inside reordered flex items follow ancestor `order` paint order.
        el(17, "display:flex;position:relative;width:100px;height:100px", vec![
            el(18, "order:2", vec![el(19, "position:absolute;inset:0", vec![])]),
            el(20, "order:1", vec![el(21, "position:absolute;inset:0", vec![])]),
        ]),
    ]));
    assert_eq!(rect(&tree, 1).height, 80.0, "collapsed item preserves cross strut");
    assert_eq!(rect(&tree, 4).x, 50.0, "collapsed item removed from main axis and extra gap");
    assert_eq!(rect(&tree, 6).height, 100.0, "CSSWG #6794 auto-min keeps 100px ratio height");
    assert_eq!(rect(&tree, 8).width, 100.0, "transferred min-height 50px * 2/1 = 100px");
    assert_eq!(rect(&tree, 10).width, 400.0, "iframe splits 800px evenly without fake 2:1 ratio");
    assert_eq!(rect(&tree, 11).width, 400.0);
    assert_eq!(rect(&tree, 13).height, 100.0, "stretched table wrapper includes caption");
    let ord19 = tree.nodes.iter().find(|n| n.id == Some(LayoutNodeId(19))).unwrap().tree_order;
    let ord21 = tree.nodes.iter().find(|n| n.id == Some(LayoutNodeId(21))).unwrap().tree_order;
    assert!(ord19 > ord21, "order:2 abspos paints after order:1 abspos");
}

#[test]
fn position_inline_cb_table_relpos_and_abspos_tables() {
    let tree = layout(&el(0, "width:400px", vec![
        // Inline containing block (including split around a block child).
        el(1, "width:200px;line-height:1", vec![
            tag(2, "span", "display:inline;position:relative", vec![
                text(3, "AAAA"),
                el(4, "height:20px", vec![]),
                text(5, "BB"),
                el(6, "position:absolute;top:0;left:0;right:0;bottom:0", vec![]),
            ]),
        ]),
        // Relative percentage top on <tr> resolves against <tbody> specified height (10px), not 100px.
        tag(7, "table", "display:table;border-spacing:0", vec![
            tag(8, "tbody", "display:table-row-group;height:10px", vec![
                tag(9, "tr", "display:table-row;position:relative;top:100%", vec![
                    tag(10, "td", "display:table-cell;padding:0", vec![
                        el(11, "width:100px;height:100px", vec![]),
                    ]),
                ]),
            ]),
        ]),
        // Abspos table with opposing insets + margin:auto shrink-to-fits and centers.
        el(12, "position:relative;width:200px;height:100px", vec![
            tag(13, "div", "display:table;position:absolute;left:0;right:0;margin:auto;height:100px", vec![
                el(14, "width:100px;height:100px", vec![]),
            ]),
        ]),
        // Abspos table with right:0 uses post-layout expanded table width.
        el(15, "position:relative;width:300px;height:200px", vec![
            tag(16, "table", "display:table;position:absolute;width:100px;right:0;bottom:0;border-spacing:0", vec![
                tag(17, "tr", "display:table-row", vec![
                    tag(18, "td", "display:table-cell;padding:0", vec![
                        el(19, "width:160px;height:160px", vec![]),
                    ]),
                ]),
            ]),
        ]),
    ]));
    let cb_abs = rect(&tree, 6);
    assert_eq!(cb_abs.y, rect(&tree, 1).y, "split inline CB top aligns with first inline box");
    assert!(cb_abs.height > 20.0, "split inline CB spans across split block to last inline box");
    assert_eq!(rect(&tree, 9).y - rect(&tree, 8).y, 10.0, "tr top:100% resolves against tbody specified 10px");
    assert_eq!(rect(&tree, 13).width, 100.0, "abspos table shrink-to-fits");
    assert_eq!(rect(&tree, 13).x, 50.0, "abspos table centers with margin:auto");
    assert_eq!(rect(&tree, 16).width, 160.0);
    assert_eq!(rect(&tree, 16).right(), rect(&tree, 15).right(), "abspos table right:0 uses expanded width");
}

#[test]
fn sizing_fit_content_margins_cyclic_and_sa_line_breaking() {
    let tree = layout(&el(0, "width:400px", vec![
        // `fit-content(100px)` treats argument as margin-box size regardless of box-sizing.
        el(1, "width:max-content", vec![
            el(2, "width:fit-content(100px);margin-right:10px;height:20px", vec![
                el(3, "display:inline-block;width:60px;height:10px", vec![]),
                el(4, "display:inline-block;width:60px;height:10px", vec![]),
            ]),
        ]),
        // Cyclic `min-width: fit-content(50%)` resolves to min-content (100px).
        el(5, "width:min-content", vec![
            el(6, "width:50px;min-width:fit-content(50%)", vec![
                el(7, "display:inline-block;width:100px;height:10px", vec![]),
                el(8, "display:inline-block;width:100px;height:10px", vec![]),
            ]),
        ]),
        // Cyclic `max-width: fit-content(50%)` resolves to max-content (100px).
        el(9, "width:min-content", vec![
            el(10, "width:200px;max-width:fit-content(50%)", vec![
                el(11, "display:inline-block;width:50px;height:10px", vec![]),
                el(12, "display:inline-block;width:50px;height:10px", vec![]),
            ]),
        ]),
        // Transferred min-height is not capped by intrinsic `max-width: max-content`.
        el(13, "float:left", vec![
            el(14, "aspect-ratio:1/1;min-height:200px;max-width:max-content", vec![
                el(15, "width:50px;height:1px", vec![]),
            ]),
        ]),
        // SA script (Thai) fallback line breaking wraps inside narrow box instead of overflowing.
        el(16, "clear:both;width:40px", vec![
            text(17, "กรุงเทพคือสวยงาม"),
        ]),
        // Replaced image with aspect-ratio still works via Img helper.
        N::Img(18, "width:60px;aspect-ratio:2/1", 20.0, 20.0),
    ]));
    assert_eq!(rect(&tree, 1).width, 100.0, "fit-content(100px) margin-box contribution is 100px");
    assert_eq!(rect(&tree, 5).width, 100.0, "cyclic min-width fit-content(%) = min-content");
    assert_eq!(rect(&tree, 9).width, 100.0, "cyclic max-width fit-content(%) = max-content");
    assert_eq!(rect(&tree, 13).width, 200.0, "transferred min-height ignores intrinsic max-width");
    assert!(rect(&tree, 16).height > 20.0, "Thai text wraps across multiple lines under SA fallback");
    assert_eq!(rect(&tree, 18).height, 30.0);
}
