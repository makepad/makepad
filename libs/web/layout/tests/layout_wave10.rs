#![forbid(unsafe_code)]
//! Wave 10 layout conformance tests: Box Alignment 3 (`safe`/`unsafe`,
//! `last baseline`, logical `start`/`end` vs `flex-start`/`flex-end`),
//! CSS Grid repeat line names, auto-repeat min/max bounds, Grid 2 §12.1
//! 2nd column pass, min-content `fr` sizing, HTML5 §15.5.4 `<fieldset>` +
//! rendered `<legend>` (including `display: contents`, flex/grid baselines,
//! table-internal normalization, independent FC under `line-clamp`),
//! legacy `-webkit-box` vertical orientation, `line-clamp` hidden-ancestor
//! opacity propagation & float-displaced ellipsis pullback, sticky scrollport
//! padding bounds, CSS Sizing 3 §5.2.1 compressible replaced `min-content`,
//! `flow-root list-item` BFC, rowless table caption baseline, inline `<body>`
//! / `display: none` root canvas background propagation, and CSS Text 3 §8.2
//! LCA `letter-spacing` boundary adjustment during line wrapping.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{
    compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree, TableSpan,
};
use makepad_web_types::{Color, FixedTextMeasurer, FormControlKind, Point, Rect, Size};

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
    Form(u32, &'static str, &'static str, FormControlKind, Size),
    Text(u32, &'static str),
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
            LayoutInputNode::Element {
                id: LayoutNodeId(*id),
                tag: (*t).into(),
                style,
                children,
                table_span: TableSpan::ONE,
                intrinsic_size: None,
                natural: None,
                image: None,
                video: None,
                svg: None,
                canvas: None,
                form: None,
                marker: None,
            }
        }
        N::Form(id, t, css, kind, intrinsic) => {
            let style = engine.compute_style(El(t), parent, &parse_inline_style(css), vp);
            LayoutInputNode::Element {
                id: LayoutNodeId(*id),
                tag: (*t).into(),
                style,
                children: vec![],
                table_span: TableSpan::ONE,
                intrinsic_size: Some(*intrinsic),
                natural: None,
                image: None,
                video: None,
                svg: None,
                canvas: None,
                form: Some(kind.clone()),
                marker: None,
            }
        }
    }
}

fn layout(root: N) -> PaintableTree {
    let engine = StyleEngine::new();
    let input = build(&engine, &root, None);
    compute_layout(&input, VP, &mut FixedTextMeasurer)
}

fn bbox(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).expect("node missing from paint tree")
}

fn line_texts(tree: &PaintableTree, id: u32) -> Vec<Vec<String>> {
    tree.find(LayoutNodeId(id))
        .expect("node missing from paint tree")
        .lines
        .iter()
        .map(|l| {
            l.items
                .iter()
                .filter_map(|it| match it {
                    LineItem::Text(t) => Some(t.text.clone()),
                    _ => None,
                })
                .collect()
        })
        .collect()
}

fn assert_near(actual: f32, expected: f32, label: &str) {
    assert!(
        (actual - expected).abs() <= 1.0,
        "{label}: expected {expected}, got {actual}"
    );
}

#[test]
fn flex_safe_vs_unsafe_and_logical_start_end_alignment() {
    let tree = layout(el(
        0,
        "width: 400px;",
        vec![
            // Overflowing item with `safe center` clamps to start (x=0), not -25.
            el(
                1,
                "display: flex; width: 50px; justify-content: safe center;",
                vec![el(2, "flex: none; width: 100px; height: 20px;", vec![])],
            ),
            // Same overflowing item with `unsafe center` centers to -25.
            el(
                3,
                "display: flex; width: 50px; justify-content: unsafe center;",
                vec![el(4, "flex: none; width: 100px; height: 20px;", vec![])],
            ),
            // `row-reverse` + `justify-content: start` aligns to writing-mode start (left, x=0),
            // whereas `justify-content: flex-start` aligns to main-start (right, x=60).
            el(
                5,
                "display: flex; flex-direction: row-reverse; width: 100px; justify-content: start;",
                vec![el(6, "flex: none; width: 40px; height: 20px;", vec![])],
            ),
            el(
                7,
                "display: flex; flex-direction: row-reverse; width: 100px; justify-content: flex-start;",
                vec![el(8, "flex: none; width: 40px; height: 20px;", vec![])],
            ),
        ],
    ));
    assert_near(bbox(&tree, 2).x, 0.0, "safe center clamps overflow to start");
    assert_near(bbox(&tree, 4).x, -25.0, "unsafe center overflows symmetrically");
    assert_near(bbox(&tree, 6).x, 0.0, "row-reverse logical start is left");
    assert_near(bbox(&tree, 8).x, 60.0, "row-reverse flex-start is right");
}

#[test]
fn flex_last_baseline_and_legacy_webkit_box_vertical() {
    let tree = layout(el(
        0,
        "width: 400px;",
        vec![
            // Two items aligned by `last baseline`: item 2 (1 line) shifts down to match
            // item 1's second line baseline.
            el(
                1,
                "display: flex; align-items: last baseline; width: 200px;",
                vec![
                    el(
                        2,
                        "width: 60px; font-size: 16px; line-height: 20px;",
                        vec![text(3, "first"), tag(4, "br", "", vec![]), text(5, "second")],
                    ),
                    el(
                        6,
                        "width: 60px; font-size: 16px; line-height: 20px;",
                        vec![text(7, "one")],
                    ),
                ],
            ),
            // Legacy `-webkit-box` with `-webkit-box-orient: vertical` stacks children vertically
            // even without `-webkit-line-clamp`.
            el(
                10,
                "display: -webkit-box; -webkit-box-orient: vertical; width: 200px;",
                vec![
                    el(11, "width: 50px; height: 25px;", vec![]),
                    el(12, "width: 50px; height: 30px;", vec![]),
                ],
            ),
        ],
    ));
    let b2 = bbox(&tree, 2);
    let b6 = bbox(&tree, 6);
    assert_near(b6.y - b2.y, 20.0, "last-baseline aligns single-line item to second line");
    let b11 = bbox(&tree, 11);
    let b12 = bbox(&tree, 12);
    assert_near(b12.x, b11.x, "-webkit-box vertical stacks on same x");
    assert_near(b12.y - b11.y, 25.0, "-webkit-box vertical stacks children in y");
}

#[test]
fn grid_auto_repeat_bounds_named_lines_and_min_content_fr() {
    let tree = layout(el(
        0,
        "width: 500px;",
        vec![
            // Auto-width grid with `min-width: 150px` expands `repeat(auto-fill, 50px)` to 3 cols.
            el(
                1,
                "display: inline-grid; min-width: 150px; grid-template-columns: repeat(auto-fill, 50px);",
                vec![el(2, "height: 20px;", vec![])],
            ),
            // Named lines inside `repeat(2, [a] 50px [b])`: `a 2 / b 2` selects col 2 (x=50, w=50).
            el(
                3,
                "display: grid; width: 200px; grid-template-columns: repeat(2, [a] 50px [b]);",
                vec![el(4, "grid-column: a 2 / b 2; height: 20px;", vec![])],
            ),
            // Grid 1 §11.7: under `width: min-content`, `1fr 2fr` tracks stay at their base
            // sizes (40 + 10 = 50px), whereas under `width: max-content` the flex factor
            // scales them proportionally (max(40/1, 10/2) = 40 -> 40 + 80 = 120px).
            el(
                5,
                "display: grid; width: min-content; grid-template-columns: 1fr 2fr;",
                vec![
                    el(6, "width: 40px; height: 10px;", vec![]),
                    el(7, "width: 10px; height: 10px;", vec![]),
                ],
            ),
            el(
                15,
                "display: grid; width: max-content; grid-template-columns: 1fr 2fr;",
                vec![
                    el(16, "width: 40px; height: 10px;", vec![]),
                    el(17, "width: 10px; height: 10px;", vec![]),
                ],
            ),
            // Grid 2 §12.1 2nd column pass: an item with `aspect-ratio: 2 / 1` inside an auto
            // column and a 40px row resolves its column width to 80px.
            el(
                8,
                "display: inline-grid; grid-template-rows: 40px;",
                vec![el(9, "height: 100%; aspect-ratio: 2 / 1;", vec![])],
            ),
        ],
    ));
    let (cols1, _) = tree.find(LayoutNodeId(1)).unwrap().grid_tracks.as_ref().unwrap();
    assert_eq!(cols1.len(), 3, "min-width drives auto-fill repeat count");
    let b4 = bbox(&tree, 4);
    assert_near(b4.x, 50.0, "repeat named line `a 2` x");
    assert_near(b4.width, 50.0, "repeat named line `a 2 / b 2` width");
    assert_near(bbox(&tree, 5).width, 50.0, "min-content fr uses track base sizes");
    assert_near(bbox(&tree, 15).width, 120.0, "max-content fr applies flex factor");
    assert_near(bbox(&tree, 9).width, 80.0, "Grid §12.1 2nd pass aspect-ratio item width");
}

#[test]
fn fieldset_rendered_legend_display_contents_and_table_normalization() {
    let tree = layout(el(
        0,
        "width: 400px;",
        vec![
            // `<legend>` inside `display: contents` is still promoted as the rendered legend
            // sitting across the top border of `<fieldset>`.
            tag(
                1,
                "fieldset",
                "width: 200px; padding: 10px; border: 4px solid black; margin: 0;",
                vec![
                    el(
                        2,
                        "display: contents;",
                        vec![tag(3, "legend", "width: 80px; height: 20px; padding: 0;", vec![])],
                    ),
                    el(4, "height: 30px;", vec![]),
                ],
            ),
            // Table-internal display on `<fieldset>` normalizes to `display: block`.
            tag(
                10,
                "fieldset",
                "display: table-row; width: 120px; height: 40px; padding: 0; border: 0; margin: 0;",
                vec![],
            ),
        ],
    ));
    let fs = bbox(&tree, 1);
    let lg = bbox(&tree, 3);
    let body = bbox(&tree, 4);
    assert!(lg.y < body.y, "rendered legend from display:contents sits above fieldset content");
    assert_near(lg.y, fs.y, "rendered legend aligns with fieldset top");
    assert_near(bbox(&tree, 10).width, 120.0, "fieldset table-row normalized to block");
    assert_near(bbox(&tree, 10).height, 40.0, "fieldset table-row preserves height");
}

#[test]
fn fieldset_flex_baseline_and_line_clamp_independent_fc() {
    let tree = layout(el(
        0,
        "width: 400px;",
        vec![
            // Flex container baseline-aligning a `<fieldset>` skips the `<legend>` and aligns
            // against the fieldset's content box.
            el(
                1,
                "display: flex; align-items: baseline;",
                vec![
                    el(2, "font-size: 16px; line-height: 20px;", vec![text(3, "ref")]),
                    tag(
                        4,
                        "fieldset",
                        "display: flex; padding: 0; border: 0; margin: 0; min-height: 100px;",
                        vec![
                            tag(5, "legend", "height: 30px; padding: 0;", vec![]),
                            el(6, "font-size: 16px; line-height: 20px;", vec![text(7, "body")]),
                        ],
                    ),
                ],
            ),
            // Ancestor `line-clamp: 1` skips `<fieldset>` (independent FC) rather than clamping
            // lines inside it, while clamping sibling block text.
            el(
                10,
                "line-clamp: 1; width: 200px;",
                vec![
                    tag(
                        11,
                        "fieldset",
                        "padding: 0; border: 0; margin: 0;",
                        vec![
                            el(12, "font-size: 16px; line-height: 20px;", vec![text(13, "line1"), tag(14, "br", "", vec![]), text(15, "line2")]),
                        ],
                    ),
                    el(16, "font-size: 16px; line-height: 20px;", vec![text(17, "after1"), tag(18, "br", "", vec![]), text(19, "after2")]),
                ],
            ),
        ],
    ));
    let b2 = bbox(&tree, 2);
    let b6 = bbox(&tree, 6);
    assert_near(b2.y, b6.y, "flex baseline aligns sibling with fieldset content, skipping legend");
    assert_near(bbox(&tree, 4).height, 100.0, "fieldset min-height not double-applied to content box");
    // Inside `<fieldset>` both lines survive; sibling block after `<fieldset>` clamps to 1 line.
    assert_eq!(line_texts(&tree, 12).len(), 2, "ancestor line-clamp does not descend into fieldset");
    assert_eq!(line_texts(&tree, 16).len(), 1, "sibling block still clamps to 1 line");
}

#[test]
fn line_clamp_abspos_inherits_hidden_ancestor_opacity_and_float_ellipsis() {
    let tree = layout(el(
        0,
        "width: 200px;",
        vec![
            // Abspos child inside a clamped-out block ancestor (with CB outside the clamp)
            // remains visible and inherits the hidden ancestor's `opacity: 0.5`.
            el(
                1,
                "position: relative; width: 200px;",
                vec![el(
                    2,
                    "line-clamp: 1; width: 200px;",
                    vec![
                        el(3, "font-size: 16px; line-height: 20px;", vec![text(4, "visible line")]),
                        el(
                            5,
                            "opacity: 0.5; font-size: 16px; line-height: 20px;",
                            vec![
                                text(6, "clamped line"),
                                el(7, "position: absolute; top: 40px; left: 10px; width: 30px; height: 30px;", vec![]),
                            ],
                        ),
                    ],
                )],
            ),
            // Line 1 fits beside the float (`y=0..20`); line 2's long unbreakable word is
            // displaced below the float (`y=60`), then ellipsized down to just `…` which
            // pulls back up beside the float (`y=20..40`) so container height is 40px.
            el(
                10,
                "line-clamp: 2; width: 100px; font-size: 16px; line-height: 20px;",
                vec![
                    el(11, "float: left; width: 60px; height: 60px;", vec![]),
                    text(12, "aa"),
                    tag(13, "br", "", vec![]),
                    text(14, "WWWWWWWWWWWWWW"),
                    tag(15, "br", "", vec![]),
                    text(16, "after"),
                ],
            ),
        ],
    ));
    let abs = tree.find(LayoutNodeId(7)).expect("abspos inside clamped block stays visible");
    assert_near(abs.style.box_style.opacity, 0.5, "abspos inherits hidden ancestor opacity");
    assert_near(bbox(&tree, 10).height, 40.0, "displaced ellipsis pulls beside float at 2-line height");
}

#[test]
fn sticky_scrollport_padding_and_compressible_replaced_min_content() {
    let mut tree = layout(el(
        0,
        "width: 400px;",
        vec![
            // Sticky box inside a padded scroll container (`padding-top: 20px; height: 100px;`)
            // scrolled by 50px: scrollport content-box top is `20 + 50 = 70px`, so `top: 10px`
            // pins at `80px` (natural y=20 -> delta = +60px).
            el(
                1,
                "overflow: auto; width: 200px; height: 100px; padding-top: 20px; padding-bottom: 20px; box-sizing: border-box;",
                vec![
                    el(2, "position: sticky; top: 10px; height: 30px;", vec![]),
                    el(3, "height: 300px;", vec![]),
                ],
            ),
            // CSS Sizing 3 §5.2.1: `<input type="range" style="width: 100%">` compresses to 0
            // content min-content width inside a `width: min-content` container.
            el(
                10,
                "width: min-content;",
                vec![N::Form(
                    11,
                    "input",
                    "width: 100%; border: 2px solid black; padding: 3px;",
                    FormControlKind::Range { value: 0.5, active: false, focused: false },
                    Size::new(129.0, 16.0),
                )],
            ),
        ],
    ));
    let scroller = tree.index_of(LayoutNodeId(1)).expect("scroller node present");
    let sticky = tree.index_of(LayoutNodeId(2)).expect("sticky node present");
    tree.nodes[scroller].scroll_offset = Point::new(0.0, 50.0);
    let off = tree.sticky_offset(sticky);
    assert_near(off.y, 60.0, "sticky pins at top: 10px inside padded scrollport");
    assert_near(bbox(&tree, 10).width, 10.0, "compressible range input min-content is border+padding only");
}

#[test]
fn display_flow_root_list_item_rowless_table_caption_and_canvas_bg() {
    // 1. `flow-root list-item` establishes a BFC next to a float; rowless table exports caption baseline.
    let tree = layout(el(
        0,
        "width: 300px;",
        vec![
            el(1, "float: left; width: 80px; height: 40px;", vec![]),
            el(2, "display: flow-root list-item; height: 20px;", vec![]),
            el(
                3,
                "display: flex; align-items: baseline; clear: both;",
                vec![
                    el(4, "font-size: 16px; line-height: 20px;", vec![text(5, "ref")]),
                    tag(
                        6,
                        "table",
                        "margin: 0; padding: 0; border: 0;",
                        vec![tag(
                            7,
                            "caption",
                            "padding-top: 15px; font-size: 16px; line-height: 20px;",
                            vec![text(8, "cap")],
                        )],
                    ),
                ],
            ),
        ],
    ));
    assert_near(bbox(&tree, 2).x, 80.0, "flow-root list-item BFC avoids float");
    assert_near(bbox(&tree, 4).y - bbox(&tree, 6).y, 15.0, "rowless table exports caption baseline");

    // 2. Inline `<body>` propagates its background to the canvas.
    let tree_inline_body = layout(tag(
        10,
        "html",
        "",
        vec![tag(11, "body", "display: inline; background-color: rgb(0, 128, 0);", vec![text(12, "hi")])],
    ));
    assert_eq!(
        tree_inline_body.canvas_background,
        Color::rgba(0, 128, 0, 255),
        "display: inline body propagates canvas background"
    );

    // 3. `display: none` root `<html>` still propagates its `background-color` to the canvas.
    let tree_none_root = layout(tag(
        20,
        "html",
        "display: none; background-color: rgb(0, 0, 255);",
        vec![],
    ));
    assert_eq!(
        tree_none_root.canvas_background,
        Color::rgba(0, 0, 255, 255),
        "display: none root propagates canvas background"
    );
}

#[test]
fn letter_spacing_lca_boundary_adjustment_prevents_spurious_wrap() {
    // FixedTextMeasurer: 1 char at 10px = 6px advance; letter-spacing: 10px -> each char = 16px.
    // Two spans (`AAA` and `BBB`) inside a `<p>` with `letter-spacing: 0`:
    //   A (6) + 10 + A (6) + 10 + A (6) + [LCA=0] + B (6) + 10 + B (6) + 10 + B (6) = 76px.
    // Without LCA boundary adjustment during line wrapping, `AAA` would count as 48px instead
    // of 38px and the final `B` would wrap onto a second line under `word-break: break-all`.
    let tree = layout(el(
        0,
        "width: 200px;",
        vec![tag(
            1,
            "p",
            "width: 76px; font-size: 10px; word-break: break-all; margin: 0;",
            vec![
                span(2, "letter-spacing: 10px;", vec![text(3, "AAA")]),
                span(4, "letter-spacing: 10px;", vec![text(5, "BBB")]),
            ],
        )],
    ));
    let lines = line_texts(&tree, 1);
    assert_eq!(
        lines.len(),
        1,
        "LCA letter-spacing boundary adjustment keeps AAABBB on 1 line, got: {lines:?}"
    );
}
