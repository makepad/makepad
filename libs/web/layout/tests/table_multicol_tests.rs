#![forbid(unsafe_code)]

use makepad_web_css::{parse_inline_style, PseudoState, SelectorElement, StyleEngine, ViewportCtx};
use makepad_web_layout::{compute_layout, LayoutInputNode, LayoutNodeId, PaintableTree};
use makepad_web_types::{BorderStyle, FixedTextMeasurer, Rect, Size};

#[derive(Clone, Copy)]
struct Tag;

impl SelectorElement for Tag {
    fn local_name(&self) -> &str { "div" }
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

/// `(id, parent id, declarations)`; id 1 is the root.
fn layout(boxes: &[(u32, u32, &str)]) -> PaintableTree {
    let engine = StyleEngine::new();
    let vp = ViewportCtx::default();
    fn node(engine: &StyleEngine, vp: ViewportCtx, boxes: &[(u32, u32, &str)], id: u32,
        parent: Option<&makepad_web_css::ComputedStyle>) -> LayoutInputNode {
        let css = boxes.iter().find(|b| b.0 == id).unwrap().2;
        let style = engine.compute_style(Tag, parent, &parse_inline_style(css), vp);
        let children = boxes.iter().filter(|b| b.1 == id)
            .map(|b| node(engine, vp, boxes, b.0, Some(&style))).collect();
        LayoutInputNode::element(id, "div", style, children)
    }
    compute_layout(&node(&engine, vp, boxes, 1, None), Size::new(800., 600.), &mut FixedTextMeasurer)
}

/// A box holding one text node: `(id, parent id)` of the text and its content.
fn layout_with_text(boxes: &[(u32, u32, &str)], text: (u32, u32, &str)) -> PaintableTree {
    let engine = StyleEngine::new();
    let vp = ViewportCtx::default();
    let mut parent = None;
    let mut chain = Vec::new();
    for &(id, _, css) in boxes {
        let style = engine.compute_style(Tag, parent.as_ref(), &parse_inline_style(css), vp);
        chain.push((id, style.clone()));
        parent = Some(style);
    }
    let mut node = LayoutInputNode::text(text.0, text.2);
    for (id, style) in chain.into_iter().rev() {
        node = LayoutInputNode::element(id, "div", style, vec![node]);
    }
    compute_layout(&node, Size::new(800., 600.), &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).unwrap()
}

#[test]
fn a_baseline_outside_the_cell_does_not_inflate_a_single_cell_row() {
    for display in ["table", "table-cell"] {
        let table = format!("display:{display};border:1px solid;container-type:size");
        let contained = "display:block;border:1px solid;container-type:size";
        let tree = layout(&[
            (1, 0, "display:block;width:500px"),
            (2, 1, &table),
            (3, 2, contained),
            (4, 3, &table),
            (5, 4, contained),
            (6, 5, &table),
            (7, 6, contained),
        ]);
        for id in [2, 4, 6] {
            assert_eq!(rect(&tree, id).height, 4., "{display} {id}");
            assert_eq!(rect(&tree, id + 1).height, 2.);
        }
    }
}

#[test]
fn percentage_columns_take_their_share_and_cap_at_the_whole_table() {
    let tree = layout(&[
        (1, 0, "display:table;width:200px;border-spacing:0"),
        (2, 1, "display:table-row"),
        (3, 2, "display:table-cell;width:60%;height:10px"),
        (4, 2, "display:table-cell;width:60%"),
    ]);
    for (id, width) in [(3, 120.), (4, 80.)] {
        assert!((rect(&tree, id).width - width).abs() < 0.01, "cell {id} is {}", rect(&tree, id).width);
    }
}

#[test]
fn table_height_goes_to_automatic_rows_and_resolves_percentage_rows() {
    let tree = layout(&[
        (1, 0, "display:table;height:100px;width:50px;border-spacing:0"),
        (2, 1, "display:table-row;height:30%"),
        (3, 2, "display:table-cell"),
        (4, 1, "display:table-row;height:20px"),
        (5, 4, "display:table-cell"),
        (6, 1, "display:table-row"),
        (7, 6, "display:table-cell"),
    ]);
    for (id, height) in [(2, 30.), (4, 20.), (6, 50.)] {
        assert!((rect(&tree, id).height - height).abs() < 0.01, "row {id} is {}", rect(&tree, id).height);
    }
}

#[test]
fn column_fill_balances_by_default_within_a_definite_height() {
    for (fill, expected) in [("", 40.), ("column-fill:auto", 100.)] {
        let css = format!("columns:2;column-gap:0;width:100px;height:100px;{fill}");
        let tree = layout(&[(1, 0, &css), (2, 1, "height:80px")]);
        assert_eq!(tree.find(LayoutNodeId(1)).unwrap().column_boxes()[0].height, expected, "{fill}");
    }
}

#[test]
fn columns_past_the_count_wrap_into_rows_of_column_height() {
    let tree = layout(&[
        (1, 0, "columns:2;column-height:30px;column-fill:auto;width:100px;row-gap:10px;column-gap:0"),
        (2, 1, "height:90px"),
    ]);
    let columns = tree.find(LayoutNodeId(1)).unwrap().column_boxes().to_vec();
    assert_eq!(columns.iter().map(|r| (r.x - columns[0].x, r.y - columns[0].y)).collect::<Vec<_>>(),
        [(0., 0.), (50., 0.), (0., 40.)]);
    assert_eq!(rect(&tree, 1).height, 70.);
}

#[test]
fn cloned_box_decorations_take_room_in_every_column() {
    // 90px of content in a box with 10px borders: each of the two columns holds both borders.
    let fragments = |css: &str| {
        let tree = layout(&[
            (1, 0, "columns:2;column-gap:0;width:100px"),
            (2, 1, css),
            (3, 2, "height:45px;break-inside:avoid"),
            (4, 2, "height:45px;break-inside:avoid"),
        ]);
        (rect(&tree, 1).height, tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(2)))
            .map(|n| (n.border_box.y, n.border_box.height, n.style.box_style.paint.border_style[2])).collect::<Vec<_>>())
    };
    let (height, clone) = fragments("border:10px solid;box-decoration-break:clone");
    assert!((height - 65.0).abs() <= 0.5, "balanced height is {height}");
    // The last fragment ends with its content.
    assert_eq!(clone.len(), 2);
    assert!(clone.iter().all(|f| f.0 == 0.0 && (f.1 - 65.0).abs() <= 0.5), "{clone:?}");
    assert!(clone.iter().all(|f| f.2 == BorderStyle::Solid));
    let (_, slice) = fragments("border:10px solid");
    assert_eq!(slice[0].2, BorderStyle::None);
}

#[test]
fn collapsed_rows_shorten_a_table_with_a_specified_height() {
    let tree = layout(&[
        (1, 0, "display:table;width:100px;height:150px;border-spacing:0"),
        (2, 1, "display:table-row"),
        (3, 1, "display:table-row;visibility:collapse"),
        (4, 1, "display:table-row"),
        (5, 2, "display:table-cell"),
        (6, 3, "display:table-cell"),
        (7, 4, "display:table-cell"),
    ]);
    assert_eq!(rect(&tree, 1).height, 100.0);
}

#[test]
fn a_percentage_column_does_not_make_a_table_flex_item_unbounded() {
    let tree = layout(&[
        (1, 0, "display:flex;width:600px"),
        (2, 1, "display:table;border-spacing:0;flex:0 0 auto"),
        (3, 2, "display:table-cell;width:100%"),
        (4, 2, "display:table-cell"),
        (5, 3, "width:30px;height:10px"),
        (6, 4, "width:100px;height:10px"),
    ]);
    assert_eq!(rect(&tree, 2).width, 130.0);
}

/// Block offsets and heights of the fragments of box `id`, from the root's top.
fn pieces(tree: &PaintableTree, id: u32) -> Vec<(f32, f32)> {
    tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(id)))
        .map(|n| (n.border_box.y, n.border_box.height)).collect()
}

#[test]
fn a_flex_line_that_grows_at_a_break_pushes_the_next_line_down() {
    // The 70px child does not fit after the 60px one, so it starts the second column and
    // its flex line ends at 170px; the second line follows it there.
    let tree = layout(&[
        (1, 0, "columns:3;column-fill:auto;column-gap:0;width:150px;height:100px"),
        (2, 1, "display:flex;flex-wrap:wrap;align-content:flex-start"),
        (3, 2, "width:50px"),
        (4, 3, "height:60px;contain:size"),
        (5, 3, "height:70px;contain:size"),
        (6, 2, "width:50px;height:30px"),
    ]);
    assert_eq!(rect(&tree, 5).x - rect(&tree, 4).x, 50.);
    assert_eq!(pieces(&tree, 6), [(70., 30.)]);
    assert_eq!(rect(&tree, 6).x - rect(&tree, 4).x, 50.);
}

#[test]
fn a_table_header_that_must_not_break_repeats_in_every_column() {
    let tree = layout(&[
        (1, 0, "columns:2;column-fill:auto;column-gap:0;width:100px;height:100px"),
        (2, 1, "display:table;border-spacing:0;width:50px"),
        (3, 2, "display:table-header-group;break-inside:avoid"),
        (4, 3, "height:20px"),
        (5, 2, "height:160px"),
    ]);
    assert_eq!(pieces(&tree, 4), [(0., 20.), (0., 20.)]);
}

#[test]
fn avoiding_a_break_before_a_column_flex_box_moves_the_box_before_it() {
    let tree = layout(&[
        (1, 0, "columns:2;column-fill:auto;column-gap:0;width:100px;height:100px"),
        (2, 1, "height:50px"),
        (3, 1, "height:50px"),
        (4, 1, "display:flex;flex-direction:column"),
        (5, 4, "height:50px;break-before:avoid"),
    ]);
    assert_eq!(rect(&tree, 3).x - rect(&tree, 2).x, 50., "{:?} {:?}", pieces(&tree, 3), pieces(&tree, 5));
}

#[test]
fn trimmed_text_boxes_lose_their_half_leading() {
    for (trim, height, top) in [("none", 120., 0.), ("trim-start", 110., 0.), ("trim-both", 100., 0.)] {
        let css = format!("width:100px;font-size:20px;line-height:40px;text-box-trim:{trim}");
        let tree = layout_with_text(&[(1, 0, ""), (2, 1, &css)], (3, 2, "a a a a a a a a a a"));
        assert_eq!((rect(&tree, 2).height, rect(&tree, 2).y), (height, top), "{trim}");
    }
}

#[test]
fn vertical_positioned_columns_balance_lines_at_the_column_inline_size() {
    for mode in ["vertical-rl", "sideways-rl"] {
        let columns = format!("position:absolute;left:100px;writing-mode:{mode};columns:3;gap:0;inline-size:180px;\
            font-size:20px;line-height:20px;white-space:pre-line;orphans:1;widows:1");
        let tree = layout_with_text(&[(1, 0, ""), (2, 1, &columns)], (3, 2, "\nAAAA AAAA AAAA AAAA"));
        assert_eq!(rect(&tree, 2).width, 40., "{mode}");
        let left: Vec<_> = tree.nodes.iter().flat_map(|n| &n.lines)
            .filter(|l| l.rect.width > 0.).map(|l| l.rect.x).collect();
        assert_eq!(left, [120., 100., 120., 100., 120.], "{mode}");
    }
}

#[test]
fn vertical_flex_fragments_share_the_used_block_size() {
    let item = "flex:none;inline-size:100px;block-size:20px;break-after:column";
    for mode in ["vertical-lr", "vertical-rl"] {
        let multicol = format!("writing-mode:{mode};columns:1;column-fill:auto;column-gap:0;width:100px;height:100px");
        for flow in ["row wrap", "column nowrap"] {
            for (limits, expected) in [
                ("", [100., 100., 20.]),
                ("max-block-size:0", [0., 0., 0.]),
                ("max-block-size:100px", [100., 0., 0.]),
                ("max-block-size:150px", [100., 50., 0.]),
                ("max-block-size:100px;min-block-size:250px", [100., 100., 50.]),
                ("block-size:150px", [100., 50., 0.]),
            ] {
                let flex = format!("display:flex;flex-flow:{flow};align-content:start;align-items:start;{limits}");
                let tree = layout(&[
                    (1, 0, ""), (2, 1, &multicol), (3, 2, &flex), (4, 3, item), (5, 3, item),
                    (6, 3, "flex:none;inline-size:100px;block-size:20px"),
                ]);
                let widths: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(3)))
                    .map(|n| n.border_box.width).collect();
                assert_eq!(widths, expected, "{mode} {flex}");
                let last = rect(&tree, 6);
                assert_eq!((last.y, last.width), (200., 20.), "{mode} {flex}");
            }
        }
    }
}

#[test]
fn vertical_nested_columns_reflow_in_the_outer_column_remainder() {
    let tree = layout(&[
        (1, 0, ""),
        (2, 1, "writing-mode:vertical-rl;columns:3;gap:50px;column-fill:auto;inline-size:400px;block-size:100px"),
        (3, 2, "block-size:50px"),
        (4, 2, "columns:2;column-fill:auto;gap:0"),
        (5, 4, "position:relative;block-size:350px"),
        (6, 5, "block-size:160px"),
        (7, 5, "position:absolute;inline-size:10px;border:10px solid;block-size:150px"),
    ]);
    let pieces: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(7)))
        .map(|n| n.border_box).collect();
    assert_eq!(pieces, [Rect::new(0., 150., 40., 30.), Rect::new(0., 200., 100., 30.),
        Rect::new(70., 300., 30., 30.)]);
}

#[test]
fn vertical_caption_uses_the_remainder_before_the_table_grid() {
    for mode in ["vertical-lr", "vertical-rl"] {
        let columns = format!("writing-mode:{mode};columns:6;gap:20px;column-fill:auto;inline-size:580px;block-size:100px");
        let tree = layout(&[
            (1, 0, ""), (2, 1, &columns), (3, 2, "block-size:110px"),
            (4, 2, "display:table;inline-size:100%;border-spacing:5px;border:2px solid"),
            (5, 4, "display:table-caption;block-size:100px"),
            (6, 4, "display:table-column"),
            (7, 4, "display:table-cell"), (8, 7, "block-size:250px"),
        ]);
        let pieces: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(6)))
            .map(|n| (n.border_box.y, n.border_box.width)).collect();
        assert_eq!(pieces, [(207., 83.), (307., 100.), (407., 67.)], "{mode}");
    }
}

#[test]
fn a_nested_multicol_starts_new_rows_in_each_outer_column() {
    // 50px are left in the first outer column: the inner box fills two 50px columns there,
    // then two more at the top of the second outer column.
    let tree = layout(&[
        (1, 0, "columns:2;column-fill:auto;column-gap:0;width:100px;height:100px"),
        (2, 1, "height:50px"),
        (3, 1, "columns:2;column-fill:auto;column-gap:0;height:150px"),
        (4, 3, "height:300px"),
    ]);
    let left = rect(&tree, 1).x;
    let mut fragments: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(4)))
        .map(|n| (n.border_box.x - left, n.border_box.y, n.border_box.height)).collect();
    fragments.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert_eq!(fragments, [(0., 50., 50.), (25., 50., 50.), (50., 0., 100.), (75., 0., 100.)]);
}

#[test]
fn a_margin_at_an_unforced_break_is_dropped() {
    let tree = layout(&[
        (1, 0, "columns:2;column-fill:auto;column-gap:0;width:100px;height:100px"),
        (2, 1, "columns:1;height:80px"),
        (3, 1, "height:40px;margin-top:30px"),
    ]);
    assert_eq!(pieces(&tree, 3), [(0., 40.)]);
}

#[test]
fn a_height_split_around_a_spanner_is_shared_between_its_parts() {
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;width:100px"),
        (2, 1, "height:200px"),
        (3, 2, "height:80px"),
        (4, 2, "column-span:all;height:10px"),
        (5, 2, "height:20px"),
    ]);
    // 80px before the spanner balance to 40px; the last part holds the other 120px.
    assert_eq!(rect(&tree, 4).y, 40.);
    assert_eq!(rect(&tree, 1).height, 110.);
}

#[test]
fn a_split_box_keeps_its_edges_on_the_side_they_belong_to() {
    // Only a padding comes before the spanner: it still takes its room in the first row.
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;width:100px"),
        (2, 1, "padding-top:20px"),
        (3, 2, "column-span:all;height:30px"),
    ]);
    assert_eq!(rect(&tree, 3).y, 20.);
    assert_eq!(rect(&tree, 1).height, 50.);
}

#[test]
fn a_transformed_box_holds_no_spanner() {
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;width:100px"),
        (2, 1, "transform:scale(1)"),
        (3, 2, "column-span:all;height:30px"),
    ]);
    assert_eq!(rect(&tree, 3).width, 50.);
}

#[test]
fn a_float_that_does_not_break_balances_with_its_margins() {
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;width:100px"),
        (2, 1, "float:left;contain:size;width:50px;height:20px;margin:40px 0"),
    ]);
    assert_eq!(rect(&tree, 1).height, 100.);
}

#[test]
fn a_margin_after_a_box_is_cut_off_at_the_column_end() {
    let tree = layout(&[
        (1, 0, "columns:2;column-fill:auto;column-gap:0;width:100px;height:100px"),
        (2, 1, "display:flow-root"),
        (3, 2, "height:70px;margin-bottom:50px"),
        (4, 2, "height:100px"),
    ]);
    assert_eq!(pieces(&tree, 4), [(0., 100.)]);
}

#[test]
fn balanced_columns_cover_the_positioned_boxes_in_them() {
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;width:100px"),
        (2, 1, "position:relative;height:40px"),
        (3, 2, "position:absolute;top:0;width:10px;height:100px"),
    ]);
    assert_eq!(rect(&tree, 1).height, 50.);
}

#[test]
fn the_last_line_moves_with_the_padding_under_it() {
    let tree = layout(&[
        (1, 0, "columns:2;column-fill:auto;column-gap:0;width:100px;height:100px;orphans:1;widows:1"),
        (2, 1, "padding-bottom:70px"),
        (3, 2, "display:inline-block;vertical-align:top;width:100%;height:30px"),
        (4, 2, "display:inline-block;vertical-align:top;width:100%;height:30px"),
        (5, 2, "display:inline-block;vertical-align:top;width:100%;height:30px"),
    ]);
    assert_eq!((rect(&tree, 5).x, rect(&tree, 5).y), (50., 0.));
}

#[test]
fn a_box_too_tall_to_keep_whole_still_starts_at_the_top_of_a_column() {
    let tree = layout(&[
        (1, 0, "columns:4;column-fill:auto;column-gap:0;width:200px;height:100px"),
        (2, 1, "display:flex;flex-direction:column"),
        (3, 2, "height:40px;flex-shrink:0"),
        (4, 2, "height:150px;flex-shrink:0;break-inside:avoid"),
    ]);
    assert_eq!(pieces(&tree, 4), [(0., 100.), (0., 50.)]);
}

#[test]
fn a_break_avoided_after_a_boxs_last_child_moves_that_child() {
    let tree = layout(&[
        (1, 0, "columns:3;column-fill:auto;column-gap:0;width:150px;height:100px"),
        (2, 1, "height:100px"),
        (3, 1, "display:flex;flex-direction:column"),
        (4, 3, "height:50px"),
        (5, 3, "height:50px;break-after:avoid"),
        (6, 1, "height:100px"),
    ]);
    assert_eq!((rect(&tree, 5).x, rect(&tree, 5).y), (100., 0.));
}

#[test]
fn a_nested_multicol_moves_on_when_its_lines_may_not_be_parted() {
    let line = "display:inline-block;vertical-align:top;width:200%;height:50px";
    let tree = layout(&[
        (1, 0, "columns:2;column-fill:auto;column-gap:0;width:100px;height:160px;orphans:2;widows:2"),
        (2, 1, "height:100px"),
        (3, 1, "columns:2;column-fill:auto;column-gap:0;height:100px"),
        (4, 3, line),
        (5, 3, line),
    ]);
    assert_eq!([4, 5].map(|id| (rect(&tree, id).x, rect(&tree, id).y)), [(50., 0.), (50., 50.)]);
}

#[test]
fn an_orthogonal_box_does_not_fill_a_contained_height() {
    let height = |parent| rect(&layout_with_text(&[
        (1, 0, "width:200px"),
        (2, 1, parent),
        (3, 2, "writing-mode:vertical-rl"),
    ], (4, 3, "one two three four")), 3).height;
    assert_eq!(height("contain:size"), height("display:block"));
}

#[test]
fn an_empty_monolithic_box_at_a_column_end_stays_and_overflows() {
    let tree = layout(&[
        (1, 0, "display:block;columns:2;column-fill:auto;column-gap:0;width:100px;height:50px"),
        (2, 1, "display:block;height:50px"),
        (3, 1, "display:block;contain:size;height:0"),
        (4, 3, "display:block;height:25px"),
    ]);
    assert_eq!((rect(&tree, 3).x, rect(&tree, 3).y, rect(&tree, 4).x, rect(&tree, 4).y), (0., 50., 0., 50.));
}

#[test]
fn a_size_contained_multicol_box_keeps_the_room_of_its_column_gaps() {
    let tree = layout(&[
        (1, 0, "display:flex;width:300px"),
        (2, 1, "display:block;contain:size;column-count:3;column-gap:5px;height:10px"),
        (3, 2, "display:block;width:100px;height:10px"),
    ]);
    assert_eq!(rect(&tree, 2).width, 10.);
}

#[test]
fn an_orthogonal_flow_fits_its_lines_in_the_nearest_scrollport() {
    let tree = layout_with_text(&[
        (1, 0, "display:block;overflow:hidden;height:80px;width:300px;font-size:10px"),
        (2, 1, "display:block"),
        (3, 2, "display:block;writing-mode:vertical-rl"),
    ], (4, 3, "aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa aaaa"));
    assert!(rect(&tree, 3).height <= 80., "{:?}", rect(&tree, 3));
}

#[test]
fn a_multicol_box_trims_the_first_and_last_line_of_each_column() {
    let lines = |trim: &str| {
        let css = format!("display:block;columns:2;column-gap:0;column-fill:auto;width:100px;height:60px;\
            font-size:10px;line-height:40px;white-space:pre;orphans:1;widows:1;text-box-trim:{trim}");
        let tree = layout_with_text(&[(1, 0, &css)], (2, 1, "a\nb\nc"));
        tree.nodes[tree.index_of(LayoutNodeId(1)).unwrap()].children.len()
    };
    // 40px lines: one to a 60px column, two once the half-leading above and below is gone.
    assert_eq!((lines("none"), lines("trim-both")), (3, 2));
}

#[test]
fn a_vertical_table_shares_the_baseline_of_its_first_row() {
    let engine = StyleEngine::new();
    let style = |parent: Option<&makepad_web_css::ComputedStyle>, css: &str| {
        engine.compute_style(Tag, parent, &parse_inline_style(css), ViewportCtx::default())
    };
    let flex = style(None, "display:flex;writing-mode:vertical-rl;align-items:baseline;width:100px;height:200px;\
        font-size:10px;line-height:10px");
    let item = style(Some(&flex), "display:block");
    let table = style(Some(&flex), "display:table;border-spacing:0");
    let row = style(Some(&table), "display:table-row");
    let cell = style(Some(&row), "display:table-cell;vertical-align:baseline;padding:20px 20px 0 0");
    let element = LayoutInputNode::element;
    let cell = element(5, "div", cell, vec![LayoutInputNode::text(6, "a")]);
    let tree = compute_layout(&element(1, "div", flex, vec![
        element(2, "div", item, vec![LayoutInputNode::text(7, "a")]),
        element(3, "div", table, vec![element(4, "div", row, vec![cell])]),
    ]), Size::new(800., 600.), &mut FixedTextMeasurer);
    // The cell's line centre is 25px into the table from its block start, the item's 5px.
    let right = |id| rect(&tree, id).x + rect(&tree, id).width;
    assert_eq!(right(3) - right(2), 20.);
}

#[test]
fn a_margin_taller_than_its_column_ends_at_the_break() {
    let tree = layout(&[
        (1, 0, "columns:4;column-gap:0;width:100px;height:100px"),
        (2, 1, "display:flex;height:300px;margin-top:200px"),
    ]);
    let first = rect(&tree, 2);
    assert!((first.x - 25.).abs() < 0.01 && first.y.abs() < 0.01, "the box starts at the top of the second column: {first:?}");
}

#[test]
fn an_aligned_static_position_takes_the_column_its_offset_falls_in() {
    let tree = layout(&[
        (1, 0, "columns:4;column-gap:0;width:100px;height:100px;position:relative"),
        (2, 1, "display:flex;flex-direction:column;justify-content:flex-end;height:400px"),
        (3, 2, "position:absolute;width:25px;height:100px"),
    ]);
    let placed = rect(&tree, 3);
    assert!((placed.x - 75.).abs() < 0.01 && placed.y.abs() < 0.01, "300px down the flow is the fourth column: {placed:?}");
}

#[test]
fn parallel_flex_lines_share_the_columns_their_forced_breaks_take() {
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;width:100px"),
        (2, 1, "display:flex;flex-direction:column;flex-wrap:wrap;height:80px"),
        (3, 2, "height:40px;width:10px"),
        (4, 2, "height:40px;width:10px;break-before:column"),
        (5, 2, "height:40px;width:10px"),
        (6, 2, "height:40px;width:10px;break-before:column"),
    ]);
    // One forced break in each line: two columns of 40px, not three shorter ones.
    for (id, column) in [(4, 50.), (6, 50.)] {
        let item = rect(&tree, id);
        assert!(item.x >= column && item.y.abs() < 0.01, "item {id} starts the second column: {item:?}");
    }
    assert!((rect(&tree, 1).height - 40.).abs() < 0.6, "the columns are {} tall", rect(&tree, 1).height);
}

#[test]
fn a_forced_break_after_the_margin_of_a_later_flex_line_takes_a_column() {
    let tree = layout(&[
        (1, 0, "columns:5;column-gap:0;column-fill:auto;width:100px;height:100px"),
        (2, 1, "display:flex;flex-direction:column;flex-wrap:wrap;height:200px"),
        (3, 2, "height:200px;width:10px"),
        (4, 2, "height:50px;width:10px;margin-top:100px;break-before:column"),
    ]);
    let item = rect(&tree, 4);
    assert!(item.x >= 40. && item.y.abs() < 0.01, "one column for the margin, one for the break: {item:?}");
}

#[test]
fn distributed_space_between_flex_lines_is_dropped_at_a_break() {
    let tree = layout(&[
        (1, 0, "columns:3;column-gap:0;column-fill:auto;width:150px;height:60px"),
        (2, 1, "display:flex;flex-wrap:wrap;height:180px;align-content:space-between;width:50px"),
        (3, 2, "height:50px;width:50px"),
        (4, 2, "height:50px;width:50px"),
        (5, 2, "height:50px;width:50px"),
    ]);
    for (id, x) in [(4, 50.), (5, 100.)] {
        let line = rect(&tree, id);
        assert!((line.x - x).abs() < 0.01 && line.y.abs() < 0.01, "line {id} starts its column: {line:?}");
    }
}

#[test]
fn a_break_avoided_before_a_flex_row_keeps_its_tallest_empty_item_whole() {
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;width:100px"),
        (2, 1, "display:flex;flex-wrap:wrap"),
        (3, 2, "width:50px;height:25px"),
        (4, 2, "width:50px;height:50px"),
        (5, 2, "width:25px;height:5px"),
        (6, 2, "width:25px;height:25px;break-before:avoid"),
        (7, 2, "width:50px;height:50px"),
    ]);
    // Rows of 25 and 50px must not be parted from the 25px row, so all three share a column.
    assert!((rect(&tree, 1).height - 100.).abs() < 0.6, "the columns are {} tall", rect(&tree, 1).height);
}

#[test]
fn text_box_trim_narrows_a_vertical_box_from_either_block_edge() {
    let width = |css: &str| {
        let css = format!("font-size:20px;line-height:40px;writing-mode:{css}");
        let tree = layout_with_text(&[(1, 0, "width:200px;height:200px"), (2, 1, &css)], (3, 2, "a"));
        rect(&tree, 2).width
    };
    for mode in ["vertical-rl", "vertical-lr"] {
        let whole = width(mode);
        let (start, end, both) = (width(&format!("{mode};text-box-trim:trim-start")),
            width(&format!("{mode};text-box-trim:trim-end")), width(&format!("{mode};text-box-trim:trim-both")));
        assert!(start < whole && end < whole, "{mode}: {whole} {start} {end}");
        assert!((whole - both - (whole - start) - (whole - end)).abs() < 0.01, "{mode}: {both}");
    }
}

#[test]
fn content_overflowing_a_box_breaks_in_a_flow_of_its_own() {
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;column-fill:auto;width:100px;height:75px"),
        (2, 1, "height:50px"),
        (3, 1, "height:25px"),
        (4, 3, "contain:size;height:50px"),
        (5, 3, "contain:size;height:100px"),
        (6, 1, "height:20px"),
    ]);
    let origin = rect(&tree, 1);
    // Nothing can break before the first: it overflows where it is. The second moves on,
    // and the box after their container does not follow them.
    for (id, x, y) in [(4, 0., 50.), (5, 50., 0.), (6, 50., 0.)] {
        let found = rect(&tree, id);
        assert_eq!((found.x - origin.x, found.y - origin.y), (x, y), "box {id}");
    }
}

#[test]
fn balancing_holds_what_cannot_be_cut_in_positioned_boxes() {
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;width:100px"),
        (2, 1, "contain:size;height:100px"),
        (3, 1, "position:relative;height:100px"),
        (4, 3, "position:absolute;contain:size;height:100px"),
        (5, 1, "position:relative"),
        (6, 5, "position:absolute;contain:size;height:100px"),
    ]);
    let height = tree.find(LayoutNodeId(1)).unwrap().column_boxes()[0].height;
    assert!((height - 200.).abs() < 0.6, "the columns are {height} tall");
}

#[test]
fn positioned_content_of_a_nested_multicol_takes_outer_columns() {
    let tree = layout(&[
        (1, 0, "columns:2;column-gap:0;column-fill:auto;width:100px;height:100px"),
        (2, 1, "columns:2;column-gap:0;column-fill:auto"),
        (3, 2, "position:relative"),
        (4, 3, "position:absolute;width:25px;height:400px"),
    ]);
    // Four inner columns of 25px and 100px, two in each outer column.
    let origin = rect(&tree, 1).x;
    let mut found: Vec<_> = tree.nodes.iter().filter(|n| n.id == Some(LayoutNodeId(4)))
        .map(|n| (n.border_box.x - origin, n.border_box.height)).collect();
    found.sort_by(|a, b| a.0.total_cmp(&b.0));
    assert_eq!(found, [(0., 100.), (25., 100.), (50., 100.), (75., 100.)]);
    assert_eq!(rect(&tree, 2).height, 0.);
}

#[test]
fn multicol_balancing_keeps_leading_padding_and_margin_with_the_first_child() {
    for edge in ["padding:25px 0", "margin-top:50px"] {
        let wrapper = format!("display:block;{edge}");
        let tree = layout(&[
            (1, 0, "display:block;width:100px"),
            (2, 1, "display:block;columns:2;column-gap:0"),
            (3, 2, &wrapper),
            (4, 3, "display:block;contain:size;height:50px"),
        ]);
        assert!((rect(&tree, 2).height - 100.).abs() < 0.01, "{edge}: {}", rect(&tree, 2).height);
    }
}

#[test]
fn anchored_box_follows_a_scroll_through_the_scroller_transform() {
    let mut tree = layout(&[
        (1, 0, "display:block;width:200px;height:200px"),
        (2, 1, "display:block;overflow:hidden;width:50px;height:50px;transform-origin:0 0;transform:scale(2)"),
        (3, 2, "display:block;anchor-name:--a;width:20px;height:20px"),
        (4, 2, "display:block;height:100px"),
        (5, 1, "display:block;position:absolute;position-anchor:--a;position-area:right;width:10px;height:10px"),
    ]);
    let before = tree.bounding_client_rect(LayoutNodeId(5)).unwrap().y;
    tree.set_scroll_offset(LayoutNodeId(2), makepad_web_types::Point::new(0., 10.));
    let after = tree.bounding_client_rect(LayoutNodeId(5)).unwrap().y;
    assert!((after - before + 20.).abs() < 0.01, "moved {}", after - before);
}
