#![forbid(unsafe_code)]
//! Wave 7 layout conformance tests: Flexbox rounding/column-wrap/negative-overflow/
//! compressible-form/transferred-max, CSS Text `<wbr>`/white-space-collapse/soft-hyphen/
//! balance+floats+clamp/Georgian case mapping, CSS Overflow scroll-padding/transforms/
//! Thai grapheme ellipsis/line-clamp `flow_height`, CSS Sizing `fit-content` min/max
//! contributions & table-cell definite-height transfer, and CSS2 negative inline margins,
//! outside list markers, replaced table-internal display, abspos IMCB, and negative right floats.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{
    compute_layout, LayoutInputNode, LayoutNodeId, LineItem, MarkerInput, PaintableTree, TableSpan,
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
    Input(u32, &'static str, FormControlKind),
    ListItem(u32, &'static str, &'static str, Vec<N>),
}

fn el(id: u32, css: &'static str, kids: Vec<N>) -> N { N::El(id, "div", css, kids) }
fn tag(id: u32, t: &'static str, css: &'static str, kids: Vec<N>) -> N { N::El(id, t, css, kids) }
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
        N::Input(id, css, kind) => LayoutInputNode::Element {
            id: LayoutNodeId(*id),
            tag: "input".into(),
            style: engine.compute_style(El("input"), parent, &parse_inline_style(css), vp).into(),
            children: Vec::new(),
            table_span: TableSpan::ONE,
            replaced: makepad_web_layout::ReplacedInput {
                content: Some(makepad_web_layout::PaintContent::Form(kind.clone().into())),
                ..Default::default()
            },
            marker: None,
        },
        N::ListItem(id, css, marker_text, kids) => {
            let style = engine.compute_style(El("div"), parent, &parse_inline_style(css), vp);
            let children = kids.iter().map(|k| build(engine, k, Some(&style))).collect();
            LayoutInputNode::Element {
                id: LayoutNodeId(*id),
                tag: "div".into(),
                style: style.into(),
                children,
                table_span: TableSpan::ONE,
                replaced: Default::default(),
                marker: Some(Box::new(MarkerInput { text: (*marker_text).into(), style: None, from_content: false })),
            }
        }
    }
}

fn layout(root: N) -> PaintableTree {
    let engine = StyleEngine::new();
    let input = build(&engine, &root, None);
    compute_layout(&input, VP, &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).expect("node present")
}

fn line_texts(tree: &PaintableTree, id: u32) -> Vec<String> {
    let node = tree.find(LayoutNodeId(id)).expect("node present");
    node.lines
        .iter()
        .map(|l| {
            let mut s = String::new();
            for item in &l.items {
                if let LineItem::Text(t) = item {
                    s.push_str(&t.text);
                }
            }
            s
        })
        .collect()
}

#[test]
fn flexbox_rounding_negative_overflow_compressible_and_transferred_max() {
    // justify-content: space-between & main-axis margin-left: auto snap flush to end edge.
    let kids_sb: Vec<N> = (10..18).map(|i| el(i, "width: 5px; height: 10px", vec![])).collect();
    let kids_am: Vec<N> = (20..28).map(|i| el(i, "width: 5px; height: 10px; margin-left: auto", vec![])).collect();
    let tree = layout(el(
        1,
        "width: 500px",
        vec![
            el(2, "display: flex; width: 40.1px; justify-content: space-between", kids_sb),
            el(3, "display: flex; width: 40.1px", kids_am),
            // wrap-reverse reverses cross scrollable overflow direction.
            el(
                4,
                "display: flex; flex-wrap: wrap-reverse; overflow: auto; width: 50px; height: 50px; padding-top: 5px; padding-bottom: 10px",
                vec![
                    el(5, "width: 100%; height: 100px", vec![]),
                    el(6, "width: 100%; height: 100px", vec![]),
                ],
            ),
            // Compressible replaced <input> with percentage width shrinks to 0 auto min.
            el(
                7,
                "display: flex; width: 50px",
                vec![N::Input(
                    8,
                    "width: 100%; padding: 0; border: 0",
                    FormControlKind::TextInput { value: String::new(), placeholder: String::new(), password: false, focused: false, caret: 0 },
                )],
            ),
            // Transferred max-width caps content size suggestion on non-replaced column item.
            el(
                9,
                "display: flex; flex-direction: column; height: 1px",
                vec![el(
                    30,
                    "max-width: 25px; width: 100px; aspect-ratio: 1/8; padding-left: 15px; padding-top: 10px; box-sizing: border-box",
                    vec![el(31, "height: 500px", vec![])],
                )],
            ),
            // Multiline column flex shrink-to-fit uses single-column min-content width.
            el(
                32,
                "width: 150px",
                vec![el(
                    33,
                    "display: flex; flex-flow: column wrap; float: left; height: 35px",
                    vec![
                        el(34, "flex: none; width: 100px; height: 20px", vec![]),
                        el(35, "flex: none; width: 100px; height: 10px", vec![]),
                        el(36, "flex: none; width: 100px; height: 10px", vec![]),
                        el(37, "flex: none; width: 100px; height: 20px", vec![]),
                    ],
                )],
            ),
            // Column-wrap flex with height: 0 and min-height: min-content / max-content.
            el(
                38,
                "display: inline-flex; flex-flow: column wrap; width: 0; height: 0; min-width: max-content; min-height: max-content",
                vec![
                    el(39, "flex: none; width: 40px; height: 30px", vec![]),
                    el(40, "flex: none; width: 40px; height: 30px", vec![]),
                ],
            ),
        ],
    ));
    assert_eq!(rect(&tree, 17).right(), rect(&tree, 2).right(), "space-between last item flush with end");
    assert_eq!(rect(&tree, 27).right(), rect(&tree, 3).right(), "auto-margin last item flush with end");
    assert_eq!(
        tree.find(LayoutNodeId(4)).unwrap().scroll_size().height,
        215.0,
        "wrap-reverse cross overflow extends upward with top padding",
    );
    assert_eq!(rect(&tree, 8).width, 50.0, "compressible input shrinks inside 50px flex container");
    assert_eq!(rect(&tree, 30).height, 200.0, "transferred border-box max-width caps auto min-height");
    assert_eq!(rect(&tree, 33).width, 150.0, "multiline column flex float shrinks to available 150px");
    assert_eq!((rect(&tree, 38).width, rect(&tree, 38).height), (80.0, 30.0), "column wrap wraps at height:0 then clamps to min-height:max-content");
}

#[test]
fn css_text_wbr_soft_hyphen_white_space_collapse_balance_and_georgian() {
    let tree = layout(el(
        1,
        "width: 400px; font-size: 10px; line-height: 10px",
        vec![
            // <wbr> creates a soft wrap opportunity.
            el(2, "width: 40px", vec![text(3, "aaaa"), tag(4, "wbr", "", vec![]), text(5, "bbbb")]),
            // white-space-collapse: preserve-breaks + text-wrap-mode: nowrap preserves \n without wrapping.
            el(6, "width: 20px; white-space-collapse: preserve-breaks; text-wrap-mode: nowrap", vec![text(7, "aaaaaa\nbb")]),
            // Soft hyphen across inline spans & out-of-flow sibling.
            el(
                8,
                "width: 35px",
                vec![
                    span(9, "", vec![text(10, "aaaa\u{00AD}")]),
                    el(11, "position: absolute", vec![]),
                    span(12, "", vec![text(13, "bbbb")]),
                ],
            ),
            // Georgian Mkhedruli <-> Mtavruli text-transform.
            el(14, "text-transform: uppercase", vec![text(15, "\u{10D0}\u{10D1}\u{10FF}")]),
            el(16, "text-transform: lowercase", vec![text(17, "\u{1C90}\u{1C91}\u{1CBF}")]),
            el(18, "text-transform: capitalize", vec![text(19, "\u{10D0} \u{10D1}")]),
            // white-space: pre stays beside a float that leaves positive room.
            el(
                20,
                "width: 100px",
                vec![
                    el(21, "float: left; width: 40px; height: 20px", vec![]),
                    el(22, "white-space: pre", vec![text(23, "abcdefghijkl")]),
                ],
            ),
        ],
    ));
    assert_eq!(line_texts(&tree, 2).len(), 2, "<wbr> wraps long word across two lines");
    assert_eq!(line_texts(&tree, 6), vec!["aaaaaa", "bb"], "preserve-breaks + nowrap breaks only on \\n");
    let shy_lines = line_texts(&tree, 8);
    assert_eq!(shy_lines.len(), 2, "soft hyphen breaks across spans and out-of-flow");
    assert!(shy_lines[0].ends_with('\u{2010}') || shy_lines[0].ends_with('-'), "soft hyphen emits visible hyphen at break: {shy_lines:?}");
    assert_eq!(line_texts(&tree, 14), vec!["\u{1C90}\u{1C91}\u{1CBF}"], "Mkhedruli uppercases to Mtavruli");
    assert_eq!(line_texts(&tree, 16), vec!["\u{10D0}\u{10D1}\u{10FF}"], "Mtavruli lowercases to Mkhedruli");
    assert_eq!(line_texts(&tree, 18), vec!["\u{10D0} \u{10D1}"], "Mkhedruli unchanged under capitalize");
    assert_eq!(tree.find(LayoutNodeId(22)).unwrap().lines[0].rect.y, rect(&tree, 21).y, "pre line stays beside float");
}

#[test]
fn overflow_scroll_padding_self_collapsing_and_composed_transforms() {
    let tree = layout(el(
        1,
        "width: 400px",
        vec![
            // End padding applies to direct in-flow layout bounds, not overflowing descendant.
            el(
                2,
                "overflow: auto; width: 100px; height: 100px; padding-right: 20px; padding-bottom: 20px",
                vec![el(
                    3,
                    "width: 80px; height: 50px",
                    vec![el(4, "width: 200px; height: 150px", vec![])],
                )],
            ),
            // Self-collapsing child does not double-count margin-bottom in scroll area.
            el(
                5,
                "overflow: auto; width: 100px; height: 50px",
                vec![
                    el(6, "height: 40px", vec![]),
                    el(7, "margin-top: 30px; margin-bottom: 30px", vec![]),
                ],
            ),
            // Nested inverse rotations cancel before AABB, avoiding spurious scroll overflow.
            el(
                8,
                "overflow: auto; width: 100px; height: 100px",
                vec![el(
                    9,
                    "width: 0px; height: 0px; transform: rotate(45deg)",
                    vec![el(10, "width: 100px; height: 100px; transform-origin: 0 0; transform: rotate(-45deg)", vec![])],
                )],
            ),
            // text-overflow: ellipsis with empty inline box having margin still trims overflowing text.
            el(
                11,
                "width: 50px; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; font-size: 10px",
                vec![span(12, "margin-left: 20px", vec![]), text(13, "abcdefghij")],
            ),
        ],
    ));
    assert_eq!(tree.find(LayoutNodeId(2)).unwrap().scroll_size(), Size::new(200.0, 150.0));
    assert_eq!(tree.find(LayoutNodeId(5)).unwrap().scroll_size().height, 70.0);
    let s8 = tree.find(LayoutNodeId(8)).unwrap().scroll_size();
    assert!((s8.width - 100.0).abs() < 1.0 && (s8.height - 100.0).abs() < 1.0, "cancelling rotations yield ~100x100: {s8:?}");
    let ell = line_texts(&tree, 11).join("");
    assert!(ell.contains('\u{2026}'), "text-overflow ellipsis trims after empty margin span: {ell:?}");
}

#[test]
fn sizing_fit_content_keywords_table_cell_transfer_and_css2_layout() {
    let tree = layout(el(
        1,
        "width: 600px; font-size: 10px; line-height: 10px",
        vec![
            // min-width: fit-content and max-width: fit-content contribute min-content to lo and max-content to hi.
            el(
                2,
                "width: 0px",
                vec![el(
                    3,
                    "float: left",
                    vec![el(4, "width: 0px; min-width: fit-content", vec![text(5, "aaa bbb")])],
                )],
            ),
            el(
                6,
                "width: 0px",
                vec![el(
                    7,
                    "float: left",
                    vec![el(8, "width: 200px; max-width: fit-content", vec![text(9, "aaa bbb")])],
                )],
            ),
            // Definite-height table cell transfers height through replaced child aspect ratio.
            tag(
                10,
                "table",
                "display: table; width: max-content; border-collapse: collapse",
                vec![tag(
                    11,
                    "tr",
                    "display: table-row",
                    vec![tag(
                        12,
                        "td",
                        "display: table-cell; height: 100px; padding: 0; border: 0",
                        vec![N::Img(13, "display: block; width: 100%; height: 100%", 40.0, 20.0)],
                    )],
                )],
            ),
            // Inline negative margin chunk with net width 0 still wraps if line already overflows.
            el(
                14,
                "width: 40px",
                vec![
                    el(15, "display: inline-block; width: 50px; height: 10px", vec![]),
                    span(16, "margin-left: -30px", vec![text(17, "aaaaa")]),
                ],
            ),
            // Outside list marker sits outside border-left and shifts past intruding left float.
            el(
                18,
                "width: 300px; margin-left: 50px",
                vec![N::ListItem(19, "display: list-item; border-left: 10px solid blue; padding-left: 50px", "\u{2022}", vec![])],
            ),
            el(
                20,
                "width: 300px",
                vec![
                    el(21, "float: left; width: 96px; height: 96px", vec![]),
                    N::ListItem(22, "display: list-item", "\u{25AA}", vec![]),
                ],
            ),
            // Empty list-item baseline propagates through collapse_through into inline-block.
            el(
                23,
                "width: 300px",
                vec![el(
                    24,
                    "display: inline-block; margin-left: 96px",
                    vec![N::ListItem(25, "display: list-item", "\u{25AA}", vec![])],
                )],
            ),
            // Replaced element with internal table display remains inline-level.
            el(
                26,
                "width: 200px",
                vec![
                    N::Img(27, "display: table-cell; width: 30px; height: 30px", 30.0, 30.0),
                    N::Img(28, "display: table-cell; width: 30px; height: 30px", 30.0, 30.0),
                    N::Img(33, "display: table-caption; width: 30px; height: 30px", 30.0, 30.0),
                ],
            ),
            // Negative-outer-width right float aligns its right margin edge to the containing block's right edge.
            el(
                29,
                "width: 200px",
                vec![el(30, "float: right; width: 0px; height: 10px; margin-left: -100px", vec![])],
            ),
            // Negative IMCB clamps to 0 before subtracting margins.
            el(
                31,
                "position: relative; width: 100px; height: 100px",
                vec![el(32, "position: absolute; left: 80px; right: 80px; margin: 10px; height: 20px", vec![])],
            ),
        ],
    ));
    let w_aaa = rect(&tree, 3).width;
    let w_max = rect(&tree, 7).width;
    assert!(w_aaa < 35.0, "min-width: fit-content shrinks to min-content in 0px cb: {w_aaa}");
    assert!((w_aaa - w_max).abs() < 0.01, "max-width: fit-content matches min-content in 0px cb: {w_max}");
    assert!((rect(&tree, 12).width - 200.0).abs() < 0.5, "definite-height table cell transfers 100px * 2:1 = 200px");
    assert_eq!(tree.find(LayoutNodeId(14)).unwrap().lines.len(), 2, "zero-net-width negative-margin chunk wraps off overflowing line");
    let m19 = tree.find(LayoutNodeId(19)).unwrap().marker().unwrap();
    assert!(m19.rect.right() <= rect(&tree, 19).x, "outside marker sits left of border-left");
    let m22 = tree.find(LayoutNodeId(22)).unwrap().marker().unwrap();
    assert!(m22.rect.x > rect(&tree, 22).x + 50.0, "outside marker shifts past intruding 96px left float: {:?}", m22.rect);
    assert_eq!(rect(&tree, 24).y, rect(&tree, 23).y, "empty list-item baseline aligns inline-block top with line top");
    assert_eq!(rect(&tree, 27).y, rect(&tree, 28).y, "replaced elements with display:table-cell sit inline side-by-side");
    assert_eq!(rect(&tree, 28).y, rect(&tree, 33).y, "replaced captions also stay inline");
    assert_eq!(rect(&tree, 28).right(), rect(&tree, 33).x);
    assert_eq!(rect(&tree, 30).x, rect(&tree, 29).right(), "negative-width right float right margin edge aligns to CB right");
    assert_eq!(rect(&tree, 32).width, 0.0, "negative IMCB clamps to 0 before margins");
}

#[test]
fn client_rect_projects_at_the_box_context_boundary() {
    let child = || el(4, "position:absolute;width:200px;height:200px;transform:rotateY(45deg)", vec![]);
    let width = |parent, kids| {
        let tree = layout(el(1, "width:200px", vec![el(2, parent, kids)]));
        tree.bounding_client_rect(LayoutNodeId(4)).unwrap().width
    };
    let preserve = "height:200px;transform-style:preserve-3d;transform:rotateY(-45deg)";
    assert!((width(preserve, vec![child()]) - 200.).abs() < 0.001);
    assert!((width(preserve, vec![el(3, "", vec![child()])]) - 100.).abs() < 0.001);
    assert!((width(preserve, vec![el(3, "display:contents", vec![child()])]) - 200.).abs() < 0.001);
    let grouped = "height:200px;transform-style:preserve-3d;transform:rotateY(-45deg);opacity:0.5";
    assert!((width(grouped, vec![child()]) - 100.).abs() < 0.001);
    let perspective = "height:200px;perspective:200px";
    assert!((width(perspective, vec![child()]) - 161.6244).abs() < 0.001);
    assert!((width(perspective, vec![el(3, "", vec![child()])]) - 141.4214).abs() < 0.001);
    let mut tree = layout(el(1, "width:200px", vec![
        el(2, "height:600px", vec![]),
        el(3, "height:200px;overflow:auto", vec![
            el(4, "position:sticky;top:50px;height:100px;transform:perspective(3px) translateZ(1px)", vec![]),
            el(5, "height:800px", vec![]),
        ]),
    ]));
    tree.set_scroll_offset(LayoutNodeId(3), makepad_web_types::Point::new(0., 200.));
    let top = |id| tree.bounding_client_rect(LayoutNodeId(id)).unwrap().y;
    assert_eq!(top(4) - top(3), 25.);
}
