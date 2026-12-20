#![forbid(unsafe_code)]

use makepad_web_css::{ComputedStyle, Direction, Display, LengthOrAuto, Position, PropId};
use makepad_web_layout::{compute_layout, LayoutInputNode as Node, LayoutNodeId, PaintableTree};
use makepad_web_types::{FixedTextMeasurer, Rect, Size};
use std::sync::Arc;

fn style(display: Display) -> ComputedStyle {
    let mut s = ComputedStyle::default();
    s.box_style.display = display;
    s
}

fn inherit(s: &mut ComputedStyle, prop: PropId, value: &str) {
    let ext = Arc::make_mut(&mut s.inherited).ext.get_or_insert_with(Default::default);
    Arc::make_mut(ext).set_extra(prop, Some(value.into()));
}

fn extra(s: &mut ComputedStyle, prop: PropId, value: &str) {
    s.box_style.ext.get_or_insert_with(Default::default).set_extra(prop, Some(value.into()));
}

fn sized(mut s: ComputedStyle, width: f32, height: f32) -> ComputedStyle {
    s.box_style.width = LengthOrAuto::px(width);
    s.box_style.height = LengthOrAuto::px(height);
    s
}

fn layout(node: Node) -> PaintableTree {
    compute_layout(&node, Size::new(800., 600.), &mut FixedTextMeasurer)
}

fn rect(tree: &PaintableTree, id: u32) -> Rect {
    tree.border_box(LayoutNodeId(id)).unwrap()
}

fn icb(mode: &str, dir: Direction, margin_right: f32, width: f32, overlay: bool) -> PaintableTree {
    let mut s = style(Display::Block);
    inherit(&mut s, PropId::WritingMode, mode);
    Arc::make_mut(&mut s.inherited).direction = dir;
    let box_style = sized(s.clone(), width, 100.);
    let mut boxes = vec![Node::element(2, "div", box_style.clone(), vec![])];
    if overlay {
        let mut fixed = box_style;
        fixed.box_style.position = Position::Fixed;
        extra(&mut fixed, PropId::Overlay, "auto");
        boxes.push(Node::element(3, "div", fixed, vec![]));
    }
    let body = Node::element(1, "body", s.clone(), boxes);
    s.box_style.margin.right = LengthOrAuto::px(margin_right);
    layout(Node::element(0, "html", s, vec![body]))
}

#[test]
fn d3_1_block_rtl_root_sits_on_icb_right_edge() {
    for (mode, dir, x, y) in [
        ("vertical-rl", Direction::Ltr, 700., 0.), ("vertical-rl", Direction::Rtl, 700., 500.),
        ("sideways-rl", Direction::Ltr, 700., 0.), ("sideways-rl", Direction::Rtl, 700., 500.),
        ("vertical-lr", Direction::Ltr, 0., 0.), ("horizontal-tb", Direction::Rtl, 700., 0.),
    ] {
        let tree = icb(mode, dir, 0., 100., false);
        assert_eq!(rect(&tree, 2), Rect::new(x, y, 100., 100.), "{mode} {dir:?}");
    }
}

#[test]
fn d3_1_block_rtl_root_margin_and_overflow() {
    let tree = icb("vertical-rl", Direction::Ltr, 10., 100., false);
    assert_eq!(rect(&tree, 2).x, 690., "root right margin");
    let wide = rect(&icb("vertical-rl", Direction::Ltr, 0., 1000., false), 0);
    assert_eq!((wide.x, wide.right()), (-200., 800.), "overflow on the block-end side");
}

#[test]
fn oversized_reversed_inline_axis_scrolls_back_from_the_viewport_edge() {
    use makepad_web_types::Point;
    for (mode, dir, x, y) in [
        ("horizontal-tb", Direction::Rtl, -100., 0.),
        ("vertical-rl", Direction::Rtl, -100., -50.),
        ("vertical-lr", Direction::Rtl, 0., -50.),
        ("sideways-lr", Direction::Ltr, 0., -50.),
    ] {
        let mut s = sized(style(Display::Block), 900., 650.);
        inherit(&mut s, PropId::WritingMode, mode);
        Arc::make_mut(&mut s.inherited).direction = dir;
        let mut tree = layout(Node::element(0, "html", s, vec![]));
        assert_eq!(rect(&tree, 0), Rect::new(x, y, 900., 650.), "{mode}");
        assert_eq!(tree.set_viewport_scroll(Point::new(-200., -200.)), Point::new(x, y), "{mode}");
    }
}

#[test]
fn d3_1_top_layer_box_covers_in_flow_box_in_rl_roots() {
    for mode in ["vertical-rl", "sideways-rl"] {
        for dir in [Direction::Ltr, Direction::Rtl] {
            let tree = icb(mode, dir, 0., 100., true);
            assert_eq!(rect(&tree, 2), rect(&tree, 3), "{mode} {dir:?} overlay");
        }
    }
}

#[test]
fn d3_2_autospace_skips_upright_letters_and_digits() {
    use makepad_web_css::WhiteSpace;
    use makepad_web_layout::LineItem;
    for (mode, outer, inner, middle, gap) in [
        ("vertical-rl", "upright", None, "X", 0.), ("vertical-lr", "upright", None, "1", 0.),
        ("vertical-rl", "mixed", Some("upright"), "X", 0.),
        ("vertical-rl", "upright", Some("mixed"), "X", 2.),
        ("sideways-rl", "upright", Some("upright"), "X", 2.),
        ("horizontal-tb", "upright", Some("upright"), "X", 2.),
    ] {
        let mut s = style(Display::Block);
        let inh = Arc::make_mut(&mut s.inherited);
        (inh.white_space, inh.font_size) = (WhiteSpace::Pre, 16.);
        inherit(&mut s, PropId::WritingMode, mode);
        inherit(&mut s, PropId::TextOrientation, outer);
        inherit(&mut s, PropId::TextAutospace, "normal");
        let text = if let Some(orientation) = inner {
            let mut span = s.clone();
            span.box_style.display = Display::Inline;
            inherit(&mut span, PropId::TextOrientation, orientation);
            vec![Node::text(1, "国"), Node::element(2, "span", span, vec![Node::text(3, middle)]), Node::text(4, "国")]
        } else { vec![Node::text(1, &format!("国{middle}国"))] };
        let tree = layout(Node::element(0, "div", s, text));
        let runs: Vec<_> = tree.nodes[0].lines[0].items.iter().filter_map(|item| match item {
            LineItem::Text(t) => Some(t.rect), _ => None,
        }).collect();
        assert_eq!(runs.len(), 3, "{mode} text clusters");
        for pair in runs.windows(2) {
            let measured = if mode == "horizontal-tb" { pair[1].x - pair[0].right() } else { pair[1].y - pair[0].bottom() };
            assert!((measured - gap).abs() < 0.001, "{mode} {outer} {inner:?} {middle}: gap {measured}, expected {gap}");
        }
    }
}

#[test]
fn d3_3_vertical_size_containment_contains_both_axes() {
    for mode in ["vertical-lr", "horizontal-tb"] {
        for containment in ["size", "inline-size"] {
            let (x_size, y_size) = if containment == "size" { (("50px", 50.), ("100px", 100.)) }
                else { (("100px", 100.), ("50px", 50.)) };
            for (width, w) in [("none", 0.), x_size] {
                for (height, h) in [("none", 0.), y_size] {
                    let mut atom = style(Display::InlineBlock);
                    inherit(&mut atom, PropId::WritingMode, mode);
                    extra(&mut atom, PropId::Contain, containment);
                    extra(&mut atom, PropId::ContainIntrinsicWidth, width);
                    extra(&mut atom, PropId::ContainIntrinsicHeight, height);
                    let child = Node::element(2, "div", sized(style(Display::Block), 40., 20.), vec![]);
                    let tree = layout(Node::element(0, "div", style(Display::Block), vec![Node::element(1, "div", atom, vec![child])]));
                    let r = rect(&tree, 1);
                    let expected = match (containment, mode) {
                        ("inline-size", "vertical-lr") => (40., h),
                        ("inline-size", _) => (w, 20.),
                        _ => (w, h),
                    };
                    assert_eq!((r.width, r.height), expected, "{mode} {containment} {width} {height}");
                }
            }
        }
    }
}

#[test]
fn d3_4_multicol_contain_intrinsic_width() {
    for (column, count, empty_width) in [("60px", "1", 60.), ("120px", "1", 120.), ("60px", "2", 125.)] {
        for (width, w) in [("none", empty_width), ("100px", 100.)] {
            for (height, h) in [("none", 0.), ("50px", 50.)] {
                let mut s = style(Display::InlineBlock);
                s.box_style.border_width = makepad_web_types::EdgeSizes::all(5.);
                s.box_style.limits_mut().column_gap = makepad_web_css::LengthPercentage::Px(5.);
                s.box_style.limits_mut().column_gap_normal = false;
                for (prop, value) in [(PropId::Contain, "size"), (PropId::ColumnCount, count),
                    (PropId::ColumnWidth, column), (PropId::ContainIntrinsicWidth, width),
                    (PropId::ContainIntrinsicHeight, height)] { extra(&mut s, prop, value); }
                let child = Node::element(2, "div", sized(style(Display::Block), 250., 20.), vec![]);
                let tree = layout(Node::element(0, "div", style(Display::Block), vec![Node::element(1, "div", s, vec![child])]));
                let r = rect(&tree, 1);
                assert_eq!((r.width - 10., r.height - 10.), (w, h), "columns {column} {count}, containment {width} {height}");
            }
        }
    }
}

fn fieldset(mode: &str, align: &str, physical_padding: bool) -> PaintableTree {
    let mut block = style(Display::Block);
    inherit(&mut block, PropId::WritingMode, mode);
    Arc::make_mut(&mut block.inherited).line_height = makepad_web_css::LineHeight::Px(0.);
    let atom = |id, size| {
        let mut s = sized(block.clone(), size, size);
        s.box_style.display = Display::InlineBlock;
        Node::element(id, "span", s, vec![])
    };
    let mut div = block.clone();
    Arc::make_mut(&mut div.inherited).font_size = 30.;
    let peer = Node::element(1, "div", div, vec![atom(2, 30.)]);
    let mut fs = block.clone();
    Arc::make_mut(&mut fs.inherited).font_size = 20.;
    fs.box_style.border_width = makepad_web_types::EdgeSizes::all(10.);
    for side in 0..4 { *fs.box_style.padding.side_mut(side) = makepad_web_css::LengthPercentage::Px(10.); }
    let mut legend = block.clone();
    if physical_padding {
        legend.box_style.padding.left = makepad_web_css::LengthPercentage::Px(2.);
        legend.box_style.padding.right = makepad_web_css::LengthPercentage::Px(2.);
    }
    let legend = Node::element(4, "legend", legend, vec![atom(5, 20.)]);
    let mut br = block.clone();
    br.box_style.display = Display::Inline;
    let fs = Node::element(3, "fieldset", fs, vec![legend, atom(6, 20.), Node::element(7, "br", br, vec![]), atom(8, 20.)]);
    block.box_style.display = Display::Flex;
    block.box_style.align_items = makepad_web_css::AlignItems::Baseline;
    extra(&mut block, PropId::AlignItems, align);
    let flex = Node::element(9, "div", block, vec![peer, fs]);
    layout(Node::element(0, "body", style(Display::Block), vec![flex]))
}

#[test]
fn d3_5_vertical_fieldset_legend_on_block_start() {
    for mode in ["vertical-lr", "vertical-rl"] {
        let tree = fieldset(mode, "first baseline", false);
        let fs = rect(&tree, 3);
        let (legend, first, last) = if mode == "vertical-lr" { (0., 30., 50.) } else { (70., 40., 20.) };
        assert_eq!(fs.width, 90., "{mode} fieldset border box");
        for (id, x) in [(4, legend), (6, first), (8, last)] {
            assert_eq!(rect(&tree, id).x - fs.x, x, "{mode} child {id} offset");
        }
    }
}

#[test]
fn d3_5_vertical_fieldset_baselines_in_flex() {
    for (align, x) in [("first baseline", 25.), ("last baseline", 45.)] {
        let tree = fieldset("vertical-lr", align, false);
        assert_eq!(rect(&tree, 3).x, rect(&tree, 9).x, "{align} fieldset starts the flex line");
        assert_eq!(rect(&tree, 1).x - rect(&tree, 3).x, x, "{align} aligns with the content box");
        let padded = fieldset("vertical-lr", align, true);
        assert_eq!(rect(&padded, 1).x - rect(&padded, 3).x, x + 4., "{align} includes the legend's block-axis padding");
    }
}

fn clamped_column(text: &str, height: f32, white_space: makepad_web_css::WhiteSpace, justify: Option<&str>) -> Vec<(String, Rect)> {
    let mut s = style(Display::Block);
    inherit(&mut s, PropId::WritingMode, "vertical-rl");
    let inh = Arc::make_mut(&mut s.inherited);
    inh.font_size = 10.;
    inh.line_height = makepad_web_css::LineHeight::Px(10.);
    inh.white_space = white_space;
    if let Some(method) = justify {
        inh.text_align = makepad_web_css::TextAlign::Justify;
        inherit(&mut s, PropId::TextJustify, method);
    }
    s.box_style.height = LengthOrAuto::px(height);
    s.box_style.misc_mut().std_line_clamp = Some(makepad_web_css::LineClamp { lines: Some(1), ellipsis: Some("…".into()) });
    let col = Node::element(1, "div", s, vec![Node::text(2, text)]);
    let tree = layout(Node::element(0, "body", style(Display::Block), vec![col]));
    let lines = &tree.find(LayoutNodeId(1)).unwrap().lines;
    assert_eq!(lines.len(), 1, "exactly one retained column");
    lines[0].items.iter().filter_map(|i| match i {
        makepad_web_layout::LineItem::Text(t) => Some((t.text.clone(), t.rect)), _ => None,
    }).collect()
}

#[test]
fn d3_10_discarded_bidi_line_preserves_tab_stop() {
    let runs = clamped_column("a \tb\nא", 100., makepad_web_css::WhiteSpace::Pre, Some("auto"));
    assert_eq!(runs[1].1.height, 6., "space before tab retains its advance: {runs:?}");
    assert_eq!(runs[3].1.y, 48., "b starts at the tab stop");
}

#[test]
fn d3_10_justifies_interior_space_after_tab() {
    let runs = clamped_column("a \tb c\nd", 100., makepad_web_css::WhiteSpace::Pre, Some("auto"));
    assert_eq!(runs[3].1.y, 48., "b starts at the tab stop");
    assert_eq!(runs[4].1.height, 34., "interior space absorbs the remaining 28px: {runs:?}");
    assert_eq!(runs.last().unwrap().1.bottom(), 100., "ellipsis fills the column");
    let plain = clamped_column("a \tb c\nd", 100., makepad_web_css::WhiteSpace::Pre, Some("none"));
    assert_eq!(plain[4].1.height, 6., "text-justify none preserves the interior space");
}

#[test]
fn d3_10_cut_retains_tab_advance() {
    let runs = clamped_column("a \tb\nc", 54., makepad_web_css::WhiteSpace::BreakSpaces, None);
    let (text, marker) = runs.last().unwrap();
    assert_eq!(text, "…", "marker follows the retained tab");
    assert_eq!(marker.y, 48., "marker starts at the tab stop: {runs:?}");
}

#[test]
fn vertical_line_clamp_keeps_balanced_columns() {
    let mut block = style(Display::Block);
    inherit(&mut block, PropId::WritingMode, "vertical-rl");
    let inh = Arc::make_mut(&mut block.inherited);
    inh.font_size = 10.;
    inh.text_wrap = makepad_web_css::TextWrap::Balance;
    block.box_style.height = LengthOrAuto::px(60.);
    let clamp = makepad_web_css::LineClamp { lines: Some(3), ellipsis: None };
    for outer_mode in [None, Some("vertical-rl"), Some("horizontal-tb")] {
        let text = vec![Node::text(2, "aa bb cc dd")];
        let mut column = block.clone();
        let root = if let Some(mode) = outer_mode {
            column.box_style.display = Display::InlineBlock;
            let atom = Node::element(1, "span", column, text);
            let mut outer = style(Display::Block);
            inherit(&mut outer, PropId::WritingMode, mode);
            outer.box_style.misc_mut().std_line_clamp = Some(clamp.clone());
            Node::element(0, "div", outer, vec![atom])
        } else {
            column.box_style.misc_mut().std_line_clamp = Some(clamp.clone());
            Node::element(1, "div", column, text)
        };
        let tree = layout(root);
        let columns: Vec<String> = tree.find(LayoutNodeId(1)).unwrap().lines.iter().map(|line| {
            line.items.iter().filter_map(|item| match item {
                makepad_web_layout::LineItem::Text(run) => Some(run.text.as_str()),
                _ => None,
            }).collect()
        }).collect();
        assert_eq!(columns, ["aa bb", "cc dd"], "outer writing mode {outer_mode:?}");
    }
}

#[test]
fn vertical_parent_measures_contained_child_height() {
    let mut parent = style(Display::InlineBlock);
    inherit(&mut parent, PropId::WritingMode, "vertical-lr");
    for (containment, fallback, height) in [("none", "20px", 100.), ("size", "20px", 20.), ("inline-size", "none", 0.)] {
        let mut child = parent.clone();
        child.box_style.display = Display::Block;
        extra(&mut child, PropId::Contain, containment);
        extra(&mut child, PropId::ContainIntrinsicHeight, fallback);
        let tall = Node::element(3, "div", sized(style(Display::Block), 10., 100.), vec![]);
        let child = Node::element(2, "div", child, vec![tall]);
        let atom = Node::element(1, "div", parent.clone(), vec![child]);
        let tree = layout(Node::element(0, "div", style(Display::Block), vec![atom]));
        assert_eq!(rect(&tree, 1).height, height, "{containment} intrinsic contribution");
    }
}

#[test]
fn vertical_auto_height_fieldset_fits_legend_margin_box() {
    let mut block = style(Display::Block);
    inherit(&mut block, PropId::WritingMode, "vertical-lr");
    let mut fs = block.clone();
    fs.box_style.border_width = makepad_web_types::EdgeSizes::all(2.);
    fs.box_style.padding.top = makepad_web_css::LengthPercentage::Px(3.);
    fs.box_style.padding.bottom = makepad_web_css::LengthPercentage::Px(3.);
    let mut legend = sized(block.clone(), 10., 60.);
    legend.box_style.margin.top = LengthOrAuto::px(4.);
    legend.box_style.margin.bottom = LengthOrAuto::px(5.);
    let legend = Node::element(2, "legend", legend, vec![]);
    let content = Node::element(3, "div", sized(block, 10., 20.), vec![]);
    let fs = Node::element(1, "fieldset", fs, vec![legend, content]);
    let tree = layout(Node::element(0, "body", style(Display::Block), vec![fs]));
    assert_eq!(rect(&tree, 1).height, 79., "60px legend + 9px margin + 10px padding and border");
}
