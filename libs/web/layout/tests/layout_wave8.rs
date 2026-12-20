#![forbid(unsafe_code)]
//! Wave 8 layout conformance tests: soft-hyphen closing spans, trailing space before
//! inline floats, LCA letter-spacing across inline boundaries, Greek case transforms,
//! UAX #29 GB4 zero-width formatters & non-joining BOM, `line-clamp` float block-end
//! clipping & `auto` `min-height`, deferred `break_after` across `SegKind::Close`,
//! fallback `<svg>`/`<video>` aspect-ratio absence, sticky block-in-inline splitting &
//! anonymous wrapper skipping, flex wrap `max >= min` & `column wrap-reverse` baseline,
//! `<col>`/`<colgroup>` `min-width`/`max-width`, grid non-row-0 first baseline,
//! replaced `min-width: max-content` with `%` width, `<br clear>`, and cross-inline
//! hyphen line breaking.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{
    compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree, TableSpan,
};
use makepad_web_types::{FixedTextMeasurer, ImageHandle, Point, Rect, Size};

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
    FallbackReplaced(u32, &'static str, &'static str, f32, f32),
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
        N::FallbackReplaced(id, t, css, w, h) => LayoutInputNode::Element {
            id: LayoutNodeId(*id),
            tag: (*t).into(),
            style: engine.compute_style(El(t), parent, &parse_inline_style(css), vp).into(),
            children: Vec::new(),
            table_span: TableSpan::ONE,
            replaced: makepad_web_layout::ReplacedInput {
                intrinsic_size: Some(Size::new(*w, *h)),
                ..Default::default()
            },
            marker: None,
        },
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
fn soft_hyphen_closes_inner_span_on_first_line() {
    // FixedTextMeasurer: 10px font -> 6px/char. "abc" (18px) + "def" (18px) = 36px.
    // Container width 30px forces break at soft hyphen; "abc-" (24px) fits on line 1,
    // and the zero-width closing span must stay on line 1 rather than leaking onto line 2.
    let tree = layout(el(
        1,
        "width: 30px; font-size: 10px; line-height: 10px",
        vec![
            span(2, "background-color: green", vec![text(3, "abc\u{00AD}")]),
            text(4, "def"),
        ],
    ));
    let lines = &tree.find(LayoutNodeId(1)).unwrap().lines;
    assert_eq!(lines.len(), 2, "must break into 2 lines at soft hyphen");
    let span_idx = tree.index_of(LayoutNodeId(2)).unwrap();
    let on_line1 = lines[0]
        .items
        .iter()
        .any(|it| matches!(it, LineItem::InlineBox { node, .. } if *node == span_idx));
    let on_line2 = lines[1]
        .items
        .iter()
        .any(|it| matches!(it, LineItem::InlineBox { node, .. } if *node == span_idx));
    assert!(on_line1, "closing span must appear on line 1");
    assert!(!on_line2, "closing span must not leak an empty box onto line 2");
}

#[test]
fn inline_float_ignores_trailing_collapsible_space() {
    // "aa " has 2 chars (12px) + 1 trailing collapsible space (6px).
    // Container is 50px wide; float is 38px wide -> 12 + 38 = 50 fits on line 1.
    let tree = layout(el(
        1,
        "width: 50px; font-size: 10px; line-height: 10px",
        vec![
            text(2, "aa "),
            el(3, "float: right; width: 38px; height: 20px", vec![]),
        ],
    ));
    let fl = rect(&tree, 3);
    assert!(fl.y.abs() < 0.5, "float should stay on y=0, got y={}", fl.y);
}

#[test]
fn letter_spacing_across_nested_inline_boundaries() {
    // Outer letter-spacing: 10px, inner span has letter-spacing: 0px.
    // Space between closing span's 'a' and outer 'b' uses outer (LCA) letter-spacing,
    // applied after the inner span rather than inflating the inner span's box width.
    let tree = layout(el(
        1,
        "width: 400px; font-size: 10px; letter-spacing: 10px",
        vec![
            span(2, "letter-spacing: 0px", vec![text(3, "a")]),
            text(4, "b"),
        ],
    ));
    let inner_w = rect(&tree, 2).width;
    assert!((inner_w - 6.0).abs() < 0.5, "inner span should only wrap 'a' (6px), got {inner_w}");
    let line = &tree.find(LayoutNodeId(1)).unwrap().lines[0];
    let mut xs = Vec::new();
    for item in &line.items {
        if let LineItem::Text(t) = item {
            xs.push((t.text.as_str(), t.rect.x));
        }
    }
    assert_eq!(xs.len(), 2);
    assert!((xs[1].1 - 16.0).abs() < 0.5, "'b' must start at 6 + 10 = 16px, got {}", xs[1].1);
}

#[test]
fn greek_titlecase_and_dialytika_uppercase() {
    let tree = layout(el(
        1,
        "width: 400px; font-size: 10px",
        vec![
            el(2, "text-transform: capitalize", vec![text(3, "\u{1F88}\u{03B1} \u{1FBC}\u{03B1}")]),
            el(4, "text-transform: uppercase", vec![text(5, "\u{0390} \u{03B0}")]),
        ],
    ));
    assert_eq!(line_texts(&tree, 2), vec!["\u{1F88}\u{03B1} \u{1FBC}\u{03B1}"]);
    assert_eq!(line_texts(&tree, 4), vec!["\u{03AA}\u{0301} \u{03AB}\u{0301}"]);
}

#[test]
fn zero_width_format_gb4_and_bom_non_joining() {
    // U+FEFF + U+200C between 'a' and 'b' in Latin must not add extra letter-spacing clusters.
    let tree = layout(el(
        1,
        "width: 400px; font-size: 10px; letter-spacing: 10px",
        vec![
            el(2, "display: inline-block", vec![text(3, "a\u{FEFF}\u{200C}b")]),
            el(4, "display: inline-block", vec![text(5, "ab")]),
        ],
    ));
    let w_fmt = rect(&tree, 2).width;
    let w_ref = rect(&tree, 4).width;
    assert!((w_fmt - w_ref).abs() < 0.5, "zero-width formatters must not add width: {w_fmt} vs {w_ref}");
}

#[test]
fn line_clamp_clips_floats_and_preserves_auto_min_height() {
    // Standard line-clamp: 2 clips a 50px float at the 2-line (20px) block-end.
    let tree = layout(el(
        1,
        "width: 200px; font-size: 10px; line-height: 10px; line-clamp: 2",
        vec![
            el(2, "float: left; width: 30px; height: 50px", vec![]),
            el(3, "", vec![text(4, "Line 1")]),
            el(5, "", vec![text(6, "Line 2")]),
            el(7, "", vec![text(8, "Line 3")]),
        ],
    ));
    assert!((rect(&tree, 1).height - 20.0).abs() < 0.5);
    assert!((rect(&tree, 2).height - 20.0).abs() < 0.5, "float must be clipped at clamp block-end");

    // line-clamp: auto with max-height: 45px preserves child's min-height: 30px even when only 1 line fits.
    let tree2 = layout(el(
        10,
        "width: 200px; font-size: 10px; line-height: 10px; max-height: 45px; line-clamp: auto",
        vec![
            el(
                11,
                "min-height: 30px",
                vec![
                    el(12, "", vec![text(13, "L1")]),
                    el(14, "", vec![text(15, "L2")]),
                    el(16, "", vec![text(17, "L3")]),
                    el(18, "", vec![text(19, "L4")]),
                    el(20, "", vec![text(21, "L5")]),
                ],
            ),
        ],
    ));
    assert!(rect(&tree2, 11).height >= 30.0 - 0.5, "min-height must be honored on partially clamped child");
}

#[test]
fn deferred_break_after_keeps_closing_span_edges_in_intrinsic_size() {
    // "aa" (12px) inside span with padding-right: 20px, followed by space + "bb" (12px).
    // min-content must keep the 20px closing padding attached to "aa" => 32px.
    let tree = layout(el(
        1,
        "display: inline-block; width: min-content; font-size: 10px",
        vec![
            span(2, "padding-right: 20px", vec![text(3, "aa")]),
            text(4, " bb"),
        ],
    ));
    let w = rect(&tree, 1).width;
    assert!((w - 32.0).abs() < 0.5, "expected min-content 32px (12 + 20), got {w}");
}

#[test]
fn fallback_svg_and_video_have_no_natural_aspect_ratio() {
    let tree = layout(el(
        1,
        "width: 500px",
        vec![
            N::FallbackReplaced(2, "svg", "height: 100px", 300.0, 150.0),
            N::FallbackReplaced(3, "video", "height: 100px", 300.0, 150.0),
        ],
    ));
    assert!((rect(&tree, 2).width - 300.0).abs() < 0.5, "fallback <svg> should stay 300px wide, got {}", rect(&tree, 2).width);
    assert!((rect(&tree, 3).width - 300.0).abs() < 0.5, "fallback <video> should stay 300px wide, got {}", rect(&tree, 3).width);
}

#[test]
fn sticky_block_in_sticky_inline_clamps_to_containing_block() {
    // Sticky inline split around a block child; scrolling down 100px must shift the
    // sticky block via PaintableTree::sticky_offset skipping anonymous ib-wrappers.
    let mut tree = layout(el(
        100,
        "width: 200px",
        vec![el(
            1,
            "width: 200px; height: 100px; overflow: scroll",
            vec![el(
                2,
                "height: 400px",
                vec![span(
                    3,
                    "position: sticky; top: 10px",
                    vec![el(4, "height: 40px", vec![])],
                )],
            )],
        )],
    ));
    let scroll_idx = tree.index_of(LayoutNodeId(1)).unwrap();
    tree.nodes[scroll_idx].scroll_offset = Point::new(0.0, 100.0);
    let idx = tree.index_of(LayoutNodeId(3)).expect("sticky inline wrapper id present");
    let dy = tree.sticky_offset(idx).y;
    assert!((dy - 110.0).abs() < 0.5, "expected sticky offset 110px (scroll 100 + top 10), got {dy}");
}

#[test]
fn flex_wrap_intrinsic_max_at_least_min_and_col_wrap_reverse_baseline() {
    // Row wrap with wide single item vs flex-grow=0 basis: max-content must be >= min-content.
    let tree = layout(el(
        1,
        "display: inline-flex; flex-wrap: wrap; width: max-content",
        vec![el(2, "flex: 0 0 20px; min-width: 80px; height: 20px", vec![])],
    ));
    assert!((rect(&tree, 1).width - 80.0).abs() < 0.5, "flex wrap max-content must be >= min-content 80px, got {}", rect(&tree, 1).width);

    // Column wrap-reverse flex container: cross_flip puts the second line ("b", taller) first.
    let tree2 = layout(el(
        10,
        "width: 400px; font-size: 10px; line-height: 10px",
        vec![
            text(11, "x"),
            el(
                12,
                "display: inline-flex; flex-direction: column; flex-wrap: wrap-reverse; height: 30px; width: 100px",
                vec![
                    el(13, "height: 20px; width: 40px", vec![text(14, "a")]),
                    el(15, "height: 20px; width: 40px; padding-top: 10px", vec![text(16, "b")]),
                ],
            ),
        ],
    ));
    // Line 2 ("b", with padding-top: 10px -> baseline at 18px) is visually first under wrap-reverse,
    // so sibling text "x" (ascent 8px) must be pushed down by 10px to align baselines.
    let line = &tree2.find(LayoutNodeId(10)).unwrap().lines[0];
    let x_y = line.items.iter().find_map(|it| match it {
        LineItem::Text(t) => Some(t.rect.y),
        _ => None,
    }).unwrap();
    assert!((x_y - 10.0).abs() < 0.5, "column wrap-reverse first baseline should push 'x' down to y=10, got {x_y}");
}

#[test]
fn table_col_and_colgroup_min_max_width() {
    let tree = layout(tag(
        1,
        "table",
        "border-collapse: separate; border-spacing: 0px",
        vec![
            tag(
                2,
                "colgroup",
                "max-width: 40px",
                vec![tag(3, "col", "width: 100px", vec![])],
            ),
            tag(
                4,
                "tr",
                "",
                vec![tag(5, "td", "padding: 0px", vec![el(6, "width: 20px; height: 10px", vec![])])],
            ),
        ],
    ));
    let td_w = rect(&tree, 5).width;
    assert!((td_w - 40.0).abs() < 0.5, "colgroup max-width 40px must cap col width 100px to 40px, got {td_w}");

    let tree2 = layout(tag(
        10,
        "table",
        "border-collapse: separate; border-spacing: 0px",
        vec![
            tag(11, "col", "min-width: 70px", vec![]),
            tag(
                12,
                "tr",
                "",
                vec![tag(13, "td", "padding: 0px", vec![el(14, "width: 20px; height: 10px", vec![])])],
            ),
        ],
    ));
    let td2_w = rect(&tree2, 13).width;
    assert!((td2_w - 70.0).abs() < 0.5, "col min-width 70px must expand cell to 70px, got {td2_w}");
}

#[test]
fn grid_first_baseline_uses_first_occupied_row() {
    // Inline-grid with empty row 1 (30px) and baseline-aligned item in row 2 (at y=30).
    // Sibling text "x" must align with row 2's baseline (pushed down ~30px), not row 1 (0px).
    let tree = layout(el(
        10,
        "width: 400px; font-size: 10px; line-height: 10px",
        vec![
            text(11, "x"),
            el(
                1,
                "display: inline-grid; grid-template-rows: 30px 40px; grid-template-columns: 100px",
                vec![el(2, "grid-row: 2; align-self: baseline", vec![text(3, "hi")])],
            ),
        ],
    ));
    let line = &tree.find(LayoutNodeId(10)).unwrap().lines[0];
    let x_y = line.items.iter().find_map(|it| match it {
        LineItem::Text(t) => Some(t.rect.y),
        _ => None,
    }).unwrap();
    assert!((x_y - 30.0).abs() < 1.0, "sibling 'x' must align with grid row 2 baseline (~30px), got {x_y}");
}

#[test]
fn replaced_percent_width_with_min_width_max_content() {
    let tree = layout(el(
        1,
        "display: inline-block; width: min-content",
        vec![N::Img(2, "width: 50%; min-width: max-content", 100.0, 50.0)],
    ));
    let w = rect(&tree, 1).width;
    assert!((w - 100.0).abs() < 0.5, "min-width: max-content on %-width img must keep min-content 100px, got {w}");
}

#[test]
fn br_clear_advances_past_floats() {
    let tree = layout(el(
        1,
        "width: 200px; font-size: 10px; line-height: 10px",
        vec![
            el(2, "float: left; width: 50px; height: 50px", vec![]),
            tag(3, "br", "clear: both", vec![]),
            el(4, "float: left; width: 50px; height: 50px", vec![]),
        ],
    ));
    let fl2 = rect(&tree, 4);
    assert!((fl2.y - 50.0).abs() < 0.5, "float after <br style='clear:both'> must start at y=50, got {}", fl2.y);
}

#[test]
fn cross_inline_hyphen_break_for_min_content() {
    // "supercali-" (10 chars = 60px) inside <u> + "frag-" (5 chars = 30px) outside -> min-content = 60px (not 90px).
    let tree = layout(el(
        1,
        "display: inline-block; width: min-content; font-size: 10px",
        vec![
            tag(2, "u", "", vec![text(3, "supercali-")]),
            text(4, "frag-"),
        ],
    ));
    let w = rect(&tree, 1).width;
    assert!((w - 60.0).abs() < 0.5, "expected break after '-' across </u> (60px), got {w}");

    // "li-" (18px) + <u>"docious"</u> (42px) -> min-content = 42px (not 60px).
    let tree2 = layout(el(
        10,
        "display: inline-block; width: min-content; font-size: 10px",
        vec![
            text(11, "li-"),
            tag(12, "u", "", vec![text(13, "docious")]),
        ],
    ));
    let w2 = rect(&tree2, 10).width;
    assert!((w2 - 42.0).abs() < 0.5, "expected break after '-' across <u> (42px), got {w2}");
}
