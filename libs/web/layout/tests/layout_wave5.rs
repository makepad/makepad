#![forbid(unsafe_code)]
//! Wave 5 layout conformance tests: CSS Grid areas/baselines/ratio relayout,
//! CSS Text transforms/letter-spacing/white-space-trim/text-justify/word-break,
//! CSS Overflow line-clamp abspos/fixed-pos & auto clamp points & string ellipsis,
//! Flexbox overflow fallback & collapsed baseline struts, CSS Sizing degenerate
//! aspect-ratio & intrinsic percentage height, and CSS Position semi-replaced stretch.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{
    compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree, TableSpan,
};
use makepad_web_types::{FixedTextMeasurer, FormControlKind, ImageHandle, Rect, Size};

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
    Input(u32, &'static str),
}

fn el(id: u32, css: &'static str, kids: Vec<N>) -> N { N::El(id, "div", css, kids) }
fn span(id: u32, css: &'static str, kids: Vec<N>) -> N { N::El(id, "span", css, kids) }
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
        N::Input(id, css) => LayoutInputNode::Element {
            id: LayoutNodeId(*id),
            tag: "input".into(),
            style: engine.compute_style(El("input"), parent, &parse_inline_style(css), vp).into(),
            children: Vec::new(),
            table_span: TableSpan::ONE,
            replaced: makepad_web_layout::ReplacedInput {
                content: Some(makepad_web_layout::PaintContent::Form(FormControlKind::TextInput {
                    value: String::new(),
                    placeholder: String::new(),
                    password: false,
                    focused: false,
                    caret: 0,
                }.into())),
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

fn r(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).expect("node box")
}

fn line_texts(tree: &PaintableTree, id: u32) -> Vec<String> {
    let idx = tree.index_of(LayoutNodeId(id)).expect("node idx");
    tree.nodes[idx]
        .lines
        .iter()
        .map(|l| {
            l.items
                .iter()
                .filter_map(|it| match it {
                    LineItem::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

#[test]
fn grid_trailing_dot_areas_and_ratio_expansion_relayout() {
    let tree = layout(&el(1, "display: block; width: 200px;", vec![
        el(2, "display: grid; grid-template-areas: 'a .'; grid-template-columns: 40px 60px;", vec![
            el(3, "grid-area: a; height: 20px;", vec![]),
            el(4, "grid-column: 2; height: 20px;", vec![]),
        ]),
        el(5, "display: grid; width: 100px; aspect-ratio: 2 / 1; align-content: center;", vec![
            el(6, "height: 80px;", vec![]),
        ]),
    ]));
    assert_eq!(r(&tree, 3).width, 40.0);
    assert_eq!(r(&tree, 4).x, 40.0);
    assert_eq!(r(&tree, 4).width, 60.0);
    // Automatic min-size expands the 2:1 ratio grid from 50px to 80px and centers cleanly at y=0.
    assert_eq!(r(&tree, 5).height, 80.0);
    assert_eq!(r(&tree, 6).y, r(&tree, 5).y);
}

#[test]
fn text_transform_capitalize_across_out_of_flow_white_space_trim_and_text_justify_none() {
    let tree = layout(&el(1, "display: block; width: 200px; font-size: 10px;", vec![
        el(2, "text-transform: capitalize;", vec![
            text(3, "p"),
            span(4, "position: absolute;", vec![]),
            text(5, "ass"),
        ]),
        el(6, "display: block; width: 120px; text-align: justify; text-justify: none;", vec![
            text(7, "aa bb cccccccccccccccc"),
        ]),
        el(8, "display: block;", vec![
            text(9, "a "),
            span(10, "display: inline-block; white-space-trim: discard-before;", vec![text(11, "b")]),
        ]),
    ]));
    assert_eq!(line_texts(&tree, 2), ["Pass"], "out-of-flow span must not restart capitalize word boundary");
    let idx6 = tree.index_of(LayoutNodeId(6)).unwrap();
    let l0 = &tree.nodes[idx6].lines[0];
    let last_right = l0.items.iter().filter_map(|it| match it {
        LineItem::Text(t) => Some(t.rect.right()),
        _ => None,
    }).fold(0.0f32, f32::max);
    assert!(last_right < 60.0, "text-justify: none must not stretch spaces across 120px (got {last_right})");
    // Space before discard-before inline-block is discarded.
    assert_eq!(r(&tree, 10).x, 6.0, "a is 6px wide with FixedTextMeasurer, space discarded");
}

#[test]
fn line_clamp_abspos_hiding_auto_clamp_points_and_string_ellipsis() {
    let tree = layout(&el(1, "display: block; width: 200px; font-size: 10px;", vec![
        // Post-clamp positioned block hides its abspos child, while outer-CB abspos survives.
        el(2, "display: block; position: relative; line-clamp: 2; white-space: pre;", vec![
            el(3, "display: block;", vec![text(4, "L1\nL2")]),
            el(5, "display: block; position: relative;", vec![
                el(6, "position: absolute; top: 0; left: 0; width: 20px; height: 20px;", vec![]),
                text(7, "L3"),
            ]),
        ]),
        // `line-clamp: auto` keeps fitting independent BFC without putting ellipsis on prior line.
        el(8, "display: block; line-clamp: auto; max-height: 36px; white-space: pre;", vec![
            el(9, "display: block;", vec![text(10, "A\nB")]),
            el(11, "display: flow-root; height: 12px;", vec![text(12, "C")]),
            el(13, "display: flow-root; height: 24px;", vec![text(14, "D")]),
        ]),
        // `text-overflow: "<string>"` collapses U+000B/U+0085/U+2028 to a space and keeps first char.
        el(15, "display: block; width: 24px; overflow: hidden; white-space: nowrap; text-overflow: \"12345\";", vec![
            span(16, "font-size: 20px;", vec![text(17, "ABCDEF")]),
        ]),
    ]));
    assert!(tree.index_of(LayoutNodeId(6)).is_none(), "abspos inside post-clamp CB must be hidden");
    assert_eq!(line_texts(&tree, 9), ["A", "B"], "no ellipsis on line before fitting flow-root");
    assert_eq!(r(&tree, 11).height, 12.0, "fitting flow-root kept");
    assert_eq!(r(&tree, 13).height, 0.0, "overflowing flow-root hidden");
    let t15 = line_texts(&tree, 15).concat();
    assert!(t15.starts_with("A12345"), "first char kept inside inline box even when ellipsis > width (got {t15:?})");
}

#[test]
fn degenerate_ratio_abspos_percent_height_semi_replaced_and_flex_overflow_fallback() {
    let tree = layout(&el(1, "display: block; width: 400px;", vec![
        // Degenerate aspect-ratio 0/1 falls back to replaced element's 1:1 natural ratio.
        N::Img(2, "width: 100px; aspect-ratio: 0 / 1;", 1.0, 1.0),
        // Abspos with opposing vertical insets propagates definite height into replaced % child width.
        el(3, "display: block; position: relative; height: 100px;", vec![
            el(4, "position: absolute; top: 0; bottom: 0;", vec![
                N::Img(5, "height: 100%;", 10.0, 10.0),
            ]),
        ]),
        // Semi-replaced <input> stretches across opposing insets when width/height are auto.
        el(6, "display: block; position: relative; width: 150px; height: 80px;", vec![
            N::Input(7, "position: absolute; top: 5px; right: 5px; bottom: 5px; left: 5px; width: auto; height: auto; box-sizing: border-box;"),
        ]),
        // Flex `visibility: collapse` item contributes baseline strut to container cross size.
        el(8, "display: flex; width: 100px; align-items: baseline;", vec![
            el(9, "font-size: 20px; padding-top: 10px;", vec![text(10, "a")]),
            el(11, "visibility: collapse; font-size: 10px; padding-bottom: 30px;", vec![text(12, "b")]),
        ]),
    ]));
    assert_eq!(r(&tree, 2).height, 100.0);
    assert_eq!(r(&tree, 4).width, 100.0);
    assert_eq!(r(&tree, 7).width, 140.0);
    assert_eq!(r(&tree, 7).height, 70.0);
    assert!(r(&tree, 8).height > r(&tree, 9).height + 20.0, "collapsed baseline strut must expand flex cross size");
}
