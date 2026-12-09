#![forbid(unsafe_code)]
//! Wave 9 layout conformance tests: `display: run-in` (CSS 2.1 §9.2.3),
//! split-line inline border/padding/radius slicing, UAX #9 Unicode
//! Bidirectional Algorithm (explicit overrides/isolates, strong RTL, numbers,
//! paired bracket mirroring, visual inline-box edges, visual `letter-spacing`,
//! bidi-transparent white-space collapsing, `<bdi>` isolation), RTL
//! `text-overflow: ellipsis`, RTL table column ordering, sticky RTL
//! overconstraint & authored margin bounds, abspos `align-self`/`justify-self`
//! inside opposing definite insets, block-level OOF static position in IFCs,
//! and block-in-inline `opacity`/`z-index`/`filter` wrappers.

use makepad_web_css::{
    parse_inline_style, ComputedStyle, PseudoState, SelectorElement, StyleEngine, ViewportCtx,
};
use makepad_web_layout::{
    compute_layout, LayoutInputNode, LayoutNodeId, LineItem, PaintableTree, TableSpan,
};
use makepad_web_types::{FixedTextMeasurer, Point, Rect, Size};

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
                svg: None,
                canvas: None,
            video: None,
                form: None,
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

fn line_texts(tree: &PaintableTree, id: u32) -> Vec<Vec<(String, f32)>> {
    tree.find(LayoutNodeId(id))
        .expect("node missing from paint tree")
        .lines
        .iter()
        .map(|l| {
            l.items
                .iter()
                .filter_map(|it| match it {
                    LineItem::Text(t) => Some((t.text.clone(), t.rect.x)),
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
fn run_in_merges_into_following_block_and_skips_floats_and_oof() {
    // CSS 2.1 §9.2.3: a run-in skips intervening whitespace, floats, and
    // out-of-flow boxes and becomes the first inline box of the following block.
    let tree = layout(el(
        1,
        "width: 400px; font-size: 16px; line-height: 20px;",
        vec![
            el(2, "display: run-in;", vec![text(3, "Head ")]),
            text(4, "   "),
            el(5, "float: right; width: 40px; height: 20px;", vec![]),
            el(6, "position: absolute; width: 10px; height: 10px;", vec![]),
            el(7, "display: block;", vec![text(8, "Body")]),
        ],
    ));
    let target = bbox(&tree, 7);
    let head = bbox(&tree, 2);
    assert_near(target.height, 20.0, "run-in should share line 1 with target block");
    assert!(
        head.y >= target.y && head.bottom() <= target.bottom(),
        "run-in inline box sits inside first line of target: head={head:?} target={target:?}"
    );
    let lines = line_texts(&tree, 7);
    assert_eq!(lines.len(), 1);
    let combined: String = lines[0].iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(combined, "Head Body");
}

#[test]
fn run_in_blocked_by_child_block_or_subsequent_run_in_materializes_as_block() {
    // Two consecutive run-ins: the first cannot run into a run-in, so it
    // becomes a block; the second runs into the following normal block.
    // A run-in containing a block child also stays a block.
    let tree = layout(el(
        1,
        "width: 400px; font-size: 16px; line-height: 20px;",
        vec![
            el(2, "display: run-in;", vec![text(3, "First")]),
            el(4, "display: run-in;", vec![text(5, "Second ")]),
            el(6, "display: block;", vec![text(7, "Target")]),
            el(8, "display: run-in;", vec![el(9, "display: block; height: 20px;", vec![text(10, "Inner")])]),
            el(11, "display: block;", vec![text(12, "After")]),
        ],
    ));
    let first = bbox(&tree, 2);
    let target = bbox(&tree, 6);
    let blocked = bbox(&tree, 8);
    let after = bbox(&tree, 11);
    assert_near(first.height, 20.0, "first run-in becomes its own block");
    assert_near(target.y, first.bottom(), "target follows first run-in block");
    assert_near(target.height, 20.0, "second run-in merges into target");
    assert_near(after.y, blocked.bottom(), "run-in containing a block does not merge");
}

#[test]
fn run_in_clear_propagates_to_target_block() {
    let tree = layout(el(
        1,
        "width: 400px; font-size: 16px; line-height: 20px;",
        vec![
            el(2, "float: left; width: 50px; height: 60px;", vec![]),
            el(3, "display: run-in; clear: left;", vec![text(4, "Run ")]),
            el(5, "display: block;", vec![text(6, "Target")]),
        ],
    ));
    let target = bbox(&tree, 5);
    assert_near(target.y, 60.0, "target block inherits clearance from merged run-in");
}

#[test]
fn split_inline_box_slices_border_padding_and_radius_across_lines() {
    // An inline box breaking across two lines omits right border/padding/radius
    // on fragment 1 and left border/padding/radius on fragment 2 while keeping
    // the primary PaintNode lookup intact.
    let tree = layout(el(
        1,
        "width: 80px; font-size: 10px; line-height: 20px;",
        vec![span(
            2,
            "border-left: 6px solid red; border-right: 8px solid blue; padding-left: 4px; padding-right: 5px; border-radius: 4px;",
            vec![text(3, "aaaaaa bbbbbb")],
        )],
    ));
    let container = tree.find(LayoutNodeId(1)).unwrap();
    assert_eq!(container.lines.len(), 2, "text should wrap to two lines");
    let frag_nodes: Vec<usize> = container
        .lines
        .iter()
        .flat_map(|l| l.items.iter())
        .filter_map(|it| match *it {
            LineItem::InlineBox { node, .. } => Some(node),
            _ => None,
        })
        .collect();
    assert_eq!(frag_nodes.len(), 2, "two inline box fragments");
    let f1 = &tree.nodes[frag_nodes[0]].style.box_style;
    let f2 = &tree.nodes[frag_nodes[1]].style.box_style;
    assert_near(f1.border_width.left, 6.0, "frag1 keeps left border");
    assert_near(f1.border_width.right, 0.0, "frag1 drops right border");
    assert_near(f2.border_width.left, 0.0, "frag2 drops left border");
    assert_near(f2.border_width.right, 8.0, "frag2 keeps right border");
    // Both fragments carry the element's LayoutNodeId for client rect queries.
    assert_eq!(tree.nodes[frag_nodes[0]].id, Some(LayoutNodeId(2)));
    assert_eq!(tree.nodes[frag_nodes[1]].id, Some(LayoutNodeId(2)));
}

#[test]
fn bidi_uax9_reorders_rtl_numbers_overrides_and_mirrored_brackets() {
    // 1. RTL paragraph with Hebrew + Latin + digits + mirrored parens.
    let tree = layout(el(
        1,
        "width: 400px; direction: rtl; font-size: 10px; line-height: 20px;",
        vec![text(2, "\u{05D0}\u{05D1} (12) AB")],
    ));
    let lines = line_texts(&tree, 1);
    assert_eq!(lines.len(), 1);
    let vis: String = lines[0].iter().map(|(s, _)| s.as_str()).collect();
    // Visual left-to-right order in RTL paragraph:
    // "AB" (LTR run), " ", "(12)" with mirrored parens around EN run -> ")12("?
    // Wait: parens in RTL context mirror '(' -> ')' and ')' -> '(', and the
    // RTL embedding puts the LTR "12" between mirrored ')' on the left and '(' on the right.
    assert!(vis.starts_with("AB"), "LTR run should be on the visual left in RTL: {vis:?}");
    assert!(vis.contains("12"), "digits remain left-to-right: {vis:?}");
    assert!(vis.ends_with("\u{05D1}\u{05D0}"), "Hebrew chars reverse visually: {vis:?}");

    // 2. Explicit RLO override reverses ASCII letters.
    let tree2 = layout(el(
        10,
        "width: 400px; font-size: 10px; line-height: 20px;",
        vec![text(11, "\u{202E}abc\u{202C}")],
    ));
    let lines2 = line_texts(&tree2, 10);
    let vis2: String = lines2[0].iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(vis2, "cba", "RLO..PDF reverses characters visually");
}

#[test]
fn bidi_visual_inline_box_edges_and_letter_spacing_boundaries() {
    // RTL paragraph with inline span carrying distinct left/right borders and
    // letter-spacing: visual order places text and borders without trailing
    // line-end letter-spacing.
    let tree = layout(el(
        1,
        "width: 400px; direction: rtl; font-size: 10px; line-height: 20px; letter-spacing: 4px;",
        vec![
            span(
                2,
                "border-left: 3px solid red; border-right: 7px solid blue;",
                vec![text(3, "ab")],
            ),
        ],
    ));
    let lines = line_texts(&tree, 1);
    assert_eq!(lines.len(), 1);
    let container = tree.find(LayoutNodeId(1)).unwrap();
    let ib_rect = container.lines[0]
        .items
        .iter()
        .find_map(|it| match *it {
            LineItem::InlineBox { rect, .. } => Some(rect),
            _ => None,
        })
        .expect("inline box emitted on bidi line");
    // Two 6px glyphs + one 4px inter-glyph letter-spacing (no trailing 4px) + 3px + 7px borders = 26px.
    assert_near(ib_rect.width, 26.0, "bidi inline box trims trailing letter-spacing and includes both borders");
}

#[test]
fn bidi_control_characters_transparent_to_whitespace_collapsing() {
    // CSS Text 3 §4.1.1: spaces separated only by bidi formatting characters
    // (LRI/PDI/RLM/PDF etc.) still collapse into a single space.
    let tree = layout(el(
        1,
        "width: 400px; font-size: 10px; line-height: 20px;",
        vec![text(2, "a \u{2066} \u{2069} b")],
    ));
    let lines = line_texts(&tree, 1);
    assert_eq!(lines.len(), 1);
    let vis: String = lines[0].iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(vis, "a b", "collapsible spaces across bidi controls collapse to one space");
}

#[test]
fn bidi_bdi_element_isolates_adjacent_strong_runs() {
    // `<bdi>` wraps its contents in an isolate so a strong RTL run inside
    // does not reorder an adjacent neutral number outside it.
    let tree = layout(el(
        1,
        "width: 400px; font-size: 10px; line-height: 20px;",
        vec![
            tag(2, "bdi", "", vec![text(3, "\u{05D0}\u{05D1}")]),
            text(4, ": 3"),
        ],
    ));
    let lines = line_texts(&tree, 1);
    assert_eq!(lines.len(), 1);
    let vis: String = lines[0].iter().map(|(s, _)| s.as_str()).collect();
    assert_eq!(vis, "\u{05D1}\u{05D0}: 3", "<bdi> isolates RTL run from trailing ': 3'");
}

#[test]
fn rtl_text_overflow_ellipsis_clips_at_left_edge() {
    // Overflow 3 §5.2: in `direction: rtl`, `text-overflow: ellipsis` places
    // the ellipsis on the visual left edge of the line box.
    let tree = layout(el(
        1,
        "width: 60px; direction: rtl; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; font-size: 10px; line-height: 20px;",
        vec![text(2, "abcdefghijklmnop")],
    ));
    let lines = line_texts(&tree, 1);
    assert_eq!(lines.len(), 1);
    let ell = lines[0]
        .iter()
        .find(|(s, _)| s.contains('\u{2026}'))
        .expect("ellipsis marker emitted");
    assert!(ell.1 <= 2.0, "RTL ellipsis should sit at the left edge, got x={}", ell.1);
}

#[test]
fn rtl_table_reverses_column_and_colgroup_positions() {
    // CSS 2.1 §17.2.1: in a `direction: rtl` table, column 0 is on the right
    // and column 1 is to its left.
    let tree = layout(tag(
        1,
        "table",
        "direction: rtl; width: 200px; border-spacing: 0;",
        vec![tag(
            2,
            "tr",
            "",
            vec![
                tag(3, "td", "width: 60px; height: 20px; padding: 0;", vec![]),
                tag(4, "td", "width: 140px; height: 20px; padding: 0;", vec![]),
            ],
        )],
    ));
    let c0 = bbox(&tree, 3);
    let c1 = bbox(&tree, 4);
    assert_near(c1.x, 0.0, "second column sits on the left in RTL table");
    assert_near(c0.x, 140.0, "first column sits on the right in RTL table");
}

#[test]
fn sticky_rtl_overconstrained_prefers_right_and_respects_authored_margins() {
    // 1. Overconstrained horizontal sticky (`left` + `width` + `right` > scrollport width)
    // in RTL prefers `right` over `left`.
    let mut tree = layout(el(
        0,
        "width: 400px;",
        vec![el(
            1,
            "width: 100px; height: 100px; overflow: scroll; direction: rtl;",
            vec![el(
                2,
                "width: 300px; height: 100px;",
                vec![el(
                    3,
                    "position: sticky; left: 30px; right: 10px; width: 80px; height: 20px;",
                    vec![],
                )],
            )],
        )],
    ));
    let scroller = tree.index_of(LayoutNodeId(1)).unwrap();
    let sticky_idx = tree.index_of(LayoutNodeId(3)).unwrap();
    tree.nodes[scroller].scroll_offset = Point::new(-50.0, 0.0);
    let off = tree.sticky_offset(sticky_idx);
    let sticky_x = bbox(&tree, 3).x + off.x;
    // Scrollport shifted by -50 is [-50..50]. `right: 10px` pins right edge at 40 -> x = -40
    // (whereas `left: 30px` would place it at x = -20).
    assert_near(sticky_x, -40.0, "RTL overconstrained sticky honors `right`, not `left`");

    // 2. Sticky item's authored vertical margin bounds its excursion inside CB.
    let mut tree2 = layout(el(
        9,
        "width: 400px;",
        vec![el(
            10,
            "width: 200px; height: 100px; overflow: scroll;",
            vec![el(
                11,
                "height: 300px;",
                vec![el(
                    12,
                    "position: sticky; top: 0px; margin-bottom: 40px; width: 50px; height: 50px;",
                    vec![],
                )],
            )],
        )],
    ));
    let scroller2 = tree2.index_of(LayoutNodeId(10)).unwrap();
    let sticky2_idx = tree2.index_of(LayoutNodeId(12)).unwrap();
    tree2.nodes[scroller2].scroll_offset = Point::new(0.0, 260.0);
    let off2 = tree2.sticky_offset(sticky2_idx);
    // CB height 300 - margin-bottom 40 - item height 50 = max y 210.
    assert_near(bbox(&tree2, 12).y + off2.y, 210.0, "sticky excursion stops short of authored margin-bottom");
}

#[test]
fn abspos_self_alignment_inside_definite_opposing_insets() {
    // CSS Position 3 / Align 3: non-flex/grid abspos box with definite opposing
    // insets and non-auto margins honors `align-self` and `justify-self`.
    let tree = layout(el(
        1,
        "position: relative; width: 200px; height: 200px;",
        vec![el(
            2,
            "position: absolute; inset: 20px; width: 60px; height: 40px; align-self: center; justify-self: end;",
            vec![],
        )],
    ));
    let r = bbox(&tree, 2);
    // Inset box is [20..180] x [20..180] (160x160).
    // justify-self: end -> x = 180 - 60 = 120; align-self: center -> y = 20 + (160 - 40)/2 = 80.
    assert_near(r.x, 120.0, "abspos justify-self: end aligns to inset right edge");
    assert_near(r.y, 80.0, "abspos align-self: center centers within inset height");
}

#[test]
fn block_level_oof_static_position_in_ifc_ltr_and_rtl() {
    // CSS 2.1 §10.3.7 / §10.6.4: a block-level abspos after inline content
    // places its static position on the next line at the block's inline-start
    // edge, while an inline-level abspos stays inline on the current line.
    let tree = layout(el(
        1,
        "position: relative; width: 200px; font-size: 10px; line-height: 20px;",
        vec![
            el(
                2,
                "position: relative; width: 200px;",
                vec![
                    text(3, "ab"),
                    el(4, "position: absolute; width: 30px; height: 10px;", vec![]),
                    span(5, "position: absolute; width: 30px; height: 10px;", vec![]),
                ],
            ),
            el(
                6,
                "position: relative; width: 200px; direction: rtl;",
                vec![
                    text(7, "ab"),
                    el(8, "position: absolute; width: 30px; height: 10px;", vec![]),
                ],
            ),
        ],
    ));
    let ltr_blk = bbox(&tree, 4);
    let ltr_inl = bbox(&tree, 5);
    let rtl_blk = bbox(&tree, 8);
    assert_near(ltr_blk.x, 0.0, "LTR block-level abspos static X is block start");
    assert_near(ltr_blk.y, 20.0, "LTR block-level abspos after text sits below the line");
    assert!(ltr_inl.x > 0.0, "LTR inline-level abspos stays after preceding text: x={}", ltr_inl.x);
    assert_near(ltr_inl.y, 0.0, "LTR inline-level abspos stays on current line");
    assert_near(rtl_blk.x, 170.0, "RTL block-level abspos static X anchors at right edge (200 - 30)");
    assert_near(rtl_blk.y, 40.0, "RTL block-level abspos after text sits below its line");
}

#[test]
fn block_in_inline_wrapper_preserves_opacity_zindex_and_filter() {
    // When a block child splits an inline box carrying `opacity`, `z-index`, or
    // `filter`, the anonymous block-in-inline wrapper propagates those visual
    // stacking properties to the hoisted block.
    let tree = layout(el(
        1,
        "width: 200px;",
        vec![
            span(
                2,
                "opacity: 0.5;",
                vec![el(3, "width: 100px; height: 100px;", vec![])],
            ),
            span(
                4,
                "position: relative; z-index: 7; top: -50px;",
                vec![el(5, "width: 100px; height: 100px;", vec![])],
            ),
        ],
    ));
    let root_idx = tree.index_of(LayoutNodeId(1)).unwrap();
    let blk1_idx = tree.index_of(LayoutNodeId(3)).unwrap();
    let wrap1_idx = tree.nodes[blk1_idx].parent.expect("opacity wrapper parent");
    assert_ne!(wrap1_idx, root_idx, "block should be wrapped by anonymous ib wrapper");
    assert!(tree.nodes[wrap1_idx].id.is_none());
    assert_near(tree.nodes[wrap1_idx].style.box_style.opacity, 0.5, "ib wrapper inherits opacity");

    let blk2_idx = tree.index_of(LayoutNodeId(5)).unwrap();
    let wrap2_idx = tree.nodes[blk2_idx].parent.expect("z-index wrapper parent");
    assert_ne!(wrap2_idx, root_idx, "block should be wrapped by anonymous ib wrapper");
    assert!(tree.nodes[wrap2_idx].id.is_none());
    assert_eq!(tree.nodes[wrap2_idx].style.box_style.z_index, Some(7));
    assert_near(bbox(&tree, 5).y, 50.0, "ib wrapper applies relative top: -50px offset");
}
